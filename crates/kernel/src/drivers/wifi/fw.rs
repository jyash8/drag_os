//! iwlwifi firmware acquisition and validation: the pre-transport half of
//! the firmware-loading state machine.
//!
//! The real iwlwifi bring-up sequence is:
//!
//! 1. APM reset / MAC access, then the FH DMA queues and the transport
//!    command/response rings.
//! 2. Request `iwlwifi-<family>-<api>.ucode` from `/lib/firmware`.
//! 3. Parse the TLV sections (`.text`, `.data`, ...) and DMA them into the
//!    device's instruction/data SRAM.
//! 4. Send the ALIVE command, then read the NVM for the MAC addresses.
//!
//! This module implements step 2 and the header/section-table validation
//! of step 3. Steps 1, the section DMA and step 4 need the transport rings
//! and the firmware command ABI, which do not exist here yet;
//! [`FirmwareMachine::go_alive`] therefore returns `EOPNOTSUPP` instead of
//! pretending.
//!
//! The file is requested through the kernel firmware service
//! (`crate::fs::firmware`), which reads `/lib/firmware/<name>` from the
//! mounted root filesystem (or the initrd). It requires an *uncompressed*
//! image: the host's linux-firmware ships `.ucode.zst`, which this loader
//! does not decompress (a `.zst` file fails the magic check honestly).
//!
//! # Image format (checked against real images, not assumed)
//!
//! `struct iwl_fw_file_header` (`iwl-fw-file.h`) is 0x58 bytes:
//! `zero: u32` at 0, `magic: u32` at 4 (`IWL_FW_MAGIC`), a 64-byte
//! human-readable string at 8, `ver: u32` at 0x48, `build: u32` at 0x4C,
//! then 8 ignored bytes. The TLV section table follows: repeated
//! `(type: u32, length: u32)` little-endian headers, each followed by
//! `length` bytes of section data, until the end of the blob.
//!
//! Verified on the development host's
//! `iwlwifi-so-a0-hr-b0-89.ucode` (ver 89, build 0xa67023b2, 212 TLVs,
//! exact end) and `iwlwifi-7260-17.ucode` (ver 17, 30 TLVs, exact end).

use crate::errno::{EINVAL, EIO, ENOENT, EOPNOTSUPP, Errno};
use crate::fs::firmware::{FirmwareError, request_firmware};

/// `IWL_FW_MAGIC` (`iwl-fw-file.h`): the four bytes `"IWL\n"` read as a
/// little-endian u32. Sits at offset 4 of the image, after the legacy
/// `zero` word.
pub const IWL_FW_MAGIC: u32 = 0x0A4C_5749;

/// `sizeof(struct iwl_fw_file_header)`: fixed prefix before the TLV table.
pub const IWL_FW_HEADER_LEN: usize = 0x58;
/// Offset of the magic (`iwl_fw_file_header.magic`).
const MAGIC_OFFSET: usize = 0x04;
/// Offset of `ver` (the firmware API version, also in the file name).
const VER_OFFSET: usize = 0x48;
/// Offset of `build` (matches the version string the device reports).
const BUILD_OFFSET: usize = 0x4C;
/// One TLV header: `type` + `length`.
const TLV_HEADER_LEN: usize = 8;

/// Why a firmware file was rejected. Each variant maps to a Linux errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwError {
    /// `/lib/firmware/<name>` does not exist.
    NotFound,
    /// The file exists but could not be read.
    Io,
    /// Larger than the firmware loader's 64 MiB cap.
    TooLarge,
    /// Shorter than the fixed file header.
    TooShort,
    /// The magic at offset 4 is not [`IWL_FW_MAGIC`]: not an iwlwifi image.
    BadMagic,
    /// The TLV section table overruns the blob or does not end exactly at
    /// its end.
    BadTlv,
}

impl FwError {
    pub fn errno(self) -> Errno {
        match self {
            FwError::NotFound => ENOENT,
            FwError::Io | FwError::TooLarge | FwError::TooShort => EIO,
            FwError::BadMagic | FwError::BadTlv => EINVAL,
        }
    }
}

/// A firmware image that passed the header and section-table checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareInfo {
    /// Total image length in bytes.
    pub len: usize,
    /// The `ver` word (firmware API version).
    pub version: u32,
    /// The `build` word.
    pub build: u32,
    /// Number of TLV sections the table walk counted.
    pub sections: usize,
}

/// Firmware state. Only `Idle -> Validated` is implemented;
/// `Validated -> Alive` is the transport handshake that does not exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// `Alive` is the documented unreachable state: the transport that would
// enter it is not implemented, and it must never be entered by fiat.
#[allow(dead_code)]
pub enum State {
    Idle,
    Validated,
    Alive,
}

/// The firmware-loading state machine for one device.
#[derive(Clone, Copy, Debug)]
pub struct FirmwareMachine {
    state: State,
    info: Option<FirmwareInfo>,
}

impl FirmwareMachine {
    pub const fn new() -> Self {
        Self {
            state: State::Idle,
            info: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// `Idle -> Validated`: read `/lib/firmware/<name>` through the kernel
    /// firmware service and validate the header + section table. Does disk
    /// I/O, so the caller must not hold a spinlock across this call.
    pub fn load(&mut self, name: &str) -> Result<FirmwareInfo, FwError> {
        if self.state != State::Idle {
            // Idempotent: a validated image is not re-read.
            return self.info.ok_or(FwError::NotFound);
        }
        let blob = request_firmware(name).map_err(|e| match e {
            FirmwareError::NotFound => FwError::NotFound,
            FirmwareError::TooLarge => FwError::TooLarge,
            FirmwareError::IoError => FwError::Io,
        })?;
        let info = validate(&blob)?;
        self.state = State::Validated;
        self.info = Some(info);
        Ok(info)
    }

    /// `Validated -> Alive`: program the transport queues, DMA the image
    /// sections, send ALIVE and read the NVM. None of that exists yet, so
    /// this refuses with `EOPNOTSUPP` and leaves the state at `Validated`.
    pub fn go_alive(&mut self) -> Result<(), Errno> {
        if self.state != State::Validated {
            return Err(EINVAL);
        }
        // The exact missing pieces (documented, not faked):
        // - TX/RX command queue DMA rings and FH configuration,
        // - firmware section DMA into SRAM,
        // - the ALIVE command and the NVM_ACCESS commands.
        Err(EOPNOTSUPP)
    }
}

/// Read a little-endian u32. The caller guarantees `offset + 4 <= len`.
fn read_le32(blob: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        blob[offset],
        blob[offset + 1],
        blob[offset + 2],
        blob[offset + 3],
    ])
}

/// Validate the image: fixed header (magic, version) and the TLV section
/// table, which must tile the rest of the blob exactly.
///
/// The section *types* are not interpreted: mapping them to `.text`/
/// `.data`/SRAM addresses is firmware-ABI work that belongs with the
/// transport, not here.
pub fn validate(blob: &[u8]) -> Result<FirmwareInfo, FwError> {
    if blob.len() < IWL_FW_HEADER_LEN {
        return Err(FwError::TooShort);
    }
    // All header offsets below are < IWL_FW_HEADER_LEN (checked above).
    if read_le32(blob, MAGIC_OFFSET) != IWL_FW_MAGIC {
        return Err(FwError::BadMagic);
    }
    let version = read_le32(blob, VER_OFFSET);
    let build = read_le32(blob, BUILD_OFFSET);

    // Bounded TLV walk: `offset` starts at the header end, never exceeds
    // `blob.len()`, and each section advances it by at least
    // TLV_HEADER_LEN, so the loop runs at most blob.len() / 8 times.
    let mut offset = IWL_FW_HEADER_LEN;
    let mut sections = 0usize;
    while blob.len() - offset >= TLV_HEADER_LEN {
        let section_len = read_le32(blob, offset + 4) as usize;
        let Some(next) = offset
            .checked_add(TLV_HEADER_LEN)
            .and_then(|end| end.checked_add(section_len))
        else {
            return Err(FwError::BadTlv);
        };
        if next > blob.len() {
            return Err(FwError::BadTlv);
        }
        offset = next;
        sections += 1;
    }
    if offset != blob.len() {
        // Trailing bytes that fit no TLV header: the table is malformed.
        return Err(FwError::BadTlv);
    }
    Ok(FirmwareInfo {
        len: blob.len(),
        version,
        build,
        sections,
    })
}
