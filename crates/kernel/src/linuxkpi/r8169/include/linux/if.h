/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Interface-request types used by the driver's ioctl path. Subset: only
 * the fields the e1000 driver reaches (name + the ifru union that if_mii
 * reinterprets as struct mii_ioctl_data).
 */
#ifndef _DRAGOS_KPI_LINUX_IF_H_
#define _DRAGOS_KPI_LINUX_IF_H_

#include <linux/types.h>

#ifndef IFNAMSIZ
#define IFNAMSIZ	16
#endif
#define IFHWADDRLEN	6

struct sockaddr {
	unsigned short	sa_family;
	char		sa_data[14];
};

/* Interface flags (public uapi values). */
#define IFF_UP		0x1
#define IFF_BROADCAST	0x2
#define IFF_DEBUG	0x4
#define IFF_LOOPBACK	0x8
#define IFF_POINTOPOINT	0x10
#define IFF_NOTRAILERS	0x20
#define IFF_RUNNING	0x40
#define IFF_NOARP	0x80
#define IFF_PROMISC	0x100
#define IFF_ALLMULTI	0x200
#define IFF_MULTICAST	0x1000

/* MII ioctl commands (public uapi values). */
#define SIOCGMIIPHY	0x8947
#define SIOCGMIIREG	0x8948
#define SIOCSMIIREG	0x8949

struct ifreq {
	char	ifr_name[IFNAMSIZ];
	union {
		short	ifru_flags;
		int	ifru_ivalue;
		int	ifru_mtu;
		char	*ifru_data;
	} ifr_ifru;
};

#define ifr_flags	ifr_ifru.ifru_flags
#define ifr_mtu		ifr_ifru.ifru_mtu
#define ifr_data	ifr_ifru.ifru_data

#endif /* _DRAGOS_KPI_LINUX_IF_H_ */
