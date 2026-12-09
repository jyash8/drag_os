/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Virtio-over-PCI constants and structures written from the PUBLIC
 * virtio specification (version 1.2): the PCI transport chapter
 * (common configuration structure, notification structure, ISR
 * status, device-specific configuration, capability types, device
 * status field), the split-virtqueue chapter (descriptor table,
 * available ring, used ring), and the network-device chapter
 * (feature bits, device configuration layout). Section names are
 * cited in the comments below; no specification text is reproduced.
 * Constant values and field offsets are specification facts.
 * Cross-checked against the in-tree Rust driver's register offsets
 * (crates/kernel/src/drivers/virtio/mod.rs), which is behaviour,
 * not text, provenance.
 *
 * Scope: only what the virtio-net oracle driver uses. Modern
 * transport only (VIRTIO_F_VERSION_1 negotiated); the legacy
 * queue-programming registers are deliberately absent because the
 * driver refuses transitional devices at probe (see virtio_net.c)
 * rather than half-implementing them.
 *
 * MMIO access: the KPI headers declare no BAR-mapping primitive
 * yet (linux/pci.h is an identity skeleton carrying only
 * vendor/device/class), so this header defines volatile accessors
 * over a CPU base pointer plus the two parent-required kernel-side
 * definitions below. The accessors assume the aligned offsets the
 * specification assigns to every field touched here, and native
 * little-endian == virtio little-endian on x86_64 (the KPI endian
 * surface does not exist yet; see TRANSPORT.md).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_VIRTIO_H_
#define _DRAGOS_LINUXKPI_LINUX_VIRTIO_H_

#include <linux/pci.h>
#include <linux/types.h>

/* PCI identity (virtio spec, PCI transport: device discovery).
 * Vendor 0x1af4; modern network device is in the 0x1040 range,
 * transitional (legacy-transport capable) network is 0x1000. */
#define VIRTIO_PCI_VENDOR_ID		0x1af4U
#define VIRTIO_PCI_DEVICE_ID_NET_MODERN	0x1041U
#define VIRTIO_PCI_DEVICE_ID_NET_LEGACY	0x1000U

/* Vendor-capability structure types (virtio spec, PCI transport:
 * PCI capabilities). A capability's cfg_type selects which window
 * of the BAR it describes. Only the four types this driver maps
 * are defined; PCI_CFG/SHM regions are not used. */
#define VIRTIO_PCI_CAP_COMMON_CFG	1	/* common configuration */
#define VIRTIO_PCI_CAP_NOTIFY_CFG	2	/* notification (doorbell) */
#define VIRTIO_PCI_CAP_ISR_CFG	3	/* interrupt status */
#define VIRTIO_PCI_CAP_DEVICE_CFG	4	/* device-specific config */

/* Device status field bits (virtio spec: device status, modern
 * transport common configuration). The driver sets
 * ACKNOWLEDGE -> DRIVER -> FEATURES_OK -> DRIVER_OK in that order
 * and checks FEATURES_OK read-back plus FAILED after negotiation. */
#define VIRTIO_PCI_STATUS_ACKNOWLEDGE	0x01U
#define VIRTIO_PCI_STATUS_DRIVER		0x02U
#define VIRTIO_PCI_STATUS_DRIVER_OK	0x04U
#define VIRTIO_PCI_STATUS_FEATURES_OK	0x08U
#define VIRTIO_PCI_STATUS_FAILED		0x80U

/* Feature bits (virtio spec: feature-bits introduction for
 * VIRTIO_F_VERSION_1; network device chapter, feature bits, for
 * the rest). Negotiation in this driver: VERSION_1 (transport,
 * required - its absence means legacy-only), MAC and MTU (read
 * from device config), STATUS (link state read at probe). CTRL_VQ
 * is defined for completeness of the public numbering but is NOT
 * negotiated: it would require the third (control) virtqueue,
 * which this two-queue driver does not implement. The SPEED bit
 * is intentionally not defined here - this driver does not
 * negotiate it, and the value is not guessed (see TRANSPORT.md). */
#define VIRTIO_F_VERSION_1		32U	/* transport feature */
#define VIRTIO_NET_F_MTU		3U	/* device config carries MTU */
#define VIRTIO_NET_F_MAC			5U	/* device config carries MAC */
#define VIRTIO_NET_F_STATUS		16U	/* device config carries link status */
#define VIRTIO_NET_F_CTRL_VQ		17U	/* control virtqueue (unused here) */

/* Split-virtqueue descriptor flags (virtio spec, split virtqueue:
 * descriptor table). INDIRECT is defined by the spec but unused by
 * this driver (chains are always direct). */
#define VIRTQ_DESC_F_NEXT	0x01U
#define VIRTQ_DESC_F_WRITE	0x02U
#define VIRTQ_DESC_F_INDIRECT	0x04U

/* Ring flags (virtio spec, split virtqueue: available ring / used
 * ring). Zero (neither set) means "interrupts enabled" on the
 * available side and "notifications enabled" on the used side,
 * which is what this driver programs (zero-filled rings). */
#define VRING_AVAIL_F_NO_INTERRUPT	0x0001U
#define VRING_USED_F_NO_NOTIFY		0x0001U

/* ISR-status byte bits (virtio spec, PCI transport: ISR status).
 * Reading the ISR register acknowledges the interrupt. */
#define VIRTIO_PCI_ISR_QUEUE	0x01U	/* a virtqueue interrupt is pending */
#define VIRTIO_PCI_ISR_CONFIG	0x02U	/* device configuration changed */

/* Device-configuration link-status bits (virtio spec, network
 * device: device configuration layout, status field; valid only
 * when VIRTIO_NET_F_STATUS is negotiated). */
#define VIRTIO_NET_CONFIG_STATUS_LINK_UP	0x0001U
#define VIRTIO_NET_CONFIG_STATUS_AUTO_NEG	0x0002U

/*
 * Common configuration structure (virtio spec, PCI transport:
 * common configuration structure). Field-for-field at the
 * specification offsets; multi-byte fields are little-endian.
 * Accessed through the virtio_cfg_read/write accessors below by
 * offsetof, never by dereferencing this struct layout directly
 * over MMIO (the struct exists to pin the offsets).
 */
struct virtio_pci_common_cfg {
	u32 device_feature_select;	/* 0: word selector for device_feature */
	u32 device_feature;		/* 4: offered features (selected word) */
	u32 driver_feature_select;	/* 8: word selector for driver_feature */
	u32 driver_feature;		/* 12: accepted features (selected word) */
	u16 msix_config;		/* 16: MSI-X vector for config interrupts */
	u16 num_queues;			/* 18: total virtqueues */
	u8 device_status;		/* 20: VIRTIO_PCI_STATUS_* bits */
	u8 config_generation;		/* 21: config-change generation counter */
	u16 queue_select;		/* 22: queue index the following fields address */
	u16 queue_size;			/* 24: max entries of the selected queue (read) */
	u16 queue_msix_vector;		/* 26: MSI-X vector for the selected queue */
	u16 queue_enable;		/* 28: 1 enables (and resets) the selected queue */
	u16 queue_notify_off;		/* 30: notify-register offset within the notify window */
	u64 queue_desc;			/* 32: guest-physical address, descriptor table */
	u64 queue_driver;		/* 40: guest-physical address, available ring */
	u64 queue_device;		/* 48: guest-physical address, used ring */
};

/*
 * Network-device configuration layout (virtio spec, network
 * device: device configuration layout). `speed`/`segments` exist
 * only under their respective features, which this driver does not
 * negotiate; the fields are listed so the offsets are pinned, not
 * read. The driver reads mac, status, and mtu only.
 */
struct virtio_net_config {
	u8 mac[6];			/* 0: permanent MAC (VIRTIO_NET_F_MAC) */
	u16 status;			/* 6: link status bits (VIRTIO_NET_F_STATUS) */
	u16 max_virtqueue_pairs;	/* 8: max queue pairs (multiqueue only) */
	u16 mtu;			/* 10: MTU in bytes (VIRTIO_NET_F_MTU) */
	u32 speed;			/* 12: speed in Mbit/s (not negotiated here) */
	u32 segments;			/* 16: max segments (not negotiated here) */
};

/*
 * Split-virtqueue ring layouts (virtio spec, split virtqueue:
 * descriptor table / available ring / used ring). The ring
 * structs are prefix layouts: `ring` is followed by `queue_size`
 * entries, and the allocation sizes are
 *   descriptor table: queue_size * sizeof(struct virtio_vring_desc)
 *   available ring:   offsetof(ring) + queue_size * sizeof(u16)
 *   used ring:        offsetof(ring) + queue_size * sizeof(elem)
 * Descriptor `addr` fields hold guest-physical (DMA) addresses,
 * never CPU pointers.
 */
struct virtio_vring_desc {
	u64 addr;	/* physical address of the buffer */
	u32 len;	/* buffer length in bytes */
	u16 flags;	/* VIRTQ_DESC_F_* */
	u16 next;	/* next descriptor index, valid with F_NEXT */
};

struct virtio_vring_avail {
	u16 flags;	/* VRING_AVAIL_F_* */
	u16 idx;	/* next entry to fill in ring[] (wraps at 2^16) */
	u16 ring[1];	/* queue_size descriptor heads */
};

struct virtio_vring_used_elem {
	u32 id;		/* descriptor head that completed */
	u32 len;	/* bytes written by the device */
};

struct virtio_vring_used {
	u16 flags;	/* VRING_USED_F_* */
	u16 idx;	/* next entry to fill in ring[] (wraps at 2^16) */
	struct virtio_vring_used_elem ring[1];	/* queue_size completions */
};

/*
 * MMIO accessors over a capability-window CPU base (see the
 * header comment for the aligned-offset / little-endian
 * preconditions). `off` is a specification offset such as
 * offsetof(struct virtio_pci_common_cfg, queue_select). Reads are
 * single volatile loads; writes are single volatile stores, so a
 * doorbell/queue register is never split into partial accesses.
 */
static __inline__ u8 virtio_cfg_read8(const volatile unsigned char *base,
				      unsigned int off)
{
	return *(const volatile u8 *)(base + off);
}

static __inline__ u16 virtio_cfg_read16(const volatile unsigned char *base,
					unsigned int off)
{
	return *(const volatile u16 *)(base + off);
}

static __inline__ u32 virtio_cfg_read32(const volatile unsigned char *base,
					unsigned int off)
{
	return *(const volatile u32 *)(base + off);
}

static __inline__ void virtio_cfg_write8(volatile unsigned char *base,
					 unsigned int off, u8 value)
{
	*(volatile u8 *)(base + off) = value;
}

static __inline__ void virtio_cfg_write16(volatile unsigned char *base,
					  unsigned int off, u16 value)
{
	*(volatile u16 *)(base + off) = value;
}

static __inline__ void virtio_cfg_write32(volatile unsigned char *base,
					  unsigned int off, u32 value)
{
	*(volatile u32 *)(base + off) = value;
}

/*
 * Parent-required kernel-side definitions (TODO(transport)):
 * these two are DECLARED here and DEFINED by the parent's
 * transport lane - calling them before that lands fails at link
 * time, loudly, by the KPI declared-only convention.
 *
 * kpi_virtio_capability_base: walk the PCI capability list of
 * `pdev` (vendor capability 0x09), find the entry whose cfg_type
 * equals `cap_type` (VIRTIO_PCI_CAP_*), map its BAR window, and
 * return the CPU base of the window, or NULL when absent. When
 * `offset_multiplier_out` is non-NULL and cap_type is
 * VIRTIO_PCI_CAP_NOTIFY_CFG, store the capability's
 * notify_off_multiplier there (the kernel side applies its own
 * fallback when the capability is shorter than the field; the
 * driver additionally treats a returned 0 as 4). The kernel-side
 * primitives exist (arch PCI BAR mapping + capability walk in
 * crates/kernel/src/arch/x86_64/pci.rs and the find_cap walk in
 * drivers/virtio/mod.rs) but linux/pci.h's pci_dev skeleton
 * carries no bus/dev/fn or BAR state for them to key on - growing
 * it is parent/mirror-lane integration (TRANSPORT.md).
 *
 * kpi_virtio_irq_vector: return the IDT vector already routed to
 * `pdev` (MSI-X programmed by the parent transport, or the
 * IOAPIC-routed line), or 0 when no vector is routable yet. The
 * driver passes the value to request_irq unchanged (irq number ==
 * IDT vector in this milestone; see linuxkpi/irq.rs) and skips
 * registration entirely when it is 0 (poll-only mode).
 */
volatile unsigned char *kpi_virtio_capability_base(
	struct pci_dev *pdev, unsigned int cap_type,
	unsigned int *offset_multiplier_out);
unsigned int kpi_virtio_irq_vector(struct pci_dev *pdev);

#endif /* _DRAGOS_LINUXKPI_LINUX_VIRTIO_H_ */
