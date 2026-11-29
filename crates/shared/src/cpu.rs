//! CPU / SMP limits shared between the kernel and the tooling.
//!
//! `MAX_CPUS` bounds every fixed-size per-CPU array in the kernel
//! (`CPUS`, `CPU_APIC_IDS`, `IDLE_STACK_TOPS`, `CpuStateArray`, …). It must
//! never be *less* than the number of CPUs the QEMU test harness requests via
//! `-smp`, or the kernel indexes past those arrays — silent cross-core memory
//! corruption whose symptom appears on a different core than the cause.
//!
//! Keeping the single source of truth here lets both the kernel
//! (`kernel::smp::MAX_CPUS`) and the harness (`tools`' `QemuConfig`) agree on
//! the ceiling without hand-maintaining two copies.

/// Maximum number of logical CPUs the kernel can support at compile time.
pub const MAX_CPUS: usize = 4;
