/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Bit operations over unsigned long words. Generic C implementations (the
 * kernel's own <asm/bitops.h> on x86 is the same set); no architecture
 * assembly is needed for the driver's uses (set_bit/clear_bit/test_bit on
 * the adapter's state word, fls for ring sizing).
 */
#ifndef _DRAGOS_KPI_LINUX_BITOPS_H_
#define _DRAGOS_KPI_LINUX_BITOPS_H_

#include <linux/types.h>
#include <linux/kernel.h>

#ifndef BITS_PER_BYTE
#define BITS_PER_BYTE	8
#endif
#ifndef BITS_PER_TYPE
#define BITS_PER_TYPE(type) (sizeof(type) * BITS_PER_BYTE)
#endif
#ifndef BITS_TO_LONGS
#define BITS_TO_LONGS(nr)	DIV_ROUND_UP(nr, BITS_PER_TYPE(long))
#endif
#ifndef BIT_MASK
#define BIT_MASK(nr)		(1UL << ((nr) % BITS_PER_LONG))
#endif
#ifndef BIT_WORD
#define BIT_WORD(nr)		((nr) / BITS_PER_LONG)
#endif

static __inline__ int test_bit(unsigned int nr, const volatile unsigned long *addr)
{
	return 1UL & (addr[BIT_WORD(nr)] >> (nr & (BITS_PER_LONG - 1)));
}

static __inline__ void set_bit(unsigned int nr, volatile unsigned long *addr)
{
	addr[BIT_WORD(nr)] |= BIT_MASK(nr);
}

static __inline__ void clear_bit(unsigned int nr, volatile unsigned long *addr)
{
	addr[BIT_WORD(nr)] &= ~BIT_MASK(nr);
}

static __inline__ void __set_bit(unsigned int nr, volatile unsigned long *addr)
{
	addr[BIT_WORD(nr)] |= BIT_MASK(nr);
}

static __inline__ void __clear_bit(unsigned int nr, volatile unsigned long *addr)
{
	addr[BIT_WORD(nr)] &= ~BIT_MASK(nr);
}

static __inline__ int __test_bit(unsigned int nr, const volatile unsigned long *addr)
{
	return test_bit(nr, addr);
}

static __inline__ int test_and_set_bit(unsigned int nr, volatile unsigned long *addr)
{
	int old = test_bit(nr, addr);
	set_bit(nr, addr);
	return old;
}

static __inline__ int test_and_clear_bit(unsigned int nr, volatile unsigned long *addr)
{
	int old = test_bit(nr, addr);
	clear_bit(nr, addr);
	return old;
}

/* Find the first set bit; the driver only uses it over small words. */
static __inline__ unsigned long find_first_bit(const unsigned long *addr,
					       unsigned long size)
{
	unsigned long i;

	for (i = 0; i < size; i++)
		if (test_bit((unsigned int)i, addr))
			return i;
	return size;
}

static __inline__ unsigned long find_next_bit(const unsigned long *addr,
					      unsigned long size,
					      unsigned long offset)
{
	unsigned long i;

	for (i = offset; i < size; i++)
		if (test_bit((unsigned int)i, addr))
			return i;
	return size;
}

#define for_each_set_bit(bit, addr, size) \
	for ((bit) = find_first_bit((addr), (size)); \
	     (bit) < (size); \
	     (bit) = find_next_bit((addr), (size), (bit) + 1))

/* fls/ffs/ffz: 32-bit forms are all the driver needs. */
static __inline__ int fls(unsigned int x)
{
	return x ? 32 - __builtin_clz(x) : 0;
}

static __inline__ int ffs(int x)
{
	return __builtin_ffs(x);
}

static __inline__ unsigned long __ffs(unsigned long word)
{
	return (unsigned long)__builtin_ctzl(word);
}

static __inline__ int ffz(unsigned long word)
{
	return __builtin_ctzl(~word);
}

static __inline__ unsigned int hweight32(unsigned int w)
{
	return (unsigned int)__builtin_popcount(w);
}

static __inline__ u32 rol32(u32 word, unsigned int shift)
{
	return (word << (shift & 31)) | (word >> ((-shift) & 31));
}

static __inline__ u32 ror32(u32 word, unsigned int shift)
{
	return (word >> (shift & 31)) | (word << ((-shift) & 31));
}

#endif /* _DRAGOS_KPI_LINUX_BITOPS_H_ */
