/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Doubly-linked list declarations written from the public Linux
 * kernel API surface. No upstream kernel source text is reproduced.
 *
 * Foundation subset only: the node type, its self-linking
 * initialisers, and list_entry (built on container_of from
 * kernel.h). Traversal/iteration macros (list_for_each_entry and
 * friends) land with the wait-queue implementation that first
 * needs them, rather than being declared ahead of their semantics.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_LIST_H_
#define _DRAGOS_LINUXKPI_LINUX_LIST_H_

#include <linux/kernel.h>
#include <stddef.h>

struct list_head {
	struct list_head *next;
	struct list_head *prev;
};

/* Static initialiser for a list head that is its own only node. */
#define LIST_HEAD_INIT(name) { &(name), &(name) }

/* (Re)initialise `ptr` as an empty list head pointing at itself. */
#define INIT_LIST_HEAD(ptr) do { \
	(ptr)->next = (ptr); \
	(ptr)->prev = (ptr); \
} while (0)

/* Recover the enclosing structure from a list node pointer. */
#define list_entry(ptr, type, member) container_of(ptr, type, member)

/* Unlink `entry` from its current list. */
void list_del(struct list_head *entry);

#endif /* _DRAGOS_LINUXKPI_LINUX_LIST_H_ */
