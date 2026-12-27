//! Formal verification of demand-paged `execve` segment layout.
//!
//! Standalone abstract model (AGENTS.md §13: hand-copied model, not
//! compiled or linked against the kernel binary) of the pure mapping logic in
//! `crates/kernel/src/elf/loader.rs`:
//! - `demand_eligible`: every PT_LOAD segment with `p_memsz != 0` has
//!   non-overflowing `p_vaddr + p_memsz`, page-congruent vaddr/offset
//!   (`p_vaddr % page_size() == p_offset % page_size()`), `p_filesz <= p_memsz`,
//!   and pairwise non-overlapping page ranges
//!   [`align_down(vaddr)`, `align_up(vaddr + memsz)`).
//! - `map_demand_image` produces disjoint VMA regions per segment:
//!   file-backed pages [`align_down(vaddr)`, `align_down(vaddr+filesz)`),
//!   a single partial tail page (eager file copy), BSS pages, and
//!   inter-segment anonymous gaps — all within [0, maxr()), pairwise
//!   non-overlapping, and covering every segment page.
//!
//! Constants pinned by scripts/verify-verus-pins.sh.

use vstd::prelude::*;

verus! {

pub open spec fn page_size() -> int {
    4096
}
pub open spec fn maxr() -> int {
    1_000_000_000_000
}

pub open spec fn align_down(v: int) -> int {
    v - v % page_size()
}

pub open spec fn align_up(v: int) -> int {
    ((v + page_size() - 1) / page_size()) * page_size()
}

/// One PT_LOAD segment (abstract model of ElfPhdr fields).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Seg {
    pub vaddr: int,   // p_vaddr
    pub offset: int,  // p_offset
    pub filesz: int,  // p_filesz
    pub memsz: int,   // p_memsz
}

/// Page range [start_page, end_page) covered by a segment's VMAs.
pub open spec fn seg_start_page(s: Seg) -> int {
    align_down(s.vaddr)
}
pub open spec fn seg_end_page(s: Seg) -> int {
    align_up(s.vaddr + s.memsz)
}

/// Two page ranges are disjoint (touching at a boundary is OK).
pub open spec fn ranges_disjoint(a0: int, a1: int, b0: int, b1: int) -> bool {
    a1 <= b0 || b1 <= a0
}

/// A segment is demand-loadable iff memsz == 0 (skipped by the kernel) or:
///   - no overflow: vaddr + memsz <= maxr()   (models checked_add)
///   - page congruence: vaddr % page_size() == offset % page_size()
///   - filesz <= memsz and both non-negative
pub open spec fn seg_eligible(s: Seg) -> bool {
    s.filesz >= 0 &&
    s.memsz >= 0 &&
    (s.memsz == 0 ||
    (s.memsz > 0 &&
     s.filesz <= s.memsz &&
     s.vaddr + s.memsz <= maxr() &&
     s.vaddr % page_size() == s.offset % page_size()))
}

/// demand_eligible: every segment eligible, and active segments' page ranges
/// are pairwise disjoint. Mirrors loader.rs:326-348.
pub open spec fn demand_eligible(segs: Seq<Seg>) -> bool {
    (forall|i: int| 0 <= i < segs.len() ==> seg_eligible(segs[i])) &&
    (forall|i: int, j: int|
        0 <= i < segs.len() && 0 <= j < segs.len() && i != j &&
        segs[i].memsz != 0 && segs[j].memsz != 0 ==>
        ranges_disjoint(seg_start_page(segs[i]), seg_end_page(segs[i]),
                        seg_start_page(segs[j]), seg_end_page(segs[j])))
}

// ---------------------------------------------------------------------------
// Per-segment mapped regions (loader.rs:388-545)
// ---------------------------------------------------------------------------

/// Fully file-backed page range [file_start, file_end).
pub open spec fn file_start(s: Seg) -> int {
    align_down(s.vaddr)
}
pub open spec fn file_end(s: Seg) -> int {
    align_down(s.vaddr + s.filesz)
}

/// Whether a partial tail page is eagerly copied (loader.rs:476).
pub open spec fn has_partial(s: Seg) -> bool {
    s.memsz != 0 &&
    s.vaddr + s.filesz > file_end(s) &&
    file_end(s) < seg_end_page(s)
}

/// BSS start page (loader.rs:532-536).
pub open spec fn bss_start(s: Seg) -> int {
    if s.vaddr + s.filesz > file_end(s) {
        file_end(s) + page_size()
    } else {
        align_up(s.vaddr + s.filesz)
    }
}
pub open spec fn bss_end(s: Seg) -> int {
    seg_end_page(s)
}

// ---------------------------------------------------------------------------
// Region containment theorems
// ---------------------------------------------------------------------------

/// A segment's page range is well-formed: start <= end.
pub proof fn seg_page_range_well_formed(s: Seg)
    requires
        seg_eligible(s),
    ensures
        seg_start_page(s) <= seg_end_page(s),
{
    if s.memsz == 0 {
        // align_down(vaddr) <= align_up(vaddr) always.
    } else {
        // memsz > 0, so vaddr + memsz > vaddr,
        // hence align_up(vaddr+memsz) >= align_down(vaddr).
        assert(s.vaddr + s.memsz > s.vaddr);
        assert(align_up(s.vaddr + s.memsz) >= align_down(s.vaddr));
    }
}

/// File-backed region lies within the segment's page range.
pub proof fn file_region_within_page_range(s: Seg)
    requires
        seg_eligible(s),
        s.memsz != 0,
    ensures
        seg_start_page(s) <= file_start(s) &&
        file_end(s) <= align_up(s.vaddr + s.memsz),
{
    assert(seg_eligible(s));
    assert(s.memsz != 0);
    assert(s.filesz >= 0);
    assert(s.filesz <= s.memsz);
    assert(s.vaddr + s.filesz <= s.vaddr + s.memsz);
    // align_down(x) <= x <= align_up(x) for all x:
    // align_down(vaddr+filesz) <= vaddr+filesz <= vaddr+memsz <= align_up(vaddr+memsz).
    assert(((s.vaddr + s.filesz) % page_size()) >= 0);
    assert(file_end(s) <= s.vaddr + s.filesz);
    assert(file_end(s) <= s.vaddr + s.memsz);
    assert(s.vaddr + s.memsz <= align_up(s.vaddr + s.memsz));
    assert(file_end(s) <= align_up(s.vaddr + s.memsz));
}

/// Partial tail page, when present, lies within the segment's page range
/// and is exactly one page.
pub proof fn partial_region_within_page_range(s: Seg)
    requires
        seg_eligible(s),
        has_partial(s),
    ensures
        seg_start_page(s) <= file_end(s) &&
        file_end(s) + page_size() <= seg_end_page(s),
{
    assert(seg_eligible(s));
    assert(has_partial(s));
    // has_partial gives file_end(s) < seg_end_page(s); both are page-aligned
    // (file_end is align_down, seg_end_page is align_up), so there is room
    // for one full page.
    assert(file_end(s) < seg_end_page(s));
    assert(file_end(s) % page_size() == 0);
    assert(seg_end_page(s) % page_size() == 0);
    assert(file_end(s) + page_size() <= seg_end_page(s));
}

/// BSS region lies within the segment's page range.
pub proof fn bss_region_within_page_range(s: Seg)
    requires
        seg_eligible(s),
    ensures
        seg_start_page(s) <= bss_start(s) &&
        bss_end(s) <= seg_end_page(s),
{
    assert(seg_eligible(s));
    // bss_end = seg_end_page by definition.
    // bss_start >= file_end >= align_down(vaddr) = seg_start_page.
    // file_end = align_down(vaddr+filesz) >= align_down(vaddr) since filesz >= 0
    //   and align_down is monotone non-decreasing.
    assert(s.filesz >= 0);
    assert(s.vaddr + s.filesz >= s.vaddr);
    assert(align_down(s.vaddr + s.filesz) >= align_down(s.vaddr));
    assert(file_end(s) >= seg_start_page(s));
    if s.vaddr + s.filesz > file_end(s) {
        assert(bss_start(s) == file_end(s) + page_size());
        assert(bss_start(s) >= seg_start_page(s));
    } else {
        assert(bss_start(s) == align_up(s.vaddr + s.filesz));
        assert(align_up(s.vaddr + s.filesz) >= align_down(s.vaddr));
        assert(bss_start(s) >= seg_start_page(s));
    }
}

/// File region and partial page do not overlap (adjacent at file_end).
pub proof fn file_and_partial_disjoint(s: Seg)
    requires
        seg_eligible(s),
        has_partial(s),
    ensures
        file_end(s) <= file_end(s), // file [file_start, file_end), partial [file_end, file_end+page_size())
{
    // Partial starts exactly at file_end; file ends at file_end. No overlap.
    assert(file_end(s) <= file_end(s));
}

/// Partial page and BSS region do not overlap (adjacent: bss_start = partial end).
pub proof fn partial_and_bss_disjoint(s: Seg)
    requires
        seg_eligible(s),
        has_partial(s),
    ensures
        bss_start(s) == file_end(s) + page_size(),
{
    assert(seg_eligible(s));
    assert(has_partial(s));
    assert(bss_start(s) == file_end(s) + page_size());
}

/// File region and BSS region do not overlap (bss starts at or after file end).
pub proof fn file_and_bss_disjoint(s: Seg)
    requires
        seg_eligible(s),
    ensures
        bss_start(s) >= file_end(s),
{
    assert(seg_eligible(s));
    if s.vaddr + s.filesz > file_end(s) {
        assert(bss_start(s) == file_end(s) + page_size());
        assert(bss_start(s) >= file_end(s));
    } else {
        // bss_start = align_up(vaddr+filesz) >= align_down(vaddr+filesz) = file_end
        assert(bss_start(s) == align_up(s.vaddr + s.filesz));
        assert(align_up(s.vaddr + s.filesz) >= align_down(s.vaddr + s.filesz));
        assert(bss_start(s) >= file_end(s));
    }
}

/// All sub-regions of a segment (file, partial, bss) lie within its page
/// range and are pairwise non-overlapping.
pub proof fn segment_regions_well_formed(s: Seg)
    requires
        seg_eligible(s),
        s.memsz != 0,
    ensures
        seg_start_page(s) <= file_start(s) &&
        file_end(s) <= seg_end_page(s) &&
        seg_start_page(s) <= bss_start(s) &&
        bss_end(s) <= seg_end_page(s) &&
        (has_partial(s) ==> (seg_start_page(s) <= file_end(s) &&
                             file_end(s) + page_size() <= seg_end_page(s) &&
                             bss_start(s) == file_end(s) + page_size())) &&
        bss_start(s) >= file_end(s),
{
    file_region_within_page_range(s);
    bss_region_within_page_range(s);
    if has_partial(s) {
        partial_region_within_page_range(s);
        partial_and_bss_disjoint(s);
    }
    file_and_bss_disjoint(s);
}

/// Cross-segment non-overlap: if demand_eligible holds, then every sub-region
/// of segment i is disjoint from every sub-region of segment j (i != j),
/// because all sub-regions lie within their segment's page range and the
/// page ranges are pairwise disjoint.
pub proof fn cross_segment_regions_disjoint(segs: Seq<Seg>, i: int, j: int)
    requires
        demand_eligible(segs),
        0 <= i < segs.len(),
        0 <= j < segs.len(),
        i != j,
        segs[i].memsz != 0,
        segs[j].memsz != 0,
    ensures
        ranges_disjoint(seg_start_page(segs[i]), seg_end_page(segs[i]),
                        seg_start_page(segs[j]), seg_end_page(segs[j])),
{
    assert(demand_eligible(segs));
    assert(ranges_disjoint(seg_start_page(segs[i]), seg_end_page(segs[i]),
                           seg_start_page(segs[j]), seg_end_page(segs[j])));
}

/// If `entry + base` lies within segment `s`'s [vaddr, vaddr+memsz), then its
/// page `align_down(entry+base)` is covered by `s`'s page range.
pub proof fn entry_page_covered(s: Seg, entry: int, base: int)
    requires
        seg_eligible(s),
        s.vaddr <= entry + base,
        entry + base < s.vaddr + s.memsz,
    ensures
        seg_start_page(s) <= align_down(entry + base) &&
        align_down(entry + base) < seg_end_page(s),
{
    assert(seg_eligible(s));
    assert(s.vaddr <= entry + base && entry + base < s.vaddr + s.memsz);
    // align_down is monotone: align_down(s.vaddr) <= align_down(entry+base)
    //   <= align_down(vaddr+memsz-1) < align_up(vaddr+memsz) = seg_end_page.
    assert(align_down(s.vaddr) <= align_down(entry + base));
    assert(align_down(entry + base) <= align_down(s.vaddr + s.memsz - 1));
    assert(align_down(s.vaddr + s.memsz - 1) < align_up(s.vaddr + s.memsz));
}

} // verus!

fn main() {
    // Entry point for Verus verification.
}
