//! Per-thread kernel-stack ownership lifecycle -- the invariant class behind
//! `[stackgate] reject tid=.. sp=.. ktop=..` (a resumed frame not on the
//! thread's own stack) and `[framesave-bad] .. in_own=false`.
//!
//! Standalone abstract model (AGENTS.md §13, audit C1) of:
//!   * `Thread.kernel_stack_top` / `Thread.stack_ptr` / `Thread.abandoned_stacks`
//!     (tasks.rs:1219-1231) and `Thread::drop` (tasks.rs:2093-2168);
//!   * the exec morph (`syscalls/proc.rs`: pin `:2314`, install `:2345-2364`,
//!     cli/unpin/iretq `:2422-2430`);
//!   * the tick save (`smp.rs:2658-2711`) and the own-stack gate in
//!     `resume_frame_usable` (`smp.rs:1624-1760`).
//!
//! A stack id is one `alloc_kernel_stack` allocation. A thread owns its
//! `ktop` (`kernel_stack_top`) plus every top in `abandoned`
//! (`abandoned_stacks`). `run` is the stack the CPU's rsp is actually on:
//! equal to `ktop` except in the exec-morph window between `exec_install`
//! and the divergent `iretq`. `frame` is the saved `CpuContext` location
//! (`stack_ptr`).
//!
//! Results (see artifacts/verus/STACK-LIFE.md for S1-S5):
//!   S1  `frame_own` is inductive only while the morph pin covers the
//!       window (`pin_covers`); `unpin_switch` is the atomic cli+unpin+iretq
//!       step. The racy `unpin` then `tick_save` trace breaks it, and the
//!       gate then rejects the thread on every pick.
//!   S2  `owner_wf`/`single_owner`: a stack is never both abandoned and ktop,
//!       and never freed while a live thread references it.
//!   S3  `drop_thread` frees each owned top exactly once (first-free +
//!       freed-stays-freed); at quiescence every allocated stack is FREED.
//!   S4  `frames_live`: a frame never references a freed stack, and a
//!       thread's frame is freed by its own drop step.
//!
//! Not modelled: real stack memory and offsets (a frame is its stack id),
//! concurrency and precise interleavings (ops run one at a time; the pin is
//! a per-thread boolean standing in for per-CPU `no_preempt`), the
//! bootstrap-stack tid-1 exemption, the idle-stack window, signals, and
//! user-CS frames (the kernel's own-stack check only covers kernel CS).

use vstd::prelude::*;

verus! {

// ── Ownership state of one kernel-stack allocation ─────────────────────
pub spec const ST_LIVE: int = 0;      // some thread's ktop
pub spec const ST_ABANDONED: int = 1; // in its owner's abandoned_stacks (exec morph)
pub spec const ST_FREED: int = 2;     // dealloc'd by the owning Thread::drop

pub spec const NO_OWNER: int = -1;

/// One saved resume frame (`Thread.stack_ptr`): the stack it lies on, its
/// offset inside that stack, and the CS class of the saved iretq words.
pub struct Frame {
    pub sid: int,
    pub off: int,
    pub kernel_cs: bool,
}

/// One thread's stack-ownership record.
pub struct Thr {
    /// Thread.kernel_stack_top.
    pub ktop: int,
    /// Stack the CPU's rsp is actually on. ktop outside the morph window.
    pub run: int,
    /// Thread.stack_ptr.
    pub frame: Option<Frame>,
    /// Thread.abandoned_stacks.
    pub abandoned: Set<int>,
    /// This is the owning Arc instance (`stacks_owned`; value clones false).
    pub owned: bool,
    /// This thread's CPU has `no_preempt > 0` (the exec-morph pin).
    pub pinned: bool,
    /// Dispatchable: linked in a run queue.
    pub queued: bool,
}

pub struct StackInfo {
    pub state: int,
    pub owner: int,
}

pub struct State {
    /// Every allocated stack -> its state and owner.
    pub stacks: Map<int, StackInfo>,
    pub threads: Map<int, Thr>,
    /// Fresh stack-id source (ids below it may be in use).
    pub next: int,
}

// ── Frame accessors (match, so no Option variant method is needed) ─────
pub open spec fn has_frame(s: State, t: int) -> bool {
    match s.threads[t].frame {
        Some(_) => true,
        None => false,
    }
}

pub open spec fn frame_sid(s: State, t: int) -> int {
    match s.threads[t].frame {
        Some(f) => f.sid,
        None => NO_OWNER,
    }
}

pub open spec fn frame_kernel_cs(s: State, t: int) -> bool {
    match s.threads[t].frame {
        Some(f) => f.kernel_cs,
        None => false,
    }
}

// ── Ownership predicates ────────────────────────────────────────────────
/// `t` names `sid` (as ktop or in abandoned_stacks); ignores whether t exists.
pub open spec fn owns_set(s: State, t: int, sid: int) -> bool {
    s.threads[t].ktop == sid || s.threads[t].abandoned.contains(sid)
}

/// `t` exists and owns `sid`.
pub open spec fn owns(s: State, t: int, sid: int) -> bool {
    s.threads.dom().contains(t) && owns_set(s, t, sid)
}

// ── Invariants (hold in every reachable state) ───────────────────────────
pub open spec fn owner_wf_at(s: State, t: int) -> bool {
    &&& s.stacks.dom().contains(s.threads[t].ktop)
    &&& s.stacks[s.threads[t].ktop].state == ST_LIVE
    &&& s.stacks[s.threads[t].ktop].owner == t
    &&& !s.threads[t].abandoned.contains(s.threads[t].ktop)
    &&& (forall|sid: int| #[trigger] s.threads[t].abandoned.contains(sid) ==>
            s.stacks.dom().contains(sid)
            && s.stacks[sid].state == ST_ABANDONED
            && s.stacks[sid].owner == t)
}

/// ktop is LIVE and each abandoned top is ABANDONED, all attributed to t.
pub open spec fn owner_wf(s: State) -> bool {
    forall|t: int| #[trigger] s.threads.dom().contains(t) ==> owner_wf_at(s, t)
}

/// One thread per stack: no two threads name the same stack.
pub open spec fn single_owner(s: State) -> bool {
    forall|t1: int, t2: int, sid: int|
        #[trigger] owns(s, t1, sid) && #[trigger] owns(s, t2, sid) ==> t1 == t2
}

/// No stack is LIVE/ABANDONED without a naming thread.
pub open spec fn no_orphan(s: State) -> bool {
    forall|sid: int| #[trigger] s.stacks.dom().contains(sid) ==>
        s.stacks[sid].state == ST_FREED
        || exists|t: int| #[trigger] s.threads.dom().contains(t) && owns(s, t, sid)
}

/// A freed stack is owned by nobody.
pub open spec fn freed_unowned(s: State) -> bool {
    forall|sid: int| #[trigger] s.stacks.dom().contains(sid)
            && s.stacks[sid].state == ST_FREED ==>
        s.stacks[sid].owner == NO_OWNER
        && (forall|t: int| #[trigger] s.threads.dom().contains(t) ==>
                s.threads[t].ktop != sid && !s.threads[t].abandoned.contains(sid))
}

pub open spec fn frame_live_in(th: Thr, s: State, t: int) -> bool {
    match th.frame {
        Some(f) => s.stacks.dom().contains(f.sid)
            && s.stacks[f.sid].state != ST_FREED
            && s.stacks[f.sid].owner == t,
        None => true,
    }
}

/// S4: every frame lies on a stack that is allocated, not freed, owned by its
/// own thread.
pub open spec fn frames_live(s: State) -> bool {
    forall|t: int| #[trigger] s.threads.dom().contains(t) ==> frame_live_in(s.threads[t], s, t)
}

/// The executing stack is ktop or one of the thread's abandoned tops.
pub open spec fn run_owned(s: State) -> bool {
    forall|t: int| #[trigger] s.threads.dom().contains(t) ==>
        (s.threads[t].run == s.threads[t].ktop || s.threads[t].abandoned.contains(s.threads[t].run))
}

/// Every allocated id is below the fresh-id counter.
pub open spec fn ids_fresh(s: State) -> bool {
    forall|sid: int| #[trigger] s.stacks.dom().contains(sid) ==> sid < s.next
}

pub open spec fn inv(s: State) -> bool {
    &&& owner_wf(s)
    &&& single_owner(s)
    &&& no_orphan(s)
    &&& freed_unowned(s)
    &&& frames_live(s)
    &&& run_owned(s)
    &&& ids_fresh(s)
}

// ── The property under test: S1 own-stack identity ──────────────────────
pub open spec fn frame_own_at(s: State, t: int) -> bool {
    match s.threads[t].frame {
        Some(f) => f.sid == s.threads[t].ktop,
        None => true,
    }
}

/// S1: every saved frame lies on its thread's current ktop.
pub open spec fn frame_own(s: State) -> bool {
    forall|t: int| #[trigger] s.threads.dom().contains(t) ==> frame_own_at(s, t)
}

/// The ordering assumption the pin gives: a thread whose rsp is off its ktop
/// is pinned, so no tick can save a frame for it.
pub open spec fn pin_covers(s: State) -> bool {
    forall|t: int| #[trigger] s.threads.dom().contains(t) ==>
        (s.threads[t].run != s.threads[t].ktop ==> s.threads[t].pinned)
}

/// `resume_frame_usable`'s own-stack arm, abstracted: a queued thread's frame
/// is admitted iff it is on ktop -- kernel-CS frames only (smp.rs:1737);
/// the tid-1 and no_preempt exemptions are not modelled.
pub open spec fn gate(s: State, t: int) -> bool {
    if s.threads.dom().contains(t) && s.threads[t].queued {
        match s.threads[t].frame {
            Some(f) => !f.kernel_cs || f.sid == s.threads[t].ktop,
            None => false,
        }
    } else {
        false
    }
}

// ── Operations ─────────────────────────────────────────────────────────
/// Thread creation with a fresh stack: ktop = run = s (tasks.rs:246-269).
pub open spec fn birth(s: State, t: int) -> State {
    if s.threads.dom().contains(t) || s.stacks.dom().contains(s.next) {
        s
    } else {
        State {
            stacks: s.stacks.insert(s.next, StackInfo { state: ST_LIVE, owner: t }),
            threads: s.threads.insert(t, Thr {
                ktop: s.next,
                run: s.next,
                frame: None,
                abandoned: Set::empty(),
                owned: true,
                pinned: false,
                queued: false,
            }),
            next: s.next + 1,
        }
    }
}

/// `no_preempt += 1` (proc.rs:2314).
pub open spec fn pin(s: State, t: int) -> State {
    if s.threads.dom().contains(t) && !s.threads[t].queued {
        State {
            stacks: s.stacks,
            threads: s.threads.insert(t, Thr { pinned: true, ..s.threads[t] }),
            next: s.next,
        }
    } else {
        s
    }
}

/// Exec morph install (proc.rs:2345-2364): the old top moves to abandoned,
/// a fresh stack becomes ktop, stack_ptr is stamped on it. rsp stays on the
/// old stack until the divergent switch.
pub open spec fn exec_install(s: State, t: int) -> State {
    if s.threads.dom().contains(t)
        && s.threads[t].pinned
        && s.threads[t].run == s.threads[t].ktop
        && !s.threads[t].queued
    {
        let th = s.threads[t];
        let fresh = s.next;
        State {
            stacks: s.stacks
                .insert(th.ktop, StackInfo { state: ST_ABANDONED, owner: t })
                .insert(fresh, StackInfo { state: ST_LIVE, owner: t }),
            threads: s.threads.insert(t, Thr {
                ktop: fresh,
                run: th.run,
                frame: Some(Frame { sid: fresh, off: 0, kernel_cs: true }),
                abandoned: th.abandoned.insert(th.ktop),
                owned: th.owned,
                pinned: true,
                queued: false,
            }),
            next: s.next + 1,
        }
    } else {
        s
    }
}

/// `switch_to_stack_and_iretq`: rsp moves to the new stack (proc.rs:2430).
pub open spec fn exec_switch(s: State, t: int) -> State {
    if s.threads.dom().contains(t) && s.threads[t].run != s.threads[t].ktop && !s.threads[t].queued
    {
        State {
            stacks: s.stacks,
            threads: s.threads.insert(t, Thr { run: s.threads[t].ktop, ..s.threads[t] }),
            next: s.next,
        }
    } else {
        s
    }
}

/// `no_preempt -= 1` alone -- the historical order, before the cli()
/// (the ff_run6 window: proc.rs:2422-2427 describes it).
pub open spec fn unpin_racy(s: State, t: int) -> State {
    if s.threads.dom().contains(t) && s.threads[t].pinned {
        State {
            stacks: s.stacks,
            threads: s.threads.insert(t, Thr { pinned: false, ..s.threads[t] }),
            next: s.next,
        }
    } else {
        s
    }
}

/// The atomic step the current `cli(); no_preempt -= 1; iretq` gives
/// (proc.rs:2428-2430): no tick can run between unpin and the rsp switch.
pub open spec fn unpin_switch(s: State, t: int) -> State {
    if s.threads.dom().contains(t) && s.threads[t].pinned {
        State {
            stacks: s.stacks,
            threads: s.threads.insert(t, Thr { run: s.threads[t].ktop, pinned: false, ..s.threads[t] }),
            next: s.next,
        }
    } else {
        s
    }
}

/// The tick save (smp.rs:2658-2711): unless pinned, stack_ptr := rsp.
pub open spec fn tick_save(s: State, t: int, off: int, kernel_cs: bool) -> State {
    if s.threads.dom().contains(t) && !s.threads[t].pinned && !s.threads[t].queued {
        State {
            stacks: s.stacks,
            threads: s.threads.insert(t, Thr {
                frame: Some(Frame { sid: s.threads[t].run, off, kernel_cs }),
                ..s.threads[t]
            }),
            next: s.next,
        }
    } else {
        s
    }
}

/// The tick's switch-away enqueues the preempted thread.
pub open spec fn enqueue(s: State, t: int) -> State {
    if s.threads.dom().contains(t) && !s.threads[t].queued {
        State {
            stacks: s.stacks,
            threads: s.threads.insert(t, Thr { queued: true, ..s.threads[t] }),
            next: s.next,
        }
    } else {
        s
    }
}

/// The owning instance's `Thread::drop` (tasks.rs:2093-2168): frees ktop and
/// every abandoned top. Requires last-Arc conditions: owning instance, not
/// dispatchable, and not executing off-ktop.
pub open spec fn drop_thread(s: State, t: int) -> State {
    if s.threads.dom().contains(t)
        && s.threads[t].owned
        && !s.threads[t].queued
        && s.threads[t].run == s.threads[t].ktop
    {
        State {
            stacks: freed_map(s.stacks, s.threads[t].abandoned.insert(s.threads[t].ktop)),
            threads: s.threads.remove(t),
            next: s.next,
        }
    } else {
        s
    }
}

/// The stacks map after dealloc: each id in `ids` becomes FREED/unowned.
pub open spec fn freed_map(m: Map<int, StackInfo>, ids: Set<int>) -> Map<int, StackInfo> {
    Map::new(
        m.dom(),
        |sid: int| if ids.contains(sid) {
            StackInfo { state: ST_FREED, owner: NO_OWNER }
        } else {
            m[sid]
        },
    )
}

// ── Lemmas about the dealloc map ────────────────────────────────────────
proof fn freed_map_entry(m: Map<int, StackInfo>, ids: Set<int>, sid: int)
    requires m.dom().contains(sid)
    ensures
        freed_map(m, ids).dom().contains(sid),
        ids.contains(sid) ==> freed_map(m, ids)[sid].state == ST_FREED,
        ids.contains(sid) ==> freed_map(m, ids)[sid].owner == NO_OWNER,
        !ids.contains(sid) ==> freed_map(m, ids)[sid] == m[sid],
{
}

// ── Generic one-thread update ──────────────────────────────────────────
/// An update that rewrites only t's record while preserving its ownership
/// set (ktop/abandoned/owned), its frame soundness and its run invariant
/// preserves `inv`.
proof fn update_thread_preserves_inv(s: State, t: int, th2: Thr)
    requires
        inv(s),
        s.threads.dom().contains(t),
        th2.ktop == s.threads[t].ktop,
        th2.abandoned == s.threads[t].abandoned,
        th2.owned == s.threads[t].owned,
        th2.run == th2.ktop || th2.abandoned.contains(th2.run),
        frame_live_in(th2, s, t),
    ensures inv(State { stacks: s.stacks, threads: s.threads.insert(t, th2), next: s.next })
{
    let s2 = State { stacks: s.stacks, threads: s.threads.insert(t, th2), next: s.next };
    assert(s2.stacks == s.stacks);
    assert(s2.threads.dom() == s.threads.dom());
    assert(s2.stacks.dom() == s.stacks.dom());
    assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies owner_wf_at(s2, t2) by {
        if t2 == t {
            assert(owner_wf_at(s, t));
            assert(s2.threads[t2].ktop == s.threads[t2].ktop);
            assert(s2.threads[t2].abandoned == s.threads[t2].abandoned);
        } else {
            assert(s.threads.dom().contains(t2));
            assert(owner_wf_at(s, t2));
            assert(s2.threads[t2] == s.threads[t2]);
        }
    }
    assert forall|t1: int, t2: int, sid: int|
        #[trigger] owns(s2, t1, sid) && #[trigger] owns(s2, t2, sid) implies t1 == t2 by {
        assert(owns(s, t1, sid));
        assert(owns(s, t2, sid));
    }
    assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies
        s2.stacks[sid].state == ST_FREED
        || exists|t2: int| #[trigger] s2.threads.dom().contains(t2) && owns(s2, t2, sid) by {
        assert(s.stacks.dom().contains(sid));
        if s2.stacks[sid].state != ST_FREED {
            assert(s.stacks[sid].state != ST_FREED);
            let t2 = choose|t2: int| #[trigger] s.threads.dom().contains(t2) && owns(s, t2, sid);
            assert(s2.threads.dom().contains(t2));
            assert(owns(s2, t2, sid));
        }
    }
    assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid)
            && s2.stacks[sid].state == ST_FREED implies
        s2.stacks[sid].owner == NO_OWNER
        && (forall|t2: int| #[trigger] s2.threads.dom().contains(t2) ==>
                s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid)) by {
        assert(s.stacks[sid].state == ST_FREED);
        assert(s.stacks[sid].owner == NO_OWNER);
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid) by {
            assert(s.threads[t2].ktop != sid && !s.threads[t2].abandoned.contains(sid));
            if t2 == t {
                assert(s2.threads[t2].ktop == s.threads[t2].ktop);
                assert(s2.threads[t2].abandoned == s.threads[t2].abandoned);
            }
        }
    }
    assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
        frame_live_in(s2.threads[t2], s2, t2) by {
        if t2 == t {
            assert(frame_live_in(th2, s, t));
            assert(s2.threads[t2] == th2);
        } else {
            assert(s.threads.dom().contains(t2));
            assert(frame_live_in(s.threads[t2], s, t2));
            assert(s2.threads[t2] == s.threads[t2]);
        }
    }
    assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
        s2.threads[t2].run == s2.threads[t2].ktop
        || s2.threads[t2].abandoned.contains(s2.threads[t2].run) by {
        if t2 == t {
        } else {
            assert(run_owned(s));
        }
    }
    assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies sid < s2.next by {
        assert(ids_fresh(s));
    }
}

// ── Per-operation preservation (the ordered protocol) ──────────────────
proof fn birth_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(birth(s, t)), pin_covers(birth(s, t)), frame_own(birth(s, t))
{
    let s2 = birth(s, t);
    if !s.threads.dom().contains(t) && !s.stacks.dom().contains(s.next) {
        assert(s2.stacks == s.stacks.insert(s.next, StackInfo { state: ST_LIVE, owner: t }));
        assert(s2.threads.dom() == s.threads.dom().insert(t));
        assert(s2.next == s.next + 1);
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies owner_wf_at(s2, t2) by {
            if t2 == t {
            } else {
                assert(owner_wf_at(s, t2));
                assert(s2.threads[t2] == s.threads[t2]);
                assert(s2.stacks[s.threads[t2].ktop] == s.stacks[s.threads[t2].ktop]);
            }
        }
        assert forall|t1: int, t2: int, sid: int|
            #[trigger] owns(s2, t1, sid) && #[trigger] owns(s2, t2, sid) implies t1 == t2 by {
            if sid == s.next {
                assert(t1 == t);
                assert(t2 == t);
            } else {
                assert(owns(s, t1, sid));
                assert(owns(s, t2, sid));
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies
            s2.stacks[sid].state == ST_FREED
            || exists|t2: int| #[trigger] s2.threads.dom().contains(t2) && owns(s2, t2, sid) by {
            if sid == s.next {
                assert(owns(s2, t, sid));
            } else {
                assert(s.stacks.dom().contains(sid));
                if s.stacks[sid].state != ST_FREED {
                    let t2 = choose|t2: int| #[trigger] s.threads.dom().contains(t2) && owns(s, t2, sid);
                    assert(owns(s2, t2, sid));
                } else {
                    assert(s2.stacks[sid].state == ST_FREED);
                }
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid)
                && s2.stacks[sid].state == ST_FREED implies
            s2.stacks[sid].owner == NO_OWNER
            && (forall|t2: int| #[trigger] s2.threads.dom().contains(t2) ==>
                    s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid)) by {
            assert(sid != s.next);
            assert(s.stacks[sid].state == ST_FREED);
            assert(s.stacks[sid].owner == NO_OWNER);
            assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
                s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid) by {
                if t2 == t {
                } else {
                    assert(s.threads[t2].ktop != sid && !s.threads[t2].abandoned.contains(sid));
                }
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            frame_live_in(s2.threads[t2], s2, t2) by {
            if t2 == t {
            } else {
                assert(frame_live_in(s.threads[t2], s, t2));
                assert(s2.threads[t2] == s.threads[t2]);
                match s.threads[t2].frame {
                    Some(f) => {
                        assert(s.stacks.dom().contains(f.sid));
                        assert(s.stacks[f.sid].owner == t2);
                        assert(f.sid != s.next);
                        assert(s2.stacks[f.sid] == s.stacks[f.sid]);
                    }
                    None => {},
                }
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            s2.threads[t2].run == s2.threads[t2].ktop
            || s2.threads[t2].abandoned.contains(s2.threads[t2].run) by {
            if t2 != t {
                assert(run_owned(s));
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies sid < s2.next by {
            if sid != s.next {
                assert(ids_fresh(s));
                assert(sid < s.next);
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            if t2 != t {
                assert(pin_covers(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            if t2 != t {
                assert(frame_own(s));
            }
        }
    }
}

proof fn pin_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(pin(s, t)), pin_covers(pin(s, t)), frame_own(pin(s, t))
{
    let s2 = pin(s, t);
    if s.threads.dom().contains(t) && !s.threads[t].queued {
        assert(s2.threads.dom() == s.threads.dom());
        update_thread_preserves_inv(s, t, Thr { pinned: true, ..s.threads[t] });
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            if t2 == t {
            } else {
                assert(pin_covers(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            if t2 != t {
                assert(frame_own(s));
            }
        }
    }
}

proof fn exec_install_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(exec_install(s, t)), pin_covers(exec_install(s, t)), frame_own(exec_install(s, t))
{
    let s2 = exec_install(s, t);
    if s.threads.dom().contains(t) && s.threads[t].pinned && s.threads[t].run == s.threads[t].ktop
        && !s.threads[t].queued
    {
        let th = s.threads[t];
        let fresh = s.next;
        assert(s2.stacks == s.stacks
            .insert(th.ktop, StackInfo { state: ST_ABANDONED, owner: t })
            .insert(fresh, StackInfo { state: ST_LIVE, owner: t }));
        assert(s2.threads.dom() == s.threads.dom());
        assert(s2.next == s.next + 1);
        assert(!s.stacks.dom().contains(fresh));
        assert(owner_wf_at(s, t));
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies owner_wf_at(s2, t2) by {
            if t2 == t {
                assert(s2.threads[t2].ktop == fresh);
                assert(s2.threads[t2].abandoned == s.threads[t].abandoned.insert(s.threads[t].ktop));
                assert forall|sid: int| #[trigger] s2.threads[t2].abandoned.contains(sid) implies
                    s2.stacks.dom().contains(sid)
                    && s2.stacks[sid].state == ST_ABANDONED
                    && s2.stacks[sid].owner == t by {
                    if sid == s.threads[t].ktop {
                    } else {
                        assert(s.threads[t].abandoned.contains(sid));
                        assert(s2.stacks[sid] == s.stacks[sid]);
                    }
                }
            } else {
                assert(owner_wf_at(s, t2));
                assert(s2.threads[t2] == s.threads[t2]);
                assert(s2.stacks[s.threads[t2].ktop] == s.stacks[s.threads[t2].ktop]);
                assert forall|sid: int| #[trigger] s2.threads[t2].abandoned.contains(sid) implies
                    s2.stacks.dom().contains(sid) by {
                    assert(s.threads[t2].abandoned.contains(sid));
                    assert(sid != fresh);
                    assert(sid != s.threads[t].ktop) by {
                        if sid == s.threads[t].ktop {
                            assert(owns(s, t, sid));
                            assert(owns(s, t2, sid));
                            assert(t == t2);
                        }
                    }
                }
            }
        }
        assert forall|t1: int, t2: int, sid: int|
            #[trigger] owns(s2, t1, sid) && #[trigger] owns(s2, t2, sid) implies t1 == t2 by {
            if sid == fresh {
                assert(t1 == t);
                assert(t2 == t);
            } else {
                assert(owns(s, t1, sid)) by {
                    if t1 == t {
                        assert(s.threads[t].abandoned.contains(sid) || sid == th.ktop);
                    }
                }
                assert(owns(s, t2, sid)) by {
                    if t2 == t {
                        assert(s.threads[t].abandoned.contains(sid) || sid == th.ktop);
                    }
                }
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies
            s2.stacks[sid].state == ST_FREED
            || exists|t2: int| #[trigger] s2.threads.dom().contains(t2) && owns(s2, t2, sid) by {
            if sid == fresh {
                assert(owns(s2, t, sid));
            } else if sid == th.ktop {
                assert(owns(s2, t, sid));
            } else {
                assert(s.stacks.dom().contains(sid));
                if s.stacks[sid].state != ST_FREED {
                    let t2 = choose|t2: int| #[trigger] s.threads.dom().contains(t2) && owns(s, t2, sid);
                    assert(owns(s2, t2, sid));
                } else {
                    assert(s2.stacks[sid] == s.stacks[sid]);
                }
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid)
                && s2.stacks[sid].state == ST_FREED implies
            s2.stacks[sid].owner == NO_OWNER
            && (forall|t2: int| #[trigger] s2.threads.dom().contains(t2) ==>
                    s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid)) by {
            assert(sid != fresh);
            assert(sid != th.ktop);
            assert(s2.stacks[sid] == s.stacks[sid]);
            assert(s.stacks[sid].owner == NO_OWNER);
            assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
                s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid) by {
                if t2 == t {
                    assert(!s.threads[t].abandoned.contains(sid));
                } else {
                    assert(s.threads[t2].ktop != sid && !s.threads[t2].abandoned.contains(sid));
                }
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            frame_live_in(s2.threads[t2], s2, t2) by {
            if t2 == t {
            } else {
                assert(frame_live_in(s.threads[t2], s, t2));
                assert(s2.threads[t2] == s.threads[t2]);
                match s.threads[t2].frame {
                    Some(f) => {
                        assert(s.stacks.dom().contains(f.sid));
                        assert(s.stacks[f.sid].owner == t2);
                        assert(f.sid != th.ktop) by {
                            if f.sid == th.ktop {
                                assert(s.stacks[th.ktop].owner == t);
                            }
                        }
                        assert(s2.stacks[f.sid] == s.stacks[f.sid]);
                    }
                    None => {},
                }
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            s2.threads[t2].run == s2.threads[t2].ktop
            || s2.threads[t2].abandoned.contains(s2.threads[t2].run) by {
            if t2 == t {
                assert(s2.threads[t2].abandoned.contains(s2.threads[t2].run));
            } else {
                assert(run_owned(s));
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies sid < s2.next by {
            if sid == fresh {
            } else {
                assert(ids_fresh(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            if t2 != t {
                assert(pin_covers(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            if t2 != t {
                assert(frame_own(s));
            }
        }
    }
}

proof fn exec_switch_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(exec_switch(s, t)), pin_covers(exec_switch(s, t)), frame_own(exec_switch(s, t))
{
    let s2 = exec_switch(s, t);
    if s.threads.dom().contains(t) && s.threads[t].run != s.threads[t].ktop && !s.threads[t].queued {
        update_thread_preserves_inv(s, t, Thr { run: s.threads[t].ktop, ..s.threads[t] });
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            if t2 == t {
            } else {
                assert(pin_covers(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            assert(frame_own(s));
            if t2 == t {
                assert(s2.threads[t2].frame == s.threads[t2].frame);
                assert(s2.threads[t2].ktop == s.threads[t2].ktop);
            }
        }
    }
}

proof fn unpin_switch_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(unpin_switch(s, t)), pin_covers(unpin_switch(s, t)), frame_own(unpin_switch(s, t))
{
    let s2 = unpin_switch(s, t);
    if s.threads.dom().contains(t) && s.threads[t].pinned {
        update_thread_preserves_inv(
            s,
            t,
            Thr { run: s.threads[t].ktop, pinned: false, ..s.threads[t] },
        );
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            if t2 == t {
            } else {
                assert(pin_covers(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            assert(frame_own(s));
            if t2 == t {
                assert(s2.threads[t2].frame == s.threads[t2].frame);
                assert(s2.threads[t2].ktop == s.threads[t2].ktop);
            }
        }
    }
}

/// The racy unpin keeps `inv` (ownership is untouched) but is not in the
/// ordered protocol: `pin_covers` may now fail.
proof fn unpin_racy_preserves_inv(s: State, t: int)
    requires inv(s)
    ensures inv(unpin_racy(s, t))
{
    if s.threads.dom().contains(t) && s.threads[t].pinned {
        update_thread_preserves_inv(s, t, Thr { pinned: false, ..s.threads[t] });
    }
}

proof fn tick_save_preserves_inv(s: State, t: int, off: int, kernel_cs: bool)
    requires inv(s)
    ensures inv(tick_save(s, t, off, kernel_cs))
{
    if s.threads.dom().contains(t) && !s.threads[t].pinned && !s.threads[t].queued {
        update_thread_preserves_inv(
            s,
            t,
            Thr { frame: Some(Frame { sid: s.threads[t].run, off, kernel_cs }), ..s.threads[t] },
        );
    }
}

proof fn tick_save_preserves(s: State, t: int, off: int, kernel_cs: bool)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(tick_save(s, t, off, kernel_cs)),
        pin_covers(tick_save(s, t, off, kernel_cs)),
        frame_own(tick_save(s, t, off, kernel_cs))
{
    let s2 = tick_save(s, t, off, kernel_cs);
    if s.threads.dom().contains(t) && !s.threads[t].pinned && !s.threads[t].queued {
        assert(s.threads[t].run == s.threads[t].ktop) by {
            if s.threads[t].run != s.threads[t].ktop {
                assert(pin_covers(s));
            }
        }
        update_thread_preserves_inv(
            s,
            t,
            Thr { frame: Some(Frame { sid: s.threads[t].run, off, kernel_cs }), ..s.threads[t] },
        );
        assert(frame_sid(s2, t) == s2.threads[t].ktop);
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            if t2 == t {
            } else {
                assert(pin_covers(s));
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            if t2 == t {
            } else {
                assert(frame_own(s));
            }
        }
    }
}

proof fn enqueue_preserves_inv(s: State, t: int)
    requires inv(s)
    ensures inv(enqueue(s, t))
{
    if s.threads.dom().contains(t) && !s.threads[t].queued {
        update_thread_preserves_inv(s, t, Thr { queued: true, ..s.threads[t] });
    }
}

proof fn enqueue_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(enqueue(s, t)), pin_covers(enqueue(s, t)), frame_own(enqueue(s, t))
{
    let s2 = enqueue(s, t);
    if s.threads.dom().contains(t) && !s.threads[t].queued {
        update_thread_preserves_inv(s, t, Thr { queued: true, ..s.threads[t] });
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            assert(pin_covers(s));
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            assert(frame_own(s));
        }
    }
}

proof fn drop_thread_preserves(s: State, t: int)
    requires inv(s), pin_covers(s), frame_own(s)
    ensures inv(drop_thread(s, t)), pin_covers(drop_thread(s, t)), frame_own(drop_thread(s, t))
{
    let s2 = drop_thread(s, t);
    if s.threads.dom().contains(t) && s.threads[t].owned && !s.threads[t].queued
        && s.threads[t].run == s.threads[t].ktop
    {
        let th = s.threads[t];
        let ids = th.abandoned.insert(th.ktop);
        assert(s2.stacks == freed_map(s.stacks, ids));
        assert(s2.threads == s.threads.remove(t));
        assert(s2.next == s.next);
        assert forall|sid: int| #[trigger] ids.contains(sid) implies s.stacks.dom().contains(sid) by {
            assert(owns_set(s, t, sid));
            assert(owns(s, t, sid));
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies owner_wf_at(s2, t2) by {
            assert(s.threads.dom().contains(t2));
            assert(owner_wf_at(s, t2));
            assert(s2.threads[t2] == s.threads[t2]);
            freed_map_entry(s.stacks, ids, s.threads[t2].ktop);
            assert forall|sid: int| #[trigger] s2.threads[t2].abandoned.contains(sid) implies
                s2.stacks.dom().contains(sid)
                && s2.stacks[sid].state == ST_ABANDONED
                && s2.stacks[sid].owner == t2 by {
                assert(s.threads[t2].abandoned.contains(sid));
                assert(!ids.contains(sid)) by {
                    if ids.contains(sid) {
                        assert(owns(s, t, sid));
                        assert(owns(s, t2, sid));
                        assert(t == t2);
                    }
                }
                freed_map_entry(s.stacks, ids, sid);
            }
        }
        assert forall|t1: int, t2: int, sid: int|
            #[trigger] owns(s2, t1, sid) && #[trigger] owns(s2, t2, sid) implies t1 == t2 by {
            assert(owns(s, t1, sid));
            assert(owns(s, t2, sid));
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies
            s2.stacks[sid].state == ST_FREED
            || exists|t2: int| #[trigger] s2.threads.dom().contains(t2) && owns(s2, t2, sid) by {
            assert(s.stacks.dom().contains(sid));
            if ids.contains(sid) {
                assert(s2.stacks[sid].state == ST_FREED);
            } else {
                freed_map_entry(s.stacks, ids, sid);
                if s.stacks[sid].state != ST_FREED {
                    let t2 = choose|t2: int| #[trigger] s.threads.dom().contains(t2) && owns(s, t2, sid);
                    assert(t2 != t);
                    assert(s2.threads.dom().contains(t2));
                    assert(owns(s2, t2, sid));
                } else {
                }
            }
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid)
                && s2.stacks[sid].state == ST_FREED implies
            s2.stacks[sid].owner == NO_OWNER
            && (forall|t2: int| #[trigger] s2.threads.dom().contains(t2) ==>
                    s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid)) by {
            if ids.contains(sid) {
                assert(s2.stacks[sid].owner == NO_OWNER);
            } else {
                freed_map_entry(s.stacks, ids, sid);
                assert(s.stacks[sid].owner == NO_OWNER);
            }
            assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
                s2.threads[t2].ktop != sid && !s2.threads[t2].abandoned.contains(sid) by {
                assert(s.threads.dom().contains(t2));
                assert(s.threads[t2].ktop != sid && !s.threads[t2].abandoned.contains(sid));
                assert(s2.threads[t2] == s.threads[t2]);
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            frame_live_in(s2.threads[t2], s2, t2) by {
            assert(s.threads.dom().contains(t2));
            assert(frame_live_in(s.threads[t2], s, t2));
            assert(s2.threads[t2] == s.threads[t2]);
            match s.threads[t2].frame {
                Some(f) => {
                    assert(s.stacks.dom().contains(f.sid));
                    assert(s.stacks[f.sid].owner == t2);
                    assert(s.stacks[f.sid].state != ST_FREED);
                    assert(!ids.contains(f.sid)) by {
                        if ids.contains(f.sid) {
                            assert(owns(s, t, f.sid));
                            assert(owns(s, t2, f.sid));
                            assert(t == t2);
                        }
                    }
                    freed_map_entry(s.stacks, ids, f.sid);
                }
                None => {},
            }
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            s2.threads[t2].run == s2.threads[t2].ktop
            || s2.threads[t2].abandoned.contains(s2.threads[t2].run) by {
            assert(s.threads.dom().contains(t2));
            assert(run_owned(s));
            assert(s2.threads[t2] == s.threads[t2]);
            let rsid = s.threads[t2].run;
            assert(!ids.contains(rsid)) by {
                if ids.contains(rsid) {
                    assert(owns(s, t, rsid));
                    assert(owns(s, t2, rsid));
                    assert(t == t2);
                }
            }
            freed_map_entry(s.stacks, ids, rsid);
        }
        assert forall|sid: int| #[trigger] s2.stacks.dom().contains(sid) implies sid < s2.next by {
            assert(s.stacks.dom().contains(sid));
            assert(ids_fresh(s));
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies
            (s2.threads[t2].run == s2.threads[t2].ktop || s2.threads[t2].pinned) by {
            assert(pin_covers(s));
            assert(s2.threads[t2] == s.threads[t2]);
        }
        assert forall|t2: int| #[trigger] s2.threads.dom().contains(t2) implies frame_own_at(s2, t2) by {
            assert(frame_own(s));
            assert(s2.threads[t2] == s.threads[t2]);
        }
    }
}

// ── S2: no stack is both abandoned and ktop; no live stack is freed ─────
proof fn s2_no_stack_both(s: State)
    requires inv(s)
    ensures
        forall|t: int, sid: int| s.threads.dom().contains(t)
            && #[trigger] s.threads[t].abandoned.contains(sid) ==> s.threads[t].ktop != sid,
        forall|t1: int, t2: int| #[trigger] s.threads.dom().contains(t1)
            && #[trigger] s.threads.dom().contains(t2)
            && s.threads[t1].ktop == s.threads[t2].ktop ==> t1 == t2,
        forall|t: int| #[trigger] s.threads.dom().contains(t) ==>
            s.stacks[s.threads[t].ktop].state == ST_LIVE,
        forall|t: int, sid: int| s.threads.dom().contains(t)
            && #[trigger] s.threads[t].abandoned.contains(sid) ==> s.stacks[sid].state == ST_ABANDONED,
        forall|t: int, sid: int| #[trigger] owns(s, t, sid) ==> s.stacks[sid].state != ST_FREED,
{
    assert forall|t1: int, t2: int| #[trigger] s.threads.dom().contains(t1)
        && #[trigger] s.threads.dom().contains(t2)
        && s.threads[t1].ktop == s.threads[t2].ktop implies t1 == t2 by {
        assert(owns(s, t1, s.threads[t1].ktop));
        assert(owns(s, t2, s.threads[t1].ktop));
    }
}

// ── S1 witnesses: the exec/tick interleaving ───────────────────────────
pub open spec fn w0() -> State {
    State { stacks: Map::empty(), threads: Map::empty(), next: 100 }
}
pub open spec fn w1() -> State { birth(w0(), 5) }
pub open spec fn w2() -> State { pin(w1(), 5) }
pub open spec fn w3() -> State { exec_install(w2(), 5) }
pub open spec fn w4_racy() -> State { unpin_racy(w3(), 5) }
pub open spec fn w5_racy() -> State { tick_save(w4_racy(), 5, 64, true) }
pub open spec fn w6_racy() -> State { enqueue(w5_racy(), 5) }
pub open spec fn w4_ordered() -> State { unpin_switch(w3(), 5) }
pub open spec fn w5_ordered() -> State { tick_save(w4_ordered(), 5, 64, true) }
pub open spec fn w6_ordered() -> State { enqueue(w5_ordered(), 5) }
pub open spec fn w4_switched() -> State { exec_switch(w3(), 5) }
pub open spec fn w5_switched() -> State { unpin_racy(w4_switched(), 5) }
pub open spec fn w6_switched() -> State { tick_save(w5_switched(), 5, 64, true) }
pub open spec fn w7_switched() -> State { enqueue(w6_switched(), 5) }

/// The ff_run6 interleaving (goal4/ff_run6.debugcon.log:400-406): after the
/// morph installs the new stack but before the divergent iretq, an unpin lets
/// a tick save the OLD stack frame over stack_ptr. The thread is then queued
/// and the own-stack gate rejects it forever.
proof fn racy_unpin_window_breaks_s1()
    ensures
        inv(w3()),
        pin_covers(w3()),
        frame_own(w3()),
        inv(w4_racy()),
        !pin_covers(w4_racy()),
        inv(w6_racy()),
        !frame_own(w6_racy()),
        w6_racy().threads[5].ktop == 101,
        frame_sid(w6_racy(), 5) == 100,
        !gate(w6_racy(), 5),
{
    assert(inv(w0()));
    assert(pin_covers(w0()));
    assert(frame_own(w0()));
    // w1: birth allocates stack 100.
    birth_preserves(w0(), 5);
    assert(inv(w1()));
    // w2: pin.
    pin_preserves(w1(), 5);
    assert(inv(w2()));
    assert(pin_covers(w2()));
    assert(frame_own(w2()));
    // w3: install -- ktop := 101, rsp still on 100, pinned.
    exec_install_preserves(w2(), 5);
    assert(inv(w3()));
    assert(pin_covers(w3()));
    assert(frame_own(w3()));
    assert(w3().threads[5].ktop == 101);
    assert(w3().threads[5].run == 100);
    assert(w3().threads[5].pinned);
    // w4: racy unpin -- pin_covers dies here.
    unpin_racy_preserves_inv(w3(), 5);
    assert(inv(w4_racy()));
    pin_covers_fails(w4_racy(), 5);
    // w5/w6: the tick saves on `run` (= 100), then the thread is queued.
    tick_save_preserves_inv(w4_racy(), 5, 64, true);
    assert(inv(w5_racy()));
    enqueue_preserves_inv(w5_racy(), 5);
    assert(inv(w6_racy()));
    assert(frame_sid(w6_racy(), 5) == 100);
    assert(w6_racy().threads[5].ktop == 101);
    frame_own_fails(w6_racy(), 5);
    gate_rejects(w6_racy(), 5);
}

/// With the pin held until after the rsp switch (`unpin_switch`), the same
/// tick saves on the new stack: S1 holds.
proof fn ordered_unpin_window_keeps_s1()
    ensures
        inv(w3()),
        pin_covers(w3()),
        frame_own(w3()),
        inv(w4_ordered()),
        pin_covers(w4_ordered()),
        frame_own(w4_ordered()),
        inv(w6_ordered()),
        pin_covers(w6_ordered()),
        frame_own(w6_ordered()),
        gate(w6_ordered(), 5),
        frame_sid(w6_ordered(), 5) == 101,
{
    assert(inv(w0()));
    assert(pin_covers(w0()));
    assert(frame_own(w0()));
    birth_preserves(w0(), 5);
    pin_preserves(w1(), 5);
    assert(inv(w2()));
    exec_install_preserves(w2(), 5);
    assert(inv(w3()));
    assert(pin_covers(w3()));
    assert(frame_own(w3()));
    unpin_switch_preserves(w3(), 5);
    assert(inv(w4_ordered()));
    assert(pin_covers(w4_ordered()));
    assert(frame_own(w4_ordered()));
    tick_save_preserves(w4_ordered(), 5, 64, true);
    assert(inv(w5_ordered()));
    assert(pin_covers(w5_ordered()));
    assert(frame_own(w5_ordered()));
    enqueue_preserves(w5_ordered(), 5);
    assert(inv(w6_ordered()));
    assert(frame_sid(w6_ordered(), 5) == 101);
    gate_accepts_own_kernel_frame(w6_ordered(), 5);
}

/// The racy order is only dangerous when the unpin precedes the rsp switch:
/// switching first (`run := ktop`) and unpinning after is safe -- the window
/// is exactly `run != ktop && unpinned`.
proof fn switch_then_unpin_stays_owned()
    ensures
        inv(w5_switched()),
        pin_covers(w5_switched()),
        inv(w7_switched()),
        pin_covers(w7_switched()),
        frame_own(w7_switched()),
        gate(w7_switched(), 5),
        frame_sid(w7_switched(), 5) == 101,
{
    assert(inv(w0()));
    assert(pin_covers(w0()));
    assert(frame_own(w0()));
    birth_preserves(w0(), 5);
    pin_preserves(w1(), 5);
    exec_install_preserves(w2(), 5);
    assert(inv(w3()));
    exec_switch_preserves(w3(), 5);
    assert(inv(w4_switched()));
    assert(pin_covers(w4_switched()));
    assert(frame_own(w4_switched()));
    assert(w4_switched().threads[5].run == 101);
    assert(w4_switched().threads[5].ktop == 101);
    unpin_racy_preserves_inv(w4_switched(), 5);
    assert(inv(w5_switched()));
    assert(pin_covers(w5_switched()));
    tick_save_preserves(w5_switched(), 5, 64, true);
    assert(inv(w6_switched()));
    assert(pin_covers(w6_switched()));
    assert(frame_own(w6_switched()));
    enqueue_preserves(w6_switched(), 5);
    assert(inv(w7_switched()));
    assert(frame_sid(w7_switched(), 5) == 101);
    gate_accepts_own_kernel_frame(w7_switched(), 5);
}

/// `pin_covers` fails when a thread's rsp is off ktop while unpinned.
proof fn pin_covers_fails(s: State, t: int)
    requires
        s.threads.dom().contains(t),
        s.threads[t].run != s.threads[t].ktop,
        !s.threads[t].pinned,
    ensures !pin_covers(s)
{
    assert(!pin_covers(s)) by {
        if pin_covers(s) {
            assert(s.threads[t].run != s.threads[t].ktop ==> s.threads[t].pinned);
            assert(false);
        }
    }
}

/// `frame_own` fails when a saved frame is off ktop.
proof fn frame_own_fails(s: State, t: int)
    requires
        s.threads.dom().contains(t),
        has_frame(s, t),
        frame_sid(s, t) != s.threads[t].ktop,
    ensures !frame_own(s)
{
    assert(!frame_own(s)) by {
        if frame_own(s) {
            assert(frame_own_at(s, t));
            assert(false);
        }
    }
}

/// The own-stack gate rejects a foreign kernel-CS frame.
proof fn gate_rejects(s: State, t: int)
    requires
        s.threads.dom().contains(t),
        s.threads[t].queued,
        has_frame(s, t),
        frame_kernel_cs(s, t),
        frame_sid(s, t) != s.threads[t].ktop,
    ensures !gate(s, t)
{
    assert(!gate(s, t)) by {
        if gate(s, t) {
            assert(false);
        }
    }
}

/// The gate's positive direction: an own-stack frame (S1) with kernel CS passes.
proof fn gate_accepts_own_kernel_frame(s: State, t: int)
    requires
        s.threads.dom().contains(t),
        s.threads[t].queued,
        has_frame(s, t),
        frame_kernel_cs(s, t),
        frame_sid(s, t) == s.threads[t].ktop,
    ensures gate(s, t)
{
}

/// The gate's coverage limit: a USER-CS frame is admitted from any stack.
proof fn gate_ignores_user_frame_stack(s: State, t: int)
    requires
        s.threads.dom().contains(t),
        s.threads[t].queued,
        has_frame(s, t),
        !frame_kernel_cs(s, t),
    ensures gate(s, t)
{
}

// ── S3: exactly-once free ───────────────────────────────────────────────
/// The free list of a drop step has no duplicates and names no already-freed
/// stack: every id transitions non-FREED -> FREED exactly once here.
proof fn drop_first_free(s: State, t: int)
    requires inv(s), s.threads.dom().contains(t)
    ensures
        forall|sid: int| #[trigger] owns_set(s, t, sid) ==> s.stacks[sid].state != ST_FREED,
{
    assert(owner_wf_at(s, t));
}

/// A FREED stack stays FREED across any drop: no second free.
proof fn freed_stays_freed(s: State, t: int, sid: int)
    requires s.stacks.dom().contains(sid), s.stacks[sid].state == ST_FREED
    ensures drop_thread(s, t).stacks.dom().contains(sid),
        drop_thread(s, t).stacks[sid].state == ST_FREED
{
    let s2 = drop_thread(s, t);
    if s.threads.dom().contains(t) && s.threads[t].owned && !s.threads[t].queued
        && s.threads[t].run == s.threads[t].ktop
    {
        let ids = s.threads[t].abandoned.insert(s.threads[t].ktop);
        freed_map_entry(s.stacks, ids, sid);
    }
}

/// The owning drop frees every stack the thread names.
proof fn drop_frees_owned(s: State, t: int)
    requires inv(s), s.threads.dom().contains(t), s.threads[t].owned,
        !s.threads[t].queued, s.threads[t].run == s.threads[t].ktop
    ensures
        forall|sid: int| #[trigger] owns_set(s, t, sid) ==>
            drop_thread(s, t).stacks.dom().contains(sid)
            && drop_thread(s, t).stacks[sid].state == ST_FREED,
{
    let ids = s.threads[t].abandoned.insert(s.threads[t].ktop);
    assert forall|sid: int| #[trigger] owns_set(s, t, sid) implies
        drop_thread(s, t).stacks.dom().contains(sid)
        && drop_thread(s, t).stacks[sid].state == ST_FREED by {
        assert(s.stacks.dom().contains(sid));
        assert(ids.contains(sid));
        freed_map_entry(s.stacks, ids, sid);
    }
}

/// S4 in the drop step: the thread's frame lies on a stack this drop frees,
/// so the frame never outlives its stack.
proof fn drop_frees_frame(s: State, t: int)
    requires inv(s), s.threads.dom().contains(t), s.threads[t].owned,
        !s.threads[t].queued, s.threads[t].run == s.threads[t].ktop
    ensures match s.threads[t].frame {
        Some(f) => owns_set(s, t, f.sid),
        None => true,
    }
{
    assert(frame_live_in(s.threads[t], s, t));
    if has_frame(s, t) {
        let fsid = frame_sid(s, t);
        assert(s.stacks[fsid].owner == t);
        assert(s.stacks.dom().contains(fsid));
        assert(s.stacks[fsid].state != ST_FREED);
        assert(no_orphan(s));
        let t2 = choose|t2: int| #[trigger] s.threads.dom().contains(t2) && owns(s, t2, fsid);
        assert(owns_set(s, t2, fsid));
        if s.stacks[fsid].state == ST_LIVE {
            assert(s.threads[t2].ktop == fsid);
            assert(owner_wf_at(s, t2));
            assert(s.stacks[fsid].owner == t2);
            assert(t == t2);
            assert(s.threads[t].ktop == fsid);
        } else {
            assert(s.stacks[fsid].state == ST_ABANDONED);
            assert(s.threads[t2].abandoned.contains(fsid));
            assert(owner_wf_at(s, t2));
            assert(s.stacks[fsid].owner == t2);
            assert(t == t2);
            assert(s.threads[t].abandoned.contains(fsid));
        }
        assert(owns_set(s, t, fsid));
    }
}

/// S3 at quiescence: no threads left => every allocated stack was freed.
proof fn quiescent_all_freed(s: State)
    requires inv(s), s.threads.dom().is_empty()
    ensures forall|sid: int| #[trigger] s.stacks.dom().contains(sid)
        ==> s.stacks[sid].state == ST_FREED
{
    assert forall|sid: int| #[trigger] s.stacks.dom().contains(sid) implies
        s.stacks[sid].state == ST_FREED by {
        if s.stacks[sid].state != ST_FREED {
            assert(no_orphan(s));
            let t = choose|t: int| #[trigger] s.threads.dom().contains(t) && owns(s, t, sid);
            assert(!s.threads.dom().contains(t));
        }
    }
}

fn main() {}
} // verus!
