//! The kernel boundary for `kernel-ipc`: every kernel service is a plain
//! function pointer installed once at boot via [`install`].
//! Mirrors `crates/kernel-sync/src/hooks.rs`.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use kernel_sync::spinlock::SpinLock;

const N_HOOKS: usize = 20;
const H_LOG: usize = 0;
const H_PID: usize = 1;
const H_RT_NANOS: usize = 2;
const H_TICKS: usize = 3;
const H_PIPE_SEQ: usize = 4;
const H_WAKE_PIPE: usize = 5;
const H_PARK_PIPE: usize = 6;
const H_SIGNAL_READY: usize = 7;
const H_VALIDATE_USER: usize = 8;
const H_READ_CSTRING: usize = 9;
const H_MQ_PERM: usize = 10;
const H_MQ_UID_GID: usize = 11;
const H_MQ_INSTALL_FD: usize = 12;
const H_MQ_LOOKUP_FD: usize = 13;
const H_MQ_SET_NONBLOCK: usize = 14;
const H_MQ_GET_FLAGS: usize = 15;
const H_MQ_SIGNAL: usize = 16;
const H_SHM_ALLOC: usize = 17;
const H_SHM_FREE: usize = 18;
const H_SHM_ATTACH: usize = 19;

// Extra hooks for shm_detach, mq_current_creds, record_pipe_baseline.
static H_SHM_DETACH_FN: AtomicUsize = AtomicUsize::new(0);
static H_MQ_CURRENT_CREDS_FN: AtomicUsize = AtomicUsize::new(0);
static H_RECORD_PIPE_BASELINE_FN: AtomicUsize = AtomicUsize::new(0);

static RAW: [AtomicUsize; N_HOOKS] = [const { AtomicUsize::new(0) }; N_HOOKS];

fn store(idx: usize, f: usize) {
    RAW[idx].store(f, Ordering::Release);
}

#[inline]
fn raw(idx: usize) -> usize {
    RAW[idx].load(Ordering::Relaxed)
}

/// Snapshot of the caller's credentials for `mq_open` / `mq_unlink` checks.
#[derive(Clone, Copy, Debug)]
pub struct MqCreds {
    pub euid: u32,
    pub egid: u32,
    pub uid: u32,
    pub gid: u32,
    pub umask: u32,
    pub cap_effective: u32,
    pub bypasses_dac: bool,
}

/// Everything the kernel installs once at boot.
pub struct Install {
    pub log: fn(core::fmt::Arguments),
    pub current_pid: fn() -> u64,
    pub realtime_nanos: fn() -> i64,
    pub ticks: fn() -> u64,
    pub pipe_wake_seq: fn() -> u64,
    pub record_pipe_baseline: fn(),
    pub wake_pipe_waiters: fn(),
    pub park_pipe_wait: fn(Option<u64>),
    pub signal_ready: fn() -> u64,
    pub validate_user_range: fn(u64, usize, bool) -> bool,
    pub read_user_cstring: fn(u64) -> Option<String>,
    pub mq_perm_check: fn(u32, u32, u32, u64) -> u64,
    pub mq_uid_gid: fn() -> (u32, u32),
    pub mq_current_creds: fn() -> MqCreds,
    pub mq_install_fd: fn(Arc<SpinLock<crate::mqueue::MQueue>>, u64) -> Result<u64, u64>,
    pub mq_lookup_fd: fn(i32) -> Result<(Arc<SpinLock<crate::mqueue::MQueue>>, u64), u64>,
    pub mq_set_nonblock: fn(i32, bool) -> Result<(), u64>,
    pub mq_get_flags: fn(i32) -> Result<u64, u64>,
    pub mq_deliver_signal: fn(u64, i32, i32, u64),
    pub shm_alloc_pages: fn(usize) -> Option<u64>,
    pub shm_free_pages: fn(u64, usize),
    pub shm_attach: fn(i32, u64, i32, u64, usize) -> Result<u64, u64>,
    pub shm_detach: fn(u64, fn(i32) -> u64) -> Result<(i32, bool), u64>,
}

pub fn install(i: Install) {
    store(H_LOG, i.log as usize);
    store(H_PID, i.current_pid as usize);
    store(H_RT_NANOS, i.realtime_nanos as usize);
    store(H_TICKS, i.ticks as usize);
    store(H_PIPE_SEQ, i.pipe_wake_seq as usize);
    store(H_WAKE_PIPE, i.wake_pipe_waiters as usize);
    store(H_PARK_PIPE, i.park_pipe_wait as usize);
    store(H_SIGNAL_READY, i.signal_ready as usize);
    store(H_VALIDATE_USER, i.validate_user_range as usize);
    store(H_READ_CSTRING, i.read_user_cstring as usize);
    store(H_MQ_PERM, i.mq_perm_check as usize);
    store(H_MQ_UID_GID, i.mq_uid_gid as usize);
    store(H_MQ_INSTALL_FD, i.mq_install_fd as usize);
    store(H_MQ_LOOKUP_FD, i.mq_lookup_fd as usize);
    store(H_MQ_SET_NONBLOCK, i.mq_set_nonblock as usize);
    store(H_MQ_GET_FLAGS, i.mq_get_flags as usize);
    store(H_MQ_SIGNAL, i.mq_deliver_signal as usize);
    store(H_SHM_ALLOC, i.shm_alloc_pages as usize);
    store(H_SHM_FREE, i.shm_free_pages as usize);
    store(H_SHM_ATTACH, i.shm_attach as usize);
    H_SHM_DETACH_FN.store(i.shm_detach as usize, Ordering::Release);
    H_MQ_CURRENT_CREDS_FN.store(i.mq_current_creds as usize, Ordering::Release);
    H_RECORD_PIPE_BASELINE_FN.store(i.record_pipe_baseline as usize, Ordering::Release);
}

pub fn log(args: core::fmt::Arguments) {
    let f = raw(H_LOG);
    if f == 0 { return; }
    // SAFETY: install stores only fn(Arguments).
    let f: fn(core::fmt::Arguments) = unsafe { core::mem::transmute(f) };
    f(args)
}

#[inline]
pub fn current_pid() -> u64 {
    let f = raw(H_PID);
    if f == 0 { return 0; }
    // SAFETY: install stores only fn() -> u64.
    let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn realtime_nanos() -> i64 {
    let f = raw(H_RT_NANOS);
    if f == 0 { return 0; }
    // SAFETY: install stores only fn() -> i64.
    let f: fn() -> i64 = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn ticks() -> u64 {
    let f = raw(H_TICKS);
    if f == 0 { return 0; }
    // SAFETY: install stores only fn() -> u64.
    let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn pipe_wake_seq() -> u64 {
    let f = raw(H_PIPE_SEQ);
    if f == 0 { return 0; }
    // SAFETY: install stores only fn() -> u64.
    let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn record_pipe_baseline() {
    let f = H_RECORD_PIPE_BASELINE_FN.load(Ordering::Relaxed);
    if f == 0 { return; }
    // SAFETY: install stores only fn().
    let f: fn() = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn wake_pipe_waiters() {
    let f = raw(H_WAKE_PIPE);
    if f == 0 { return; }
    // SAFETY: install stores only fn().
    let f: fn() = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn park_pipe_wait(deadline: Option<u64>) {
    let f = raw(H_PARK_PIPE);
    if f == 0 { return; }
    // SAFETY: install stores only fn(Option<u64>).
    let f: fn(Option<u64>) = unsafe { core::mem::transmute(f) };
    f(deadline)
}

#[inline]
pub fn signal_ready() -> u64 {
    let f = raw(H_SIGNAL_READY);
    if f == 0 { return 0; }
    // SAFETY: install stores only fn() -> u64.
    let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn validate_user_range(addr: u64, len: usize, write: bool) -> bool {
    let f = raw(H_VALIDATE_USER);
    if f == 0 { return false; }
    // SAFETY: install stores only fn(u64, usize, bool) -> bool.
    let f: fn(u64, usize, bool) -> bool = unsafe { core::mem::transmute(f) };
    f(addr, len, write)
}

#[inline]
pub fn read_user_cstring(ptr: u64) -> Option<String> {
    let f = raw(H_READ_CSTRING);
    if f == 0 { return None; }
    // SAFETY: install stores only fn(u64) -> Option<String>.
    let f: fn(u64) -> Option<String> = unsafe { core::mem::transmute(f) };
    f(ptr)
}

#[inline]
pub fn mq_perm_check(mode: u32, uid: u32, gid: u32, accmode: u64) -> u64 {
    let f = raw(H_MQ_PERM);
    if f == 0 { return 0; }
    // SAFETY: install stores only fn(u32, u32, u32, u64) -> u64.
    let f: fn(u32, u32, u32, u64) -> u64 = unsafe { core::mem::transmute(f) };
    f(mode, uid, gid, accmode)
}

#[inline]
pub fn mq_uid_gid() -> (u32, u32) {
    let f = raw(H_MQ_UID_GID);
    if f == 0 { return (0, 0); }
    // SAFETY: install stores only fn() -> (u32, u32).
    let f: fn() -> (u32, u32) = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn mq_current_creds() -> MqCreds {
    let f = H_MQ_CURRENT_CREDS_FN.load(Ordering::Relaxed);
    if f == 0 { return MqCreds { euid: 0, egid: 0, uid: 0, gid: 0, umask: 0o022, cap_effective: 0, bypasses_dac: true }; }
    // SAFETY: install stores only fn() -> MqCreds.
    let f: fn() -> MqCreds = unsafe { core::mem::transmute(f) };
    f()
}

#[inline]
pub fn mq_install_fd(queue: Arc<SpinLock<crate::mqueue::MQueue>>, flags: u64) -> Result<u64, u64> {
    let f = raw(H_MQ_INSTALL_FD);
    if f == 0 { return Err((-38i64) as u64); }
    // SAFETY: install stores only fn(Arc<SpinLock<MQueue>>, u64) -> Result<u64, u64>.
    let f: fn(Arc<SpinLock<crate::mqueue::MQueue>>, u64) -> Result<u64, u64> =
        unsafe { core::mem::transmute(f) };
    f(queue, flags)
}

#[inline]
pub fn mq_lookup_fd(mqdes: i32) -> Result<(Arc<SpinLock<crate::mqueue::MQueue>>, u64), u64> {
    let f = raw(H_MQ_LOOKUP_FD);
    if f == 0 { return Err((-9i64) as u64); }
    // SAFETY: install stores only fn(i32) -> Result<(Arc<SpinLock<MQueue>>, u64), u64>.
    let f: fn(i32) -> Result<(Arc<SpinLock<crate::mqueue::MQueue>>, u64), u64> =
        unsafe { core::mem::transmute(f) };
    f(mqdes)
}

#[inline]
pub fn mq_set_nonblock(mqdes: i32, nonblock: bool) -> Result<(), u64> {
    let f = raw(H_MQ_SET_NONBLOCK);
    if f == 0 { return Err((-9i64) as u64); }
    // SAFETY: install stores only fn(i32, bool) -> Result<(), u64>.
    let f: fn(i32, bool) -> Result<(), u64> = unsafe { core::mem::transmute(f) };
    f(mqdes, nonblock)
}

#[inline]
pub fn mq_get_flags(mqdes: i32) -> Result<u64, u64> {
    let f = raw(H_MQ_GET_FLAGS);
    if f == 0 { return Err((-9i64) as u64); }
    // SAFETY: install stores only fn(i32) -> Result<u64, u64>.
    let f: fn(i32) -> Result<u64, u64> = unsafe { core::mem::transmute(f) };
    f(mqdes)
}

#[inline]
pub fn mq_deliver_signal(pid: u64, signo: i32, code: i32, value: u64) {
    let f = raw(H_MQ_SIGNAL);
    if f == 0 { return; }
    // SAFETY: install stores only fn(u64, i32, i32, u64).
    let f: fn(u64, i32, i32, u64) = unsafe { core::mem::transmute(f) };
    f(pid, signo, code, value)
}

#[inline]
pub fn shm_alloc_pages(pages: usize) -> Option<u64> {
    let f = raw(H_SHM_ALLOC);
    if f == 0 { return None; }
    // SAFETY: install stores only fn(usize) -> Option<u64>.
    let f: fn(usize) -> Option<u64> = unsafe { core::mem::transmute(f) };
    f(pages)
}

#[inline]
pub fn shm_free_pages(phys: u64, pages: usize) {
    let f = raw(H_SHM_FREE);
    if f == 0 { return; }
    // SAFETY: install stores only fn(u64, usize).
    let f: fn(u64, usize) = unsafe { core::mem::transmute(f) };
    f(phys, pages)
}

#[inline]
pub fn shm_attach(shmid: i32, shmaddr: u64, shmflg: i32, seg_phys: u64, pages: usize) -> Result<u64, u64> {
    let f = raw(H_SHM_ATTACH);
    if f == 0 { return Err((-38i64) as u64); }
    // SAFETY: install stores only fn(i32, u64, i32, u64, usize) -> Result<u64, u64>.
    let f: fn(i32, u64, i32, u64, usize) -> Result<u64, u64> =
        unsafe { core::mem::transmute(f) };
    f(shmid, shmaddr, shmflg, seg_phys, pages)
}

#[inline]
pub fn shm_detach(shmaddr: u64, get_seg_len: fn(i32) -> u64) -> Result<(i32, bool), u64> {
    let f = H_SHM_DETACH_FN.load(Ordering::Relaxed);
    if f == 0 { return Err((-38i64) as u64); }
    // SAFETY: install stores only fn(u64, fn(i32) -> u64) -> Result<(i32, bool), u64>.
    let f: fn(u64, fn(i32) -> u64) -> Result<(i32, bool), u64> =
        unsafe { core::mem::transmute(f) };
    f(shmaddr, get_seg_len)
}

#[macro_export]
macro_rules! dprintln {
    ($($t:tt)*) => {
        $crate::hooks::log(format_args!($($t)*))
    };
}
