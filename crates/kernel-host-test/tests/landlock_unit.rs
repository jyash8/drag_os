//! Host-testable unit tests for Landlock ABI v1 policy logic.
//!
//! Standalone copies of the pure functions from
//! `crates/kernel/src/syscalls/landlock.rs`, so they can be tested on the
//! host without depending on the no_std kernel crate.
//!
//! Run with: cargo test -p kernel-host-test --test landlock_unit

use std::sync::Arc;

// Linux UAPI constants (mirrors crates/kernel/src/syscalls/landlock.rs)
pub const LANDLOCK_ABI_VERSION: u64 = 1;
pub const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
pub const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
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
pub const LANDLOCK_ACCESS_FS_MASK_V1: u64 = (1u64 << 13) - 1;

pub const EINVAL: u64 = 22;
pub const EFAULT: u64 = 14;
pub const E2BIG: u64 = 7;
pub const EBADF: u64 = 9;

#[repr(C)]
pub struct LandlockRulesetAttr {
    pub handled_access_fs: u64,
}

#[repr(C, packed)]
pub struct LandlockPathBeneathAttr {
    pub allowed_access: u64,
    pub parent_fd: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateRulesetOp {
    QueryVersion,
    Create { attr_ptr: u64, size: usize },
}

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
    if size > 4096 {
        return Err(E2BIG);
    }
    if attr_ptr == 0 {
        return Err(EFAULT);
    }
    Ok(CreateRulesetOp::Create { attr_ptr, size })
}

pub fn validate_handled_access_fs(handled_access_fs: u64) -> Result<u64, u64> {
    if handled_access_fs == 0 || (handled_access_fs & !LANDLOCK_ACCESS_FS_MASK_V1) != 0 {
        return Err(EINVAL);
    }
    Ok(handled_access_fs)
}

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

pub fn validate_path_beneath_attr(
    handled_access_fs: u64,
    attr: &LandlockPathBeneathAttr,
) -> Result<u64, u64> {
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

pub fn validate_restrict_self_args(ruleset_fd: i32, flags: u32) -> Result<(), u64> {
    if flags != 0 {
        return Err(EINVAL);
    }
    if ruleset_fd < 0 {
        return Err(EBADF);
    }
    Ok(())
}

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

pub fn access_bits_for_unlink(is_dir: bool) -> u64 {
    if is_dir {
        LANDLOCK_ACCESS_FS_REMOVE_DIR
    } else {
        LANDLOCK_ACCESS_FS_REMOVE_FILE
    }
}

pub fn access_bits_for_mkdir() -> u64 {
    LANDLOCK_ACCESS_FS_MAKE_DIR
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathBeneathRule {
    pub parent_ino: u64,
    pub allowed_access: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandlockRuleset {
    handled_access_fs: u64,
    rules: Vec<PathBeneathRule>,
}

impl LandlockRuleset {
    pub fn new(handled_access_fs: u64) -> Result<Self, u64> {
        if handled_access_fs == 0 || (handled_access_fs & !LANDLOCK_ACCESS_FS_MASK_V1) != 0 {
            return Err(EINVAL);
        }
        Ok(Self {
            handled_access_fs,
            rules: Vec::new(),
        })
    }

    pub fn handled_access_fs(&self) -> u64 {
        self.handled_access_fs
    }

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

#[derive(Clone, Debug, Default)]
pub struct LandlockDomain {
    layers: Vec<Arc<LandlockRuleset>>,
}

impl LandlockDomain {
    pub fn new() -> Self {
        Self { layers: Vec::new() }
    }

    pub fn push_layer(&mut self, ruleset: Arc<LandlockRuleset>) {
        self.layers.push(ruleset);
    }

    pub fn allows_access(&self, ancestor_inos: &[u64], access: u64) -> bool {
        self.layers
            .iter()
            .all(|rs| rs.allows_access(ancestor_inos, access))
    }
}

#[test]
fn create_ruleset_version_query() {
    match validate_create_ruleset_args(0, 0, LANDLOCK_CREATE_RULESET_VERSION) {
        Ok(CreateRulesetOp::QueryVersion) => {}
        other => panic!("Expected QueryVersion, got {:?}", other),
    }
}

#[test]
fn create_ruleset_version_query_rejects_nonzero_attr() {
    assert_eq!(
        validate_create_ruleset_args(0x1000, 0, LANDLOCK_CREATE_RULESET_VERSION),
        Err(EINVAL)
    );
    assert_eq!(
        validate_create_ruleset_args(0, 8, LANDLOCK_CREATE_RULESET_VERSION),
        Err(EINVAL)
    );
}

#[test]
fn create_ruleset_unknown_flag_rejected() {
    assert_eq!(
        validate_create_ruleset_args(0, 0, 1 << 1),
        Err(EINVAL)
    );
    assert_eq!(
        validate_create_ruleset_args(0, 0, LANDLOCK_CREATE_RULESET_VERSION | (1 << 5)),
        Err(EINVAL)
    );
}

#[test]
fn create_ruleset_size_too_small() {
    assert_eq!(
        validate_create_ruleset_args(0x1000, 0, 0),
        Err(EINVAL)
    );
    assert_eq!(
        validate_create_ruleset_args(0x1000, 4, 0),
        Err(EINVAL)
    );
}

#[test]
fn create_ruleset_size_too_large() {
    assert_eq!(
        validate_create_ruleset_args(0x1000, LANDLOCK_ACCESS_FS_MASK_V1 as usize + 1, 0),
        Err(E2BIG)
    );
}

#[test]
fn create_ruleset_null_attr() {
    assert_eq!(
        validate_create_ruleset_args(0, 8, 0),
        Err(EFAULT)
    );
}

#[test]
fn create_ruleset_valid() {
    assert_eq!(
        validate_create_ruleset_args(0x1000, 8, 0),
        Ok(CreateRulesetOp::Create { attr_ptr: 0x1000, size: 8 })
    );
    assert_eq!(
        validate_create_ruleset_args(0x1000, 16, 0),
        Ok(CreateRulesetOp::Create { attr_ptr: 0x1000, size: 16 })
    );
}

#[test]
fn handled_access_fs_validation() {
    assert_eq!(validate_handled_access_fs(0), Err(EINVAL));
    assert_eq!(validate_handled_access_fs(1 << 13), Err(EINVAL));
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    assert_eq!(
        validate_handled_access_fs(handled),
        Ok(handled)
    );
}

#[test]
fn path_beneath_attr_validation() {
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
    assert_eq!(
        validate_path_beneath_attr(handled, &bad_fd),
        Err(EBADF)
    );

    let unhandled = LandlockPathBeneathAttr {
        allowed_access: LANDLOCK_ACCESS_FS_WRITE_FILE,
        parent_fd: 5,
    };
    assert_eq!(
        validate_path_beneath_attr(handled, &unhandled),
        Err(EINVAL)
    );

    let empty = LandlockPathBeneathAttr {
        allowed_access: 0,
        parent_fd: 5,
    };
    assert_eq!(
        validate_path_beneath_attr(handled, &empty),
        Err(EINVAL)
    );
}

#[test]
fn ruleset_allows_access_unhandled_always_allowed() {
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    let mut rs = LandlockRuleset::new(handled).expect("valid handled mask");

    assert!(rs.allows_access(&[100], LANDLOCK_ACCESS_FS_EXECUTE));
    assert!(rs.allows_access(&[], LANDLOCK_ACCESS_FS_MAKE_REG));
}

#[test]
fn ruleset_allows_access_handled_denied_without_rule() {
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    let mut rs = LandlockRuleset::new(handled).expect("valid handled mask");

    assert!(!rs.allows_access(&[100], LANDLOCK_ACCESS_FS_READ_FILE));
    assert!(!rs.allows_access(&[], LANDLOCK_ACCESS_FS_WRITE_FILE));
}

#[test]
fn ruleset_allows_access_matching_rule_grants() {
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    let mut rs = LandlockRuleset::new(handled).expect("valid handled mask");

    rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE)
        .expect("valid rule");

    assert!(rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE));
    assert!(!rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_WRITE_FILE));
    assert!(!rs.allows_access(&[99, 42], LANDLOCK_ACCESS_FS_READ_FILE));
}

#[test]
fn ruleset_union_same_inode() {
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    let mut rs = LandlockRuleset::new(handled).expect("valid handled mask");

    rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE)
        .expect("valid rule");
    rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_WRITE_FILE)
        .expect("merge rule");

    assert!(rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE));
    assert!(rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_WRITE_FILE));
    assert!(rs.allows_access(
        &[10, 42],
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE
    ));
}

#[test]
fn ruleset_distinct_ancestors_accumulate() {
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
    let mut rs = LandlockRuleset::new(handled).expect("valid handled mask");

    rs.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE)
        .expect("valid rule");
    rs.add_path_beneath(42, LANDLOCK_ACCESS_FS_READ_DIR)
        .expect("child rule");

    assert!(rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE));
    assert!(rs.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_DIR));
    assert!(rs.allows_access(
        &[10, 42],
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR
    ));
    assert!(!rs.allows_access(&[99, 42], LANDLOCK_ACCESS_FS_READ_FILE));
}

#[test]
fn domain_allows_intersection() {
    let handled = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    let mut rs1 = LandlockRuleset::new(handled).expect("valid handled mask");
    rs1.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE)
        .expect("valid rule");

    let mut rs2 = LandlockRuleset::new(LANDLOCK_ACCESS_FS_READ_FILE).expect("valid handled mask");
    rs2.add_path_beneath(10, LANDLOCK_ACCESS_FS_READ_FILE)
        .expect("valid rule");

    let mut dom = LandlockDomain::new();
    dom.push_layer(Arc::new(rs1));
    dom.push_layer(Arc::new(rs2));

    // Layer 1 grants READ+WRITE, layer 2 grants only READ
    // Intersection: READ allowed by both, WRITE allowed by layer 1 and
    // unrestricted by layer 2 (layer 2 doesn't handle WRITE_FILE)
    assert!(dom.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE));
    assert!(dom.allows_access(&[10, 42], LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE));
    assert!(!dom.allows_access(&[99, 42], LANDLOCK_ACCESS_FS_READ_FILE));
}

#[test]
fn open_bits_read_only() {
    assert_eq!(
        access_bits_for_open(0, false, false),
        LANDLOCK_ACCESS_FS_READ_FILE
    );
    assert_eq!(
        access_bits_for_open(0o1, false, false),
        LANDLOCK_ACCESS_FS_WRITE_FILE
    );
    assert_eq!(
        access_bits_for_open(0o2, false, false),
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE
    );
    assert_eq!(
        access_bits_for_open(0x200, false, false),
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE
    );
}

#[test]
fn open_bits_directory() {
    assert_eq!(
        access_bits_for_open(0, true, false),
        LANDLOCK_ACCESS_FS_READ_DIR
    );
    assert_eq!(
        access_bits_for_open(0, false, true),
        0
    );
}

#[test]
fn unlink_bits() {
    assert_eq!(
        access_bits_for_unlink(false),
        LANDLOCK_ACCESS_FS_REMOVE_FILE
    );
    assert_eq!(
        access_bits_for_unlink(true),
        LANDLOCK_ACCESS_FS_REMOVE_DIR
    );
}

#[test]
fn mkdir_bits() {
    assert_eq!(
        access_bits_for_mkdir(),
        LANDLOCK_ACCESS_FS_MAKE_DIR
    );
}

#[test]
fn rename_bits() {
    assert_eq!(
        access_bits_for_rename(false),
        (LANDLOCK_ACCESS_FS_REMOVE_FILE, LANDLOCK_ACCESS_FS_MAKE_REG)
    );
    assert_eq!(
        access_bits_for_rename(true),
        (LANDLOCK_ACCESS_FS_REMOVE_DIR, LANDLOCK_ACCESS_FS_MAKE_DIR)
    );
}
