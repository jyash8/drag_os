use core::{
    hint::spin_loop,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

const INCOMPLETE: u8 = 0;
const RUNNING: u8 = 1;
const COMPLETE: u8 = 2;

/// Spins between in-place IPI service attempts (same cadence as the
/// shootdown service in mm_lock.rs; pinned by design, see V2-DESIGN.md).
pub const SERVICE_INTERVAL: u64 = 1 << 16;

/// Installed by the kernel at boot: services a pending 0xFE TLB-shootdown
/// round in place, so a waiter stuck in this spin cannot starve a holder
/// that needs the IPI. Kept as a plain fn pointer so this crate stays
/// kernel-free.
static IPI_SERVICE: AtomicUsize = AtomicUsize::new(0);

pub fn set_ipi_service(f: fn()) {
    IPI_SERVICE.store(f as usize, Ordering::Release);
}

#[inline]
fn service_ipi() {
    let f = IPI_SERVICE.load(Ordering::Acquire);
    if f != 0 {
        // SAFETY: only a fn() pointer is ever stored (set_ipi_service).
        let f: fn() = unsafe { core::mem::transmute(f) };
        f();
    }
}

pub struct Once {
    state: AtomicU8,
}

impl Once {
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(INCOMPLETE),
        }
    }

    #[inline]
    pub fn is_complete(&self) -> bool {
        self.state.load(Ordering::Acquire) == COMPLETE
    }

    pub fn call_once<F>(&self, f: F)
    where
        F: FnOnce(),
    {
        if self.is_complete() {
            return;
        }

        let exchange_result =
            self.state
                .compare_exchange(INCOMPLETE, RUNNING, Ordering::Acquire, Ordering::Relaxed);

        match exchange_result {
            Ok(_) => {
                f();
                self.state.store(COMPLETE, Ordering::Release);
            }
            Err(mut current_state) => {
                let mut svc: u64 = 0;
                while current_state != COMPLETE {
                    svc += 1;
                    if svc & (SERVICE_INTERVAL - 1) == 0 {
                        service_ipi();
                    }
                    spin_loop();
                    current_state = self.state.load(Ordering::Acquire);
                }
            }
        }
    }
}
