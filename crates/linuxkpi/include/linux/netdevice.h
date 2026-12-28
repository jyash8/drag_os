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
 * that slice grew the struct from 72 to 96 bytes (the carrier word
 * at offset 92 fills the last tail-pad slot).
 *
 * e1000 slice: the unmodified Linux v6.12 e1000 driver needs the
 * legacy stats block, the feature masks, the address-filter lists
 * and the full ndo_* vtable, so net_device grew to 384 bytes
 * (stats@96, features@280, uc@336, mc@360, ...). Every offset is
 * pinned twice: const asserts in the Rust mirror
 * (crates/kernel/src/linuxkpi/netdevice.rs) and C _Static_asserts
 * in artifacts/kpi-e1000-p2/layout-check.c. `ethtool_ops` is
 * stored as an opaque pointer; the ethtool core that would
 * dispatch it does not exist yet.
 *
 * NAPI (struct napi_struct + the scheduling/completion entry
 * points) is declared below as of the gfx/net extension slice; the
 * kernel-side implementation defers the poll onto the system
 * workqueue (see crates/kernel/src/linuxkpi/napi.rs for the
 * documented model).
 *
 * alloc_etherdev/register_netdev/unregister_netdev/free_netdev are
 * implemented in crates/kernel/src/linuxkpi/netdevice.rs. This
 * header includes skbuff.h so a driver including only netdevice.h
 * still gets a complete struct sk_buff for its own packet-handling
 * code; struct device is forward-declared (its subset definition
 * lives in <linux/device.h>).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_NETDEVICE_H_
#define _DRAGOS_LINUXKPI_LINUX_NETDEVICE_H_

#include <linux/skbuff.h>
#include <linux/types.h>
#include <linux/workqueue.h>
#include <linux/list.h>
#include <stddef.h>

struct device;
struct ifreq;		/* for ndo_eth_ioctl */
struct ethtool_ops;	/* for net_device.ethtool_ops */
struct net_device_ethtool {
	u8 wol_enabled;
};

/*
 * Netdevice feature bitmask (Linux netdev_features.h: u64). Defined here
 * because struct net_device stores features/hw_features/vlan_features;
 * the NETIF_F_* bit values are driver-facing and live where the driver
 * build needs them.
 */
typedef u64 netdev_features_t;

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

/*
 * Private device flags (Linux v6.12 enum netdev_priv_flags, stored in
 * net_device.priv_flags). Full upstream set and values; drivers set the
 * bits they support (e1000: IFF_UNICAST_FLT, IFF_SUPP_NOFCS).
 */
enum netdev_priv_flags {
	IFF_802_1Q_VLAN			= 1 << 0,
	IFF_EBRIDGE			= 1 << 1,
	IFF_BONDING			= 1 << 2,
	IFF_ISATAP			= 1 << 3,
	IFF_WAN_HDLC			= 1 << 4,
	IFF_XMIT_DST_RELEASE		= 1 << 5,
	IFF_DONT_BRIDGE			= 1 << 6,
	IFF_DISABLE_NETPOLL		= 1 << 7,
	IFF_MACVLAN_PORT		= 1 << 8,
	IFF_BRIDGE_PORT			= 1 << 9,
	IFF_OVS_DATAPATH		= 1 << 10,
	IFF_TX_SKB_SHARING		= 1 << 11,
	IFF_UNICAST_FLT			= 1 << 12,
	IFF_TEAM_PORT			= 1 << 13,
	IFF_SUPP_NOFCS			= 1 << 14,
	IFF_LIVE_ADDR_CHANGE		= 1 << 15,
	IFF_MACVLAN			= 1 << 16,
	IFF_XMIT_DST_RELEASE_PERM	= 1 << 17,
	IFF_L3MDEV_MASTER		= 1 << 18,
	IFF_NO_QUEUE			= 1 << 19,
	IFF_OPENVSWITCH			= 1 << 20,
	IFF_L3MDEV_SLAVE		= 1 << 21,
	IFF_TEAM			= 1 << 22,
	IFF_RXFH_CONFIGURED		= 1 << 23,
	IFF_PHONY_HEADROOM		= 1 << 24,
	IFF_MACSEC			= 1 << 25,
	IFF_NO_RX_HANDLER		= 1 << 26,
	IFF_FAILOVER			= 1 << 27,
	IFF_FAILOVER_SLAVE		= 1 << 28,
	IFF_L3MDEV_RX_HANDLER		= 1 << 29,
	IFF_NO_ADDRCONF			= 1U << 30,
	IFF_TX_SKB_NO_LINEAR		= 1U << 31,
};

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
	u64 tx_aborted_errors;
	u64 rx_missed_errors;
};

/*
 * Legacy per-device statistics (Linux v6.12 struct net_device_stats).
 * Linux declares every member as a union of `unsigned long` and
 * `atomic_long_t`; both are 8 bytes on x86_64, so the plain
 * `unsigned long` here has the same layout and the driver's
 * `netdev->stats.rx_packets++`-style updates are ordinary stores.
 */
struct net_device_stats {
	unsigned long rx_packets;
	unsigned long tx_packets;
	unsigned long rx_bytes;
	unsigned long tx_bytes;
	unsigned long rx_errors;
	unsigned long tx_errors;
	unsigned long rx_dropped;
	unsigned long tx_dropped;
	unsigned long multicast;
	unsigned long collisions;
	unsigned long rx_length_errors;
	unsigned long rx_over_errors;
	unsigned long rx_crc_errors;
	unsigned long rx_frame_errors;
	unsigned long rx_fifo_errors;
	unsigned long rx_missed_errors;
	unsigned long tx_aborted_errors;
	unsigned long tx_carrier_errors;
	unsigned long tx_fifo_errors;
	unsigned long tx_heartbeat_errors;
	unsigned long tx_window_errors;
	unsigned long rx_compressed;
	unsigned long tx_compressed;
};

/* Maximum hardware address length (Linux MAX_ADDR_LEN). */
#define MAX_ADDR_LEN	32

/* One hardware address on a net_device address list (subset of Linux's
 * struct netdev_hw_addr: list linkage + the address itself). */
struct netdev_hw_addr {
	struct list_head list;
	unsigned char addr[MAX_ADDR_LEN];
};

/* Address list head (subset: list + count; Linux also keeps an rb tree
 * for lookup, absent until a lookup path exists). */
struct netdev_hw_addr_list {
	struct list_head list;
	int count;
};

/* Iterate the device's unicast filter list. list_for_each_entry is a
 * driver-build helper (e1000_kpi_ext.h); this macro expands only at its
 * use site, after that helper is defined. */
#define netdev_for_each_uc_addr(ha, dev) \
	list_for_each_entry(ha, &(dev)->uc.list, list)
/* Same for the multicast filter list (Linux netdev_for_each_mc_addr). */
#define netdev_for_each_mc_addr(ha, dev) \
	list_for_each_entry(ha, &(dev)->mc.list, list)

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
	/* Appended for the e1000 driver (Linux v6.12 signatures, in the
	 * upstream declaration order where practical). */
	void (*ndo_set_rx_mode)(struct net_device *dev);
	int (*ndo_set_mac_address)(struct net_device *dev, void *addr);
	int (*ndo_validate_addr)(struct net_device *dev);
	int (*ndo_eth_ioctl)(struct net_device *dev, struct ifreq *ifr,
			     int cmd);
	int (*ndo_change_mtu)(struct net_device *dev, int new_mtu);
	void (*ndo_tx_timeout)(struct net_device *dev, unsigned int txqueue);
	int (*ndo_vlan_rx_add_vid)(struct net_device *dev, u16 proto,
				  u16 vid);
	int (*ndo_vlan_rx_kill_vid)(struct net_device *dev, u16 proto,
				   u16 vid);
	netdev_features_t (*ndo_fix_features)(struct net_device *dev,
					     netdev_features_t features);
	int (*ndo_set_features)(struct net_device *dev,
				netdev_features_t features);
	netdev_features_t (*ndo_features_check)(struct sk_buff *skb, struct net_device *dev, netdev_features_t features);
};

/*
 * Network device identity skeleton (see header comment). `dev` is
 * the owning device-model object, or NULL until the device model
 * sets it; PCI linkage (pci_dev) is deliberately not typed here
 * until struct device exists.
 *
 * Appended oracle fields (existing offsets unchanged): netdev_ops
 * at offset 72, mtu at 80, flags at 84, tx_queue at 88, carrier
 * at 92; struct size 96, alignment 8.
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
	unsigned int carrier;	/* link state: only via netif_carrier_* */
	/* Appended e1000 fields (existing offsets unchanged; the Rust
	 * mirror asserts the new offsets). */
	struct net_device_stats stats;	/* legacy counters (ndo_get_stats) */
	netdev_features_t features;	/* active feature bits */
	netdev_features_t hw_features;	/* features the HW can do */
	netdev_features_t vlan_features;	/* features that survive VLAN */
	unsigned int priv_flags;	/* enum netdev_priv_flags bits */
	const struct ethtool_ops *ethtool_ops;
	unsigned char addr_len;		/* hardware address length */
	int watchdog_timeo;		/* TX timeout in jiffies */
	unsigned int min_mtu;
	unsigned int max_mtu;
	struct netdev_hw_addr_list uc;	/* unicast filter list */
	struct netdev_hw_addr_list mc;	/* multicast filter list */
	struct net_device_ethtool *ethtool;
	struct net_device_ethtool ethtool_data;
	void *tstats;
	unsigned char perm_addr[6];
	u8 addr_assign_type;
	u8 pcpu_stat_type;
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

/* Legacy receive entry: consumes `skb` and returns NET_RX_SUCCESS
 * (0) or NET_RX_DROP (1). The DragOS implementation copies into the
 * same RX queue as netif_receive_skb instead of a softirq backlog
 * (documented divergence; see kernel netdevice.rs). */
#define NET_RX_SUCCESS	0
#define NET_RX_DROP	1
int netif_rx(struct sk_buff *skb);

/* Parse the Ethernet header: set skb->dev/protocol and pull the
 * 14-byte header. Returns the on-wire ethertype word as stored in
 * memory (Linux __be16: compare with htons(ETH_P_*)), or 0 if the
 * skb/device is NULL or the frame is shorter than a header. */
u16 eth_type_trans(struct sk_buff *skb, struct net_device *dev);

/* Link-carrier state. netif_carrier_ok() is nonzero iff the link is
 * up; on/off update it (idempotent). The state word is kernel-owned:
 * drivers must use these functions, never the field. */
int netif_carrier_ok(const struct net_device *dev);
void netif_carrier_on(struct net_device *dev);
void netif_carrier_off(struct net_device *dev);

/*
 * NAPI receive polling. A driver registers one napi_struct per RX
 * context with netif_napi_add(), enables it in ndo_open, schedules it
 * from its interrupt handler and completes it from the poll callback.
 *
 * DragOS model (kernel netdevice.h / crates/kernel/src/linuxkpi/
 * napi.rs): the poll is deferred onto the system workqueue and runs in
 * process context, instead of the Linux NET_RX softirq. `state` and
 * `work` are kernel-owned; drivers must not touch them.
 *
 * Lifecycle: netif_napi_add -> napi_enable -> [napi_schedule ->
 * poll -> napi_complete_done]* -> napi_disable -> netif_napi_del.
 * netif_napi_add must run in probe/sleepable context (it pre-spawns
 * the poll worker); napi_schedule may then run from the interrupt
 * handler.
 */
#define NAPI_POLL_WEIGHT	64

struct napi_struct {
	struct net_device *dev;
	int (*poll)(struct napi_struct *, int);
	unsigned int weight;
	unsigned int state;	/* kernel-owned */
	struct work_struct work;	/* kernel-owned deferral item */
	struct sk_buff *skb;	/* kernel-owned frag-chain skb (napi_get_frags) */
};

void netif_napi_add(struct net_device *dev, struct napi_struct *napi,
		    int (*poll)(struct napi_struct *, int), int weight);
void netif_napi_del(struct napi_struct *napi);
void napi_enable(struct napi_struct *napi);
void napi_disable(struct napi_struct *napi);
void napi_schedule(struct napi_struct *napi);
bool napi_schedule_prep(struct napi_struct *napi);
void __napi_schedule(struct napi_struct *napi);
void __napi_schedule_irqoff(struct napi_struct *napi);
bool napi_reschedule(struct napi_struct *napi);
bool napi_complete_done(struct napi_struct *napi, int work_done);
void napi_complete(struct napi_struct *napi);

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

#ifndef IFF_PROMISC
#define IFF_PROMISC   0x100
#define IFF_ALLMULTI  0x200
#define IFF_MULTICAST 0x1000
#endif
static inline bool netdev_mc_empty(struct net_device *dev) { (void)dev; return true; }
static inline void netdev_update_features(struct net_device *dev) { (void)dev; }
static inline void netdev_reset_queue(struct net_device *dev) { (void)dev; }
static inline void synchronize_net(void) {}
#ifndef __DRAGOS_NETDEV_TX_T
#define __DRAGOS_NETDEV_TX_T
typedef int netdev_tx_t;
#endif
static inline bool __netdev_sent_queue(struct net_device *d, unsigned int bytes, bool xmit_more) {
    (void)d; (void)bytes; (void)xmit_more; return true;
}
static inline bool netdev_xmit_more(void) { return false; }
static inline bool netif_subqueue_maybe_stop(struct net_device *d, u16 q, unsigned int desc_avail, unsigned int stop_th, unsigned int wake_th) {
    (void)d; (void)q; (void)desc_avail; (void)stop_th; (void)wake_th; return false;
}
static inline void netif_subqueue_completed_wake(struct net_device *d, u16 q, unsigned int pkts, unsigned int bytes, unsigned int avail, unsigned int th) {
    (void)d; (void)q; (void)pkts; (void)bytes; (void)avail; (void)th;
}
static inline void dev_sw_netstats_tx_add(struct net_device *d, unsigned int packets, unsigned int len) {
    (void)d; (void)packets; (void)len;
}
static inline netdev_features_t vlan_features_check(struct sk_buff *skb, netdev_features_t features) {
    (void)skb; return features;
}
#ifndef NETIF_F_RXFCS
#define NETIF_F_RXFCS (1ULL << 30)
#endif
static inline void rtnl_lock(void) {}
static inline void rtnl_unlock(void) {}
static inline void netif_device_detach(struct net_device *d) { (void)d; }
static inline void netif_device_attach(struct net_device *d) { (void)d; }
static inline void dev_sw_netstats_rx_add(struct net_device *d, unsigned int len) { (void)d; (void)len; }
#ifndef netdev_err
#define netdev_err(dev, fmt, ...)         printk(KERN_ERR fmt, ##__VA_ARGS__)
#define netdev_warn(dev, fmt, ...)        printk(KERN_WARNING fmt, ##__VA_ARGS__)
#define netdev_warn_once(dev, fmt, ...)   printk(KERN_WARNING fmt, ##__VA_ARGS__)
#define netdev_notice(dev, fmt, ...)      printk(KERN_NOTICE fmt, ##__VA_ARGS__)
#define netdev_notice_once(dev, fmt, ...) printk(KERN_NOTICE fmt, ##__VA_ARGS__)
#define netdev_info(dev, fmt, ...)        printk(KERN_INFO fmt, ##__VA_ARGS__)
#endif
static inline int net_ratelimit(void) { return 1; }
static inline bool netif_running(const struct net_device *d) { (void)d; return false; }
static inline void netif_start_queue(struct net_device *d) { netif_wake_queue(d); }
static inline void netif_set_tso_max_segs(struct net_device *d, unsigned int segs) { (void)d; (void)segs; }
static inline void netif_set_tso_max_size(struct net_device *d, unsigned int size) { (void)d; (void)size; }
static inline void dev_fetch_sw_netstats(void *s, const void *t) { (void)s; (void)t; }
static inline void netdev_stats_to_stats64(void *s64, const void *s) { (void)s64; (void)s; }
static inline void netdev_sw_irq_coalesce_default_on(struct net_device *d) { (void)d; }
static inline struct net_device *devm_alloc_etherdev(struct device *dev, int sizeof_priv) {
    (void)dev; return alloc_etherdev((size_t)sizeof_priv);
}
#ifndef NETIF_F_SG
#define NETIF_F_SG        (1ULL << 0)
#define NETIF_F_IP_CSUM   (1ULL << 1)
#define NETIF_F_IPV6_CSUM (1ULL << 3)
#define NETIF_F_HIGHDMA   (1ULL << 5)
#define NETIF_F_TSO       (1ULL << 16)
#define NETIF_F_TSO6      (1ULL << 17)
#endif
#ifndef NET_ADDR_RANDOM
#define NET_ADDR_RANDOM         1
#define NETDEV_PCPU_STAT_TSTATS 1
#endif
#ifndef netif_napi_add
#define _KPI_NAPI_ADD3(d, n, p) netif_napi_add((d), (n), (p), 64)
#define _KPI_NAPI_ADD4(d, n, p, w) netif_napi_add((d), (n), (p), (w))
#define _KPI_NAPI_SEL(_1,_2,_3,_4,NAME,...) NAME
#define netif_napi_add(...) _KPI_NAPI_SEL(__VA_ARGS__, _KPI_NAPI_ADD4, _KPI_NAPI_ADD3)(__VA_ARGS__)
#endif
#endif /* _DRAGOS_LINUXKPI_LINUX_NETDEVICE_H_ */
