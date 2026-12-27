//! Loading an ELF and handing control to it, and booting the first user process.
//!
//! Two entry points, one core:
//!
//! - [`load_image`] — read a file, resolve its `PT_INTERP`, build an address
//!   space, map the segments, apply relocations, build the user stack. Shared by
//!   `exec_initrd` (the boot path) and `sys_execve` (the syscall).
//! - [`exec_initrd`] / [`exec_initrd_args`] — boot-only wrappers that additionally
//!   create pid 1 and never return, because there is no user frame to return to.
//!
//! # Why the split
//!
//! These used to be two independent implementations of the same sequence —
//! `create_address_space`, `write_cr3`, interpreter resolution via `Elf::parse`,
//! `load_elf` — which had already drifted: the boot path synthesised a fixed
//! environment that the syscall path never saw. Anything that behaved
//! differently at boot than under `execve` was a latent bug in one of the two.
//!
//! What genuinely cannot be shared is the *entry* mechanism. `execve` runs on an
//! existing thread and returns through the syscall dispatcher to a user frame;
//! the boot path has no current thread, so it registers one and calls
//! `execute_and_resume` directly, never returning.
//!
//! # Environment
//!
//! [`boot_environment`] is **boot-only**. Linux gives a program its environment
//! from its parent, and `execve` passes the caller's `envp` straight through —
//! it does not invent variables. The boot path has no parent to inherit from, so
//! it supplies a default set (PATH, TERM, WAYLAND_DISPLAY, the seat variables).
//! That set is deliberately not applied to `execve`: doing so would silently
//! override a program's real environment, and `draginit`'s daemons are started
//! with the environment they inherit from it.

use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::PhysAddr;

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use crate::{
    arch::{
        Arch, Current,
        x86_64::cpu::execute_and_resume,
    },
    elf::loader::{ImageError, load_elf, load_elf_demand, parse_elf_image, read_exact_at},
    memory::{FRAME_ALLOCATOR, space::create_address_space},
    tasks::register_exec_thread,
    tprintln,
};

/// Why a load failed, mapped to an errno by the caller.
///
/// `sys_execve` must return an errno; the boot path only prints. Keeping the
/// reason distinct means the syscall can report `ENOENT` for a missing
/// interpreter the way Linux does, instead of lumping it in with "bad ELF".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadError {
    /// The file named by the path does not exist.
    NoSuchFile,
    /// The path exists but is not a regular file (directory, device).
    NotRegular,
    /// The file or its interpreter could not be read.
    Unreadable,
    /// No address space could be allocated.
    OutOfMemory,
    /// `PT_INTERP` named a loader that is not present.
    MissingInterpreter,
    /// A `#!` shebang had no valid interpreter line (Linux returns ENOEXEC).
    BadInterp,
    /// The file's permission bits forbid executing it (the caller lacks `x`).
    PermissionDenied,
    /// The ELF headers or segments were rejected.
    BadElf,
}

impl LoadError {
    /// The errno Linux returns for this failure.
    pub fn errno(self) -> u64 {
        match self {
            LoadError::NoSuchFile => crate::syscalls::ENOENT,
            LoadError::NotRegular | LoadError::Unreadable => crate::syscalls::ENOEXEC,
            LoadError::OutOfMemory => crate::syscalls::ENOMEM,
            LoadError::MissingInterpreter => crate::syscalls::ENOENT,
            LoadError::BadInterp => crate::syscalls::ENOEXEC,
            LoadError::PermissionDenied => crate::syscalls::EACCES,
            LoadError::BadElf => crate::syscalls::ENOEXEC,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            LoadError::NoSuchFile => "file not found",
            LoadError::NotRegular => "not a regular file",
            LoadError::Unreadable => "could not read file",
            LoadError::OutOfMemory => "out of memory for address space",
            LoadError::MissingInterpreter => "ELF interpreter not found",
            LoadError::BadInterp => "bad shebang interpreter line",
            LoadError::PermissionDenied => "execute permission denied",
            LoadError::BadElf => "failed to load ELF",
        }
    }
}

/// A loaded image, ready to be entered.
pub struct LoadedImage {
    /// User-space entry point.
    pub entry_point: u64,
    /// Top of the user stack that `prepare_user_stack` built.
    pub stack_top: u64,
    /// End of the main binary's loadable segments, used as the initial
    /// `heap_brk`.
    pub main_bin_end: u64,
    /// The new PML4. The caller installs it and restores `old_cr3` on failure.
    pub new_pml4: PhysAddr,
    /// The CR3 that was active on entry, so a failure can put it back.
    pub old_cr3: PhysAddr,
}

/// RAII owner of the loader's scratch buffers: the raw executable image and
/// its `PT_INTERP` interpreter, as read by [`read_whole`].
///
/// `load_elf` maps segments from these slices during the call; afterwards they
/// are dead weight of the whole executable size (343 MB for chromium) and, at
/// that size, vmalloc ranges. They used to be two bare `Vec`s returned in a
/// tuple and freed by explicit `drop`s in the callers' success tails -- tails
/// that morph the thread into the new image and never return, so any
/// divergence between the load and those drops stranded the whole image.
/// One guard is one owner: every path that leaves the exec frame through
/// normal scope exit (return, `?`, an added early return) runs its drop glue
/// and frees both buffers together, and the morph tail releases it in its
/// pre-switch drop block instead of two separately-forgettable values.
#[must_use = "the loader scratch buffers are freed when this guard drops"]
pub struct ExecScratch {
    /// The main executable's image.
    file: Vec<u8>,
    /// Its interpreter's image (empty when the ELF has no `PT_INTERP`).
    interp: Vec<u8>,
}

impl Drop for ExecScratch {
    fn drop(&mut self) {
        // The compiler's drop glue would free both Vecs anyway; taking them
        // explicitly keeps the release one visible step and reads the fields
        // (the loader never does). For the large exec images these are
        // vmalloc ranges, so this is where `vfree` runs.
        let file = core::mem::take(&mut self.file);
        let interp = core::mem::take(&mut self.interp);
        drop(file);
        drop(interp);
    }
}

/// Read a whole vnode into a buffer.
///
/// Borrowed data (an initrd tar entry) is returned by reference; block-backed
/// and filesystem-backed content is read into `scratch`, which the caller must
/// keep alive for as long as the returned slice is used.
fn read_whole<'a>(
    vnode: &'a crate::fs::vfs::VNode,
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], LoadError> {
    match vnode {
        crate::fs::vfs::VNode::InitrdFile { data, .. } => Ok(data),
        crate::fs::vfs::VNode::BlockFile { start_sector, size, cursor } => {
            if scratch.try_reserve_exact(*size).is_err() {
                return Err(LoadError::OutOfMemory);
            }
            scratch.resize(*size, 0);
            let mut bf = crate::fs::vfs::VNode::BlockFile {
                start_sector: *start_sector,
                size: *size,
                cursor: *cursor,
            };
            if bf.read(scratch) == Ok(*size) {
                Ok(scratch.as_slice())
            } else {
                Err(LoadError::Unreadable)
            }
        }
        crate::fs::vfs::VNode::FsNode { node, .. } => {
            let size = node.size();
            if scratch.try_reserve_exact(size).is_err() {
                return Err(LoadError::OutOfMemory);
            }
            scratch.resize(size, 0);
            if node.read_at(0, scratch) == Ok(size) {
                Ok(scratch.as_slice())
            } else {
                Err(LoadError::Unreadable)
            }
        }
        _ => Err(LoadError::NotRegular),
    }
}

fn mount_noexec_error(path: &str) -> Option<(LoadError, u64)> {
    let mount_path = if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().cwd.clone())
            .unwrap_or_else(|| alloc::string::String::from("/"));
        crate::fs::canonicalize_path(&cwd, path)
    };
    if let Some((mnt, _)) = crate::fs::mount::resolve_mount_current(&mount_path) {
        if mnt.flags & crate::fs::mount::MS_NOEXEC != 0 {
            return Some((LoadError::PermissionDenied, crate::syscalls::EACCES));
        }
    }
    None
}

/// TEMP-DIAG (OOM owner attribution): refine the vmalloc owner tag of a
/// loader scratch buffer to `VmallocTag::ExecScratch`.
///
/// Large exec images make `file_scratch`/`interp_scratch` exceed the slab's
/// largest class, so the slab routes them to `vmalloc`, which stamps them by
/// immediate caller file (`memory/slab.rs` => `HeapBlock`). Without this the
/// OOM histogram cannot tell an exec image from a slab heap block and only
/// the largest range's size hints at it.
///
/// Takes the returned data slice, not the `Vec`: `read_whole` ties its result
/// lifetime to the scratch borrow, so the Vec cannot be touched while the
/// slice lives. The slice always starts at the allocation base (the scratch is
/// resized to the whole file and read from offset 0), i.e. the vmalloc range
/// base `tag_range` keys on. The `is_vmalloc` guard keeps initrd-borrowed file
/// data (HHDM, outside the vmalloc window) and small slab-backed buffers from
/// even taking the registry lock; `tag_range` itself ignores foreign pointers.
fn tag_exec_scratch(data: &[u8]) {
    let p = data.as_ptr() as *mut u8;
    if !data.is_empty() && crate::memory::vmalloc::is_vmalloc(p as u64) {
        crate::memory::vmalloc::tag_range(
            p,
            crate::memory::vmalloc::VmallocTag::ExecScratch,
        );
    }
}

/// The shared core of `execve` and the boot path.
///
/// Looks up `path`, reads it, resolves its `PT_INTERP`, creates an address
/// space, installs it, and maps the image. On success the caller must enter
/// `loaded.entry_point` / `loaded.stack_top`; on failure `loaded.old_cr3` has
/// been restored and the caller should report `err.errno()`.
///
/// CR3 is installed here because the segments are mapped into the *current*
/// address space, so it must be live before mapping. The boot path registers
/// pid 1 against the returned `new_pml4` **after** this call, which is safe
/// only because `load_image` also returns the mapping result and the boot path
/// re-installs nothing — see `exec_initrd_args` for why the registration cannot
/// simply move earlier.
/// Parses a `#!` shebang first line into (interpreter, args). Returns None if
/// there is no interpreter (e.g. `#!` with an empty line). Matches Linux: the
/// line is everything up to the first newline (or a BINPRM_BUF_SIZE cap), split
/// on whitespace; the first token is the interpreter path and the remainder are
/// passed to it as arguments.
fn parse_shebang(
    data: &[u8],
) -> Option<(
    alloc::string::String,
    alloc::vec::Vec<alloc::string::String>,
)> {
    let rest = &data[2..];
    let mut line_end = rest.len().min(256);
    if let Some(idx) = rest.iter().position(|&b| b == b'\n') {
        line_end = idx;
    }
    let mut line = &rest[..line_end];
    while let Some(&b) = line.last() {
        if b == b' ' || b == b'\t' || b == b'\r' {
            line = &line[..line.len() - 1];
        } else {
            break;
        }
    }
    let mut toks: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
    let mut start: Option<usize> = None;
    for (i, &b) in line.iter().enumerate() {
        if b == b' ' || b == b'\t' {
            if let Some(s) = start.take() {
                toks.push(alloc::string::String::from_utf8_lossy(&line[s..i]).into_owned());
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start.take() {
        toks.push(alloc::string::String::from_utf8_lossy(&line[s..]).into_owned());
    }
    if toks.is_empty() {
        return None;
    }
    let interp = toks.remove(0);
    Some((interp, toks))
}

pub fn load_image(
    path: &str,
    argv: &[&str],
    envs: &[&str],
    register: impl FnOnce(PhysAddr),
) -> Result<(LoadedImage, ExecScratch), (LoadError, u64)> {
    let vnode = crate::fs::lookup(path).ok_or((LoadError::NoSuchFile, 0))?;
    let file_inode = crate::fs::vfs::vnode_cache_id(&vnode);
    if let Some(err) = mount_noexec_error(path) {
        return Err(err);
    }

    // Only an executable file may be run: the caller needs `x` in its class
    // (root bypasses via CAP_DAC_READ_SEARCH). A directory, a device, or a
    // file without any execute bit is refused with EACCES, as on Linux. The
    // same rule is applied to the interpreter below.
    if let crate::fs::vfs::VNode::FsNode { node, .. } = &vnode {
        if let Some(creds) = crate::fs::perm::current_creds() {
            let perms = crate::fs::perm::perms_of(&**node);
            if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Execute)
                .is_allow()
            {
                return Err((
                    LoadError::PermissionDenied,
                    crate::syscalls::EACCES,
                ));
            }
        }
    }

    // Fast demand-paged path: parse headers only (small reads, BEFORE CR3
    // switch) and map PT_LOAD segments as file-backed demand-paged VMAs via
    // `load_elf_demand`. This avoids reading huge binaries (e.g. Chromium /
    // Firefox) into vmalloc on every execve. Static PIE (ET_DYN with no
    // PT_INTERP) and non-eligible images fall through to the eager loader
    // below.
    {
        let mut shebang_buf = [0u8; 256];
        let peek_len = vnode.size().min(shebang_buf.len());
        if peek_len >= 2 && read_exact_at(&vnode, 0, &mut shebang_buf[..peek_len]).is_ok() {
            if shebang_buf[..peek_len].starts_with(b"#!") {
                let (interp_str, script_args) = match parse_shebang(&shebang_buf[..peek_len]) {
                    Some(s) => s,
                    None => return Err((LoadError::BadInterp, 0)),
                };
                let mut new_argv: Vec<String> = Vec::new();
                new_argv.push(interp_str.clone());
                new_argv.extend(script_args.iter().map(|s| s.to_string()));
                new_argv.push(path.to_string());
                if argv.len() >= 1 {
                    new_argv.extend(argv[1..].iter().map(|s| s.to_string()));
                }
                let new_argv_refs: Vec<&str> = new_argv.iter().map(|s| s.as_str()).collect();
                return load_image(&interp_str, &new_argv_refs, envs, register);
            }
        }
        if let Ok(main_img) = parse_elf_image(vnode.clone(), path) {
            let static_pie = main_img.is_dyn && main_img.interp_path.is_none();
            if !static_pie && main_img.demand_eligible() {
                let interp_res = match main_img.interp_path.as_deref() {
                    Some(ip) => {
                        let inode_node = match crate::fs::lookup(ip) {
                            Some(n) => n,
                            None => {
                                crate::tprintln!("exec: interpreter not found: {}", ip);
                                return Err((LoadError::MissingInterpreter, 0));
                            }
                        };
                        if let Some(err) = mount_noexec_error(ip) {
                            return Err(err);
                        }
                        if let crate::fs::vfs::VNode::FsNode { node, .. } = &inode_node {
                            if let Some(creds) = crate::fs::perm::current_creds() {
                                let perms = crate::fs::perm::perms_of(&**node);
                                if !crate::fs::perm::check(
                                    &perms,
                                    &creds,
                                    crate::fs::perm::Access::Execute,
                                )
                                .is_allow()
                                {
                                    return Err((
                                        LoadError::PermissionDenied,
                                        crate::syscalls::EACCES,
                                    ));
                                }
                            }
                        }
                        match parse_elf_image(inode_node, ip) {
                            Ok(img) if img.demand_eligible() => Ok(Some(img)),
                            Ok(_) => Err(ImageError::BadElf), // fall back to eager
                            Err(e) => Err(e),
                        }
                    }
                    None => Ok(None),
                };
                if let Ok(interp_img) = interp_res {
                    let new_pml4 = {
                        let mut allocator_guard = FRAME_ALLOCATOR.lock();
                        create_address_space(&mut *allocator_guard, HHDM_BASE.0)
                            .map_err(|_| (LoadError::OutOfMemory, 0))?
                    };
                    let old_cr3 = Current::root();
                    register(new_pml4);
                    // SAFETY: `new_pml4` is a freshly allocated valid kernel-half
                    // address space registered on the process above.
                    unsafe { Current::set_root(new_pml4) };
                    let mut locked_alloc = crate::memory::LockedFrameAllocator;
                    match load_elf_demand(
                        &main_img,
                        interp_img.as_ref(),
                        &mut locked_alloc,
                        argv,
                        envs,
                    ) {
                        Some((entry_point, stack_top, main_bin_end)) => {
                            return Ok((
                                LoadedImage {
                                    entry_point,
                                    stack_top,
                                    main_bin_end,
                                    new_pml4,
                                    old_cr3,
                                },
                                ExecScratch {
                                    file: Vec::new(),
                                    interp: Vec::new(),
                                },
                            ));
                        }
                        None => {
                            crate::dprintln!("[execve] demand load failed path='{}'", path);
                            // SAFETY: restore the previous CR3 on failure.
                            unsafe { Current::set_root(old_cr3) };
                            return Err((LoadError::BadElf, 0));
                        }
                    }
                }
            }
        }
    }

    // Both scratch buffers are returned to the caller, which must hold them
    // alive: `load_elf` maps segments from these slices, and the mapping reads
    // them during the call only, but keeping them owned here makes the lifetime
    // explicit rather than relying on the borrow checker to notice.
    let mut file_scratch = Vec::new();
    let mut interp_scratch = Vec::new();

    // Read the file and its interpreter BEFORE switching CR3.
    //
    // This ordering is load-bearing and was lost in an earlier version of this
    // refactor, which read them afterwards. `read_whole` dereferences
    // `VNode::FsNode`'s node to call `read_at`, and the VNode was allocated in
    // the *old* address space; after `write_cr3` the kernel is running against a
    // table set that does not yet contain those structures. The resulting fault
    // was observed as a WRONGSTACK report and a hang before the first user
    // instruction -- which looks like a scheduler problem and is not one.
    //
    // Note the register hook below therefore runs after the reads but before
    // any mapping, which is the property invariant 6 actually needs.
    let file_data: &[u8] = match read_whole(&vnode, &mut file_scratch) {
        Ok(d) => d,
        Err(e) => return Err((e, 0)),
    };
    tag_exec_scratch(file_data);

    // Shebang (`#! interpreter [args]`). Linux executes a script by running its
    // interpreter with a rewritten argv:
    //     argv = [interpreter] + [shebang_args...] + [script_path] + [argv[1..]]
    // and the interpreter itself is the ELF that is loaded. Recursing closes the
    // freshly-created VMA/scaffold cleanly because nothing has been mapped yet
    // (CR3 is still `old_cr3` here).
    if file_data.starts_with(b"#!") {
        let (interp_str, script_args) = match parse_shebang(file_data) {
            Some(s) => s,
            None => {
                // A `#!` with no valid interpreter line: Linux returns ENOEXEC.
                return Err((LoadError::BadInterp, 0));
            }
        };
        let mut new_argv: Vec<String> = Vec::new();
        // argv[0] = interpreter
        new_argv.push(interp_str.clone());
        // any args from the shebang line (`#! /bin/sh -x` -> "-x")
        new_argv.extend(script_args.iter().map(|s| s.to_string()));
        // the script path itself
        new_argv.push(path.to_string());
        // then the caller's args (argv[1..])
        if argv.len() >= 1 {
            new_argv.extend(argv[1..].iter().map(|s| s.to_string()));
        }
        let new_argv_refs: Vec<&str> = new_argv.iter().map(|s| s.as_str()).collect();
        return load_image(&interp_str, &new_argv_refs, envs, register);
    }

    let new_pml4 = {
        let mut allocator_guard = FRAME_ALLOCATOR.lock();
        create_address_space(&mut *allocator_guard, HHDM_BASE.0)
            .map_err(|_| (LoadError::OutOfMemory, 0))?
    };
    let old_cr3 = Current::root();
    // Register `new_pml4` on the process *before* switching CR3 so a timer
    // preempt between here and `load_elf` cannot restore `old_cr3`.
    register(new_pml4);
    unsafe { Current::set_root(new_pml4) };

    let interp_path = goblin::elf::Elf::parse(file_data)
        .ok()
        .and_then(|e| e.interpreter);
    let (interp_data, interp_inode): (Option<&[u8]>, Option<u64>) = match interp_path {
        Some(ip) => {
            let inode_node = match crate::fs::lookup(&ip) {
                Some(n) => n,
                None => {
                    crate::tprintln!("exec: interpreter not found: {}", ip);
                    unsafe { Current::set_root(old_cr3) };
                    return Err((LoadError::MissingInterpreter, 0));
                }
            };
            if let Some(err) = mount_noexec_error(&ip) {
                unsafe { Current::set_root(old_cr3) };
                return Err(err);
            }
            // The interpreter is executed on the process's behalf, so it needs
            // `x` too, exactly like the main binary.
            if let crate::fs::vfs::VNode::FsNode { node, .. } = &inode_node {
                if let Some(creds) = crate::fs::perm::current_creds() {
                    let perms = crate::fs::perm::perms_of(&**node);
                    if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Execute)
                        .is_allow()
                    {
                        unsafe { Current::set_root(old_cr3) };
                        return Err((
                            LoadError::PermissionDenied,
                            crate::syscalls::EACCES,
                        ));
                    }
                }
            }
            let inode = crate::fs::vfs::vnode_cache_id(&inode_node);
            match read_whole(&inode_node, &mut interp_scratch) {
                Ok(d) => {
                    // Re-borrow: `interp_scratch` is borrowed for 'a below.
                    let d: &[u8] = unsafe { core::slice::from_raw_parts(d.as_ptr(), d.len()) };
                    tag_exec_scratch(d);
                    (Some(d), inode)
                }
                Err(_) => {
                    unsafe { Current::set_root(old_cr3) };
                    return Err((LoadError::Unreadable, 0));
                }
            }
        }
        None => (None, None),
    };

    // Allocate the whole mapping without holding the global FRAME_ALLOCATOR
    // spinlock: `load_elf` / `load_image` / `apply_relocations` allocate
    // thousands of pages. Holding the guard here (`&mut *FRAME_ALLOCATOR.lock()`)
    // keeps the lock contended for the entire load — on SMP another core that
    // needs any frame spins past its budget and panics with
    // `SPIN DEADLOCK (FRAME_ALLOCATOR)`. `LockedFrameAllocator` instead locks
    // per allocation, bounding each hold to a single frame.
    let mut locked_alloc = crate::memory::LockedFrameAllocator;
    let loaded = load_elf(
        file_data,
        file_inode,
        interp_data,
        interp_inode,
        &mut locked_alloc,
        argv,
        envs,
    );

    match loaded {
        Some((entry_point, stack_top, main_bin_end)) => Ok((
            LoadedImage { entry_point, stack_top, main_bin_end, new_pml4, old_cr3 },
            // The only construction site: from here the guard is the single
            // owner of both buffers, so no caller can free one and keep the
            // other (or forget both on a divergent path).
            ExecScratch { file: file_scratch, interp: interp_scratch },
        )),
        None => {
            crate::dprintln!("[execve] BadElf path='{}' len={} head={:02x?}", path, file_data.len(), &file_data[..file_data.len().min(8)]);
            unsafe { Current::set_root(old_cr3) };
            Err((LoadError::BadElf, 0))
        }
    }
}

/// The environment the boot path hands to the first user process.
///
/// Boot-only, and deliberately not used by `execve`: a program started by
/// another program inherits its environment, and inventing variables at exec
/// time would override the caller's.
pub fn boot_environment(test_mode: bool) -> Vec<&'static str> {
    let mut envs = alloc::vec![
        "USER=root",
        "HOME=/root",
        "PATH=/bin:/usr/bin",
        "TERM=linux",
        "XDG_RUNTIME_DIR=/tmp",
        "WAYLAND_DISPLAY=wayland-0",
        "LIBSEAT_BACKEND=seatd",
        "LIBSEAT_LOG_LEVEL=debug",
        "SEATD_SOCK=/run/seatd.sock",
        "SEAT=seat0",
        "XDG_SEAT=seat0",
        "XDG_SESSION_TYPE=wayland",
    ];
    if test_mode {
        envs.push("DRAGOS_TEST_MODE=1");
    }
    envs
}

/// Locates `path`, loads it as an ELF, and transfers control to it. Does not
/// return on success.
///
/// Boot-only. There is no current thread to return to, so this registers pid 1
/// and enters user mode with `execute_and_resume` — see the module docs for why
/// this cannot simply be `execve`.
pub fn exec_initrd(path: &str, uid: u32, gid: u32) {
    exec_initrd_args(path, &[path], uid, gid);
}

/// Loads `path` and transfers control to it.
///
/// `main` relies on this *returning* when the file cannot be loaded, so that it
/// can try its next candidate.
pub fn exec_initrd_args(path: &str, argv: &[&str], uid: u32, gid: u32) {
    if exec_try(path, argv, uid, gid) {
        return;
    }
    // Loaded successfully, but control can only come back here if userspace
    // faulted and the fault unwound into this frame. Halting is correct: falling
    // out would run `main`'s next candidate and load a second image over the
    // first. This was observed happening — two `register_exec` traces and two
    // `main_entry` values in a single boot.
    loop {
        Current::halt();
    }
}

/// Attempt to load and enter `path`. Returns false only if the image could not
/// be loaded at all, which is the case `main` uses to try its next candidate.
fn exec_try(path: &str, argv: &[&str], uid: u32, gid: u32) -> bool {
    crate::dprintln!("[exec] lookup {}", path);

    // The boot path has no environment to inherit, so it supplies the default
    // set. `execve` does not use this -- see `boot_environment`.
    let envs = boot_environment(
        crate::BOOT_TEST_MODE.load(core::sync::atomic::Ordering::Relaxed),
    );

    // Invariant 6: `register_exec_thread` must run before the segments are
    // mapped, because they are recorded as VMAs against the current process.
    // `load_image` calls this hook immediately after it installs the new CR3,
    // which is before any mapping -- so the ordering holds without this
    // function having to know the address space in advance.
    //
    // It must NOT allocate an address space itself: `load_image` does that, and
    // an earlier version of this function allocated its own, leaving pid 1
    // registered against a PML4 that CR3 never pointed at. The guest then hung
    // on its first userspace entry with a WRONGSTACK diagnostic.
    match load_image(path, argv, &envs, |pml4| {
        register_exec_thread(pml4, uid, gid, path);
    }) {
        Ok((image, scratch)) => {
            if let Some(t) = crate::tasks::current_thread() {
                crate::tasks::thread_process(&t).lock().heap_brk =
                    shared::memory::address::VirtAddr(image.main_bin_end);
            }
            // Free the loader buffers before entering user mode: the segments
            // are copied by now, and `execute_and_resume` never returns on the
            // normal path -- anything still owned here would have its frame
            // abandoned and never drop (a boot-time exec-image leak, visible
            // forever in the OOM histogram as a live ExecScratch range). The
            // same reasoning as proc.rs's success tail. One guard, so both
            // buffers are freed together.
            drop(scratch);
            tprintln!("Dropping to Ring 3 at {:#X}...", image.entry_point);
            unsafe {
                execute_and_resume(image.entry_point, image.stack_top);
            }
            // Only reachable if userspace faulted and unwound back to here.
            true
        }
        Err((err, _)) => {
            // `load_image` restored the old CR3 itself on every failure path.
            tprintln!("exec: {}", err.describe());
            false
        }
    }
}
