//! Installs the `kernel-ipc` function-pointer boundary at boot and hosts the
//! thin kernel-side adapters that touch `FileNode`, `Process`, `mm_lock`,
//! `FRAME_ALLOCATOR`, and `unmap_user_range`.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use kernel_ipc::hooks::{self, Install, MqCreds};
use kernel_ipc::mqueue::MQueue;
use kernel_sync::spinlock::SpinLock;
use shared::memory::address::{align_down, align_up, PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

use crate::errno::sys;
use crate::fs::perm::{self};
use crate::fs::vfs::{FileNode, VNode};
use crate::memory::space::{mapper_for, unmap_user_range};
use crate::memory::vma::{Vma, VmaKind};
use crate::memory::FRAME_ALLOCATOR;
use crate::syscalls::{Stat, EINVAL, ENOMEM};
const S_IFREG: u32 = 0o100000;
use crate::tasks::{
    block_current_thread, current_thread, thread_process, wake_pipe_waiters, PendingBlock,
    PIPE_WAKE_SEQ,
};

const O_NONBLOCK: u64 = 0o4000;
const SHM_RDONLY: i32 = 0o10000;
const SHM_EXEC: i32 = 0o100000;
const SI_MESGQ: i32 = -3;

/// Kernel-side `FileNode` wrapper for a `kernel_ipc::mqueue::MQueue`.
pub struct MQueueNode {
    pub queue: Arc<SpinLock<MQueue>>,
}

impl FileNode for MQueueNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        let q = self.queue.lock();
        let notify = q.notify;
        let text = alloc::format!(
            "QSIZE:{:<10} NOTIFY:{:<5} SIGNO:{:<5} NOTIFY_PID:{:<6}\n",
            q.queued_bytes(),
            notify.map_or(0, |n| n.notify),
            notify.map_or(0, |n| n.signo),
            notify.map_or(0, |n| n.pid)
        );
        drop(q);
        let bytes = text.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let n = (bytes.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, u64> {
        Err(sys::EINVAL)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(sys::ENOTDIR)
    }

    fn create(
        &self,
        _name: &str,
        _is_dir: bool,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        Err(sys::ENOTDIR)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(sys::EINVAL)
    }

    fn stat(&self) -> Stat {
        let q = self.queue.lock();
        let (mode, uid, gid, ino) = (q.mode, q.uid, q.gid, q.ino);
        drop(q);
        Stat {
            st_dev: crate::fs::vfs::DEV_ANON,
            st_ino: ino,
            st_nlink: 1,
            st_mode: S_IFREG | (mode & 0o7777),
            st_uid: uid,
            st_gid: gid,
            st_blksize: 4096,
            ..Default::default()
        }
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn size(&self) -> usize {
        0
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        Err(sys::ENOTDIR)
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

fn log(args: core::fmt::Arguments) {
    crate::dprintln!("{}", args);
}

fn park_pipe_wait(deadline: Option<u64>) {
    let target = match deadline {
        Some(d) => PendingBlock::PipeWaitDeadline { deadline: d },
        None => PendingBlock::PipeWait,
    };
    let cpu_id = crate::smp::current_cpu_id();
    {
        let mut cpu = crate::smp::CPUS[cpu_id as usize].lock();
        if let Some(cur) = cpu.as_mut().unwrap().current.as_mut() {
            cur.lock().pending_block = Some(target);
        }
    }
    block_current_thread(target);
}

fn record_pipe_baseline() {
    if let Some(t) = current_thread() {
        t.lock().pipe_seq_baseline = PIPE_WAKE_SEQ.load(Ordering::Relaxed);
    }
}

fn mq_current_creds() -> MqCreds {
    let Some(t) = current_thread() else {
        return MqCreds {
            euid: 0,
            egid: 0,
            uid: 0,
            gid: 0,
            umask: 0o022,
            cap_effective: 0,
            bypasses_dac: true,
        };
    };
    let proc = thread_process(&t);
    // current_creds() takes process.lock() itself (AGENTS §1: innermost) -
    // it must run before this function takes the same lock, or the CPU
    // re-enters it (observed SAME-CPU REENTRY at perm.rs:200).
    let bypasses_dac = perm::current_creds().map(|c| c.bypasses_dac()).unwrap_or(false);
    let p = proc.lock();
    MqCreds {
        euid: p.euid,
        egid: p.egid,
        uid: p.uid,
        gid: p.gid,
        umask: p.umask,
        cap_effective: p.cap_effective,
        bypasses_dac,
    }
}

fn mq_uid_gid() -> (u32, u32) {
    let c = mq_current_creds();
    (c.euid, c.egid)
}

fn mq_perm_check(mode: u32, uid: u32, gid: u32, accmode: u64) -> u64 {
    let Some(c) = perm::current_creds() else {
        return 0;
    };
    let file = perm::FilePerms {
        mode: S_IFREG | (mode & 0o7777),
        uid,
        gid,
    };
    if accmode != 1 {
        if let perm::Decision::Deny(e) = perm::check(&file, &c, perm::Access::Read) {
            return e;
        }
    }
    if accmode != 0 {
        if let perm::Decision::Deny(e) = perm::check(&file, &c, perm::Access::Write) {
            return e;
        }
    }
    0
}

fn mq_install_fd(queue: Arc<SpinLock<MQueue>>, flags: u64) -> Result<u64, u64> {
    let node: Arc<dyn FileNode> = Arc::new(MQueueNode { queue });
    let vnode = VNode::FsNode { node, cursor: 0 };
    match crate::syscalls::epoll::alloc_fd_for_vnode(vnode, flags) {
        Ok((_pid, fd)) => Ok(fd as u64),
        Err(e) => Err(e),
    }
}

fn mq_lookup_fd(mqdes: i32) -> Result<(Arc<SpinLock<MQueue>>, u64), u64> {
    if mqdes < 0 {
        return Err(sys::EBADF);
    }
    let t = current_thread().ok_or(sys::EBADF)?;
    let proc = thread_process(&t);
    let of = {
        let p = proc.lock();
        p.files.lock().fd_table.get(mqdes as usize).cloned().flatten()
    }
    .ok_or(sys::EBADF)?;
    let (queue, flags) = {
        let g = of.lock();
        let queue = match &g.vnode {
            VNode::FsNode { node, .. } => node
                .as_any()
                .downcast_ref::<MQueueNode>()
                .map(|n| n.queue.clone())
                .ok_or(sys::EBADF)?,
            _ => return Err(sys::EBADF),
        };
        (queue, g.flags)
    };
    Ok((queue, flags))
}

fn mq_set_nonblock(mqdes: i32, nonblock: bool) -> Result<(), u64> {
    if mqdes < 0 {
        return Err(sys::EBADF);
    }
    let t = current_thread().ok_or(sys::EBADF)?;
    let proc = thread_process(&t);
    let of = {
        let p = proc.lock();
        p.files.lock().fd_table.get(mqdes as usize).cloned().flatten()
    }
    .ok_or(sys::EBADF)?;
    let mut g = of.lock();
    if nonblock {
        g.flags |= O_NONBLOCK;
    } else {
        g.flags &= !O_NONBLOCK;
    }
    Ok(())
}

fn mq_get_flags(mqdes: i32) -> Result<u64, u64> {
    if mqdes < 0 {
        return Err(sys::EBADF);
    }
    let t = current_thread().ok_or(sys::EBADF)?;
    let proc = thread_process(&t);
    let of = {
        let p = proc.lock();
        p.files.lock().fd_table.get(mqdes as usize).cloned().flatten()
    }
    .ok_or(sys::EBADF)?;
    let f = of.lock().flags;
    Ok(f)
}

fn mq_deliver_signal(pid: u64, signo: i32, code: i32, value: u64) {
    if signo <= 0 || signo > crate::tasks::NSIG {
        return;
    }
    let found = crate::tasks::PROCESS_TABLE.lock().get(&pid).cloned();
    let Some(proc) = found else {
        return;
    };
    let info = crate::tasks::SigInfo {
        signo,
        code: if code == 0 { SI_MESGQ } else { code },
        pid: 0,
        value: value as i64,
    };
    {
        let mut p = proc.lock();
        if p.status == crate::tasks::ProcessStatus::Zombie {
            return;
        }
        p.pending |= 1u64 << (signo - 1);
        p.sigqueue.push_back(info);
    }
    crate::tasks::signalfd_deposit(&proc, &info);
    crate::tasks::wake_blocked_for_pid(pid);
}

fn with_current_process<T>(f: impl FnOnce(&mut crate::tasks::Process) -> T) -> T {
    let t = current_thread().expect("syscall with no current thread");
    let result = f(&mut thread_process(&t).lock());
    result
}

fn shm_alloc_pages(pages: usize) -> Option<u64> {
    let mut alloc = FRAME_ALLOCATOR.lock();
    let phys = alloc.alloc_pages(pages, PAGE_SIZE).ok()?;
    drop(alloc);
    let base = phys.as_u64() + shared::boot::boot_info::HHDM_BASE.0;
    // SAFETY: `alloc_pages` returned `pages` contiguous writable frames mapped
    // through HHDM; zero-filling initializes the new segment before publication.
    unsafe {
        let slice = core::slice::from_raw_parts_mut(base as *mut u8, pages * (PAGE_SIZE as usize));
        core::ptr::write_bytes(slice.as_mut_ptr(), 0, slice.len());
    }
    Some(phys.as_u64())
}

fn shm_free_pages(phys: u64, pages: usize) {
    let mut alloc = FRAME_ALLOCATOR.lock();
    let mut page = phys;
    let end = page + (pages as u64) * PAGE_SIZE;
    while page < end {
        alloc.dealloc_pages(PhysAddr(page), 1);
        page += PAGE_SIZE;
    }
}

fn shm_attach(
    shmid: i32,
    shmaddr: u64,
    shmflg: i32,
    seg_phys: u64,
    pages: usize,
) -> Result<u64, u64> {
    let aligned_len = align_up((pages as u64) * PAGE_SIZE, PAGE_SIZE);
    let mut prot: u64 = if (shmflg & SHM_RDONLY) != 0 {
        crate::memory::vma::PROT_READ
    } else {
        crate::memory::vma::PROT_READ | crate::memory::vma::PROT_WRITE
    };
    if (shmflg & SHM_EXEC) != 0 {
        prot |= crate::memory::vma::PROT_EXEC;
    }
    let mut pt_flags = PageTableFlags::USER | PageTableFlags::SHARED;
    if (prot & crate::memory::vma::PROT_WRITE) != 0 {
        pt_flags |= PageTableFlags::WRITABLE;
    }

    let mm_arc = current_thread().map(|t| t.lock().mm_lock.clone());
    let _mm_guard = mm_arc.as_ref().map(|l| l.write());

    let (vaddr, cr3, fixed_range) =
        with_current_process(|p| -> Result<(u64, PhysAddr, Option<(u64, u64)>), u64> {
            let vg = p.mm.vmas.lock();
            if shmaddr != 0 && (shmflg & SHM_RDONLY) == 0 {
                let start = align_down(shmaddr, PAGE_SIZE);
                if !crate::memory::space::is_user_range(start, aligned_len as usize) {
                    return Err(EINVAL as u64);
                }
                let end = start.checked_add(aligned_len).ok_or(ENOMEM as u64)?;
                Ok((start, p.cr3, Some((start, end))))
            } else {
                let base = vg
                    .find_range(p.mmap_base.0, aligned_len)
                    .unwrap_or(p.mmap_base.0);
                if !crate::memory::space::is_user_range(base, aligned_len as usize) {
                    return Err(ENOMEM as u64);
                }
                match base.checked_add(aligned_len) {
                    Some(nb) => p.mmap_base = VirtAddr(nb),
                    None => return Err(ENOMEM as u64),
                }
                Ok((base, p.cr3, None))
            }
        })?;

    if let Some((start, end)) = fixed_range {
        let to_free = unmap_user_range(start, end, shared::boot::boot_info::HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => {
                let _ = crate::memory::space::flush_then_free(&p, &to_free);
            }
            None => crate::memory::space::free_frame_batch(&to_free),
        }
    }

    if with_current_process(|p| -> Result<(), ()> {
        let mut vg = p.mm.vmas.lock();
        if fixed_range.is_some() {
            let _ = vg.remove_range(vaddr, vaddr + aligned_len);
        }
        let vma = Vma {
            start: vaddr,
            end: vaddr + aligned_len,
            prot,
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
        return Err(ENOMEM as u64);
    }

    let mut mapper = mapper_for(cr3);
    let mut alloc = FRAME_ALLOCATOR.lock();
    let installed = mapper.map_range(
        &mut *alloc,
        VirtAddr(vaddr),
        PhysAddr(seg_phys),
        aligned_len as usize,
        pt_flags,
    );
    drop(alloc);
    if installed.is_err() {
        let to_free = unmap_user_range(
            vaddr,
            vaddr + aligned_len,
            shared::boot::boot_info::HHDM_BASE.0,
        );
        match crate::memory::space::current_proc_arc() {
            Some(p) => {
                let _ = crate::memory::space::flush_then_free(&p, &to_free);
            }
            None => crate::memory::space::free_frame_batch(&to_free),
        }
        with_current_process(|p| {
            let _ = p.mm.vmas.lock().remove_range(vaddr, vaddr + aligned_len);
            if let Some(pos) = p.shm_attachments.iter().rposition(|&x| x == shmid) {
                p.shm_attachments.remove(pos);
            }
        });
        return Err(ENOMEM as u64);
    }
    Ok(vaddr)
}

fn shm_detach(shmaddr: u64, get_seg_len: fn(i32) -> u64) -> Result<(i32, bool), u64> {
    let mm_arc = current_thread().map(|t| t.lock().mm_lock.clone());
    let _mm_guard = mm_arc.as_ref().map(|l| l.write());
    let shmid = with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let idx = vg
            .vmas
            .iter()
            .position(|v| matches!(v.kind, VmaKind::Shm { .. }) && v.start == shmaddr);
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
    })
    .ok_or(EINVAL as u64)?;

    let seg_len = get_seg_len(shmid);
    let to_free = unmap_user_range(
        shmaddr,
        shmaddr + seg_len,
        shared::boot::boot_info::HHDM_BASE.0,
    );
    let flushed = match crate::memory::space::current_proc_arc() {
        Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
        None => {
            crate::memory::space::free_frame_batch(&to_free);
            true
        }
    };
    Ok((shmid, flushed))
}

pub fn install() {
    hooks::install(Install {
        log,
        current_pid: crate::tasks::get_current_pid,
        realtime_nanos: crate::time::realtime_nanos,
        ticks: || crate::time::TICKS.load(Ordering::Relaxed) as u64,
        pipe_wake_seq: || PIPE_WAKE_SEQ.load(Ordering::Acquire),
        record_pipe_baseline,
        wake_pipe_waiters,
        park_pipe_wait,
        signal_ready: crate::tasks::signal_ready,
        validate_user_range: crate::memory::space::validate_user_range,
        read_user_cstring: crate::memory::space::read_user_cstring,
        mq_perm_check,
        mq_uid_gid,
        mq_current_creds,
        mq_install_fd,
        mq_lookup_fd,
        mq_set_nonblock,
        mq_get_flags,
        mq_deliver_signal,
        shm_alloc_pages,
        shm_free_pages,
        shm_attach,
        shm_detach,
    });
}
