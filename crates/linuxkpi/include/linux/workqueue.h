/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Workqueue declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * SKELETON ONLY: struct work_struct below carries just the handler
 * pointer INIT_WORK sets plus a kernel-owned queueing word, and
 * struct workqueue_struct is an opaque kernel-side object. The
 * queueing/flushing entry points are DECLARED ONLY: scheduling
 * itself (worker execution on the kernel's deferred-work/kthread
 * primitive) is kernel-side work that has not landed yet, so code
 * calling them fails at link time rather than pretending work ran.
 * Delayed work (delayed_work/queue_delayed_work) is intentionally
 * not declared yet: it needs the timer implementation (timer.h)
 * first and lands with it.
 *
 * Context rules (AGENTS.md sections 1-2), stated now so early ports
 * are written correctly: queue_work may be called from IRQ or timer
 * context; work handlers eventually run in process context and may
 * sleep there. Flushing is a sleeping operation and must NEVER be
 * called while holding a spinlock, FRAME_ALLOCATOR, or
 * process.lock(), or from IRQ context (section 1 corollary).
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_WORKQUEUE_H_
#define _DRAGOS_LINUXKPI_LINUX_WORKQUEUE_H_

#include <linux/types.h>

struct work_struct;

typedef void (*work_func_t)(struct work_struct *work);

/*
 * Opaque queue object: identity/state are owned by the kernel-side
 * implementation; drivers must not read or write `flags`.
 */
struct workqueue_struct {
	unsigned int flags;
};

/*
 * A unit of deferred work. `func` is set by INIT_WORK/DECLARE_WORK;
 * `pending` is kernel-owned queueing state (zeroed by the
 * initialisers) and must not be touched by drivers.
 */
struct work_struct {
	work_func_t func;
	unsigned int pending;
};

/* Statically initialise a work item with handler `function`. */
#define DECLARE_WORK(name, function) \
	struct work_struct name = { (function), 0 }

/* (Re)initialise `work` with handler `function`. */
#define INIT_WORK(work, function) do { \
	(work)->func = (function); \
	(work)->pending = 0; \
} while (0)

/* The global default workqueue (defined kernel-side; link-loud
 * until the workqueue implementation lands). */
extern struct workqueue_struct *system_wq;

/*
 * Queue `work` on `wq` to run later in process context. Returns
 * true if the work was newly queued, false if it was already
 * pending. Declared only at this stage (see header comment).
 */
bool queue_work(struct workqueue_struct *wq, struct work_struct *work);

/* Queue `work` on the global system workqueue. */
#define schedule_work(work) queue_work(system_wq, (work))

/*
 * Wait until `work` has finished running (sleeping operation; see
 * the context rules above). Declared only at this stage.
 */
void flush_work(struct work_struct *work);

static inline bool cancel_work(struct work_struct *w) { (void)w; return false; }
static inline bool cancel_work_sync(struct work_struct *w) { (void)w; return false; }
#endif /* _DRAGOS_LINUXKPI_LINUX_WORKQUEUE_H_ */
