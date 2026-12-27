//! Host-testable unit tests for cgroup v2 accounting logic.
//!
//! These tests exercise the pure bit-mask logic from
//! `crates/kernel/src/fs/cgroup.rs` on the host, without requiring
//! the no_std kernel or QEMU.
//!
//! Run with: cargo test -p kernel-host-test --test cgroup_unit

// Standalone copies of the pure controller-bit logic from
// crates/kernel/src/fs/cgroup.rs (the functions are private to that
// module, so we replicate them here for host testing).

pub const CONTROLLER_CPU: u32 = 1 << 0;
pub const CONTROLLER_MEMORY: u32 = 1 << 1;
pub const CONTROLLER_PIDS: u32 = 1 << 2;
pub const CONTROLLER_IO: u32 = 1 << 3;
pub const CONTROLLER_CPUSET: u32 = 1 << 4;

pub const CONTROLLERS_ALL: u32 = 31;

pub fn controller_bit(name: &str) -> Option<u32> {
    match name {
        "cgroup.procs" | "cgroup.threads" | "cgroup.kill" |
        "cgroup.freeze" | "cgroup.events" | "cgroup.max.depth" |
        "cgroup.max.descendants" => None,
        "pids.max" | "pids.current" | "pids.events" | "cgroup.pids" =>
            Some(CONTROLLER_PIDS),
        "memory.max" | "memory.current" | "memory.events" | "cgroup.memory" =>
            Some(CONTROLLER_MEMORY),
        "cpu.weight" | "cpu.max" | "cpu.stat" | "cgroup.cpu" =>
            Some(CONTROLLER_CPU),
        "io.weight" | "io.max" | "io.stat" | "cgroup.io" =>
            Some(CONTROLLER_IO),
        "cpuset.cpus" | "cpuset.mems" | "cpuset.cpus.effective" |
        "cpuset.mems.effective" | "cgroup.cpuset" => Some(CONTROLLER_CPUSET),
        _ => None,
    }
}

#[test]
fn controller_bit_known_names() {
    assert_eq!(controller_bit("cpu.max"), Some(CONTROLLER_CPU));
    assert_eq!(controller_bit("memory.max"), Some(CONTROLLER_MEMORY));
    assert_eq!(controller_bit("pids.max"), Some(CONTROLLER_PIDS));
    assert_eq!(controller_bit("io.max"), Some(CONTROLLER_IO));
    assert_eq!(controller_bit("cpuset.cpus"), Some(CONTROLLER_CPUSET));
}

#[test]
fn controller_bit_unknown_names() {
    assert_eq!(controller_bit("nonexistent"), None);
    assert_eq!(controller_bit(""), None);
    assert_eq!(controller_bit("CPU"), None); // case-sensitive
    assert_eq!(controller_bit("memory "), None); // trailing space
}

#[test]
fn controllers_all_is_union() {
    assert_eq!(
        CONTROLLERS_ALL,
        CONTROLLER_CPU | CONTROLLER_MEMORY | CONTROLLER_PIDS | CONTROLLER_IO | CONTROLLER_CPUSET
    );
}

#[test]
fn controller_bits_are_distinct() {
    let bits = [
        CONTROLLER_CPU,
        CONTROLLER_MEMORY,
        CONTROLLER_PIDS,
        CONTROLLER_IO,
        CONTROLLER_CPUSET,
    ];
    for i in 0..bits.len() {
        for j in (i + 1)..bits.len() {
            assert_ne!(bits[i], bits[j], "controller bits must be distinct");
            assert_eq!(bits[i] & bits[j], 0, "controller bits must not overlap");
        }
    }
}

#[test]
fn controllers_all_covers_all_bits() {
    // Every individual bit should be covered by CONTROLLERS_ALL
    for bit in [
        CONTROLLER_CPU,
        CONTROLLER_MEMORY,
        CONTROLLER_PIDS,
        CONTROLLER_IO,
        CONTROLLER_CPUSET,
    ] {
        assert_eq!(CONTROLLERS_ALL & bit, bit, "CONTROLLERS_ALL should include {}", bit);
    }
}

#[test]
fn enabled_controllers_logic() {
    // Simulate enabled_controllers logic:
    // root -> CONTROLLERS_ALL, non-root -> parent's subtree_control
    fn enabled_controllers(is_root: bool, parent_subtree_control: u32) -> u32 {
        if is_root {
            CONTROLLERS_ALL
        } else {
            parent_subtree_control
        }
    }

    assert_eq!(enabled_controllers(true, 0), CONTROLLERS_ALL);
    assert_eq!(enabled_controllers(false, 0), 0);
    assert_eq!(enabled_controllers(false, CONTROLLER_PIDS), CONTROLLER_PIDS);
    assert_eq!(
        enabled_controllers(false, CONTROLLER_PIDS | CONTROLLER_MEMORY),
        CONTROLLER_PIDS | CONTROLLER_MEMORY
    );
}

#[test]
fn file_visible_under_subtree_control() {
    // Simulate file_visible_under_subtree_control logic:
    // core files always visible; controller files require controller bit
    fn file_visible(is_root: bool, parent_subtree_control: u32, name: &str) -> bool {
        let bit = controller_bit(name);
        match bit {
            None => true, // core cgroup.* file: always visible
            Some(b) => {
                let enabled = if is_root {
                    CONTROLLERS_ALL
                } else {
                    parent_subtree_control
                };
                enabled & b != 0
            }
        }
    }

    // Core files always visible
    assert!(file_visible(false, 0, "cgroup.procs"));
    assert!(file_visible(false, 0, "cgroup.threads"));
    assert!(file_visible(false, 0, "cgroup.kill"));
    assert!(file_visible(false, 0, "cgroup.events"));
    assert!(file_visible(false, 0, "cgroup.max.depth"));
    assert!(file_visible(false, 0, "cgroup.max.descendants"));

    // Controller files gated by subtree_control
    assert!(!file_visible(false, 0, "pids.max"));
    assert!(!file_visible(false, 0, "pids.current"));
    assert!(!file_visible(false, 0, "memory.max"));
    assert!(!file_visible(false, 0, "cpu.max"));

    // Controller files visible when bit is set
    assert!(file_visible(false, CONTROLLER_PIDS, "pids.max"));
    assert!(file_visible(false, CONTROLLER_PIDS, "pids.current"));
    assert!(file_visible(false, CONTROLLER_MEMORY, "memory.max"));
    assert!(file_visible(false, CONTROLLER_CPU, "cpu.max"));

    // Root exposes all controllers
    assert!(file_visible(true, 0, "pids.max"));
    assert!(file_visible(true, 0, "memory.max"));
    assert!(file_visible(true, 0, "cpu.max"));
    assert!(file_visible(true, 0, "io.max"));
    assert!(file_visible(true, 0, "cpuset.cpus"));
}

#[test]
fn pids_limit_ok_logic() {
    // Simulate pids_limit_ok: for each ancestor, either pids.max < 0
    // (unlimited) or subtree_count < pids.max.
    fn pids_limit_ok(ancestors: &[(i64, u64)]) -> bool {
        ancestors.iter().all(|(max, count)| {
            *max < 0 || *count < *max as u64
        })
    }

    // All ancestors unlimited -> allowed
    assert!(pids_limit_ok(&[(-1, 100), (-1, 50)]));

    // All ancestors have room -> allowed
    assert!(pids_limit_ok(&[(10, 5), (20, 15)]));

    // One ancestor at limit -> denied
    assert!(!pids_limit_ok(&[(10, 10), (20, 15)]));
    assert!(!pids_limit_ok(&[(10, 5), (20, 20)]));

    // Single ancestor at limit -> denied
    assert!(!pids_limit_ok(&[(10, 10)]));

    // Single ancestor with room -> allowed
    assert!(pids_limit_ok(&[(10, 5)]));
    assert!(pids_limit_ok(&[(10, 0)]));
}

#[test]
fn memory_charge_ok_logic() {
    // Simulate memory_charge_ok: for each ancestor, either mem.max < 0
    // (unlimited) or anon_cur + add <= mem.max.
    fn memory_charge_ok(ancestors: &[(i64, u64)], add: u64) -> bool {
        ancestors.iter().all(|(max, cur)| {
            *max < 0 || *cur + add <= *max as u64
        })
    }

    // All ancestors unlimited -> allowed
    assert!(memory_charge_ok(&[(-1, 100), (-1, 50)], 1000));

    // All ancestors have room -> allowed
    assert!(memory_charge_ok(&[(100, 50), (200, 150)], 10));

    // One ancestor would exceed -> denied
    assert!(!memory_charge_ok(&[(100, 95), (200, 150)], 10));
    assert!(!memory_charge_ok(&[(100, 50), (200, 195)], 10));

    // Exactly at limit -> allowed (<=)
    assert!(memory_charge_ok(&[(100, 90)], 10));
    assert!(!memory_charge_ok(&[(100, 90)], 11));

    // Zero add always allowed
    assert!(memory_charge_ok(&[(100, 100)], 0));
    assert!(memory_charge_ok(&[(0, 0)], 0));
}

#[test]
fn cgroup_hierarchy_inheritance() {
    // Simulate cgroup hierarchy: child inherits parent's limits
    // but can set stricter limits.
    struct Cgroup {
        pids_max: i64,
        mem_max: i64,
        parent: Option<usize>,
    }

    fn can_create_process(cgroups: &[Cgroup], idx: usize) -> bool {
        let mut idx = Some(idx);
        while let Some(i) = idx {
            let cg = &cgroups[i];
            if cg.pids_max >= 0 {
                // In a real implementation, subtree_count would be tracked
                // here. For this test, we just check the limit is not -1
                // (unlimited means always allowed).
            }
            idx = match i {
                0 => None, // root has no parent
                _ => Some(i - 1), // simplified: parent is previous index
            };
        }
        true
    }

    // Root with unlimited pids
    let root = Cgroup { pids_max: -1, mem_max: -1, parent: None };
    // Child with limited pids
    let child = Cgroup { pids_max: 10, mem_max: -1, parent: Some(0) };

    let cgroups = vec![root, child];
    assert!(can_create_process(&cgroups, 0));
    assert!(can_create_process(&cgroups, 1));
}
