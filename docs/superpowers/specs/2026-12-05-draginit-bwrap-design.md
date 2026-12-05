# draginit supervisor rework + bubblewrap acceptance — design

**Date:** 2026-12-05
**Status:** approved in chat 2026-12-05; written spec for review.
**Predecessors:** `2026-12-05-pid1-reaping-design.md` (sub-project 1:
PID 1/reaping, bubblewrap audit §"Bubblewrap prerequisites"),
`docs/TODO.md` items 2 (draginit supervisor rework) and 5 (bubblewrap
acceptance). Sub-projects 3 (seccomp hardening) and 6 (Verus
remediation) are complete; the Epiphany-boot wedge is fixed (per-process
mm-lock, `tasks/mm_lock.rs`), unblocking item 5.

This spec covers the two remaining scheduled sub-projects the user
selected for planning on 2026-12-05. Cgroups v2 (TODO item 4) is
**deferred** — `CLONE_NEWCGROUP` exists and bwrap needs no real
hierarchy for a basic run.

Execution order: **A (draginit) first, then B (bwrap acceptance).**
A is small and self-contained; B exercises the PID-1/reaping stack
A supervises.

---

## Sub-project A — draginit supervisor rework

### Problem (current `userspace/draginit/src/main.rs`, 519 lines)

- Reap loop polls `waitpid(-1, WNOHANG)` every 100 ms
  (`main.rs:497-518`): up to 100 ms zombie latency, constant wakeups.
- Restart path calls `sleep(restart_delay_ms)` **inside** the reap
  loop (`main.rs:504`): while one service waits out its delay, no
  other child is reaped (zombies accumulate; adoption still works
  because the kernel reparents to PID 1 regardless).
- `on-failure` restart policy is a stub: "same as never for v1"
  (`main.rs:509-510`).

### Design

Replace the poll loop with an event loop (`poll(2)` over two fds):

- **signalfd** with `SIGCHLD` blocked in draginit (and `SIGTERM`/
  `SIGINT` if already handled — keep current disposition otherwise).
  On SIGCHLD: drain `waitpid(-1, WNOHANG)` until `ECHILD`/0, logging
  each reap as today ("unknown pid" path retained — adopted orphans
  are expected).
- **timerfd** (`CLOCK_MONOTONIC`) set to the earliest pending restart
  deadline. On expiry: restart every service whose deadline passed.
- `poll()` timeout = time to next deadline (or `-1` when no restart
  is pending — pure event-driven park; PID 1 never exits, per the
  existing invariant at `main.rs:511-513`).

Restart policy:

- `always`: restart on any exit.
- `on-failure`: restart only on non-zero exit code or death by signal.
- Per-service backoff state: `attempt` counter; delay =
  `min(restart_delay_ms * 2^attempt, backoff_cap_ms)` with
  `backoff_cap_ms` a new config key defaulting to 30 000; absent key
  means cap = `restart_delay_ms` (fixed delay, exactly today's
  behaviour). `attempt` resets when a run lasted ≥ 60 s
  (stable service) — checked at reap time from the spawn timestamp.
- No `sleep()` anywhere in the loop; services restart independently
  (parallel supervision already true at boot, now also true on restart).

Stdio/log routing: **unchanged in this sub-project** — services keep
inherited stdio (draginit's stdout is `/dev/ttyS0` in test mode /
the VT on the desktop; the AGENTS.md §0a sink rules depend on this).
Draginit lifecycle logs gain no new format. Per-service pipe
prefixing is a stretch task, only if the event loop lands cleanly
and time remains; it must not regress §0a visibility.

Config compatibility: existing unit TOMLs (`restart`,
`restart_delay_ms`) keep working; `backoff_cap_ms` is additive.

### Verification (A)

- Boot smoke: normal unit set (dbus, mywima, foot, Epiphany path)
  comes up; draginit log shows immediate reap behaviour (no 100 ms
  cadence — verified by code inspection + log timestamps on a
  short-lived unit).
- Crash-loop check: a temporary `restart = "always"` unit whose
  command exits 1 immediately must (a) restart with growing delays,
  (b) not delay reaping/restart of a second service, (c) never block
  the loop. Done manually in a boot; the unit is removed afterwards
  (not shipped).
- Regressions: `pid1_reap_probe`, `vdso_probe`, `seccomp_probe`,
  `job_control` PASS (kernel unchanged, but draginit is PID 1 —
  sanity).

## Sub-project B — bubblewrap acceptance

### Problem

`initrd/bwrap_test.c` hand-rolls the namespace syscalls; the real
`bwrap` binary has never run on DragOS. Per the audit in the PID 1
spec, remaining gaps: binary staging, `/proc` local-pid translation
(partial), `--dev` binds verification, devpts unknown/optional.

### Design

1. **Staging** (`crates/tools/src/build_fs.rs`): new `stage_bwrap()`
   following the `stage_epiphany` pattern — copy host `/usr/bin/bwrap`
   to guest `/usr/bin/bwrap`, plus its `ldd` closure (`libcap.so.2`,
   libc, …) into the guest library paths used by other staged
   binaries. Fail the fs build loudly if the host binary is absent
   (same contract as other staged host binaries).

2. **Probe** (`initrd/bwrap_accept.c`, static, following the
   `seccomp_probe` pattern): 
   - `setuid(1000)` first (unprivileged path — as root bwrap skips
     userns and proves nothing; needs `/etc/passwd` uid-1000 entry or
     raw `setuid` — acceptance will confirm; `setuid` syscall itself
     is present).
   - Redirect stdout/stderr to `/dev/ttyS0` (AGENTS.md §0a: test
     output must reach COM1; guest stdout alone is invisible).
   - `exec`:
     `bwrap --unshare-all --die-with-parent --proc /proc --dev /dev --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib /bin/sh -c 'id; echo PID=$$; head -2 /proc/self/status; echo BWRAP_ACCEPT_OK'`
     (bind list adjusted to what the guest rootfs actually contains;
     `--symlink` for `/bin/sh` if needed).
   - Print `BWRAP_ACCEPT_RC=<code>` after waitpid.

3. **Test case** (`crates/tools/src/test_runner.rs`): `bwrap_accept`,
   `gl_only: false`, timeout 60 s, expected markers: `BWRAP_ACCEPT_OK`,
   `uid=1000` (payload identity), payload pid `1` (prints `PID=1`),
   `BWRAP_ACCEPT_RC=0`. Milestone markers during development:
   `BWRAP_STAGE_OK` (binary execs, `--version` runs) before the full
   sandbox case.

4. **Gap-fixups** (in owning subsystems, recorded against the PID 1
   spec audit table; expected, in likely order):
   - `/proc` in the new pid namespace: payload's `/proc/self` must
     resolve and numeric entries must use local pids. Today procfs
     is global-synthetic with `/proc/self/fd` readlink faked;
     fix = pidns-aware translation in procfs lookups for the
     remounted `/proc` (or a narrow fix for what bwrap/payload
     actually read during acceptance — decide from failures, not
     speculation).
   - `--dev` binds: device-node creation/bind on tmpfs during
     sandbox setup.
   - devpts: only if acceptance hits it (`--devpts` is *not* in the
     acceptance args; note as known-optional).

### Verification (B)

- `cargo run -p tools -- test bwrap_accept` PASS (markers above).
- Existing `bwrap_test` case still PASS.
- Regressions: `pid1_reap_probe` (ns teardown exercised by
  `--die-with-parent`), `seccomp_probe`, `job_control` PASS.
- TODO item 5 ticked only when the acceptance case passes cleanly;
  any remaining gap becomes a new TODO line with evidence, not a
  silent drop.

## Out of scope

- Cgroups v2 hierarchy/controllers (TODO item 4, deferred).
- draginit per-service stdio pipe prefixing (stretch, A).
- Multi-extent uid/gid maps (bwrap writes single-line; EINVAL stands).
- MS_SLAVE propagation model (accepted no-ops stand).
- Full-desktop bwrap (acceptance is the headless uid-1000 sandbox).

## Risks

- Host `bwrap`/glibc version skew vs guest staging: guest rootfs is
  assembled from host binaries (Epiphany precedent), so `ldd` closure
  staging should match; loud fs-build failure if not.
- `/proc` pidns translation may turn out larger than a gap-fixup
  (full procfs rework). Mitigation: acceptance args use only
  `/proc/self` reads; scope the fix to what fails, record the rest.
- draginit poll loop: signalfd requires blocking SIGCHLD before
  `fork`ing services (children inherit the mask — services must
  unblock or exec resets it: `execve` preserves signal mask, and
  glibc threads expect SIGCHLD unblocked; so spawn must unblock
  SIGCHLD in the child between fork and exec). This is the one
  correctness trap in A; called out in the plan as an explicit step.
