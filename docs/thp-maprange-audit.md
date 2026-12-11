# THP huge-blind `map_range` caller audit (AGENTS.md §16.14)

Doc-only audit, base `1aa12f4` (swarm branch `swarm/sw_d0333cd2/thp-audit`).
No code changed. Companion to the `THP_ENABLED` gate work; this is the
precondition §16.14 demands before promotion is widened/flipped:
*every* `Mapper::map_range` / `map_4k` / `map_demand_4k` /
`map_demand_range` caller that can target a user CR3 already containing
huge PMDs must split-or-skip (`split_huge_at`/`split_huge_range` first,
check the return) or be proven fresh-range-only.

## Headline findings

1. **No corruption-reachable site remains at HEAD.** Commit `f7124a7`
   made shared-layer `Mapper::ensure_table`
   (`crates/shared/src/memory/mapper.rs:57`) refuse present-HUGE
   intermediate entries with `Err(AlreadyMapped)` instead of returning
   the huge leaf's frame as a page table. Every 4K walk
   (`map_4k:117`, `map_demand_4k:314`, `map_2m:145` over a 1G leaf)
   funnels through it, and the host regression test
   `map_4k_over_huge_leaf_refused` (`mapper.rs:576`) pins the refusal.
   Pre-`f7124a7` "huge-blind walk writes PTEs into user frame 0"
   corruption is closed tree-wide. What remains is *semantic*:
   callers that swallow that `Err` (or never split) claim success
   while the mapping is absent/stale, or fail a legal operation with
   `ENOMEM`.
2. **§16.14 split-hook list is current** (verified below), plus
   hooks the AGENTS text does not enumerate (`map_demand_range`
   split-or-skip, fault-fallback huge re-checks). Two comments in
   `space.rs` still describe the pre-guard world and are stale
   (see "Stale comments" in the flip checklist).
3. **Flip readiness: NOT READY — 3 sites to fix first** (none is a
   corruption path):
   - `sys_shmat` fixed-address branch (`ipc/sysv.rs:255`) —
     **must-fix**: `ENOMEM`-swallowing `let _ = map_range` over a
     user-chosen VA whose old PTEs/huge PMD were never unmapped.
   - `io_uring_mmap` (`io_uring.rs:986`) — **must-fix**: `MAP_FIXED`
     over an existing (possibly promoted) mapping fails `ENOMEM`
     mid-loop leaving orphan PTEs, instead of split+replace.
   - `sys_get_fb_info` (`fsio.rs:2563`) — **must-fix (low)**:
     `let _ = map_range` identity-map in the caller's CR3, success
     returned on `Err`.
   Everything else is already-splitting, huge-aware, fail-clean on
   `Err`, or proven fresh-range-only (mostly *fresh* in the strong
   sense of the lemma below).

## Threat model after `f7124a7` (read before the table)

- **Promotion-created huge PMDs** (anon `try_huge_anon_install`,
  file `try_huge_file_install`) can only exist while
  `THP_ENABLED == true` (`space.rs:973`, checked first-line in both
  installers, see gates table below). With the gate off — the current
  state — every row below mentioning a *promoted* PMD is
  unreachable. The audit is still required now because flipping the
  const is a one-line change.
- **Mapper-created huge leaves exist regardless of the gate.**
  `Mapper::map_range` (`mapper.rs:213`) coalesces aligned ≥2MiB
  spans into `map_2m`/`map_1g` leaves. In-tree creators: kernel
  heap (256MiB, `memory/heap.rs:26`), `mmap_device` (DRM
  dumb/hostmem/PRIME, fbdev — all funnel through it, see table),
  SysV shm attach ≥2MiB, `sys_get_fb_info` identity map, module
  loader map. So "can a huge leaf be present at this VA today?"
  is not THP-gated for those rows; their `Err`-handling matters
  even before the flip.
- **Gap-fresh lemma.** A VA obtained from `VmaList::find_range`
  (gap search under the VMA lock, `vma.rs`) with the VMA inserted
  before mapping cannot contain a pre-existing huge PMD, *provided*
  every VMA-removal path tears down PTEs. Verified removal paths:
  `sys_munmap` non-device (`mem.rs:414` `unmap_user_range`, splits),
  `MAP_FIXED` mmap/file-mmap (`need_unmap` → `unmap_user_range`),
  brk shrink (`mem.rs:671`), `madvise(DONTNEED)` (`mem.rs:730`),
  `shmdt` (`sysv.rs:304`), mremap MAYMOVE old range (explicit split
  + 4K unmap), exec (`destroy_address_space_with_vmas` whole-AS).
  Two lemma exceptions: **device-branch `sys_munmap`** (`mem.rs:381`
  `unmap_4k` per page — no-op over a mapper-created 2M leaf, stale
  leaf survives; pre-existing, see fix sketch 5) and **shmat
  fixed-address** (`sysv.rs:224` `remove_range` with *no* unmap —
  the row-25 bug). Promotion itself requires a covering VMA at
  install time (`Vma::huge_chunk_eligible`, `vma.rs:90`: private
  anon/file only, never stack/heap/device/shm/growdown), so no
  other path manufactures a VMA-less huge PMD.
- **Fresh-CR3 proof (ELF loader).** `create_address_space`
  (`space.rs:101`) zeroes the new PML4 and copies only entries
  256..512 (kernel half); user half 0..256 starts empty.
  `exec::load_image` (`exec.rs:294`) builds that table, registers
  it as `Process.cr3`, flips hardware CR3, *then* loads
  (`exec.rs:299-303`). The loader itself installs only per-page
  4K (len = `PAGE_SIZE` per call) at every segment site, so it
  cannot create a huge leaf mid-load; and any fault taken during
  the load window is declined promotion by
  `huge_tables_consistent` (`space.rs:1274`, snapshot-Mm vs live-Mm
  + `Process.cr3 == read_cr3`). Hence no huge PMD can exist in the
  loader's CR3 user half at any `map_*` call. This is the §16.14
  exec-window row: the mismatch hazard is in *fault-side
  eligibility*, not in loader walks, and it is already guarded.

## §16.14 split hooks — verification against code

| §16.14 claimed hook | Code | Status |
|---|---|---|
| `unmap_user_range` pre-splits overlapping chunks | `space.rs:3868` loop of `split_huge_at`; surviving-PMD full-chunk fallback puts all 512 (`space.rs:3881`ff), partial cover keeps PMD + logs | CURRENT |
| fork splits parent PMD in place before per-page COW copy | `space.rs:211` `split_pmd_huge_entry`, failure → `Err(OutOfMemory)` + child destroy | CURRENT |
| `cow_write_fault` splits at entry | `space.rs:2245` entry split + bounded re-split/retry at `:2272` | CURRENT |
| `destroy_address_space_with_vmas` puts all 512 pages | `space.rs:489`ff HUGE branch: MMIO / SHARED-non-FILE_CACHE / device-VMA skip, else per-page `cow_put_page` ×512 | CURRENT |
| `sys_mprotect` split-or-fail | `mem.rs:293` `split_huge_range` → `ENOMEM` on surviving PMD, *before* the `update_prot_4k` loop (`mem.rs:318`) that would silently skip a huge PMD | CURRENT |
| `sys_mremap` (MAYMOVE) split-or-fail | `mem.rs:516` `split_huge_range(old)` → `ENOMEM` before new-range allocation | CURRENT |
| fault-side 4K fallbacks re-check `huge_pmd_cr3` under PT lock before `map_4k` | zero-page `space.rs:3265`, demand fallback `space.rs:3527`, file fallback `space.rs:3769` — all recheck + treat resident huge as success, `map_4k` result `is_ok()`-checked | CURRENT |

Hooks present in code but **not enumerated in §16.14** (add on flip):

| Hook | Code |
|---|---|
| `map_demand_range` split-or-skip per chunk (the callee behind most `sys_mmap` paths) | `space.rs:59-71` |
| `split_huge_range` range helper (fail iff a PMD survives) | `space.rs:1122` |
| `stack_demand_fault` leaf-absent install is `Err`-checked; stack/growdown VMAs are never promotion-eligible | `space.rs:3058`, `vma.rs:90` |

## `THP_ENABLED` gate sites — verification

Single const, `space.rs:973` (`false`). Checked:

| Site | Line |
|---|---|
| `try_huge_anon_install` first line → `Decline` | `space.rs:1295` |
| `try_huge_file_install` first check → `false` (before alignment + `huge_tables_consistent`) | `space.rs:1620` |
| anon call site in `demand_paging_fault_with_source` (redundant with the in-function check; kept as belt-and-braces alongside the consistency guard) | `space.rs:3358` |
| file call site `filemmap.rs` → `try_huge_file_install` (gate inside callee) | `filemmap.rs:712` |

One gate for both flavours, as §16.14 requires. No other
promotion entry point exists (`grep try_huge` tree-wide: only
these two installers).

## Per-caller classification

Verdict key:
**SPLITS** = split-or-skip / split-fail-closed / huge-aware recheck
before any walk. **FRESH** = target VA/CR3 proven to contain no
huge leaf (gap lemma / fresh CR3 / kernel bump window); `*` =
`Err` still swallowed, so an OOM-class failure is a silent hole —
pre-existing, not huge-specific. **FAIL-CLEAN** = non-fresh target
possible, but `Err` is propagated and the op fails without
claiming success (no split; may be wrong-errno/partial).
**VULNERABLE** = `Err` swallowed / success claimed despite a
possible huge overlap — silent wrong mapping or unapplied op
(corruption itself is impossible post-`ensure_table`).
**DEAD** = no caller. **KERNEL** rows target the kernel CR3/half,
where THP promotion never installs (user fault path only).

| # | Site (file:line) | Target / context | Verdict |
|---|---|---|---|
| 1 | `map_demand_range` → `map_demand_4k` (`space.rs:71`; def `space.rs:35`) | Any caller CR3; per-chunk `huge_pmd_cr3` probe, `split_pmd_huge_entry`, skip chunk if split fails (PMD stays covering) | **SPLITS** (split-or-skip; relies on caller's mm-write/exclusive-CR3 contract, documented at `space.rs:28`) |
| 2 | `stack_demand_fault` `map_range(4K)` (`space.rs:3058`) | Stack/growdown fault; `leaf_entry_current` is `None` over huge → falls here | **FAIL-CLEAN**: huge over stack VA is eligibility-impossible (`vma.rs:90` excludes Stack + `MAP_GROWSDOWN`); `is_ok()` checked, `Err` → frame freed, fault returns false |
| 3 | zero-page install `map_4k` (`space.rs:3272`) | read-fault path, arbitrary user VA | **SPLITS-class**: `huge_pmd_cr3` recheck at `:3265` (resident huge = success), `is_ok()` + refcount rollback on `Err` |
| 4 | demand fallback `map_4k` (`space.rs:3544`) | anon write fault races sibling promotion | **SPLITS-class**: recheck under ancestor ptls at `:3527`; resident huge/sentinel = success; `Err` checked |
| 5 | file fault fallback `map_4k` (`space.rs:3785`) | leaf-absent file install races anon promotion | **SPLITS-class**: recheck under ptls at `:3769`, returns loser-success (2); `Err` reclassified against leaf |
| 6 | `sys_mmap` anon → `map_demand_range` (`mem.rs:141`) | gap/fixed VA; `MAP_FIXED` replacement unmapped first (`need_unmap` → `unmap_user_range`) | **SPLITS** via callee row 1 |
| 7 | `mmap_device` `map_range` (`mem.rs:192`) — the single funnel for **DRM dumb** (`mod.rs:871` via `resolve_dumb_mmap`), **Venus hostmem** (`mod.rs:864` `hostmem_translate`, same call), **PRIME dma-buf** (`mod.rs:926`), **fbdev** (`FbDevice` matches `is_dev_node`, `mod.rs:829`, same dumb path) | gap-searched VA, VMA inserted before map; `map_range` may itself coalesce ≥2MiB device spans into mapper-created huge leaves (by design; destroy/fork classify MMIO/device) | **FRESH + FAIL-CLEAN** (`.is_ok()` else `ENOMEM`). Device-leaf *teardown* gap is row 15 |
| 8 | `sys_mprotect` `split_huge_range` (`mem.rs:293`) + `update_prot_4k` loop (`mem.rs:318`) | user VA range, mm-write held | **SPLITS** fail-closed (`ENOMEM` if a PMD survives the split; loop never runs huge-blind) |
| 9 | `sys_mremap` expand-in-place → `map_demand_range` (`mem.rs:500`) | fresh expansion VA | **SPLITS** via callee |
| 10 | `sys_mremap` MAYMOVE old-range split (`mem.rs:516`) | old VA, mm-write held | **SPLITS** fail-closed before new allocation |
| 11 | `sys_mremap` MAYMOVE copy loop `map_range(4K)` (`mem.rs:562`) | new VA from gap search + VMA insert | **FRESH\*** — huge at destination is lemma-impossible, but `let _ =` swallows `Err` (real risk is OOM silent hole, pre-existing). Hardening sketch 4 |
| 12 | `sys_mremap` remainder → `map_demand_range` (`mem.rs:577`) | new-range tail | **SPLITS** via callee |
| 13 | `sys_brk` grow → `map_demand_range` (`mem.rs:646`) | beyond old brk (fresh by construction) | **SPLITS** via callee |
| 14 | `sys_madvise(DONTNEED)` → `unmap_user_range` + `map_demand_range` (`mem.rs:730/735`) | covered user range | **SPLITS** (unmap splits, then callee) |
| 15 | `sys_munmap` device branch `unmap_4k` loop (`mem.rs:381`) | device VMA (DRM dumb etc.) | **VULNERABLE-adjacent (pre-existing, not THP-gated)**: `unmap_4k` no-ops over a mapper-created 2M leaf → stale device leaf survives munmap of a ≥2MiB-aligned device mapping. Exists today with THP off; recommend riding sketch 5 with the flip fixes |
| 16 | io_uring `map_pages_at_new_vaddr` `map_range(4K)` (`io_uring.rs:588`) | would-be gap VA | **DEAD** (no callers tree-wide; shape would be FRESH + `Err→ENOMEM`) |
| 17 | io_uring `map_pages_at_vaddr` `map_range(4K)` (`io_uring.rs:615`) | user-chosen VA | **DEAD** (no callers). If revived: FAIL-CLEAN shape but no split/unmap-old — treat like row 18 |
| 18 | `io_uring_mmap` inline `map_range(4K)` (`io_uring.rs:986`) | ring/sqe mmap; `MAP_FIXED` ⇒ user-chosen VA, else `mmap_base` *bump* (not gap search) | **FAIL-CLEAN\*** — `Err→ENOMEM` per page, so a promoted chunk under `MAP_FIXED` yields `ENOMEM` (legit replacement refused) with earlier pages already mapped and no VMA recorded (orphan PTEs). No corruption. **Must-fix before flip** (sketch 2). Registered-buffer ops proper (`io_uring.rs:1134`ff) install no mappings — validate + store iovecs only, **N/A** |
| 19 | ELF loader gap → `map_demand_range` (`loader.rs:99`) | fresh CR3 | **SPLITS** via callee (and FRESH-CR3) |
| 20 | ELF interp cache-hit `map_range(4K)` (`loader.rs:173`) | fresh CR3; `translate()` boundary guard above | **FRESH-CR3\*** — `let _ =` swallowed, but huge-at-VA is impossible (fresh-CR3 proof above); residual risk is OOM silent hole (pre-existing) |
| 21 | ELF interp fresh-frame `map_range(4K)` (`loader.rs:230`) | fresh CR3 | **FRESH-CR3\*** (same as row 20) |
| 22 | ELF regular segment `map_range(4K)` (`loader.rs:261`) | fresh CR3 | **FRESH-CR3**, `Err` interpreted as shared-boundary page (dealloc + copy-slice + `update_prot_4k`); that interpretation is sound only because huge is impossible here — the fresh-CR3 proof is load-bearing for this shape |
| 23 | ELF stack `map_range` (`loader.rs:527`) | fresh CR3, fixed stack VA, 16KiB (no coalescing) | **FRESH-CR3 + FAIL-CLEAN** (`Err` → load fails, `BadElf` path) |
| 24 | ELF `update_prot_4k` passes (`loader.rs:325`, `:372`) | own freshly installed 4K leaves | **FRESH-CR3** (huge-skip semantics of `update_prot_4k` unreachable) |
| 25 | `sys_shmat` `map_range` (`sysv.rs:255`) | gap VA (shmaddr==0/RDONLY) **or fixed VA** (shmaddr!=0 && !RDONLY: `remove_range` VMA only, **no unmap**) | **VULNERABLE (semantic) — must-fix**: fixed branch leaves stale PTEs / a promoted PMD in place; `map_range` `Err(AlreadyMapped)` is swallowed (`let _ =`), `nattch` incremented, success VA returned → caller is handed the *old* mapping, not the segment. Gap branch sub-case is FRESH. Pre-existing for plain 4K stale leaves too; THP adds the stale-PMD variant. Sketch 1 |
| 26 | `mmap_file` → `map_demand_range` (`filemmap.rs:216`) | gap/fixed VA; `MAP_FIXED` `need_unmap` first | **SPLITS** via callee |
| 27 | `sys_get_fb_info` `map_range` (`fsio.rs:2563`) | identity map `VA == fb phys` in *current user* CR3, `map_range` may coalesce | **VULNERABLE (semantic, low) — must-fix**: `let _ =`, returns 0 on `Err`. Corruption impossible (guard); failure mode is success-claimed over a conflicting/pre-existing mapping at the fb VA. Sketch 3 |
| 28 | `map_device_memory` `map_range` (`mmio.rs:35`) | kernel CR3, bump window `KERNEL_MMIO_BASE` (`MMIO_NEXT` monotonic, never reused) | **KERNEL FRESH + FAIL-CLEAN** (`?` propagated) |
| 29 | `vmalloc` → `map_demand_range` (`vmalloc.rs:160`) | kernel VA free-list (`take_va`), `read_cr3()` | **KERNEL FRESH** + post-install placeholder verification (`Err`/missing → `vfree` + `None`); callee splits anyway |
| 30 | `init_heap` `map_pages` (`heap.rs:26`) | kernel CR3 at boot, `HEAP_START` | **KERNEL FRESH** (creator of kernel-half 1G/2M leaves by design; user-half promotion never touches them) |
| 31 | module loader `map_pages` (`module/loader.rs:178`) | `kernel_cr3()`, fixed module slots | **KERNEL FRESH + FAIL-CLEAN** (`Err` → cleanup + `MapFailed`). Adjacent: `publish_section` `update_prot_4k` (`loader.rs:380`) silently skips a coalesced 2M leaf — kernel-only, pre-existing, not THP-reachable |
| 32 | vDSO `map_into_current_space` `map_range` (`vdso.rs:290`, `:302`) | fixed `VVAR_VA`/`VDSO_BASE`; sole caller is the loader on the fresh CR3 (`loader.rs:545`) | **FRESH-CR3 + FAIL-CLEAN** (`Err` → `false`, auxv zeroes, glibc fallback) |
| 33 | `identity_map_trampoline` `map_4k` (`trampoline.rs:75`) | boot CR3, low identity VA | **KERNEL** boot-only; `let _ =` but already-mapped-same-phys returns `Ok`, and a pre-existing boot huge leaf would already provide the identity execution the AP needs |

Non-`map_*` walkers checked and out of scope/clean:
`Mapper::translate` (`mapper.rs:271`, huge-aware, used by the PF
diagnostic at `interrupts.rs:776` and the loader boundary probe),
`Mapper::unmap_4k` huge-skip (`mapper.rs:337`, only reachable
huge-blind from row 15), `Mapper::update_prot_4k` huge-skip
(`mapper.rs:373`, guarded at every user caller by an explicit
split: rows 8/24; kernel caller row 31 noted).

**Counts (33 rows): SPLITS/huge-aware 13** (rows 1,3,4,5,6,8,9,10,
12,13,14,19,26) · **FRESH 13** (rows 7,11,20,21,22,23,24,28,29,30,31,
32,33) · **FAIL-CLEAN 2** (rows 2,18) · **VULNERABLE-semantic 2**
(rows 25, 27) + 1 pre-existing adjacent (row 15) · **DEAD 2**
(rows 16,17) · **N/A 1** (io_uring registered buffers, folded into
row 18). Rows 11/20/21 carry the `*` OOM-swallow caveat.

## Minimal fix sketches (for the follow-up code unit, not applied here)

Split call shape used below (exported, `space.rs:1097/1122`):
`split_huge_at(cr3, vaddr, HHDM_BASE.0) -> bool` (true iff split),
`split_huge_range(cr3, start, end, HHDM_BASE.0) -> bool` (false iff
a PMD survives). Lock shape: caller holds mm WRITE, *not*
`FRAME_ALLOCATOR` across the split (`split_huge_at` locks
internally; PT→FRAME order, §1/§16.14). Only sketch 1's site
(shmat) already holds mm-write (`sysv.rs:217`); sketches 2 and 3
must acquire it first — `io_uring_mmap` and `sys_get_fb_info`
currently take no mm_lock guard (verifier nit on `254f51c`).

### 1. `sys_shmat` fixed-address (`ipc/sysv.rs:224-255`) — MUST-FIX

The VMA-only `remove_range` must become a real unmap (which splits
huge first), and the install result must be checked:

```rust
// fixed branch, mm-write already held (sysv.rs:217):
let to_free = crate::memory::space::unmap_user_range(start, end, HHDM_BASE.0);
crate::memory::space::flush_then_free(&proc_arc, &to_free); // shape per mem.rs:730ff
// ... after VMA insert:
if mapper.map_range(&mut *alloc, VirtAddr(vaddr), seg.phys,
                     aligned_len as usize, pt_flags).is_err() {
    // remove the just-inserted VMA, do NOT bump nattch
    return ENOMEM as u64;
}
```
`split_huge_range` alone is insufficient here — stale *present*
4K leaves would still block `map_range`; the unmap is the fix,
the split comes free inside it.

### 2. `io_uring_mmap` (`io_uring.rs:970-1000`) — MUST-FIX

Acquire mm-write first (no mm guard exists at this site today),
then for `MAP_FIXED`: split-or-fail + replace, and roll back partial
maps on error (also switch the non-fixed branch from `mmap_base`
bump to `find_range` gap search, matching every other site):

```rust
if flags & MAP_FIXED != 0 {
    if !crate::memory::space::split_huge_range(
        PhysAddr(cr3), uaddr, uaddr + aligned_len, HHDM_BASE.0) {
        return ENOMEM;
    }
    let to_free = crate::memory::space::unmap_user_range(uaddr, uaddr + aligned_len, HHDM_BASE.0);
    flush_then_free(&proc, &to_free);
}
// in the per-page loop: on Err, unmap_user_range(uaddr, va) to roll
// back the pages installed so far before returning ENOMEM.
```

### 3. `sys_get_fb_info` (`fsio.rs:2563`) — MUST-FIX (low)

Repeat calls are safe to *check*: `map_4k`/`map_2m` over an
already-present same-phys entry returns `Ok`, so `Err` means
conflict/OOM:

```rust
if mapper.map_range(...).is_err() { return ENOMEM; }
```
(Partial identity map on mid-range `Err` is acceptable to leave;
note it in the fix commit.)

### 4. Hardening (optional, not flip-blocking): mremap copy loop (`mem.rs:562`), ELF interp installs (`loader.rs:173/230`)

Destination/CR3 are lemma-/proof-fresh, so these are OOM-holes,
not huge holes. Cheapest correct shape: check the result and
fail the operation (`ENOMEM` / `None` load failure) instead of
`let _ =`. For mremap, roll back by removing the new VMA +
`unmap_user_range(new_base, new_base+old_aligned_size)`; the old
range is intact (only split, which is translation-preserving).

### 5. Adjacent pre-existing: device `sys_munmap` (`mem.rs:381`)

Add `split_huge_range(cr3, v.start, v.end, HHDM_BASE.0)` before
the device `unmap_4k` loop so ≥2MiB device mappings actually
unmap. Independent of THP; can ride along or stay a separate bug.

## Flip checklist

- [ ] Fix sketch 1 (shmat) + guest probe: fixed-address `shmat`
  over a promoted anon chunk lands the *segment* frames (read-back
  check), and a conflicting fixed attach returns error, not the
  stale VA.
- [ ] Fix sketch 2 (io_uring `MAP_FIXED` ring mmap over a promoted
  chunk succeeds and replaces; mid-loop failure leaves no orphan
  PTEs).
- [ ] Fix sketch 3 (fb_info `Err→ENOMEM`).
- [ ] (Optional hardening) sketch 4; (adjacent) sketch 5.
- [ ] Stale comments: `space.rs:47` ("ensure_pt is huge-blind")
  and `space.rs:950-955` ("remaining map_range callers … still
  walk huge-blind") predate `f7124a7` and contradict the header at
  `space.rs:926`; AGENTS §16.14 split list gains the three
  unenumerated hooks from the verification table above.
- [ ] Flip `THP_ENABLED` to `true` (`space.rs:973`) — the single
  const gates both flavours; the redundant call-site check at
  `space.rs:3358` may stay.
- [ ] Regression set with THP on: Firefox exec (exec-window PF
  signature), `demand_probe` BIGFILE_* (file THP),
  fork/COW-over-huge, `mprotect` downgrade over a promoted chunk
  (write must fault RO), `mremap` MAYMOVE off a promoted chunk
  (no stale PMD at old VA), SysV ≥2MiB attach/detach, io_uring
  ring setup + `MAP_FIXED` remap,
  `cargo run -p tools -- build-kernel`, shared mapper host tests
  (`map_4k_over_huge_leaf_refused`).

**Bottom line:** the §16.14 precondition — split-or-skip or
proven-fresh for every caller — holds today for 28 of 33 sites
with no code change (13 SPLITS + 13 FRESH + 2 FAIL-CLEAN; the 2
DEAD rows are not applicable and registered buffers install no
mappings; split hooks current, gates verified, corruption closed
by `ensure_table`). The flip is blocked on sketches 1–3 (2
semantic-vulnerable rows + 1 fail-clean-but-no-split row), all
small, all in files this unit did not touch; sketch 5's adjacent
row is pre-existing and not THP-gated.
