use acpi::{AcpiTables, PhysicalMapping, Handler as AcpiHandler};
use acpi::sdt::fadt::Fadt;
use core::arch::asm;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use shared::boot::boot_info::HHDM_BASE;
use crate::arch::x86_64::port::Port;
use aml::{AmlContext, AmlName, Handler as AmlHandler, DebugVerbosity};

extern crate alloc;

#[derive(Clone)]
pub struct DragAcpiHandler;

impl AcpiHandler for DragAcpiHandler {
    unsafe fn map_physical_region<T>(
        &self,
        physical_address: usize,
        size: usize,
    ) -> PhysicalMapping<Self, T> {
        let virtual_address = physical_address + HHDM_BASE.0 as usize;
        PhysicalMapping {
            physical_start: physical_address,
            virtual_start: NonNull::new(virtual_address as *mut T).unwrap(),
            region_length: size,
            mapped_length: size,
            handler: self.clone(),
        }
    }

    fn unmap_physical_region<T>(_region: &PhysicalMapping<Self, T>) {}

    fn read_u8(&self, address: usize) -> u8 {
        // SAFETY: ACPI memory op regions and table accesses are physical
        // addresses; HHDM maps all physical memory.
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u8).read_volatile() }
    }
    fn read_u16(&self, address: usize) -> u16 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u16).read_volatile() }
    }
    fn read_u32(&self, address: usize) -> u32 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u32).read_volatile() }
    }
    fn read_u64(&self, address: usize) -> u64 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u64).read_volatile() }
    }
    fn write_u8(&self, address: usize, value: u8) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u8).write_volatile(value) }
    }
    fn write_u16(&self, address: usize, value: u16) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u16).write_volatile(value) }
    }
    fn write_u32(&self, address: usize, value: u32) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u32).write_volatile(value) }
    }
    fn write_u64(&self, address: usize, value: u64) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u64).write_volatile(value) }
    }
    fn read_io_u8(&self, port: u16) -> u8 {
        unsafe { crate::arch::x86_64::port::Port::<u8>::new(port).read() }
    }
    fn read_io_u16(&self, port: u16) -> u16 {
        unsafe { crate::arch::x86_64::port::Port::<u16>::new(port).read() }
    }
    fn read_io_u32(&self, port: u16) -> u32 {
        unsafe { crate::arch::x86_64::port::Port::<u32>::new(port).read() }
    }
    fn write_io_u8(&self, port: u16, value: u8) {
        unsafe { crate::arch::x86_64::port::Port::<u8>::new(port).write(value) }
    }
    fn write_io_u16(&self, port: u16, value: u16) {
        unsafe { crate::arch::x86_64::port::Port::<u16>::new(port).write(value) }
    }
    fn write_io_u32(&self, port: u16, value: u32) {
        unsafe { crate::arch::x86_64::port::Port::<u32>::new(port).write(value) }
    }
    fn read_pci_u8(&self, address: acpi::PciAddress, offset: u16) -> u8 {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(
            address.segment(), address.bus(), address.device(), address.function(),
        );
        unsafe { p.read_config_u8(offset as u32) }
    }
    fn read_pci_u16(&self, address: acpi::PciAddress, offset: u16) -> u16 {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(
            address.segment(), address.bus(), address.device(), address.function(),
        );
        unsafe { p.read_config_u16(offset as u32) }
    }
    fn read_pci_u32(&self, address: acpi::PciAddress, offset: u16) -> u32 {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(
            address.segment(), address.bus(), address.device(), address.function(),
        );
        unsafe { p.read_config_u32(offset as u32) }
    }
    fn write_pci_u8(&self, address: acpi::PciAddress, offset: u16, value: u8) {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(
            address.segment(), address.bus(), address.device(), address.function(),
        );
        unsafe { p.write_config_u8(offset as u32, value) }
    }
    fn write_pci_u16(&self, address: acpi::PciAddress, offset: u16, value: u16) {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(
            address.segment(), address.bus(), address.device(), address.function(),
        );
        unsafe { p.write_config_u16(offset as u32, value) }
    }
    fn write_pci_u32(&self, address: acpi::PciAddress, offset: u16, value: u32) {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(
            address.segment(), address.bus(), address.device(), address.function(),
        );
        unsafe { p.write_config_u32(offset as u32, value) }
    }
    fn nanos_since_boot(&self) -> u64 {
        crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64 * 1_000_000
    }
    fn stall(&self, us: u64) {
        for _ in 0..us.saturating_mul(100) { core::hint::spin_loop(); }
    }
    fn sleep(&self, ms: u64) {
        crate::linuxkpi::hooks::mdelay(ms as u32);
    }
    fn create_mutex(&self) -> acpi::Handle { todo!() }
    fn acquire(&self, _: acpi::Handle, _: u16) -> Result<(), acpi::aml::AmlError> { Ok(()) }
    fn release(&self, _: acpi::Handle) {}
}

impl AmlHandler for DragAcpiHandler {
    fn read_u8(&self, address: usize) -> u8 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u8).read_volatile() }
    }
    fn read_u16(&self, address: usize) -> u16 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u16).read_volatile() }
    }
    fn read_u32(&self, address: usize) -> u32 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u32).read_volatile() }
    }
    fn read_u64(&self, address: usize) -> u64 {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *const u64).read_volatile() }
    }
    fn write_u8(&mut self, address: usize, value: u8) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u8).write_volatile(value) }
    }
    fn write_u16(&mut self, address: usize, value: u16) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u16).write_volatile(value) }
    }
    fn write_u32(&mut self, address: usize, value: u32) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u32).write_volatile(value) }
    }
    fn write_u64(&mut self, address: usize, value: u64) {
        unsafe { ((address + shared::boot::boot_info::HHDM_BASE.0 as usize) as *mut u64).write_volatile(value) }
    }
    fn read_io_u8(&self, port: u16) -> u8 {
        unsafe { crate::arch::x86_64::port::Port::<u8>::new(port).read() }
    }
    fn read_io_u16(&self, port: u16) -> u16 {
        unsafe { crate::arch::x86_64::port::Port::<u16>::new(port).read() }
    }
    fn read_io_u32(&self, port: u16) -> u32 {
        unsafe { crate::arch::x86_64::port::Port::<u32>::new(port).read() }
    }
    fn write_io_u8(&self, port: u16, value: u8) {
        unsafe { crate::arch::x86_64::port::Port::<u8>::new(port).write(value) }
    }
    fn write_io_u16(&self, port: u16, value: u16) {
        unsafe { crate::arch::x86_64::port::Port::<u16>::new(port).write(value) }
    }
    fn write_io_u32(&self, port: u16, value: u32) {
        unsafe { crate::arch::x86_64::port::Port::<u32>::new(port).write(value) }
    }
    fn read_pci_u8(&self, seg: u16, bus: u8, dev: u8, func: u8, offset: u16) -> u8 {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(seg, bus, dev, func);
        unsafe { p.read_config_u8(offset as u32) }
    }
    fn read_pci_u16(&self, seg: u16, bus: u8, dev: u8, func: u8, offset: u16) -> u16 {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(seg, bus, dev, func);
        unsafe { p.read_config_u16(offset as u32) }
    }
    fn read_pci_u32(&self, seg: u16, bus: u8, dev: u8, func: u8, offset: u16) -> u32 {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(seg, bus, dev, func);
        unsafe { p.read_config_u32(offset as u32) }
    }
    fn write_pci_u8(&self, seg: u16, bus: u8, dev: u8, func: u8, offset: u16, value: u8) {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(seg, bus, dev, func);
        unsafe { p.write_config_u8(offset as u32, value) }
    }
    fn write_pci_u16(&self, seg: u16, bus: u8, dev: u8, func: u8, offset: u16, value: u16) {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(seg, bus, dev, func);
        unsafe { p.write_config_u16(offset as u32, value) }
    }
    fn write_pci_u32(&self, seg: u16, bus: u8, dev: u8, func: u8, offset: u16, value: u32) {
        let p = crate::arch::x86_64::pci::PciAddress::new_domain(seg, bus, dev, func);
        unsafe { p.write_config_u32(offset as u32, value) }
    }
}

pub static mut ACPI_TABLES: Option<AcpiTables<DragAcpiHandler>> = None;

/// Boot-cached `_S5` poweroff parameters (parsed once in `init`).
/// `poweroff()` in panic context must not allocate (AML re-parse
/// allocates via the global allocator, which deadlocks when the
/// faulting context holds FRAME_ALLOCATOR -- the v91 FF double-fault
/// wedge: CPU0 frozen in poweroff alloc, peers shootdown-spamming).
/// Fast path is pure port writes from these atomics.
static S5_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static S5_TYPA: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
static S5_TYPB: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
static PM1A_CNT_PORT: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
static PM1B_CNT_PORT: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
static PM1B_PRESENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Boot-cached FADT reset register (reset_reg GAS + reset_value), written
/// once in `cache_s5` (boot, alloc-allowed) so `reboot()` needs no table
/// walk / alloc — same panic-safety rationale as the `_S5` cache above.
/// `RESET_SPACE` is the raw GAS AddressSpace ID (0=SystemMemory,
/// 1=SystemIo); other spaces are not cached — `reboot()` then falls back
/// to the legacy FADT lookup, then to its CF9/8042/triple-fault tail.
static RESET_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static RESET_SPACE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
static RESET_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RESET_VALUE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn cache_s5(tables: &AcpiTables<DragAcpiHandler>) {
    use core::sync::atomic::Ordering::Relaxed;
    // Cache the reset register independently of PM1a/_S5 below: firmware
    // with a reset register but no usable PM1a/_S5 must still take the
    // reboot() fast path.
    if let Some(fadt_mapping) = tables.find_table::<Fadt>() {
        if let Ok(reset_reg) = fadt_mapping.reset_register() {
            let space = match reset_reg.address_space {
                acpi::address::AddressSpace::SystemMemory => 0,
                acpi::address::AddressSpace::SystemIo => 1,
                _ => u8::MAX,
            };
            if space != u8::MAX {
                RESET_SPACE.store(space, Relaxed);
                RESET_ADDR.store(reset_reg.address, Relaxed);
                RESET_VALUE.store(fadt_mapping.reset_value, Relaxed);
                RESET_READY.store(true, Relaxed);
            }
        }
    }
    if let Some(fadt_mapping) = tables.find_table::<Fadt>() {
        if let Ok(pm1a) = fadt_mapping.pm1a_control_block() {
            PM1A_CNT_PORT.store(pm1a.address as u16, Relaxed);
            if let Ok(Some(pm1b)) = fadt_mapping.pm1b_control_block() {
                PM1B_CNT_PORT.store(pm1b.address as u16, Relaxed);
                PM1B_PRESENT.store(true, Relaxed);
            }
            if let Ok(dsdt_mapping) = tables.dsdt() {
                let mut aml_context = AmlContext::new(
                    alloc::boxed::Box::new(DragAcpiHandler),
                    DebugVerbosity::None,
                );
                let dsdt_data = unsafe {
                    core::slice::from_raw_parts(
                        (dsdt_mapping.phys_address + HHDM_BASE.0 as usize) as *const u8,
                        dsdt_mapping.length as usize,
                    )
                };
                if aml_context.parse_table(dsdt_data).is_ok() {
                    if let Ok(aml::AmlValue::Package(s5)) =
                        aml_context.namespace.get_by_path(&AmlName::from_str("\\_S5").unwrap())
                    {
                        if let Some(aml::AmlValue::Integer(a)) = s5.get(0) {
                            S5_TYPA.store((a & 7) as u16, Relaxed);
                        }
                        if let Some(aml::AmlValue::Integer(b)) = s5.get(1) {
                            S5_TYPB.store((b & 7) as u16, Relaxed);
                        }
                        S5_READY.store(true, Relaxed);
                    }
                }
            }
        }
    }
}

pub fn init(rsdp: usize) {
    let handler = DragAcpiHandler;
    if let Ok(tables) = unsafe { AcpiTables::from_rsdp(handler, rsdp) } {
        cache_s3_and_s5(&tables);
        // Parse ACPI MCFG so PCI config access can use ECAM for every segment.
        if let Ok(regions) = acpi::platform::pci::PciConfigRegions::new(&tables) {
            let entries: alloc::vec::Vec<crate::arch::x86_64::pci::McfgRegion> = regions
                .regions
                .iter()
                .map(|entry| {
                    let base = entry.base_address;
                    let segment = entry.pci_segment_group;
                    let start_bus = entry.bus_number_start;
                    let end_bus = entry.bus_number_end;
                    crate::arch::x86_64::pci::McfgRegion {
                        base,
                        segment,
                        start_bus,
                        end_bus,
                    }
                })
                .collect();
            if !entries.is_empty() {
                crate::arch::x86_64::pci::register_mcfg(entries);
            }
        }
        unsafe {
            ACPI_TABLES = Some(tables);
        }
    }
}

pub fn poweroff() -> ! {
    crate::println!("Initiating system poweroff...");
    // Fast path (panic-safe): boot-cached _S5 types/ports, pure port
    // writes, NO allocation/AML parse (see S5_READY note).
    if S5_READY.load(core::sync::atomic::Ordering::Relaxed) {
        let val_a = ((S5_TYPA.load(core::sync::atomic::Ordering::Relaxed) & 7) << 10) | (1 << 13);
        unsafe {
            Port::<u16>::new(PM1A_CNT_PORT.load(core::sync::atomic::Ordering::Relaxed))
                .write(val_a);
        }
        if PM1B_PRESENT.load(core::sync::atomic::Ordering::Relaxed) {
            let val_b =
                ((S5_TYPB.load(core::sync::atomic::Ordering::Relaxed) & 7) << 10) | (1 << 13);
            unsafe {
                Port::<u16>::new(PM1B_CNT_PORT.load(core::sync::atomic::Ordering::Relaxed))
                    .write(val_b);
            }
        }
    } else if let Some(tables) = unsafe { &*core::ptr::addr_of!(ACPI_TABLES) } {
        if let Some(fadt_mapping) = tables.find_table::<Fadt>() {
            if let Ok(fadt_pm1a_cnt_blk) = fadt_mapping.pm1a_control_block() {
                if let Ok(dsdt_mapping) = tables.dsdt() {
                    let mut aml_context = AmlContext::new(
                        alloc::boxed::Box::new(DragAcpiHandler),
                        DebugVerbosity::None,
                    );

                    let dsdt_data = unsafe {
                        core::slice::from_raw_parts(
                            (dsdt_mapping.phys_address
                                + shared::boot::boot_info::HHDM_BASE.0 as usize)
                                as *const u8,
                            dsdt_mapping.length as usize,
                        )
                    };

                    if aml_context.parse_table(dsdt_data).is_ok() {
                        if let Ok(aml::AmlValue::Package(s5)) = aml_context
                            .namespace
                            .get_by_path(&AmlName::from_str("\\_S5").unwrap())
                        {
                            if let Some(aml::AmlValue::Integer(slp_typa)) = s5.get(0) {
                                let pm1a_port = fadt_pm1a_cnt_blk.address as u16;
                                let val = ((slp_typa & 7) << 10) | (1 << 13);
                                unsafe {
                                    let mut port: Port<u16> = Port::new(pm1a_port);
                                    port.write(val as u16);
                                }
                            }
                            if let Ok(Some(fadt_pm1b_cnt_blk)) = fadt_mapping.pm1b_control_block() {
                                if let Some(aml::AmlValue::Integer(slp_typb)) = s5.get(1) {
                                    let pm1b_port = fadt_pm1b_cnt_blk.address as u16;
                                    let val = ((slp_typb & 7) << 10) | (1 << 13);
                                    unsafe {
                                        let mut port: Port<u16> = Port::new(pm1b_port);
                                        port.write(val as u16);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallbacks for virtualized environments & standard ACPI ports.
    // SLP_TYP=7 (S5) | SLP_EN: typ=0 is S0/sleep on QEMU q35/piix4
    // and does NOT power off (guest then halts until harness timeout).
    unsafe {
        // QEMU / Bochs standard ACPI PM1a port
        Port::<u16>::new(0x604).write(0x3c00);
        Port::<u16>::new(0xB004).write(0x3c00);
        // VirtualBox poweroff port
        Port::<u16>::new(0x4004).write(0x3400);
        // QEMU debug exit
        Port::<u8>::new(0x501).write(0x31);
    }

    // CPU halt fallback
    unsafe {
        crate::arch::x86_64::cpu::cli();
        loop {
            core::arch::asm!("hlt");
        }
    }
}

// ---------------------------------------------------------------------------
// S3 Suspend/Resume (ACPI sleep state S3 — "suspend to RAM")
// ---------------------------------------------------------------------------

/// S3 sleep type values, boot-cached from the `_S3` ACPI object (parsed once
/// in `cache_s3`). `SLP_TYPa`/`SLP_TYPb` are the 3-bit sleep type fields for
/// PM1a/PM1b respectively; the full SLP value written to the control register
/// is `(SLP_TYP << 10) | (1 << 13)` (SLP_EN=bit 13).
static S3_READY: AtomicBool = AtomicBool::new(false);
static S3_TYPA: AtomicU16 = AtomicU16::new(0);
static S3_TYPB: AtomicU16 = AtomicU16::new(0);

/// Minimal CPU state saved across S3 suspend. Only fields needed to
/// re-establish execution context are saved; a full resume would also need
/// to restore device state, page tables, etc.
#[repr(C, align(16))]
struct S3SaveArea {
    cr0: u64,
    cr3: u64,
    eflags: u64,
    cs: u64,
    rip: u64,
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbp: u64,
    rbx: u64,
}

static S3_SAVE_AREA: S3SaveArea = S3SaveArea {
    cr0: 0,
    cr3: 0,
    eflags: 0,
    cs: 0,
    rip: 0,
    r15: 0,
    r14: 0,
    r13: 0,
    r12: 0,
    rbp: 0,
    rbx: 0,
};

/// Cache `_S3` sleep type values from the DSDT, alongside the existing
/// `_S5` caching in `cache_s5`. Called once at boot during `acpi::init`.
fn cache_s3(tables: &AcpiTables<DragAcpiHandler>) {
    if let Some(fadt_mapping) = tables.find_table::<Fadt>() {
        if let Ok(dsdt_mapping) = tables.dsdt() {
            let mut aml_context = AmlContext::new(
                alloc::boxed::Box::new(DragAcpiHandler),
                DebugVerbosity::None,
            );
            let dsdt_data = unsafe {
                core::slice::from_raw_parts(
                    (dsdt_mapping.phys_address + HHDM_BASE.0 as usize) as *const u8,
                    dsdt_mapping.length as usize,
                )
            };
            if aml_context.parse_table(dsdt_data).is_ok() {
                if let Ok(aml::AmlValue::Package(s3)) =
                    aml_context.namespace.get_by_path(&AmlName::from_str("\\_S3").unwrap())
                {
                    if let Some(aml::AmlValue::Integer(a)) = s3.get(0) {
                        S3_TYPA.store((a & 7) as u16, Ordering::Relaxed);
                    }
                    if let Some(aml::AmlValue::Integer(b)) = s3.get(1) {
                        S3_TYPB.store((b & 7) as u16, Ordering::Relaxed);
                    }
                    S3_READY.store(true, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Suspend to RAM (ACPI S3). Saves minimal CPU state, flushes caches, and
/// writes the S3 sleep type to the PM1a/PM1b control registers.
///
/// Returns only on resume (if the platform supports S3 wakeup). On
/// platforms without S3 support, this function returns without suspending.
///
/// # Safety
/// Caller must ensure no locks are held and no critical operations are in
/// progress. The save area is written before any caches are flushed, so the
/// resume path can rely on the saved values.
pub unsafe fn s3_suspend() -> bool {
    if !S3_READY.load(Ordering::Relaxed) {
        return false;
    }

    // Save CPU state before suspending.
    let cr0: u64;
    let cr3: u64;
    let eflags: u64;
    unsafe {
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        asm!("pushfq; pop {}", out(reg) eflags, options(nomem, nostack, preserves_flags));
    }

    let save_area = &S3_SAVE_AREA as *const S3SaveArea as *mut S3SaveArea;
    unsafe {
        (*save_area).cr0 = cr0;
        (*save_area).cr3 = cr3;
        (*save_area).eflags = eflags;
        // CS and RIP are not directly saveable/restorable without a far jump;
        // a full resume path needs a wakeup trampoline in low memory that
        // re-establishes the code segment and jumps to the resume entry.
        (*save_area).r15 = 0;
        (*save_area).r14 = 0;
        (*save_area).r13 = 0;
        (*save_area).r12 = 0;
        (*save_area).rbp = 0;
        (*save_area).rbx = 0;
    }

    // Flush all caches (WBINVD) before sleeping.
    unsafe {
        asm!("wbinvd", options(nomem, nostack));
    }

    // Write S3 sleep type to PM1a/PM1b.
    let typa = S3_TYPA.load(Ordering::Relaxed) & 7;
    let val_a = (typa << 10) | (1 << 13); // SLP_EN = bit 13
    unsafe {
        Port::<u16>::new(PM1A_CNT_PORT.load(Ordering::Relaxed)).write(val_a);
    }
    if S3_TYPB.load(Ordering::Relaxed) != 0 {
        let typb = S3_TYPB.load(Ordering::Relaxed) & 7;
        let val_b = (typb << 10) | (1 << 13);
        unsafe {
            Port::<u16>::new(PM1B_CNT_PORT.load(Ordering::Relaxed)).write(val_b);
        }
    }

    // If we get here, the suspend didn't take (hardware didn't support it
    // or the write didn't trigger sleep). Return false so callers know.
    false
}

// Entry point for resume after S3 wakeup. The CPU restarts in real mode;
// a wakeup trampoline (not implemented here) would switch to protected
// mode, restore CR0/CR3/EFLAGS from the save area, re-establish the code
// segment via a far jump, and jump to the saved RIP. For now this entry
// simply halts — full S3 resume requires a wakeup trampoline that is not
// yet implemented.
pub extern "C" fn s3_resume_entry() -> ! {
    crate::dprintln!("[s3] resume entry reached (no wakeup trampoline installed)");
    unsafe {
        crate::arch::x86_64::cpu::cli();
        loop {
            core::arch::asm!("hlt");
        }
    }
}

// Hook `cache_s3` into `cache_s5`'s call chain by calling it from `init`.
pub fn cache_s3_and_s5(tables: &AcpiTables<DragAcpiHandler>) {
    cache_s5(tables);
    cache_s3(tables);
}

// ---------------------------------------------------------------------------
pub fn reboot() -> ! {
    crate::println!("Initiating system reboot...");
    // 1. ACPI reset register, boot-cached fast path (atomics only: no
    //    table walk, no alloc). Space-aware: SystemIo -> outb;
    //    SystemMemory -> one volatile byte via HHDM (AGENTS.md §16.5:
    //    a PhysAddr is never dereferenced raw).
    if RESET_READY.load(core::sync::atomic::Ordering::Relaxed) {
        let val = RESET_VALUE.load(core::sync::atomic::Ordering::Relaxed);
        let addr = RESET_ADDR.load(core::sync::atomic::Ordering::Relaxed);
        match RESET_SPACE.load(core::sync::atomic::Ordering::Relaxed) {
            1 => unsafe {
                // SAFETY: addr/val are the firmware FADT reset register
                // cached once at boot (no other writers); a port write
                // to it is side-effect-only by ACPI design.
                let mut port: Port<u8> = Port::new(addr as u16);
                port.write(val);
            },
            0 => unsafe {
                // SAFETY: HHDM_BASE+addr validly maps all of phys RAM
                // (§16.5), so the firmware reset register is reachable;
                // reset_value is a u8 in the FADT/acpi crate, hence a
                // single volatile byte (wider GAS bit_width unsupported).
                core::ptr::write_volatile((HHDM_BASE.0 + addr) as *mut u8, val);
            },
            _ => {}
        }
    } else if let Some(tables) = unsafe { &*core::ptr::addr_of!(ACPI_TABLES) } {
        // Legacy fallback (cache miss at init): keep its old SystemIo
        // assumption explicit instead of truncating a memory address
        // into a port number.
        if let Some(fadt_mapping) = tables.find_table::<Fadt>() {
            if let Ok(reset_reg) = fadt_mapping.reset_register() {
                if reset_reg.address_space == acpi::address::AddressSpace::SystemIo {
                    let reset_port = reset_reg.address as u16;
                    let val = fadt_mapping.reset_value;
                    unsafe {
                        let mut port: Port<u8> = Port::new(reset_port);
                        port.write(val);
                    }
                }
            }
        }
    }

    // 2. 8042 Keyboard Controller pulse reset
    unsafe {
        for _ in 0..10000 {
            if (Port::<u8>::new(0x64).read() & 0x02) == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        Port::<u8>::new(0x64).write(0xFE);
    }

    // 3. PCI system reset (Port 0xCF9)
    unsafe {
        Port::<u8>::new(0xCF9).write(0x02);
        Port::<u8>::new(0xCF9).write(0x06);
    }

    // 4. Triple fault via zeroed IDT
    unsafe {
        #[repr(C, packed)]
        struct Idtr {
            limit: u16,
            base: u64,
        }
        let null_idtr = Idtr { limit: 0, base: 0 };
        core::arch::asm!("lidt [{}]", in(reg) &null_idtr, options(nostack, preserves_flags));
        core::arch::asm!("int3");
    }

    // 5. CPU halt fallback
    unsafe {
        crate::arch::x86_64::cpu::cli();
        loop {
            core::arch::asm!("hlt");
        }
    }
}
