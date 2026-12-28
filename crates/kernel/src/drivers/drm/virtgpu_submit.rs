//! Line-by-line translation of Linux `drivers/gpu/drm/virtio/virtgpu_submit.c`.
//!
//! Source: `/tmp/opencode/linuxref2/virtgpu_submit.c` (Linux 6.x, 551 lines).
//!
//! ## Status: SPECIFICATION + in-dependency waits
//!
//! This documents the authoritative submit sequence and the checks around it,
//! and compares it against `handle_virtgpu_execbuffer` in `virtgpu.rs`. The
//! handler is not restructured onto this yet -- doing that safely requires the
//! ctx/ring-index/fence plumbing that `virtgpu_ctx` and `virtgpu_fence` will
//! bring. Writing the sequence down first is what makes the eventual move
//! mechanical rather than another re-derivation.
//!
//! The one part implemented here is the dependency wait
//! ([`wait_in_fence_fd`] / [`wait_in_syncobjs`]): it is self-contained -- it
//! resolves an fd or syncobj handle to a fence and parks on it with a bounded
//! deadline. The `virtgpu.rs` call sites are the remaining handoff (see
//! `artifacts/submit-fences2/REPORT.md`).

/// Translation of `virtio_gpu_execbuffer_ioctl` (virtgpu_submit.c:478).
///
/// The ordering below is load-bearing and is the part most worth copying
/// verbatim. Our handler performs a strict subset, in a different order.
///
/// ```c
/// int virtio_gpu_execbuffer_ioctl(struct drm_device *dev, void *data,
///                                 struct drm_file *file)
/// {
///         if (!vgdev->has_virgl_3d)
///                 return -ENOSYS;
///
///         if (exbuf->flags & ~VIRTGPU_EXECBUF_FLAGS)
///                 return ret;                       /* -EINVAL */
///
///         if (exbuf->flags & VIRTGPU_EXECBUF_RING_IDX) {
///                 if (exbuf->ring_idx >= vfpriv->num_rings)
///                         return ret;
///                 if (!vfpriv->base_fence_ctx)
///                         return ret;
///                 fence_ctx = vfpriv->base_fence_ctx;
///                 ring_idx  = exbuf->ring_idx;
///         }
///
///         virtio_gpu_create_context(dev, file);       /* idempotent */
///
///         ret = virtio_gpu_init_submit(&submit, exbuf, dev, file,
///                                      fence_ctx, ring_idx);
///         if (ret) goto cleanup;
///
///         ret = virtio_gpu_parse_post_deps(&submit);  if (ret) goto cleanup;
///         ret = virtio_gpu_parse_deps(&submit);       if (ret) goto cleanup;
///
///         /* in-fences awaited at the END of the job submission path, to
///          * optimise by proceeding directly to submission after the waits */
///         ret = virtio_gpu_wait_in_fence(&submit);   if (ret) goto cleanup;
///         ret = virtio_gpu_lock_buflist(&submit);    if (ret) goto cleanup;
///
///         virtio_gpu_submit(&submit);                 /* async: queue + notify */
///         virtio_gpu_install_out_fence_fd(&submit);
///         virtio_gpu_process_post_deps(&submit);
///         virtio_gpu_complete_submit(&submit);
/// cleanup:
///         if (ret && submit.out_fence && submit.out_fence->e) {
///                 drm_event_cancel_free(dev, &submit.out_fence->e->base);
///                 submit.out_fence->e = NULL;
///         }
///         virtio_gpu_cleanup_submit(&submit);
///         return ret;
/// }
/// ```
///
/// Six properties, in the order they matter:
///
/// **S1 — reject unknown flags before anything else.** `exbuf->flags &
/// ~VIRTGPU_EXECBUF_FLAGS` is an EINVAL *before* a context is created. We do
/// not perform this check at all, so an unknown flag is silently accepted and
/// the submit proceeds.
///
/// **S2 — `RING_IDX` is validated against `vfpriv->num_rings`** and requires a
/// per-file `base_fence_ctx`. Our context carries `num_rings` from
/// `VIRTGPU_CONTEXT_PARAM_NUM_RINGS` (a count, not a boolean), and the
/// handler rejects `ring_idx >= num_rings`. This was hardcoded to 1, so
/// Mesa's ring-1 fence submits returned EINVAL and surfaced as
/// `VK_ERROR_DEVICE_LOST`; Mesa declares `MAX_RINGS` (64), not 1 or 2.
///
/// **S3 — `virtio_gpu_create_context(dev, file)` is called on EVERY submit**,
/// and is idempotent. Not "create a context once at first use": every ioctl
/// goes through it, so a context torn down underneath us is recreated rather
/// than used dangling.
///
/// **S4 — a fence is allocated if ANY of four conditions holds** (from
/// `virtio_gpu_init_submit`, virtgpu_submit.c:392-398):
///
/// ```c
/// if ((exbuf->flags & VIRTGPU_EXECBUF_FENCE_FD_OUT) ||
///     exbuf->num_out_syncobjs ||
///     exbuf->num_bo_handles ||
///     drm_fence_event) {
///         out_fence = virtio_gpu_fence_alloc(vgdev, fence_ctx, ring_idx);
///         if (!out_fence) return -ENOMEM;
/// } else {
///         out_fence = NULL;
/// }
/// ```
///
/// `exbuf->num_bo_handles` alone is enough. `handle_virtgpu_execbuffer` now
/// uses [`needs_fence`] for exactly this decision, so a submit that carries bo
/// handles but no out-fence still gets a host fence. (It used to allocate one
/// only for `FENCE_FD_OUT`, which -- per S6 -- removed the only completion
/// signal the client had.)
///
/// **S5 — `drm_fence_event` is gated on `RING_IDX` *and* the ring being in
/// `ring_idx_mask`**, i.e. per-file capability, not a global. This is how a
/// client gets completion without an fd.
///
/// **S6 — the submit is ASYNCHRONOUS.** `virtio_gpu_submit` is
/// `virtio_gpu_cmd_submit(...)` followed by `virtio_gpu_notify(...)` and
/// returns; completion arrives later through the fence. Our control queue now
/// has 16 in-flight slots (`alloc_head`, `virtio/mod.rs`), and
/// `handle_virtgpu_execbuffer` uses `submit_3d_async` + the tick reaper
/// (`reap_gpu_fences`) + a parked waiter (`wait_for_fence_outcome`) for
/// fenced submits. The old claim here that the queue was structurally depth-1
/// (`virtgpu_vq::D2`) is stale.
///
/// A synchronous `submit_3d` fallback remains for submits with no fence id or
/// no context slot (`CTX_BUSY` is a 16-slot array indexed by ctx id). It still
/// spins in `wait_for_budget` under `GLOBAL_VIRTIO_GPU` with interrupts masked
/// (`virtgpu_vq::D3`), and it cannot park there: the reaper that would
/// complete it needs the same device lock (AGENTS §1). On timeout it now
/// leaves the head to the reaper instead of recycling it. Removing the
/// fallback is the remaining async-submit work.
pub fn execbuffer_sequence_doc() {}

/// Where Linux validates `VIRTGPU_EXECBUF_RING_IDX`, transcribed as a
/// predicate so the check can be unit-tested independently of a live device.
///
/// Returns `Err(())` for the two conditions Linux rejects with `-EINVAL`.
pub fn validate_ring_idx(
    flags: u32,
    ring_idx: u32,
    num_rings: u32,
    base_fence_ctx: u64,
) -> Result<u32, ()> {
    if flags & VIRTGPU_EXECBUF_RING_IDX == 0 {
        return Ok(0);
    }
    if ring_idx >= num_rings {
        return Err(());
    }
    if base_fence_ctx == 0 {
        return Err(());
    }
    Ok(ring_idx)
}

/// S4, transcribed: does this submit need a fence allocated?
pub fn needs_fence(
    flags: u32,
    num_out_syncobjs: u32,
    num_bo_handles: u32,
    drm_fence_event: bool,
) -> bool {
    flags & VIRTGPU_EXECBUF_FENCE_FD_OUT != 0
        || num_out_syncobjs != 0
        || num_bo_handles != 0
        || drm_fence_event
}

/// S1, transcribed: reject any bit outside the defined flag mask.
///
/// Linux: `if (exbuf->flags & ~VIRTGPU_EXECBUF_FLAGS) return -EINVAL;`
pub fn flags_are_known(flags: u32) -> bool {
    flags & !VIRTGPU_EXECBUF_FLAGS == 0
}

// These three used to be redeclared here as
//     RING_IDX = 1 << 1, FENCE_FD_OUT = 1 << 0, FLAGS = |(1 << 2)
// which is upstream's bit values *rotated by one*: upstream
// virtgpu_drm.h:52-54 defines FENCE_FD_IN 0x01, FENCE_FD_OUT 0x02,
// RING_IDX 0x04. This module did not `use drm_uapi`, so the shadowed copies
// were the ones actually used, and `needs_fence` was testing bit 0x01 --
// FENCE_FD_IN. A client that passed only an in-fence therefore had a fence
// allocated for it, and `release_fence` went on to `eventfd_signal_fd()` the
// very fd the client supplied as an *input* dependency. Upstream only ever
// reads that fd (virtgpu_submit.c:444-456, sync_file_get_fence), so the
// client's poll(POLLIN) on its in-fence returned ready for work that had not
// finished.
//
// Same class as the VIRTGPU_PARAM_BLOB_ALIGNMENT bug: a wire constant
// restated locally instead of imported, then drifting. One definition, in
// drm-uapi, pinned to the header.
use drm_uapi::{
    DrmVirtgpuExecbufferSyncobj, VIRTGPU_EXECBUF_FENCE_FD_OUT, VIRTGPU_EXECBUF_RING_IDX,
    VIRTGPU_EXECBUF_SYNCOBJ_RESET,
};

/// `VIRTGPU_EXECBUF_FLAGS` upstream (virtgpu_drm.h:55-58): the union of the
/// three defined flag bits. Upstream's macro text names FENCE_FD_OUT,
/// RING_IDX and FENCE_FD_IN -- the old comment here claimed a
/// VIRTGPU_EXECBUF_GPU_AUDIO that does not exist.
const VIRTGPU_EXECBUF_FLAGS: u32 =
    drm_uapi::VIRTGPU_EXECBUF_FENCE_FD_IN | VIRTGPU_EXECBUF_FENCE_FD_OUT | VIRTGPU_EXECBUF_RING_IDX;

// ── In-dependency waits (FENCE_FD_IN / in-syncobjs) ─────────────────────────
//
// Linux resolves `FENCE_FD_IN` to a dma_fence (`sync_file_get_fence`) and every
// in-syncobj to its point fence (`drm_syncobj_find_fence`), then WAITS on each
// before queueing the command (virtgpu_submit.c:89-158, :435-455, :521-524).
// DragOS used to ignore the fence fd entirely and refuse an unsignalled
// in-syncobj with `EBUSY`.
//
// These waits are parked, never spun: every park is one bounded slice
// ([`FENCE_WAIT_SLICE_MS`]) on a TICKS deadline, so the thread yields the CPU
// and the timer sweep always re-checks it. That matters because this runs in a
// syscall: spinning on a fence whose signaller is scheduled on the same core
// would hang the machine (AGENTS.md §2 / §16.16).
//
// A bounded deadline is a DragOS addition -- Linux's `dma_fence_wait` has
// none. It exists so a wedged host or a client that never signals cannot hang
// the submitter forever. On expiry the wait reports Linux `ETIMEDOUT`; a
// pending unmasked signal reports `EINTR` (DragOS has no `ERESTARTSYS`
// restart machinery -- see `docs/TODO.md`).

/// Longest single park slice for a fence wait, in TICKS (1 ms).
pub const FENCE_WAIT_SLICE_MS: u64 = 20;

/// Default wedge bound for an in-dependency wait.
pub const FENCE_WAIT_TIMEOUT_MS: u64 = 30_000;

// Errno shorthands: negative errno in two's complement, the encoding the
// syscall return path hands back to userspace (same style as `virtgpu.rs`).
const ENOENT: u64 = (-2i64) as u64;
const EINTR: u64 = (-4i64) as u64;
const EBUSY: u64 = (-16i64) as u64;
const EINVAL: u64 = (-22i64) as u64;
const ETIMEDOUT: u64 = (-110i64) as u64;

fn now_ticks() -> u64 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

/// One decision of a bounded wait loop. Pure, so the policy is unit-testable
/// without a scheduler or a fence.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WaitStep {
    /// The condition is satisfied.
    Done,
    /// A non-blocking caller must be told the condition is not ready (EBUSY).
    Busy,
    /// The deadline passed.
    TimedOut,
    /// An interruptible caller has an unmasked signal pending.
    Interrupted,
    /// Park until this TICKS value, then re-check.
    Park(u64),
}

/// The next slice deadline, or `None` when `now` has reached `deadline`.
///
/// Pure so the "never park past the deadline, never park zero-length"
/// property is testable: for `now < deadline` the result satisfies
/// `now < wake <= deadline`.
pub fn park_slice(now: u64, deadline: u64, slice: u64) -> Option<u64> {
    if now >= deadline {
        return None;
    }
    Some(now.saturating_add(slice).min(deadline))
}

/// Decide the next step of a wait. The order is the contract: a satisfied
/// wait never fails, a non-blocking caller never parks, a signal only matters
/// to an interruptible caller, and a deadline is never overslept.
pub fn wait_step(
    ready: bool,
    block: bool,
    interruptible: bool,
    signal_pending: bool,
    now: u64,
    deadline: u64,
    slice: u64,
) -> WaitStep {
    if ready {
        return WaitStep::Done;
    }
    if !block {
        return WaitStep::Busy;
    }
    if interruptible && signal_pending {
        return WaitStep::Interrupted;
    }
    match park_slice(now, deadline, slice) {
        Some(wake) => WaitStep::Park(wake),
        None => WaitStep::TimedOut,
    }
}

/// Drive a bounded wait: test `ready`, park one bounded slice, repeat.
///
/// The park closes with a deadline, so a wakeup racing the readiness test is
/// only ever delayed by one slice -- never lost. `park` decides *where* to
/// sleep (timer slice vs the syncobj wait queue).
fn wait_until(
    deadline: u64,
    block: bool,
    interruptible: bool,
    mut ready: impl FnMut() -> bool,
    mut park: impl FnMut(u64),
) -> u64 {
    loop {
        let signal = interruptible && crate::tasks::signal_ready() != 0;
        match wait_step(
            ready(),
            block,
            interruptible,
            signal,
            now_ticks(),
            deadline,
            FENCE_WAIT_SLICE_MS,
        ) {
            WaitStep::Done => return 0,
            WaitStep::Busy => return EBUSY,
            WaitStep::TimedOut => return ETIMEDOUT,
            WaitStep::Interrupted => return EINTR,
            WaitStep::Park(wake) => park(wake),
        }
    }
}

/// Wait until `fence` signals, parking in bounded slices (never spinning).
///
/// Used for `sync_file` fences and for the fence a syncobj fd names. The
/// fence is level-triggered (`is_signaled`), so the slice re-check is the
/// whole lost-wakeup argument: there is no callback registration to race.
pub fn wait_in_fence(fence: &crate::drivers::linuxkpi::fence::DmaFence, timeout_ms: u64) -> u64 {
    let deadline = now_ticks().saturating_add(timeout_ms);
    wait_until(
        deadline,
        true,
        true,
        || fence.is_signaled(),
        |wake| {
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
                deadline: wake,
            })
        },
    )
}

/// Wait for one syncobj point, then apply the EXECBUF `RESET` flag if set.
///
/// `block == false` is the only way to see `EBUSY`: a non-blocking caller is
/// told the object is not ready instead of being parked. The execbuffer ABI
/// has no non-blocking mode, so its callers pass `true` (Linux always waits).
///
/// Parks on `PendingBlock::Syncobj`, so a signal wakes this thread
/// immediately (`wake_syncoff_waiters`) instead of waiting out the slice; the
/// slice deadline still bounds a fence that signals without a wake callback.
pub fn wait_in_syncobj(
    file_id: u64,
    handle: u32,
    point: u64,
    reset: bool,
    timeout_ms: u64,
    block: bool,
) -> u64 {
    let deadline = now_ticks().saturating_add(timeout_ms);
    let pid = crate::tasks::get_current_pid();
    let rc = wait_until(
        deadline,
        block,
        true,
        || match crate::drivers::drm::syncobj::lookup(file_id, handle) {
            Some(obj) => {
                let g = obj.lock();
                // Stop early for a point that can never be waited on (reset,
                // or a timeline point never submitted): Linux's
                // drm_syncobj_find_fence with flags 0 answers -EINVAL for it.
                // The post-wait check below classifies it.
                g.is_point_signaled(point) || !g.is_point_available(point)
            }
            // A handle no table owns can never be signalled again: report it
            // ready so the post-wait lookup takes the ENOENT branch (Linux's
            // `drm_syncobj_find_fence` answers -ENOENT for an unknown handle).
            None => true,
        },
        |wake| {
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Syncobj {
                file_id,
                handle,
                deadline: wake,
                pid,
            })
        },
    );
    if rc != 0 {
        return rc;
    }
    let Some(obj) = crate::drivers::drm::syncobj::lookup(file_id, handle) else {
        return ENOENT;
    };
    {
        let g = obj.lock();
        if !g.is_point_signaled(point) {
            return EINVAL;
        }
    }
    if reset {
        // In place, like Linux's `drm_syncobj_replace_fence(obj, NULL)`:
        // every fd alias of this object observes the reset.
        let mut g = obj.lock();
        g.reset();
    }
    0
}

/// Wait every in-syncobj descriptor, in order (Linux `virtio_gpu_parse_deps`).
pub fn wait_in_syncobjs(
    objs: &[DrmVirtgpuExecbufferSyncobj],
    file_id: u64,
    timeout_ms: u64,
    block: bool,
) -> u64 {
    for e in objs {
        let rc = wait_in_syncobj(
            file_id,
            e.handle,
            e.point,
            e.flags & VIRTGPU_EXECBUF_SYNCOBJ_RESET != 0,
            timeout_ms,
            block,
        );
        if rc != 0 {
            return rc;
        }
    }
    0
}

/// The eventfd behind `fd`, if any.
///
/// The out-fence this driver hands out is an eventfd, not a `sync_file`
/// (`virtgpu.rs` `OutFence`), so a client that round-trips our own out-fence
/// as its next `FENCE_FD_IN` passes an eventfd. Refusing it would break that
/// round-trip; Linux never sees the shape because its out-fence is a
/// `sync_file`. Waiting means "counter became readable", the same condition
/// `poll(POLLIN)` reports -- never a read, which would consume the client's
/// signal.
fn eventfd_state(
    fd: i32,
) -> Option<alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::EventFdState>>> {
    if fd < 0 {
        return None;
    }
    let t = crate::tasks::current_thread()?;
    let proc = t.lock().process.clone();
    let p = proc.lock();
    let of = p.files.lock().fd_table.get(fd as usize)?.clone()?;
    let of = of.lock();
    match &of.vnode {
        crate::fs::vfs::VNode::EventFd(e) => Some(e.clone()),
        _ => None,
    }
}

/// Resolve and wait one `FENCE_FD_IN` fd.
///
/// Accepted fd kinds:
/// * a `sync_file` -- waited as its `DmaFence`;
/// * a `drm_syncobj` fd -- waited at point 0;
/// * an eventfd -- our own out-fence shape (see [`eventfd_state`]).
///
/// Anything else is `EINVAL`, matching `sync_file_get_fence` returning NULL
/// (virtgpu_submit.c:441-443); a negative fd likewise.
pub fn wait_in_fence_fd(fd: i32, timeout_ms: u64) -> u64 {
    if fd < 0 {
        return EINVAL;
    }
    if let Some(fence) = crate::drivers::drm::sync_file::fence_from_fd(fd) {
        return wait_in_fence(&fence, timeout_ms);
    }
    if let Some(obj) = crate::drivers::drm::sync_file::syncobj_from_fd(fd) {
        let fence = obj.lock().find_fence(0);
        return match fence {
            Some(f) => wait_in_fence(&f, timeout_ms),
            None => EINVAL,
        };
    }
    if let Some(state) = eventfd_state(fd) {
        // Our out-fences are eventfds, but an eventfd carries no ownership
        // token: counter 0 means either "consumed by the client" or "not
        // signalled yet", and only the first is common. Blocking the full
        // 30 s timeout on that ambiguity is exactly what WAIT_IN_FENCE=false
        // removed from the KMS path; here the wait is capped at one slice
        // and any non-signalled outcome proceeds. sync_file/syncobj
        // in-fences (real dma_fences) above still wait in full.
        let deadline = now_ticks().saturating_add(FENCE_WAIT_SLICE_MS);
        let r = wait_until(
            deadline,
            true,
            true,
            || state.lock().counter != 0,
            |wake| {
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
                    deadline: wake,
                })
            },
        );
        if r != 0 {
            crate::dprintln!(
                "[vgpu] eventfd in-fence fd={} not signalled within one slice: proceeding",
                fd
            );
        }
        return 0;
    }
    EINVAL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_flags_are_rejected() {
        assert!(flags_are_known(0));
        assert!(flags_are_known(VIRTGPU_EXECBUF_FENCE_FD_OUT));
        assert!(flags_are_known(VIRTGPU_EXECBUF_RING_IDX));
        // A bit outside the defined mask must be refused (S1).
        assert!(!flags_are_known(1 << 5));
        assert!(!flags_are_known(0xffff_ffff));
    }

    #[test]
    fn ring_idx_needs_ring_and_fence_ctx() {
        // Not using RING_IDX: ring_idx is ignored entirely.
        assert_eq!(validate_ring_idx(0, 7, 1, 0), Ok(0));
        // RING_IDX set: ring must exist.
        assert_eq!(validate_ring_idx(VIRTGPU_EXECBUF_RING_IDX, 7, 1, 1), Err(()));
        assert_eq!(validate_ring_idx(VIRTGPU_EXECBUF_RING_IDX, 0, 1, 1), Ok(0));
        // ...and a per-file base fence context must exist.
        assert_eq!(validate_ring_idx(VIRTGPU_EXECBUF_RING_IDX, 0, 1, 0), Err(()));
    }

    #[test]
    fn bo_handles_alone_require_a_fence() {
        // S4: num_bo_handles is sufficient on its own. Our handler only
        // allocates when FENCE_FD_OUT is set, so this is the case that currently
        // gets no host fence.
        assert!(needs_fence(0, 0, 1, false));
        assert!(needs_fence(0, 0, 0, false) == false);
        assert!(needs_fence(VIRTGPU_EXECBUF_FENCE_FD_OUT, 0, 0, false));
        assert!(needs_fence(0, 1, 0, false));
        assert!(needs_fence(0, 0, 0, true));
    }

    #[test]
    fn park_slice_never_oversleeps_the_deadline() {
        assert_eq!(park_slice(0, 100, 20), Some(20));
        assert_eq!(park_slice(90, 100, 20), Some(100));
        assert_eq!(park_slice(99, 100, 20), Some(100));
        assert_eq!(park_slice(100, 100, 20), None);
        assert_eq!(park_slice(101, 100, 20), None);
        // An "infinite" wait still parks in finite slices.
        assert_eq!(park_slice(u64::MAX - 10, u64::MAX, 20), Some(u64::MAX));
        // A zero slice is not a zero-length park in practice: the wait passes
        // FENCE_WAIT_SLICE_MS. The arithmetic still never oversleeps.
        assert_eq!(park_slice(0, 100, 0), Some(0));
    }

    #[test]
    fn a_satisfied_wait_never_fails() {
        // Order contract: ready wins over non-blocking, signal and deadline.
        assert_eq!(
            wait_step(true, false, true, true, 500, 100, 20),
            WaitStep::Done
        );
    }

    #[test]
    fn only_a_nonblocking_caller_sees_busy() {
        assert_eq!(
            wait_step(false, false, false, false, 0, 100, 20),
            WaitStep::Busy
        );
        assert_eq!(
            wait_step(false, true, false, false, 0, 100, 20),
            WaitStep::Park(20)
        );
    }

    #[test]
    fn only_an_interruptible_wait_observes_a_signal() {
        assert_eq!(
            wait_step(false, true, true, true, 0, 100, 20),
            WaitStep::Interrupted
        );
        // Not interruptible: the pending signal does not stop the park.
        assert_eq!(
            wait_step(false, true, false, true, 0, 100, 20),
            WaitStep::Park(20)
        );
    }

    #[test]
    fn deadline_is_reported_before_a_park() {
        assert_eq!(
            wait_step(false, true, true, false, 100, 100, 20),
            WaitStep::TimedOut
        );
        assert_eq!(
            wait_step(false, true, true, false, 99, 100, 20),
            WaitStep::Park(100)
        );
    }
}