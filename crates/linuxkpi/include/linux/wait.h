/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Wait-queue declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: wait_queue_head_t carries just the intrusive list
 * head today. The queue lock and waiter entries are added by the
 * kernel-side wait implementation (support-list section 3: a generic
 * wait-queue object over the kernel's PendingBlock parking model),
 * at which point wake_up/wait_event declarations join this header
 * with their semantics pinned. Declaring them now, ahead of that
 * design, would imply guarantees the kernel does not yet make.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_WAIT_H_
#define _DRAGOS_LINUXKPI_LINUX_WAIT_H_

#include <linux/list.h>
#include <linux/types.h>

typedef struct wait_queue_head {
	struct list_head head;
	/* TODO(linuxkpi): lock + waiter list land with the M0 wait impl. */
} wait_queue_head_t;

/* Initialise `queue` as an empty wait queue. */
void init_waitqueue_head(wait_queue_head_t *queue);

#endif /* _DRAGOS_LINUXKPI_LINUX_WAIT_H_ */
