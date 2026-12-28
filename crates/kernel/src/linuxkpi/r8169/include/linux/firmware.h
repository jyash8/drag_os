#ifndef _DRAGOS_R8169_FIRMWARE_H
#define _DRAGOS_R8169_FIRMWARE_H
#include <linux/types.h>
#include <linux/errno.h>
#include <linux/kernel.h>
#include <linux/string.h>
struct device;
struct firmware {
    size_t size;
    const u8 *data;
};
int request_firmware(const struct firmware **fw, const char *name, struct device *dev);
void release_firmware(const struct firmware *fw);
#ifndef le32_to_cpu
#define le32_to_cpu(x) ((u32)(x))
#define le16_to_cpu(x) ((u16)(x))
#define cpu_to_le32(x) ((u32)(x))
#define cpu_to_le16(x) ((u16)(x))
#endif
#endif
