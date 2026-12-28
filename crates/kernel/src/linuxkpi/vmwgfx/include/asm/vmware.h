/* Clean-room vmwgfx shim: asm/vmware.h */
#ifndef _VMWGFX_SHIM_ASM_VMWARE_H
#define _VMWGFX_SHIM_ASM_VMWARE_H

#define VMWARE_HYPERVISOR_PORT    0x5658
#define VMWARE_HYPERVISOR_PORT_HB 0x5659
#define VMWARE_HYPERVISOR_MAGIC   0x564D5868U

#include <linux/types.h>
static inline unsigned long vmware_hypercall1(unsigned int cmd, unsigned long in1) {
    (void)cmd; (void)in1; return 0;
}
static inline unsigned long vmware_hypercall5(unsigned int cmd, unsigned long in1, unsigned long in2, unsigned long in3, unsigned long in4, u32 *out1) {
    (void)cmd; (void)in1; (void)in2; (void)in3; (void)in4;
    if (out1) *out1 = 0;
    return 0;
}
static inline unsigned long vmware_hypercall6(unsigned int cmd, unsigned long in1, unsigned long in2, u32 *in3, u32 *in4, u32 *out1, u32 *out2) {
    (void)cmd; (void)in1; (void)in2; (void)in3; (void)in4;
    if (out1) *out1 = 0;
    if (out2) *out2 = 0;
    return 0;
}
static inline unsigned long vmware_hypercall7(unsigned int cmd, unsigned long in1, unsigned long in2, unsigned long in3, unsigned long in4, u32 *in5, u32 *out1, u32 *out2) {
    (void)cmd; (void)in1; (void)in2; (void)in3; (void)in4; (void)in5;
    if (out1) *out1 = 0;
    if (out2) *out2 = 0;
    return 0;
}
static inline unsigned long vmware_hypercall_hb_out(unsigned int cmd, unsigned long len, unsigned long ch, unsigned long buf, unsigned long flags, unsigned long out1, u32 *out2) {
    (void)cmd; (void)len; (void)ch; (void)buf; (void)flags; (void)out1;
    if (out2) *out2 = 0;
    return 0;
}
static inline unsigned long vmware_hypercall_hb_in(unsigned int cmd, unsigned long len, unsigned long ch, unsigned long buf, unsigned long flags, unsigned long out1, u32 *out2) {
    (void)cmd; (void)len; (void)ch; (void)buf; (void)flags; (void)out1;
    if (out2) *out2 = 0;
    return 0;
}

#endif
