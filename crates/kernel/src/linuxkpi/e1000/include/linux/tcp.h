/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * TCP wire header (public layout) and the skb accessor declaration
 * (declared only: no transport_header offset in the DragOS sk_buff yet).
 */
#ifndef _DRAGOS_KPI_LINUX_TCP_H_
#define _DRAGOS_KPI_LINUX_TCP_H_

#include <linux/types.h>
#include <linux/skbuff.h>
#include <asm/byteorder.h>

struct tcphdr {
	__be16	source;
	__be16	dest;
	__be32	seq;
	__be32	ack_seq;
#if defined(__LITTLE_ENDIAN_BITFIELD)
	__u16	res1:4,
		doff:4,
		fin:1,
		syn:1,
		rst:1,
		psh:1,
		ack:1,
		urg:1,
		ece:1,
		cwr:1;
#elif defined(__BIG_ENDIAN_BITFIELD)
	__u16	doff:4,
		res1:4,
		cwr:1,
		ece:1,
		urg:1,
		ack:1,
		psh:1,
		rst:1,
		syn:1,
		fin:1;
#else
#error	"Please fix <asm/byteorder.h>"
#endif
	__be16	window;
	__sum16	check;
	__be16	urg_ptr;
};

struct tcphdr *tcp_hdr(const struct sk_buff *skb);
unsigned int tcp_hdrlen(const struct sk_buff *skb);

#endif /* _DRAGOS_KPI_LINUX_TCP_H_ */
