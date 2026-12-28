//! Kernel-side LinuxKPI hooks (milestone M0 foundation).
//!
//! This module provides the *definitions* for the `extern "C"` hooks
//! that `crates/linuxkpi` only declares (`kpi_print`, `kpi_spin_*`,
//! `kpi_mutex_*`, `kpi_udelay`, `kpi_mdelay`) plus the C-visible
//! `kpi_bug_on`/`kpi_warn_on` backends declared in
//! `crates/linuxkpi/include/linux/kernel.h`. See `hooks.rs` for the
//! implementation notes and this directory's `README.md` for the
//! hook-by-hook mapping table and the remaining integration steps.
//!
//! Invariants this code is held to (AGENTS.md):
//!
//! - §1 lock ordering: hook implementations never hold a DragOS
//!   global lock (`SCHEDULER`, `CPUS[k]`, wait queues, `process.lock()`,
//!   `FRAME_ALLOCATOR`, `mm_lock`) while acquiring or holding a KPI
//!   lock, and never acquire one of those while holding a KPI lock.
//!   The side-table claim scan in `hooks.rs` is lock-free (CAS on a
//!   per-slot key) precisely so that no table lock is ever held across
//!   a KPI lock acquisition.
//! - §2 interrupt masking: the DragOS `SpinLock` is irqsave-style
//!   (`lock()` cli's, guard drop sti-restores). The hooks replicate
//!   that contract across the C ABI boundary, where an RAII guard
//!   cannot live; see `hooks.rs` for how the saved-IF state is kept.
//! - §10 determinism / no hidden preemption: spinlock hooks never
//!   sleep and mask interrupts while held. The mutex hook is a
//!   documented spinning placeholder (mutually exclusive, preemptible
//!   between attempts) pending real wait-queue parking; it introduces
//!   no parking, blocking syscall, or hidden yield path — `PendingBlock`
//!   in `tasks/wait.rs` is a closed enum and gaining a mutex variant is
//!   parent-owned integration work (see `README.md`).
//!
//! The sibling modules define the remaining declared-but-undefined
//! header surface (workqueue/timer/DMA/netdevice/skbuff); see each
//! file's module docs and the implementation map appended to
//! `README.md` in this directory. The timer scan additionally needs
//! the parent-owned one-line tick hook drafted there.
//! Symbol retention for all of the above lives in `anchors.rs`.

pub mod anchors;
pub mod devres;
pub mod dma;
pub mod drm;
pub mod e1000;
pub mod firmware;
pub mod genalloc;
pub mod hooks;
pub mod idr;
pub mod io;
pub mod irq;
pub mod kref;
pub mod mm;
pub mod napi;
pub mod netdevice;
pub mod pci;
pub mod pcie_pm;
pub mod r8169;
pub mod timer;
pub mod virtio;
pub mod vboxvideo;
pub mod vmwgfx;
pub mod wait;
pub mod workqueue;
