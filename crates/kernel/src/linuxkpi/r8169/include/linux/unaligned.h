#ifndef _DRAGOS_R8169_UNALIGNED_H
#define _DRAGOS_R8169_UNALIGNED_H
#include <linux/types.h>
static inline u16 get_unaligned_le16(const void *p) {
    const u8 *b = (const u8 *)p; return (u16)b[0] | ((u16)b[1] << 8);
}
static inline u32 get_unaligned_le32(const void *p) {
    const u8 *b = (const u8 *)p; return (u32)b[0] | ((u32)b[1] << 8) | ((u32)b[2] << 16) | ((u32)b[3] << 24);
}
static inline u64 get_unaligned_le64(const void *p) {
    const u8 *b = (const u8 *)p;
    return (u64)get_unaligned_le32(b) | ((u64)get_unaligned_le32(b + 4) << 32);
}
static inline void put_unaligned_le16(u16 v, void *p) {
    u8 *b = (u8 *)p; b[0] = v & 0xff; b[1] = (v >> 8) & 0xff;
}
static inline void put_unaligned_le32(u32 v, void *p) {
    u8 *b = (u8 *)p; b[0] = v & 0xff; b[1] = (v >> 8) & 0xff; b[2] = (v >> 16) & 0xff; b[3] = (v >> 24) & 0xff;
}
#endif
