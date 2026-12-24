/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Internet checksum helpers (RFC 1071 one's-complement arithmetic). These
 * are pure arithmetic over the wire header fields, so they are fully
 * implemented here; no kernel state is involved.
 */
#ifndef _DRAGOS_KPI_NET_CHECKSUM_H_
#define _DRAGOS_KPI_NET_CHECKSUM_H_

#include <linux/types.h>
#include <asm/byteorder.h>

#ifndef __DRAGOS_KPI_CHECKSUM_TYPES
#define __DRAGOS_KPI_CHECKSUM_TYPES
typedef u16 __sum16;
typedef u32 __wsum;
#endif

static __inline__ __sum16 csum_fold(__wsum csum)
{
	u32 sum = (u32)csum;

	sum = (sum & 0xffff) + (sum >> 16);
	sum = (sum & 0xffff) + (sum >> 16);
	return (__sum16)~sum;
}

static __inline__ __wsum csum_add(__wsum csum, __wsum addend)
{
	u32 res = (u32)csum + (u32)addend;

	return (__wsum)(res + (res >> 16));
}

static __inline__ __wsum csum_tcpudp_nofold(__be32 saddr, __be32 daddr,
					    __u32 len, __u8 proto,
					    __wsum sum)
{
	u64 total;

	total = (u64)sum;
	total += (u32)saddr;
	total += (u32)daddr;
	total += len;
	total += proto;
	total = (total & 0xffffffffULL) + (total >> 32);
	total = (total & 0xffffffffULL) + (total >> 32);
	return (__wsum)total;
}

#define csum_tcpudp_magic(saddr, daddr, len, proto, sum) \
	csum_fold(csum_tcpudp_nofold((saddr), (daddr), (len), (proto), (sum)))

#endif /* _DRAGOS_KPI_NET_CHECKSUM_H_ */
