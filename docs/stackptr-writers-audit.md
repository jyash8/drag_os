# stack_ptr writers — cross-CPU window audit (tasks.rs owned)

Evidence: ffh_v10/v11b garbage-RIP (0, cs=8) panics at exec moments;
stack-zero audit (docs/stack-zero-audit.md) proved lifetime/drop side
sound. This audit enumerates every `Thread.stack_ptr` writer and
adjudicates cross-CPU races on the VALUE. Tree-wide grep
(`\.stack_ptr\s*=`, `stack_ptr:`, whole-struct installs) at HEAD
1aa12f4: exactly two post-construction field writes exist.

## Writer table

| # | Site | Value written | CPU | Locks held | Ownership at write |
|---|------|---------------|-----|------------|--------------------|
| 1 | smp.rs:741 tick save `current.lock().stack_ptr = current_stack_ptr` | interrupted RSP (after 15-GPR save in naked timer/yield handlers, time.rs) | CPU owning the interrupted thread | CPUS[k] for whole tick (`cpu_slot`, smp.rs:723) + Thread.lock momentarily (spinlock: cli on acquire); IF=0 (interrupt gate) | Thread just `take_current_atomic`'d from OWN slot (smp.rs:725, `current_data` nulled first). Write runs before any park/enqueue in same tick |
| 2 | same site via yield: time.rs:617 `yield_rust_handler` <- int 0x81 from `block_current_thread` (tasks/wait.rs:1334 `sti;int 0x81`) | same | same (only CPU running the thread can yield it) | same | `pending_block` set by running thread itself via own CPUS slot (wait.rs:1358); tick consumes it |
| 3 | proc.rs:1638 exec morph `t.lock().stack_ptr = frame` | `frame` = new kernel_stack_top - THREAD_FRAME_SIZE (build_child_kernel_stack proc.rs:1563) | exec CPU (`t` = own `current_thread()`) | Thread.lock per field (proc.rs:1637-1640 separate guards; IF restored between) | Self only. `kernel_stack_top=NEW` next line; `set_current_thread(Some(t))` reinstalls own slot (proc.rs:1651) |
| 4 | tasks.rs:1142 `Thread::new` field init (param `stack_ptr`) | caller-supplied base | constructing CPU (parent / spawner / boot) | none needed (value pre-publication) | clone children proc.rs:702/800/928 (frame contents built in build_child_kernel_stack tasks.rs:97 BEFORE Thread::new), kthreads tasks.rs:223, register_exec_thread tasks.rs:1537 (`0` sentinel, current-only on boot CPU) |
| 5 | tasks.rs:1064 `Clone` copy `stack_ptr: self.stack_ptr` | snapshot | any | — | Value clones only; no prod site installs a value clone (see V7) |
| 6 | (non-write) installs: smp.rs:309 `slot.current = h` via `install_current_atomic`; tasks.rs:1287 `set_current_thread` | Arc identity only, field untouched | owning CPU only (slot + `current_data` cell both own-indexed, smp.rs:284-310) | CPUS[own] | Installs only own taken current, pick-unlinked next, or own-current write-backs |

Frame-CONTENTS writers at `stack_ptr` (never the field): `deliver_pending`
tasks.rs:3259ff (rewrites ctx to handler under caller-held Thread.lock);
`sys_rt_sigreturn` sig.rs:87-118 (builds at kernel_stack_top-FRAME, own
thread, divergent switch); ptrace SETREGS misc.rs:1425ff via snapshot `sp`
from `ptrace_tracee_stack` misc.rs:2179 (Stopped-only guard :2174).
Readers: `resume_with_signals` tasks.rs:3459 (under caller Thread.lock),
`resume_frame_usable` smp.rs:680, exit funnel tasks.rs:2525, PF/NMI diag
interrupts.rs:253/878/926, ptrace misc.rs:2179-2192 — all under Thread.lock
except raw `data_ptr()` reads of id/sched_state only (sched_rq pick).

## Race verdicts

V1 Tick-on-current invariant HOLDS. Tick takes only its own slot's current
(smp.rs:725), saves stack_ptr (741), THEN parks (wait queues; Sleeping via
try_sleep CAS) or enqueues (rq_push: sched_state CAS Running->Runnable +
link under RQ[k] lock, sched_rq.rs:171) or resumes in place. Cross-CPU
ownership transfer happens ONLY at pick/steal unlink: `pick_next` /
`steal_min` (=pick_next, sched_rq.rs:296/431) erase the node under the
victim RQ lock, clear rq_self, force Running+ON. A peer tick therefore
writes stack_ptr only for a thread it exclusively picked. Steal in the
rq_push->pick window on the owner CPU: peer resumes the already-saved
timer frame (kernel stack is HHDM-shared; CR3/FS/GS/rsp0 set from Thread
fields at dispatch) and owner installs only its own pick result — single
ownership preserved. Wake paths: enqueue CAS is the single-link gate;
Running targets get WAKE_PENDING, never a second link. Every park path is
preceded in the same tick by the 741 save, so no dispatched frame is stale.

V2 Exec morph window (proc.rs:1638 + tail to switch proc.rs:1701):
brief premise refined. At the morph instant M is Running+ON, rq_self=None,
current only on exec CPU, siblings purged — NOT enqueued. BUT during the
IF=1 tail (print/flush_tlb waits/destroy slices) an own-CPU tick can fire,
clobber the field with the live OLD-stack timer frame, and (preempt branch
smp.rs:1400ff; MIN_RUN 750us easily exceeded by exec) enqueue M; a peer
steal may then dispatch M resuming the tail on the old stack. Adjudicated
BENIGN for the field value: every dispatch resumes the saved live frame;
the final divergent `switch_to_stack_and_iretq(frame)` uses the local
`frame`, not the field; old stack is leaked-not-freed (kernel_stack_top
already NEW, Drop frees NEW only — stack-zero audit SS3);
`resume_frame_usable` shape-only gate admits it deliberately (smp.rs:668).
1638 itself is a self-write under Thread.lock; peer tick writes M only
after unlink transfer (V1). Residual risk is frame CONTENTS lifetime on
the old stack (syscall-frame / duplicate-put units), not field ownership.
Belt-and-suspenders (cli across tail in proc.rs, or kernel-CS preempt
guard in smp.rs) would touch files outside this unit — not done.

V3 Signal delivery: NO stack_ptr write anywhere in the path.
`resume_with_signals` (tasks.rs:3448) reads `sp = t.stack_ptr`, calls
`deliver_pending` which rewrites ctx CONTENTS at sp (handler rip/rsp/args)
+ sigmask under the dispatcher-held Thread.lock, returns Ok(sp) unchanged.
Called only by dispatch funnels owning the pick-unlinked thread (tick
smp.rs, idle run_thread_on_core smp.rs:1888, exit funnel tasks.rs:2600) —
no concurrent peer tick save is possible (not peer-current/linked; a peer
741 would also block on Thread.lock). `deliver_self_signal_sync`
(tasks.rs:3065): own thread, local frame array, divergent switch.
`rt_sigreturn`: does NOT update the field (stale until next tick) —
harmless: every re-dispatchable transition is preceded by tick save 741.

V4 First dispatch: child frame contents + Thread::new(base) complete
before threads-map insert and before enqueue publish (proc.rs:687->702->
723 insert ->771 push_back->rq_push CAS New->Runnable). Field already
correct if a peer locks it via p.threads in the insert->enqueue gap.
register_exec_thread 0-sentinel is current-only; first tick saves before
any preempt (741 unconditional incl. yield path); pick gate rejects 0.

V5 Exit funnel (tasks.rs:1936ff): no stack_ptr write. Dying thread:
set_current_thread(None), never enqueued, field frozen at last tick save,
unreachable by any writer. `next` via SCHEDULER.pop_front = local RQ
exclusive pick (sched.rs:639); field read under lock (tasks.rs:2525).
Exit-tail wake_midpark is clear-only pending_block precisely to avoid
take+enqueue-before-save (tasks.rs:2495ff).

V6 Ptrace: value READ only (misc.rs:2179 snapshot under lock; lock dropped
before contents use — contents-race caveat for SETREGS on a Stopped
tracee, whose field is frozen by park tick-save; not a value race).

V7 Value-clone writeback (AGENTS SS5) inapplicable here: `current_thread()`
returns ThreadHandle (Arc<SpinLock<Thread>>, tasks.rs:1219), so all
`set_current_thread(Some(t))` write-backs carry Arc identity and field
mutations go through the shared lock. Zero prod `.lock().clone()`
thread-value sites (grep-verified); Clone copy (tasks.rs:1064) is
construction-time only.

## Conclusion

No proven cross-CPU/race writer of `Thread.stack_ptr`; NO code changed
(tasks.rs untouched, build-kernel N/A per brief conditional). The ffh
rip=0 signature is not explained by field-value races: the faulting sp is
a plausible kernel-stack address with zeroed CONTENTS, pointing at the
frame-lifetime/contents units (syscall-frame, duplicate-put), consistent
with stack-zero audit residuals.
