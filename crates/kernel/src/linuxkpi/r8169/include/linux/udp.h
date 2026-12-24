/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * UDP wire header (public layout) and the skb accessor declaration
 * (declared only: no transport_header offset in the DragOS sk_buff yet).
 */
#ifndef _DRAGOS_KPI_LINUX_UDP_H_
#define _DRAGOS_KPI_LINUX_UDP_H_

#include <linux/types.h>
#include <linux/skbuff.h>
#include <asm/byteorder.h>

struct udphdr {
	__be16	source;
	__be16	dest;
	__be16	len;
	__sum16	check;
};

struct udphdr *udp_hdr(const struct sk_buff *skb);

#endif /* _DRAGOS_KPI_LINUX_UDP_H_ */
