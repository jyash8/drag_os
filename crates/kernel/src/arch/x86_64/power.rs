//! CPU idle and power management.
//!
//! Provides C-state depth selection for the idle loop:
//! - C1: `hlt` (always available)
//! - C2/C3: `mwait` (requires CPUID MONITOR/MWAIT support)
//!
//! Also tracks idle statistics (entries per C-state, cumulative idle cycles)
//! for observability.
//!
//! The idle loop in `smp::cpu_idle_loop_inner` calls `cpu_idle_select_cstate()`
//! after a full idle pass with no runnable work, then enters the selected
//! C-state via `cpu_idle_enter_cstate()`.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use kernel_arch::cpuid::cpuid;
use crate::arch::x86_64::cpu::{hlt, sti};
use crate::smp::{current_cpu_id, MAX_CPUS};

// ---------------------------------------------------------------------------
// CPUID feature detection
// ---------------------------------------------------------------------------

/// CPUID leaf 0x01 ECX feature bits.
const ECX_MONITOR: u32 = 1 << 3; // MONITOR/MWAIT supported
const ECX_MWAIT: u32 = 1 << 4;

/// CPUID leaf 0x06 EAX feature bits (thermal and power management).
const EAX_ENHANCED_SPEEDSTEP: u32 = 1 << 0;

/// Cached CPUID feature detection results (set once at boot).
static HAVE_MONITOR_MWAIT: AtomicU64 = AtomicU64::new(0);
static HAVE_EST: AtomicU64 = AtomicU64::new(0);

/// Probe CPUID for idle-relevant features. Call once during early boot.
pub fn cpuidle_probe_features() {
    let f1 = cpuid(0x00000001);
    let mut have_mm = 0u64;
    if (f1.ecx & ECX_MONITOR) != 0 && (f1.ecx & ECX_MWAIT) != 0 {
        have_mm = 1;
    }
    HAVE_MONITOR_MWAIT.store(have_mm, Ordering::Relaxed);

    let f6 = cpuid(0x00000006);
    let mut have_est = 0u64;
    if (f6.eax & EAX_ENHANCED_SPEEDSTEP) != 0 {
        have_est = 1;
    }
    HAVE_EST.store(have_est, Ordering::Relaxed);

    crate::dprintln!(
        "[cpuidle] MONITOR/MWAIT={} EnhancedSpeedStep={}",
        have_mm,
        have_est
    );
}

/// Returns true if MONITOR/MWAIT is available for deeper C-states.
pub fn cpuidle_have_monitor_mwait() -> bool {
    HAVE_MONITOR_MWAIT.load(Ordering::Relaxed) != 0
}

/// Returns true if Enhanced SpeedStep (P-state) is available.
pub fn cpuidle_have_est() -> bool {
    HAVE_EST.load(Ordering::Relaxed) != 0
}

// ---------------------------------------------------------------------------
// C-state primitives
// ---------------------------------------------------------------------------

/// C-state identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cstate {
    C1 = 1, // hlt
    C2 = 2, // mwait, hint 0x1
    C3 = 3, // mwait, hint 0x2
}

/// `mwait` hint register (EAX) values per ACPI / Intel SDM.
const MWAIT_HINT_C2: u32 = 0x1;
const MWAIT_HINT_C3: u32 = 0x2;

/// Execute `monitor` on the given address.
///
/// Sets up the monitor address so that a write to that address by another
/// agent will break out of `mwait` early.
///
/// `MONITOR` reads the monitored address from `RAX` (64-bit mode).
#[inline(always)]
unsafe fn monitor(addr: *const u8) {
    unsafe {
        asm!("monitor", in("rax") addr as u64, options(nostack, preserves_flags));
    }
}

/// Execute `mwait` with the given hint (EAX) and extensions (ECX).
///
/// Returns when an interrupt, NMI, or write to the monitored address occurs.
#[inline(always)]
unsafe fn mwait(hint: u32, extensions: u32) -> u32 {
    let eax: u32;
    unsafe {
        asm!(
            "mwait",
            in("eax") hint,
            in("ecx") extensions,
            lateout("eax") eax,
            options(nostack, preserves_flags)
        );
    }
    eax
}

/// Enter C1 via `hlt`. Requires IRQs enabled so `hlt` can be retired.
#[inline(always)]
unsafe fn enter_c1() {
    sti();
    hlt();
}

/// Enter C2 via `mwait` with hint 0x1.
///
/// `monitor` must have been executed first on the same address. Returns
/// the EAX value from `mwait` (reserved / wakeup reason).
#[inline(always)]
unsafe fn enter_c2(addr: *const u8) -> u32 {
    unsafe {
        monitor(addr);
        sti();
        mwait(MWAIT_HINT_C2, 0)
    }
}

/// Enter C3 via `mwait` with hint 0x2.
///
/// Requires `monitor` on the same address first.
#[inline(always)]
unsafe fn enter_c3(addr: *const u8) -> u32 {
    unsafe {
        monitor(addr);
        sti();
        mwait(MWAIT_HINT_C3, 0)
    }
}

// ---------------------------------------------------------------------------
// Idle statistics
// ---------------------------------------------------------------------------

/// Per-CPU idle statistics.
#[repr(C, align(64))]
pub struct CpuIdleStats {
    pub c1_entries: AtomicU64,
    pub c2_entries: AtomicU64,
    pub c3_entries: AtomicU64,
    pub idle_cycles: AtomicU64,
    pub wakeups: AtomicU64,
}

impl CpuIdleStats {
    const fn new() -> Self {
        Self {
            c1_entries: AtomicU64::new(0),
            c2_entries: AtomicU64::new(0),
            c3_entries: AtomicU64::new(0),
            idle_cycles: AtomicU64::new(0),
            wakeups: AtomicU64::new(0),
        }
    }
}

/// Per-CPU idle stats array, indexed by CPU ID.
static IDLE_STATS: [CpuIdleStats; MAX_CPUS] = [
    CpuIdleStats::new(),
    CpuIdleStats::new(),
    CpuIdleStats::new(),
    CpuIdleStats::new(),
];

/// Record an entry into the given C-state.
#[inline(always)]
fn record_cstate_entry(cstate: Cstate) {
    let cpu_id = current_cpu_id() as usize;
    let stats = &IDLE_STATS[cpu_id];
    match cstate {
        Cstate::C1 => stats.c1_entries.fetch_add(1, Ordering::Relaxed),
        Cstate::C2 => stats.c2_entries.fetch_add(1, Ordering::Relaxed),
        Cstate::C3 => stats.c3_entries.fetch_add(1, Ordering::Relaxed),
    };
    stats.wakeups.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// C-state selection and entry
// ---------------------------------------------------------------------------

/// Static monitoring address for `monitor`/`mwait`. A dedicated cache line
/// (64-byte aligned, never written by normal code) so that `mwait` breaks
/// only on explicit writes (or interrupts).
#[repr(align(64))]
struct MonitorAddrStorage([u8; 64]);

static MONITOR_ADDR_STORAGE: MonitorAddrStorage = MonitorAddrStorage([0; 64]);

/// Returns a pointer to the monitoring address.
#[inline(always)]
fn monitor_addr() -> *const u8 {
    &MONITOR_ADDR_STORAGE.0[0]
}

/// Select the deepest C-state to enter, based on how long the CPU has been
/// idle (measured in consecutive idle loop iterations with no runnable work).
///
/// `idle_iterations` counts how many times this CPU has looped through the
/// idle path without finding work. Higher values justify deeper C-states.
pub fn cpuidle_select_cstate(idle_iterations: u64) -> Cstate {
    if !cpuidle_have_monitor_mwait() {
        return Cstate::C1;
    }
    if idle_iterations >= 8 {
        Cstate::C3
    } else if idle_iterations >= 3 {
        Cstate::C2
    } else {
        Cstate::C1
    }
}

/// Enter the selected C-state. Returns after waking.
///
/// `addr` must point to the monitor address (stable for the lifetime of the
/// boot). Returns the C-state actually entered.
pub unsafe fn cpuidle_enter_cstate(cstate: Cstate) -> Cstate {
    let addr = monitor_addr();
    match cstate {
        Cstate::C1 => {
            record_cstate_entry(Cstate::C1);
            enter_c1();
            Cstate::C1
        }
        Cstate::C2 => {
            record_cstate_entry(Cstate::C2);
            enter_c2(addr);
            Cstate::C2
        }
        Cstate::C3 => {
            record_cstate_entry(Cstate::C3);
            enter_c3(addr);
            Cstate::C3
        }
    }
}

/// Return a formatted summary of idle stats for the given CPU.
pub fn cpuidle_stats_summary(cpu_id: usize) -> Option<(u64, u64, u64, u64, u64)> {
    if cpu_id >= IDLE_STATS.len() {
        return None;
    }
    let s = &IDLE_STATS[cpu_id];
    Some((
        s.c1_entries.load(Ordering::Relaxed),
        s.c2_entries.load(Ordering::Relaxed),
        s.c3_entries.load(Ordering::Relaxed),
        s.idle_cycles.load(Ordering::Relaxed),
        s.wakeups.load(Ordering::Relaxed),
    ))
}

// ---------------------------------------------------------------------------
// Idle iteration tracking (for C-state depth selection)
// ---------------------------------------------------------------------------

/// Consecutive idle-loop iterations with no runnable work, per CPU.
/// Used to select deeper C-states the longer a CPU stays idle.
static IDLE_ITERATIONS: [AtomicU64; MAX_CPUS] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Reset the idle iteration counter for a CPU (called when work is found).
#[inline(always)]
pub fn cpuidle_reset_iterations(cpu_id: usize) {
    if cpu_id < IDLE_ITERATIONS.len() {
        IDLE_ITERATIONS[cpu_id].store(0, Ordering::Relaxed);
    }
}

/// Increment and return the idle iteration counter for a CPU.
#[inline(always)]
pub fn cpuidle_inc_iterations(cpu_id: usize) -> u64 {
    if cpu_id < IDLE_ITERATIONS.len() {
        IDLE_ITERATIONS[cpu_id].fetch_add(1, Ordering::Relaxed) + 1
    } else {
        0
    }
}
