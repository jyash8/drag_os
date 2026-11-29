# Remaining — Phases 2–6 (Forward Plan)

Priorities: **Phase 2** (god-files/dispatcher) then **Phase 3** (global state)
are the highest-value structural work. Phases 4–6 are ongoing hygiene/scaling.
Phases are independent where noted, so they can be parallelized by multiple
agents; but each should be landed and verified (build + `tools test`) before the
next is opened, because the codebase's invariants (AGENTS.md) are tightly
interlocked.

Common verification for every phase:
```
cargo build --release -p kernel --target x86_64-unknown-none
cargo build -p tools
cargo run -p tools -- test
```

---

## Phase 2 — Dissolve the god-files / dispatcher (DONE candidates: none)

Current offenders (lines of code):
- `syscalls/mod.rs` — the 241-arm `match` dispatcher with inline branch logic
- `arch/x86_64/syscalls/fsio.rs` — ~4,715 LOC
- `drivers/drm/mod.rs` — ~4,467 LOC
- `arch/x86_64/syscalls/net.rs` — ~2,253 LOC
- `tasks.rs` — ~2,791 LOC

### 2.1 Extract the syscall-9 mmap decision tree from the dispatcher
- **Where:** `arch/x86_64/syscalls/mod.rs`, arm `9 => { … }` (anonymous vs
  device vs DMA-buf vs io_uring ring vs file-backed mmap, ~80 lines).
- **Do:** move into a new `arch/x86_64/syscalls/mmap.rs` (`fn mmap_syscall(...)`),
  keep the dispatcher arm as a thin call. Preserve the exact dispatch order
  (hostmem_translate → resolve_dumb_mmap → io_uring ring → dma-buf → mmap_file).
- **Risk:** low; pure extraction. Careful with return paths.
- **Accept:** build green; behavior unchanged.

### 2.2 Split `drivers/drm/mod.rs`
- Move generic DRM core (CRTC/encoder/connector/framebuffer/dumb-buffer state,
  ioctl dispatch, `GLOBAL_DRM`) out of `mod.rs` into `core.rs`; keep `mod.rs`
  as a thin re-export. Do not reorganize the `virtgpu_*` submodules.
- Accept: build green; no behavior change.

### 2.3 Split `fsio.rs`
- Into per-category handler modules: fd ops (open/close/dup/ioctl), dir ops
  (mkdir/unlink/rename/readdir), file ops (read/write/seek/truncate), mount ops
  (mount/umount/pivot_root/chroot).
- Accept: build green; no behavior change.

---

## Phase 3 — Reduce global state

- Convert `pub static mut` → safe `Atomic*`/`OnceCell`/`Mutex` wrappers:
  `SYSCALL_STACK`, `CPU_STATE`, `SHELL_CTX`, `BOOT_RNG_SEED`, `KERNEL_CR3`.
  (Inventory: `grep -rn "pub static mut" crates/kernel/src`.)
- Introduce a `KernelEnv`/driver-registry concept so subsystems receive state by
  injection instead of reading `GLOBAL_DRM`-style singletons. This is the
  biggest-ticket item; scope a *subset* first (start with one subsystem) rather
  than a big-bang.
- **Risk:** high (touches concurrency). Respect lock ordering §1. Verify with
  full `tools test`.

---

## Phase 4 — VFS LSP + extensibility

- Add a shared behavioral contract test across `ext2`/`ext4`/`vfat` (the
  `FileNode`/`Filesystem` traits) so silent under-delivery (e.g. the empty-vfat
  shim) becomes loud. Mirror the style of the Verus/debug-checker invariants.
- Replace the `VNode` god-enum with trait-object growth or a sealed pattern so
  adding a node kind does not require editing every exhaustive `match`.
- **Risk:** medium. `VNode` is matched in many places; do incrementally.

---

## Phase 5 — Scalability

- Per-CPU runqueues to reduce single `SCHEDULER` lock contention.
- Make `MAX_CPUS` usable above 4 (it is a const; raising it changes many array
  sizes — verify no array is indexed beyond it). The harness guard from Phase 1
  enforces `-smp <= MAX_CPUS`.
- **Risk:** high (scheduler core). This is a research-grade change; consider a
  separate branch.

---

## Phase 6 — Tooling / CI hygiene

- Pin `rust-toolchain`, enforce `clippy` + `rustfmt` in CI, add
  `cargo deny`/`miri`.
- Reduce the ~150-warning baseline (many are `unused imports`/`unused mut`).
- **Risk:** low; mechanical. Do not let clippy churn obscure behavior changes.

---

## Other recorded ideas (backlog)

- Runtime-reachable trace enablement (finish Phase 0.4): a boot arg or debug
  hook to call `set_trace` so `[syscall]`/`[gpu]` tracing can be switched on
  without a code edit.
- Decide/fold `DIAG_TRACE_BUDGET` into the trace facility as an optional
  per-category budget (currently it is a separate DRM-only throttle).

---

## General notes for the continuing agent

- **Never break AGENTS.md invariants.** If you must change one, state why it's
  safe and where the replacement invariant lives.
- **Test harness discipline (§0a):** anything a test asserts on must reach
  serial (`/dev/ttyS0` redirection). Do not "tidy" `headless: true` in
  `test_runner.rs`. Do not reintroduce `print!` into the `TtyDevice` write arm.
- **Prefer non-destructive changes**; keep diffs focused.
- The working tree has pre-existing uncommitted work across many files (fs, build
  tooling, userspace). Do not assume those are yours; treat them as the current
  baseline.
