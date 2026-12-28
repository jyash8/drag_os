/* Clean-room vmwgfx shim: linux/xarray.h */
#ifndef _VMWGFX_SHIM_LINUX_XARRAY_H
#define _VMWGFX_SHIM_LINUX_XARRAY_H

#include <linux/types.h>
#include <linux/idr.h>

struct xarray {
    struct idr idr;
};

#define DEFINE_XARRAY(name) struct xarray name = { { 0 } }
#define XA_FLAGS_ALLOC 1
#define xa_init(xa) idr_init(&(xa)->idr)
#define xa_init_flags(xa, flags) idr_init(&(xa)->idr)
#define xa_destroy(xa) idr_destroy(&(xa)->idr)
#define xa_load(xa, index) idr_find(&(xa)->idr, (unsigned long)(index))
#define xa_erase(xa, index) (idr_remove(&(xa)->idr, (unsigned long)(index)), NULL)
#define xa_store(xa, index, entry, gfp) (NULL)
#define xa_empty(xa) idr_is_empty(&(xa)->idr)
#define xa_for_each(xa, index, entry) for ((index) = 0, (entry) = NULL; 0; )

#endif
