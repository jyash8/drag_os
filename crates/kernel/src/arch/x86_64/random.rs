//! Kernel-side entropy collection for the CSPRNG engine in `kernel-arch`
//! (ARCH SEAM tail).
//!
//! The ChaCha20 state machine and the RDRAND/RDTSC primitives moved to
//! `kernel_arch::random`; only the seed material that comes from kernel
//! state (monotonic ticks, current CPU id, bootloader ASLR seed) stays here.
//! This ordering is load-bearing: `init` runs at `lib.rs` before
//! `hal::init()`, so the engine must not touch a HAL service, and it must
//! not move behind one.

pub use kernel_arch::random::{fill_random, rdrand_u64};

/// Seed the CSPRNG. Called once from kernel init (pre-heap safe: the
/// state is a static SpinLock, seeding is pure arithmetic).
/// `boot_seed` is the bootloader-provided ASLR seed.
pub fn init(boot_seed: u64) {
    let ts = unsafe { core::arch::x86_64::_rdtsc() };
    let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    kernel_arch::random::seed(boot_seed, ts, ticks, crate::smp::current_cpu_id());
}
