# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current State
- **Browser sandbox:** `chromium_fedora_probe` **PASS (`13.92s`, full sandbox)**; `firefox_sandbox` (`FFH_SANDBOX=1 --gl`, all 6 sandboxes ON) launches full process tree + **HTTP/2 200** with **0** `seccomp sandbox violation` lines (screenshot/exit still exceeds 60s wait).
- **Verified earlier:** demand-paged `execve`, `FRAME_ALLOCATOR`/`DSO_CACHE` IRQ-safe `SpinLock`s, unified `pid`/`tid`, `LOCKDEP COUNT = 0`, all network/sandbox probes passing.

## This session (uncommitted)
- **Landlock VFS enforcement:** `landlock_create_ruleset/add_rule/restrict_self` now create real ruleset fds, store stacked domains on `Process` (inherited by fork), and enforce open/create/unlink/mkdir/rename in `syscalls/fsio.rs` (EACCES on denial; EPERM without `no_new_privs`).
- **Capabilities + mount flags:** `CAP_SYS_CHROOT` for chroot/fchroot; same-uid/CAP_KILL signal checks; CAP_SYS_PTRACE for ptrace; CAP_NET_RAW/CAP_NET_BIND_SERVICE/CAP_NET_ADMIN in net; `MS_NOEXEC` in exec; `MS_NOSUID` skips setuid/setgid on exec.
- **SMP race hardening:** `SpinLock` now publishes holder metadata before `holder_ready`; `space.rs:1933` `SAME-CPU REENTRY` still fired once on `2c764b10...` (ruling out stale-holder metadata), so `my_tid` + `saved_if` are now printed in the panic message (`spinlock.rs:192-209`). On `10e8927d...`: `chromium_fedora_probe` **4/4 PASS** (`20.66s–32.60s`), `mywima_chromium` PASS (`40.79s`).
- **cgroup fix:** added `dentry_remove_prefix("/sys/fs/cgroup/")` (`fs/mod.rs:928-936`, called from `fs/cgroup.rs:1101-1104`) on `subtree_control` writes to clear stale `DENTRY_CACHE` entries, and injected the updated `cgroup_probe` into `disk.img`.
- **Staging:** added `initrd/fbcap.c` (static fbdev PPM capture, built by `build-fs.sh`); `build-fs.sh` finds Firefox extract/tarball in `/tmp/opencode` or `artifacts` and explicitly stages `/usr/lib/librt.so.1`.
- **OOM killer:** added `crates/kernel/src/memory/oom.rs` (Linux-style `oom_badness`, PID 1 / `-1000` immunity, lock-safe `try_lock` victim scan + `SIGKILL`), `Process.oom_score_adj` (inherited on fork), `/proc/<pid>/oom_score{,_adj}` & `oom_adj` (plus `/proc/self/*`), `filemmap.rs` wiring, and `initrd/oom_probe.c` (**12/12 PASS**, `6.84s`).
- **`SECCOMP_RET_TRAP` fix:** `crates/kernel/src/syscalls/mod.rs:973-975` now passes `sys_no` (not `-ENOSYS`) to `deliver_self_signal_sync_at` so `uc_mcontext.gregs[REG_RAX]` matches Linux `syscall_rollback` — eliminated all Firefox `syscall 18446744073709551578` seccomp violations.
- **Warnings & build:** default release build passes with **0 warnings**; deployed & repacked kernel MD5 `2e33d56a7adf70c2ad16b46cfe6e1280` (`seccomp_probe` PASS `7.22s`).
- **Checks:** `cgroup_probe` **PASS (13/13, `CG_DONE failures=0`, `CG_RC=0`, `6.85s`)**; `fbcap.c` compiles with host gcc; `verify-verus-pins.sh` PASS (`54/54`); `verify-drm-pins.sh` PASS (`58` verified, 1 macro-absent); Verus `0.2026.12.23.ee52eac` (`1.100.1`) verifies `shootdown.rs` (`34 verified, 0 errors`).

## Not done / open
1. Landlock guest probe (`initrd/landlock_probe.c` + `test_runner.rs`) and Landlock/cgroup unit tests.
2. Watch for any future `space.rs:1933` `SAME-CPU REENTRY` (now prints `my_tid` + `saved_if`).
3. Verus models for Landlock, cgroup, and demand-paged `execve`.
4. `security.capability` xattr enforcement not implemented (xattr store still only `user.*`).
5. Firefox RDD sandbox fd `-1` follow-up; sandboxed `mywima_chromium` without `--no-sandbox`.
6. Suspend/resume (`S3`) and CPU idle/power management; full shutdown already syncs and powers off via `sys_reboot`.
7. Rare `fdatasync` stall and `[run-cpu]` double-dispatch (`probe_run47`).

## Next Step
1. Commit/push the verified uncommitted batch (Landlock, caps, mount flags, `holder_ready` + reentry diag, `dentry_remove_prefix`, `fbcap.c`, 0-warning cleanup).
2. Add `initrd/landlock_probe.c` + `test_runner.rs` case and run Landlock/cgroup unit tests.
3. Add Landlock/cgroup/exec-demand Verus models; then continue Firefox RDD and power-management work.
