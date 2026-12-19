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
    PIPE_WAKE_SEQ, wake_pipe_waiters,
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
            Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &to_free); },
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
            Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &to_free); },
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

    let flushed = {
        // mm-write already held (acquired above, before the VMA removal);
        // flush-before-free (see unmap_user_range).
        let to_free = unmap_user_range(shmaddr, shmaddr + seg_len, shared::boot::boot_info::HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
            None => {
                crate::memory::space::free_frame_batch(&to_free);
                true
            }
        }
    };

    if let Some(seg) = shm_lookup(shmid) {
        if flushed {
            seg.dec_nattch();
        } else {
            // Flush timed out on a frozen target: this mm may still
            // hold a stale entry into the segment. Leak the attach
            // count (segment frames stay allocated) instead of
            // dec_nattch freeing them under that entry (audit H4).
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
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    let (uid, gid) = current_thread().map(|t| {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        (p.euid, p.egid)
    }).unwrap_or((0, 0));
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
            __pad1: 0,
            __seq: 0,
            __pad2: 0,
            __pad3: 0,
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
            let (rc, changed) = {
                let mut v = a.values.lock();
                // Linux copies one `unsigned short` per semaphore.
                if !validate_user_range(arg_ptr, v.len() * 2, false) {
                    (EFAULT as u64, false)
                } else {
                    // SAFETY: validate_user_range above proved the whole array
                    // readable by the caller.
                    let slice =
                        unsafe { core::slice::from_raw_parts(arg_ptr as *const u16, v.len()) };
                    // Linux validates every element (0..=SEMVMX) before applying
                    // any of them; an out-of-range element is ERANGE with the
                    // array left unchanged.
                    if slice.iter().any(|x| *x as i32 > SEMVMX) {
                        (ERANGE as u64, false)
                    } else {
                        let mut changed = false;
                        for (i, x) in slice.iter().enumerate() {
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
        let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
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
    let pid = crate::tasks::get_current_pid();

    loop {
        // Lost-wakeup baseline recorded BEFORE the values re-check: the
        // PipeWait park arm (smp.rs) pushes the thread, then compares
        // PIPE_WAKE_SEQ against this baseline. A wake that lands between
        // our re-check and the park bumps the seq, so the park returns
        // immediately instead of sleeping through it. Same discipline as
        // epoll.rs:1121; wake_pipe_waiters() takes SCHEDULER exactly so
        // this compare is exact.
        {
            let t = current_thread().expect("semop: no current thread");
            t.lock().pipe_seq_baseline = PIPE_WAKE_SEQ.load(Ordering::Relaxed);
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
            if (crate::time::TICKS.load(Ordering::Relaxed) as u64) >= d {
                return EAGAIN as u64;
            }
        }

        // Register-then-park: pending_block is the park reason; the park
        // arm re-checks PIPE_WAKE_SEQ against the baseline set above. A
        // timed wait uses the deadline variant so the timer wheel expires
        // it (block_current_thread registers `target.deadline()`).
        let target = match deadline {
            Some(d) => PendingBlock::PipeWaitDeadline { deadline: d },
            None => PendingBlock::PipeWait,
        };
        let cpu_id = smp::current_cpu_id();
        {
            let mut cpu = smp::CPUS[cpu_id as usize].lock();
            if let Some(cur) = cpu.as_mut().unwrap().current.as_mut() {
                cur.lock().pending_block = Some(target);
            }
        }
        block_current_thread(target);

        // Woken: Linux checks a signal before retrying; the set may also
        // have been removed while we slept.
        if crate::tasks::signal_ready() != 0 {
            return EINTR as u64;
        }
        if a.marked.load(Ordering::SeqCst) != 0 {
            return EIDRM;
        }
        // Otherwise retry the whole operation from scratch.
    }
}
