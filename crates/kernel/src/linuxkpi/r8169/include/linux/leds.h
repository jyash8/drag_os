#ifndef _DRAGOS_R8169_LEDS_H
#define _DRAGOS_R8169_LEDS_H
#include <linux/types.h>
#include <linux/errno.h>
#include <linux/kernel.h>
struct device;
struct led_classdev {
    const char *name;
    const char *hw_control_trigger;
    int (*hw_control_is_supported)(struct led_classdev *led, unsigned long flags);
    int (*hw_control_set)(struct led_classdev *led, unsigned long flags);
    int (*hw_control_get)(struct led_classdev *led, unsigned long *flags);
    struct device *dev;
};
enum led_brightness { LED_OFF = 0, LED_ON = 1, LED_FULL = 255 };
#define TRIGGER_NETDEV_LINK      0
#define TRIGGER_NETDEV_LINK_10   1
#define TRIGGER_NETDEV_LINK_100  2
#define TRIGGER_NETDEV_LINK_1000 3
#define TRIGGER_NETDEV_LINK_2500 4
#define TRIGGER_NETDEV_HALF_DUPLEX 5
#define TRIGGER_NETDEV_FULL_DUPLEX 6
#define TRIGGER_NETDEV_TX        7
#define TRIGGER_NETDEV_RX        8
static inline int devm_led_classdev_register(struct device *d, struct led_classdev *l) { (void)d; (void)l; return 0; }
#ifndef netdev_notice
#define netdev_notice(dev, fmt, ...) printk(KERN_NOTICE fmt, ##__VA_ARGS__)
#define netdev_info(dev, fmt, ...)   printk(KERN_INFO fmt, ##__VA_ARGS__)
#define netdev_warn(dev, fmt, ...)   printk(KERN_WARNING fmt, ##__VA_ARGS__)
#define netdev_err(dev, fmt, ...)    printk(KERN_ERR fmt, ##__VA_ARGS__)
#define netdev_dbg(dev, fmt, ...)    do { } while (0)
#endif
#ifndef netdev_notice_once
#define netdev_notice_once(dev, fmt, ...) netdev_notice(dev, fmt, ##__VA_ARGS__)
#endif
#endif
