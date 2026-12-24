//! The kernel boundary: everything this crate needs from the kernel is a
//! plain function pointer installed once at boot. Keeps the dependency
//! arrow kernel -> kernel-sync only.
use core::sync::atomic::{AtomicUsize, Ordering};

/// MUST equal the kernel's `smp::MAX_CPUS` (AGENTS.md §16.2): it sizes the
/// per-CPU diagnostic arrays and cannot be a runtime hook. Pinned here
/// deliberately - re-check when MAX_CPUS changes.
pub const MAX_CPUS: usize = 4;

const N_HOOKS: usize = 21;
const H_CPU: usize = 0;
const H_LOG: usize = 1;
const H_IRQ_ENABLED: usize = 2;
const H_IRQ_SAVE: usize = 3;
const H_IRQ_RESTORE: usize = 4;
const H_CALLER_RIP: usize = 5;
const H_STACK_WORDS: usize = 6;
const H_RSP: usize = 7;
const H_YIELD: usize = 8;
const H_SERVICE: usize = 9;
const H_SERVICE_INTERVAL: usize = 10;
const H_TID: usize = 11;
const H_PENDING_TAG: usize = 12;
const H_DEBUGCON: usize = 13;
const H_DEALLOC: usize = 14;
const H_RQ_LISTING: usize = 15;
const H_TICKS: usize = 16;
const H_SLEEP: usize = 17;
const H_HAS_THREAD: usize = 18;
const H_CURRENT_TID: usize = 19;
const H_HOLDER_DUMP: usize = 20;

/// Plain-data snapshot handed to the kernel's `holder_dump` diagnostic hook
/// when a `RawSpinLock` hits the 50M-spin threshold (`cfg(feature = "diag")`).
#[derive(Clone, Copy)]
pub struct HolderInfo {
    pub lock_addr: usize,
    pub name: [u8; 32],
    pub holder_cpu: u8,
    pub holder_tid: u64,
    pub holder_rsp: u64,
    pub holder_line: u32,
    pub holder_file_ptr: u64,
    pub holder_file_len: u32,
    pub spins: u64,
}

static RAW: [AtomicUsize; N_HOOKS] = [const { AtomicUsize::new(0) }; N_HOOKS];

fn store(idx: usize, f: usize) {
    RAW[idx].store(f, Ordering::Release);
}

#[inline]
fn raw(idx: usize) -> usize {
    RAW[idx].load(Ordering::Relaxed)
}

macro_rules! hook0 {
    ($fname:ident, $idx:expr, $ret:ty, $default:expr) => {
        #[inline]
        pub fn $fname() -> $ret {
            let f = raw($idx);
            if f == 0 {
                return $default;
            }
            // SAFETY: install_* stores only a fn() -> R with this signature.
            let f: fn() -> $ret = unsafe { core::mem::transmute(f) };
            f()
        }
    };
}

hook0!(cpu_id, H_CPU, u32, 0);
hook0!(irq_enabled, H_IRQ_ENABLED, bool, true);
hook0!(irq_save, H_IRQ_SAVE, u64, 0);
hook0!(caller_rip, H_CALLER_RIP, u64, 0);
hook0!(stack_words, H_STACK_WORDS, [u64; 8], [0; 8]);
hook0!(rsp, H_RSP, u64, 0);
hook0!(service_interval, H_SERVICE_INTERVAL, u64, 1 << 16);
hook0!(tid, H_TID, u64, 0);
hook0!(pending_tag, H_PENDING_TAG, &'static str, "");
hook0!(debugcon_state, H_DEBUGCON, (bool, u8), (false, u8::MAX));
hook0!(ticks, H_TICKS, u64, 0);
hook0!(has_current_thread, H_HAS_THREAD, bool, false);

pub fn irq_restore(flags: u64) {
    let f = raw(H_IRQ_RESTORE);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn(u64).
    let f: fn(u64) = unsafe { core::mem::transmute(f) };
    f(flags)
}

pub fn yield_now(spins: u64) {
    let f = raw(H_YIELD);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn(u64).
    let f: fn(u64) = unsafe { core::mem::transmute(f) };
    f(spins)
}

pub fn service_ipi() {
    let f = raw(H_SERVICE);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn().
    let f: fn() = unsafe { core::mem::transmute(f) };
    f()
}

pub fn sleep_ticks(deadline: u64) {
    let f = raw(H_SLEEP);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn(u64).
    let f: fn(u64) = unsafe { core::mem::transmute(f) };
    f(deadline)
}

pub fn dealloc_phase(cpu: usize) -> (u64, u64, u64) {
    let f = raw(H_DEALLOC);
    if f == 0 {
        return (0, 0, 0);
    }
    // SAFETY: install stores only fn(usize) -> (u64, u64, u64).
    let f: fn(usize) -> (u64, u64, u64) = unsafe { core::mem::transmute(f) };
    f(cpu)
}

pub fn rq_listing(cpu: usize) -> Option<alloc::string::String> {
    let f = raw(H_RQ_LISTING);
    if f == 0 {
        return None;
    }
    // SAFETY: install stores only fn(usize) -> Option<String>.
    let f: fn(usize) -> Option<alloc::string::String> = unsafe { core::mem::transmute(f) };
    f(cpu)
}

pub fn current_tid() -> Option<u64> {
    let f = raw(H_CURRENT_TID);
    if f == 0 {
        return None;
    }
    // SAFETY: install stores only fn() -> Option<u64>.
    let f: fn() -> Option<u64> = unsafe { core::mem::transmute(f) };
    f()
}

pub fn log(args: core::fmt::Arguments) {
    let f = raw(H_LOG);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn(Arguments).
    let f: fn(core::fmt::Arguments) = unsafe { core::mem::transmute(f) };
    f(args)
}

pub fn holder_dump(info: &HolderInfo) {
    let f = raw(H_HOLDER_DUMP);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn(&HolderInfo).
    let f: fn(&HolderInfo) = unsafe { core::mem::transmute(f) };
    f(info)
}

/// Everything the kernel installs, in one call site (see kernel `init`).
pub struct Install {
    pub cpu_id: fn() -> u32,
    pub log: fn(core::fmt::Arguments),
    pub irq_enabled: fn() -> bool,
    pub irq_save: fn() -> u64,
    pub irq_restore: fn(u64),
    pub caller_rip: fn() -> u64,
    pub stack_words: fn() -> [u64; 8],
    pub rsp: fn() -> u64,
    pub yield_now: fn(u64),
    pub service_ipi: fn(),
    pub service_interval: fn() -> u64,
    pub tid: fn() -> u64,
    pub pending_tag: fn() -> &'static str,
    pub debugcon_state: fn() -> (bool, u8),
    pub dealloc_phase: fn(usize) -> (u64, u64, u64),
    pub rq_listing: fn(usize) -> Option<alloc::string::String>,
    pub ticks: fn() -> u64,
    pub sleep_ticks: fn(u64),
    pub has_current_thread: fn() -> bool,
    pub current_tid: fn() -> Option<u64>,
    pub holder_dump: fn(&HolderInfo),
}

pub fn install(i: Install) {
    store(H_CPU, i.cpu_id as usize);
    store(H_LOG, i.log as usize);
    store(H_IRQ_ENABLED, i.irq_enabled as usize);
    store(H_IRQ_SAVE, i.irq_save as usize);
    store(H_IRQ_RESTORE, i.irq_restore as usize);
    store(H_CALLER_RIP, i.caller_rip as usize);
    store(H_STACK_WORDS, i.stack_words as usize);
    store(H_RSP, i.rsp as usize);
    store(H_YIELD, i.yield_now as usize);
    store(H_SERVICE, i.service_ipi as usize);
    store(H_SERVICE_INTERVAL, i.service_interval as usize);
    store(H_TID, i.tid as usize);
    store(H_PENDING_TAG, i.pending_tag as usize);
    store(H_DEBUGCON, i.debugcon_state as usize);
    store(H_DEALLOC, i.dealloc_phase as usize);
    store(H_RQ_LISTING, i.rq_listing as usize);
    store(H_TICKS, i.ticks as usize);
    store(H_SLEEP, i.sleep_ticks as usize);
    store(H_HAS_THREAD, i.has_current_thread as usize);
    store(H_CURRENT_TID, i.current_tid as usize);
    store(H_HOLDER_DUMP, i.holder_dump as usize);
}

/// Format to the kernel log through the installed hook (same call shape
/// as the kernel's `dprintln!`).
#[macro_export]
macro_rules! dprintln {
    ($($t:tt)*) => {
        $crate::hooks::log(format_args!($($t)*))
    };
}
