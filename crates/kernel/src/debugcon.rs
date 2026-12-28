use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use crate::arch::{Arch, Current};

// QEMU isa-debugcon at 0x402 -> file:uefi_debug.log (see scripts/qemu.sh)
const DEBUGCON_PORT: u16 = 0x402;

// ponytail: serialize debugcon bytes across CPUs so concurrent dprintln!
// calls (e.g. an AP fault handler racing BSP syscall traces) don't interleave
// mid-line into unreadable garbage. Leaf lock (port writes only, never held
// across acquiring another lock); spinners always run with IF=0 so the holder
// on the other CPU always makes progress. Same-CPU nesting (fault handler
// firing mid-print) bypasses instead of deadlocking — rare garble beats a
// lockup in the diagnostic path.
static DEBUGCON_HELD: AtomicBool = AtomicBool::new(false);
static DEBUGCON_HOLDER: AtomicU8 = AtomicU8::new(u8::MAX);

pub struct DebugCon;

impl Write for DebugCon {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            unsafe { Current::outb(DEBUGCON_PORT, b) };
        }
        Ok(())
    }
}

/// Current DEBUGCON lock state (held, holder cpu) for deadlock diagnostics.
#[doc(hidden)]
pub fn debugcon_state() -> (bool, u8) {
    (
        DEBUGCON_HELD.load(Ordering::Relaxed),
        DEBUGCON_HOLDER.load(Ordering::Relaxed),
    )
}

#[doc(hidden)]
pub fn _dprint(args: fmt::Arguments) {
    let my_cpu = crate::smp::current_cpu_id() as u8;
    // Interrupts OFF for the whole print. The lock is a leaf only in the
    // sense that its HOLDER takes nothing else -- but the holder can be
    // interrupted (IF=1 in thread context) by a handler that takes another
    // lock, inverting DEBUGCON against it: observed SPIN DEADLOCK on
    // CPUS[1], holder_cpu=1 in the tick's framesave-bad print, initiator
    // CPU0 in wake_midpark_cpus while a print already held DEBUGCON. With
    // IF=0 the holder always makes progress on its own CPU, so the cycle
    // cannot form. Same-CPU nesting keeps working (bypass below).
    // SAFETY: `irq_save` reads interrupt flags and masks IRQs if set;
    // `irq_restore` below restores the previous state. No memory is touched.
    let saved = Current::irq_save();
    // Same-CPU nesting (e.g. #PF handler printing while this CPU already
    // holds the port): write through, don't spin forever.
    if DEBUGCON_HOLDER.load(Ordering::Relaxed) == my_cpu
        && DEBUGCON_HELD.load(Ordering::Relaxed)
    {
        let c = DebugCon;
        let _ = crate::fs::kmsg::CaptureWriter(c).write_fmt(args);
        Current::irq_restore(saved);
        return;
    }
    let mut svc: u64 = 0;
    while DEBUGCON_HELD
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        svc += 1;
        if svc & (crate::smp::SD_SERVICE_INTERVAL_SPINS - 1) == 0 {
            let _ = crate::smp::service_shootdown_inplace();
        }
        core::hint::spin_loop();
    }
    DEBUGCON_HOLDER.store(my_cpu, Ordering::Relaxed);
    let c = DebugCon;
    let _ = crate::fs::kmsg::CaptureWriter(c).write_fmt(args);
    DEBUGCON_HOLDER.store(u8::MAX, Ordering::Relaxed);
    DEBUGCON_HELD.store(false, Ordering::Release);
    Current::irq_restore(saved);
}

/// Compile-time flag: true when the `quiet` Cargo feature is enabled.
/// All `dprint!`/`dprintln!` output is suppressed when this is true.
/// Compile-time flag: true when the `quiet` Cargo feature is enabled.
/// All `dprint!`/`dprintln!` output is suppressed when this is true.
/// Compile-time flag: true when debug output is suppressed.
/// Default is true (quiet) for performance. Enable with `trace` or `dsp_verbose`.
pub const QUIET: bool = !cfg!(feature = "trace") && !cfg!(feature = "dsp_verbose");

#[macro_export]
macro_rules! dprint {
    ($($arg:tt)*) => {
        if !$crate::debugcon::QUIET {
            $crate::debugcon::_dprint(format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! dprintln {
    () => ($crate::dprint!("\n"));
    ($($arg:tt)*) => ($crate::dprint!("{}\n", format_args!($($arg)*)));
}
