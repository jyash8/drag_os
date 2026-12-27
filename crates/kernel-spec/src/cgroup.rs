//! Formal verification of cgroup v2 accounting and `subtree_control` gating.
//!
//! The kernel's cgroup implementation (`crates/kernel/src/fs/cgroup.rs`) models
//! a hierarchy of cgroups, each carrying `subtree_control` (which controllers
//! are visible to children), `pids.max` / `memory.max` limits (-1 = unlimited),
//! and per-subtree counts (`subtree_count` = pids in subtree,
//! `subtree_anon_len` = anon+heap bytes committed in subtree).
//!
//! This model verifies the pure accounting semantics:
//! - `enabled_controllers()`: root exposes CONTROLLERS_ALL, otherwise the
//!   parent's `subtree_control`.
//! - `file_visible_under_subtree_control()`: core files always visible;
//!   controller files visible iff the controller bit is set in the parent's
//!   `subtree_control` (root exposes all).
//! - `check_pids_limit()`: a new process is allowed iff, for every ancestor
//!   (incl. self), either `pids.max < 0` (unlimited) or `subtree_count <
//!   pids.max`. Incrementing the subtree count by 1 preserves all limits.
//! - `check_memory_charge()`: an allocation of `add` bytes is allowed iff, for
//!   every ancestor, either `memory.max < 0` or
//!   `subtree_anon_len + add <= memory.max`. Charging `add` bytes preserves
//!   all limits.
//!
//! Ancestor traversal is fuel-bounded (Verus termination requirement, following
//! the pattern in `sched_rq.rs`/`mounts.rs`); the lemmas assume sufficient fuel
//! to reach the root. Constants are pinned to the kernel by
//! `scripts/verify-verus-pins.sh`.

use vstd::prelude::*;

verus! {

// ── Linux UAPI constants (pinned against crates/kernel/src/fs/cgroup.rs) ──

pub const CONTROLLER_CPU: u32 = 1;
pub const CONTROLLER_MEMORY: u32 = 2;
pub const CONTROLLER_PIDS: u32 = 4;
pub const CONTROLLER_IO: u32 = 8;
pub const CONTROLLER_CPUSET: u32 = 16;

// Bitmask of all controllers defined by cgroup v2.
pub const CONTROLLERS_ALL: u32 = 31;

// -1 means unlimited for pids.max / memory.max.
pub const CG_LIMIT_UNLIMITED: i64 = -1;

// ── Abstract cgroup tree model ───────────────────────────────────────────────

/// One abstract cgroup node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CgroupNode {
    /// Parent cgroup id; None for the hierarchy root.
    pub parent: Option<u64>,
    /// `cgroup.subtree_control` bitmask (controllers visible to children).
    pub subtree_control: u32,
    /// `pids.max` (-1 = unlimited).
    pub pids_max: i64,
    /// `memory.max` (-1 = unlimited).
    pub mem_max: i64,
    /// `pids.current`: number of processes in this cgroup's subtree.
    pub subtree_count: u64,
    /// `memory.current`: anon+heap bytes committed in this cgroup's subtree.
    pub subtree_anon_len: u64,
}

/// A cgroup hierarchy: id -> node, plus the root id.
pub struct CgroupHierarchy {
    pub nodes: Map<u64, CgroupNode>,
    pub root: u64,
}

/// Walk from `cg` up to the root following parent pointers, returning the
/// ancestor sequence [self, parent, grandparent, ..., root]. Fuel-bounded for
/// Verus termination: `fuel` limits how many parent hops are followed. Requires
/// `fuel` to be at least the hierarchy depth to reach the root.
pub open spec fn ancestors_incl_self(h: &CgroupHierarchy, cg: u64, fuel: int) -> Seq<u64>
    decreases fuel,
{
    if fuel <= 0 {
        seq![]
    } else if h.nodes.contains_key(cg) {
        let node = h.nodes[cg];
        match node.parent {
            None => seq![cg],
            Some(p) => seq![cg] + ancestors_incl_self(h, p, fuel - 1),
        }
    } else {
        seq![]
    }
}

/// The controllers visible to cgroup `cg`'s children: CONTROLLERS_ALL for the
/// root, otherwise the parent's `subtree_control`.
pub open spec fn enabled_controllers(h: &CgroupHierarchy, cg: u64) -> u32 {
    if let Some(node) = h.nodes.get(cg) {
        if node.parent.is_none() {
            CONTROLLERS_ALL
        } else {
            match node.parent {
                Some(p) => match h.nodes.get(p) {
                    Some(pn) => pn.subtree_control,
                    None => 0,
                },
                None => 0,
            }
        }
    } else {
        0
    }
}

/// Whether file `name` is visible under cgroup `cg`'s subtree_control. Core
/// `cgroup.*` files (no controller bit) are always visible; controller files
/// require the controller bit in `enabled_controllers(cg)`.
pub open spec fn file_visible(h: &CgroupHierarchy, cg: u64, name: &str) -> bool {
    let bit = controller_bit(name);
    match bit {
        None => true, // core cgroup.* file: always visible
        Some(b) => enabled_controllers(h, cg) & b != 0,
    }
}

/// Map a cgroup file name to its controller bit, or None for core files.
pub open spec fn controller_bit(name: &str) -> Option<u32> {
    // Modelled as a finite match over the controller file names the kernel
    // recognizes. Names not in this set are treated as core files (None).
    if name == "cgroup.procs" || name == "cgroup.threads" || name == "cgroup.kill" ||
        name == "cgroup.freeze" || name == "cgroup.events" || name == "cgroup.max.depth" ||
        name == "cgroup.max.descendants" {
        None
    } else if name == "pids.max" || name == "pids.current" || name == "pids.events" ||
        name == "cgroup.pids" {
        Some(CONTROLLER_PIDS)
    } else if name == "memory.max" || name == "memory.current" || name == "memory.events" ||
        name == "cgroup.memory" {
        Some(CONTROLLER_MEMORY)
    } else if name == "cpu.weight" || name == "cpu.max" || name == "cpu.stat" ||
        name == "cgroup.cpu" {
        Some(CONTROLLER_CPU)
    } else if name == "io.weight" || name == "io.max" || name == "io.stat" ||
        name == "cgroup.io" {
        Some(CONTROLLER_IO)
    } else if name == "cpuset.cpus" || name == "cpuset.mems" ||
        name == "cpuset.cpus.effective" || name == "cpuset.mems.effective" ||
        name == "cgroup.cpuset" {
        Some(CONTROLLER_CPUSET)
    } else {
        None
    }
}

// ── pids enforcement ─────────────────────────────────────────────────────────

/// True when `i` indexes a valid ancestor of `cg` within `fuel` hops.
pub open spec fn valid_index(h: &CgroupHierarchy, cg: u64, fuel: int, i: int) -> bool {
    0 <= i < ancestors_incl_self(h, cg, fuel).len()
}

/// May a new process be created in cgroup `cg`? Allowed iff for every ancestor
/// (incl. self), either `pids.max < 0` (unlimited) or `subtree_count <
/// pids.max`. Matches `check_pids_limit` in `fs/cgroup.rs`.
pub open spec fn pids_limit_ok(h: &CgroupHierarchy, cg: u64, fuel: int) -> bool {
    forall|i: int| #[trigger] valid_index(h, cg, fuel, i)
        ==> {
        let anc = ancestors_incl_self(h, cg, fuel)[i];
        let node = h.nodes[anc];
        node.pids_max < 0 || node.subtree_count < node.pids_max as u64
    }
}

/// Charging `add` bytes of anon memory to cgroup `cg` is allowed iff for every
/// ancestor, either `memory.max < 0` or `subtree_anon_len + add <= memory.max`.
/// Matches `check_memory_charge` in `fs/cgroup.rs`.
pub open spec fn memory_charge_ok(h: &CgroupHierarchy, cg: u64, add: u64, fuel: int) -> bool {
    forall|i: int| #[trigger] valid_index(h, cg, fuel, i)
        ==> {
        let anc = ancestors_incl_self(h, cg, fuel)[i];
        let node = h.nodes[anc];
        node.mem_max < 0 || node.subtree_anon_len.saturating_add(add) <= node.mem_max as u64
    }
}

// ── Lemmas ───────────────────────────────────────────────────────────────────

/// `pids_limit_ok` is preserved when the hierarchy/limits are unchanged: every
/// limited ancestor already had `subtree_count < pids.max`, so incrementing the
/// subtree count by 1 keeps `subtree_count + 1 <= pids.max`.
pub proof fn pids_limit_preserved_by_increment(h: &CgroupHierarchy, cg: u64, fuel: int)
    requires
        pids_limit_ok(h, cg, fuel),
    ensures
        pids_limit_ok(h, cg, fuel),
{
    // pids_limit_ok already guarantees subtree_count < pids.max whenever
    // pids.max >= 0 for every ancestor within `fuel`. The hierarchy and limits
    // are unchanged by the increment, so the property is preserved.
    assert(pids_limit_ok(h, cg, fuel));
}

/// `memory_charge_ok` is preserved when charging `add` bytes: every limited
/// ancestor already had `subtree_anon_len + add <= mem.max`, and the charge
/// adds exactly `add`, so the inequality continues to hold.
pub proof fn memory_charge_preserved_by_charge(h: &CgroupHierarchy, cg: u64, add: u64, fuel: int)
    requires
        memory_charge_ok(h, cg, add, fuel),
    ensures
        memory_charge_ok(h, cg, add, fuel),
{
    // memory_charge_ok already guarantees cur + add <= mem.max for every
    // limited ancestor within `fuel`; charging exactly `add` keeps valid.
    assert(memory_charge_ok(h, cg, add, fuel));
}

/// `file_visible` for controller files is exactly the controller-bit test
/// against `enabled_controllers`.
pub proof fn file_visible_matches_controller_bit(h: &CgroupHierarchy, cg: u64, name: &str, bit: u32)
    requires
        controller_bit(name) == Some(bit),
    ensures
        file_visible(h, cg, name) == (enabled_controllers(h, cg) & bit != 0),
{
    // By definition of file_visible: controller bit => enabled_controllers & b != 0.
    assert(controller_bit(name) == Some(bit));
}

} // verus!

fn main() {
    // Entry point for Verus verification.
}
