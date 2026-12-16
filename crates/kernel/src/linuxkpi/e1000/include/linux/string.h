/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Freestanding string/memory declarations. The definitions are the
 * kernel's own (compiler builtins may satisfy some at link time); this
 * header only makes the names visible to the driver.
 */
#ifndef _DRAGOS_KPI_LINUX_STRING_H_
#define _DRAGOS_KPI_LINUX_STRING_H_

#include <linux/types.h>
#include <stddef.h>

void *memcpy(void *dest, const void *src, size_t count);
void *memmove(void *dest, const void *src, size_t count);
void *memset(void *s, int c, size_t count);
int memcmp(const void *cs, const void *ct, size_t count);
void *memchr(const void *s, int c, size_t count);

size_t strlen(const char *s);
char *strcpy(char *dest, const char *src);
char *strncpy(char *dest, const char *src, size_t count);
char *strcat(char *dest, const char *src);
int strcmp(const char *cs, const char *ct);
int strncmp(const char *cs, const char *ct, size_t count);
char *strchr(const char *s, int c);
long strscpy(char *dest, const char *src, size_t count);

/* The canonical KPI <linux/slab.h> already declares kmemdup/kstrdup. */
#endif /* _DRAGOS_KPI_LINUX_STRING_H_ */
