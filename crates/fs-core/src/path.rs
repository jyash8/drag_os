//! Canonical path resolution.
//!
//! This is the pure core of `kernel::fs::canonicalize_path`. It accepts a
//! working directory and a path, and returns the normalized absolute path:
//! `///` collapses to `/`, `.` is skipped, `..` pops the last component, and
//! a leading `/` makes the path absolute (ignoring the cwd for the prefix).
//!
//! # Invariants
//!
//! - The result always starts with `/`.
//! - The result never contains `.` or `..` components, nor empty components
//!   (in the middle or doubled slashes).
//! - The result is the *lexically* normalized path; it does **not** resolve
//!   symlinks or consult the filesystem. Symlink resolution is a separate,
//!   kernel-side concern.
//! - `..` at the root is a no-op (`/..` == `/`), never an error.

use alloc::string::String;
use alloc::vec::Vec;

/// Canonicalize `path` against `cwd`.
///
/// `cwd` should be absolute; a non-absolute cwd is treated as relative to `/`
/// for the purpose of prefixing. `path` may be absolute or relative.
pub fn canonicalize_path(cwd: &str, path: &str) -> String {
    let absolute = if path.starts_with('/') {
        String::from(path)
    } else {
        let mut s = String::from(cwd);
        if !s.starts_with('/') {
            // cwd is not absolute; be safe and host it at the root.
            let mut ab = String::from("/");
            ab.push_str(&s);
            s = ab;
        }
        if !s.ends_with('/') {
            s.push('/');
        }
        s.push_str(path);
        s
    };

    let mut parts: Vec<&str> = Vec::new();
    for part in absolute.split('/') {
        if part.is_empty() || part == "." {
            continue;
        } else if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }

    let mut res = String::from("/");
    for (i, part) in parts.iter().enumerate() {
        res.push_str(part);
        if i + 1 < parts.len() {
            res.push('/');
        }
    }
    res
}

/// Canonicalize `path` as if `root` were the filesystem root.
///
/// This is the pure core of `openat2(..., RESOLVE_IN_ROOT)`: an absolute
/// `path` is interpreted relative to `root` rather than to `/`, and a `..`
/// that would climb above `root` is clamped to `root` instead of escaping it.
/// `root` is assumed to be already canonical (absolute, no `.`/`..`).
///
/// The result always starts with `/` and is lexically normalized. It never
/// escapes `root`: `covers(root, result)` is always true.
pub fn canonicalize_in_root(root: &str, path: &str) -> String {
    let mut parts: Vec<&str> = root
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let base_len = parts.len();

    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        } else if part == ".." {
            // Clamp at the virtual root instead of climbing out of it.
            if parts.len() > base_len {
                parts.pop();
            }
        } else {
            parts.push(part);
        }
    }

    let mut res = String::from("/");
    for (i, part) in parts.iter().enumerate() {
        res.push_str(part);
        if i + 1 < parts.len() {
            res.push('/');
        }
    }
    res
}

/// Whether `path` is a path under `dir` (including `dir` itself).
///
/// A directory `D` covers `P` when `P == D` or `P` starts with `D` followed by
/// a `/`. This is the lexical containment test used to decide whether a mount
/// at `D` applies to a lookup of `P`.
pub fn covers(dir: &str, path: &str) -> bool {
    if dir.is_empty() || path.is_empty() {
        return false;
    }
    if dir == "/" {
        return true;
    }
    let dir = dir.trim_end_matches('/');
    if path == dir {
        return true;
    }
    path.starts_with(dir) && path.as_bytes().get(dir.len()) == Some(&b'/')
}

/// Index of the longest mountpoint in `mountpoints` that covers `canonical`.
///
/// Returns the index of the matching mountpoint with the greatest length, or
/// `None` if none cover. This is the "longest prefix wins" rule: a mount at
/// `/a/b` shadows a mount at `/a` for lookups under `/a/b/...`. On a tie (same
/// mountpoint length) the LAST entry wins, matching the kernel's
/// `resolve_mount_in` (AGENTS.md §12: mount_add appends, and Linux stacks a
/// new mount on top of an old one at the same point) and `resolve_all`.
pub fn longest_prefix_index(mountpoints: &[&str], canonical: &str) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None; // (len, index)
    for (i, mp) in mountpoints.iter().enumerate() {
        if covers(mp, canonical) {
            let len = mp.len();
            // `>=`: last-on-tie, mirroring resolve_mount_in (mount.rs).
            if best.as_ref().map_or(true, |(bl, _)| len >= *bl) {
                best = Some((len, i));
            }
        }
    }
    best.map(|(_, i)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_last_on_tie() {
        // Same-length mountpoints: the LAST entry wins (AGENTS.md §12
        // last-on-tie, matching the kernel's resolve_mount_in).
        let mps = ["/a", "/b", "/a"];
        assert_eq!(longest_prefix_index(&mps, "/a/x"), Some(2));
        // Distinct lengths: the longest still wins regardless of order.
        let mps2 = ["/a/b", "/a"];
        assert_eq!(longest_prefix_index(&mps2, "/a/b/c"), Some(0));
        assert_eq!(longest_prefix_index(&["/z"], "/a"), None);
    }

    #[test]
    fn absolute_is_preserved() {
        assert_eq!(canonicalize_path("/cwd", "/etc/passwd"), "/etc/passwd");
    }

    #[test]
    fn relative_joins_cwd() {
        assert_eq!(canonicalize_path("/home/user", "docs/file.txt"), "/home/user/docs/file.txt");
    }

    #[test]
    fn dot_and_doubled_slashes_collapse() {
        assert_eq!(canonicalize_path("/", "a//b/./c"), "/a/b/c");
        assert_eq!(canonicalize_path("/", "///"), "/");
        assert_eq!(canonicalize_path("/", "/a/./b///"), "/a/b");
    }

    #[test]
    fn dotdot_pops_component() {
        assert_eq!(canonicalize_path("/", "/a/b/../c"), "/a/c");
        assert_eq!(canonicalize_path("/x/y", ".."), "/x");
        assert_eq!(canonicalize_path("/x/y", "../.."), "/");
    }

    #[test]
    fn dotdot_at_root_is_noop() {
        assert_eq!(canonicalize_path("/", "/.."), "/");
        assert_eq!(canonicalize_path("/", "../../.."), "/");
    }

    #[test]
    fn covers_boundaries() {
        assert!(covers("/", "/anything"));
        assert!(covers("/a", "/a"));
        assert!(covers("/a", "/a/b"));
        assert!(!covers("/a", "/ab"));
        assert!(!covers("/a", "/a-b/c"));
        assert!(!covers("/a/b", "/a"));
        assert!(!covers("/", ""));
    }

    #[test]
    fn longest_prefix_wins() {
        let mps = ["/", "/a", "/a/b"];
        assert_eq!(longest_prefix_index(&mps, "/a/b/c"), Some(2));
        assert_eq!(longest_prefix_index(&mps, "/a/x"), Some(1));
        assert_eq!(longest_prefix_index(&mps, "/q"), Some(0));
        let only_a = ["/a"];
        assert_eq!(longest_prefix_index(&only_a, "/b"), None);
        assert_eq!(longest_prefix_index(&[], "/b"), None);
    }

    #[test]
    fn in_root_absolute_is_relative_to_root() {
        assert_eq!(canonicalize_in_root("/newroot", "/tmp-home"), "/newroot/tmp-home");
        assert_eq!(canonicalize_in_root("/newroot", "/"), "/newroot");
        assert_eq!(canonicalize_in_root("/newroot", ""), "/newroot");
        assert_eq!(canonicalize_in_root("/", "/etc/passwd"), "/etc/passwd");
    }

    #[test]
    fn in_root_relative_joins_root() {
        assert_eq!(canonicalize_in_root("/newroot", "usr/bin"), "/newroot/usr/bin");
        assert_eq!(canonicalize_in_root("/newroot", "./usr"), "/newroot/usr");
    }

    #[test]
    fn in_root_dotdot_cannot_escape() {
        assert_eq!(canonicalize_in_root("/newroot", "../etc"), "/newroot/etc");
        assert_eq!(canonicalize_in_root("/newroot", "/../../etc"), "/newroot/etc");
        assert_eq!(canonicalize_in_root("/a/b", "../../../../x"), "/a/b/x");
    }

    #[test]
    fn in_root_result_always_covered() {
        for p in ["/", "/x", "../x", "/a/../../b", "a/b/../c"] {
            let r = canonicalize_in_root("/newroot", p);
            assert!(covers("/newroot", &r), "{} -> {} escapes root", p, r);
        }
    }
}
