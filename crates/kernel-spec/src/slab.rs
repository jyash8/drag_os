//! Formal verification of slab-allocator core invariants.
//!
//! Standalone abstract model (ghost state machine, audit C1 style as in
//! `virtqueue.rs`) of `FixedSizeBlockAllocator` in
//! `crates/kernel/src/memory/slab.rs` (:6-138 at the time of writing). It
//! does not import or check kernel code; the relations below were matched
//! to the kernel by inspection at the cited sites. AGENTS.md section 16.4
//! is the load-bearing-invariant companion to this model.
//!
//! Modelled kernel behaviour:
//! - Size classes (:6): `BLOCK_SIZES = [16, 32, 64, 128, 256, 512, 1024,
//!   2048]`, so there are 8 free lists (`list_heads`, :13), indexed by the
//!   class position. Adding a class changes every index's meaning (16.4).
//! - Class selection (:47-50, `list_index`): the required block size is
//!   `layout.size().max(layout.align())` — not the size alone — and the
//!   chosen class is the *first* (smallest) class whose capacity is
//!   `>=` that requirement. If no class fits (requirement > 2048),
//!   `list_index` returns `None` and allocation takes the
//!   large-layout path (`large_route` below: buddy, or the
//!   fallback Heap when align > PAGE_SIZE).
//! - Slab alloc, free-list hit (:68-73): pop the head `ListNode` of the
//!   class free list and return its block. Modelled as
//!   `slab_alloc_pop` (head at index 0 of the ghost sequence; kernel
//!   order is a linked list through in-block `ListNode.next` words, :8-10).
//! - Slab alloc, free-list miss (:74-107): allocate a chunk of
//!   `max(block_size, 4096)` bytes — always 4096 here, since the largest
//!   class is 2048 — from the fallback allocator, slice it into
//!   `4096 / block_size` blocks, put blocks `1..num_blocks` on the free
//!   list (built backwards, so the head is block 1), and return block 0
//!   (`chunk_ptr`, :106). Modelled as `carve_chunk` with the block count
//!   as an explicit parameter (instantiated as `4096 / class_capacity`);
//!   the kernel's own fresh blocks become the ghost range
//!   `[slab_next, slab_next + num_blocks)`, returned block first.
//!   A failed chunk allocation returns null with the free list untouched
//!   (`:82-84`); model parameter `chunk_ok` selects that arm.
//! - Large-layout routing (kernel: `buddy_alloc`/`buddy_dealloc`
//!   in `memory/slab.rs`): a request with no fitting class
//!   (`list_index == None`) and `align <= PAGE_SIZE` goes straight
//!   to the buddy frame allocator — `alloc_pages` by page count
//!   `ceil(max(size, align) / PAGE_SIZE)` (at least 1), the
//!   identical count recomputed from the same Layout on free;
//!   only `align > PAGE_SIZE` still reaches the fallback `Heap`
//!   (buddy allocation cannot honor that alignment), alongside
//!   the Heap's other retained role as the slab chunk-carve
//!   source. Modelled as `large_route` (0 = slab class, 1 = buddy,
//!   2 = fallback Heap) with the page-count coverage/pairing
//!   theorem `buddy_pages_cover_and_pair`; the buddy mechanism
//!   itself is modelled in `buddy.rs`, and the composition
//!   (frames -> HHDM pointers) is not modelled here.
//! - Fallback alloc/free (kernel `fallback_alloc`/
//!   `fallback_dealloc`, retained Heap arms): modelled as a bump
//!   frontier (`bump` .. `fb_limit()`): allocation issues the
//!   fresh id `bump` and advances it; a guarded free moves the id
//!   from `fb_allocated` to `fb_freed` and does *not* rewind
//!   `bump`. This is a deliberate strengthening/abstraction —
//!   the real `LinkedListAllocator` may reuse freed fallback
//!   storage — stated here so the "never-issued" conclusion is
//!   clearly a property of the model, while the kernel property
//!   it shadows (a fallback allocation is never handed to two
//!   live owners) is the one the bump discipline enforces.
//! - Slab free (:118-137): compute the class *from the layout argument*
//!   (`:121`), write a `ListNode` whose `next` is the old head into the
//!   block, and push it as the new head (`:122-133`). There is **no
//!   validation that the pointer was allocated, is currently free, or
//!   belongs to the class derived from the layout** — the only checks are
//!   the `assert!`s at :127-128 that a `ListNode` fits in the class block
//!   (see the `ListNode` precondition invariant below). `slab_free_raw`
//!   models exactly this push unconditionally, and
//!   `raw_kernel_double_free_duplicates` shows the consequence: a double
//!   free puts the same block at the head twice (in the real kernel the
//!   second write sets `node.next()` to the block itself, a self-loop).
//!   The guarded `slab_free` instead models the `GlobalAlloc` contract
//!   the kernel relies on — free a live allocation exactly once, with its
//!   original layout — and rejects (no-ops) any free of a block not in the
//!   class's allocated set. The no-double-allocation invariants are proved
//!   for the guarded transitions; the raw transition is the witness for
//!   why the contract is load-bearing.
//! - `ListNode` precondition (:127-128, AGENTS 16.4): `size_of::<ListNode>`
//!   and `align_of::<ListNode>` must be `<=` every class capacity, in
//!   particular the smallest (16). Modelled as the arithmetic fact that
//!   the node word (one `Option<&mut _>` = 8 bytes, align 8, on x86_64)
//!   fits class 0: `class_table_and_list_node_fit`. Note the chunk-carving
//!   writes at :99-101 have no assert, but the same arithmetic covers them.
//!
//! Abstractions / assumptions (stated, per the task):
//! - Single-threaded transitions: each spec operation is atomic, matching
//!   the `SpinLock<FixedSizeBlockAllocator>` lock held across alloc
//!   (`:66`) and dealloc (`:120`). Lock races and allocator-state tearing
//!   under contention are not modelled.
//! - Pointers are integer block ids. Real block addresses, pointer
//!   alignment, chunk slicing offsets, and the in-block `ListNode`
//!   contents are abstracted away; the free list is a ghost sequence per
//!   class with the head at index 0, and `allocated` is a ghost set per
//!   class. `slab_next` is the frontier of slab ids ever carved;
//!   `total[c]` counts blocks carved for class `c`.
//! - The fallback carve source: when the kernel carves a chunk it calls
//!   `fallback_alloc` on the `Heap` (:80); the model abstracts that
//!   consumption into the `slab_next` frontier advance (`carve_chunk`),
//!   keeping `bump` solely for the direct `>2048` fallback path. The
//!   `chunk_ok` ghost parameter is the success/failure of the Heap chunk
//!   allocation (:82-84), including the null-on-OOM outcome.
//! - `HEAP_USED` accounting (:53-57, :112-115, :119), the >= 1 MiB
//!   big-alloc tracer (:63-65 — diagnostic only, not a limit, per 16.4),
//!   and null returns from the fallback OOM path (beyond the bump-limit
//!   and `chunk_ok` arms) are not modelled.
//! - Layout validity: kernel `Layout`s have `size >= 0` and power-of-two
//!   `align > 0`; the routing theorems are stated over all ints (they hold
//!   a fortiori — a non-positive requirement lands in class 0, whose
//!   capacity 16 dominates it), so no validity precondition is needed.
//! - Well-formedness is carried as per-theorem preconditions (free-list
//!   lengths == 8, class disjointness, id ranges) rather than one global
//!   `wf` predicate preserved by every operation; the preservation
//!   theorems proved are the ones listed. A global `wf_alloc`-style
//!   preservation theorem over all classes and the fallback ranges is
//!   not attempted (same limitation style as `virtqueue.rs`).

use vstd::prelude::*;

verus! {

// -----------------------------------------------------------------------------
// Size-class table (slab.rs:6) and the ListNode precondition (slab.rs:127-128)
// -----------------------------------------------------------------------------

/// `size_of::<ListNode>()` on x86_64: `ListNode` (slab.rs:8-10) is one
/// `Option<&'static mut ListNode>` word.
pub open spec fn list_node_size() -> int {
    8
}

/// `align_of::<ListNode>()` on x86_64.
pub open spec fn list_node_align() -> int {
    8
}

/// `BLOCK_SIZES[cls]` (slab.rs:6), 0 outside `[0, 8)` (the kernel indexes
/// only with a `list_index` result in range; 0 is the model's sink value).
pub open spec fn class_capacity(cls: int) -> int {
    if cls == 0 {
        16
    } else if cls == 1 {
        32
    } else if cls == 2 {
        64
    } else if cls == 3 {
        128
    } else if cls == 4 {
        256
    } else if cls == 5 {
        512
    } else if cls == 6 {
        1024
    } else if cls == 7 {
        2048
    } else {
        0
    }
}

/// `layout.size().max(layout.align())` (slab.rs:48).
pub open spec fn required(size: int, align: int) -> int {
    if size >= align {
        size
    } else {
        align
    }
}

/// `list_index` (slab.rs:47-50) with `None` represented as -1: the first
/// class whose capacity is `>= required(size, align)`.
pub open spec fn list_index(size: int, align: int) -> int {
    let req = required(size, align);
    if req <= 16 {
        0
    } else if req <= 32 {
        1
    } else if req <= 64 {
        2
    } else if req <= 128 {
        3
    } else if req <= 256 {
        4
    } else if req <= 512 {
        5
    } else if req <= 1024 {
        6
    } else if req <= 2048 {
        7
    } else {
        -1
    }
}

/// INVARIANT 5 (AGENTS 16.4): the class table is
/// `[16, 32, 64, 128, 256, 512, 1024, 2048]`, and the smallest class
/// already fits a `ListNode` — so *every* class fits one, which is the
/// arithmetic precondition behind the asserts at slab.rs:127-128 (and
/// behind the unasserted chunk-carve writes at :99-101).
pub proof fn class_table_and_list_node_fit()
    ensures
        class_capacity(0) == 16 &&
        class_capacity(1) == 32 &&
        class_capacity(2) == 64 &&
        class_capacity(3) == 128 &&
        class_capacity(4) == 256 &&
        class_capacity(5) == 512 &&
        class_capacity(6) == 1024 &&
        class_capacity(7) == 2048 &&
        list_node_size() <= class_capacity(0) &&
        list_node_align() <= class_capacity(0) &&
        (forall|c: int| 0 <= c < 8 ==>
            list_node_size() <= class_capacity(c) &&
            list_node_align() <= class_capacity(c) &&
            16 <= class_capacity(c)),
{
    assert(class_capacity(0) == 16) by (compute);
    assert(class_capacity(1) == 32) by (compute);
    assert(class_capacity(2) == 64) by (compute);
    assert(class_capacity(3) == 128) by (compute);
    assert(class_capacity(4) == 256) by (compute);
    assert(class_capacity(5) == 512) by (compute);
    assert(class_capacity(6) == 1024) by (compute);
    assert(class_capacity(7) == 2048) by (compute);
    assert forall|c: int| 0 <= c < 8 implies
        list_node_size() <= class_capacity(c) &&
        list_node_align() <= class_capacity(c) &&
        16 <= class_capacity(c)
    by {
        if c == 0 {
            assert(class_capacity(c) == 16) by (compute);
        } else if c == 1 {
            assert(class_capacity(c) == 32) by (compute);
        } else if c == 2 {
            assert(class_capacity(c) == 64) by (compute);
        } else if c == 3 {
            assert(class_capacity(c) == 128) by (compute);
        } else if c == 4 {
            assert(class_capacity(c) == 256) by (compute);
        } else if c == 5 {
            assert(class_capacity(c) == 512) by (compute);
        } else if c == 6 {
            assert(class_capacity(c) == 1024) by (compute);
        } else if c == 7 {
            assert(class_capacity(c) == 2048) by (compute);
        } else {
            assert(false);
        }
    }
}

/// INVARIANT 4a (size-class correctness, slab.rs:48-49): any class
/// `list_index` chooses has capacity `>= max(size, align)`; and whenever
/// the requirement fits the largest class, a slab class is chosen.
pub proof fn chosen_class_capacity_ge_required(size: int, align: int)
    ensures
        (0 <= list_index(size, align) && list_index(size, align) < 8 ==>
            required(size, align) <= class_capacity(list_index(size, align))) &&
        (required(size, align) <= 2048 ==>
            0 <= list_index(size, align) && list_index(size, align) < 8),
{
    let req = required(size, align);
    if req <= 16 {
        assert(list_index(size, align) == 0);
        assert(class_capacity(list_index(size, align)) == 16);
    } else if req <= 32 {
        assert(list_index(size, align) == 1);
        assert(class_capacity(list_index(size, align)) == 32);
    } else if req <= 64 {
        assert(list_index(size, align) == 2);
        assert(class_capacity(list_index(size, align)) == 64);
    } else if req <= 128 {
        assert(list_index(size, align) == 3);
        assert(class_capacity(list_index(size, align)) == 128);
    } else if req <= 256 {
        assert(list_index(size, align) == 4);
        assert(class_capacity(list_index(size, align)) == 256);
    } else if req <= 512 {
        assert(list_index(size, align) == 5);
        assert(class_capacity(list_index(size, align)) == 512);
    } else if req <= 1024 {
        assert(list_index(size, align) == 6);
        assert(class_capacity(list_index(size, align)) == 1024);
    } else if req <= 2048 {
        assert(list_index(size, align) == 7);
        assert(class_capacity(list_index(size, align)) == 2048);
    } else {
        assert(list_index(size, align) == -1);
        assert(req > 2048);
    }
}

/// INVARIANT 4b: a requirement over the largest class (2048)
/// never routes to a slab class that is too small
/// (`list_index == None`); it takes the large-layout path below.
pub proof fn over_largest_has_no_slab_class(size: int, align: int)
    requires
        required(size, align) > 2048,
    ensures
        list_index(size, align) == -1,
{
    assert(list_index(size, align) == -1);
}

/// Large-layout routing (kernel `alloc`/`dealloc` None arm):
/// 0 = slab class, 1 = direct buddy (`align <= PAGE_SIZE` =
/// 4096), 2 = fallback Heap (`align > PAGE_SIZE` only).
pub open spec fn large_route(size: int, align: int) -> int {
    if list_index(size, align) >= 0 {
        0
    } else if align <= 4096 {
        1
    } else {
        2
    }
}

/// INVARIANT 4d: routing is exact — a fitting requirement takes
/// its slab class; an over-largest requirement goes to buddy iff
/// `align <= 4096`, else to the fallback Heap.
pub proof fn large_routing_exact(size: int, align: int)
    ensures
        (required(size, align) <= 2048 ==> large_route(size, align) == 0) &&
        (required(size, align) > 2048 && align <= 4096 ==>
            large_route(size, align) == 1) &&
        (required(size, align) > 2048 && align > 4096 ==>
            large_route(size, align) == 2) &&
        (large_route(size, align) == 2 ==> align > 4096) &&
        (large_route(size, align) == 1 ==>
            list_index(size, align) == -1 && align <= 4096),
{
    if required(size, align) <= 2048 {
        assert(list_index(size, align) >= 0);
        assert(large_route(size, align) == 0);
    } else {
        assert(list_index(size, align) == -1);
        if align <= 4096 {
            assert(large_route(size, align) == 1);
        } else {
            assert(large_route(size, align) == 2);
        }
    }
}

/// Page count for `req` bytes at 4096 B/page, at least 1
/// (kernel `large_pages`: `div_ceil(PAGE_SIZE).max(1)`).
pub open spec fn pages_for(req: int) -> int
    decreases req,
{
    if req <= 4096 {
        1
    } else {
        1 + pages_for(req - 4096)
    }
}

pub proof fn pages_for_covers(req: int)
    ensures
        pages_for(req) >= 1 && req <= 4096 * pages_for(req),
    decreases req,
{
    if req <= 4096 {
        assert(pages_for(req) == 1);
    } else {
        pages_for_covers(req - 4096);
        assert(pages_for(req) == 1 + pages_for(req - 4096));
    }
}

/// Buddy page count for a layout: `ceil(max(size, align)/4096)`,
/// at least 1 — the ONE count both `buddy_alloc` and
/// `buddy_dealloc` compute from the Layout, so the free pairs
/// the alloc exactly.
pub open spec fn large_pages(size: int, align: int) -> int {
    pages_for(required(size, align))
}

/// INVARIANT 4e: the buddy count covers the request
/// (`required <= 4096 * pages`, at least one page), and pairing
/// is exact — alloc and dealloc compute the identical count
/// from the same (size, align).
pub proof fn buddy_pages_cover_and_pair(size: int, align: int)
    ensures
        large_pages(size, align) >= 1 &&
        required(size, align) <= 4096 * large_pages(size, align) &&
        large_pages(size, align) == pages_for(required(size, align)),
{
    pages_for_covers(required(size, align));
    assert(large_pages(size, align) == pages_for(required(size, align)));
}

/// INVARIANT 4c: alignment alone can force a larger class or the
/// fallback (the `max(size, align)` rule, slab.rs:48; AGENTS 16.4): a
/// 16-byte request with align 32 lands in class 1 (capacity 32), while
/// align 4096 defeats even the largest class despite the tiny size;
/// symmetrically a large size dominates a small alignment.
pub proof fn alignment_forces_larger_class_or_fallback()
    ensures
        list_index(16, 32) == 1 &&
        class_capacity(list_index(16, 32)) == 32 &&
        required(16, 32) == 32 &&
        list_index(16, 4096) == -1 &&
        list_index(4096, 16) == -1 &&
        list_index(2048, 16) == 7 &&
        list_index(2049, 16) == -1 &&
        list_index(16, 2048) == 7,
{
    assert(list_index(16, 32) == 1) by (compute);
    assert(class_capacity(list_index(16, 32)) == 32) by (compute);
    assert(required(16, 32) == 32) by (compute);
    assert(list_index(16, 4096) == -1) by (compute);
    assert(list_index(4096, 16) == -1) by (compute);
    assert(list_index(2048, 16) == 7) by (compute);
    assert(list_index(2049, 16) == -1) by (compute);
    assert(list_index(16, 2048) == 7) by (compute);
}

// -----------------------------------------------------------------------------
// Ghost state
// -----------------------------------------------------------------------------

/// Fallback id range is `[fb_base(), fb_limit())`; modelling choice (the
/// kernel fallback is a byte heap, slab.rs:32-37 — see header).
pub open spec fn fb_base() -> int {
    1000000
}

pub open spec fn fb_limit() -> int {
    2000000
}

/// Ghost state of the modelled allocator slice.
/// `free[c]` is class `c`'s free list, head at index 0 (kernel:
/// `list_heads[c]` linked through in-block `ListNode.next`);
/// `allocated[c]` is the set of block ids of class `c` currently handed
/// out; `total[c]` is every block ever carved for class `c` (kernel:
/// growth only, via the chunk carve at :86-105); `slab_next` is the
/// frontier of slab ids ever carved (all ids `< slab_next` have been
/// issued for some class). The fallback fields model the `Heap`
/// (:14, :32-44) as a bump region: `fb_allocated` / `fb_freed` partition
/// the issued ids `[fb_base(), bump)`.
pub struct Slab {
    pub free: Seq<Seq<int>>,
    pub allocated: Seq<Set<int>>,
    pub total: Seq<int>,
    pub slab_next: int,
    pub fb_allocated: Set<int>,
    pub fb_freed: Set<int>,
    pub bump: int,
}

/// Class `c`'s free list, empty outside the state's range (cf.
/// `virtqueue.rs::chain_of`).
pub open spec fn free_of(s: Slab, c: int) -> Seq<int> {
    if 0 <= c < s.free.len() {
        s.free[c]
    } else {
        Seq::empty()
    }
}

/// Class `c`'s allocated set, empty outside the state's range.
pub open spec fn allocd_of(s: Slab, c: int) -> Set<int> {
    if 0 <= c < s.allocated.len() {
        s.allocated[c]
    } else {
        Set::empty()
    }
}

/// Total blocks carved for class `c`, 0 outside the state's range.
pub open spec fn total_of(s: Slab, c: int) -> int {
    if 0 <= c < s.total.len() {
        s.total[c]
    } else {
        0
    }
}

pub open spec fn with_free(s: Slab, c: int, f: Seq<int>) -> Slab {
    Slab {
        free: s.free.update(c, f),
        allocated: s.allocated,
        total: s.total,
        slab_next: s.slab_next,
        fb_allocated: s.fb_allocated,
        fb_freed: s.fb_freed,
        bump: s.bump,
    }
}

pub open spec fn with_allocated_cls(s: Slab, c: int, a: Set<int>) -> Slab {
    Slab {
        free: s.free,
        allocated: s.allocated.update(c, a),
        total: s.total,
        slab_next: s.slab_next,
        fb_allocated: s.fb_allocated,
        fb_freed: s.fb_freed,
        bump: s.bump,
    }
}

pub open spec fn with_total_cls(s: Slab, c: int, t: int) -> Slab {
    Slab {
        free: s.free,
        allocated: s.allocated,
        total: s.total.update(c, t),
        slab_next: s.slab_next,
        fb_allocated: s.fb_allocated,
        fb_freed: s.fb_freed,
        bump: s.bump,
    }
}

pub open spec fn with_slab_next(s: Slab, v: int) -> Slab {
    Slab {
        free: s.free,
        allocated: s.allocated,
        total: s.total,
        slab_next: v,
        fb_allocated: s.fb_allocated,
        fb_freed: s.fb_freed,
        bump: s.bump,
    }
}

pub open spec fn with_fb_allocated(s: Slab, a: Set<int>) -> Slab {
    Slab {
        free: s.free,
        allocated: s.allocated,
        total: s.total,
        slab_next: s.slab_next,
        fb_allocated: a,
        fb_freed: s.fb_freed,
        bump: s.bump,
    }
}

pub open spec fn with_fb_freed(s: Slab, a: Set<int>) -> Slab {
    Slab {
        free: s.free,
        allocated: s.allocated,
        total: s.total,
        slab_next: s.slab_next,
        fb_allocated: s.fb_allocated,
        fb_freed: a,
        bump: s.bump,
    }
}

pub open spec fn with_bump(s: Slab, v: int) -> Slab {
    Slab {
        free: s.free,
        allocated: s.allocated,
        total: s.total,
        slab_next: s.slab_next,
        fb_allocated: s.fb_allocated,
        fb_freed: s.fb_freed,
        bump: v,
    }
}

// -----------------------------------------------------------------------------
// range_seq: the carved tail of a chunk (slab.rs:93-105)
// -----------------------------------------------------------------------------

/// `count` consecutive ids starting at `start` (the blocks
/// `chunk_ptr + i * block_size` for `i` in a range, as ids).
pub open spec fn range_seq(start: int, count: int) -> Seq<int>
    decreases count,
{
    if count <= 0 {
        Seq::empty()
    } else {
        seq![start] + range_seq(start + 1, count - 1)
    }
}

/// Supporting spec for `range_seq`: length, index formula, distinctness.
pub proof fn range_seq_spec(start: int, count: int)
    requires
        0 <= count,
    ensures
        range_seq(start, count).len() == count &&
        (forall|i: int| 0 <= i < range_seq(start, count).len() ==>
            #[trigger] range_seq(start, count)[i] == start + i) &&
        (forall|i: int, j: int| 0 <= i < j < range_seq(start, count).len() ==>
            #[trigger] range_seq(start, count)[i] != #[trigger] range_seq(start, count)[j]),
    decreases count,
{
    if count <= 0 {
        assert(range_seq(start, count) == Seq::empty());
        assert(range_seq(start, count).len() == 0);
    } else {
        range_seq_spec(start + 1, count - 1);
        assert(range_seq(start, count) == seq![start] + range_seq(start + 1, count - 1));
        assert(range_seq(start, count).len() == range_seq(start + 1, count - 1).len() + 1);
        assert(range_seq(start, count).len() == count);
        assert forall|i: int| 0 <= i < range_seq(start, count).len() implies
            range_seq(start, count)[i] == start + i
        by {
            if i == 0 {
                assert(range_seq(start, count)[i] == start);
            } else {
                assert(range_seq(start, count)[i] == range_seq(start + 1, count - 1)[i - 1]);
                assert(range_seq(start + 1, count - 1)[i - 1] == (start + 1) + (i - 1));
            }
        }
        assert forall|i: int, j: int| 0 <= i < j < range_seq(start, count).len() implies
            range_seq(start, count)[i] != range_seq(start, count)[j]
        by {
            assert(range_seq(start, count)[i] == start + i);
            assert(range_seq(start, count)[j] == start + j);
        }
    }
}

// -----------------------------------------------------------------------------
// slab_alloc_pop: the free-list-hit arm (slab.rs:68-73)
// -----------------------------------------------------------------------------

/// Pop the head block of class `cls`'s free list and mark it allocated.
/// Returns `(state, -1)` for an out-of-range class or an empty free list
/// (the empty case is the carve arm in the kernel, modelled separately
/// as `carve_chunk`; the out-of-range case cannot arise from
/// `list_index`).
pub open spec fn slab_alloc_pop(s: Slab, cls: int) -> (Slab, int) {
    if !(0 <= cls < 8) || free_of(s, cls).len() == 0 {
        (s, -1)
    } else {
        let b = free_of(s, cls)[0];
        let s1 = with_free(s, cls, free_of(s, cls).subrange(1, free_of(s, cls).len() as int));
        let s2 = with_allocated_cls(s1, cls, allocd_of(s, cls).insert(b));
        (s2, b)
    }
}

/// INVARIANT 1a: a successful pop returns the free-list head, which was
/// not allocated before (class disjointness) and is allocated after; the
/// free list loses exactly that head, every other class and all
/// counters are unchanged.
pub proof fn slab_alloc_pop_fresh_and_exact(s: Slab, cls: int)
    requires
        s.free.len() == 8 &&
        s.allocated.len() == 8 &&
        s.total.len() == 8 &&
        0 <= cls < 8 &&
        free_of(s, cls).len() > 0 &&
        (forall|i: int| 0 <= i < free_of(s, cls).len() ==>
            !allocd_of(s, cls).contains(#[trigger] free_of(s, cls)[i])),
    ensures
        slab_alloc_pop(s, cls).1 == free_of(s, cls)[0] &&
        !allocd_of(s, cls).contains(slab_alloc_pop(s, cls).1) &&
        allocd_of(slab_alloc_pop(s, cls).0, cls)
            == allocd_of(s, cls).insert(free_of(s, cls)[0]) &&
        allocd_of(slab_alloc_pop(s, cls).0, cls).contains(slab_alloc_pop(s, cls).1) &&
        free_of(slab_alloc_pop(s, cls).0, cls).len() == free_of(s, cls).len() - 1 &&
        (forall|i: int| 0 <= i < free_of(slab_alloc_pop(s, cls).0, cls).len() ==>
            free_of(slab_alloc_pop(s, cls).0, cls)[i] == free_of(s, cls)[i + 1]) &&
        (forall|x: int| allocd_of(slab_alloc_pop(s, cls).0, cls).contains(x) ==
            (allocd_of(s, cls).contains(x) || x == slab_alloc_pop(s, cls).1)) &&
        total_of(slab_alloc_pop(s, cls).0, cls) == total_of(s, cls) &&
        slab_alloc_pop(s, cls).0.slab_next == s.slab_next &&
        slab_alloc_pop(s, cls).0.bump == s.bump &&
        slab_alloc_pop(s, cls).0.fb_allocated == s.fb_allocated &&
        slab_alloc_pop(s, cls).0.fb_freed == s.fb_freed &&
        (forall|c: int| 0 <= c < 8 && c != cls ==>
            free_of(slab_alloc_pop(s, cls).0, c) == free_of(s, c) &&
            allocd_of(slab_alloc_pop(s, cls).0, c) == allocd_of(s, c) &&
            total_of(slab_alloc_pop(s, cls).0, c) == total_of(s, c)),
{
    assert(free_of(s, cls) == s.free[cls]);
    assert(allocd_of(s, cls) == s.allocated[cls]);
    assert(total_of(s, cls) == s.total[cls]);
    let b = free_of(s, cls)[0];
    assert(!(allocd_of(s, cls).contains(b)));
    assert(slab_alloc_pop(s, cls).1 == b);
    assert(allocd_of(slab_alloc_pop(s, cls).0, cls) == allocd_of(s, cls).insert(b));
    assert(slab_alloc_pop(s, cls).0.free
        == s.free.update(cls, free_of(s, cls).subrange(1, free_of(s, cls).len() as int)));
    assert(free_of(slab_alloc_pop(s, cls).0, cls)
        == free_of(s, cls).subrange(1, free_of(s, cls).len() as int));
    assert(free_of(slab_alloc_pop(s, cls).0, cls).len() == free_of(s, cls).len() - 1);
    assert(total_of(slab_alloc_pop(s, cls).0, cls) == total_of(s, cls));
    assert(slab_alloc_pop(s, cls).0.slab_next == s.slab_next);
    assert(slab_alloc_pop(s, cls).0.bump == s.bump);
    assert(slab_alloc_pop(s, cls).0.fb_allocated == s.fb_allocated);
    assert(slab_alloc_pop(s, cls).0.fb_freed == s.fb_freed);
    assert forall|i: int| 0 <= i < free_of(slab_alloc_pop(s, cls).0, cls).len() implies
        free_of(slab_alloc_pop(s, cls).0, cls)[i] == free_of(s, cls)[i + 1]
    by {
        assert(free_of(slab_alloc_pop(s, cls).0, cls)[i]
            == free_of(s, cls).subrange(1, free_of(s, cls).len() as int)[i]);
        assert(free_of(s, cls).subrange(1, free_of(s, cls).len() as int)[i]
            == free_of(s, cls)[i + 1]);
    }
    assert forall|x: int| allocd_of(slab_alloc_pop(s, cls).0, cls).contains(x) ==
        (allocd_of(s, cls).contains(x) || x == b)
    by {
        assert(allocd_of(s, cls).insert(b).contains(x)
            == (allocd_of(s, cls).contains(x) || x == b));
    }
    assert forall|c: int| 0 <= c < 8 && c != cls implies
        free_of(slab_alloc_pop(s, cls).0, c) == free_of(s, c) &&
        allocd_of(slab_alloc_pop(s, cls).0, c) == allocd_of(s, c) &&
        total_of(slab_alloc_pop(s, cls).0, c) == total_of(s, c)
    by {
        assert(free_of(slab_alloc_pop(s, cls).0, c) == slab_alloc_pop(s, cls).0.free[c]);
        assert(slab_alloc_pop(s, cls).0.free[c] == s.free[c]);
        assert(free_of(s, c) == s.free[c]);
        assert(allocd_of(slab_alloc_pop(s, cls).0, c) == slab_alloc_pop(s, cls).0.allocated[c]);
        assert(slab_alloc_pop(s, cls).0.allocated[c] == s.allocated[c]);
        assert(allocd_of(s, c) == s.allocated[c]);
        assert(total_of(slab_alloc_pop(s, cls).0, c) == slab_alloc_pop(s, cls).0.total[c]);
        assert(slab_alloc_pop(s, cls).0.total[c] == s.total[c]);
        assert(total_of(s, c) == s.total[c]);
    }
}

/// INVARIANT 1b: the pop arm fails (returning -1, state unchanged) only
/// on an empty free list or an out-of-range class. In the kernel the
/// empty case falls through to the carve arm (:74-107), modelled as
/// `carve_chunk`; this theorem is about the pop arm itself.
pub proof fn slab_alloc_pop_none_noop(s: Slab, cls: int)
    ensures
        (!(0 <= cls < 8) || free_of(s, cls).len() == 0) ==>
            slab_alloc_pop(s, cls).1 == -1 &&
            slab_alloc_pop(s, cls).0 == s,
{
    assert((!(0 <= cls < 8) || free_of(s, cls).len() == 0) ==>
        slab_alloc_pop(s, cls).1 == -1 && slab_alloc_pop(s, cls).0 == s) by {
        if !(0 <= cls < 8) || free_of(s, cls).len() == 0 {
            assert(slab_alloc_pop(s, cls) == (s, -1));
        }
    }
}

// -----------------------------------------------------------------------------
// slab_free: guarded (contract) and raw (kernel) frees (slab.rs:118-137)
// -----------------------------------------------------------------------------

/// Guarded slab free (the `GlobalAlloc` contract): only a block in the
/// class's allocated set is pushed onto the free list; anything else is
/// a no-op. Class is a parameter because the kernel derives it from the
/// dealloc layout argument (:121), not from the pointer.
pub open spec fn slab_free(s: Slab, b: int, cls: int) -> Slab {
    if !(0 <= cls < 8) || !allocd_of(s, cls).contains(b) {
        s
    } else {
        let s1 = with_allocated_cls(s, cls, allocd_of(s, cls).remove(b));
        with_free(s1, cls, seq![b] + free_of(s, cls))
    }
}

/// The kernel's actual free (slab.rs:121-133): push the block onto the
/// layout-derived class's free list unconditionally — no check that the
/// block is allocated, currently free, or of this class. The allocated
/// set removal is ghost bookkeeping only (the kernel has no such set);
/// on a repeated free it is a set no-op while the push still happens.
pub open spec fn slab_free_raw(s: Slab, b: int, cls: int) -> Slab {
    if !(0 <= cls < 8) {
        s
    } else {
        let s1 = with_allocated_cls(s, cls, allocd_of(s, cls).remove(b));
        with_free(s1, cls, seq![b] + free_of(s, cls))
    }
}

/// INVARIANT 2a: a guarded free of an allocated block makes exactly that
/// block available again — it is no longer allocated, it is the new free
/// head, the rest of the free list and every other class/counter are
/// untouched.
pub proof fn guarded_free_exact(s: Slab, b: int, cls: int)
    requires
        s.free.len() == 8 &&
        s.allocated.len() == 8 &&
        s.total.len() == 8 &&
        0 <= cls < 8 &&
        allocd_of(s, cls).contains(b),
    ensures
        !allocd_of(slab_free(s, b, cls), cls).contains(b) &&
        allocd_of(slab_free(s, b, cls), cls) == allocd_of(s, cls).remove(b) &&
        free_of(slab_free(s, b, cls), cls) == seq![b] + free_of(s, cls) &&
        free_of(slab_free(s, b, cls), cls).len() == free_of(s, cls).len() + 1 &&
        free_of(slab_free(s, b, cls), cls)[0] == b &&
        (forall|i: int| 0 <= i < free_of(s, cls).len() ==>
            free_of(slab_free(s, b, cls), cls)[i + 1] == free_of(s, cls)[i]) &&
        (forall|x: int| allocd_of(slab_free(s, b, cls), cls).contains(x) ==
            (allocd_of(s, cls).contains(x) && x != b)) &&
        total_of(slab_free(s, b, cls), cls) == total_of(s, cls) &&
        slab_free(s, b, cls).slab_next == s.slab_next &&
        slab_free(s, b, cls).bump == s.bump &&
        slab_free(s, b, cls).fb_allocated == s.fb_allocated &&
        slab_free(s, b, cls).fb_freed == s.fb_freed &&
        (forall|c: int| 0 <= c < 8 && c != cls ==>
            free_of(slab_free(s, b, cls), c) == free_of(s, c) &&
            allocd_of(slab_free(s, b, cls), c) == allocd_of(s, c) &&
            total_of(slab_free(s, b, cls), c) == total_of(s, c)),
{
    assert(free_of(s, cls) == s.free[cls]);
    assert(allocd_of(s, cls) == s.allocated[cls]);
    assert(total_of(s, cls) == s.total[cls]);
    assert(allocd_of(slab_free(s, b, cls), cls) == allocd_of(s, cls).remove(b));
    assert(free_of(slab_free(s, b, cls), cls) == seq![b] + free_of(s, cls));
    assert(free_of(slab_free(s, b, cls), cls).len() == free_of(s, cls).len() + 1);
    assert(free_of(slab_free(s, b, cls), cls)[0] == b);
    assert(total_of(slab_free(s, b, cls), cls) == total_of(s, cls));
    assert(slab_free(s, b, cls).slab_next == s.slab_next);
    assert(slab_free(s, b, cls).bump == s.bump);
    assert(slab_free(s, b, cls).fb_allocated == s.fb_allocated);
    assert(slab_free(s, b, cls).fb_freed == s.fb_freed);
    assert forall|i: int| 0 <= i < free_of(s, cls).len() implies
        free_of(slab_free(s, b, cls), cls)[i + 1] == free_of(s, cls)[i]
    by {
        assert((seq![b] + free_of(s, cls))[i + 1] == free_of(s, cls)[i]);
    }
    assert forall|x: int| allocd_of(slab_free(s, b, cls), cls).contains(x) ==
        (allocd_of(s, cls).contains(x) && x != b)
    by {
        assert(allocd_of(s, cls).remove(b).contains(x)
            == (allocd_of(s, cls).contains(x) && x != b));
    }
    assert forall|c: int| 0 <= c < 8 && c != cls implies
        free_of(slab_free(s, b, cls), c) == free_of(s, c) &&
        allocd_of(slab_free(s, b, cls), c) == allocd_of(s, c) &&
        total_of(slab_free(s, b, cls), c) == total_of(s, c)
    by {
        assert(free_of(slab_free(s, b, cls), c) == slab_free(s, b, cls).free[c]);
        assert(slab_free(s, b, cls).free[c] == s.free[c]);
        assert(free_of(s, c) == s.free[c]);
        assert(allocd_of(slab_free(s, b, cls), c) == slab_free(s, b, cls).allocated[c]);
        assert(slab_free(s, b, cls).allocated[c] == s.allocated[c]);
        assert(allocd_of(s, c) == s.allocated[c]);
        assert(total_of(slab_free(s, b, cls), c) == slab_free(s, b, cls).total[c]);
        assert(slab_free(s, b, cls).total[c] == s.total[c]);
        assert(total_of(s, c) == s.total[c]);
    }
}

/// INVARIANT 3a (double-free exclusion, guarded model): freeing a block
/// that is not in the class's allocated set — in particular freeing an
/// already-free block a second time — is rejected as a no-op, so the
/// guarded free list can never acquire a duplicate entry from a repeated
/// free. (The kernel's raw free has no such guard; see
/// `raw_kernel_double_free_duplicates`.)
pub proof fn guarded_free_not_allocated_noop(s: Slab, b: int, cls: int)
    ensures
        !allocd_of(s, cls).contains(b) ==> slab_free(s, b, cls) == s,
{
    assert(!allocd_of(s, cls).contains(b) ==> slab_free(s, b, cls) == s) by {
        if !allocd_of(s, cls).contains(b) {
            assert(slab_free(s, b, cls) == s);
        }
    }
}

/// INVARIANT 2b: alloc-free-alloc returns the same block: freeing an
/// allocated block and then popping the class free list pops exactly it
/// (it is the new head), restoring the original free list and allocated
/// set for the class.
pub proof fn alloc_free_alloc_returns_same_block(s: Slab, b: int, cls: int)
    requires
        s.free.len() == 8 &&
        s.allocated.len() == 8 &&
        s.total.len() == 8 &&
        0 <= cls < 8 &&
        allocd_of(s, cls).contains(b),
    ensures
        slab_alloc_pop(slab_free(s, b, cls), cls).1 == b &&
        allocd_of(slab_alloc_pop(slab_free(s, b, cls), cls).0, cls).contains(b) &&
        free_of(slab_alloc_pop(slab_free(s, b, cls), cls).0, cls) == free_of(s, cls) &&
        (forall|x: int|
            allocd_of(slab_alloc_pop(slab_free(s, b, cls), cls).0, cls).contains(x) ==
            allocd_of(s, cls).contains(x)),
{
    guarded_free_exact(s, b, cls);
    let s1 = slab_free(s, b, cls);
    assert(s1.free.len() == 8 && s1.allocated.len() == 8 && s1.total.len() == 8);
    assert(free_of(s1, cls) == seq![b] + free_of(s, cls));
    assert(free_of(s1, cls)[0] == b);
    assert(free_of(s1, cls).len() > 0);
    assert(slab_alloc_pop(s1, cls).1 == b);
    assert(allocd_of(slab_alloc_pop(s1, cls).0, cls)
        == allocd_of(s1, cls).insert(b));
    assert(allocd_of(s1, cls) == allocd_of(s, cls).remove(b));
    assert(free_of(slab_alloc_pop(s1, cls).0, cls)
        == free_of(s1, cls).subrange(1, free_of(s1, cls).len() as int));
    assert(free_of(slab_alloc_pop(s1, cls).0, cls) == free_of(s, cls));
    assert forall|x: int| allocd_of(slab_alloc_pop(s1, cls).0, cls).contains(x) ==
        allocd_of(s, cls).contains(x)
    by {
        assert(allocd_of(s, cls).remove(b).insert(b).contains(x)
            == allocd_of(s, cls).contains(x));
    }
}

/// INVARIANT 3b (kernel witness): the kernel's raw free validates
/// nothing (slab.rs:121-133 — the only asserts are the ListNode-fit ones
/// at :127-128), so freeing the same block twice pushes it onto the free
/// list twice: afterwards the block sits at both head positions 0 and 1
/// of the free sequence (in the kernel, the second write makes the
/// node's `next` point at the block itself) while being allocated to
/// nobody. This is the corruption the guarded model excludes and the
/// reason the GlobalAlloc free-contract is load-bearing.
pub proof fn raw_kernel_double_free_duplicates(s: Slab, b: int, cls: int)
    requires
        s.free.len() == 8 &&
        s.allocated.len() == 8 &&
        0 <= cls < 8,
    ensures
        free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls).len() >= 2 &&
        free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls)[0] == b &&
        free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls)[1] == b &&
        !allocd_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls).contains(b),
{
    assert(free_of(s, cls) == s.free[cls]);
    assert(allocd_of(s, cls) == s.allocated[cls]);
    assert(free_of(slab_free_raw(s, b, cls), cls) == seq![b] + free_of(s, cls));
    assert(free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls)
        == seq![b] + free_of(slab_free_raw(s, b, cls), cls));
    assert(free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls).len()
        == free_of(slab_free_raw(s, b, cls), cls).len() + 1);
    assert(free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls)[0] == b);
    assert(free_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls)[1] == b);
    assert(allocd_of(slab_free_raw(s, b, cls), cls) == allocd_of(s, cls).remove(b));
    assert(allocd_of(slab_free_raw(slab_free_raw(s, b, cls), b, cls), cls)
        == allocd_of(slab_free_raw(s, b, cls), cls).remove(b));
}

/// INVARIANT 3c: the guarded free preserves class free-list
/// distinctness and allocated/free disjointness: the freed block was
/// allocated (hence, by disjointness, absent from the free list), so
/// pushing it keeps the list duplicate-free, and removing it from the
/// allocated set keeps the two disjoint.
pub proof fn guarded_free_preserves_nodup_disjoint(s: Slab, b: int, cls: int)
    requires
        s.free.len() == 8 &&
        s.allocated.len() == 8 &&
        s.total.len() == 8 &&
        0 <= cls < 8 &&
        allocd_of(s, cls).contains(b) &&
        (forall|i: int, j: int| 0 <= i < j < free_of(s, cls).len() ==>
            free_of(s, cls)[i] != free_of(s, cls)[j]) &&
        (forall|i: int| 0 <= i < free_of(s, cls).len() ==>
            !allocd_of(s, cls).contains(#[trigger] free_of(s, cls)[i])),
    ensures
        (forall|i: int, j: int| 0 <= i < j < free_of(slab_free(s, b, cls), cls).len() ==>
            free_of(slab_free(s, b, cls), cls)[i]
                != free_of(slab_free(s, b, cls), cls)[j]) &&
        (forall|i: int| 0 <= i < free_of(slab_free(s, b, cls), cls).len() ==>
            !allocd_of(slab_free(s, b, cls), cls).contains(
                #[trigger] free_of(slab_free(s, b, cls), cls)[i])),
{
    guarded_free_exact(s, b, cls);
    assert(free_of(slab_free(s, b, cls), cls) == seq![b] + free_of(s, cls));
    assert(allocd_of(slab_free(s, b, cls), cls) == allocd_of(s, cls).remove(b));
    assert forall|i: int, j: int| 0 <= i < j < free_of(slab_free(s, b, cls), cls).len() implies
        free_of(slab_free(s, b, cls), cls)[i] != free_of(slab_free(s, b, cls), cls)[j]
    by {
        if i == 0 {
            assert(free_of(slab_free(s, b, cls), cls)[j] == free_of(s, cls)[j - 1]);
            assert(!allocd_of(s, cls).contains(free_of(s, cls)[j - 1]));
            assert(free_of(slab_free(s, b, cls), cls)[i] == b);
        } else {
            assert(free_of(slab_free(s, b, cls), cls)[i] == free_of(s, cls)[i - 1]);
            assert(free_of(slab_free(s, b, cls), cls)[j] == free_of(s, cls)[j - 1]);
        }
    }
    assert forall|i: int| 0 <= i < free_of(slab_free(s, b, cls), cls).len() implies
        !allocd_of(slab_free(s, b, cls), cls).contains(free_of(slab_free(s, b, cls), cls)[i])
    by {
        if i == 0 {
            assert(free_of(slab_free(s, b, cls), cls)[i] == b);
            assert(!allocd_of(s, cls).remove(b).contains(free_of(slab_free(s, b, cls), cls)[i]));
        } else {
            assert(free_of(slab_free(s, b, cls), cls)[i] == free_of(s, cls)[i - 1]);
            assert(!allocd_of(s, cls).contains(free_of(s, cls)[i - 1]));
            assert(allocd_of(s, cls).remove(b).contains(free_of(s, cls)[i - 1]) ==
                (allocd_of(s, cls).contains(free_of(s, cls)[i - 1]) &&
                 free_of(s, cls)[i - 1] != b));
        }
    }
}

// -----------------------------------------------------------------------------
// carve_chunk: the free-list-miss arm (slab.rs:74-107)
// -----------------------------------------------------------------------------

/// Carve a fresh chunk for class `cls` (kernel :74-107): return the
/// first fresh block `slab_next`, put the remaining `num_blocks - 1`
/// fresh blocks on the free list (kernel overwrites `list_heads[cls]`
/// with the carved remainder, :105 — reachable only when the old list
/// was empty), advance `total[cls]` and the `slab_next` frontier by
/// `num_blocks`. `chunk_ok == false` models the fallback chunk
/// allocation failing and the kernel returning null (:82-84).
/// In the kernel `num_blocks = 4096 / BLOCK_SIZES[cls]` (:87).
pub open spec fn carve_chunk(s: Slab, cls: int, num_blocks: int, chunk_ok: bool)
    -> (Slab, int) {
    if !(0 <= cls < 8) || !chunk_ok || num_blocks < 1 {
        (s, -1)
    } else {
        let b = s.slab_next;
        let s1 = with_free(s, cls, range_seq(b + 1, num_blocks - 1));
        let s2 = with_allocated_cls(s1, cls, allocd_of(s, cls).insert(b));
        let s3 = with_total_cls(s2, cls, total_of(s, cls) + num_blocks);
        let s4 = with_slab_next(s3, b + num_blocks);
        (s4, b)
    }
}

/// INVARIANT 1c: the carve arm returns the first fresh block — never
/// issued before (below the new frontier, not in the class allocated set
/// or free list) — marks exactly it allocated, puts the rest of the
/// chunk on the free list, and advances the class total and the frontier
/// by `num_blocks`; a failed chunk allocation is a no-op null return.
pub proof fn carve_chunk_fresh_first_block(s: Slab, cls: int, num_blocks: int, chunk_ok: bool)
    requires
        s.free.len() == 8 &&
        s.allocated.len() == 8 &&
        s.total.len() == 8 &&
        0 <= cls < 8 &&
        chunk_ok &&
        num_blocks >= 1 &&
        free_of(s, cls).len() == 0 &&
        (forall|x: int| allocd_of(s, cls).contains(x) ==> x < s.slab_next),
    ensures
        carve_chunk(s, cls, num_blocks, chunk_ok).1 == s.slab_next &&
        !allocd_of(s, cls).contains(carve_chunk(s, cls, num_blocks, chunk_ok).1) &&
        allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
            == allocd_of(s, cls).insert(s.slab_next) &&
        allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
            .contains(carve_chunk(s, cls, num_blocks, chunk_ok).1) &&
        free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
            == range_seq(s.slab_next + 1, num_blocks - 1) &&
        free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).len() == num_blocks - 1 &&
        (forall|i: int| 0 <= i < free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).len() ==>
            free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)[i]
                == s.slab_next + 1 + i) &&
        total_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
            == total_of(s, cls) + num_blocks &&
        carve_chunk(s, cls, num_blocks, chunk_ok).0.slab_next == s.slab_next + num_blocks &&
        (forall|x: int| allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).contains(x) ==>
            x < carve_chunk(s, cls, num_blocks, chunk_ok).0.slab_next) &&
        carve_chunk(s, cls, num_blocks, chunk_ok).0.bump == s.bump &&
        carve_chunk(s, cls, num_blocks, chunk_ok).0.fb_allocated == s.fb_allocated &&
        carve_chunk(s, cls, num_blocks, chunk_ok).0.fb_freed == s.fb_freed &&
        (forall|c: int| 0 <= c < 8 && c != cls ==>
            free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c) == free_of(s, c) &&
            allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c) == allocd_of(s, c) &&
            total_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c) == total_of(s, c)) &&
        (!(0 <= cls < 8) || !chunk_ok || num_blocks < 1 ==>
            carve_chunk(s, cls, num_blocks, chunk_ok).1 == -1 &&
            carve_chunk(s, cls, num_blocks, chunk_ok).0 == s),
{
    range_seq_spec(s.slab_next + 1, num_blocks - 1);
    assert(free_of(s, cls) == s.free[cls]);
    assert(allocd_of(s, cls) == s.allocated[cls]);
    assert(total_of(s, cls) == s.total[cls]);
    assert(!allocd_of(s, cls).contains(s.slab_next));
    assert(carve_chunk(s, cls, num_blocks, chunk_ok).1 == s.slab_next);
    assert(allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
        == allocd_of(s, cls).insert(s.slab_next));
    assert(free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
        == range_seq(s.slab_next + 1, num_blocks - 1));
    assert(free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).len()
        == num_blocks - 1);
    assert(total_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)
        == total_of(s, cls) + num_blocks);
    assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.slab_next
        == s.slab_next + num_blocks);
    assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.bump == s.bump);
    assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.fb_allocated == s.fb_allocated);
    assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.fb_freed == s.fb_freed);
    assert forall|i: int| 0 <= i < free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).len()
        implies free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)[i]
            == s.slab_next + 1 + i
    by {
        assert(range_seq(s.slab_next + 1, num_blocks - 1)[i] == (s.slab_next + 1) + i);
    }
    assert forall|x: int| allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).contains(x)
        implies x < carve_chunk(s, cls, num_blocks, chunk_ok).0.slab_next
    by {
        assert(allocd_of(s, cls).insert(s.slab_next).contains(x));
        if x == s.slab_next {
            assert(x < s.slab_next + num_blocks);
        }
    }
    assert forall|c: int| 0 <= c < 8 && c != cls implies
        free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c) == free_of(s, c) &&
        allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c) == allocd_of(s, c) &&
        total_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c) == total_of(s, c)
    by {
        assert(free_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c)
            == carve_chunk(s, cls, num_blocks, chunk_ok).0.free[c]);
        assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.free[c] == s.free[c]);
        assert(free_of(s, c) == s.free[c]);
        assert(allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c)
            == carve_chunk(s, cls, num_blocks, chunk_ok).0.allocated[c]);
        assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.allocated[c] == s.allocated[c]);
        assert(allocd_of(s, c) == s.allocated[c]);
        assert(total_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, c)
            == carve_chunk(s, cls, num_blocks, chunk_ok).0.total[c]);
        assert(carve_chunk(s, cls, num_blocks, chunk_ok).0.total[c] == s.total[c]);
        assert(total_of(s, c) == s.total[c]);
    }
}

// -----------------------------------------------------------------------------
// Conservation (allocated + free == carved total, per class)
// -----------------------------------------------------------------------------

/// Per-class conservation: blocks carved for the class are exactly the
/// allocated ones plus the free ones — no block is created or destroyed
/// by a pop/free transition, and the carve creates exactly `num_blocks`.
pub open spec fn slab_conserved(s: Slab, cls: int) -> bool {
    allocd_of(s, cls).len() + free_of(s, cls).len() == total_of(s, cls)
}

/// INVARIANT 6: conservation is preserved by the pop (allocated +1,
/// free -1), by the guarded free (allocated -1, free +1), and by the
/// carve (allocated +1 and free `num_blocks - 1` against total
/// `+ num_blocks`, from an empty free list).
pub proof fn conservation_preserved_by_slab_transitions(
    s: Slab, b: int, cls: int, num_blocks: int, chunk_ok: bool)
    ensures
        ((s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
          0 <= cls < 8 && free_of(s, cls).len() > 0 &&
          (forall|i: int| 0 <= i < free_of(s, cls).len() ==>
              !allocd_of(s, cls).contains(#[trigger] free_of(s, cls)[i])) &&
          slab_conserved(s, cls)) ==>
            slab_conserved(slab_alloc_pop(s, cls).0, cls)) &&
        ((s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
          0 <= cls < 8 && allocd_of(s, cls).contains(b) &&
          slab_conserved(s, cls)) ==>
            slab_conserved(slab_free(s, b, cls), cls)) &&
        ((s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
          0 <= cls < 8 && chunk_ok && num_blocks >= 1 &&
          free_of(s, cls).len() == 0 &&
          (forall|x: int| allocd_of(s, cls).contains(x) ==> x < s.slab_next) &&
          slab_conserved(s, cls)) ==>
            slab_conserved(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)),
{
    // Pop arm.
    assert((s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
        0 <= cls < 8 && free_of(s, cls).len() > 0 &&
        (forall|i: int| 0 <= i < free_of(s, cls).len() ==>
            !allocd_of(s, cls).contains(#[trigger] free_of(s, cls)[i])) &&
        slab_conserved(s, cls)) ==>
            slab_conserved(slab_alloc_pop(s, cls).0, cls)) by {
        if s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
            0 <= cls < 8 && free_of(s, cls).len() > 0 &&
            (forall|i: int| 0 <= i < free_of(s, cls).len() ==>
                !allocd_of(s, cls).contains(#[trigger] free_of(s, cls)[i])) &&
            slab_conserved(s, cls) {
            slab_alloc_pop_fresh_and_exact(s, cls);
            assert(free_of(s, cls) == s.free[cls]);
            assert(allocd_of(s, cls) == s.allocated[cls]);
            assert(total_of(s, cls) == s.total[cls]);
            assert(slab_conserved(s, cls));
            assert(!allocd_of(s, cls).contains(free_of(s, cls)[0]));
            assert(allocd_of(slab_alloc_pop(s, cls).0, cls).len()
                == allocd_of(s, cls).len() + 1);
            assert(slab_conserved(slab_alloc_pop(s, cls).0, cls));
        }
    }
    // Guarded-free arm.
    assert((s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
        0 <= cls < 8 && allocd_of(s, cls).contains(b) &&
        slab_conserved(s, cls)) ==>
            slab_conserved(slab_free(s, b, cls), cls)) by {
        if s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
            0 <= cls < 8 && allocd_of(s, cls).contains(b) &&
            slab_conserved(s, cls) {
            guarded_free_exact(s, b, cls);
            assert(allocd_of(slab_free(s, b, cls), cls).len()
                == allocd_of(s, cls).len() - 1);
            assert(slab_conserved(slab_free(s, b, cls), cls));
        }
    }
    // Carve arm.
    assert((s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
        0 <= cls < 8 && chunk_ok && num_blocks >= 1 &&
        free_of(s, cls).len() == 0 &&
        (forall|x: int| allocd_of(s, cls).contains(x) ==> x < s.slab_next) &&
        slab_conserved(s, cls)) ==>
            slab_conserved(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls)) by {
        if s.free.len() == 8 && s.allocated.len() == 8 && s.total.len() == 8 &&
            0 <= cls < 8 && chunk_ok && num_blocks >= 1 &&
            free_of(s, cls).len() == 0 &&
            (forall|x: int| allocd_of(s, cls).contains(x) ==> x < s.slab_next) &&
            slab_conserved(s, cls) {
            carve_chunk_fresh_first_block(s, cls, num_blocks, chunk_ok);
            assert(!allocd_of(s, cls).contains(s.slab_next));
            assert(allocd_of(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls).len()
                == allocd_of(s, cls).len() + 1);
            assert(slab_conserved(s, cls));
            assert(slab_conserved(carve_chunk(s, cls, num_blocks, chunk_ok).0, cls));
        }
    }
}

// -----------------------------------------------------------------------------
// Fallback bump region: retained Heap arm — over-aligned large
// layouts only (align > PAGE_SIZE; see large_route), plus the
// chunk-carve source abstracted into slab_next above.
// -----------------------------------------------------------------------------

/// Fallback conservation: allocated + freed + never-issued
/// (`fb_limit() - bump`) is the whole fallback range — the bump
/// allocation converts one never-issued id into an allocated one, the
/// bump free converts allocated into freed; neither creates or destroys
/// ids. (Kernel `Heap` may reuse freed storage; see header.)
pub open spec fn fb_conserved(s: Slab) -> bool {
    s.fb_allocated.len() + s.fb_freed.len() + (fb_limit() - s.bump)
        == fb_limit() - fb_base()
}

/// Fallback bump allocation (models `fallback_alloc` on the
/// retained align > PAGE_SIZE arm): issue `bump` if below the
/// limit, else fail.
pub open spec fn fallback_alloc(s: Slab) -> (Slab, int) {
    if s.bump >= fb_limit() {
        (s, -1)
    } else {
        let b = s.bump;
        let s1 = with_fb_allocated(s, s.fb_allocated.insert(b));
        (with_bump(s1, b + 1), b)
    }
}

/// Guarded fallback free (models `fallback_dealloc`, :39-44, under the
/// free contract — the kernel `Heap::deallocate` itself assumes a valid
/// live pointer and unwraps `NonNull::new(ptr)`): move the id from
/// allocated to freed; `bump` does not rewind in this abstraction.
pub open spec fn fallback_free(s: Slab, b: int) -> Slab {
    if !s.fb_allocated.contains(b) {
        s
    } else {
        let s1 = with_fb_allocated(s, s.fb_allocated.remove(b));
        with_fb_freed(s1, s.fb_freed.insert(b))
    }
}

/// INVARIANT 1d: a fallback allocation below the limit returns the
/// fresh, never-issued id `bump` (`fb_base() <= id < fb_limit()`, not
/// previously allocated), advances `bump` by one, leaves every slab
/// field untouched, and preserves fallback conservation; at the limit
/// it fails as a no-op.
pub proof fn fallback_alloc_fresh_below_limit(s: Slab)
    requires
        fb_base() <= s.bump &&
        (forall|x: int| s.fb_allocated.contains(x) ==> fb_base() <= x < s.bump) &&
        fb_conserved(s),
    ensures
        (s.bump < fb_limit() ==>
            fallback_alloc(s).1 == s.bump &&
            fb_base() <= fallback_alloc(s).1 &&
            fallback_alloc(s).1 < fb_limit() &&
            !s.fb_allocated.contains(fallback_alloc(s).1) &&
            fallback_alloc(s).0.fb_allocated.contains(fallback_alloc(s).1) &&
            fallback_alloc(s).0.bump == s.bump + 1 &&
            fallback_alloc(s).0.fb_freed == s.fb_freed &&
            fallback_alloc(s).0.free == s.free &&
            fallback_alloc(s).0.allocated == s.allocated &&
            fallback_alloc(s).0.total == s.total &&
            fallback_alloc(s).0.slab_next == s.slab_next &&
            (forall|x: int| fallback_alloc(s).0.fb_allocated.contains(x) ==>
                fb_base() <= x < fallback_alloc(s).0.bump) &&
            fallback_alloc(s).0.fb_allocated.len() == s.fb_allocated.len() + 1 &&
            fb_conserved(fallback_alloc(s).0)) &&
        (s.bump >= fb_limit() ==>
            fallback_alloc(s).1 == -1 &&
            fallback_alloc(s).0 == s),
{
    if s.bump < fb_limit() {
        assert(!s.fb_allocated.contains(s.bump));
        assert(fallback_alloc(s).1 == s.bump);
        assert(fallback_alloc(s).0.bump == s.bump + 1);
        assert(fallback_alloc(s).0.fb_allocated == s.fb_allocated.insert(s.bump));
        assert(fallback_alloc(s).0.fb_freed == s.fb_freed);
        assert(fallback_alloc(s).0.free == s.free);
        assert(fallback_alloc(s).0.allocated == s.allocated);
        assert(fallback_alloc(s).0.total == s.total);
        assert(fallback_alloc(s).0.slab_next == s.slab_next);
        assert(fallback_alloc(s).0.fb_allocated.len() == s.fb_allocated.len() + 1);
        assert(fb_conserved(s));
        assert(fb_conserved(fallback_alloc(s).0));
        assert forall|x: int| fallback_alloc(s).0.fb_allocated.contains(x) implies
            fb_base() <= x < fallback_alloc(s).0.bump
        by {
            assert(s.fb_allocated.insert(s.bump).contains(x));
            if x == s.bump {
                assert(fb_base() <= x);
            }
        }
    } else {
        assert(fallback_alloc(s) == (s, -1));
    }
}

/// INVARIANT 2c/3d: a guarded fallback free of an allocated id removes
/// exactly that id from the allocated set into the freed set, without
/// rewinding `bump`, touching slab state, or breaking conservation;
/// freeing an id that is not allocated (a double free, in the guarded
/// model) is a no-op.
pub proof fn fallback_free_exact_and_double_free_noop(s: Slab, b: int)
    requires
        fb_base() <= s.bump &&
        (forall|x: int| s.fb_allocated.contains(x) ==> fb_base() <= x < s.bump) &&
        (forall|x: int| s.fb_allocated.contains(x) ==> !s.fb_freed.contains(x)) &&
        fb_conserved(s),
    ensures
        (s.fb_allocated.contains(b) ==>
            !fallback_free(s, b).fb_allocated.contains(b) &&
            fallback_free(s, b).fb_freed.contains(b) &&
            (forall|x: int| fallback_free(s, b).fb_allocated.contains(x) ==
                (s.fb_allocated.contains(x) && x != b)) &&
            (forall|x: int| fallback_free(s, b).fb_freed.contains(x) ==
                (s.fb_freed.contains(x) || x == b)) &&
            fallback_free(s, b).bump == s.bump &&
            fallback_free(s, b).free == s.free &&
            fallback_free(s, b).allocated == s.allocated &&
            fallback_free(s, b).total == s.total &&
            fallback_free(s, b).slab_next == s.slab_next &&
            (forall|x: int| fallback_free(s, b).fb_allocated.contains(x) ==>
                fb_base() <= x < fallback_free(s, b).bump) &&
            fb_conserved(fallback_free(s, b))) &&
        (!s.fb_allocated.contains(b) ==> fallback_free(s, b) == s),
{
    if s.fb_allocated.contains(b) {
        assert(!s.fb_freed.contains(b));
        assert(fallback_free(s, b).fb_allocated == s.fb_allocated.remove(b));
        assert(fallback_free(s, b).fb_freed == s.fb_freed.insert(b));
        assert(fallback_free(s, b).fb_allocated.len() == s.fb_allocated.len() - 1);
        assert(fallback_free(s, b).fb_freed.len() == s.fb_freed.len() + 1);
        assert(fallback_free(s, b).bump == s.bump);
        assert(fallback_free(s, b).free == s.free);
        assert(fallback_free(s, b).allocated == s.allocated);
        assert(fallback_free(s, b).total == s.total);
        assert(fallback_free(s, b).slab_next == s.slab_next);
        assert(fb_conserved(fallback_free(s, b)));
        assert forall|x: int| fallback_free(s, b).fb_allocated.contains(x) ==
            (s.fb_allocated.contains(x) && x != b)
        by {
            assert(s.fb_allocated.remove(b).contains(x)
                == (s.fb_allocated.contains(x) && x != b));
        }
        assert forall|x: int| fallback_free(s, b).fb_freed.contains(x) ==
            (s.fb_freed.contains(x) || x == b)
        by {
            assert(s.fb_freed.insert(b).contains(x)
                == (s.fb_freed.contains(x) || x == b));
        }
        assert forall|x: int| fallback_free(s, b).fb_allocated.contains(x) implies
            fb_base() <= x < fallback_free(s, b).bump
        by {
            assert(s.fb_allocated.remove(b).contains(x));
            assert(s.fb_allocated.contains(x));
        }
    } else {
        assert(fallback_free(s, b) == s);
    }
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
