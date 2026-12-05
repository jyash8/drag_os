//! Formal verification of System V IPC Linux-compatibility invariants.
//!
//! Run: `/home/jyash8/.cargo/bin/verus crates/kernel/src/verus/sysv_ipc.rs --verify-root`
//!
//! Modelled kernel code: `crates/kernel/src/ipc/sysv.rs` — `sys_shmget`
//! (:138-194), `ShmSegment::dec_nattch` (:98-104), `sys_shmdt` (:248-283),
//! `sys_shmctl` IPC_RMID arm (:314-321), `sys_msgsnd` (:444-529), and the
//! single-op core of `sys_semop` (:805-857). Errno/flag values are the
//! kernel's (`sysv.rs:32-36`, `syscalls/mod.rs:68-85`); flag constants are
//! modelled as `u32` bitmasks of the kernel's `i32` values.
//!
//! Miniature boundary (audit C7): kernel segment state is an
//! `ShmSegment` { id, key, phys, pages, perm, ctime, `nattch: AtomicU32`,
//! `marked: AtomicU32` } (sysv.rs:86-95) inside `SHM_TABLE:
//! SpinLock<BTreeMap<...>>` (:123-126). The model's `ShmSeg`
//! { size, nattch, marked_rmid, freed } has no key/phys/pages/perm/ctime,
//! no lock, and no atomics. `wf()` is a MODEL-ONLY predicate — the kernel
//! has no combined well-formedness invariant tying size/marked/nattch
//! together (its closest analogues are `pages >= 1`, from size 0 rounding
//! up to one page at :139, and the `marked && nattch == 0` free condition
//! at :100/:316). `freed` abstracts "frames returned to the allocator";
//! the detach path frees frames without removing the table entry
//! (:100-102) while the RMID path also removes it (:316-319) — the model
//! conflates the two into one boolean.
//!
//! Alignments to actual kernel behaviour (audit C7):
//! - `shmget`: there is NO EINVAL path in `sys_shmget` — not for
//!   `size == 0` (rounded up to 1 page, :139, and ignored entirely when an
//!   existing segment is returned, :147) and not for
//!   `req_size > existing_size` (existing segment returned regardless,
//!   :147). The former EINVAL ensures are deleted; the model instead
//!   proves the result is one of {success, EEXIST (:145), ENOENT (:151),
//!   ENOMEM (:157)}. Success is abstracted as `0` (any id; the kernel
//!   returns the existing/new segment id, >= 1). `IPC_PRIVATE` (key 0)
//!   skips the key lookup (:142), modelled by `is_private`.
//! - `semop`: semaphore values are `i32` (sysv.rs:665) with wrapping
//!   addition (:828), not `u16` — there is no upper-bound EINVAL. A
//!   would-block op (`new < 0`) returns EAGAIN only under IPC_NOWAIT
//!   (:835-837); otherwise the kernel parks the thread and, after wakeup,
//!   returns EINTR without retrying the op (:838-849). The model encodes
//!   exactly those three return cases for a single op.
//! - `msgsnd`: `msgsz > qbytes` is EINVAL regardless of flags (:449-451);
//!   a full queue is EAGAIN only under IPC_NOWAIT (:496-499), otherwise
//!   the kernel parks and returns EINTR after wakeup without retrying
//!   success (:500-512).
//!
//! NOT modelled / scope limits:
//! - `sys_shmat` (:196-245) is NOT modelled. It never increments
//!   `seg.nattch` (it only appends the shmid to the process-local
//!   attachment list, :227, and maps a VMA; EINVAL at :199, ENOMEM at
//!   :231 are also unmodelled). The former `shmat_seg` lemma
//!   (`nattch + 1`) contradicted the kernel and is deleted. Consequence:
//!   the `nattch` accounting in `shmdt_seg`/`shmctl_rmid` is conditional
//!   on an `nattch` value that the kernel's attach path does not
//!   maintain — in the kernel `dec_nattch` decrements from whatever the
//!   atomic holds (starting at 0, :189). `shmdt_seg` therefore requires
//!   `nattch > 0`, scoping out the kernel's wrapping `fetch_sub` at 0
//!   (:99). No-matching-VMA EINVAL in `sys_shmdt` (:267-269) is also
//!   unmodelled (the model assumes the detach target was found).
//! - Permission/ownership checks: the kernel stores mode bits
//!   (sysv.rs:182) but performs no permission gating in the modelled
//!   paths; none is modelled here.
//! - `semop`: multi-op atomicity/undo (:822-834), `sem_num` validation
//!   EINVAL (:816-820), and the parking/waiter mechanism are unmodelled.
//!   The wrapping_add corner (positive op at `i32::MAX` wraps negative
//!   and takes the would-block path, :828) is excluded by the
//!   precondition on `semop_step`.
//! - `msgsnd`: the waiting-receiver shortcut (:470-492, returns 0 even
//!   when the queue is full) is unmodelled — the model assumes no
//!   waiting receiver matches. Unknown-queue EINVAL (:447),
//!   `mtype <= 0` EINVAL (:456-458), and EFAULT (:452-454) are
//!   unmodelled. `max_bytes` abstracts the fixed `qbytes = 16384`
//!   (:413). `msgrcv`/`msgctl`/`semget`/`semctl` are unmodelled.

use vstd::prelude::*;

verus! {

pub const IPC_CREAT: u32 = 0o1000;
pub const IPC_EXCL: u32 = 0o2000;
pub const IPC_NOWAIT: u32 = 0o4000;
pub const IPC_RMID: u32 = 0;

pub const EINVAL: i64 = -22;
pub const EEXIST: i64 = -17;
pub const ENOENT: i64 = -2;
pub const EAGAIN: i64 = -11;
pub const ENOMEM: i64 = -12;
pub const EINTR: i64 = -4;

/// Model miniature of the kernel's `ShmSegment` (sysv.rs:86-95) — see the
/// module header for what is abstracted away. `size` corresponds to
/// `pages * PAGE_SIZE` (`shm_segsz`, sysv.rs:300).
pub struct ShmSeg {
    pub size: usize,
    pub nattch: usize,
    pub marked_rmid: bool,
    pub freed: bool,
}

impl ShmSeg {
    /// Model-only well-formedness predicate; the kernel has no equivalent
    /// combined invariant (see module header).
    pub open spec fn wf(&self) -> bool {
        self.size > 0 && (!self.freed || (self.marked_rmid && self.nattch == 0))
    }
}

/// `sys_shmget` return cases (sysv.rs:138-194), mirroring branch order:
/// existing named segment first (EEXIST only under CREAT|EXCL, else the
/// existing id regardless of requested size), then ENOENT without
/// IPC_CREAT, then ENOMEM on frame-allocation failure, else success.
/// There is no EINVAL return in the kernel function. `exists` is the
/// named-key lookup result and is meaningless (ignored) when
/// `is_private` holds (key == IPC_PRIVATE skips lookup, :142). Requested
/// size (including 0, rounded to one page at :139) does not affect the
/// return value and is deliberately not a parameter. Result `0` abstracts
/// "some segment id" (existing or newly allocated); the kernel returns
/// the actual id (>= 1).
pub fn shmget_check(is_private: bool, exists: bool, alloc_ok: bool, flags: u32) -> (res: i64)
    ensures
        !is_private && exists && (flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0 ==> res == EEXIST,
        !is_private && !exists && (flags & IPC_CREAT) == 0 ==> res == ENOENT,
        is_private && (flags & IPC_CREAT) == 0 ==> res == ENOENT,
        is_private && (flags & IPC_CREAT) != 0 && !alloc_ok ==> res == ENOMEM,
        !is_private && !exists && (flags & IPC_CREAT) != 0 && !alloc_ok ==> res == ENOMEM,
        res == 0 ==> (!is_private && exists && !((flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0))
            || (alloc_ok && (flags & IPC_CREAT) != 0 && !(!is_private && exists)),
        res == 0 || res == EEXIST || res == ENOENT || res == ENOMEM,
{
    if !is_private && exists {
        if (flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0 {
            return EEXIST;
        }
        return 0;
    }
    if (flags & IPC_CREAT) == 0 {
        return ENOENT;
    }
    if !alloc_ok {
        return ENOMEM;
    }
    0
}

/// Detach accounting from `ShmSegment::dec_nattch` (sysv.rs:98-104) as
/// called by `sys_shmdt` (:278-280): decrement, and free frames iff
/// marked and the new count is 0. The `nattch > 0` precondition scopes
/// out the kernel's wrapping `fetch_sub` at 0 (:99); the not-found EINVAL
/// (:267-269) is unmodelled. Note the kernel attach path never increments
/// `nattch` (see module header), so this transition is conditional on an
/// `nattch` value maintained elsewhere.
pub fn shmdt_seg(seg: ShmSeg) -> (out: ShmSeg)
    requires
        seg.wf(),
        !seg.freed,
        seg.nattch > 0,
    ensures
        out.wf(),
        out.nattch == seg.nattch - 1,
        out.freed <==> (out.marked_rmid && out.nattch == 0),
{
    let new_nattch = seg.nattch - 1;
    let should_free = seg.marked_rmid && new_nattch == 0;
    ShmSeg {
        size: seg.size,
        nattch: new_nattch,
        marked_rmid: seg.marked_rmid,
        freed: should_free,
    }
}

/// `sys_shmctl` IPC_RMID arm (sysv.rs:314-321): set `marked`, and free
/// frames + remove the table entry iff `nattch == 0` at that moment.
/// The model's `freed` conflates frames-freed and table-removal.
pub fn shmctl_rmid(seg: ShmSeg) -> (out: ShmSeg)
    requires
        seg.wf(),
        !seg.freed,
    ensures
        out.wf(),
        out.marked_rmid,
        out.freed <==> (out.nattch == 0),
{
    let should_free = seg.nattch == 0;
    ShmSeg {
        size: seg.size,
        nattch: seg.nattch,
        marked_rmid: true,
        freed: should_free,
    }
}

/// Single-op core of `sys_semop` (sysv.rs:824-853) for one semaphore
/// value. Kernel values are `i32` and the addition is `wrapping_add`
/// (:828); the precondition excludes the wrapping corner (sum outside
/// `i32` range) so the modelled and kernel additions coincide. A
/// would-block result (`next < 0`, :829) is EAGAIN under IPC_NOWAIT
/// (:835-837) and EINTR otherwise — the kernel parks the thread and
/// returns EINTR after wakeup without applying the op (:838-849); the
/// park/waiter mechanism itself is unmodelled. There is no EINVAL
/// upper-bound case in the kernel.
pub fn semop_step(semval: i32, sem_op: i16, nowait: bool) -> (res: (i64, i32))
    requires
        i32::MIN as int <= semval as int + sem_op as int && semval as int + sem_op as int <= i32::MAX as int,
    ensures
        res.0 == 0 ==> (semval as int + sem_op as int >= 0 && res.1 as int == semval as int + sem_op as int),
        res.0 == EAGAIN ==> nowait && res.1 == semval,
        res.0 == EINTR ==> !nowait && res.1 == semval,
        res.0 == 0 || res.0 == EAGAIN || res.0 == EINTR,
{
    let next = semval.wrapping_add(sem_op as i32);
    assert(next as int == semval as int + sem_op as int);
    if next < 0 {
        if nowait {
            (EAGAIN, semval)
        } else {
            (EINTR, semval)
        }
    } else {
        (0, next)
    }
}

/// `sys_msgsnd` capacity cases (sysv.rs:449-451, :496-499, :500-512):
/// oversize message is EINVAL under any flags; a full queue is EAGAIN
/// only under IPC_NOWAIT, otherwise the kernel parks the sender and
/// returns EINTR after wakeup without retrying. The waiting-receiver
/// shortcut (:470-492) is unmodelled (assumed absent); see module header.
pub fn msgsnd_check(cur_bytes: usize, msg_len: usize, max_bytes: usize, nowait: bool) -> (res: (i64, usize))
    requires
        cur_bytes <= max_bytes,
    ensures
        res.0 == 0 ==> (res.1 == cur_bytes + msg_len && res.1 <= max_bytes),
        res.0 != 0 ==> res.1 == cur_bytes,
        msg_len > max_bytes ==> res.0 == EINVAL,
        msg_len <= max_bytes && cur_bytes + msg_len > max_bytes && nowait ==> res.0 == EAGAIN,
        msg_len <= max_bytes && cur_bytes + msg_len > max_bytes && !nowait ==> res.0 == EINTR,
{
    if msg_len > max_bytes {
        return (EINVAL, cur_bytes);
    }
    if msg_len > max_bytes - cur_bytes {
        if nowait {
            return (EAGAIN, cur_bytes);
        } else {
            return (EINTR, cur_bytes);
        }
    }
    (0, cur_bytes + msg_len)
}

} // verus!

fn main() {}
