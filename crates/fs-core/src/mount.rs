//! Mount-table resolution core.
//!
//! The pure matching logic of `kernel::fs::mount::resolve_mount_in`: given a
//! set of mountpoints and a canonical path, pick the mount whose mountpoint is
//! the longest prefix of the path. This is the rule that lets a bind mount at
//! `/newroot` shadow the root mount for paths under `/newroot/...`, and that
//! makes `pivot_root`'s repointing (`/` becomes the new root) behave.
//!
//! The kernel stores `Mount` objects that carry vfs node handles; this crate
//! keeps only the *key* logic over plain mountpoint strings so it can be
//! tested on the host and modeled.

use crate::path::covers;
use alloc::string::ToString;
use alloc::vec::Vec;

/// A mountpoint plus its resolved length, for resolution ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountKey<'a> {
    pub mountpoint: &'a str,
}

impl<'a> MountKey<'a> {
    pub fn new(mountpoint: &'a str) -> Self {
        Self { mountpoint }
    }
}

/// The outcome of resolving `canonical` against a list of mounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveResult {
    /// The mount at `index` covers the path; `rel` is the remaining path
    /// components below the mountpoint.
    Found { index: usize, rel: alloc::string::String },
    /// No mount covers the path.
    NotFound,
}

/// Resolve `canonical` against an ordered list of mountpoints.
///
/// `mountpoints` is the list of mountpoint strings in table order. If several
/// cover the path, the longest wins; on a length tie the LAST entry wins
/// (AGENTS.md §12 last-on-tie, matching the kernel's `resolve_mount_in`).
/// `rel` is normalized to have no leading slash.
pub fn resolve(mountpoints: &[&str], canonical: &str) -> ResolveResult {
    let mut best: Option<(usize, usize)> = None; // (len, index)
    for (i, mp) in mountpoints.iter().enumerate() {
        if covers(mp, canonical) {
            let len = mp.len();
            // `>=`: last-on-tie, mirroring resolve_mount_in (kernel mount.rs).
            if best.as_ref().map_or(true, |(bl, _)| len >= *bl) {
                best = Some((len, i));
            }
        }
    }
    let (_, index) = match best {
        Some(b) => b,
        None => return ResolveResult::NotFound,
    };
    let mp = mountpoints[index];
    let rel = if mp == "/" {
        canonical.trim_start_matches('/').to_string()
    } else if canonical == mp {
        alloc::string::String::new()
    } else {
        canonical[mp.len()..].trim_start_matches('/').to_string()
    };
    ResolveResult::Found { index, rel }
}

/// Resolve all mountpoints covering `canonical`, sorted by length descending
/// then by index descending (last mount wins on a length tie).
///
/// This is the pure matching logic used by the kernel's
/// `resolve_mount_in`, which wraps it with kernel types (`Arc<Mount>`,
/// `SpinLock`).
pub fn resolve_all(mountpoints: &[&str], canonical: &str) -> Vec<usize> {
    let mut matches: Vec<usize> = Vec::new();
    for (i, mp) in mountpoints.iter().enumerate() {
        if covers(mp, canonical) {
            matches.push(i);
        }
    }
    // Sort by length descending, then by index descending (last on tie).
    matches.sort_by(|&a, &b| {
        let la = mountpoints[a].len();
        let lb = mountpoints[b].len();
        lb.cmp(&la).then_with(|| b.cmp(&a))
    });
    matches
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use super::*;

    #[test]
    fn root_always_matches() {
        let mps = ["/"];
        assert_eq!(
            resolve(&mps, "/a/b"),
            ResolveResult::Found { index: 0, rel: "a/b".into() }
        );
    }

    #[test]
    fn longest_prefix_shadows_shorter() {
        let mps = ["/", "/a", "/a/b"];
        let r = resolve(&mps, "/a/b/c");
        match r {
            ResolveResult::Found { index, rel } => {
                assert_eq!(index, 2);
                assert_eq!(rel, "c");
            }
            _ => panic!("expected Found"),
        }
    }

    #[test]
    fn sibling_mount_not_covered() {
        let mps = ["/a"];
        assert_eq!(resolve(&mps, "/b"), ResolveResult::NotFound);
        assert_eq!(resolve(&mps, "/ab"), ResolveResult::NotFound);
    }

    #[test]
    fn empty_rel_for_exact_mountpoint() {
        let mps = ["/a"];
        match resolve(&mps, "/a") {
            ResolveResult::Found { rel, .. } => assert_eq!(rel, ""),
            _ => panic!("expected Found"),
        }
    }

    #[test]
    fn trailing_slash_tolerated() {
        let mps = ["/a", "/a/b"];
        match resolve(&mps, "/a/b/") {
            ResolveResult::Found { rel, .. } => assert_eq!(rel, ""),
            _ => panic!("expected Found"),
        }
    }

    #[test]
    fn resolve_all_returns_all_matching() {
        let mps = ["/", "/a", "/a/b"];
        let r = resolve_all(&mps, "/a/b/c");
        assert_eq!(r, vec![2, 1, 0]);
    }

    #[test]
    fn resolve_all_last_on_tie() {
        // Two mounts at same length; last one should win.
        let mps = ["/a/b", "/a/c"];
        let r = resolve_all(&mps, "/a/c/x");
        assert_eq!(r, vec![1]); // only /a/c matches /a/c/x
    }

    #[test]
    fn resolve_last_on_tie() {
        // resolve() must agree with resolve_all() and the kernel:
        // last-on-tie, not first.
        let mps = ["/a", "/b", "/a"];
        match resolve(&mps, "/a/x") {
            ResolveResult::Found { index, .. } => assert_eq!(index, 2),
            other => panic!("expected Found, got {:?}", other),
        }
    }

    #[test]
    fn resolve_all_empty_when_none_match() {
        let mps = ["/a"];
        let r = resolve_all(&mps, "/b");
        assert_eq!(r, vec![]);
    }

    #[test]
    fn resolve_all_root_matches_everything() {
        let mps = ["/"];
        let r = resolve_all(&mps, "/anything");
        assert_eq!(r, vec![0]);
    }
}
