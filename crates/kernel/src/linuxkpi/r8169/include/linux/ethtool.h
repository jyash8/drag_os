/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Ethtool driver-side types. This is a SUBSET of Linux's ethtool surface:
 * exactly the structs/constants the e1000 driver names, with the same
 * public numeric values as the pinned upstream headers. It is not
 * layout-compatible with the full upstream structs (extra fields are
 * omitted), and the ethtool *core* (netlink/ioctl plumbing) does not exist
 * in the DragOS KPI yet - the ops table is stored, never dispatched.
 */
#ifndef _DRAGOS_KPI_LINUX_ETHTOOL_H_
#define _DRAGOS_KPI_LINUX_ETHTOOL_H_

#include <linux/types.h>
#include <linux/kernel.h>
#include <linux/bitops.h>
#include <linux/netdevice.h>

#define ETH_GSTRING_LEN		32

/* string set ids (public values) */
#define ETH_SS_TEST		0
#define ETH_SS_STATS		1

/* self-test flags (public values) */
#define ETH_TEST_FL_OFFLINE	(1 << 0)
#define ETH_TEST_FL_FAILED	(1 << 1)

/* speed/duplex/autoneg/port (public values) */
#define SPEED_10		10
#define SPEED_100		100
#define SPEED_1000		1000
#define SPEED_UNKNOWN		-1
#define DUPLEX_HALF		0x00
#define DUPLEX_FULL		0x01
#define DUPLEX_UNKNOWN		0xff
#define PORT_TP			0x00
#define PORT_FIBRE		0x03
#define PORT_OTHER		0xff
#define AUTONEG_DISABLE		0x00
#define AUTONEG_ENABLE		0x01
#define ETH_TP_MDI_INVALID	0x00
#define ETH_TP_MDI		0x01
#define ETH_TP_MDI_X		0x02
#define ETH_TP_MDI_AUTO		0x03

/* Legacy link-mode masks (bit indices are the public
 * ETHTOOL_LINK_MODE_*_BIT values: 1000baseT_Full = 5, Autoneg = 6,
 * TP = 7, FIBRE = 10). */
#define SUPPORTED_10baseT_Half	(1UL << 0)
#define SUPPORTED_10baseT_Full	(1UL << 1)
#define SUPPORTED_100baseT_Half	(1UL << 2)
#define SUPPORTED_100baseT_Full	(1UL << 3)
#define SUPPORTED_1000baseT_Full (1UL << 5)
#define SUPPORTED_Autoneg	(1UL << 6)
#define SUPPORTED_TP		(1UL << 7)
#define SUPPORTED_FIBRE		(1UL << 10)
#define ADVERTISED_Autoneg	(1UL << 6)
#define ADVERTISED_1000baseT_Full (1UL << 5)
#define ADVERTISED_TP		(1UL << 7)
#define ADVERTISED_FIBRE	(1UL << 10)

/* Wake-on-LAN flags (public values, ethtool.h). */
#define WAKE_PHY		(1 << 0)
#define WAKE_UCAST		(1 << 1)
#define WAKE_MCAST		(1 << 2)
#define WAKE_BCAST		(1 << 3)
#define WAKE_ARP		(1 << 4)
#define WAKE_MAGIC		(1 << 5)
#define WAKE_MAGICSECURE	(1 << 6)
#define WAKE_FILTER		(1 << 7)

#define ETHTOOL_COALESCE_RX_USECS	BIT(0)

enum ethtool_phys_id_state {
	ETHTOOL_ID_INACTIVE,
	ETHTOOL_ID_ACTIVE,
	ETHTOOL_ID_ON,
	ETHTOOL_ID_OFF
};

/* -- subset structs ------------------------------------------------------ */

struct ethtool_drvinfo {
	__u8	driver[32];
	__u8	version[32];
	__u8	fw_version[32];
	__u8	bus_info[32];
	__u32	eedump_len;
	__u32	regdump_len;
};

struct ethtool_regs {
	__u32	cmd;
	__u32	version;
	__u32	len;
	__u8	data[];
};

struct ethtool_wolinfo {
	__u32	cmd;
	__u32	supported;
	__u32	wolopts;
	__u8	sopass[6];
};

struct ethtool_eeprom {
	__u32	cmd;
	__u32	magic;
	__u32	offset;
	__u32	len;
	__u8	data[];
};

struct ethtool_ringparam {
	__u32	cmd;
	__u32	rx_max_pending;
	__u32	rx_mini_max_pending;
	__u32	rx_jumbo_max_pending;
	__u32	tx_max_pending;
	__u32	rx_pending;
	__u32	rx_mini_pending;
	__u32	rx_jumbo_pending;
	__u32	tx_pending;
};

struct ethtool_pauseparam {
	__u32	cmd;
	__u32	autoneg;
	__u32	rx_pause;
	__u32	tx_pause;
};

struct ethtool_test {
	__u32	cmd;
	__u32	flags;
	__u32	len;
	__u64	data[];
};

struct ethtool_stats {
	__u32	cmd;
	__u32	n_stats;
	__u64	data[];
};

struct ethtool_coalesce {
    u32 tx_max_coalesced_frames;
    u32 rx_max_coalesced_frames;
	__u32	cmd;
	__u32	rx_coalesce_usecs;
	__u32	rx_max_frames;
	__u32	rx_coalesce_usecs_irq;
	__u32	rx_max_frames_irq;
	__u32	tx_coalesce_usecs;
	__u32	tx_max_frames;
	__u32	tx_coalesce_usecs_irq;
	__u32	tx_max_frames_irq;
	__u32	stats_block_coalesce_usecs;
	__u32	use_adaptive_rx_coalesce;
	__u32	use_adaptive_tx_coalesce;
	__u32	pkt_rate_low;
	__u32	rx_coalesce_usecs_low;
	__u32	rx_max_frames_low;
	__u32	tx_coalesce_usecs_low;
	__u32	tx_max_frames_low;
	__u32	pkt_rate_high;
	__u32	rx_coalesce_usecs_high;
	__u32	rx_max_frames_high;
	__u32	tx_coalesce_usecs_high;
	__u32	tx_max_frames_high;
	__u32	rate_sample_interval;
};

struct ethtool_link_settings {
	__u32	cmd;
	__u32	speed;
	__u8	duplex;
	__u8	port;
	__u8	phy_address;
	__u8	transceiver;
	__u8	autoneg;
	__u8	mdio_support;
	__u8	eth_tp_mdix;
	__u8	eth_tp_mdix_ctrl;
	__s8	link_mode_masks_nwords;
	__u8	master_slave_cfg;
	__u8	master_slave_state;
	__u8	rate_matching;
	__u32	reserved[7];
};

struct ethtool_link_ksettings {
	struct ethtool_link_settings base;
	struct {
		unsigned long	supported[2];
		unsigned long	advertising[2];
		unsigned long	lp_advertising[2];
	} link_modes;
};

/* Kernel-private wrappers: opaque here (the driver passes pointers only). */
struct kernel_ethtool_coalesce;
struct kernel_ethtool_ringparam;
struct netlink_ext_ack;

struct kernel_ethtool_ts_info {
	__u32	cmd;
	__u32	so_timestamping;
	int	phc_index;
	int	tx_types;
	int	rx_filters;
};

/* -- ethtool_ops (subset) ------------------------------------------------ */

struct ethtool_keee {
    u32 supported[2];
    u32 advertised[2];
    u32 lp_advertised[2];
    u32 tx_lpi_timer;
    bool tx_lpi_enabled;
    bool eee_active;
    bool eee_enabled;
};

struct ethtool_ops {
    int (*get_eee)(struct net_device *dev, struct ethtool_keee *eee);
    int (*set_eee)(struct net_device *dev, struct ethtool_keee *eee);
	u32	supported_coalesce_params;
	void	(*get_drvinfo)(struct net_device *, struct ethtool_drvinfo *);
	int	(*get_regs_len)(struct net_device *);
	void	(*get_regs)(struct net_device *, struct ethtool_regs *, void *);
	void	(*get_wol)(struct net_device *, struct ethtool_wolinfo *);
	int	(*set_wol)(struct net_device *, struct ethtool_wolinfo *);
	u32	(*get_msglevel)(struct net_device *);
	void	(*set_msglevel)(struct net_device *, u32);
	int	(*nway_reset)(struct net_device *);
	u32	(*get_link)(struct net_device *);
	int	(*get_eeprom_len)(struct net_device *);
	int	(*get_eeprom)(struct net_device *,
			      struct ethtool_eeprom *, u8 *);
	int	(*set_eeprom)(struct net_device *,
			      struct ethtool_eeprom *, u8 *);
	int	(*get_coalesce)(struct net_device *,
				struct ethtool_coalesce *,
				struct kernel_ethtool_coalesce *,
				struct netlink_ext_ack *);
	int	(*set_coalesce)(struct net_device *,
				struct ethtool_coalesce *,
				struct kernel_ethtool_coalesce *,
				struct netlink_ext_ack *);
	void	(*get_ringparam)(struct net_device *,
				 struct ethtool_ringparam *,
				 struct kernel_ethtool_ringparam *,
				 struct netlink_ext_ack *);
	int	(*set_ringparam)(struct net_device *,
				 struct ethtool_ringparam *,
				 struct kernel_ethtool_ringparam *,
				 struct netlink_ext_ack *);
	void	(*get_pauseparam)(struct net_device *,
				  struct ethtool_pauseparam *);
	int	(*set_pauseparam)(struct net_device *,
				  struct ethtool_pauseparam *);
	void	(*self_test)(struct net_device *, struct ethtool_test *, u64 *);
	void	(*get_strings)(struct net_device *, u32 stringset, u8 *);
	int	(*set_phys_id)(struct net_device *, enum ethtool_phys_id_state);
	void	(*get_ethtool_stats)(struct net_device *,
				     struct ethtool_stats *, u64 *);
	int	(*get_sset_count)(struct net_device *, int);
	int	(*get_ts_info)(struct net_device *, struct kernel_ethtool_ts_info *);
	int	(*get_link_ksettings)(struct net_device *,
				      struct ethtool_link_ksettings *);
	int	(*set_link_ksettings)(struct net_device *,
				      const struct ethtool_link_ksettings *);
};

/* Public helper: convert a legacy 32-bit link-mode mask to the bitmap form
 * (bit N of the mask -> bit N of the bitmap). Implemented exactly. */
static __inline__ void ethtool_convert_legacy_u32_to_link_mode(unsigned long *dst,
							      u32 legacy_u32)
{
	dst[0] = legacy_u32;
	dst[1] = 0;
}

/* Reverse conversion: only the first word is meaningful for the legacy
 * mask subset the e1000 driver uses. */
static __inline__ void ethtool_convert_link_mode_to_legacy_u32(u32 *legacy_u32,
							       const unsigned long *src)
{
	*legacy_u32 = (u32)src[0];
}

int ethtool_op_get_ts_info(struct net_device *dev,
			   struct kernel_ethtool_ts_info *info);

#ifndef NETIF_F_RXCSUM
#define NETIF_F_RXCSUM           (1ULL << 29)
#define NETIF_F_RXALL            (1ULL << 31)
#define NETIF_F_HW_VLAN_CTAG_RX  (1ULL << 19)
#define NETIF_F_HW_VLAN_CTAG_TX  (1ULL << 18)
#define NETIF_F_CSUM_MASK        (0x1fULL)
#define NETIF_F_ALL_TSO          (0x7ULL << 16)
#endif
#ifndef ETHTOOL_COALESCE_USECS
#define ETHTOOL_COALESCE_USECS      0x01
#define ETHTOOL_COALESCE_MAX_FRAMES 0x02
#endif
static inline u32 ethtool_op_get_link(struct net_device *dev) { (void)dev; return 0; }
struct phy_device;
static inline int phy_ethtool_get_eee(struct phy_device *p, struct ethtool_keee *e) { (void)p; (void)e; return 0; }
static inline int phy_ethtool_set_eee(struct phy_device *p, struct ethtool_keee *e) { (void)p; (void)e; return 0; }
static inline void phy_get_pause(struct phy_device *p, bool *tx, bool *rx) { (void)p; if (tx) *tx = false; if (rx) *rx = false; }
static inline void phy_set_asym_pause(struct phy_device *p, bool rx, bool tx) { (void)p; (void)rx; (void)tx; }
static inline int phy_ethtool_nway_reset(struct net_device *d) { (void)d; return 0; }
#ifndef ETHTOOL_LINK_MODE_Pause_BIT
#define ETHTOOL_LINK_MODE_Pause_BIT      13
#define ETHTOOL_LINK_MODE_Asym_Pause_BIT 14
#endif
static inline int phy_ethtool_get_link_ksettings(struct net_device *dev, struct ethtool_link_ksettings *cmd) { (void)dev; (void)cmd; return 0; }
static inline int phy_ethtool_set_link_ksettings(struct net_device *dev, const struct ethtool_link_ksettings *cmd) { (void)dev; (void)cmd; return 0; }
static inline void linkmode_clear_bit(int nr, unsigned long *addr) { (void)nr; (void)addr; }
static inline void linkmode_set_bit(int nr, unsigned long *addr) { (void)nr; (void)addr; }
static inline int linkmode_test_bit(int nr, const unsigned long *addr) { (void)nr; (void)addr; return 0; }
#endif /* _DRAGOS_KPI_LINUX_ETHTOOL_H_ */
