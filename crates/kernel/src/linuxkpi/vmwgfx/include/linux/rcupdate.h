/* Clean-room vmwgfx shim: linux/rcupdate.h */
#ifndef _VMWGFX_SHIM_LINUX_RCUPDATE_H
#define _VMWGFX_SHIM_LINUX_RCUPDATE_H

#include <linux/types.h>

struct rcu_head {
    struct rcu_head *next;
    void (*func)(struct rcu_head *head);
};

#define rcu_dereference(p) (p)
#define rcu_dereference_protected(p, c) (p)
#define rcu_assign_pointer(p, v) ((p) = (v))
#define rcu_read_lock()   do {} while (0)
#define rcu_read_unlock() do {} while (0)
#define synchronize_rcu() do {} while (0)
#define kfree_rcu(ptr, rhf) kfree(ptr)

#endif
