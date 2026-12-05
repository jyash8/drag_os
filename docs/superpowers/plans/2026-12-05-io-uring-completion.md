# io_uring completion Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Complete DragOS io_uring to the Linux 6.12 opcode surface with Hybrid C execution (inline fast path + per-ring kernel workers + SQPOLL pollers).

**Architecture:** New parkable kernel-thread primitive; rings become owner-pinned `Arc<RingContext>`s; `io_uring_enter` runs non-blocking ops inline (no `process.lock()` held), dispatches blocking ops to per-ring workers that pin the owner mm, and blocks for `GETEVENTS`. Opcode groups land incrementally behind a growing guest probe.

**Tech Stack:** Rust kernel (`arch/x86_64/syscalls/io_uring.rs`, `tasks.rs`/`smp.rs` scheduler plumbing, `memory/space.rs` mm-lock rules), C guest probe (`initrd/io_uring_probe.c`), tools harness (`crates/tools/src/test_runner.rs`, `scripts/build-fs.sh` probe loop).

**Spec:** `docs/superpowers/specs/2026-12-05-io-uring-design.md`

## Global Constraints

- Valid opcodes never return `-EINVAL` for "unimplemented" (Linux 6.12 semantics); `-EINVAL` only for invalid arguments. Documented exceptions: `URING_CMD` → `-EOPNOTSUPP`, IOPOLL setup flag accepted only where semantics match (else `-EINVAL` as Linux permits).
- Lock ordering (AGENTS.md §1 + mm-lock corollary): never acquire `mm_lock` while holding `FRAME_ALLOCATOR` or `process.lock()`; never hold the ring registry lock across SQE execution; workers pin owner `Process` before user copies and restore `KERNEL_CR3` after.
- Kernel workers are never in `PROCESS_TABLE`, never children of PID 1, never signal-delivered.
- Test output reaches COM1 (`/dev/ttyS0` redirect in probe; AGENTS.md §0a).
- Every task ends green on: build + `io_uring_probe` (cases accumulated so far) + `pid1_reap_probe`.

## Review Focus

- Worker thread adopted/reaped by draginit if it ever enters the process table — boot smoke must show zero worker pids in draginit logs. Pinned in Task 8 boot check.
- Owner `fork()`/`execve` while workers hold pinned mm — child crash or parent corruption. Pinned by probe fork-during-read case (Task 8).
- SQPOLL poller burning a core forever (no idle park) or never waking (lost SQ tail update). Pinned by probe SQPOLL case with idle timeout (Task 7).
- CQ overflow silently dropping/duplicating CQEs under backpressure. Pinned by probe overflow case (Task 8).
- `GETEVENTS` returning early with fewer than `min_complete` CQEs (breaks liburing loops) or ignoring signals (uninterruptible hang). Pinned by probe cases (Task 3).

---

### Task 1: Kernel-thread primitive + `IoWait` parking

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (`PendingBlock` enum + park/wake plumbing, `Thread` construction, scheduler enqueue paths)
- Modify: `crates/kernel/src/smp.rs` (dispatch of kernel threads with dummy kernel process)

**Interfaces:**
- Consumes: `Thread::new(id, process: Arc<SpinLock<Process>>, ...)` (existing), `block_current_thread` mechanics (`tasks/wait.rs`), scheduler run queues (`SCHEDULER`).
- Produces: `pub fn kthread_spawn(entry: fn(Arc<KthreadArg>) -> !, arg: Arc<KthreadArg>) -> u64` (returns tid; `KthreadArg` = `alloc::sync::Arc<dyn Any + Send>`-style erased arg — use a concrete enum-free approach: `fn(u64) -> !` + `arg: u64` is acceptable if the plan's later tasks only need ring ids; **decision: `kthread_spawn(entry: fn(u64) -> !, arg: u64) -> u64`** where arg = ring slot id); dummy kernel process singleton `KERNEL_THREAD_PROC: Arc<SpinLock<Process>>` (cr3 = `KERNEL_CR3`, not registered in `PROCESS_TABLE`); `PendingBlock::IoWait` variant + `pub fn wake_io_waiters(ring_id: u64)` waking parked workers of that ring (per-ring wait queue keyed by ring id in `tasks.rs`).

- [ ] **Step 1: Add dummy kernel process + spawn**

`KERNEL_THREAD_PROC` lazy static; `kthread_spawn` builds a `Thread` with a fresh kernel stack (`build_child_kernel_stack` analogue in `smp.rs` — locate the existing per-thread kernel-stack allocation used by clone and mirror it), entry trampoline that calls `entry(arg)` and on return exits via the existing thread-teardown path. Enqueue on `SCHEDULER`. Assert the dummy process pid is never inserted into `PROCESS_TABLE`.

- [ ] **Step 2: Add `IoWait` park/wake**

New `PendingBlock::IoWait`; park branch in `timer_tick_on_core` (follow the existing `PipeWait` arm shape): worker registers `(ring_id)` in a per-ring waiter list, sleeps; `wake_io_waiters(ring_id)` moves them back to runnable. Spurious wakes must be harmless (workers re-check ring state).

- [ ] **Step 3: Smoke test via probe stub**

Temporary: spawn one kthread from `sys_io_uring_setup` when `entries == 0xFFFF` (magic, removed in Task 2) that parks on IoWait and exits on wake; guest probe: setup with that magic, `io_uring_register` opcode TBD… — simpler: verify by boot log line (`[kthread] spawned tid=N` / `[kthread] woke`) once. Remove magic in Task 2. (No permanent test case for the primitive alone.)

- [ ] **Step 4: Regressions + commit**

Build; boot smoke (panic-free, draginit logs show no worker pids); `cargo run -p tools -- test pid1_reap_probe` PASS.

```bash
git add crates/kernel/src/tasks.rs crates/kernel/src/smp.rs
git commit -m "kernel: parkable kernel-thread primitive + IoWait block kind"
```

### Task 2: Ring rework — Arc registry, owner pinning, inline path off `process.lock()`

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs` (`RingContext` L254+, registry L281+, `sys_io_uring_enter` L832+, register/setup)

**Interfaces:**
- Consumes: Task 1's `kthread_spawn`/`wake_io_waiters` (not yet used for dispatch).
- Produces: `RingContext` gains `owner: Arc<SpinLock<Process>>`, `released: AtomicBool`, `cq_notify: ...` (wait queue handle for GETEVENTS, Task 3); registry becomes `SpinLock<Vec<Option<Arc<RingContext>>>>` with generation-tagged fds (`ring_from_fd` returns `Option<Arc<RingContext>>`); `sys_io_uring_enter` snapshots SQEs under brief locks, drops `process.lock()` before executing inline ops, posting CQEs via new helper `post_cqe(ctx: &RingContext, res: i64, flags: u32, user_data: u64)`.

- [ ] **Step 1: Arc-ify the registry**

`ring_get` returns `Arc` clone; `ring_put` stores Arc; setup records `owner = current_thread().process.clone()`. Remove Task 1's magic-entry spawn.

- [ ] **Step 2: Inline execution without `process.lock()`**

In enter: resolve fixed-file fds and fds via the pinned owner process (brief `owner.lock()` per op to snapshot `Arc<SpinLock<OpenFile>>`, drop, then operate — follow existing VFS entry points used by today's inline READ/WRITE). Today's 7 opcodes must behave identically (probe cases for them land in Task 8; regressions via existing `sendfile_probe`-era behaviour + boot smoke).

- [ ] **Step 3: CQE posting helper + overflow accounting**

`post_cqe` writes CQE at `cq_tail`, advances with release semantics, sets `IORING_CQ_F_OVERFLOW` bookkeeping when full (Task 8 pins behaviour; here: never overwrite unconsumed CQEs — if full, return the SQE to a pending list… simplest correct v1: spin-wait in worker context only; inline path returns `-EAGAIN` CQE-side via `SQ_DROPPED`… **decision: overflow beyond ring size in Task 2 posts what fits and sets overflow flag on the SQ ring; full backpressure semantics completed in Task 8's probe-driven fix.**)

- [ ] **Step 4: Verify + commit**

Build; boot smoke; `pid1_reap_probe` PASS; existing 7 opcodes spot-checked by a minimal manual probe run? (Full probe suite is Task 8; here boot + regressions only.)

```bash
git add crates/kernel/src/arch/x86_64/syscalls/io_uring.rs
git commit -m "io_uring: Arc ring registry, owner pinning, inline off process.lock"
```

### Task 3: Per-ring workers + blocking `GETEVENTS` enter

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs` (worker entry `ring_worker(arg: u64)`, dispatch decision, enter flags handling)
- Modify: `crates/kernel/src/tasks.rs` if `wake_io_waiters` needs CQ-waiter variant (`IoCqWait`) — reuse `IoWait` with ring-id key + a `cq` sub-key if simpler; decide in-step, keep one mechanism.

**Interfaces:**
- Consumes: Task 1 `kthread_spawn(ring_worker, ring_id)`, `wake_io_waiters`; Task 2 `post_cqe`, pinned owner.
- Produces: `fn ring_worker(ring_id: u64) -> !` — loop: pull queued SQEs (per-ring work queue `VecDeque<IoUringSqe>` inside RingContext behind its own SpinLock), pin owner cr3 + `fault_stash_set`, execute via shared `execute_sqe(ctx, sqe) -> i64` (extracted from enter's inline match; enter fast path calls it too for inline-eligible ops), `post_cqe`, on empty queue park `IoWait`; exit when `released && queue empty`. `execute_sqe` signature is the contract Tasks 4–6 extend. Enter: if op would block (heuristic v1: all but NOP/TIMEOUT-expired/file-ready checks go to workers — **decision: push every non-NOP op to workers; inline fast path re-enters in Task 4 opcode-by-opcode where readiness is provable**) → queue + `wake_io_waiters`. `IORING_ENTER_GETEVENTS` (2): after submitting, park current thread until `cq_tail - cq_head >= min_complete` (check loop with `IoWait` on ring cq key) or signal pending (return submitted count). Worker spawn: lazy, up to 2 per ring, on first queued op.

- [ ] **Step 1: Extract `execute_sqe` and rewire enter inline path to it**

No behaviour change; build + boot smoke.

- [ ] **Step 2: Work queue + workers + cr3 pinning**

As Interfaces. Worker user-copy paths reuse today's validate/copy helpers with owner cr3 installed (`write_cr3(owner.cr3)` before, `write_cr3(KERNEL_CR3)` after each item; `fault_stash_set` with a synthetic `Thread` view — if stash requires a real Thread, use the worker's own Thread struct with process temporarily swapped… **decision: extend `fault_stash_set` call sites: worker calls it with its Thread but stash stores owner process ptr from the pinned Arc directly via a new `fault_stash_set_process(&Arc<SpinLock<Process>>)` sibling used by workers.**)

- [ ] **Step 3: GETEVENTS blocking**

Enter with flags&2: loop { submit queued; if completions ≥ min_complete break; park IoWait(cq) } — signal check each wake (`resume_with_signals` interaction: follow `block_current_thread` pattern used by pipe waits; EINTR → return submitted-or-`-EINTR` per Linux: if nothing submitted `-EINTR`, else count).

- [ ] **Step 4: Verify (spin-loop probe)**

Add `initrd/io_uring_probe.c` skeleton (probe-loop registration: add `io_uring_probe` to the compile loop list `scripts/build-fs.sh:1432` and stage list `:2090`; TestCase `io_uring_probe` in test_runner with case markers appended by later tasks). Skeleton cases: NOP submit+complete, WRITE/READ temp file via workers, GETEVENTS min_complete=2 blocks until 2 CQEs. All output to `/dev/ttyS0`, markers `IOU_<CASE>_PASS`.

- [ ] **Step 5: Commit**

```bash
git add crates/kernel/src/arch/x86_64/syscalls/io_uring.rs crates/kernel/src/tasks.rs initrd/io_uring_probe.c scripts/build-fs.sh crates/tools/src/test_runner.rs
git commit -m "io_uring: per-ring kernel workers, owner mm pinning, blocking GETEVENTS"
```

### Task 4: File opcode group

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs` (`execute_sqe` match, opcode consts)
- Modify: `initrd/io_uring_probe.c` (cases: READ_FIXED/WRITE_FIXED with REGISTER_BUFFERS, OPENAT, OPENAT2, CLOSE, STATX, FTRUNCATE, SYNC_FILE_RANGE)

**Interfaces:**
- Consumes: Task 3 `execute_sqe(ctx, sqe) -> i64`; existing VFS helpers (`sys_open`-family internals —factor out fd-table lookup into `fn get_open_file(owner, fd) -> Option<Arc<SpinLock<OpenFile>>>` if not already factored).
- Produces: opcodes `READ_FIXED(23)`, `WRITE_FIXED(24)`, `OPENAT(19)`, `OPENAT2(56)`, `CLOSE(21)`, `STATX(22)`… (use constants from `include/uapi/linux/io_uring.h` on host at impl time — do not hand-number), `FTRUNCATE(60)`, `SYNC_FILE_RANGE`.

- [ ] **Step 1: Add probe cases (red)** — file-group cases above; run `cargo run -p tools -- test io_uring_probe` FAIL.
- [ ] **Step 2: Implement opcodes in `execute_sqe`** using pinned-owner VFS paths; fixed-buffer index errors → `-EFAULT`/`-EINVAL` per Linux.
- [ ] **Step 3: Run green + commit.**

```bash
git add crates/kernel/src/arch/x86_64/syscalls/io_uring.rs initrd/io_uring_probe.c
git commit -m "io_uring: file opcode group (fixed buffers, openat2, statx, close, ftruncate)"
```

### Task 5: Network opcode group (+ multishot)

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs`
- Modify: `initrd/io_uring_probe.c` (socketpair SOCKET, CONNECT to loopback listener, ACCEPT, ACCEPT_MULTI termination, SEND/RECV, RECV_MULTI buffer-ring, RECVMSG/SENDMSG iovec + control, SEND_ZC/RECV_ZC fallback correctness)

**Interfaces:**
- Consumes: Task 4 group + socket layer entry points used by `sys_sendto`/`sys_recvfrom` internals (factor `fn sock_send_msg(...)` helpers only if needed; prefer calling existing syscall-internal functions with pinned owner).
- Produces: `SOCKET(45)`, `ACCEPT(13)`, `CONNECT(16)`, `RECV(10)`, `SEND(11)`, `RECVMSG(12)`, `SENDMSG(12→verify consts at impl time)`, `ACCEPT_MULTI`, `RECV_MULTI`, `SEND_ZC`, `RECV_ZC`; multishot state per-ring map `multishot: BTreeMap<u64 /*user_data*/, MultishotState>` in RingContext; CQE `IORING_CQE_F_MORE` handling + termination CQE with `-ECANCELED`/`-ENOBUFS` per Linux.

- [ ] **Step 1: Probe cases (red).** Socketpair + loopback listener in probe (probe threads: fork a child accepting).
- [ ] **Step 2: Implement.** Blocking accept/connect/recv go to workers naturally (Task 3). Multishot ACCEPT/RECV: worker loops posting CQEs until error/buffer exhaustion; cancellation via ASYNC_CANCEL (Task 6) or ring release.
- [ ] **Step 3: Green + commit.**

### Task 6: Timeouts, poll, buffer rings, MSG_RING, cancel

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs`
- Modify: `initrd/io_uring_probe.c` (TIMEOUT expire/remove/update, LINK_TIMEOUT chain, POLL_ADD multishot+REMOVE, PROVIDE/REMOVE_BUFFERS + IOSQE_BUFFER_SELECT recv, MSG_RING ring→ring, ASYNC_CANCEL of multishot recv, URING_CMD → `-EOPNOTSUPP` assert)

**Interfaces:**
- Consumes: Tasks 3–5.
- Produces: `TIMEOUT(8)`, `LINK_TIMEOUT(9)`, `TIMEOUT_REMOVE`, `POLL_ADD(6)`, `POLL_REMOVE(7)`, `PROVIDE_BUFFERS(15)`, `REMOVE_BUFFERS(14)`, `MSG_RING(47)`, `ASYNC_CANCEL(82)` (consts verified at impl time); buffer-ring registry in RingContext (`Vec<BufferRing>`); MSG_RING enqueues a synthetic NOP-with-result SQE into target ring (same-uid check via owner uid compare, else `-EPERM`).

- [ ] **Steps:** probe red → implement → green → commit (one commit per subgroup if the diff splits cleanly; timeouts+poll together, buffers+msg_ring together).

### Task 7: SQPOLL pollers + SINGLE_MMAP + feature/register audit

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs` (setup flags, params/features construction, register switch, `IORING_ENTER_EXIT` handling)
- Modify: `initrd/io_uring_probe.c` (SQPOLL submit-without-enter + idle park, SINGLE_MMAP mapping reads, REGISTER_PROBE/RESTRICTIONS/EVENTFD/FILES_UPDATE cases, EXIT flag shutdown)

**Interfaces:**
- Consumes: Tasks 1–6.
- Produces: `fn sqpoll_thread(ring_id: u64) -> !` (parked poller: spin bounded `sq_thread_idle` ms then `IoWait`); setup honours `IORING_SETUP_SQPOLL|SQ_AFF|CQE32|SINGLE_ISSUE|CLAMP|ATTACH_WQ|SINGLE_MMAP`; `build_params` advertises exactly the implemented `IORING_FEAT_*` set (audit vs 6.12 header at impl time); register opcodes audited one-by-one (FILES_UPDATE, BUFFER_RINGS_ENABLE, EVENTFD_ENABLE, PROBE, RESTRICTIONS enforced in dispatch, DIRECT, DEFER_TASKRUN accepted-documented, DMA_REGISTER → `-EOPNOTSUPP` if no DMA path).

- [ ] **Steps:** probe red → implement SQPOLL (spawn poller at setup when flag set; enter becomes wake+GETEVENTS) → SINGLE_MMAP layout (SQ+CQ share one page region per `sq_off`/`cq_off` — builder change) → feature audit → green → commit(s).

### Task 8: Full probe suite, overflow/fork cases, regressions, docs

**Files:**
- Modify: `initrd/io_uring_probe.c` (CQ overflow backpressure case; fork-during-inflight-read case; close-with-pending-op cancel case; SQE_FULL/`-EAGAIN` accounting case)
- Modify: `docs/linux-vs-dragos-syscalls.md` (regenerate io_uring rows via `/tmp/opencode/regen_syscalls.py` — note: script not committed, rerun it)
- Modify: `docs/TODO.md` (if an io_uring follow-up line exists/add completion note)

- [ ] **Step 1: Add remaining probe cases (red→green loop fixes in io_uring.rs).**
- [ ] **Step 2: Regression set:** `io_uring_probe`, `pid1_reap_probe`, `seccomp_probe`, `vdso_probe`, `job_control`, `epoll_basic`, `sendfile_probe` PASS.
- [ ] **Step 3: Boot smoke ×2:** panic-free, Epiphany reached, zero worker pids in draginit-associated logs (workers never reaped by PID 1).
- [ ] **Step 4: Regenerate syscall doc + commit.**

```bash
git add initrd/io_uring_probe.c crates/kernel/src/arch/x86_64/syscalls/io_uring.rs docs/linux-vs-dragos-syscalls.md docs/TODO.md
git commit -m "io_uring: full probe suite green; syscall doc regenerated"
```
