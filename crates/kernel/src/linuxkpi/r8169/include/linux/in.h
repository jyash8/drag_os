/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Internet address types / protocol numbers (public values).
 */
#ifndef _DRAGOS_KPI_LINUX_IN_H_
#define _DRAGOS_KPI_LINUX_IN_H_

#include <linux/types.h>
#include <asm/byteorder.h>

struct in_addr {
	__be32	s_addr;
};

#define IPPROTO_IP		0
#define IPPROTO_ICMP		1
#define IPPROTO_IGMP		2
#define IPPROTO_IPIP		4
#define IPPROTO_TCP		6
#define IPPROTO_UDP		17
#define IPPROTO_IPV6		41
#define IPPROTO_ICMPV6		58
#define IPPROTO_RAW		255

#endif /* _DRAGOS_KPI_LINUX_IN_H_ */
