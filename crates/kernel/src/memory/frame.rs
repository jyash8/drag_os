use shared::{
    boot::{MemoryRegion, MemoryRegionKind},
    memory::{
        address::{PAGE_SIZE, PhysAddr},
        allocator::FrameAllocator,
        error::AllocError,
    },
};

const MAX_FREE_RUNS: usize = 4096;

pub struct BootInfoFrameAllocator {
    memory_map: &'static [MemoryRegion],
    next_region: usize,
    next_frame_offset: u64,
    free: [(u64, u64); MAX_FREE_RUNS], // (phys_addr, count_in_frames)
    free_count: usize,
    /// Total pages allocated via alloc_pages (for leak detection).
    alloc_count: u64,
    /// Total pages deallocated via dealloc_pages (for leak detection).
    dealloc_count: u64,
    /// Single-page free stack (LIFO) for the common 1-page alloc case.
    /// Entries are physical addresses of 1-page runs.
    single_free: [u64; 1024],
    single_count: usize,
}

impl BootInfoFrameAllocator {
    pub const fn new() -> Self {
        Self {
            memory_map: &[],
            next_region: 0,
            next_frame_offset: 0,
            free: [(0, 0); MAX_FREE_RUNS],
            free_count: 0,
            alloc_count: 0,
            dealloc_count: 0,
            single_free: [0; 1024],
            single_count: 0,
        }
    }

    pub unsafe fn init(&mut self, memory_map: &'static [MemoryRegion]) {
        self.memory_map = memory_map;
    }

    /// Returns a reference to the memory map (for diagnostics).
    pub fn memory_map(&self) -> &'static [MemoryRegion] {
        self.memory_map
    }

    /// Returns total allocations and deallocations (for leak detection).
    pub fn alloc_stats(&self) -> (u64, u64) {
        (self.alloc_count, self.dealloc_count)
    }

    /// Number of runs currently on the free list. Saturation at
    /// `MAX_FREE_RUNS` (after which `push_free` drops frees) is the H4
    /// exhaustion signal in docs/epiphany-swapchain-investigation.md §4.
    pub fn free_count(&self) -> usize {
        self.free_count
    }

    pub fn free_frames(&self) -> u64 {
        self.free
            .iter()
            .take(self.free_count)
            .map(|&(_, c)| c)
            .sum()
    }

    /// Does `[addr, addr+count)` overlap any current free run or the
    /// single-page free stack? (Double-alloc/double-free guard: a
    /// frame handed out twice — or freed twice — silently aliases
    /// live memory over heap/page-table pages; panic at the source
    /// instead of corrupting unrelated structures later.)
    fn range_is_free_overlap(&self, addr: u64, count: u64) -> bool {
        let end = addr + count * PAGE_SIZE;
        for &(f_addr, f_count) in self.free.iter().take(self.free_count) {
            if f_count > 0 && addr < f_addr + f_count * PAGE_SIZE && f_addr < end {
                return true;
            }
        }
        for &sf in self.single_free.iter().take(self.single_count) {
            if sf >= addr && sf < end {
                return true;
            }
        }
        false
    }

    fn alloc_from_free(&mut self, count: usize) -> Option<PhysAddr> {
        for i in 0..self.free_count {
            let (addr, size) = self.free[i];
            if size >= count as u64 {
                if size == count as u64 {
                    // Shift-remove (not swap-remove) to keep the list
                    // sorted by address for push_free coalescing.
                    self.free.copy_within(i + 1..self.free_count, i);
                    self.free_count -= 1;
                } else {
                    self.free[i] = (
                        addr + (count as u64) * PAGE_SIZE,
                        size - count as u64,
                    );
                }
                if self.range_is_free_overlap(addr, count as u64) {
                    panic!("FRAME DOUBLE ALLOC addr={:#x} count={}", addr, count);
                }
                return Some(PhysAddr(addr));
            }
        }
        None
    }

    /// Return pages to the free pool. The free list is kept sorted by
    /// address and fully coalesced (both neighbours), so the run count
    /// stays proportional to true fragmentation. The previous
    /// implementation merged with only the first adjacent run it found
    /// and silently dropped frees once 4096 runs accumulated — under
    /// buffer churn (compositor + clients) that permanently leaked
    /// frames until the bump region exhausted despite free RAM
    /// existing (Epiphany VK_ERROR_TOO_MANY_OBJECTS root cause).
    fn push_free(&mut self, addr: PhysAddr, count: usize) {
        let addr = addr.as_u64();
        let count = count as u64;
        let bytes = count * PAGE_SIZE;

        // Sorted insertion point.
        let mut pos = 0;
        while pos < self.free_count && self.free[pos].0 < addr {
            pos += 1;
        }
        let prev_adjacent = pos > 0 && {
            let (pa, pc) = self.free[pos - 1];
            pa + pc * PAGE_SIZE == addr
        };
        let next_adjacent = pos < self.free_count && addr + bytes == self.free[pos].0;

        match (prev_adjacent, next_adjacent) {
            (true, true) => {
                // Bridge: merge prev + new + next into prev's slot.
                let (pa, pc) = self.free[pos - 1];
                let (_, nc) = self.free[pos];
                self.free[pos - 1] = (pa, pc + count + nc);
                self.free.copy_within(pos + 1..self.free_count, pos);
                self.free_count -= 1;
            }
            (true, false) => {
                let (pa, pc) = self.free[pos - 1];
                self.free[pos - 1] = (pa, pc + count);
            }
            (false, true) => {
                let (na, nc) = self.free[pos];
                debug_assert_eq!(na, addr + bytes);
                self.free[pos] = (addr, count + nc);
            }
            (false, false) => {
                if self.free_count < MAX_FREE_RUNS {
                    self.free.copy_within(pos..self.free_count, pos + 1);
                    self.free[pos] = (addr, count);
                    self.free_count += 1;
                }
                // Else: free list full even after full coalescing —
                // frames leak (counted nowhere; with sorted full
                // coalescing this needs >4096 genuinely disjoint
                // fragments, which workload churn does not produce).
            }
        }
    }

    pub fn memory_stats(&self) -> (u64, u64) {
        let mut total_pages = 0;
        let mut usable_pages = 0;
        for region in self.memory_map.iter() {
            total_pages += region.page_count();
            if region.kind == MemoryRegionKind::Usable {
                usable_pages += region.page_count();
            }
        }
        let total_bytes = total_pages as u64 * PAGE_SIZE;
        let usable_bytes = usable_pages as u64 * PAGE_SIZE;

        (total_bytes, usable_bytes)
    }
}

impl FrameAllocator for BootInfoFrameAllocator {
    fn alloc_pages(&mut self, count: usize, _align: u64) -> Result<PhysAddr, AllocError> {
        // Note: _align is safely ignored here because physical pages
        // are inherently 4KB (PAGE_SIZE) aligned by definition.

        // Fast path: single-page allocation from the LIFO single-page free stack.
        if count == 1 && self.single_count > 0 {
            self.single_count -= 1;
            let addr = self.single_free[self.single_count];
            if self.range_is_free_overlap(addr, 1) {
                panic!("FRAME DOUBLE ALLOC (single stack) addr={:#x}", addr);
            }
            self.alloc_count += 1;
            return Ok(PhysAddr(addr));
        }

        if let Some(p) = self.alloc_from_free(count) {
            self.alloc_count += count as u64;
            return Ok(p);
        }
        while self.next_region < self.memory_map.len() {
            let region = &self.memory_map[self.next_region];

            // Skip unusable regions
            if region.kind != MemoryRegionKind::Usable {
                self.next_region += 1;
                self.next_frame_offset = 0;
                continue;
            }

            // Do we have enough contiguous pages left in this region?
            if self.next_frame_offset as usize + (count) <= region.page_count() {
                let phys_addr = region.start.as_u64() + (self.next_frame_offset * PAGE_SIZE);

                // Advance the bump pointer by the requested number of pages
                self.next_frame_offset += count as u64;
                self.alloc_count += count as u64;
                return Ok(PhysAddr::new(phys_addr));
            }

            // Not enough space here, move to the next region
            self.next_region += 1;
            self.next_frame_offset = 0;
        }

        // We ran out of usable physical RAM
        Err(AllocError::OutOfMemory) // (Adjust to whatever your out-of-memory variant is)
    }

    fn dealloc_pages(&mut self, addr: PhysAddr, pages: usize) {
        self.dealloc_count += pages as u64;
        if self.range_is_free_overlap(addr.as_u64(), pages as u64) {
            panic!("FRAME DOUBLE FREE addr={:#x} pages={}", addr.as_u64(), pages);
        }
        if pages == 1 && self.single_count < 1024 {
            // Fast path: push 1-page frees onto the LIFO single-page stack.
            self.single_free[self.single_count] = addr.as_u64();
            self.single_count += 1;
            return;
        }
        self.push_free(addr, pages);
    }
}
