/* Clean-room vmwgfx shim: linux/crc32.h */
#ifndef _VMWGFX_SHIM_LINUX_CRC32_H
#define _VMWGFX_SHIM_LINUX_CRC32_H

#include <linux/types.h>
static inline u32 crc32_le(u32 crc, unsigned char const *p, size_t len) {
    for (size_t i = 0; i < len; i++) {
        crc ^= p[i];
        for (int j = 0; j < 8; j++)
            crc = (crc >> 1) ^ (0xEDB88320U & -(crc & 1U));
    }
    return crc;
}
#define crc32(seed, data, length) crc32_le((seed), (unsigned char const *)(data), (length))

#endif
