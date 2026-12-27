#ifndef _DRAGOS_LINUX_IOSYS_MAP_H
#define _DRAGOS_LINUX_IOSYS_MAP_H
#include <linux/types.h>
struct iosys_map {
    union {
        void *vaddr_iomem;
        void *vaddr;
    };
    bool is_iomem;
};
static inline bool iosys_map_is_null(const struct iosys_map *map) { return map->vaddr == NULL; }
static inline void iosys_map_clear(struct iosys_map *map) { map->vaddr = NULL; map->is_iomem = false; }
#endif
