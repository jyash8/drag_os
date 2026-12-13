use super::*;
use alloc::sync::Arc;
use alloc::vec;

/// `getrandom(buf, buflen, flags)`. `GRND_NONBLOCK`/`GRND_RANDOM` are accepted
/// but ignored (we never block). Any other flag bits → `EINVAL`.
pub(super) fn sys_getrandom(buf_ptr: u64, buflen: usize, flags: u32) -> u64 {
    const GRND_NONBLOCK: u32 = 0x1;
    const GRND_RANDOM: u32 = 0x2;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM) != 0 {
        return EINVAL;
    }
    if buflen == 0 {
        return 0;
    }
    if !validate_user_write_range(buf_ptr, buflen) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, buflen) };
    crate::arch::x86_64::random::fill_random(buf);
    buflen as u64
}

/// `access(path, mode)`: existence check only — the initrd/ext2 have no
/// permission bits, so an existing path is always accessible.
pub(super) fn sys_beep(freq: u64, duration_ms: u64) -> u64 {
    if freq == 0 {
        crate::drivers::audio::pcspeaker::stop_tone();
    } else if duration_ms == 0 {
        crate::drivers::audio::pcspeaker::play_tone(freq as u32);
    } else {
        crate::drivers::audio::pcspeaker::beep(freq as u32, duration_ms as u32);
    }
    0
}

/// `sys_exit` is `-> !` (diverges). Match arms in the dispatcher can still
/// route to it because `!` coerces to `u64`, matching the other arms.
pub(super) fn sys_sysinfo(info_ptr: *mut u8) -> u64 {
    if !validate_user_write_range(info_ptr as u64, 112) {
        return EFAULT;
    }
    let uptime = (crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) / 1000) as i64;
    let total_pages = {
        let (total_bytes, _usable) = crate::memory::FRAME_ALLOCATOR.lock().memory_stats();
        (total_bytes / 4096).max(1)
    };
    let page_size = 4096u64;
    let procs_count = PROCESS_TABLE.lock().len() as u16;

    unsafe {
        core::ptr::write_bytes(info_ptr, 0, 112);
        let dst = info_ptr as *mut i64;
        *dst.add(0) = uptime; // uptime
        *dst.add(1) = 0;      // loads[0]
        *dst.add(2) = 0;      // loads[1]
        *dst.add(3) = 0;      // loads[2]
        *dst.add(4) = (total_pages * page_size) as i64; // totalram
        *dst.add(5) = ((total_pages / 2) * page_size) as i64; // freeram
        *dst.add(6) = 0;      // sharedram
        *dst.add(7) = 0;      // bufferram
        *dst.add(8) = 0;      // totalswap
        *dst.add(9) = 0;      // freeswap
        let procs_ptr = info_ptr.add(80) as *mut u16;
        *procs_ptr = procs_count;
        let mem_unit_ptr = info_ptr.add(96) as *mut u32;
        *mem_unit_ptr = 1;
    }
    0
}

pub(super) fn sys_set_robust_list(head_ptr: u64, _len: usize) -> u64 {
    // Linux: exactly sizeof(struct robust_list_head) == 24, else EINVAL.
    if _len != 24 {
        return EINVAL;
    }
    if let Some(t) = crate::tasks::current_thread() {
        t.lock().robust_list_head = head_ptr;
    }
    0
}

pub(super) fn sys_get_robust_list(pid: i32, head_ptr_ptr: u64, len_ptr: u64) -> u64 {
    if !validate_user_write_range(head_ptr_ptr, 8) {
        return EFAULT;
    }
    // pid==0 -> caller; otherwise the named thread in the caller's
    // own thread group (Linux cross-process reads need ptrace access;
    // same-group is the case glibc/tests exercise).
    let Some(me) = crate::tasks::current_thread() else {
        return ESRCH;
    };
    let (my_tid, my_head) = {
        let g = me.lock();
        (g.id as i32, g.robust_list_head)
    };
    let head = if pid == 0 || pid == my_tid {
        my_head
    } else {
        let proc = me.lock().process.clone();
        let p = proc.lock();
        match p.threads.get(&(pid as u64)) {
            Some(h) => h.lock().robust_list_head,
            None => return ESRCH,
        }
    };
    // Linux writes the head size to len_ptr (EFAULT if bad, incl. NULL)
    // before the head pointer.
    if !validate_user_write_range(len_ptr, 8) {
        return EFAULT;
    }
    // SAFETY: range validated above; syscall context under caller mm.
    unsafe {
        (len_ptr as *mut u64).write_volatile(24);
    }
    // SAFETY: range validated above; write in syscall context under
    // the caller's mm (fixup uaccess write lands with the uaccess task).
    unsafe {
        (head_ptr_ptr as *mut u64).write_volatile(head);
    }
    0
}

pub(super) fn sys_rseq(_rseq_ptr: u64, _rseq_len: u32, _flags: i32, _sig: u32) -> u64 {
    ENOSYS
}

/// `membarrier(cmd, fd)`: memory barrier for multithreaded programs.
///
/// On x86-64 with TSO (Total Store Order), hardware memory ordering is
/// strong, so most membarrier commands are no-ops at the hardware level.
/// We still implement the query and barrier commands so that multithreaded
/// programs (e.g. those using glibc's atomic operations) don't fail.
///
/// Supported commands:
///   MEMBARRIER_CMD_QUERY (0) — returns bitmask of supported commands
///   MEMBARRIER_CMD_GLOBAL (1) — global memory barrier (no-op on x86 TSO)
///   MEMBARRIER_CMD_GLOBAL_EXPEDITED (2) — expedited global barrier (no-op)
///   MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED (3) — register for expedited (no-op)
///   MEMBARRIER_CMD_PRIVATE_EXPEDITED (4) — private expedited barrier (no-op)
///   MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED (5) — register for private (no-op)
///   MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ (6) — private with rseq (no-op)
pub(super) fn sys_membarrier(cmd: i32, _fd: u32) -> u64 {
    const MEMBARRIER_CMD_QUERY: i32 = 0;
    const MEMBARRIER_CMD_GLOBAL: i32 = 1;
    const MEMBARRIER_CMD_GLOBAL_EXPEDITED: i32 = 2;
    const MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 3;
    const MEMBARRIER_CMD_PRIVATE_EXPEDITED: i32 = 4;
    const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 5;
    const MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ: i32 = 6;

    // Bitmask of commands we support: QUERY (bit 0), plus all barrier commands
    // (bits 1-6). x86 TSO makes these all correct no-ops.
    const SUPPORTED_CMDS: u32 = (1 << MEMBARRIER_CMD_QUERY)
        | (1 << MEMBARRIER_CMD_GLOBAL)
        | (1 << MEMBARRIER_CMD_GLOBAL_EXPEDITED)
        | (1 << MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED)
        | (1 << MEMBARRIER_CMD_PRIVATE_EXPEDITED)
        | (1 << MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED)
        | (1 << MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ);

    match cmd {
        MEMBARRIER_CMD_QUERY => SUPPORTED_CMDS as u64,
        MEMBARRIER_CMD_GLOBAL
        | MEMBARRIER_CMD_GLOBAL_EXPEDITED
        | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
        | MEMBARRIER_CMD_PRIVATE_EXPEDITED
        | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
        | MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ => {
            // x86 TSO guarantees that loads are not reordered with other loads,
            // stores are not reordered with other stores, and stores are not
            // reordered with earlier loads. A full memory barrier is implicit
            // for most operations; MFENCE/LFENCE/SFENCE are only needed for
            // non-temporal stores and write-combining memory. Return success.
            0
        }
        _ => EINVAL,
    }
}

const FUTEX_WAIT: i32 = 0;
const FUTEX_WAKE: i32 = 1;
const FUTEX_REQUEUE: i32 = 3;
const FUTEX_CMP_REQUEUE: i32 = 4;
const FUTEX_WAKE_OP: i32 = 5;
// PI ops (6 LOCK_PI, 7 UNLOCK_PI, 8 TRYLOCK_PI, 11 WAIT_REQUEUE_PI,
// 12 CMP_REQUEUE_PI, 13 LOCK_PI2) are intentionally NOT implemented:
// DragOS has no rtmutex/pi_state/boost machinery. They fall to the
// ENOSYS catch-all below -- never fake success, which told contended
// PI waiters they owned a lock still held by another thread.
#[allow(dead_code)]
const FUTEX_LOCK_PI: i32 = 6;
#[allow(dead_code)]
const FUTEX_UNLOCK_PI: i32 = 7;
#[allow(dead_code)]
const FUTEX_TRYLOCK_PI: i32 = 8;
const FUTEX_WAIT_BITSET: i32 = 9;
const FUTEX_WAKE_BITSET: i32 = 10;
const FUTEX_WAIT_REQUEUE_PI: i32 = 11;
#[allow(dead_code)]
const FUTEX_CMP_REQUEUE_PI: i32 = 12;
const FUTEX_LOCK_PI2: i32 = 13;
const FUTEX_PRIVATE_FLAG: i32 = 128;
const FUTEX_CLOCK_REALTIME: i32 = 256;
const FUTEX_ROBUST_UNLOCK_FLAG: i32 = 512;
const FUTEX_ROBUST_LIST32_FLAG: i32 = 1024;
// Linux FUTEX_CMD_MASK: strip every flag bit, not just PRIVATE/CLOCKRT,
// so e.g. FUTEX_WAKE|FUTEX_ROBUST_UNLOCK still decodes as WAKE.
const FUTEX_CMD_MASK: i32 = !(FUTEX_PRIVATE_FLAG
    | FUTEX_CLOCK_REALTIME
    | FUTEX_ROBUST_UNLOCK_FLAG
    | FUTEX_ROBUST_LIST32_FLAG);
const FUTEX_BITSET_MATCH_ANY: u32 = u32::MAX;

// TEMP-DIAG (ENOSYS audit): once-per-boot log line per unimplemented PI
// futex op, paired with the generic `[enosys] nr=202` line from
// `syscalls/mod.rs`. Delete with that block after the FF audit run.
// Op numbers verified against host <linux/futex.h> (and matching the
// constants above): LOCK_PI=6, UNLOCK_PI=7, TRYLOCK_PI=8,
// WAIT_REQUEUE_PI=11, CMP_REQUEUE_PI=12, LOCK_PI2=13. In the log line
// `op=` is the flag-stripped cmd and `sub=` is the raw futex_op argument
// (FUTEX_PRIVATE_FLAG / FUTEX_CLOCK_REALTIME bits intact).
static ENOSYS_FUTEX_LOCK_PI_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static ENOSYS_FUTEX_UNLOCK_PI_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static ENOSYS_FUTEX_TRYLOCK_PI_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static ENOSYS_FUTEX_WAIT_REQUEUE_PI_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static ENOSYS_FUTEX_CMP_REQUEUE_PI_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static ENOSYS_FUTEX_LOCK_PI2_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

fn enosys_futex_pi_trace(cmd: i32, futex_op: i32) {
    let seen = match cmd {
        FUTEX_LOCK_PI => &ENOSYS_FUTEX_LOCK_PI_SEEN,
        FUTEX_UNLOCK_PI => &ENOSYS_FUTEX_UNLOCK_PI_SEEN,
        FUTEX_TRYLOCK_PI => &ENOSYS_FUTEX_TRYLOCK_PI_SEEN,
        FUTEX_WAIT_REQUEUE_PI => &ENOSYS_FUTEX_WAIT_REQUEUE_PI_SEEN,
        FUTEX_CMP_REQUEUE_PI => &ENOSYS_FUTEX_CMP_REQUEUE_PI_SEEN,
        FUTEX_LOCK_PI2 => &ENOSYS_FUTEX_LOCK_PI2_SEEN,
        _ => return,
    };
    if !seen.swap(true, core::sync::atomic::Ordering::Relaxed) {
        crate::dprintln!("[enosys] futex op={} sub={}", cmd, futex_op);
    }
}

pub(super) fn sys_futex(
    uaddr: *mut u32,
    futex_op: i32,
    val: u32,
    _timeout_ptr: u64,
    _uaddr2: *mut u32,
    val3: u32,
) -> u64 {
    // Linux get_futex_key: natural (4-byte) alignment is EINVAL,
    // checked before the address is accessed.
    if (uaddr as u64) & 3 != 0 {
        return EINVAL;
    }
    if !validate_user_read_range(uaddr as u64, 4) {
        return EFAULT;
    }
    let caller_pid = crate::tasks::current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().pid)
        .unwrap_or(0);
    let cmd = futex_op & FUTEX_CMD_MASK;
    // A shared futex (no FUTEX_PRIVATE_FLAG) is backed by MAP_SHARED memory and
    // can be woken by any process; a private futex is per-process. This flag is
    // threaded into the waiter record and the wake/requeue matchers so cross-process
    // wakes match regardless of pid.
    let private = (futex_op & FUTEX_PRIVATE_FLAG) != 0;
    // Linux do_futex: CLOCK_REALTIME outside WAIT_BITSET /
    // WAIT_REQUEUE_PI / LOCK_PI2 is ENOSYS (LOCK_PI forces CLOCKRT
    // internally for its absolute timeout; unimplemented here anyway).
    if (futex_op & FUTEX_CLOCK_REALTIME) != 0
        && !matches!(cmd, FUTEX_WAIT_BITSET | FUTEX_WAIT_REQUEUE_PI | FUTEX_LOCK_PI2)
    {
        // TEMP-DIAG: PI ops carrying CLOCK_REALTIME return here, before
        // the match below; log them too (no-op for non-PI cmds).
        enosys_futex_pi_trace(cmd, futex_op);
        return ENOSYS;
    }
    if cfg!(feature = "dsp_verbose") { crate::dprintln!("[FUTEX] op={:#x} cmd={} uaddr={:p} val={} to_ptr={:#x} pid={}", futex_op, cmd, uaddr, val, _timeout_ptr, caller_pid); }
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let _span = crate::prof::span(crate::prof::P::FutexWait);
            if cmd == FUTEX_WAIT_BITSET && val3 == 0 {
                return EINVAL;
            }
            let current_val = match crate::memory::uaccess::read::<u32>(uaddr as u64) {
                Ok(v) => v,
                Err(_) => return EFAULT,
            };
            if current_val != val {
                return EAGAIN;
            }
            // Timed wait: park on the futex queue with a tick deadline; the
            // per-tick sweep wakes expiry (ETIMEDOUT) and FUTEX_WAKE wakes
            // early (0). Spinning here on sched_yield burned both cores under
            // Mesa/llvmpipe's timed waits — never spin in a syscall again.
            // Deadline unit is timer ticks (~1ms); sub-ms timeouts expire on
            // the next tick (~1ms late), which condvar users tolerate.
            if _timeout_ptr != 0 && !validate_user_read_range(_timeout_ptr, 16) {
                // Linux get_timespec64 failure is EFAULT, not an endless wait.
                return EFAULT;
            }
            let deadline = if _timeout_ptr != 0 {
                let mut tsb = [0u8; 16];
                if crate::memory::uaccess::copy_from_user(&mut tsb, _timeout_ptr).is_err() {
                    return EFAULT;
                }
                let ts = (
                    i64::from_le_bytes(tsb[0..8].try_into().unwrap()),
                    i64::from_le_bytes(tsb[8..16].try_into().unwrap()),
                );
                let target_ns = (ts.0.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(ts.1.max(0) as u64);
                let now_ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
                if cmd == FUTEX_WAIT_BITSET {
                    // Absolute timeout: FUTEX_CLOCK_REALTIME selects CLOCK_REALTIME, else CLOCK_MONOTONIC
                    let current_ns = if (futex_op & FUTEX_CLOCK_REALTIME) != 0 {
                        crate::time::realtime_nanos().max(0) as u64
                    } else {
                        crate::time::monotonic_nanos(now_ticks as usize) as u64
                    };
                    if target_ns <= current_ns {
                        return super::ETIMEDOUT;
                    }
                    let diff_ns = target_ns - current_ns;
                    now_ticks.saturating_add(diff_ns.saturating_add(999_999) / 1_000_000)
                } else {
                    // Relative timeout
                    now_ticks.saturating_add(target_ns.saturating_add(999_999) / 1_000_000)
                }
            } else {
                u64::MAX
            };
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
                uaddr: uaddr as u64,
                expected: val,
                deadline,
                pid: caller_pid,
                private,
                bitset: if cmd == FUTEX_WAIT_BITSET { val3 } else { FUTEX_BITSET_MATCH_ANY },
            });
            // Woken: value changed (WAKE or racing store) -> success; past
            // deadline with value unchanged -> the tick sweep expired us.
            // A WAKE with unchanged value (pthread_cond_signal) is success —
            // the waiter re-checks its own predicate, not the futex word.
            let cv = match crate::memory::uaccess::read::<u32>(uaddr as u64) {
                Ok(v) => v,
                Err(_) => return EFAULT,
            };
            if cv != val {
                return 0;
            }
            let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            if now >= deadline {
                return super::ETIMEDOUT;
            }
            0
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let _span = crate::prof::span(crate::prof::P::FutexWake);
            if cmd == FUTEX_WAKE_BITSET && val3 == 0 {
                return EINVAL;
            }
            let count = val as usize;
            // Linux: plain WAKE forces MATCH_ANY; WAKE_BITSET uses val3.
            let wake_bitset = if cmd == FUTEX_WAKE_BITSET { val3 } else { FUTEX_BITSET_MATCH_ANY };
            let woken = crate::tasks::wake_futex_waiters_bitset(uaddr as u64, count, caller_pid, private, wake_bitset);
            woken as u64
        }
        FUTEX_CMP_REQUEUE => {
            // Linux futex_requeue: nr_wake/nr_requeue are signed ints.
            if (val as i32) < 0 || (_timeout_ptr as u32 as i32) < 0 {
                return EINVAL;
            }
            if (_uaddr2 as u64) & 3 != 0 {
                return EINVAL;
            }
            if _uaddr2.is_null() || !validate_user_read_range(_uaddr2 as u64, 4) {
                return EFAULT;
            }
            let current_val = match crate::memory::uaccess::read::<u32>(uaddr as u64) {
                Ok(v) => v,
                Err(_) => return EFAULT,
            };
            if current_val != val3 {
                return EAGAIN;
            }
            let max_wake = val as usize;
            let max_requeue = _timeout_ptr as u32 as usize;
            let (woken, requeued) = crate::tasks::requeue_futex_waiters(
                uaddr as u64,
                max_wake,
                _uaddr2 as u64,
                max_requeue,
                caller_pid,
                private,
            );
            (woken + requeued) as u64
        }
        FUTEX_REQUEUE => {
            if (val as i32) < 0 || (_timeout_ptr as u32 as i32) < 0 {
                return EINVAL;
            }
            if (_uaddr2 as u64) & 3 != 0 {
                return EINVAL;
            }
            if _uaddr2.is_null() || !validate_user_read_range(_uaddr2 as u64, 4) {
                return EFAULT;
            }
            let max_wake = val as usize;
            let max_requeue = _timeout_ptr as u32 as usize;
            let (woken, requeued) = crate::tasks::requeue_futex_waiters(
                uaddr as u64,
                max_wake,
                _uaddr2 as u64,
                max_requeue,
                caller_pid,
                private,
            );
            (woken + requeued) as u64
        }
        FUTEX_WAKE_OP => {
            // Linux futex_wake_op(uaddr, nr_wake=val, uaddr2,
            // nr_wake2=val2 [the timeout-arg slot], encoded op in val3):
            // atomically RMW *uaddr2, always wake up to `val` waiters on
            // uaddr, and up to nr_wake2 more on uaddr2 iff the OLD value
            // satisfied CMP vs cmparg. Returns the total woken.
            if (_uaddr2 as u64) & 3 != 0 {
                return EINVAL;
            }
            if _uaddr2.is_null() || !validate_user_read_range(_uaddr2 as u64, 4) {
                return EFAULT;
            }
            // Encoding (linux/futex.h FUTEX_OP): op=bits28-30 (bit31 is
            // FUTEX_OP_OPARG_SHIFT), cmp=bits24-27, oparg=bits12-23 and
            // cmparg=bits0-11, the latter two sign-extended 12-bit.
            let wake_op = (val3 >> 28) & 0x7;
            let wake_cmp = (val3 >> 24) & 0xf;
            let mut oparg = (val3 >> 12) & 0xfff;
            if oparg & 0x800 != 0 {
                oparg -= 0x1000;
            }
            let mut oparg = oparg as i32;
            let mut cmparg = val3 & 0xfff;
            if cmparg & 0x800 != 0 {
                cmparg -= 0x1000;
            }
            let cmparg = cmparg as i32;
            if val3 & 0x8000_0000 != 0 {
                // OPARG_SHIFT: Linux masks an out-of-range shift to
                // 5 bits (with a ratelimited warning) instead of failing.
                oparg = 1i32 << (oparg & 31);
            }
            if wake_op > 4 || wake_cmp > 5 {
                // Linux: bad op is -ENOSYS from the arch atomic (no RMW
                // performed); bad cmp is -ENOSYS after the RMW. Checking
                // both up front differs only for already-broken callers.
                return ENOSYS;
            }
            let addr2 = _uaddr2 as u64;
            let oldval = loop {
                let cur = match crate::memory::uaccess::read::<u32>(addr2) {
                    Ok(v) => v,
                    Err(_) => return EFAULT,
                };
                let new = match wake_op {
                    0 => oparg as u32,
                    1 => cur.wrapping_add(oparg as u32),
                    2 => cur | oparg as u32,
                    3 => cur & !(oparg as u32),
                    _ => cur ^ (oparg as u32),
                };
                match crate::memory::uaccess::cmpxchg32(addr2, cur, new) {
                    Ok(prev) if prev == cur => break cur as i32,
                    Ok(_) => continue,
                    Err(_) => return EFAULT,
                }
            };
            // FUTEX_OP_CMP_*: EQ=0 NE=1 LT=2 LE=3 GT=4 GE=5 (signed;
            // linux/futex.h -- note LE/GT precede GE numerically).
            let cmp_true = match wake_cmp {
                0 => oldval == cmparg,
                1 => oldval != cmparg,
                2 => oldval < cmparg,
                3 => oldval <= cmparg,
                4 => oldval > cmparg,
                _ => oldval >= cmparg,
            };
            let mut woken = crate::tasks::wake_futex_waiters(
                uaddr as u64,
                val as usize,
                caller_pid,
                private,
            );
            if cmp_true {
                woken += crate::tasks::wake_futex_waiters(
                    addr2,
                    _timeout_ptr as u32 as usize,
                    caller_pid,
                    private,
                );
            }
            woken as u64
        }
        // Valid-but-unimplemented PI ops, FUTEX_FD, and invalid ops:
        // Linux returns -ENOSYS. The old `_ => 0` stub reported success
        // for all of them -- including contended FUTEX_LOCK_PI, which
        // told the waiter it owned a lock another thread still held.
        // TEMP-DIAG: log PI hits once per op (see helper above); still
        // -ENOSYS, no behaviour change.
        FUTEX_LOCK_PI | FUTEX_UNLOCK_PI | FUTEX_TRYLOCK_PI
        | FUTEX_WAIT_REQUEUE_PI | FUTEX_CMP_REQUEUE_PI | FUTEX_LOCK_PI2 => {
            enosys_futex_pi_trace(cmd, futex_op);
            ENOSYS
        }
        _ => ENOSYS,
    }
}


pub(super) fn sys_prctl(option: i32, arg2: u64, arg3: u64, _arg4: u64, _arg5: u64) -> u64 {
    const PR_SET_NAME: i32 = 15;
    const PR_SET_SECCOMP: i32 = 22;
    // PR_GET_SECCOMP is 21. It was 23, which is PR_CAPBSET_READ, so every
    // capbset query silently answered with the seccomp-filter count.
    const PR_GET_SECCOMP: i32 = 21;
    const PR_SET_NO_NEW_PRIVS: i32 = 38;
    const PR_GET_NO_NEW_PRIVS: i32 = 39;
    const PR_SET_CHILD_SUBREAPER: i32 = 36;
    const PR_GET_CHILD_SUBREAPER: i32 = 37;
    const PR_SET_PDEATHSIG: i32 = 1;
    const PR_CAPBSET_READ: i32 = 23;
    const PR_CAPBSET_DROP: i32 = 24;
    // PR_GET_DUMPABLE is 3; PR_SET_DUMPABLE is 4. They were conflated, so
    // bwrap's prctl(PR_SET_DUMPABLE, 1) fell through to EINVAL and it aborted
    // with "can't set dumpable".
    const PR_GET_DUMPABLE: i32 = 3;
    const PR_SET_DUMPABLE: i32 = 4;

    match option {
        PR_SET_NAME => {
            if !validate_user_read_range(arg2, 16) {
                return super::EFAULT;
            }
            let mut name = [0u8; 16];
            let mut i = 0;
            while i < 15 {
                let b = unsafe { core::ptr::read((arg2 + i as u64) as *const u8) };
                if b == 0 { break; }
                name[i] = b;
                i += 1;
            }
            return 0;
        }
        PR_SET_SECCOMP => {
            if arg2 != 1 {
                return super::EINVAL;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            if arg3 == 0 {
                return super::EFAULT;
            }
            if !validate_user_read_range(arg3, core::mem::size_of::<crate::arch::x86_64::syscalls::seccomp::SockFprog>()) {
                return super::EFAULT;
            }
            if !seccomp_install_permitted(&thread) {
                return super::EACCES;
            }
            unsafe {
                let prog = &*(arg3 as *const crate::arch::x86_64::syscalls::seccomp::SockFprog);
                if !validate_user_read_range(
                    prog.filter as u64,
                    prog.len as usize * core::mem::size_of::<crate::arch::x86_64::syscalls::seccomp::SockFilter>(),
                ) {
                    return super::EFAULT;
                }
                let filter =
                    match crate::arch::x86_64::syscalls::seccomp::SeccompFilter::install(prog, None) {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
                p.seccomp.push(alloc::sync::Arc::new(filter));
                drop(p);
                return 0;
            }
        }
        PR_GET_SECCOMP => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc = thread.lock().process.clone(); let p = proc.lock();
            let n = p.seccomp.len();
            drop(p);
            return n as u64;
        }
        PR_SET_NO_NEW_PRIVS => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            p.no_new_privs = true;
            drop(p);
            return 0;
        }
        PR_GET_NO_NEW_PRIVS => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc = thread.lock().process.clone(); let p = proc.lock();
            let v = if p.no_new_privs { 1 } else { 0 };
            drop(p);
            return v as u64;
        }
        PR_SET_CHILD_SUBREAPER => {
            // Linux: arg2 must be 0 or 1.
            if arg2 > 1 {
                return super::EINVAL;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            p.is_child_subreaper = arg2 != 0;
            drop(p);
            return 0;
        }
        PR_GET_CHILD_SUBREAPER => {
            if !validate_user_write_range(arg2, 4) {
                return super::EFAULT;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc = thread.lock().process.clone(); let p = proc.lock();
            let v: i32 = if p.is_child_subreaper { 1 } else { 0 };
            drop(p);
            unsafe {
                *(arg2 as *mut i32) = v;
            }
            return 0;
        }
        PR_SET_PDEATHSIG => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            p.pdeath_sig = arg2 as i32;
            drop(p);
            return 0;
        }
        PR_CAPBSET_READ => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc = thread.lock().process.clone(); let p = proc.lock();
            let cap_idx = arg2 as u32;
            let has = cap_idx < 32 && p.caps & (1u32 << cap_idx) != 0;
            drop(p);
            return if has { 1 } else { 0 };
        }
        PR_CAPBSET_DROP => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let cap_idx = arg2 as u32;
            // PR_CAPBSET_DROP drops a capability from the *bounding set*, not
            // from the effective capability set. We don't track a separate
            // bounding set, so this is a no-op that returns success. bwrap
            // calls this in a loop to drop all capabilities, then still needs
            // CAP_SYS_ADMIN for pivot_root — which must not be affected.
            if cap_idx >= 32 {
                return super::EINVAL;
            }
            return 0;
        }
        PR_GET_DUMPABLE => {
            return 1;
        }
        PR_SET_DUMPABLE => {
            return 0;
        }
        _ => return super::EINVAL,
    }
}

/// Linux install gate for seccomp filters: `no_new_privs` must be set
/// or the caller holds CAP_SYS_ADMIN (in its user namespace).
fn seccomp_install_permitted(thread: &crate::tasks::ThreadHandle) -> bool {
    let proc = thread.lock().process.clone(); let p = proc.lock();
    p.no_new_privs || p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN != 0
}

pub(super) fn sys_seccomp(op: i32, flags: i32, args: u64) -> u64 {
    use crate::arch::x86_64::syscalls::seccomp as sc;
    const SECCOMP_SET_MODE_STRICT: i32 = 0;
    const SECCOMP_SET_MODE_FILTER: i32 = 1;

    match op {
        SECCOMP_SET_MODE_STRICT => {
            // Install default-deny filter (kill on any syscall)
            // Build a trivial filter: RET KILL_PROCESS
            let filter = crate::arch::x86_64::syscalls::seccomp::SeccompFilter {
                instructions: vec![crate::arch::x86_64::syscalls::seccomp::SockFilter {
                    code: crate::arch::x86_64::syscalls::seccomp::BPF_RET | crate::arch::x86_64::syscalls::seccomp::BPF_K,
                    jt: 0,
                    jf: 0,
                    k: crate::arch::x86_64::syscalls::seccomp::SECCOMP_RET_KILL_PROCESS,
                }],
                listener: None,
            };
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            if !seccomp_install_permitted(&thread) {
                return super::EACCES;
            }
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            p.seccomp.push(alloc::sync::Arc::new(filter));
            drop(p);
            0
        }
        SECCOMP_SET_MODE_FILTER => {
            // Known flags: TSYNC (accepted as a no-op — filters are
            // process-wide in our model, so TSYNC's cross-thread
            // synchronisation is satisfied by construction) and
            // NEW_LISTENER. Anything else is EINVAL, as in Linux.
            const KNOWN_FLAGS: i32 = sc::SECCOMP_FILTER_FLAG_TSYNC as i32
                | sc::SECCOMP_FILTER_FLAG_NEW_LISTENER as i32;
            if flags & !KNOWN_FLAGS != 0 {
                return super::EINVAL;
            }
            if args == 0 {
                return super::EFAULT;
            }
            if !validate_user_read_range(args, core::mem::size_of::<sc::SockFprog>()) {
                return super::EFAULT;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            if !seccomp_install_permitted(&thread) {
                return super::EACCES;
            }
            // Allocate the listener fd BEFORE installing: a trapped
            // thread must never park on a listener nobody holds.
            let (listener, listener_fd) = if flags & sc::SECCOMP_FILTER_FLAG_NEW_LISTENER as i32 != 0 {
                let l = sc::SeccompListener::new();
                match super::epoll::alloc_fd_for_vnode(
                    crate::fs::vfs::VNode::SeccompListener(l.clone()),
                    0,
                ) {
                    Ok((_, fd)) => (Some(l), Some(fd)),
                    Err(e) => return e,
                }
            } else {
                (None, None)
            };
            unsafe {
                let prog = &*(args as *const sc::SockFprog);
                if !validate_user_read_range(
                    prog.filter as u64,
                    prog.len as usize * core::mem::size_of::<sc::SockFilter>(),
                ) {
                    if let Some(fd) = listener_fd {
                        super::fsio::close_opened_fd(fd as i32);
                    }
                    return super::EFAULT;
                }
                let filter = match sc::SeccompFilter::install(prog, listener) {
                    Ok(f) => f,
                    Err(e) => {
                        if let Some(fd) = listener_fd {
                            super::fsio::close_opened_fd(fd as i32);
                        }
                        return e;
                    }
                };
                let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
                p.seccomp.push(alloc::sync::Arc::new(filter));
                drop(p);
                // NEW_LISTENER: return the listener fd (≥0), else 0.
                listener_fd.map(|fd| fd as u64).unwrap_or(0)
            }
        }
        sc::SECCOMP_GET_ACTION_AVAIL => {
            // args → u32 action value. 0 if available, -EOPNOTSUPP else.
            if args == 0 || !validate_user_read_range(args, 4) {
                return super::EFAULT;
            }
            let action = unsafe { core::ptr::read_unaligned(args as *const u32) };
            let available = matches!(
                action & sc::SECCOMP_RET_ACTION_MASK,
                sc::SECCOMP_RET_KILL_PROCESS
                    | sc::SECCOMP_RET_KILL_THREAD
                    | sc::SECCOMP_RET_TRAP
                    | sc::SECCOMP_RET_ERRNO
                    | sc::SECCOMP_RET_USER_NOTIF
                    | sc::SECCOMP_RET_LOG
                    | sc::SECCOMP_RET_ALLOW
            );
            if available {
                0
            } else {
                (-95i64) as u64 // -EOPNOTSUPP
            }
        }
        sc::SECCOMP_GET_NOTIF_SIZES => {
            // struct seccomp_notif_sizes { u16 seccomp_notif; u16
            // seccomp_notif_resp; u16 seccomp_data; } (6 bytes).
            if args == 0 || !validate_user_write_range(args, 6) {
                return super::EFAULT;
            }
            unsafe {
                let out = args as *mut u16;
                *out = core::mem::size_of::<sc::SeccompNotifUapi>() as u16;
                *out.add(1) = core::mem::size_of::<sc::SeccompNotifRespUapi>() as u16;
                *out.add(2) = 64; // sizeof(struct seccomp_data)
            }
            0
        }
        _ => super::EINVAL,
    }
}

/// `capset(caps, size)` — set the process's capability set.
/// arg1 = pointer to cap_header (version + pid), arg2 = pointer to cap_data.
/// We accept and store the effective capability bits.
pub(super) fn sys_capset(header_ptr: *const u64, data_ptr: usize) -> u64 {
    if header_ptr.is_null() || data_ptr == 0 {
        return super::EFAULT;
    }
    if !validate_user_read_range(header_ptr as u64, 8) {
        return super::EFAULT;
    }
    if !validate_user_read_range(data_ptr as u64, 24) {
        return super::EFAULT;
    }
    unsafe {
        let _version = *header_ptr; // cap header version, ignored
        let data = data_ptr as *const u32;
        let new_effective = *data;
        let new_permitted = *data.add(1);
        let new_inheritable = *data.add(2);
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return super::ESRCH,
        };
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();

        // Linux capability rules:
        // 1. New permitted must be ⊆ current permitted (can only shrink,
        //    unless you have CAP_SETPCAP in current effective, in which case
        //    you can also add capabilities from current inheritable).
        // 2. New effective must be ⊆ new permitted.
        // 3. CAP_SETPCAP in current effective is required to modify permitted.
        let mut new_permitted = new_permitted;
        if new_permitted & !p.cap_permitted != 0 {
            // Trying to add capabilities not in permitted: need CAP_SETPCAP
            // and can only add from inheritable.
            if p.cap_effective & crate::fs::perm::CAP_SETPCAP == 0 {
                drop(p);
                return super::EPERM;
            }
            new_permitted &= p.cap_permitted | p.cap_inheritable;
        }

        // Effective must be ⊆ permitted.
        let new_effective = new_effective & new_permitted;

        p.cap_effective = new_effective;
        p.cap_permitted = new_permitted;
        p.cap_inheritable = new_inheritable;
        p.caps = new_effective; // keep `caps` in sync for any remaining users
        drop(p);
        0
    }
}

pub(super) fn sys_sched_getaffinity(_pid: i32, cpusetsize: usize, mask_ptr: u64) -> u64 {
    if mask_ptr == 0 || !validate_user_write_range(mask_ptr, cpusetsize) {
        return super::EFAULT;
    }
    unsafe {
        core::ptr::write_bytes(mask_ptr as *mut u8, 0, cpusetsize);
        let ncpus = crate::smp::detect_cpu_count();
        let mut mask: u64 = 0;
        for i in 0..ncpus {
            mask |= 1 << i;
        }
        core::ptr::write(mask_ptr as *mut u64, mask);
    }
    cpusetsize as u64
}

pub(super) fn sys_sched_setaffinity(pid: i32, cpusetsize: usize, mask_ptr: u64) -> u64 {
    if mask_ptr == 0 || !validate_user_read_range(mask_ptr, cpusetsize) {
        return super::EFAULT;
    }
    if pid != 0 && pid != crate::tasks::current_thread().map(|t| t.lock().id as i32).unwrap_or(-1) {
        return super::ESRCH;
    }
    // DragOS runs all threads on all available CPUs; accept any affinity mask.
    0
}

pub(super) fn sys_sched_setparam(_pid: i32, param_ptr: u64) -> u64 {
    if param_ptr == 0 || !validate_user_read_range(param_ptr, 4) {
        return super::EFAULT;
    }
    0
}

pub(super) fn sys_sched_getparam(_pid: i32, param_ptr: u64) -> u64 {
    if param_ptr == 0 || !validate_user_write_range(param_ptr, 4) {
        return super::EFAULT;
    }
    unsafe {
        *(param_ptr as *mut i32) = 0;
    }
    0
}

pub(super) fn sys_sched_setscheduler(_pid: i32, _policy: i32, param_ptr: u64) -> u64 {
    if param_ptr != 0 && !validate_user_read_range(param_ptr, 4) {
        return super::EFAULT;
    }
    0
}

pub(super) fn sys_sched_getscheduler(_pid: i32) -> u64 {
    // Return SCHED_OTHER (0)
    0
}

pub(super) fn sys_sched_get_priority_max(policy: i32) -> u64 {
    match policy {
        0 | 3 | 5 => 0, // SCHED_OTHER, SCHED_BATCH, SCHED_IDLE
        1 | 2 => 99,    // SCHED_FIFO, SCHED_RR
        _ => super::EINVAL,
    }
}

pub(super) fn sys_sched_get_priority_min(policy: i32) -> u64 {
    match policy {
        0 | 3 | 5 => 0,
        1 | 2 => 1,
        _ => super::EINVAL,
    }
}

pub(super) fn sys_sched_rr_get_interval(_pid: i32, tp_ptr: u64) -> u64 {
    if tp_ptr == 0 || !validate_user_write_range(tp_ptr, 16) {
        return super::EFAULT;
    }
    unsafe {
        // 100ms round robin interval
        *(tp_ptr as *mut u64) = 0; // tv_sec
        *((tp_ptr + 8) as *mut u64) = 100_000_000; // tv_nsec
    }
    0
}

pub(super) fn sys_mlock(_addr: u64, _len: usize) -> u64 {
    // DragOS locks all kernel memory; user pages are never swapped.
    0
}

pub(super) fn sys_mlockall(_flags: i32) -> u64 {
    0
}

pub(super) fn sys_munlock(_addr: u64, _len: usize) -> u64 {
    0
}

pub(super) fn sys_mlock2(_addr: u64, _len: usize, _flags: i32) -> u64 {
    0
}

pub(super) fn sys_munlockall() -> u64 {
    0
}

pub(super) fn sys_unshare(flags: i32) -> u64 {
    // Namespace flags (Linux values) — same as proc.rs.
    const CLONE_NEWUSER: i32 = 0x1000_0000;
    const CLONE_NEWNS: i32 = 0x0002_0000;
    const CLONE_NEWPID: i32 = 0x2000_0000;
    const CLONE_NEWNET: i32 = 0x4000_0000;
    const CLONE_NEWIPC: i32 = 0x0800_0000;
    const CLONE_NEWUTS: i32 = 0x0400_0000;
    const CLONE_NEWCGROUP: i32 = 0x0200_0000;

    let ns_flags = flags & (CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET
        | CLONE_NEWIPC | CLONE_NEWUTS | CLONE_NEWCGROUP);

    if ns_flags == 0 {
        // No namespace requested: nothing to do.
        return 0;
    }

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return crate::arch::x86_64::syscalls::ESRCH,
    };

    // CAP_SYS_ADMIN required for every new namespace except when CLONE_NEWUSER
    // is also requested: the process gains full capabilities in the new user
    // namespace, so the other namespace creations are permitted without
    // CAP_SYS_ADMIN in the current namespace (Linux behavior).
    let create_user = (ns_flags & CLONE_NEWUSER) != 0;
    if !create_user {
        let admin_flags = ns_flags & !CLONE_NEWUSER;
        if admin_flags != 0 {
            let proc = thread.lock().process.clone(); let p = proc.lock();
            if p.namespaces.userns.owner_kuid != p.euid
                || p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0
            {
                return EPERM;
            }
            drop(p);
        }
    }

    let new_ns = {
        let proc = thread.lock().process.clone(); let p = proc.lock();
        let owner_kuid = p.euid;
        let mut ns = p.namespaces.clone();

        if (ns_flags & CLONE_NEWUSER) != 0 {
            ns.userns = crate::fs::ns::UserNamespace::new_child(owner_kuid, Some(Arc::clone(&ns.userns)));
        }
        if (ns_flags & CLONE_NEWNS) != 0 {
            ns.mntns = crate::fs::ns::MountNamespace::clone_from(&ns.mntns, Arc::clone(&ns.userns));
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
            // New cgroup ns roots at the caller's current cgroup.
            ns.cgroupns = crate::fs::ns::CgroupNamespace::for_cgroup(p.cgroup.clone());
        }
        ns
    };

    // Unsharing a mount namespace changes path resolution results, so the
    // dentry cache must be invalidated to avoid serving stale entries.
    if (ns_flags & CLONE_NEWNS) != 0 {
        crate::fs::dentry_clear();
    }

    {
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        p.namespaces = new_ns;
    }

    0
}

pub(super) fn sys_setns(fd: i32, nstype: i32) -> u64 {
    const CLONE_NEWNS: i32 = 0x0002_0000;
    const CLONE_NEWUSER: i32 = 0x1000_0000;
    const CLONE_NEWPID: i32 = 0x2000_0000;
    const CLONE_NEWNET: i32 = 0x4000_0000;

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };

    // Look up the fd and capture the current pid before dropping the process
    // lock. We need current_pid later (for pid-namespace registration) but
    // get_current_pid() locks CPUS[cpu_id], which must not be taken while
    // holding process.lock() (lock-order inversion: AGENTS.md §1).
    let (target_kind, current_pid) = {
        let proc = thread.lock().process.clone(); let p = proc.lock();
        if fd < 0 || fd as usize >= p.fd_table.len() {
            return EBADF;
        }
        let slot = match p.fd_table[fd as usize].as_ref() {
            Some(s) => s,
            None => return EBADF,
        };
        let file = slot.lock();
        let vnode = file.vnode.clone();
        drop(file);
        let kind = match &vnode {
            crate::fs::vfs::VNode::Namespace(kind) => kind.clone(),
            _ => return EINVAL,
        };
        let pid = p.pid;
        (kind, pid)
    };

    // Validate nstype matches the fd's namespace kind when nstype != 0.
    // nstype == 0 means "stay in the same type as the fd" (Linux behavior).
    if nstype != 0 {
        let expected = match &target_kind {
            crate::fs::ns::NamespaceKind::Mount(_) => CLONE_NEWNS,
            crate::fs::ns::NamespaceKind::User(_) => CLONE_NEWUSER,
            crate::fs::ns::NamespaceKind::Pid(_) => CLONE_NEWPID,
            crate::fs::ns::NamespaceKind::Net(_) => CLONE_NEWNET,
        };
        if nstype != expected {
            return EINVAL;
        }
    }

    // Permission: CAP_SYS_ADMIN in current userns, and caller must own the
    // target namespace's owning userns (Linux rule).
    {
        let proc = thread.lock().process.clone(); let p = proc.lock();
        if p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
            return EPERM;
        }
        if p.namespaces.userns.owner_kuid != p.euid {
            return EPERM;
        }
        match &target_kind {
            crate::fs::ns::NamespaceKind::Mount(mntns) => {
                if mntns.owner.owner_kuid != p.euid {
                    return EPERM;
                }
            }
            crate::fs::ns::NamespaceKind::User(userns) => {
                if userns.owner_kuid != p.euid {
                    return EPERM;
                }
            }
            crate::fs::ns::NamespaceKind::Pid(_)
            | crate::fs::ns::NamespaceKind::Net(_) => {}
        }
    }

    // Switch into the target namespace.
    {
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        match target_kind {
            crate::fs::ns::NamespaceKind::Mount(mntns) => {
                p.namespaces.mntns = mntns;
            }
            crate::fs::ns::NamespaceKind::User(userns) => {
                p.namespaces.userns = userns;
            }
            crate::fs::ns::NamespaceKind::Pid(pidns) => {
                // Register the current process's global pid in the new
                // pid namespace so pid translation works (to_local/to_global).
                pidns.register(current_pid);
                p.namespaces.pidns = pidns;
            }
            crate::fs::ns::NamespaceKind::Net(netns) => {
                p.namespaces.netns = netns;
            }
        }
    }
    // setns changes path resolution results; invalidate the dentry cache.
    crate::fs::dentry_clear();

    0
}

pub(super) fn sys_ptrace(request: i32, pid_arg: i64, addr: u64, data: u64) -> u64 {
    let me = crate::tasks::get_current_pid();

    match request {
        PTRACE_TRACEME => {
            // The tracee asks to be traced by its parent. No pid argument.
            let t = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return ESRCH,
            };
            {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                if p.tracer_pid != 0 {
                    return EPERM; // already traced
                }
                p.tracer_pid = p.ppid;
            }
            0
        }

        PTRACE_ATTACH | PTRACE_SEIZE => {
            if pid_arg <= 0 || (pid_arg as u64) == me {
                return EPERM;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            // Permission (Linux __ptrace_may_access, simplified): the
            // tracer must be an ancestor of the target, or match the
            // target's saved uid/gid pair. Without this any process
            // could attach to init and PTRACE_KILL it (the PID-1
            // delivery guard deliberately preserves pid=0 kernel
            // sends, so attach is the gate). No CAP_SYS_PTRACE exists
            // in the capability model yet — ancestor/creds only.
            {
                let permitted = {
                    let (my_euid, my_egid) = {
                        let t = crate::tasks::current_thread().expect("ptrace: no current thread");
                        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                        (p.euid, p.egid)
                    };
                    let (t_suid, t_sgid, mut cur_ppid) = {
                        let p = target.lock();
                        (p.suid, p.sgid, p.ppid)
                    };
                    let mut ok = my_euid == t_suid && my_egid == t_sgid;
                    let mut hops = 0;
                    while !ok && cur_ppid != 0 && hops < 64 {
                        hops += 1;
                        let anc = crate::tasks::PROCESS_TABLE.lock().get(&cur_ppid).cloned();
                        match anc {
                            Some(a) => {
                                let ap = a.lock();
                                if ap.pid == me {
                                    ok = true;
                                }
                                cur_ppid = ap.ppid;
                            }
                            None => break,
                        }
                    }
                    ok
                };
                if !permitted {
                    return EPERM;
                }
            }
            {
                let mut p = target.lock();
                if p.status == ProcessStatus::Zombie || p.tracer_pid != 0 {
                    return EPERM;
                }
                p.tracer_pid = me;
                if request == PTRACE_SEIZE {
                    p.ptrace_flags = data as u32;
                }
            }
            // ATTACH stops the tracee immediately (a SIGSTOP-style ptrace-stop)
            // so the tracer's waitpid(WUNTRACED) can reap it. SEIZE only arms
            // the relationship; PTRACE_INTERRUPT stops on demand.
            if request == PTRACE_ATTACH {
                ptrace_stop(&target, crate::arch::x86_64::abi::SIGSTOP);
            }
            0
        }

        PTRACE_INTERRUPT => {
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
            }
            ptrace_stop(&target, crate::arch::x86_64::abi::SIGSTOP);
            0
        }

        PTRACE_LISTEN => {
            // Listen mode (used by seccomp-bpf tracers): accepted, no-op.
            0
        }

        PTRACE_CONT | PTRACE_DETACH => {
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                if p.status == ProcessStatus::Zombie {
                    return 0;
                }
            }
            ptrace_resume(&target, data as i32, request == PTRACE_DETACH, me, false);
            0
        }

        PTRACE_KILL => {
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                if p.status == ProcessStatus::Zombie {
                    return 0;
                }
            }
            ptrace_kill(&target, me);
            0
        }

        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => {
            let cr3 = match ptrace_tracee_cr3(pid_arg, me) {
                Ok(c) => c,
                Err(e) => return e,
            };
            let mut word = [0u8; 8];
            if !crate::memory::space::read_user_mem_cr3(cr3, addr, &mut word) {
                return EIO;
            }
            if !validate_user_write_range(data, 8) {
                return EFAULT;
            }
            unsafe {
                *(data as *mut u64) = u64::from_le_bytes(word);
            }
            0
        }

        PTRACE_POKETEXT | PTRACE_POKEDATA => {
            let cr3 = match ptrace_tracee_cr3(pid_arg, me) {
                Ok(c) => c,
                Err(e) => return e,
            };
            if !crate::memory::space::write_user_mem_cr3(cr3, addr, &data.to_le_bytes()) {
                return EIO;
            }
            0
        }

        // User-area register access (offset-based) is not supported: the
        // x86-64 user_regs_struct offset map is not worth replicating when
        // GETREGS/SETREGS (or the GETREGSET iovec form) cover register access.
        PTRACE_PEEKUSR | PTRACE_POKEUSR => EIO,

        PTRACE_GETREGS => {
            let (t, sp) = match ptrace_tracee_stack(pid_arg, me) {
                Ok(x) => x,
                Err(e) => return e,
            };
            if !validate_user_write_range(data, 27 * 8) {
                return EFAULT;
            }
            let ctx = unsafe { crate::tasks::context_from_stack(sp) };
            let buf = unsafe { core::slice::from_raw_parts_mut(data as *mut u64, 27) };
            buf[0] = ctx.r15;
            buf[1] = ctx.r14;
            buf[2] = ctx.r13;
            buf[3] = ctx.r12;
            buf[4] = ctx.rbp;
            buf[5] = ctx.rbx;
            buf[6] = ctx.r11;
            buf[7] = ctx.r10;
            buf[8] = ctx.r9;
            buf[9] = ctx.r8;
            buf[10] = ctx.rax;
            buf[11] = ctx.rcx;
            buf[12] = ctx.rdx;
            buf[13] = ctx.rsi;
            buf[14] = ctx.rdi;
            buf[15] = t.lock().last_syscall_nr; // orig_rax
            buf[16] = ctx.rip;
            buf[17] = ctx.cs;
            buf[18] = ctx.rflags; // eflags
            buf[19] = ctx.rsp;
            buf[20] = ctx.ss;
            buf[21] = t.lock().fs_base; // fs_base
            buf[22] = t.lock().gs_base; // gs_base
            buf[22] = 0;         // gs_base
            buf[23] = 0;         // ds
            buf[24] = 0;         // es
            buf[25] = 0;         // fs
            buf[26] = 0;         // gs
            0
        }

        PTRACE_SETREGS => {
            if !validate_user_read_range(data, 27 * 8) {
                return EFAULT;
            }
            let (_t, sp) = match ptrace_tracee_stack(pid_arg, me) {
                Ok(x) => x,
                Err(e) => return e,
            };
            let ctx = unsafe { crate::tasks::context_from_stack(sp) };
            let buf = unsafe { core::slice::from_raw_parts(data as *const u64, 27) };
            ctx.r15 = buf[0];
            ctx.r14 = buf[1];
            ctx.r13 = buf[2];
            ctx.r12 = buf[3];
            ctx.rbp = buf[4];
            ctx.rbx = buf[5];
            ctx.r11 = buf[6];
            ctx.r10 = buf[7];
            ctx.r9 = buf[8];
            ctx.r8 = buf[9];
            ctx.rax = buf[10];
            ctx.rcx = buf[11];
            ctx.rdx = buf[12];
            ctx.rsi = buf[13];
            ctx.rdi = buf[14];
            ctx.rip = buf[16];
            ctx.rflags = buf[18];
            ctx.rsp = buf[19];
            0
        }

        PTRACE_GETREGSET | PTRACE_SETREGSET => {
            if addr != NT_PRSTATUS {
                return EINVAL;
            }
            let mut iov = [0u8; 16];
            if !validate_user_read_range(data, 16) {
                return EFAULT;
            }
            unsafe {
                iov.copy_from_slice(core::slice::from_raw_parts(data as *const u8, 16));
            }
            let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
            const REGS_SIZE: usize = 27 * 8;
            let cap = core::cmp::min(len as usize, REGS_SIZE);
            if request == PTRACE_GETREGSET {
                if !validate_user_write_range(base, cap) {
                    return EFAULT;
                }
                let (t, sp) = match ptrace_tracee_stack(pid_arg, me) {
                    Ok(x) => x,
                    Err(e) => return e,
                };
                let ctx = unsafe { crate::tasks::context_from_stack(sp) };
                let mut tmp = [0u64; 27];
                tmp[0] = ctx.r15;
                tmp[1] = ctx.r14;
                tmp[2] = ctx.r13;
                tmp[3] = ctx.r12;
                tmp[4] = ctx.rbp;
                tmp[5] = ctx.rbx;
                tmp[6] = ctx.r11;
                tmp[7] = ctx.r10;
                tmp[8] = ctx.r9;
                tmp[9] = ctx.r8;
                tmp[10] = ctx.rax;
                tmp[11] = ctx.rcx;
                tmp[12] = ctx.rdx;
                tmp[13] = ctx.rsi;
                tmp[14] = ctx.rdi;
                tmp[15] = t.lock().last_syscall_nr;
                tmp[16] = ctx.rip;
                tmp[17] = ctx.cs;
                tmp[18] = ctx.rflags;
                tmp[19] = ctx.rsp;
                tmp[20] = ctx.ss;
                tmp[21] = t.lock().fs_base;
                tmp[22] = t.lock().gs_base;
                let buf = unsafe { core::slice::from_raw_parts_mut(base as *mut u64, cap / 8) };
                buf.copy_from_slice(&tmp[..buf.len()]);
                // Report the number of bytes copied back through the iovec.
                let new_len = (cap as u64).to_le_bytes();
                if !validate_user_write_range(data + 8, 8) {
                    return EFAULT;
                }
                unsafe {
                    core::ptr::copy_nonoverlapping(new_len.as_ptr(), (data + 8) as *mut u8, 8);
                }
                0
            } else {
                if !validate_user_read_range(base, cap) {
                    return EFAULT;
                }
                let (_t, sp) = match ptrace_tracee_stack(pid_arg, me) {
                    Ok(x) => x,
                    Err(e) => return e,
                };
                let ctx = unsafe { crate::tasks::context_from_stack(sp) };
                let buf = unsafe { core::slice::from_raw_parts(base as *const u64, cap / 8) };
                if buf.len() >= 1 {
                    ctx.r15 = buf[0];
                }
                if buf.len() >= 2 {
                    ctx.r14 = buf[1];
                }
                if buf.len() >= 3 {
                    ctx.r13 = buf[2];
                }
                if buf.len() >= 4 {
                    ctx.r12 = buf[3];
                }
                if buf.len() >= 5 {
                    ctx.rbp = buf[4];
                }
                if buf.len() >= 6 {
                    ctx.rbx = buf[5];
                }
                if buf.len() >= 7 {
                    ctx.r11 = buf[6];
                }
                if buf.len() >= 8 {
                    ctx.r10 = buf[7];
                }
                if buf.len() >= 9 {
                    ctx.r9 = buf[8];
                }
                if buf.len() >= 10 {
                    ctx.r8 = buf[9];
                }
                if buf.len() >= 11 {
                    ctx.rax = buf[10];
                }
                if buf.len() >= 12 {
                    ctx.rcx = buf[11];
                }
                if buf.len() >= 13 {
                    ctx.rdx = buf[12];
                }
                if buf.len() >= 14 {
                    ctx.rsi = buf[13];
                }
                if buf.len() >= 15 {
                    ctx.rdi = buf[14];
                }
                if buf.len() >= 17 {
                    ctx.rip = buf[16];
                }
                if buf.len() >= 19 {
                    ctx.rflags = buf[18];
                }
                if buf.len() >= 20 {
                    ctx.rsp = buf[19];
                }
                0
            }
        }

        PTRACE_GETSIGINFO => {
            if pid_arg <= 0 {
                return EINVAL;
            }
            let sig = {
                let target = match ptrace_target(pid_arg as u64) {
                    Some(t) => t,
                    None => return ESRCH,
                };
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                p.ptrace_sig
            };
            if !validate_user_write_range(data, 128) {
                return EFAULT;
            }
            unsafe {
                core::ptr::write_bytes(data as *mut u8, 0, 128);
                let p = data as *mut i32;
                *p = sig; // si_signo
                *p.add(1) = 0; // si_errno
                *p.add(2) = 0; // si_code = SI_USER
            }
            0
        }

        PTRACE_SETSIGINFO => {
            if !validate_user_read_range(data, 128) {
                return EFAULT;
            }
            // Accepted but not stored: the only trace state we track is the trap
            // signal itself, which the tracer controls via CONT/DETACH.
            0
        }

        PTRACE_GETSIGMASK | PTRACE_SETSIGMASK => {
            let mut iov = [0u8; 16];
            if !validate_user_read_range(data, 16) {
                return EFAULT;
            }
            unsafe {
                iov.copy_from_slice(core::slice::from_raw_parts(data as *const u8, 16));
            }
            let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
            if len < 8 {
                return EINVAL;
            }
            if request == PTRACE_GETSIGMASK {
                let (t, _sp) = match ptrace_tracee_stack(pid_arg, me) {
                    Ok(x) => x,
                    Err(e) => return e,
                };
                if !validate_user_write_range(base, 8) {
                    return EFAULT;
                }
                unsafe {
                    *(base as *mut u64) = t.lock().sigmask;
                }
                0
            } else {
                if !validate_user_read_range(base, 8) {
                    return EFAULT;
                }
                let mask = unsafe { *(base as *const u64) };
                if pid_arg <= 0 {
                    return EINVAL;
                }
                let target = match ptrace_target(pid_arg as u64) {
                    Some(t) => t,
                    None => return ESRCH,
                };
                {
                    let p = target.lock();
                    if p.tracer_pid != me {
                        return EPERM;
                    }
                    let tp = match p.threads.values().next() {
                        Some(t) => t.clone(),
                        None => return ESRCH,
                    };
                    tp.lock().sigmask = mask;
                }
                0
            }
        }

        PTRACE_SETOPTIONS => {
            if (data as u32) & !PTRACE_O_MASK != 0 {
                return EINVAL;
            }
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            let mut p = target.lock();
            if p.tracer_pid != me {
                return EPERM;
            }
            p.ptrace_flags = data as u32;
            0
        }

        PTRACE_GETEVENTMSG => {
            if !validate_user_write_range(data, 8) {
                return EFAULT;
            }
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            let msg = {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                p.ptrace_eventmsg
            };
            // SAFETY: user range validated above; 8-byte aligned write
            // to the caller's `unsigned long`.
            unsafe {
                *(data as *mut u64) = msg;
            }
            0
        }

        PTRACE_GET_SYSCALL_INFO => {
            if !validate_user_write_range(data, 88) {
                return EFAULT;
            }
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            let th = {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                p.ptrace_thread.clone()
            };
            let Some(th) = th else { return EINVAL };
            let t = th.lock();
            // SAFETY: 88-byte user range validated above; writes are
            // the fixed struct ptrace_syscall_info layout (op@0,
            // arch@4, ip@8, sp@16, data union@24).
            unsafe {
                let base = data as *mut u8;
                core::ptr::write_bytes(base, 0, 88);
                *base = t.syscall_info_op;
                *(base.add(4) as *mut u32) = 0xC000_003E; // AUDIT_ARCH_X86_64
                *(base.add(8) as *mut u64) = t.syscall_info_rip;
                *(base.add(16) as *mut u64) = t.syscall_info_sp;
                match t.syscall_info_op {
                    1 => {
                        *(base.add(24) as *mut u64) = t.syscall_info_nr;
                        for (i, a) in t.syscall_info_args.iter().enumerate() {
                            *(base.add(32 + i * 8) as *mut u64) = *a;
                        }
                    }
                    2 => {
                        *(base.add(24) as *mut i64) = t.syscall_info_ret;
                        *(base.add(32) as *mut u8) =
                            u8::from((-4095..0).contains(&t.syscall_info_ret));
                    }
                    _ => {}
                }
            }
            // Linux returns the payload length for the op.
            match t.syscall_info_op {
                1 => 80,
                2 => 33,
                _ => 24,
            }
        }

        PTRACE_GETFPREGS | PTRACE_SETFPREGS => {
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            let th = {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                p.ptrace_thread.clone()
            };
            let Some(th) = th else { return EINVAL };
            let t = th.lock();
            if request == PTRACE_GETFPREGS {
                if !validate_user_write_range(data, 512) {
                    return EFAULT;
                }
                // SAFETY: range validated above; fpu.data is the
                // 512-byte fxsave image (FpuBuf sole field).
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        t.fpu.data.as_ptr(),
                        data as *mut u8,
                        512,
                    );
                }
                0
            } else {
                if !validate_user_read_range(data, 512) {
                    return EFAULT;
                }
                // SAFETY: range validated above; tracee is stopped
                // (snapshot exists only in ptrace-stop) so no concurrent
                // FPU save/restore can race this write; FpuBuf.data is
                // at offset 0 of the allocation.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        data as *const u8,
                        alloc::sync::Arc::as_ptr(&t.fpu) as *mut u8,
                        512,
                    );
                }
                0
            }
        }

        PTRACE_SYSCALL => {
            if pid_arg <= 0 {
                return EINVAL;
            }
            let target = match ptrace_target(pid_arg as u64) {
                Some(t) => t,
                None => return ESRCH,
            };
            {
                let p = target.lock();
                if p.tracer_pid != me {
                    return EPERM;
                }
                if p.status == ProcessStatus::Zombie {
                    return 0;
                }
            }
            // Resume; the syscall entry/exit stops in the handler
            // (syscalls/mod.rs) re-stop at the next syscall boundary.
            ptrace_resume(&target, data as i32, false, me, true);
            0
        }

        // SINGLESTEP needs a #DB/TF path DragOS does not have yet
        // (exceptions panic); EIO is the honest answer for now.
        PTRACE_SINGLESTEP => EIO,

        _ => EIO,
    }
}

const PTRACE_TRACEME: i32 = 0;
const PTRACE_PEEKTEXT: i32 = 1;
const PTRACE_PEEKDATA: i32 = 2;
const PTRACE_PEEKUSR: i32 = 3;
const PTRACE_POKETEXT: i32 = 4;
const PTRACE_POKEDATA: i32 = 5;
const PTRACE_POKEUSR: i32 = 6;
const PTRACE_CONT: i32 = 7;
const PTRACE_KILL: i32 = 8;
const PTRACE_SINGLESTEP: i32 = 9;
const PTRACE_GETREGS: i32 = 12;
const PTRACE_SETREGS: i32 = 13;
const PTRACE_ATTACH: i32 = 16;
const PTRACE_DETACH: i32 = 17;
const PTRACE_SYSCALL: i32 = 24;
const PTRACE_GETSIGINFO: i32 = 0x4202;
const PTRACE_SETSIGINFO: i32 = 0x4203;
const PTRACE_GETREGSET: i32 = 0x4204;
const PTRACE_SETREGSET: i32 = 0x4205;
const PTRACE_SEIZE: i32 = 0x4206;
const PTRACE_INTERRUPT: i32 = 0x4207;
const PTRACE_LISTEN: i32 = 0x4208;
const PTRACE_GETSIGMASK: i32 = 0x420a;
const PTRACE_SETSIGMASK: i32 = 0x420b;
const PTRACE_SETOPTIONS: i32 = 0x4200;
const PTRACE_GETEVENTMSG: i32 = 0x4201;
const PTRACE_GET_SYSCALL_INFO: i32 = 0x420e;
const PTRACE_GETFPREGS: i32 = 14;
const PTRACE_SETFPREGS: i32 = 15;
/// Valid PTRACE_O_* bits (Ferrite/Linux mask).
const PTRACE_O_MASK: u32 = 0x0030_00ff;
/// PTRACE_O_TRACESYSGOOD: syscall stops report SIGTRAP|0x80 in wait4.
const PTRACE_O_TRACESYSGOOD: u32 = 1 << 0;

const NT_PRSTATUS: u64 = 1;

/// Find a live process by pid (Arc clone; the table lock is dropped before
/// returning, per the PROCESS_TABLE → process lock ordering).
fn ptrace_target(pid: u64) -> Option<Arc<SpinLock<Process>>> {
    PROCESS_TABLE.lock().get(&pid).cloned()
}

/// Mark `target` stopped as a ptrace-stop with `sig`, then wake its tracer's
/// waitpid(WUNTRACED). No locks are held on entry or exit. The signal is also
/// queued so the tracee's next delivery boundary confirms the trap via
/// `ptrace_trap` and halts the tracee; `ptrace_trap` discards the bit there.
pub(crate) fn ptrace_stop(target: &Arc<SpinLock<Process>>, sig: i32) {
    let tracer = {
        let mut p = target.lock();
        if p.status != ProcessStatus::Stopped {
            p.status = ProcessStatus::Stopped;
            p.stopped.store(true, core::sync::atomic::Ordering::Release);
        }
        p.stop_signal = sig;
        p.ptrace_sig = sig;
        p.pending |= 1u64 << (sig - 1);
        p.sigqueue.retain(|i| i.signo != sig);
        let tracer_pid = p.tracer_pid;
        p.sigqueue.push_back(crate::tasks::SigInfo {
            signo: sig,
            code: crate::tasks::SI_USER,
            pid: tracer_pid,
            value: 0,
        });
        p.ptrace_thread = Some(crate::tasks::current_thread().expect("ptrace_stop thread"));
        p.tracer_pid
    };
    if tracer != 0 {
        crate::tasks::wake_parked_for_pid(tracer);
    }
}

/// Resume `target` from a stop (`PTRACE_CONT` / `PTRACE_DETACH`). If `sig`
/// is nonzero it is re-delivered (the consumed trap signal). `detach` clears
/// the tracer relationship.
fn ptrace_resume(
    target: &Arc<SpinLock<Process>>,
    sig: i32,
    detach: bool,
    tracer_pid: u64,
    syscall_mode: bool,
) {
    let pid = target.lock().pid;
    {
        let mut p = target.lock();
        if (1..=31).contains(&sig) {
            // Idempotent: the consumed trap signal may already be queued if
            // the tracer continues before the delivery boundary consumed it.
            p.sigqueue.retain(|i| i.signo != sig);
            p.pending |= 1u64 << (sig - 1);
            p.sigqueue.push_back(crate::tasks::SigInfo {
                signo: sig,
                code: crate::tasks::SI_USER,
                pid: tracer_pid,
                value: 0,
            });
        }
        // Synthetic event stops (FORK/VFORK/EXEC/EXIT) queue a SIGTRAP
        // via ptrace_stop that is normally consumed by ptrace_trap at the
        // tracee's next delivery boundary. The exec/fork-event parks never
        // cross a delivery boundary before the tracer continues us, so an
        // unconsumed trap bit would re-stop the tracee immediately after
        // resume (event already cleared -> spurious SIGTRAP stop). Consume
        // it here when the tracer continues with sig=0; an explicit
        // redelivery (sig != 0) takes the queue path above instead.
        if sig == 0
            && p.ptrace_event != 0
            && p.ptrace_sig == crate::arch::x86_64::abi::SIGTRAP
        {
            p.pending &= !(1u64 << (crate::arch::x86_64::abi::SIGTRAP - 1));
            p.sigqueue.retain(|i| i.signo != crate::arch::x86_64::abi::SIGTRAP);
        }
        p.ptrace_thread = None;
        p.status = ProcessStatus::Running;
        p.stopped.store(false, core::sync::atomic::Ordering::Release);
        p.stop_signal = 0;
        p.ptrace_sig = 0;
        p.ptrace_event = 0;
        p.ptrace_syscall_stop = false;
        p.ptrace_syscall_mode = syscall_mode;
        if detach {
            p.tracer_pid = 0;
        }
    }
    crate::tasks::wake_sleep_waiters_for_pid(pid);
    crate::tasks::wake_blocked_for_pid(pid);
    crate::tasks::wake_parked_for_pid(pid);
}

/// Kill a tracee (`PTRACE_KILL`): SIGKILL is always fatal, so queue it and
/// force the process runnable so the scheduler reaches the fatal-signal check.
fn ptrace_kill(target: &Arc<SpinLock<Process>>, tracer_pid: u64) {
    let pid = target.lock().pid;
    {
        let mut p = target.lock();
        p.pending |= 1u64 << (crate::arch::x86_64::abi::SIGKILL - 1);
        p.sigqueue.push_back(crate::tasks::SigInfo {
            signo: crate::arch::x86_64::abi::SIGKILL,
            code: crate::tasks::SI_USER,
            pid: tracer_pid,
            value: 0,
        });
        p.ptrace_thread = None;
        p.status = ProcessStatus::Running;
        p.stopped.store(false, core::sync::atomic::Ordering::Release);
        p.stop_signal = 0;
        p.ptrace_sig = 0;
    }
    crate::tasks::wake_sleep_waiters_for_pid(pid);
    crate::tasks::wake_blocked_for_pid(pid);
    crate::tasks::wake_parked_for_pid(pid);
}

/// Validate `pid_arg` names a live process traced by `me`; return its cr3.
fn ptrace_tracee_cr3(pid_arg: i64, me: u64) -> Result<PhysAddr, u64> {
    if pid_arg <= 0 {
        return Err(EINVAL);
    }
    let target = match ptrace_target(pid_arg as u64) {
        Some(t) => t,
        None => return Err(ESRCH),
    };
    let p = target.lock();
    if p.tracer_pid != me {
        return Err(EPERM);
    }
    Ok(p.cr3)
}

/// Resolve a process_vm target's CR3 with Linux's PTRACE_MODE_ATTACH
/// credibility rule (simplified): caller is euid 0, shares the target's
/// real uid+gid, or is an ancestor of the target. No ptrace-attach state
/// is required (process_vm never had that requirement).
fn process_vm_target_cr3(pid: i64, me_pid: u64, me_uid: u32, me_gid: u32, me_euid: u32) -> Result<PhysAddr, u64> {
    if pid <= 0 {
        return Err(ESRCH);
    }
    let target = match crate::tasks::PROCESS_TABLE.lock().get(&(pid as u64)).cloned() {
        Some(t) => t,
        None => return Err(ESRCH),
    };
    let (cr3, allowed, mut ppid) = {
        let p = target.lock();
        if p.status == crate::tasks::ProcessStatus::Zombie {
            return Err(ESRCH);
        }
        let cred_ok = me_euid == 0 || (me_uid == p.uid && me_gid == p.gid);
        (p.cr3, cred_ok, p.ppid)
    };
    if allowed {
        return Ok(cr3);
    }
    // Ancestor walk (bounded): any ancestor == caller?
    for _ in 0..64 {
        if ppid == me_pid {
            return Ok(cr3);
        }
        if ppid == 0 || ppid == 1 && me_pid != 1 {
            // ppid 1 is init; only init itself (handled by me_pid==1 check
            // above on the first iteration if parent is 1) qualifies.
            if ppid != me_pid {
                break;
            }
        }
        let parent = match crate::tasks::PROCESS_TABLE.lock().get(&ppid).cloned() {
            Some(p) => p,
            None => break,
        };
        ppid = parent.lock().ppid;
        if ppid == 0 {
            break;
        }
    }
    if ppid == me_pid {
        return Ok(cr3);
    }
    Err(EPERM)
}

fn process_vm_access(pid: i64, lvec: u64, liovcnt: i32, rvec: u64, riovcnt: i32, write: bool) -> u64 {
    if liovcnt < 0 || riovcnt < 0 {
        return EINVAL;
    }
    if liovcnt == 0 || riovcnt == 0 {
        return 0;
    }
    if liovcnt > 1024 || riovcnt > 1024 {
        return EINVAL;
    }
    if !validate_user_read_range(lvec, liovcnt as usize * 16)
        || !validate_user_read_range(rvec, riovcnt as usize * 16)
    {
        return EFAULT;
    }
    let (me_pid, me_uid, me_gid, me_euid) = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.pid, p.uid, p.gid, p.euid)
        }
        None => return ESRCH,
    };
    let cr3 = match process_vm_target_cr3(pid, me_pid, me_uid, me_gid, me_euid) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Snapshot both iovec arrays (base,len pairs).
    let mut pairs: alloc::vec::Vec<(u64, usize, u64, usize)> = alloc::vec::Vec::new();
    let n = core::cmp::min(liovcnt, riovcnt) as usize;
    for i in 0..n {
        let lbase = unsafe { *(lvec.wrapping_add((i * 16) as u64) as *const u64) };
        let llen = unsafe { *(lvec.wrapping_add((i * 16 + 8) as u64) as *const u64) } as usize;
        let rbase = unsafe { *(rvec.wrapping_add((i * 16) as u64) as *const u64) };
        let rlen = unsafe { *(rvec.wrapping_add((i * 16 + 8) as u64) as *const u64) } as usize;
        // Directional validation: reads land in the local iovec (needs
        // writable), writes source from it (needs only readable — a
        // .rodata literal is a legitimate write source).
        let valid = if write {
            validate_user_read_range(lbase, llen)
        } else {
            validate_user_write_range(lbase, llen)
        };
        if llen > 0 && !valid {
            return EFAULT;
        }
        pairs.push((lbase, llen, rbase, rlen));
    }
    let mut total: u64 = 0;
    let mut tmp = [0u8; 4096];
    for (lbase, llen, rbase, rlen) in pairs {
        let mut amount = core::cmp::min(llen, rlen);
        let mut off: usize = 0;
        while amount > 0 {
            let chunk = core::cmp::min(amount, tmp.len());
            if write {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (lbase + off as u64) as *const u8,
                        tmp.as_mut_ptr(),
                        chunk,
                    );
                }
                if !crate::memory::space::write_user_mem_cr3(cr3, rbase + off as u64, &tmp[..chunk]) {
                    return if total == 0 { EFAULT } else { total };
                }
            } else if !crate::memory::space::read_user_mem_cr3(cr3, rbase + off as u64, &mut tmp[..chunk]) {
                return if total == 0 { EFAULT } else { total };
            } else {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        tmp.as_ptr(),
                        (lbase + off as u64) as *mut u8,
                        chunk,
                    );
                }
            }
            off += chunk;
            amount -= chunk;
            total += chunk as u64;
        }
    }
    total
}

pub(super) fn sys_process_vm_readv(pid: i64, lvec: u64, liovcnt: i32, rvec: u64, riovcnt: i32, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    process_vm_access(pid, lvec, liovcnt, rvec, riovcnt, false)
}

pub(super) fn sys_process_vm_writev(pid: i64, lvec: u64, liovcnt: i32, rvec: u64, riovcnt: i32, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    process_vm_access(pid, lvec, liovcnt, rvec, riovcnt, true)
}

/// Validate `pid_arg` names a process traced by `me` and currently stopped;
/// return its first thread and kernel-stack frame pointer.
fn ptrace_tracee_stack(pid_arg: i64, me: u64) -> Result<(crate::tasks::ThreadHandle, u64), u64> {
    if pid_arg <= 0 {
        return Err(EINVAL);
    }
    let target = match ptrace_target(pid_arg as u64) {
        Some(t) => t,
        None => return Err(ESRCH),
    };
    let t = {
        let p = target.lock();
        if p.tracer_pid != me {
            return Err(EPERM);
        }
        if p.status != ProcessStatus::Stopped {
            return Err(ESRCH);
        }
        if let Some(pt) = &p.ptrace_thread {
            let sp = pt.lock().stack_ptr;
            return Ok((pt.clone(), sp));
        }
        p.threads.values().next().cloned()
    };
    let t = match t {
        Some(t) => t,
        None => return Err(ESRCH),
    };
    let sp0 = t.lock().stack_ptr;
    if sp0 == 0 || sp0 & 7 != 0 {
        return Err(ESRCH);
    }
    let sp = t.lock().stack_ptr;
    Ok((t, sp))
}

pub(super) fn sys_sync_file_range(fd: i32, _offset: u64, _nbytes: u64, _flags: u32) -> u64 {
    // Kernel doesn't have page cache; return ENOSYS so callers fall back
    // to fsync(). Keeping ENOSYS signals "not implemented" to probing code.
    let _ = fd;
    super::ENOSYS
}

/// `capget(cap_header, cap_data)` — get the capabilities of a thread.
/// bwrap calls this before dropping caps. Return success with current caps.
pub(super) fn sys_capget(header_ptr: *const u64, data_ptr: *mut u64) -> u64 {
    if header_ptr.is_null() || data_ptr.is_null() {
        return super::EFAULT;
    }
    if !validate_user_write_range(data_ptr as u64, 24) {
        return super::EFAULT;
    }
    unsafe {
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return super::ESRCH,
        };
        let proc = thread.lock().process.clone(); let p = proc.lock();
        // Linux cap v3 ABI: struct __user_cap_data_struct data[2], six u32 in
        // order [eff0, perm0, inh0, eff1, perm1, inh1] where [0] holds bits
        // 0..31 and [1] bits 32..63. Write that layout so libcap reads real
        // values instead of misaligned words.
        let eff = p.cap_effective;
        let perm = p.cap_permitted;
        let inh = p.cap_inheritable;
        let d = data_ptr as *mut u32;
        core::ptr::write_volatile(d, (eff & 0xFFFF_FFFF) as u32);         // data[0].effective
        core::ptr::write_volatile(d.add(1), (perm & 0xFFFF_FFFF) as u32);  // data[0].permitted
        core::ptr::write_volatile(d.add(2), (inh & 0xFFFF_FFFF) as u32);   // data[0].inheritable
        core::ptr::write_volatile(d.add(3), ((eff as u64) >> 32) as u32);  // data[1].effective
        core::ptr::write_volatile(d.add(4), ((perm as u64) >> 32) as u32); // data[1].permitted
        core::ptr::write_volatile(d.add(5), ((inh as u64) >> 32) as u32);  // data[1].inheritable
        drop(p);
        0
    }
}
