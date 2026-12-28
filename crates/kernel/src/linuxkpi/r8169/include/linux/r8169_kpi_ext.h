/*
 * DragOS LinuxKPI r8169 build adapter.
 *
 * Force-included when the vendored r8169 driver is compiled. It turns
 * module_pci_driver() into real statically-linked module entry points.
 * The upstream source under linux-src/ is never edited.
 */
#ifndef _DRAGOS_KPI_R8169_EXT_H_
#define _DRAGOS_KPI_R8169_EXT_H_
#include <linux/types.h>
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/pci.h>
#ifdef module_pci_driver
#undef module_pci_driver
#endif
#define module_pci_driver(__driver) \
    int __kpi_module_init_##__driver(void); \
    int __kpi_module_init_##__driver(void) { return pci_register_driver(&__driver); } \
    void __kpi_module_exit_##__driver(void); \
    void __kpi_module_exit_##__driver(void) { pci_unregister_driver(&__driver); }
#endif
