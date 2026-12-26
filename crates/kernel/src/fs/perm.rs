//! File permission checks — Linux's discretionary access control.
//!
//! Before this module existed the kernel *stored* every file's mode and owner,
//! reported them from `stat`, and never once compared them against the caller.
//! `setuid(1000)` changed the reported uid and cost the process nothing: it
//! could still read `/etc/shadow`. This module is the comparison.
//!
//! ## Why the check takes an *intent*
//!
//! The rules are not a function of the file alone. Whether the caller may touch
//! it depends on what the caller intends: a `0640` file is readable by its
//! group and not writable by it, so the same file must answer differently to
//! `open(O_RDONLY)` and `open(O_WRONLY)`. Only the caller knows the intent — the
//! fs layer's `read_at` does not — so the syscall layer supplies it and the fs
//! layer stays free of policy.
//!
//! Following Linux, the check happens at **open** time. Once an fd is open its
//! access mode is the authority: a write to an fd opened `O_RDONLY` is refused
//! by the fd's own mode, not by re-checking the file's bits against whatever the
//! process's credentials are by then.
//!
//! ## What the checks cover
//!
//! | intent | what it needs |
//! |---|---|
//! | `Read` | `r` in the caller's class |
//! | `Write` | `w` in the caller's class |
//! | `Execute` | `x` in the caller's class |
//! | `Create` | `w` on the parent directory |
//! | `Remove` | `w` on the parent directory, plus the sticky bit's rule |
//! | `Chmod` | ownership, or `CAP_FOWNER` |
//! | `Chown` | `CAP_CHOWN` |
//!
//! Traversing a directory needs `x` on it, which is why it is a separate check
//! (`Access::Execute`) applied by the path walk to every intermediate
//! component: `/root/secret` is unreachable when `/root` is `0700`, even
//! though `secret` itself might be `0644`.
//!
//! ## The class
//!
//! The caller is classified against the file, most specific first: **owner** if
//! the effective uid matches; otherwise **group** if the file's gid is the
//! effective gid *or any supplementary group*; otherwise **other**. Getting the
//! supplementary list wrong here is how a real system silently denies a user
//! access to files they are supposed to share.

use alloc::vec::Vec;

use super::vfs::FileNode;
use crate::errno::sys::{EACCES, EPERM};

// ── Capabilities ────────────────────────────────────────────────────────────
//
// A subset of Linux's — the ones an access check actually consults. They are
// bits in a `u32` on the process rather than a separate table because nothing
// here grants or revokes them individually.

/// Bypass the read/write checks (Linux's `CAP_DAC_OVERRIDE`).
pub const CAP_DAC_OVERRIDE: u32 = 1 << 0;
/// Bypass the read and directory-traversal checks (Linux's
/// `CAP_DAC_READ_SEARCH`).
pub const CAP_DAC_READ_SEARCH: u32 = 1 << 1;
/// Bypass the ownership check on `chmod` (Linux's `CAP_FOWNER`).
pub const CAP_FOWNER: u32 = 1 << 2;
/// Change a file's owner and group (Linux's `CAP_CHOWN`).
pub const CAP_CHOWN: u32 = 1 << 3;
/// Change any of the caller's own uids (Linux's `CAP_SETUID`).
pub const CAP_SETUID: u32 = 1 << 4;
/// Change any of the caller's own gids (Linux's `CAP_SETGID`).
pub const CAP_SETGID: u32 = 1 << 5;
/// Load and unload kernel modules (Linux's `CAP_SYS_MODULE`).
pub const CAP_SYS_MODULE: u32 = 1 << 6;
/// Perform system administration operations (Linux's `CAP_SYS_ADMIN`).
/// Gates namespace creation, mounts, chroot, pivot_root, etc.
pub const CAP_SYS_ADMIN: u32 = 1 << 7;
/// Modify the capability sets of the current process (Linux's `CAP_SETPCAP`).
/// Required to add capabilities to the permitted set or to change another
/// process's capabilities.
pub const CAP_SETPCAP: u32 = 1 << 8;
/// Bypass permission checks for sending signals (Linux's `CAP_KILL`).
pub const CAP_KILL: u32 = 1 << 9;
/// Bind a socket to privileged ports (< 1024) (Linux's `CAP_NET_BIND_SERVICE`).
pub const CAP_NET_BIND_SERVICE: u32 = 1 << 10;
/// Perform network administration operations (Linux's `CAP_NET_ADMIN`).
pub const CAP_NET_ADMIN: u32 = 1 << 11;
/// Use RAW and PACKET sockets (Linux's `CAP_NET_RAW`).
pub const CAP_NET_RAW: u32 = 1 << 12;
/// Use `chroot(2)` (Linux's `CAP_SYS_CHROOT`).
pub const CAP_SYS_CHROOT: u32 = 1 << 13;
/// Trace arbitrary processes using `ptrace(2)` (Linux's `CAP_SYS_PTRACE`).
pub const CAP_SYS_PTRACE: u32 = 1 << 14;
/// Adjust process scheduling priority/niceness (Linux's `CAP_SYS_NICE`).
pub const CAP_SYS_NICE: u32 = 1 << 15;
/// Override resource limits (Linux's `CAP_SYS_RESOURCE`).
pub const CAP_SYS_RESOURCE: u32 = 1 << 16;
/// Create special files using `mknod(2)` (Linux's `CAP_MKNOD`).
pub const CAP_MKNOD: u32 = 1 << 17;
/// Write records to the kernel auditing log (Linux's `CAP_AUDIT_WRITE`).
pub const CAP_AUDIT_WRITE: u32 = 1 << 18;

/// Every capability this kernel knows about.
pub const CAP_ALL: u32 = CAP_DAC_OVERRIDE
    | CAP_DAC_READ_SEARCH
    | CAP_FOWNER
    | CAP_CHOWN
    | CAP_SETUID
    | CAP_SETGID
    | CAP_SETPCAP
    | CAP_SYS_MODULE
    | CAP_SYS_ADMIN
    | CAP_KILL
    | CAP_NET_BIND_SERVICE
    | CAP_NET_ADMIN
    | CAP_NET_RAW
    | CAP_SYS_CHROOT
    | CAP_SYS_PTRACE
    | CAP_SYS_NICE
    | CAP_SYS_RESOURCE
    | CAP_MKNOD
    | CAP_AUDIT_WRITE;

/// Process capability sets (zero-allocation, `#![no_std]`).
///
/// Mirrors Linux's five capability sets (`effective`, `permitted`,
/// `inheritable`, `bounding`, `ambient`) using DragOS's internal `CAP_*` bit
/// layout. Use [`linux_cap_to_dragos`] and [`dragos_to_linux_mask`] at the
/// `capget`/`capset`/`prctl` syscall boundary.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CapabilitySet {
    /// Capabilities actively checked during permission checks.
    pub effective: u32,
    /// Ceiling on what may be raised into `effective`.
    pub permitted: u32,
    /// Capabilities preserved across `execve(2)`.
    pub inheritable: u32,
    /// Limiting set applied on `execve(2)` and manipulated by `PR_CAPBSET_*`.
    pub bounding: u32,
    /// Capabilities preserved across `execve(2)` for unprivileged programs.
    pub ambient: u32,
}

impl CapabilitySet {
    /// Full root capability set: `effective`, `permitted`, and `bounding` set
    /// to [`CAP_ALL`]; `inheritable` and `ambient` empty.
    pub const fn new_root() -> Self {
        Self {
            effective: CAP_ALL,
            permitted: CAP_ALL,
            inheritable: 0,
            bounding: CAP_ALL,
            ambient: 0,
        }
    }

    /// Completely empty capability set.
    pub const fn new_empty() -> Self {
        Self {
            effective: 0,
            permitted: 0,
            inheritable: 0,
            bounding: 0,
            ambient: 0,
        }
    }

    /// Clear `bit` (a DragOS `CAP_*` mask) from the bounding set.
    pub fn drop_bounding(&mut self, bit: u32) {
        self.bounding &= !bit;
    }

    /// Return whether `bit` is currently present in the effective set.
    pub const fn has(&self, bit: u32) -> bool {
        bit != 0 && (self.effective & bit) == bit
    }

    /// Return the mask of all capabilities known to DragOS ([`CAP_ALL`]).
    pub const fn cap_all() -> u32 {
        CAP_ALL
    }
}

/// Map a Linux UAPI capability number (`<linux/capability.h>`) to its DragOS
/// internal `CAP_*` bit mask. Returns `None` for unmapped capability numbers.
pub const fn linux_cap_to_dragos(linux_cap: u32) -> Option<u32> {
    match linux_cap {
        0 => Some(CAP_CHOWN),
        1 => Some(CAP_DAC_OVERRIDE),
        2 => Some(CAP_DAC_READ_SEARCH),
        3 => Some(CAP_FOWNER),
        5 => Some(CAP_KILL),
        6 => Some(CAP_SETGID),
        7 => Some(CAP_SETUID),
        8 => Some(CAP_SETPCAP),
        10 => Some(CAP_NET_BIND_SERVICE),
        12 => Some(CAP_NET_ADMIN),
        13 => Some(CAP_NET_RAW),
        16 => Some(CAP_SYS_MODULE),
        18 => Some(CAP_SYS_CHROOT),
        19 => Some(CAP_SYS_PTRACE),
        21 => Some(CAP_SYS_ADMIN),
        23 => Some(CAP_SYS_NICE),
        24 => Some(CAP_SYS_RESOURCE),
        27 => Some(CAP_MKNOD),
        29 => Some(CAP_AUDIT_WRITE),
        _ => None,
    }
}

/// Convert a DragOS internal `CAP_*` bitmask into a Linux UAPI 64-bit
/// capability mask (`1u64 << linux_cap`). Unknown bits are ignored.
pub const fn dragos_to_linux_mask(mask: u32) -> u64 {
    let mut out = 0u64;
    if mask & CAP_CHOWN != 0 {
        out |= 1u64 << 0;
    }
    if mask & CAP_DAC_OVERRIDE != 0 {
        out |= 1u64 << 1;
    }
    if mask & CAP_DAC_READ_SEARCH != 0 {
        out |= 1u64 << 2;
    }
    if mask & CAP_FOWNER != 0 {
        out |= 1u64 << 3;
    }
    if mask & CAP_KILL != 0 {
        out |= 1u64 << 5;
    }
    if mask & CAP_SETGID != 0 {
        out |= 1u64 << 6;
    }
    if mask & CAP_SETUID != 0 {
        out |= 1u64 << 7;
    }
    if mask & CAP_SETPCAP != 0 {
        out |= 1u64 << 8;
    }
    if mask & CAP_NET_BIND_SERVICE != 0 {
        out |= 1u64 << 10;
    }
    if mask & CAP_NET_ADMIN != 0 {
        out |= 1u64 << 12;
    }
    if mask & CAP_NET_RAW != 0 {
        out |= 1u64 << 13;
    }
    if mask & CAP_SYS_MODULE != 0 {
        out |= 1u64 << 16;
    }
    if mask & CAP_SYS_CHROOT != 0 {
        out |= 1u64 << 18;
    }
    if mask & CAP_SYS_PTRACE != 0 {
        out |= 1u64 << 19;
    }
    if mask & CAP_SYS_ADMIN != 0 {
        out |= 1u64 << 21;
    }
    if mask & CAP_SYS_NICE != 0 {
        out |= 1u64 << 23;
    }
    if mask & CAP_SYS_RESOURCE != 0 {
        out |= 1u64 << 24;
    }
    if mask & CAP_MKNOD != 0 {
        out |= 1u64 << 27;
    }
    if mask & CAP_AUDIT_WRITE != 0 {
        out |= 1u64 << 29;
    }
    out
}

// ── The intent ──────────────────────────────────────────────────────────────

/// What the caller wants to do with a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// Read the file's contents (`O_RDONLY`).
    Read,
    /// Write the file's contents (`O_WRONLY`, `O_RDWR`, `O_TRUNC`).
    Write,
    /// Execute the file (`execve`), or traverse a directory.
    Execute,
    /// Create an entry in this directory.
    Create,
    /// Remove or rename an entry in this directory.
    Remove,
    /// Change the file's mode.
    Chmod,
    /// Change the file's owner or group.
    Chown,
}

// ── The identity ────────────────────────────────────────────────────────────

/// The caller's identity.
///
/// This is the **effective** identity: the real and saved ids matter to
/// `setuid` and `execve`, not to access checks.
#[derive(Clone, Debug)]
pub struct Creds {
    pub uid: u32,
    pub gid: u32,
    /// The supplementary group list (`getgroups(2)`).
    pub groups: Vec<u32>,
    /// Effective capabilities — those actually checked during access checks.
    pub cap_effective: u32,
    /// Permitted capabilities — the ceiling on what can be made effective.
    pub cap_permitted: u32,
    /// Inheritable capabilities — those preserved across exec.
    pub cap_inheritable: u32,
}

impl Creds {
    /// Whether this credential set may take the dentry cache's fast path.
    ///
    /// A caller that can lose the traversal check must not skip it, so only a
    /// caller holding the DAC-override capabilities may.
    pub fn bypasses_dac(&self) -> bool {
        self.cap_effective & (CAP_DAC_OVERRIDE | CAP_DAC_READ_SEARCH) != 0
    }

    /// Whether `gid` is the effective gid or one of the supplementary groups.
    pub fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }
}

/// The file's identity, as the fs layer stores it.
#[derive(Clone, Copy, Debug)]
pub struct FilePerms {
    /// The full `st_mode`, including the file-type bits.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

impl FilePerms {
    /// The sticky bit (`01000`).
    pub fn sticky(&self) -> bool {
        self.mode & 0o1000 != 0
    }
}

/// The verdict of a check.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    Allow,
    /// Refused; carries the errno to return (`EACCES` or `EPERM`).
    Deny(u64),
}

impl Decision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Decision::Allow)
    }

    /// The errno on refusal, `0` on success — the shape the syscall layer
    /// returns.
    pub fn errno(&self) -> u64 {
        match self {
            Decision::Allow => 0,
            Decision::Deny(e) => *e,
        }
    }
}

// ── Reading the credentials ─────────────────────────────────────────────────

/// The current thread's credentials, or `None` outside a process (kernel
/// boot, interrupt context).
///
/// `None` means "the kernel itself", which is unconstrained: a kernel that
/// could not read its own filesystem would not boot.
///
/// **Do not call this while holding another lock.** It takes `process.lock()`,
/// which is the innermost lock in the ordering (AGENTS.md §1).
pub fn current_creds() -> Option<Creds> {
    let thread = crate::tasks::current_thread()?;
    let proc_arc = thread.lock().process.clone();
    let process = proc_arc.lock();
    // Map the file-system uid/gid through the user namespace for permission
    // checks (Linux access checks run as fsuid/fsgid; they equal
    // euid/egid unless setfsuid/setfsgid diverged them). A process that
    // wrote uid_map (mapping outside 1000 → inside 0) should be seen as
    // uid 0 inside its namespace, not uid 1000.
    let userns = &process.namespaces.userns;
    let mapped_uid = userns.map_uid(process.fsuid);
    let mapped_gid = userns.map_gid(process.fsgid);
    Some(Creds {
        uid: mapped_uid,
        gid: mapped_gid,
        groups: process.groups.clone(),
        cap_effective: process.cap_effective,
        cap_permitted: process.cap_permitted,
        cap_inheritable: process.cap_inheritable,
    })
}

/// Build a [`FilePerms`] from a node's `stat`.
pub fn perms_of(node: &dyn FileNode) -> FilePerms {
    let st = node.stat();
    FilePerms {
        mode: st.st_mode,
        uid: st.st_uid,
        gid: st.st_gid,
    }
}

/// The permission bits of a mode, without the file type or the setuid/setgid
/// bits — what the class lookup works on.
fn class_bits(mode: u32, class: Class) -> u32 {
    match class {
        Class::Owner => (mode >> 6) & 7,
        Class::Group => (mode >> 3) & 7,
        Class::Other => mode & 7,
    }
}

enum Class {
    Owner,
    Group,
    Other,
}

fn class_of(file: &FilePerms, creds: &Creds) -> Class {
    if creds.uid == file.uid {
        Class::Owner
    } else if creds.in_group(file.gid) {
        Class::Group
    } else {
        Class::Other
    }
}

// ── The rules ───────────────────────────────────────────────────────────────

/// The bit a plain (`r`/`w`/`x`) intent needs in its class.
fn required_bit(access: Access) -> Option<u32> {
    match access {
        Access::Read => Some(0o4),
        Access::Write => Some(0o2),
        Access::Execute => Some(0o1),
        // Creating or removing an entry modifies the *directory*, so both need
        // the directory's write bit. The execute bit (the right to search the
        // directory) is the path walk's concern.
        Access::Create | Access::Remove => Some(0o2),
        Access::Chmod | Access::Chown => None,
    }
}

/// Decide whether `creds` may perform `access` on `file`.
pub fn check(file: &FilePerms, creds: &Creds, access: Access) -> Decision {
    // The capability bypasses come first, and they are narrower than "root may
    // do anything":
    //  * DAC_OVERRIDE covers read and write, but NOT execute (that is
    //    DAC_READ_SEARCH) and NOT the sticky bit or chmod/chown's ownership
    //    rules — Linux's root cannot rename another user's file out of a
    //    sticky directory, and a kernel that let it would be more permissive
    //    than the system it is imitating.
    if creds.cap_effective & CAP_DAC_OVERRIDE != 0
        && matches!(access, Access::Read | Access::Write | Access::Create | Access::Remove)
    {
        return Decision::Allow;
    }
    if creds.cap_effective & CAP_DAC_READ_SEARCH != 0 && access == Access::Execute {
        return Decision::Allow;
    }

    match access {
        Access::Chmod => {
            // Only the owner (or CAP_FOWNER) may change the mode.
            if creds.uid == file.uid || creds.cap_effective & CAP_FOWNER != 0 {
                Decision::Allow
            } else {
                Decision::Deny(EPERM)
            }
        }
        Access::Chown => {
            // Changing the *owner* is root-only. The "owner may change the
            // group, to a group they belong to" exception is the syscall's,
            // because only it knows which of the two ids is changing.
            if creds.cap_effective & CAP_CHOWN != 0 {
                Decision::Allow
            } else {
                Decision::Deny(EPERM)
            }
        }
        _ => {
            let need = required_bit(access).unwrap_or(0);
            let bits = class_bits(file.mode, class_of(file, creds));
            if bits & need == need {
                Decision::Allow
            } else {
                Decision::Deny(EACCES)
            }
        }
    }
}

/// Whether the caller may remove (or rename away) the entry `entry_owner`
/// owns, from the directory `dir`.
///
/// The sticky bit is what protects `/tmp`: without it, a world-writable
/// directory lets anyone delete anyone's file. With it, only the entry's
/// owner, the directory's owner, or `CAP_FOWNER` may.
pub fn check_sticky(dir: &FilePerms, entry_owner: u32, creds: &Creds) -> Decision {
    if !dir.sticky() {
        return Decision::Allow;
    }
    if creds.uid == entry_owner || creds.uid == dir.uid || creds.cap_effective & CAP_FOWNER != 0 {
        Decision::Allow
    } else {
        Decision::Deny(EPERM)
    }
}

/// The `(uid, gid)` a new entry created in `parent` by `creds` gets.
///
/// Linux's rule: the owner is the caller; the group is the parent directory's
/// **if the caller is in it** (which makes a shared directory's contents stay
/// in the shared group), otherwise the caller's effective gid.
pub fn new_file_owner(parent: &FilePerms, creds: &Creds) -> (u32, u32) {
    let gid = if creds.in_group(parent.gid) {
        parent.gid
    } else {
        creds.gid
    };
    (creds.uid, gid)
}

/// Apply a new file's mode: the requested bits, minus the umask.
pub fn apply_umask(mode: u32, umask: u32) -> u32 {
    mode & 0o7777 & !(umask & 0o7777)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PAIRS: [(u32, u32); 19] = [
        (0, CAP_CHOWN),
        (1, CAP_DAC_OVERRIDE),
        (2, CAP_DAC_READ_SEARCH),
        (3, CAP_FOWNER),
        (5, CAP_KILL),
        (6, CAP_SETGID),
        (7, CAP_SETUID),
        (8, CAP_SETPCAP),
        (10, CAP_NET_BIND_SERVICE),
        (12, CAP_NET_ADMIN),
        (13, CAP_NET_RAW),
        (16, CAP_SYS_MODULE),
        (18, CAP_SYS_CHROOT),
        (19, CAP_SYS_PTRACE),
        (21, CAP_SYS_ADMIN),
        (23, CAP_SYS_NICE),
        (24, CAP_SYS_RESOURCE),
        (27, CAP_MKNOD),
        (29, CAP_AUDIT_WRITE),
    ];

    #[test]
    fn existing_cap_bits_unchanged_and_all_distinct() {
        assert_eq!(CAP_DAC_OVERRIDE, 1 << 0);
        assert_eq!(CAP_DAC_READ_SEARCH, 1 << 1);
        assert_eq!(CAP_FOWNER, 1 << 2);
        assert_eq!(CAP_CHOWN, 1 << 3);
        assert_eq!(CAP_SETUID, 1 << 4);
        assert_eq!(CAP_SETGID, 1 << 5);
        assert_eq!(CAP_SYS_MODULE, 1 << 6);
        assert_eq!(CAP_SYS_ADMIN, 1 << 7);
        assert_eq!(CAP_SETPCAP, 1 << 8);

        let mut combined = 0u32;
        for &(_, bit) in &ALL_PAIRS {
            assert_eq!(bit.count_ones(), 1);
            assert_eq!(combined & bit, 0);
            combined |= bit;
        }
        assert_eq!(combined, CAP_ALL);
        assert_eq!(CAP_ALL, (1u32 << 19) - 1);
    }

    #[test]
    fn capability_set_root_and_empty() {
        let mut root = CapabilitySet::new_root();
        assert_eq!(root.effective, CAP_ALL);
        assert_eq!(root.permitted, CAP_ALL);
        assert_eq!(root.inheritable, 0);
        assert_eq!(root.bounding, CAP_ALL);
        assert_eq!(root.ambient, 0);
        assert_eq!(CapabilitySet::cap_all(), CAP_ALL);
        assert!(root.has(CAP_SYS_ADMIN));
        assert!(root.has(CAP_AUDIT_WRITE));
        assert!(root.has(CAP_KILL | CAP_NET_RAW));
        assert!(!root.has(0));

        root.drop_bounding(CAP_SYS_CHROOT);
        assert_eq!(root.bounding & CAP_SYS_CHROOT, 0);
        assert_ne!(root.bounding & CAP_SYS_ADMIN, 0);
        // Dropping bounding does not clear effective.
        assert!(root.has(CAP_SYS_CHROOT));

        let empty = CapabilitySet::new_empty();
        assert_eq!(empty.effective, 0);
        assert_eq!(empty.permitted, 0);
        assert_eq!(empty.inheritable, 0);
        assert_eq!(empty.bounding, 0);
        assert_eq!(empty.ambient, 0);
        assert!(!empty.has(CAP_DAC_OVERRIDE));
    }

    #[test]
    fn linux_to_dragos_and_reverse_roundtrip() {
        let mut expected_linux_all = 0u64;
        for &(linux_cap, dragos_bit) in &ALL_PAIRS {
            assert_eq!(linux_cap_to_dragos(linux_cap), Some(dragos_bit));
            assert_eq!(dragos_to_linux_mask(dragos_bit), 1u64 << linux_cap);
            expected_linux_all |= 1u64 << linux_cap;
        }
        assert_eq!(dragos_to_linux_mask(CAP_ALL), expected_linux_all);
        assert_eq!(dragos_to_linux_mask(0), 0);
        // Unknown high bits are ignored cleanly.
        assert_eq!(dragos_to_linux_mask(1u32 << 31), 0);
        assert_eq!(
            dragos_to_linux_mask(CAP_KILL | (1u32 << 30)),
            1u64 << 5
        );
    }

    #[test]
    fn linux_cap_to_dragos_unmapped_returns_none() {
        for &unmapped in &[4u32, 9, 11, 14, 15, 17, 20, 22, 25, 26, 28, 30, 31, 40, u32::MAX] {
            assert_eq!(linux_cap_to_dragos(unmapped), None);
        }
    }
}
