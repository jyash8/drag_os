# bubblewrap acceptance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stage the real host `bwrap` binary in the guest and prove an unprivileged (uid 1000) `--unshare-all` sandbox end-to-end via a COM1-visible acceptance test, fixing kernel gaps found along the way.

**Architecture:** `stage_bwrap()` in `crates/tools/src/build_fs.rs` copies host `/usr/bin/bwrap` + `ldd` closure into the guest rootfs (Epiphany staging pattern). A new static probe `initrd/bwrap_accept.c` drops to uid 1000, execs the acceptance command with output on `/dev/ttyS0`, and a `bwrap_accept` case in `crates/tools/src/test_runner.rs` asserts the markers. Kernel gap-fixups land in their owning subsystems as separate commits.

**Tech Stack:** C probe (gcc `-static`, guest), host `bwrap` 0.13.1 + `libcap.so.2`, Rust tools crate (staging + test runner), DragOS kernel (namespaces, mountns, procfs, tmpfs).

**Spec:** `docs/superpowers/specs/2026-12-05-draginit-bwrap-design.md` (sub-project B); audit table in `docs/superpowers/specs/2026-12-05-pid1-reaping-design.md` §"Bubblewrap prerequisites".

## Global Constraints

- All test-visible output reaches COM1: probe redirects stdout/stderr to `/dev/ttyS0` before exec (AGENTS.md §0a).
- Acceptance runs **unprivileged** (uid 1000): as root bwrap skips userns and proves nothing.
- fs build fails loudly if host bwrap/libcap are absent (no silent skip).
- Each kernel gap-fixup is its own commit, recorded against the PID 1 spec audit table; TODO item 5 ticks only on a clean acceptance PASS.
- Existing hand-rolled `bwrap_test` case must keep passing.

## Review Focus

- bwrap as root vs uid 1000 taking different code paths — a root-run "pass" in development does not count. Pinned by Task 2's uid check marker.
- Payload pid (`$$` inside sandbox must be `1`) — a pass with the outer pid means pidns creation silently didn't happen. Pinned by Task 2 markers.
- `--die-with-parent` / ns teardown leaving zombie payloads reparented to draginit — pinned by `pid1_reap_probe` regression in Task 4.
- `/proc` numeric entries showing global pids inside the ns (looks fine, is wrong) — pinned by Task 2's `/proc/self/status` read; full numeric-entry audit only if acceptance reads them (spec: scope fix to what fails).
- Staged `libcap.so.2` version skew vs guest libc — pinned by Task 1 `--version` smoke before any sandbox attempt.

---

### Task 1: Stage bwrap + smoke milestone (`bwrap --version` in guest)

**Files:**
- Modify: `crates/tools/src/build_fs.rs` (add `stage_bwrap()`, call from the staging sequence near `stage_epiphany`)
- Create: `initrd/bwrap_stage_probe.c` (tiny: exec `/usr/bin/bwrap --version` with `/dev/ttyS0` redirect, print `BWRAP_STAGE_RC=`)
- Modify: `crates/tools/src/test_runner.rs` (new `bwrap_stage` TestCase; compile `bwrap_stage_probe.c` in build_fs following the `mntns_test` pattern at `build_fs.rs:329-351`, staged at `/usr/bin/bwrap_stage_probe`)

**Interfaces:**
- Consumes: host `/usr/bin/bwrap`, closure from `ldd /usr/bin/bwrap` (expect at least `libcap.so.2`, libc; copy each `.so` preserving its guest path under the staging lib dirs used by `stage_epiphany`'s general-library step).
- Produces: guest `/usr/bin/bwrap` (0755) + libs; guest `/usr/bin/bwrap_stage_probe`; test case `bwrap_stage` expecting `bubblewrap` version line + `BWRAP_STAGE_RC=0`.

- [ ] **Step 1: Write the failing test case first**

Add `bwrap_stage` TestCase (`command: "/usr/bin/bwrap_stage_probe; echo STAGE_RC=$?"`, expected `["bubblewrap", "BWRAP_STAGE_RC=0", "STAGE_RC=0"]`, timeout 30 s, `gl_only: false`) and the probe C file (fork/exec `/usr/bin/bwrap --version`, dup2 `/dev/ttyS0` to stdout+stderr in child, waitpid, print `BWRAP_STAGE_RC=<code>`).

- [ ] **Step 2: Run it red**

Run: `cargo run -p tools -- build-fs && cargo run -p tools -- test bwrap_stage`.
Expected: FAIL (no `/usr/bin/bwrap` in guest yet — exec ENOENT).

- [ ] **Step 3: Implement `stage_bwrap()`**

Copy host binary + `ldd` closure into staging (paths mirroring host layout under `usr/lib/` as the Epiphany general-library step does); `Err` (build failure) if `/usr/bin/bwrap` missing. Register probe compile+stage next to the `mntns_test` block. Wire `stage_bwrap(staging)?` into the sequence.

- [ ] **Step 4: Run green**

Run: `cargo run -p tools -- test bwrap_stage`. Expected: `[PASS]`.

- [ ] **Step 5: Commit**

```bash
git add crates/tools/src/build_fs.rs crates/tools/src/test_runner.rs initrd/bwrap_stage_probe.c
git commit -m "tools: stage host bwrap + libs; bwrap --version smoke probe"
```

### Task 2: Full acceptance probe (uid 1000, --unshare-all sandbox)

**Files:**
- Create: `initrd/bwrap_accept.c`
- Modify: `crates/tools/src/build_fs.rs` (compile+stage `bwrap_accept` beside Task 1's probe)
- Modify: `crates/tools/src/test_runner.rs` (new `bwrap_accept` TestCase after `bwrap_stage`)

**Interfaces:**
- Consumes: guest `/usr/bin/bwrap` (Task 1), `/dev/ttyS0`, guest `/bin/sh` + `/usr` tree from normal staging.
- Produces: guest `/usr/bin/bwrap_accept`; TestCase `bwrap_accept` (timeout 60 s, `gl_only: false`) expected markers: `BWRAP_ACCEPT_OK`, `uid=1000`, `PID=1`, `BWRAP_ACCEPT_RC=0`.

- [ ] **Step 1: Write probe + test case (red)**

Probe: `setuid(1000)` (print `BWRAP_ACCEPT_SETUID_FAIL` + exit 1 on error); open `/dev/ttyS0`, dup2 to 1+2; fork; child execs:
`bwrap --unshare-all --die-with-parent --proc /proc --dev /dev --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib /bin/sh -c 'id; echo PID=$$; head -2 /proc/self/status; echo BWRAP_ACCEPT_OK'`
(adjust bind list to actual guest layout — e.g. if `/lib` is a symlink to `/usr/lib`, use `--symlink` or drop the bind; decide from `ls` of the staging tree, record the choice in a comment). Parent waitpid, print `BWRAP_ACCEPT_RC=<code>`. TestCase expected per Interfaces.

- [ ] **Step 2: Run red, capture first failure**

Run: `cargo run -p tools -- test bwrap_accept`.
Expected: FAIL. Save the guest log tail — the first bwrap error line decides Task 3's fix target.

- [ ] **Step 3: Commit red state**

```bash
git add initrd/bwrap_accept.c crates/tools/src/build_fs.rs crates/tools/src/test_runner.rs
git commit -m "test: bwrap acceptance probe (red) — uid1000 --unshare-all sandbox"
```

### Task 3: Gap-fixups until acceptance is green

**Files:**
- Modify: owning subsystems per failure (candidates: `crates/kernel/src/fs/procfs.rs` pidns `/proc` translation, `crates/kernel/src/fs/tmpfs.rs` / mount path for `--dev` binds, `crates/tools/src/build_fs.rs` bind-list staging)
- Modify: `docs/superpowers/specs/2026-12-05-pid1-reaping-design.md` audit table rows as gaps close

- [ ] **Step 1: Fix one failure at a time**

Loop: run `cargo run -p tools -- test bwrap_accept`; take the first error; fix in the owning subsystem with a minimal kernel change (follow existing patterns; `/proc` fix scoped to what acceptance reads — spec §Risks); re-run. Likely first hits (in order): `/proc` remount for new pidns, `--dev` device binds on tmpfs, missing guest paths for binds. devpts only if a failure demands it.

- [ ] **Step 2: Commit each fixup separately**

One commit per gap, message naming the subsystem (e.g. `procfs: pidns-local pids for remounted /proc`). Update the audit table row status in the same commit.

- [ ] **Step 3: Green**

Run: `cargo run -p tools -- test bwrap_accept`. Expected: `[PASS]` with all four markers.

### Task 4: Regressions + TODO tick

**Files:**
- Modify: `docs/TODO.md` (item 5)

- [ ] **Step 1: Regression set**

Run: `bwrap_test`, `bwrap_stage`, `pid1_reap_probe`, `seccomp_probe`, `job_control`, `vdso_probe` via `cargo run -p tools -- test <name>`. Expected: all `[PASS]`.

- [ ] **Step 2: Tick TODO item 5**

Mark item 5 done with evidence (markers seen, commit refs for gap-fixups, any deferred gap as its own new TODO line).

```bash
git add docs/TODO.md docs/superpowers/specs/2026-12-05-pid1-reaping-design.md
git commit -m "docs: bubblewrap acceptance green; tick TODO item 5"
```
