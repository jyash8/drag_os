/* Clean-room vmwgfx shim: linux/mm.h */
#ifndef _VMWGFX_SHIM_LINUX_MM_H
#define _VMWGFX_SHIM_LINUX_MM_H

#include <linux/types.h>
#include <linux/slab.h>
#include <linux/list.h>

#ifndef PAGE_SHIFT
#define PAGE_SHIFT 12
#endif
#ifndef PAGE_SIZE
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#endif
#ifndef PAGE_MASK
#define PAGE_MASK (~(PAGE_SIZE - 1))
#endif
#ifndef PFN_UP
#define PFN_UP(x) (((x) + PAGE_SIZE - 1) >> PAGE_SHIFT)
#endif
#ifndef PFN_DOWN
#define PFN_DOWN(x) ((x) >> PAGE_SHIFT)
#endif
#ifndef PFN_PHYS
#define PFN_PHYS(x) ((phys_addr_t)(x) << PAGE_SHIFT)
#endif
#ifndef PHYS_PFN
#define PHYS_PFN(x) ((unsigned long)((x) >> PAGE_SHIFT))
#endif

struct page {
    unsigned long flags;
    void *private;
    struct list_head lru;
};
struct vm_area_struct;
struct vm_fault;
typedef unsigned int vm_fault_t;
struct vm_operations_struct {
    void (*open)(struct vm_area_struct *area);
    void (*close)(struct vm_area_struct *area);
    vm_fault_t (*fault)(struct vm_fault *vmf);
    vm_fault_t (*pfn_mkwrite)(struct vm_fault *vmf);
    vm_fault_t (*page_mkwrite)(struct vm_fault *vmf);
};
struct vm_area_struct {
    unsigned long vm_start;
    unsigned long vm_end;
    unsigned long vm_flags;
    unsigned long vm_pgoff;
    void *vm_private_data;
    const struct vm_operations_struct *vm_ops;
};
struct vm_fault {
    struct vm_area_struct *vma;
    unsigned long address;
    unsigned long pgoff;
    unsigned int flags;
};
#define VM_FAULT_NOPAGE 0x0100
#define VM_FAULT_SIGBUS 0x0002
#define VM_FAULT_OOM    0x0001

static inline void *page_address(const struct page *p) { return (void *)p; }
static inline unsigned long page_to_pfn(const struct page *p) { return (unsigned long)p >> PAGE_SHIFT; }
static inline phys_addr_t page_to_phys(const struct page *p) { return (phys_addr_t)p; }
static inline struct page *pfn_to_page(unsigned long pfn) { return (struct page *)(pfn << PAGE_SHIFT); }
static inline struct page *alloc_page(gfp_t gfp) { return (struct page *)kzalloc(PAGE_SIZE, gfp); }
static inline void __free_page(struct page *p) { kfree(p); }
static inline void get_page(struct page *p) { (void)p; }
static inline void put_page(struct page *p) { (void)p; }

static inline int is_vmalloc_addr(const void *x) { (void)x; return 0; }
static inline unsigned long vm_mmap_size(void) { return 0; }

#endif
