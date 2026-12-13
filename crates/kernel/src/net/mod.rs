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

pub static NET: crate::arch::sync::spinlock::RawSpinLock<Option<Interface>> =
    crate::arch::sync::spinlock::RawSpinLock::new(None);
// ponytail: Option wrapper because SocketSet::new is not const — init() replaces None with Some
pub static SOCKETS: crate::arch::sync::spinlock::RawSpinLock<Option<SocketSet<'static>>> =
    crate::arch::sync::spinlock::RawSpinLock::new(None);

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


/// RX interrupt plumbing (Ferrite-style IRQ-driven RX): the virtio-net
/// INTx handler sets NET_RX_DIRTY; idle loops service it via poll().
pub static NET_RX_DIRTY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static NET_ISR_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static NET_IRQ_GSI: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0xFF);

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
        crate::arch::x86_64::ioapic::ioapic_mask_irq(gsi);
        crate::dprintln!("[virtio-net] intx route verify failed gsi={} (got {:?}); tick poll only", gsi, back);
    }
}

pub fn poll() {
    let _span = crate::prof::span(crate::prof::P::Softirq);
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
    // Ferrite NAPI-style bounded drain (ferrite inet.rs poll_locked):
    // loop iface.poll() until a pass makes no progress, capped at
    // NET_POLL_BUDGET passes. smoltcp 0.11 poll()->bool already loops
    // ingress/egress internally until quiescent *at its final device
    // probe*, so a repeat pass only reports activity if frames arrived
    // during the poll or work became visible after that last probe
    // (audit-ffstall Rank 3: single-pass + activity-edge wake missed
    // that readiness transition until the next tick).
    //
    // `now` is captured once and reused for every pass, like Ferrite:
    // TICKS is 1ms-granular (its value usually does not change within
    // one drain anyway), and a frozen instant makes termination hold -
    // timer-gated egress (retransmit, delayed ACK) cannot become newly
    // permitted mid-drain at a constant timestamp, so continued
    // activity means new RX work, not clock edges. Refreshing `now`
    // per pass could let timer edges self-sustain the loop and burn
    // the budget without draining anything new.
    //
    // RX-arrival probe without a driver has_rx(): NET_RX_DIRTY is set
    // by the virtio-net INTx handler on every RX interrupt. Clear it
    // once the locks are held, then swap-probe it between passes: an
    // IRQ landing during a pass forces one more pass even if that pass
    // quiesced before the frame arrived. (The early try_lock returns
    // above preserve the flag for tick/syscall entries; the idle-loop
    // caller has already consumed it via its own swap in smp.rs
    // before calling poll(), so on idle entry a failed try_lock does
    // lose the edge here - bounded by the next unconditional tick
    // poll, which re-probes the virtqueue.) Swapping (not loading)
    // consumes the edge, so a frame already drained by the pass that
    // raced the IRQ costs at most one extra no-op pass, not the whole
    // budget. On budget exhaustion with a pending edge the flag is
    // restored set (rx_pending below): if the final pass was
    // productive it was never swapped, and if it was quiescent the
    // swap that observed the edge hands it back - either way the idle
    // loop re-enters poll() immediately (Ferrite's PENDING re-arm);
    // otherwise the unconditional tick poll resumes next tick. The cap
    // is what stops TX/RX flood activity from holding the tick (or a
    // syscall) in poll() indefinitely: at most NET_POLL_BUDGET passes,
    // then return and let the next tick/idle entry resume the drain.
    const NET_POLL_BUDGET: usize = 64;
    let now = Instant::from_millis(crate::time::TICKS.load(Ordering::Relaxed) as i64);
    NET_RX_DIRTY.swap(false, Ordering::Relaxed);
    let mut activity = false;
    let mut rx_pending = false;
    for i in 0..NET_POLL_BUDGET {
        let did_something = iface.poll(now, &mut device, sockets);
        activity |= did_something;
        if did_something {
            continue;
        }
        if NET_RX_DIRTY.swap(false, Ordering::Relaxed) {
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
    if activity {
        crate::tasks::wake_pipe_waiters();
    }
    // Unconditional (audit-ffstall Rank 2): readiness probes
    // try_lock SOCKETS/InetInner and can miss under contention;
    // gating this on `activity` made a single miss drop the wake
    // until the next network event (~60s stall shape). Retrying
    // every tick bounds the loss to one tick (~1ms).
    crate::arch::x86_64::syscalls::net::wake_ready_sockets();
}
