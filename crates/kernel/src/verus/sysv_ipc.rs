//! Formal verification of System V IPC Linux-compatibility invariants.
//!
//! Run: `/home/jyash8/.cargo/bin/verus crates/kernel/src/verus/sysv_ipc.rs --verify-root`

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
pub const ENOMSG: i64 = -42;

pub struct ShmSeg {
    pub size: usize,
    pub nattch: usize,
    pub marked_rmid: bool,
    pub freed: bool,
}

impl ShmSeg {
    pub open spec fn wf(&self) -> bool {
        self.size > 0 && (!self.freed || (self.marked_rmid && self.nattch == 0))
    }
}

pub fn shmget_check(exists: bool, existing_size: usize, req_size: usize, flags: u32) -> (res: i64)
    ensures
        exists && (flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0 ==> res == EEXIST,
        !exists && (flags & IPC_CREAT) == 0 ==> res == ENOENT,
        !exists && (flags & IPC_CREAT) != 0 && req_size == 0 ==> res == EINVAL,
        exists && !((flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0) && req_size > existing_size ==> res == EINVAL,
{
    if exists {
        if (flags & IPC_CREAT) != 0 && (flags & IPC_EXCL) != 0 {
            return EEXIST;
        }
        if req_size > existing_size {
            return EINVAL;
        }
        0
    } else {
        if (flags & IPC_CREAT) == 0 {
            return ENOENT;
        }
        if req_size == 0 {
            return EINVAL;
        }
        0
    }
}

pub fn shmat_seg(seg: ShmSeg) -> (out: ShmSeg)
    requires
        seg.wf(),
        !seg.freed,
        seg.nattch < usize::MAX,
    ensures
        out.wf(),
        out.nattch == seg.nattch + 1,
        !out.freed,
{
    ShmSeg {
        size: seg.size,
        nattch: seg.nattch + 1,
        marked_rmid: seg.marked_rmid,
        freed: false,
    }
}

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

pub fn semop_step(semval: u16, sem_op: i16, nowait: bool) -> (res: (i64, u16))
    ensures
        res.0 == 0 ==> (semval as int + sem_op as int >= 0 && semval as int + sem_op as int <= u16::MAX as int && res.1 as int == semval as int + sem_op as int),
        res.0 == EAGAIN ==> res.1 == semval,
{
    let next = (semval as i32) + (sem_op as i32);
    if next < 0 {
        if nowait {
            (EAGAIN, semval)
        } else {
            (EAGAIN, semval)
        }
    } else if next > (u16::MAX as i32) {
        (EINVAL, semval)
    } else {
        (0, next as u16)
    }
}

pub fn msgsnd_check(cur_bytes: usize, msg_len: usize, max_bytes: usize, nowait: bool) -> (res: (i64, usize))
    requires
        cur_bytes <= max_bytes,
    ensures
        res.0 == 0 ==> (res.1 == cur_bytes + msg_len && res.1 <= max_bytes),
        res.0 != 0 ==> res.1 == cur_bytes,
        msg_len > max_bytes ==> res.0 == EINVAL,
        msg_len <= max_bytes && cur_bytes + msg_len > max_bytes && nowait ==> res.0 == EAGAIN,
{
    if msg_len > max_bytes {
        return (EINVAL, cur_bytes);
    }
    if msg_len > max_bytes - cur_bytes {
        return (EAGAIN, cur_bytes);
    }
    (0, cur_bytes + msg_len)
}

} // verus!

fn main() {}
