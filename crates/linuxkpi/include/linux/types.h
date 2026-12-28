/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Written from the public Linux kernel API surface to describe the
 * types drivers name. No upstream kernel source text is reproduced.
 * Layouts that cross the Rust/C boundary are provisional until pinned
 * with static asserts at integration (see ../README.md).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_TYPES_H_
#define _DRAGOS_LINUXKPI_LINUX_TYPES_H_

#include <stddef.h>

typedef unsigned char	u8;
typedef unsigned short	u16;
typedef unsigned int	u32;
typedef unsigned long long u64;

typedef signed char	s8;
typedef short		s16;
typedef int		s32;
typedef long long	s64;

/* Bus address for DMA. On DragOS (x86_64, no IOMMU in v1) a DMA
 * address is a physical address; the type exists so drivers never
 * hard-code that assumption. */
typedef u64		dma_addr_t;

/* Physical address / resource size (x86_64: both 64-bit). */
typedef u64		phys_addr_t;
typedef u64		resource_size_t;

/* Allocation flags word (see slab.h for the GFP_* constants). */
typedef unsigned int	gfp_t;

/*
 * bool/true/false: keywords in C23 and C++, macros via <stdbool.h>
 * in C99-C17. Only provide the typedef fallback for older modes
 * that have neither.
 */
#if !defined(__cplusplus) && !defined(bool) && \
    !(defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 202311L))
typedef unsigned char	bool;
#define true	1
#define false	0
#endif

/*
 * Compiler annotations stock Linux sources assume are already defined
 * (public Linux API surface; upstream splits these over
 * compiler_types.h / compiler_attributes.h). They are all empty or
 * plain GCC/Clang attributes here: the address-space and lifetime
 * annotations (__iomem, __user, __init, ...) carry no code-generation
 * meaning on this kernel, and the attribute ones expand to the
 * standard attribute syntax the KPI driver build's compiler accepts.
 * Guarded individually so a driver that defines its own keeps it.
 */
#ifndef __iomem
#define __iomem
#endif
#ifndef __user
#define __user
#endif
#ifndef __kernel
#define __kernel
#endif
#ifndef __force
#define __force
#endif
#ifndef __init
#define __init
#endif
#ifndef __exit
#define __exit
#endif
#ifndef __initdata
#define __initdata
#endif
#ifndef __must_check
#define __must_check
#endif
#ifndef __maybe_unused
#define __maybe_unused	__attribute__((unused))
#endif
#ifndef __always_inline
#define __always_inline	inline __attribute__((always_inline))
#endif
#ifndef __packed
#define __packed	__attribute__((packed))
#endif
#ifndef __aligned
#define __aligned(x)	__attribute__((aligned(x)))
#endif
#ifndef __printf
#define __printf(a, b)	__attribute__((format(printf, a, b)))
#endif
#ifndef __scanf
#define __scanf(a, b)	__attribute__((format(scanf, a, b)))
#endif
#ifndef __attribute_const__
#define __attribute_const__	__attribute__((const))
#endif
#ifndef __noreturn
#define __noreturn	__attribute__((noreturn))
#endif
#ifndef __weak
#define __weak		__attribute__((weak))
#endif
#ifndef noinline
#define noinline	__attribute__((noinline))
#endif
#ifndef __acquires
#define __acquires(x)
#endif
#ifndef __releases
#define __releases(x)
#endif
#ifndef __cond_lock
#define __cond_lock(x, c)	(c)
#endif
#ifndef __rcu
#define __rcu
#endif
#ifndef __private
#define __private
#endif

#ifndef __DRAGOS_LINUX_INT_TYPES
#define __DRAGOS_LINUX_INT_TYPES
typedef u8  __u8;
typedef u16 __u16;
typedef u32 __u32;
typedef u64 __u64;
typedef s8  __s8;
typedef s16 __s16;
typedef s32 __s32;
typedef s64 __s64;
typedef u16 __le16;
typedef u32 __le32;
typedef u64 __le64;
typedef u16 __be16;
typedef u32 __be32;
typedef u64 __be64;
typedef __u16 __sum16;
typedef __u32 __wsum;
#endif
#endif /* _DRAGOS_LINUXKPI_LINUX_TYPES_H_ */
