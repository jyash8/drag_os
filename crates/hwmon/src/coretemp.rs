//! Intel coretemp-style digital thermal sensor (DTS) support.
//!
//! Relevant MSRs:
//! - `IA32_TEMPERATURE_TARGET` (0x1A2): TjMax in bits 16..23.
//! - `IA32_THERM_STATUS` (0x19C): per-core readout; bits 16..22 are the
//!   degrees below TjMax, bit 31 says the readout is valid.
//! - `IA32_PACKAGE_THERM_STATUS` (0x1B1): package readout, same layout.
//!
//! Reading an MSR the CPU does not implement raises #GP, which this
//! kernel treats as fatal, so each read is gated by the CPUID bit that
//! advertises it (CPUID.06H:EAX[0] for DTS, EAX[6] for package thermal)
//! and by [`msr_reads_allowed`].

use super::{has_leaf6, is_intel, is_local_cpu, msr_reads_allowed};
use kernel_hal::cpuid;
use kernel_hal::rdmsr;

pub const MSR_IA32_THERM_STATUS: u32 = 0x19C;
pub const MSR_IA32_TEMPERATURE_TARGET: u32 = 0x1A2;
pub const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;

/// TjMax assumed when the target MSR reads back zero. Linux coretemp uses
/// the same 100 C default for unknown models.
const DEFAULT_TJMAX_C: i32 = 100;

/// CPUID.06H:EAX[0]: digital temperature sensor.
fn dts_supported() -> bool {
    has_leaf6() && (cpuid(6).eax & 1) != 0
}

/// CPUID.06H:EAX[6]: package thermal management.
fn package_thermal_supported() -> bool {
    has_leaf6() && (cpuid(6).eax & (1 << 6)) != 0
}

/// Decode one thermal-status MSR value.
///
/// Bit 31 gates the readout; bits 16..22 count degrees below TjMax.
fn decode_therm_status(status: u64, tjmax_c: i32) -> Option<i32> {
    if status & (1 << 31) == 0 {
        return None;
    }
    let below_tjmax = ((status >> 16) & 0x7F) as i32;
    Some(tjmax_c - below_tjmax)
}

/// TjMax in degrees Celsius.
///
/// Only called after DTS support and MSR access were established.
fn tjmax_c() -> i32 {
    // Safety: the caller established CPUID.06H:EAX[0] (DTS) and
    // msr_reads_allowed(); 0x1A2 belongs to the DTS thermal block. A zero
    // target falls back to the architectural default instead of
    // producing a bogus negative temperature.
    let raw = unsafe { rdmsr(MSR_IA32_TEMPERATURE_TARGET) };
    let target = ((raw >> 16) & 0xFF) as i32;
    if target == 0 { DEFAULT_TJMAX_C } else { target }
}

/// Current temperature of `cpu` in degrees Celsius.
///
/// Returns `None` when `cpu` is not the local core (RDMSR is per-core),
/// when running under a hypervisor, when the CPU is not an Intel DTS
/// part, or when the readout is not valid. Never panics.
pub fn read_temp_c(cpu: u32) -> Option<i32> {
    if !is_local_cpu(cpu) || !msr_reads_allowed() {
        return None;
    }
    if !is_intel() || !dts_supported() {
        return None;
    }
    let tjmax = tjmax_c();
    // Safety: CPUID.06H:EAX[0] advertises the DTS MSRs, and MSR access was
    // established above; 0x19C is the per-core thermal status.
    let core_status = unsafe { rdmsr(MSR_IA32_THERM_STATUS) };
    if let Some(temp) = decode_therm_status(core_status, tjmax) {
        return Some(temp);
    }
    if package_thermal_supported() {
        // Safety: CPUID.06H:EAX[6] advertises package thermal management
        // and therefore 0x1B1; MSR access was established above.
        let package_status = unsafe { rdmsr(MSR_IA32_PACKAGE_THERM_STATUS) };
        return decode_therm_status(package_status, tjmax);
    }
    None
}
