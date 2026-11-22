//! PID namespace translation core.
//!
//! The pure part of `kernel::fs::ns::PidNamespace`. A pid namespace maps
//! *global* kernel pids to *namespace-local* pids. The first process registered
//! in a new namespace is local pid 1.
//!
//! `register` assigns the next local pid in sequence; `to_local` translates
//! global→local; `to_global` translates local→global.
//!
//! # Invariants
//!
//! - Local pids are assigned strictly increasing from 1 in a namespace.
//! - `to_local(global)` is `Some(local)` iff `global` was registered.
//! - `to_global(to_local(g)) == Some(g)` for every registered `g`.
//! - A local pid maps back to exactly one global pid.

use alloc::collections::BTreeMap;

/// A pid namespace's translation table.
#[derive(Debug, Clone, Default)]
pub struct PidNamespaceModel {
    members: BTreeMap<u64, u32>,
    next: u32,
}

impl PidNamespaceModel {
    pub fn new() -> Self {
        Self { members: BTreeMap::new(), next: 1 }
    }

    /// Register `global_pid`, returning its local pid (new or existing).
    pub fn register(&mut self, global_pid: u64) -> u32 {
        if let Some(&local) = self.members.get(&global_pid) {
            return local;
        }
        let local = self.next;
        self.next += 1;
        self.members.insert(global_pid, local);
        local
    }

    /// Translate a global pid to a namespace-local pid.
    pub fn to_local(&self, global_pid: u64) -> Option<u32> {
        self.members.get(&global_pid).copied()
    }

    /// Translate a namespace-local pid to a global pid.
    pub fn to_global(&self, local_pid: u32) -> Option<u64> {
        self.members.iter().find_map(|(g, l)| if *l == local_pid { Some(*g) } else { None })
    }

    /// Number of registered members.
    pub fn len(&self) -> usize {
        self.members.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_registered_is_one() {
        let mut m = PidNamespaceModel::new();
        assert_eq!(m.register(42), 1);
    }

    #[test]
    fn monotonically_increasing() {
        let mut m = PidNamespaceModel::new();
        assert_eq!(m.register(10), 1);
        assert_eq!(m.register(11), 2);
        assert_eq!(m.register(12), 3);
    }

    #[test]
    fn duplicate_register_is_idempotent() {
        let mut m = PidNamespaceModel::new();
        assert_eq!(m.register(7), 1);
        assert_eq!(m.register(7), 1);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn to_local_and_to_global_are_inverses() {
        let mut m = PidNamespaceModel::new();
        for g in [100u64, 200, 300] {
            let l = m.register(g);
            assert_eq!(m.to_local(g), Some(l));
            assert_eq!(m.to_global(l), Some(g));
        }
    }

    #[test]
    fn unregistered_is_none() {
        let m = PidNamespaceModel::new();
        assert_eq!(m.to_local(999), None);
        assert_eq!(m.to_global(1), None);
    }
}
