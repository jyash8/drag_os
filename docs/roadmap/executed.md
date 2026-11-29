# Executed — Phases 0–1

Everything in this file is **already implemented** in the working tree (some of
it was present as uncommitted work before this session; it is recorded here so
the next agent knows it is not still to do).

---

## Phase 0 — Reusable tracing utility (DONE)

**Goal:** replace ad-hoc diagnostics (scattered `cfg!(feature="dsp_verbose"){ dprintln! }`,
subsystem-local `AtomicBool` flags, hardcoded `pid==12` print hacks, and a dead
per-syscall census) with one category-based trace facility.

### What changed

- **New `crates/kernel/src/trace.rs`** — the reusable facility:
  - `TraceId` enum (categories: Syscall, Gpu, Input, Net, Sched, Fs, Mm, Module)
  - `set_trace(id, on)` / `trace_enabled(id)` over a `[AtomicBool; N]` array
  - `trace!` macro: **zero-cost when disabled** (`#[cfg(any(feature="trace", feature="dsp_verbose"))]` →
    expands to nothing; at runtime = one relaxed atomic load + branch). Routes
    to debugcon via `dprintln!` (never COM1), keeping the `[tag]` log convention.
  - 3 unit tests (`tag_mapping…`, `flags_are_independent_and_toggle`,
    `trace_macro_compiles_with_arguments`) — run in the guest via `tools test`.
- **`crates/kernel/Cargo.toml`** — added feature `trace = []`.
- **`crates/kernel/src/lib.rs`** — added `pub mod trace;`.
- **`crates/kernel/src/arch/x86_64/syscalls/mod.rs`**:
  - Removed dead `SYSCALL_COUNTS` census (static + per-syscall increment; it had
    **no reader** — the "8s stats dump" it referenced does not exist).
  - Converted four hardcoded debug hacks to `crate::trace!(TraceId::Syscall, …)`:
    - `read` (was `[READ-FD8]` keyed on `pid==12 && tid==17 && fd==8`)
    - `poll` (was `[EPHY-POLL]` keyed on `pid==12`)
    - `connect` (was `[EPHY-CONNECT]` keyed on `pid==12`)
    - `futex` (was `[EPHY-FUTEX]` keyed on `pid==12`)
    - This also **removed COM1 pollution** — the old hacks printed via `println!`
      (harness-facing serial); tracing now goes to debugcon.
- **`crates/kernel/src/drivers/drm/mod.rs`** — `trace()` now delegates to
  `trace_enabled(TraceId::Gpu)`; removed the always-dead `DRM_TRACE` static.

### Verification

- `cargo build --release -p kernel --target x86_64-unknown-none` → exit 0.
- QEMU test suite (`cargo run -p tools -- test`) was launched to validate the
  trace tests and confirm no regression — **check its result before assuming
  green** (see "Pending verification" below).

### Known open sub-items (small)

- Runtime enable is not yet reachable: `set_trace` has no caller. Suggested: a
  boot arg or a debug hook (or `sysctl`-style path) to set flags at runtime.
- The remaining `dsp_verbose`/`trace_syscalls` sites in `fsio.rs`, `misc.rs`,
  `time.rs`, `smp.rs` still use the old `cfg!(feature="dsp_verbose"){ dprintln! }`
  pattern; migrating them to `trace!` is optional polish (Phase 0.2).
- `DIAG_TRACE_BUDGET` (DRM submit-path throttle) is a *separate* facility and
  was intentionally left untouched.

---

## Phase 1 — Eliminate hand-maintained load-bearing constants (DONE)

**Goal:** make the §16 "silent rot" constants machine-derived so a stale value
fails the build instead of corrupting at runtime.

### Already done before this session (verified)

- **1.1 Trampoline offsets** — `crates/kernel/build.rs` assembles
  `trampoline.asm` with nasm, parses the `-l` listing, extracts
  `entry_slot`/`cr3_slot`/`stack_slot` offsets, emits them as generated
  constants (`trampoline_offsets.rs`), and asserts 8-alignment, adjacency, and
  in-bounds. Kernel reads them via `include!(concat!(env!("OUT_DIR"), …))`.
- **1.3 KTEXT bounds** — `tasks.rs` uses linker symbols
  `__kernel_text_start`/`__kernel_text_end` (via `init_ktext_bounds()`); the
  hand-written `KTEXT_START/END` are now only a documented fallback.

### Implemented in this session

- **1.2 Single-sourced `MAX_CPUS` + harness guard:**
  - New `crates/shared/src/cpu.rs` → `pub const MAX_CPUS: usize = 4;`
    (single source of truth).
  - `crates/kernel/src/smp.rs`: `pub const MAX_CPUS: usize = 4;` →
    `pub use shared::cpu::MAX_CPUS;` (all `crate::smp::MAX_CPUS` uses keep working).
  - `crates/tools/src/qemu.rs`: `build_command()` asserts
    `smp <= shared::cpu::MAX_CPUS` before QEMU starts (fires loudly instead of
    memory corruption).
  - `crates/tools/Cargo.toml`: added `shared = { path = "../shared" }`.

### Verification

- Kernel + tools both build clean (exit 0).

### Note on the runtime side

`smp.rs` already had runtime guards from prior work: `if count < MAX_CPUS`
when recording MADT entries, `APIC_ID_TO_CPU_INDEX` bounds checks, clamping to
`MAX_CPUS`, and a `dprintln!` warning when MADT reports more CPUs than
`MAX_CPUS`.

---

## Pending verification

- [ ] **QEMU test suite result** for the Phase 0 trace change. A `tools test`
      run was started and **timed out after 420s (exit 143, SIGTERM) with no
      captured output** — verification is inconclusive, NOT green. It may have
      been merely slow (suite can exceed 7 min) or the harness may have hung.
      Re-run with a larger timeout (`cargo run -p tools -- test`, e.g. 15 min)
      and confirm. If any test fails, see AGENTS.md §0a (sink/COM1 rules)
      before assuming a kernel bug — a sink failure fails *all* tests
      identically.
