// ponytail: single global SocketSet, 10.0.2.15/24 gw 10.0.2.2, MAC 52:54:00:12:34:56
// ponytail: single global Interface + SocketSet, static IP, no DHCP, smoltcp default ARP
//
// Feature set (N1): the interface runs smoltcp with proto-ipv4/-ipv6
// (+ their fragmenters), proto-igmp, socket-tcp/-udp/-icmp and
// (feature-gated) socket-dhcpv4. There is no `proto-icmp` or
// `multicast` smoltcp feature in 0.11 - ICMP is part of the IP
// protocols and IPv4 multicast membership is `proto-igmp`.
//
// Global interface/socket storage: NET/SOCKETS below are the root
// network namespace's storage. Per-netns storage exists on
// `NetNamespace` (fs/ns.rs); `iface_for`/`sockets_for` select between
// the two by namespace. The initial namespace keeps using the globals
// (the boot path is unchanged, byte for byte); a child namespace gets
// its own loopback-only Interface + SocketSet, built lazily by
// `ensure_netns_stack` and polled on demand by that namespace's own
// syscalls (`poll_ns`, `net::poll` remains the initial namespace's
// timer/idle poll). The NIC, its RX IRQ drain and the timer poll stay
// bound to the initial namespace. Remaining global accesses are listed
// in artifacts/net-ns-events/REPORT.md.
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use core::sync::atomic::{AtomicU32, Ordering};

use smoltcp::{
    iface::{Config, Interface, SocketSet, SocketStorage},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    time::Instant,
    wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv6Address},
};

use crate::sync::spinlock::{RawSpinLockGuard, SpinLock};
use crate::fs::ns::NetNamespace;

pub static NET: crate::sync::spinlock::RawSpinLock<Option<Interface>> =
    crate::sync::spinlock::RawSpinLock::new(None);
// ponytail: Option wrapper because SocketSet::new is not const — init() replaces None with Some
pub static SOCKETS: crate::sync::spinlock::RawSpinLock<Option<SocketSet<'static>>> =
    crate::sync::spinlock::RawSpinLock::new(None);

// ── Network-namespace storage selection (N10) ──────────────────────────────
//
// NET/SOCKETS above are the *initial* network namespace's storage (see
// `NetNamespace` in fs/ns.rs): the boot path, `poll()` and the timer-driven
// stack use them directly. The helpers below select storage by namespace:
//
//   netns.is_root == true  -> the global NET/SOCKETS statics
//   netns.is_root == false -> NetNamespace::iface/sockets (own storage)
//
// The write side (`ensure_netns_stack`) builds a child namespace's
// loopback-only stack (127.0.0.1/8, ::1/128, no NIC) when its first socket
// is created; the socket data path resolves every set/interface through
// the *owning socket's* netns (`InetInner::netns` / `UdpInner::netns`),
// not the caller's. Remaining direct global accesses are listed in
// artifacts/net-ns-events/REPORT.md.
//
// Lock order (AGENTS.md §1): these are the same innermost leaf locks as
// before - never take process.lock() or a socket inner lock while holding
// one. current_netns() resolves and releases process.lock() first,
// callers clone the netns out of a socket inner and drop that guard before
// locking a set, and no caller holds a set/interface guard across
// `poll_ns` (which takes them itself, with try_lock).

/// Resolve the calling thread's network namespace. None only before the
/// first process exists (early boot), where the initial namespace is
/// implied by the global storage anyway.
pub fn current_netns() -> Option<Arc<NetNamespace>> {
    let thread = crate::tasks::current_thread()?;
    let process = crate::tasks::thread_process(&thread);
    let netns = process.lock().namespaces.netns.clone();
    Some(netns)
}

/// Build a child namespace's loopback-only stack if it does not exist yet.
///
/// The initial namespace never enters here: its storage is the global
/// NET/SOCKETS statics, initialized by `init()`. For a child, the
/// Interface carries only 127.0.0.1/8 and ::1/128 - Linux gives every
/// fresh network namespace a loopback device and nothing else - and the
/// SocketSet starts empty. Idempotent: the fast path is a try_lock probe,
/// the slow path re-checks under the lock.
///
/// Lock order: interface first, then socket set (same order as
/// `poll_ns`/`poll`), and the caller must hold neither. Both locks are
/// released before returning.
pub fn ensure_netns_stack(netns: &NetNamespace) {
    if netns.is_root {
        return;
    }
    let iface_ready = netns.iface.try_lock().map_or(false, |g| g.is_some());
    let sockets_ready = netns.sockets.try_lock().map_or(false, |g| g.is_some());
    if iface_ready && sockets_ready {
        return;
    }
    if !iface_ready {
        // Resolve the MAC before taking the interface lock: own_mac() reads
        // the WiFi link (a leaf) and no net path nests a net lock over it.
        let mac = own_mac();
        let mut guard = netns.iface.lock();
        if guard.is_none() {
            let now = Instant::from_millis(crate::time::TICKS.load(Ordering::Relaxed) as i64);
            let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
            // A child namespace owns no NIC: the WiFi link belongs to the
            // initial namespace, so its device never routes through it.
            let mut device = VirtioNetDevice {
                ns_tag: netns.id,
                root: false,
                wlan: false,
                mac,
            };
            let mut iface = Interface::new(config, &mut device, now);
            iface.update_ip_addrs(|addrs| {
                // Loopback only: 127/8 and ::1 are the addresses a fresh
                // namespace has (Linux: lo down, no external interface).
                // v4 first, matching the initial namespace's order.
                let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
                let _ = addrs.push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 128));
            });
            *guard = Some(iface);
        }
    }
    if !sockets_ready {
        let mut guard = netns.sockets.lock();
        if guard.is_none() {
            *guard = Some(SocketSet::new(vec![] as alloc::vec::Vec<SocketStorage<'static>>));
        }
    }
}

/// Lock `netns`'s interface storage, blocking (syscall context only).
pub fn iface_for(netns: &NetNamespace) -> RawSpinLockGuard<'_, Option<Interface>> {
    if netns.is_root {
        NET.lock()
    } else {
        netns.iface.lock()
    }
}

/// try_lock variant of [`iface_for`] for paths that must not block
/// (poll/readiness/netlink reads). None when the storage is contended.
pub fn try_iface_for(netns: &NetNamespace) -> Option<RawSpinLockGuard<'_, Option<Interface>>> {
    if netns.is_root {
        NET.try_lock()
    } else {
        netns.iface.try_lock()
    }
}

/// Lock `netns`'s socket set, blocking (socket syscall paths).
pub fn sockets_for(netns: &NetNamespace) -> RawSpinLockGuard<'_, Option<SocketSet<'static>>> {
    if netns.is_root {
        SOCKETS.lock()
    } else {
        netns.sockets.lock()
    }
}

/// try_lock variant of [`sockets_for`] for probe/readiness paths.
pub fn try_sockets_for(netns: &NetNamespace) -> Option<RawSpinLockGuard<'_, Option<SocketSet<'static>>>> {
    if netns.is_root {
        SOCKETS.try_lock()
    } else {
        netns.sockets.try_lock()
    }
}


/// DHCPv4 socket handle when the `net-dhcp` feature is enabled
/// (init() adds the socket; poll() applies its events). Empty in the
/// default build, which keeps the static 10.0.2.15/24 configuration.
#[cfg(feature = "net-dhcp")]
static DHCP_HANDLE: SpinLock<Option<smoltcp::iface::SocketHandle>> = SpinLock::new(None);

/// Loopback shunt queue: full Ethernet frames that egressed toward a
/// namespace-local address and must be re-delivered to that namespace's
/// own ingress instead of the wire (smoltcp 0.11 has no local-delivery
/// shortcut and no public neighbor-cache insert). Each frame is tagged
/// with the namespace that queued it - `ROOT_NS_TAG` for the initial
/// namespace, `NetNamespace::id` otherwise - so one namespace's loopback
/// frame can never be delivered to another namespace's interface.
/// Leaf lock, taken only inside poll with try_lock; bounded drop-tail
/// (TCP retransmits, UDP drops, exactly as on a real link).
static LO_QUEUE: SpinLock<VecDeque<(u64, alloc::vec::Vec<u8>)>> = SpinLock::new(VecDeque::new());
const LO_QUEUE_MAX: usize = 128;

/// Loopback-shunt tag of the initial namespace. Real NetNamespace ids are
/// >= 0xF000_0301 (NEXT_NETNS_ID in fs/ns.rs), so 0 never names a live
/// child namespace.
const ROOT_NS_TAG: u64 = 0;

fn is_loopback_v4(octets: &[u8]) -> bool {
    octets.len() == 4 && octets[0] == 127
}

/// Our own IPv6 unicast addresses, as raw bytes: fec0::15 (the QEMU
/// slirp guest address assigned in `init`), ::1 (the v6 loopback -
/// always local, exactly like 127/8 on the v4 side), and fe80::15
/// (link-local). Shared with the netlink RTM_GETADDR dump so the
/// reported address list cannot drift from the local-delivery check.
pub fn local_v6_addrs() -> [[u8; 16]; 3] {
    let mut slirp_guest = [0u8; 16];
    slirp_guest[0] = 0xfe;
    slirp_guest[1] = 0xc0;
    slirp_guest[15] = 0x15;
    let mut loopback = [0u8; 16];
    loopback[15] = 1;
    let mut link_local = [0u8; 16];
    link_local[0] = 0xfe;
    link_local[1] = 0x80;
    link_local[15] = 0x15;
    [slirp_guest, loopback, link_local]
}

/// True when an IPv6 destination must be re-delivered to our own
/// ingress instead of the wire: one of our unicast addresses, or a
/// solicited-node multicast (ff02::1:ffXX:XXXX) for one of them. The
/// latter is what lets smoltcp resolve a neighbor for our own address:
/// it answers NS for its ip_addrs, so pushing the NS back fills the
/// neighbor cache (no synthesized frame needed - the NS itself carries
/// our link-layer address).
fn is_local_v6(dst: &[u8; 16]) -> bool {
    let addrs = local_v6_addrs();
    if addrs.contains(dst) {
        return true;
    }
    dst[0] == 0xff
        && dst[1] == 0x02
        && dst[11] == 0x01
        && dst[12] == 0xff
        && addrs.iter().any(|a| dst[13..16] == a[13..16])
}

/// Child-namespace twin of [`is_local_v6`]: a loopback-only namespace has
/// just ::1 (plus its solicited-node multicast ff02::1:ff00:1), so the
/// initial namespace's slirp/link-local addresses must NOT count as local
/// there.
fn is_local_v6_loopback(dst: &[u8; 16]) -> bool {
    let mut lo = [0u8; 16];
    lo[15] = 1;
    if dst == &lo {
        return true;
    }
    dst[0] == 0xff
        && dst[1] == 0x02
        && dst[11] == 0x01
        && dst[12] == 0xff
        && dst[13..16] == [0, 0, 1]
}

fn lo_push(ns_tag: u64, frame: alloc::vec::Vec<u8>) {
    if let Some(mut q) = LO_QUEUE.try_lock() {
        if q.len() < LO_QUEUE_MAX {
            q.push_back((ns_tag, frame));
        }
    }
}

/// Pop the oldest frame queued by namespace `ns_tag`; frames of other
/// namespaces are left untouched (FIFO within a namespace).
fn lo_pop(ns_tag: u64) -> Option<alloc::vec::Vec<u8>> {
    let mut q = LO_QUEUE.try_lock()?;
    let pos = q.iter().position(|(tag, _)| *tag == ns_tag)?;
    q.remove(pos).map(|(_, frame)| frame)
}

// ── Netlink route notifications (N2) ───────────────────────────────────────
//
// Address/route changes are recorded as `NlEvent`s while namespace storage
// is held (the DHCP branch inside poll_inner) and emitted afterwards by
// `emit_pending_netlink_events` -> `netlink_notify`, which fans out to
// NETLINK_ROUTE sockets that subscribed via `nl_groups` at bind. The queue
// is a leaf lock: NET/SOCKETS -> PENDING_NL, never the reverse.

/// One address or route change to multicast to netlink group subscribers.
/// (Route and address events are produced by the `net-dhcp` lease branch;
/// the type and its emitters are always compiled so the notification
/// plumbing does not change shape with the feature.)
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub enum NlEvent {
    /// RTM_NEWADDR (`added`) / RTM_DELADDR for one interface address.
    Addr {
        family: u8,
        prefixlen: u8,
        scope: u8,
        index: i32,
        addr: [u8; 16],
        added: bool,
    },
    /// RTM_NEWROUTE (`added`) / RTM_DELROUTE for one route. A zero
    /// `prefixlen` with an all-zero `dst` is the default route.
    Route {
        family: u8,
        dst: [u8; 16],
        prefixlen: u8,
        oif: u32,
        gateway: Option<[u8; 16]>,
        added: bool,
    },
}

static PENDING_NL: SpinLock<VecDeque<NlEvent>> = SpinLock::new(VecDeque::new());

/// Record an event for `emit_pending_netlink_events` (drop when the queue
/// is contended - a notification is not worth blocking a poll on).
/// Called from the `net-dhcp` lease branch.
#[allow(dead_code)]
fn push_nl_event(ev: NlEvent) {
    if let Some(mut q) = PENDING_NL.try_lock() {
        if q.len() < 64 {
            q.push_back(ev);
        }
    }
}

/// v4 address in the 16-byte form the netlink message builders take.
/// Called from the `net-dhcp` lease branch.
#[allow(dead_code)]
pub fn v4_to_16(octets: [u8; 4]) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&octets);
    b
}

/// Emit every queued address/route notification. Runs with no NET/SOCKETS
/// guard held. Events recorded from the initial namespace only today
/// (DHCP), so the namespace argument is `None` (= initial).
pub fn emit_pending_netlink_events() {
    loop {
        let ev = {
            let mut q = match PENDING_NL.try_lock() {
                Some(q) => q,
                None => return,
            };
            q.pop_front()
        };
        match ev {
            Some(ev) => crate::syscalls::net::netlink_notify(None, ev),
            None => return,
        }
    }
}

// smoltcp Device wrapping the active NIC (e1000 or virtio-net)
struct VirtioNetDevice {
    /// Loopback-shunt tag of the namespace being polled (ROOT_NS_TAG or
    /// a NetNamespace id). RX only pops frames carrying this tag.
    ns_tag: u64,
    /// True only for the initial namespace - the only one wired to the
    /// physical NIC. A child namespace's interface is loopback-only: TX
    /// drops everything that is not locally delivered, RX never touches
    /// the driver.
    root: bool,
    /// True when the initial namespace's wlan0 link is associated: RX drains
    /// the WiFi handoff first and TX goes to the WiFi data path with no
    /// wired fallback (the interface is bound to the active link). See the
    /// wlan0 section above.
    wlan: bool,
    /// The interface's link-layer address for this pass (wlan0's while
    /// associated, the wired NIC's otherwise). Resolved once per poll so no
    /// frame path re-reads the WiFi link state.
    mac: [u8; 6],
}

struct VirtioRxToken {
    buf_id: usize,
    len: usize,
    /// Oracle-mode frame already copied out by `netif_receive_skb`
    /// (None on the Rust-driver path).
    oracle_frame: Option<alloc::vec::Vec<u8>>,
}
struct VirtioTxToken {
    ns_tag: u64,
    root: bool,
    /// wlan0 is the active link (see `VirtioNetDevice::wlan`).
    wlan: bool,
    /// The interface's link-layer address for this pass.
    mac: [u8; 6],
}

/// LinuxKPI oracle glue (stage-1 poll transport, `oracle-net` only):
/// the registered C virtio-net device, if claimed at boot.
#[cfg(feature = "oracle-net")]
fn oracle_dev() -> *mut crate::linuxkpi::netdevice::NetDevice {
    crate::linuxkpi::netdevice::lookup_registered("eth0")
}

/// The interface's Ethernet MAC: the oracle device's when claimed
/// (oracle-net builds), else the Rust driver's, else the QEMU default.
/// Shared by `init` and the loopback shunt so synthesized frames always
/// carry the address ingress will accept.
fn own_mac() -> [u8; 6] {
    // The active link decides the address: while wlan0 is associated the
    // interface speaks as the WiFi station (see the wlan0 section below),
    // otherwise as the wired NIC.
    if crate::drivers::wifi::is_connected() {
        return wlan_mac();
    }
    own_mac_wired()
}

/// The wired NIC's link-layer address (or the QEMU default when no driver
/// reported one).
fn own_mac_wired() -> [u8; 6] {
    #[cfg(feature = "oracle-net")]
    {
        let dev = oracle_dev();
        if !dev.is_null() {
            // SAFETY: `dev` is the live registered oracle device; its
            // dev_addr was written by the C probe before registration.
            return unsafe { core::ptr::addr_of!((*dev).dev_addr).read() };
        }
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56]
    }
    #[cfg(not(feature = "oracle-net"))]
    {
        nic_mac().unwrap_or([0x52, 0x54, 0x00, 0x12, 0x34, 0x56])
    }
}

/// The interface's Ethernet MAC for netlink RTM_GETLINK (IFLA_ADDRESS).
pub fn mac() -> [u8; 6] {
    own_mac()
}

// -- NIC dispatch -----------------------------------------------------------
// e1000 (Intel PRO/1000) wins when it probed a device; otherwise the
// virtio-net driver owns the NIC. Both expose the same small poller
// surface, so the smoltcp Device below stays transport-agnostic.

#[cfg(not(feature = "oracle-net"))]
fn nic_mac() -> Option<[u8; 6]> {
    crate::drivers::igc::mac()
        .or_else(crate::drivers::e1000::mac)
        .or_else(|| crate::drivers::virtio::net::mac())
}

fn nic_poll_rx() -> Option<(usize, usize)> {
    if crate::drivers::igc::present() {
        crate::drivers::igc::poll_rx()
    } else if crate::drivers::e1000::present() {
        crate::drivers::e1000::poll_rx()
    } else {
        crate::drivers::virtio::net::poll_rx()
    }
}

fn nic_repost_rx(buf_id: usize) {
    if crate::drivers::igc::present() {
        crate::drivers::igc::repost_rx(buf_id);
    } else if crate::drivers::e1000::present() {
        crate::drivers::e1000::repost_rx(buf_id);
    } else {
        crate::drivers::virtio::net::repost_rx(buf_id);
    }
}

fn nic_with_rx_buf<R, F: FnOnce(&mut [u8]) -> R>(buf_id: usize, f: F) -> Option<R> {
    if crate::drivers::igc::present() {
        crate::drivers::igc::with_rx_buf(buf_id, f)
    } else if crate::drivers::e1000::present() {
        crate::drivers::e1000::with_rx_buf(buf_id, f)
    } else {
        crate::drivers::virtio::net::with_rx_buf(buf_id, f)
    }
}

/// Bytes of device-specific header in front of the Ethernet frame in
/// the RX buffer: virtio-net prepends `virtio_net_hdr`, e1000 does not.
fn nic_rx_header_len() -> usize {
    if crate::drivers::igc::present() || crate::drivers::e1000::present() {
        0
    } else {
        crate::drivers::virtio::net::VIRTIO_NET_HDR
    }
}

fn nic_send(buf: &[u8]) -> bool {
    if crate::drivers::igc::present() {
        crate::drivers::igc::send(buf)
    } else if crate::drivers::e1000::present() {
        crate::drivers::e1000::send(buf)
    } else {
        crate::drivers::virtio::net::send(buf)
    }
}

// ── wlan0 (WiFi) link ───────────────────────────────────────────────────────
//
// The WiFi driver (`drivers/wifi`) keeps the associated BSS in its LINK
// state, exposed as `wifi::connected_bss()`/`wifi::is_connected()`. This
// stack has ONE smoltcp Interface per namespace, so the connected wlan0 link
// is folded into that interface instead of getting a second one: while wlan0
// is associated the interface adopts the WiFi MAC (`own_mac`) and its device
// routes TX/RX through the WiFi link first. A second Interface would be dead
// storage today - every socket is attached to the namespace's single
// SocketSet, and polling one SocketSet from two Interfaces would let each
// interface race the other's socket state (source-address selection and the
// neighbor cache are per interface).
//
// The radio surface (`drivers/wifi/scan.rs:MgmtRadio`) carries 802.11
// *management* frames only, so no Ethernet data frame can leave or arrive
// yet: TX calls the driver's `send` (a stub returning false) and RX drains
// the KPI receive queue (nothing feeds it from wlan0). Frames are dropped
// and counted - never fabricated. The exact missing pieces are listed in
// artifacts/ports/WIFI-NET-IMPL.md.
//
// Locking (AGENTS.md §1): the WiFi LINK lock is a leaf. This module never
// holds it while taking a net lock; the only nesting is NET -> LINK when a
// poll path resolves `own_mac()`, and the WiFi driver never takes a net lock
// (associate/disconnect touch only the WIFI_* locks), so there is no cycle.

/// wlan0's link-layer address: the interface MAC once firmware/NVM has read
/// it, else the locally administered placeholder the WiFi driver itself uses
/// as its scan source (`drivers/wifi/mod.rs` `scan_source_mac`:
/// `02:00:00:00:00:01`, bit 1 = local, bit 0 = unicast).
pub fn wlan_mac() -> [u8; 6] {
    crate::drivers::wifi::mac().unwrap_or([0x02, 0x00, 0x00, 0x00, 0x00, 0x01])
}

/// TX frames the WiFi link refused (diagnostic counter; the radio cannot
/// carry data frames yet).
pub static WLAN_TX_DROPPED: AtomicU32 = AtomicU32::new(0);

/// Refused wlan0 TX frames since boot.
pub fn wlan_tx_dropped() -> u32 {
    WLAN_TX_DROPPED.load(Ordering::Relaxed)
}

/// Hand one Ethernet frame to the connected wlan0 link. Returns false when
/// the frame was not transmitted.
///
/// TODO(wlan-data-path): `drivers/wifi::send` is the driver's wired-shaped TX
/// entry and is a stub returning false (crates/kernel/src/drivers/wifi/mod.rs
/// `send`). The 802.11 data path does not exist: no LLC/SNAP encapsulation, no
/// data-frame codec (`ieee80211.rs` has management subtypes only), no
/// encryption, and `MgmtRadio::transmit` accepts management subtypes only
/// (the synthetic medium refuses everything else with EOPNOTSUPP). Until the
/// driver grows it, every frame is a counted drop.
fn wlan_tx_frame(frame: &[u8]) -> bool {
    if crate::drivers::wifi::send(frame) {
        true
    } else {
        WLAN_TX_DROPPED.fetch_add(1, Ordering::Relaxed);
        false
    }
}

/// One Ethernet frame received on wlan0, if any. This is the KPI receive
/// queue (`netif_receive_skb` handoff): a WiFi RX path converts the 802.11
/// data frame to Ethernet and calls `netif_receive_skb(wlan0, skb)`, exactly
/// as mac80211 would. Nothing produces frames today: `wifi::poll_rx` has no
/// buffer accessor (it returns `Option<(buf_id, len)>` with no
/// `with_rx_buf`), so the driver-side hook is the KPI call, not that function.
fn wlan_rx() -> Option<alloc::vec::Vec<u8>> {
    crate::linuxkpi::netdevice::pop_rx()
}

#[cfg(feature = "oracle-net")]
fn oracle_poll() {
    let dev = oracle_dev();
    if !dev.is_null() {
        // SAFETY: `dev` is the live registered oracle device; the C
        // poll is atomic-safe (GFP_ATOMIC refill, leaf locks).
        let _ = crate::linuxkpi::anchors::call_virtio_net_poll(dev, 32);
    }
}

/// Send one frame through the oracle's `ndo_start_xmit`, polling to
/// reap the single in-flight TX chain while busy (mirrors the Rust
/// driver's blocking send). Returns false when no oracle device is
/// registered or the bounded retry budget expires.
#[cfg(feature = "oracle-net")]
fn oracle_send(data: &[u8]) -> bool {
    let dev = oracle_dev();
    if dev.is_null() {
        return false;
    }
    for _ in 0..100_000 {
        // SAFETY: alloc_skb contract -- fresh exclusively-owned skb
        // whose packet buffer holds `data.len()` bytes at `data`.
        let skb = crate::linuxkpi::netdevice::alloc_skb(data.len() as u32, 0);
        if !skb.is_null() {
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), (*skb).data, data.len());
                (*skb).len = data.len() as u32;
            }
            // SAFETY: `dev` live+registered; `skb` fresh above;
            // ownership follows the header contract (BUSY keeps it).
            let rc = crate::linuxkpi::netdevice::ndo_start_xmit(dev, skb);
            if rc == 0 {
                return true;
            }
            // BUSY: skb stayed ours -- free it and poll-retry.
            crate::linuxkpi::netdevice::kfree_skb(skb);
        }
        oracle_poll();
        core::hint::spin_loop();
    }
    false
}

/// Why an RX buffer could not be copied out.
#[derive(Debug)]
enum RxCopyError {
    /// The driver lock stayed busy for the whole retry budget. The id may
    /// still be valid; nothing could be read from it in time.
    Busy,
    /// The driver accepted the id but the announced frame range does not
    /// fit the buffer it handed back (frame length vs buffer length
    /// disagreement) - retrying cannot help.
    BadRange,
}

/// Retry budget for one RX copy-out. `with_rx_buf` is try_lock-based, so a
/// busy `NET_DEVICE` (held briefly by TX, `mac()`, or another poll on
/// another CPU) is indistinguishable from an unknown id at the call site.
/// The contending critical sections are short and never wait on `NET`, so
/// this only has to outlast a burst of them; the bound keeps a driver that
/// is gone (or a genuinely stale id) from wedging the stack.
const RX_COPY_RETRIES: u32 = 100_000;

/// Copy `buf_id`'s frame out, retrying while the driver lock is busy.
/// `Ok` owns the bytes; the caller reposts the buffer afterwards.
fn nic_copy_rx(buf_id: usize, hdr: usize, len: usize) -> Result<alloc::vec::Vec<u8>, RxCopyError> {
    for _ in 0..RX_COPY_RETRIES {
        match nic_with_rx_buf(buf_id, |buf| buf.get(hdr..len).map(|frame| frame.to_vec())) {
            // The driver accepted the id and ran the closure.
            Some(Some(frame)) => return Ok(frame),
            Some(None) => return Err(RxCopyError::BadRange),
            // Busy (or no device): back off and retry.
            None => core::hint::spin_loop(),
        }
    }
    Err(RxCopyError::Busy)
}

/// RX frames dropped because their buffer could not be copied out before
/// it had to be reposted (driver lock busy past the retry budget, or a
/// bogus frame range). Diagnostic: a racy handoff costs one frame, never
/// the kernel.
pub static RX_BUF_COPY_DROPPED: AtomicU32 = AtomicU32::new(0);

/// Frames dropped in [`VirtioRxToken::consume`] before the copy-out.
pub fn rx_buf_copy_dropped() -> u32 {
    RX_BUF_COPY_DROPPED.load(Ordering::Relaxed)
}

impl RxToken for VirtioRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        // Oracle path: frame already copied out by netif_receive_skb.
        if let Some(frame) = self.oracle_frame {
            return f(&frame);
        }
        // ponytail: copy out under the driver lock, then RELEASE it before f.
        // f drives smoltcp, which may transmit a reply (ARP/SYN-ACK) through
        // this same NET_DEVICE lock — holding it across f made every reply's
        // try_lock fail, silently dropping it (tx stayed 0 while RX worked).
        // Header length is resolved BEFORE taking the driver lock: the
        // dispatch helpers lock the same device lock.
        let hdr = nic_rx_header_len();
        let copy = nic_copy_rx(self.buf_id, hdr, self.len);
        // Return the buffer BEFORE running the stack. The copy is complete,
        // so nothing below touches it again; holding the loan across f would
        // keep this RX descriptor out of the ring for the whole protocol pass
        // and lose it outright if f never returns normally. Ordering is
        // strictly copy-then-repost: the device can only reuse the id after
        // this point, never while the bytes are being copied.
        nic_repost_rx(self.buf_id);
        let copied = match copy {
            Ok(copied) => copied,
            Err(reason) => {
                let n = RX_BUF_COPY_DROPPED.fetch_add(1, Ordering::Relaxed);
                if n < 8 {
                    crate::dprintln!(
                        "[net] RX buffer {} dropped before copy ({:?}); total_drop={}",
                        self.buf_id,
                        reason,
                        n + 1
                    );
                }
                // Invariant: an id handed out by poll_rx stays valid until it
                // is reposted. A violation is a bug, but a racy handoff must
                // not take the kernel down in release builds - the frame is
                // counted and dropped. smoltcp treats an empty frame as a
                // processed no-op, so handing it nothing is safe.
                debug_assert!(false, "RX buffer {} invalid before copy", self.buf_id);
                return f(&[]);
            }
        };
        // TEMP-DIAG (gai dual-query): UDP datagrams that actually reach the
        // stack, with dst port + DNS id, to correlate against [udprx] and
        // the resolver's socket lifetime.
        {
            static NRX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NRX.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 300 {
                let eth = &copied;
                let mut v6 = false;
                let mut udp_off = 0usize;
                if eth.len() >= 34 && eth[12] == 0x08 && eth[13] == 0x00 {
                    let ihl = ((eth[14] & 0x0f) as usize * 4).max(20);
                    if eth.len() > 14 + 9 && eth[14 + 9] == 17 {
                        udp_off = 14 + ihl;
                    }
                } else if eth.len() >= 54 && eth[12] == 0x86 && eth[13] == 0xdd {
                    v6 = true;
                    if eth[14 + 6] == 17 {
                        udp_off = 14 + 40;
                    }
                }
                if udp_off != 0 && eth.len() >= udp_off + 10 {
                    let dst_port = u16::from_be_bytes([eth[udp_off + 2], eth[udp_off + 3]]);
                    let id = u16::from_be_bytes([eth[udp_off + 8], eth[udp_off + 9]]);
                    crate::dprintln!("[dnsrx] v6={} dst_port={} id={:04x}", v6, dst_port, id);
                }
            }
        }
        f(&copied)
    }
}

impl TxToken for VirtioTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf[..len]);
        // LinuxKPI oracle owns the NIC in oracle-net builds (initial
        // namespace only - a child namespace never reaches the NIC), unless
        // wlan0 is the active link (handled after the loopback shunts).
        #[cfg(feature = "oracle-net")]
        if self.root && !self.wlan && oracle_send(&buf[..len]) {
            return r;
        }
        // Loopback shunt (127/8), on the Rust-driver path only. smoltcp
        // has no local-delivery shortcut and no public neighbor-cache
        // insert, so both frames it needs are synthesized here, where we
        // own the bytes:
        //  - ARP request whose target protocol address is 127/8: answer
        //    it ourselves so ingress fills the neighbor entry and the
        //    pending IP packet can dispatch on a later pass;
        //  - IPv4 frame whose destination is 127/8: queue it for our own
        //    ingress instead of the wire.
        // Ethernet header is 14 B: ARP sha/spa/tha/tpa live at
        // 22/28/32/38, IPv4 dst at 30.
        if buf.len() >= 42 && buf[12] == 0x08 && buf[13] == 0x06 && is_loopback_v4(&buf[38..42]) {
            let own = self.mac;
            let mut requester_sha = [0u8; 6];
            requester_sha.copy_from_slice(&buf[22..28]);
            let mut requester_spa = [0u8; 4];
            requester_spa.copy_from_slice(&buf[28..32]);
            let mut target = [0u8; 4];
            target.copy_from_slice(&buf[38..42]);
            // eth dst := requester sha, eth src := our MAC.
            buf[0..6].copy_from_slice(&requester_sha);
            buf[6..12].copy_from_slice(&own);
            buf[20..22].copy_from_slice(&[0, 2]); // ARP oper = reply
            buf[28..32].copy_from_slice(&target); // spa := requested addr
            buf[32..38].copy_from_slice(&requester_sha); // tha := requester sha
            buf[38..42].copy_from_slice(&requester_spa); // tpa := requester spa
            lo_push(self.ns_tag, buf);
            return r;
        }
        if buf.len() >= 34 && buf[12] == 0x08 && buf[13] == 0x00 && is_loopback_v4(&buf[30..34]) {
            lo_push(self.ns_tag, buf);
            return r;
        }
        // IPv6 local delivery: frames addressed to our own v6 addresses
        // (or soliciting them) are re-delivered to ingress - smoltcp has
        // no local-delivery shortcut and no public neighbor-cache insert,
        // exactly like the v4 shunt above. Ethernet header is 14 B; the
        // IPv6 destination lives at 14 + 24 = 38..54. A child namespace
        // only owns ::1, so it must not treat the initial namespace's
        // slirp/link-local addresses as local.
        if buf.len() >= 54 && buf[12] == 0x86 && buf[13] == 0xdd {
            let mut dst = [0u8; 16];
            dst.copy_from_slice(&buf[38..54]);
            let mut src = [0u8; 16];
            src.copy_from_slice(&buf[22..38]);
            let local = if self.root {
                is_local_v6(&dst)
            } else {
                is_local_v6_loopback(&dst)
            };
            // TEMP-DIAG (v6 self-connect): what the shunt sees.
            {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 48 {
                    let proto = if buf.len() > 20 { buf[20] } else { 0xff };
                    let icmp_ty = if proto == 58 && buf.len() > 54 { buf[54] } else { 0 };
                    let tcp_flags = if proto == 6 && buf.len() > 14 + 40 + 13 {
                        buf[14 + 40 + 13]
                    } else {
                        0
                    };
                    crate::dprintln!(
                        "[v6lo] local={} src={:02x}{:02x}::{:02x}{:02x}:{:02x}{:02x} dst={:02x}{:02x}::{:02x}{:02x}:{:02x}{:02x} proto={} icmp={} tcpflags={:#x}",
                        local,
                        src[0], src[1], src[12], src[13], src[14], src[15],
                        dst[0], dst[1], dst[12], dst[13], dst[14], dst[15],
                        proto, icmp_ty, tcp_flags
                    );
                }
            }
            if local {
                lo_push(self.ns_tag, buf);
                return r;
            }
        }
        // The associated wlan0 link owns the interface: hand the frame to
        // the WiFi data path and never fall back to the wired NIC (the
        // frame carries wlan0's addresses). A refusal is a counted drop -
        // the radio carries management frames only today (wlan_tx_frame).
        if self.wlan {
            let _ = wlan_tx_frame(&buf[..len]);
            return r;
        }
        // virtio-net adds its own header internally; e1000 needs none.
        // A child namespace has no NIC: anything not locally delivered
        // is dropped.
        if self.root {
            let _ = nic_send(&buf[..len]);
        }
        r
    }
}

// ── N3 contract: buffer loans, mergeable RX, checksum offload ──────────────
// Documented, not coded. The driver surface this stack consumes is:
//   poll_rx() -> Option<(buf_id, len)>   len includes the driver's own header
//   with_rx_buf(buf_id, f)               f sees the whole RX buffer
//   repost_rx(buf_id)                   called immediately after the copy
//   send(&[u8]) -> bool                 TX
//
// Buffer-loan contract:
//  * RX is a copy today, not a loan: VirtioRxToken::consume copies
//    buf[hdr..len] out while the driver lock is held, releases it, reposts
//    the buffer, and only then runs smoltcp - strictly copy-then-repost.
//    The copy is what lets smoltcp run outside the driver lock: inside
//    consume it may transmit an ARP/SYN-ACK reply, and TX takes the same
//    per-device lock; a loan held across consume would self-deadlock.
//    Reposting before smoltcp runs ends the loan at the copy: the
//    descriptor is back in the ring for the whole protocol pass and no
//    later step can lose it. A zero-copy loan therefore needs (a) a
//    driver-side lock split so RX buffer ownership and TX are independent,
//    (b) a guaranteed repost even when smoltcp drops the frame, and (c)
//    exclusivity for the whole consume. None exist today; the copy is what
//    keeps the lock order safe.
//  * Mergeable RX (VIRTIO_NET_F_MRG_RXBUF): the driver now negotiates it and
//    reassembles a multi-descriptor chain in place into the head buffer
//    (artifacts/virtio-offloads2/REPORT.md), keeping the external surface
//    unchanged. That works because the stack-side contract holds: poll_rx
//    returns exactly ONE contiguous Ethernet frame, with_rx_buf exposes it
//    as one &mut [u8], and repost_rx recycles the chain right after the
//    copy. A scatter-gather driver API would first need a chain-aware
//    consume in VirtioRxToken here.
//  * Checksum offload: capabilities() advertises software compute+verify
//    (Checksum::Both). The virtio-net driver negotiates MRG_RXBUF but no
//    VIRTIO_NET_F_CSUM/GUEST_CSUM, and e1000/igc program no checksum
//    offload, so there is nothing to advertise. A driver that later adds
//    it needs BOTH halves: the stack flips caps.checksum.tx/rx here, and
//    the driver fills the virtio header flags - advertising one half alone
//    emits unchecked frames.
impl Device for VirtioNetDevice {
    type RxToken<'a> = VirtioRxToken where Self: 'a;
    type TxToken<'a> = VirtioTxToken where Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        // Loopback shunt first: frames queued by this namespace's TxToken
        // are delivered to its own ingress before touching virtio.
        // try_lock keeps the poll path non-blocking on this leaf lock.
        if let Some(frame) = lo_pop(self.ns_tag) {
            return Some((
                VirtioRxToken {
                    buf_id: 0,
                    len: 0,
                    oracle_frame: Some(frame),
                },
                VirtioTxToken {
                    ns_tag: self.ns_tag,
                    root: self.root,
                    wlan: self.wlan,
                    mac: self.mac,
                },
            ));
        }
        // The associated wlan0 link is the interface's active link: frames
        // handed up by the WiFi RX path (netif_receive_skb) enter here.
        if self.wlan {
            if let Some(frame) = wlan_rx() {
                return Some((
                    VirtioRxToken {
                        buf_id: 0,
                        len: 0,
                        oracle_frame: Some(frame),
                    },
                    VirtioTxToken {
                        ns_tag: self.ns_tag,
                        root: self.root,
                        wlan: true,
                        mac: self.mac,
                    },
                ));
            }
        }
        if !self.root {
            // Loopback-only namespace: no NIC, no oracle.
            return None;
        }
        #[cfg(feature = "oracle-net")]
        if let Some(frame) = crate::linuxkpi::netdevice::pop_rx() {
            return Some((
                VirtioRxToken {
                    buf_id: 0,
                    len: 0,
                    oracle_frame: Some(frame),
                },
                VirtioTxToken {
                    ns_tag: self.ns_tag,
                    root: true,
                    wlan: self.wlan,
                    mac: self.mac,
                },
            ));
        }
        let (buf_id, len) = nic_poll_rx()?;
        Some((
            VirtioRxToken {
                buf_id,
                len,
                oracle_frame: None,
            },
            VirtioTxToken {
                ns_tag: self.ns_tag,
                root: self.root,
                wlan: self.wlan,
                mac: self.mac,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        Some(VirtioTxToken {
            ns_tag: self.ns_tag,
            root: self.root,
            wlan: self.wlan,
            mac: self.mac,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        // Ethernet frame MTU *including* the 14-byte header: smoltcp
        // derives the IP MTU as `max_transmission_unit - 14` = 1500, so
        // the IPv4/IPv6 fragmenters (proto-*-fragmentation) and TCP MSS
        // both size against a standard 1500-byte IP MTU. Lowering this
        // would not "help" reassembly - the reassembly buffers are sized
        // independently (1500 B each, 4 buffers via Cargo.toml).
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(32);
        // N9 - IPv4/IPv6 fragmentation reassembly is smoltcp-internal:
        // the `proto-ipv4-fragmentation` / `proto-ipv6-fragmentation`
        // features (Cargo.toml) compile reassembly into the interface's
        // ingress path, before UDP/TCP dispatch. Nothing here bypasses
        // it: the device MTU above yields the standard 1500-byte IP MTU
        // the reassembler sizes against, and the RX path hands smoltcp
        // whole Ethernet frames (the drivers' 2 KiB RX buffers hold any
        // legal 1514-byte frame), so a fragmented datagram reaches the
        // reassembler intact. REASSEMBLY_BUFFER_COUNT is raised to 4 in
        // Cargo.toml so interleaved datagrams don't evict each other.
        // Segmentation/checksum offload stays OFF, deliberately:
        // - smoltcp 0.11 exposes no GSO/TSO emission API (it always hands
        //   the device one L2/L3 packet per TxToken), so there is no
        //   offload to negotiate - claiming one would be dead code.
        // - The virtio-net driver negotiates MRG_RXBUF but no checksum
        //   offload (drivers/virtio/net.rs), and e1000/igc program none
        //   either, so DeviceCapabilities::default()'s
        //   Checksum::Both (software compute + verify) is exactly right.
        //   Clearing checksums here would emit unchecksummed frames.
        caps
    }
}

pub fn init() {
    let mac_bytes = own_mac();
    let hw = HardwareAddress::Ethernet(EthernetAddress(mac_bytes));
    let config = Config::new(hw);
    // The boot interface starts on the wired link; poll_inner() switches it
    // to wlan0's MAC while that link is associated.
    let mut device = VirtioNetDevice {
        ns_tag: ROOT_NS_TAG,
        root: true,
        wlan: false,
        mac: mac_bytes,
    };
    let mut iface = Interface::new(config, &mut device, Instant::from_millis(0));
    iface
        .update_ip_addrs(|addrs| {
            // Push order is load-bearing: smoltcp 0.11 v4 source
            // selection is first-address-wins and dst-blind, so eth0's
            // address must stay FIRST for all non-loopback traffic.
            // 127/8 second makes loopback destinations local (ingress
            // accept + in_same_network routing); the device-layer shunt
            // below delivers them without touching the wire.
            // fec0::15/64 is the QEMU slirp IPv6 guest address (host
            // fec0::2, DNS fec0::3); v6 source selection is RFC 6724
            // (scope-aware), so appending it cannot disturb the v4
            // order. ::1 last makes the v6 loopback local the same way
            // 127/8 is, so the ::1 source pin in the UDP implicit bind
            // actually loops replies back. IFACE_MAX_ADDR_COUNT is 8 in
            // smoltcp 0.11, so four pushes are within the cap.
            let _ = addrs.push(IpCidr::new(IpAddress::v4(10, 0, 2, 15), 24));
            let _ = addrs.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
            let _ = addrs.push(IpCidr::new(
                // 0x15: the host part is fec0::15 (hex), matching
                // local_v6_addrs(), RTM_GETADDR and every probe literal.
                // A plain `15` here is 0x0f, a DIFFERENT address - the
                // shunt then re-delivers NS for a solicited-node group
                // smoltcp never joined, drops it, and TCP self-connect
                // times out with no NA ever sent.
                IpAddress::v6(0xfec0, 0, 0, 0, 0, 0, 0, 0x15),
                64,
            ));
            let _ = addrs.push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 128));
            // Link-local fe80::/64: Linux always has one per interface,
            // and smoltcp's RFC 6724 source selection unwraps() a
            // candidate for link-local destinations (panic without it
            // when a peer solicits us from fe80::).
            let _ = addrs.push(IpCidr::new(IpAddress::v6(0xfe80, 0, 0, 0, 0, 0, 0, 0x15), 64));
        });
    let _ = iface.routes_mut().add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2));
    // QEMU slirp's IPv6 virtual host/gateway is fec0::2 (DNS at fec0::3).
    let _ = iface
        .routes_mut()
        .add_default_ipv6_route(Ipv6Address::new(0xfec0, 0, 0, 0, 0, 0, 0, 2));
    *NET.lock() = Some(iface);
    *SOCKETS.lock() = Some(SocketSet::new(vec![] as alloc::vec::Vec<SocketStorage<'static>>));
    // Optional DHCPv4 client (`net-dhcp` feature). The socket is added
    // to the set here; poll() applies its lease events to the interface.
    // Default builds never compile this and keep 10.0.2.15/24.
    #[cfg(feature = "net-dhcp")]
    {
        let mut guard = SOCKETS.lock();
        if let Some(set) = guard.as_mut() {
            let handle = set.add(smoltcp::socket::dhcpv4::Socket::new());
            *DHCP_HANDLE.lock() = Some(handle);
            crate::dprintln!("[net] DHCPv4 client enabled (net-dhcp feature)");
        }
    }
}

/// Join an IPv4 multicast group on `netns`'s interface (`IP_ADD_MEMBERSHIP`).
///
/// smoltcp 0.11 implements group membership for IPv4 only (`proto-igmp`):
/// the iface sends an IGMPv2 membership report through the device. IPv6
/// joins return `MulticastError::Ipv6NotSupported` by design.
///
/// Lock order: the interface lock is innermost (AGENTS.md §1); the caller
/// must not hold it. try_lock keeps a poll-context caller from deadlocking.
pub fn join_multicast_v4(
    group: Ipv4Address,
    netns: &NetNamespace,
) -> Result<bool, smoltcp::iface::MulticastError> {
    let Some(mut net_guard) = try_iface_for(netns) else {
        return Err(smoltcp::iface::MulticastError::Unaddressable);
    };
    let Some(iface) = net_guard.as_mut() else {
        return Err(smoltcp::iface::MulticastError::Unaddressable);
    };
    iface.join_multicast_group(group).map(|()| true)
}

/// Leave an IPv4 multicast group (`IP_DROP_MEMBERSHIP`).
pub fn leave_multicast_v4(
    group: Ipv4Address,
    netns: &NetNamespace,
) -> Result<bool, smoltcp::iface::MulticastError> {
    let Some(mut net_guard) = try_iface_for(netns) else {
        return Err(smoltcp::iface::MulticastError::Unaddressable);
    };
    let Some(iface) = net_guard.as_mut() else {
        return Err(smoltcp::iface::MulticastError::Unaddressable);
    };
    iface.leave_multicast_group(group).map(|()| true)
}


/// RX interrupt plumbing (Ferrite-style IRQ-driven RX): the virtio-net
/// INTx handler sets NET_RX_DIRTY; idle loops service it via poll().
pub static NET_RX_DIRTY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static NET_ISR_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// The NIC drivers live in drivers-net now; keep one GSI name.
pub use drivers_net::IRQ_GSI as NET_IRQ_GSI;

/// Route the virtio-net INTx line through the IOAPIC to the BSP at
/// NET_RX vector. Called after init_and_route_legacy() (IOAPIC live).
/// No-op when no GSI was captured or the IOAPIC is absent; tick-poll
/// remains the fallback either way.
pub fn route_rx_interrupt() {
    let gsi = NET_IRQ_GSI.load(core::sync::atomic::Ordering::Relaxed);
    if gsi == 0xFF {
        return;
    }
    let maxr = crate::arch::x86_64::ioapic::ioapic_max_redirection_entries();
    if gsi as u32 >= maxr {
        crate::dprintln!("[virtio-net] intx gsi={} out of range (maxr={}); tick poll only", gsi, maxr);
        return;
    }
    let dest = crate::arch::x86_64::apic::lapic_id() as u8;
    let entry = crate::arch::x86_64::ioapic::RedirectionEntry {
        vector: crate::interrupts::NET_RX_INTERRUPT_ID,
        delivery_mode: crate::arch::x86_64::ioapic::DeliveryMode::Fixed,
        dest_mode: crate::arch::x86_64::ioapic::DestinationMode::Physical,
        polarity: crate::arch::x86_64::ioapic::Polarity::ActiveLow,
        trigger_mode: crate::arch::x86_64::ioapic::TriggerMode::Level,
        masked: false,
        destination: dest,
    };
    crate::arch::x86_64::ioapic::ioapic_set_redirection(gsi, entry);
    let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi);
    if back.vector == crate::interrupts::NET_RX_INTERRUPT_ID && !back.masked {
        crate::dprintln!("[virtio-net] intx routed gsi={} vec={:#x}", gsi, back.vector);
    } else {
        <crate::arch::Current as crate::arch::Arch>::irq_mask(u32::from(gsi));
        crate::dprintln!("[virtio-net] intx route verify failed gsi={} (got {:?}); tick poll only", gsi, back);
    }
}

pub fn poll() {
    poll_inner();
    // N2: address/route changes recorded by poll_inner (DHCP branch) are
    // emitted only after the NET/SOCKETS guards are released: netlink
    // delivery takes socket locks and wakes waiters, and NET/SOCKETS stay
    // the innermost namespace locks (AGENTS.md §1).
    emit_pending_netlink_events();
}

fn poll_inner() {
    let _span = crate::prof::span(crate::prof::P::Softirq);
    // Oracle stage-1 poll transport: harvest RX / reap TX at timer
    // cadence, before taking NET/SOCKETS (also runs when try_lock
    // below would bail out).
    #[cfg(feature = "oracle-net")]
    oracle_poll();
    // wlan0 link snapshot for this pass. The WiFi LINK lock is a leaf: it is
    // taken and released here, before NET/SOCKETS, so this path adds no lock
    // nesting (AGENTS.md §1; the WiFi driver never takes a net lock).
    let wlan = crate::drivers::wifi::is_connected();
    let active_mac = if wlan { wlan_mac() } else { own_mac_wired() };
    // timer holds no locks — NET/SOCKETS are innermost, safe; try_lock avoids deadlock if re-entered
    let Some(mut net_guard) = NET.try_lock() else { return };
    let Some(iface) = net_guard.as_mut() else { return };
    // Follow the active link: the interface's hardware address must match the
    // frames' (associate/disconnect change wlan0's MAC). Idempotent - the
    // comparison keeps the common case a read.
    let hw = HardwareAddress::Ethernet(EthernetAddress(active_mac));
    if iface.hardware_addr() != hw {
        iface.set_hardware_addr(hw);
    }
    let Some(mut sock_guard) = SOCKETS.try_lock() else { return };
    let Some(sockets) = sock_guard.as_mut() else { return };
    let mut device = VirtioNetDevice {
        ns_tag: ROOT_NS_TAG,
        root: true,
        wlan,
        mac: active_mac,
    };
    let activity = poll_drain(iface, sockets, &mut device, true);
    // DHCPv4 client (`net-dhcp` only): apply lease events to the
    // interface. The socket was added in init(); the static 10.0.2.15/24
    // is replaced by the leased address (kept FIRST for v4 source
    // selection) and restored if the lease is lost.
    #[cfg(feature = "net-dhcp")]
    {
        // Copy the handle out, releasing DHCP_HANDLE before the (possibly
        // printing) event handling below.
        let dhcp_handle = { *DHCP_HANDLE.lock() };
        if let Some(handle) = dhcp_handle {
            match sockets
                .get_mut::<smoltcp::socket::dhcpv4::Socket>(handle)
                .poll()
            {
                Some(smoltcp::socket::dhcpv4::Event::Configured(config)) => {
                    let cidr = config.address;
                    let router = config.router;
                    let dns = config.dns_servers;
                    // N2: remember the first v4 address the lease
                    // replaced so RTM_DELADDR reports what went away.
                    let mut old_v4: Option<IpCidr> = None;
                    iface.update_ip_addrs(|addrs| {
                        let mut i = 0;
                        while i < addrs.len() {
                            match addrs[i].address() {
                                IpAddress::Ipv4(ip)
                                    if ip != Ipv4Address::new(127, 0, 0, 1) =>
                                {
                                    if old_v4.is_none() {
                                        old_v4 = Some(addrs[i]);
                                    }
                                    let _ = addrs.remove(i);
                                }
                                _ => i += 1,
                            }
                        }
                        // DHCP address FIRST: v4 source selection is
                        // first-address-wins (see init()).
                        let _ = addrs.insert(0, IpCidr::Ipv4(cidr));
                    });
                    // N2: queue the RTM_DELADDR/RTM_NEWADDR (+ RTM_NEWROUTE
                    // for the default route) notifications; they are
                    // emitted after NET/SOCKETS are released.
                    if let Some(IpCidr::Ipv4(old)) = old_v4 {
                        push_nl_event(NlEvent::Addr {
                            family: 2,
                            prefixlen: old.prefix_len(),
                            scope: 0,
                            index: 2,
                            addr: v4_to_16(old.address().octets()),
                            added: false,
                        });
                    }
                    push_nl_event(NlEvent::Addr {
                        family: 2,
                        prefixlen: cidr.prefix_len(),
                        scope: 0,
                        index: 2,
                        addr: v4_to_16(cidr.address().octets()),
                        added: true,
                    });
                    push_nl_event(NlEvent::Route {
                        family: 2,
                        dst: [0u8; 16],
                        prefixlen: 0,
                        oif: 2,
                        gateway: None,
                        added: false,
                    });
                    if let Some(r) = router {
                        let _ = iface.routes_mut().add_default_ipv4_route(r);
                        push_nl_event(NlEvent::Route {
                            family: 2,
                            dst: [0u8; 16],
                            prefixlen: 0,
                            oif: 2,
                            gateway: Some(v4_to_16(r.octets())),
                            added: true,
                        });
                    }
                    crate::dprintln!(
                        "[net] DHCPv4 {}/{} gw={:?} dns={:?}",
                        cidr.address(),
                        cidr.prefix_len(),
                        router,
                        dns
                    );
                }
                Some(smoltcp::socket::dhcpv4::Event::Deconfigured) => {
                    // Lease lost: restore the QEMU slirp default so the
                    // stack keeps a usable v4 address.
                    let mut old_v4: Option<IpCidr> = None;
                    iface.update_ip_addrs(|addrs| {
                        let mut i = 0;
                        while i < addrs.len() {
                            match addrs[i].address() {
                                IpAddress::Ipv4(ip)
                                    if ip != Ipv4Address::new(127, 0, 0, 1) =>
                                {
                                    if old_v4.is_none() {
                                        old_v4 = Some(addrs[i]);
                                    }
                                    let _ = addrs.remove(i);
                                }
                                _ => i += 1,
                            }
                        }
                        let _ = addrs
                            .insert(0, IpCidr::new(IpAddress::v4(10, 0, 2, 15), 24));
                    });
                    // N2: the leased address is gone; the static one is
                    // back. The default route DHCP installed is replaced by
                    // the static one init() configured (it was never
                    // restored before).
                    if let Some(IpCidr::Ipv4(old)) = old_v4 {
                        push_nl_event(NlEvent::Addr {
                            family: 2,
                            prefixlen: old.prefix_len(),
                            scope: 0,
                            index: 2,
                            addr: v4_to_16(old.address().octets()),
                            added: false,
                        });
                    }
                    push_nl_event(NlEvent::Addr {
                        family: 2,
                        prefixlen: 24,
                        scope: 0,
                        index: 2,
                        addr: v4_to_16([10, 0, 2, 15]),
                        added: true,
                    });
                    let _ = iface
                        .routes_mut()
                        .add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2));
                    push_nl_event(NlEvent::Route {
                        family: 2,
                        dst: [0u8; 16],
                        prefixlen: 0,
                        oif: 2,
                        gateway: Some(v4_to_16([10, 0, 2, 2])),
                        added: true,
                    });
                    crate::dprintln!("[net] DHCPv4 deconfigured; static 10.0.2.15/24 restored");
                }
                None => {}
            }
        }
    }
    // Drop SOCKETS and NET before waking waiters: wake_ready_sockets()
    // calls try_sockets_for() inside udp_readiness/inet_readiness — holding
    // sock_guard across it made every root-ns readiness probe return None
    // (100% lost POLLIN wakeups on UDP/TCP until timeout). It also keeps
    // NET/SOCKETS outside SCHEDULER (AGENTS.md §1).
    drop(sock_guard);
    drop(net_guard);
    if activity {
        crate::tasks::wake_pipe_waiters();
    }
    // Unconditional (audit-ffstall Rank 2): readiness probes
    // try_lock SOCKETS/InetInner and can miss under contention;
    // gating this on `activity` made a single miss drop the wake
    // until the next network event (~60s stall shape). Retrying
    // every tick bounds the loss to one tick (~1ms).
    crate::syscalls::net::wake_ready_sockets();
}

/// Ferrite NAPI-style bounded drain (ferrite inet.rs poll_locked):
/// loop iface.poll() until a pass makes no progress, capped at
/// NET_POLL_BUDGET passes. smoltcp poll() already loops
/// ingress/egress internally until quiescent *at its final device
/// probe*, so a repeat pass only reports activity if frames arrived
/// during the poll or work became visible after that last probe
/// (audit-ffstall Rank 3: single-pass + activity-edge wake missed
/// that readiness transition until the next tick).
///
/// `now` is captured once and reused for every pass, like Ferrite:
/// TICKS is 1ms-granular (its value usually does not change within
/// one drain anyway), and a frozen instant makes termination hold -
/// timer-gated egress (retransmit, delayed ACK) cannot become newly
/// permitted mid-drain at a constant timestamp, so continued
/// activity means new RX work, not clock edges. Refreshing `now`
/// per pass could let timer edges self-sustain the loop and burn
/// the budget without draining anything new.
///
/// RX-arrival probe without a driver has_rx() (`watch_nic_rx`, initial
/// namespace only): NET_RX_DIRTY is set by the virtio-net INTx handler
/// on every RX interrupt. Clear it once the locks are held, then
/// swap-probe it between passes: an IRQ landing during a pass forces one
/// more pass even if that pass quiesced before the frame arrived. (The
/// early try_lock returns preserve the flag for tick/syscall entries;
/// the idle-loop caller has already consumed it via its own swap in
/// smp.rs before calling poll(), so on idle entry a failed try_lock does
/// lose the edge here - bounded by the next unconditional tick poll,
/// which re-probes the virtqueue.) Swapping (not loading) consumes the
/// edge, so a frame already drained by the pass that raced the IRQ costs
/// at most one extra no-op pass, not the whole budget. On budget
/// exhaustion with a pending edge the flag is restored set (rx_pending
/// below): if the final pass was productive it was never swapped, and if
/// it was quiescent the swap that observed the edge hands it back -
/// either way the idle loop re-enters poll() immediately (Ferrite's
/// PENDING re-arm); otherwise the unconditional tick poll resumes next
/// tick. The cap is what stops TX/RX flood activity from holding the
/// tick (or a syscall) in poll() indefinitely: at most NET_POLL_BUDGET
/// passes, then return and let the next tick/idle entry resume the
/// drain. A loopback-only namespace (watch_nic_rx == false) has no NIC
/// IRQ to watch and delivers loopback frames within the same pass.
fn poll_drain(
    iface: &mut Interface,
    sockets: &mut SocketSet<'static>,
    device: &mut VirtioNetDevice,
    watch_nic_rx: bool,
) -> bool {
    const NET_POLL_BUDGET: usize = 64;
    let now = Instant::from_millis(crate::time::TICKS.load(Ordering::Relaxed) as i64);
    if watch_nic_rx {
        NET_RX_DIRTY.swap(false, Ordering::Relaxed);
    }
    let mut activity = false;
    let mut rx_pending = false;
    for i in 0..NET_POLL_BUDGET {
        let did_something = matches!(
            iface.poll(now, &mut *device, sockets),
            smoltcp::iface::PollResult::SocketStateChanged
        );
        activity |= did_something;
        if did_something {
            continue;
        }
        if watch_nic_rx && NET_RX_DIRTY.swap(false, Ordering::Relaxed) {
            if i + 1 == NET_POLL_BUDGET {
                // Budget exhausted on a quiescent pass that consumed
                // a fresh RX edge: hand it back so the idle loop
                // re-enters poll() instead of waiting for the tick.
                rx_pending = true;
            } else {
                continue;
            }
        }
        break;
    }
    if rx_pending {
        NET_RX_DIRTY.store(true, Ordering::Relaxed);
    }
    activity
}

/// Poll one namespace's stack on demand. The initial namespace is exactly
/// [`poll`] (global storage + NIC). A child namespace's loopback-only
/// stack lives in its own `NetNamespace` storage; it is polled here from
/// that namespace's own syscalls (its interface has no NIC IRQ or timer
/// work, so there is nothing to poll asynchronously - no namespace
/// registry is needed).
///
/// try_lock discipline like poll(): never blocks, so it is safe from
/// probe/readiness contexts and from Drop. The storage guards are released
/// before waking waiters.
pub fn poll_ns(netns: &NetNamespace) {
    if netns.is_root {
        poll();
        return;
    }
    let _span = crate::prof::span(crate::prof::P::Softirq);
    // Resolve the MAC before the interface/socket guards: own_mac() reads the
    // WiFi link (a leaf) and this path must not nest net locks over it.
    let mac = own_mac();
    let activity = {
        let Some(mut iface_guard) = netns.iface.try_lock() else { return };
        let Some(iface) = iface_guard.as_mut() else { return };
        let Some(mut sock_guard) = netns.sockets.try_lock() else { return };
        let Some(sockets) = sock_guard.as_mut() else { return };
        let mut device = VirtioNetDevice {
            ns_tag: netns.id,
            root: false,
            wlan: false,
            mac,
        };
        poll_drain(iface, sockets, &mut device, false)
    };
    if activity {
        crate::tasks::wake_pipe_waiters();
    }
    crate::syscalls::net::wake_ready_sockets();
}
