# draginit supervisor rework Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace draginit's 100 ms `WNOHANG` poll loop with an event-driven `poll(signalfd, timerfd)` loop, non-blocking per-service restart backoff, and a working `on-failure` policy.

**Architecture:** All changes inside `userspace/draginit/src/main.rs`. `Running` gains scheduling state (spawn time, attempt count, restart deadline); the main loop blocks in `poll()` on a SIGCHLD signalfd plus a CLOCK_MONOTONIC timerfd armed at the earliest restart deadline. `spawn_daemon`'s child unblocks SIGCHLD between fork and exec.

**Tech Stack:** Rust (userspace, libc crate), TOML unit configs (`/etc/draginit/*.toml` staged from `initrd/`), guest test harness (`cargo run -p tools -- test`).

**Spec:** `docs/superpowers/specs/2026-12-05-draginit-bwrap-design.md` (sub-project A)

## Global Constraints

- PID 1 never exits (existing invariant, `main.rs:511-513`): all exit paths parking, never returning from `main`.
- Services keep inherited stdio (AGENTS.md §0a sink rules — test output must reach COM1 via `/dev/ttyS0`); no pipe-based stdio redirection in this plan.
- Existing unit TOMLs keep working unchanged; new config keys are additive with defaults.
- No `sleep()` in the reap/restart path.
- Verification boots use `DRAGOS_QEMU_DISPLAY=egl-headless,gl=on cargo run -p tools -- run --mem 8G`; guest stdout alone is never evidence (COM1/debugcon logs are).

## Review Focus

- Child processes inheriting a blocked SIGCHLD mask across execve (glibc service threads expecting SIGCHLD delivery wedge). Pinned by Task 1 Step 4 boot check.
- A service that exits instantly in a crash loop spinning the reap loop at 100% — backoff must bound restart rate. Pinned by Task 2 Step 4.
- `poll()` returning EINTR spuriously (other signals) must not exit or busy-loop. Pinned by Task 1 Step 4.
- Initial-spawn `delay_ms` ordering (e.g. seatd before mywima) must survive the rework. Pinned by Task 1 Step 4 boot smoke.
- Orphan adoption: unknown-pid reaps still logged and drained, never treated as restartable services. Pinned by Task 1 Step 4 + `pid1_reap_probe` regression.

---

### Task 1: Event-driven reap loop (signalfd + timerfd), fixed-delay restarts preserved

**Files:**
- Modify: `userspace/draginit/src/main.rs` (`Daemon` struct L26-45, `spawn_daemon` L116-170, `reap_child` L174-185, `Running` L377-380, main loop L496-518)

**Interfaces:**
- Consumes: `reap_child() -> Option<(i32, String)>` (existing, unchanged), `spawn_daemon(d: &Daemon, initial: bool) -> Option<i32>` (existing signature), `log(&str)` (existing).
- Produces: `Running { cfg: Daemon, pid: i32, spawned_at: Instant, restart_at: Option<Instant> }`; helper `fn arm_timer(fd: c_int, deadline: Option<Instant>)` (timerfd_settime, disarm when `None`); helper `fn next_deadline(running: &[Running]) -> Option<Instant>`.

- [ ] **Step 1: Block SIGCHLD and create signalfd + timerfd before the loop**

In `main()`, before the supervision loop: `pthread_sigmask(SIG_BLOCK, {SIGCHLD})`, `signalfd(-1, {SIGCHLD}, SFD_CLOEXEC)`, `timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC)`. Build `pollfd` array `[signalfd(HUPdelivery on SIGCHLD), timerfd]`. Set poll timeout from `next_deadline(&running)` (None → `-1`).

- [ ] **Step 2: Unblock SIGCHLD in the child between fork and exec**

In `spawn_daemon` child branch (`pid == 0`, before `execv`, alongside the existing setgid/setuid block): `pthread_sigmask(SIG_UNBLOCK, {SIGCHLD})`. This is the plan's one correctness trap (spec §Risks) — do not skip.

- [ ] **Step 3: Replace the loop body**

Blocking `poll()`: on signalfd readable → drain `reap_child()` until `None`; for a known service pid: remove from `running`, log exit (existing format), and per policy (Task 2 extends this; Task 1 keeps today's `always`-only behaviour with fixed `restart_delay_ms`): if `cfg.restart == "always"`, set pending restart instead of sleeping: re-insert a `Running`-like pending entry or a separate `pending: Vec<(Daemon, Instant)>`. Simplest consistent shape: keep `Running` for live services and add `pending_restarts: Vec<(Daemon, Instant)>`; `next_deadline` considers both. On timerfd readable (or timeout expiry): spawn every pending restart whose deadline passed (`spawn_daemon(cfg, false)`), move back to `running` with fresh `spawned_at`. On unknown pid: log "reaped unknown pid" (existing format). Loop forever.

- [ ] **Step 4: Verify by boot**

Run: `cargo run -p tools -- build` then a headless boot (`DRAGOS_QEMU_DISPLAY=egl-headless,gl=on cargo run -p tools -- run --mem 8G`, ~150 s).
Expected: unit set comes up in order (seatd before mywima), no `KERNEL PANIC`, draginit log shows services started; reap of a short-lived unit is logged without waiting for a 100 ms tick (inspect log timestamps — qualitative, recorded in commit message). Full regression: `cargo run -p tools -- test pid1_reap_probe`.

- [ ] **Step 5: Commit**

```bash
git add userspace/draginit/src/main.rs
git commit -m "draginit: event-driven reap loop (signalfd+timerfd), no 100ms poll"
```

### Task 2: Per-service exponential backoff + on-failure policy

**Files:**
- Modify: `userspace/draginit/src/main.rs` (`Daemon` config L26-45, restart decision in loop from Task 1)

**Interfaces:**
- Consumes: Task 1's `pending_restarts`, `Running.spawned_at`, `reap_child()` exit string (format `"exit N"` / `"signal N"` — parse, or extend `reap_child` to also return `failed: bool`; prefer extending the return to `(i32, String, bool)` and update its one caller).
- Produces: `Daemon.backoff_cap_ms: Option<u64>` (`#[serde(default)]`; `None` = key absent); helper `fn effective_cap(d: &Daemon) -> u64` = `d.backoff_cap_ms.unwrap_or(d.restart_delay_ms)` (absent key = fixed delay, today's behaviour; present key honoured verbatim as the cap); `Running.attempt: u32`; helper `fn backoff_delay(d: &Daemon, attempt: u32) -> Duration` = `min(restart_delay_ms * 2^attempt, effective_cap(d))` ms (attempt 0 → exactly `restart_delay_ms`).

- [ ] **Step 1: Extend config + Running**

`Daemon`: add `#[serde(default)] backoff_cap_ms: Option<u64>`. `Running`: add `attempt: u32` (init 0 at spawn; carried into pending entry on reap).

- [ ] **Step 2: Restart decision**

On reap of a known service: `failed = exit-code != 0 || signalled`. Restart iff `restart == "always" || (restart == "on-failure" && failed)`. Delay: if run lasted ≥ 60 s (`Instant::now() - spawned_at`), reset attempt to 0 first. `delay = backoff_delay(cfg, attempt)`; `attempt += 1` stored with the pending entry; deadline = now + delay. Log line keeps today's prefix shape: `"restarting {} in {}ms"` with the computed delay.

- [ ] **Step 3: Build**

Run: `cargo run -p tools -- build`. Expected: exit 0.

- [ ] **Step 4: Verify crash-loop + independence by boot**

Add two temporary units (staged only for this boot, removed before commit): `crashy` (`restart="always"`, `restart_delay_ms=200`, command exits 1 instantly) and observe ≥ 60 s: (a) restart delays grow (log lines 200, 400, 800, … capped), (b) a second short-lived service still gets reaped/restarted promptly while crashy backs off, (c) loop never blocks (other logs keep flowing). Remove temp units after.
Also: `cargo run -p tools -- test pid1_reap_probe` and `cargo run -p tools -- test vdso_probe` PASS.

- [ ] **Step 5: Commit**

```bash
git add userspace/draginit/src/main.rs
git commit -m "draginit: exponential restart backoff + on-failure policy"
```

### Task 3: Regression pass + TODO update

**Files:**
- Modify: `docs/TODO.md` (item 2 tick + note)

- [ ] **Step 1: Full regression set**

Run: `cargo run -p tools -- test pid1_reap_probe`, `seccomp_probe`, `vdso_probe`, `job_control`. Expected: all `[PASS]`.

- [ ] **Step 2: Boot smoke ×2**

Two headless boots (~150 s each): unit set up, Epiphany reached, zero `KERNEL PANIC`, zero COW underflow lines in debugcon log.

- [ ] **Step 3: Update TODO + commit**

Tick item 2 in `docs/TODO.md` with the verification evidence summary.

```bash
git add docs/TODO.md
git commit -m "docs: tick draginit supervisor rework (item 2) with verification evidence"
```
