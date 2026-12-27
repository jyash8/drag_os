// Arch leaf modules now live in `kernel-arch` (crate split, final
// increment). Re-exported here so every
// `crate::arch::x86_64::<module>::...` path in the kernel is unchanged.
pub use kernel_arch::{cpuid, debug, gdt, idt, io, msr, pic, port, tss};

pub mod abi;
pub mod acpi;
pub mod apic;
pub mod cpu;
pub mod ioapic;
pub mod paging;
pub mod pci;
pub mod power;
pub mod random;
pub mod seam;
pub mod trampoline;
pub use kernel_arch::uaccess;
