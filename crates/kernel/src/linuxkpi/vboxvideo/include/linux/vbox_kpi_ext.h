/*
 * DragOS LinuxKPI vboxvideo build adapter.
 *
 * Force-included when the vendored vboxvideo driver is compiled. It gives
 * `drm_module_pci_driver_if_modeset()` a real statically-linked module entry
 * point, mirroring the e1000 adapter's `module_init` wrapper. The driver
 * source is never edited.
 */
#ifndef _DRAGOS_KPI_VBOXVIDEO_EXT_H_
#define _DRAGOS_KPI_VBOXVIDEO_EXT_H_

#include <linux/types.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/pci.h>

#ifdef drm_module_pci_driver_if_modeset
#undef drm_module_pci_driver_if_modeset
#endif
#define drm_module_pci_driver_if_modeset(__driver, __modeset)		\
	int __kpi_module_init_##__driver(void);				\
	int __kpi_module_init_##__driver(void)				\
	{ return pci_register_driver(&__driver); }			\
	void __kpi_module_exit_##__driver(void);			\
	void __kpi_module_exit_##__driver(void)				\
	{ pci_unregister_driver(&__driver); }

#ifndef MODULE_VERSION
#define MODULE_VERSION(version_str)
#endif
#ifndef MODULE_ALIAS
#define MODULE_ALIAS(alias)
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
#ifndef fallthrough
#define fallthrough __attribute__((__fallthrough__))
#endif
#ifndef __always_unused
#define __always_unused __attribute__((unused))
#endif

#endif /* _DRAGOS_KPI_VBOXVIDEO_EXT_H_ */
