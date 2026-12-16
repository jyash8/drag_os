//! Hardware-monitoring (hwmon) subset: coretemp, RAPL, cpufreq and
//! NCT6775-style Super I/O sensors.
//!
//! This crate is leaf-only: it takes no kernel spinlocks and allocates
//! nothing. Every MSR read is gated by CPUID and by a hypervisor check
//! (see [`msr_reads_allowed`]), every loop is bounded, and every port or
//! MSR access carries its own safety argument.
#![no_std]

pub mod coretemp;
pub mod cpufreq;
pub mod rapl;
pub mod superio;

use core::fmt;
use core::writeln;

use kernel_hal::cpuid;
use kernel_hal::outb;

/// QEMU isa-debugcon output port (same sink as `dprint!`).
const DEBUGCON_PORT: u16 = 0x402;

/// The sensor families this subset knows about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SensorKind {
    CoreTemp,
    Rapl,
    Cpufreq,
    SuperIo,
}

/// Static description of one sensor family.
#[derive(Clone, Copy)]
pub struct Sensor {
    pub name: &'static str,
    pub kind: SensorKind,
}

/// The registry backing [`sensors`].
static SENSORS: [Sensor; 4] = [
    Sensor {
        name: "coretemp",
        kind: SensorKind::CoreTemp,
    },
    Sensor {
        name: "rapl",
        kind: SensorKind::Rapl,
    },
    Sensor {
        name: "cpufreq",
        kind: SensorKind::Cpufreq,
    },
    Sensor {
        name: "superio",
        kind: SensorKind::SuperIo,
    },
];

/// The hwmon sensor registry. Fixed-size and lock-free: callers may hold
/// the returned slice forever.
pub fn sensors() -> &'static [Sensor] {
    &SENSORS
}

/// Highest basic CPUID leaf understood by the current CPU.
pub(crate) fn max_basic_leaf() -> u32 {
    cpuid(0).eax
}

/// Whether CPUID leaf 6 (thermal and power management) exists.
pub(crate) fn has_leaf6() -> bool {
    max_basic_leaf() >= 6
}

/// Whether the CPU is an Intel part ("GenuineIntel" in CPUID.0).
pub(crate) fn is_intel() -> bool {
    let vendor = cpuid(0);
    vendor.ebx == 0x756e_6547 && vendor.edx == 0x4965_6e69 && vendor.ecx == 0x6c65_746e
}

/// CPUID.01H:ECX[31]: a hypervisor is present.
fn hypervisor_present() -> bool {
    max_basic_leaf() >= 1 && (cpuid(1).ecx & (1 << 31)) != 0
}

/// Whether model-specific MSRs may be read on this machine.
///
/// A `rdmsr` of an MSR the CPU (or the hypervisor emulating it) does not
/// implement raises #GP, and this kernel treats a kernel-mode #GP as
/// fatal. There is no fault-recovery path to probe an MSR, so under a
/// hypervisor we decline all MSR reads: a guest can be handed the host's
/// CPUID (QEMU `-cpu host`) without the matching MSR emulation. On bare
/// metal the per-feature CPUID gates are authoritative.
pub fn msr_reads_allowed() -> bool {
    !hypervisor_present()
}

/// Whether `cpu` is the core executing this code.
///
/// `rdmsr` can only read the local core's MSRs; a remote CPU would
/// require an IPI rendezvous, which this leaf-only module does not do.
pub(crate) fn is_local_cpu(cpu: u32) -> bool {
    cpu == kernel_hal::current_cpu_id()
}

/// Lock-free, allocation-free writer straight to the QEMU debugcon port.
///
/// Deliberately bypasses the `dprint!` lock: [`dump`] must be callable from
/// a timer context where spinning on another CPU's diagnostic lock is not
/// acceptable. Lines may interleave with concurrent `dprint!` output; that
/// is the documented trade-off.
struct DebugConRaw;

impl fmt::Write for DebugConRaw {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            // Safety: 0x402 is the QEMU isa-debugcon port; an 8-bit `out`
            // has no memory side effects and cannot fault.
            unsafe { outb(DEBUGCON_PORT, byte) };
        }
        Ok(())
    }
}

/// Print one line per sensor to debugcon.
///
/// Safe from timer/interrupt context: no allocation, no spinlock, no
/// unbounded work (at most `MAX_CPUS` CPUs and two Super I/O port pairs).
pub fn dump() {
    let mut out = DebugConRaw;
    let _ = dump_to(&mut out);
}

/// Format the sensor dump into any [`fmt::Write`] sink.
///
/// The caller owns the sink, so a process-context caller can pass a
/// serial/VT writer while a timer-context caller passes a lock-free one.
pub fn dump_to(out: &mut impl fmt::Write) -> fmt::Result {
    // The HAL count is already clamped to the machine's CPU limit;
    // the loop is bounded by contract ("never 0, already clamped").
    let cpus = kernel_hal::cpu_count();
    for cpu in 0..cpus {
        let cpu = cpu as u32;
        match coretemp::read_temp_c(cpu) {
            Some(temp) => writeln!(out, "HWMON coretemp cpu{} temp={}", cpu, temp)?,
            None => writeln!(out, "HWMON coretemp cpu{} temp=n/a", cpu)?,
        }
        match rapl::rapl_energy_uj(cpu) {
            Some(energy) => writeln!(out, "HWMON rapl cpu{} energy_uj={}", cpu, energy)?,
            None => writeln!(out, "HWMON rapl cpu{} energy_uj=n/a", cpu)?,
        }
        match cpufreq::cpu_mhz(cpu) {
            Some(mhz) => writeln!(out, "HWMON cpufreq cpu{} mhz={}", cpu, mhz)?,
            None => writeln!(out, "HWMON cpufreq cpu{} mhz=n/a", cpu)?,
        }
    }
    // Super I/O is machine-global, not per-CPU. Print nothing when no chip
    // is present so a QEMU boot stays quiet.
    if let Some(chip) = superio::probe_superio() {
        writeln!(
            out,
            "HWMON superio {} chip={:#06x} base={:#x}",
            chip.name, chip.chip_id, chip.hwmon_base
        )?;
    }
    Ok(())
}
