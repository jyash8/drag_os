# Packed sched_state + exec-in-place hardening — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.
>
> Execution method supplied by user: native, this session.

**Goal:** Replace DragOS's split scheduler truth (`pending_block` claim + `queued` AtomicBool + CPUS.current + queue membership) with Ferrite's single packed atomic state word, and finish exec-in-place hardening (no phantom thread, siblings erased+dead).

**Architecture:** `Thread.sched_state: AtomicU32` packs `(State, on_cpu)` exactly as Ferrite (`task/mod.rs:39-56`): State New=0 Runnable=1 Running=2 Sleeping=3 Dead=5 (Stopped=4 reserved, unused), on_cpu OFF=0 ON=1 WAKE_PENDING=2 in bits 8+. `sched_rq::enqueue` becomes the single CAS gate (Wake mode: Sleeping/New→Runnable wins, Running→set WAKE_PENDING; Preempt mode: Running/New→Runnable wins). `pick_next` transitions Runnable→Running+ON. Park branch consumes WAKE_PENDING (no park) or transitions to Sleeping at fallthrough. `pending_block` stays as *payload* (which queue/deadline/uaddr for selective wakes) but no longer gates enqueues. Exec: `sys_execve` already morphs in place; boot-path phantom enqueue already removed (Task 0); purge additionally erases siblings from RQ trees and marks them Dead; tick/idle dispatch refuses Dead.

**Tech Stack:** Rust freestanding kernel, `x86_64-unknown-none`, nightly. Build gate: `cargo run -p tools -- build` (FULL build). Canaries: timer_probe, demand_probe, proc_sys_probe. Target: firefox_headless --gl --verbose (150s cap).

**Spec:** Ferrite reference `/tmp/opencode/ferrite-ref/kernel/src/task/{mod.rs,sched.rs,exec.rs,wait.rs}`.

## Global Constraints

- AGENTS.md invariants: lock order SCHEDULER → CPUS[k] → wait queues → process.lock() (§1); mm_lock outermost for mm, never under FRAME_ALLOCATOR/process.lock. Never block in tick context. Every `unsafe` block carries a safety comment.
- `Thread` value clones (via `current_thread()`) are snapshots — `sched_state` must only be accessed on the real object via `ThreadHandle::data_ptr()` or under `t.lock()`, never through a value clone.
- Temp files/artifacts under `/tmp/opencode/` only. Never build while QEMU runs; kill by PID, never `pkill -f qemu`.
- Keep the uncommitted RAWSPIN-DIAG spinlock patch through testing; revert `spinlock.rs` at the end (Task 5).

## Review Focus

1. Wake-while-running (WAKE_PENDING) consumed at park branch AND cleared on preempt-enqueue — a set bit that survives into a later park causes a lost park (busy recheck loop in caller) — pinned by timer_probe (nanosleep/futex timeouts) + demand_probe.
2. Exec-thread first tick: state is New while running (installed without pick) — park/enqueue must accept New→Sleeping/Runnable; pinned by canaries (boot execs pid1, shell execs).
3. Stopped (job-control) candidates: picked (→Running) then re-enqueued (→Runnable) — must not lose WAKE_PENDING semantics; pinned by proc_sys_probe.
4. Dead sibling dispatched after exec purge — must be skipped at pick and exit at tick-current check; pinned by demand_probe (fork/exec churn) + FF clone bursts.
5. DEAD transition racing wake CAS (wake arrives as thread exits) — CAS loop must treat Dead as terminal return, never resurrect; pinned by FF runs (signal/exit storms).

---

### Task 0: Boot-path phantom enqueue removal (already done, commit it)

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (`register_exec_thread`, old_t enqueue block deleted)

- [ ] **Step 1:** Verify diff is exactly the enqueue-block deletion + comment.
- [ ] **Step 2:** Canaries already green (timer/demand/proc_sys, this session). Commit:
  `git commit crates/kernel/src/tasks.rs -m "exec: boot path no longer enqueues phantom pre-exec thread"`

### Task 1: sched_state field + helpers

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (Thread struct ~L880, Clone ~L983, Thread::new ~L1024)
- Modify: `crates/kernel/src/sched_rq.rs` (state helpers near top)

**Interfaces:**
- Produces: `Thread.sched_state: AtomicU32`; consts `ST_NEW/ST_RUNNABLE/ST_RUNNING/ST_SLEEPING/ST_DEAD`, `OC_OFF/OC_ON/OC_WAKE_PENDING`; `pub fn pack_state(st:u32, oc:u32)->u32`, `state_of(t:&ThreadHandle)->u32`, `on_cpu_of(t:&ThreadHandle)->u32`, `force_state(t:&ThreadHandle, st:u32, oc:u32)`, `clear_wake_pending(t:&ThreadHandle)`, `mark_dead(t:&ThreadHandle)` in sched_rq.rs. Access via `unsafe { &*t.data_ptr() }` with SAFETY comment (handle is live: caller holds Arc).

- [ ] **Step 1:** Add field after `queued` (keep `queued` this task), init `pack_state(ST_NEW, OC_OFF)` in `Thread::new`, clone copies `load(Relaxed)`.
- [ ] **Step 2:** Add helpers. `clear_wake_pending`: CAS loop clearing WAKE_PENDING bit preserving state/on_cpu.
- [ ] **Step 3:** Build. Expected: warnings only (unused helpers ok with #[allow(dead_code)] if needed — prefer pub so no warning).

### Task 2: sched_rq enqueue/pick/remove on the state word

**Files:**
- Modify: `crates/kernel/src/sched_rq.rs` (enqueue ~L43, pick_next ~L104, remove ~L166)
- Modify: `crates/kernel/src/sched.rs` (`rq_push(cpu,t)` → `rq_push(cpu,t,preempt:bool)`; wake_to_local passes false, Scheduler::enqueue + push_front pass true)

**Interfaces:**
- Produces: `pub fn enqueue(&mut self, t:&ThreadHandle, preempt:bool)`; `rq_push(cpu:usize, t:&ThreadHandle, preempt:bool)`.

- [ ] **Step 1:** Rewrite enqueue CAS:
  - loop load raw; match (st,oc):
    - `(NEW|SLEEPING, OFF)` → CAS to `(RUNNABLE, OFF)`; won→insert tree (contains-guard kept as backstop: if contains, return — state already Runnable consistent); lost→retry.
    - `(RUNNABLE, _)` → return (already queued).
    - `(RUNNING, ON)` → if preempt { CAS→(RUNNABLE,OFF) won→insert; lost→retry } else { CAS set WAKE_PENDING bit; return }.
    - `(RUNNING, OFF)` → treat as ON case (defensive).
    - `(RUNNING, WAKE_PENDING)` → preempt? CAS→(RUNNABLE,OFF) insert : return.
    - `(DEAD, _)` → return.
  - SLEEPING with oc!=OFF shouldn't occur; CAS→Runnable regardless of oc except WAKE_PENDING keep? Normalize: won transition target always `(RUNNABLE, OFF)`.
- [ ] **Step 2:** pick_next: after erase+chosen, replace `queued.store(false)` with `force_state(chosen, RUNNING, ON)` wrapped as handle clone first (need handle: build clone `out` before transition, transition via &out). Also skip Dead entries: in scan loop, if st==DEAD { erase cand; continue with next } — careful: loop restructure minimal: check dead before stopped check, erase and advance (if cand was fallback candidate... fallback only set for non-stopped; dead check first so fallback never dead).
  - Implementation detail: read `(stopped, vr, nice)` already via data_ptr; extend tuple with state.
- [ ] **Step 3:** remove(): erase + `mark_dead(t)` (replace queued store).
- [ ] **Step 4:** Build + host check if `cargo test -p kernel` runnable (it is not freestanding-friendly; skip if fails pre-existing).

### Task 3: park branch consumes WAKE_PENDING; Sleeping at fallthrough

**Files:**
- Modify: `crates/kernel/src/smp.rs` (`timer_tick_on_core` park branch ~L620-870)

**Interfaces:**
- Consumes: Task 1 helpers via `crate::sched_rq::*`.

- [ ] **Step 1:** After `let pending = current.lock().pending_block;` add: if `on_cpu_of(&current)==OC_WAKE_PENDING` { `clear_wake_pending(&current)`; `current.lock().pending_block=None`; treat as None } — restructure: `let pending = if wake_pending {...; None} else { pending };` then existing `if let Some(target)` / else-preempt works unchanged.
- [ ] **Step 2:** Before park match, `let parked_handle = current.clone();` (only needed if pending Some). After match block ends (before `if let Some(mut next) = queue.pop_front()` fallthrough ~L858): `crate::sched_rq::force_state(&parked_handle, ST_SLEEPING, OC_OFF);` guarded by `if pending.is_some()` — but pending moved into match as `target`; use a bool captured before match.
- [ ] **Step 3:** Resume arms (pop_back+`pending_block=None` returns): insert `crate::sched_rq::clear_wake_pending(&resumed);` after each such clear inside park region (scripted insert, count occurrences first).
- [ ] **Step 4:** Build.

### Task 4: exit → Dead; delete queued flag

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (exit_thread_internal entry; Thread field/clone/new delete `queued`)
- Modify: `crates/kernel/src/arch/sync/spinlock.rs` (TEMP-DIAG print uses g.queued → sched_state load)

- [ ] **Step 1:** At `exit_thread_internal` start (before any lock): `crate::sched_rq::mark_dead(&current_handle)` — obtain handle via current_thread() (it returns clone handle? check signature: returns Option<ThreadHandle> clone of Arc — data_ptr refers to real object ✓). Place before PROCESS_TABLE manipulation; ignore errors (no current = boot thread exit path? still fine if None).
- [ ] **Step 2:** Delete `queued` field + clone + new inits. Fix spinlock diag print: replace `g.queued.load(...)` with `g.sched_state.load(Relaxed)` formatted `state={:#x}`.
- [ ] **Step 3:** Build. Grep `queued` across kernel/src — expect only comments (update the sched_rq.rs header comment + tasks.rs doc comment).

### Task 5: exec purge hardening (RQ erase + Dead + dispatch refusal)

**Files:**
- Modify: `crates/kernel/src/tasks/wait.rs` (`purge_threads_from_queues` ~L262)
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` (capture sibling handles before threads.remove ~L1430)
- Modify: `crates/kernel/src/smp.rs` (tick current Dead check after take ~L586)

**Interfaces:**
- Consumes: `sched_rq::mark_dead`, `SchedRunQueue::remove` (Task 2: erase+Dead).

- [ ] **Step 1:** sys_execve_path: collect `sibling_handles: Vec<ThreadHandle>` from `old_p.threads` values for ids before removing; pass to purge (change signature to `purge_threads_from_queues(ids, handles)` or new fn `purge_thread_handles`). Keep ids-based queue retains.
- [ ] **Step 2:** purge: for each handle { `mark_dead(handle)`; for cpu in 0..MAX_CPUS { if let Some(mut rq)=RQS[cpu].try_lock() { rq.remove(handle) } } } — SCHEDULER held by caller-side retain first (existing locks SCHEDULER internally — check purge's own SCHEDULER.lock() usage: it locks SCHEDULER for retain; do RQ removal inside same fn after retain, lock order SCHEDULER→RQ ✓; try_lock RQ to avoid blocking if a tick holds it briefly (tick will then pick Dead and skip per Task 2 pick_next Dead-erase) — either path consistent).
  - sched_rb erase absent-node safety: verify `tree.erase` on non-member is no-op (read sched_rb.rs erase); if not, guard with `contains` check inside remove().
- [ ] **Step 3:** smp tick: after `current` taken and stack_ptr saved (~L592), if `state_of(&current)==ST_DEAD` { drop(queue); drop(cpu_slot); set_current_thread(Some(current)); exit_current_thread(0); } — exit_current_thread is `-> !`. Mirror existing Err(code) dispatch pattern in same fn. NOTE ordering: fpu_save/account before check is harmless; place check right after take() to avoid accounting a corpse (preferred).
- [ ] **Step 4:** Build + canaries (timer/demand/proc) + one ptrace-user report? ptrace_probe if fast.

### Task 6: verify, clean diag, docs

- [ ] **Step 1:** FF runs ×3 (150s): expect no RAW SPIN DEADLOCK, reduced/no early hang, guest progress into MOZ phase. demand_probe ×3 (COW_CONC hang rate).
- [ ] **Step 2:** Revert spinlock.rs diag (`git checkout crates/kernel/src/arch/sync/spinlock.rs`) — wait: diag also added holder_rsp field/stores; full revert restores pre-diag. Rebuild + timer canary.
- [ ] **Step 3:** AGENTS.md §1 add sched_state invariant bullet (one CAS truth; enqueue modes; WAKE_PENDING consumption sites). STATUS.md update (focus/broken/next). Commit series.

### Task 7: vmalloc frame recycling (allocator deviance, fold-in)

**Files:**
- Modify: `crates/kernel/src/memory/vmalloc.rs` (bump allocator → tracked allocations)

**Interfaces:**
- Consumes: buddy `FRAME_ALLOCATOR.alloc_pages/dealloc_pages` (pow2 chunks).

- [ ] **Step 1:** Track each vmalloc allocation's buddy chunk list (`BTreeMap<va,(phys,pages,Vec<(addr,pages)>)>` under the vmalloc lock). Alloc decomposes the request into pow2 chunks (largest-aligned-first, matching buddy split order) so free is an exact reversal.
- [ ] **Step 2:** `vfree`: unmap VA (existing), then `dealloc_pages` each chunk (existing frames currently leak — documented deviation from Ferrite `mm/frame.rs` vmalloc which returns frames to the buddy).
- [ ] **Step 3:** Build + canaries. No Verus pin impact (vmalloc not in the 40 pins; verify with `scripts/verify-verus-pins.sh`).

### Task 8: Buddy PageMeta + deferred carving (integrated per user 2026-12-10)

Sequencing: implement AFTER Tasks 5+6 (sched_state verified in FF) and
Task 7+FF re-check, so failures bisect cleanly. FrameAllocator API
(`alloc_pages`/`dealloc_pages`) unchanged; MAX_ORDER stays 16 (256MiB
heap carve) — no Verus pin changes expected (`buddy.rs` model already
abstracts order/state; re-run `scripts/verify-verus-pins.sh` + buddy.rs).

**PageMeta (replaces PAGE_REFS bitmap + in-frame magic):**
- `#[repr(C)] struct PageMeta { order: u8, state: u8 }` (2B), static
  array `PAGE_META: [PageMeta; 1<<21]` (4MiB .bss, 8GiB coverage —
  same coverage as today's REF_PAGES bitmap; beyond = unguarded).
  States: FREE=0 (valid only at free-block head, `order` meaningful),
  ALLOC=1 (any page in an allocated block), RESERVED=2 (excluded /
  deferred / interior-of-free-block).
- `init`: mark all covered pages RESERVED, then decomposition marks
  free-block heads FREE+order. Excluded ranges stay RESERVED (initrd
  adopt-on-first-free checks RESERVED+adopt range, as today).
- Freelist links remain intrusive (next@0, prev@8 — Ferrite `Link`
  shape); offset-16 FREE_MAGIC deleted. `push_block`: set meta
  (order, FREE). `pop_block`: head meta → ALLOC. `remove_block`
  (coalesce probe): require `meta.state==FREE && meta.order==order`.
- `alloc_pages`: per-page guard via meta.state (panic unless
  RESERVED/FREE-interior... precisely: panic if ALLOC; set ALLOC).
  `dealloc_pages`: panic unless ALLOC (or RESERVED+adopt); set pages
  RESERVED, then coalesce/push sets head FREE+order.

**Deferred carving:**
- Buddy gains `deferred: [(u64,u64); 128]` phys ranges + count.
- `init`: decompose usable-minus-excluded segments (extract existing
  decompose loop into `decompose_range(start,end)`) until cumulative
  decomposed ≥ 512MiB (covers 256MiB heap carve + early allocs);
  remaining segments deferred whole (cap 128; overflow segments
  decomposed eagerly, as Ferrite).
- `alloc_pages`: on miss with deferred non-empty, carve ≤64MiB from
  the first deferred segment overlapping... any segment (decompose
  carved span; leftovers stay deferred), retry search; loop until
  found or deferred empty. Known limit (document): post-boot
  alloc_pages >64MiB may OOM despite deferred RAM if no single carved
  block aligns — heap carve at boot is pre-deferral so unaffected.
- `free_frames()` stats include deferred pages (Ferrite parity).

**Interfaces:**
- No API changes. `DmaBuf` zeroing stays (intrusive Link words still
  clobber free-frame heads — same as Ferrite; zeroing is driver-side).

- [ ] **Step 1:** PageMeta array + state constants; init marking.
- [ ] **Step 2:** push/pop/remove_block via meta; delete FREE_MAGIC,
  PAGE_REFS/ref_get/ref_set.
- [ ] **Step 3:** alloc/dealloc guards via meta (+adopt path).
- [ ] **Step 4:** Build + canaries + demand×3.
- [ ] **Step 5:** Deferred ranges: decompose_range extraction,
  init threshold, carve-on-miss in alloc_pages, stats.
- [ ] **Step 6:** Build + canaries + FF×2 + verify-verus-pins + buddy.rs.

## Wave 2 — Ferrite remainders (user-approved 2026-12-10: "Take all these")

Execution order: Task 6 FF verdict (COW clear-flush) → Task 9 →
Task 7 → Task 10 → Task 11 → Task 12 → Task 13 → Task 14 → Task 8 →
Task 6 finish (diag revert + docs). Each task: build + canaries +
commit before the next. Ferrite refs under `/tmp/opencode/ferrite-ref`.

### Task 9: Robust futex walk at thread exit
- Ferrite: `task/futex.rs:201 exit_robust_list`; user list nodes
  `{next, futex}`; on death mark word `FUTEX_OWNER_DIED|value`,
  wake one waiter.
- Ours: `sys_set/get_robust_list` are no-op stubs (`misc.rs:73`);
  add `Thread.robust_list: Option<u64>` (mirror `clear_child_tid`),
  store on set, walk in `exit_thread_internal` (before teardown
  frees the mm; reads user words via current mm). Use uaccess
  helpers once Task 10 lands; until then existing volatile reads
  under mm-read (exit path holds mm write — safe).

### Task 10: uaccess fixup copies (E+F)
- New `memory/uaccess.rs` mirroring Ferrite `mm/uaccess.rs`:
  `rep movsb` stub with fixup labels + SMAP `stac/clac`;
  `copy_from_user` (fault-in, EFAULT on unfixable),
  `copy_from_user_nofault`, `copy_to_user`, partial variants,
  `copy_runs_nofault` (SG scatter, one stac/clac),
  `u32_cmpxchg_user` (futex words), `clear_user`.
- PF handler: if fault RIP in fixup range → return via fixup
  stub semantics (rax = bytes-not-copied / rcx remaining) instead
  of signal delivery. Registration: label addresses exported.
- Migrate hot sites first: `read_user_string_array` (argv/envp/
  paths), syscall flex-arg reads, futex value rechecks
  (cmpxchg32), io_uring SQE/CQE copies, virtio-blk SG target runs.
- Gate: build + canaries + FF; watch for regressions in
  demand_probe (fault-heavy) — fixup must not swallow legit
  demand faults (only copy-stub faults).

### Task 11: Slice-end arming (set_slice_end)
- Ferrite `sched.rs` wake/preempt: when MIN_RUN gate says not yet,
  arm `time::set_slice_end(now + remaining)` instead of returning
  current on a gamble. Hook into existing NEXT_DEADLINE rearm
  (CPU0 clamp [50µs,4ms]) + per-CPU slice_end in CpuState (APs
  rearm to slice_end already). Tick expiry of slice_end: treat as
  preempt-eligible (clear gate by resetting last_sched_in_tsc
  accounting: set a per-cpu `slice_expired` consumed by gate).

### Task 12: GS-percpu lock-free current
- Ferrite: `current_ptr()` = `gs:[24]` single load; percpu struct
  holds current task ptr + cpu_id; writes only in schedule paths
  (IRQs off), Arc lifetime via prev_drop deferred release.
- Ours: `CPUS[k]` SpinLock<Option<CpuLocal>> guards `current`;
  `current_thread()` clones under lock everywhere (fault stashes
  exist to avoid reentry). Design: add `current_ptr: AtomicPtr<Thread>`
  (raw *const ThreadHandle-inner? store *const Thread + keep Arc
  alive via prev_drop in CpuLocal) in CpuLocal; `current_thread()`
  fast path reads ptr lock-free (clone Arc from raw with
  clone+forget netting, as fault_process does today), falling back
  to locked slot when ptr null. Install sites (tick/idle/exit/
  exec) write ptr under existing CPUS lock + IRQs off (already).
  Remove FAULT_PROC stash dependency gradually (keep stash as
  fallback until FF green ×3, then delete).
- RISKY (highest in wave): sequence last among sched items;
  canaries + FF×3 after.

### Task 13: Per-CPU kstack cache + IST NMI/#MC
- kstack cache: per-CPU small cache of freed kernel-stack ranges
  (Ferrite `mm/frame.rs:601 alloc_kstack/free_kstack`): alloc pops
  cache before heap alloc; free pushes (cap). Must integrate with
  our heap-based stacks (alloc_zeroed) — cache at Thread
  create/destroy sites: free path currently leaks stacks (never
  freed) — first ADD stack freeing on thread exit (after final
  switch-out, deferred prev-drop point), then cache.
  NOTE: stack freeing is the risky part (use-after-free if any
  straggler reference); canary word already exists to detect.
- IST: extend existing #DF IST to NMI + #MC dedicated stacks
  (Ferrite `gdt.rs` IST_STACK_SIZE 16KiB ×DF/NMI/MC per CPU).

### Task 14: (placeholder renumber guard)
Task 8 (PageMeta/deferred) executes after Wave 2 sched items per
ordering above; numbering kept stable for cross-references.

## Wave 3 — Remove the duplicated-truth flaw (user-directed 2026-12-10)

Root flaw: the same fact kept in 4-5 places (thread state; page
owner/refcount; current identity), correctness by convention at the
seams. Wave 3 collapses each into a SINGLE owner in Ferrite/Linux
shape. Order: Task 15 (allocator unification, absorbs Task 8) →
Task 16 (GS current stage 2 + stash deletion) → Task 17 (RawSpinLock
wait-chain) → Task 6 finish.

### Task 15: PageMeta refcount unification + deferred carving (absorbs Task 8)
One per-frame word owns everything (Linux `struct page` / Ferrite
`PageMeta{refcount, order, free}`):
- `PageMeta { refcount: AtomicU32, order: u8, state: u8, _pad }`
  static array, 1<<21 entries (8GiB coverage, as REF_PAGES today).
- refcount semantics (Linux): number of references = buddy owner (1
  at alloc) + one per PTE mapping + one per DSO-cache slot residency.
  Buddy free-list membership is `state==FREE` (implies refcount 0).
- Deletes: COW_COUNTS table + cow_oob + init_cow_table (AGENTS
  §16.10 flaw gone), COUNTED_SHARED bit + fork +1/+2 scheme (fork:
  every duplicated PTE does refcount++; sharing counted uniformly),
  PAGE_REFS bitmap (alloc guard = refcount/state checks), DSO
  `CachedPage.refs` (cache residency = +1 ref; evict when
  refcount==1 and drop to 0 to free).
- cow_write_fault flip: page_refcount==1 after dec → reuse in place;
  else copy + dec. free_leaf: dec per COW/mapped PTE; free frame at
  refcount 0 (single funnel `put_page(frame) -> bool freed`).
- Deferred carving per Task 8 (decompose first ≥512MiB, defer rest,
  carve-on-miss ≤64MiB chunks).
- Call-site inventory: cow_add (fork ×4, mark_cow, zero ×2),
  cow_dec (flip check, zero-copy, free_leaf ×2 branches),
  dsocache retain/release/evict (refs==0 → refcount==1 checks).
- Verus: buddy.rs spec gains refcount field or stays block-only
  (spec covers split/coalesce conservation; refcount transitions are
  mm-level — keep model, update comments; pins unchanged if
  MAX_ORDER stays 16).
- Gate: build + canaries + demand×3 + FF×2 + verify-verus-pins.

### Task 16: GS-relative current (stage 2) + stash deletion
- `CpuState.current_data` is already maintained (Task 12). Stage 2:
  read via `mov {}, gs:[OFF]` (OFF = offset_of current_data; field
  appended last so asm offsets 0..32 untouched — verify repr(C)).
  Precondition audit: every current_thread() caller runs post-swapgs
  (syscall entry, IRQ handlers swapgs first, tick naked handlers
  swapgs conditionally inside). NULL/untrusted guard: validate
  ptr alignment + non-null, fallback locked slot (keep both paths;
  fast path only when GS load yields sane ptr).
- Then delete FAULT_PROC/FAULT_MM stash preference: fault_capture
  via current_thread() (lock-free now); keep stash writes as no-ops
  removed call-site by call-site (smp resume paths, PF handler).
- Gate: canaries + FF×2. HIGH RISK (GS discipline §4b/§16.7):
  any missed pre-swapgs caller reads user GS garbage → validate
  magic canary field in CpuState (store cpu_id magic adjacent;
  check gs load points at matching cpu's CpuState by storing
  self-ptr in CpuState[0] and comparing).

### Task 17: RawSpinLock wait-chain parity (lockdep-lite)
- Mirror irqsave SpinLock's SPIN_WAIT_ON: RawSpinLock records
  waiting-on lock addr per cpu; deadlock panic prints the cycle
  (holder chain walk). Holder tid via current_data fast path
  (no CPUS lock). Debug/prof builds only for the walk print;
  stores always (2 atomics).
- Goal: next spin deadlock self-diagnoses the cycle instead of a
  2B-spin guess.

## Self-Review

- Spec coverage: packed word (T1-4), wake-running (T2/T3), preempt enqueue single-gate (T2), exec in place (T0 done, T5 purge/dispatch), slice-end arming: NOT in this plan — tickless slice_end is a follow-up (existing NEXT_DEADLINE wheel is the hook); noted as deferred, gate-return remains.
- Gaps accepted: running sibling on another CPU mid-exec continues until next tick (T5 Step 3 bounds it to one tick); boot path still creates fresh Process (pid1 creation, legitimate).
- Type consistency: helper names defined T1, consumed T2/T3/T5 verbatim.
