//! Real runtime PCI/PCIe/PM config-space helpers for LinuxKPI drivers
//! (`include/linux/pci.h`).
//!
//! Replaces the compile-time no-op inline shims for `pci_read/write_config_*`,
//! `pci_clear_master`, `pci_is_pcie`, `pcie_capability_{set,clear}_word`,
//! `pci_status_get_and_clear_errors`, `pci_set_power_state`, and
//! `pci_select_bars` with real x86_64 PCI config-space transactions via
//! [`crate::arch::x86_64::pci::PciAddress`].

use core::ffi::{c_int, c_ulong};

use crate::arch::x86_64::pci::PciAddress;
use crate::linuxkpi::pci::PciDev;

const EINVAL: c_int = 22;
const ENODEV: c_int = 19;

const PCI_COMMAND: u32 = 0x04;
const PCI_COMMAND_MASTER: u16 = 0x0004;
const PCI_STATUS: u32 = 0x06;
const PCI_STATUS_CAP_LIST: u16 = 0x0010;
const PCI_STATUS_ERR_MASK: u16 = 0xf900;
const PCI_CAPABILITY_LIST: u32 = 0x34;
const PCI_CAP_ID_PM: u8 = 0x01;
const PCI_CAP_ID_EXP: u8 = 0x10;
const PCI_PM_CTRL: u32 = 0x04;
const PCI_PM_CTRL_STATE_MASK: u16 = 0x0003;

const IORESOURCE_IO: c_ulong = 0x0000_0100;
const IORESOURCE_MEM: c_ulong = 0x0000_0200;

fn pdev_addr(pdev: *const PciDev) -> Option<PciAddress> {
    if pdev.is_null() {
        return None;
    }
    // SAFETY: `pdev` is checked non-NULL and points to a live `PciDev` per C contract.
    let bdf = unsafe { (*pdev).bdf };
    let bus = ((bdf >> 16) & 0xff) as u8;
    let dev = ((bdf >> 8) & 0x1f) as u8;
    let func = (bdf & 0x07) as u8;
    let addr = PciAddress::new(bus, dev, func);
    if addr.present() { Some(addr) } else { None }
}

fn find_cap(addr: &PciAddress, target_cap: u8) -> u8 {
    // SAFETY: `addr` was verified present in `pdev_addr`.
    let status = unsafe { addr.read_config_u16(PCI_STATUS) };
    if (status & PCI_STATUS_CAP_LIST) == 0 {
        return 0;
    }
    // SAFETY: `PCI_CAPABILITY_LIST` is at offset 0x34 of standard type-0 header.
    let mut ptr = (unsafe { addr.read_config_u32(PCI_CAPABILITY_LIST) } & 0xfc) as u8;
    for _ in 0..48 {
        if ptr < 0x40 {
            return 0;
        }
        // SAFETY: `ptr` is dword-aligned inside the 256-byte legacy config space.
        let hdr = unsafe { addr.read_config_u32(ptr as u32) };
        let cap_id = (hdr & 0xff) as u8;
        if cap_id == target_cap {
            return ptr;
        }
        ptr = ((hdr >> 8) & 0xfc) as u8;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_find_capability(pdev: *mut PciDev, cap: c_int) -> c_int {
    let Some(addr) = pdev_addr(pdev) else {
        return 0;
    };
    find_cap(&addr, cap as u8) as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_write_config_word(pdev: *mut PciDev, where_: c_int, val: u16) -> c_int {
    if pdev.is_null() || where_ < 0 {
        return -EINVAL;
    }
    let Some(addr) = pdev_addr(pdev) else {
        return -ENODEV;
    };
    // SAFETY: `addr` is verified present; caller specifies valid register offset.
    unsafe { addr.write_config_u16(where_ as u32, val) };
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_read_config_byte(pdev: *const PciDev, where_: c_int, val: *mut u8) -> c_int {
    if pdev.is_null() || val.is_null() || where_ < 0 {
        return -EINVAL;
    }
    let Some(addr) = pdev_addr(pdev) else {
        return -ENODEV;
    };
    let reg = where_ as u32;
    let aligned = reg & !3;
    let shift = (reg & 3) * 8;
    // SAFETY: `addr` is verified present; `val` is writable per caller contract.
    let dword = unsafe { addr.read_config_u32(aligned) };
    unsafe { val.write(((dword >> shift) & 0xff) as u8) };
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_write_config_byte(pdev: *const PciDev, where_: c_int, val: u8) -> c_int {
    if pdev.is_null() || where_ < 0 {
        return -EINVAL;
    }
    let Some(addr) = pdev_addr(pdev) else {
        return -ENODEV;
    };
    let reg = where_ as u32;
    let aligned = reg & !3;
    let shift = (reg & 3) * 8;
    let mask = 0xffu32 << shift;
    // SAFETY: `addr` is verified present; byte RMW preserves sibling bytes.
    unsafe {
        let old = addr.read_config_u32(aligned);
        let new = (old & !mask) | ((val as u32) << shift);
        addr.write_config_u32(aligned, new);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_clear_master(pdev: *mut PciDev) {
    let Some(addr) = pdev_addr(pdev) else {
        return;
    };
    // SAFETY: `addr` is verified present; clears only Bus Master Enable (bit 2).
    unsafe {
        let cmd = addr.read_config_u16(PCI_COMMAND);
        addr.write_config_u16(PCI_COMMAND, cmd & !PCI_COMMAND_MASTER);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_is_pcie(pdev: *const PciDev) -> c_int {
    let Some(addr) = pdev_addr(pdev) else {
        return 0;
    };
    if find_cap(&addr, PCI_CAP_ID_EXP) != 0 { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn pcie_capability_clear_word(pdev: *mut PciDev, pos: c_int, clear: u16) -> c_int {
    let Some(addr) = pdev_addr(pdev) else {
        return -ENODEV;
    };
    let cap = find_cap(&addr, PCI_CAP_ID_EXP);
    if cap == 0 || pos < 0 {
        return -EINVAL;
    }
    let reg = (cap as u32) + (pos as u32);
    // SAFETY: `cap` is a verified PCIe capability offset on a present device.
    unsafe {
        let old = addr.read_config_u16(reg);
        addr.write_config_u16(reg, old & !clear);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pcie_capability_set_word(pdev: *mut PciDev, pos: c_int, set: u16) -> c_int {
    let Some(addr) = pdev_addr(pdev) else {
        return -ENODEV;
    };
    let cap = find_cap(&addr, PCI_CAP_ID_EXP);
    if cap == 0 || pos < 0 {
        return -EINVAL;
    }
    let reg = (cap as u32) + (pos as u32);
    // SAFETY: `cap` is a verified PCIe capability offset on a present device.
    unsafe {
        let old = addr.read_config_u16(reg);
        addr.write_config_u16(reg, old | set);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_status_get_and_clear_errors(pdev: *mut PciDev) -> u16 {
    let Some(addr) = pdev_addr(pdev) else {
        return 0;
    };
    // SAFETY: `PCI_STATUS` error bits are write-1-to-clear per PCI spec.
    unsafe {
        let status = addr.read_config_u16(PCI_STATUS);
        let errs = status & PCI_STATUS_ERR_MASK;
        if errs != 0 {
            addr.write_config_u16(PCI_STATUS, errs);
        }
        errs
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_set_power_state(pdev: *mut PciDev, state: c_int) -> c_int {
    if !(0..=3).contains(&state) {
        return -EINVAL;
    }
    let Some(addr) = pdev_addr(pdev) else {
        return -ENODEV;
    };
    let pm = find_cap(&addr, PCI_CAP_ID_PM);
    if pm == 0 {
        return 0;
    }
    let reg = (pm as u32) + PCI_PM_CTRL;
    // SAFETY: `pm` is a verified Power Management capability offset.
    unsafe {
        let old = addr.read_config_u16(reg);
        let new = (old & !PCI_PM_CTRL_STATE_MASK) | (state as u16 & PCI_PM_CTRL_STATE_MASK);
        addr.write_config_u16(reg, new);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pci_select_bars(pdev: *const PciDev, flags: c_ulong) -> c_int {
    let Some(addr) = pdev_addr(pdev) else {
        return 0;
    };
    let mut bars = 0i32;
    for i in 0..6u32 {
        // SAFETY: BAR0..BAR5 sit at offsets 0x10..=0x24 on a present type-0 device.
        let raw = unsafe { addr.read_config_u32(0x10 + i * 4) };
        if raw == 0 {
            continue;
        }
        let is_io = (raw & 1) != 0;
        if (is_io && (flags & IORESOURCE_IO) != 0) || (!is_io && (flags & IORESOURCE_MEM) != 0) {
            bars |= 1 << i;
        }
    }
    bars
}
