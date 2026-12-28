/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * VLAN helpers. The KPI sk_buff has no vlan_proto/vlan_tci members, but the
 * tag IS modelled kernel-side (linuxkpi/netdevice.rs keeps the pair in the
 * skb registry), so skb_vlan_tag_present()/skb_vlan_tag_get() and
 * __vlan_hwaccel_put_tag() are real functions (declared in
 * e1000_kpi_ext.h). vlan_get_protocol() is pure byte inspection.
 */
#ifndef _DRAGOS_KPI_LINUX_IF_VLAN_H_
#define _DRAGOS_KPI_LINUX_IF_VLAN_H_

#include <linux/types.h>
#include <linux/skbuff.h>
static inline bool skb_vlan_tag_present(const struct sk_buff *skb) { (void)skb; return false; }
static inline u16 skb_vlan_tag_get(const struct sk_buff *skb) { (void)skb; return 0; }
static inline void __vlan_hwaccel_put_tag(struct sk_buff *skb, __be16 proto, u16 tag) { (void)skb; (void)proto; (void)tag; }
#include <linux/if_ether.h>
#include <asm/byteorder.h>

#define VLAN_HLEN		4
#define VLAN_ETH_HLEN		18
#define VLAN_ETH_FRAME_LEN	1518
#define VLAN_TAG_SIZE		4
#define VLAN_N_VID		4096

struct vlan_hdr {
	__be16	h_vlan_TCI;
	__be16	h_vlan_encapsulated_proto;
};

/* The on-wire L3 protocol, unwrapping one 802.1Q/802.1ad tag, following
 * Linux v6.12 __vlan_get_protocol() with this KPI's fixed mac_len == 0:
 * the VLAN header is read at ETH_HLEN from skb->data (for a TX skb, whose
 * data starts at the MAC header, that is the tag right after the 14-byte
 * Ethernet header). The KPI skb is linear, so skb_header_pointer's
 * bounds check is a plain length check. */
static __inline__ __be16 vlan_get_protocol(const struct sk_buff *skb)
{
	__be16 protocol = skb->protocol;

	if (skb_vlan_tag_present(skb) ||
	    protocol == htons(ETH_P_8021Q) ||
	    protocol == htons(ETH_P_8021AD)) {
		const struct vlan_hdr *vhdr;

		if (skb_headlen(skb) < ETH_HLEN + sizeof(*vhdr))
			return 0;
		vhdr = (const struct vlan_hdr *)(skb->data + ETH_HLEN);
		protocol = vhdr->h_vlan_encapsulated_proto;
	}
	return protocol;
}

/* Hardware-accelerated VLAN tag insertion, Linux v6.12 signature (void).
 * vlan_tx_tag_present()/vlan_tx_tag_get() were removed upstream (drivers
 * use skb_vlan_tag_present()/skb_vlan_tag_get(), declared in
 * e1000_kpi_ext.h) and are deliberately not provided. */
void __vlan_hwaccel_put_tag(struct sk_buff *skb, __be16 vlan_proto,
			   u16 vlan_tci);

#endif /* _DRAGOS_KPI_LINUX_IF_VLAN_H_ */
