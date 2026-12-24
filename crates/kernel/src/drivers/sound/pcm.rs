//! PCM substreams: the runtime behind /dev/snd/pcmC<c>D<d>{p,c}.
//!
//! A port of the parts of Linux's pcm_native.c and pcm_lib.c that user space
//! can observe: the state machine (OPEN, SETUP, PREPARED, RUNNING, XRUN,
//! DRAINING, PAUSED), hw/sw params, the DMA ring buffer, the hardware and
//! application pointers with their boundary wrap, start/stop thresholds,
//! avail_min wakeups, blocking and non-blocking transfers, poll, SYNC_PTR,
//! STATUS, DRAIN and the data mmap.
//!
//! Drivers implement `Backend`. The runtime owns the ring buffer (physically
//! contiguous pages, handed to the driver at hw_params) and asks the driver
//! for the hardware position with `pointer()`; the driver calls
//! `Substream::period_elapsed` from its interrupt handler whenever the
//! position may have moved by a period. That fits both devices that report
//! position by completing period-sized transfers (virtio-sound) and devices
//! that expose a DMA position register (Intel HDA's LPIB). Period completions
//! and xruns are also queued as PCM events (SNDRV_PCM_EVENT_*) that
//! `Substream::read_event_into` drains.
//!
//! Locking: `st` (a spinlock, taken in interrupt context too) guards the
//! runtime; `op` (a sleeping mutex) serialises process-context operations
//! that call the driver. Waiters are woken only after `st` is released
//! (`RtGuard`). Blocking waits (transfers, drain) release `op`, as Linux
//! releases its stream lock, so DROP, STATUS or PAUSE from another thread
//! are never held up by them.
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::sync::spinlock::{SpinLock, SpinLockGuard};
use crate::errno::*;
use crate::memory::FRAME_ALLOCATOR;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::PhysAddr;
use shared::memory::allocator::FrameAllocator as _;
use super::params::{self, Constraints, Hw, HwParams, HW_PARAMS_SIZE};
use super::uaccess;
use super::wait::wait_until;
use super::{now_ns, realtime_ns, Mutex, WaitQueue, PLAYBACK};

// poll bits (standard asm-generic values; DragOS poll.rs uses the same)
pub const POLLIN: u32 = 0x0001;
pub const POLLOUT: u32 = 0x0004;
pub const POLLERR: u32 = 0x0008;
pub const POLLRDNORM: u32 = 0x0040;
pub const POLLWRNORM: u32 = 0x0100;

pub const PCM_VERSION: u32 = 0x00020012;

// SNDRV_PCM_STATE_*
pub const OPEN: u32 = 0;
pub const SETUP: u32 = 1;
pub const PREPARED: u32 = 2;
pub const RUNNING: u32 = 3;
pub const XRUN: u32 = 4;
pub const DRAINING: u32 = 5;
pub const PAUSED: u32 = 6;
pub const SUSPENDED: u32 = 7;
pub const DISCONNECTED: u32 = 8;
const STATE_NAMES: [&str; 9] = ["OPEN", "SETUP", "PREPARED", "RUNNING", "XRUN", "DRAINING", "PAUSED", "SUSPENDED", "DISCONNECTED"];

// ---------------- PCM events ----------------
//
// A per-substream event FIFO, the PCM analogue of the control device's queue
// (ctl.rs): the driver reports what happened to the stream (a completed
// period, an xrun) and a reader drains it with `Substream::read_event_into`.
// Linux has no such queue -- PCM state reaches user space through the mmap
// status page and poll -- so these codes are DragOS-internal and claim no
// Linux ioctl number (AGENTS.md §0). The VFS read arm for a PCM device is the
// audio data transfer, not events, so no user-space read reaches the queue
// yet; poll() reports queued events as readable, and the entry point is ready
// for an event-read arm or an in-kernel consumer.
/// A period completed: the device consumed (playback) or produced (capture)
/// at least one period since the previous report.
pub const SNDRV_PCM_EVENT_PERIOD_ELAPSED: u32 = 0x0001;
/// The stream overran/underrun and moved to XRUN. Edge-triggered: queued
/// exactly once per transition into XRUN.
pub const SNDRV_PCM_EVENT_XRUN: u32 = 0x0002;
/// One event on the wire: a little-endian `u32` code.
pub const PCM_EVENT_SIZE: usize = 4;
/// Event queue capacity. Past it period events coalesce -- one queued period
/// event already tells the reader "at least one period elapsed", and the hw
/// pointer carries the exact position -- while XRUN events are never
/// coalesced away.
const EVENT_QUEUE_MAX: usize = 64;
/// Longest a blocking event read parks before giving up (ctl.rs's
/// `EVENT_WAIT_NS` analogue): every wait in this kernel is bounded.
const EVENT_WAIT_NS: u64 = 5_000_000_000;

// ioctls (x86_64 numbers from <sound/asound.h>)
const IOCTL_PVERSION: u32 = 0x80044100;
const IOCTL_INFO: u32 = 0x81204101;
const IOCTL_TSTAMP: u32 = 0x40044102;
const IOCTL_TTSTAMP: u32 = 0x40044103;
const IOCTL_USER_PVERSION: u32 = 0x40044104;
const IOCTL_HW_REFINE: u32 = 0xc2604110;
const IOCTL_HW_PARAMS: u32 = 0xc2604111;
const IOCTL_HW_FREE: u32 = 0x4112;
const IOCTL_SW_PARAMS: u32 = 0xc0884113;
const IOCTL_STATUS: u32 = 0x80984120;
const IOCTL_DELAY: u32 = 0x80084121;
const IOCTL_HWSYNC: u32 = 0x4122;
const IOCTL_SYNC_PTR: u32 = 0xc0884123;
const IOCTL_STATUS_EXT: u32 = 0xc0984124;
const IOCTL_CHANNEL_INFO: u32 = 0x80184132;
const IOCTL_PREPARE: u32 = 0x4140;
const IOCTL_RESET: u32 = 0x4141;
const IOCTL_START: u32 = 0x4142;
const IOCTL_DROP: u32 = 0x4143;
const IOCTL_DRAIN: u32 = 0x4144;
const IOCTL_PAUSE: u32 = 0x40044145;
const IOCTL_REWIND: u32 = 0x40084146;
const IOCTL_RESUME: u32 = 0x4147;
const IOCTL_XRUN: u32 = 0x4148;
const IOCTL_FORWARD: u32 = 0x40084149;
const IOCTL_WRITEI_FRAMES: u32 = 0x40184150;
const IOCTL_READI_FRAMES: u32 = 0x80184151;
const IOCTL_WRITEN_FRAMES: u32 = 0x40184152;
const IOCTL_READN_FRAMES: u32 = 0x80184153;
const IOCTL_LINK: u32 = 0x40044160;
const IOCTL_UNLINK: u32 = 0x4161;

const SYNC_PTR_HWSYNC: u32 = 1;
const SYNC_PTR_APPL: u32 = 2;
const SYNC_PTR_AVAIL_MIN: u32 = 4;
const TSTAMP_ENABLE: i32 = 1;
const TSTAMP_TYPE_GETTIMEOFDAY: u32 = 0;
const ESTRPIPE: Errno = Errno(86);
const O_NONBLOCK: u32 = 0o4000;
const PROT_READ: u32 = 1;
const PROT_WRITE: u32 = 2;
/// mmap(2) offsets (there is no MMAP ioctl in <sound/asound.h>: user space
/// calls mmap(2), so none is invented here -- AGENTS.md §0).
///
/// The PCM data area is offset 0. The status and control records are refused
/// with ENXIO: this runtime keeps them in kernel memory (`Rt`) and alsa-lib
/// falls back to SYNC_PTR when their mmap fails, which is also why
/// `INFO_MMAP` stays clear in the advertised info (and is masked off in
/// `Substream::new` even if a backend sets it). Both the old and the new
/// offset values are listed so the refusal is explicit for either alsa-lib
/// vintage (asound.h picks old vs new by __KERNEL__).
pub const MMAP_OFFSET_DATA: u64 = 0;
pub const MMAP_OFFSET_STATUS_OLD: u64 = 0x8000_0000;
pub const MMAP_OFFSET_CONTROL_OLD: u64 = 0x8100_0000;
pub const MMAP_OFFSET_STATUS: u64 = 0x8200_0000;
pub const MMAP_OFFSET_CONTROL: u64 = 0x8300_0000;
/// Page granularity of mmap offsets and lengths (x86_64 4 KiB pages).
const MMAP_PAGE: u64 = 4096;

/// User address `arg + off`, or EFAULT when it would wrap.
fn uaddr(arg: u64, off: u64) -> KResult<u64> { arg.checked_add(off).ok_or(EFAULT) }

/// A driver's trigger commands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trigger { Start, Stop, PausePush, PauseRelease }

/// What hw_params settled on, plus the ring buffer the device works on.
#[derive(Clone)]
pub struct Setup {
    pub format: u32,
    pub channels: u32,
    pub rate: u32,
    pub periods: u32,
    pub period_bytes: usize,
    pub buffer_bytes: usize,
    pub frame_bytes: usize,
    /// The ring buffer (physically contiguous). A driver keeps a reference
    /// for every transfer the device may still be working on, so the memory
    /// outlives anything the device holds, whatever user space does.
    pub ring: Arc<Ring>,
}

/// The interface between the PCM core and a sound driver, one per stream
/// (Linux's snd_pcm_hardware + snd_pcm_ops).
///
/// Process-context calls (everything except `pointer` and `delay`) are
/// serialised per substream and run without the runtime's spinlock held, so
/// they may wait for the device. `pointer` and `delay` run under the
/// spinlock, possibly in interrupt context, and must not block.
pub trait Backend: Send + Sync {
    /// Capabilities: formats, rates, channels, buffer/period limits, info flags.
    fn hw(&self) -> Hw;
    /// Extra constraints added at open (snd_pcm_hw_constraint_* from ops->open).
    fn constrain(&self, _c: &mut Constraints) {}
    /// The largest ring buffer the driver can use (substream->buffer_bytes_max).
    fn buffer_bytes_max(&self) -> u32 { u32::MAX }
    /// true: `trigger` may sleep, so it is never called from interrupt
    /// context; a stop found there (xrun, end of drain) is issued from the next
    /// process-context call. false: `trigger(Stop)` is safe in interrupt
    /// context (register writes on HDA, a request queued without waiting on
    /// virtio) and stops happen at once. Start, pause and release always run
    /// in process context.
    fn nonatomic(&self) -> bool { true }
    fn open(&self) -> KResult<()> { Ok(()) }
    fn hw_params(&self, s: &Setup) -> KResult<()>;
    fn hw_free(&self) -> KResult<()> { Ok(()) }
    fn prepare(&self) -> KResult<()>;
    fn trigger(&self, t: Trigger) -> KResult<()>;
    /// Wait until a stopped stream has really stopped (snd_pcm_sync_stop).
    fn sync_stop(&self) {}
    /// Hardware position in frames inside the ring buffer: the next frame the
    /// device will read (playback) or write (capture).
    fn pointer(&self) -> usize;
    /// Extra delay in frames beyond the ring (FIFOs, host buffering).
    fn delay(&self) -> usize { 0 }
    /// The application has `bytes` bytes queued ahead of the hardware
    /// pointer (playback only; clamped to one ring buffer). Drivers that
    /// consume the ring asynchronously (virtio-snd tx) use it to never
    /// read frames the application has not written yet. Called with the
    /// runtime spinlock held: implementations must not block or take it.
    fn queued(&self, _bytes: u64) {}
}

/// Fixed facts about a substream (snd_pcm_info).
pub struct Meta {
    pub card: u32,
    pub device: u32,
    pub stream: usize,
    pub id: String,
    pub name: String,
    pub subname: String,
    pub dev_class: u32,
    pub dev_subclass: u32,
}

/// The ring buffer: physically contiguous pages, each with its own
/// reference. The runtime, every in-flight device transfer and every user
/// mapping hold an `Arc` to the ring they use, so a ring is freed only when
/// none of them can reach it, and a mapping only ever sees its own ring.
pub struct Ring { pfn: usize, npages: usize, bytes: usize }
impl Ring {
    fn alloc(bytes: usize) -> Option<Ring> {
        // DragOS: contiguous frames from the boot frame allocator. Every
        // in-flight transfer and every data mapping holds its own
        // Arc<Ring>, so the frames outlive the runtime's reference.
        let npages = bytes.div_ceil(4096).max(1);
        let phys = FRAME_ALLOCATOR.lock().alloc_pages(npages, 4096).ok()?;
        let va = (HHDM_BASE.0 + phys.0) as *mut u8;
        unsafe { core::ptr::write_bytes(va, 0, npages * 4096); }
        Some(Ring { pfn: (phys.0 / 4096) as usize, npages, bytes })
    }
    fn va(&self) -> u64 { HHDM_BASE.0 + ((self.pfn as u64) << 12) }
    pub fn pa(&self) -> u64 { (self.pfn as u64) << 12 }
    pub fn bytes(&self) -> usize { self.bytes }
    /// `len` bytes at `off`, or None if that is not inside the ring.
    fn slice(&self, off: usize, len: usize) -> Option<&mut [u8]> {
        if off.checked_add(len)? > self.bytes { return None }
        Some(unsafe { core::slice::from_raw_parts_mut((self.va() + off as u64) as *mut u8, len) })
    }
    /// Page `idx` frame number (no reference taken here). A data mapping
    /// installs these frames into the user VMA; it holds its own
    /// `Arc<Ring>`, so the frames stay allocated for the mapping's lifetime.
    fn page(&self, idx: u64) -> KResult<usize> {
        if idx >= self.npages as u64 { return Err(EFAULT) }
        Ok(self.pfn + idx as usize)
    }
    /// Physical frame number of ring page `idx`, for the VMA installer.
    /// Taking a PTE reference for each installed page is the installer's
    /// job (AGENTS.md §16.10): the ring's own reference is one per frame.
    pub fn page_pfn(&self, idx: u64) -> KResult<usize> { self.page(idx) }
    /// Number of pages a data mapping covers at most.
    pub fn npages(&self) -> usize { self.npages }
    /// Copy `data` into the ring at byte offset `off` without wrapping.
    /// Capture backends that receive DMA data outside the ring (USB isoc IN
    /// staging) split a packet at the ring end and call this twice. Returns
    /// the copied length, or None when `off + data.len()` leaves the ring.
    pub fn write_at(&self, off: usize, data: &[u8]) -> Option<usize> {
        let dst = self.slice(off, data.len())?;
        dst.copy_from_slice(data);
        Some(data.len())
    }
}
impl Drop for Ring {
    fn drop(&mut self) {
        FRAME_ALLOCATOR.lock().dealloc_pages(PhysAddr((self.pfn as u64) << 12), self.npages);
    }
}

/// snd_pcm_runtime
struct Rt {
    state: u32,
    suspended_state: u32,
    // hw_params
    access: u32, format: u32, subformat: u32, channels: u32, rate: u32,
    period_size: u64, periods: u32, buffer_size: u64, info: u32, rate_num: u32, rate_den: u32,
    frame_bits: u32, min_align: u64, no_period_wakeup: bool,
    // sw_params
    tstamp_mode: i32, tstamp_type: u32, period_step: u32, avail_min: u64, start_threshold: u64, stop_threshold: u64,
    silence_threshold: u64, silence_size: u64, boundary: u64,
    // pointers
    hw_ptr: u64, appl_ptr: u64, hw_ptr_base: u64, hw_ptr_interrupt: u64, hw_ptr_wrap: u64,
    hw_ptr_ns: u64, hw_ptr_buffer_ns: u64,
    silence_start: u64, silence_filled: u64,
    avail_max: u64, overrange: u64, twake: u64, delay: u64,
    trigger_ns: u64, tstamp_ns: u64, audio_tstamp_ns: u64,
    /// a stop was decided (xrun, drain end, drop) that the driver has not been told about yet
    stop_pending: bool,
    /// waiters to wake once the lock is released (see `RtGuard`)
    wake: bool,
    /// Queued PCM events (SNDRV_PCM_EVENT_*), FIFO for `read_event_into`.
    events: VecDeque<u32>,
    /// Period events merged into an already-queued one (diagnostic).
    event_coalesced: u64,
    ring: Option<Arc<Ring>>,
    user_pversion: u32,
    owner_pid: i32,
}
impl Rt {
    const fn new() -> Rt {
        Rt { state: OPEN, suspended_state: 0, access: 0, format: 0, subformat: 0, channels: 0, rate: 0, period_size: 0, periods: 0,
            buffer_size: 0, info: 0, rate_num: 0, rate_den: 0, frame_bits: 0, min_align: 1, no_period_wakeup: false,
            tstamp_mode: 0, tstamp_type: 0, period_step: 1, avail_min: 1, start_threshold: 1, stop_threshold: 0, silence_threshold: 0,
            silence_size: 0, boundary: 0, hw_ptr: 0, appl_ptr: 0, hw_ptr_base: 0, hw_ptr_interrupt: 0, hw_ptr_wrap: 0, hw_ptr_ns: 0,
            hw_ptr_buffer_ns: 0, silence_start: 0, silence_filled: 0, avail_max: 0, overrange: 0, twake: 0, delay: 0, trigger_ns: 0,
            tstamp_ns: 0, audio_tstamp_ns: 0, stop_pending: false, wake: false, events: VecDeque::new(), event_coalesced: 0,
            ring: None, user_pversion: 0, owner_pid: 0 }
    }
    fn frame_bytes(&self) -> usize { (self.frame_bits / 8) as usize }
    /// How long one wait for the device may take before it counts as
    /// stuck (Linux: max(100 ms, 1.1 buffers)); None without period wakeups.
    fn wait_ns(&self) -> Option<u64> {
        if self.no_period_wakeup { return None }
        Some((self.buffer_size * 1100 / self.rate.max(1) as u64).max(100) * 1_000_000)
    }
}

/// The runtime lock. Wakeups requested while it is held (`rt.wake`) happen
/// after it is released: waking may take other locks (an epoll instance's,
/// whose readiness scan calls `poll` and so takes this one), so waking with
/// it held could deadlock.
struct RtGuard<'a> { g: ManuallyDrop<SpinLockGuard<'a, Rt>>, wq: &'a WaitQueue }
impl Deref for RtGuard<'_> { type Target = Rt; fn deref(&self) -> &Rt { &self.g } }
impl DerefMut for RtGuard<'_> { fn deref_mut(&mut self) -> &mut Rt { &mut self.g } }
impl Drop for RtGuard<'_> {
    fn drop(&mut self) {
        let wake = core::mem::replace(&mut self.g.wake, false);
        unsafe { ManuallyDrop::drop(&mut self.g) };
        if wake { self.wq.wake_all(); }
    }
}

pub struct Substream {
    pub meta: Meta,
    pub backend: Arc<dyn Backend>,
    hw: Hw,
    constrs: Constraints,
    st: SpinLock<Rt>,
    op: Mutex,
    /// woken on every pointer update and state change (Linux's sleep and tsleep)
    wq: WaitQueue,
    /// The open file plus live data mappings. As on Linux, where a mapping
    /// holds the file open, the substream stays busy until both are gone.
    users: AtomicUsize,
    /// live data mappings (Linux's mmap_count): HW_PARAMS and HW_FREE refuse while any exist
    maps: AtomicUsize,
    /// blocking opens wait here for the substream to become free
    open_wq: WaitQueue,
}

fn playback(s: usize) -> bool { s == PLAYBACK }

/// What ended a wait for the device.
enum Woke { Ready, Again, State(u32) }

impl Substream {
    pub fn new(meta: Meta, backend: Arc<dyn Backend>) -> Arc<Substream> {
        let mut hw = backend.hw();
        // Never advertise mmap. Only the PCM data area has a kernel mapping
        // helper (`Substream::mmap`), the status and control records are
        // refused (MMAP_OFFSET_STATUS*/CONTROL* below), and even the data
        // mapping has no VFS dispatch caller yet. INFO_MMAP would make
        // `Constraints::complete` offer the MMAP_* access modes, which
        // alsa-lib then fails to set up at the first status-page mmap; mask
        // both bits here so no backend can advertise it by accident.
        hw.info &= !(params::INFO_MMAP | params::INFO_MMAP_VALID);
        let mut constrs = Constraints::init();
        backend.constrain(&mut constrs);
        constrs.complete(&hw, backend.buffer_bytes_max());
        Arc::new(Substream { meta, backend, hw, constrs, st: SpinLock::new(Rt::new()), op: Mutex::new(), wq: WaitQueue::new(),
            users: AtomicUsize::new(0), maps: AtomicUsize::new(0), open_wq: WaitQueue::new() })
    }
    pub fn is_playback(&self) -> bool { playback(self.meta.stream) }
    fn lock(&self) -> RtGuard<'_> { RtGuard { g: ManuallyDrop::new(self.st.lock()), wq: &self.wq } }
    fn opened(&self) -> bool { self.users.load(Ordering::Acquire) > 0 }
    /// Drop one user (the file or a mapping); the last one frees the substream.
    fn put_user(&self) {
        if self.users.fetch_sub(1, Ordering::AcqRel) == 1 { self.open_wq.wake_all(); }
    }

    // ---------------- pointer arithmetic (pcm_local.h) ----------------

    fn avail(&self, rt: &Rt) -> u64 { if self.is_playback() { playback_avail(rt) } else { capture_avail(rt) } }
    fn hw_avail(&self, rt: &Rt) -> u64 { rt.buffer_size.wrapping_sub(self.avail(rt)) }
    fn running(&self, rt: &Rt) -> bool { rt.state == RUNNING || (rt.state == DRAINING && self.is_playback()) }
    fn now_ts(&self, rt: &Rt) -> u64 { if rt.tstamp_type == TSTAMP_TYPE_GETTIMEOFDAY { realtime_ns() } else { now_ns() } }

    /// snd_pcm_playback_silence: keep silence ahead of the application pointer.
    fn playback_silence(&self, rt: &mut Rt, new_hw_ptr: Option<u64>) {
        let frames;
        if rt.silence_size < rt.boundary {
            let appl = rt.appl_ptr;
            update_silence_vars(rt, rt.silence_start, appl);
            let nhw = new_hw_ptr.unwrap_or(rt.hw_ptr);
            let mut noise = appl as i64 - nhw as i64;
            if noise < 0 { noise += rt.boundary as i64; }
            noise += rt.silence_filled as i64;
            if noise >= rt.silence_threshold as i64 { return }
            frames = (rt.silence_threshold - noise as u64).min(rt.silence_size);
        } else {
            let hw = rt.hw_ptr;
            match new_hw_ptr {
                None => {
                    let mut avail = rt.appl_ptr as i64 - hw as i64;
                    if avail < 0 { avail += rt.boundary as i64; }
                    rt.silence_filled = if avail as u64 > rt.buffer_size { 0 } else { avail as u64 };
                    rt.silence_start = hw;
                }
                Some(n) => update_silence_vars(rt, hw, n),
            }
            frames = rt.buffer_size - rt.silence_filled;
        }
        if frames > rt.buffer_size || frames == 0 { return }
        let mut ofs = (rt.silence_start + rt.silence_filled) % rt.buffer_size;
        let mut left = frames;
        while left > 0 {
            let n = if ofs + left > rt.buffer_size { rt.buffer_size - ofs } else { left };
            fill_silence_frames(rt, ofs, n);
            rt.silence_filled += n;
            left -= n;
            ofs = 0;
        }
    }

    /// snd_pcm_update_state: xrun / end of drain / wakeups after a pointer move.
    fn update_state(&self, rt: &mut Rt) -> KResult<()> {
        let avail = self.avail(rt);
        if avail > rt.avail_max { rt.avail_max = avail; }
        if rt.state == DRAINING {
            if avail >= rt.buffer_size { self.stop(rt, SETUP); return Err(EPIPE) }
        } else if avail >= rt.stop_threshold {
            self.xrun(rt);
            return Err(EPIPE);
        }
        if (rt.twake != 0 && avail >= rt.twake) || (rt.twake == 0 && avail >= rt.avail_min) { rt.wake = true; }
        Ok(())
    }

    /// snd_pcm_update_hw_ptr0
    fn update_hw_ptr0(&self, rt: &mut Rt, in_irq: bool) -> KResult<()> {
        let old = rt.hw_ptr;
        let mut pos = self.backend.pointer() as u64;
        let now = now_ns();
        if pos >= rt.buffer_size { pos = 0; }
        pos -= pos % rt.min_align;
        let mut base = rt.hw_ptr_base;
        let mut new = base + pos;
        let mut crossed = false;
        let mut checked = false;
        if in_irq {
            // one period was processed: the expected next hw_ptr
            let expect = rt.hw_ptr_interrupt + rt.period_size;
            if expect > new && now.saturating_sub(rt.hw_ptr_ns) > rt.hw_ptr_buffer_ns / 2 + 4_000_000 {
                // the position wrapped a whole buffer since the last update
                base += rt.buffer_size;
                if base >= rt.boundary { base = 0; crossed = true; }
                new = base + pos;
                checked = true;
            }
        }
        if !checked && new < old {
            base += rt.buffer_size;
            if base >= rt.boundary { base = 0; crossed = true; }
            new = base + pos;
        }
        let mut delta = new as i64 - old as i64;
        if delta < 0 { delta += rt.boundary as i64; }
        if delta as u64 >= rt.buffer_size + rt.period_size && !rt.no_period_wakeup {
            return Ok(()) // "Unexpected hw_ptr": ignore this reading
        }
        if rt.hw_ptr == new {
            rt.hw_ptr_ns = now;
            return Ok(());
        }
        if self.is_playback() && rt.silence_size > 0 { self.playback_silence(rt, Some(new)); }
        if in_irq {
            let mut d = new as i64 - rt.hw_ptr_interrupt as i64;
            if d < 0 { d += rt.boundary as i64; }
            let d = d as u64 - (d as u64 % rt.period_size);
            rt.hw_ptr_interrupt += d;
            if rt.hw_ptr_interrupt >= rt.boundary { rt.hw_ptr_interrupt -= rt.boundary; }
        }
        rt.hw_ptr_base = base;
        rt.hw_ptr = new;
        rt.hw_ptr_ns = now;
        if crossed { rt.hw_ptr_wrap += rt.boundary; }
        if rt.tstamp_mode == TSTAMP_ENABLE {
            rt.tstamp_ns = self.now_ts(rt);
            rt.audio_tstamp_ns = ((rt.hw_ptr_wrap + rt.hw_ptr) as u128 * 1_000_000_000 / rt.rate.max(1) as u128) as u64;
        }
        rt.delay = self.backend.delay() as u64;
        self.notify_queued(rt);
        self.update_state(rt)
    }
    fn update_hw_ptr(&self, rt: &mut Rt) -> KResult<()> { self.update_hw_ptr0(rt, false) }

    /// snd_pcm_stop: record the new state now; the driver hears about it in
    /// `flush_stop` (at once for atomic drivers, else from process context).
    fn stop(&self, rt: &mut Rt, state: u32) {
        if rt.state == OPEN { return }
        if self.running(rt) || rt.state == PAUSED { rt.stop_pending = true; }
        if rt.state != state {
            rt.trigger_ns = self.now_ts(rt);
            rt.state = state;
        }
        rt.wake = true;
    }
    /// __snd_pcm_xrun. The XRUN event is edge-triggered: one per transition
    /// into XRUN, so a second call while already there changes nothing.
    fn xrun(&self, rt: &mut Rt) {
        if rt.state == OPEN || rt.state == XRUN { return; }
        if rt.tstamp_mode == TSTAMP_ENABLE { rt.tstamp_ns = self.now_ts(rt); }
        self.stop(rt, XRUN);
        Self::push_event(rt, SNDRV_PCM_EVENT_XRUN);
    }
    /// Tell the driver about a stop decided earlier.
    fn flush_stop(&self) {
        let pending = core::mem::replace(&mut self.lock().stop_pending, false);
        if pending { let _ = self.backend.trigger(Trigger::Stop); }
    }

    // ---------------- PCM event queue ----------------

    /// Queue one event at the back of the FIFO. Called with the runtime lock
    /// held -- from `period_elapsed`/`xrun`, which can run in interrupt
    /// context -- so it never sleeps and never blocks.
    fn push_event(rt: &mut Rt, code: u32) {
        let at = rt.events.len();
        Self::push_event_at(rt, code, at);
    }

    /// Queue one event at logical position `at` (0..=len).
    ///
    /// The queue never loses an XRUN event. When it is full:
    /// - a period event merges with an already-queued period event (one
    ///   queued period already means "at least one period elapsed"; the hw
    ///   pointer has the exact position), counted in `event_coalesced`;
    /// - an XRUN event makes room by removing a queued period event,
    ///   counted the same way. XRUN events themselves are never removed:
    ///   in the pathological case of an unread all-XRUN queue it grows by
    ///   one instead of dropping one.
    fn push_event_at(rt: &mut Rt, code: u32, at: usize) {
        let mut at = at.min(rt.events.len());
        if rt.events.len() >= EVENT_QUEUE_MAX {
            if let Some(i) = rt.events.iter().position(|e| *e == SNDRV_PCM_EVENT_PERIOD_ELAPSED) {
                if code == SNDRV_PCM_EVENT_PERIOD_ELAPSED {
                    rt.event_coalesced += 1;
                    rt.wake = true;
                    return;
                }
                let _ = rt.events.remove(i);
                rt.event_coalesced += 1;
                if i < at { at -= 1; }
            }
        }
        rt.events.insert(at, code);
        rt.wake = true;
    }

    /// Drain queued PCM events into `buf` in FIFO order: as many whole
    /// little-endian `u32` codes as fit, `PCM_EVENT_SIZE` bytes each.
    /// Returns the bytes written.
    ///
    /// An empty queue returns EAGAIN when `nonblock`; a blocking caller
    /// parks (bounded by `EVENT_WAIT_NS`, in the core's 5 ms slices, so a
    /// signal returns EINTR) and retries. No lock is held across the park:
    /// the runtime lock is taken only to pop events and by the predicate.
    ///
    /// Reached from kernel diagnostics today: a PCM device's read(2) is the
    /// audio data transfer, and no ioctl carries events (they are a
    /// DragOS-internal extension, not ALSA ABI).
    pub fn read_event_into(&self, buf: &mut [u8], nonblock: bool) -> KResult<usize> {
        let max = buf.len() / PCM_EVENT_SIZE;
        if max == 0 { return Err(EINVAL); }
        // One deadline for the whole blocking read: a stolen event must not
        // extend the wait forever.
        let deadline = now_ns() + EVENT_WAIT_NS;
        loop {
            let mut n = 0;
            {
                let mut rt = self.lock();
                while n < max {
                    let Some(ev) = rt.events.pop_front() else { break };
                    let o = n * PCM_EVENT_SIZE;
                    buf[o..o + PCM_EVENT_SIZE].copy_from_slice(&ev.to_le_bytes());
                    n += 1;
                }
            }
            if n > 0 { return Ok(n * PCM_EVENT_SIZE); }
            if nonblock { return Err(EAGAIN); }
            wait_until(&[&self.wq], Some(deadline), || {
                // Scoped guard: no lock temporary may outlive its statement
                // (AGENTS.md §16.12).
                let empty = { self.st.lock().events.is_empty() };
                if empty { None } else { Some(()) }
            })?;
        }
    }

    /// Diagnostics: (queued events, period events coalesced so far). Both
    /// live in the runtime and reset when the substream is opened.
    pub fn event_stats(&self) -> (usize, u64) {
        let rt = self.lock();
        (rt.events.len(), rt.event_coalesced)
    }

    /// snd_pcm_period_elapsed, for drivers' interrupt handlers. Returns
    /// whether the stream is still running afterwards.
    ///
    /// A driver calls this when a period may have completed (and the drain
    /// and transfer predicates call it to refresh the position). While the
    /// stream runs, `update_hw_ptr0(in_irq = true)` reconciles the runtime hw
    /// position with the device pointer and moves `hw_ptr_interrupt` to the
    /// last completed period boundary; when a boundary was actually crossed,
    /// one `SNDRV_PCM_EVENT_PERIOD_ELAPSED` is queued (the PCM analogue of
    /// Linux's period wakeup; skipped under `INFO_NO_PERIOD_WAKEUP`). Gating
    /// on the boundary keeps repeated position polls from queueing an event
    /// each, and keeps a shared interrupt -- this is called for both
    /// directions -- from reporting a period for the stream whose pointer
    /// did not move. The event is inserted at the pre-update queue mark, so a
    /// possible XRUN queued by the same update follows it and the FIFO keeps
    /// time order.
    pub fn period_elapsed(&self) -> bool {
        let (running, flush) = {
            let mut rt = self.lock();
            if self.running(&rt) {
                let mark = rt.events.len();
                let at = rt.hw_ptr_interrupt;
                let _ = self.update_hw_ptr0(&mut rt, true);
                if rt.hw_ptr_interrupt != at && !rt.no_period_wakeup {
                    Self::push_event_at(&mut rt, SNDRV_PCM_EVENT_PERIOD_ELAPSED, mark);
                }
            }
            (self.running(&rt), rt.stop_pending && !self.backend.nonatomic())
        };
        if flush { self.flush_stop(); }
        running
    }

    // ---------------- actions ----------------

    /// snd_pcm_start (pre/do/post): `rt` is consumed because the driver is
    /// called without the spinlock.
    fn start(&self, mut rt: RtGuard<'_>, state: u32) -> KResult<()> {
        if rt.state != PREPARED { return Err(EBADFD) }
        // snd_pcm_playback_data: an empty ring may start only when it can never xrun
        if self.is_playback() && rt.stop_threshold < rt.boundary && self.hw_avail(&rt) == 0 { return Err(EPIPE) }
        rt.state = state;
        rt.trigger_ns = self.now_ts(&rt);
        rt.hw_ptr_ns = now_ns();
        rt.hw_ptr_buffer_ns = rt.buffer_size * 1_000_000_000 / rt.rate.max(1) as u64;
        if self.is_playback() && rt.silence_size > 0 { self.playback_silence(&mut rt, None); }
        drop(rt);
        if let Err(e) = self.backend.trigger(Trigger::Start) {
            let mut rt = self.lock();
            if e == EPIPE {
                // A start that underruns is a real XRUN transition: report
                // it like every other one (state + one edge event).
                self.xrun(&mut rt);
            } else {
                rt.state = PREPARED;
            }
            drop(rt);
            let _ = self.backend.trigger(Trigger::Stop);
            return Err(e);
        }
        Ok(())
    }

    fn prepare(&self) -> KResult<i64> {
        {
            let mut rt = self.lock();
            if rt.state == PAUSED || rt.state == SUSPENDED { self.stop(&mut rt, SETUP); }
            if rt.state == OPEN || rt.state == DISCONNECTED { return Err(EBADFD) }
            if self.running(&rt) { return Err(EBUSY) }
        }
        self.flush_stop();
        self.backend.sync_stop();
        self.backend.prepare()?;
        let mut rt = self.lock();
        self.do_reset(&mut rt);
        rt.appl_ptr = rt.hw_ptr;
        self.notify_queued(&rt);
        rt.state = PREPARED; // like Linux's post_prepare: no wakeup
        Ok(0)
    }
    /// snd_pcm_do_reset (+ snd_pcm_lib_ioctl_reset)
    fn do_reset(&self, rt: &mut Rt) {
        if self.running(rt) && self.update_hw_ptr(rt).is_ok() { rt.hw_ptr %= rt.buffer_size; }
        else { rt.hw_ptr = 0; rt.hw_ptr_wrap = 0; }
        rt.hw_ptr_base = 0;
        rt.hw_ptr_interrupt = rt.hw_ptr - rt.hw_ptr % rt.period_size.max(1);
        rt.silence_start = rt.hw_ptr;
        rt.silence_filled = 0;
    }

    fn drop_(&self) -> KResult<i64> {
        {
            let mut rt = self.lock();
            if rt.state == OPEN || rt.state == DISCONNECTED { return Err(EBADFD) }
            self.stop(&mut rt, SETUP);
        }
        self.flush_stop();
        Ok(0)
    }

    /// snd_pcm_drain. The state change happens under the op mutex; the wait
    /// does not hold it, so DROP from another thread ends the drain at once.
    fn drain(&self, nonblock: bool) -> KResult<i64> {
        {
            let _op = self.op.lock();
            self.flush_stop();
            let mut rt = self.lock();
            match rt.state {
                OPEN | DISCONNECTED | SUSPENDED => return Err(EBADFD),
                _ => {}
            }
            if rt.state == PAUSED {
                // resume, then drain what is queued
                rt.state = RUNNING;
                drop(rt);
                self.backend.trigger(Trigger::PauseRelease)?;
                rt = self.lock();
            }
            if self.is_playback() {
                match rt.state {
                    PREPARED => {
                        if self.hw_avail(&rt) > 0 {
                            self.silence_after_appl(&mut rt);
                            self.start(rt, DRAINING)?;
                            rt = self.lock();
                        } else {
                            rt.state = SETUP;
                        }
                    }
                    RUNNING => { rt.state = DRAINING; self.silence_after_appl(&mut rt); }
                    XRUN => rt.state = SETUP,
                    _ => {}
                }
            } else if rt.state == RUNNING {
                let ns = if capture_avail(&rt) > 0 { DRAINING } else { SETUP };
                self.stop(&mut rt, ns);
            }
            drop(rt);
            self.flush_stop();
        }
        // non-blocking: the caller polls for the end of the drain
        if nonblock { return Err(EAGAIN) }
        let result = self.drain_wait();
        let _op = self.op.lock();
        self.flush_stop();
        result
    }
    /// Silence everything after the application pointer so the periods the
    /// device still has queued play silence, not what was in the ring before.
    fn silence_after_appl(&self, rt: &mut Rt) {
        let free = rt.buffer_size - self.hw_avail(rt).min(rt.buffer_size);
        let mut ofs = rt.appl_ptr % rt.buffer_size;
        let mut left = free;
        while left > 0 {
            let n = left.min(rt.buffer_size - ofs);
            fill_silence_frames(rt, ofs, n);
            left -= n;
            ofs = 0;
        }
    }
    /// Wait until a playback drain ends. As on Linux, each wakeup starts a
    /// new timeout; only a full timeout without one stops the stream (EIO).
    fn drain_wait(&self) -> KResult<i64> {
        if !self.is_playback() { return Ok(0) }
        loop {
            self.period_elapsed();
            let (tout, g) = {
                let rt = self.lock();
                if rt.state != DRAINING { return Ok(0) }
                (rt.wait_ns(), self.wq.generation())
            };
            let r = wait_until(&[&self.wq], tout.map(|t| now_ns() + t), || {
                self.period_elapsed();
                if self.st.lock().state != DRAINING { Some(()) } else if self.wq.generation() != g { Some(()) } else { None }
            });
            match r {
                Ok(()) => {}
                Err(ETIMEDOUT) => {
                    let mut rt = self.lock();
                    if rt.state == SUSPENDED { return Err(ESTRPIPE) }
                    if rt.state != DRAINING { return Ok(0) }
                    self.stop(&mut rt, SETUP);
                    drop(rt);
                    crate::println!("snd: playback drain timeout (DMA or IRQ trouble?)");
                    return Err(EIO);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn pause(&self, push: bool) -> KResult<i64> {
        let mut rt = self.lock();
        if rt.info & params::INFO_PAUSE == 0 { return Err(ENOSYS) }
        if push {
            if rt.state != RUNNING { return Err(EBADFD) }
            rt.state = PAUSED;
            rt.trigger_ns = self.now_ts(&rt);
            rt.wake = true;
            drop(rt);
            if let Err(e) = self.backend.trigger(Trigger::PausePush) { self.lock().state = RUNNING; return Err(e) }
        } else {
            if rt.state != PAUSED { return Err(EBADFD) }
            rt.state = RUNNING;
            rt.trigger_ns = self.now_ts(&rt);
            rt.hw_ptr_ns = now_ns();
            drop(rt);
            if let Err(e) = self.backend.trigger(Trigger::PauseRelease) { self.lock().state = PAUSED; return Err(e) }
        }
        Ok(0)
    }

    /// snd_pcm_resume: leave SUSPENDED for the state the stream had before the
    /// suspend. A stream that was RUNNING restarts (capture always; playback
    /// only with frames queued, because an empty ring would xrun at once --
    /// the same gate as `start`); every other state is restored as it was
    /// (XRUN stays sticky until PREPARE, PAUSED stays for the application to
    /// release), except DRAINING, whose waiter cannot survive a suspend, and
    /// a nested SUSPENDED, which cannot resume to itself: both rest at
    /// PREPARED, the state a resumed stream is usable from.
    ///
    /// No driver in this kernel suspends a substream yet (there is no
    /// SNDRV_PCM_TRIGGER_SUSPEND/RESUME and no card power management), so
    /// every reachable call answers EBADFD exactly as Linux does for a stream
    /// that is not suspended. The mapping exists so the ioctl is no longer
    /// ENOSYS once a suspend path lands.
    fn resume(&self) -> KResult<i64> {
        let mut rt = self.lock();
        if rt.state != SUSPENDED { return Err(EBADFD) }
        match rt.suspended_state {
            RUNNING => {
                rt.state = PREPARED;
                if !self.is_playback() || self.hw_avail(&rt) > 0 { return self.start(rt, RUNNING).map(|_| 0) }
                Ok(0)
            }
            DRAINING | SUSPENDED => { rt.state = PREPARED; rt.wake = true; Ok(0) }
            state => { rt.state = state; rt.wake = true; Ok(0) }
        }
    }

    /// do_pcm_hwsync
    fn hwsync(&self, rt: &mut Rt) -> KResult<()> {
        match rt.state {
            DRAINING if !self.is_playback() => Err(EBADFD),
            DRAINING | RUNNING => self.update_hw_ptr(rt),
            PREPARED | PAUSED => Ok(()),
            SUSPENDED => Err(ESTRPIPE),
            XRUN => Err(EPIPE),
            _ => Err(EBADFD),
        }
    }

    /// pcm_lib_apply_appl_ptr
    fn apply_appl_ptr(&self, rt: &mut Rt, appl: u64) -> KResult<()> {
        let old = rt.appl_ptr;
        if old == appl { return Ok(()) }
        if appl >= rt.boundary { return Err(EINVAL) }
        if rt.info & params::INFO_NO_REWINDS != 0 {
            let diff = appl as i64 - old as i64;
            if diff >= 0 { if diff as u64 > rt.buffer_size { return Err(EINVAL) } }
            else if (rt.boundary as i64 + diff) as u64 > rt.buffer_size { return Err(EINVAL) }
        }
        rt.appl_ptr = appl;
        self.notify_queued(rt);
        Ok(())
    }

    /// Publish how much the application has queued ahead of the hardware
    /// pointer to backends that DMA from the ring out-of-band.
    fn notify_queued(&self, rt: &Rt) {
        if !self.is_playback() || rt.boundary == 0 || rt.buffer_size == 0 { return }
        let mut q = rt.appl_ptr as i64 - rt.hw_ptr as i64;
        if q < 0 { q += rt.boundary as i64; }
        let bytes = (q as u64).min(rt.buffer_size) * rt.frame_bytes() as u64;
        self.backend.queued(bytes);
    }

    // ---------------- hw/sw params ----------------

    fn hw_refine(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; HW_PARAMS_SIZE];
        uaccess::copy_from_user(&mut b, arg)?;
        let mut p = HwParams::from_bytes(&b);
        params::refine(&self.constrs, &mut p)?;
        params::fixup(&self.hw, self.meta.card, &mut p)?;
        uaccess::copy_to_user(arg, &p.to_bytes())?;
        Ok(0)
    }

    fn hw_params(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; HW_PARAMS_SIZE];
        uaccess::copy_from_user(&mut b, arg)?;
        let mut p = HwParams::from_bytes(&b);
        {
            let rt = self.lock();
            if !matches!(rt.state, OPEN | SETUP | PREPARED) { return Err(EBADFD) }
            if self.maps.load(Ordering::Acquire) != 0 { return Err(EBADFD) }
        }
        self.backend.sync_stop();
        p.rmask = !0;
        let r = (|| {
            params::refine(&self.constrs, &mut p)?;
            params::choose(&self.constrs, &mut p)?;
            params::fixup(&self.hw, self.meta.card, &mut p)?;
            let format = p.value(params::FORMAT);
            let channels = p.value(params::CHANNELS);
            let buffer_bytes = p.value(params::BUFFER_BYTES) as usize;
            let frame_bytes = (params::phys_width(format).unwrap_or(0) * channels / 8) as usize;
            if frame_bytes == 0 || params::phys_width(format).unwrap_or(0) % 8 != 0 { return Err(EINVAL) }
            // The runtime lets go of the old ring; a device transfer or a
            // mapping still using it keeps it alive on its own reference.
            self.lock().ring = None;
            let ring = Arc::new(Ring::alloc(buffer_bytes).ok_or(ENOMEM)?);
            let setup = Setup { format, channels, rate: p.value(params::RATE), periods: p.value(params::PERIODS),
                period_bytes: p.value(params::PERIOD_BYTES) as usize, buffer_bytes, frame_bytes, ring: ring.clone() };
            self.backend.hw_params(&setup)?;
            Ok(ring)
        })();
        let ring = match r {
            Ok(r) => r,
            Err(e) => {
                let mut rt = self.lock();
                rt.state = OPEN;
                rt.ring = None;
                drop(rt);
                let _ = self.backend.hw_free();
                return Err(e);
            }
        };
        {
            let mut rt = self.lock();
            rt.access = p.value(params::ACCESS);
            rt.format = p.value(params::FORMAT);
            rt.subformat = p.value(params::SUBFORMAT);
            rt.channels = p.value(params::CHANNELS);
            rt.rate = p.value(params::RATE);
            rt.period_size = p.value(params::PERIOD_SIZE) as u64;
            rt.periods = p.value(params::PERIODS);
            rt.buffer_size = p.value(params::BUFFER_SIZE) as u64;
            rt.info = p.info;
            rt.rate_num = p.rate_num;
            rt.rate_den = p.rate_den;
            rt.no_period_wakeup = p.info & params::INFO_NO_PERIOD_WAKEUP != 0 && p.flags & 4 != 0;
            let mut bits = params::phys_width(rt.format).unwrap_or(8) * rt.channels;
            rt.frame_bits = bits;
            let mut frames = 1;
            while bits % 8 != 0 { bits *= 2; frames *= 2; }
            rt.min_align = frames;
            // default sw params
            rt.tstamp_mode = 0;
            rt.period_step = 1;
            rt.avail_min = rt.period_size;
            rt.start_threshold = 1;
            rt.stop_threshold = rt.buffer_size;
            rt.silence_threshold = 0;
            rt.silence_size = 0;
            rt.boundary = rt.buffer_size;
            while rt.boundary * 2 <= i64::MAX as u64 - rt.buffer_size { rt.boundary *= 2; }
            rt.ring = Some(ring);
            rt.state = SETUP;
            self.notify_queued(&rt);
        }
        uaccess::copy_to_user(arg, &p.to_bytes())?;
        Ok(0)
    }

    fn hw_free(&self) -> KResult<i64> {
        {
            let rt = self.lock();
            if !matches!(rt.state, SETUP | PREPARED) { return Err(EBADFD) }
            if self.maps.load(Ordering::Acquire) != 0 { return Err(EBADFD) }
        }
        self.backend.sync_stop();
        let r = self.backend.hw_free();
        let mut rt = self.lock();
        rt.ring = None;
        rt.state = OPEN;
        r.map(|_| 0)
    }

    fn sw_params(&self, arg: u64) -> KResult<i64> {
        let mut b = [0u8; 136];
        uaccess::copy_from_user(&mut b, arg)?;
        let r32 = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let r64 = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let (tstamp_mode, period_step, avail_min, start_threshold, stop_threshold, silence_threshold, silence_size, proto, tstamp_type) =
            (r32(0) as i32, r32(4), r64(16), r64(32), r64(40), r64(48), r64(56), r32(72), r32(76));
        let mut rt = self.lock();
        if rt.state == OPEN { return Err(EBADFD) }
        let res = (|| {
            if !(0..=1).contains(&tstamp_mode) { return Err(EINVAL) }
            if proto >= 0x0002000c && tstamp_type > 2 { return Err(EINVAL) }
            if avail_min == 0 { return Err(EINVAL) }
            if silence_size >= rt.boundary {
                if silence_threshold != 0 { return Err(EINVAL) }
            } else {
                if silence_size > silence_threshold { return Err(EINVAL) }
                if silence_threshold > rt.buffer_size { return Err(EINVAL) }
            }
            Ok(())
        })();
        let mut out = Ok(0);
        if res.is_ok() {
            rt.tstamp_mode = tstamp_mode;
            if proto >= 0x0002000c { rt.tstamp_type = tstamp_type; }
            rt.period_step = period_step;
            rt.avail_min = avail_min;
            rt.start_threshold = start_threshold;
            rt.stop_threshold = stop_threshold;
            rt.silence_threshold = silence_threshold;
            rt.silence_size = silence_size;
            if self.running(&rt) {
                if self.is_playback() && rt.silence_size > 0 { self.playback_silence(&mut rt, None); }
                out = self.update_state(&mut rt).map(|_| 0);
            }
        } else {
            out = res.map(|_| 0);
        }
        b[64..72].copy_from_slice(&rt.boundary.to_le_bytes());
        drop(rt);
        uaccess::copy_to_user(arg, &b)?;
        out
    }

    // ---------------- status ----------------

    /// snd_pcm_status64. As on Linux, the delay is non-zero only while the
    /// stream runs (RUNNING, or DRAINING for playback); a draining capture
    /// stream reports 0.
    fn status(&self, arg: u64, ext: bool) -> KResult<i64> {
        let mut b = [0u8; 152];
        if ext {
            let tsd: u32 = uaccess::read(uaddr(arg, 92)?)?;
            b[92..96].copy_from_slice(&tsd.to_le_bytes());
        }
        {
            let mut rt = self.lock();
            b[0..4].copy_from_slice(&rt.state.to_le_bytes());
            b[88..92].copy_from_slice(&rt.suspended_state.to_le_bytes());
            if rt.state != OPEN {
                put_ts(&mut b[8..24], rt.trigger_ns);
                if self.running(&rt) {
                    let _ = self.update_hw_ptr(&mut rt);
                    if rt.tstamp_mode == TSTAMP_ENABLE {
                        put_ts(&mut b[24..40], rt.tstamp_ns);
                        put_ts(&mut b[96..112], rt.audio_tstamp_ns);
                        put_ts(&mut b[112..128], rt.hw_ptr_ns);
                    }
                } else if rt.tstamp_mode == TSTAMP_ENABLE {
                    put_ts(&mut b[24..40], self.now_ts(&rt));
                }
                b[40..48].copy_from_slice(&rt.appl_ptr.to_le_bytes());
                b[48..56].copy_from_slice(&rt.hw_ptr.to_le_bytes());
                let delay = if self.running(&rt) { self.calc_delay(&rt) } else { 0 };
                b[56..64].copy_from_slice(&delay.to_le_bytes());
                b[64..72].copy_from_slice(&self.avail(&rt).to_le_bytes());
                b[72..80].copy_from_slice(&rt.avail_max.to_le_bytes());
                b[80..88].copy_from_slice(&rt.overrange.to_le_bytes());
                rt.avail_max = 0;
                rt.overrange = 0;
            }
        }
        uaccess::copy_to_user(arg, &b)?;
        Ok(0)
    }
    /// snd_pcm_calc_delay
    fn calc_delay(&self, rt: &Rt) -> i64 {
        let d = if self.is_playback() { self.hw_avail(rt) } else { capture_avail(rt) };
        (d + rt.delay) as i64
    }

    /// snd_pcm_sync_ptr
    fn sync_ptr(&self, arg: u64) -> KResult<i64> {
        let (a_status, a_appl, a_avail_min) = (uaddr(arg, 8)?, uaddr(arg, 72)?, uaddr(arg, 80)?);
        let flags: u32 = uaccess::read(arg)?;
        let mut appl: u64 = uaccess::read(a_appl)?;
        let mut avail_min: u64 = uaccess::read(a_avail_min)?;
        let mut rt = self.lock();
        if flags & SYNC_PTR_HWSYNC != 0 {
            let r = self.hwsync(&mut rt);
            if let Err(e) = r { drop(rt); self.flush_stop(); return Err(e) }
        }
        if flags & SYNC_PTR_APPL == 0 { self.apply_appl_ptr(&mut rt, appl)?; } else { appl = rt.appl_ptr; }
        if flags & SYNC_PTR_AVAIL_MIN == 0 { rt.avail_min = avail_min; } else { avail_min = rt.avail_min; }
        let mut s = [0u8; 56];
        s[0..4].copy_from_slice(&rt.state.to_le_bytes());
        s[8..16].copy_from_slice(&rt.hw_ptr.to_le_bytes());
        put_ts(&mut s[16..32], rt.tstamp_ns);
        s[32..36].copy_from_slice(&rt.suspended_state.to_le_bytes());
        put_ts(&mut s[40..56], rt.audio_tstamp_ns);
        drop(rt);
        self.flush_stop();
        uaccess::copy_to_user(a_status, &s)?;
        uaccess::write(a_appl, &appl)?;
        uaccess::write(a_avail_min, &avail_min)?;
        Ok(0)
    }

    // ---------------- read / write ----------------

    /// wait_for_avail: sleep until `twake` frames are available. The op
    /// mutex is not held. Each wakeup starts a new timeout; a PAUSED stream
    /// waits without one, as on Linux.
    fn wait_for_avail(&self, twake: u64) -> KResult<Option<u32>> {
        let is_pb = self.is_playback();
        loop {
            // Poll the hardware position between park slices as well: a
            // device IRQ calls period_elapsed, but a parked waiter is only
            // woken at its slice deadline (WaitQueue bumps a generation;
            // there is no IRQ-side scheduler wake of Sleep waiters), so the
            // predicate must re-check the position itself.
            self.period_elapsed();
            let (tout, g) = {
                let rt = self.lock();
                if self.avail(&rt) >= twake { return Ok(None) }
                (rt.wait_ns(), self.wq.generation())
            };
            let r = wait_until(&[&self.wq], tout.map(|t| now_ns() + t), || {
                self.period_elapsed();
                let rt = self.st.lock();
                if self.avail(&rt) >= twake { return Some(Woke::Ready) }
                if matches!(rt.state, XRUN | SUSPENDED | DRAINING | OPEN | SETUP | DISCONNECTED) { return Some(Woke::State(rt.state)) }
                if self.wq.generation() != g { Some(Woke::Again) } else { None }
            });
            let state = self.lock().state;
            let timed_out = match r {
                Ok(Woke::Ready) => return Ok(None),
                Ok(Woke::Again) | Ok(Woke::State(_)) => false,
                Err(ETIMEDOUT) => true,
                Err(e) => return Err(e),
            };
            match state {
                SUSPENDED => return Err(ESTRPIPE),
                XRUN => return Err(EPIPE),
                DRAINING => return if is_pb { Err(EPIPE) } else { Ok(Some(DRAINING)) },
                OPEN | SETUP | DISCONNECTED => return Err(EBADFD),
                PAUSED => continue,
                _ => {}
            }
            if timed_out {
                crate::println!("snd: {} timeout (DMA or IRQ trouble?)", if is_pb { "playback write" } else { "capture read" });
                return Err(EIO);
            }
        }
    }

    /// __snd_pcm_lib_xfer for interleaved transfers. Everything that depends
    /// on hw_params (frame size, ring, buffer size) is read again after every
    /// wait, because another thread may change the setup meanwhile.
    fn xfer(&self, nonblock: bool, ubuf: u64, mut size: u64) -> KResult<u64> {
        let is_pb = self.is_playback();
        let mut op = Some(self.op.lock());
        self.flush_stop();
        let mut xfer = 0u64;
        let mut err: KResult<()> = Ok(());
        let mut rt = self.lock();
        if rt.state == OPEN { return Err(EBADFD) }
        if rt.access != params::ACCESS_RW_INTERLEAVED && rt.channels > 1 { return Err(EINVAL) }
        if size == 0 { return Ok(0) }
        accessible(&rt)?;
        rt.twake = rt.avail_min.max(1);
        if rt.state == RUNNING { let _ = self.update_hw_ptr(&mut rt); }
        if !is_pb && rt.state == PREPARED && size >= rt.start_threshold {
            if let Err(e) = self.start(rt, RUNNING) { return Err(e) }
            rt = self.lock();
        }
        while size > 0 {
            let mut avail = self.avail(&rt);
            if avail == 0 {
                if !is_pb && rt.state == DRAINING { self.stop(&mut rt, SETUP); break }
                if nonblock { err = Err(EAGAIN); break }
                rt.twake = size.min(rt.avail_min.max(1));
                let twake = rt.twake;
                drop(rt);
                drop(op.take());
                let r = self.wait_for_avail(twake);
                op = Some(self.op.lock());
                self.flush_stop();
                rt = self.lock();
                match r {
                    Ok(None) => {}
                    Ok(Some(_)) => { self.stop(&mut rt, SETUP); break } // capture drained
                    Err(e) => { err = Err(e); break }
                }
                if let Err(e) = accessible(&rt) { err = Err(e); break }
                avail = self.avail(&rt);
                if avail == 0 { continue }
            }
            let fb = rt.frame_bytes() as u64;
            let appl = rt.appl_ptr;
            let ofs = appl % rt.buffer_size;
            let frames = size.min(avail).min(rt.buffer_size - ofs);
            let Some(ring) = rt.ring.clone() else { err = Err(EBADFD); break };
            drop(rt);
            let r = match (ring.slice((ofs * fb) as usize, (frames * fb) as usize), ubuf.checked_add(xfer * fb)) {
                (Some(dst), Some(src)) => if is_pb { uaccess::copy_from_user(dst, src) } else { uaccess::copy_to_user(src, dst) },
                (None, _) => Err(EINVAL),
                (_, None) => Err(EFAULT),
            };
            rt = self.lock();
            if let Err(e) = r { err = Err(e); break }
            if let Err(e) = accessible(&rt) { err = Err(e); break }
            let mut na = appl + frames;
            if na >= rt.boundary { na -= rt.boundary; }
            if let Err(e) = self.apply_appl_ptr(&mut rt, na) { err = Err(e); break }
            size -= frames;
            xfer += frames;
            if is_pb && rt.state == PREPARED && self.hw_avail(&rt) >= rt.start_threshold {
                if let Err(e) = self.start(rt, RUNNING) { err = Err(e); rt = self.lock(); break }
                rt = self.lock();
            }
        }
        rt.twake = 0;
        if xfer > 0 && err.is_ok() && self.running(&rt) { let _ = self.update_state(&mut rt); }
        drop(rt);
        self.flush_stop();
        drop(op);
        if xfer > 0 { Ok(xfer) } else { err.map(|_| 0) }
    }

    fn xferi(&self, nonblock: bool, arg: u64) -> KResult<i64> {
        if self.lock().state == OPEN { return Err(EBADFD) }
        let (a_buf, a_frames) = (uaddr(arg, 8)?, uaddr(arg, 16)?);
        uaccess::write(arg, &0i64)?;
        let buf: u64 = uaccess::read(a_buf)?;
        let frames: u64 = uaccess::read(a_frames)?;
        let r = self.xfer(nonblock, buf, frames);
        let v: i64 = match r { Ok(n) => n as i64, Err(e) => -(e.0 as i64) };
        uaccess::write(arg, &v)?;
        r.map(|_| 0)
    }

    // ---------------- info ----------------

    /// struct snd_pcm_info. This ABI carries device facts only: the
    /// SNDRV_PCM_INFO_* capability bitmask is not a field of it -- it rides
    /// on the hw_params `info` word that HW_REFINE/HW_PARAMS return (see
    /// `params::fixup`), which is also where the mmap flags are kept clear.
    pub fn info_bytes(&self) -> [u8; 288] {
        let m = &self.meta;
        let mut b = [0u8; 288];
        b[0..4].copy_from_slice(&m.device.to_le_bytes());
        b[8..12].copy_from_slice(&(m.stream as u32).to_le_bytes());
        b[12..16].copy_from_slice(&m.card.to_le_bytes());
        super::ctl::cpy(&mut b[16..80], &m.id);
        super::ctl::cpy(&mut b[80..160], &m.name);
        super::ctl::cpy(&mut b[160..192], &m.subname);
        b[192..196].copy_from_slice(&m.dev_class.to_le_bytes());
        b[196..200].copy_from_slice(&m.dev_subclass.to_le_bytes());
        b[200..204].copy_from_slice(&1u32.to_le_bytes());
        let avail = !self.opened() as u32;
        b[204..208].copy_from_slice(&avail.to_le_bytes());
        b
    }

    pub fn info_text(&self) -> String {
        let m = &self.meta;
        alloc::format!("card: {}\ndevice: {}\nsubdevice: 0\nstream: {}\nid: {}\nname: {}\nsubname: {}\nclass: {}\nsubclass: {}\nsubdevices_count: 1\nsubdevices_avail: {}\n",
            m.card, m.device, if m.stream == PLAYBACK { "PLAYBACK" } else { "CAPTURE" }, m.id, m.name, m.subname, m.dev_class, m.dev_subclass,
            !self.opened() as u32)
    }
    pub fn hw_params_text(&self) -> String {
        if !self.opened() { return "closed\n".into() }
        let rt = self.lock();
        if rt.state == OPEN { return "no setup\n".into() }
        alloc::format!("access: {}\nformat: {}\nsubformat: {}\nchannels: {}\nrate: {} ({}/{})\nperiod_size: {}\nbuffer_size: {}\n",
            ACCESS_NAMES.get(rt.access as usize).unwrap_or(&"?"), format_name(rt.format), if rt.subformat == 0 { "STD" } else { "MSBITS_MAX" },
            rt.channels, rt.rate, rt.rate_num, rt.rate_den, rt.period_size, rt.buffer_size)
    }
    pub fn sw_params_text(&self) -> String {
        if !self.opened() { return "closed\n".into() }
        let rt = self.lock();
        if rt.state == OPEN { return "no setup\n".into() }
        alloc::format!("tstamp_mode: {}\nperiod_step: {}\navail_min: {}\nstart_threshold: {}\nstop_threshold: {}\nsilence_threshold: {}\nsilence_size: {}\nboundary: {}\n",
            if rt.tstamp_mode == TSTAMP_ENABLE { "ENABLE" } else { "NONE" }, rt.period_step, rt.avail_min, rt.start_threshold,
            rt.stop_threshold, rt.silence_threshold, rt.silence_size, rt.boundary)
    }
    pub fn status_text(&self) -> String {
        if !self.opened() { return "closed\n".into() }
        let rt = self.lock();
        let t = rt.trigger_ns;
        alloc::format!("state: {}\nowner_pid   : {}\ntrigger_time: {}.{:09}\ntstamp      : {}.{:09}\ndelay       : {}\navail       : {}\navail_max   : {}\n-----\nhw_ptr      : {}\nappl_ptr    : {}\n",
            STATE_NAMES[rt.state as usize], rt.owner_pid, t / 1_000_000_000, t % 1_000_000_000, rt.tstamp_ns / 1_000_000_000, rt.tstamp_ns % 1_000_000_000,
            if self.running(&rt) { self.calc_delay(&rt) } else { 0 }, self.avail(&rt), rt.avail_max, rt.hw_ptr, rt.appl_ptr)
    }

    // ---------------- open / release ----------------

    /// snd_pcm_open: one opener at a time; a blocking open waits for the
    /// substream to become free (its file closed and its mappings gone).
    pub fn open(&self, flags: u32) -> KResult<()> {
        loop {
            if self.users.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() { break }
            if flags & O_NONBLOCK != 0 { return Err(EBUSY) }
            wait_until(&[&self.open_wq], None, || if self.opened() { None } else { Some(()) })?;
        }
        {
            let mut rt = self.lock();
            *rt = Rt::new();
            rt.owner_pid = (crate::tasks::get_current_pid() as i32);
        }
        self.backend.sync_stop();
        if let Err(e) = self.backend.open() { self.put_user(); return Err(e) }
        Ok(())
    }
    /// snd_pcm_release_substream: drop, hw_free, close. Mappings that are
    /// still live keep their ring and keep the substream busy.
    pub fn release(&self) {
        {
            let _op = self.op.lock();
            let _ = self.drop_();
            self.backend.sync_stop();
            let had = self.lock().state != OPEN;
            if had { let _ = self.backend.hw_free(); }
            *self.lock() = Rt::new();
        }
        self.put_user();
    }

    // ---------------- data mmap ----------------

    /// snd_pcm_mmap_data, the kernel half: validate a data mapping of `len`
    /// bytes at `offset` and hand back the ring it maps.
    ///
    /// The caller (the fd mmap dispatcher / VFS) installs
    /// `Ring::page_pfn(0..npages)` into the user VMA, keeps this
    /// `Arc<Ring>` for the mapping lifetime, and calls
    /// [`Substream::mmap_release`] when the VMA is closed. `maps` gates
    /// HW_PARAMS/HW_FREE (Linux's mmap_count) and the `users` reference
    /// keeps the substream busy until the mapping is gone, so a mapped
    /// buffer can neither be re-described nor its substream reopened.
    /// No VFS path routes a SndPcmDevice mmap here yet (file mmap only
    /// accepts regular files), so this is the kernel half that dispatch
    /// still needs -- another reason INFO_MMAP stays clear.
    pub fn mmap(&self, offset: u64, len: u64) -> KResult<(Arc<Ring>, u64)> {
        if offset % MMAP_PAGE != 0 || len == 0 || len % MMAP_PAGE != 0 {
            return Err(EINVAL);
        }
        if offset != MMAP_OFFSET_DATA {
            // Status/control records (old and new offsets) are not mapped.
            return Err(ENXIO);
        }
        let _op = self.op.lock();
        let ring = {
            let rt = self.lock();
            if rt.state == OPEN {
                return Err(EBADFD);
            }
            rt.ring.clone().ok_or(EBADFD)?
        };
        if len > ring.bytes() as u64 {
            return Err(EINVAL);
        }
        self.maps.fetch_add(1, Ordering::AcqRel);
        self.users.fetch_add(1, Ordering::AcqRel);
        Ok((ring, len))
    }

    /// Drop one data mapping (the VMA close half of [`Substream::mmap`]).
    /// The VFS must call it exactly once per successful mapping, after the
    /// mapping's PTEs are gone, so the ring's frames are back to their
    /// single owner reference before the mapping's `Arc<Ring>` drops.
    /// Unbalanced calls are ignored rather than wrapping the counter: a
    /// wrap would silently disable the HW_PARAMS/HW_FREE gate.
    pub fn mmap_release(&self) {
        if self.maps.fetch_sub(1, Ordering::AcqRel) == 0 {
            self.maps.fetch_add(1, Ordering::AcqRel);
            return;
        }
        self.put_user();
    }

    /// read(2)/write(2) entry point. `ubuf` is the user buffer address;
    /// the syscall layer hands us its already-validated user slice, and
    /// the transfer copies ring<->user per chunk through `uaccess`.
    pub fn transfer(&self, ubuf: u64, size: u64, nonblock: bool) -> KResult<u64> {
        self.xfer(nonblock, ubuf, size)
    }

    pub fn ioctl(&self, cmd: u32, arg: u64, nonblock: bool) -> KResult<i64> {
        if (cmd >> 8) & 0xff != b'A' as u32 { return Err(ENOTTY) }
        match cmd {
            IOCTL_PVERSION => { uaccess::write(arg, &PCM_VERSION)?; return Ok(0) }
            IOCTL_INFO => { uaccess::copy_to_user(arg, &self.info_bytes())?; return Ok(0) }
            // "just for compatibility" in Linux (pcm_native.c): the ioctl is
            // valid but deliberately does nothing, so success is its defined
            // behaviour, not a fake. Timestamp selection goes through TTSTAMP.
            IOCTL_TSTAMP => return Ok(0),
            IOCTL_TTSTAMP => {
                let v: i32 = uaccess::read(arg)?;
                if !(0..=2).contains(&v) { return Err(EINVAL) }
                self.lock().tstamp_type = v as u32;
                return Ok(0);
            }
            IOCTL_USER_PVERSION => { let v: u32 = uaccess::read(arg)?; self.lock().user_pversion = v; return Ok(0) }
            IOCTL_WRITEI_FRAMES if self.is_playback() => return self.xferi(nonblock, arg),
            IOCTL_READI_FRAMES if !self.is_playback() => return self.xferi(nonblock, arg),
            IOCTL_WRITEI_FRAMES | IOCTL_READI_FRAMES => return Err(ENOTTY),
            IOCTL_DRAIN => {
                if self.lock().state == OPEN { return Err(EBADFD) }
                return self.drain(nonblock);
            }
            _ => {}
        }
        let _op = self.op.lock();
        self.flush_stop();
        let r = match cmd {
            IOCTL_HW_REFINE => self.hw_refine(arg),
            IOCTL_HW_PARAMS => self.hw_params(arg),
            IOCTL_HW_FREE => self.hw_free(),
            IOCTL_SW_PARAMS => self.sw_params(arg),
            IOCTL_STATUS => self.status(arg, false),
            IOCTL_STATUS_EXT => self.status(arg, true),
            IOCTL_CHANNEL_INFO => {
                let ch: u32 = uaccess::read(arg)?;
                let rt = self.lock();
                if rt.state == OPEN { return Err(EBADFD) }
                if ch >= rt.channels { return Err(EINVAL) }
                let w = params::phys_width(rt.format).ok_or(EINVAL)?;
                let mut b = [0u8; 24];
                b[0..4].copy_from_slice(&ch.to_le_bytes());
                if rt.info & params::INFO_MMAP == 0 { b[8..16].copy_from_slice(&(-1i64).to_le_bytes()); }
                else {
                    b[16..20].copy_from_slice(&(ch * w).to_le_bytes());
                    b[20..24].copy_from_slice(&(rt.channels * w).to_le_bytes());
                }
                drop(rt);
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            IOCTL_PREPARE => self.prepare(),
            IOCTL_RESET => {
                let mut rt = self.lock();
                if !matches!(rt.state, RUNNING | PREPARED | PAUSED | SUSPENDED) { return Err(EBADFD) }
                self.do_reset(&mut rt);
                rt.appl_ptr = rt.hw_ptr;
                if self.is_playback() && rt.silence_size > 0 { self.playback_silence(&mut rt, None); }
                Ok(0)
            }
            IOCTL_START => { let rt = self.lock(); self.start(rt, RUNNING).map(|_| 0) }
            IOCTL_DROP => self.drop_(),
            IOCTL_PAUSE => self.pause(arg != 0),
            IOCTL_RESUME => self.resume(),
            IOCTL_XRUN => {
                let mut rt = self.lock();
                match rt.state { XRUN => Ok(0), RUNNING => { self.xrun(&mut rt); Ok(0) } _ => Err(EBADFD) }
            }
            IOCTL_HWSYNC => { let mut rt = self.lock(); self.hwsync(&mut rt).map(|_| 0) }
            IOCTL_DELAY => {
                let d = { let mut rt = self.lock(); self.hwsync(&mut rt)?; self.calc_delay(&rt) };
                uaccess::write(arg, &d)?;
                Ok(0)
            }
            IOCTL_SYNC_PTR => self.sync_ptr(arg),
            IOCTL_REWIND | IOCTL_FORWARD => {
                let frames: u64 = uaccess::read(arg)?;
                uaccess::write(arg, &0u64)?;
                let res: KResult<i64> = if frames == 0 { Ok(0) } else {
                    let mut rt = self.lock();
                    match self.hwsync(&mut rt) {
                        Err(e) => Err(e),
                        Ok(()) if cmd == IOCTL_REWIND => {
                            let avail = self.hw_avail(&rt) as i64;
                            if avail <= 0 { Ok(0) } else {
                                let n = frames.min(avail as u64);
                                let mut a = rt.appl_ptr as i64 - n as i64;
                                if a < 0 { a += rt.boundary as i64; }
                                Ok(if self.apply_appl_ptr(&mut rt, a as u64).is_ok() { n as i64 } else { 0 })
                            }
                        }
                        Ok(()) => {
                            let avail = self.avail(&rt) as i64;
                            if avail <= 0 { Ok(0) } else {
                                let n = frames.min(avail as u64);
                                let mut a = rt.appl_ptr + n;
                                if a >= rt.boundary { a -= rt.boundary; }
                                self.apply_appl_ptr(&mut rt, a).map(|_| n as i64)
                            }
                        }
                    }
                };
                let v = match res { Ok(n) => n, Err(e) => -(e.0 as i64) };
                uaccess::write(arg, &v)?;
                res.map(|_| 0)
            }
            IOCTL_WRITEN_FRAMES | IOCTL_READN_FRAMES => Err(EINVAL), // non-interleaved access is not offered
            IOCTL_LINK | IOCTL_UNLINK => Err(EOPNOTSUPP),
            _ => Err(ENOTTY),
        };
        self.flush_stop();
        r
    }

    pub fn poll(&self) -> u32 {
        let ok = if self.is_playback() { POLLOUT | POLLWRNORM } else { POLLIN | POLLRDNORM };
        let rt = self.st.lock();
        let avail = self.avail(&rt);
        let mut ready = match rt.state {
            RUNNING | PREPARED | PAUSED => if avail >= rt.avail_min { ok } else { 0 },
            DRAINING => if !self.is_playback() { if avail == 0 { ok | POLLERR } else { ok } } else { 0 },
            _ => ok | POLLERR,
        };
        // Queued PCM events are readable in both directions (a playback fd
        // polls POLLIN for them); the poll arm masks by the requested bits.
        if !rt.events.is_empty() { ready |= POLLIN | POLLRDNORM; }
        ready
    }
}

fn playback_avail(rt: &Rt) -> u64 {
    let mut a = rt.hw_ptr as i64 + rt.buffer_size as i64 - rt.appl_ptr as i64;
    if a < 0 { a += rt.boundary as i64; } else if a as u64 >= rt.boundary { a -= rt.boundary as i64; }
    a as u64
}
fn capture_avail(rt: &Rt) -> u64 {
    let mut a = rt.hw_ptr as i64 - rt.appl_ptr as i64;
    if a < 0 { a += rt.boundary as i64; }
    a as u64
}
fn update_silence_vars(rt: &mut Rt, ptr: u64, new_ptr: u64) {
    let mut delta = new_ptr as i64 - ptr as i64;
    if delta == 0 { return }
    if delta < 0 { delta += rt.boundary as i64; }
    if (delta as u64) < rt.silence_filled { rt.silence_filled -= delta as u64; } else { rt.silence_filled = 0; }
    rt.silence_start = new_ptr;
}
fn fill_silence_frames(rt: &Rt, ofs: u64, frames: u64) {
    let fb = rt.frame_bytes() as u64;
    if let Some(dst) = rt.ring.as_ref().and_then(|r| r.slice((ofs * fb) as usize, (frames * fb) as usize)) {
        params::fill_silence(rt.format, dst);
    }
}
fn accessible(rt: &Rt) -> KResult<()> {
    match rt.state {
        PREPARED | RUNNING | PAUSED => Ok(()),
        XRUN => Err(EPIPE),
        SUSPENDED => Err(ESTRPIPE),
        _ => Err(EBADFD),
    }
}
fn put_ts(b: &mut [u8], ns: u64) {
    b[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
    b[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
}

const ACCESS_NAMES: [&str; 5] = ["MMAP_INTERLEAVED", "MMAP_NONINTERLEAVED", "MMAP_COMPLEX", "RW_INTERLEAVED", "RW_NONINTERLEAVED"];
fn format_name(f: u32) -> String {
    const N: [&str; 15] = ["S8", "U8", "S16_LE", "S16_BE", "U16_LE", "U16_BE", "S24_LE", "S24_BE", "U24_LE", "U24_BE",
        "S32_LE", "S32_BE", "U32_LE", "U32_BE", "FLOAT_LE"];
    N.get(f as usize).map(|s| String::from(*s)).unwrap_or_else(|| alloc::format!("{}", f))
}
