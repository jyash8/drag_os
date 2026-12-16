/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Spinlock declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * DragOS semantics note: DragOS spinlocks already mask interrupts on
 * acquire and restore the prior interrupt state on release, which is
 * exactly spin_lock_irqsave semantics. Plain spin_lock therefore maps
 * onto the same primitive; there is no separate bottom-half concept.
 * Every KPI spinlock must be assigned a class in the kernel's total
 * lock order at integration time (AGENTS.md section 1).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_SPINLOCK_H_
#define _DRAGOS_LINUXKPI_LINUX_SPINLOCK_H_

#include <linux/types.h>

/*
 * Placeholder layout: a single state word, mirroring the Rust
 * KpiSpinLock in the linuxkpi crate. UNPINNED until integration adds
 * static asserts on both sides; drivers must not touch `state`.
 */
typedef struct spinlock {
	unsigned int state;
} spinlock_t;

/* Zero-initialised (unlocked) lock, for static DEFINE_SPINLOCK use. */
#define DEFINE_SPINLOCK(name) spinlock_t name = { 0 }

void spin_lock_init(spinlock_t *lock);
void spin_lock(spinlock_t *lock);
void spin_unlock(spinlock_t *lock);
int spin_trylock(spinlock_t *lock);

/* Returns an opaque flags word consumed by spin_unlock_irqrestore. */
unsigned long spin_lock_irqsave(spinlock_t *lock);
void spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags);
unsigned long kpi_spin_lock_irqsave(spinlock_t *lock);
void kpi_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags);

/*
 * Linux-form source compatibility: upstream drivers write the 2-arg
 * `spin_lock_irqsave(lock, flags)` (a macro over the flags lvalue),
 * while the DragOS KPI form above is 1-arg returning the word. Accept
 * both arities: the 2-arg form stores into flags and is consumed by the
 * existing 2-arg unlock. The 1-arg form keeps working unchanged.
 */
#define _KPI_SLIS_1(lock) kpi_spin_lock_irqsave(lock)
#define _KPI_SLIS_2(lock, flags) ((flags) = kpi_spin_lock_irqsave(lock))
#define _KPI_SLIS_PICK(_1, _2, NAME, ...) NAME
#define spin_lock_irqsave(...) \
	_KPI_SLIS_PICK(__VA_ARGS__, _KPI_SLIS_2, _KPI_SLIS_1)(__VA_ARGS__)

#endif /* _DRAGOS_LINUXKPI_LINUX_SPINLOCK_H_ */
