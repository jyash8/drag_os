//! Minimal modern-transport virtio driver: one split virtqueue, polling.
//! Virtio spec 1.2: PCI transport (4.1), block device (5.2).
pub mod blk;
pub mod gpu;
pub mod net;

use core::{
    ptr::{read_volatile, write_volatile},
    sync::atomic::{fence, AtomicBool, Ordering},
};

use shared::{
    boot::boot_info::HHDM_BASE,
    memory::{
        address::{PAGE_SIZE, PhysAddr, VirtAddr},
        allocator::FrameAllocator,
    },
};

use crate::{
    arch::x86_64::pci::PciAddress,
    memory::FRAME_ALLOCATOR,
};

pub const VIRTIO_VENDOR_ID: u16 = 0x1AF4;
pub const VIRTIO_DEVICE_BLOCK: u16 = 0x1042; // modern
pub const VIRTIO_DEVICE_BLOCK_LEGACY: u16 = 0x1001; // transitional
pub const VIRTIO_DEVICE_NET: u16 = 0x1041; // modern
pub const VIRTIO_DEVICE_NET_LEGACY: u16 = 0x1000; // transitional

const CAP_ID_VNDR: u8 = 0x09;
const CAP_COMMON_CFG: u8 = 1;
const CAP_NOTIFY_CFG: u8 = 2;
#[allow(dead_code)]
const CAP_ISR_CFG: u8 = 3;
const CAP_DEVICE_CFG: u8 = 4;

const REG_DEVICE_FEATURE_SELECT: u32 = 0;
const REG_DEVICE_FEATURE: u32 = 4;
const REG_DRIVER_FEATURE_SELECT: u32 = 8;
const REG_DRIVER_FEATURE: u32 = 12;
const REG_DEVICE_STATUS: u32 = 20;
const REG_QUEUE_SELECT: u32 = 22;
const REG_QUEUE_SIZE: u32 = 24;
const REG_QUEUE_ENABLE: u32 = 28;
const REG_QUEUE_NOTIFY_OFF: u32 = 30;
const REG_QUEUE_DESC: u32 = 32;
const REG_QUEUE_DRIVER: u32 = 40;
const REG_QUEUE_DEVICE: u32 = 48;

const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;

/// First PFN at/above 4 GiB: DMA blocks must lie in `[0, DMA32_MAX_PFN)`.
const DMA32_MAX_PFN: u64 = (1u64 << 32) / PAGE_SIZE;

/// Set once the below-4GiB fast path has missed and logged its fallback.
static DMA32_FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);

/// Allocate `pages` physically-contiguous buddy pages for DMA,
/// preferring a pow2 block wholly below 4 GiB
/// (`BootInfoFrameAllocator::alloc_in_range`, Ferrite parity).
///
/// Below-4GiB matters where a consumer truncates DMA addresses to
/// 32 bits (e.g. `VirtQueue::new`'s queue-register writes) and for
/// any future legacy/transitional device with a 32-bit DMA mask;
/// modern virtio descriptors carry full u64 addresses. At <=4 GiB
/// of RAM this is inert (every frame qualifies); on larger hosts
/// it keeps DMA bases representable. Falls back to unconstrained
/// `alloc_pages` on a range miss (logged once) so exhaustion
/// below 4 GiB degrades to the previous behaviour instead of
/// failing allocations that above-4GiB RAM could satisfy.
///
/// `alloc_in_range` is order-based (pow2, order <= MAX_ORDER) and
/// marks the whole pow2 block allocated, where `alloc_pages(count)`
/// marks only `count` pages; larger requests keep the
/// `alloc_pages` path (incl. its MAX_ORDER pair assembly).
/// `DmaBuf` has no free path today, so nothing to re-balance; a
/// future drop freeing `pages` stays block-symmetric
/// (`dealloc_pages` frees `ceil_pow2(pages)`), with only the pow2
/// tail's ALLOC meta and `alloc_count` stats differing.
fn alloc_dma_pages(pages: usize) -> Option<PhysAddr> {
    if pages == 0 {
        return None;
    }
    let mut guard = FRAME_ALLOCATOR.lock();
    if pages <= (1usize << crate::memory::frame::MAX_ORDER) {
        let mut order = 0usize;
        while (1usize << order) < pages {
            order += 1;
        }
        if let Ok(phys) = guard.alloc_in_range(order, 0, DMA32_MAX_PFN) {
            return Some(phys);
        }
        if !DMA32_FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
            crate::dprintln!(
                "[dma] no below-4GiB block for {} pages; unconstrained fallback",
                pages
            );
        }
    }
    guard.alloc_pages(pages, PAGE_SIZE).ok()
}

/// Physically-contiguous DMA buffer, reached through the HHDM mapping.
pub struct DmaBuf {
    phys: PhysAddr,
    virt: VirtAddr,
    len: usize,
}

impl DmaBuf {
    pub fn new(bytes: usize) -> Option<Self> {
        let pages = bytes.div_ceil(PAGE_SIZE as usize);
        let phys = alloc_dma_pages(pages)?;
        let virt = VirtAddr::new(HHDM_BASE.0 + phys.0);
        // SAFETY: frames are freshly allocated DMA memory; zeroing
        // matches the virgin-RAM assumption ring initialization
        // relies on (avail/used indices start at 0). Buddy frames
        // may carry stale freelist link words in their first bytes.
        unsafe {
            core::ptr::write_bytes(virt.0 as *mut u8, 0, pages * PAGE_SIZE as usize);
        }
        Some(Self {
            phys,
            virt,
            len: pages * PAGE_SIZE as usize,
        })
    }

    /// DMA buffer aligned to `align` (must be a multiple of PAGE_SIZE).
    /// Over-allocates and rounds the physical base up; head pages are wasted.
    /// The raw block goes through `alloc_dma_pages`: when the
    /// below-4GiB path hits, the rounded window still ends below
    /// 4 GiB (phys < raw + align and the over-allocation covers it);
    /// `align` larger than the pow2 block merely wastes more head,
    /// exactly as the unconstrained path did.
    pub fn new_aligned(bytes: usize, align: usize) -> Option<Self> {
        let pages = bytes.div_ceil(PAGE_SIZE as usize);
        let extra = align / PAGE_SIZE as usize;
        let raw = alloc_dma_pages(pages + extra)?;
        let phys = PhysAddr::new((raw.0 + align as u64 - 1) & !(align as u64 - 1));
        let virt = VirtAddr::new(HHDM_BASE.0 + phys.0);
        // SAFETY: see new() — DMA memory must start zeroed.
        unsafe {
            core::ptr::write_bytes(virt.0 as *mut u8, 0, pages * PAGE_SIZE as usize);
        }
        Some(Self {
            phys,
            virt,
            len: pages * PAGE_SIZE as usize,
        })
    }

    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    pub fn virt_addr(&self) -> VirtAddr {
        self.virt
    }

    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.virt.0 as *mut u8
    }

    pub fn len(&self) -> usize {
        self.len
    }
}

#[derive(Clone, Copy)]
pub struct CommonCfg {
    base: VirtAddr,
}

impl CommonCfg {
    pub fn new(base: VirtAddr) -> Self {
        Self { base }
    }

    pub unsafe fn read_u8(&self, off: u32) -> u8 {
        unsafe { read_volatile((self.base.0 + u64::from(off)) as *const u8) }
    }
    pub unsafe fn write_u8(&self, off: u32, v: u8) {
        unsafe { write_volatile((self.base.0 + u64::from(off)) as *mut u8, v) }
    }
    pub unsafe fn read_u16(&self, off: u32) -> u16 {
        unsafe { read_volatile((self.base.0 + u64::from(off)) as *const u16) }
    }
    pub unsafe fn write_u16(&self, off: u32, v: u16) {
        unsafe { write_volatile((self.base.0 + u64::from(off)) as *mut u16, v) }
    }
    pub unsafe fn read_u32(&self, off: u32) -> u32 {
        unsafe { read_volatile((self.base.0 + u64::from(off)) as *const u32) }
    }
    pub unsafe fn write_u32(&self, off: u32, v: u32) {
        unsafe { write_volatile((self.base.0 + u64::from(off)) as *mut u32, v) }
    }
}

struct Cap {
    bar: u8,
    offset: u32,
    notify_off_multiplier: u32,
}

/// Locates a virtio structure (common/notify/isr/device config) by walking the
/// PCI capability list and matching the vendor-cap `cfg_type` field.
fn find_cap(addr: &PciAddress, want: u8) -> Option<Cap> {
    if unsafe { addr.read_config_u16(0x06) } & (1 << 4) == 0 {
        return None;
    }
    let mut off = u32::from(unsafe { addr.read_config_u8(0x34) });
    while off != 0 {
        if unsafe { addr.read_config_u8(off) } == CAP_ID_VNDR {
            let len = u32::from(unsafe { addr.read_config_u8(off + 2) });
            if unsafe { addr.read_config_u8(off + 3) } == want {
                return Some(Cap {
                    bar: unsafe { addr.read_config_u8(off + 4) },
                    offset: unsafe { addr.read_config_u32(off + 8) },
                    notify_off_multiplier: if want == CAP_NOTIFY_CFG && len >= 20 {
                        unsafe { addr.read_config_u32(off + 16) }
                    } else {
                        4
                    },
                });
            }
        }
        off = u32::from(unsafe { addr.read_config_u8(off + 1) });
    }
    None
}

#[repr(C)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// Single-flight split virtqueue: descriptors 0..n are rewritten per request,
/// and every request is completed (polled) before the next is submitted.
pub struct VirtQueue {
    size: u16,
    desc: DmaBuf,  // 16 * size bytes
    avail: DmaBuf, // 4 + 2 * size bytes
    used: DmaBuf,  // 4 + 8 * size bytes
    last_used: u16,
    notify_addr: u64,
    /// Descriptor slots currently handed out and not yet retired.
    ///
    /// This is what makes more than one command outstanding possible. It was
    /// absent because `push` hardcoded `head = 0` and `wait` asserted the
    /// retired id was 0, which structurally limited the queue to depth 1
    /// regardless of what the device advertises. Linux instead allocates a
    /// `virtio_gpu_vbuffer` per command from a free list
    /// (virtgpu_vq.c, `virtio_gpu_alloc_cmd`).
    ///
    /// Bounded by `MAX_INFLIGHT` rather than by queue size so the bitmap stays
    /// a fixed array: a queue of 256 would otherwise need 32 bytes of bitmap
    /// per queue, and the control queue only ever needs a handful.
    in_flight: [bool; MAX_INFLIGHT],
    /// Descriptor chain owned by each allocated head (head > 0 paths).
    ///
    /// `push_at` allocates the non-head descriptors from the same free set
    /// Ferrite's freelist uses, so chains are linked by `next` pointers
    /// rather than assumed contiguous. The old contiguous assumption let a
    /// second outstanding submit reuse the first chain's second descriptor.
    chain_descs: [[u16; MAX_CHAIN]; MAX_INFLIGHT],
    chain_len: [u8; MAX_INFLIGHT],
    /// FIFO of completions consumed while waiting for a *different* head.
    ///
    /// A synchronous waiter must not discard another command's used-ring
    /// entry: its per-head response slot is still unread, and losing the
    /// entry loses the fence/context retirement with it. Entries stay
    /// allocated here until `try_retire`/`pop_retired` hands them to the
    /// reaper, which is the single completion-dispatch point.
    retired_heads: [u16; MAX_INFLIGHT],
    retired_lens: [u32; MAX_INFLIGHT],
    retired_count: usize,
}

const MAX_CHAIN: usize = 8;

/// Descriptors that may be outstanding at once. Deeper than any single virtio
/// GPU client needs, and small enough that `in_flight` is a fixed array.
pub const MAX_INFLIGHT: usize = 16;
const _: () = assert!(MAX_INFLIGHT <= 256);

impl VirtQueue {
    pub fn new(common: &CommonCfg, notify: VirtAddr, multiplier: u32) -> Option<Self> {
        let size = unsafe { common.read_u16(REG_QUEUE_SIZE) };
        if size == 0 || !size.is_power_of_two() {
            return None;
        }
        let desc = DmaBuf::new(16 * size as usize)?;
        let avail = DmaBuf::new(4 + 2 * size as usize)?;
        let used = DmaBuf::new(4 + 8 * size as usize)?;

        // ponytail: QEMU gives rings below 4G; the 32-bit address fields cap us at 4G.
        unsafe {
            common.write_u32(REG_QUEUE_DESC, desc.phys().0 as u32);
            common.write_u32(REG_QUEUE_DRIVER, avail.phys().0 as u32);
            common.write_u32(REG_QUEUE_DEVICE, used.phys().0 as u32);
        }

        let notify_off = unsafe { common.read_u16(REG_QUEUE_NOTIFY_OFF) };
        Some(Self {
            size,
            desc,
            avail,
            used,
            last_used: 0,
            notify_addr: notify.0 + u64::from(notify_off) * u64::from(multiplier),
            in_flight: [false; MAX_INFLIGHT],
            chain_descs: [[0; MAX_CHAIN]; MAX_INFLIGHT],
            chain_len: [0; MAX_INFLIGHT],
            retired_heads: [0; MAX_INFLIGHT],
            retired_lens: [0; MAX_INFLIGHT],
            retired_count: 0,
        })
    }

    /// Reserve a descriptor slot for a command.
    ///
    /// Returns `None` when `MAX_INFLIGHT` commands are already outstanding,
    /// which is the queue's real depth limit. Callers must pair every `Some`
    /// with a `wait_for` (or `try_retire`) so the slot is released; a leaked
    /// slot permanently costs one unit of queue depth.
    pub fn alloc_head(&mut self) -> Option<u16> {
        let slots = core::cmp::min(self.size as usize, MAX_INFLIGHT);
        for i in 1..slots {
            if !self.in_flight[i] {
                self.in_flight[i] = true;
                return Some(i as u16);
            }
        }
        None
    }

    /// Release a reserved slot without waiting for completion.
    ///
    /// For the error paths: a command that could not even be submitted must
    /// not consume queue depth.
    pub fn release_head(&mut self, head: u16) {
        let h = head as usize;
        if h >= MAX_INFLIGHT {
            return;
        }
        let len = self.chain_len[h] as usize;
        for i in 0..len {
            let d = self.chain_descs[h][i] as usize;
            if d < MAX_INFLIGHT {
                self.in_flight[d] = false;
            }
        }
        self.chain_len[h] = 0;
        self.in_flight[h] = false;
    }

    fn record_retired(&mut self, id: u16, len: u32) {
        if id == 0 || (id as usize) >= MAX_INFLIGHT {
            return;
        }
        if self.retired_heads[..self.retired_count].contains(&id) {
            return;
        }
        if self.retired_count >= MAX_INFLIGHT {
            return;
        }
        self.retired_heads[self.retired_count] = id;
        self.retired_lens[self.retired_count] = len;
        self.retired_count += 1;
    }

    fn take_retired(&mut self, head: u16) -> Option<u32> {
        let pos = self.retired_heads[..self.retired_count]
            .iter()
            .position(|&h| h == head)?;
        let len = self.retired_lens[pos];
        for i in pos + 1..self.retired_count {
            self.retired_heads[i - 1] = self.retired_heads[i];
            self.retired_lens[i - 1] = self.retired_lens[i];
        }
        self.retired_count -= 1;
        self.release_head(head);
        Some(len)
    }

    /// Drain newly-retired used-ring entries, returning any that match `head`.
    ///
    /// Advances `last_used` past every entry examined. A completion for a
    /// *different* head is NOT discarded: it is queued in `retired_*` for
    /// the reaper (Linux's reclaim list) and its descriptors stay allocated
    /// until the reaper has read that head's response slot. The matched
    /// head is likewise left allocated; the caller releases it only when
    /// it has consumed the response (`wait_for_budget` does so on return,
    /// `try_retire`/`pop_retired` do so when handing the head over).
    fn consume_used_until(&mut self, head: u16) -> Option<u32> {
        let base = (self.used.virt_addr().0 + 4) as *const u32;
        loop {
            let used_idx = unsafe {
                read_volatile((self.used.virt_addr().0 + 2) as *const u16)
            };
            if used_idx == self.last_used {
                return None;
            }
            fence(Ordering::Acquire);
            let slot = (self.last_used & (self.size - 1)) as usize;
            // used ring entry: {le32 id; le32 len} -- two u32 words
            let id = unsafe { read_volatile(base.add(slot * 2)) };
            // The second word is the device-written length. It is not
            // decoration: for virtio-gpu it *is* the response size, and for
            // variable-length responses (DISPLAY_INFO, GET_CAPSET) it is the
            // only authoritative statement of how much the host sent. Reading
            // a length out of the payload instead is a guess that happens to
            // work for fixed-size responses and silently fails for these.
            let len = unsafe { read_volatile(base.add(slot * 2 + 1)) };
            self.last_used = self.last_used.wrapping_add(1);
            let matched = id as u16 == head;
            if matched {
                return Some(len);
            }
            self.record_retired(id as u16, len);
        }
    }

    /// Pop the next retired head in used-ring (FIFO) order, regardless of id.
    ///
    /// This is the reaper's entry point: Linux's
    /// `virtio_gpu_dequeue_ctrl_func` walks completions in ring order and
    /// invokes each command's callback, so fences retire in the order the
    /// host completed them instead of descriptor-number order. Heads
    /// already consumed by a synchronous waiter come first (they retired
    /// earlier); fresh used-ring entries follow. The returned head's
    /// descriptors are released here -- callers hold the device lock while
    /// reading the response slot, so reuse cannot race the read.
    pub fn pop_retired(&mut self) -> Option<(u16, u32)> {
        if self.retired_count > 0 {
            let head = self.retired_heads[0];
            let len = self.retired_lens[0];
            for i in 1..self.retired_count {
                self.retired_heads[i - 1] = self.retired_heads[i];
                self.retired_lens[i - 1] = self.retired_lens[i];
            }
            self.retired_count -= 1;
            self.release_head(head);
            return Some((head, len));
        }
        let used_idx = unsafe {
            read_volatile((self.used.virt_addr().0 + 2) as *const u16)
        };
        if used_idx == self.last_used {
            return None;
        }
        fence(Ordering::Acquire);
        let slot = (self.last_used & (self.size - 1)) as usize;
        let base = (self.used.virt_addr().0 + 4) as *const u32;
        let id = unsafe { read_volatile(base.add(slot * 2)) } as u16;
        let len = unsafe { read_volatile(base.add(slot * 2 + 1)) };
        self.last_used = self.last_used.wrapping_add(1);
        self.release_head(id);
        Some((id, len))
    }

    /// As `consume_used_until`, but reports the device-written response length.
    fn consume_used_len(&mut self, head: u16) -> Option<u32> {
        self.consume_used_until(head)
    }

    /// Wait until the command occupying `head` has been retired by the device.
    /// Wait for `head` to retire, returning the device-written response length.
    ///
    /// The length matters: see `consume_used_until`. Callers that only care
    /// whether the command completed can ignore it.
    pub fn wait_for(&mut self, head: u16) -> Result<u32, &'static str> {
        self.wait_for_budget(head, 1_000_000)
    }

    /// As `wait_for`, with an explicit spin budget. GPU submits can take
    /// the host far longer than block/network commands (a full-frame
    /// virgl submit under emulation): timing out there does not just
    /// fail one submit, the late completion later masquerades as the
    /// next command's response on the reused head. Callers that submit
    /// large GPU work pass a budget orders of magnitude larger.
    pub fn wait_for_budget(&mut self, head: u16, spins: u32) -> Result<u32, &'static str> {
        if let Some(len) = self.take_retired(head) {
            return Ok(len);
        }
        for _ in 0..spins {
            if let Some(len) = self.consume_used_until(head) {
                // Caller holds the device lock and reads this head's
                // response before unlocking, so releasing the descriptors
                // now cannot race a reuse of the slot buffers.
                self.release_head(head);
                return Ok(len);
            }
            core::hint::spin_loop();
        }
        let used_now = unsafe { read_volatile((self.used.virt_addr().0 + 2) as *const u16) };
        crate::dprintln!(
            "[vq-wait] TIMEOUT head={} spins={} last_used={} used_idx={} retired={}",
            head, spins, self.last_used, used_now, self.retired_count
        );
        self.release_head(head);
        Err("virtio device timeout")
    }

    /// Allocate a head, publish the chain, and spin-wait for its
    /// completion (non-matching completions are recorded for the reaper).
    ///
    /// This is the synchronous-command path on multi-outstanding queues:
    /// every chain -- sync or async -- takes its descriptors from the one
    /// free set, so a legacy contiguous chain can never alias an async
    /// submit's descriptors (the overlap that corrupted both chains).
    pub fn push_wait_alloc(&mut self, parts: &[(u64, u32, u16)]) -> Result<u32, &'static str> {
        let head = self.alloc_head().ok_or("no free descriptor")?;
        if let Err(e) = self.push_at(head, parts) {
            self.release_head(head);
            return Err(e);
        }
        self.wait_for_budget(head, 100_000_000)
    }

    /// Non-blocking completion check for one head.
    pub fn try_retire(&mut self, head: u16) -> bool {
        if self.take_retired(head).is_some() {
            return true;
        }
        if self.consume_used_len(head).is_some() {
            self.release_head(head);
            return true;
        }
        false
    }

    /// Writes a descriptor chain rooted at `head` and kicks the device.
    ///
    /// `head` is the descriptor index reserved by `alloc_head`. For an
    /// allocated head (> 0) the remaining descriptors are taken from the
    /// free set and linked through `next` pointers -- the Ferrite/Linux
    /// freelist shape -- never assumed contiguous, so two outstanding
    /// chains cannot share a descriptor. Head 0 keeps the legacy
    /// contiguous layout used by the synchronous net/blk/GPU commands.
    pub fn push_at(&mut self, head: u16, parts: &[(u64, u32, u16)]) -> Result<(), &'static str> {
        let h = head as usize;
        if parts.is_empty() || parts.len() > self.size as usize {
            return Err("descriptor chain too long");
        }
        let mut descs = [0u16; MAX_CHAIN];
        if head == 0 {
            if h + parts.len() > self.size as usize {
                return Err("descriptor chain too long");
            }
            for (i, d) in descs.iter_mut().enumerate().take(parts.len()) {
                *d = (h + i) as u16;
            }
        } else {
            if h >= MAX_INFLIGHT || parts.len() > MAX_CHAIN || self.chain_len[h] != 0 {
                return Err("descriptor chain too long");
            }
            descs[0] = head;
            let slots = core::cmp::min(self.size as usize, MAX_INFLIGHT);
            for i in 1..parts.len() {
                let free = (1..slots).find(|&d| !self.in_flight[d]);
                match free {
                    Some(d) => {
                        self.in_flight[d] = true;
                        descs[i] = d as u16;
                    }
                    None => {
                        for allocated in &descs[1..=i] {
                            self.in_flight[*allocated as usize] = false;
                        }
                        return Err("no free descriptor");
                    }
                }
            }
            self.chain_descs[h] = descs;
            self.chain_len[h] = parts.len() as u8;
        }
        let desc = self.desc.as_mut_ptr() as *mut VirtqDesc;
        for (i, (addr, len, flags)) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            unsafe {
                let d = &mut *desc.add(descs[i] as usize);
                d.addr = *addr;
                d.len = *len;
                d.flags = *flags;
                d.next = if last { 0 } else { descs[i + 1] };
                if !last {
                    d.flags |= VIRTQ_DESC_F_NEXT;
                }
            }
        }

        let avail_idx = unsafe { read_volatile((self.avail.virt_addr().0 + 2) as *const u16) };
        let ring = (self.avail.virt_addr().0 + 4) as *mut u16;
        unsafe { write_volatile(ring.add((avail_idx & (self.size - 1)) as usize), head) };
        fence(Ordering::Release);
        unsafe {
            write_volatile((self.avail.virt_addr().0 + 2) as *mut u16, avail_idx.wrapping_add(1));
        }
        unsafe { write_volatile(self.notify_addr as *mut u16, 0) };
        Ok(())
    }

    /// Head-0 convenience wrapper, retained for the net and block users which
    /// remain synchronous. The GPU control queue uses `push_at`/`wait_for`.
    pub fn push(&mut self, parts: &[(u64, u32, u16)]) -> Result<(), &'static str> {
        self.push_at(0, parts)
    }

    /// Non-blocking completion check for the head-0 chain `wait` waits on.
    ///
    /// `None` = device has not retired the request yet (nothing consumed).
    /// `Some(Ok(len))` = retired, `len` is the device-written used length.
    /// `Some(Err(..))` = retired with a non-zero descriptor id (the entry
    /// *is* consumed, exactly as `wait` has always consumed it). This is the
    /// single poll `wait` spins on; splitting it out lets a caller interleave
    /// its own bounded spin / park loop between polls without changing what
    /// a poll observes.
    pub fn try_wait(&mut self) -> Option<Result<u32, &'static str>> {
        let used_idx = unsafe { read_volatile((self.used.virt_addr().0 + 2) as *const u16) };
        if used_idx == self.last_used {
            return None;
        }
        fence(Ordering::Acquire);
        let slot = (self.last_used & (self.size - 1)) as usize;
        let base = (self.used.virt_addr().0 + 4) as *const u32;
        let id = unsafe { read_volatile(base.add(slot * 2)) };
        let len = unsafe { read_volatile(base.add(slot * 2 + 1)) };
        self.last_used = self.last_used.wrapping_add(1);
        if id as u16 != 0 {
            return Some(Err("unexpected used-ring descriptor id"));
        }
        Some(Ok(len))
    }

    /// Spins until the device completes the in-flight request, returning the
    /// device-written response length (see `try_wait`).
    pub fn wait(&mut self) -> Result<u32, &'static str> {
        for _ in 0..100_000_000 {
            if let Some(r) = self.try_wait() {
                return r;
            }
            core::hint::spin_loop();
        }
        Err("virtio device timeout")
    }

    /// Number of descriptors the device advertises for this queue.
    pub fn queue_size(&self) -> u16 {
        self.size
    }

    /// Non-blocking completion check for a specific allocated `head`.
    ///
    /// `None` = the device has not retired `head` yet (any entries for
    /// other heads examined on the way are preserved in the retired
    /// FIFO, never discarded). `Some(Ok(len))` = retired, `len` is the
    /// device-written used length, and `head`'s descriptors have been
    /// released -- the caller must have finished reading the head's
    /// response slot by the time it polls again, which per-slot DMA
    /// buffers (virtio-blk pipelining) guarantee by construction.
    /// Head 0 delegates to `try_wait` (legacy synchronous chains).
    /// Caveat: completions for head 0 are dropped by `record_retired`,
    /// so head-0 requests must not be in flight while a `head > 0`
    /// poll runs (blk's batch exclusivity guarantees this).
    pub fn try_wait_for(&mut self, head: u16) -> Option<Result<u32, &'static str>> {
        if head == 0 {
            return self.try_wait();
        }
        if let Some(len) = self.take_retired(head) {
            return Some(Ok(len));
        }
        let len = self.consume_used_until(head)?;
        self.release_head(head);
        Some(Ok(len))
    }

    /// Post a single buffer to a specific descriptor slot and add to available ring.
    pub fn post_buffer(&mut self, desc_idx: u16, addr: u64, len: u32, flags: u16) {
        let desc = self.desc.as_mut_ptr() as *mut VirtqDesc;
        unsafe {
            let d = &mut *desc.add(desc_idx as usize);
            d.addr = addr;
            d.len = len;
            d.flags = flags;
            d.next = 0;
            let avail_idx = read_volatile((self.avail.virt_addr().0 + 2) as *const u16);
            let ring = (self.avail.virt_addr().0 + 4) as *mut u16;
            write_volatile(ring.add((avail_idx & (self.size - 1)) as usize), desc_idx);
            fence(Ordering::Release);
            write_volatile((self.avail.virt_addr().0 + 2) as *mut u16, avail_idx.wrapping_add(1));
        }
    }

    /// Notify device of new available buffers.
    pub fn notify(&self) {
        unsafe { write_volatile(self.notify_addr as *mut u16, 0) };
    }

    /// Non-blocking check for a completed descriptor in the used ring.
    /// Returns Some((desc_id, written_len)) if a descriptor was retired by the device.
    /// TEMP-DIAG (blk stall): device used index and last consumed index.
    pub fn debug_used_indices(&self) -> (u16, u16) {
        let used_idx = unsafe {
            read_volatile((self.used.virt_addr().0 + 2) as *const u16)
        };
        (used_idx, self.last_used)
    }

    pub fn try_pop_used(&mut self) -> Option<(u32, u32)> {
        let used_idx = unsafe { read_volatile((self.used.virt_addr().0 + 2) as *const u16) };
        if used_idx == self.last_used {
            return None;
        }
        fence(Ordering::Acquire);
        let slot = (self.last_used & (self.size - 1)) as usize;
        let base = (self.used.virt_addr().0 + 4) as *const u32;
        let id = unsafe { read_volatile(base.add(slot * 2)) };
        let len = unsafe { read_volatile(base.add(slot * 2 + 1)) };
        self.last_used = self.last_used.wrapping_add(1);
        Some((id, len))
    }
}
