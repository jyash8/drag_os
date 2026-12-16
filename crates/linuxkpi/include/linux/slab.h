/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Allocation declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced. The
 * definitions are provided by the Rust linuxkpi crate (foundation
 * allocator over the kernel global allocator).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_SLAB_H_
#define _DRAGOS_LINUXKPI_LINUX_SLAB_H_

#include <linux/types.h>
#include <stddef.h>

/*
 * GFP allocation flags.
 *
 * GFP_KERNEL and GFP_ATOMIC are the two flags foundation-stage
 * drivers pass. IMPORTANT: these bit values are DragOS-internal
 * placeholders, NOT the Linux ___GFP_* bit assignments. They are
 * private to this shim until integration pins them (adopting the
 * Linux values or asserting these), and no driver should test flag
 * bits directly. Semantics while unpinned: the DragOS global
 * allocator never parks, so both flags currently allocate in a
 * non-sleeping, failable way (documented divergence from Linux,
 * where GFP_KERNEL may sleep). GFP_ATOMIC must never be relied on
 * to sleep, and GFP_KERNEL must never be used where sleeping is
 * forbidden (IRQ context, spinlock held).
 */
#define GFP_KERNEL	0U
#define GFP_ATOMIC	(1U << 0)	/* internal placeholder bit, see above */

/*
 * Allocate `size` bytes. The returned pointer is aligned suitably
 * for any object type (16 bytes in the foundation implementation).
 * Returns NULL on failure; callers fail with -ENOMEM. The pointer
 * is released with kfree() (kvzalloc() pairs with kvfree() in the
 * Rust crate; in this header both spellings share the kmalloc
 * family contract).
 */
void *kmalloc(size_t size, gfp_t flags);

/* Allocate `size` bytes, zero-filled. */
void *kzalloc(size_t size, gfp_t flags);

/* Allocate `n` * `size` bytes, zero-filled, with overflow checking
 * (returns NULL if the product overflows). */
void *kcalloc(size_t n, size_t size, gfp_t flags);

/* Allocate `n` * `size` bytes with overflow checking (returns NULL
 * if the product overflows). */
void *kmalloc_array(size_t n, size_t size, gfp_t flags);

/* Zero-filled allocation for potentially large objects. */
void *kvzalloc(size_t size, gfp_t flags);

/* Free memory from the kmalloc family above. kfree(NULL) is a no-op. */
void kfree(const void *ptr);

/* Pairing free for kvzalloc (same allocation family). */
void kvfree(const void *ptr);

/*
 * Duplicate helpers (upstream declares these in <linux/string.h>; this
 * shim has no string.h yet, so the allocator header carries them next
 * to the family they allocate from). All return NULL on failure and
 * release with kfree().
 */
void *kmemdup(const void *src, size_t len, gfp_t flags);
char *kstrdup(const char *s, gfp_t flags);
char *kstrndup(const char *s, size_t max, gfp_t flags);

#endif /* _DRAGOS_LINUXKPI_LINUX_SLAB_H_ */
