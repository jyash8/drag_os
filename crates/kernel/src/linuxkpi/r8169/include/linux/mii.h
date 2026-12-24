/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * MII transceiver helpers. Only struct mii_ioctl_data + if_mii() are used
 * by the driver (the MII control/status register bits are defined by the
 * driver itself in e1000_hw.h).
 */
#ifndef _DRAGOS_KPI_LINUX_MII_H_
#define _DRAGOS_KPI_LINUX_MII_H_

#include <linux/types.h>
#include <linux/if.h>

struct mii_ioctl_data {
	u16		phy_id;
	u16		reg_num;
	u16		val_in;
	u16		val_out;
};

static __inline__ struct mii_ioctl_data *if_mii(struct ifreq *rq)
{
	return (struct mii_ioctl_data *)&rq->ifr_ifru;
}

#endif /* _DRAGOS_KPI_LINUX_MII_H_ */
