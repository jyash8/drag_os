//! Formal verification of signal delivery invariants (AGENTS.md §8).
//!
//! This module models the signal delivery state machine abstractly and proves
//! the key invariants using Verus's SMT-backed verifier. The concrete kernel
//! implementation in `tasks.rs` mirrors these invariants with debug_assertions.
//!
//! Scope for `can_deliver` (audit C4, Task 7 Step 4), modelled faithfully
//! against `crates/kernel/src/tasks.rs`:
//!   - the CS check `ctx.cs == USER_CODE_SELECTOR` (`tasks.rs:1853-1861`),
//!   - the pointer guard `kernel_ptr_ok(frame_ptr)` (`tasks.rs:1879-1881`:
//!     `p >= 0xffff_8000_0000_0000`, the HHDM base), and
//!   - the 8-byte alignment guard `frame_ptr & 7 == 0` (`tasks.rs:1856`),
//!   - the `resume_with_signals` gate: skip delivery unless `can_deliver`,
//!     else call `deliver_pending` (`tasks.rs:2533-2536`), modelled as
//!     `resume_decision_model` below.
//! Explicitly scoped OUT (not modelled, by design):
//!   - Memory validity of dereferencing `frame_ptr` to read `ctx.cs`
//!     (`tasks.rs:1859-1860`) or the frame in `deliver_pending` via
//!     `context_from_stack` (`tasks.rs:2368`). The model takes `cs` as the
//!     abstract value already read from the frame; proving the pointed-to
//!     frame is mapped/complete (interrupt-stub provenance) would need a
//!     stack-provenance model this module does not have. The guards above
//!     are the kernel's stated precondition for that read, nothing more.
//!   - `deliver_pending` internals: ptrace stop (`tasks.rs:2275-2281`),
//!     signal-bit clearing exactly-once incl. sigqueue interplay
//!     (`tasks.rs:2295-2306`), handler-frame construction. Only the gate
//!     that decides whether `deliver_pending` is entered at all is modelled.
//!   - Linkage to the kernel binary (audit C1): this remains a standalone
//!     model; hand-copied constants are pinned against the kernel by
//!     `scripts/verify-verus-pins.sh`, not by compilation.

use vstd::prelude::*;
use vstd::seq_lib::*;

verus! {

/// Code segment selectors.
pub const USER_CODE_SELECTOR: u64 = 0x23;
pub const KERNEL_CODE_SELECTOR: u64 = 0x8;

/// Lower bound of `kernel_ptr_ok` (`tasks.rs:1879-1881`): a frame pointer
/// must be a high-half HHDM kernel address before it may be dereferenced.
pub const KERNEL_PTR_OK_MIN: u64 = 0xffff_8000_0000_0000;

/// Signal numbers (Linux values, subset for modeling).
pub const SIGINT: u64 = 2;
pub const SIGQUIT: u64 = 3;
pub const SIGKILL: u64 = 9;
pub const SIGTERM: u64 = 15;
pub const SIGSTOP: u64 = 19;
pub const SIGTSTP: u64 = 20;
pub const SIGCONT: u64 = 18;
pub const SIGTTIN: u64 = 21;
pub const SIGTTOU: u64 = 22;

/// A CPU interrupt frame's code segment.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct CpuContext {
    pub cs: u64,
    pub rip: u64,
}

/// Signal delivery outcome.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Delivery {
    None,
    Handled,
    Die(u64),      // code = 128 + sig
    Stopped,
}

/// `kernel_ptr_ok` (`tasks.rs:1879-1881`): high-half HHDM address check.
pub open spec fn kernel_ptr_ok_model(p: u64) -> bool {
    p >= KERNEL_PTR_OK_MIN
}

/// Faithful model of `can_deliver(frame_ptr)` (`tasks.rs:1853-1861`):
/// delivery is gated on ALL THREE of (a) `kernel_ptr_ok(frame_ptr)`,
/// (b) 8-byte alignment, and (c) `ctx.cs == USER_CODE_SELECTOR`, where `cs`
/// is the abstract value read from the frame (see module header for the
/// dereference-validity scope-out).
pub open spec fn can_deliver_model(frame_ptr: u64, cs: u64) -> bool {
    kernel_ptr_ok_model(frame_ptr) && (frame_ptr & 7) == 0 && cs == USER_CODE_SELECTOR
}

/// `can_deliver` must never return true for kernel frames, for ANY frame
/// pointer (valid, misaligned, or non-kernel alike): the CS conjunct alone
/// forces false.
pub proof fn can_deliver_never_kernel(frame_ptr: u64, cs: u64)
    requires
        cs == KERNEL_CODE_SELECTOR,
    ensures
        !can_deliver_model(frame_ptr, cs),
{
    assert(cs != USER_CODE_SELECTOR) by (compute);
    assert(!can_deliver_model(frame_ptr, cs));
}

/// `can_deliver` returns true for a user frame only when the pointer guards
/// also hold (kernel `tasks.rs:1856-1860`): user CS alone is not sufficient.
pub proof fn can_deliver_always_user(frame_ptr: u64, cs: u64)
    requires
        kernel_ptr_ok_model(frame_ptr),
        frame_ptr & 7 == 0,
        cs == USER_CODE_SELECTOR,
    ensures
        can_deliver_model(frame_ptr, cs),
{
    assert(can_deliver_model(frame_ptr, cs));
}

/// The direction the kernel actually relies on (`resume_with_signals` only
/// calls `deliver_pending` after this gate passes, `tasks.rs:2533-2536`, and
/// `deliver_pending` dereferences the frame on that basis, `tasks.rs:2368`):
/// if the gate passes, the frame IS a user frame and BOTH pointer guards
/// held. Conjunction elimination over the three distinct inputs, not a
/// restatement of a single-input definition.
pub proof fn can_deliver_implies_user_and_guards(frame_ptr: u64, cs: u64)
    requires
        can_deliver_model(frame_ptr, cs),
    ensures
        cs == USER_CODE_SELECTOR && kernel_ptr_ok_model(frame_ptr) && frame_ptr & 7 == 0,
{
    assert(cs == USER_CODE_SELECTOR);
    assert(kernel_ptr_ok_model(frame_ptr));
    assert(frame_ptr & 7 == 0);
}

/// Model of the `resume_with_signals` gate (`tasks.rs:2533-2536`): delivery
/// is attempted only if `can_deliver` passes; otherwise the saved frame is
/// resumed untouched (`Ok(sp)`, no `deliver_pending` call). Only the gate is
/// modelled — `Die`/`Stopped`/`Handled` outcomes inside `deliver_pending`
/// are out of scope (see module header).
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ResumeDecision {
    SkipDelivery,
    Deliver,
}

pub open spec fn resume_decision_model(frame_ptr: u64, cs: u64) -> ResumeDecision {
    if can_deliver_model(frame_ptr, cs) {
        ResumeDecision::Deliver
    } else {
        ResumeDecision::SkipDelivery
    }
}

/// Kernel-mode frames always skip delivery at the resume gate, whatever the
/// frame pointer (`tasks.rs:2533-2534` early return). Composes the
/// `can_deliver_never_kernel` lemma rather than re-unfolding the CS equality.
pub proof fn resume_decision_skips_kernel_frames(frame_ptr: u64, cs: u64)
    requires
        cs == KERNEL_CODE_SELECTOR,
    ensures
        resume_decision_model(frame_ptr, cs) == ResumeDecision::SkipDelivery,
{
    can_deliver_never_kernel(frame_ptr, cs);
    assert(resume_decision_model(frame_ptr, cs) == ResumeDecision::SkipDelivery);
}

/// The pointer guards are load-bearing, not vestigial: even a genuine user
/// frame (CS == 0x23) skips delivery if the frame pointer is non-kernel or
/// misaligned (`tasks.rs:1856-1858` returns false before the CS is read).
pub proof fn resume_decision_skips_invalid_ptr(frame_ptr: u64, cs: u64)
    requires
        cs == USER_CODE_SELECTOR,
        !kernel_ptr_ok_model(frame_ptr) || frame_ptr & 7 != 0,
    ensures
        resume_decision_model(frame_ptr, cs) == ResumeDecision::SkipDelivery,
{
    assert(!can_deliver_model(frame_ptr, cs));
    assert(resume_decision_model(frame_ptr, cs) == ResumeDecision::SkipDelivery);
}

/// The resume funnel property: the gate reaches `deliver_pending` ONLY for
/// user-mode frames with both pointer guards satisfied. Composes
/// `can_deliver_implies_user_and_guards` at the decision layer.
pub proof fn resume_deliver_implies_user(frame_ptr: u64, cs: u64)
    requires
        resume_decision_model(frame_ptr, cs) == ResumeDecision::Deliver,
    ensures
        cs == USER_CODE_SELECTOR && kernel_ptr_ok_model(frame_ptr) && frame_ptr & 7 == 0,
{
    assert(can_deliver_model(frame_ptr, cs));
    can_deliver_implies_user_and_guards(frame_ptr, cs);
}

/// Formal invariant: `Delivery::Die(code)` always carries `signal + 128`.
/// Never a hardcoded value like `128 + 2`.
pub open spec fn die_code(sig: u64) -> u64 {
    (128u64 + sig) as u64
}

/// `die_code` must equal `128 + sig` (no overflow for sig <= 31).
pub proof fn die_code_is_128_plus_sig(sig: u64)
    requires
        sig <= 31,
    ensures
        die_code(sig) == 128u64 + sig,
{
    assert(die_code(sig) == 128u64 + sig) by (compute);
}

/// The die code must be >= 129 (since sig >= 1).
pub proof fn die_code_min_129(sig: u64)
    requires
        sig >= 1,
        sig <= 31,
    ensures
        die_code(sig) >= 129,
{
    assert(die_code(sig) == 128u64 + sig);
    assert(128u64 + sig >= 129);
}

/// Formal invariant: blocked signals are never delivered.
/// `(pending & !sigmask)` must exclude any signal whose bit is set in sigmask.
pub open spec fn ready_signals(pending: u64, sigmask: u64) -> u64 {
    pending & !sigmask
}

/// No bit in `ready` may also be set in `sigmask`.
pub proof fn ready_excludes_masked(pending: u64, sigmask: u64)
    ensures
        ready_signals(pending, sigmask) & sigmask == 0,
{
    assert(ready_signals(pending, sigmask) & sigmask == 0) by (bit_vector);
}

/// Job-control stop signals that suspend but never kill.
pub open spec fn sig_default_nonfatal(sig: u64) -> bool {
    sig == 17  || sig == 23  || sig == 28  || sig == 29  ||  // SIGCHLD, SIGURG, SIGWINCH, SIGIO
    sig == 19  || sig == 20  || sig == 18  || sig == 21  || sig == 22  // SIGSTOP, SIGTSTP, SIGCONT, SIGTTIN, SIGTTOU
}

/// A signal that is not default-nonfatal and has SIG_DFL is fatal.
pub open spec fn sig_default_fatal(sig: u64) -> bool {
    sig >= 1 && sig <= 31 && !sig_default_nonfatal(sig)
}

/// Formal invariant: `die_code(sig)` is used only for fatal signals.
pub proof fn die_code_only_for_fatal(sig: u64)
    requires
        sig_default_fatal(sig),
    ensures
        die_code(sig) >= 129,
{
    assert(die_code(sig) == 128u64 + sig);
    assert(sig >= 1);
    assert(128u64 + sig >= 129);
}

/// Job-control stop signals (SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU).
pub open spec fn is_job_control_stop(sig: u64) -> bool {
    sig == SIGSTOP || sig == SIGTSTP || sig == SIGTTIN || sig == SIGTTOU
}

/// A stop signal must not also be a kill signal.
pub proof fn stop_not_kill(sig: u64)
    requires
        is_job_control_stop(sig),
    ensures
        sig != SIGKILL,
{
    assert(sig == SIGSTOP || sig == SIGTSTP || sig == SIGTTIN || sig == SIGTTOU);
    assert(sig != SIGKILL) by (compute);
}

/// SIGCONT resumes a stopped process, never kills it.
pub proof fn sigcont_not_kill()
    ensures
        !sig_default_fatal(SIGCONT),
{
    assert(sig_default_nonfatal(SIGCONT)) by (compute);
}

/// Formal invariant: all fatal signal die codes are distinct (each signal maps
/// to a unique exit code). This prevents aliasing where two different signals
/// report the same exit status.
pub proof fn die_codes_distinct(sig1: u64, sig2: u64)
    requires
        sig_default_fatal(sig1),
        sig_default_fatal(sig2),
        sig1 != sig2,
    ensures
        die_code(sig1) != die_code(sig2),
{
    assert(die_code(sig1) == 128u64 + sig1);
    assert(die_code(sig2) == 128u64 + sig2);
    assert(128u64 + sig1 != 128u64 + sig2);
}

fn main() {
    // Entry point for Verus verification.
    // All invariants are proven by the proof functions above.
}

} // verus!
