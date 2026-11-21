# Mount Namespace — Implementation Status

## Status: IMPLEMENTED

Mount namespaces are fully implemented with formal verification via Verus.

## Implementation

`crates/kernel/src/fs/ns.rs` defines `MountNamespace`:
```rust
pub struct MountNamespace {
    pub mounts: SpinLock<Vec<Arc<Mount>>>,
    pub owner: Arc<UserNamespace>,
}
```

`crates/kernel/src/fs/mount.rs` implements:
- `MountNamespace::clone_from()` — clones mount list with invariant checks
- `resolve_mount_in()` — longest-match, last-on-tie mount resolution
- `pivot_mounts()` — root filesystem pivot with new-tree-before-old-tree ordering
- `mount_add()` / `mount_remove()` — mount table management with `open_count` tracking
- `set_mount_flags()` — mount attribute changes

## Lock ordering

Namespace locks (`mounts.lock()`) are taken **after** `SCHEDULER` and **before** `process.lock()` (AGENTS.md §1). Wait-queue locks are never held across `process.lock()`.

## Formal verification (Verus)

All mount namespace invariants are formally verified in `crates/kernel/src/verus/mounts.rs` (4 proofs, 0 errors):

- `resolve_longest_match_wins()` — `resolve_mount_in` returns the last longest-matching mount on tie
- `clone_from_preserves_table()` — clone produces identical mount table
- `pivot_mounts_structure()` — new tree precedes old tree in the Vec
- `open_count_nonnegative()` — AtomicUsize guarantees non-negative count

## Verified behavior

- `unshare(CLONE_NEWNS)` creates a new mount namespace
- `mount()` / `umount2()` / `pivot_root()` / `chroot()` operate within namespaces
- Bubblewrap-compatible mount setup (bind mounts, procfs, tmpfs)
- `mount_remove("/")` with `layer != 0` removes the entire pivot layer
- `mount_remove("/")` with `layer == 0` and single entry returns EINVAL

EOF