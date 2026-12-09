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
//!   pins only "0 or a negative errno"). An empty name is
//!   auto-assigned the smallest free `eth<N>` (written back into
//!   the struct, as Linux does); a name with no NUL in `IFNAMSIZ`
//!   bytes is rejected `-EINVAL`.
//! - skb allocation/free: one block holding the `sk_buff` followed
//!   by `size` bytes of packet buffer; `data` and `head` both
//!   point at the buffer start, `cap` is that buffer's size
//!   (`size`, i.e. the allocation total minus the `Skb` header),
//!   `len` starts at 0, and a sized registry entry makes
//!   `kfree_skb`/`consume_skb` able to reconstruct the layout and
//!   reject foreign/double frees.
//!
//! Oracle live bring-up slice (stage 1, kernel-feature gated): the
//! `ndo_open`/`ndo_start_xmit` ops vtable IS dispatched from Rust
//! glue (`ndo_open`/`ndo_start_xmit` below), and RX frames handed
//! to `netif_receive_skb` are copied into a kernel RX queue the
//! smoltcp device glue drains (`pop_rx`). Still absent: NAPI,
//! ethtool, link-state, userspace visibility (no `/proc/net`/
//! `ioctl` surface), and IRQ delivery (poll-driven). `register_
//! netdev` itself still records identity only -- dispatch happens
//! in the glue right after registration, as `dev_open` would in
//! Linux. There is no `IFF_RUNNING` bookkeeping; the oracle's
//! own `running` flag is the live state.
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

use core::ffi::c_int;

use crate::arch::sync::spinlock::SpinLock;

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

/// Mirror of `struct net_device` (netdevice.h), field-for-field.
/// `name` holds raw bytes (the C `char[16]` may be unterminated —
/// registration validates the NUL).
///
/// `netdev_ops` is deliberately opaque (`*const c_void`, matching
/// the existing `dev` field's style): the C `struct
/// net_device_ops` vtable (32 bytes: four function pointers) is
/// not mirrored as a Rust vtable, and no kernel code here calls
/// through it. See `MIRRORS.md`.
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
}

/// Mirror of `struct sk_buff` (skbuff.h), field-for-field.
/// `head` is the start of the allocation's packet buffer and
/// `cap` its size in bytes (see `alloc_skb`); for live skbs from
/// that family `head <= data` and `head + cap` bounds every byte
/// the skbuff.h helpers touch.
#[repr(C)]
pub struct Skb {
    pub data: *mut u8,
    pub len: u32,
    pub head: *mut u8,
    pub cap: u32,
}

const _: () = {
    assert!(core::mem::size_of::<NetDevice>() == 96);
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
    assert!(core::mem::size_of::<NetdevQueue>() == 4);
    assert!(core::mem::align_of::<NetdevQueue>() == 4);
    assert!(core::mem::offset_of!(NetdevQueue, stopped) == 0);
    assert!(core::mem::size_of::<Skb>() == 32);
    assert!(core::mem::align_of::<Skb>() == 8);
    assert!(core::mem::offset_of!(Skb, data) == 0);
    assert!(core::mem::offset_of!(Skb, len) == 8);
    assert!(core::mem::offset_of!(Skb, head) == 16);
    assert!(core::mem::offset_of!(Skb, cap) == 24);
};

/// `IFNAMSIZ` (netdevice.h).
const IFNAMSIZ: usize = 16;
/// Max live net_devices (see module docs).
const MAX_DEVICES: usize = 16;
/// Max live skbs (see module docs). 64: the virtio-net oracle's
/// 32 posted RX skbs plus TX skbs must coexist.
const MAX_SKBS: usize = 64;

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

#[derive(Clone, Copy)]
struct SkbEntry {
    ptr: *mut Skb,
    total_size: usize,
}

impl SkbEntry {
    const EMPTY: Self = Self {
        ptr: core::ptr::null_mut(),
        total_size: 0,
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
/// `tx_queue.stopped` 0. No other defaults are invented here —
/// the driver sets `netdev_ops`/`mtu`/`flags` as it sees fit
/// before registration, and registration does not set them.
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
/// record identity (name/MAC snapshot, auto-naming if empty) in
/// the KPI registry and return 0. See the module docs for the
/// pinned errno conventions and for what registration does *not*
/// yet do (no ops/link/userspace surface).
///
/// # Safety (caller contract, per the header)
/// `dev` must be NULL (returns `-EINVAL`) or a live device from
/// `alloc_etherdev` whose identity fields are fully initialised.
#[unsafe(no_mangle)]
pub extern "C" fn register_netdev(dev: *mut NetDevice) -> c_int {
    if dev.is_null() {
        return -EINVAL;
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
    if name[0] == 0 {
        // Auto-name eth<N> with the smallest index not taken by a
        // registered device, and write it back into the struct.
        let mut n: u32 = 0;
        loop {
            let mut candidate = [0u8; IFNAMSIZ];
            let stem = b"eth";
            candidate[..3].copy_from_slice(stem);
            // n < 10^digits fits IFNAMSIZ for any realistic count;
            // digits are written least-significant-first from the end.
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
            for i in 0..dlen {
                candidate[3 + i] = digits[dlen - 1 - i];
            }
            let taken = registry
                .entries
                .iter()
                .any(|e| e.registered && name_bytes_equal(&e.name, &candidate[..3 + dlen]));
            if !taken {
                // SAFETY: `dev` is a live, unregistered device the
                // caller owns; writing its name back during
                // registration mirrors Linux auto-naming. The full
                // 16-byte array write keeps the field consistent.
                unsafe {
                    core::ptr::addr_of_mut!((*dev).name).write(candidate);
                }
                registry.entries[idx].name = candidate;
                break;
            }
            n += 1;
        }
    } else {
        if name.iter().all(|&b| b != 0) {
            return -EINVAL;
        }
        let name_len = name.iter().position(|&b| b == 0).unwrap_or(IFNAMSIZ);
        let duplicate = registry
            .entries
            .iter()
            .any(|e| e.registered && name_bytes_equal(&e.name, &name[..name_len]));
        if duplicate {
            return -EEXIST;
        }
        registry.entries[idx].name = name;
    }
    registry.entries[idx].dev_addr = dev_addr;
    registry.entries[idx].registered = true;
    0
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

/// Mirror of `struct net_device_ops` (netdevice.h), field-for-field:
/// four function pointers. `ndo_get_stats64`'s second argument is
/// `struct rtnl_link_stats64 *`, kept opaque here (the zeroed
/// storage only ever receives it from the caller).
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
            Some(f) => f(dev),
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

/// `int netif_receive_skb(struct net_device *dev, struct sk_buff
/// *skb)` (netdevice.h) — hand a received frame to the kernel
/// stack. This implementation always consumes the skb (copies the
/// frame into the RX queue, then frees it) and returns 0; on a
/// copy allocation failure the frame is dropped but still
/// consumed+freed, still 0, so callers must never free after the
/// call (Linux ownership rule).
///
/// # Safety (caller contract, per the header)
/// `skb` must be a live alloc_skb-family skb the caller transfers
/// ownership of; `dev` its receiving device (identity only here).
#[unsafe(no_mangle)]
pub extern "C" fn netif_receive_skb(_dev: *mut NetDevice, skb: *mut Skb) -> c_int {
    if skb.is_null() {
        return 0;
    }
    // SAFETY: per the caller contract, `skb` is live with
    // head <= data and data+len within cap (skbuff.h invariant);
    // the byte copy stays inside that range by construction.
    let frame: Option<alloc::vec::Vec<u8>> = unsafe {
        let data = (*skb).data;
        let len = (*skb).len as usize;
        if data.is_null() {
            None
        } else {
            let mut v = alloc::vec::Vec::with_capacity(len);
            v.extend_from_slice(core::slice::from_raw_parts(data, len));
            Some(v)
        }
    };
    if let Some(frame) = frame {
        RX_QUEUE.lock().push_back(frame);
    }
    skb_free_impl(skb, "netif_receive_skb");
    0
}

// ---------------------------------------------------------------------------
// skb allocation/free (skbuff.h)
// ---------------------------------------------------------------------------

fn skb_alloc_impl(size: u32) -> *mut Skb {
    let total = match core::mem::size_of::<Skb>().checked_add(size as usize) {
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
    // packet buffer (`size` bytes follow because `total`
    // includes them), `cap` is that buffer's size (`size`, i.e.
    // `total` minus the `Skb` header — so `head <= data` and
    // `head + cap` bounds the buffer, as skbuff.h requires), and
    // `len` starts at 0 (Linux skb convention).
    unsafe {
        let data = base.add(core::mem::size_of::<Skb>());
        core::ptr::addr_of_mut!((*ptr).data).write(data);
        core::ptr::addr_of_mut!((*ptr).len).write(0);
        core::ptr::addr_of_mut!((*ptr).head).write(data);
        core::ptr::addr_of_mut!((*ptr).cap).write(size);
    }
    let mut registry = SKBS.lock();
    match registry.free_slot() {
        Some(idx) => {
            registry.entries[idx] = SkbEntry {
                ptr,
                total_size: total,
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

/// `struct sk_buff *alloc_skb(unsigned int size, gfp_t flags)`
/// (skbuff.h) — allocate an skb whose packet buffer has room for
/// `size` bytes (`data == head` at the buffer start, `cap ==
/// size`, `len == 0`). NULL on failure/registry exhaustion. See
/// module docs for the `gfp` divergence.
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
    let layout = {
        let mut registry = SKBS.lock();
        let Some(idx) = registry.position(skb) else {
            panic!("linuxkpi: {who} on foreign/double-freed skb at {skb:p}");
        };
        let entry = registry.entries[idx];
        registry.entries[idx] = SkbEntry::EMPTY;
        alloc::alloc::Layout::from_size_align(entry.total_size, core::mem::align_of::<Skb>())
            .expect("linuxkpi: corrupt skb registry size")
    };
    // SAFETY: `skb` came from our registry with this exact layout
    // (recorded at allocation) and has just been removed from it;
    // this is the exact-inverse deallocation of the single block
    // (header + packet buffer).
    unsafe { alloc::alloc::dealloc(skb as *mut u8, layout) };
}

/// `void kfree_skb(struct sk_buff *skb)` (skbuff.h) — free an skb
/// from the alloc_skb family. NULL is a no-op; foreign/double
/// frees panic (module docs).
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
