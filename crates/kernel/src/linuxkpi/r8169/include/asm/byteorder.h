/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * x86_64 is little-endian. The canonical DragOS linux/types.h does not
 * define the endian-annotated integer types yet, so they are provided
 * here behind a private marker; the conversion helpers are the standard
 * Linux little-endian set the driver names.
 */
#ifndef _DRAGOS_KPI_ASM_BYTEORDER_H_
#define _DRAGOS_KPI_ASM_BYTEORDER_H_

#include <linux/types.h>

#define __LITTLE_ENDIAN 1234
#define __BIG_ENDIAN	4321
#define __PAGE_OFFSET	0
#define __BYTE_ORDER	__LITTLE_ENDIAN

/* Bitfield byte order for the wire-header structs (ip.h, tcp.h, ...). */
#ifndef __LITTLE_ENDIAN_BITFIELD
#define __LITTLE_ENDIAN_BITFIELD 1
#endif

#ifndef __bitwise
#define __bitwise
#endif

#ifndef __DRAGOS_KPI_ENDIAN_TYPES
#define __DRAGOS_KPI_ENDIAN_TYPES
typedef u16 __bitwise __le16;
typedef u16 __bitwise __be16;
typedef u32 __bitwise __le32;
typedef u32 __bitwise __be32;
typedef u64 __bitwise __le64;
typedef u64 __bitwise __be64;
#endif

/* Byte swaps (public Linux helpers). */
#define ___constant_swab16(x) ((u16)__builtin_bswap16((u16)(x)))
#define ___constant_swab32(x) ((u32)__builtin_bswap32((u32)(x)))
#define ___constant_swab64(x) ((u64)__builtin_bswap64((u64)(x)))

static __inline__ u16 swab16(u16 x) { return __builtin_bswap16(x); }
static __inline__ u32 swab32(u32 x) { return __builtin_bswap32(x); }
static __inline__ u64 swab64(u64 x) { return __builtin_bswap64(x); }

/* Little-endian conversions: identity on this architecture. */
#define cpu_to_le16(x)	((__le16)(u16)(x))
#define cpu_to_le32(x)	((__le32)(u32)(x))
#define cpu_to_le64(x)	((__le64)(u64)(x))
#define le16_to_cpu(x)	((u16)(__force __le16)(x))
#define le32_to_cpu(x)	((u32)(__force __le32)(x))
#define le64_to_cpu(x)	((u64)(__force __le64)(x))

/* Big-endian conversions: byte swap on little-endian. */
#define cpu_to_be16(x)	((__be16)__builtin_bswap16((u16)(x)))
#define cpu_to_be32(x)	((__be32)__builtin_bswap32((u32)(x)))
#define cpu_to_be64(x)	((__be64)__builtin_bswap64((u64)(x)))
#define be16_to_cpu(x)	((u16)__builtin_bswap16((u16)(__force __be16)(x)))
#define be32_to_cpu(x)	((u32)__builtin_bswap32((u32)(__force __be32)(x)))
#define be64_to_cpu(x)	((u64)__builtin_bswap64((u64)(__force __be64)(x)))

/* In-place variants (pointer argument), as Linux defines them. */
#define le16_to_cpus(p)		do { } while (0)
#define le32_to_cpus(p)		do { } while (0)
#define le64_to_cpus(p)		do { } while (0)
#define cpu_to_le16s(p)		do { } while (0)
#define cpu_to_le32s(p)		do { } while (0)
#define cpu_to_le64s(p)		do { } while (0)
#define be16_to_cpus(p)		do { *(p) = swab16(*(p)); } while (0)
#define be32_to_cpus(p)		do { *(p) = swab32(*(p)); } while (0)
#define be64_to_cpus(p)		do { *(p) = swab64(*(p)); } while (0)
#define cpu_to_be16s(p)		do { *(p) = swab16(*(p)); } while (0)
#define cpu_to_be32s(p)		do { *(p) = swab32(*(p)); } while (0)
#define cpu_to_be64s(p)		do { *(p) = swab64(*(p)); } while (0)

/* Network byte order (big-endian on the wire). */
#define htons(x)	cpu_to_be16(x)
#define ntohs(x)	be16_to_cpu(x)
#define htonl(x)	cpu_to_be32(x)
#define ntohl(x)	be32_to_cpu(x)
#define __constant_htons(x) ((__be16)___constant_swab16((u16)(x)))

#endif /* _DRAGOS_KPI_ASM_BYTEORDER_H_ */
