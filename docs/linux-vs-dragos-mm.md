# DragOS vs Linux — Memory Management / Faults Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`. Covers `mmap`, `mprotect`,
> `madvise`, `mremap`, page faults, and COW semantics.
> **Reconciled:** 2026-12-21 against `artifacts/linux-gaps/AUDIT.md` and the live tree.
> Current paths live under `crates/kernel/src/syscalls/mem.rs` and `crates/kernel/src/memory/`.

## Summary

- **OPEN (low):** **MM-H1** (structural: generic `sys_mmap` rejects non-anonymous flags; the dedicated dispatch arm handles files with `MAP_SHARED`/`MAP_PRIVATE` semantics).
- **FIXED:** **MM-H2**, **MM-M1/M5** (partial), **MM-M2**, **MM-M3**, **MM-M4**, cross-core TLB shootdown + V2 in-place `0xFE` service, PML4-key deferred `FILE_CACHE` put ABA fix, and frame poison quarantine.

## OPEN

### MM-H1. File-backed `mmap` does not go through generic `sys_mmap` — **OPEN (low)**
- **Evidence:** `crates/kernel/src/syscalls/mem.rs:72-74` rejects calls without `MAP_ANONYMOUS`
  with `EINVAL`. File-backed mappings go through the dedicated dispatch arm in
  `crates/kernel/src/syscalls/mod.rs` and `crates/kernel/src/memory/filemmap.rs:698-729`.
- **Correction:** the old note claiming "no `MAP_SHARED` vs `MAP_PRIVATE` COW distinction" is
  now obsolete — `filemmap.rs:698-729` distinguishes `MAP_SHARED` (writable in place) from
  `MAP_PRIVATE` (COW). Only the structural split between generic `sys_mmap` and the
  file-backed arm remains.

## Fixed (originally HIGH / MEDIUM)

### MM-H2. `mprotect` lacks COW/copy semantics — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/mem.rs:348-520`.
  Shared private pages stay RO with the COW sentinel; `cow_write_fault` copies or flips in place.
- *was: `sys_mprotect` unconditionally updated PTE permissions without COW.*

### MM-M1 / MM-M5. `madvise` limited / unverified — **FIXED (partial)**
- **Evidence:** `crates/kernel/src/syscalls/mem.rs:1273-1350`.
  `MADV_DONTNEED`/`_LOCKED` drop PTEs and reinstall demand paging; `WILLNEED`/`POPULATE_*`
  validate only; other hints are accepted no-ops.
- *was: `sys_madvise` body unverified.*

### MM-M2. Page-fault path differs from Linux — **FIXED**
- **Evidence:** `crates/kernel/src/memory/filemmap.rs:1241-1255` (beyond-EOF file access delivers
  `SIGBUS`, `exit_signal(7)`); `crates/kernel/src/memory/space.rs:3992,4205` (`stack_demand_fault`).
  NUMA does not exist in this kernel (see Deliberate divergences).
- *was: all unresolvable user faults delivered `SIGSEGV` without `SIGBUS` or stack growth.*

### MM-M3. Anonymous `mmap` ignores `MAP_HUGETLB`/`MAP_STACK`/`MAP_GROWSDOWN` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/mem.rs:68-71` (`MAP_HUGETLB` → `ENOMEM`);
  `crates/kernel/src/memory/space.rs:3919-3921` (`MAP_GROWSDOWN`). `MAP_STACK` is a no-op on
  Linux too.
- *was: flags were silently ignored.*

### MM-M4. No automatic stack growth — **FIXED**
- **Evidence:** `crates/kernel/src/memory/space.rs:3992,4205` (`stack_demand_fault`).
  Guard-gap growth for main stack and `MAP_GROWSDOWN`, bounded by `RLIMIT_STACK`.
- *was: fixed 8 MiB stack VMA; exceeding it faulted `SIGSEGV`.*

### Post-audit MM / TLB hardening — **FIXED**
- **Cross-core TLB shootdown + V2 in-place `0xFE` service:** `crates/kernel/src/smp.rs:4434`
  (`SD_SERVICE_INTERVAL_SPINS`), `:4522` (`service_shootdown_inplace`),
  `crates/kernel/src/interrupts.rs:1113` (`serve_tlb_round`).
  *was: `docs/linux-vs-dragos-mm.md` footer claimed cross-core shootdown was not yet implemented.*
- **PML4-key deferred `FILE_CACHE` put ABA fix:** `crates/kernel/src/memory/space.rs:861,888-899,5409-5413`
  keys deferred puts by monotonic `NEXT_AS_ID` via `as_id_or_assign` instead of raw physical PML4.
- **Diag frame poison quarantine:** `crates/kernel/src/memory/frame.rs:1970-1985,2134`
  holds freed single 4 KiB frames in a poisoned quarantine before reuse.
- **THP enabled:** `crates/kernel/src/memory/space.rs:1799` (`THP_ENABLED = true`).

## Deliberate divergences

- **No NUMA subsystem**: NUMA syscalls (`mbind`, `set_mempolicy`, `get_mempolicy`,
  `migrate_pages`, `move_pages`, `set_mempolicy_home_node`) are unsupported; kernel is UMA.
- **No MPK (`pkey_*`) / CET (`map_shadow_stack`)**: CPU/QEMU lacks these features
  (`crates/kernel/src/syscalls/mod.rs:1639,1655`).

## Verified-correct

- **Demand paging**: anonymous pages are zero-filled on demand (`map_demand_range`).
- **`mremap`** (25), **`munmap`** (11), **`brk`** (12), **`mlock`/`mlockall`/`munlock`/`mlock2`** (149/150/151/325).
- **Page fault → `SIGSEGV` (139) / `SIGBUS` (135)** with `swapgs` discipline on entry/exit.
- **Memory barriers and SMP TLB shootdown** with round-tagged acks and V2 in-place `0xFE` service.
