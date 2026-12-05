//! Mount tree / hierarchy model -- intentionally asserting nothing.
//!
//! Audit finding I2 and the 2026-12-05 adjudication (C2/I2): DragOS mount
//! namespaces are NOT trees. A namespace is a flat ordered list
//! (`MountNamespace { mounts: SpinLock<Vec<Arc<Mount>>> }`,
//! `crates/kernel/src/fs/ns.rs:152-156`) and a `Mount` carries
//! mountpoint/root/fstype/source/flags/open_count/layer
//! (`crates/kernel/src/fs/mount.rs:64-81`) -- there are no parent pointers
//! and no depth field anywhere, so acyclicity is not a kernel concept here:
//! a flat list resolved by longest prefix (`resolve_mount_in`,
//! `fs/mount.rs:714-740`) cannot cycle.
//!
//! The previous contents of this file modelled a fictional
//! `MountNode { id, parent_id, depth }` structure and claimed acyclicity /
//! rootedness for it, but `valid_hierarchy` checked only unique ids plus
//! `parent_none => depth == 0` and `parent_some => depth > 0` (multiple
//! roots allowed; parent existence, parent-depth < child-depth and
//! single-rootedness were never checked), `no_self_parent` proved
//! `a < b => a != b` over two depths never linked to any node, and
//! `pivot_establishes_new_root` constructed a root-shaped node and asserted
//! it was root-shaped. All of those tautologies are removed. Strengthening
//! the predicate instead would only prove prettier properties of fields the
//! kernel does not have, so per the adjudication this file is gutted to this
//! statement rather than strengthened.
//!
//! What remains in force lives elsewhere: `mounts.rs` proves one scoped
//! abstract scan lemma (longest match, last on tie, given match/length
//! pairs; prefix matching and `pivot_mounts` are explicitly out of scope),
//! and the kernel invariants of AGENTS.md section 12 rest on inspection of
//! `fs/mount.rs` / `fs/ns.rs` plus guest probes. No spec function or proof
//! remains here; the file is kept (with the usual `main` stub) so the Verus
//! module list stays stable for the surrounding documentation.

use vstd::prelude::*;

verus! {

fn main() {
    // Entry point for Verus verification. This module intentionally
    // verifies no mount invariant; see the module header above.
}

} // verus!
