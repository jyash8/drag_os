/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * PCI driver-model declarations written from the public Linux kernel
 * API surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: struct pci_dev below carries the identity fields a
 * foundation-stage probe match needs plus the device-model fields a
 * Linux driver reaches through `&pdev->dev` (the embedded struct
 * device, the interrupt vector, revision and subsystem ids). It is
 * NOT layout-compatible with Linux's struct pci_dev (which is far
 * larger) and is unpinned against upstream; the Rust mirror asserts
 * this header's layout (crates/kernel/src/linuxkpi/pci.rs). Driver-
 * data helpers are provided out-of-band (a kernel side table keyed
 * by the pci_dev pointer, see crates/kernel/src/linuxkpi/pci.rs)
 * and BAR resource queries decode the packed bdf on demand.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_PCI_H_
#define _DRAGOS_LINUXKPI_LINUX_PCI_H_

#include <linux/types.h>
#include <linux/err.h>
#include <linux/device.h>
#include <linux/kernel.h>

/* Wildcard matching any vendor/device id in a pci_device_id table. */
#define PCI_ANY_ID (~0U)

/* Resource flags subset returned by pci_resource_flags(). */
#define IORESOURCE_IO		0x00000100UL
#define IORESOURCE_MEM		0x00000200UL

struct pci_dev {
	unsigned short vendor;
	unsigned short device;
	unsigned int class_code;
	/* Bus/device/function packed as (bus << 16) | (device << 8) |
	 * function. Filled by the PCI registration core at probe time;
	 * the capability walk in the virtio transport keys on it. */
	unsigned int bdf;
	/* Appended device-model fields (existing offsets unchanged).
	 * `dev` is embedded exactly as in Linux, because every driver
	 * passes `&pdev->dev` where a `struct device *` is expected
	 * (DMA helpers, dev_* printk, SET_NETDEV_DEV) - a pointer field
	 * would make `&pdev->dev` a `struct device **`. */
	struct device dev;
	/* Legacy INTx line as a KPI IDT vector (the number
	 * request_irq() receives; NOT the raw GSI - see
	 * linuxkpi/irq.rs). Filled by the PCI probe dispatcher from the
	 * reserved KPI vector pool. */
	unsigned int irq;
	/* Identity fields e1000 reads at probe: revision is the low
	 * byte of the class word (config 0x08), the subsystem ids are
	 * config 0x2C. Read from config space by the dispatcher. */
	u8 revision;
	unsigned short subsystem_vendor;
	unsigned short subsystem_device;
};

/* One match-table entry: a driver probes when every field matches
 * the device (PCI_ANY_ID matches any value). */
struct pci_device_id {
	unsigned int vendor;
	unsigned int device;
	unsigned int subvendor;
	unsigned int subclass;
	unsigned int class;
	unsigned long driver_data;
};

/* Driver registration record (provisional subset of fields). */
struct pci_driver {
	const char *name;
	const struct pci_device_id *id_table;
	int (*probe)(struct pci_dev *pdev, const struct pci_device_id *id);
	void (*remove)(struct pci_dev *pdev);
	/* Appended driver-model fields (existing offsets unchanged).
	 * `driver.pm` carries the suspend/resume table; `shutdown` and
	 * `err_handler` are the AER/PM callbacks e1000 installs. */
	struct device_driver driver;
	void (*shutdown)(struct pci_dev *dev);
	const struct pci_error_handlers *err_handler;
};

/* PCI power states (public Linux values). */
#define PCI_D0		0
#define PCI_D1		1
#define PCI_D2		2
#define PCI_D3hot	3
#define PCI_D3cold	4

/* PCI error-recovery types (public Linux shapes). */
typedef enum {
	pci_channel_io_normal = 1,
	pci_channel_io_frozen = 2,
	pci_channel_io_perm_failure = 3,
} pci_channel_state_t;

typedef enum {
	PCI_ERS_RESULT_NONE,
	PCI_ERS_RESULT_CAN_RECOVER,
	PCI_ERS_RESULT_DISCONNECT,
	PCI_ERS_RESULT_RECOVERED,
	PCI_ERS_RESULT_NEED_RESET,
	PCI_ERS_RESULT_NO_AER_DRIVER,
} pci_ers_result_t;

/* Driver-side error-recovery callbacks (pci_driver.err_handler). */
struct pci_error_handlers {
	pci_ers_result_t (*error_detected)(struct pci_dev *dev,
					   pci_channel_state_t error);
	pci_ers_result_t (*mmio_enabled)(struct pci_dev *dev);
	pci_ers_result_t (*slot_reset)(struct pci_dev *dev);
	void (*resume)(struct pci_dev *dev);
};

/* Register a PCI driver with the kernel's PCI core. Returns 0 on
 * success or a negative errno. */
int pci_register_driver(struct pci_driver *driver);

void pci_unregister_driver(struct pci_driver *driver);

/* Enable PCI command register IO/MEM decode + bus mastering for
 * `pdev`. Returns 0 on success or a negative errno (-EINVAL for a
 * NULL device, -ENODEV if the BDF is absent). Idempotent. */
int pci_enable_device(struct pci_dev *pdev);

/* Set the bus-master bit in the PCI command register. Panics on a
 * NULL or absent device (void return: no error channel). */
void pci_set_master(struct pci_dev *pdev);

/* Map BAR `bar` (0..5) of `pdev` for CPU access. `maxlen` 0 means
 * the whole BAR; a nonzero `maxlen` larger than the BAR fails.
 * Returns NULL on any failure (NULL/absent device, I/O BAR, bad
 * bar index, oversize maxlen). The mapping is the permanent HHDM
 * mapping (AGENTS.md 16.5) — see the kernel-side contract. */
void *pci_iomap(struct pci_dev *pdev, int bar, unsigned long maxlen);

/* Release a pci_iomap mapping. Under the HHDM model nothing was
 * allocated, so this is a documented no-op for any pointer
 * (including NULL); it exists so probe error paths link and pair. */
void iounmap(void *addr);

/*
 * Driver-private data attached to a device. The storage lives in a
 * kernel side table keyed by the pci_dev pointer (the skeleton struct
 * has no drvdata field, and its layout is pinned); slots are never
 * recycled, so a device pointer must not be reused for a different
 * device after being attached. Panics on a NULL device.
 */
void pci_set_drvdata(struct pci_dev *pdev, void *data);
void *pci_get_drvdata(struct pci_dev *pdev);

/*
 * BAR resource queries, decoded from the packed bdf on demand (same
 * model as pci_iomap). Return 0 for a NULL/absent device, an
 * out-of-range bar, or an unimplemented BAR. pci_resource_flags
 * returns IORESOURCE_MEM for a memory BAR, IORESOURCE_IO for an I/O
 * BAR, 0 when absent.
 */
unsigned long pci_resource_start(struct pci_dev *pdev, int bar);
unsigned long pci_resource_len(struct pci_dev *pdev, int bar);
unsigned long pci_resource_flags(struct pci_dev *pdev, int bar);

/*
 * BAR region claims. The claim is kernel-side bookkeeping (no resource
 * tree): one owner per (device, bar), released only by
 * pci_release_region. The pcim_* forms do NOT auto-release yet (no
 * devres/device model) -- see crates/kernel/src/linuxkpi/pci.rs.
 */
int pci_request_region(struct pci_dev *pdev, int bar, const char *name);
void pci_release_region(struct pci_dev *pdev, int bar);
int pcim_request_region(struct pci_dev *pdev, int bar, const char *name);

/* pcim_enable_device: pci_enable_device without the devres disable
 * half (permanent for the device lifetime in this KPI). */
int pcim_enable_device(struct pci_dev *pdev);

/* pcim_iomap_range: map `length` bytes of BAR `bar` at `offset`
 * (length 0 = rest of the BAR). Returns HHDM_BASE + phys + offset, or
 * an ERR_PTR(-errno) value -- check with IS_ERR/PTR_ERR (err.h).
 * pcim_iomap(pdev, bar, maxlen) == pcim_iomap_range(pdev, bar, 0, maxlen).
 * pcim_iounmap is a documented no-op under HHDM. */
void *pcim_iomap_range(struct pci_dev *pdev, int bar,
		      unsigned long offset, unsigned long length);
void *pcim_iomap(struct pci_dev *pdev, int bar, unsigned long maxlen);
void pcim_iounmap(struct pci_dev *pdev, void *addr);

/*
 * Recover the pci_dev from its embedded device-model object.
 * `dev` must be the `dev` member of a live struct pci_dev (Linux
 * contract; container_of).
 */
static __inline__ struct pci_dev *to_pci_dev(struct device *dev)
{
	return container_of(dev, struct pci_dev, dev);
}

#ifndef PCI_DEVICE
#define PCI_DEVICE(vend, dev) .vendor = (vend), .device = (dev)
#endif
#ifndef to_pci_dev
#define to_pci_dev(d) ((struct pci_dev *)((char *)(d) - offsetof(struct pci_dev, dev)))
#endif
static inline int devm_arch_phys_wc_add(struct device *dev, unsigned long base, unsigned long size) {
    (void)dev; (void)base; (void)size; return 0;
}
#ifndef PCI_D0
#define PCI_D0 0
#define PCI_D3hot 3
#endif
static inline int pci_save_state(struct pci_dev *pdev) { (void)pdev; return 0; }
static inline int pci_restore_state(struct pci_dev *pdev) { (void)pdev; return 0; }
static inline int pci_set_power_state(struct pci_dev *pdev, int state) { (void)pdev; (void)state; return 0; }
#ifndef SIMPLE_DEV_PM_OPS
#define SIMPLE_DEV_PM_OPS(name, suspend, resume) const struct { int (*s)(struct device *); int (*r)(struct device *); } name = { (suspend), (resume) }
#endif
#ifndef DEFINE_DRM_GEM_FOPS
#define DEFINE_DRM_GEM_FOPS(name) static const int name = 0
#endif
static inline void pci_disable_device(struct pci_dev *pdev) { (void)pdev; }
#ifndef pm_sleep_ptr
#define pm_sleep_ptr(ptr) ((const struct dev_pm_ops *)(ptr))
#endif
#endif /* _DRAGOS_LINUXKPI_LINUX_PCI_H_ */
