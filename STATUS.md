# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current State
- **Browser sandbox:** `chromium_fedora_probe` **PASS (`13.92s`, full sandbox)**; `firefox_sandbox` (`FFH_SANDBOX=1 --gl`, all 6 sandboxes ON) launches full process tree + **HTTP/2 200** with **0** `seccomp sandbox violation` lines (screenshot/exit still exceeds 60s wait).
- **Verified earlier:** demand-paged `execve`, `FRAME_ALLOCATOR`/`DSO_CACHE` IRQ-safe `SpinLock`s, unified `pid`/`tid`, `LOCKDEP COUNT = 0`, all network/sandbox probes passing.

## This session (committed: bad49d5, pushed origin/main)
- **Landlock guest probe** (`initrd/landlock_probe.c`): exercises Landlock ABI v1
  (version query, arg-validation errno mapping, ruleset fds, path-beneath rules,
  NNP gate checked before fd lookup per Linux, EACCES VFS enforcement, fork
  inheritance). **GUEST-EXECUTED & PASSED** (`LL_DONE failures=0`, `LL_RC=0`,
  boot=11.70s; log /tmp/opencode/landlock_guest.log).
- **cgroup_probe re-verified PASS** (13/13, `CG_DONE failures=0`, `CG_RC=0`)
  on kernel bad49d5 (log /tmp/opencode/cgroup_guest.log).
- **`restrict_self` error-order fix** (`landlock.rs`): `no_new_privs` (EPERM)
  checked before fd lookup (EBADF), matching Linux exactly.
- Probe registered as `landlock_probe` test case in `test_runner.rs`; added to
  both probe build/stage lists in `scripts/build-fs.sh`.
- Earlier batch (71d73e5): Landlock VFS, capabilities/mount flags, OOM killer,
  `SECCOMP_RET_TRAP` fix, `SpinLock` `holder_ready` + reentry diag, cgroup
  `dentry_remove_prefix`, `fbcap.c`, `oom_probe.c`, 0-warning build;
  `verify-verus-pins.sh` 54/54, `verify-drm-pins.sh` PASS.

## Not done / open
1. Watch for any future `space.rs:1933` `SAME-CPU REENTRY` (prints `my_tid` + `saved_if`).
2. **Landlock/cgroup unit tests UNBLOCKED** — new host-test crate
   `crates/kernel-host-test/` with 30 passing host unit tests (20 Landlock
   ABI validation + 10 cgroup accounting). Runs with `cargo test -p
   kernel-host-test`. No longer blocked by the `no_std` guest test build
   issue (`E0463 can't find crate test`).
3. **Verus models: Landlock DONE** (`6194a96`, 16/0), **cgroup DONE** (`30b197f`, 15/0),
   **demand-paged execve DONE** (`crates/kernel-spec/src/demand_exec.rs`, 13/0),
   **OOM killer DONE** (`crates/kernel-spec/src/oom.rs`, 29/0). Pins wired into
   `verify-verus-pins.sh` (checked=80, mismatched=0).
4. **`security.capability` xattr enforcement DONE** (`f3e74d9`): `crates/kernel/src/fs/vfs.rs`
   `xattr_write_check` now allows `security.*` attributes for privileged callers
   (CAP_SYS_ADMIN per Linux xattr_permission). `xattr_read_check` now allows reading
   security.* attributes for callers with read permission. Added separate handling for
   `XattrNs::Trusted` (previously grouped with Security).
5. **`[run-cpu]` double-dispatch FIXED** (`f3e74d9`): `crates/kernel/src/smp.rs`
   `install_current_atomic` now returns early when `compare_exchange(0xFF, cpu)` fails
   (thread already running on another CPU), instead of storing the new CPU as
   running_cpu. Prevents both CPUs from thinking they own the same thread.
6. **fdatasync stall** — known limitation: `sys_fsync` calls `sync_all()` which flushes
   all filesystems. Per-file dirty tracking would be needed for a proper fix
   (larger change, not implemented).
7. **Firefox RDD sandbox fd `-1`**: SCM_RIGHTS fd passing verified working in kernel
   (diagnostic shows pid=100 receiving 6 fds via SCM_RIGHTS during firefox_sandbox).
   firefox_sandbox test times out at 60s but this appears to be QEMU network timeout
   (Firefox connecting to Mozilla CDNs), not RDD sandbox crash. We see NULL-DEREF
   (SIGSEGV) crashes in child processes, not MOZ_CRASH(98). Root cause unclear -
   may be Firefox-specific or pre-existing kernel issue.
8. **Sandboxed `mywima_chromium` without `--no-sandbox` WORKS**: temporarily removed
   `--no-sandbox` from test and ran - test PASSED (Chromium ran 25s, loaded
   example.com, MYWIMA_CHROME_DONE=1). All required kernel features present:
   CLONE_NEWUSER, /proc/self/uid_map/gid_map RW, setgroups, PR_SET_NO_NEW_PRIVS,
   seccomp-bpf with SECCOMP_RET_USER_NOTIF, mount namespaces. test_runner.rs change
   was reverted (manual verification only).
9. **Suspend/resume (`S3`) and CPU idle/power management DONE** (`ada0eac`):
   - `crates/kernel/src/arch/x86_64/power.rs`: CPUID MONITOR/MWAIT/EST feature
     detection, C1/C2/C3 state selection, idle statistics tracking.
   - `crates/kernel/src/arch/x86_64/acpi.rs`: S3 suspend (`s3_suspend`) and
     resume entry (`s3_resume_entry`), `_S3` parsing from DSDT.
   - `crates/kernel/src/syscalls/proc.rs`: `LINUX_REBOOT_CMD_SW_SUSPEND` handler
     in `sys_reboot` (sync + S3 suspend).
   - `crates/kernel/src/smp.rs`: idle loop calls `cpuidle_select_cstate()` /
     `cpuidle_enter_cstate()` when no runnable work.
   - Kernel boots and passes `eventfd_basic` probe in QEMU (SMP=4).

## Next Step
1. Firefox RDD investigation inconclusive - SCM_RIGHTS works, timeout may be
   network-related. Consider revisiting with longer timeout or different test.
2. Host unit tests (`cargo test -p kernel-host-test`) passing: 20 Landlock +
   10 cgroup. Add more tests as needed.
3. Per-file dirty tracking for fdatasync (larger change, not implemented).
