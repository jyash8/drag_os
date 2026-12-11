# stack-zero: live kernel-stack zeroing — lifetime audit (tasks.rs + frame.rs)

Evidence audited against: `/tmp/opencode/ffh_v10.log` PF (rip=0, cs=8,
tid14/pid6 FF main) + coordinator PF-STK analysis (live thread's kernel
stack zeroed from rsp+0x40 upward). Mechanism consistent with evidence:
stack block freed to buddy, reallocated, `alloc_zeroed` memset — i.e. a
free-while-live or double-handout. This audit traces every candidate in
the owned globs. **No free-while-live is provable in tasks.rs/frame.rs;
no code change made.** Residuals flagged at the end.

## 1. Alloc sites (zeroing)

- `alloc_kernel_stack` tasks.rs:70-77: `alloc_zeroed(69632, align16)`,
  canary at base, returns top. `alloc_syscall_stack` tasks.rs:84-93:
  same shape (53248B), **zero callers tree-wide** (dead; every thread has
  `syscall_stack_top=0`, single-stack model).
- 69632B > slab max class (2048) → buddy direct: slab.rs `buddy_alloc`
  (:372) `alloc_pages(17)` → order-5 block, HHDM ptr; `alloc_zeroed`
  default memset is the zeroing agent *if* a live block is re-handed-out.
- No shared/static fallback: alloc failure → null → assert panic
  (tasks.rs:73). Double ownership by allocation-site construction: none
  found — every `Thread::new` caller (proc.rs clone/clone3/fork paths,
  register_exec_thread tasks.rs:1537, kthread_spawn tasks.rs:223) pairs
  with a fresh `build_*_kernel_stack` alloc; stacks_owned=true only in
  `Thread::new` (tasks.rs:1165), value clones carry false (:1088) and no
  prod site wraps a value clone in a handle.

## 2. Thread::drop paths — who can be last-Arc while live?

`Thread::drop` (tasks.rs:1582-1633) frees both stacks by recomputed base
(top −69632/−53248, range+align guard). It runs only on last
`Arc<SpinLock<Thread>>` drop. Every strong holder audited:

- **CPU slot**: `slot.current: Option<ThreadHandle>` (smp.rs:85) is the
  only writer funnel `install_current_atomic` (smp.rs:284-310; atomic
  store before slot assignment drops old). Every dispatch funnel installs
  before iretq: timer paths, `run_thread_on_core` (smp.rs:1918), exit
  funnel `set_current_thread(Some(next))` (tasks.rs:2581 Ok arm, :2612
  Err arm; STOPPED arm enqueues instead :2597; None arm idles: locals
  abandoned, never dropped — verified drop-before-divergent-call does
  not occur, host rustc probe). `take_current_atomic` (smp.rs:316)
  nulls the raw atomic first; taking tick frames hold the local clone
  across the whole tick.
- **Run queue**: intrusive RB tree holds raw node ptrs; `rq_self`
  (tasks.rs:992) is the strong self-ref set at enqueue
  (sched_rq.rs:265) and cleared only *after* erase in pick_next
  dispatched (:393) and non-Runnable (:340, local clone `h` held) and
  remove() (:418, owner-tag checked). Enqueue CAS gate links exactly
  once; pick returns a clone+forget handle to the dispatcher.
- **SCHEDULER heap**: `RunQueueEntry.thread` strong (sched.rs:519), but
  prod `enqueue` reroutes to per-CPU RQs (sched.rs:561); heap is
  legacy-empty (only deferred-stopped pushback inside its own pick,
  :595-637, ownership manual and balanced).
- **Wait queues**: strong `VecDeque<ThreadHandle>` ×10
  (tasks/wait.rs:4-11) + timer wheel map (time.rs:20) + socket queues.
  Wake paths pop_front then either enqueue (transfer), keep (repush),
  or drop-if-unclaimed — unclaimed ⟹ pending already cleared by a
  claimer/running owner, i.e. slot/rq_self/map still hold it.
- **Process::threads map** (tasks.rs:506): inserted before runnable on
  every clone path; removed only at own exit (tasks.rs:1956), group
  exit (:1962, clones captured to `siblings_to_kill` first), exec purge
  (proc.rs:1391, handles captured to `sibling_handles` first :1384).
- **Parked kthreads**: only ref is IO_WAIT_QUEUE entry or rq_self;
  spawn transfer verified (tasks.rs:219-235: enqueue sets rq_self
  before local handle drops). Purge/wake sweeps never drop an
  IoWait entry without enqueue (CAS refuses Dead link; entry drop then
  frees a verifiably dead thread only).

Purge/exit/exec returning-path drops (pick_next non-Runnable `h`,
remove() rq_self clear, wake-sweep unclaimed pops, wheel expiry,
wait4 Process drop→map) all dispose of threads that are Dead,
already-claimed elsewhere, or still slot/rq/map-held. Sibling
handles in exec/group-exit frames are *abandoned* at the divergent
switch (leaked count), so purged siblings' stacks leak, never free.

## 3. Exec morph (read-only context, proc.rs)

`kernel_stack_top` overwritten OLD→NEW mid-syscall (proc.rs:1622-1625);
execution continues on OLD stack until `switch_to_stack_and_iretq(frame)`
(proc.rs:~1688). Verified: no Drop of the old stack can occur — the
owning Thread object is the same Arc (slot + local `t`), its top now
names NEW, so drop frees NEW only; OLD block stays ALLOC-marked buddy
(leaked, ~68KiB/exec). `sibling_handles` dropped only on the
load-failure *return* path, where dead-class siblings are provably
never dispatched again (Dead CAS gate + pick erases non-Runnable).
Tick in the morph window overwrites `stack_ptr` with the old-stack
frame (smp.rs:741) — dispatch-shape issue owned by exec-dispatch, not
a lifetime free.

## 4. Buddy/PCP reuse accounting (frame.rs, slab.rs)

- Stack free: Thread::drop → global dealloc → slab routes by layout to
  `buddy_dealloc` (slab.rs:387, pages=17 recomputed identically),
  **not** put_page (stacks have no PTE refs; refcount 1 = buddy owner).
  `dealloc_pages` (frame.rs:1324) panics on rc>1, in_pcp, or
  double-free (state≠ALLOC, coverage-complete at 2GiB: NPAGES=max_pfn).
- `alloc_buddy_count` marks only `count` of 2^order pages ALLOC
  (frame.rs:1021); order-5 tail pages stay RESERVED through free and
  are marked correctly on any re-take (split heads get FREE via
  push_block :881). Coalesce (remove_block) keys on head meta only.
- PCP: refill take+mark under FRAME lock; pop stores ref=1 before
  in_pcp=0; free claims in_pcp by CAS before ref=0; drain clears
  residency before coalesce. Cross-CPU free-to-foreign-PCP is
  CAS-single-winner. put_page (frame.rs:220) ignores non-ALLOC,
  PCP-resident, and device-owned frames; ref_dec is
  decrement-if-positive. No double-handout constructible in the
  inspected core; single-threaded invariants (list/count/meta
  agreement, split partition, carve disjointness incl. meta_range and
  exclusions) all check out by inspection.

## Residuals (not proven here; outside owned globs or unproven)

1. **Generation-blind sole-ref put (frame.rs put_page/ref_dec):** a
   stray duplicate put from a *previous* teardown generation landing
   after a frame is freed+realloc'd+PCP-popped would decrement the new
   owner's sole ref 1→0 and let the stray caller free a live frame
   (the EXECBURST class in STATUS.md). Trigger requires a duplicate
   put in space.rs teardown — destroy-fix (81229bf) closed the
   device-frame instance; a tree-wide proof either way is space.rs
   territory, not tasks.rs/frame.rs stack lifetime.
2. Morph-window tick `stack_ptr` overwrite (smp.rs:741): dispatch
   correctness, exec-dispatch unit.
3. IO_WAIT_QUEUE missing from purge/exit-tail retain lists
   (wait.rs purge :460s, tasks.rs exit tail :2432s): entries leak
   (safe direction), already flagged by blk-wake.

## Verdict

No lifetime hole provable in `tasks.rs` stack alloc/drop or
`frame.rs` buddy/PCP reuse accounting; no code changed. The observed
zeroing is not explained by a tasks.rs last-Arc free (all transfers
above hold a strong ref or leak-count) — most consistent remaining
mechanism is residual 1 (exec-storm teardown puts), next step for the
space.rs owner. Base tree verified: `cargo run -p tools -- build-kernel`
PASS (release, pre-existing warnings only). No QEMU per brief.
