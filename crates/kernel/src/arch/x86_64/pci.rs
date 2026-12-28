// PCI Configuration Space access via I/O ports 0xCF8/0xCFC, ACPI MCFG
// ECAM, or an Intel VMD CFGBAR domain.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};

use shared::memory::address::{PhysAddr, VirtAddr};

use crate::memory::mmio::map_device_memory;
use crate::println;
use crate::sync::spinlock::SpinLock;

use super::port::Port;

const CONFIG_ADDRESS_PORT: u16 = 0xCF8;
const CONFIG_DATA_PORT: u16 = 0xCFC;
const CONFIG_ENABLE_BIT: u32 = 0x8000_0000;

const REG_VENDOR_ID: u32 = 0x00;
const REG_COMMAND: u32 = 0x04;
const REG_STATUS: u32 = 0x06;
const REG_CLASS_CODE: u32 = 0x08;
const REG_HEADER_TYPE: u32 = 0x0C;
const REG_BAR_0: u32 = 0x10;
const REG_CAP_POINTER: u32 = 0x34;

const HEADER_MULTIFUNCTION: u8 = 0x80;
const STATUS_CAPABILITIES_LIST: u16 = 1 << 4;
const CMD_IO_SPACE: u16 = 1 << 0;
const CMD_MEMORY_SPACE: u16 = 1 << 1;
const CMD_BUS_MASTER: u16 = 1 << 2;
const BAR_IO_SPACE: u32 = 1 << 0;
const BAR_64_BIT: u32 = 1 << 2;
const BAR_ADDR_MASK_32: u32 = 0xFFFF_FFF0;
const DEVICE_ABSENT: u16 = 0xFFFF;

const MAX_BUSES: u8 = 255; // bus index 0..=255
const MAX_DEVICES: u8 = 32;
const MAX_FUNCTIONS: u8 = 8;

/// One ACPI MCFG (PCIe ECAM) region.
#[derive(Clone, Copy, Debug)]
pub struct McfgRegion {
    pub base: u64,
    pub segment: u16,
    pub start_bus: u8,
    pub end_bus: u8,
}

#[derive(Clone, Copy)]
struct EcamEntry {
    region: McfgRegion,
    mapped: u64,
}

static MCFG_REGIONS: SpinLock<Vec<EcamEntry>> = SpinLock::new(Vec::new());

#[derive(Clone, Copy)]
struct VmdDomain {
    segment: u16,
    cfg_virt: u64,
    cfg_size: u64,
    bus_start: u8,
    bus_end: u8,
}

static VMD_DOMAINS: SpinLock<Vec<VmdDomain>> = SpinLock::new(Vec::new());
static VMD_CFG_LOCK: SpinLock<()> = SpinLock::new(());
static NEXT_VMD_SEGMENT: AtomicU16 = AtomicU16::new(0xF000);

/// Register ACPI MCFG regions. Called from `acpi::init` after the tables are
/// parsed and before `pci::init` scans the bus.
pub fn register_mcfg(regions: Vec<McfgRegion>) {
    let mut table = MCFG_REGIONS.lock();
    table.clear();
    for region in regions {
        if region.end_bus >= region.start_bus {
            table.push(EcamEntry { region, mapped: 0 });
        }
    }
}

fn mcfg_secondary_domains() -> Vec<(u16, u8, u8)> {
    let table = MCFG_REGIONS.lock();
    table
        .iter()
        .filter(|e| e.region.segment != 0)
        .map(|e| (e.region.segment, e.region.start_bus, e.region.end_bus))
        .collect()
}

/// Every PCI range to scan: the legacy segment-0 bus range plus all MCFG
/// non-zero segments and all registered VMD domains.
fn scan_domains() -> Vec<(u16, u8, u8)> {
    let mut domains = alloc::vec![(0u16, 0u8, MAX_BUSES)];
    for (seg, start, end) in mcfg_secondary_domains() {
        domains.push((seg, start, end));
    }
    for d in VMD_DOMAINS.lock().iter() {
        domains.push((d.segment, d.bus_start, d.bus_end));
    }
    domains
}

#[derive(Clone, Copy, Debug)]
pub struct PciAddress {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddress {
    pub const fn new(bus: u8, device: u8, function: u8) -> Self {
        Self {
            segment: 0,
            bus,
            device,
            function,
        }
    }

    pub const fn new_domain(segment: u16, bus: u8, device: u8, function: u8) -> Self {
        Self {
            segment,
            bus,
            device,
            function,
        }
    }

    fn config_offset(&self, register: u32) -> u32 {
        CONFIG_ENABLE_BIT
            | (u32::from(self.bus) << 16)
            | (u32::from(self.device) << 11)
            | (u32::from(self.function) << 8)
            | (register & 0xFC)
    }

    fn ecam_mapped(&self) -> Option<u64> {
        let reg = self.segment;
        let bus = self.bus;
        let (idx, region) = {
            let table = MCFG_REGIONS.lock();
            let idx = table.iter().position(|e| {
                e.region.segment == reg
                    && bus >= e.region.start_bus
                    && bus <= e.region.end_bus
            })?;
            (idx, table[idx].region)
        };
        let mapped = {
            let table = MCFG_REGIONS.lock();
            table[idx].mapped
        };
        if mapped != 0 {
            return Some(mapped);
        }
        let buses = (region.end_bus - region.start_bus) as usize + 1;
        let len = buses.checked_mul(1 << 20)?;
        if len == 0 || len > (1 << 30) {
            return None;
        }
        let virt = map_device_memory(PhysAddr::new(region.base), len).ok()?.0;
        let mut table = MCFG_REGIONS.lock();
        table[idx].mapped = virt;
        Some(virt)
    }

    fn vmd_for_segment(&self) -> Option<VmdDomain> {
        VMD_DOMAINS
            .lock()
            .iter()
            .copied()
            .find(|d| d.segment == self.segment)
    }

    fn ecam_config_addr(&self, register: u32) -> Option<*mut u8> {
        let mapped = self.ecam_mapped()?;
        let region = {
            let table = MCFG_REGIONS.lock();
            table
                .iter()
                .find(|e| {
                    e.region.segment == self.segment
                        && self.bus >= e.region.start_bus
                        && self.bus <= e.region.end_bus
                })?
                .region
        };
        let off = (u64::from(self.bus - region.start_bus) << 20)
            | (u64::from(self.device) << 15)
            | (u64::from(self.function) << 12)
            | u64::from(register & 0xFFF);
        Some((mapped + off) as *mut u8)
    }

    fn vmd_config_addr(&self, d: &VmdDomain, register: u32) -> Option<*mut u8> {
        if self.bus < d.bus_start || self.bus > d.bus_end {
            return None;
        }
        let off = (u64::from(self.bus - d.bus_start) << 20)
            | (u64::from(self.device) << 15)
            | (u64::from(self.function) << 12)
            | u64::from(register & 0xFFF);
        if off + 4 > d.cfg_size {
            return None;
        }
        Some((d.cfg_virt + off) as *mut u8)
    }

    unsafe fn read_u32(&self, register: u32) -> u32 {
        if let Some(addr) = self.ecam_config_addr(register) {
            return unsafe { core::ptr::read_volatile(addr as *const u32) };
        }
        if self.segment != 0 {
            if let Some(d) = self.vmd_for_segment() {
                if let Some(addr) = self.vmd_config_addr(&d, register) {
                    let _guard = VMD_CFG_LOCK.lock();
                    return unsafe { core::ptr::read_volatile(addr as *const u32) };
                }
            }
            return 0xFFFF_FFFF;
        }
        unsafe {
            let mut address = Port::<u32>::new(CONFIG_ADDRESS_PORT);
            let data = Port::<u32>::new(CONFIG_DATA_PORT);
            address.write(self.config_offset(register));
            data.read()
        }
    }

    unsafe fn write_u32(&self, register: u32, value: u32) {
        if let Some(addr) = self.ecam_config_addr(register) {
            unsafe { core::ptr::write_volatile(addr as *mut u32, value) };
            return;
        }
        if self.segment != 0 {
            if let Some(d) = self.vmd_for_segment() {
                if let Some(addr) = self.vmd_config_addr(&d, register) {
                    let _guard = VMD_CFG_LOCK.lock();
                    unsafe {
                        core::ptr::write_volatile(addr as *mut u32, value);
                        // VMD config writes are posted; read back to force
                        // completion before the next access.
                        let _ = core::ptr::read_volatile(addr as *const u32);
                    }
                }
            }
            return;
        }
        unsafe {
            let mut address = Port::<u32>::new(CONFIG_ADDRESS_PORT);
            let mut data = Port::<u32>::new(CONFIG_DATA_PORT);
            address.write(self.config_offset(register));
            data.write(value);
        }
    }

    unsafe fn read_u16(&self, register: u32) -> u16 {
        ((unsafe { self.read_u32(register & !3) }) >> ((register & 3) * 8)) as u16
    }

    unsafe fn write_u16(&self, register: u32, value: u16) {
        let shift = (register & 3) * 8;
        let dword = unsafe { self.read_u32(register & !3) };
        let masked = (dword & !(0xFFFFu32 << shift)) | (u32::from(value) << shift);
        unsafe { self.write_u32(register & !3, masked) };
    }

    pub fn vendor_id(&self) -> u16 {
        unsafe { self.read_u16(REG_VENDOR_ID) }
    }

    pub fn device_id(&self) -> u16 {
        unsafe { self.read_u16(REG_VENDOR_ID + 2) }
    }

    /// Returns (base class, subclass, programming interface).
    pub fn class_code(&self) -> (u8, u8, u8) {
        let dword = unsafe { self.read_u32(REG_CLASS_CODE) };
        (
            (dword >> 24) as u8,
            ((dword >> 16) & 0xFF) as u8,
            ((dword >> 8) & 0xFF) as u8,
        )
    }

    pub fn header_type(&self) -> u8 {
        (unsafe { self.read_u32(REG_HEADER_TYPE) } & 0xFF) as u8
    }

    pub fn present(&self) -> bool {
        self.vendor_id() != DEVICE_ABSENT
    }

    pub fn enable_memory_and_master(&self) {
        let command = unsafe { self.read_u16(REG_COMMAND) };
        unsafe { self.write_u16(REG_COMMAND, command | CMD_IO_SPACE | CMD_MEMORY_SPACE | CMD_BUS_MASTER) };
    }

    /// Reads an I/O BAR port base address.
    pub fn read_io_bar(&self, index: u32) -> Option<u16> {
        let register = REG_BAR_0 + index * 4;
        let low = unsafe { self.read_u32(register) };
        if low & BAR_IO_SPACE != 0 {
            Some((low & 0xFFFC) as u16)
        } else {
            None
        }
    }

    /// Reads a BAR as `(physical_base, size)`; `None` for I/O-space BARs.
    pub fn read_bar(&self, index: u32) -> Option<(PhysAddr, usize)> {
        let register = REG_BAR_0 + index * 4;
        let low = unsafe { self.read_u32(register) };
        if low & BAR_IO_SPACE != 0 {
            return None;
        }
        let is_64 = low & BAR_64_BIT != 0;
        let high_orig = if is_64 {
            unsafe { self.read_u32(register + 4) }
        } else {
            0
        };

        // Temporarily disable memory/IO decoding while sizing the BAR to prevent
        // transient intermediate 64-bit addresses (e.g. 0xFFFFFFFF_00000000)
        // from being mapped by QEMU/KVM.
        let orig_cmd = unsafe { self.read_u16(REG_COMMAND) };
        if orig_cmd & (CMD_IO_SPACE | CMD_MEMORY_SPACE) != 0 {
            unsafe { self.write_u16(REG_COMMAND, orig_cmd & !(CMD_IO_SPACE | CMD_MEMORY_SPACE)) };
        }

        unsafe { self.write_u32(register, 0xFFFF_FFFF) };
        if is_64 {
            unsafe { self.write_u32(register + 4, 0xFFFF_FFFF) };
        }
        let size_low = unsafe { self.read_u32(register) };
        let size_high = if is_64 {
            unsafe { self.read_u32(register + 4) }
        } else {
            0
        };

        // Restore original BAR values before restoring command register
        if is_64 {
            unsafe { self.write_u32(register + 4, high_orig) };
        }
        unsafe { self.write_u32(register, low) };

        if orig_cmd & (CMD_IO_SPACE | CMD_MEMORY_SPACE) != 0 {
            unsafe { self.write_u16(REG_COMMAND, orig_cmd) };
        }

        let size = if is_64 {
            (!(u64::from(size_high) << 32 | u64::from(size_low & BAR_ADDR_MASK_32)) + 1) as usize
        } else {
            (!(size_low & BAR_ADDR_MASK_32) + 1) as usize
        };

        let base = if is_64 {
            (u64::from(high_orig) << 32 | u64::from(low & BAR_ADDR_MASK_32)) as usize
        } else {
            (low & BAR_ADDR_MASK_32) as usize
        };

        Some((PhysAddr::new(base as u64), size))
    }

    /// Enables the device and maps a memory BAR into the kernel MMIO window.
    pub fn map_bar(&self, index: u32) -> Result<(VirtAddr, usize), &'static str> {
        let (base, size) = self.read_bar(index).ok_or("BAR is I/O space")?;
        self.enable_memory_and_master();
        let virt = map_device_memory(base, size).map_err(|_| "no MMIO window space")?;
        Ok((virt, size))
    }

    /// First capability entry matching `capability_id`, or `None`.
    pub fn find_capability(&self, capability_id: u8) -> Option<u8> {
        if unsafe { self.read_u16(REG_STATUS) } & STATUS_CAPABILITIES_LIST == 0 {
            return None;
        }
        let mut offset = (unsafe { self.read_u32(REG_CAP_POINTER) } & 0xFF) as u8;
        while offset != 0 {
            let dword = unsafe { self.read_u32(u32::from(offset) & !3) };
            let shift = (u32::from(offset) & 3) * 8;
            if (dword >> shift) as u8 == capability_id {
                return Some(offset);
            }
            offset = (dword >> (shift + 8)) as u8;
        }
        None
    }

    pub unsafe fn read_config_u8(&self, register: u32) -> u8 {
        ((unsafe { self.read_u32(register & !3) }) >> ((register & 3) * 8)) as u8
    }

    pub unsafe fn read_config_u16(&self, register: u32) -> u16 {
        unsafe { self.read_u16(register) }
    }

    pub unsafe fn read_config_u32(&self, register: u32) -> u32 {
        unsafe { self.read_u32(register) }
    }

    pub unsafe fn write_config_u8(&self, register: u32, value: u8) {
        let aligned = register & !3;
        let shift = (register & 3) * 8;
        let current = unsafe { self.read_u32(aligned) };
        let mask = !(0xffu32 << shift);
        unsafe { self.write_u32(aligned, (current & mask) | (u32::from(value) << shift)) };
    }

    pub unsafe fn write_config_u16(&self, register: u32, value: u16) {
        unsafe { self.write_u16(register, value) }
    }

    pub unsafe fn write_config_u32(&self, register: u32, value: u32) {
        unsafe { self.write_u32(register, value) }
    }
}

pub fn find_device(vendor: u16, device: u16) -> Option<PciAddress> {
    for (segment, start, end) in scan_domains() {
        for bus in start..=end {
            for slot in 0..MAX_DEVICES {
                for function in 0..MAX_FUNCTIONS {
                    let addr = PciAddress::new_domain(segment, bus, slot, function);
                    if addr.vendor_id() == vendor && addr.device_id() == device {
                        return Some(addr);
                    }
                }
            }
        }
    }
    None
}

/// VMD CFGBAR exposes the hidden domain as ECAM: one 1 MiB window per bus,
/// `offset = ((bus - bus_start) << 20) | (dev << 15) | (fn << 12) | reg`.
fn register_vmd_device(f: &PciAddress) {
    let Some((_phys, size)) = f.read_bar(0) else {
        return;
    };
    if size < (1 << 20) || size > (1 << 30) {
        return;
    }
    let Ok((cfg_virt, _)) = f.map_bar(0) else {
        return;
    };
    // VMCAP bit 0 gates the bus-restriction field in VMCONFIG (bits 9:8).
    let vmcap = unsafe { f.read_config_u32(0x40) } as u16;
    let vmconfig = unsafe { f.read_config_u32(0x44) } as u16;
    let mut bus_start = 0u8;
    if vmcap & 1 != 0 {
        bus_start = match (vmconfig >> 8) & 0x3 {
            0 => 0,
            1 => 128,
            2 => 224,
            _ => {
                println!("VMD: unknown bus restriction in VMCONFIG={:#06x}", vmconfig);
                return;
            }
        };
    }
    let bus_count = (size >> 20) as u16;
    if bus_count == 0 {
        return;
    }
    let bus_end = bus_start.saturating_add((bus_count - 1).min(255) as u8);
    let segment = NEXT_VMD_SEGMENT.fetch_add(1, Ordering::Relaxed);
    VMD_DOMAINS.lock().push(VmdDomain {
        segment,
        cfg_virt: cfg_virt.0,
        cfg_size: size as u64,
        bus_start,
        bus_end,
    });
    println!(
        "VMD: domain segment={:#06x} buses={}..={} CFGBAR={:#x} size={:#x}",
        segment, bus_start, bus_end, cfg_virt.0, size
    );
}

pub fn scan() {
    // LinuxKPI e1000: register the C driver before enumeration so the
    // per-function probe dispatch below can match it. Feature-gated: the C
    // driver is only compiled and linked under `oracle-net`
    // (crates/kernel/build.rs `build_e1000`), same as its Rust glue.
    #[cfg(feature = "oracle-net")]
    {
        let rc = crate::linuxkpi::e1000::register();
        crate::tprintln!("[linuxkpi] e1000 register rc={rc}");
    }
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
        crate::dprintln!("[linuxkpi] vmwgfx register rc={rc}");
    }
    scan_domain_range(0, 0, MAX_BUSES);
    // Secondary domains: ACPI MCFG segments != 0 and VMD domains registered
    // while scanning the root bus.
    for (segment, start, end) in scan_domains() {
        if segment != 0 {
            scan_domain_range(segment, start, end);
        }
    }
}

fn scan_domain_range(segment: u16, bus_start: u8, bus_end: u8) {
    for bus in bus_start..=bus_end {
        for device in 0..MAX_DEVICES {
            let addr = PciAddress::new_domain(segment, bus, device, 0);
            if !addr.present() {
                continue;
            }
            let functions = if addr.header_type() & HEADER_MULTIFUNCTION != 0 {
                MAX_FUNCTIONS
            } else {
                1
            };
            for function in 0..functions {
                let f = PciAddress::new_domain(segment, bus, device, function);
                if !f.present() {
                    continue;
                }
                let (base, sub, prog_if) = f.class_code();
                if segment == 0 {
                    println!(
                        "PCI {:02x}:{:02x}.{} {:04x}:{:04x} class {:02x}{:02x}{:02x}",
                        bus, device, function,
                        f.vendor_id(), f.device_id(),
                        base, sub, prog_if,
                    );
                } else {
                    println!(
                        "PCI [{:04x}] {:02x}:{:02x}.{} {:04x}:{:04x} class {:02x}{:02x}{:02x}",
                        segment, bus, device, function,
                        f.vendor_id(), f.device_id(),
                        base, sub, prog_if,
                    );
                }
                if f.vendor_id() == 0x8086
                    && matches!(f.device_id(), 0x201d | 0x28c0 | 0x467f | 0x4c3d | 0xa77f | 0x7d0b | 0xad0b | 0x9a0b)
                {
                    register_vmd_device(&f);
                }

                // Intel AC'97 (ICH/82801): match explicit legacy IDs only so modern
                // Intel SOF/DSP audio controllers (e.g. Alder Lake-P 8086:51c8,
                // which also advertise PCI class 04:01) are never mis-probed as AC'97.
                let is_intel_ac97 = f.vendor_id() == 0x8086
                    && matches!(
                        f.device_id(),
                        0x2415 | 0x2425 | 0x2445 | 0x2485 | 0x24c5 | 0x24d5 | 0x25a6 | 0x266e | 0x27de | 0x7195
                    );
                if is_intel_ac97 || (f.vendor_id() != 0x8086 && base == 0x04 && sub == 0x01) {
                    if let Some(ac97) = crate::drivers::audio::ac97::Ac97Driver::init_pci(bus, device, function) {
                        // ALSA card over the same controller (slice 0; the
                        // legacy /dev/dsp path keeps its own BDL — the two
                        // are not driven concurrently).
                        crate::drivers::sound::ac97::register_card(ac97.nam_bar, ac97.nabm_bar);
                        *crate::drivers::audio::ac97::GLOBAL_AC97.lock() = Some(ac97);
                        crate::drivers::audio::ac97::AC97_PRESENT.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                }

                // Intel HD Audio (class 0x04, subclass 0x03), plus known
                // Intel SOF-capable PCH controllers (8086:51c8 etc.) which
                // expose the same HDA register interface as a fallback when
                // the SOF DSP firmware path is not implemented.
                let is_intel_sof_audio = f.vendor_id() == 0x8086
                    && matches!(
                        f.device_id(),
                        0x51c8 | 0x51c9 | 0x51ca | 0x51cc | 0x54c8 | 0x7ad8 | 0x7e28 | 0x4dc8
                    );
                if (base == 0x04 && sub == 0x03) || is_intel_sof_audio {
                    if let Some(hda) = crate::drivers::audio::hda::HdaDriver::init_pci(bus, device, function) {
                        *crate::drivers::audio::hda::GLOBAL_HDA.lock() = Some(hda);
                        crate::drivers::audio::hda::HDA_PRESENT.store(true, core::sync::atomic::Ordering::Relaxed);
                        crate::tprintln!(
                            "Intel HD Audio/SOF controller {:04x}:{:04x} initialised",
                            f.vendor_id(), f.device_id()
                        );
                    }
                }

                // Intel I2C DesignWare controllers (Alder Lake PCH 8086:51e8/
                // 51e9): probe an attached I2C-HID touchpad.
                if f.vendor_id() == 0x8086 && matches!(f.device_id(), 0x51e8 | 0x51e9) {
                    if crate::drivers::i2c_hid::init_pci(bus, device, function) {
                        crate::tprintln!(
                            "Intel I2C-HID touchpad initialised at {:04x}:{:04x}",
                            f.vendor_id(), f.device_id()
                        );
                    }
                }

                // VirtIO-Sound (vendor 0x1AF4, modern device 0x1059).
                // Registers its own ALSA card; the HDA ALSA card is already
                // registered inside the HDA init above (sound::hda::register_card
                // is called by HdaDriver::init_pci), so this is the only sound
                // driver that needs a PCI-scan hook of its own.
                if f.vendor_id() == 0x1AF4 && f.device_id() == 0x1059 {
                    if crate::drivers::sound::virtio_snd::init_pci(bus, device, function) {
                        crate::tprintln!("VirtIO-Sound detected via PCI");
                    }
                }

                if base == 0x01 && sub == 0x06 {
                    if let Some(ahci) = crate::drivers::ahci::AhciDriver::init_pci(&f) {
                        for port in ahci.ports {
                            let cap = crate::drivers::block::BlockDevice::capacity(&port);
                            let id = crate::drivers::block::register_ahci_port(port);
                            crate::dprintln!(
                                "[block] registered {} AHCI port cap={} sectors",
                                crate::drivers::block::disk_name(id).unwrap_or_default(),
                                cap
                            );
                        }
                    }
                }

                if base == 0x01 && sub == 0x08 {
                    if let Some(nvme) = crate::drivers::nvme::NvmeDriver::init_pci(&f) {
                        let cap = crate::drivers::block::BlockDevice::capacity(&nvme);
                        let id = crate::drivers::block::register_nvme(nvme);
                        crate::dprintln!(
                            "[block] registered {} NVMe cap={} sectors",
                            crate::drivers::block::disk_name(id).unwrap_or_default(),
                            cap
                        );
                    }
                }

                // VirtualBox VGA (80ee:beef) is owned by the LinuxKPI
                // vboxvideo PCI driver when `oracle-vboxvideo` is enabled.
                #[cfg(feature = "oracle-vboxvideo")]
                if f.vendor_id() == 0x80EE && f.device_id() == 0xBEEF {
                    let class_code =
                        ((base as u32) << 16) | ((sub as u32) << 8) | prog_if as u32;
                    let bdf = ((f.bus as u32) << 16)
                        | ((f.device as u32) << 8)
                        | f.function as u32;
                    let claimed = crate::linuxkpi::pci::probe_registered_drivers(
                        f.vendor_id(),
                        f.device_id(),
                        class_code,
                        bdf,
                    );
                    crate::tprintln!("[linuxkpi] vboxvideo probe dispatch claimed={claimed}");
                }

                // VMware SVGA II / SVGA3 (15ad:0405 / 15ad:0406) is owned by
                // the LinuxKPI vmwgfx PCI driver when `oracle-vmwgfx` is enabled.
                #[cfg(feature = "oracle-vmwgfx")]
                if f.vendor_id() == 0x15AD && matches!(f.device_id(), 0x0405 | 0x0406) {
                    let class_code =
                        ((base as u32) << 16) | ((sub as u32) << 8) | prog_if as u32;
                    let bdf = ((f.bus as u32) << 16)
                        | ((f.device as u32) << 8)
                        | f.function as u32;
                    crate::dprintln!(
                        "[linuxkpi] vmwgfx probing {:04x}:{:04x} bdf={:#x} class={:#x}",
                        f.vendor_id(),
                        f.device_id(),
                        bdf,
                        class_code
                    );
                    let claimed = crate::linuxkpi::pci::probe_registered_drivers(
                        f.vendor_id(),
                        f.device_id(),
                        class_code,
                        bdf,
                    );
                    crate::dprintln!("[linuxkpi] vmwgfx probe dispatch claimed={claimed}");
                }

                // Detect VirtIO-GPU (vendor 0x1AF4, device 0x1050)
                if f.vendor_id() == 0x1AF4 && f.device_id() == 0x1050 {
                    if crate::drivers::virtio::gpu::init() {
                        crate::tprintln!("VirtIO-GPU detected via PCI");
                    }
                }

                // Detect VirtIO-net (transitional 0x1000 / modern 0x1041).
                if f.vendor_id() == 0x1AF4
                    && (f.device_id() == 0x1000 || f.device_id() == 0x1041)
                {
                    // LinuxKPI stage-1 (oracle-net): the C driver owns the
                    // NIC -- exactly one owner may reset/program the queues.
                    // Fall back to the Rust driver when no KPI driver claims it.
                    #[cfg(feature = "oracle-net")]
                    {
                        let (base, sub, prog) = f.class_code();
                        let class_code =
                            ((base as u32) << 16) | ((sub as u32) << 8) | prog as u32;
                        let bdf = ((f.bus as u32) << 16)
                            | ((f.device as u32) << 8)
                            | f.function as u32;
                        let claimed = crate::linuxkpi::pci::probe_registered_drivers(
                            f.vendor_id(),
                            f.device_id(),
                            class_code,
                            bdf,
                        );
                        crate::tprintln!(
                            "[linuxkpi] virtio-net probe dispatch claimed={claimed}"
                        );
                        if claimed {
                            // dev_open equivalent: DRIVER_OK + RX posts in C.
                            // Look the netdev up by PCI function first; the C
                            // virtio oracle predates the device-model link
                            // (it never calls SET_NETDEV_DEV), so its netdev
                            // has no PciDev to match and keeps the legacy
                            // "eth0" name fallback.
                            let mut dev =
                                crate::linuxkpi::netdevice::lookup_registered_pci(bdf);
                            if dev.is_null() {
                                dev = crate::linuxkpi::netdevice::lookup_registered("eth0");
                            }
                            if !dev.is_null() {
                                let rc = crate::linuxkpi::netdevice::ndo_open(dev);
                                crate::tprintln!("[linuxkpi] ndo_open eth0 rc={rc}");
                            }
                        } else {
                            crate::drivers::virtio::net::init();
                        }
                    }
                    #[cfg(not(feature = "oracle-net"))]
                    crate::drivers::virtio::net::init();
                }

                // Intel PRO/1000 (e1000/e1000e): VirtualBox's default NIC
                // and QEMU's `-device e1000`/`e1000e`. Class-gated so a
                // same-id non-NIC function can never match; the e1000
                // driver takes precedence over virtio-net in net's dispatch.
                if base == 0x02 && crate::drivers::e1000::is_nic(f.vendor_id(), f.device_id()) {
                    // Claim rule - one owner per PCI function. The KPI C
                    // e1000 driver is dispatched FIRST; the in-tree Rust
                    // e1000 runs only when no KPI driver claimed the
                    // function. Both bind 8086:100E/100F and exactly one
                    // may reset and programme the NIC (see
                    // linuxkpi/e1000/mod.rs).
                    #[cfg(feature = "oracle-net")]
                    let kpi_claimed = {
                        let (cb, cs, cp) = f.class_code();
                        let class_code =
                            ((cb as u32) << 16) | ((cs as u32) << 8) | cp as u32;
                        let bdf = ((f.bus as u32) << 16)
                            | ((f.device as u32) << 8)
                            | f.function as u32;
                        let claimed = crate::linuxkpi::pci::probe_registered_drivers(
                            f.vendor_id(),
                            f.device_id(),
                            class_code,
                            bdf,
                        );
                        crate::tprintln!("[linuxkpi] e1000 probe dispatch claimed={claimed}");
                        claimed
                    };
                    #[cfg(not(feature = "oracle-net"))]
                    let kpi_claimed = false;
                    if !kpi_claimed && !crate::drivers::e1000::present() {
                        if crate::drivers::e1000::init(f.bus, f.device, f.function) {
                            crate::tprintln!("Intel PRO/1000 (e1000) initialised");
                        }
                    }
                }

                // Realtek r8169: KPI C driver owns the NIC when the
                // oracle-r8169 feature built it. Claimed before any
                // in-tree fallback (none exists yet).
                #[cfg(feature = "oracle-r8169")]
                if base == 0x02
                    && crate::linuxkpi::r8169::matches(f.vendor_id(), f.device_id())
                {
                    let (cb, cs, cp) = f.class_code();
                    let class_code =
                        ((cb as u32) << 16) | ((cs as u32) << 8) | cp as u32;
                    let bdf = ((f.bus as u32) << 16)
                        | ((f.device as u32) << 8)
                        | f.function as u32;
                    let claimed = crate::linuxkpi::pci::probe_registered_drivers(
                        f.vendor_id(),
                        f.device_id(),
                        class_code,
                        bdf,
                    );
                    crate::tprintln!("[linuxkpi] r8169 probe dispatch claimed={claimed}");
                }

                // Intel I225 (igc): 2.5GbE. Compile-only for now (no QEMU
                // model); same class gate and poller surface as e1000.
                if base == 0x02
                    && crate::drivers::igc::is_nic(f.vendor_id(), f.device_id())
                    && !crate::drivers::igc::present()
                {
                    if crate::drivers::igc::init(f.bus, f.device, f.function) {
                        crate::tprintln!("Intel I225 (igc) initialised");
                    }
                }

                // Intel WiFi (iwlwifi-class CNVi). No QEMU model: the probe
                // is compile-only until a transport exists.
                if base == 0x02
                    && crate::drivers::wifi::is_wifi(f.vendor_id(), f.device_id())
                    && !crate::drivers::wifi::present()
                    && crate::drivers::wifi::init(f.bus, f.device, f.function)
                {
                    crate::tprintln!("Intel WiFi (iwlwifi-class) probed");
                }

                // Detect VirtIO-blk (transitional 0x1001 / modern 0x1042).
                if f.vendor_id() == 0x1AF4
                    && (f.device_id() == 0x1001 || f.device_id() == 0x1042)
                    && crate::drivers::virtio::blk::BLK_DEV.lock().is_none()
                {
                    if let Some(blk) = crate::drivers::virtio::blk::VirtioBlk::init() {
                        crate::dprintln!("[virtio-blk] init ok cap={} sectors", blk.capacity());
                        *crate::drivers::virtio::blk::BLK_DEV.lock() = Some(blk);
                        let id = crate::drivers::block::register_virtio_disk();
                        crate::dprintln!(
                            "[block] registered {} virtio cap={} sectors",
                            id.and_then(crate::drivers::block::disk_name).unwrap_or_default(),
                            id.and_then(crate::drivers::block::disk_capacity).unwrap_or(0)
                        );
                    } else {
                        crate::dprintln!("[virtio-blk] init FAILED");
                    }
                }

                // Detect xHCI USB host controllers (class 0C/03/prog-if 30).
                if base == 0x0C && sub == 0x03 && prog_if == 0x30 {
                    if crate::drivers::usb::xhci::init() {
                        crate::tprintln!("xHCI (USB) controller initialised");
                    }
                }
            }
        }
    }
}

pub fn init() {
    println!("PCI: scanning");
    scan();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn config_offset_bit_layout() {
        let a = PciAddress::new(0, 0, 0);
        assert_eq!(a.config_offset(0x00), 0x8000_0000);
        assert_eq!(a.config_offset(0x10), 0x8000_0010);
        assert_eq!(a.config_offset(0x34), 0x8000_0034);
        assert_eq!(PciAddress::new(1, 2, 3).config_offset(0), 0x8001_1300);
    }
}
