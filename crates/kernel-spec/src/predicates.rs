//! Formal verification of three pure kernel predicates.
//!
//! Section 4 is the C1 pilot: the REAL `crates/kernel/src/fs/dirent.rs` is
//! included as a Verus module and the functional specs of
//! `pack_dirent`/`pack_dirent64` are attached to the real function paths,
//! then bridged to the reclen models below (see the section-4 header for
//! the trust boundary). Sections 1-3 remain standalone models
//! (AGENTS.md §13: hand-copied models, not compiled or linked against the
//! kernel binary) of:
//! 1. `sys_faccessat` permission check
//!    (`crates/kernel/src/arch/x86_64/syscalls/fsio.rs:2574-2640`; the
//!    permission check proper is at :2611-2639).
//! 2. Legacy `getdents` record length (`pack_dirent`,
//!    `crates/kernel/src/fs/dirent.rs:60-80`) and, for contrast,
//!    `pack_dirent64` (:29-52).
//! 3. PCI id-table match (`probe_registered_drivers`,
//!    `crates/kernel/src/linuxkpi/pci.rs:264-325`; the per-entry match is
//!    at :301-310).
//!
//! Scope limits are documented per predicate below. Proof functions are
//! deliberately consolidated (several ensures clauses per function) so
//! the module's verified-theorem count stays in the intended range;
//! each clause below is nevertheless an independently checked claim.

extern crate alloc;

use vstd::prelude::*;
use vstd::utf8::encode_utf8;

verus! {

// ---------------------------------------------------------------------------
// 1. faccessat permission check (fsio.rs:2611-2639)
// ---------------------------------------------------------------------------

pub const F_OK: u32 = 0;
pub const R_OK: u32 = 4;
pub const W_OK: u32 = 2;
pub const X_OK: u32 = 1;

/// Any-execute-bits mask tested for root `X_OK` (`0o111`, fsio.rs:2623).
pub const ANY_EXEC: u32 = 0o111;

/// Applicable permission-class bits, mirroring fsio.rs:2628-2634:
/// owner `(st_mode >> 6) & 7` if `st_uid == uid`; else group
/// `(st_mode >> 3) & 7` if group member; else other `st_mode & 7`.
///
/// `group_member` abstracts the kernel disjunction
/// `st_gid == creds.gid || creds.groups.contains(&st_gid)` (:2630):
/// primary-gid equality and supplementary-group membership are collapsed
/// into one caller-supplied boolean. Theorems about the group/other
/// classes are therefore conditional on that abstraction, not on how
/// membership was computed; the kernel's `file_gid` itself never appears
/// in the model beyond that boolean.
pub open spec fn faccess_class_bits(
    file_mode: u32, file_uid: u32, uid: u32, group_member: bool,
) -> u32 {
    if file_uid == uid {
        (file_mode >> 6) & 7
    } else if group_member {
        (file_mode >> 3) & 7
    } else {
        file_mode & 7
    }
}

/// Permission-component model of `sys_faccessat`, preserving the kernel's
/// branch order:
/// - `mode == 0` (`F_OK`) is granted first (:2611-2613), before creds are
///   consulted. In the kernel this point is reached only after a
///   successful stat, so "always granted" here means the permission
///   check itself never denies `F_OK`, not that a missing file succeeds.
/// - Root (`uid == 0`, :2622-2627) is granted unless `X_OK` is requested,
///   no execute bit is set (`file_mode & 0o111 == 0`), and the file is
///   not a directory. `is_dir` abstracts the kernel test
///   `st_mode & 0o170000 == 0o040000` (:2623).
/// - Non-root (:2628-2639) is granted iff every requested bit is in the
///   applicable class bits: `(mode & !bits) == 0`.
///
/// Not modelled: `mode & !7` validation (`EINVAL`, :2578-2580), flags,
/// path/dirfd/stat resolution and its errors, `current_creds()` failure
/// (`EPERM`, :2618-2621 — the root/non-root split below assumes creds
/// exist, as the kernel does past that check), the actual mode type bits
/// behind `is_dir`, and AT_EACCESS/fsuid selection (the kernel already
/// runs as fsuid).
pub open spec fn faccess_granted(
    uid: u32, mode_req: u32, file_mode: u32, file_uid: u32,
    group_member: bool, is_dir: bool,
) -> bool {
    if mode_req == 0 {
        true
    } else if uid == 0 {
        !((mode_req & X_OK) != 0 && (file_mode & ANY_EXEC) == 0 && !is_dir)
    } else {
        (mode_req & !faccess_class_bits(file_mode, file_uid, uid, group_member)) == 0
    }
}

/// Root behaviour (fsio.rs:2622-2627), plus root `F_OK`:
/// - `R_OK`/`W_OK` (and `F_OK`) are granted unconditionally: the only
///   root denial requires the `X_OK` bit, which none of them carries.
/// - On a non-directory, `X_OK` is granted iff any execute bit is set
///   (`file_mode & 0o111 != 0`).
/// - On a directory, `X_OK` is granted regardless of execute bits (the
///   `st_mode & 0o170000 != 0o040000` conjunct at :2623).
pub proof fn faccessat_root_grants(
    file_mode: u32, file_uid: u32, group_member: bool, is_dir: bool,
)
    ensures
        faccess_granted(0, R_OK, file_mode, file_uid, group_member, is_dir),
        faccess_granted(0, W_OK, file_mode, file_uid, group_member, is_dir),
        faccess_granted(0, F_OK, file_mode, file_uid, group_member, is_dir),
        faccess_granted(0, X_OK, file_mode, file_uid, group_member, false)
            <==> ((file_mode & ANY_EXEC) != 0),
        faccess_granted(0, X_OK, file_mode, file_uid, group_member, true),
{
    assert((R_OK & X_OK) == 0 && (W_OK & X_OK) == 0 && (X_OK & X_OK) != 0) by (bit_vector);
    assert(faccess_granted(0, R_OK, file_mode, file_uid, group_member, is_dir)
        == !((R_OK & X_OK) != 0 && (file_mode & ANY_EXEC) == 0 && !is_dir));
    assert(faccess_granted(0, W_OK, file_mode, file_uid, group_member, is_dir)
        == !((W_OK & X_OK) != 0 && (file_mode & ANY_EXEC) == 0 && !is_dir));
    assert(faccess_granted(0, F_OK, file_mode, file_uid, group_member, is_dir) == true);
    assert(faccess_granted(0, X_OK, file_mode, file_uid, group_member, false)
        == !((X_OK & X_OK) != 0 && (file_mode & ANY_EXEC) == 0 && !false));
    assert(faccess_granted(0, X_OK, file_mode, file_uid, group_member, true)
        == !((X_OK & X_OK) != 0 && (file_mode & ANY_EXEC) == 0 && !true));
}

/// Non-root: a grant implies every requested bit is in the applicable
/// class bits (`(mode & !bits) == 0`, fsio.rs:2635-2639); and `F_OK` is
/// never denied by the permission check for a non-root uid either
/// (:2611-2613 — existence is handled outside the model, after a
/// successful stat in the kernel).
pub proof fn faccessat_nonroot_granted_implies_subset(
    uid: u32, mode_req: u32, file_mode: u32, file_uid: u32,
    group_member: bool, is_dir: bool,
)
    requires
        uid != 0,
        faccess_granted(uid, mode_req, file_mode, file_uid, group_member, is_dir),
    ensures
        (mode_req & !faccess_class_bits(file_mode, file_uid, uid, group_member)) == 0,
        faccess_granted(uid, F_OK, file_mode, file_uid, group_member, is_dir),
{
    assert(faccess_granted(uid, F_OK, file_mode, file_uid, group_member, is_dir) == true);
    if mode_req == 0 {
        assert(mode_req == 0);
        assert((0u32 & !faccess_class_bits(file_mode, file_uid, uid, group_member)) == 0)
            by (bit_vector);
    } else {
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, group_member, is_dir)
            == ((mode_req & !faccess_class_bits(file_mode, file_uid, uid, group_member)) == 0));
        assert((mode_req & !faccess_class_bits(file_mode, file_uid, uid, group_member)) == 0);
    }
}

/// Owner class takes precedence over group class: when `file_uid == uid`
/// the class bits are the owner bits regardless of group membership, the
/// grant depends only on the owner bits, and a request covered by the
/// group bits but not the owner bits is denied even for a group member
/// (fsio.rs:2628-2631 — the owner arm is tested first).
pub proof fn faccessat_owner_class_takes_precedence_over_group(
    uid: u32, mode_req: u32, file_mode: u32, file_uid: u32,
    group_member: bool, is_dir: bool,
)
    requires
        uid != 0,
        file_uid == uid,
    ensures
        faccess_class_bits(file_mode, file_uid, uid, group_member) == ((file_mode >> 6) & 7),
        faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir)
            == faccess_granted(uid, mode_req, file_mode, file_uid, false, is_dir),
        faccess_granted(uid, mode_req, file_mode, file_uid, group_member, is_dir)
            <==> (mode_req == 0 || (mode_req & !((file_mode >> 6) & 7)) == 0),
        ((mode_req & !((file_mode >> 3) & 7)) == 0
            && (mode_req & !((file_mode >> 6) & 7)) != 0)
            ==> !faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir),
{
    assert(faccess_class_bits(file_mode, file_uid, uid, group_member) == ((file_mode >> 6) & 7));
    assert(faccess_class_bits(file_mode, file_uid, uid, true) == ((file_mode >> 6) & 7));
    assert(faccess_class_bits(file_mode, file_uid, uid, false) == ((file_mode >> 6) & 7));
    if mode_req == 0 {
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir) == true);
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, false, is_dir) == true);
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, group_member, is_dir) == true);
        assert(mode_req == 0);
        assert((0u32 & !((file_mode >> 6) & 7)) == 0) by (bit_vector);
    } else {
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir)
            == ((mode_req & !((file_mode >> 6) & 7)) == 0));
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, false, is_dir)
            == ((mode_req & !((file_mode >> 6) & 7)) == 0));
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, group_member, is_dir)
            == ((mode_req & !((file_mode >> 6) & 7)) == 0));
    }
}

/// The group class applies only when the uid differs from the file
/// owner's: then a group member is judged on the group bits
/// `(file_mode >> 3) & 7` and a non-member on the other bits
/// `file_mode & 7` (fsio.rs:2628-2634).
pub proof fn faccessat_group_class_only_when_uid_differs(
    uid: u32, mode_req: u32, file_mode: u32, file_uid: u32, is_dir: bool,
)
    requires
        uid != 0,
        file_uid != uid,
    ensures
        faccess_class_bits(file_mode, file_uid, uid, true) == ((file_mode >> 3) & 7),
        faccess_class_bits(file_mode, file_uid, uid, false) == (file_mode & 7),
        faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir)
            <==> (mode_req == 0 || (mode_req & !((file_mode >> 3) & 7)) == 0),
        faccess_granted(uid, mode_req, file_mode, file_uid, false, is_dir)
            <==> (mode_req == 0 || (mode_req & !(file_mode & 7)) == 0),
{
    assert(faccess_class_bits(file_mode, file_uid, uid, true) == ((file_mode >> 3) & 7));
    assert(faccess_class_bits(file_mode, file_uid, uid, false) == (file_mode & 7));
    if mode_req == 0 {
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir) == true);
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, false, is_dir) == true);
        assert(mode_req == 0);
    } else {
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, true, is_dir)
            == ((mode_req & !((file_mode >> 3) & 7)) == 0));
        assert(faccess_granted(uid, mode_req, file_mode, file_uid, false, is_dir)
            == ((mode_req & !(file_mode & 7)) == 0));
    }
}

// ---------------------------------------------------------------------------
// 2. getdents record lengths (dirent.rs:68-78 legacy, :37-38 dirent64)
// ---------------------------------------------------------------------------

/// Legacy reclen (dirent.rs:68-69): `needed = 18 + name_len + 1`, then
/// `(needed + 1).div_ceil(8) * 8` — the extra `+1` is room for the
/// trailing `d_type` byte, written at index `reclen - 1` (:78). The name
/// occupies `18..18+name_len` and its NUL terminator index
/// `18 + name_len` (:76-77). Written here in the equivalent
/// `((needed + 1 + 7) / 8) * 8` form.
pub open spec fn legacy_reclen(name_len: int) -> int {
    ((18 + name_len + 1 + 1 + 7) / 8) * 8
}

/// dirent64 reclen (dirent.rs:37-38): `needed = 19 + name_len + 1`
/// (19-byte header incl. `d_type` at index 18, name at `19..`, NUL
/// terminator at index `19 + name_len`, :46-48).
///
/// Not modelled (either format): the `reclen > buf.len()` fit check
/// returning 0 (:39-41 / :70-72), the `(reclen as u16)` truncation of
/// the stored length field (:45 / :75 — the model assumes the reclen
/// fits `u16`, as it must past the fit check for any buffer the kernel
/// actually passes), zero padding bytes, and name contents (no embedded
/// NUL; `name_len` is the content length, a mathematical integer
/// `>= 0` in the theorems).
pub open spec fn dirent64_reclen(name_len: int) -> int {
    ((19 + name_len + 1 + 7) / 8) * 8
}

/// Legacy reclen (dirent.rs:69): 8-byte aligned; covers header + name +
/// NUL + trailing type byte (`19 + name_len + 1`, so the bound
/// `>= 19 + name_len` follows) with overshoot < 8 (exact
/// `div_ceil(8) * 8`); and the `d_type` index `reclen - 1` lies
/// strictly past the NUL terminator index `18 + name_len` — writing it
/// (:78) never clobbers the name or its NUL — and inside the record
/// (`reclen - 1 < reclen`, `reclen > 0`).
pub proof fn legacy_reclen_aligned_covers_and_type_index_safe(name_len: int)
    requires
        name_len >= 0,
    ensures
        legacy_reclen(name_len) % 8 == 0,
        legacy_reclen(name_len) >= 19 + name_len + 1,
        legacy_reclen(name_len) < (19 + name_len + 1) + 8,
        legacy_reclen(name_len) - 1 > 18 + name_len,
        legacy_reclen(name_len) - 1 < legacy_reclen(name_len),
        legacy_reclen(name_len) > 0,
{
    assert(legacy_reclen(name_len) % 8 == 0);
    assert(legacy_reclen(name_len) >= 19 + name_len + 1);
    assert(legacy_reclen(name_len) < (19 + name_len + 1) + 8);
}

/// dirent64 reclen (dirent.rs:38), for contrast: 8-byte aligned; covers
/// header + name + NUL (`19 + name_len + 1`) with overshoot < 8; and the
/// header/name/NUL indices all lie inside the record — the `d_type`
/// index 18, and the NUL terminator index `19 + name_len <
/// reclen` even when the record is exactly full (`reclen ==
/// 19 + name_len + 1` puts the NUL at `reclen - 1`).
pub proof fn dirent64_reclen_aligned_covers_and_layout_inside(name_len: int)
    requires
        name_len >= 0,
    ensures
        dirent64_reclen(name_len) % 8 == 0,
        dirent64_reclen(name_len) >= 19 + name_len + 1,
        dirent64_reclen(name_len) < (19 + name_len + 1) + 8,
        18 < dirent64_reclen(name_len),
        19 + name_len < dirent64_reclen(name_len),
        19 + name_len + 1 <= dirent64_reclen(name_len),
{
    assert(dirent64_reclen(name_len) % 8 == 0);
    assert(dirent64_reclen(name_len) >= 19 + name_len + 1);
    assert(dirent64_reclen(name_len) < (19 + name_len + 1) + 8);
}

// ---------------------------------------------------------------------------
// 3. PCI id match (pci.rs:301-310)
// ---------------------------------------------------------------------------

pub const PCI_ANY_ID: u32 = 0xFFFF_FFFF;

/// Mirror of `struct pci_device_id`'s match-relevant fields
/// (pci.rs:115-122); `driver_data` is omitted (never consulted by the
/// match).
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct PciIdEntry {
    pub vendor: u32,
    pub device: u32,
    pub subvendor: u32,
    pub subclass: u32,
    pub class: u32,
}

/// Single-entry match, mirroring pci.rs:304-310 exactly. `vendor`/
/// `device` are the kernel's `u16` ids promoted to `u32`
/// (`u32::from(vendor)`, :304-305); `class_code` is the device's full
/// class code. Note the asymmetry the kernel encodes: vendor/device use
/// `PCI_ANY_ID` as wildcard, subvendor/subclass accept `PCI_ANY_ID` or
/// `0`, and `class` accepts `0` or a mask the device class must cover.
pub open spec fn pci_id_match(e: PciIdEntry, vendor: u16, device: u16, class_code: u32) -> bool {
    (e.vendor == PCI_ANY_ID || e.vendor == vendor as u32)
        && (e.device == PCI_ANY_ID || e.device == device as u32)
        && (e.subvendor == PCI_ANY_ID || e.subvendor == 0)
        && (e.subclass == PCI_ANY_ID || e.subclass == 0)
        && (e.class == 0 || (class_code & e.class) == e.class)
}

/// Per-entry "considered by the scan" predicate: the kernel breaks out
/// of the table walk on a `vendor == 0` sentinel *before* computing the
/// match (pci.rs:301-303), so a sentinel entry is never considered,
/// whatever the other fields say. Only this per-entry exclusion is
/// modelled; the scan itself (registration order, sentinel position,
/// the `0..64` bound at :296, null id-table/probe skipping, and the
/// probe callback) is not.
pub open spec fn pci_entry_considered_match(
    e: PciIdEntry, vendor: u16, device: u16, class_code: u32,
) -> bool {
    e.vendor != 0 && pci_id_match(e, vendor, device, class_code)
}

/// An entry with concrete (non-ANY) vendor/device and every other field
/// wildcard (`PCI_ANY_ID` or `0` for subvendor/subclass, `0` for class)
/// matches iff both ids equal the device's — for every `class_code`,
/// which is the `class == 0` wildcard (pci.rs:309, left disjunct)
/// exercised on concrete-id entries.
pub proof fn pci_specific_ids_match_iff_equal(
    e: PciIdEntry, vendor: u16, device: u16, class_code: u32,
)
    requires
        e.vendor != PCI_ANY_ID,
        e.device != PCI_ANY_ID,
        e.subvendor == PCI_ANY_ID || e.subvendor == 0,
        e.subclass == PCI_ANY_ID || e.subclass == 0,
        e.class == 0,
    ensures
        pci_id_match(e, vendor, device, class_code)
            <==> (e.vendor == vendor as u32 && e.device == device as u32),
{
    assert(pci_id_match(e, vendor, device, class_code)
        == ((e.vendor == PCI_ANY_ID || e.vendor == vendor as u32)
            && (e.device == PCI_ANY_ID || e.device == device as u32)
            && (e.subvendor == PCI_ANY_ID || e.subvendor == 0)
            && (e.subclass == PCI_ANY_ID || e.subclass == 0)
            && (e.class == 0 || (class_code & e.class) == e.class)));
}

/// An all-wildcard entry (`PCI_ANY_ID` vendor/device/subvendor/subclass,
/// `class == 0`) matches any device, whatever its ids or class code; it
/// is also considered (its vendor `PCI_ANY_ID != 0`, so it is not the
/// sentinel). Conversely, a sentinel entry (`vendor == 0`) is never
/// considered by the scan (pci.rs:301-303), whatever the other fields
/// or the device parameters.
pub proof fn pci_all_any_matches_and_sentinel_excluded(
    e: PciIdEntry, vendor: u16, device: u16, class_code: u32,
)
    ensures
        pci_id_match(
            PciIdEntry { vendor: PCI_ANY_ID, device: PCI_ANY_ID, subvendor: PCI_ANY_ID, subclass: PCI_ANY_ID, class: 0 },
            vendor, device, class_code),
        pci_entry_considered_match(
            PciIdEntry { vendor: PCI_ANY_ID, device: PCI_ANY_ID, subvendor: PCI_ANY_ID, subclass: PCI_ANY_ID, class: 0 },
            vendor, device, class_code),
        (e.vendor == 0) ==> !pci_entry_considered_match(e, vendor, device, class_code),
{
    assert(PCI_ANY_ID != 0);
    assert(pci_id_match(
        PciIdEntry { vendor: PCI_ANY_ID, device: PCI_ANY_ID, subvendor: PCI_ANY_ID, subclass: PCI_ANY_ID, class: 0 },
        vendor, device, class_code));
    assert(pci_entry_considered_match(
        PciIdEntry { vendor: PCI_ANY_ID, device: PCI_ANY_ID, subvendor: PCI_ANY_ID, subclass: PCI_ANY_ID, class: 0 },
        vendor, device, class_code)
        == (PCI_ANY_ID != 0 && pci_id_match(
            PciIdEntry { vendor: PCI_ANY_ID, device: PCI_ANY_ID, subvendor: PCI_ANY_ID, subclass: PCI_ANY_ID, class: 0 },
            vendor, device, class_code)));
    assert(pci_entry_considered_match(e, vendor, device, class_code)
        == (e.vendor != 0 && pci_id_match(e, vendor, device, class_code)));
}

/// A match with a nonzero entry class requires the device class code to
/// cover the entry's class mask: `(class_code & entry.class) ==
/// entry.class` (pci.rs:309). The same match also certifies the
/// subvendor/subclass fields were each `PCI_ANY_ID` or `0` (:306-308).
pub proof fn pci_match_implies_class_mask_and_wildcard_fields(
    e: PciIdEntry, vendor: u16, device: u16, class_code: u32,
)
    requires
        e.class != 0,
        pci_id_match(e, vendor, device, class_code),
    ensures
        (class_code & e.class) == e.class,
        e.subvendor == PCI_ANY_ID || e.subvendor == 0,
        e.subclass == PCI_ANY_ID || e.subclass == 0,
{
    assert(pci_id_match(e, vendor, device, class_code)
        == ((e.vendor == PCI_ANY_ID || e.vendor == vendor as u32)
            && (e.device == PCI_ANY_ID || e.device == device as u32)
            && (e.subvendor == PCI_ANY_ID || e.subvendor == 0)
            && (e.subclass == PCI_ANY_ID || e.subclass == 0)
            && (e.class == 0 || (class_code & e.class) == e.class)));
}

// ---------------------------------------------------------------------------
// 4. C1 pilot: the REAL dirent.rs, included and specified
// ---------------------------------------------------------------------------
//
// Audit C1: the models above are unlinked hand-copies. This section links
// the dirent half to the actual source: the real `crates/kernel/src/fs/
// dirent.rs` is included here (no function under proof is redefined in this
// module) and functional specifications are attached to the real function
// paths. The attached specs are then bridged to the models above, and the
// specifications are validated against the real code at run time by
// `artifacts/verus-link/dirent_host_model.rs`.
//
// Trust boundary (stated, not hidden): `assume_specification` makes the two
// attached specs assumptions. Everything else in the chain is checked: the
// signature match against the real functions (compile time), the bridge to
// the models, the model theorems, and the runtime differential harness.

/// The real kernel source file, included verbatim as an external Verus
/// module. Its bodies are compiled by rustc as usual; the two functions
/// below get their specifications attached at their real paths.
#[verifier::external]
#[path = "../../../crates/kernel/src/fs/dirent.rs"]
mod dirent;

/// Independent functional spec of `pack_dirent64`'s return value
/// (dirent.rs:36-51): `0` when the record does not fit in the buffer,
/// otherwise the 8-aligned record length covering the 19-byte header, the
/// name bytes and the NUL terminator.
///
/// `name_len` is the UTF-8 **byte** length (`encode_utf8(name@).len()` in
/// the attached specs below), matching `name.len()` at dirent.rs:36.
pub open spec fn packed_dirent64_len(name_len: int, buf_len: int) -> int {
    let needed = 19 + name_len + 1;
    let reclen = ((needed + 7) / 8) * 8;
    if reclen > buf_len { 0 } else { reclen }
}

/// Independent functional spec of `pack_dirent`'s return value
/// (dirent.rs:67-79): `0` when the record does not fit, otherwise the
/// 8-aligned record length covering the 18-byte header, the name bytes,
/// the NUL terminator and the trailing `d_type` byte.
pub open spec fn packed_dirent_len(name_len: int, buf_len: int) -> int {
    let needed = 18 + name_len + 1;
    let reclen = ((needed + 1 + 7) / 8) * 8;
    if reclen > buf_len { 0 } else { reclen }
}

/// Functional specification attached to the REAL `dirent::pack_dirent64`.
pub assume_specification[ dirent::pack_dirent64 ](
    buf: &mut [u8], d_ino: u64, d_off: i64, d_type: u8, name: &str,
) -> (r: usize)
    ensures
        r as int == packed_dirent64_len(
            encode_utf8(name@).len() as int, old(buf)@.len() as int),
;

/// Functional specification attached to the REAL `dirent::pack_dirent`.
pub assume_specification[ dirent::pack_dirent ](
    buf: &mut [u8], d_ino: u64, d_off: i64, d_type: u8, name: &str,
) -> (r: usize)
    ensures
        r as int == packed_dirent_len(
            encode_utf8(name@).len() as int, old(buf)@.len() as int),
;

/// The two attached specs agree with the models of section 2 whenever a
/// record is produced, and are `0` exactly when the model's record does not
/// fit. This is the model <-> real-function-spec bridge.
pub proof fn packed_dirent64_len_matches_model(name_len: int, buf_len: int)
    requires
        0 <= name_len,
    ensures
        packed_dirent64_len(name_len, buf_len)
            == if dirent64_reclen(name_len) > buf_len { 0 } else { dirent64_reclen(name_len) },
        packed_dirent_len(name_len, buf_len)
            == if legacy_reclen(name_len) > buf_len { 0 } else { legacy_reclen(name_len) },
{
}

/// Property transfer for `pack_dirent64`: when the record fits, its length
/// is 8-aligned, covers header + name + NUL with overshoot < 8, and the
/// `d_type`/NUL indices lie inside the record.
pub proof fn packed_dirent64_len_properties(name_len: int, buf_len: int)
    requires
        0 <= name_len,
        dirent64_reclen(name_len) <= buf_len,
    ensures
        packed_dirent64_len(name_len, buf_len) % 8 == 0,
        packed_dirent64_len(name_len, buf_len) >= 19 + name_len + 1,
        packed_dirent64_len(name_len, buf_len) < (19 + name_len + 1) + 8,
        18 < packed_dirent64_len(name_len, buf_len),
        19 + name_len < packed_dirent64_len(name_len, buf_len),
{
    dirent64_reclen_aligned_covers_and_layout_inside(name_len);
    packed_dirent64_len_matches_model(name_len, buf_len);
}

/// Property transfer for `pack_dirent`: when the record fits, its length is
/// 8-aligned, covers header + name + NUL + type byte with overshoot < 8, and
/// the type-byte index `len - 1` lies strictly past the NUL index
/// `18 + name_len`.
pub proof fn packed_dirent_len_properties(name_len: int, buf_len: int)
    requires
        0 <= name_len,
        legacy_reclen(name_len) <= buf_len,
    ensures
        packed_dirent_len(name_len, buf_len) % 8 == 0,
        packed_dirent_len(name_len, buf_len) >= 19 + name_len + 1,
        packed_dirent_len(name_len, buf_len) < (19 + name_len + 1) + 8,
        packed_dirent_len(name_len, buf_len) - 1 > 18 + name_len,
        packed_dirent_len(name_len, buf_len) > 0,
{
    legacy_reclen_aligned_covers_and_type_index_safe(name_len);
    packed_dirent64_len_matches_model(name_len, buf_len);
}

/// Executable bridge: with a buffer large enough for the real record, the
/// REAL `pack_dirent64` returns exactly the model's `dirent64_reclen`.
fn pack_dirent64_returns_modeled_len(buf: &mut [u8], name: &str)
    requires
        buf@.len() >= dirent64_reclen(encode_utf8(name@).len() as int),
{
    proof {
        let name_len = encode_utf8(name@).len() as int;
        let buf_len = buf@.len() as int;
        dirent64_reclen_aligned_covers_and_layout_inside(name_len);
        packed_dirent64_len_properties(name_len, buf_len);
        packed_dirent64_len_matches_model(name_len, buf_len);
    }
    let r = dirent::pack_dirent64(buf, 1, 2, 3, name);
    assert(r as int == dirent64_reclen(encode_utf8(name@).len() as int));
}

/// Executable bridge: with a buffer large enough for the real record, the
/// REAL `pack_dirent` returns exactly the model's `legacy_reclen`.
fn pack_dirent_returns_modeled_len(buf: &mut [u8], name: &str)
    requires
        buf@.len() >= legacy_reclen(encode_utf8(name@).len() as int),
{
    proof {
        let name_len = encode_utf8(name@).len() as int;
        let buf_len = buf@.len() as int;
        legacy_reclen_aligned_covers_and_type_index_safe(name_len);
        packed_dirent_len_properties(name_len, buf_len);
        packed_dirent64_len_matches_model(name_len, buf_len);
    }
    let r = dirent::pack_dirent(buf, 1, 2, 3, name);
    assert(r as int == legacy_reclen(encode_utf8(name@).len() as int));
}

fn main() {
    // Entry point for Verus verification
}

} // verus!
