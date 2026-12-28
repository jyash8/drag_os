/* Clean-room DragOS LinuxKPI header: drm/ttm/ttm_placement.h */
#ifndef _DRAGOS_TTM_PLACEMENT_H
#define _DRAGOS_TTM_PLACEMENT_H

#include <linux/types.h>

#define TTM_PL_SYSTEM 0
#define TTM_PL_TT     1
#define TTM_PL_VRAM   2
#define TTM_PL_PRIV   3
#define TTM_NUM_MEM_TYPES 8

#define TTM_PL_FLAG_CONTIGUOUS (1U << 0)
#define TTM_PL_FLAG_TOPDOWN    (1U << 1)
#define TTM_PL_FLAG_DESIRED    (1U << 2)
#define TTM_PL_FLAG_FALLBACK   (1U << 3)

struct ttm_place {
    u32 fpfn;
    u32 lpfn;
    u32 mem_type;
    u32 flags;
};

struct ttm_placement {
    unsigned int num_placement;
    u32 _pad;
    const struct ttm_place *placement;
};

_Static_assert(sizeof(struct ttm_place) == 16, "ttm_place size mismatch");
_Static_assert(sizeof(struct ttm_placement) == 16, "ttm_placement size mismatch");

#endif /* _DRAGOS_TTM_PLACEMENT_H */
