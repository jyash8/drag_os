# Ferrite Wave-2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Port four remaining Ferrite subsystems to DragOS: cycle profiling (prof), NVMe write-fence policy, DRM fence callbacks + sync_file fds, IOAPIC/x2APIC/TSC-deadline IRQ wiring, and mm/vm CAS install stages 2–3.

**Architecture:** Each item adapts a Ferrite module to DragOS seams (VNode dispatch, `arch::sync::spinlock`, slice-park waits, procfs nodes), landing as its own independently testable slice in dependency order: prof → nvme policy → drm_sync → irq wiring → mm CAS. The mm slice goes last because it touches the demand/COW install paths the earlier slices' regressions exercise.

**Tech Stack:** Rust (no_std kernel, nightly), QEMU test harness (`cargo run -p tools -- test`), guest probes in `initrd/*.c`.

**Spec:** Ferrite tree at `/tmp/opencode/ferrite/kernel/src/` (`prof.rs`, `nvme/policy.rs`, `drm_sync.rs`, `irq.rs`, `mm/vm.rs`); user directive 2026-12-08 "add 1,2,3 and also cheap extras" (items 1–3 = mm/vm stages, irq wiring, drm_sync; extras = prof, nvme policy).

## Global Constraints

- AGENTS.md invariants hold throughout: lock order `SCHEDULER → CPUS[k] → wait queues → process.lock()`; never `mm_lock` while holding `FRAME_ALLOCATOR` or `process.lock()`; no `process.lock()` on fault paths (use `Mm`/`fault_mm_arc`).
- Compile gate per slice: `cargo run -p tools -- build-kernel` (BUILD=0), then guest regression for the touched subsystem.
- Test output must reach COM1 (`/dev/ttyS0` redirect in probes); artifacts/logs under `/tmp/opencode/`.
- One QEMU lane: sequential builds/tests only; source edits only while no build is compiling.
- Update `STATUS.md` (≤50 lines) at the end of each slice; detailed notes in `docs/TODO.md`.

## Review Focus

- CAS install racing a concurrent COW break on another CPU: expected-value mismatch must retry/re-read, never overwrite a private copy with the cache frame.
- IOAPIC absence/mis-detection on odd machines: fall back to current PIC/LAPIC path silently; never route to a nonexistent IOAPIC.
- TSC-deadline unsupported (CPUID): keep the calibrated one-shot path; calibration stub (1 MHz assumption) must not regress.
- sync_file fd lifetime: MERGE creates a new fd referencing both fences; close must drop refs without signalling the underlying syncobj fences.
- prof counters with feature off: zero-cost (cfg-gated), no /proc/prof node regressions for existing procfs tests.

---

### Task 0: Verify writeback fix, strip TEMP-DIAG

**Files:**
- Modify: `crates/kernel/src/memory/filemmap.rs`, `crates/kernel/src/memory/dsocache.rs`, `crates/kernel/src/memory/space.rs`, `crates/kernel/src/interrupts.rs` (remove `[wb-*]`, `[wsurv]`, `[gpfregs]`/`gpf_entry` diagnostics once green; keep the fixes)

**Interfaces:**
- Consumes: ffh_wb6 run (in flight): zero `[wb-release]` for libgkcodecs inode, disk slot clean after run.

- [ ] **Step 1:** Confirm ffh_wb6: `grep -ac wb-release ffh_wb6.log` == 0 for inode 4294975733; `cmp` disk libgkcodecs vs clean extract.
- [ ] **Step 2:** Strip the TEMP-DIAG prints/shim; rebuild; rerun `firefox_headless --gl` + `demand_probe` as regression gate.

### Task 1: prof.rs (`/proc/prof` cycle counters)

**Files:**
- Create: `crates/kernel/src/prof.rs` (adapted from Ferrite `prof.rs`)
- Modify: `crates/kernel/src/lib.rs` (`pub mod prof;`), `crates/kernel/Cargo.toml` (`prof = []` feature), `crates/kernel/src/fs/procfs.rs` (`prof` node)

**Interfaces:**
- Produces: `prof::span(P) -> Span`, `prof::add(P, cycles)`, `prof::tsc() -> u64`, `prof::format_table() -> String`, `prof::reset()`, `P` enum (same span names).
- Consumes: `core::arch::x86_64::__rdtsc`.

- [ ] **Step 1:** Port prof.rs with DragOS feature name `prof` (default off); `tsc()` = `__rdtsc()` when ON else 0; spans no-op when OFF.
- [ ] **Step 2:** `/proc/prof` node: read → `format_table()`, write → `reset()` (procfs node wired like `kmsg`).
- [ ] **Step 3:** Build both ways: `cargo run -p tools -- build-kernel` and with `--features prof` via kernel cargo check if the tools build supports passthrough, else direct `cargo check -p kernel --features prof` on host target may fail (freestanding) — verify feature path by building kernel with RUSTFLAGS feature if available; otherwise gate-verified by code inspection + default build.
- [ ] **Step 4:** Guest check: `proc_sys_probe` still PASS (no node regressions).

### Task 2: nvme/policy.rs (write-fence allowlist)

**Files:**
- Create: `crates/kernel/src/drivers/nvme_policy.rs` (adapted from Ferrite `nvme/policy.rs`)
- Modify: `crates/kernel/src/drivers/mod.rs`, `crates/kernel/src/drivers/nvme.rs` (fence check in write_sector path)

**Interfaces:**
- Produces: `policy::{WriteFence, Cmd, allowed(admin, &Cmd, Option<&WriteFence>) -> bool, Grants, grants(cmdline), guid_str, partition_fence(...)}` (same signatures as Ferrite).
- Consumes: boot cmdline string (boot_info cmdline if present; empty ⇒ no grants parsed).

- [ ] **Step 1:** Port policy.rs verbatim where seams allow (pure logic + its internal tests become kernel unit assertions behind cfg(test) if host-testable; else compile-only).
- [ ] **Step 2:** Wire: in `NvmeDevice::write_sector(s)`, when a fence is configured (grants non-empty), reject writes `!allowed(false, &cmd, fence)` with an error. With no grants configured, behavior unchanged (allow all) — matching Ferrite `allowed` with `None` fence.
- [ ] **Step 3:** Build + boot regression (`kms_fault` or any boot test): NVMe present path unchanged when unconfigured.

### Task 3: drm_sync (fence callbacks + sync_file)

**Files:**
- Modify: `crates/kernel/src/drivers/drm/syncobj.rs` (callbacks on `DmaFence`)
- Create: `crates/kernel/src/drivers/drm/sync_file.rs` (SyncFile logic)
- Modify: `crates/kernel/src/fs/vfs.rs` (`VNode::SyncFile { fence }`), `crates/kernel/src/arch/x86_64/syscalls/fsio/tty.rs` (ioctl arm), `crates/kernel/src/drivers/drm/mod.rs` (EXPORT_SYNC_FILE / IMPORT_SYNC_FILE ioctls), `crates/kernel/src/arch/x86_64/syscalls/fsio/poll.rs` (poll arm)

**Interfaces:**
- Produces: `DmaFence::add_callback(FnOnce)`, `sync_file::{create_fd(fence, cloexec) -> fd, from_fd(fd) -> fence}` adapted to DragOS fd-table insertion (return the OpenFile/VNode instead of raw fd where the seam requires).
- Consumes: existing `SyncObj`/`DmaFence` in syncobj.rs; Ferrite `drm_sync.rs` ioctl numbers (`SYNC_IOC_MERGE 0xc0303e03`, `SYNC_IOC_FILE_INFO 0xc0383e04`, `SYNC_IOC_SET_DEADLINE 0x40103e05`).

- [ ] **Step 1:** Add callback list to `DmaFence`; `signal()` drains and runs callbacks after marking signaled (outside the fence lock).
- [ ] **Step 2:** `VNode::SyncFile` + read(=0/EAGAIN semantics per Ferrite poll-only), poll (POLLIN when signaled), ioctl MERGE (new fd = merged fence) / FILE_INFO (name + fence info struct) / SET_DEADLINE (Ok(0)).
- [ ] **Step 3:** `DRM_IOCTL_SYNCOBJ_EXPORT_SYNC_FILE` (0xC5-family per `<drm/drm.h>`) creates sync_file from syncobj point; `IMPORT_SYNC_FILE` installs sync_file's fence as syncobj point. Numbers from Ferrite syncobj table; verify against host `<drm/drm.h>` if present.
- [ ] **Step 4:** Guest check: small probe or existing drm tests (`vulkansmoke`, `kms_fault`) still PASS; new `syncfile_probe.c` mini-probe: create syncobj → export → poll unsignaled (0) → signal → poll POLLIN → merge two sync_files → FILE_INFO round-trip. Register TestCase.

### Task 4: IRQ wiring (IOAPIC + TSC-deadline + x2APIC)

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/ioapic.rs` (init already present; add PCI INTx route helper)
- Modify: `crates/kernel/src/arch/x86_64/apic.rs` (TSC-deadline + x2APIC enable behind CPUID checks)
- Modify: `crates/kernel/src/arch/x86_64/time.rs` (timer rearm via TSC-deadline when available)
- Modify: `crates/kernel/src/lib.rs` or PCI init (call ioapic init after APIC setup)

**Interfaces:**
- Produces: `ioapic::init() -> bool` (false when absent), `ioapic::route_gsi(gsi, vector, dest)`, `apic::tsc_deadline_available() -> bool`.
- Consumes: MADT IOAPIC entries (parse in existing ACPI/MADT walk if present; else single-IOAPIC assumption with probe-by-MMIO-ID legacy path).

- [ ] **Step 1:** IOAPIC init: enumerate via MADT (fall back to probing the legacy MMIO address 0xFEC00000 ID register); log found IOAPICs; mask all entries initially.
- [ ] **Step 2:** TSC-deadline: if CPUID.1:ECX.24, program LAPIC LVT timer mode=one-shot TSC-deadline (bit 17=0, bit 18=1?) per Ferrite `irq.rs` (`lapic_timer_start_deadline` equivalent), rearm writes IA32_TSC_DEADLINE MSR (0x6E0). Else keep current divide path. AGENTS.md §3 invariants (EOI→rearm→tick order) preserved.
- [ ] **Step 3:** x2APIC: if CPUID.1:ECX.21 and MSR 0x1B enabled bit clear, set xAPIC→x2APIC mode bit; IPI/EOI helpers branch on a cached flag. QEMU default CPU may lack x2APIC — must no-op safely.
- [ ] **Step 4:** Regression: boot + `smp` test + `demand_probe` (timer-heavy) PASS; IRQ routing exercised by routing one safe IRQ (e.g. keyboard via IOAPIC GSI1) only if Step 1–3 green, else deferred behind a follow-up.

### Task 5: mm/vm CAS stages 2–3

**Files:**
- Modify: `crates/kernel/src/memory/space.rs` (`demand_paging_fault_use_frame`, `cow_write_fault`)
- Modify: `crates/kernel/src/memory/filemmap.rs` (install call sites)

**Interfaces:**
- Produces: `try_install_pte_cas(cr2, expected: u64, new_bits: u64) -> bool` (atomic cmpxchg on the PTE word via HHDM), `cow_break_expected(cr2, expected_frame)` compare-and-copy under `PAGE_TABLE_INSTALL_LOCK`.
- Consumes: existing tri-state install semantics (1 installed / 2 resident-private-ok / 0 failed) must be preserved for callers.

- [ ] **Step 1:** Add CAS helper on the leaf PTE (pointer from `leaf_entry_current`); unit-reason: PTE memory is WB HHDM-mapped, locked cmpxchg valid.
- [ ] **Step 2:** Demand install: snapshot expected placeholder bits; CAS expected→new; on mismatch re-read and fall into existing tri-state handling (present-same-frame → 1, present-private → 2, conflict → 0). Keep `PAGE_TABLE_INSTALL_LOCK` around the read-modify window initially; drop it only where CAS makes it unnecessary, with demand_probe COW_CONC as the gate.
- [ ] **Step 3:** COW break: under install lock, compare frame+flags to expected snapshot; if changed (sibling broke COW), succeed without copying (finish_fault semantics); else copy+install via CAS loop bounded retries.
- [ ] **Step 4:** Regression gate: `demand_probe` (BIGFILE_*, COW_SWEEP, COW_CONC) + `mmap_probe` + `firefox_headless --gl` all PASS. Update AGENTS.md §13/§16 notes if install invariants change.

---

## Execution order & lane discipline

T0 → T1 → T2 → T3 → T4, strictly sequential in the single QEMU lane. Per-slice: build-kernel gate, subsystem guest test, `STATUS.md` update (≤50 lines). No commits until the user asks (tree is a large uncommitted pile; commit strategy to be confirmed at the end).
