/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Miscellaneous macros and declarations drivers include everywhere,
 * written from the public Linux kernel API surface. No upstream
 * kernel source text is reproduced. Everything here is plain C89/C95
 * (no GNU statement expressions, no typeof) so the header stays
 * usable by any freestanding C compiler the kernel build adopts.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_KERNEL_H_
#define _DRAGOS_LINUXKPI_LINUX_KERNEL_H_

#include <linux/types.h>
#include <stddef.h>

/*
 * container_of - recover the enclosing structure from a pointer to
 * one of its members. The pointer must address the named member of a
 * live object of the given type (same contract as Linux).
 */
#define container_of(ptr, type, member) \
	((type *)((char *)(ptr) - offsetof(type, member)))

/* Number of elements in a statically sized array. */
#define ARRAY_SIZE(arr) (sizeof(arr) / sizeof((arr)[0]))

/*
 * min/max. NOTE: arguments are evaluated more than once (there is no
 * typeof in C95); pass side-effect-free expressions, as Linux
 * requires of its own min/max users. A typeof-based variant can be
 * revisited once the driver build's exact compiler mode is pinned.
 */
#define min(a, b) ((a) < (b) ? (a) : (b))
#define max(a, b) ((a) > (b) ? (a) : (b))

/*
 * Typed variants and the bit/rounding helpers stock drivers use
 * (public Linux API surface). NOTE: like min/max above, the typed
 * variants evaluate their arguments more than once; pass
 * side-effect-free expressions, as Linux requires. Guarded so a
 * driver's own definition wins.
 */
#ifndef min_t
#define min_t(type, a, b)	((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#ifndef WARN_ON_ONCE
#define WARN_ON_ONCE(cond) WARN_ON(cond)
#endif
#endif
#ifndef max_t
#define max_t(type, a, b)	((type)(a) > (type)(b) ? (type)(a) : (type)(b))
#endif
#ifndef clamp
#define clamp(val, lo, hi)	min(max((val), (lo)), (hi))
#endif
#ifndef clamp_t
#define clamp_t(type, val, lo, hi)	min_t(type, max_t(type, (val), (lo)), (hi))
#endif

#ifndef U8_MAX
#define U8_MAX	((u8)~0U)
#define U16_MAX	((u16)~0U)
#define U32_MAX	((u32)~0U)
#define U64_MAX	((u64)~0ULL)
#define S32_MAX	((s32)(U32_MAX >> 1))
#endif

#ifndef BITS_PER_LONG
#define BITS_PER_LONG	64
#endif
#ifndef BIT
#define BIT(nr)		(1UL << (nr))
#endif
#ifndef BIT_ULL
#define BIT_ULL(nr)	(1ULL << (nr))
#endif
#ifndef GENMASK
#define GENMASK(h, l) \
	(((~0UL) << (l)) & (~0UL >> (BITS_PER_LONG - 1 - (h))))
#endif

#ifndef ALIGN
#define ALIGN(x, a)	(((x) + ((a) - 1)) & ~((a) - 1))
#endif
#ifndef IS_ALIGNED
#define IS_ALIGNED(x, a)	(((x) & ((a) - 1)) == 0)
#endif
#ifndef round_up
#define round_up(x, y)	((((x) - 1) | ((y) - 1)) + 1)
#endif
#ifndef round_down
#define round_down(x, y)	((x) & ~((y) - 1))
#endif
#ifndef DIV_ROUND_UP
#define DIV_ROUND_UP(n, d)	(((n) + (d) - 1) / (d))
#endif
#ifndef upper_32_bits
#define upper_32_bits(n)	((u32)(((n) >> 16) >> 16))
#endif
#ifndef lower_32_bits
#define lower_32_bits(n)	((u32)((n) & 0xffffffff))
#endif

/*
 * Memory barriers (public Linux API surface from <asm/barrier.h>).
 * x86 uses full fences for mb()/smp_mb(); the acquire/release variants
 * and the compiler barrier are mapped to the strongest portable form
 * here (__sync_synchronize for hardware ordering, an empty asm with a
 * memory clobber for compiler-only ordering). Stronger than needed is
 * always correct.
 */
#ifndef barrier
#define barrier()	__asm__ __volatile__("" ::: "memory")
#endif
#ifndef mb
#define mb()		__sync_synchronize()
#endif
#ifndef rmb
#define rmb()		__sync_synchronize()
#endif
#ifndef wmb
#define wmb()		__sync_synchronize()
#endif
#ifndef smp_mb
#define smp_mb()	mb()
#endif
#ifndef smp_rmb
#define smp_rmb()	rmb()
#endif
#ifndef smp_wmb
#define smp_wmb()	wmb()
#endif
#ifndef dma_rmb
#define dma_rmb()	rmb()
#endif
#ifndef dma_wmb
#define dma_wmb()	wmb()
#endif

#if defined(__GNUC__) || defined(__clang__)
#define likely(x)	__builtin_expect(!!(x), 1)
#define unlikely(x)	__builtin_expect(!!(x), 0)
#else
#define likely(x)	(x)
#define unlikely(x)	(x)
#endif

/* printk() log-level prefixes (public values, part of the format
 * string a driver passes to printk). */
#define KERN_EMERG	"<0>"
#define KERN_ALERT	"<1>"
#define KERN_CRIT	"<2>"
#define KERN_ERR	"<3>"
#define KERN_WARNING	"<4>"
#define KERN_NOTICE	"<5>"
#define KERN_INFO	"<6>"
#define KERN_DEBUG	"<7>"

/*
 * Kernel-side print entry point (declared here; the kernel provides
 * the definition at integration, forwarding to the same single hook
 * the Rust linuxkpi crate uses). Returns a byte count, as Linux does.
 */
int printk(const char *fmt, ...);

/* Busy-wait delays (kernel.h; kernel-side definitions forward to
 * the kpi_udelay/kpi_mdelay hooks). Order-of-magnitude timing only
 * until TSC calibration lands — see kernel hooks.rs. */
void udelay(unsigned int usec);
void mdelay(unsigned int msec);

/* Sleep-shaped delays (kernel.h). msleep parks the calling thread when
 * it can (real sleep, no CPU burn); usleep_range busy-waits at least
 * `min` microseconds (atomic-context legal; `max` is ignored). Both fall
 * back to busy-waiting with a warning in atomic context instead of
 * BUGging, as Linux would. See crates/kernel/src/linuxkpi/hooks.rs. */
void msleep(unsigned int msecs);
void usleep_range(unsigned long min, unsigned long max);

/*
 * BUG_ON / WARN_ON backends, provided by the kernel at integration.
 * kpi_bug_on must not return (panic / halt). kpi_warn_on returns its
 * condition argument so WARN_ON can be used as a value.
 */
void kpi_bug_on(int condition, const char *file, int line, const char *expr);
int kpi_warn_on(int condition, const char *file, int line, const char *expr);

#define BUG_ON(condition) \
	kpi_bug_on(!!(condition), __FILE__, __LINE__, #condition)

#define WARN_ON(condition) \
	kpi_warn_on(!!(condition), __FILE__, __LINE__, #condition)

#endif /* _DRAGOS_LINUXKPI_LINUX_KERNEL_H_ */
