//! ACPI Embedded Controller driver.
//!
//! Provides EC register access, EC query/event handling, and best-effort
//! evaluation of common ACPI methods (`_BST`, `_TMP`, `_LID`, `_BCL`)
//! from the DSDT. Evaluation runs from the idle loop; EC query events
//! invoke the matching `_Qxx` method when present.

use alloc::boxed::Box;
use alloc::string::ToString;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU8, Ordering};

use crate::arch::x86_64::acpi::DragAcpiHandler;
use crate::arch::x86_64::port::Port;

const EC_DATA: u16 = 0x62;
const EC_CMD: u16 = 0x66;

static BATTERY_STATE: AtomicU32 = AtomicU32::new(0);
static BATTERY_RATE: AtomicI32 = AtomicI32::new(0);
static BATTERY_CAPACITY: AtomicU32 = AtomicU32::new(0);
static BATTERY_VOLTAGE: AtomicU32 = AtomicU32::new(0);
static THERMAL_TEMP: AtomicI32 = AtomicI32::new(0);
static LID_STATE: AtomicU8 = AtomicU8::new(1);
static LAST_QUERY: AtomicU8 = AtomicU8::new(0);
static LAST_POLL_TICK: AtomicU32 = AtomicU32::new(0);

static BATTERY_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
static THERMAL_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
static LID_PATH: crate::sync::spinlock::SpinLock<Option<alloc::string::String>> = crate::sync::spinlock::SpinLock::new(None);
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
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u32;
    let last = LAST_POLL_TICK.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 50 {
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
                }
                if let Some(aml::AmlValue::Integer(v)) = pkg.get(2) {
                    BATTERY_CAPACITY.store(*v as u32, Ordering::Relaxed);
                }
                if let Some(aml::AmlValue::Integer(v)) = pkg.get(3) {
                    BATTERY_VOLTAGE.store(*v as u32, Ordering::Relaxed);
                }
            }
        }
    }

    if let Some(path) = THERMAL_PATH.lock().clone() {
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_TMP") {
            THERMAL_TEMP.store(v as i32, Ordering::Relaxed);
        }
    }

    if let Some(path) = LID_PATH.lock().clone() {
        if let Some(aml::AmlValue::Integer(v)) = eval_method(&dsdt, &path, "_LID") {
            LID_STATE.store(v as u8, Ordering::Relaxed);
        }
    }
}

pub fn battery_state() -> u32 { BATTERY_STATE.load(Ordering::Relaxed) }
pub fn battery_rate() -> i32 { BATTERY_RATE.load(Ordering::Relaxed) }
pub fn battery_capacity() -> u32 { BATTERY_CAPACITY.load(Ordering::Relaxed) }
pub fn battery_voltage() -> u32 { BATTERY_VOLTAGE.load(Ordering::Relaxed) }
pub fn thermal_temp() -> i32 { THERMAL_TEMP.load(Ordering::Relaxed) }
pub fn lid_state() -> u8 { LID_STATE.load(Ordering::Relaxed) }
pub fn last_query() -> u8 { LAST_QUERY.load(Ordering::Relaxed) }
