//! Coarse CPU frequency estimate from `IA32_PERF_STATUS` and the
//! `IA32_MPERF`/`IA32_APERF` feedback counters.
//!
//! - `IA32_PERF_STATUS` (0x198): bits 8..15 hold the current P-state
//!   ratio; ratio * 100 MHz is the nominal core clock (the common 100 MHz
//!   bus-clock case, matching Linux's `cpu_khz` estimate).
//! - `IA32_MPERF` (0xE7) / `IA32_APERF` (0xE8): free-running counters at
//!   the maximum and actual frequency. Their ratio over a short window
//!   scales the nominal clock to the effective clock.

use super::{has_leaf6, is_local_cpu, max_basic_leaf, msr_reads_allowed};
use kernel_hal::cpuid;
use kernel_hal::rdmsr;

pub const MSR_IA32_MPERF: u32 = 0xE7;
pub const MSR_IA32_APERF: u32 = 0xE8;
pub const MSR_IA32_PERF_STATUS: u32 = 0x198;

/// Assumed FSB clock for the ratio decode (MHz).
const BUS_MHZ: u32 = 100;

/// Bounded busy window between the two counter samples.
const APERF_WINDOW_SPINS: u32 = 4096;

/// CPUID.01H:ECX[7]: Enhanced SpeedStep (IA32_PERF_STATUS).
fn est_supported() -> bool {
    max_basic_leaf() >= 1 && (cpuid(1).ecx & (1 << 7)) != 0
}

/// CPUID.06H:ECX[0]: MPERF/APERF effective-frequency interface.
fn aperf_mperf_supported() -> bool {
    has_leaf6() && (cpuid(6).ecx & 1) != 0
}

/// Nominal clock in MHz from the current P-state ratio.
fn nominal_mhz() -> Option<u32> {
    if !est_supported() {
        return None;
    }
    // Safety: CPUID.01H:ECX[7] advertises the Enhanced SpeedStep MSRs and
    // MSR access was established by the caller; 0x198 is IA32_PERF_STATUS.
    let perf = unsafe { rdmsr(MSR_IA32_PERF_STATUS) };
    let ratio = ((perf >> 8) & 0xFF) as u32;
    if ratio == 0 {
        return None;
    }
    Some(ratio * BUS_MHZ)
}

/// Deltas `(aperf, mperf)` over a short bounded busy window.
fn aperf_mperf_window() -> Option<(u64, u64)> {
    if !aperf_mperf_supported() {
        return None;
    }
    // Safety: CPUID.06H:ECX[0] advertises the MPERF/APERF MSRs and MSR
    // access was established by the caller; 0xE7/0xE8 are those counters.
    let mperf0 = unsafe { rdmsr(MSR_IA32_MPERF) };
    // Safety: as above.
    let aperf0 = unsafe { rdmsr(MSR_IA32_APERF) };
    // Bounded window; black_box keeps the loop from being optimised away
    // while the counters tick.
    let mut spin = 0u32;
    for i in 0..APERF_WINDOW_SPINS {
        spin = spin.wrapping_add(i ^ spin);
        core::hint::spin_loop();
    }
    core::hint::black_box(spin);
    // Safety: as above.
    let mperf1 = unsafe { rdmsr(MSR_IA32_MPERF) };
    // Safety: as above.
    let aperf1 = unsafe { rdmsr(MSR_IA32_APERF) };
    Some((aperf1.wrapping_sub(aperf0), mperf1.wrapping_sub(mperf0)))
}

/// Effective core clock of `cpu` in MHz, or `None`.
///
/// `None` for a remote CPU, under a hypervisor, or when the CPU has no
/// IA32_PERF_STATUS ratio to anchor an absolute frequency. The APERF/MPERF
/// ratio only scales that anchor; it is never used to invent one.
pub fn cpu_mhz(cpu: u32) -> Option<u32> {
    if !is_local_cpu(cpu) || !msr_reads_allowed() {
        return None;
    }
    let nominal = nominal_mhz()?;
    match aperf_mperf_window() {
        Some((aperf, mperf)) if aperf > 0 && mperf > 0 => {
            let scaled = (nominal as u64) * aperf / mperf;
            if scaled == 0 || scaled > u32::MAX as u64 {
                Some(nominal)
            } else {
                Some(scaled as u32)
            }
        }
        _ => Some(nominal),
    }
}
