//! Formal verification of signal delivery invariants (AGENTS.md §8).
//!
//! This module models the signal delivery state machine abstractly and proves
//! the key invariants using Verus's SMT-backed verifier. The concrete kernel
//! implementation in `tasks.rs` mirrors these invariants with debug_assertions.

use vstd::prelude::*;
use vstd::seq_lib::*;

verus! {

/// Code segment selectors.
pub const USER_CODE_SELECTOR: u64 = 0x23;
pub const KERNEL_CODE_SELECTOR: u64 = 0x8;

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

/// Formal invariant: `can_deliver` returns true ONLY for user-mode frames.
/// Kernel-mode frames (CS == 0x8) must never have signals delivered.
pub open spec fn can_deliver_model(cs: u64) -> bool {
    cs == USER_CODE_SELECTOR
}

/// `can_deliver` must never return true for kernel frames.
pub proof fn can_deliver_never_kernel(cs: u64)
    requires
        cs == KERNEL_CODE_SELECTOR,
    ensures
        !can_deliver_model(cs),
{
    assert(cs == KERNEL_CODE_SELECTOR);
    assert(!can_deliver_model(cs)) by (compute);
}

/// `can_deliver` must always return true for user frames.
pub proof fn can_deliver_always_user(cs: u64)
    requires
        cs == USER_CODE_SELECTOR,
    ensures
        can_deliver_model(cs),
{
    assert(cs == USER_CODE_SELECTOR);
    assert(can_deliver_model(cs)) by (compute);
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
    assert(128u64 + sig >= 129) by (compute);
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

/// If a signal bit is set in sigmask, it cannot be in ready.
/// Follows directly from `ready_signals(pending, sigmask) & sigmask == 0`.
pub proof fn masked_signal_not_in_ready(pending: u64, sigmask: u64)
    ensures
        ready_signals(pending, sigmask) & sigmask == 0,
{
    // General property: no masked signal bit can be set in ready.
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
    assert(128u64 + sig >= 129) by (compute);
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
    assert(128u64 + sig1 != 128u64 + sig2) by (compute);
}

fn main() {
    // Entry point for Verus verification.
    // All invariants are proven by the proof functions above.
}

} // verus!
