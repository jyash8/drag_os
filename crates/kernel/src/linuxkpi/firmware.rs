//! LinuxKPI C firmware loader (`include/linux/firmware.h`).
//!
//! Thin C-ABI bridge over [`crate::fs::firmware::request_firmware`], reading
//! binary microcode from `/lib/firmware/<name>` (cached in `FIRMWARE_CACHE`).
//!
//! Used by upstream `r8169` (`r8169_firmware.c`), `iwlwifi`, and future GPU
//! drivers (`nouveau`, `i915`, `amdgpu`).

use alloc::boxed::Box;
use core::ffi::{CStr, c_char, c_int, c_void};

use crate::fs::firmware::FirmwareError;

const EINVAL: c_int = 22;
const ENOENT: c_int = 2;
const EIO: c_int = 5;
const EFBIG: c_int = 27;

/// Mirror of C `struct firmware` (`linux/firmware.h`).
#[repr(C)]
pub struct Firmware {
    pub size: usize,
    pub data: *const u8,
}

const _: () = {
    assert!(core::mem::size_of::<Firmware>() == 16);
    assert!(core::mem::align_of::<Firmware>() == 8);
    assert!(core::mem::offset_of!(Firmware, size) == 0);
    assert!(core::mem::offset_of!(Firmware, data) == 8);
};

/// Owning wrapper keeping `public` at offset 0 so `release_firmware` can
/// recover the backing `Box<[u8]>` from `*const Firmware`.
#[repr(C)]
struct OwnedFirmware {
    public: Firmware,
    _data: Box<[u8]>,
}

/// `int request_firmware(const struct firmware **fw, const char *name, struct device *dev)`
///
/// Loads `/lib/firmware/<name>` into kernel heap memory and stores the
/// resulting handle in `*fw`. On error, sets `*fw = NULL` (if non-NULL) and
/// returns a negative Linux errno (`-ENOENT`, `-EIO`, `-EFBIG`, `-EINVAL`).
#[unsafe(no_mangle)]
pub extern "C" fn request_firmware(
    fw_out: *mut *const Firmware,
    name: *const c_char,
    _dev: *mut c_void,
) -> c_int {
    if fw_out.is_null() {
        return -EINVAL;
    }
    // SAFETY: `fw_out` was checked non-NULL and points to writable out-slot.
    unsafe { *fw_out = core::ptr::null() };

    if name.is_null() {
        return -EINVAL;
    }
    // SAFETY: C caller contract guarantees `name` is a valid NUL-terminated string.
    let name_str = match unsafe { CStr::from_ptr(name) }.to_str() {
        Ok(s) if !s.is_empty() => s,
        _ => return -EINVAL,
    };

    let bytes = match crate::fs::firmware::request_firmware(name_str) {
        Ok(v) => v.into_boxed_slice(),
        Err(FirmwareError::NotFound) => return -ENOENT,
        Err(FirmwareError::IoError) => return -EIO,
        Err(FirmwareError::TooLarge) => return -EFBIG,
    };

    let owned = Box::new(OwnedFirmware {
        public: Firmware {
            size: bytes.len(),
            data: bytes.as_ptr(),
        },
        _data: bytes,
    });
    let ptr: *const Firmware = &owned.public;
    let _ = Box::into_raw(owned);
    // SAFETY: `fw_out` is a valid writable pointer checked above.
    unsafe { *fw_out = ptr };
    0
}

/// `void release_firmware(const struct firmware *fw)`
///
/// Releases a handle previously returned by [`request_firmware`]. Passing
/// `NULL` is a safe no-op, matching Linux.
#[unsafe(no_mangle)]
pub extern "C" fn release_firmware(fw: *const Firmware) {
    if fw.is_null() {
        return;
    }
    // SAFETY: `public` is at offset 0 of `OwnedFirmware` (`repr(C)`), and `fw`
    // was produced by `Box::into_raw` in `request_firmware`.
    unsafe {
        drop(Box::from_raw(fw as *mut OwnedFirmware));
    }
}
