//! ALSA: the sound core. Cards with PCM devices and the character devices
//! under /dev/snd (major 116, Linux's static minor scheme). Drivers describe
//! their streams through `pcm::Backend` and register a `Card`; everything
//! user space sees (the control and PCM ioctls, the ring buffer, pointers
//! and states) lives in ctl.rs and pcm.rs.
//!
//! Adapted from Ferrite's sound core to DragOS seams: no trait-object
//! `Inode` dispatch (the VFS is `VNode`-based, see fs/vfs.rs), spinlocks are
//! `arch::sync::spinlock`, and waits are slice-parked on
//! `PendingBlock::Sleep` instead of a generic task wait queue (see `wait`
//! below). /proc/asound stays procfs-owned (fs/procfs.rs).
pub mod params;
pub mod pcm;
pub mod ctl;
pub mod ac97;
pub mod hda;
pub mod virtio_snd;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::arch::sync::spinlock::SpinLock;
use crate::errno::*;
use pcm::Substream;

pub const MAJOR: u64 = 116;
/// SNDRV_DEVICE_TYPE_*: minor = card * 32 + type (+ device)
pub const MINOR_CONTROL: u64 = 0;
pub const MINOR_PCM_PLAYBACK: u64 = 16;
pub const MINOR_PCM_CAPTURE: u64 = 24;

pub const PLAYBACK: usize = 0;
pub const CAPTURE: usize = 1;

/// Map a sound-core `KResult` onto the syscall layer's return shape
/// (`Err` carries the negated errno as u64, DragOS-wide convention).
pub fn sys_result<T>(r: KResult<T>) -> Result<T, u64> {
    r.map_err(|e| (-(e.0 as i64)) as u64)
}

/// Monotonic clock in nanoseconds (the only clock the PCM core waits on).
pub fn now_ns() -> u64 {
    crate::arch::x86_64::syscalls::epoll::monotonic_now_ns()
}
/// Wall clock in nanoseconds (TSTAMP_TYPE_GETTIMEOFDAY only).
pub fn realtime_ns() -> u64 {
    crate::time::realtime_nanos().max(0) as u64
}

/// One PCM device: up to one substream per direction.
pub struct Pcm {
    pub device: u32,
    pub id: alloc::string::String,
    pub name: alloc::string::String,
    pub dev_class: u32,
    pub dev_subclass: u32,
    pub streams: [Option<Arc<Substream>>; 2],
}

pub struct Card {
    pub number: u32,
    pub id: alloc::string::String,
    pub driver: alloc::string::String,
    pub shortname: alloc::string::String,
    pub longname: alloc::string::String,
    pub mixername: alloc::string::String,
    pub components: alloc::string::String,
    /// Mixer elements this card exposes through /dev/snd/controlC<n>.
    pub elements: Vec<ctl::Element>,
    pub pcms: Vec<Pcm>,
}

static CARDS: SpinLock<Vec<Arc<Card>>> = SpinLock::new(Vec::new());
pub fn card(n: u32) -> Option<Arc<Card>> { CARDS.lock().iter().find(|c| c.number == n).cloned() }
pub fn next_card_number() -> u32 { CARDS.lock().len() as u32 }

/// snd_card_set_id from the short name: its last word, letters and digits only.
pub fn card_id_from_name(name: &str) -> alloc::string::String {
    let last = name.split(' ').filter(|w| !w.is_empty()).last().unwrap_or("Card");
    let id: alloc::string::String = last.chars().filter(|c| c.is_ascii_alphanumeric()).take(15).collect();
    if id.is_empty() { "Default".into() } else { id }
}

/// Make a card visible: the registry the /dev/snd lookup in fs/mod.rs
/// resolves through. (Ferrite also mknods nodes and builds /proc/asound;
/// DragOS resolves /dev/snd/* by path pattern at lookup and keeps the
/// procfs asound nodes.)
pub fn register_card(card: Card) {
    let card = Arc::new(card);
    let n = card.number;
    let mut cs = CARDS.lock();
    cs.push(card);
    crate::println!("snd: card {} registered", n);
}

/// A sleeping lock for process context (Linux's mutex): serialises the
/// operations that call into a driver and may wait for the device.
pub struct Mutex { locked: AtomicBool, wq: WaitQueue }
pub struct MutexGuard<'a>(&'a Mutex);
impl Mutex {
    pub const fn new() -> Mutex { Mutex { locked: AtomicBool::new(false), wq: WaitQueue::new() } }
    pub fn lock(&self) -> MutexGuard<'_> {
        wait::wait_uninterruptible(&[&self.wq], || {
            self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok().map(|_| ())
        });
        MutexGuard(self)
    }
}
impl Drop for MutexGuard<'_> {
    fn drop(&mut self) {
        self.0.locked.store(false, Ordering::Release);
        self.0.wq.wake_one();
    }
}

/// Generation-counter wait queue + slice-parked waits.
///
/// Ferrite parks tasks on real wait queues and wakes them from interrupt
/// context. DragOS has no such queue; the approved slice-0 substitute is
/// to park on `PendingBlock::Sleep` in bounded slices (5 ms) and re-test
/// the condition on every wake. Wakers only bump the generation counter
/// (which the condition closures snapshot, as in Ferrite); the slice
/// bounds the wakeup latency instead of queue membership. Signal wakeups
/// arrive through `wake_blocked_for_pid`, which sweeps Sleep waiters, and
/// surface here as EINTR.
pub struct WaitQueue { seq: AtomicU64 }
impl WaitQueue {
    pub const fn new() -> WaitQueue { WaitQueue { seq: AtomicU64::new(0) } }
    pub fn generation(&self) -> u64 { self.seq.load(Ordering::Acquire) }
    pub fn wake_all(&self) { self.seq.fetch_add(1, Ordering::AcqRel); }
    pub fn wake_one(&self) { self.wake_all(); }
}

pub mod wait {
    use super::{now_ns, WaitQueue};
    use crate::errno::*;
    use crate::tasks::PendingBlock;

    /// Park length per slice. Short enough that PCM pointer latency stays
    /// inaudible at slice-0 buffer sizes, long enough to not spin a core.
    const SLICE_NS: u64 = 5_000_000;
    /// `PendingBlock::Sleep` deadlines are in **ticks** (1 tick = 1 ms;
    /// see `wake_expired_waiters`, which compares against `TICKS`), as
    /// every other caller (nanosleep, poll, io_uring) already does.
    /// The sound wait API takes nanosecond deadlines; convert at this
    /// boundary. (Passing ns straight through made a 5 ms slice sleep
    /// for ~60 s of ticks — the wb17–wb37 alsa drain hang.)
    const NS_PER_TICK: u64 = 1_000_000;

    fn signal_pending() -> bool {
        let Some(t) = crate::tasks::current_thread() else { return false };
        let (mask, tpend, proc) = {
            let g = t.lock();
            (g.sigmask, g.pending, g.process.clone())
        };
        if tpend & !mask != 0 { return true; }
        // Signals sent to the process may sit in Process.pending until the
        // return-to-user merge; a parked waiter is exactly the thread that
        // must observe them now or it sleeps through its own signal.
        proc.lock().pending & !mask != 0
    }

    /// Park the caller in one bounded slice (process context only: no
    /// spinlock held, and a current thread must exist). Drivers waiting on
    /// a device that has no completion IRQ yet call this between polls
    /// instead of spinning on the queue status.
    pub fn park_slice(deadline: Option<u64>) {
        let now = now_ns();
        let mut until = now + SLICE_NS;
        if let Some(d) = deadline { until = until.min(d); }
        if until <= now { return; }
        // Convert the ns wake time to a tick deadline (ceil, min +1 tick
        // so a sub-tick remainder still parks briefly instead of
        // returning immediately and busy-spinning).
        let tick_deadline = until.div_ceil(NS_PER_TICK);
        let now_ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        let tick_deadline = tick_deadline.max(now_ticks.saturating_add(1));
        crate::tasks::block_current_thread(PendingBlock::Sleep { deadline: tick_deadline });
    }

    pub fn wait_until<R>(wqs: &[&WaitQueue], deadline: Option<u64>, mut cond: impl FnMut() -> Option<R>) -> KResult<R> {
        let _ = wqs; // generations ride in the cond closures; slices bound latency
        loop {
            if let Some(r) = cond() { return Ok(r); }
            if let Some(d) = deadline { if now_ns() >= d { return Err(ETIMEDOUT); } }
            if signal_pending() { return Err(EINTR); }
            park_slice(deadline);
        }
    }

    pub fn wait_uninterruptible<R>(_wqs: &[&WaitQueue], mut cond: impl FnMut() -> Option<R>) -> R {
        loop {
            if let Some(r) = cond() { return r; }
            park_slice(None);
        }
    }
}

/// User-memory accessors with DragOS range validation (the same validators
/// the syscall layer uses; faults on validated-but-unmapped pages resolve
/// through the normal demand path, as everywhere else in DragOS).
pub mod uaccess {
    use crate::errno::*;
    use crate::memory::space::{validate_user_read_range, validate_user_write_range};

    pub fn copy_from_user(dst: &mut [u8], uaddr: u64) -> KResult<()> {
        if !validate_user_read_range(uaddr, dst.len()) { return Err(EFAULT); }
        unsafe { core::ptr::copy_nonoverlapping(uaddr as *const u8, dst.as_mut_ptr(), dst.len()); }
        Ok(())
    }
    pub fn copy_to_user(uaddr: u64, src: &[u8]) -> KResult<()> {
        if !validate_user_write_range(uaddr, src.len()) { return Err(EFAULT); }
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), uaddr as *mut u8, src.len()); }
        Ok(())
    }
    pub fn read<T: Copy>(addr: u64) -> KResult<T> {
        if !validate_user_read_range(addr, core::mem::size_of::<T>()) { return Err(EFAULT); }
        Ok(unsafe { core::ptr::read_unaligned(addr as *const T) })
    }
    pub fn write<T: Copy>(addr: u64, v: &T) -> KResult<()> {
        if !validate_user_write_range(addr, core::mem::size_of::<T>()) { return Err(EFAULT); }
        unsafe { core::ptr::write_unaligned(addr as *mut T, *v); }
        Ok(())
    }
}
