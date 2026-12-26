//! Landlock LSM syscall foundation (Linux ABI v1).
//!
//! Provides Linux-verbatim UAPI constants, ABI-pinned structs, argument
//! validation, and pure `LandlockRuleset` policy evaluation logic.
//!
//! # Honest enforcement status (AGENTS.md §0)
//!
//! Ruleset file descriptors and VFS enforcement hooks (`open`, `unlink`,
//! `rename`, etc.) are not yet wired into the kernel. The syscall entry
//! points therefore:
//! - answer `LANDLOCK_CREATE_RULESET_VERSION` with `LANDLOCK_ABI_VERSION`,
//! - validate flags, sizes, user pointers, and access masks using
//!   Linux-verbatim errno values (`EINVAL`, `E2BIG`, `EFAULT`, `EBADF`),
//! - return `ENOSYS` instead of faking a no-op sandbox when asked to
//!   instantiate a ruleset, add a rule, or restrict the calling thread.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{E2BIG, EBADF, EFAULT, EINVAL, ENOSYS};
use crate::memory::uaccess;

// ────────────────────────────────────────────────────────────────────────────
// Linux UAPI constants (<linux/landlock.h>, ABI v1)
// ────────────────────────────────────────────────────────────────────────────

/// Implemented Landlock ABI version (matches `<linux/landlock.h>` v1).
pub const LANDLOCK_ABI_VERSION: u64 = 1;

/// Flag for `landlock_create_ruleset(2)`: query the highest supported ABI.
pub const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;

/// Rule type for `landlock_add_rule(2)`: filesystem path-beneath rule.
pub const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

// Filesystem access rights introduced in Landlock ABI v1 (bits 0..=12).
pub const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

/// Bitmask of all filesystem access rights defined by Landlock ABI v1.
pub const LANDLOCK_ACCESS_FS_MASK_V1: u64 = (1u64 << 13) - 1;

/// Upper bound enforced by Linux on `size` in `landlock_create_ruleset(2)`.
const PAGE_SIZE: usize = 4096;

// ────────────────────────────────────────────────────────────────────────────
// Linux UAPI structs and compile-time ABI pins
// ────────────────────────────────────────────────────────────────────────────

/// `struct landlock_ruleset_attr` (Linux UAPI, 8 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LandlockRulesetAttr {
    pub handled_access_fs: u64,
}

/// `struct landlock_path_beneath_attr` (Linux UAPI, packed, 12 bytes).
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LandlockPathBeneathAttr {
    pub allowed_access: u64,
    pub parent_fd: i32,
}

// Compile-time ABI pins matching `<linux/landlock.h>` on x86_64.
const _: () = assert!(core::mem::size_of::<LandlockRulesetAttr>() == 8);
const _: () = assert!(core::mem::size_of::<LandlockPathBeneathAttr>() == 12);
const _: () = assert!(core::mem::align_of::<LandlockPathBeneathAttr>() == 1);
const _: () = assert!(LANDLOCK_ACCESS_FS_MASK_V1 == 0x1fff);

// ────────────────────────────────────────────────────────────────────────────
// Pure policy representation & evaluation core
// ────────────────────────────────────────────────────────────────────────────

/// Single `LANDLOCK_RULE_PATH_BENEATH` entry keyed by directory/file inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathBeneathRule {
    pub parent_ino: u64,
    pub allowed_access: u64,
}

/// Pure in-kernel representation of a Landlock ABI v1 filesystem ruleset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandlockRuleset {
    handled_access_fs: u64,
    rules: Vec<PathBeneathRule>,
}

impl LandlockRuleset {
    /// Construct a new ruleset handling `handled_access_fs`.
    ///
    /// Rejects empty masks or bits outside `LANDLOCK_ACCESS_FS_MASK_V1`.
    pub fn new(handled_access_fs: u64) -> Result<Self, u64> {
        validate_handled_access_fs(handled_access_fs)?;
        Ok(Self {
            handled_access_fs,
            rules: Vec::new(),
        })
    }

    /// Returns the handled filesystem access bitmask.
    pub fn handled_access_fs(&self) -> u64 {
        self.handled_access_fs
    }

    /// Add (or merge) a path-beneath rule for `parent_ino`.
    ///
    /// Like Linux's ruleset insertion, multiple rules targeting the same inode
    /// union their `allowed_access` masks.
    pub fn add_path_beneath(&mut self, parent_ino: u64, allowed_access: u64) -> Result<(), u64> {
        if allowed_access == 0 || (allowed_access & !self.handled_access_fs) != 0 {
            return Err(EINVAL);
        }
        if let Some(existing) = self.rules.iter_mut().find(|r| r.parent_ino == parent_ino) {
            existing.allowed_access |= allowed_access;
        } else {
            self.rules.push(PathBeneathRule {
                parent_ino,
                allowed_access,
            });
        }
        Ok(())
    }

    /// Evaluate whether `access` is permitted for a target whose inode chain
    /// (target + ancestors) is given in `ancestor_inos`.
    ///
    /// Semantics (matching Linux Landlock):
    /// - Any access bit not in `handled_access_fs` is unrestricted (allowed).
    /// - Handled bits are allowed iff the union of matching rules grants all
    ///   requested handled bits.
    pub fn allows_access(&self, ancestor_inos: &[u64], access: u64) -> bool {
        let required = access & self.handled_access_fs;
        if required == 0 {
            return true;
        }
        let mut granted = 0u64;
        for rule in &self.rules {
            if ancestor_inos.contains(&rule.parent_ino) {
                granted |= rule.allowed_access;
                if (granted & required) == required {
                    return true;
                }
            }
        }
        false
    }
}

/// A task's stacked Landlock domain (Linux `landlock_restrict_self` layers).
///
/// Each call to `landlock_restrict_self(2)` appends one ruleset layer; a
/// later layer can only further restrict access. `allows_access` therefore
/// requires **every** layer to permit the requested handled bits.
#[derive(Clone, Debug, Default)]
pub struct LandlockDomain {
    layers: Vec<Arc<LandlockRuleset>>,
}

impl LandlockDomain {
    pub fn new() -> Self {
        Self { layers: Vec::new() }
    }

    /// True when no layer has been installed (no Landlock restrictions).
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    pub fn layer_count(&self) -> usize {
        self.layers.len()
    }

    /// Append a ruleset layer (enforce it from now on).
    pub fn push_layer(&mut self, ruleset: Arc<LandlockRuleset>) {
        self.layers.push(ruleset);
    }

    /// Intersection over all stacked layers: an access is granted iff every
    /// layer allows it (an unhandled bit in a layer is unrestricted there).
    pub fn allows_access(&self, ancestor_inos: &[u64], access: u64) -> bool {
        self.layers
            .iter()
            .all(|rs| rs.allows_access(ancestor_inos, access))
    }
}

/// VFS operation class for which a Landlock check is needed.
///
/// ABI v1 has no `REFER` bit, so `Rename` checks both the source removal and
/// the destination creation rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandlockVfsOp {
    Open,
    Unlink,
    Rename,
    Mkdir,
    Rmdir,
}

/// Map an `open(2)`-style access request to the Landlock ABI v1 bits.
///
/// Mirrors Linux `landlock_file_access` / `hook_file_open`: O_PATH opens do
/// no data access and need no Landlock check (returns 0); a directory open
/// checks `READ_DIR`; a file open checks `WRITE_FILE` when writable/truncating
/// and `READ_FILE` unless write-only.
pub fn access_bits_for_open(flags: u64, is_dir: bool, is_path: bool) -> u64 {
    if is_path {
        return 0;
    }
    if is_dir {
        return LANDLOCK_ACCESS_FS_READ_DIR;
    }
    const O_WRONLY: u64 = 0o1;
    const O_RDWR: u64 = 0o2;
    const O_TRUNC: u64 = 0x200;
    let accmode = flags & 0o3;
    let mut bits = 0u64;
    if accmode == O_RDWR || accmode == 0 {
        bits |= LANDLOCK_ACCESS_FS_READ_FILE;
    }
    if accmode == O_WRONLY || accmode == O_RDWR || (flags & O_TRUNC) != 0 {
        bits |= LANDLOCK_ACCESS_FS_WRITE_FILE;
    }
    bits
}

/// Landlock ABI v1 bits required for `unlink`/`rmdir` of a directory/file.
pub fn access_bits_for_unlink(is_dir: bool) -> u64 {
    if is_dir {
        LANDLOCK_ACCESS_FS_REMOVE_DIR
    } else {
        LANDLOCK_ACCESS_FS_REMOVE_FILE
    }
}

/// Landlock ABI v1 bits required for creating a directory (`mkdir`).
pub fn access_bits_for_mkdir() -> u64 {
    LANDLOCK_ACCESS_FS_MAKE_DIR
}

/// Landlock ABI v1 bits required for renaming a source entry of the given kind.
///
/// Returns `(source_remove_bits, dest_make_bits)`: the caller checks the
/// source path chain with `source_remove_bits` and the destination parent
/// chain with `dest_make_bits` (ABI v1 has no REFER bit).
pub fn access_bits_for_rename(is_dir: bool) -> (u64, u64) {
    if is_dir {
        (
            LANDLOCK_ACCESS_FS_REMOVE_DIR,
            LANDLOCK_ACCESS_FS_MAKE_DIR,
        )
    } else {
        (
            LANDLOCK_ACCESS_FS_REMOVE_FILE,
            LANDLOCK_ACCESS_FS_MAKE_REG,
        )
    }
}

/// Convenience predicate used by the (future) VFS hooks.
///
/// `ancestor_inos` is the target's inode chain (target + ancestors up to the
/// mount root). An empty domain always allows.
pub fn domain_allows(
    domain: &LandlockDomain,
    op: LandlockVfsOp,
    ancestor_inos: &[u64],
    is_dir: bool,
    open_flags: u64,
) -> bool {
    let bits = match op {
        LandlockVfsOp::Open => access_bits_for_open(open_flags, is_dir, false),
        LandlockVfsOp::Unlink | LandlockVfsOp::Rmdir => access_bits_for_unlink(is_dir || op == LandlockVfsOp::Rmdir),
        LandlockVfsOp::Rename => access_bits_for_rename(is_dir).0,
        LandlockVfsOp::Mkdir => access_bits_for_mkdir(),
    };
    domain.allows_access(ancestor_inos, bits)
}

// ────────────────────────────────────────────────────────────────────────────
// Pure validation helpers
// ────────────────────────────────────────────────────────────────────────────

/// Classified operation for `landlock_create_ruleset(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateRulesetOp {
    QueryVersion,
    Create { attr_ptr: u64, size: usize },
}

/// Validate raw arguments to `landlock_create_ruleset(2)`.
pub fn validate_create_ruleset_args(
    attr_ptr: u64,
    size: usize,
    flags: u32,
) -> Result<CreateRulesetOp, u64> {
    if (flags & !LANDLOCK_CREATE_RULESET_VERSION) != 0 {
        return Err(EINVAL);
    }
    if (flags & LANDLOCK_CREATE_RULESET_VERSION) != 0 {
        if attr_ptr != 0 || size != 0 {
            return Err(EINVAL);
        }
        return Ok(CreateRulesetOp::QueryVersion);
    }
    if size < core::mem::size_of::<LandlockRulesetAttr>() {
        return Err(EINVAL);
    }
    if size > PAGE_SIZE {
        return Err(E2BIG);
    }
    if attr_ptr == 0 {
        return Err(EFAULT);
    }
    Ok(CreateRulesetOp::Create { attr_ptr, size })
}

/// Validate `handled_access_fs` against Landlock ABI v1.
pub fn validate_handled_access_fs(handled_access_fs: u64) -> Result<u64, u64> {
    if handled_access_fs == 0 || (handled_access_fs & !LANDLOCK_ACCESS_FS_MASK_V1) != 0 {
        return Err(EINVAL);
    }
    Ok(handled_access_fs)
}

/// Validate raw arguments to `landlock_add_rule(2)`.
pub fn validate_add_rule_args(
    ruleset_fd: i32,
    rule_type: u32,
    rule_attr_ptr: u64,
    flags: u32,
) -> Result<(), u64> {
    if flags != 0 {
        return Err(EINVAL);
    }
    if ruleset_fd < 0 {
        return Err(EBADF);
    }
    if rule_type != LANDLOCK_RULE_PATH_BENEATH {
        return Err(EINVAL);
    }
    if rule_attr_ptr == 0 {
        return Err(EFAULT);
    }
    Ok(())
}

/// Validate a decoded `LandlockPathBeneathAttr` against `handled_access_fs`.
pub fn validate_path_beneath_attr(
    handled_access_fs: u64,
    attr: &LandlockPathBeneathAttr,
) -> Result<u64, u64> {
    // Copy fields out of the packed struct before use.
    let allowed_access = attr.allowed_access;
    let parent_fd = attr.parent_fd;
    if parent_fd < 0 {
        return Err(EBADF);
    }
    if allowed_access == 0 || (allowed_access & !handled_access_fs) != 0 {
        return Err(EINVAL);
    }
    Ok(allowed_access)
}

/// Validate raw arguments to `landlock_restrict_self(2)`.
pub fn validate_restrict_self_args(ruleset_fd: i32, flags: u32) -> Result<(), u64> {
    if flags != 0 {
        return Err(EINVAL);
    }
    if ruleset_fd < 0 {
        return Err(EBADF);
    }
    Ok(())
}

/// Decode a `LandlockRulesetAttr` from an 8-byte buffer.
fn decode_ruleset_attr(bytes: &[u8; 8]) -> LandlockRulesetAttr {
    LandlockRulesetAttr {
        handled_access_fs: u64::from_ne_bytes(*bytes),
    }
}

/// Decode a packed `LandlockPathBeneathAttr` from a 12-byte buffer.
fn decode_path_beneath_attr(bytes: &[u8; 12]) -> LandlockPathBeneathAttr {
    let mut allowed = [0u8; 8];
    let mut fd = [0u8; 4];
    allowed.copy_from_slice(&bytes[0..8]);
    fd.copy_from_slice(&bytes[8..12]);
    LandlockPathBeneathAttr {
        allowed_access: u64::from_ne_bytes(allowed),
        parent_fd: i32::from_ne_bytes(fd),
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Syscall entry points (444, 445, 446 on x86_64)
// ────────────────────────────────────────────────────────────────────────────

/// `landlock_create_ruleset(2)` — syscall 444.
pub(super) fn sys_landlock_create_ruleset(attr_ptr: u64, size: usize, flags: u32) -> u64 {
    let op = match validate_create_ruleset_args(attr_ptr, size, flags) {
        Ok(op) => op,
        Err(e) => return e,
    };
    match op {
        CreateRulesetOp::QueryVersion => LANDLOCK_ABI_VERSION,
        CreateRulesetOp::Create { attr_ptr, size } => {
            let mut raw = [0u8; core::mem::size_of::<LandlockRulesetAttr>()];
            if let Err(e) = uaccess::copy_from_user(&mut raw, attr_ptr) {
                return e;
            }
            // Match Linux copy_struct_from_user(): any non-zero trailing byte
            // beyond the known struct size yields E2BIG.
            if size > raw.len() {
                let mut offset = raw.len();
                let mut tail = [0u8; 64];
                while offset < size {
                    let chunk = (size - offset).min(tail.len());
                    if let Err(e) =
                        uaccess::copy_from_user(&mut tail[..chunk], attr_ptr + offset as u64)
                    {
                        return e;
                    }
                    if tail[..chunk].iter().any(|&b| b != 0) {
                        return E2BIG;
                    }
                    offset += chunk;
                }
            }
            let attr = decode_ruleset_attr(&raw);
            if let Err(e) = validate_handled_access_fs(attr.handled_access_fs) {
                return e;
            }
            // Honest ENOSYS until ruleset fds and VFS open/unlink/rename hooks
            // are wired (do not hand out a no-op sandbox fd).
            ENOSYS
        }
    }
}

/// `landlock_add_rule(2)` — syscall 445.
pub(super) fn sys_landlock_add_rule(
    ruleset_fd: i32,
    rule_type: u32,
    rule_attr_ptr: u64,
    flags: u32,
) -> u64 {
    if let Err(e) = validate_add_rule_args(ruleset_fd, rule_type, rule_attr_ptr, flags) {
        return e;
    }
    let mut raw = [0u8; core::mem::size_of::<LandlockPathBeneathAttr>()];
    if let Err(e) = uaccess::copy_from_user(&mut raw, rule_attr_ptr) {
        return e;
    }
    let attr = decode_path_beneath_attr(&raw);
    if let Err(e) = validate_path_beneath_attr(LANDLOCK_ACCESS_FS_MASK_V1, &attr) {
        return e;
    }
    // Honest ENOSYS: no ruleset fds exist yet until VFS enforcement is wired.
    ENOSYS
}

/// `landlock_restrict_self(2)` — syscall 446.
pub(super) fn sys_landlock_restrict_self(ruleset_fd: i32, flags: u32) -> u64 {
    if let Err(e) = validate_restrict_self_args(ruleset_fd, flags) {
        return e;
    }
    // Honest ENOSYS: task Landlock domain enforcement is not yet wired.
    ENOSYS
}

// ────────────────────────────────────────────────────────────────────────────
// Unit tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uapi_struct_sizes_match_linux_abi() {
        assert_eq!(core::mem::size_of::<LandlockRulesetAttr>(), 8);
        assert_eq!(core::mem::size_of::<LandlockPathBeneathAttr>(), 12);
        assert_eq!(core::mem::align_of::<LandlockPathBeneathAttr>(), 1);
        assert_eq!(LANDLOCK_ACCESS_FS_MASK_V1, 0x1fff);
        assert_eq!(LANDLOCK_ABI_VERSION, 1);
    }

    #[test]
    fn create_ruleset_flag_and_size_validation() {
        // Version query: exact args succeed.
        assert_eq!(
            validate_create_ruleset_args(0, 0, LANDLOCK_CREATE_RULESET_VERSION),
            Ok(CreateRulesetOp::QueryVersion)
        );
        // Version query with non-zero attr/size -> EINVAL.
        assert_eq!(
            validate_create_ruleset_args(0x1000, 0, LANDLOCK_CREATE_RULESET_VERSION),
            Err(EINVAL)
        );
        assert_eq!(
            validate_create_ruleset_args(0, 8, LANDLOCK_CREATE_RULESET_VERSION),
            Err(EINVAL)
        );
        // Unknown flag -> EINVAL.
        assert_eq!(validate_create_ruleset_args(0, 0, 1 << 1), Err(EINVAL));
        assert_eq!(
            validate_create_ruleset_args(0, 0, LANDLOCK_CREATE_RULESET_VERSION | (1 << 5)),
            Err(EINVAL)
        );
        // Size too small -> EINVAL.
        assert_eq!(validate_create_ruleset_args(0x1000, 0, 0), Err(EINVAL));
        assert_eq!(validate_create_ruleset_args(0x1000, 4, 0), Err(EINVAL));
        // Size too large -> E2BIG.
        assert_eq!(
            validate_create_ruleset_args(0x1000, PAGE_SIZE + 1, 0),
            Err(E2BIG)
        );
        // Null attr pointer -> EFAULT.
        assert_eq!(validate_create_ruleset_args(0, 8, 0), Err(EFAULT));
        // Valid create op.
        assert_eq!(
            validate_create_ruleset_args(0x1000, 8, 0),
            Ok(CreateRulesetOp::Create {
                attr_ptr: 0x1000,
                size: 8
            })
        );
        assert_eq!(
            validate_create_ruleset_args(0x1000, 16, 0),
            Ok(CreateRulesetOp::Create {
                attr_ptr: 0x1000,
                size: 16
            })
        );
    }

    #[test]
    fn add_rule_and_restrict_self_validation() {
        assert_eq!(validate_add_rule_args(3, LANDLOCK_RULE_PATH_BENEATH, 0x1000, 0), Ok(()));
        assert_eq!(validate_add_rule_args(3, LANDLOCK_RULE_PATH_BENEATH, 0x1000, 1), Err(EINVAL));
        assert_eq!(validate_add_rule_args(-1, LANDLOCK_RULE_PATH_BENEATH, 0x1000, 0), Err(EBADF));
        assert_eq!(validate_add_rule_args(3, 99, 0x1000, 0), Err(EINVAL));
        assert_eq!(validate_add_rule_args(3, LANDLOCK_RULE_PATH_BENEATH, 0, 0), Err(EFAULT));

        assert_eq!(validate_restrict_self_args(3, 0), Ok(()));
        assert_eq!(validate_restrict_self_args(3, 1), Err(EINVAL));
        assert_eq!(validate_restrict_self_args(-1, 0), Err(EBADF));
    }

    #[test]
    fn handled_access_and_path_beneath_validation() {
        assert_eq!(validate_handled_access_fs(0), Err(EINVAL));
        assert_eq!(validate_handled_access_fs(1 << 13), Err(EINVAL));
        assert_eq!(
            validate_handled_access_fs(LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE),
            Ok(LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE)
        );

        let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
        let ok_attr = LandlockPathBeneathAttr {
            allowed_access: LANDLOCK_ACCESS_FS_READ_FILE,
            parent_fd: 5,
        };
        assert_eq!(
            validate_path_beneath_attr(handled, &ok_attr),
            Ok(LANDLOCK_ACCESS_FS_READ_FILE)
        );

        let bad_fd = LandlockPathBeneathAttr {
            allowed_access: LANDLOCK_ACCESS_FS_READ_FILE,
            parent_fd: -1,
        };
        assert_eq!(validate_path_beneath_attr(handled, &bad_fd), Err(EBADF));

        let unhandled = LandlockPathBeneathAttr {
            allowed_access: LANDLOCK_ACCESS_FS_WRITE_FILE,
            parent_fd: 5,
        };
        assert_eq!(validate_path_beneath_attr(handled, &unhandled), Err(EINVAL));

        let empty = LandlockPathBeneathAttr {
            allowed_access: 0,
            parent_fd: 5,
        };
        assert_eq!(validate_path_beneath_attr(handled, &empty), Err(EINVAL));
    }

    #[test]
    fn ruleset_allows_access_semantics() {
        let handled = LANDLOCK_ACCESS_FS_READ_FILE
            | LANDLOCK_ACCESS_FS_WRITE_FILE
            | LANDLOCK_ACCESS_FS_READ_DIR;
        let mut rs = LandlockRuleset::new(handled).expect("valid handled mask");

        // Unhandled access is always allowed, even with no rules.
        assert!(rs.allows_access(&[100], LANDLOCK_ACCESS_FS_EXECUTE));
        assert!(rs.allows_access(&[], LANDLOCK_ACCESS_FS_MAKE_REG));

        // Handled access with no matching rule is denied.
        assert!(!rs.allows_access(&[100], LANDLOCK_ACCESS_FS_READ_FILE));
        assert!(!rs.allows_access(&[], LANDLOCK_ACCESS_FS_WRITE_FILE));

        // Add read rule on ancestor inode 10.
        rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE)
            .expect("valid rule");
        // Matching rule grants READ_FILE, still denies WRITE_FILE.
        assert!(rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE));
        assert!(!rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_WRITE_FILE));
        assert!(!rs.allows_access(
            &[10, 42],
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE
        ));
        // Unrelated path still denied.
        assert!(!rs.allows_access(&[99, 42], LANDLOCK_ACCESS_FS_READ_FILE));

        // Unioning a second rule on the same inode expands access.
        rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_WRITE_FILE)
            .expect("merge rule");
        assert!(rs.allows_access(
            &[10, 42],
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE
        ));

        // Rules from distinct ancestors accumulate.
        rs.add_path_beneath(42, LANDLOCK_ACCESS_FS_READ_DIR)
            .expect("child rule");
        assert!(rs.allows_access(
            &[10, 42],
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR
        ));

        // Reject out-of-scope rule additions.
        assert_eq!(rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_EXECUTE), Err(EINVAL));
        assert_eq!(rs.add_path_beneath(10, 0), Err(EINVAL));
    }

    #[test]
    fn sys_query_version_returns_abi_v1() {
        assert_eq!(
            sys_landlock_create_ruleset(0, 0, LANDLOCK_CREATE_RULESET_VERSION),
            LANDLOCK_ABI_VERSION
        );
        assert_eq!(
            sys_landlock_create_ruleset(0x1000, 0, LANDLOCK_CREATE_RULESET_VERSION),
            EINVAL
        );
        assert_eq!(sys_landlock_restrict_self(3, 0), ENOSYS);
    }

    #[test]
    fn domain_stacks_layers_by_intersection() {
        let mut rs1 = LandlockRuleset::new(
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE,
        )
        .unwrap();
        rs1.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE)
            .unwrap();
        let mut rs2 = LandlockRuleset::new(LANDLOCK_ACCESS_FS_READ_FILE).unwrap();
        rs2.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE)
            .unwrap();

        let mut dom = LandlockDomain::new();
        assert!(dom.is_empty());
        assert!(dom.allows_access(&[99], LANDLOCK_ACCESS_FS_READ_FILE));

        dom.push_layer(Arc::new(rs1));
        assert!(dom.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE));

        // Second layer handles only READ_FILE; WRITE_FILE becomes unrestricted
        // there but remains handled+granted by layer 1, so both still allowed.
        dom.push_layer(Arc::new(rs2));
        assert!(dom.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE));
        assert!(dom.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE));
        assert!(!dom.allows_access(&[99], LANDLOCK_ACCESS_FS_READ_FILE));
        assert_eq!(dom.layer_count(), 2);
    }

    #[test]
    fn vfs_op_access_bits_match_v1() {
        assert_eq!(access_bits_for_open(0, false, false), LANDLOCK_ACCESS_FS_READ_FILE);
        assert_eq!(access_bits_for_open(0o1, false, false), LANDLOCK_ACCESS_FS_WRITE_FILE);
        assert_eq!(access_bits_for_open(0o2, false, false), LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE);
        assert_eq!(access_bits_for_open(0x200, false, false), LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE);
        assert_eq!(access_bits_for_open(0, true, false), LANDLOCK_ACCESS_FS_READ_DIR);
        assert_eq!(access_bits_for_open(0, false, true), 0);
        assert_eq!(access_bits_for_unlink(false), LANDLOCK_ACCESS_FS_REMOVE_FILE);
        assert_eq!(access_bits_for_unlink(true), LANDLOCK_ACCESS_FS_REMOVE_DIR);
        assert_eq!(access_bits_for_mkdir(), LANDLOCK_ACCESS_FS_MAKE_DIR);
        assert_eq!(
            access_bits_for_rename(false),
            (LANDLOCK_ACCESS_FS_REMOVE_FILE, LANDLOCK_ACCESS_FS_MAKE_REG)
        );
        assert_eq!(
            access_bits_for_rename(true),
            (LANDLOCK_ACCESS_FS_REMOVE_DIR, LANDLOCK_ACCESS_FS_MAKE_DIR)
        );

        let mut rs = LandlockRuleset::new(
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_REMOVE_FILE | LANDLOCK_ACCESS_FS_MAKE_REG,
        )
        .unwrap();
        rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE).unwrap();
        let empty = LandlockDomain::new();
        assert!(domain_allows(&empty, LandlockVfsOp::Open, &[10], false, 0));
        let mut dom = LandlockDomain::new();
        dom.push_layer(Arc::new(rs));
        assert!(domain_allows(&dom, LandlockVfsOp::Open, &[10], false, 0));
        assert!(!domain_allows(&dom, LandlockVfsOp::Open, &[10], false, 0o1));
        assert!(!domain_allows(&dom, LandlockVfsOp::Unlink, &[10], false, 0));
        assert!(!domain_allows(&dom, LandlockVfsOp::Rename, &[10], false, 0));
    }

    #[test]
    fn decode_helpers_round_trip() {
        let mut rs_bytes = [0u8; 8];
        rs_bytes.copy_from_slice(&0x1fff_u64.to_ne_bytes());
        assert_eq!(decode_ruleset_attr(&rs_bytes).handled_access_fs, 0x1fff);

        let mut pb_bytes = [0u8; 12];
        pb_bytes[0..8].copy_from_slice(&(LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR).to_ne_bytes());
        pb_bytes[8..12].copy_from_slice(&7_i32.to_ne_bytes());
        let pb = decode_path_beneath_attr(&pb_bytes);
        let allowed = pb.allowed_access;
        let fd = pb.parent_fd;
        assert_eq!(allowed, LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR);
        assert_eq!(fd, 7);
    }
}
