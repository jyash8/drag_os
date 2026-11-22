# DragOS Kernel: Completed Work & Remaining Items

## Completed Work

### Spinlock Deadlock Detector Rework
Replaced `holder_rip`-based detection with a **`release_seq` progress counter**. See `crates/kernel/src/arch/sync/spinlock.rs`.

### All `SCHEDULER → process.lock()` Lock-Order Violations Fixed
Eight violations fixed by replacing blocking `process.lock()` with `try_lock()` under `SCHEDULER`. See `crates/kernel/src/tasks.rs` and `crates/kernel/src/smp.rs`.

### Socket Peer Credentials (`SO_PEERCRED`) + Netlink Dumps
Implemented `peer_cred` field on `SockInner`, captured at `sys_connect` time, installed by `sys_accept4`. `getsockopt(SO_PEERCRED)` returns the peer's credentials. Netlink dump replies now include `NLMSG_DONE` terminator. Netlink `sys_getsockname` reports kernel port id 0. See `crates/kernel/src/arch/x86_64/syscalls/net.rs`.

### Mount Namespace
Implemented `MountNamespace` with clone-from, pivot_root, mount_add/remove with `open_count` tracking. See `crates/kernel/src/fs/ns.rs` and `crates/kernel/src/fs/mount.rs`.

### Formal Verification (Verus)
Three Verus modules verify kernel invariants (40 proofs, 0 errors):
- `crates/kernel/src/verus/signals.rs` — Signal delivery (AGENTS.md §8)
- `crates/kernel/src/verus/mounts.rs` — Mount namespace (AGENTS.md §12)
- `crates/kernel/src/verus/sockets.rs` — Socket subsystem (AGENTS.md §11)

### Kernel Build Fixes
- Removed all `TEMP-DIAG` ad-hoc print instrumentation from `fsio.rs`, `net.rs`, `mod.rs`, `proc.rs`, `interrupts.rs`
- Kernel builds cleanly in debug and release

## Remaining Work

### `mywima` KMS compositor exits with `XDG_RUNTIME_DIR` error
mywima runs as uid 1000 via draginit but exits with "Error: Could not write to XDG_RUNTIME_DIR". Root cause: mywima runs as uid 0 in some contexts (e.g., `kms_fault` test runs it directly without `XDG_RUNTIME_DIR=/tmp`). Fix: ensure `XDG_RUNTIME_DIR=/tmp` is always set when launching mywima.

**Tests affected:** `kms_fault` (fixed with `XDG_RUNTIME_DIR=/tmp` in test command)

### Duplicate test case removed
Removed duplicate `audio_probe` entry in `test_runner.rs`.

### `sdl_vulkan_test` added as test case
Added as `gl_only: true` test case expecting `"[sdl_vulkan] SDL_Init OK"` and `"[sdl_vulkan] exit 0"`.

### Draginit cleanup
Added DRM device chmod (0o666) for uid 1000 GPU access in `bootstrap_env()`.
Removed `debug_journal_dispatch()` and `BADRIP2` TEMP-DIAG from `resume_with_signals()`.
EOF