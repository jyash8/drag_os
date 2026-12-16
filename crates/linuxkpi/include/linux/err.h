/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Error-pointer helpers written from the public Linux kernel API
 * surface (`include/linux/err.h`). No upstream kernel source text is
 * reproduced.
 *
 * Contract (same as Linux): a pointer in the top 4095 values of the
 * address space is an encoded negative errno, never a valid object.
 * IS_ERR/PTR_ERR are the only legal way to inspect one; ERR_PTR is the
 * only legal way to produce one.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_ERR_H_
#define _DRAGOS_LINUXKPI_LINUX_ERR_H_

#include <linux/types.h>

#define MAX_ERRNO	4095

#define IS_ERR_VALUE(x) ((unsigned long)(x) >= (unsigned long)-MAX_ERRNO)

static __inline__ void *ERR_PTR(long error)
{
	return (void *)error;
}

static __inline__ long PTR_ERR(const void *ptr)
{
	return (long)ptr;
}

static __inline__ bool IS_ERR(const void *ptr)
{
	return IS_ERR_VALUE((unsigned long)ptr);
}

static __inline__ bool IS_ERR_OR_NULL(const void *ptr)
{
	return !ptr || IS_ERR(ptr);
}

static __inline__ void *ERR_CAST(const void *ptr)
{
	return (void *)ptr;
}

static __inline__ int PTR_ERR_OR_ZERO(const void *ptr)
{
	return IS_ERR(ptr) ? (int)PTR_ERR(ptr) : 0;
}

#endif /* _DRAGOS_LINUXKPI_LINUX_ERR_H_ */
