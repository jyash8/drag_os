//! VirtIO-GPU 3D (VirGL / Venus) DRM acceleration subsystem.
//!
//! Implements the Linux DRM UAPI ioctls needed by `libdrm_virtgpu` and Mesa
//! Gallium drivers (virgl / venus / virpipe):
//! - `DRM_IOCTL_VIRTGPU_MAP`
//! - `DRM_IOCTL_VIRTGPU_EXECBUFFER`
//! - `DRM_IOCTL_VIRTGPU_GETPARAM`
//! - `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE`
//! - `DRM_IOCTL_VIRTGPU_CONTEXT_CREATE`
//! - `DRM_IOCTL_VIRTGPU_CONTEXT_DESTROY`
//! - `DRM_IOCTL_VIRTGPU_WAIT`
//! - `DRM_IOCTL_VIRTGPU_GET_CAPS`

#![allow(unused)]

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::{PAGE_SIZE, PhysAddr};
use shared::memory::allocator::FrameAllocator;

use crate::sync::spinlock::SpinLock;
use crate::memory::FRAME_ALLOCATOR;
use crate::drivers::virtio::gpu::{
    VirtioGpuBox, VirtioGpuResourceCreate3d, GLOBAL_VIRTIO_GPU,
    VIRTIO_GPU_CAPSET_VENUS, VIRTIO_GPU_CAPSET_VIRGL, VIRTIO_GPU_CAPSET_VIRGL2,
};
use super::types::DumbBuffer;
use crate::drivers::drm::virtgpu_ioctl::resource_create_validate;
use drm_uapi::VIRGL_BIND_SCANOUT;
use drm_uapi::*;
use super::GLOBAL_DRM;

// ── Errno shorthands (negative i64 as u64) ────────────────────────────────────
const EINVAL: u64 = (-22i64) as u64;
const EFAULT: u64 = (-14i64) as u64;
const EBUSY: u64 = (-16i64) as u64;
// virtgpu_drm.h:161 -- the only flag VIRTGPU_WAIT defines.
const VIRTGPU_WAIT_NOWAIT: u32 = 1;
const ENOMEM: u64 = (-12i64) as u64;
const ENOENT: u64 = (-2i64) as u64;
const ENOSYS: u64 = (-38i64) as u64;
const EINTR: u64 = (-4i64) as u64;
const EEXIST: u64 = (-17i64) as u64;


/// The context id this process should address for a blob/submit.
///
/// Prefers a context the caller itself created (matching `want_venus`), which
/// is the only context the host has ever been told about *for this client*.
/// Upstream's cap on the ring count a client may declare
/// (`virtgpu_drv.h`: `#define MAX_RINGS 64`).
pub const MAX_RINGS: u32 = 64;

/// Rank of a context for a caller that knows its open file.
///
/// 0 = owned by this open file (the exact match Linux gets from
/// `vfpriv->ctx_id`); 1 = a legacy entry with no file owner, matched by pid
/// (created before the dispatcher passed a file id, or by a kernel-internal
/// call that has none). `None` = not this caller's.
fn caller_ctx_rank(ctx: &VirtgpuContext, pid: u64, file_id: u64) -> Option<u8> {
    if file_id != 0 && ctx.owner_file == file_id {
        Some(0)
    } else if ctx.owner_file == 0 && ctx.owner_pid == pid {
        Some(1)
    } else {
        None
    }
}

/// The number of rings the calling client declared, from its own context.
///
/// Upstream keeps this per file (`vfpriv->num_rings`) and sets it from
/// `VIRTGPU_CONTEXT_PARAM_NUM_RINGS`. Preferring the caller's open file over
/// its pid is what makes two fds of one process independent: a ring count
/// declared on fd A must not validate a submit on fd B.
pub(crate) fn caller_num_rings_for_file(
    mgr: &VirtgpuManager,
    pid: u64,
    file_id: u64,
) -> u32 {
    let mut best: Option<(u8, u32)> = None;
    for c in mgr.contexts.values() {
        let Some(rank) = caller_ctx_rank(c, pid, file_id) else {
            continue;
        };
        best = match best {
            Some((r, n)) if r < rank => Some((r, n)),
            Some((r, n)) if r == rank => Some((r, n.max(c.num_rings))),
            _ => Some((rank, c.num_rings)),
        };
    }
    best.map(|(_, n)| n).unwrap_or(1)
}

/// Legacy wrapper without a file id: matches any context the pid owns,
/// file-keyed ones included.
///
/// Kept for callers outside this file that do not have the file id in hand
/// (`drm/mod.rs:handle_prime_fd_to_handle`). New call sites pass the file.
pub(crate) fn caller_num_rings(mgr: &VirtgpuManager, pid: u64) -> u32 {
    mgr.contexts
        .values()
        .filter(|c| c.owner_pid == pid)
        .map(|c| c.num_rings)
        .max()
        .unwrap_or(1)
}

/// Finds a context the calling open file owns, preferring exactly that file.
///
/// Linux keys context state on the open file (`vfpriv->ctx_id`), not the
/// process: card and render nodes are separate files, and so are two opens of
/// the same node. A pid-wide match routes fd B's submit into fd A's context --
/// and after per-file teardown that context is destroyed when A closes.
///
/// The pid fallback is kept only for legacy entries (`owner_file == 0`), so a
/// file-owned context can never be selected from another file. Callers still
/// have the global capset-preference fallback below them.
pub(crate) fn caller_owns_ctx_for_file(
    mgr: &VirtgpuManager,
    pid: u64,
    file_id: u64,
    want_venus: bool,
) -> Option<u32> {
    mgr.contexts
        .iter()
        .filter(|(_, c)| (c.capset_id == VIRTIO_GPU_CAPSET_VENUS) == want_venus)
        .filter_map(|(id, c)| caller_ctx_rank(c, pid, file_id).map(|rank| (rank, *id)))
        .min()
        .map(|(_, id)| id)
}

/// Legacy wrapper without a file id: matches any context the pid owns,
/// file-keyed ones included.
///
/// Kept for `drm/mod.rs:handle_prime_fd_to_handle`, which has the file id in
/// scope and should switch to `caller_owns_ctx_for_file`.
pub(crate) fn caller_owns_ctx(mgr: &VirtgpuManager, pid: u64, want_venus: bool) -> Option<u32> {
    mgr.contexts
        .iter()
        .filter(|(_, c)| c.owner_pid == pid)
        .filter(|(_, c)| (c.capset_id == VIRTIO_GPU_CAPSET_VENUS) == want_venus)
        .map(|(id, _)| *id)
        .min()
}

/// Get the current thread's PID, without holding VIRTGPU_MANAGER (process.lock
/// is the innermost lock per AGENTS.md §1, so it must be taken before the
/// manager lock, never inside it).
pub(crate) fn calling_pid() -> u64 {
    crate::drivers::drm::current_pid()
}

/// In-kernel representation of a VirtIO-GPU 3D rendering context.
#[derive(Debug, Clone)]
pub struct VirtgpuContext {
    pub ctx_id: u32,
    pub nlen: u32,
    pub debug_name: String,
    pub attached_resources: Vec<u32>,
    /// Capset this context speaks (VIRGL/VIRGL2/VENUS). Submit routing uses
    /// it: RING_IDX-flagged (Venus-only) submits go to a Venus context.
    pub capset_id: u32,
    /// How many rings this client told us it has.
    ///
    /// Upstream Linux keeps this per *file* (`vfpriv->num_rings`) and sets it
    /// from `VIRTGPU_CONTEXT_PARAM_NUM_RINGS` in CONTEXT_INIT. The execbuffer
    /// ioctl then rejects `ring_idx >= num_rings` with -EINVAL.
    ///
    /// We ignored that parameter, and the execbuffer path validated against a
    /// hardcoded single ring. A Venus client asks for two rings (the command
    /// ring and the "out" ring its WSI memory-signal submit uses), so every
    /// one of its out-ring submits was rejected with -EINVAL. Mesa turns a
    /// failed execbuffer into "got error from kernel" and marks the VkDevice
    /// lost, which is why the first frame of the Venus client failed with
    /// VK_ERROR_DEVICE_LOST (-4) while the virgl client (one ring, ring 0)
    /// was fine.
    pub num_rings: u32,
    /// Process that created this context. Routing prefers the caller's own
    /// context: a client's blob/submit must address the context the host was
    /// told about for it. Without this, a Venus client's ring blob landed on
    /// whichever virgl context happened to exist and the host rejected it
    /// (`RESP_ERR_UNSPEC`), which surfaced as `VK_ERROR_OUT_OF_HOST_MEMORY`
    /// on every Vulkan instance created after the first.
    pub owner_pid: u64,
    /// Open file that created this context -- the key Linux uses
    /// (`vfpriv->ctx_id` lives on the file, not on the process). Two fds of
    /// one process are independent clients, so CONTEXT_INIT is rejected per
    /// `(owner_file, capset)` and a submit only reuses this file's context.
    ///
    /// 0 = a legacy entry created before the dispatcher passed a file id
    /// (or by a kernel-internal call with none). Those keep the old
    /// pid-based routing until they are destroyed.
    pub owner_file: u64,
}

/// In-kernel representation of an allocated 3D buffer or texture.
#[derive(Debug, Clone, Copy)]
pub struct VirtgpuResource3d {
    pub bo_handle: u32,
    pub res_id: u32,
    pub ctx_id: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub size: u64,
    pub stride: u32,
    pub phys: PhysAddr,
    pub pages: usize,
    pub last_fence_id: u64,
    /// Reference count for GEM handles / PRIME imports.
    pub refcount: u32,
    /// True for host-allocated (HOST3D) blobs: phys/pages are unused, the
    /// memory lives in the hostmem window at hostmem_offset once mapped.
    pub is_host_blob: bool,
    /// The blob's memory type, as the client asked for it in
    /// RESOURCE_CREATE_BLOB. Upstream reports the object's own `blob_mem`
    /// back in RESOURCE_INFO (`ri->blob_mem = qobj->blob_mem`), so a client
    /// can tell a host3d blob from a guest blob. Zero for a resource that
    /// is not a blob.
    pub blob_mem: u32,
    /// Hostmem-window offset after MAP_BLOB; u64::MAX = not yet mapped.
    pub hostmem_offset: u64,
    /// Process that created this resource (`calling_pid()` at create time).
    /// Process-exit cleanup (`cleanup_process_resources`) reclaims manager
    /// entries by owner -- including HOST3D blobs, which have no dumb-buffer
    /// mirror carrying an owner -- so a crashed client's resources do not
    /// leak per restart (docs/epiphany-swapchain-investigation.md H2).
    pub owner_pid: u64,
}

/// Global state manager for VirtIO-GPU 3D resources and contexts.
pub struct VirtgpuManager {
    pub contexts: BTreeMap<u32, VirtgpuContext>,
    pub resources: BTreeMap<u32, VirtgpuResource3d>,
    pub next_ctx_id: u32,
}

impl VirtgpuManager {
    pub const fn new() -> Self {
        Self {
            contexts: BTreeMap::new(),
            resources: BTreeMap::new(),
            next_ctx_id: 1,
        }
    }

    /// Monotonic resource ids, drawn from the single shared
    /// `RESOURCE_ID_COUNTER` in the virtio-gpu 2D driver. The 3D/blob path and
    /// the 2D dumb-buffer path (`VirtioGpuDriver::alloc_resource_id`) both
    /// increment the same counter, so a 3D rid and a 2D rid can never collide.
    pub fn alloc_res_id(&mut self) -> u32 {
        crate::drivers::virtio::gpu::RESOURCE_ID_COUNTER
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    }

    pub fn alloc_ctx_id(&mut self) -> u32 {
        let id = self.next_ctx_id;
        self.next_ctx_id += 1;
        id
    }

    /// Record that `res_id` is attached to `ctx_id` on the host.
    ///
    /// The host attach is idempotent, so this list is a set: a client that
    /// references the same buffer on every submit attaches it repeatedly but
    /// only has to detach once. It exists because RESOURCE_UNREF alone does not
    /// destroy a host resource a context still holds a reference to -- the
    /// detach has to name every context first.
    pub fn record_attach(&mut self, ctx_id: u32, res_id: u32) {
        if let Some(c) = self.contexts.get_mut(&ctx_id) {
            if !c.attached_resources.contains(&res_id) {
                c.attached_resources.push(res_id);
            }
        }
    }

    /// Forget one attach (the host detach succeeded, or the context is gone).
    pub fn forget_attach(&mut self, ctx_id: u32, res_id: u32) {
        if let Some(c) = self.contexts.get_mut(&ctx_id) {
            c.attached_resources.retain(|r| *r != res_id);
        }
    }

    /// Contexts that currently hold `res_id` attached.
    ///
    /// Read before a resource is unref'd: every holder has to be detached
    /// first. Not drained here -- the caller detaches and `forget_attach`
    /// removes the record only on success, so a failed detach stays visible
    /// for the context-destroy path to retry.
    pub fn contexts_holding(&self, res_id: u32) -> Vec<u32> {
        self.contexts
            .iter()
            .filter(|(_, c)| c.attached_resources.contains(&res_id))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Remove and return a context (host teardown is the caller's job).
    pub fn take_context(&mut self, ctx_id: u32) -> Option<VirtgpuContext> {
        self.contexts.remove(&ctx_id)
    }
}

pub static VIRTGPU_MANAGER: SpinLock<VirtgpuManager> = SpinLock::new(VirtgpuManager::new());

// ── Epiphany swapchain investigation counters ────────────────────────────────
//
// Minimal §4 set (docs/epiphany-swapchain-investigation.md): ENOMEM exits
// from the two create paths. There is no suitable existing periodic stats
// dump site nearby to print these from yet, so they are counters only.
#[allow(non_upper_case_globals)]
pub static res_create_enomem: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
#[allow(non_upper_case_globals)]
pub static blob_create_enomem: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

// ── Host Resource-ID Ledger ──────────────────────────────────────────────────
//
// TEMPORARY DIAGNOSTIC. The host rejects some RESOURCE_UNREFs with
// RESP_ERR_INVALID_RESOURCE_ID (QEMU logs it as
// `virtio_gpu_virgl_process_cmd: ctrl 0x102, error 0x1203`), which means the
// host no longer has a resource under that id. That is a silent contract
// violation and I do not yet know its cause, so this ledger records every rid
// the guest believes is live, tagged with which allocator issued it.
//
// The suspicion it exists to test: there are TWO rid allocators with
// UNBOUNDED counters -- `VirtioGpuDriver::resource_id_counter`, which starts at
// 1 and serves 2D dumb buffers, and `VirtgpuManager::alloc_res_id`, which starts
// at 100 and serves 3D/blob resources. The comment on `next_res_id` assumes the
// first stays below 100, but nothing enforces that. A client that creates more
// than 99 dumb buffers in a session makes the two namespaces overlap, and the
// host's resource list is keyed by rid alone. Whether an overlap produces this
// error is exactly what I should not assert from memory -- hence the ledger.
// It names the collision if there is one, and names a double-unref or a stale
// rid if there is not.
//
// Remove this once the cause is fixed; it is a per-resource linear scan on a
// path that is not hot, but it is not something to leave in the kernel.

pub const RID_KIND_2D: u8 = 1;
pub const RID_KIND_3D: u8 = 2;

/// rids the guest believes are live on the host, as (rid, kind).
static LIVE_RIDS: SpinLock<Vec<(u32, u8)>> = SpinLock::new(Vec::new());

/// Records that `rid` is now live. Warns if it already was, which is the
/// signature of the two allocators having handed out the same id.
pub fn note_rid_created(rid: u32, kind: u8) {
    let mut live = LIVE_RIDS.lock();
    if let Some((_, k)) = live.iter().find(|(r, _)| *r == rid) {
        crate::dprintln!(
            "[rid] COLLISION: rid={} reissued while live as kind={} (new kind={})",
            rid, k, kind
        );
    }
    live.push((rid, kind));
}

/// Records that `rid` is being released from `site`. Warns if the guest never
/// recorded it as live, or has already released it -- those are the two ways a
/// release can be spurious.
pub fn note_rid_unref(rid: u32, kind: u8, site: &str) {
    let mut live = LIVE_RIDS.lock();
    match live.iter().position(|(r, _)| *r == rid) {
        None => {
            crate::dprintln!(
                "[rid] UNKNOWN unref rid={} kind={} site={} (never recorded live)",
                rid, kind, site
            );
        }
        Some(i) => {
            let (_, k) = live[i];
            if k != kind {
                crate::dprintln!(
                    "[rid] KIND MISMATCH rid={} created_as={} unref_as={} site={}",
                    rid, k, kind, site
                );
            }
            live.remove(i);
        }
    }
}

// ── User Memory Validation Helpers ───────────────────────────────────────────

#[inline]
fn vr_write(ptr: u64, size: usize) -> bool {
    crate::memory::space::validate_user_write_range(ptr, size)
}

#[inline]
fn vr_read(ptr: u64, size: usize) -> bool {
    crate::memory::space::validate_user_read_range(ptr, size)
}

// ── DRM_IOCTL_VIRTGPU_GETPARAM ───────────────────────────────────────────────

/// Bits in the cached device-capability word (see [`gpu_caps`]).
const CAP_HAS_VIRGL: u32 = 1 << 0;
const CAP_HAS_RESOURCE_BLOB: u32 = 1 << 1;
const CAP_HAS_BLOB_ALIGNMENT: u32 = 1 << 2;
const CAP_HAS_CONTEXT_INIT: u32 = 1 << 3;
const CAP_HAS_RESOURCE_UUID: u32 = 1 << 4;
const CAP_HAS_HOSTMEM: u32 = 1 << 5;

/// Cached snapshot of the immutable device capabilities GETPARAM reports.
///
/// Set at most once, by the first [`gpu_caps`] call that finds the device
/// present. `GPU_CAPS_VALID` is stored last (Release) and loaded first
/// (Acquire), so a reader that sees it also sees the two values below it.
static GPU_CAPS_VALID: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static GPU_CAPS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static GPU_BLOB_ALIGNMENT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// `(capability bits, blob alignment)` for GETPARAM, without the device lock
/// after the first call.
///
/// Every field answered here lives in `VirtioGpuDriver` and is written exactly
/// once during probe, before `GLOBAL_VIRTIO_GPU` is published (`virtio/gpu.rs`
/// `probe`), and nothing mutates them afterwards. Taking `GLOBAL_VIRTIO_GPU`
/// just to read them put every client's init-time parameter probe behind
/// whatever the device lock was doing -- including a synchronous control-queue
/// submit spinning on a host round trip with interrupts masked
/// (`virtio/mod.rs:wait_for_budget`, `virtio/gpu.rs:SUBMIT_SPIN_BUDGET`), which
/// is an unbounded wait from the client's point of view (a `SpinLock`
/// acquisition has no bound of its own, AGENTS.md §1). Snapshot once, then
/// answer from atomics.
fn gpu_caps() -> (u32, u32) {
    if GPU_CAPS_VALID.load(core::sync::atomic::Ordering::Acquire) {
        return (
            GPU_CAPS.load(core::sync::atomic::Ordering::Relaxed),
            GPU_BLOB_ALIGNMENT.load(core::sync::atomic::Ordering::Relaxed),
        );
    }
    let (caps, alignment) = {
        let g = GLOBAL_VIRTIO_GPU.lock();
        match g.as_ref() {
            // No device yet: answer with defaults and cache nothing, so a
            // later call (after probe) can still take the real snapshot.
            None => return (0, 0),
            Some(dev) => {
                let mut caps = 0u32;
                if dev.has_virgl {
                    caps |= CAP_HAS_VIRGL;
                }
                if dev.has_resource_blob {
                    caps |= CAP_HAS_RESOURCE_BLOB;
                }
                if dev.has_blob_alignment {
                    caps |= CAP_HAS_BLOB_ALIGNMENT;
                }
                if dev.has_context_init {
                    caps |= CAP_HAS_CONTEXT_INIT;
                }
                if dev.has_resource_assign_uuid {
                    caps |= CAP_HAS_RESOURCE_UUID;
                }
                // `HOST_VISIBLE` answers whether the device exposes a
                // host-visible (Venus HOST3D / hostmem) window: the BAR-4
                // hostmem window is present iff `hostmem_base` is.
                if dev.hostmem_base.is_some() {
                    caps |= CAP_HAS_HOSTMEM;
                }
                (caps, dev.blob_alignment)
            }
        }
    };
    GPU_BLOB_ALIGNMENT.store(alignment, core::sync::atomic::Ordering::Relaxed);
    GPU_CAPS.store(caps, core::sync::atomic::Ordering::Relaxed);
    GPU_CAPS_VALID.store(true, core::sync::atomic::Ordering::Release);
    (caps, alignment)
}

/// Query VirtIO-GPU driver parameters (capabilities, 3D support).
pub fn handle_virtgpu_getparam(argp: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuGetparam>()) {
        return EFAULT;
    }
    let p = unsafe { &mut *(argp as *mut DrmVirtgpuGetparam) };
    // One snapshot, then no device lock: GETPARAM is on every DRM client's
    // init path and must not queue behind a host round trip (`gpu_caps`).
    let (caps, blob_alignment) = gpu_caps();
    let has_virgl = caps & CAP_HAS_VIRGL != 0;
    let has_hostmem = caps & CAP_HAS_HOSTMEM != 0;
    let has_blob = caps & CAP_HAS_RESOURCE_BLOB != 0;
    let has_blob_alignment = caps & CAP_HAS_BLOB_ALIGNMENT != 0;
    let has_ctx_init = caps & CAP_HAS_CONTEXT_INIT != 0;
    let has_cross_device = caps & CAP_HAS_RESOURCE_UUID != 0;
    // ponytail: Linux ABI passes a *pointer* in value (Mesa reads the result
    // through it, low 32 bits). Save the pointer first and never dereference
    // small values (legacy probes pass 0).
    //
    // Integer-style readers that pass 0 and expect the answer mirrored back in
    // this field are NOT served: upstream leaves the field untouched, and
    // writing it back destroys the caller's pointer for a client that re-reads
    // the struct (commit 51dcfb8 removed that mirror; §5 B12). The in-tree
    // `initrd/virglprobe.c` is such a reader -- it prints `gp.value` after
    // passing 0, so it reports `VIRGL_3D=0` even when the device has 3D. That
    // probe needs the pointer form (`&value`), not a kernel-side mirror.
    let out_ptr = p.value;
    // Linux, virtio_gpu_getparam_ioctl (virtgpu_ioctl.c:88-131):
    //
    //   case VIRTGPU_PARAM_BLOB_ALIGNMENT:
    //           if (!vgdev->has_blob_alignment)
    //                   return -ENOENT;
    //           value = vgdev->blob_alignment;
    //           break;
    //   default:
    //           return -EINVAL;
    //   ...
    //   if (copy_to_user(u64_to_user_ptr(param->value), &value, sizeof(int)))
    //           return -EFAULT;
    //
    // The `_ => 0` this replaces returned *success* with a zero for every
    // unknown param. A client probing for an optional feature would read
    // "present, value 0" instead of "absent" -- the same shape of error as the
    // DIRTYFB flag collision: looks like success, means something else.
    //
    // BLOB_ALIGNMENT gets its own arm because upstream distinguishes -ENOENT
    // ("this device has no such feature") from -EINVAL ("you asked for
    // something invalid"). We never emitted -ENOENT here at all.
    // The param table is the translated `virtgpu_ioctl::getparam`, so the
    // unknown-param rule (EINVAL, never a silent 0) and the BLOB_ALIGNMENT
    // ENOENT-vs-EINVAL distinction are stated once and unit-tested.
    use crate::drivers::drm::virtgpu_ioctl::{Param, ParamError};
    let param = match p.param {
        VIRTGPU_PARAM_3D_FEATURES => {
            let dev_virgl = GLOBAL_VIRTIO_GPU
                .try_lock()
                .and_then(|g| g.as_ref().map(|d| d.has_virgl));
            crate::dprintln!(
                "[virtgpu-getparam] 3d caps={:#x} has_virgl={} dev={:?}",
                caps, has_virgl, dev_virgl
            );
            Param::ThreeDFeatures { has_virgl }
        }
        VIRTGPU_PARAM_CAPSET_QUERY_FIX => Param::CapsetQueryFix,
        VIRTGPU_PARAM_RESOURCE_BLOB => Param::ResourceBlob { supported: has_blob },
        VIRTGPU_PARAM_HOST_VISIBLE => Param::HostVisible { supported: has_hostmem },
        VIRTGPU_PARAM_CROSS_DEVICE => Param::CrossDevice { supported: has_cross_device },
        VIRTGPU_PARAM_CONTEXT_INIT => Param::ContextInit { supported: has_ctx_init },
        VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME => Param::ExplicitDebugName { supported: true },
        VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS => Param::SupportedCapsetIds,
        VIRTGPU_PARAM_BLOB_ALIGNMENT => Param::BlobAlignment {
            // Gated on its OWN feature bit, not on RESOURCE_BLOB. Upstream:
            // `if (!vgdev->has_blob_alignment) return -ENOENT;` reading
            // `vgdev->blob_alignment` (virtgpu_ioctl.c:120-124). Conflating
            // the two made a device with blob support but no alignment
            // reporting claim the feature with value 0, and `ALIGN(size, 0)`
            // is undefined.
            supported: has_blob_alignment,
            alignment: blob_alignment,
        },
        _ => Param::Unknown,
    };
    let value = match crate::drivers::drm::virtgpu_ioctl::getparam(param) {
        Ok(v) => v,
        Err(ParamError::Inval) => {
            crate::dprintln!("[VIRTGPU] getparam unknown param={} -> EINVAL", p.param);
            return EINVAL;
        }
        Err(ParamError::NoEntry) => return ENOENT,
        Err(_) => return EFAULT,
    };
    let result: u64 = value as u64;
    if out_ptr != 0 {
        if !vr_write(out_ptr, 4) {
            return EFAULT;
        }
        unsafe {
            core::ptr::write_unaligned(out_ptr as *mut u32, result as u32);
        }
    }
    // Do NOT write the answer back into `p.value`: upstream leaves the field
    // alone and only copies through the pointer (`virtgpu_ioctl.c:123-124`).
    // Overwriting it destroys the caller's pointer, so a client that re-reads
    // the struct (or passes the same struct again) loses it (§5 B12).
    0
}

// ── context creation (internal) ──────────────────────────────────────────────
//
// Linux has no DRM_IOCTL_VIRTGPU_CONTEXT_CREATE: a virgl context is created
// implicitly by the first EXECBUFFER on the file, and a Venus context by
// DRM_IOCTL_VIRTGPU_CONTEXT_INIT. An earlier version of this driver exported a
// ponytail: the CONTEXT_CREATE ioctl (nr 0x45) is gone in modern virtio-gpu
// numbering; VIRTGPU_RESOURCE_INFO took its number. Linux has no
// CONTEXT_CREATE/DESTROY ioctls -- a virgl context is created implicitly
// by the first EXECBUFFER, a Venus context by CONTEXT_INIT. Keeping an
// internal helper for a nonexistent ioctl was a trap: the comment claimed it
// was "the single implementation", but the real path is
// handle_virtgpu_context_init -> g.ctx_create. Removed the dead helpers.

// ── DRM_IOCTL_VIRTGPU_RESOURCE_CREATE ────────────────────────────────────────

/// Allocate a 3D host texture, vertex buffer, or render target.
pub fn handle_virtgpu_resource_create(argp: u64, file_id: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuResourceCreate>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmVirtgpuResourceCreate) };

    // I5 — 2D path validation. Without virgl, depth/nr_samples/last_level >
    // 1, target != 2 and array_size > 1 are all rejected; a virgl device
    // legitimately has 3D-shaped textures, so they pass through.
    let has_virgl_3d = {
        let g = GLOBAL_VIRTIO_GPU.lock();
        g.as_ref().map_or(false, |d| d.has_virgl)
    };
    if resource_create_validate(
        has_virgl_3d,
        req.depth,
        req.nr_samples,
        req.last_level,
        req.target,
        req.array_size,
    )
    .is_err()
    {
        return EINVAL;
    }

    // Calculate dimensions & size
    let width = req.width.max(1);
    let height = req.height.max(1);
    let depth = req.depth.max(1);

    // Stride estimation: 4 bytes per pixel default or requested stride.
    // `width * 4` is a u32 multiply on a user-supplied width; saturate rather
    // than wrap, so an absurd width yields a huge size (which then fails the
    // allocator) instead of a small one (which would under-allocate).
    let stride = if req.stride > 0 {
        req.stride
    } else {
        width.saturating_mul(4)
    };
    let min_size = (stride as u64)
        .saturating_mul(height as u64)
        .saturating_mul(depth as u64);
    let size = if req.size as u64 >= min_size {
        req.size as u64
    } else {
        min_size.max(PAGE_SIZE as u64)
    };

    // The backing must cover everything the host is told to expect, and the
    // host is told `array_size`/`last_level` below. Sizing from
    // stride*height*depth alone -- one slice, one level -- while advertising
    // e.g. array_size=6 means the host computes a resource extent covering six
    // slices and reads past the end of our pages into unrelated physical
    // memory. Mesa sets array_size=6 for cube maps and last_level>0 for
    // mipmapped textures, so this is reachable.
    //
    // Upstream never derives a size from the dimensions at all: it takes
    // `rc->size` verbatim (`params.size = rc->size`, `virtgpu_ioctl.c:172-175`)
    // and rounds *that* up to a page (`virtgpu_object.c:227`). We keep
    // deriving a floor -- a client may pass size=0 and expect us to work it
    // out -- but the floor has to account for every array slice and mip level.
    let array_size = req.array_size.max(1) as u64;
    let levels = req.last_level as u64 + 1;
    let slice_bytes = min_size.max(PAGE_SIZE as u64);
    // Each mip level is at most a full-size slice; summing the geometric series
    // bounds the total without needing per-level dimensions.
    let level_factor = if levels > 1 {
        // 1 + 1/4 + 1/16 ... < 4/3 for the largest term, and >= 1.
        2u64
    } else {
        1u64
    };
    let needed = slice_bytes
        .saturating_mul(array_size)
        .saturating_mul(level_factor);
    let size = size.max(needed).max(PAGE_SIZE as u64);
    if size > u32::MAX as u64 {
        // The attach length is a u32 on the wire (`VirtioGpuMemEntry.length`),
        // so a larger size cannot be described and must be refused rather than
        // silently truncated into a short mapping.
        return EINVAL;
    }

    let pages = (size as usize).div_ceil(PAGE_SIZE as usize);
    let phys = match FRAME_ALLOCATOR.lock().alloc_pages(pages, PAGE_SIZE) {
        Ok(p) => p,
        Err(_) => {
            res_create_enomem.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return ENOMEM;
        }
    };

    // Zero allocated physical pages in HHDM
    unsafe {
        let virt = (HHDM_BASE.0 + phys.0) as *mut u8;
        core::ptr::write_bytes(virt, 0, pages * PAGE_SIZE as usize);
    }

    let (res_id, bo_handle) = {
        let mut drm = GLOBAL_DRM.lock();
        if drm.is_none() {
            // Deadlock fix F2 (artifacts/deadlock-rca3 §1.7): drop the DRM lock
            // before FRAME_ALLOCATOR (opposite order in sys_munmap).
            drop(drm);
            // The pages were allocated above; returning without them
            // hands the frame allocator a permanent leak (the blob path
            // frees at this same point).
            unsafe {
                FRAME_ALLOCATOR.lock().dealloc_pages(phys, pages);
            }
            res_create_enomem.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return ENOMEM;
        }
        let dev = drm.as_mut().unwrap();
        let handle = dev.alloc_id();

        let mut mgr = VIRTGPU_MANAGER.lock();
        let rid = mgr.alloc_res_id();
        (rid, handle)
    };

    // Send VIRTIO_GPU_CMD_RESOURCE_CREATE_3D
    let mut cmd3d = VirtioGpuResourceCreate3d::default();
    cmd3d.resource_id = res_id;
    cmd3d.target = req.target;
    cmd3d.format = req.format;
    // The virgl Gallium driver encodes bind flags using VIRGL_BIND_* (e.g.
    // VIRGL_BIND_SCANOUT = 0x40000 = 1 << 18).
    // For scanout resources (GBM_BO_USE_SCANOUT), Mesa sets VIRGL_BIND_SCANOUT
    // in req.bind (e.g. 0x14000a = RENDER_TARGET | SAMPLER_VIEW | SCANOUT | SHARED).
    // Non-scanout textures (such as wallpaper or UI textures, req.bind = 0xa)
    // do NOT have VIRGL_BIND_SCANOUT set.
    //
    // Previously, `is_scanout_candidate` forced VIRGL_BIND_SCANOUT on any
    // texture >= screen size (1280x800). On the host GPU (virglrenderer),
    // VIRGL_BIND_SCANOUT causes host GBM allocation with hardware tiling (e.g.
    // Intel Tile-Y, 32-pixel columns), whereas normal textures are linear GL
    // textures. Forcing scanout on the wallpaper texture caused a tiling
    // mismatch on the host, shearing every 1280-pixel row into 32-pixel blocks.
    //
    // Therefore, we only honour VIRGL_BIND_SCANOUT when requested.
    let bind = req.bind;
    let is_scanout = (bind & VIRGL_BIND_SCANOUT) != 0;
    crate::dprintln!(
        "[VIRTGPU] create raw_bind={:#x} is_scanout={} raw_flags={:#x} {}x{}",
        req.bind,
        is_scanout,
        req.flags,
        width,
        height
    );

    // Upstream passes both fields through verbatim:
    //
    //   virtgpu_ioctl.c:  params.bind = rc->bind;  params.flags = rc->flags;
    //   virtgpu_vq.c:     cmd_p->bind = cpu_to_le32(params->bind);
    //                     cmd_p->flags = cpu_to_le32(params->flags);
    //
    // This used to deviate in two ways, both aimed at the shear:
    //
    //   1. VIRGL_BIND_SCANOUT was cleared, so a scanout buffer the client
    //      explicitly asked for was created as an ordinary texture.
    //   2. VIRGL_RESOURCE_FLAG_MAP_COHERENT was injected for scanout
    //      resources -- a flag the client never set and Linux never sets here.
    //
    // Neither is upstream behaviour, and neither fixed anything:
    // docs/virgl-vs-linux.md records the shear persisting *with* the flag
    // cleared, so the "Intel Tile-Y" theory this was written for is not
    // supported by the measurement it was introduced for. Meanwhile the host
    // capset now reports SCANOUT_USES_GBM=1 (measured), so the host chooses
    // its scanout allocation regardless of what we send in `bind`.
    //
    // Both mutations are kept behind DRAGOS_VIRGL_BIND_SCANOUT so the two arms
    // can be A/B'd deliberately -- one rebuild apart -- instead of the flag
    // being toggled by accident, which is how it ended up inverted in the
    // first place. Unset (the default) is upstream parity.
    let legacy_bind_hack = option_env!("DRAGOS_VIRGL_BIND_SCANOUT")
        .map(|v| v == "1")
        .unwrap_or(false);
    let mut usage = req.flags;
    let mut wire_bind = bind;
    if legacy_bind_hack {
        if is_scanout {
            usage |= VIRGL_RESOURCE_FLAG_MAP_COHERENT;
        }
        wire_bind = bind & !VIRGL_BIND_SCANOUT;
    }
    cmd3d.bind = wire_bind;
    if cmd3d.bind != req.bind || usage != req.flags {
        crate::dprintln!(
            "[VIRTGPU] create MUTATED bind {:#x}->{:#x} flags {:#x}->{:#x} (DRAGOS_VIRGL_BIND_SCANOUT)",
            req.bind,
            wire_bind,
            req.flags,
            usage
        );
    }
    cmd3d.width = width;
    cmd3d.height = height;
    cmd3d.depth = depth;
    cmd3d.array_size = req.array_size.max(1);
    cmd3d.last_level = req.last_level;
    cmd3d.nr_samples = req.nr_samples;
    cmd3d.flags = usage;

    let (created, attached) = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        if let Some(g) = gpu.as_mut() {
            let created = g.resource_create_3d(&cmd3d);
            if created {
                // A 3D resource with no backing is unusable, so a rejected
                // attach fails the whole create rather than leaving a
                // Attach backing memory as a page-by-page scatterlist matching Linux
                // drivers/gpu/drm/virtio/virtgpu_object.c. This ensures QEMU virglrenderer
                // gets num_iovs > 1 for multi-page resources.
                let entries: alloc::vec::Vec<(u64, u32)> = (0..pages)
                    .map(|i| (phys.0 + (i * PAGE_SIZE as usize) as u64, PAGE_SIZE as u32))
                    .collect();
                let attached = g.attach_backing(res_id, &entries);
                (created, attached)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        }
    };

    if !created || !attached {
        // Two distinct failures, two distinct cleanups:
        //
        //   - create failed: the host never had this rid, so there is
        //     nothing to unref (an unref would be INVALID_RESOURCE_ID).
        //   - create succeeded but the attach did not: the host *does* hold
        //     a 3D resource, and it is unusable (no backing). Nothing can
        //     reference it -- it was never registered -- so unref it here;
        //     leaving it live leaks host memory for the life of the guest.
        if created {
            crate::dprintln!(
                "[VIRTGPU] attach_backing failed for rid={}; unref'ing the created 3D resource",
                res_id
            );
            note_rid_created(res_id, RID_KIND_3D);
            note_rid_unref(res_id, RID_KIND_3D, "create-3d-attach-fail");
            if let Some(mut g) = GLOBAL_VIRTIO_GPU.lock().as_mut() {
                g.unref_resource(res_id);
            }
        } else {
            // Do NOT register or hand back a handle: the host has no such
            // resource, so every later submit/attach/map against it would fail
            // with a confusing error deep in Mesa. Report the failure here, and
            // release the frames we allocated for it (the blob path below does
            // the same, and dumb buffers are never freed on DESTROY, so leaking
            // here would exhaust the allocator over time).
            crate::dprintln!("[VIRTGPU] resource_create_3d failed on host rid={}", res_id);
        }
        unsafe {
            crate::memory::FRAME_ALLOCATOR
                .lock()
                .dealloc_pages(shared::memory::address::PhysAddr(phys.0), pages);
        }
        res_create_enomem.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return ENOMEM;
    }

    // Register 3D resource in VirtgpuManager
    {
        // Read the owner before the manager lock: `calling_pid()` takes
        // process.lock(), which is innermost (AGENTS.md §1).
        let owner_pid = calling_pid();
        note_rid_created(res_id, RID_KIND_3D);
        let mut mgr = VIRTGPU_MANAGER.lock();
        mgr.resources.insert(bo_handle, VirtgpuResource3d {
            bo_handle,
            res_id,
            ctx_id: 0,
            target: req.target,
            format: req.format,
            // Record what the host was actually told, not what the client
            // asked for. These differed whenever the legacy bind hack was
            // active, so anything reading `res.bind` was reasoning about a
            // resource the host had never seen.
            bind: wire_bind,
            width,
            height,
            depth,
            size,
            stride,
            phys,
            pages,
            last_fence_id: 0,
            refcount: 1,
            is_host_blob: false,
            blob_mem: 0,
            hostmem_offset: u64::MAX,
            owner_pid,
        });
    }

    // Register in DRM dumb_buffers table so sys_mmap maps physical pages
    {
        let mut drm = GLOBAL_DRM.lock();
        if let Some(dev) = drm.as_mut() {
            dev.dumb_buffers.insert(bo_handle, DumbBuffer {
                id: bo_handle,
                width,
                height,
                bpp: 32,
                pitch: stride,
                size,
                phys,
                pages,
                virtio_rid: Some(res_id),
                blob: false,
                // Host-managed virgl texture: present with SET_SCANOUT alone.
                is_3d: true,
                map_count: 0,
                owner_pid: crate::tasks::current_thread()
                    .map(|t| crate::tasks::thread_process(&t).lock().pid as u32)
                    .unwrap_or(0),
                owner_file_id: file_id,
            });
            // The handle joins this file's GEM namespace (Linux's object_idr);
            // GEM_CLOSE / last close consume this hold exactly once.
            dev.file_handle_acquire(file_id, bo_handle);
        }
    }

    req.bo_handle = bo_handle;
    req.res_handle = res_id;
    req.size = size as u32;
    req.stride = stride;

    crate::dprintln!(
        "[VIRTGPU] resource_create bo_handle={} res_id={} {}x{}x{} size={} target={} format={} bind={:#x} flags={:#x} stride={}",
        bo_handle, res_id, width, height, depth, size, req.target, req.format,
        cmd3d.bind, cmd3d.flags, stride
    );
    0
}

// ── DRM_IOCTL_VIRTGPU_RESOURCE_INFO ──────────────────────────────────────────

/// Report the host resource backing a buffer object.
///
/// A client uses this to map a bo_handle onto the resource id it hands back to
/// the renderer (virgl_renderer_resource_create_2d takes that id). Returning
/// the wrong id — or failing the ioctl — makes every subsequent draw reference
/// a resource the host does not know, which shows up as garbage geometry
/// rather than as an error, so this answers from the same allocation the
/// create ioctl recorded.
pub fn handle_virtgpu_resource_info(argp: u64, file_id: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuResourceInfo>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmVirtgpuResourceInfo) };

    let bo_handle = req.bo_handle;

    // drm_gem_object_lookup: a handle outside the calling file's object_idr
    // is ENOENT.
    if !crate::drivers::drm::file_holds_handle(file_id, bo_handle) {
        return ENOENT;
    }

    // Linux looks up *any* gem object (virtgpu_ioctl.c:213
    // `drm_gem_object_lookup`) and answers for all of them. We searched only
    // `dumb_buffers`, so every 3D resource returned ENOENT where Linux succeeds
    // -- a client querying a texture handle got "no such object" instead of its
    // rid and size.
    //
    // Try the 2D dumb buffers first (those are the framebuffers), then the 3D
    // resources.
    // The blob memory type is the object's own, as upstream reports it:
    //
    //     if (qobj->host3d_blob || qobj->guest_blob)
    //             ri->blob_mem = qobj->blob_mem;
    //
    // The manager entry is authoritative and is consulted first: a blob with
    // guest pages also has a dumb mirror, and the mirror can only say "guest"
    // (it carries no blob_mem) -- which misreports HOST3D_GUEST. Lock order
    // stays GLOBAL_DRM -> VIRTGPU_MANAGER; both guards are dropped before the
    // answer is written to user memory.
    let (res_handle, size, blob_mem) = {
        let drm = GLOBAL_DRM.lock();
        let dumb = drm.as_ref().and_then(|d| d.dumb_buffers.get(&bo_handle)).map(|b| {
            (
                b.virtio_rid.unwrap_or(0),
                b.size as u32,
                if b.blob { VIRTGPU_BLOB_MEM_GUEST } else { 0 },
            )
        });
        let mgr = VIRTGPU_MANAGER.lock();
        match mgr.resources.get(&bo_handle) {
            Some(r) => (r.res_id, r.size as u32, r.blob_mem),
            // Linux returns -ENOENT only when the handle is not in the
            // file's object table at all, so an unknown handle is
            // genuinely unknown -- not "known, but not a dumb buffer".
            None => match dumb {
                Some(v) => v,
                None => return ENOENT,
            },
        }
    };
    // Locks released above: `req` points into user memory and must never be
    // written while holding one (AGENTS.md §1).

    req.res_handle = res_handle;
    req.size = size;
    // blob_mem: Linux sets it **only** for blobs --
    //
    //   if (qobj->host3d_blob || qobj->guest_blob)
    //           ri->blob_mem = qobj->blob_mem;
    //
    // (virtgpu_ioctl.c:221). We used to set VIRTGPU_BLOB_MEM_GUEST
    // unconditionally, which tells Mesa "this handle is a mappable guest blob"
    // for every ordinary 3D texture. A client believing that may take the
    // blob/mmap path on a resource with no blob backing -- the AGENTS.md §0
    // shape: the ioctl succeeds and reports something untrue.
    req.blob_mem = blob_mem;

    crate::println!(
        "[VIRTGPU] resource_info bo_handle={} res_handle={} size={}",
        bo_handle, res_handle, size
    );
    0
}

// ── DRM_IOCTL_VIRTGPU_MAP ────────────────────────────────────────────────────

/// Return fake mmap offset for a 3D buffer object.
///
/// Guest blobs return their guest-physical base (mmap_device maps it).
/// Host (HOST3D) blobs allocate a hostmem-window offset on first map,
/// register it with the host (RESOURCE_MAP_BLOB), and return the window
/// offset — mmap translates it back via hostmem_translate().
/// Under DragOS, passing the physical base address directly as `req.offset`
/// allows `sys_mmap(..., MAP_SHARED | MAP_DEVICE, fd, offset)` to route
/// straight to `mmap_device(phys, size)`.
pub fn handle_virtgpu_map(argp: u64, file_id: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuMap>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmVirtgpuMap) };

    // drm_gem_object_lookup: the handle must be in the calling file's
    // object_idr, or the ioctl is ENOENT (never another file's buffer).
    if !crate::drivers::drm::file_holds_handle(file_id, req.handle) {
        return ENOENT;
    }

    if is_host_blob(req.handle) {
        crate::dprintln!("[VIRTGPU] handle_virtgpu_map: handle={} is host blob", req.handle);
        // ponytail: host blobs live in the hostmem window, not guest RAM.
        let off = match hostmem_map(req.handle) {
            Some(o) => o,
            None => {
                crate::dprintln!("[VIRTGPU] handle_virtgpu_map: hostmem_map FAILED for handle={}", req.handle);
                return ENOMEM;
            }
        };
        req.offset = off;
        crate::dprintln!("[VIRTGPU] map host handle={} offset={:#x}", req.handle, req.offset);
        return 0;
    }

    let mgr = VIRTGPU_MANAGER.lock();
    let res = match mgr.resources.get(&req.handle) {
        Some(r) => r,
        None => return ENOENT,
    };

    req.offset = res.phys.0;
    crate::dprintln!("[VIRTGPU] map handle={} offset={:#x}", req.handle, req.offset);
    0
}

/// Translate a hostmem-window offset (as returned by MAP for host blobs)
/// to `(host physical base, len)` for mmap_device. None if not ours.
// ponytail: lock order is GPU → MANAGER everywhere; read the base first.
pub fn hostmem_translate(off: u64, len: usize) -> Option<(PhysAddr, usize)> {
    let hbase = {
        let gpu = GLOBAL_VIRTIO_GPU.lock();
        gpu.as_ref()?.hostmem_base?
    };
    let mgr = VIRTGPU_MANAGER.lock();
    for res in mgr.resources.values() {
        if !res.is_host_blob || res.hostmem_offset == u64::MAX {
            continue;
        }
        let base = res.hostmem_offset;
        if off >= base && off < base.saturating_add(res.size) {
            let phys = PhysAddr(hbase.0 + off);
            let max_len = (base + res.size - off) as usize;
            return Some((phys, len.min(max_len)));
        }
    }
    None
}

/// Allocate a hostmem-window offset for a host blob and register it with
/// the host (RESOURCE_MAP_BLOB). Idempotent per blob.
///
/// `pub` for PRIME export of HOST3D blobs (they have no dumb mirror, so the
/// exported dma-buf carries this window address instead of a guest phys).
pub fn hostmem_map(bo_handle: u32) -> Option<u64> {
    let (res_id, ctx_id, size, already) = {
        let mgr = VIRTGPU_MANAGER.lock();
        match mgr.resources.get(&bo_handle) {
            Some(r) if r.is_host_blob => (r.res_id, r.ctx_id, r.size, r.hostmem_offset),
            Some(r) => {
                crate::dprintln!("[VIRTGPU] hostmem_map: bo_handle={} is NOT host blob", bo_handle);
                return None;
            }
            None => {
                crate::dprintln!("[VIRTGPU] hostmem_map: bo_handle={} not found in resources", bo_handle);
                return None;
            }
        }
    };
    if already != u64::MAX {
        return Some(already);
    }
    let off = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        let g = match gpu.as_mut() {
            Some(g) => g,
            None => {
                crate::dprintln!("[VIRTGPU] hostmem_map: no GPU!");
                return None;
            }
        };
        crate::dprintln!("[VIRTGPU] hostmem_map: hostmem_base={:?} hostmem_len={:#x} hostmem_next={:#x} req_size={:#x}",
            g.hostmem_base, g.hostmem_len, g.hostmem_next, size);
        let off = match g.hostmem_alloc(res_id, size) {
            Some(o) => o,
            None => {
                crate::dprintln!("[VIRTGPU] hostmem_map: hostmem_alloc FAILED for size={:#x}", size);
                return None;
            }
        };
        if !g.map_blob(ctx_id, res_id, off) {
            // The window range was reserved for an offset that is now dead.
            // Give it back through the same owner-keyed free path the object
            // destroy uses, so the accounting stays exactly-once: BAR4 is
            // finite and blob churn would otherwise exhaust it.
            g.hostmem_free(res_id);
            crate::dprintln!("[VIRTGPU] hostmem_map: map_blob FAILED for res_id={} off={:#x}", res_id, off);
            return None;
        }
        // Record before releasing the lock.
        let mut mgr = VIRTGPU_MANAGER.lock();
        if let Some(r) = mgr.resources.get_mut(&bo_handle) {
            r.hostmem_offset = off;
        }
        off
    };
    Some(off)
}

fn is_host_blob(bo_handle: u32) -> bool {
    VIRTGPU_MANAGER
        .lock()
        .resources
        .get(&bo_handle)
        .map(|r| r.is_host_blob)
        .unwrap_or(false)
}

// ── DRM_IOCTL_VIRTGPU_EXECBUFFER ─────────────────────────────────────────────

/// Cap on syncobj entries accepted in one execbuffer, matching the buflist cap.
///
/// Both arrays are user-supplied counts, so without a bound a client could ask
/// for a multi-gigabyte copy.
const MAX_SYNCOBJ_ENTRIES: u32 = 4096;

/// Read one in/out syncobj array from userspace.
///
/// `stride` is the client-declared element stride. Linux zeroes each element
/// and copies `min(stride, sizeof(desc))` bytes into it (`virtgpu_submit.c:
/// 115-122`), so a stride smaller than the 16-byte descriptor is legal: the
/// missing tail fields stay zero. Rejecting it with EINVAL rejected clients
/// Linux serves (§5 B15). A zero stride is treated as the natural size.
fn read_syncobjs(
    ptr: u64,
    count: u32,
    mut stride: u32,
) -> Result<alloc::vec::Vec<DrmVirtgpuExecbufferSyncobj>, u64> {
    if count == 0 {
        return Ok(alloc::vec::Vec::new());
    }
    if count > MAX_SYNCOBJ_ENTRIES {
        crate::dprintln!("[VIRTGPU] execbuffer: {} syncobjs exceeds cap {}", count, MAX_SYNCOBJ_ENTRIES);
        return Err(EINVAL);
    }
    let entry = core::mem::size_of::<DrmVirtgpuExecbufferSyncobj>() as u32;
    if stride == 0 {
        stride = entry;
    }
    let copy = stride.min(entry);
    let total = stride as u64 * count as u64;
    if !vr_read(ptr, total as usize) {
        return Err(EFAULT);
    }
    let mut out: alloc::vec::Vec<DrmVirtgpuExecbufferSyncobj> = alloc::vec::Vec::new();
    if out.try_reserve_exact(count as usize).is_err() {
        return Err(ENOMEM);
    }
    for i in 0..count as usize {
        // Linux's per-element copy: a zeroed descriptor with only the first
        // `copy` bytes filled from the client's (possibly short) entry.
        let mut e = DrmVirtgpuExecbufferSyncobj::default();
        // SAFETY: `vr_read` proved the whole `stride * count` span readable,
        // so element `i` at `i * stride` has at least `copy <= stride` bytes
        // available; the destination is a live stack struct of `entry` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (ptr as *const u8).add(i * stride as usize),
                &mut e as *mut DrmVirtgpuExecbufferSyncobj as *mut u8,
                copy as usize,
            );
        }
        if e.flags & !VIRTGPU_EXECBUF_SYNCOBJ_FLAGS != 0 {
            // Upstream rejects unknown syncobj flags (virtgpu_submit.c:126).
            crate::dprintln!("[VIRTGPU] execbuffer: bad syncobj flags {:#x}", e.flags);
            return Err(EINVAL);
        }
        out.push(e);
    }
    Ok(out)
}

/// An out-syncobj resolved to its object when the submit was parsed.
///
/// Upstream resolves out syncobjs in the ioctl and keeps the `drm_syncobj`
/// reference in the submit (`virtio_gpu_process_post_deps`), so the
/// completion path -- which runs from the tick reaper with no file context --
/// never resolves a bare handle. The `Arc` is that reference: a handle
/// destroyed after the submit was accepted is still signalled.
#[derive(Clone)]
struct OutSyncobj {
    handle: u32,
    point: u64,
    obj: Arc<SpinLock<crate::drivers::drm::syncobj::SyncObj>>,
}

/// Resolve out-syncobj handles through the caller's file table. A bad handle
/// fails the submit with ENOENT, like upstream's `drm_syncobj_array_find`.
fn resolve_out_syncobjs(
    objs: &[DrmVirtgpuExecbufferSyncobj],
    file_id: u64,
) -> Result<alloc::vec::Vec<OutSyncobj>, u64> {
    let mut out: alloc::vec::Vec<OutSyncobj> = alloc::vec::Vec::new();
    if out.try_reserve_exact(objs.len()).is_err() {
        return Err(ENOMEM);
    }
    for e in objs {
        match crate::drivers::drm::syncobj::lookup(file_id, e.handle) {
            Some(obj) => out.push(OutSyncobj { handle: e.handle, point: e.point, obj }),
            None => {
                crate::dprintln!(
                    "[VIRTGPU] execbuffer: unknown out-syncobj handle={}",
                    e.handle
                );
                return Err(ENOENT);
            }
        }
    }
    Ok(out)
}

/// Signal the out-syncobjs once the submit's fence is confirmed complete.
fn signal_out_syncobjs(objs: &[OutSyncobj]) {
    for e in objs {
        // Collect under the lock, signal after dropping it: fence callbacks
        // may take scheduler locks (see syncobj::arm_fence_wake).
        if e.point == 0 {
            let f = e.obj.lock().signal_collect();
            if let Some(f) = f {
                f.signal();
            }
        } else {
            let to_signal = e.obj.lock().signal_point_collect(e.point);
            for f in &to_signal {
                f.signal();
            }
        }
        crate::tasks::wake_syncoff_waiters(e.handle, 0);
        crate::drivers::drm::syncobj::fire_eventfds(e.handle);
    }
}

/// Owns the out-fence eventfd until the ioctl succeeds and hands it over.
///
/// Upstream creates this fd *late* -- inside `virtio_gpu_init_submit`, after
/// `init_submit_buflist` and `vmemdup_user` have both succeeded
/// (`virtgpu_submit.c:425-435`) -- and `virtio_gpu_cleanup_submit` calls
/// `put_unused_fd()` on every error path (`:343-344`). The client therefore
/// never receives an fd for a failed ioctl.
///
/// This code created it first and wrote it straight into the shared struct, so
/// every early return leaked an fd, and the client had already been handed one
/// it would never close (libvirgl only adopts `fence_fd` when the ioctl
/// returns 0). A guard rather than a close at each return site, because this
/// handler has many error paths and a missed one is a silent leak.
/// Out-fence export flavour for `VIRTGPU_EXECBUF_FENCE_FD_OUT`.
///
/// Linux installs a `sync_file` (`virtio_gpu_install_out_fence_fd`), and
/// `sync_file` now exists in this tree (`drm/sync_file.rs`, used by
/// SYNCOBJ_HANDLE_TO_FD). DragOS has always installed an eventfd, and in-tree
/// clients rely on that shape -- `initrd/virglprobe.c` `read()`s the counter --
/// so the eventfd stays the default. The sync_file path is implemented (the
/// same `DmaFence` the reservation objects already carry, exported through
/// `sync_file::create_fd`) but off until those clients are audited: a
/// sync_file in-fence round-trips correctly already
/// (`virtgpu_submit::wait_in_fence_fd`), which is exactly what an eventfd
/// cannot do -- a consumed eventfd reads as unsignalled forever, PARITY (a) #2.
const OUT_FENCE_SYNC_FILE: bool = false;

struct OutFence {
    efd: i32,
    /// True when `efd` is a `sync_file` fd for the submit's `DmaFence` rather
    /// than the legacy signal eventfd.
    sync_file: bool,
    /// Set once ownership has transferred to the client.
    handed_over: bool,
}

impl OutFence {
    const NONE: Self = Self { efd: -1, sync_file: false, handed_over: false };

    /// The fd to signal on completion, or -1 when there is none.
    ///
    /// Never `req.fence_fd`: that field still holds the client's *input* fence
    /// when only `VIRTGPU_EXECBUF_FENCE_FD_IN` was requested, and signalling it
    /// would report a dependency satisfied for work that has not finished.
    fn fd(&self) -> i32 {
        self.efd
    }

    /// The eventfd to raise on completion, or -1.
    ///
    /// A sync_file out-fence is signalled through its `DmaFence`
    /// (`PendingFence::dma_fence`), never by raising the fd -- the fd is a
    /// file, not an eventfd counter.
    fn signal_efd(&self) -> i32 {
        if self.sync_file {
            -1
        } else {
            self.efd
        }
    }
}

impl Drop for OutFence {
    fn drop(&mut self) {
        if !self.handed_over && self.efd >= 0 {
            crate::syscalls::fsio::close_opened_fd(self.efd);
        }
    }
}

/// Submit 3D command stream (VirGL Gallium / Venus bytecode) to the host GPU.
pub fn handle_virtgpu_execbuffer(argp: u64, file_id: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuExecbuffer>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmVirtgpuExecbuffer) };

    // S0 — reject the ioctl when the host has not negotiated virgl 3D.
    let has_virgl_3d = {
        let g = GLOBAL_VIRTIO_GPU.lock();
        g.as_ref().map_or(false, |d| d.has_virgl)
    };
    if !has_virgl_3d {
        return ENOSYS;
    }

    // A suspended device accepts no work: the host queue it would submit to
    // is gone until a resume replays it (PM hooks at the bottom of this file).
    if pm_is_frozen() {
        return EBUSY;
    }

    // S1 — reject unknown flags before anything else.
    if !super::virtgpu_submit::flags_are_known(req.flags) {
        return EINVAL;
    }

    // S2 — validate ring_idx against the ring count the client declared.
    //
    // Upstream (virtio_gpu_execbuffer_ioctl):
    //
    //     if (exbuf->flags & VIRTGPU_EXECBUF_RING_IDX) {
    //             if (exbuf->ring_idx >= vfpriv->num_rings)
    //                     return -EINVAL;
    //             if (!vfpriv->base_fence_ctx)
    //                     return -EINVAL;
    //             fence_ctx = vfpriv->base_fence_ctx;
    //             ring_idx = exbuf->ring_idx;
    //     }
    //
    // `num_rings` comes from CONTEXT_INIT's VIRTGPU_CONTEXT_PARAM_NUM_RINGS.
    // We used to validate against a hardcoded 1, which rejected every
    // out-ring submit of a Venus client (it declares two rings: the command
    // ring and the "out" ring its WSI memory-signal submit uses). The
    // rejected ioctl made Mesa mark the VkDevice lost, so the client died on
    // its first frame with VK_ERROR_DEVICE_LOST.
    //
    // `calling_pid()` must be read before the manager lock: it takes
    // process.lock(), which is the innermost lock (AGENTS.md section 1).
    let me = calling_pid();
    let caller_rings = {
        let mgr = VIRTGPU_MANAGER.lock();
        caller_num_rings_for_file(&mgr, me, file_id)
    };
    if super::virtgpu_submit::validate_ring_idx(req.flags, req.ring_idx, caller_rings, 1).is_err() {
        crate::dprintln!(
            "[VIRTGPU] execbuffer: ring_idx {} >= the {} ring(s) the client declared",
            req.ring_idx,
            caller_rings
        );
        return EINVAL;
    }

    // Fence fds are honoured. FENCE_FD_IN (and every in-syncobj) is resolved
    // and waited on later in this handler, before the command is queued --
    // virtgpu_submit::wait_in_fence_fd / wait_in_syncobjs. The wait is parked
    // with a bounded deadline; a timeout is ETIMEDOUT, a pending signal EINTR.
    //
    // This used to return EOPNOTSUPP whenever a non-Venus submit carried a
    // fence. That is the *normal* Gallium shape: virgl never sets RING_IDX,
    // and Mesa asks for FENCE_FD_IN/OUT on every frame. So the rejection made
    // every execbuffer fail and userspace reported the submission error
    // ("got error from kernel - expect bad rendering 95") and dropped the
    // frame. Failing the ioctl is strictly worse than under-promising.
    //
    // Ignoring FENCE_FD_IN used to be argued sound because submit_3d was fully
    // synchronous. That only covered the host taking the command, not a fence
    // from another driver/context, and it is false for the async path: the
    // ioctl now returns before the host has finished the work.
    let mut out_fence = OutFence::NONE;
    if req.flags & VIRTGPU_EXECBUF_FENCE_FD_OUT != 0 && !OUT_FENCE_SYNC_FILE {
        // Create the signal eventfd with counter 0. It is raised only after a
        // successful submit, so a poller cannot see a fence fire for work
        // that failed. (It used to be created pre-armed at 1 and never
        // touched again, which gave one spurious wake and then a permanent
        // hang for anyone waiting on the fence.)
        //
        // The fd is held by `out_fence`, NOT written into the shared struct
        // yet: `req.fence_fd` still holds the client's *input* fence here, and
        // writing to it now would both leak the fd on every error return and
        // hand the client a descriptor the failing ioctl never promised.
        // `req.fence_fd` is written only on the success path.
        //
        // With OUT_FENCE_SYNC_FILE the fd is a sync_file for the submit's
        // DmaFence and is created next to that fence below.
        let efd = crate::syscalls::epoll::sys_eventfd(0, 0);
        if efd > 0x8000_0000_0000_0000 {
            return efd;
        }
        out_fence = OutFence { efd: efd as i32, sync_file: false, handed_over: false };
    }

    if req.size == 0 || req.command == 0 {
        return EINVAL;
    }

    let cmd_len = req.size as usize;
    if !vr_read(req.command, cmd_len) {
        return EFAULT;
    }

    // Copy command payload from userspace straight into the DMA command
    // buffer inside submit_3d (single copy; vr_read below validated it).
    // ponytail: RING_IDX is Venus-only (virgl never sets it) — route such
    // submits to the newest Venus context. A virgl-context mix-up makes the
    // host flag the ring FATAL and Mesa aborts. Plain submits keep the
    // legacy first-context routing untouched.
    // Lock order: the manager lock is only held to *decide*. Creating the
    // implicit context talks to the host and therefore takes
    // GLOBAL_VIRTIO_GPU; holding MANAGER across that would be a MANAGER -> GPU
    // acquisition -- an ABBA cycle against every GPU -> MANAGER path
    // (hostmem_map, attach bookkeeping, the virtio layer's unref detach). So
    // the create is done after the manager guard is dropped.
    let mut create_ctx: Option<(u32, String)> = None;
    let ctx_id = {
        let mut mgr = VIRTGPU_MANAGER.lock();
        if req.flags & VIRTGPU_EXECBUF_RING_IDX != 0 {
            match caller_owns_ctx_for_file(&mgr, me, file_id, true).or_else(|| {
                mgr.contexts
                    .iter()
                    .filter(|(_, c)| c.capset_id == VIRTIO_GPU_CAPSET_VENUS)
                    .map(|(id, _)| *id)
                    .max()
            }) {
                Some(id) => id,
                None => return EINVAL,
            }
        } else {
            // A plain submit belongs to whichever non-Venus context this
            // client already made. Both VIRGL and VIRGL2 count: a client that
            // asked for VIRGL2 through CONTEXT_INIT has a perfectly good
            // context, and matching on VIRGL alone would ignore it and build a
            // second context instead — so the client would keep drawing into a
            // context the host never gave it.
            match caller_owns_ctx_for_file(&mgr, me, file_id, false).or_else(|| {
                mgr.contexts
                    .iter()
                    .filter(|(_, c)| c.capset_id != VIRTIO_GPU_CAPSET_VENUS)
                    .map(|(id, _)| *id)
                    .min()
            }) {
                Some(id) => id,
                // No virgl context yet. Linux creates one implicitly on the
                // first submit, because there is no ioctl a virgl client could
                // use to ask for one: virgl renders through plain
                // RESOURCE_CREATE + EXECBUFFER, whereas Venus asks explicitly
                // with CONTEXT_INIT. So the first non-RING_IDX submit has to
                // bring a context into existence, otherwise the command stream
                // is submitted with a context id the host never heard of and
                // the host answers FATAL.
                None => {
                    let id = mgr.alloc_ctx_id();
                    create_ctx = Some((id, String::from("virgl_context")));
                    id
                }
            }
        }
    };
    let ctx_id = match create_ctx {
        None => ctx_id,
        Some((new_id, name)) => {
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            let Some(g) = gpu.as_mut() else {
                crate::dprintln!("[VIRTGPU] implicit context_create failed (no GPU)");
                return EINVAL;
            };
            if !g.ctx_create(new_id, VIRTIO_GPU_CAPSET_VIRGL as u32, &name) {
                crate::dprintln!("[VIRTGPU] implicit context_create failed");
                return EINVAL;
            }
            // GPU -> MANAGER: the permitted order (see the comment above).
            let mut mgr = VIRTGPU_MANAGER.lock();
            let raced = caller_owns_ctx_for_file(&mgr, me, file_id, false);
            if raced.is_none() {
                mgr.contexts.insert(new_id, VirtgpuContext {
                    ctx_id: new_id,
                    nlen: name.len() as u32,
                    debug_name: name,
                    attached_resources: Vec::new(),
                    capset_id: VIRTIO_GPU_CAPSET_VIRGL,
                    owner_pid: me,
                    // The implicit virgl context is per open file, like
                    // Linux's `virtio_gpu_create_context` on `vfpriv`.
                    owner_file: file_id,
                    // An implicit virgl context has one ring. A virgl
                    // client never sets RING_IDX (upstream: the flag is
                    // for the multi-ring Venus case), so this only has to
                    // be large enough to accept ring 0.
                    num_rings: 1,
                });
                crate::dprintln!("[VIRTGPU] implicit virgl context id={}", new_id);
            }
            drop(mgr);
            match raced {
                // Another submit created the implicit context while the
                // manager lock was dropped. Use theirs and destroy ours
                // rather than leaving two contexts for one client.
                Some(existing) => {
                    g.ctx_destroy(new_id);
                    existing
                }
                None => new_id,
            }
        }
    };

    let ring_idx = if req.flags & VIRTGPU_EXECBUF_RING_IDX != 0 {
        req.ring_idx as u8
    } else {
        0
    };

    // Attach referenced buffer objects to context if needed
    // DIAGNOSTIC: ordered trace of what this submit references, so draw ORDER
    // within a frame is visible. Per-flip aggregates cannot show that a
    // fullscreen wallpaper quad drawn after the status bar covers it. Declared
    // out here because `handles` is consumed inside the block below.
    let mut trace: Vec<(u32, u32, u32, bool)> = Vec::new();
    // Resources referenced by this submit. Collected while the GPU locks are
    // held, but only read after they are dropped -- see the post-lock block.
    let mut touched: Vec<VirtgpuResource3d> = Vec::new();
    // The client-supplied BO handles, kept out here because `handles` is
    // consumed inside the lock block below. Needed after the submit to record
    // which buffers this fence covers for VIRTGPU_WAIT.
    let mut handles_for_fence: Vec<u32> = Vec::new();
    if req.bo_handles != 0 && req.num_bo_handles > 0 {
        let num_bos = req.num_bo_handles as usize;
        // Cap and never panic. `vec![]` panics when the allocation fails, so a
        // large `num_bo_handles` turned an ordinary allocation failure into a
        // kernel panic. Linux uses `kcalloc` here for the same reason: it
        // returns NULL and the ioctl reports -ENOMEM.
        //
        // The cap is ours. A frame references tens of buffer objects; this is
        // far above anything real and exists only to bound the request.
        const MAX_BO_HANDLES: usize = 4096;
        if num_bos > MAX_BO_HANDLES {
            crate::dprintln!(
                "[VIRTGPU] execbuffer: num_bo_handles {} exceeds cap {}",
                num_bos, MAX_BO_HANDLES
            );
            return EINVAL;
        }
        let bo_bytes = num_bos * core::mem::size_of::<u32>();
        // Upstream returns -EFAULT when the buflist copy fails
        // (virtgpu_submit.c:313-317). Skipping the block instead let the submit
        // land with nothing attached and still return success.
        if !vr_read(req.bo_handles, bo_bytes) {
            crate::dprintln!(
                "[VIRTGPU] execbuffer: unreadable bo_handles ptr={:#x} nbo={}",
                req.bo_handles, num_bos
            );
            return EFAULT;
        }
        {
            let mut handles: Vec<u32> = Vec::new();
            if handles.try_reserve_exact(num_bos).is_err() {
                return ENOMEM;
            }
            handles.resize(num_bos, 0);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    req.bo_handles as *const u32,
                    handles.as_mut_ptr(),
                    num_bos,
                );
            }

            // Every bo_handle must be in the calling file's GEM namespace:
            // drm_gem_object_lookup misses -> ENOENT (virtgpu_submit.c).
            // Checked here, before any manager lock is taken -- the reverse
            // (MANAGER -> GLOBAL_DRM) would invert the established order.
            // `file_id == 0` is the kernel-internal pseudo-file and holds
            // everything (same rule as `file_holds_handle`).
            if file_id != 0 {
                let drm = crate::drivers::drm::GLOBAL_DRM.lock();
                let Some(dev) = drm.as_ref() else {
                    return ENOENT;
                };
                for h in handles.iter().copied() {
                    if !dev.file_holds_handle(file_id, h) {
                        crate::dprintln!(
                            "[VIRTGPU] execbuffer references foreign bo={} (nbo={})",
                            h, num_bos
                        );
                        return ENOENT;
                    }
                }
            }

            // REVERTED (was: EXPERIMENT §7, "do NOT send
            // CMD_CTX_ATTACH_RESOURCE per submit").
            //
            // Rationale for the experiment: Linux's
            // virtio_gpu_cmd_ctx_attach_resource has zero call sites in the
            // driver (measured), so we were sending a command the reference
            // implementation never issues, once per referenced BO per submit.
            //
            // RESULT: removing it produces a **completely black screen**. The
            // change is reverted. Linux's DRM-virgl driver and QEMU's virgl
            // implementation are not the same code: QEMU's virglrenderer needs
            // the explicit resource-to-context association, and without it the
            // host rejects the draws while the submit still reports success --
            // the "every command succeeds and nothing appears" shape.
            //
            // So this is a case where matching Linux byte-for-byte is WRONG. The
            // reference driver is not the specification for this host; QEMU's
            // virglrenderer is. Do not remove this again without a QEMU-side
            // measurement showing it is unnecessary.
            // Resolve every handle under the manager lock, then DROP it
            // before attaching: the attach talks to GLOBAL_VIRTIO_GPU, and
            // MANAGER -> GPU is an ABBA cycle against every GPU -> MANAGER
            // path (hostmem_map, the attach bookkeeping below, the virtio
            // layer's unref detach). Validating every handle first also means
            // an unknown handle cannot leave a half-attached context behind.
            let mut resolved: Vec<(u32, VirtgpuResource3d)> = Vec::new();
            if resolved.try_reserve_exact(num_bos).is_err() {
                return ENOMEM;
            }
            {
                let mgr = VIRTGPU_MANAGER.lock();
                for h in handles.iter().copied() {
                    match mgr.resources.get(&h) {
                        Some(res) => resolved.push((h, *res)),
                        None => {
                            // Upstream returns -ENOENT for a handle that is not in
                            // the file's object table (virtgpu_submit.c:319-324).
                            // Reporting success here means every draw referencing
                            // that BO is silently dropped -- the "every command
                            // succeeds and the screen is stale" failure.
                            crate::dprintln!(
                                "[VIRTGPU] execbuffer references unknown bo={} (nbo={})",
                                h, num_bos
                            );
                            return ENOENT;
                        }
                    }
                }
            }
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            if let Some(g) = gpu.as_mut() {
                let mut newly_attached: Vec<u32> = Vec::new();
                for (h, res) in resolved.iter().copied() {
                    // A failed attach means the context does not own this
                    // resource, so every draw referencing it is rejected
                    // host-side while the submit still reports success.
                    // Invisible unless logged, because the result used to be
                    // discarded.
                    if !g.ctx_attach_resource(ctx_id, res.res_id) {
                        crate::dprintln!(
                            "[VIRTGPU] ctx_attach_resource FAILED ctx={} res={} bo={}",
                            ctx_id, res.res_id, h
                        );
                    } else {
                        newly_attached.push(res.res_id);
                    }
                    // DIAGNOSTIC: record that this submit draws into `res_id`.
                    //
                    // Measured motivation: every flip is preceded by 5
                    // submits / 21260 bytes and the work is *identical* for
                    // both scanout rids, yet one buffer presents black. Equal
                    // submit counts do not prove equal draw targets -- this
                    // records which resources the command stream actually
                    // references, which is the one thing that distinguishes
                    // "both buffers are drawn" from "only the first one is".
                    //
                    // `res_is_scanout_sized` takes GLOBAL_DRM, so it is not
                    // called here: that would be the reverse of
                    // handle_set_crtc / handle_destroy_dumb (GLOBAL_DRM then
                    // GLOBAL_VIRTIO_GPU) -- an ABBA cycle between two
                    // SpinLocks (whose lock() is cli()), so the loser spins
                    // forever with interrupts off. The flag is pure
                    // diagnostics, so the resources are collected here and
                    // the flag computed once the lock is released.
                    touched.push(res);
                    handles_for_fence.push(h);
                    trace.push((res.res_id, res.width, res.height, false));
                }
                // Record the attaches the host now holds: a context keeps a
                // host-side reference per attached resource, so RESOURCE_UNREF
                // alone cannot free one. `destroy_context` and resource
                // teardown need this list to detach first. Taken after the
                // attach loop, manager lock only (GPU -> MANAGER, AGENTS §1).
                if !newly_attached.is_empty() {
                    let mut mgr = VIRTGPU_MANAGER.lock();
                    for rid in newly_attached {
                        mgr.record_attach(ctx_id, rid);
                        // The context that attached the resource is the one
                        // the host now holds it in, so it is the context the
                        // 3D transfer commands must name (ctx 0 never names
                        // one: ids start at 1). A resource shared between two
                        // contexts keeps the last attach -- both ids are
                        // host-valid, and the transfer names one of them.
                        if let Some(r) = mgr.resources.values_mut().find(|r| r.res_id == rid) {
                            r.ctx_id = ctx_id;
                        }
                    }
                }
            }
        }
    }
    // Both locks are released by now. `res_is_scanout_sized` takes GLOBAL_DRM,
    // and calling it while GLOBAL_VIRTIO_GPU/VIRTGPU_MANAGER were held was the
    // reverse of handle_set_crtc/handle_destroy_dumb (DRM then GPU) -- an ABBA
    // deadlock between two cli()-taking SpinLocks (AGENTS.md §1).
    {
        let mut flags: Vec<bool> = Vec::new();
        flags
            .try_reserve_exact(touched.len())
            .map(|_| ())
            .unwrap_or_else(|_| ()); // diagnostics only; never fatal
        for res in touched.iter() {
            flags.push(crate::drivers::drm::res_is_scanout_sized(res));
        }
        for (i, f) in flags.iter().enumerate() {
            if i < trace.len() {
                trace[i].3 = *f;
            }
        }
    }

    // Parse the in/out syncobj arrays. Upstream does this before touching the
    // command buffer (virtgpu_submit.c:91-158 for in, :190-245 for post-deps)
    // and both were previously ignored here entirely: `num_out_syncobjs` was
    // read only as a boolean for fence allocation.
    //
    // Consequences of ignoring them, both real:
    //   * out-syncobjs were never signalled, so a client that waits on one
    //     blocks forever -- an ioctl that returned success and then hung.
    //   * in-syncobjs were never waited on, so the GPU rendered into buffers a
    //     previous frame was still reading: silent corruption.
    let stride = req.syncobj_stride;
    let in_syncobjs = match read_syncobjs(req.in_syncobjs, req.num_in_syncobjs, stride) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Resolve out-syncobjs now, while the caller's file table is at hand: the
    // completion path (tick reaper) keeps the object references in
    // PendingFence and has no file context to resolve handles with later.
    let out_syncobjs = match read_syncobjs(req.out_syncobjs, req.num_out_syncobjs, stride) {
        Ok(v) => match resolve_out_syncobjs(&v, file_id) {
            Ok(r) => r,
            Err(e) => return e,
        },
        Err(e) => return e,
    };
    if !in_syncobjs.is_empty() || !out_syncobjs.is_empty() {
        crate::dprintln!(
            "[VIRTGPU] execbuffer syncobjs in={} out={} stride={}",
            in_syncobjs.len(),
            out_syncobjs.len(),
            stride
        );
    }
    // In-dependencies WAIT; they are never refused. Linux parses deps in
    // virtio_gpu_parse_deps (virtgpu_submit.c:89-158) and waits at the end of
    // the submission path (:521-524). Both waits park (bounded slices, no
    // IRQ-masked spin) and report the Linux errno on timeout/signal. EBUSY is
    // not returned here: execbuffer has no non-blocking mode.
    //
    // No lock is held here, so parking cannot invert against
    // GLOBAL_VIRTIO_GPU, VIRTGPU_MANAGER or SCHEDULER (AGENTS.md §1).
    if !in_syncobjs.is_empty() {
        let rc = crate::drivers::drm::virtgpu_submit::wait_in_syncobjs(
            &in_syncobjs,
            file_id,
            crate::drivers::drm::virtgpu_submit::FENCE_WAIT_TIMEOUT_MS,
            true,
        );
        if rc != 0 {
            return rc;
        }
    }
    if req.flags & VIRTGPU_EXECBUF_FENCE_FD_IN != 0 {
        // `req.fence_fd` is still the client's *input* fd here: the out-fence
        // is written into it only on the success path at the end.
        let rc = crate::drivers::drm::virtgpu_submit::wait_in_fence_fd(
            req.fence_fd,
            crate::drivers::drm::virtgpu_submit::FENCE_WAIT_TIMEOUT_MS,
        );
        if rc != 0 {
            return rc;
        }
    }

    // Steps 1+2: request a real fence on every submit and signal the out-fence
    // only when the host actually reports it complete.
        //
        // Previously we passed `None` and signalled the eventfd unconditionally
        // right after the synchronous wait. That signalled "done" meaning "the
        // host took the command off the ring", not "the work finished" — which
        // is the completion guarantee Linux gives via a fence (virtgpu_vq.c:303,
        // measured working on this host, docs/virgl-vs-linux.md §17).
        //
        // The eventfd is signalled *only* when `resp.flags` carries
        // VIRTIO_GPU_FLAG_FENCE, i.e. when the host says the work is done. If the
        // host ignores the request we log and do not signal, because signalling
        // an eventfd for work that may still be running is the exact "looks like
        // success" failure the DRM ABI work was about.
    // Upstream's rule (virtio_gpu_submit / virtgpu_submit.c), not just the
    // out-fence bit: a submit needs a fence if the client asked for one OR
    // handed us anything whose completion it will wait on -- out syncobjs, BO
    // handles, or an eventfd. `needs_fence` states that once.
    //
    // `drm_fence_event` is NOT "the client passed an fd". Upstream computes it as
    // (virtgpu_submit.c:404-409):
    //
    //   if ((exbuf->flags & VIRTGPU_EXECBUF_RING_IDX) &&
    //       (vfpriv->ring_idx_mask & BIT_ULL(ring_idx)))
    //           drm_fence_event = true;
    //
    // i.e. it means "this ring is pollable, so completion arrives as a
    // VIRTGPU_EVENT_FENCE_SIGNALED event". It has nothing to do with
    // `exbuf->fence_fd`, which is the *input* fence.
    //
    // Passing `req.fence_fd >= 0` here meant a client that set only
    // VIRTGPU_EXECBUF_FENCE_FD_IN got a fence allocated, and `release_fence`
    // then signalled `req.fence_fd` -- the client's input fence -- telling it
    // its dependency was satisfied while the work was still running. We
    // advertise no pollable rings, so this is unconditionally false.
    let drm_fence_event = (req.flags & VIRTGPU_EXECBUF_RING_IDX) != 0;
    let want_fence = crate::drivers::drm::virtgpu_submit::needs_fence(
        req.flags,
        req.num_out_syncobjs,
        req.num_bo_handles,
        drm_fence_event,
    );
    let my_fence_id = if want_fence {
        Some(crate::drivers::drm::virtgpu_fence::alloc_fence_id())
    } else {
        None
    };

    // Record which buffers this fence covers, so `VIRTGPU_WAIT` can answer
    // about the object asked for rather than about the whole process. Done
    // after the fence is tracked (release_fence inserts it lazily), and using
    // `bo_handle` -- the value the client passed -- because that is what
    // `drm_virtgpu_3d_wait.handle` names.
    if let Some(fid) = my_fence_id {
        // Implicit sync: one completion fence, attached to every BO this
        // submit drew into. Created before submission and signalled only on
        // host-confirmed completion (`release_fence`), so a consumer can wait
        // on work that is still in flight -- Linux's
        // virtio_gpu_array_add_fence at submit time (virtgpu_vq.c:348-355).
        let dma_fence =
            alloc::sync::Arc::new(crate::drivers::linuxkpi::fence::DmaFence::new());
        // Out-fence export (OUT_FENCE_SYNC_FILE): the same DmaFence the
        // reservation objects get, wrapped in a sync_file fd. The fd is owned
        // by `out_fence` until the ioctl succeeds, exactly like the eventfd.
        if OUT_FENCE_SYNC_FILE && out_fence.efd < 0 {
            match crate::drivers::drm::sync_file::create_fd(dma_fence.clone(), true) {
                Ok(fd) => {
                    out_fence = OutFence { efd: fd, sync_file: true, handed_over: false }
                }
                Err(e) => return e,
            }
        }
        {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            if let Some(dev) = drm.as_mut() {
                dev.resv_attach(
                    &handles_for_fence,
                    fid,
                    dma_fence.clone(),
                    crate::drivers::drm::resv::DmaResvUsage::Write,
                );
            }
        }
        // Pre-register BEFORE submitting: the tick reaper may retire this
        // submit (and raise the fence) before any post-submit bookkeeping
        // could insert the entry lazily.
        PENDING_FENCES.lock().push(PendingFence {
            id: fid,
            efd: out_fence.signal_efd(),
            dma_fence: Some(dma_fence),
            out_syncobjs: out_syncobjs.clone(),
            res_ids: handles_for_fence.clone(),
            ctx_id,
            ring_idx,
        });
    }

    // Completion wakeup: drain whatever the host has already finished before
    // allocating a descriptor head (docs/virgl-vs-linux.md 54).
    //
    // Doing this here, while the path is still synchronous, is deliberate: it
    // exercises the mechanism against real traffic and makes it measurable
    // BEFORE any caller stops waiting. The previous attempt failed because the
    // reaper only ran on a ~10s timer tick, so 16 slots were exhausted in about
    // a second and every submit failed.
    reap_before_submit();

    // Async submit (Linux shape): queue the command and let the tick
    // reaper retire it; completion is observed below by parking WITHOUT
    // the GPU lock (previously a spin-wait in submit_3d timed out under
    // emulation on large submits and cascaded EINVAL into the client).
    crate::drivers::drm::diag_trace_submit(&trace, cmd_len as u64);
    let mut direct_head: Option<u16> = None;
    let mut deferred = false;
    let mut defer_rejected = false;
    let mut sync_result: Option<(bool, Option<u64>)> = None;
    {
        // Slot state is an *owner* id now, not a boolean: two distinct
        // contexts can hash to the same CTX_BUSY slot (ctx ids are global and
        // monotonic for the whole boot), and a bare flag would let a
        // colliding context believe it owns the slot -- or let one context's
        // retire clear another's in-flight mark.
        let owner = ctx_owner(ctx_id);
        // A context with a submit already queued must not jump ahead of it:
        // the host executes a context's commands in submission order, so a
        // direct or synchronous submit issued while an earlier one sits in
        // DEFERRED would reorder the client's work. (The check races a drain
        // that has just taken the item out; that residual window is
        // documented in EXECBUF-HANG-IMPL.md.)
        let queued = ctx_has_deferred(ctx_id);
        // The async/parked path needs a fence to park on and a free slot.
        // A slot owned by a *different* context is a hash collision, not our
        // own in-flight work: such a submit must not be deferred behind it
        // (unbounded) and instead takes the synchronous path below.
        let mut head_exhausted = false;
        if my_fence_id.is_some() && owner == 0 && !queued {
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            // Claim is a CAS, so two submitters racing this check cannot both
            // win the slot. The device lock still serialises the queue push.
            if ctx_try_claim_free(ctx_id) {
                match gpu.as_mut() {
                    Some(g) => match g.submit_3d_async(
                        ctx_id,
                        ring_idx,
                        req.command,
                        cmd_len,
                        my_fence_id,
                    ) {
                        Some(h) => {
                            direct_head = Some(h);
                        }
                        None => {
                            // Nothing was queued: release the claim so this
                            // context is not marked busy forever, and let the
                            // deferred path retry on a later tick.
                            ctx_release(ctx_id);
                            head_exhausted = true;
                        }
                    },
                    None => ctx_release(ctx_id),
                }
            }
        }
        let pushed = direct_head.is_some();
        if !pushed && my_fence_id.is_some() {
            // Defer only behind this context's own in-flight submit (or
            // when no descriptor head was available -- the drain retries).
            // The command must be copied: req.command is a user pointer
            // that may not outlive this ioctl.
            let own = ctx_owner(ctx_id);
            let may_defer = own == ctx_id || (own == 0 && head_exhausted) || queued;
            if may_defer {
                if let Some(mut dmabuf) = crate::drivers::virtio::DmaBuf::new(cmd_len) {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            req.command as *const u8,
                            dmabuf.as_mut_ptr(),
                            cmd_len,
                        );
                    }
                    let mut d = DEFERRED.lock();
                    // Bounded: behind a wedged context every later submit
                    // would otherwise queue here for the life of the boot.
                    if d.len() < MAX_DEFERRED {
                        d.push(DeferredSubmit {
                            ctx_id,
                            ring_idx,
                            cmd: dmabuf,
                            cmd_len,
                            fence_id: my_fence_id,
                        });
                        deferred = true;
                    } else {
                        defer_rejected = true;
                    }
                }
            }
        }
        if !pushed && !deferred && !defer_rejected {
            // Synchronous fallback (spin): no fence to park on, a slot
            // collision, or the deferred copy could not be allocated.
            // Semantics unchanged from the pre-async path.
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            sync_result = Some(match gpu.as_mut() {
                Some(g) => g.submit_3d(ctx_id, ring_idx, req.command, cmd_len, my_fence_id),
                None => (false, None),
            });
        }
        // DIAGNOSTIC: count the submit even when it fails, so "the
        // compositor submitted nothing" stays distinguishable from "the
        // compositor submitted and the host refused it".
        crate::drivers::drm::diag_note_submit(cmd_len as u64);
    }
    if defer_rejected {
        // The deferred queue is full (bounded growth). Fail fast instead of
        // queueing work that could never be distinguished from a hang, and
        // disarm the pre-registered fence first: the OutFence guard closes
        // the eventfd on return, so a late completion must not signal the
        // freed descriptor number. The entry stays (like the sync-failure
        // path) so a same-context completion can still clear it.
        if let Some(fid) = my_fence_id {
            note_fence_unsignalled(fid, out_fence.fd());
        }
        crate::dprintln!(
            "[defer] queue full ({}); rejecting submit ctx={} fid={:?}",
            MAX_DEFERRED,
            ctx_id,
            my_fence_id
        );
        return EBUSY;
    }
    let async_parked = direct_head.is_some() || deferred;
    if async_parked {
        // Parked completion: the tick/opportunistic reaper retires the
        // command, raises the fence + out-syncobjs on confirmation (or
        // records unconfirmed/failed), and wakes us -- all without the
        // GPU lock held. On failure the ioctl fails exactly as the old
        // synchronous path did.
        let fid = my_fence_id.unwrap_or(0);
        if !wait_for_fence_outcome(fid) {
            crate::dprintln!("[VIRTGPU] execbuffer async submit failed size={}", cmd_len);
            return EINVAL;
        }
    } else {
    let (ok, host_fenced) = sync_result.unwrap_or((false, None));

    // `submit_3d` is synchronous: `queue.wait_for(head)` blocks until the host
    // completes this command and, when the fence flag was requested, returns the
    // host's confirmed fence id in `host_fenced`. That synchronous completion IS
    // the fence wait (matching Linux's `virtio_gpu_submit` →
    // `virtio_gpu_fence_event_process`), and it is what guarantees the client
    // cannot sample textures before the GPU has finished writing them (the
    // titlebar-noise failure mode). No additional wait-loop belongs here: a
    // fence only ever appears in `PENDING_FENCES` as *outstanding* work, is
    // pre-registered before the submit (and only re-inserted while still
    // outstanding), and is removed on completion — so polling for its presence
    // is not a completion signal, and it would stall every fenced submit for
    // the full bounded window.

    if !ok {
        crate::dprintln!("[VIRTGPU] execbuffer submit_3d failed size={}", cmd_len);
        // The pre-registered fence will never be confirmed by this ioctl's
        // own accounting: the submit did not complete. Move it to the
        // unsignalled table so (a) VIRTGPU_WAIT stays truthful about work the
        // host may still be running, and (b) a late host response cannot
        // resurrect the entry and raise the eventfd this failing ioctl is
        // about to close (the fd number would be free for reuse).
        if let Some(id) = my_fence_id {
            note_fence_unsignalled(id, out_fence.fd());
        }
        return EINVAL;
    }

    // Raise the out-fence, but only once the host has *confirmed* completion via
    // VIRTIO_GPU_FLAG_FENCE. Signalling unconditionally would mean "the host took
    // the command", not "the work is done" -- the client would then act on a
    // frame the GPU has not finished rendering.
    //
    // `release_fence` performs Linux's cascade (virtgpu_fence.c:124-141): a
    // signalled fence implies every *earlier* fence in the same context is also
    // complete, because GPU work retires in order.
    if want_fence {
        let id = my_fence_id.unwrap_or(0);
        match host_fenced {
            Some(sig) => {
                // Raises the eventfd of this fence and every earlier pending
                // one, and signals the out-syncobjs of that same cascade
                // (upstream virtio_gpu_process_post_deps ->
                // drm_syncobj_add_point, virtgpu_submit.c:260-268). Only on
                // the confirmed-completion path: signalling on "host took the
                // command" would tell the client the GPU is done when it is
                // not. The cascade's out-syncobjs are signalled inside
                // release_fence exactly once, so they are not repeated here.
                let raised = release_fence(sig, id, out_fence.signal_efd(), Some((ctx_id, ring_idx)));
                if crate::drivers::drm::trace() {
                    crate::dprintln!(
                        "[VIRTGPU] fence {sig} signalled by host; raised {raised} out-fence(s) for fd={}",
                        out_fence.fd()
                    );
                }
            }
            None => {
                // Host ignored the request. Do NOT signal: a client waiting on
                // this fd would otherwise believe the frame is ready when it may
                // not be. Record it as un-signalled so VIRTGPU_WAIT can report
                // -EBUSY rather than claiming success.
                note_fence_unsignalled(id, out_fence.fd());
                crate::dprintln!(
                    "[VIRTGPU] WARN: host did not signal fence {id}; out-fence fd={} left unraised",
                    out_fence.fd()
                );
                // Out-syncobjs are deliberately left unsignalled too. A client
                // waiting on one stays blocked, which is the honest outcome:
                // the work genuinely has no confirmed completion.
            }
        }
    }
    } // sync fallback (async path already raised/recorded the fence above)

    // Hand the out-fence fd to the client only now, once the submit has
    // succeeded -- upstream's `virtio_gpu_install_out_fence_fd()`, likewise
    // called after `virtio_gpu_submit()` (virtgpu_submit.c:544-547). On every
    // earlier return the guard closes it instead, so a failed ioctl never
    // publishes a descriptor and never leaks one.
    if out_fence.efd >= 0 {
        req.fence_fd = out_fence.efd;
        out_fence.handed_over = true;
    }

    0
}

/// One fence a client is waiting on.
#[derive(Clone)]
struct PendingFence {
    id: u64,
    efd: i32,
    /// Reservation-object completion for this submit. Shared with every
    /// `DmaResv` entry the submit attached to (one per BO); signalled once
    /// by the completion path. `None` for entries recreated without one.
    dma_fence: Option<alloc::sync::Arc<crate::drivers::linuxkpi::fence::DmaFence>>,
    /// Out-syncobjs to signal when this fence raises (async path). Objects are
    /// resolved at submit time, so completion needs no file context.
    out_syncobjs: alloc::vec::Vec<OutSyncobj>,
    /// The BO handles this submit drew into.
    ///
    /// Upstream `VIRTGPU_WAIT` waits on *that object's* `dma_resv`
    /// (`virtgpu_ioctl.c:397-410`), so the answer is per-resource. Without this
    /// the answer was per-process: any outstanding fence made every handle
    /// report `-EBUSY`, including a buffer with no work in flight at all.
    /// Empty means the submit referenced no BOs (the only producer is
    /// execbuffer, whose list is exactly `bo_handles`), so it cannot make a
    /// specific handle busy.
    res_ids: alloc::vec::Vec<u32>,
    /// Context and ring this fence belongs to. Completions retire in order
    /// *within* a fence context, so a cascade may only imply fences with the
    /// same `(ctx_id, ring_idx)` are complete -- the per-ring analogue of
    /// Linux's `fence->context` check (`virtgpu_fence.c:146-152`). Without it a
    /// completion on one ring raised another ring's fences early (§5 B3).
    ctx_id: u32,
    ring_idx: u8,
}

/// Outstanding fences, in ascending id order.
///
///
/// Leaf lock: taken only to inspect or mutate this table, never held across a
/// queue operation, a `GLOBAL_VIRTIO_GPU` acquisition, or any userspace access.
/// That keeps it out of the lock-ordering chain in AGENTS.md §1 entirely.
static PENDING_FENCES: SpinLock<alloc::vec::Vec<PendingFence>> = SpinLock::new(alloc::vec::Vec::new());

/// A fence whose id we requested and the host never confirmed.
///
/// Carries the same scope and BO association as the pending entry it came from:
/// `VIRTGPU_WAIT` must answer about the object asked for, and a later
/// completion on the *same* context/ring is what resolves it.
struct UnsignalledFence {
    id: u64,
    ctx_id: u32,
    ring_idx: u8,
    res_ids: alloc::vec::Vec<u32>,
    /// Completion fence moved from the abandoned `PendingFence`. Signalled
    /// only when a later completion in the same context clears this entry
    /// (never at abandon: the work may still be running).
    dma_fence: Option<alloc::sync::Arc<crate::drivers::linuxkpi::fence::DmaFence>>,
}

/// Fences whose id we requested and the host never confirmed.
static UNSIGNALLED_FENCES: SpinLock<alloc::vec::Vec<UnsignalledFence>> =
    SpinLock::new(alloc::vec::Vec::new());

/// Resolved outcomes for fences an execbuffer thread is parked on:
/// `(fence_id, host_accepted_the_command)`. Inserted by the reaper BEFORE
/// the pending entry is dropped, so a waiter that wakes (or re-checks in
/// the park branch) always finds its outcome; the waiter consumes/removes
/// its own entry. `false` = host rejected the submit (ioctl returns
/// EINVAL, matching the old synchronous path); `true` for both confirmed
/// and unconfirmed-but-accepted responses (the fence fd/syncobjs are
/// still only signalled on confirmation, as before).
static FENCE_OUTCOMES: SpinLock<alloc::vec::Vec<(u64, bool)>> = SpinLock::new(alloc::vec::Vec::new());

fn record_fence_outcome(id: u64, ok: bool) {
    if id == 0 {
        return;
    }
    let mut outcomes = FENCE_OUTCOMES.lock();
    if !outcomes.iter().any(|(f, _)| *f == id) {
        outcomes.push((id, ok));
    }
}

fn take_fence_outcome(id: u64) -> Option<bool> {
    let mut outcomes = FENCE_OUTCOMES.lock();
    let pos = outcomes.iter().position(|(f, _)| *f == id)?;
    Some(outcomes.remove(pos).1)
}

fn fence_is_pending(id: u64) -> bool {
    PENDING_FENCES.lock().iter().any(|p| p.id == id)
}

fn fence_is_unsignalled(id: u64) -> bool {
    UNSIGNALLED_FENCES.lock().iter().any(|u| u.id == id)
}

/// Park-branch recheck: true once this fence has resolved. Try-locks only
/// (the park branch runs in interrupt context under SCHEDULER): a contended
/// leaf lock reads as "not resolved yet" and the waker re-runs after we
/// queue, so no wakeup is lost.
pub(crate) fn fence_resolved_try(id: u64) -> bool {
    if let Some(outcomes) = FENCE_OUTCOMES.try_lock() {
        if outcomes.iter().any(|(f, _)| *f == id) {
            return true;
        }
    } else {
        return false;
    }
    match PENDING_FENCES.try_lock() {
        Some(pending) => !pending.iter().any(|p| p.id == id),
        None => false,
    }
}

/// Give up on a timed-out fence.
///
/// The eventfd and out-syncobjs are dropped: the failing ioctl is about to
/// close the fd, and a late completion must not signal a descriptor number the
/// client may since have reused. The fence's scope/BO association moves to the
/// unsignalled table instead of leaving a permanently pending entry -- so
/// `VIRTGPU_WAIT` stays truthful about exactly those buffers, and a later
/// completion in the same context clears it (the `release_fence` retain).
fn abandon_fence(id: u64) {
    // A submit still queued behind this fence must not run later: the ioctl
    // has failed and the client's fence fd is about to be closed. The drain
    // re-checks liveness before submitting too, so this retain and that check
    // together close the race where the drain already took the item.
    DEFERRED.lock().retain(|d| d.fence_id != Some(id));
    let found = {
        let mut pending = PENDING_FENCES.lock();
        let found = pending
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p.ctx_id, p.ring_idx, p.res_ids.clone(), p.dma_fence.clone()));
        pending.retain(|p| p.id != id);
        found
    };
    let Some((ctx_id, ring_idx, res_ids, dma_fence)) = found else {
        return;
    };
    let mut un = UNSIGNALLED_FENCES.lock();
    if !un.iter().any(|u| u.id == id) {
        un.push(UnsignalledFence {
            id,
            ctx_id,
            ring_idx,
            res_ids,
            dma_fence,
        });
    }
}

/// One park slice of an execbuffer fence wait, in TICKS (~1 ms each).
///
/// The wait's real deadline is 30 s, but its expiry is serviced by CPU0's
/// timer wheel / the idle loop's `wake_expired_waiters`, and a busy system
/// can delay both. Each park is therefore bounded by a slice: every wake
/// re-checks the real deadline itself, so a delayed or lost full-deadline
/// service can extend the wait by at most one slice, not indefinitely.
const FENCE_WAIT_SLICE_TICKS: u64 = 100;

/// Park (without the GPU lock) until the reaper resolves `fid`.
/// Returns the host outcome: true = command accepted by the host,
/// false = rejected or timed out.
fn wait_for_fence_outcome(fid: u64) -> bool {
    // TEMP-DIAG: rate-limited park trace (remove with the other submit traces).
    {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 40 || n % 1000 == 0 {
            crate::dprintln!("[vfence] park fid={} n={}", fid, n);
        }
    }
    let pid = crate::tasks::get_current_pid();
    let deadline: u64 = (crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64)
        .saturating_add(30_000); // ~30 s at the 1 ms tick; a wedged host must not hang the submitter forever
    loop {
        // Opportunistic reap: completes this fence without waiting for
        // the next tick, and is a no-op (try_lock) if the tick reaper on
        // another CPU is already running.
        reap_gpu_fences();
        if let Some(ok) = take_fence_outcome(fid) {
            return ok;
        }
        if !fence_is_pending(fid) {
            // Pending vanished with no outcome recorded: the confirmed
            // cascade removes entries only alongside an outcome, so this
            // is the tiny window in `release_fence` -- or an unsignalled
            // resolution whose outcome a racing loop already consumed.
            // Unsignalled-without-outcome means rejected/unconfirmed;
            // distinguish via the unsignalled list.
            let ok = !fence_is_unsignalled(fid);
            crate::dprintln!("[vfence] resolved-no-outcome fid={} ok={}", fid, ok);
            return ok;
        }
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        if now >= deadline {
            // Close the race with the reaper: an outcome recorded between
            // the check above and here is still ours to take; only then
            // abandon the fence.
            if let Some(ok) = take_fence_outcome(fid) {
                return ok;
            }
            crate::dprintln!("[vfence] TIMEOUT fid={} pid={}", fid, pid);
            // Never leave a pending entry whose eventfd the failing ioctl is
            // about to close, and never lose the buffer association the way a
            // plain detach did: move it to the unsignalled table (§5 B11).
            abandon_fence(fid);
            return false;
        }
        // Sleep in slices: the park deadline is the earlier of the next
        // slice boundary and the real deadline, so this loop re-checks the
        // deadline even when nothing services the full 30 s one.
        let slice_deadline = now.saturating_add(FENCE_WAIT_SLICE_TICKS).min(deadline);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::VirtgpuFence {
            fence_id: fid,
            deadline: slice_deadline,
            pid,
        });
    }
}

/// Poll the control queue for completed commands and raise their fences.
///
/// The reaper half of the async path. Called from the timer tick, never from a
/// syscall, so no caller blocks in interrupt-masked context. Linux does the same
/// work in `virtio_gpu_dequeue_ctrl_func`, walking a `reclaim_list` and calling
/// each entry's `resp_cb`, woken by `wake_up(&vgdev->ctrlq.ack_queue)`.
///
/// Today every command has already been waited for by its own submitter, so this
/// normally finds nothing -- which is exactly what makes it safe to add now:
/// it becomes load-bearing only when step 3 stops the submitters waiting.
/// A submit that could not be issued yet because its context is busy.
///
/// The command is already copied into `cmd` (a kernel DMA buffer). It **must**
/// be: `req.command` is a user pointer, and a deferred submit outlives the
/// ioctl, so the client could otherwise unmap or rewrite it in between.
pub struct DeferredSubmit {
    pub ctx_id: u32,
    pub ring_idx: u8,
    pub cmd: crate::drivers::virtio::DmaBuf,
    pub cmd_len: usize,
    pub fence_id: Option<u64>,
}

/// Contexts with a submit still in flight.
///
/// One slot per `ctx_id % MAX_CTX`. Context ids are global and monotonic for
/// the whole boot, so indexing by the raw id silently disabled the async and
/// deferred paths after the 16th context ever created (`ctx_slot` returned
/// `None`, forcing every later submit onto the synchronous spin).
///
/// A slot stores the *owning* context id, not a boolean (0 = free; context
/// ids start at 1). Hashing means two contexts can share a slot, so only the
/// owner may clear it, and a non-owner that finds it taken must not defer
/// behind it -- it takes the synchronous path instead.
const MAX_CTX: usize = 16;
static CTX_BUSY: [core::sync::atomic::AtomicU32; MAX_CTX] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_CTX];

/// Upper bound on queued deferred submits.
///
/// Each entry holds one execbuffer's copied command buffer; behind a wedged
/// context they would otherwise accumulate for the life of the boot. At the
/// bound the submit is rejected with EBUSY (visible to the client) instead of
/// growing without bound.
const MAX_DEFERRED: usize = 16;

/// Submits waiting for their context to go idle.
///
/// Leaf lock, like `PENDING_FENCES`: never held across a `GLOBAL_VIRTIO_GPU`
/// acquisition or any userspace access. Items are moved out and the lock
/// dropped before anything is submitted, which keeps it out of the ordering
/// chain in AGENTS.md 1 entirely.
static DEFERRED: SpinLock<alloc::vec::Vec<DeferredSubmit>> = SpinLock::new(alloc::vec::Vec::new());

/// Hashed busy slot for a context. `None` for id 0, which is not a context
/// (ids start at 1) and doubles as the free marker.
fn ctx_slot(ctx_id: u32) -> Option<usize> {
    if ctx_id == 0 {
        return None;
    }
    Some(ctx_id as usize % MAX_CTX)
}

/// The context currently owning `ctx_id`'s hashed slot (0 = free).
fn ctx_owner(ctx_id: u32) -> u32 {
    ctx_slot(ctx_id)
        .map(|s| CTX_BUSY[s].load(core::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0)
}

/// Claim `ctx_id`'s slot iff it is free. The CAS is the ownership gate: with
/// hashing, a plain store could overwrite another context's mark.
fn ctx_try_claim_free(ctx_id: u32) -> bool {
    match ctx_slot(ctx_id) {
        Some(slot) => CTX_BUSY[slot]
            .compare_exchange(
                0,
                ctx_id,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_ok(),
        None => false,
    }
}

/// Release `ctx_id`'s slot, but only if this context still owns it: a
/// colliding context's retire must never clear someone else's mark.
fn ctx_release(ctx_id: u32) {
    if let Some(slot) = ctx_slot(ctx_id) {
        let _ = CTX_BUSY[slot].compare_exchange(
            ctx_id,
            0,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// True if `ctx_id` already has a submit queued in `DEFERRED`.
fn ctx_has_deferred(ctx_id: u32) -> bool {
    DEFERRED.lock().iter().any(|d| d.ctx_id == ctx_id)
}

/// Issue submits whose context has gone idle.
///
/// Called from the timer tick immediately after `reap_gpu_fences`, which is what
/// marks contexts idle. This is the whole of the "workqueue": there is no thread
/// pool, because the 1ms tick already gives us a context that can observe
/// completions.
pub fn drain_deferred_submits() {
    // A frozen device must not run queued work: the host is gone until the
    // resume path replays it (see pm_freeze/pm_restore).
    if PM_FROZEN.load(Ordering::Acquire) {
        return;
    }
    let mut pending: alloc::vec::Vec<DeferredSubmit> = {
        let Some(mut d) = DEFERRED.try_lock() else { return; };
        if d.is_empty() {
            return;
        }
        core::mem::take(&mut *d)
    };

    let mut still_busy = alloc::vec::Vec::new();
    let mut issued = 0u32;
    let mut stale = 0u32;
    for item in pending.drain(..) {
        // A fence abandoned by its waiter (timeout) must not be submitted
        // later: the ioctl already failed and the client's fence fd is gone.
        // This re-check (not only abandon's retain) closes the race where the
        // drain had already taken the item when the waiter gave up.
        if let Some(fid) = item.fence_id {
            if fence_is_unsignalled(fid) {
                stale += 1;
                continue;
            }
        }
        if ctx_slot(item.ctx_id).is_none() {
            continue; // no such context; drop
        }
        // Claim only a free slot. A slot owned by this context means its
        // previous head is still in flight; owned by another context is a hash
        // collision. Both requeue -- the waiter's 30 s deadline bounds it.
        if !ctx_try_claim_free(item.ctx_id) {
            still_busy.push(item);
            continue;
        }
        let src = item.cmd.virt_addr().0;
        let head = {
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            match gpu.as_mut() {
                Some(g) => g.submit_3d_async(
                    item.ctx_id,
                    item.ring_idx,
                    src,
                    item.cmd_len,
                    item.fence_id,
                ),
                None => None,
            }
        };
        match head {
            Some(_) => issued += 1,
            None => {
                // Could not queue (no descriptor slot). Release the mark and put
                // it back so the next tick retries rather than dropping work the
                // client believes was accepted.
                ctx_release(item.ctx_id);
                if let Some(id) = item.fence_id {
                    crate::dprintln!("[defer] re-queueing submit for ctx {}", id);
                }
                still_busy.push(item);
            }
        }
    }

    if !still_busy.is_empty() {
        let mut d = DEFERRED.lock();
        d.append(&mut still_busy);
    }
    if issued > 0 || stale > 0 {
        crate::dprintln!(
            "[defer] issued {} deferred submit(s), {} stale dropped, {} still queued",
            issued,
            stale,
            {
                let d = DEFERRED.lock();
                d.len()
            }
        );
    }
}

pub fn reap_gpu_fences() {
    // No completions can arrive while the device is suspended, and touching
    // the host queue in that state is what a PM core exists to prevent.
    if PM_FROZEN.load(Ordering::Acquire) {
        return;
    }
    // Called every 1ms from the timer tick. Bail out before touching
    // `GLOBAL_VIRTIO_GPU` when nothing is outstanding -- otherwise this would
    // serialise against the compositor's flip path a thousand times a second.
    // `any_inflight()` is a relaxed load of one word and takes no lock.
    if !crate::drivers::virtio::gpu::any_inflight() {
        return;
    }
    let mut ids: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    let mut unconfirmed: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    let mut failed: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    let mut ctxs: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    {
        let mut gpu = match GLOBAL_VIRTIO_GPU.try_lock() {
            Some(g) => g,
            None => return,
        };
        match gpu.as_mut() {
            Some(g) => g.reap_all_completions(&mut ids, &mut unconfirmed, &mut failed, &mut ctxs),
            None => return,
        }
    }
    // Release the contexts whose submits have now retired. This is what lets a
    // submit deferred behind them run -- see drain_deferred_submits. Ownership
    // is checked by ctx_release: a hashed slot shared with another context is
    // only freed by the context that actually held the in-flight head.
    for ctx in ctxs {
        ctx_release(ctx);
    }
    // Raise outside the device lock. Each id cascades: raising it also raises
    // every earlier pending fence **of the same fence context**, exactly as
    // virtio_gpu_fence_event_process does (it skips fences from another
    // context, virtgpu_fence.c:146-152). `release_fence` signals each cascade
    // entry's out-syncobjs itself, so they are neither collected nor signalled
    // here -- that split is what made a double signal possible.
    for id in ids {
        // Outcomes first (before release_fence drops the pending entries):
        // every waiter in this context's cascade set resolves successfully.
        // Scoped by the completed fence's own (ctx, ring): a completion on one
        // ring must not resolve another ring's waiters (§5 B3).
        //
        // No pending entry means no waiter owns this id any more (abandoned on
        // timeout, or already resolved by an earlier cascade in this same
        // list): recording an outcome here would leave an entry nothing ever
        // consumes, growing the table for the life of the boot.
        let (scope, cascade): (Option<(u32, u8)>, alloc::vec::Vec<u64>) = {
            let pending = PENDING_FENCES.lock();
            let scope = pending
                .iter()
                .find(|p| p.id == id)
                .map(|p| (p.ctx_id, p.ring_idx));
            match scope {
                Some(s) => (
                    Some(s),
                    pending
                        .iter()
                        .filter(|p| p.id <= id && (p.ctx_id, p.ring_idx) == s)
                        .map(|p| p.id)
                        .collect(),
                ),
                None => (None, alloc::vec::Vec::new()),
            }
        };
        let Some(scope) = scope else { continue; };
        for cid in &cascade {
            record_fence_outcome(*cid, true);
        }
        record_fence_outcome(id, true);
        release_fence(id, id, -1, Some(scope));
        for cid in cascade {
            crate::tasks::wake_virtgpu_fence_waiters_exact(cid);
        }
        crate::tasks::wake_virtgpu_fence_waiters_exact(id);
    }
    // Accepted by the host but no fence confirmation: resolve the waiter
    // as success (the old synchronous path returned 0 here) while keeping
    // the eventfd/syncobjs unraised and VIRTGPU_WAIT truthful.
    //
    // FIX-PLAN2 #1 phase 1 is instrumentation only: gpu.rs's `[reap-stat]`
    // line below sizes this population (no echo / echo mismatch /
    // used_len==0 / ctx mismatch). Do not flip the policy here until that
    // rate is known -- a host that never echoes would trade this silent
    // success for a 30 s stall then EINVAL.
    for id in unconfirmed {
        // No pending entry means the waiter already gave up (abandon): an
        // outcome recorded now would never be consumed.
        if !fence_is_pending(id) {
            continue;
        }
        record_fence_outcome(id, true);
        note_fence_unsignalled(id, -1);
        crate::tasks::wake_virtgpu_fence_waiters_exact(id);
    }
    // Host rejected the command: resolve the waiter as failure so the
    // ioctl returns EINVAL instead of hanging on a fence that never comes.
    for id in failed {
        if !fence_is_pending(id) {
            continue;
        }
        record_fence_outcome(id, false);
        note_fence_unsignalled(id, -1);
        crate::dprintln!("[VIRTGPU] host rejected async submit fence={id}");
        crate::tasks::wake_virtgpu_fence_waiters_exact(id);
    }
    // Instrumentation half of FIX-PLAN2 #1: one `[reap-stat]` line, printed
    // only when a completion counter changed since the last line. This is the
    // existing periodic site (the 1 ms tick), so an idle desktop logs nothing.
    crate::drivers::virtio::gpu::print_completion_diag();
}

// ── Power-management hooks ──────────────────────────────────────────────────
//
// Linux's virtio-gpu has freeze/restore/thaw plus a hibernation restore
// (virtgpu_drv.c PM ops). DragOS has no platform PM core at all -- there is no
// suspend path in the tree and `/sys/power/state` is only a string
// (fs/sysfs.rs) -- so these are the hook surface, not a working suspend. The
// freeze/thaw halves are real; restore is deliberately refused until the host
// replay exists (see below).

/// Guest-side inventory saved across a suspend.
///
/// The host forgets every context and resource when the device is reset; the
/// guest-side `VIRTGPU_MANAGER` survives in memory, so this is what a resume
/// would have to replay against a re-probed device.
struct PmSnapshot {
    contexts: usize,
    resources: usize,
    /// Packed scanout key (`rid<<32 | scan_w<<16 | scan_h`), see `HOST_SCANOUT`.
    scanout: u64,
    /// Fences still pending at freeze time. Always 0 in a snapshot: freeze
    /// refuses a busy device, the field records the invariant.
    pending: usize,
}

static PM_FROZEN: AtomicBool = AtomicBool::new(false);
static PM_SNAPSHOT: SpinLock<Option<PmSnapshot>> = SpinLock::new(None);

/// True while the driver is suspended (no submissions, reaping or draining).
pub fn pm_is_frozen() -> bool {
    PM_FROZEN.load(Ordering::Acquire)
}

/// Freeze hook -- Linux `virtio_gpu_freeze` / the `.freeze` PM op.
///
/// TODO(pm-core): nothing calls this yet. When a platform suspend path exists
/// it must call `pm_freeze` before quiescing devices, `pm_restore` after a
/// successful resume, and `pm_thaw` when suspend is aborted or fails.
///
/// Returns 0 when frozen, EBUSY when host work is still in flight: a
/// suspended host loses its queue, so a fence that is never confirmed would
/// leave its waiter parked until the 30 s deadline. Draining first is what
/// makes a clean freeze possible; refusing is the honest answer otherwise.
///
/// The caller must have quiesced userspace already (that is the PM core's
/// job): a submit racing the frozen check is only excluded by that, not by
/// this function.
pub fn pm_freeze() -> u64 {
    if pm_is_frozen() {
        return 0;
    }
    reap_gpu_fences();
    if fence_outstanding() {
        return EBUSY;
    }
    let pending = {
        let p = PENDING_FENCES.lock();
        let u = UNSIGNALLED_FENCES.lock();
        p.len() + u.len()
    };
    let (contexts, resources) = {
        let mgr = VIRTGPU_MANAGER.lock();
        (mgr.contexts.len(), mgr.resources.len())
    };
    let scanout = crate::drivers::drm::HOST_SCANOUT.load(Ordering::Relaxed);
    *PM_SNAPSHOT.lock() = Some(PmSnapshot { contexts, resources, scanout, pending });
    PM_FROZEN.store(true, Ordering::Release);
    crate::dprintln!(
        "[VIRTGPU] pm: frozen (contexts={} resources={} scanout={:#x} pending={})",
        contexts,
        resources,
        scanout,
        pending
    );
    0
}

/// Restore hook after resume -- Linux `virtio_gpu_restore` / `.restore`.
///
/// Returns ENOSYS on purpose: a resumed host has lost every context, resource
/// and scanout, and replaying them needs the virtio-gpu probe and the KMS
/// backend, neither of which is reachable from this file. Clearing PM_FROZEN
/// here would report a working device while the host holds none of its
/// objects (a black display and a wedged first submit).
///
/// TODO(pm-core + virtio-gpu + KMS): before this can return 0,
///   1. re-read the virtio config and re-negotiate features
///      (`drivers/virtio/gpu.rs` probe path);
///   2. recreate each `VIRTGPU_MANAGER` context and re-attach its resources
///      (`ctx_create` / `ctx_attach_resource`);
///   3. repost the scanout from `HOST_SCANOUT` (SET_SCANOUT + flush), or the
///      display stays blank.
/// Until then the suspend path must treat ENOSYS as "device not restored" and
/// call `pm_thaw` only if it resumes in a degraded, GPU-less mode.
pub fn pm_restore() -> u64 {
    if !pm_is_frozen() {
        return EINVAL;
    }
    let snap = {
        let guard = PM_SNAPSHOT.lock();
        guard.as_ref().map(|s| (s.contexts, s.resources, s.scanout, s.pending))
    };
    let Some(snap) = snap else {
        return EINVAL;
    };
    crate::dprintln!(
        "[VIRTGPU] pm: restore requested (contexts={} resources={} scanout={:#x} pending={}) -- host replay not implemented",
        snap.0,
        snap.1,
        snap.2,
        snap.3
    );
    ENOSYS
}

/// Thaw hook (suspend aborted or failed) -- Linux `virtio_gpu_thaw` / `.thaw`.
///
/// Drops the snapshot and un-freezes. Unlike restore this needs no host
/// state: the device was never suspended, or the resume is abandoned.
pub fn pm_thaw() -> u64 {
    let had = PM_SNAPSHOT.lock().take().is_some();
    PM_FROZEN.store(false, Ordering::Release);
    if had {
        crate::dprintln!("[VIRTGPU] pm: thawed");
    }
    0
}

/// Collect and raise completions, called from the submit path before a
/// descriptor head is allocated.
///
/// This is the completion wakeup (§54). Polling from the 10-second timer tick
/// exhausted all 16 slots in about a second of rendering; reaping here instead
/// recycles slots at the rate the host completes them.
fn reap_before_submit() {
    reap_gpu_fences();
}

/// Signal `signalled_id` and every outstanding fence with an id <= it **in the
/// same fence context** (`ctx_id`, `ring_idx`).
///
/// Returns how many eventfds were raised. This mirrors Linux's
/// `virtio_gpu_fence_event_process`, which signals only fences of the
/// completed fence's context (`dma_fence_is_later` plus the context check at
/// `virtgpu_fence.c:146-152`): completion order is per ring, so a completion
/// on one ring says nothing about another ring's earlier work (§5 B3).
///
/// `own_efd` is the eventfd belonging to `own_id` -- the submit that just
/// completed. It is raised first so the common (synchronous) case reports one.
/// `scope` is the completing fence's `(ctx_id, ring_idx)`; the reaper passes
/// `None` and the scope is read from the pending entry for `own_id`.
fn release_fence(signalled_id: u64, own_id: u64, own_efd: i32, scope: Option<(u32, u8)>) -> usize {
    let mut pending = PENDING_FENCES.lock();
    let scope = scope.or_else(|| {
        pending
            .iter()
            .find(|p| p.id == own_id)
            .map(|p| (p.ctx_id, p.ring_idx))
    });
    // Add this submit's fence if it is not already tracked -- but only while it
    // is still outstanding. When `own_id <= signalled_id` the cascade below has
    // already raised it (possibly on another CPU, which removed the entry);
    // re-inserting it here would signal its eventfd a second time and leave a
    // permanent pending entry. `own > signalled` is the only case whose entry
    // must survive, so it is the only case that may be (re)created. With no
    // known scope there is nothing to recreate: the entry being gone means the
    // fence was already resolved.
    if own_id > signalled_id && !pending.iter().any(|p| p.id == own_id) {
        if let Some((ctx_id, ring_idx)) = scope {
            pending.push(PendingFence {
                id: own_id,
                efd: own_efd,
                // Recreated without a completion fence: the original entry (and
                // its fence) was already taken by an earlier cascade, which
                // signalled it.
                dma_fence: None,
                out_syncobjs: alloc::vec::Vec::new(),
                res_ids: alloc::vec::Vec::new(),
                ctx_id,
                ring_idx,
            });
        }
    }
    // Selection AND removal are delegated to the translated module rather than
    // reimplemented here. `virtgpu_fence::take_cascade` is the line-by-line
    // version of `virtio_gpu_fence_event_process`'s "signal every fence not
    // later than the completed one, within the same fence context"
    // (virtgpu_fence.c:124-141, :146-152): inclusive limit, context filter and
    // the exactly-once take, with the unit tests for idempotence and
    // no-resurrection. Keeping a second copy here is how the two could drift --
    // and fence handling has already produced two real defects this session.
    let mut view: alloc::vec::Vec<crate::drivers::drm::virtgpu_fence::ScopedFence> = pending
        .iter()
        .map(|p| crate::drivers::drm::virtgpu_fence::ScopedFence {
            id: p.id,
            efd: p.efd,
            ctx_id: p.ctx_id,
            ring_idx: p.ring_idx,
        })
        .collect();
    // An unknown scope takes nothing: the completion's own entry is already
    // gone, and a cross-context guess is exactly the early signal B3 is about.
    let taken = match scope {
        Some(s) => crate::drivers::drm::virtgpu_fence::take_cascade(&mut view, signalled_id, s),
        None => alloc::vec::Vec::new(),
    };
    // Every fence this take completes must also signal the out-syncobjs it
    // carried -- exactly once. Collected here, under the same lock that decides
    // the cascade, and signalled after it is dropped: the syncobj signal can
    // wake waiters and take scheduler locks. Previously only the reaper did
    // this, so a synchronous release that cascaded over an entry left that
    // entry's out-syncobjs unsignalled forever (the entry is gone), and the
    // reaper's separate collection is what made "exactly once" impossible to
    // state in one place.
    let raised_syncobjs: alloc::vec::Vec<OutSyncobj> = pending
        .iter()
        .filter(|p| taken.iter().any(|t| t.id == p.id))
        .flat_map(|p| p.out_syncobjs.iter().cloned())
        .collect();
    // Completion fences of exactly the same taken entries. Collected under the
    // lock that decides the cascade and signalled after it is dropped: a fence
    // callback may take scheduler locks and can run in IRQ context.
    let raised_resv: alloc::vec::Vec<
        alloc::sync::Arc<crate::drivers::linuxkpi::fence::DmaFence>,
    > = pending
        .iter()
        .filter(|p| taken.iter().any(|t| t.id == p.id))
        .filter_map(|p| p.dma_fence.clone())
        .collect();
    // The complement stays pending: `take_cascade` hands back only the taken
    // set, so the table is reduced to the ids it did not take. Fence ids are
    // unique in this table (each id is inserted at most once), so matching by
    // id is exact.
    pending.retain(|p| view.iter().any(|v| v.id == p.id));
    let raised: alloc::vec::Vec<i32> = taken.iter().map(|t| t.efd).collect();
    drop(pending); // before signalling: never hold the leaf lock across work

    // These are now genuinely complete; stop reporting them as outstanding.
    // A late completion that clears an abandoned entry signals that entry's
    // completion fence too: the work it covered is earlier in the same
    // context/ring, so it is provably done. Never signalled on abandon itself
    // -- a consumer that cannot be sure the work finished must time out
    // (ETIMEDOUT) rather than sample in-flight memory.
    let mut late_resv: alloc::vec::Vec<
        alloc::sync::Arc<crate::drivers::linuxkpi::fence::DmaFence>,
    > = alloc::vec::Vec::new();
    if let Some(s) = scope {
        let mut un = UNSIGNALLED_FENCES.lock();
        un.retain_mut(|u| {
            let clear = u.id <= signalled_id && u.ctx_id == s.0 && u.ring_idx == s.1;
            if clear {
                if let Some(f) = u.dma_fence.take() {
                    late_resv.push(f);
                }
            }
            !clear
        });
    }

    for efd in raised.iter() {
        crate::syscalls::epoll::eventfd_signal_fd(*efd);
    }
    for f in raised_resv {
        f.signal();
    }
    for f in late_resv {
        f.signal();
    }
    if !raised_syncobjs.is_empty() {
        signal_out_syncobjs(&raised_syncobjs);
    }
    raised.len()
}

/// Associate a fence id with the buffers its submit touched.
///
/// Called once the fence is tracked, so `VIRTGPU_WAIT` can answer per-resource
/// the way upstream's `dma_resv_wait` on that object does.
fn note_fence_resources(id: u64, res_ids: &[u32]) {
    if res_ids.is_empty() {
        return;
    }
    let mut pending = PENDING_FENCES.lock();
    if let Some(p) = pending.iter_mut().find(|p| p.id == id) {
        for r in res_ids {
            if !p.res_ids.contains(r) {
                p.res_ids.push(*r);
            }
        }
    }
}

/// True if work touching `handle` is still unconfirmed.
///
/// Upstream waits on *this object's* `dma_resv` (`virtgpu_ioctl.c:397-410`),
/// so the answer is per-resource: the reservation object of the handle records
/// exactly the fences of the submits that drew into it. A stuck fence only
/// makes the resources it actually covered report busy (the old global check
/// made every handle report `-EBUSY`, §5 B2).
///
/// `None` (no reservation entry ever created for this identity) means no
/// implicit dependencies were recorded: not busy. A handle with any
/// unsignalled READ/WRITE/KERNEL fence is busy.
fn fence_outstanding_for(handle: u32) -> bool {
    let resv = {
        let drm = crate::drivers::drm::GLOBAL_DRM.lock();
        drm.as_ref().and_then(|dev| dev.resv_lookup(handle))
    };
    match resv {
        Some(r) => !r.test(&[crate::drivers::drm::resv::DmaResvUsage::Read]),
        None => false,
    }
}

/// Record that a fence was requested and the host never confirmed it.
fn note_fence_unsignalled(id: u64, _efd: i32) {
    // Disarm, do not detach: keeping the entry preserves its (ctx, ring), so
    // its own late completion still cascades and clears it. `efd = -1` is a
    // no-op in release_fence, and the out-syncobjs are dropped because the
    // failing ioctl never promised them. VIRTGPU_WAIT keeps reporting busy
    // because fence_outstanding_for consults PENDING_FENCES too.
    let mut pending = PENDING_FENCES.lock();
    if let Some(p) = pending.iter_mut().find(|p| p.id == id) {
        p.efd = -1;
        p.out_syncobjs.clear();
    }
}

/// True if any requested fence has not been confirmed complete.
///
/// Process-wide; retained for diagnostics. `VIRTGPU_WAIT` uses the
/// per-resource `fence_outstanding_for` instead, matching upstream's
/// per-object `dma_resv_wait`.
fn fence_outstanding() -> bool {
    !PENDING_FENCES.lock().is_empty() || !UNSIGNALLED_FENCES.lock().is_empty()
}

/// Highest fence id the host has confirmed complete. Used by VIRTGPU_WAIT.
fn last_signalled_fence() -> u64 {
    let mut best = 0u64;
    // Any fence still pending is not complete, so the answer is the highest id we
    // are not still waiting on.
    let pending: alloc::vec::Vec<u64> = PENDING_FENCES.lock().iter().map(|p| p.id).collect();
    let un: alloc::vec::Vec<u64> = UNSIGNALLED_FENCES.lock().iter().map(|u| u.id).collect();
    let outstanding = pending.len() + un.len();
    if outstanding == 0 {
        // Nothing outstanding: everything submitted so far is done.
        return u64::MAX;
    }
    for id in un.iter() {
        if *id > best {
            best = *id;
        }
    }
    for id in pending.iter() {
        if *id > best {
            best = *id;
        }
    }
    best
}

// ── DRM_IOCTL_VIRTGPU_WAIT ───────────────────────────────────────────────────

/// Wait for GPU completion on a 3D resource before CPU read/write access.
pub fn handle_virtgpu_wait(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmVirtgpuWait>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmVirtgpuWait) };

    // drm_gem_object_lookup: foreign handle -> ENOENT. That lookup is the
    // whole validity check -- a dumb buffer or a blob is a GEM object too, so
    // the old extra "must be in VIRTGPU_MANAGER" gate wrongly rejected handles
    // Linux waits on. A handle with no recorded fences answers 0 below
    // (nothing outstanding), exactly like an empty dma_resv.
    if !crate::drivers::drm::file_holds_handle(file_id, req.handle) {
        return ENOENT;
    }

    // Linux (virtgpu_ioctl.c:389-414) distinguishes the two cases and never
    // claims success unconditionally:
    //
    //   if (args->flags & VIRTGPU_WAIT_NOWAIT)
    //           ret = dma_resv_test_signaled(obj->resv, DMA_RESV_USAGE_READ);
    //   else
    //           ret = dma_resv_wait_timeout(..., 15 * HZ);
    //   if (ret == 0)     ret = -EBUSY;
    //   else if (ret > 0) ret = 0;
    //
    // We used to ignore `flags` and always return 0. That was defensible while
    // "synchronised" only meant "the host took the command off the ring" -- but
    // since fences landed (§18) we know the difference, and the unconditional 0
    // became a stronger lie: when the host declines to signal a fence we log a
    // warning and leave the client's eventfd unraised, yet WAIT still reported
    // success for work we had explicitly observed to be unconfirmed.
    //
    // So consult the object's reservation object. Upstream waits on *this
    // object's* `dma_resv` (`virtgpu_ioctl.c:397-410`), so the answer is
    // per-resource: `fence_outstanding_for` resolves this handle's `DmaResv`,
    // which records exactly the fences of the submits that drew into it. The
    // previous global check made every buffer report -EBUSY while any fence
    // anywhere was outstanding.
    //
    // `VIRTGPU_WAIT_NOWAIT` (virtgpu_drm.h:161) is honoured by *not* modelling
    // a sleep: our submits are already synchronous, so by the time a client can
    // issue WAIT the answer is settled either way. Upstream's two forms differ
    // in that the blocking one sleeps up to 15s and then reports -EBUSY
    // (`virtgpu_ioctl.c:401-406`); we return the truthful state immediately
    // instead, which is strictly more informative than blocking to fail.
    let nowait = req.flags & VIRTGPU_WAIT_NOWAIT != 0;
    if nowait {
        // VIRTGPU_WAIT_NOWAIT: answer immediately, never sleep.
        if fence_outstanding_for(req.handle) {
            return EBUSY;
        }
        return 0;
    }
    // Blocking wait: park until the fence completes, with a timeout.
    // Linux: dma_resv_wait_timeout(..., 15 * HZ) ~= 15 s; on timeout -> -EBUSY,
    // on signal -> -ERESTARTSYS. Parks in bounded Sleep slices (tick sweep
    // wakes) instead of busy-spinning a core for up to 15 s.
    let deadline_ticks: u64 =
        (crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64) + 15_000;
    loop {
        if !fence_outstanding_for(req.handle) {
            return 0;
        }
        // Opportunistic reap: completes fences without waiting for the tick.
        reap_gpu_fences();
        if !fence_outstanding_for(req.handle) {
            return 0;
        }
        let now_ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        if now_ticks >= deadline_ticks {
            return EBUSY;
        }
        if let Some(t) = crate::tasks::current_thread() {
            let ready = {
                let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                let g = t.lock();
                (g.pending | p.pending) & !g.sigmask
            };
            if ready != 0 {
                return EINTR;
            }
        }
        let wake = (now_ticks + 5).min(deadline_ticks);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline: wake });
    }
}

// ── DRM_IOCTL_VIRTGPU_GET_CAPS ───────────────────────────────────────────────

/// One `GET_CAPSET_INFO` answer, cached for the boot.
#[derive(Clone, Copy)]
struct CapsetInfoSlot {
    /// The host has been asked about this index. A miss (`id == 0`) is cached
    /// too: an absent capset is as immutable as a present one.
    probed: bool,
    id: u32,
    version: u32,
    max_size: u32,
}

/// Per-boot cache of the host capset table, indexed as `GET_CAPSET_INFO` is.
///
/// The table is immutable for the life of the device, but the probe loop below
/// used to re-query every index for every client -- and each query is a
/// synchronous control-queue round trip taken under `GLOBAL_VIRTIO_GPU`
/// (`virtio/gpu.rs:get_capset_info` -> `send_command_raw` -> `push_wait_alloc`
/// -> `wait_for_budget`). Mesa queries the capset on every EGL init, so the
/// first client of a boot fills this and later ones find their capset without
/// re-probing. Leaf lock: only taken to read or fill one slot, never held
/// across a host command.
static CAPSET_INFO: SpinLock<[CapsetInfoSlot; 8]> = SpinLock::new(
    [CapsetInfoSlot { probed: false, id: 0, version: 0, max_size: 0 }; 8],
);

/// Query a capset's raw data block (VirGL or Venus capabilities report).
pub fn handle_virtgpu_get_caps(argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmVirtgpuGetCaps>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmVirtgpuGetCaps) };

    if req.addr == 0 || req.size == 0 {
        return EINVAL;
    }    // ponytail: version 0 = auto-discover via GET_CAPSET_INFO (spec flow);
    // otherwise use the caller-supplied version (Linux ABI field 2).
    let mut version = req.capset_version;
    // The host's `max_size` for this capset, from GET_CAPSET_INFO. The capset
    // reply itself carries NO length field (`virtio_gpu_resp_capset` is
    // `hdr` + `capset` + payload), so this probe is the only thing that says how
    // many bytes the host will actually write. Linux clamps on exactly this
    // value (virtgpu_ioctl.c:450-452).
    //
    // It used to be discarded as `_sz`, and `get_capset` then derived its length
    // from our own scratch-buffer size, which is an identity rather than a clamp
    // (`ensure_bufs` only grows). Every byte between the host's real payload and
    // the client's requested length was therefore stale data from a previous
    // reply, handed over as current capability bits.
    // The host's advertised capset size must be resolved on EVERY path, not
    // just when the client passes version == 0.
    //
    // `get_capset` clamps the copy to `host_max_size` (the only correct bound,
    // since the capset reply carries no length field). Leaving it 0 made
    // `data_size` 0, so the ioctl returned success having copied nothing --
    // handing the client a zeroed capset.
    //
    // That is not a hypothetical: libvirgl calls `query_capsets()`
    // (GET_CAPSET_INFO) first and then passes `info.capsets[i].max_version`,
    // which is never 0. So the real Mesa path took the version != 0 branch,
    // skipped this block entirely, and got an all-zero capset --
    // max_texture_array_layers = 0, max_render_targets = 0, glsl_level = 0 --
    // which makes the Gallium screen advertise no 3D support at all.
    let mut host_max_size: u32 = 0;
    {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        let g = match gpu.as_mut() {
            Some(g) => g,
            None => return ENOENT,
        };
        let mut found = None;
        for idx in 0..8 {
            // One probe per index per boot: the host capset table cannot
            // change, so a cached answer is used instead of a synchronous
            // round trip under the device lock.
            let cached = CAPSET_INFO.lock()[idx as usize];
            let info = if cached.probed {
                if cached.id == 0 {
                    None
                } else {
                    Some((cached.id, cached.version, cached.max_size))
                }
            } else if let Some(v) = g.get_capset_info(idx) {
                CAPSET_INFO.lock()[idx as usize] = CapsetInfoSlot {
                    probed: true,
                    id: v.0,
                    version: v.1,
                    max_size: v.2,
                };
                Some(v)
            } else {
                // Host failure: do not cache, so a later call retries.
                None
            };
            match info {
                Some((id, ver, sz)) => {
                    if id == req.name {
                        found = Some((ver, sz));
                        break;
                    }
                    if id == 0 {
                        break;
                    }
                }
                None => break,
            }
        }
        match found {
            Some((v, sz)) => {
                // Only substitute the version when the client did not ask for
                // one; an explicit request is honoured as-is, but its *size*
                // bound is always needed.
                if version == 0 {
                    version = v;
                }
                host_max_size = sz;
            }
            None => {
                crate::dprintln!("[VIRTGPU] get_caps: no capset id={} via INFO", req.name);
                return EINVAL;
            }
        }
        crate::dprintln!(
            "[VIRTGPU] get_caps: id={} ver={} host_max_size={}",
            req.name, version, host_max_size
        );
    }

    let size = (req.size as usize).min(4096);
    if !vr_write(req.addr, size) {
        return EFAULT;
    }

    let mut buf = vec![0u8; size];
    // Fetch the capset once (the duplicate fetch was removed to avoid
    // round-trip waste and potential buffer mismatch).
    let n = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        match gpu.as_mut() {
            Some(g) => g.get_capset(req.name, version, host_max_size, &mut buf).unwrap_or(0),
            None => 0,
        }
    };

    // `n == 0` means the fetch failed: no GPU, `send_command_raw()` returned
    // None, or the host answered `RESP_ERR_*`. Returning 0 there would tell
    // libvirgl "here is your capset" while `buf` is still all zeros -- and
    // libvirgl caches the capset for the life of the process, so one host
    // hiccup would permanently cost hardware acceleration. Upstream
    // distinguishes the cases (virtgpu_ioctl.c:464-482): a failed fetch is
    // propagated, an expired wait for a valid response is `-EBUSY`, and a bad
    // `addr` is `-EFAULT`. We have no wait to expire (the command path is
    // synchronous), so a failed fetch is `-EBUSY`.
    if n == 0 {
        crate::dprintln!(
            "[VIRTGPU] get_caps: host fetch failed for id={} v{}; reporting EBUSY",
            req.name, version
        );
        return EBUSY;
    }

    // NOTE (2026-10-18): an experiment cleared VIRGL_CAP_V2_SCANOUT_USES_GBM
    // (bit 8 of cap_bits_v2 at offset 688) here, on the theory that the host
    // allocated hardware-tiled (Intel Y-tile, 32px) scanout resources. Measured
    // result: the capset bit WAS set (cap_bits_v2=0x0001ff93) and WAS cleared,
    // and the on-screen shear was unchanged (alternating sheared-wallpaper /
    // light-patch frames). The change is reverted; see scratch/EXPERIMENTS.md.

    // The host advertises VIRGL_CAP_ARB_BUFFER_STORAGE (v1 bit31) under
    // `gtk,gl=on` but not under egl-headless. DragOS now backs it: with the
    // bit set, Mesa's virgl driver enables `caps.buffer_map_persistent_coherent`
    // and creates its upload staging buffers as HOST3D blobs carrying the
    // `PIPE_RESOURCE_CREATE` command payload. `handle_virtgpu_resource_create_blob`
    // submits that payload as a SUBMIT_3D before creating the blob, so the path
    // works and draws are emitted (E29/E31; EXPERIMENTS.md §16).
    //
    // Previously we cleared bit31 because without the blob-command support Mesa
    // emitted 0 DRAW_VBO / 0 SET_VERTEX_BUFFERS (E18/E28), which is what starved
    // the render. That is now fixed at the source.
    //
    // NOTE: the whole-display 32:1 "shear" seen in some captures is NOT caused
    // by this bit. The sheared frame is the correct frame with its columns
    // permuted (a buffer-addressing artifact of the grim capture of the GTK GL
    // window); it appears with the bit cleared as well (E22 burst00) — see
    // EXPERIMENTS.md §17. Do not re-introduce a bit31 mask for it.
    //
    //   DRAGOS_CAPSET_CLR1 = v1 hex mask to CLEAR (default 0: host verbatim)
    //   DRAGOS_CAPSET_SET2 = v2 hex mask to SET
    //   DRAGOS_CAPSET_EGLHEADLESS=1 = E19 preset (also drops 3D_ASTC, FBFETCH)
    // The before/after values are read back so the log shows what really changed.
    let parse_hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0);
    let mut clr1 = 0u32; // host capset forwarded verbatim
    let mut set2 = 0u32;
    if option_env!("DRAGOS_CAPSET_EGLHEADLESS").map(|v| v == "1").unwrap_or(false) {
        clr1 |= 0x0100_0400; // + 3D_ASTC, TGSI_FBFETCH
        set2 |= 0x0002_000c; // + VIDEO_MEMORY, MEMINFO, bit17
    }
    if let Some(s) = option_env!("DRAGOS_CAPSET_CLR1") {
        clr1 |= parse_hex(s);
    }
    if let Some(s) = option_env!("DRAGOS_CAPSET_SET2") {
        set2 |= parse_hex(s);
    }
    if version == 2 && n >= 692 {
        let rd = |b: &[u8], off: usize| {
            u32::from_ne_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
        };
        let cb1 = rd(&buf, 392);
        let cb2 = rd(&buf, 688);
        let cb1_over = cb1 & !clr1;
        let cb2_over = cb2 | set2;
        buf[392..396].copy_from_slice(&cb1_over.to_ne_bytes());
        buf[688..692].copy_from_slice(&cb2_over.to_ne_bytes());
        crate::dprintln!(
            "[VIRTGPU] capset FIX clr1={clr1:#010x} set2={set2:#010x}: cb1 {cb1:#010x}->{cb1_over:#010x} cb2 {cb2:#010x}->{cb2_over:#010x}"
        );
    }

    unsafe {
        core::ptr::copy_nonoverlapping(buf.as_ptr(), req.addr as *mut u8, n);
    }

    0
}

// ── DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB ───────────────────────────────────

// ponytail: Venus Vulkan path AND Mesa's virgl persistent-buffer path.
// GUEST blobs carry guest pages INLINE with create (the host validates iov
// coverage at create time; a separate attach comes too late). HOST3D blobs
// carry no guest backing (the host allocates shm; CPU access comes via
// MAP_BLOB + the hostmem window). A HOST3D blob may carry a command payload
// (`cmd`/`cmd_size`) naming the blob_id; it is submitted as a SUBMIT_3D before
// the blob is created, exactly as upstream does. Mesa's blob_id is passed
// through unchanged.
pub fn handle_virtgpu_resource_create_blob(argp: u64, file_id: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuResourceCreateBlob>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmVirtgpuResourceCreateBlob) };

    // Upstream `verify_blob` (virtgpu_ioctl.c:487-547), in the order it checks.
    // HOST3D_GUEST (0x0003) was previously rejected here with EINVAL even
    // though upstream accepts it as guest+host3d (`virtgpu_ioctl.c:504-516`),
    // so a client using it silently fell back to a different mem model.
    if req.blob_mem != VIRTGPU_BLOB_MEM_GUEST
        && req.blob_mem != VIRTGPU_BLOB_MEM_HOST3D
        && req.blob_mem != VIRTGPU_BLOB_MEM_HOST3D_GUEST
    {
        return EINVAL;
    }
    // `blob_flags & ~BLOB_FLAGS_MASK -> -EINVAL` (virtgpu_ioctl.c:496-497).
    // The mask is the three USE_* flags of virtgpu_drm.h:186-188. It was
    // initially written as 0 ("we support no optional blob behaviour"), which
    // rejected VIRTGPU_BLOB_FLAG_USE_MAPPABLE -- and the compositor sets that
    // on every blob, so 535 creates failed in one boot. The flags are hints to
    // the host, not behaviour switches we must implement.
    const VIRTGPU_BLOB_FLAG_USE_MAPPABLE: u32 = 0x0001;
    const VIRTGPU_BLOB_FLAG_USE_SHAREABLE: u32 = 0x0002;
    const VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE: u32 = 0x0004;
    const VIRTGPU_BLOB_FLAGS_MASK: u32 =
        VIRTGPU_BLOB_FLAG_USE_MAPPABLE | VIRTGPU_BLOB_FLAG_USE_SHAREABLE | VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE;
    if req.blob_flags & !VIRTGPU_BLOB_FLAGS_MASK != 0 {
        crate::dprintln!(
            "[VIRTGPU] create_blob: unsupported blob_flags {:#x}",
            req.blob_flags
        );
        return EINVAL;
    }
    // CROSS_DEVICE additionally requires has_resource_assign_uuid
    // (virtgpu_ioctl.c:499-502). GETPARAM reports CROSS_DEVICE = 0, so a client
    // that sets it is being told the feature is off; accepting it anyway would
    // hand out a blob the host cannot share across devices.
    if req.blob_flags & VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE != 0 {
        crate::dprintln!("[VIRTGPU] create_blob: CROSS_DEVICE requested but not supported");
        return EINVAL;
    }
    // `verify_blob` (virtgpu_ioctl.c:487-547): host3d blobs may carry a
    // dword-aligned command payload (submitted below); guest blobs carry
    // neither a command nor a blob_id.
    if crate::drivers::drm::virtgpu_ioctl::blob_create_validate(
        req.blob_mem,
        req.blob_id,
        req.cmd_size,
    )
    .is_err()
    {
        crate::dprintln!(
            "[VIRTGPU] create_blob: bad blob params mem={} blob_id={} cmd_size={} -> EINVAL",
            req.blob_mem,
            req.blob_id,
            req.cmd_size
        );
        return EINVAL;
    }
    let size = req.size.max(PAGE_SIZE as u64);
    if size > u32::MAX as u64 {
        return EINVAL;
    }
    // `has_blob_alignment && !IS_ALIGNED(size, align) -> -EINVAL`
    // (virtgpu_ioctl.c:542-544). Reporting the alignment in GETPARAM is only
    // honest if create actually enforces it.
    {
        let g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
        let (enabled, align) = g
            .as_ref()
            .map(|d| (d.has_blob_alignment, d.blob_alignment))
            .unwrap_or((false, 0));
        if enabled && align > 1 && (size as u64) % (align as u64) != 0 {
            crate::dprintln!(
                "[VIRTGPU] create_blob: size {:#x} not aligned to {:#x}",
                size, align
            );
            return EINVAL;
        }
    }
    // Host-memory-*only* blob. HOST3D_GUEST also carries guest shmem pages
    // (Linux sets both `guest_blob` and `host3d_blob`, virtgpu_ioctl.c:460-465),
    // so it must not take the host-window paths (hostmem MAP, empty CREATE_BLOB
    // entries) -- QEMU attaches iovs for every `blob_mem != HOST3D`
    // (artifacts/qemu-src/virtio-gpu-virgl.c). "Host-window only" is exactly
    // HOST3D.
    let is_host_blob = req.blob_mem == VIRTGPU_BLOB_MEM_HOST3D;
    let (phys, pages) = if is_host_blob {
        (PhysAddr(0), 0)
    } else {
        let pages = (size as usize).div_ceil(PAGE_SIZE as usize);
        let phys = match FRAME_ALLOCATOR.lock().alloc_pages(pages, PAGE_SIZE) {
            Ok(p) => p,
            Err(_) => {
                blob_create_enomem.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                return ENOMEM;
            }
        };
        unsafe {
            let virt = (HHDM_BASE.0 + phys.0) as *mut u8;
            core::ptr::write_bytes(virt, 0, pages * PAGE_SIZE as usize);
        }
        (phys, pages)
    };
    // Every failure exit below must hand the guest pages back (the
    // resource_create_3d path does this at its host-failure site; the
    // blob path leaked them on submit/create failure — each leak makes
    // later creates fail ENOMEM sooner, spiralling under churn).
    let free_pages = |phys: PhysAddr, pages: usize| {
        if pages > 0 {
            unsafe {
                FRAME_ALLOCATOR.lock().dealloc_pages(phys, pages);
            }
        }
    };

    let (res_id, bo_handle) = {
        let mut drm = GLOBAL_DRM.lock();
        if drm.is_none() {
            // Deadlock fix F2 (artifacts/deadlock-rca3 §1.7): drop the DRM lock
            // before FRAME_ALLOCATOR (opposite order in sys_munmap).
            drop(drm);
            free_pages(phys, pages);
            blob_create_enomem.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return ENOMEM;
        }
        let dev = drm.as_mut().unwrap();
        let handle = dev.alloc_id();

        let mut mgr = VIRTGPU_MANAGER.lock();
        let rid = mgr.alloc_res_id();
        (rid, handle)
    };
    let blob_id = req.blob_id;

    // Context selection: the caller's own context wins. A Venus client's ring
    // blob must bind to the Venus context it created; binding it to a virgl
    // context (the old global preference) makes the host reject the blob with
    // RESP_ERR_UNSPEC, which surfaces as VK_ERROR_OUT_OF_HOST_MEMORY on every
    // Vulkan instance after the first. Only when the caller owns no context
    // fall back to the legacy global preference (non-Venus, then Venus, then 0).
    // The command payload below and the blob create must share the chosen
    // context, or the host binds the blob to a different context than the one
    // that created its resource.
    let me = calling_pid();
    let ctx_id = {
        let mgr = VIRTGPU_MANAGER.lock();
        caller_owns_ctx_for_file(&mgr, me, file_id, true)
            .or_else(|| caller_owns_ctx_for_file(&mgr, me, file_id, false))
            .or_else(|| {
                mgr.contexts
                    .iter()
                    .filter(|(_, c)| c.capset_id != VIRTIO_GPU_CAPSET_VENUS)
                    .map(|(id, _)| *id)
                    .min()
            })
            .or_else(|| {
                mgr.contexts
                    .iter()
                    .filter(|(_, c)| c.capset_id == VIRTIO_GPU_CAPSET_VENUS)
                    .map(|(id, _)| *id)
                    .min()
            })
            .unwrap_or(0)
    };

    // The blob `cmd` is not part of the CREATE_BLOB wire command: upstream
    // submits it as an ordinary SUBMIT_3D on the context first, then creates
    // the blob (virtgpu_ioctl.c:571-582). The blob_id inside that command is
    // what the host binds the created blob to. Mesa's virgl upload buffers
    // arrive this way (48-byte PIPE_RESOURCE_CREATE).
    if req.cmd_size != 0 {
        let cmd_len = req.cmd_size as usize;
        if !vr_read(req.cmd, cmd_len) {
            free_pages(phys, pages);
            return EFAULT;
        }
        let ok = {
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            match gpu.as_mut() {
                Some(g) => g.submit_3d(ctx_id, 0, req.cmd, cmd_len, None).0,
                None => false,
            }
        };
        if !ok {
            crate::dprintln!(
                "[VIRTGPU] create_blob: cmd submit failed (ctx={} len={}).",
                ctx_id,
                cmd_len
            );
            free_pages(phys, pages);
            return EINVAL;
        }
    }

    crate::dprintln!(
        "[VIRTGPU] rc_blob: mem={} flags={:#x} req_blob_id={} use_blob_id={} size={} rid={} bo_handle={} ctx_id={}",
        req.blob_mem, req.blob_flags, req.blob_id, blob_id, size, res_id, bo_handle, ctx_id
    );

    let create_ok = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        if let Some(g) = gpu.as_mut() {
            if is_host_blob {
                g.create_resource_blob(ctx_id, res_id, req.blob_mem, req.blob_flags, blob_id, size, &[])
            } else {
                g.create_resource_blob(
                    ctx_id,
                    res_id, req.blob_mem, req.blob_flags, blob_id, size,
                    &[(phys.0, size as u32)],
                )
            }
        } else {
            false
        }
    };
    if !create_ok {
        crate::dprintln!("[VIRTGPU] resource_create_blob failed on host rid={}", res_id);
        free_pages(phys, pages);
        blob_create_enomem.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return ENOMEM;
    }

    {
        note_rid_created(res_id, RID_KIND_3D);
        let mut mgr = VIRTGPU_MANAGER.lock();
        mgr.resources.insert(bo_handle, VirtgpuResource3d {
            bo_handle,
            res_id,
            ctx_id,
            target: 0,
            format: 0,
            bind: 0,
            width: 0,
            height: 0,
            depth: 0,
            size,
            stride: 0,
            phys,
            pages,
            last_fence_id: 0,
            refcount: 1,
            is_host_blob,
            blob_mem: req.blob_mem,
            hostmem_offset: u64::MAX,
            // `me` is `calling_pid()` captured above, before any manager
            // lock -- HOST3D blobs have no dumb mirror to carry the owner.
            owner_pid: me,
        });
    }

    {
        let mut drm = GLOBAL_DRM.lock();
        if let Some(dev) = drm.as_mut() {
            if phys.0 != 0 {
                dev.dumb_buffers.insert(bo_handle, DumbBuffer {
                    id: bo_handle,
                    width: size.min(u32::MAX as u64) as u32,
                    height: 1,
                    bpp: 8,
                    pitch: size.min(u32::MAX as u64) as u32,
                    size,
                    phys,
                    pages,
                    virtio_rid: Some(res_id),
                    blob: true,
                    is_3d: false,
                    map_count: 0,
                    owner_pid: crate::tasks::current_thread()
                        .map(|t| crate::tasks::thread_process(&t).lock().pid as u32)
                        .unwrap_or(0),
                    owner_file_id: file_id,
                });
            }
            // Whether or not a dumb mirror exists (HOST3D blobs have none),
            // the handle joins this file's GEM namespace; GEM_CLOSE / last
            // close consume this hold exactly once.
            dev.file_handle_acquire(file_id, bo_handle);
        }
    }

    req.bo_handle = bo_handle;
    req.res_handle = res_id;
    req.blob_id = blob_id;
    req.size = size;

    crate::dprintln!(
        "[VIRTGPU] resource_create_blob bo_handle={} res_id={} size={}",
        bo_handle, res_id, size
    );
    0
}

// ── DRM_IOCTL_VIRTGPU_CONTEXT_INIT ───────────────────────────────────────────

// ponytail: Venus Vulkan path. Parses the set-param array (capset id + debug
// name; ring params accepted but ignored), creates the host context, and
// returns 0 — Mesa treats any nonzero ioctl result as failure (the ctx id
// stays kernel-side; submit routing is a later step).
pub fn handle_virtgpu_context_init(argp: u64) -> u64 {
    handle_virtgpu_context_init_file(argp, 0)
}

/// `DRM_IOCTL_VIRTGPU_CONTEXT_INIT` with the calling open file known.
///
/// `file_id` is the key Linux uses (`vfpriv->ctx_id`): two fds of one process
/// are independent clients, so the second `CONTEXT_INIT` for the same capset
/// must succeed on the second fd instead of reporting EEXIST. `file_id == 0`
/// is the legacy no-file call and keeps the old pid-keyed behaviour.
pub fn handle_virtgpu_context_init_file(argp: u64, file_id: u64) -> u64 {
    if !vr_write(argp, core::mem::size_of::<DrmVirtgpuContextInit>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmVirtgpuContextInit) };

    if req.num_params == 0 || req.num_params > 16 || req.ctx_set_params == 0 {
        return EINVAL;
    }
    let params_len = (req.num_params as usize) * core::mem::size_of::<DrmVirtgpuContextSetParam>();
    if !vr_read(req.ctx_set_params, params_len) {
        return EFAULT;
    }

    let mut capset_id: u64 = 0;
    // The ring count the client declared. One ring is the default: a virgl
    // client never sets NUM_RINGS, and upstream's own default (num_rings
    // stays 0, so *any* RING_IDX submit is rejected) is stricter than
    // anything a client needs.
    let mut num_rings: u32 = 1;
    let mut name = String::from("venus_context");
    for i in 0..req.num_params as usize {
        let p = unsafe {
            &*((req.ctx_set_params as *const DrmVirtgpuContextSetParam).add(i))
        };
        match p.param {
            VIRTGPU_CONTEXT_PARAM_CAPSET_ID => capset_id = p.value,
            VIRTGPU_CONTEXT_PARAM_DEBUG_NAME => {
                if p.value != 0 && vr_read(p.value, 64) {
                    let mut buf = vec![0u8; 64];
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            p.value as *const u8,
                            buf.as_mut_ptr(),
                            64,
                        );
                    }
                    let len = buf.iter().position(|&b| b == 0).unwrap_or(64);
                    if let Ok(s) = core::str::from_utf8(&buf[..len]) {
                        if !s.is_empty() {
                            name = String::from(s);
                        }
                    }
                }
            }
            VIRTGPU_CONTEXT_PARAM_NUM_RINGS => {
                // Upstream: `vfpriv->num_rings = value` (with a cap of
                // MAX_RINGS), and the execbuffer ioctl then rejects any
                // ring_idx >= num_rings. This is the parameter a Venus client
                // uses to say "I have two rings"; dropping it made every
                // out-ring submit fail with -EINVAL.
                if p.value == 0 || p.value > MAX_RINGS as u64 {
                    crate::dprintln!(
                        "[VIRTGPU] context_init: bad NUM_RINGS value {}",
                        p.value
                    );
                    return EINVAL;
                }
                num_rings = p.value as u32;
            }
            // The poll-rings mask only affects which rings the client wants
            // to be notified about. We do not implement ring polling, so it
            // is accepted and ignored -- but it must not be an error, or the
            // client's whole context_init fails.
            VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK => {}
            _ => {
                crate::dprintln!("[VIRTGPU] context_init: unknown parameter 0x{:x}", p.param);
                return EINVAL;
            }
        }
    }

    if capset_id != VIRTIO_GPU_CAPSET_VIRGL as u64
        && capset_id != VIRTIO_GPU_CAPSET_VIRGL2 as u64
        && capset_id != VIRTIO_GPU_CAPSET_VENUS as u64
    {
        crate::dprintln!("[VIRTGPU] context_init: unknown capset {}", capset_id);
        return EINVAL;
    }

    // Linux keeps context state per open file and rejects a second
    // CONTEXT_INIT on the same file with -EEXIST (`if (vfpriv->ctx_id)
    // return -EEXIST`, virtgpu_ioctl.c:602-606). The table is shared, so the
    // key is (owner_file, capset) whenever the dispatcher passes the file:
    // two fds of one process each get their own context (PARITY #5), and each
    // is destroyed at its file's last close (`release_file_contexts`).
    //
    // `file_id == 0` is the legacy no-file call: it keeps the old
    // (pid, capset) key so single-client behaviour is unchanged. A legacy
    // entry (owner_file == 0) and a file-keyed one can coexist in that
    // transition; the file-keyed path ignores the legacy one deliberately,
    // because it cannot tell which fd it came from.
    //
    // The entry is reserved BEFORE the host create so the check and the claim
    // are one step under one manager lock. Inserting only afterwards would let
    // two concurrent inits both pass the check and both create host contexts;
    // a submit that finds the entry while the host create is still in flight
    // can at worst fail that one submit, and the entry is removed again below
    // when the create fails.
    let me = calling_pid();
    let ctx_id = {
        let mut mgr = VIRTGPU_MANAGER.lock();
        let duplicate = mgr.contexts.values().any(|c| {
            c.capset_id == capset_id as u32
                && if file_id != 0 {
                    c.owner_file == file_id
                } else {
                    c.owner_pid == me
                }
        });
        if duplicate {
            crate::dprintln!(
                "[VIRTGPU] context_init: EEXIST file={} pid={} capset={}",
                file_id,
                me,
                capset_id
            );
            return EEXIST;
        }
        let ctx_id = mgr.alloc_ctx_id();
        mgr.contexts.insert(ctx_id, VirtgpuContext {
            ctx_id,
            nlen: name.len() as u32,
            debug_name: name.clone(),
            attached_resources: Vec::new(),
            capset_id: capset_id as u32,
            num_rings,
            owner_pid: me,
            owner_file: file_id,
        });
        ctx_id
    };

    let ok = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        if let Some(g) = gpu.as_mut() {
            // ponytail: QEMU forwards context_init as virglrenderer's ctx
            // flags (capset = flags & MASK) — pass the capset through so the
            // host creates a Venus context, not virgl. init=0 would silently
            // build the wrong type and the ring never heartbeats.
            g.ctx_create(ctx_id, capset_id as u32, &name)
        } else {
            false
        }
    };
    if !ok {
        crate::dprintln!("[VIRTGPU] context_init(id={}) failed on host", ctx_id);
        // Release the reservation: nothing on the host exists for it, and a
        // stale entry would make the client's retry report EEXIST forever.
        VIRTGPU_MANAGER.lock().contexts.remove(&ctx_id);
        return EINVAL;
    }

    crate::dprintln!("[VIRTGPU] context_init created id={} capset={}", ctx_id, capset_id);
    0
}

/// Tear down one host 3D context: detach every resource recorded as attached
/// to it, send CTX_DESTROY, and drop the manager entry.
///
/// This is the host half of the context lifecycle. Removing the manager entry
/// alone (what process cleanup does today) leaves the host context -- and every
/// host resource reference it holds -- alive until QEMU exits, so an attached
/// resource can never actually be freed.
///
/// Returns true only when the context existed and the host accepted the
/// destroy. Caller must hold no `GLOBAL_VIRTIO_GPU` or `VIRTGPU_MANAGER` lock.
pub fn destroy_context(ctx_id: u32) -> bool {
    let ctx = {
        let mut mgr = VIRTGPU_MANAGER.lock();
        // Taken out first so no new submit can be routed to a context that is
        // being torn down.
        mgr.take_context(ctx_id)
    };
    let Some(ctx) = ctx else {
        return false;
    };
    let mut gpu = GLOBAL_VIRTIO_GPU.lock();
    let Some(g) = gpu.as_mut() else {
        // Put it back: the host still has the context, so dropping the entry
        // here would leak it permanently.
        VIRTGPU_MANAGER.lock().contexts.insert(ctx_id, ctx);
        return false;
    };
    let mut remaining: Vec<u32> = Vec::new();
    for res_id in ctx.attached_resources.iter().copied() {
        if !g.ctx_detach_resource(ctx_id, res_id) {
            crate::dprintln!(
                "[VIRTGPU] destroy_context ctx={} detach res={} failed",
                ctx_id,
                res_id
            );
            remaining.push(res_id);
        }
    }
    let ok = g.ctx_destroy(ctx_id);
    crate::dprintln!(
        "[VIRTGPU] destroy_context ctx={} attached={} host_ok={}",
        ctx_id,
        ctx.attached_resources.len(),
        ok
    );
    if !ok {
        // The host refused (or never answered) the destroy; keep the entry so
        // a later attempt still knows the context and the resources it still
        // holds (successfully detached ones are dropped from the list).
        let mut ctx = ctx;
        ctx.attached_resources = remaining;
        VIRTGPU_MANAGER.lock().contexts.insert(ctx_id, ctx);
    }
    ok
}

/// Destroy every host context owned by one DRM open file.
///
/// The last-close half of per-file context keying. Linux drops
/// `vfpriv->ctx_id` in its file release; keeping the guest entry (or only
/// dropping it, as process cleanup does) leaves the host context -- and every
/// host resource reference it holds -- alive until QEMU exits.
///
/// MUST be called from the open-file release path
/// (`drivers/drm/mod.rs:release_file_resources`, reached from
/// `syncobj::release_file`), with no `GLOBAL_DRM`, `GLOBAL_VIRTIO_GPU` or
/// `VIRTGPU_MANAGER` lock held: `destroy_context` takes the latter two and
/// issues host commands. `release_file_resources` holds no DRM lock at its end,
/// which is where the call belongs. That file is outside this worker's globs --
/// see PARITY-IMPL3.md.
///
/// Only contexts whose `owner_file` is exactly `file_id` are touched. Legacy
/// entries (`owner_file == 0`) stay for process cleanup, which is also the
/// only remaining path for them.
pub fn release_file_contexts(file_id: u64) {
    if file_id == 0 {
        return;
    }
    let ids: Vec<u32> = {
        let mgr = VIRTGPU_MANAGER.lock();
        mgr.contexts
            .iter()
            .filter(|(_, c)| c.owner_file == file_id)
            .map(|(id, _)| *id)
            .collect()
    };
    for id in ids {
        let ok = destroy_context(id);
        crate::dprintln!(
            "[VIRTGPU] release file={} context={} host_destroy={}",
            file_id,
            id,
            ok
        );
    }
}

pub fn handle_virtgpu_transfer_to_host(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmVirtgpu3dTransfer>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmVirtgpu3dTransfer) };
    // drm_gem_object_lookup: foreign handle -> ENOENT.
    if !crate::drivers::drm::file_holds_handle(file_id, req.bo_handle) {
        return ENOENT;
    }
    let (res_id, res_size, ctx_id) = {
        let mgr = VIRTGPU_MANAGER.lock();
        match mgr.resources.get(&req.bo_handle) {
            Some(r) => (r.res_id, r.size, r.ctx_id),
            None => return ENOENT,
        }
    };
    if res_size > 0 && (req.offset as u64) >= res_size {
        return EINVAL;
    }
    let box_ = VirtioGpuBox {
        x: req.box_.x,
        y: req.box_.y,
        z: req.box_.z,
        w: req.box_.w,
        h: req.box_.h,
        d: req.box_.d,
    };
    // Linux allows stride == 0 (for 1D/buffer transfers) and layer_stride == 0
    // (for 2D textures); do not reject them with EINVAL.
    crate::dprintln!(
        "[VIRTGPU] transfer_to_host bo={} rid={} ctx={} box=[{},{},{} {}x{}x{}] off={} stride={} lstride={}",
        req.bo_handle, res_id, ctx_id, box_.x, box_.y, box_.z, box_.w, box_.h, box_.d, req.offset, req.stride, req.layer_stride
    );
    let ok = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        if let Some(g) = gpu.as_mut() {
            g.transfer_to_host_3d(ctx_id, res_id, box_, req.offset as u64, req.level, req.stride, req.layer_stride)
        } else {
            false
        }
    };
    if ok { 0 } else { EINVAL }
}

pub fn handle_virtgpu_transfer_from_host(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmVirtgpu3dTransfer>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmVirtgpu3dTransfer) };
    // drm_gem_object_lookup: foreign handle -> ENOENT.
    if !crate::drivers::drm::file_holds_handle(file_id, req.bo_handle) {
        return ENOENT;
    }
    let (res_id, res_size, ctx_id) = {
        let mgr = VIRTGPU_MANAGER.lock();
        match mgr.resources.get(&req.bo_handle) {
            Some(r) => (r.res_id, r.size, r.ctx_id),
            None => return ENOENT,
        }
    };
    if res_size > 0 && (req.offset as u64) >= res_size {
        return EINVAL;
    }
    let box_ = VirtioGpuBox {
        x: req.box_.x,
        y: req.box_.y,
        z: req.box_.z,
        w: req.box_.w,
        h: req.box_.h,
        d: req.box_.d,
    };
    // Basic validation of transfer parameters. Linux/virtio accepts stride==0 and
    // layer_stride==0: the host virglrenderer computes the tight row/layer stride
    // from the box. Rejecting stride==0 here (as a fixed "invalid" marker) would
    // reject every "let the host compute it" readback Mesa issues. Only a
    // non-zero layer_stride smaller than a non-zero stride is genuinely
    // inconsistent.
    if req.stride != 0 && req.layer_stride != 0 && req.layer_stride < req.stride {
        crate::dprintln!("[VIRTGPU] transfer_from_host: invalid stride ({}) or layer_stride ({})", req.stride, req.layer_stride);
        return EINVAL;
    }
    crate::dprintln!(
        "[VIRTGPU] transfer_from_host bo={} rid={} ctx={} box=[{},{},{} {}x{}x{}] off={} stride={} lstride={}",
        req.bo_handle, res_id, ctx_id, box_.x, box_.y, box_.z, box_.w, box_.h, box_.d, req.offset, req.stride, req.layer_stride
    );
    let ok = {
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        if let Some(g) = gpu.as_mut() {
            g.transfer_from_host_3d_ctx(ctx_id, res_id, box_, req.offset as u64, req.level, req.stride, req.layer_stride)
        } else {
            false
        }
    };
    if ok { 0 } else { EINVAL }
}

/// Returns the primary virgl rendering context id (non-Venus), if one exists.
///
/// NOTE: this helper is currently unused. It was only called by the pinned
/// scanout path (`resource_copy_region_3d`), which the Linux rewrite removed
/// because Linux has no equivalent. Kept because a caller needing "the current
/// virgl context" will want it, and because the alternative is for someone to
/// re-derive the same lookup inline.
///
/// It previously ended in `.unwrap_or(1)`, which would invent a context id that
/// the host had never been told about -- so every `CTX_ATTACH_RESOURCE` and
/// `SUBMIT_3D` addressed to it would be rejected host-side while the submit
/// still reported success. That is the "every command succeeds and nothing
/// appears" shape already documented for `CTX_ATTACH_RESOURCE`.
///
/// It is `Option` for that reason: no context must be `None`, never a guess.
/// Note that `handle_virtgpu_execbuffer` does NOT use this -- it creates a
/// virgl context implicitly on the first non-RING_IDX submit, exactly as Linux
/// does, because a virgl client has no ioctl with which to ask for one.
pub fn get_virgl_ctx_id() -> Option<u32> {
    let mgr = VIRTGPU_MANAGER.lock();
    mgr.contexts
        .iter()
        .filter(|(_, c)| c.capset_id != VIRTIO_GPU_CAPSET_VENUS)
        .map(|(id, _)| *id)
        .min()
}

// ── DRM_IOCTL_WAIT_VBLANK (non-blocking) ─────────────────────────────────────
//
// There is no vblank IRQ on this display. The DRM core already queues a vblank
// event at flip time (`drm/mod.rs:queue_flip_event`), and that event edge is
// the clock (`virtio/gpu.rs:record_vblank` / `current_vblank`). WAIT_VBLANK
// therefore reports the current counter and timestamp and NEVER parks: a
// blocking KMS wait was the black-screen regression (STATUS.md), so a blocking
// implementation is explicitly rejected, not merely avoided.

/// `_DRM_VBLANK_RELATIVE` (<drm/drm.h>): `sequence` is a delta from now.
pub const DRM_VBLANK_RELATIVE: u32 = 0x1;
/// `_DRM_VBLANK_HIGH_CRTC_MASK`: CRTC index in bits 1..=5.
pub const DRM_VBLANK_HIGH_CRTC_MASK: u32 = 0x3e;
/// `_DRM_VBLANK_EVENT`: queue an event instead of waiting.
pub const DRM_VBLANK_EVENT: u32 = 0x0400_0000;
/// `_DRM_VBLANK_FLIP`: the scheduled buffer swap should flip.
pub const DRM_VBLANK_FLIP: u32 = 0x0800_0000;
/// `_DRM_VBLANK_NEXTONMISS`: if the target was missed, aim at the next one.
pub const DRM_VBLANK_NEXTONMISS: u32 = 0x1000_0000;
/// `_DRM_VBLANK_SECONDARY`: use the secondary display controller.
pub const DRM_VBLANK_SECONDARY: u32 = 0x2000_0000;
/// `_DRM_VBLANK_SIGNAL`: signal instead of blocking -- unsupported upstream
/// and here (`<drm/drm.h>`: "Send signal instead of blocking, unsupported").
pub const DRM_VBLANK_SIGNAL: u32 = 0x4000_0000;

/// `union drm_wait_vblank` (<drm/drm.h>, the WAIT_VBLANK argument): the
/// request and the reply overlap in one 24-byte payload.
///
/// ```text
/// offset  0: type      (enum drm_vblank_seq_type, 4 bytes)
/// offset  4: sequence  (unsigned int)
/// offset  8: signal    (unsigned long, request) / tval_sec (long, reply)
/// offset 16: tval_usec (long, reply only -- the request member is 16 bytes,
///            but the ioctl copies the whole union in both directions)
/// ```
///
/// `long` is 8 bytes on x86-64. The layout is pinned by a unit test below.
/// This mirrors `<drm/drm.h>`; it lives here rather than in `drm-uapi` only
/// because that crate is outside this worker's globs (PARITY-IMPL3.md).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrmWaitVblank {
    pub type_: u32,
    pub sequence: u32,
    /// Request: `signal`; reply: `tval_sec`.
    pub tval_sec: i64,
    /// Reply only.
    pub tval_usec: i64,
}

/// `DRM_IOCTL_WAIT_VBLANK` = `DRM_IOWR(0x3a, union drm_wait_vblank)`.
///
/// Computed from the `_IOC` encoding -- direction RW, type `'d'`, nr `0x3a`,
/// size 24 -- never a literal (AGENTS.md §0). It belongs in `drm-uapi` with
/// the other request numbers; until that crate is edited,
/// `drm/mod.rs` can dispatch on `virtgpu::DRM_IOCTL_WAIT_VBLANK`.
pub const DRM_IOCTL_WAIT_VBLANK: u64 = wait_vblank_ioctl();

const fn wait_vblank_ioctl() -> u64 {
    const IOC_NRSHIFT: u32 = 0;
    const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + 8;
    const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + 8;
    const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + 14;
    // _IOC_READ | _IOC_WRITE
    const IOC_RW: u64 = 3;
    let dir = IOC_RW << IOC_DIRSHIFT;
    let ty = (b'd' as u64) << IOC_TYPESHIFT;
    let nr = 0x3au64 << IOC_NRSHIFT;
    let size = (core::mem::size_of::<DrmWaitVblank>() as u64) << IOC_SIZESHIFT;
    dir | ty | nr | size
}

/// Decoded WAIT_VBLANK request -- the pure part, no blocking decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitVblankPlan {
    /// CRTC index from the high bits (0..=31; bit 0 is the wait type).
    pub crtc: u32,
    pub relative: bool,
    pub event: bool,
    pub signal: bool,
    /// Sequence the client asked to reach, resolved against `current`.
    pub target: u32,
    /// True when the target is in the future -- where a blocking Linux
    /// implementation would park. The handler never does.
    pub would_block: bool,
}

/// Decode one WAIT_VBLANK request against the current vblank counter.
pub fn wait_vblank_plan(req_type: u32, req_sequence: u32, current: u32) -> WaitVblankPlan {
    let crtc = (req_type & DRM_VBLANK_HIGH_CRTC_MASK) >> 1;
    let relative = req_type & DRM_VBLANK_RELATIVE != 0;
    let target = if relative {
        current.saturating_add(req_sequence)
    } else {
        req_sequence
    };
    WaitVblankPlan {
        crtc,
        relative,
        event: req_type & DRM_VBLANK_EVENT != 0,
        signal: req_type & DRM_VBLANK_SIGNAL != 0,
        target,
        would_block: target > current,
    }
}

/// `DRM_IOCTL_WAIT_VBLANK`, answered without ever parking.
///
/// Fills the reply with the current vblank sequence and timestamp (from
/// `virtio/gpu.rs:current_vblank`) and returns 0. ABSOLUTE, RELATIVE and
/// EVENT requests all get the same non-blocking answer; the flags are decoded
/// by `wait_vblank_plan` and only `_DRM_VBLANK_SIGNAL` is refused (EINVAL,
/// unsupported by definition).
///
/// EVENT note: no per-request event is queued here -- the DRM event queue is
/// private to the DRM core and already emits VBLANK/FLIP_COMPLETE at flip
/// time, which is what a compositor consumes. A client that blocks on the
/// WAIT_VBLANK event itself would not get one; that is the documented cost of
/// not adding a second event source.
pub fn handle_wait_vblank(argp: u64) -> u64 {
    let size = core::mem::size_of::<DrmWaitVblank>();
    // _IOWR: the request is read, the reply written back over it.
    if !vr_read(argp, size) || !vr_write(argp, size) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmWaitVblank) };
    let (current, tv_sec, tv_usec) =
        crate::drivers::virtio::gpu::current_vblank();
    let plan = wait_vblank_plan(req.type_, req.sequence, current);
    if plan.signal {
        crate::dprintln!("[VIRTGPU] wait_vblank: _DRM_VBLANK_SIGNAL unsupported");
        return EINVAL;
    }
    if plan.event {
        crate::dprintln!(
            "[VIRTGPU] wait_vblank: EVENT answered with seq={} (no per-request event; flip events serve the queue)",
            current
        );
    }
    // Reply: sequence/time of the last vblank edge. `type` is left as the
    // request wrote it (the reply field starts at the same offset), which is
    // the echo Linux's reply carries.
    req.sequence = current;
    req.tval_sec = tv_sec;
    req.tval_usec = tv_usec;
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(id: u32, pid: u64, file: u64, capset: u32, rings: u32) -> VirtgpuContext {
        VirtgpuContext {
            ctx_id: id,
            nlen: 1,
            debug_name: String::from("test"),
            attached_resources: Vec::new(),
            capset_id: capset,
            num_rings: rings,
            owner_pid: pid,
            owner_file: file,
        }
    }

    #[test]
    fn caller_context_routing_prefers_the_open_file() {
        let mut mgr = VirtgpuManager::new();
        // Two fds of one process, same capset: PARITY #5's case.
        mgr.contexts.insert(1, ctx(1, 100, 7, VIRTIO_GPU_CAPSET_VENUS, 2));
        mgr.contexts.insert(2, ctx(2, 100, 8, VIRTIO_GPU_CAPSET_VENUS, 1));
        assert_eq!(caller_owns_ctx_for_file(&mgr, 100, 7, true), Some(1));
        assert_eq!(caller_owns_ctx_for_file(&mgr, 100, 8, true), Some(2));
        // A third file does not borrow either fd's context...
        assert_eq!(caller_owns_ctx_for_file(&mgr, 100, 9, true), None);
        // ...but the legacy helper keeps the old pid-wide answer.
        assert_eq!(caller_owns_ctx(&mgr, 100, true), Some(1));
        assert_eq!(caller_num_rings_for_file(&mgr, 100, 7), 2);
        assert_eq!(caller_num_rings_for_file(&mgr, 100, 8), 1);
    }

    #[test]
    fn caller_context_routing_falls_back_to_legacy_pid_entries() {
        let mut mgr = VirtgpuManager::new();
        // A context with no file owner (created before the dispatcher passed
        // a file id) is still reachable by pid.
        mgr.contexts.insert(5, ctx(5, 100, 0, VIRTIO_GPU_CAPSET_VIRGL, 3));
        assert_eq!(caller_owns_ctx_for_file(&mgr, 100, 7, false), Some(5));
        assert_eq!(caller_num_rings_for_file(&mgr, 100, 7), 3);
        // Another process's legacy context is not.
        assert_eq!(caller_owns_ctx_for_file(&mgr, 200, 7, false), None);
    }

    #[test]
    fn wait_vblank_payload_layout_matches_drm_h() {
        use core::mem::{offset_of, size_of};
        // union drm_wait_vblank: 24 bytes on x86-64 (the reply member).
        assert_eq!(size_of::<DrmWaitVblank>(), 24);
        assert_eq!(offset_of!(DrmWaitVblank, type_), 0);
        assert_eq!(offset_of!(DrmWaitVblank, sequence), 4);
        assert_eq!(offset_of!(DrmWaitVblank, tval_sec), 8);
        assert_eq!(offset_of!(DrmWaitVblank, tval_usec), 16);
    }

    #[test]
    fn wait_vblank_ioctl_number_matches_drm_h() {
        // DRM_IOWR(0x3a, union drm_wait_vblank) as <drm/drm.h> expands it.
        assert_eq!(DRM_IOCTL_WAIT_VBLANK, 0xC018_643A);
    }

    #[test]
    fn wait_vblank_plan_decodes_flags() {
        // Absolute: the requested sequence itself.
        let p = wait_vblank_plan(0, 42, 10);
        assert_eq!((p.crtc, p.relative, p.event, p.signal), (0, false, false, false));
        assert_eq!((p.target, p.would_block), (42, true));
        // Relative: a delta from the current counter.
        let p = wait_vblank_plan(DRM_VBLANK_RELATIVE, 5, 10);
        assert_eq!((p.target, p.would_block), (15, true));
        let p = wait_vblank_plan(DRM_VBLANK_RELATIVE, 0, 10);
        assert_eq!((p.target, p.would_block), (10, false), "already there");
        // EVENT composes with the wait type; it is decoded, not waited on.
        let p = wait_vblank_plan(DRM_VBLANK_EVENT | DRM_VBLANK_RELATIVE, 1, 10);
        assert!(p.event && p.relative);
        assert_eq!(p.target, 11);
        // High CRTC bits are not part of the wait type.
        let p = wait_vblank_plan(DRM_VBLANK_RELATIVE | (3 << 1), 0, 10);
        assert_eq!(p.crtc, 3);
        assert!(p.relative);
        // SIGNAL is decoded so the handler can refuse it.
        let p = wait_vblank_plan(DRM_VBLANK_SIGNAL, 0, 10);
        assert!(p.signal);
    }
}
