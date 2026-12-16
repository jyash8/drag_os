/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Jiffies arithmetic. The DragOS tick rate is deliberately uncalibrated
 * (the canonical <linux/timer.h> declines to define HZ), so this header
 * provides only the wraparound-safe comparison macros plus the tick
 * counter the canonical timer.h declares; conversion helpers are provided
 * as identity-shaped placeholders that the kernel's calibrated tick would
 * replace, and are marked accordingly.
 */
#ifndef _DRAGOS_KPI_LINUX_JIFFIES_H_
#define _DRAGOS_KPI_LINUX_JIFFIES_H_

#include <linux/timer.h>

/* Wraparound-safe comparisons (public Linux semantics). */
#define time_after(a, b)	((long)((b) - (a)) < 0)
#define time_before(a, b)	time_after(b, a)
#define time_after_eq(a, b)	((long)((a) - (b)) >= 0)
#define time_before_eq(a, b)	time_after_eq(b, a)

#define time_is_before_jiffies(a) time_after(jiffies, (a))
#define time_is_after_jiffies(a)  time_before(jiffies, (a))
#define time_is_before_eq_jiffies(a) time_after_eq(jiffies, (a))
#define time_is_after_eq_jiffies(a)  time_before_eq(jiffies, (a))

/* Tick-rate conversions are uncalibrated on DragOS (see timer.h): these
 * placeholders keep the driver's arithmetic compiling with the tick as the
 * unit. They must be replaced when HZ is pinned. */
#ifndef HZ
#define HZ	1000
#endif
#define msecs_to_jiffies(m)	((unsigned long)(m))
#define usecs_to_jiffies(u)	((unsigned long)DIV_ROUND_UP((u), 1000))
#define jiffies_to_msecs(j)	((unsigned int)(j))
#define jiffies_to_usecs(j)	((unsigned int)(j) * 1000)
#define jiffies_to_clock_t(j)	((unsigned long)(j))
#define MAX_JIFFY_OFFSET	((long)(~0UL >> 1))
#define round_jiffies(j)	((unsigned long)(j))
#define round_jiffies_relative(j) ((unsigned long)(j))

#endif /* _DRAGOS_KPI_LINUX_JIFFIES_H_ */
