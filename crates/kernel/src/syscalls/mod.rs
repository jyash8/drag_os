use core::{
    arch::naked_asm,
    ptr::addr_of,
    sync::atomic::{AtomicBool, Ordering},
};

use alloc::{sync::Arc, vec::Vec};


use crate::smp::with_cpu_tss;
use shared::{
    boot::boot_info::*,
    memory::{
        address::*,
        flags::*,
    },
};

use crate::arch::Arch;
use crate::sync::spinlock::SpinLock;
use crate::arch::x86_64::abi::*;
use crate::arch::x86_64::cpu::*;
use crate::arch::x86_64::msr::*;
use crate::arch::x86_64::tss::set_rsp0;
use crate::fs::*;
use crate::module;
use crate::fs::vfs::*;
use crate::interrupts::STDIN_BUFFER;
use crate::memory::FRAME_ALLOCATOR;
use crate::memory::space::*;
use crate::memory::vma::*;
use crate::tasks::*;
use crate::tprint;

// Standard POSIX error codes

// --------------------------------------------------------------------
// Submodules, each holding a domain's syscall handlers.
// --------------------------------------------------------------------
pub mod fsio;
mod mem;
mod misc;
pub(crate) use misc::ptrace_stop;
pub(crate) mod proc;
mod sig;
mod time;
pub mod epoll;
pub mod io_uring;
pub mod net;
pub mod landlock;
pub mod seccomp;

pub(crate) use proc::sys_kill;

pub use fsio::{CONSOLE_KD_MODE, CONSOLE_KB_MODE};

// --------------------------------------------------------------------
// Handler import scope for the dispatcher below.
// --------------------------------------------------------------------
use self::epoll::{sys_epoll_create1, sys_epoll_ctl, sys_epoll_wait, sys_eventfd, sys_timerfd_create, sys_timerfd_settime};
use self::io_uring::{sys_io_uring_enter, sys_io_uring_register, sys_io_uring_setup};
use crate::ipc::sysv::{sys_msgctl, sys_msgget, sys_msgsnd, sys_msgrcv, sys_shmctl, sys_shmat, sys_shmdt, sys_shmget, sys_semctl, sys_semget, sys_semop, sys_semtimedop};
use crate::keyring::{sys_add_key, sys_keyctl, sys_request_key};
use crate::ipc::mqueue::{sys_mq_getsetattr, sys_mq_notify, sys_mq_open, sys_mq_timedreceive, sys_mq_timedsend, sys_mq_unlink};
use self::fsio::{sys_access, sys_chdir, sys_fchdir, sys_chroot, sys_close, sys_close_range, sys_dup, sys_dup2, sys_faccessat, sys_faccessat2, sys_fcntl, sys_fallocate, sys_flock, sys_fstat_fd, sys_fstatat, sys_fstatfs, sys_fsync, sys_ftruncate, sys_get_fb_info, sys_getcwd, sys_getdents, sys_getdents64, sys_ioctl, sys_lseek, sys_memfd_create, sys_mkdir, sys_mkdirat, sys_mknodat, sys_mount, sys_pivot_root, sys_swapon, sys_swapoff, sys_fchmodat, sys_umask,
        sys_posix_openpt, sys_grantpt, sys_unlockpt, sys_ptsname_r, sys_open, sys_openat, sys_openat2, sys_pipe, sys_poll, sys_ppoll, sys_pread64, sys_pwrite64, sys_read, sys_sendfile, sys_readlink, sys_readlinkat, sys_readv, sys_rmdir, sys_lstat_path, sys_stat_path, sys_statfs, sys_statx, sys_sync, sys_truncate, sys_unlink, sys_unlinkat, sys_symlinkat, sys_umount2, sys_write, sys_writev, Statfs};
use self::proc::{sys_arch_prctl, sys_clone, sys_execve, sys_execveat, sys_fork, sys_pidfd_open, sys_pidfd_send_signal, sys_setfsuid, sys_setfsgid, sys_getcpu, sys_getegid, sys_geteuid, sys_getgid, sys_getgroups, sys_getpgid, sys_getpgrp, sys_getpid, sys_getppid, sys_getpriority, sys_getresgid, sys_getresuid, sys_getrlimit, sys_getrusage, sys_getsid, sys_gettid, sys_getuid, sys_prlimit64, sys_reboot, sys_rt_sigqueueinfo, sys_rt_tgsigqueueinfo, sys_set_tid_address, sys_setdomainname, sys_setgid, sys_setgroups, sys_setpgid, sys_setpriority, sys_setregid, sys_setresgid, sys_setresuid, sys_setreuid, sys_setrlimit, sys_setsid, sys_sethostname, sys_setuid, sys_tgkill, sys_tkill, sys_times, sys_uname, sys_wait4, sys_waitid_rusage};
use self::mem::{mmap_device, sys_brk, sys_cachestat, sys_madvise, sys_mincore, sys_mmap, sys_mprotect, sys_mremap, sys_mseal, sys_msync, sys_munmap, sys_process_madvise};
use self::sig::{sys_rt_sigaction, sys_rt_sigpending, sys_rt_sigtimedwait, sys_rt_sigprocmask, sys_rt_sigreturn, sys_sigaltstack};
use self::time::{sys_adjtimex, sys_alarm, sys_clock_adjtime, sys_clock_getres, sys_clock_gettime, sys_clock_nanosleep, sys_clock_settime, sys_getitimer, sys_gettimeofday, sys_nanosleep, sys_setitimer, sys_settimeofday, sys_time, sys_timer_create, sys_timer_delete, sys_timer_getoverrun, sys_timer_gettime, sys_timer_settime};
use self::misc::{sys_beep, sys_capset, sys_futex, sys_get_robust_list, sys_getrandom, sys_membarrier, sys_rseq, sys_set_robust_list, sys_sysinfo};

pub const EPERM: u64 = (-1i64) as u64;
pub const ENOENT: u64 = (-2i64) as u64;
pub const ESRCH: u64 = (-3i64) as u64;
pub const EINTR: u64 = (-4i64) as u64;
pub const EIO: u64 = (-5i64) as u64;
pub const E2BIG: u64 = (-7i64) as u64;
pub const ENOEXEC: u64 = (-8i64) as u64;
pub const EBADF: u64 = (-9i64) as u64;
pub const ECHILD: u64 = (-10i64) as u64;
pub const EAGAIN: u64 = (-11i64) as u64;
pub const ENOMEM: u64 = (-12i64) as u64;
pub const EACCES: u64 = (-13i64) as u64;
pub const EFAULT: u64 = (-14i64) as u64;
pub const EBUSY: u64 = (-16i64) as u64;
pub const EEXIST: u64 = (-17i64) as u64;
pub const ENOTBLK: u64 = (-15i64) as u64;
pub const ENODEV: u64 = (-19i64) as u64;
pub const ENOTDIR: u64 = (-20i64) as u64;
pub const EISDIR: u64 = (-21i64) as u64;
pub const EINVAL: u64 = -22i64 as u64;
pub const EROFS: u64 = (-30i64) as u64;
pub const ENOTTY: u64 = (-25i64) as u64;
pub const EPIPE: u64 = (-32i64) as u64;
pub const ESPIPE: u64 = (-29i64) as u64;
pub const ERANGE: u64 = (-34i64) as u64;
pub const ENODATA: u64 = (-61i64) as u64;
pub const EOVERFLOW: u64 = (-75i64) as u64;
pub const ENOSYS: u64 = (-38i64) as u64;
pub const ENOTEMPTY: u64 = (-39i64) as u64;
pub const EXDEV: u64 = (-18i64) as u64;
pub const ELOOP: u64 = (-40i64) as u64;
pub const ECONNREFUSED: u64 = (-111i64) as u64;
pub const ENOTSOCK: u64 = (-88i64) as u64;
pub const ENOTSUP: u64 = (-52i64) as u64;
pub const EOPNOTSUPP: u64 = (-95i64) as u64;
pub const EPROTONOSUPPORT: u64 = (-93i64) as u64;
pub const EADDRINUSE: u64 = (-98i64) as u64;
pub const ENOTCONN: u64 = (-107i64) as u64;
pub const EINPROGRESS: u64 = (-115i64) as u64;
pub const EALREADY: u64 = (-114i64) as u64;
pub const EDESTADDRREQ: u64 = (-89i64) as u64;
pub const EAFNOSUPPORT: u64 = (-97i64) as u64;
pub const ENETUNREACH: u64 = (-101i64) as u64;
pub const ETIMEDOUT: u64 = (-110i64) as u64;

pub const SYS_READ: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_OPEN: u64 = 2;
pub const SYS_CLOSE: u64 = 3;

pub const AT_FDCWD: i32 = -100;

// TEMP-DIAG (ENOSYS audit): log each syscall number that returns -ENOSYS
// exactly once per boot, so a Firefox run shows which unimplemented
// numbers it actually probes instead of speculating from the full
// ~122-number unknown list. Delete this block and its two call sites in
// `syscall_rust_handler` after the FF audit run; not a permanent
// feature. Precedent: RAWSPIN-DIAG in `arch/sync/spinlock.rs`.
// Numbers >= 512 are not tracked (in-use x86-64 numbers end well below
// that, apart from the dispatched pty 622+ range).
static ENOSYS_SEEN: [AtomicBool; 512] = [const { AtomicBool::new(false) }; 512];

fn enosys_trace(nr: u64) {
    // Claim-then-print: only the first caller for a given nr logs.
    // `fault_tid()` is the lock-free tid accessor (per-CPU stash, else
    // the immutable id off the atomic current pointer) -- no SCHEDULER,
    // PROCESS_TABLE, or Thread lock is taken here, and it runs only on
    // the winning first hit. Steady-state cost after that is one array
    // load + compare.
    if (nr as usize) < ENOSYS_SEEN.len()
        && !ENOSYS_SEEN[nr as usize].swap(true, Ordering::Relaxed)
    {
        crate::dprintln!("[enosys] nr={} tid={}", nr, crate::tasks::fault_tid());
    }
}

#[repr(align(16))]


#[repr(C)]
#[derive(Default)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_nlink: u64,
    pub st_mode: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub __pad0: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atime: u64,
    pub st_atime_nsec: u64,
    pub st_mtime: u64,
    pub st_mtime_nsec: u64,
    pub st_ctime: u64,
    pub st_ctime_nsec: u64,
    pub __unused: [i64; 3],
}

#[repr(C)]
#[derive(Default)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

pub fn init_syscalls() {
    unsafe {
        // Enable System Call Extensions (SCE, bit 0) and No-Execute (NXE, bit 11) in EFER
        let efer = rdmsr(IA32_EFER);
        wrmsr(IA32_EFER, efer | 1 | (1 << 11));

        // Configure the STAR register (Segment Selectors)
        // Bits 32-47: Kernel Base (0x08 - KERNEL_CODE_SELECTOR)
        // Bits 48-63: User Base (0x10, so sysret loads SS=0x18|3=0x1B and CS=0x20|3=0x23)
        let star = (0x10 << 48) | (0x08 << 32);
        wrmsr(IA32_STAR, star);

        // Configure LSTAR (The kernel function to jump to)
        let lstar = syscall_entry as *const () as u64;
        wrmsr(IA32_LSTAR, lstar);

        // Configure SFMASK (Flags to clear upon syscall)
        // We mask out bit 9 (Interrupt Enable) so hardware interrupts
        // don't fire while we are in the middle of our syscall logic,
        // and bit 10 (DF): the kernel ABI is DF=0 (compiler-rt
        // memcpy uses std/cld for its backward path; a tick landing
        // in that window saves DF=1 into the thread frame, and every
        // later resume re-enters forward string ops with DF=1,
        // writing DOWNWARD over the saved frame below -- the
        // framezero rip=0 corruption, ffh_v28/v30b). sysret restores
        // the user DF from R11, so userspace is unaffected.
        // Mask IF|DF|TF|AC on syscall entry (Linux masks
        // TF|DF|IF|AC|NT). TF matters: a user single-stepping over the
        // `syscall` instruction must trap AFTER sysret, not at the first
        // instruction of syscall_entry (CS=0x08 but user RSP/GS - the #DB
        // handler would misread it as a kernel context).
        // Mask IF|DF|TF|AC on syscall entry (Linux masks
        // TF|DF|IF|AC|NT). TF matters: a user single-stepping over the
        // `syscall` instruction must trap AFTER sysret, not at the first
        // instruction of syscall_entry (CS=0x08 but user RSP/GS - the #DB
        // handler would misread it as a kernel context).
        wrmsr(IA32_FMASK, 0x40700);

        // Boot-time default syscall stack. This is NOT shared per-core: it is
        // only valid until the first thread is dispatched, at which point every
        // CPU's CpuState.kernel_stack is overwritten with that thread's own
        // per-thread `syscall_stack_top` (see smp::timer_tick_on_core /
        // run_thread_on_core). Two CPUs never run syscalls on this stack.
        let stack_top = addr_of!(SYSCALL_STACK) as u64 + SYSCALL_STACK_SIZE as u64;
        crate::smp::with_cpu_state(|state| state.kernel_stack = stack_top);

        let gs_base = crate::smp::with_cpu_state_ref(|state| state as *const _ as u64);
        wrmsr(IA32_KERNEL_GS_BASE, gs_base);
    }
}

/// Bytes reserved below `CpuState.kernel_stack` at syscall entry so the entry
/// push block never reuses the top-of-stack slot that `Thread.stack_ptr`
/// caches a user `CpuContext` in (`[ktop - THREAD_FRAME_SIZE, ktop)` -- the
/// hardware ring-transition landing pad, which the CPU itself writes on every
/// user->kernel entry). The entry's own frame lives below the reservation, so
/// the cached context is not clobbered while a syscall frame is live; the
/// task's live frame is at the current `rsp`, not at a fixed cached slot.
/// Shared by the asm in `syscall_entry` and `SYSCALL_ENTRY_RFLAGS_OFF`.
const SYSCALL_ENTRY_RESERVE: u64 = crate::tasks::THREAD_FRAME_SIZE as u64;

/// Offset from `kernel_stack_top` down to the user-RFLAGS word of the live
/// syscall-entry frame. `syscall_entry` reserves `SYSCALL_ENTRY_RESERVE`
/// bytes and then pushes, in order, user RSP, alignment padding, user RIP and
/// user RFLAGS -- 4 words -- so RFLAGS is the topmost of them. The PTRACE
/// single-step hook ORs TF into exactly this word; deriving it here (instead
/// of hand-writing an offset) keeps a frame-layout change a compile-time
/// change of both the asm and the hook.
const SYSCALL_ENTRY_RFLAGS_OFF: u64 = SYSCALL_ENTRY_RESERVE + 4 * 8;

#[unsafe(naked)]
pub extern "C" fn syscall_entry() {
    naked_asm!(
        "swapgs",
        "mov gs:[8], rsp",
        "mov rsp, gs:[0]",
        // Reserve the cached top-of-stack CpuContext slot (Thread.stack_ptr)
        // before pushing: the entry frame must sit below it, never on it.
        "sub rsp, {reserve}",
        "mov gs:[16], rcx",
        "mov gs:[24], r11",
        "push qword ptr gs:[8]", // User RSP
        "push 0",                // Alignment padding
        "push rcx",              // User RIP
        "push r11",              // User RFLAGS
        // Save caller-saved registers that Linux sysv64 ABI expects to be preserved
        "push rdi",
        "push rsi",
        "push rdx",
        "push r8",
        "push r9",
        "push r10",
        "push 0", // padding
        "push r15",
        "push r14",
        "push r13",
        "push r12",
        "push rbp",
        "push rbx",
        "push r9", // arg6 (on stack for syscall_rust_handler 7th argument)
        // --- THE SYSCALL SHUFFLE ---
        "mov r9, r8",   // arg5 (was in r8)
        "mov r8, r10",  // arg4 (syscall uses r10, we move it to r8)
        "mov rcx, rdx", // arg3 (was in rdx)
        "mov rdx, rsi", // arg2 (was in rsi)
        "mov rsi, rdi", // arg1 (was in rdi)
        "mov rdi, rax", // sys_no (was in rax, now it's arg 1!)
        "call syscall_rust_handler",
        "add rsp, 8",   // pop arg6
        // ===========================
        // normal_return:
        // Restore callee-saved registers
        "pop rbx",
        "pop rbp",
        "pop r12",
        "pop r13",
        "pop r14",
        "pop r15",
        "add rsp, 8",   // pop padding
        // Restore caller-saved registers
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop r11",
        "pop rcx",
        "add rsp, 8",   // Remove Alignment padding
        "pop qword ptr gs:[8]", // Restore User RSP
        // Give back the reservation: rsp is back at kernel_stack_top, the
        // exact pre-entry value (the naked tail owns no Rust frame).
        "add rsp, {reserve}",
        "mov rsp, gs:[8]",
        "swapgs",
        "sysretq",
        reserve = const SYSCALL_ENTRY_RESERVE,
    );
}

#[repr(C)]
pub struct CpuState {
    pub kernel_stack: u64, // Offset 0
    pub user_stack: u64,   // Offset 8
    pub user_rip: u64,     // Offset 16
    pub user_rflags: u64,  // Offste 24
    pub fpu_scratch: [u8; 512],
    // PCID shootdown state (appended after fpu_scratch: asm only touches
    // offsets 0..32 above). active_mm_cr3 = phys PML4 currently loaded
    // for user mode on this CPU (0 = kernel); pcid_gen[pcid & 63] holds
    // the last (pcid<<48 | gen) validity tag seen on this CPU.
    pub active_mm_cr3: u64,
    pub pcid_gen: [u64; 64],
    /// TSC deadline of the current preemption slice on this CPU
    /// (0 = none set; AP timer rearms to it, Ferrite set_slice_end).
    pub slice_end_tsc: u64,
    /// TSC deadline currently programmed in this CPU's LAPIC timer
    /// (0 = none/fired). Rearm skips the MSR write when the desired
    /// deadline is not earlier (Ferrite reprogram_local): an early
    /// wake is harmless; the MSR write is a VM exit under KVM.
    pub timer_armed_tsc: u64,
    /// >0 while this CPU is inside a TLB shootdown wait: the timer
    /// tick still runs (accounting, IPIs land) but must not schedule
    /// away — a nested fault on this CPU would re-enter the
    /// shootdown lock (same-CPU reentry) mid-wait.
    pub no_preempt: u64,
    /// Lock-free current-thread data pointer (Arc data ptr of the
    /// installed ThreadHandle, null when the slot is empty or mid-
    /// transition). tasks::current_thread fast path (Ferrite
    /// current() shape; GS-relative asm load deferred). Appended
    /// last: asm touches only offsets 0..32 above.
    pub current_data: core::sync::atomic::AtomicPtr<crate::sync::spinlock::SpinLock<crate::tasks::Thread>>,
    /// This CPU's kernel index (self_cpu validation for GS-relative
    /// current loads: gs:[off] must belong to the LAPIC-derived CPU).
    pub self_cpu: u64,
    /// CPU_STATE_MAGIC when this CpuState is live (GS validation).
    pub magic: u64,
}

/// Magic marking a live per-CPU CpuState (GS-relative load validation).
pub const CPU_STATE_MAGIC: u64 = 0x5354_4137_4543_5055;

pub const SYSCALL_STACK_SIZE: usize = 16384;
pub static mut SYSCALL_STACK: [u8; SYSCALL_STACK_SIZE] = [0; SYSCALL_STACK_SIZE];

pub static mut CPU_STATE: CpuState = CpuState {
    kernel_stack: 0,
    user_stack: 0,
    user_rip: 0,
    user_rflags: 0,
    fpu_scratch: [0; 512],
    active_mm_cr3: 0,
    pcid_gen: [0; 64],
    slice_end_tsc: 0,
    timer_armed_tsc: 0,
    no_preempt: 0,
    current_data: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
    self_cpu: 0,
    magic: CPU_STATE_MAGIC,
};

// The shell's register state while a user program runs (saved/restored by
// cpu.rs execute_and_resume/return_to_shell). Offsets match the asm.
#[repr(C)]
pub struct ShellCtx {
    pub rbx: u64, // Offset 0x00
    pub rbp: u64, // Offset 0x08
    pub r12: u64, // Offset 0x10
    pub r13: u64, // Offset 0x18
    pub r14: u64, // Offset 0x20
    pub r15: u64, // Offset 0x28
    pub rsp: u64, // Offset 0x30
    pub rip: u64, // Offset 0x38
}

pub static mut SHELL_CTX: ShellCtx = ShellCtx {
    rbx: 0,
    rbp: 0,
    r12: 0,
    r13: 0,
    r14: 0,
    r15: 0,
    rsp: 0,
    rip: 0,
};

// -----------------------------------------------------------------------------
// Per-syscall handlers. Each handler takes only the arguments it needs and
// returns the raw syscall return value (positive count, 0, or negated errno).
// Handlers that never return to the dispatcher use `-> !`.
// -----------------------------------------------------------------------------

/// Decide whether the calling process may read its controlling terminal, and
/// stop it with `SIGTTIN` if not.
///
/// Linux: a process in a *background* process group that reads its controlling
/// terminal gets `SIGTTIN` (or `EIO` if it is blocked/ignored/orphaned). This
/// is what keeps a background job from stealing the terminal's input, and tmux
/// and zellij both rely on it to implement "stop me when I try to read".
///
/// Returns `true` if the read may proceed. `false` means a `SIGTTIN` was
/// queued for the process group and the caller must abandon this read — it
/// must *not* return an error, because the process is about to be stopped and
/// the syscall will not resume until `SIGCONT`.
///
/// A process in the foreground group, or one with no controlling terminal, is
/// always allowed: there is nothing to arbitrate against.
pub fn tty_read_permitted(vt: u16) -> bool {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return true,
    };
    let (ctty_vt, pgid) = {
        let proc = t.lock().process.clone();
        let p = proc.lock();
        (p.ctty_vt, p.pgid as i32)
    };
    // No controlling terminal => no foreground group to be in the background of.
    if ctty_vt == 0 {
        return true;
    }
    let target = if vt == 0 { ctty_vt } else { vt };
    // `get_fg_pgid` falls back to `open_pgid` when no `tcsetpgrp` has run yet,
    // so a lone shell on a fresh VT is still considered foreground.
    let fg = crate::tty::get_fg_pgid(target);
    if fg == 0 || fg == pgid {
        return true;
    }
    // Orphans are allowed to read (Linux EIO case collapsed to "allow"):
    // a stopped-then-continued job whose group leader is gone would otherwise
    // deadlock against a terminal nobody owns.
    crate::tasks::stop_self_for_tty_io(crate::arch::x86_64::abi::SIGTTIN);
    false
}

/// Write-side counterpart of [`tty_read_permitted`]: `SIGTTOU` for a background
/// process group writing its controlling terminal -- but only under the same
/// conditions Linux's n_tty job_control uses:
///
/// - `TOSTOP` must be set in the terminal's c_oflag; without it a background
///   write is allowed (the default). Applying the stop unconditionally made a
///   daemon's console output vanish: login's prompt to /dev/tty0 was written
///   from a background process group and silently dropped (write returned
///   Ok(0)), so the login screen never appeared.
/// - `/dev/console` (and the console alias) is exempt: Linux's job_control
///   returns 0 for redirected console writes.
///
/// `tcsetpgrp` still raises SIGTTOU unconditionally of TOSTOP in its own
/// path -- that is a different syscall, not this check.
/// TEMP-DIAG: pids whose syscalls are traced (set at exec of firefox and
/// its children; 0 = free slot).
pub static TRACE_PIDS: [core::sync::atomic::AtomicU64; 3] = [
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
];
/// TEMP-DIAG (network-service launch): pid of the most recent process that
/// exec'd `/proc/self/exe` (armed at exec completion by proc.rs).
pub static TRACE_NET_PID: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

// TEMP-DIAG (child exit fate): per-thread ring of the last syscall entries.
// Dumped by sys_exit_group so a clean child exit names the syscalls of every
// thread in the process before it dies.
const SYS_RING_SLOTS: usize = 256;
const SYS_RING_LEN: usize = 24;
struct SysRingSlot {
    tid: core::sync::atomic::AtomicU64,
    seq: core::sync::atomic::AtomicU64,
    entries: [core::sync::atomic::AtomicU64; SYS_RING_LEN * 4],
}
impl SysRingSlot {
    const fn new() -> Self {
        Self {
            tid: core::sync::atomic::AtomicU64::new(0),
            seq: core::sync::atomic::AtomicU64::new(0),
            entries: [const { core::sync::atomic::AtomicU64::new(0) }; SYS_RING_LEN * 4],
        }
    }
}
static SYS_RINGS: [SysRingSlot; SYS_RING_SLOTS] = [const { SysRingSlot::new() }; SYS_RING_SLOTS];

fn sys_ring_slot(tid: u64, claim: bool) -> Option<&'static SysRingSlot> {
    use core::sync::atomic::Ordering;
    let mut fallback: Option<&'static SysRingSlot> = None;
    for s in &SYS_RINGS {
        let k = s.tid.load(Ordering::Relaxed);
        if k == tid {
            return Some(s);
        }
        if k == 0 && fallback.is_none() {
            fallback = Some(s);
        }
    }
    if claim {
        if let Some(s) = fallback {
            if s.tid
                .compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Some(s);
            }
            // Lost the race; retry lookup.
            return sys_ring_slot(tid, false);
        }
    }
    None
}

fn sys_ring_record(tid: u64, sys_no: u64, a1: u64, a2: u64, a3: u64) {
    use core::sync::atomic::Ordering;
    if let Some(s) = sys_ring_slot(tid, true) {
        let idx = (s.seq.fetch_add(1, Ordering::Relaxed) as usize) % SYS_RING_LEN;
        s.entries[idx * 4 + 0].store(sys_no, Ordering::Relaxed);
        s.entries[idx * 4 + 1].store(a1, Ordering::Relaxed);
        s.entries[idx * 4 + 2].store(a2, Ordering::Relaxed);
        s.entries[idx * 4 + 3].store(a3, Ordering::Relaxed);
    }
}

pub(crate) fn sys_ring_dump_pid(pid: u64) {
    use core::sync::atomic::Ordering;
    let tids = match crate::tasks::current_thread() {
        Some(t) => {
            let proc = t.lock().process.clone();
            let p = proc.lock();
            if p.pid != pid {
                Vec::new()
            } else {
                p.threads.keys().copied().collect::<alloc::vec::Vec<u64>>()
            }
        }
        None => Vec::new(),
    };
    for tid in tids {
        if let Some(s) = sys_ring_slot(tid, false) {
            let seq = s.seq.load(Ordering::Relaxed);
            let n = core::cmp::min(seq as usize, SYS_RING_LEN);
            let start = seq as usize;
            for i in (start.saturating_sub(n))..start {
                #[cfg(feature = "trace_syscalls")]
                {
                    let o = (i % SYS_RING_LEN) * 4;
                    crate::dprintln!(
                        "[exg-ring] pid={} tid={} nr={} a1={:#x} a2={:#x} a3={:#x}",
                        pid,
                        tid,
                        s.entries[o].load(Ordering::Relaxed),
                        s.entries[o + 1].load(Ordering::Relaxed),
                        s.entries[o + 2].load(Ordering::Relaxed),
                        s.entries[o + 3].load(Ordering::Relaxed)
                    );
                }
                #[cfg(not(feature = "trace_syscalls"))]
                let _ = i;
            }
        }
    }
}

pub fn tty_write_permitted(vt: u16) -> bool {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return true,
    };
    let (ctty_vt, pgid) = {
        let proc = t.lock().process.clone();
        let p = proc.lock();
        (p.ctty_vt, p.pgid as i32)
    };
    if ctty_vt == 0 {
        return true;
    }
    let target = if vt == 0 { ctty_vt } else { vt };
    // Linux n_tty job_control: only a TOSTOP terminal stops background
    // writers; and never the console itself.
    const TOSTOP: u32 = 0x100;
    if crate::tty::termios(target).c_oflag & TOSTOP == 0 {
        return true;
    }
    let fg = crate::tty::get_fg_pgid(target);
    if fg == 0 || fg == pgid {
        return true;
    }
    crate::tasks::stop_self_for_tty_io(crate::arch::x86_64::abi::SIGTTOU);
    false
}

/// Read from the VT named by `vt` (0 = the active one) through the line
/// discipline.
///
/// This replaces the old single global queue. Each VT has its own input queue,
/// so a program holding /dev/tty3 drains VT 3's keystrokes and no one else's.
pub fn read_tty_vt(vt: u16, slice: &mut [u8]) -> Result<usize, u64> {
    let nonblock = match crate::tasks::current_thread() {
        Some(t) => { let proc = t.lock().process.clone(); proc.lock().files.lock().stdin_nonblock }
        None => false,
    };
    // Background read attempt: the process is marked stopped above. Park, so the
    // read behaves as if there were no input until SIGCONT releases it (see
    // `stop_self_for_tty_io` for why the stop is applied inline rather than
    // delivered as a queued signal).
    if !tty_read_permitted(vt) {
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Keyboard);
    }
    loop {
        match crate::tty::read(vt, slice) {
            // Data, or EOF. `read_tty` distinguishes the two; a 0 with no data
            // is only possible for EOF, because an empty queue returns `Empty`.
            crate::tty::ReadOutcome::Data(n) => return Ok(n),
            crate::tty::ReadOutcome::Eof => return Ok(0),
            crate::tty::ReadOutcome::Empty => {
                if nonblock {
                    return Err(EAGAIN);
                }
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::Keyboard);
            }
        }
    }
}

/// Kept for callers that do not care which VT (fd 0 fallback paths).
pub fn read_stdin_internal(slice: &mut [u8]) -> Result<usize, u64> {
    read_tty_vt(0, slice)
}



fn with_current_process<T>(f: impl FnOnce(&mut Process) -> T) -> T {
    let t = crate::tasks::current_thread().expect("syscall with no current thread");
    let proc = t.lock().process.clone();
    let result = f(&mut proc.lock());
    crate::arch::x86_64::cpu::cli();
    result
}

pub fn sys_sched_yield() -> u64 {
    unsafe {
        core::arch::asm!("sti", "int 0x81");
    }
    0
}

/// Callee-saved registers passed through from `syscall_entry`, for handlers
/// that build a child kernel stack (clone/fork/execve).
#[derive(Clone, Copy)]
struct SyscallRegs {
    rbx: u64,
    rbp: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    user_rip: u64,
    user_rflags: u64,
    user_stack: u64,
}

/// PTRACE_SYSCALL boundary stop: when the current process is traced,
/// record the syscall-info snapshot on this thread and stop with
/// SIGTRAP until the tracer continues us. No-op when untraced.
/// Called at handler entry (after sti, before seccomp/dispatch) and
/// at exit (result known, before the return-to-user tail); no locks
/// are held at either call site.
fn ptrace_syscall_boundary(entry: bool, sys_no: u64, args: [u64; 6], rip: u64, sp: u64, ret: i64) {
    let Some(t) = crate::tasks::current_thread() else {
        return;
    };
    let proc = t.lock().process.clone();
    let traced = {
        let p = proc.lock();
        p.tracer_pid != 0 && p.ptrace_syscall_mode
    };
    if !traced {
        return;
    }
    {
        let mut g = t.lock();
        if entry {
            g.syscall_info_op = 1;
            g.syscall_info_nr = sys_no;
            g.syscall_info_args = args;
            g.syscall_info_rip = rip;
            g.syscall_info_sp = sp;
        } else {
            g.syscall_info_op = 2;
            g.syscall_info_ret = ret;
        }
    }
    {
        let mut p = proc.lock();
        p.ptrace_syscall_stop = true;
    }
    misc::ptrace_stop(&proc, crate::arch::x86_64::abi::SIGTRAP);
    crate::tasks::park_until_stopped_cleared(|| {
        !proc.lock().stopped.load(core::sync::atomic::Ordering::Acquire)
    });
}

/// Linux `pos_from_hilo()` (fs/read_write.c): preadv2/pwritev2 receive a
/// 64-bit file offset split across two argument registers (`pos_l`,
/// `pos_h`). glibc's `LO_HI_LONG` passes the whole value in `pos_l` and
/// its high half in `pos_h`, so OR-ing the halves is exact for both that
/// shape and a raw caller that splits at 32 bits.
/// `(pos_l, pos_h) == (u64::MAX, u64::MAX)` (offset -1) reconstructs to -1,
/// which the handlers read as "use and advance the file cursor".
///
/// The plain preadv/pwritev arms (295/296) deliberately do not use this:
/// upstream's pos_from_hilo() double-shifts, so on 64-bit `pos_h` is
/// ignored entirely and raw 4-argument callers leave it undefined.
fn pos_from_hilo(pos_l: u64, pos_h: u64) -> i64 {
    ((pos_h << 32) | pos_l) as i64
}

/// Resolve an fd to a V4L2 video node's per-open state, if it is one.
///
/// `/dev/video<N>` is a `VNode::FsNode` payload (`videodev::VideoNode`), so
/// the mmap dispatcher finds it by downcast rather than by a `VNode` arm --
/// the same pattern the ioctl/poll arms use. The fd walk mirrors the
/// DRM/FB device check in the `9 =>` mmap arm.
fn video_node_from_fd(fd: u32) -> Option<crate::drivers::media::videodev::VideoFileHandle> {
    let t = crate::tasks::current_thread()?;
    let proc = t.lock().process.clone();
    let p = proc.lock();
    let of = p.files.lock().fd_table.get(fd as usize).cloned().flatten()?;
    drop(p);
    let g = of.lock();
    let VNode::FsNode { node, .. } = &g.vnode else {
        return None;
    };
    node.as_any()
        .downcast_ref::<crate::drivers::media::videodev::VideoNode>()
        .map(|v| v.file().clone())
}

/// Re-dispatch the syscall recorded in a restart block. Mirrors the
/// dispatcher arms for exactly the set [`crate::tasks::syscall_restartable`]
/// admits; the debug assert catches that set growing without this table,
/// and `_ => EINTR` is Linux's answer for a block with no restart function.
/// The argument casts are copied verbatim from the arms so the two stay
/// type-identical.
fn restart_reissue(nr: u64, a: [u64; 6]) -> u64 {
    debug_assert!(crate::tasks::syscall_restartable(nr));
    match nr {
        0 => sys_read(a[0] as usize, a[1] as *mut u8, a[2] as usize),
        1 => sys_write(a[0] as usize, a[1] as *const u8, a[2] as usize),
        17 => sys_pread64(a[0] as usize, a[1], a[2] as usize, a[3] as u64),
        18 => sys_pwrite64(a[0] as usize, a[1], a[2] as usize, a[3] as u64),
        19 => sys_readv(a[0] as usize, a[1] as *const [u64; 2], a[2]),
        20 => sys_writev(a[0] as usize, a[1] as *const [u64; 2], a[2]),
        61 => sys_wait4(a[0] as i64, a[1] as *mut i32, a[2] as u32, a[3]),
        247 => sys_waitid_rusage(a[0] as u32, a[1] as u32, a[2], a[3] as u32, a[4]),
        72 => sys_fcntl(a[0] as usize, a[1], a[2]),
        73 => sys_flock(a[0] as usize, a[1] as i32),
        202 => sys_futex(
            a[0] as *mut u32,
            a[1] as i32,
            a[2] as u32,
            a[3],
            a[4] as *mut u32,
            a[5] as u32,
        ),
        449 => misc::sys_futex_waitv(a[0], a[1] as u32, a[2] as u32, a[3], a[4] as i32),
        455 => misc::sys_futex_wait(a[0], a[1], a[2], a[3] as u32, a[4], a[5] as i32),
        43 => net::sys_accept4(a[0], a[1], a[2], 0),
        288 => net::sys_accept4(a[0], a[1], a[2], a[3]),
        45 => net::sys_recvfrom(a[0], a[1], a[2], a[3], a[4], a[5]),
        47 => net::sys_recvmsg(a[0], a[1], a[2] as u64),
        35 => sys_nanosleep(a[0], a[1]),
        230 => sys_clock_nanosleep(a[0] as i32, a[1] as i32, a[2], a[3]),
        _ => EINTR,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn syscall_rust_handler(
    sys_no: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
    arg6: u64,
    rbx: u64,
    rbp: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
) -> u64 {
    let (user_rip, user_rflags, user_stack) =
        crate::smp::with_cpu_state_ref(|s| (s.user_rip, s.user_rflags, s.user_stack));
    let regs = SyscallRegs {
        rbx,
        rbp,
        r12,
        r13,
        r14,
        r15,
        user_rip,
        user_rflags,
        user_stack,
    };

    // ponytail: single current_thread() per entry (was two clones plus up to
    // three process locks): zombie check, last-syscall record (NMI hang
    // dumps), and the verbose pid all ride one clone + one write-back.
    // IF=0 here (no preemption) and CPU-local current is exclusively ours,
    // so the write-back cannot clobber anything.
    //
    // `pending_seen` is captured here so the exit path can decide whether to
    // run `apply_pending_signals_sync` without a second `current_thread()`
    // clone: a stop or fatal signal that was already queued when the syscall
    // was entered must take effect before we return to user mode (see the
    // function for why the tick path alone is insufficient).
    let mut pending_seen = false;
    if let Some(t) = crate::tasks::current_thread() {
        let (is_zombie, _pid, pending) = {
            let (proc, t_pending, t_sigmask) = {
                let g = t.lock();
                (g.process.clone(), g.pending, g.sigmask)
            };
            let p = proc.lock();
            (
                p.status == ProcessStatus::Zombie,
                p.pid,
                (t_pending | p.pending) & !t_sigmask,
            )
        };
        pending_seen = pending != 0;
        if sys_no != 60 && sys_no != 231 && is_zombie {
            crate::tasks::exit_current_thread(0);
        }
        let _tid = t.lock().id;
        let mut g = t.lock();
        g.last_syscall_nr = sys_no;
        // Snapshot user GPRs (CpuContext slot order) for synchronous signal
        // delivery on syscall exit (deliver_self_signal_sync). Params here
        // are post-shuffle: arg1=user rdi, arg2=user rsi, arg3=user rdx,
        // arg4=user r10, arg5=user r8, arg6=user r9; rcx=user RIP and
        // r11=user RFLAGS live in CpuState.
        g.syscall_user_rsp = user_stack;
        g.syscall_user_regs = [
            sys_no,      // rax
            rbx,         // rbx
            user_rip,    // rcx
            arg3,        // rdx
            arg2,        // rsi
            arg1,        // rdi
            rbp,         // rbp
            arg5,        // r8
            arg6,        // r9
            arg4,        // r10
            user_rflags, // r11
            r12,         // r12
            r13,         // r13
            r14,         // r14
            r15,         // r15
        ];
        drop(g);
    }

    // Enable hardware interrupts for the syscall body so TLB shootdown IPIs
    // and timer ticks can be serviced during long syscalls (e.g. fork/execve).
    // SpinLocks already mask interrupts via cli/sti. We re-disable interrupts
    // before returning to `syscall_entry` so `mov rsp, gs:[8]; swapgs; sysretq`
    // remains atomic.
    crate::arch::x86_64::cpu::sti();

    // PTRACE_SYSCALL entry stop: record syscall-info and stop before
    // seccomp/dispatch when this process is traced. No locks held here.
    ptrace_syscall_boundary(true, sys_no, [arg1, arg2, arg3, arg4, arg5, arg6], user_rip, user_stack, 0);

    // ── Seccomp filter evaluation ─────────────────────────────────────────
    // Evaluate all installed seccomp filters before dispatching. Fail-closed:
    // any non-ALLOW result short-circuits the syscall.
    if let Some(t) = crate::tasks::current_thread() {
        let sc_args = [arg1, arg2, arg3, arg4, arg5, arg6];
        // Entry snapshot, NOT with_cpu_state_ref: IF=1 in the syscall body,
        // so a tick could switch threads and another syscall would overwrite
        // CpuState.user_rip before this read (fork's old bug, same class).
        let sc_ip = user_rip;
        let proc = t.lock().process.clone();
        // Seccomp filters are per-thread (Linux task_struct scope): snapshot
        // them before taking the process lock (innermost per AGENTS §1).
        let seccomp_filters = t.lock().seccomp.clone();
        let mut p = proc.lock();
        let mut trap = false;
        let mut notif_listener: Option<Option<alloc::sync::Arc<seccomp::SeccompListener>>> = None;
        for filter in seccomp_filters.iter() {
            match filter.evaluate(sys_no as u32, &sc_args, sc_ip) {
                crate::syscalls::seccomp::SeccompAction::Allow => {}
                crate::syscalls::seccomp::SeccompAction::Errno(e) => {
                    drop(p);
                    return (-(e as i64)) as u64;
                }
                crate::syscalls::seccomp::SeccompAction::Trap => {
                    trap = true;
                    break;
                }
                crate::syscalls::seccomp::SeccompAction::UserNotif => {
                    notif_listener = Some(filter.listener.clone());
                    break;
                }
                crate::syscalls::seccomp::SeccompAction::KillProcess
                | crate::syscalls::seccomp::SeccompAction::KillThread => {
                    drop(p);
                    // Name the syscall that a filter killed: without this a
                    // SIGSYS death (128+31) is unattributable.
                    crate::dprintln!(
                        "[seccomp] kill syscall={} pid={}",
                        sys_no,
                        crate::tasks::get_current_pid()
                    );
                    // Terminate the process (never returns).
                    crate::tasks::exit_signal(31); // SIGSYS
                }
            }
        }
        if trap {
            // Deliver SIGSYS (31) like Linux: queue it, then run the
            // synchronous boundary — DFL dies via exit_signal, a handler
            // is delivered on the tick path. The trapped syscall itself
            // does not run; return -ENOSYS if a handler catches it.
            // Pack Linux _sigsys fields into SigInfo (decoded in tasks.rs):
            //   pid   = si_call_addr (u64 @ offset 16)
            //   value = (si_syscall as u32) | ((si_arch as u64) << 32) (@ 24, 28)
            let sigsys_val = (sys_no as u32 as u64)
                | ((seccomp::AUDIT_ARCH_X86_64 as u64) << 32);
            let info = crate::tasks::SigInfo {
                signo: 31,
                code: 1, // SYS_SECCOMP
                pid: sc_ip,
                value: sigsys_val as i64,
            };
            p.pending |= 1u64 << (31 - 1);
            p.sigqueue.push_back(info);
            drop(p);
            // signalfd: deposit a copy into every matching signalfd of
            // this process, no locks held (AGENTS.md §1; `proc` here is
            // the Arc cloned at filter evaluation above). Runs before
            // the synchronous boundary so a blocked SIGSYS is readable
            // from the signalfd even though it stays pending.
            crate::tasks::signalfd_deposit(&proc, &info);
            crate::tasks::apply_pending_signals_sync();
            // Handler case: deliver now (tick-only delivery starves
            // parked/syscall-looping threads). No-op without a
            // custom SIGSYS handler; DFL already died above.
            // IF=1 here: pass the entry snapshot explicitly instead of
            // letting delivery read a possibly-foreign CpuState.
            // Linux kernel/seccomp.c SECCOMP_RET_TRAP calls
            // syscall_rollback(current, regs) so the SIGSYS handler sees
            // the original syscall number in uc_mcontext.gregs[REG_RAX]
            // (not -ENOSYS). Both Firefox and Chromium sandbox trap
            // handlers rely on this.
            crate::tasks::deliver_self_signal_sync_at(
                sys_no, user_rip, user_stack, user_rflags,
            );
            return (-38i64) as u64; // -ENOSYS
        }
        if let Some(maybe_listener) = notif_listener {
            // USER_NOTIF: hand the syscall to the supervisor and park
            // until it responds (futex on the entry's done word —
            // race-free against SEND/close completions). No listener
            // (prctl-installed filter) or closed listener: -ENOSYS.
            let (my_pid, my_tid) = (p.pid, t.lock().id);
            let entry = maybe_listener.and_then(|l| {
                l.enqueue(
                    my_pid as u32,
                    my_tid as u32,
                    sys_no as u32,
                    seccomp::AUDIT_ARCH_X86_64,
                    sc_ip,
                    sc_args,
                )
            });
            // Listener with a queued notification is pollable: wake
            // pipe waiters so a supervisor parked in poll/epoll on the
            // listener fd rechecks (poll's watch_pipe path).
            if entry.is_some() {
                drop(p);
                crate::tasks::wake_pipe_waiters();
                let entry = entry.unwrap();
                let done_addr = seccomp::entry_done_addr(&entry);
                loop {
                    if entry.done.load(core::sync::atomic::Ordering::Acquire) != 0 {
                        break;
                    }
                    crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
                        uaddr: done_addr,
                        expected: 0,
                        deadline: u64::MAX,
                        pid: my_pid,
                        private: false,
                        bitset: u32::MAX,
                    });
                }
                let e = entry.error.load(core::sync::atomic::Ordering::Acquire);
                let v = entry.val.load(core::sync::atomic::Ordering::Acquire);
                return if e != 0 {
                    (-(e as i64)) as u64
                } else {
                    v as u64 // val is the supervisor's full 64-bit return
                };
            }
            drop(p);
            return (-38i64) as u64; // -ENOSYS: no/closed listener
        }
        drop(p);
    }

    // TEMP-DIAG (child exit fate): record syscall entry for pids >= 7.
    if crate::tasks::get_current_pid() >= 7 {
        if let Some(t) = crate::tasks::current_thread() {
            let tid = t.lock().id;
            sys_ring_record(tid, sys_no, arg1, arg2, arg3);
        }
    }
    // TEMP-DIAG (FF launcher child fate): pid7 syscall entries --
    // the launcher child exits 0 before execve; its last syscalls
    // name the failing step (launch-pipe read / close_range / poll).
    #[cfg(feature = "trace_syscalls")]
    if crate::tasks::get_current_pid() == 7 {
        static NF7: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NF7.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 300 {
            crate::dprintln!("[ff7sys] nr={} a1={:#x} a2={:#x} a3={:#x}", sys_no, arg1, arg2, arg3);
        }
    }
    // TEMP-DIAG (zygote handshake): trace the interesting syscalls of the
    // two zygote processes (pid 7, 11), entry and exit.
    #[cfg(feature = "trace_syscalls")]
    {
        let zpid = crate::tasks::get_current_pid();
        if zpid == 7 || zpid == 11 {
            if matches!(sys_no, 0 | 1 | 46 | 47 | 61 | 62 | 234 | 231 | 271 | 293) {
                static NZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NZ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 1200 {
                    crate::dprintln!(
                        "[zygosys-in] pid={} tid={} nr={} a1={:#x} a2={:#x} a3={:#x}",
                        zpid, crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0),
                        sys_no, arg1, arg2, arg3
                    );
                }
            }
        }
    }
    // Child-slot syscall ENTRY: the exit-side trace below only logs calls
    // that RETURN, so a child blocked inside a syscall was invisible (its
    // last line was the previous successful call). The last [ffsys-in]
    // without a matching [ffsys] exit is the blocking call.
    #[cfg(feature = "trace_syscalls")]
    {
        let tpid = crate::tasks::get_current_pid();
        let cslot = matches!(
            TRACE_PIDS
                .iter()
                .position(|p| p.load(core::sync::atomic::Ordering::Relaxed) == tpid),
            Some(1) | Some(2)
        );
        if cslot {
            static NI: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NI.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4000 {
                crate::dprintln!(
                    "[ffsys-in] pid={} nr={} a1={:#x} a2={:#x} a3={:#x}",
                    tpid, sys_no, arg1, arg2, arg3
                );
            }
        }
    }
    // TEMP-DIAG (network-service launch): trace every syscall of the
    // process that exec'd /proc/self/exe, entry and exit.
    #[cfg(feature = "trace_syscalls")]
    {
        let np = TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
        if np != 0 && crate::tasks::get_current_pid() == np {
            static NN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NN.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12000 {
                crate::dprintln!(
                    "[netsys-in] pid={} tid={} nr={} a1={:#x} a2={:#x} a3={:#x}",
                    np,
                    crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0),
                    sys_no, arg1, arg2, arg3
                );
            }
        }
    }
    // The syscall this return is about. `restart_syscall(2)` re-dispatches
    // a call recorded in the restart block, and the return-to-user tail
    // below must then treat the return as that call's (restart decision,
    // sleep remainder, block retirement), not as 219's.
    let mut effective_nr = sys_no;
    let result = match sys_no {
        82 => fsio::sys_rename(arg1, arg2),
        86 => fsio::sys_link(arg1, arg2),
        88 => fsio::sys_symlink(arg1, arg2),
        90 => fsio::sys_chmod(arg1, arg2 as u32),
        91 => fsio::sys_fchmod(arg1 as usize, arg2 as u32),
        92 => fsio::sys_chown(arg1, arg2 as u32, arg3 as u32),
        93 => fsio::sys_fchown(arg1 as usize, arg2 as u32, arg3 as u32),
        94 => fsio::sys_lchown(arg1, arg2 as u32, arg3 as u32),
        0 => {
            let res = if let Some(res) = epoll::try_read(arg1 as usize, arg2 as *mut u8, arg3 as usize) {
                res
            } else {
                sys_read(arg1 as usize, arg2 as *mut u8, arg3 as usize)
            };
            crate::trace!(TraceId::Syscall, "read fd={} ret={:#x}", arg1, res);
            res
        }
        1 => {
            if let Some(res) = epoll::try_write(arg1 as usize, arg2 as *const u8, arg3 as usize) {
                res
            } else {
                sys_write(arg1 as usize, arg2 as *const u8, arg3 as usize)
            }
        }
        2 => sys_open(arg1, arg2, arg3),
        3 => {
            epoll::on_close(arg1 as usize);
            sys_close(arg1 as usize)
        }
        4 => sys_stat_path(arg1, arg2 as *mut Stat),
        5 => sys_fstat_fd(arg1 as usize, arg2 as *mut Stat),
        // 6 = lstat: stat the link itself, not its target.
        6 => sys_lstat_path(arg1, arg2 as *mut Stat),
        7 => {
            let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
            crate::trace!(TraceId::Syscall, "poll tid={} nfds={} timeout={}", tid, arg2, arg3 as i32);
            let r = sys_poll(arg1 as *mut PollFd, arg2 as usize, arg3 as i32, None);
            if crate::tasks::get_current_pid() == 6 {
                static NFP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 250 {
                    crate::dprintln!("[ffpoll6] tid={} nfds={} timeout={} -> {}", tid, arg2, arg3 as i32, r as i64);
                }
            }
            r
        }
        23 => fsio::sys_select(arg1 as usize, arg2, arg3, arg4, arg5),
        270 => {
            // pselect6's sixth argument is NOT the sigset: Linux x86-64
            // passes a packed `struct { sigset_t *p; size_t size; }`
            // (fs/select.c `sigset_argpack`). set_user_sigmask() ignores
            // `size` when `p` is NULL and returns EINVAL when `p` is non-NULL
            // and `size != sizeof(sigset_t)` (8 on x86-64). Both glibc and
            // musl pass { mask, 8 }. Unpack here so the handler sees the
            // mask itself, exactly like the kernel's do_pselect().
            let mut mask_ptr = 0u64;
            if arg6 != 0 {
                if !validate_user_read_range(arg6, 16) {
                    return EFAULT;
                }
                // SAFETY: the 16-byte packed struct was validated readable.
                let p = unsafe { *(arg6 as *const u64) };
                let size = unsafe { *((arg6 + 8) as *const u64) };
                if p != 0 && size != core::mem::size_of::<u64>() as u64 {
                    return EINVAL;
                }
                mask_ptr = p;
            }
            fsio::sys_pselect6(arg1 as usize, arg2, arg3, arg4, arg5, mask_ptr)
        }
        271 => {
            // ppoll(2): set_user_sigmask() validates sigsetsize (arg5) only
            // when a mask (arg4) is supplied -- a NULL mask ignores it,
            // otherwise it must equal sizeof(sigset_t) = 8 on x86-64.
            // sys_ppoll carries only the mask pointer, so the size is
            // checked here at the ABI boundary.
            let r = if arg4 != 0 && arg5 as usize != core::mem::size_of::<u64>() {
                EINVAL
            } else {
                sys_ppoll(arg1 as *mut PollFd, arg2 as usize, arg3, arg4)
            };
            #[cfg(feature = "trace_syscalls")]
            if crate::tasks::get_current_pid() == 6 {
                static NFPP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFPP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 250 {
                    crate::dprintln!("[ffppoll6] nfds={} -> {}", arg2, r as i64);
                }
            }
            r
        }
        8 => sys_lseek(arg1 as usize, arg2 as isize, arg3 as usize),
         9 => {
            let fd = arg5 as u32;
            let off = arg6 as u64;
            // Linux: MAP_ANONYMOUS makes the mapping anonymous and the fd is
            // simply ignored (mmap(2): 'fd should be -1, but some
            // implementations ignore fd if MAP_ANONYMOUS is set'). Clients
            // pass fd 0 (GWP-ASan: guarded_page_allocator mmap(..., 0, 0)),
            // and treating that as file-backed made a MAP_FIXED anon mmap of
            // the tty fail EINVAL.
            // glibc passes fd=-1 for anonymous reservations and fd=<real> for file-backed.
            // MAP_DEVICE is kernel-internal only (see sys_mmap in
            // mem.rs): strip it from the userspace flags before any
            // routing decision so it can neither short-circuit the fd
            // validation below (DRM/PRIME/file/io_uring) nor leak into
            // a VMA's flags. The validated device paths below re-add
            // it themselves when calling mmap_device() directly.
            // VM_SEALED is kernel-internal (mseal): never accepted from userspace.
            let user_flags = arg4 & !(MAP_DEVICE | crate::memory::vma::VM_SEALED);
            let is_anonymous_map = (user_flags & MAP_ANONYMOUS) != 0;
            if is_anonymous_map {
                sys_mmap(arg1, arg2 as usize, arg3, user_flags)
            } else {
                // Check if fd is a DrmDevice or FbDevice, mapping device memory directly
                let is_dev_node = {
                    let t = crate::tasks::current_thread();
                    if let Some(t) = t {
                        let proc = t.lock().process.clone();
                        let p = proc.lock();
                        p.files.lock().fd_table.get(fd as usize).cloned().flatten().map(|of| {
                            let node = of.lock();
                            matches!(node.vnode, crate::fs::vfs::VNode::DrmDevice { .. } | crate::fs::vfs::VNode::FbDevice { .. })
                        }).unwrap_or(false)
                    } else {
                        false
                    }
                };

                // An io_uring ring fd is mmap'd at three distinct file
                // offsets (SQ ring, CQ ring, SQE array) to publish the shared
                // ring buffers. It is not a regular file, so it must be
                // recognised before the file-backed path rejects it.
                if io_uring::is_ring_fd(fd as usize) {
                    return io_uring::io_uring_mmap(
                        fd as usize,
                        arg1,
                        arg2 as usize,
                        arg3,
                        user_flags,
                        off,
                    );
                }

                // Video capture buffers: /dev/video<N> is a VNode::FsNode
                // payload (videodev::VideoNode), so it is found by downcast,
                // not by a VNode arm. The offset must be page-aligned (it is
                // a QUERYBUF buffer offset); the len/prot/flags half is the
                // ordinary device mapping below.
                if let Some(video) = video_node_from_fd(fd) {
                    if off & (PAGE_SIZE - 1) != 0 {
                        return EINVAL;
                    }
                    let grant = match crate::drivers::media::videodev::video_mmap(
                        &video,
                        off,
                        arg2 as usize,
                    ) {
                        Ok(grant) => grant,
                        Err(e) => return e,
                    };
                    let res = mmap_device(grant.phys, grant.length, arg3, user_flags | MAP_DEVICE);
                    if res == ENOMEM {
                        // The PTE install failed, so no VMA owns the
                        // registry entry: undo it or the frames leak.
                        grant.cancel();
                    }
                    return res;
                }

                if is_dev_node {
                    // Two namespaces share this offset, so resolve them in
                    // order of precision:
                    //
                    //  1. Venus host blobs are addressed by hostmem *window*
                    //     offset. `hostmem_translate` matches only offsets
                    //     inside a known host-blob window, so it is exact and
                    //     must be tried first: a window offset can numerically
                    //     land inside a dumb buffer's physical range, and
                    //     answering with the guest buffer there hands libvulkan
                    //     the wrong memory (it aborts on the first use).
                    //  2. Otherwise MAP_DUMB reported a dumb buffer's physical
                    //     base, so require the range to fall inside a live
                    //     buffer and clamp the length to its end. Passing the
                    //     raw offset to mmap_device would make any DRM fd an
                    //     arbitrary-physical-memory primitive.
                    //
                    // Anything else is EINVAL.
                    let requested = arg2 as usize;
                    let (phys, len, is_dumb) = match crate::drivers::drm::virtgpu::hostmem_translate(off, requested) {
                        Some((p, l)) => (p.0, l, false),
                        None => {
                            let drm = crate::drivers::drm::GLOBAL_DRM.lock();
                            match drm.as_ref().and_then(|d| d.resolve_dumb_mmap(off, requested)) {
                                Some((p, l)) => (p.0, l, true),
                                None => return EINVAL,
                            }
                        }
                    };
                    let res = mmap_device(phys, len, arg3, user_flags | MAP_DEVICE);
                    // Track live dumb-buffer mmaps so `handle_destroy_dumb` does not
                    // return backing frames to the allocator while userspace PTEs
                    // still point at them (use-after-free on reuse). `mmap_device`
                    // returns ENOMEM only on failure; a real vaddr is never that value.
                    if is_dumb && res != ENOMEM {
                        let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
                        if let Some(dev) = drm.as_mut() {
                            if let Some(db) = dev.find_dumb_by_phys_mut(phys) {
                                db.map_count += 1;
                            }
                        }
                    }
                    if cfg!(feature = "dsp_verbose") { crate::dprintln!("[mmap dev] fd={} off={:#x} len={:#x} -> ret={:#x}", fd, off, arg2, res); }
                    res
                } else {
                    // Check if fd is a PRIME dma-buf (synthetic fd from PRIME_HANDLE_TO_FD)
                    // These fds are real OpenFiles backed by VNode::DmaBuf, so resolve the
                    // fd's vnode directly — this works for any fd number in any process,
                    // not just the exporter's number.
                    let dma_buf_phys = {
                        let t = crate::tasks::current_thread();
                        if let Some(t) = t {
                            let proc = t.lock().process.clone();
                            let p = proc.lock();
                            let of_opt = p.files.lock().fd_table.get(fd as usize).cloned().flatten();
                            drop(p);
                            match of_opt {
                                Some(of) => {
                                    let ofg = of.lock();
                                    // The DmaBufFile carries its own backing
                                    // memory (phys + size), so mmap needs no
                                    // GLOBAL_DRM lookup — and works for ANY
                                    // process that holds the fd, including a
                                    // GEM_CREATE object or one received over
                                    // SCM_RIGHTS. This is the self-describing
                                    // dma_buf property.
                                    match &ofg.vnode {
                                        crate::fs::vfs::VNode::DmaBuf(db) => {
                                            let db = db.lock();
                                            Some((db.phys.0, db.size))
                                        }
                                        _ => None,
                                    }
                                }
                                None => None,
                            }
                        } else { None }
                    };
                    if let Some((phys, size)) = dma_buf_phys {
                        if phys == 0 || off >= size {
                            return EINVAL;
                        }
                        let avail = (size - off) as usize;
                        let len = if arg2 == 0 { avail } else { (arg2 as usize).min(avail) };
                        let res = mmap_device(phys + off, len, arg3, user_flags | MAP_DEVICE);
                        if res != ENOMEM {
                            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
                            if let Some(dev) = drm.as_mut() {
                                if let Some(db) = dev.find_dumb_by_phys_mut(phys) {
                                    db.map_count += 1;
                                }
                            }
                        }
                        if cfg!(feature = "dsp_verbose") { crate::dprintln!("[mmap dma-buf] fd={} phys={:#x} len={:#x} -> ret={:#x}", fd, phys, len, res); }
                        res
                    } else {
                        crate::memory::filemmap::mmap_file(arg1, arg2 as usize, arg3, user_flags, fd, off)
                    }
                }
            }
        }
        10 => sys_mprotect(arg1, arg2 as usize, arg3),
        149 => misc::sys_mlock(arg1, arg2 as usize),
        // Linux: 150 munlock, 151 mlockall, 152 munlockall. These three were
        // permuted (150 ran mlockall, 151 ran munlock, 152 fell through to
        // ENOSYS), which only stayed invisible because the calls are no-ops.
        150 => misc::sys_munlock(arg1, arg2 as usize),
        151 => misc::sys_mlockall(arg1 as i32),
        152 => misc::sys_munlockall(),
        325 => misc::sys_mlock2(arg1, arg2 as usize, arg3 as i32),
        322 => sys_execveat(arg1 as i32, arg2, arg3, arg4, arg5 as i32),
        326 => fsio::sys_copy_file_range(arg1 as usize, arg2, arg3 as usize, arg4, arg5 as usize, arg6 as u32),
        // preadv2/pwritev2: preadv2(fd, vec, vlen, pos_l, pos_h, flags) --
        // the offset is split across arg4/arg5 and the RWF_* flags are arg6.
        // Reading flags from arg5 (pos_h) dropped real flags and turned
        // every offset above 4 GiB into a bogus flag word.
        327 => fsio::sys_preadv2(arg1 as usize, arg2 as *const [u64; 2], arg3, pos_from_hilo(arg4, arg5), arg6 as i32),
        328 => fsio::sys_pwritev2(arg1 as usize, arg2 as *const [u64; 2], arg3, pos_from_hilo(arg4, arg5), arg6 as i32),
        11 => sys_munmap(arg1, arg2 as usize),
        12 => sys_brk(arg1),
        13 => {
            // Linux kernel/signal.c rt_sigaction: sigsetsize must be
            // sizeof(sigset_t) -- 8 bytes on x86-64 -- checked before the
            // signal number or either pointer.
            if arg4 != 8 {
                EINVAL
            } else {
                sys_rt_sigaction(
                    arg1 as i32,
                    arg2 as *const SigAction,
                    arg3 as *mut SigAction,
                )
            }
        }
        14 => sys_rt_sigprocmask(
            arg1 as i32,
            arg2 as *const u64,
            arg3 as *mut u64,
            arg4 as usize,
        ),
        15 => sys_rt_sigreturn(user_stack),
        16 => sys_ioctl(arg1 as usize, arg2, arg3),
        17 => sys_pread64(arg1 as usize, arg2, arg3 as usize, arg4 as u64),
        18 => sys_pwrite64(arg1 as usize, arg2, arg3 as usize, arg4 as u64),
        19 => sys_readv(arg1 as usize, arg2 as *const [u64; 2], arg3),
        20 => sys_writev(arg1 as usize, arg2 as *const [u64; 2], arg3),
        21 => sys_access(arg1, arg2 as u32),
        22 => sys_pipe(arg1 as *mut i32, false, false),
        24 => sys_sched_yield(),
        25 => sys_mremap(arg1, arg2 as usize, arg3 as usize, arg4, arg5),
        216 => fsio::sys_remap_file_pages(arg1, arg2, arg3, arg4, arg5),
        // 27 = mincore. Returning 0 without filling the residency vector made
        // callers read uninitialized memory; ENOSYS is the honest answer until
        // a residency walk exists.
        26 => sys_msync(arg1, arg2 as usize, arg3 as i32),
        27 => sys_mincore(arg1, arg2 as usize, arg3),
        28 => sys_madvise(arg1, arg2 as usize, arg3 as i32),
        29 => sys_shmget(arg1 as i32, arg2 as usize, arg3 as i32),
        30 => sys_shmat(arg1 as i32, arg2, arg3 as i32),
        31 => sys_shmctl(arg1 as i32, arg2 as i32, arg3),
        32 => sys_dup(arg1 as usize),
        53 => net::sys_socketpair(arg1, arg2, arg3, arg4),
        54 => net::sys_setsockopt(arg1, arg2, arg3, arg4, arg5),
        55 => net::sys_getsockopt(arg1, arg2, arg3, arg4, arg5),
        41 => net::sys_socket(arg1, arg2, arg3),
        42 => {
            let _tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
            let _path = net::sockaddr_path(arg2, arg3);
            crate::trace!(TraceId::Syscall, "connect tid={} fd={} path={:?}", tid, arg1, path);
            net::sys_connect(arg1, arg2, arg3)
        }
        43 => net::sys_accept4(arg1, arg2, arg3, 0),
        44 => net::sys_sendto(arg1, arg2, arg3, arg4, arg5, arg6),
        45 => net::sys_recvfrom(arg1, arg2, arg3, arg4, arg5, arg6),
        46 => net::sys_sendmsg(arg1, arg2, arg3 as u64),
        47 => net::sys_recvmsg(arg1, arg2, arg3 as u64),
        48 => net::sys_shutdown(arg1, arg2),
        49 => net::sys_bind(arg1, arg2, arg3),
        50 => net::sys_listen(arg1, arg2 as i32), // backlog is arg2, not arg3
        51 => net::sys_getsockname(arg1, arg2, arg3),
        52 => net::sys_getpeername(arg1, arg2, arg3),
        84 => sys_rmdir(arg1),
        85 => fsio::sys_creat(arg1, arg2),
        87 => sys_unlink(arg1),
        288 => net::sys_accept4(arg1, arg2, arg3, arg4),
        33 => sys_dup2(arg1 as usize, arg2 as usize),
        292 => fsio::sys_dup3(arg1 as usize, arg2 as usize, arg3 as i32),
        34 => sys_pause(),
        35 => sys_nanosleep(arg1, arg2),
        36 => sys_getitimer(arg1 as i32, arg2),
        37 => sys_alarm(arg1 as u32),
        38 => sys_setitimer(arg1 as i32, arg2, arg3),
        40 => sys_sendfile(arg1 as usize, arg2 as usize, arg3, arg4 as usize),
        39 => sys_getpid(),
        56 => sys_clone(56, arg1, arg2, arg3, arg4, arg5, arg6, regs),
        435 => sys_clone(435, arg1, arg2, arg3, arg4, arg5, arg6, regs),
        247 => sys_waitid_rusage(arg1 as u32, arg2 as u32, arg3, arg4 as u32, arg5),
        57 => sys_fork(regs, false),
        58 => sys_fork(regs, true), // vfork(2): parent parks until child exec/exit
        59 => sys_execve(arg1, arg2, arg3),
        60 => sys_exit(arg1 as i32),
        231 => sys_exit_group(arg1 as i32),
        61 => sys_wait4(arg1 as i64, arg2 as *mut i32, arg3 as u32, arg4),
        62 => sys_kill(arg1 as i64, arg2 as i32),
        63 => sys_uname(arg1 as *mut u8),
        64 => sys_semget(arg1 as i32, arg2 as i32, arg3 as i32),
        65 => sys_semop(arg1 as i32, arg2, arg3 as usize),
        66 => sys_semctl(arg1 as i32, arg2 as i32, arg3 as i32, arg4),
        67 => sys_shmdt(arg1),
        68 => sys_msgget(arg1 as i32, arg2 as i32),
        69 => sys_msgsnd(arg1 as i32, arg2, arg3 as usize, arg4 as i32),
        70 => sys_msgrcv(arg1 as i32, arg2, arg3 as usize, arg4 as i64, arg5 as i32),
        71 => sys_msgctl(arg1 as i32, arg2 as i32, arg3),
        129 => sys_rt_sigqueueinfo(arg1 as i64, arg2 as i32, arg3),
        133 => fsio::sys_mknod(arg1, arg2 as u32, arg3),
        135 => sys_personality(arg1 as i64),
        240 => sys_mq_open(arg1, arg2 as i32, arg3 as u32, arg4),
        241 => sys_mq_unlink(arg1),
        242 => sys_mq_timedsend(arg1 as i32, arg2, arg3 as usize, arg4 as u32, arg5),
        // arg4 is a pointer to the priority out-parameter (mq_timedreceive's
        // `unsigned int *msg_prio`), never the priority itself: truncating it
        // to u32 would hand the kernel a wild address.
        243 => sys_mq_timedreceive(arg1 as i32, arg2, arg3 as usize, arg4, arg5),
        244 => sys_mq_notify(arg1 as i32, arg2),
        245 => sys_mq_getsetattr(arg1 as i32, arg2, arg3),
        // Kernel keyrings (crate::keyring): the key_serial_t arguments are
        // 32-bit signed, so truncate exactly as the Linux dispatcher does.
        248 => sys_add_key(arg1, arg2, arg3, arg4 as usize, arg5 as i32),
        249 => sys_request_key(arg1, arg2, arg3, arg4 as i32),
        250 => sys_keyctl(arg1 as i32, arg2, arg3, arg4, arg5),
        72 => sys_fcntl(arg1 as usize, arg2, arg3),
        73 => sys_flock(arg1 as usize, arg2 as i32),
        74 => sys_fsync(arg1 as usize),
        75 => sys_fsync(arg1 as usize),
        76 => sys_truncate(arg1, arg2),
        77 => sys_ftruncate(arg1 as usize, arg2),
        162 => sys_sync(),
        306 => fsio::sys_syncfs(arg1 as i32),
        164 => sys_settimeofday(arg1, arg2),
        155 => sys_pivot_root(arg1, arg2),
        165 => sys_mount(arg1, arg2, arg3, arg4, arg5),
        166 => sys_umount2(arg1, arg2),
        167 => sys_swapon(arg1, arg2),
        168 => sys_swapoff(arg1),
        79 => sys_getcwd(arg1 as *mut u8, arg2 as usize),
        80 => sys_chdir(arg1),
        81 => sys_fchdir(arg1 as usize),
        161 => sys_chroot(arg1),
        83 => sys_mkdir(arg1, arg2 as u32),
        89 => sys_readlink(arg1, arg2 as *mut u8, arg3 as usize),
        259 => sys_mknodat(arg1 as i32, arg2, arg3 as u32, arg4),
        266 => sys_symlinkat(arg1, arg2 as i32, arg3),
        96 => sys_gettimeofday(arg1, arg2),
        97 => sys_getrlimit(arg1 as usize, arg2 as *mut crate::tasks::RLimit),
        98 => sys_getrusage(arg1 as i32, arg2),
        // 95 = umask. Read returns the current mask, set returns the PREVIOUS
        // one — a program depends on the old value coming back, which is why
        // this cannot be a stub returning 0. It was absent entirely, so the
        // call fell through to ENOSYS and the caller read -38 as the old mask,
        // which nix rejects ("umask returned invalid Mode").
        95 => sys_umask(arg1 as u32),
        99 => sys_sysinfo(arg1 as *mut u8),
        // 103 = syslog(2): printk ring read/control (misc.rs). The ring is
        // the same one /dev/kmsg and /proc/kmsg expose.
        103 => misc::sys_syslog(arg1 as i32, arg2, arg3 as i32),
        100 => sys_times(arg1),
        102 => sys_getuid(),
        104 => sys_getgid(),
        105 => sys_setuid(arg1 as u32),
        106 => sys_setgid(arg1 as u32),
        107 => sys_geteuid(),
        108 => sys_getegid(),
        109 => sys_setpgid(arg1 as i64, arg2 as i64),
        // 172 = iopl (not seccomp; seccomp is 317). 178 is query_module, not
        // capget (capget is 125). Dispatching the wrong handler under a real
        // number is worse than ENOSYS: the caller gets success for something
        // it never asked for.
        // 172 iopl / 173 ioperm need an I/O permission bitmap in the TSS
        // and, for iopl, an IOPL change on the return frame. The TSS has no
        // bitmap storage: `iomap_base` is the last field (tss.rs:12) and is
        // set to sizeof(TSS) (tss.rs:25), and the TSS descriptor limit is
        // sizeof(TSS)-1 (gdt.rs:56), so appending an 8 KiB bitmap would need
        // tss.rs *and* gdt.rs. With no bitmap the CPU denies every port at
        // CPL>IOPL, so returning 0 would fake the grant. ENOSYS is the
        // CONFIG_X86_IOPL_IOPERM=n analogue.
        172 => ENOSYS,
        175 => module::sys_init_module(arg1, arg2 as usize, arg3),
        178 => ENOSYS,
        // 179 = quotactl. Linux's cond_syscall stub (CONFIG_QUOTA=n) is
        // -ENOSYS, and quota probes degrade cleanly on it. Not
        // timer_create (222, dispatched below).
        179 => fsio::sys_quotactl(arg1 as u32, arg2, arg3 as i32, arg4),
        125 => misc::sys_capget(arg1 as *const u64, arg2 as *mut u64),
        317 => misc::sys_seccomp(arg1 as i32, arg2 as i32, arg3),
        313 => module::sys_finit_module(arg1 as i32, arg2, arg3 as i32),
        173 => ENOSYS, // 173 = ioperm; see the 172 block above (same TSS bitmap gap).
        174 => ENOSYS, // create_module (obsolete) — stub any others in this range explicitly.
        251 => proc::sys_ioprio_set(arg1 as i32, arg2 as i32, arg3 as i32),
        252 => proc::sys_ioprio_get(arg1 as i32, arg2 as i32),
        312 => proc::sys_kcmp(arg1 as i32, arg2 as i32, arg3 as i32, arg4, arg5),
        314 => proc::sys_sched_setattr(arg1 as i32, arg2, arg3 as u32),
        315 => proc::sys_sched_getattr(arg1 as i32, arg2, arg3 as u32, arg4 as u32),
        // Legacy numbers with nothing to implement them against. Each is
        // either sys_ni_syscall in Linux itself (ENOSYS is then the exact
        // answer) or needs a subsystem this tree does not have; the report
        // (artifacts/sys-wave3/REPORT.md §4) carries the details.
        134 => ENOSYS, // uselib: CONFIG_USELIB=n analogue (no a.out shared-library loader)
        153 => ENOSYS, // vhangup: the only hangup is pty last-master-close (fs/pty.rs:706); no revoke op exists
        154 => ENOSYS, // modify_ldt: GDT has 7 slots, all used, none for an LDT (gdt.rs:71/87-95)
        163 => ENOSYS, // acct: records must be written on the exit path (tasks.rs:2166 exit_thread_internal)
        // 205/211 are 32-bit-compat TLS calls; on x86_64 Linux's own table
        // wires them to sys_ni_syscall (syscalls_64.h:206/212), so ENOSYS is
        // the exact Linux answer. The GDT also has no TLS slots (gdt.rs:71).
        205 => ENOSYS, // set_thread_area
        211 => ENOSYS, // get_thread_area
        470 => ENOSYS, // listns: no nsfs id registry; fs/ns.rs:724 keeps per-process Arcs only
        472 => fsio::sys_fchroot(arg1 as i32, arg2 as u32),
        // Numbers Linux itself routes to sys_ni_syscall (obsolete/never-merged
        // interfaces): _sysctl (removed in 5.5), nfsservctl, afs_syscall,
        // tuxcall, security, vserver. ENOSYS is the exact Linux answer.
        156 | 180 | 183 | 184 | 185 | 236 => ENOSYS,
        110 => sys_getppid(),
        // 111 = getpgrp; returns the group id, not the pid.
        111 => sys_getpgrp(),
        112 => sys_setsid(),
        113 => sys_setreuid(arg1 as u32, arg2 as u32),
        114 => sys_setregid(arg1 as u32, arg2 as u32),
        115 => sys_getgroups(arg1 as i32, arg2 as *mut u32),
        116 => sys_setgroups(arg1 as usize, arg2 as *const u32),
        126 => sys_capset(arg1 as *const u64, arg2 as usize),
        127 => sys_rt_sigpending(arg1 as *mut u64, arg2 as usize),
        128 => sys_rt_sigtimedwait(arg1, arg2, arg3, arg4 as usize),
        121 => sys_getpgid(arg1 as i64),
        122 => sys_setfsuid(arg1 as u32),
        123 => sys_setfsgid(arg1 as u32),
        124 => sys_getsid(arg1 as i64),
        117 => sys_setresuid(arg1 as u32, arg2 as u32, arg3 as u32),
        118 => sys_getresuid(arg1 as *mut u32, arg2 as *mut u32, arg3 as *mut u32),
        119 => sys_setresgid(arg1 as u32, arg2 as u32, arg3 as u32),
        120 => sys_getresgid(arg1 as *mut u32, arg2 as *mut u32, arg3 as *mut u32),
        131 => sys_sigaltstack(arg1, arg2, user_stack),
        136 => fsio::sys_ustat(arg1 as u32, arg2),
        137 => sys_statfs(arg1, arg2 as *mut Statfs),
        138 => sys_fstatfs(arg1 as usize, arg2 as *mut Statfs),
        139 => fsio::sys_sysfs(arg1 as i32, arg2, arg3),
        140 => sys_getpriority(arg1 as i32, arg2 as i32),
        141 => sys_setpriority(arg1 as i32, arg2 as i32, arg3 as i32),
        158 => sys_arch_prctl(arg1, arg2),
        160 => sys_setrlimit(arg1 as usize, arg2 as *const crate::tasks::RLimit),
        169 => sys_reboot(arg1 as usize, arg2 as usize, arg3 as usize, arg4 as usize),
        170 => sys_sethostname(arg1, arg2 as usize),
        171 => sys_setdomainname(arg1, arg2 as usize),
        186 => sys_gettid(),
        202 => {
            let _tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
            crate::trace!(TraceId::Syscall, "futex tid={} uaddr={:#x} op={:#x} val={:#x}", tid, arg1, arg2 as i32, arg3 as u32);
            sys_futex(
                arg1 as *mut u32,
                arg2 as i32,
                arg3 as u32,
                arg4,
                arg5 as *mut u32,
                arg6 as u32,
            )
        }
        // futex_waitv(2): waiters_ptr, nr_futexes, flags, timeout_ptr, clockid.
        449 => misc::sys_futex_waitv(arg1, arg2 as u32, arg3 as u32, arg4, arg5 as i32),
        78 => sys_getdents(arg1 as usize, arg2 as *mut u8, arg3 as usize),
        217 => sys_getdents64(arg1 as usize, arg2 as *mut u8, arg3 as usize),
        101 => misc::sys_ptrace(arg1 as i32, arg2 as i64, arg3, arg4),
        142 => misc::sys_sched_setparam(arg1 as i32, arg2),
        143 => misc::sys_sched_getparam(arg1 as i32, arg2),
        144 => misc::sys_sched_setscheduler(arg1 as i32, arg2 as i32, arg3),
        145 => misc::sys_sched_getscheduler(arg1 as i32),
        146 => misc::sys_sched_get_priority_max(arg1 as i32),
        147 => misc::sys_sched_get_priority_min(arg1 as i32),
        148 => misc::sys_sched_rr_get_interval(arg1 as i32, arg2),
        200 => sys_tkill(arg1 as i64, arg2 as i32),
        201 => sys_time(arg1),
        132 => fsio::sys_utime(arg1, arg2),
        218 => sys_set_tid_address(arg1),
        // restart_syscall(2): re-enter the call recorded in this thread's
        // restart block (Linux `restart->fn(restart)`), or -EINTR when none
        // is pending. The block was left by an interrupted restartable call
        // whose handler ran with rax = 219 and a rewound frame (see the
        // return-to-user tail below and tasks/signal.rs).
        219 => match crate::tasks::restart_block_take(user_rip, user_stack) {
            Some(blk) => {
                effective_nr = blk.nr;
                if blk.sleep_req != 0 {
                    // `req` already holds the unslept remainder (rewritten when
                    // the block was recorded); rewrite it from the block so a
                    // handler that clobbered it cannot change what is re-slept.
                    let _ = crate::memory::uaccess::copy_to_user(blk.sleep_req, &blk.sleep_rem);
                }
                restart_reissue(blk.nr, blk.args)
            }
            None => EINTR,
        },
        220 => sys_semtimedop(arg1 as i32, arg2, arg3 as usize, arg4),
        187 => fsio::sys_readahead(arg1 as usize, arg2 as i64, arg3 as usize),
        188 => fsio::sys_setxattr(arg1, arg2, arg3, arg4 as usize, arg5 as u32),
        189 => fsio::sys_lsetxattr(arg1, arg2, arg3, arg4 as usize, arg5 as u32),
        190 => fsio::sys_fsetxattr(arg1 as usize, arg2, arg3, arg4 as usize, arg5 as u32),
        191 => fsio::sys_getxattr(arg1, arg2, arg3, arg4 as usize),
        192 => fsio::sys_lgetxattr(arg1, arg2, arg3, arg4 as usize),
        193 => fsio::sys_fgetxattr(arg1 as usize, arg2, arg3, arg4 as usize),
        194 => fsio::sys_listxattr(arg1, arg2, arg3 as usize),
        195 => fsio::sys_llistxattr(arg1, arg2, arg3 as usize),
        196 => fsio::sys_flistxattr(arg1 as usize, arg2, arg3 as usize),
        197 => fsio::sys_removexattr(arg1, arg2),
        198 => fsio::sys_lremovexattr(arg1, arg2),
        199 => fsio::sys_fremovexattr(arg1 as usize, arg2),
        221 => fsio::sys_fadvise64(arg1 as usize, arg2, arg3, arg4 as i32),
        // POSIX per-process timers. The kernel-side timer is armed against the
        // tick clock; expiry queues the sigevent signal on the owning process
        // (see time::expire_posix_timers).
        222 => sys_timer_create(arg1 as i32, arg2 as *const u8, arg3 as *mut i32),
        223 => sys_timer_settime(
            arg1 as i32,
            arg2 as i32,
            arg3 as *const epoll::Itimerspec,
            arg4 as *mut epoll::Itimerspec,
        ),
        224 => sys_timer_gettime(arg1 as i32, arg2 as *mut epoll::Itimerspec),
        225 => sys_timer_getoverrun(arg1 as i32),
        226 => sys_timer_delete(arg1 as i32),
        227 => sys_clock_settime(arg1 as i32, arg2),
        228 => sys_clock_gettime(arg1 as i32, arg2),
        229 => sys_clock_getres(arg1 as i32, arg2),
        230 => sys_clock_nanosleep(arg1 as i32, arg2 as i32, arg3, arg4),
        // Clock discipline. adjtimex(159) is the legacy form; clock_adjtime
        // (305) is the clockid-addressed form (only CLOCK_REALTIME here).
        159 => sys_adjtimex(arg1),
        305 => sys_clock_adjtime(arg1 as i32, arg2),
        234 => sys_tgkill(arg1 as i64, arg2 as i64, arg3 as i32),
        235 => fsio::sys_utimes(arg1, arg2),
        297 => sys_rt_tgsigqueueinfo(arg1 as i64, arg2 as i64, arg3 as i32, arg4),
        // 256 = migrate_pages, not fstatat (fstatat is 262).
        256 => ENOSYS,
         258 => sys_mkdirat(arg1 as i32, arg2, arg3 as u32),
        // 268 = fchmodat. glibc's chmod() and Rust's fs::set_permissions() both
        // reach this on some builds, and it was not dispatched at all -- the
        // number fell through to the ENOSYS default arm.
        268 => sys_fchmodat(arg1 as i32, arg2, arg3 as u32),
        // 260 = fchownat: what glibc's chown(2) calls. Its absence meant that
        // giving a file a group of its own was impossible from userspace.
        260 => fsio::sys_fchownat(arg1 as i32, arg2, arg3 as u32, arg4 as u32, arg5 as u32),
        261 => fsio::sys_futimesat(arg1 as i32, arg2, arg3),
        // The POSIX pty API. glibc's openpty(3) routes to these syscall numbers
        // directly rather than to open("/dev/ptmx"), so without them a program
        // using openpty fails with ENOSYS while one opening /dev/ptmx works —
        // which is why PTYs looked healthy and zellij still got no panes.
        622 => sys_posix_openpt(arg1 as u32),
        624 => sys_grantpt(arg1 as u32),
        625 => sys_unlockpt(arg1 as u32),
        626 => sys_ptsname_r(arg1 as u32, arg2, arg3 as usize),
        257 => sys_openat(arg1 as i32, arg2, arg3, arg4),
        437 => sys_openat2(arg1 as i32, arg2, arg3, arg4 as usize),
        262 => sys_fstatat(arg1 as i32, arg2, arg3 as *mut Stat, arg4 as u32),
        263 => sys_unlinkat(arg1 as i32, arg2, arg3 as u32),
        267 => sys_readlinkat(arg1 as i32, arg2, arg3 as *mut u8, arg4 as usize),
        269 => sys_faccessat(arg1 as i32, arg2, arg3 as u32, 0),
        280 => fsio::sys_utimensat(arg1 as i32, arg2, arg3, arg4 as u32),
        272 => misc::sys_unshare(arg1 as i32),
        273 => sys_set_robust_list(arg1, arg2 as usize),
        274 => sys_get_robust_list(arg1 as i32, arg2, arg3),
        275 => fsio::sys_splice(arg1 as i32, arg2, arg3 as i32, arg4, arg5 as usize, arg6 as u32),
        276 => fsio::sys_tee(arg1 as i32, arg2 as i32, arg3 as usize, arg4 as u32),
        278 => fsio::sys_vmsplice(arg1 as i32, arg2, arg3 as i32, arg4 as u32),
        157 => misc::sys_prctl(arg1 as i32, arg2, arg3, arg4, arg5),
        203 => misc::sys_sched_setaffinity(arg1 as i32, arg2 as usize, arg3),
        204 => misc::sys_sched_getaffinity(arg1 as i32, arg2 as usize, arg3),
        213 => sys_epoll_create1(0),
        232 => sys_epoll_wait(
            arg1 as i32,
            arg2 as *mut epoll::EpollEvent,
            arg3 as i32,
            arg4 as i32,
        ),
        233 => sys_epoll_ctl(
            arg1 as i32,
            arg2 as i32,
            arg3 as i32,
            arg4 as *mut epoll::EpollEvent,
        ),
        281 => epoll::sys_epoll_pwait(
            arg1 as i32,
            arg2 as *mut epoll::EpollEvent,
            arg3 as i32,
            arg4 as i32,
            arg5,
            arg6 as usize,
        ),
        283 => sys_timerfd_create(arg1 as i32, arg2 as i32),
        284 => sys_eventfd(arg1 as u32, 0),
        // 282 = signalfd (flags implicitly 0), 289 = signalfd4 (flags
        // in arg4). arg3 is sigsetsize in both forms — the old code
        // passed it as `flags`, dropping signalfd4's real flags.
        // 287 is timerfd_gettime, which was being serviced by the
        // signalfd handler (silently doing nothing).
        282 => epoll::sys_signalfd(arg1 as i32, arg2, arg3 as usize, 0),
        289 => epoll::sys_signalfd(arg1 as i32, arg2, arg3 as usize, arg4 as i32),
        287 => epoll::sys_timerfd_gettime(arg1 as i32, arg2 as *mut epoll::Itimerspec),
        277 => misc::sys_sync_file_range(arg1 as i32, arg2, arg3, arg4 as u32),
        285 => sys_fallocate(arg1 as usize, arg2 as i32, arg3, arg4),
        286 => {
            if epoll::is_timer_fd(arg1 as i32) {
                sys_timerfd_settime(
                    arg1 as i32,
                    arg2 as i32,
                    arg3 as *const epoll::Itimerspec,
                    arg4 as *mut epoll::Itimerspec,
                )
            } else {
                EINVAL
            }
        }
        290 => sys_eventfd(arg1 as u32, arg2 as i32),
        291 => sys_epoll_create1(arg1 as i32),
        293 => sys_pipe(
            arg1 as *mut i32,
            (arg2 & 0x800) != 0,
            (arg2 & 0o2000000) != 0,
        ),
        // 300/301 = fanotify_init/fanotify_mark. 300 used to run faccessat and
        // return its result as if a fanotify group had been created.
        300 | 301 => ENOSYS,
        264 => fsio::sys_renameat(arg1 as i32, arg2, arg3 as i32, arg4),
        316 => fsio::sys_renameat2(arg1 as i32, arg2, arg3 as i32, arg4, arg5 as u32),
        265 => fsio::sys_linkat(arg1 as i32, arg2, arg3 as i32, arg4, arg5 as u32),
        302 => sys_prlimit64(
            arg1 as i64,
            arg2 as usize,
            arg3 as *const crate::tasks::RLimit,
            arg4 as *mut crate::tasks::RLimit,
        ),
        318 => sys_getrandom(arg1, arg2 as usize, arg3 as u32),
        319 => sys_memfd_create(arg1, arg2 as u32),
        324 => sys_membarrier(arg1 as i32, arg2 as u32),
        253 => epoll::sys_inotify_init1(0),
        294 => epoll::sys_inotify_init1(arg1 as i32),
        // preadv/pwritev are the 5-argument forms preadv(fd, vec, vlen,
        // pos_l, pos_h). On x86-64 the whole 64-bit offset already arrives
        // in pos_l (arg4): glibc's LO_HI_LONG passes the full value there,
        // and Linux's own pos_from_hilo() double-shifts pos_h to zero on
        // 64-bit, so combining pos_h would only misread the undefined
        // register of raw 4-argument callers (e.g. initrd/ferrite_probe.c).
        295 => fsio::sys_preadv(arg1 as usize, arg2 as *const [u64; 2], arg3, arg4 as i64),
        296 => fsio::sys_pwritev(arg1 as usize, arg2 as *const [u64; 2], arg3, arg4 as i64),
        299 => net::sys_recvmmsg(arg1, arg2, arg3 as u32, arg4, arg5),
        307 => net::sys_sendmmsg(arg1, arg2, arg3 as u32, arg4),
        // 181/182 = getpmsg/putpmsg: STREAMS-era calls that Linux itself wires
        // to sys_ni_syscall on every architecture (no STREAMS subsystem), so
        // ENOSYS is the exact Linux answer, not a missing implementation.
        181 | 182 => ENOSYS,
        254 => epoll::sys_inotify_add_watch(arg1 as i32, arg2, arg3 as u32),
        255 => epoll::sys_inotify_rm_watch(arg1 as i32, arg2 as i32),
        308 => misc::sys_setns(arg1 as i32, arg2 as i32),
        330 => ENOSYS, // 330 = pkey_alloc; MPK is not supported by this CPU/QEMU
        // 303/304 name_to_handle_at/open_by_handle_at: no filesystem here
        // implements export_operations and the VFS has no inode-by-number
        // lookup, so an encoded handle could never be reopened (paths are
        // the only way in: fs/mod.rs:324 lookup_checked). Linux would
        // answer EOPNOTSUPP for such a filesystem; ENOSYS is the honest
        // "not implemented" here.
        303 => fsio::sys_name_to_handle_at(arg1 as i32, arg2, arg3, arg4, arg5 as u32),
        304 => fsio::sys_open_by_handle_at(arg1 as i32, arg2, arg3 as i32),
        452 => fsio::sys_fchmodat2(arg1 as i32, arg2, arg3 as u32, arg4 as u32),
        468 => fsio::sys_file_getattr(arg1 as i32, arg2, arg3, arg4 as usize, arg5 as u32),
        463 => fsio::sys_setxattrat(arg1 as i32, arg2, arg3 as u32, arg4, arg5, arg6 as usize),
        464 => fsio::sys_getxattrat(arg1 as i32, arg2, arg3 as u32, arg4, arg5, arg6 as usize),
        465 => fsio::sys_listxattrat(arg1 as i32, arg2, arg3 as u32, arg4, arg5 as usize),
        466 => fsio::sys_removexattrat(arg1 as i32, arg2, arg3 as u32, arg4),
        469 => fsio::sys_file_setattr(arg1 as i32, arg2, arg3, arg4 as usize, arg5 as u32),
        453 => ENOSYS, // 453 = map_shadow_stack
        454 => misc::sys_futex_wake(arg1, arg2, arg3 as i32, arg4 as u32),
        455 => misc::sys_futex_wait(arg1, arg2, arg3, arg4 as u32, arg5, arg6 as i32),
        456 => misc::sys_futex_requeue(arg1, arg2, arg3 as i32, arg4 as i32, arg5 as i32, arg6 as u32),
        // 471 = rseq_slice_yield: needs a registered rseq area, and this
        // kernel has no rseq subsystem (334 rseq is ENOSYS at misc.rs:124 --
        // the CONFIG_RSEQ=n analogue). ENOSYS, not a fake 0: a caller that
        // never could register rseq should see the feature missing.
        471 => ENOSYS,
        // Landlock (444-446): ABI-pinned foundation returning LANDLOCK_ABI_VERSION
        // for version queries and honest ENOSYS until VFS enforcement is wired.
        444 => landlock::sys_landlock_create_ruleset(arg1, arg2 as usize, arg3 as u32),
        445 => landlock::sys_landlock_add_rule(arg1 as i32, arg2 as u32, arg3, arg4 as u32),
        446 => landlock::sys_landlock_restrict_self(arg1 as i32, arg2 as u32),
        // pidfd_open(434) + pidfd_send_signal(424) implemented (fs/pidfd.rs);
        // pidfd_getfd(438) is implemented in proc.rs; pidfd_waitid(443)
        // remains an explicit stub.
        434 => sys_pidfd_open(arg1 as i64, arg2 as u32),
        424 => sys_pidfd_send_signal(arg1 as i32, arg2 as i32, arg3, arg4 as u32),
        438 => proc::sys_pidfd_getfd(arg1 as i32, arg2 as i32, arg3 as u32),
        448 => proc::sys_process_mrelease(arg1 as i32, arg2 as u32),
        443 => fsio::sys_quotactl_fd(arg1 as u32, arg2 as u32, arg3 as i32, arg4),
        // New mount API (Linux 6.8): open_tree/move_mount/fsopen/fsconfig/
        // fsmount/fspick + statmount/listmount. Objects and constants live in
        // fs/mount_api.rs; handlers in fsio/mount.rs.
        428 => fsio::sys_open_tree(arg1 as i32, arg2, arg3 as u32),
        429 => fsio::sys_move_mount(arg1 as i32, arg2, arg3 as i32, arg4, arg5 as u32),
        430 => fsio::sys_fsopen(arg1, arg2 as u32),
        431 => fsio::sys_fsconfig(arg1 as i32, arg2 as u32, arg3, arg4, arg5 as i32),
        432 => fsio::sys_fsmount(arg1 as i32, arg2 as u32, arg3 as u32),
        433 => fsio::sys_fspick(arg1 as i32, arg2, arg3 as u32),
        457 => fsio::sys_statmount(arg1, arg2, arg3 as usize, arg4 as u32),
        458 => fsio::sys_listmount(arg1, arg2, arg3 as usize, arg4 as u32),
        439 => sys_faccessat2(arg1 as i32, arg2, arg3 as u32, arg4 as u32),
        440 => sys_process_madvise(arg1 as i32, arg2, arg3 as usize, arg4 as i32, arg5 as u32),
        451 => sys_cachestat(arg1 as u32, arg2, arg3, arg4 as u32),
        462 => sys_mseal(arg1, arg2 as usize, arg3),
        332 => sys_statx(arg1 as i32, arg2, arg3 as u32, arg4 as u32, arg5 as *mut fsio::Statx),
        // 333 = io_pgetevents. The private fb-info call used to squat on this
        // real number; it now lives at 501, next to beep (500).
        333 => ENOSYS,
        501 => sys_get_fb_info(arg1),
        334 => sys_rseq(arg1, arg2 as u32, arg3 as i32, arg4 as u32),
        425 => sys_io_uring_setup(arg1 as u32, arg2),
        426 => sys_io_uring_enter(
            arg1 as u64,
            arg2 as u32,
            arg3 as u32,
            arg4 as u32,
            arg5,
            arg6,
        ),
        427 => sys_io_uring_register(
            arg1 as u64,
            arg2 as u32,
            arg3,
            arg4 as u32,
        ),
        436 => sys_close_range(arg1 as u32, arg2 as u32, arg3 as u32),
        441 => epoll::sys_epoll_pwait2(
            arg1 as i32,
            arg2 as *mut epoll::EpollEvent,
            arg3 as i32,
            arg4,
            arg5,
            arg6 as usize,
        ),
        442 => fsio::sys_mount_setattr(
            arg1 as i32,
            arg2,
            arg3 as u32,
            arg4,
            arg5 as usize,
        ),
        130 => sys_rt_sigsuspend(arg1, arg2 as usize),
        500 => sys_beep(arg1, arg2),
        309 => sys_getcpu(arg1 as *mut u32, arg2 as *mut u32, arg3 as *mut u8),
        310 => misc::sys_process_vm_readv(arg1 as i64, arg2, arg3 as i32, arg4, arg5 as i32, arg6 as u32),
        311 => misc::sys_process_vm_writev(arg1 as i64, arg2, arg3 as i32, arg4, arg5 as i32, arg6 as u32),
        _ => {
            // TEMP-DIAG: unmatched numbers land here; see `enosys_trace`.
            enosys_trace(sys_no);
            ENOSYS
        }
    };

    // TEMP-DIAG: also covers the explicit `=> ENOSYS` arms above and
    // handlers that themselves return -ENOSYS; the shared seen-flag in
    // `enosys_trace` keeps this to one line per nr per boot. No
    // behaviour change (the same -ENOSYS result is still returned).
    if result == ENOSYS {
        enosys_trace(sys_no);
    }
    #[cfg(feature = "trace_syscalls")]
    {
        let zpid = crate::tasks::get_current_pid();
        if zpid == 7 || zpid == 11 {
            if matches!(sys_no, 0 | 1 | 46 | 47 | 61 | 62 | 234 | 231 | 271 | 293) {
                static NZ2: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NZ2.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 1200 {
                    crate::dprintln!(
                        "[zygosys] pid={} tid={} nr={} a1={:#x} a2={:#x} a3={:#x} ret={:#x}",
                        zpid, crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0),
                        sys_no, arg1, arg2, arg3, result
                    );
                }
            }
        }
    }

    // TEMP-DIAG (firefox startup): trace every syscall of the process that
    // exec'd a path containing "firefox" (pid recorded in TRACE_PID at
    // exec), with its return value, so the ENOENT behind glxtest names
    // itself. Bounded; remove with the other TEMP-DIAGs.
    #[cfg(feature = "trace_syscalls")]
    {
        let tracer_pid = crate::tasks::get_current_pid();
        let traced_slot = TRACE_PIDS
            .iter()
            .position(|p| p.load(core::sync::atomic::Ordering::Relaxed) == tracer_pid);
        // Slot 0 is firefox itself: errors + process-watch only (its volume is
        // huge). Slots 1-2 are children (glxtest helpers): EVERY syscall, so a
        // silent phase names itself.
        let child_slot = matches!(traced_slot, Some(1) | Some(2));
        // Slot 0 is the first firefox-ish process (for firefox_headless, the
        // probe itself): errors + process-watch calls, with its OWN counter so
        // the fully-traced children cannot starve it (that is what hid the
        // resolver's ENOPROTOOPT). Child slots log every syscall separately.
        let slot0_interesting = traced_slot == Some(0)
            && ((result as i64) < 0
                || matches!(sys_no, 7 | 271 | 293 | 434 | 233 | 281 | 61 | 247));
        if (child_slot && sys_no != 157) || slot0_interesting {
            static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            static N0: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            let (n, cap) = if child_slot {
                (N.fetch_add(1, core::sync::atomic::Ordering::Relaxed), 4000)
            } else {
                (N0.fetch_add(1, core::sync::atomic::Ordering::Relaxed), 500)
            };
            if n < cap {
                crate::dprintln!(
                    "[ffsys] pid={} nr={} a1={:#x} a2={:#x} a3={:#x} ret={:#x}",
                    tracer_pid, sys_no, arg1, arg2, arg3, result
                );
            }
        }
    }

    #[cfg(feature = "trace_syscalls")]
    {
        let np = TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
        if np != 0 && crate::tasks::get_current_pid() == np {
            static NN2: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NN2.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12000 {
                crate::dprintln!(
                    "[netsys] pid={} tid={} nr={} a1={:#x} a2={:#x} a3={:#x} ret={:#x}",
                    np,
                    crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0),
                    sys_no, arg1, arg2, arg3, result
                );
            }
        }
    }
    // PTRACE_SYSCALL exit stop: record return value and stop before the
    // return-to-user delivery tail. No locks held here (handlers return
    // unlocked); seccomp early-returns bypass this stop (documented).
    ptrace_syscall_boundary(false, sys_no, [0; 6], user_rip, user_stack, result as i64);
    // Apply a pending SIG_DFL stop or fatal signal synchronously before
    // returning to user mode. Signals are otherwise delivered only on
    // interrupt frames, which a tight syscall loop can starve indefinitely;
    // see `apply_pending_signals_sync`. `result` is preserved across a stop.
    if pending_seen {
        crate::tasks::apply_pending_signals_sync();
    }
    // ── SA_RESTART: restart an interrupted syscall after its handler ────
    // Linux converts an interruptible syscall's internal restart code
    // (-ERESTARTSYS) at the return-to-user signal boundary: when the
    // handler was installed with SA_RESTART the frame is rewound to
    // re-execute the syscall (rip -= 2 for the 2-byte `syscall`
    // instruction) with the original argument registers intact; any other
    // disposition delivers -EINTR. DragOS park sites return plain -EINTR,
    // so the classification lives here: restartable call (see
    // `syscall_restartable`) + -EINTR + the signal about to be delivered
    // has a SA_RESTART handler. Calls outside that table are never
    // restarted -- in particular ones that may already have performed a
    // side effect, and the Linux-EINTR-by-design waits (poll/epoll/
    // select, pause, sigsuspend, sigtimedwait, SysV IPC).
    //
    // The delivered frame carries rax = 219 (`RESTART_SYSCALL`) instead of
    // the call's number, and the block recorded below holds the call and
    // its arguments: after rt_sigreturn the `syscall` instruction
    // re-executes as restart_syscall, which takes the block and
    // re-dispatches the recorded call (`restart_reissue` above). The
    // rewind is still what points the frame back at the instruction.
    // Design record: artifacts/abi/RESTART-SYSCALL.md.
    let restarting = result == EINTR
        && crate::tasks::syscall_restartable(effective_nr)
        && crate::tasks::restart_signal_ready();
    if !restarting {
        // This return is not a restart: retire a block left on this exact
        // frame by an earlier interrupted execution of the call (it has now
        // completed or given up), so a later restart_syscall cannot
        // re-enter it with stale arguments. Syscalls made by a handler
        // never match -- they run at a different RIP.
        crate::tasks::restart_block_retire(effective_nr, user_rip, user_stack);
    }
    let mut result_code = if restarting {
        crate::tasks::ERESTARTSYS
    } else {
        result
    };
    let mut req_restore: Option<([u8; 16], u64)> = None;
    let mut sleep_rem: Option<(u64, [u8; 16])> = None;
    if result_code == crate::tasks::ERESTARTSYS {
        // A relative sleep restarts for the REMAINDER (Linux restart
        // block): the interrupted handler left it in `rem`, so move it
        // into `req` before the rewind. With no `rem` the remainder is
        // unknowable -- do not restart rather than sleep the full time
        // again. TIMER_ABSTIME (bit 1) sleeps keep `req`: it is absolute.
        let (req, rem, absolute) = match effective_nr {
            35 => (arg1, arg2, false),
            230 => (arg3, arg4, arg2 & 1 != 0),
            _ => (0, 0, true),
        };
        if req != 0 && !absolute {
            let mut rb = [0u8; 16];
            let mut ob = [0u8; 16];
            let rewritable = rem != 0
                && crate::memory::uaccess::copy_from_user(&mut rb, rem).is_ok()
                && crate::memory::uaccess::copy_from_user(&mut ob, req).is_ok()
                && crate::memory::uaccess::copy_to_user(req, &rb).is_ok();
            if rewritable {
                req_restore = Some((ob, req));
                sleep_rem = Some((req, rb));
            } else {
                result_code = result;
                crate::tasks::restart_block_retire(effective_nr, user_rip, user_stack);
            }
        }
    }
    let mut block_recorded = false;
    if pending_seen || result_code == crate::tasks::ERESTARTSYS {
        // The delivery frame must describe THIS syscall's user context.
        // CpuState.{user_rip,user_rflags,user_stack} (gs:[16], gs:[24],
        // gs:[8]) is per-CPU, and every syscall that ran on this CPU while
        // this thread was parked -- or nested in a handler -- overwrote
        // it. Restore the snapshot this entry took, or the handler frame
        // is built from another thread's user state. IF=0 makes the
        // restore + rewind + delivery atomic against a tick that could
        // otherwise switch threads and overwrite it again; delivery never
        // parks, so running it with interrupts masked is safe.
        crate::arch::x86_64::cpu::cli();
        crate::smp::with_cpu_state(|s| {
            s.user_rip = user_rip;
            s.user_rflags = user_rflags;
            s.user_stack = user_stack;
        });
        let saved_rip = if result_code == crate::tasks::ERESTARTSYS {
            match crate::tasks::rewind_user_frame() {
                Some(rip) => {
                    crate::tasks::restart_block_record(
                        effective_nr,
                        [arg1, arg2, arg3, arg4, arg5, arg6],
                        rip,
                        user_stack,
                        user_rflags,
                        sleep_rem,
                    );
                    block_recorded = true;
                    Some(rip)
                }
                None => {
                    result_code = result;
                    None
                }
            }
        } else {
            None
        };
        // Custom-handler signals otherwise deliver only on tick
        // preemption in user mode, which a syscall-looping or
        // parked thread can starve indefinitely (observed with
        // seccomp RET_TRAP SIGSYS delivery). Deliver synchronously
        // here too: no-op without a custom handler pending, and
        // `result` becomes the handler frame's rax -- 219 when the
        // frame was rewound for a restart, so rt_sigreturn resumes at
        // restart_syscall.
        crate::tasks::deliver_self_signal_sync(
            if result_code == crate::tasks::ERESTARTSYS {
                crate::tasks::RESTART_SYSCALL
            } else {
                result
            },
        );
        // Only reached when delivery declined (a delivered handler iretqs
        // and never returns): no handler ran, so drop the block and undo
        // the `req` rewrite and the RIP rewind -- the caller keeps the
        // untouched -EINTR contract.
        if block_recorded {
            crate::tasks::restart_block_clear();
        }
        if let Some((old, req)) = req_restore {
            let _ = crate::memory::uaccess::copy_to_user(req, &old);
        }
        if let Some(rip) = saved_rip {
            crate::tasks::unrewind_user_frame(rip);
        }
        crate::arch::x86_64::cpu::sti();
    }
    // ponytail: sc-exit is debug spam (slows --gl by 3x); gate behind trace feature
    #[cfg(feature = "trace_syscalls")]
    crate::println!("[sc-exit] {} -> {:#x} ({})", sys_no, result as i64, result as i64);
    // TEMP-DIAG (mm read leak hunt): a thread must never return to user
    // mode while it still owns an mm read hold -- the guard would outlive
    // its Rust frame, leak the hold, and wedge every later writer (or trip
    // the upgrade panic when the tid is recycled).
    {
        let mm_arc = with_current_process(|p| p.mm_lock.clone());
        if mm_arc.self_holds_read() {
            crate::dprintln!(
                "[mmtrail] TO-USER with mm read held tid={} nr={}",
                crate::tasks::fault_tid(),
                sys_no
            );
        }
    }
    // PTRACE_SINGLESTEP on a stop that resumes through sysretq (e.g. a
    // self-raised SIGSTOP parked inside tgkill): the iretq hook in
    // resume_with_signals never runs on this path, so consume the flag here
    // and OR TF into the RFLAGS word sysretq restores (r11).
    // artifacts/singlestep-rca/RCA.md Q4.
    if let Some(t) = crate::tasks::current_thread() {
        let armed_top = {
            let mut g = t.lock();
            if g.ptrace_single_step {
                g.ptrace_single_step = false;
                Some(g.kernel_stack_top)
            } else {
                None
            }
        };
        if let Some(top) = armed_top {
            // syscall_entry first reserves SYSCALL_ENTRY_RESERVE below the
            // cached top-of-stack context, then pushes user_rsp, pad, rcx,
            // r11: the saved RFLAGS word is SYSCALL_ENTRY_RFLAGS_OFF below
            // top (same consts the asm uses -- never hand-write this
            // offset, a wrong one ORs TF into a random saved word).
            let slot = (top - SYSCALL_ENTRY_RFLAGS_OFF) as *mut u64;
            // SAFETY: this thread owns its syscall stack; the slot is the
            // saved RFLAGS word of the live syscall frame just about to be
            // popped into r11 by sysretq.
            unsafe {
                slot.write_volatile(slot.read_volatile() | crate::interrupts::X86_EFLAGS_TF)
            };
        }
    }
    crate::arch::x86_64::cpu::cli();
    result
}

/// 38: `setitimer(which, new_value, old_value)`.
/// ponytail: stub accepts and reports disarmed — no SIGALRM is ever
/// delivered, so interval timers (sshd login-grace) never fire. Wire to the
/// timer tick if unenforced timeouts become a problem (leak, not corruption).
/// 34: `pause()` — block until a signal is delivered, then return `EINTR`.
///
/// x86-64 assigns `__NR_pause` the number 34; there is no `nice(2)` syscall on
/// this ABI (libc's `nice()` goes through `setpriority`). Handling 34 as
/// `nice` made every `pause()` return immediately, which turned an idling child
/// into a tight syscall loop — precisely the shape whose stop signals the tick
/// path cannot reliably deliver. See `apply_pending_signals_sync`.
fn sys_pause() -> u64 {
    loop {
        // A signal already pending => return EINTR (and let the dispatcher's
        // exit path apply any stop/fatal disposition).
        let ready = match crate::tasks::current_thread() {
            Some(t) => {
                let (tpend, tmask, proc) = {
                    let g = t.lock();
                    (g.pending, g.sigmask, g.process.clone())
                };
                let p = proc.lock();
                (tpend | p.pending) & !tmask
            }
            None => return (-4i64) as u64, // EINTR
        };
        if ready != 0 {
            // Linux never returns from pause() with a fatal pending
            // signal undelivered: die synchronously here (the tick
            // path alone races a following _exit(0)).
            crate::tasks::check_any_fatal();
            return (-4i64) as u64; // EINTR
        }
        // Nothing pending: sleep until a signal arrives. `sys_kill` wakes every
        // blocked thread of the target pid, so any signal releases us; the
        // loop re-checks, so a spurious wake just parks again.
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
    }
}

/// 130: `rt_sigsuspend(mask, sigsetsize)` — wait for a signal while a
/// temporary mask is installed, then return `EINTR` with the old mask restored.
///
/// nginx's master process idles here. Returning ENOSYS (the old behaviour) made
/// the master spin instead of sleep; returning without restoring the mask would
/// leave the process with signals blocked forever, which is a hang rather than
/// a missed wake-up.
fn sys_rt_sigsuspend(mask_ptr: u64, sigsetsize: usize) -> u64 {
    if sigsetsize != 8 {
        return EINVAL;
    }
    if !validate_user_read_range(mask_ptr, core::mem::size_of::<u64>()) {
        return EFAULT;
    }
    // Linux set_current_blocked(): SIGKILL/SIGSTOP cannot be blocked, so a
    // temporary mask carrying them is silently filtered (same rule as
    // rt_sigprocmask / rt_sigreturn).
    let new_mask = unsafe { *(mask_ptr as *const u64) } & !crate::tasks::SIG_KILLSTOP_MASK;

    let saved = match crate::tasks::current_thread() {
        Some(t) => {
            let mut g = t.lock();
            let saved = g.sigmask;
            g.sigmask = new_mask;
            saved
        }
        None => return (-4i64) as u64, // EINTR
    };

    loop {
        let ready = match crate::tasks::current_thread() {
            Some(t) => {
                let (tpend, tmask, proc) = {
                    let g = t.lock();
                    (g.pending, g.sigmask, g.process.clone())
                };
                let p = proc.lock();
                (tpend | p.pending) & !tmask
            }
            None => 0,
        };
        if ready != 0 {
            crate::tasks::check_any_fatal();
            // Restore before returning: the caller resumes with its own mask,
            // and the pending signal is delivered on the user-mode frame.
            if let Some(t) = crate::tasks::current_thread() {
                t.lock().sigmask = saved;
            }
            return (-4i64) as u64; // EINTR
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
    }
}

// sys_setitimer (38) lives in time.rs, backed by the POSIX timer registry.

/// `personality(2)`: we implement exactly one persona, PER_LINUX (0).
/// Querying with 0xffffffff returns it; setting it returns the previous
/// persona (also 0). Anything else is EINVAL rather than silently ignored.
fn sys_personality(arg: i64) -> u64 {
    // personality(2) takes an int-sized persona; the query sentinel is
    // -1 as an int (0xffffffff), which arrives zero-extended when the
    // caller passes 0xffffffffUL — truncate before comparing.
    let p = arg as i32;
    if p == -1 || p == 0 {
        0
    } else {
        EINVAL
    }
}

fn sys_exit(code: i32) -> ! {
    crate::dprintln!("User program exited with code {}.", code);
    crate::tasks::exit_current_thread(code)
}

fn sys_exit_group(code: i32) -> ! {
    crate::dprintln!("User program exited with code {}.", code);
    let (pid, tid, rip, rsp, last_nr, stack_words) = {
        match crate::tasks::current_thread() {
            Some(t) => {
                let g = t.lock();
                let proc = g.process.clone();
                let pid = proc.lock().pid;
                let tid = g.id;
                let regs = g.syscall_user_regs;
                let rsp = g.syscall_user_rsp;
                drop(g);
                let mut sw = [0u64; 16];
                let cr3 = crate::arch::x86_64::cpu::read_cr3();
                if rsp != 0 {
                    // Best-effort user stack peek (16 words).
                    let mut raw = [0u8; 128];
                    if crate::memory::space::read_user_mem_cr3(cr3, rsp, &mut raw) {
                        for i in 0..16 {
                            sw[i] = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
                        }
                    }
                }
                (pid, tid, regs[2], rsp, regs[0], sw)
            }
            None => (0, 0, 0, 0, 0, [0u64; 16]),
        }
    };
    crate::dprintln!(
        "[exit_group] pid={} tid={} code={} rip={:#x} rsp={:#x} last_nr={} tick={} stk={:x?}",
        pid, tid, code, rip, rsp, last_nr, crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed), stack_words
    );
    crate::syscalls::sys_ring_dump_pid(pid);
    crate::tasks::exit_group(code)
}

fn handle_sigpipe() -> u64 {
    let t = crate::tasks::current_thread().expect("handle_sigpipe: no current thread");
    // ponytail: read the handler under the lock, then DROP the guard before
    // any exit path — exit_group re-locks process (tasks.rs) and a held
    // guard here panics as SAME-CPU REENTRY (sshd died on first closed-fd
    // write because of this).
    let proc_arc = t.lock().process.clone();
    let handler = {
        let p = proc_arc.lock();
        p.sigactions[12].sa_handler
    };
    let mut sigpipe_info: Option<crate::tasks::SigInfo> = None;
    match handler {
        0 => {
            // SIG_DFL: terminate with signal death
            exit_signal(13);
        }
        1 => {} // SIG_IGN: just EPIPE
        _ => {
            let info = crate::tasks::SigInfo { signo: 13, code: crate::tasks::SI_USER, pid: 0, value: 0 };
            {
                let mut g = t.lock();
                g.pending |= 1 << 12;
                g.sigqueue.push_back(info);
            }
            sigpipe_info = Some(info);
        }
    }
    // signalfd: deposit a copy for a handler-caught SIGPIPE (the DFL
    // death above never returns, and SIG_IGN generates no record).
    // No locks held: the thread guard dropped above and the deposit
    // snapshots the fd table under the process lock alone (§1).
    if let Some(info) = &sigpipe_info {
        crate::tasks::signalfd_deposit(&proc_arc, info);
    }
    crate::tasks::set_current_thread(Some(t));
    EPIPE
}
        
