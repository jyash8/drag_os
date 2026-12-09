/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Network-device declarations written from the public Linux kernel
 * API surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: struct net_device below carries just the identity
 * fields a foundation-stage registration needs (name, hardware
 * address, irq, memory/IO port ranges, and the owning struct
 * device pointer), in the spirit of pci_dev in pci.h. It is NOT
 * layout-compatible with Linux's struct net_device and is unpinned;
 * fields grow - and are then pinned with static asserts - as the
 * kernel-side netdev implementation lands.
 *
 * Oracle-slice extension (README "Oracle (item 4)"): the minimal
 * ops vtable a first driver needs (ndo_open/ndo_stop/
 * ndo_start_xmit/ndo_get_stats64) plus three appended device
 * fields (netdev_ops, mtu, flags) and one tx queue (tx_queue) are
 * now declared below. Existing M0.5 fields keep their offsets;
 * the appended fields grow the struct from 72 to 96 bytes, so the
 * kernel-side Rust mirror (crates/kernel/src/linuxkpi/
 * netdevice.rs, asserting 72 bytes today, identity-only
 * registration) must be grown by the parent before this driver
 * links - see the README oracle section for the exact offsets
 * and the dispatch/NAPI follow-ups it implies. NAPI and ethtool
 * surface remain intentionally NOT declared: they land with the
 * smoltcp-backed implementation (support-list section 9).
 *
 * alloc_etherdev/register_netdev/unregister_netdev/free_netdev are
 * DECLARED ONLY (link-loud until the kernel-side implementation
 * exists). This header includes skbuff.h so a driver including
 * only netdevice.h still gets a complete struct sk_buff for its
 * own packet-handling code; struct device is forward-declared
 * only (the M0 device model has not landed - support-list
 * section 7).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_NETDEVICE_H_
#define _DRAGOS_LINUXKPI_LINUX_NETDEVICE_H_

#include <linux/skbuff.h>
#include <linux/types.h>
#include <stddef.h>

struct device;

/* Size of the net_device name buffer (public Linux value). */
#ifndef IFNAMSIZ
#define IFNAMSIZ 16
#endif

/* Name-assignment kinds (public Linux values, trivial subset). */
#ifndef NET_NAME_UNKNOWN
#define NET_NAME_UNKNOWN	0
#define NET_NAME_ENUM		1
#define NET_NAME_PREDICTABLE	2
#define NET_NAME_USER		3
#define NET_NAME_RENAMED	4
#define NET_NAME_DONOTUSE	5
#endif

/* Ethernet hardware-address length (public value). */
#ifndef ETH_ALEN
#define ETH_ALEN 6
#endif

/* Device flag subset (public Linux IFF_* values). Only the two
 * bits the oracle driver's open/stop lifecycle reports are
 * defined; the full flag word lands with the netdev core. */
#ifndef IFF_UP
#define IFF_UP		0x1	/* interface is administratively up */
#define IFF_RUNNING	0x40	/* resource allocated / queues live */
#endif

/* ndo_start_xmit() return values (public Linux values): OK means
 * ownership of the skb transferred to the driver; BUSY means the
 * caller keeps the skb and will retry after the queue is woken. */
#ifndef NETDEV_TX_OK
#define NETDEV_TX_OK	0
#define NETDEV_TX_BUSY	1
#endif

/* Link statistics snapshot filled by ndo_get_stats64(). Skeleton
 * subset: the packet/byte/error/drop counters a driver reports.
 * Layout is unpinned (no Rust mirror yet). */
struct rtnl_link_stats64 {
	u64 rx_packets;
	u64 tx_packets;
	u64 rx_bytes;
	u64 tx_bytes;
	u64 rx_errors;
	u64 tx_errors;
	u64 rx_dropped;
	u64 tx_dropped;
	u64 multicast;
	u64 collisions;
};

/* Transmit queue state the netif_* helpers below manipulate. */
struct netdev_queue {
	unsigned int stopped;	/* nonzero: xmit must not be called */
};

struct net_device;

/*
 * Driver operations vtable (oracle slice, minimal subset). Each
 * field is justified by the oracle driver's lifecycle:
 *
 * - ndo_open: required; bring queues up, post receive buffers,
 *   report IFF_UP|IFF_RUNNING. Returns 0 or a negative errno.
 * - ndo_stop: required pair of ndo_open; quiesce queues, release
 *   posted buffers, clear IFF_RUNNING. Returns 0 or negative errno.
 * - ndo_start_xmit: required data path; consumes the skb on
 *   NETDEV_TX_OK, leaves it with the caller on NETDEV_TX_BUSY.
 * - ndo_get_stats64: optional reporting; fills `storage` from
 *   driver counters. NULL is permitted (core would report zeros
 *   once a core exists); the oracle driver provides it.
 *
 * Deliberately omitted at this stage: ndo_set_mac_address,
 * ndo_validate_addr, ethtool ops, and any NAPI poll hook - the
 * kernel side has no dispatch, carrier, or poll semantics to pin
 * them against yet (support-list section 9). The kernel-side
 * netdev implementation (identity-only today) does not call any
 * of these fields yet: parent follow-up, see README.
 */
struct net_device_ops {
	int (*ndo_open)(struct net_device *dev);
	int (*ndo_stop)(struct net_device *dev);
	int (*ndo_start_xmit)(struct sk_buff *skb, struct net_device *dev);
	void (*ndo_get_stats64)(struct net_device *dev,
				struct rtnl_link_stats64 *storage);
};

/*
 * Network device identity skeleton (see header comment). `dev` is
 * the owning device-model object, or NULL until the device model
 * sets it; PCI linkage (pci_dev) is deliberately not typed here
 * until struct device exists.
 *
 * Appended oracle fields (existing offsets unchanged): netdev_ops
 * at offset 72, mtu at 80, flags at 84, tx_queue at 88; struct
 * size 96, alignment 8 (was 72 - parent mirror update listed in
 * the README oracle section).
 */
struct net_device {
	char name[IFNAMSIZ];
	unsigned char dev_addr[6];	/* hardware (MAC) address */
	unsigned int irq;
	unsigned long mem_start;
	unsigned long mem_end;
	unsigned long ioport_start;
	unsigned long ioport_end;
	struct device *dev;
	/* Oracle extension (appended; see header comment). */
	const struct net_device_ops *netdev_ops;
	unsigned int mtu;	/* max frame size excluding Ethernet header */
	unsigned int flags;	/* IFF_* subset above */
	struct netdev_queue tx_queue;
};

/*
 * Allocate a net_device with `sizeof_priv` bytes of driver-private
 * storage immediately following the struct (see netdev_priv()).
 * Returns NULL on failure. Pair with free_netdev(); registration
 * itself is register_netdev().
 */
struct net_device *alloc_etherdev(size_t sizeof_priv);

/* Free a net_device from alloc_etherdev() (must be unregistered
 * first).*/
void free_netdev(struct net_device *dev);

/* Register `dev` with the kernel netdev core. Returns 0 on
 * success or a negative errno. Declared only (see header). */
int register_netdev(struct net_device *dev);

/* Unregister `dev` (device must be stopped/quiesced first, as in
 * Linux). Declared only (see header). */
void unregister_netdev(struct net_device *dev);

/* Hand a received frame to the kernel stack. Always consumes
 * `skb` (the implementation copies the frame out and frees it);
 * returns 0. Callers must not free `skb` after the call. */
int netif_receive_skb(struct net_device *dev, struct sk_buff *skb);

/*
 * Driver-private storage for `dev`: the `sizeof_priv` bytes
 * alloc_etherdev() placed immediately after the struct net_device.
 * Valid only for devices allocated that way (or with equivalent
 * trailing storage); calling it on a bare struct net_device is a
 * caller contract violation. (__inline__ spelling so the header
 * also parses under -std=c90, where plain `inline` is not a
 * keyword.)
 */
static __inline__ void *netdev_priv(const struct net_device *dev)
{
	return (void *)((char *)dev + sizeof(struct net_device));
}

/*
 * Transmit-queue helpers (oracle slice). Pure header inline code
 * over dev->tx_queue: no kernel-side implementation needed.
 * Pairing contract: ndo_start_xmit returning NETDEV_TX_BUSY must
 * be preceded by netif_stop_queue(), and the completion path that
 * frees a queue slot must call netif_wake_queue(); a stopped
 * queue whose wake is missed starves the device. (`__inline__`
 * spelling, as above.)
 */
static __inline__ int netif_queue_stopped(const struct net_device *dev)
{
	return dev && dev->tx_queue.stopped;
}

static __inline__ void netif_stop_queue(struct net_device *dev)
{
	if (dev)
		dev->tx_queue.stopped = 1;
}

static __inline__ void netif_wake_queue(struct net_device *dev)
{
	if (dev)
		dev->tx_queue.stopped = 0;
}

#endif /* _DRAGOS_LINUXKPI_LINUX_NETDEVICE_H_ */
