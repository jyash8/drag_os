//! Formal verification of the tty canonical-mode line discipline and its
//! delivery/wake protocol: `Tty::input` / `deliver_line` / `dispatch` in
//! `crates/kernel/src/tty/mod.rs`, with the reader loop of `read_tty_vt`
//! (`arch/x86_64/syscalls/mod.rs`, via `VNode::read`'s `TtyDevice` arm).
//!
//! Bug class modelled: a delivered canonical line sat in the read queue but
//! the parked reader was never woken, because `dispatch()` woke waiters only
//! for `Action::Signal`. It now always calls `wake_keyboard_waiters()`:
//! `new_rule_never_lost_wake` proves the bad state unreachable under the
//! fixed rule; `old_rule_can_lose_wake` is the old rule's counterexample.
//!
//! Scope (standalone hand-copied model, audit C1): append / VERASE / VKILL /
//! terminator / ISIG-flush editing only (VEOL disabled by default, VEOF,
//! VWERASE, VREPRINT, IXON, ICRNL, VLNEXT unmodelled); echo counts the
//! pending line; the reader parks only on an empty queue (the check-then-park
//! race is the wait queue's job); flags abstract the termios lflag bits.

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;

verus! {
// Default c_cc control characters this model interprets, plus the newline.
pub spec const NEWLINE: int = 10;
pub spec const VERASE: int = 127;
pub spec const VKILL: int = 21;
pub spec const VINTR: int = 3;
pub spec const SIGINT: int = 2;
/// `None` does not wake; `Signal` does under both rules. `Always` is the fixed
/// dispatch rule, `SignalOnly` the old buggy one.
pub enum Action { None, Signal(int) }
pub enum WakeRule { Always, SignalOnly }
/// One VT's tty state (`Tty` in tty/mod.rs) plus the reader/wake ghost state.
pub struct St {
    pub line: Seq<int>, pub echoed: int, pub queue: Seq<int>,
    pub icanon: bool, pub echo: bool, pub isig: bool,
    pub action: Action, pub parked: bool, pub woken: bool,
}
/// Rebuild `st` with a new line/echo/queue/action, keeping flags and reader.
pub open spec fn in_st(st: St, line: Seq<int>, echoed: int, queue: Seq<int>, action: Action) -> St {
    St {
        line: line, echoed: echoed, queue: queue,
        icanon: st.icanon, echo: st.echo, isig: st.isig,
        action: action, parked: st.parked, woken: st.woken,
    }
}
/// Rebuild `st` with a new reader/wake ghost state.
pub open spec fn reader_st(st: St, parked: bool, woken: bool) -> St {
    St {
        line: st.line, echoed: st.echoed, queue: st.queue,
        icanon: st.icanon, echo: st.echo, isig: st.isig,
        action: st.action, parked: parked, woken: woken,
    }
}
/// ISIG signal character: flushes line and queue, asks for SIGINT.
pub open spec fn is_signal_char(st: St, b: int) -> bool { st.isig && b == VINTR }
/// VERASE / VKILL.
pub open spec fn is_edit(b: int) -> bool { b == VERASE || b == VKILL }
/// Canonical terminator (VEOL is disabled by default, so only newline).
pub open spec fn is_terminator(b: int) -> bool { b == NEWLINE }
/// VERASE: drop the last byte; `subrange` keeps length facts as vstd axioms.
pub open spec fn erase_last(s: Seq<int>) -> Seq<int> {
    s.subrange(0, if s.len() > 0 { s.len() - 1 } else { 0 })
}
/// One byte through the line discipline (`Tty::input`, `deliver_line` inlined).
pub open spec fn input(st: St, b: int) -> St {
    if is_signal_char(st, b) {
        in_st(st, seq![], 0, seq![], Action::Signal(SIGINT))
    } else if !st.icanon {
        in_st(st, st.line, st.echoed, st.queue.push(b), Action::None)
    } else if b == VERASE {
        in_st(st, erase_last(st.line), if st.echoed > 0 { st.echoed - 1 } else { 0 },
            st.queue, Action::None)
    } else if b == VKILL {
        in_st(st, seq![], 0, st.queue, Action::None)
    } else if is_terminator(b) {
        in_st(st, seq![], 0, st.queue + st.line + seq![NEWLINE], Action::None)
    } else {
        in_st(st, st.line.push(b), st.echoed + 1, st.queue, Action::None)
    }
}
pub open spec fn wakes(rule: WakeRule, action: Action) -> bool {
    match rule {
        WakeRule::Always => true,
        WakeRule::SignalOnly => matches!(action, Action::Signal(_)),
    }
}
/// `dispatch`: the signal arm plus the wake. The fixed rule wakes for every
/// action; `SignalOnly` reproduces the old bug.
pub open spec fn dispatch(st: St, rule: WakeRule) -> St {
    reader_st(st, st.parked, st.woken || wakes(rule, st.action))
}
/// The lost-wakeup state: reader parked, data queued, no wake issued.
pub open spec fn is_bad(st: St) -> bool {
    st.parked && st.queue.len() > 0 && !st.woken
}
/// read(): queued bytes if any, else the reader parks (`read_tty_vt` loop).
pub enum ReadResult { Data(Seq<int>), Parks }
pub open spec fn read(st: St) -> ReadResult {
    if st.queue.len() > 0 { ReadResult::Data(st.queue) } else { ReadResult::Parks }
}
/// A reader that saw an empty queue and parked (`read_tty_vt` blocks on
/// `ReadOutcome::Empty`) before any byte arrives.
pub open spec fn parked_init() -> St {
    St {
        line: seq![], echoed: 0, queue: seq![],
        icanon: true, echo: true, isig: true,
        action: Action::None, parked: true, woken: false,
    }
}
/// Feed a byte and run its dispatch: the producer half of the protocol.
pub open spec fn run_inputs(st: St, bytes: Seq<int>, rule: WakeRule) -> St
    decreases bytes.len(),
{
    if bytes.len() == 0 {
        st
    } else {
        run_inputs(dispatch(input(st, bytes[0]), rule), bytes.subrange(1, bytes.len() as int), rule)
    }
}
/// Is the bad state reachable by some byte sequence from a parked reader?
pub open spec fn reachable_bad(rule: WakeRule) -> bool {
    exists|bytes: Seq<int>| is_bad(#[trigger] run_inputs(parked_init(), bytes, rule))
}
// ── proofs ──────────────────────────────────────────────────────────────────
/// Inductive part: under the fixed rule an input+dispatch step always leaves
/// the reader woken, so `!is_bad` is preserved by every step.
pub proof fn no_lost_wake(st: St, bytes: Seq<int>)
    requires !is_bad(st),
    ensures !is_bad(run_inputs(st, bytes, WakeRule::Always)),
    decreases bytes.len(),
{
    if bytes.len() > 0 {
        assert(dispatch(input(st, bytes[0]), WakeRule::Always).woken);
        no_lost_wake(dispatch(input(st, bytes[0]), WakeRule::Always),
            bytes.subrange(1, bytes.len() as int));
    }
}
/// 2 (THE fixed invariant): the bad state is unreachable under the new rule.
pub proof fn new_rule_never_lost_wake()
    ensures !reachable_bad(WakeRule::Always),
{
    assert forall|bytes: Seq<int>| !is_bad(#[trigger] run_inputs(parked_init(), bytes, WakeRule::Always))
        by { no_lost_wake(parked_init(), bytes); }
}
/// 1 (deliver): a terminator moves the pending line plus newline into the
/// queue, drops the line and resets the echo count.
pub proof fn terminator_delivers(st: St, b: int)
    requires st.icanon, !is_signal_char(st, b), !is_edit(b), is_terminator(b),
    ensures
        input(st, b).queue == st.queue + st.line + seq![NEWLINE],
        input(st, b).queue.len() > 0,
        input(st, b).line.len() == 0,
        input(st, b).echoed == 0,
{
}
/// 2 (counterexample): the old rule loses the wake -- park, type newline:
/// the line is queued, the action is None, nobody wakes the reader.
pub proof fn old_rule_can_lose_wake()
    ensures reachable_bad(WakeRule::SignalOnly),
{
    let bytes = seq![NEWLINE];
    let s0 = parked_init();
    let s1 = dispatch(input(s0, NEWLINE), WakeRule::SignalOnly);
    assert(s1.parked); assert(!s1.woken); assert(s1.queue.len() > 0);
    assert(bytes.len() == 1);
    assert(bytes[0] == NEWLINE);
    assert(bytes.subrange(1, 1) == Seq::<int>::empty());
    assert(run_inputs(s0, bytes, WakeRule::SignalOnly)
        == run_inputs(s1, bytes.subrange(1, bytes.len() as int), WakeRule::SignalOnly));
    assert(run_inputs(s1, Seq::<int>::empty(), WakeRule::SignalOnly) == s1);
    let s = run_inputs(s0, bytes, WakeRule::SignalOnly);
    assert(s.parked); assert(!s.woken); assert(s.queue.len() > 0);
    assert(is_bad(s));
    assert(reachable_bad(WakeRule::SignalOnly));
}
/// 3 (queue only grows by delivery): VERASE/VKILL never touch the queue.
pub proof fn editing_never_appends(st: St, b: int)
    requires st.icanon, !is_signal_char(st, b), is_edit(b),
    ensures input(st, b).queue == st.queue,
{
}
/// Echo bookkeeping: `echoed` never exceeds the pending line.
pub open spec fn echo_ok(st: St) -> bool {
    0 <= st.echoed && st.echoed <= st.line.len()
}
/// 4 (echo): every input step preserves the bound; delivery resets `echoed`
/// to 0 (see `terminator_delivers`).
pub proof fn input_preserves_echo(st: St, b: int)
    requires echo_ok(st),
    ensures echo_ok(input(st, b)),
{
}
fn main() {}
} // verus!
