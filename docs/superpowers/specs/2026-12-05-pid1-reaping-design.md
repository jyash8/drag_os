# PID 1 Protection + Proper Reaping — Design

Date: 2026-12-05
Status: Approved design (pending written-spec review)

## Context

DragOS currently has no kernel PID-1 protections and incomplete reaping:

- No reparenting: when a process exits, its children keep the dead
  process as `ppid` (`crates/kernel/src/tasks.rs`, `exit_thread_internal`
  ~L886). The exit path notifies the parent with SIGCHLD (L1049-1061)
  but never touches the dying process's own `children` list. Once that
  zombie is reaped and removed from `PROCESS_TABLE`, grandchildren's
  exit notifications go nowhere and the grandchildren themselves leak
  in `PROCESS_TABLE` forever, because `sys_wait4` only reaps processes
  on the caller's `children` list.
- No PID-1 armour: `sys_kill` (`arch/x86_64/syscalls/proc.rs:1057`)
  has no init special-casing; signal delivery has no `pid == 1` checks
  anywhere in `tasks.rs`.
- SIGCHLD is queued on child death, but there is no `SIG_IGN` /
  `SA_NOCLDWAIT` auto-reap semantics: zombies always persist until
  `wait4`.
- No child-subreaper support: `prctl(PR_SET_CHILD_SUBREAPER)` is not
  implemented.

Linux semantics targeted here (the standard DragOS parity bar,
AGENTS.md §0 — a program must not be able to tell this isn't Linux):

1. Orphaned processes are reparented to the nearest ancestor marked
   as a child subreaper, or to the init of their pid namespace.
2. Signals sent to a namespace init are only delivered if a handler
   is installed; `SIGKILL`/`SIGSTOP` from within the namespace are
   always ignored for init (an ancestor namespace may still SIGKILL
   it). Init exiting is fatal: for the global init the kernel panics;
   for a namespace init, the namespace is torn down.
3. If the parent's SIGCHLD disposition is `SIG_IGN`, or its handler
   was installed with `SA_NOCLDWAIT`, dead children are auto-reaped
   immediately instead of lingering as zombies.

## Scope

In scope (this sub-project):

- Kernel reparenting on process death, with subreaper-chain adoption.
- `prctl(PR_SET_CHILD_SUBREAPER)` / `PR_GET_CHILD_SUBREAPER`.
- SIGCHLD auto-reap when disposition is `SIG_IGN` or handler has
  `SA_NOCLDWAIT`.
- PID-1 (namespace-init) signal protection at both the send sites
  (`kill`/`tkill`/`tgkill`) and the delivery boundary.
- Global-init exit → kernel panic; pidns-init exit → namespace
  teardown (SIGKILL remaining members), no panic.
- Guest probe test covering the above; regression tests.

Out of scope (separate sub-projects, in planned order):

2. draginit supervisor rework (event-driven reaping, per-service
   stdio, restart backoff).
3. Seccomp hardening audit.
4. Cgroups v2 (today `CgroupNamespace` in `fs/ns.rs:411` is an empty
   placeholder — "no cgroup hierarchy exists in this kernel").
5. Bubblewrap acceptance: stage `bwrap` + `libcap` and make an
   unprivileged sandbox run end-to-end (see audit below); gap fixups
   discovered there land in whichever sub-project owns the area.

These four follow-ups are **tracked commitments, not dropped scope**:
each gets its own spec → plan → implementation cycle, scheduled
after this sub-project lands, and they are recorded in
`docs/TODO.md` under "Tracked follow-up sub-projects" so they cannot
be silently forgotten. This programme is not complete until all
four are done.

## Design

### 1. Process state additions (`tasks.rs`)

- `Process.is_child_subreaper: bool`, default `false`, cleared on
  `fork_from` (children do not inherit subreaper status — Linux
  semantics; `CLONE_PARENT` thread-group behaviour unchanged).
- Helper `is_init_process(proc) -> bool`: the process's local pid in
  its own pid namespace is 1, i.e.
  `proc.namespaces.pidns.to_local(proc.pid) == Some(1)` (root ns:
  global pid 1). Centralised so the send path and the delivery guard
  can never disagree.

### 2. Reparenting on death (`exit_thread_internal`)

Runs on the last-thread-exit branch, after the dying process is
marked `Zombie` and its fd table taken, before parent notification:

1. Drain the dying process's `children` list under its lock.
2. For each orphan, resolve the adopter:
   - Walk the ancestor chain via `ppid` links from the dying process
     upward (snapshot `Arc`s under brief `PROCESS_TABLE` locks, then
     lock each process alone — same lock pattern as the existing
     exit notification at tasks.rs:1034-1061; never hold `SCHEDULER`
     across `process.lock()`, AGENTS.md §1).
   - First ancestor with `is_child_subreaper == true` **and resident
     in the orphan's pid namespace** adopts.
   - Otherwise the init of the orphan's pid namespace adopts
     (found by scanning `PROCESS_TABLE` for `to_local(pid) == 1` in
     that namespace; the global init is the root-namespace case).
   - Zombie ancestors are skipped (a zombie cannot adopt); the walk
     continues past them via their stored `ppid`.
3. Rewrite each orphan's `ppid` to the adopter's global pid and push
   the orphan's `Arc` onto the adopter's `children` list.
4. If an orphan is already a zombie, send the adopter the standard
   SIGCHLD (`pending` bit + `SigInfo` queue, exactly as the existing
   parent-notification code does) and run the auto-reap check (§3)
   against the adopter.

Edge cases:

- Dying process is itself a pidns init: before reparenting, SIGKILL
  every remaining process whose pid namespace is the dying init's
  namespace (Linux: namespace death kills all members). Those deaths
  go through the normal exit/reparent path; no kernel panic unless
  the dying init is the global PID 1.
- Dead-namespace fallback: if the orphan's namespace init is
  dead/absent (the teardown case above), adoption escapes the dead
  namespace to the nearest living subreaper ancestor outside it,
  else the global init — mirroring Linux's `zap_pid_ns_processes`
  outcome (zombies reap out of the dead namespace rather than
  stranding there). Same-namespace subreaper and a live ns init
  always take precedence over this fallback.
- No adopter found (should be impossible while the global init
  lives): orphan keeps its dead `ppid`; behaviour degrades to
  today's leak rather than corrupting another process's list.
- Self-reparenting cycles: adopter search excludes the dying
  process and terminates at the namespace init, which has local
  pid 1 and cannot be its own ancestor.

### 3. SIGCHLD auto-reap

At child death (after reparenting resolution, so `ppid` is final),
inspect the parent's SIGCHLD disposition:

- `SIG_IGN` → fully reap now: remove the child from `PROCESS_TABLE`
  and from the parent's `children`; do **not** queue SIGCHLD.
- Handler installed with `SA_NOCLDWAIT` (flag read from the parent's
  per-signal handler record) → fully reap now as above, but queue
  SIGCHLD as normal.
- Otherwise → zombie persists until `wait4`, current behaviour.

`SigAction` already retains `sa_flags` per signal (`tasks.rs`
`Process.sigactions`, consulted at delivery time), so `SA_NOCLDWAIT`
is read directly from the parent's SIGCHLD entry (add the ABI
constant if absent).

### 4. PID-1 signal protection

Single predicate used by all send sites in `proc.rs`
(`sys_kill` positive-pid path, `sys_tkill`, `sys_tgkill` — there is
no separate killpg entry point; `sys_kill` with `pid <= 0` currently
succeeds without signalling any group, and that behaviour is
unchanged here) **and** by the delivery boundary in `tasks.rs`
(`resume_with_signals` / handler resolution, AGENTS.md §8 — the
drop happens before any `Delivery::Die` is produced):

- Target `is_init_process(target)` and signal has no handler
  installed on the target → drop the signal (send sites return
  success 0, matching Linux's silent-ignore from the sender's POV).
- `SIGKILL` / `SIGSTOP` to init → drop unless the sender's pid
  namespace is a strict ancestor of the target init's namespace
  (walk `PidNamespace` parent links). A same-namespace sender —
  including init signalling itself — is dropped.
- `SIGCONT` and `SIGCHLD` are never blocked by the no-handler rule
  (they are the innocuous signals Linux always lets through).

The ptrace shortcut in `sys_kill` (queue-and-stop for traced
processes) must not bypass this: a traced init goes through the
same predicate before the ptrace branch.

### 5. Init exit

In `exit_thread_internal`, if the exiting process `is_init_process`:

- Global PID 1 (local pid 1 in the root namespace): after the
  reparenting/teardown steps, `panic!("Attempted to kill init")`.
  Deterministic halt, matching Linux. (draginit never exits in
  normal operation; this only fires on `exit_group` bug or fatal
  signal with a handler.)
- Non-global namespace init: namespace teardown (§2 edge case) and
  normal zombie handling; no panic. Bubblewrap-style pidns
  supervisors exit routinely.

### 6. prctl

`sys_prctl` additions:

- `PR_SET_CHILD_SUBREAPER (36)`: set `is_child_subreaper` on the
  current process; return 0.
- `PR_GET_CHILD_SUBREAPER (37)`: write the flag (0/1) to the user
  pointer arg; return 0 (Linux returns the value via the pointer,
  0 in rax).

## Lock ordering (AGENTS.md §1)

All new walks follow the established exit-path pattern:

```
PROCESS_TABLE (brief, clone Arc, drop)
  -> process.lock() one at a time (innermost)
  -> SCHEDULER only after process locks dropped
```

The ancestor walk never holds two process locks simultaneously
(except the documented `sys_wait4` parent→child pattern, which the
walk does not need). No new lock is introduced; `is_child_subreaper`
is read/written under `process.lock()` like every other `Process`
field.

## Files touched

- `crates/kernel/src/tasks.rs` — `Process.is_child_subreaper`,
  `is_init_process`, reparenting in `exit_thread_internal`,
  auto-reap decision, delivery-guard predicate, init-exit panic.
- `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — send-site
  predicate in kill/tkill/tgkill, prctl 36/37.
- `crates/kernel/src/arch/x86_64/syscalls/sig.rs` — unchanged
  (`sa_flags` already retained in `SigAction`); listed only to
  confirm no change is needed there.
- `crates/kernel/src/verus/signals.rs` — extend with init-ignore
  proofs if the predicate fits the existing model (44 proofs today;
  new proofs for "init without handler never dies from SIGKILL").
- `scripts/build-fs.sh` — stage the new probe binary.
- Guest probe source under `initrd/` (built from source pattern of
  existing probes).

draginit (`userspace/draginit`) is **not** changed in this
sub-project: its existing `waitpid(WNOHANG)` loop already reaps
adopted orphans ("reaped unknown pid" path), so it benefits without
modification. Its event-driven rework is sub-project 2.

## Testing

New guest probe `pid1_reap_probe` (test-harness case):

1. **Subreaper adoption:** probe marks itself subreaper, forks
   middle child, middle forks leaf and exits; leaf asserts
   `getppid() == probe_pid`; leaf exits; probe's `wait4(-1)`
   reaps leaf. Also covers the no-subreaper fallback where the
   adopter is pid 1 (asserted in the test-mode shell, pid 1).
2. **SIG_IGN auto-reap:** set `SIGCHLD` to `SIG_IGN`, fork a child
   that exits, sleep briefly, assert `wait4(-1) == ECHILD` and
   `/proc/<child>` is gone.
3. **PID-1 protection:** `kill(1, SIGKILL)` and `kill(1, SIGTERM)`
   return 0; afterwards pid 1 (test shell) still responds (probe
   prints its success marker to COM1 via `/dev/ttyS0` redirect, per
   AGENTS.md §0a).
4. **prctl round-trip:** set/get subreaper flag.

Regression: `job_control`, `job_control_stop`, `epoll_basic`,
`nginx_server` (fork-heavy), plus a normal boot smoke (mywima +
Epiphany start; dbus-spawned orphans adopted and reaped by draginit
rather than leaking).

## Bubblewrap prerequisites (audit, 2026-12-05)

Bubblewrap (`bwrap` 0.13.1 on the host; needs `libcap.so.2`) is the
end-to-end acceptance test for this whole stack: it unshares
user/mount/uts/ipc/net/pid namespaces, writes uid/gid maps, builds a
tmpfs rootfs with bind mounts, `pivot_root(".", ".")`, remounts
`/proc` for the new pid namespace, drops the capability bounding
set, sets `PR_SET_NO_NEW_PRIVS`, installs a seccomp trap for
post-setup namespace/mount syscalls, then execs the payload as
pid 1 of the new namespace. Audit against today's tree (several
bwrap-driven fixes already landed in earlier work):

| Requirement | Status today | Remaining gap |
|---|---|---|
| `CLONE_NEWUSER/NEWNS/NEWUTS/NEWIPC/NEWNET/NEWPID/NEWCGROUP` via clone + unshare, incl. the `CAP_SYS_ADMIN`-in-userns exception | Present (`proc.rs`, `misc.rs` `sys_unshare`) | — |
| `/proc/self/uid_map`·`gid_map`·`setgroups` writes | Present, single-extent only (`fs/procfs.rs`) — matches bwrap's single-line writes | Multi-extent maps return EINVAL (acceptable for bwrap) |
| Mount-ns stacking, `pivot_root(".", ".")`, `umount2(MNT_DETACH)` | Present (AGENTS.md §12 invariants) | — |
| tmpfs rootfs, device-node creation on tmpfs, devtmpfs | Present basic (`fs/tmpfs`, mount.rs) | Verify bwrap `--dev` binds during acceptance |
| `MS_REC\|MS_SLAVE\|MS_PRIVATE` | Accepted no-ops (no propagation model) | — |
| `PR_SET_NO_NEW_PRIVS`, `PR_SET_DUMPABLE` | Present (dumpable fix was bwrap-driven) | — |
| `PR_CAPBSET_DROP/READ`, `capset` | Present | — |
| Seccomp trap after setup (`SECCOMP_RET_KILL_PROCESS` enforced in dispatcher, unknown actions fail-closed) | Present (`syscalls/seccomp.rs`, `mod.rs` dispatch) | Install-path hardening audited in sub-project 3 |
| Payload runs as pid-ns init; its exit is waitable by the outer supervisor; ns death SIGKILLs members; orphans inside the ns reparent to ns init | **Gap — covered by this sub-project** (§2 teardown, §4 ancestor rule, §5 non-global init must not panic) | This spec |
| `/proc` remounted for the new pid namespace (`/proc/self`, numeric entries in local pids) | Partial: procfs is global-synthetic, `/proc/self/fd` readlink is faked in `sys_readlinkat` | Verify local-pid translation during acceptance; fix in acceptance gap-fixups |
| `sethostname` (UTS ns), `setns`, rlimits | Present | — |
| `devpts` mount | Unknown | Optional bwrap path (`--devpts`); check only if acceptance needs it |
| bwrap binary staged in guest | **Absent** (host `/usr/bin/bwrap` 0.13.1 + `libcap.so.2` exist) | Stage via `stage_bin_with_libs` in acceptance sub-project |

Acceptance test (sub-project 5): test-mode probe drops to uid 1000
(bwrap's unprivileged path — as root it would skip userns entirely
and prove nothing), then execs
`bwrap --unshare-all --die-with-parent --proc /proc --dev /dev --ro-bind /usr /usr /bin/sh -c 'id; head -2 /proc/self/status; echo BWRAP_OK'`,
asserting the markers reach COM1. Failures found there are fixed in
the owning sub-project (or as small gap-fixups recorded against
this section).

## Risks / open points baked into this design

- Namespace-init detection scans `PROCESS_TABLE` on the no-subreaper
  fallback path only — O(n) per orphaned exit, acceptable at
  DragOS's process counts; subreaper hits short-circuit the scan.
- The ancestor walk crosses pid namespaces when a subreaper search
  starts from a process in a child namespace: ancestors above the
  namespace boundary are not in the orphan's namespace and are
  skipped by the residency check; the namespace init is the floor.
- `panic!` on global-init exit turns a draginit bug into a halted
  guest rather than a silent zombie system — intentional, and
  matches Linux. draginit's main loop never exits by construction.
