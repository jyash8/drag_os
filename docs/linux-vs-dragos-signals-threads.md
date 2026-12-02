# DragOS vs Linux — Signals / Threads / Futex Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.

## CRITICAL

### SIG-C1. Shared futexes never wake across processes
`wake_futex_waiters` matches waiters by `pid == caller_pid || caller_pid == 0` (`crates/kernel/src/tasks/wait.rs` 228–269). A waiter stores its *own* process pid; `caller_pid` is never 0. So a `FUTEX_WAIT` in process A is never matched by a `FUTEX_WAKE` from process B → the waiter sleeps forever.

Linux: `futex_wake` matches by futex word + `hash`/`key` — **not by pid**. `FUTEX_PRIVATE` only switches to a thread-local hash bucket; without it futexes are shared across processes.

**Result:** breaks every inter-process futex: `MAP_SHARED` pthread mutexes/condvars, shared-memory synchronization (DBus/Wayland/X). Intra-process (private) futexes work because waiter and waker share a pid — why the test suite passes.

## HIGH

### SIG-H1. SA_RESTART defined but never implemented
`SA_RESTART` is only a constant (`abi.rs` 6). `poll`/`select`/`epoll_wait` return `EINTR` on any pending signal regardless (`poll.rs` 266–279, `epoll.rs` 786–793). Other blocking syscalls return EINTR only via ad-hoc checks (`mod.rs` 1080–1099). Linux decides per-flag via `SA_RESTART`. Partly masked by glibc's EINTR retry loops.

### SIG-H2. kill(pid <= 0) silently no-ops
`sys_kill` returns 0 for any `pid <= 0` (`proc.rs` 959–961). `kill(-pgid)`, `kill(0)`, `kill(-1)` all do nothing. Shell job control (`kill -STOP -pgid`, `kill -TERM -pgid`) is a dead end even though `setpgid`/`tcsetpgrp` exist.

## MEDIUM

### SIG-M1. sigaltstack stored but never used
`sys_sigaltstack` saves the stack (`sig.rs` 165–207), but `deliver_pending` always places the sigframe at `ctx.rsp - 128 - RT_SIGFRAME_SIZE` and never consults `t.alt_stack` (`tasks.rs` 1738–1756). A crash handler installed to survive stack overflow runs on the overflowing stack → crash instead of recovery.

### SIG-M2. sa_restorer == 0 → signal never delivered
`deliver_pending` requires `action.sa_restorer != 0` and otherwise leaves the signal pending forever (`tasks.rs` 1758–1765). Linux provides a restorer via the vDSO even without `SA_RESTORER`. glibc always sets one (so the common case works), but minimal runtimes/seccomp-filtered binaries never receive signals. The `ucontext` also omits `uc_fpstate` and `__reserved1[8]`; `uc_mcontext.fpstate` is 0.

### SIG-M3. clock_nanosleep ignores clockid and TIMER_ABSTIME
`sys_clock_nanosleep` forwards to `sys_nanosleep` (`mod.rs` 1104–1106), treating the timespec as relative. Absolute deadlines (`TIMER_ABSTIME`) are misinterpreted — an app sleeping *until* T sleeps *for* T.

### SIG-M4. Real-time signals (33–64) unsupported
`sigactions: [SigAction; 32]`, `sigmask: u64`, and `sig < 1 || sig > 31` guards reject all RT signals. glibc's internal SIGCANCEL (32) works; user RT signals cannot be used.

### SIG-M5. Monotonic clock coarse (1ms); CLOCK_PROCESS_CPUTIME_ID unsupported
`CLOCK_MONOTONIC` returns `TICKS * 1e6` ns = 1ms granularity (`time.rs` 61–63). `clock_getres` reports 1ms. `CLOCK_PROCESS_CPUTIME_ID` → EINVAL.

### SIG-M6. Futex bitset (val3) not honored
`FUTEX_WAIT_BITSET`/`WAKE_BITSET` only require nonzero val3, never mask-match.

### SIG-M7. No core dumps
SIGSEGV→139, SIGILL→132, SIGFPE→136, SIGINT→130, SIGTERM→143, SIGPIPE→141, SIGABRT→134 (all correct 128+sig) but no core file is written.

### SIG-M8. Round-robin timer-tick scheduling instead of CFS
`smp.rs` has a "CFS preemption" comment but uses `queue.enqueue`/`pick_next` with no timeslice/quantum or virtual runtime — the scheduler dispatches runnable threads in FIFO/round-robin order and preempts only at the 1ms timer tick. A CPU-bound thread runs until the next tick.

**Severity: MEDIUM** — works fine for desktop workloads with few apps, but lacks true CFS fairness (nice levels, per-entity vruntime) and can starve lower-priority threads under CPU load. Linux `kernel/sched/fair.c` uses `cfs_rq` + `entity.clock` virtual runtime.

## Verified-correct

- **sigset_t layout**: the kernel's `u64` sigmask matches Linux's internal 8-byte sigset_t; glibc passes `sigsetsize = _NSIG/8 = 8`, so the `!= 8` check in `sys_rt_sigprocmask` is correct (`sig.rs` 123–126).
- **CLONE_THREAD/tgid model**: threads share the Process (pid/tgid, fd table, sigactions, address space); kill-to-tgid reaches the whole group.
- **CLONE_PARENT_SETTID / CHILD_SETTID / CHILD_CLEARTID** implemented, including clearing ctid and waking futex waiters on exit → `pthread_join` works.
- **Signal frame register order** matches Linux `struct sigcontext`; `pretcode → ucontext → siginfo` order matches `struct rt_sigframe`; `rt_sigreturn` reconstructs in matching `CpuContext` order.
- **swapgs** on all user-mode interrupt entry/exit; **default signal dispositions** correct.
