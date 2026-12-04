# DragOS — Linux-ABI Fixes Handoff: Tasks 1.3 – 1.7

**Date:** Thu Dec 03 2026  
**Branch:** `main` (ahead of origin/main by 56 commits)  
**Repo:** `/home/jyash8/Projects/drag_os`  
**Prerequisite:** Task 1.2 (getcpu syscall 309) is implemented and verified but **not yet committed**. Commit it first, then start 1.3.

---

## Overview

| Task | Description | Size | Depends | Status |
|------|-------------|------|---------|--------|
| 1.3 | POSIX per-process timers (222-226) + SIGALRM delivery | LARGE | 1.2 | ⬜ Not started |
| 1.4 | O_CLOEXEC honoring + stale-flag clearing | MEDIUM | 1.3 | ⬜ Not started |
| 1.5 | Lock-safe exec-time close of fd_cloexec fds | MEDIUM | 1.4 | ⬜ Not started |
| 1.6 | Signal-death field + exit_signal() + wait-status encoding | LARGE | 1.5 | ⬜ Not started |
| 1.7 | Convert Die-funnel sites to exit_signal(code-128) | MEDIUM | 1.6 | ⬜ Not started |

**Execution order:** 1.3 → 1.4 → 1.5 → 1.6 → 1.7 (strict, sequential).

**Requirement source:** `artifacts/linux_abi_divergences.md` (F1–F16). Traceability:
- F1 → CLOEXEC (tasks 1.4, 1.5)
- F3 → wait-status (tasks 1.6, 1.7)
- F4 → syscall numbers 111/172/173/299/316/317/322 remain **deferred** (out of scope)
- F6 → setitimer no-op, missing alarm/getitimer remain **deferred** (out of scope)

---

## Critical Build/Test Rule (read first)

QEMU boots from **`esp_fat32.img`** (a FAT filesystem image), **NOT** from `esp/efi/boot/kernel.elf`.

- `cargo run -p tools -- build-kernel` copies the kernel to `esp/efi/boot/kernel.elf` only — does **NOT** update `esp_fat32.img`.
- `cargo run -p tools -- build-fs` regenerates `esp_fat32.img` from `esp/` and rebuilds `disk.img`.

**Rule:** Always run `build-kernel` **then** `build-fs` before testing. Skipping `build-fs` means QEMU boots a stale kernel and new syscalls return ENOSYS.

```
cargo run -p tools -- build-kernel   # rebuild kernel (release)
cargo run -p tools -- build-fs       # regenerate esp_fat32.img + disk.img
cargo run -p tools -- test <name>    # run a single test case
cargo run -p tools -- test <name> --verbose  # see full serial output
cargo check -p kernel --lib          # kernel compile check (fast)
```

Test harness talks to guest over COM1 (`-serial mon:stdio`). Only `print!`/`dprint!` reach serial; `TtyDevice` write (stdout) does **not** reach the harness. Test binaries redirect stdout to `/dev/ttyS0` in `draginit`.

Temporary files must go under `/artifacts/` (gitignored).

---

## Task 1.3 — POSIX per-process timers (222-226) [LARGE, depends 1.2]

### Scope
Implement syscalls 222–226 only (NOT 227 = clock_settime):
- `sys_timer_create(222)`
- `sys_timer_settime(223)`
- `sys_timer_gettime(224)`
- `sys_timer_getoverrun(225)`
- `sys_timer_delete(226)`

Plus tick-driven expiry and SIGALRM delivery. Expiry wakes the owning thread (EINTR on blocked probe) mirroring `wake_expired_waiters` (time.rs:204-210).

### Files to touch
- `crates/kernel/src/arch/x86_64/syscalls/mod.rs` — dispatch entries 222–226
- `crates/kernel/src/arch/x86_64/syscalls/time.rs` — timer handler implementations
- `crates/kernel/src/time.rs` — kernel-side timer infrastructure (tick-driven expiry)
- `crates/tools/src/test_runner.rs` — register `timer_probe` test case
- `initrd/timer_probe.c` — probe
- `scripts/build-fs.sh` — build block + staging list

### Design notes
- The kernel is single-node; timers are per-process. Track active itimers per Process.
- On expiry, deliver SIGALRM to the owning process/thread; if the thread is blocked, wake it with EINTR (mirror `wake_expired_waiters` in time.rs:204-210).
- `timer_create` returns a timer_id (integer). Use a per-process counter or an id allocator.
- `timer_settime` arms/disarms; `it_interval` for periodic, `it_value` for one-shot.
- `timer_getoverrun` returns how many times the timer expired since last delivery.
- `timer_delete` disarms and frees the timer.

### Probe: initrd/timer_probe.c
- Create a timer, arm it for a short interval, verify it fires and SIGALRM is delivered.
- Verify `timer_getoverrun`, `timer_delete` disarms.
- Print `TIMER_PASS` on success, `TIMER_FAIL:<reason>` on failure, exit 0/1.

### Test case in test_runner.rs
```rust
TestCase {
    name: "timer_probe",
    command: "/usr/bin/timer_probe; echo TIMER_RC=$?",
    expected: &["TIMER_PASS", "TIMER_RC=0"],
    timeout_secs: 30,
    gl_only: false,
}
```

### Acceptance
- `cargo check -p kernel --lib` green
- `timer_probe` test passes in QEMU: `TIMER_PASS` output, `TIMER_RC=0`

---

## Task 1.4 — O_CLOEXEC honoring + stale-flag clearing [MEDIUM, depends 1.3]

### Scope
- Honor `O_CLOEXEC` in `open_path` (fsio.rs:237) and `sys_pipe`.
- Ensure reused fd slots clear stale `fd_cloexec` (fsio.rs:375-385, 555-577, epoll.rs:152-156).

### Files to touch
- `crates/kernel/src/arch/x86_64/syscalls/epoll.rs`
- `crates/kernel/src/arch/x86_64/syscalls/fsio.rs`
- `crates/kernel/src/arch/x86_64/syscalls/mod.rs` (if O_CLOEXEC constant needs adding)
- `crates/tools/src/test_runner.rs` — register `cloexec_probe` test case
- `initrd/cloexec_probe.c` — probe
- `scripts/build-fs.sh` — build block + staging list

### Probe: initrd/cloexec_probe.c
- Open a file with `O_CLOEXEC`, fork/exec, verify the fd is NOT inherited (EBADF in child).
- Open a pipe with `O_CLOEXEC`, verify close-on-exec behavior.
- Reuse an fd slot and verify stale `fd_cloexec` is cleared.
- Print `CLOEXEC_PASS`/`CLOEXEC_FAIL:<reason>`, exit 0/1.

### Acceptance
- Kernel builds green
- `cloexec_probe` test passes: `CLOEXEC_PASS`, `CLOEXEC_RC=0`

---

## Task 1.5 — Lock-safe exec-time close of fd_cloexec fds [MEDIUM, depends 1.4]

### Scope
In `sys_execve`: collect the fds' Arcs, drop `process.lock`, then replicate `sys_close` teardown (fsio.rs:448-478: pipe wakeups, pty release, dsp_flush, input_unregister, mount::record_close), honoring `SCHEDULER → CPUS → process.lock` order.

### Files to touch
- `crates/kernel/src/arch/x86_64/syscalls/fsio.rs`
- `crates/kernel/src/arch/x86_64/syscalls/proc.rs`
- `crates/tools/src/test_runner.rs` — register `exec_cloexec_probe` test case
- `initrd/exec_cloexec_probe.c` — probe
- `scripts/build-fs.sh` — build block + staging list

### Design notes
- Must NOT hold `process.lock()` while calling close teardown (lock ordering: process.lock is innermost).
- Collect fd Arcs first, drop lock, then close each fd's underlying resources.
- Probe: exec a program with fd_cloexec-marked fds, verify they're closed after exec.

### Acceptance
- Kernel builds green
- `exec_cloexec_probe` test passes

---

## Task 1.6 — Signal-death field + exit_signal() + wait-status encoding [LARGE, depends 1.5]

### Scope
- Add a `Process` signal-death field.
- Add a shared `exit_signal(sig)` helper: sets the field then exits, still writing `128+sig` to `exit_code` for ABI. `exit_signal` MUST perform a GROUP exit (terminates the whole process), per fatal-signal semantics.
- Encode wait-status in proc.rs: `WIFSIGNALED` via signal in low 7 bits, distinct from `WIFEXITED exit<<8`; `exit_group(137)` must remain `WIFEXITED(137)`.
- Convert direct `128+sig` exit sites to `exit_signal`:
  - `tasks.rs:1621`
  - `tasks/signal.rs:258`
  - `interrupts.rs:121, 132, 908, 954`
  - hardcoded-139 SIGSEGV paths `interrupts.rs:443, 589` → `exit_signal(11)`
  - `syscalls/mod.rs:515` (SIGSYS), `1133`
  - `sig.rs:69, 77`
- NOTE: `tasks.rs:1750` (`return Delivery::Die(128+sig)`) is the PRODUCER — must stay unchanged (audit-only).
- Staged verification: intermediate build-kernel + wait-status probe checkpoint between (a) field/helper/encoding and (b) mechanical site conversions.

### Files to touch
- `crates/kernel/src/arch/x86_64/syscalls/mod.rs`
- `crates/kernel/src/arch/x86_64/syscalls/proc.rs`
- `crates/kernel/src/arch/x86_64/syscalls/sig.rs`
- `crates/kernel/src/interrupts.rs`
- `crates/kernel/src/tasks.rs`
- `crates/kernel/src/tasks/signal.rs`

### Design notes (from AGENTS.md §8)
- `can_deliver(sp)` checks `ctx.cs == USER_CODE_SELECTOR` (0x23); kernel-mode frames skip delivery.
- `Delivery::Die(code)` carries `signal + 128`.
- `die_code(sig) == 128 + sig`; die code >= 129 for sig >= 1.
- `ready_excludes_masked()` — `ready & sigmask == 0` (blocked signals never delivered).
- 26 Verus proofs in `crates/kernel/src/verus/signals.rs`.

### Acceptance
- Kernel builds green
- Intermediate checkpoint: build-kernel passes after field/helper/encoding (before site conversions)
- Wait-status encoding: `WIFSIGNALED` + `WTERMSIG` correct for signal deaths

---

## Task 1.7 — Convert Die-funnel sites to exit_signal(code-128) [MEDIUM, depends 1.6]

### Scope
Convert `Die`-funnel sites to decode `code=128+sig` back to the signal and call `exit_signal(code-128)`:
- `smp.rs:775, 928, 992, 1252` — `exit_group(code)` after `resume_with_signals` returns `Err(code)`.
- In `exit_thread_internal`'s post-exit dispatch tail (near `tasks.rs:1208`), change the `Err(_)` arm that discards the pending `Die` to `Err(code)` handling via `exit_signal(code-128)`.

Do NOT convert `syscalls/mod.rs:1111/1117` — those are normal `sys_exit(60)`/`sys_exit_group(231)` receiving a user exit code; they must stay `exit_current_thread(code)`/`exit_group(code)`.

### Files to touch
- `crates/kernel/src/arch/x86_64/syscalls/mod.rs`
- `crates/kernel/src/smp.rs`
- `crates/kernel/src/tasks.rs`
- `crates/tools/src/test_runner.rs` — register `wait_status_probe` test case
- `initrd/wait_status_probe.c` — probe
- `scripts/build-fs.sh` — build block + staging list

### Probe: initrd/wait_status_probe.c
- Stage `SIGKILL` death → verify `WIFSIGNALED` with `WTERMSIG=SIGKILL`.
- Stage deliberate-user-SIGSEGV death → verify `WIFSIGNALED` with `WTERMSIG=SIGSEGV`.
- Verify `exit_group(137)` remains `WIFEXITED(137)` (not `WIFSIGNALED`).
- Print `WAIT_STATUS_PASS`/`WAIT_STATUS_FAIL:<reason>`, exit 0/1.

### Acceptance
- Kernel builds green
- `wait_status_probe` test passes: `WAIT_STATUS_PASS`, `WAIT_STATUS_RC=0`

---

## AGENTS.md Invariants to Respect (relevant to 1.3–1.7)

### Lock ordering (§1)
`SCHEDULER → CPUS[k] → wait-queues → process.lock()`. `process.lock()` is always innermost. Never hold `CPUS[k]` then acquire `SCHEDULER`. Wait-queue locks taken after `SCHEDULER`/`CPUS[k]` but before `process.lock()`. Data-queue locks: producers take queue, push, release, then take `SCHEDULER` via wake; park branches use `try_lock` only.

### Timer (§3)
LAPIC timer is one-shot. Every timer interrupt handler must re-arm: `lapic_eoi()` → `lapic_timer_rearm()` → `timer_tick_on_core()`.

### swapgs (§4b)
Every `x86-interrupt` handler entering from user mode must swapgs on entry and mirror on every `iretq` exit path.

### Signal delivery (§8)
Signals delivered only on user-mode frames (`CS == 0x23`). `Delivery::Die(code) == 128 + sig`. `can_deliver` false for `CS == 0x8`.

### CR3/address space (§9)
`write_cr3` only when `read_cr3() != target_cr3`.

### Determinism (§10)
Every execution path is a trail; no hidden preemption; lock ordering is total; timer is the heartbeat; thread state on kernel stack; `current_thread()` returns a clone needing write-back.

---

## Recommended First Step

1. **Commit task 1.2 changes first** (getcpu): `crates/kernel/src/arch/x86_64/syscalls/{mod.rs,proc.rs}`, `crates/tools/src/test_runner.rs`, `scripts/build-fs.sh`, new `initrd/getcpu_probe.c`.
2. **Start task 1.3:** Read `artifacts/linux_abi_divergences.md` for timer-relevant F-entries; read `crates/kernel/src/time.rs` and `crates/kernel/src/arch/x86_64/syscalls/time.rs` for existing timer infrastructure; implement syscalls 222–226.
3. Build + test end-to-end: `build-kernel` → `build-fs` → `test timer_probe`.
