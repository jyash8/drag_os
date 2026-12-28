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
 * allocation the skb family handed out, plus (gfx/net extension)
 * `protocol` and `dev` for the eth_type_trans receive path. Queue
 * linkage and ownership fields are intentionally still absent until
 * the kernel-side implementation (the sk_buff -> frame-buffer
 * translation over the smoltcp shim, support-list section 9)
 * defines them.
 *
 * LAYOUT NOTE (parent integration): `data` (offset 0), `len`
 * (offset 8), `head` (16), `cap` (24), `protocol` (28), `dev`
 * (32), then the e1000 slice appends the checksum/paged-data
 * fields: `ip_summed` (40), `no_fcs` (41), `csum_start` (42),
 * `csum_offset` (44), `data_len` (48), `truesize` (52) - struct
 * size 56, alignment 8. The kernel-side Rust mirror
 * (crates/kernel/src/linuxkpi/netdevice.rs) asserts every offset;
 * alloc_skb() zeroes the appended fields (ip_summed ==
 * CHECKSUM_NONE, data_len == 0, ...) and sets head/cap.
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

struct net_device;	/* for the appended `dev` field */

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
	/* Gfx/net extension (appended): the on-wire ethertype word as
	 * stored in memory (Linux __be16) and the device the frame was
	 * received on / is being sent through. Written by
	 * eth_type_trans(); zero/NULL after allocation. */
	unsigned short protocol;
	struct net_device *dev;
	/* Appended e1000 fields (existing offsets unchanged; the Rust
	 * mirror asserts the new offsets):
	 * - ip_summed: CHECKSUM_* state the TX path branches on.
	 * - no_fcs: Linux's 1-bit request-NIC-to-keep-FCS flag, stored
	 *   as a byte here (the KPI does not reproduce Linux's bitfield
	 *   packing; layout is unpinned).
	 * - csum_start/csum_offset: checksum fields the TX checksum
	 *   offload computes from.
	 * - data_len: paged-data length (len - data_len is linear).
	 * - truesize: total buffer charge for the packet. */
	unsigned char ip_summed;
	unsigned char no_fcs;
	unsigned short csum_start;
	unsigned short csum_offset;
	unsigned int data_len;
	unsigned int truesize;
	unsigned int tail;
	unsigned char pkt_type;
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
 * Standard aliases drivers use. There is no softirq deferral here, and
 * skb freeing is IRQ-safe (the skb registry lock is a leaf), so every
 * spelling frees immediately.
 */
#define dev_kfree_skb(skb)		kfree_skb(skb)
#define dev_kfree_skb_any(skb)		kfree_skb(skb)
#define dev_kfree_skb_irq(skb)		kfree_skb(skb)
#define dev_consume_skb_any(skb)		consume_skb(skb)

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

/* Packet payload length in the linear buffer (no frags exist here). */
static __inline__ unsigned int skb_headlen(const struct sk_buff *skb)
{
	return skb ? skb->len : 0;
}

/* No paged/frag data in this skeleton, always linear. */
static __inline__ int skb_is_nonlinear(const struct sk_buff *skb)
{
	(void)skb;
	return 0;
}

/* Current tail (first free byte) and end of the allocation. */
static __inline__ unsigned char *skb_tail_pointer(const struct sk_buff *skb)
{
	return skb && skb->data ? skb->data + skb->len : (unsigned char *)0;
}

static __inline__ unsigned char *skb_end_pointer(const struct sk_buff *skb)
{
	return skb && skb->head ? skb->head + skb->cap : (unsigned char *)0;
}

/*
 * Prepend `len` bytes of headroom: returns the new data pointer (the
 * start of the new space), or NULL without changing the skb when the
 * headroom is insufficient. (Linux has no failure return here; this
 * skeleton fails closed, same convention as skb_put/skb_pull.)
 */
static __inline__ unsigned char *skb_push(struct sk_buff *skb,
					 unsigned int len)
{
	if (!skb || !skb->head || skb->data < skb->head)
		return (unsigned char *)0;
	if (len > (unsigned int)(skb->data - skb->head))
		return (unsigned char *)0;
	skb->data -= len;
	skb->len += len;
	return skb->data;
}

/*
 * Reserve `len` bytes at the head (typically between allocation and
 * filling). Fails closed (no change) if it would pass data + len beyond
 * the allocation's tailroom bound. Linux does not bounds-check; the
 * check here only rejects a call that would corrupt the buffer.
 */
static __inline__ void skb_reserve(struct sk_buff *skb, unsigned int len)
{
	if (!skb || !skb->head || skb->data < skb->head)
		return;
	if (len > skb_tailroom(skb))
		return;
	skb->data += len;
}

#ifndef __DRAGOS_SKB_SHINFO
#define __DRAGOS_SKB_SHINFO
#ifndef MAX_SKB_FRAGS
#define MAX_SKB_FRAGS 17
#endif
#ifndef CHECKSUM_PARTIAL
#define CHECKSUM_NONE    0
#define CHECKSUM_PARTIAL 3
#define SKB_GSO_TCPV4    (1U << 0)
#define SKB_GSO_TCPV6    (1U << 4)
#endif
struct bio_vec {
    struct page *bv_page;
    unsigned int bv_len;
    unsigned int bv_offset;
};
typedef struct bio_vec skb_frag_t;
struct skb_shared_info {
    u8 nr_frags;
    u16 gso_size;
    u16 gso_segs;
    u32 gso_type;
    skb_frag_t frags[MAX_SKB_FRAGS];
};
struct udphdr {
    __be16 source;
    __be16 dest;
    __be16 len;
    __sum16 check;
};
static inline struct udphdr *udp_hdr(const struct sk_buff *skb) { (void)skb; return NULL; }
static inline bool skb_transport_header_was_set(const struct sk_buff *skb) { (void)skb; return false; }
static inline unsigned char *skb_transport_header(const struct sk_buff *skb) { return skb->data; }
static inline int skb_transport_offset(const struct sk_buff *skb) { (void)skb; return 0; }
static inline int skb_cow_head(struct sk_buff *skb, unsigned int headroom) { (void)skb; (void)headroom; return 0; }
#endif
#ifndef skb_shinfo
static inline struct skb_shared_info *skb_shinfo(const struct sk_buff *skb) {
    return (struct skb_shared_info *)(skb->head + skb->cap);
}
#endif
#ifndef skb_frag_address
static inline void *skb_frag_address(const skb_frag_t *frag) { (void)frag; return NULL; }
static inline unsigned int skb_frag_size(const skb_frag_t *frag) { (void)frag; return 0; }
static inline int skb_network_offset(const struct sk_buff *skb) { (void)skb; return 0; }
static inline void *skb_header_pointer(const struct sk_buff *skb, int offset, int len, void *buffer) {
    (void)skb; (void)offset; (void)len; return buffer;
}
#endif
#ifndef CHECKSUM_UNNECESSARY
#define CHECKSUM_UNNECESSARY 1
#endif
static inline int __skb_put_padto(struct sk_buff *skb, unsigned int len, bool free_on_error) {
    (void)skb; (void)len; (void)free_on_error; return 0;
}
static inline void skb_tx_timestamp(struct sk_buff *skb) { (void)skb; }
static inline bool skb_is_gso(const struct sk_buff *skb) { (void)skb; return false; }
static inline void skb_checksum_none_assert(const struct sk_buff *skb) { (void)skb; }
static inline void napi_consume_skb(struct sk_buff *skb, int budget) { (void)budget; consume_skb(skb); }
#ifndef PACKET_MULTICAST
#define PACKET_HOST      0
#define PACKET_BROADCAST 1
#define PACKET_MULTICAST 2
#define PACKET_OTHERHOST 3
#endif
static inline void *page_address(const struct page *page) { (void)page; return NULL; }
static inline void skb_copy_to_linear_data(struct sk_buff *skb, const void *from, const unsigned int len) {
    (void)skb; (void)from; (void)len;
}
struct napi_struct;
static inline struct sk_buff *napi_alloc_skb(struct napi_struct *napi, unsigned int length) {
    (void)napi; return dev_alloc_skb(length, 0);
}
static inline int napi_gro_receive(struct napi_struct *napi, struct sk_buff *skb) {
    (void)napi; consume_skb(skb); return 0;
}
#endif /* _DRAGOS_LINUXKPI_LINUX_SKBUFF_H_ */
