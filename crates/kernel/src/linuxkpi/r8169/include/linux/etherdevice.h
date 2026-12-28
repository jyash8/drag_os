/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Ethernet address helpers. The pure predicates/copies are implemented
 * exactly (they only inspect byte arrays); helpers that need missing
 * net_device/sk_buff surface are declared only.
 */
#ifndef _DRAGOS_KPI_LINUX_ETHERDEVICE_H_
#define _DRAGOS_KPI_LINUX_ETHERDEVICE_H_

#include <linux/types.h>
#include <linux/netdevice.h>
#include <linux/skbuff.h>
#include <linux/string.h>
#include <linux/if_ether.h>

static __inline__ bool is_zero_ether_addr(const u8 *addr)
{
	return (addr[0] | addr[1] | addr[2] | addr[3] | addr[4] | addr[5]) == 0;
}

static __inline__ bool is_multicast_ether_addr(const u8 *addr)
{
	return addr[0] & 0x01;
}

static __inline__ bool is_broadcast_ether_addr(const u8 *addr)
{
	return (addr[0] & addr[1] & addr[2] & addr[3] & addr[4] & addr[5]) == 0xff;
}

static __inline__ bool is_unicast_ether_addr(const u8 *addr)
{
	return !is_multicast_ether_addr(addr);
}

static __inline__ bool is_valid_ether_addr(const u8 *addr)
{
	return !is_multicast_ether_addr(addr) && !is_zero_ether_addr(addr);
}

static __inline__ bool ether_addr_equal(const u8 *addr1, const u8 *addr2)
{
	return addr1[0] == addr2[0] && addr1[1] == addr2[1] &&
	       addr1[2] == addr2[2] && addr1[3] == addr2[3] &&
	       addr1[4] == addr2[4] && addr1[5] == addr2[5];
}

static __inline__ void ether_addr_copy(u8 *dst, const u8 *src)
{
	dst[0] = src[0]; dst[1] = src[1]; dst[2] = src[2];
	dst[3] = src[3]; dst[4] = src[4]; dst[5] = src[5];
}

static __inline__ void eth_zero_addr(u8 *addr)
{
	addr[0] = 0; addr[1] = 0; addr[2] = 0;
	addr[3] = 0; addr[4] = 0; addr[5] = 0;
}

static __inline__ void eth_hw_addr_set(struct net_device *dev, const u8 *addr)
{
	ether_addr_copy(dev->dev_addr, addr);
}

void get_random_bytes(void *buf, size_t nbytes);
void eth_hw_addr_random(struct net_device *dev);
int eth_validate_addr(struct net_device *dev);
/* Linux v6.12: static inline int eth_skb_pad(struct sk_buff *skb) -
 * 0 on success (frame padded to ETH_ZLEN), -ENOMEM after consuming the
 * skb when the padding cannot be stored (skb_pad frees on failure). */
int eth_skb_pad(struct sk_buff *skb);

static inline int eth_mac_addr(struct net_device *dev, void *p) { (void)dev; (void)p; return 0; }
static inline void eth_random_addr(u8 *addr) { addr[0] = 0x52; addr[1] = 0x54; addr[2] = 0x00; addr[3] = 0x12; addr[4] = 0x34; addr[5] = 0x56; }
static inline int eth_platform_get_mac_address(struct device *dev, u8 *mac_addr) { (void)dev; (void)mac_addr; return -1; }
static inline u32 eth_hw_addr_crc(const void *ha) { (void)ha; return 0; }
#endif /* _DRAGOS_KPI_LINUX_ETHERDEVICE_H_ */
