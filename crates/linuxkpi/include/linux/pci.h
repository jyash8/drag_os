/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * PCI driver-model declarations written from the public Linux kernel
 * API surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: struct pci_dev below carries just the identity
 * fields a foundation-stage probe match needs. It is NOT
 * layout-compatible with Linux's struct pci_dev and is unpinned;
 * fields grow (and are then pinned with static asserts) as the
 * kernel-side PCI registration lands. BAR accessors, drvdata helpers
 * and enable/disable entry points are deliberately not declared yet
 * rather than declared with guessed semantics.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_PCI_H_
#define _DRAGOS_LINUXKPI_LINUX_PCI_H_

#include <linux/types.h>

/* Wildcard matching any vendor/device id in a pci_device_id table. */
#define PCI_ANY_ID (~0U)

struct pci_dev {
	unsigned short vendor;
	unsigned short device;
	unsigned int class_code;
	/* Bus/device/function packed as (bus << 16) | (device << 8) |
	 * function. Filled by the PCI registration core at probe time;
	 * the capability walk in the virtio transport keys on it. */
	unsigned int bdf;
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
};

/* Register a PCI driver with the kernel's PCI core. Returns 0 on
 * success or a negative errno. */
int pci_register_driver(struct pci_driver *driver);

void pci_unregister_driver(struct pci_driver *driver);

#endif /* _DRAGOS_LINUXKPI_LINUX_PCI_H_ */
