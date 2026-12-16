//! NCT6775-style Super I/O hardware-monitor probe.
//!
//! The Nuvoton HWMON block sits behind the PNP-ISA Super I/O config
//! ports (index at 0x2E or 0x4E, data at index + 1). The probe is fully
//! bounded:
//!
//! 1. Enter config mode (0x87 twice) on each of the two standard pairs.
//! 2. Read the 16-bit chip id from registers 0x20/0x21.
//! 3. Only when the id matches a known chip: select the HWMON logical
//!    device (LDN 0x0B), read its base address (0x60/0x61) and activation
//!    bit (0x30 bit 0), then leave config mode.
//!
//! There is no LDN scan and no register I/O beyond that. On QEMU no
//! Super I/O chip answers (reads return 0xFF), so this is a quiet no-op.

use kernel_hal::{inb, outb};

/// The two standard PNP-ISA Super I/O config index ports.
const SUPERIO_CONFIG_PORTS: [u16; 2] = [0x2E, 0x4E];

const SIO_ENTER_KEY: u8 = 0x87;
const SIO_EXIT_KEY: u8 = 0xAA;
const SIO_WAIT_FOR_KEY: u8 = 0x02;

const REG_CHIP_ID_HI: u8 = 0x20;
const REG_CHIP_ID_LO: u8 = 0x21;
const REG_LOGICAL_DEVICE: u8 = 0x07;
const REG_DEVICE_ACTIVATE: u8 = 0x30;
const REG_BASE_HI: u8 = 0x60;
const REG_BASE_LO: u8 = 0x61;

/// Logical device number of the hardware-monitor block.
const HWMON_LOGICAL_DEVICE: u8 = 0x0B;

/// One known NCT6775-family chip id (as in `sensors-detect`'s table).
struct ChipEntry {
    id: u16,
    id_mask: u16,
    name: &'static str,
}

/// Conservative subset of the Nuvoton ids handled by the Linux `nct6775`
/// driver. `id_mask` ignores revision bits encoded in the low bits.
static NCT_CHIPS: [ChipEntry; 12] = [
    ChipEntry {
        id: 0xB470,
        id_mask: 0xFFF0,
        name: "NCT6775F",
    },
    ChipEntry {
        id: 0xC450,
        id_mask: 0xFFF8,
        name: "NCT6102D",
    },
    ChipEntry {
        id: 0xD280,
        id_mask: 0xFFF8,
        name: "NCT6112D",
    },
    ChipEntry {
        id: 0xC330,
        id_mask: 0xFFF8,
        name: "NCT6776F",
    },
    ChipEntry {
        id: 0xC560,
        id_mask: 0xFFF8,
        name: "NCT6779D",
    },
    ChipEntry {
        id: 0xC800,
        id_mask: 0xFFF8,
        name: "NCT6791D",
    },
    ChipEntry {
        id: 0xC910,
        id_mask: 0xFFF8,
        name: "NCT6792D",
    },
    ChipEntry {
        id: 0xD120,
        id_mask: 0xFFF8,
        name: "NCT6793D",
    },
    ChipEntry {
        id: 0xD350,
        id_mask: 0xFFF8,
        name: "NCT6795D",
    },
    ChipEntry {
        id: 0xD420,
        id_mask: 0xFFF8,
        name: "NCT6796D",
    },
    ChipEntry {
        id: 0xD450,
        id_mask: 0xFFF8,
        name: "NCT6797D",
    },
    ChipEntry {
        id: 0xD428,
        id_mask: 0xFFF8,
        name: "NCT6798D",
    },
];

/// A detected Super I/O HWMON block.
#[derive(Clone, Copy)]
pub struct SuperioChip {
    pub chip_id: u16,
    pub name: &'static str,
    /// Config index port the chip answered on (0x2E or 0x4E).
    pub config_port: u16,
    /// I/O base of logical device 0x0B (the HWMON window).
    pub hwmon_base: u16,
    /// Fan tachometer register window (same banked HWMON window; the
    /// bank select register is chip-family specific and not modelled yet).
    pub fan_base: u16,
    /// Temperature register window (same banked HWMON window).
    pub temp_base: u16,
}

impl SuperioChip {
    /// Build the record for a matched, activated chip.
    fn new(chip_id: u16, name: &'static str, config_port: u16, hwmon_base: u16) -> Self {
        Self {
            chip_id,
            name,
            config_port,
            hwmon_base,
            fan_base: hwmon_base,
            temp_base: hwmon_base,
        }
    }
}

/// Index/data port pair of one Super I/O config window.
struct SuperIoPorts {
    index: u16,
    data: u16,
}

impl SuperIoPorts {
    const fn new(config_port: u16) -> Self {
        Self {
            index: config_port,
            data: config_port + 1,
        }
    }

    fn enter_config_mode(&mut self) {
        // Safety: 0x2E/0x4E are the legacy PNP-ISA Super I/O config ports;
        // the 0x87 key write has no memory side effects and no device is
        // required to answer it (an unclaimed port write is a no-op).
        unsafe {
            outb(self.index, SIO_ENTER_KEY);
            outb(self.index, SIO_ENTER_KEY);
        }
    }

    fn exit_config_mode(&mut self) {
        // Safety: same legacy config ports; 0xAA releases a chip that
        // entered config mode, and the 0x02/0x02 pair returns the
        // interface to its "wait for key" state per the PNP-ISA spec.
        unsafe {
            outb(self.index, SIO_EXIT_KEY);
            outb(self.index, SIO_WAIT_FOR_KEY);
            outb(self.data, SIO_WAIT_FOR_KEY);
        }
    }

    fn read_reg(&mut self, reg: u8) -> u8 {
        // Safety: legacy config ports; the index write selects a register
        // and the data read returns its value. Reads on an empty port
        // return 0xFF on x86 and cannot fault.
        unsafe {
            outb(self.index, reg);
            inb(self.data)
        }
    }

    fn write_reg(&mut self, reg: u8, value: u8) {
        // Safety: legacy config ports; selects and writes one config
        // register of a chip that answered the chip-id probe.
        unsafe {
            outb(self.index, reg);
            outb(self.data, value);
        }
    }
}

/// Probe the standard Super I/O config ports for a known NCT6775-family
/// chip.
///
/// Bounded: two port pairs, a fixed chip table, and (only on a chip-id
/// match) the HWMON logical device's base/activation registers. Returns
/// `None` quietly when nothing matches, which is the QEMU case.
pub fn probe_superio() -> Option<SuperioChip> {
    for &config_port in SUPERIO_CONFIG_PORTS.iter() {
        let mut sio = SuperIoPorts::new(config_port);
        sio.enter_config_mode();
        let chip_id =
            ((sio.read_reg(REG_CHIP_ID_HI) as u16) << 8) | sio.read_reg(REG_CHIP_ID_LO) as u16;
        let matched = NCT_CHIPS
            .iter()
            .find(|chip| (chip_id & chip.id_mask) == chip.id);
        let Some(chip) = matched else {
            // Unknown id: leave config mode and do no further I/O.
            sio.exit_config_mode();
            continue;
        };
        sio.write_reg(REG_LOGICAL_DEVICE, HWMON_LOGICAL_DEVICE);
        let base_hi = sio.read_reg(REG_BASE_HI);
        let base_lo = sio.read_reg(REG_BASE_LO);
        let active = (sio.read_reg(REG_DEVICE_ACTIVATE) & 0x01) != 0;
        sio.exit_config_mode();
        let hwmon_base = ((base_hi as u16) << 8) | base_lo as u16;
        if active && hwmon_base != 0 && hwmon_base != 0xFFFF {
            return Some(SuperioChip::new(
                chip_id,
                chip.name,
                config_port,
                hwmon_base,
            ));
        }
    }
    None
}
