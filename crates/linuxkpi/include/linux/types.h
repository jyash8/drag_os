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

#endif /* _DRAGOS_LINUXKPI_LINUX_TYPES_H_ */
