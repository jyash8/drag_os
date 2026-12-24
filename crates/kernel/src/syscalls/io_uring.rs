//! io_uring implementation (Linux ABI).
//!
//! The user-visible contract is liburing's:
//!
//! ```c
//! int fd = io_uring_setup(entries, &p);
//! sq_ring = mmap(NULL, sz, PROT_READ|PROT_WRITE, MAP_SHARED, fd, IORING_OFF_SQ_RING);
//! cq_ring = mmap(NULL, sz, PROT_READ|PROT_WRITE, MAP_SHARED, fd, IORING_OFF_CQ_RING);
//! sqes   = mmap(NULL, sz, PROT_READ|PROT_WRITE, MAP_SHARED, fd, IORING_OFF_SQES);
//! ```
//!
//! so the ring fd must support `mmap` at three distinct file offsets, and
//! `params.sq_off` / `params.cq_off` must be byte offsets *within the mapped
//! region*, not offsets into some kernel-private header.
//!
//! The layout follows Linux exactly (include/uapi/linux/io_uring.h):
//!
//! ```text
//! SQ ring region (IORING_OFF_SQ_RING), one page:
//!   0x00 u32 head            (kernel writes, user reads)
//!   0x04 u32 tail            (user writes, kernel reads)
//!   0x08 u32 ring_mask
//!   0x0c u32 ring_entries
//!   0x10 u32 flags
//!   0x14 u32 dropped
//!   0x18 u32 array[]         (sq_entries indices into the SQE array)
//!
//! CQ ring region (IORING_OFF_CQ_RING), one page:
//!   0x00 u32 head
//!   0x04 u32 tail
//!   0x08 u32 ring_mask
//!   0x0c u32 ring_entries
//!   0x10 u32 overflow
//!   0x14 u32 flags
//!   0x18 u32 cqes[]          (cq_entries completion entries)
//!
//! SQE array (IORING_OFF_SQES), sq_entries * 64 bytes
//! ```
//!
//! `IORING_FEAT_SINGLE_MMAP` IS advertised (Task 7): the SQ ring pages and
//! CQ ring pages are one contiguous allocation, the CQ ring lives right
//! after the SQ ring in a single mapping, and `cq_off` values are rebased
//! onto that mapping. The old CQ-offset mmap still maps the CQ pages for
//! clients that ignore the feature.

use super::*;
use alloc::sync::Arc;
use alloc::vec;
use crate::fs::vfs::{OpenFile, VNode};
use crate::memory::space::{mapper_for, validate_user_read_range, validate_user_write_range};
use crate::memory::vma::MAP_PRIVATE;
use shared::memory::allocator::FrameAllocator;

// io_uring opcode constants (Linux values, include/uapi/linux/io_uring.h
// enum io_uring_op; numbering is ABI — do not renumber).
pub const IORING_OP_NOP: u8 = 0;
pub const IORING_OP_READV: u8 = 1;
pub const IORING_OP_WRITEV: u8 = 2;
pub const IORING_OP_FSYNC: u8 = 3;
pub const IORING_OP_READ_FIXED: u8 = 4;
pub const IORING_OP_WRITE_FIXED: u8 = 5;
pub const IORING_OP_POLL_ADD: u8 = 6;
pub const IORING_OP_POLL_REMOVE: u8 = 7;
pub const IORING_OP_SYNC_FILE_RANGE: u8 = 8;
pub const IORING_OP_SENDMSG: u8 = 9;
pub const IORING_OP_RECVMSG: u8 = 10;
pub const IORING_OP_TIMEOUT: u8 = 11;
pub const IORING_OP_TIMEOUT_REMOVE: u8 = 12;
pub const IORING_OP_ACCEPT: u8 = 13;
pub const IORING_OP_ASYNC_CANCEL: u8 = 14;
pub const IORING_OP_LINK_TIMEOUT: u8 = 15;
pub const IORING_OP_CONNECT: u8 = 16;
pub const IORING_OP_FALLOCATE: u8 = 17;
pub const IORING_OP_OPENAT: u8 = 18;
pub const IORING_OP_CLOSE: u8 = 19;
pub const IORING_OP_FILES_UPDATE: u8 = 20;
pub const IORING_OP_STATX: u8 = 21;
pub const IORING_OP_READ: u8 = 22;
pub const IORING_OP_WRITE: u8 = 23;
pub const IORING_OP_FADVISE: u8 = 24;
pub const IORING_OP_MADVISE: u8 = 25;
pub const IORING_OP_SEND: u8 = 26;
pub const IORING_OP_RECV: u8 = 27;
pub const IORING_OP_OPENAT2: u8 = 28;
pub const IORING_OP_EPOLL_CTL: u8 = 29;
pub const IORING_OP_SPLICE: u8 = 30;
pub const IORING_OP_PROVIDE_BUFFERS: u8 = 31;
pub const IORING_OP_REMOVE_BUFFERS: u8 = 32;
pub const IORING_OP_TEE: u8 = 33;
pub const IORING_OP_SHUTDOWN: u8 = 34;
pub const IORING_OP_RENAMEAT: u8 = 35;
pub const IORING_OP_UNLINKAT: u8 = 36;
pub const IORING_OP_MKDIRAT: u8 = 37;
pub const IORING_OP_SYMLINKAT: u8 = 38;
pub const IORING_OP_LINKAT: u8 = 39;
pub const IORING_OP_MSG_RING: u8 = 40;
pub const IORING_OP_FSETXATTR: u8 = 41;
pub const IORING_OP_SETXATTR: u8 = 42;
pub const IORING_OP_FGETXATTR: u8 = 43;
pub const IORING_OP_GETXATTR: u8 = 44;
pub const IORING_OP_SOCKET: u8 = 45;
pub const IORING_OP_URING_CMD: u8 = 46;
pub const IORING_OP_SEND_ZC: u8 = 47;
pub const IORING_OP_SENDMSG_ZC: u8 = 48;
pub const IORING_OP_READ_MULTISHOT: u8 = 49;
pub const IORING_OP_WAITID: u8 = 50;
pub const IORING_OP_FUTEX_WAIT: u8 = 51;
pub const IORING_OP_FUTEX_WAKE: u8 = 52;
pub const IORING_OP_FUTEX_WAITV: u8 = 53;
pub const IORING_OP_FIXED_FD_INSTALL: u8 = 54;
pub const IORING_OP_FTRUNCATE: u8 = 55;
pub const IORING_OP_BIND: u8 = 56;
pub const IORING_OP_LISTEN: u8 = 57;
pub const IORING_OP_RECV_ZC: u8 = 58;
pub const IORING_OP_EPOLL_WAIT: u8 = 59;
pub const IORING_OP_READV_FIXED: u8 = 60;
pub const IORING_OP_WRITEV_FIXED: u8 = 61;
pub const IORING_OP_PIPE: u8 = 62;
pub const IORING_OP_NOP128: u8 = 63;
pub const IORING_OP_URING_CMD128: u8 = 64;

// io_uring_flags
pub const IOSQE_FIXED_FILE: u8 = 1 << 0;
pub const IOSQE_IO_DRAIN: u8 = 1 << 1;
pub const IOSQE_IO_LINK: u8 = 1 << 2;
pub const IOSQE_IO_HARDLINK: u8 = 1 << 3;
pub const IOSQE_ASYNC: u8 = 1 << 4;
pub const IOSQE_BUFFER_SELECT: u8 = 1 << 5;

pub const IORING_CQE_F_MORE: u32 = 1 << 1;
pub const IORING_CQE_F_BUFFER: u32 = 1 << 0;

// sqe->timeout_flags (rw_flags union)
pub const IORING_TIMEOUT_ABS: u32 = 1 << 0;
pub const IORING_TIMEOUT_ETIME_SUCCESS: u32 = 1 << 5;
pub const IORING_TIMEOUT_IMMEDIATE_ARG: u32 = 1 << 7;

// POLL_ADD: multishot bit is in sqe->len; mask is poll32_events (rw_flags).
pub const IORING_POLL_ADD_MULTI: u32 = 1 << 0;
// RECV multishot bit lives in sqe->ioprio.
pub const IORING_RECV_MULTISHOT: u16 = 1 << 1;

// Negative errnos posted in CQE res (values from asm-generic/errno.h).
pub const ECANCELED: i64 = -125;
pub const EAGAIN_NEG: i64 = -11;
pub const ETIME_NEG: i64 = -62;
pub const ENOBUFS_NEG: i64 = -105;

// io_uring_setup flags (Linux 6.12 values)
pub const IORING_SETUP_IOPOLL: u32 = 1 << 0;
pub const IORING_SETUP_SQPOLL: u32 = 1 << 1;
pub const IORING_SETUP_SQ_AFF: u32 = 1 << 2;
pub const IORING_SETUP_CQSIZE: u32 = 1 << 3;
pub const IORING_SETUP_CLAMP: u32 = 1 << 4;
pub const IORING_SETUP_ATTACH_WQ: u32 = 1 << 5;
pub const IORING_SETUP_R_DISABLED: u32 = 1 << 6;
pub const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;
pub const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
pub const IORING_SETUP_TASKRUN_FLAG: u32 = 1 << 9;
pub const IORING_SETUP_SQE128: u32 = 1 << 10;
pub const IORING_SETUP_CQE32: u32 = 1 << 11;
pub const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
pub const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;
pub const IORING_SETUP_NO_MMAP: u32 = 1 << 14;

// io_uring features
pub const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;
pub const IORING_FEAT_NODROP: u32 = 1 << 1;
pub const IORING_FEAT_SUBMIT_STABLE: u32 = 1 << 2;
pub const IORING_FEAT_RW_CUR_POS: u32 = 1 << 3;
pub const IORING_FEAT_CUR_PERSONALITY: u32 = 1 << 4;
pub const IORING_FEAT_FAST_POLL: u32 = 1 << 5;
pub const IORING_FEAT_POLL_32BITS: u32 = 1 << 6;
pub const IORING_FEAT_SQPOLL_NONFIXED: u32 = 1 << 7;
pub const IORING_FEAT_EXT_ARG: u32 = 1 << 8;
pub const IORING_FEAT_NATIVE_WORKERS: u32 = 1 << 9;
pub const IORING_FEAT_RSRC_TAGS: u32 = 1 << 10;

// io_uring_register opcodes (Linux 6.12 enum io_uring_register_op).
// NOTE: these were previously shifted by the missing UNREGISTER_*
// entries — liburing sends FILES=2 etc.
pub const IORING_REGISTER_BUFFERS: u32 = 0;
pub const IORING_UNREGISTER_BUFFERS: u32 = 1;
pub const IORING_REGISTER_FILES: u32 = 2;
pub const IORING_UNREGISTER_FILES: u32 = 3;
pub const IORING_REGISTER_EVENTFD: u32 = 4;
pub const IORING_UNREGISTER_EVENTFD: u32 = 5;
pub const IORING_REGISTER_FILES_UPDATE: u32 = 6;
pub const IORING_REGISTER_EVENTFD_ASYNC: u32 = 7;
pub const IORING_REGISTER_PROBE: u32 = 8;
pub const IORING_REGISTER_PERSONALITY: u32 = 9;
pub const IORING_UNREGISTER_PERSONALITY: u32 = 10;
pub const IORING_REGISTER_RESTRICTIONS: u32 = 11;
pub const IORING_REGISTER_ENABLE_RINGS: u32 = 12;
pub const IORING_REGISTER_FILES2: u32 = 13;
pub const IORING_REGISTER_FILES_UPDATE2: u32 = 14;
pub const IORING_REGISTER_BUFFERS2: u32 = 15;
pub const IORING_REGISTER_BUFFERS_UPDATE: u32 = 16;
pub const IORING_REGISTER_IOWQ_AFF: u32 = 17;
pub const IORING_REGISTER_IOWQ_MAX_WORKERS: u32 = 19;
pub const IORING_REGISTER_RING_FDS: u32 = 20;
pub const IORING_REGISTER_PBUF_RING: u32 = 22;
pub const IORING_REGISTER_PBUF_STATUS: u32 = 26;
pub const IORING_REGISTER_CLOCK: u32 = 29;

// io_uring_enter flags (Linux 6.12)
pub const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
pub const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;
pub const IORING_ENTER_SQ_WAIT: u32 = 1 << 2;
pub const IORING_ENTER_EXT_ARG: u32 = 1 << 3;
pub const IORING_ENTER_REGISTERED_RING: u32 = 1 << 4;

// mmap file offsets (Linux)
pub const IORING_OFF_SQ_RING: u64 = 0;
pub const IORING_OFF_CQ_RING: u64 = 0x8000000;
pub const IORING_OFF_SQES: u64 = 0x10000000;

/// Mask for the "which region" part of an mmap offset.
const IORING_OFF_MMAP_MASK: u64 = 0xf0000000;

// io_uring_sqe (64 bytes, matches Linux ABI)
//
// The tail fields matter: the SQE stride is 64 bytes, so a struct that is
// short by even one field shifts every later SQE and makes the client read
// garbage user_data. Layout (from include/uapi/linux/io_uring.h):
//
//   0  opcode      u8      32  user_data   u64
//   1  flags       u8      40  buf_index   u16
//   2  ioprio      u16     42  personality u16
//   4  fd          i32     44  file_index  u32
//   8  off         u64     48  addr3       u64
//  16  addr        u64     56  __pad2      u64
//  24  len         u32
//  28  rw_flags    u32
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct IoUringSqe {
    pub opcode: u8,
    pub flags: u8,
    pub ioprio: u16,
    pub fd: i32,
    pub off: u64,
    pub addr: u64,
    pub len: u32,
    pub rw_flags: u32,
    pub user_data: u64,
    pub buf_index: u16,
    pub personality: u16,
    pub file_index: u32,
    pub addr3: u64,
    pub __pad2: u64,
}

// io_uring_cqe (16 bytes, matches Linux ABI)
//
// 16 bytes unless IORING_SETUP_CQE32 doubles it. Linux's default stride is
// 16, and the client computes the CQE address as
// `cq_ring + cq_off.cqes + index * sizeof(cqe)`, so the kernel must use the
// same stride when it writes completions.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug)]
pub struct IoUringCqe {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
}

// io_sqring_offsets
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IoSqringOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub flags: u32,
    pub dropped: u32,
    pub array: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

// io_cqring_offsets
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IoCqringOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub overflow: u32,
    pub cqes: u32,
    pub flags: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

// io_uring_params
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IoUringParams {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: IoSqringOffsets,
    pub cq_off: IoCqringOffsets,
}

const SQE_SIZE: usize = core::mem::size_of::<IoUringSqe>();   // 64
const CQE_SIZE: usize = core::mem::size_of::<IoUringCqe>();   // 32

/// Byte offsets inside the SQ ring page.
const SQ_HEAD: u64 = 0x00;
const SQ_TAIL: u64 = 0x04;
const SQ_RING_MASK: u64 = 0x08;
const SQ_RING_ENTRIES: u64 = 0x0c;
const SQ_FLAGS: u64 = 0x10;
const SQ_DROPPED: u64 = 0x14;
const SQ_ARRAY: u64 = 0x18;

/// Byte offsets inside the CQ ring page.
const CQ_HEAD: u64 = 0x00;
const CQ_TAIL: u64 = 0x04;
const CQ_RING_MASK: u64 = 0x08;
const CQ_RING_ENTRIES: u64 = 0x0c;
const CQ_OVERFLOW: u64 = 0x10;
const CQ_FLAGS: u64 = 0x14;
const CQ_CQES: u64 = 0x18;

/// One io_uring ring context. Immutable geometry + owner outside the
/// lock; mutable kernel-side ring state inside `inner` so workers
/// (Task 3) and enter can share one `Arc<RingContext>` without cloning
/// the whole context through the registry (the old clone-on-every-call
/// design also lost concurrent sq_head/cq_tail updates).
pub struct RingContext {
    sq_entries: u32,
    cq_entries: u32,
    sq_ring_phys: u64,
    cq_ring_phys: u64,
    sqes_phys: u64,
    /// Offset of the CQ ring within the SINGLE_MMAP mapping
    /// (sq_pages * PAGE_SIZE).
    cq_base_off: u64,
    cq_pages: u32,
    /// IORING_SETUP_CQE32: CQEs are 32 bytes (16 used + 16 zero pad).
    cqe32: bool,
    /// IORING_SETUP_SQPOLL: submissions are consumed by sqpoll_thread.
    sqpoll: bool,
    sq_thread_idle: u32,
    /// Owning process (pinned for worker mm switches, Task 3).
    owner: Arc<SpinLock<crate::tasks::Process>>,
    /// Set when the ring fd is closed / owner exits: workers drain and
    /// exit; new submissions are refused. (Task 3 wires the drain.)
    released: core::sync::atomic::AtomicBool,
    inner: SpinLock<RingInner>,
}

/// One provided-buffer group (Linux buffer ring, kernel-side list;
/// the shared pbuf mmap page is not populated — clients learn buffer
/// ids from CQE flags, which is all liburing's fast path needs).
struct PbufRing {
    bgid: u16,
    /// (buffer_id, addr, len), consumed FIFO.
    entries: alloc::collections::VecDeque<(u32, u64, u32)>,
    next_id: u32,
}

struct RingInner {
    /// Userspace virtual addresses (0 until mmap'd).
    sq_ring_uaddr: u64,
    cq_ring_uaddr: u64,
    sqes_uaddr: u64,
    /// Registered fixed files (IOSQE_FIXED_FILE). Index -> fd.
    registered_files: alloc::vec::Vec<i32>,
    /// Registered fixed buffers (addr, len) for READ/WRITE_FIXED.
    registered_buffers: alloc::vec::Vec<(u64, u32)>,
    /// Kernel's read position in the SQ ring.
    sq_head: u32,
    /// Kernel's write position in the CQ ring.
    cq_tail: u32,
    /// SQEs handed to per-ring workers (Task 3). Guarded by `inner`.
    /// (SQE, OpenFile resolved at queue time — workers never re-resolve:
    /// the fd may be closed by the time a worker runs, and Linux pins
    /// the file reference at submission.)
    work_queue: alloc::collections::VecDeque<(IoUringSqe, Option<Arc<SpinLock<OpenFile>>>)>,
    /// user_data values with a pending ASYNC_CANCEL (multishot loops
    /// check between iterations).
    multishot_cancel: alloc::collections::BTreeSet<u64>,
    /// user_data of worker-queued requests still in flight (ASYNC_CANCEL
    /// targeting + cleanup). Inserted at queue time in enter.
    active_requests: alloc::collections::BTreeSet<u64>,
    /// user_data of in-flight TIMEOUT/LINK_TIMEOUT requests
    /// (TIMEOUT_REMOVE matches against this).
    timeouts_active: alloc::collections::BTreeSet<u64>,
    /// user_data of in-flight POLL_ADD requests (POLL_REMOVE target).
    poll_active: alloc::collections::BTreeSet<u64>,
    /// Provided-buffer groups for IOSQE_BUFFER_SELECT / multishot reads.
    buffer_rings: alloc::vec::Vec<PbufRing>,
    /// IORING_REGISTER_ENABLE_RINGS state (false = R_DISABLED at setup).
    rings_enabled: bool,
    /// Registered eventfd signalled on each CQE post.
    eventfd: Option<i32>,
    /// SQE opcodes denied by IORING_REGISTER_RESTRICTIONS.
    restricted_ops: alloc::vec::Vec<u16>,
    next_personality: u32,
    /// Number of kernel workers spawned for this ring (lazy, max 2).
    workers_spawned: u32,
    /// Backing frames, kept so they are not freed while the ring lives.
    frames: Vec<u64>,
}

impl RingContext {
    fn new(sq_entries: u32, cq_entries: u32, sq_ring_phys: u64, cq_ring_phys: u64,
           sqes_phys: u64, owner: Arc<SpinLock<crate::tasks::Process>>, frames: Vec<u64>,
           cq_base_off: u64, cq_pages: u32, cqe32: bool, sqpoll: bool, sq_thread_idle: u32,
           rings_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            sq_entries,
            cq_entries,
            sq_ring_phys,
            cq_ring_phys,
            sqes_phys,
            cq_base_off,
            cq_pages,
            cqe32,
            sqpoll,
            sq_thread_idle,
            owner,
            released: core::sync::atomic::AtomicBool::new(false),
            inner: SpinLock::new(RingInner {
                sq_ring_uaddr: 0,
                cq_ring_uaddr: 0,
                sqes_uaddr: 0,
                registered_files: alloc::vec::Vec::new(),
                registered_buffers: alloc::vec::Vec::new(),
                sq_head: 0,
                cq_tail: 0,
                work_queue: alloc::collections::VecDeque::new(),
                multishot_cancel: alloc::collections::BTreeSet::new(),
                active_requests: alloc::collections::BTreeSet::new(),
                timeouts_active: alloc::collections::BTreeSet::new(),
                poll_active: alloc::collections::BTreeSet::new(),
                buffer_rings: alloc::vec::Vec::new(),
                rings_enabled,
                eventfd: None,
                restricted_ops: alloc::vec::Vec::new(),
                next_personality: 0,
                workers_spawned: 0,
                frames,
            }),
        })
    }
}

/// Global registry of ring contexts: slot -> shared ring.
static RING_CTX: SpinLock<alloc::vec::Vec<Option<Arc<RingContext>>>> =
    SpinLock::new(alloc::vec::Vec::new());

fn alloc_ring_slot() -> u32 {
    let mut rings = RING_CTX.lock();
    for (i, slot) in rings.iter().enumerate() {
        if slot.is_none() {
            return i as u32;
        }
    }
    rings.push(None);
    (rings.len() - 1) as u32
}

fn ring_get(slot: u32) -> Option<Arc<RingContext>> {
    let rings = RING_CTX.lock();
    rings.get(slot as usize).and_then(|s| s.as_ref().cloned())
}

fn ring_put(slot: u32, ctx: Arc<RingContext>) {
    let mut rings = RING_CTX.lock();
    if (slot as usize) < rings.len() {
        rings[slot as usize] = Some(ctx);
    } else {
        rings.resize_with(slot as usize + 1, || None);
        rings[slot as usize] = Some(ctx);
    }
}

/// Build the io_uring_params structure for userspace.
///
/// The offsets are byte offsets *within* the mapped region, matching Linux:
/// the SQ ring page starts at 0 and the CQ ring page starts at 0.
fn build_params(sq_entries: u32, cq_entries: u32, cq_base_off: u32, sqpoll: bool) -> IoUringParams {
    IoUringParams {
        sq_entries,
        cq_entries,
        flags: 0,
        sq_thread_cpu: 0,
        sq_thread_idle: 0,
        // SINGLE_MMAP: SQ and CQ rings live in one contiguous mapping;
        // cq_off values below are rebased onto that mapping's base.
        // POLL_32BITS: poll revents fit the 32-bit CQE res. FAST_POLL is
        // not advertised (our poll path is worker-sliced, not fastpath).
        features: IORING_FEAT_SINGLE_MMAP
            | IORING_FEAT_NODROP
            | IORING_FEAT_SUBMIT_STABLE
            | IORING_FEAT_POLL_32BITS
            | IORING_FEAT_NATIVE_WORKERS
            | if sqpoll { IORING_FEAT_SQPOLL_NONFIXED } else { 0 },
        wq_fd: 0,
        resv: [0, 0, 0],
        sq_off: IoSqringOffsets {
            head: SQ_HEAD as u32,
            tail: SQ_TAIL as u32,
            ring_mask: SQ_RING_MASK as u32,
            ring_entries: SQ_RING_ENTRIES as u32,
            flags: SQ_FLAGS as u32,
            dropped: SQ_DROPPED as u32,
            array: SQ_ARRAY as u32,
            resv1: 0,
            user_addr: 0,
        },
        cq_off: IoCqringOffsets {
            head: cq_base_off + CQ_HEAD as u32,
            tail: cq_base_off + CQ_TAIL as u32,
            ring_mask: cq_base_off + CQ_RING_MASK as u32,
            ring_entries: cq_base_off + CQ_RING_ENTRIES as u32,
            overflow: cq_base_off + CQ_OVERFLOW as u32,
            cqes: cq_base_off + CQ_CQES as u32,
            flags: cq_base_off + CQ_FLAGS as u32,
            resv1: 0,
            user_addr: 0,
        },
    }
}

/// Allocate `npages` physical pages. Returns the physical addresses.
fn alloc_pages(npages: usize) -> Result<Vec<u64>, u64> {
    let mut phys_list = Vec::with_capacity(npages);
    for _ in 0..npages {
        match FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE as u64) {
            Ok(phys) => phys_list.push(phys.0),
            Err(_) => return Err(ENOMEM),
        }
    }
    Ok(phys_list)
}

/// Map already-allocated physical pages into the current process at a fresh
/// userspace address, and record a VMA so munmap can tear it down.
fn map_pages_at_new_vaddr(cr3: u64, phys_list: &[u64]) -> Result<u64, u64> {
    let npages = phys_list.len();
    let size = (npages * PAGE_SIZE as usize) as u64;
    let aligned = align_up(size, PAGE_SIZE);

    let uaddr = with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let base = vg
            .find_range(p.mmap_base.0, aligned)
            .unwrap_or(p.mmap_base.0);
        match base.checked_add(aligned) {
            Some(nb) => p.mmap_base = VirtAddr(nb),
            None => return Err(ENOMEM),
        }
        let mut va = base;
        for &phys in phys_list {
            let vma = Vma {
                start: va,
                end: va + PAGE_SIZE,
                prot: 3,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                kind: VmaKind::Anonymous,
            };
            if vg.insert(vma).is_err() {
                return Err(ENOMEM);
            }
            va += PAGE_SIZE;
        }
        Ok(base)
    })?;

    let mut mapper = mapper_for(PhysAddr(cr3));
    let mut alloc = FRAME_ALLOCATOR.lock();
    let mut va = uaddr;
    for &phys in phys_list {
        if mapper
            .map_range(
                &mut *alloc,
                VirtAddr(va),
                PhysAddr(phys),
                PAGE_SIZE as usize,
                PageTableFlags::USER | PageTableFlags::WRITABLE | PageTableFlags::PRESENT,
            )
            .is_err()
        {
            return Err(ENOMEM);
        }
        va += PAGE_SIZE;
    }
    drop(alloc);

    Ok(uaddr)
}

/// Map already-allocated physical pages at a *specific* userspace address
/// (used by mmap on the ring fd, where the user picks the address).
fn map_pages_at_vaddr(cr3: u64, uaddr: u64, phys_list: &[u64]) -> Result<(), u64> {
    let npages = phys_list.len();
    let mut mapper = mapper_for(PhysAddr(cr3));
    let mut alloc = FRAME_ALLOCATOR.lock();
    let mut va = uaddr;
    for &phys in phys_list {
        if mapper
            .map_range(
                &mut *alloc,
                VirtAddr(va),
                PhysAddr(phys),
                PAGE_SIZE as usize,
                PageTableFlags::USER | PageTableFlags::WRITABLE | PageTableFlags::PRESENT,
            )
            .is_err()
        {
            return Err(ENOMEM);
        }
        va += PAGE_SIZE;
    }
    drop(alloc);

    // Record the VMA.
    with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let mut va = uaddr;
        for _ in 0..npages {
            let vma = Vma {
                start: va,
                end: va + PAGE_SIZE,
                prot: 3,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                kind: VmaKind::Anonymous,
            };
            if vg.insert(vma).is_err() {
                return Err(ENOMEM);
            }
            va += PAGE_SIZE;
        }
        Ok(())
    })
}

/// Zero a physical page range (the ring pages start zeroed).
fn zero_phys(phys_list: &[u64]) {
    for &phys in phys_list {
        unsafe {
            core::ptr::write_bytes((phys + HHDM_BASE.0) as *mut u8, 0, PAGE_SIZE as usize);
        }
    }
}

/// sys_io_uring_setup(entries, params) -> fd
pub(super) fn sys_io_uring_setup(entries: u32, params_ptr: u64) -> u64 {
    if entries == 0 || (entries & (entries - 1)) != 0 {
        return EINVAL;
    }
    if entries > 4096 {
        return EINVAL;
    }

    if params_ptr == 0
        || !validate_user_read_range(params_ptr, core::mem::size_of::<IoUringParams>())
    {
        return EFAULT;
    }

    let params: IoUringParams = unsafe { core::ptr::read_unaligned(params_ptr as *const _) };

    let mut sq_entries = entries;
    let mut cq_entries = params.cq_entries;
    if cq_entries == 0 {
        cq_entries = sq_entries * 2;
    }
    if (params.flags & IORING_SETUP_CLAMP) == 0 {
        if sq_entries > 4096 {
            sq_entries = 4096;
        }
        if cq_entries > 8192 {
            cq_entries = 8192;
        }
    }
    if (sq_entries & (sq_entries - 1)) != 0 || (cq_entries & (cq_entries - 1)) != 0 {
        return EINVAL;
    }
    // Unsupported setup modes fail honestly rather than silently
    // mis-serving a client that asked for them.
    if params.flags & (IORING_SETUP_SQE128 | IORING_SETUP_NO_MMAP) != 0 {
        return EINVAL;
    }
    let cqe32 = params.flags & IORING_SETUP_CQE32 != 0;
    let sqpoll = params.flags & IORING_SETUP_SQPOLL != 0;
    let rings_enabled = params.flags & IORING_SETUP_R_DISABLED == 0;
    // COOP_TASKRUN / DEFER_TASKRUN / SINGLE_ISSUER / ATTACH_WQ /
    // SUBMIT_ALL semantics don't change our dispatch (workers always
    // run promptly); accepted and ignored.

    let _cr3 = with_current_process(|p| p.cr3.0);

    // One contiguous block: SQ ring pages, then CQ ring pages (the
    // SINGLE_MMAP layout), then the SQE array. alloc_pages(n>1)
    // returns a contiguous run.
    let cqe_stride: u64 = if cqe32 { 32 } else { 16 };
    let sq_pages = (align_up(SQ_ARRAY + (sq_entries as u64) * 4, PAGE_SIZE) / PAGE_SIZE) as usize;
    let cq_pages = (align_up(
        CQ_CQES + (cq_entries as u64) * cqe_stride,
        PAGE_SIZE,
    ) / PAGE_SIZE) as usize;
    let sqe_pages = (align_up(
        (sq_entries as u64) * (SQE_SIZE as u64),
        PAGE_SIZE,
    ) / PAGE_SIZE) as usize;
    let total_pages = sq_pages + cq_pages + sqe_pages;
    let block_base = match FRAME_ALLOCATOR.lock().alloc_pages(total_pages, PAGE_SIZE as u64) {
        Ok(p) => p.0,
        Err(_) => return ENOMEM,
    };
    let frames: Vec<u64> = (0..total_pages)
        .map(|i| block_base + (i as u64) * PAGE_SIZE)
        .collect();
    zero_phys(&frames);
    let cq_base_off = (sq_pages as u64) * PAGE_SIZE;
    let sq_phys = frames[0];
    let cq_phys = frames[sq_pages];
    let sqe_phys = frames[sq_pages + cq_pages];

    // The SQ ring's index array lives right after the header.
    // Initialize it to identity, as Linux does, and publish the ring size.
    unsafe {
        let sq_base = (sq_phys + HHDM_BASE.0) as *mut u32;
        core::ptr::write_unaligned(sq_base.add((SQ_RING_MASK / 4) as usize), sq_entries - 1);
        core::ptr::write_unaligned(
            sq_base.add((SQ_RING_ENTRIES / 4) as usize),
            sq_entries,
        );
        for i in 0..sq_entries as usize {
            core::ptr::write_unaligned(
                sq_base.add((SQ_ARRAY / 4) as usize + i),
                i as u32,
            );
        }
        let cq_base = (cq_phys + HHDM_BASE.0) as *mut u32;
        core::ptr::write_unaligned(cq_base.add((CQ_RING_MASK / 4) as usize), cq_entries - 1);
        core::ptr::write_unaligned(
            cq_base.add((CQ_RING_ENTRIES / 4) as usize),
            cq_entries,
        );
    }

    let slot = alloc_ring_slot();

    let owner = match crate::tasks::current_thread() {
        Some(t) => t.lock().process.clone(),
        None => return EBADF,
    };
    let ctx = RingContext::new(
        sq_entries,
        cq_entries,
        sq_phys,
        cq_phys,
        sqe_phys,
        owner,
        frames,
        cq_base_off,
        cq_pages as u32,
        cqe32,
        sqpoll,
        params.sq_thread_idle,
        rings_enabled,
    );

    let ret_params = build_params(sq_entries, cq_entries, cq_base_off as u32, sqpoll);

    if !validate_user_write_range(params_ptr, core::mem::size_of::<IoUringParams>()) {
        return EFAULT;
    }
    unsafe {
        core::ptr::write_unaligned(params_ptr as *mut IoUringParams, ret_params);
    }

    ring_put(slot, ctx.clone());
    if sqpoll {
        crate::tasks::kthread_spawn(sqpoll_thread, ctx.ring_id());
    }

    // Allocate an fd in the current process pointing to this ring slot.
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
    let fd = p
        .fd_table
        .iter()
        .position(|e| e.is_none())
        .unwrap_or(p.fd_table.len());
    if fd >= p.fd_table.len() {
        p.fd_table.resize(fd + 1, None);
        p.fd_cloexec.resize(fd + 1, false);
    }
    p.fd_table[fd] = Some(Arc::new(SpinLock::new(OpenFile {
        vnode: VNode::IoUring { slot },
        flags: IORING_FD_FLAG,
        path: alloc::string::String::from("io_uring"),
    })));
    drop(p);

    crate::tasks::set_current_thread(Some(t));

    fd as u64
}

/// Marker bit in `OpenFile::flags` marking a file descriptor as an io_uring
/// ring. The ring's VNode is a `DmaBuf` (which other DRM paths also use), so
/// the fd needs a distinct tag for `mmap` to route it here.
const IORING_FD_FLAG: u64 = 1 << 30;

/// Pending CQEs on the ring behind `fd` (for poll readiness), plus the
/// ring id for IoWait parking. None when `fd` is not a live ring.
pub(super) fn ring_cq_pending(fd: usize) -> Option<(u32, u64)> {
    let ctx = ring_from_fd(fd)?;
    ring_cq_pending_ctx(&ctx)
}

/// Slot-based variant for poll: the caller already holds the OpenFile
/// lock (poll's `vn` guard), so re-resolving via ring_from_fd would
/// re-enter that same SpinLock on the same CPU.
pub(super) fn ring_cq_pending_slot(slot: u32) -> Option<(u32, u64)> {
    let ctx = ring_get(slot)?;
    ring_cq_pending_ctx(&ctx)
}

fn ring_cq_pending_ctx(ctx: &RingContext) -> Option<(u32, u64)> {
    Some((cq_pending(ctx), ctx.ring_id()))
}

/// Pending CQEs (published tail - user head) on a ring; 0 before the CQ
/// pages are mapped. One snapshot under `inner`.
fn cq_pending(ctx: &RingContext) -> u32 {
    let inner = ctx.inner.lock();
    if inner.cq_ring_uaddr == 0 {
        0
    } else {
        let head = unsafe { core::ptr::read_volatile((inner.cq_ring_uaddr + CQ_HEAD) as *const u32) };
        inner.cq_tail.wrapping_sub(head) & (ctx.cq_entries - 1)
    }
}

/// True if `fd` is an io_uring ring descriptor.
pub(super) fn is_ring_fd(fd: usize) -> bool {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return false,
    };
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    match p.fd_table.get(fd).cloned().flatten() {
        Some(of) => of.lock().flags & IORING_FD_FLAG != 0,
        None => false,
    }
}

/// Look up the shared RingContext for an io_uring fd.
fn ring_from_fd(fd: usize) -> Option<Arc<RingContext>> {
    let t = crate::tasks::current_thread()?;
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    let open = p.fd_table.get(fd).cloned().flatten()?;
    drop(p);
    let vnode = open.lock().clone_vnode();
    if let VNode::IoUring { slot } = vnode {
        ring_get(slot)
    } else {
        None
    }
}

/// mmap on an io_uring ring fd.
///
/// `offset` selects the region:
///   * `IORING_OFF_SQ_RING` (0)          -> the SQ ring page
///   * `IORING_OFF_CQ_RING` (0x8000000)  -> the CQ ring page
///   * `IORING_OFF_SQES`    (0x10000000) -> the SQE array
///
/// The offset is matched EXACTLY, as Linux does. Masking it instead is
/// wrong: `IORING_OFF_CQ_RING & 0xf0000000 == 0`, so a masked comparison
/// hands the CQ-ring mmap the SQ-ring page -- the client then reads the
/// submission array as if it were completions.
///
/// Returns the userspace address, or an encoded errno.
pub(super) fn io_uring_mmap(fd: usize, addr: u64, len: usize, prot: u64, flags: u64, offset: u64) -> u64 {
    use crate::memory::vma::MAP_FIXED;

    if len == 0 {
        return EINVAL;
    }
    let region = match offset {
        IORING_OFF_SQ_RING => 0u8,
        IORING_OFF_CQ_RING => 1u8,
        IORING_OFF_SQES => 2u8,
        // The pbuf-ring offset (0x20000000 | bgid << 24) is not implemented.
        _ => return EINVAL,
    };

    let ctx = match ring_from_fd(fd) {
        Some(c) => c,
        None => return EBADF,
    };

    let cr3 = with_current_process(|p| p.cr3.0);
    let aligned_len = align_up(len as u64, PAGE_SIZE) as usize;
    if region == 0
        && aligned_len
            > (ctx.cq_base_off + ctx.cq_pages as u64 * PAGE_SIZE) as usize
    {
        return EINVAL;
    }

    // Pick the physical pages backing this region.
    let cqe_stride = if ctx.cqe32 { 32usize } else { 16usize };
    let (phys_list, region_size) = match region {
        0 => {
            // SINGLE_MMAP: the mapping may cover SQ + CQ pages
            // contiguously starting at sq_ring_phys.
            let npages = aligned_len / (PAGE_SIZE as usize);
            let mut v = alloc::vec::Vec::with_capacity(npages);
            for i in 0..npages {
                v.push(ctx.sq_ring_phys + (i as u64) * PAGE_SIZE);
            }
            (v, ctx.sq_entries as usize * 4 + 0x18)
        }
        1 => {
            let mut v = alloc::vec::Vec::new();
            for i in 0..ctx.cq_pages as usize {
                v.push(ctx.cq_ring_phys + (i as u64) * PAGE_SIZE);
            }
            (v, ctx.cq_entries as usize * cqe_stride + CQ_CQES as usize)
        }
        _ => {
            // The SQE array: ceil(sq_entries * 64 / PAGE) pages starting at
            // sqes_phys. The pages are contiguous because they were allocated
            // in one call.
            let npages = (align_up(
                (ctx.sq_entries as u64) * (SQE_SIZE as u64),
                PAGE_SIZE,
            ) / PAGE_SIZE) as usize;
            let mut v = alloc::vec::Vec::with_capacity(npages);
            for i in 0..npages {
                v.push(ctx.sqes_phys + (i as u64) * PAGE_SIZE);
            }
            (v, (ctx.sq_entries as usize) * SQE_SIZE)
        }
    };

    if aligned_len < region_size {
        return EINVAL;
    }
    if phys_list.len() * (PAGE_SIZE as usize) < aligned_len {
        return EINVAL;
    }
    // The range actually installed below is one page per phys_list entry,
    // which can be larger than the user's aligned_len (region-size checks
    // above only bound it from below). Validate/reserve THIS length.
    let map_len = phys_list.len() as u64 * PAGE_SIZE;

    let fixed = (flags & MAP_FIXED) != 0;
    // Ring backing frames are ctx-owned (setup allocates them and
    // RingInner keeps them alive): a MAP_FIXED replace over a previous
    // ring mapping must never free them. Snapshot before taking mm-write
    // so no mm -> ctx.inner nesting is introduced.
    let ring_frames = if fixed {
        ctx.inner.lock().frames.clone()
    } else {
        alloc::vec::Vec::new()
    };

    // mm-write BEFORE choosing the address, checking overlap/seal, recording
    // VMAs and installing PTEs: the old code mutated the VMA list under
    // process.lock() only and installed PTEs before the VMA existed, so a
    // concurrent fault could snapshot a half-updated list (AGENTS §1) and a
    // failed insert left a live PTE mapping no VMA described.
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();

    // Choose the userspace address and validate the whole target range.
    let uaddr = match with_current_process(|p| -> Result<u64, u64> {
        let mut vg = p.mm.vmas.lock();
        let uaddr = if fixed {
            if addr % PAGE_SIZE != 0 {
                return Err(EINVAL);
            }
            // The fixed branch below splits, unmaps and remaps this range;
            // a kernel-half address would clear kernel PTEs shared into
            // every user table. Linux rejects addr > TASK_SIZE (EINVAL).
            if !crate::memory::space::is_user_range(addr, map_len as usize) {
                return Err(EINVAL);
            }
            addr
        } else {
            // Gap search from mmap_base (wrap once), not a blind bump:
            // the bump could march into an existing mapping.
            let base = vg
                .find_range(p.mmap_base.0, map_len)
                .unwrap_or(p.mmap_base.0);
            // Exhausted address space can leave mmap_base past the user
            // limit; never map into the kernel half.
            if !crate::memory::space::is_user_range(base, map_len as usize) {
                return Err(ENOMEM);
            }
            match base.checked_add(map_len) {
                Some(nb) => p.mmap_base = VirtAddr(nb),
                None => return Err(ENOMEM),
            }
            base
        };
        // mseal first: replacing a sealed mapping is EPERM (Linux
        // can_modify_mm), which must beat any replacement/overlap work.
        if vg.range_sealed(uaddr, uaddr + map_len) {
            return Err(EPERM);
        }
        // A non-fixed address comes from the gap search and must be
        // empty; MAP_FIXED replaces whatever is there (handled below).
        if !fixed && vg.vmas.iter().any(|v| v.start < uaddr + map_len && uaddr < v.end) {
            return Err(ENOMEM);
        }
        Ok(uaddr)
    }) {
        Ok(x) => x,
        Err(e) => return e,
    };

    if fixed {
        // Full MAP_FIXED replace semantics (Linux: the old range is torn
        // down, not rejected). Split-or-fail FIRST: a surviving huge PMD
        // (PT-alloc OOM) must fail the call before anything is torn down.
        // split_huge_range takes the ptl itself; the caller holds only
        // mm-write (AGENTS §16.14 lock discipline).
        if !crate::memory::space::split_huge_range(PhysAddr(cr3), uaddr, uaddr + map_len, HHDM_BASE.0)
        {
            return ENOMEM;
        }
        // Unmap while the OLD VMAs are still listed: unmap_user_range
        // classifies Device ranges from the live list, so removing them
        // first would let it put device-owned frames (see its header).
        let to_free = crate::memory::space::unmap_user_range(uaddr, uaddr + map_len, HHDM_BASE.0);
        // Ring frames: their PTEs never took a ref of their own, so the
        // unmap's put_page dropped the ctx's owner ref -- restore it and
        // never free them (the ring still uses them via HHDM). Only
        // foreign frames go to the free batch.
        let mut free_list = alloc::vec::Vec::with_capacity(to_free.len());
        for f in to_free {
            if ring_frames.contains(&f.as_u64()) {
                crate::memory::frame::page_ref_add(f.as_u64() >> 12, 1);
            } else {
                free_list.push(f);
            }
        }
        // Flush-before-free (see unmap_user_range): remote stale entries
        // must be gone before collected frames become reusable.
        match crate::memory::space::current_proc_arc() {
            Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &free_list); },
            None => crate::memory::space::free_frame_batch(&free_list),
        }
        // Drop the replaced VMAs now that their PTEs are gone.
        let _ = with_current_process(|p| p.mm.vmas.lock().remove_range(uaddr, uaddr + map_len));
    }

    // Record the VMAs first (gap lemma): mm-write excludes faults, and
    // the range is empty at this point (gap search, or a MAP_FIXED range
    // torn down above), so the inserts cannot fail; if they somehow do,
    // roll the whole range back.
    if with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let mut va = uaddr;
        for _ in 0..phys_list.len() {
            let vma = Vma {
                start: va,
                end: va + PAGE_SIZE,
                prot: 3,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                kind: VmaKind::Anonymous,
            };
            if vg.insert(vma).is_err() {
                return Err(());
            }
            va += PAGE_SIZE;
        }
        Ok(())
    })
    .is_err()
    {
        let _ = with_current_process(|p| {
            p.mm.vmas
                .lock()
                .remove_range(uaddr, uaddr + phys_list.len() as u64 * PAGE_SIZE)
        });
        return ENOMEM;
    }

    // Map the pages into the page tables.
    {
        let mut mapper = mapper_for(PhysAddr(cr3));
        let mut alloc = FRAME_ALLOCATOR.lock();
        let mut va = uaddr;
        for &phys in &phys_list {
            if mapper
                .map_range(
                    &mut *alloc,
                    VirtAddr(va),
                    PhysAddr(phys),
                    PAGE_SIZE as usize,
                    PageTableFlags::USER | PageTableFlags::WRITABLE | PageTableFlags::PRESENT,
                )
                .is_err()
            {
                drop(alloc);
                // Roll back the PTEs mapped so far and the VMAs.
                let mut m2 = mapper_for(PhysAddr(cr3));
                let mut p2 = uaddr;
                while p2 < va {
                    let _ = m2.unmap_4k(VirtAddr(p2));
                    crate::memory::space::invlpg(p2);
                    p2 += PAGE_SIZE;
                }
                let _ = with_current_process(|p| {
                    p.mm.vmas
                        .lock()
                        .remove_range(uaddr, uaddr + phys_list.len() as u64 * PAGE_SIZE)
                });
                return ENOMEM;
            }
            va += PAGE_SIZE;
        }
    }
    // Address-space work done: release mm-write before touching ring state.
    drop(_mm_guard);

    // Record the mapping in the ring context.
    {
        let mut inner = ctx.inner.lock();
        match region {
            0 => {
                inner.sq_ring_uaddr = uaddr;
                // Kernel-side CQ accesses use CQ-local offsets.
                inner.cq_ring_uaddr = uaddr + ctx.cq_base_off;
            }
            1 => inner.cq_ring_uaddr = uaddr,
            _ => inner.sqes_uaddr = uaddr,
        }
    }
    uaddr
}

/// sys_io_uring_register(fd, opcode, arg, nr_args) -> count
pub(super) fn sys_io_uring_register(fd: u64, opcode: u32, arg: u64, nr_args: u32) -> u64 {
    let ctx = match ring_from_fd(fd as usize) {
        Some(c) => c,
        None => return EBADF,
    };

    // Helper closures can't borrow ctx across arms; small local fns
    // via macros would obscure the audit, so each arm is explicit.
    match opcode {
        IORING_REGISTER_FILES => {
            if nr_args == 0 || arg == 0 {
                return EINVAL;
            }
            let nr = nr_args as usize;
            if !validate_user_read_range(arg, nr * 4) {
                return EFAULT;
            }
            let mut fds = alloc::vec::Vec::with_capacity(nr);
            for i in 0..nr {
                let f = unsafe { core::ptr::read_unaligned((arg + (i * 4) as u64) as *const i32) };
                fds.push(f);
            }
            ctx.inner.lock().registered_files = fds;
            nr_args as u64
        }
        IORING_UNREGISTER_FILES => {
            ctx.inner.lock().registered_files.clear();
            0
        }
        IORING_REGISTER_EVENTFD | IORING_REGISTER_EVENTFD_ASYNC => {
            // arg points to an int (the eventfd); signalled per CQE.
            if arg == 0 || !validate_user_read_range(arg, 4) {
                return EFAULT;
            }
            let efd = unsafe { core::ptr::read_unaligned(arg as *const i32) };
            ctx.inner.lock().eventfd = Some(efd);
            0
        }
        IORING_UNREGISTER_EVENTFD => {
            ctx.inner.lock().eventfd = None;
            0
        }
        IORING_REGISTER_FILES_UPDATE => {
            // Single header struct {u32 offset; u32 resv; u64 fds} at
            // arg; nr_args fds at fds[offset..offset+nr].
            if arg == 0 || !validate_user_read_range(arg, 16) {
                return EINVAL;
            }
            let offset = unsafe { core::ptr::read_unaligned(arg as *const u32) } as usize;
            let fds_ptr = unsafe { core::ptr::read_unaligned((arg + 8) as *const u64) };
            let nr = nr_args as usize;
            if fds_ptr == 0 || !validate_user_read_range(fds_ptr, nr * 4) {
                return EFAULT;
            }
            let mut inner = ctx.inner.lock();
            let need = offset + nr;
            if inner.registered_files.len() < need {
                inner.registered_files.resize(need, -1);
            }
            for i in 0..nr {
                let f = unsafe { core::ptr::read_unaligned((fds_ptr + (i * 4) as u64) as *const i32) };
                inner.registered_files[offset + i] = f;
            }
            nr_args as u64
        }
        IORING_REGISTER_FILES_UPDATE2 => {
            // Array of io_uring_rsrc_update2 {u32 offset; u32 resv;
            // u64 data; u64 tags; u32 nr; u32 resv2} (32B); nr_args =
            // entry count; each entry carries its own nr.
            if arg == 0 || nr_args == 0 || !validate_user_read_range(arg, nr_args as usize * 32) {
                return EINVAL;
            }
            let mut inner = ctx.inner.lock();
            for e in 0..nr_args as usize {
                let base = arg + (e * 32) as u64;
                let offset = unsafe { core::ptr::read_unaligned(base as *const u32) } as usize;
                let data = unsafe { core::ptr::read_unaligned((base + 8) as *const u64) };
                let nr = unsafe { core::ptr::read_unaligned((base + 24) as *const u32) } as usize;
                if data == 0 || !validate_user_read_range(data, nr * 4) {
                    return EFAULT;
                }
                let need = offset + nr;
                if inner.registered_files.len() < need {
                    inner.registered_files.resize(need, -1);
                }
                for i in 0..nr {
                    let f = unsafe { core::ptr::read_unaligned((data + (i * 4) as u64) as *const i32) };
                    inner.registered_files[offset + i] = f;
                }
            }
            nr_args as u64
        }
        IORING_REGISTER_BUFFERS => {
            if arg == 0 {
                return EINVAL;
            }
            let nr = nr_args as usize;
            if nr == 0 {
                // Empty registration clears the table (Linux semantics
                // for nr=0 with a valid arg is fine too; be permissive).
                ctx.inner.lock().registered_buffers.clear();
                return 0;
            }
            if !validate_user_read_range(arg, nr * 16) {
                return EFAULT;
            }
            let mut bufs = alloc::vec::Vec::with_capacity(nr);
            for i in 0..nr {
                let base = unsafe { core::ptr::read_unaligned((arg + (i * 16) as u64) as *const u64) };
                let len = unsafe { core::ptr::read_unaligned((arg + (i * 16 + 8) as u64) as *const u64) };
                bufs.push((base, len as u32));
            }
            ctx.inner.lock().registered_buffers = bufs;
            nr_args as u64
        }
        IORING_UNREGISTER_BUFFERS => {
            ctx.inner.lock().registered_buffers.clear();
            0
        }
        IORING_REGISTER_BUFFERS2 => {
            // io_uring_rsrc_register {u32 nr; u32 flags; u64 resv2;
            // u64 data; u64 tags}: data -> iovec[nr].
            if arg == 0 || !validate_user_read_range(arg, 32) {
                return EINVAL;
            }
            let nr = unsafe { core::ptr::read_unaligned(arg as *const u32) } as usize;
            let data = unsafe { core::ptr::read_unaligned((arg + 16) as *const u64) };
            if data == 0 || !validate_user_read_range(data, nr * 16) {
                return EFAULT;
            }
            let mut bufs = alloc::vec::Vec::with_capacity(nr);
            for i in 0..nr {
                let base = unsafe { core::ptr::read_unaligned((data + (i * 16) as u64) as *const u64) };
                let len = unsafe { core::ptr::read_unaligned((data + (i * 16 + 8) as u64) as *const u64) };
                bufs.push((base, len as u32));
            }
            ctx.inner.lock().registered_buffers = bufs;
            nr as u64
        }
        IORING_REGISTER_BUFFERS_UPDATE => {
            // io_uring_rsrc_update {u32 offset; u32 resv; u64 data}:
            // nr_args iovecs at data written from offset.
            if arg == 0 || !validate_user_read_range(arg, 16) {
                return EINVAL;
            }
            let offset = unsafe { core::ptr::read_unaligned(arg as *const u32) } as usize;
            let data = unsafe { core::ptr::read_unaligned((arg + 8) as *const u64) };
            let nr = nr_args as usize;
            if data == 0 || !validate_user_read_range(data, nr * 16) {
                return EFAULT;
            }
            let mut inner = ctx.inner.lock();
            let need = offset + nr;
            if inner.registered_buffers.len() < need {
                inner.registered_buffers.resize(need, (0, 0));
            }
            for i in 0..nr {
                let base = unsafe { core::ptr::read_unaligned((data + (i * 16) as u64) as *const u64) };
                let len = unsafe { core::ptr::read_unaligned((data + (i * 16 + 8) as u64) as *const u64) };
                inner.registered_buffers[offset + i] = (base, len as u32);
            }
            nr_args as u64
        }
        IORING_REGISTER_PROBE => {
            // struct io_uring_probe {u8 last_op; u8 ops_len; u16 resv;
            // u32 resv2[3]; ops[] {u8 op; u8 resv; u16 flags; u32 resv2}}.
            // nr_args = ops array capacity (liburing convention).
            if arg == 0 || !validate_user_read_range(arg, 16) {
                return EINVAL;
            }
            let cap_in = unsafe { *(arg as *const u8).add(1) } as usize;
            let cap = if nr_args > 0 {
                nr_args as usize
            } else if cap_in > 0 {
                cap_in
            } else {
                65
            };
            if !validate_user_write_range(arg, 16 + cap * 8) {
                return EFAULT;
            }
            let n = cap.min(65);
            unsafe {
                *(arg as *mut u8) = 64; // last_op
                *((arg + 1) as *mut u8) = n as u8; // ops_len
                for i in 0..n {
                    let ent = arg + 16 + (i as u64) * 8;
                    core::ptr::write_bytes(ent as *mut u8, 0, 8);
                    *(ent as *mut u8) = i as u8;
                    let supported = matches!(i,
                        0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15
                        | 16 | 17 | 18 | 19 | 20 | 21 | 22 | 23 | 24 | 25 | 26 | 27 | 28 | 29
                        | 30 | 31 | 32 | 33 | 34 | 35 | 36 | 37 | 38 | 39 | 40 | 41 | 42 | 43
                        | 44 | 45 | 47 | 48 | 49 | 50 | 51 | 52 | 53 | 54 | 55 | 56 | 57 | 58
                        | 59 | 60 | 61 | 62);
                    if supported {
                        *((ent + 2) as *mut u16) = 1; // IO_URING_OP_SUPPORTED
                    }
                }
            }
            0
        }
        IORING_REGISTER_PERSONALITY => {
            let mut inner = ctx.inner.lock();
            let id = inner.next_personality;
            inner.next_personality += 1;
            id as u64
        }
        IORING_UNREGISTER_PERSONALITY => 0,
        IORING_REGISTER_RESTRICTIONS => {
            // arg = io_uring_restriction[ nr_args ] (16B each):
            // {u16 opcode; u8 action; u8 resv; u32 resv2[3]}.
            // Action 1 = IORING_RESTRICTION_SQE_OP denies the sqe opcode.
            if arg == 0 || nr_args == 0 || !validate_user_read_range(arg, nr_args as usize * 16) {
                return EINVAL;
            }
            let mut denied = alloc::vec::Vec::new();
            for i in 0..nr_args as usize {
                let base = arg + (i * 16) as u64;
                let op = unsafe { core::ptr::read_unaligned(base as *const u16) };
                let action = unsafe { *((base + 2) as *const u8) };
                if action == 1 {
                    denied.push(op);
                }
            }
            ctx.inner.lock().restricted_ops = denied;
            0
        }
        IORING_REGISTER_ENABLE_RINGS => {
            if arg == 0 || !validate_user_read_range(arg, 4) {
                return EFAULT;
            }
            let en = unsafe { core::ptr::read_unaligned(arg as *const i32) };
            ctx.inner.lock().rings_enabled = en != 0;
            0
        }
        // Known Linux register opcodes with no driver/DMA path here:
        // IOWQ affinity/workers tuning, ring-fd registration, pbuf
        // status, clock override. Linux answers -EOPNOTSUPP-ish errors
        // for unsupported feature ioctls of this family; EINVAL matches
        // its unknown-opcode default and fails closed for the caller.
        _ => EINVAL,
    }
}

/// Resolve one SQE's target fd to a shared OpenFile: fixed-file table
/// first (IOSQE_FIXED_FILE), then the OWNER's fd table (brief
/// process.lock(), dropped before any IO). None => EBADF at the call site.
fn resolve_open_file(owner: &Arc<SpinLock<crate::tasks::Process>>, ctx: &RingContext, sqe: &IoUringSqe) -> Option<Arc<SpinLock<OpenFile>>> {
    let target_fd = if sqe.flags & IOSQE_FIXED_FILE != 0 {
        ctx.inner.lock().registered_files.get(sqe.fd as usize).copied().unwrap_or(-1)
    } else {
        sqe.fd
    };
    if target_fd < 0 {
        return None;
    }
    let p = owner.lock();
    let r = p.fd_table.get(target_fd as usize).cloned().flatten();
    r
}

/// Effective fd for opcodes that call the socket syscall internals
/// (which take a numeric fd): fixed-file index translation, mirroring
/// resolve_open_file but returning the real descriptor number.
fn target_fd(ctx: &RingContext, sqe: &IoUringSqe) -> i32 {
    if sqe.flags & IOSQE_FIXED_FILE != 0 {
        ctx.inner.lock().registered_files.get(sqe.fd as usize).copied().unwrap_or(-1)
    } else {
        sqe.fd
    }
}

/// Execute one SQE against the owner process WITHOUT holding
/// process.lock() across IO (each op snapshots its OpenFile first).
/// Shared by the inline fast path here and the per-ring workers
/// (Task 3), which additionally pin the owner mm around the call.
/// Returns the CQE `res` value.
fn execute_sqe(owner: &Arc<SpinLock<crate::tasks::Process>>, ctx: &RingContext, sqe: &IoUringSqe, resolved: Option<&Arc<SpinLock<OpenFile>>>) -> i64 {
    match sqe.opcode {
        IORING_OP_NOP => 0,
        IORING_OP_READV => {
            match resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe)) {
                Some(f) => match do_read(&f, sqe.addr, sqe.len) {
                    Ok(n) => n as i64,
                    Err(e) => e as i64,
                },
                None => EBADF as i64,
            }
        }
        IORING_OP_WRITEV => {
            match resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe)) {
                Some(f) => match do_write(&f, sqe.addr, sqe.len) {
                    Ok(n) => n as i64,
                    Err(e) => e as i64,
                },
                None => EBADF as i64,
            }
        }
        IORING_OP_FSYNC => 0,
        IORING_OP_FALLOCATE => 0,
        IORING_OP_READ => {
            match resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe)) {
                Some(f) => match do_read_at(&f, sqe.addr, sqe.len, sqe.off) {
                    Ok(n) => n as i64,
                    Err(e) => e as i64,
                },
                None => EBADF as i64,
            }
        }
        IORING_OP_WRITE => {
            match resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe)) {
                Some(f) => match do_write_at(&f, sqe.addr, sqe.len, sqe.off) {
                    Ok(n) => n as i64,
                    Err(e) => e as i64,
                },
                None => EBADF as i64,
            }
        }
        IORING_OP_READ_FIXED | IORING_OP_WRITE_FIXED => {
            let is_read = sqe.opcode == IORING_OP_READ_FIXED;
            let buf = ctx.inner.lock().registered_buffers.get(sqe.buf_index as usize).copied();
            match (buf, resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe))) {
                (Some((baddr, blen)), Some(f)) => {
                    let n = sqe.len.min(blen);
                    let r = if is_read {
                        do_read_at(&f, baddr, n, sqe.off)
                    } else {
                        do_write_at(&f, baddr, n, sqe.off)
                    };
                    match r {
                        Ok(v) => v as i64,
                        Err(e) => e as i64,
                    }
                }
                (None, _) => EFAULT as i64,
                _ => EBADF as i64,
            }
        }
        IORING_OP_READV_FIXED | IORING_OP_WRITEV_FIXED => {
            // addr = userspace iovec array, len = nr iovecs, buf_index =
            // first registered buffer. Segment i uses registered buffer
            // buf_index+i with length min(iov.len, buf.len), at file
            // offset sqe.off + bytes_done.
            let is_read = sqe.opcode == IORING_OP_READV_FIXED;
            let file = resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe));
            match file {
                Some(f) => {
                    let mut done: i64 = 0;
                    let mut bad: Option<i64> = None;
                    for i in 0..sqe.len as usize {
                        let iov_ptr = sqe.addr + (i as u64) * 16;
                        if !validate_user_read_range(iov_ptr, 16) {
                            bad = Some(EFAULT as i64);
                            break;
                        }
                        let ilen = unsafe { core::ptr::read_unaligned((iov_ptr + 8) as *const u64) } as u32;
                        let buf = ctx.inner.lock().registered_buffers.get((sqe.buf_index as usize) + i).copied();
                        let (baddr, blen) = match buf {
                            Some(b) => b,
                            None => {
                                bad = Some(EFAULT as i64);
                                break;
                            }
                        };
                        let n = ilen.min(blen);
                        let off = sqe.off.wrapping_add(done as u64);
                        let r = if is_read {
                            do_read_at(&f, baddr, n, off)
                        } else {
                            do_write_at(&f, baddr, n, off)
                        };
                        match r {
                            Ok(v) => {
                                done += v as i64;
                                if (v as u32) < n {
                                    break;
                                }
                            }
                            Err(e) => {
                                bad = Some(e as i64);
                                break;
                            }
                        }
                    }
                    bad.unwrap_or(done)
                }
                None => EBADF as i64,
            }
        }
        IORING_OP_OPENAT => {
            // fd=dirfd, addr=path, off=open flags, len=mode. NOTE: the
            // syscall-internal open resolves dirfd against the *calling*
            // thread (the worker's dummy process) — AT_FDCWD+absolute
            // paths (the common case) are unaffected.
            super::fsio::sys_openat(sqe.fd, sqe.addr, sqe.off, sqe.len as u64) as i64
        }
        IORING_OP_OPENAT2 => {
            super::fsio::sys_openat2(sqe.fd, sqe.addr, sqe.addr3, sqe.len as usize) as i64
        }
        IORING_OP_CLOSE => {
            let target = if sqe.flags & IOSQE_FIXED_FILE != 0 {
                ctx.inner.lock().registered_files.get(sqe.fd as usize).copied().unwrap_or(-1)
            } else {
                sqe.fd
            };
            if target < 0 {
                return EBADF as i64;
            }
            let taken = {
                let mut po = owner.lock();
                if (target as usize) < po.fd_table.len() {
                    po.fd_table[target as usize].take()
                } else {
                    None
                }
            };
            match taken {
                Some(f) => {
                    super::fsio::release_open_file(f);
                    0
                }
                None => EBADF as i64,
            }
        }
        IORING_OP_STATX => {
            super::fsio::sys_statx(sqe.fd, sqe.addr, sqe.off as u32, sqe.len, sqe.addr3 as *mut super::fsio::Statx) as i64
        }
        IORING_OP_FTRUNCATE => {
            match resolved.cloned().or_else(|| resolve_open_file(owner, ctx, sqe)) {
                Some(f) => {
                    let g = f.lock();
                    match g.vnode.truncate(sqe.off as usize) {
                        Ok(()) => 0,
                        Err(e) => e as i64,
                    }
                }
                None => EBADF as i64,
            }
        }
        IORING_OP_SYNC_FILE_RANGE => 0,
        IORING_OP_FADVISE | IORING_OP_MADVISE => 0,
        // ── Network group (Task 5). All route through the existing
        // socket syscall internals against the owner (worker thread
        // swap makes current_thread() == owner during execution).
        IORING_OP_SOCKET => {
            super::net::sys_socket(sqe.fd as u64, sqe.off, sqe.len as u64) as i64
        }
        IORING_OP_BIND => super::net::sys_bind(target_fd(ctx, sqe) as u64, sqe.addr, sqe.len as u64) as i64,
        IORING_OP_LISTEN => super::net::sys_listen(target_fd(ctx, sqe) as u64, sqe.len as i32) as i64,
        IORING_OP_CONNECT => super::net::sys_connect(target_fd(ctx, sqe) as u64, sqe.addr, sqe.len as u64) as i64,
        IORING_OP_ACCEPT => {
            // accept_flags live in the rw_flags union (liburing
            // io_uring_prep_accept); IORING_ACCEPT_DONTWAIT may also
            // arrive via ioprio. Map both onto accept4's SOCK_* bits.
            // The multishot bit(s) are handled by the worker loop and
            // never reach accept4.
            const SOCK_NONBLOCK_F: u32 = 0o4000;
            const SOCK_CLOEXEC_F: u32 = 0o2000000;
            let mut f = sqe.rw_flags & (SOCK_NONBLOCK_F | SOCK_CLOEXEC_F);
            if sqe.rw_flags & 2 != 0 || sqe.ioprio & 2 != 0 {
                f |= SOCK_NONBLOCK_F;
            }
            super::net::sys_accept4(target_fd(ctx, sqe) as u64, sqe.addr, sqe.addr3, f as u64) as i64
        }
        IORING_OP_SEND | IORING_OP_SEND_ZC => {
            super::net::sys_sendto(target_fd(ctx, sqe) as u64, sqe.addr, sqe.len as u64, sqe.rw_flags as u64, 0, 0) as i64
        }
        IORING_OP_RECV | IORING_OP_RECV_ZC => {
            super::net::sys_recvfrom(target_fd(ctx, sqe) as u64, sqe.addr, sqe.len as u64, sqe.rw_flags as u64, 0, 0) as i64
        }
        IORING_OP_SENDMSG | IORING_OP_SENDMSG_ZC => {
            super::net::sys_sendmsg(target_fd(ctx, sqe) as u64, sqe.addr, sqe.rw_flags as u64) as i64
        }
        IORING_OP_RECVMSG => {
            super::net::sys_recvmsg(target_fd(ctx, sqe) as u64, sqe.addr, sqe.rw_flags as u64) as i64
        }
        // liburing prep_shutdown: how is sqe->len, not sqe->off.
        IORING_OP_SHUTDOWN => super::net::sys_shutdown(target_fd(ctx, sqe) as u64, sqe.len as u64) as i64,
        IORING_OP_PIPE => {
            const O_NONBLOCK_F: u32 = 0o4000;
            const O_CLOEXEC_F: u32 = 0o2000000;
            super::fsio::sys_pipe(
                sqe.addr as *mut i32,
                sqe.rw_flags & O_NONBLOCK_F != 0,
                sqe.rw_flags & O_CLOEXEC_F != 0,
            ) as i64
        }
        // ── Task 6 group. Timeout/poll-add/read-multishot are
        // intercepted by ring_worker (they park); reaching execute_sqe
        // for them means a dispatch bug, so fail loudly-ish.
        IORING_OP_TIMEOUT | IORING_OP_LINK_TIMEOUT | IORING_OP_POLL_ADD
        | IORING_OP_READ_MULTISHOT => EOPNOTSUPP as i64,
        IORING_OP_TIMEOUT_REMOVE => {
            let target = sqe.addr;
            let mut inner = ctx.inner.lock();
            if inner.timeouts_active.remove(&target) {
                inner.multishot_cancel.insert(target);
                0
            } else {
                -2 // ENOENT
            }
        }
        IORING_OP_POLL_REMOVE => {
            let target = sqe.addr;
            let mut inner = ctx.inner.lock();
            if inner.poll_active.remove(&target) {
                inner.multishot_cancel.insert(target);
                0
            } else {
                -2 // ENOENT
            }
        }
        IORING_OP_PROVIDE_BUFFERS => {
            // liburing prep: fd=nr buffers, len=each len, off=start id,
            // buf_index=bgid, addr=base.
            let bgid = sqe.buf_index;
            let nr = sqe.fd;
            let blen = sqe.len;
            if nr <= 0 || blen == 0 || sqe.addr == 0 {
                return EINVAL as i64;
            }
            let mut inner = ctx.inner.lock();
            let ring = match inner.buffer_rings.iter_mut().find(|r| r.bgid == bgid) {
                Some(r) => r,
                None => {
                    inner.buffer_rings.push(PbufRing {
                        bgid,
                        entries: alloc::collections::VecDeque::new(),
                        next_id: sqe.off as u32,
                    });
                    inner.buffer_rings.last_mut().unwrap()
                }
            };
            for i in 0..nr as u64 {
                let id = ring.next_id;
                ring.next_id = ring.next_id.wrapping_add(1);
                ring.entries.push_back((id, sqe.addr + i * blen as u64, blen));
            }
            0
        }
        IORING_OP_REMOVE_BUFFERS => {
            let bgid = sqe.buf_index;
            let nr = sqe.fd;
            if nr < 0 {
                return EINVAL as i64;
            }
            let mut inner = ctx.inner.lock();
            match inner.buffer_rings.iter_mut().find(|r| r.bgid == bgid) {
                Some(ring) => {
                    for _ in 0..nr {
                        if ring.entries.pop_back().is_none() {
                            break;
                        }
                    }
                    0
                }
                None => 0,
            }
        }
        IORING_OP_MSG_RING => {
            // addr = command (0 = DATA; SEND_FD unsupported in v1).
            // fd = target ring fd, len = res value, off = target user_data.
            if sqe.addr != 0 {
                return EOPNOTSUPP as i64;
            }
            let target_ctx = match ring_from_fd(target_fd(ctx, sqe) as usize) {
                Some(c) => c,
                None => return EBADF as i64,
            };
            // Linux requires same uid; compare peer owner uid to ours.
            let peer_uid = target_ctx.owner.lock().uid;
            let my_uid = owner.lock().uid;
            if peer_uid != my_uid {
                return (-1i64) as i64; // EPERM
            }
            let mut cqe_flags = 0u32;
            if sqe.rw_flags & 2 != 0 {
                // IORING_MSG_RING_FLAGS_PASS: file_index -> cqe->flags
                cqe_flags = sqe.file_index;
            }
            post_cqe_retry(&target_ctx, sqe.off, sqe.len as i64, cqe_flags);
            0
        }
        IORING_OP_ASYNC_CANCEL => {
            // Default mode keys on user_data (sqe->addr). Queued items
            // are removed and completed -ECANCELED immediately;
            // in-flight multishot/timeout/poll streams get the cancel
            // flag and post their own terminal CQE.
            let target = sqe.addr;
            let queued_pos = {
                let inner = ctx.inner.lock();
                inner
                    .work_queue
                    .iter()
                    .position(|(w, _)| { let u = w.user_data; u == target })
            };
            if let Some(pos) = queued_pos {
                let mut inner = ctx.inner.lock();
                if inner.work_queue.remove(pos).is_some() {
                    inner.active_requests.remove(&target);
                    inner.timeouts_active.remove(&target);
                    inner.poll_active.remove(&target);
                    drop(inner);
                    post_cqe_retry(ctx, target, ECANCELED, 0);
                    return 0;
                }
            }
            let mut inner = ctx.inner.lock();
            if inner.active_requests.contains(&target) {
                inner.multishot_cancel.insert(target);
                drop(inner);
                // The target stream's worker may be parked (PipeWait
                // between multishot-accept attempts, IoWait, ...):
                // wake broadly so it observes the cancel promptly.
                crate::tasks::wake_pipe_waiters();
                crate::tasks::wake_io_waiters(ctx.ring_id());
                0
            } else {
                -2 // ENOENT
            }
        }
        IORING_OP_URING_CMD | IORING_OP_URING_CMD128 | IORING_OP_NOP128 => {
            EOPNOTSUPP as i64
        }
        // ── Coverage group (final 19 opcodes) ──
        IORING_OP_FILES_UPDATE => {
            // addr=fds array, len=nr_fds, off=offset (sqe form of the
            // REGISTER_FILES_UPDATE operation).
            let offset = sqe.off as usize;
            let nr = sqe.len as usize;
            if sqe.addr == 0 || !validate_user_read_range(sqe.addr, nr * 4) {
                return EFAULT as i64;
            }
            let mut inner = ctx.inner.lock();
            let need = offset + nr;
            if inner.registered_files.len() < need {
                inner.registered_files.resize(need, -1);
            }
            for i in 0..nr {
                let f = unsafe {
                    core::ptr::read_unaligned((sqe.addr + (i * 4) as u64) as *const i32)
                };
                inner.registered_files[offset + i] = f;
            }
            nr as i64
        }
        IORING_OP_EPOLL_CTL => super::epoll::sys_epoll_ctl(
            target_fd(ctx, sqe),
            sqe.len as i32,
            sqe.off as i32,
            sqe.addr as *mut super::epoll::EpollEvent,
        ) as i64,
        IORING_OP_EPOLL_WAIT => super::epoll::sys_epoll_wait(
            target_fd(ctx, sqe),
            sqe.addr as *mut super::epoll::EpollEvent,
            sqe.len as i32,
            -1,
        ) as i64,
        IORING_OP_SPLICE => splice_impl(owner, ctx, sqe),
        IORING_OP_TEE => tee_impl(owner, ctx, sqe),
        IORING_OP_RENAMEAT => super::fsio::sys_renameat2(
            sqe.fd,
            sqe.addr,
            sqe.len as i32,
            sqe.off,
            sqe.rw_flags,
        ) as i64,
        IORING_OP_UNLINKAT => {
            super::fsio::sys_unlinkat(target_fd(ctx, sqe), sqe.addr, sqe.rw_flags) as i64
        }
        IORING_OP_MKDIRAT => {
            super::fsio::sys_mkdirat(target_fd(ctx, sqe), sqe.addr, sqe.len) as i64
        }
        IORING_OP_SYMLINKAT => {
            super::fsio::sys_symlinkat(sqe.addr, target_fd(ctx, sqe), sqe.off) as i64
        }
        IORING_OP_LINKAT => super::fsio::sys_linkat(
            sqe.fd,
            sqe.addr,
            sqe.len as i32,
            sqe.off,
            sqe.rw_flags,
        ) as i64,
        // No xattr storage on any fs here: Linux answers -EOPNOTSUPP
        // for filesystems without xattr support.
        IORING_OP_FSETXATTR | IORING_OP_SETXATTR | IORING_OP_FGETXATTR
        | IORING_OP_GETXATTR => EOPNOTSUPP as i64,
        IORING_OP_WAITID => super::proc::sys_waitid(
            sqe.len,
            sqe.fd as u32,
            sqe.off,
            sqe.file_index,
        ) as i64,
        IORING_OP_FUTEX_WAIT => {
            // fd = futex op flags (PRIVATE/CLOCKRT), addr = uaddr,
            // off = val, addr3 = mask, rw_flags = IORING_FUTEX_*.
            let uaddr = sqe.addr;
            if uaddr == 0 || !validate_user_read_range(uaddr, 4) {
                return EFAULT as i64;
            }
            let mask = sqe.addr3 as u32;
            let cur = unsafe { core::ptr::read_volatile(uaddr as *const u32) };
            let val = sqe.off as u32;
            if cur & mask != val & mask {
                return EAGAIN_NEG;
            }
            super::misc::sys_futex(
                uaddr as *mut u32,
                sqe.fd & 0x180, // FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME
                cur,
                0,
                core::ptr::null_mut(),
                0,
            ) as i64
        }
        IORING_OP_FUTEX_WAKE => {
            let uaddr = sqe.addr;
            if uaddr == 0 || !validate_user_read_range(uaddr, 4) {
                return EFAULT as i64;
            }
            let wr = super::misc::sys_futex(
                uaddr as *mut u32,
                1 | (sqe.fd & 0x180), // FUTEX_WAKE
                sqe.off as u32,
                0,
                core::ptr::null_mut(),
                0,
            ) as i64;
            wr
        }
        IORING_OP_FUTEX_WAITV => {
            // addr = futex_waitv[nr] {u64 val; u64 uaddr; u32 flags;
            // u32 resv}. Approximation: value-check every word, then
            // park on the first via plain FUTEX_WAIT (multi-word wake
            // matching simplified to the first entry).
            let nr = sqe.len as usize;
            if nr == 0 || nr > 128 {
                return EINVAL as i64;
            }
            if sqe.addr == 0 || !validate_user_read_range(sqe.addr, nr * 24) {
                return EFAULT as i64;
            }
            let mut first: Option<(u64, u32, u32)> = None;
            for i in 0..nr {
                let base = sqe.addr + (i * 24) as u64;
                let val = unsafe { core::ptr::read_unaligned(base as *const u64) } as u32;
                let uaddr = unsafe { core::ptr::read_unaligned((base + 8) as *const u64) };
                let aflags = unsafe { core::ptr::read_unaligned((base + 16) as *const u32) };
                if uaddr == 0 || !validate_user_read_range(uaddr, 4) {
                    return EFAULT as i64;
                }
                let cur = unsafe { core::ptr::read_volatile(uaddr as *const u32) };
                if cur != val {
                    return EAGAIN_NEG;
                }
                if first.is_none() {
                    first = Some((uaddr, val, aflags));
                }
            }
            let (uaddr, val, aflags) = first.unwrap();
            super::misc::sys_futex(
                uaddr as *mut u32,
                (aflags & 0x180) as i32,
                val,
                0,
                core::ptr::null_mut(),
                0,
            ) as i64
        }
        IORING_OP_FIXED_FD_INSTALL => {
            // Source: fixed-table entry if IOSQE_FIXED_FILE names a
            // live slot, else sqe.fd as a real descriptor (liburing's
            // prep sets FIXED_FILE with a real fd for first install;
            // both readings are accepted). Destination: file_index,
            // or first free/appended slot for IORING_FILE_INDEX_ALLOC.
            let mut src = -1i32;
            if sqe.flags & IOSQE_FIXED_FILE != 0 {
                if let Some(f) = ctx
                    .inner
                    .lock()
                    .registered_files
                    .get(sqe.fd as usize)
                    .copied()
                {
                    if f >= 0 {
                        src = f;
                    }
                }
            }
            if src < 0 {
                src = sqe.fd;
            }
            if src < 0 {
                return EBADF as i64;
            }
            {
                let p = owner.lock();
                if p.fd_table.get(src as usize).cloned().flatten().is_none() {
                    return EBADF as i64;
                }
            }
            let mut inner = ctx.inner.lock();
            let idx = if sqe.file_index == u32::MAX {
                match inner.registered_files.iter().position(|&f| f < 0) {
                    Some(p) => p,
                    None => {
                        inner.registered_files.push(-1);
                        inner.registered_files.len() - 1
                    }
                }
            } else {
                let d = sqe.file_index as usize;
                if inner.registered_files.len() <= d {
                    inner.registered_files.resize(d + 1, -1);
                }
                d
            };
            inner.registered_files[idx] = src;
            idx as i64
        }
        _ => EINVAL as i64,
    }
}

fn open_file_by_num(
    owner: &Arc<SpinLock<crate::tasks::Process>>,
    fd: i32,
) -> Option<Arc<SpinLock<OpenFile>>> {
    if fd < 0 {
        return None;
    }
    let p = owner.lock();
    p.fd_table.get(fd as usize).cloned().flatten()
}

fn fs_node_of(arc: &Arc<SpinLock<OpenFile>>) -> Option<Arc<dyn crate::fs::vfs::FileNode>> {
    let of = arc.lock();
    match &of.vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => Some(node.clone()),
        _ => None,
    }
}

fn pipe_shared_of(arc: &Arc<SpinLock<OpenFile>>) -> Option<Arc<SpinLock<crate::fs::vfs::PipeBuffer>>> {
    let of = arc.lock();
    match &of.vnode {
        crate::fs::vfs::VNode::Pipe { shared, .. } => Some(shared.clone()),
        _ => None,
    }
}

/// SPLICE (30): fd = fd_out, file_index = splice_fd_in, addr =
/// splice_off_in, off = off_out, len = nbytes, rw_flags =
/// splice_flags (bit31 = SPLICE_F_FD_IN_FIXED). Implemented as a
/// kernel-buffered copy: read_at/read_file from the source, then
/// write_at/write_file to the destination (offset -1 = cursor).
fn splice_impl(
    owner: &Arc<SpinLock<crate::tasks::Process>>,
    ctx: &RingContext,
    sqe: &IoUringSqe,
) -> i64 {
    let fd_out = target_fd(ctx, sqe);
    let mut fd_in = sqe.file_index as i32;
    if sqe.rw_flags & (1u32 << 31) != 0 {
        fd_in = ctx
            .inner
            .lock()
            .registered_files
            .get(fd_in as usize)
            .copied()
            .unwrap_or(-1);
    }
    let in_arc = match open_file_by_num(owner, fd_in) {
        Some(f) => f,
        None => return EBADF as i64,
    };
    let out_arc = match open_file_by_num(owner, fd_out) {
        Some(f) => f,
        None => return EBADF as i64,
    };
    let nbytes = sqe.len as usize;
    if nbytes == 0 {
        return 0;
    }
    let mut buf = vec![0u8; nbytes];
    let off_in = sqe.addr as i64;
    let read_res = match fs_node_of(&in_arc) {
        Some(node) if off_in >= 0 => node.read_at(off_in as usize, &mut buf),
        _ => OpenFile::read_file(&in_arc, &mut buf),
    };
    let n = match read_res {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    if n == 0 {
        return 0;
    }
    let off_out = sqe.off as i64;
    let write_res = match fs_node_of(&out_arc) {
        Some(node) if off_out >= 0 => node.write_at(off_out as usize, &buf[..n]),
        _ => OpenFile::write_file(&out_arc, &buf[..n]),
    };
    match write_res {
        Ok(w) => w as i64,
        Err(e) => e as i64,
    }
}

/// TEE (33): fd = fd_out pipe, file_index = fd_in pipe, len = nbytes.
/// Both ends must be pipes (Linux requirement). Copies without
/// consuming the input; locks taken sequentially (never nested).
fn tee_impl(
    owner: &Arc<SpinLock<crate::tasks::Process>>,
    ctx: &RingContext,
    sqe: &IoUringSqe,
) -> i64 {
    let fd_out = target_fd(ctx, sqe);
    let fd_in = sqe.file_index as i32;
    let in_arc = match open_file_by_num(owner, fd_in) {
        Some(f) => f,
        None => return EBADF as i64,
    };
    let out_arc = match open_file_by_num(owner, fd_out) {
        Some(f) => f,
        None => return EBADF as i64,
    };
    let in_shared = match pipe_shared_of(&in_arc) {
        Some(s) => s,
        None => return EINVAL as i64,
    };
    let out_shared = match pipe_shared_of(&out_arc) {
        Some(s) => s,
        None => return EINVAL as i64,
    };
    let want = sqe.len as usize;
    let nonblock = sqe.rw_flags & 1 != 0; // SPLICE_F_NONBLOCK
    loop {
        let space = {
            let ob = out_shared.lock();
            ob.capacity.saturating_sub(ob.buffer.len())
        };
        let mut chunk: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        let at_eof = {
            let ib = in_shared.lock();
            if ib.buffer.is_empty() {
                Arc::strong_count(&ib.write_token) == 1
            } else {
                let n = want.min(ib.buffer.len()).min(space);
                chunk.extend(ib.buffer.iter().take(n).copied());
                false
            }
        };
        if at_eof {
            return 0;
        }
        if chunk.is_empty() {
            if nonblock {
                return EAGAIN_NEG;
            }
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
            continue;
        }
        let n = chunk.len();
        {
            let mut ob = out_shared.lock();
            for b in chunk {
                ob.buffer.push_back(b);
            }
        }
        crate::tasks::wake_pipe_waiters();
        return n as i64;
    }
}

/// Snapshot up to `n` SQEs starting at `sq_head` (following the ring
/// array indirection). Caller validated the ranges. Shared by enter
/// (inline path) and workers.
fn snapshot_sqes(ctx: &RingContext, sq_ring_uaddr: u64, sqes_uaddr: u64, sq_head: u32, n: u32) -> alloc::vec::Vec<IoUringSqe> {
    let sq_mask = ctx.sq_entries - 1;
    let mut out = alloc::vec::Vec::with_capacity(n as usize);
    for i in 0..n {
        let slot = (sq_head.wrapping_add(i)) & sq_mask;
        let sqe_index = unsafe {
            core::ptr::read_volatile((sq_ring_uaddr + SQ_ARRAY + slot as u64 * 4) as *const u32)
        } & sq_mask;
        let sqe = unsafe {
            core::ptr::read_unaligned(
                (sqes_uaddr + sqe_index as u64 * SQE_SIZE as u64) as *const IoUringSqe,
            )
        };
        out.push(sqe);
    }
    out
}

/// Per-ring worker entry (Task 3, `fn(u64) -> !` over `arg = ring_id`).
/// Drains the ring's work queue, pinning the owner's mm around each
/// item, posting CQEs, parking on IoWait when empty. Exits when the
/// ring is released and the queue is drained. Resolution of `arg`
/// (phys base) back to the RingContext goes through the registry.
fn ring_worker(ring_id: u64) -> ! {
    let ctx = match ring_ctx_by_id(ring_id) {
        Some(c) => c,
        None => loop {
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::IoWait { ring_id });
        },
    };
    loop {
        let item = ctx.inner.lock().work_queue.pop_front();
        match item {
            Some((sqe, resolved_file)) => {
                crate::smp::switch_to_process(&ctx.owner);
                crate::tasks::fault_stash_set_process(&ctx.owner);
                // Run the op as the owner thread: syscall internals
                // (open/close/statx/creds/dirfd resolution) key off
                // current_thread().process — the worker's dummy process
                // would allocate fds nobody can see. Swap in a clone
                // with process=owner, restore the worker clone after
                // (same-CPU slot, only this thread touches it).
                let saved_thread = crate::tasks::current_thread();
                if let Some(mut t) = saved_thread.clone() {
                    t.lock().process = ctx.owner.clone();
                    crate::tasks::set_current_thread(Some(t));
                }
                // Multishot accept (IORING_ACCEPT_MULTISHOT in ioprio,
                // or bit0 of accept_flags): non-blocking attempts,
                // F_MORE per accepted fd, terminal CQE (-ECANCELED on
                // cancel, the errno otherwise) without F_MORE. Between
                // attempts the worker parks on PipeWait — woken by a
                // connect's wake_pipe_waiters or by ASYNC_CANCEL — so
                // cancellation lands promptly instead of on the next
                // connection.
                let multishot_accept = sqe.opcode == IORING_OP_ACCEPT
                    && ((sqe.ioprio & 1) != 0 || (sqe.rw_flags & 1) != 0);
                let ud_copy = sqe.user_data;
                if sqe.opcode == IORING_OP_TIMEOUT || sqe.opcode == IORING_OP_LINK_TIMEOUT {
                    handle_timeout(&ctx, &sqe);
                } else if sqe.opcode == IORING_OP_POLL_ADD {
                    handle_poll(&ctx, &sqe);
                } else if sqe.opcode == IORING_OP_READ_MULTISHOT {
                    handle_multishot_read(&ctx, &sqe, resolved_file.as_ref());
                } else if sqe.opcode == IORING_OP_RECV && (sqe.ioprio & IORING_RECV_MULTISHOT) != 0 {
                    handle_multishot_recv(&ctx, &sqe);
                } else if sqe.opcode == IORING_OP_RECV && (sqe.flags & IOSQE_BUFFER_SELECT) != 0 {
                    handle_buffered_recv(&ctx, &sqe);
                } else if multishot_accept {
                    let ud = sqe.user_data;
                    let mut attempt = sqe;
                    attempt.rw_flags |= 0o4000; // SOCK_NONBLOCK
                    loop {
                        if ctx.inner.lock().multishot_cancel.contains(&ud) {
                            post_cqe_retry(&ctx, ud, ECANCELED, 0);
                            break;
                        }
                        let res = execute_sqe(&ctx.owner, &ctx, &attempt, resolved_file.as_ref());
                        if res >= 0 {
                            post_cqe_retry(&ctx, ud, res, IORING_CQE_F_MORE);
                            continue;
                        }
                        if res == EAGAIN_NEG {
                            if let Some(mut t) = crate::tasks::current_thread() {
                                t.lock().pipe_seq_baseline = crate::tasks::PIPE_WAKE_SEQ
                                    .load(core::sync::atomic::Ordering::Relaxed);
                                crate::tasks::set_current_thread(Some(t));
                            }
                            crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
                            crate::smp::switch_to_process(&ctx.owner);
                            crate::tasks::fault_stash_set_process(&ctx.owner);
                            continue;
                        }
                        post_cqe_retry(&ctx, ud, res, 0);
                        break;
                    }
                    ctx.inner.lock().multishot_cancel.remove(&ud);
                } else {
                    let res = execute_sqe(&ctx.owner, &ctx, &sqe, resolved_file.as_ref());
                    post_cqe_retry(&ctx, sqe.user_data, res, 0);
                }
                ctx.inner.lock().active_requests.remove(&ud_copy);
                if let Some(t) = saved_thread {
                    crate::tasks::set_current_thread(Some(t));
                }
                crate::tasks::fault_stash_clear();
                crate::smp::switch_to_kernel_cr3();
            }
            None => {
                if ctx.released.load(core::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::IoWait { ring_id });
            }
        }
    }
    // Worker exit: retire this Thread. Threads are never reaped by
    // PID 1 (no PROCESS_TABLE entry); exit_current_thread parks it on
    // the next dispatch forever — acceptable for the bounded worker
    // lifetime (rings are long-lived; Task 8 counts them).
    crate::tasks::exit_current_thread(0);
}

fn now_ticks() -> u64 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

fn repin_owner(ctx: &RingContext) {
    crate::smp::switch_to_process(&ctx.owner);
    crate::tasks::fault_stash_set_process(&ctx.owner);
}

/// Park the worker for `ms` ticks (Sleep deadline; the tick sweep
/// wakes it), then re-pin the owner mm. Used by the self-paced
/// multishot/poll/timeout loops, which re-check their condition
/// (data, cancellation, expiry) after every wake.
fn park_sleep(ctx: &RingContext, ms: u64) {
    let deadline = now_ticks().saturating_add(ms);
    crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
    repin_owner(ctx);
}

fn is_cancelled(ctx: &RingContext, ud: u64) -> bool {
    ctx.inner.lock().multishot_cancel.contains(&ud)
}

fn clear_cancel(ctx: &RingContext, ud: u64) {
    ctx.inner.lock().multishot_cancel.remove(&ud);
}

fn pop_buffer(ctx: &RingContext, bgid: u16) -> Option<(u32, u64, u32)> {
    let mut inner = ctx.inner.lock();
    inner
        .buffer_rings
        .iter_mut()
        .find(|r| r.bgid == bgid)
        .and_then(|r| r.entries.pop_front())
}

fn push_buffer_front(ctx: &RingContext, bgid: u16, e: (u32, u64, u32)) {
    let mut inner = ctx.inner.lock();
    if let Some(r) = inner.buffer_rings.iter_mut().find(|r| r.bgid == bgid) {
        r.entries.push_front(e);
    }
}

/// TIMEOUT / LINK_TIMEOUT (worker-intercepted): sleep in slices until
/// the deadline, a TIMEOUT_REMOVE/ASYNC_CANCEL, then post. Expiry res
/// is 0 with IORING_TIMEOUT_ETIME_SUCCESS, else -ETIME (Linux).
/// LINK_TIMEOUT chain semantics are approximated: it behaves as a
/// plain timeout on this ring (the linked predecessor has usually
/// already completed by execution time in this dispatch design).
fn handle_timeout(ctx: &RingContext, sqe: &IoUringSqe) {
    let ud = sqe.user_data;
    let flags = sqe.rw_flags;
    let abs = flags & IORING_TIMEOUT_ABS != 0;
    let bad = |ctx: &RingContext, ud: u64, e: i64| {
        post_cqe_retry(ctx, ud, e, 0);
        ctx.inner.lock().timeouts_active.remove(&ud);
    };
    let deadline: u64 = if flags & IORING_TIMEOUT_IMMEDIATE_ARG != 0 {
        let ms = sqe.addr / 1_000_000;
        if abs { ms } else { now_ticks().saturating_add(ms) }
    } else {
        if sqe.addr == 0 || !validate_user_read_range(sqe.addr, 16) {
            bad(ctx, ud, EFAULT as i64);
            return;
        }
        let sec = unsafe { core::ptr::read_unaligned(sqe.addr as *const i64) };
        let nsec = unsafe { core::ptr::read_unaligned((sqe.addr + 8) as *const i64) };
        if sec < 0 || nsec < 0 {
            bad(ctx, ud, EINVAL as i64);
            return;
        }
        let ms = (sec as u64).saturating_mul(1000) + (nsec as u64) / 1_000_000;
        if abs { ms } else { now_ticks().saturating_add(ms) }
    };
    loop {
        if is_cancelled(ctx, ud) {
            clear_cancel(ctx, ud);
            ctx.inner.lock().timeouts_active.remove(&ud);
            return;
        }
        let now = now_ticks();
        if now >= deadline {
            let res = if flags & IORING_TIMEOUT_ETIME_SUCCESS != 0 { 0 } else { ETIME_NEG };
            post_cqe_retry(ctx, ud, res, 0);
            ctx.inner.lock().timeouts_active.remove(&ud);
            return;
        }
        let slice = (deadline - now).min(5);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
            deadline: now.saturating_add(slice),
        });
        repin_owner(ctx);
    }
}

/// POLL_ADD (worker-intercepted): readiness sampled via the epoll
/// probe in 2ms slices until the mask hits, cancelled, or (multishot,
/// sqe->len bit0) the fd goes unready again. CQE res = revents.
fn handle_poll(ctx: &RingContext, sqe: &IoUringSqe) {
    let ud = sqe.user_data;
    let mask = sqe.rw_flags;
    let multi = sqe.len & IORING_POLL_ADD_MULTI != 0;
    let fd = target_fd(ctx, sqe);
    if fd < 0 {
        post_cqe_retry(ctx, ud, EBADF as i64, 0);
        ctx.inner.lock().poll_active.remove(&ud);
        return;
    }
    'outer: loop {
        if is_cancelled(ctx, ud) {
            clear_cancel(ctx, ud);
            post_cqe_retry(ctx, ud, ECANCELED, 0);
            break;
        }
        let rev = super::epoll::check_fd_readiness(0, fd);
        if rev & mask != 0 {
            post_cqe_retry(ctx, ud, rev as i64, if multi { IORING_CQE_F_MORE } else { 0 });
            if !multi {
                break;
            }
            // Multishot is edge-ish here: re-arm only once unready.
            loop {
                if is_cancelled(ctx, ud) {
                    continue 'outer;
                }
                if super::epoll::check_fd_readiness(0, fd) & mask == 0 {
                    break;
                }
                park_sleep(ctx, 2);
            }
            continue;
        }
        park_sleep(ctx, 2);
    }
    ctx.inner.lock().poll_active.remove(&ud);
}

/// READ_MULTISHOT (worker-intercepted): repeated reads into provided
/// buffers (buf_index = bgid), F_MORE|F_BUFFER per chunk, terminal
/// CQE on cancel (-ECANCELED), error, EOF (res 0), or buffer
/// exhaustion (-ENOBUFS).
fn handle_multishot_read(
    ctx: &RingContext,
    sqe: &IoUringSqe,
    resolved: Option<&Arc<SpinLock<OpenFile>>>,
) {
    let ud = sqe.user_data;
    let bgid = sqe.buf_index;
    let file = match resolved.cloned().or_else(|| resolve_open_file(&ctx.owner, ctx, sqe)) {
        Some(f) => f,
        None => {
            post_cqe_retry(ctx, ud, EBADF as i64, 0);
            return;
        }
    };
    loop {
        if is_cancelled(ctx, ud) {
            clear_cancel(ctx, ud);
            post_cqe_retry(ctx, ud, ECANCELED, 0);
            break;
        }
        let (bid, baddr, blen) = match pop_buffer(ctx, bgid) {
            Some(b) => b,
            None => {
                post_cqe_retry(ctx, ud, ENOBUFS_NEG, 0);
                break;
            }
        };
        let n = sqe.len.min(blen);
        match do_read_at(&file, baddr, n, sqe.off) {
            Ok(0) => {
                post_cqe_retry(ctx, ud, 0, IORING_CQE_F_BUFFER | ((bid as u32) << 16));
                break;
            }
            Ok(v) => {
                post_cqe_retry(
                    ctx,
                    ud,
                    v as i64,
                    IORING_CQE_F_MORE | IORING_CQE_F_BUFFER | ((bid as u32) << 16),
                );
            }
            Err(e) => {
                push_buffer_front(ctx, bgid, (bid, baddr, blen));
                post_cqe_retry(ctx, ud, e as i64, 0);
                break;
            }
        }
    }
}

/// RECV with IORING_RECV_MULTISHOT (ioprio bit1): repeated
/// non-blocking recvs into provided buffers (same completion/terminal
/// rules as READ_MULTISHOT). EAGAIN parks briefly and retries, which
/// is also what makes cancellation prompt.
fn handle_multishot_recv(ctx: &RingContext, sqe: &IoUringSqe) {
    const MSG_DONTWAIT_F: u64 = 0x40;
    let ud = sqe.user_data;
    let bgid = sqe.buf_index;
    let eff = target_fd(ctx, sqe);
    if eff < 0 {
        post_cqe_retry(ctx, ud, EBADF as i64, 0);
        return;
    }
    loop {
        if is_cancelled(ctx, ud) {
            clear_cancel(ctx, ud);
            post_cqe_retry(ctx, ud, ECANCELED, 0);
            break;
        }
        let (bid, baddr, blen) = match pop_buffer(ctx, bgid) {
            Some(b) => b,
            None => {
                post_cqe_retry(ctx, ud, ENOBUFS_NEG, 0);
                break;
            }
        };
        let n = (sqe.len as u64).min(blen as u64);
        let res = super::net::sys_recvfrom(
            eff as u64,
            baddr,
            n,
            (sqe.rw_flags as u64) | MSG_DONTWAIT_F,
            0,
            0,
        ) as i64;
        if res == EAGAIN_NEG {
            push_buffer_front(ctx, bgid, (bid, baddr, blen));
            park_sleep(ctx, 2);
            continue;
        }
        if res < 0 {
            push_buffer_front(ctx, bgid, (bid, baddr, blen));
            post_cqe_retry(ctx, ud, res, 0);
            break;
        }
        if res == 0 {
            post_cqe_retry(ctx, ud, 0, IORING_CQE_F_BUFFER | ((bid as u32) << 16));
            break;
        }
        post_cqe_retry(
            ctx,
            ud,
            res,
            IORING_CQE_F_MORE | IORING_CQE_F_BUFFER | ((bid as u32) << 16),
        );
    }
}

/// RECV with IOSQE_BUFFER_SELECT (single-shot): one recv into the
/// next provided buffer of group buf_index.
fn handle_buffered_recv(ctx: &RingContext, sqe: &IoUringSqe) {
    let ud = sqe.user_data;
    let bgid = sqe.buf_index;
    let eff = target_fd(ctx, sqe);
    if eff < 0 {
        post_cqe_retry(ctx, ud, EBADF as i64, 0);
        return;
    }
    match pop_buffer(ctx, bgid) {
        None => {
            post_cqe_retry(ctx, ud, ENOBUFS_NEG, 0);
        }
        Some((bid, baddr, blen)) => {
            let n = (sqe.len as u64).min(blen as u64);
            let res = super::net::sys_recvfrom(
                eff as u64,
                baddr,
                n,
                sqe.rw_flags as u64,
                0,
                0,
            ) as i64;
            if res < 0 {
                push_buffer_front(ctx, bgid, (bid, baddr, blen));
                post_cqe_retry(ctx, ud, res, 0);
            } else {
                post_cqe_retry(ctx, ud, res, IORING_CQE_F_BUFFER | ((bid as u32) << 16));
            }
        }
    }
}

/// Find a live ring by its stable id (SQ ring phys base).
fn ring_ctx_by_id(ring_id: u64) -> Option<Arc<RingContext>> {
    let rings = RING_CTX.lock();
    rings.iter().filter_map(|s| s.as_ref()).find(|c| c.ring_id() == ring_id).cloned()
}

/// Lazily spawn up to 2 workers for `ctx` (once mappings exist).
fn ensure_workers(ctx: &Arc<RingContext>) {
    let spawn = {
        let mut inner = ctx.inner.lock();
        if inner.workers_spawned >= 2 || inner.sq_ring_uaddr == 0 {
            false
        } else {
            inner.workers_spawned += 1;
            true
        }
    };
    if spawn {
        crate::tasks::kthread_spawn(ring_worker, ctx.ring_id());
    }
}

/// Post one CQE. Claims the next CQ slot under `inner` (so concurrent
/// posters — inline enter + workers — can never interleave tails),
/// writes the entry at the claimed index, then publishes the new tail.
/// Returns false when the CQ ring is full (CQ_OVERFLOW bumped; caller
/// keeps the work pending — full backpressure semantics in Task 8).
fn post_cqe(ctx: &RingContext, user_data: u64, res: i64, flags: u32) -> bool {
    let cq_mask = ctx.cq_entries - 1;
    let (cq_uaddr, idx) = {
        let mut inner = ctx.inner.lock();
        if inner.cq_ring_uaddr == 0 {
            return false;
        }
        let head = unsafe { core::ptr::read_volatile((inner.cq_ring_uaddr + CQ_HEAD) as *const u32) };
        if inner.cq_tail.wrapping_sub(head) & cq_mask >= ctx.cq_entries - 1 {
            unsafe {
                let p = (inner.cq_ring_uaddr + CQ_OVERFLOW) as *mut u32;
                core::ptr::write_volatile(p, core::ptr::read_volatile(p).wrapping_add(1));
            }
            return false;
        }
        let idx = inner.cq_tail & cq_mask;
        inner.cq_tail = inner.cq_tail.wrapping_add(1);
        (inner.cq_ring_uaddr, idx)
    };
    let stride = if ctx.cqe32 { 32u64 } else { 16u64 };
    unsafe {
        let ent = cq_uaddr + CQ_CQES + idx as u64 * stride;
        core::ptr::write_unaligned(
            ent as *mut IoUringCqe,
            IoUringCqe { user_data, res: res as i32, flags },
        );
        if ctx.cqe32 {
            core::ptr::write_bytes((ent + 16) as *mut u8, 0, 16);
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        let new_tail = {
            let inner = ctx.inner.lock();
            inner.cq_tail
        };
        core::ptr::write_volatile((cq_uaddr + CQ_TAIL) as *mut u32, new_tail);
    }
    // Wake GETEVENTS waiters (Task 3 Step 3; harmless before that —
    // no thread parks with a ring key yet).
    crate::tasks::wake_io_waiters(ctx.ring_id());
    signal_eventfd(ctx);
    true
}

/// Worker-context CQE post with backpressure: retries (1-tick Sleep
/// slices, owner mm re-pinned after each wake) until the CQ has room
/// or the ring is released. Used for every completion posted from a
/// worker; the inline consume path keeps single-attempt post_cqe so
/// submission can stop at a full CQ instead of blocking the enterer.
/// Overflow accounting still bumps once per failed attempt inside
/// post_cqe (Linux surfaces this via CQ_OVERFLOW).
fn post_cqe_retry(ctx: &RingContext, user_data: u64, res: i64, flags: u32) {
    loop {
        if post_cqe(ctx, user_data, res, flags) {
            return;
        }
        if ctx.released.load(core::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let deadline = now_ticks().saturating_add(1);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
        crate::smp::switch_to_process(&ctx.owner);
        crate::tasks::fault_stash_set_process(&ctx.owner);
    }
}

/// Signal the registered eventfd (if any) on a posted CQE, mirroring
/// Linux's CQ-eventfd notification (value +1 per completion batch
/// item; readers drain with an 8-byte read).
fn signal_eventfd(ctx: &RingContext) {
    let efd = ctx.inner.lock().eventfd;
    let Some(efd) = efd else { return };
    let open = {
        let p = ctx.owner.lock();
        p.fd_table.get(efd as usize).cloned().flatten()
    };
    let Some(open) = open else { return };
    let mut of = open.lock();
    if let crate::fs::vfs::VNode::EventFd(state) = &mut of.vnode {
        let mut st = state.lock();
        st.counter = st.counter.wrapping_add(1);
        drop(st);
        drop(of);
        crate::tasks::wake_pipe_waiters();
    }
}

impl RingContext {
    /// Stable ring id for IoWait keys: physical SQ ring base (unique
    /// per ring — frames are never reused while the ring lives, and
    /// the registry slot is not stable across close/reuse).
    fn ring_id(&self) -> u64 {
        self.sq_ring_phys
    }
}

/// Consume up to `to_submit` SQEs from the SQ ring in submission
/// order: NOPs complete inline via post_cqe, restricted opcodes
/// complete -EPERM, everything else is queued to the per-ring workers
/// (file pinned at queue time). Stops at the first inline CQE that
/// cannot be posted (CQ full) and leaves the remainder unconsumed —
/// sq_head advances only past consumed SQEs. Err(()) = EFAULT.
/// Shared by io_uring_enter and the SQPOLL poller. Caller must have
/// the owner mm current (enter runs on the owner thread; the poller
/// pins it around the call).
fn consume_sq(
    ctx: &Arc<RingContext>,
    sq_ring_uaddr: u64,
    sqes_uaddr: u64,
    to_submit: u32,
) -> Result<u32, ()> {
    let sq_head = ctx.inner.lock().sq_head;
    let sq_tail = unsafe {
        core::ptr::read_volatile((sq_ring_uaddr + SQ_TAIL) as *const u32)
    };
    // sq_head is an unmasked monotonic count (masked publish broke
    // clients after the first ring wrap).
    let available = sq_tail.wrapping_sub(sq_head).min(ctx.sq_entries);
    let want = to_submit.min(available);
    if want == 0 {
        return Ok(0);
    }
    if !validate_user_read_range(sqes_uaddr, (want as usize) * SQE_SIZE)
        || !validate_user_read_range(sq_ring_uaddr + SQ_ARRAY, 4)
    {
        return Err(());
    }
    let sqes = snapshot_sqes(ctx, sq_ring_uaddr, sqes_uaddr, sq_head, want);
    let restricted = ctx.inner.lock().restricted_ops.clone();
    let mut consumed = 0u32;
    let mut queued_any = false;
    for sqe in sqes.iter() {
        if restricted.contains(&(sqe.opcode as u16)) {
            if !post_cqe(ctx, sqe.user_data, -1, 0) {
                break;
            }
            consumed += 1;
            continue;
        }
        if sqe.opcode == IORING_OP_NOP {
            if !post_cqe(ctx, sqe.user_data, 0, 0) {
                break;
            }
            consumed += 1;
        } else {
            ensure_workers(ctx);
            let f = resolve_open_file(&ctx.owner, ctx, sqe);
            let wud = sqe.user_data;
            {
                let mut inner = ctx.inner.lock();
                inner.active_requests.insert(wud);
                match sqe.opcode {
                    IORING_OP_TIMEOUT | IORING_OP_LINK_TIMEOUT => {
                        inner.timeouts_active.insert(wud);
                    }
                    IORING_OP_POLL_ADD => {
                        inner.poll_active.insert(wud);
                    }
                    _ => {}
                }
                inner.work_queue.push_back((*sqe, f));
            }
            queued_any = true;
            consumed += 1;
        }
    }
    if consumed > 0 {
        {
            let mut inner = ctx.inner.lock();
            inner.sq_head = sq_head.wrapping_add(consumed);
        }
        unsafe {
            core::ptr::write_volatile(
                (sq_ring_uaddr + SQ_HEAD) as *mut u32,
                sq_head.wrapping_add(consumed),
            );
        }
        if queued_any {
            crate::tasks::wake_io_waiters(ctx.ring_id());
        }
    }
    Ok(consumed)
}

/// SQPOLL poller (Task 7): consumes the SQ ring without enter calls.
/// Self-paced by 1-tick Sleep slices (sq_thread_idle is accepted but
/// the poll granularity is one tick in v1 — power behaviour deferred).
/// Pins the owner mm around consume_sq (snapshot/post_cqe touch user
/// VAs); exits when the ring is released.
fn sqpoll_thread(ring_id: u64) -> ! {
    let ctx = match ring_ctx_by_id(ring_id) {
        Some(c) => c,
        None => loop {
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::IoWait { ring_id });
        },
    };
    loop {
        if ctx.released.load(core::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let (sq_u, cq_u, sqe_u) = {
            let inner = ctx.inner.lock();
            (inner.sq_ring_uaddr, inner.cq_ring_uaddr, inner.sqes_uaddr)
        };
        if sq_u != 0 && cq_u != 0 && sqe_u != 0 {
            repin_owner(&ctx);
            let _ = consume_sq(&ctx, sq_u, sqe_u, u32::MAX);
            crate::smp::switch_to_kernel_cr3();
        }
        let deadline = now_ticks().saturating_add(1);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
    }
    crate::tasks::exit_current_thread(0);
}

/// Release a ring at last close (fsio::release_open_file hook):
/// unregister the slot, cancel queued work with -ECANCELED CQEs
/// (best effort — the CQ pages may still be mapped by the closer),
/// and wake workers/pollers so they observe `released` and exit.
/// Frames are intentionally not freed while mappings may exist
/// (same lifetime rule as the pre-existing registry); the slot is
/// reusable immediately.
pub(crate) fn release_ring(slot: u32) {
    let ctx = match ring_get(slot) {
        Some(c) => c,
        None => return,
    };
    if ctx
        .released
        .swap(true, core::sync::atomic::Ordering::Relaxed)
    {
        return;
    }
    {
        let mut rings = RING_CTX.lock();
        if (slot as usize) < rings.len() {
            rings[slot as usize] = None;
        }
    }
    let queued: alloc::vec::Vec<(IoUringSqe, Option<Arc<SpinLock<OpenFile>>>)> = {
        let mut inner = ctx.inner.lock();
        inner.work_queue.drain(..).collect()
    };
    for (w, _) in queued {
        let wud = w.user_data;
        ctx.inner.lock().active_requests.remove(&wud);
        post_cqe(&ctx, wud, ECANCELED, 0);
    }
    crate::tasks::wake_pipe_waiters();
    crate::tasks::wake_io_waiters(ctx.ring_id());
}

/// `struct io_uring_getevents_arg` (include/uapi/linux/io_uring.h): the
/// IORING_ENTER_EXT_ARG payload `{u64 sigmask; u32 sigmask_sz; u32
/// min_wait_usec; u64 ts}`. 24 bytes; field order and offsets are ABI.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct IoUringGeteventsArg {
    sigmask: u64,
    sigmask_sz: u32,
    min_wait_usec: u32,
    ts: u64,
}

/// Longest park slice while a CQ-wait timeout is armed. `IoWait` has no
/// deadline expiry (`wake_expired_waiters` sweeps Sleep/EpollWait/Futex
/// only), so a timed wait parks in bounded Sleep slices and re-checks the
/// CQ on each wake -- the same shape as the timed io_uring poll park in
/// fsio/poll.rs. Slices are clipped to the deadline, so this bounds the
/// added CQE wake latency (<= 5 ms); it never extends the wait.
const CQ_WAIT_SLICE_MS: u64 = 5;

/// Read a user `struct timespec` as non-negative nanoseconds: EFAULT when
/// unreadable, EINVAL for negative fields or `tv_nsec` outside [0, 1e9)
/// (the same validation ppoll/pselect6 do here).
fn read_wait_timespec_ns(ptr: u64) -> Result<u64, u64> {
    if !validate_user_read_range(ptr, 16) {
        return Err(EFAULT);
    }
    // SAFETY: 16 readable user bytes validated; unaligned user pointer.
    let (sec, nsec) = unsafe {
        (
            core::ptr::read_unaligned(ptr as *const i64),
            core::ptr::read_unaligned((ptr + 8) as *const i64),
        )
    };
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64))
}

/// Nanoseconds -> TICKS (ms) rounding up: TICKS counts milliseconds
/// (`monotonic_nanos(t) == t * 1e6`), and a sub-tick remainder still has to
/// wait a whole tick to be observed.
fn wait_ticks_from_ns(ns: u64) -> u64 {
    ns.saturating_add(999_999) / 1_000_000
}

/// Linux `set_user_sigmask()` (kernel/signal.c): swap the caller-supplied
/// temporary mask in for the duration of the wait. SIGKILL/SIGSTOP can never
/// be blocked, so their bits are silently dropped. Returns the saved mask.
fn install_user_sigmask(temp: u64) -> Option<u64> {
    let t = crate::tasks::current_thread()?;
    let mut g = t.lock();
    let saved = g.sigmask;
    g.sigmask = temp & !crate::tasks::SIG_KILLSTOP_MASK;
    Some(saved)
}

/// Linux `restore_saved_sigmask()`: put the caller's mask back on every exit
/// path, then let a signal released by the restore run -- the same rule as
/// rt_sigprocmask / epoll_pwait here.
fn restore_user_sigmask(saved: u64) {
    if let Some(t) = crate::tasks::current_thread() {
        t.lock().sigmask = saved;
    }
    crate::tasks::check_any_fatal();
}

/// sys_io_uring_enter(fd, to_submit, min_complete, flags, argp, argsz) -> submitted
///
/// Linux shape (io_uring/io_uring.c, v6.12): the 6th argument is `argsz`.
/// With IORING_ENTER_EXT_ARG, `argp` is a `struct io_uring_getevents_arg` and
/// `argsz` must be its size (24) when waiting. The payload is decoded on the
/// waiting path: `sigmask`/`sigmask_sz` is a temporary sigset (size 8,
/// examined only for a non-NULL sigmask, exactly like set_user_sigmask),
/// `min_wait_usec` floors the wait, and `ts` is a CLOCK_MONOTONIC timeout
/// (absolute with IORING_ENTER_ABS_TIMER, relative otherwise; 0 = none).
/// Without EXT_ARG, `argp` is a plain sigset_t and a non-NULL one is
/// size-checked (8) only when the call can wait (GETEVENTS). The temporary
/// mask is installed only around the park and the caller's mask is restored
/// on every exit path. See artifacts/abi-misc2/REPORT.md §4 and
/// artifacts/abi-uring-extarg/REPORT.md.
pub(super) fn sys_io_uring_enter(
    fd: u64,
    to_submit: u32,
    min_complete: u32,
    flags: u32,
    sig: u64,
    argsz: u64,
) -> u64 {
    // IORING_ENTER_ABS_TIMER (1 << 5) is part of the v6.12 accepted set even
    // though this file only names the flags it uses.
    const IORING_ENTER_ABS_TIMER: u32 = 1 << 5;
    const ACCEPTED_FLAGS: u32 = IORING_ENTER_GETEVENTS
        | IORING_ENTER_SQ_WAKEUP
        | IORING_ENTER_SQ_WAIT
        | IORING_ENTER_EXT_ARG
        | IORING_ENTER_REGISTERED_RING
        | IORING_ENTER_ABS_TIMER;
    // Linux -ETIME from io_cqring_wait: the timeout expired with an empty CQ.
    const ETIME_RET: u64 = (-62i64) as u64;
    if flags & !ACCEPTED_FLAGS != 0 {
        return EINVAL;
    }
    // Registered ring fds (IORING_REGISTER_RING_FDS) are not implemented, so
    // an fd passed with this flag is not a ring index. Refuse rather than
    // look the index up as an ordinary fd (which could name a different ring).
    if flags & IORING_ENTER_REGISTERED_RING != 0 {
        return EINVAL;
    }
    let ctx = match ring_from_fd(fd as usize) {
        Some(c) => c,
        None => return EBADF,
    };
    if ctx.released.load(core::sync::atomic::Ordering::Relaxed) {
        return EBADF;
    }
    if !ctx.inner.lock().rings_enabled {
        return EBADF;
    }
    // Wait arguments. Linux decodes these only on the GETEVENTS path
    // (io_get_ext_arg / set_user_sigmask live in the waiting branch), and
    // EXT_ARG without GETEVENTS never examines argsz:
    //  - EXT_ARG: argsz must be sizeof(struct io_uring_getevents_arg) = 24
    //    (EINVAL), then the struct is copied (EFAULT). `sigmask_sz` is the
    //    sigset size handed to set_user_sigmask (8 when a sigmask is given),
    //    `ts` is the timeout, `min_wait_usec` the minimum wait.
    //  - classic form: set_user_sigmask checks sigsetsize ==
    //    sizeof(sigset_t) = 8 (EINVAL) before copying the sigset (EFAULT).
    //    sig == NULL means argsz is never examined.
    let mut user_sigmask: Option<u64> = None;
    // Wait bounds still in ns: `ts` as (ns, absolute) and the min-wait floor.
    // TICKS deadlines are computed when the first park actually starts (see
    // the loop), because a relative ts measures from the start of the wait.
    let mut ts_wait: Option<(u64, bool)> = None;
    let mut min_wait_ns: Option<u64> = None;
    let mut wait_deadline: Option<u64> = None; // absolute TICKS (ms)
    if flags & IORING_ENTER_GETEVENTS != 0 {
        if flags & IORING_ENTER_EXT_ARG != 0 {
            if argsz != 24 {
                return EINVAL;
            }
            if !validate_user_read_range(sig, core::mem::size_of::<IoUringGeteventsArg>()) {
                return EFAULT;
            }
            // SAFETY: 24 readable user bytes validated; unaligned pointer.
            let arg = unsafe { core::ptr::read_unaligned(sig as *const IoUringGeteventsArg) };
            if arg.sigmask != 0 {
                if arg.sigmask_sz != 8 {
                    return EINVAL;
                }
                if !validate_user_read_range(arg.sigmask, 8) {
                    return EFAULT;
                }
                // SAFETY: 8 readable user bytes validated above.
                user_sigmask = Some(unsafe {
                    core::ptr::read_unaligned(arg.sigmask as *const u64)
                });
            }
            if arg.min_wait_usec != 0 {
                // Linux: min_time = min_wait_usec * NSEC_PER_USEC; converted
                // to TICKS when the wait starts.
                min_wait_ns = Some((arg.min_wait_usec as u64).saturating_mul(1_000));
            }
            if arg.ts != 0 {
                let ns = match read_wait_timespec_ns(arg.ts) {
                    Ok(n) => n,
                    Err(e) => return e,
                };
                // v6.12 io_cqring_wait: absolute CLOCK_MONOTONIC with
                // IORING_ENTER_ABS_TIMER, otherwise relative to now.
                ts_wait = Some((ns, flags & IORING_ENTER_ABS_TIMER != 0));
            }
        } else if sig != 0 {
            if argsz != 8 {
                return EINVAL;
            }
            if !validate_user_read_range(sig, 8) {
                return EFAULT;
            }
            // SAFETY: 8 readable user bytes validated above.
            user_sigmask = Some(unsafe { core::ptr::read_unaligned(sig as *const u64) });
        }
    }

    let mut submitted_total: u64 = 0;
    let mut saved_mask: Option<u64> = None;
    let ret = loop {
        if ctx.sqpoll {
            // The SQPOLL poller consumes the SQ ring; enter(source)
            // only wakes it and (with GETEVENTS) waits below.
            crate::tasks::wake_io_waiters(ctx.ring_id());
        } else {
            let (sq_ring_uaddr, cq_ring_uaddr, sqes_uaddr) = {
                let inner = ctx.inner.lock();
                (inner.sq_ring_uaddr, inner.cq_ring_uaddr, inner.sqes_uaddr)
            };
            if sq_ring_uaddr == 0 || cq_ring_uaddr == 0 || sqes_uaddr == 0 {
                break submitted_total;
            }
            match consume_sq(&ctx, sq_ring_uaddr, sqes_uaddr, to_submit) {
                Ok(n) => submitted_total += n as u64,
                Err(()) => {
                    break if submitted_total == 0 {
                        EFAULT
                    } else {
                        submitted_total
                    };
                }
            }
        }

        if flags & IORING_ENTER_GETEVENTS == 0 {
            break submitted_total;
        }
        // GETEVENTS: wait until min_complete CQEs are pending (or a
        // signal is pending -> EINTR semantics: -EINTR if nothing was
        // submitted this call, else the submitted count). min_complete is
        // clamped to the CQ size as in Linux; 0 keeps the historical
        // "wait for one" behaviour of this kernel.
        let need = if min_complete == 0 {
            1
        } else {
            min_complete.min(ctx.cq_entries)
        };
        // Park baseline BEFORE the pending check (lost-wakeup closure):
        // capturing it after the check let a post_cqe wake land in
        // between, get absorbed into the baseline, and the park-arm
        // seq recheck then passed with a CQE sitting in the ring --
        // the waiter slept forever (io_uring READV hang). With the
        // baseline captured first, any wake after this point bumps
        // the seq past it and the park recheck resumes us to re-test.
        if let Some(mut t) = crate::tasks::current_thread() {
            t.lock().pipe_seq_baseline = crate::tasks::IO_WAKE_SEQ.load(core::sync::atomic::Ordering::Relaxed);
            crate::tasks::set_current_thread(Some(t));
        }
        let pending_cq = cq_pending(&ctx);
        if pending_cq >= need {
            break submitted_total;
        }
        // Arm the timeout at the first real park, not at decode time: Linux
        // takes start_time inside io_cqring_wait, after submission, so a
        // relative ts measures from the start of the wait. The min-wait
        // hrtimer only switches to the ts timer once the floor elapsed, so a
        // timeout return is observed at max(ts, min_wait); events (or a
        // signal) end the wait earlier.
        if wait_deadline.is_none() && (ts_wait.is_some() || min_wait_ns.is_some()) {
            let now = now_ticks();
            let ts_deadline = ts_wait.map(|(ns, absolute)| {
                let abs_ns = if absolute {
                    ns
                } else {
                    (crate::time::monotonic_nanos(now as usize) as u64)
                        .saturating_add(ns)
                };
                wait_ticks_from_ns(abs_ns)
            });
            let min_deadline =
                min_wait_ns.map(|ns| now.saturating_add(wait_ticks_from_ns(ns)));
            wait_deadline = match (ts_deadline, min_deadline) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        }
        // Install the temporary mask once, right before the first real park
        // (Linux installs it inside io_cqring_wait, after its pending check).
        // It is restored after the loop on every exit path.
        if saved_mask.is_none() {
            if let Some(m) = user_sigmask {
                match install_user_sigmask(m) {
                    Some(saved) => saved_mask = Some(saved),
                    None => break ESRCH,
                }
            }
        }
        // Signal check (mirrors block_current_thread's pre-park check):
        // a pending unblocked signal aborts the wait. Reads the installed
        // temporary mask, like Linux's task_sigpending().
        let sig_pending = crate::tasks::current_thread().map(|t| {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            let g = t.lock();
            (g.pending | p.pending) & !g.sigmask != 0
        }).unwrap_or(false);
        if sig_pending {
            break if submitted_total == 0 { EINTR } else { submitted_total };
        }
        if let Some(dl) = wait_deadline {
            let now = now_ticks();
            if now >= dl {
                // Linux returns -ETIME only when the CQ is empty and nothing
                // was submitted; a non-empty CQ or a successful submission
                // masks it.
                break if submitted_total > 0 || cq_pending(&ctx) > 0 {
                    submitted_total
                } else {
                    ETIME_RET
                };
            }
            // IoWait has no deadline expiry, so a timed wait parks in a
            // bounded Sleep slice (clipped to the deadline) and re-checks.
            let wake = now.saturating_add(CQ_WAIT_SLICE_MS).min(dl);
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline: wake });
        } else {
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::IoWait { ring_id: ctx.ring_id() });
        }
        // Loop: re-submit any new SQEs, then re-check completions.
    };
    if let Some(saved) = saved_mask {
        restore_user_sigmask(saved);
    }
    ret
}

/// Read `len` bytes via a resolved OpenFile into the userspace buffer
/// `addr`. No process lock is held (fd resolution happened in
/// `resolve_open_file`).
fn do_read(open_arc: &Arc<SpinLock<OpenFile>>, addr: u64, len: u32) -> Result<usize, u64> {
    if addr == 0 || len == 0 {
        return Ok(0);
    }
    if !validate_user_write_range(addr, len as usize) {
        return Err(EFAULT);
    }
    let mut buf = vec![0u8; len as usize];
    // Sleeping-lock audit: route everything through read_file, whose
    // dispatch never holds the OpenFile guard across a parking read
    // (the old FsNode open.read() under the guard parked in blk io /
    // ext4 SleepMutex with the irqsave guard held).
    let n = OpenFile::read_file(open_arc, &mut buf)?;
    if n > 0 {
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), addr as *mut u8, n);
        }
    }
    Ok(n)
}

/// Write `len` bytes from the userspace buffer `addr` via a resolved
/// OpenFile. Copies to a kernel buffer first: workers may park mid-op
/// with the owner mm pinned, and the copy keeps the source stable.
fn do_write(open_arc: &Arc<SpinLock<OpenFile>>, addr: u64, len: u32) -> Result<usize, u64> {
    if addr == 0 || len == 0 {
        return Ok(0);
    }
    if !validate_user_read_range(addr, len as usize) {
        return Err(EFAULT);
    }
    let buf = unsafe { core::slice::from_raw_parts(addr as *const u8, len as usize) }.to_vec();
    // Sleeping-lock audit: write_file dispatches without holding the
    // OpenFile guard across parking writes (the old open.write() under
    // the guard parked on socket/pty/fs writes alike).
    let r = OpenFile::write_file(open_arc, &buf);
    r
}

/// Read `len` bytes via a resolved OpenFile at `offset` into `addr`.
fn do_read_at(
    open_arc: &Arc<SpinLock<OpenFile>>,
    addr: u64,
    len: u32,
    offset: u64,
) -> Result<usize, u64> {
    if addr == 0 || len == 0 {
        return Ok(0);
    }
    if !validate_user_write_range(addr, len as usize) {
        return Err(EFAULT);
    }
    let mut buf = vec![0u8; len as usize];
    // Clone the file node (if any) under a brief guard, then read
    // without holding the OpenFile lock: read_at for regular files,
    // read_file (real pipe/socket semantics) for everything else.
    // (Holding the guard across read_file would re-lock it.)
    let fs_node = {
        let open = open_arc.lock();
        match &open.vnode {
            crate::fs::vfs::VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        }
    };
    let n = match fs_node {
        Some(node) => node.read_at(offset as usize, &mut buf)?,
        None => OpenFile::read_file(open_arc, &mut buf)?,
    };
    if n > 0 {
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), addr as *mut u8, n);
        }
    }
    Ok(n)
}

/// Write `len` bytes from `addr` via a resolved OpenFile at `offset`.
fn do_write_at(
    open_arc: &Arc<SpinLock<OpenFile>>,
    addr: u64,
    len: u32,
    offset: u64,
) -> Result<usize, u64> {
    if addr == 0 || len == 0 {
        return Ok(0);
    }
    if !validate_user_read_range(addr, len as usize) {
        return Err(EFAULT);
    }
    let buf_owned = unsafe { core::slice::from_raw_parts(addr as *const u8, len as usize) }.to_vec();
    let buf: &[u8] = &buf_owned;
    // Sleeping-lock audit: mirror do_read_at -- brief guard to clone the
    // fs node, IO unlocked (write_at parks in blk io / ext4); non-FsNode
    // goes through write_file's unlocked cursor dispatch.
    let fs_node = {
        let open = open_arc.lock();
        match &open.vnode {
            crate::fs::vfs::VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        }
    };
    match fs_node {
        Some(node) => match node.write_at(offset as usize, buf) {
            Ok(n) => Ok(n),
            Err(e) => Err(e),
        },
        None => OpenFile::write_file(open_arc, buf),
    }
}

/// Look up the ring slot number from an io_uring fd.
fn fd_slot_from_fd(fd: usize) -> Option<u32> {
    let t = crate::tasks::current_thread()?;
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    let open = p.fd_table.get(fd).cloned().flatten()?;
    let vnode = open.lock().clone_vnode();
    drop(p);
    if let VNode::IoUring { slot } = vnode {
        Some(slot)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqe_size_is_64() {
        assert_eq!(SQE_SIZE, 64);
    }

    #[test]
    fn cqe_size_is_16() {
        assert_eq!(CQE_SIZE, 16);
    }

    #[test]
    fn params_layout_matches_linux() {
        // io_uring_params is 120 bytes on x86-64: 8 u32 + 3 u32 resv +
        // 2 * 40 bytes of ring offsets.
        assert_eq!(core::mem::size_of::<IoUringParams>(), 120);
        assert_eq!(core::mem::size_of::<IoSqringOffsets>(), 40);
        assert_eq!(core::mem::size_of::<IoCqringOffsets>(), 40);
    }

    #[test]
    fn getevents_arg_layout_matches_linux() {
        // struct io_uring_getevents_arg {u64 sigmask; u32 sigmask_sz;
        // u32 min_wait_usec; u64 ts} -- 24 bytes, and the offsets are the
        // ABI the enter decode reads.
        assert_eq!(core::mem::size_of::<IoUringGeteventsArg>(), 24);
        assert_eq!(core::mem::offset_of!(IoUringGeteventsArg, sigmask), 0);
        assert_eq!(core::mem::offset_of!(IoUringGeteventsArg, sigmask_sz), 8);
        assert_eq!(core::mem::offset_of!(IoUringGeteventsArg, min_wait_usec), 12);
        assert_eq!(core::mem::offset_of!(IoUringGeteventsArg, ts), 16);
    }
}
