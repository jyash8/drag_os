/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * <asm/irq.h> on x86_64 carries no declarations the driver uses directly
 * (irqreturn_t and the IRQ flags come from <linux/interrupt.h>); the
 * include exists so the driver's include list resolves.
 */
#ifndef _DRAGOS_KPI_ASM_IRQ_H_
#define _DRAGOS_KPI_ASM_IRQ_H_

#include <linux/interrupt.h>

#endif /* _DRAGOS_KPI_ASM_IRQ_H_ */
