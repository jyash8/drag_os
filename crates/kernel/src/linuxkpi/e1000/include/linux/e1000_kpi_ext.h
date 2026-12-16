/*
 * DragOS LinuxKPI e1000 build adapter.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * This header is force-included (`-include linux/e1000_kpi_ext.h`) when the
 * vendored driver is compiled. It never edits the driver and never
 * redefines a DragOS KPI struct: it only adds macros, helper inlines and
 * declarations on top of the canonical KPI headers. Anything that would
 * need a *new field* in a canonical struct cannot be fixed here and is
 * listed in artifacts/e1000-kpi/REPORT.md as a compile blocker instead.
 */
#ifndef _DRAGOS_KPI_E1000_EXT_H_
#define _DRAGOS_KPI_E1000_EXT_H_

#include <linux/types.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/netdevice.h>
#include <linux/skbuff.h>
#include <linux/interrupt.h>
#include <linux/workqueue.h>
#include <linux/timer.h>
#include <linux/dma-mapping.h>
#include <linux/etherdevice.h>
#include <linux/spinlock.h>
#include <linux/mutex.h>
#include <linux/jiffies.h>

/* Atomic integer subset (public Linux API). The canonical DragOS KPI has
 * no <linux/atomic.h> yet; only the operations the driver names exist. */
#ifndef __DRAGOS_KPI_ATOMIC_T
#define __DRAGOS_KPI_ATOMIC_T
typedef struct {
	int counter;
} atomic_t;

#define atomic_read(v)		((v)->counter)
#define atomic_set(v, i)	(((v)->counter) = (i))
#endif

/* UAPI-style fixed-width names the canonical DragOS <linux/types.h> does
 * not alias yet (upstream spells u8 also as __u8 in uapi headers). */
#ifndef __DRAGOS_KPI_UAPI_TYPES
#define __DRAGOS_KPI_UAPI_TYPES
typedef u8	__u8;
typedef u16	__u16;
typedef u32	__u32;
typedef u64	__u64;
typedef s8	__s8;
typedef s16	__s16;
typedef s32	__s32;
typedef s64	__s64;
/* Checksum types (uapi types.h). */
typedef u16	__sum16;
typedef u32	__wsum;
#endif

/* =========================================================================
 * Module registration for a statically linked driver.
 *
 * module_init(fn) emits a non-static wrapper `__kpi_module_init_<fn>` that
 * the DragOS Rust glue calls (the kernel-side loader equivalent for static
 * builds); it does not change what the driver's init function does.
 * module_exit gets the same treatment. Parameter macros are metadata-only in
 * a static build: the driver's own variable definitions carry the defaults.
 * ========================================================================= */
#ifndef module_init
#define module_init(initfn)						\
	int __kpi_module_init_##initfn(void);				\
	int __kpi_module_init_##initfn(void) { return initfn(); }
#endif
#ifndef module_exit
#define module_exit(exitfn)						\
	void __kpi_module_exit_##exitfn(void);				\
	void __kpi_module_exit_##exitfn(void) { exitfn(); }
#endif
#ifndef MODULE_DEVICE_TABLE
#define MODULE_DEVICE_TABLE(type, name)
#endif
#ifndef MODULE_VERSION
#define MODULE_VERSION(version_str)
#endif
#ifndef MODULE_FIRMWARE
#define MODULE_FIRMWARE(fw)
#endif
#ifndef MODULE_ALIAS
#define MODULE_ALIAS(alias)
#endif
#ifndef MODULE_PARM_DESC
#define MODULE_PARM_DESC(param, desc)
#endif
#ifndef module_param
#define module_param(name, type, perm)
#endif
#ifndef module_param_named
#define module_param_named(name, value, type, perm)
#endif
#ifndef module_param_array_named
#define module_param_array_named(name, array, type, nump, perm)
#endif
#ifndef module_param_array
#define module_param_array(name, type, nump, perm)
#endif
#ifndef __read_mostly
#define __read_mostly
#endif

/* Compiler annotation used by switch statements in the driver. */
#ifndef fallthrough
#define fallthrough	__attribute__((__fallthrough__))
#endif
#ifndef __always_unused
#define __always_unused	__attribute__((unused))
#endif

/* Stringify (kernel.h public helpers). */
#ifndef __stringify
#define __stringify_1(x...)	#x
#define __stringify(x...)	__stringify_1(x)
#endif
#ifndef __MODULE_STRING
#define __MODULE_STRING(x)	__stringify(x)
#endif

/* BUG() (kernel.h): unrecoverable condition, kernel-side backend exists. */
#ifndef BUG
#define BUG()	kpi_bug_on(1, __FILE__, __LINE__, "BUG()")
#endif

/* Static mutex initialiser (mutex.h). The kernel-side mutex slot is claimed
 * lazily by the first lock, so a zeroed static is a valid unlocked mutex. */
#ifndef DEFINE_MUTEX
#define DEFINE_MUTEX(mutexname)	struct mutex mutexname = { 0 }
#endif

/* Voluntary reschedule point (sched.h): declared only. */
void cond_resched(void);

/* =========================================================================
 * PCI id-table macros.
 * ========================================================================= */
#ifndef PCI_VENDOR_ID_INTEL
#define PCI_VENDOR_ID_INTEL	0x8086
#endif
#ifndef PCI_VENDOR_ID_VMWARE
#define PCI_VENDOR_ID_VMWARE	0x15ad
#endif
#ifndef PCI_COMMAND
#define PCI_COMMAND		0x04
#define PCI_COMMAND_IO		0x1
#define PCI_COMMAND_MEMORY	0x2
#define PCI_COMMAND_MASTER	0x4
#define PCI_COMMAND_INVALIDATE	0x10
#endif
#ifndef PCI_CLASS_NETWORK_ETHERNET
#define PCI_CLASS_NETWORK_ETHERNET	0x0200
#endif
#ifndef PCI_DEVICE
/* Designated initialiser for the DragOS KPI struct pci_device_id mirror
 * (vendor/device/subvendor/subclass/class/driver_data). The DragOS mirror
 * has no subdevice or class_mask field, so those are not initialised. */
#define PCI_DEVICE(vend, dev)					\
	.vendor = (vend),					\
	.device = (dev),					\
	.subvendor = PCI_ANY_ID,				\
	.subclass = PCI_ANY_ID,					\
	.class = 0
#endif

/* =========================================================================
 * PCI declarations the driver names that the canonical KPI <linux/pci.h>
 * does not declare yet. Declared only (the KPI convention): the entries
 * below are linker blockers until linuxkpi/pci.rs grows them.
 * ========================================================================= */
const char *pci_name(const struct pci_dev *pdev);
int pci_enable_device_mem(struct pci_dev *dev);
void pci_disable_device(struct pci_dev *dev);
int pci_select_bars(struct pci_dev *dev, unsigned long flags);
int pci_request_selected_regions(struct pci_dev *pdev, int bars, const char *name);
void pci_release_selected_regions(struct pci_dev *pdev, int bars);
int pci_set_mwi(struct pci_dev *dev);
void pci_clear_mwi(struct pci_dev *dev);
int pci_save_state(struct pci_dev *dev);
void pci_restore_state(struct pci_dev *dev);
int pci_set_power_state(struct pci_dev *dev, int state);
int pci_enable_wake(struct pci_dev *dev, int state, int enable);
int pci_wake_from_d3(struct pci_dev *dev, bool enable);
int pcix_get_mmrbc(struct pci_dev *dev);
int pcix_set_mmrbc(struct pci_dev *dev, int mmrbc);
int pci_channel_offline(struct pci_dev *dev);
void *pci_ioremap_bar(struct pci_dev *pdev, int bar);

#define PCI_STD_NUM_BARS	6

/* PCI power states, error-recovery types and struct pci_error_handlers
 * live in the canonical <linux/pci.h> now; struct dev_pm_ops lives in
 * <linux/device.h>. Only the driver-build conveniences stay here. */

#define DEFINE_SIMPLE_DEV_PM_OPS(name, suspend_fn, resume_fn)		\
	const struct dev_pm_ops name = { .suspend = suspend_fn, .resume = resume_fn, }
#define pm_sleep_ptr(ptr)	(ptr)

/* =========================================================================
 * Linked-list helpers the canonical KPI <linux/list.h> subset lacks.
 * Pure macros over the canonical struct list_head - no state, no layout.
 * ========================================================================= */
#ifndef list_add
#define list_add(new, head) do {					\
	struct list_head *__next = (head)->next;				\
	(new)->next = __next;						\
	(new)->prev = (head);						\
	__next->prev = (new);						\
	(head)->next = (new);						\
} while (0)
#endif
#ifndef list_add_tail
#define list_add_tail(new, head) do {					\
	struct list_head *__prev = (head)->prev;				\
	(new)->next = (head);						\
	(new)->prev = __prev;						\
	__prev->next = (new);						\
	(head)->prev = (new);						\
} while (0)
#endif
#ifndef list_del
#define list_del(entry) do {						\
	(entry)->next->prev = (entry)->prev;				\
	(entry)->prev->next = (entry)->next;				\
} while (0)
#endif
#ifndef list_del_init
#define list_del_init(entry) do { list_del(entry); INIT_LIST_HEAD(entry); } while (0)
#endif
#ifndef list_empty
#define list_empty(head) ((head)->next == (head))
#endif
#ifndef list_for_each
#define list_for_each(pos, head) \
	for (pos = (head)->next; pos != (head); pos = pos->next)
#endif
#ifndef list_for_each_safe
#define list_for_each_safe(pos, n, head) \
	for (pos = (head)->next, n = pos->next; pos != (head); \
	     pos = n, n = pos->next)
#endif
#ifndef list_for_each_entry
#define list_for_each_entry(pos, head, member)				\
	for (pos = list_entry((head)->next, typeof(*pos), member);	\
	     &pos->member != (head);					\
	     pos = list_entry(pos->member.next, typeof(*pos), member))
#endif
#ifndef list_for_each_entry_safe
#define list_for_each_entry_safe(pos, n, head, member)			\
	for (pos = list_entry((head)->next, typeof(*pos), member),	\
	     n = list_entry(pos->member.next, typeof(*pos), member);	\
	     &pos->member != (head);					\
	     pos = n, n = list_entry(n->member.next, typeof(*n), member))
#endif

/* =========================================================================
 * net_device/netdev helper surface (public Linux names over the canonical
 * DragOS struct net_device where its fields suffice).
 * ========================================================================= */

/* The canonical KPI header pins NETDEV_TX_OK/BUSY as macros (0/1); reuse
 * them so the driver's returns agree with the Rust ndo dispatch. */
typedef int netdev_tx_t;
#ifndef NETDEV_TX_LOCKED
#define NETDEV_TX_LOCKED	2
#endif

/* Message-level bits (public values). */
#define NETIF_MSG_DRV		0x0001
#define NETIF_MSG_PROBE		0x0002
#define NETIF_MSG_LINK		0x0004
#define NETIF_MSG_TIMER		0x0008
#define NETIF_MSG_IFDOWN	0x0010
#define NETIF_MSG_IFUP		0x0020
#define NETIF_MSG_RX_ERR	0x0040
#define NETIF_MSG_TX_ERR	0x0080
#define NETIF_MSG_TX_QUEUED	0x0100
#define NETIF_MSG_INTR		0x0200
#define NETIF_MSG_TX_DONE	0x0400
#define NETIF_MSG_RX_STATUS	0x0800
#define NETIF_MSG_PKTDATA	0x1000
#define NETIF_MSG_HW		0x2000
#define NETIF_MSG_WOL		0x4000

#define netif_msg_init(debug_level, msg_enable)				\
	((debug_level) >= 0						\
	 ? ((debug_level) < 32 ? (1 << (debug_level)) - 1 : 0xffff)	\
	 : (msg_enable))
#define netif_msg_drv(p)	((p)->msg_enable & NETIF_MSG_DRV)
#define netif_msg_probe(p)	((p)->msg_enable & NETIF_MSG_PROBE)
#define netif_msg_link(p)	((p)->msg_enable & NETIF_MSG_LINK)
#define netif_msg_timer(p)	((p)->msg_enable & NETIF_MSG_TIMER)
#define netif_msg_ifdown(p)	((p)->msg_enable & NETIF_MSG_IFDOWN)
#define netif_msg_ifup(p)	((p)->msg_enable & NETIF_MSG_IFUP)
#define netif_msg_rx_err(p)	((p)->msg_enable & NETIF_MSG_RX_ERR)
#define netif_msg_tx_err(p)	((p)->msg_enable & NETIF_MSG_TX_ERR)
#define netif_msg_tx_queued(p)	((p)->msg_enable & NETIF_MSG_TX_QUEUED)
#define netif_msg_intr(p)	((p)->msg_enable & NETIF_MSG_INTR)
#define netif_msg_tx_done(p)	((p)->msg_enable & NETIF_MSG_TX_DONE)
#define netif_msg_rx_status(p)	((p)->msg_enable & NETIF_MSG_RX_STATUS)
#define netif_msg_pktdata(p)	((p)->msg_enable & NETIF_MSG_PKTDATA)
#define netif_msg_hw(p)		((p)->msg_enable & NETIF_MSG_HW)
#define netif_msg_wol(p)	((p)->msg_enable & NETIF_MSG_WOL)

/* Print helpers over the canonical struct net_device (name field exists). */
#define netdev_printk(level, netdev, format, args...)			\
	printk(level "%s: " format, (netdev)->name, ##args)
#define netdev_dbg(netdev, format, args...)				\
	netdev_printk(KERN_DEBUG, netdev, format, ##args)
#define netdev_info(netdev, format, args...)				\
	netdev_printk(KERN_INFO, netdev, format, ##args)
#define netdev_notice(netdev, format, args...)				\
	netdev_printk(KERN_NOTICE, netdev, format, ##args)
#define netdev_warn(netdev, format, args...)				\
	netdev_printk(KERN_WARNING, netdev, format, ##args)
#define netdev_err(netdev, format, args...)				\
	netdev_printk(KERN_ERR, netdev, format, ##args)

/* netif_* print helpers (netdevice.h): the first argument is the driver
 * private struct (message-level source), second the message class name. */
#define netif_err(priv, drv, dev, format, args...)	netdev_err(dev, format, ##args)
#define netif_warn(priv, drv, dev, format, args...)	netdev_warn(dev, format, ##args)
#define netif_notice(priv, drv, dev, format, args...)	netdev_notice(dev, format, ##args)
#define netif_info(priv, drv, dev, format, args...)	netdev_info(dev, format, ##args)
#define netif_dbg(priv, drv, dev, format, args...)	netdev_dbg(dev, format, ##args)

/* pr_* (printk.h): log-level-prefixed printk wrappers. */
#ifndef pr_info
#define pr_info(fmt, args...)	printk(KERN_INFO fmt, ##args)
#define pr_err(fmt, args...)	printk(KERN_ERR fmt, ##args)
#define pr_warn(fmt, args...)	printk(KERN_WARNING fmt, ##args)
#define pr_notice(fmt, args...)	printk(KERN_NOTICE fmt, ##args)
#define pr_debug(fmt, args...)	printk(KERN_DEBUG fmt, ##args)
#define pr_cont(fmt, args...)	printk(fmt, ##args)
#endif

/* Compiler/CPU access macros (public Linux API surface). */
#ifndef READ_ONCE
#define READ_ONCE(x)	(*(volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, val) (*(volatile typeof(x) *)&(x) = (val))
#endif
#ifndef smp_load_acquire
#define smp_load_acquire(p) ({ typeof(*(p)) ___v = READ_ONCE(*(p)); \
			      smp_mb(); ___v; })
#define smp_store_release(p, v) do { smp_mb(); WRITE_ONCE(*(p), (v)); } while (0)
#endif
#ifndef smp_mb__before_atomic
#define smp_mb__before_atomic()	smp_mb()
#define smp_mb__after_atomic()	smp_mb()
#endif

/* Allocation alignment constants (skbuff.h public values). */
#ifndef NET_SKB_PAD
#define NET_SKB_PAD	64
#endif
#ifndef NET_IP_ALIGN
#define NET_IP_ALIGN	2
#endif

/* skb->ip_summed values (public values, skbuff.h). */
#ifndef CHECKSUM_NONE
#define CHECKSUM_NONE		0
#define CHECKSUM_UNNECESSARY	1
#define CHECKSUM_COMPLETE	2
#define CHECKSUM_PARTIAL	3
#endif

/* Tick rate: the DragOS tick is 1 ms (see the canonical timer.h note);
 * defined here because the driver reaches HZ without including jiffies.h
 * in every file. */
#ifndef HZ
#define HZ	1000
#endif

/* netif_napi_add(): Linux 6.12 spells the 3-argument macro over
 * netif_napi_add_weight(); the canonical DragOS KPI header declares the
 * 4-argument form directly. This self-referential macro appends the default
 * weight; the inner name is not re-expanded (C11 6.10.3.4), so the call
 * still resolves to the KPI's netif_napi_add symbol. */
#ifndef NAPI_POLL_WEIGHT
#define NAPI_POLL_WEIGHT	64
#endif
#define netif_napi_add(dev, napi, poll) \
	netif_napi_add((dev), (napi), (poll), NAPI_POLL_WEIGHT)

/* hex dump helper (printk.h). Public prefix values. */
#define DUMP_PREFIX_NONE	0
#define DUMP_PREFIX_ADDRESS	1
#define DUMP_PREFIX_OFFSET	2
#define DUMP_PREFIX_OFFSET_ASCII 3
void print_hex_dump(const char *level, const char *prefix_str, int prefix_type,
		    int rowsize, int groupsize, const void *buf, size_t len,
		    bool ascii);

/* Selected netdev feature bits (public values, v6.12 netdev_features.h). */
#ifndef NETIF_F_SG
#define NETIF_F_SG			((netdev_features_t)(1ULL << 0))
#define NETIF_F_HW_CSUM			((netdev_features_t)(1ULL << 3))
#define NETIF_F_HIGHDMA			((netdev_features_t)(1ULL << 5))
#define NETIF_F_HW_VLAN_CTAG_TX		((netdev_features_t)(1ULL << 7))
#define NETIF_F_HW_VLAN_CTAG_RX		((netdev_features_t)(1ULL << 8))
#define NETIF_F_HW_VLAN_CTAG_FILTER	((netdev_features_t)(1ULL << 9))
#define NETIF_F_TSO			((netdev_features_t)(1ULL << 16))
#define NETIF_F_RXCSUM			((netdev_features_t)(1ULL << 40))
#define NETIF_F_RXFCS			((netdev_features_t)(1ULL << 43))
#define NETIF_F_RXALL			((netdev_features_t)(1ULL << 44))
#endif

/* synchronize_irq: wait for an in-flight handler of `irq` to finish
 * (interrupt.h; declared only - implementation is a kernel-side addition). */
void synchronize_irq(unsigned int irq);
#ifndef IRQF_PROBE_SHARED
#define IRQF_PROBE_SHARED	0x00000100U
#endif

/* Device-model forward declarations: struct device and its helpers live
 * in the canonical <linux/device.h> now. */
struct device;
struct page;

/* Assorted kernel helpers the driver names (declared only). */
int pci_read_config_word(struct pci_dev *dev, int where, u16 *val);
/* Linux: phys_addr_t page_to_phys(struct page *page) - non-const, the
 * caller passes the mutable page skb_frag_page() returns. */
u64 page_to_phys(struct page *page);
int net_ratelimit(void);
void msleep_interruptible(unsigned int msecs);
bool netdev_xmit_more(void);

/* skbuff helpers the driver links: implemented kernel-side (see
 * crates/kernel/src/linuxkpi/netdevice.rs). The VLAN tag is modelled in the
 * skb registry (struct sk_buff has no vlan fields), so the tag accessors are
 * real, not stubs. */
int pskb_trim(struct sk_buff *skb, unsigned int len);
unsigned char *__pskb_pull_tail(struct sk_buff *skb, int delta);
int skb_vlan_tag_present(const struct sk_buff *skb);
u16 skb_vlan_tag_get(const struct sk_buff *skb);

/* skb data alignment (skbuff.h public helper; cache line on x86_64). */
#ifndef SMP_CACHE_BYTES
#define SMP_CACHE_BYTES	64
#endif
#ifndef SKB_DATA_ALIGN
#define SKB_DATA_ALIGN(X) (((X) + (SMP_CACHE_BYTES - 1)) & ~(SMP_CACHE_BYTES - 1))
#endif

/* Start the TX queue (netdevice.h inline missing from the canonical
 * subset): clear the stopped flag the driver's stop sets. */
#ifndef netif_start_queue
#define netif_start_queue(dev)	((dev)->tx_queue.stopped = 0)
#endif

#ifndef WARN
#define WARN(condition, format, args...) ({				\
	int __ret_warn_on = !!(condition);				\
	if (unlikely(__ret_warn_on))					\
		printk(format, ##args);					\
	unlikely(__ret_warn_on);						\
})
#endif
#ifndef WARN_ONCE
#define WARN_ONCE(condition, format, args...) ({				\
	static bool __warned;						\
	int __ret_warn_once = !!(condition);				\
	if (unlikely(__ret_warn_once && !__warned)) {			\
		__warned = true;					\
		printk(format, ##args);					\
	}								\
	unlikely(__ret_warn_once);					\
})
#endif
#define netdev_WARN_ONCE(netdev, format, args...)			\
	WARN_ONCE(1, "netdev %s: " format, (netdev)->name, ##args)

#define SET_NETDEV_DEV(netdev, device)	((netdev)->dev = (void *)(device))

/* Functions that need net_device state the canonical KPI struct does not
 * have yet: declared only (reported blockers), never faked. */
int netif_running(const struct net_device *dev);
int netif_xmit_stopped(const struct netdev_queue *dev_queue);
void netif_device_attach(struct net_device *dev);
void netif_device_detach(struct net_device *dev);
void netif_tx_disable(struct net_device *dev);
void netdev_sent_queue(struct net_device *dev, unsigned int packets);
void netdev_completed_queue(struct net_device *dev, unsigned int packets,
			    unsigned int bytes);
void netdev_reset_queue(struct net_device *dev);
int netdev_uc_count(const struct net_device *dev);
struct netdev_queue *netdev_get_tx_queue(const struct net_device *dev,
					 unsigned int index);

/* =========================================================================
 * sk_buff receive/transmit helpers (public Linux names). Helpers that can
 * be written exactly over the canonical DragOS sk_buff are inlines; the
 * rest are declared only because the canonical struct lacks the fields
 * they read (reported as the skbuff.h blocker cluster).
 * ========================================================================= */

#define MAX_SKB_FRAGS	17

typedef struct skb_frag {
	struct page *bv_page;
	unsigned int bv_len;
	unsigned int bv_offset;
} skb_frag_t;

struct skb_shared_info {
	__u8		flags;
	__u8		meta_len;
	__u8		nr_frags;
	__u8		tx_flags;
	unsigned short	gso_size;
	unsigned short	gso_segs;
	struct sk_buff	*frag_list;
	unsigned int	gso_type;
	skb_frag_t	frags[MAX_SKB_FRAGS];
};

/* The canonical DragOS <linux/skbuff.h> models the shared info at the end of
 * the allocation (skb_end_pointer = head + cap); this keeps the same model. */
#define skb_shinfo(SKB) ((struct skb_shared_info *)skb_end_pointer(SKB))

/* Pinned against the Rust mirror in crates/kernel/src/linuxkpi/netdevice.rs
 * (`SkbSharedInfo`, which asserts size 296): alloc_skb() reserves exactly this
 * trailer past the packet buffer's data area. A layout change on either side
 * must update both. */
_Static_assert(sizeof(struct skb_shared_info) == 296,
	       "skb_shared_info layout changed - update the Rust mirror");

#define SKB_GSO_TCPV4	(1 << 0)
#define SKB_GSO_TCPV6	(1 << 5)

static __inline__ void skb_put_data(struct sk_buff *skb, const void *data,
				   unsigned int len)
{
	void *tmp = skb_put(skb, len);

	if (tmp && len)
		memcpy(tmp, data, len);
}

static __inline__ int skb_is_gso(const struct sk_buff *skb)
{
	return skb_shinfo(skb)->gso_size;
}

static __inline__ int skb_is_gso_v6(const struct sk_buff *skb)
{
	return skb_shinfo(skb)->gso_type & SKB_GSO_TCPV6;
}

static __inline__ unsigned int skb_frag_size(const skb_frag_t *frag)
{
	return frag->bv_len;
}

static __inline__ struct page *skb_frag_page(const skb_frag_t *frag)
{
	return frag->bv_page;
}

/* Declared only: need sk_buff fields absent from the canonical KPI mirror. */
struct sk_buff *napi_alloc_skb(struct napi_struct *napi, unsigned int length);
struct sk_buff *napi_build_skb(void *data, unsigned int frag_size);
void napi_consume_skb(struct sk_buff *skb, int budget);
void napi_free_frags(struct napi_struct *napi);
struct sk_buff *napi_get_frags(struct napi_struct *napi);
int napi_gro_receive(struct napi_struct *napi, struct sk_buff *skb);
int napi_gro_frags(struct napi_struct *napi);
void *netdev_alloc_frag(unsigned int fragsz);
void skb_free_frag(void *addr);
int skb_cow_head(struct sk_buff *skb, unsigned int headroom);
void skb_tx_timestamp(struct sk_buff *skb);
int skb_checksum_help(struct sk_buff *skb);
unsigned int skb_checksum_start_offset(const struct sk_buff *skb);
int skb_network_offset(const struct sk_buff *skb);
int skb_transport_offset(const struct sk_buff *skb);
unsigned int skb_tcp_all_headers(const struct sk_buff *skb);
void skb_fill_page_desc(struct sk_buff *skb, int i, struct page *page,
			int off, int size);
dma_addr_t skb_frag_dma_map(struct device *dev, const skb_frag_t *frag,
			   size_t offset, size_t size, int direction);

/* WARN_ON-style assert over the missing ip_summed field: declared only. */
int skb_checksum_none_assert(const struct sk_buff *skb);

/* =========================================================================
 * DMA helpers the canonical KPI <linux/dma-mapping.h> lacks.
 * ========================================================================= */
#ifndef DMA_BIT_MASK
#define DMA_BIT_MASK(n)	(((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1))
#endif
dma_addr_t dma_map_page(struct device *dev, struct page *page,
		       size_t offset, size_t size, int dir);
void dma_unmap_page(struct device *dev, dma_addr_t dma_address,
		   size_t size, int direction);
int dma_mapping_error(struct device *dev, dma_addr_t dma_addr);
int dma_set_mask_and_coherent(struct device *dev, u64 mask);
int dma_set_mask(struct device *dev, u64 mask);
int dma_set_coherent_mask(struct device *dev, u64 mask);

/* =========================================================================
 * Delayed work / timer helpers.
 * ========================================================================= */
struct delayed_work {
	struct work_struct work;
	struct timer_list timer;
	struct workqueue_struct *wq;
	int cpu;
};

#define INIT_DELAYED_WORK(_work, _func) do {				\
	INIT_WORK(&(_work)->work, _func);				\
	memset(&(_work)->timer, 0, sizeof((_work)->timer));		\
} while (0)

bool schedule_delayed_work(struct delayed_work *dwork, unsigned long delay);
bool cancel_delayed_work_sync(struct delayed_work *dwork);
bool cancel_work_sync(struct work_struct *work);
int del_timer_sync(struct timer_list *timer);
void add_timer(struct timer_list *timer);
int timer_shutdown_sync(struct timer_list *timer);

#endif /* _DRAGOS_KPI_E1000_EXT_H_ */
