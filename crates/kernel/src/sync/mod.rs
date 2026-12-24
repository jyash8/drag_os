// Leaf primitives now live in the `kernel-sync` crate (crate split,
// step 1). Re-exported so every `crate::sync::lazy`/`once` path keeps working.
pub use kernel_sync::{lazy, once};
pub mod hooks_install;
// Lock dependency checker (see artifacts/coherence-audit/LOCKDEP.md) -
// moved to the `kernel-sync` crate; re-exported so paths stay stable.
#[cfg(any(feature = "lockdep", test))]
pub use kernel_sync::lockdep;
#[cfg(feature = "diag")]
pub mod spin_diag;
pub use kernel_sync::spinlock;
