# io_uring completion — design

**Date:** 2026-12-05
**Status:** approved in chat 2026-12-05 (Hybrid C architecture, all-opcodes bar).
**Predecessor:** `docs/linux-vs-dragos-syscalls.md` (io_uring_setup/enter/register dispatched; 7 opcodes execute).

## Context

DragOS implements `io_uring_setup`/`io_uring_enter`/`io_uring_register`
(`crates/kernel/src/arch/x86_64/syscalls/io_uring.rs`, 1,176 lines) with
inline execution in `io_uring_enter`: SQEs are snapshotted, executed
synchronously holding `process.lock()`, CQEs posted. Executing opcodes
today: NOP, READ, WRITE, READV, WRITEV, FSYNC, FALLOCATE — everything
else `-EINVAL`. Registered files exist; there are no worker threads, no
SQPOLL polling, no provided-buffer rings, no multishot, and
`io_uring_enter`'s `GETEVENTS`/`min_complete` blocking semantics are
unimplemented. Ring contexts live in a global `Vec<Option<RingContext>>`
registry cloned per syscall, with no owner pinning.

Modern Linux stacks assume far more: tokio/libuv (via io_uring in newer
builds), glibc `io_uring` page-cache hints, `liburing` applications,
systemd's io_uring paths. This sub-project brings io_uring to the
**Linux 6.12 opcode surface with true async execution**, per the user's
approved bar.

## Architecture (Hybrid C)

Three execution paths, chosen per SQE at submit time:

1. **Inline fast path** (in `io_uring_enter` syscall context): ops that
   complete without blocking — NOP, TIMEOUT already expired, READ/WRITE
   on fds the kernel can complete immediately, POLL_ADD registration —
   post CQEs synchronously exactly as today. No `process.lock()` held
   across execution (rework: snapshot SQEs, drop the lock, execute
   against pinned process refs).
2. **Per-ring kernel workers**: a small set of kernel threads per ring
   (default 2, created lazily on first async dispatch) pull SQEs that
   cannot complete inline, execute them (blocking ops park the worker,
   not the submitter), post CQEs, and wake CQ waiters. Multiple workers
   per ring prevent head-of-line blocking on a stalled fd.
3. **SQPOLL poller**: for `IORING_SETUP_SQPOLL` rings, one dedicated
   kernel thread per ring polls the SQ tail (spin-then-park with
   `sq_thread_idle` timeout), executes inline-or-worker per path 1/2,
   and sets the SQE-committed/`SQE_FULL` bookkeeping Linux clients
   observe. `io_uring_enter` on an SQPOLL ring becomes a wakeup +
   `GETEVENTS` wait only.

### Kernel-thread primitive (new)

DragOS has no general kernel-thread spawner today (AP idle threads are
per-CPU code paths, not `Thread`s). This sub-project adds one:

- `kthread_spawn(entry: fn(Arc<...>) -> !, arg)` creates a `Thread`
  whose `process` is a dedicated kernel dummy process (`cr3 =
  KERNEL_CR3`, never in `PROCESS_TABLE`, never reaped by PID 1, no
  signal delivery — sigmask all-ones, no handlers).
- Workers park on per-ring wait queues via a new
  `PendingBlock::IoWait` arm (wake source: ring work flag + timer for
  SQPOLL idle). Timer-tick dispatch treats them like any thread.
- Worker exit: when the owning ring's refcount drops to zero and its
  queue is drained, the worker returns and its `Thread` is retired
  (removed from the scheduler queue; kernel stacks freed by existing
  thread-teardown plumbing).

### User-memory access from workers

Work items pin `Arc<SpinLock<Process>>` of the ring owner. Before
copying to/from user buffers the worker writes the owner's `cr3`
(and the `FAULT_PROC` stash carries the owner so demand faults resolve
against the right mm); after the item it restores `KERNEL_CR3`. This
mirrors Linux io-wq's `current->mm` pinning. Process exit while work is
outstanding: the pin keeps the `Process` (and its VMAs) alive until the
item completes; teardown then proceeds (see Lifetime).

### Lock ordering (AGENTS.md §1 + mm-lock rule)

Workers and enter both obey: never acquire `mm_lock` while holding
`FRAME_ALLOCATOR` or `process.lock()` (mm waits enable interrupts and
may preempt — the 2026-12-05 reentry regression). File/net ops executed
for a work item take their normal subsystem locks in established order
after the mm is pinned. The global ring registry lock is never held
across SQE execution.

## Opcode completeness (Linux 6.12)

Every opcode defined in `include/uapi/linux/io_uring.h` (6.12) must
execute with Linux-correct CQE `res`/`flags` semantics. Valid ops never
return `-EINVAL` for "unimplemented"; `-EINVAL` is reserved for invalid
arguments, exactly as Linux. Groups:

- **IO:** NOP, READV, WRITEV, READ_FIXED, WRITE_FIXED, READ, WRITE,
  SEND_ZC, SENDMSG_ZC, RECV_ZC (ZC best-effort: may complete as plain
  SEND/RECV where the device cannot zero-copy — Linux permits the
  fallback), FSYNC, DSYNC via flags, FTRUNCATE, FALLOCATE,
  SYNC_FILE_RANGE, STATX, OPENAT, OPENAT2, CLOSE.
- **Network:** SOCKET, ACCEPT (+ACCEPT_MULTI multishot), CONNECT,
  RECV, SEND, RECV_MULTI (multishot), RECVMSG, SENDMSG, POLL_ADD
  (multishot-capable), POLL_REMOVE.
- **Timeout/dynamic:** TIMEOUT (+UPDATE via TIMEOUT_REMOVE semantics
  per 6.12), LINK_TIMEOUT, TIMEOUT_REMOVE.
- **Buffer rings:** PROVIDE_BUFFERS, REMOVE_BUFFERS, buffer-ring
  selection (`IOSQE_BUFFER_SELECT`) for RECV/READ ops.
- **Cross-ring:** MSG_RING (target ring identified by ring fd; target
  must be same-uid — enforce Linux's cred check).
- **Registration-style:** URING_CMD (returns `-EOPNOTSUPP` unless a
  driver registers — documented), `IORING_OP_*` personality ops and
  `IORING_OP_ZC_*` receive-side completions follow 6.12 semantics.

Multishot ops (ACCEPT_MULTI, RECV_MULTI, POLL_ADD multishot) post
multiple CQEs with `IORING_CQE_F_MORE` until termination, per Linux.

## Setup / enter / register surface

- **Setup flags:** `IORING_SETUP_{SQPOLL, SQ_AFF, CQE32, CLAMP, ATTACH_WQ,
  IOPOLL(reject -EINVAL like Linux when unsupported by device; DragOS
  accepts-and-treats-as-normal only if semantics match — otherwise
  -EINVAL), SINGLE_ISSUE, SINGLE_MMAP}`. `SINGLE_MMAP` (shared SQ/CQ
  page layout) implemented for real so liburing's fast path engages.
  `features` advertises only implemented features (`NODROP`,
  `SUBMIT_STABLE`, `SINGLE_MMAP` when landed, `SKIP_REG`, `SRCFD`… —
  audited at implementation time against 6.12 `IORING_FEAT_*`).
- **Enter:** `GETEVENTS` blocks until `min_complete` CQEs (park on ring
  CQ wait queue, signal-interruptible returning `-EINTR` with already-
  submitted count); `EXIT` flag shuts SQPOLL thread down per Linux;
  partial-submit accounting (`-EAGAIN` when SQ full, `IORING_SQ_*`
  flag updates) Linux-accurate.
- **Register:** full `IORING_REGISTER_*` set — FILES, FILES_UPDATE,
  BUFFER_RINGS(+UNREGISTER/-ENABLE), EVENTFD (/ _ENABLE / DISABLE),
  PROBE, RESTRICTIONS, DEFER_TASKRUN (accepted; taskrun semantics
  approximated by worker wakeups — documented deviation), DIRECT,
  DMA_REGISTER (allocates via DMA path or `-EOPNOTSUPP` where the
  platform lacks it), CLONE_SRC validation.

## Lifetime

- Rings become `Arc<RingContext>` (registry maps fd → Arc; clone-cheap).
- `io_uring` fd close (`IORING_OP_CLOSE` / file release): cancel
  outstanding ops (post `-ECANCELED` CQEs where the ring is still
  readable, drop the rest), await workers, free ring frames.
- Owner process exit: same cancel path via the file-table release of
  the ring fd; pinned `Process` refs from in-flight work delay final
  teardown until workers drain (existing `Process::drop` ordering —
  `destroy_address_space` runs only after pins release).
- Double-release / fd-reuse races: slot+generation in the registry
  (fd numbers are not reused while an Arc lives).

## Verification

1. **Guest probe** `initrd/io_uring_probe.c` (static, `seccomp_probe`
   pattern, COM1 markers `IOU_<CASE>_PASS`): per-opcode cases —
   file read/write (inline + fixed + buffer-ring), openat/statx,
   socketpair send/recv + multishot recv termination, accept multishot,
   poll add/remove, timeouts (expire + remove + link), msg_ring between
   two rings, PROVIDE/REMOVE_BUFFERS cycles, SQPOLL submit without
   enter (poll CQ with timeout), GETEVENTS min_complete blocking,
   cancel-on-close (`IORING_ASYNC_CANCEL` via opcode + close with
   pending sleep/NOP chain), register/probe/restrictions sanity.
2. **liburing parity (stretch, if host staging is cheap):** stage host
   `liburing` test binaries like bwrap; run the core file/network tests.
   Recorded as measurement, not gating.
3. **Regressions:** `vdso_probe`, `pid1_reap_probe`, `seccomp_probe`,
   `job_control`, `epoll_basic`, `sendfile_probe` PASS; boot smoke ×2
   panic-free with Epiphany reached (libuv/glibc paths exercise rings).

## Out of scope

- `IORING_SETUP_IOPOLL` hardware polling (virtio has no pollable queue;
  `-EINVAL` documented where Linux allows refusal).
- URING_CMD device commands (no sub-device registers them; `-EOPNOTSUPP`).
- Personality-based opcode filtering beyond REGISTER_RESTRICTIONS
  enforcement of the restriction bits themselves.
- Zero-copy networking performance (SEND_ZC semantics via fallback copy
  is Linux-legal).

## Risks

- **Kernel-thread primitive interacts with scheduler/PID-1 reaping:**
  workers must never appear in `PROCESS_TABLE` or PID-1 reap scans
  (`waitpid(-1)` in draginit must never return a worker pid — workers
  are not children of PID 1; ensure `fork_from`/reparenting never
  adopts them). Pinned by boot smoke (draginit logs stay clean).
- **mm pinning vs fork/exec:** owner `fork()` while workers hold pinned
  `Process` — child gets fresh mm (existing copy path); workers'
  cr3 writes target the pinned parent process's tables only. Pinned by
  probe case: fork during in-flight read.
- **SQPOLL spin waste:** poller parks after `sq_thread_idle` ms
  (default Linux 2000); busy window bounded, timer-tick preemption
  still applies. No IF=0 spinning anywhere (mm-lock rule).
- **CQE overflow:** CQ ring full without reader — Linux blocks/drops
  per `NODROP` advertisement; implement `IORING_CQ_OVERFLOW` accounting
  and block workers rather than corrupting ring state.

## Phasing (for the plan)

1. Kernel-thread primitive + per-ring wait queues (no behaviour change).
2. Ring rework: Arc registry, owner pinning, inline path off `process.lock`.
3. Worker dispatch for blocking ops; GETEVENTS blocking in enter.
4. Opcode groups: file IO → network → timeouts/poll → buffer rings →
   MSG_RING/multishot.
5. SQPOLL pollers + SINGLE_MMAP + feature audit.
6. Probe suite green + regressions + boot smoke; syscall table doc updated.
