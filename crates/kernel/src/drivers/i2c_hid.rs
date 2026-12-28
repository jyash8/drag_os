//! Intel DesignWare I2C controller + I2C-HID touchpad driver.
//!
//! The host laptop exposes I2C DesignWare controllers at `8086:51e8` and
//! `8086:51e9`, with an I2C-HID touchpad on one of them. This driver:
//! - maps BAR0 and programs the DesignWare master registers;
//! - scans the common I2C-HID addresses (`0x2c`, `0x20`);
//! - reads and validates the HID descriptor and report descriptor;
//! - resets and powers the device, then decodes input reports from the
//!   input register into the kernel evdev queue (`eventN`).
//!
//! Polling runs from the idle loop (`poll()`), throttled to ~8 ms. There
//! is no interrupt handler yet: the touchpad interrupt pin is not routed.
//! QEMU has no model for this device, so the probe is compile/boot-only
//! in the test environment.

use alloc::vec::Vec;
use alloc::vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::arch::x86_64::pci::PciAddress;
use crate::drivers::keyboard::{InputEvent, input_alloc_node, input_push, tablet_caps};
use crate::sync::spinlock::SpinLock;

const DW_IC_CON: usize = 0x00;
const DW_IC_TAR: usize = 0x04;
const DW_IC_DATA_CMD: usize = 0x10;
const DW_IC_SS_SCL_HCNT: usize = 0x14;
const DW_IC_SS_SCL_LCNT: usize = 0x18;
const DW_IC_FS_SCL_HCNT: usize = 0x1c;
const DW_IC_FS_SCL_LCNT: usize = 0x20;
const DW_IC_RAW_INTR_STAT: usize = 0x34;
const DW_IC_RX_TL: usize = 0x38;
const DW_IC_TX_TL: usize = 0x3c;
const DW_IC_ENABLE: usize = 0x6c;
const DW_IC_STATUS: usize = 0x70;
const DW_IC_TX_ABRT_SOURCE: usize = 0x80;
const DW_IC_ENABLE_STATUS: usize = 0x9c;

const IC_CON_MASTER: u32 = 1 << 0;
const IC_CON_SPEED_STD: u32 = 1 << 1;
const IC_CON_RESTART_EN: u32 = 1 << 5;
const IC_CON_SLAVE_DISABLE: u32 = 1 << 6;
const IC_STATUS_TFNF: u32 = 1 << 1;
const IC_STATUS_RFNE: u32 = 1 << 3;
const IC_STATUS_MST_ACTIVITY: u32 = 1 << 5;
const IC_RAW_INTR_TX_ABRT: u32 = 1 << 4;
const IC_CMD_READ: u32 = 1 << 8;
const IC_CMD_STOP: u32 = 1 << 9;
const IC_CMD_RESTART: u32 = 1 << 10;

const POLL_INTERVAL_TICKS: usize = 8;
const TIMEOUT_SPINS: usize = 200_000;

#[derive(Clone, Copy)]
struct DesignWareI2c {
    base: u64,
}

impl DesignWareI2c {
    fn new(base: u64) -> Self {
        Self { base }
    }

    #[inline]
    fn read32(&self, off: usize) -> u32 {
        // SAFETY: `base` is the mapped DesignWare MMIO window; offsets are
        // 4-byte aligned register offsets.
        unsafe { ((self.base + off as u64) as *const u32).read_volatile() }
    }

    #[inline]
    fn write32(&self, off: usize, value: u32) {
        // SAFETY: as `read32`; register offsets are 4-byte aligned.
        unsafe { ((self.base + off as u64) as *mut u32).write_volatile(value) }
    }

    fn disable(&self) {
        self.write32(DW_IC_ENABLE, 0);
        for _ in 0..TIMEOUT_SPINS {
            if self.read32(DW_IC_ENABLE_STATUS) & 1 == 0 {
                return;
            }
            core::hint::spin_loop();
        }
    }

    fn enable(&self) {
        self.write32(DW_IC_ENABLE, 1);
        for _ in 0..TIMEOUT_SPINS {
            if self.read32(DW_IC_ENABLE_STATUS) & 1 != 0 {
                return;
            }
            core::hint::spin_loop();
        }
    }

    fn init_master(&self) {
        self.disable();
        // Master, standard speed, restart enabled, slave disabled.
        let con = IC_CON_MASTER
            | IC_CON_SPEED_STD
            | IC_CON_RESTART_EN
            | IC_CON_SLAVE_DISABLE;
        self.write32(DW_IC_CON, con);
        // 100 kHz SCL with typical 50 MHz APB clock (kept conservative).
        self.write32(DW_IC_SS_SCL_HCNT, 600);
        self.write32(DW_IC_SS_SCL_LCNT, 700);
        self.write32(DW_IC_FS_SCL_HCNT, 200);
        self.write32(DW_IC_FS_SCL_LCNT, 300);
        self.write32(DW_IC_RX_TL, 0);
        self.write32(DW_IC_TX_TL, 0);
        self.enable();
    }

    /// Combined write-then-read transaction (`wr` bytes followed by `rd`
    /// bytes with a repeated start). Returns false on timeout/abort.
    fn transfer(&self, slave: u8, wr: &[u8], rd: &mut [u8]) -> bool {
        if wr.is_empty() && rd.is_empty() {
            return true;
        }
        self.disable();
        self.write32(DW_IC_TAR, (slave & 0x7f) as u32);
        self.enable();

        for (i, byte) in wr.iter().enumerate() {
            let mut spins = 0usize;
            while self.read32(DW_IC_STATUS) & IC_STATUS_TFNF == 0 {
                spins += 1;
                if spins >= TIMEOUT_SPINS {
                    self.disable();
                    return false;
                }
                core::hint::spin_loop();
            }
            let cmd = if rd.is_empty() && i + 1 == wr.len() {
                u32::from(*byte) | IC_CMD_STOP
            } else {
                u32::from(*byte)
            };
            self.write32(DW_IC_DATA_CMD, cmd);
        }

        let rd_len = rd.len();
        for (i, slot) in rd.iter_mut().enumerate() {
            let mut spins = 0usize;
            while self.read32(DW_IC_STATUS) & IC_STATUS_TFNF == 0 {
                spins += 1;
                if spins >= TIMEOUT_SPINS {
                    self.disable();
                    return false;
                }
                core::hint::spin_loop();
            }
            let mut cmd = IC_CMD_READ | IC_CMD_RESTART;
            if i + 1 == rd_len {
                cmd |= IC_CMD_STOP;
            }
            self.write32(DW_IC_DATA_CMD, cmd);
        }

        // Wait for all requested read bytes, or an abort/timeout.
        let mut received = 0usize;
        let mut spins = 0usize;
        while received < rd_len {
            if self.read32(DW_IC_RAW_INTR_STAT) & IC_RAW_INTR_TX_ABRT != 0 {
                let _ = self.read32(DW_IC_TX_ABRT_SOURCE);
                self.disable();
                return false;
            }
            if self.read32(DW_IC_STATUS) & IC_STATUS_RFNE != 0 {
                let value = self.read32(DW_IC_DATA_CMD) as u8;
                if received < rd_len {
                    rd[received] = value;
                    received += 1;
                }
                spins = 0;
                continue;
            }
            spins += 1;
            if spins >= TIMEOUT_SPINS {
                self.disable();
                return false;
            }
            core::hint::spin_loop();
        }
        // Wait until the master stops driving the bus.
        let mut spins = 0usize;
        while self.read32(DW_IC_STATUS) & IC_STATUS_MST_ACTIVITY != 0 {
            spins += 1;
            if spins >= TIMEOUT_SPINS {
                self.disable();
                return false;
            }
            core::hint::spin_loop();
        }
        self.disable();
        true
    }

    fn write_reg(&self, slave: u8, reg: u16, data: &[u8]) -> bool {
        let mut buf: [u8; 10] = [0; 10];
        if data.len() + 2 > buf.len() {
            return false;
        }
        buf[0] = reg as u8;
        buf[1] = (reg >> 8) as u8;
        buf[2..2 + data.len()].copy_from_slice(data);
        self.transfer(slave, &buf[..2 + data.len()], &mut [])
    }

    fn read_reg(&self, slave: u8, reg: u16, out: &mut [u8]) -> bool {
        let addr = [reg as u8, (reg >> 8) as u8];
        self.transfer(slave, &addr, out)
    }
}

#[derive(Clone, Copy)]
struct HidField {
    bit_offset: usize,
    bit_size: u32,
    count: u32,
    usage_page: u16,
    usage: u32,
    logical_min: i32,
    logical_max: i32,
    relative: bool,
    report_id: u8,
}

#[derive(Clone, Default)]
struct HidGlobals {
    usage_page: u16,
    logical_min: i32,
    logical_max: i32,
    report_size: u32,
    report_count: u32,
    report_id: u8,
}

struct ReportLayout {
    fields: Vec<HidField>,
    has_report_id: bool,
}

fn signed_value(bytes: &[u8], size: u32) -> i32 {
    let mut v: i64 = 0;
    let n = (size as usize).min(4).min(bytes.len());
    for (i, b) in bytes.iter().take(n).enumerate() {
        v |= i64::from(*b) << (i * 8);
    }
    if n > 0 && n * 8 < 32 && (v & (1i64 << (n * 8 - 1))) != 0 {
        v |= !0i64 << (n * 8);
    }
    v as i32
}

fn parse_report_descriptor(desc: &[u8]) -> ReportLayout {
    let mut fields = Vec::new();
    let mut globals = Vec::new();
    let mut g = HidGlobals::default();
    let mut usages: Vec<u32> = Vec::new();
    let mut usage_min: u32 = 0;
    let mut usage_max: u32 = 0;
    let mut bit_offset: usize = 0;
    let mut has_report_id = false;
    let mut i = 0usize;
    while i < desc.len() {
        let prefix = desc[i];
        i += 1;
        if prefix == 0xfe {
            // Long item: skip data.
            if i + 2 > desc.len() {
                break;
            }
            let size = desc[i] as usize;
            i += 3 + size;
            continue;
        }
        if prefix == 0x0c {
            // Long item (0x0c is actually short; keep conservative) — not used.
            continue;
        }
        let size_code = prefix & 0x03;
        let size = match size_code {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if i + size > desc.len() {
            break;
        }
        let data = &desc[i..i + size];
        i += size;
        let tag = (prefix >> 4) & 0x0f;
        let typ = (prefix >> 2) & 0x03;
        let unsigned = || -> u32 {
            let mut v = 0u32;
            for (j, b) in data.iter().enumerate() {
                v |= u32::from(*b) << (j * 8);
            }
            v
        };
        match typ {
            1 => match tag {
                0x0 => g.usage_page = unsigned() as u16,
                0x1 => g.logical_min = signed_value(data, size as u32),
                0x2 => g.logical_max = signed_value(data, size as u32),
                0x7 => g.report_size = unsigned(),
                0x8 => {
                    g.report_id = unsigned() as u8;
                    if g.report_id != 0 {
                        has_report_id = true;
                    }
                }
                0x9 => g.report_count = unsigned(),
                0xa => globals.push(g.clone()),
                0xb => {
                    if let Some(prev) = globals.pop() {
                        g = prev;
                    }
                }
                _ => {}
            },
            2 => match tag {
                0x0 => usages.push(unsigned()),
                0x1 => usage_min = unsigned(),
                0x2 => usage_max = unsigned(),
                _ => {}
            },
            0 => match tag {
                0x8 => {
                    // Input main item.
                    let flags = unsigned();
                    let constant = flags & 1 != 0;
                    let variable = flags & 2 != 0;
                    let relative = flags & 4 != 0;
                    if !constant {
                        let count = g.report_count.max(1);
                        let mut list = Vec::new();
                        if usage_min != 0 || usage_max != 0 {
                            for u in usage_min..=usage_max.max(usage_min) {
                                list.push(u);
                            }
                        }
                        if !usages.is_empty() {
                            list.clear();
                            list.extend_from_slice(&usages);
                        }
                        if list.is_empty() {
                            list.push(0);
                        }
                        if variable {
                            for idx in 0..count {
                                let usage = *list
                                    .get(idx as usize)
                                    .unwrap_or(list.last().unwrap_or(&0));
                                if fields.len() < 64 {
                                    fields.push(HidField {
                                        bit_offset,
                                        bit_size: g.report_size,
                                        count: 1,
                                        usage_page: g.usage_page,
                                        usage,
                                        logical_min: g.logical_min,
                                        logical_max: g.logical_max,
                                        relative,
                                        report_id: g.report_id,
                                    });
                                }
                                bit_offset += g.report_size as usize;
                            }
                        } else {
                            for usage in list {
                                if fields.len() < 64 {
                                    fields.push(HidField {
                                        bit_offset,
                                        bit_size: g.report_size,
                                        count,
                                        usage_page: g.usage_page,
                                        usage,
                                        logical_min: g.logical_min,
                                        logical_max: g.logical_max,
                                        relative,
                                        report_id: g.report_id,
                                    });
                                }
                                bit_offset += (g.report_size * count) as usize;
                            }
                        }
                        usage_min = 0;
                        usage_max = 0;
                        usages.clear();
                    } else {
                        bit_offset += (g.report_size * g.report_count) as usize;
                        usage_min = 0;
                        usage_max = 0;
                        usages.clear();
                    }
                }
                0x9 | 0xa | 0xb | 0xc => {
                    usage_min = 0;
                    usage_max = 0;
                    usages.clear();
                }
                _ => {}
            },
            _ => {}
        }
    }
    ReportLayout {
        fields,
        has_report_id,
    }
}

fn read_bits(data: &[u8], bit_offset: usize, bit_size: u32) -> Option<u64> {
    if bit_size == 0 || bit_size > 32 {
        return None;
    }
    let end = bit_offset.checked_add(bit_size as usize)?;
    if end > data.len() * 8 {
        return None;
    }
    let mut value = 0u64;
    for bit in 0..bit_size as usize {
        let pos = bit_offset + bit;
        let byte = data[pos / 8];
        let set = (byte >> (pos % 8)) & 1;
        value |= u64::from(set) << bit;
    }
    Some(value)
}

fn push_event(minor: usize, type_: u16, code: u16, value: i32) {
    // SAFETY: `input_push` stamps the time and enqueues into the device's
    // per-open queues; `minor` is the allocated evdev node.
    input_push(
        InputEvent {
            time_sec: 0,
            time_usec: 0,
            type_,
            code,
            value,
        },
        minor,
    );
}

fn decode_report(layout: &ReportLayout, minor: usize, report: &[u8], max_len: usize) {
    let len = report.len().min(max_len);
    if len == 0 {
        return;
    }
    let (data, report_id) = if layout.has_report_id {
        (&report[1..len], report[0])
    } else {
        (&report[..len], 0)
    };
    let mut any = false;
    for field in &layout.fields {
        if layout.has_report_id && field.report_id != 0 && field.report_id != report_id {
            continue;
        }
        let base_bits = if layout.has_report_id { 0 } else { 0 };
        let offset = field.bit_offset.saturating_sub(base_bits);
        let count = field.count.max(1);
        for idx in 0..count {
            let Some(raw) = read_bits(
                data,
                offset + (idx * field.bit_size) as usize,
                field.bit_size,
            ) else {
                continue;
            };
            let mut raw_i = raw as i64;
            if field.logical_min < 0 && field.bit_size < 64 {
                let sign = 1i64 << (field.bit_size - 1);
                if raw_i & sign != 0 {
                    raw_i -= 1i64 << field.bit_size;
                }
            }
            let raw_i = raw_i as i32;
            match (field.usage_page, field.usage) {
                (0x01, 0x30) | (0x01, 0x31) => {
                    let (axis, full) = if field.usage == 0x30 { (0u16, 32767i32) } else { (1u16, 32767i32) };
                    if field.relative {
                        push_event(minor, 0x02 /* EV_REL */, axis, raw_i);
                    } else {
                        let lo = field.logical_min;
                        let hi = field.logical_max.max(lo + 1);
                        let scaled = ((i64::from(raw_i - lo) * i64::from(full))
                            / i64::from(hi - lo))
                            .clamp(0, i64::from(full)) as i32;
                        push_event(minor, 0x03 /* EV_ABS */, axis, scaled);
                    }
                    any = true;
                }
                (0x01, 0x38) => {
                    // Scroll wheel (relative).
                    push_event(minor, 0x02 /* EV_REL */, 8 /* REL_WHEEL */, raw_i);
                    any = true;
                }
                (0x0d, 0x42) => {
                    // Tip pressure -> ABS_PRESSURE (code 24).
                    push_event(minor, 0x03 /* EV_ABS */, 24, raw_i);
                    any = true;
                }
                (0x09, 1..=8) => {
                    let btn_code = 0x110 + (field.usage as i32 - 1); // BTN_LEFT..BTN_8
                    push_event(minor, 0x01 /* EV_KEY */, btn_code as u16, if raw_i != 0 { 1 } else { 0 });
                    any = true;
                }
                (0x0d, 0x54) => {
                    // Contact count (informational; stored, no event).
                    let _ = raw_i;
                }
                (0x0d, 0x51) => {
                    // Contact identifier (multi-touch). Emit as a separate
                    // event on a high code so userspace can track contacts.
                    push_event(minor, 0x03 /* EV_ABS */, 47 /* ABS_MT_SLOT */, raw_i);
                    any = true;
                }
                (0x0d, 0x35) => {
                    // ABS_MT_POSITION_X (code 53).
                    push_event(minor, 0x03 /* EV_ABS */, 53, raw_i);
                    any = true;
                }
                (0x0d, 0x36) => {
                    // ABS_MT_POSITION_Y (code 54).
                    push_event(minor, 0x03 /* EV_ABS */, 54, raw_i);
                    any = true;
                }
                (0x0d, 0x3a) => {
                    // ABS_MT_PRESSURE (code 58).
                    push_event(minor, 0x03 /* EV_ABS */, 58, raw_i);
                    any = true;
                }
                (0x0d, 0x48) => {
                    // ABS_MT_TOUCH_MAJOR (code 48).
                    push_event(minor, 0x03 /* EV_ABS */, 48, raw_i);
                    any = true;
                }
                (0x0d, 0x49) => {
                    // ABS_MT_TOUCH_MINOR (code 49).
                    push_event(minor, 0x03 /* EV_ABS */, 49, raw_i);
                    any = true;
                }
                (0x0d, 0x44) => {
                    // In-range (touch active). Treat as a button.
                    push_event(minor, 0x01 /* EV_KEY */, 330 /* BTN_TOUCH */, if raw_i != 0 { 1 } else { 0 });
                    any = true;
                }
                (0x0d, 0x45) => {
                    // Touch (contact present).
                    push_event(minor, 0x01 /* EV_KEY */, 330 /* BTN_TOUCH */, if raw_i != 0 { 1 } else { 0 });
                    any = true;
                }
                (0x0d, 0x30) => {
                    // Digitizer tip switch -> primary button.
                    push_event(minor, 0x01 /* EV_KEY */, 272, if raw_i != 0 { 1 } else { 0 });
                    any = true;
                }
                _ => {}
            }
        }
    }
    if any {
        push_event(minor, 0x00 /* EV_SYN */, 0x00, 0);
    }
}

struct I2cHid {
    i2c: DesignWareI2c,
    slave: u8,
    input_reg: u16,
    max_input: usize,
    layout: ReportLayout,
    minor: usize,
    last_report: [u8; 64],
    last_len: usize,
}

impl I2cHid {
    fn probe(i2c: DesignWareI2c, slave: u8) -> Option<Self> {
        let mut len_buf = [0u8; 2];
        if !i2c.read_reg(slave, 0x0001, &mut len_buf) {
            return None;
        }
        let desc_len = u16::from_le_bytes(len_buf) as usize;
        if !(30..=4096).contains(&desc_len) {
            return None;
        }
        let mut desc = vec![0u8; desc_len];
        if !i2c.read_reg(slave, 0x0001, &mut desc) {
            return None;
        }
        let report_len = u16::from_le_bytes([desc[4], desc[5]]) as usize;
        let report_reg = u16::from_le_bytes([desc[6], desc[7]]);
        let input_reg = u16::from_le_bytes([desc[8], desc[9]]);
        let max_input_raw = u16::from_le_bytes([desc[10], desc[11]]) as usize;
        if report_len == 0 || report_len > 4096 {
            return None;
        }
        let max_input = max_input_raw.clamp(1, 64);
        let mut report = vec![0u8; report_len];
        if !i2c.read_reg(slave, report_reg, &mut report) {
            return None;
        }
        // The report descriptor register is prefixed with its 2-byte
        // length on some firmware; strip it if present and matching.
        let desc_slice: &[u8] = if report_len > 2
            && u16::from_le_bytes([report[0], report[1]]) as usize == report_len - 2
        {
            &report[2..]
        } else {
            &report[..]
        };
        let layout = parse_report_descriptor(desc_slice);
        // Reset, wait, then power on.
        let _ = i2c.write_reg(slave, 0x0005, &[0x01, 0x00, 0x00, 0x00]);
        crate::linuxkpi::hooks::mdelay(20);
        let _ = i2c.write_reg(slave, 0x0005, &[0x08, 0x00, 0x00, 0x00]);
        crate::linuxkpi::hooks::mdelay(10);
        let minor = input_alloc_node(tablet_caps("dragos-i2chid", 32767, 32767));
        crate::fs::sysfs::sysfs_register_input(minor, crate::fs::sysfs::EVDEV_CAPS_MOUSE);
        crate::println!(
            "[i2c-hid] touchpad slave={:#04x} input_reg={:#06x} max_input={} fields={} event{}",
            slave,
            input_reg,
            max_input,
            layout.fields.len(),
            minor
        );
        Some(Self {
            i2c,
            slave,
            input_reg,
            max_input,
            layout,
            minor,
            last_report: [0; 64],
            last_len: 0,
        })
    }
}

static I2C_HID: SpinLock<Option<I2cHid>> = SpinLock::named("I2C_HID", None);
static LAST_POLL_TICK: AtomicUsize = AtomicUsize::new(0);
static I2C_IRQ_GSI: AtomicU32 = AtomicU32::new(u32::MAX);
static I2C_IRQ_ROUTED: AtomicBool = AtomicBool::new(false);
static I2C_IRQ_DIRTY: AtomicBool = AtomicBool::new(false);
static I2C_IRQ_DEV_ID: u8 = 0;
static I2C_IRQ_LOCK: crate::sync::spinlock::SpinLock<()> =
    crate::sync::spinlock::SpinLock::named("I2C_IRQ", ());

extern "C" fn i2c_irq_handler(_irq: core::ffi::c_int, _dev_id: *mut core::ffi::c_void) -> core::ffi::c_int {
    I2C_IRQ_DIRTY.store(true, Ordering::Release);
    crate::linuxkpi::irq::IRQ_HANDLED
}

/// Route the I2C controller interrupt line to a free KPI vector. The handler
/// only sets a dirty flag; the actual I2C-HID read runs in process context
/// from `poll()`. Polling remains the fallback when no line is available.
pub fn route_irq() -> bool {
    if I2C_IRQ_ROUTED.load(Ordering::Acquire) {
        return true;
    }
    let gsi = I2C_IRQ_GSI.load(Ordering::Relaxed);
    if gsi == u32::MAX {
        return false;
    }
    if !crate::arch::x86_64::ioapic::init_ioapic() {
        return false;
    }
    let _guard = I2C_IRQ_LOCK.lock();
    if I2C_IRQ_ROUTED.load(Ordering::Acquire) {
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
    let dev_id = core::ptr::addr_of!(I2C_IRQ_DEV_ID) as *mut core::ffi::c_void;
    let rc = crate::linuxkpi::irq::request_irq(
        vector,
        Some(i2c_irq_handler),
        0,
        b"i2c-hid\0".as_ptr() as *const core::ffi::c_char,
        dev_id,
    );
    if rc != 0 {
        crate::linuxkpi::irq::free_irq_vector(vector);
        return false;
    }
    I2C_IRQ_ROUTED.store(true, Ordering::Release);
    true
}

/// Probe an Intel DesignWare I2C controller and attach an I2C-HID device
/// if one answers at the standard addresses.
pub fn init_pci(bus: u8, device: u8, function: u8) -> bool {
    if I2C_HID.lock().is_some() {
        return false;
    }
    let pci = PciAddress::new(bus, device, function);
    pci.enable_memory_and_master();
    let gsi = unsafe { pci.read_config_u8(0x3C) };
    if gsi != 0 && gsi != 0xFF {
        I2C_IRQ_GSI.store(gsi as u32, Ordering::Relaxed);
    }
    let Some((phys, size)) = pci.read_bar(0) else {
        return false;
    };
    if size < 0x100 {
        return false;
    }
    let Ok((mmio, _)) = pci.map_bar(0) else {
        return false;
    };
    let i2c = DesignWareI2c::new(mmio.0);
    i2c.init_master();
    crate::dprintln!(
        "[i2c] DesignWare probe {:02x}:{:02x}.{} bar={:#x} size={:#x}",
        bus,
        device,
        function,
        phys.as_u64(),
        size
    );
    for slave in [0x2c, 0x20] {
        if let Some(hid) = I2cHid::probe(i2c, slave) {
            *I2C_HID.lock() = Some(hid);
            let _ = route_irq();
            return true;
        }
    }
    false
}

/// Poll the touchpad input register from the idle loop (throttled).
pub fn poll() {
    let dirty = I2C_IRQ_DIRTY.swap(false, Ordering::AcqRel);
    let now = crate::time::TICKS.load(Ordering::Relaxed);
    let last = LAST_POLL_TICK.load(Ordering::Relaxed);
    if !dirty && now.saturating_sub(last) < POLL_INTERVAL_TICKS {
        return;
    }
    let Some(mut guard) = I2C_HID.try_lock() else {
        return;
    };
    let Some(hid) = guard.as_mut() else {
        return;
    };
    LAST_POLL_TICK.store(now, Ordering::Relaxed);
    let mut report = [0u8; 64];
    if !hid
        .i2c
        .read_reg(hid.slave, hid.input_reg, &mut report[..hid.max_input])
    {
        return;
    }
    // I2C-HID input register returns a 2-byte length prefix followed by
    // the report bytes. Strip the prefix before decoding; a zero length
    // means "no new report".
    let raw_len = u16::from_le_bytes([report[0], report[1]]) as usize;
    if raw_len == 0 || raw_len > hid.max_input.saturating_sub(2) {
        return;
    }
    // Dedup on the full raw input-register contents (length prefix included).
    if hid.last_len == hid.max_input
        && hid.last_report[..hid.max_input] == report[..hid.max_input]
    {
        return;
    }
    hid.last_len = hid.max_input;
    hid.last_report[..hid.max_input].copy_from_slice(&report[..hid.max_input]);
    decode_report(
        &hid.layout,
        hid.minor,
        &report[2..2 + raw_len],
        raw_len,
    );
}
