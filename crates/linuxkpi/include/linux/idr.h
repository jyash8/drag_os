/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Integer-ID allocator declarations written from the public Linux
 * kernel API surface (`include/linux/idr.h`). No upstream kernel source
 * text is reproduced.
 *
 * SKELETON: `struct idr` is one opaque state pointer on this shim; the
 * kernel state behind it is a heap map managed by
 * crates/kernel/src/linuxkpi/idr.rs. Callers must treat it as opaque
 * (zero-initialise statics or call idr_init before use) and, as in
 * Linux, serialise operations on one idr themselves.
 *
 * Return conventions (pinned by the Rust side): idr_alloc returns the
 * allocated id or a negative errno (-ENOSPC, -ENOMEM, -EINVAL);
 * idr_find/idr_get_next return the stored pointer or NULL.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_IDR_H_
#define _DRAGOS_LINUXKPI_LINUX_IDR_H_

#include <linux/types.h>

struct idr {
	void *idr_state;	/* opaque: initialised by idr_init */
};

void idr_init(struct idr *idr);
void idr_destroy(struct idr *idr);

int idr_alloc(struct idr *idr, void *ptr, int start, int end, gfp_t gfp);
int idr_alloc_u32(struct idr *idr, void *ptr, u32 *id, unsigned long max,
		  gfp_t gfp);

void *idr_find(const struct idr *idr, unsigned long id);
void *idr_get_next(struct idr *idr, int *next);
void idr_remove(struct idr *idr, unsigned long id);
bool idr_is_empty(const struct idr *idr);

/*
 * Iterate every allocated entry in ascending id order:
 *
 *	idr_for_each_entry(idr, entry, id)
 *		...use entry and id...
 *
 * `entry` and `id` are lvalues supplied by the caller (the Linux macro
 * shape). Entries removed inside the loop are the caller's concern;
 * entries allocated inside it may or may not be visited.
 */
#define idr_for_each_entry(idr, entry, id) \
	for ((id) = 0; ((entry) = idr_get_next((idr), &(id))) != NULL; (id) += 1)

#endif /* _DRAGOS_LINUXKPI_LINUX_IDR_H_ */
