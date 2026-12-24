//! Kernel-side 50M-spin `RawSpinLock` holder diagnostic dump (`cfg(feature = "diag")`).
//!
//! Moved verbatim from the old `crates/kernel/src/sync/spinlock.rs` (`spins == 50_000_000`
//! block) so the `kernel-sync` crate stays free of kernel types (`PendingBlock`,
//! `CPUS`, `RQS`, wait queues, `DEALLOC_*`).

use core::sync::atomic::Ordering;
use kernel_sync::hooks::HolderInfo;

/// Static `PendingBlock` tag (no `Debug`/alloc).
fn pb_tag(pb: Option<crate::tasks::PendingBlock>) -> &'static str {
    match pb {
        None => "None",
        Some(crate::tasks::PendingBlock::Keyboard) => "Keyboard",
        Some(crate::tasks::PendingBlock::ChildWait) => "ChildWait",
        Some(crate::tasks::PendingBlock::PipeWait) => "PipeWait",
        Some(crate::tasks::PendingBlock::Futex { .. }) => "Futex",
        Some(crate::tasks::PendingBlock::EpollWait { .. }) => "EpollWait",
        Some(crate::tasks::PendingBlock::PipeWaitDeadline { .. }) => "PipeWaitDeadline",
        Some(crate::tasks::PendingBlock::SocketWait { .. }) => "SocketWait",
        Some(crate::tasks::PendingBlock::Input { .. }) => "Input",
        Some(crate::tasks::PendingBlock::JobControl) => "JobControl",
        Some(crate::tasks::PendingBlock::Sleep { .. }) => "Sleep",
        Some(crate::tasks::PendingBlock::Syncobj { .. }) => "Syncobj",
        Some(crate::tasks::PendingBlock::VirtgpuFence { .. }) => "VirtgpuFence",
        Some(crate::tasks::PendingBlock::IoWait { .. }) => "IoWait",
        Some(crate::tasks::PendingBlock::VforkWait) => "VforkWait",
        Some(crate::tasks::PendingBlock::KpiMutex { .. }) => "KpiMutex",
    }
}

pub fn holder_dump(info: &HolderInfo) {
    crate::dprintln!(
        "RAWSPIN-DIAG lock={:#x} waiter_cpu={} holder_cpu={} holder_tid={} holder_rsp={:#x} holder_line={}",
        info.lock_addr,
        crate::smp::current_cpu_id(),
        info.holder_cpu,
        info.holder_tid,
        info.holder_rsp,
        info.holder_line,
    );
    // TEMP-DIAG (dealloc phase): holder CPU's last dealloc_pages phase/index
    // distinguishes stuck-in-loop (phase<5) from guard-leaked-after-return
    // (phase==5 but lock still held).
    {
        let hc = info.holder_cpu as usize;
        if hc < 8 {
            crate::dprintln!(
                "  RAWSPIN-DIAG dealloc-phase cpu{} phase={} idx={} pages={}",
                hc,
                crate::memory::frame::DEALLOC_PHASE[hc].load(Ordering::Relaxed),
                crate::memory::frame::DEALLOC_IDX[hc].load(Ordering::Relaxed),
                crate::memory::frame::DEALLOC_PAGES[hc].load(Ordering::Relaxed),
            );
        }
    }
    // TEMP-DIAG: holder return-address scan (first 6 kernel-text words above
    // holder_rsp) to name the holder's call chain when "Running" but stuck.
    {
        let hrsp = info.holder_rsp;
        if hrsp >= 0xffff_8000_0000_0000 {
            let mut shown = 0;
            for i in 0..48u64 {
                // SAFETY: `hrsp` is a kernel direct-map stack pointer captured
                // at lock acquisition; volatile read inspects saved stack words
                // without mutating memory.
                let w = unsafe { ((hrsp + i * 8) as *const u64).read_volatile() };
                if w >= 0xffff_ffff_8000_0000 && w < 0xffff_ffff_8020_0000 {
                    crate::dprintln!("  RAWSPIN-DIAG holder-ret[{}] {:#x}", i, w);
                    shown += 1;
                    if shown >= 6 {
                        break;
                    }
                }
            }
        }
    }
    for (k, slot) in crate::smp::CPUS.iter().enumerate() {
        if let Some(sg) = slot.try_lock() {
            match sg.as_ref().and_then(|c| c.current.as_ref()) {
                Some(h) => {
                    if let Some(g) = h.try_lock() {
                        let pending_tag = pb_tag(g.pending_block);
                        crate::dprintln!(
                            "  RAWSPIN-DIAG cpu{} tid={} pid={} sp={:#x} kstop={:#x} systop={:#x} sched_state={:#x} pending={}",
                            k,
                            g.id,
                            g.process.try_lock().map(|p| p.pid).unwrap_or(9999),
                            g.stack_ptr,
                            g.kernel_stack_top,
                            g.syscall_stack_top,
                            g.sched_state.load(Ordering::Relaxed),
                            pending_tag,
                        );
                    } else {
                        crate::dprintln!("  RAWSPIN-DIAG cpu{} <thread lock contended>", k);
                    }
                }
                None => crate::dprintln!("  RAWSPIN-DIAG cpu{} idle", k),
            }
        } else {
            crate::dprintln!("  RAWSPIN-DIAG cpu{} <CPUS contended>", k);
        }
    }
    // TEMP-DIAG: IO_WAIT_QUEUE len + tids. Clone handles under try_lock, drop
    // queue guard (map consumes it), then try_lock each thread one at a time.
    match crate::tasks::IO_WAIT_QUEUE.try_lock().map(|q| {
        q.iter()
            .cloned()
            .collect::<alloc::vec::Vec<crate::tasks::ThreadHandle>>()
    }) {
        Some(io_handles) => {
            crate::dprintln!("  RAWSPIN-DIAG IO_WQ n={}", io_handles.len());
            for h in &io_handles {
                if let Some(g) = h.try_lock() {
                    crate::dprintln!(
                        "  RAWSPIN-DIAG IO_WQ tid={} sched_state={:#x} pending={}",
                        g.id,
                        g.sched_state.load(Ordering::Relaxed),
                        pb_tag(g.pending_block),
                    );
                } else {
                    crate::dprintln!("  RAWSPIN-DIAG IO_WQ <thread lock contended>");
                }
            }
        }
        None => crate::dprintln!("  RAWSPIN-DIAG IO_WQ <locked>"),
    }
    for cpu in 0..crate::smp::MAX_CPUS {
        if let Some(rq) = crate::sched::RQS[cpu].try_lock() {
            let snap = rq.snapshot_handles();
            let mut listing = alloc::string::String::new();
            for h in &snap {
                if let Some(g) = h.try_lock() {
                    listing.push_str(
                        alloc::format!(
                            " {}:{:#x}",
                            g.id,
                            g.sched_state.load(Ordering::Relaxed)
                        )
                        .as_str(),
                    );
                } else {
                    listing.push_str(" ?:contended");
                }
            }
            crate::dprintln!(
                "  RAWSPIN-DIAG RQ{} n={} tids:{}",
                cpu,
                snap.len(),
                listing
            );
        } else {
            crate::dprintln!("  RAWSPIN-DIAG RQ{} <locked>", cpu);
        }
    }
    {
        use crate::tasks::{
            CHILD_WAIT_QUEUE, FUTEX_WAIT_QUEUE, INPUT_WAIT_QUEUE, KEYBOARD_WAIT_QUEUE,
            PIPE_WAIT_QUEUE,
        };
        let fl = FUTEX_WAIT_QUEUE.try_lock().map(|q| q.len()).unwrap_or(9999);
        let pl = PIPE_WAIT_QUEUE.try_lock().map(|q| q.len()).unwrap_or(9999);
        let kl = KEYBOARD_WAIT_QUEUE.try_lock().map(|q| q.len()).unwrap_or(9999);
        let cl = CHILD_WAIT_QUEUE.try_lock().map(|q| q.len()).unwrap_or(9999);
        let il = INPUT_WAIT_QUEUE.try_lock().map(|q| q.len()).unwrap_or(9999);
        crate::dprintln!(
            "  RAWSPIN-DIAG WQ futex={} pipe={} kbd={} child={} input={}",
            fl, pl, kl, cl, il
        );
    }
}
