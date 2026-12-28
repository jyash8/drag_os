//! BAR0 CSR access for iwlwifi-class Intel WiFi devices.
//!
//! Offsets and bit names follow the vendor `iwl-csr.h` (GPL). Only the
//! registers this skeleton actually touches are declared. The device is
//! **not** reset or initialised here: the APM reset / MAC-access / DMA
//! bring-up sequence does not exist yet (see `mod.rs`), and issuing a
//! partial sequence on real hardware is worse than issuing none.
//!
//! Access is 32-bit volatile MMIO through the BAR0 mapping established by
//! `PciAddress::map_bar` (uncached, `memory/mmio.rs`). No register at or
//! above [`WINDOW_LEN`] is ever touched, which is what makes the accessors
//! sound without re-checking the mapping size on every read.

use shared::memory::address::VirtAddr;

/// Registers used here span 0x000..=0x028; one 256-byte window covers the
/// CSR block we read. The BAR itself is larger (the HBUS/queue window
/// follows the CSR block).
pub const WINDOW_LEN: usize = 0x100;

// -- Register offsets (iwl-csr.h) -------------------------------------------

/// HW interface configuration (RF id and strap bits live here).
pub const REG_HW_IF_CONFIG: u32 = 0x000;
/// General-purpose control: the MAC clock/access handshake.
pub const REG_GP_CNTRL: u32 = 0x024;

// -- Firmware Handler (FH) registers (iwl-trans-pcie.c) -----------------------
// These live at offsets >= 0x1000 in BAR0 and are NOT covered by WINDOW_LEN
// (0x100). Accessing them requires widening the mapped window; the
// constants are recorded here for the transport implementation, which
// does not exist yet.
pub const REG_FH_TX_CONFIG: u32 = 0x1800;
pub const REG_FH_RX_CONFIG: u32 = 0x1820;
pub const REG_FH_TX_STATUS: u32 = 0x1840;
pub const REG_FH_RX_STATUS: u32 = 0x1860;
pub const REG_FH_INT_STATUS: u32 = 0x1880;
pub const REG_FH_INT_MASK: u32 = 0x1884;
/// Hardware revision (type/step fields are decoded by vendor macros).
pub const REG_HW_REV: u32 = 0x028;

// -- CSR_GP_CNTRL bits (iwl-csr.h), decoded read-only ------------------------

pub const GP_CNTRL_MAC_CLOCK_READY: u32 = 0x0000_0001;
pub const GP_CNTRL_INIT_DONE: u32 = 0x0000_0004;
pub const GP_CNTRL_MAC_ACCESS_REQ: u32 = 0x0000_0008;
pub const GP_CNTRL_GOING_TO_SLEEP: u32 = 0x0000_0010;

/// BAR0 CSR window. Construction is restricted to a mapping produced by
/// `PciAddress::map_bar`, which is a live uncached device mapping for the
/// kernel's lifetime (nothing ever unmaps BAR mappings).
#[derive(Clone, Copy)]
pub struct Csr {
    base: u64,
}

impl Csr {
    pub const fn new(base: VirtAddr) -> Self {
        Self { base: base.0 }
    }

    /// Mapped BAR0 virtual base (diagnostics only).
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// 32-bit read of a CSR register.
    ///
    /// Every `reg` passed by this module is one of the 4-byte-aligned
    /// constants above and is `< WINDOW_LEN`, so the access stays inside
    /// the mapped BAR.
    pub fn read(&self, reg: u32) -> u32 {
        debug_assert!(reg < WINDOW_LEN as u32 && reg % 4 == 0);
        // SAFETY: `base` is the live BAR0 mapping (struct contract), `reg`
        // is 4-byte aligned and inside WINDOW_LEN (asserted), and the
        // device register window only accepts 32-bit accesses.
        unsafe { core::ptr::read_volatile((self.base + u64::from(reg)) as *const u32) }
    }

    /// 32-bit write of a CSR register.
    ///
    /// Not called yet: the bring-up sequence that would use it (APM reset,
    /// firmware DMA, ALIVE) is deliberately not implemented (see
    /// `mod.rs`).
    #[allow(dead_code)]
    pub fn write(&self, reg: u32, value: u32) {
        debug_assert!(reg < WINDOW_LEN as u32 && reg % 4 == 0);
        // SAFETY: as `read`; the register is inside the mapped BAR and
        // 4-byte aligned, and MMIO writes must be volatile.
        unsafe {
            core::ptr::write_volatile((self.base + u64::from(reg)) as *mut u32, value);
        }
    }
}
