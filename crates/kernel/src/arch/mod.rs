pub mod seam;

#[cfg(target_arch = "x86_64")]
pub mod x86_64;

#[cfg(target_arch = "aarch64")]
pub mod aarch64;

pub use seam::{Arch, DateTime, Firmware, Ipi, IrqRoute, PciConfig, Polarity, Trigger};

#[cfg(target_arch = "x86_64")]
pub type Current = x86_64::seam::X86_64;

#[cfg(target_arch = "aarch64")]
pub type Current = aarch64::Aarch64;
