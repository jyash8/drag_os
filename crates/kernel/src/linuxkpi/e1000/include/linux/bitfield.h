/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Bitfield pack/extract helpers (public <linux/bitfield.h> API).
 */
#ifndef _DRAGOS_KPI_LINUX_BITFIELD_H_
#define _DRAGOS_KPI_LINUX_BITFIELD_H_

#include <linux/types.h>
#include <linux/bitops.h>

#define __bf_shf(x) (__builtin_ffsll((unsigned long long)(x)) - 1)

#define FIELD_MAX(_mask) \
	((typeof(_mask))(~(unsigned long long)(_mask) >> __bf_shf(_mask)))

#define FIELD_PREP(_mask, _val) \
	(((typeof(_mask))(_val) << __bf_shf(_mask)) & (_mask))

#define FIELD_GET(_mask, _reg) \
	((typeof(_mask))(((_reg) & (_mask)) >> __bf_shf(_mask)))

#define FIELD_FIT(_mask, _val) \
	(!((((unsigned long long)(_val)) << __bf_shf(_mask)) >> __bf_shf(_mask) ^ \
	   ((unsigned long long)(_val))))

#endif /* _DRAGOS_KPI_LINUX_BITFIELD_H_ */
