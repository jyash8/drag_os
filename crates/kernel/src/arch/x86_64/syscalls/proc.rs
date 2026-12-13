use super::*;
use alloc::string::ToString;

// Namespace flags (Linux values) — shared between clone and unshare.
pub(crate) const CLONE_NEWUSER: u64 = 0x1000_0000;
pub(crate) const CLONE_NEWNS: u64 = 0x0002_0000;
pub(crate) const CLONE_NEWPID: u64 = 0x2000_0000;
pub(crate) const CLONE_NEWNET: u64 = 0x4000_0000;
pub(crate) const CLONE_NEWIPC: u64 = 0x0800_0000;
pub(crate) const CLONE_NEWUTS: u64 = 0x0400_0000;
pub(crate) const CLONE_NEWCGROUP: u64 = 0x0200_0000;

pub(super) fn sys_getpid() -> u64 {
    with_current_process(|p| {
        p.namespaces
            .pidns
            .to_local(p.pid)
            .map(|l| l as u64)
            .unwrap_or(p.pid)
    })
}

pub(super) fn sys_getppid() -> u64 {
    with_current_process(|p| {
        // Translate parent's global pid to local pid in our namespace.
        p.namespaces
            .pidns
            .to_local(p.ppid)
            .map(|l| l as u64)
            .unwrap_or(p.ppid)
    })
}

/// `getcpu(2)` — identify the CPU and NUMA node the calling thread is on.
///
/// `cpu` and `node` are optional (may be NULL). `cache` is ignored (the kernel
/// is single-node, so there is no per-thread affinity cache to consult).
/// Returns 0 on success, EFAULT if a non-NULL pointer is not user-writable.
pub(super) fn sys_getcpu(cpu: *mut u32, node: *mut u32, _cache: *mut u8) -> u64 {
    let cpu_id = crate::smp::current_cpu_id();
    if !cpu.is_null() {
        if !validate_user_write_range(cpu as u64, 4) {
            return EFAULT;
        }
        unsafe { core::ptr::write_volatile(cpu, cpu_id) };
    }
    if !node.is_null() {
        if !validate_user_write_range(node as u64, 4) {
            return EFAULT;
        }
        unsafe { core::ptr::write_volatile(node, 0) };
    }
    0
}

// `getpgid(2)` lives further down, next to `setpgid`, where the pgid field it
// reads is documented. The version that used to be here returned `p.pid` — the
// process's own id, not its group leader's — so every call was wrong except by
// coincidence when the caller happened to lead its own group, which is the
// common case and exactly why nobody noticed.

pub(super) fn sys_getuid() -> u64 {
    with_current_process(|p| p.namespaces.userns.map_uid(p.uid) as u64)
}

pub(super) fn sys_geteuid() -> u64 {
    with_current_process(|p| p.namespaces.userns.map_uid(p.euid) as u64)
}

pub(super) fn sys_getgid() -> u64 {
    with_current_process(|p| p.namespaces.userns.map_gid(p.gid) as u64)
}

pub(super) fn sys_getegid() -> u64 {
    with_current_process(|p| p.namespaces.userns.map_gid(p.egid) as u64)
}

/// Linux semantics (simplified): root (euid==0) sets real/effective/saved uid;
/// unprivileged may only set effective uid to a value it already has (real,
/// effective, or saved). Returns 0 on success, EPERM on refusal.
pub(super) fn sys_setuid(uid: u32) -> u64 {
    with_current_process(|p| {
        let kuid = p.namespaces.userns.unmap_uid(uid);
        setuid(p, kuid)
    })
}

pub fn setuid(p: &mut Process, uid: u32) -> u64 {
    let old_euid = p.euid;
    let r = if p.euid == 0 {
        p.uid = uid;
        p.euid = uid;
        p.suid = uid;
        0
    } else if uid == p.uid || uid == p.euid || uid == p.suid {
        p.euid = uid;
        0
    } else {
        EPERM
    };
    if r == 0 {
        // fsuid follows euid changes (Linux creds semantics).
        if p.euid != old_euid {
            p.fsuid = p.euid;
        }
        recompute_caps(p);
    }
    r
}

/// Recompute the capability set after a credential change.
///
/// Linux keeps the permitted set across `setuid` until the process is fully
/// unprivileged; this kernel's model is the simpler "a process is privileged
/// as long as its effective uid is 0". That is what makes `setuid(1000)`
/// actually cost the process its access — without this call the uid would
/// change and every DAC bypass would survive it.
pub fn recompute_caps(p: &mut Process) {
    // Map the effective uid through the user namespace. A process that wrote
    // uid_map (mapping outside 1000 → inside 0) should be seen as uid 0 inside
    // its namespace and get full capabilities.
    let mapped_uid = p.namespaces.userns.map_uid(p.euid);
    let all = if mapped_uid == 0 { crate::fs::perm::CAP_ALL } else { 0 };
    p.caps = all;
    p.cap_effective = all;
    p.cap_permitted = all;
    p.cap_inheritable = all;
}

pub(super) fn sys_setgid(gid: u32) -> u64 {
    with_current_process(|p| {
        let old_egid = p.egid;
        let kgid = p.namespaces.userns.unmap_gid(gid);
        let r = if p.egid == 0 {
            p.gid = kgid;
            p.egid = kgid;
            p.sgid = kgid;
            0
        } else if kgid == p.gid || kgid == p.egid || kgid == p.sgid {
            p.egid = kgid;
            0
        } else {
            EPERM
        };
        if r == 0 {
            if p.egid != old_egid {
                p.fsgid = p.egid;
            }
            recompute_caps(p);
        }
        r
    })
}

pub(super) fn sys_getresuid(ruid: *mut u32, euid: *mut u32, suid: *mut u32) -> u64 {
    let (r, e, s) = with_current_process(|p| (p.uid, p.euid, p.suid));
    let ptrs = [(ruid, r), (euid, e), (suid, s)];
    for (ptr, val) in ptrs {
        if !ptr.is_null() {
            if !validate_user_write_range(ptr as u64, 4) {
                return EFAULT;
            }
            unsafe { core::ptr::write_volatile(ptr, val) };
        }
    }
    0
}

pub(super) fn sys_getresgid(rgid: *mut u32, egid: *mut u32, sgid: *mut u32) -> u64 {
    let (r, e, s) = with_current_process(|p| (p.gid, p.egid, p.sgid));
    let ptrs = [(rgid, r), (egid, e), (sgid, s)];
    for (ptr, val) in ptrs {
        if !ptr.is_null() {
            if !validate_user_write_range(ptr as u64, 4) {
                return EFAULT;
            }
            unsafe { core::ptr::write_volatile(ptr, val) };
        }
    }
    0
}

/// `u32::MAX` (`-1`) means "leave unchanged". Root may set any; unprivileged
/// may only set each id to one it already holds (real/effective/saved).
/// Returns 0 on success, EPERM on refusal.
pub(super) fn sys_setresuid(ruid: u32, euid: u32, suid: u32) -> u64 {
    with_current_process(|p| setresid(p, ruid, euid, suid))
}

pub fn setresid(p: &mut Process, ruid: u32, euid: u32, suid: u32) -> u64 {
    let old_euid = p.euid;
    if p.euid != 0 {
        let cur = [p.uid, p.euid, p.suid];
        for v in [ruid, euid, suid] {
            if v != u32::MAX && !cur.contains(&v) {
                return EPERM;
            }
        }
    }
    if ruid != u32::MAX {
        p.uid = ruid;
    }
    if euid != u32::MAX {
        p.euid = euid;
    }
    if suid != u32::MAX {
        p.suid = suid;
    }
    if p.euid != old_euid {
        p.fsuid = p.euid;
    }
    recompute_caps(p);
    0
}

pub(super) fn sys_setresgid(rgid: u32, egid: u32, sgid: u32) -> u64 {
    with_current_process(|p| {
        let old_egid = p.egid;
        if p.egid != 0 {
            let cur = [p.gid, p.egid, p.sgid];
            for v in [rgid, egid, sgid] {
                if v != u32::MAX && !cur.contains(&v) {
                    return EPERM;
                }
            }
        }
        if rgid != u32::MAX {
            p.gid = rgid;
        }
        if egid != u32::MAX {
            p.egid = egid;
        }
        if sgid != u32::MAX {
            p.sgid = sgid;
        }
        if p.egid != old_egid {
            p.fsgid = p.egid;
        }
        recompute_caps(p);
        0
    })
}

pub(super) fn sys_setreuid(ruid: u32, euid: u32) -> u64 {
    with_current_process(|p| setresid(p, ruid, euid, u32::MAX))
}

pub(super) fn sys_setregid(rgid: u32, egid: u32) -> u64 {
    sys_setresgid(rgid, egid, u32::MAX)
}

/// `pidfd_open(2)`: create a pidfd handle for `pid`. The fd is O_CLOEXEC
/// (Linux always sets it). ESRCH if no such process (zombies still
/// resolve — PROCESS_TABLE retains them until reaped).
pub(super) fn sys_pidfd_open(pid: i64, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    if pid <= 0 {
        return ESRCH;
    }
    if !crate::tasks::PROCESS_TABLE.lock().contains_key(&(pid as u64)) {
        return ESRCH;
    }
    let vnode = crate::fs::vfs::VNode::FsNode {
        node: alloc::sync::Arc::new(crate::fs::pidfd::PidFdNode(pid as u64)),
        cursor: 0,
    };
    match super::epoll::alloc_fd_for_vnode(vnode, 0) {
        Ok((_pid, nfd)) => {
            if let Some(t) = crate::tasks::current_thread() {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                if nfd < p.fd_cloexec.len() {
                    p.fd_cloexec[nfd] = true;
                }
                drop(p);
                crate::tasks::set_current_thread(Some(t));
            }
            nfd as u64
        }
        Err(e) => e,
    }
}

/// `pidfd_send_signal(2)`: signal the process named by a pidfd.
/// `info_ptr` must be NULL (custom siginfo delivery is not supported;
/// documented divergence). sig==0 performs the existence/permission check.
pub(super) fn sys_pidfd_send_signal(pidfd: i32, sig: i32, info_ptr: u64, flags: u32) -> u64 {
    if flags != 0 || info_ptr != 0 {
        return EINVAL;
    }
    if sig < 0 || sig > 31 {
        return EINVAL;
    }
    if pidfd < 0 {
        return EBADF;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let target_pid: u64 = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        let slot = match p.fd_table.get(pidfd as usize).cloned().flatten() {
            Some(f) => f,
            None => return EBADF,
        };
        let g = slot.lock();
        match &g.vnode {
            crate::fs::vfs::VNode::FsNode { node, .. } => {
                match node.as_any().downcast_ref::<crate::fs::pidfd::PidFdNode>() {
                    Some(n) => n.0,
                    None => return EBADF,
                }
            }
            _ => return EBADF,
        }
    };
    if !crate::tasks::PROCESS_TABLE.lock().contains_key(&target_pid) {
        return ESRCH;
    }
    if sig == 0 {
        return 0;
    }
    sys_kill(target_pid as i64, sig)
}

/// `setfsuid(2)`: set the file-system uid used for access checks. Always
/// returns the PREVIOUS fsuid (never an errno). `u32::MAX` (-1) queries
/// without changing. Unprivileged callers may set fsuid to any of their
/// real/effective/saved/fs uids; root (euid 0) may set any value.
pub(super) fn sys_setfsuid(uid: u32) -> u64 {
    with_current_process(|p| {
        let old = p.fsuid;
        if uid == u32::MAX {
            return old as u64;
        }
        let kuid = p.namespaces.userns.unmap_uid(uid);
        let allowed =
            p.euid == 0 || kuid == p.uid || kuid == p.euid || kuid == p.suid || kuid == p.fsuid;
        if allowed {
            p.fsuid = kuid;
        }
        old as u64
    })
}

/// `setfsgid(2)`: gid counterpart of `sys_setfsuid`.
pub(super) fn sys_setfsgid(gid: u32) -> u64 {
    with_current_process(|p| {
        let old = p.fsgid;
        if gid == u32::MAX {
            return old as u64;
        }
        let kgid = p.namespaces.userns.unmap_gid(gid);
        let allowed =
            p.egid == 0 || kgid == p.gid || kgid == p.egid || kgid == p.sgid || kgid == p.fsgid;
        if allowed {
            p.fsgid = kgid;
        }
        old as u64
    })
}

/// `getgroups(2)`: copy the supplementary group list into `list`.
///
/// Returns the *full* count as Linux does, even when `size` is smaller than the
/// list, so that a caller probing with `size = 0` learns how much room it needs.
/// A `size` above zero with a null `list` is `EFAULT`.
pub(super) fn sys_getgroups(size: i32, list: *mut u32) -> u64 {
    if size < 0 {
        return EINVAL;
    }
    let groups = match crate::fs::perm::current_creds() {
        Some(c) => c.groups,
        None => return EPERM,
    };
    if size == 0 {
        return groups.len() as u64;
    }
    if list.is_null() {
        return EFAULT;
    }
    let n = core::cmp::min(size as usize, groups.len());
    for (i, gid) in groups.iter().take(n).enumerate() {
        let ptr = unsafe { list.add(i) };
        if !validate_user_write_range(ptr as u64, 4) {
            return EFAULT;
        }
        unsafe { core::ptr::write_volatile(ptr, *gid) };
    }
    groups.len() as u64
}

/// `setgroups(2)`: replace the supplementary group list. Root only, as on
/// Linux — an unprivileged process could otherwise add itself to any group and
/// bypass every group-class access check.
pub(super) fn sys_setgroups(size: usize, list: *const u32) -> u64 {
    // A cap on the list, so a caller cannot grow the process's allocation
    // without bound. Linux uses NGROUPS_MAX (65536); this is the same order.
    const NGROUPS_MAX: usize = 65536;
    if size > NGROUPS_MAX {
        return EINVAL;
    }
    let mut new_groups = alloc::vec::Vec::with_capacity(size);
    for i in 0..size {
        let ptr = unsafe { list.add(i) };
        if !validate_user_read_range(ptr as u64, 4) {
            return EFAULT;
        }
        new_groups.push(unsafe { core::ptr::read_volatile(ptr) });
    }
    with_current_process(|p| {
        if p.euid != 0 {
            return EPERM;
        }
        p.groups = new_groups;
        0
    })
}


/// Ptrace fork inheritance bookkeeping, shared by the clone and fork paths:
/// (a) when the new child was just stopped with a FORK/VFORK event, record
/// the *child's* thread as `ptrace_thread` — `ptrace_stop` stamps the
/// current thread, which in a fork syscall is the forking parent, and
/// PTRACE_GETREGS on the child would otherwise read the parent's frame;
/// (b) append the child to the tracer's `children` list so the tracer's
/// `waitpid(2)` (which scans only its own children in `sys_wait4`) can
/// observe the FORK-event stop and the child's later EXIT-event stop —
/// Linux reports traced descendants to the tracer this way. The child
/// stays in its real parent's list too; both waiters may therefore report
/// the same final exit (a deviation from Linux, where the tracer's reap
/// consumes the zombie — harmless for the traced-stop flows this enables).
/// Locking: each process lock is taken alone (AGENTS.md §1, process.lock()
/// innermost); PROCESS_TABLE is only held to clone the tracer Arc.
fn ptrace_register_traced_child(
    child_process: &Arc<SpinLock<crate::tasks::Process>>,
    tracer_pid: u64,
    child_thread: &crate::tasks::ThreadHandle,
    stopped: bool,
) {
    if stopped {
        child_process.lock().ptrace_thread = Some(child_thread.clone());
    }
    if tracer_pid == 0 {
        return;
    }
    let Some(tracer_arc) = PROCESS_TABLE.lock().get(&tracer_pid).cloned() else {
        return;
    };
    if Arc::ptr_eq(&tracer_arc, child_process) {
        return;
    }
    let mut tp = tracer_arc.lock();
    if tp.status == crate::tasks::ProcessStatus::Zombie {
        return;
    }
    if !tp.children.iter().any(|c| Arc::ptr_eq(c, child_process)) {
        tp.children.push(child_process.clone());
    }
}

pub(super) fn sys_clone(
    sys_no: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
    arg6: u64,
    regs: SyscallRegs,
) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Fork);
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
    const CLONE_THREAD: u64 = 0x0001_0000;

    // clone3 (syscall 435) passes arguments via `struct clone_args` in userspace:
    //   arg1 = pointer to struct clone_args, arg2 = size of struct
    // struct clone_args (88 bytes):
    //   [0] flags, [8] pidfd, [16] child_tid, [24] parent_tid,
    //   [32] exit_signal, [40] stack, [48] stack_size, [56] tls, ...
    let (flags, new_user_rsp, ptid_ptr, ctid_ptr, tls_val, r9_fn) =
        if sys_no == 435 {
            let args_ptr = arg1;
            let args_size = arg2;
            if args_size < 88 {
                return EINVAL;
            }
            if !validate_user_read_range(args_ptr, 88) {
                return EFAULT;
            }
            unsafe {
                let args = &*(args_ptr as *const [u64; 11]);
                // Per-clone3 COM1 print (hundreds per Firefox launch):
                // gated — serial writes were measurably hot on clone paths.
                #[cfg(feature = "dsp_verbose")]
                crate::println!("[C3ARGS] flags={:#x} pidfd={:#x} child_tid={:#x} parent_tid={:#x} exitsig={:#x} stack={:#x} stack_sz={:#x} tls={:#x}",
                    args[0], args[1], args[2], args[3], args[4], args[5], args[6], args[7]);
                let clone_flags = args[0];
                let child_tid = args[2];
                let parent_tid = args[3];
                let exit_signal = args[4] & 0xFFFF;
                let stack = args[5];
                let stack_size = args[6];
                let tls = args[7];
                // Merge exit_signal into the low 16 bits of flags
                let flags = (clone_flags & !0xFFFF) | exit_signal;
                // clone3: stack points to the LOWEST address; compute top
                let user_stack = if stack != 0 && stack_size != 0 {
                    stack + stack_size
                } else {
                    stack
                };
                // r9_fn unused for clone3: child continues from return point
                (flags, user_stack, parent_tid, child_tid, tls, 0)
            }
        } else {
            (arg1, arg2, arg3, arg4, arg5, arg6)
        };

        // For clone3 the child resumes the syscall return with the parent's
        // user registers preserved (Linux semantics). glibc's __clone3 child
        // path is `mov %r8,%rdi; call *%rdx`: rdx is the thread function
        // (arg3, the syscall's user rdx) and r8 is its argument, the thread
        // descriptor (arg5, the syscall's user r8). Without both the frame
        // seeds them 0 — rdx=0 crashes calling NULL, and r8=0 calls
        // start_thread(NULL), which faults before storing pd->result, so
        // pthread_join recovers 0 instead of the thread's return value.
        let child_initial_rdx = if sys_no == 435 { arg3 } else { 0 };
        let child_initial_r8 = if sys_no == 435 { arg5 } else { 0 };

    let user_rip = regs.user_rip;
    let user_rflags = regs.user_rflags;
    let user_rsp = if new_user_rsp != 0 {
        new_user_rsp
    } else {
        regs.user_stack
    };

    let parent = crate::tasks::current_thread().expect("sys_clone: no current thread");
    let parent_fs = parent.lock().fs_base;
    let parent_gs = parent.lock().gs_base;
    let parent_sigmask = parent.lock().sigmask;

    // ── Namespace transitions (clone(CLONE_NEW*)) ────────────────────────
    let ns_flags = flags & (CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET
        | CLONE_NEWIPC | CLONE_NEWUTS | CLONE_NEWCGROUP);

    // CLONE_NEW* with CLONE_THREAD is invalid (namespaces are process-wide).
    let new_namespaces = if ns_flags != 0 {
        if (flags & CLONE_THREAD) != 0 {
            return EINVAL;
        }
        let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
        // CAP_SYS_ADMIN required for new namespaces, EXCEPT when CLONE_NEWUSER
        // is also requested: the process gains full capabilities in the new
        // user namespace, so the other namespace creations are permitted
        // without CAP_SYS_ADMIN in the current namespace (Linux behavior).
        let create_user = (ns_flags & CLONE_NEWUSER) != 0;
        if !create_user {
            let admin_flags = ns_flags & !CLONE_NEWUSER;
            if admin_flags != 0 && p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
                return EPERM;
            }
        }
        let owner_kuid = p.euid;
        drop(p);

        let mut ns = parent.lock().process.lock().namespaces.clone();
        if (ns_flags & CLONE_NEWUSER) != 0 {
            ns.userns = crate::fs::ns::UserNamespace::new_child(owner_kuid, Some(Arc::clone(&ns.userns)));
        }
        if (ns_flags & CLONE_NEWNS) != 0 {
            ns.mntns = crate::fs::ns::MountNamespace::clone_from(
                &ns.mntns,
                Arc::clone(&ns.userns),
            );
        }
        if (ns_flags & CLONE_NEWPID) != 0 {
            ns.pidns = crate::fs::ns::PidNamespace::new_child(Arc::clone(&ns.pidns));
        }
        if (ns_flags & CLONE_NEWUTS) != 0 {
            ns.utsns = crate::fs::ns::UtsNamespace::new_root();
        }
        if (ns_flags & CLONE_NEWIPC) != 0 {
            ns.ipcns = crate::fs::ns::IpcNamespace::new();
        }
        if (ns_flags & CLONE_NEWNET) != 0 {
            ns.netns = crate::fs::ns::NetNamespace::new_child();
        }
        if (ns_flags & CLONE_NEWCGROUP) != 0 {
            // New cgroup ns roots at the parent's current cgroup.
            let pcg = parent.lock().process.lock().cgroup.clone();
            ns.cgroupns = crate::fs::ns::CgroupNamespace::for_cgroup(pcg);
        }
        Some(ns)
    } else {
        None
    };

    if (flags & CLONE_THREAD) == 0 {
        // cgroup v2 pids controller: fork fails -EAGAIN at the limit.
        {
            let pcg = parent.lock().process.lock().cgroup.clone();
            if !crate::fs::cgroup::check_pids_limit(&pcg) {
                return EAGAIN;
            }
        }
        // Fork / posix_spawn: separate address space and new process
        let new_tid = next_tid();
        let new_pid = crate::tasks::next_pid();

        if (flags & CLONE_PARENT_SETTID) != 0 && validate_user_write_range(ptid_ptr, 4) {
            unsafe {
                *(ptid_ptr as *mut u32) = new_pid as u32;
            }
        }

        if (flags & CLONE_CHILD_SETTID) != 0 && validate_user_write_range(ctid_ptr, 4) {
            unsafe {
                *(ctid_ptr as *mut u32) = new_pid as u32;
            }
        }

        let mm_arc = { let proc = parent.lock().process.clone(); proc.lock().mm_lock.clone() };
        let child_cr3 = {
            let _mm_guard = mm_arc.write();
            let proc_arc = { let g = parent.lock(); g.process.clone() };
            let child_cr3 = {
                let p = proc_arc.lock();
                let vmas_snap = p.mm.vmas.lock().clone();
                match crate::memory::space::fork_address_space_with_vmas(
                    p.cr3,
                    HHDM_BASE.0,
                    Some(&vmas_snap),
                ) {
                    Ok(c) => c,
                    Err(_) => return EAGAIN,
                }
            };
            // Flush INSIDE mm-lock WRITE (Rank-2 lost-store closure):
            // sibling COW-breaks take mm READ and stay blocked until
            // stale RW entries are gone, so no thread can break COW
            // (memcpy from the shared frame) while another writes it
            // through a stale RW TLB entry -- stores during the copy
            // were silently discarded. Ack targets need no mm lock
            // (IPI handler is mm-free) and their mm-read waits run
            // with IRQs enabled, so no AB-BA against the ack wait.
            crate::smp::flush_tlb_all_mm(&proc_arc);
            child_cr3
        };

        let child_process_obj = {
            let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
            let mut child = p.fork_from(new_pid, child_cr3);
            if let Some(ns) = &new_namespaces {
                child.namespaces = ns.clone();
                // When creating a new user namespace, the child gains full
                // capabilities in that namespace (Linux semantics), regardless
                // of the parent's (possibly unprivileged) capabilities.
                if (ns_flags & CLONE_NEWUSER) != 0 {
                    child.caps = crate::fs::perm::CAP_ALL;
                }
                // Register child as pid 1 in its new PID namespace.
                if (flags & CLONE_NEWPID) != 0 {
                    child.namespaces.pidns.register(new_pid);
                }
            }
            // Not a new PID namespace: register in parent's pidns (p is still locked).
            if new_namespaces.is_none() {
                p.namespaces.pidns.register(new_pid);
            }
            child
        };

        let child_process = Arc::new(SpinLock::new(child_process_obj));
        PROCESS_TABLE.lock().insert(new_pid, child_process.clone());

        {
            let proc_tmp = parent.lock().process.clone(); let mut p = proc_tmp.lock();
            p.children.push(child_process.clone());
        }

        let (child_stack_ptr, child_stack_top, child_syscall_stack_top) = build_child_kernel_stack(
            user_rsp,
            user_rip,
            user_rflags,
            r9_fn,
            regs.rbx,
            regs.rbp,
            regs.r12,
            regs.r13,
            regs.r14,
            regs.r15,
            child_initial_rdx,
            child_initial_r8,
        );

        let mut new_thread = Thread::new(
            new_tid,
            child_process.clone(),
            child_stack_ptr,
            child_stack_top,
            child_syscall_stack_top,
            10, // Default priority
            child_stack_top,
        );
        new_thread.fs_base = if (flags & CLONE_SETTLS) != 0 { tls_val } else { parent_fs };
        new_thread.gs_base = parent_gs;
        new_thread.sigmask = parent_sigmask;

        if (flags & CLONE_CHILD_CLEARTID) != 0 {
            new_thread.clear_child_tid = Some(ctid_ptr);
        }

        let new_thread = crate::tasks::thread_handle(new_thread);
        {
            let mut cp = child_process.lock();
            cp.threads_count = cp.threads_count.max(1);
            cp.threads.insert(new_thread.lock().id, new_thread.clone());
        }

        // PTRACE_O_TRACEFORK/VFORK: the child inherits the parent's
        // tracer; with the matching option it stops before running with
        // a FORK/VFORK event (eventmsg = child pid).
        {
            let (tracer, opts) = {
                let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
                (p.tracer_pid, p.ptrace_flags)
            };
            if tracer != 0 {
                let ev: u8 = if flags & 0x4000 != 0 { 2 } else { 1 }; // CLONE_VFORK?
                let opt_bit = if ev == 2 { 1u32 << 2 } else { 1u32 << 1 };
                let stop_it = opts & opt_bit != 0;
                {
                    let mut cp = child_process.lock();
                    cp.tracer_pid = tracer;
                    // Options follow the tracer relationship: fork_from
                    // zeroes ptrace_flags, and without inheritance a
                    // traced descendant gets no EXIT-event stop (its
                    // tracer set O_TRACEEXIT on the parent, expecting the
                    // subtree to be traced the same way).
                    cp.ptrace_flags = opts;
                    if stop_it {
                        cp.ptrace_eventmsg = new_pid;
                        cp.ptrace_event = ev;
                    }
                }
                if stop_it {
                    super::misc::ptrace_stop(
                        &child_process,
                        crate::arch::x86_64::abi::SIGTRAP,
                    );
                }
                ptrace_register_traced_child(&child_process, tracer, &new_thread, stop_it);
            }
        }

        // CLONE_VFORK: arm the child's sticky done-flag BEFORE the
        // child becomes runnable (it may exec/exit on another CPU
        // before we park), then park this parent after the push until
        // the child execs or exits (audit B3).
        let vfork_done = if flags & 0x4000 != 0 {
            let done = Arc::new(core::sync::atomic::AtomicU32::new(0));
            child_process.lock().vfork_done = Some(done.clone());
            Some(done)
        } else {
            None
        };
        tasks::SCHEDULER.lock().push_back(new_thread);
        if let Some(done) = &vfork_done {
            crate::tasks::park_vfork_done(done);
        }
        new_pid
    } else {
        // Thread creation within shared process
        // The Thread is moved into the scheduler queue below, and the process
        // keeps its own handle on it, so it is cloned rather than moved.
        let shared_process = parent.lock().process.clone();
        shared_process.lock().threads_count += 1;
        let new_tid = crate::tasks::next_tid();
        let (child_stack_ptr, child_stack_top, child_syscall_stack_top) = build_child_kernel_stack(
            user_rsp,
            user_rip,
            user_rflags,
            r9_fn,
            regs.rbx,
            regs.rbp,
            regs.r12,
            regs.r13,
            regs.r14,
            regs.r15,
            child_initial_rdx,
            child_initial_r8,
        );

        let mut new_thread = Thread::new(
            new_tid,
            shared_process.clone(),
            child_stack_ptr,
            child_stack_top,
            child_syscall_stack_top,
            10, // Default priority
            child_stack_top,
        );
        new_thread.fs_base = if (flags & CLONE_SETTLS) != 0 { tls_val } else { parent_fs };
        new_thread.gs_base = parent_gs;
        new_thread.sigmask = parent_sigmask;

        if (flags & CLONE_PARENT_SETTID) != 0 && validate_user_write_range(ptid_ptr, 4) {
            unsafe {
                *(ptid_ptr as *mut u32) = new_tid as u32;
            }
        }

        if (flags & CLONE_CHILD_SETTID) != 0 && validate_user_write_range(ctid_ptr, 4) {
            unsafe {
                *(ctid_ptr as *mut u32) = new_tid as u32;
            }
        }

        if (flags & CLONE_CHILD_CLEARTID) != 0 {
            new_thread.clear_child_tid = Some(ctid_ptr);
        }

        let new_thread = crate::tasks::thread_handle(new_thread);
        // Register the thread in its process's list *before* it becomes runnable.
        //
        // The ordering matters: a thread that is on the run queue but not yet
        // in `Process::threads` could be asked to exit (a signal, or its own
        // exit_group) and find no list entry to remove, which would leave the
        // count permanently high and make every later exit believe it was the
        // last thread. Registration first makes the invariant "a runnable
        // thread is always in the list" hold.
        {
            let mut sp = shared_process.lock();
            sp.threads.insert(new_thread.lock().id, new_thread.clone());
        }
        tasks::SCHEDULER.lock().push_back(new_thread);
        new_tid
    }
}

pub(super) fn sys_fork(regs: SyscallRegs, is_vfork: bool) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Fork);
    // is_vfork (syscall 58): additionally arm the child's vfork_done
    // and park the parent until the child execs/exits (audit B3) —
    // the least invasive shape vs. re-dispatching through sys_clone.
    crate::dprintln!("[fork] enter");
    let user_rip = crate::smp::with_cpu_state(|state| state.user_rip);
    let user_rflags = crate::smp::with_cpu_state(|state| state.user_rflags);
    let user_rsp = crate::smp::with_cpu_state(|state| state.user_stack);

    let (parent_cr3, parent_fs, parent_sigmask, parent_gs) = {
        let parent = crate::tasks::current_thread().expect("fork: no current thread");
        let (proc, fs, mask, gs) = {
            let g = parent.lock();
            (g.process.clone(), g.fs_base, g.sigmask, g.gs_base)
        };
        (proc.lock().cr3, fs, mask, gs)
    };

    let child_cr3 = {
        let parent = crate::tasks::current_thread().expect("fork: no current thread");
        let mm_arc = { let proc = parent.lock().process.clone(); proc.lock().mm_lock.clone() };
        let _mm_guard = mm_arc.write();
        let proc_arc = { let g = parent.lock(); g.process.clone() };
        let child_cr3 = {
            let p = proc_arc.lock();
            let vmas_snap = p.mm.vmas.lock().clone();
            match crate::memory::space::fork_address_space_with_vmas(
                p.cr3,
                HHDM_BASE.0,
                Some(&vmas_snap),
            ) {
                Ok(c) => c,
                Err(_) => return EAGAIN,
            }
        };
        // Flush inside mm WRITE (see sys_clone): closes the stale-RW
        // lost-store window against concurrent COW breaks.
        crate::smp::flush_tlb_all_mm(&proc_arc);
        child_cr3
    };

    let new_tid = next_tid();
    let new_pid = crate::tasks::next_pid();

    let child_process_obj = {
        let parent = crate::tasks::current_thread().expect("fork: no current thread");
        let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
        p.fork_from(new_pid, child_cr3)
    };

    let child_process = Arc::new(SpinLock::new(child_process_obj));
    PROCESS_TABLE.lock().insert(new_pid, child_process.clone());

    let parent = crate::tasks::current_thread().expect("fork: no current thread");
    let (fork_tracer, fork_opts) = {
        let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
        (p.tracer_pid, p.ptrace_flags)
    };
    {
        let proc_tmp = parent.lock().process.clone(); let mut p = proc_tmp.lock();
        p.children.push(child_process.clone());
    }
    crate::tasks::set_current_thread(Some(parent));

    let (child_stack_ptr, child_stack_top, child_syscall_stack_top) = build_child_kernel_stack(
        user_rsp,
        user_rip,
        user_rflags,
        0,
        regs.rbx,
        regs.rbp,
        regs.r12,
        regs.r13,
        regs.r14,
        regs.r15,
        0, // fork children keep the scratch-0 rdx
        0, // ...and the scratch-0 r8
    );

    let child_process_for_list = child_process.clone();

    let mut new_thread = Thread::new(
        new_tid,
        child_process,
        child_stack_ptr,
        child_stack_top,
        child_syscall_stack_top,
        10, // Default priority
        child_stack_top, // stack_limit: placeholder
    );
    new_thread.fs_base = parent_fs;
    new_thread.gs_base = parent_gs;
    new_thread.sigmask = parent_sigmask;

    let new_thread = crate::tasks::thread_handle(new_thread);
    {
        let cp = child_process_for_list.clone();
        let mut pp = cp.lock();
        pp.threads_count = pp.threads_count.max(1);
        pp.threads.insert(new_thread.lock().id, new_thread.clone());
    }

    // PTRACE_O_TRACEFORK: same event stop as the clone path (above).
    {
        let (tracer, opts) = (fork_tracer, fork_opts);
        if tracer != 0 {
            let ev: u8 = if is_vfork { 2 } else { 1 }; // PTRACE_EVENT_VFORK/FORK
            let stop_it = opts & (if ev == 2 { 1u32 << 2 } else { 1u32 << 1 }) != 0;
            {
                let mut cp = child_process_for_list.lock();
                cp.tracer_pid = tracer;
                cp.ptrace_flags = opts; // options follow the tracer (see clone path)
                if stop_it {
                    cp.ptrace_eventmsg = new_pid;
                    cp.ptrace_event = ev;
                }
            }
            if stop_it {
                super::misc::ptrace_stop(
                    &child_process_for_list,
                    crate::arch::x86_64::abi::SIGTRAP,
                );
            }
            ptrace_register_traced_child(
                &child_process_for_list,
                tracer,
                &new_thread,
                stop_it,
            );
        }
    }

    // vfork(2): arm before runnable, park after the push (audit B3).
    let vfork_done = if is_vfork {
        let done = Arc::new(core::sync::atomic::AtomicU32::new(0));
        child_process_for_list.lock().vfork_done = Some(done.clone());
        Some(done)
    } else {
        None
    };
    SCHEDULER.lock().push_back(new_thread);
    if let Some(done) = &vfork_done {
        crate::tasks::park_vfork_done(done);
    }
    crate::dprintln!("[fork] done pid={}", new_pid);

    new_pid
}

// Wait options
const WNOHANG: u32 = 0x1;
const WUNTRACED: u32 = 0x2;
const WCONTINUED: u32 = 0x8;

pub(super) fn sys_wait4(pid: i64, status_ptr: *mut i32, options: u32) -> u64 {
    if !status_ptr.is_null()
        && !validate_user_write_range(status_ptr as u64, core::mem::size_of::<i32>())
    {
        return EFAULT;
    }

    let want_stopped = (options & 0x2) != 0; // WUNTRACED
    let want_continued = (options & 0x8) != 0; // WCONTINUED

    loop {
        let thread = crate::tasks::current_thread().expect("sys_wait4: no current thread");
        // Phase A: snapshot the child list. The parent lock is held ONLY for
        // the clone — never while locking a child. Parent->child nesting is
        // an ABBA deadlock against exit's child->parent path (observed as
        // SPIN DEADLOCK at the child lock under reap load). Lock order per
        // AGENTS.md: process.lock() is innermost, never nested outward.
        let children = {
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            if p.children.is_empty() {
                return ECHILD;
            }
            p.children.clone()
        };
        if pid > 0 {
            let has_matching_child = children.iter().any(|c| c.lock().pid as i64 == pid);
            if !has_matching_child {
                return ECHILD;
            }
        }
        // Phase B: find a zombie OR stopped/continued child with each child locked ALONE.
        let mut target = None;
        let mut target_pid = 0u64;
        let mut target_code = 0i32;
        // Signal that killed the child (0 = normal exit). Encoded into the
        // wait status below, so WIFSIGNALED matches Linux.
        let mut target_death = 0i32;
        for child_arc in &children {
            let child = child_arc.lock();
            let status = child.status;
            let matches_pid = pid <= 0 || child.pid as i64 == pid;
            if matches_pid {
                if status == crate::tasks::ProcessStatus::Zombie {
                    target_pid = child.pid;
                    target_code = child.exit_code;
                    target_death = child.death_signal;
                    target = Some(child_arc.clone());
                    break;
                } else if status == crate::tasks::ProcessStatus::Stopped && want_stopped {
                    target_pid = child.pid;
                    target_code = child.stop_signal;
                    target = Some(child_arc.clone());
                    break;
                } else if child.continued && want_continued {
                    // Child was previously stopped and has been continued
                    target_pid = child.pid;
                    target_code = crate::arch::x86_64::abi::SIGCONT;
                    target = Some(child_arc.clone());
                    break;
                }
            }
            drop(child);
        }

        if let Some(t) = target {
            // Phase C: claim by Arc identity under the parent lock.
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            if let Some(pos) = p.children.iter().position(|c| Arc::ptr_eq(c, &t)) {
                let child_status = t.lock().status;
                // For stopped/continued children, we DON'T remove them from the children list
                // or PROCESS_TABLE - they're still alive. Only zombies are removed.
                if child_status == crate::tasks::ProcessStatus::Zombie {
                    p.children.remove(pos);
                    // Clear pending SIGCHLD unconditionally: scans (not this bit)
                    // find zombies, so this is safe; a stale bit would busy-loop
                    // below instead of blocking.
                    p.pending &= !(1u64 << 16);
                    drop(p);
                    // PROCESS_TABLE removal outside the parent lock: nesting it
                    // inside reverses sys_getpgid's PROCESS_TABLE->process order.
                    PROCESS_TABLE.lock().remove(&target_pid);
                    {
                        let cns = t.lock().namespaces.pidns.clone();
                        cns.unregister(target_pid);
                    }
                } else if child_status == crate::tasks::ProcessStatus::Stopped {
                    // Stopped child: don't remove from children list or PROCESS_TABLE
                    // Just clear the pending bit and keep the child in the list
                    p.pending &= !(1u64 << 16);
                    drop(p);
                } else if t.lock().continued {
                    // Continued child: don't remove, just clear the continued flag
                    t.lock().continued = false;
                    p.pending &= !(1u64 << 16);
                    drop(p);
                } else {
                    drop(p);
                }
                if !status_ptr.is_null() {
                    let encoded = match child_status {
                        // A signal death is `sig & 0x7f` (no exit-code byte),
                        // distinct from `exit_group(137)`'s `0x89` (137 << 8).
                        crate::tasks::ProcessStatus::Zombie => {
                            if target_death != 0 {
                                target_death & 0x7f
                            } else {
                                target_code << 8
                            }
                        }
                        crate::tasks::ProcessStatus::Stopped => {
                            // Stopped: signal << 8 | 0x7f (Linux encoding).
                            // Ptrace event stops add event<<16; syscall
                            // stops with O_TRACESYSGOOD report SIGTRAP|0x80.
                            let mut enc = (target_code << 8) | 0x7f;
                            if target_code == crate::arch::x86_64::abi::SIGTRAP {
                                let c = t.lock();
                                if c.ptrace_event != 0 {
                                    enc |= (c.ptrace_event as i32) << 16;
                                } else if c.ptrace_syscall_stop && c.ptrace_flags & 1 != 0 {
                                    enc = ((5 | 0x80) << 8) | 0x7f;
                                }
                            }
                            enc
                        }
                        _ => {
                            // Continued: 0xFFFF (Linux encoding for WIFCONTINUED)
                            0xFFFF
                        }
                    };
                    unsafe {
                        *status_ptr = encoded;
                    }
                }
                return target_pid;
            }
            // Lost the race: rescan.
            continue;
        }

        if (options & 1) != 0 {
            // WNOHANG
            return 0;
        }

        // Lost-wakeup fix: child may have exited between the check above and
        // the block. Exit sets parent pending SIGCHLD before waking. If pending
        // is set, loop again without blocking to reap the zombie.
        let pending = crate::tasks::current_thread().map(|t| crate::tasks::thread_process(&t).lock().pending & (1u64 << 16) != 0).unwrap_or(false);
        if pending {
            continue;
        }

        crate::tasks::block_current_thread(crate::tasks::PendingBlock::ChildWait);
    }
}


/// waitid(2) core for IORING_OP_WAITID: idtype P_ALL=0/P_PID=1/P_PGID=2.
/// Fills the Linux x86-64 siginfo_t (128B): si_signo@0, si_errno@4,
/// si_code@8 (CLD_*), si_pid@16, si_uid@20, si_status@24. Options use
/// waitid bits: WNOHANG=1, WSTOPPED=2 (exited is always eligible,
/// matching sys_wait4's default; WNOWAIT unsupported -> EINVAL).
pub(super) fn sys_waitid(idtype: u32, id: u32, infop: u64, options: u32) -> u64 {
    const P_ALL: u32 = 0;
    const P_PID: u32 = 1;
    const P_PGID: u32 = 2;
    if idtype > P_PGID {
        return EINVAL;
    }
    if options & 0x0100_0000 != 0 {
        return EINVAL; // WNOWAIT
    }
    if infop == 0 || !validate_user_write_range(infop, 128) {
        return EFAULT;
    }
    let want_stopped = (options & 0x2) != 0;
    let want_continued = (options & 0x8) != 0;
    loop {
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return ESRCH,
        };
        let children = {
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            if p.children.is_empty() {
                return ECHILD;
            }
            p.children.clone()
        };
        let mut target = None;
        let mut target_pid = 0u64;
        let mut target_uid = 0u32;
        let mut target_code = 0i32;
        let mut target_death = 0i32;
        let mut target_status: crate::tasks::ProcessStatus = crate::tasks::ProcessStatus::Zombie;
        let mut has_matching = false;
        for child_arc in &children {
            let child = child_arc.lock();
            let matches = match idtype {
                P_PID => child.pid == id as u64,
                P_PGID => child.pgid == id as u64,
                _ => true, // P_ALL
            };
            if !matches {
                continue;
            }
            has_matching = true;
            let eligible = child.status == crate::tasks::ProcessStatus::Zombie
                || (child.status == crate::tasks::ProcessStatus::Stopped && want_stopped)
                || (child.continued && want_continued);
            if eligible {
                target_pid = child.pid;
                target_uid = child.uid;
                target_code = child.exit_code;
                target_death = child.death_signal;
                target_status = child.status;
                target = Some(child_arc.clone());
                break;
            }
            drop(child);
        }
        if target.is_none() && !has_matching {
            return ECHILD;
        }
        if let Some(t) = target {
            // Claim by identity under the parent lock (same shape as
            // sys_wait4 Phase C; zombies leave the table, others don't).
            let stop_sig_code = t.lock().stop_signal;
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            let pos = p.children.iter().position(|c| Arc::ptr_eq(c, &t));
            match pos {
                Some(pos) => {
                    let child_status = t.lock().status;
                    if child_status == crate::tasks::ProcessStatus::Zombie {
                        p.children.remove(pos);
                        p.pending &= !(1u64 << 16);
                        drop(p);
                        PROCESS_TABLE.lock().remove(&target_pid);
                        let cns = t.lock().namespaces.pidns.clone();
                        cns.unregister(target_pid);
                    } else if child_status == crate::tasks::ProcessStatus::Stopped {
                        p.pending &= !(1u64 << 16);
                        drop(p);
                    } else {
                        t.lock().continued = false;
                        p.pending &= !(1u64 << 16);
                        drop(p);
                    }
                    // CLD_EXITED=1, CLD_KILLED=2, CLD_STOPPED=5, CLD_CONTINUED=6
                    let (si_code, si_status) = match child_status {
                        crate::tasks::ProcessStatus::Zombie => {
                            if target_death != 0 {
                                (2, target_death)
                            } else {
                                (1, target_code)
                            }
                        }
                        crate::tasks::ProcessStatus::Stopped => (5, stop_sig_code),
                        _ => (6, 18), // SIGCONT
                    };
                    let _ = target_status;
                    unsafe {
                        core::ptr::write_bytes(infop as *mut u8, 0, 128);
                        core::ptr::write_unaligned(infop as *mut i32, 17); // SIGCHLD
                        core::ptr::write_unaligned((infop + 8) as *mut i32, si_code);
                        core::ptr::write_unaligned((infop + 16) as *mut i32, target_pid as i32);
                        core::ptr::write_unaligned((infop + 20) as *mut u32, target_uid);
                        core::ptr::write_unaligned((infop + 24) as *mut i32, si_status);
                    }
                    return 0;
                }
                None => continue, // lost the race; rescan
            }
        }
        if (options & 1) != 0 {
            return 0; // WNOHANG: nothing to report
        }
        let pending = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().pending & (1u64 << 16) != 0)
            .unwrap_or(false);
        if pending {
            continue;
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::ChildWait);
    }
}


pub(super) fn sys_execve(arg1: u64, arg2: u64, arg3: u64) -> u64 {
    let path = match read_user_cstring(arg1) {
        Some(p) => p,
        None => return EFAULT,
    };
    sys_execve_path(&path, arg2, arg3)
}

/// `execveat(2)`: execute relative to a dirfd, or from an fd directly with
/// an empty path + AT_EMPTY_PATH. The fd form goes through /proc/self/fd/N,
/// whose magic-link open resolves to the underlying file.
pub(super) fn sys_execveat(dirfd: i32, path_ptr: u64, argv_ptr: u64, envp_ptr: u64, flags: i32) -> u64 {
    const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
    const AT_EMPTY_PATH: i32 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let empty = path_ptr == 0;
    let path = if empty {
        alloc::string::String::new()
    } else {
        match read_user_cstring(path_ptr) {
            Some(p) => p,
            None => return EFAULT,
        }
    };
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if dirfd < 0 {
            return EBADF;
        }
        let target = alloc::format!("/proc/self/fd/{}", dirfd);
        return sys_execve_path(&target, argv_ptr, envp_ptr);
    }
    let resolved = match super::fsio::resolve_dirfd_path(dirfd, &path) {
        Some(p) => p,
        None => return EBADF,
    };
    sys_execve_path(&resolved, argv_ptr, envp_ptr)
}

fn sys_execve_path(path: &str, arg2: u64, arg3: u64) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Execve);
    crate::print!("[execve] starting path={}\n", path);
    let argv = if arg2 == 0 {
        Vec::new()
    } else {
        match read_user_string_array(arg2) {
            Some(a) => a,
            None => return EFAULT,
        }
    };
    let envp = if arg3 == 0 {
        Vec::new()
    } else {
        match read_user_string_array(arg3) {
            Some(a) => a,
            None => return EFAULT,
        }
    };

    let args_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    let envs_ref: Vec<&str> = envp.iter().map(|s| s.as_str()).collect();

    let mut t = crate::tasks::current_thread().expect("sys_exec: no current thread");
    // Sibling threads must be gone before the old address space is freed.
    //
    // Every thread of a process shares `p.cr3`, so `destroy_address_space`
    // below frees the page tables out from under any sibling that is still
    // running, or that gets dispatched later onto a queue it was never removed
    // from. Linux orders this the other way round for the same reason:
    // `de_thread()` kills every sibling and *waits for them to finish
    // `exit_mm`* before `begin_new_exec` proceeds. A sibling that is merely
    // flagged, rather than reaped, is still a sibling.
    //
    // Symptom when this is missing, and it is silent: `qemu.rs` passes
    // `-no-reboot`, so the resulting triple fault resets the machine and QEMU
    // exits with no message at all (docs/virgl-vs-linux.md 37). It looks like
    // the guest hung, or like a rendering fault, because no panic ever prints.
    let (sibling_ids, sibling_handles): (
        alloc::collections::BTreeSet<u64>,
        alloc::vec::Vec<crate::tasks::ThreadHandle>,
    ) = {
        let proc_tmp = t.lock().process.clone();
        let mut old_p = proc_tmp.lock();
        let me = t.lock().id;
        let ids: alloc::collections::BTreeSet<u64> = old_p
            .threads
            .keys()
            .copied()
            .filter(|id| *id != me)
            .collect();
        // Handles captured before removal: purge needs them to erase
        // siblings from per-CPU RQ trees + mark sched_state Dead.
        let handles: alloc::vec::Vec<crate::tasks::ThreadHandle> = ids
            .iter()
            .filter_map(|id| old_p.threads.get(id).cloned())
            .collect();
        // Remove them from the process's thread list too, so nothing later
        // treats them as live members of a process whose mm is about to go.
        for id in &ids {
            old_p.threads.remove(id);
        }
        if !ids.is_empty() {
            crate::print!("[execve] reaping {} sibling thread(s) first\n", ids.len());
        }
        (ids, handles)
    };
    if !sibling_ids.is_empty() {
        crate::tasks::purge_threads_from_queues(&sibling_ids, &sibling_handles);
    }

    // Exited barrier (exec W1): no sibling may execute in, fault
    // into, or write exit-path pointers against the old AS once we
    // morph and destroy it. purge_done is set by purge itself for
    // non-running erased siblings, else at the exit tail for
    // boundary deaths. No locks held across the spin; IF stays 1
    // (sti slices) so same-CPU siblings preempt in via timer and
    // shootdown acks can land. Bounded: on exhaustion we proceed —
    // the flush-before-destroy belt below covers the residue.
    if !sibling_handles.is_empty() {
        let mut spins: u64 = 0;
        while sibling_handles.iter().any(|h| {
            !h.lock()
                .purge_done
                .load(core::sync::atomic::Ordering::Acquire)
        }) {
            unsafe {
                core::arch::asm!("sti");
            }
            core::hint::spin_loop();
            spins += 1;
            if spins > 20_000_000 {
                crate::print!("[execve] sibling barrier timeout, proceeding\n");
                break;
            }
        }
    }


    // Capture the pre-exec Mm Arc for the failure path (below): the swap
    // to a fresh table happens BEFORE `load_image`, so a failed load must
    // restore it alongside the CR3 restore — otherwise the process returns
    // to the old image with the old tables but an EMPTY VMA list, and
    // syscall mm readers (`mmap`/`munmap`/`mprotect` via `Process.mm`)
    // disagree with fault-path readers (the thread mirror still names the
    // old Mm until the success tail refreshes it). Matters for the vfork
    // retry shape: a posix_spawn child whose first execve fails and which
    // retries (or faults) in the old image must see one consistent mm.
    // The old Arc stays pristine across the window: siblings are already
    // purged above, the parent's threads use the parent's own Mm (fork_from
    // cloned the table value, `tasks.rs` `Mm::from_table`), and load_image
    // records into the fresh table only.
    let pre_exec_mm = crate::tasks::current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().mm.clone());

    // Pre-exec VMA snapshot for the success-path destroy (below):
    // cloned BEFORE the fresh-table swap so the old table VMAs
    // survive even though Process.mm (and, at the tail, the thread
    // mirror) move to the new image. destroy_address_space_with_vmas
    // consults it via is_device_vaddr to skip device-owned leaves
    // (mmap_device frames carry no PTE ref; putting them frees live
    // device memory). The exit path snapshots the same way
    // (Process::drop, tasks.rs); without it a direct
    // mmap_device -> execve (no fork in between) handed destroy
    // None and put device frames. Reuses pre_exec_mm pristine
    // old table (siblings purged above); the clone makes the
    // snapshot immune to mutation through the still-old thread
    // mirror during load_image.
    let pre_exec_vmas = pre_exec_mm.as_ref().map(|mm| mm.vmas.lock().clone());

    // Reset the VMA list BEFORE mapping, so the new image's mappings (including
    // the interpreter's and the user stack's) are recorded into a clean list
    // rather than appended to the previous image's.
    //
    // This must happen before `load_image`, not after. An earlier version of
    // this refactor reset afterwards, which discarded the stack VMA that
    // `load_elf` had just inserted — so the first user instruction faulted on
    // an unmapped stack top (`mem[0x7fffffffa7a0] = <unmapped>`) and every
    // execve'd program died.
    if let Some(t) = crate::tasks::current_thread() {
        crate::tasks::thread_process(&t).lock().mm = crate::memory::vma::Mm::new_empty();
    }

    // Shared with the boot path (`exec::load_image`): lookup, read, resolve
    // PT_INTERP, create the address space, install it, map the image. The two
    // paths used to carry independent copies of this sequence, which had
    // already drifted -- notably the boot path synthesised an environment the
    // syscall path never saw. Linux's rule applies here and only here: a
    // program's environment comes from its parent, so `envp` is passed through
    // unchanged and no variables are invented.
    // The register closure below overwrites process.cr3 with the new table
    // for the duration of the load, so capture the pre-exec CR3 here: the
    // success path must destroy THIS table, and the failure path must
    // restore it as process.cr3 (load_image only restores hardware CR3).
    let pre_exec_cr3 = crate::tasks::current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().cr3)
        .unwrap_or(shared::memory::address::PhysAddr(0));
    let (image, _file, _interp) = match crate::exec::load_image(
        &path,
        &args_ref,
        &envs_ref,
        |new_pml4| {
            // Record the new CR3 on the process *before* load_image switches
            // to it (exec.rs register() contract). The previous no-op closure
            // meant a timer preempt during the (long, for big binaries) load
            // restored the OLD cr3 on resume, so the stack map_range in
            // load_elf landed in the previous image's table and failed with
            // AlreadyMapped — intermittent BadElf on large binaries.
            if let Some(t) = crate::tasks::current_thread() {
                crate::tasks::thread_process(&t).lock().cr3 = new_pml4;
            }
        },
    ) {
        Ok(v) => v,
        Err((err, _)) => {
            // `load_image` restored the old CR3 itself. Restore the
            // pre-exec Mm Arc too (swapped to a fresh empty table before
            // the load, above): the process returns to the OLD image, so
            // `Process.mm` must name the old table again — the thread
            // mirror was never swapped on this path, so this re-aligns
            // syscall mm readers with fault-path readers. `vfork_done`
            // is deliberately NOT touched: exec failure must leave a
            // vfork parent parked (release is take-once on the success
            // tail / last-thread exit only).
            if let Some(t) = crate::tasks::current_thread() {
                let proc_tmp = t.lock().process.clone();
                let mut p = proc_tmp.lock();
                p.cr3 = pre_exec_cr3;
                if let Some(mm) = &pre_exec_mm {
                    p.mm = mm.clone();
                }
            }
            crate::print!("[execve] load_image failed: {}\n", err.describe());
            return err.errno();
        }
    };
    // setuid/setgid bits: if the executable carries them and the caller could
    // execute it (the execute check in load_image already passed), the new
    // process takes the file's owner and/or group, exactly as on Linux. The
    // capability set is recomputed afterwards, so a setuid-root binary run by
    // an unprivileged process regains the full capability set, and a process
    // that drops away from uid 0 loses it.
    if let Some(vnode) = crate::fs::lookup(&path) {
        if let crate::fs::vfs::VNode::FsNode { node, .. } = &vnode {
            let perms = crate::fs::perm::perms_of(&**node);
            let thread = crate::tasks::current_thread().expect("sys_execve: no current thread");
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            if perms.mode & 0o4000 != 0 {
                p.uid = perms.uid;
                p.euid = perms.uid;
                p.suid = perms.uid;
                p.fsuid = p.euid; // fsuid follows euid across exec
            }
            if perms.mode & 0o2000 != 0 {
                p.gid = perms.gid;
                p.egid = perms.gid;
                p.sgid = perms.gid;
                p.fsgid = p.egid;
            }
            recompute_caps(&mut *p);
        }
    }

    let new_pml4 = image.new_pml4;
    let entry_point = image.entry_point;
    let stack_top = image.stack_top;
    let main_bin_end = image.main_bin_end;

    // The new kernel stack + user iretq frame are built LATE (tail,
    // after destroy_address_space and any ptrace park, immediately
    // before the divergent switch -- see the tail comment). The
    // previous early build left the stamped frame resident on a fresh
    // allocation across cloexec teardown, the destroy batch
    // frame-free, release_vfork, and an optional park, while this
    // thread kept executing on its OLD stack and its
    // `Thread.stack_ptr` field named the new frame: every one of
    // those windows could clobber the frame contents or the field
    // (tick save) before `switch_to_stack_and_iretq` read it
    // (ffh rip=0/cs=8 signature).

    let old_cr3_to_destroy;
    // FDs marked `O_CLOEXEC` do not survive exec (Linux closes them in
    // `begin_new_exec`). Collect their Arcs under the process lock, then tear
    // them down after dropping it: `release_open_file` takes pty/input/mount
    // locks, and `process.lock()` is innermost (AGENTS.md §1). Closing while
    // held would invert the order the first time an exec'd program with a
    // cloexec input fd ran.
    let mut cloexec_fds: Vec<Arc<SpinLock<crate::fs::vfs::OpenFile>>> = Vec::new();
    // Resolve the exe path BEFORE taking process.lock(): resolution
    // walks the fs (which fetches creds under process.lock()).
    let exe_resolved = {
        let cwd = crate::tasks::thread_process(&t).lock().cwd.clone();
        crate::fs::resolve_symlink_path(&crate::fs::canonicalize_path(&cwd, &path))
    };
    // /proc/<pid>/cmdline + environ: NUL-joined argv/envp as passed.
    let cmdline_bytes: Vec<u8> = argv
        .iter()
        .flat_map(|s| s.as_bytes().iter().copied().chain(core::iter::once(0u8)))
        .collect();
    let environ_bytes: Vec<u8> = envp
        .iter()
        .flat_map(|s| s.as_bytes().iter().copied().chain(core::iter::once(0u8)))
        .collect();
    {
        let proc_tmp = t.lock().process.clone();
        let mut old_p = proc_tmp.lock();
        // process.cr3 already holds new_pml4 (set by the register closure);
        // the table to destroy is the pre-exec one captured before the load.
        old_cr3_to_destroy = pre_exec_cr3;
        old_p.cr3 = new_pml4;
        old_p.heap_brk = VirtAddr(main_bin_end);
        old_p.mmap_base = VirtAddr(0x0000_7000_0000_0000);
        old_p.exe_path = exe_resolved;
        old_p.cmdline = cmdline_bytes;
        old_p.environ = environ_bytes;
        // Preserve open file descriptors across execve, ensuring fd 0, 1, 2 default to TtyDevice
        let tty_vnode = || Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
            vnode: crate::fs::vfs::VNode::TtyDevice { vt: 0 },
            flags: 2,
            path: alloc::string::String::from("/dev/tty"),
        }));
        if old_p.fd_table.len() < 3 {
            old_p.fd_table.resize(3, None);
            old_p.fd_cloexec.resize(3, false);
        }
        for fd in 0..old_p.fd_table.len() {
            if old_p.fd_cloexec.get(fd).copied().unwrap_or(false) {
                // fd_cloexec is never true on 0/1/2 here: exec preserves
                // those, and a dup2 onto them clears the flag.
                if let Some(v) = old_p.fd_table[fd].take() {
                    cloexec_fds.push(v);
                }
                old_p.fd_cloexec[fd] = false;
            }
        }
        if old_p.fd_table[0].is_none() { old_p.fd_table[0] = Some(tty_vnode()); }
        if old_p.fd_table[1].is_none() { old_p.fd_table[1] = Some(tty_vnode()); }
        if old_p.fd_table[2].is_none() { old_p.fd_table[2] = Some(tty_vnode()); }
        old_p.sigactions = [SigAction::default(); 32];
        old_p.pending = 0;
        old_p.sigqueue.clear();
    }
    let exec_pid = crate::tasks::thread_process(&t).lock().pid;
    for v in cloexec_fds {
        // Closing cloexec fds at exec drops this process's POSIX locks
        // on those inodes (any-close rule); OFD/flock release inside
        // release_open_file at last close.
        if let Some(key) = super::fsio::inode_key_of_openfile(&v) {
            super::fsio::release_posix_on_close(exec_pid, key);
        }
        super::fsio::release_open_file(v);
    }
    t.lock().fs_base = 0;
    t.lock().gs_base = 0;
    t.lock().pending = 0;
    t.lock().sigqueue.clear();
    // Stack fields (stack_ptr/kernel_stack_top/syscall_stack_top) are
    // installed at the tail together with the late frame build, so
    // for the whole destroy/park window this thread's fields still
    // coherently name the OLD stack it is actually executing on.
    let exec_proc = t.lock().process.clone();
    // Refresh the thread's Mm mirror: Process.mm was swapped to a fresh
    // table above (line ~1320); a stale mirror would fault the new image
    // against the OLD (empty) VMA table via the fault stash. Also refresh
    // the per-CPU fault stash itself (exec bypasses the resume-return
    // path that would otherwise clear/refresh it).
    t.lock().mm = exec_proc.lock().mm.clone();
    // Refresh the fault stash for the new image (first-instruction
    // faults resolve via the stash while dispatch frames unwind).
    crate::tasks::fault_stash_set(&t);
    crate::tasks::set_current_thread(Some(t));

    crate::print!("[execve] destroying old cr3={:?}...\n", old_cr3_to_destroy);
    if old_cr3_to_destroy != shared::memory::address::PhysAddr(0) {
        // Belt-and-suspenders (exec W1): flush every core's TLB for
        // the OLD cr3 BEFORE freeing its frames. The barrier above
        // is the load-bearing guarantee (no sibling can run in the
        // old AS); this covers any residue (barrier timeout path).
        // flush_tlb_all_cores is unconditional (legacy pml4==0 path
        // in the shootdown handler flushes regardless of CR3 match).
        let cr3_shared = {
            let table = crate::tasks::PROCESS_TABLE.lock();
            table.values().any(|p| p.lock().cr3 == old_cr3_to_destroy)
        };
        if !cr3_shared {
            crate::smp::flush_tlb_all_cores();
            crate::memory::space::destroy_address_space_with_vmas(old_cr3_to_destroy, pre_exec_vmas.as_ref());
        }
    }
    crate::print!("[execve] destroyed old cr3, jumping to user\n");

    // CLONE_VFORK: the child has a new image — release the suspended
    // parent now (audit C1): after cloexec teardown and old-CR3 free,
    // BEFORE the TRACEEXEC stop, so a tracing parent cannot deadlock
    // against its own stop. Exec *failure* never reaches here and
    // correctly leaves the parent parked (child retries or _exits).
    crate::tasks::release_vfork(&exec_proc);

    // PTRACE_O_TRACEEXEC: stop in the new image (before first user
    // instruction) with an EXEC event when traced.
    {
        let proc = exec_proc.clone();
        let traced_exec = {
            let p = proc.lock();
            p.tracer_pid != 0 && p.ptrace_flags & (1 << 4) != 0
        };
        if traced_exec {
            {
                let mut p = proc.lock();
                p.ptrace_eventmsg = 0;
                p.ptrace_event = 4; // PTRACE_EVENT_EXEC
            }
            super::misc::ptrace_stop(&proc, crate::arch::x86_64::abi::SIGTRAP);
            crate::tasks::park_until_stopped_cleared(|| {
                !proc.lock().stopped.load(core::sync::atomic::Ordering::Acquire)
            });
        }
    }

    // New image, same Process/PCID: bump generation + shoot down other
    // CPUs still holding old-image entries, then load the new CR3 with
    // its PCID (flushing load; slot refreshes to the new generation).
    // Pin this CPU against scheduling-away for the rest of the tail:
    // timer_tick_on_core_inner returns the live frame unchanged while
    // `no_preempt > 0` (the same guard shootdown_common uses), so no
    // tick/yield can save, enqueue, or migrate the morph thread
    // between the fresh frame build below and the divergent iretq.
    // The ptrace park above is deliberately OUTSIDE the pin (it parks
    // via the yield/tick path). Balanced by the decrement immediately
    // before the switch -- this region has no early returns.
    crate::smp::with_cpu_state(|state| state.no_preempt += 1);
    crate::smp::flush_tlb_all_mm(&exec_proc);
    crate::smp::switch_to_process(&exec_proc);

    // TEMP-DIAG (guard leak hunt): the stack switch below abandons
    // the old kernel stack. Any RawSpinLock guard still live in a
    // frame on it (FRAME_ALLOCATOR especially) will never drop --
    // the ffh_v38 phase=5 leak (dealloc returned, lock still held,
    // holder_rsp outside the thread's current stack). Assert the
    // morphing CPU does not hold FRAME_ALLOCATOR across the switch;
    // the panic names the acquisition site via holder_line.
    if crate::memory::FRAME_ALLOCATOR.is_locked_by_current_cpu() {
        panic!(
            "exec morph with FRAME_ALLOCATOR held: holder_line={} holder_tid={} (guard would leak across stack switch)",
            crate::memory::FRAME_ALLOCATOR.holder_line(),
            crate::memory::FRAME_ALLOCATOR.holder_tid()
        );
    }

    // Build the new kernel stack + user iretq frame HERE: after the
    // old address space is destroyed, after any ptrace park, under
    // the pin, immediately before the divergent switch. No writer on
    // any CPU can intervene between this stamp and the iretq.
    let (frame, new_kernel_stack_top, new_syscall_stack_top) =
        build_child_kernel_stack(stack_top, entry_point, 0x202, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    {
        let cur =
            crate::tasks::current_thread().expect("sys_execve: morph thread lost at tail");
        cur.lock().stack_ptr = frame;
        cur.lock().kernel_stack_top = new_kernel_stack_top;
        cur.lock().syscall_stack_top = new_syscall_stack_top;
    }
    // Linux starts the new image with FS/GS base 0 (start_thread). The
    // Thread fields were reset above (fs_base/gs_base = 0), but the MSRs
    // still hold the PRE-exec thread's bases -- switch_to_stack_and_iretq
    // does not wrmsr FS and only swapgs's GS -- so without this the new
    // image's first %fs/%gs access (e.g. ld.so's canary/TLS setup before
    // its arch_prctl) would use a dangling TP into the destroyed old AS.
    unsafe {
        wrmsr(IA32_FS_BASE, 0);
        wrmsr(crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE, 0);
    }
    with_cpu_tss(|tss| set_rsp0(tss, new_kernel_stack_top));
    crate::smp::with_cpu_state(|state| state.kernel_stack = new_kernel_stack_top);
    // Shape-check the freshly stamped frame before the divergent
    // iretq (the switch itself has no gate): a zeroed/garbled frame
    // here faults in-kernel at rip=0 (the ffh signature). Under the
    // pin nothing can rewrite it between build and here, so a
    // mismatch means the allocation itself is unsound -- fail loudly
    // rather than iretq into garbage.
    {
        // SAFETY: `frame` is the just-built CpuContext at the top of
        // the new kernel stack (build_child_kernel_stack contract);
        // the pin above excludes any concurrent dispatch writer.
        let ctx = unsafe { &*(frame as *const CpuContext) };
        assert!(
            ctx.rip == entry_point
                && ctx.cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64
                && ctx.rsp == stack_top
                && ctx.ss == crate::arch::x86_64::gdt::USER_DATA_SELECTOR as u64
                && ctx.rflags == 0x202,
            "exec morph frame stamp verify failed: rip={:#x} cs={:#x} rsp={:#x} ss={:#x} rflags={:#x}",
            ctx.rip, ctx.cs, ctx.rsp, ctx.ss, ctx.rflags
        );
    }
    crate::smp::with_cpu_state(|state| state.no_preempt -= 1);
    unsafe { switch_to_stack_and_iretq(frame) }
}

/// Deliver `sig` to every member of global process group `pgid` (Linux
/// `kill(-pgid, sig)`). Members are snapshotted under PROCESS_TABLE
/// (TABLE -> process order), then signalled one by one via sys_kill with
/// no locks held. Returns ESRCH when the group has no members.
/// `sys_kill_pgrp(0, ..)` is a no-op success (no foreground group).
pub(crate) fn sys_kill_pgrp(pgid: i64, sig: i32) -> u64 {
    if sig < 0 || sig > 31 {
        return EINVAL;
    }
    if pgid <= 0 {
        return 0;
    }
    let mut members = alloc::vec::Vec::new();
    {
        let table = PROCESS_TABLE.lock();
        for (pid, proc) in table.iter() {
            let p = proc.lock();
            if p.pgid == pgid as u64 {
                members.push(*pid);
            }
        }
    }
    if members.is_empty() {
        return ESRCH;
    }
    for pid in members {
        sys_kill(pid as i64, sig);
    }
    0
}

pub(crate) fn sys_kill(pid: i64, sig: i32) -> u64 {
    if sig < 0 || sig > 31 {
        return EINVAL;
    }
    if pid < 0 {
        if pid == -1 {
            // Linux: every process the caller may signal except itself
            // (PID-1 protection inside sys_kill covers the init case).
            let me = with_current_process(|pp| pp.pid);
            let mut all = alloc::vec::Vec::new();
            {
                let table = PROCESS_TABLE.lock();
                for pid in table.keys() {
                    if *pid != me {
                        all.push(*pid);
                    }
                }
            }
            if all.is_empty() {
                return ESRCH;
            }
            for p in all {
                sys_kill(p as i64, sig);
            }
            return 0;
        }
        return sys_kill_pgrp(-pid, sig);
    }
    if pid == 0 {
        // Linux: kill(0, sig) targets the caller's own process group.
        let pgid = with_current_process(|pp| pp.pgid as i64);
        return sys_kill_pgrp(pgid, sig);
    }
    // Existence probe (Linux kill(pid, 0)): success iff the process
    // exists — zombies count as existing until reaped — ESRCH otherwise.
    // Queues nothing.
    if sig == 0 {
        let table = PROCESS_TABLE.lock();
        return if table.contains_key(&(pid as u64)) { 0 } else { ESRCH };
    }
    let my_pid = with_current_process(|pp| pp.pid);
    // Sender pidns for the PID-1 predicate (spec §4): cloned under the
    // current process's lock, dropped before returning — the predicate
    // locks the target itself, so no process lock may be held across
    // the call (AGENTS.md §1).
    let sender_ns = with_current_process(|pp| Arc::clone(&pp.namespaces.pidns));
    let table = PROCESS_TABLE.lock();
    let mut resumed = false;
    // Save ppid before dropping p, for waking parent's waitpid(WCONTINUED)
    // when SIGCONT resumes a stopped process, and waitpid(WUNTRACED) when a
    // job control stop signal (SIGTSTP/SIGSTOP/SIGTTIN/SIGTTOU) is sent.
    let wake_parent_ppid = if let Some(proc) = table.get(&(pid as u64)) {
        let p = proc.lock();
        if p.status == ProcessStatus::Stopped && sig == crate::arch::x86_64::abi::SIGCONT {
            Some(p.ppid)
        } else if sig == crate::arch::x86_64::abi::SIGTSTP
            || sig == crate::arch::x86_64::abi::SIGSTOP
            || sig == crate::arch::x86_64::abi::SIGTTIN
            || sig == crate::arch::x86_64::abi::SIGTTOU
        {
            Some(p.ppid)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(proc) = table.get(&(pid as u64)) {
        // Brief zombie probe under the target lock, dropped before the
        // PID-1 predicate re-locks the target alone (non-reentrant
        // spinlock, AGENTS.md §1). PROCESS_TABLE stays held across both
        // target locks: the established TABLE→process order.
        {
            let p = proc.lock();
            if p.status == ProcessStatus::Zombie {
                return 0;
            }
        }
        // PID-1 protection (spec §4): after the zombie check, before
        // the ptrace branch below — a traced init must not bypass it
        // via the queue-and-stop shortcut. A dropped signal returns
        // success, matching Linux's silent-ignore from the sender.
        if !crate::tasks::signal_permitted_to(proc, sig, &sender_ns) {
            return 0;
        }
        let mut p = proc.lock();
        if p.status == ProcessStatus::Zombie {
            return 0;
        }
        // ptrace: a traced process stops on any signal except SIGKILL /
        // SIGCONT instead of receiving it, so its tracer can inspect it. The
        // signal is *queued* as well: the tracee's next delivery boundary
        // consumes it via `ptrace_trap` and halts the tracee. The sender
        // wakes the tracer's waitpid(WUNTRACED) now. A tracee that is
        // already ptrace-stopped falls through and queues the signal, to be
        // delivered on PTRACE_CONT.
        if p.tracer_pid != 0
            && sig != crate::arch::x86_64::abi::SIGKILL
            && sig != crate::arch::x86_64::abi::SIGCONT
            && p.status != ProcessStatus::Stopped
        {
            p.status = ProcessStatus::Stopped;
            p.stopped.store(true, core::sync::atomic::Ordering::Release);
            p.stop_signal = sig;
            p.ptrace_sig = sig;
            p.pending |= 1u64 << (sig - 1);
            p.sigqueue.push_back(crate::tasks::SigInfo {
                signo: sig,
                code: crate::tasks::SI_USER,
                pid: my_pid,
                value: 0,
            });
            p.ptrace_thread = Some(crate::tasks::current_thread().expect("sys_kill ptrace thread"));
            let tracer = p.tracer_pid;
            let ppid = p.ppid;
            drop(p);
            drop(table);
            crate::tasks::wake_parked_for_pid(tracer);
            if ppid != 0 {
                crate::tasks::wake_parked_for_pid(ppid);
            }
            return 0;
        }
        // Handle stopped processes specially: SIGCONT resumes them immediately
        if p.status == ProcessStatus::Stopped && sig == crate::arch::x86_64::abi::SIGCONT {
            p.status = ProcessStatus::Running;
            p.stop_signal = 0;
            p.continued = true; // Mark as continued for waitpid(WCONTINUED)
            // The run-queue entry is already there (a stopped thread keeps its
            // place in SCHEDULER; `pick_next` skips it while the flag is set).
            // Clearing the flag is therefore the entire resume -- without it
            // the scheduler would keep skipping the thread and SIGCONT would
            // silently do nothing.
            p.stopped.store(false, core::sync::atomic::Ordering::Release);
            resumed = true;
        } else if p.status == ProcessStatus::Stopped && sig != crate::arch::x86_64::abi::SIGCONT {
            // A fatal signal aimed at a *stopped* process must kill it now.
            //
            // Queuing it instead leaves the process stopped and asleep: the
            // only thing that could dispatch the thread to deliver the signal
            // is the very resume we are not doing, so the parent waits in
            // waitpid() forever. Linux tears a stopped process down
            // immediately for any signal that would terminate it.
            p.pending |= 1u64 << (sig - 1);
            p.sigqueue.push_back(crate::tasks::SigInfo { signo: sig, code: crate::tasks::SI_USER, pid: my_pid, value: 0 });
            // Mark it runnable so the scheduler reaches the fatal-signal check
            // and exits the group.
            p.status = ProcessStatus::Running;
            p.stopped.store(false, core::sync::atomic::Ordering::Release);
            resumed = true;
        } else {
            p.pending |= 1u64 << (sig - 1);
            p.sigqueue.push_back(crate::tasks::SigInfo { signo: sig, code: crate::tasks::SI_USER, pid: my_pid, value: 0 });
        }
        drop(p);
        drop(table);
        // Wake any thread of this process that is blocked in nanosleep, so
        // it resumes promptly and delivers the signal.  Lock order respected:
        // PROCESS_TABLE is fully released before we take SCHEDULER here.
        crate::tasks::wake_sleep_waiters_for_pid(pid as u64);
        // Wake every *blocked* thread of this process, not just sleepers.
        //
        // A thread parked in a blocking read (a pty read waiting for input is
        // the common case) never returns to user mode on its own, so a fatal
        // signal queued for it is never delivered and the process cannot die.
        // The parent then blocks in waitpid() forever — the classic "child
        // ignores SIGTERM" hang, caused here by parking rather than by the
        // signal. Waking it lets the scheduler reach the fatal-signal check.
        crate::tasks::wake_blocked_for_pid(pid as u64);
        // Wake the thread itself, not just an idle CPU.
        //
        // A thread stopped by job control (SIGTTIN/SIGTTOU on terminal I/O)
        // marked itself stopped and then slept inside its read. Clearing the
        // stopped flag is not enough: the thread is in a wait queue, and the
        // only thing that could dispatch it — and so deliver this signal — is
        // a resume that never happens on its own. Sweeping the wait queues is
        // what makes both the resume and a queued fatal signal take effect.
        //
        // Done for every signal, not just SIGCONT: `kill(child, SIGTERM)` on
        // a thread asleep in a tty read has to reach it too.
        //
        // Takes SCHEDULER, so it must come after PROCESS_TABLE is released
        // (invariant 1). `enqueue_with_boost` also bumps RUNNABLE_COUNT,
        // releasing a CPU parked in the idle loop.
        let _ = resumed;
        crate::tasks::wake_parked_for_pid(pid as u64);
        // Wake the parent's waitpid(WCONTINUED) if SIGCONT resumed a stopped
        // process. The parent is parked in CHILD_WAIT_QUEUE and nothing else
        // will wake it when the child is continued but doesn't exit.
        if let Some(ppid) = wake_parent_ppid {
            crate::tasks::wake_parked_for_pid(ppid);
        }
        // Threads parked by terminal job control re-test their foreground
        // condition on wake, so they need a nudge even when the sweep above
        // found nothing (a thread that parks after the sweep ran).
        crate::tasks::wake_jobcontrol_waiters();
        // ponytail: self-directed fatal signals (glibc abort() pattern) must
        // die before this syscall returns — the tick path can miss the window.
        if (pid as u64) == my_pid {
            crate::tasks::check_fatal_signal(sig);
            crate::tasks::deliver_self_signal_sync(0);
        }
        return 0;
    }
    ESRCH
}

/// Queue `sig` to `proc` from `from`, applying the ptrace-stop rule first.
///
/// A traced process that is not already stopped is made to stop on any signal
/// except SIGKILL / SIGCONT (which must always kill / resume): the signal is
/// queued and the process marked stopped, and the tracer's (and, if
/// different, the parent's) waitpid(WUNTRACED) is woken. Returns true if a
/// ptrace-stop was taken. No locks may be held by the caller.
fn queue_signal_ptrace(
    proc: &Arc<SpinLock<Process>>,
    sig: i32,
    from: u64,
    code: i32,
    value: i64,
) -> bool {
    let mut p = proc.lock();
    let tracer = p.tracer_pid;
    if tracer != 0
        && sig != crate::arch::x86_64::abi::SIGKILL
        && sig != crate::arch::x86_64::abi::SIGCONT
        && p.status != ProcessStatus::Stopped
    {
        p.status = ProcessStatus::Stopped;
        p.stopped.store(true, core::sync::atomic::Ordering::Release);
        p.stop_signal = sig;
        p.ptrace_sig = sig;
        p.pending |= 1u64 << (sig - 1);
        p.sigqueue.push_back(crate::tasks::SigInfo {
            signo: sig,
            code,
            pid: from,
            value,
        });
        // Snapshot the tracee for PTRACE_GETSIGINFO / PTRACE_GETREGSET before
        // releasing the lock and waking the tracer; the tracer can then query
        // the stop immediately. `apply_pending_signals_sync` would also set
        // this, but it runs after `wake_parked_for_pid(tracer)` returns, so
        // the tracer could otherwise observe a stop with no snapshot yet.
        if p.ptrace_thread.is_none() {
            p.ptrace_thread = p
                .threads
                .values()
                .next()
                .cloned()
                .map(|a| a.clone());
        }
        let ppid = p.ppid;
        drop(p);
        crate::tasks::wake_parked_for_pid(tracer);
        if ppid != 0 && ppid != tracer {
            crate::tasks::wake_parked_for_pid(ppid);
        }
        return true;
    }
    p.pending |= 1u64 << (sig - 1);
    p.sigqueue.push_back(crate::tasks::SigInfo {
        signo: sig,
        code,
        pid: from,
        value,
    });
    false
}

pub(super) fn sys_sigqueue(pid: i64, sig: i32, value: i64) -> u64 {
    if sig < 1 || sig > 31 {
        return EINVAL;
    }
    if pid <= 0 {
        return EINVAL;
    }
    let my_pid = with_current_process(|pp| pp.pid);
    let proc = {
        let table = PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return ESRCH,
        }
    };
    if proc.lock().status == ProcessStatus::Zombie {
        return 0;
    }
    // PID-1 protection (spec §4): same predicate as sys_kill — sender
    // ns cloned-and-dropped, predicate locks the target alone (§1).
    // Dropped signals return success, this site's convention.
    let sender_ns = with_current_process(|pp| Arc::clone(&pp.namespaces.pidns));
    if !crate::tasks::signal_permitted_to(&proc, sig, &sender_ns) {
        return 0;
    }
    queue_signal_ptrace(&proc, sig, my_pid, crate::tasks::SI_QUEUE, value);
    if (pid as u64) == my_pid {
        crate::tasks::check_fatal_signal(sig);
    }
    0
}

pub(super) fn sys_rt_sigqueueinfo(pid: i64, sig: i32, uinfo: u64) -> u64 {
    if sig < 1 || sig > 31 {
        return EINVAL;
    }
    if pid <= 0 {
        return EINVAL;
    }
    // Linux rt_sigqueueinfo(tgid,sig, siginfo_t *uinfo) — uinfo carries si_value at 24 (sival_int) / 32 (sival_ptr)
    let value: i64 = if uinfo != 0 && validate_user_read_range(uinfo, 128) {
        unsafe { core::ptr::read_unaligned((uinfo + 24) as *const i32) as i64 }
    } else {
        0
    };
    let my_pid = with_current_process(|pp| pp.pid);
    let proc = {
        let table = PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return ESRCH,
        }
    };
    if proc.lock().status == ProcessStatus::Zombie {
        return 0;
    }
    // PID-1 protection (spec §4): same predicate as sys_kill — sender
    // ns cloned-and-dropped, predicate locks the target alone (§1).
    // Dropped signals return success, this site's convention.
    let sender_ns = with_current_process(|pp| Arc::clone(&pp.namespaces.pidns));
    if !crate::tasks::signal_permitted_to(&proc, sig, &sender_ns) {
        return 0;
    }
    queue_signal_ptrace(&proc, sig, my_pid, crate::tasks::SI_QUEUE, value);
    if (pid as u64) == my_pid {
        crate::tasks::check_fatal_signal(sig);
    }
    0
}

pub(super) fn sys_uname(buf: *mut u8) -> u64 {
    if !validate_user_write_range(buf as u64, 390) {
        return EFAULT;
    }
    let hostname = with_current_process(|p| p.namespaces.utsns.hostname.lock().clone());
    unsafe {
        core::ptr::write_bytes(buf, 0, 390);
        core::ptr::copy_nonoverlapping(b"DragoOS\0".as_ptr(), buf.add(0), 8);
        let hn = hostname.as_bytes();
        let len = hn.len().min(64);
        core::ptr::copy_nonoverlapping(hn.as_ptr(), buf.add(65), len);
        core::ptr::copy_nonoverlapping(b"1.0.0\0".as_ptr(), buf.add(130), 6);
        core::ptr::copy_nonoverlapping(b"1.0\0".as_ptr(), buf.add(195), 4);
        core::ptr::copy_nonoverlapping(b"x86_64\0".as_ptr(), buf.add(260), 7);
    }
    0
}

/// `sethostname(name, len)` — set the UTS namespace hostname.
/// Requires CAP_SYS_ADMIN.
pub(super) fn sys_sethostname(name_ptr: u64, len: usize) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
            return EPERM;
        }
    }
    if !validate_user_read_range(name_ptr, len) {
        return EFAULT;
    }
    let name = unsafe { core::slice::from_raw_parts(name_ptr as *const u8, len) };
    let name_str = core::str::from_utf8(name).unwrap_or("").to_string();
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    *p.namespaces.utsns.hostname.lock() = name_str;
    drop(p);
    0
}

/// `setdomainname(name, len)` — set the UTS namespace domainname.
/// Requires CAP_SYS_ADMIN.
pub(super) fn sys_setdomainname(name_ptr: u64, len: usize) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
            return EPERM;
        }
    }
    if !validate_user_read_range(name_ptr, len) {
        return EFAULT;
    }
    let name = unsafe { core::slice::from_raw_parts(name_ptr as *const u8, len) };
    let name_str = core::str::from_utf8(name).unwrap_or("").to_string();
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    *p.namespaces.utsns.domainname.lock() = name_str;
    drop(p);
    0
}

pub(super) fn sys_arch_prctl(code: u64, addr: u64) -> u64 {
    const ARCH_SET_GS: u64 = 0x1001;
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    const ARCH_GET_GS: u64 = 0x1004;
    const ARCH_GET_CPUID: u64 = 0x1012;
    match code {
        ARCH_SET_FS | ARCH_SET_GS => {
            // In syscall context GS_BASE holds the per-CPU pointer and
            // KERNEL_GS_BASE holds the user GS slot (swapgs convention):
            // WRMSR IA32_KERNEL_GS_BASE writes the inactive user slot —
            // exactly where the matching swapgs on return will read it.
            // (Writing IA32_GS_BASE here would clobber the per-CPU ptr.)
            let msr = if code == ARCH_SET_FS {
                IA32_FS_BASE
            } else {
                crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE
            };
            // Store into the Thread FIRST, wrmsr second. Syscall bodies run
            // with IF=1, so a timer preemption between wrmsr and the store
            // would let the dispatch path (smp.rs wrmsr from Thread.fs_base)
            // clobber the MSR with the stale value on resume, and the store
            // would then land with no MSR write behind it -- the new image
            // runs with the old FS base. Store-first is self-healing: a
            // preemption in either window is repaired by the dispatch wrmsr
            // from the stored value.
            if let Some(mut t) = crate::tasks::current_thread() {
                if code == ARCH_SET_FS {
                    t.lock().fs_base = addr;
                } else {
                    t.lock().gs_base = addr;
                }
                crate::tasks::set_current_thread(Some(t));
            }
            unsafe {
                wrmsr(msr, addr);
            }
            0
        }
        ARCH_GET_FS | ARCH_GET_GS => {
            if !validate_user_write_range(addr, 8) {
                return EFAULT;
            }
            let v = crate::tasks::current_thread()
                .map(|t| if code == ARCH_GET_FS { t.lock().fs_base } else { t.lock().gs_base })
                .unwrap_or(0);
            unsafe {
                core::ptr::write_unaligned(addr as *mut u64, v);
            }
            0
        }
        ARCH_GET_CPUID => {
            if !validate_user_write_range(addr, 8) {
                return EFAULT;
            }
            unsafe {
                core::ptr::write_unaligned(addr as *mut u64, 1);
            }
            0
        }
        _ => EINVAL,
    }
}

pub(super) fn sys_reboot(magic1: usize, magic2: usize, cmd: usize, _arg: usize) -> u64 {
    const LINUX_REBOOT_CMD_RESTART: usize = 0x01234567;
    const LINUX_REBOOT_CMD_HALT: usize = 0xCDEF0123;
    const LINUX_REBOOT_CMD_CAD_ON: usize = 0x89ABCDEF;
    const LINUX_REBOOT_CMD_CAD_OFF: usize = 0x00000000;
    const LINUX_REBOOT_CMD_POWER_OFF: usize = 0x4321FEDC;
    const LINUX_REBOOT_CMD_RESTART2: usize = 0xA1B2C3D4;

    crate::tprintln!("sys_reboot: magic1={:#x}, magic2={:#x}, cmd={:#x}", magic1, magic2, cmd);

    let is_root = with_current_process(|p| p.euid == 0);
    if !is_root {
        return EPERM;
    }

    match cmd {
        LINUX_REBOOT_CMD_POWER_OFF | LINUX_REBOOT_CMD_HALT => {
            crate::arch::x86_64::acpi::poweroff();
        }
        LINUX_REBOOT_CMD_RESTART | LINUX_REBOOT_CMD_RESTART2 => {
            crate::arch::x86_64::acpi::reboot();
        }
        LINUX_REBOOT_CMD_CAD_ON | LINUX_REBOOT_CMD_CAD_OFF => 0,
        _ => EINVAL,
    }
}

pub(super) fn sys_set_tid_address(tidptr: u64) -> u64 {
    let cpu_id = crate::smp::current_cpu_id();
    let mut cpus = crate::smp::CPUS[cpu_id as usize].lock();
    if let Some(t) = cpus.as_mut().and_then(|c| c.current.as_mut()) {
        t.lock().clear_child_tid = Some(tidptr);
        t.lock().id
    } else {
        1
    }
}

pub(super) fn sys_rt_tgsigqueueinfo(tgid: i64, tid: i64, sig: i32, uinfo: u64) -> u64 {
    if sig < 1 || sig > 31 {
        return EINVAL;
    }
    if tgid <= 0 || tid <= 0 {
        return EINVAL;
    }
    // Linux rt_tgsigqueueinfo(tgid, tid, sig, siginfo_t *uinfo)
    let value: i64 = if uinfo != 0 && validate_user_read_range(uinfo, 128) {
        unsafe { core::ptr::read_unaligned((uinfo + 24) as *const i32) as i64 }
    } else {
        0
    };
    let my_pid = with_current_process(|pp| pp.pid);
    // Sender pidns for the PID-1 predicate (spec §4): cloned under the
    // current process's lock and dropped before returning (§1).
    let sender_ns = with_current_process(|pp| Arc::clone(&pp.namespaces.pidns));
    let table = PROCESS_TABLE.lock();
    // Find the target thread (by tid). In our model, threads are processes
    // sharing a thread group; tid is the thread's pid.
    if let Some(proc) = table.get(&(tid as u64)) {
        // Brief zombie probe under the target lock, dropped before the
        // PID-1 predicate re-locks the target alone (non-reentrant
        // spinlock, §1) — same restructure as sys_kill. This site
        // pushes directly instead of queue_signal_ptrace, so the
        // predicate is applied here explicitly; the direct-push
        // semantics below are otherwise unchanged.
        {
            let p = proc.lock();
            if p.status == ProcessStatus::Zombie {
                drop(p);
                drop(table);
                return 0;
            }
        }
        // PID-1 protection (spec §4). Dropped signals return success,
        // this site's convention.
        if !crate::tasks::signal_permitted_to(proc, sig, &sender_ns) {
            drop(table);
            return 0;
        }
        let mut p = proc.lock();
        if p.status == ProcessStatus::Zombie {
            drop(p);
            drop(table);
            return 0;
        }
        // In our model, threads are processes; accept any valid tid.
        p.pending |= 1u64 << (sig - 1);
        p.sigqueue.push_back(crate::tasks::SigInfo { signo: sig, code: crate::tasks::SI_QUEUE, pid: my_pid, value });
        drop(p);
        drop(table);
        if (tid as u64) == my_pid {
            crate::tasks::check_fatal_signal(sig);
        }
        return 0;
    }
    ESRCH
}

pub(super) fn sys_tkill(tid: i64, sig: i32) -> u64 {
    sys_tgkill(tid, tid, sig)
}

pub(super) fn sys_tgkill(tgid: i64, tid: i64, sig: i32) -> u64 {
    let my_pid = with_current_process(|pp| pp.pid);
    if sig < 1 || sig > 31 {
        return EINVAL;
    }
    // `tid` names a thread; on Linux it must belong to `tgid`, but glibc's
    // `raise()` can hand a forked child a stale cached `tgid` (the pre-fork
    // parent pid) while `tid` is correct. Resolve the target thread by `tid`
    // first, then by `tgid`, so a self-directed signal reaches `my_pid`.
    let proc = {
        let table = PROCESS_TABLE.lock();
        let by_tid = table
            .get(&(tid as u64))
            .cloned()
            .or_else(|| {
                table
                    .values()
                    .find(|p| p.lock().threads.contains_key(&(tid as u64)))
                    .cloned()
            });
        match by_tid.or_else(|| table.get(&(tgid as u64)).cloned()) {
            Some(p) => p,
            None => return ESRCH,
        }
    };
    let is_self = proc.lock().pid == my_pid;
    // PID-1 protection (spec §4), before queue_signal_ptrace: its
    // ptrace-stop shortcut must not bypass the predicate for a traced
    // init. Sender ns cloned under the current process's lock and
    // dropped (with_current_process) before the predicate locks the
    // target alone (AGENTS.md §1). sys_tkill delegates here, so both
    // entry points are covered. Dropped signals return success.
    let sender_ns = with_current_process(|pp| Arc::clone(&pp.namespaces.pidns));
    if !crate::tasks::signal_permitted_to(&proc, sig, &sender_ns) {
        return 0;
    }
    queue_signal_ptrace(&proc, sig, my_pid, crate::tasks::SI_USER, 0);
    if is_self {
        // ponytail: self-directed fatal signals (glibc abort() pattern) must
        // die before this syscall returns — the tick path can miss the window
        // entirely, letting execution fall through to abort's hlt trap.
        crate::tasks::check_fatal_signal(sig);
        // A SIG_DFL stop or ptrace trap queued during this syscall was not
        // visible at syscall entry (`pending_seen`); apply it before
        // returning to user mode instead of running ahead into _exit.
        crate::tasks::apply_pending_signals_sync();
    }
    0
}

pub(super) fn sys_gettid() -> u64 {
    let thread = crate::tasks::current_thread().expect("No current thread for gettid");
    thread.lock().id
}

/// `setpgid(2)`.
///
/// This was a stub returning 0, so `setpgid` always "succeeded" while changing
/// nothing. A shell could put a job in the background, `tcsetpgrp` in the child,
/// and the foreground-group concept had no state behind it.
pub(super) fn sys_setpgid(pid: i64, pgid: i64) -> u64 {
    // Linux lets a process move only itself or one of its own children.
    let me = with_current_process(|p| p.pid);
    let target_pid = if pid <= 0 { me } else { pid as u64 };
    if target_pid != me && target_pid != 0 {
        // Moving a child requires it to be our child and not yet exec'd; the
        // "not yet exec'd" rule is not tracked, so the parent check is what we
        // can honour. A cross-tree move is refused rather than silently applied.
        let mine = {
            let t = crate::tasks::PROCESS_TABLE.lock();
            match t.get(&target_pid) {
                Some(p) => p.lock().ppid == me,
                None => false,
            }
        };
        if !mine {
            return ESRCH;
        }
    }
    if pgid < 0 {
        return EINVAL;
    }
    // pgid 0 means "the target's own pid".
    let new_pgid = if pgid == 0 { target_pid } else { pgid as u64 };

    let table = PROCESS_TABLE.lock();
    let Some(proc) = table.get(&target_pid) else {
        return ESRCH;
    };
    {
        let mut p = proc.lock();
        if p.status == ProcessStatus::Zombie {
            return ESRCH;
        }
        p.pgid = new_pgid;
    }
    0
}

/// `getpgid(2)` (x86-64 172) — was not dispatched at all.
pub(super) fn sys_getpgid(pid: i64) -> u64 {
    let me = with_current_process(|p| p.pid);
    let target = if pid <= 0 { me } else { pid as u64 };
    if target == me {
        return with_current_process(|p| {
            // pgid is stored globally; translate to the caller's PID namespace,
            // the same way getpid() translates p.pid. Without this, getpgid()
            // returns the global pgid while getpid() returns the local pid,
            // and they disagree whenever PidNamespaceModel assigned local ids
            // that differ from global ids (register() hands out 1,2,3,...).
            p.namespaces
                .pidns
                .to_local(p.pgid)
                .map(|l| l as u64)
                .unwrap_or(p.pgid)
        });
    }
    let table = PROCESS_TABLE.lock();
    match table.get(&target) {
        Some(proc) => {
            let p = proc.lock();
            if p.status == ProcessStatus::Zombie {
                ESRCH
            } else {
                p.namespaces
                    .pidns
                    .to_local(p.pgid)
                    .map(|l| l as u64)
                    .unwrap_or(p.pgid)
            }
        }
        None => ESRCH,
    }
}

/// `getpgrp(2)` (x86-64 173) — getpgid(0), the call a shell makes to find out
/// which group currently owns the terminal.
pub(super) fn sys_getpgrp() -> u64 {
    sys_getpgid(0)
}

pub(super) fn sys_setsid() -> u64 {
    // POSIX: fail with EPERM if the caller is already a process group leader.
    // Without that check a caller could create a second session while keeping
    // its old group, and a child could then never detach cleanly.
    let _me = with_current_process(|p| p.pid);
    let is_leader = with_current_process(|p| p.pgid == p.pid);
    if is_leader {
        return crate::arch::x86_64::syscalls::EPERM;
    }
    with_current_process(|p| {
        p.sid = p.pid;
        p.pgid = p.pid;
        // A new session has no controlling terminal until TIOCSCTTY.
        p.ctty_vt = 0;
        p.ctty_owner_sid = 0;
        p.pid
    })
}

/// `getsid(2)` (x86-64 124) — the session leader's pid.
///
/// This returned `p.pid`, not `p.sid`. For a session *leader* those are the
/// same number, so every caller that was its own leader got the right answer by
/// accident and the bug was invisible. Any other member of a session got its own
/// pid back, which is wrong for every process but one per session.
///
/// `sid` exists on `Process` precisely so this can be answered; it was simply
/// never read. Caught by initrd/jobctltest.c, which forks a session member and
/// asserts `getsid(0) == getppid()` — the leader's pid.
pub(super) fn sys_getsid(pid: i64) -> u64 {
    if pid == 0 {
        with_current_process(|p| {
            p.namespaces
                .pidns
                .to_local(p.sid)
                .map(|l| l as u64)
                .unwrap_or(p.sid)
        })
    } else {
        let table = PROCESS_TABLE.lock();
        if let Some(proc) = table.get(&(pid as u64)) {
            let p = proc.lock();
            if p.status == ProcessStatus::Zombie {
                return ESRCH;
            }
            p.namespaces
                .pidns
                .to_local(p.sid)
                .map(|l| l as u64)
                .unwrap_or(p.sid)
        } else {
            ESRCH
        }
    }
}

pub(super) fn sys_getpriority(_which: i32, _who: i32) -> u64 {
    match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (20 - p.nice) as u64
        }
        None => ESRCH,
    }
}

pub(super) fn sys_setpriority(_which: i32, _who: i32, prio: i32) -> u64 {
    match crate::tasks::current_thread() {
        Some(mut t) => {
            let new_nice = {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                let new_nice = prio.clamp(-20, 19);
                p.nice = new_nice;
                new_nice
            };
            t.lock().nice = new_nice;
            crate::tasks::set_current_thread(Some(t));
            0
        }
        None => ESRCH,
    }
}

/// `times(buf)`: fills `struct tms` and returns clock ticks since boot.
#[repr(C)]
struct Tms {
    tms_utime: i64,
    tms_stime: i64,
    tms_cutime: i64,
    tms_cstime: i64,
}

pub(super) fn sys_times(buf_ptr: u64) -> u64 {
    if !validate_user_write_range(buf_ptr, core::mem::size_of::<Tms>()) {
        return EFAULT;
    }
    let (utime, stime) = with_current_process(|p| (p.utime, p.stime));
    let tms = Tms {
        tms_utime: utime as i64,
        tms_stime: stime as i64,
        tms_cutime: 0,
        tms_cstime: 0,
    };
    unsafe {
        core::ptr::write(buf_ptr as *mut Tms, tms);
    }
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

/// `getrusage(who, usage)`: fills `struct rusage`. Only RUSAGE_SELF (0) is
/// meaningfully supported; children times are not tracked.
#[repr(C)]
struct RUsage {
    ru_utime: [u64; 2], // timeval { sec, usec }
    ru_stime: [u64; 2],
    ru_maxrss: u64,
    ru_ixrss: u64,
    ru_idrss: u64,
    ru_isrss: u64,
    ru_minflt: u64,
    ru_majflt: u64,
    ru_nswap: u64,
    ru_inblock: u64,
    ru_oublock: u64,
    ru_msgsnd: u64,
    ru_msgrcv: u64,
    ru_nsignals: u64,
    ru_nvcsw: u64,
    ru_nivcsw: u64,
}

pub(super) fn sys_getrusage(who: i32, usage_ptr: u64) -> u64 {
    if who != 0 && who != -1 {
        return EINVAL;
    }
    if !validate_user_write_range(usage_ptr, core::mem::size_of::<RUsage>()) {
        return EFAULT;
    }
    let (utime, stime) = with_current_process(|p| (p.utime, p.stime));
    let r = RUsage {
        ru_utime: [utime / 1000, (utime % 1000) * 1000],
        ru_stime: [stime / 1000, (stime % 1000) * 1000],
        ru_maxrss: 0,
        ru_ixrss: 0,
        ru_idrss: 0,
        ru_isrss: 0,
        ru_minflt: 0,
        ru_majflt: 0,
        ru_nswap: 0,
        ru_inblock: 0,
        ru_oublock: 0,
        ru_msgsnd: 0,
        ru_msgrcv: 0,
        ru_nsignals: 0,
        ru_nvcsw: 0,
        ru_nivcsw: 0,
    };
    unsafe {
        core::ptr::write(usage_ptr as *mut RUsage, r);
    }
    0
}

pub(super) fn sys_prlimit64(
    pid: i64,
    resource: usize,
    new_rlim_ptr: *const crate::tasks::RLimit,
    old_rlim_ptr: *mut crate::tasks::RLimit,
) -> u64 {
    if resource >= crate::tasks::RLIM_NLIMITS {
        return EINVAL;
    }
    let target_arc = if pid == 0 {
        let t = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return ESRCH,
        };
        t.lock().process.clone()
    } else {
        let table = PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return ESRCH,
        }
    };

    if !old_rlim_ptr.is_null() {
        if !validate_user_write_range(
            old_rlim_ptr as u64,
            core::mem::size_of::<crate::tasks::RLimit>(),
        ) {
            return EFAULT;
        }
        let cur = target_arc.lock().rlimits[resource];
        unsafe {
            core::ptr::write(old_rlim_ptr, cur);
        }
    }

    if !new_rlim_ptr.is_null() {
        if !validate_user_read_range(
            new_rlim_ptr as u64,
            core::mem::size_of::<crate::tasks::RLimit>(),
        ) {
            return EFAULT;
        }
        let new_rlim = unsafe { *new_rlim_ptr };
        let mut p = target_arc.lock();
        p.rlimits[resource] = new_rlim;
        if resource == crate::tasks::RLIMIT_STACK {
            if let Some(vma) = p
                .mm
                .vmas
                .lock()
                .vmas
                .iter_mut()
                .find(|v| v.kind == crate::memory::vma::VmaKind::Stack)
            {
                let stack_top = vma.end;
                vma.start = stack_top.saturating_sub(new_rlim.rlim_cur);
            }
        }
    }

    0
}

pub(super) fn sys_getrlimit(resource: usize, rlim_ptr: *mut crate::tasks::RLimit) -> u64 {
    sys_prlimit64(0, resource, core::ptr::null(), rlim_ptr)
}

pub(super) fn sys_setrlimit(resource: usize, rlim_ptr: *const crate::tasks::RLimit) -> u64 {
    sys_prlimit64(0, resource, rlim_ptr, core::ptr::null_mut())
}
