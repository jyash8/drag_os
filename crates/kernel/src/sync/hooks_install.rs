//! Installs the `kernel-sync` function-pointer boundary. Every hook is a
//! thin forwarder to the kernel facility it replaces, so the split crate
//! stays kernel-free (see crates/kernel-sync/src/hooks.rs).

use crate::arch::Arch;
use kernel_sync::hooks::{self, Install};

fn log(args: core::fmt::Arguments) {
    crate::dprintln!("{}", args);
}

fn yield_now(spins: u64) {
    // Moved verbatim from the RawSpinLock wait loop: boost the yielding
    // thread's vruntime by rounds, then hand the CPU over with IRQs on.
    if let Some(me) = crate::tasks::current_thread() {
        if let Some(mut g) = me.try_lock() {
            let round = (spins / 1_000_000).min(6);
            g.vruntime = g.vruntime.saturating_add(4096u64 << round);
        }
    }
    // SAFETY: CAS-failure path only, no guard held, IF=1 (checked by the
    // caller), voluntary yield on vector 0x81.
    unsafe {
        crate::arch::x86_64::cpu::enable_irqs_and_yield();
    }
}

fn dealloc_phase(cpu: usize) -> (u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    if cpu < 8 {
        (
            crate::memory::frame::DEALLOC_PHASE[cpu].load(Relaxed) as u64,
            crate::memory::frame::DEALLOC_IDX[cpu].load(Relaxed) as u64,
            crate::memory::frame::DEALLOC_PAGES[cpu].load(Relaxed) as u64,
        )
    } else {
        (0, 0, 0)
    }
}

fn rq_listing(cpu: usize) -> Option<alloc::string::String> {
    let rq = crate::sched::RQS.get(cpu)?.try_lock()?;
    let snap = rq.snapshot_handles();
    let mut listing = alloc::string::String::new();
    for h in &snap {
        if let Some(g) = h.try_lock() {
            listing.push_str(
                alloc::format!(
                    " {}:{:#x}",
                    g.id,
                    g.sched_state.load(core::sync::atomic::Ordering::Relaxed)
                )
                .as_str(),
            );
        } else {
            listing.push_str(" ?:contended");
        }
    }
    Some(listing)
}

fn sleep_ticks(deadline: u64) {
    crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
}

fn holder_dump(info: &kernel_sync::hooks::HolderInfo) {
    #[cfg(feature = "diag")]
    crate::sync::spin_diag::holder_dump(info);
    #[cfg(not(feature = "diag"))]
    let _ = info;
}

pub fn install() {
    hooks::install(Install {
        cpu_id: crate::smp::current_cpu_id,
        log,
        irq_enabled: || crate::arch::Current::irq_enabled(),
        irq_save: || crate::arch::Current::irq_save(),
        irq_restore: |f| crate::arch::Current::irq_restore(f),
        caller_rip: || crate::arch::x86_64::cpu::read_stack_top(),
        stack_words: crate::arch::x86_64::cpu::read_stack_words_8,
        rsp: crate::arch::x86_64::cpu::read_rsp,
        yield_now,
        service_ipi: || {
            let _ = crate::smp::service_shootdown_inplace();
        },
        service_interval: || crate::smp::SD_SERVICE_INTERVAL_SPINS,
        tid: crate::tasks::fault_tid,
        pending_tag: || "",
        debugcon_state: crate::debugcon::debugcon_state,
        dealloc_phase,
        rq_listing,
        ticks: || crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64,
        sleep_ticks,
        has_current_thread: || crate::tasks::current_thread().is_some(),
        current_tid: || crate::tasks::current_thread().map(|t| t.lock().id),
        holder_dump,
    });
}
