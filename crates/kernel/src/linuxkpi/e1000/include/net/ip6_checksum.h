/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * IPv6 pseudo-header checksum helper (RFC 8200 / 2460). Pure arithmetic.
 */
#ifndef _DRAGOS_KPI_NET_IP6_CHECKSUM_H_
#define _DRAGOS_KPI_NET_IP6_CHECKSUM_H_

#include <linux/types.h>
#include <net/checksum.h>
#include <linux/ipv6.h>

static __inline__ __sum16 csum_ipv6_magic(const struct in6_addr *saddr,
					 const struct in6_addr *daddr,
					 __u32 len, __u8 proto,
					 __wsum csum)
{
	__wsum sum = csum;
	int i;

	for (i = 0; i < 4; i++) {
		sum = csum_add(sum, (__wsum)saddr->s6_addr32[i]);
		sum = csum_add(sum, (__wsum)daddr->s6_addr32[i]);
	}
	sum = csum_add(sum, (__wsum)len);
	sum = csum_add(sum, (__wsum)proto);
	return csum_fold(sum);
}

/* TCPv6 GSO checksum preparation (net/ip6_checksum.c upstream): declared
 * only, the checksum core is not implemented yet. */
void tcp_v6_gso_csum_prep(struct sk_buff *skb);

#endif /* _DRAGOS_KPI_NET_IP6_CHECKSUM_H_ */
