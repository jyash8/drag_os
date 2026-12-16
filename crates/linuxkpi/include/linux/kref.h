/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Reference-count declarations written from the public Linux kernel
 * API surface (`include/linux/kref.h`). No upstream kernel source text
 * is reproduced.
 *
 * SKELETON: `struct kref` keeps Linux's one-word shape so drivers can
 * embed it, but the word is an opaque implementation detail here (as it
 * is upstream): only the kref_* entry points below may touch it. The
 * kernel-side Rust mirror stores the same word atomically and pins the
 * layout with const asserts (crates/kernel/src/linuxkpi/kref.rs).
 *
 * Contract summary (see kref.rs for the full one):
 * - kref_init sets the count to 1 (the caller's reference).
 * - kref_get takes a reference; it must never be called on a dead
 *   (zero-count) object.
 * - kref_get_unless_zero takes a reference only if still alive; returns
 *   nonzero on success, 0 if the count was already zero.
 * - kref_put drops one; the last put runs the release callback exactly
 *   once and returns 1, every other put returns 0.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_KREF_H_
#define _DRAGOS_LINUXKPI_LINUX_KREF_H_

#include <linux/types.h>

struct kref {
	unsigned int refcount;	/* opaque: use the kref_* functions */
};

void kref_init(struct kref *kref);
void kref_get(struct kref *kref);
int kref_get_unless_zero(struct kref *kref);
int kref_put(struct kref *kref, void (*release)(struct kref *kref));
unsigned int kref_read(const struct kref *kref);

#endif /* _DRAGOS_LINUXKPI_LINUX_KREF_H_ */
