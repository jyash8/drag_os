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
            .to_local_pid(p.pid)
            .map(|l| l as u64)
            .unwrap_or(p.pid)
    })
}

pub(super) fn sys_getppid() -> u64 {
    with_current_process(|p| {
        // Translate parent's global pid to local pid in our namespace.
        p.namespaces
            .pidns
            .to_local_pid(p.ppid)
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
    // Linux clears ambient capabilities on credential/uid transitions.
    if mapped_uid != 0 {
        p.cap_ambient = 0;
    }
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
                if nfd < p.files.lock().fd_cloexec.len() {
                    p.files.lock().fd_cloexec[nfd] = true;
                }
                drop(p);
                crate::tasks::set_current_thread(Some(t));
            }
            nfd as u64
        }
        Err(e) => e,
    }
}

/// Resolve a pidfd to its target pid: fd table -> PidFdNode. The pidfd
/// vnode carries only a pid; liveness is the caller's job (PROCESS_TABLE
/// at use time). All locks are dropped before returning.
pub(super) fn pidfd_target(pidfd: i32) -> Result<u64, u64> {
    if pidfd < 0 {
        return Err(EBADF);
    }
    let t = crate::tasks::current_thread().ok_or(EBADF)?;
    let of = {
        let proc_tmp = t.lock().process.clone();
        let p = proc_tmp.lock();
        p.files.lock().fd_table.get(pidfd as usize).cloned().flatten()
    }
    .ok_or(EBADF)?;
    let g = of.lock();
    match &g.vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => node
            .as_any()
            .downcast_ref::<crate::fs::pidfd::PidFdNode>()
            .map(|n| n.0)
            .ok_or(EBADF),
        _ => Err(EBADF),
    }
}

/// `pidfd_send_signal(2)`: signal the process named by a pidfd.
/// `info_ptr` must be NULL (custom siginfo delivery is not supported;
/// documented divergence). sig==0 performs the existence/permission check.
pub(super) fn sys_pidfd_send_signal(pidfd: i32, sig: i32, info_ptr: u64, flags: u32) -> u64 {
    if flags != 0 || info_ptr != 0 {
        return EINVAL;
    }
    if sig < 0 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    let target_pid: u64 = match pidfd_target(pidfd) {
        Ok(pid) => pid,
        Err(e) => return e,
    };
    if !crate::tasks::PROCESS_TABLE.lock().contains_key(&target_pid) {
        return ESRCH;
    }
    if sig == 0 {
        return 0;
    }
    // A pidfd carries a kernel-global pid: bypass the local translation.
    kill_global(target_pid as i64, sig)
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
    const CLONE_PIDFD: u64 = 0x0000_1000;
    const CLONE_CLEAR_SIGHAND: u64 = 0x1_0000_0000;
    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_FS: u64 = 0x0000_0200;
    const CLONE_FILES: u64 = 0x0000_0400;
    const CLONE_VFORK: u64 = 0x0000_4000;

    // clone3 (syscall 435) passes arguments via `struct clone_args` in userspace:
    //   arg1 = pointer to struct clone_args, arg2 = size of struct
    // struct clone_args (88 bytes):
    //   [0] flags, [8] pidfd, [16] child_tid, [24] parent_tid,
    //   [32] exit_signal, [40] stack, [48] stack_size, [56] tls, ...
    let (flags, new_user_rsp, ptid_ptr, ctid_ptr, tls_val, r9_fn, pidfd_ptr) =
        if sys_no == 435 {
            let args_ptr = arg1;
            let args_size = arg2;
            if args_size < 88 {
                return EINVAL;
            }
            if !validate_user_read_range(args_ptr, 88) {
                return EFAULT;
            }
            // SAFETY: args_ptr validated readable for 88 bytes above.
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
                let pidfd_ptr = args[1];
                // clone3 flag validation (Linux copy_clone_args /
                // clone3_args_ok), pre-clone: known bits are bits
                // 7..=31 (CLONE_NEWTIME..CLONE_IO) plus
                // CLONE_CLEAR_SIGHAND (bit 32). Anything else --
                // CLONE_INTO_CGROUP (bit 33, unsupported) or unknown
                // high bits -- is EINVAL, never silently accepted.
                // CLEAR_SIGHAND contradicts CLONE_THREAD (which
                // requires sharing sighand) and a CLONE_PIDFD request
                // without a pidfd out-pointer is EINVAL.
                const CLONE3_KNOWN_FLAGS: u64 = 0x1_FFFF_FF80;
                if clone_flags & !CLONE3_KNOWN_FLAGS != 0 {
                    return EINVAL;
                }
                if clone_flags & CLONE_CLEAR_SIGHAND != 0
                    && clone_flags & CLONE_THREAD != 0
                {
                    return EINVAL;
                }
                if clone_flags & CLONE_PIDFD != 0 {
                    if pidfd_ptr == 0 {
                        return EINVAL;
                    }
                    if !validate_user_write_range(pidfd_ptr, 4) {
                        return EFAULT;
                    }
                }
                // Merge exit_signal into the low byte of flags (the
                // legacy-clone convention downstream code expects).
                // Masking only the low byte preserves flag bits
                // 8..=15 (VM/FS/FILES/SIGHAND/PIDFD/PTRACE/VFORK)
                // and above; the old !0xFFFF mask silently stripped
                // CLONE_PIDFD and CLONE_VFORK for every clone3 call.
                let flags = (clone_flags & !0xFF) | (exit_signal & 0xFF);
                // clone3: stack points to the LOWEST address; compute top
                let user_stack = if stack != 0 && stack_size != 0 {
                    stack + stack_size
                } else {
                    stack
                };
                // r9_fn unused for clone3: child continues from return point
                (flags, user_stack, parent_tid, child_tid, tls, 0, pidfd_ptr)
            }
        } else {
            (arg1, arg2, arg3, arg4, arg5, arg6, 0)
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
        let child_initial_r10 = arg4;

    let user_rip = regs.user_rip;
    let user_rflags = regs.user_rflags;
    let user_rsp = if new_user_rsp != 0 {
        new_user_rsp
    } else {
        regs.user_stack
    };

    let parent = crate::tasks::current_thread().expect("sys_clone: no current thread");
    let parent_seccomp = parent.lock().seccomp.clone();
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
        // Fork / posix_spawn: separate address space and new process.
        // Unified ID space: thread-group leader has tid == pid (Linux).
        let new_pid = next_tid();
        let new_tid = new_pid;
        // TEMP-DIAG (FF launcher child fate): FF-descendant forks.
        if crate::tasks::get_current_pid() >= 6 {
            static NFC: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NFC.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 120 {
                crate::dprintln!(
                    "[ffclone] parent={} child_pid={} flags={:#x} sys={} rsp={:#x} rip={:#x} pfs={:#x} tls={:#x} a5={:#x}",
                    crate::tasks::get_current_pid(), new_pid, flags, sys_no, user_rsp, user_rip, parent_fs, tls_val, arg5
                );
            }
        }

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
        // CLONE_VM|CLONE_VFORK (vfork/posix_spawn): the child runs in the
        // parent's address space until it execs or exits, so copying the
        // table skeleton is pure waste. The parent may be multithreaded:
        // the address space's TLB metadata (PCID, generation, active-CPU
        // mask) is shared through `Process.as_tlb`
        // (`memory::space::AsTlb`), so a mapping change by any thread of
        // either Process shoots down every CPU running the space -- what
        // the earlier single-threaded gate (FORK-COST.md gate 2) could
        // not guarantee. The kernel-side interleaving is then exactly
        // CLONE_THREAD's: one Mm, one MmLock, one AsTlb. The vfork
        // contract (the child only execs/exits, changing no mappings)
        // bounds what the CHILD does; concurrent parent threads are
        // ordinary shared-mm activity. See
        // artifacts/oom-fixes/VFORK-MT.md.
        let want_share = (flags & (CLONE_VM | CLONE_VFORK)) == (CLONE_VM | CLONE_VFORK);
        let vmas_snap;
        let (child_cr3, shared_tlb) = {
            let _mm_guard = mm_arc.write();
            let proc_arc = { let g = parent.lock(); g.process.clone() };
            let (child_cr3, shared_tlb) = {
                // cr3 + mm + AsTlb + the share decision under ONE process
                // lock: a sibling thread's exec updates all of them under
                // this lock, and the share-registry entry must name the
                // cr3 this child installs -- otherwise an exec's claim
                // could destroy a root the child is about to run in.
                let (parent_cr3, parent_mm, parent_tlb, share) = {
                    let p = proc_arc.lock();
                    let share = want_share
                        && crate::memory::space::share_address_space(p.cr3.0);
                    (p.cr3, p.mm.clone(), p.as_tlb.clone(), share)
                };
                // thread-lock-rca2 fix B: snapshot under the mm-write lock
                // (which protects the list), never under process.lock() -
                // a 41 KiB allocation inside that critical section is what
                // the OOM path died on. A shared child discards this table
                // (child.mm becomes the parent's), so only the copy path
                // pays for it.
                vmas_snap = if share {
                    crate::memory::vma::VmaList::default()
                } else {
                    parent_mm.vmas.lock().clone()
                };
                if share {
                    (parent_cr3, Some(parent_tlb))
                } else {
                    match crate::memory::space::fork_address_space_with_vmas(
                        parent_cr3,
                        HHDM_BASE.0,
                        Some(&vmas_snap),
                    ) {
                        Ok(c) => (c, None),
                        Err(_) => return EAGAIN,
                    }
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
            // The share path changes no parent PTE (no COW marking), so
            // it needs no flush.
            if shared_tlb.is_none() {
                crate::smp::flush_tlb_all_mm(&proc_arc);
            }
            (child_cr3, shared_tlb)
        };

        let child_process_obj = {
            let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
            let mut child = p.fork_from_with_vmas(new_pid, child_cr3, vmas_snap);
            if flags & CLONE_FILES != 0 || flags & CLONE_THREAD != 0 {
                child.files = p.files.clone();
            }
            if let Some(tlb) = &shared_tlb {
                // One address space, two Processes: share the VMA table,
                // its mm RW-lock and the TLB metadata so both sides
                // serialise on the same mm AND every shootdown reaches
                // both sides' CPUs (fork_from's fresh copies are dropped
                // here). The exec tail detaches the child from the AsTlb
                // when it enters its new image.
                child.mm = p.mm.clone();
                child.mm_lock = p.mm_lock.clone();
                child.as_tlb = tlb.clone();
            }
            if let Some(ns) = &new_namespaces {
                child.namespaces = ns.clone();
                // When creating a new user namespace, the child gains full
                // capabilities in that namespace (Linux semantics), regardless
                // of the parent's (possibly unprivileged) capabilities.
                if (ns_flags & CLONE_NEWUSER) != 0 {
                    child.caps = crate::fs::perm::CAP_ALL;
                    child.cap_effective = crate::fs::perm::CAP_ALL;
                    child.cap_permitted = crate::fs::perm::CAP_ALL;
                    child.cap_bounding = crate::fs::perm::CAP_ALL;
                    child.cap_inheritable = 0;
                    child.cap_ambient = 0;
                }
            }
            // CLONE_FS: propagate chroot/fchroot/chdir back to the parent
            // (used by Chromium's DropFileSystemAccess CLONE_FS|CLONE_VFORK
            // helper).
            if (flags & CLONE_FS) != 0 {
                child.fs_parent = Some(Arc::downgrade(&proc_tmp));
            }
            // CLONE_CLEAR_SIGHAND: reset every disposition to SIG_DFL
            // and clear pending/queued signals on the still-local
            // child (fork_from copied the parent's actions). The
            // blocked mask is inherited unchanged (Linux semantics);
            // this runs before the child is published anywhere.
            if flags & CLONE_CLEAR_SIGHAND != 0 {
                child.sigactions = [SigAction::default(); crate::tasks::NSIG_SLOTS];
                child.pending = 0;
                child.sigqueue.clear();
            }
            child
        };

        // Pid-namespace membership, before the child is published: the new
        // pid and its first thread's tid are registered in the child's
        // namespace and every ancestor (Linux: a process is a member of the
        // namespace it was created in and all ancestors). No process lock is
        // held here -- namespace locks are innermost (fs/ns.rs, AGENTS.md §1).
        {
            let child_pidns = Arc::clone(&child_process_obj.namespaces.pidns);
            child_pidns.register(new_pid);
            child_pidns.register_thread(new_tid, new_pid);
        }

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
            child_initial_r10,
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
    new_thread.seccomp = parent_seccomp.clone(); // per-thread filters survive fork/clone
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
        // CLONE_PIDFD (clone3): allocate the pidfd in the CALLER's fd
        // table (alloc_fd_for_vnode resolves the current thread) and
        // write the fd number to *pidfd before the child becomes
        // runnable -- no locks held here (AGENTS.md §1). The pointer
        // was validated writable pre-clone. O_CLOEXEC matches
        // pidfd_open's always-cloexec fd.
        if sys_no == 435 && flags & CLONE_PIDFD != 0 && pidfd_ptr != 0 {
            let vnode = crate::fs::vfs::VNode::FsNode {
                node: alloc::sync::Arc::new(crate::fs::pidfd::PidFdNode(new_pid)),
                cursor: 0,
            };
            if let Ok((_pid, nfd)) = super::epoll::alloc_fd_for_vnode(vnode, 0x80000) {
                // SAFETY: pidfd_ptr validated writable (4 bytes) pre-clone.
                unsafe {
                    *(pidfd_ptr as *mut u32) = nfd as u32;
                }
            }
        }
        crate::sched::rq_push(crate::smp::current_cpu_id() as usize, &new_thread, true);
        if let Some(done) = &vfork_done {
            crate::tasks::park_vfork_done(done);
        }
        if shared_tlb.is_some() {
            // The child may have changed translations in the shared
            // address space while this parent was parked (or before it
            // parked): this CPU left the space while parked, so no
            // shootdown could target it; drop its cached entries before
            // returning to user mode. See flush_current_tlb_all /
            // artifacts/oom-fixes/VFORK-MT.md.
            crate::memory::space::flush_current_tlb_all();
        }
        new_pid
    } else {
        // Thread creation within shared process
        // The Thread is moved into the scheduler queue below, and the process
        // keeps its own handle on it, so it is cloned rather than moved.
        let shared_process = parent.lock().process.clone();
        shared_process.lock().threads_count += 1;
        let new_tid = crate::tasks::next_tid();
        // Threads are pids of their namespace too: register the tid in the
        // process's pidns chain before the thread can run. Only where the
        // process itself is a member (a process that unshared a pid
        // namespace stays outside it until it forks).
        {
            let (shared_pidns, shared_pid) = {
                let sp = shared_process.lock();
                (Arc::clone(&sp.namespaces.pidns), sp.pid)
            };
            shared_pidns.register_thread(new_tid, shared_pid);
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
            child_initial_r10,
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
    new_thread.seccomp = parent_seccomp.clone();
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
        // CLONE_PIDFD with CLONE_THREAD (clone3): the pidfd names the
        // thread-group leader (Linux pidfds are group handles), so
        // poll-readiness tracks the leader's exit. Same allocation /
        // write-before-runnable discipline as the process branch;
        // no locks held here. (CLEAR_SIGHAND is EINVAL with THREAD
        // pre-clone, so no sighand reset is possible -- or needed --
        // on this shared-sighand path.)
        if sys_no == 435 && flags & CLONE_PIDFD != 0 && pidfd_ptr != 0 {
            let leader_pid = shared_process.lock().pid;
            let vnode = crate::fs::vfs::VNode::FsNode {
                node: alloc::sync::Arc::new(crate::fs::pidfd::PidFdNode(leader_pid)),
                cursor: 0,
            };
            if let Ok((_pid, nfd)) = super::epoll::alloc_fd_for_vnode(vnode, 0x80000) {
                // SAFETY: pidfd_ptr validated writable (4 bytes) pre-clone.
                unsafe {
                    *(pidfd_ptr as *mut u32) = nfd as u32;
                }
            }
        }
        crate::sched::rq_push(crate::smp::current_cpu_id() as usize, &new_thread, true);
        // TEMP-DIAG (GOAL-2): FF (pid6) thread creation -- the hung
        // FUTEX_WAIT val=2 has no other thread in pid6 at hang time;
        // was any signaler thread ever created? (ffclone above only
        // traces CLONE_THREAD==0 forks.) Delete after diagnosis.
        if crate::tasks::get_current_pid() == 6 {
            static NFT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NFT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 120 {
                crate::dprintln!("[ffthread] pid=6 new_tid={} flags={:#x} ctid={:#x} settls={}", new_tid, flags, ctid_ptr, (flags & CLONE_SETTLS) != 0);
            }
        }
        new_tid
    }
}

pub(super) fn sys_fork(regs: SyscallRegs, is_vfork: bool) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Fork);
    // is_vfork (syscall 58): additionally arm the child's vfork_done
    // and park the parent until the child execs/exits (audit B3) —
    // the least invasive shape vs. re-dispatching through sys_clone.
    // Use the syscall-entry snapshot, NOT the per-CPU CpuState: IF=1 here,
    // so a tick can preempt us and another thread's syscall on this CPU
    // overwrites CpuState.{user_rip,user_rflags,user_stack}. Reading the
    // live CPU slot gave fork children another binary's return RIP
    // (0x41ed0d from /bin/sh) while mapping the parent's address space.
    let user_rip = regs.user_rip;
    let user_rflags = regs.user_rflags;
    let user_rsp = regs.user_stack;

    let (parent_fs, parent_sigmask, parent_gs) = {
        let parent = crate::tasks::current_thread().expect("fork: no current thread");
        let g = parent.lock();
        (g.fs_base, g.sigmask, g.gs_base)
    };

    // vfork(2) shares the address space with its parent until the child
    // execs/exits (Linux: vfork == clone(CLONE_VM|CLONE_VFORK|SIGCHLD)).
    // Same ownership registry and shared-AsTlb path as sys_clone's
    // CLONE_VM|CLONE_VFORK arm (multithreaded parents included) -- see
    // the comment there and artifacts/oom-fixes/VFORK-MT.md.
    let vmas_snap;
    let (child_cr3, shared_tlb) = {
        let parent = crate::tasks::current_thread().expect("fork: no current thread");
        let mm_arc = { let proc = parent.lock().process.clone(); proc.lock().mm_lock.clone() };
        let _mm_guard = mm_arc.write();
        let proc_arc = { let g = parent.lock(); g.process.clone() };
        // cr3 + mm + AsTlb + the share decision under ONE process lock
        // (see sys_clone: a sibling exec updates all of them there).
        let (parent_cr3, parent_mm, parent_tlb, share) = {
            let p = proc_arc.lock();
            let share = is_vfork
                && crate::memory::space::share_address_space(p.cr3.0);
            (p.cr3, p.mm.clone(), p.as_tlb.clone(), share)
        };
        // thread-lock-rca2 fix B: snapshot under the mm-write lock
        // (which protects the list), not under process.lock() - see
        // sys_clone. A shared child discards this table.
        vmas_snap = if share {
            crate::memory::vma::VmaList::default()
        } else {
            parent_mm.vmas.lock().clone()
        };
        let (child_cr3, shared_tlb) = if share {
            (parent_cr3, Some(parent_tlb))
        } else {
            match crate::memory::space::fork_address_space_with_vmas(
                parent_cr3,
                HHDM_BASE.0,
                Some(&vmas_snap),
            ) {
                Ok(c) => (c, None),
                Err(_) => return EAGAIN,
            }
        };
        // Flush inside mm WRITE (see sys_clone): closes the stale-RW
        // lost-store window against concurrent COW breaks. The share
        // path changes no parent PTE, so it needs no flush.
        if shared_tlb.is_none() {
            crate::smp::flush_tlb_all_mm(&proc_arc);
        }
        (child_cr3, shared_tlb)
    };

    // Unified ID space: thread-group leader has tid == pid (Linux).
    let new_pid = next_tid();
    let new_tid = new_pid;

    let child_process_obj = {
        let parent = crate::tasks::current_thread().expect("fork: no current thread");
        let proc_tmp = parent.lock().process.clone(); let p = proc_tmp.lock();
        let mut child = p.fork_from_with_vmas(new_pid, child_cr3, vmas_snap);
        if let Some(tlb) = &shared_tlb {
            // One address space, two Processes (see sys_clone): VMA
            // table, mm RW-lock and TLB metadata are the parent's.
            child.mm = p.mm.clone();
            child.mm_lock = p.mm_lock.clone();
            child.as_tlb = tlb.clone();
        }
        child
    };

    // Pid-namespace membership before publication: new pid + first tid in
    // the child's namespace and every ancestor. No process lock held.
    {
        let child_pidns = Arc::clone(&child_process_obj.namespaces.pidns);
        child_pidns.register(new_pid);
        child_pidns.register_thread(new_tid, new_pid);
    }

    let child_process = Arc::new(SpinLock::new(child_process_obj));
    PROCESS_TABLE.lock().insert(new_pid, child_process.clone());

    let parent = crate::tasks::current_thread().expect("fork: no current thread");
    let fork_seccomp = parent.lock().seccomp.clone();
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
        0, // ...and the scratch-0 r10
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
    new_thread.seccomp = fork_seccomp;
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
    crate::sched::rq_push(crate::smp::current_cpu_id() as usize, &new_thread, true);
    if let Some(done) = &vfork_done {
        crate::tasks::park_vfork_done(done);
    }
    if shared_tlb.is_some() {
        // Shared address space: flush this CPU's cached translations
        // before returning to user mode (see sys_clone and
        // `flush_current_tlb_all`).
        crate::memory::space::flush_current_tlb_all();
    }

    new_pid
}

// Wait options (Linux uapi/linux/wait.h).
const WNOHANG: u32 = 0x1;
const WUNTRACED: u32 = 0x2; // == WSTOPPED for waitid
const WEXITED: u32 = 0x4;
const WCONTINUED: u32 = 0x8;
const WNOWAIT: u32 = 0x0100_0000;
const __WNOTHREAD: u32 = 0x2000_0000;
const __WALL: u32 = 0x4000_0000;
const __WCLONE: u32 = 0x8000_0000;
/// Bits wait4 accepts (Linux `kernel_wait4`: `options & ~(...)` → EINVAL).
const WAIT4_OPTIONS: u32 = WNOHANG | WUNTRACED | WCONTINUED | __WNOTHREAD | __WALL | __WCLONE;
/// Bits waitid accepts (adds WEXITED and WNOWAIT).
const WAITID_OPTIONS: u32 = WAIT4_OPTIONS | WEXITED | WNOWAIT;

pub(super) fn sys_wait4(pid: i64, status_ptr: *mut i32, options: u32, rusage_ptr: u64) -> u64 {
    if options & !WAIT4_OPTIONS != 0 {
        return EINVAL;
    }
    // pid == INT_MIN: `-pid` overflows in the group selector below.
    // wait4(2) documents ESRCH for this case.
    if pid == i64::MIN {
        return ESRCH;
    }
    if !status_ptr.is_null()
        && !validate_user_write_range(status_ptr as u64, core::mem::size_of::<i32>())
    {
        return EFAULT;
    }
    // Validate the rusage pointer ONCE here; the write happens once, after
    // the child is claimed. A bad pointer must not reap a child first
    // (Linux's copy_to_user order can lose the child; this is stricter and
    // the brief's "no TOCTOU, validate once, write once").
    if rusage_ptr != 0 && !validate_user_write_range(rusage_ptr, core::mem::size_of::<RUsage>()) {
        return EFAULT;
    }

    let want_stopped = (options & WUNTRACED) != 0;
    let want_continued = (options & WCONTINUED) != 0;

    // TEMP-DIAG (GOAL-2): pid5 (Chromium main) wait4 trace -- which
    // child does it wait for, and what state is that child in? The
    // thread dump alone showed only "BLOCKED ChildWait". Gated to
    // pid5, capped; delete after diagnosis. Snapshot helper: child
    // locks taken ALONE one at a time (AGENTS §1, sys_wait4 Phase B
    // discipline), parent lock only to clone the Arcs.
    let w4_caller: Option<(u64, u64)> = crate::tasks::current_thread().map(|t| {
        let (tid, proc) = { let g = t.lock(); (g.id, g.process.clone()) };
        (proc.lock().pid, tid)
    });
    let w4_is5 = w4_caller.map_or(false, |(p, _)| p == 5);
    if w4_is5 {
        static NW4E: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NW4E.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
            let (cpidw, ctidw) = w4_caller.unwrap();
            crate::dprintln!("[wait4] ENTER pid={} tid={} arg_pid={} opts={:#x}", cpidw, ctidw, pid, options);
        }
    }

    loop {
        let thread = crate::tasks::current_thread().expect("sys_wait4: no current thread");
        // Phase A: snapshot the child list. The parent lock is held ONLY for
        // the clone — never while locking a child. Parent->child nesting is
        // an ABBA deadlock against exit's child->parent path (observed as
        // SPIN DEADLOCK at the child lock under reap load). Lock order per
        // AGENTS.md: process.lock() is innermost, never nested outward.
        let (children, caller_pgid, caller_pid) = {
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            if p.children.is_empty() {
                // TEMP-DIAG (GOAL-2)
                if w4_is5 { crate::dprintln!("[wait4] RET ECHILD(no-children) arg_pid={}", pid); }
                return ECHILD;
            }
            (p.children.clone(), p.pgid, p.pid)
        };
        // Linux wait selector: pid>0 exact child; pid==0 children in the
        // caller's process group; pid==-1 any child; pid<-1 children in
        // process group -pid. (Previously every pid<=0 matched any child.)
        let pid_matches = |child_pid: u64, child_pgid: u64| -> bool {
            if pid > 0 {
                child_pid as i64 == pid
            } else if pid == 0 {
                child_pgid == caller_pgid
            } else if pid == -1 {
                true
            } else {
                child_pgid as i64 == -pid
            }
        };
        let has_matching_child = children.iter().any(|c| {
            let g = c.lock();
            pid_matches(g.pid, g.pgid)
        });
        if !has_matching_child {
            // TEMP-DIAG (GOAL-2)
            if w4_is5 { crate::dprintln!("[wait4] RET ECHILD(no-matching) arg_pid={}", pid); }
            return ECHILD;
        }
        // Phase B: find a zombie OR stopped/continued child with each child locked ALONE.
        let mut target = None;
        let mut target_pid = 0u64;
        let mut target_code = 0i32;
        // Signal that killed the child (0 = normal exit). Encoded into the
        // wait status below, so WIFSIGNALED matches Linux.
        let mut target_death = 0i32;
        // CPU time snapshot of the target, taken under this child's lock in
        // Phase B and carried into Phase C (parent lock held there: no new
        // parent→child nesting).
        let mut target_utime = 0u64;
        let mut target_stime = 0u64;
        let mut target_cutime = 0u64;
        let mut target_cstime = 0u64;
        for child_arc in &children {
            let child = child_arc.lock();
            let status = child.status;
            let matches_pid = pid_matches(child.pid, child.pgid);
            if matches_pid {
                if status == crate::tasks::ProcessStatus::Zombie {
                    target_pid = child.pid;
                    target_code = child.exit_code;
                    target_death = child.death_signal;
                    target_utime = child.utime;
                    target_stime = child.stime;
                    target_cutime = child.cutime;
                    target_cstime = child.cstime;
                    target = Some(child_arc.clone());
                    break;
                } else if status == crate::tasks::ProcessStatus::Stopped
                    && want_stopped
                    && (child.tracer_pid == 0 || child.tracer_pid == caller_pid)
                {
                    target_pid = child.pid;
                    target_code = child.stop_signal;
                    target_utime = child.utime;
                    target_stime = child.stime;
                    target_cutime = child.cutime;
                    target_cstime = child.cstime;
                    target = Some(child_arc.clone());
                    break;
                } else if child.continued && want_continued {
                    // Child was previously stopped and has been continued
                    target_pid = child.pid;
                    target_code = crate::arch::x86_64::abi::SIGCONT;
                    target_utime = child.utime;
                    target_stime = child.stime;
                    target_cutime = child.cutime;
                    target_cstime = child.cstime;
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
                    // Reaped: fold the child's own time plus everything IT
                    // reaped (grandchildren) into this parent's cutime/cstime
                    // (Linux wait_task_zombie). Only on a real reap, never a
                    // WUNTRACED/WCONTINUED report.
                    p.cutime = p
                        .cutime
                        .saturating_add(target_utime.saturating_add(target_cutime));
                    p.cstime = p
                        .cstime
                        .saturating_add(target_stime.saturating_add(target_cstime));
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
                // rusage: the reaped child's CPU time; zeroed for a
                // stopped/continued report (no term usage to report, and
                // Linux's wait4 wrapper zeroes the struct). Written once,
                // pointer validated at entry.
                if rusage_ptr != 0 {
                    let ru = if child_status == crate::tasks::ProcessStatus::Zombie {
                        RUsage::from_ticks(target_utime, target_stime)
                    } else {
                        RUsage::zeroed()
                    };
                    unsafe {
                        // User pointer: alignment is not guaranteed.
                        core::ptr::write_unaligned(rusage_ptr as *mut RUsage, ru);
                    }
                }
                // TEMP-DIAG (GOAL-2)
                if w4_is5 {
                    static NW4R: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                    if NW4R.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                        crate::dprintln!("[wait4] RET child={} code={} death={} arg_pid={}", target_pid, target_code, target_death, pid);
                    }
                }
                return target_pid;
            }
            // Lost the race: rescan.
            continue;
        }

        if (options & WNOHANG) != 0 {
            // WNOHANG
            // TEMP-DIAG (GOAL-2)
            if w4_is5 { crate::dprintln!("[wait4] RET 0(WNOHANG) arg_pid={}", pid); }
            return 0;
        }

        // Lost-wakeup fix: child may have exited between the check above and
        // the block. Exit sets parent pending SIGCHLD before waking. If pending
        // is set, loop again without blocking to reap the zombie.
        let pending = crate::tasks::current_thread().map(|t| crate::tasks::thread_process(&t).lock().pending & (1u64 << 16) != 0).unwrap_or(false);
        if pending {
            continue;
        }

        // TEMP-DIAG (GOAL-2): pid5 parking in wait4 -- snapshot every
        // child's (pid,status,exit_code) at park time, one child lock
        // at a time (parent lock dropped after the Arc clone above is
        // out of scope here; re-clone briefly). Names the child whose
        // exit never wakes us, to chain to its dump line.
        if w4_is5 {
            static NW4P: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NW4P.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                let kids = {
                    let proc_tmp = thread.lock().process.clone();
                    let p = proc_tmp.lock();
                    let arcs = p.children.clone();
                    drop(p);
                    arcs
                };
                let mut snap = alloc::string::String::new();
                for c in &kids {
                    let cg = c.lock();
                    snap.push_str(&alloc::format!("{}:{:?}/ec{},", cg.pid, cg.status, cg.exit_code));
                }
                crate::dprintln!("[wait4] PARK arg_pid={} opts={:#x} kids=[{}]", pid, options, snap);
            }
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::ChildWait);
        // TEMP-DIAG (GOAL-2): pid5 wait4 resumed from ChildWait park
        // (woken by child exit / kill sweep / spurious) -- the loop
        // rescans; a PARK without a following RET means the rescan
        // found no zombie and re-parked.
        if w4_is5 {
            static NW4W: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NW4W.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                crate::dprintln!("[wait4] WOKE arg_pid={} opts={:#x}", pid, options);
            }
        }
    }
}


/// waitid(2) core for IORING_OP_WAITID: idtype P_ALL=0/P_PID=1/P_PGID=2.
/// Fills the Linux x86-64 siginfo_t (128B): si_signo@0, si_errno@4,
/// si_code@8 (CLD_*), si_pid@16, si_uid@20, si_status@24. Options use
/// waitid bits: WNOHANG=1, WSTOPPED=2, WEXITED=4, WCONTINUED=8,
/// WNOWAIT=0x01000000 (report without reaping). `infop` may be NULL
/// (Linux's wrapper only writes when non-NULL).
pub(super) fn sys_waitid(idtype: u32, id: u32, infop: u64, options: u32) -> u64 {
    sys_waitid_rusage(idtype, id, infop, options, 0)
}

/// waitid with the 5th (rusage) argument Linux passes. Kept as a separate
/// entry point so the io_uring WAITID op (no rusage) keeps its 4-arg shape.
pub(super) fn sys_waitid_rusage(
    idtype: u32,
    id: u32,
    infop: u64,
    options: u32,
    rusage_ptr: u64,
) -> u64 {
    #[allow(dead_code)]
    const P_ALL: u32 = 0;
    const P_PID: u32 = 1;
    const P_PGID: u32 = 2;
    if idtype > P_PGID {
        return EINVAL;
    }
    if options & !WAITID_OPTIONS != 0 {
        return EINVAL;
    }
    // Linux kernel_waitid rejects an options set with no state to wait for.
    if options & (WEXITED | WUNTRACED | WCONTINUED) == 0 {
        return EINVAL;
    }
    // Validate every user pointer ONCE, before any child can be reaped.
    if infop != 0 && !validate_user_write_range(infop, 128) {
        return EFAULT;
    }
    if rusage_ptr != 0 && !validate_user_write_range(rusage_ptr, core::mem::size_of::<RUsage>()) {
        return EFAULT;
    }
    let want_exited = (options & WEXITED) != 0;
    let want_stopped = (options & WUNTRACED) != 0;
    let want_continued = (options & WCONTINUED) != 0;
    let nowait = (options & WNOWAIT) != 0;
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
        let mut target_stop = 0i32;
        // CPU time snapshot, taken under the child's lock here so Phase C
        // never nests parent→child.
        let mut target_utime = 0u64;
        let mut target_stime = 0u64;
        let mut target_cutime = 0u64;
        let mut target_cstime = 0u64;
        let mut has_matching = false;
        for child_arc in &children {
            let child = child_arc.lock();
            let matches = match idtype {
                P_PID => child.pid == id as u64,
                P_PGID => child.pgid == id as u64,
                _ => true, // P_ALL
            };
            if !matches {
                drop(child);
                continue;
            }
            has_matching = true;
            let is_zombie = child.status == crate::tasks::ProcessStatus::Zombie;
            let is_stopped = child.status == crate::tasks::ProcessStatus::Stopped;
            // Exited children only with WEXITED; a zombie's stale
            // `continued` flag must not report it as continued.
            let eligible = (is_zombie && want_exited)
                || (is_stopped && want_stopped)
                || (child.continued && want_continued && !is_zombie && !is_stopped);
            if eligible {
                target_pid = child.pid;
                target_uid = child.uid;
                target_code = child.exit_code;
                target_death = child.death_signal;
                target_stop = child.stop_signal;
                target_utime = child.utime;
                target_stime = child.stime;
                target_cutime = child.cutime;
                target_cstime = child.cstime;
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
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            let pos = p.children.iter().position(|c| Arc::ptr_eq(c, &t));
            match pos {
                Some(pos) => {
                    let child_status = t.lock().status;
                    if nowait {
                        // WNOWAIT: report, leave the child waitable.
                        drop(p);
                    } else if child_status == crate::tasks::ProcessStatus::Zombie {
                        p.children.remove(pos);
                        // Reap: fold the child's own time plus what it
                        // reaped into the parent (Linux wait_task_zombie).
                        p.cutime = p
                            .cutime
                            .saturating_add(target_utime.saturating_add(target_cutime));
                        p.cstime = p
                            .cstime
                            .saturating_add(target_stime.saturating_add(target_cstime));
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
                        crate::tasks::ProcessStatus::Stopped => (5, target_stop),
                        _ => (6, 18), // SIGCONT
                    };
                    if infop != 0 {
                        unsafe {
                            core::ptr::write_bytes(infop as *mut u8, 0, 128);
                            core::ptr::write_unaligned(infop as *mut i32, 17); // SIGCHLD
                            core::ptr::write_unaligned((infop + 8) as *mut i32, si_code);
                            core::ptr::write_unaligned((infop + 16) as *mut i32, target_pid as i32);
                            core::ptr::write_unaligned((infop + 20) as *mut u32, target_uid);
                            core::ptr::write_unaligned((infop + 24) as *mut i32, si_status);
                        }
                    }
                    if rusage_ptr != 0 {
                        let ru = if child_status == crate::tasks::ProcessStatus::Zombie {
                            RUsage::from_ticks(target_utime, target_stime)
                        } else {
                            RUsage::zeroed()
                        };
                        unsafe {
                            // User pointer: alignment is not guaranteed.
                            core::ptr::write_unaligned(rusage_ptr as *mut RUsage, ru);
                        }
                    }
                    return 0;
                }
                None => continue, // lost the race; rescan
            }
        }
        if (options & WNOHANG) != 0 {
            // Linux's waitid wrapper still writes a zeroed siginfo_t on a
            // successful WNOHANG return; rusage is left untouched.
            if infop != 0 {
                unsafe {
                    core::ptr::write_bytes(infop as *mut u8, 0, 128);
                }
            }
            return 0;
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
    crate::print!("[execve] starting pid={} tid={} path={}\n", crate::tasks::get_current_pid(), crate::tasks::fault_tid(), path);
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

    let t = crate::tasks::current_thread().expect("sys_exec: no current thread");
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
    let (sibling_ids, sibling_handles, sibling_pidns): (
        alloc::collections::BTreeSet<u64>,
        alloc::vec::Vec<crate::tasks::ThreadHandle>,
        Arc<crate::fs::ns::PidNamespace>,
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
        // The shared pidns: the purged siblings never run their own exit
        // path, so their tid memberships are dropped by this exec below.
        let pidns = Arc::clone(&old_p.namespaces.pidns);
        // Remove them from the process's thread list too, so nothing later
        // treats them as live members of a process whose mm is about to go.
        for id in &ids {
            old_p.threads.remove(id);
        }
        if !ids.is_empty() {
            crate::print!("[execve] reaping {} sibling thread(s) first\n", ids.len());
        }
        (ids, handles, pidns)
    };
    if !sibling_ids.is_empty() {
        crate::tasks::purge_threads_from_queues(&sibling_ids, &sibling_handles);
        // Exec keeps the calling thread and the process identity; every
        // purged sibling's tid is gone from the namespace chain here
        // (idempotent if its own exit path also runs).
        for id in &sibling_ids {
            sibling_pidns.unregister_tid(*id);
        }
    }

    // Exited barrier (exec W1): no sibling may execute in, fault
    // into, or write exit-path pointers against the old AS once we
    // morph and destroy it. purge_done is set by purge itself for
    // non-running erased siblings, else at the exit tail for
    // boundary deaths. No locks held across the spin; IF stays 1
    // (sti slices) so same-CPU siblings preempt in via timer and
    // shootdown acks can land. Bounded: on exhaustion we proceed but
    // LEAK the old AS below — a flush before freeing cannot cover a
    // sibling still walking the old tables (audit H3).
    let mut sibling_barrier_timed_out = false;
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
                sibling_barrier_timed_out = true;
                crate::print!("[execve] sibling barrier timeout, proceeding (old AS will be retired)\n");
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
    let (image, scratch) = match crate::exec::load_image(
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
            //
            // The failed load's fresh AS is captured before the restore
            // and torn down exactly once afterwards: nothing will ever
            // name it again, so leaving it would leak a whole address
            // space per failed exec after the loader created one.
            let proc_tmp = crate::tasks::current_thread().map(|t| t.lock().process.clone());
            let mut abandoned_cr3 = shared::memory::address::PhysAddr(0);
            let mut abandoned_vmas = None;
            if let Some(proc_arc) = &proc_tmp {
                let mut p = proc_arc.lock();
                if p.cr3 != pre_exec_cr3 {
                    abandoned_cr3 = p.cr3;
                    // VMA snapshot for device-leaf classification (the
                    // same contract as Process::drop / the exec tail).
                    abandoned_vmas = Some(p.mm.vmas.lock().clone());
                }
                p.cr3 = pre_exec_cr3;
                if let Some(mm) = &pre_exec_mm {
                    p.mm = mm.clone();
                }
            }
            if abandoned_cr3 != shared::memory::address::PhysAddr(0) {
                if let Some(proc_arc) = &proc_tmp {
                    // A preemption during the load may have reloaded the
                    // abandoned root on this CPU (the register hook set
                    // Process.cr3 before the hardware switch): switch back
                    // with the scheduler's own bookkeeping before the
                    // watcher can free it.
                    crate::smp::switch_to_process(proc_arc);
                }
                crate::memory::space::as_loss_event("exec-failed", abandoned_cr3.0, 0, "");
                // Retire rather than destroy in place: a purged sibling of
                // the timed-out barrier may still execute in this AS. The
                // idle watcher destroys it (flushed) once every sibling is
                // purge-done.
                crate::memory::space::retire_address_space_after_siblings(
                    abandoned_cr3,
                    abandoned_vmas,
                    &sibling_handles,
                );
            }
            crate::print!("[execve] load_image failed: {}\n", err.describe());
            return err.errno();
        }
    };
    // Abandoned-frame leak fix: the success tail below morphs this
    // thread into the new image and never returns, so the loader
    // buffers would never drop -- a per-exec leak of the whole
    // executable size (343MB for chromium; its zygote re-exec then
    // exhausted the vmalloc window). Segments were copied during
    // load_image, so both buffers are dead here. They are one RAII
    // guard (`exec::ExecScratch`), so this is the single release
    // point for both; every path out of load_image before this line
    // drops its own guard at scope exit.
    drop(scratch);
    // setuid/setgid bits: if the executable carries them and the caller could
    // execute it (the execute check in load_image already passed), the new
    // process takes the file's owner and/or group, exactly as on Linux. The
    // capability set is recomputed afterwards, so a setuid-root binary run by
    // an unprivileged process regains the full capability set, and a process
    // that drops away from uid 0 loses it.
    if let Some(vnode) = crate::fs::lookup(&path) {
        if let crate::fs::vfs::VNode::FsNode { node, .. } = &vnode {
            let perms = crate::fs::perm::perms_of(&**node);
            let nosuid = crate::fs::mount::resolve_mount_current(&path)
                .map_or(false, |(mnt, _)| mnt.flags & crate::fs::mount::MS_NOSUID != 0);
            let thread = crate::tasks::current_thread().expect("sys_execve: no current thread");
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            if !nosuid && perms.mode & 0o4000 != 0 {
                p.uid = perms.uid;
                p.euid = perms.uid;
                p.suid = perms.uid;
                p.fsuid = p.euid; // fsuid follows euid across exec
            }
            if !nosuid && perms.mode & 0o2000 != 0 {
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
        if old_p.files.lock().fd_table.len() < 3 {
            old_p.files.lock().fd_table.resize(3, None);
            old_p.files.lock().fd_cloexec.resize(3, false);
        }
        let fd_count = old_p.files.lock().fd_table.len();
        for fd in 0..fd_count {
            if old_p.files.lock().fd_cloexec.get(fd).copied().unwrap_or(false) {
                // fd_cloexec is never true on 0/1/2 here: exec preserves
                // those, and a dup2 onto them clears the flag.
                if let Some(v) = old_p.files.lock().fd_table[fd].take() {
                    cloexec_fds.push(v);
                }
                old_p.files.lock().fd_cloexec[fd] = false;
            }
        }
        if old_p.files.lock().fd_table[0].is_none() { old_p.files.lock().fd_table[0] = Some(tty_vnode()); }
        if old_p.files.lock().fd_table[1].is_none() { old_p.files.lock().fd_table[1] = Some(tty_vnode()); }
        if old_p.files.lock().fd_table[2].is_none() { old_p.files.lock().fd_table[2] = Some(tty_vnode()); }
        old_p.sigactions = [SigAction::default(); crate::tasks::NSIG_SLOTS];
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

    crate::print!("[execve] pid={} destroying old cr3={:?}...\n", crate::tasks::get_current_pid(), old_cr3_to_destroy);
    if old_cr3_to_destroy != shared::memory::address::PhysAddr(0) {
        // Barrier success (every sibling purge_done: none can execute
        // in the old AS) -> flushed destroy: walk, flush every other
        // online CPU, THEN free frames (audit H3; the former
        // pre-destroy flush raced a sibling re-walk). The legacy
        // all-cores flush is unconditional (pml4==0 handler path
        // flushes the CPU's current context regardless of CR3 match).
        // Barrier timeout -> the old AS is retired, not leaked: a
        // boundary-class sibling may still walk it, and its
        // purge_killed thread-only exit never destroys it, so the
        // tables/frames stay valid until the last sibling leaves
        // (purge_done) and the idle loop destroys them flushed. That
        // keeps them un-handout-able under a stale entry (H3/H4) while
        // removing the permanent whole-image leak.
        // Claim this Process's owner share of the pre-exec root. A
        // CLONE_VM|CLONE_VFORK child shares its parent's address space
        // (AS_SHARES, memory/space.rs), so this exec must not destroy it
        // while the parent owns a share -- the last owner destroys.
        // `claim_address_space_locked` takes the shared mm WRITE, the
        // same lock the fork share path holds, so a fork can never
        // install a share after this claim.
        let last_owner =
            crate::memory::space::claim_address_space_locked(old_cr3_to_destroy.0);
        // Belt and suspenders: a Process that still names this CR3 means
        // someone else owns a share even if the registry disagreed.
        let cr3_shared = {
            let table = crate::tasks::PROCESS_TABLE.lock();
            table.values().any(|p| p.lock().cr3 == old_cr3_to_destroy)
        };
        if last_owner && !cr3_shared {
            if sibling_barrier_timed_out {
                // Safety policy kept: never free under a possibly-stale
                // sibling. The image is not leaked either -- it is handed
                // to the idle loop, which destroys it (flushed) once every
                // purged sibling has left it (`purge_done`, the same gate
                // this barrier spins on).
                crate::print!(
                    "[execve] sibling barrier timed out: retiring old cr3={:?} (destroy deferred until siblings leave)\n",
                    old_cr3_to_destroy
                );
                let sibling_tids: Vec<u64> =
                    sibling_handles.iter().map(|h| h.lock().id).collect();
                crate::memory::space::as_loss_event(
                    "sibling-barrier-timeout",
                    old_cr3_to_destroy.0,
                    0,
                    &alloc::format!("siblings={:?}", sibling_tids),
                );
                crate::memory::space::retire_address_space_after_siblings(
                    old_cr3_to_destroy,
                    pre_exec_vmas.clone(),
                    &sibling_handles,
                );
            } else {
                crate::memory::space::destroy_address_space_flushed(old_cr3_to_destroy, pre_exec_vmas.as_ref());
            }
        } else {
            // Another Process (a vfork/CLONE_VM parent) still owns this
            // CR3: its Process::drop claims the last share and destroys
            // it (tasks.rs Process::drop), never this exec. The share
            // itself was released by the claim above.
            crate::memory::space::as_loss_event(
                "cr3-shared",
                old_cr3_to_destroy.0,
                0,
                "owner=peer-process-drop",
            );
        }
    }
    crate::print!("[execve] pid={} destroyed old cr3, jumping to user\n", crate::tasks::get_current_pid());
    if path == "/proc/self/exe" {
        crate::syscalls::TRACE_NET_PID.store(
            crate::tasks::get_current_pid(),
            core::sync::atomic::Ordering::Relaxed,
        );
    }
    // TEMP-DIAG (firefox startup): arm the per-process syscall trace for
    // firefox and its children (gfxtest, glxtest helpers, ...).
    if path.contains("firefox") {
        let pid = crate::tasks::get_current_pid();
        for slot in crate::syscalls::TRACE_PIDS.iter() {
            if slot
                .compare_exchange(
                    0,
                    pid,
                    core::sync::atomic::Ordering::Relaxed,
                    core::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                break;
            }
            if slot.load(core::sync::atomic::Ordering::Relaxed) == pid {
                break;
            }
        }
    }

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

    // New image, new address space: the morph must leave the old AsTlb
    // (PCID + generation + active-CPU mask). When this exec came from a
    // CLONE_VM/vfork child, that AsTlb is still shared with the parent,
    // which keeps running the old space; keeping it here would alias two
    // live address spaces under one PCID and make every shootdown of
    // either space IPI both -- correct only because a switch between
    // different PML4s always takes a flushing CR3 load, but needless.
    // Install a fresh AsTlb instead: the switch below notices this CPU's
    // `active_as` no longer matches (`switch_mm_locked`), migrates this
    // CPU's active bit to the new mask and loads the new PCID with a
    // flushing CR3 load (its generation is fresh, so the slot never
    // matches). The old AsTlb is freed by its last owner -- the parent
    // here, or this drop when unshared.
    // Pin this CPU against scheduling-away for the rest of the tail:
    // timer_tick_on_core_inner returns the live frame unchanged while
    // `no_preempt > 0` (the same guard shootdown_common uses), so no
    // tick/yield can save, enqueue, or migrate the morph thread
    // between the fresh frame build below and the divergent iretq.
    // The ptrace park above is deliberately OUTSIDE the pin (it parks
    // via the yield/tick path). Balanced by the decrement immediately
    // before the switch -- this region has no early returns.
    crate::smp::with_cpu_state(|state| state.no_preempt += 1);
    {
        let mut p = exec_proc.lock();
        p.as_tlb = crate::memory::space::AsTlb::new();
    }
    // Bump the (new) generation and shoot down CPUs still registered in
    // it; today only this CPU can be, so this is a no-op round, kept as
    // the uniform post-morph barrier. The flushing switch below covers
    // this CPU.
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
        build_child_kernel_stack(stack_top, entry_point, 0x202, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    {
        let cur =
            crate::tasks::current_thread().expect("sys_execve: morph thread lost at tail");
        let mut c = cur.lock();
        // The stack this thread is executing on right now is abandoned by
        // the switch below: `switch_to_stack_and_iretq` moves to the
        // freshly built stack and never returns here, and `Thread::drop`
        // only frees the current top. Record the old top on the thread so
        // its final drop (which runs on a live stack) frees it with the
        // alloc_kernel_stack layout. One entry per exec; the thread keeps
        // them all until it dies. syscall_stack_top is 0 by construction in
        // the single-stack model, so there is no second stack to record.
        let abandoned_top = c.kernel_stack_top;
        c.abandoned_stacks.push(abandoned_top);
        c.stack_ptr = frame;
        c.kernel_stack_top = new_kernel_stack_top;
        c.syscall_stack_top = new_syscall_stack_top;
    }
    // TEMP-DIAG (T2): name the morph stamp's frame writer.
    crate::tasks::stamp_frame_writer(frame, crate::tasks::FRAME_WRITER_EXEC);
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
    // I1 abandoned-frame Arc-leak fix (morph tail): the switch below
    // diverges off this stack without unwinding, so every heap/Arc
    // local still owned here leaks per exec. Drop them all before
    // the divergent switch (still under the no_preempt pin; the pin
    // decrement below stays last-but-one). Order is borrow-driven:
    // args_ref/envs_ref borrow argv/envp, so they drop first.
    // The `scratch` guard was already dropped after load_image (see
    // above) -- do not re-drop. `t` was consumed by set_current_thread
    // above, so the morphing thread survives via the CPUS slot;
    // exec_proc / sibling_handles drops only decrement refs held by
    // the slot, the process table, and (for purged siblings, stacks
    // idle) their Thread drops. pre_exec_mm drop is metadata-only:
    // the old AS itself was destroyed above.
    drop(args_ref);
    drop(envs_ref);
    drop(argv);
    drop(envp);
    drop(sibling_ids);
    drop(sibling_handles);
    drop(pre_exec_vmas);
    drop(pre_exec_mm);
    drop(exec_proc);
    // Close the morph window: the pin kept ticks out while the new frame
    // was stamped, but between the decrement and the divergent iretq a
    // tick could still fire and save the OLD stack frame over the
    // just-installed stack_ptr ([framesave-bad]/[stackgate] ff_run6:400-406).
    // Mask interrupts for these last two steps; the iretq restores the
    // user RFLAGS from the stamped frame (IF=1 there).
    crate::arch::x86_64::cpu::cli();
    crate::smp::with_cpu_state(|state| state.no_preempt -= 1);
    unsafe { switch_to_stack_and_iretq(frame) }
}

/// Deliver `sig` to every member of global process group `pgid` (Linux
/// `kill(-pgid, sig)`). Members are snapshotted under PROCESS_TABLE
/// (TABLE -> process order), then signalled one by one via sys_kill with
/// no locks held. Returns ESRCH when the group has no members.
/// `sys_kill_pgrp(0, ..)` is a no-op success (no foreground group).
pub(crate) fn sys_kill_pgrp(pgid: i64, sig: i32) -> u64 {
    if sig < 0 || sig > crate::tasks::NSIG {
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
        kill_global(pid as i64, sig);
    }
    0
}

// ── Pid-namespace translation of user-supplied signal ids ──────────────
//
// Every numeric id a signal syscall receives is local to the caller's pid
// namespace; the kernel's tables are keyed by global ids (PROCESS_TABLE key,
// Thread.id). Translate at the syscall boundary only: kernel-internal senders
// (job control, pidfd, pid-namespace teardown) call kill_global with global
// ids already.

/// Local process pid -> global pid in the caller's *active* pid namespace.
///
/// `reader_pidns` is membership-resolved: after unshare/setns the stored
/// namespace is the children-target slot, while the caller's own ids are
/// interpreted in the namespace it belongs to (Linux). Root is the identity,
/// so root-namespace behaviour is unchanged.
fn local_pid_to_global(local: i64) -> Option<u64> {
    let local = u32::try_from(local).ok()?;
    match crate::fs::procfs::reader_pidns() {
        Some(ns) => ns.to_global(local),
        None => Some(local as u64),
    }
}

/// Local thread tid -> global tid.
///
/// A tid is not a `PROCESS_TABLE` key (threads live in `Process.threads`) and
/// `PidNamespace` has no local-tid -> global-tid map, so the table is scanned
/// once: process pids and thread tids share one namespace id space, so at most
/// one thread carries the local number. `try_lock` skips a busy process
/// (callers fall back to the tgid, never block).
fn local_tid_to_global(local: i64) -> Option<u64> {
    let local = u32::try_from(local).ok()?;
    let ns = match crate::fs::procfs::reader_pidns() {
        Some(ns) => ns,
        None => return Some(local as u64),
    };
    let procs: alloc::vec::Vec<Arc<SpinLock<Process>>> =
        PROCESS_TABLE.lock().values().cloned().collect();
    for p in procs {
        let tids: alloc::vec::Vec<u64> = match p.try_lock() {
            Some(g) => g.threads.keys().copied().collect(),
            None => continue,
        };
        for tid in tids {
            if ns.to_local_tid(tid) == Some(local) {
                return Some(tid);
            }
        }
    }
    None
}

/// Owning process of global thread `tid` (`None` if the thread is gone).
fn tid_owner(tid: u64) -> Option<u64> {
    let procs: alloc::vec::Vec<Arc<SpinLock<Process>>> =
        PROCESS_TABLE.lock().values().cloned().collect();
    for p in procs {
        if let Some(g) = p.try_lock() {
            if g.threads.contains_key(&tid) {
                return Some(g.pid);
            }
        }
    }
    None
}

/// `kill(2)` entry: translate the user-supplied ids, then run the global
/// delivery path. Positive pids and process-group ids (negative) are both
/// namespace-local pids; 0 (own group) and -1 (everything) carry no id.
/// Local pid 1 needs no raw-global fallback: a namespace init is a member of
/// its own namespace chain, so it translates like any other process.
pub(crate) fn sys_kill(pid: i64, sig: i32) -> u64 {
    // Keep the pre-existing errno precedence: an invalid signal is EINVAL
    // even when the pid is also unknown.
    if sig < 0 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    if pid > 0 {
        return match local_pid_to_global(pid) {
            Some(global) => kill_global(global as i64, sig),
            None => ESRCH,
        };
    }
    if pid < -1 {
        return match local_pid_to_global(-pid) {
            Some(global) => kill_global(-(global as i64), sig),
            None => ESRCH,
        };
    }
    kill_global(pid, sig)
}

/// The pre-existing global-pid delivery path, shared by the syscall entry
/// (after translation) and kernel-internal senders, which already hold
/// global ids.
#[allow(unused_assignments)]
fn kill_global(pid: i64, sig: i32) -> u64 {
    if sig < 0 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    // Sender identity (pid, pgid, pidns), or None for a kernel-internal
    // sender. Kernel callers -- the tty hangup on fd teardown
    // (pty_release -> sys_kill_pgrp) -- can run AFTER the exiting thread
    // cleared its per-CPU current (`exit_thread_internal`'s
    // set_current_thread(None)), where `with_current_process` panics
    // "syscall with no current thread" and halts the CPU forever. Linux
    // models kernel sends as SEND_SIG_PRIV: pid 0, initial namespace.
    let sender = crate::tasks::current_thread().map(|t| {
        let proc = t.lock().process.clone();
        let g = proc.lock();
        (
            g.pid,
            g.pgid,
            Arc::clone(&g.namespaces.pidns),
            g.uid,
            g.euid,
            g.cap_effective,
        )
    });
    if pid < 0 {
        if pid == -1 {
            // Linux: every process the caller may signal except itself
            // (PID-1 protection inside kill_global covers the init case).
            let me = sender.as_ref().map(|s| s.0).unwrap_or(0);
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
                kill_global(p as i64, sig);
            }
            return 0;
        }
        return sys_kill_pgrp(-pid, sig);
    }
    if pid == 0 {
        // Linux: kill(0, sig) targets the caller's own process group.
        // A kernel sender has no process group: nothing to signal.
        let Some(s) = sender.as_ref() else { return 0 };
        return sys_kill_pgrp(s.1 as i64, sig);
    }
    // Existence probe (Linux kill(pid, 0)): success iff the process
    // exists — zombies count as existing until reaped — ESRCH otherwise.
    // Queues nothing.
    if sig == 0 {
        let table = PROCESS_TABLE.lock();
        return if table.contains_key(&(pid as u64)) { 0 } else { ESRCH };
    }
    let my_pid = sender.as_ref().map(|s| s.0).unwrap_or(0);
    // Sender pidns for the PID-1 predicate (spec §4): cloned under the
    // current process's lock, dropped before returning — the predicate
    // locks the target itself, so no process lock may be held across
    // the call (AGENTS.md §1). None for a kernel sender (see above).
    let sender_ns = sender.as_ref().map(|s| Arc::clone(&s.2));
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
        // Arc clone for the post-unlock signalfd deposit below (the
        // reference into `table` dies with the guard).
        let proc_arc = proc.clone();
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
        // Linux signal permission: same uid/euid as the target, or
        // CAP_KILL. Kernel-internal senders (None) are always allowed.
        if let Some(s) = sender.as_ref() {
            let target_creds = {
                let p = proc.lock();
                (p.uid, p.euid, p.suid)
            };
            let same_user = s.3 == target_creds.0
                || s.4 == target_creds.0
                || s.3 == target_creds.1
                || s.4 == target_creds.1
                || s.3 == target_creds.2
                || s.4 == target_creds.2;
            if !same_user && (s.5 & crate::fs::perm::CAP_KILL) == 0 {
                return EPERM;
            }
        }
        // PID-1 protection (spec §4): after the zombie check, before
        // the ptrace branch below — a traced init must not bypass it
        // via the queue-and-stop shortcut. A dropped signal returns
        // success, matching Linux's silent-ignore from the sender.
        if !crate::tasks::signal_permitted_to(proc, sig, sender_ns.as_ref()) {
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
            let info = crate::tasks::SigInfo {
                signo: sig,
                code: crate::tasks::SI_USER,
                pid: my_pid,
                value: 0,
            };
            p.sigqueue.push_back(info);
            p.ptrace_thread = Some(crate::tasks::current_thread().expect("sys_kill ptrace thread"));
            let tracer = p.tracer_pid;
            let ppid = p.ppid;
            drop(p);
            drop(table);
            // signalfd: deposit a copy into every matching signalfd of
            // the target. No locks held (TABLE+process dropped); the
            // deposit snapshots the fd table under the process lock
            // alone, then wakes pipe waiters lock-free (AGENTS.md §1).
            crate::tasks::signalfd_deposit(&proc_arc, &info);
            crate::tasks::wake_parked_for_pid(tracer);
            if ppid != 0 {
                crate::tasks::wake_parked_for_pid(ppid);
            }
            return 0;
        }
        // The SigInfo actually queued below, for the signalfd deposit
        // after the locks drop. The SIGCONT-resume arm queues no pending
        // bit/sigqueue entry (the resume consumes the signal, as before)
        // but still deposits a signalfd record: a SIGCONT-masked
        // signalfd in the target must become readable when SIGCONT
        // resumes it, matching Linux signal-generation dequeue.
        let mut queued_info: Option<crate::tasks::SigInfo> = None;
        // Handle stopped processes specially: SIGCONT resumes them immediately
        if p.status == ProcessStatus::Stopped && sig == crate::arch::x86_64::abi::SIGCONT {
            queued_info = Some(crate::tasks::SigInfo {
                signo: sig,
                code: crate::tasks::SI_USER,
                pid: my_pid,
                value: 0,
            });
            p.status = ProcessStatus::Running;
            p.stop_signal = 0;
            // Linux complete_signal: SIGCONT cancels pending stop
            // signals. Without this the SIGSTOP bit that stopped the
            // process stays pending after the resume and re-interrupts
            // (poll EINTR) / re-stops the process at its next delivery
            // boundary.
            for stop_sig in [
                crate::arch::x86_64::abi::SIGSTOP,
                crate::arch::x86_64::abi::SIGTSTP,
                crate::arch::x86_64::abi::SIGTTIN,
                crate::arch::x86_64::abi::SIGTTOU,
            ] {
                p.pending &= !(1u64 << (stop_sig - 1));
                p.sigqueue.retain(|i| i.signo != stop_sig);
            }
            p.continued = true; // Mark as continued for waitpid(WCONTINUED)
            // The run-queue entry is already there (a stopped thread keeps its
            // place in RQS; `pick_next` skips it while the flag is set).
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
            let info = crate::tasks::SigInfo { signo: sig, code: crate::tasks::SI_USER, pid: my_pid, value: 0 };
            p.sigqueue.push_back(info);
            queued_info = Some(info);
            // Mark it runnable so the scheduler reaches the fatal-signal check
            // and exits the group.
            p.status = ProcessStatus::Running;
            p.stopped.store(false, core::sync::atomic::Ordering::Release);
            resumed = true;
        } else {
            p.pending |= 1u64 << (sig - 1);
            let info = crate::tasks::SigInfo { signo: sig, code: crate::tasks::SI_USER, pid: my_pid, value: 0 };
            p.sigqueue.push_back(info);
            queued_info = Some(info);
        }
        drop(p);
        drop(table);
        // signalfd deposit (see ptrace branch): copy into every
        // matching signalfd of the target, no locks held. Runs before
        // the self-directed fatal check below so a blocked signal is
        // readable from the signalfd even when it stays pending.
        if let Some(info) = queued_info {
            crate::tasks::signalfd_deposit(&proc_arc, &info);
        }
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
        // (invariant 1). `wake_to_local` also bumps RUNNABLE_COUNT,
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
            // IF=1 here: CpuState may name another thread by now, so build
            // the handler frame from THIS thread's syscall-entry snapshot.
            let (rip, rflags, rsp) = match crate::tasks::current_thread() {
                Some(t) => {
                    let g = t.lock();
                    (g.syscall_user_regs[2], g.syscall_user_regs[10], g.syscall_user_rsp)
                }
                None => (0, 0, 0),
            };
            crate::tasks::deliver_self_signal_sync_at(0, rip, rsp, rflags);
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
        let info = crate::tasks::SigInfo {
            signo: sig,
            code,
            pid: from,
            value,
        };
        p.sigqueue.push_back(info);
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
        // signalfd deposit, no locks held (AGENTS.md §1; the deposit
        // takes the process lock alone to snapshot the fd table).
        crate::tasks::signalfd_deposit(proc, &info);
        crate::tasks::wake_parked_for_pid(tracer);
        if ppid != 0 && ppid != tracer {
            crate::tasks::wake_parked_for_pid(ppid);
        }
        return true;
    }
    p.pending |= 1u64 << (sig - 1);
    let info = crate::tasks::SigInfo {
        signo: sig,
        code,
        pid: from,
        value,
    };
    p.sigqueue.push_back(info);
    drop(p);
    // signalfd deposit, no locks held (see ptrace arm above).
    crate::tasks::signalfd_deposit(proc, &info);
    false
}

#[allow(dead_code)]
pub(super) fn sys_sigqueue(pid: i64, sig: i32, value: i64) -> u64 {
    if sig < 1 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    if pid <= 0 {
        return EINVAL;
    }
    // Namespace-local pid -> global (Linux interprets the argument in the
    // caller's pid namespace).
    let pid = match local_pid_to_global(pid) {
        Some(global) => global,
        None => return ESRCH,
    };
    let my_pid = with_current_process(|pp| pp.pid);
    let proc = {
        let table = PROCESS_TABLE.lock();
        match table.get(&pid) {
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
    if !crate::tasks::signal_permitted_to(&proc, sig, Some(&sender_ns)) {
        return 0;
    }
    queue_signal_ptrace(&proc, sig, my_pid, crate::tasks::SI_QUEUE, value);
    if pid == my_pid {
        crate::tasks::check_fatal_signal(sig);
    }
    0
}

pub(super) fn sys_rt_sigqueueinfo(pid: i64, sig: i32, uinfo: u64) -> u64 {
    if sig < 1 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    if pid <= 0 {
        return EINVAL;
    }
    // Namespace-local pid -> global, as in sys_sigqueue.
    let pid = match local_pid_to_global(pid) {
        Some(global) => global,
        None => return ESRCH,
    };
    // Linux rt_sigqueueinfo(tgid,sig, siginfo_t *uinfo) — uinfo carries si_value at 24 (sival_int) / 32 (sival_ptr)
    let value: i64 = if uinfo != 0 && validate_user_read_range(uinfo, 128) {
        unsafe { core::ptr::read_unaligned((uinfo + 24) as *const i32) as i64 }
    } else {
        0
    };
    let my_pid = with_current_process(|pp| pp.pid);
    let proc = {
        let table = PROCESS_TABLE.lock();
        match table.get(&pid) {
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
    if !crate::tasks::signal_permitted_to(&proc, sig, Some(&sender_ns)) {
        return 0;
    }
    queue_signal_ptrace(&proc, sig, my_pid, crate::tasks::SI_QUEUE, value);
    if pid == my_pid {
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
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
            if let Some(t) = crate::tasks::current_thread() {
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
    // Linux reboot magics (<linux/reboot.h>; host-verified hex in
    // artifacts/u7f-prep/fb_sizes.c: MAGIC2* are decimal in the header).
    const LINUX_REBOOT_MAGIC1: usize = 0xfee1_dead;
    const LINUX_REBOOT_MAGIC2: usize = 0x2812_1969;
    const LINUX_REBOOT_MAGIC2A: usize = 0x0512_1996;
    const LINUX_REBOOT_MAGIC2B: usize = 0x1604_1998;
    const LINUX_REBOOT_MAGIC2C: usize = 0x2011_2000;
    const LINUX_REBOOT_CMD_RESTART: usize = 0x01234567;
    const LINUX_REBOOT_CMD_HALT: usize = 0xCDEF0123;
    const LINUX_REBOOT_CMD_CAD_ON: usize = 0x89ABCDEF;
    const LINUX_REBOOT_CMD_CAD_OFF: usize = 0x00000000;
    const LINUX_REBOOT_CMD_POWER_OFF: usize = 0x4321FEDC;
    const LINUX_REBOOT_CMD_RESTART2: usize = 0xA1B2C3D4;
    const LINUX_REBOOT_CMD_SW_SUSPEND: usize = 0xD000FCE2;

    crate::tprintln!("sys_reboot: magic1={:#x}, magic2={:#x}, cmd={:#x}", magic1, magic2, cmd);

    let is_root = with_current_process(|p| p.euid == 0);
    if !is_root {
        return EPERM;
    }

    // Linux rejects any reboot() call not carrying the magic pair
    // (kernel/sys.c: -EINVAL) — a stray integer must never power the
    // machine off. Applies to every cmd, CAD_ON/CAD_OFF included;
    // EPERM above stays first, matching Linux's capability order.
    if magic1 != LINUX_REBOOT_MAGIC1
        || !matches!(
            magic2,
            LINUX_REBOOT_MAGIC2
                | LINUX_REBOOT_MAGIC2A
                | LINUX_REBOOT_MAGIC2B
                | LINUX_REBOOT_MAGIC2C
        )
    {
        return EINVAL;
    }

    match cmd {
        LINUX_REBOOT_CMD_POWER_OFF | LINUX_REBOOT_CMD_HALT => {
            // Flush before the machine goes away — sync hook lives in
            // sys_reboot ONLY. Panic poweroff (acpi::poweroff fast path)
            // must stay alloc-/lock-free and never syncs. sync_all() is
            // the sys_sync/fsync path (fs/mod.rs): ext4 sync_all, ext2
            // cache.sync()+superblock update, vfat (stub today); below
            // it sits the virtio-blk write path — no separate flush API.
            crate::fs::sync_all();
            crate::arch::Current::shutdown();
        }
        LINUX_REBOOT_CMD_RESTART | LINUX_REBOOT_CMD_RESTART2 => {
            crate::fs::sync_all();
            crate::arch::Current::reboot();
        }
        LINUX_REBOOT_CMD_CAD_ON | LINUX_REBOOT_CMD_CAD_OFF => 0,
        LINUX_REBOOT_CMD_SW_SUSPEND => {
            // S3 suspend-to-RAM: sync filesystems, then suspend via ACPI.
            // On resume, execution returns here (s3_resume_entry is the
            // wakeup entry, but no wakeup trampoline is installed yet, so
            // resume is a cold boot for now).
            crate::fs::sync_all();
            let _ = unsafe { crate::arch::x86_64::acpi::s3_suspend() };
            0
        }
        _ => EINVAL,
    }
}

pub(super) fn sys_set_tid_address(tidptr: u64) -> u64 {
    let cpu_id = crate::smp::current_cpu_id();
    let me = {
        let mut cpus = crate::smp::CPUS[cpu_id as usize].lock();
        cpus.as_mut().and_then(|c| c.current.as_mut()).map(|t| {
            let mut g = t.lock();
            g.clear_child_tid = Some(tidptr);
            (g.id, g.process.clone())
        })
    };
    // Linux returns the caller's tid, which is a namespace-local pid:
    // same translation as gettid (and the same fallback when the process
    // has no local identity). CPUS is dropped before the process lock.
    match me {
        Some((tid, proc_arc)) => proc_arc
            .lock()
            .namespaces
            .pidns
            .to_local_tid(tid)
            .map(|l| l as u64)
            .unwrap_or(tid),
        None => 1,
    }
}

pub(super) fn sys_rt_tgsigqueueinfo(tgid: i64, tid: i64, sig: i32, uinfo: u64) -> u64 {
    if sig < 1 || sig > crate::tasks::NSIG {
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
        if !crate::tasks::signal_permitted_to(proc, sig, Some(&sender_ns)) {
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
        let info = crate::tasks::SigInfo { signo: sig, code: crate::tasks::SI_QUEUE, pid: my_pid, value };
        p.sigqueue.push_back(info);
        let proc_arc = proc.clone();
        drop(p);
        drop(table);
        // signalfd deposit, no locks held (AGENTS.md §1).
        crate::tasks::signalfd_deposit(&proc_arc, &info);
        if (tid as u64) == my_pid {
            crate::tasks::check_fatal_signal(sig);
        }
        return 0;
    }
    ESRCH
}

pub(super) fn sys_tkill(tid: i64, sig: i32) -> u64 {
    if sig < 1 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    // tkill names a thread: resolve the local tid to its global tid and its
    // owning process. Fall back to a process identity when the number names
    // no thread: on Linux the leader's tid *is* its pid and programs pass
    // getpid() here.
    if let Some(global_tid) = local_tid_to_global(tid) {
        if let Some(owner) = tid_owner(global_tid) {
            return tgkill_global(owner, Some(global_tid), sig);
        }
    }
    match local_pid_to_global(tid) {
        Some(global_pid) => tgkill_global(global_pid, None, sig),
        None => ESRCH,
    }
}

pub(super) fn sys_tgkill(tgid: i64, tid: i64, sig: i32) -> u64 {
    if sig < 1 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    // Namespace-local ids -> global. A tid never names a PROCESS_TABLE key:
    // resolve it only through the owning process's thread list (the old
    // table.get(tid) aliased an unrelated process whose pid equaled it).
    let tgid = match local_pid_to_global(tgid) {
        Some(g) => g,
        None => return ESRCH,
    };
    tgkill_global(tgid, local_tid_to_global(tid), sig)
}

/// Delivery core of tgkill(2), global ids only.
fn tgkill_global(tgid: u64, tid: Option<u64>, sig: i32) -> u64 {
    let my_pid = with_current_process(|pp| pp.pid);
    // `tid` names a thread; on Linux it must belong to `tgid`, but glibc's
    // `raise()` can hand a forked child a stale cached `tgid` (the pre-fork
    // parent pid) while `tid` is correct. Resolve the target thread by `tid`
    // first, then by `tgid`, so a self-directed signal reaches `my_pid`.
    let proc = {
        let table = PROCESS_TABLE.lock();
        let by_tid = tid.and_then(|t| {
            table
                .values()
                .find(|p| p.lock().threads.contains_key(&t))
                .cloned()
        });
        match by_tid.or_else(|| table.get(&tgid).cloned()) {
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
    if !crate::tasks::signal_permitted_to(&proc, sig, Some(&sender_ns)) {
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
    let (tid, proc_arc) = {
        let g = thread.lock();
        (g.id, g.process.clone())
    };
    // tids are pids of the namespace: report the local tid, like getpid.
    // No local identity (e.g. the process has not entered its new namespace
    // yet after unshare) falls back to the global tid, matching getpid.
    proc_arc
        .lock()
        .namespaces
        .pidns
        .to_local_tid(tid)
        .map(|l| l as u64)
        .unwrap_or(tid)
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
                .to_local_pid(p.pgid)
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
                    .to_local_pid(p.pgid)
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
        return crate::syscalls::EPERM;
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
                .to_local_pid(p.sid)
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
                .to_local_pid(p.sid)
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
        Some(t) => {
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

/// Linux `USER_HZ`: `times(2)` and `/proc/<pid>/stat` report clock ticks at
/// 100 Hz. The scheduler accounts utime/stime in milliseconds (TICKS unit,
/// 1000 Hz), so they are divided by `MS_PER_USER_HZ` at the ABI boundary only.
pub const USER_HZ: u64 = 100;
pub const MS_PER_USER_HZ: u64 = 1000 / USER_HZ;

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
    let (utime, stime, cutime, cstime) =
        with_current_process(|p| (p.utime, p.stime, p.cutime, p.cstime));
    // uapi clock_t is USER_HZ ticks, not the scheduler's milliseconds.
    let tms = Tms {
        tms_utime: (utime / MS_PER_USER_HZ) as i64,
        tms_stime: (stime / MS_PER_USER_HZ) as i64,
        tms_cutime: (cutime / MS_PER_USER_HZ) as i64,
        tms_cstime: (cstime / MS_PER_USER_HZ) as i64,
    };
    unsafe {
        core::ptr::write(buf_ptr as *mut Tms, tms);
    }
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64 / MS_PER_USER_HZ
}

/// `getrusage(who, usage)`: fills `struct rusage`. RUSAGE_SELF (0) reports
/// this process; RUSAGE_CHILDREN (-1) the reaped-children totals
/// (`cutime`/`cstime`). rusage fields with no cheap kernel source stay 0.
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

impl RUsage {
    /// Timer ticks (1 ms) → `struct timeval { tv_sec, tv_usec }`.
    fn timeval(ticks: u64) -> [u64; 2] {
        [ticks / 1000, (ticks % 1000) * 1000]
    }

    /// All-zero usage (a stopped/continued wait report has no term usage).
    fn zeroed() -> RUsage {
        RUsage {
            ru_utime: [0, 0],
            ru_stime: [0, 0],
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
        }
    }

    /// Usage of a terminated child: its CPU time. ru_maxrss stays 0 (the
    /// child's mm is gone at reap; the VMA-page count /proc reports is
    /// virtual size, not RSS, so it is not a max-RSS source).
    fn from_ticks(utime: u64, stime: u64) -> RUsage {
        RUsage {
            ru_utime: RUsage::timeval(utime),
            ru_stime: RUsage::timeval(stime),
            ..RUsage::zeroed()
        }
    }
}

pub(super) fn sys_getrusage(who: i32, usage_ptr: u64) -> u64 {
    if who != 0 && who != -1 {
        return EINVAL;
    }
    if !validate_user_write_range(usage_ptr, core::mem::size_of::<RUsage>()) {
        return EFAULT;
    }
    // RUSAGE_CHILDREN reports the reaped-children accumulators; RUSAGE_SELF
    // this process's own time.
    let (utime, stime) = with_current_process(|p| {
        if who == -1 {
            (p.cutime, p.cstime)
        } else {
            (p.utime, p.stime)
        }
    });
    let r = RUsage {
        ru_utime: RUsage::timeval(utime),
        ru_stime: RUsage::timeval(stime),
        ..RUsage::zeroed()
    };
    unsafe {
        // User pointer: alignment is not guaranteed.
        core::ptr::write_unaligned(usage_ptr as *mut RUsage, r);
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
            // TEMP-DIAG (chromium-mp): which prlimit64 call fails and on what
            // resource/buffer. REMOVE after diagnosis.
            #[cfg(feature = "trace_syscalls")]
            crate::dprintln!(
                "[prlimit-efault] pid={} resource={} new_ptr={:#x} old_ptr={:#x} size={}",
                if pid == 0 { crate::tasks::get_current_pid() } else { pid as u64 },
                resource,
                new_rlim_ptr as u64,
                old_rlim_ptr as u64,
                core::mem::size_of::<crate::tasks::RLimit>()
            );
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

// ---------------------------------------------------------------------------
// ioprio_set (251) / ioprio_get (252)
// ---------------------------------------------------------------------------
//
// Linux block/ioprio.c. This kernel has no I/O scheduler to consume the
// priority, so the value is kept per process in a bounded table exactly so
// that a set/get round trip reports what was set (the observable contract for
// `ionice`); the scheduler itself does not change.

const IOPRIO_WHO_PROCESS: i32 = 1;
const IOPRIO_WHO_PGRP: i32 = 2;
const IOPRIO_WHO_USER: i32 = 3;
const IOPRIO_CLASS_SHIFT: u32 = 13;
const IOPRIO_CLASS_MASK: i32 = 0x7;
const IOPRIO_PRIO_MASK: i32 = (1 << IOPRIO_CLASS_SHIFT) - 1;
const IOPRIO_CLASS_NONE: i32 = 0;
const IOPRIO_CLASS_RT: i32 = 1;
const IOPRIO_CLASS_BE: i32 = 2;
const IOPRIO_CLASS_IDLE: i32 = 3;
const IOPRIO_BE_NR: i32 = 8;

static IOPRIO_TABLE: SpinLock<Vec<(u64, u16)>> =
    SpinLock::named("IOPRIO_TABLE", Vec::new());
const IOPRIO_TABLE_MAX: usize = 256;

fn ioprio_lookup(pid: u64) -> u16 {
    IOPRIO_TABLE
        .lock()
        .iter()
        .find(|e| e.0 == pid)
        .map(|e| e.1)
        .unwrap_or(0)
}

fn ioprio_store(pid: u64, val: u16) {
    let mut t = IOPRIO_TABLE.lock();
    if let Some(e) = t.iter_mut().find(|e| e.0 == pid) {
        e.1 = val;
        return;
    }
    if t.len() >= IOPRIO_TABLE_MAX {
        t.remove(0);
    }
    t.push((pid, val));
}

/// ioprio_best(): the higher-priority of two ioprio values (lower class
/// value wins; within a class the lower level wins). NONE yields DEFAULT.
fn ioprio_best(a: i32, b: i32) -> i32 {
    let ac = (a >> IOPRIO_CLASS_SHIFT) & IOPRIO_CLASS_MASK;
    let bc = (b >> IOPRIO_CLASS_SHIFT) & IOPRIO_CLASS_MASK;
    if ac == bc {
        if ac == IOPRIO_CLASS_NONE {
            return 0;
        }
        return (ac << IOPRIO_CLASS_SHIFT) | ((a & IOPRIO_PRIO_MASK).min(b & IOPRIO_PRIO_MASK));
    }
    if ac < bc { a } else { b }
}

fn ioprio_check_cap(ioprio: i32, privileged: bool) -> u64 {
    match (ioprio >> IOPRIO_CLASS_SHIFT) & IOPRIO_CLASS_MASK {
        IOPRIO_CLASS_RT => {
            if !privileged {
                return EPERM;
            }
            if ioprio & IOPRIO_PRIO_MASK >= IOPRIO_BE_NR {
                return EINVAL;
            }
        }
        IOPRIO_CLASS_BE => {
            if ioprio & IOPRIO_PRIO_MASK >= IOPRIO_BE_NR {
                return EINVAL;
            }
        }
        IOPRIO_CLASS_IDLE => {}
        IOPRIO_CLASS_NONE => {
            if ioprio & IOPRIO_PRIO_MASK != 0 {
                return EINVAL;
            }
        }
        _ => return EINVAL,
    }
    0
}

/// Pids this `(which, who)` selector names, or an errno. `who == 0` is the
/// caller (Linux's vpid resolution; pids here are kernel-global, the same
/// convention wait4 uses).
fn ioprio_targets(which: i32, who: i32) -> Result<Vec<u64>, u64> {
    let me = match crate::tasks::current_thread() {
        Some(t) => {
            let g = t.lock();
            let p = g.process.clone();
            let p = p.lock();
            (p.pid, p.pgid, p.uid)
        }
        None => return Err(ESRCH),
    };
    match which {
        IOPRIO_WHO_PROCESS => {
            let pid = if who == 0 { me.0 } else { who as u64 };
            if crate::tasks::PROCESS_TABLE.lock().contains_key(&pid) {
                let mut v = Vec::new();
                v.push(pid);
                Ok(v)
            } else {
                Err(ESRCH)
            }
        }
        IOPRIO_WHO_PGRP => {
            let pgid = if who == 0 { me.1 } else { who as u64 };
            // Snapshot the table's Arcs first; process locks are only taken
            // after the table lock is gone (process.lock() is innermost).
            let procs: Vec<Arc<SpinLock<Process>>> =
                crate::tasks::PROCESS_TABLE.lock().values().cloned().collect();
            let mut pids = Vec::new();
            for p in procs {
                let g = p.lock();
                if g.pgid == pgid {
                    pids.push(g.pid);
                }
            }
            if pids.is_empty() { Err(ESRCH) } else { Ok(pids) }
        }
        IOPRIO_WHO_USER => {
            let uid = if who == 0 { me.2 } else { who as u32 };
            let procs: Vec<Arc<SpinLock<Process>>> =
                crate::tasks::PROCESS_TABLE.lock().values().cloned().collect();
            let mut pids = Vec::new();
            for p in procs {
                let g = p.lock();
                if g.uid == uid {
                    pids.push(g.pid);
                }
            }
            if pids.is_empty() { Err(ESRCH) } else { Ok(pids) }
        }
        _ => Err(EINVAL),
    }
}

/// `ioprio_set(2)` (251): `ioprio_set(int which, int who, int ioprio)`.
pub(super) fn sys_ioprio_set(which: i32, who: i32, ioprio: i32) -> u64 {
    let privileged = with_current_process(|p| p.euid == 0);
    let r = ioprio_check_cap(ioprio, privileged);
    if r != 0 {
        return r;
    }
    let targets = match ioprio_targets(which, who) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let caller_euid = with_current_process(|p| p.euid);
    for pid in targets {
        let target = crate::tasks::PROCESS_TABLE.lock().get(&pid).cloned();
        let Some(target) = target else { continue };
        let allowed = {
            let p = target.lock();
            caller_euid == 0 || p.uid == caller_euid || p.euid == caller_euid || p.suid == caller_euid
        };
        if !allowed {
            return EPERM;
        }
        ioprio_store(pid, ioprio as u16);
    }
    0
}

/// `ioprio_get(2)` (252): `ioprio_get(int which, int who)`.
pub(super) fn sys_ioprio_get(which: i32, who: i32) -> u64 {
    if which == IOPRIO_WHO_USER {
        let privileged = with_current_process(|p| p.euid == 0);
        let caller_uid = with_current_process(|p| p.uid);
        let want_uid = if who == 0 { caller_uid } else { who as u32 };
        if !privileged && want_uid != caller_uid {
            return EPERM;
        }
    }
    let targets = match ioprio_targets(which, who) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let mut best: Option<i32> = None;
    for pid in targets {
        let v = ioprio_lookup(pid) as i32;
        best = Some(match best {
            None => v,
            Some(b) => ioprio_best(b, v),
        });
    }
    match best {
        Some(v) => v as u64,
        None => ESRCH,
    }
}

// ---------------------------------------------------------------------------
// kcmp (312)
// ---------------------------------------------------------------------------
//
// Linux kernel/kcmp.c: compare two tasks' kernel objects. Pids resolve in
// the caller's pid namespace; this kernel treats syscall pids as kernel-global
// (as wait4 does) and resolves 0 to the caller. Only the process-level object
// granularity exists here (PROCESS_TABLE holds processes, not tasks).
// Return convention (kcmp_ptr): 0 same, 1 different with idx1 < idx2,
// 2 different otherwise -- the ordering checkpoint/restore sorts on.

const KCMP_FILE: i32 = 0;
const KCMP_VM: i32 = 1;
const KCMP_FILES: i32 = 2;
const KCMP_FS: i32 = 3;
const KCMP_SIGHAND: i32 = 4;
const KCMP_IO: i32 = 5;
const KCMP_SYSVSEM: i32 = 6;

fn kcmp_ptr_eq(same: bool, idx1: u64, idx2: u64) -> u64 {
    if same {
        0
    } else if idx1 < idx2 {
        1
    } else {
        2
    }
}

/// `kcmp(2)` (312): `kcmp(pid_t pid1, pid_t pid2, int type, unsigned long idx1,
/// unsigned long idx2)`. Requires ptrace access to both targets; modelled
/// here as euid 0 or matching target uid (the tree's simplified ptrace rule).
pub(super) fn sys_kcmp(pid1: i32, pid2: i32, typ: i32, idx1: u64, idx2: u64) -> u64 {
    let (caller_pid, caller_euid) = with_current_process(|p| (p.pid, p.euid));
    let resolve = |pid: i32| -> Option<u64> {
        if pid == 0 {
            Some(caller_pid)
        } else if pid > 0 {
            Some(pid as u64)
        } else {
            None
        }
    };
    let t1 = resolve(pid1).and_then(|pid| crate::tasks::PROCESS_TABLE.lock().get(&pid).cloned());
    let t2 = resolve(pid2).and_then(|pid| crate::tasks::PROCESS_TABLE.lock().get(&pid).cloned());
    let (t1, t2) = match (t1, t2) {
        (Some(a), Some(b)) => (a, b),
        _ => return ESRCH,
    };
    for t in [&t1, &t2] {
        let uid = t.lock().euid;
        if caller_euid != 0 && uid != caller_euid {
            return EPERM;
        }
    }
    match typ {
        KCMP_FILE => {
            let f1 = {
                let p = t1.lock();
                p.files.lock().fd_table.get(idx1 as usize).cloned().flatten()
            };
            let f2 = {
                let p = t2.lock();
                p.files.lock().fd_table.get(idx2 as usize).cloned().flatten()
            };
            let (f1, f2) = match (f1, f2) {
                (Some(a), Some(b)) => (a, b),
                _ => return EBADF,
            };
            kcmp_ptr_eq(Arc::ptr_eq(&f1, &f2), idx1, idx2)
        }
        KCMP_VM => {
            let a = { t1.lock().mm.clone() };
            let b = { t2.lock().mm.clone() };
            kcmp_ptr_eq(Arc::ptr_eq(&a, &b), idx1, idx2)
        }
        KCMP_FILES | KCMP_SIGHAND => kcmp_ptr_eq(Arc::ptr_eq(&t1, &t2), idx1, idx2),
        KCMP_FS => {
            let a = {
                let p = t1.lock();
                (p.root.clone(), p.cwd.clone())
            };
            let b = {
                let p = t2.lock();
                (p.root.clone(), p.cwd.clone())
            };
            kcmp_ptr_eq(a == b, idx1, idx2)
        }
        // No io_context / sysvsem undo list exists: both sides are NULL, so
        // Linux's kcmp_ptr(NULL, NULL, ...) is 0.
        KCMP_IO | KCMP_SYSVSEM => 0,
        _ => EINVAL,
    }
}

// ---------------------------------------------------------------------------
// pidfd_getfd (438) / process_mrelease (448)
// ---------------------------------------------------------------------------

/// `pidfd_getfd(2)` (438): duplicate a file descriptor out of the process
/// named by a pidfd into the caller, sharing the same open file description
/// (Linux `get_files_struct` + `fd_install(new_fd, get_file(file))`). The new
/// fd has FD_CLOEXEC clear, like Linux's `__alloc_fd(..., 0, ...)`.
pub(super) fn sys_pidfd_getfd(pidfd: i32, target_fd: i32, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    if target_fd < 0 {
        return EBADF;
    }
    let target_pid = match pidfd_target(pidfd) {
        Ok(pid) => pid,
        Err(e) => return e,
    };
    let target = crate::tasks::PROCESS_TABLE.lock().get(&target_pid).cloned();
    let Some(target) = target else { return ESRCH };
    let caller_euid = with_current_process(|p| p.euid);
    {
        let p = target.lock();
        if caller_euid != 0 && p.uid != caller_euid && p.euid != caller_euid && p.suid != caller_euid {
            return EPERM;
        }
    }
    let of = {
        let p = target.lock();
        p.files.lock().fd_table.get(target_fd as usize).cloned().flatten()
    };
    let Some(of) = of else { return EBADF };
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let result = {
        let proc_tmp = t.lock().process.clone();
        let mut p = proc_tmp.lock();
        let mut slot = None;
        {
            let mut files = p.files.lock();
            for i in 0..files.fd_table.len() {
                if files.fd_table[i].is_none() {
                    files.fd_table[i] = Some(of.clone());
                    // pidfd_getfd(2): "the close-on-exec flag is set on the file
                    // descriptor returned" (man page; Linux uses O_CLOEXEC).
                    files.fd_cloexec[i] = true;
                    slot = Some(i as u64);
                    break;
                }
            }
        }
        match slot {
            Some(fd) => fd,
            None => {
                p.files.lock().fd_table.push(Some(of));
                p.files.lock().fd_cloexec.push(true);
                (p.files.lock().fd_table.len() - 1) as u64
            }
        }
    };
    crate::tasks::set_current_thread(Some(t));
    result
}

/// `process_mrelease(2)` (448): release the memory of an exiting process.
/// The address space is already torn down by this kernel's exit path when the
/// last thread dies (exit_thread_internal -> destroy_address_space), so for a
/// zombie the release has already happened and 0 is the truthful result.
/// ESRCH for a live process, like Linux's `!PF_EXITING` check; EPERM follows
/// the same simplified ptrace-access rule as pidfd_getfd.
pub(super) fn sys_process_mrelease(pidfd: i32, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    let target_pid = match pidfd_target(pidfd) {
        Ok(pid) => pid,
        Err(e) => return e,
    };
    let target = crate::tasks::PROCESS_TABLE.lock().get(&target_pid).cloned();
    let Some(target) = target else { return ESRCH };
    let caller_euid = with_current_process(|p| p.euid);
    let status = {
        let p = target.lock();
        if caller_euid != 0 && p.uid != caller_euid && p.euid != caller_euid && p.suid != caller_euid {
            return EPERM;
        }
        p.status
    };
    if status != crate::tasks::ProcessStatus::Zombie {
        // Linux requires PF_EXITING; a running/stopped process has nothing
        // to release yet.
        return ESRCH;
    }
    0
}

// ---------------------------------------------------------------------------
// sched_setattr (314) / sched_getattr (315)
// ---------------------------------------------------------------------------

/// `struct sched_attr` (uapi/linux/sched/types.h), 56 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
    sched_util_min: u32,
    sched_util_max: u32,
}

const SCHED_ATTR_SIZE_VER0: u32 = 48;
const SCHED_OTHER: u32 = 0;
const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_BATCH: u32 = 3;
const SCHED_IDLE: u32 = 5;
const SCHED_DEADLINE: u32 = 6;
const SCHED_FLAG_RESET_ON_FORK: u64 = 0x01;
const SCHED_FLAG_RECLAIM: u64 = 0x02;
const SCHED_FLAG_DL_OVERRUN: u64 = 0x04;
const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
const SCHED_FLAG_UTIL_CLAMP_MIN: u64 = 0x20;
const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;

/// Policy overrides recorded by sched_setattr so sched_getattr can report
/// them (SCHED_IDLE/BATCH are not representable on Process/Thread).
static SCHED_POLICY_TABLE: SpinLock<Vec<(u64, u32)>> =
    SpinLock::named("SCHED_POLICY_TABLE", Vec::new());
const SCHED_POLICY_TABLE_MAX: usize = 256;

fn sched_policy_lookup(pid: u64) -> u32 {
    SCHED_POLICY_TABLE
        .lock()
        .iter()
        .find(|e| e.0 == pid)
        .map(|e| e.1)
        .unwrap_or(SCHED_OTHER)
}

fn sched_policy_store(pid: u64, policy: u32) {
    let mut t = SCHED_POLICY_TABLE.lock();
    if let Some(e) = t.iter_mut().find(|e| e.0 == pid) {
        e.1 = policy;
        return;
    }
    if t.len() >= SCHED_POLICY_TABLE_MAX {
        t.remove(0);
    }
    t.push((pid, policy));
}

/// `sched_setattr(2)` (314): `sched_setattr(pid_t pid, struct sched_attr *attr,
/// unsigned int flags)`. Realtime/deadline policies are rejected with EPERM:
/// this kernel's scheduler has no RT or deadline classes, and reporting
/// success while running the fair scheduler would be a lie (Linux itself
/// returns EPERM when RT bandwidth/privilege does not admit the request).
pub(super) fn sys_sched_setattr(pid: i32, attr_ptr: u64, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    if attr_ptr == 0 || !validate_user_read_range(attr_ptr, 4) {
        return EFAULT;
    }
    let raw_size = unsafe { core::ptr::read_unaligned(attr_ptr as *const u32) };
    // ABI quirk: size 0 means VER0.
    let size = if raw_size == 0 { SCHED_ATTR_SIZE_VER0 } else { raw_size };
    if size < SCHED_ATTR_SIZE_VER0 {
        return EINVAL;
    }
    if size > 4096 {
        return E2BIG;
    }
    let copy = size.min(core::mem::size_of::<SchedAttr>() as u32) as usize;
    if !validate_user_read_range(attr_ptr, copy as usize) {
        return EFAULT;
    }
    let mut raw = [0u8; core::mem::size_of::<SchedAttr>()];
    // SAFETY: `copy` bytes at attr_ptr were validated readable; `raw` is the
    // matching kernel buffer.
    unsafe {
        core::ptr::copy_nonoverlapping(attr_ptr as *const u8, raw.as_mut_ptr(), copy);
    }
    if size as usize > raw.len() {
        // copy_struct_from_user: a larger user struct is only accepted when
        // the tail beyond the kernel's size is all zero, else E2BIG.
        let tail = size as usize - raw.len();
        if !validate_user_read_range(attr_ptr + raw.len() as u64, tail as usize) {
            return EFAULT;
        }
        for i in 0..tail {
            // SAFETY: validated readable above.
            if unsafe { (attr_ptr as *const u8).add(raw.len() + i).read() } != 0 {
                return E2BIG;
            }
        }
    }
    // SAFETY: raw is 56 initialized bytes, exactly SchedAttr's layout.
    let attr = unsafe { core::ptr::read_unaligned(raw.as_ptr() as *const SchedAttr) };
    const KNOWN_FLAGS: u64 = SCHED_FLAG_RESET_ON_FORK
        | SCHED_FLAG_RECLAIM
        | SCHED_FLAG_DL_OVERRUN
        | SCHED_FLAG_KEEP_POLICY
        | SCHED_FLAG_KEEP_PARAMS
        | SCHED_FLAG_UTIL_CLAMP_MIN
        | SCHED_FLAG_UTIL_CLAMP_MAX;
    if attr.sched_flags & !KNOWN_FLAGS != 0 {
        return EINVAL;
    }
    // Linux resolves the target (ESRCH) before __sched_setscheduler
    // validates the policy, so a bad pid wins over a bad policy field.
    let (caller_pid, caller_euid) = with_current_process(|p| (p.pid, p.euid));
    // sched_setattr(2): a negative pid is EINVAL, not ESRCH.
    let target_pid = if pid == 0 { caller_pid } else if pid > 0 { pid as u64 } else { return EINVAL };
    let target = crate::tasks::PROCESS_TABLE.lock().get(&target_pid).cloned();
    let Some(target) = target else { return ESRCH };
    match attr.sched_policy {
        SCHED_OTHER | SCHED_BATCH => {
            if attr.sched_priority != 0 {
                return EINVAL;
            }
            if !(-20..=19).contains(&attr.sched_nice) {
                return EINVAL;
            }
        }
        SCHED_IDLE => {
            if attr.sched_priority != 0 {
                return EINVAL;
            }
        }
        SCHED_FIFO | SCHED_RR => {
            if !(1..=99).contains(&attr.sched_priority) {
                return EINVAL;
            }
            // No RT scheduling class exists; success would be a lie.
            return EPERM;
        }
        SCHED_DEADLINE => {
            if attr.sched_runtime == 0 || attr.sched_deadline == 0 || attr.sched_period == 0 {
                return EINVAL;
            }
            if attr.sched_runtime > attr.sched_deadline {
                return EINVAL;
            }
            // No deadline class / admission control.
            return EPERM;
        }
        _ => return EINVAL,
    }
    {
        let mut p = target.lock();
        if caller_euid != 0 && p.euid != caller_euid && p.uid != caller_euid {
            return EPERM;
        }
        if attr.sched_policy == SCHED_OTHER || attr.sched_policy == SCHED_BATCH {
            p.nice = attr.sched_nice;
        }
    }
    sched_policy_store(target_pid, attr.sched_policy);
    0
}

/// `sched_getattr(2)` (315): `sched_getattr(pid_t pid, struct sched_attr *attr,
/// unsigned int size, unsigned int flags)`.
pub(super) fn sys_sched_getattr(pid: i32, attr_ptr: u64, size: u32, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    // sched_getattr(2): size must be VER0..=PAGE_SIZE, and a negative pid is
    // EINVAL (the same shared EINVAL list as sched_setattr).
    if size < SCHED_ATTR_SIZE_VER0 || size > 4096 {
        return EINVAL;
    }
    let (caller_pid, _) = with_current_process(|p| (p.pid, p.euid));
    let target_pid = if pid == 0 { caller_pid } else if pid > 0 { pid as u64 } else { return EINVAL };
    let target = crate::tasks::PROCESS_TABLE.lock().get(&target_pid).cloned();
    let Some(target) = target else { return ESRCH };
    let nice = target.lock().nice;
    let policy = sched_policy_lookup(target_pid);
    let attr = SchedAttr {
        size: core::mem::size_of::<SchedAttr>() as u32,
        sched_policy: policy,
        sched_flags: 0,
        sched_nice: nice,
        sched_priority: 0,
        sched_runtime: 0,
        sched_deadline: 0,
        sched_period: 0,
        sched_util_min: 0,
        sched_util_max: 1024,
    };
    let n = (size as usize).min(core::mem::size_of::<SchedAttr>());
    if attr_ptr == 0 || !validate_user_write_range(attr_ptr, n as usize) {
        return EFAULT;
    }
    // SAFETY: n bytes at attr_ptr were validated writable; the source is the
    // fully initialized local struct.
    unsafe {
        core::ptr::copy_nonoverlapping(&attr as *const SchedAttr as *const u8, attr_ptr as *mut u8, n);
    }
    0
}
