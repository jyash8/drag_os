//! Kernel-side definitions for `include/linux/netdevice.h`
//! (`alloc_etherdev`/`free_netdev`/`register_netdev`/
//! `unregister_netdev`) and `include/linux/skbuff.h`
//! (`alloc_skb`/`dev_alloc_skb`/`kfree_skb`/`consume_skb`).
//!
//! # What is real here, and what is deliberately not (yet)
//!
//! Real:
//!
//! - Allocation with driver-private trailing storage
//!   (`netdev_priv()` in the header assumes exactly this layout):
//!   one zeroed block of `sizeof(net_device) + sizeof_priv` bytes.
//! - A fixed-capacity kernel registry holding every live device
//!   (allocation size, registered flag, name/MAC snapshots taken at
//!   registration). The registry is also the free-path bookkeeping:
//!   the skeleton struct has no size field, so the allocation size
//!   needed to reconstruct the layout at `free_netdev` — and the
//!   foreign/double-free checks — live here, keyed by pointer.
//! - Registration semantics for identity: NULL/foreign pointers
//!   return `-EINVAL`, double registration `-EBUSY`, a duplicate
//!   registered name `-EEXIST` (conventions pinned here; the header
//!   pins only "0 or a negative errno"). Naming follows Linux's
//!   `dev_get_valid_name`: an empty name means the `eth%d` default,
//!   a `%d` template is expanded to the smallest free index
//!   (`dev_alloc_name`; `-ENFILE` when all 100 are taken), and the
//!   result is written back into the struct. A name with no NUL in
//!   `IFNAMSIZ` bytes is rejected `-EINVAL`.
//! - skb allocation/free: one block holding the `sk_buff` followed
//!   by the packet buffer; `data` and `head` both point at the buffer
//!   start, `cap` is that buffer's data-area size (the request, plus
//!   tailroom up to `ETH_ZLEN` for runt TX frames), `len` starts at 0,
//!   and a sized registry entry makes `kfree_skb`/`consume_skb` able
//!   to reconstruct the layout and reject foreign/double frees.
//!
//! Oracle live bring-up slice (kernel-feature gated): the
//! `ndo_open`/`ndo_start_xmit` ops vtable IS dispatched from Rust
//! glue (`ndo_open`/`ndo_start_xmit` below), and RX frames handed
//! to `netif_receive_skb` are copied into a kernel RX queue the
//! smoltcp device glue drains (`pop_rx`). NAPI is implemented in
//! `napi.rs` (poll deferred to a kernel worker thread), link state is
//! `netif_carrier_*`, and IRQ delivery is the KPI IRQ pool
//! (`irq.rs` + `e1000::route_irq`). Still absent: ethtool dispatch
//! and userspace visibility (no `/proc/net`/`ioctl` surface).
//! `register_netdev` itself records identity only -- dispatch
//! happens in the glue after registration, as `dev_open` would in
//! Linux. There is no `IFF_RUNNING` bookkeeping; the driver's own
//! state is the live state.
//!
//! Receive-path frame format: the RX queue is an Ethernet-frame queue
//! for the smoltcp glue. `eth_type_trans` follows Linux and pulls the
//! 14-byte Ethernet header, so the queue copy restores that header from
//! the headroom (protocol set, exact pulled length recorded in the skb
//! registry); in-band 802.1Q/802.1ad frames are untagged on the way out
//! exactly as Linux's receive core does (`skb_vlan_untag`): the tag is
//! recorded on the skb (`skb_vlan_tag_present`/`_get`) and the delivered
//! frame carries the encapsulated ethertype. A full frame handed over
//! directly is copied untouched. See `rx_enqueue_skb` for the exact
//! rule - it is a documented bridge adaptation, not a hidden header
//! reconstruction.
//!
//! # Contracts pinned here
//!
//! - `free_netdev(NULL)` is a no-op; freeing a still-registered or
//!   foreign/double-freed device panics (header: must be
//!   unregistered first). `unregister_netdev` panics on NULL,
//!   foreign, or not-registered devices (void return, no error
//!   channel — loud is the only honest option).
//! - `alloc_etherdev`/`alloc_skb` return NULL on allocation
//!   failure or registry exhaustion (16 devices / 32 skbs — raise
//!   the constants for larger driver sets).
//! - `gfp` flags on the skb allocators are accepted and ignored
//!   (the global allocator never parks; same documented
//!   divergence as `slab.h`). `dev_alloc_skb` is identical to
//!   `alloc_skb` in this skeleton: no `NET_SKB_PAD` headroom is
//!   reserved before `data` at allocation (`head == data`
//!   initially; headroom can still be created by `skb_pull`).
//! - `consume_skb` is behaviourally identical to `kfree_skb`
//!   (in Linux the difference is tracepoints); both free exactly
//!   once. Both accept NULL as a no-op.
//! - Alignment: blocks are allocated at the struct alignment
//!   (8). `netdev_priv()` storage therefore shares that alignment;
//!   a driver needing stronger alignment for its private struct
//!   must not rely on more than 8 bytes here yet (documented
//!   limitation, future layout pinning may grow it).
//!
//! Field-access discipline: identity fields (`name`, `dev_addr`,
//! ranges, `irq`, `dev`) are written by the driver between
//! allocation and registration and read by this module at
//! registration/unregistration under the registry lock. Mutating
//! them concurrently with those calls is a caller contract
//! violation, as in Linux registration.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sync::spinlock::SpinLock;

/// Mirror of `struct netdev_queue` (netdevice.h), field-for-field.
/// `stopped` nonzero means transmit must not be called; it is
/// driven by the header inlines (`netif_stop_queue`/
/// `netif_wake_queue`) and not yet read by any kernel dispatch.
///
/// Note: in the C header `tx_queue` is this struct *embedded* in
/// `net_device` (4 bytes at offset 88), not a pointer to one —
/// mirroring it as a pointer would misread the header inlines'
/// `dev->tx_queue.stopped` writes.
#[repr(C)]
pub struct NetdevQueue {
    pub stopped: u32,
}

/// Mirror of `struct list_head` (list.h): a doubly-linked list node.
/// `next`/`prev` point at list heads, not at the payload, exactly as in C.
#[repr(C)]
pub struct ListHead {
    pub next: *mut ListHead,
    pub prev: *mut ListHead,
}

/// Mirror of `struct netdev_hw_addr_list` (netdevice.h subset): the
/// unicast/multicast filter list head plus its element count.
#[repr(C)]
pub struct NetdevHwAddrList {
    pub list: ListHead,
    pub count: i32,
}

/// Mirror of `struct net_device_stats` (netdevice.h): the legacy
/// per-device counters, field-for-field in Linux v6.12 order. Linux types
/// each member as a union of `unsigned long`/`atomic_long_t`; both are 8
/// bytes on x86_64, so `usize` matches the layout.
#[repr(C)]
pub struct NetDeviceStats {
    pub rx_packets: usize,
    pub tx_packets: usize,
    pub rx_bytes: usize,
    pub tx_bytes: usize,
    pub rx_errors: usize,
    pub tx_errors: usize,
    pub rx_dropped: usize,
    pub tx_dropped: usize,
    pub multicast: usize,
    pub collisions: usize,
    pub rx_length_errors: usize,
    pub rx_over_errors: usize,
    pub rx_crc_errors: usize,
    pub rx_frame_errors: usize,
    pub rx_fifo_errors: usize,
    pub rx_missed_errors: usize,
    pub tx_aborted_errors: usize,
    pub tx_carrier_errors: usize,
    pub tx_fifo_errors: usize,
    pub tx_heartbeat_errors: usize,
    pub tx_window_errors: usize,
    pub rx_compressed: usize,
    pub tx_compressed: usize,
}

/// Mirror of `struct net_device` (netdevice.h), field-for-field.
/// `name` holds raw bytes (the C `char[16]` may be unterminated —
/// registration validates the NUL).
///
/// `netdev_ops` is deliberately opaque (`*const c_void`, matching
/// the existing `dev` field's style): the C `struct
/// net_device_ops` vtable (32 bytes: four function pointers) is
/// not mirrored as a Rust vtable, and no kernel code here calls
/// through it. See `MIRRORS.md`.
/// Subset of Linux `struct net_device_ethtool` used by `r8169` (`wol_enabled`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NetDeviceEthtool {
    pub wol_enabled: u8,
}

#[repr(C)]
pub struct NetDevice {
    pub name: [u8; 16],
    pub dev_addr: [u8; 6],
    pub irq: u32,
    pub mem_start: u64,
    pub mem_end: u64,
    pub ioport_start: u64,
    pub ioport_end: u64,
    pub dev: *mut core::ffi::c_void,
    pub netdev_ops: *const core::ffi::c_void,
    pub mtu: u32,
    pub flags: u32,
    pub tx_queue: NetdevQueue,
    /// Link-carrier state (1 = on, 0 = off), maintained only by
    /// `netif_carrier_on`/`netif_carrier_off`/`netif_carrier_ok` below.
    /// Stored as an atomic so the C-side query can race a link change
    /// without a data race in Rust terms; the C layout is the plain
    /// `unsigned int` at offset 92 (asserted).
    pub carrier: AtomicU32,
    /// Legacy counters (netdevice.h). Plain data, updated by the driver
    /// through the C pointer; Rust only owns the storage.
    pub stats: NetDeviceStats,
    /// Feature bitmask (netdev_features.h values, driver-owned).
    pub features: u64,
    pub hw_features: u64,
    pub vlan_features: u64,
    /// `enum netdev_priv_flags` bits (driver-owned).
    pub priv_flags: u32,
    /// `const struct ethtool_ops *`, opaque: no Rust caller.
    pub ethtool_ops: *const core::ffi::c_void,
    /// Hardware address length (ETH_ALEN for Ethernet).
    pub addr_len: u8,
    /// TX timeout in jiffies (driver-owned).
    pub watchdog_timeo: i32,
    pub min_mtu: u32,
    pub max_mtu: u32,
    /// Unicast/multicast filter lists. `alloc_etherdev` self-links the
    /// heads (empty list); only the C iteration macros walk them.
    pub uc: NetdevHwAddrList,
    pub mc: NetdevHwAddrList,
    /// Pointer to `ethtool_data` (Linux v6.12 `dev->ethtool->wol_enabled`).
    pub ethtool: *mut NetDeviceEthtool,
    pub ethtool_data: NetDeviceEthtool,
    pub tstats: *mut core::ffi::c_void,
    pub perm_addr: [u8; 6],
    pub addr_assign_type: u8,
    pub pcpu_stat_type: u8,
}

/// Mirror of `struct sk_buff` (skbuff.h), field-for-field.
/// `head` is the start of the allocation's packet buffer and
/// `cap` its size in bytes (see `alloc_skb`); for live skbs from
/// that family `head <= data` and `head + cap` bounds every byte
/// the skbuff.h helpers touch.
///
/// `protocol` (on-wire ethertype, host-endian interpretation as
/// stored by `eth_type_trans`) and `dev` (receiving/transmitting
/// device) are the appended receive-path fields the NIC helpers need;
/// the allocation zeroes them (`protocol == 0`, `dev == NULL`) and only
/// `eth_type_trans` writes them.
#[repr(C)]
pub struct Skb {
    pub data: *mut u8,
    pub len: u32,
    pub head: *mut u8,
    pub cap: u32,
    pub protocol: u16,
    pub dev: *mut NetDevice,
    /// CHECKSUM_* state (skbuff.h); 0 == CHECKSUM_NONE after allocation.
    pub ip_summed: u8,
    /// Flattened Linux 1-bit "keep the FCS" flag (see skbuff.h).
    pub no_fcs: u8,
    /// Checksum start/offset the TX offload path computes from.
    pub csum_start: u16,
    pub csum_offset: u16,
    /// Paged-data length (`len - data_len` is the linear part).
    pub data_len: u32,
    /// Total buffer charge for the packet.
    pub truesize: u32,
    /// Tail offset relative to `head` (Linux `skb->tail`).
    pub tail: u32,
    /// Packet type (`PACKET_HOST`, `PACKET_MULTICAST`, ...).
    pub pkt_type: u8,
}

/// Max scatter-gather fragments in the shared-info trailer: the value the
/// e1000 adapter header defines (`MAX_SKB_FRAGS 17`, the x86_64 page-size
/// default for 1500-MTU builds). Both sides assert their own layout; the two
/// constants must agree because `skb_fill_page_desc` indexes this array from C.
pub const MAX_SKB_FRAGS: usize = 17;

/// `SKB_DATA_ALIGN(sizeof(struct skb_shared_info))`: the trailer space a frag
/// buffer budgets at its end (Linux `SKB_WITH_OVERHEAD`). The Rust shared-info
/// mirror is the same struct, aligned to the 64-byte cache line.
pub const SKB_SHARED_INFO_ALIGNED: usize = (core::mem::size_of::<SkbSharedInfo>() + 63) & !63;

/// Mirror of `skb_frag_t` / `struct bio_vec` (skbuff.h): one paged fragment.
#[repr(C)]
pub struct SkbFrag {
    pub page: *mut core::ffi::c_void,
    pub len: u32,
    pub offset: u32,
}

/// Mirror of `struct skb_shared_info` (skbuff.h): the trailer alloc_skb()
/// reserves at the end of every packet buffer (`skb_end_pointer()`). The C
/// definition lives in the e1000 adapter header with a matching
/// `_Static_assert`; field order and types are the Linux v6.12 ones the
/// driver indexes (`nr_frags`, `frags`, `gso_size`, `gso_type`).
#[repr(C)]
pub struct SkbSharedInfo {
    pub flags: u8,
    pub meta_len: u8,
    pub nr_frags: u8,
    pub tx_flags: u8,
    pub gso_size: u16,
    pub gso_segs: u16,
    pub frag_list: *mut Skb,
    pub gso_type: u32,
    pub frags: [SkbFrag; MAX_SKB_FRAGS],
}

const _: () = {
    assert!(core::mem::size_of::<NetDevice>() == 416);
    assert!(core::mem::offset_of!(NetDevice, ethtool) == 384);
    assert!(core::mem::offset_of!(NetDevice, ethtool_data) == 392);
    assert!(core::mem::offset_of!(NetDevice, tstats) == 400);
    assert!(core::mem::offset_of!(NetDevice, perm_addr) == 408);
    assert!(core::mem::offset_of!(NetDevice, addr_assign_type) == 414);
    assert!(core::mem::offset_of!(NetDevice, pcpu_stat_type) == 415);
    assert!(core::mem::align_of::<NetDevice>() == 8);
    assert!(core::mem::offset_of!(NetDevice, name) == 0);
    assert!(core::mem::offset_of!(NetDevice, dev_addr) == 16);
    assert!(core::mem::offset_of!(NetDevice, irq) == 24);
    assert!(core::mem::offset_of!(NetDevice, mem_start) == 32);
    assert!(core::mem::offset_of!(NetDevice, mem_end) == 40);
    assert!(core::mem::offset_of!(NetDevice, ioport_start) == 48);
    assert!(core::mem::offset_of!(NetDevice, ioport_end) == 56);
    assert!(core::mem::offset_of!(NetDevice, dev) == 64);
    assert!(core::mem::offset_of!(NetDevice, netdev_ops) == 72);
    assert!(core::mem::offset_of!(NetDevice, mtu) == 80);
    assert!(core::mem::offset_of!(NetDevice, flags) == 84);
    assert!(core::mem::offset_of!(NetDevice, tx_queue) == 88);
    assert!(core::mem::offset_of!(NetDevice, carrier) == 92);
    assert!(core::mem::offset_of!(NetDevice, stats) == 96);
    assert!(core::mem::offset_of!(NetDevice, features) == 280);
    assert!(core::mem::offset_of!(NetDevice, hw_features) == 288);
    assert!(core::mem::offset_of!(NetDevice, vlan_features) == 296);
    assert!(core::mem::offset_of!(NetDevice, priv_flags) == 304);
    assert!(core::mem::offset_of!(NetDevice, ethtool_ops) == 312);
    assert!(core::mem::offset_of!(NetDevice, addr_len) == 320);
    assert!(core::mem::offset_of!(NetDevice, watchdog_timeo) == 324);
    assert!(core::mem::offset_of!(NetDevice, min_mtu) == 328);
    assert!(core::mem::offset_of!(NetDevice, max_mtu) == 332);
    assert!(core::mem::offset_of!(NetDevice, uc) == 336);
    assert!(core::mem::offset_of!(NetDevice, mc) == 360);
    assert!(core::mem::size_of::<NetDeviceStats>() == 184);
    assert!(core::mem::offset_of!(NetDeviceStats, rx_packets) == 0);
    assert!(core::mem::offset_of!(NetDeviceStats, tx_compressed) == 176);
    assert!(core::mem::size_of::<ListHead>() == 16);
    assert!(core::mem::size_of::<NetdevHwAddrList>() == 24);
    assert!(core::mem::offset_of!(NetdevHwAddrList, list) == 0);
    assert!(core::mem::offset_of!(NetdevHwAddrList, count) == 16);
    assert!(core::mem::size_of::<NetdevQueue>() == 4);
    assert!(core::mem::align_of::<NetdevQueue>() == 4);
    assert!(core::mem::offset_of!(NetdevQueue, stopped) == 0);
    assert!(core::mem::size_of::<Skb>() == 64);
    assert!(core::mem::align_of::<Skb>() == 8);
    assert!(core::mem::offset_of!(Skb, data) == 0);
    assert!(core::mem::offset_of!(Skb, len) == 8);
    assert!(core::mem::offset_of!(Skb, head) == 16);
    assert!(core::mem::offset_of!(Skb, cap) == 24);
    assert!(core::mem::offset_of!(Skb, protocol) == 28);
    assert!(core::mem::offset_of!(Skb, dev) == 32);
    assert!(core::mem::offset_of!(Skb, ip_summed) == 40);
    assert!(core::mem::offset_of!(Skb, no_fcs) == 41);
    assert!(core::mem::offset_of!(Skb, csum_start) == 42);
    assert!(core::mem::offset_of!(Skb, csum_offset) == 44);
    assert!(core::mem::offset_of!(Skb, data_len) == 48);
    assert!(core::mem::offset_of!(Skb, truesize) == 52);
    assert!(core::mem::offset_of!(Skb, tail) == 56);
    assert!(core::mem::offset_of!(Skb, pkt_type) == 60);
    // skb_shared_info trailer: 4 one-byte fields, two u16, the frag_list
    // pointer, gso_type, then 17 x 16-byte frags. C pins the same total in
    // the e1000 adapter header (`_Static_assert(sizeof(...) == 296)`).
    assert!(core::mem::size_of::<SkbFrag>() == 16);
    assert!(core::mem::offset_of!(SkbFrag, page) == 0);
    assert!(core::mem::offset_of!(SkbFrag, len) == 8);
    assert!(core::mem::offset_of!(SkbFrag, offset) == 12);
    assert!(core::mem::size_of::<SkbSharedInfo>() == 296);
    assert!(core::mem::align_of::<SkbSharedInfo>() == 8);
    assert!(core::mem::offset_of!(SkbSharedInfo, gso_size) == 4);
    assert!(core::mem::offset_of!(SkbSharedInfo, gso_segs) == 6);
    assert!(core::mem::offset_of!(SkbSharedInfo, frag_list) == 8);
    assert!(core::mem::offset_of!(SkbSharedInfo, gso_type) == 16);
    assert!(core::mem::offset_of!(SkbSharedInfo, frags) == 24);
};

/// `IFNAMSIZ` (netdevice.h).
const IFNAMSIZ: usize = 16;
/// Max live net_devices (see module docs).
const MAX_DEVICES: usize = 16;
/// Max live skbs (see module docs). 512: the virtio-net oracle's 32 posted
/// RX skbs plus TX skbs must coexist, and the e1000 TX ring is 256 descriptors
/// deep - every transmitted skb stays live until its completion is reclaimed,
/// so 64 could exhaust under a burst and make alloc_skb fail (a dropped TX
/// frame, not corruption, but avoidable). The registry costs 16 bytes/slot.
const MAX_SKBS: usize = 512;

const EINVAL: c_int = 22;
const EBUSY: c_int = 16;
const EEXIST: c_int = 17;

// ---------------------------------------------------------------------------
// Device registry
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct DeviceEntry {
    ptr: *mut NetDevice,
    total_size: usize,
    registered: bool,
    name: [u8; IFNAMSIZ],
    dev_addr: [u8; 6],
}

impl DeviceEntry {
    const EMPTY: Self = Self {
        ptr: core::ptr::null_mut(),
        total_size: 0,
        registered: false,
        name: [0; IFNAMSIZ],
        dev_addr: [0; 6],
    };
}

struct DeviceRegistry {
    entries: [DeviceEntry; MAX_DEVICES],
}

// SAFETY: every access to the raw pointers inside is serialized by the
// SpinLock<DeviceRegistry> static that owns this registry.
unsafe impl Send for DeviceRegistry {}

impl DeviceRegistry {
    const fn new() -> Self {
        Self {
            entries: [DeviceEntry::EMPTY; MAX_DEVICES],
        }
    }

    fn position(&self, ptr: *mut NetDevice) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| !e.ptr.is_null() && e.ptr == ptr)
    }

    fn free_slot(&self) -> Option<usize> {
        self.entries.iter().position(|e| e.ptr.is_null())
    }
}

static DEVICES: SpinLock<DeviceRegistry> = SpinLock::named("KPI_NETDEV", DeviceRegistry::new());

// ---------------------------------------------------------------------------
// Skb registry
// ---------------------------------------------------------------------------

/// How the memory behind one live skb is owned (see `skb_alloc_impl` /
/// `build_skb_impl`). The free path must know which blocks to release.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SkbBacking {
    /// One block: the `Skb` header, the linear data area and the shared-info
    /// trailer (the `alloc_skb` family). Freed with one `dealloc`.
    Owned,
    /// `build_skb` shape (Linux `head_frag`): the `Skb` header is a
    /// standalone block and `skb->head` points at an externally owned frag
    /// buffer (`netdev_alloc_frag`). The shared-info trailer lives inside
    /// that frag at `skb_end_pointer()`, and freeing the skb releases the
    /// frag with `skb_free_frag(head)` - Linux's `skb_free_head` rule for
    /// `head_frag` skbs.
    Frag,
}

/// One live skb. Besides the registry bookkeeping it carries the per-skb
/// state Linux keeps in `struct sk_buff` members the KPI mirror does not
/// model (`vlan_proto`/`vlan_tci`, `mac_len`); see each field.
#[derive(Clone, Copy)]
struct SkbEntry {
    ptr: *mut Skb,
    total_size: usize,
    backing: SkbBacking,
    /// Linux `skb->vlan_proto`/`skb->vlan_tci` (the `vlan_all` union): the
    /// hardware-accelerated VLAN tag. `skb_vlan_tag_present` is
    /// `vlan_all != 0`, exactly the v6.12 header macro.
    vlan_proto: u16,
    vlan_tci: u16,
    /// Linux `skb->mac_len` analogue: bytes the last `eth_type_trans` pulled.
    /// The RX bridge restores exactly this many header bytes; 0 means
    /// `eth_type_trans` never ran on the skb.
    mac_len: u8,
}

impl SkbEntry {
    const EMPTY: Self = Self {
        ptr: core::ptr::null_mut(),
        total_size: 0,
        backing: SkbBacking::Owned,
        vlan_proto: 0,
        vlan_tci: 0,
        mac_len: 0,
    };
}

struct SkbRegistry {
    entries: [SkbEntry; MAX_SKBS],
}

// SAFETY: every access to the raw pointers inside is serialized by the
// SpinLock<SkbRegistry> static that owns this registry.
unsafe impl Send for SkbRegistry {}

impl SkbRegistry {
    const fn new() -> Self {
        Self {
            entries: [SkbEntry::EMPTY; MAX_SKBS],
        }
    }

    fn position(&self, ptr: *mut Skb) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| !e.ptr.is_null() && e.ptr == ptr)
    }

    fn free_slot(&self) -> Option<usize> {
        self.entries.iter().position(|e| e.ptr.is_null())
    }
}

static SKBS: SpinLock<SkbRegistry> = SpinLock::named("KPI_SKB", SkbRegistry::new());

/// Zero-padded name snapshot comparison key. SAFETY-free helper:
/// operates only on the copied byte arrays.
fn name_bytes_equal(a: &[u8; IFNAMSIZ], needle: &[u8]) -> bool {
    needle.len() < IFNAMSIZ
        && &a[..needle.len()] == needle
        && a[needle.len()..].iter().all(|&b| b == 0)
}

/// `struct net_device *alloc_etherdev(size_t sizeof_priv)`
/// (netdevice.h) — allocate a zeroed device with `sizeof_priv`
/// bytes of driver-private storage after the struct (see
/// `netdev_priv()`). The zeroing covers the oracle-extension
/// fields too: `netdev_ops` NULL, `mtu` 0, `flags` 0, and
/// `tx_queue.stopped` 0. The two address-list heads (`uc`, `mc`)
/// are then self-linked (empty list), since a zeroed list head would
/// be dereferenced as NULL by the C iteration macros. No other
/// defaults are invented here — the driver sets
/// `netdev_ops`/`mtu`/`flags` as it sees fit before registration,
/// and registration does not set them.
/// Returns NULL on failure or registry exhaustion. Pair with
/// `free_netdev` (after unregistration).
///
/// # Safety (caller contract, per the header)
/// The returned storage is exclusively the caller's drivers' until
/// `free_netdev`; the caller must not free it by any other means.
#[unsafe(no_mangle)]
pub extern "C" fn alloc_etherdev(sizeof_priv: usize) -> *mut NetDevice {
    let Some(total) = core::mem::size_of::<NetDevice>().checked_add(sizeof_priv) else {
        return core::ptr::null_mut();
    };
    let layout =
        match alloc::alloc::Layout::from_size_align(total, core::mem::align_of::<NetDevice>()) {
            Ok(l) => l,
            Err(_) => return core::ptr::null_mut(),
        };
    // SAFETY: `layout` was just constructed from checked arithmetic
    // with a power-of-two alignment, so it is valid; `alloc_zeroed`
    // returns either NULL (handled) or `total` writable zeroed
    // bytes aligned for `NetDevice`.
    let base = unsafe { alloc::alloc::alloc_zeroed(layout) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    let ptr = base as *mut NetDevice;
    // SAFETY: the block above is exclusively ours (fresh allocation, not
    // yet published) and zeroed; the two address-list heads must start
    // empty (self-linked), because list_for_each_entry dereferences
    // head->next and a zeroed head would be a NULL dereference on the
    // first driver iteration.
    unsafe {
        let uc = core::ptr::addr_of_mut!((*ptr).uc.list);
        (*uc).next = uc;
        (*uc).prev = uc;
        let mc = core::ptr::addr_of_mut!((*ptr).mc.list);
        (*mc).next = mc;
        (*mc).prev = mc;
        (*ptr).ethtool = core::ptr::addr_of_mut!((*ptr).ethtool_data);
    }
    let mut registry = DEVICES.lock();
    match registry.free_slot() {
        Some(idx) => {
            registry.entries[idx] = DeviceEntry {
                ptr,
                total_size: total,
                registered: false,
                name: [0; IFNAMSIZ],
                dev_addr: [0; 6],
            };
            ptr
        }
        None => {
            drop(registry);
            // SAFETY: same layout/base as the alloc above; the
            // block was never published, so releasing it here is
            // the exact-inverse deallocation.
            unsafe { alloc::alloc::dealloc(base, layout) };
            core::ptr::null_mut()
        }
    }
}

/// `void free_netdev(struct net_device *dev)` (netdevice.h) —
/// release an `alloc_etherdev` device. NULL is a no-op. Panics on
/// a still-registered, foreign, or double-freed device (module
/// docs).
///
/// # Safety (caller contract, per the header)
/// `dev` must be NULL or an unregistered device from
/// `alloc_etherdev` that has not been freed.
#[unsafe(no_mangle)]
pub extern "C" fn free_netdev(dev: *mut NetDevice) {
    if dev.is_null() {
        return;
    }
    let layout = {
        let mut registry = DEVICES.lock();
        let Some(idx) = registry.position(dev) else {
            panic!("linuxkpi: free_netdev on foreign/double-freed device at {dev:p}");
        };
        let entry = registry.entries[idx];
        if entry.registered {
            panic!(
                "linuxkpi: free_netdev on still-registered device at {dev:p}; \
                 unregister_netdev first"
            );
        }
        registry.entries[idx] = DeviceEntry::EMPTY;
        let layout = alloc::alloc::Layout::from_size_align(
            entry.total_size,
            core::mem::align_of::<NetDevice>(),
        )
        .expect("linuxkpi: corrupt net_device registry size");
        layout
    };
    // SAFETY: `dev` came from our registry with this exact size/
    // layout (recorded at alloc_etherdev), has been removed from
    // the registry above, and was never published after that;
    // this is its exact-inverse deallocation.
    unsafe { alloc::alloc::dealloc(dev as *mut u8, layout) };
}

/// `int register_netdev(struct net_device *dev)` (netdevice.h) —
/// record identity (name/MAC snapshot, naming/renaming) in the KPI
/// registry and return 0. See the module docs for the pinned errno
/// conventions and for what registration does *not* yet do (no
/// ops/link/userspace surface).
///
/// Naming follows Linux's `dev_get_valid_name`: an empty name means the
/// `eth%d` default, a `%d` template is expanded to the smallest free
/// index (`dev_alloc_name`), and an explicit name is checked for
/// duplicates. `-EINVAL` for a malformed name, `-ENFILE` when every index
/// of a template is taken, `-EEXIST` for a duplicate explicit name.
///
/// # Safety (caller contract, per the header)
/// `dev` must be NULL (returns `-EINVAL`) or a live device from
/// `alloc_etherdev` whose identity fields are fully initialised.
#[unsafe(no_mangle)]
pub extern "C" fn register_netdev(dev: *mut NetDevice) -> c_int {
    if dev.is_null() {
        return -EINVAL;
    }
    // Mirror the PCI interrupt line into the netdev: a driver hands
    // `&pdev->dev` to SET_NETDEV_DEV but (e1000) never assigns
    // netdev->irq, while the KPI IRQ routing reads it
    // (linuxkpi/e1000/mod.rs route_irq). `dev->dev` is NULL for
    // non-PCI devices, so nothing is mirrored then.
    // SAFETY: per the caller contract `dev` addresses a live
    // NetDevice; `dev->dev` is either NULL or the embedded `struct
    // device` of a live PciDev (SET_NETDEV_DEV), and the field write
    // happens before registration publishes the device.
    unsafe {
        let device =
            core::ptr::addr_of!((*dev).dev).read() as *mut crate::linuxkpi::pci::Device;
        let pdev = crate::linuxkpi::pci::pci_dev_from_device(device);
        if !pdev.is_null() {
            let irq = core::ptr::addr_of!((*pdev).irq).read();
            core::ptr::addr_of_mut!((*dev).irq).write(irq);
        }
    }
    // SAFETY: per the caller contract, `dev` addresses a live
    // NetDevice; copying the identity fields out under the
    // registry lock gives us a stable snapshot for the checks.
    let (name, dev_addr) = unsafe {
        (
            core::ptr::addr_of!((*dev).name).read(),
            core::ptr::addr_of!((*dev).dev_addr).read(),
        )
    };
    let mut registry = DEVICES.lock();
    let Some(idx) = registry.position(dev) else {
        return -EINVAL;
    };
    if registry.entries[idx].registered {
        return -EBUSY;
    }
    // Resolve the name. Empty names take Linux's ether_setup default
    // ("eth%d"); a template containing %d is expanded to the smallest
    // free index exactly like dev_get_valid_name/dev_alloc_name. The
    // e1000 driver relies on this: right before register_netdev it does
    // strcpy(netdev->name, "eth%d"), so without expansion the device
    // would carry the literal name "eth%d" instead of "eth0".
    let mut resolved = name;
    if resolved[0] == 0 {
        resolved = [0u8; IFNAMSIZ];
        resolved[..5].copy_from_slice(b"eth%d");
    }
    if resolved.contains(&b'%') {
        match alloc_name(&registry, &resolved) {
            Ok(n) => resolved = n,
            Err(code) => return code,
        }
        // SAFETY: `dev` is a live, unregistered device the caller owns;
        // writing the resolved name back mirrors Linux's
        // dev_get_valid_name. The full 16-byte array write keeps the
        // field consistent.
        unsafe {
            core::ptr::addr_of_mut!((*dev).name).write(resolved);
        }
    } else {
        if resolved.iter().all(|&b| b != 0) {
            return -EINVAL;
        }
        let name_len = resolved.iter().position(|&b| b == 0).unwrap_or(IFNAMSIZ);
        let duplicate = registry
            .entries
            .iter()
            .any(|e| e.registered && name_bytes_equal(&e.name, &resolved[..name_len]));
        if duplicate {
            return -EEXIST;
        }
    }
    registry.entries[idx].name = resolved;
    registry.entries[idx].dev_addr = dev_addr;
    registry.entries[idx].registered = true;
    0
}

/// Expand the single printf-style `%d` in `template` to the smallest
/// index whose resulting name is not registered (Linux `dev_alloc_name`).
/// A `%` not followed by `d` (or a second `%`) is `-EINVAL`; all of
/// `0..100` taken is `-ENFILE` - both Linux's errnos.
fn alloc_name(registry: &DeviceRegistry, template: &[u8; IFNAMSIZ]) -> Result<[u8; IFNAMSIZ], c_int> {
    const ENFILE: c_int = 23;
    let Some(percent) = template.iter().position(|&b| b == b'%') else {
        return Ok(*template);
    };
    if percent + 1 >= IFNAMSIZ || template[percent + 1] != b'd' {
        return Err(-EINVAL);
    }
    let suffix_start = percent + 2;
    if template[suffix_start..].contains(&b'%') {
        return Err(-EINVAL);
    }
    let suffix_len = template[suffix_start..]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(IFNAMSIZ - suffix_start);
    for n in 0..100u32 {
        // Decimal digits, least-significant first while building.
        let mut digits = [0u8; 10];
        let mut dlen = 0usize;
        let mut v = n;
        loop {
            digits[dlen] = b'0' + (v % 10) as u8;
            dlen += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        let total = percent + dlen + suffix_len;
        if total >= IFNAMSIZ {
            return Err(-EINVAL);
        }
        let mut candidate = [0u8; IFNAMSIZ];
        candidate[..percent].copy_from_slice(&template[..percent]);
        for i in 0..dlen {
            candidate[percent + i] = digits[dlen - 1 - i];
        }
        candidate[percent + dlen..total]
            .copy_from_slice(&template[suffix_start..suffix_start + suffix_len]);
        let taken = registry
            .entries
            .iter()
            .any(|e| e.registered && name_bytes_equal(&e.name, &candidate[..total]));
        if !taken {
            return Ok(candidate);
        }
    }
    Err(-ENFILE)
}

/// `void unregister_netdev(struct net_device *dev)` (netdevice.h)
/// — remove `dev` from the registered set (identity only; see
/// module docs). Panics on NULL/foreign/unregistered devices.
///
/// # Safety (caller contract, per the header)
/// `dev` must be a currently registered device, stopped/quiesced
/// first as in Linux.
#[unsafe(no_mangle)]
pub extern "C" fn unregister_netdev(dev: *mut NetDevice) {
    if dev.is_null() {
        panic!("linuxkpi: unregister_netdev(NULL)");
    }
    let mut registry = DEVICES.lock();
    let Some(idx) = registry.position(dev) else {
        panic!("linuxkpi: unregister_netdev on foreign device at {dev:p}");
    };
    if !registry.entries[idx].registered {
        panic!("linuxkpi: unregister_netdev on unregistered device at {dev:p}");
    }
    registry.entries[idx].registered = false;
}

/// Rust-side lookup of a registered device by exact name (not a
/// C ABI entry — the header declares none; provided for parent /
/// oracle glue). Returns the raw device pointer while registered,
/// or NULL. The caller must respect the unregister-before-free
/// discipline for as long as it holds the pointer.
///
/// # Safety
/// Same contract as `register_netdev` for the returned device.
pub fn lookup_registered(name: &str) -> *mut NetDevice {
    let registry = DEVICES.lock();
    for e in &registry.entries {
        if e.registered && !e.ptr.is_null() && name_bytes_equal(&e.name, name.as_bytes()) {
            return e.ptr;
        }
    }
    core::ptr::null_mut()
}

/// Rust-side lookup of a registered device by the PCI function it belongs
/// to (not a C ABI entry). A driver that calls `SET_NETDEV_DEV(netdev,
/// &pdev->dev)` links its netdev to the embedded `struct device`; walking
/// that back with `pci_dev_from_device` (the `to_pci_dev` mirror) recovers
/// the `PciDev` and its `bdf`. This is the identity the KPI e1000 driver
/// registers under (`pci_name()` = "0000:bb:dd.f" is its netdev name), so
/// name-based lookups cannot find it.
///
/// Returns NULL when no registered device belongs to `bdf` (including
/// netdevs with no device-model link, such as the C virtio oracle, which
/// never calls SET_NETDEV_DEV).
///
/// # Safety
/// Same contract as `register_netdev` for the returned device: it stays
/// registered until the caller is done (unregister-before-free).
pub fn lookup_registered_pci(bdf: u32) -> *mut NetDevice {
    let registry = DEVICES.lock();
    for e in &registry.entries {
        if !e.registered || e.ptr.is_null() {
            continue;
        }
        // SAFETY: registry entries hold live devices while registered; the
        // `dev` link is either NULL or the embedded device of a live PciDev
        // (SET_NETDEV_DEV contract), and only scalar fields are read.
        let pdev = unsafe {
            let device = core::ptr::addr_of!((*e.ptr).dev).read();
            crate::linuxkpi::pci::pci_dev_from_device(
                device as *mut crate::linuxkpi::pci::Device
            )
        };
        if pdev.is_null() {
            continue;
        }
        // SAFETY: live PciDev per the walk above; scalar field read.
        let pdev_bdf = unsafe { core::ptr::addr_of!((*pdev).bdf).read() };
        if pdev_bdf == bdf {
            return e.ptr;
        }
    }
    core::ptr::null_mut()
}

/// Prefix mirror of `struct net_device_ops` (netdevice.h): Rust models
/// the four callbacks the kernel-side dispatchers actually call.
///
/// DELIBERATE PREFIX, not field-for-field: the C struct now appends ten
/// driver-only callbacks (set_rx_mode, set_mac_address, validate_addr,
/// eth_ioctl, change_mtu, tx_timeout, vlan add/kill, fix/set_features)
/// that only the C driver populates. Rust never reads past
/// `ndo_get_stats64`, so the prefix view is safe - but any Rust-side
/// vtable initialiser (e.g. drivers/wifi) is only 32 bytes: if a
/// dispatcher for an appended callback is ever added, this mirror must
/// grow in lockstep with every initialiser.
#[repr(C)]
pub struct NetdevOps {
    pub ndo_open: Option<extern "C" fn(*mut NetDevice) -> c_int>,
    pub ndo_stop: Option<extern "C" fn(*mut NetDevice) -> c_int>,
    pub ndo_start_xmit: Option<extern "C" fn(*mut Skb, *mut NetDevice) -> c_int>,
    pub ndo_get_stats64: Option<extern "C" fn(*mut NetDevice, *mut core::ffi::c_void)>,
}

const _: () = {
    assert!(core::mem::size_of::<NetdevOps>() == 32);
    assert!(core::mem::offset_of!(NetdevOps, ndo_open) == 0);
    assert!(core::mem::offset_of!(NetdevOps, ndo_stop) == 8);
    assert!(core::mem::offset_of!(NetdevOps, ndo_start_xmit) == 16);
    assert!(core::mem::offset_of!(NetdevOps, ndo_get_stats64) == 24);
};

/// Read the ops vtable for `dev` (NULL when unset/unreadable).
/// Caller must have excluded concurrent mutation of `dev->netdev_ops`
/// (registration-time glue runs single-threaded at boot).
fn netdev_ops_of(dev: *mut NetDevice) -> Option<&'static NetdevOps> {
    if dev.is_null() {
        return None;
    }
    // SAFETY: per the caller contract above, `dev` is a live
    // alloc_etherdev device; the ops pointer was stored by the
    // driver before registration and is immutable afterwards.
    let ops = unsafe { core::ptr::addr_of!((*dev).netdev_ops).read() };
    if ops.is_null() {
        return None;
    }
    // SAFETY: `ops` is the driver's static `struct net_device_ops`
    // (header contract: a const vtable with file lifetime); the
    // mirror above is layout-identical (asserted).
    Some(unsafe { &*(ops as *const NetdevOps) })
}

/// Dispatch `ndo_open` (Linux `dev_open` core step). Returns 0 when
/// the driver has no `ndo_open`, else its return value.
///
/// # Safety
/// `dev` must be a live registered device not concurrently mutated.
pub fn ndo_open(dev: *mut NetDevice) -> c_int {
    match netdev_ops_of(dev) {
        Some(ops) => match ops.ndo_open {
            // SAFETY: vtable entry per the header contract is an
            // `int (*)(struct net_device *)` on this live device.
            Some(f) => {
                let rc = f(dev);
                // IFF_UP tracks a successful open: `netif_running()` is the
                // C-side view of the same bit. Single-threaded bring-up, so
                // a plain read-modify-write is the whole contract.
                unsafe {
                    let flags = core::ptr::addr_of!((*dev).flags).read();
                    let updated = if rc == 0 {
                        flags | IFF_UP
                    } else {
                        flags & !IFF_UP
                    };
                    core::ptr::addr_of_mut!((*dev).flags).write(updated);
                }
                rc
            }
            None => 0,
        },
        None => 0,
    }
}

/// Dispatch `ndo_start_xmit`. Returns `NETDEV_TX_BUSY` (1) when the
/// driver has no such op; ownership transfers only on `NETDEV_TX_OK`
/// (0), matching the header contract.
///
/// # Safety
/// `dev` must be a live registered device; `skb` a live alloc_skb
/// skb whose ownership follows the return-value contract above.
pub fn ndo_start_xmit(dev: *mut NetDevice, skb: *mut Skb) -> c_int {
    match netdev_ops_of(dev) {
        Some(ops) => match ops.ndo_start_xmit {
            // SAFETY: vtable entry per the header contract is
            // `int (*)(struct sk_buff *, struct net_device *)`.
            Some(f) => f(skb, dev),
            None => 1, // NETDEV_TX_BUSY: caller keeps the skb
        },
        None => 1,
    }
}

/// Frames handed up by `netif_receive_skb`, drained by the smoltcp
/// device glue (`pop_rx`). Leaf lock: taken standalone, never held
/// across a callback (the copy-out happens under it, the free after).
static RX_QUEUE: SpinLock<alloc::collections::VecDeque<alloc::vec::Vec<u8>>> =
    SpinLock::named("KPI_RXQ", alloc::collections::VecDeque::new());

/// Pop the oldest received frame, if any (Rust glue entry point).
pub fn pop_rx() -> Option<alloc::vec::Vec<u8>> {
    RX_QUEUE.lock().pop_front()
}

/// `ETH_P_8021Q` / `ETH_P_8021AD` (if_ether.h): the VLAN tag protocols, as
/// the logical (big-endian) ethertype value.
const ETH_P_8021Q: u16 = 0x8100;
const ETH_P_8021AD: u16 = 0x88A8;

/// Registry metadata of one skb as `(vlan_proto, vlan_tci, mac_len)`.
/// NULL/foreign skbs read as "no tag, no MAC pull" (query contract).
fn skb_meta(skb: *const Skb) -> (u16, u16, u8) {
    if skb.is_null() {
        return (0, 0, 0);
    }
    let registry = SKBS.lock();
    match registry.position(skb as *mut Skb) {
        Some(idx) => {
            let e = &registry.entries[idx];
            (e.vlan_proto, e.vlan_tci, e.mac_len)
        }
        None => (0, 0, 0),
    }
}

/// Record the hardware-accelerated VLAN tag (Linux `skb->vlan_proto` /
/// `skb->vlan_tci`). Panics on a foreign skb: the caller contract says the
/// skb is live, and a silent drop would fake success.
fn skb_set_vlan_tag(skb: *mut Skb, vlan_proto: u16, vlan_tci: u16) {
    if skb.is_null() {
        return;
    }
    let mut registry = SKBS.lock();
    let Some(idx) = registry.position(skb) else {
        panic!("linuxkpi: VLAN tag write on foreign/double-freed skb at {skb:p}");
    };
    registry.entries[idx].vlan_proto = vlan_proto;
    registry.entries[idx].vlan_tci = vlan_tci;
}

/// Copy the VLAN tag from `src` to `dst` (both live skbs). Used when a frag
/// chain is linearised into a fresh skb: the driver tagged the chain (its
/// descriptor's VLAN field), and Linux would deliver that same skb, so the
/// tag must survive the copy. No-op when `src` carries no tag.
pub(crate) fn skb_vlan_tag_copy(dst: *mut Skb, src: *mut Skb) {
    let (proto, tci, _) = skb_meta(src);
    if proto != 0 || tci != 0 {
        skb_set_vlan_tag(dst, proto, tci);
    }
}

/// Copy the frame carried by `skb` into the kernel RX queue (the
/// smoltcp device glue drains it via `pop_rx`). Returns true when the
/// frame was copied, false when there was no data pointer or the copy
/// allocation failed. Never frees `skb` (callers do).
///
/// # Frame format (bridge convention)
///
/// The queue carries **complete Ethernet frames** - that is what the
/// smoltcp glue's `RxToken` feeds the interface parser. A driver that used
/// [`eth_type_trans`] has already pulled the link header from the linear
/// data (Linux semantics), leaving the L3 payload at `skb->data`; the
/// recorded `mac_len` says exactly how many bytes, so they are restored
/// before the copy (a skb that never went through `eth_type_trans`, e.g.
/// the virtio oracle calling `netif_receive_skb` directly, is copied
/// untouched).
///
/// In-band 802.1Q/802.1ad frames are untagged exactly as Linux's
/// `__netif_receive_skb_core` does through `skb_vlan_untag`: the tag is
/// recorded (`skb->vlan_proto`/`vlan_tci` analogue) and the delivered frame
/// carries the encapsulated ethertype in place of the tag. A frame whose tag
/// was stripped by hardware (the descriptor path, already recorded through
/// `__vlan_hwaccel_put_tag`) is delivered untagged as-is.
fn rx_enqueue_skb(skb: *mut Skb) -> bool {
    if skb.is_null() {
        return false;
    }
    // SAFETY: per the caller contract, `skb` is live with
    // head <= data and data+len within cap (skbuff.h invariant);
    // every byte read/written below stays inside that range.
    let (head, data, len) = unsafe {
        (
            core::ptr::addr_of!((*skb).head).read(),
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).len).read() as usize,
        )
    };
    if data.is_null() {
        return false;
    }
    let (vlan_proto, vlan_tci, mac_len) = skb_meta(skb);
    let tag_present = vlan_proto != 0 || vlan_tci != 0;
    let hdr_len = mac_len as usize;
    // The pulled MAC header is still intact in the headroom.
    let have_hdr = hdr_len != 0 && !head.is_null() && data as usize >= head as usize + hdr_len;
    let mac = if have_hdr {
        // SAFETY: hdr_len bytes before `data` are inside the skb's own
        // buffer (head <= data - hdr_len) per the check above.
        unsafe { data.sub(hdr_len) }
    } else {
        core::ptr::null_mut()
    };
    let mut payload = data;
    let mut payload_len = len;
    if have_hdr && hdr_len == ETH_HLEN as usize && !tag_present && payload_len >= 4 {
        // SAFETY: the MAC header is 14 readable bytes (have_hdr) and the
        // payload has 4 more (checked); all loads are unaligned-safe.
        unsafe {
            let etype_word = u16::from_ne_bytes([mac.add(12).read(), mac.add(13).read()]);
            let etype = u16::from_be(etype_word);
            if etype == ETH_P_8021Q || etype == ETH_P_8021AD {
                let tci_word = u16::from_ne_bytes([payload.read(), payload.add(1).read()]);
                let inner = [payload.add(2).read(), payload.add(3).read()];
                skb_set_vlan_tag(skb, etype_word, u16::from_be(tci_word));
                // skb_reorder_vlan_header: the encapsulated ethertype takes
                // the tag's place in the MAC header and skb->protocol.
                mac.add(12).write(inner[0]);
                mac.add(13).write(inner[1]);
                core::ptr::addr_of_mut!((*skb).protocol).write(u16::from_ne_bytes(inner));
                payload = payload.add(4);
                payload_len -= 4;
            }
        }
    }
    let mut v = alloc::vec::Vec::with_capacity(hdr_len + payload_len);
    if have_hdr {
        // SAFETY: `mac` is readable for hdr_len bytes (checked above).
        v.extend_from_slice(unsafe { core::slice::from_raw_parts(mac, hdr_len) });
    }
    // SAFETY: `payload` is readable for payload_len bytes: the original
    // data area (data..data+len) minus at most a 4-byte VLAN prefix.
    v.extend_from_slice(unsafe { core::slice::from_raw_parts(payload, payload_len) });
    RX_QUEUE.lock().push_back(v);
    true
}

/// `int netif_receive_skb(struct net_device *dev, struct sk_buff
/// *skb)` (netdevice.h) — hand a received frame to the kernel
/// stack. This implementation always consumes the skb (copies the
/// frame into the RX queue, then frees it) and reports the queueing
/// outcome with the header's `NET_RX_SUCCESS`/`NET_RX_DROP` values:
/// a frame that could not be copied is dropped honestly, never
/// reported as received. Callers must never free after the call
/// (Linux ownership rule).
///
/// # Safety (caller contract, per the header)
/// `skb` must be a live alloc_skb-family skb the caller transfers
/// ownership of; `dev` its receiving device (identity only here).
#[unsafe(no_mangle)]
pub extern "C" fn netif_receive_skb(_dev: *mut NetDevice, skb: *mut Skb) -> c_int {
    if skb.is_null() {
        return NET_RX_DROP;
    }
    let queued = rx_enqueue_skb(skb);
    skb_free_impl(skb, "netif_receive_skb");
    if queued { NET_RX_SUCCESS } else { NET_RX_DROP }
}

/// `NET_RX_SUCCESS` / `NET_RX_DROP` (netdevice.h), the `netif_rx`
/// return values.
const NET_RX_SUCCESS: c_int = 0;
const NET_RX_DROP: c_int = 1;

/// `int netif_rx(struct sk_buff *skb)` (netdevice.h) — legacy
/// receive entry: hand `skb` to the stack and return
/// `NET_RX_SUCCESS` (0), or `NET_RX_DROP` (1) when there is no data
/// to copy. Always consumes `skb` (including NULL, as a no-op).
///
/// Divergence (documented): Linux queues to a per-CPU backlog and
/// processes it in the NET_RX softirq, preserving the skb; this KPI
/// copies the frame into the RX queue and frees the skb synchronously,
/// exactly like `netif_receive_skb` above (no backlog, no RPS, no
/// drop accounting beyond the return value).
///
/// # Safety (caller contract, per the header)
/// `skb` must be a live alloc_skb-family skb whose ownership the
/// caller transfers; it must not be used after the call.
#[unsafe(no_mangle)]
pub extern "C" fn netif_rx(skb: *mut Skb) -> c_int {
    if skb.is_null() {
        return NET_RX_DROP;
    }
    let queued = rx_enqueue_skb(skb);
    skb_free_impl(skb, "netif_rx");
    if queued { NET_RX_SUCCESS } else { NET_RX_DROP }
}

// ---------------------------------------------------------------------------
// Receive-path helpers: eth_type_trans and link-carrier state.
// ---------------------------------------------------------------------------

/// `ETH_HLEN` (netdevice.h/if_ether.h): Ethernet header length.
const ETH_HLEN: u32 = 14;

/// `u16 eth_type_trans(struct sk_buff *skb, struct net_device *dev)`
/// (netdevice.h) — parse the Ethernet header of a freshly received
/// frame: record `dev` and the on-wire ethertype in the skb and pull
/// the 14-byte header. Returns the ethertype word exactly as stored in
/// memory (Linux's `__be16` value: compare with `htons(ETH_P_*)`), or 0
/// when `skb`/`dev` is NULL or the frame is shorter than a header (skb
/// left unchanged in that case).
///
/// The pulled length is recorded in the skb registry (`mac_len`
/// analogue) so the RX bridge restores exactly the header that was
/// pulled - independent of the ethertype value, which may legitimately
/// be 0.
///
/// Subset (documented): no `skb->mac_header`/`network_header` tracking,
/// no `PACKET_OTHERHOST`/promisc decision, no RX checksum or
/// `skb->pkt_type` classification - the skeleton skb has none of those
/// fields. VLAN untagging happens in the receive bridge
/// (`rx_enqueue_skb`), as it does in Linux's receive core rather than
/// `eth_type_trans`. The ethertype/dev/pull part every driver uses
/// before `netif_receive_skb` is real.
///
/// # Safety (caller contract, per the header)
/// `skb` must be a live alloc_skb-family skb owned by the caller;
/// `dev` must be a live net_device that outlives the skb's use.
#[unsafe(no_mangle)]
pub extern "C" fn eth_type_trans(skb: *mut Skb, dev: *mut NetDevice) -> u16 {
    if skb.is_null() || dev.is_null() {
        return 0;
    }
    // SAFETY: caller contract above; scalar fields only.
    let (data, len) = unsafe {
        (
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).len).read(),
        )
    };
    if data.is_null() || len < ETH_HLEN {
        return 0;
    }
    // SAFETY: the skb invariant (head <= data, data+len within head+cap)
    // and len >= 14 make bytes 12..14 of the header readable; the u16
    // load is unaligned-safe (offset 12 is only 2-aligned in general).
    let protocol = unsafe { core::ptr::read_unaligned(data.add(12) as *const u16) };
    // SAFETY: same live skb; pulling 14 bytes stays within data[..len]
    // (checked above). `dev` is live per the caller contract and the
    // skb now records its receive device, as Linux does.
    unsafe {
        core::ptr::addr_of_mut!((*skb).data).write(data.add(ETH_HLEN as usize));
        core::ptr::addr_of_mut!((*skb).len).write(len - ETH_HLEN);
        core::ptr::addr_of_mut!((*skb).protocol).write(protocol);
        core::ptr::addr_of_mut!((*skb).dev).write(dev);
    }
    let mut registry = SKBS.lock();
    if let Some(idx) = registry.position(skb) {
        registry.entries[idx].mac_len = ETH_HLEN as u8;
    }
    protocol
}

/// `void netif_carrier_on(struct net_device *dev)` (netdevice.h) —
/// report link up. Idempotent; panics on NULL (void: no error channel).
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_carrier_on(dev: *mut NetDevice) {
    if dev.is_null() {
        panic!("linuxkpi: netif_carrier_on(NULL)");
    }
    // SAFETY: live device per contract; atomic store of the carrier word.
    unsafe { &*core::ptr::addr_of!((*dev).carrier) }.store(1, Ordering::Release);
}

/// `void netif_carrier_off(struct net_device *dev)` (netdevice.h) —
/// report link down. Idempotent; panics on NULL.
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_carrier_off(dev: *mut NetDevice) {
    if dev.is_null() {
        panic!("linuxkpi: netif_carrier_off(NULL)");
    }
    // SAFETY: as `netif_carrier_on`.
    unsafe { &*core::ptr::addr_of!((*dev).carrier) }.store(0, Ordering::Release);
}

/// `int netif_carrier_ok(const struct net_device *dev)`
/// (netdevice.h) — nonzero iff link is up. NULL is "no carrier" (the
/// header inline's `dev &&` shape). Exported as a symbol here because
/// the C field is atomic on the Rust side; the header declares it
/// instead of open-coding a plain read (no C data race).
///
/// # Safety (caller contract)
/// `dev` must be NULL or a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_carrier_ok(dev: *const NetDevice) -> c_int {
    if dev.is_null() {
        return 0;
    }
    // SAFETY: live device per contract; atomic load of the carrier word.
    let carrier = unsafe { &*core::ptr::addr_of!((*dev).carrier) }.load(Ordering::Acquire);
    (carrier != 0) as c_int
}

// ---------------------------------------------------------------------------
// skb allocation/free (skbuff.h)
// ---------------------------------------------------------------------------

fn skb_alloc_impl(size: u32) -> *mut Skb {
    // The packet buffer carries the shared-info trailer at its end
    // (`skb_end_pointer()` == head + cap, where frags/gso live), exactly
    // like Linux's `kmalloc_reserve` sizing. `cap` stays the *data* size,
    // so the header's tailroom arithmetic is unchanged; the trailer is
    // addressable only past it (zeroed here, never counted as tailroom).
    //
    // Runt frames get tailroom up to ETH_ZLEN: drivers that pad short
    // frames themselves (`eth_skb_pad` before TX) need the space, and
    // Linux's stack sizes TX skbs with the device's tailroom for exactly
    // that reason. Without it a 42-byte ARP frame could never be padded
    // and every ARP/DHCP request would be dropped. Only allocations
    // below ETH_ZLEN are affected (RX skbs are larger).
    let slack = if size < ETH_ZLEN { ETH_ZLEN - size } else { 0 };
    let data_cap = match size.checked_add(slack) {
        Some(c) => c,
        None => return core::ptr::null_mut(),
    };
    let total = match core::mem::size_of::<Skb>()
        .checked_add(data_cap as usize)
        .and_then(|t| t.checked_add(core::mem::size_of::<SkbSharedInfo>()))
    {
        Some(t) => t,
        None => return core::ptr::null_mut(),
    };
    let layout = match alloc::alloc::Layout::from_size_align(total, core::mem::align_of::<Skb>()) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    // SAFETY: same construction as `alloc_etherdev`: checked
    // arithmetic + power-of-two alignment make `layout` valid;
    // `alloc_zeroed` failure is NULL-checked on the next line.
    let base = unsafe { alloc::alloc::alloc_zeroed(layout) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    let ptr = base as *mut Skb;
    // SAFETY: the block is exclusively ours; `data` and `head`
    // both point just past the Skb at the start of the zeroed
    // packet buffer (`data_cap` data bytes plus the shared-info trailer
    // follow because `total` includes both), `cap` is the data
    // area's size (`data_cap`), so `head <= data` and `head + cap`
    // bounds the data area, with the trailer addressable at
    // `head + cap` as skbuff.h requires, and `len` starts at 0
    // (Linux skb convention).
    unsafe {
        let data = base.add(core::mem::size_of::<Skb>());
        core::ptr::addr_of_mut!((*ptr).data).write(data);
        core::ptr::addr_of_mut!((*ptr).len).write(0);
        core::ptr::addr_of_mut!((*ptr).head).write(data);
        core::ptr::addr_of_mut!((*ptr).cap).write(data_cap);
    }
    let mut registry = SKBS.lock();
    match registry.free_slot() {
        Some(idx) => {
            registry.entries[idx] = SkbEntry {
                ptr,
                total_size: total,
                backing: SkbBacking::Owned,
                vlan_proto: 0,
                vlan_tci: 0,
                mac_len: 0,
            };
            ptr
        }
        None => {
            drop(registry);
            // SAFETY: exact-inverse dealloc of the never-published
            // block above (same layout/base).
            unsafe { alloc::alloc::dealloc(base, layout) };
            core::ptr::null_mut()
        }
    }
}

/// `build_skb` shape for the NAPI RX path (Linux `__build_skb`): build an skb
/// around an existing frag buffer of `frag_size` bytes, taking ownership of
/// it. The `Skb` header is a standalone allocation; `skb->head` is the frag
/// and the shared-info trailer is the frag's own tail
/// (`skb_end_pointer()`), exactly as Linux's `head_frag` skbs. The frag is
/// released by `kfree_skb` through `skb_free_frag`, never by the caller.
///
/// Returns NULL (and does *not* free the frag, as Linux's `__build_skb`
/// failure contract) when `data` is NULL, `frag_size` cannot hold the
/// shared-info trailer, or the skb registry is full.
pub(crate) fn build_skb_impl(data: *mut c_void, frag_size: u32) -> *mut Skb {
    if data.is_null() || (frag_size as usize) <= SKB_SHARED_INFO_ALIGNED {
        return core::ptr::null_mut();
    }
    let data_cap = frag_size as usize - SKB_SHARED_INFO_ALIGNED;
    let layout = alloc::alloc::Layout::new::<Skb>();
    // SAFETY: `layout` is the plain `Skb` layout (non-zero size, power-of-two
    // alignment); the returned block is either NULL (handled) or `Skb`-sized
    // and writable. It is not zeroed: every field is written below.
    let base = unsafe { alloc::alloc::alloc(layout) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    let ptr = base as *mut Skb;
    // SAFETY: the header block is exclusively ours and the frag is owned by
    // this call (caller contract: netdev_alloc_frag buffer of frag_size
    // bytes). `data_cap` leaves the trailer inside the frag, matching the
    // allocation's SKB_DATA_ALIGN(sizeof(shared_info)) budget.
    unsafe {
        let frag = data as *mut u8;
        core::ptr::addr_of_mut!((*ptr).data).write(frag);
        core::ptr::addr_of_mut!((*ptr).len).write(0);
        core::ptr::addr_of_mut!((*ptr).head).write(frag);
        core::ptr::addr_of_mut!((*ptr).cap).write(data_cap as u32);
        core::ptr::addr_of_mut!((*ptr).protocol).write(0);
        core::ptr::addr_of_mut!((*ptr).dev).write(core::ptr::null_mut());
        core::ptr::addr_of_mut!((*ptr).ip_summed).write(0);
        core::ptr::addr_of_mut!((*ptr).no_fcs).write(0);
        core::ptr::addr_of_mut!((*ptr).csum_start).write(0);
        core::ptr::addr_of_mut!((*ptr).csum_offset).write(0);
        core::ptr::addr_of_mut!((*ptr).data_len).write(0);
        core::ptr::addr_of_mut!((*ptr).truesize).write(0);
        // Linux's __finalize_skb_around zeroes the shared-info trailer.
        core::ptr::write_bytes(frag.add(data_cap), 0, core::mem::size_of::<SkbSharedInfo>());
    }
    let mut registry = SKBS.lock();
    match registry.free_slot() {
        Some(idx) => {
            registry.entries[idx] = SkbEntry {
                ptr,
                total_size: core::mem::size_of::<Skb>(),
                backing: SkbBacking::Frag,
                vlan_proto: 0,
                vlan_tci: 0,
                mac_len: 0,
            };
            ptr
        }
        None => {
            drop(registry);
            // SAFETY: exact-inverse deallocation of the never-published
            // header block above; the frag stays with the caller.
            unsafe { alloc::alloc::dealloc(base, layout) };
            core::ptr::null_mut()
        }
    }
}

/// `struct sk_buff *alloc_skb(unsigned int size, gfp_t flags)`
/// (skbuff.h) — allocate an skb whose packet buffer has room for
/// at least `size` bytes (`data == head` at the buffer start,
/// `cap >= size`, `len == 0`; allocations below `ETH_ZLEN` get tailroom
/// up to it, see `skb_alloc_impl`). NULL on failure/registry
/// exhaustion. See module docs for the `gfp` divergence.
///
/// # Safety (caller contract, per the header)
/// The returned skb (and its buffer, `skb->data[..size]`) is
/// exclusively the caller's until exactly one of
/// `kfree_skb`/`consume_skb`.
#[unsafe(no_mangle)]
pub extern "C" fn alloc_skb(size: u32, _flags: u32) -> *mut Skb {
    skb_alloc_impl(size)
}

/// `struct sk_buff *dev_alloc_skb(unsigned int size, gfp_t flags)`
/// (skbuff.h) — identical to `alloc_skb` in this skeleton (no
/// `NET_SKB_PAD` headroom reserved; see module docs).
///
/// # Safety (caller contract, per the header)
/// Same as `alloc_skb`.
#[unsafe(no_mangle)]
pub extern "C" fn dev_alloc_skb(size: u32, flags: u32) -> *mut Skb {
    alloc_skb(size, flags)
}

fn skb_free_impl(skb: *mut Skb, who: &str) {
    if skb.is_null() {
        return;
    }
    // Release the page references the skb owns through its paged-data
    // frags before the block goes back to the allocator (Linux's
    // skb_release_data semantics): skb_fill_page_desc only records a
    // frag - the caller transfers a page reference with it - so the
    // free path is the single place that drops them. Without this every
    // jumbo RX chain (including the driver's error paths, which just
    // dev_kfree_skb the chain) leaks one page per fragment.
    let mut frag_pages = [core::ptr::null_mut::<super::mm::Page>(); MAX_SKB_FRAGS];
    let mut nr_frags = 0usize;
    if let Some(shinfo) = shared_info(skb) {
        // SAFETY: `shinfo` is the trailer reserved by skb_alloc_impl and
        // `skb` is live per the caller contract; each recorded frag owns
        // exactly one page reference (skb_fill_page_desc contract).
        unsafe {
            nr_frags = core::ptr::addr_of!((*shinfo).nr_frags).read() as usize;
            nr_frags = nr_frags.min(MAX_SKB_FRAGS);
            for (i, slot) in frag_pages.iter_mut().enumerate().take(nr_frags) {
                let frag = core::ptr::addr_of_mut!((*shinfo).frags[i]);
                *slot = core::ptr::addr_of!((*frag).page).read() as *mut super::mm::Page;
                core::ptr::addr_of_mut!((*frag).page).write(core::ptr::null_mut());
            }
            core::ptr::addr_of_mut!((*shinfo).nr_frags).write(0);
        }
    }
    let entry = {
        let mut registry = SKBS.lock();
        let Some(idx) = registry.position(skb) else {
            panic!("linuxkpi: {who} on foreign/double-freed skb at {skb:p}");
        };
        let entry = registry.entries[idx];
        registry.entries[idx] = SkbEntry::EMPTY;
        entry
    };
    // SAFETY: `skb` came from our registry and has just been removed from
    // it, so this is the exact-inverse deallocation of what the allocator
    // handed out: for `Owned` the single block (header + packet buffer), for
    // `Frag` the standalone header block (the frag itself is released next,
    // Linux's skb_free_head for head_frag skbs).
    let header_layout =
        alloc::alloc::Layout::from_size_align(entry.total_size, core::mem::align_of::<Skb>())
            .expect("linuxkpi: corrupt skb registry size");
    let frag_head = if entry.backing == SkbBacking::Frag {
        // SAFETY: live skb per the caller contract; scalar field read before
        // the header block is released.
        Some(unsafe { core::ptr::addr_of!((*skb).head).read() })
    } else {
        None
    };
    unsafe { alloc::alloc::dealloc(skb as *mut u8, header_layout) };
    if let Some(head) = frag_head {
        skb_free_frag(head as *mut c_void);
    }
    // After the dealloc (AGENTS.md §1: never hold SKBS and
    // FRAME_ALLOCATOR at once - put_page takes the frame allocator).
    for page in frag_pages.into_iter().take(nr_frags) {
        if !page.is_null() {
            super::mm::put_page(page);
        }
    }
}

/// `void kfree_skb(struct sk_buff *skb)` (skbuff.h) — free an skb
/// from the alloc_skb family. NULL is a no-op; foreign/double
/// frees panic (module docs). Paged frags recorded by
/// `skb_fill_page_desc` are released with it (one page reference per
/// frag, Linux's `skb_release_data` ownership rule).
///
/// # Safety (caller contract, per the header)
/// `skb` must be NULL or a live, not-yet-freed alloc_skb skb.
#[unsafe(no_mangle)]
pub extern "C" fn kfree_skb(skb: *mut Skb) {
    skb_free_impl(skb, "kfree_skb");
}

/// `void consume_skb(struct sk_buff *skb)` (skbuff.h) — free an skb
/// whose packet was consumed. Behaviourally identical to
/// `kfree_skb` here (module docs).
///
/// # Safety (caller contract, per the header)
/// Same as `kfree_skb`.
#[unsafe(no_mangle)]
pub extern "C" fn consume_skb(skb: *mut Skb) {
    skb_free_impl(skb, "consume_skb");
}

// ---------------------------------------------------------------------------
// net_device state helpers (netdevice.h surface the C drivers link).
//
// The KPI net_device carries the fields the header models: `flags`
// (IFF_* bits), the embedded single `tx_queue`, and the `uc`/`mc`
// filter-list heads. Helpers below are exact over those fields; the ones
// that need kernel state the model does not have (byte-queue-limit
// accounting, per-queue arrays) are documented no-ops - they never fake
// state.
// ---------------------------------------------------------------------------

/// `IFF_UP` (if.h): administratively up. Written by `ndo_open` dispatch
/// below; the only flag `netif_running` tests.
const IFF_UP: u32 = 1 << 0;

/// `int netif_running(const struct net_device *dev)` (netdevice.h) -
/// nonzero iff the device is up (`IFF_UP` set by a successful
/// `ndo_open`). NULL is "not running".
///
/// # Safety (caller contract)
/// `dev` must be NULL or a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_running(dev: *const NetDevice) -> c_int {
    if dev.is_null() {
        return 0;
    }
    // SAFETY: live device per the contract; scalar field read.
    let flags = unsafe { core::ptr::addr_of!((*dev).flags).read() };
    ((flags & IFF_UP) != 0) as c_int
}

/// `int netif_xmit_stopped(const struct netdev_queue *dev_queue)`
/// (netdevice.h) - nonzero iff the queue was stopped.
///
/// # Safety (caller contract)
/// `dev_queue` must be NULL or a live queue.
#[unsafe(no_mangle)]
pub extern "C" fn netif_xmit_stopped(dev_queue: *const NetdevQueue) -> c_int {
    if dev_queue.is_null() {
        return 0;
    }
    // SAFETY: live queue per the contract; scalar field read.
    let stopped = unsafe { core::ptr::addr_of!((*dev_queue).stopped).read() };
    (stopped != 0) as c_int
}

fn set_tx_stopped(dev: *mut NetDevice, stopped: u32) {
    if dev.is_null() {
        return;
    }
    // SAFETY: live device per the caller contract; single scalar write.
    unsafe { core::ptr::addr_of_mut!((*dev).tx_queue.stopped).write(stopped) };
}

/// `void netif_device_detach(struct net_device *dev)` (netdevice.h) -
/// device is going away: stop the TX queue so nothing submits while the
/// hardware is being quiesced (the model's closest equivalent of Linux's
/// `__LINK_STATE_PRESENT` clear + `netif_tx_stop_all_queues`).
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_device_detach(dev: *mut NetDevice) {
    set_tx_stopped(dev, 1);
}

/// `void netif_device_attach(struct net_device *dev)` (netdevice.h) -
/// device is back: restart the TX queue (inverse of
/// [`netif_device_detach`]).
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_device_attach(dev: *mut NetDevice) {
    set_tx_stopped(dev, 0);
}

/// `void netif_tx_disable(struct net_device *dev)` (netdevice.h) - stop
/// every TX queue. One queue in this model.
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netif_tx_disable(dev: *mut NetDevice) {
    set_tx_stopped(dev, 1);
}

/// `void netdev_sent_queue(struct net_device *dev, unsigned int packets)`
/// (netdevice.h) - byte-queue-limit accounting: no-op, the KPI net_device
/// has no dql state (`netdev_completed_queue`/`netdev_reset_queue` below
/// are the matching pair). Documented gap, not a fake update.
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netdev_sent_queue(dev: *mut NetDevice, _packets: u32) {
    let _ = dev;
}

/// `void netdev_completed_queue(struct net_device *dev, unsigned int
/// packets, unsigned int bytes)` (netdevice.h) - see
/// [`netdev_sent_queue`]: no dql state to complete in this model.
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netdev_completed_queue(dev: *mut NetDevice, _packets: u32, _bytes: u32) {
    let _ = dev;
}

/// `void netdev_reset_queue(struct net_device *dev)` (netdevice.h) -
/// see [`netdev_sent_queue`]: no dql state to reset in this model.
///
/// # Safety (caller contract)
/// `dev` must be a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netdev_reset_queue(dev: *mut NetDevice) {
    let _ = dev;
}

/// `int netdev_uc_count(const struct net_device *dev)` (netdevice.h) -
/// number of entries in the unicast filter list (`dev->uc.count`).
///
/// # Safety (caller contract)
/// `dev` must be NULL or a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netdev_uc_count(dev: *const NetDevice) -> c_int {
    if dev.is_null() {
        return 0;
    }
    // SAFETY: live device per contract; scalar field read.
    unsafe { core::ptr::addr_of!((*dev).uc.count).read() }
}

/// `struct netdev_queue *netdev_get_tx_queue(const struct net_device *dev,
/// unsigned int index)` (netdevice.h) - the TX queue at `index`. This
/// model has exactly one queue (index 0); any other index is NULL rather
/// than an out-of-bounds pointer.
///
/// # Safety (caller contract)
/// `dev` must be NULL or a live net_device.
#[unsafe(no_mangle)]
pub extern "C" fn netdev_get_tx_queue(dev: *const NetDevice, index: u32) -> *mut NetdevQueue {
    if dev.is_null() || index != 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: live device; the embedded queue is the only one and lives as
    // long as the device. The C signature takes a const device but returns
    // the mutable queue pointer, as Linux does.
    unsafe { core::ptr::addr_of!((*dev).tx_queue) as *mut NetdevQueue }
}

/// `bool netdev_xmit_more(void)` (netdevice.h) - true when the stack is
/// still feeding the same queue. No per-CPU xmit_more state exists in the
/// KPI, so this is always false: the driver rings the doorbell every time
/// (correct, just without the batching optimisation).
#[unsafe(no_mangle)]
pub extern "C" fn netdev_xmit_more() -> bool {
    false
}

/// `int net_ratelimit(void)` (kernel.h) - may the caller print now?
/// printk has no rate limiter in this KPI, so this always allows (1),
/// matching Linux's answer when the bucket is full.
#[unsafe(no_mangle)]
pub extern "C" fn net_ratelimit() -> c_int {
    1
}

/// `EADDRNOTAVAIL` (errno.h) - `eth_validate_addr`'s failure code.
const EADDRNOTAVAIL: c_int = 99;

/// `is_zero_ether_addr` / `is_multicast_ether_addr` composition
/// (etherdevice.h): a usable unicast hardware address is neither all-zero
/// nor group-addressed.
///
/// # Safety (caller contract)
/// `addr` must point at 6 readable bytes.
unsafe fn is_valid_ether_addr(addr: *const u8) -> bool {
    // SAFETY: 6 bytes readable per the contract.
    let bytes = unsafe { core::slice::from_raw_parts(addr, 6) };
    let zero = bytes.iter().all(|&b| b == 0);
    let multicast = bytes[0] & 1 != 0;
    !zero && !multicast
}

/// `int eth_validate_addr(struct net_device *dev)` (etherdevice.h) -
/// 0 when `dev->dev_addr` is a valid unicast MAC, `-EADDRNOTAVAIL`
/// otherwise (Linux's code).
///
/// # Safety (caller contract)
/// `dev` must be a live net_device with `dev_addr` initialised.
#[unsafe(no_mangle)]
pub extern "C" fn eth_validate_addr(dev: *mut NetDevice) -> c_int {
    if dev.is_null() {
        return -EADDRNOTAVAIL;
    }
    // SAFETY: live device; dev_addr is an inline 6-byte array.
    let addr = unsafe { core::ptr::addr_of!((*dev).dev_addr) as *const u8 };
    // SAFETY: dev_addr is 6 bytes.
    if unsafe { is_valid_ether_addr(addr) } {
        0
    } else {
        -EADDRNOTAVAIL
    }
}

/// `ETH_ZLEN` (if_ether.h): minimum Ethernet frame length excluding FCS.
const ETH_ZLEN: u32 = 60;

/// `int eth_skb_pad(struct sk_buff *skb)` (etherdevice.h) - zero-pad the
/// frame to `ETH_ZLEN`. Returns 0 on success (already long enough, or the
/// padding fit and was written), or `-ENOMEM` after **consuming** `skb`
/// when the padding does not fit (Linux's `skb_pad` frees on failure, and
/// callers treat a non-zero return as "skb is gone").
///
/// # Safety (caller contract)
/// `skb` must be a live alloc_skb-family skb owned by the caller.
#[unsafe(no_mangle)]
pub extern "C" fn eth_skb_pad(skb: *mut Skb) -> c_int {
    const ENOMEM: c_int = 12;
    const EINVAL: c_int = 22;
    if skb.is_null() {
        return -EINVAL;
    }
    // SAFETY: live skb per the contract; head <= data and head + cap bound
    // the data area, so the tailroom arithmetic below stays inside it.
    unsafe {
        let (data, head, len, cap) = (
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).head).read(),
            core::ptr::addr_of!((*skb).len).read(),
            core::ptr::addr_of!((*skb).cap).read(),
        );
        if len >= ETH_ZLEN {
            return 0;
        }
        if data.is_null() || head.is_null() || data < head {
            kfree_skb(skb);
            return -ENOMEM;
        }
        let used = (data as usize - head as usize) + len as usize;
        let pad = (ETH_ZLEN - len) as usize;
        if used + pad > cap as usize {
            kfree_skb(skb);
            return -ENOMEM;
        }
        core::ptr::write_bytes(data.add(len as usize), 0, pad);
        core::ptr::addr_of_mut!((*skb).len).write(len + pad as u32);
    }
    0
}

// ---------------------------------------------------------------------------
// sk_buff helpers (skbuff.h / driver-facing helpers the C e1000 links).
// ---------------------------------------------------------------------------

/// The shared-info trailer of `skb`'s packet buffer (`skb_end_pointer()`,
/// reserved by `alloc_skb`), or None for a NULL/uninitialised skb.
pub(crate) fn shared_info(skb: *mut Skb) -> Option<*mut SkbSharedInfo> {
    if skb.is_null() {
        return None;
    }
    // SAFETY: live skb per every caller's contract; scalar fields.
    let (head, cap) = unsafe {
        (
            core::ptr::addr_of!((*skb).head).read(),
            core::ptr::addr_of!((*skb).cap).read(),
        )
    };
    if head.is_null() {
        return None;
    }
    // SAFETY: allocation invariant (skbuff.h): the data area is cap bytes
    // and the trailer was reserved immediately after it by skb_alloc_impl.
    Some(unsafe { head.add(cap as usize) as *mut SkbSharedInfo })
}

/// `void skb_fill_page_desc(struct sk_buff *skb, int i, struct page *page,
/// int off, int size)` (skbuff.h) - record fragment `i` in the shared
/// info and bump `nr_frags` to `i + 1`. Out-of-range indices are dropped
/// (the driver derives `i` from our own `nr_frags`, so this only guards
/// corruption; there is no error channel in the void signature).
///
/// # Safety (caller contract)
/// `skb` must be a live alloc_skb-family skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_fill_page_desc(
    skb: *mut Skb,
    i: c_int,
    page: *mut c_void,
    off: c_int,
    size: c_int,
) {
    if i < 0 || i as usize >= MAX_SKB_FRAGS {
        return;
    }
    let Some(shinfo) = shared_info(skb) else {
        return;
    };
    // SAFETY: `i` is in range and the trailer is inside the skb's
    // allocation (shared_info invariant); scalar writes only.
    unsafe {
        let frag = core::ptr::addr_of_mut!((*shinfo).frags[i as usize]);
        core::ptr::addr_of_mut!((*frag).page).write(page);
        core::ptr::addr_of_mut!((*frag).len).write(size as u32);
        core::ptr::addr_of_mut!((*frag).offset).write(off as u32);
        core::ptr::addr_of_mut!((*shinfo).nr_frags).write((i + 1) as u8);
    }
}

/// `void *netdev_alloc_frag(unsigned int fragsz)` (netdevice.h) -
/// allocate a `fragsz`-byte zeroed fragment buffer. Backed by the KPI
/// kmalloc family (`crates/linuxkpi`), whose prefix word lets
/// [`skb_free_frag`] release it without a size, as Linux's page-frag
/// cache does. The allocation is recorded in a side table because
/// drivers free the frag through an interior pointer (e1000 adds
/// `NET_SKB_PAD + NET_IP_ALIGN` headroom before freeing it), while the
/// kmalloc family needs the exact base.
#[unsafe(no_mangle)]
pub extern "C" fn netdev_alloc_frag(fragsz: u32) -> *mut c_void {
    let ptr = ::linuxkpi::kzalloc(fragsz as usize, ::linuxkpi::GFP_ATOMIC);
    if ptr.is_null() {
        return core::ptr::null_mut();
    }
    // Scope the table lock so the failure-path kfree never runs under it.
    let tracked = fragsz != 0 && {
        let mut table = FRAG_ALLOCS.lock();
        table.insert(ptr as usize, fragsz as usize)
    };
    if !tracked {
        // No tracking -> the eventual free would be a foreign-pointer
        // panic, and a zero-size frag cannot be addressed anyway:
        // fail the allocation honestly.
        ::linuxkpi::kfree(ptr);
        return core::ptr::null_mut();
    }
    ptr as *mut c_void
}

/// Max simultaneously outstanding `netdev_alloc_frag` buffers: the e1000 RX
/// ring posts 256 frags at a time plus TX/skb churn. Fixed-capacity so the
/// allocator is never called while the table lock is held.
const MAX_FRAGS: usize = 512;

/// Outstanding `(base, size)` frags; see `skb_free_frag`.
struct FragTable {
    entries: [(usize, usize); MAX_FRAGS],
    len: usize,
}

impl FragTable {
    const fn new() -> Self {
        Self {
            entries: [(0, 0); MAX_FRAGS],
            len: 0,
        }
    }

    fn position(&self, addr: usize) -> Option<usize> {
        self.entries[..self.len]
            .iter()
            .position(|&(base, size)| addr >= base && addr < base.saturating_add(size))
    }

    fn remove(&mut self, index: usize) -> usize {
        let base = self.entries[index].0;
        self.len -= 1;
        self.entries[index] = self.entries[self.len];
        self.entries[self.len] = (0, 0);
        base
    }

    fn insert(&mut self, base: usize, size: usize) -> bool {
        if self.len >= MAX_FRAGS {
            return false;
        }
        self.entries[self.len] = (base, size);
        self.len += 1;
        true
    }
}

/// Outstanding `netdev_alloc_frag` buffers as `(base, size)`: what lets
/// [`skb_free_frag`] resolve the interior pointer Linux's page-frag
/// allocator would resolve from the containing page. A leaf lock; entries
/// are removed on free, so a double free is loud.
static FRAG_ALLOCS: SpinLock<FragTable> = SpinLock::named("KPI_FRAGS", FragTable::new());

/// `void skb_free_frag(void *addr)` (netdevice.h) - release a
/// [`netdev_alloc_frag`] buffer. `addr` may point anywhere inside the
/// allocation (Linux frees the containing page). NULL is a no-op;
/// a foreign or double-freed pointer panics.
#[unsafe(no_mangle)]
pub extern "C" fn skb_free_frag(addr: *mut c_void) {
    if addr.is_null() {
        return;
    }
    let addr = addr as usize;
    let base = {
        let mut table = FRAG_ALLOCS.lock();
        match table.position(addr) {
            Some(index) => table.remove(index),
            None => panic!("linuxkpi: skb_free_frag on foreign/double-freed frag at {addr:#x}"),
        }
    };
    ::linuxkpi::kfree(base as *mut u8);
}

/// `dma_addr_t skb_frag_dma_map(struct device *dev, const skb_frag_t *frag,
/// size_t offset, size_t size, enum dma_data_direction dir)`
/// (skbuff.h) - map a fragment for DMA: `dma_map_page` over the frag's
/// page at `bv_offset + offset`.
///
/// # Safety (caller contract)
/// `frag` must describe a live page-backed fragment; the mapping must be
/// released with `dma_unmap_page` using the same size/direction.
#[unsafe(no_mangle)]
pub extern "C" fn skb_frag_dma_map(
    dev: *mut c_void,
    frag: *const SkbFrag,
    offset: usize,
    size: usize,
    dir: c_int,
) -> u64 {
    if frag.is_null() {
        return super::dma::DMA_MAPPING_ERROR;
    }
    // SAFETY: live frag per the contract; scalar fields.
    let (page, bv_offset) = unsafe {
        (
            core::ptr::addr_of!((*frag).page).read(),
            core::ptr::addr_of!((*frag).offset).read(),
        )
    };
    super::dma::dma_map_page(dev, page, bv_offset as usize + offset, size, dir)
}

/// `int skb_cow_head(struct sk_buff *skb, unsigned int headroom)`
/// (skbuff.h) - ensure `headroom` bytes in front of `data`. 0 when already
/// present, `-ENOMEM` when not: this KPI has no skb reallocation/expansion
/// path, so a shortfall fails closed (driver drops the frame) instead of
/// silently writing outside the buffer.
///
/// # Safety (caller contract)
/// `skb` must be a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_cow_head(skb: *mut Skb, headroom: u32) -> c_int {
    const ENOMEM: c_int = 12;
    const EINVAL: c_int = 22;
    if skb.is_null() {
        return -EINVAL;
    }
    // SAFETY: live skb; scalar fields.
    let (data, head) = unsafe {
        (
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).head).read(),
        )
    };
    if data.is_null() || head.is_null() || data < head {
        return -EINVAL;
    }
    if (data as usize - head as usize) >= headroom as usize {
        0
    } else {
        -ENOMEM
    }
}

/// `void skb_tx_timestamp(struct sk_buff *skb)` (skbuff.h) - TX timestamp
/// hook (PTP / SO_TIMESTAMPING). No timestamping infrastructure exists in
/// the KPI: no-op, documented.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_tx_timestamp(skb: *mut Skb) {
    let _ = skb;
}

/// `int skb_vlan_tag_present(const struct sk_buff *skb)` (skbuff.h) -
/// whether a hardware-accelerated VLAN tag is recorded on the skb. Linux
/// v6.12 spells this `!!skb->vlan_all` (the `vlan_proto`/`vlan_tci` union);
/// the KPI stores the same pair in the skb registry, so the predicate is
/// the same: nonzero tag word. NULL/foreign skbs have no tag.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_vlan_tag_present(skb: *const Skb) -> c_int {
    let (proto, tci, _) = skb_meta(skb);
    ((proto != 0) || (tci != 0)) as c_int
}

/// `u16 skb_vlan_tag_get(const struct sk_buff *skb)` (skbuff.h) - the
/// recorded VLAN TCI (`skb->vlan_tci`), 0 when no tag is present.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_vlan_tag_get(skb: *const Skb) -> u16 {
    skb_meta(skb).1
}

/// `void __vlan_hwaccel_put_tag(struct sk_buff *skb, __be16 vlan_proto,
/// u16 vlan_tci)` (if_vlan.h, Linux v6.12) - record an accelerated VLAN
/// tag (`skb->vlan_proto`/`skb->vlan_tci`; the KPI mirror keeps the pair in
/// the skb registry because struct sk_buff has no VLAN fields).
///
/// # Safety (caller contract)
/// `skb` must be a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn __vlan_hwaccel_put_tag(skb: *mut Skb, vlan_proto: u16, vlan_tci: u16) {
    skb_set_vlan_tag(skb, vlan_proto, vlan_tci);
}

/// `int pskb_trim(struct sk_buff *skb, unsigned int len)` (skbuff.h) -
/// shrink the packet to `len` bytes (no-op when already shorter), following
/// Linux's `___pskb_trim`: frags beyond the new length are released (their
/// page references dropped) and the last kept frag is shortened; `data_len`
/// and `len` are re-accounted. `frag_list` is never populated in this KPI,
/// so the list walk is not modelled. Returns 0 (the only failure Linux has
/// here is a failed header expansion, which cannot happen: no clones).
///
/// # Safety (caller contract)
/// `skb` must be a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn pskb_trim(skb: *mut Skb, len: u32) -> c_int {
    if skb.is_null() {
        return -EINVAL;
    }
    // SAFETY: live skb; scalar fields.
    let (cur_len, data_len) = unsafe {
        (
            core::ptr::addr_of!((*skb).len).read(),
            core::ptr::addr_of!((*skb).data_len).read(),
        )
    };
    if len >= cur_len {
        return 0;
    }
    let mut dropped = [core::ptr::null_mut::<super::mm::Page>(); MAX_SKB_FRAGS];
    let mut nr_dropped = 0usize;
    if let Some(shinfo) = shared_info(skb) {
        // SAFETY: `shinfo` is the trailer reserved by skb_alloc_impl and
        // `skb` is live per the caller contract; the page reference of each
        // recorded frag is owned by the skb (skb_fill_page_desc contract), so
        // releasing a dropped frag's reference here is the accounting Linux's
        // ___pskb_trim does with skb_frag_unref.
        unsafe {
            let nfrags =
                (core::ptr::addr_of!((*shinfo).nr_frags).read() as usize).min(MAX_SKB_FRAGS);
            let mut offset = (cur_len - data_len) as usize; // skb_headlen
            let mut i = 0usize;
            if offset < len as usize {
                while i < nfrags {
                    let frag = core::ptr::addr_of_mut!((*shinfo).frags[i]);
                    let end = offset + core::ptr::addr_of!((*frag).len).read() as usize;
                    if end < len as usize {
                        offset = end;
                        i += 1;
                        continue;
                    }
                    core::ptr::addr_of_mut!((*frag).len).write((len as usize - offset) as u32);
                    i += 1;
                    break;
                }
            }
            core::ptr::addr_of_mut!((*shinfo).nr_frags).write(i as u8);
            while i < nfrags {
                let frag = core::ptr::addr_of_mut!((*shinfo).frags[i]);
                dropped[nr_dropped] =
                    core::ptr::addr_of!((*frag).page).read() as *mut super::mm::Page;
                nr_dropped += 1;
                core::ptr::addr_of_mut!((*frag).page).write(core::ptr::null_mut());
                i += 1;
            }
            // done: re-account the packet (Linux ___pskb_trim tail).
            let headlen = cur_len - data_len;
            if len > headlen {
                core::ptr::addr_of_mut!((*skb).data_len).write(data_len - (cur_len - len));
                core::ptr::addr_of_mut!((*skb).len).write(len);
            } else {
                core::ptr::addr_of_mut!((*skb).len).write(len);
                core::ptr::addr_of_mut!((*skb).data_len).write(0);
            }
        }
    } else {
        // No shared-info trailer (should not happen for a live skb): keep
        // the linear part honest only.
        // SAFETY: live skb; scalar fields.
        unsafe {
            core::ptr::addr_of_mut!((*skb).len).write(len);
            core::ptr::addr_of_mut!((*skb).data_len).write(0);
        }
    }
    // After the shinfo update (AGENTS.md §1: put_page takes FRAME_ALLOCATOR,
    // which must not be held with any KPI lock).
    for page in dropped.into_iter().take(nr_dropped) {
        if !page.is_null() {
            super::mm::put_page(page);
        }
    }
    0
}

/// `unsigned char *__pskb_pull_tail(struct sk_buff *skb, int delta)`
/// (skbuff.h) - make `delta` bytes available in the linear part. Pulling
/// paged data into the linear area is not implemented (no scatter-gather
/// copy path), so this succeeds only when the linear part already holds
/// `delta` bytes (`skb_headlen`), and returns NULL otherwise - an honest
/// failure, never a pointer the caller could read past the linear data.
/// NULL also for a NULL skb or a negative/oversized `delta`, as Linux.
///
/// # Safety (caller contract)
/// `skb` must be a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn __pskb_pull_tail(skb: *mut Skb, delta: c_int) -> *mut u8 {
    if skb.is_null() || delta < 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: live skb; scalar fields.
    unsafe {
        let (len, data_len) = (
            core::ptr::addr_of!((*skb).len).read(),
            core::ptr::addr_of!((*skb).data_len).read(),
        );
        let headlen = len.saturating_sub(data_len);
        if delta as u32 > len || delta as u32 > headlen {
            return core::ptr::null_mut();
        }
        core::ptr::addr_of!((*skb).data).read()
    }
}

/// `int skb_checksum_none_assert(const struct sk_buff *skb)` (skbuff.h) -
/// Linux's `WARN_ON(skb->ip_summed != CHECKSUM_NONE)` expressed as the
/// adapter declares it (int): 1 when the assertion holds, 0 otherwise.
/// No warning side effect: the KPI print path is not rate-limited.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_checksum_none_assert(skb: *const Skb) -> c_int {
    if skb.is_null() {
        return 1;
    }
    // SAFETY: live skb; scalar field.
    unsafe { (core::ptr::addr_of!((*skb).ip_summed).read() == 0) as c_int }
}

/// `unsigned int skb_checksum_start_offset(const struct sk_buff *skb)`
/// (skbuff.h) - `csum_start` relative to the current data pointer
/// (saturating at 0 rather than wrapping).
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_checksum_start_offset(skb: *const Skb) -> u32 {
    if skb.is_null() {
        return 0;
    }
    // SAFETY: live skb; scalar fields.
    unsafe {
        let (csum_start, data, head) = (
            core::ptr::addr_of!((*skb).csum_start).read() as u32,
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).head).read(),
        );
        let headroom = if data.is_null() || head.is_null() || data < head {
            0
        } else {
            data as usize - head as usize
        };
        csum_start.saturating_sub(headroom as u32)
    }
}

/// `int skb_network_offset(const struct sk_buff *skb)` (skbuff.h) -
/// network header offset. The KPI skb mirror has no `network_header`
/// field (skbuff.h documents the field set) and no code in the tree sets
/// one, so the network header coincides with `data`: 0.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_network_offset(skb: *const Skb) -> c_int {
    let _ = skb;
    0
}

/// `int skb_transport_offset(const struct sk_buff *skb)` (skbuff.h) -
/// transport header offset; see [`skb_network_offset`]: no
/// `transport_header` field, 0.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_transport_offset(skb: *const Skb) -> c_int {
    let _ = skb;
    0
}

/// `unsigned int skb_tcp_all_headers(const struct sk_buff *skb)`
/// (skbuff.h) - transport offset plus TCP header length. With the
/// transport header at `data` (see [`skb_transport_offset`]) this reads
/// the TCP data-offset nibble from `data[12]`; 20 (the minimum) when the
/// packet is too short to carry it.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn skb_tcp_all_headers(skb: *const Skb) -> u32 {
    if skb.is_null() {
        return 0;
    }
    // SAFETY: live skb; the 13-byte read is bounds-checked against len.
    unsafe {
        let (data, len) = (
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).len).read(),
        );
        if data.is_null() || len < 13 {
            return 20;
        }
        let doff = (data.add(12).read() >> 4) as u32;
        (doff * 4).max(20)
    }
}

/// `struct iphdr *ip_hdr(const struct sk_buff *skb)` (ip.h) - the IPv4
/// header. No `network_header` field exists in the KPI skb mirror (see
/// [`skb_network_offset`]), so this returns `skb->data` - the documented
/// approximation, always inside the skb's own buffer.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb; the caller parses only when the
/// frame actually carries the header.
#[unsafe(no_mangle)]
pub extern "C" fn ip_hdr(skb: *const Skb) -> *mut u8 {
    if skb.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: live skb; scalar field.
    unsafe { core::ptr::addr_of!((*skb).data).read() }
}

/// `struct ipv6hdr *ipv6_hdr(const struct sk_buff *skb)` (ipv6.h) - see
/// [`ip_hdr`]: `skb->data` under the no-header-offset model.
///
/// # Safety (caller contract)
/// As `ip_hdr`.
#[unsafe(no_mangle)]
pub extern "C" fn ipv6_hdr(skb: *const Skb) -> *mut u8 {
    ip_hdr(skb)
}

/// `struct tcphdr *tcp_hdr(const struct sk_buff *skb)` (tcp.h) - see
/// [`ip_hdr`]: `skb->data` under the no-header-offset model.
///
/// # Safety (caller contract)
/// As `ip_hdr`.
#[unsafe(no_mangle)]
pub extern "C" fn tcp_hdr(skb: *const Skb) -> *mut u8 {
    ip_hdr(skb)
}

/// `int tcp_v6_gso_csum_prep(struct sk_buff *skb)` (ip6_checksum.h) -
/// prepare an IPv6/TCP GSO skb for checksum offload. The KPI cannot locate
/// the IPv6/TCP headers (no header offsets, see [`ip_hdr`]), so the header
/// writes cannot be done; returns `-EOPNOTSUPP` instead of Linux's 0 - a
/// fake success here would claim a prepared checksum. TSO on the KPI
/// e1000 is not part of this bring-up (RX is); the driver currently
/// ignores the return value, so a v6 TSO frame would be sent unmodified
/// (documented gap, never hidden).
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live skb.
#[unsafe(no_mangle)]
pub extern "C" fn tcp_v6_gso_csum_prep(skb: *mut Skb) -> c_int {
    const EOPNOTSUPP: c_int = 95;
    let _ = skb;
    -EOPNOTSUPP
}
