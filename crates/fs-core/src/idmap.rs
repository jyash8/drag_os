//! User/group namespace id-map translation.
//!
//! The pure core of `kernel::fs::ns::UserNamespace`. Linux user namespaces
//! map kernel ids (kuid/kgid) to namespace-visible ids through `uid_map` /
//! `gid_map` extents. When the map is empty, the mapping is the identity (the
//! root namespace). When no extent matches, the id maps to an overflow id.
//!
//! # Invariants
//!
//! - An empty map is the identity.
//! - An extent `{ inside, outside, len }` maps the *kernel* id `outside ..
//!   outside+len` to the namespace id `inside .. inside+len` (forward, `map`),
//!   and the namespace id `inside .. inside+len` back to `outside .. outside+len`
//!   (reverse, `unmap`).
//! - `map` and `unmap` are inverses for ids that lie inside some extent.
//! - An id matched by no extent falls back to [`OVERFLOW_ID`].

/// Overflow id returned when a kernel id has no mapping into a user namespace.
pub const OVERFLOW_ID: u32 = 65534;

/// A single `inside outside length` extent in a uid/gid map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdExtent {
    pub inside: u32,
    pub outside: u32,
    pub len: u32,
}

impl IdExtent {
    pub fn new(inside: u32, outside: u32, len: u32) -> Self {
        Self { inside, outside, len }
    }

    /// Whether the kernel id `kuid` falls inside this extent.
    pub fn contains_outside(&self, kuid: u32) -> bool {
        kuid >= self.outside && kuid < self.outside.wrapping_add(self.len)
    }

    /// Whether the namespace id `id` falls inside this extent.
    pub fn contains_inside(&self, id: u32) -> bool {
        id >= self.inside && id < self.inside.wrapping_add(self.len)
    }
}

/// Map a kernel id to a namespace-visible id.
///
/// Identity when `map` is empty; `OVERFLOW_ID` when no extent matches.
pub fn map(map: &[IdExtent], kuid: u32) -> u32 {
    if map.is_empty() {
        return kuid;
    }
    for e in map {
        if e.contains_outside(kuid) {
            return e.inside + (kuid - e.outside);
        }
    }
    OVERFLOW_ID
}

/// Map a namespace-visible id back to a kernel id.
///
/// Identity when `map` is empty; `OVERFLOW_ID` when no extent matches.
pub fn unmap(map: &[IdExtent], id: u32) -> u32 {
    if map.is_empty() {
        return id;
    }
    for e in map {
        if e.contains_inside(id) {
            return e.outside + (id - e.inside);
        }
    }
    OVERFLOW_ID
}

/// Whether `map` is a valid extent list: no empty lengths, no overlap.
pub fn is_valid(map: &[IdExtent]) -> bool {
    for (i, e) in map.iter().enumerate() {
        if e.len == 0 {
            return false;
        }
        // extents must not overlap in the outer (kernel) id space
        for f in map.iter().skip(i + 1) {
            let a = e.outside;
            let b = e.outside.wrapping_add(e.len);
            let c = f.outside;
            let d = f.outside.wrapping_add(f.len);
            if !(b <= c || d <= a) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_map_is_identity() {
        assert_eq!(map(&[], 1000), 1000);
        assert_eq!(unmap(&[], 1000), 1000);
    }

    #[test]
    fn simple_forward() {
        let m = [IdExtent::new(0, 1000, 1)];
        assert_eq!(map(&m, 1000), 0);
        assert_eq!(map(&m, 999), OVERFLOW_ID);
        assert_eq!(map(&m, 1001), OVERFLOW_ID);
    }

    #[test]
    fn range_forward() {
        let m = [IdExtent::new(0, 1000, 10)];
        assert_eq!(map(&m, 1000), 0);
        assert_eq!(map(&m, 1005), 5);
        assert_eq!(map(&m, 1009), 9);
        assert_eq!(map(&m, 1010), OVERFLOW_ID);
    }

    #[test]
    fn roundtrip() {
        let m = [IdExtent::new(0, 1000, 10)];
        for k in 1000..1010 {
            let ns = map(&m, k);
            assert_eq!(unmap(&m, ns), k);
        }
    }

    #[test]
    fn multiextent_and_nonoverlap() {
        let m = [
            IdExtent::new(0, 1000, 1),
            IdExtent::new(1, 1001, 1),
        ];
        assert_eq!(map(&m, 1000), 0);
        assert_eq!(map(&m, 1001), 1);
        assert!(is_valid(&m));
    }

    #[test]
    fn overlap_invalid() {
        let m = [
            IdExtent::new(0, 1000, 10),
            IdExtent::new(0, 1005, 10),
        ];
        assert!(!is_valid(&m));
    }

    #[test]
    fn zero_len_invalid() {
        let m = [IdExtent::new(0, 1000, 0)];
        assert!(!is_valid(&m));
    }
}
