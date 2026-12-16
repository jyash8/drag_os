/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * This header only fills what the canonical DragOS KPI headers
 * (crates/linuxkpi/include) do not provide yet. The vendored driver in
 * ../linux-src is never edited; everything here is ours.
 */
#ifndef _DRAGOS_KPI_LINUX_STDDEF_H_
#define _DRAGOS_KPI_LINUX_STDDEF_H_

#include <stddef.h>

#ifndef __same_type
#define __same_type(a, b) __builtin_types_compatible_p(typeof(a), typeof(b))
#endif
#ifndef is_signed_type
#define is_signed_type(type) (((type)(-1)) < (type)1)
#endif

#endif /* _DRAGOS_KPI_LINUX_STDDEF_H_ */
