/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * IPv6 wire header (public layout) and the skb accessor declaration
 * (declared only: no network_header offset in the DragOS sk_buff yet).
 */
#ifndef _DRAGOS_KPI_LINUX_IPV6_H_
#define _DRAGOS_KPI_LINUX_IPV6_H_

#include <linux/types.h>
#include <linux/skbuff.h>
#include <asm/byteorder.h>
#include <linux/in.h>

/* IPv6 address (public uapi layout). */
struct in6_addr {
	union {
		__u8	u6_addr8[16];
		__be16	u6_addr16[8];
		__be32	u6_addr32[4];
	} in6_u;
};

#define s6_addr		in6_u.u6_addr8
#define s6_addr16	in6_u.u6_addr16
#define s6_addr32	in6_u.u6_addr32

struct ipv6hdr {
#if defined(__LITTLE_ENDIAN_BITFIELD)
	__u8	priority:4,
		version:4;
#elif defined(__BIG_ENDIAN_BITFIELD)
	__u8	version:4,
		priority:4;
#else
#error	"Please fix <asm/byteorder.h>"
#endif
	__u8	flow_lbl[3];

	__be16	payload_len;
	__u8	nexthdr;
	__u8	hop_limit;

	__be32	saddr[4];
	__be32	daddr[4];
};

struct ipv6hdr *ipv6_hdr(const struct sk_buff *skb);

#endif /* _DRAGOS_KPI_LINUX_IPV6_H_ */
