use super::*;
use alloc::sync::Arc;

/// `getrandom(buf, buflen, flags)`. `GRND_NONBLOCK`/`GRND_RANDOM` are accepted
/// but ignored (we never block). Any other flag bits → `EINVAL`.
pub(super) fn sys_getrandom(buf_ptr: u64, buflen: usize, flags: u32) -> u64 {
    const GRND_NONBLOCK: u32 = 0x1;
    const GRND_RANDOM: u32 = 0x2;
    // GRND_INSECURE (0x4, Linux 5.6+): never block, may return non-crypto
    // randomness. Our fill never blocks, so accepting it is exact; rejecting
    // it turned Firefox's fast-randomness call into EINVAL.
    const GRND_INSECURE: u32 = 0x4;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0 {
        return EINVAL;
    }
    if buflen == 0 {
        return 0;
    }
    if !validate_user_write_range(buf_ptr, buflen) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, buflen) };
    // arch-seam: ChaCha20 CSPRNG buffer fill; Arch::random_seed() only yields a single u64 seed.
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
        let (swap_total, swap_free) = crate::memory::swap::stats();
        *dst.add(8) = (swap_total * page_size) as i64; // totalswap
        *dst.add(9) = (swap_free * page_size) as i64;  // freeswap
        // struct sysinfo layout (linux/sysinfo.h, x86_64): uptime 0,
        // loads 8..32, totalram 32, freeram 40, sharedram 48, bufferram 56,
        // totalswap 64, freeswap 72, procs 80 (u16), pad 82, totalhigh 88,
        // freehigh 96, mem_unit 104 (u32), padding to 112.
        // mem_unit at 96 instead of 104 silently zeroed glibc's view of it
        // (glibc reads the u32 at 104, which stayed 0), so
        // sysconf(_SC_PHYS_PAGES) returned totalram * 0 = 0 and Chromium
        // divided by zero computing its available-memory percentage.
        let procs_ptr = info_ptr.add(80) as *mut u16;
        *procs_ptr = procs_count;
        let mem_unit_ptr = info_ptr.add(104) as *mut u32;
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

// ---------------------------------------------------------------------------
// membarrier (324) -- Linux v6.12 kernel/sched/membarrier.c semantics
// ---------------------------------------------------------------------------
//
// Command values are BIT VALUES from <linux/membarrier.h>, not sequential
// numbers: MEMBARRIER_CMD_PRIVATE_EXPEDITED is (1 << 3) = 8. Treating them as
// 1..6 made the real private-expedited command fall through to EINVAL while
// QUERY advertised it as supported (and the register command collided with
// the barrier command of the same sequential number).
const MEMBARRIER_CMD_QUERY: i32 = 0;
const MEMBARRIER_CMD_GLOBAL: i32 = 1 << 0;
const MEMBARRIER_CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
const MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 5;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE: i32 = 1 << 6;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ: i32 = 1 << 7;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ: i32 = 1 << 8;
const MEMBARRIER_CMD_GET_REGISTRATIONS: i32 = 1 << 9;
const MEMBARRIER_CMD_FLAG_CPU: u32 = 1 << 0;

// Per-address-space registration bits (Linux mm->membarrier_state).
const MB_STATE_GLOBAL_EXPEDITED: u32 = 1 << 0;
const MB_STATE_PRIVATE_EXPEDITED: u32 = 1 << 1;
const MB_STATE_PRIVATE_EXPEDITED_SYNC_CORE: u32 = 1 << 2;

// What MEMBARRIER_CMD_QUERY advertises. RSEQ is absent: rseq(334) is ENOSYS
// here -- the CONFIG_RSEQ=n analogue -- and Linux does not advertise (nor
// accept) its commands in that configuration.
const MEMBARRIER_SUPPORTED: i32 = MEMBARRIER_CMD_GLOBAL
    | MEMBARRIER_CMD_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE
    | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE
    | MEMBARRIER_CMD_GET_REGISTRATIONS;

/// Bounded per-address-space registration table: the stand-in for Linux's
/// `mm->membarrier_state` (a field cannot be added to `Process` from this
/// file). Keyed by (pid, cr3): exec installs a new cr3, so registrations
/// reset like Linux's membarrier_exec_mmap; entries are evicted oldest-first
/// and a recycled key can only ever grant a no-op barrier permission.
static MB_REGISTRATIONS: crate::sync::spinlock::SpinLock<alloc::vec::Vec<(u64, u64, u32)>> =
    crate::sync::spinlock::SpinLock::named("MB_REGISTRATIONS", alloc::vec::Vec::new());
const MB_REGISTRATIONS_MAX: usize = 64;

fn mb_key() -> (u64, u64) {
    match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone();
            let p = proc_tmp.lock();
            (p.pid, p.cr3.0)
        }
        None => (0, 0),
    }
}

fn mb_state(key: (u64, u64)) -> u32 {
    MB_REGISTRATIONS
        .lock()
        .iter()
        .find(|e| e.0 == key.0 && e.1 == key.1)
        .map(|e| e.2)
        .unwrap_or(0)
}

fn mb_register(key: (u64, u64), bit: u32) {
    let mut reg = MB_REGISTRATIONS.lock();
    if let Some(e) = reg.iter_mut().find(|e| e.0 == key.0 && e.1 == key.1) {
        e.2 |= bit;
        return;
    }
    if reg.len() >= MB_REGISTRATIONS_MAX {
        reg.remove(0);
    }
    reg.push((key.0, key.1, bit));
}

/// `membarrier(cmd, flags, cpu_id)`: memory barrier for multithreaded programs.
///
/// x86-64 is TSO: the barrier commands need no extra fence (the syscall
/// boundary orders the caller, stores are not reordered with stores, loads are
/// not reordered with loads, and stores are not reordered with earlier loads).
/// What matters for the ABI is the command/flag/registration shape, which
/// follows Linux exactly:
///   - flags must be 0 except for MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ, the
///     only command that accepts MEMBARRIER_CMD_FLAG_CPU (cpu_id then selects
///     the CPU); everything else is EINVAL.
///   - the private expedited commands require their REGISTER_* command to
///     have run first on this address space, else EPERM.
///   - RSEQ commands are EINVAL (no rseq), and QUERY does not advertise them.
///   - unknown commands are EINVAL.
pub(super) fn sys_membarrier(cmd: i32, flags: u32) -> u64 {
    if cmd == MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ {
        if flags != 0 && flags != MEMBARRIER_CMD_FLAG_CPU {
            return EINVAL;
        }
    } else if flags != 0 {
        return EINVAL;
    }
    // cpu_id (arg3) is only read for PRIVATE_EXPEDITED_RSEQ with FLAG_CPU, and
    // that command is EINVAL below, so cpu_id never changes the result. The
    // dispatcher (mod.rs:1388) does not forward arg3 yet; if it is wired up,
    // Linux treats an offline/out-of-range cpu_id as "nothing to do" (0).

    let key = mb_key();
    let state = mb_state(key);
    match cmd {
        MEMBARRIER_CMD_QUERY => MEMBARRIER_SUPPORTED as u64,
        // MEMBARRIER_CMD_GLOBAL is incompatible with nohz_full in Linux; no
        // nohz_full mode exists here.
        MEMBARRIER_CMD_GLOBAL | MEMBARRIER_CMD_GLOBAL_EXPEDITED => 0,
        MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED => {
            mb_register(key, MB_STATE_GLOBAL_EXPEDITED);
            0
        }
        MEMBARRIER_CMD_PRIVATE_EXPEDITED => {
            if state & MB_STATE_PRIVATE_EXPEDITED != 0 {
                0
            } else {
                EPERM
            }
        }
        MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED => {
            mb_register(key, MB_STATE_PRIVATE_EXPEDITED);
            0
        }
        MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE => {
            if state & MB_STATE_PRIVATE_EXPEDITED_SYNC_CORE != 0 {
                0
            } else {
                EPERM
            }
        }
        MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE => {
            mb_register(key, MB_STATE_PRIVATE_EXPEDITED_SYNC_CORE);
            0
        }
        MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ => {
            EINVAL
        }
        MEMBARRIER_CMD_GET_REGISTRATIONS => {
            let mut mask = 0;
            if state & MB_STATE_GLOBAL_EXPEDITED != 0 {
                mask |= MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED;
            }
            if state & MB_STATE_PRIVATE_EXPEDITED != 0 {
                mask |= MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED;
            }
            if state & MB_STATE_PRIVATE_EXPEDITED_SYNC_CORE != 0 {
                mask |= MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_SYNC_CORE;
            }
            mask as u64
        }
        _ => EINVAL,
    }
}

const FUTEX_WAIT: i32 = 0;
const FUTEX_WAKE: i32 = 1;
const FUTEX_REQUEUE: i32 = 3;
const FUTEX_CMP_REQUEUE: i32 = 4;
const FUTEX_WAKE_OP: i32 = 5;
// PI ops: 6 LOCK_PI, 7 UNLOCK_PI, 8 TRYLOCK_PI and 13 LOCK_PI2 are implemented
// in `futex_lock_pi`/`futex_unlock_pi` below (owner tracking, WAITERS,
// OWNER_DIED, bounded waits -- but no priority boosting: DragOS has no
// rtmutex/pi_state machinery, see the section comment). 11 WAIT_REQUEUE_PI
// and 12 CMP_REQUEUE_PI are implemented on the same word protocol in
// `futex_wait_requeue_pi` (park on uaddr1, requeue onto uaddr2's waiter
// chain, return only owning uaddr2). Unknown ops still fall to the ENOSYS
// catch-all -- never fake success.
#[allow(dead_code)]
const FUTEX_LOCK_PI: i32 = 6;
#[allow(dead_code)]
const FUTEX_UNLOCK_PI: i32 = 7;
#[allow(dead_code)]
const FUTEX_TRYLOCK_PI: i32 = 8;
const FUTEX_WAIT_BITSET: i32 = 9;
const FUTEX_WAKE_BITSET: i32 = 10;
const FUTEX_WAIT_REQUEUE_PI: i32 = 11;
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

// TEMP-DIAG (GOAL-2 resume): the FF hang word + its noisy neighbor
// from the stage-1 run (tid6 FUTEX_WAIT uaddr=...9dc8 val=2; neighbor
// ...9e18 woken=0 x49). Wake ops on these words are logged from ANY
// caller pid so a cross-process signaler cannot hide behind the
// pid5/pid6 gates.
const FUTEX_HUNG_UADDR: u64 = 0x7000_12bf_9dc8;
const FUTEX_NEIGHBOR_UADDR: u64 = 0x7000_12bf_9e18;

fn futex_is_target(u: u64) -> bool {
    u == FUTEX_HUNG_UADDR || u == FUTEX_NEIGHBOR_UADDR
}

/// TEMP-DIAG (GOAL-2 resume): snapshot FUTEX_WAIT_QUEUE waiter tuples
/// (tid:pid/uaddr/exp/dl/priv/bs). try_lock only (queue guard held
/// while try-locking threads -- non-blocking, cannot deadlock);
/// caller context holds no locks.
fn futex_queue_snapshot(filter_uaddr: Option<u64>, filter_pid: Option<u64>) -> alloc::string::String {
    let Some(wq) = crate::tasks::FUTEX_WAIT_QUEUE.try_lock() else {
        return alloc::string::String::from("<busy>");
    };
    let mut s = alloc::string::String::new();
    for t in wq.iter() {
        let Some(g) = t.try_lock() else { continue };
        if let Some(crate::tasks::PendingBlock::Futex { uaddr, expected, deadline, pid, private, bitset }) = g.pending_block {
            if filter_uaddr.map_or(false, |u| u != uaddr) {
                continue;
            }
            if filter_pid.map_or(false, |p| p != pid) {
                continue;
            }
            s.push_str(&alloc::format!(
                "tid{}:pid{}/u{:#x}/exp{}/dl{}/priv{}/bs{:#x},",
                g.id, pid, uaddr, expected, deadline, private as u8, bitset
            ));
            if s.len() > 400 {
                break;
            }
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Priority-inheritance futexes: LOCK_PI (6), UNLOCK_PI (7), TRYLOCK_PI (8),
// LOCK_PI2 (13).
// ---------------------------------------------------------------------------
//
// The futex word is the whole state, in Linux's layout (linux/futex.h):
//   bits 0..29  owner TID            (FUTEX_TID_MASK)
//   bit 30      FUTEX_OWNER_DIED     (robust owner died; kept for userspace)
//   bit 31      FUTEX_WAITERS        (a waiter may be parked on the word)
//
// This kernel has no rtmutex and no scheduling priorities, so the blocking
// half is implemented without priority boosting:
//   - LOCK_PI acquires atomically when the word is free, detects recursion
//     (EDEADLK), sets WAITERS before parking, and retries on every wake.
//   - UNLOCK_PI verifies ownership (EPERM), hands the word over as
//     FUTEX_WAITERS (owner 0) and wakes one waiter; the woken waiter CASes
//     itself in. WAITERS is kept while waiters may exist (the word is the
//     only record that parked waiters exist) and retired when an unlock's
//     wake finds none.
//   - TRYLOCK_PI is the non-blocking form (EAGAIN == EWOULDBLOCK if owned).
//   - A waiter whose owner TID no longer exists does not sleep forever: with
//     OWNER_DIED set it takes the word over (userspace turns the preserved bit
//     into EOWNERDEAD), otherwise it returns ESRCH, like Linux.
//   - Every park is bounded: waits are chunked (PI_WAIT_CHUNK_TICKS) and the
//     caller's absolute timeout is honoured.
//
// What remains unimplemented:
//   - Actual priority inheritance/boosting: the owner's priority is not
//     raised to the top waiter's (needs scheduler support, smp.rs/sched_rq).
//     Correct wait/wake and owner tracking is what this provides.
//   - WAIT_REQUEUE_PI / CMP_REQUEUE_PI are implemented on this same word
//     protocol (`futex_wait_requeue_pi`): the waiter parks on uaddr1,
//     CMP_REQUEUE_PI moves it onto uaddr2's waiter chain (handing it the lock
//     when the word is free), and the waiter returns 0 only once it owns
//     uaddr2. Per-waiter "was I requeued" state lives in tasks/wait.rs
//     PI_REQUEUE because every wake clears pending_block.

const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
const EDEADLK: u64 = (-35i64) as u64;

/// Longest single park for a PI wait, in ticks (~1 ms each). The waiter
/// re-evaluates the word and its owner after each chunk, so an owner that
/// died without a robust-list cleanup cannot park it forever.
/// Defined in tasks/wait.rs: the PI-requeue machinery there shares it.
const PI_WAIT_CHUNK_TICKS: u64 = crate::tasks::PI_WAIT_CHUNK_TICKS;

fn ticks_now() -> u64 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

/// Is `tid` still a live thread? The futex-owner analogue of Linux
/// `find_get_task_by_vpid`: a TID that no longer exists means its owner died.
/// Snapshot PROCESS_TABLE first and lock each process alone (tasks.rs
/// `find_subreaper` discipline), so no process lock is held across the table.
fn pi_owner_alive(tid: u64) -> bool {
    // Explicit element type (same shape as tasks.rs:find_subreaper): the
    // table guard is dropped at the end of this statement, then each
    // process is locked alone.
    let snapshot: alloc::vec::Vec<
        Arc<crate::sync::spinlock::SpinLock<crate::tasks::Process>>,
    > = crate::tasks::PROCESS_TABLE
        .lock()
        .values()
        .cloned()
        .collect();
    snapshot.iter().any(|p| p.lock().threads.contains_key(&tid))
}

/// Absolute timeout of LOCK_PI/LOCK_PI2 as a tick deadline (`None` = no
/// timeout). LOCK_PI has historically used CLOCK_REALTIME; LOCK_PI2 uses
/// CLOCK_MONOTONIC unless FUTEX_CLOCK_REALTIME is set (Linux futex_setup_timer).
fn pi_timeout_deadline(futex_op: i32, cmd: i32, timeout_ptr: u64) -> Result<Option<u64>, u64> {
    if timeout_ptr == 0 {
        return Ok(None);
    }
    if !validate_user_read_range(timeout_ptr, 16) {
        return Err(super::EFAULT);
    }
    let mut tsb = [0u8; 16];
    if crate::memory::uaccess::copy_from_user(&mut tsb, timeout_ptr).is_err() {
        return Err(super::EFAULT);
    }
    let sec = i64::from_ne_bytes(tsb[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(tsb[8..16].try_into().unwrap());
    // Linux timespec64_valid: tv_sec >= 0 and tv_nsec in [0, 1e9).
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(super::EINVAL);
    }
    let target_ns = (sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64);
    let now_ticks = ticks_now();
    let now_ns = if cmd == FUTEX_LOCK_PI || (futex_op & FUTEX_CLOCK_REALTIME) != 0 {
        crate::time::realtime_nanos().max(0) as u64
    } else {
        crate::time::monotonic_nanos(now_ticks as usize) as u64
    };
    if target_ns <= now_ns {
        // Already expired: ETIMEDOUT unless the lock is acquired first.
        return Ok(Some(now_ticks));
    }
    Ok(Some(now_ticks.saturating_add(
        (target_ns - now_ns).saturating_add(999_999) / 1_000_000,
    )))
}

/// LOCK_PI / LOCK_PI2 / TRYLOCK_PI. Returns 0 when the lock was acquired,
/// EDEADLK on recursive lock, EPERM-class owner anomalies as Linux reports
/// them (ESRCH for a dead owner), EAGAIN for trylock contention, EINTR on a
/// signal, ETIMEDOUT at the caller's absolute deadline.
fn futex_lock_pi(
    uaddr: u64,
    futex_op: i32,
    cmd: i32,
    timeout_ptr: u64,
    caller_pid: u64,
    private: bool,
    trylock: bool,
) -> u64 {
    let tid = match crate::tasks::current_thread() {
        Some(t) => (t.lock().id & FUTEX_TID_MASK as u64) as u32,
        None => return super::ESRCH,
    };
    // TRYLOCK_PI never blocks, so Linux never parses its timeout.
    let deadline = if trylock {
        None
    } else {
        match pi_timeout_deadline(futex_op, cmd, timeout_ptr) {
            Ok(d) => d,
            Err(e) => return e,
        }
    };
    loop {
        let uval = match crate::memory::uaccess::read::<u32>(uaddr) {
            Ok(v) => v,
            Err(_) => return super::EFAULT,
        };
        let owner = uval & FUTEX_TID_MASK;
        if owner == tid {
            // Recursive PI lock: futex_lock_pi reports EDEADLK.
            return EDEADLK;
        }
        if owner == 0 {
            // Free (possibly with stale WAITERS and/or OWNER_DIED). Keep both
            // bits: OWNER_DIED is what userspace turns into EOWNERDEAD, and
            // WAITERS must survive because the word is the only record that
            // parked waiters exist (a later unlock has to wake them).
            let newval = (uval & (FUTEX_OWNER_DIED | FUTEX_WAITERS)) | tid;
            match crate::memory::uaccess::cmpxchg32(uaddr, uval, newval) {
                Ok(prev) if prev == uval => return 0,
                Ok(_) => continue,
                Err(_) => return super::EFAULT,
            }
        }
        // Owned by another thread.
        if !pi_owner_alive(owner as u64) {
            if uval & FUTEX_OWNER_DIED != 0 {
                // Owner died and a robust cleanup marked the word: take it
                // over but keep OWNER_DIED so userspace reports EOWNERDEAD
                // (Linux leaves the bit in the word for exactly this).
                let newval = (uval & (FUTEX_OWNER_DIED | FUTEX_WAITERS)) | tid;
                match crate::memory::uaccess::cmpxchg32(uaddr, uval, newval) {
                    Ok(prev) if prev == uval => return 0,
                    Ok(_) => continue,
                    Err(_) => return super::EFAULT,
                }
            }
            // Owner gone without a robust cleanup: Linux returns ESRCH.
            return super::ESRCH;
        }
        if trylock {
            // Linux futex_lock_pi(trylock): EWOULDBLOCK == EAGAIN.
            return super::EAGAIN;
        }
        // Publish WAITERS before parking so the owner's unlock sees us.
        let mut expected = uval;
        if uval & FUTEX_WAITERS == 0 {
            match crate::memory::uaccess::cmpxchg32(uaddr, uval, uval | FUTEX_WAITERS) {
                Ok(prev) if prev == uval => expected = uval | FUTEX_WAITERS,
                Ok(_) => continue,
                Err(_) => return super::EFAULT,
            }
        }
        let now = ticks_now();
        if let Some(dl) = deadline {
            if now >= dl {
                return super::ETIMEDOUT;
            }
        }
        // Chunk the park so a dead owner / a clock jump is re-evaluated even
        // without a wakeup; the park's expected-value recheck closes the
        // lost-wakeup window against the owner's unlock.
        let chunk_end = now.saturating_add(PI_WAIT_CHUNK_TICKS);
        let park_deadline = match deadline {
            Some(dl) => dl.min(chunk_end),
            None => chunk_end,
        };
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
            uaddr,
            expected,
            deadline: park_deadline,
            pid: caller_pid,
            private,
            bitset: FUTEX_BITSET_MATCH_ANY,
        });
        if crate::tasks::signal_ready() != 0 {
            return super::EINTR;
        }
    }
}

/// UNLOCK_PI: only the recorded owner may unlock (EPERM otherwise). With no
/// waiter the word goes to 0; with waiters it becomes FUTEX_WAITERS and one
/// waiter is woken to take the lock.
fn futex_unlock_pi(uaddr: u64, caller_pid: u64, private: bool) -> u64 {
    let tid = match crate::tasks::current_thread() {
        Some(t) => (t.lock().id & FUTEX_TID_MASK as u64) as u32,
        None => return super::ESRCH,
    };
    loop {
        let uval = match crate::memory::uaccess::read::<u32>(uaddr) {
            Ok(v) => v,
            Err(_) => return super::EFAULT,
        };
        if uval & FUTEX_TID_MASK != tid {
            // Linux futex_unlock_pi: "We release only a lock we actually own".
            return super::EPERM;
        }
        if uval & FUTEX_WAITERS == 0 {
            match crate::memory::uaccess::cmpxchg32(uaddr, uval, 0) {
                Ok(prev) if prev == uval => return 0,
                Ok(_) => continue,
                Err(_) => return super::EFAULT,
            }
        }
        // Waiters may exist: leave the word unlocked but keep WAITERS (the
        // next unlock must still wake the rest), clear OWNER_DIED (this owner
        // is alive and unlocking), then wake one waiter.
        match crate::memory::uaccess::cmpxchg32(uaddr, uval, FUTEX_WAITERS) {
            Ok(prev) if prev == uval => {
                // A waiter requeued from a condvar sits on this word's PI
                // chain and may only return to userspace holding the lock,
                // so hand off to it first. Plain/LOCK_PI waiters come next.
                let pi_woken = crate::tasks::wake_pi_requeue_waiter(uaddr, caller_pid, private);
                let woken = if pi_woken == 0 {
                    crate::tasks::wake_futex_waiters(uaddr, 1, caller_pid, private)
                } else {
                    0
                };
                if pi_woken + woken == 0 {
                    // Nobody was waiting after all: retire the WAITERS hint
                    // so the next lock can use userspace's 0 -> tid fast path
                    // (glibc only CASes from exactly 0). A thread that is
                    // parking concurrently must have observed a non-zero
                    // owner; its park re-check sees this change, retries and
                    // acquires the now-free word -- no wakeup is lost.
                    let _ = crate::memory::uaccess::cmpxchg32(uaddr, FUTEX_WAITERS, 0);
                }
                return 0;
            }
            Ok(_) => continue,
            Err(_) => return super::EFAULT,
        }
    }
}

/// FUTEX_WAIT_REQUEUE_PI: wait on `uaddr` (a plain futex) until a
/// FUTEX_CMP_REQUEUE_PI moves this waiter onto the PI futex at `uaddr2`; on
/// success the caller returns owning `uaddr2`'s lock.
///
/// Linux `futex_wait_requeue_pi` semantics:
///   - EINVAL if uaddr == uaddr2 (also for an unaligned uaddr2), EFAULT for a
///     bad uaddr2, EAGAIN if *uaddr != val;
///   - a plain wakeup before the requeue returns EWOULDBLOCK (EAGAIN),
///     ETIMEDOUT at the deadline, or EINTR (Linux ERESTARTNOINTR: DragOS has
///     no restart machinery);
///   - after the requeue the waiter blocks on the PI chain and returns 0
///     only once it owns uaddr2; a signal after the requeue is EWOULDBLOCK
///     (EAGAIN, exactly like Linux: it cannot restart a condvar wait) and a
///     timeout is ETIMEDOUT.
///
/// The waiter's durable state (was I requeued?) lives in PI_REQUEUE
/// (tasks/wait.rs), because every wake clears pending_block. Every park is
/// bounded: min(caller deadline, PI_WAIT_CHUNK_TICKS).
fn futex_wait_requeue_pi(
    uaddr: u64,
    futex_op: i32,
    val: u32,
    timeout_ptr: u64,
    uaddr2: u64,
    caller_pid: u64,
    private: bool,
) -> u64 {
    if uaddr2 & 3 != 0 {
        return EINVAL;
    }
    if uaddr2 == 0 || !validate_user_read_range(uaddr2, 4) {
        return EFAULT;
    }
    if uaddr == uaddr2 {
        return EINVAL;
    }
    let deadline = match pi_timeout_deadline(futex_op, FUTEX_WAIT_REQUEUE_PI, timeout_ptr) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let tid = match crate::tasks::current_thread() {
        Some(t) => t.lock().id,
        None => return super::ESRCH,
    };
    let my_tid = (tid as u32) & FUTEX_TID_MASK;
    // Self-deadlock: the target PI futex is already owned by this thread.
    match crate::memory::uaccess::read::<u32>(uaddr2) {
        Ok(w) if w & FUTEX_TID_MASK == my_tid => return EDEADLK,
        Ok(_) => {}
        Err(_) => return super::EFAULT,
    }
    crate::tasks::pi_requeue_register(tid, uaddr2);
    let ret = loop {
        // Already handed the uaddr2 lock?
        let w2 = match crate::memory::uaccess::read::<u32>(uaddr2) {
            Ok(v) => v,
            Err(_) => break super::EFAULT,
        };
        if w2 & FUTEX_TID_MASK == my_tid {
            break 0;
        }
        let requeued = matches!(crate::tasks::pi_requeue_state(tid), Some((u2, true)) if u2 == uaddr2);
        if requeued {
            let owner = w2 & FUTEX_TID_MASK;
            if owner == 0 {
                let newval = (w2 & (FUTEX_OWNER_DIED | FUTEX_WAITERS)) | my_tid;
                match crate::memory::uaccess::cmpxchg32(uaddr2, w2, newval) {
                    Ok(prev) if prev == w2 => break 0,
                    Ok(_) => continue,
                    Err(_) => break super::EFAULT,
                }
            }
            if !pi_owner_alive(owner as u64) {
                if w2 & FUTEX_OWNER_DIED != 0 {
                    // Robust owner death: take over but keep OWNER_DIED so
                    // userspace reports EOWNERDEAD (same as futex_lock_pi).
                    let newval = (w2 & (FUTEX_OWNER_DIED | FUTEX_WAITERS)) | my_tid;
                    match crate::memory::uaccess::cmpxchg32(uaddr2, w2, newval) {
                        Ok(prev) if prev == w2 => break 0,
                        Ok(_) => continue,
                        Err(_) => break super::EFAULT,
                    }
                }
                break super::ESRCH;
            }
        } else {
            // Still queued on uaddr1: classic wait semantics.
            let w1 = match crate::memory::uaccess::read::<u32>(uaddr) {
                Ok(v) => v,
                Err(_) => break super::EFAULT,
            };
            if w1 != val {
                // Re-read the registry: a requeue may have completed between
                // the wake and this check.
                if matches!(crate::tasks::pi_requeue_state(tid), Some((u2, true)) if u2 == uaddr2) {
                    continue;
                }
                break EAGAIN;
            }
        }
        let now = ticks_now();
        if let Some(dl) = deadline {
            if now >= dl {
                break super::ETIMEDOUT;
            }
        }
        if crate::tasks::signal_ready() != 0 {
            // Before the requeue this is an interruptible wait (EINTR; no
            // restart machinery). After it, Linux returns EWOULDBLOCK.
            break if requeued { EAGAIN } else { EINTR };
        }
        let park_deadline = match deadline {
            Some(dl) => dl.min(now.saturating_add(PI_WAIT_CHUNK_TICKS)),
            None => now.saturating_add(PI_WAIT_CHUNK_TICKS),
        };
        let (park_uaddr, expected, bitset) = if requeued {
            (uaddr2, w2, 0u32)
        } else {
            (uaddr, val, FUTEX_BITSET_MATCH_ANY)
        };
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
            uaddr: park_uaddr,
            expected,
            deadline: park_deadline,
            pid: caller_pid,
            private,
            bitset,
        });
    };
    crate::tasks::pi_requeue_unregister(tid);
    ret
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
    let caller_tid = crate::tasks::current_thread()
        .map(|t| t.lock().id)
        .unwrap_or(0);
    let cmd = futex_op & FUTEX_CMD_MASK;
    // A shared futex (no FUTEX_PRIVATE_FLAG) is backed by MAP_SHARED memory and
    // can be woken by any process; a private futex is per-process. This flag is
    // threaded into the waiter record and the wake/requeue matchers so cross-process
    // wakes match regardless of pid.
    let private = (futex_op & FUTEX_PRIVATE_FLAG) != 0;
    // Linux do_futex: CLOCK_REALTIME outside WAIT_BITSET /
    // WAIT_REQUEUE_PI / LOCK_PI2 is ENOSYS (LOCK_PI has an implicit
    // CLOCK_REALTIME timeout, see pi_timeout_deadline).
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
            // TEMP-DIAG (GOAL): futex WAIT entries (was pid6-only, no
            // tid/op/private/bitset — could not attribute spins).
            // GOAL-2 resume: pid6 gets its own budget + a waiter-tuple
            // snapshot of the queue at park time (self not yet queued;
            // the [futex-wait] line itself is this waiter's tuple).
            #[cfg(feature = "trace_syscalls")]
            if caller_pid == 6 {
                static NFW6: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFW6.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!("[futex-wait] pid={} tid={} op={:#x} cmd={} priv={} bitset={:#x} uaddr={:#x} val={} tmo={:#x} dl={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8,
                        if cmd == FUTEX_WAIT_BITSET { val3 } else { FUTEX_BITSET_MATCH_ANY },
                        uaddr as u64, val, _timeout_ptr, deadline);
                    crate::dprintln!("[futex-wait] queue(pid6) at park: [{}]",
                        futex_queue_snapshot(None, Some(6)));
                }
            } else if caller_pid == 5 {
                static NFW: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-wait] pid={} tid={} op={:#x} cmd={} priv={} bitset={:#x} uaddr={:#x} val={} tmo={:#x} dl={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8,
                        if cmd == FUTEX_WAIT_BITSET { val3 } else { FUTEX_BITSET_MATCH_ANY },
                        uaddr as u64, val, _timeout_ptr, deadline);
                }
            }
            // D3 (diag-only): dump up to 16 words of the caller's user stack
            // before parking on a futex (rate-limited to first 8 blocks).
            // Allocation-free, lock-free during print, and fault-safe (every
            // read gated by `user_pages_mapped(a, 8, false)`).
            #[cfg(feature = "diag")]
            {
                static FUTEX_STK_N: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if FUTEX_STK_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                    let user_rsp = crate::smp::with_cpu_state_ref(|s| s.user_stack);
                    let mut w = [0u64; 16];
                    let mut n = 0usize;
                    if user_rsp != 0 && (user_rsp & 7) == 0 {
                        for i in 0..16usize {
                            let Some(a) = user_rsp.checked_add((i as u64) * 8) else {
                                break;
                            };
                            if !crate::memory::space::user_pages_mapped(a, 8, false) {
                                break;
                            }
                            // SAFETY: `user_pages_mapped(a, 8, false)` verified
                            // all 8 bytes at `a` are present user-readable memory.
                            w[i] = unsafe { (a as *const u64).read_volatile() };
                            n = i + 1;
                        }
                    }
                    crate::dprintln!(
                        "[futex-stk] pid={} tid={} uaddr={:#x} rsp={:#x} n={} w0={:#x} w1={:#x} w2={:#x} w3={:#x} w4={:#x} w5={:#x} w6={:#x} w7={:#x} w8={:#x} w9={:#x} w10={:#x} w11={:#x} w12={:#x} w13={:#x} w14={:#x} w15={:#x}",
                        caller_pid, caller_tid, uaddr as u64, user_rsp, n,
                        w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7],
                        w[8], w[9], w[10], w[11], w[12], w[13], w[14], w[15]
                    );
                }
            }
            crate::tasks::record_futex_park(caller_tid, uaddr as u64, val);
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
                uaddr: uaddr as u64,
                expected: val,
                deadline,
                pid: caller_pid,
                private,
                bitset: if cmd == FUTEX_WAIT_BITSET { val3 } else { FUTEX_BITSET_MATCH_ANY },
            });
            // TEMP-DIAG (GOAL): wake cause discriminator inputs.
            #[cfg(feature = "trace_syscalls")]
            if caller_pid == 6 || caller_pid == 5 {
                static NFR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-woke] pid={} tid={} uaddr={:#x} ready={:#x} now={} dl={}",
                        caller_pid, caller_tid, uaddr as u64,
                        crate::tasks::signal_ready(),
                        crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64, deadline);
                }
            }
            // Woken: value changed (WAKE or racing store) -> success; past
            // deadline with value unchanged -> the tick sweep expired us.
            // Otherwise we were woken without a value change (cond_signal
            // seq bump is handled by userspace) or by a signal: if an
            // unmasked signal is pending, report EINTR like Linux
            // futex_wait (no SA_RESTART restart exists in DragOS), never
            // fake success. A genuine WAKE racing a pending signal may
            // EINTR instead of 0 — safe, condvar waiters re-check their
            // predicate (spurious wakeups are permitted).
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
            if crate::tasks::signal_ready() != 0 {
                return EINTR;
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
            // TEMP-DIAG (GOAL/GOAL-2): futex WAKEs incl. zero-wake
            // misses. GOAL-2: pid6 gets its own larger budget so
            // pid5's Chromium wake flood cannot exhaust the cap
            // before pid6's (sparse) wakes are recorded.
            #[cfg(feature = "trace_syscalls")]
            {
            if caller_pid == 6 {
                static NFK6: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFK6.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!("[futex-wake] pid={} tid={} op={:#x} cmd={} priv={} bitset={:#x} uaddr={:#x} nr={} woken={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8, wake_bitset,
                        uaddr as u64, count, woken);
                }
            } else if caller_pid == 5 {
                static NFK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFK.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-wake] pid={} tid={} op={:#x} cmd={} priv={} bitset={:#x} uaddr={:#x} nr={} woken={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8, wake_bitset,
                        uaddr as u64, count, woken);
                }
            }
            // GOAL-2 resume: target/neighbor word from ANY pid (a
            // cross-process signaler must not hide), and a queue
            // snapshot on pid6 zero-wakes (mismatched waiter visible).
            if futex_is_target(uaddr as u64) && caller_pid != 6 && caller_pid != 5 {
                static NFKX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFKX.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!("[futex-wake] pid={} tid={} op={:#x} cmd={} priv={} bitset={:#x} uaddr={:#x} nr={} woken={} queue=[{}]",
                        caller_pid, caller_tid, futex_op, cmd, private as u8, wake_bitset,
                        uaddr as u64, count, woken,
                        futex_queue_snapshot(Some(uaddr as u64), None));
                }
            }
            if woken == 0 && caller_pid == 6 {
                static NFKZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFKZ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-wake] pid={} tid={} ZERO uaddr={:#x} queue(uaddr)=[{}]",
                        caller_pid, caller_tid, uaddr as u64,
                        futex_queue_snapshot(Some(uaddr as u64), None));
                }
            }
            }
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
            // TEMP-DIAG (GOAL-2): requeue wakes were untraced -- a
            // signaler using CMP_REQUEUE on the hung word was invisible.
            // GOAL-2 resume: also any-pid when either word is the
            // target/neighbor; queue snapshot on pid6 total-zero.
            if caller_pid == 6 || caller_pid == 5
                || futex_is_target(uaddr as u64) || futex_is_target(_uaddr2 as u64)
            {
                static NFRQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFRQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!("[futex-requeue] pid={} tid={} op={:#x} cmd={} priv={} uaddr={:#x} uaddr2={:#x} nr_wake={} nr_requeue={} woken={} requeued={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8,
                        uaddr as u64, _uaddr2 as u64, max_wake, max_requeue, woken, requeued);
                }
            }
            if woken + requeued == 0 && caller_pid == 6 {
                static NFRQZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFRQZ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-requeue] pid={} tid={} ZERO uaddr={:#x} queue(uaddr)=[{}]",
                        caller_pid, caller_tid, uaddr as u64,
                        futex_queue_snapshot(Some(uaddr as u64), None));
                }
            }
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
            // TEMP-DIAG (GOAL-2): requeue wakes were untraced -- a
            // signaler using CMP_REQUEUE on the hung word was invisible.
            // GOAL-2 resume: also any-pid when either word is the
            // target/neighbor; queue snapshot on pid6 total-zero.
            if caller_pid == 6 || caller_pid == 5
                || futex_is_target(uaddr as u64) || futex_is_target(_uaddr2 as u64)
            {
                static NFRQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFRQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!("[futex-requeue] pid={} tid={} op={:#x} cmd={} priv={} uaddr={:#x} uaddr2={:#x} nr_wake={} nr_requeue={} woken={} requeued={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8,
                        uaddr as u64, _uaddr2 as u64, max_wake, max_requeue, woken, requeued);
                }
            }
            if woken + requeued == 0 && caller_pid == 6 {
                static NFRQZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFRQZ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-requeue] pid={} tid={} ZERO uaddr={:#x} queue(uaddr)=[{}]",
                        caller_pid, caller_tid, uaddr as u64,
                        futex_queue_snapshot(Some(uaddr as u64), None));
                }
            }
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
            let woken1 = crate::tasks::wake_futex_waiters(
                uaddr as u64,
                val as usize,
                caller_pid,
                private,
            );
            let mut woken = woken1;
            let mut woken2 = 0usize;
            if cmp_true {
                woken2 = crate::tasks::wake_futex_waiters(
                    addr2,
                    _timeout_ptr as u32 as usize,
                    caller_pid,
                    private,
                );
                woken += woken2;
            }
            // TEMP-DIAG (GOAL-2): WAKE_OP was untraced -- glibc
            // cond_signal uses FUTEX_WAKE_OP on some paths; a
            // signaler only visible here was previously invisible.
            // GOAL-2 resume: any-pid on target words + queue snapshot
            // on pid6 total-zero (either word).
            if caller_pid == 6 || caller_pid == 5
                || futex_is_target(uaddr as u64) || futex_is_target(addr2)
            {
                static NFWO: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFWO.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!("[futex-wakeop] pid={} tid={} op={:#x} cmd={} priv={} uaddr={:#x} nr={} uaddr2={:#x} nr2={} cmp={} old2={} woken1={} woken2={}",
                        caller_pid, caller_tid, futex_op, cmd, private as u8,
                        uaddr as u64, val, addr2, _timeout_ptr as u32, cmp_true as u8,
                        oldval, woken1, woken2);
                }
            }
            if woken == 0 && caller_pid == 6 {
                static NFWOZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NFWOZ.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                    crate::dprintln!("[futex-wakeop] pid={} tid={} ZERO uaddr={:#x} queue(uaddr)=[{}] queue(addr2)=[{}]",
                        caller_pid, caller_tid, uaddr as u64,
                        futex_queue_snapshot(Some(uaddr as u64), None),
                        futex_queue_snapshot(Some(addr2), None));
                }
            }
            woken as u64
        }
        // PI futexes: LOCK_PI/UNLOCK_PI/TRYLOCK_PI/LOCK_PI2 and the
        // condvar pair WAIT_REQUEUE_PI/CMP_REQUEUE_PI are implemented
        // above (non-boosting; see the section comment).
        FUTEX_LOCK_PI | FUTEX_LOCK_PI2 => {
            futex_lock_pi(uaddr as u64, futex_op, cmd, _timeout_ptr, caller_pid, private, false)
        }
        FUTEX_TRYLOCK_PI => {
            futex_lock_pi(uaddr as u64, futex_op, cmd, _timeout_ptr, caller_pid, private, true)
        }
        FUTEX_UNLOCK_PI => futex_unlock_pi(uaddr as u64, caller_pid, private),
        // WAIT_REQUEUE_PI pairs with CMP_REQUEUE_PI: park on uaddr1, get moved
        // onto uaddr2's PI chain, return holding uaddr2. `do_futex` forces
        // val3 = MATCH_ANY for the wait half, so the bitset argument is not
        // read here (Linux does the same).
        FUTEX_WAIT_REQUEUE_PI => futex_wait_requeue_pi(
            uaddr as u64,
            futex_op,
            val,
            _timeout_ptr,
            _uaddr2 as u64,
            caller_pid,
            private,
        ),
        FUTEX_CMP_REQUEUE_PI => {
            // Linux futex_requeue(requeue_pi = 1): nr_wake must be 1 (all
            // requeue_pi users -- condvar signal/broadcast -- pass 1), the
            // nr_requeue count is the 4th argument, and val3 is the expected
            // value of uaddr1.
            if val != 1 {
                return EINVAL;
            }
            if (_timeout_ptr as u32 as i32) < 0 {
                return EINVAL;
            }
            if uaddr as u64 == _uaddr2 as u64 {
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
            match crate::tasks::requeue_pi_futex_waiters(
                uaddr as u64,
                _uaddr2 as u64,
                _timeout_ptr as u32 as usize,
                caller_pid,
                private,
            ) {
                Ok((woken, requeued)) => (woken + requeued) as u64,
                Err(e) => e,
            }
        }
        _ => ENOSYS,
    }
}

// ---------------------------------------------------------------------------
// Split futex API: futex_wake (454), futex_wait (455), futex_requeue (456)
// ---------------------------------------------------------------------------
//
// The futex2 interface merged in Linux 6.7. Signatures from
// kernel/futex/syscalls.c:
//   futex_wake(void *uaddr, unsigned long mask, int nr_wake, unsigned int flags)
//   futex_wait(void *uaddr, unsigned long val, unsigned long mask,
//              unsigned int flags, struct timespec *timeout, clockid_t clockid)
//   futex_requeue(void *uaddr1, void *uaddr2, int nr_wake, int nr_requeue,
//                 int cmpval, unsigned int flags)
// `flags` carries FUTEX2_SIZE_* (bits 0-1), FUTEX2_NUMA (0x04), FUTEX2_MPOL
// (0x08) and FUTEX2_PRIVATE (0x80). Only 32-bit words exist here (the same
// restriction the 202 implementation has), and no NUMA/MPOL futexes.

const FUTEX2_SIZE_MASK: u32 = 0x03;
const FUTEX2_SIZE_U32: u32 = 0x02;
const FUTEX2_NUMA: u32 = 0x04;
const FUTEX2_MPOL: u32 = 0x08;
const FUTEX2_PRIVATE: u32 = 0x80;
const FUTEX2_VALID_MASK: u32 =
    FUTEX2_SIZE_MASK | FUTEX2_NUMA | FUTEX2_MPOL | FUTEX2_PRIVATE;

/// Common flag validation: valid bits, exactly the 32-bit size, no
/// NUMA/MPOL words. Returns the 202 private-flag bit on success.
fn futex2_flags(flags: u32) -> Result<i32, u64> {
    if flags & !FUTEX2_VALID_MASK != 0 {
        return Err(EINVAL);
    }
    if flags & FUTEX2_SIZE_MASK != FUTEX2_SIZE_U32 {
        return Err(EINVAL);
    }
    if flags & (FUTEX2_NUMA | FUTEX2_MPOL) != 0 {
        return Err(EINVAL);
    }
    Ok(if flags & FUTEX2_PRIVATE != 0 {
        FUTEX_PRIVATE_FLAG
    } else {
        0
    })
}

/// futex_wake(2) (454): wake up to `nr_wake` waiters whose bitset intersects
/// `mask`. Linux futex_wake rejects a zero bitset with EINVAL.
pub(super) fn sys_futex_wake(uaddr: u64, mask: u64, nr_wake: i32, flags: u32) -> u64 {
    let private = match futex2_flags(flags) {
        Ok(p) => p,
        Err(e) => return e,
    };
    sys_futex(
        uaddr as *mut u32,
        FUTEX_WAKE_BITSET | private,
        nr_wake as u32,
        0,
        core::ptr::null_mut(),
        mask as u32,
    )
}

/// futex_wait(2) (455): wait while `*uaddr == val`, waking only for bitset
/// `mask`. The timeout is RELATIVE, interpreted on `clockid` (CLOCK_MONOTONIC
/// or CLOCK_REALTIME -- validated only when a timeout is supplied, like
/// futex_waitv above). This body mirrors the FUTEX_WAIT_BITSET arm of
/// `sys_futex` so the relative realtime form can be supported (202's
/// relative WAIT cannot carry a clock, and its WAIT_BITSET timeout is
/// absolute on a user pointer we cannot synthesize).
///
/// Documented divergence: CLOCK_REALTIME timeouts are honoured as a
/// duration on the monotonic tick clock; a wall-clock jump during the wait
/// is not re-evaluated the way Linux's hrtimer-on-realtime would.
pub(super) fn sys_futex_wait(
    uaddr: u64,
    val: u64,
    mask: u64,
    flags: u32,
    timeout_ptr: u64,
    clockid: i32,
) -> u64 {
    let private = match futex2_flags(flags) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let bitset = mask as u32;
    if bitset == 0 {
        return EINVAL;
    }
    if uaddr & 3 != 0 {
        return EINVAL;
    }
    if !validate_user_read_range(uaddr, 4) {
        return EFAULT;
    }
    let caller_pid = match crate::tasks::current_thread() {
        Some(t) => crate::tasks::thread_process(&t).lock().pid,
        None => return ESRCH,
    };
    let expected = val as u32;
    let deadline = if timeout_ptr != 0 {
        if clockid != 0 && clockid != 1 {
            return EINVAL;
        }
        if !validate_user_read_range(timeout_ptr, 16) {
            return EFAULT;
        }
        let mut tsb = [0u8; 16];
        if crate::memory::uaccess::copy_from_user(&mut tsb, timeout_ptr).is_err() {
            return EFAULT;
        }
        let sec = i64::from_ne_bytes(tsb[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(tsb[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        let rel_ns = (sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec as u64);
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        now.saturating_add(rel_ns.saturating_add(999_999) / 1_000_000)
    } else {
        u64::MAX
    };
    match crate::memory::uaccess::read::<u32>(uaddr) {
        Ok(v) if v == expected => {}
        Ok(_) => return EAGAIN,
        Err(_) => return EFAULT,
    }
    let private = private != 0;
    crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
        uaddr,
        expected,
        deadline,
        pid: caller_pid,
        private,
        bitset,
    });
    let cv = match crate::memory::uaccess::read::<u32>(uaddr) {
        Ok(v) => v,
        Err(_) => return EFAULT,
    };
    if cv != expected {
        return 0;
    }
    let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    if now >= deadline {
        return ETIMEDOUT;
    }
    if crate::tasks::signal_ready() != 0 {
        return EINTR;
    }
    0
}

/// futex_requeue(2) (456): wake `nr_wake` waiters on uaddr1 and move
/// `nr_requeue` more onto uaddr2. A non-zero `cmpval` makes it the
/// compare-and-requeue form (EAGAIN unless `*uaddr1 == cmpval`), exactly the
/// FUTEX_CMP_REQUEUE vs FUTEX_REQUEUE split of the 202 interface.
pub(super) fn sys_futex_requeue(
    uaddr1: u64,
    uaddr2: u64,
    nr_wake: i32,
    nr_requeue: i32,
    cmpval: i32,
    flags: u32,
) -> u64 {
    let private = match futex2_flags(flags) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let op = if cmpval != 0 {
        FUTEX_CMP_REQUEUE
    } else {
        FUTEX_REQUEUE
    };
    sys_futex(
        uaddr1 as *mut u32,
        op | private,
        nr_wake as u32,
        nr_requeue as u32 as u64,
        uaddr2 as *mut u32,
        cmpval as u32,
    )
}

/// `struct futex_waitv` (linux/futex.h): 24 bytes, `val` FIRST.
/// Field order is ABI: a probe or kernel that declares `uaddr` first reads
/// the value as a pointer and silently validates the wrong thing.
#[repr(C)]
#[derive(Clone, Copy)]
struct FutexWaitv {
    val: u64,
    uaddr: u64,
    flags: u32,
    __reserved: u32,
}

/// futex_waitv(2) (nr 449): wait on up to FUTEX_WAITV_MAX (128) futex words,
/// returning the index of a woken one. Linux semantics implemented here:
///   - syscall `flags` must be 0 (EINVAL); per-entry flags carry size/private;
///   - 1..=128 entries, non-null array (EINVAL);
///   - each entry: __reserved == 0 and no unknown flags (EINVAL), exactly the
///     32-bit size flag (EINVAL otherwise -- no 8/16/64-bit or NUMA words),
///     val must fit in 32 bits, uaddr 4-byte aligned and readable;
///   - timeout, when non-NULL, is an ABSOLUTE deadline on `clockid`
///     (CLOCK_MONOTONIC or CLOCK_REALTIME; any other clock or a malformed
///     timespec is EINVAL). Linux futex2_setup_timeout uses
///     FUTEX_WAIT_BITSET semantics, i.e. absolute, not relative;
///   - any *uaddr != val fails the whole call with EAGAIN;
///   - the returned index is the last woken futex
///     (futex_unqueue_multiple).
///
/// The wait itself parks on FUTEX_WAIT_QUEUE as PendingBlock::Futex with the
/// bitset-0 marker and a WAITV_SETS registry entry (tasks/wait.rs), so a
/// wake on ANY of the words finds it. Every park is bounded by the caller's
/// absolute deadline (or the PI-style chunk when none was given).
pub(super) fn sys_futex_waitv(
    waiters_ptr: u64,
    nr_futexes: u32,
    flags: u32,
    timeout_ptr: u64,
    clockid: i32,
) -> u64 {
    const FUTEX_WAITV_MAX: u32 = 128;
    const FUTEX2_SIZE_MASK: u32 = 0x3;
    const FUTEX2_SIZE_U32: u32 = 0x2;
    const FUTEX2_PRIVATE: u32 = 0x80;
    if flags != 0 {
        return EINVAL;
    }
    if nr_futexes == 0 || nr_futexes > FUTEX_WAITV_MAX || waiters_ptr == 0 {
        return EINVAL;
    }
    let (tid, caller_pid) = match crate::tasks::current_thread() {
        Some(t) => {
            let tid = t.lock().id;
            let pid = crate::tasks::thread_process(&t).lock().pid;
            (tid, pid)
        }
        None => return ESRCH,
    };
    // Timeout is an absolute deadline in the clockid domain; the clock is
    // only validated when a timeout is supplied (Linux futex2_setup_timeout).
    let deadline = if timeout_ptr != 0 {
        if clockid != 0 && clockid != 1 {
            // CLOCK_REALTIME / CLOCK_MONOTONIC only.
            return EINVAL;
        }
        if !validate_user_read_range(timeout_ptr, 16) {
            return EFAULT;
        }
        let mut tsb = [0u8; 16];
        if crate::memory::uaccess::copy_from_user(&mut tsb, timeout_ptr).is_err() {
            return EFAULT;
        }
        let sec = i64::from_ne_bytes(tsb[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(tsb[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        let target_ns = (sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec as u64);
        let now_ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        let now_ns = if clockid == 0 {
            crate::time::realtime_nanos().max(0) as u64
        } else {
            crate::time::monotonic_nanos(now_ticks as usize) as u64
        };
        if target_ns <= now_ns {
            now_ticks
        } else {
            now_ticks.saturating_add((target_ns - now_ns).saturating_add(999_999) / 1_000_000)
        }
    } else {
        u64::MAX
    };
    // Copy in + validate every waiter, in order (Linux futex_parse_waitv).
    let mut entries: Vec<(u64, u32, bool)> = Vec::with_capacity(nr_futexes as usize);
    for i in 0..nr_futexes as u64 {
        let mut raw = [0u8; 24];
        if crate::memory::uaccess::copy_from_user(&mut raw, waiters_ptr.saturating_add(i * 24))
            .is_err()
        {
            return EFAULT;
        }
        let entry = FutexWaitv {
            val: u64::from_ne_bytes(raw[0..8].try_into().unwrap()),
            uaddr: u64::from_ne_bytes(raw[8..16].try_into().unwrap()),
            flags: u32::from_ne_bytes(raw[16..20].try_into().unwrap()),
            __reserved: u32::from_ne_bytes(raw[20..24].try_into().unwrap()),
        };
        if entry.__reserved != 0 || entry.flags & !(FUTEX2_SIZE_MASK | FUTEX2_PRIVATE) != 0 {
            return EINVAL;
        }
        if entry.flags & FUTEX2_SIZE_MASK != FUTEX2_SIZE_U32 {
            // Exactly one size flag; only 32-bit words exist here.
            return EINVAL;
        }
        if entry.val > u32::MAX as u64 {
            return EINVAL;
        }
        if entry.uaddr & 3 != 0 {
            return EINVAL;
        }
        if !validate_user_read_range(entry.uaddr, 4) {
            return EFAULT;
        }
        entries.push((entry.uaddr, entry.val as u32, entry.flags & FUTEX2_PRIVATE != 0));
    }
    let private = entries[0].2;
    loop {
        // Linux futex_wait_multiple_setup: every word must still hold its
        // expected value, checked in order; any mismatch is EAGAIN.
        for (uaddr, val, _) in &entries {
            match crate::memory::uaccess::read::<u32>(*uaddr) {
                Ok(v) if v == *val => {}
                Ok(_) => return EAGAIN,
                Err(_) => return EFAULT,
            }
        }
        crate::tasks::waitv_register(tid, caller_pid, entries.iter().map(|e| e.0).collect());
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Futex {
            uaddr: entries[0].0,
            expected: entries[0].1,
            deadline,
            pid: caller_pid,
            private,
            bitset: 0,
        });
        let woken = crate::tasks::waitv_unregister(tid);
        if woken != 0 {
            if let Some(i) = entries.iter().position(|e| e.0 == woken) {
                return i as u64;
            }
        }
        // No recorded wake: the park arm may have resumed us on entry 0's
        // value change, or this was a timeout/signal/spurious wake. Return
        // the last word whose value changed (Linux returns the last unqueued
        // futex index), else honour the deadline and signals.
        let mut last = None;
        for (i, (uaddr, val, _)) in entries.iter().enumerate() {
            match crate::memory::uaccess::read::<u32>(*uaddr) {
                Ok(v) => {
                    if v != *val {
                        last = Some(i);
                    }
                }
                Err(_) => return EFAULT,
            }
        }
        if let Some(i) = last {
            return i as u64;
        }
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        if now >= deadline {
            return ETIMEDOUT;
        }
        if crate::tasks::signal_ready() != 0 {
            return EINTR;
        }
    }
}


pub(super) fn sys_prctl(option: i32, arg2: u64, arg3: u64, _arg4: u64, _arg5: u64) -> u64 {
    const PR_SET_NAME: i32 = 15;
    const PR_GET_NAME: i32 = 16;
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
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let mut name = [0u8; 16];
            let mut i = 0;
            while i < 15 {
                let b = unsafe { core::ptr::read((arg2 + i as u64) as *const u8) };
                if b == 0 { break; }
                name[i] = b;
                i += 1;
            }
            thread.lock().name = name;
            crate::tasks::set_current_thread(Some(thread));
            return 0;
        }
        PR_GET_NAME => {
            // PR_GET_NAME
            if !validate_user_write_range(arg2, 16) {
                return super::EFAULT;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let name = thread.lock().name;
            crate::tasks::set_current_thread(Some(thread));
            unsafe {
                core::ptr::copy_nonoverlapping(name.as_ptr(), arg2 as *mut u8, 16);
            }
            return 0;
        }
        PR_SET_SECCOMP => {
            // SECCOMP_MODE_STRICT=1 (legacy) and SECCOMP_MODE_FILTER=2
            // (the modern prctl interface taking a sock_fprog in arg3).
            if arg2 != 1 && arg2 != 2 {
                return super::EINVAL;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            if arg3 == 0 {
                return super::EFAULT;
            }
            if !validate_user_read_range(arg3, core::mem::size_of::<crate::syscalls::seccomp::SockFprog>()) {
                return super::EFAULT;
            }
            if !seccomp_install_permitted(&thread) {
                return super::EACCES;
            }
            unsafe {
                let prog = &*(arg3 as *const crate::syscalls::seccomp::SockFprog);
                if !validate_user_read_range(
                    prog.filter as u64,
                    prog.len as usize * core::mem::size_of::<crate::syscalls::seccomp::SockFilter>(),
                ) {
                    return super::EFAULT;
                }
                let filter =
                    match crate::syscalls::seccomp::SeccompFilter::install(prog, None) {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                // Linux scopes PR_SET_SECCOMP to the calling thread.
                let dbg_rip = crate::smp::with_cpu_state_ref(|st| st.user_rip);
                let dbg_tid = thread.lock().id;
                crate::dprintln!("[seccomp-install] prctl pid={} tid={} rip={:#x}", crate::tasks::get_current_pid(), dbg_tid, dbg_rip);
                thread.lock().seccomp.push(alloc::sync::Arc::new(filter));
                return 0;
            }
        }
        PR_GET_SECCOMP => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            // Linux returns the seccomp MODE (0 disabled, 1 strict,
            // 2 filter), not the filter count.
            let n = thread.lock().seccomp.len();
            return if n == 0 { 0 } else { 2 };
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
            let cap_idx = arg2 as u32;
            if cap_idx >= 64 {
                return super::EINVAL;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc = thread.lock().process.clone();
            let p = proc.lock();
            let has = match crate::fs::perm::linux_cap_to_dragos(cap_idx) {
                Some(bit) => p.cap_bounding & bit != 0,
                None => false,
            };
            drop(p);
            return if has { 1 } else { 0 };
        }
        PR_CAPBSET_DROP => {
            let cap_idx = arg2 as u32;
            if cap_idx >= 64 {
                return super::EINVAL;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc = thread.lock().process.clone();
            let mut p = proc.lock();
            if p.cap_effective & crate::fs::perm::CAP_SETPCAP == 0 {
                drop(p);
                return super::EPERM;
            }
            // Drop from the bounding set only (never from effective): matches
            // Linux so callers like bwrap can drop bounding caps before exec
            // while retaining CAP_SYS_ADMIN until capset.
            if let Some(bit) = crate::fs::perm::linux_cap_to_dragos(cap_idx) {
                p.cap_bounding &= !bit;
            }
            drop(p);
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
    use crate::syscalls::seccomp as sc;
    const SECCOMP_SET_MODE_STRICT: i32 = 0;
    const SECCOMP_SET_MODE_FILTER: i32 = 1;

    match op {
        SECCOMP_SET_MODE_STRICT => {
            // Install Linux x86_64 strict-mode filter (read/write/rt_sigreturn/exit/exit_group).
            let filter = sc::strict_mode_filter();
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            if !seccomp_install_permitted(&thread) {
                return super::EACCES;
            }
            let arc = alloc::sync::Arc::new(filter);
            let (dbg_rip, dbg_rsp) = crate::smp::with_cpu_state_ref(|st| (st.user_rip, st.user_stack));
            let dbg_tid = thread.lock().id;
            // The syscall instruction itself lives in libc's syscall()
            // wrapper, so map the RETURN ADDRESS on the user stack - that is
            // libseccomp (and its caller), not libc.
            let ret_addr = if dbg_rsp >= 0x1000
                && dbg_rsp < 0x7fff_ffff_f000
                && validate_user_read_range(dbg_rsp, 8)
            {
                // SAFETY: validated user-readable 8 bytes; no lock held.
                unsafe { *(dbg_rsp as *const u64) }
            } else {
                0
            };
            let path_of = |va: u64| -> alloc::string::String {
                if va == 0 {
                    return alloc::string::String::new();
                }
                crate::memory::space::current_proc_arc()
                    .and_then(|pa| {
                        let g = pa.lock();
                        let vg = g.mm.vmas.try_lock()?;
                        vg.vmas.iter().find(|v| v.contains(va)).and_then(|v| match &v.kind {
                            crate::memory::vma::VmaKind::File { file, .. } => {
                                Some(file.lock().path.clone())
                            }
                            _ => None,
                        })
                    })
                    .unwrap_or_default()
            };
            crate::dprintln!(
                "[seccomp-install] seccomp pid={} tid={} flags={:#x} rip={:#x} path={} ret={:#x} retpath={}",
                crate::tasks::get_current_pid(), dbg_tid, flags, dbg_rip, path_of(dbg_rip), ret_addr, path_of(ret_addr)
            );
            if flags & crate::syscalls::seccomp::SECCOMP_FILTER_FLAG_TSYNC as i32 != 0 {
                // TSYNC: install on every thread of the process. Pre-lock
                // them all (process -> thread try_lock, the procfs pattern)
                // so a failure pushes nothing anywhere.
                let proc_tmp = thread.lock().process.clone();
                let p = proc_tmp.lock();
                let mut guards = alloc::vec::Vec::new();
                for t in p.threads.values() {
                    match t.try_lock() {
                        Some(g) => guards.push(g),
                        None => return super::EBUSY,
                    }
                }
                for mut g in guards {
                    g.seccomp.push(arc.clone());
                }
            } else {
                thread.lock().seccomp.push(arc);
            }
            0
        }
        SECCOMP_SET_MODE_FILTER => {
            // Known flags: TSYNC, NEW_LISTENER, LOG, and SPEC_ALLOW.
            // LOG is accepted (SECCOMP_RET_LOG currently behaves as Allow
            // until an audit sink is wired); SPEC_ALLOW is accepted as a
            // no-op (no SSB mitigation to toggle). Anything else is EINVAL.
            const KNOWN_FLAGS: i32 = sc::SECCOMP_FILTER_FLAG_TSYNC as i32
                | sc::SECCOMP_FILTER_FLAG_LOG as i32
                | sc::SECCOMP_FILTER_FLAG_SPEC_ALLOW as i32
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
                let arc = alloc::sync::Arc::new(filter);
                if flags & crate::syscalls::seccomp::SECCOMP_FILTER_FLAG_TSYNC as i32 != 0 {
                    let proc_tmp = thread.lock().process.clone();
                    let p = proc_tmp.lock();
                    let mut guards = alloc::vec::Vec::new();
                    for t in p.threads.values() {
                        match t.try_lock() {
                            Some(g) => guards.push(g),
                            None => {
                            if let Some(fd) = listener_fd {
                                super::fsio::close_opened_fd(fd as i32);
                            }
                            return super::EBUSY;
                        }
                        }
                    }
                    for mut g in guards {
                        g.seccomp.push(arc.clone());
                    }
                } else {
                    thread.lock().seccomp.push(arc);
                }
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

/// Translate a 64-bit Linux UAPI capability bitmask to DragOS internal `CAP_*` bits.
fn linux_mask_to_dragos(mask: u64) -> u32 {
    let mut out = 0u32;
    let mut rem = mask;
    while rem != 0 {
        let bit = rem.trailing_zeros();
        if let Some(dragos) = crate::fs::perm::linux_cap_to_dragos(bit) {
            out |= dragos;
        }
        rem &= rem - 1;
    }
    out
}

/// `capset(caps, size)` — set the process's capability set.
/// arg1 = pointer to cap_header (version + pid), arg2 = pointer to cap_data.
/// Translates Linux UAPI v1 (32-bit) / v2,v3 (64-bit) masks to DragOS bits.
pub(super) fn sys_capset(header_ptr: *const u64, data_ptr: usize) -> u64 {
    const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
    if header_ptr.is_null() || data_ptr == 0 {
        return super::EFAULT;
    }
    if !validate_user_read_range(header_ptr as u64, 8) {
        return super::EFAULT;
    }
    // SAFETY: `header_ptr` was validated readable for 8 bytes above; reading
    // the leading u32 version field is safe.
    let version = unsafe { *(header_ptr as *const u32) };
    let is_v1 = version == LINUX_CAPABILITY_VERSION_1;
    let data_len = if is_v1 { 12 } else { 24 };
    if !validate_user_read_range(data_ptr as u64, data_len) {
        return super::EFAULT;
    }
    // SAFETY: `data_ptr` was validated readable for `data_len` bytes (12 for
    // v1, 24 for v2/v3) above.
    unsafe {
        let data = data_ptr as *const u32;
        let (eff_lo, perm_lo, inh_lo) = (*data, *data.add(1), *data.add(2));
        let (eff_hi, perm_hi, inh_hi) = if is_v1 {
            (0, 0, 0)
        } else {
            (*data.add(3), *data.add(4), *data.add(5))
        };
        let new_effective = linux_mask_to_dragos((eff_lo as u64) | ((eff_hi as u64) << 32));
        let mut new_permitted = linux_mask_to_dragos((perm_lo as u64) | ((perm_hi as u64) << 32));
        let new_inheritable = linux_mask_to_dragos((inh_lo as u64) | ((inh_hi as u64) << 32));
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return super::ESRCH,
        };
        let proc_tmp = thread.lock().process.clone();
        let mut p = proc_tmp.lock();

        // Linux capability rules:
        // 1. New permitted must be ⊆ current permitted (can only shrink,
        //    unless you have CAP_SETPCAP in current effective, in which case
        //    you can also add capabilities from current inheritable).
        // 2. New effective must be ⊆ new permitted.
        // 3. CAP_SETPCAP in current effective is required to raise permitted.
        if new_permitted & !p.cap_permitted != 0 {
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
        p.cap_ambient &= new_permitted & new_inheritable;
        p.caps = new_effective; // keep `caps` in sync for any remaining users
        drop(p);
        0
    }
}

pub(super) fn sys_sched_getaffinity(_pid: i32, cpusetsize: usize, mask_ptr: u64) -> u64 {
    // Linux sched_getaffinity(2) (kernel/sched/syscalls.c):
    //   if ((len * BITS_PER_BYTE) < nr_cpu_ids) return -EINVAL;
    //   if (len & (sizeof(unsigned long) - 1)) return -EINVAL;
    //   retlen = min(len, cpumask_size());
    //   copy_to_user(mask_ptr, current_mask, retlen); return retlen;
    // `len` is an unsigned int in the kernel, so the register's upper half
    // is ignored. nr_cpu_ids is capped at 64 here because this kernel's
    // affinity mask is a single u64 (MAX_CPUS is 4), making cpumask_size()
    // 8 bytes.
    let len = cpusetsize as u32 as usize;
    let ncpus = crate::smp::detect_cpu_count();
    let nr_cpu_ids = ncpus.min(64);
    const CPU_MASK_BYTES: usize = core::mem::size_of::<u64>();
    if len * 8 < nr_cpu_ids || len & (core::mem::size_of::<usize>() - 1) != 0 {
        return super::EINVAL;
    }
    let retlen = len.min(CPU_MASK_BYTES);
    if mask_ptr == 0 || !validate_user_write_range(mask_ptr, retlen) {
        return super::EFAULT;
    }
    let mut mask: u64 = 0;
    for i in 0..ncpus {
        // The u64 mask covers at most 64 CPUs: never shift by 64+.
        if i < 64 {
            mask |= 1u64 << i;
        }
    }
    // SAFETY: `mask_ptr..mask_ptr+retlen` was validated writable above and
    // retlen <= 8, so the u64 source `mask` is within bounds of the copy.
    unsafe {
        core::ptr::write_bytes(mask_ptr as *mut u8, 0, retlen);
        core::ptr::copy_nonoverlapping(
            &mask as *const u64 as *const u8,
            mask_ptr as *mut u8,
            retlen,
        );
    }
    retlen as u64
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
        None => return crate::syscalls::ESRCH,
    };

    // Linux rejects unshare(CLONE_NEWPID) from a multithreaded process
    // (EINVAL): a pid namespace is per-thread-group, and only children can
    // enter it. Checked before any namespace object is created, like
    // ksys_unshare.
    if (ns_flags & CLONE_NEWPID) != 0 {
        let multithreaded = {
            let proc = thread.lock().process.clone(); let p = proc.lock();
            p.threads.len() > 1
        };
        if multithreaded {
            return EINVAL;
        }
    }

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
            // Children-only, like Linux: the caller is not moved into it and
            // is not registered here. This field is the namespace future
            // children are created in; /proc resolves the caller's own view
            // by membership (fs::procfs::reader_pidns), so /proc/self keeps
            // resolving in the caller's old namespace.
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
        // Creating a new user namespace grants full capabilities inside it
        // (Linux create_user_ns() / commit_creds() semantics).
        if create_user {
            p.caps = crate::fs::perm::CAP_ALL;
            p.cap_effective = crate::fs::perm::CAP_ALL;
            p.cap_permitted = crate::fs::perm::CAP_ALL;
            p.cap_bounding = crate::fs::perm::CAP_ALL;
            p.cap_inheritable = 0;
            p.cap_ambient = 0;
        }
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

    // Look up the fd and resolve which namespace object it carries, then
    // drop the process lock: the pid-namespace checks below take namespace
    // and process locks in the documented order (AGENTS.md §1).
    let target_kind = {
        let proc = thread.lock().process.clone(); let p = proc.lock();
        if fd < 0 || fd as usize >= p.files.lock().fd_table.len() {
            return EBADF;
        }
        let slot = {
            let files_guard = p.files.lock();
            match files_guard.fd_table[fd as usize].as_ref() {
                Some(s) => s.clone(),
                None => return EBADF,
            }
        };
        let file = slot.lock();
        let vnode = file.vnode.clone();
        drop(file);
        let kind = match &vnode {
            crate::fs::vfs::VNode::Namespace(kind) => kind.clone(),
            _ => return EINVAL,
        };
        kind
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

    // PID namespaces follow Linux's children-only rule: setns never moves the
    // caller into the target namespace, so nothing is registered for it here.
    // Registering the caller in the target chain (the old code) corrupted
    // membership: the caller's entries in its own chain survived a later
    // unregister that walked the target chain, and the process appeared as a
    // member of a namespace it had never been in. Two pidns_install()
    // requirements are enforced: the caller must be single-threaded, and the
    // target must be the caller's *active* namespace or a descendant of it
    // (otherwise fork could not return a usable pid). The active namespace is
    // resolved by membership, because `namespaces.pidns` may already hold a
    // children-target namespace from an earlier unshare/setns.
    if let crate::fs::ns::NamespaceKind::Pid(target) = &target_kind {
        let active = match crate::fs::procfs::reader_pidns() {
            Some(n) => n,
            None => return ESRCH,
        };
        let mut cur = Some(Arc::clone(target));
        let mut reachable = false;
        loop {
            let Some(ns) = cur else { break };
            if ns.id == active.id {
                reachable = true;
                break;
            }
            cur = ns.parent.clone();
        }
        if !reachable {
            return EINVAL;
        }
        let multithreaded = {
            let proc = thread.lock().process.clone(); let p = proc.lock();
            p.threads.len() > 1
        };
        if multithreaded {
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
                // Children-only, exactly like Linux `pidns_install`: the
                // caller keeps its own pid namespace and membership chain,
                // and this field is the namespace future children are
                // created in (the analogue of `pid_ns_for_children`).
                // `/proc` resolves the caller's own view by membership
                // (fs::procfs::reader_pidns), so storing the target here does
                // not flip `/proc/self` out of the caller's namespace.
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
                    let (my_euid, my_egid, my_caps) = {
                        let t = crate::tasks::current_thread().expect("ptrace: no current thread");
                        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                        (p.euid, p.egid, p.cap_effective)
                    };
                    let (t_suid, t_sgid, mut cur_ppid) = {
                        let p = target.lock();
                        (p.suid, p.sgid, p.ppid)
                    };
                    let mut ok = (my_caps & crate::fs::perm::CAP_SYS_PTRACE) != 0
                        || (my_euid == t_suid && my_egid == t_sgid);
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
            // Linux ptrace_resume()/ptrace_detach(): valid_signal(data) --
            // 0 (no signal) through NSIG is accepted; anything larger is
            // EIO, never a silent success. Checked on the full u64 so a
            // value that would truncate into range is still rejected.
            if data > crate::tasks::NSIG as u64 {
                return EIO;
            }
            // A plain continue cancels a pending single step (Linux
            // ptrace_resume clears TF for every request, not just CONT).
            ptrace_clear_tf(pid_arg, me);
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
            // F2: keep the ThreadHandle alive across the read -- it pins the
            // kernel stack, so the frame address cannot be freed and reused
            // underneath us (RCA §3.3). The `_sp` snapshot is a hint only;
            // the authoritative value is re-read under the lock below.
            let (t, _sp) = match ptrace_tracee_stack(pid_arg, me) {
                Ok(x) => x,
                Err(e) => return e,
            };
            if !validate_user_write_range(data, 27 * 8) {
                return EFAULT;
            }
            // Snapshot the frame under the Thread lock (same discipline as
            // SETREGS): a concurrent stack_ptr writer (tick save, exec morph)
            // can no longer retarget it between the read and the copy
            // (AGENTS §5 clone semantics). The user buffer is written only
            // after the guard is dropped -- that copy can fault (demand
            // paging) and a fault handler must never run under a Thread lock.
            let mut regs = [0u64; 27];
            {
                let g = t.lock();
                let sp = g.stack_ptr;
                if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
                    return ESRCH;
                }
                // SAFETY: the ThreadHandle keeps the stack allocated, the
                // Thread lock keeps stack_ptr stable, and the checks above
                // require a non-zero, 8-aligned HHDM kernel address --
                // exactly context_from_stack's contract.
                let ctx = unsafe { crate::tasks::context_from_stack(sp) };
                regs[0] = ctx.r15;
                regs[1] = ctx.r14;
                regs[2] = ctx.r13;
                regs[3] = ctx.r12;
                regs[4] = ctx.rbp;
                regs[5] = ctx.rbx;
                regs[6] = ctx.r11;
                regs[7] = ctx.r10;
                regs[8] = ctx.r9;
                regs[9] = ctx.r8;
                regs[10] = ctx.rax;
                regs[11] = ctx.rcx;
                regs[12] = ctx.rdx;
                regs[13] = ctx.rsi;
                regs[14] = ctx.rdi;
                regs[15] = g.last_syscall_nr; // orig_rax
                regs[16] = ctx.rip;
                regs[17] = ctx.cs;
                regs[18] = ctx.rflags; // eflags
                regs[19] = ctx.rsp;
                regs[20] = ctx.ss;
                regs[21] = g.fs_base; // fs_base
                // F1: report the tracee's actual gs_base (kept here by
                // arch_prctl ARCH_SET_GS; GETREGSET reports the same field).
                // The old code read this value and then immediately
                // overwrote it with 0, so gs_base was always reported as
                // zero while fs_base was real.
                regs[22] = g.gs_base; // gs_base
                regs[23] = 0;         // ds
                regs[24] = 0;         // es
                regs[25] = 0;         // fs
                regs[26] = 0;         // gs
            }
            let out = unsafe { core::slice::from_raw_parts_mut(data as *mut u64, 27) };
            out.copy_from_slice(&regs);
            0
        }

        PTRACE_SETREGS => {
            if !validate_user_read_range(data, 27 * 8) {
                return EFAULT;
            }
            // F1: keep the ThreadHandle alive across the write -- it pins the
            // kernel stack, so the frame address cannot be freed and reused
            // underneath us (RCA §3.3). `_sp` from the snapshot is a hint
            // only; the authoritative value is re-read under the lock below.
            let (t, _sp) = match ptrace_tracee_stack(pid_arg, me) {
                Ok(x) => x,
                Err(e) => return e,
            };
            // Copy the user block BEFORE taking the Thread lock: the copy can
            // fault (demand paging), and a fault handler must never run under
            // a Thread lock.
            let mut buf = [0u64; 27];
            unsafe {
                core::ptr::copy_nonoverlapping(data as *const u64, buf.as_mut_ptr(), 27);
            }
            // Re-read stack_ptr under the Thread lock and keep the guard for
            // the duration of the frame writes: a concurrent stack_ptr writer
            // (tick save, exec morph) can no longer retarget the frame
            // between the read and the write (AGENTS §5 clone semantics).
            let g = t.lock();
            let sp = g.stack_ptr;
            if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
                return ESRCH;
            }
            // SAFETY: the ThreadHandle keeps the stack allocated, the Thread
            // lock keeps stack_ptr stable, and the checks above require a
            // non-zero, 8-aligned HHDM kernel address -- exactly
            // context_from_stack's contract.
            let ctx = unsafe { crate::tasks::context_from_stack(sp) };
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
            // TEMP-DIAG (T2): name this saved-frame writer.
            crate::tasks::stamp_frame_writer(sp, crate::tasks::FRAME_WRITER_PTRACE_SETREGS);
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
                // F2 (same class as PTRACE_GETREGS): keep the ThreadHandle
                // alive -- it pins the kernel stack (RCA §3.3) -- re-read
                // stack_ptr under the Thread lock and snapshot the frame
                // under it; the user iovec copy happens after the guard is
                // dropped because it can fault.
                let (t, _sp) = match ptrace_tracee_stack(pid_arg, me) {
                    Ok(x) => x,
                    Err(e) => return e,
                };
                let mut tmp = [0u64; 27];
                {
                    let g = t.lock();
                    let sp = g.stack_ptr;
                    if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
                        return ESRCH;
                    }
                    // SAFETY: the ThreadHandle keeps the stack allocated, the
                    // Thread lock keeps stack_ptr stable, and the checks
                    // above require a non-zero, 8-aligned HHDM kernel
                    // address -- exactly context_from_stack's contract.
                    let ctx = unsafe { crate::tasks::context_from_stack(sp) };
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
                    tmp[15] = g.last_syscall_nr;
                    tmp[16] = ctx.rip;
                    tmp[17] = ctx.cs;
                    tmp[18] = ctx.rflags;
                    tmp[19] = ctx.rsp;
                    tmp[20] = ctx.ss;
                    tmp[21] = g.fs_base;
                    tmp[22] = g.gs_base;
                }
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
                // F1: keep the ThreadHandle alive across the write -- it
                // pins the kernel stack, so the frame address cannot be
                // freed and reused underneath us (RCA §3.3). `_sp` from the
                // snapshot is a hint only; the authoritative value is
                // re-read under the lock below.
                let (t, _sp) = match ptrace_tracee_stack(pid_arg, me) {
                    Ok(x) => x,
                    Err(e) => return e,
                };
                // Copy the user block BEFORE taking the Thread lock (the
                // copy can fault; a fault handler must never run under a
                // Thread lock). cap <= REGS_SIZE, so the array always fits.
                let n = cap / 8;
                let mut regs = [0u64; 27];
                unsafe {
                    core::ptr::copy_nonoverlapping(base as *const u64, regs.as_mut_ptr(), n);
                }
                // Re-read stack_ptr under the Thread lock and keep the guard
                // for the duration of the frame writes (AGENTS §5).
                let g = t.lock();
                let sp = g.stack_ptr;
                if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
                    return ESRCH;
                }
                // SAFETY: the ThreadHandle keeps the stack allocated, the
                // Thread lock keeps stack_ptr stable, and the checks above
                // require a non-zero, 8-aligned HHDM kernel address --
                // exactly context_from_stack's contract.
                let ctx = unsafe { crate::tasks::context_from_stack(sp) };
                let buf = &regs[..n];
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
                // TEMP-DIAG (T2): name this saved-frame writer.
                crate::tasks::stamp_frame_writer(sp, crate::tasks::FRAME_WRITER_PTRACE_SETREGSET);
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
                    // Linux ptrace_setsigmask(): sigdelsetmask() drops
                    // SIGKILL/SIGSTOP (never blockable) and stores the
                    // filtered mask -- silently, not as an error.
                    tp.lock().sigmask = mask & !crate::tasks::SIG_KILLSTOP_MASK;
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
            // valid_signal(data) first, exactly like ptrace_resume().
            if data > crate::tasks::NSIG as u64 {
                return EIO;
            }
            // Same TF cancellation as a plain CONT: resuming, even to the
            // next syscall boundary, ends a pending single step.
            ptrace_clear_tf(pid_arg, me);
            ptrace_resume(&target, data as i32, false, me, true);
            0
        }

        // Resume with RFLAGS.TF set in the stopped tracee's saved interrupt
        // frame: the #DB it raises after one instruction is turned into a
        // SIGTRAP stop by the vector-1 handler (interrupts.rs), which also
        // clears TF again (a one-shot step). Everything else is PTRACE_CONT.
        PTRACE_SINGLESTEP => {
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
            // valid_signal(data), exactly like PTRACE_CONT.
            if data > crate::tasks::NSIG as u64 {
                return EIO;
            }
            // The same saved context PTRACE_SETREGS edits
            // (ptrace_tracee_stack). ESRCH when the tracee is not stopped:
            // arming a moving thread's stale frame would be meaningless.
            let (t, sp) = match ptrace_tracee_stack(pid_arg, me) {
                Ok(x) => x,
                Err(e) => return e,
            };
            if sp == 0 || sp & 7 != 0 {
                return ESRCH;
            }
            // Arm TF at the user-return boundary, not on the stopped frame:
            // the flag is consumed by resume_with_signals
            // (artifacts/abi/PTRACE-SINGLESTEP.md §4) so exactly one user
            // instruction runs per step with no kernel-mode TF window.
            let _ = sp;
            t.lock().ptrace_single_step = true;
            ptrace_resume(&target, data as i32, false, me, false);
            0
        }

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
#[allow(dead_code)]
const PTRACE_O_TRACESYSGOOD: u32 = 1 << 0;

const NT_PRSTATUS: u64 = 1;

/// Find a live process by pid (Arc clone; the table lock is dropped before
/// returning, per the PROCESS_TABLE → process lock ordering).
fn ptrace_target(pid: u64) -> Option<Arc<SpinLock<Process>>> {
    PROCESS_TABLE.lock().get(&pid).cloned()
}

/// Mark `target` stopped as a ptrace-stop with `sig`, then wake its tracer's
/// waitpid(WUNTRACED). No locks are held on entry or exit.
///
/// Thin wrapper over [`crate::interrupts::ptrace_stop_process`], which holds
/// the one implementation: the #DB handler needs the same protocol and
/// cannot name this private module's items. See that function for the
/// queued-trap-marker contract consumed by `ptrace_trap`.
pub(crate) fn ptrace_stop(target: &Arc<SpinLock<Process>>, sig: i32) {
    crate::interrupts::ptrace_stop_process(target, sig);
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
    // Tracer-injected signal (sig != 0) for the signalfd deposit after
    // the locks drop: re-delivery is a real signal generation for the
    // tracee (e.g. PTRACE_CONT with SIGUSR1 to a blocked tracee that
    // dequeues it from its signalfd).
    let mut injected: Option<crate::tasks::SigInfo> = None;
    {
        let mut p = target.lock();
        // 1..=NSIG (64): RT signals 32..=64 are injectable like any other;
        // the shift below is in range for exactly this bound.
        if (1..=crate::tasks::NSIG).contains(&sig) {
            // Idempotent: the consumed trap signal may already be queued if
            // the tracer continues before the delivery boundary consumed it.
            p.sigqueue.retain(|i| i.signo != sig);
            p.pending |= 1u64 << (sig - 1);
            let info = crate::tasks::SigInfo {
                signo: sig,
                code: crate::tasks::SI_USER,
                pid: tracer_pid,
                value: 0,
            };
            p.sigqueue.push_back(info);
            injected = Some(info);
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
    // signalfd deposit (see `injected` above): no locks held.
    if let Some(info) = &injected {
        crate::tasks::signalfd_deposit(target, info);
    }
    crate::tasks::wake_sleep_waiters_for_pid(pid);
    crate::tasks::wake_blocked_for_pid(pid);
    crate::tasks::wake_parked_for_pid(pid);
}

/// Linux `ptrace_resume()` clears `X86_EFLAGS_TF` on every resume (CONT,
/// SYSCALL, DETACH): a single step armed by `PTRACE_SINGLESTEP` -- or
/// written straight into the frame by `PTRACE_SETREGS` -- must not survive
/// a plain continue.
///
/// Best-effort: a target that is not in a ptrace stop has no saved frame to
/// edit, and a target whose frame pointer is unusable is left alone rather
/// than dereferenced.
fn ptrace_clear_tf(pid_arg: i64, me: u64) {
    let Ok((t, _sp)) = ptrace_tracee_stack(pid_arg, me) else {
        return;
    };
    // F1: one Thread guard covers both the flag update and the frame write.
    // The handle keeps the stack allocated and the guard keeps stack_ptr
    // from being retargeted between the re-read and the write (RCA §3.3).
    // The caller's ptrace_resume runs after this function returns, i.e.
    // after the guard is dropped -- resume takes the Process lock and
    // wake paths, never under a Thread lock (AGENTS §1).
    let mut g = t.lock();
    g.ptrace_single_step = false;
    let sp = g.stack_ptr;
    if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
        return;
    }
    // SAFETY: the ThreadHandle keeps the stack allocated, the Thread guard
    // is held, and the checks above require a non-zero, 8-aligned HHDM
    // kernel address -- exactly context_from_stack's contract.
    let ctx = unsafe { crate::tasks::context_from_stack(sp) };
    ctx.rflags &= !crate::interrupts::X86_EFLAGS_TF;
}

/// Kill a tracee (`PTRACE_KILL`): SIGKILL is always fatal, so queue it and
/// force the process runnable so the scheduler reaches the fatal-signal check.
fn ptrace_kill(target: &Arc<SpinLock<Process>>, tracer_pid: u64) {
    let pid = target.lock().pid;
    let info = crate::tasks::SigInfo {
        signo: crate::arch::x86_64::abi::SIGKILL,
        code: crate::tasks::SI_USER,
        pid: tracer_pid,
        value: 0,
    };
    {
        let mut p = target.lock();
        p.pending |= 1u64 << (crate::arch::x86_64::abi::SIGKILL - 1);
        p.sigqueue.push_back(info);
        p.ptrace_thread = None;
        p.status = ProcessStatus::Running;
        p.stopped.store(false, core::sync::atomic::Ordering::Release);
        p.stop_signal = 0;
        p.ptrace_sig = 0;
    }
    // signalfd deposit, no locks held — same generation-site invariant
    // as sys_kill's SIGKILL arms (record is moot once SIGKILL lands,
    // but the site stays uniform).
    crate::tasks::signalfd_deposit(target, &info);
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

/// Resolve a process_vm/process_madvise target with Linux's
/// PTRACE_MODE_ATTACH credibility rule (simplified): caller is euid 0,
/// shares the target's real uid+gid, or is an ancestor of the target.
/// Reaped/zombie targets are ESRCH. No ptrace-attach state is required
/// (process_vm/process_madvise never had that requirement). The returned
/// Arc keeps the Process alive for the caller.
pub(super) fn process_for_vm(
    pid: i64,
    me_pid: u64,
    me_uid: u32,
    me_gid: u32,
    me_euid: u32,
) -> Result<crate::smp::ProcArc, u64> {
    if pid <= 0 {
        return Err(ESRCH);
    }
    let target = match crate::tasks::PROCESS_TABLE.lock().get(&(pid as u64)).cloned() {
        Some(t) => t,
        None => return Err(ESRCH),
    };
    let (allowed, mut ppid) = {
        let p = target.lock();
        if p.status == crate::tasks::ProcessStatus::Zombie {
            return Err(ESRCH);
        }
        let cred_ok = me_euid == 0 || (me_uid == p.uid && me_gid == p.gid);
        (cred_ok, p.ppid)
    };
    if allowed {
        return Ok(target);
    }
    // Ancestor walk (bounded): any ancestor == caller?
    for _ in 0..64 {
        if ppid == me_pid {
            return Ok(target);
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
        return Ok(target);
    }
    Err(EPERM)
}

/// Resolve a process_vm target's CR3 with the `process_for_vm`
/// credential rule.
fn process_vm_target_cr3(pid: i64, me_pid: u64, me_uid: u32, me_gid: u32, me_euid: u32) -> Result<PhysAddr, u64> {
    process_for_vm(pid, me_pid, me_uid, me_gid, me_euid).map(|p| p.lock().cr3)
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

/// Whether Linux's `sync_file_range` type gate accepts the file behind an
/// fd: `S_ISREG || S_ISBLK || S_ISDIR` (and `S_ISLNK` on v6.6 and older;
/// current master dropped symlinks). Every other kind is `ESPIPE`.
///
/// `fill_stat_from_vnode` (the fstat mode mapping) is private to
/// `syscalls::fsio::stat`, so the VNode kinds are matched here directly,
/// mirroring what that mapping reports: `FsNode` asks the filesystem for
/// its real mode, initrd entries / raw block files / anon-inode-style sync
/// files stat as regular files, USB mass storage as a block device and
/// initrd directories as directories. All other kinds (pipes, ttys,
/// sockets, char devices, eventfd/epoll/...) are not accepted.
fn sync_file_range_type_ok(v: &crate::fs::vfs::VNode) -> bool {
    use crate::fs::vfs::VNode;
    const S_IFMT: u32 = 0o170000;
    const S_IFREG: u32 = 0o100000;
    const S_IFBLK: u32 = 0o060000;
    const S_IFDIR: u32 = 0o040000;
    const S_IFLNK: u32 = 0o120000;
    match v {
        VNode::FsNode { node, .. } => {
            let ty = node.stat().st_mode & S_IFMT;
            ty == S_IFREG || ty == S_IFBLK || ty == S_IFDIR || ty == S_IFLNK
        }
        VNode::InitrdFile { .. }
        | VNode::BlockFile { .. }
        | VNode::SyncFile { .. }
        | VNode::SyncObjFile { .. }
        | VNode::Directory { .. } => true,
        VNode::BlockDevice { .. } => true,
        _ => false,
    }
}

/// `sync_file_range(2)` (277): flush/wait on a byte range of a file.
///
/// Mirrors Linux `fs/sync.c:sync_file_range`:
///   * flags are `SYNC_FILE_RANGE_WAIT_BEFORE` (1), `_WRITE` (2) and
///     `_WAIT_AFTER` (4); every other bit is `EINVAL`;
///   * offset/nbytes are signed `loff_t`: a negative value, or an
///     `offset + nbytes` that wraps, is `EINVAL`; `nbytes == 0` means "to
///     EOF";
///   * the fd is resolved first, so a bad fd is `EBADF` even when the
///     other arguments are also bad;
///   * the target must be a regular file, block device or directory (or,
///     as on v6.6, a symlink); any other kind -- pipe, tty, socket, char
///     device, ... -- is `ESPIPE`. There is deliberately no open-mode
///     check: Linux does not reject `O_PATH`, `O_WRONLY`, or `_WRITE` on
///     an `O_RDONLY` fd.
///
/// The writeback/wait actions themselves are a documented no-op returning
/// 0: the VFS exposes no per-file or per-range writeback entry point
/// (`fsync_range`/`flush_range` do not exist; the only flush is the
/// filesystem-wide `crate::fs::sync_all()` used by fsync/syncfs). 0 is
/// exactly what Linux returns for an already-clean range, and sync_file_range
/// is a hint that makes no durability guarantee even on Linux (it never
/// flushes disk caches). Dirty blocks in the block cache are written back by
/// eviction, fsync/sync, or unmount. The validation above is the observable
/// contract.
pub(super) fn sys_sync_file_range(fd: i32, offset: u64, nbytes: u64, flags: u32) -> u64 {
    const WAIT_BEFORE: u32 = 1;
    const WRITE: u32 = 2;
    const WAIT_AFTER: u32 = 4;

    // Linux resolves the fd before validating anything else, so a bad fd
    // wins over bad flags/offsets (EBADF, not EINVAL).
    if fd < 0 {
        return EBADF;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file = {
        let proc_tmp = thread.lock().process.clone();
        let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd as usize).cloned().flatten()
    };
    let file = match file {
        Some(f) => f,
        None => return EBADF,
    };
    let of = file.lock();

    // Only the three SYNC_FILE_RANGE_* bits are defined.
    if flags & !(WAIT_BEFORE | WRITE | WAIT_AFTER) != 0 {
        return EINVAL;
    }

    // offset/nbytes are loff_t. nbytes == 0 ("to EOF") needs no special
    // handling because nothing below uses the range.
    let off = offset as i64;
    let len = nbytes as i64;
    if off < 0 || len < 0 || off.checked_add(len).is_none() {
        return EINVAL;
    }

    // Type gate: Linux sets ESPIPE before checking and leaves it as the
    // result for every non-REG/BLK/DIR(/LNK) kind. Directories are
    // accepted -- their empty mapping simply has nothing to write back.
    if !sync_file_range_type_ok(&of.vnode) {
        return ESPIPE;
    }

    // Writeback/wait: no per-range (or per-file) writeback exists in the
    // VFS -- see the doc comment. The range is treated as clean.
    0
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
        // 0..31 and [1] bits 32..63. Translate DragOS bits to Linux UAPI bits.
        let eff = crate::fs::perm::dragos_to_linux_mask(p.cap_effective);
        let perm = crate::fs::perm::dragos_to_linux_mask(p.cap_permitted);
        let inh = crate::fs::perm::dragos_to_linux_mask(p.cap_inheritable);
        let d = data_ptr as *mut u32;
        core::ptr::write_volatile(d, (eff & 0xFFFF_FFFF) as u32);         // data[0].effective
        core::ptr::write_volatile(d.add(1), (perm & 0xFFFF_FFFF) as u32);  // data[0].permitted
        core::ptr::write_volatile(d.add(2), (inh & 0xFFFF_FFFF) as u32);   // data[0].inheritable
        core::ptr::write_volatile(d.add(3), (eff >> 32) as u32);           // data[1].effective
        core::ptr::write_volatile(d.add(4), (perm >> 32) as u32);          // data[1].permitted
        core::ptr::write_volatile(d.add(5), (inh >> 32) as u32);           // data[1].inheritable
        drop(p);
        0
    }
}

// ---------------------------------------------------------------------------
// syslog(103) -- kernel log ring control (kernel/printk/printk.c do_syslog)
// ---------------------------------------------------------------------------
//
// The ring itself lives in fs/kmsg.rs (the /dev/kmsg store). Actions that
// only read it or query its size are served from the public snapshot API;
// CLEAR/READ_CLEAR would need a clear() entry point that fs/kmsg.rs does not
// expose (and that file is outside this track's ownership), so they stay
// ENOSYS rather than pretending to clear. Console-level state is kept here;
// the print paths do not consult it yet (they live outside this track), so
// setting it changes what syslog(9) reports, not what is printed -- noted in
// the report, not hidden.

const SYSLOG_ACTION_CLOSE: i32 = 0;
const SYSLOG_ACTION_OPEN: i32 = 1;
const SYSLOG_ACTION_READ: i32 = 2;
const SYSLOG_ACTION_READ_ALL: i32 = 3;
const SYSLOG_ACTION_READ_CLEAR: i32 = 4;
const SYSLOG_ACTION_CLEAR: i32 = 5;
const SYSLOG_ACTION_CONSOLE_OFF: i32 = 6;
const SYSLOG_ACTION_CONSOLE_ON: i32 = 7;
const SYSLOG_ACTION_CONSOLE_LEVEL: i32 = 8;
const SYSLOG_ACTION_SIZE_UNREAD: i32 = 9;
const SYSLOG_ACTION_SIZE_BUFFER: i32 = 10;

/// `fs/kmsg.rs`'s RING_CAP. Not exported by that module; keep in sync.
const KMSG_RING_CAP: u64 = 65_536;
/// Linux CONFIG_CONSOLE_LOGLEVEL_DEFAULT.
const DEFAULT_CONSOLE_LOGLEVEL: i32 = 7;
const MIN_CONSOLE_LOGLEVEL: i32 = 1;
/// syslog(2): CONSOLE_LEVEL accepts 1..=8.
const MAX_CONSOLE_LOGLEVEL: i32 = 8;

static CONSOLE_LOGLEVEL: core::sync::atomic::AtomicI32 =
    core::sync::atomic::AtomicI32::new(DEFAULT_CONSOLE_LOGLEVEL);
/// Saved by CONSOLE_OFF, restored by CONSOLE_ON (Linux 2.6.32+ semantics).
static SAVED_CONSOLE_LOGLEVEL: core::sync::atomic::AtomicI32 =
    core::sync::atomic::AtomicI32::new(DEFAULT_CONSOLE_LOGLEVEL);

fn syslog_privileged() -> bool {
    crate::fs::perm::current_creds().map(|c| c.uid == 0).unwrap_or(false)
}

/// Copy up to `len` bytes of the ring snapshot to `buf_ptr`. `tail` selects
/// the most recent bytes (READ_ALL: "the call reads the last len bytes")
/// instead of the oldest (READ: a cursor read, approximated from the start
/// because the ring exposes no consumer cursor). Returns the byte count, or
/// EFAULT/EINVAL exactly like the do_syslog read arms.
fn syslog_copy_out(buf_ptr: u64, len: i32, tail: bool) -> u64 {
    if buf_ptr == 0 || len < 0 {
        return EINVAL;
    }
    let len = len as usize;
    if len == 0 {
        return 0;
    }
    let snap = crate::fs::kmsg::snapshot_string();
    let n = snap.len().min(len);
    let src = if tail && snap.len() > n {
        &snap.as_bytes()[snap.len() - n..]
    } else {
        &snap.as_bytes()[..n]
    };
    if !validate_user_write_range(buf_ptr, n) {
        return EFAULT;
    }
    // SAFETY: the destination range was validated writable above; the source
    // is the kernel ring snapshot.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), buf_ptr as *mut u8, n);
    }
    n as u64
}

/// `syslog(2)` (103): `syslog(int type, char *bufp, int len)`.
/// Returns the action's result or a negative errno (the ABI returns negatives
/// directly, e.g. -EPERM, like Linux).
pub(super) fn sys_syslog(typ: i32, buf_ptr: u64, len: i32) -> u64 {
    // syslog(2): all commands except READ_ALL (3) and SIZE_BUFFER (10) need
    // CAP_SYSLOG/CAP_SYS_ADMIN; OPEN/CLOSE are NOPs that Linux exempts too.
    // Modelled as euid 0 (the tree has no CAP_SYSLOG bit in its cap set).
    let needs_priv = !matches!(
        typ,
        SYSLOG_ACTION_CLOSE | SYSLOG_ACTION_OPEN | SYSLOG_ACTION_READ_ALL | SYSLOG_ACTION_SIZE_BUFFER
    );
    if needs_priv && !syslog_privileged() {
        return EPERM;
    }
    match typ {
        SYSLOG_ACTION_CLOSE | SYSLOG_ACTION_OPEN => 0,
        SYSLOG_ACTION_READ => syslog_copy_out(buf_ptr, len, false),
        SYSLOG_ACTION_READ_ALL => syslog_copy_out(buf_ptr, len, true),
        // READ_CLEAR reads like READ_ALL and then discards the ring. Linux
        // (syslog_print_all) clears only after the copy to userspace
        // succeeded, so a bad buffer keeps the log for a retry.
        SYSLOG_ACTION_READ_CLEAR => {
            let r = syslog_copy_out(buf_ptr, len, true);
            if (r as i64) >= 0 {
                crate::fs::kmsg::kmsg_clear();
            }
            r
        }
        SYSLOG_ACTION_CLEAR => {
            crate::fs::kmsg::kmsg_clear();
            0
        }
        SYSLOG_ACTION_CONSOLE_OFF => {
            SAVED_CONSOLE_LOGLEVEL.store(
                CONSOLE_LOGLEVEL.load(core::sync::atomic::Ordering::Relaxed),
                core::sync::atomic::Ordering::Relaxed,
            );
            CONSOLE_LOGLEVEL.store(
                MIN_CONSOLE_LOGLEVEL,
                core::sync::atomic::Ordering::Relaxed,
            );
            0
        }
        SYSLOG_ACTION_CONSOLE_ON => {
            CONSOLE_LOGLEVEL.store(
                SAVED_CONSOLE_LOGLEVEL.load(core::sync::atomic::Ordering::Relaxed),
                core::sync::atomic::Ordering::Relaxed,
            );
            0
        }
        SYSLOG_ACTION_CONSOLE_LEVEL => {
            if !(MIN_CONSOLE_LOGLEVEL..=MAX_CONSOLE_LOGLEVEL).contains(&len) {
                return EINVAL;
            }
            CONSOLE_LOGLEVEL.store(len, core::sync::atomic::Ordering::Relaxed);
            0
        }
        SYSLOG_ACTION_SIZE_UNREAD => crate::fs::kmsg::snapshot_string().len() as u64,
        SYSLOG_ACTION_SIZE_BUFFER => KMSG_RING_CAP,
        _ => EINVAL,
    }
}
