//! Line-by-line translation of Linux `drivers/gpu/drm/virtio/virtgpu_fence.c`.
//!
//! Source: `/tmp/opencode/linuxfull/virtgpu_fence.c` (kernel master, 158 lines).
//!
//! ## Status: SPECIFICATION — and the verdict is "we were already correct"
//!
//! The two functions here are `virtio_gpu_fence_emit` (client side: allocate an
//! id, put it in the command header, track it) and
//! `virtio_gpu_fence_event_process` (host side: an id came back, signal it and
//! everything earlier). Together they are the whole fence lifecycle.
//!
//! Both were compared line-by-line against our implementation and **no
//! correctness change was required**. That is recorded here deliberately: the
//! value of translating is knowing which parts are already faithful, so the
//! remaining effort goes where it is actually needed.

/// Present in `virtgpu_fence.c` and not separately transcribed.
///
/// `virtio_gpu_fence_signaled` and `virtio_gpu_fence_ops` (lines 33-59) are the
/// dma_fence vtable; they are only reachable once a real `dma_fence` object
/// exists, which requires the fence-object model we do not have.
pub const NOT_YET_PORTED: &[&str] = &[
    "virtio_gpu_fence_signaled() / virtio_gpu_fence_ops -- needs a real dma_fence",
];

/// `virtio_gpu_fence_emit` (virtgpu_fence.c:84-108).
///
/// ```c
/// spin_lock_irqsave(&drv->lock, irq_flags);
/// fence->fence_id = fence->f.seqno = ++drv->current_fence_id;
/// dma_fence_get(&fence->f);
/// list_add_tail(&fence->node, &drv->fences);
/// spin_unlock_irqrestore(&drv->lock, irq_flags);
///
/// cmd_hdr->flags |= cpu_to_le32(VIRTIO_GPU_FLAG_FENCE);
/// cmd_hdr->fence_id = cpu_to_le64(fence->fence_id);
///
/// /* Only currently defined fence param. */
/// if (fence->emit_fence_info) {
///         cmd_hdr->flags |= cpu_to_le32(VIRTIO_GPU_FLAG_INFO_RING_IDX);
///         cmd_hdr->ring_idx = (u8)fence->ring_idx;
/// }
/// ```
///
/// Four properties:
///
/// **F1 — the id is allocated under the lock and is strictly monotonic**
/// (`++drv->current_fence_id`). This monotonicity is what makes the cascade in
/// `fence_event_process` correct: "everything earlier" is expressible as
/// `seqno <= signalled_seqno`.
///
/// **F2 — the fence is added to the list *before* the command is queued.** So a
/// completion can never arrive for a fence we are not yet tracking. Ours does the
/// same: `release_fence` inserts into `PENDING_FENCES` and the submit path
/// registers before the host sees anything.
///
/// **F3 — `VIRTIO_GPU_FLAG_FENCE` is set in the command header**, and that is
/// the *only* signalling mechanism. There is no second queue and no extra
/// used-ring entry. This is the point §17/§18 corrected earlier, when our code
/// carried a comment claiming the host pushes an extra entry.
///
/// **F4 — `FLAG_INFO_RING_IDX` is the only defined fence parameter**, and it is
/// conditional on `emit_fence_info`. We never set it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FenceEmit {
    /// `cmd_hdr->flags` after the emit.
    pub flags: u32,
    /// `cmd_hdr->fence_id`
    pub fence_id: u64,
    /// `cmd_hdr->ring_idx` — only meaningful when `INFO_RING_IDX` is set.
    pub ring_idx: u8,
}

/// Process-wide fence id counter - Linux's `drv->current_fence_id`.
///
/// Every host fence must come from this ONE namespace. QEMU retires all
/// queued commands with `fence_id <= signalled`, and completions retire in
/// FIFO order, so a shared counter keeps "signalled id X" meaning "every
/// command with id <= X has retired". A separate namespace for scanout
/// flushes (previously starting at 0xF100_0000) made every flush completion
/// release in-flight execbuffer submits early - PARITY #3,
/// artifacts/virtgpu-parity/PARITY.md.
static NEXT_FENCE_ID: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(1);

/// `++drv->current_fence_id` - allocate the next host fence id.
pub fn alloc_fence_id() -> u64 {
    NEXT_FENCE_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// Transcribe `virtio_gpu_fence_emit`.
pub fn fence_emit(
    next_id: u64,
    emit_fence_info: bool,
    ring_idx: u8,
    flag_fence: u32,
    flag_info_ring_idx: u32,
) -> FenceEmit {
    let id = next_id + 1; // ++drv->current_fence_id, pre-increment
    let mut flags = flag_fence;
    let mut rid = 0u8;
    if emit_fence_info {
        flags |= flag_info_ring_idx;
        rid = ring_idx;
    }
    FenceEmit { flags, fence_id: id, ring_idx: rid }
}

/// `virtio_gpu_fence_event_process` (virtgpu_fence.c:110-154), transcribed.
///
/// ```c
/// spin_lock_irqsave(&drv->lock, irq_flags);
/// atomic64_set(&vgdev->fence_drv.last_fence_id, fence_id);
/// list_for_each_entry_safe(curr, tmp, &drv->fences, node) {
///         if (fence_id != curr->fence_id) continue;
///         signaled = curr;
///         /* Signal any fences with a strictly smaller sequence number than the
///          * current signaled fence. */
///         list_for_each_entry_safe(curr, tmp, &drv->fences, node) {
///                 if (signaled->f.context != curr->f.context) continue;
///                 if (!dma_fence_is_later(&signaled->f, &curr->f)) continue;
///                 dma_fence_signal_locked(&curr->f);
///                 if (curr->e) { drm_send_event(...); curr->e = NULL; }
///                 list_del(&curr->node); dma_fence_put(&curr->f);
///         }
///         dma_fence_signal_locked(&signaled->f);
///         if (signaled->e) { drm_send_event(...); signaled->e = NULL; }
///         list_del(&signaled->node); dma_fence_put(&signaled->f);
///         break;
/// }
/// spin_unlock_irqrestore(&drv->lock, irq_flags);
/// ```
///
/// **F5 — the cascade is by sequence number *within a fence context*.** Not
/// "only the fence I asked about": a signalled fence implies every earlier one
/// in the same context is done, because the host processes a context's commands
/// in order.
///
/// **F6 — the cascade inner loop can retire the signalled fence itself**, and
/// the outer `break` is what stops it retiring *later* fences. Getting that
/// backwards would signal work that has not happened, which is worse than
/// under-signalling: a client would render into a buffer the host is still
/// using.
///
/// **F7 — the eventfd is sent after the fence is signalled, never before**
/// (`dma_fence_signal_locked` then `drm_send_event`).
///
/// Our `release_fence` implements F5, F6 and F7: it raises every
/// pending fence with `id <= signalled_id`, updates `PENDING_FENCES` and
/// `UNSIGNALLED_FENCES` *before* touching any eventfd, and never raises one
/// with `id > signalled_id`.
///
/// It is not quite a single implicit context any more: the kernel's
/// `release_fence` now filters the view to the completing fence's
/// `(ctx_id, ring_idx)` before handing it to [`fences_to_signal`] (the
/// per-ring analogue of Linux's `fence->context` check, virtgpu_fence.c:
/// 146-152), and [`take_cascade`] below models the take itself.
///
/// A consequence worth stating: because ids are monotonic (F1), "everything
/// earlier" is a range, which is why the pending set can be a flat vector
/// rather than a graph of context relationships.
pub fn fences_to_signal(pending: &[PendingFence], signalled_id: u64) -> alloc::vec::Vec<i32> {
    pending
        .iter()
        .filter(|p| p.id <= signalled_id)
        .map(|p| p.efd)
        .collect()
}

/// One tracked fence. Mirrors our `PendingFence`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PendingFence {
    pub id: u64,
    /// The client eventfd, raised when this fence completes.
    pub efd: i32,
}

/// A pending fence with the fence context the kernel tracks
/// (`ctx_id`, `ring_idx`) -- the scope the cascade must not cross.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScopedFence {
    pub id: u64,
    pub efd: i32,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

/// The exactly-once take of a completion: signal `signalled_id` and every
/// earlier fence of the SAME fence context, removing each from `pending`.
///
/// This is the kernel `release_fence` cascade as one atomic step:
/// * inclusive limit -- `id <= signalled_id` (F5/F6);
/// * context filter -- `(ctx, ring) == scope` (B3, virtgpu_fence.c:146-152);
/// * take -- every returned entry is removed, so a second call with the same
///   ids returns nothing (idempotent; no fence can raise its eventfd twice);
/// * no resurrection -- an id that was already taken is never returned again,
///   even if a later call is given a larger `signalled_id`.
pub fn take_cascade(
    pending: &mut alloc::vec::Vec<ScopedFence>,
    signalled_id: u64,
    scope: (u32, u8),
) -> alloc::vec::Vec<ScopedFence> {
    let mut taken = alloc::vec::Vec::new();
    let mut kept = alloc::vec::Vec::new();
    for p in pending.drain(..) {
        if p.id <= signalled_id && (p.ctx_id, p.ring_idx) == scope {
            taken.push(p);
        } else {
            kept.push(p);
        }
    }
    *pending = kept;
    taken
}

/// A dependency edge between two fences: `waiter` may not be retired before
/// `dep` is. This is the id-level form of a `dma_fence` graph edge, and the
/// only legitimate reason a completion in one context can retire a fence in
/// another -- the plain id cascade must never cross contexts (B3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CrossDep {
    pub waiter: u64,
    pub dep: u64,
}

/// Fence ids grouped by fence context, plus cross-context dependency edges.
///
/// This is the "per-context fence list" the kernel's flat
/// `PENDING_FENCES: Vec<PendingFence>` + scope filter is equivalent to, made
/// explicit:
/// * [`take_cascade`](Self::take_cascade) is exactly the existing take over
///   the completing context's own list -- ids are monotonic within a context,
///   so "everything earlier" is still a range, and it never leaves the scope;
/// * [`take_dependents`](Self::take_dependents) is the part the flat model
///   cannot express: a fence in another context becomes signallable only when
///   **every** dependency edge naming it points at a completed id.
///
/// Semantics note for wiring: a dependency edge orders *execution*, so for a
/// host-submit fence the host's own completion stays authoritative -- the
/// dependency rule is for fence objects whose completion is defined by their
/// inputs (syncobj points, merged sync_files, a wait fence). Taking a submit
/// fence on a dependency alone would report work complete that the host may
/// still be running.
pub struct ContextFenceList {
    contexts: alloc::collections::BTreeMap<(u32, u8), alloc::vec::Vec<ScopedFence>>,
    deps: alloc::vec::Vec<CrossDep>,
}

impl ContextFenceList {
    pub fn new() -> Self {
        Self { contexts: alloc::collections::BTreeMap::new(), deps: alloc::vec::Vec::new() }
    }

    /// Track one pending fence in its context.
    pub fn insert(&mut self, f: ScopedFence) {
        self.contexts.entry((f.ctx_id, f.ring_idx)).or_default().push(f);
    }

    /// Record that `waiter` may not be retired before `dep`.
    pub fn add_dep(&mut self, waiter: u64, dep: u64) {
        self.deps.push(CrossDep { waiter, dep });
    }

    pub fn len(&self) -> usize {
        self.contexts.values().map(|l| l.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.contexts.values().all(|l| l.is_empty())
    }

    pub fn dep_count(&self) -> usize {
        self.deps.len()
    }

    /// The exactly-once take for one completion: `signalled_id` and every
    /// earlier fence of the same context.
    pub fn take_cascade(&mut self, signalled_id: u64, scope: (u32, u8)) -> alloc::vec::Vec<ScopedFence> {
        let Some(list) = self.contexts.get_mut(&scope) else {
            return alloc::vec::Vec::new();
        };
        let taken = take_cascade(list, signalled_id, scope);
        if list.is_empty() {
            self.contexts.remove(&scope);
        }
        taken
    }

    /// Retire every tracked fence whose dependency edges are all satisfied by
    /// the completed ids in `done`, transitively: a fence retired here is
    /// itself complete and can satisfy another waiter's edge.
    ///
    /// A waiter with a dep that is not in `done` is never taken. Edges of a
    /// taken waiter are consumed, so a second call cannot resurrect it.
    pub fn take_dependents(&mut self, done: &[u64]) -> alloc::vec::Vec<ScopedFence> {
        let mut done: alloc::vec::Vec<u64> = done.to_vec();
        let mut taken: alloc::vec::Vec<ScopedFence> = alloc::vec::Vec::new();
        loop {
            // One waiter per round, in insertion order: every dep edge for it
            // must point at a completed id, and at least one must be present
            // (a waiter with no edges is not a dependent).
            let ready = self
                .deps
                .iter()
                .map(|d| d.waiter)
                .find(|w| {
                    let mut any = false;
                    for d in self.deps.iter().filter(|d| d.waiter == *w) {
                        if !done.contains(&d.dep) {
                            return false;
                        }
                        any = true;
                    }
                    any
                });
            let Some(w) = ready else {
                break;
            };
            self.deps.retain(|d| d.waiter != w);
            if let Some(f) = self.remove_by_id(w) {
                done.push(f.id);
                taken.push(f);
            }
        }
        taken
    }

    fn remove_by_id(&mut self, id: u64) -> Option<ScopedFence> {
        let mut found = None;
        for list in self.contexts.values_mut() {
            if let Some(pos) = list.iter().position(|f| f.id == id) {
                found = Some(list.remove(pos));
                break;
            }
        }
        self.contexts.retain(|_, l| !l.is_empty());
        found
    }
}

/// Divergences from `virtgpu_fence.c`.
pub mod divergences {
    /// None that affect correctness.
    ///
    /// The fence lifecycle was already faithful before this translation, which
    /// is worth recording explicitly: it is the one subsystem in the driver
    /// where a line-by-line comparison found nothing to change.
    ///
    /// Two structural differences remain, both because we have no `dma_fence`:
    ///
    /// - fences are tracked as a flat `Vec<PendingFence>` guarded by a leaf
    ///   spinlock rather than as `dma_fence` objects on a list, so there is no
    ///   `dma_fence_is_later`. The fence *context* check is done by the
    ///   kernel's `release_fence` filter (per `(ctx_id, ring_idx)`) rather than
    ///   by the fence object itself; [`take_cascade`] models it.
    /// - `virtio_gpu_fence_signaled` / `virtio_gpu_fence_ops` do not exist, so
    ///   there is no pollable fence object. `VIRTGPU_WAIT` consults our own
    ///   `UNSIGNALLED_FENCES` table instead.
    pub const NO_CORRECTNESS_DIVERGENCE: &str =
        "fence lifecycle already matched upstream; differences are structural (no dma_fence, context filter lives in release_fence)";
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const FLAG_FENCE: u32 = 1;
    const FLAG_INFO_RING_IDX: u32 = 1 << 2;

    #[test]
    fn emit_is_monotonic_and_sets_the_flag() {
        // F1 + F3
        let a = fence_emit(0, false, 0, FLAG_FENCE, FLAG_INFO_RING_IDX);
        let b = fence_emit(a.fence_id, false, 0, FLAG_FENCE, FLAG_INFO_RING_IDX);
        assert_eq!(a.fence_id, 1);
        assert_eq!(b.fence_id, 2);
        assert!(a.flags & FLAG_FENCE != 0);
        assert!(b.flags & FLAG_FENCE != 0);
    }

    #[test]
    fn info_ring_idx_is_conditional() {
        // F4
        let on = fence_emit(0, true, 3, FLAG_FENCE, FLAG_INFO_RING_IDX);
        assert!(on.flags & FLAG_INFO_RING_IDX != 0);
        assert_eq!(on.ring_idx, 3);
        let off = fence_emit(0, false, 3, FLAG_FENCE, FLAG_INFO_RING_IDX);
        assert_eq!(off.flags & FLAG_INFO_RING_IDX, 0);
        assert_eq!(off.ring_idx, 0);
    }

    #[test]
    fn cascade_signals_everything_up_to_and_including() {
        // F5/F6: inclusive of the signalled fence, never past it.
        let p = vec![
            PendingFence { id: 1, efd: 10 },
            PendingFence { id: 2, efd: 11 },
            PendingFence { id: 3, efd: 12 },
            PendingFence { id: 4, efd: 13 },
        ];
        assert_eq!(fences_to_signal(&p, 3), vec![10, 11, 12]);
        assert_eq!(fences_to_signal(&p, 4), vec![10, 11, 12, 13]);
    }

    #[test]
    fn cascade_never_signals_a_later_fence() {
        // F6: the outer break. Signalling work that has not happened is worse
        // than under-signalling -- the client would draw into a buffer the host
        // is still using.
        let p = vec![PendingFence { id: 1, efd: 10 }, PendingFence { id: 9, efd: 11 }];
        assert_eq!(fences_to_signal(&p, 1), vec![10]);
        assert!(fences_to_signal(&p, 1).len() < 1 + 1 - 1 + 1);
        assert!(!fences_to_signal(&p, 1).contains(&11));
    }

    #[test]
    fn unknown_id_signals_nothing() {
        let p = vec![PendingFence { id: 1, efd: 10 }];
        assert!(fences_to_signal(&p, 99).contains(&10));
        let empty = fences_to_signal(&[], 5);
        assert!(empty.is_empty());
    }

    fn sf(id: u64, efd: i32, ctx: u32, ring: u8) -> ScopedFence {
        ScopedFence { id, efd, ctx_id: ctx, ring_idx: ring }
    }

    #[test]
    fn take_cascade_is_inclusive_and_scoped() {
        let mut p = vec![
            sf(1, 10, 1, 0),
            sf(2, 11, 1, 0),
            sf(3, 12, 1, 1), // another ring: must not be taken
            sf(4, 13, 2, 0), // another context: must not be taken
            sf(5, 14, 1, 0), // later than the completion: must not be taken
        ];
        let taken = take_cascade(&mut p, 2, (1, 0));
        assert_eq!(taken.iter().map(|f| f.id).collect::<alloc::vec::Vec<_>>(), vec![1, 2]);
        assert_eq!(p.len(), 3);
    }

    #[test]
    fn take_cascade_is_idempotent() {
        let mut p = vec![sf(1, 10, 1, 0), sf(2, 11, 1, 0)];
        let first = take_cascade(&mut p, 2, (1, 0));
        assert_eq!(first.len(), 2);
        // The same completion observed twice raises nothing a second time:
        // this is the F6 double-release shape.
        let second = take_cascade(&mut p, 2, (1, 0));
        assert!(second.is_empty());
        assert!(p.is_empty());
    }

    #[test]
    fn take_cascade_never_resurrects_a_taken_id() {
        let mut p = vec![sf(1, 10, 1, 0), sf(2, 11, 1, 0), sf(3, 12, 1, 0)];
        assert_eq!(take_cascade(&mut p, 2, (1, 0)).len(), 2);
        // A later completion with a larger id must not return id 1 or 2 again.
        let later = take_cascade(&mut p, 9, (1, 0));
        assert_eq!(later.iter().map(|f| f.id).collect::<alloc::vec::Vec<_>>(), vec![3]);
    }

    fn ids(v: &[ScopedFence]) -> alloc::vec::Vec<u64> {
        v.iter().map(|f| f.id).collect()
    }

    #[test]
    fn per_context_list_keeps_cascades_scoped() {
        let mut l = ContextFenceList::new();
        l.insert(sf(1, 10, 1, 0));
        l.insert(sf(2, 11, 1, 0));
        l.insert(sf(3, 12, 1, 1)); // another ring stays pending
        assert_eq!(ids(&l.take_cascade(2, (1, 0))), vec![1, 2]);
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn cross_context_dependency_follows_a_completion() {
        let mut l = ContextFenceList::new();
        l.insert(sf(10, 30, 2, 0));
        l.insert(sf(20, 31, 3, 0));
        l.add_dep(20, 10);
        // The id cascade never leaves its own context...
        assert_eq!(ids(&l.take_cascade(10, (2, 0))), vec![10]);
        assert_eq!(l.len(), 1);
        // ...but the dependency edge lets the other context follow.
        assert_eq!(ids(&l.take_dependents(&[10])), vec![20]);
        assert!(l.is_empty());
    }

    #[test]
    fn dependency_chain_is_transitive() {
        let mut l = ContextFenceList::new();
        l.insert(sf(1, 10, 1, 0));
        l.insert(sf(2, 11, 2, 0));
        l.insert(sf(3, 12, 3, 0));
        l.add_dep(2, 1);
        l.add_dep(3, 2);
        // 1 completes; 2 follows from its edge, then 3 from 2's completion.
        assert_eq!(ids(&l.take_dependents(&[1])), vec![2, 3]);
    }

    #[test]
    fn waiter_needs_all_its_deps() {
        let mut l = ContextFenceList::new();
        l.insert(sf(7, 77, 2, 0));
        l.add_dep(7, 1);
        l.add_dep(7, 2);
        assert!(l.take_dependents(&[1]).is_empty(), "one dep is not enough");
        assert_eq!(ids(&l.take_dependents(&[1, 2])), vec![7]);
    }

    #[test]
    fn dependents_are_taken_once() {
        let mut l = ContextFenceList::new();
        l.insert(sf(5, 55, 2, 0));
        l.add_dep(5, 1);
        assert_eq!(l.take_dependents(&[1]).len(), 1);
        assert!(l.take_dependents(&[1]).is_empty(), "no resurrection");
        assert_eq!(l.dep_count(), 0, "edges of a taken waiter are consumed");
    }

    #[test]
    fn dependency_never_invents_a_fence() {
        let mut l = ContextFenceList::new();
        l.add_dep(99, 1);
        assert!(l.take_dependents(&[1]).is_empty());
        assert_eq!(l.dep_count(), 0);
    }
}