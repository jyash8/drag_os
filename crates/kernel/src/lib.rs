#![no_std]
#![cfg_attr(test, no_main)]
#![feature(abi_x86_interrupt)]
#![feature(custom_test_frameworks)]
#![test_runner(crate::test_runner::test_runner)]
#![reexport_test_harness_main = "test_main"]
#![allow(unsafe_op_in_unsafe_fn)]

extern crate alloc;

pub mod arch;
pub mod debug;
pub mod debugcon;
pub mod drivers;
pub mod elf;
pub mod errno;
pub mod exec;
pub mod fs;
pub mod graphics;
pub mod hal;
pub mod interrupts;
pub mod ipc;
pub mod keyring;
pub mod linuxkpi;
pub mod memory;
pub mod module;
pub mod panic;
pub mod prof;
pub mod sched;
pub use kernel_sched::sched_rb;
pub mod sched_rq;
pub mod serial_macro;
pub mod smp;
pub mod sync;
pub mod syscalls;
pub mod net;
pub mod tasks;
pub mod time;
pub mod vdso;
pub mod trace;
pub mod users;
pub mod worker;

pub mod test_runner;
pub mod tty;

use crate::{
    arch::x86_64::{
        cpu::{KERNEL_CR3, read_cr3, sti},
        gdt,
        pic::PICS,
    },
    graphics::{Display, terminal::WRITER},
    memory::FRAME_ALLOCATOR,
    syscalls::init_syscalls,
};
use core::sync::atomic::Ordering;
use shared::boot::boot_info::BootInfo;

static mut BOOT_RNG_SEED: u64 = 0;
pub static BOOT_TEST_MODE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn init(boot_info: *const BootInfo) {
    let boot_info = unsafe { &*boot_info };

    if boot_info.reserved & 1 != 0 {
        BOOT_TEST_MODE.store(true, Ordering::Relaxed);
    }

    // RNG seed for ASLR, provided by the bootloader.
    unsafe { BOOT_RNG_SEED = boot_info.rng_seed; }

    // Seed the kernel CSPRNG (ChaCha20 fast-key-erasure) before any
    // consumer (getrandom/urandom). Pure arithmetic on static state,
    // safe pre-heap.
    crate::arch::x86_64::random::init(boot_info.rng_seed);

    // Publish the kernel-hal service table before any sub-component runs.
    crate::hal::init();

    // Install the kernel-drivers boundary (wake/monotonic-time hooks).
    crate::drivers::hooks_install::install();

    // Frame allocator from the boot memory map.
    {
        // Never hand out: the initrd tarball frames (InitrdFile vnodes
        // reference them for life; clear_initrd later adopts them via
        // the buddy adopt range), the kernel image, the BootInfo /
        // memory-map pages, or ANY frame that is part of the live
        // page tables. The loader's tables may sit in regions marked
        // Usable; handing those frames out destroyed HHDM mappings
        // (DMA buffers read back as zeros, tar lookup wedged).
        static mut TABLE_EXCLUDE: [(u64, u64); 4096] = [(0, 0); 4096];
        let exclude: &mut [(u64, u64)] = unsafe { &mut *core::ptr::addr_of_mut!(TABLE_EXCLUDE) };
        let mut n = 0usize;
        let push_excl = |r: (u64, u64), exclude: &mut [(u64, u64)], n: &mut usize| {
            if *n < exclude.len() {
                let a = r.0 & !0xFFFu64;
                let b = (r.1 + 0xFFF) & !0xFFFu64;
                if b > a {
                    exclude[*n] = (a, b);
                    *n += 1;
                }
            }
        };
        let mut adopt = None;
        if let Some(ir) = &boot_info.initrd {
            push_excl((ir.base.0, ir.base.0 + ir.size as u64), exclude, &mut n);
            adopt = Some((ir.base.0, ir.base.0 + ir.size as u64));
        }
        const KTEXT_BASE: u64 = 0xffffffff80000000;
        // The loader-supplied kernel_end is a virtual bound whose
        // basis (last PT_LOAD filesz end vs memsz end) is the
        // loader's choice; a filesz-based end leaves the .bss tail
        // (past .data filesz) outside this exclusion. Extend to the
        // linker-measured image end (__kernel_end = .bss memsz end)
        // so the kernel's own bound wins whichever basis the loader
        // used. Exclusions only shrink the buddy pool, so the max
        // is the safe direction.
        unsafe extern "C" {
            static __kernel_end: u8;
        }
        let kernel_end = boot_info
            .kernel_end
            .0
            .max(core::ptr::addr_of!(__kernel_end) as u64);
        push_excl(
            (
                boot_info.kernel_start.0.wrapping_sub(KTEXT_BASE),
                kernel_end.wrapping_sub(KTEXT_BASE),
            ),
            exclude,
            &mut n,
        );
        // BootInfo struct + memory-map array pages (loader HHDM virt
        // translated back through the loader's own HHDM base).
        let lhhdm = boot_info.hhdm_info.base.0;
        let bi_phys = (boot_info as *const _ as u64).wrapping_sub(lhhdm);
        push_excl((bi_phys, bi_phys + core::mem::size_of::<shared::boot::boot_info::BootInfo>() as u64), exclude, &mut n);
        let map_phys = boot_info.memory_map.as_ptr() as u64 - lhhdm;
        push_excl(
            (map_phys, map_phys + (boot_info.memory_map.len() * core::mem::size_of::<shared::boot::MemoryRegion>()) as u64),
            exclude,
            &mut n,
        );
        // Walk the live CR3 tables: every table frame is excluded.
        {
            let hhdm = shared::boot::boot_info::HHDM_BASE.0;
            let pml4 = unsafe { &*(crate::arch::x86_64::cpu::read_cr3().0.wrapping_add(hhdm) as *const shared::memory::page::PageTable) };
            for i in 0..512 {
                let e = pml4.entry(i);
                if !e.is_present() { continue; }
                push_excl((e.address().0, e.address().0 + 4096), exclude, &mut n);
                let pdpt = unsafe { &*(e.address().0.wrapping_add(hhdm) as *const shared::memory::page::PageTable) };
                for jj in 0..512 {
                    let e2 = pdpt.entry(jj);
                    if !e2.is_present() || e2.flags().contains(shared::memory::flags::PageTableFlags::HUGE_PAGE) { continue; }
                    push_excl((e2.address().0, e2.address().0 + 4096), exclude, &mut n);
                    let pd = unsafe { &*(e2.address().0.wrapping_add(hhdm) as *const shared::memory::page::PageTable) };
                    for kk in 0..512 {
                        let e3 = pd.entry(kk);
                        if !e3.is_present() || e3.flags().contains(shared::memory::flags::PageTableFlags::HUGE_PAGE) { continue; }
                        push_excl((e3.address().0, e3.address().0 + 4096), exclude, &mut n);
                    }
                }
            }
        }
        crate::dprintln!("[buddy] exclusions={} adopt={:?}", n, adopt);
        unsafe { FRAME_ALLOCATOR.lock().init(boot_info.memory_map, &exclude[..n], adopt); }
    }
    // Print memory map for diagnostics.
    {
        let alloc = FRAME_ALLOCATOR.lock();
        let (total, usable) = alloc.memory_stats();
        crate::println!("[mm] memory map: total={} usable={} regions={}", total, usable, alloc.memory_map().len());
        for r in alloc.memory_map().iter() {
            crate::println!("[mm]   region {:#x}+{:#x} pages={} kind={:?}", r.start.as_u64(), r.length, r.page_count(), r.kind);
        }
    }

    // Framebuffer console.
    // Establish the kernel's own .text bounds from linker-provided symbols, before
    // anything can be dispatched. The dispatch path panics on a kernel-mode RIP
    // outside .text (BADRIP), and that bound previously lived in a hand-written
    // Rust constant which silently rotted: .text grew from 0x1425a4 to 0x1653cf
    // when the module loader landed, overran the constant by ~21 KiB, and every
    // thread preempted in the new code panicked with
    //   BADRIP[enter]: tid=10 would iretq to data 0xffffffff80165186
    // -- a valid kernel text address. kernel.ld now emits __kernel_text_start /
    // __kernel_text_end, so the bound is measured by the linker and cannot rot.
    {
        let (s0, e0) = unsafe { crate::tasks::init_ktext_bounds() };
        crate::dprintln!(
            "[ktext] .text {s0:#x}..{e0:#x} (size {:#x})",
            e0.wrapping_sub(s0)
        );
    }

    if let Some(fb) = boot_info.framebuffer {
        crate::dprintln!("[fb] bootloader framebuffer: {}x{} stride={} size={} ({:#x} B) addr={:x} fmt={:?}", fb.width, fb.height, fb.stride, fb.size, fb.size, fb.address.0, fb.format);
        WRITER.lock().init(Display::new(fb));
        // Boot-time console self-check. The console's correctness is otherwise
        // only observable by looking at the screen, and the screen is normally
        // owned by a compositor -- so a broken text console is invisible. The
        // outcome goes to the debug log on every boot.
        match crate::graphics::vt::selftest() {
            Ok(()) => crate::dprintln!("[vt] selftest OK"),
            Err(e) => crate::dprintln!("[vt] selftest FAILED: {e}"),
        }
        // Render-path self-check. Both defects it guards were invisible from
        // userspace and would have been reported as "the terminal is broken"
        // with nothing to point at.
        match crate::graphics::vt::render_selftest() {
            Ok(()) => crate::dprintln!("[vt] render selftest OK"),
            Err(e) => crate::dprintln!("[vt] render selftest FAILED: {e}"),
        }
        // Per-VT input queues and line-discipline state, one per VT.
        crate::tty::init_ttys();
        match crate::tty::selftest() {
            Ok(()) => crate::dprintln!("[tty] selftest OK"),
            Err(e) => crate::dprintln!("[tty] selftest FAILED: {e}"),
        }
        // Module ELF validator (docs/module-system.md §8.1 phase 2) runs from
        // main.rs, after mount_root — it needs a filesystem, which does not
        // exist yet at this point in the boot trail.
    }

    // CPU setup: GDT, PIC, IDT, syscalls.
    unsafe {
        gdt::init();
        PICS.lock().init();
        // Mask all PIC IRQs first, then unmask only IRQ1 (keyboard), IRQ2 (cascade), IRQ4 (COM1 serial).
        PICS.lock().disable();
        PICS.lock().unmask(1);
        PICS.lock().unmask(2);
        PICS.lock().unmask(4);
        PICS.lock().unmask(12);
        // Initialize COM1 serial port to generate interrupts on received data
        crate::serial_macro::COM1_PORT.lock().init();
        // Dynamic evdev table: PS/2 init below allocates minors 0 (kbd) and
        // 1 (mouse) as their own nodes, USB/tablet take 2+ at attach.
        // Caps live with each node (kbd_caps/mouse_caps); fsio.rs serves
        // EVIOCGBIT straight from the table, never from globals.
        // Sysfs device registry: seed the four non-input static nodes.
        // (PS/2 kbd/mouse register their own event0/event1 in their init.)
        crate::fs::sysfs::sysfs_init();
        // Initialize PS/2 keyboard controller.
        crate::arch::x86_64::cpu::ps2_keyboard_init();
        // Initialize PS/2 mouse (8042 aux port, IRQ12). Failure is non-fatal.
        crate::drivers::ps2_mouse::init();
    }
    // MUST come after gdt::init(): gdt::init() ltr's the GLOBAL TSS
    // (rsp0 = static PREVILEGE_STACK). init_bsp() re-lgdt/ltr's this core's
    // per-CPU TSS; if it ran first, gdt::init() would silently point TR back
    // at the global TSS and every ring3->ring0 transition would push frames
    // onto one shared .bss stack, corrupting all thread contexts.
    crate::smp::init_bsp();
    crate::interrupts::init();
    init_syscalls();
    crate::memory::space::detect_pcid();
    crate::memory::space::enable_pcid_here();
    crate::memory::vmalloc::selftest();

    // Initialize FPU, MMX, and SSE (CR0, CR4, MXCSR)
    unsafe { crate::arch::x86_64::cpu::init_fpu_sse(); }

    // Save the kernel address space for idle / task switching.
    unsafe { KERNEL_CR3 = read_cr3(); }

    // ACPI (MADT/IOAPIC) for SMP.
    if let Some(rdsp) = boot_info.rdsp {
        crate::arch::x86_64::acpi::init(rdsp as usize);
    }
    crate::drivers::acpi_ec::init();

    // Probe CPU idle features (MONITOR/MWAIT, Enhanced SpeedStep).
    crate::arch::x86_64::power::cpuidle_probe_features();

    crate::smp::detect_cpu_count();

    // LinuxKPI stage-1: register the C virtio-net oracle driver BEFORE
    // PCI scan so probe dispatch (in scan, oracle-net gated) can claim
    // the NIC. Default builds skip this and the Rust driver owns it.
    #[cfg(feature = "oracle-net")]
    {
        let rc = crate::linuxkpi::anchors::call_virtio_net_driver_init();
        crate::tprintln!("[linuxkpi] virtio_net_driver_init rc={rc}");
    }

    // LinuxKPI e1000: register the C e1000 driver before enumeration so the
    // PCI scan's per-function probe dispatch can offer it the NIC first
    // (claim rule: KPI owns the function, the Rust e1000 runs only when
    // unclaimed). Idempotent - scan() keeps its call as a safety net for
    // direct pci::init() users. Default builds skip this: the C driver is
    // not built without `oracle-net`.
    #[cfg(feature = "oracle-net")]
    {
        let rc = crate::linuxkpi::e1000::register();
        crate::tprintln!("[linuxkpi] e1000 register rc={rc}");
    }

    // LinuxKPI vboxvideo: register the C PCI driver before enumeration.
    // Default builds skip this: the C driver is not built without
    // `oracle-vboxvideo`.
    #[cfg(feature = "oracle-vboxvideo")]
    {
        let rc = crate::linuxkpi::vboxvideo::register();
        crate::tprintln!("[linuxkpi] vboxvideo register rc={rc}");
    }

    #[cfg(feature = "oracle-r8169")]
    {
        let rc = crate::linuxkpi::r8169::register();
        crate::tprintln!("[linuxkpi] r8169 register rc={rc}");
    }

    #[cfg(feature = "oracle-vmwgfx")]
    {
        let rc = crate::linuxkpi::vmwgfx::register();
        crate::tprintln!("[linuxkpi] vmwgfx register rc={rc}");
    }

    // Scan PCI bus to discover VirtIO-GPU, block devices, audio, xHCI
    crate::arch::x86_64::pci::init();

    crate::net::init();

    // Initialise the DRM subsystem (creates /dev/dri/card0 and /dev/dri/renderD128).
    crate::drivers::drm::drm_init();

    // Initialize wall-clock realtime from CMOS RTC
    crate::time::init_realtime_clock();

    // Install the in-place TLB-shootdown service for the kernel-free
    // `kernel-sync` spin loops (crate split, step 1).
    crate::sync::once::set_ipi_service(|| {
        let _ = crate::smp::service_shootdown_inplace();
    });
    // kernel-sync hook boundary (crate split): one install site.
    crate::sync::hooks_install::install();
    crate::ipc::hooks_install::install();

    sti();
}

#[cfg(test)]
#[unsafe(no_mangle)]
pub extern "sysv64" fn kernel_main(boot_info: *const shared::boot::boot_info::BootInfo) -> ! {
    init(boot_info);
    test_main();
    test_runner::exit_qemu(test_runner::QemuExitCode::Success);
}

/// Entry point for `cargo test` (blog_os `_start`).
///
/// The `custom_test_frameworks` feature generates `test_main`, renamed via
/// `reexport_test_harness_main`, which invokes `test_runner::test_runner`.
/// `lib.rs` is `#![cfg_attr(test, no_main)]`, so we supply `_start` here.
#[cfg(test)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    test_main();
    loop {}
}
