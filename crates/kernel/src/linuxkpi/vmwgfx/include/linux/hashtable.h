/* Clean-room vmwgfx shim: linux/hashtable.h */
#ifndef _VMWGFX_SHIM_LINUX_HASHTABLE_H
#define _VMWGFX_SHIM_LINUX_HASHTABLE_H

#include <linux/list.h>
#include <linux/types.h>

struct hlist_node {
    struct hlist_node *next, **pprev;
};
struct hlist_head {
    struct hlist_node *first;
};

#define HASH_SIZE(name) (sizeof(name) / sizeof((name)[0]))
#define DEFINE_HASHTABLE(name, bits) \
    struct hlist_head name[1 << (bits)] = { [0 ... ((1 << (bits)) - 1)] = { NULL } }
#define DECLARE_HASHTABLE(name, bits) \
    struct hlist_head name[1 << (bits)]

static inline void __hash_init(struct hlist_head *ht, unsigned int sz) {
    for (unsigned int i = 0; i < sz; i++)
        ht[i].first = NULL;
}
#define hash_init(hashtable) __hash_init(hashtable, HASH_SIZE(hashtable))
#define hash_add(hashtable, node, key) do { (void)(hashtable); (void)(node); (void)(key); } while (0)
#define hash_del(node) do { (void)(node); } while (0)
#define hash_empty(hashtable) (1)
#define hash_for_each_possible(name, obj, member, key) for ((obj) = NULL; 0; )

#endif
