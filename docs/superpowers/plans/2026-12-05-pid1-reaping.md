# PID 1 Protection + Proper Reaping Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give DragOS Linux-faithful init/process-lifecycle semantics: orphan reparenting with a subreaper chain, SIGCHLD auto-reap, namespace-init signal protection, and pidns-init teardown — so bubblewrap-style supervisors (pidns payload as init) behave correctly.

**Architecture:** All changes live in the kernel process lifecycle: reparenting hooks into `exit_thread_internal` (`tasks.rs`), the init predicate is one shared helper used by kill send sites and the delivery boundary, and `prctl` gains subreaper options. A new guest probe (`pid1_reap_probe`) driven by the existing test harness proves each behaviour; draginit is untouched.

**Tech Stack:** Rust (kernel, `x86_64` syscall layer), C guest probe (static gcc, existing probe pattern), QEMU test harness (`cargo run -p tools -- test <name>`).

**Spec:** `docs/superpowers/specs/2026-12-05-pid1-reaping-design.md`

## Global Constraints

- AGENTS.md §1 lock order is absolute: `PROCESS_TABLE` (brief) → one `process.lock()` at a time → `SCHEDULER` only after process locks drop. Never hold two process locks except the existing `sys_wait4` parent→child pattern.
- AGENTS.md §8: signals are only delivered on user-mode frames; the init-drop must happen before any `Delivery::Die` is produced.
- AGENTS.md §0a: probe markers must reach serial — the harness shell's stdout is redirected to `/dev/ttyS0` in test mode (`exec_shell`), so probe `printf` suffices; never rely on a TtyDevice write reaching COM1.
- Exact ABI values: `PR_SET_CHILD_SUBREAPER = 36`, `PR_GET_CHILD_SUBREAPER = 37`, `SA_NOCLDWAIT = 0x00000002`, SIGCHLD = 17, SIGCONT = 18, SIGKILL = 9, SIGSTOP = 19.
- Build/test commands only via the tools crate: `cargo run -p tools -- build`, `cargo run -p tools -- test <name>`. Logs under `/tmp/opencode/`.
- Follow-up sub-projects (draginit rework, seccomp hardening, cgroups, bubblewrap acceptance) are tracked in `docs/TODO.md` — do not implement them here.

## Review Focus

Inputs the spec implies but a naive implementation gets wrong; each is pinned by a probe case in Task 1:

- An orphan whose ancestor chain crosses a pid-namespace boundary (NEWpid child forks a grandchild, intermediate dies): grandchild must be adopted by its **own namespace's init**, never the global init.
- A child that exits while its parent is stopped or already a zombie: SIGCHLD goes to the adopter resolved at the parent's death, not to the zombie.
- SIGTERM sent to a namespace init **with a handler installed**: must be delivered and run the handler (protection drops only handler-less signals).
- SIGKILL to a namespace init from an ancestor-namespace process: must work (teardown path), while same-namespace SIGKILL is dropped.
- A parent setting `SIGCHLD` to `SIG_IGN` and forking many children: no zombie accumulation; `wait4` returns `ECHILD`.

## File Structure

- Modify: `crates/kernel/src/tasks.rs` — `Process.is_child_subreaper`, `is_init_process`, reparenting + auto-reap in `exit_thread_internal`, `signal_permitted_to` predicate, delivery/`check_fatal_signal` guard.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — send-site predicate in `sys_kill` (before the ptrace branch) and `sys_tgkill`.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/misc.rs` — prctl 36/37 arms in `sys_prctl`.
- Modify: `crates/kernel/src/arch/x86_64/abi.rs` — add `SA_NOCLDWAIT`.
- Create: `initrd/pid1_reap_probe.c` — guest probe, one sub-test per Review Focus line plus prctl round-trip; prints `PID1_CASE<n>_OK` per pass, exits non-zero on first failure.
- Modify: `scripts/build-fs.sh` — add `pid1_reap_probe` to both probe lists (build loop ~L1432 and disk.img sync list ~L2090).
- Modify: `crates/tools/src/test_runner.rs` — add `pid1_reap_probe` TestCase expecting `PID1_PASS` + `PID1_RC=0`.
- Modify (only if predicate fits the model): `crates/kernel/src/verus/signals.rs` — init-ignore proofs.

---

### Task 1: Failing probe + harness wiring

**Files:**
- Create: `initrd/pid1_reap_probe.c`
- Modify: `scripts/build-fs.sh` (both probe lists)
- Modify: `crates/tools/src/test_runner.rs`

**Interfaces:**
- Consumes: nothing.
- Produces: test case name `pid1_reap_probe`; probe cases (each prints `PID1_CASE<n>_OK` and the binary prints `PID1_PASS` then exits 0 only if all pass):
  1. prctl GET returns 0 initially; SET 1; GET returns 1.
  2. Subreaper adoption: probe sets subreaper, forks middle; middle forks leaf (leaf writes its `getppid()` to a pipe, then sleeps); middle exits; probe reads pipe — ppid must equal probe pid; leaf exits; probe `wait4(-1)` reaps leaf.
  3. `SIG_IGN` auto-reap: `signal(SIGCHLD, SIG_IGN)`; fork 20 children that exit immediately; wait 1 s; `wait4(-1, WNOHANG)` must return -1/ECHILD and `/proc/<lastchild>` must not exist. (Restore default disposition after.)
  4. PID-1 survival: `kill(1, SIGKILL)` and `kill(1, SIGTERM)` both return 0; then `kill(1, 0)` still returns 0 (init alive).
  5. Ancestor-ns SIGKILL + handler delivery: `clone` child with `CLONE_NEWPID`; child installs a SIGTERM handler (sets a flag, `_exit(42)`), writes readiness byte to pipe, sleeps. Probe (ancestor ns) sends SIGTERM → child exits 42 (handler ran). Then a second NEWpid child with **no** SIGTERM handler: probe sends SIGTERM (dropped) and SIGKILL (ancestor ns → works); `wait4` reports it killed by SIGKILL within 5 s polling.
  6. Pidns-init death teardown: NEWpid child (ns init) forks sleeper grandchild; ns init exits normally; probe polls `kill(grandchild_global_pid, 0)` for up to 5 s until ESRCH (grandchild SIGKILLed by teardown and reaped — note: the global init is the test shell, which reaps unknown adopted children; the probe must tolerate the zombie existing briefly).

- [ ] **Step 1: Write the probe** implementing cases 1–6 above, bounded waits everywhere (poll loops with deadlines, `alarm(20)` watchdog), each case printing `PID1_CASE<n>_OK` on success or `PID1_CASE<n>_FAIL` + diagnostic and exiting 1 on failure. Print `PID1_PASS` at the end.
- [ ] **Step 2: Wire the harness** — add `pid1_reap_probe` to both probe name lists in `scripts/build-fs.sh`; add the TestCase to `crates/tools/src/test_runner.rs` (`command: "/usr/bin/pid1_reap_probe; echo PID1_RC=$?"`, `expected: &["PID1_PASS", "PID1_RC=0"]`, `timeout_secs: 60`, `gl_only: false`).
- [ ] **Step 3: Build** — `cargo run -p tools -- build > /tmp/opencode/build_p1.log 2>&1`; expected: exit 0 and log contains `[build-fs] pid1_reap_probe built from source`.
- [ ] **Step 4: Run the probe against the unmodified kernel** — `cargo run -p tools -- test pid1_reap_probe > /tmp/opencode/test_p1_red.log 2>&1`; expected: FAIL (case 1 prctl returns EINVAL) — this is the red proof.
- [ ] **Step 5: Commit**

```bash
git add initrd/pid1_reap_probe.c scripts/build-fs.sh crates/tools/src/test_runner.rs
git commit -m "test: pid1_reap_probe for init protection + reaping (red)"
```
(Do not commit the built `initrd/pid1_reap_probe` binary.)

---

### Task 2: Process state, prctl, init predicate (no behaviour change yet)

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (`Process` struct ~L240-340, `fork_from` ~L464)
- Modify: `crates/kernel/src/arch/x86_64/abi.rs` (consts near `SA_NOCLDSTOP` L3)
- Modify: `crates/kernel/src/arch/x86_64/syscalls/misc.rs` (`sys_prctl` ~L278)

**Interfaces:**
- Produces:
  - `Process.is_child_subreaper: bool` (default false; `fork_from` sets `false` — children do **not** inherit).
  - `pub fn is_init_process(p: &Process) -> bool` in `tasks.rs` — `p.namespaces.pidns.to_local(p.pid) == Some(1)`. Callers must hold `p`'s lock or a snapshot; document that it takes no locks itself beyond `to_local`'s internal `members` lock (leaf — verify no caller holds `members`).
  - `pub const SA_NOCLDWAIT: u64 = 0x0000_0002` in `abi.rs`.
  - `sys_prctl` arms: `36` sets flag on current process (lock, set, return 0); `37` validates the user pointer with `validate_user_write_range(arg2, 4)` and writes 0/1 as `i32`.

- [ ] **Step 1: Add the field + predicate + const** exactly as specified under Interfaces. `fork_from` must name the new field explicitly (struct literal will fail to compile otherwise — that's the check).
- [ ] **Step 2: Add prctl arms** 36/37 in `sys_prctl` next to the existing `PR_SET_NO_NEW_PRIVS` arm, following its lock pattern (`with_current_process` or current thread's process lock — copy the neighbouring arm's shape).
- [ ] **Step 3: Build** — `cargo run -p tools -- build > /tmp/opencode/build_p2.log 2>&1`; expected exit 0, no new errors.
- [ ] **Step 4: Run probe** — `cargo run -p tools -- test pid1_reap_probe`; expected: case 1 now prints `PID1_CASE1_OK`, later case fails (overall still FAIL — correct at this stage).
- [ ] **Step 5: Commit**

```bash
git add crates/kernel/src/tasks.rs crates/kernel/src/arch/x86_64/abi.rs crates/kernel/src/arch/x86_64/syscalls/misc.rs
git commit -m "kernel: subreaper flag, is_init_process, prctl 36/37, SA_NOCLDWAIT"
```

---

### Task 3: Reparenting + pidns teardown + global-init panic

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (`exit_thread_internal` ~L886-1061)

**Interfaces:**
- Consumes: `is_child_subreaper`, `is_init_process` (Task 2).
- Produces:
  - `fn resolve_adopter(orphan: &Arc<SpinLock<Process>>) -> Option<Arc<SpinLock<Process>>>` — walks `ppid` chain from the orphan's parent upward; returns first ancestor with `is_child_subreaper` whose `namespaces.pidns` Arc is ptr-equal to the orphan's pidns; else the process in the orphan's pidns with `to_local == 1` (scan `PROCESS_TABLE`); never returns a zombie (skip zombies, continue via their `ppid`); never returns the dying process.
  - In `exit_thread_internal`, on the last-thread branch after marking zombie and taking `fd_table`: drain `p.children`; if the dying process `is_init_process` and is **not** global init (root ns), first queue SIGKILL (pending bit + `SigInfo{SI_USER}` + wake) to every other process in the same pidns from a `PROCESS_TABLE` snapshot; then for each orphan call `resolve_adopter`, rewrite `orphan.ppid`, push onto adopter's `children`; if orphan already `Zombie`, send adopter SIGCHLD using the exact pattern at current L1050-1061. If the dying process **is** global init (`to_local == 1` in root ns), `panic!("Attempted to kill init")` after the reparenting steps.

- [ ] **Step 1: Implement `resolve_adopter`** with the lock discipline from Global Constraints: collect ancestor Arcs by pid under brief `PROCESS_TABLE` locks, lock each candidate alone to read `ppid`/`status`/`is_child_subreaper`/`namespaces`, drop before the next. Terminate the walk at pid 0 / missing entry.
- [ ] **Step 2: Hook into `exit_thread_internal`** at the point specified under Interfaces, reusing the existing parent-notification block for the SIGCHLD-to-adopter sends (refactor that block into a small local closure if cleaner — behaviour for the direct-parent case must be byte-identical).
- [ ] **Step 3: Build** — `cargo run -p tools -- build > /tmp/opencode/build_p3.log 2>&1`; expected exit 0.
- [ ] **Step 4: Run probe** — `cargo run -p tools -- test pid1_reap_probe`; expected: cases 1, 2 and 6 print OK; case 3 still fails (auto-reap is Task 4), case 4 fails (Task 5).
- [ ] **Step 5: Commit**

```bash
git add crates/kernel/src/tasks.rs
git commit -m "kernel: reparent orphans to subreaper/init, pidns teardown, init-exit panic"
```

---

### Task 4: SIGCHLD auto-reap

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (exit path, after reparenting resolution)

**Interfaces:**
- Consumes: final `ppid` from Task 3.
- Produces: `fn parent_auto_reaps(parent: &Process) -> AutoReap` with `enum AutoReap { No, Ignore, NoCldWait }` — reads `parent.sigactions[16]` (SIGCHLD=17): `sa_handler == SIG_IGN` → `Ignore`; handler custom and `sa_flags & SA_NOCLDWAIT != 0` → `NoCldWait`; else `No`.
- Behaviour in `exit_thread_internal`: when the dying process is last-thread, resolve its parent (post-reparenting `ppid`); if `Ignore` → remove dying process from `PROCESS_TABLE` and from parent's `children`, skip SIGCHLD queueing; if `NoCldWait` → same removal, still queue SIGCHLD; if `No` → current behaviour unchanged. Removal mirrors `sys_wait4`'s zombie cleanup (`proc.rs` ~L767-772) — copy that shape, don't invent a new one. A fully reaped process must not be findable by `kill(pid, 0)` (`/proc/<pid>` gone, `ESRCH`).

- [ ] **Step 1: Implement `parent_auto_reaps` + the removal branch** exactly as specified. Keep the existing parent-notification code path for the `No` case untouched.
- [ ] **Step 2: Build** — `cargo run -p tools -- build > /tmp/opencode/build_p4.log 2>&1`; expected exit 0.
- [ ] **Step 3: Run probe** — `cargo run -p tools -- test pid1_reap_probe`; expected: cases 1, 2, 3, 6 OK; case 4 still fails, case 5's same-namespace SIGTERM-to-handlerless-init sub-case still fails.
- [ ] **Step 4: Commit**

```bash
git add crates/kernel/src/tasks.rs
git commit -m "kernel: SIGCHLD SIG_IGN/SA_NOCLDWAIT auto-reap"
```

---

### Task 5: PID-1 signal protection (send path + delivery)

**Files:**
- Modify: `crates/kernel/src/tasks.rs` (predicate + `check_fatal_signal` + delivery fatal branch ~L1713-1797)
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` (`sys_kill` ~L1057 before ptrace branch; `sys_tgkill` ~L1496 before `queue_signal_ptrace`)

**Interfaces:**
- Consumes: `is_init_process` (Task 2).
- Produces: `pub fn signal_permitted_to(target: &SpinLock<Process>, sig: i32, sender_ns: &Arc<PidNamespace>) -> bool` in `tasks.rs`:
  - `!is_init_process(target)` → `true`.
  - `sig == SIGCONT (18) || sig == SIGCHLD (17)` → `true`.
  - `(sig == SIGKILL (9) || sig == SIGSTOP (19))` → `true` iff `sender_ns` is a strict ancestor of target's pidns (walk `PidNamespace.parent` links from target's ns upward; sender ns must appear); else `false`.
  - Otherwise → `true` iff target has a handler installed for `sig` (`sa_handler != SIG_DFL`; `SIG_IGN` counts as a disposition — permitted, delivery will ignore it).
- Call sites: `sys_kill` after zombie check, before the ptrace branch — on `false`, return 0. `sys_tgkill` before `queue_signal_ptrace` — on `false`, return 0. Delivery: in the fatal-default branch of the pending-signal processing and at the top of `check_fatal_signal` (after the nonfatal check): if the current process `is_init_process` and `!signal_permitted_to`-equivalent local check (handler is `SIG_DFL` and sig not in {17,18}, or sig ∈ {9,19} with no ancestor sender — delivery has no sender, so for 9/19 treat as not permitted) → clear the pending bit for that signal and continue as `Delivery::None` instead of exiting.

- [ ] **Step 1: Implement `signal_permitted_to`** exactly as specified under Interfaces.
- [ ] **Step 2: Wire send sites** in `sys_kill` and `sys_tgkill` (sender ns = current process's `namespaces.pidns`, cloned briefly under its lock, dropped before calling the predicate — predicate takes locks internally; do not call it while holding the sender's `process.lock()`).
- [ ] **Step 3: Wire delivery guard** in `check_fatal_signal` and the fatal branch; verify a handler-installed SIGTERM to a namespace init still delivers (probe case 5a is the check).
- [ ] **Step 4: Build** — `cargo run -p tools -- build > /tmp/opencode/build_p5.log 2>&1`; expected exit 0.
- [ ] **Step 5: Run probe** — `cargo run -p tools -- test pid1_reap_probe`; expected: **PASS** (`PID1_PASS`, `PID1_RC=0`, all `PID1_CASE<n>_OK`).
- [ ] **Step 6: Commit**

```bash
git add crates/kernel/src/tasks.rs crates/kernel/src/arch/x86_64/syscalls/proc.rs
git commit -m "kernel: namespace-init signal protection (send + delivery)"
```

---

### Task 6: Regression, Verus, boot smoke

**Files:**
- Modify: `crates/kernel/src/verus/signals.rs` (only if the predicate fits the existing model)
- Modify: `docs/TODO.md` (tick sub-project 1's completion note; follow-ups 2–5 remain)

- [ ] **Step 1: Regression tests** — run each and record PASS:
  `cargo run -p tools -- test job_control`, `… job_control_stop`, `… epoll_basic`, `… nginx_server` (logs to `/tmp/opencode/test_reg_*.log`). Any FAIL → stop, fix in the owning task's commit series, rerun.
- [ ] **Step 2: Verus** — `/home/jyash8/.cargo/bin/verus crates/kernel/src/verus/signals.rs --verify-root`; expected 0 errors. If the init predicate was modelled, add proofs: "SIGKILL to handlerless init never yields `Delivery::Die`", "SIGCONT/SIGCHLD to init are never dropped".
- [ ] **Step 3: Boot smoke** — `DRAGOS_FULLSCREEN=1 cargo run -p tools -- run --mem 8G` briefly: mywima and Epiphany start; no new `TLB shootdown … timeout` lines in `uefi_debug.log`; orphans adopted by draginit show in its log as reaped unknown pids rather than accumulating. Shut the VM down cleanly.
- [ ] **Step 4: Update TODO + commit**

```bash
git add docs/TODO.md crates/kernel/src/verus/signals.rs
git commit -m "docs: mark PID1/reaping sub-project complete; regression + verus green"
```
