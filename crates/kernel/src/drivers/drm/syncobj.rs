//! DRM sync objects — Linux-shaped binary + timeline signal tracking.
//!
//! Model (drivers/gpu/drm/drm_syncobj.c):
//!
//! * **Handles are per open file.** A syncobj handle is private to one
//!   `drm_file`. The table hangs off the open-file identity the VFS already
//!   assigns (`VNode::DrmDevice::file_id`, `fs/mod.rs:633`): `dup(2)` and
//!   `fork(2)` share the same `OpenFile` and therefore the same table (OFD
//!   semantics), while a second `open(2)` of `/dev/dri/card0` gets its own.
//!   Handle 3 in one file can never name an object in another.
//! * **Objects are refcounted.** The table holds an `Arc`; destroying the
//!   handle drops that reference, but an fd exported with HANDLE_TO_FD keeps
//!   the object alive, and FD_TO_HANDLE can re-import it into another handle
//!   (of the same or another file).
//! * **Binary vs timeline.** A binary object carries one fence (point 0); a
//!   timeline object carries a point -> fence map plus a signaled-point
//!   watermark. Waits park on the handle (`PendingBlock::Syncobj`) and are
//!   woken via [`crate::tasks::wake_syncoff_waiters`], then re-check.
//!
//! There is **no global handle namespace**: every resolution -- ioctl,
//! virtgpu execbuffer, and the scheduler park arm's lost-wakeup re-check
//! (the parked `PendingBlock::Syncobj` carries the owning file id, so
//! [`lookup_file_try`] reads exactly that file's table; [`lookup_any_try`]
//! scans the same per-file tables when only a handle is at hand) -- goes
//! through the tables below. Handle values come from one global counter
//! ([`alloc_id`] keeps them unique across files), so a wake keyed by
//! handle can never hit a different live object.
//!
//! Lock order (outermost first): `SYNCOBJ_FILES -> SyncObjFile -> SyncObj`.
//! The scheduler park arm nests them under
//! `SCHEDULER -> SYNCOBJ_WAIT_QUEUE` and only ever `try_lock`s the syncobj
//! locks there. `EVENTFDS` is a leaf: never held while taking any of the
//! above. A fence callback may run with a `SyncObj` held by the signaller,
//! and may run in IRQ context, so it only takes `EVENTFDS` (leaf), then
//! `try_lock`s the object (never blocks), then raises the eventfd after
//! releasing both.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sync::spinlock::SpinLock;
use crate::drivers::linuxkpi::fence::DmaFence;
use crate::fs::vfs::{EventFdState, VNode};

/// One DRM sync object. Shared by every handle/fd that references it.
pub struct SyncObj {
    /// Binary fence (timeline point 0). Always present: CREATE installs a
    /// fresh unsignaled fence, RESET replaces it in place, and an imported
    /// fence replaces or joins it. (Linux spells "reset" as a NULL fence;
    /// this kernel's EXPORT_SYNC_FILE probe expects a fresh binary syncobj
    /// to be exportable, so NULL is represented by an unsignaled fence.)
    pub fence: Arc<DmaFence>,
    /// Timeline points with an associated fence (may be unsignaled).
    pub points: BTreeMap<u64, Arc<DmaFence>>,
    /// Highest point known signaled (watermark): every point <= this is
    /// signaled whether or not it has an explicit fence entry.
    pub signaled_point: u64,
    /// True once the object is used as a timeline object (created with
    /// DRM_SYNCOBJ_CREATE_TYPE_TIMELINE, or first timeline operation).
    /// Linux makes this a creation-time type; auto-promotion keeps the
    /// existing niri probe (timeline ops on a flags=0 handle) working.
    pub timeline: bool,
}

impl SyncObj {
    /// Convenience constructor for a binary object. RESET no longer goes
    /// through this (it replaces the fence in place, [`SyncObj::reset`]).
    pub fn new(signaled: bool) -> Self {
        Self::new_with_flags(signaled, false)
    }

    pub fn new_with_flags(signaled: bool, timeline: bool) -> Self {
        let fence = Arc::new(DmaFence::new());
        if signaled {
            fence.signal();
        }
        SyncObj { fence, points: BTreeMap::new(), signaled_point: 0, timeline }
    }

    /// Binary SIGNAL, in place: signals the binary fence.
    ///
    /// Same chain-dropping rule as [`SyncObj::signal_collect`] (prefer that
    /// one when the caller holds the object lock: it defers fence callbacks
    /// until the guard is dropped).
    pub fn signal(&mut self) {
        self.points.clear();
        self.signaled_point = 0;
        self.timeline = false;
        self.fence.signal();
    }

    /// Binary SIGNAL (`drm_syncobj_assign_null_handle`): point 0 becomes
    /// signaled. Any exported fd sharing this fence observes it.
    ///
    /// `drm_syncobj_assign_null_handle` is `drm_syncobj_replace_fence(stub)`:
    /// it destroys a `dma_fence_chain` like any binary replace, so the
    /// timeline state goes too (same rule as [`SyncObj::add_point`] point 0).
    /// Returns the fence to signal once the caller has dropped the guard
    /// (callbacks may take scheduler locks; see `arm_fence_wake`).
    pub fn signal_collect(&mut self) -> Option<Arc<DmaFence>> {
        self.points.clear();
        self.signaled_point = 0;
        self.timeline = false;
        if self.fence.is_signaled() {
            None
        } else {
            Some(self.fence.clone())
        }
    }

    /// RESET, in place (`drm_syncobj_replace_fence(syncobj, NULL)`).
    ///
    /// In place is the point: replacing the object in the handle table (the
    /// old shape) left every fd/other-handle alias pointing at the previous
    /// object, so a reset was invisible through an exported fd. Linux keeps
    /// the object and swaps its fence. Timeline type is kept, points are
    /// dropped (Linux resets the timeline to point 0).
    pub fn reset(&mut self) {
        self.fence = Arc::new(DmaFence::new());
        self.points.clear();
        self.signaled_point = 0;
    }

    /// Binary state. For a timeline object point 0 is the latest submitted
    /// point (Linux waits on the chain head), so the newest point's fence
    /// decides when it is unsignaled.
    pub fn is_signaled(&self) -> bool {
        if self.fence.is_signaled() {
            return true;
        }
        self.timeline
            && self.points.values().next_back().map(|f| f.is_signaled()).unwrap_or(false)
    }

    /// Signal `point`, returning pre-existing unsignaled fences at or below
    /// it that the caller must signal AFTER dropping the syncobj lock
    /// (`DmaFence::signal` runs callbacks synchronously; a callback must
    /// never re-enter this lock). The fence for `point` itself is inserted
    /// already signaled (no callbacks can exist on it yet).
    pub fn signal_point_collect(&mut self, point: u64) -> Vec<Arc<DmaFence>> {
        let mut to_signal: Vec<Arc<DmaFence>> = Vec::new();
        if point == 0 {
            if !self.fence.is_signaled() {
                to_signal.push(self.fence.clone());
            }
            return to_signal;
        }
        self.timeline = true;
        if point > self.signaled_point {
            self.signaled_point = point;
        }
        for (_, f) in self.points.range_mut(..=point) {
            if !f.is_signaled() {
                to_signal.push(f.clone());
            }
        }
        let f = Arc::new(DmaFence::new());
        f.signal();
        self.points.insert(point, f);
        // Drop points the watermark now supersedes: `find_fence`/
        // `is_point_signaled` answer those from `signaled_point`, and an
        // exported fd holds its own Arc. Keeps a long-lived timeline from
        // growing one map entry per signaled point forever.
        self.points.retain(|&p, _| p >= point);
        to_signal
    }

    /// Install `fence` at `point` (TRANSFER / sync_file import). Point 0
    /// replaces the binary fence. An already-signaled fence bumps the
    /// watermark.
    pub fn add_point(&mut self, point: u64, fence: Arc<DmaFence>) {
        if point == 0 {
            // Linux `drm_syncobj_replace_fence`: the object's fence becomes
            // `fence`, replacing any `dma_fence_chain` wholesale. "Timeline"
            // is not a field upstream -- it is exactly "my fence is a
            // chain" -- so a binary replace drops the timeline state with
            // it. Keeping the old points would answer QUERY/TRANSFER from a
            // timeline the object no longer has.
            self.fence = fence;
            self.points.clear();
            self.signaled_point = 0;
            self.timeline = false;
            return;
        }
        self.timeline = true;
        if fence.is_signaled() && point > self.signaled_point {
            self.signaled_point = point;
        }
        self.points.insert(point, fence);
    }

    /// The fence governing `point`: the binary fence (or chain head) for
    /// point 0; for a timeline point, a fresh signaled fence if the
    /// watermark covers it, else the point's own fence or the next submitted
    /// point's fence. `None` = no such fence (Linux `-EINVAL`).
    pub fn find_fence(&self, point: u64) -> Option<Arc<DmaFence>> {
        if point == 0 {
            if self.fence.is_signaled() {
                return Some(self.fence.clone());
            }
            if self.timeline {
                if let Some(f) = self.points.values().next_back() {
                    return Some(f.clone());
                }
            }
            return Some(self.fence.clone());
        }
        if !self.timeline {
            return None;
        }
        if self.signaled_point >= point {
            let f = Arc::new(DmaFence::new());
            f.signal();
            return Some(f);
        }
        if let Some(f) = self.points.get(&point) {
            return Some(f.clone());
        }
        self.points.range(point..).next().map(|(_, f)| f.clone())
    }

    pub fn is_point_signaled(&self, point: u64) -> bool {
        if point == 0 {
            return self.is_signaled();
        }
        self.signaled_point >= point
            || self.points.range(point..).next().map(|(_, f)| f.is_signaled()).unwrap_or(false)
    }

    /// Is there a fence at (or above) `point` yet? WAIT_AVAILABLE waits on
    /// this instead of on signaled-ness.
    pub fn is_point_available(&self, point: u64) -> bool {
        if point == 0 {
            // Binary fence is always present in this kernel (see `fence`).
            return true;
        }
        self.timeline
            && (self.signaled_point >= point || self.points.range(point..).next().is_some())
    }

    /// Last signaled point (or last submitted point with `last_submitted`,
    /// DRM_SYNCOBJ_QUERY_FLAG_LAST_SUBMITTED).
    ///
    /// Linux (`drm_syncobj_query_ioctl`) reports **0** for any syncobj whose
    /// fence is not a `dma_fence_chain` -- a binary object, or a timeline
    /// object after a binary replace (`drm_syncobj_replace_fence`). It does
    /// not reject a binary handle: the old `None` here made the ioctl return
    /// EINVAL for a query Linux serves.
    ///
    /// `None` is kept in the signature for the ioctl's EINVAL arm (a fence
    /// that cannot be resolved), but is never returned today: this kernel
    /// always carries a fence (see the field docs).
    pub fn query_point(&self, last_submitted: bool) -> Option<u64> {
        if !self.timeline {
            // Non-chain fence: point 0, exactly like Linux's `else` branch.
            return Some(0);
        }
        if last_submitted {
            return Some(
                self.points.keys().next_back().copied().unwrap_or(0).max(self.signaled_point),
            );
        }
        let mut best = self.signaled_point;
        for (&pt, f) in &self.points {
            if f.is_signaled() {
                if pt > best {
                    best = pt;
                }
            } else {
                break;
            }
        }
        Some(best)
    }
}

/// Per-open-file syncobj handle table (`struct drm_file`'s `syncobj_table`).
pub struct SyncObjFile {
    /// handle -> refcounted syncobj, private to this open file.
    pub handles: BTreeMap<u32, Arc<SpinLock<SyncObj>>>,
}

static NEXT_SYNCOBJ_ID: AtomicU32 = AtomicU32::new(1);

/// Per-open-file handle tables, keyed by `VNode::DrmDevice::file_id`.
static SYNCOBJ_FILES: SpinLock<BTreeMap<u64, Arc<SpinLock<SyncObjFile>>>> =
    SpinLock::named("SYNCOBJ_FILES", BTreeMap::new());

/// Resolve `fd` to its eventfd state in the caller's fd table.
///
/// A registration stores this state `Arc` rather than the fd number: raising
/// the eventfd later may happen from a fence callback in IRQ context (where
/// `current_thread()` is the interrupted thread, not the registrant), or
/// after the registering process closed the fd. Linux holds the same kind of
/// reference (`eventfd_ctx` taken at registration). `None` = not an eventfd.
fn eventfd_state(fd: i32) -> Option<Arc<SpinLock<EventFdState>>> {
    if fd < 0 {
        return None;
    }
    let t = crate::tasks::current_thread()?;
    let proc = t.lock().process.clone();
    let p = proc.lock();
    let of = p.files.lock().fd_table.get(fd as usize)?.clone()?;
    // Bound the guard: never lock in a match scrutinee (AGENTS §16.12).
    let of = of.lock();
    match &of.vnode {
        VNode::EventFd(e) => Some(e.clone()),
        _ => None,
    }
}

/// Register an eventfd for `handle`/`point` (SYNCOBJ_EVENTFD). The
/// registration is claimed and fired by [`fire_eventfds`] once the point is
/// signaled (or available, with WAIT_AVAILABLE). Returns false if the handle
/// does not exist in this file or `fd` is not an eventfd.
pub fn register_eventfd(
    file_id: u64,
    handle: u32,
    point: u64,
    fd: i32,
    wait_available: bool,
) -> bool {
    let Some(obj) = lookup(file_id, handle) else { return false };
    let Some(state) = eventfd_state(fd) else { return false };
    // Binary objects have no timeline points: their only waitable point is 0
    // (Linux's binary syncobj fence), so normalize rather than parking the
    // registration on a point that can never signal.
    let point = {
        let g = obj.lock();
        if g.timeline { point } else { 0 }
    };
    EVENTFDS.lock().push(EventFdReg {
        handle,
        point,
        fd,
        wait_available,
        state,
        obj: Arc::downgrade(&obj),
    });
    // Race-free: a signal between the existence check above and the push is
    // caught here, because firing re-checks under the claimed registration.
    fire_eventfds(handle);
    true
}

/// One pending SYNCOBJ_EVENTFD registration.
///
/// `state` keeps the eventfd object alive independent of the fd table (the
/// Linux `eventfd_ctx` reference), so it can be raised from any context.
/// `obj` is weak: a registration never keeps a destroyed syncobj alive, and
/// a callback can upgrade it without touching the per-file tables.
#[derive(Clone)]
struct EventFdReg {
    handle: u32,
    point: u64,
    fd: i32,
    wait_available: bool,
    state: Arc<SpinLock<EventFdState>>,
    obj: Weak<SpinLock<SyncObj>>,
}

/// Pending eventfd registrations. Leaf lock: never held while taking
/// `SYNCOBJ_FILES`, a `SyncObj` or an eventfd state.
static EVENTFDS: SpinLock<Vec<EventFdReg>> = SpinLock::named("SYNCOBJ_EVENTFDS", Vec::new());

/// Raise an eventfd: the same effect as a userspace write of 1.
///
/// Context-independent, unlike `eventfd_signal_fd` (which resolves the fd
/// through `current_thread()`): the state Arc is held by the registration.
/// `wake_pipe_waiters` takes SCHEDULER, so the state lock is released first.
fn signal_eventfd(state: &Arc<SpinLock<EventFdState>>) {
    {
        let mut st = state.lock();
        // No `edge_gen` bump: mirror `eventfd_signal_fd`, the existing
        // kernel-side raise (EPOLLET consumers see the same behaviour as the
        // virtgpu out-fence eventfd).
        if st.semaphore {
            st.counter = st.counter.max(1);
        } else {
            st.counter = st.counter.saturating_add(1);
        }
    }
    crate::tasks::wake_pipe_waiters();
}

/// Signal registered eventfds whose point has become signaled (or
/// available). Must be called with no syncobj lock held.
///
/// Registrations are *claimed* (removed under `EVENTFDS`), tested, then
/// either fired or put back. The object is only ever `try_lock`ed: this also
/// runs from fence callbacks, which may fire while the signaller holds the
/// object (and in IRQ context), where a blocking lock would deadlock.
pub fn fire_eventfds(handle: u32) {
    let claimed: Vec<EventFdReg> = {
        let mut regs = EVENTFDS.lock();
        let mut claimed = Vec::new();
        let mut kept = Vec::with_capacity(regs.len());
        for r in regs.drain(..) {
            if r.handle == handle {
                claimed.push(r);
            } else {
                kept.push(r);
            }
        }
        *regs = kept;
        claimed
    };
    if claimed.is_empty() {
        return;
    }
    let mut fire: Vec<Arc<SpinLock<EventFdState>>> = Vec::new();
    let mut requeue: Vec<EventFdReg> = Vec::new();
    for r in claimed {
        let Some(obj) = r.obj.upgrade() else {
            // Object gone: the registration is dead.
            continue;
        };
        // Bounded retry only: the holder's critical sections are a few
        // instructions, so a short spin usually wins; a loser is requeued
        // and re-tested by the next signal path.
        let mut ready: Option<bool> = None;
        for _ in 0..64 {
            if let Some(g) = obj.try_lock() {
                ready = Some(if r.wait_available {
                    g.is_point_available(r.point)
                } else {
                    g.is_point_signaled(r.point)
                });
                break;
            }
            core::hint::spin_loop();
        }
        // `Some(true)` = point reached; `Some(false)` = not yet; `None` =
        // lock stayed contended (retry on the next signal path).
        match ready {
            Some(true) => fire.push(r.state.clone()),
            _ => requeue.push(r),
        }
    }
    if !requeue.is_empty() {
        let mut regs = EVENTFDS.lock();
        for r in requeue {
            let dup = regs.iter().any(|x| {
                x.handle == r.handle
                    && x.point == r.point
                    && x.fd == r.fd
                    && x.wait_available == r.wait_available
            });
            if !dup {
                regs.push(r);
            }
        }
    }
    for state in fire {
        signal_eventfd(&state);
    }
}

/// Drop every eventfd registration for `handle` (handle destroyed or its
/// file released).
pub fn drop_eventfds(handle: u32) {
    EVENTFDS.lock().retain(|r| r.handle != handle);
}

/// Arm a one-shot wake on an imported dma-fence: when it signals, parked
/// SYNCOBJ_WAIT waiters on `handle` are woken and any eventfd registered on
/// the handle is fired -- the same two effects as an explicit SIGNAL.
///
/// Lock discipline: `DmaFence::signal` runs callbacks with its own callback
/// lock released, but a callback can still run while the signaller holds a
/// `SyncObj` (and in IRQ context). It therefore only takes the
/// scheduler locks (`wake_syncoff_waiters`) and, inside `fire_eventfds`,
/// the leaf `EVENTFDS` lock plus a `try_lock` of the object -- never a
/// blocking syncobj lock, and never the registering process's fd table.
pub fn arm_fence_wake(fence: &Arc<DmaFence>, handle: u32) {
    if fence.is_signaled() {
        return;
    }
    fence.add_callback(alloc::boxed::Box::new(move || {
        crate::tasks::wake_syncoff_waiters(handle, 0);
        fire_eventfds(handle);
    }));
}

/// Resolve `handle` in `file_id`'s table. This is the only lookup the ioctls
/// use; another file's handle is simply "not found".
pub fn lookup(file_id: u64, handle: u32) -> Option<Arc<SpinLock<SyncObj>>> {
    let table = { SYNCOBJ_FILES.lock().get(&file_id).cloned() }?;
    let obj = { table.lock().handles.get(&handle).cloned() };
    obj
}

/// Resolve `handle` across every per-file table, without ever blocking.
///
/// This is the handle-only form of the scheduler park arm's lost-wakeup
/// re-check: it runs under `SCHEDULER -> SYNCOBJ_WAIT_QUEUE`, so it must not
/// block on the syncobj locks. Handles come from one global counter
/// ([`alloc_id`] keeps them unique across files), so at most one table owns
/// a value; this reads the authoritative per-file tables, which is why no
/// alias index exists. [`lookup_file_try`] is the exact-key form when the
/// parked wait carries its file id.
///
/// `Some(Some(obj))` = found; `Some(None)` = no table owns the handle (it
/// was destroyed or its file released -- resume so the wait loop takes its
/// EINVAL branch); `None` = a lock is contended, treat as "not yet
/// signaled" -- the signaller's wake finds the thread queued.
pub fn lookup_any_try(handle: u32) -> Option<Option<Arc<SpinLock<SyncObj>>>> {
    let files = SYNCOBJ_FILES.try_lock()?;
    for table in files.values() {
        let Some(handles) = table.try_lock() else { return None };
        if let Some(obj) = handles.handles.get(&handle) {
            return Some(Some(obj.clone()));
        }
    }
    Some(None)
}

/// Resolve `handle` in `file_id`'s own table, without ever blocking.
///
/// Exact-key form of [`lookup_any_try`]: `file_id` is the identity the
/// parked wait carries (`PendingBlock::Syncobj`), so this locks only the
/// one table that can own the handle -- no scan over every open DRM file,
/// and a contended unrelated file can never turn this into a false
/// "contended". Same try-lock contract and return shape:
/// `Some(Some(obj))` = found; `Some(None)` = that file has no table or no
/// such handle (destroyed/released -- resume so the wait loop takes its
/// EINVAL branch); `None` = a lock is contended, treat as "not yet
/// signaled".
pub fn lookup_file_try(file_id: u64, handle: u32) -> Option<Option<Arc<SpinLock<SyncObj>>>> {
    let files = SYNCOBJ_FILES.try_lock()?;
    let Some(table) = files.get(&file_id) else { return Some(None) };
    let Some(handles) = table.try_lock() else { return None };
    Some(handles.handles.get(&handle).cloned())
}

/// Install `handle -> obj` into `file_id`'s table.
pub fn insert_handle(file_id: u64, handle: u32, obj: Arc<SpinLock<SyncObj>>) {
    // FILES -> table nesting: a concurrent `remove_handle` may only prune
    // an empty table while holding FILES, so it cannot remove the table
    // between our lookup and our insert.
    let mut files = SYNCOBJ_FILES.lock();
    // Owned clone first: matching on `files.get(..)` and then inserting
    // in the None arm is the classic borrow-then-mutate shape.
    let existing = files.get(&file_id).cloned();
    let table = match existing {
        Some(t) => t,
        None => {
            let t = Arc::new(SpinLock::new(SyncObjFile { handles: BTreeMap::new() }));
            files.insert(file_id, t.clone());
            t
        }
    };
    table.lock().handles.insert(handle, obj);
}

/// Remove `handle` from `file_id`'s table. The object itself lives on while
/// any exported fd or other handle references it.
pub fn remove_handle(file_id: u64, handle: u32) -> Option<Arc<SpinLock<SyncObj>>> {
    let mut files = SYNCOBJ_FILES.lock();
    let table = files.get(&file_id).cloned()?;
    let mut t = table.lock();
    let obj = t.handles.remove(&handle);
    if obj.is_some() && t.handles.is_empty() {
        // Bound the table map: a file that destroys its handles leaves
        // nothing behind. `release_file` covers close-with-live-handles.
        files.remove(&file_id);
    }
    obj
}

/// Release everything an open file owns: its table, eventfd registrations,
/// and parked waiters (woken so they observe the vanished handle).
///
/// Called on the last close of a DRM file from `fsio::release_open_file`
/// (`VNode::DrmDevice` arm) and, for the process-exit fd teardown which does
/// not go through that path, from `fsio::release_ofd_flock_for_openfile`
/// (tasks.rs exit loop). Both run under the last-reference guard, so
/// dup/fork shares keep the table until the final close (OFD semantics).
///
/// This is the DRM file's whole last-close hook, so it also releases the
/// GEM/KMS resources the file created (`drm::release_file_resources`) --
/// Linux does both halves in `drm_file_free` (`drm_gem_release` then the
/// syncobj cleanup). They are separate functions because the resource half
/// needs `GLOBAL_DRM` and must run without the syncobj locks held.
pub fn release_file(file_id: u64) {
    release_file_syncobjs(file_id);
    crate::drivers::drm::release_file_resources(file_id);
}

/// The syncobj half of [`release_file`].
fn release_file_syncobjs(file_id: u64) {
    let handles: Vec<u32> = {
        let mut files = SYNCOBJ_FILES.lock();
        let Some(table) = files.remove(&file_id) else { return };
        let mut g = table.lock();
        core::mem::take(&mut g.handles).into_keys().collect()
    };
    for h in handles {
        crate::tasks::wake_syncoff_waiters(h, 0);
        drop_eventfds(h);
    }
}

/// Allocate a handle value. Values are globally unique (opaque to userspace):
/// the wake queue matches a parked wait by handle alone (there is no global
/// object index any more), so cross-file collisions must not happen. Linux's
/// idr is per-file; uniqueness is a stricter property, not a weaker one.
pub fn alloc_id() -> u32 {
    loop {
        let id = NEXT_SYNCOBJ_ID.fetch_add(1, Ordering::Relaxed);
        if id == 0 {
            continue;
        }
        // Uniqueness is checked against the per-file tables themselves --
        // the same authoritative source every lookup reads.
        let files = SYNCOBJ_FILES.lock();
        let in_use = files.values().any(|t| t.lock().handles.contains_key(&id));
        drop(files);
        if !in_use {
            return id;
        }
    }
}

// ── Deadlines ────────────────────────────────────────────────────────────────
//
// `time::TICKS` counts milliseconds since boot (`monotonic_nanos(ticks) ==
// ticks * 1e6`), and the syncobj ioctls take an absolute CLOCK_MONOTONIC
// nanosecond deadline, so the conversion is /1_000_000, not /10_000_000.
// `u64::MAX` (= `(u64)-1` = `(i64)-1`) is Linux's "infinite".

/// Maximum length of one park slice. Every park is bounded by a TICKS
/// deadline so an imported fence that signals without a wake callback is
/// still observed within one slice, and the Ferrite deadline wheel can
/// always expire the wait even under load.
pub const SYNCOBJ_POLL_MS: u64 = 20;

/// Absolute CLOCK_MONOTONIC nanoseconds -> TICKS milliseconds.
/// Negative (and therefore `u64::MAX`) means no deadline.
pub fn deadline_from_nsec(timeout_nsec: i64) -> u64 {
    if timeout_nsec < 0 {
        return u64::MAX;
    }
    (timeout_nsec as u64).saturating_add(999_999) / 1_000_000
}

/// Slice the user deadline for one park: never later than
/// `now + SYNCOBJ_POLL_MS`, never later than the user deadline.
pub fn park_deadline(deadline: u64) -> u64 {
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    now.saturating_add(SYNCOBJ_POLL_MS).min(deadline)
}

/// Current TICKS in milliseconds.
pub fn now_ticks() -> u64 {
    crate::time::TICKS.load(Ordering::Relaxed) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_on_binary_object_is_zero_not_einval() {
        // drm_syncobj_query_ioctl: a non-chain fence answers point 0.
        let so = SyncObj::new(false);
        assert_eq!(so.query_point(false), Some(0));
        assert_eq!(so.query_point(true), Some(0));
        let signaled = SyncObj::new(true);
        assert_eq!(signaled.query_point(false), Some(0));
    }

    #[test]
    fn binary_replace_drops_timeline_state() {
        // add_point(0, ..) is drm_syncobj_replace_fence: any chain is gone,
        // so points the old timeline carried must not answer afterwards.
        let mut so = SyncObj::new(false);
        let f5 = Arc::new(DmaFence::new());
        f5.signal();
        so.add_point(5, f5);
        assert_eq!(so.query_point(false), Some(5));
        so.add_point(0, Arc::new(DmaFence::new()));
        assert!(!so.timeline, "a binary replace leaves no chain");
        assert_eq!(so.query_point(false), Some(0));
        assert_eq!(so.find_fence(5), None, "old timeline point is gone");
    }

    #[test]
    fn binary_signal_drops_timeline_state() {
        // drm_syncobj_assign_null_handle is replace_fence(stub) too: a binary
        // SIGNAL on a timeline object destroys the chain.
        let mut so = SyncObj::new(false);
        so.signal_point_collect(7);
        assert_eq!(so.query_point(false), Some(7));
        let to_signal = so.signal_collect().expect("binary fence not yet signaled");
        to_signal.signal();
        assert!(!so.timeline, "binary SIGNAL leaves no chain");
        assert_eq!(so.query_point(false), Some(0), "no timeline point survives");
        assert!(so.is_signaled());
    }

    #[test]
    fn timeline_point_beyond_head_has_no_fence() {
        // dma_fence_chain_find_seqno returns -EINVAL when the head seqno is
        // below the requested point; the model answers with None.
        let mut so = SyncObj::new(false);
        so.signal_point_collect(3);
        assert!(so.find_fence(3).is_some());
        assert!(so.find_fence(4).is_none());
    }
}
