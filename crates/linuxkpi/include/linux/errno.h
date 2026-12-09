/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Linux errno *numbers* are a stable public ABI (the asm-generic
 * values); this header lists, by number, the subset a foundation-stage
 * driver or shim needs. Kernel-internal code returns the *negative*
 * of these values, as Linux does. Unimplemented hooks must fail with
 * -ENOSYS (or the specific -EOPNOTSUPP where documented) rather than
 * pretending to succeed.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_ERRNO_H_
#define _DRAGOS_LINUXKPI_LINUX_ERRNO_H_

#define EPERM		1	/* Operation not permitted */
#define ENOENT		2	/* No such file or directory */
#define EINTR		4	/* Interrupted system call */
#define EIO		5	/* I/O error */
#define ENXIO		6	/* No such device or address */
#define EAGAIN		11	/* Resource temporarily unavailable */
#define ENOMEM		12	/* Cannot allocate memory */
#define EACCES		13	/* Permission denied */
#define EFAULT		14	/* Bad address */
#define EBUSY		16	/* Device or resource busy */
#define EEXIST		17	/* File exists */
#define ENODEV		19	/* No such device */
#define ENOTDIR		20	/* Not a directory */
#define EINVAL		22	/* Invalid argument */
#define ENOSPC		28	/* No space left on device */
#define EPIPE		32	/* Broken pipe */
#define ERANGE		34	/* Numerical result out of range */
#define ENOSYS		38	/* Function not implemented */
#define ELOOP		40	/* Too many levels of symbolic links */
#define EOVERFLOW	75	/* Value too large for defined data type */
#define EOPNOTSUPP	95	/* Operation not supported on transport endpoint */
#define ENOTSUP		EOPNOTSUPP

#endif /* _DRAGOS_LINUXKPI_LINUX_ERRNO_H_ */
