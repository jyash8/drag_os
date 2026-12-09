/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Timer declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: struct timer_list below carries the callback,
 * expiry, callback data and flags word a driver sets up; the
 * timer queue itself is kernel-side. timer_setup/mod_timer/
 * del_timer are DECLARED ONLY until the kernel-side implementation
 * lands (link-loud rather than pretending a timer fired).
 *
 * Tick-rate honesty: `expires` values are in jiffies units, and
 * this header deliberately defines NO tick rate (no HZ, no
 * msecs_to_jiffies family): the kernel's LAPIC calibration is a
 * stub (AGENTS.md section 7), so a conversion constant declared
 * here would be invented. Millisecond-to-expiry conversion lands
 * with the calibrated tick; until then drivers must take expiries
 * from jiffies arithmetic the kernel side provides, not guess a
 * rate.
 *
 * Callback context (support-list section 4): callbacks run in
 * atomic, tick/IRQ-adjacent context. They may only re-arm timers,
 * queue work, and do atomic stores - never sleep, never take a
 * sleeping mutex, and never take process.lock()/mm_lock
 * (AGENTS.md section 1 corollary). del_timer does not wait for a
 * callback that is already running; the sleeping variant
 * (del_timer_sync) is intentionally not declared yet, as it needs
 * the wait-queue implementation to define its semantics.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_TIMER_H_
#define _DRAGOS_LINUXKPI_LINUX_TIMER_H_

#include <linux/kernel.h>
#include <linux/types.h>

/* Kernel tick counter (declared; defined kernel-side). Increments
 * at the kernel's tick rate, which is uncalibrated - see above. */
extern volatile unsigned long jiffies;

/*
 * A pending callback scheduled for a jiffies expiry. `function`
 * receives the timer itself; recover the enclosing driver object
 * with from_timer(). `data` and `flags` are set up via
 * timer_setup(); drivers must not otherwise rely on their layout
 * (skeleton, unpinned).
 */
struct timer_list {
	void (*function)(struct timer_list *timer);
	unsigned long expires;
	unsigned long data;
	unsigned int flags;
};

/* Statically initialise a timer with callback `function`. */
#define DEFINE_TIMER(name, function) \
	struct timer_list name = { (function), 0, 0, 0 }

/*
 * Recover the enclosing structure from a pointer to its timer_list
 * member (container_of, from kernel.h). Same contract as
 * container_of: the pointer must address the named member of a
 * live object of the given type.
 */
#define from_timer(ptr, type, member) container_of(ptr, type, member)

/*
 * Initialise `timer` with callback `function`. Only flags == 0 is
 * defined at this stage; other flag values are reserved until the
 * implementation defines them. Declared only (see above).
 */
void timer_setup(struct timer_list *timer,
		 void (*function)(struct timer_list *timer),
		 unsigned int flags);

/*
 * (Re)arm `timer` to fire at jiffies time `expires`. Declared
 * only; the return-value convention is pinned with the kernel-side
 * implementation.
 */
int mod_timer(struct timer_list *timer, unsigned long expires);

/*
 * Cancel `timer` if pending. Does not wait for a callback already
 * running (see header comment). Declared only.
 */
int del_timer(struct timer_list *timer);

#endif /* _DRAGOS_LINUXKPI_LINUX_TIMER_H_ */
