/* DragOS AArch64 kernel linker script (QEMU `virt` machine).
 *
 * Address-space choice:
 *   Linked directly at physical address 0x40080000 (QEMU `virt` RAM base
 *   0x40000000 + 512 KiB reserved for the Flattened Device Tree / boot stub).
 *   Unlike x86_64 (`kernel.ld`, linked at higher-half 0xffffffff80000000 via
 *   the UEFI bootloader), AArch64 M5 brings the kernel up directly under QEMU
 *   `-kernel` with the MMU initially off, so VMA == LMA avoids position-
 *   dependent relocation fixups before TCR_EL1/MAIR_EL1/TTBR* are configured.
 *   Once an AArch64 UEFI/TTBR1 higher-half trampoline lands in M5+, this can
 *   move to 0xffff800040080000 (with `AT(ADDR(.sec) - KERNEL_OFFSET)` LMAs)
 *   without renaming any section or symbol below.
 *
 * Granule & section layout:
 *   Mirrors `kernel.ld` section names and exported symbols (`__kernel_text_start`,
 *   `__kernel_text_end`, `__kernel_end`) with 4 KiB alignment matching the
 *   AArch64 4 KiB translation granule.
 */

OUTPUT_ARCH(aarch64)
ENTRY(kernel_main)

SECTIONS
{
    . = 0x40080000;

    .text ALIGN(4K) :
    {
        KEEP(*(.text.boot))
        *(.text*)
    }

    /* Exact bounds of executable kernel text (mirrors x86_64 `kernel.ld` /
     * AGENTS.md §16.3 BADRIP check). Derived by the linker so the bounds can
     * never drift from the linked image. */
    __kernel_text_start = ADDR(.text);
    __kernel_text_end = ADDR(.text) + SIZEOF(.text);

    .rodata ALIGN(4K) :
    {
        *(.rodata*)
    }

    .data ALIGN(4K) :
    {
        *(.data*)
    }

    .bss ALIGN(4K) :
    {
        __bss_start = .;
        *(.bss*)
        *(COMMON)
        __bss_end = .;
    }

    /* End of the loaded kernel image (memsz end of the last PT_LOAD:
     * .data filesz tail + .bss). Frame-allocator kernel exclusion extends
     * to this symbol rather than relying solely on bootloader metadata. */
    __kernel_end = ADDR(.bss) + SIZEOF(.bss);
}
