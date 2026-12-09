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
