# DragOS vs Linux — Signals / Threads / Futex Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.
> **Reconciled:** 2026-12-21 against `artifacts/linux-gaps/AUDIT.md` and the live tree.
> Current paths live under `crates/kernel/src/tasks/`, `crates/kernel/src/syscalls/`,
> and `crates/kernel/src/sched*.rs`.

## Summary

- **0 OPEN** entries remain from the original SIG-C1 / SIG-H1–H2 / SIG-M1–M8 list.
- Post-audit fixes verified directly in the live tree: **`PTRACE_SINGLESTEP`** (`#DB`/TF)
  and **`restart_syscall` (219)**.

## Fixed (originally CRITICAL / HIGH / MEDIUM)

### SIG-C1. Shared futexes never wake across processes — **FIXED**
- **Evidence:** `crates/kernel/src/tasks/wait.rs:989`.
  `pid` gate now applies only to `FUTEX_PRIVATE` (`!private || pid == caller_pid || caller_pid == 0`).
  Residual: matching is by `uaddr` rather than Linux's `(inode, offset)` key, so cross-process
  wake works when both processes map the futex at the same VA.
- *was: `wake_futex_waiters` unconditionally required `pid == caller_pid`.*

### SIG-H1. `SA_RESTART` defined but never implemented — **FIXED**
- **Evidence:** `crates/kernel/src/tasks/signal.rs:508-536` (restartable set),
  `crates/kernel/src/syscalls/mod.rs:1716` (frame rewind). Conservative restartable set
  excludes `poll`/`select`/`epoll_wait`, matching Linux's never-restart list.
- *was: `SA_RESTART` was an unused constant.*

### SIG-H2. `kill(pid <= 0)` silently no-ops — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/proc.rs:2390-2440`.
  `pid < 0` → pgrp, `0` → caller pgrp, `-1` → all except self; sig 0 is an existence probe.
- *was: `sys_kill` returned 0 for any `pid <= 0`.*

### SIG-M1. `sigaltstack` stored but never used — **FIXED**
- **Evidence:** `crates/kernel/src/tasks.rs:3889-3964`.
  `SA_ONSTACK` delivery consults `alt_stack` (including nested/autodisarm handling).
- *was: `deliver_pending` always used `ctx.rsp`.*

### SIG-M2. `sa_restorer == 0` → signal never delivered — **FIXED**
- **Evidence:** `crates/kernel/src/tasks.rs:3987-4015` (synthesized `mov eax, 15; syscall`),
  `:4100-4129` (`fpstate` image), `crates/kernel/src/syscalls/sig.rs:155-180` (`rt_sigreturn`),
  `crates/kernel/src/arch/x86_64/abi.rs:54-83` (`reserved[8]` present).
- *was: `deliver_pending` required `sa_restorer != 0` and omitted `uc_fpstate`/`__reserved1`.*

### SIG-M3. `clock_nanosleep` ignores `clockid` and `TIMER_ABSTIME` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/time.rs:690-722`.
  Validates `clockid` in `{0, 1, 7}`, honors `TIMER_ABSTIME`, writes remainder.
- *was: forwarded unconditionally to relative `sys_nanosleep`.*

### SIG-M4. Real-time signals (33–64) unsupported — **FIXED**
- **Evidence:** `crates/kernel/src/tasks.rs:580-584` (`sigactions[NSIG_SLOTS]`, `NSIG = 64`).
- *was: `sigactions: [SigAction; 32]` rejected signals 33–64.*

### SIG-M5. Monotonic clock coarse (1ms); `CLOCK_PROCESS_CPUTIME_ID` unsupported — **FIXED**
- **Evidence:** `crates/kernel/src/time.rs:244-449`, `crates/kernel/src/syscalls/time.rs:70-100`.
  TSC-interpolated `MONOTONIC`/`REALTIME`/`BOOTTIME` and `PROCESS`/`THREAD_CPUTIME` clocks.
- *was: `TICKS * 1e6` ns granularity; CPU-time clocks returned `EINVAL`.*

### SIG-M6. Futex bitset (`val3`) not honored — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/misc.rs:931,975`, `crates/kernel/src/tasks/wait.rs:962`.
  Waiter stores its bitset and wake masks against it.
- *was: `val3` was only checked nonzero.*

### SIG-M7. No core dumps — **FIXED**
- **Evidence:** `crates/kernel/src/tasks/signal.rs:1041-1399` (`try_core_dump` / `core_dump_inner`).
  Minimal ELF64 `ET_CORE` (`PT_NOTE` PRSTATUS/PRFPREG + writable `PT_LOAD` runs), bounded by `RLIMIT_CORE`.
- *was: fatal signals exited with `128 + sig` without writing a core file.*

### SIG-M8. Round-robin timer-tick scheduling instead of CFS — **FIXED**
- **Evidence:** `crates/kernel/src/sched.rs:560-572`, `crates/kernel/src/sched_rq.rs:7,170-180`.
  RB-tree ordered by `(vruntime, tid)` with nice weights.
- *was: FIFO/round-robin dispatch on 1ms tick.*

## Post-audit fixes (previously OPEN / IN PROGRESS)

- **`PTRACE_SINGLESTEP` (`#DB`/TF) — FIXED** *(post-audit; AUDIT.md listed IN PROGRESS)*:
  `crates/kernel/src/syscalls/misc.rs:3268,3322,3436-3464` (`PTRACE_SINGLESTEP` sets TF;
  `ptrace_resume()` clears TF on CONT/SYSCALL/DETACH) and
  `crates/kernel/src/interrupts.rs:266-287,478-496` (`X86_EFLAGS_TF` handling).
- **`restart_syscall` (219) — FIXED** *(post-audit; AUDIT.md listed OPEN minor)*:
  dispatched to `crate::tasks::restart_block_take` at `crates/kernel/src/syscalls/mod.rs:1466`.

## Remaining OPEN (not in original SIG-* list)

- **Persistent futex PI ops** (`LOCK_PI`, `UNLOCK_PI`, `TRYLOCK_PI`, `WAIT_REQUEUE_PI`,
  `CMP_REQUEUE_PI`, `LOCK_PI2`): honest `ENOSYS` (`crates/kernel/src/syscalls/misc.rs:329-357,837-846`).
- **Shared futex keying residual**: matches by `uaddr` rather than `(inode, offset)` (`tasks/wait.rs:989`).

## Deliberate divergences

- **`rseq` (334)**: returns `ENOSYS` (`crates/kernel/src/syscalls/mod.rs:1696`), matching
  Linux `CONFIG_RSEQ=n` (glibc falls back cleanly).

## Verified-correct

- **sigset_t layout**: `u64` matches Linux's 8-byte `_NSIG/8`.
- **CLONE_THREAD/tgid model**: threads share Process (pid/tgid, fd table, sigactions, address space).
- **CLONE_PARENT_SETTID / CHILD_SETTID / CHILD_CLEARTID** implemented (`pthread_join` works).
- **Signal frame register order** matches Linux `struct sigcontext`; `rt_sigreturn` matches `CpuContext`.
- **swapgs** on all user-mode interrupt entry/exit; **default signal dispositions** correct.
