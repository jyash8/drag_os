//! Kernel-side definitions for `include/linux/interrupt.h`:
//! `request_irq`/`free_irq` over a bounded static registry, plus
//! [`dispatch_irq`] and the generic IDT trampolines the parent
//! installs (see TRANSPORT.md for the drafted parent patch — this
//! module cannot install itself: the IDT is built once in
//! `interrupts.rs` and `mod.rs`/`anchors.rs` wiring is parent-owned).
//!
//! # What the existing dispatch looks like (observed, matched here)
//!
//! There is no generic IRQ registry or hook point in the tree today:
//! `crate::interrupts::IDT` is a `Lazy<Idt>` whose initializer
//! hard-codes a handful of vectors (`interrupts.rs:63-98`), and the
//! global IDT is loaded once (`interrupts.rs:103-105`, AGENTS.md
//! §16.9 — one IDT for all CPUs, no per-CPU reload). Entries are
//! interrupt gates (`type_attr = 0x8E`, `arch/x86_64/idt.rs:32`), so
//! the CPU clears IF on entry: every device handler in the tree runs
//! with interrupts masked. The model handler is xHCI's
//! (`interrupts.rs:859-872`): `extern "x86-interrupt"`, conditional
//! `swapgs` on user entry/exit (AGENTS.md §4b), call the driver
//! routine, `lapic_eoi()`, conditional `swapgs` back — and no PIC
//! EOI, because its vector arrives via MSI-X to the LAPIC. The
//! keyboard/COM1 handlers additionally PIC-EOI because they are ISA
//! PIC lines; PCI MSI-X/IOAPIC vectors here are not. The
//! trampolines generated below replicate the xHCI pattern exactly.
//!
//! Consequences for KPI handlers, pinned here:
//!
//! - Handlers run in interrupt-gate context (IF=0, atomic):
//!   they must not sleep, park on a wait queue, take a sleeping
//!   mutex, or allocate with GFP_KERNEL (the `interrupt.h`
//!   contract). Taking leaf spinlocks, doing MMIO, and waking
//!   waiters the way the keyboard/COM1 handlers do (take
//!   `SCHEDULER` only after releasing data-queue locks) are the
//!   established shapes. `queue_work` is explicitly IRQ-safe once
//!   the worker exists (`workqueue.rs` module docs).
//! - [`dispatch_irq`] is called with **no locks held** (the
//!   registry lock is dropped before any handler runs) and with
//!   the kernel GS already swapped in by the trampoline.
//! - KPI irq numbers **are** IDT vectors in this milestone. There
//!   is no irq-desc allocator in the tree; xHCI already uses
//!   vector-as-identity (`XHCI_INTERRUPT_ID` is both its MSI-X
//!   message data and its IDT index). The reserved KPI pool is
//!   [`KPI_IRQ_VECTOR_FIRST`]..+[`KPI_IRQ_VECTOR_COUNT`]; drivers
//!   obtain their vector from the transport shim (virtio.h's
//!   `kpi_virtio_irq_vector`, parent-required definition) and pass
//!   it to `request_irq` unchanged. Vectors outside the pool can
//!   be registered in the registry — they simply have no installed
//!   IDT entry until the parent adds one, so they never fire
//!   (documented, not faked).
//!
//! # Registry contract (pinned here)
//!
//! - Capacity is `MAX_IRQ_HANDLERS` registrations. Overflow
//!   returns `-ENOMEM`: unlike the void-shaped sibling APIs, this
//!   one has an error channel, and a clean probe failure beats a
//!   boot panic for a legitimate 33rd device (documented choice).
//! - Duplicate `(irq, dev_id)` returns `-EBUSY`. A second handler
//!   on the same irq with a different `dev_id` requires
//!   `IRQF_SHARED` on **both** registrations, else `-EBUSY` — the
//!   flags subset in `interrupt.h` is honoured at least this far.
//! - `IRQF_PERCPU`/`IRQF_ONESHOT` return `-EOPNOTSUPP`: neither
//!   per-CPU delivery nor threaded-IRQ masking exists here, and
//!   silently accepting them would misstate the semantics. Other
//!   flag bits are stored verbatim and currently have no effect
//!   (trigger-mode routing belongs to the parent transport).
//! - `dev_id` is the unique cookie (the handler receives it back,
//!   `free_irq` matches it). NULL is accepted for compatibility
//!   but then matches every other NULL on that irq, like any
//!   other duplicate.
//! - `name` is copied (first 31 bytes) at registration; NULL means
//!   unnamed. The copy is diagnostic storage only.
//! - `free_irq` removes the entry. It returns void (header), so a
//!   non-matching `(irq, dev_id)` **panics loudly** — the sibling
//!   convention for foreign/double operations on void APIs
//!   (cf. `unregister_netdev`, `dma_free_coherent`).
//! - Dispatch snapshots matching handlers under the lock and calls
//!   them lock-free (the `timer.rs` extraction pattern). A handler
//!   freed concurrently with dispatch may therefore still run
//!   once from the snapshot; callers must quiesce their device
//!   before `free_irq`, exactly as the header requires. Handlers
//!   must not call `request_irq`/`free_irq` for their own irq from
//!   handler context.
//! - `IRQ_WAKE_THREAD` results count as handled but wake nothing:
//!   there is no threaded-handler infrastructure yet (named gap,
//!   not a silent success).
//! - `request_irq`/`free_irq` additionally notify the virtio PCI
//!   transport (`linuxkpi/virtio.rs`): a pool vector recorded by
//!   `kpi_virtio_irq_vector` has its MSI-X table entry armed when a
//!   handler is registered and masked when the last handler goes away.
//!   The hook is keyed by vector and is a no-op for every other IRQ.
//!
//! Lock order: the registry `SpinLock` is a leaf (innermost,
//! AGENTS.md §1). It is never held across a handler call, an
//! allocation, or any other lock acquisition. The transport hook runs
//! after the registry lock is dropped.

use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sync::spinlock::SpinLock;
use crate::arch::x86_64::idt::{Idt, InterruptStackFrame};

/// Mirror of `irq_handler_t` (`interrupt.h`): the handler receives
/// the irq number and the registered `dev_id` cookie, and returns
/// an `irqreturn_t` value (`IRQ_NONE`/`IRQ_HANDLED`/
/// `IRQ_WAKE_THREAD` below).
pub type IrqHandler = extern "C" fn(c_int, *mut c_void) -> c_int;

/// `IRQ_NONE` (interrupt.h): nothing handled.
pub const IRQ_NONE: c_int = 0;
/// `IRQ_HANDLED` (interrupt.h): interrupt handled.
pub const IRQ_HANDLED: c_int = 1;
/// `IRQ_WAKE_THREAD` (interrupt.h): threaded handler should run.
/// Counted as handled here; no thread is woken (module docs).
pub const IRQ_WAKE_THREAD: c_int = 2;

/// `IRQF_SHARED` (interrupt.h).
const IRQF_SHARED: usize = 0x0000_0080;
/// `IRQF_PERCPU` (interrupt.h) — rejected, see module docs.
const IRQF_PERCPU: usize = 0x0000_0400;
/// `IRQF_ONESHOT` (interrupt.h) — rejected, see module docs.
const IRQF_ONESHOT: usize = 0x0000_2000;

const EINVAL: c_int = 22;
const EBUSY: c_int = 16;
const ENOMEM: c_int = 12;
const EOPNOTSUPP: c_int = 95;

/// Max simultaneous `request_irq` registrations (module docs).
const MAX_IRQ_HANDLERS: usize = 32;
/// Stored name bytes (`name[NUL]` fits; longer names truncate).
const IRQ_NAME_MAX: usize = 32;

/// First vector of the reserved KPI device-vector pool (module
/// docs). 0x40 is xHCI's MSI-X vector, 0x81 the yield software
/// interrupt, 0x20-0x2C the PIC lines; 0x50.. is free today.
pub const KPI_IRQ_VECTOR_FIRST: u32 = 0x50;
/// Number of vectors in the reserved KPI pool (0x50..=0x57).
pub const KPI_IRQ_VECTOR_COUNT: u32 = 8;

/// Explicit reservation: diag vector 0xDF (`interrupts::V2SHOOT_DIAG_VECTOR`)
/// must never fall inside the dynamically allocated KPI MSI-X/IRQ pool.
#[cfg(feature = "diag")]
const _: () = assert!(
    0xDFu32 < KPI_IRQ_VECTOR_FIRST || 0xDFu32 >= KPI_IRQ_VECTOR_FIRST + KPI_IRQ_VECTOR_COUNT,
    "diag vector 0xDF overlaps LinuxKPI IRQ vector pool"
);

/// Pool occupancy bitmap: bit `i` = `KPI_IRQ_VECTOR_FIRST + i` in use.
/// A leaf atomic, so allocation never takes a spinlock and is safe from
/// probe/IRQ context.
static IRQ_VECTORS_IN_USE: AtomicU32 = AtomicU32::new(0);

/// Allocate one vector from the reserved KPI device-vector pool. Returns
/// `None` when every vector is taken. Pair with [`free_irq_vector`] on
/// the failure path; a claimed device keeps its vector for its
/// lifetime.
pub fn alloc_irq_vector() -> Option<u32> {
    let mask: u32 = (1u32 << KPI_IRQ_VECTOR_COUNT) - 1;
    let mut in_use = IRQ_VECTORS_IN_USE.load(Ordering::Acquire);
    loop {
        let free = !in_use & mask;
        if free == 0 {
            return None;
        }
        let bit = free.trailing_zeros();
        match IRQ_VECTORS_IN_USE.compare_exchange_weak(
            in_use,
            in_use | (1 << bit),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(KPI_IRQ_VECTOR_FIRST + bit),
            Err(current) => in_use = current,
        }
    }
}

/// Return a vector from [`alloc_irq_vector`]. Vectors outside the pool
/// are ignored (nothing was recorded for them).
pub fn free_irq_vector(vector: u32) {
    if vector < KPI_IRQ_VECTOR_FIRST || vector >= KPI_IRQ_VECTOR_FIRST + KPI_IRQ_VECTOR_COUNT {
        return;
    }
    let bit = vector - KPI_IRQ_VECTOR_FIRST;
    IRQ_VECTORS_IN_USE.fetch_and(!(1 << bit), Ordering::Release);
    // Forget any transport state recorded for the vector (linuxkpi/
    // virtio.rs): a later owner of this vector must start clean.
    super::virtio::on_vector_freed(vector);
}

#[derive(Clone, Copy)]
struct IrqEntry {
    irq: u32,
    handler: Option<IrqHandler>,
    dev_id: *mut c_void,
    flags: usize,
    /// Diagnostic copy of the registration name (see module docs).
    #[allow(dead_code)]
    name: [u8; IRQ_NAME_MAX],
}

impl IrqEntry {
    const EMPTY: Self = Self {
        irq: 0,
        handler: None,
        dev_id: core::ptr::null_mut(),
        flags: 0,
        name: [0; IRQ_NAME_MAX],
    };
}

struct IrqRegistry {
    entries: [IrqEntry; MAX_IRQ_HANDLERS],
    len: usize,
}

// SAFETY: every access to the raw `dev_id` pointers inside is
// serialized by the SpinLock<IrqRegistry> static that owns this
// registry; the pointers are only ever compared and handed back to
// the owning handler, never dereferenced here.
unsafe impl Send for IrqRegistry {}

impl IrqRegistry {
    const fn new() -> Self {
        Self {
            entries: [IrqEntry::EMPTY; MAX_IRQ_HANDLERS],
            len: 0,
        }
    }

    fn position(&self, irq: u32, dev_id: *mut c_void) -> Option<usize> {
        self.entries[..self.len]
            .iter()
            .position(|e| e.irq == irq && e.dev_id == dev_id)
    }

    fn remove(&mut self, idx: usize) {
        self.len -= 1;
        self.entries[idx] = self.entries[self.len];
        self.entries[self.len] = IrqEntry::EMPTY;
    }
}

static REGISTRY: SpinLock<IrqRegistry> = SpinLock::named("KPI_IRQ", IrqRegistry::new());

/// Copy a NUL-terminated driver name into the fixed slot. Returns
/// the zero-padded array; NULL/empty/non-UTF-8 names degrade to the
/// bytes read (name storage is diagnostic only).
///
/// # Safety (caller contract, per the header)
/// When non-NULL, `name` addresses a valid NUL-terminated string
/// for the duration of the call (a string literal in practice).
fn copy_name(name: *const c_char) -> [u8; IRQ_NAME_MAX] {
    let mut out = [0u8; IRQ_NAME_MAX];
    if name.is_null() {
        return out;
    }
    // SAFETY: per the caller contract above; only the first
    // IRQ_NAME_MAX - 1 bytes are read, stopping at the NUL.
    let bytes = unsafe { core::ffi::CStr::from_ptr(name).to_bytes() };
    let n = core::cmp::min(bytes.len(), IRQ_NAME_MAX - 1);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

/// `int request_irq(unsigned int irq, irq_handler_t handler,
/// unsigned long flags, const char *name, void *dev_id)`
/// (interrupt.h) — register `handler` for `irq` under the `dev_id`
/// cookie. Returns 0, `-EINVAL` (NULL handler), `-EBUSY`
/// (duplicate cookie, or unshared line already taken), `-ENOMEM`
/// (registry full), or `-EOPNOTSUPP` (`IRQF_PERCPU`/`IRQF_ONESHOT`).
/// See module docs for the pinned contract.
///
/// # Safety (caller contract, per the header)
/// `handler` (when non-NULL) must be a valid handler for `irq`;
/// `dev_id` identifies the registrant and must stay live until
/// `free_irq`; `name` is copied, not retained.
#[unsafe(no_mangle)]
pub extern "C" fn request_irq(
    irq: u32,
    handler: Option<IrqHandler>,
    flags: usize,
    name: *const c_char,
    dev_id: *mut c_void,
) -> c_int {
    let Some(handler) = handler else {
        return -EINVAL;
    };
    if flags & (IRQF_PERCPU | IRQF_ONESHOT) != 0 {
        return -EOPNOTSUPP;
    }
    let name_copy = copy_name(name);
    {
        let mut registry = REGISTRY.lock();
        if registry.position(irq, dev_id).is_some() {
            return -EBUSY;
        }
        // A shared line needs IRQF_SHARED from every registrant on it;
        // a narrow match silently dropping the new handler is the
        // failure mode this guards (cf. AGENTS.md §0 corollary).
        let line_taken_unshared = registry.entries[..registry.len]
            .iter()
            .any(|e| e.irq == irq && !(e.flags & IRQF_SHARED != 0 && flags & IRQF_SHARED != 0));
        if line_taken_unshared {
            return -EBUSY;
        }
        if registry.len >= MAX_IRQ_HANDLERS {
            return -ENOMEM;
        }
        let idx = registry.len;
        registry.entries[idx] = IrqEntry {
            irq,
            handler: Some(handler),
            dev_id,
            flags,
            name: name_copy,
        };
        registry.len += 1;
    }
    // Handler registered: a virtio transport vector arms its MSI-X
    // delivery now (linuxkpi/virtio.rs on_irq_registered - the driver has
    // finished its device reset by this point, so the per-queue vector
    // writes survive). No-op for every non-virtio vector.
    super::virtio::on_irq_registered(irq);
    0
}

/// `void free_irq(unsigned int irq, void *dev_id)` (interrupt.h)
/// — deregister the handler registered with the same cookie.
/// The caller must have quiesced the device first (header
/// contract; the snapshot race in the module docs is why). A
/// non-matching pair panics (void return, no error channel).
///
/// # Safety (caller contract, per the header)
/// `(irq, dev_id)` must match a live registration whose device is
/// quiesced for the duration of the call.
#[unsafe(no_mangle)]
pub extern "C" fn free_irq(irq: u32, dev_id: *mut c_void) {
    let remaining_handlers = {
        let mut registry = REGISTRY.lock();
        match registry.position(irq, dev_id) {
            Some(idx) => registry.remove(idx),
            None => panic!(
                "linuxkpi: free_irq(irq={irq}, dev_id={dev_id:p}) has no matching \
                 request_irq registration (double free or wrong cookie?)"
            ),
        }
        // A shared line may still have other registrants: only the last
        // free may mask the transport's MSI-X entry.
        registry.entries[..registry.len].iter().any(|e| e.irq == irq)
    };
    // Handler gone: mask a virtio MSI-X entry so the device cannot deliver
    // to a vector with no registered handler (linuxkpi/virtio.rs
    // on_irq_freed). No-op for every non-virtio vector.
    super::virtio::on_irq_freed(irq, remaining_handlers);
}

/// Number of KPI IRQ handlers currently executing (any irq).
/// `synchronize_irq` waits for this to reach zero; a global count is a
/// safe over-approximation of the per-irq in-flight state (documented at
/// the function).
static IRQ_IN_FLIGHT: AtomicU32 = AtomicU32::new(0);

/// Dispatch `irq` to every registered handler (shared lines call
/// all of theirs, in registration order). Returns true iff at
/// least one handler ran and returned non-`IRQ_NONE`
/// (`IRQ_WAKE_THREAD` counts as handled — module docs).
///
/// Call with **no locks held**, from interrupt-gate context
/// (IF=0) with the kernel GS already swapped in — the generated
/// trampolines below are the intended callers and establish
/// exactly that. Handlers inherit that atomic context (module
/// docs for what they may do).
pub fn dispatch_irq(irq: u32) -> bool {
    // Snapshot under the lock, then call lock-free so a handler
    // may take any leaf lock (including, in principle, this one
    // via a nested dispatch on another CPU) without inverting
    // the order, and may sleep-free wake waiters like the
    // existing handlers do. The in-flight race this opens is
    // documented in the module docs.
    let mut snapshot = [None::<IrqHandler>; MAX_IRQ_HANDLERS];
    let mut devs = [core::ptr::null_mut::<c_void>(); MAX_IRQ_HANDLERS];
    let mut count = 0usize;
    {
        let registry = REGISTRY.lock();
        for entry in &registry.entries[..registry.len] {
            if entry.irq == irq {
                snapshot[count] = entry.handler;
                devs[count] = entry.dev_id;
                count += 1;
            }
        }
    }
    let mut handled = false;
    for (handler, dev_id) in snapshot[..count]
        .iter()
        .copied()
        .zip(devs[..count].iter().copied())
    {
        // `handler` was copied out of our own registry under the
        // lock above; request_irq stored a valid C handler per
        // its caller contract. Entries always carry Some (the
        // EMPTY sentinel is past `len` and never snapshotted).
        if let Some(h) = handler {
            IRQ_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
            let rc = h(irq as c_int, dev_id);
            IRQ_IN_FLIGHT.fetch_sub(1, Ordering::Release);
            if rc != IRQ_NONE {
                handled = true;
            }
        }
    }
    handled
}

/// `void synchronize_irq(unsigned int irq)` (interrupt.h) - wait until no
/// handler for `irq` is running, so the caller may safely tear the device
/// down afterwards.
///
/// DragOS model: the in-flight state is one global counter (not per irq),
/// so this waits for every KPI handler to finish - a safe
/// over-approximation, never a shorter wait than Linux's. Handlers run in
/// interrupt-gate context and complete without waiting on process
/// context, so the spin terminates as long as the caller does not hold a
/// lock a handler needs (Linux's own caller contract). Interrupts stay
/// enabled while spinning: disabling them here would not stop a handler
/// on another core, and parking needs a wait queue this layer does not
/// own.
#[unsafe(no_mangle)]
pub extern "C" fn synchronize_irq(_irq: u32) {
    while IRQ_IN_FLIGHT.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
}

macro_rules! kpi_irq_entry {
    ($name:ident, $vec:expr) => {
        /// Generic KPI trampoline for one reserved pool vector
        /// (see module docs for the matched xHCI pattern):
        /// conditional swapgs bracketing `dispatch_irq` + LAPIC
        /// EOI. EOI is sent even when no handler claimed the
        /// interrupt — a delivered LAPIC interrupt must always be
        /// acknowledged.
        extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame) {
            // DF=0 kernel invariant (see interrupts.rs handlers).
            crate::arch::x86_64::cpu::cld();
            let from_user = (stack_frame.code_segment & 3) == 3;
            if from_user {
                // SAFETY: x86-interrupt ABI does not swapgs
                // (AGENTS.md §4b); this balances the swapgs the
                // return to user below performs. Same asm as
                // interrupts.rs handlers.
                unsafe { crate::arch::x86_64::cpu::swapgs() };
            }
            dispatch_irq($vec);
            <crate::arch::Current as crate::arch::Arch>::irq_eoi($vec);
            if from_user {
                // SAFETY: mirror of the entry swapgs above; every
                // return path of this handler passes through here
                // exactly once (panicking paths halt, §4b).
                unsafe { crate::arch::x86_64::cpu::swapgs() };
            }
        }
    };
}

kpi_irq_entry!(kpi_irq_vec_50_handler, 0x50);
kpi_irq_entry!(kpi_irq_vec_51_handler, 0x51);
kpi_irq_entry!(kpi_irq_vec_52_handler, 0x52);
kpi_irq_entry!(kpi_irq_vec_53_handler, 0x53);
kpi_irq_entry!(kpi_irq_vec_54_handler, 0x54);
kpi_irq_entry!(kpi_irq_vec_55_handler, 0x55);
kpi_irq_entry!(kpi_irq_vec_56_handler, 0x56);
kpi_irq_entry!(kpi_irq_vec_57_handler, 0x57);

/// Install the KPI pool's trampolines into `idt` (the not-yet-loaded
/// table under construction in `interrupts.rs`'s `Lazy` initializer,
/// AGENTS.md §16.9: the IDT is global and loaded once, so hooks are
/// installed at build time, never reloaded per CPU). `cs` is the
/// kernel code selector the sibling entries use. Idempotent.
///
/// The parent wires this in with one line in the IDT initializer —
/// the verbatim patch is drafted in TRANSPORT.md (this module must
/// not edit `interrupts.rs` itself).
pub fn install_kpi_irq_hooks(idt: &mut Idt, cs: u16) {
    let hooks: [(u32, u64); KPI_IRQ_VECTOR_COUNT as usize] = [
        (0x50, kpi_irq_vec_50_handler as *const () as u64),
        (0x51, kpi_irq_vec_51_handler as *const () as u64),
        (0x52, kpi_irq_vec_52_handler as *const () as u64),
        (0x53, kpi_irq_vec_53_handler as *const () as u64),
        (0x54, kpi_irq_vec_54_handler as *const () as u64),
        (0x55, kpi_irq_vec_55_handler as *const () as u64),
        (0x56, kpi_irq_vec_56_handler as *const () as u64),
        (0x57, kpi_irq_vec_57_handler as *const () as u64),
    ];
    for (vector, handler) in hooks {
        idt.entries[vector as usize].set_handler(handler, cs);
    }
}
