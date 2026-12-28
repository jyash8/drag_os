//! ACPI Embedded Controller driver.
//!
//! Provides EC register access, EC query/event handling, and best-effort
//! evaluation of common ACPI methods (`_BST`, `_TMP`, `_LID`, `_BCL`)
//! from the DSDT. Evaluation runs from the idle loop; EC query events
//! invoke the matching `_Qxx` method when present.

use alloc::boxed::Box;
use alloc::string::ToString;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};

use crate::arch::x86_64::acpi::DragAcpiHandler;
use crate::arch::x86_64::port::Port;

const EC_DATA: u16 = 0x62;
const EC_CMD: u16 = 0x66;

static BATTERY_STATE: AtomicU32 = AtomicU32::new(0);
static BATTERY_RATE: AtomicI32 = AtomicI32::new(0);
static BATTERY_CAPACITY: AtomicU32 = AtomicU32::new(0);
static BATTERY_VOLTAGE: AtomicU32 = AtomicU32::new(0);
static THERMAL_TEMP: AtomicI32 = AtomicI32::new(0);
static THERMAL_CRIT: AtomicI32 = AtomicI32::new(0);
static THERMAL_HOT: AtomicI32 = AtomicI32::new(0);
static LID_STATE: AtomicU8 = AtomicU8::new(1);
static LID_EVENT_COUNT: AtomicU32 = AtomicU32::new(0);
static POWER_NOW: AtomicU32 = AtomicU32::new(0);
static ENERGY_NOW: AtomicU32 = AtomicU32::new(0);
static LAST_QUERY: AtomicU8 = AtomicU8::new(0);
static EC_SCI_GSI: AtomicU32 = AtomicU32::new(u32::MAX);
static EC_SCI_ROUTED: AtomicBool = AtomicBool::new(false);
static EC_SCI_DIRTY: AtomicBool = AtomicBool::new(false);
static EC_SCI_DEV_ID: u8 = 0;
static EC_SCI_LOCK: crate::sync::spinlock::SpinLock<()> =
    crate::sync::spinlock::SpinLock::named("EC_SCI", ());
static LAST_POLL_TICK: AtomicU32 = AtomicU32::new(0);

static BATTERY_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
static THERMAL_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
static LID_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
static BACKLIGHT_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
static BACKLIGHT_BRIGHTNESS: AtomicU32 = AtomicU32::new(0);
static BACKLIGHT_MAX: AtomicU32 = AtomicU32::new(100);
static EC_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);

fn wait_ibf() {
    for _ in 0..100_000 {
        if unsafe { Port::<u8>::new(EC_CMD).read() } & 0x02 == 0 {
            return;
        }
        core::hint::spin_loop();
    }
}

fn wait_obf() {
    for _ in 0..100_000 {
        if unsafe { Port::<u8>::new(EC_CMD).read() } & 0x01 != 0 {
            return;
        }
        core::hint::spin_loop();
    }
}

pub fn ec_read(reg: u8) -> u8 {
    wait_ibf();
    unsafe { Port::<u8>::new(EC_CMD).write(0x80); }
    wait_ibf();
    unsafe { Port::<u8>::new(EC_DATA).write(reg); }
    wait_obf();
    unsafe { Port::<u8>::new(EC_DATA).read() }
}

pub fn ec_write(reg: u8, value: u8) {
    wait_ibf();
    unsafe { Port::<u8>::new(EC_CMD).write(0x81); }
    wait_ibf();
    unsafe { Port::<u8>::new(EC_DATA).write(reg); }
    wait_ibf();
    unsafe { Port::<u8>::new(EC_DATA).write(value); }
}

pub fn ec_query() -> u8 {
    wait_ibf();
    unsafe { Port::<u8>::new(EC_CMD).write(0x84); }
    wait_obf();
    unsafe { Port::<u8>::new(EC_DATA).read() }
}

/// Read the SCI interrupt GSI from the FADT (if ACPI tables are up).
fn fadt_sci_gsi() -> Option<u32> {
    let tables = unsafe { (*core::ptr::addr_of!(crate::arch::x86_64::acpi::ACPI_TABLES)).as_ref()? };
    let fadt = tables.find_table::<acpi::sdt::fadt::Fadt>()?;
    Some(u32::from(fadt.sci_interrupt))
}

extern "C" fn ec_sci_handler(_irq: core::ffi::c_int, _dev_id: *mut core::ffi::c_void) -> core::ffi::c_int {
    EC_SCI_DIRTY.store(true, Ordering::Release);
    crate::linuxkpi::irq::IRQ_HANDLED
}

/// Route the EC SCI line to a free KPI vector. Returns true on success.
/// Polling remains the fallback when no line or vector is available.
pub fn route_sci() -> bool {
    if EC_SCI_ROUTED.load(Ordering::Acquire) {
        return true;
    }
    let gsi = match fadt_sci_gsi() {
        Some(g) if g != 0 && g != u32::MAX => g,
        _ => return false,
    };
    EC_SCI_GSI.store(gsi, Ordering::Relaxed);
    if !crate::arch::x86_64::ioapic::init_ioapic() {
        return false;
    }
    let _guard = EC_SCI_LOCK.lock();
    if EC_SCI_ROUTED.load(Ordering::Acquire) {
        return true;
    }
    let maxr = crate::arch::x86_64::ioapic::ioapic_max_redirection_entries();
    if gsi >= maxr {
        return false;
    }
    let current = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi as u8);
    if !current.masked && current.vector != 0 {
        return false;
    }
    let Some(vector) = crate::linuxkpi::irq::alloc_irq_vector() else {
        return false;
    };
    let dev_id = core::ptr::addr_of!(EC_SCI_DEV_ID) as *mut core::ffi::c_void;
    let rc = crate::linuxkpi::irq::request_irq(
        vector,
        Some(ec_sci_handler),
        0,
        b"acpi-ec\0".as_ptr() as *const core::ffi::c_char,
        dev_id,
    );
    if rc != 0 {
        crate::linuxkpi::irq::free_irq_vector(vector);
        return false;
    }
    EC_SCI_ROUTED.store(true, Ordering::Release);
    true
}

fn dsdt_bytes() -> Option<&'static [u8]> {
    // SAFETY: ACPI_TABLES is initialized during acpi::init.
    let tables = unsafe { (*core::ptr::addr_of!(crate::arch::x86_64::acpi::ACPI_TABLES)).as_ref()? };
    let mapping = tables.dsdt().ok()?;
    // SAFETY: HHDM maps all physical memory; the mapping is valid for the
    // table lifetime (static for the kernel's lifetime).
    Some(unsafe {
        core::slice::from_raw_parts(
            (mapping.phys_address + shared::boot::boot_info::HHDM_BASE.0 as usize)
                as *const u8,
            mapping.length as usize,
        )
    })
}

fn find_method_path(dsdt: &[u8], method: &str) -> Option<alloc::string::String> {
    use aml::{AmlContext, DebugVerbosity};
    let mut ctx = AmlContext::new(Box::new(DragAcpiHandler), DebugVerbosity::None);
    if ctx.parse_table(dsdt).is_err() {
        return None;
    }
    use aml::{AmlName, value::Args as _};
    let mut found: Option<alloc::string::String> = None;
    if let Ok((name, _)) = ctx.namespace.search(&AmlName::from_str(method).unwrap(), &AmlName::root()) {
        found = Some(name.as_string());
    }
    found
}

pub fn init() {
    let Some(dsdt) = dsdt_bytes() else {
        crate::dprintln!("[acpi-ec] no DSDT available");
        return;
    };
    // Find devices exposing the common methods.
    if let Some(p) = find_method_path(dsdt, "_BST") {
        *BATTERY_PATH.lock() = Some(p);
    }
    if let Some(p) = find_method_path(dsdt, "_TMP") {
        *THERMAL_PATH.lock() = Some(p);
    }
    if let Some(p) = find_method_path(dsdt, "_LID") {
        *LID_PATH.lock() = Some(p);
    }
    if let Some(p) = find_method_path(dsdt, "_BCL") {
        *BACKLIGHT_PATH.lock() = Some(p);
    }
    // EC device usually has _HID "PNP0C09"; fall back to a device with _Q00.
    if let Some(p) = find_method_path(dsdt, "_Q00") {
        // Strip the method name to get the device scope.
        let scope = alloc::string::String::from(p.trim_end_matches("._Q00"));
        *EC_PATH.lock() = Some(scope);
    }
    crate::println!(
        "[acpi-ec] battery={:?} thermal={:?} lid={:?} ec={:?}",
        BATTERY_PATH.lock().clone(),
        THERMAL_PATH.lock().clone(),
        LID_PATH.lock().clone(),
        EC_PATH.lock().clone()
    );
    let _ = route_sci();
}

fn eval_method(dsdt: &[u8], path: &str, method: &str) -> Option<aml::AmlValue> {
    use aml::{AmlContext, AmlName, DebugVerbosity};
    let mut ctx = AmlContext::new(Box::new(DragAcpiHandler), DebugVerbosity::None);
    if ctx.parse_table(dsdt).is_err() {
        return None;
    }
    let full = alloc::format!("{}.{}", path, method);
    let name = AmlName::from_str(&full).ok()?;
    ctx.invoke_method(&name, aml::value::Args::default()).ok()
}

pub fn poll() {
    let dirty = EC_SCI_DIRTY.swap(false, Ordering::AcqRel);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u32;
    let last = LAST_POLL_TICK.load(Ordering::Relaxed);
    if !dirty && now.saturating_sub(last) < 50 {
        return;
    }
    LAST_POLL_TICK.store(now, Ordering::Relaxed);

    // Handle EC query events.
    let q = ec_query();
    if q != 0 {
        LAST_QUERY.store(q, Ordering::Relaxed);
        if let Some(scope) = EC_PATH.lock().clone() {
            if let Some(dsdt) = dsdt_bytes() {
                let method = alloc::format!("_Q{:02X}", q);
                let _ = eval_method(&dsdt, &scope, &method);
            }
        }
    }

    let Some(dsdt) = dsdt_bytes() else { return };

    if let Some(path) = BATTERY_PATH.lock().clone() {
        if let Some(aml::AmlValue::Package(pkg)) = eval_method(&dsdt, &path, "_BST") {
            if pkg.len() >= 4 {
                if let Some(aml::AmlValue::Integer(v)) = pkg.get(0) {
                    BATTERY_STATE.store(*v as u32, Ordering::Relaxed);
                }
                if let Some(aml::AmlValue::Integer(v)) = pkg.get(1) {
                    BATTERY_RATE.store(*v as i32, Ordering::Relaxed);
                    POWER_NOW.store(*v as u32, Ordering::Relaxed);
                }
                if let Some(aml::AmlValue::Integer(v)) = pkg.get(2) {
                    BATTERY_CAPACITY.store(*v as u32, Ordering::Relaxed);
                }
                if let Some(aml::AmlValue::Integer(v)) = pkg.get(3) {
                    BATTERY_VOLTAGE.store(*v as u32, Ordering::Relaxed);
                    // energy_now (mWh) approximated from capacity (mWh) * voltage (mV) / 1000.
                    let energy = (BATTERY_CAPACITY.load(Ordering::Relaxed) as u64 * *v as u64) / 1000;
                    ENERGY_NOW.store(energy as u32, Ordering::Relaxed);
                }
            }
        }
    }

    if let Some(path) = THERMAL_PATH.lock().clone() {
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_TMP") {
            THERMAL_TEMP.store(v as i32, Ordering::Relaxed);
        }
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_CRT") {
            THERMAL_CRIT.store(v as i32, Ordering::Relaxed);
        }
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_HOT") {
            THERMAL_HOT.store(v as i32, Ordering::Relaxed);
        }
    }

    if let Some(path) = LID_PATH.lock().clone() {
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_LID") {
            let new = v as u8;
            let old = LID_STATE.swap(new, Ordering::Relaxed);
            if old != new {
                LID_EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    if let Some(path) = BACKLIGHT_PATH.lock().clone() {
        // _BQC returns the current brightness level (if supported).
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_BQC") {
            BACKLIGHT_BRIGHTNESS.store(v as u32, Ordering::Relaxed);
        }
        // _BCL returns a package of supported levels; take the max as the
        // upper bound when present.
        if let Some(aml::AmlValue::Package(pkg)) = eval_method(&dsdt, &path, "_BCL") {
            let mut max = 0u32;
            let mut i = 0usize;
            while i < pkg.len() {
                if let Some(aml::AmlValue::Integer(n)) = pkg.get(i) {
                    if *n as u32 > max {
                        max = *n as u32;
                    }
                }
                i += 1;
            }
            if max > 0 {
                BACKLIGHT_MAX.store(max, Ordering::Relaxed);
            }
        }
    }
}

pub fn battery_state() -> u32 { BATTERY_STATE.load(Ordering::Relaxed) }
pub fn battery_rate() -> i32 { BATTERY_RATE.load(Ordering::Relaxed) }
pub fn battery_capacity() -> u32 { BATTERY_CAPACITY.load(Ordering::Relaxed) }
pub fn battery_voltage() -> u32 { BATTERY_VOLTAGE.load(Ordering::Relaxed) }
pub fn thermal_temp() -> i32 { THERMAL_TEMP.load(Ordering::Relaxed) }
pub fn thermal_crit() -> i32 { THERMAL_CRIT.load(Ordering::Relaxed) }
pub fn thermal_hot() -> i32 { THERMAL_HOT.load(Ordering::Relaxed) }
static THERMAL_TRIP0: AtomicI32 = AtomicI32::new(0);
static THERMAL_TRIP1: AtomicI32 = AtomicI32::new(0);
pub fn set_thermal_trip0(temp: i32) { THERMAL_TRIP0.store(temp, Ordering::Relaxed); }
pub fn set_thermal_trip1(temp: i32) { THERMAL_TRIP1.store(temp, Ordering::Relaxed); }
pub fn thermal_trip0() -> i32 {
    let v = THERMAL_TRIP0.load(Ordering::Relaxed);
    if v != 0 { v } else { thermal_crit() }
}
pub fn thermal_trip1() -> i32 {
    let v = THERMAL_TRIP1.load(Ordering::Relaxed);
    if v != 0 { v } else { thermal_hot() }
}
pub fn lid_state() -> u8 { LID_STATE.load(Ordering::Relaxed) }
pub fn lid_event_count() -> u32 { LID_EVENT_COUNT.load(Ordering::Relaxed) }
pub fn power_now() -> u32 { POWER_NOW.load(Ordering::Relaxed) }
pub fn energy_now() -> u32 { ENERGY_NOW.load(Ordering::Relaxed) }
pub fn last_query() -> u8 { LAST_QUERY.load(Ordering::Relaxed) }
pub fn backlight_brightness() -> u32 { BACKLIGHT_BRIGHTNESS.load(Ordering::Relaxed) }
pub fn backlight_max() -> u32 { BACKLIGHT_MAX.load(Ordering::Relaxed) }

/// Evaluate `_BCM` (Brightness Control Method) with the given level.
/// Returns true if the method exists and evaluated without error.
pub fn set_backlight(brightness: u32) -> bool {
    let Some(path) = BACKLIGHT_PATH.lock().clone() else {
        return false;
    };
    let Some(dsdt) = dsdt_bytes() else { return false };
    use aml::{AmlContext, AmlName, DebugVerbosity};
    let mut ctx = AmlContext::new(Box::new(DragAcpiHandler), DebugVerbosity::None);
    if ctx.parse_table(&dsdt).is_err() {
        return false;
    }
    let full = alloc::format!("{}.{}", path, "_BCM");
    let Ok(name) = AmlName::from_str(&full) else { return false };
    let args = aml::value::Args::from_list(alloc::vec![aml::AmlValue::Integer(brightness as u64)]).unwrap_or_default();
    if ctx.invoke_method(&name, args).is_ok() {
        BACKLIGHT_BRIGHTNESS.store(brightness, Ordering::Relaxed);
        true
    } else {
        false
    }
}
pub fn sci_dirty() -> bool { EC_SCI_DIRTY.swap(false, Ordering::AcqRel) }
pub fn sci_routed() -> bool { EC_SCI_ROUTED.load(Ordering::Acquire) }
