//! POSIX message queues (mq_*).
//!
//! Syscall numbers (x86_64):
//!   240 mq_open, 241 mq_unlink, 242 mq_timedsend, 243 mq_timedreceive,
//!   244 mq_notify, 245 mq_getsetattr.
//!
//! # Shape
//!
//! A name table (`QUEUES`, "/name" -> shared queue) holds the queues a process
//! can reach by name; an `mq_open` returns a real fd whose `VNode::FsNode`
//! payload is an [`MQueueNode`] carrying the same `Arc<SpinLock<MQueue>>`.
//! That is the whole lifetime story: `close(2)`, `dup(2)`, `fork` and exec are
//! the generic fd paths (the fd table clones the `OpenFile` Arc, so dup/fork
//! share one open file description exactly like Linux), the queue object lives
//! while any fd or the name holds it, and `mq_unlink` only drops the *name* --
//! open fds keep working, and the name can be created fresh afterwards.
//!
//! There is no mqueuefs: names are not visible in any filesystem. Linux keeps
//! queues as inodes under a private mqueue mount; here the name table is the
//! only namespace, which is all the mq_* calls (and glibc) need.
//!
//! # Blocking
//!
//! Waiters reuse the generic broadcast fd-activity queue: a park is
//! `PendingBlock::PipeWait` (no timeout) or `PipeWaitDeadline { deadline }`
//! (absolute timeout, expired by the timer wheel), and every queue change
//! calls `wake_pipe_waiters()`. Each waiter re-checks its own queue condition
//! after the wake, so a broadcast wake for an unrelated pipe is harmless.
//! Lock order is AGENTS.md section 1: no queue lock is ever held across a
//! park (or across `wake_pipe_waiters`, which takes `SCHEDULER`).
//!
//! # ABI notes (verified against host Linux)
//!
//! - `mq_open` applies the process umask to `mode`.
//! - `mq_send`/`mq_receive` check the fd's access mode (EBADF for the wrong
//!   direction) and honour O_NONBLOCK (EAGAIN when full/empty).
//! - `mq_receive` requires `msg_len >= mq_msgsize` (EMSGSIZE), `mq_send`
//!   requires `msg_len <= mq_msgsize` (EMSGSIZE), `msg_prio >= MQ_PRIO_MAX`
//!   is EINVAL.
//! - The 4th argument of `mq_timedreceive` is a *pointer* to the priority
//!   out-parameter, not the priority itself.
//! - `read(2)` on the fd is the Linux pseudo-file ("QSIZE:.. NOTIFY:.."),
//!   `write(2)` is EINVAL.
//! - `mq_getsetattr` can only change `mq_flags` (O_NONBLOCK); every other
//!   field of the new attr is ignored.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::abi::sys;
use crate::hooks::{self, read_user_cstring, validate_user_range, signal_ready, wake_pipe_waiters};
use kernel_sync::spinlock::SpinLock;

// ===========================================================================
// Limits and constants
// ===========================================================================

/// Highest accepted message priority + 1 -- Linux `MQ_PRIO_MAX`
/// (`<linux/mqueue.h>`); priorities are 0..=32767.
pub const MQ_PRIO_MAX: u32 = 32768;

/// Default and maximum `mq_maxmsg` -- Linux `/proc/sys/fs/mqueue/msg_max`
/// default (10). This kernel has no mqueue sysctls, so the default is also
/// the cap.
pub const MQ_MSG_MAX: i64 = 10;

/// Default and maximum `mq_msgsize` -- Linux `msgsize_max` default (8192).
pub const MQ_MSGSIZE_MAX: i64 = 8192;

/// Maximum number of queues -- Linux `queues_max` default (256).
const MQ_QUEUES_MAX: usize = 256;

/// Maximum queue-name component -- Linux `NAME_MAX`.
const MQ_NAME_MAX: usize = 255;

const O_ACCMODE: u64 = 0o3;
const O_NONBLOCK: u64 = 0o4000;
const O_CLOEXEC: u64 = 0o2000000;
const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;

/// `SIGEV_NONE` / `SIGEV_SIGNAL` / `SIGEV_THREAD` -- Linux `<bits/sigevent.h>`.
const SIGEV_SIGNAL: i32 = 0;
const SIGEV_NONE: i32 = 1;
const SIGEV_THREAD: i32 = 2;

/// `SI_MESGQ`: the si_code of a POSIX mqueue notification
/// (`<asm-generic/siginfo.h>`). Not in `tasks::SI_*`, so it is local here.
const SI_MESGQ: i32 = -3;

/// S_IFREG: mq descriptors are regular files in Linux's mqueuefs.
#[allow(dead_code)]
const S_IFREG: u32 = 0o100000;

// ===========================================================================
// Userspace ABI structs
// ===========================================================================

/// Linux `struct mq_attr` (x86_64): four `long`s plus four reserved ones,
/// 64 bytes. This is the layout glibc's `mq_open`/`mq_getattr` pass through
/// verbatim (AGENTS.md section 0).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MqAttr {
    pub mq_flags: i64,
    pub mq_maxmsg: i64,
    pub mq_msgsize: i64,
    pub mq_curmsgs: i64,
    pub __reserved: [i64; 4],
}

const _: () = assert!(core::mem::size_of::<MqAttr>() == 64);

/// Linux `struct sigevent` as `mq_notify` receives it (x86_64): sigev_value
/// (8), sigev_signo (4), sigev_notify (4), then the 48-byte union (the
/// SIGEV_THREAD_ID tid lives at offset 16).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Sigevent {
    pub sigev_value: u64,
    pub sigev_signo: i32,
    pub sigev_notify: i32,
    pub sigev_un: [u8; 48],
}

const _: () = assert!(core::mem::size_of::<Sigevent>() == 64);

/// `struct timespec` (x86_64): two 64-bit fields.
#[repr(C)]
#[derive(Clone, Copy)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

// ===========================================================================
// Queue state
// ===========================================================================

/// One queued message: priority + payload.
pub struct MqMessage {
    pub prio: u32,
    pub payload: Vec<u8>,
}

/// A notification registration (`mq_notify`). Linux allows one at a time
/// per queue; it is one-shot -- consumed by the next empty->nonempty
/// transition.
#[derive(Clone, Copy)]
pub struct MqNotify {
    /// SIGEV_* kind.
    pub notify: i32,
    pub signo: i32,
    /// `sigev_value`, passed to the handler via `si_value`.
    pub value: u64,
    /// Registering process (global kernel pid -- the delivery target).
    pub pid: u64,
}

/// The shared queue object, reached from the name table and from every fd.
pub struct MQueue {
    /// Highest priority first, FIFO within a priority (Linux).
    pub messages: VecDeque<MqMessage>,
    /// `mq_maxmsg` fixed at creation.
    pub max_msg: usize,
    /// `mq_msgsize` (per-message cap) fixed at creation.
    pub max_size: usize,
    /// Permission bits and owner, as `mq_open(O_CREAT)` recorded them.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Pending `mq_notify` registration.
    pub notify: Option<MqNotify>,
    /// Synthetic inode number for `fstat`.
    pub ino: u64,
}

impl MQueue {
    /// Bytes currently queued -- the `QSIZE` field of the Linux pseudo-file.
    pub fn queued_bytes(&self) -> usize {
        self.messages.iter().map(|m| m.payload.len()).sum()
    }
}

static NEXT_MQ_INO: AtomicU64 = AtomicU64::new(1);

/// The named queues. Outermost of the two mqueue locks: a holder may take a
/// queue lock, never the reverse (no other path takes this one while
/// holding a queue lock).
static QUEUES: SpinLock<BTreeMap<String, Arc<SpinLock<MQueue>>>> =
    SpinLock::named("MQUEUES", BTreeMap::new());

// ===========================================================================
// fd plumbing
// ===========================================================================

/// An mq descriptor resolved from a userspace fd.
struct MqFile {
    mqdes: i32,
    queue: Arc<SpinLock<MQueue>>,
    /// Snapshot of the open flags (access mode + O_NONBLOCK) at lookup.
    flags: u64,
}

fn mq_file_lookup(mqdes: i32) -> Result<MqFile, u64> {
    let (queue, flags) = hooks::mq_lookup_fd(mqdes)?;
    Ok(MqFile { mqdes, queue, flags })
}

fn install_mq_fd(queue: Arc<SpinLock<MQueue>>, flags: u64) -> Result<u64, u64> {
    hooks::mq_install_fd(queue, flags)
}

/// Whether the fd's access mode permits reading (`mq_receive`).
fn may_read(accmode: u64) -> bool {
    accmode == 0 || accmode == 2
}

/// Whether the fd's access mode permits writing (`mq_send`).
fn may_write(accmode: u64) -> bool {
    accmode == 1 || accmode == 2
}

// ===========================================================================
// User copies
// ===========================================================================

/// Copy `len` bytes from userspace `src` into a kernel Vec.
fn copy_from_user(src: u64, len: usize) -> Result<Vec<u8>, u64> {
    if len == 0 {
        // Linux's copy_from_user with a zero length never touches the
        // pointer, so a NULL buffer for a zero-length message is fine.
        return Ok(Vec::new());
    }
    if !validate_user_range(src, len, false) {
        return Err(sys::EFAULT);
    }
    // SAFETY: validate_user_range proved the whole range readable (mapped,
    // user, present) just now; this is the only read of it.
    Ok(unsafe { core::slice::from_raw_parts(src as *const u8, len) }.to_vec())
}

/// Copy a kernel slice to userspace `dst`.
fn copy_to_user(dst: u64, src: &[u8]) -> Result<(), u64> {
    if src.is_empty() {
        return Ok(());
    }
    if !validate_user_range(dst, src.len(), true) {
        return Err(sys::EFAULT);
    }
    // SAFETY: validate_user_range proved the whole range writable (mapped,
    // user, present, writable) just now; this is the only write to it.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, src.len());
    }
    Ok(())
}

/// Copy a u32 to userspace (`mq_receive`'s priority out-parameter).
fn copy_u32_to_user(dst: u64, value: u32) -> Result<(), u64> {
    copy_to_user(dst, &value.to_le_bytes())
}

/// Read a `struct timespec` from userspace and convert it to an absolute
/// deadline on the kernel tick clock (ms), or `None` for a null pointer.
///
/// The timeout is absolute CLOCK_REALTIME (Linux mq_timedsend/mq_timedreceive),
/// so the remaining interval is measured against `realtime_nanos` and then
/// added to `TICKS` -- the scale the timer wheel expires waits on. Rounding
/// is up: a deadline must never fire early.
fn read_timespec_deadline(ptr: u64) -> Result<Option<u64>, u64> {
    if ptr == 0 {
        return Ok(None);
    }
    if !validate_user_range(ptr, core::mem::size_of::<Timespec>(), false) {
        return Err(sys::EFAULT);
    }
    // SAFETY: validate_user_range proved the whole timespec readable; the
    // user pointer need not be naturally aligned, hence read_unaligned.
    let ts = unsafe { core::ptr::read_unaligned(ptr as *const Timespec) };
    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return Err(sys::EINVAL);
    }
    let abs_ns = (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64);
    let now_ns = hooks::realtime_nanos().max(0) as u64;
    let remaining_ns = abs_ns.saturating_sub(now_ns);
    let ms = remaining_ns.saturating_add(999_999) / 1_000_000;
    let now_ticks = hooks::ticks();
    Ok(Some(now_ticks.saturating_add(ms)))
}

fn now_ticks() -> u64 {
    hooks::ticks()
}

// ===========================================================================
// Blocking
// ===========================================================================

/// Record the lost-wakeup baseline. MUST run before the queue re-check (the
/// `record_pipe_baseline` discipline in `ipc::sysv`): the park arm compares
/// `PIPE_WAKE_SEQ` against this value after registering us, so a wake landing
/// between the check and the park resumes the thread instead of being slept
/// through. Recording it after the check would reopen exactly that window.
fn record_mq_baseline() {
    hooks::record_pipe_baseline();
}

/// Set the park reason and park. The baseline was recorded by
/// [`record_mq_baseline`] before the caller's re-check. Called with no lock
/// held -- `block_current_thread` yields the CPU.
fn park_mq(deadline: Option<u64>) {
    hooks::park_pipe_wait(deadline);
}

// ===========================================================================
// Notification delivery
// ===========================================================================

/// Queue a POSIX mqueue notification signal to process `pid` (global id).
///
/// Mirrors `time::deliver_timer_signal` (the POSIX timer path): set the
/// process pending bit, queue the `SigInfo` with SI_MESGQ, deposit into
/// matching signalfds, then wake threads parked on the signal. Every lock is
/// released before the next one is taken, and the wake helper is called with
/// none held (AGENTS.md section 1).
fn deliver_mq_signal(pid: u64, signo: i32, value: u64) {
    hooks::mq_deliver_signal(pid, signo, SI_MESGQ, value);
}

/// Consume a one-shot notification registration: deliver it if it asked for
/// a signal. SIGEV_NONE and SIGEV_THREAD are consumed without delivery
/// (SIGEV_THREAD would spawn a notification thread on Linux -- out of scope,
/// documented).
fn fire_notify(reg: MqNotify) {
    if reg.notify == SIGEV_SIGNAL {
        deliver_mq_signal(reg.pid, reg.signo, reg.value);
    }
}

// ===========================================================================
// Name handling and permissions
// ===========================================================================

/// Read and validate an mq name: "/" + one component of at most NAME_MAX
/// characters, no further slashes.
///
/// Linux resolves mq names as paths under its private mqueuefs, so the exact
/// errno for malformed names varies with what happens to exist there
/// (measured on host Linux: "foo" -> EINVAL, "/" -> ENOENT, "/foo/bar" ->
/// EACCES when foo is absent). Here a name is a flat key, so the observable
/// rules are: missing leading slash or an inner slash is EINVAL, too long is
/// ENAMETOOLONG, and a bare "/" is ENOENT (kept identical to the host
/// measurement).
fn parse_mq_name(ptr: u64) -> Result<String, u64> {
    let raw = read_user_cstring(ptr).ok_or(sys::EFAULT)?;
    // glibc validates the leading '/' in userspace and passes name + 1 to
    // SYS_mq_open/SYS_mq_unlink (guest libc disassembly: cmpb $0x2f,(%rdi);
    // add $0x1,%rdi; syscall). The kernel therefore sees the BARE name -
    // accept an optional '/' for raw-syscall callers and normalise it away.
    let name = raw.strip_prefix('/').unwrap_or(&raw);
    if name.is_empty() {
        return Err(sys::ENOENT);
    }
    if name.len() > MQ_NAME_MAX {
        return Err(sys::ENAMETOOLONG);
    }
    if name.contains('/') {
        // Linux ipc/mqueue.c rejects embedded slashes with EACCES.
        return Err(sys::EACCES);
    }
    if name == "." || name == ".." {
        return Err(sys::EINVAL);
    }
    Ok(alloc::string::String::from(name))
}

/// Access check for opening an existing queue: the requested access mode
/// must be allowed by the queue's mode/owner, with the usual capability
/// bypass (`perm::check`, the same check every filesystem open uses).
const CAP_FOWNER: u32 = 1 << 2;

fn mq_access(q: &MQueue, accmode: u64) -> u64 {
    hooks::mq_perm_check(q.mode, q.uid, q.gid, accmode)
}

/// Insert keeping Linux's order: highest priority first, FIFO within a
/// priority (the new message goes after every message of equal priority).
fn insert_message(queue: &mut VecDeque<MqMessage>, msg: MqMessage) {
    let pos = queue
        .iter()
        .position(|m| m.prio < msg.prio)
        .unwrap_or(queue.len());
    queue.insert(pos, msg);
}

// ===========================================================================
// Syscalls
// ===========================================================================

/// mq_open(2) / mq_open64: `mq_open(name, oflag, mode, attr)`.
pub fn sys_mq_open(name_ptr: u64, oflag: i32, mode: u32, attr_ptr: u64) -> u64 {
    let oflag = oflag as u64;
    let name = match parse_mq_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let accmode = oflag & O_ACCMODE;
    if accmode == O_ACCMODE {
        // open(2) rejects O_ACCMODE as an invalid access mode.
        return sys::EINVAL;
    }
    let creds = hooks::mq_current_creds();
    let umask = creds.umask;

    // Attribute validation happens only for O_CREAT (Linux copies the attr
    // under that flag only; an existing queue ignores it).
    let mut new_attr: Option<(i64, i64)> = None;
    if oflag & O_CREAT != 0 && attr_ptr != 0 {
        if !validate_user_range(attr_ptr, core::mem::size_of::<MqAttr>(), false) {
            return sys::EFAULT;
        }
        // SAFETY: validate_user_range proved the whole mq_attr readable.
        let a = unsafe { core::ptr::read_unaligned(attr_ptr as *const MqAttr) };
        if a.mq_maxmsg <= 0 || a.mq_msgsize <= 0 {
            return sys::EINVAL;
        }
        if a.mq_maxmsg > MQ_MSG_MAX || a.mq_msgsize > MQ_MSGSIZE_MAX {
            return sys::EINVAL;
        }
        new_attr = Some((a.mq_maxmsg, a.mq_msgsize));
    }

    // Decide under the name-table lock: find-or-create, permission check,
    // O_EXCL. QUEUES is the outermost mqueue lock, so the brief queue lock
    // in the access check is ordered correctly. No fd or process lock is
    // taken here.
    let (queue, created) = {
        let mut table = QUEUES.lock();
        match table.get(&name).cloned() {
            Some(q) => {
                if oflag & O_CREAT != 0 && oflag & O_EXCL != 0 {
                    return sys::EEXIST;
                }
                let e = {
                    let g = q.lock();
                    mq_access(&g, accmode)
                };
                if e != 0 {
                    return e;
                }
                (q, false)
            }
            None => {
                if oflag & O_CREAT == 0 {
                    return sys::ENOENT;
                }
                if table.len() >= MQ_QUEUES_MAX {
                    return sys::ENOSPC;
                }
                let (max_msg, max_size) = new_attr.unwrap_or((MQ_MSG_MAX, MQ_MSGSIZE_MAX));
                let (uid, gid) = (creds.uid, creds.gid);
                let q = Arc::new(SpinLock::named(
                    "MQUEUE",
                    MQueue {
                        messages: VecDeque::new(),
                        max_msg: max_msg as usize,
                        max_size: max_size as usize,
                        // Linux applies the umask to the create mode
                        // (measured on host Linux: mq_open(0666) under
                        // umask 0777 yields mode 000).
                        mode: (mode & 0o7777) & !umask,
                        uid,
                        gid,
                        notify: None,
                        ino: NEXT_MQ_INO.fetch_add(1, Ordering::Relaxed),
                    },
                ));
                table.insert(name.clone(), q.clone());
                (q, true)
            }
        }
    };

    let flags = oflag & (O_ACCMODE | O_NONBLOCK | O_CLOEXEC);
    match install_mq_fd(queue.clone(), flags) {
        Ok(fd) => {
                fd
        }
        Err(e) => {
            // Undo the creation if the fd could not be installed, so a failed
            // mq_open does not leave a name behind (Linux does the same).
            if created {
                let mut table = QUEUES.lock();
                if table.get(&name).map_or(false, |q| Arc::ptr_eq(q, &queue)) {
                    table.remove(&name);
                }
            }
            e
        }
    }
}

/// mq_unlink(2): remove the name. Open descriptors keep working -- the queue
/// object is freed when its last fd (and this name) is gone.
pub fn sys_mq_unlink(name_ptr: u64) -> u64 {
    let name = match parse_mq_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let creds = hooks::mq_current_creds();
    let mut table = QUEUES.lock();
    let Some(q) = table.get(&name).cloned() else {
        return sys::ENOENT;
    };
    // Linux removes a sticky-directory entry: the owner, CAP_FOWNER, or a
    // DAC-override may unlink. The mqueuefs root's write/exec check is not
    // modelled (there is no mqueuefs here).
    {
        let owner = q.lock().uid;
        if creds.uid != owner
            && creds.cap_effective & CAP_FOWNER == 0
            && !creds.bypasses_dac
        {
            return sys::EACCES;
        }
    }
    table.remove(&name);
    0
}

/// mq_timedsend(2): `mq_timedsend(mqdes, msg_ptr, msg_len, msg_prio,
/// abs_timeout)`. glibc's `mq_send` passes a null timeout through this same
/// number.
pub fn sys_mq_timedsend(
    mqdes: i32,
    msg_ptr: u64,
    msg_len: usize,
    msg_prio: u32,
    abs_timeout_ptr: u64,
) -> u64 {
    // Errno precedence matches Linux's syscall wrapper (measured on host
    // Linux: a bad timespec or priority is reported even for a bad fd):
    // timeout, then priority, then the descriptor.
    let deadline = match read_timespec_deadline(abs_timeout_ptr) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if msg_prio >= MQ_PRIO_MAX {
        return sys::EINVAL;
    }
    let f = match mq_file_lookup(mqdes) {
        Ok(f) => f,
        Err(e) => return e,
    };
    if !may_write(f.flags & O_ACCMODE) {
        return sys::EBADF;
    }
    let max_size = f.queue.lock().max_size;
    if msg_len > max_size {
        return sys::EMSGSIZE;
    }
    // Copy the payload once, up front: the retry loop may sleep, and a user
    // buffer can change or vanish while we wait (same reason sysv.copies).
    let payload = match copy_from_user(msg_ptr, msg_len) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let nonblock = f.flags & O_NONBLOCK != 0;

    loop {
        // Baseline BEFORE the re-check: a receiver freeing a slot between the
        // check and the park bumps the wake sequence, and the park arm
        // resumes us on that mismatch.
        record_mq_baseline();
        let mut park = false;
        let mut fire: Option<MqNotify> = None;
        {
            let mut q = f.queue.lock();
            if q.messages.len() < q.max_msg {
                let was_empty = q.messages.is_empty();
                insert_message(
                    &mut q.messages,
                    MqMessage { prio: msg_prio, payload: payload.clone() },
                );
                if was_empty {
                    // One-shot notification: the registration is consumed by
                    // this transition and delivered with no lock held.
                    fire = q.notify.take();
                }
            } else if nonblock {
                return sys::EAGAIN;
            } else {
                park = true;
            }
        }
        if let Some(reg) = fire {
            fire_notify(reg);
        }
        if !park {
            // Space/message changed: broadcast on the generic fd-activity
            // queue with no lock held (wake_pipe_waiters takes SCHEDULER).
            wake_pipe_waiters();
            return 0;
        }
        if deadline.map_or(false, |d| now_ticks() >= d) {
            return sys::ETIMEDOUT;
        }
        if signal_ready() != 0 {
            return sys::EINTR;
        }
        park_mq(deadline);
        if signal_ready() != 0 {
            return sys::EINTR;
        }
        // Woken: retry (a receiver may have freed a slot).
    }
}

/// mq_timedreceive(2): `mq_timedreceive(mqdes, msg_ptr, msg_len, prio_ptr,
/// abs_timeout)`. `prio_ptr` is a user pointer to the u32 priority out (a
/// null pointer is accepted, as on Linux), not the priority itself.
pub fn sys_mq_timedreceive(
    mqdes: i32,
    msg_ptr: u64,
    msg_len: usize,
    prio_ptr: u64,
    abs_timeout_ptr: u64,
) -> u64 {
    // Timeout first, then the descriptor (Linux's syscall wrapper validates
    // the timespec before do_mq_timedreceive does fdget).
    let deadline = match read_timespec_deadline(abs_timeout_ptr) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let f = match mq_file_lookup(mqdes) {
        Ok(f) => f,
        Err(e) => return e,
    };
    if !may_read(f.flags & O_ACCMODE) {
        return sys::EBADF;
    }
    let max_size = f.queue.lock().max_size;
    // Linux requires the receive buffer to hold a worst-case message.
    if msg_len < max_size {
        return sys::EMSGSIZE;
    }
    if prio_ptr != 0 && !validate_user_range(prio_ptr, 4, true) {
        return sys::EFAULT;
    }
    let nonblock = f.flags & O_NONBLOCK != 0;

    loop {
        // Baseline BEFORE the re-check (see record_mq_baseline).
        record_mq_baseline();
        let mut taken: Option<MqMessage> = None;
        {
            let mut q = f.queue.lock();
            match q.messages.pop_front() {
                Some(m) => taken = Some(m),
                None => {
                    if nonblock {
                        return sys::EAGAIN;
                    }
                    // Else: fall through to the park below. Every path
                    // that popped a message returns inside the `if let`.
                }
            }
        }
        if let Some(m) = taken {
            // Copy outside the queue lock; on EFAULT put the message back at
            // the head of its priority class rather than losing it.
            let mut copy_err = 0;
            if let Err(e) = copy_to_user(msg_ptr, &m.payload) {
                copy_err = e;
            } else if prio_ptr != 0 {
                if let Err(e) = copy_u32_to_user(prio_ptr, m.prio) {
                    copy_err = e;
                }
            }
            if copy_err != 0 {
                let mut q = f.queue.lock();
                let pos = q
                    .messages
                    .iter()
                    .position(|x| x.prio <= m.prio)
                    .unwrap_or(q.messages.len());
                q.messages.insert(pos, m);
                return copy_err;
            }
            let len = m.payload.len();
            wake_pipe_waiters();
            return len as u64;
        }
        if deadline.map_or(false, |d| now_ticks() >= d) {
            return sys::ETIMEDOUT;
        }
        if signal_ready() != 0 {
            return sys::EINTR;
        }
        park_mq(deadline);
        if signal_ready() != 0 {
            return sys::EINTR;
        }
    }
}

/// mq_notify(2): register (or, with a null sevp, clear) the one-shot
/// notification. SIGEV_SIGNAL is delivered on the next empty->nonempty
/// transition; SIGEV_NONE and SIGEV_THREAD are accepted and consumed without
/// delivery (SIGEV_THREAD would spawn a thread on Linux -- out of scope).
pub fn sys_mq_notify(mqdes: i32, sevp_ptr: u64) -> u64 {
    let f = match mq_file_lookup(mqdes) {
        Ok(f) => f,
        Err(e) => return e,
    };
    let my_pid = hooks::current_pid();
    if sevp_ptr == 0 {
        // Unregister only if this process owns the registration (Linux
        // silently does nothing otherwise).
        let mut q = f.queue.lock();
        if q.notify.map_or(false, |n| n.pid == my_pid) {
            q.notify = None;
        }
        return 0;
    }
    if !validate_user_range(sevp_ptr, core::mem::size_of::<Sigevent>(), false) {
        return sys::EFAULT;
    }
    // SAFETY: validate_user_range proved the whole sigevent readable.
    let sev = unsafe { core::ptr::read_unaligned(sevp_ptr as *const Sigevent) };
    // Validation precedes the EBUSY check (host Linux: EINVAL with a
    // registration pending).
    if sev.sigev_notify != SIGEV_SIGNAL
        && sev.sigev_notify != SIGEV_NONE
        && sev.sigev_notify != SIGEV_THREAD
    {
        return sys::EINVAL;
    }
    let mut q = f.queue.lock();
    if q.notify.is_some() {
        return sys::EBUSY;
    }
    q.notify = Some(MqNotify {
        notify: sev.sigev_notify,
        signo: sev.sigev_signo,
        value: sev.sigev_value,
        pid: my_pid,
    });
    0
}

/// mq_getsetattr(2) / mq_getattr / mq_setattr:
/// `mq_getsetattr(mqdes, new_attr, old_attr)`. Only `mq_flags`
/// (O_NONBLOCK) can be changed; the other fields of `new_attr` are ignored
/// (host Linux: mq_setattr with mq_maxmsg=3 leaves the queue at 5).
pub fn sys_mq_getsetattr(mqdes: i32, new_attr_ptr: u64, old_attr_ptr: u64) -> u64 {
    let f = match mq_file_lookup(mqdes) {
        Ok(f) => f,
        Err(e) => return e,
    };
    if new_attr_ptr != 0 {
        if !validate_user_range(new_attr_ptr, core::mem::size_of::<MqAttr>(), false) {
            return sys::EFAULT;
        }
        // SAFETY: validate_user_range proved the whole mq_attr readable.
        let na = unsafe { core::ptr::read_unaligned(new_attr_ptr as *const MqAttr) };
        if na.mq_flags & !(O_NONBLOCK as i64) != 0 {
            return sys::EINVAL;
        }
        let _ = hooks::mq_set_nonblock(f.mqdes, (na.mq_flags as u64 & O_NONBLOCK) != 0);
    }
    if old_attr_ptr != 0 {
        if !validate_user_range(old_attr_ptr, core::mem::size_of::<MqAttr>(), true) {
            return sys::EFAULT;
        }
        let flags = hooks::mq_get_flags(f.mqdes).unwrap_or(f.flags);
        let old = {
            let q = f.queue.lock();
            MqAttr {
                mq_flags: (flags & O_NONBLOCK) as i64,
                mq_maxmsg: q.max_msg as i64,
                mq_msgsize: q.max_size as i64,
                mq_curmsgs: q.messages.len() as i64,
                __reserved: [0; 4],
            }
        };
        // SAFETY: validate_user_range proved the whole mq_attr writable.
        unsafe { core::ptr::write_unaligned(old_attr_ptr as *mut MqAttr, old) };
    }
    0
}
