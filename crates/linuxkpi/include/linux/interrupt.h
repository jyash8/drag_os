/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * IRQ declarations written from the public Linux kernel API surface.
 * No upstream kernel source text is reproduced.
 *
 * Declarations only at foundation stage: the request_irq registry
 * over the kernel IDT is milestone-M0 kernel-side work that has not
 * landed yet. Handler-context rules apply from day one and are
 * stated here so early ports are written correctly: handlers run
 * with interrupts masked and may not sleep, take a sleeping mutex,
 * or allocate with GFP_KERNEL.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_INTERRUPT_H_
#define _DRAGOS_LINUXKPI_LINUX_INTERRUPT_H_

#include <linux/types.h>

/* Handler return values (public Linux API values). */
typedef enum irqreturn {
	IRQ_NONE = 0,		/* nothing handled */
	IRQ_HANDLED = 1,	/* interrupt handled */
	IRQ_WAKE_THREAD = 2	/* threaded handler should run */
} irqreturn_t;

typedef irqreturn_t (*irq_handler_t)(int irq, void *dev_id);

/* Common IRQF_* flags (public values; only the widely used subset). */
#define IRQF_TRIGGER_NONE	0x00000000U
#define IRQF_SHARED		0x00000080U
#define IRQF_PERCPU		0x00000400U
#define IRQF_ONESHOT		0x00002000U

/*
 * Register `handler` for `irq`, identified by the unique `dev_id`
 * pointer (also the cookie free_irq expects). Returns 0 on success
 * or a negative errno.
 */
int request_irq(unsigned int irq, irq_handler_t handler,
		unsigned long flags, const char *name, void *dev_id);

/* Deregister the handler registered with the same `dev_id`. Must
 * quiesce any in-flight handler before returning. */
void free_irq(unsigned int irq, void *dev_id);

#endif /* _DRAGOS_LINUXKPI_LINUX_INTERRUPT_H_ */
