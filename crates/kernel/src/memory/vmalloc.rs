//! Virtually-contiguous kernel memory from individual frames
//! (Ferrite `mm/vmalloc.rs` adaptation), eagerly mapped.
//!
//! VA window `0xffffffffc0000000..0xfffffffff8000000` (896MiB; sized
//! so two whole-executable loader buffers can overlap a teardown):
//! inside
//! the kernel half (so kernel mappings stay valid in every address
//! space via the shared high-half PML4 entries), clear of the kernel
//! image (~0xffffffff80000000..0xffffffff81000000), the loadable-module
//! window (0xffffffffa0000000) and HHDM (0xffff800000000000).
//!
//! Eager: `vmalloc` reserves VA, allocates one frame per data page,
//! zeroes it and installs the mapping immediately (PRESENT |
//! WRITABLE | GLOBAL | NO_EXECUTE). A failed allocation unwinds
//! every frame and the VA range and returns NULL -- OOM is a clean
//! failure at the call site instead of a kernel-mode page fault
//! later (PANIC class). There is no demand-fill fault path.
//!
//! The side-table registry (`Space::live`, va -> live-range record:
//! data pages + diag owner stamp) is kept for range-length recovery
//! in `vfree` and for the `diag_live_pages`/`diag_live_hist` OOM
//! snapshot.
//!
//! Lock order: `SPACE` is a leaf side-table lock. It is held only
//! for brief lookup/insert/remove/coalesce, never across frame or
//! page-table allocation, mm-lock acquisition, or TLB shootdowns --
//! so it cannot invert mm -> ptl -> FRAME_ALLOCATOR (see the ptl
//! lock-order note in `space.rs`). Frame ownership of an installed
//! page is its PTE refcount (the buddy owner ref at alloc IS the one
//! PTE ref, AGENTS.md §16.10), and `vfree` recovers present frames
//! from the PTEs via `space::unmap_user_range`. `vfree` holds mm
//! WRITE (when a process context exists) across that call per its
//! contract; kernel ranges live in the shared high-half tables, so
//! cross-mm exclusion is registry removal -- a touch concurrent with
//! `vfree` is caller UB, as in Linux.
//!
//! Recycling: VA ranges return to a coalescing free list for reuse
//! on `vfree`, released only after the range is unmapped and its
//! frames flushed/freed, so a reused VA can never alias pages still
//! being torn down. Each allocation carries one unmapped guard page
//! after its data (Ferrite shape) — retained: the guard page is
//! never mapped, so touching it faults unresolvably.
//!
//! The top of the window (`STACK_ARENA_BASE..END`) is a separate
//! fixed-slot arena for kernel stacks (`alloc_stack`/`free_stack`):
//! Linux's CONFIG_VMAP_STACK shape with the guard page *below* the
//! downward-growing stack. The general allocator never hands out
//! those VAs (`VMALLOC_TOP`).

use alloc::collections::BTreeMap;

use shared::memory::address::{PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

use crate::sync::spinlock::SpinLock;

pub const BASE: u64 = 0xffff_ffff_c000_0000;
pub const END: u64 = 0xffff_ffff_f800_0000;

// ── Stack arena (CONFIG_VMAP_STACK shape) ────────────────────────────
//
// Kernel stacks are virtually-mapped slots with an unmapped guard page
// directly below the lowest mapped byte, so a stack overflow faults on
// the guard instead of silently corrupting whatever allocation precedes
// the stack (the live-stack corruption class of AGENTS.md §16.11). A
// slot, ascending:
//
//     [ guard (P=0) ][ slack ][ ... usable ... ]   top
//
// The canary word sits at the slack page's base, i.e. exactly
// `top - KERNEL_STACK_SIZE - STACK_GUARD_SLACK` -- the address
// `debug_journal_dispatch` reads -- so the §16.11 canary contract is
// unchanged: a shallow overrun trips the canary, a deeper one faults on
// the guard, and neither can reach a neighbouring allocation.

/// Guard page(s) at the bottom of every slot; never mapped.
pub const STACK_SLOT_GUARD_PAGES: u64 = 1;
/// Sacrificial slack page directly above the guard (holds the canary
/// at its base; must match `tasks::STACK_GUARD_SLACK`).
pub const STACK_SLOT_SLACK_PAGES: u64 = 1;
/// Usable stack pages (must match `tasks::KERNEL_STACK_SIZE`).
pub const STACK_SLOT_USABLE_PAGES: u64 = 16;
/// Pages mapped per slot: slack + usable (guard excluded).
pub const STACK_SLOT_MAPPED_PAGES: u64 = STACK_SLOT_SLACK_PAGES + STACK_SLOT_USABLE_PAGES;
/// Slot stride: guard + mapped pages.
pub const STACK_SLOT_STRIDE: u64 = (STACK_SLOT_GUARD_PAGES + STACK_SLOT_MAPPED_PAGES) * PAGE_SIZE;
/// Slots in the arena. Exhaustion falls back to the old heap allocation
/// (see `tasks::alloc_kernel_stack`), so this is a tuning knob, not a
/// hard thread limit.
pub const STACK_SLOTS: usize = 1024;
pub const STACK_ARENA_BYTES: u64 = STACK_SLOT_STRIDE * STACK_SLOTS as u64;
pub const STACK_ARENA_BASE: u64 = END - STACK_ARENA_BYTES;

const _: () = assert!(STACK_SLOTS <= u16::MAX as usize);

/// General vmalloc allocations stop here: the arena owns the rest.
const VMALLOC_TOP: u64 = STACK_ARENA_BASE;

/// TEMP-DIAG (OOM owner attribution): category of a live vmalloc
/// range. The default comes from the immediate caller's source file
/// (`vmalloc` is `#[track_caller]` in diag builds); a caller that
/// knows its owner better can refine it with [`tag_range`].
///
/// `ExecScratch`/`PageTable` have no direct vmalloc caller in the tree
/// today: exec scratch reaches vmalloc through the slab's large-layout
/// arm (`slab.rs`), so it classifies as `HeapBlock` -- identify it at
/// OOM by the largest range's size (one Chromium image ~= 83,788
/// pages), or wire an explicit tag from exec.rs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmallocTag {
    PageTable = 0,
    HeapBlock = 1,
    ExecScratch = 2,
    Other = 3,
}

pub const VMALLOC_TAG_KINDS: usize = 4;

/// One live vmalloc range: requested data pages plus the diag owner
/// stamp. `tick` is `crate::time::TICKS` at allocation (ms since boot;
/// 0 during early boot). No tid: reading the current thread takes the
/// per-CPU lock (`current_thread` clones a Thread), which is not safe
/// to introduce into every heap allocation (IRQ-context allocators).
#[derive(Clone, Copy, Debug)]
struct LiveRange {
    pages: u64,
    tag: VmallocTag,
    tick: u64,
}

struct Space {
    next: u64,
    /// va -> live range record (pages + diag owner stamp). The
    /// discriminator between a vmalloc demand placeholder and an
    /// anon demand placeholder (see header).
    live: BTreeMap<u64, LiveRange>,
    /// Free VA ranges: va -> total pages (data + guard), coalesced.
    free: BTreeMap<u64, u64>,
}

static SPACE: SpinLock<Space> = SpinLock::named(
    "VMALLOC",
    Space {
        next: BASE,
        live: BTreeMap::new(),
        free: BTreeMap::new(),
    },
);

pub fn is_vmalloc(va: u64) -> bool {
    (BASE..END).contains(&va)
}

/// TEMP-DIAG (T6 OOM snapshot): live vmalloc data pages and range
/// count, or None when the space lock is held. Never blocks: this runs
/// on the [buddy-empty] path. Delete after the FF audit.
pub fn diag_live_pages() -> Option<(u64, usize)> {
    SPACE.try_lock().map(|s| {
        (
            s.live.values().map(|r| r.pages).sum::<u64>(),
            s.live.len(),
        )
    })
}

/// TEMP-DIAG (OOM owner attribution): per-tag histogram of live
/// vmalloc ranges plus the largest range's stamp.
#[derive(Clone, Copy)]
pub struct VmallocHist {
    /// Data pages per `VmallocTag` (index = tag as usize).
    pub pages: [u64; VMALLOC_TAG_KINDS],
    /// Range count per `VmallocTag`.
    pub ranges: [u64; VMALLOC_TAG_KINDS],
    /// Largest live range: data pages, tag, base VA, allocation tick.
    pub max_pages: u64,
    pub max_tag: VmallocTag,
    pub max_va: u64,
    pub max_tick: u64,
}

/// TEMP-DIAG: snapshot the live-range histogram, or None when the
/// space lock is held (never blocks -- OOM path). Relaxed reads of
/// fields under the SPACE lock; the lock itself orders them.
pub fn diag_live_hist() -> Option<VmallocHist> {
    SPACE.try_lock().map(|s| {
        let mut h = VmallocHist {
            pages: [0; VMALLOC_TAG_KINDS],
            ranges: [0; VMALLOC_TAG_KINDS],
            max_pages: 0,
            max_tag: VmallocTag::Other,
            max_va: 0,
            max_tick: 0,
        };
        for (&va, r) in s.live.iter() {
            let i = r.tag as usize;
            h.pages[i] += r.pages;
            h.ranges[i] += 1;
            if r.pages > h.max_pages {
                h.max_pages = r.pages;
                h.max_tag = r.tag;
                h.max_va = va;
                h.max_tick = r.tick;
            }
        }
        h
    })
}

/// TEMP-DIAG: refine the owner tag of a live vmalloc range. No-op for
/// foreign pointers (not currently in the live registry).
pub fn tag_range(p: *mut u8, tag: VmallocTag) {
    let mut s = SPACE.lock();
    if let Some(r) = s.live.get_mut(&(p as u64)) {
        r.tag = tag;
    }
}

/// TEMP-DIAG: default owner tag from the immediate caller's file.
#[cfg(feature = "diag")]
fn classify_vmalloc(loc: &core::panic::Location<'_>) -> VmallocTag {
    let f = loc.file();
    if f.ends_with("memory/slab.rs") {
        VmallocTag::HeapBlock
    } else if f.ends_with("memory/space.rs") {
        VmallocTag::PageTable
    } else if f.ends_with("exec.rs") {
        VmallocTag::ExecScratch
    } else {
        VmallocTag::Other
    }
}

fn n_pages_hint(va: u64) -> bool {
    is_vmalloc(va)
}

/// Take a VA range of `n` data pages + 1 guard page: first fit from
/// the free list (splitting the remainder back), else bump `next`.
fn take_va(s: &mut Space, n: u64) -> Option<u64> {
    let need = n + 1;
    let mut hit: Option<(u64, u64)> = None;
    for (&va, &len) in s.free.iter() {
        if len >= need {
            hit = Some((va, len));
            break;
        }
    }
    if let Some((va, len)) = hit {
        s.free.remove(&va);
        if len > need {
            s.free.insert(va + need * PAGE_SIZE, len - need);
        }
        return Some(va);
    }
    let va = s.next;
    // Never bump into the stack arena (VMALLOC_TOP): its slots are
    // managed by `alloc_stack`, not the general free list.
    if va + need * PAGE_SIZE > VMALLOC_TOP {
        return None;
    }
    s.next += need * PAGE_SIZE;
    Some(va)
}

/// Return a VA range (data pages + guard) to the free list, merging
/// with adjacent ranges on both sides.
fn release_va(s: &mut Space, va: u64, n: u64) {
    let mut start = va;
    let mut end = va + (n + 1) * PAGE_SIZE;
    if let Some(&next_len) = s.free.get(&end) {
        s.free.remove(&end);
        end += next_len * PAGE_SIZE;
    }
    if let Some((&pva, &plen)) = s.free.range(..va).next_back() {
        if pva + plen * PAGE_SIZE == va {
            s.free.remove(&pva);
            start = pva;
        }
    }
    s.free.insert(start, (end - start) / PAGE_SIZE);
}

/// Reserve `len` bytes of virtually-contiguous, writable kernel
/// memory with a guard page after the run, backed eagerly by
/// individually-allocated, zeroed frames. Returns null on VA
/// exhaustion, frame OOM, or if a mapping cannot be installed; a
/// failed call rolls back every frame and the VA range (nothing is
/// left mapped and no later fault can be blamed for it).
#[cfg_attr(feature = "diag", track_caller)]
pub fn vmalloc(len: usize) -> Option<*mut u8> {
    let n = len.div_ceil(PAGE_SIZE as usize) as u64;
    if n == 0 {
        return None;
    }
    // Owner stamp for the OOM histogram: caller-file default in diag
    // builds, plus the allocation tick (no locks taken here; the
    // SPACE lock below must stay a leaf).
    #[cfg(feature = "diag")]
    let tag = classify_vmalloc(core::panic::Location::caller());
    #[cfg(not(feature = "diag"))]
    let tag = VmallocTag::Other;
    #[cfg(feature = "diag")]
    let tick = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    #[cfg(not(feature = "diag"))]
    let tick = 0;
    let va = {
        let mut s = SPACE.lock();
        let va = match take_va(&mut s, n) {
            Some(v) => v,
            None => {
                // TEMP-DIAG (chromium 2nd-exec 343MB rescue fail):
                // dump window state at VA exhaustion.
                crate::dprintln!(
                    "[vmalloc-fail] take_va len={} next={:#x} live={:?} free={:?}",
                    n, s.next, s.live, s.free
                );
                return None;
            }
        };
        s.live.insert(va, LiveRange { pages: n, tag, tick });
        va
    };
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::GLOBAL
        | PageTableFlags::NO_EXECUTE;
    let mut alloc = crate::memory::LockedFrameAllocator;
    let mut mapper =
        crate::memory::space::mapper_for(<crate::arch::Current as crate::arch::Arch>::root());
    let mut mapped: u64 = 0;
    while mapped < n {
        let page = va + mapped * PAGE_SIZE;
        let Ok(frame) = alloc.alloc_pages(1, PAGE_SIZE) else {
            break;
        };
        // SAFETY: `frame` is freshly allocated and HHDM-mapped
        // (AGENTS.md §16.5); it is unpublished until `map_4k`
        // below, so zeroing cannot race any accessor.
        unsafe {
            core::ptr::write_bytes(
                (frame.0 + phys_offset) as *mut u8,
                0,
                PAGE_SIZE as usize,
            );
        }
        if mapper
            .map_4k(&mut alloc, VirtAddr(page), frame, flags)
            .is_err()
        {
            alloc.dealloc_pages(frame, 1);
            break;
        }
        mapped += 1;
    }
    if mapped != n {
        // TEMP-DIAG: eager mapping failed mid-range.
        crate::dprintln!(
            "[vmalloc-fail] eager va={:#x} len={} mapped={}",
            va, n, mapped
        );
        // Roll back: the VA was never handed out, so no fault or
        // access can race this teardown; local invlpg is the only
        // flush needed (no other core ever saw the mapping).
        for i in 0..mapped {
            let page = va + i * PAGE_SIZE;
            if let Some(entry) =
                crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset)
            {
                let frame = entry.address();
                entry.clear();
                crate::memory::space::invlpg(page);
                alloc.dealloc_pages(frame, 1);
            }
        }
        let mut s = SPACE.lock();
        s.live.remove(&va);
        release_va(&mut s, va, n);
        return None;
    }
    Some(va as *mut u8)
}

/// Free a `vmalloc` allocation (foreign pointers are ignored):
/// unmaps the data range (present pages are collected by
/// `unmap_user_range` from their PTEs), flushes TLBs on all cores,
/// frees the collected frames, and returns the VA range (with guard
/// page) to the coalescing free list — last, so reuse cannot alias
/// the teardown.
pub fn vfree(p: *mut u8) {
    let va = p as u64;
    // Claim the range first: registry removal means a concurrent
    // touch of this VA is caller UB (as in Linux) from here on.
    let Some(live) = SPACE.lock().live.remove(&va) else {
        // TEMP-DIAG: foreign/double vfree of a large VA would strand
        // its window range; name it.
        if n_pages_hint(va) {
            crate::dprintln!("[vmalloc-free-NOOP] va={:#x}", va);
        }
        return;
    };
    let n = live.pages;
    if n >= 1024 {
        static NVF: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NVF.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 30 {
            crate::dprintln!(
                "[vmalloc-free] va={:#x} pages={} tag={:?} tick={}",
                va,
                n,
                live.tag,
                live.tick
            );
        }
    }
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let end = va + n * PAGE_SIZE;
    // Pages that are present right now need a cross-core TLB flush
    // Pages that are present right now need a cross-core TLB flush
    // before their frames are freed. A concurrent touch of this VA
    // during `vfree` is caller UB (as in Linux); the registry claim
    // above is what makes that contract enforceable.
    let mut present_vas: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    for page in (va..end).step_by(PAGE_SIZE as usize) {
        if crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset)
            .map_or(false, |e| e.is_present())
        {
            present_vas.push(page);
        }
    }
    // mm WRITE across the unmap, per `unmap_user_range`'s contract
    // (same pattern as `destroy_address_space_with_vmas`); absent
    // in boot/kernel context, where there is no per-process mm to
    // exclude. No FRAME_ALLOCATOR/`process.lock()` is held here
    // (AGENTS.md §1 mm corollary). The guard is dropped before the
    // shootdowns below so fault handlers are not stalled on them.
    let to_free = {
        let mm_arc = crate::memory::space::fault_mm_lock_arc();
        let _mm_guard = mm_arc.as_ref().map(|l| l.write());
        crate::memory::space::unmap_user_range(va, end, phys_offset)
    };
    // Flush-before-free on all cores: these are GLOBAL kernel
    // entries, which survive CR3-reload flushes, hence the per-page
    // invlpg shootdown (`unmap_user_range` already invlpg'd the
    // local CPU).
    let mut flush_ok = true;
    for &page in &present_vas {
        flush_ok &= crate::smp::flush_tlb_page(page);
    }
    if !flush_ok {
        // Frozen target may retain a stale GLOBAL entry (survives
        // CR3 reloads): leak the frames and never release the VA
        // instead of freeing under it (audit H4).
        crate::dprintln!(
            "[vmalloc-free] flush incomplete va={:#x}: leaking {} frame(s)",
            va,
            to_free.len()
        );
        return;
    }
    crate::memory::space::free_frame_batch(&to_free);
    // VA back to the coalescing free list LAST (see header).
    {
        let mut s = SPACE.lock();
        release_va(&mut s, va, n);
    }
}

// ── Stack arena implementation ───────────────────────────────────────

/// Fixed-slot stack arena state. A slot is either live (mapped, owned by
/// a thread) or somewhere in the free FIFO ring.
struct StackArena {
    /// FIFO ring of free slot indices, oldest at `head`, newest at
    /// `head + len`. A freed slot goes to the tail, so it is handed out
    /// again only after every slot ahead of it: a stale stack pointer
    /// from a dead thread lands in an unmapped slot (fault) instead of
    /// aliasing a fresh thread's live stack.
    ring: [u16; STACK_SLOTS],
    head: u16,
    len: u16,
    /// One bit per slot: mapped and owned by a live stack.
    live: [u64; STACK_SLOTS / 64],
}

/// Initial ring: every slot free, in index order.
const fn stack_ring_init() -> [u16; STACK_SLOTS] {
    let mut r = [0u16; STACK_SLOTS];
    let mut i = 0;
    while i < STACK_SLOTS {
        r[i] = i as u16;
        i += 1;
    }
    r
}

static STACKS: SpinLock<StackArena> = SpinLock::named(
    "STACK_ARENA",
    StackArena {
        ring: stack_ring_init(),
        head: 0,
        len: STACK_SLOTS as u16,
        live: [0; STACK_SLOTS / 64],
    },
);

impl StackArena {
    fn live_test(&self, slot: usize) -> bool {
        self.live[slot / 64] & (1u64 << (slot % 64)) != 0
    }

    fn live_set(&mut self, slot: usize, v: bool) {
        if v {
            self.live[slot / 64] |= 1u64 << (slot % 64);
        } else {
            self.live[slot / 64] &= !(1u64 << (slot % 64));
        }
    }

    /// Pop the oldest free slot and mark it live.
    fn pop(&mut self) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let slot = self.ring[self.head as usize] as usize;
        self.head = ((self.head as usize + 1) % STACK_SLOTS) as u16;
        self.len -= 1;
        self.live_set(slot, true);
        Some(slot)
    }

    /// Push a slot to the tail (FIFO: reused last) and mark it free.
    fn push(&mut self, slot: usize) {
        debug_assert!((slot as u16 as usize) == slot && (self.len as usize) < STACK_SLOTS);
        self.live_set(slot, false);
        let tail = (self.head as usize + self.len as usize) % STACK_SLOTS;
        self.ring[tail] = slot as u16;
        self.len += 1;
    }

    /// Claim a live slot for freeing: false means it was not live
    /// (double free / foreign top).
    fn claim_free(&mut self, slot: usize) -> bool {
        if !self.live_test(slot) {
            return false;
        }
        self.live_set(slot, false);
        true
    }
}

#[inline]
pub fn stack_slot_base(slot: usize) -> u64 {
    STACK_ARENA_BASE + slot as u64 * STACK_SLOT_STRIDE
}

#[inline]
pub fn stack_slot_top(slot: usize) -> u64 {
    stack_slot_base(slot) + STACK_SLOT_STRIDE
}

/// Slot index for a stack top returned by [`alloc_stack`]. Exact-match on
/// the stride grid: a heap-fallback top never satisfies it (its offset
/// from the arena base is not a stride multiple).
pub fn stack_slot_of_top(top: u64) -> Option<usize> {
    let off = top.checked_sub(STACK_ARENA_BASE)?;
    if off == 0 || off % STACK_SLOT_STRIDE != 0 {
        return None;
    }
    let idx = off / STACK_SLOT_STRIDE;
    if idx > STACK_SLOTS as u64 {
        return None;
    }
    Some((idx - 1) as usize)
}

pub fn is_stack_top(top: u64) -> bool {
    stack_slot_of_top(top).is_some()
}

/// Slot whose bottom guard page contains `addr`, if any. Used by the
/// #DF overflow diagnostic (`tasks::report_stack_overflow`).
pub fn stack_guard_slot(addr: u64) -> Option<usize> {
    let off = addr.checked_sub(STACK_ARENA_BASE)?;
    if off >= STACK_ARENA_BYTES {
        return None;
    }
    if off % STACK_SLOT_STRIDE >= STACK_SLOT_GUARD_PAGES * PAGE_SIZE {
        return None;
    }
    Some((off / STACK_SLOT_STRIDE) as usize)
}

/// Root the arena's mappings are installed in.
///
/// `KERNEL_CR3` is captured once in early boot (`lib.rs`) before threads or
/// APs exist; before that the running root IS the kernel root being built
/// (the first `alloc_kernel_stack` runs from `init_bsp`, before the
/// capture). The read is a plain static read: written once on the BSP.
fn kernel_root() -> PhysAddr {
    // SAFETY: single-writer-once static; this reads it after or before the
    // one boot write, never concurrently with it (APs start later).
    let k = unsafe { crate::arch::x86_64::cpu::KERNEL_CR3 };
    if k.0 != 0 {
        k
    } else {
        <crate::arch::Current as crate::arch::Arch>::root()
    }
}

/// Allocate one kernel stack from the arena: claim a slot, map
/// `STACK_SLOT_MAPPED_PAGES` freshly zeroed frames RW kernel (non-user,
/// NX, global) above the slot's guard page, which stays unmapped.
/// Returns the stack top, or `None` when the arena is exhausted or a
/// frame/mapping allocation failed (every mapped page is rolled back).
pub fn alloc_stack() -> Option<u64> {
    let slot = STACKS.lock().pop()?;
    let base = stack_slot_base(slot);
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::GLOBAL
        | PageTableFlags::NO_EXECUTE;
    let mut alloc = crate::memory::LockedFrameAllocator;
    let mut mapper = crate::memory::space::mapper_for(kernel_root());
    let mut mapped: u64 = 0;
    while mapped < STACK_SLOT_MAPPED_PAGES {
        let page = base + (STACK_SLOT_GUARD_PAGES + mapped) * PAGE_SIZE;
        let Ok(frame) = alloc.alloc_pages(1, PAGE_SIZE) else {
            break;
        };
        // SAFETY: `frame` is freshly allocated and HHDM-mapped
        // (AGENTS.md §16.5); the VA is not installed in any page table
        // until `map_4k` below, so zeroing cannot race an accessor.
        unsafe {
            core::ptr::write_bytes(
                (frame.0 + phys_offset) as *mut u8,
                0,
                PAGE_SIZE as usize,
            );
        }
        if mapper
            .map_4k(&mut alloc, VirtAddr(page), frame, flags)
            .is_err()
        {
            alloc.dealloc_pages(frame, 1);
            break;
        }
        mapped += 1;
    }
    if mapped != STACK_SLOT_MAPPED_PAGES {
        // Roll back. The VA was never handed out, so only a local invlpg is
        // needed (no other core can have cached these translations).
        for i in 0..mapped {
            let page = base + (STACK_SLOT_GUARD_PAGES + i) * PAGE_SIZE;
            if let Some(entry) =
                crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset)
            {
                let frame = entry.address();
                entry.clear();
                crate::memory::space::invlpg(page);
                alloc.dealloc_pages(frame, 1);
            }
        }
        STACKS.lock().push(slot);
        crate::dprintln!("[stack-arena] alloc failed slot={} mapped={}", slot, mapped);
        return None;
    }
    Some(stack_slot_top(slot))
}

/// Free a stack returned by [`alloc_stack`]: claim the slot, unmap its
/// mapped pages, flush every core's TLB for the range, return the frames,
/// then push the slot to the FIFO tail. A flush that cannot be confirmed
/// leaks the slot and its frames (AGENTS H4 policy: never free under a
/// possibly-stale translation).
pub fn free_stack(top: u64) {
    let Some(slot) = stack_slot_of_top(top) else {
        return;
    };
    {
        let mut s = STACKS.lock();
        if !s.claim_free(slot) {
            crate::dprintln!("[stack-arena] free of non-live slot={} top={:#x}", slot, top);
            return;
        }
    }
    let base = stack_slot_base(slot);
    let start = base + STACK_SLOT_GUARD_PAGES * PAGE_SIZE;
    let end = base + STACK_SLOT_STRIDE;
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    // No mm lock: this is a kernel range in the shared high half, and
    // exclusion is the slot claim above (`unmap_kernel_range` contract).
    let to_free = crate::memory::space::unmap_kernel_range(start, end, phys_offset);
    if !crate::smp::flush_tlb_range(start, end) {
        crate::dprintln!(
            "[stack-arena] flush incomplete slot={} top={:#x}: leaking {} frame(s)",
            slot,
            top,
            to_free.len()
        );
        return;
    }
    crate::memory::space::free_frame_batch(&to_free);
    STACKS.lock().push(slot);
}

/// Boot selftest: alloc/write/read/free roundtrip. The writes land
/// in already-mapped pages (eager install); the reads verify both
/// the written bytes and the zero fill of the untouched offset.
pub fn selftest() {
    let Some(p) = vmalloc(8192) else {
        crate::dprintln!("[vmalloc] SELFTEST FAIL alloc");
        return;
    };
    if !is_vmalloc(p as u64) {
        crate::dprintln!("[vmalloc] SELFTEST FAIL range");
        vfree(p);
        return;
    }
    // SAFETY: p is a fresh zeroed 2-page vmalloc block.
    unsafe {
        *p = 0xAB;
        *p.add(4096) = 0xCD;
        let ok = *p == 0xAB && *p.add(4096) == 0xCD && *p.add(1) == 0;
        vfree(p);
        crate::dprintln!("[vmalloc] selftest {}", if ok { "OK" } else { "FAIL data" });
    }
    // Stack arena roundtrip: alloc, write the top and the canary page's
    // neighbour, read back, free. The guard page itself is not touched
    // (it must fault); the layout checks are the slot arithmetic.
    let Some(top) = alloc_stack() else {
        crate::dprintln!("[stack-arena] SELFTEST FAIL alloc");
        return;
    };
    let slot = stack_slot_of_top(top);
    let ok = slot.is_some()
        && stack_guard_slot(top - STACK_SLOT_STRIDE).is_some()
        && stack_guard_slot(top - 1).is_none();
    // SAFETY: the mapped slot range is [top - STACK_SLOT_MAPPED_PAGES*PAGE, top);
    // both written addresses lie inside it, 8-aligned.
    unsafe {
        let a = (top - 8) as *mut u64;
        let b = (top - STACK_SLOT_MAPPED_PAGES * PAGE_SIZE) as *mut u64;
        a.write_volatile(0x5A5A_1234_5678_9ABC);
        b.write_volatile(0xCBA9_8765_4321_A5A5);
        let data_ok = a.read_volatile() == 0x5A5A_1234_5678_9ABC
            && b.read_volatile() == 0xCBA9_8765_4321_A5A5;
        free_stack(top);
        crate::dprintln!(
            "[stack-arena] selftest {} slot={:?}",
            if ok && data_ok { "OK" } else if !ok { "FAIL layout" } else { "FAIL data" },
            slot
        );
    }
}
