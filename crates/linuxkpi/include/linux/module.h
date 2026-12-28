/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Module-metadata macros written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * Phase-1 model (per the LinuxKPI plan docs): drivers are
 * statically linked into the kernel image, not loaded as modules.
 * THIS_MODULE is therefore the NULL sentinel in phase 1; a real
 * module object arrives only with the phase-2 loadable-module work.
 * module_init/module_exit registration macros are intentionally NOT
 * defined yet: a no-op definition would silently drop a driver's
 * init function, which is worse than a compile error. They land with
 * the static-link registration glue at integration.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_MODULE_H_
#define _DRAGOS_LINUXKPI_LINUX_MODULE_H_

struct module;

/* Phase-1 static linking: there is no module object (see above). */
#define THIS_MODULE ((struct module *)0)

/* Metadata annotations: accepted and discarded in phase 1. */
#define MODULE_LICENSE(license_str)
#define MODULE_AUTHOR(author_str)
#define MODULE_DESCRIPTION(desc_str)

#ifndef MODULE_PARM_DESC
#define MODULE_PARM_DESC(parm, desc)
#define module_param_named(name, value, type, perm)
#define module_param(name, type, perm)
#endif
#ifndef MODULE_DEVICE_TABLE
#define MODULE_DEVICE_TABLE(type, name)
#endif
#ifndef MODULE_FIRMWARE
#define MODULE_FIRMWARE(fw)
#endif
#endif /* _DRAGOS_LINUXKPI_LINUX_MODULE_H_ */
