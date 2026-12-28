/* Clean-room vmwgfx shim: asm/hypervisor.h */
#ifndef _VMWGFX_SHIM_ASM_HYPERVISOR_H
#define _VMWGFX_SHIM_ASM_HYPERVISOR_H

#include <linux/types.h>

enum x86_hypervisor_type {
    X86_HYPER_NATIVE = 0,
    X86_HYPER_VMWARE = 1,
    X86_HYPER_KVM = 2,
};

static inline bool hypervisor_is_type(enum x86_hypervisor_type t) { (void)t; return false; }

#endif
