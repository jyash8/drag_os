//! System V IPC: shared memory, message queues, and semaphores.
//!
//! Lock ordering (AGENTS.md §1):
//!   SHM_TABLE / MSG_TABLE / SEM_TABLE are taken BEFORE `process.lock()`.
//!   `block_current_thread` is never called while holding any of these table
//!   locks (the lock is dropped first), preserving
//!   SCHEDULER → CPUS[k] → wait-queues → process.lock().

use alloc::{collections::{BTreeMap, VecDeque}, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::arch::x86_64::syscalls::*;
use crate::memory::{
    space::{mapper_for, unmap_user_range, validate_user_range},
    vma::{Vma, VmaKind},
};
use crate::memory::FRAME_ALLOCATOR;
use crate::smp;
use crate::tasks::{
    block_current_thread, current_thread, set_current_thread, PendingBlock,
    PIPE_WAIT_QUEUE, PIPE_WAKE_SEQ, wake_pipe_waiters,
};
use shared::memory::address::{PAGE_SIZE, PhysAddr, VirtAddr, align_down, align_up};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

// ===========================================================================
// Error / flag constants
// ===========================================================================

pub const IPC_CREAT: i32 = 0o1000;
pub const IPC_EXCL: i32 = 0o2000;
pub const IPC_NOWAIT: i32 = 0o4000;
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

pub const SHM_R: i32 = 0o400;
pub const SHM_W: i32 = 0o200;
pub const SHM_RDONLY: i32 = 0o10000;

pub type key_t = i32;

fn with_current_process<T>(f: impl FnOnce(&mut crate::tasks::Process) -> T) -> T {
    let t = crate::tasks::current_thread().expect("syscall with no current thread");
    let result = f(&mut crate::tasks::thread_process(&t).lock());
    set_current_thread(Some(t));
    result
}

// ===========================================================================
// Shared memory
// ===========================================================================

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
    pub shm_internal_use: u64,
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
    pub __pad1: u16,
    pub __seq: u16,
    pub __pad2: u16,
    pub __pad3: u16,
}

struct ShmSegment {
    id: i32,
    key: key_t,
    phys: PhysAddr,
    pages: usize,
    perm: IpcpPerm,
    ctime: u64,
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
        let mut alloc = FRAME_ALLOCATOR.lock();
        let mut page = self.phys.as_u64();
        let end = page + (self.pages as u64) * PAGE_SIZE;
        while page < end {
            alloc.dealloc_pages(PhysAddr(page), 1);
            page += PAGE_SIZE;
        }
        drop(alloc);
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

    let mut alloc = FRAME_ALLOCATOR.lock();
    let phys = match alloc.alloc_pages(pages, PAGE_SIZE) {
        Ok(p) => p,
        Err(_) => return ENOMEM as u64,
    };
    drop(alloc);

    let base = phys.as_u64() + shared::boot::boot_info::HHDM_BASE.0;
    let slice = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, pages * (PAGE_SIZE as usize)) };
    unsafe { core::ptr::write_bytes(slice.as_mut_ptr(), 0, slice.len()) };

    let id = tbl.next_id.fetch_add(1, Ordering::SeqCst);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    let (uid, gid) = current_thread().map(|t| {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        (p.euid, p.egid)
    }).unwrap_or((0, 0));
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
            mode: (shmflg & 0o777) as u32 | SHM_R as u32 | SHM_W as u32,
            __pad1: 0,
            __seq: 0,
            __pad2: 0,
            __pad3: 0,
        },
        ctime: now,
        nattch: AtomicU32::new(0),
        marked: AtomicU32::new(0),
    });
    tbl.segments.insert(id, seg.clone());
    id as u64
}

pub fn sys_shmat(shmid: i32, shmaddr: u64, shmflg: i32) -> u64 {
    let seg = match shm_lookup(shmid) {
        Some(s) => s,
        None => return EINVAL as u64,
    };

    let aligned_len = align_up((seg.pages as u64) * PAGE_SIZE, PAGE_SIZE);
    let pt_flags = PageTableFlags::USER | PageTableFlags::WRITABLE | PageTableFlags::SHARED;

    // mm-write before any VMA-list mutation (remove_range/insert below),
    // held through the PTE install and any rollback -- same ordering as
    // mmap_file.
    let mm_arc = current_thread().map(|t| t.lock().mm_lock.clone());
    let _mm_guard = mm_arc.as_ref().map(|l| l.write());

    // Phase 1: pick the address only. The VMA-list lock must NOT be held
    // across the unmap below: unmap_user_range's device-range snapshot
    // takes the same vmas lock (same-CPU reentry).
    let (vaddr, cr3, fixed_range) =
        match with_current_process(|p| -> Result<(u64, PhysAddr, Option<(u64, u64)>), u64> {
            let mut vg = p.mm.vmas.lock();
            if shmaddr != 0 && (shmflg & SHM_RDONLY) == 0 {
                let start = align_down(shmaddr, PAGE_SIZE);
                // Never attach into the kernel half: the fixed branch
                // below unmaps and remaps this range, and the page tables
                // share the kernel half, so a HEAP/HHDM address would
                // clear kernel PTEs and free live kernel frames. Linux
                // rejects addr > TASK_SIZE with EINVAL (get_unmapped_area).
                if !crate::memory::space::is_user_range(start, aligned_len as usize) {
                    return Err(EINVAL as u64);
                }
                let end = start.checked_add(aligned_len).ok_or(ENOMEM as u64)?;
                Ok((start, p.cr3, Some((start, end))))
            } else {
                let base = vg
                    .find_range(p.mmap_base.0, aligned_len)
                    .unwrap_or(p.mmap_base.0);
                // Exhausted address space can push mmap_base past the
                // user limit; never map into the kernel half.
                if !crate::memory::space::is_user_range(base, aligned_len as usize) {
                    return Err(ENOMEM as u64);
                }
                match base.checked_add(aligned_len) {
                    Some(nb) => p.mmap_base = VirtAddr(nb),
                    None => return Err(ENOMEM as u64),
                }
                Ok((base, p.cr3, None))
            }
        }) {
            Ok(x) => x,
            Err(e) => return e,
        };

    // Fixed-address attach replaces like MAP_FIXED: unmap the old range
    // (splitting any huge PMD inside) while the OLD VMAs are still listed
    // -- unmap_user_range classifies Device ranges from the live list --
    // and only then drop the replaced VMAs. A VMA-only remove_range left
    // stale present leaves (and any promoted PMD) in place, so map_range
    // failed AlreadyMapped and the caller was handed the OLD mapping
    // (docs/thp-maprange-audit.md row 25 / sketch 1).
    if let Some((start, end)) = fixed_range {
        let to_free = unmap_user_range(start, end, shared::boot::boot_info::HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
            None => crate::memory::space::free_frame_batch(&to_free),
        }
    }

    // Phase 2: replace the VMA range (fixed only) and record the
    // attachment; both are rolled back if the install below fails.
    if with_current_process(|p| -> Result<(), ()> {
        let mut vg = p.mm.vmas.lock();
        if fixed_range.is_some() {
            let _ = vg.remove_range(vaddr, vaddr + aligned_len);
        }
        let vma = Vma {
            start: vaddr,
            end: vaddr + aligned_len,
            prot: 3,
            flags: 0,
            kind: VmaKind::Shm { shmid },
        };
        if vg.insert(vma).is_err() {
            return Err(());
        }
        p.shm_attachments.push(shmid);
        Ok(())
    })
    .is_err()
    {
        return ENOMEM as u64;
    }

    let mut mapper = mapper_for(cr3);
    let mut alloc = FRAME_ALLOCATOR.lock();
    let installed = mapper.map_range(
        &mut *alloc,
        VirtAddr(vaddr),
        seg.phys,
        aligned_len as usize,
        pt_flags,
    );
    drop(alloc);
    if installed.is_err() {
        // Roll the (possibly partial) install and the VMA/attachment
        // bookkeeping back; nattch is NOT bumped. SHARED leaves clear
        // without puts -- the segment owns their frames.
        let to_free = unmap_user_range(vaddr, vaddr + aligned_len, shared::boot::boot_info::HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
            None => crate::memory::space::free_frame_batch(&to_free),
        }
        with_current_process(|p| {
            let _ = p.mm.vmas.lock().remove_range(vaddr, vaddr + aligned_len);
            if let Some(pos) = p.shm_attachments.iter().rposition(|&x| x == shmid) {
                p.shm_attachments.remove(pos);
            }
        });
        return ENOMEM as u64;
    }
    // Attach accounting: shmdt decrements on detach (and process exit
    // drains shm_attachments via shm_dec_nattch); without this increment
    // nattch stayed 0 forever and the first detach wrapped fetch_sub.
    seg.nattch.fetch_add(1, Ordering::SeqCst);

    vaddr as u64
}

/// shmdt(2): detach a shared-memory segment.
pub fn sys_shmdt(shmaddr: u64) -> u64 {
    // mm-write BEFORE the VMA removal below (was process.lock() only,
    // with mm-write taken later for teardown — the deferred-unmap
    // window again). Held through the teardown at the end.
    let mm_arc = current_thread().map(|t| t.lock().mm_lock.clone());
    let _mm_guard = mm_arc.as_ref().map(|l| l.write());
    let shmid = with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let idx = vg.vmas.iter().position(|v| {
            matches!(v.kind, VmaKind::Shm { .. }) && v.start == shmaddr
        });
        match idx {
            Some(i) => {
                let vma = vg.vmas.remove(i);
                let shmid = match vma.kind {
                    VmaKind::Shm { shmid } => shmid,
                    _ => unreachable!(),
                };
                p.shm_attachments.retain(|&x| x != shmid);
                Some(shmid)
            }
            None => None,
        }
    });

    let Some(shmid) = shmid else {
        return EINVAL as u64;
    };

    let seg_len = shm_lookup(shmid).map(|s| s.pages as u64 * PAGE_SIZE).unwrap_or(0);

    {
        // mm-write already held (acquired above, before the VMA removal);
        // flush-before-free (see unmap_user_range).
        let to_free = unmap_user_range(shmaddr, shmaddr + seg_len, shared::boot::boot_info::HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
            None => crate::memory::space::free_frame_batch(&to_free),
        }
    }

    if let Some(seg) = shm_lookup(shmid) {
        seg.dec_nattch();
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
            let perm = seg.perm;
            let ds = ShmIdDs {
                shm_perm: perm,
                shm_segsz: seg.pages * (PAGE_SIZE as usize),
                shm_atime: 0,
                shm_dtime: 0,
                shm_ctime: seg.ctime,
                shm_cpid: seg.perm.uid,
                shm_lpid: 0,
                shm_nattch: seg.nattch.load(Ordering::Relaxed) as u64,
                shm_internal_use: 0,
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

#[derive(Clone, Debug)]
struct SysvMsg {
    mtype: i64,
    mtext: Vec<u8>,
}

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
}

struct MsgQueue {
    id: i32,
    key: key_t,
    perm: IpcpPerm,
    ctime: u64,
    qbytes: u64,
    cbytes: AtomicU64,
    qnum: AtomicU32,
    marked: AtomicU32,
    msgs: SpinLock<VecDeque<SysvMsg>>,
    senders: SpinLock<Vec<(u64, usize, usize, bool, u64)>>,
    receivers: SpinLock<Vec<(i64, usize, usize, bool, u64)>>,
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
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    let (uid, gid) = current_thread().map(|t| {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        (p.euid, p.egid)
    }).unwrap_or((0, 0));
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
            __pad1: 0,
            __seq: 0,
            __pad2: 0,
            __pad3: 0,
        },
        ctime: now,
        qbytes: 16384,
        cbytes: AtomicU64::new(0),
        qnum: AtomicU32::new(0),
        marked: AtomicU32::new(0),
        msgs: SpinLock::new(VecDeque::new()),
        senders: SpinLock::new(Vec::new()),
        receivers: SpinLock::new(Vec::new()),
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

pub fn sys_msgsnd(msqid: i32, msgp: u64, msgsz: usize, msgflg: i32) -> u64 {
    let q = match msg_lookup(msqid) {
        Some(q) => q,
        None => return EINVAL as u64,
    };
    if msgsz > q.qbytes as usize {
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

    // Try to deliver to a waiting receiver first.
    {
        let mut rx = q.receivers.lock();
        if let Some(pos) = rx.iter().position(|(filter, _, _, _, _)| {
            if *filter == 0 { true } else if *filter > 0 { *filter == mtype } else { mtype <= -*filter }
        }) {
            let (_filter, buf, _msgtz, _nonblock, _pid) = rx.remove(pos);
            drop(rx);
            let total = 8 + mtext.len();
            let mut hdr = [0u8; 8];
            hdr.copy_from_slice(&mtype.to_le_bytes());
            let copy_len = msgsz.min(total);
            let mut out = Vec::with_capacity(copy_len);
            out.extend_from_slice(&hdr[..8.min(copy_len)]);
            if copy_len > 8 {
                out.extend_from_slice(&mtext[..(copy_len - 8)]);
            }
            let _ = copy_to_user(buf as u64, &out);
            q.cbytes.fetch_add(msgsz as u64, Ordering::Relaxed);
            q.qnum.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
    }

    // Check space.
    let cur = q.cbytes.load(Ordering::Relaxed);
    if cur + msgsz as u64 > q.qbytes {
        if nonblock {
            return EAGAIN as u64;
        }
        // Block.
        let t = current_thread().expect("msgsnd: no current thread");
        let cpu_id = smp::current_cpu_id();
        {
            let mut cpu = smp::CPUS[cpu_id as usize].lock();
            if let Some(cur) = cpu.as_mut().unwrap().current.as_mut() {
                cur.lock().pending_block = Some(PendingBlock::PipeWait);
            }
        }
        q.senders.lock().push((msgsz as u64, msgp as usize, msgsz, nonblock, t.lock().id));
        block_current_thread(PendingBlock::PipeWait);
        return EINTR as u64;
    }

    q.msgs.lock().push_back(SysvMsg { mtype, mtext });
    q.cbytes.fetch_add(msgsz as u64, Ordering::Relaxed);
    q.qnum.fetch_add(1, Ordering::Relaxed);

    // Wake a waiting receiver if any.
    {
        let rx = q.receivers.lock();
        let has_waiter = !rx.is_empty();
        drop(rx);
        if has_waiter {
            PIPE_WAKE_SEQ.fetch_add(1, Ordering::Relaxed);
            wake_pipe_waiters();
        }
    }
    0
}

pub fn sys_msgrcv(msqid: i32, msgp: u64, msgsz: usize, msgtyp: i64, msgflg: i32) -> u64 {
    let q = match msg_lookup(msqid) {
        Some(q) => q,
        None => return EINVAL as u64,
    };
    let nonblock = (msgflg & IPC_NOWAIT) != 0;

    // Try to receive a matching message.
    {
        let mut mq = q.msgs.lock();
        let pos = match msgtyp {
            0 => mq.front().map(|_| 0),
            t if t > 0 => mq.iter().position(|m| m.mtype == t),
            t => {
                let limit = -t;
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
        if let Some(pos) = pos {
            let msg = mq.remove(pos).unwrap();
            drop(mq);
            let hdr = msg.mtype.to_le_bytes();
            let text = &msg.mtext;
            let total = 8 + text.len();
            let copy_len = msgsz.min(total);
            let mut out = Vec::with_capacity(copy_len);
            out.extend_from_slice(&hdr[..8.min(copy_len)]);
            if copy_len > 8 {
                out.extend_from_slice(&text[..(copy_len - 8)]);
            }
            let _ = copy_to_user(msgp, &out);
            q.cbytes.fetch_sub(msg.mtext.len() as u64, Ordering::Relaxed);
            q.qnum.fetch_sub(1, Ordering::Relaxed);

            // Wake a waiting sender.
            {
                let sx = q.senders.lock();
                let has_waiter = !sx.is_empty();
                drop(sx);
                if has_waiter {
                    PIPE_WAKE_SEQ.fetch_add(1, Ordering::Relaxed);
                    wake_pipe_waiters();
                }
            }
            return copy_len as u64;
        }
        drop(mq);
    }

    if nonblock {
        return EAGAIN as u64;
    }

    // Block waiting for a message.
    {
        let t = current_thread().expect("msgrcv: no current thread");
        let cpu_id = smp::current_cpu_id();
        {
            let mut cpu = smp::CPUS[cpu_id as usize].lock();
            if let Some(cur) = cpu.as_mut().unwrap().current.as_mut() {
                cur.lock().pending_block = Some(PendingBlock::PipeWait);
            }
        }
        q.receivers.lock().push((msgtyp, msgp as usize, msgsz, nonblock, t.lock().id));
    }
    block_current_thread(PendingBlock::PipeWait);
    EINTR as u64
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
            };
            unsafe {
                core::ptr::write_volatile(buf_ptr as *mut MsqIdDs, ds);
            }
            0
        }
        IPC_RMID => {
            q.marked.store(1, Ordering::SeqCst);
            if q.qnum.load(Ordering::Relaxed) == 0 {
                MSG_TABLE.lock().queues.remove(&msqid);
            }
            0
        }
        _ => EINVAL as u64,
    }
}

// ===========================================================================
// Semaphores
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct SemIdDs {
    pub sem_perm: IpcpPerm,
    pub sem_otime: u64,
    pub sem_ctime: u64,
    pub sem_nsems: u32,
}

struct SemArray {
    id: i32,
    key: key_t,
    perm: IpcpPerm,
    ctime: u64,
    values: SpinLock<Vec<i32>>,
    marked: AtomicU32,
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
    let id = tbl.next_id.fetch_add(1, Ordering::SeqCst);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    let (uid, gid) = current_thread().map(|t| {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        (p.euid, p.egid)
    }).unwrap_or((0, 0));
    let count = nsems.max(1) as usize;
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
            __pad1: 0,
            __seq: 0,
            __pad2: 0,
            __pad3: 0,
        },
        ctime: now,
        values: SpinLock::new(alloc::vec![0; count]),
        marked: AtomicU32::new(0),
        waiters: SpinLock::new(Vec::new()),
    });
    tbl.arrays.insert(id, a.clone());
    id as u64
}

pub fn sys_semctl(semid: i32, semnum: i32, cmd: i32, arg_ptr: u64) -> u64 {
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
            let mut v = a.values.lock();
            // Linux (semctl_main, SETVAL) checks the value range BEFORE the
            // semnum range: an out-of-range value is ERANGE even when
            // semnum is also invalid (verified against host Linux).
            let val = arg_ptr as i32;
            if val < 0 || val > SEMVMX {
                return ERANGE as u64;
            }
            if semnum < 0 || semnum as usize >= v.len() {
                return EINVAL as u64;
            }
            v[semnum as usize] = val;
            0
        }
        GETALL => {
            let v = a.values.lock();
            // Linux copies one `unsigned short` per semaphore.
            if !validate_user_range(arg_ptr, v.len() * 2, true) {
                return EFAULT as u64;
            }
            // SAFETY: validate_user_range above proved the whole array
            // writable by the caller.
            let slice = unsafe { core::slice::from_raw_parts_mut(arg_ptr as *mut u16, v.len()) };
            for (i, x) in v.iter().enumerate() {
                slice[i] = *x as u16;
            }
            0
        }
        SETALL => {
            let mut v = a.values.lock();
            // Linux copies one `unsigned short` per semaphore.
            if !validate_user_range(arg_ptr, v.len() * 2, false) {
                return EFAULT as u64;
            }
            // SAFETY: validate_user_range above proved the whole array
            // readable by the caller.
            let slice = unsafe { core::slice::from_raw_parts(arg_ptr as *const u16, v.len()) };
            // Linux validates every element (0..=SEMVMX) before applying
            // any of them; an out-of-range element is ERANGE with the
            // array left unchanged.
            for x in slice.iter() {
                if *x as i32 > SEMVMX {
                    return ERANGE as u64;
                }
            }
            for (i, x) in slice.iter().enumerate() {
                v[i] = *x as i32;
            }
            0
        }
        IPC_STAT => {
            if !validate_user_range(arg_ptr, core::mem::size_of::<SemIdDs>(), true) {
                return EFAULT as u64;
            }
            let ds = SemIdDs {
                sem_perm: a.perm,
                sem_otime: 0,
                sem_ctime: a.ctime,
                sem_nsems: a.values.lock().len() as u32,
            };
            unsafe {
                core::ptr::write_volatile(arg_ptr as *mut SemIdDs, ds);
            }
            0
        }
        IPC_RMID => {
            a.marked.store(1, Ordering::SeqCst);
            SEM_TABLE.lock().arrays.remove(&semid);
            0
        }
        _ => EINVAL as u64,
    }
}

#[repr(C)]
pub struct sembuf {
    pub sem_num: u16,
    pub sem_op: i16,
    pub sem_flg: i16,
}

pub fn sys_semop(semid: i32, sops_ptr: u64, nsops: usize) -> u64 {
    let a = match sem_lookup(semid) {
        Some(a) => a,
        None => return EINVAL as u64,
    };
    if !validate_user_range(sops_ptr, nsops * core::mem::size_of::<sembuf>(), false) {
        return EFAULT as u64;
    }
    let sops = unsafe { core::slice::from_raw_parts(sops_ptr as *const sembuf, nsops) };

    // Validate all sem_num first.
    for op in sops.iter() {
        if op.sem_num as usize >= a.values.lock().len() {
            return EINVAL as u64;
        }
    }

    // Try to apply all ops; track applied to undo on block/failure.
    let mut applied: Vec<(usize, i16)> = Vec::new();
    for op in sops.iter() {
        let idx = op.sem_num as usize;
        let mut v = a.values.lock();
        let cur = v[idx];
        let new = cur.wrapping_add(op.sem_op as i32);
        if new < 0 {
            // Would block: undo applied ops.
            for (i, o) in applied.iter() {
                let mut vv = a.values.lock();
                vv[*i] = vv[*i].wrapping_sub(*o as i32);
            }
            if (op.sem_flg as i32 & IPC_NOWAIT) != 0 {
                return EAGAIN as u64;
            }
            // Block.
            let t = current_thread().expect("semop: no current thread");
            let cpu_id = smp::current_cpu_id();
            {
                let mut cpu = smp::CPUS[cpu_id as usize].lock();
                if let Some(cur) = cpu.as_mut().unwrap().current.as_mut() {
                    cur.lock().pending_block = Some(PendingBlock::PipeWait);
                }
            }
            a.waiters.lock().push((idx, op.sem_op, false, t.lock().id));
            block_current_thread(PendingBlock::PipeWait);
            return EINTR as u64;
        }
        v[idx] = new;
        applied.push((idx, op.sem_op));
        drop(v);
    }

    0
}

pub fn sys_semtimedop(semid: i32, sops_ptr: u64, nsops: usize, timeout_ptr: u64) -> u64 {
    let _ = timeout_ptr;
    sys_semop(semid, sops_ptr, nsops)
}
