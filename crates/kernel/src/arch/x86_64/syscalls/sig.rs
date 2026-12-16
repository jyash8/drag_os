use super::*;

pub(super) fn sys_rt_sigaction(sig: i32, act: *const SigAction, oldact: *mut SigAction) -> u64 {
    // Linux valid_signal() is 1..=_NSIG (64 on x86-64): 32/33 are glibc's
    // SIGCANCEL/SIGSETXID and 34..=64 are RT signals. The disposition
    // table has a slot for every one of them (indexed sig-1).
    if sig < 1 || sig > crate::tasks::NSIG {
        return EINVAL;
    }
    // Linux do_sigaction(): installing a disposition for SIGKILL/SIGSTOP is
    // EINVAL (they can be neither caught nor ignored), but querying them
    // (act == NULL) succeeds.
    if act as u64 != 0 && (sig == SIGKILL || sig == SIGSTOP) {
        return EINVAL;
    }
    let t = crate::tasks::current_thread().expect("sys_rt_sigaction: no current thread");
    let idx = (sig - 1) as usize;
    // All user-memory access happens with NO process lock held. The
    // previous shape held process.lock() across validate_user_* calls;
    // validate can synchronously enter dispatch_demand_fault ->
    // snapshot_file_vma, which locks the same process — a deterministic
    // same-CPU reentry panic whenever act/oldact sits on a not-yet-present
    // demand page (AGENTS.md §1). Snapshot/copy through kernel locals,
    // then take the lock once to install.
    let old_snapshot = crate::tasks::thread_process(&t).lock().sigactions[idx];
    if oldact as u64 != 0 {
        if !validate_user_write_range(oldact as u64, core::mem::size_of::<SigAction>()) {
                return EFAULT;
        }
        unsafe {
            *oldact = old_snapshot;
        }
    }
    let mut new_action: Option<SigAction> = None;
    if act as u64 != 0 {
        if !validate_user_read_range(act as u64, core::mem::size_of::<SigAction>()) {
                return EFAULT;
        }
        new_action = Some(unsafe { *act });
    }
    if let Some(sa) = new_action {
        crate::tasks::thread_process(&t).lock().sigactions[idx] = sa;
    }
    crate::tasks::set_current_thread(Some(t));
    0
}

pub(super) fn sys_rt_sigreturn() -> ! {
    let rsp = crate::smp::with_cpu_state(|state| state.user_stack);

    let sf_opt1 = rsp.wrapping_sub(8);
    let sf_opt2 = rsp;

    let user_cs = crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64;

    let sf = if validate_user_read_range(sf_opt1, core::mem::size_of::<RtSigFrame>())
        && (unsafe { (*(sf_opt1 as *const RtSigFrame)).uc.uc_mcontext.cs } as u64) == user_cs
    {
        sf_opt1 as *const RtSigFrame
    } else if validate_user_read_range(sf_opt2, core::mem::size_of::<RtSigFrame>())
        && (unsafe { (*(sf_opt2 as *const RtSigFrame)).uc.uc_mcontext.cs } as u64) == user_cs
    {
        sf_opt2 as *const RtSigFrame
    } else if validate_user_read_range(sf_opt1, core::mem::size_of::<RtSigFrame>()) {
        sf_opt1 as *const RtSigFrame
    } else {
        sf_opt2 as *const RtSigFrame
    };

    if !validate_user_read_range(sf as u64, core::mem::size_of::<RtSigFrame>()) {
        crate::println!("sys_rt_sigreturn: invalid sigframe pointer {:#x}", sf as u64);
        crate::tasks::exit_signal(11);
    }

    let mc = unsafe { &(*sf).uc.uc_mcontext };
    let mask = unsafe { (*sf).uc.uc_sigmask };
    let uc_stack = unsafe { (*sf).uc.uc_stack };

    if mc.rip == 0 {
        crate::println!("sys_rt_sigreturn: attempted to return to RIP = 0! Exiting thread cleanly.");
        crate::tasks::exit_signal(11);
    }



    // Restore the pre-handler FPU state saved at delivery time.
    // NOTE: mc.fpstate restore is DISABLED for now (bisect: early-FF
    // GPFs after the sigframe-FP change; delivery still writes the
    // frame image for handlers that read it, restore uses uc_fpu).
    {
        let t = crate::tasks::current_thread().expect("rt_sigreturn: no thread");
        let _ = mc.fpstate;
        crate::tasks::fpu_restore_from(core::ptr::addr_of!(t.lock().uc_fpu.data) as u64);
    }

    let frame = {
        let t = crate::tasks::current_thread().expect("rt_sigreturn: no thread");
        let mut g = t.lock();
        // Linux restore_altstack(): re-apply the ucontext's saved alternate
        // stack settings. This is what re-arms an SS_AUTODISARM stack that
        // delivery disarmed; errors (EPERM when returning onto a stack we are
        // still on without SS_AUTODISARM) are squashed exactly like Linux.
        let _ = crate::tasks::do_sigaltstack(&mut *g, Some(uc_stack), rsp);
        // Linux set_current_blocked(): KILL/STOP bits restored from a
        // (possibly hand-crafted) sigframe are silently dropped.
        g.sigmask = mask & !crate::tasks::SIG_KILLSTOP_MASK;
        let stack_top = g.kernel_stack_top;
        stack_top - THREAD_FRAME_SIZE
    };

    let f = frame as *mut u64;
    // TEMP-DIAG (T2): this rewrites the whole saved iretq frame.
    crate::tasks::stamp_frame_writer(frame, crate::tasks::FRAME_WRITER_SIGRETURN);
    unsafe {
        *f.add(0) = mc.rax;
        *f.add(1) = mc.rbx;
        *f.add(2) = mc.rcx;
        *f.add(3) = mc.rdx;
        *f.add(4) = mc.rsi;
        *f.add(5) = mc.rdi;
        *f.add(6) = mc.rbp;
        *f.add(7) = mc.r8;
        *f.add(8) = mc.r9;
        *f.add(9) = mc.r10;
        *f.add(10) = mc.r11;
        *f.add(11) = mc.r12;
        *f.add(12) = mc.r13;
        *f.add(13) = mc.r14;
        *f.add(14) = mc.r15;
        *f.add(15) = mc.rip;
        *f.add(16) = user_cs;
        *f.add(17) = mc.eflags;
        *f.add(18) = mc.rsp;
        *f.add(19) = crate::arch::x86_64::gdt::USER_DATA_SELECTOR as u64;
    }
    unsafe { switch_to_stack_and_iretq(frame) }
}

pub(super) fn sys_rt_sigprocmask(how: i32, set: *const u64, oldset: *mut u64, sigsetsize: usize) -> u64 {
    if sigsetsize != 8 {
        return EINVAL;
    }

    let t = crate::tasks::current_thread().expect("No current thread for sigprocmask");
    let current_mask = t.lock().sigmask;

    if oldset as u64 != 0 {
        if !validate_user_write_range(oldset as u64, core::mem::size_of::<u64>()) {
                return EFAULT;
        }
        unsafe {
            *oldset = current_mask;
        }
    }

    if set as u64 != 0 {
        if !validate_user_read_range(set as u64, core::mem::size_of::<u64>()) {
                return EFAULT;
        }
        // Linux sigprocmask(2): "It is not possible to block SIGKILL or
        // SIGSTOP. Attempts to do so are silently ignored." The kernel
        // does sigdelsetmask(&newset, sigmask(SIGKILL) | sigmask(SIGSTOP))
        // before applying `how`.
        let new_mask = unsafe { *set } & !crate::tasks::SIG_KILLSTOP_MASK;
        match how {
            0 => t.lock().sigmask |= new_mask,
            1 => t.lock().sigmask &= !new_mask,
            2 => t.lock().sigmask = new_mask,
            _ => {
                        return EINVAL;
            }
        }
    }

    crate::tasks::set_current_thread(Some(t));
    // ponytail: unblocking may release a queued fatal signal (glibc abort()
    // unblocks SIGABRT before its final raise) — die now, not at the hlt trap.
    crate::tasks::check_any_fatal();
    0
}

pub(super) fn sys_sigaltstack(ss_ptr: u64, oss_ptr: u64) -> u64 {
    // Linux sigaltstack(2): copy the new settings in FIRST (EFAULT before any
    // semantic check), apply do_sigaltstack, and copy the old settings out
    // only when it succeeded. `sp` is the user stack pointer of this call:
    // SS_ONSTACK is derived from it (Linux sas_ss_flags), never stored.
    let sp = crate::smp::with_cpu_state(|state| state.user_stack);
    let t = crate::tasks::current_thread().expect("sys_sigaltstack: no current thread");

    let new_ss = if ss_ptr != 0 {
        if !validate_user_read_range(
            ss_ptr,
            core::mem::size_of::<crate::arch::x86_64::abi::StackT>(),
        ) {
            return EFAULT;
        }
        Some(unsafe { *(ss_ptr as *const crate::arch::x86_64::abi::StackT) })
    } else {
        None
    };

    let old_ss = {
        let mut g = t.lock();
        match crate::tasks::do_sigaltstack(&mut *g, new_ss, sp) {
            Ok(old) => old,
            Err(errno) => return errno,
        }
    };

    if oss_ptr != 0 {
        if !validate_user_write_range(
            oss_ptr,
            core::mem::size_of::<crate::arch::x86_64::abi::StackT>(),
        ) {
            return EFAULT;
        }
        unsafe {
            *(oss_ptr as *mut crate::arch::x86_64::abi::StackT) = old_ss;
        }
    }

    crate::tasks::set_current_thread(Some(t));
    0
}

/// `rt_sigpending(2)`: the set of signals pending but blocked (not deliverable).
pub(super) fn sys_rt_sigpending(set: *mut u64, sigsetsize: usize) -> u64 {
    if sigsetsize != 8 {
        return EINVAL;
    }
    if set as u64 == 0 || !validate_user_write_range(set as u64, 8) {
        return EFAULT;
    }
    let ready = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            let g = t.lock();
            (g.pending | p.pending) & g.sigmask
        }
        None => 0,
    };
    unsafe { *set = ready };
    0
}

/// `rt_sigtimedwait(2)`: synchronously dequeue a pending signal from `set`
/// (blocked signals included — that is the point of the call), filling
/// `info` if non-null. Returns the signal number, -EAGAIN on timeout, or
/// -EINTR if interrupted by a deliverable signal outside the set.
pub(super) fn sys_rt_sigtimedwait(
    set_ptr: u64,
    info_ptr: u64,
    timeout_ptr: u64,
    sigsetsize: usize,
) -> u64 {
    if sigsetsize != 8 {
        return EINVAL;
    }
    if !validate_user_read_range(set_ptr, 8) {
        return EFAULT;
    }
    if info_ptr != 0 && !validate_user_write_range(info_ptr, 128) {
        return EFAULT;
    }
    // Linux do_sigtimedwait(): sigdelsetmask(&these, sigmask(SIGKILL) |
    // sigmask(SIGSTOP)) before inverting the set into a temporary block set
    // -- KILL/STOP cannot be synchronously waited for.
    let set = unsafe { *(set_ptr as *const u64) } & !crate::tasks::SIG_KILLSTOP_MASK;
    let infinite = timeout_ptr == 0;
    let deadline: u64 = if infinite {
        u64::MAX
    } else {
        if !validate_user_read_range(timeout_ptr, 16) {
            return EFAULT;
        }
        let buf = unsafe { core::slice::from_raw_parts(timeout_ptr as *const u8, 16) };
        let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(buf[8..16].try_into().unwrap());
        if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
            return EINVAL;
        }
        let ns = (sec as u64).saturating_mul(1_000_000_000).saturating_add(nsec as u64);
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        now.saturating_add(ns.saturating_add(999_999) / 1_000_000)
    };

    loop {
        // Try dequeue (thread-directed queue first, then process queue).
        let mut found: Option<crate::tasks::SigInfo> = None;
        let mut intr = false;
        if let Some(t) = crate::tasks::current_thread() {
            let proc_tmp = t.lock().process.clone();
            let mut p = proc_tmp.lock();
            // Bind the thread guard first: a scrutinee-temporary
            // t.lock() would live across the body and self-deadlock
            // on the remove re-lock (audit-scrutinee T1).
            {
                let mut tg = t.lock();
                if let Some(pos) = tg
                    .sigqueue
                    .iter()
                    .position(|s| s.signo >= 1 && s.signo <= 64 && (set >> (s.signo - 1)) & 1 == 1)
                {
                    found = Some(tg.sigqueue.remove(pos).unwrap());
                }
            }
            if found.is_none() {
                if let Some(pos) = p
                    .sigqueue
                    .iter()
                    .position(|s| s.signo >= 1 && s.signo <= 64 && (set >> (s.signo - 1)) & 1 == 1)
                {
                    found = Some(p.sigqueue.remove(pos).unwrap());
                }
            }
            match &found {
                Some(f) => {
                    // Clear the pending bit when no queued instance remains.
                    let signo = f.signo as u64;
                    let still = t.lock().sigqueue.iter().chain(p.sigqueue.iter()).any(|s| s.signo == f.signo);
                    if !still && signo >= 1 && signo <= 64 {
                        t.lock().pending &= !(1u64 << (signo - 1));
                        p.pending &= !(1u64 << (signo - 1));
                    }
                }
                None => {
                    // Pending bit without a queue entry (should not happen
                    // with our send paths): dequeue the lowest set bit.
                    let bits = (t.lock().pending | p.pending) & set;
                    if bits != 0 {
                        let signo = bits.trailing_zeros() + 1;
                        found = Some(crate::tasks::SigInfo {
                            signo: signo as i32,
                            code: 0,
                            pid: 0,
                            value: 0,
                        });
                        t.lock().pending &= !(1u64 << (signo - 1));
                        p.pending &= !(1u64 << (signo - 1));
                    } else {
                        let g = t.lock();
                        // KILL/STOP are exempt from the mask (never blockable).
                        let deliverable = (g.pending | p.pending)
                            & (!g.sigmask | crate::tasks::SIG_KILLSTOP_MASK);
                        intr = deliverable & !set != 0;
                    }
                }
            }
            drop(p);
            }
        if let Some(f) = found {
            if info_ptr != 0 {
                let mut buf = [0u8; 128];
                buf[0..4].copy_from_slice(&f.signo.to_ne_bytes());
                buf[8..12].copy_from_slice(&f.code.to_ne_bytes());
                buf[16..20].copy_from_slice(&(f.pid as i32).to_ne_bytes());
                buf[24..32].copy_from_slice(&f.value.to_ne_bytes());
                unsafe {
                    core::ptr::copy_nonoverlapping(buf.as_ptr(), info_ptr as *mut u8, 128);
                }
            }
            return f.signo as u64;
        }
        if intr {
            return (-4i64) as u64; // EINTR
        }
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        if now >= deadline {
            return EAGAIN;
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
    }
}
