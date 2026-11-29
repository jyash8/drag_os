//! Reusable kernel tracing.
//!
//! Replaces the ad-hoc diagnostic plumbing that accumulated across the kernel —
//! scattered `cfg!(feature = "dsp_verbose") { crate::dprintln!(...) }` sites,
//! subsystem-local `AtomicBool` flags, and hardcoded `pid == 12` print hacks —
//! with one category-based facility:
//!
//! * Categories are named [`TraceId`]s, each backed by a single runtime
//!   `AtomicBool`. Any subsystem can be traced without inventing its own flag
//!   type or macro.
//! * The [`trace!`] macro routes to the debugcon log ([`crate::dprintln!`]) —
//!   never COM1 (the harness-facing serial, invariant §0a) — and keeps the
//!   kernel's existing `[tag]` log convention.
//! * It is **zero-cost when disabled**: with the master trace features off it
//!   expands to nothing (so its arguments are never evaluated); at runtime a
//!   disabled category costs one relaxed atomic load and a false branch.
//!
//! Build-time gating (any feature enables tracing; none = zero cost):
//! * `trace` — the dedicated tracing feature.
//! * `dsp_verbose` — legacy verbose feature, kept so existing builds that pass
//!   `--features dsp_verbose` keep tracing without changes.

use core::sync::atomic::{AtomicBool, Ordering};

/// Named trace categories. Each maps 1:1 to an entry in [`TRACE_FLAGS`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub enum TraceId {
    /// Syscall dispatch path (poll/connect/futex/mmap/read/write).
    Syscall = 0,
    /// DRM/KMS and VirtIO-GPU path.
    Gpu = 1,
    /// Input devices (keyboard/mouse/USB HID).
    Input = 2,
    /// Networking.
    Net = 3,
    /// Scheduler / task switching.
    Sched = 4,
    /// Filesystem / VFS.
    Fs = 5,
    /// Memory management.
    Mm = 6,
    /// Kernel modules.
    Module = 7,
}

impl TraceId {
    /// Number of categories (also the size of [`TRACE_FLAGS`]).
    pub const COUNT: usize = 8;

    /// Lowercase tag used as the `[tag]` output prefix.
    pub const fn tag(self) -> &'static str {
        match self {
            TraceId::Syscall => "syscall",
            TraceId::Gpu => "gpu",
            TraceId::Input => "input",
            TraceId::Net => "net",
            TraceId::Sched => "sched",
            TraceId::Fs => "fs",
            TraceId::Mm => "mm",
            TraceId::Module => "module",
        }
    }
}

/// Runtime per-category enable flags. All default off.
static TRACE_FLAGS: [AtomicBool; TraceId::COUNT] =
    [const { AtomicBool::new(false) }; TraceId::COUNT];

/// Enable/disable a trace category at runtime.
pub fn set_trace(id: TraceId, on: bool) {
    TRACE_FLAGS[id as usize].store(on, Ordering::Relaxed);
}

/// Read a category's runtime enable flag.
///
/// `#[inline]` so the hot-path call collapses to a single relaxed atomic load.
#[inline]
pub fn trace_enabled(id: TraceId) -> bool {
    TRACE_FLAGS[id as usize].load(Ordering::Relaxed)
}

/// Emit `[tag] …` to the debugcon log when category `id` is enabled.
///
/// Zero-cost when the master trace features are off: the macro expands to an
/// empty block, so its arguments are never evaluated. When enabled, it is one
/// relaxed atomic load + a branch before the `dprintln!` is reached.
#[macro_export]
macro_rules! trace {
    ($id:expr, $($arg:tt)*) => {{
        #[cfg(any(feature = "trace", feature = "dsp_verbose"))]
        if $crate::trace::trace_enabled($id) {
            $crate::dprintln!("[{}] {}", $id.tag(), format_args!($($arg)*));
        }
        #[cfg(not(any(feature = "trace", feature = "dsp_verbose")))]
        {}
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_mapping_is_lowercase_and_stable() {
        assert_eq!(TraceId::Syscall.tag(), "syscall");
        assert_eq!(TraceId::Gpu.tag(), "gpu");
        assert_eq!(TraceId::Input.tag(), "input");
        assert_eq!(TraceId::Net.tag(), "net");
        assert_eq!(TraceId::Sched.tag(), "sched");
        assert_eq!(TraceId::Fs.tag(), "fs");
        assert_eq!(TraceId::Mm.tag(), "mm");
        assert_eq!(TraceId::Module.tag(), "module");
    }

    #[test]
    fn flags_are_independent_and_toggle() {
        // Start from a known state, toggle on/off, and always reset so tests
        // do not leak state into each other.
        set_trace(TraceId::Gpu, false);
        assert!(!trace_enabled(TraceId::Gpu));

        set_trace(TraceId::Gpu, true);
        assert!(trace_enabled(TraceId::Gpu));
        // An unrelated category stays off.
        assert!(!trace_enabled(TraceId::Syscall));

        set_trace(TraceId::Gpu, false);
        assert!(!trace_enabled(TraceId::Gpu));
    }

    #[test]
    fn trace_macro_compiles_with_arguments() {
        // Compile-time check: the macro must accept a category and format args
        // under both gate configurations (with the trace features off this
        // expands to the empty block; the call must still typecheck).
        crate::trace!(TraceId::Syscall, "hello {} {:#x}", 1, 0x1234u64);
        crate::trace!(TraceId::Gpu, "no-args");
    }
}
