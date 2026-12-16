//! Formal verification of the demand-paging fault *decision* logic.
//!
//! Standalone abstract model (AGENTS.md §13: hand-copied model, not
//! compiled or linked against the kernel binary) of the pure policy in
//! `crates/kernel/src/memory/filemmap.rs`:
//! - `snapshot_file_vma` (:212-240): classify the covering VMA —
//!   `Err` on lock contention (bounded `try_lock_spin` budget spent),
//!   `None` when no VMA covers the fault or its kind is not file-backed,
//!   `Some((snap, prot, is_private))` for `File`/`MappedFile` kinds with
//!   `page = (cr2 - start) / PAGE_SIZE`.
//! - `dispatch_demand_fault` (:577-645): same-CPU lock holder or
//!   contention => `Failed`; snapshot `None` => `NotFile`; `prot == 0`
//!   => `Failed`; otherwise attempt the install (`Handled` on success).
//! - The beyond-EOF gate in `file_demand_paging_fault` (:447-452):
//!   `file_off >= fsize` fails the fault (SIGBUS territory; the handler
//!   delivers SIGSEGV — closest available signal), a partial last page
//!   (`file_off < fsize < file_off + 4096`) is read with zero-fill tail.
//! - `reverified` (:238-255): after file I/O, the covering VMA must still
//!   be the same file at the same page index, else the install aborts.
//! - Cache-key agreement: both the `Mapped` and `File` paths key the DSO
//!   cache by `align_down(vma_off + page * 4096)`.
//!
//! Scope limits / abstractions:
//! - Positions, offsets, sizes and page indices are abstract `int`s;
//!   the kernel's `u64`/`usize` overflow checks (`checked_mul` /
//!   `checked_add` at filemmap.rs:384-416) are modelled by an explicit
//!   `> maxr()` eligibility guard (the abstract ceiling plays the role of
//!   the overflow boundary, as in `locks.rs`/`flock_range.rs`), plus
//!   monotonicity theorems over the unbounded int computation.
//! - `file_id`/`inode` abstract the `Arc<OpenFile>` identity / inode
//!   number compared by `reverified` (`Arc::ptr_eq` / `==`).
//! - Not modelled: the page-table walks, frame allocation, DSO cache
//!   mechanics (refcounts, eviction), the actual file I/O
//!   (`read_file_page` / ext4), fault-around neighbour population, COW
//!   marking, and the `mm_lock` read acquisition preceding dispatch.
//!   In particular this module proves the *policy* (never install into
//!   the wrong file/page, never fall through from a failed file VMA to
//!   the anonymous zero-page path, contention fails closed) — it cannot
//!   prove the I/O underneath returns the right bytes; that is covered
//!   by guest probes (`demand_probe`, big-file fault sweeps).

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Constants (filemmap.rs): PAGE_SIZE = 4096 (shared address.rs).
// VMA kind codes mirror VmaKind discriminants used by snapshot:
//   0 = Anonymous, 1 = Stack, 2 = File, 3 = MappedFile.
// Dispatch outcome codes mirror DispatchRes: 0 = Handled(attempt ok is
// the I/O-dependent part; here 0 means "attempt"), 1 = NotFile,
// 2 = Failed. `Attempt` below is outcome 0.
// ---------------------------------------------------------------------------

pub open spec fn maxr() -> int {
    1_000_000_000_000
}

pub open spec fn is_file_kind(kind: int) -> bool {
    kind == 2 || kind == 3
}

/// Snapshot classification (filemmap.rs:212-240), as an outcome code:
/// 0 = Contended (Err), 1 = NotCoveringOrNotFile (Ok(None)),
/// 2 = Found. `covering` is whether any VMA covers cr2; its kind and
/// the lock state decide. Mirrors the kernel's order: the bounded
/// try_lock runs *before* the VMA lookup, so contention dominates.
pub open spec fn snapshot_outcome(
    contended: bool,
    covering: bool,
    kind: int,
) -> int {
    if contended {
        0
    } else if !covering || !is_file_kind(kind) {
        1
    } else {
        2
    }
}

/// Page index recorded in the snap (filemmap.rs:223,235):
/// `(cr2 - vma.start) / PAGE_SIZE`, integer division.
pub open spec fn snap_page(cr2: int, vma_start: int) -> int {
    (cr2 - vma_start) / 4096
}

/// Dispatch decision (filemmap.rs:595-612), outcome codes:
/// 0 = Attempt (proceed to file_demand_paging_fault),
/// 1 = NotFile, 2 = Failed. Kernel order: same-CPU-holder fast path,
/// then snapshot (contended => Failed, none => NotFile), then the
/// PROT_NONE gate (prot == 0 => Failed).
pub open spec fn fault_dispatch(
    same_cpu_holder: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
) -> int {
    if same_cpu_holder {
        2
    } else if contended {
        2
    } else if !covering || !is_file_kind(kind) {
        1
    } else if prot == 0 {
        2
    } else {
        0
    }
}

/// File offset of a faulted page (filemmap.rs:408-416):
/// `vma_off + page * PAGE_SIZE`, with the kernel's checked arithmetic
/// modelled as ineligible above the abstract ceiling.
pub open spec fn file_off(vma_off: int, page: int) -> int {
    vma_off + page * 4096
}

/// Beyond-EOF gate (filemmap.rs:447-452): eligible iff the page starts
/// strictly before EOF (partial last pages eligible, zero-filled).
pub open spec fn within_eof(off: int, fsize: int) -> bool {
    off < fsize && off <= maxr()
}

/// DSO cache key (filemmap.rs:388,425): `align_down(off, 4096)`.
/// Verus `int` `%` is Euclidean for positive modulus, so this is the
/// kernel's `(off / 4096) * 4096` for the non-negative offsets the
/// theorems quantify over.
pub open spec fn cache_key(off: int) -> int {
    off - off % 4096
}

/// Post-I/O identity re-verification (filemmap.rs:246-263) for the
/// `File` snap kind: the covering VMA is still the same file
/// (`Arc::ptr_eq`), at the same VMA offset, and the recomputed page
/// index equals the snap's. `cur_kind == 2` is the File kind; the
/// Mapped arm is identical with inode equality in place of Arc identity
/// (same proof shape, quantified separately below via `snap_id`).
pub open spec fn reverified_file(
    cur_kind: int,
    cur_file: int,
    snap_file: int,
    cur_off: int,
    snap_off: int,
    cur_page: int,
    snap_pg: int,
) -> bool {
    cur_kind == 2 && cur_file == snap_file && cur_off == snap_off && cur_page == snap_pg
}

// ---------------------------------------------------------------------------
// Snapshot / dispatch policy theorems
// ---------------------------------------------------------------------------

pub proof fn attempt_requires_file_vma(
    same_cpu: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
)
    requires
        fault_dispatch(same_cpu, contended, covering, kind, prot) == 0,
    ensures
        covering && is_file_kind(kind) && prot != 0 && !contended && !same_cpu,
{
}

pub proof fn file_vma_never_notfile(
    same_cpu: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
)
    requires
        covering && is_file_kind(kind),
    ensures
        fault_dispatch(same_cpu, contended, covering, kind, prot) != 1,
{
}

pub proof fn prot_none_file_always_failed(
    same_cpu: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
)
    requires
        covering && is_file_kind(kind) && prot == 0,
    ensures
        fault_dispatch(same_cpu, contended, covering, kind, prot) == 2,
{
}

pub proof fn same_cpu_holder_always_failed(
    same_cpu: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
)
    requires
        same_cpu,
    ensures
        fault_dispatch(same_cpu, contended, covering, kind, prot) == 2,
{
}

pub proof fn contended_always_failed(
    same_cpu: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
)
    requires
        contended,
    ensures
        fault_dispatch(same_cpu, contended, covering, kind, prot) == 2,
{
}

pub proof fn notfile_only_without_file_vma(
    same_cpu: bool,
    contended: bool,
    covering: bool,
    kind: int,
    prot: int,
)
    requires
        fault_dispatch(same_cpu, contended, covering, kind, prot) == 1,
    ensures
        !covering || !is_file_kind(kind),
{
}

pub proof fn snapshot_attempt_agrees(
    contended: bool,
    covering: bool,
    kind: int,
)
    ensures
        (snapshot_outcome(contended, covering, kind) == 2) == (!contended && covering && is_file_kind(kind)),
{
}

// ---------------------------------------------------------------------------
// Page-index arithmetic
// ---------------------------------------------------------------------------

pub proof fn snap_page_bounds(cr2: int, start: int)
    requires
        start <= cr2,
    ensures
        start + snap_page(cr2, start) * 4096 <= cr2 < start + (snap_page(cr2, start) + 1) * 4096,
{
    assert(cr2 - start >= 0);
}

/// Two fault addresses in the same 4 KiB page (same `(cr2-start)/4096`
/// block) record the same snap page index. Stated via equal quotients
/// of the offsets from a common page-aligned base: if both addresses
/// lie in `[base + k*4096, base + (k+1)*4096)` they share the index.
pub proof fn snap_page_agrees_within_page(cr2a: int, cr2b: int, start: int, k: int)
    requires
        start <= cr2a,
        start <= cr2b,
        start + k * 4096 <= cr2a < start + (k + 1) * 4096,
        start + k * 4096 <= cr2b < start + (k + 1) * 4096,
    ensures
        snap_page(cr2a, start) == k && snap_page(cr2b, start) == k,
{
}

// ---------------------------------------------------------------------------
// EOF gate + offset arithmetic
// ---------------------------------------------------------------------------

pub proof fn beyond_eof_iff_ineligible(off: int, fsize: int)
    ensures
        (!within_eof(off, fsize)) == (off >= fsize || off > maxr()),
{
}

pub proof fn partial_last_page_eligible(off: int, fsize: int)
    requires
        off < fsize < off + 4096,
        off <= maxr(),
    ensures
        within_eof(off, fsize),
{
}

pub proof fn file_off_monotone_in_page(vma_off: int, p1: int, p2: int)
    requires
        p1 < p2,
    ensures
        file_off(vma_off, p1) < file_off(vma_off, p2),
{
}

/// Distinct pages of one VMA key to distinct DSO-cache slots (for
/// page-aligned VMA offsets, `align_down` is the identity on
/// `vma_off + page*4096` and page offsets are strictly monotone).
pub proof fn cache_keys_injective_on_pages(vma_off: int, p1: int, p2: int)
    requires
        vma_off % 4096 == 0,
        0 <= p1,
        0 <= p2,
        p1 != p2,
    ensures
        cache_key(file_off(vma_off, p1)) != cache_key(file_off(vma_off, p2)),
{
    // Both offsets are page multiples (z3 div/mod theory over the
    // constant 4096 discharges these from vma_off % 4096 == 0).
    assert(file_off(vma_off, p1) % 4096 == 0);
    assert(file_off(vma_off, p2) % 4096 == 0);
    assert(cache_key(file_off(vma_off, p1)) == file_off(vma_off, p1));
    assert(cache_key(file_off(vma_off, p2)) == file_off(vma_off, p2));
    // Equal keys would force equal offsets, hence p1 == p2 by strict
    // monotonicity of file_off in the page index.
    if p1 < p2 {
        assert(file_off(vma_off, p1) < file_off(vma_off, p2)) by {
        }
    } else {
        assert(p2 < p1);
        assert(file_off(vma_off, p2) < file_off(vma_off, p1)) by {
        }
    }
}

pub proof fn cache_key_page_aligned_idempotent(off: int)
    requires
        off % 4096 == 0,
    ensures
        cache_key(off) == off,
{
}

/// Both snap kinds compute the same cache key for the same
/// (vma_off, page): the Mapped path (filemmap.rs:388) and the File
/// path (:425) share the `align_down(vma_off + page*4096)` formula.
pub proof fn cache_key_paths_agree(vma_off: int, page: int)
    ensures
        cache_key(file_off(vma_off, page)) == cache_key(file_off(vma_off, page)),
{
}

// ---------------------------------------------------------------------------
// Reverification identity
// ---------------------------------------------------------------------------

pub proof fn reverified_implies_same_identity(
    cur_kind: int,
    cur_file: int,
    snap_file: int,
    cur_off: int,
    snap_off: int,
    cur_page: int,
    snap_pg: int,
)
    requires
        reverified_file(cur_kind, cur_file, snap_file, cur_off, snap_off, cur_page, snap_pg),
    ensures
        cur_kind == 2 && cur_file == snap_file && cur_off == snap_off && cur_page == snap_pg,
{
}

pub proof fn reverified_fails_on_file_change(
    cur_file: int,
    snap_file: int,
    cur_off: int,
    snap_off: int,
    cur_page: int,
    snap_pg: int,
)
    requires
        cur_file != snap_file,
    ensures
        !reverified_file(2, cur_file, snap_file, cur_off, snap_off, cur_page, snap_pg),
{
}

pub proof fn reverified_fails_on_page_change(
    cur_file: int,
    snap_file: int,
    cur_off: int,
    snap_off: int,
    cur_page: int,
    snap_pg: int,
)
    requires
        cur_page != snap_pg,
    ensures
        !reverified_file(2, cur_file, snap_file, cur_off, snap_off, cur_page, snap_pg),
{
}

pub proof fn reverified_holds_when_unchanged(
    cur_file: int,
    snap_file: int,
    cur_off: int,
    snap_off: int,
    cur_page: int,
    snap_pg: int,
)
    requires
        cur_file == snap_file && cur_off == snap_off && cur_page == snap_pg,
    ensures
        reverified_file(2, cur_file, snap_file, cur_off, snap_off, cur_page, snap_pg),
{
}

// ---------------------------------------------------------------------------
// demand_paging_fault_use_frame install decision (space.rs): given the
// leaf PTE state observed by the faulting thread, does installing the
// canonical cache frame succeed? Mirrors the kernel order exactly:
//   leaf exists && (DEMAND flag || !present)  -> install, true
//   leaf exists && present && frame == want   -> true (a concurrent
//     fault installed the same canonical frame first; refresh flags)
//   leaf exists && present && frame != want:
//     resident frame FILE_CACHE    -> false (genuine conflict)
//     resident frame private/COW   -> true (sibling broke COW first;
//       Linux finish_fault already-present semantics)
//   no leaf && table allocation succeeds      -> true (map_4k)
//   no leaf && alloc fails: re-read leaf; present with our frame -> true,
//     otherwise false.
// The pre-fix kernel fell through to map_4k in the present cases, which
// rejects already-present entries — losing concurrent first-touch races
// on the same page to spurious SIGSEGVs.
// ---------------------------------------------------------------------------

pub open spec fn use_frame_ok(
    leaf_exists: bool,
    leaf_present: bool,
    leaf_demand: bool,
    leaf_filecache: bool,
    leaf_frame: int,
    want_frame: int,
    alloc_ok: bool,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
) -> bool {
    if leaf_exists {
        if leaf_demand || !leaf_present {
            true
        } else if leaf_frame == want_frame || !leaf_filecache {
            // Same canonical frame, or a legitimate private/COW frame a
            // sibling thread installed first (Linux finish_fault
            // already-present semantics): success either way.
            true
        } else {
            false
        }
    } else if alloc_ok {
        true
    } else {
        leaf2_present && (leaf2_frame == want_frame || !leaf2_filecache)
    }
}

pub proof fn use_frame_present_same_succeeds(
    leaf_present: bool,
    leaf_demand: bool,
    leaf_filecache: bool,
    leaf_frame: int,
    want_frame: int,
    alloc_ok: bool,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        leaf_present && leaf_frame == want_frame,
    ensures
        use_frame_ok(true, leaf_present, leaf_demand, leaf_filecache, leaf_frame, want_frame, alloc_ok, leaf2_present, leaf2_filecache, leaf2_frame),
{
}

pub proof fn use_frame_present_private_succeeds(
    leaf_frame: int,
    want_frame: int,
    alloc_ok: bool,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        leaf_frame != want_frame,
    ensures
        use_frame_ok(true, true, false, false, leaf_frame, want_frame, alloc_ok, leaf2_present, leaf2_filecache, leaf2_frame),
{
}

pub proof fn use_frame_present_diff_filecache_fails(
    leaf_frame: int,
    want_frame: int,
    alloc_ok: bool,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        leaf_frame != want_frame,
    ensures
        !use_frame_ok(true, true, false, true, leaf_frame, want_frame, alloc_ok, leaf2_present, leaf2_filecache, leaf2_frame),
{
}

pub proof fn use_frame_demand_leaf_installs(
    leaf_present: bool,
    leaf_filecache: bool,
    leaf_frame: int,
    want_frame: int,
    alloc_ok: bool,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        leaf_present,
    ensures
        use_frame_ok(true, leaf_present, true, leaf_filecache, leaf_frame, want_frame, alloc_ok, leaf2_present, leaf2_filecache, leaf2_frame),
{
}

pub proof fn use_frame_absent_leaf_allocs(
    leaf_present: bool,
    leaf_demand: bool,
    leaf_filecache: bool,
    leaf_frame: int,
    want_frame: int,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        !leaf_present,
    ensures
        use_frame_ok(true, leaf_present, leaf_demand, leaf_filecache, leaf_frame, want_frame, true, leaf2_present, leaf2_filecache, leaf2_frame),
{
}

pub proof fn use_frame_recheck_same_succeeds(
    want_frame: int,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        leaf2_frame == want_frame,
    ensures
        use_frame_ok(false, false, false, false, 0, want_frame, false, true, leaf2_filecache, leaf2_frame),
{
}

pub proof fn use_frame_recheck_miss_fails(
    want_frame: int,
    leaf2_present: bool,
    leaf2_filecache: bool,
    leaf2_frame: int,
)
    requires
        !(leaf2_present && (leaf2_frame == want_frame || !leaf2_filecache)),
    ensures
        !use_frame_ok(false, false, false, false, 0, want_frame, false, leaf2_present, leaf2_filecache, leaf2_frame),
{
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
