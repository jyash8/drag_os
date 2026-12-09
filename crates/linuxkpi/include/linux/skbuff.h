/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Socket-buffer declarations written from the public Linux kernel
 * API surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: struct sk_buff below carries just the packet-data
 * pointer and length a first netdev port needs, plus - oracle slice
 * (README "Oracle (item 4)") - two appended fields (`head`, `cap`)
 * so the put/pull helpers below can bounds-check against the
 * allocation the skb family handed out. Queue linkage and ownership
 * fields are intentionally still absent until the kernel-side
 * implementation (the sk_buff -> frame-buffer translation over the
 * smoltcp shim, support-list section 9) defines them.
 *
 * LAYOUT NOTE (parent integration): `data` (offset 0) and `len`
 * (offset 8) keep their M0.5 offsets; `head` is appended at offset
 * 16 and `cap` at offset 24, growing the struct from 16 to 32
 * bytes. The kernel-side Rust mirror (crates/kernel/src/
 * linuxkpi/netdevice.rs, which asserts 16 bytes today) and its
 * alloc_skb implementation (which must set head = buffer start
 * and cap = allocation size) are parent-owned follow-ups listed
 * in the README oracle section; until they land, the helpers
 * below fail closed (NULL / 0) on a skb with head == NULL instead
 * of writing past an unknown allocation.
 *
 * The allocation/free entry points are DECLARED ONLY (link-loud
 * until the implementation lands). GFP flags follow slab.h.
 * alloc_skb/dev_alloc_skb return NULL on failure (caller fails
 * with -ENOMEM); buffers are released exactly once with
 * kfree_skb (packet consumed/dropped) or consume_skb (packet
 * successfully consumed), like the kmalloc family contract in
 * slab.h.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_SKBUFF_H_
#define _DRAGOS_LINUXKPI_LINUX_SKBUFF_H_

#include <linux/types.h>

struct sk_buff {
	unsigned char *data;	/* start of the packet data */
	unsigned int len;	/* packet data length in bytes */
	/* Oracle extension (appended; see header comment). `head` is
	 * the start of the allocation's packet buffer and `cap` its
	 * size in bytes, as handed out by alloc_skb()/dev_alloc_skb().
	 * Invariant for live skbs from that family: head <= data and
	 * head + cap bounds every byte the helpers touch. */
	unsigned char *head;
	unsigned int cap;
};

/* Allocate a socket buffer with room for `size` bytes of packet
 * data. Returns NULL on failure. */
struct sk_buff *alloc_skb(unsigned int size, gfp_t flags);

/* Allocate a socket buffer intended for driver RX/TX paths.
 * Same contract as alloc_skb. */
struct sk_buff *dev_alloc_skb(unsigned int size, gfp_t flags);

/* Free a socket buffer from the alloc_skb family (packet dropped
 * or finished with). */
void kfree_skb(struct sk_buff *skb);

/* Free a socket buffer whose packet was successfully consumed. */
void consume_skb(struct sk_buff *skb);

/*
 * Packet-window helpers (oracle slice). Pure header inline code over
 * the fields above: no kernel-side implementation is needed beyond
 * alloc_skb() honouring the head/cap invariant (parent follow-up,
 * see header comment). Failure convention for this skeleton: the
 * helpers return NULL / 0 on a NULL skb, a NULL head, or a window
 * that would leave the allocation, rather than reproducing Linux's
 * BUG_ON-on-overflow behaviour - callers in the oracle driver turn
 * that into an allocation/drop error path. (`__inline__` spelling,
 * as in netdevice.h, so the header also parses under -std=c90.)
 */

/* Bytes between the packet-buffer start and `data`. */
static __inline__ unsigned int skb_headroom(const struct sk_buff *skb)
{
	if (!skb || !skb->head || skb->data < skb->head)
		return 0;
	return (unsigned int)(skb->data - skb->head);
}

/* Bytes left in the allocation after data + len. */
static __inline__ unsigned int skb_tailroom(const struct sk_buff *skb)
{
	unsigned int used;

	if (!skb || !skb->head || skb->data < skb->head)
		return 0;
	used = (unsigned int)(skb->data - skb->head) + skb->len;
	if (used >= skb->cap)
		return 0;
	return skb->cap - used;
}

/*
 * Append `len` bytes at the tail: returns the old tail pointer
 * (data + old len), the start of the new bytes, and advances len.
 * Returns NULL without changing the skb if the bytes do not fit.
 */
static __inline__ unsigned char *skb_put(struct sk_buff *skb,
					 unsigned int len)
{
	unsigned char *tail;

	if (!skb || len > skb_tailroom(skb))
		return (unsigned char *)0;
	tail = skb->data + skb->len;
	skb->len += len;
	return tail;
}

/*
 * Drop `len` bytes from the head: returns the new data pointer.
 * Returns NULL without changing the skb if len exceeds skb->len.
 */
static __inline__ unsigned char *skb_pull(struct sk_buff *skb,
					  unsigned int len)
{
	if (!skb || len > skb->len)
		return (unsigned char *)0;
	skb->data += len;
	skb->len -= len;
	return skb->data;
}

/* Shrink the packet to `len` bytes (no-op if len is already larger). */
static __inline__ void skb_trim(struct sk_buff *skb, unsigned int len)
{
	if (skb && len < skb->len)
		skb->len = len;
}

#endif /* _DRAGOS_LINUXKPI_LINUX_SKBUFF_H_ */
