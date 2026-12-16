//! DragOS LinuxKPI foundation (milestone M0) — clean-room shims.
//!
//! This crate is the first, deliberately small slice of the LinuxKPI
//! plan (`docs/superpowers/plans/2026-12-05-linuxkpi-structure.md`,
//! `...-support-list.md`, `...-drm-plan.md`). It follows the plan's
//! sequencing — KPI core first (this crate), then the virtio-net C
//! driver as the oracle (M1), simpledrm (M2), virtio-gpu in C (M3),
//! real NICs (M4/M5), and the larger GPUs (M6) — and its clean-room
//! rule: everything here is written from the *public* Linux kernel API
//! surface (function names, struct shapes drivers use, errno numbers).
//! No upstream kernel source text, and no other project's shim headers,
//! were copied into this crate or into `include/linux/`.
//!
//! # What is real, what is a hook, what is a stub
//!
//! - **Real:** the allocator pair ([`kmalloc`]/[`kfree`] and friends)
//!   over `alloc`. It retains the requested size in a prefix word so
//!   `kfree(ptr)` — which receives no size, exactly like Linux — can
//!   reconstruct the layout to deallocate.
//! - **Hook-declared (kernel side must define):** printing
//!   ([`log_str`]/[`log_at`]), spinlock/mutex operations, and delays
//!   forward to `extern "C"` hooks named `kpi_*` declared below. They
//!   are *declared, not defined*, here: until the kernel provides them,
//!   calling code fails at link time instead of silently pretending to
//!   succeed. That is intentional for a foundation slice.
//! - **Macros:** [`container_of!`], [`bug_on!`], [`warn_on!`], and the
//!   `pr_*`/`printk!` logging macros. `bug_on!` maps to `panic!`;
//!   `warn_on!` logs through the single print hook.
//!
//! # Kernel invariants this crate must respect when hooks land
//!
//! - AGENTS.md §1 lock ordering (total order) and its `mm_lock`
//!   corollary: a hook that can wait (real sleeping mutex, sleepable
//!   allocation) must never be called while holding a spinlock,
//!   `FRAME_ALLOCATOR`, or `process.lock()`.
//! - AGENTS.md §2: DragOS spinlocks are irqsave-style (IF masked while
//!   held, prior IF restored on drop), so the spinlock hooks map onto
//!   that primitive; there is no separate bottom-half concept.
//! - AGENTS.md §16.4: slab size classes top out at 2048 bytes, larger
//!   allocations take the fallback heap path — the allocator below sits
//!   on the same global allocator either way.
//!
//! # Current limitations (foundation slice, by design)
//!
//! - GFP flags are accepted and currently *ignored*: the DragOS global
//!   allocator never parks, so `GFP_KERNEL` is non-sleeping here — a
//!   documented divergence from Linux (support-list §1). The
//!   `GFP_ATOMIC` bit value below is an internal placeholder, **not**
//!   the Linux `___GFP_ATOMIC` bit; both are pinned (or the Linux
//!   values adopted) at integration, before any driver relies on them.
//! - Lock/memory layouts in `include/linux/*.h` are provisional and
//!   unpinned; static asserts binding the C and Rust layouts land with
//!   the kernel-side implementations (AGENTS.md §0 pin discipline).
//! - The crate is not yet a workspace member (see `Cargo.toml` TODO)
//!   and no kernel hook is defined yet, so nothing here is linked into
//!   the kernel image.

#![no_std]
#![allow(dead_code)] // foundation surface: entries are consumed as hooks land

extern crate alloc;

use alloc::alloc::Layout;
use alloc::string::String;
use core::ffi::{c_char, c_int};
use core::fmt;
use core::ptr;

// ---------------------------------------------------------------------------
// Errno values.
//
// These mirror `include/linux/errno.h` in this crate. The numbers are the
// stable Linux ABI (asm-generic values); keeping the Rust and C spellings
// in sync by hand is a foundation-stage shortcut — TODO(linuxkpi): pin
// them with a generate/check script at integration, the way
// `scripts/verify-drm-pins.sh` pins DRM ioctl numbers (AGENTS.md §0).
// ---------------------------------------------------------------------------

pub const EPERM: c_int = 1;
pub const ENOENT: c_int = 2;
pub const EINTR: c_int = 4;
pub const EIO: c_int = 5;
pub const ENOMEM: c_int = 12;
pub const EINVAL: c_int = 22;
/// Returned by future not-yet-implemented hooks' callers rather than
/// faking success — the foundation rule is "fail loudly (link error or
/// -ENOSYS), never pretend".
pub const ENOSYS: c_int = 38;
/// On Linux `ENOTSUP` and `EOPNOTSUPP` are the same number.
pub const EOPNOTSUPP: c_int = 95;
pub const ENOTSUP: c_int = EOPNOTSUPP;

// ---------------------------------------------------------------------------
// GFP flags (placeholder bits — see crate docs).
// ---------------------------------------------------------------------------

/// Mirrors `gfp_t` in `include/linux/types.h` / `slab.h`.
pub type GfpFlags = u32;

pub const GFP_KERNEL: GfpFlags = 0;
/// Internal placeholder bit. NOT the Linux `___GFP_ATOMIC` value;
/// TODO(linuxkpi): adopt the Linux bit (or pin this one) at integration
/// when the GFP_ATOMIC try-lock path exists (support-list §1).
pub const GFP_ATOMIC: GfpFlags = 1 << 0;

// ---------------------------------------------------------------------------
// Allocators.
//
// `kmalloc` returns memory aligned to `ALLOC_ALIGN` (16 bytes: at least
// the alignment of every scalar type on x86_64, and the smallest slab
// class in AGENTS.md §16.4). The allocation carries a one-word size
// prefix immediately before the returned pointer:
//
// ```text
// base ──► [ size: usize ][ ........ user region ........ ]
//                     ▲
//               returned ptr = base + SIZE_PREFIX
// ```
//
// `kfree` reads the prefix to reconstruct the layout. This only works
// for pointers from this kmalloc family — passing any other pointer to
// `kfree` is a caller contract violation (UB), the same contract Linux
// slab allocation imposes. `kfree(NULL)` is a no-op, as in Linux.
// ---------------------------------------------------------------------------

const ALLOC_ALIGN: usize = 16;
const SIZE_PREFIX: usize = ALLOC_ALIGN;

/// DMA address type, mirroring `dma_addr_t` in the C headers. On
/// DragOS (x86_64, no IOMMU) a DMA address is a physical address —
/// stated explicitly in the support list §8.
pub type DmaAddr = u64;

/// Shared allocator core. Returns null on allocation failure or size
/// overflow (the Linux `kmalloc` failure contract: callers check for
/// null and fail with `-ENOMEM`).
///
/// # Safety
/// Internal helper: the returned pointer (when non-null) is valid for
/// `size` bytes, is `ALLOC_ALIGN`-aligned, has its size stored in the
/// prefix word at `ptr - SIZE_PREFIX`, and must be released exactly
/// once via [`kfree`] (or [`kvfree`]).
unsafe fn alloc_block(size: usize, zero: bool) -> *mut u8 {
    let Some(total) = size.checked_add(SIZE_PREFIX) else {
        return ptr::null_mut();
    };
    let layout = match Layout::from_size_align(total, ALLOC_ALIGN) {
        Ok(layout) => layout,
        Err(_) => return ptr::null_mut(),
    };
    // SAFETY: `layout` was constructed above from checked arithmetic
    // with a power-of-two alignment, so it is a valid layout.
    let base = unsafe { alloc::alloc::alloc(layout) };
    if base.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `base` is valid for `total` bytes and `ALLOC_ALIGN`-aligned
    // (hence aligned for `usize`), so writing the size prefix and the
    // zero-fill of the `size`-byte user region are both in bounds.
    unsafe {
        (base as *mut usize).write(size);
        let user = base.add(SIZE_PREFIX);
        if zero {
            ptr::write_bytes(user, 0, size);
        }
        user
    }
}

/// Linux-shaped `kmalloc`: allocate `size` bytes, alignment and flags
/// per the crate docs (flags currently ignored — see limitations).
///
/// # Safety
/// The returned pointer (when non-null) must be released exactly once
/// with [`kfree`]/[`kvfree`] and must not be used after release.
#[no_mangle]
pub extern "C" fn kmalloc(size: usize, _flags: GfpFlags) -> *mut u8 {
    // SAFETY: delegating to `alloc_block`, whose contract this wrapper
    // documents and forwards unchanged.
    unsafe { alloc_block(size, false) }
}

/// Linux-shaped `kzalloc`: like [`kmalloc`], zero-filled.
#[no_mangle]
pub extern "C" fn kzalloc(size: usize, _flags: GfpFlags) -> *mut u8 {
    // SAFETY: see `kmalloc`.
    unsafe { alloc_block(size, true) }
}

/// Linux-shaped `kcalloc` (slab.h): allocate `n * size` bytes,
/// zero-filled, with overflow checking. Returns NULL on product
/// overflow or allocation failure; callers fail with `-ENOMEM`.
/// A zero product delegates to the zero-size allocation `kzalloc(0)`
/// makes (non-NULL, prefix-carrying, freed by `kfree`) — pinned
/// crate-family behaviour for consistency with `kmalloc(0)`, not
/// Linux's `ZERO_SIZE_PTR` sentinel. `flags` ignored (crate docs:
/// the global allocator never parks).
///
/// # Safety
/// Same pairing contract as [`kmalloc`]: release exactly once with
/// [`kfree`]/[`kvfree`]; never use after release.
#[no_mangle]
pub extern "C" fn kcalloc(n: usize, size: usize, _flags: GfpFlags) -> *mut u8 {
    let Some(total) = n.checked_mul(size) else {
        return ptr::null_mut();
    };
    // SAFETY: delegating to `alloc_block`, whose contract this wrapper
    // documents and forwards unchanged. `alloc_block` re-checks
    // `total + SIZE_PREFIX` and the layout, so a product that fits
    // `usize` but not the prefixed allocation still returns NULL.
    unsafe { alloc_block(total, true) }
}

/// Linux-shaped `kmalloc_array` (slab.h): allocate `n * size` bytes
/// with overflow checking (NULL on overflow/failure). Zero-filled
/// here — a deliberate, documented superset of upstream Linux, where
/// `kmalloc_array` leaves contents uninitialised: zeroing cannot
/// break a caller that initialises every element, and both array
/// allocators then share one pinned contract (matching slab.h's
/// `kcalloc` wording). Same zero-product rule as [`kcalloc`].
///
/// # Safety
/// Same pairing contract as [`kmalloc`] (see [`kcalloc`]).
#[no_mangle]
pub extern "C" fn kmalloc_array(n: usize, size: usize, _flags: GfpFlags) -> *mut u8 {
    let Some(total) = n.checked_mul(size) else {
        return ptr::null_mut();
    };
    // SAFETY: see `kcalloc`.
    unsafe { alloc_block(total, true) }
}

/// Task-spelling alias of [`kzalloc`] (the Linux name in the C headers
/// is `kzalloc`; both spellings are provided so early callers using
/// either name link).
#[no_mangle]
pub extern "C" fn kzmalloc(size: usize, flags: GfpFlags) -> *mut u8 {
    kzalloc(size, flags)
}

/// Linux-shaped `kvzalloc`: zero-filled allocation that may fall back
/// to non-contiguous storage in real Linux. In this foundation the
/// global allocator already serves large blocks, so it is the same
/// allocation as [`kzalloc`] with the same [`kfree`] pairing contract
/// (in Linux `kvzalloc` pairs with `kvfree`, provided below).
#[no_mangle]
pub extern "C" fn kvzalloc(size: usize, _flags: GfpFlags) -> *mut u8 {
    // SAFETY: see `kmalloc`.
    unsafe { alloc_block(size, true) }
}

/// Free a pointer from the [`kmalloc`] family. Null is a no-op.
///
/// # Safety
/// `ptr` must be null or a pointer returned by [`kmalloc`],
/// [`kzalloc`], [`kzmalloc`], or [`kvzalloc`] that has not already been
/// freed. Any other pointer is undefined behaviour.
#[no_mangle]
pub extern "C" fn kfree(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: per the caller contract above, `ptr - SIZE_PREFIX` is the
    // allocation base and the prefix holds the user size used at
    // allocation time, so the reconstructed layout matches the original.
    unsafe {
        let base = ptr.sub(SIZE_PREFIX);
        let size = (base as *const usize).read();
        let total = size
            .checked_add(SIZE_PREFIX)
            .expect("kpi kfree: size prefix overflow (foreign pointer?)");
        let layout = Layout::from_size_align(total, ALLOC_ALIGN)
            .expect("kpi kfree: corrupt size prefix (foreign pointer?)");
        alloc::alloc::dealloc(base, layout);
    }
}

/// Pairing free for [`kvzalloc`]; identical allocation family, so it
/// forwards to [`kfree`].
///
/// # Safety
/// Same contract as [`kfree`].
#[no_mangle]
pub extern "C" fn kvfree(ptr: *mut u8) {
    kfree(ptr)
}

/// Linux-shaped `kmemdup` (slab.h): copy `len` bytes from `src` into a
/// fresh [`kmalloc`] block. Returns NULL on allocation failure, or when
/// `src` is NULL with `len > 0`. A zero-length duplicate returns the
/// same non-NULL zero-size block `kmalloc(0)` makes (crate-family rule,
/// see [`kcalloc`]) and never reads `src`.
///
/// # Safety
/// When non-NULL, `src` must be valid for `len` bytes for the duration
/// of the call. Release the result with [`kfree`]/[`kvfree`].
#[no_mangle]
pub extern "C" fn kmemdup(src: *const u8, len: usize, flags: GfpFlags) -> *mut u8 {
    if len == 0 {
        return kmalloc(0, flags);
    }
    if src.is_null() {
        return ptr::null_mut();
    }
    let dst = kmalloc(len, flags);
    if !dst.is_null() {
        // SAFETY: per the caller contract, `src` is valid for `len`
        // bytes; `dst` is a fresh `len`-byte allocation, so the regions
        // cannot overlap.
        unsafe { ptr::copy_nonoverlapping(src, dst, len) };
    }
    dst
}

/// Linux-shaped `kstrdup` (slab.h): duplicate the NUL-terminated string
/// `s` (including its terminator) into a fresh [`kmalloc`] block.
/// Returns NULL for a NULL `s` or allocation failure.
///
/// # Safety
/// `s` must be NULL or a valid NUL-terminated string for the call.
/// Release the result with [`kfree`]/[`kvfree`].
#[no_mangle]
pub extern "C" fn kstrdup(s: *const c_char, flags: GfpFlags) -> *mut c_char {
    if s.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: per the caller contract, `s` is NUL-terminated.
    let bytes = unsafe { core::ffi::CStr::from_ptr(s) }.to_bytes_with_nul();
    let dst = kmalloc(bytes.len(), flags) as *mut c_char;
    if !dst.is_null() {
        // SAFETY: `dst` is `bytes.len()` bytes and the source string is
        // valid for that length; the regions cannot overlap.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, dst, bytes.len()) };
    }
    dst
}

/// Linux-shaped `kstrndup` (slab.h): duplicate at most `max` bytes of
/// `s`, stopping early at its NUL, and always NUL-terminate the result.
/// Returns NULL for a NULL `s`, allocation failure, or `max == usize::MAX`
/// with no terminator (the size arithmetic would overflow).
///
/// # Safety
/// `s` must be NULL or valid for `max` bytes (a shorter NUL-terminated
/// string is fine: reading stops at the NUL). Release the result with
/// [`kfree`]/[`kvfree`].
#[no_mangle]
pub extern "C" fn kstrndup(s: *const c_char, max: usize, flags: GfpFlags) -> *mut c_char {
    if s.is_null() {
        return ptr::null_mut();
    }
    let mut len = 0usize;
    while len < max {
        // SAFETY: per the caller contract, `s` is readable for up to
        // `max` bytes or NUL-terminated earlier; `len < max` bounds the
        // read.
        if unsafe { (s as *const u8).add(len).read() } == 0 {
            break;
        }
        len += 1;
    }
    let Some(total) = len.checked_add(1) else {
        return ptr::null_mut();
    };
    let dst = kmalloc(total, flags) as *mut c_char;
    if !dst.is_null() {
        // SAFETY: the `len` bytes were validated just above and the
        // terminating NUL fits the `len + 1` allocation; the regions
        // cannot overlap.
        unsafe {
            ptr::copy_nonoverlapping(s, dst, len);
            dst.add(len).write(0);
        }
    }
    dst
}

// ---------------------------------------------------------------------------
// Printing: one kernel-provided hook, everything forwards to it.
// ---------------------------------------------------------------------------

/// Kernel log levels, mirroring the `KERN_*` values in
/// `include/linux/kernel.h`.
pub const LOG_EMERG: c_int = 0;
pub const LOG_ALERT: c_int = 1;
pub const LOG_CRIT: c_int = 2;
pub const LOG_ERR: c_int = 3;
pub const LOG_WARNING: c_int = 4;
pub const LOG_NOTICE: c_int = 5;
pub const LOG_INFO: c_int = 6;
pub const LOG_DEBUG: c_int = 7;

extern "C" {
    /// The single print hook. *Declared, not defined*: the kernel side
    /// provides it at integration (mapping onto the serial/debugcon log
    /// path, respecting the AGENTS.md §0a sink rules). Contract:
    /// `text[..len]` is read during the call only and not retained.
    fn kpi_print(level: c_int, text: *const u8, len: usize);
}

/// Forward a ready-made string to the kernel print hook. No allocation.
///
/// TODO(linuxkpi): the kernel implementation must be safe to call from
/// IRQ/spinlock context (try-lock-and-drop on the console lock,
/// support-list §10) — that property belongs to the hook, not here.
pub fn log_str(level: c_int, text: &str) {
    // SAFETY: `text` is a valid `&str` for the duration of the call and
    // `text.as_ptr()`/`text.len()` describe exactly its bytes, matching
    // the hook contract declared above.
    unsafe {
        kpi_print(level, text.as_ptr(), text.len());
    }
}

/// Format and forward to the kernel print hook.
///
/// TODO(linuxkpi): this allocates (`alloc::format!`). An allocating
/// print path is acceptable for the foundation but must not be the final
/// shape for IRQ-context logging; the buffered, allocation-free path
/// lands with the kernel-side hook implementation.
pub fn log_at(level: c_int, args: fmt::Arguments<'_>) {
    let msg: String = alloc::format!("{}", args);
    log_str(level, &msg);
}

/// `printk`-style macro: formatted message at info level, forwarded to
/// the single [`kpi_print`] hook via [`log_at`].
#[macro_export]
macro_rules! printk {
    ($($arg:tt)*) => {
        $crate::log_at($crate::LOG_INFO, format_args!($($arg)*))
    };
}

/// `pr_info(fmt, ...)` equivalent.
#[macro_export]
macro_rules! pr_info {
    ($($arg:tt)*) => {
        $crate::log_at($crate::LOG_INFO, format_args!($($arg)*))
    };
}

/// `pr_err(fmt, ...)` equivalent.
#[macro_export]
macro_rules! pr_err {
    ($($arg:tt)*) => {
        $crate::log_at($crate::LOG_ERR, format_args!($($arg)*))
    };
}

/// `pr_warn(fmt, ...)` equivalent.
#[macro_export]
macro_rules! pr_warn {
    ($($arg:tt)*) => {
        $crate::log_at($crate::LOG_WARNING, format_args!($($arg)*))
    };
}

// ---------------------------------------------------------------------------
// Spinlocks and mutexes: opaque types + kernel-provided hooks.
//
// The layouts mirror the placeholder structs in
// `include/linux/spinlock.h` / `mutex.h` (a single `u32` state word).
// TODO(linuxkpi): pin both layouts with static asserts when the kernel
// implementations land; until then they are provisional by design.
//
// Lock-ordering note (AGENTS.md §1): every KPI lock must be assigned a
// class in the established total order when its hook is implemented,
// and the sleeping mutex must assert sleepable context (never called
// under a spinlock / in IRQ context) — support-list §2.
// ---------------------------------------------------------------------------

extern "C" {
    // Kernel-provided (declared here, defined kernel-side at integration).
    fn kpi_spin_lock(lock: *mut KpiSpinLock);
    fn kpi_spin_unlock(lock: *mut KpiSpinLock);
    fn kpi_spin_lock_irqsave(lock: *mut KpiSpinLock) -> usize;
    fn kpi_spin_unlock_irqrestore(lock: *mut KpiSpinLock, flags: usize);
    fn kpi_spin_trylock(lock: *mut KpiSpinLock) -> c_int;

    fn kpi_mutex_init(mutex: *mut KpiMutex);
    fn kpi_mutex_lock(mutex: *mut KpiMutex);
    fn kpi_mutex_unlock(mutex: *mut KpiMutex);
    fn kpi_mutex_trylock(mutex: *mut KpiMutex) -> c_int;
}

/// Opaque KPI spinlock. `state` is a placeholder word owned by the
/// kernel-side implementation once the hook exists.
#[repr(C)]
pub struct KpiSpinLock {
    state: u32,
}

impl KpiSpinLock {
    /// Zero-initialised lock (the unlocked state, matching the
    /// `DEFINE_SPINLOCK` convention in the C header).
    pub const fn new() -> Self {
        Self { state: 0 }
    }

    /// Acquire the lock via the kernel hook.
    ///
    /// # Safety
    /// The caller must guarantee the lock is initialised, uniquely
    /// owned as a lock object (no aliasing mutable references), and
    /// released with a matching [`unlock`](Self::unlock). While held,
    /// the caller must not sleep (AGENTS.md §1 corollary).
    pub unsafe fn lock(&self) {
        // SAFETY: forwarded from the caller contract above; the hook
        // takes a mutable pointer to the lock word it owns.
        unsafe {
            kpi_spin_lock(self as *const Self as *mut Self);
        }
    }

    /// Release the lock. See [`lock`](Self::lock) for the contract.
    ///
    /// # Safety
    /// The caller must currently hold the lock via [`lock`](Self::lock)
    /// (or the irqsave variant) on this CPU/context.
    pub unsafe fn unlock(&self) {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_spin_unlock(self as *const Self as *mut Self);
        }
    }

    /// Acquire with interrupt-state save (Linux `spin_lock_irqsave`).
    /// Returns the opaque flags word for [`unlock_irqrestore`].
    ///
    /// # Safety
    /// Same contract as [`lock`](Self::lock).
    pub unsafe fn lock_irqsave(&self) -> usize {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_spin_lock_irqsave(self as *const Self as *mut Self)
        }
    }

    /// Release an irqsave acquisition with its saved flags.
    ///
    /// # Safety
    /// The caller must hold the lock acquired by [`lock_irqsave`] and
    /// pass back the exact flags value it returned, on the same CPU.
    pub unsafe fn unlock_irqrestore(&self, flags: usize) {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_spin_unlock_irqrestore(self as *const Self as *mut Self, flags);
        }
    }

    /// Try to acquire without waiting. Returns `true` if acquired.
    ///
    /// # Safety
    /// Same contract as [`lock`](Self::lock), plus: when `true` is
    /// returned the caller holds the lock and must release it.
    pub unsafe fn try_lock(&self) -> bool {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_spin_trylock(self as *const Self as *mut Self) != 0
        }
    }
}

/// Opaque KPI mutex (sleeping lock in Linux). The kernel-side hook is
/// declared, not defined, in this foundation slice; a real Linux `mutex`
/// parks on a wait queue and must assert sleepable context (support-list
/// §2) — that semantics lands with the hook implementation, not here.
#[repr(C)]
pub struct KpiMutex {
    locked: u32,
}

impl KpiMutex {
    /// Zero-initialised (unlocked) mutex.
    pub const fn new() -> Self {
        Self { locked: 0 }
    }

    /// Initialise via the kernel hook.
    ///
    /// # Safety
    /// The caller must have exclusive access to the mutex memory and
    /// must initialise before any lock/unlock use.
    pub unsafe fn init(&self) {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_mutex_init(self as *const Self as *mut Self);
        }
    }

    /// Acquire (may block once the kernel hook provides real sleeping
    /// semantics).
    ///
    /// # Safety
    /// The caller must guarantee an initialised lock and a sleepable
    /// context: never in IRQ handler context, and never while holding
    /// any spinlock (AGENTS.md §1 corollary). Must be paired with
    /// [`unlock`](Self::unlock).
    pub unsafe fn lock(&self) {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_mutex_lock(self as *const Self as *mut Self);
        }
    }

    /// Release the mutex.
    ///
    /// # Safety
    /// The caller must currently hold the mutex.
    pub unsafe fn unlock(&self) {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_mutex_unlock(self as *const Self as *mut Self);
        }
    }

    /// Try to acquire without blocking. Returns `true` if acquired.
    /// (A real Linux `mutex_trylock` returns 0 when contended instead
    /// of parking — the hook must preserve that.)
    ///
    /// # Safety
    /// Same contract as [`lock`](Self::lock); when `true` is returned
    /// the caller holds the mutex and must release it.
    pub unsafe fn try_lock(&self) -> bool {
        // SAFETY: forwarded from the caller contract above.
        unsafe {
            kpi_mutex_trylock(self as *const Self as *mut Self) != 0
        }
    }
}

// ---------------------------------------------------------------------------
// Layout pins (Batch 2).
//
// `KpiSpinLock`/`KpiMutex` mirror the single-`unsigned int` structs
// in `include/linux/spinlock.h`/`mutex.h`; `DmaAddr` mirrors
// `dma_addr_t` (`types.h`, `u64`) and `GfpFlags` mirrors `gfp_t`
// (`types.h`, `u32`). These asserts pin the Rust side of each pair
// and agree exactly with the kernel-side mirror asserts in
// `crates/kernel/src/linuxkpi/hooks.rs` (size/align/offset = 4/4/0
// for both locks). The C-side `_Static_assert`s land at integration
// (AGENTS.md §0 pin discipline); until then a C layout change here
// would not be caught by this block alone. No Rust mirrors exist
// yet for `list_head`/`wait_queue_head_t` or the Batch 2 header
// types, so none are pinned here (see `README.md`, Batch 2).
// ---------------------------------------------------------------------------

const _: () = {
    assert!(core::mem::size_of::<KpiSpinLock>() == 4);
    assert!(core::mem::align_of::<KpiSpinLock>() == 4);
    assert!(core::mem::offset_of!(KpiSpinLock, state) == 0);
    assert!(core::mem::size_of::<KpiMutex>() == 4);
    assert!(core::mem::align_of::<KpiMutex>() == 4);
    assert!(core::mem::offset_of!(KpiMutex, locked) == 0);
    assert!(core::mem::size_of::<DmaAddr>() == 8);
    assert!(core::mem::align_of::<DmaAddr>() == 8);
    assert!(core::mem::size_of::<GfpFlags>() == 4);
    assert!(core::mem::align_of::<GfpFlags>() == 4);
};

// ---------------------------------------------------------------------------
// Delays: hook declarations only.
// ---------------------------------------------------------------------------

extern "C" {
    // Kernel-provided delays (declared here, defined kernel-side).
    // TODO(linuxkpi): calibrate from the clocksource/vDSO counter, not
    // AGENTS.md §7's `calibrate_lapic` stub (support-list §10).
    fn kpi_udelay(us: u32);
    fn kpi_mdelay(ms: u32);
}

/// Busy-wait `us` microseconds via the kernel delay hook.
pub fn udelay(us: u32) {
    // SAFETY: the hook contract accepts any `u32` microsecond count;
    // the kernel side owns calibration and any context checks.
    unsafe {
        kpi_udelay(us);
    }
}

/// Busy-wait `ms` milliseconds via the kernel delay hook.
pub fn mdelay(ms: u32) {
    // SAFETY: the hook contract accepts any `u32` millisecond count;
    // the kernel side owns calibration and any context checks.
    unsafe {
        kpi_mdelay(ms);
    }
}

// ---------------------------------------------------------------------------
// container_of / BUG_ON / WARN_ON.
// ---------------------------------------------------------------------------

/// `container_of(ptr, type, member)`: recover the enclosing struct from
/// a pointer to its `member` field (Linux `container_of`, public API).
///
/// The caller contract is the same as in C: `$ptr` must point at the
/// `$member` field of a live `$ty` (or be derived from one). The
/// returned pointer must not outlive the enclosing value.
#[macro_export]
macro_rules! container_of {
    ($ptr:expr, $ty:ty, $member:ident) => {{
        let __kpi_ptr = $ptr as *const u8;
        // SAFETY: per the macro contract above, `$ptr` addresses the
        // `$member` field of a live `$ty`, so subtracting the field
        // offset yields a valid pointer to the enclosing struct.
        unsafe {
            __kpi_ptr.sub(core::mem::offset_of!($ty, $member)) as *const $ty
        }
    }};
}

/// Log a `WARN_ON` hit through the print hook. Used by [`warn_on!`].
pub fn kpi_warn_at(file: &str, line: u32, expr: &str) {
    let msg: String = alloc::format!("WARN_ON({}) at {}:{}", expr, file, line);
    log_str(LOG_WARNING, &msg);
}

/// `WARN_ON(cond)`: evaluate `cond` once; if true, log and return
/// `true`, otherwise return `false` (Linux `WARN_ON` semantics).
#[macro_export]
macro_rules! warn_on {
    ($cond:expr) => {{
        let __kpi_cond = $cond;
        if __kpi_cond {
            $crate::kpi_warn_at(file!(), line!(), stringify!($cond));
        }
        __kpi_cond
    }};
}

/// `BUG_ON(cond)`: if `cond` is true, panic (the kernel panic/abort
/// path). The condition is evaluated exactly once.
#[macro_export]
macro_rules! bug_on {
    ($cond:expr) => {{
        if $cond {
            panic!(
                "BUG_ON({}) at {}:{}",
                stringify!($cond),
                file!(),
                line!()
            );
        }
    }};
}
