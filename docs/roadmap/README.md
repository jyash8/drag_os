# DragOS — Architecture Roadmap & Handoff

**Date:** 2026-11-24
**Status:** In progress — Phases 0–1 executed; Phases 2–6 remain.
**Owner note:** This folder is the single source of truth for the continuation
work. A fresh agent should start by reading this README, then `executed.md`
(for what already changed and why), then `remaining.md` (for what's left).

---

## Why this exists

A full architecture review (SOLID, maintainability, reliability, scalability)
against this codebase produced a prioritized remediation plan. The first two
phases have been implemented. This folder records **what was executed** and
**what remains**, so another agent can continue without re-deriving the
context.

## Critical context the next agent MUST know

This is a **monolithic Rust kernel** (crates/kernel, ~66K LOC) that emulates a
Linux userspace ABI. Read **`AGENTS.md`** at the repo root first — it defines
load-bearing invariants that must not be violated:

- **§0a — Test harness talks to the guest over COM1 only.** `print!` → COM1 →
  harness; `dprintln!` → debugcon (0x402) → `uefi_debug.log`. Userspace stdout
  is *not* visible to the harness by default. Do NOT reintroduce `print!` into
  the `TtyDevice` write arm (that duplication was deliberately removed).
- **§1 — Lock ordering** is total: `SCHEDULER → CPUS[k] → wait-queues →
  process.lock()`. Never violate.
- **§2 — Interrupt masking** model. **§3 — one-shot timer rearm.**
  **§4/4b — context-switch frame layout + swapgs.** All are hard rules.
- **§16 — undocumented load-bearing constants** (the subject of Phase 1).
- Test/build commands (from AGENTS.md):
  - `cargo run -p tools -- build` / `build-kernel` / `build-fs` / `run` / `test`
  - Kernel build: `cargo build --release -p kernel --target x86_64-unknown-none`

## Build/verify quick reference

```
cargo build --release -p kernel --target x86_64-unknown-none   # kernel
cargo build -p tools                                           # tooling
cargo run -p tools -- test                                     # QEMU suite (guest tests)
```

Note: `cargo test` does NOT work for the kernel's `#[test]` items — they run in
the guest via `tools test` (custom `test_runner`). `cargo test ... --no-run`
on the `x86_64-unknown-none` target fails with "can't find crate for `test`"
(environment limitation, not a code error).

---

## Folder contents

| File | Purpose |
|---|---|
| `README.md` | This index + build/verify + invariants |
| `executed.md` | What has already been implemented (Phases 0–1) |
| `remaining.md` | The forward plan (Phases 2–6) with files, risks, acceptance criteria |
