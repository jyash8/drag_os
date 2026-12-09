// ponytail: single global SocketSet, 10.0.2.15/24 gw 10.0.2.2, MAC 52:54:00:12:34:56
// ponytail: single global Interface + SocketSet, static IP, no DHCP, smoltcp default ARP
use alloc::vec;
use core::sync::atomic::Ordering;

use smoltcp::{
    iface::{Config, Interface, SocketSet, SocketStorage},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    time::Instant,
    wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address},
};

use crate::arch::sync::spinlock::SpinLock;

pub static NET: SpinLock<Option<Interface>> = SpinLock::new(None);
// ponytail: Option wrapper because SocketSet::new is not const — init() replaces None with Some
pub static SOCKETS: SpinLock<Option<SocketSet<'static>>> = SpinLock::new(None);

// smoltcp Device wrapping virtio-net
struct VirtioNetDevice;

struct VirtioRxToken {
    buf_id: usize,
    len: usize,
    /// Oracle-mode frame already copied out by `netif_receive_skb`
    /// (None on the Rust-driver path).
    oracle_frame: Option<alloc::vec::Vec<u8>>,
}
struct VirtioTxToken;

/// LinuxKPI oracle glue (stage-1 poll transport, `oracle-net` only):
/// the registered C virtio-net device, if claimed at boot.
#[cfg(feature = "oracle-net")]
fn oracle_dev() -> *mut crate::linuxkpi::netdevice::NetDevice {
    crate::linuxkpi::netdevice::lookup_registered("eth0")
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

impl RxToken for VirtioRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        // Oracle path: frame already copied out by netif_receive_skb.
        if let Some(mut frame) = self.oracle_frame {
            return f(&mut frame);
        }
        // ponytail: copy out under the driver lock, then RELEASE it before f.
        // f drives smoltcp, which may transmit a reply (ARP/SYN-ACK) through
        // this same NET_DEVICE lock — holding it across f made every reply's
        // try_lock fail, silently dropping it (tx stayed 0 while RX worked).
        let mut copied = crate::drivers::virtio::net::with_rx_buf(self.buf_id, |buf| {
            buf[crate::drivers::virtio::net::VIRTIO_NET_HDR..self.len].to_vec()
        })
        .expect("rx buf invalid");
        let r = f(&mut copied);
        crate::drivers::virtio::net::repost_rx(self.buf_id);
        r
    }
}

impl TxToken for VirtioTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf[..len]);
        // LinuxKPI oracle owns the NIC in oracle-net builds.
        #[cfg(feature = "oracle-net")]
        if oracle_send(&buf[..len]) {
            return r;
        }
        // virtio-net adds its own header internally
        let _ = crate::drivers::virtio::net::send(&buf[..len]);
        r
    }
}

impl Device for VirtioNetDevice {
    type RxToken<'a> = VirtioRxToken where Self: 'a;
    type TxToken<'a> = VirtioTxToken where Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        #[cfg(feature = "oracle-net")]
        if let Some(frame) = crate::linuxkpi::netdevice::pop_rx() {
            return Some((
                VirtioRxToken {
                    buf_id: 0,
                    len: 0,
                    oracle_frame: Some(frame),
                },
                VirtioTxToken,
            ));
        }
        let (buf_id, len) = crate::drivers::virtio::net::poll_rx()?;
        Some((
            VirtioRxToken {
                buf_id,
                len,
                oracle_frame: None,
            },
            VirtioTxToken,
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        Some(VirtioTxToken)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(32);
        caps
    }
}

pub fn init() {
    // Oracle mode: the MAC lives on the registered KPI device (the
    // Rust driver was never initialised, so its mac() would lie).
    #[cfg(feature = "oracle-net")]
    let oracle_mac = {
        let dev = oracle_dev();
        if dev.is_null() {
            None
        } else {
            // SAFETY: `dev` is the live registered oracle device; its
            // dev_addr was written by the C probe before registration.
            Some(unsafe { core::ptr::addr_of!((*dev).dev_addr).read() })
        }
    };
    #[cfg(feature = "oracle-net")]
    let mac_bytes = oracle_mac.unwrap_or([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    #[cfg(not(feature = "oracle-net"))]
    let mac_bytes = crate::drivers::virtio::net::mac().unwrap_or([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    let hw = HardwareAddress::Ethernet(EthernetAddress(mac_bytes));
    let config = Config::new(hw);
    let mut device = VirtioNetDevice;
    let mut iface = Interface::new(config, &mut device, Instant::from_millis(0));
    iface
        .update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::v4(10, 0, 2, 15), 24));
        });
    let _ = iface.routes_mut().add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2));
    *NET.lock() = Some(iface);
    *SOCKETS.lock() = Some(SocketSet::new(vec![] as alloc::vec::Vec<SocketStorage<'static>>));
}

pub fn poll() {
    // Oracle stage-1 poll transport: harvest RX / reap TX at timer
    // cadence, before taking NET/SOCKETS (also runs when try_lock
    // below would bail out).
    #[cfg(feature = "oracle-net")]
    oracle_poll();
    // timer holds no locks — NET/SOCKETS are innermost, safe; try_lock avoids deadlock if re-entered
    let Some(mut net_guard) = NET.try_lock() else { return };
    let Some(iface) = net_guard.as_mut() else { return };
    let Some(mut sock_guard) = SOCKETS.try_lock() else { return };
    let Some(sockets) = sock_guard.as_mut() else { return };
    let mut device = VirtioNetDevice;
    let now = Instant::from_millis(crate::time::TICKS.load(Ordering::Relaxed) as i64);
    let activity = iface.poll(now, &mut device, sockets);
    if activity {
        crate::tasks::wake_pipe_waiters();
    }
}
