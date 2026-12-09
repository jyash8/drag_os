/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Mutex declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * Semantics caveat (foundation stage): these are declarations only.
 * A Linux mutex is a *sleeping* lock; the kernel-side implementation
 * (wait-queue parking with a sleepable-context assert) does not exist
 * yet, and mutex_lock must never be called while holding a spinlock
 * or in IRQ context (kernel lock-ordering invariant, AGENTS.md
 * section 1). mutex_trylock must return 0 immediately when contended
 * rather than parking.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_MUTEX_H_
#define _DRAGOS_LINUXKPI_LINUX_MUTEX_H_

#include <linux/types.h>

/*
 * Placeholder layout: a single state word, mirroring the Rust
 * KpiMutex in the linuxkpi crate. UNPINNED until integration adds
 * static asserts on both sides; drivers must not touch `locked`.
 */
struct mutex {
	unsigned int locked;
};

void mutex_init(struct mutex *lock);
void mutex_lock(struct mutex *lock);
void mutex_unlock(struct mutex *lock);
int mutex_trylock(struct mutex *lock);

#endif /* _DRAGOS_LINUXKPI_LINUX_MUTEX_H_ */
