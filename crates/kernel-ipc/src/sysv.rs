//! System V IPC: shared memory, message queues, and semaphores.
//!
//! Lock ordering (AGENTS.md §1):
//!   SHM_TABLE / MSG_TABLE / SEM_TABLE are taken BEFORE `process.lock()`.
//!   `block_current_thread` is never called while holding any of these table
//!   locks (the lock is dropped first), preserving
//!   SCHEDULER → CPUS[k] → wait-queues → process.lock().

use alloc::{collections::{BTreeMap, VecDeque}, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::abi::{E2BIG, EAGAIN, EEXIST, EFAULT, EINTR, EINVAL, ENOENT, ENOMEM, ERANGE};
use crate::hooks::{self, validate_user_range, wake_pipe_waiters};
use kernel_sync::spinlock::SpinLock;

const PAGE_SIZE: u64 = 4096;
const fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

// ===========================================================================
// Error / flag constants
// ===========================================================================

pub const IPC_CREAT: i32 = 0o1000;
pub const IPC_EXCL: i32 = 0o2000;
pub const IPC_NOWAIT: i32 = 0o4000;
/// Undo the operations of this call when the process exits -- Linux
/// uapi <linux/sem.h> `SEM_UNDO` = 0x1000. This is NOT IPC_CREAT:
/// `semop`'s flag word (SEM_UNDO/IPC_NOWAIT) is unrelated to the
/// `semget`/`msgget` flags (IPC_CREAT = 01000 octal = 0x200).
pub const SEM_UNDO: i32 = 0x1000;
pub const IPC_PRIVATE: key_t = 0;
pub const IPC_RMID: i32 = 0;
pub const IPC_SET: i32 = 1;
pub const IPC_STAT: i32 = 2;

// semctl(2) commands -- Linux uapi <linux/sem.h> (values 11..=20).
// These MUST be named constants: a bare identifier used as a match arm
// pattern is an irrefutable BINDING that silently swallows every later
// arm (same class as the DRM GETFB dispatcher regression, AGENTS.md §0).
pub const GETPID: i32 = 11;
pub const GETVAL: i32 = 12;
pub const GETALL: i32 = 13;
pub const GETNCNT: i32 = 14;
pub const GETZCNT: i32 = 15;
pub const SETVAL: i32 = 16;
pub const SETALL: i32 = 17;
pub const SEM_STAT: i32 = 18;
pub const SEM_INFO: i32 = 19;
pub const SEM_STAT_ANY: i32 = 20;

/// Maximum semaphore value -- Linux <linux/sem.h> SEMVMX.
pub const SEMVMX: i32 = 32767;

/// Maximum absolute SEM_UNDO adjustment -- Linux uapi <linux/sem.h>
/// `SEMAEM` (equal to SEMVMX). `perform_atomic_semop` rejects an op whose
/// prospective `semadj[num] - sem_op` leaves `[-SEMAEM-1, SEMAEM]` with
/// ERANGE, even when the semaphore value itself stays in range; the lower
/// bound is one wider (a `short` semadj can hold -32768). Verified on host
/// Linux 7.3.6 (`artifacts/ltp-kfix3/host_undo.c`: -32768 accepted,
/// -32769 ERANGE, +32768 ERANGE).
pub const SEMAEM: i32 = SEMVMX;

/// Maximum operations per semop(2) call -- Linux <linux/sem.h> SEMOPM
/// (500 on x86_64; the kernel's ipc/sem.c check is `nsops > SEMOPM` -> E2BIG).
pub const SEMOPM: usize = 500;

/// Identifier removed -- Linux errno 43. Not in the shared errno table
/// (`syscalls/mod.rs`), so it is local here (returned when a semop waiter
/// observes the set removed by IPC_RMID while it slept).
const EIDRM: u64 = (-43i64) as u64;

/// File too large -- Linux errno 27, the errno `semop(2)` returns for a
/// `sem_num` outside the set (`ipc/sem.c`: `sem_num >= sma->sem_nsems`).
/// Not in the shared errno table, so it is local here like EIDRM.
const EFBIG: u64 = (-27i64) as u64;

pub const SHM_R: i32 = 0o400;
pub const SHM_W: i32 = 0o200;
/// Attach read-only -- Linux uapi <linux/shm.h> `SHM_RDONLY`.
pub const SHM_RDONLY: i32 = 0o10000;
/// Segment marked for destruction (IPC_RMID while attaches remain); reported
/// in `shm_perm.mode` by IPC_STAT -- Linux uapi <linux/shm.h> `SHM_DEST`.
pub const SHM_DEST: i32 = 0o1000;
/// Attach with execute permission -- Linux uapi <linux/shm.h> `SHM_EXEC`.
pub const SHM_EXEC: i32 = 0o100000;

#[allow(non_camel_case_types)]
pub type key_t = i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct ShmIdDs {
    pub shm_perm: IpcpPerm,
    pub shm_segsz: usize,
    pub shm_atime: u64,
    pub shm_dtime: u64,
    pub shm_ctime: u64,
    pub shm_cpid: u32,
    pub shm_lpid: u32,
    pub shm_nattch: u64,
    pub __unused4: u64,
    pub __unused5: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct IpcpPerm {
    pub key: key_t,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub mode: u32,
    pub __seq: u16,
    pub __pad2: u16,
    pub __unused1: u64,
    pub __unused2: u64,
}

const _: () = assert!(core::mem::size_of::<IpcpPerm>() == 48);
const _: () = assert!(core::mem::size_of::<ShmIdDs>() == 112);

struct ShmSegment {
    id: i32,
    key: key_t,
    phys: u64,
    pages: usize,
    perm: IpcpPerm,
    /// Creation time, epoch seconds (Linux `shm_ctim`; IPC_SET unimplemented).
    ctime: u64,
    /// Last attach time, epoch seconds (Linux `shm_atim`).
    atime: AtomicU64,
    /// Last detach time, epoch seconds (Linux `shm_dtim`).
    dtime: AtomicU64,
    /// Creator pid (Linux `shm_cprid`).
    cpid: u32,
    /// Pid of the last shmat/shmdt (Linux `shm_lprid`).
    lpid: AtomicU32,
    nattch: AtomicU32,
    marked: AtomicU32, // 1 if IPC_RMID called
}

impl ShmSegment {
    fn dec_nattch(&self) -> u32 {
        let n = self.nattch.fetch_sub(1, Ordering::SeqCst) - 1;
        if self.marked.load(Ordering::SeqCst) == 1 && n == 0 {
            self.free_frames();
        }
        n
    }

    fn free_frames(&self) {
        hooks::shm_free_pages(self.phys, self.pages);
    }
}

struct SysvShm {
    segments: BTreeMap<i32, Arc<ShmSegment>>,
    next_id: AtomicI32,
}

static SHM_TABLE: SpinLock<SysvShm> = SpinLock::new(SysvShm {
    segments: BTreeMap::new(),
    next_id: AtomicI32::new(1),
});

fn shm_lookup(id: i32) -> Option<Arc<ShmSegment>> {
    SHM_TABLE.lock().segments.get(&id).cloned()
}

fn shm_seg_len(id: i32) -> u64 {
    shm_lookup(id).map(|s| s.pages as u64 * PAGE_SIZE).unwrap_or(0)
}

pub fn shm_dec_nattch(shmid: i32) {
    if let Some(seg) = shm_lookup(shmid) {
        seg.dec_nattch();
    }
}

/// Fork inherits SysV attachments: each inherited mapping counts as an
/// attach (Linux bumps nattch on fork), balanced by the child's exit
/// drain over its cloned `shm_attachments` list.
pub fn shm_inc_nattch(shmid: i32) {
    if let Some(seg) = shm_lookup(shmid) {
        seg.nattch.fetch_add(1, Ordering::SeqCst);
    }
}

/// Wall-clock seconds since the epoch: the unit of every SysV IPC timestamp
/// (`time64_t` fields of the *_id_ds structs, filled by ipc/shm.c from
/// `ktime_get_real_seconds()`). The realtime base is RTC-derived (time.rs),
/// so this is epoch time, not uptime; a pre-RTC boot reads as 1970 + uptime.
fn now_secs() -> u64 {
    (hooks::realtime_nanos() / 1_000_000_000).max(0) as u64
}

pub fn sys_shmget(key: key_t, size: usize, shmflg: i32) -> u64 {
    let pages = if size == 0 { 1 } else { align_up(size as u64, PAGE_SIZE) as usize / PAGE_SIZE as usize };

    let mut tbl = SHM_TABLE.lock();
    if key != IPC_PRIVATE {
        if let Some(seg) = tbl.segments.values().find(|s| s.key == key) {
            if (shmflg & IPC_CREAT) != 0 && (shmflg & IPC_EXCL) != 0 {
                return EEXIST as u64;
            }
            return seg.id as u64;
        }
    }
    if (shmflg & IPC_CREAT) == 0 {
        return ENOENT as u64;
    }

    let phys = match hooks::shm_alloc_pages(pages) {
        Some(p) => p,
        None => return ENOMEM as u64,
    };

    let id = tbl.next_id.fetch_add(1, Ordering::SeqCst);
    let now = now_secs();
    let (uid, gid) = hooks::mq_uid_gid();
    let pid = hooks::current_pid();
    let seg = Arc::new(ShmSegment {
        id,
        key,
        phys,
        pages,
        perm: IpcpPerm {
            key,
            uid,
            gid,
            cuid: uid,
            cgid: gid,
            // Linux newseg(): mode is exactly the low 9 permission bits of
            // shmflg; SHM_R/SHM_W are not forced in (they are just the
            // owner bits of the same mask).
            mode: (shmflg & 0o777) as u32,
            __seq: 0,
            __pad2: 0,
            __unused1: 0,
            __unused2: 0,
        },
        ctime: now,
        atime: AtomicU64::new(0),
        dtime: AtomicU64::new(0),
        cpid: pid as u32,
        lpid: AtomicU32::new(0),
        nattch: AtomicU32::new(0),
        marked: AtomicU32::new(0),
    });
    tbl.segments.insert(id, seg.clone());
    id as u64
}

pub fn sys_shmat(shmid: i32, shmaddr: u64, shmflg: i32) -> u64 {
    let pid = hooks::current_pid() as u32;
    let seg = match shm_lookup(shmid) {
        Some(s) => s,
        None => return EINVAL as u64,
    };
    let vaddr = match hooks::shm_attach(shmid, shmaddr, shmflg, seg.phys, seg.pages) {
        Ok(v) => v,
        Err(e) => return e,
    };
    seg.nattch.fetch_add(1, Ordering::SeqCst);
    seg.atime.store(now_secs(), Ordering::Relaxed);
    seg.lpid.store(pid, Ordering::Relaxed);
    vaddr
}

/// shmdt(2): detach a shared-memory segment.
pub fn sys_shmdt(shmaddr: u64) -> u64 {
    let pid = hooks::current_pid() as u32;
    let (shmid, flushed) = match hooks::shm_detach(shmaddr, shm_seg_len) {
        Ok(x) => x,
        Err(e) => return e,
    };
    if let Some(seg) = shm_lookup(shmid) {
        seg.dtime.store(now_secs(), Ordering::Relaxed);
        seg.lpid.store(pid, Ordering::Relaxed);
        if flushed {
            seg.dec_nattch();
        } else {
            crate::dprintln!("[shmdt] flush incomplete shmid={}: leaking segment attach", shmid);
        }
    }
    0
}

/// shmctl(2): control operations on a shared-memory segment.
pub fn sys_shmctl(shmid: i32, cmd: i32, buf_ptr: u64) -> u64 {
    let seg = match shm_lookup(shmid) {
        Some(s) => s,
        None => return EINVAL as u64,
    };

    match cmd {
        IPC_STAT => {
            if !validate_user_range(buf_ptr, core::mem::size_of::<ShmIdDs>(), true) {
                return EFAULT as u64;
            }
            // Linux shmctl_stat() (ipc/shm.c): the whole ipc64_perm is
            // reported (key, owner uid/gid, creator cuid/cgid, mode), the
            // SHM_DEST bit shows in mode once IPC_RMID marked the segment,
            // the times are epoch seconds, and cpid/lpid are the tgids of
            // the creator and of the last shmat/shmdt.
            let mut perm = seg.perm;
            if seg.marked.load(Ordering::Relaxed) != 0 {
                perm.mode |= SHM_DEST as u32;
            }
            let ds = ShmIdDs {
                shm_perm: perm,
                shm_segsz: seg.pages * (PAGE_SIZE as usize),
                shm_atime: seg.atime.load(Ordering::Relaxed),
                shm_dtime: seg.dtime.load(Ordering::Relaxed),
                shm_ctime: seg.ctime,
                shm_cpid: seg.cpid,
                shm_lpid: seg.lpid.load(Ordering::Relaxed),
                shm_nattch: seg.nattch.load(Ordering::Relaxed) as u64,
                __unused4: 0,
                __unused5: 0,
            };
            unsafe {
                core::ptr::write_volatile(buf_ptr as *mut ShmIdDs, ds);
            }
            0
        }
        IPC_RMID => {
            seg.marked.store(1, Ordering::SeqCst);
            if seg.nattch.load(Ordering::SeqCst) == 0 {
                seg.free_frames();
                SHM_TABLE.lock().segments.remove(&shmid);
            }
            0
        }
        _ => EINVAL as u64,
    }
}

// ===========================================================================
// Message queues
// ===========================================================================

/// Maximum message text length -- Linux uapi <linux/msg.h> MSGMAX (8192).
/// `msgsnd` rejects anything longer with EINVAL (ipc/msg.c `do_msgsnd`
/// checks it against `ns->msg_ctlmax` before copying the text).
const MSGMAX: usize = 8192;

/// Return the message text even when it does not fit the caller's buffer,
/// truncating it -- Linux uapi <linux/msg.h> `MSG_NOERROR` (010000).
const MSG_NOERROR: i32 = 0o10000;

/// No message of desired type -- Linux errno 42, what a non-blocking
/// `msgrcv` on an empty queue returns. Not in the shared errno table
/// (`syscalls/mod.rs`), so it is local here like EIDRM/EFBIG.
const ENOMSG: u64 = (-42i64) as u64;

#[derive(Clone, Debug)]
struct SysvMsg {
    mtype: i64,
    mtext: Vec<u8>,
}

/// Linux `struct msqid64_ds` (asm-generic/msgbuf.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct MsqIdDs {
    pub msg_perm: IpcpPerm,
    pub msg_stime: u64,
    pub msg_rtime: u64,
    pub msg_ctime: u64,
    pub msg_cbytes: u64,
    pub msg_qnum: u64,
    pub msg_qbytes: u64,
    pub msg_lspid: u32,
    pub msg_lrpid: u32,
    pub __unused4: u64,
    pub __unused5: u64,
}

const _: () = assert!(core::mem::size_of::<MsqIdDs>() == 120);

struct MsgQueue {
    id: i32,
    key: key_t,
    perm: IpcpPerm,
    ctime: u64,
    qbytes: u64,
    cbytes: AtomicU64,
    qnum: AtomicU32,
    marked: AtomicU32,
    /// The queued messages. A LEAF lock (AGENTS.md §1): never take
    /// MSG_TABLE or park while holding it; wake waiters after dropping it.
    msgs: SpinLock<VecDeque<SysvMsg>>,
}

struct SysvMsgTable {
    queues: BTreeMap<i32, Arc<MsgQueue>>,
    next_id: AtomicI32,
}

static MSG_TABLE: SpinLock<SysvMsgTable> = SpinLock::new(SysvMsgTable {
    queues: BTreeMap::new(),
    next_id: AtomicI32::new(1),
});

fn msg_lookup(id: i32) -> Option<Arc<MsgQueue>> {
    MSG_TABLE.lock().queues.get(&id).cloned()
}

pub fn sys_msgget(key: key_t, msgflg: i32) -> u64 {
    let mut tbl = MSG_TABLE.lock();
    if key != IPC_PRIVATE {
        if let Some(q) = tbl.queues.values().find(|q| q.key == key) {
            if (msgflg & IPC_CREAT) != 0 && (msgflg & IPC_EXCL) != 0 {
                return EEXIST as u64;
            }
            return q.id as u64;
        }
    }
    if (msgflg & IPC_CREAT) == 0 {
        return ENOENT as u64;
    }
    let id = tbl.next_id.fetch_add(1, Ordering::SeqCst);
    let now = hooks::ticks();
    let (uid, gid) = hooks::mq_uid_gid();
    let q = Arc::new(MsgQueue {
        id,
        key,
        perm: IpcpPerm {
            key,
            uid,
            gid,
            cuid: uid,
            cgid: gid,
            mode: (msgflg & 0o777) as u32,
            __seq: 0,
            __pad2: 0,
            __unused1: 0,
            __unused2: 0,
        },
        ctime: now,
        qbytes: 16384,
        cbytes: AtomicU64::new(0),
        qnum: AtomicU32::new(0),
        marked: AtomicU32::new(0),
        msgs: SpinLock::new(VecDeque::new()),
    });
    tbl.queues.insert(id, q.clone());
    id as u64
}

/// Copy `len` bytes from userspace `src` into a kernel Vec.
fn copy_from_user(src: u64, len: usize) -> Result<Vec<u8>, u64> {
    if !validate_user_range(src, len, false) {
        return Err(EFAULT);
    }
    Ok(unsafe { core::slice::from_raw_parts(src as *const u8, len) }.to_vec())
}

/// Copy `len` bytes from kernel slice into userspace `dst`.
fn copy_to_user(dst: u64, src: &[u8]) -> Result<(), u64> {
    if !validate_user_range(dst, src.len(), true) {
        return Err(EFAULT);
    }
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, src.len());
    }
    Ok(())
}

/// Record the lost-wakeup baseline before a readiness re-check: the
/// `PipeWait` park arm (smp.rs) compares `PIPE_WAKE_SEQ` against this value
/// after registering the thread, so a wake landing between the check and
/// the park resumes it immediately instead of being slept through. Same
/// discipline as `semop_common`; `wake_pipe_waiters()` takes SCHEDULER
/// exactly so that compare is exact.
fn record_pipe_baseline() {
    hooks::record_pipe_baseline();
}

fn park_pipe_wait() {
    hooks::park_pipe_wait(None);
}

pub fn sys_msgsnd(msqid: i32, msgp: u64, msgsz: usize, msgflg: i32) -> u64 {
    let q = match msg_lookup(msqid) {
        Some(q) => q,
        None => return EINVAL as u64,
    };
    // Linux do_msgsnd: msgsz > MSGMAX is EINVAL before the text copy.
    if msgsz > MSGMAX {
        return EINVAL as u64;
    }
    if !validate_user_range(msgp, 8, false) {
        return EFAULT as u64;
    }
    let mtype = unsafe { core::ptr::read_volatile(msgp as *const i64) };
    if mtype <= 0 {
        return EINVAL as u64;
    }
    let mtext = if msgsz > 0 {
        match copy_from_user(msgp + 8, msgsz) {
            Ok(v) => v,
            Err(e) => return e,
        }
    } else {
        Vec::new()
    };

    let nonblock = (msgflg & IPC_NOWAIT) != 0;

    loop {
        // Lost-wakeup baseline BEFORE the queue re-check (see
        // record_pipe_baseline): a msgrcv that frees space between this
        // check and the park bumps the seq, so the park returns instead of
        // sleeping through the wake.
        record_pipe_baseline();

        let mut park = false;
        {
            let mut mq = q.msgs.lock();
            // Removed while we held the Arc: EIDRM, like Linux for an
            // object it still references (semop_common does the same).
            if q.marked.load(Ordering::SeqCst) != 0 {
                return EIDRM;
            }
            let cur = q.cbytes.load(Ordering::Relaxed);
            if cur.saturating_add(msgsz as u64) > q.qbytes {
                if nonblock {
                    return EAGAIN as u64;
                }
                park = true;
            } else {
                mq.push_back(SysvMsg { mtype, mtext: mtext.clone() });
                q.cbytes.fetch_add(msgsz as u64, Ordering::Relaxed);
                q.qnum.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !park {
            // Wake receivers AFTER dropping the queue lock:
            // wake_pipe_waiters() takes SCHEDULER, and q.msgs is a leaf that
            // must never be held across it (AGENTS.md §1).
            wake_pipe_waiters();
            return 0;
        }
        // A pending unmasked signal: an interruptible wait returns without
        // sleeping; surfacing it as EINTR matches the semaphore path.
        if hooks::signal_ready() != 0 {
            return EINTR as u64;
        }
        park_pipe_wait();
        if hooks::signal_ready() != 0 {
            return EINTR as u64;
        }
        // Woken: retry from the top. Space may have been freed, or the
        // queue may have been removed (the marked check reports EIDRM).
    }
}

pub fn sys_msgrcv(msqid: i32, msgp: u64, msgsz: usize, msgtyp: i64, msgflg: i32) -> u64 {
    let q = match msg_lookup(msqid) {
        Some(q) => q,
        None => return EINVAL as u64,
    };
    let nonblock = (msgflg & IPC_NOWAIT) != 0;
    let noerror = (msgflg & MSG_NOERROR) != 0;

    loop {
        // Lost-wakeup baseline BEFORE the queue re-check (see
        // record_pipe_baseline): a msgsnd that queues a message between this
        // check and the park bumps the seq, so the park returns instead of
        // sleeping through the wake.
        record_pipe_baseline();

        let mut out: Option<SysvMsg> = None;
        let mut err: Option<u64> = None;
        {
            let mut mq = q.msgs.lock();
            // Linux find_msg(): 0 = first, >0 = first of that type,
            // <0 = lowest type <= |msgtyp|.
            let pos = match msgtyp {
                0 => mq.front().map(|_| 0),
                t if t > 0 => mq.iter().position(|m| m.mtype == t),
                t => {
                    let limit = t.saturating_neg();
                    let mut best: Option<(usize, i64)> = None;
                    for (i, m) in mq.iter().enumerate() {
                        if m.mtype <= limit {
                            match best {
                                None => best = Some((i, m.mtype)),
                                Some((_, bt)) if m.mtype < bt => best = Some((i, m.mtype)),
                                _ => {}
                            }
                        }
                    }
                    best.map(|(i, _)| i)
                }
            };
            match pos {
                Some(pos) => {
                    // Linux: a message longer than the buffer is E2BIG and
                    // STAYS queued unless MSG_NOERROR truncates it.
                    if msgsz < mq[pos].mtext.len() && !noerror {
                        err = Some(E2BIG as u64);
                    } else {
                        let msg = mq.remove(pos).unwrap();
                        q.cbytes.fetch_sub(msg.mtext.len() as u64, Ordering::Relaxed);
                        q.qnum.fetch_sub(1, Ordering::Relaxed);
                        out = Some(msg);
                    }
                }
                None => {
                    if q.marked.load(Ordering::SeqCst) != 0 {
                        err = Some(EIDRM);
                    } else if nonblock {
                        // Linux: empty queue + IPC_NOWAIT is ENOMSG.
                        err = Some(ENOMSG);
                    } else {
                        // Fall through to park after releasing mq.
                    }
                }
            }
        }
        if let Some(e) = err {
            return e;
        }
        if let Some(msg) = out {
            // Linux msgrcv ABI: the mtype goes to msgp[0] and the text to
            // msgp[8..], but the RETURN VALUE counts the text only
            // (host-Linux oracle: 6-byte send returns 6, mtype at offset 0).
            let hdr = msg.mtype.to_le_bytes();
            let copy_len = msgsz.min(msg.mtext.len());
            let mut buf = Vec::with_capacity(8 + copy_len);
            buf.extend_from_slice(&hdr);
            buf.extend_from_slice(&msg.mtext[..copy_len]);
            let copied = copy_to_user(msgp, &buf);
            // Space freed: wake blocked senders (and any other pipe waiter)
            // with no queue lock held.
            wake_pipe_waiters();
            return match copied {
                Ok(()) => copy_len as u64,
                Err(e) => e,
            };
        }
        if hooks::signal_ready() != 0 {
            return EINTR as u64;
        }
        park_pipe_wait();
        if hooks::signal_ready() != 0 {
            return EINTR as u64;
        }
        // Woken: retry from the top (a message may have arrived, or the
        // queue may have been removed -- the marked check reports EIDRM).
    }
}

pub fn sys_msgctl(msqid: i32, cmd: i32, buf_ptr: u64) -> u64 {
    let q = match msg_lookup(msqid) {
        Some(q) => q,
        None => return EINVAL as u64,
    };
    match cmd {
        IPC_STAT => {
            if !validate_user_range(buf_ptr, core::mem::size_of::<MsqIdDs>(), true) {
                return EFAULT as u64;
            }
            let ds = MsqIdDs {
                msg_perm: q.perm,
                msg_stime: 0,
                msg_rtime: 0,
                msg_ctime: q.ctime,
                msg_cbytes: q.cbytes.load(Ordering::Relaxed),
                msg_qnum: q.qnum.load(Ordering::Relaxed) as u64,
                msg_qbytes: q.qbytes,
                msg_lspid: 0,
                msg_lrpid: 0,
                __unused4: 0,
                __unused5: 0,
            };
            unsafe {
                core::ptr::write_volatile(buf_ptr as *mut MsqIdDs, ds);
            }
            0
        }
        IPC_RMID => {
            // Mark under the queue lock so a concurrent msgsnd/msgrcv
            // either completes against a live queue or observes the mark
            // (its check is under the same lock). Lock order: MSG_TABLE is
            // not held here -- q.msgs is a leaf.
            {
                let _mq = q.msgs.lock();
                q.marked.store(1, Ordering::SeqCst);
            }
            if q.qnum.load(Ordering::Relaxed) == 0 {
                MSG_TABLE.lock().queues.remove(&msqid);
            }
            // Wake blocked senders/receivers so they observe `marked` and
            // leave with EIDRM (Linux freeque does the same). No queue lock
            // is held here.
            wake_pipe_waiters();
            0
        }
        _ => EINVAL as u64,
    }
}

// ===========================================================================
// Semaphores
// ===========================================================================

/// Linux `struct semid64_ds` (asm-generic/sembuf.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct SemIdDs {
    pub sem_perm: IpcpPerm,
    pub sem_otime: u64,
    pub sem_ctime: u64,
    pub sem_nsems: u64,
    pub __unused3: u64,
    pub __unused4: u64,
}

const _: () = assert!(core::mem::size_of::<SemIdDs>() == 88);

struct SemArray {
    id: i32,
    key: key_t,
    perm: IpcpPerm,
    ctime: u64,
    values: SpinLock<Vec<i32>>,
    /// Per-process SEM_UNDO adjustments, the `semadj` array of Linux's
    /// `struct sem_undo`: `undo[pid][semnum]` is added to the semaphore
    /// when process `pid` exits (it is the negative of every committed
    /// `SEM_UNDO` operation). Keyed by the process pid, not the thread id,
    /// so all threads of one process share one entry (Linux shares the
    /// undo list through CLONE_SYSVSEM); a forked child has a new pid and
    /// therefore starts empty, exactly like Linux. Lock order: this lock is
    /// always taken INSIDE `values` (values -> undo) so a commit and an
    /// exit-time application of the same set serialize.
    undo: SpinLock<BTreeMap<u64, Vec<i32>>>,
    marked: AtomicU32,
    /// Reserved for GETNCNT/GETZCNT (unimplemented): the park path no
    /// longer pushes here -- entries were never removed, so they only
    /// accumulated, and wakeups are broadcast through PIPE_WAKE_SEQ.
    #[allow(dead_code)]
    waiters: SpinLock<Vec<(usize, i16, bool, u64)>>,
}

struct SysvSemTable {
    arrays: BTreeMap<i32, Arc<SemArray>>,
    next_id: AtomicI32,
}

static SEM_TABLE: SpinLock<SysvSemTable> = SpinLock::new(SysvSemTable {
    arrays: BTreeMap::new(),
    next_id: AtomicI32::new(1),
});

fn sem_lookup(id: i32) -> Option<Arc<SemArray>> {
    SEM_TABLE.lock().arrays.get(&id).cloned()
}

pub fn sys_semget(key: key_t, nsems: i32, semflg: i32) -> u64 {
    if nsems < 0 {
        return EINVAL as u64;
    }
    let mut tbl = SEM_TABLE.lock();
    if key != IPC_PRIVATE {
        if let Some(a) = tbl.arrays.values().find(|a| a.key == key) {
            if (semflg & IPC_CREAT) != 0 && (semflg & IPC_EXCL) != 0 {
                return EEXIST as u64;
            }
            return a.id as u64;
        }
    }
    if (semflg & IPC_CREAT) == 0 {
        return ENOENT as u64;
    }
    // ipc/sem.c newary(): a NEW set needs at least one semaphore. An
    // existing key was already returned above (sem_more_checks accepts
    // nsems == 0 there), so this only rejects the create path.
    if nsems == 0 {
        return EINVAL as u64;
    }
    let id = tbl.next_id.fetch_add(1, Ordering::SeqCst);
    let now = hooks::ticks();
    let (uid, gid) = hooks::mq_uid_gid();
    let count = nsems as usize;
    let a = Arc::new(SemArray {
        id,
        key,
        perm: IpcpPerm {
            key,
            uid,
            gid,
            cuid: uid,
            cgid: gid,
            mode: (semflg & 0o777) as u32,
            __seq: 0,
            __pad2: 0,
            __unused1: 0,
            __unused2: 0,
        },
        ctime: now,
        values: SpinLock::new(alloc::vec![0; count]),
        undo: SpinLock::new(BTreeMap::new()),
        marked: AtomicU32::new(0),
        waiters: SpinLock::new(Vec::new()),
    });
    tbl.arrays.insert(id, a.clone());
    id as u64
}

pub fn sys_semctl(semid: i32, semnum: i32, cmd: i32, arg_ptr: u64) -> u64 {
    // Linux ksys_semctl rejects a negative id before the command switch,
    // but semctl_setval() validates the SETVAL value before it looks the
    // set up: for a non-negative id an out-of-range value is ERANGE even
    // when the set does not exist (verified on host Linux 7.3.6).
    if semid >= 0 && cmd == SETVAL {
        let val = arg_ptr as i32;
        if !(0..=SEMVMX).contains(&val) {
            return ERANGE as u64;
        }
    }
    let a = match sem_lookup(semid) {
        Some(a) => a,
        None => return EINVAL as u64,
    };
    match cmd {
        GETVAL => {
            let v = a.values.lock();
            if semnum < 0 || semnum as usize >= v.len() {
                return EINVAL as u64;
            }
            v[semnum as usize] as u64
        }
        SETVAL => {
            let (rc, changed) = {
                let mut v = a.values.lock();
                // Linux (semctl_main, SETVAL) checks the value range BEFORE the
                // semnum range: an out-of-range value is ERANGE even when
                // semnum is also invalid (verified against host Linux).
                let val = arg_ptr as i32;
                if val < 0 || val > SEMVMX {
                    (ERANGE as u64, false)
                } else if semnum < 0 || semnum as usize >= v.len() {
                    (EINVAL as u64, false)
                } else {
                    let old = v[semnum as usize];
                    v[semnum as usize] = val;
                    // Linux semctl_setval(): every undo struct of the set has
                    // its adjustment for THIS semaphore zeroed -- the caller
                    // chose an absolute value, so pending undo credit for it
                    // is discarded (host oracle: a later exit leaves val
                    // untouched). Lock order values -> undo.
                    let mut undo = a.undo.lock();
                    for adj in undo.values_mut() {
                        if let Some(x) = adj.get_mut(semnum as usize) {
                            *x = 0;
                        }
                    }
                    (0, old != val)
                }
            };
            // A changed value can satisfy a blocked semop (negative op needs
            // an increase, wait-for-zero a decrease): wake after the guard
            // drops (wake_pipe_waiters takes SCHEDULER).
            if changed {
                wake_pipe_waiters();
            }
            rc
        }
        GETALL => {
            // Copy the values out under the lock and release it BEFORE the
            // user-memory write below: validate_user_range demand-faults and
            // the raw write can fault, and a fault is a park-able mm
            // operation (file-backed demand paging does block I/O before it
            // takes the mm read). Holding `values` across that park is the
            // AGENTS.md §16.16 guard-across-park violation.
            let vals: Vec<u16> = {
                let v = a.values.lock();
                v.iter().map(|x| *x as u16).collect()
            };
            // Linux copies one `unsigned short` per semaphore.
            if !validate_user_range(arg_ptr, vals.len() * 2, true) {
                return EFAULT as u64;
            }
            // SAFETY: validate_user_range above proved the whole array
            // writable by the caller.
            let slice =
                unsafe { core::slice::from_raw_parts_mut(arg_ptr as *mut u16, vals.len()) };
            slice.copy_from_slice(&vals);
            0
        }
        SETALL => {
            // Read the user array BEFORE taking `values`: validate_user_range
            // demand-faults and the raw read can fault, and a fault is a
            // park-able mm operation (AGENTS.md §16.16). The array length is
            // fixed when the set is created, so sampling it here is exact.
            let nsems = a.values.lock().len();
            // Linux copies one `unsigned short` per semaphore.
            if !validate_user_range(arg_ptr, nsems * 2, false) {
                return EFAULT as u64;
            }
            // SAFETY: validate_user_range above proved the whole array
            // readable by the caller.
            let user: Vec<u16> =
                unsafe { core::slice::from_raw_parts(arg_ptr as *const u16, nsems) }.to_vec();
            let (rc, changed) = {
                let mut v = a.values.lock();
                // Linux validates every element (0..=SEMVMX) before applying
                // any of them; an out-of-range element is ERANGE with the
                // array left unchanged.
                if user.iter().any(|x| *x as i32 > SEMVMX) {
                    (ERANGE as u64, false)
                } else {
                    let mut changed = false;
                    for (i, x) in user.iter().enumerate() {
                        if v[i] != *x as i32 {
                            changed = true;
                        }
                        v[i] = *x as i32;
                    }
                    // Linux semctl_main(SETALL): every undo struct's
                    // whole adjustment array is zeroed (absolute values
                    // were chosen). Lock order values -> undo.
                    let mut undo = a.undo.lock();
                    for adj in undo.values_mut() {
                        adj.fill(0);
                    }
                    (0, changed)
                }
            };
            // Same wake rule as SETVAL: the whole array may have changed.
            if changed {
                wake_pipe_waiters();
            }
            rc
        }
        IPC_STAT => {
            if !validate_user_range(arg_ptr, core::mem::size_of::<SemIdDs>(), true) {
                return EFAULT as u64;
            }
            let ds = SemIdDs {
                sem_perm: a.perm,
                sem_otime: 0,
                sem_ctime: a.ctime,
                sem_nsems: a.values.lock().len() as u64,
                __unused3: 0,
                __unused4: 0,
            };
            unsafe {
                core::ptr::write_volatile(arg_ptr as *mut SemIdDs, ds);
            }
            0
        }
        IPC_RMID => {
            a.marked.store(1, Ordering::SeqCst);
            SEM_TABLE.lock().arrays.remove(&semid);
            // Linux freeary(): the undo entries of a removed set are dead.
            // Taking `values` first serializes this clear against a semop
            // commit in flight (commit holds values -> undo); otherwise a
            // commit that already passed its `marked` check could re-insert
            // an entry after the clear. No `values` holder parks, so this is
            // bounded, and values -> undo is the documented order.
            {
                let _v = a.values.lock();
                a.undo.lock().clear();
            }
            // Waiters hold the Arc, not the table entry: wake them so each
            // observes `marked` and returns EIDRM instead of sleeping on a
            // set nothing can ever signal again.
            wake_pipe_waiters();
            0
        }
        _ => EINVAL as u64,
    }
}

/// Apply and drop one process's SEM_UNDO adjustments (Linux `exit_sem`).
///
/// Called from the process-exit teardown (last thread only) with the
/// process pid. For every set still in `SEM_TABLE` the recorded `semadj`
/// array is removed and added to the semaphore values: a negative result is
/// clamped to 0 (Linux does exactly that -- the undo of a positive op can
/// drive a semaphore below zero when someone else consumed the value; a
/// host-Linux oracle confirmed the clamp), and a changed set wakes its
/// waiters. Sets removed by IPC_RMID are skipped (their undo entries were
/// cleared by IPC_RMID; Linux's `exit_sem` also skips a set it cannot find).
///
/// Lock order: `SEM_TABLE` only to snapshot the set list (released before
/// any set lock), then `values` -> `undo` per set -- the same order the
/// commit point in `semop_common` uses.
pub fn sem_undo_exit(pid: u64) {
    if pid == 0 {
        return;
    }
    let sets: Vec<Arc<SemArray>> = SEM_TABLE.lock().arrays.values().cloned().collect();
    for a in sets {
        let mut v = a.values.lock();
        if a.marked.load(Ordering::SeqCst) != 0 {
            a.undo.lock().remove(&pid);
            continue;
        }
        // Statement temporary: the undo guard is released before the loop.
        let adj = a.undo.lock().remove(&pid);
        let Some(adj) = adj else { continue };
        let mut changed = false;
        for (i, d) in adj.iter().enumerate() {
            if *d == 0 || i >= v.len() {
                continue;
            }
            // Linux clamps the undone value into [0, SEMVMX]: the lower
            // bound because someone else may have consumed the value, the
            // upper because someone else may have raised it back to SEMVMX
            // while our undo credit was pending (both bounds confirmed on
            // host Linux 7.3.6 with plain semops, artifacts/ltp-kfix2/clamp.c).
            let new = v[i].saturating_add(*d).clamp(0, SEMVMX);
            if new != v[i] {
                v[i] = new;
                changed = true;
            }
        }
        drop(v);
        if changed {
            // Any value change can satisfy a waiter (same rule as a semop
            // commit). No lock held: wake_pipe_waiters takes SCHEDULER.
            wake_pipe_waiters();
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct sembuf {
    pub sem_num: u16,
    pub sem_op: i16,
    pub sem_flg: i16,
}

/// `semop(2)` (syscall 65): `semtimedop` with no timeout.
pub fn sys_semop(semid: i32, sops_ptr: u64, nsops: usize) -> u64 {
    semop_common(semid, sops_ptr, nsops, None)
}

/// `semtimedop(2)` (syscall 220): `semop` bounded by a relative
/// `struct timespec` at `timeout_ptr`; a null pointer is exactly `semop`.
/// The deadline is converted once to the kernel TICKS clock (ms) and
/// parked as `PipeWaitDeadline`, which the timer wheel expires -- so a
/// blocked wait is always bounded when the caller asked for a bound.
pub fn sys_semtimedop(semid: i32, sops_ptr: u64, nsops: usize, timeout_ptr: u64) -> u64 {
    let deadline = if timeout_ptr == 0 {
        None
    } else {
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        if !validate_user_range(timeout_ptr, core::mem::size_of::<Timespec>(), false) {
            return EFAULT as u64;
        }
        // SAFETY: validate_user_range proved the whole timespec readable.
        // read_unaligned: the user pointer need not be naturally aligned.
        let ts = unsafe { core::ptr::read_unaligned(timeout_ptr as *const Timespec) };
        if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
            return EINVAL as u64;
        }
        // Round up to the next millisecond: TICKS advances in real ms
        // (time.rs), and rounding down could return EAGAIN early.
        let ms = (ts.tv_sec as u64)
            .saturating_mul(1000)
            .saturating_add(((ts.tv_nsec as u64) + 999_999) / 1_000_000);
        let now = hooks::ticks();
        Some(now.saturating_add(ms))
    };
    semop_common(semid, sops_ptr, nsops, deadline)
}

/// Shared `semop`/`semtimedop` core (Linux `do_semtimedop`).
///
/// Wait protocol (AGENTS.md §16.16 -- no guard across a park): the whole
/// operation is decided under ONE `values` lock hold. If an op would
/// block, that lock is released BEFORE parking on `PIPE_WAIT_QUEUE`
/// (the broadcast fd-activity queue, so a semaphore change reaches us as
/// a `wake_pipe_waiters` bump). Nothing is written speculatively, so
/// there is no partial state to undo across the park; on wake the whole
/// operation is re-evaluated from scratch.
fn semop_common(semid: i32, sops_ptr: u64, nsops: usize, deadline: Option<u64>) -> u64 {
    // Linux ipc/sem.c: nsops < 1 -> EINVAL, nsops > SEMOPM -> E2BIG, both
    // before the user copy (so nsops * sizeof(sembuf) cannot overflow).
    if nsops == 0 {
        return EINVAL as u64;
    }
    if nsops > SEMOPM {
        return E2BIG as u64;
    }
    let a = match sem_lookup(semid) {
        Some(a) => a,
        None => return EINVAL as u64,
    };
    if !validate_user_range(sops_ptr, nsops * core::mem::size_of::<sembuf>(), false) {
        return EFAULT as u64;
    }
    // Copy into kernel memory before evaluating: the retry loop re-reads the
    // ops after every park, and a user array can be changed or unmapped while
    // we sleep (Linux copies with copy_from_user for the same reason).
    // SAFETY: validate_user_range above proved the whole array readable now;
    // the copy is the only read of it.
    let sops: Vec<sembuf> =
        unsafe { core::slice::from_raw_parts(sops_ptr as *const sembuf, nsops) }.to_vec();
    let sops = sops.as_slice();

    // SEM_UNDO owner: the process (not the calling thread), fetched once
    // before any set lock -- process.lock() is the innermost lock
    // (AGENTS.md §1) and must not be taken while `values` is held.
    let pid = hooks::current_pid();

    loop {
        // Lost-wakeup baseline recorded BEFORE the values re-check: the
        // PipeWait park arm (smp.rs) pushes the thread, then compares
        // PIPE_WAKE_SEQ against this baseline. A wake that lands between
        // our re-check and the park bumps the seq, so the park returns
        // immediately instead of sleeping through it. Same discipline as
        // epoll.rs:1121; wake_pipe_waiters() takes SCHEDULER exactly so
        // this compare is exact.
        {
            hooks::record_pipe_baseline();
        }

        let mut park = false;
        let mut ret = 0u64;
        let mut changed = false;
        {
            let mut v = a.values.lock();

            // Removed while we held the Arc (IPC_RMID drops the table entry
            // immediately): report EIDRM like Linux does for an object it
            // still references, instead of operating on a dead set.
            if a.marked.load(Ordering::SeqCst) != 0 {
                return EIDRM;
            }

            // Linux validates every sem_num before performing any op and
            // reports an out-of-range one as EFBIG (ipc/sem.c), not EINVAL
            // (host-Linux oracle: semop(set with 1 sem, num 99) = EFBIG).
            for op in sops.iter() {
                if op.sem_num as usize >= v.len() {
                    return EFBIG;
                }
            }

            // Committed semadj for this process (Linux `un->semadj`),
            // copied out under values -> undo: the shadow pass below must
            // check each prospective adjustment without holding `undo`.
            let undo_ops =
                pid != 0 && sops.iter().any(|op| (op.sem_flg as i32 & SEM_UNDO) != 0);
            let committed_undo: Vec<i32> = if undo_ops {
                a.undo
                    .lock()
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| alloc::vec![0; v.len()])
            } else {
                Vec::new()
            };
            // Shadow-apply in call order (a later op sees an earlier op's
            // result on the same semaphore). `v` is not touched until
            // every op is known to succeed -- all-or-nothing.
            let mut shadow: Vec<(usize, i32)> = Vec::with_capacity(nsops);
            let mut shadow_undo: Vec<(usize, i32)> = Vec::with_capacity(nsops);
            for op in sops.iter() {
                let idx = op.sem_num as usize;
                let cur = shadow
                    .iter()
                    .rev()
                    .find(|(i, _)| *i == idx)
                    .map(|(_, x)| *x)
                    .unwrap_or(v[idx]);
                let new = cur.wrapping_add(op.sem_op as i32);
                // Linux: a positive op may not push a semaphore past
                // SEMVMX (ERANGE, nothing applied -- host oracle confirms
                // the value is unchanged).
                if op.sem_op > 0 && new > SEMVMX {
                    ret = ERANGE as u64;
                    break;
                }
                // Linux would-block rule: sem_op < 0 waits for the value
                // to reach -sem_op; sem_op == 0 waits for zero; sem_op > 0
                // never blocks.
                let would_block = if op.sem_op == 0 { cur != 0 } else { new < 0 };
                if would_block {
                    if (op.sem_flg as i32 & IPC_NOWAIT) != 0 {
                        ret = EAGAIN as u64;
                    } else if a.marked.load(Ordering::SeqCst) != 0 {
                        ret = EIDRM;
                    } else {
                        park = true;
                    }
                    break;
                }
                // Linux perform_atomic_semop: once the op is known to
                // proceed, a SEM_UNDO adjustment outside [-SEMAEM-1,
                // SEMAEM] is ERANGE too (semadj is a short). Nothing is
                // applied; the lower bound is one past i16::MIN because
                // -SEMAEM-1 == -32768 is a representable semadj.
                if undo_ops && (op.sem_flg as i32 & SEM_UNDO) != 0 {
                    let base = shadow_undo
                        .iter()
                        .rev()
                        .find(|(i, _)| *i == idx)
                        .map(|(_, x)| *x)
                        .unwrap_or(committed_undo[idx]);
                    let nu = base - op.sem_op as i32;
                    if nu < -SEMAEM - 1 || nu > SEMAEM {
                        ret = ERANGE as u64;
                        break;
                    }
                    shadow_undo.push((idx, nu));
                }
                shadow.push((idx, new));
            }

            if !park && ret == 0 {
                // Every op can proceed: commit together. This is the ONE
                // point where a completed semop becomes visible, so the
                // SEM_UNDO bookkeeping is recorded here -- exactly once per
                // op, and never in the retry path (a blocked call re-enters
                // the loop from scratch and only the committing iteration
                // reaches this block): semadj[num] -= sem_op for each
                // SEM_UNDO op, applied in full at exit by sem_undo_exit.
                for (idx, val) in shadow.iter() {
                    if v[*idx] != *val {
                        changed = true;
                    }
                    v[*idx] = *val;
                }
                if !shadow_undo.is_empty() {
                    // Nested under `values` (values -> undo, see the field
                    // comment); the guard is a statement temporary. The
                    // shadow entries were range-checked above and hold the
                    // final semadj per op, so writing them in order leaves
                    // the last op's value for a duplicated sem_num.
                    let mut undo = a.undo.lock();
                    let adj = undo
                        .entry(pid)
                        .or_insert_with(|| alloc::vec![0i32; v.len()]);
                    for (idx, val) in shadow_undo.iter() {
                        adj[*idx] = *val;
                    }
                }
            }
        }

        if !park {
            if ret == 0 && changed {
                // Any value change can satisfy a sleeper (an increase a
                // negative op, a decrease a wait-for-zero), so wake them
                // all; they re-check from scratch. Called with no lock
                // held -- wake_pipe_waiters takes SCHEDULER.
                wake_pipe_waiters();
            }
            return ret;
        }

        // Still blocked past the caller's deadline: Linux returns EAGAIN.
        if let Some(d) = deadline {
            if (hooks::ticks()) >= d {
                return EAGAIN as u64;
            }
        }

        // Register-then-park: pending_block is the park reason; the park
        // arm re-checks PIPE_WAKE_SEQ against the baseline set above. A
        // timed wait uses the deadline variant so the timer wheel expires
        // it (block_current_thread registers `target.deadline()`).
        hooks::park_pipe_wait(deadline);

        // Woken: Linux checks a signal before retrying; the set may also
        // have been removed while we slept.
        if hooks::signal_ready() != 0 {
            return EINTR as u64;
        }
        if a.marked.load(Ordering::SeqCst) != 0 {
            return EIDRM;
        }
        // Otherwise retry the whole operation from scratch.
    }
}
