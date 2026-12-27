# DragOS — Remaining Work Tracker

Generated from `docs/next-steps.md` + `STATUS.md` open items (2026-12-27).
Each item is cleared individually as it is completed.

## Section 1 — Immediate / Uncommitted Hygiene

| # | Item | Status | Location |
|---|------|--------|----------|
| 1 | **Commit & push the verified batch** (~30 modified/new source files) | OPEN | `docs/next-steps.md:17` |

## Section 2 — Browser & Sandbox Follow-ups

| # | Item | Status | Location |
|---|------|--------|----------|
| 2 | **firefox_sandbox screenshot/exit tail** — raise `FFH_WAIT_SECS`, diagnose why headless screenshot/exit >60s under emulation with all 6 sandboxes enabled | OPEN | `docs/next-steps.md:22` |
| 3 | **Firefox RDD sandbox fd `-1`** — RDD child sees reporter fd `-1` in `libmozsandbox.so` `SetRemoteDataDecoderSandbox` (`MOZ_CRASH(98)`) | OPEN | `docs/next-steps.md:23` |
| 4 | **Chromium `Unexpected SIGSYS received.` flake** — seen once during stalled `chromium_fedora_probe` run; check non-fatal `Failed to adjust OOM score ... Input/output error (5)` | OPEN | `docs/next-steps.md:25` |

## Section 3 — Reliability, SMP & Daily-Driver Kernel Work

| # | Item | Status | Location |
|---|------|--------|----------|
| 5 | **Monitor `space.rs:1933` SAME-CPU REENTRY** — diagnostic armed in `spinlock.rs:192-209`; classify nested reentry vs CPU migration if it hits | WATCHING | `docs/next-steps.md:29` |
| 6 | **Confirm cpu0 silent-tick path (mp12) cannot recur** | OPEN | `docs/next-steps.md:33` |
| 7 | **OOM killer runtime stress & swap** — actual RAM-exhaustion kill + recovery not stress-tested in QEMU; swap not implemented | OPEN | `docs/next-steps.md:34` |
| 8 | **Real vfat/FAT32 mount support** — currently a shim returning an empty directory | OPEN | `docs/next-steps.md:37` |
| 9 | **Verify ext4 journal replay / crash recovery and idle dirty writeback** | OPEN | `docs/next-steps.md:38` |

## Section 4 — Formal Verification (Verus)

| # | Item | Status | Location |
|---|------|--------|----------|
| 10 | **Keep `scripts/verify-verus-pins.sh` green** whenever pinned constants change (80/80) | ONGOING | `docs/next-steps.md:47` |
| 11 | **Keep `scripts/verify-drm-pins.sh` green** whenever pinned constants change | ONGOING | `docs/next-steps.md:47` |

## Already Completed This Session (for reference)

| Item | Result | Location |
|------|--------|----------|
| Per-file fdatasync dirty tracking | Guest-verified: `fdatasync_probe` `FD_DONE failures=0` | `next-steps.md:31` |
| CJK/Arabic fonts staging | `build-fs.sh` + `build_fs.rs` updated | `next-steps.md:26` |
| OOM killer Verus model | 29 verified / 0 errors | `next-steps.md:45` |
| Verus pins wiring | 80/80 green | `next-steps.md:47` |

---

## How to Clear an Item

1. Work the item to completion (code change, test run, investigation, etc.).
2. Edit this document: change that row's Status from OPEN/WATCHING → CLEARED, and add a brief note + evidence.
3. Edit `docs/next-steps.md`: change `- [ ]` → `- [x]` for that item and add the resolution text.
4. If STATUS.md lists it, update accordingly.
5. Repeat for the next item.
