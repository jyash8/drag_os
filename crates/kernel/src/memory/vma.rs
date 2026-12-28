use alloc::{sync::Arc, vec::Vec};
use crate::sync::spinlock::SpinLock;
use crate::fs::vfs::OpenFile;

pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;
pub const MAP_SHARED: u64 = 0x01;
pub const MAP_PRIVATE: u64 = 0x02;
pub const MAP_FIXED: u64 = 0x10;
pub const MAP_ANONYMOUS: u64 = 0x20;
/// DragOS-private device-mapping flag (fbtest/dumb-buffer route).
/// Must NOT collide with Linux flag bits (MAP_32BIT is 0x40): bit 31
/// is unused by Linux mmap flags.
pub const MAP_DEVICE: u64 = 0x8000_0000;
pub const MAP_GROWSDOWN: u64 = 0x100;
/// Internal VMA seal bit (Linux `VM_SEALED`). NOT a userspace mmap flag:
/// stripped from user flags at the mmap entry points
/// (`syscalls/mod.rs` mmap choke point, `syscalls/mem.rs` defensively).
/// Bit 32 is above the 32-bit mmap flag space, so it cannot collide with
/// `MAP_DEVICE` (bit 31).
pub const VM_SEALED: u64 = 1 << 32;
/// 2 MiB huge-page span (one PMD entry / 512 4K pages, buddy order 9).
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// Top of the user address space a VMA may describe (the canonical
/// 48-bit user limit; the higher half belongs to the kernel, §16.5).
/// `insert` rejects entries at/above it and `find_gap` never allocates
/// there, so `validate` can assert it as a structural invariant.
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;

#[derive(Clone)]
pub enum VmaKind {
    Anonymous,
    Heap,
    Stack,
    Device { phys: u64 },
    /// System V shared-memory segment attached to this process.
    /// `shmid` keys into the global SHM_TABLE.
    Shm { shmid: i32 },
    File { file: Arc<SpinLock<OpenFile>>, offset: u64 },
    /// Kernel-mapped file (e.g., dynamic interpreter) identified by inode.
    /// No fd needed; data already loaded by kernel. Used for DSO cache.
    MappedFile { inode: u64, offset: u64 },
}

impl core::fmt::Debug for VmaKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Anonymous => write!(f, "Anonymous"),
            Self::Heap => write!(f, "Heap"),
            Self::Stack => write!(f, "Stack"),
            Self::Device { phys } => f.debug_struct("Device").field("phys", phys).finish(),
            Self::Shm { shmid } => f.debug_struct("Shm").field("shmid", shmid).finish(),
            Self::File { offset, .. } => f.debug_struct("File").field("offset", offset).finish(),
            Self::MappedFile { inode, offset } => f.debug_struct("MappedFile").field("inode", inode).field("offset", offset).finish(),
        }
    }
}

impl PartialEq for VmaKind {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (VmaKind::Anonymous, VmaKind::Anonymous) => true,
            (VmaKind::Heap, VmaKind::Heap) => true,
            (VmaKind::Stack, VmaKind::Stack) => true,
            (VmaKind::Device { phys: p1 }, VmaKind::Device { phys: p2 }) => p1 == p2,
            (VmaKind::Shm { shmid: s1 }, VmaKind::Shm { shmid: s2 }) => s1 == s2,
            (VmaKind::File { file: f1, offset: o1 }, VmaKind::File { file: f2, offset: o2 }) => {
                Arc::ptr_eq(f1, f2) && o1 == o2
            }
            (VmaKind::MappedFile { inode: i1, offset: o1 }, VmaKind::MappedFile { inode: i2, offset: o2 }) => {
                i1 == i2 && o1 == o2
            }
            _ => false,
        }
    }
}
impl Eq for VmaKind {}

#[derive(Debug, Clone)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub prot: u64,
    pub flags: u64,
    pub kind: VmaKind,
}

impl Vma {
    pub fn contains(&self, addr: u64) -> bool {
        (self.start..self.end).contains(&addr)
    }

    /// True iff this VMA carries the internal seal bit (`mseal(2)`).
    pub fn is_sealed(&self) -> bool {
        self.flags & VM_SEALED != 0
    }

    /// True iff a 2 MiB huge page may be installed for a write fault at
    /// `addr` in this VMA (first cut, `memory/space.rs`): `addr` is the
    /// 2 MiB-aligned chunk base, the whole chunk lies inside this single
    /// VMA, the mapping is private anonymous memory (never file/cache/
    /// device/shared/shm/stack/heap), not grow-down, and prot allows
    /// READ|WRITE. Any doubt returns false and the caller falls back to
    /// the existing 4K demand path.
    pub fn huge_chunk_eligible(&self, addr: u64) -> bool {
        let chunk = addr & !(HUGE_PAGE_SIZE - 1);
        addr == chunk
            && chunk >= self.start
            && chunk
                .checked_add(HUGE_PAGE_SIZE)
                .map_or(false, |end| end <= self.end)
            && self.kind == VmaKind::Anonymous
            && (self.flags & MAP_SHARED) == 0
            && (self.flags & MAP_GROWSDOWN) == 0
            && (self.prot & PROT_READ) != 0
            && (self.prot & PROT_WRITE) != 0
    }
}

/// Advance a File/MappedFile/Device kind's offset by `delta` bytes (the
/// piece's start relative to the original VMA start). Split pieces MUST
/// carry adjusted offsets — keeping the original offset maps the wrong
/// file pages (the bug demand_probe's split case exposed).
fn shifted_kind(kind: &VmaKind, delta: u64) -> VmaKind {
    match kind {
        VmaKind::File { file, offset } => VmaKind::File {
            file: file.clone(),
            offset: offset.saturating_add(delta),
        },
        VmaKind::MappedFile { inode, offset } => VmaKind::MappedFile {
            inode: *inode,
            offset: offset.saturating_add(delta),
        },
        VmaKind::Device { phys } => VmaKind::Device {
            phys: phys.saturating_add(delta),
        },
        other => other.clone(),
    }
}

/// True iff `v` may be coalesced onto `last` (the previously emitted piece)
/// without changing what either half maps. Adjacency, protection, flags and
/// kind identity are necessary, and only kinds with no backing identity are
/// merged at all: a `File`/`MappedFile`/`Device` VMA's kind pins the *first*
/// piece's offset/phys, so a merged span would claim that backing for the
/// tail (offset continuity is not provable from kind equality alone), and
/// each `Shm` attach is its own identity (`shmdt` matches `v.start`), so
/// coalescing two attaches of one segment loses the second attach and leaks
/// its `nattch` reference.
fn mergeable(last: &Vma, v: &Vma) -> bool {
    if last.end != v.start
        || last.prot != v.prot
        || last.flags != v.flags
        || last.kind != v.kind
    {
        return false;
    }
    matches!(
        (&last.kind, &v.kind),
        (VmaKind::Anonymous, VmaKind::Anonymous) | (VmaKind::Heap, VmaKind::Heap)
    )
}

#[derive(Debug, Default, Clone)]
pub struct VmaList {
    pub vmas: Vec<Vma>,
}

impl VmaList {
    pub fn has_heap(&self) -> bool {
        self.vmas.iter().any(|v| v.kind == VmaKind::Heap)
    }

    pub fn heap_mut(&mut self) -> Option<&mut Vma> {
        self.vmas.iter_mut().find(|v| v.kind == VmaKind::Heap)
    }

    pub fn find(&self, addr: u64) -> Option<&Vma> {
        // VMAs are kept sorted by start and disjoint (validate()
        // enforces it on every mutation), so the only candidate is the
        // last entry whose start is <= addr.
        let pos = self.vmas.partition_point(|v| v.start <= addr);
        if pos == 0 {
            return None;
        }
        let v = &self.vmas[pos - 1];
        if v.contains(addr) { Some(v) } else { None }
    }

    /// First free gap of `len` bytes at or after `start` (VMAs are
    /// sorted by start), bounded by the user VA top. Linux mmap
    /// gap-search shape: the old pure bump allocator marched
    /// mmap_base monotonically into occupied high reservations
    /// (e.g. SpiderMonkey's 1GiB JIT reserve) and then failed EVERY
    /// subsequent mmap with ENOMEM (jemalloc abort in Firefox).
    pub fn find_gap(&self, start: u64, len: u64) -> Option<u64> {
        let mut cand = start;
        for v in &self.vmas {
            if v.end <= cand {
                continue;
            }
            if v.start > cand && v.start - cand >= len {
                return Some(cand);
            }
            cand = v.end;
            if cand.checked_add(len).map_or(true, |e| e > USER_TOP) {
                return None;
            }
        }
        if cand.checked_add(len).map_or(true, |e| e > USER_TOP) {
            None
        } else {
            Some(cand)
        }
    }

    /// Gap search from `start`, wrapping once to the low range.
    /// Caller must hold the VMA lock across find+insert so the gap
    /// cannot be taken by a concurrent mmap.
    pub fn find_range(&self, start: u64, len: u64) -> Option<u64> {
        self.find_gap(start, len)
            .or_else(|| self.find_gap(0x1_0000, len))
    }

    /// True iff [start,end) is fully covered by VMAs (sorted by start).
    /// Shared by mprotect/msync/madvise/mseal coverage checks; the
    /// former `mem.rs::range_covered` loop now delegates here.
    /// An empty range is vacuously covered (Linux treats a zero-length
    /// mprotect/mseal as success); an inverted one is not a range.
    pub fn covers(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return start == end;
        }
        let mut cur = start;
        for v in &self.vmas {
            if v.end <= cur {
                continue;
            }
            if v.start > cur {
                return false;
            }
            cur = cur.max(v.end);
            if cur >= end {
                return true;
            }
        }
        cur >= end
    }

    /// True iff any VMA overlapping [start,end) is sealed (Linux
    /// `can_modify_mm` for a whole range). An empty range is never
    /// sealed, and neither is an inverted one (which overlaps nothing).
    pub fn range_sealed(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return false;
        }
        self.vmas
            .iter()
            .any(|v| v.start < end && start < v.end && v.is_sealed())
    }

    /// Seal exactly [start,end); the caller has proved `covers`.
    /// Splits at the boundaries, shifting file/device kind offsets like
    /// `mprotect_range`. Idempotent (`VM_SEALED` OR is a no-op on
    /// already-sealed pieces), matching Linux `mseal(2)`; adjacent
    /// sealed pieces are deliberately not merged (bounded fragmentation:
    /// at most 2 extra VMAs per call).
    pub fn seal_range(&mut self, start: u64, end: u64) {
        // Empty/inverted range: no VMA can be in [start,end), and the
        // general loop would split a spanning VMA into zero-length pieces.
        if start >= end {
            return;
        }
        let mut out = Vec::with_capacity(self.vmas.len() + 2);
        for v in self.vmas.drain(..) {
            if v.end <= start || v.start >= end {
                out.push(v);
                continue;
            }
            if v.start < start {
                out.push(Vma { end: start, ..v.clone() });
            }
            let m_start = v.start.max(start);
            let m_end = v.end.min(end);
            let kind = shifted_kind(&v.kind, m_start - v.start);
            out.push(Vma {
                start: m_start,
                end: m_end,
                kind,
                flags: v.flags | VM_SEALED,
                ..v.clone()
            });
            if v.end > end {
                let kind = shifted_kind(&v.kind, end - v.start);
                out.push(Vma { start: end, end: v.end, kind, ..v });
            }
        }
        self.vmas = out;
        self.validate();
    }

    pub fn insert(&mut self, vma: Vma) -> Result<(), ()> {
        // A VMA is a non-empty half-open range inside user space: empty or
        // inverted entries break every scan, and an entry reaching past
        // USER_TOP names memory the CPU can never touch (non-canonical)
        // while teardown still walks it.
        if vma.start >= vma.end || vma.end > USER_TOP {
            return Err(());
        }

        if self
            .vmas
            .iter()
            .any(|v| v.start < vma.end && vma.start < v.end)
        {
            return Err(());
        }

        let pos = self
            .vmas
            .iter()
            .position(|v| v.start > vma.start)
            .unwrap_or(self.vmas.len());
        self.vmas.insert(pos, vma);
        self.validate();
        Ok(())
    }

    pub fn mprotect_range(&mut self, start: u64, end: u64, prot: u64) -> bool {
        fn push_merged(vmas: &mut Vec<Vma>, v: Vma) {
            if let Some(last) = vmas.last_mut() {
                if mergeable(last, &v) {
                    last.end = v.end;
                    return;
                }
            }
            vmas.push(v);
        }

        // Empty/inverted range: nothing to change; the loop below would
        // otherwise split a spanning VMA into zero-length pieces.
        if start >= end {
            return false;
        }

        let mut new_vmas = Vec::with_capacity(self.vmas.len() + 2);
        let mut changed = false;
        for v in self.vmas.drain(..) {
            if v.end <= start || v.start >= end {
                push_merged(&mut new_vmas, v);
                continue;
            }
            let o_start = v.start.max(start);
            let o_end = v.end.min(end);
            if o_start <= v.start && v.end <= o_end {
                push_merged(&mut new_vmas, Vma { prot, ..v });
            } else {
                if v.start < o_start {
                    push_merged(&mut new_vmas, Vma { end: o_start, ..v.clone() });
                }
                if o_start > v.start {
                    let kind = shifted_kind(&v.kind, o_start - v.start);
                    push_merged(
                        &mut new_vmas,
                        Vma { start: o_start, end: o_end, prot, kind, ..v.clone() },
                    );
                } else {
                    push_merged(&mut new_vmas, Vma { start: o_start, end: o_end, prot, ..v.clone() });
                }
                if v.end > o_end {
                    let kind = shifted_kind(&v.kind, o_end - v.start);
                    push_merged(&mut new_vmas, Vma { start: o_end, kind, ..v });
                }
            }
            changed = true;
        }
        self.vmas = new_vmas;
        self.validate();
        changed
    }

    /// Remove every byte in [start,end), splitting VMAs at the boundaries.
    /// Returns the removed pieces. Each returned piece carries the original
    /// VMA's `kind` (base offset/phys, not shifted to the piece): the only
    /// consumer that inspects it is the device branch of `sys_munmap`,
    /// which needs `Device.phys` as the dumb-buffer *identity*, i.e. the
    /// buffer base, not the piece's offset into it.
    pub fn remove_range(&mut self, start: u64, end: u64) -> Vec<Vma> {
        // Empty/inverted range: remove nothing. An inverted range arises in
        // callers that compute `addr + len` without an overflow check
        // (e.g. `sys_munmap`'s `align_up(addr + len)` wraps in release); the
        // loop below would split a spanning VMA into two OVERLAPPING kept
        // pieces plus an inverted "removed" piece, silently corrupting the
        // table every later lookup assumes is sorted and disjoint.
        if start >= end {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let mut keep = Vec::with_capacity(self.vmas.len());
        for v in self.vmas.drain(..) {
            if v.end <= start || v.start >= end {
                keep.push(v);
            } else if start <= v.start && v.end <= end {
                removed.push(v);
            } else {
                if v.start < start {
                    keep.push(Vma { end: start, ..v.clone() });
                }
                if v.end > end {
                    let offset_delta = end - v.start;
                    let kind = match &v.kind {
                        VmaKind::File { file, offset } => VmaKind::File {
                            file: file.clone(),
                            offset: offset.saturating_add(offset_delta),
                        },
                        VmaKind::MappedFile { inode, offset } => VmaKind::MappedFile {
                            inode: *inode,
                            offset: offset.saturating_add(offset_delta),
                        },
                        VmaKind::Device { phys } => VmaKind::Device {
                            phys: phys.saturating_add(offset_delta),
                        },
                        other => other.clone(),
                    };
                    keep.push(Vma {
                        start: end,
                        kind,
                        ..v.clone()
                    });
                }
                removed.push(Vma {
                    start: v.start.max(start),
                    end: v.end.min(end),
                    ..v
                });
            }
        }
        self.vmas = keep;
        self.validate();
        removed
    }

    /// Debug-only structural validation of the VMA table (AGENTS §16.13
    /// shape: the table is the single source every fault lookup trusts):
    /// entries are non-empty, sorted by start, pairwise non-overlapping,
    /// and inside the user address space. Called after every mutation of
    /// `self.vmas` in this file, so silent corruption of the invariants
    /// every scan (`find`, `find_gap`, `covers`, `range_sealed`) assumes
    /// panics at the mutation that produced it instead of surfacing as a
    /// wrong-or-missing VMA on a later user fault.
    ///
    /// Enabled under `debug_assertions`, the `diag` feature, or the kernel
    /// test harness; a no-op in a plain release build (the struct is
    /// `pub`, so callers can run it explicitly too).
    #[cfg(any(debug_assertions, feature = "diag", test))]
    #[track_caller]
    pub fn validate(&self) {
        // Name the mutating caller in every violation message: with one
        // validate() after each mutation, the panic site IS the culprit.
        let site = core::panic::Location::caller();
        for (i, v) in self.vmas.iter().enumerate() {
            assert!(
                v.start < v.end,
                "VmaList: entry {} is empty or inverted: [{:#x}, {:#x}) at {}:{}",
                i,
                v.start,
                v.end,
                site.file(),
                site.line()
            );
            assert!(
                v.end <= USER_TOP,
                "VmaList: entry {} ends above USER_TOP: [{:#x}, {:#x}) at {}:{}",
                i,
                v.start,
                v.end,
                site.file(),
                site.line()
            );
            if i > 0 {
                let prev = &self.vmas[i - 1];
                assert!(
                    prev.end <= v.start,
                    "VmaList: entry {} [{:#x}, {:#x}) overlaps or precedes entry {} [{:#x}, {:#x}) at {}:{}",
                    i - 1,
                    prev.start,
                    prev.end,
                    i,
                    v.start,
                    v.end,
                    site.file(),
                    site.line()
                );
            }
        }
    }

    /// Release-build no-op: validation is debug-only, the calls stay in
    /// the sources unconditionally so no mutation site can drift.
    #[cfg(not(any(debug_assertions, feature = "diag", test)))]
    #[inline(always)]
    pub fn validate(&self) {}
}

/// Per-process memory-management state (Ferrite `Mm` shape): the VMA table
/// under its OWN lock, separate from `Process`. Fault-path readers
/// (demand snapshot/reverify, COW checks) take `vmas` directly under the
/// mm-read lock they already hold — never `process.lock()` — so a fault
/// can neither spin-fail on process-lock contention nor re-enter it.
/// Mutators take mm-write first, then `process.lock()` (for non-VMA
/// fields), then this lock: order mm_lock -> process.lock() -> vmas.
/// `Arc<Mm>` is shared by all threads of a process (mirrored onto each
/// `Thread` at construction, stashed for fault paths like `mm_lock`);
/// exec swaps in a fresh `Mm` so in-flight faults on the old table stay
/// memory-safe against the captured Arc.
pub struct Mm {
    pub vmas: SpinLock<VmaList>,
}

impl Mm {
    pub fn new_empty() -> alloc::sync::Arc<Mm> {
        alloc::sync::Arc::new(Mm {
            vmas: SpinLock::new(VmaList::default()),
        })
    }

    pub fn from_table(table: VmaList) -> alloc::sync::Arc<Mm> {
        alloc::sync::Arc::new(Mm {
            vmas: SpinLock::new(table),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn anon(start: u64, end: u64) -> Vma {
        Vma {
            start,
            end,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE,
            kind: VmaKind::Anonymous,
        }
    }

    #[test_case]
    fn insert_rejects_inverted() {
        let mut l = VmaList::default();
        assert!(l.insert(anon(0x2000, 0x1000)).is_err());
    }

    #[test_case]
    fn insert_rejects_overlap() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x3000)).unwrap();
        assert!(l.insert(anon(0x2000, 0x4000)).is_err());
        assert!(l.insert(anon(0x0, 0x2000)).is_err());
        // Adjacent, non-overlapping is fine.
        assert!(l.insert(anon(0x3000, 0x4000)).is_ok());
    }

    #[test_case]
    fn insert_sorts_by_start() {
        let mut l = VmaList::default();
        l.insert(anon(0x8000, 0x9000)).unwrap();
        l.insert(anon(0x1000, 0x2000)).unwrap();
        l.insert(anon(0x4000, 0x5000)).unwrap();
        assert_eq!(l.vmas.iter().map(|v| v.start).collect::<Vec<_>>(),
                   vec![0x1000, 0x4000, 0x8000]);
    }

    #[test_case]
    fn contains_and_find() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x5000)).unwrap();
        assert!(l.find(0x1000).is_some());
        assert!(l.find(0x4fff).is_some());
        assert!(l.find(0x5000).is_none(), "end-exclusive");
        // contains() is half-open too
        let v = l.vmas[0].clone();
        assert!(v.contains(0x1000) && !v.contains(0x5000));
    }

    #[test_case]
    fn has_heap_after_heap_insert() {
        let mut l = VmaList::default();
        assert!(!l.has_heap());
        l.insert(Vma { start: 0x1000, end: 0x2000, prot: 0, flags: 0, kind: VmaKind::Heap }).unwrap();
        assert!(l.has_heap());
        assert_eq!(l.heap_mut().unwrap().start, 0x1000);
    }

    #[test_case]
    fn mprotect_partial_split() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x10000)).unwrap();
        assert!(l.mprotect_range(0x4000, 0x8000, PROT_READ));
        assert_eq!(l.vmas.len(), 3);
        assert_eq!(l.vmas[0].start, 0x1000); assert_eq!(l.vmas[0].end, 0x4000);
        assert_eq!(l.vmas[1].start, 0x4000); assert_eq!(l.vmas[1].end, 0x8000);
        assert_eq!(l.vmas[1].prot, PROT_READ);
        assert_eq!(l.vmas[2].start, 0x8000); assert_eq!(l.vmas[2].end, 0x10000);
    }

    #[test_case]
    fn mprotect_merges_adjacent_same_prot() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x2000)).unwrap();
        l.insert(anon(0x2000, 0x4000)).unwrap();
        l.insert(anon(0x4000, 0x5000)).unwrap();
        assert_eq!(l.vmas.len(), 3, "all inserted separately");
        // Same prot across adjacent VMAs coalesces into a single merged region.
        l.mprotect_range(0x1000, 0x5000, PROT_READ | PROT_WRITE);
        assert_eq!(l.vmas.len(), 1);
        assert_eq!(l.vmas[0].start, 0x1000);
        assert_eq!(l.vmas[0].end, 0x5000);
    }

    #[test_case]
    fn remove_middle_splits() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x10000)).unwrap();
        let removed = l.remove_range(0x3000, 0x4000);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].start, 0x3000);
        assert_eq!(removed[0].end, 0x4000);
        assert_eq!(l.vmas.len(), 2);
        assert_eq!(l.vmas[0].end, 0x3000);
        assert_eq!(l.vmas[1].start, 0x4000);
        assert!(l.find(0x3500).is_none());
        assert!(l.find(0x2fff).is_some());
    }

    #[test_case]
    fn remove_whole_vma() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x2000)).unwrap();
        let removed = l.remove_range(0x1000, 0x2000);
        assert_eq!(removed.len(), 1);
        assert!(l.vmas.is_empty());
    }

    #[test_case]
    fn huge_eligible_aligned_inside() {
        let mut l = VmaList::default();
        l.insert(anon(0x20_0000, 0x60_0000)).unwrap();
        let v = &l.vmas[0];
        assert!(v.huge_chunk_eligible(0x20_0000), "chunk base, fully inside");
        assert!(v.huge_chunk_eligible(0x40_0000), "second chunk");
        assert!(!v.huge_chunk_eligible(0x21_0000), "unaligned fault addr");
        assert!(!v.huge_chunk_eligible(0x60_0000), "chunk past end");
    }

    #[test_case]
    fn huge_eligible_rejections() {
        let base = || Vma {
            start: 0x20_0000,
            end: 0x60_0000,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            kind: VmaKind::Anonymous,
        };
        // Chunk straddling the VMA end.
        let mut v = base();
        v.end = 0x20_0000 + HUGE_PAGE_SIZE - 0x1000;
        assert!(!v.huge_chunk_eligible(0x20_0000), "straddles end");
        // Chunk starting before the VMA.
        let mut v = base();
        v.start = 0x20_1000;
        assert!(!v.huge_chunk_eligible(0x20_0000), "starts before VMA");
        // Shared / growdown / non-RW prot / non-anon kinds.
        let mut v = base();
        v.flags |= MAP_SHARED;
        assert!(!v.huge_chunk_eligible(0x20_0000), "shared");
        let mut v = base();
        v.flags |= MAP_GROWSDOWN;
        assert!(!v.huge_chunk_eligible(0x20_0000), "growdown");
        let mut v = base();
        v.prot = PROT_READ;
        assert!(!v.huge_chunk_eligible(0x20_0000), "read-only prot");
        let mut v = base();
        v.prot = PROT_WRITE;
        assert!(!v.huge_chunk_eligible(0x20_0000), "write-only prot");
        let mut v = base();
        v.kind = VmaKind::Heap;
        assert!(!v.huge_chunk_eligible(0x20_0000), "heap kind excluded");
        let mut v = base();
        v.kind = VmaKind::MappedFile { inode: 7, offset: 0 };
        assert!(!v.huge_chunk_eligible(0x20_0000), "file-backed excluded");
    }

    #[test_case]
    fn remove_noop_outside() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x2000)).unwrap();
        assert!(l.remove_range(0x3000, 0x4000).is_empty());
        assert_eq!(l.vmas.len(), 1);
    }

    #[test_case]
    fn seal_range_splits_and_is_idempotent() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x10000)).unwrap();
        assert!(l.covers(0x1000, 0x10000));
        assert!(!l.covers(0x1000, 0x11000));
        assert!(!l.range_sealed(0x1000, 0x10000));
        l.seal_range(0x4000, 0x8000);
        assert_eq!(l.vmas.len(), 3, "seal splits at both boundaries");
        assert!(!l.vmas[0].is_sealed());
        assert!(l.vmas[1].is_sealed());
        assert!(!l.vmas[2].is_sealed());
        assert_eq!((l.vmas[1].start, l.vmas[1].end), (0x4000, 0x8000));
        assert!(l.range_sealed(0x3000, 0x5000), "partial overlap");
        assert!(!l.range_sealed(0x1000, 0x4000), "end-exclusive");
        // Idempotent: sealing the same range again changes nothing.
        l.seal_range(0x4000, 0x8000);
        assert_eq!(l.vmas.len(), 3);
        assert!(l.vmas[1].is_sealed());
        // Whole-range seal does not merge neighbours.
        l.seal_range(0x1000, 0x10000);
        assert!(l.vmas.iter().all(|v| v.is_sealed()));
    }

    #[test_case]
    fn insert_rejects_above_user_top() {
        let mut l = VmaList::default();
        assert!(l.insert(anon(USER_TOP - 0x1000, USER_TOP)).is_ok());
        assert!(l.insert(anon(USER_TOP, USER_TOP + 0x1000)).is_err());
        assert!(
            l.insert(anon(USER_TOP - 0x3000, USER_TOP + 0x1000)).is_err(),
            "entry straddling USER_TOP rejected"
        );
        // Zero-length entries are rejected too (no VMA is ever empty).
        assert!(l.insert(anon(0x1000, 0x1000)).is_err());
        l.validate();
    }

    #[test_case]
    fn empty_and_inverted_ranges_are_noops() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x9000)).unwrap();
        let prot = l.vmas[0].prot;
        // sys_munmap/mmap compute `addr + len` without an overflow check:
        // a wrapped sum reaches these methods as start > end.
        assert!(l.remove_range(0x4000, 0x4000).is_empty());
        assert!(l.remove_range(0x5000, 0x4000).is_empty());
        assert!(!l.mprotect_range(0x4000, 0x4000, PROT_READ));
        assert!(!l.mprotect_range(0x5000, 0x4000, PROT_READ));
        l.seal_range(0x4000, 0x4000);
        l.seal_range(0x5000, 0x4000);
        assert_eq!(l.vmas.len(), 1, "no split, no zero-length piece");
        assert_eq!((l.vmas[0].start, l.vmas[0].end), (0x1000, 0x9000));
        assert_eq!(l.vmas[0].prot, prot);
        assert!(!l.vmas[0].is_sealed());
        l.validate();
    }

    #[test_case]
    fn inverted_remove_range_cannot_corrupt_list() {
        let mut l = VmaList::default();
        l.insert(anon(0x2000, 0x4000)).unwrap();
        // Without the guard: keep [0x2000,0x3000) + [0x1000,0x4000) (overlap,
        // unsorted) and an inverted "removed" piece.
        assert!(l.remove_range(0x3000, 0x1000).is_empty());
        assert_eq!(l.vmas.len(), 1);
        assert_eq!((l.vmas[0].start, l.vmas[0].end), (0x2000, 0x4000));
        assert!(l.find(0x3000).is_some());
        l.validate();
    }

    #[test_case]
    fn remove_range_split_keeps_halves_and_shifts_tail() {
        let mut l = VmaList::default();
        l.insert(Vma {
            start: 0x1000,
            end: 0x9000,
            prot: PROT_READ,
            flags: MAP_PRIVATE,
            kind: VmaKind::MappedFile { inode: 7, offset: 0x5000 },
        })
        .unwrap();
        let removed = l.remove_range(0x3000, 0x5000);
        assert_eq!(removed.len(), 1);
        assert_eq!((removed[0].start, removed[0].end), (0x3000, 0x5000));
        assert_eq!(l.vmas.len(), 2);
        assert_eq!(
            (l.vmas[0].start, l.vmas[0].end, l.vmas[0].prot, l.vmas[0].flags),
            (0x1000, 0x3000, PROT_READ, MAP_PRIVATE)
        );
        assert_eq!((l.vmas[1].start, l.vmas[1].end), (0x5000, 0x9000));
        match &l.vmas[1].kind {
            VmaKind::MappedFile { inode, offset } => {
                assert_eq!(*inode, 7);
                assert_eq!(*offset, 0x5000 + 0x4000, "tail offset shifted by split delta");
            }
            _ => panic!("tail kind lost"),
        }
        l.validate();
    }

    #[test_case]
    fn mprotect_split_shifts_offsets_and_keeps_prot() {
        let mut l = VmaList::default();
        l.insert(Vma {
            start: 0x1000,
            end: 0x9000,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE,
            kind: VmaKind::MappedFile { inode: 3, offset: 0x100 },
        })
        .unwrap();
        assert!(l.mprotect_range(0x3000, 0x7000, PROT_READ));
        assert_eq!(l.vmas.len(), 3);
        let off = |v: &Vma| match &v.kind {
            VmaKind::MappedFile { offset, .. } => *offset,
            _ => panic!("kind lost"),
        };
        assert_eq!(off(&l.vmas[0]), 0x100);
        assert_eq!(off(&l.vmas[1]), 0x100 + 0x2000);
        assert_eq!(off(&l.vmas[2]), 0x100 + 0x6000);
        assert_eq!(l.vmas[0].prot, PROT_READ | PROT_WRITE);
        assert_eq!(l.vmas[1].prot, PROT_READ);
        assert_eq!(l.vmas[2].prot, PROT_READ | PROT_WRITE);
        l.validate();
    }

    #[test_case]
    fn mprotect_never_merges_backed_kinds() {
        // File-backed pieces stay separate even with continuous offsets: a
        // merged VMA would pin the first piece's offset for the whole span.
        let mut l = VmaList::default();
        l.insert(Vma { start: 0x1000, end: 0x2000, prot: 3, flags: 0, kind: VmaKind::MappedFile { inode: 1, offset: 0x100 } }).unwrap();
        l.insert(Vma { start: 0x2000, end: 0x3000, prot: 3, flags: 0, kind: VmaKind::MappedFile { inode: 1, offset: 0x1100 } }).unwrap();
        l.mprotect_range(0x8000, 0x9000, 3); // no-op range still re-emits every VMA
        assert_eq!(l.vmas.len(), 2, "file-backed pieces stay separate");
        l.validate();
    }

    #[test_case]
    fn mprotect_never_merges_distinct_backings() {
        let mut l = VmaList::default();
        // Adjacent device VMAs of the SAME physical buffer: merging would
        // make the second half claim the first half's phys.
        l.insert(Vma { start: 0x1000, end: 0x2000, prot: 3, flags: MAP_PRIVATE, kind: VmaKind::Device { phys: 0x9000 } }).unwrap();
        l.insert(Vma { start: 0x2000, end: 0x3000, prot: 3, flags: MAP_PRIVATE, kind: VmaKind::Device { phys: 0x9000 } }).unwrap();
        // Adjacent attaches of one shm segment: merging loses the second
        // attach's identity (shmdt matches v.start) and its nattch ref.
        l.insert(Vma { start: 0x3000, end: 0x4000, prot: 3, flags: MAP_SHARED, kind: VmaKind::Shm { shmid: 5 } }).unwrap();
        l.insert(Vma { start: 0x4000, end: 0x5000, prot: 3, flags: MAP_SHARED, kind: VmaKind::Shm { shmid: 5 } }).unwrap();
        l.mprotect_range(0x8000, 0x9000, 3);
        assert_eq!(l.vmas.len(), 4);
        assert_eq!(l.vmas[2].start, 0x3000);
        assert_eq!(l.vmas[3].start, 0x4000);
    }

    #[test_case]
    fn covers_boundary_and_empty_semantics() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x2000)).unwrap();
        l.insert(anon(0x2000, 0x4000)).unwrap();
        assert!(l.covers(0x1000, 0x4000));
        assert!(l.covers(0x1800, 0x2800));
        assert!(!l.covers(0x1000, 0x4001), "end beyond last VMA");
        assert!(!l.covers(0x0fff, 0x2000), "start before first VMA");
        assert!(l.covers(0x2500, 0x2500), "empty range is vacuously covered");
        assert!(l.covers(0x5000, 0x5000), "even outside a VMA");
        assert!(!l.covers(0x4000, 0x2000), "inverted range is not covered");
    }

    #[test_case]
    fn range_sealed_boundary_and_empty_semantics() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x5000)).unwrap();
        l.seal_range(0x2000, 0x3000);
        assert!(l.range_sealed(0x2000, 0x2001));
        assert!(l.range_sealed(0x1000, 0x3000), "partial overlap");
        assert!(!l.range_sealed(0x1000, 0x2000), "end-exclusive");
        assert!(!l.range_sealed(0x3000, 0x4000), "start-exclusive");
        assert!(!l.range_sealed(0x2500, 0x2500), "empty range is never sealed");
        assert!(!l.range_sealed(0x4000, 0x3000), "inverted range is never sealed");
    }

    #[test_case]
    fn find_gap_skips_occupied_bounds_and_wraps() {
        let mut l = VmaList::default();
        l.insert(anon(0x1000, 0x3000)).unwrap();
        l.insert(anon(0x5000, 0x7000)).unwrap();
        assert_eq!(l.find_gap(0x1000, 0x1000), Some(0x3000));
        assert_eq!(l.find_gap(0x2000, 0x1000), Some(0x3000));
        assert_eq!(l.find_gap(0x3000, 0x2000), Some(0x3000));
        assert_eq!(l.find_gap(0x3000, 0x2001), Some(0x7000));
        // Exhausting the top makes find_range wrap once to the low range.
        assert_eq!(l.find_range(USER_TOP - 0x1000, 0x2000), Some(0x1_0000));
        // u64 wraparound is a failure, never a wrapped-around address.
        assert_eq!(l.find_gap(USER_TOP - 0x1000, u64::MAX), None);
        assert_eq!(l.find_gap(u64::MAX & !0xfff, 0x1000), None);
    }
}
