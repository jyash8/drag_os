//! Kernel-side definitions for the NAPI receive-poll surface of
//! `include/linux/netdevice.h`: `netif_napi_add`/`netif_napi_del`,
//! `napi_enable`/`napi_disable`, `napi_schedule`/`napi_schedule_prep`,
//! `napi_reschedule`, `napi_complete`/`napi_complete_done`.
//!
//! # Execution model (what is real, what diverges from Linux)
//!
//! Linux runs NAPI poll from the NET_RX softirq on the CPU that took the
//! interrupt. DragOS has no softirq, so the poll is deferred onto a
//! dedicated kernel worker (`workqueue.rs`, the kernel-private NAPI poll
//! queue) via a `work_struct` embedded in `struct napi_struct` (appended
//! after the public fields; drivers treat it as opaque). One queued work
//! item = one poll call with the NAPI weight as budget. That is a real
//! deferred poll, not a synchronous call from IRQ context, and it keeps
//! the driver's poll in process context exactly as Linux's softirq does.
//! The poll queue is deliberately separate from `system_wq`: a driver work
//! item (the e1000 reset task) may wait in `napi_disable` for a poll, and
//! on one single-threaded worker that wait could deadlock against a queued
//! poll.
//!
//! Documented divergences from Linux (all conservative):
//!
//! - Single global worker instead of per-CPU softnet; no RPS/RFS, no
//!   GRO, no busy-poll, no IRQ mitigation/adaptive polling, no
//!   per-NAPI threaded mode. A driver calling those entry points fails
//!   to link (they are not declared in the header).
//! - No per-poll time slice across many NAPI instances: the work ring is
//!   FIFO, which is a fair-enough approximation of the softirq budget.
//! - `napi_schedule` from hardirq context is safe only after the worker
//!   exists; `netif_napi_add` calls `workqueue::ensure_napi_started()` in
//!   probe context so the first schedule never lazily spawns a thread from
//!   IRQ context (documented in `workqueue.rs` as the spawn contract).
//! - `napi_disable` waits for a scheduled poll to drain by sleeping
//!   one-tick slices when it can (Linux uses `msleep(1)`); with
//!   interrupts masked it spins. It must never be called from a NAPI
//!   poll callback (single worker thread: waiting there starves the
//!   poll it waits for).
//!
//! # State word (kernel-owned, per the header)
//!
//! Drivers must not touch `state`. Bits (private to this file):
//! `SCHED` (a poll is queued/running), `DISABLE` (napi_disable in
//! progress), `MISSED` (a schedule arrived while SCHED was set; completion
//! must re-schedule instead of losing the wake). `MISSED` is set
//! optimistically whenever a redundant schedule races the poll's
//! completion window; the cost is at most one extra poll, the alternative
//! is a lost RX wake.

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU32, Ordering};

use super::netdevice::{MAX_SKB_FRAGS, NetDevice, Skb};
use super::workqueue::{WorkStruct, ensure_napi_started, queue_napi_work};

/// `int (*poll)(struct napi_struct *, int budget)` (netdevice.h).
pub type NapiPollFn = extern "C" fn(*mut NapiStruct, c_int) -> c_int;

/// Mirror of `struct napi_struct` (netdevice.h). The first four fields are
/// the driver-visible surface; `work` is the kernel-owned deferral item and
/// `skb` the kernel-owned frag-chain buffer (`napi_get_frags`), both opaque
/// to drivers.
#[repr(C)]
pub struct NapiStruct {
    pub dev: *mut NetDevice,
    pub poll: Option<NapiPollFn>,
    pub weight: u32,
    pub state: u32,
    pub work: WorkStruct,
    pub skb: *mut Skb,
}

const _: () = {
    assert!(core::mem::size_of::<NapiStruct>() == 48);
    assert!(core::mem::align_of::<NapiStruct>() == 8);
    assert!(core::mem::offset_of!(NapiStruct, dev) == 0);
    assert!(core::mem::offset_of!(NapiStruct, poll) == 8);
    assert!(core::mem::offset_of!(NapiStruct, weight) == 16);
    assert!(core::mem::offset_of!(NapiStruct, state) == 20);
    assert!(core::mem::offset_of!(NapiStruct, work) == 24);
    assert!(core::mem::offset_of!(NapiStruct, skb) == 40);
    assert!(core::mem::size_of::<WorkStruct>() == 16);
};

/// A poll is queued or running.
const NAPI_STATE_SCHED: u32 = 1 << 0;
/// `napi_disable` is in progress: no new polls.
const NAPI_STATE_DISABLE: u32 = 1 << 1;
/// A schedule raced the completion window; re-schedule on completion.
const NAPI_STATE_MISSED: u32 = 1 << 2;

fn require_napi(napi: *mut NapiStruct, who: &str) {
    if napi.is_null() {
        panic!("linuxkpi: NULL napi_struct passed to {who}");
    }
}

/// Atomic view of a live NAPI's state word. SAFETY (helper contract):
/// `napi` addresses a live `struct napi_struct` (layout asserted above);
/// `AtomicU32` matches the `u32` field, and only this module writes it.
fn state_atomic(napi: *mut NapiStruct) -> &'static AtomicU32 {
    // SAFETY: per the helper contract above; `addr_of_mut!` derives the
    // field pointer without creating a mid-level reference.
    unsafe { &*core::ptr::addr_of_mut!((*napi).state).cast::<AtomicU32>() }
}

/// The embedded work item of `napi` (opaque kernel storage).
fn work_of(napi: *mut NapiStruct) -> *mut WorkStruct {
    // SAFETY: `napi` is live per the caller contract; deriving the field
    // address does not create a reference to the whole struct.
    unsafe { core::ptr::addr_of_mut!((*napi).work) }
}

/// Mark SCHED if possible. Returns true iff this call newly scheduled.
/// A redundant schedule marks MISSED so the running poll re-schedules.
fn schedule_prep_state(state: &AtomicU32) -> bool {
    let mut current = state.load(Ordering::Acquire);
    loop {
        if current & NAPI_STATE_DISABLE != 0 {
            return false;
        }
        if current & NAPI_STATE_SCHED != 0 {
            if current & NAPI_STATE_MISSED != 0 {
                return false;
            }
            match state.compare_exchange_weak(
                current,
                current | NAPI_STATE_MISSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return false,
                Err(actual) => {
                    current = actual;
                    continue;
                }
            }
        }
        match state.compare_exchange_weak(
            current,
            current | NAPI_STATE_SCHED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Queue the embedded work item for one poll. Caller has set SCHED.
/// `queue_napi_work` targets the dedicated NAPI poll queue; the worker
/// was pre-spawned by `netif_napi_add` in probe context (module docs).
fn enqueue_poll(napi: *mut NapiStruct) {
    // `queue_napi_work` requires the work's pending word to be
    // initialised (netif_napi_add does it).
    queue_napi_work(work_of(napi));
}

/// The poll trampoline installed as the work item's handler by
/// `netif_napi_add`. Runs on the system_wq worker in process context.
extern "C" fn napi_poll_work(work: *mut WorkStruct) {
    // Recover the containing NapiStruct from the embedded work field.
    let napi = (work as usize - core::mem::offset_of!(NapiStruct, work)) as *mut NapiStruct;
    // SAFETY: `work` was queued from a live NapiStruct's embedded field
    // (the only caller of `enqueue_poll`), and the driver must keep the
    // napi object alive until `netif_napi_del` per the header contract.
    let (poll, weight) = unsafe {
        (
            core::ptr::addr_of!((*napi).poll).read(),
            core::ptr::addr_of!((*napi).weight).read(),
        )
    };
    let Some(poll) = poll else {
        panic!("linuxkpi: NAPI poll ran for {napi:p} with NULL poll callback");
    };
    let budget = weight.max(1) as c_int;
    let done = poll(napi, budget);
    let state = state_atomic(napi);
    if done < budget {
        // Drivers are required to call napi_complete_done() themselves when
        // the budget is not exhausted; if they forgot, complete here so the
        // SCHED bit cannot leak forever (documented convenience).
        let _ = complete_done_impl(napi, state);
    } else if state.load(Ordering::Acquire) & NAPI_STATE_DISABLE != 0 {
        // napi_disable is waiting: stop repolling and let it drain.
        let _ = complete_done_impl(napi, state);
    } else if state.load(Ordering::Acquire) & NAPI_STATE_SCHED != 0 {
        // Budget exhausted and still scheduled: repoll (Linux's repoll).
        enqueue_poll(napi);
    }
}

/// Clear SCHED; if MISSED raced in, clear it and re-schedule. Returns
/// true when the poll is fully done, false when a re-poll was queued.
fn complete_done_impl(napi: *mut NapiStruct, state: &AtomicU32) -> bool {
    loop {
        let current = state.load(Ordering::Acquire);
        if current & NAPI_STATE_SCHED == 0 {
            return false;
        }
        let cleared = current & !NAPI_STATE_SCHED;
        match state.compare_exchange_weak(current, cleared, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                if cleared & NAPI_STATE_MISSED != 0 {
                    state.fetch_and(!NAPI_STATE_MISSED, Ordering::AcqRel);
                    if schedule_prep_state(state) {
                        enqueue_poll(napi);
                    }
                    return false;
                }
                return true;
            }
            Err(_) => continue,
        }
    }
}

/// `void netif_napi_add(struct net_device *dev, struct napi_struct *napi,
/// int (*poll)(struct napi_struct *, int), int weight)` (netdevice.h) —
/// initialise `napi` and pre-spawn the poll worker. Panics on NULL
/// `dev`/`napi`, NULL `poll`, non-positive `weight`, or a napi that is
/// still scheduled (netif_napi_del/disable not called).
///
/// # Safety (caller contract, per the header)
/// `napi` must be exclusively owned, not concurrently scheduled, and
/// outlive its registration; `dev` must outlive `napi`.
#[unsafe(no_mangle)]
pub extern "C" fn netif_napi_add(
    dev: *mut NetDevice,
    napi: *mut NapiStruct,
    poll: Option<NapiPollFn>,
    weight: c_int,
) {
    if dev.is_null() {
        panic!("linuxkpi: netif_napi_add with NULL net_device");
    }
    if napi.is_null() {
        panic!("linuxkpi: netif_napi_add with NULL napi_struct");
    }
    if poll.is_none() {
        panic!("linuxkpi: netif_napi_add at {napi:p} with NULL poll callback");
    }
    if weight <= 0 {
        panic!("linuxkpi: netif_napi_add at {napi:p} with weight={weight} (must be > 0)");
    }
    let state = state_atomic(napi);
    if state.load(Ordering::Acquire) & NAPI_STATE_SCHED != 0 {
        panic!(
            "linuxkpi: netif_napi_add at {napi:p} while still scheduled \
             (napi_disable/netif_napi_del first?)"
        );
    }
    // The embedded work item must be idle too: a poll running past a
    // driver-cleared SCHED bit would be corrupted by the field writes below.
    // SAFETY: caller owns `napi` exclusively per the contract; the pending
    // word is a plain u32 read at its asserted offset (workqueue.rs owns the
    // state machine, this is a read-only sanity check before reinit).
    let pending = unsafe { core::ptr::addr_of!((*napi).work.pending).read() };
    if pending != 0 {
        panic!(
            "linuxkpi: netif_napi_add at {napi:p} while its work item is still \
             pending={pending:#x} (poll running or queued; napi_disable/netif_napi_del first?)"
        );
    }
    // SAFETY: exclusive ownership per the caller contract; each field is
    // written once through its address. `work.pending` is the kernel-owned
    // word and starts idle; the trampoline is the only handler.
    unsafe {
        core::ptr::addr_of_mut!((*napi).dev).write(dev);
        core::ptr::addr_of_mut!((*napi).poll).write(poll);
        core::ptr::addr_of_mut!((*napi).weight).write(weight as u32);
        core::ptr::addr_of_mut!((*napi).state).write(0);
        core::ptr::addr_of_mut!((*napi).work.func).write(Some(napi_poll_work));
        core::ptr::addr_of_mut!((*napi).work.pending).write(0);
        core::ptr::addr_of_mut!((*napi).skb).write(core::ptr::null_mut());
    }
    // Probe-context pre-spawn: a later napi_schedule may run in hardirq
    // context, where lazily spawning the worker (kernel stacks,
    // FRAME_ALLOCATOR, SCHEDULER) would be illegal (workqueue.rs docs).
    ensure_napi_started();
}

/// `void netif_napi_del(struct napi_struct *napi)` (netdevice.h) —
/// quiesce the embedded work item and clear the registration. Panics if a
/// poll is still scheduled (call `napi_disable` first, as in Linux).
///
/// # Safety (caller contract, per the header)
/// `napi` must be registered and not concurrently scheduled; sleepable
/// context (this may park while flushing).
#[unsafe(no_mangle)]
pub extern "C" fn netif_napi_del(napi: *mut NapiStruct) {
    require_napi(napi, "netif_napi_del");
    let state = state_atomic(napi);
    if state.load(Ordering::Acquire) & NAPI_STATE_SCHED != 0 {
        panic!(
            "linuxkpi: netif_napi_del at {napi:p} while still scheduled \
             (napi_disable first, as Linux requires)"
        );
    }
    // Flush any handler still running from a previous schedule; the
    // SCHED check above excludes a queued-but-not-running item, and
    // flush_work parks until the running one exits (its own loud guards
    // cover atomic context / self-flush).
    super::workqueue::flush_work(work_of(napi));
    // A frag-chain skb left behind by a driver that skipped
    // napi_free_frags would leak its buffer; free it here (the field is
    // kernel-owned, and the driver is done with napi at this point).
    // SAFETY: caller owns `napi` exclusively per the contract.
    let skb = unsafe { core::ptr::addr_of!((*napi).skb).read() };
    if !skb.is_null() {
        super::netdevice::kfree_skb(skb);
        // SAFETY: as above; clear so a later napi_add starts clean.
        unsafe { core::ptr::addr_of_mut!((*napi).skb).write(core::ptr::null_mut()) };
    }
    // SAFETY: as in netif_napi_add; clears the registration fields.
    unsafe {
        core::ptr::addr_of_mut!((*napi).dev).write(core::ptr::null_mut());
        core::ptr::addr_of_mut!((*napi).poll).write(None);
        core::ptr::addr_of_mut!((*napi).weight).write(0);
    }
}

/// `void napi_enable(struct napi_struct *napi)` (netdevice.h) — clear the
/// disable state. A stale scheduled bit is reported (the driver is
/// expected to have drained it in napi_disable) but does not abort.
///
/// # Safety (caller contract, per the header)
/// `napi` must be registered and not concurrently used.
#[unsafe(no_mangle)]
pub extern "C" fn napi_enable(napi: *mut NapiStruct) {
    require_napi(napi, "napi_enable");
    let state = state_atomic(napi);
    if state.load(Ordering::Acquire) & NAPI_STATE_SCHED != 0 {
        crate::dprintln!(
            "[kpi] WARNING: napi_enable at {napi:p} with a poll still scheduled; \
             napi_disable was not completed?"
        );
    }
    state.fetch_and(!NAPI_STATE_DISABLE, Ordering::AcqRel);
}

/// `void napi_disable(struct napi_struct *napi)` (netdevice.h) — stop new
/// polls and wait for a scheduled one to finish. Sleeps one-tick slices
/// when possible (Linux `msleep(1)`), spins with interrupts masked.
///
/// # Safety (caller contract, per the header)
/// `napi` must be registered; must NOT be called from a NAPI poll
/// callback (the poll worker is a single thread, so waiting there would
/// starve the poll it waits for — detected, loud panic instead of a
/// hang); sleepable context preferred (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn napi_disable(napi: *mut NapiStruct) {
    require_napi(napi, "napi_disable");
    if crate::interrupts::interrupts_enabled() && super::workqueue::on_napi_worker() {
        // The poll this would wait for runs on this very thread: parking
        // here starves it forever. Loud beats a silent hang.
        panic!(
            "linuxkpi: napi_disable at {napi:p} called from the NAPI poll worker \
             (would deadlock waiting on itself)"
        );
    }
    let state = state_atomic(napi);
    state.fetch_or(NAPI_STATE_DISABLE, Ordering::AcqRel);
    while state.load(Ordering::Acquire) & NAPI_STATE_SCHED != 0 {
        if crate::interrupts::interrupts_enabled() && crate::tasks::current_thread().is_some() {
            let deadline = (crate::time::TICKS.load(Ordering::Relaxed) as u64).saturating_add(1);
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
        } else {
            core::hint::spin_loop();
        }
    }
}

/// `void napi_schedule_prep` companion: `void __napi_schedule(struct
/// napi_struct *napi)` (netdevice.h) — queue the poll after a successful
/// `napi_schedule_prep`. Does nothing when SCHED is not set (the caller
/// did not win prep); the work item's own pending state deduplicates a
/// redundant queue.
///
/// # Safety (caller contract, per the header)
/// `napi` must be registered and remain alive until netif_napi_del, and
/// the caller must have obtained SCHED via `napi_schedule_prep`.
#[unsafe(no_mangle)]
pub extern "C" fn __napi_schedule(napi: *mut NapiStruct) {
    require_napi(napi, "__napi_schedule");
    if state_atomic(napi).load(Ordering::Acquire) & NAPI_STATE_SCHED != 0 {
        enqueue_poll(napi);
    }
}

/// `void __napi_schedule_irqoff(struct napi_struct *napi)`
/// (netdevice.h) — the hardirq variant of `__napi_schedule`. In this
/// KPI both are identical: the deferral is `queue_napi_work`, which is
/// IRQ-safe once the worker exists (netif_napi_add pre-spawns it), and
/// no softirq-raise is involved.
///
/// # Safety (caller contract)
/// As `__napi_schedule`.
#[unsafe(no_mangle)]
pub extern "C" fn __napi_schedule_irqoff(napi: *mut NapiStruct) {
    __napi_schedule(napi)
}

/// `void napi_schedule(struct napi_struct *napi)` (netdevice.h) — queue
/// one poll if not already scheduled/disabled. Callable from hardirq
/// context once the driver is up (module docs).
///
/// # Safety (caller contract, per the header)
/// `napi` must be registered and remain alive until netif_napi_del.
#[unsafe(no_mangle)]
pub extern "C" fn napi_schedule(napi: *mut NapiStruct) {
    require_napi(napi, "napi_schedule");
    if schedule_prep_state(state_atomic(napi)) {
        enqueue_poll(napi);
    }
}

/// `bool napi_schedule_prep(struct napi_struct *napi)` (netdevice.h) —
/// mark scheduled without queueing. Returns true iff the caller should
/// then call `__napi_schedule` (or `__napi_schedule_irqoff`); callers
/// that do not need the two-step form use `napi_schedule`, which does
/// both internally.
///
/// # Safety (caller contract)
/// As `napi_schedule`.
#[unsafe(no_mangle)]
pub extern "C" fn napi_schedule_prep(napi: *mut NapiStruct) -> bool {
    require_napi(napi, "napi_schedule_prep");
    schedule_prep_state(state_atomic(napi))
}

/// `bool napi_reschedule(struct napi_struct *napi)` (netdevice.h) — try
/// to schedule again; returns true iff newly scheduled.
///
/// # Safety (caller contract)
/// As `napi_schedule`.
#[unsafe(no_mangle)]
pub extern "C" fn napi_reschedule(napi: *mut NapiStruct) -> bool {
    require_napi(napi, "napi_reschedule");
    if schedule_prep_state(state_atomic(napi)) {
        enqueue_poll(napi);
        true
    } else {
        false
    }
}

/// `bool napi_complete_done(struct napi_struct *napi, int work_done)`
/// (netdevice.h) — finish this poll. Returns true when fully done, false
/// when a racing schedule forced another poll (already queued).
///
/// # Safety (caller contract, per the header)
/// Called from the poll callback (or the trampoline) for a scheduled napi.
#[unsafe(no_mangle)]
pub extern "C" fn napi_complete_done(napi: *mut NapiStruct, _work_done: c_int) -> bool {
    require_napi(napi, "napi_complete_done");
    complete_done_impl(napi, state_atomic(napi))
}

/// `void napi_complete(struct napi_struct *napi)` (netdevice.h) —
/// `napi_complete_done(napi, 0)`.
///
/// # Safety (caller contract)
/// As `napi_complete_done`.
#[unsafe(no_mangle)]
pub extern "C" fn napi_complete(napi: *mut NapiStruct) {
    require_napi(napi, "napi_complete");
    complete_done_impl(napi, state_atomic(napi));
}

// ---------------------------------------------------------------------------
// NAPI skb helpers (the netdevice.h/skbuff.h names the C drivers link).
//
// The KPI has no per-NAPI frag cache and no softnet GRO; these wrappers
// preserve the *ownership* contracts (who frees what) over the skb
// implementation in netdevice.rs, and document where Linux's data path is
// not reproduced. They are reachable only from a driver's RX path, which the
// current bring-up does not exercise.
// ---------------------------------------------------------------------------

/// `NET_SKB_PAD` (skbuff.h): headroom reserved before the payload on RX.
/// Must match the e1000 adapter header's value (64, one cache line).
const NET_SKB_PAD: u32 = 64;

/// `NET_IP_ALIGN` (skbuff.h): extra headroom so the IP header is aligned.
/// Linux v6.12's `napi_alloc_skb` reserves `NET_SKB_PAD + NET_IP_ALIGN`.
const NET_IP_ALIGN: u32 = 2;

/// `GRO_NORMAL` / `GRO_DROP` from `enum gro_result` (netdevice.h).
const GRO_NORMAL: c_int = 3;
const GRO_DROP: c_int = 4;

/// `ETH_HLEN` (if_ether.h): Ethernet header length.
const ETH_HLEN: u32 = 14;

/// `skb_reserve` (skbuff.h inline, reproduced: Rust cannot call C inlines):
/// move `data` forward by `len` when the window still fits. Fails closed
/// (no change) when it would leave the allocation, like the header.
fn skb_reserve(skb: *mut Skb, len: u32) {
    if skb.is_null() {
        return;
    }
    // SAFETY: live skb per the caller contract; head <= data and
    // head + cap bound the data area (skbuff.h invariant).
    unsafe {
        let (data, head, skb_len, cap) = (
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).head).read(),
            core::ptr::addr_of!((*skb).len).read(),
            core::ptr::addr_of!((*skb).cap).read(),
        );
        if data.is_null() || head.is_null() || data < head {
            return;
        }
        let used = (data as usize - head as usize) + skb_len as usize;
        if used + len as usize > cap as usize {
            return;
        }
        core::ptr::addr_of_mut!((*skb).data).write(data.add(len as usize));
    }
}

/// `struct sk_buff *napi_alloc_skb(struct napi_struct *napi,
/// unsigned int length)` (netdevice.h) - allocate an RX skb with
/// `NET_SKB_PAD + NET_IP_ALIGN` headroom reserved and `skb->dev` set to the
/// NAPI's device (Linux v6.12's `__napi_alloc_skb`). There is no per-NAPI
/// frag cache here, so this is a plain `alloc_skb(length + pad)` + reserve.
///
/// # Safety (caller contract)
/// `napi` must be NULL or a live registered napi; the returned skb (when
/// non-NULL) is owned by the caller until freed exactly once.
#[unsafe(no_mangle)]
pub extern "C" fn napi_alloc_skb(napi: *mut NapiStruct, length: u32) -> *mut Skb {
    let pad = NET_SKB_PAD + NET_IP_ALIGN;
    let Some(requested) = length.checked_add(pad) else {
        return core::ptr::null_mut();
    };
    let skb = super::netdevice::alloc_skb(requested, 0);
    if !skb.is_null() {
        skb_reserve(skb, pad);
        if !napi.is_null() {
            // SAFETY: live napi and skb per the contracts; Linux sets the
            // receiving device on the skb here, scalar field writes only.
            unsafe {
                core::ptr::addr_of_mut!((*skb).dev).write(core::ptr::addr_of!((*napi).dev).read());
            }
        }
    }
    skb
}

/// `struct sk_buff *napi_build_skb(void *data, unsigned int frag_size)`
/// (netdevice.h) - build an skb around a frag buffer of `frag_size`
/// bytes, taking ownership of it (Linux `__napi_build_skb` +
/// `head_frag`). The frag becomes `skb->head` and its tail carries the
/// shared-info trailer; the skb is freed with `kfree_skb`, which releases
/// the frag through `skb_free_frag` exactly once (see
/// `netdevice::build_skb_impl`).
///
/// # Safety (caller contract)
/// `data` must be a `netdev_alloc_frag` buffer of at least `frag_size`
/// bytes that the caller transfers to the skb, or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn napi_build_skb(data: *mut core::ffi::c_void, frag_size: u32) -> *mut Skb {
    super::netdevice::build_skb_impl(data, frag_size)
}

/// `void napi_consume_skb(struct sk_buff *skb, int budget)`
/// (netdevice.h) - free a completed NAPI skb. No per-NAPI cache exists,
/// so this is `consume_skb`; `budget` is accepted and ignored.
///
/// # Safety (caller contract)
/// `skb` must be NULL or a live alloc_skb-family skb owned by the caller.
#[unsafe(no_mangle)]
pub extern "C" fn napi_consume_skb(skb: *mut Skb, budget: c_int) {
    let _ = budget;
    super::netdevice::consume_skb(skb);
}

/// `struct sk_buff *napi_get_frags(struct napi_struct *napi)`
/// (netdevice.h) - the frag-chain skb of this NAPI, allocated on first
/// use and owned by the napi until `napi_free_frags`/`netif_napi_del`.
/// The `skb` field appended to `struct napi_struct` is the kernel-owned
/// storage.
///
/// # Safety (caller contract)
/// `napi` must be a live registered napi.
#[unsafe(no_mangle)]
pub extern "C" fn napi_get_frags(napi: *mut NapiStruct) -> *mut Skb {
    require_napi(napi, "napi_get_frags");
    // SAFETY: live napi per the contract; scalar field.
    let current = unsafe { core::ptr::addr_of!((*napi).skb).read() };
    if !current.is_null() {
        return current;
    }
    // A small data area keeps the shared-info trailer (where skb_fill_page_desc
    // writes) clear of the data pointer, which would coincide at cap == 0.
    let skb = super::netdevice::alloc_skb(256, 0);
    if !skb.is_null() {
        // SAFETY: as above; only this module writes the field.
        unsafe { core::ptr::addr_of_mut!((*napi).skb).write(skb) };
    }
    skb
}

/// `void napi_free_frags(struct napi_struct *napi)` (netdevice.h) -
/// release the frag-chain skb returned by `napi_get_frags`.
///
/// # Safety (caller contract)
/// `napi` must be a live registered napi not currently using the skb.
#[unsafe(no_mangle)]
pub extern "C" fn napi_free_frags(napi: *mut NapiStruct) {
    require_napi(napi, "napi_free_frags");
    // SAFETY: live napi per the contract; scalar field.
    let skb = unsafe { core::ptr::addr_of!((*napi).skb).read() };
    if !skb.is_null() {
        // SAFETY: the field is kernel-owned and this is the documented
        // release point; clear before freeing so a handler cannot see it.
        unsafe { core::ptr::addr_of_mut!((*napi).skb).write(core::ptr::null_mut()) };
        super::netdevice::kfree_skb(skb);
    }
}

/// `int napi_gro_receive(struct napi_struct *napi, struct sk_buff *skb)`
/// (netdevice.h) - deliver an RX skb. There is no GRO engine in the KPI:
/// the skb goes straight to `netif_receive_skb` (which consumes it) and
/// the result is `GRO_NORMAL` (no merge). The receiving device is
/// `skb->dev` (set by `eth_type_trans`, as Linux requires); when a driver
/// skipped that, `napi->dev` is used as a fallback.
///
/// # Safety (caller contract)
/// `skb` must be a live skb whose ownership the caller transfers;
/// `napi` must be live if non-NULL.
#[unsafe(no_mangle)]
pub extern "C" fn napi_gro_receive(napi: *mut NapiStruct, skb: *mut Skb) -> c_int {
    if skb.is_null() {
        return GRO_DROP;
    }
    // SAFETY: live skb per the contract; scalar field read.
    let mut dev = unsafe { core::ptr::addr_of!((*skb).dev).read() };
    if dev.is_null() && !napi.is_null() {
        // SAFETY: live napi per the contract; scalar field read.
        dev = unsafe { core::ptr::addr_of!((*napi).dev).read() };
    }
    // SAFETY: netif_receive_skb consumes the live skb.
    super::netdevice::netif_receive_skb(dev, skb);
    GRO_NORMAL
}

/// `int napi_gro_frags(struct napi_struct *napi)` (netdevice.h) -
/// deliver the frag-chain skb built with `napi_get_frags`. Linux's
/// `napi_frags_skb` first makes the chain's header linear and runs
/// `eth_type_trans`; here the whole chain is linearised by copying each
/// recorded frag into a fresh linear skb (the KPI RX bridge only accepts
/// linear frames), then delivered exactly like [`napi_gro_receive`].
/// Returns `GRO_NORMAL`, or `GRO_DROP` when the chain is missing/short
/// (the chain skb is consumed in every case, as Linux consumes it).
///
/// The chain skb's frag pages are released by `kfree_skb` (the skb owns
/// one page reference per `skb_fill_page_desc` entry), so the copy must
/// complete before the free - it does.
///
/// # Safety (caller contract)
/// `napi` must be a live registered napi whose frag-chain skb is complete.
#[unsafe(no_mangle)]
pub extern "C" fn napi_gro_frags(napi: *mut NapiStruct) -> c_int {
    require_napi(napi, "napi_gro_frags");
    // SAFETY: live napi per the contract; take the skb out of the field
    // (this function owns the chain from here on).
    let skb = unsafe { core::ptr::addr_of!((*napi).skb).read() };
    if skb.is_null() {
        return GRO_DROP;
    }
    // SAFETY: as above; the field is kernel-owned and now consumed.
    unsafe { core::ptr::addr_of_mut!((*napi).skb).write(core::ptr::null_mut()) };
    // SAFETY: live napi; scalar field read.
    let dev = unsafe { core::ptr::addr_of!((*napi).dev).read() };

    // Target length: skb->len is the driver's accumulated paged length,
    // already trimmed of the FCS by pskb_trim before this call.
    // SAFETY: live skb per the contract; scalar field.
    let target = unsafe { core::ptr::addr_of!((*skb).len).read() } as usize;
    let mut delivered = false;
    if target >= ETH_HLEN as usize {
        if let Some(shinfo) = super::netdevice::shared_info(skb) {
            let linear = super::netdevice::alloc_skb(target as u32, 0);
            if !linear.is_null() {
                let mut copied = 0usize;
                // SAFETY: shinfo is the trailer reserved by alloc_skb and
                // each frag records a live page reference owned by the
                // skb; len/offset were set by skb_fill_page_desc and the
                // driver's e1000_consume_page. Copy is bounded by target.
                unsafe {
                    let nr_frags = core::ptr::addr_of!((*shinfo).nr_frags).read() as usize;
                    let dst_base = core::ptr::addr_of!((*linear).data).read();
                    for i in 0..nr_frags.min(MAX_SKB_FRAGS) {
                        if copied >= target {
                            break;
                        }
                        let frag = core::ptr::addr_of!((*shinfo).frags[i]);
                        let page = core::ptr::addr_of!((*frag).page).read();
                        let off = core::ptr::addr_of!((*frag).offset).read() as usize;
                        let len = core::ptr::addr_of!((*frag).len).read() as usize;
                        if page.is_null() {
                            break;
                        }
                        let src = super::mm::page_address(page as *const super::mm::Page)
                            as *const u8;
                        if src.is_null() {
                            break;
                        }
                        let take = core::cmp::min(len, target - copied);
                        core::ptr::copy_nonoverlapping(src.add(off), dst_base.add(copied), take);
                        copied += take;
                    }
                    core::ptr::addr_of_mut!((*linear).len).write(copied as u32);
                }
                delivered = copied == target;
                if delivered {
                    // The driver tagged the frag chain (descriptor VLAN field)
                    // before handing it over; Linux delivers that same skb, so
                    // the tag must survive the linearisation.
                    super::netdevice::skb_vlan_tag_copy(linear, skb);
                    // Linux's napi_frags_skb runs eth_type_trans on the
                    // linearised frame; the bridge restores the pulled
                    // header when it copies the frame out.
                    let _ = super::netdevice::eth_type_trans(linear, dev);
                    super::netdevice::netif_receive_skb(dev, linear);
                } else {
                    super::netdevice::kfree_skb(linear);
                }
            }
        }
    }
    // Always consume the chain (Linux does): its frag pages are released
    // here, exactly once.
    super::netdevice::kfree_skb(skb);
    if delivered { GRO_NORMAL } else { GRO_DROP }
}
