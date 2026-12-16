//! Intel RAPL (Running Average Power Limit) energy counters and power
//! limits.
//!
//! MSR map (from the Linux `msr-index.h` names):
//! - `MSR_RAPL_POWER_UNIT` (0x606): bits 3..0 power unit (2^-P W),
//!   bits 12..8 energy unit (2^-E J), bits 19..16 time unit.
//! - `MSR_PKG_POWER_LIMIT` (0x610): package power limit, bits 14..0.
//! - `MSR_PKG_ENERGY_STATUS` (0x611): 32-bit wrapping package energy.
//! - `MSR_PP0_POWER_LIMIT` (0x638): core-domain power limit.
//! - `MSR_PP0_ENERGY_STATUS` (0x639): core-domain energy counter.
//!
//! Intel publishes no single architectural CPUID bit for RAPL (Linux
//! matches family/models). We use CPUID.06H:EAX[4] (power limit
//! notification) as the closest proxy: PLN events are produced by the
//! RAPL power-limit machinery. A mismatch degrades to `None`; an MSR is
//! never probed by faulting.

use super::{has_leaf6, is_intel, is_local_cpu, msr_reads_allowed};
use kernel_hal::cpuid;
use kernel_hal::rdmsr;

pub const MSR_RAPL_POWER_UNIT: u32 = 0x606;
pub const MSR_PKG_POWER_LIMIT: u32 = 0x610;
pub const MSR_PKG_ENERGY_STATUS: u32 = 0x611;
pub const MSR_PP0_POWER_LIMIT: u32 = 0x638;
pub const MSR_PP0_ENERGY_STATUS: u32 = 0x639;

/// Mask of the power-limit field in the `*_POWER_LIMIT` MSRs.
const POWER_LIMIT_MASK: u64 = 0x7FFF;

fn rapl_supported() -> bool {
    has_leaf6() && is_intel() && (cpuid(6).eax & (1 << 4)) != 0
}

/// Energy status unit exponent E (1 unit = 2^-E joules).
fn energy_unit_exp() -> u32 {
    // Safety: rapl_supported() + msr_reads_allowed() were established by
    // the caller; 0x606 is the RAPL power unit MSR.
    let unit = unsafe { rdmsr(MSR_RAPL_POWER_UNIT) };
    ((unit >> 8) & 0x1F) as u32
}

/// Power unit exponent P (1 unit = 2^-P watts).
fn power_unit_exp() -> u32 {
    // Safety: rapl_supported() + msr_reads_allowed() were established by
    // the caller; 0x606 is the RAPL power unit MSR.
    let unit = unsafe { rdmsr(MSR_RAPL_POWER_UNIT) };
    (unit & 0xF) as u32
}

/// Scale a raw 32-bit RAPL counter to micro-units (uJ or uW).
fn raw_to_micro(raw: u32, exponent: u32) -> u64 {
    // exponent is at most 31 by construction (5-bit field), so
    // raw * 1_000_000 fits comfortably in u64 before the shift.
    ((raw as u64) * 1_000_000) >> exponent.min(63)
}

/// Package energy consumed since boot, in microjoules, on the local CPU.
///
/// `None` for a remote CPU, under a hypervisor, or when the CPU does not
/// advertise the RAPL proxy feature.
pub fn rapl_energy_uj(cpu: u32) -> Option<u64> {
    if !is_local_cpu(cpu) || !msr_reads_allowed() || !rapl_supported() {
        return None;
    }
    let exp = energy_unit_exp();
    // Safety: rapl_supported() established the RAPL MSR block and MSR
    // access was established above; 0x611 is the package energy counter.
    let raw = unsafe { rdmsr(MSR_PKG_ENERGY_STATUS) };
    Some(raw_to_micro(raw as u32, exp))
}

/// Core-domain (PP0) energy in microjoules, on the local CPU.
pub fn rapl_pp0_energy_uj(cpu: u32) -> Option<u64> {
    if !is_local_cpu(cpu) || !msr_reads_allowed() || !rapl_supported() {
        return None;
    }
    let exp = energy_unit_exp();
    // Safety: rapl_supported() established the RAPL MSR block and MSR
    // access was established above; 0x639 is the PP0 energy counter.
    let raw = unsafe { rdmsr(MSR_PP0_ENERGY_STATUS) };
    Some(raw_to_micro(raw as u32, exp))
}

/// Package power limit in microwatts, on the local CPU.
pub fn rapl_power_limit_uw(cpu: u32) -> Option<u64> {
    if !is_local_cpu(cpu) || !msr_reads_allowed() || !rapl_supported() {
        return None;
    }
    let exp = power_unit_exp();
    // Safety: rapl_supported() established the RAPL MSR block and MSR
    // access was established above; 0x610 is the package power limit.
    let raw = unsafe { rdmsr(MSR_PKG_POWER_LIMIT) } & POWER_LIMIT_MASK;
    Some(raw_to_micro(raw as u32, exp))
}

/// Core-domain (PP0) power limit in microwatts, on the local CPU.
pub fn rapl_pp0_power_limit_uw(cpu: u32) -> Option<u64> {
    if !is_local_cpu(cpu) || !msr_reads_allowed() || !rapl_supported() {
        return None;
    }
    let exp = power_unit_exp();
    // Safety: rapl_supported() established the RAPL MSR block and MSR
    // access was established above; 0x638 is the PP0 power limit.
    let raw = unsafe { rdmsr(MSR_PP0_POWER_LIMIT) } & POWER_LIMIT_MASK;
    Some(raw_to_micro(raw as u32, exp))
}

/// Difference between two [`rapl_energy_uj`] samples.
///
/// The underlying MSR counter is 32 bits and wraps. Scaled values cannot
/// be unwrapped without the raw counter, so a wrap is reported as `None`
/// (resample) rather than as a huge bogus delta.
pub fn rapl_energy_delta_uj(previous_uj: u64, current_uj: u64) -> Option<u64> {
    current_uj.checked_sub(previous_uj)
}
