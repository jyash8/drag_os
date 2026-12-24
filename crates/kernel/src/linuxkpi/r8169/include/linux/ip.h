/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * IPv4 wire header (public layout) and the skb accessor declaration.
 * The accessor cannot be implemented faithfully yet: the DragOS sk_buff
 * has no network_header offset field, so it is declared only (link-loud)
 * rather than returning a wrong pointer.
 */
#ifndef _DRAGOS_KPI_LINUX_IP_H_
#define _DRAGOS_KPI_LINUX_IP_H_

#include <linux/types.h>
#include <linux/skbuff.h>
#include <asm/byteorder.h>
#include <linux/in.h>

struct iphdr {
#if defined(__LITTLE_ENDIAN_BITFIELD)
	__u8	ihl:4,
		version:4;
#elif defined(__BIG_ENDIAN_BITFIELD)
	__u8	version:4,
		ihl:4;
#else
#error	"Please fix <asm/byteorder.h>"
#endif
	__u8	tos;
	__be16	tot_len;
	__be16	id;
	__be16	frag_off;
	__u8	ttl;
	__u8	protocol;
	__sum16	check;
	__be32	saddr;
	__be32	daddr;
	/* The options start here. */
};

struct iphdr *ip_hdr(const struct sk_buff *skb);
unsigned int ip_hdrlen(const struct sk_buff *skb);

#endif /* _DRAGOS_KPI_LINUX_IP_H_ */
