/* Clean-room vmwgfx shim: asm/vmware.h
 *
 * Implements the x86_64 VMware hypervisor backdoor port I/O protocol
 * (ports 0x5658 low-bandwidth, 0x5659 high-bandwidth, magic 0x564D5868).
 */
#ifndef _VMWGFX_SHIM_ASM_VMWARE_H
#define _VMWGFX_SHIM_ASM_VMWARE_H

#define VMWARE_HYPERVISOR_PORT    0x5658
#define VMWARE_HYPERVISOR_PORT_HB 0x5659
#define VMWARE_HYPERVISOR_MAGIC   0x564D5868U

#include <linux/types.h>

static inline unsigned long vmware_hypercall1(unsigned int cmd, unsigned long in1) {
    unsigned long eax, ebx, ecx, edx;
    __asm__ __volatile__(
        "inl (%%dx), %%eax"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx)
        : "0"(VMWARE_HYPERVISOR_MAGIC),
          "1"(in1),
          "2"(cmd),
          "3"(VMWARE_HYPERVISOR_PORT)
        : "memory"
    );
    return eax;
}

static inline unsigned long vmware_hypercall5(unsigned int cmd, unsigned long in1,
                                              unsigned long in2, unsigned long in3,
                                              unsigned long in4, u32 *out1) {
    unsigned long eax, ebx, ecx, edx, esi, edi;
    register unsigned long rbp_tmp __asm__("r8") = in4;
    __asm__ __volatile__(
        "xchgq %%rbp, %[rbp_arg]\n\t"
        "inl (%%dx), %%eax\n\t"
        "xchgq %%rbp, %[rbp_arg]"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx), "=S"(esi), "=D"(edi),
          [rbp_arg] "+r"(rbp_tmp)
        : "0"(VMWARE_HYPERVISOR_MAGIC),
          "1"(in1),
          "2"(cmd),
          "3"(VMWARE_HYPERVISOR_PORT),
          "4"(in2),
          "5"(in3)
        : "memory"
    );
    if (out1)
        *out1 = (u32)ebx;
    return eax;
}

static inline unsigned long vmware_hypercall6(unsigned int cmd, unsigned long in1,
                                              unsigned long in2, u32 *in3,
                                              u32 *in4, u32 *out1, u32 *out2) {
    unsigned long eax, ebx, ecx, edx, esi, edi;
    register unsigned long rbp_tmp __asm__("r8") = in4 ? (unsigned long)(*in4) : 0;
    unsigned long in3_val = in3 ? (unsigned long)(*in3) : 0;
    __asm__ __volatile__(
        "xchgq %%rbp, %[rbp_arg]\n\t"
        "inl (%%dx), %%eax\n\t"
        "xchgq %%rbp, %[rbp_arg]"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx), "=S"(esi), "=D"(edi),
          [rbp_arg] "+r"(rbp_tmp)
        : "0"(VMWARE_HYPERVISOR_MAGIC),
          "1"(in1),
          "2"(cmd),
          "3"(VMWARE_HYPERVISOR_PORT),
          "4"(in2),
          "5"(in3_val)
        : "memory"
    );
    if (in3)
        *in3 = (u32)edi;
    if (in4)
        *in4 = (u32)rbp_tmp;
    if (out1)
        *out1 = (u32)ebx;
    if (out2)
        *out2 = (u32)ecx;
    return eax;
}

static inline unsigned long vmware_hypercall7(unsigned int cmd, unsigned long in1,
                                              unsigned long in2, unsigned long in3,
                                              unsigned long in4, u32 *in5,
                                              u32 *out1, u32 *out2) {
    unsigned long eax, ebx, ecx, edx, esi, edi;
    register unsigned long rbp_tmp __asm__("r8") = in4;
    (void)in5;
    __asm__ __volatile__(
        "xchgq %%rbp, %[rbp_arg]\n\t"
        "inl (%%dx), %%eax\n\t"
        "xchgq %%rbp, %[rbp_arg]"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx), "=S"(esi), "=D"(edi),
          [rbp_arg] "+r"(rbp_tmp)
        : "0"(VMWARE_HYPERVISOR_MAGIC),
          "1"(in1),
          "2"(cmd),
          "3"(VMWARE_HYPERVISOR_PORT),
          "4"(in2),
          "5"(in3)
        : "memory"
    );
    if (in5)
        *in5 = (u32)edx;
    if (out1)
        *out1 = (u32)ebx;
    if (out2)
        *out2 = (u32)ecx;
    return eax;
}

static inline unsigned long vmware_hypercall_hb_out(unsigned int cmd, unsigned long len,
                                                    unsigned long ch, unsigned long buf,
                                                    unsigned long flags, unsigned long out1,
                                                    u32 *out2) {
    unsigned long eax, ebx, ecx, edx, esi, edi;
    register unsigned long rbp_tmp __asm__("r8") = ch;
    (void)out1;
    __asm__ __volatile__(
        "xchgq %%rbp, %[rbp_arg]\n\t"
        "cld\n\t"
        "rep outsb\n\t"
        "xchgq %%rbp, %[rbp_arg]"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx), "=S"(esi), "=D"(edi),
          [rbp_arg] "+r"(rbp_tmp)
        : "0"(VMWARE_HYPERVISOR_MAGIC),
          "1"(len),
          "2"(cmd),
          "3"(flags | VMWARE_HYPERVISOR_PORT_HB),
          "4"(buf),
          "5"(0UL)
        : "memory"
    );
    if (out2)
        *out2 = (u32)ecx;
    return eax;
}

static inline unsigned long vmware_hypercall_hb_in(unsigned int cmd, unsigned long len,
                                                   unsigned long ch, unsigned long buf,
                                                   unsigned long flags, unsigned long out1,
                                                   u32 *out2) {
    unsigned long eax, ebx, ecx, edx, esi, edi;
    register unsigned long rbp_tmp __asm__("r8") = ch;
    (void)out1;
    __asm__ __volatile__(
        "xchgq %%rbp, %[rbp_arg]\n\t"
        "cld\n\t"
        "rep insb\n\t"
        "xchgq %%rbp, %[rbp_arg]"
        : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx), "=S"(esi), "=D"(edi),
          [rbp_arg] "+r"(rbp_tmp)
        : "0"(VMWARE_HYPERVISOR_MAGIC),
          "1"(len),
          "2"(cmd),
          "3"(flags | VMWARE_HYPERVISOR_PORT_HB),
          "4"(0UL),
          "5"(buf)
        : "memory"
    );
    if (out2)
        *out2 = (u32)ecx;
    return eax;
}

#endif
