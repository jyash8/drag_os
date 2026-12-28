#ifndef _DRAGOS_R8169_PHY_H
#define _DRAGOS_R8169_PHY_H
#include <linux/types.h>
#include <linux/errno.h>
#include <linux/kernel.h>
struct mii_bus {
    const char *name;
    char id[64];
    void *priv;
    struct device *parent;
    u32 phy_mask;
    int irq[32];
    int (*read)(struct mii_bus *bus, int addr, int reg);
    int (*write)(struct mii_bus *bus, int addr, int reg, u16 val);
};

struct phy_device {
    int speed;
    int duplex;
    int link;
    int autoneg;
    u32 phy_id;
    int mdio_addr;
    struct mii_bus *bus;
    const void *drv;
    bool mac_managed_pm;
    void *priv;
    unsigned long advertising[2];
    unsigned long supported[2];
    unsigned long lp_advertising[2];
    struct { int addr; } mdio;
};
#define SPEED_UNKNOWN -1
#define SPEED_10      10
#define SPEED_100     100
#define SPEED_1000    1000
#define SPEED_2500    2500
#ifndef DUPLEX_HALF
#define DUPLEX_HALF   0
#define DUPLEX_FULL   1
#define DUPLEX_UNKNOWN 0xff
#endif
#define AUTONEG_DISABLE 0
#define AUTONEG_ENABLE  1
#define MDIO_MMD_AN   7
#define MDIO_MMD_VEND1 30
#define MDIO_MMD_VEND2 31
#define MII_BMCR      0x00
#define MII_BMSR      0x01
#define MII_PHYSID1   0x02
#define MII_PHYSID2   0x03
#define MII_ADVERTISE 0x04
#define MII_CTRL1000  0x09
#define BMCR_ANENABLE 0x1000
#define BMCR_ANRESTART 0x0200
#define BMCR_RESET    0x8000
#define BMCR_PDOWN    0x0800
#define BMCR_SPEED100 0x2000
#define BMCR_FULLDPLX 0x0100
#define BMSR_ANEGCOMPLETE 0x0020
#define BMSR_LSTATUS  0x0004
#ifndef MDIO_AN_EEE_ADV
#define MDIO_AN_EEE_ADV 60
#define MDIO_AN_EEE_ADV_100TX 0x0002
#define MDIO_AN_EEE_ADV_1000T 0x0004
#define MDIO_EEE_100TX  0x0002
#define MDIO_EEE_1000T  0x0004
#define MDIO_EEE_2_5GT  0x0001
#endif
#ifndef ARRAY_SIZE
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif
struct phy_reg_sequence { u16 reg; u16 mask; u16 val; };
static inline int phy_select_page(struct phy_device *p, int page) { (void)p; (void)page; return 0; }
static inline int phy_restore_page(struct phy_device *p, int oldpage, int ret) { (void)p; (void)oldpage; return ret; }
static inline void phy_lock_mdio_bus(struct phy_device *p) { (void)p; }
static inline void phy_unlock_mdio_bus(struct phy_device *p) { (void)p; }
static inline int __phy_write(struct phy_device *p, u32 reg, u16 val) { return (p && p->bus && p->bus->write) ? p->bus->write(p->bus, p->mdio.addr, (int)reg, val) : -ENODEV; }
static inline int __phy_read(struct phy_device *p, u32 reg) { return (p && p->bus && p->bus->read) ? p->bus->read(p->bus, p->mdio.addr, (int)reg) : -ENODEV; }
static inline int __phy_modify(struct phy_device *p, u32 reg, u16 mask, u16 set) { int v = __phy_read(p, reg); if (v < 0) return v; return __phy_write(p, reg, (u16)(((u16)v & ~mask) | set)); }
static inline int __phy_write_paged(struct phy_device *p, int page, u32 reg, u16 val) { (void)p; (void)page; (void)reg; (void)val; return 0; }
static inline int __phy_read_paged(struct phy_device *p, int page, u32 reg) { (void)p; (void)page; (void)reg; return 0; }
static inline int __phy_modify_changed(struct phy_device *p, u32 reg, u16 mask, u16 set) { (void)p; (void)reg; (void)mask; (void)set; return 0; }
static inline int phy_write(struct phy_device *p, u32 reg, u16 val) { return __phy_write(p, reg, val); }
static inline int phy_read(struct phy_device *p, u32 reg) { return __phy_read(p, reg); }
static inline int phy_modify(struct phy_device *p, u32 reg, u16 mask, u16 set) { return __phy_modify(p, reg, mask, set); }
static inline int phy_write_paged(struct phy_device *p, int page, u32 reg, u16 val) { (void)p; (void)page; (void)reg; (void)val; return 0; }
static inline int phy_read_paged(struct phy_device *p, int page, u32 reg) { (void)p; (void)page; (void)reg; return 0; }
static inline int phy_modify_paged(struct phy_device *p, int page, u32 reg, u16 mask, u16 set) { (void)p; (void)page; (void)reg; (void)mask; (void)set; return 0; }
static inline int phy_modify_paged_changed(struct phy_device *p, int page, u32 reg, u16 mask, u16 set) { (void)p; (void)page; (void)reg; (void)mask; (void)set; return 0; }
static inline int phy_write_mmd(struct phy_device *p, int devad, u32 reg, u16 val) { (void)p; (void)devad; (void)reg; (void)val; return 0; }
static inline int phy_read_mmd(struct phy_device *p, int devad, u32 reg) { (void)p; (void)devad; (void)reg; return 0; }
static inline int phy_modify_mmd(struct phy_device *p, int devad, u32 reg, u16 mask, u16 set) { (void)p; (void)devad; (void)reg; (void)mask; (void)set; return 0; }
static inline int phy_write_mmd_changed(struct phy_device *p, int devad, u32 reg, u16 val) { (void)p; (void)devad; (void)reg; (void)val; return 0; }
static inline int phy_modify_mmd_changed(struct phy_device *p, int devad, u32 reg, u16 mask, u16 set) { (void)p; (void)devad; (void)reg; (void)mask; (void)set; return 0; }
static inline int phy_set_bits(struct phy_device *p, u32 reg, u16 val) { return phy_modify(p, reg, 0, val); }
static inline int phy_clear_bits(struct phy_device *p, u32 reg, u16 val) { return phy_modify(p, reg, val, 0); }
static inline int phy_set_bits_mmd(struct phy_device *p, int devad, u32 reg, u16 val) { return phy_modify_mmd(p, devad, reg, 0, val); }
static inline int phy_clear_bits_mmd(struct phy_device *p, int devad, u32 reg, u16 val) { return phy_modify_mmd(p, devad, reg, val, 0); }
static inline int __phy_set_bits(struct phy_device *p, u32 reg, u16 val) { return __phy_modify(p, reg, 0, val); }
static inline int __phy_clear_bits(struct phy_device *p, u32 reg, u16 val) { return __phy_modify(p, reg, val, 0); }
#ifndef phydev_warn
#define phydev_warn(p, fmt, ...) printk(KERN_WARNING fmt, ##__VA_ARGS__)
#define phydev_err(p, fmt, ...)  printk(KERN_ERR fmt, ##__VA_ARGS__)
#define phydev_info(p, fmt, ...) printk(KERN_INFO fmt, ##__VA_ARGS__)
#endif
#ifndef phy_read_poll_timeout
#define phy_read_poll_timeout(phydev, reg, val, cond, sleep_us, timeout_us, sleep_before_read) \
    ({ (val) = phy_read((phydev), (reg)); (cond) ? 0 : -ETIMEDOUT; })
#endif
static inline int phy_speed_up(struct phy_device *p) { (void)p; return 0; }
static inline int phy_speed_down(struct phy_device *p, bool sync) { (void)p; (void)sync; return 0; }
static inline int genphy_soft_reset(struct phy_device *p) { (void)p; return 0; }
static inline int phy_start_aneg(struct phy_device *p) { (void)p; return 0; }
static inline int phy_stop(struct phy_device *p) { (void)p; return 0; }
static inline int phy_start(struct phy_device *p) { (void)p; return 0; }
static inline void phy_disconnect(struct phy_device *p) { (void)p; }
static inline int phy_ethtool_nway_reset_dev(struct net_device *d) { (void)d; return 0; }
static inline void phy_mac_interrupt(struct phy_device *p) { (void)p; }
typedef int phy_interface_t;
#define PHY_INTERFACE_MODE_MII  1
#define PHY_INTERFACE_MODE_GMII 2
static inline struct mii_bus *devm_mdiobus_alloc(struct device *d) { (void)d; return NULL; }
static inline int devm_mdiobus_register(struct device *d, struct mii_bus *b) { (void)d; (void)b; return 0; }
static inline struct phy_device *mdiobus_get_phy(struct mii_bus *b, int addr) { (void)b; (void)addr; return NULL; }
static inline void phy_print_status(struct phy_device *p) { (void)p; }
static inline int phy_connect_direct(struct net_device *d, struct phy_device *p, void (*h)(struct net_device *), phy_interface_t iface) {
    (void)d; (void)p; (void)h; (void)iface; return 0;
}
static inline void phy_set_max_speed(struct phy_device *p, u32 max) { (void)p; (void)max; }
static inline void phy_attached_info(struct phy_device *p) { (void)p; }
static inline int phy_init_hw(struct phy_device *p) { (void)p; return 0; }
static inline int phy_resume(struct phy_device *p) { (void)p; return 0; }
static inline int phy_suspend(struct phy_device *p) { (void)p; return 0; }
#ifndef MII_BUS_ID_SIZE
#define MII_BUS_ID_SIZE 61
#endif
static inline void phy_support_asym_pause(struct phy_device *p) { (void)p; }
static inline void phy_support_eee(struct phy_device *p) { (void)p; }
#ifndef PHY_MAC_INTERRUPT
#define PHY_MAC_INTERRUPT (-2)
#endif
struct ifreq;
static inline int phy_do_ioctl_running(struct net_device *d, struct ifreq *ifr, int cmd) { (void)d; (void)ifr; (void)cmd; return 0; }
#endif
