/*
 * DragOS LinuxKPI oracle driver: virtio-net (clean-room).
 *
 * Written from the public virtio specification (PCI transport and
 * network-device sections), the DragOS KPI header surface in
 * crates/linuxkpi/include/, and a behavioural reading of the
 * in-tree Rust virtio-net driver (crates/kernel/src/drivers/
 * virtio/net.rs: rx queue 0 / tx queue 1, modern-transport status
 * and feature sequence, posted RX buffers with refill on consume,
 * single-flight TX). No upstream Linux driver source text is
 * reproduced here.
 *
 * Purpose (KPI item 4): prove the KPI surface end-to-end at the
 * source level - probe -> open -> xmit/rx-poll -> stop. The
 * transport step (see oracle/TRANSPORT.md) turned the hw-access
 * shim into real code paths: capability windows are resolved
 * through the two parent-required declarations in
 * <linux/virtio.h> (link-loud until the parent defines them - by
 * design, like every declared-only KPI entry), queue rings are
 * dma_alloc_coherent allocations programmed through the common
 * configuration, payloads bounce through coherent buffers (the
 * skb allocator does not hand out DMA-mappable memory - see the
 * shim section), and open() registers the hard-IRQ handler with
 * request_irq, which queues poll work on system_wq. What remains
 * unimplemented is named piece by piece as TODO(transport):
 * legacy transport, the RX stack handoff (no netif_receive
 * equivalent exists yet), and NAPI scheduling.
 *
 * Entry point: virtio_net_driver_init() registers the PCI driver
 * record below; probe assigns the net_device_ops vtable. (If the
 * sibling-owned oracle/README contract settles on a different
 * entry name, this is the one line to reconcile.)
 *
 * Locking (in-file discipline, AGENTS.md section 1): priv->lock is
 * a leaf KPI spinlock (irqsave semantics). It is never held across
 * allocation, free, or any call that may sleep, and never while
 * taking another KPI lock. GFP_KERNEL allocations happen in open
 * (process context) before the lock is taken; poll-context refill
 * uses GFP_ATOMIC. The kernel-side lock class for this spinlock
 * is a parent integration assignment (see README oracle section).
 */

#include <linux/dma-mapping.h>
#include <linux/errno.h>
#include <linux/interrupt.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/netdevice.h>
#include <linux/pci.h>
#include <linux/skbuff.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/types.h>
#include <linux/virtio.h>
#include <linux/workqueue.h>
#include <stddef.h>

/* Public entry points (defined below; prototypes keep -Wall quiet
 * and document the surface the parent glue links against). */
int virtio_net_probe(struct pci_dev *pdev, const struct pci_device_id *id);
void virtio_net_remove(struct pci_dev *pdev);
int virtio_net_poll(struct net_device *dev, int budget);
irqreturn_t virtio_net_hardirq(int irq, void *dev_id);
int virtio_net_driver_init(void);
void virtio_net_driver_exit(void);

/* Deferred-poll work handler (defined beside the hard-IRQ handler
 * below; forward-declared because probe's INIT_WORK references it
 * before its definition in file order). */
static void vnet_poll_work_fn(struct work_struct *work);

/*
 * Virtio constants used below come from <linux/virtio.h> (public
 * spec): PCI ids, status bits, feature bits, descriptor flags,
 * ring layouts, and the common/network configuration structures.
 * Feature negotiation here: VERSION_1 (transport, required - its
 * absence means legacy-only), MAC, MTU, and STATUS (link state
 * read at probe). Everything else - MRG_RXBUF, guest/host GSO
 * and checksum offloads, control virtqueue, multiqueue - is
 * deliberately not negotiated: the accepted feature word is
 * masked down to exactly these bits (see virtio.h).
 *
 * Queue layout: one receive queue (0), one transmit queue (1),
 * no control queue (matches the in-tree Rust driver's two-queue
 * shape; multiqueue is TODO(transport)). */
#define VNET_QUEUE_RX		0U
#define VNET_QUEUE_TX		1U

/* Layout pins for the virtio.h structures this driver indexes by
 * offsetof: a wrong offset here is a silent device-programming
 * bug, so the sizes are asserted at compile time (gnu11). */
_Static_assert(sizeof(struct virtio_pci_common_cfg) == 56,
	       "common cfg size");
_Static_assert(offsetof(struct virtio_pci_common_cfg, device_status) == 20,
	       "status offset");
_Static_assert(offsetof(struct virtio_pci_common_cfg, queue_select) == 22,
	       "queue_select offset");
_Static_assert(offsetof(struct virtio_pci_common_cfg, queue_enable) == 28,
	       "queue_enable offset");
_Static_assert(offsetof(struct virtio_pci_common_cfg, queue_notify_off) == 30,
	       "queue_notify_off offset");
_Static_assert(offsetof(struct virtio_pci_common_cfg, queue_desc) == 32,
	       "queue_desc offset");
_Static_assert(offsetof(struct virtio_pci_common_cfg, queue_device) == 48,
	       "queue_device offset");
_Static_assert(sizeof(struct virtio_net_config) == 20, "net config size");
_Static_assert(offsetof(struct virtio_net_config, mac) == 0, "mac offset");
_Static_assert(offsetof(struct virtio_net_config, status) == 6,
	       "net status offset");
_Static_assert(offsetof(struct virtio_net_config, mtu) == 10,
	       "net mtu offset");

/*
 * Non-mergeable virtio-net header size (10 bytes: flags, gso_type,
 * hdr_len, gso_size, csum_start, csum_offset). The mergeable-RX
 * variant is 12 bytes and is only correct when MRG_RXBUF is
 * negotiated, which this driver never does. NOTE for bring-up:
 * the in-tree Rust driver uses a 12-byte header against QEMU's
 * transitional device; whether QEMU's modern device accepts the
 * 10-byte non-mergeable shape must be verified live before this
 * constant is trusted (README oracle section, blockers).
 */
#define VNET_HDR_SIZE		10U

#define VNET_RX_BUFS		32U
#define VNET_RX_BUF_SIZE	2048U	/* >= MTU + header + pad */
#define VNET_DEFAULT_MTU	1500U
#define VNET_ETH_HDR_LEN	14U
/* Frames per deferred-poll run (hard-IRQ work item). */
#define VNET_POLL_BUDGET	32
/* Owned pdev<->net_device mappings (remove path; no drvdata in
 * the KPI pci.h skeleton - see the shim section). */
#define VNET_MAX_PDEV_MAPS	4U

/* A driver-side TX chain element (CPU pointers, unlike the
 * device-visible virtio_vring_desc in virtio.h). The shim copies
 * payload bytes out of these into its coherent bounce buffer at
 * submit time (see the shim section's DMA note). RX no longer
 * uses this struct: the shim posts its own bounce descriptors by
 * slot index. */
struct vnet_desc {
	u64 addr;
	u32 len;
	u16 flags;
	u16 next;
};

/* ==================================================================
 * Porting boundary: hw-access shim (transport step).
 *
 * EVERYTHING in this section is the seam between this driver and
 * DragOS's virtio PCI transport, and the bodies are now real:
 * capability windows come from kpi_virtio_capability_base
 * (<linux/virtio.h>, parent-required definition - link-loud
 * until the parent's transport lane lands it, because pci.h's
 * skeleton carries no BDF/BAR state to walk capabilities with),
 * rings and payload bounce buffers are dma_alloc_coherent
 * allocations, and registers are programmed through the common
 * configuration exactly as the specification's PCI transport
 * sequence prescribes. The only remaining parent-required piece
 * behind this seam is that capability resolver plus
 * kpi_virtio_irq_vector (MSI-X/IOAPIC routing): TODO(transport)
 * in each place it is consumed. Register accesses are the
 * virtio.h volatile accessors: specification offsets are
 * aligned, and x86_64 little-endian matches the wire format
 * (no KPI endian helpers exist yet).
 *
 * DMA note (the decision the skeleton deferred, now taken):
 * descriptors carry CPU pointers (skb packet buffers, the TX
 * header buffer), and the kernel-side dma-mapping implementation
 * only accepts HHDM pointers (dma_map_single rejects heap
 * pointers). So payloads bounce through coherent buffers owned
 * by this shim: RX posts VNET_RX_BUFS coherent 2K slots (one per
 * driver slot index) and poll copies the completed frame into
 * its skb; TX copies header+payload into one coherent bounce
 * buffer and posts a single descriptor (the same shape as the
 * in-tree Rust driver's single tx buffer). The skb allocator
 * growing an HHDM-backed variant would retire the bounce - that
 * remains a parent-side optimisation, not a correctness need.
 * ==================================================================
 */

/* One programmed split virtqueue (RX or TX). Ring pointers are
 * CPU (HHDM) views of coherent allocations; the *_dma members are
 * the device-visible addresses programmed into common cfg. */
struct vnet_queue {
	u16 size;
	struct virtio_vring_desc *desc;
	dma_addr_t desc_dma;
	size_t desc_size;
	struct virtio_vring_avail *avail;
	dma_addr_t avail_dma;
	size_t avail_size;
	struct virtio_vring_used *used;
	dma_addr_t used_dma;
	size_t used_size;
	u16 avail_idx;		/* next avail-ring slot to fill */
	u16 last_used;		/* next used-ring slot to harvest */
	volatile unsigned char *notify_addr;	/* this queue's doorbell */
};

struct vnet_hw {
	struct pci_dev *pdev;
	struct net_device *netdev;	/* back-pointer for remove */
	unsigned int status_shadow;
	volatile unsigned char *common;	/* VIRTIO_PCI_CAP_COMMON_CFG */
	volatile unsigned char *notify;	/* VIRTIO_PCI_CAP_NOTIFY_CFG */
	volatile unsigned char *isr;	/* CAP_ISR_CFG, may be NULL */
	volatile unsigned char *device_cfg;	/* CAP_DEVICE_CFG */
	unsigned int notify_multiplier;
	unsigned int irq_vector;	/* 0 = poll-only (see open) */
	struct vnet_queue queues[2];	/* indexed by VNET_QUEUE_* */
	/* Coherent payload bounce (see DMA note above). */
	unsigned char *rx_data;		/* VNET_RX_BUFS slots of RX_BUF_SIZE */
	dma_addr_t rx_dma;
	size_t rx_pool_size;
	unsigned char *tx_data;		/* one TX frame: header + payload */
	dma_addr_t tx_dma;
	size_t tx_pool_size;
};

/* Byte copy without a string header (same rationale as
 * vnet_zero_bytes below: no string.h on the KPI surface). */
static void vnet_copy_bytes(void *dst, const void *src, unsigned int n)
{
	unsigned char *d;
	const unsigned char *s;
	unsigned int i;

	d = (unsigned char *)dst;
	s = (const unsigned char *)src;
	for (i = 0; i < n; i++)
		d[i] = s[i];
}

/* Zero `n` bytes at a coherent allocation (dma_alloc_coherent
 * zeroes in the current kernel-side implementation, but the KPI
 * header does not promise it - do not rely on it). */
static void vnet_zero_mem(void *dst, size_t n)
{
	unsigned char *p;
	size_t i;

	p = (unsigned char *)dst;
	for (i = 0; i < n; i++)
		p[i] = 0;
}

/* Current-queue register helpers (common cfg queue_select gates
 * queue_size/desc/driver/device/notify_off/enable). */
static void vnet_hw_select(struct vnet_hw *hw, unsigned int queue_idx)
{
	virtio_cfg_write16(hw->common,
			   offsetof(struct virtio_pci_common_cfg, queue_select),
			   (u16)queue_idx);
}

/* Write a 64-bit queue address register as lo/hi little-endian
 * words (x86_64 native order is already little-endian; the split
 * keeps this correct regardless of the write accessor width). */
static void vnet_hw_write_queue_addr(struct vnet_hw *hw, unsigned int off,
				     dma_addr_t addr)
{
	virtio_cfg_write32(hw->common, off, (u32)(addr & 0xffffffffULL));
	virtio_cfg_write32(hw->common, off + 4, (u32)(addr >> 32));
}

/* Attach to the device behind `pdev`: resolve the four
 * capability windows through the parent-required transport
 * resolver (virtio.h; TODO(transport): parent defines
 * kpi_virtio_capability_base + kpi_virtio_irq_vector - until
 * then this file links only with those definitions present, by
 * the KPI declared-only convention). Common/notify/device-config
 * windows are mandatory; ISR is optional (irq_ready falls back
 * to used-ring peeking without it). */
static int vnet_hw_attach(struct pci_dev *pdev, struct net_device *dev,
			  struct vnet_hw **hw_out)
{
	struct vnet_hw *hw;
	unsigned int mult;
	int rc;

	hw = (struct vnet_hw *)kzalloc(sizeof(*hw), GFP_KERNEL);
	if (!hw)
		return -ENOMEM;
	hw->pdev = pdev;
	hw->netdev = dev;
	hw->status_shadow = 0;

	hw->common = kpi_virtio_capability_base(pdev,
						VIRTIO_PCI_CAP_COMMON_CFG, NULL);
	mult = 0;
	hw->notify = kpi_virtio_capability_base(pdev,
						VIRTIO_PCI_CAP_NOTIFY_CFG, &mult);
	hw->notify_multiplier = mult ? mult : 4;
	hw->isr = kpi_virtio_capability_base(pdev, VIRTIO_PCI_CAP_ISR_CFG,
					     NULL);
	hw->device_cfg = kpi_virtio_capability_base(pdev,
						    VIRTIO_PCI_CAP_DEVICE_CFG,
						    NULL);
	if (!hw->common || !hw->notify || !hw->device_cfg) {
		rc = -ENODEV;
		goto err;
	}
	/* TODO(transport): parent programs MSI-X (or routes the
	 * IOAPIC line) and reports the vector here; 0 = poll-only. */
	hw->irq_vector = kpi_virtio_irq_vector(pdev);
	*hw_out = hw;
	return 0;

err:
	kfree(hw);
	return rc;
}

/* Release `hw`: quiesce any programmed queue first (queue_enable
 * 0 resets it - the device stops writing the rings), then free
 * the coherent allocations and the block. NULL-safe (kfree and
 * dma_free_coherent both tolerate NULL/0 here; the ring pointers
 * are NULL until queue_setup allocates them). */
static void vnet_hw_free_queue(struct vnet_hw *hw, unsigned int queue_idx);
static void vnet_hw_free(struct vnet_hw *hw)
{
	if (!hw)
		return;
	vnet_hw_free_queue(hw, VNET_QUEUE_RX);
	vnet_hw_free_queue(hw, VNET_QUEUE_TX);
	if (hw->rx_data)
		dma_free_coherent((struct device *)0, hw->rx_pool_size,
				  hw->rx_data, hw->rx_dma);
	if (hw->tx_data)
		dma_free_coherent((struct device *)0, hw->tx_pool_size,
				  hw->tx_data, hw->tx_dma);
	kfree(hw);
}

static void vnet_hw_free_queue(struct vnet_hw *hw, unsigned int queue_idx)
{
	struct vnet_queue *q;

	if (!hw || queue_idx > VNET_QUEUE_TX)
		return;
	q = &hw->queues[queue_idx];
	if (!q->size)
		return;	/* never programmed: nothing allocated */
	if (hw->common) {
		vnet_hw_select(hw, queue_idx);
		virtio_cfg_write16(hw->common,
				   offsetof(struct virtio_pci_common_cfg,
					    queue_enable),
				   0);
	}
	if (q->desc)
		dma_free_coherent((struct device *)0, q->desc_size,
				  q->desc, q->desc_dma);
	if (q->avail)
		dma_free_coherent((struct device *)0, q->avail_size,
				  q->avail, q->avail_dma);
	if (q->used)
		dma_free_coherent((struct device *)0, q->used_size,
				  q->used, q->used_dma);
	q->desc = (struct virtio_vring_desc *)0;
	q->avail = (struct virtio_vring_avail *)0;
	q->used = (struct virtio_vring_used *)0;
	q->size = 0;
}

/* Write the device status byte (common cfg device_status). */
static int vnet_hw_set_status(struct vnet_hw *hw, unsigned int status)
{
	if (!hw || !hw->common)
		return -ENODEV;
	virtio_cfg_write8(hw->common,
			  offsetof(struct virtio_pci_common_cfg, device_status),
			  (u8)status);
	hw->status_shadow = status;
	return 0;
}

/* Read the device status byte (common cfg device_status). */
static int vnet_hw_get_status(struct vnet_hw *hw, unsigned int *status_out)
{
	if (!hw || !hw->common || !status_out)
		return -EINVAL;
	*status_out = virtio_cfg_read8(hw->common,
				       offsetof(struct virtio_pci_common_cfg,
						device_status));
	return 0;
}

/* Read both offered-feature words (select 1 for the high word,
 * then select 0 for the low word - either order is legal as long
 * as each read follows its select). */
static int vnet_hw_read_features(struct vnet_hw *hw, u32 *lo_out, u32 *hi_out)
{
	if (!hw || !hw->common || !lo_out || !hi_out)
		return -EINVAL;
	virtio_cfg_write32(hw->common,
			   offsetof(struct virtio_pci_common_cfg,
				    device_feature_select),
			   1);
	*hi_out = virtio_cfg_read32(hw->common,
				    offsetof(struct virtio_pci_common_cfg,
					     device_feature));
	virtio_cfg_write32(hw->common,
			   offsetof(struct virtio_pci_common_cfg,
				    device_feature_select),
			   0);
	*lo_out = virtio_cfg_read32(hw->common,
				    offsetof(struct virtio_pci_common_cfg,
					     device_feature));
	return 0;
}

/* Write the accepted-feature words (high word first, then low). */
static int vnet_hw_write_features(struct vnet_hw *hw, u32 lo, u32 hi)
{
	if (!hw || !hw->common)
		return -ENODEV;
	virtio_cfg_write32(hw->common,
			   offsetof(struct virtio_pci_common_cfg,
				    driver_feature_select),
			   1);
	virtio_cfg_write32(hw->common,
			   offsetof(struct virtio_pci_common_cfg, driver_feature),
			   hi);
	virtio_cfg_write32(hw->common,
			   offsetof(struct virtio_pci_common_cfg,
				    driver_feature_select),
			   0);
	virtio_cfg_write32(hw->common,
			   offsetof(struct virtio_pci_common_cfg, driver_feature),
			   lo);
	return 0;
}

/* Read the 6-byte MAC from device config (virtio_net_config.mac). */
static int vnet_hw_read_mac(struct vnet_hw *hw, unsigned char *mac_out)
{
	unsigned int i;

	if (!hw || !hw->device_cfg || !mac_out)
		return -EINVAL;
	for (i = 0; i < ETH_ALEN; i++)
		mac_out[i] = virtio_cfg_read8(hw->device_cfg,
					      offsetof(struct virtio_net_config,
						       mac) + i);
	return 0;
}

/* Read the le16 MTU from device config (virtio_net_config.mtu).
 * x86_64 is little-endian, matching the wire format (no KPI
 * endian helpers exist yet - TODO(transport) if a big-endian
 * target ever appears). */
static int vnet_hw_read_mtu(struct vnet_hw *hw, u16 *mtu_out)
{
	if (!hw || !hw->device_cfg || !mtu_out)
		return -EINVAL;
	*mtu_out = virtio_cfg_read16(hw->device_cfg,
				     offsetof(struct virtio_net_config, mtu));
	return 0;
}

/* Read link state from device config (virtio_net_config.status;
 * only valid when VIRTIO_NET_F_STATUS was negotiated - the
 * caller checks). *up_out is 1 when the link is reported up. */
static int vnet_hw_read_link_status(struct vnet_hw *hw, unsigned int *up_out)
{
	u16 raw;

	if (!hw || !hw->device_cfg || !up_out)
		return -EINVAL;
	raw = virtio_cfg_read16(hw->device_cfg,
				offsetof(struct virtio_net_config, status));
	*up_out = (raw & VIRTIO_NET_CONFIG_STATUS_LINK_UP) ? 1 : 0;
	return 0;
}

/* Discover and programme one virtqueue (spec PCI transport
 * sequence): select the queue, read its size, allocate the
 * descriptor/avail/used rings coherently, programme their
 * guest-physical addresses, and latch this queue's notify doorbell
 * (notify base + queue_notify_off * multiplier). Enabling is the
 * separate next step (vnet_hw_queue_enable), per the spec. RX
 * setup also allocates the RX bounce pool, TX setup the TX
 * bounce buffer (see the DMA note above). */
static int vnet_hw_queue_setup(struct vnet_hw *hw, unsigned int queue_idx,
			       u16 *queue_size_out)
{
	struct vnet_queue *q;
	u16 size;
	u16 notify_off;
	int rc;

	if (!hw || !hw->common || queue_idx > VNET_QUEUE_TX || !queue_size_out)
		return -EINVAL;
	q = &hw->queues[queue_idx];
	if (q->size)
		return -EBUSY;	/* already programmed (probe bug) */

	vnet_hw_select(hw, queue_idx);
	size = virtio_cfg_read16(hw->common,
				 offsetof(struct virtio_pci_common_cfg, queue_size));
	if (!size || (size & (size - 1)) != 0)
		return -ENODEV;	/* device advertises no usable queue */
	q->size = size;
	q->desc_size = (size_t)size * sizeof(struct virtio_vring_desc);
	q->avail_size = offsetof(struct virtio_vring_avail, ring) +
			(size_t)size * sizeof(u16);
	q->used_size = offsetof(struct virtio_vring_used, ring) +
		       (size_t)size * sizeof(struct virtio_vring_used_elem);

	q->desc = (struct virtio_vring_desc *)dma_alloc_coherent(
		(struct device *)0, q->desc_size, &q->desc_dma, GFP_KERNEL);
	q->avail = (struct virtio_vring_avail *)dma_alloc_coherent(
		(struct device *)0, q->avail_size, &q->avail_dma, GFP_KERNEL);
	q->used = (struct virtio_vring_used *)dma_alloc_coherent(
		(struct device *)0, q->used_size, &q->used_dma, GFP_KERNEL);
	if (!q->desc || !q->avail || !q->used) {
		rc = -ENOMEM;
		goto err;
	}
	vnet_zero_mem(q->desc, q->desc_size);
	vnet_zero_mem(q->avail, q->avail_size);
	vnet_zero_mem(q->used, q->used_size);
	q->avail_idx = 0;
	q->last_used = 0;

	vnet_hw_write_queue_addr(hw,
				 offsetof(struct virtio_pci_common_cfg,
					  queue_desc),
				 q->desc_dma);
	vnet_hw_write_queue_addr(hw,
				 offsetof(struct virtio_pci_common_cfg,
					  queue_driver),
				 q->avail_dma);
	vnet_hw_write_queue_addr(hw,
				 offsetof(struct virtio_pci_common_cfg,
					  queue_device),
				 q->used_dma);

	notify_off = virtio_cfg_read16(hw->common,
				       offsetof(struct virtio_pci_common_cfg,
						queue_notify_off));
	q->notify_addr = hw->notify +
			 (unsigned int)notify_off * hw->notify_multiplier;

	if (queue_idx == VNET_QUEUE_RX) {
		hw->rx_pool_size = (size_t)VNET_RX_BUFS * VNET_RX_BUF_SIZE;
		hw->rx_data = (unsigned char *)dma_alloc_coherent(
			(struct device *)0, hw->rx_pool_size, &hw->rx_dma,
			GFP_KERNEL);
		if (!hw->rx_data) {
			rc = -ENOMEM;
			goto err;
		}
	} else {
		hw->tx_pool_size = VNET_RX_BUF_SIZE;
		hw->tx_data = (unsigned char *)dma_alloc_coherent(
			(struct device *)0, hw->tx_pool_size, &hw->tx_dma,
			GFP_KERNEL);
		if (!hw->tx_data) {
			rc = -ENOMEM;
			goto err;
		}
	}

	*queue_size_out = size;
	return 0;

err:
	/* Free exactly what this call allocated (NULL-checked in
	 * the free helper); frees with q->size still set so the
	 * helper also writes queue_enable=0 defensively. */
	vnet_hw_free_queue(hw, queue_idx);
	return rc;
}

/* Enable a programmed queue (common cfg queue_enable = 1; the
 * spec resets the queue on the 0->1 transition). */
static int vnet_hw_queue_enable(struct vnet_hw *hw, unsigned int queue_idx)
{
	if (!hw || !hw->common || queue_idx > VNET_QUEUE_TX)
		return -EINVAL;
	if (!hw->queues[queue_idx].size)
		return -ENODEV;
	vnet_hw_select(hw, queue_idx);
	virtio_cfg_write16(hw->common,
			   offsetof(struct virtio_pci_common_cfg, queue_enable),
			   1);
	return 0;
}

/* Disable/quiesce a queue (stop path; queue_enable = 0 resets
 * the queue per the spec, after which the device no longer
 * accesses its rings - this is what makes freeing the in-flight
 * TX skb in stop() safe). */
static int vnet_hw_queue_disable(struct vnet_hw *hw, unsigned int queue_idx)
{
	if (!hw || !hw->common || queue_idx > VNET_QUEUE_TX)
		return -EINVAL;
	vnet_hw_select(hw, queue_idx);
	virtio_cfg_write16(hw->common,
			   offsetof(struct virtio_pci_common_cfg, queue_enable),
			   0);
	return 0;
}

/* Publish one receive descriptor for driver slot `slot_idx`
 * (device-writable, into the coherent bounce pool - see the DMA
 * note above; the skb itself stays driver-side until poll copies
 * the completed frame out of the bounce). Slot indices must be
 * distinct and below the queue size: the avail ring index wraps
 * at the queue size, so two live posts of one slot would alias.
 * Ring writes go through volatile views: the descriptor and
 * avail entry must reach the device before the avail idx bump. */
static int vnet_hw_submit_rx(struct vnet_hw *hw, unsigned int slot_idx)
{
	struct vnet_queue *q;
	volatile struct virtio_vring_desc *desc;
	volatile u16 *avail_ring;
	u16 idx;

	if (!hw || !hw->rx_data || slot_idx >= VNET_RX_BUFS)
		return -EINVAL;
	q = &hw->queues[VNET_QUEUE_RX];
	if (!q->size || slot_idx >= q->size)
		return -ENOSPC;	/* queue smaller than the slot pool */
	desc = (volatile struct virtio_vring_desc *)&q->desc[slot_idx];
	desc->addr = hw->rx_dma +
		     (dma_addr_t)slot_idx * (dma_addr_t)VNET_RX_BUF_SIZE;
	desc->len = VNET_RX_BUF_SIZE;
	desc->flags = VIRTQ_DESC_F_WRITE;
	desc->next = 0;
	idx = q->avail_idx;
	avail_ring = (volatile u16 *)&q->avail->ring[0];
	avail_ring[idx & (u16)(q->size - 1)] = (u16)slot_idx;
	q->avail_idx = (u16)(idx + 1);
	*(volatile u16 *)&q->avail->idx = q->avail_idx;
	return 0;
}

/* Copy the completed RX bounce slot `slot_idx` (device-written,
 * `len` bytes) into the caller's skb buffer. Called by poll
 * after vnet_hw_poll_rx returns the slot id + length. */
static int vnet_hw_copy_rx(struct vnet_hw *hw, unsigned int slot_idx,
			   unsigned char *dst, unsigned int len)
{
	if (!hw || !hw->rx_data || !dst || slot_idx >= VNET_RX_BUFS ||
	    len > VNET_RX_BUF_SIZE)
		return -EINVAL;
	vnet_copy_bytes(dst, hw->rx_data + (size_t)slot_idx * VNET_RX_BUF_SIZE,
			len);
	return 0;
}

/* Publish the transmit chain: flatten header+payload into the
 * coherent TX bounce and post a single descriptor (the driver
 * always hands over a 2-element chain; anything else is a driver
 * bug). Single-flight is the caller's contract (priv->tx_busy),
 * so descriptor 0 / avail-head 0 reuse is safe here. Must never
 * allocate or sleep (called under priv->lock from xmit). */
static int vnet_hw_submit_tx(struct vnet_hw *hw,
			     const struct vnet_desc *chain, unsigned int ndesc)
{
	struct vnet_queue *q;
	volatile struct virtio_vring_desc *desc;
	unsigned int total;
	u16 idx;

	if (!hw || !hw->tx_data || !chain || ndesc != 2)
		return -EINVAL;
	q = &hw->queues[VNET_QUEUE_TX];
	if (!q->size)
		return -ENODEV;
	total = chain[0].len + chain[1].len;
	if (total > hw->tx_pool_size)
		return -ENOSPC;
	vnet_copy_bytes(hw->tx_data,
			(const unsigned char *)(unsigned long)chain[0].addr,
			chain[0].len);
	vnet_copy_bytes(hw->tx_data + chain[0].len,
			(const unsigned char *)(unsigned long)chain[1].addr,
			chain[1].len);
	desc = (volatile struct virtio_vring_desc *)&q->desc[0];
	desc->addr = hw->tx_dma;
	desc->len = total;
	desc->flags = 0;
	desc->next = 0;
	idx = q->avail_idx;
	*(volatile u16 *)&q->avail->ring[idx & (u16)(q->size - 1)] = 0;
	q->avail_idx = (u16)(idx + 1);
	*(volatile u16 *)&q->avail->idx = q->avail_idx;
	return 0;
}

/* Ring the queue's notify doorbell: write the queue index (le16)
 * to the queue's notify register (spec: notification structure). */
static int vnet_hw_notify(struct vnet_hw *hw, unsigned int queue_idx)
{
	struct vnet_queue *q;

	if (!hw || queue_idx > VNET_QUEUE_TX)
		return -EINVAL;
	q = &hw->queues[queue_idx];
	if (!q->notify_addr)
		return -ENODEV;
	virtio_cfg_write16(q->notify_addr, 0, (u16)queue_idx);
	return 0;
}

/* Harvest one used-ring completion from `queue_idx` (id +
 * device-written length). Returns 0 on completion, -EAGAIN when
 * the used ring has nothing new. Shared by RX/TX poll. The idx
 * read is volatile and precedes the element read, per the split
 * virtqueue used-ring protocol. */
static int vnet_hw_poll_queue(struct vnet_hw *hw, unsigned int queue_idx,
			      u32 *id_out, u32 *len_out)
{
	struct vnet_queue *q;
	volatile u16 *used_idx;
	u16 idx;
	unsigned int slot;
	volatile struct virtio_vring_used_elem *elem;

	if (!hw || !id_out || !len_out || queue_idx > VNET_QUEUE_TX)
		return -EINVAL;
	q = &hw->queues[queue_idx];
	if (!q->size || !q->used)
		return -ENODEV;
	used_idx = (volatile u16 *)&q->used->idx;
	idx = *used_idx;
	if (idx == q->last_used)
		return -EAGAIN;
	slot = (unsigned int)(q->last_used & (u16)(q->size - 1));
	elem = (volatile struct virtio_vring_used_elem *)&q->used->ring[slot];
	*id_out = elem->id;
	*len_out = elem->len;
	q->last_used = (u16)(q->last_used + 1);
	return 0;
}

/* Harvest one completed receive descriptor (id + device-written
 * length). Returns 0 on completion, -EAGAIN when drained. */
static int vnet_hw_poll_rx(struct vnet_hw *hw, u32 *id_out, u32 *len_out)
{
	return vnet_hw_poll_queue(hw, VNET_QUEUE_RX, id_out, len_out);
}

/* Harvest one completed transmit descriptor. */
static int vnet_hw_poll_tx(struct vnet_hw *hw, u32 *id_out, u32 *len_out)
{
	return vnet_hw_poll_queue(hw, VNET_QUEUE_TX, id_out, len_out);
}

/* Tell the hard-IRQ handler whether the device has work, and
 * acknowledge it. With an ISR window mapped, reading it both
 * reports (queue bit) and acknowledges (spec: ISR status).
 * Without one, peek the used rings without consuming (no
 * acknowledge exists then - the level-triggered source stays
 * asserted until poll drains the ring, so a ready answer must
 * schedule poll, which the hard-IRQ handler does). */
static int vnet_hw_irq_ready(struct vnet_hw *hw)
{
	unsigned char isr;
	struct vnet_queue *q;
	unsigned int i;

	if (!hw)
		return -ENODEV;
	if (hw->isr) {
		isr = (unsigned char)virtio_cfg_read8(hw->isr, 0);
		return (isr & VIRTIO_PCI_ISR_QUEUE) ? 0 : -EAGAIN;
	}
	for (i = 0; i < 2; i++) {
		q = &hw->queues[i];
		if (q->size && q->used &&
		    *(volatile u16 *)&q->used->idx != q->last_used)
			return 0;
	}
	return -EAGAIN;
}

/* pdev<->net_device map for the remove path. pci.h has no
 * drvdata helpers (TODO(transport): pci_set/get_drvdata once the
 * KPI PCI surface grows them - parent/mirror lane), so the
 * driver keeps its own tiny fixed map. Leaf spinlock, irqsave
 * discipline; entries are added at probe and removed at
 * remove/error-unwind. */
static DEFINE_SPINLOCK(vnet_map_lock);
static struct pci_dev *vnet_map_pdev[VNET_MAX_PDEV_MAPS];
static struct net_device *vnet_map_dev[VNET_MAX_PDEV_MAPS];

static int vnet_map_add(struct pci_dev *pdev, struct net_device *dev)
{
	unsigned long flags;
	unsigned int i;
	int rc;

	rc = -ENOMEM;
	flags = spin_lock_irqsave(&vnet_map_lock);
	for (i = 0; i < VNET_MAX_PDEV_MAPS; i++) {
		if (!vnet_map_pdev[i]) {
			vnet_map_pdev[i] = pdev;
			vnet_map_dev[i] = dev;
			rc = 0;
			break;
		}
	}
	spin_unlock_irqrestore(&vnet_map_lock, flags);
	return rc;
}

static void vnet_map_remove(struct pci_dev *pdev)
{
	unsigned long flags;
	unsigned int i;

	flags = spin_lock_irqsave(&vnet_map_lock);
	for (i = 0; i < VNET_MAX_PDEV_MAPS; i++) {
		if (vnet_map_pdev[i] == pdev) {
			vnet_map_pdev[i] = (struct pci_dev *)0;
			vnet_map_dev[i] = (struct net_device *)0;
			break;
		}
	}
	spin_unlock_irqrestore(&vnet_map_lock, flags);
}

/* Find the net_device belonging to `pdev` (remove path), or NULL
 * when this driver never probed it. */
static struct net_device *vnet_hw_netdev_of(struct pci_dev *pdev)
{
	unsigned long flags;
	unsigned int i;
	struct net_device *dev;

	dev = (struct net_device *)0;
	flags = spin_lock_irqsave(&vnet_map_lock);
	for (i = 0; i < VNET_MAX_PDEV_MAPS; i++) {
		if (vnet_map_pdev[i] == pdev) {
			dev = vnet_map_dev[i];
			break;
		}
	}
	spin_unlock_irqrestore(&vnet_map_lock, flags);
	return dev;
}

/* ==================================================================
 * Driver-private state (lives in netdev_priv()).
 * ==================================================================
 */

struct vnet_rx_slot {
	struct sk_buff *skb;	/* NULL when the slot is free */
};

struct virtio_net_priv {
	struct net_device *dev;
	struct vnet_hw *hw;
	spinlock_t lock;
	unsigned int running;
	unsigned int tx_busy;
	unsigned int irq_registered;	/* request_irq outstanding */
	unsigned int link_up;	/* last config status read (probe) */
	struct work_struct poll_work;	/* hard-IRQ -> deferred poll */
	u64 features_offered;
	u64 features_accepted;
	u16 rx_queue_size;
	u16 tx_queue_size;
	struct vnet_rx_slot rx_slots[VNET_RX_BUFS];
	struct sk_buff *tx_skb;	/* owned by the in-flight TX chain */
	struct vnet_desc tx_chain[2];
	unsigned char tx_hdr[VNET_HDR_SIZE];
	/* Statistics counters, reported by ndo_get_stats64. Fields
	 * only count events this driver actually handled (see
	 * poll: RX frames count as dropped, not packets, while the
	 * stack handoff does not exist). */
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

static struct virtio_net_priv *vnet_priv_of(struct net_device *dev)
{
	return (struct virtio_net_priv *)netdev_priv(dev);
}

/* Zero `n` bytes without a string.h (the KPI surface has no
 * string header yet; byte loops keep this file compilable
 * against exactly the declared surface). */
static void vnet_zero_bytes(void *dst, unsigned int n)
{
	unsigned char *p;
	unsigned int i;

	p = (unsigned char *)dst;
	for (i = 0; i < n; i++)
		p[i] = 0;
}

/* Release every posted RX skb (device already quiesced by the
 * caller). Takes the lock only to detach each slot pointer;
 * frees happen lock-free. */
static void vnet_release_rx(struct virtio_net_priv *priv)
{
	struct sk_buff *skb;
	unsigned long flags;
	unsigned int i;

	for (i = 0; i < VNET_RX_BUFS; i++) {
		flags = spin_lock_irqsave(&priv->lock);
		skb = priv->rx_slots[i].skb;
		priv->rx_slots[i].skb = (struct sk_buff *)0;
		spin_unlock_irqrestore(&priv->lock, flags);
		if (skb)
			kfree_skb(skb);
	}
}

/* Post one receive buffer into slot `slot_idx`. Allocation and
 * the skb_put() that sizes the buffer for the device happen
 * outside priv->lock; the slot is published under the lock
 * before the (lock-free) shim submit. Returns 0 when posted. */
static int vnet_refill_one(struct virtio_net_priv *priv,
			   unsigned int slot_idx, gfp_t gfp)
{
	struct sk_buff *skb;
	unsigned long flags;
	int rc;

	if (slot_idx >= VNET_RX_BUFS)
		return -EINVAL;
	flags = spin_lock_irqsave(&priv->lock);
	if (priv->rx_slots[slot_idx].skb) {
		spin_unlock_irqrestore(&priv->lock, flags);
		return -EBUSY;
	}
	spin_unlock_irqrestore(&priv->lock, flags);

	skb = dev_alloc_skb(VNET_RX_BUF_SIZE, gfp);
	if (!skb)
		return -ENOMEM;
	/* Size the packet window to the full buffer: poll copies the
	 * device-written frame (header + frame, up to
	 * VNET_RX_BUF_SIZE bytes) into it and trims to the live
	 * length on completion (the device itself writes only the
	 * shim's coherent bounce slot - see the shim DMA note). */
	if (!skb_put(skb, VNET_RX_BUF_SIZE)) {
		kfree_skb(skb);
		return -ENOSPC;
	}

	flags = spin_lock_irqsave(&priv->lock);
	priv->rx_slots[slot_idx].skb = skb;
	spin_unlock_irqrestore(&priv->lock, flags);

	rc = vnet_hw_submit_rx(priv->hw, slot_idx);
	if (rc) {
		flags = spin_lock_irqsave(&priv->lock);
		priv->rx_slots[slot_idx].skb = (struct sk_buff *)0;
		spin_unlock_irqrestore(&priv->lock, flags);
		kfree_skb(skb);
		return rc;
	}
	(void)vnet_hw_notify(priv->hw, VNET_QUEUE_RX);
	return 0;
}

/* Feature negotiation, modern-transport sequence: reset, ACK,
 * read offered features, mask to the bits this driver wants,
 * write accepted features, DRIVER|FEATURES_OK, read back the
 * FEATURES_OK bit (spec: if it is not set the device rejected
 * the offer and must be reset). DRIVER_OK is set in open, once
 * the RX buffers are posted. */
static int vnet_negotiate_features(struct virtio_net_priv *priv)
{
	unsigned int status;
	u32 lo;
	u32 hi;
	u32 want_lo;
	u32 want_hi;
	int rc;

	rc = vnet_hw_set_status(priv->hw, 0);
	if (rc)
		return rc;
	rc = vnet_hw_set_status(priv->hw, VIRTIO_PCI_STATUS_ACKNOWLEDGE);
	if (rc)
		return rc;
	rc = vnet_hw_read_features(priv->hw, &lo, &hi);
	if (rc)
		return rc;
	priv->features_offered = ((u64)hi << 32) | (u64)lo;
	/* VERSION_1 is bit 32: bit 0 of the high word. A device
	 * without it speaks only the legacy transport, which this
	 * driver does not implement (TODO(transport): legacy). */
	if (!(hi & (1U << (VIRTIO_F_VERSION_1 - 32)))) {
		(void)vnet_hw_set_status(priv->hw, 0);
		return -ENODEV;
	}
	want_lo = lo & ((1U << VIRTIO_NET_F_MTU) | (1U << VIRTIO_NET_F_MAC) |
			(1U << VIRTIO_NET_F_STATUS));
	want_hi = hi & (1U << (VIRTIO_F_VERSION_1 - 32));
	priv->features_accepted = ((u64)want_hi << 32) | (u64)want_lo;
	rc = vnet_hw_write_features(priv->hw, want_lo, want_hi);
	if (rc)
		return rc;
	rc = vnet_hw_set_status(priv->hw, VIRTIO_PCI_STATUS_ACKNOWLEDGE |
					    VIRTIO_PCI_STATUS_DRIVER |
					    VIRTIO_PCI_STATUS_FEATURES_OK);
	if (rc)
		return rc;
	rc = vnet_hw_get_status(priv->hw, &status);
	if (rc)
		return rc;
	if (status & VIRTIO_PCI_STATUS_FAILED) {
		(void)vnet_hw_set_status(priv->hw, 0);
		return -EIO;
	}
	if (!(status & VIRTIO_PCI_STATUS_FEATURES_OK)) {
		(void)vnet_hw_set_status(priv->hw, 0);
		return -EIO;
	}
	return 0;
}

/* ndo_open: post receive buffers, register the hard-IRQ handler
 * (when the transport routed a vector), then set DRIVER_OK. */
static int vnet_open(struct net_device *dev)
{
	struct virtio_net_priv *priv;
	unsigned int posted;
	unsigned int i;
	int first_err;
	int rc;

	if (!dev)
		return -EINVAL;
	priv = vnet_priv_of(dev);
	if (priv->running)
		return -EBUSY;
	if (!priv->hw)
		return -ENODEV;

	posted = 0;
	first_err = 0;
	for (i = 0; i < VNET_RX_BUFS; i++) {
		rc = vnet_refill_one(priv, i, GFP_KERNEL);
		if (rc == 0) {
			posted++;
		} else if (!first_err) {
			first_err = rc;
		}
	}
	if (!posted)
		return first_err ? first_err : -ENOMEM;
	if (first_err)
		printk(KERN_WARNING "virtio_net: partial RX refill (%d)\n",
		       first_err);

	/* Register the hard-IRQ handler before DRIVER_OK so no
	 * completion can arrive unclaimed. Vector 0 means the parent
	 * transport routed none yet (TODO(transport):
	 * kpi_virtio_irq_vector): poll-only mode, degraded visibly
	 * - RX/TX completion then depends on a future poll caller
	 * (timer/NAPI), never on a faked interrupt. */
	if (priv->hw->irq_vector) {
		rc = request_irq(priv->hw->irq_vector, virtio_net_hardirq,
				 0, "virtio-net", dev);
		if (rc) {
			vnet_release_rx(priv);
			return rc;
		}
		priv->irq_registered = 1;
	} else {
		printk(KERN_WARNING
		       "virtio_net: no IRQ vector (poll-only mode)\n");
	}

	rc = vnet_hw_set_status(priv->hw, VIRTIO_PCI_STATUS_ACKNOWLEDGE |
					    VIRTIO_PCI_STATUS_DRIVER |
					    VIRTIO_PCI_STATUS_FEATURES_OK |
					    VIRTIO_PCI_STATUS_DRIVER_OK);
	if (rc) {
		if (priv->irq_registered) {
			free_irq(priv->hw->irq_vector, dev);
			priv->irq_registered = 0;
		}
		vnet_release_rx(priv);
		return rc;
	}
	priv->running = 1;
	dev->flags |= IFF_UP | IFF_RUNNING;
	netif_wake_queue(dev);
	return 0;
}

/* ndo_stop: quiesce, then release. Order matters: running=0
 * first (poll becomes a no-op), then queue_disable (spec:
 * queue_enable=0 resets the queue, so the device stops touching
 * rings/bounce - that quiescence is what makes freeing the
 * in-flight TX skb below safe, no drain wait needed), then
 * free_irq, then flush_work (no deferred poll may still be
 * inside the driver while state is torn down; sleeping op,
 * process context only - stop qualifies). Safe to call when not
 * running (remove path): every step degrades to a no-op. */
static int vnet_stop(struct net_device *dev)
{
	struct virtio_net_priv *priv;
	unsigned long flags;
	struct sk_buff *tx_done;
	int first_err;
	int rc;

	if (!dev)
		return -EINVAL;
	priv = vnet_priv_of(dev);
	priv->running = 0;
	dev->flags &= ~IFF_RUNNING;
	netif_stop_queue(dev);

	first_err = 0;
	if (priv->hw) {
		rc = vnet_hw_queue_disable(priv->hw, VNET_QUEUE_RX);
		if (rc && !first_err)
			first_err = rc;
		rc = vnet_hw_queue_disable(priv->hw, VNET_QUEUE_TX);
		if (rc && !first_err)
			first_err = rc;
	}

	if (priv->irq_registered && priv->hw) {
		free_irq(priv->hw->irq_vector, dev);
		priv->irq_registered = 0;
	}
	flush_work(&priv->poll_work);

	/* The deferred poll (if any) has run to completion above and
	 * may already have reaped the TX chain; whatever remains is
	 * safe to consume now that the queues are reset. */
	tx_done = (struct sk_buff *)0;
	flags = spin_lock_irqsave(&priv->lock);
	if (priv->tx_busy) {
		tx_done = priv->tx_skb;
		priv->tx_skb = (struct sk_buff *)0;
		priv->tx_busy = 0;
	}
	spin_unlock_irqrestore(&priv->lock, flags);
	if (tx_done)
		consume_skb(tx_done);

	vnet_release_rx(priv);

	if (priv->hw) {
		rc = vnet_hw_set_status(priv->hw,
					VIRTIO_PCI_STATUS_ACKNOWLEDGE |
					VIRTIO_PCI_STATUS_DRIVER |
					VIRTIO_PCI_STATUS_FEATURES_OK);
		if (rc && !first_err)
			first_err = rc;
	}
	return first_err;
}

/* ndo_start_xmit. Ownership: NETDEV_TX_OK consumes the skb (the
 * in-flight chain owns it until poll completes it); NETDEV_TX_BUSY
 * leaves it with the caller and is always preceded by
 * netif_stop_queue() - poll's TX-completion path performs the
 * matching netif_wake_queue(). Single-flight: one chain may be
 * outstanding (the in-tree Rust driver has the same shape with
 * its single TX buffer); a pool is TODO(transport) multiqueue work.
 * No checksum/GSO offload is negotiated, so the header
 * descriptor is all-zero and the packet is sent verbatim. */
static int vnet_start_xmit(struct sk_buff *skb, struct net_device *dev)
{
	struct virtio_net_priv *priv;
	unsigned long flags;
	unsigned int max_frame;
	int rc;

	if (!skb || !dev)
		return NETDEV_TX_BUSY;
	priv = vnet_priv_of(dev);

	flags = spin_lock_irqsave(&priv->lock);
	if (!priv->running || !priv->hw) {
		priv->tx_dropped++;
		spin_unlock_irqrestore(&priv->lock, flags);
		consume_skb(skb);
		return NETDEV_TX_OK;
	}
	spin_unlock_irqrestore(&priv->lock, flags);

	if (netif_queue_stopped(dev))
		return NETDEV_TX_BUSY;

	max_frame = dev->mtu + VNET_ETH_HDR_LEN;
	if (skb->len > max_frame || skb->len > VNET_RX_BUF_SIZE - VNET_HDR_SIZE) {
		flags = spin_lock_irqsave(&priv->lock);
		priv->tx_errors++;
		spin_unlock_irqrestore(&priv->lock, flags);
		consume_skb(skb);
		return NETDEV_TX_OK;
	}

	flags = spin_lock_irqsave(&priv->lock);
	if (priv->tx_busy) {
		spin_unlock_irqrestore(&priv->lock, flags);
		netif_stop_queue(dev);
		return NETDEV_TX_BUSY;
	}
	vnet_zero_bytes(priv->tx_hdr, VNET_HDR_SIZE);
	priv->tx_chain[0].addr = (u64)(unsigned long)priv->tx_hdr;
	priv->tx_chain[0].len = VNET_HDR_SIZE;
	priv->tx_chain[0].flags = VIRTQ_DESC_F_NEXT;
	priv->tx_chain[0].next = 1;
	priv->tx_chain[1].addr = (u64)(unsigned long)skb->data;
	priv->tx_chain[1].len = skb->len;
	priv->tx_chain[1].flags = 0;
	priv->tx_chain[1].next = 0;
	/* Non-sleeping bounce-copy submission under the lock (the
	 * shim copies header+payload into its coherent TX bounce
	 * and posts one descriptor; it must never allocate or
	 * sleep). Failure keeps the skb with the caller: stop the
	 * queue and report BUSY. */
	rc = vnet_hw_submit_tx(priv->hw, priv->tx_chain, 2);
	if (rc) {
		spin_unlock_irqrestore(&priv->lock, flags);
		netif_stop_queue(dev);
		return NETDEV_TX_BUSY;
	}
	priv->tx_busy = 1;
	priv->tx_skb = skb;
	priv->tx_packets++;
	priv->tx_bytes += skb->len;
	spin_unlock_irqrestore(&priv->lock, flags);
	return NETDEV_TX_OK;
}

/* ndo_get_stats64: snapshot the driver counters. */
static void vnet_get_stats64(struct net_device *dev,
			     struct rtnl_link_stats64 *storage)
{
	struct virtio_net_priv *priv;
	unsigned long flags;

	if (!dev || !storage)
		return;
	priv = vnet_priv_of(dev);
	storage->rx_packets = 0;
	storage->tx_packets = 0;
	storage->rx_bytes = 0;
	storage->tx_bytes = 0;
	storage->rx_errors = 0;
	storage->tx_errors = 0;
	storage->rx_dropped = 0;
	storage->tx_dropped = 0;
	storage->multicast = 0;
	storage->collisions = 0;

	flags = spin_lock_irqsave(&priv->lock);
	storage->rx_packets = priv->rx_packets;
	storage->tx_packets = priv->tx_packets;
	storage->rx_bytes = priv->rx_bytes;
	storage->tx_bytes = priv->tx_bytes;
	storage->rx_errors = priv->rx_errors;
	storage->tx_errors = priv->tx_errors;
	storage->rx_dropped = priv->rx_dropped;
	storage->tx_dropped = priv->tx_dropped;
	storage->multicast = priv->multicast;
	storage->collisions = priv->collisions;
	spin_unlock_irqrestore(&priv->lock, flags);
}

static const struct net_device_ops vnet_netdev_ops = {
	vnet_open,
	vnet_stop,
	vnet_start_xmit,
	vnet_get_stats64
};

/* PCI probe: allocate the net_device, negotiate features, read
 * MAC/MTU from device config, set up both queues, register.
 * Registration is identity-only on today's kernel side (see
 * netdevice.h); the ops dispatch lands with the parent work
 * listed in the README oracle section. */
int virtio_net_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
	struct virtio_net_priv *priv;
	struct net_device *dev;
	unsigned int i;
	unsigned int all_zero;
	u16 mtu16;
	int rc;

	if (!pdev || !id)
		return -EINVAL;
	/* Transitional (legacy-transport) devices are matched by
	 * the table so the refusal is explicit, not accidental:
	 * this driver speaks modern transport only. */
	if (id->device == VIRTIO_PCI_DEVICE_ID_NET_LEGACY)
		return -EOPNOTSUPP;	/* TODO(transport): legacy transport */
	if (pdev->vendor != VIRTIO_PCI_VENDOR_ID ||
	    pdev->device != VIRTIO_PCI_DEVICE_ID_NET_MODERN)
		return -ENODEV;

	dev = alloc_etherdev(sizeof(struct virtio_net_priv));
	if (!dev)
		return -ENOMEM;
	priv = vnet_priv_of(dev);
	/* alloc_etherdev zeroes the block (kernel-side contract);
	 * the fields below are nevertheless initialised explicitly
	 * so the driver does not depend on more than that. */
	priv->dev = dev;
	priv->hw = (struct vnet_hw *)0;
	priv->running = 0;
	priv->tx_busy = 0;
	priv->irq_registered = 0;
	priv->link_up = 0;
	priv->features_offered = 0;
	priv->features_accepted = 0;
	priv->rx_queue_size = 0;
	priv->tx_queue_size = 0;
	priv->tx_skb = (struct sk_buff *)0;
	for (i = 0; i < VNET_RX_BUFS; i++)
		priv->rx_slots[i].skb = (struct sk_buff *)0;
	priv->rx_packets = 0;
	priv->tx_packets = 0;
	priv->rx_bytes = 0;
	priv->tx_bytes = 0;
	priv->rx_errors = 0;
	priv->tx_errors = 0;
	priv->rx_dropped = 0;
	priv->tx_dropped = 0;
	priv->multicast = 0;
	priv->collisions = 0;
	spin_lock_init(&priv->lock);
	INIT_WORK(&priv->poll_work, vnet_poll_work_fn);

	dev->netdev_ops = &vnet_netdev_ops;
	dev->mtu = VNET_DEFAULT_MTU;
	dev->flags = 0;
	netif_wake_queue(dev);
	/* dev->irq is set from the transport vector after attach
	 * (0 = poll-only for now; see open). */

	rc = vnet_hw_attach(pdev, dev, &priv->hw);
	if (rc)
		goto err_free_dev;
	dev->irq = priv->hw->irq_vector;
	rc = vnet_map_add(pdev, dev);
	if (rc)
		goto err_free_hw;
	rc = vnet_negotiate_features(priv);
	if (rc)
		goto err_free_hw;

	if (priv->features_accepted & (u64)(1U << VIRTIO_NET_F_MAC)) {
		rc = vnet_hw_read_mac(priv->hw, dev->dev_addr);
		if (rc)
			goto err_free_hw;
		all_zero = 1;
		for (i = 0; i < ETH_ALEN; i++) {
			if (dev->dev_addr[i])
				all_zero = 0;
		}
		if (all_zero) {
			printk(KERN_ERR "virtio_net: zero MAC in config\n");
			rc = -ENODEV;
			goto err_free_hw;
		}
	}
	if (priv->features_accepted & (u64)(1U << VIRTIO_NET_F_MTU)) {
		rc = vnet_hw_read_mtu(priv->hw, &mtu16);
		if (rc)
			goto err_free_hw;
		if (mtu16)
			dev->mtu = mtu16;
	}
	if (priv->features_accepted & (u64)(1U << VIRTIO_NET_F_STATUS)) {
		rc = vnet_hw_read_link_status(priv->hw, &priv->link_up);
		if (rc)
			goto err_free_hw;
		if (!priv->link_up)
			printk(KERN_WARNING
			       "virtio_net: link reported down\n");
		/* TODO(transport): netif_carrier_on/off do not exist
		 * in netdevice.h yet; until they do, link state is
		 * recorded + logged here, not signalled to the core. */
	}

	rc = vnet_hw_queue_setup(priv->hw, VNET_QUEUE_RX, &priv->rx_queue_size);
	if (rc)
		goto err_free_hw;
	rc = vnet_hw_queue_setup(priv->hw, VNET_QUEUE_TX, &priv->tx_queue_size);
	if (rc)
		goto err_free_hw;
	rc = vnet_hw_queue_enable(priv->hw, VNET_QUEUE_RX);
	if (rc)
		goto err_free_hw;
	rc = vnet_hw_queue_enable(priv->hw, VNET_QUEUE_TX);
	if (rc)
		goto err_free_hw;

	rc = register_netdev(dev);
	if (rc)
		goto err_free_hw;
	return 0;

err_free_hw:
	vnet_map_remove(pdev);
	vnet_hw_free(priv->hw);
	priv->hw = (struct vnet_hw *)0;
err_free_dev:
	free_netdev(dev);
	return rc;
}

/*
 * Poll body: budget-bounded RX harvesting (bounce copy-out into
 * the slot's skb, header strip, per-frame refill) plus
 * single-flight TX completion reaping with the
 * netif_wake_queue() pair. Returns frames processed; returning
 * less than `budget` signals "drained". Scheduling today is the
 * system_wq work item the hard-IRQ handler queues
 * (vnet_poll_work_fn); when NAPI lands this becomes the ndo_poll
 * body unchanged. RX delivery to the stack is still stubbed:
 * there is no netif_receive_skb equivalent on the KPI surface,
 * so completed frames are counted as dropped and freed
 * (rx_packets stays 0 until the handoff exists).
 * TODO(transport): netif_receive_* in netdevice.h + kernel-side
 * dispatch to smoltcp (parent/mirror lane).
 */
int virtio_net_poll(struct net_device *dev, int budget)
{
	struct virtio_net_priv *priv;
	struct sk_buff *skb;
	struct sk_buff *tx_done;
	unsigned long flags;
	unsigned int frame_len;
	u32 id;
	u32 len;
	int work;
	int rc;

	if (!dev || budget <= 0)
		return 0;
	priv = vnet_priv_of(dev);
	if (!priv->hw || !priv->running)
		return 0;

	/* Reap the single in-flight TX chain, if any. */
	rc = vnet_hw_poll_tx(priv->hw, &id, &len);
	if (rc == 0) {
		tx_done = (struct sk_buff *)0;
		flags = spin_lock_irqsave(&priv->lock);
		if (priv->tx_busy) {
			tx_done = priv->tx_skb;
			priv->tx_skb = (struct sk_buff *)0;
			priv->tx_busy = 0;
		}
		spin_unlock_irqrestore(&priv->lock, flags);
		if (tx_done)
			consume_skb(tx_done);
		netif_wake_queue(dev);
	}

	work = 0;
	while (work < budget) {
		rc = vnet_hw_poll_rx(priv->hw, &id, &len);
		if (rc)
			break;	/* drained (-EAGAIN) */
		work++;

		if (id >= VNET_RX_BUFS) {
			flags = spin_lock_irqsave(&priv->lock);
			priv->rx_errors++;
			spin_unlock_irqrestore(&priv->lock, flags);
			continue;
		}
		flags = spin_lock_irqsave(&priv->lock);
		skb = priv->rx_slots[id].skb;
		priv->rx_slots[id].skb = (struct sk_buff *)0;
		spin_unlock_irqrestore(&priv->lock, flags);
		if (!skb) {
			flags = spin_lock_irqsave(&priv->lock);
			priv->rx_errors++;
			spin_unlock_irqrestore(&priv->lock, flags);
			continue;
		}

		if (len < VNET_HDR_SIZE || len > VNET_RX_BUF_SIZE ||
		    vnet_hw_copy_rx(priv->hw, id, skb->data, len) != 0 ||
		    !skb_pull(skb, VNET_HDR_SIZE)) {
			flags = spin_lock_irqsave(&priv->lock);
			priv->rx_errors++;
			spin_unlock_irqrestore(&priv->lock, flags);
			kfree_skb(skb);
			(void)vnet_refill_one(priv, id, GFP_ATOMIC);
			continue;
		}
		frame_len = len - VNET_HDR_SIZE;
		skb_trim(skb, frame_len);

		/* Hand the frame to the kernel stack. The
		 * implementation always consumes the skb (copies
		 * the frame out and frees it), so no kfree here. */
		if (netif_receive_skb(dev, skb) != 0) {
			flags = spin_lock_irqsave(&priv->lock);
			priv->rx_dropped++;
			spin_unlock_irqrestore(&priv->lock, flags);
		}
		(void)vnet_refill_one(priv, id, GFP_ATOMIC);
	}
	return work;
}

/* Deferred poll work handler (system_wq worker thread, process
 * context): run one budget-bounded poll, requeueing while the
 * budget was fully consumed. */
static void vnet_poll_work_fn(struct work_struct *work)
{
	struct virtio_net_priv *priv;
	int done;

	priv = container_of(work, struct virtio_net_priv, poll_work);
	done = virtio_net_poll(priv->dev, VNET_POLL_BUDGET);
	if (done >= VNET_POLL_BUDGET)
		(void)schedule_work(&priv->poll_work);
}

/* Hard-IRQ handler. Cookie convention (registered in open):
 * dev_id is the net_device pointer. Runs in interrupt context
 * (IF masked, no sleeping, atomic allocs only): acknowledge via
 * the ISR read, then queue the deferred poll work - all real
 * harvesting happens on the worker thread. A device with no
 * pending queue work, or a stopped device raced by a snapshot
 * dispatch after free_irq, answers IRQ_NONE.
 * TODO(transport): NAPI scheduling replaces the work item when
 * the KPI surface grows a NAPI type. */
irqreturn_t virtio_net_hardirq(int irq, void *dev_id)
{
	struct net_device *dev;
	struct virtio_net_priv *priv;

	(void)irq;
	dev = (struct net_device *)dev_id;
	if (!dev)
		return IRQ_NONE;
	priv = vnet_priv_of(dev);
	if (!priv->hw || !priv->running)
		return IRQ_NONE;
	if (vnet_hw_irq_ready(priv->hw) != 0)
		return IRQ_NONE;
	(void)schedule_work(&priv->poll_work);
	return IRQ_HANDLED;
}

/* PCI remove: stop, unregister, free (in that order; free order
 * is contractual in netdevice.h). The net_device lookup goes
 * through the driver's pdev map (shim section; TODO(transport):
 * pci drvdata helpers when the KPI PCI surface grows them).
 * stop() is safe when not running and handles free_irq +
 * flush_work + queue quiesce, so remove calls it unconditionally
 * before hw teardown. */
void virtio_net_remove(struct pci_dev *pdev)
{
	struct virtio_net_priv *priv;
	struct net_device *dev;

	if (!pdev)
		return;
	dev = vnet_hw_netdev_of(pdev);
	if (!dev)
		return;	/* never probed by this driver */
	priv = vnet_priv_of(dev);
	vnet_map_remove(pdev);
	(void)vnet_stop(dev);
	unregister_netdev(dev);
	vnet_hw_free(priv->hw);
	priv->hw = (struct vnet_hw *)0;
	free_netdev(dev);
}

static const struct pci_device_id vnet_id_table[] = {
	{ VIRTIO_PCI_VENDOR_ID, VIRTIO_PCI_DEVICE_ID_NET_MODERN,
	  PCI_ANY_ID, PCI_ANY_ID, PCI_ANY_ID, 0 },
	{ VIRTIO_PCI_VENDOR_ID, VIRTIO_PCI_DEVICE_ID_NET_LEGACY,
	  PCI_ANY_ID, PCI_ANY_ID, PCI_ANY_ID, 0 },
	{ 0, 0, 0, 0, 0, 0 }
};

static struct pci_driver vnet_pci_driver = {
	"virtio_net",
	vnet_id_table,
	virtio_net_probe,
	virtio_net_remove
};

/* Driver entry point: register the PCI driver record (probe
 * assigns the net_device_ops). Returns the registration status
 * verbatim; pci_register_driver is declared-only until the
 * kernel-side PCI core lands, so linking fails loudly until
 * then rather than the device silently never probing. */
int virtio_net_driver_init(void)
{
	return pci_register_driver(&vnet_pci_driver);
}

void virtio_net_driver_exit(void)
{
	pci_unregister_driver(&vnet_pci_driver);
}

MODULE_LICENSE("GPL");
MODULE_AUTHOR("DragOS LinuxKPI oracle");
