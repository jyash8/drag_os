/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Device-model declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * SUBSET: `struct device` carries only the state a driver reaches
 * through the KPI today - the bus-assigned name, the parent device,
 * driver-private storage and the wakeup flags. It is NOT
 * layout-compatible with Linux's `struct device` (which embeds
 * kobjects, DMA state, a full dev_pm_info, ...) and is unpinned; fields
 * grow as the kernel-side device model lands.
 *
 * `struct dev_pm_ops` is the full Linux v6.12 callback set so a
 * driver's `DEFINE_SIMPLE_DEV_PM_OPS`/`SET_*_PM_OPS` initialiser
 * compiles against the real member names; the KPI has no suspend
 * machinery yet, so only the pointers are stored.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_DEVICE_H_
#define _DRAGOS_LINUXKPI_LINUX_DEVICE_H_

#include <linux/types.h>

struct device;
struct device_driver;

/* Power-management state subset (Linux: struct dev_pm_info). */
struct dev_pm_info {
	bool can_wakeup;	/* device_can_wakeup() */
	bool wakeup_enabled;	/* device_set_wakeup_enable() */
};

/*
 * One device-model object. Embedded by the bus object that owns it
 * (struct pci_dev embeds `struct device dev`, exactly as in Linux, so a
 * driver's `&pdev->dev` is a `struct device *`).
 */
struct device {
	const char *init_name;	/* bus-assigned name ("0000:00:03.0"), or NULL */
	struct device *parent;	/* upstream bus/controller device, or NULL */
	void *driver_data;	/* dev_{set,get}_drvdata storage */
	struct dev_pm_info power;	/* wakeup state */
};

/* Driver-model record subset (Linux: include/linux/device/driver.h). */
struct device_driver {
	const char *name;
	const struct dev_pm_ops *pm;
};

/*
 * Full Linux v6.12 dev_pm_ops callback set. All members are pointers,
 * so the order is documentation; a driver initialises the members it
 * implements and leaves the rest NULL.
 */
struct dev_pm_ops {
	int (*prepare)(struct device *dev);
	void (*complete)(struct device *dev);
	int (*suspend)(struct device *dev);
	int (*resume)(struct device *dev);
	int (*freeze)(struct device *dev);
	int (*thaw)(struct device *dev);
	int (*poweroff)(struct device *dev);
	int (*restore)(struct device *dev);
	int (*suspend_late)(struct device *dev);
	int (*resume_early)(struct device *dev);
	int (*freeze_late)(struct device *dev);
	int (*thaw_early)(struct device *dev);
	int (*poweroff_late)(struct device *dev);
	int (*restore_early)(struct device *dev);
	int (*suspend_noirq)(struct device *dev);
	int (*resume_noirq)(struct device *dev);
	int (*freeze_noirq)(struct device *dev);
	int (*thaw_noirq)(struct device *dev);
	int (*poweroff_noirq)(struct device *dev);
	int (*restore_noirq)(struct device *dev);
	int (*runtime_suspend)(struct device *dev);
	int (*runtime_resume)(struct device *dev);
	int (*runtime_idle)(struct device *dev);
};

/* Name the device-model object exposes to drivers and print helpers. */
static __inline__ const char *dev_name(const struct device *dev)
{
	return dev ? dev->init_name : (const char *)0;
}

/*
 * Wakeup capability/enable state, over dev->power. Linux keeps these in
 * struct dev_pm_info as bitfields; the KPI uses bools (layout unpinned,
 * see the header comment).
 */
static __inline__ bool device_can_wakeup(struct device *dev)
{
	return dev && dev->power.can_wakeup;
}

static __inline__ void device_set_wakeup_enable(struct device *dev, bool enable)
{
	if (dev)
		dev->power.wakeup_enabled = enable;
}

/* dev_* print helpers (declared only until the printk glue lands). */
int dev_err(const struct device *dev, const char *fmt, ...);
int dev_warn(const struct device *dev, const char *fmt, ...);
int dev_info(const struct device *dev, const char *fmt, ...);
int dev_dbg(const struct device *dev, const char *fmt, ...);

#include <linux/slab.h>
/* Runtime devres allocation: zero-filled memory released with the device. */
void *devm_kcalloc(struct device *dev, size_t n, size_t size, unsigned int flags);
static inline void *dev_get_drvdata(const struct device *dev) { return dev ? dev->driver_data : NULL; }
static inline void dev_set_drvdata(struct device *dev, void *data) { if (dev) dev->driver_data = data; }
static inline bool device_may_wakeup(struct device *dev) { (void)dev; return false; }
static inline int dev_to_node(struct device *dev) { (void)dev; return -1; }
static inline int dev_err_probe(const struct device *d, int err, const char *fmt, ...) { (void)d; (void)fmt; return err; }
#endif /* _DRAGOS_LINUXKPI_LINUX_DEVICE_H_ */
