//! cBPF seccomp filter interpreter.
//!
//! Validates and executes seccomp BPF programs (sock_fprog) against a syscall
//! number. Honest fail-closed semantics: unknown actions kill the process.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};

use crate::sync::spinlock::SpinLock;

// ────────────────────────────────────────────────────────────────────────────
// cBPF instruction constants (from <linux/filter.h>)
// ────────────────────────────────────────────────────────────────────────────

// Instruction classes
const BPF_LD: u16 = 0x00;
const BPF_LDX: u16 = 0x01;
const BPF_ST: u16 = 0x02;
const BPF_STX: u16 = 0x03;
const BPF_ALU: u16 = 0x04;
const BPF_JMP: u16 = 0x05;
const BPF_MISC: u16 = 0x07;

// ld/lld size modifiers
const BPF_W: u16 = 0x00;
const BPF_H: u16 = 0x08;
const BPF_B: u16 = 0x10;

// ld/lld addressing modes
const BPF_IMM: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
#[allow(dead_code)]
const BPF_IND: u16 = 0x40;
const BPF_MEM: u16 = 0x60;
#[allow(dead_code)]
const BPF_LEN: u16 = 0x80;
#[allow(dead_code)]
const BPF_MSH: u16 = 0xa0;

// alu ops
const BPF_ADD: u16 = 0x00;
const BPF_SUB: u16 = 0x10;
const BPF_MUL: u16 = 0x20;
const BPF_DIV: u16 = 0x30;
const BPF_OR: u16 = 0x40;
const BPF_AND: u16 = 0x50;
const BPF_XOR: u16 = 0x60;
const BPF_LSH: u16 = 0x70;
const BPF_RSH: u16 = 0x80;
const BPF_NEG: u16 = 0x90;

// Jump ops
const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_JGT: u16 = 0x20;
const BPF_JGE: u16 = 0x30;
const BPF_JSET: u16 = 0x40;

// ret ops
const BPF_X: u16 = 0x08;

// misc ops
const BPF_TAX: u16 = 0x00;
const BPF_TXA: u16 = 0x80;

// Source class mask
pub(crate) const BPF_CLASS_MASK: u16 = 0x07;
pub(crate) const BPF_RET: u16 = 0x06;
pub(crate) const BPF_K: u16 = 0x00;

// ────────────────────────────────────────────────────────────────────────────
// seccomp return values
// ────────────────────────────────────────────────────────────────────────────

pub(crate) const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub(crate) const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
pub(crate) const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub(crate) const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub(crate) const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
/// Pass to a ptrace tracer (not implemented — no `PTRACE_EVENT_SECCOMP`
/// reporting). Intentionally omitted from `SeccompAction::from_ret` (fails
/// closed to `KillProcess`) and from `SECCOMP_GET_ACTION_AVAIL` (`-EOPNOTSUPP`).
#[allow(dead_code)]
pub(crate) const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;
/// Allow the syscall after logging (treated as `Allow` until a log sink exists).
pub(crate) const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

// Linux UAPI (<linux/seccomp.h>) pins for TRACE vs LOG.
const _: () = assert!(SECCOMP_RET_TRACE == 0x7ff0_0000);
const _: () = assert!(SECCOMP_RET_LOG == 0x7ffc_0000);

// seccomp() ops and flags (linux/seccomp.h)
pub(crate) const SECCOMP_GET_ACTION_AVAIL: i32 = 2;
pub(crate) const SECCOMP_GET_NOTIF_SIZES: i32 = 3;
pub(crate) const SECCOMP_FILTER_FLAG_TSYNC: u32 = 0x1;
/// Log all non-ALLOW actions (accepted by `SECCOMP_SET_MODE_FILTER`;
/// no kernel audit/seccomp log sink is plumbed yet).
pub(crate) const SECCOMP_FILTER_FLAG_LOG: u32 = 0x2;
/// Disable Speculative Store Bypass mitigation for this filter (accepted by
/// `SECCOMP_SET_MODE_FILTER` as a no-op; no SSB control).
pub(crate) const SECCOMP_FILTER_FLAG_SPEC_ALLOW: u32 = 0x4;
pub(crate) const SECCOMP_FILTER_FLAG_NEW_LISTENER: u32 = 0x8;

// Note on `SECCOMP_GET_ACTION_AVAIL` (`misc.rs`):
// - Supported actions: `KILL_PROCESS`, `KILL_THREAD`, `TRAP`, `ERRNO`,
//   `USER_NOTIF`, `LOG` (treated as `Allow` — no log sink yet), `ALLOW`.
// - `SECCOMP_RET_TRACE` (`0x7ff0_0000`) is not implemented (no ptrace
//   `PTRACE_EVENT_SECCOMP` stop reporting); `SECCOMP_GET_ACTION_AVAIL`
//   returns `-EOPNOTSUPP` for it and `from_ret` fails closed to `KillProcess`.

/// SECCOMP_IOCTL_NOTIF_* — _IOWR('!', nr, size), Linux UAPI sizes:
/// RECV  = _IOWR('!',0,struct seccomp_notif)      size 80
/// SEND  = _IOWR('!',1,struct seccomp_notif_resp) size 24
/// ID_VALID = _IOWR('!',2,__u64)                  size 8
#[allow(dead_code)]
pub(crate) const SECCOMP_IOCTL_NOTIF_RECV: u64 = 0xC050_2100;
#[allow(dead_code)]
pub(crate) const SECCOMP_IOCTL_NOTIF_SEND: u64 = 0xC018_2101;
#[allow(dead_code)]
pub(crate) const SECCOMP_IOCTL_NOTIF_ID_VALID: u64 = 0xC008_2102;

/// `struct seccomp_data` (64 bytes), Linux UAPI layout.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompDataUapi {
    pub nr: u32,
    pub arch: u32,
    pub ip: u64,
    pub args: [u64; 6],
}

/// `struct seccomp_notif` (80 bytes) as exchanged with userspace
/// (uapi/linux/seccomp.h): id, pid, flags, then the seccomp_data. There is
/// no `tid` field in Linux - the supervisor's pid is the thread id.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompNotifUapi {
    pub id: u64,
    pub pid: u32,
    pub flags: u32,
    pub data: SeccompDataUapi,
}

/// `struct seccomp_notif_resp` (24 bytes): id, val (s64), error (s32),
/// flags. `val` is 64-bit: a supervisor may inject a pointer or 64-bit count.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SeccompNotifRespUapi {
    pub id: u64,
    pub val: i64,
    pub error: i32,
    pub flags: u32,
}

const _: () = assert!(core::mem::size_of::<SeccompDataUapi>() == 64);
const _: () = assert!(core::mem::size_of::<SeccompNotifUapi>() == 80);
const _: () = assert!(core::mem::size_of::<SeccompNotifRespUapi>() == 24);

pub(crate) const SECCOMP_RET_ACTION_MASK: u32 = 0xffff_0000;
pub(crate) const SECCOMP_RET_DATA_MASK: u32 = 0x0000_ffff;

// struct seccomp_data field offsets (from <linux/seccomp.h>)
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
#[allow(dead_code)]
const OFFSET_INSTRUCTION_POINTER: u32 = 8;
#[allow(dead_code)]
const OFFSET_ARGS: u32 = 16;
// AUDIT_ARCH_X86_64 = EM_X86_64 | (__AUDIT_ARCH_LE << 16) = 0x3e | 0x80000000.
pub(crate) const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

// ────────────────────────────────────────────────────────────────────────────
// cBPF instruction
// ────────────────────────────────────────────────────────────────────────────

/// One cBPF instruction, matching `struct sock_filter`.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct SockFilter {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

/// struct sock_fprog from userspace.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct SockFprog {
    pub len: u16,
    pub filter: *const SockFilter,
}

// ────────────────────────────────────────────────────────────────────────────
// Evaluation result
// ────────────────────────────────────────────────────────────────────────────

/// Result of evaluating a seccomp filter against a syscall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeccompAction {
    /// Allow the syscall.
    Allow,
    /// Return `-errno` to userspace.
    Errno(u32),
    /// Deliver SIGSYS to the calling thread.
    Trap,
    /// Hand the syscall to the USER_NOTIF listener supervisor.
    UserNotif,
    /// Kill the calling process immediately.
    KillProcess,
    /// Kill the calling thread immediately.
    KillThread,
}

impl SeccompAction {
    pub fn from_ret(ret: u32) -> Self {
        let action = ret & SECCOMP_RET_ACTION_MASK;
        let data = ret & SECCOMP_RET_DATA_MASK;
        match action {
            SECCOMP_RET_ALLOW => SeccompAction::Allow,
            // LOG is ALLOW without a kernel log sink plumbed; the
            // syscall still runs (Linux logs then allows).
            SECCOMP_RET_LOG => SeccompAction::Allow,
            SECCOMP_RET_ERRNO => SeccompAction::Errno(data),
            SECCOMP_RET_TRAP => SeccompAction::Trap,
            SECCOMP_RET_USER_NOTIF => SeccompAction::UserNotif,
            SECCOMP_RET_KILL_PROCESS => SeccompAction::KillProcess,
            SECCOMP_RET_KILL_THREAD => SeccompAction::KillThread,
            _ => SeccompAction::KillProcess, // fail-closed: unknown → kill
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// SeccompFilter
// ────────────────────────────────────────────────────────────────────────────

/// Build the Linux x86_64 `SECCOMP_SET_MODE_STRICT` BPF filter.
///
/// Allows only `read` (0), `write` (1), `rt_sigreturn` (15), `exit` (60),
/// and `exit_group` (231), matching Linux's x86_64 strict-mode allowlist.
/// Also checks `seccomp_data.arch == AUDIT_ARCH_X86_64` before inspecting
/// the syscall number. All other syscalls return `SECCOMP_RET_KILL_PROCESS`
/// (matching the existing strict-mode intent in `misc.rs`).
pub(crate) fn strict_mode_filter() -> SeccompFilter {
    // Program layout (10 instructions):
    //   0: LD W ABS OFFSET_ARCH
    //   1: JEQ AUDIT_ARCH_X86_64, jt=0, jf=6  (jf -> 8: RET KILL_PROCESS)
    //   2: LD W ABS OFFSET_NR
    //   3: JEQ 0   (read),         jt=5, jf=0 (jt -> 9: RET ALLOW)
    //   4: JEQ 1   (write),        jt=4, jf=0 (jt -> 9: RET ALLOW)
    //   5: JEQ 15  (rt_sigreturn), jt=3, jf=0 (jt -> 9: RET ALLOW)
    //   6: JEQ 60  (exit),         jt=2, jf=0 (jt -> 9: RET ALLOW)
    //   7: JEQ 231 (exit_group),   jt=1, jf=0 (jt -> 9: RET ALLOW)
    //   8: RET KILL_PROCESS
    //   9: RET ALLOW
    let instructions = alloc::vec![
        SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: OFFSET_ARCH,
        },
        SockFilter {
            code: BPF_JMP | BPF_JEQ,
            jt: 0,
            jf: 6,
            k: AUDIT_ARCH_X86_64,
        },
        SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: OFFSET_NR,
        },
        SockFilter {
            code: BPF_JMP | BPF_JEQ,
            jt: 5,
            jf: 0,
            k: 0, // read
        },
        SockFilter {
            code: BPF_JMP | BPF_JEQ,
            jt: 4,
            jf: 0,
            k: 1, // write
        },
        SockFilter {
            code: BPF_JMP | BPF_JEQ,
            jt: 3,
            jf: 0,
            k: 15, // rt_sigreturn
        },
        SockFilter {
            code: BPF_JMP | BPF_JEQ,
            jt: 2,
            jf: 0,
            k: 60, // exit
        },
        SockFilter {
            code: BPF_JMP | BPF_JEQ,
            jt: 1,
            jf: 0,
            k: 231, // exit_group
        },
        SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        },
        SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        },
    ];
    SeccompFilter {
        instructions,
        listener: None,
    }
}

/// A validated, installed seccomp filter program.
pub struct SeccompFilter {
    pub(crate) instructions: Vec<SockFilter>,
    /// USER_NOTIF listener this filter reports to (NEW_LISTENER installs
    /// only); `None` for prctl/plain installs — a USER_NOTIF verdict
    /// then completes with -ENOSYS instead of delegating.
    pub(crate) listener: Option<Arc<SeccompListener>>,
}

/// One in-flight USER_NOTIF notification. Shared between the listener
/// queue (supervisor side) and the trapped thread (parked on `done`,
/// woken via futex on that word — race-free vs lost pipe wakes).
pub struct SeccompNotifEntry {
    pub id: u64,
    pub pid: u32,
    pub tid: u32,
    pub nr: u32,
    pub arch: u32,
    pub ip: u64,
    pub args: [u64; 6],
    pub done: AtomicI32,
    pub error: AtomicI32,
    pub val: AtomicI64,
}

struct ListenerInner {
    pending: BTreeMap<u64, Arc<SeccompNotifEntry>>,
    order: VecDeque<u64>,
}

/// A USER_NOTIF listener: the fd returned by
/// `seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_NEW_LISTENER)`.
/// Supervisors recv/send on it via the SECCOMP_IOCTL_NOTIF_* ioctls.
pub struct SeccompListener {
    inner: SpinLock<ListenerInner>,
    next_id: AtomicU64,
    closed: AtomicBool,
}

impl SeccompListener {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(ListenerInner {
                pending: BTreeMap::new(),
                order: VecDeque::new(),
            }),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        })
    }

    /// Queue a notification for the supervisor. Returns None if the
    /// listener is closed (trapped thread then gets -ENOSYS).
    pub fn enqueue(
        &self,
        pid: u32,
        tid: u32,
        nr: u32,
        arch: u32,
        ip: u64,
        args: [u64; 6],
    ) -> Option<Arc<SeccompNotifEntry>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let entry = Arc::new(SeccompNotifEntry {
            id,
            pid,
            tid,
            nr,
            arch,
            ip,
            args,
            done: AtomicI32::new(0),
            error: AtomicI32::new(0),
            val: AtomicI64::new(0),
        });
        let mut inner = self.inner.lock();
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        inner.pending.insert(id, entry.clone());
        inner.order.push_back(id);
        Some(entry)
    }

    /// Pop the oldest not-yet-received notification (RECV side).
    pub fn recv(&self) -> Option<Arc<SeccompNotifEntry>> {
        let mut inner = self.inner.lock();
        loop {
            let id = inner.order.pop_front()?;
            if let Some(e) = inner.pending.get(&id) {
                return Some(e.clone());
            }
            // Stale id (completed before recv): skip.
        }
    }

    /// Complete a notification (SEND side). Returns false for an
    /// unknown/already-responded id (→ ENOENT for the supervisor).
    pub fn complete(&self, id: u64, error: i32, val: i64) -> bool {
        let entry = {
            let mut inner = self.inner.lock();
            inner.pending.remove(&id)
        };
        match entry {
            Some(e) => {
                e.error.store(error, Ordering::Release);
                e.val.store(val, Ordering::Release);
                e.done.store(1, Ordering::Release);
                wake_entry(&e);
                true
            }
            None => false,
        }
    }

    pub fn id_valid(&self, id: u64) -> bool {
        e_pending_contains(self, id)
    }

    /// Any not-yet-received notification queued (poll readability).
    pub fn has_pending(&self) -> bool {
        let inner = self.inner.lock();
        inner.order.iter().any(|id| inner.pending.contains_key(id))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Last fd closed: fail every pending notification with -ENOSYS
    /// (trapped threads return that errno) and wake them.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let entries: Vec<Arc<SeccompNotifEntry>> = {
            let mut inner = self.inner.lock();
            let v: Vec<_> = inner.pending.values().cloned().collect();
            inner.pending.clear();
            inner.order.clear();
            v
        };
        for e in &entries {
            e.error.store(38, Ordering::Release); // ENOSYS
            e.val.store(0, Ordering::Release);
            e.done.store(1, Ordering::Release);
        }
        for e in &entries {
            wake_entry(e);
        }
        crate::tasks::wake_pipe_waiters();
    }
}

fn e_pending_contains(l: &SeccompListener, id: u64) -> bool {
    l.inner.lock().pending.contains_key(&id)
}

/// Kernel address of an entry's `done` word (its futex key) + wake.
pub fn entry_done_addr(e: &SeccompNotifEntry) -> u64 {
    core::ptr::addr_of!(e.done) as u64
}

fn wake_entry(e: &SeccompNotifEntry) {
    crate::tasks::wake_futex_waiters(entry_done_addr(e), 1, 0, false);
}

/// `SECCOMP_IOCTL_NOTIF_*` dispatch (called from sys_ioctl with no
/// locks held). Linux semantics: RECV with an empty queue returns
/// -EAGAIN (supervisors poll first); SEND/ID_VALID on an unknown or
/// already-answered id return -ENOENT; other ioctls -ENOTTY.
pub(crate) fn listener_ioctl(listener: &SeccompListener, cmd: u64, argp: u64) -> u64 {
    // Decode by nr+type, ignoring direction/size bits: supervisors
    // built against different header vintages compute different
    // _IOWR encodings (e.g. ID_VALID direction, 80- vs 88-byte
    // seccomp_notif) for the same operations.
    if (cmd >> 8) & 0xff != 0x21 {
        return (-25i64) as u64; // -ENOTTY
    }
    match cmd & 0xff {
        0 => { // SECCOMP_IOCTL_NOTIF_RECV
            if !crate::memory::space::validate_user_write_range(
                argp,
                core::mem::size_of::<SeccompNotifUapi>(),
            ) {
                return super::EFAULT;
            }
            match listener.recv() {
                None => (-11i64) as u64, // -EAGAIN
                Some(e) => {
                    let uapi = SeccompNotifUapi {
                        id: e.id,
                        // Linux reports the trapped thread's tid. DragOS
                        // allocates pid and tid from separate counters, so
                        // even a group leader's tid differs from its pid;
                        // reporting the process pid keeps the common
                        // single-threaded-supervisor case Linux-shaped. A
                        // real fix is unifying the id spaces (docs/TODO.md).
                        pid: e.pid,
                        flags: 0,
                        data: SeccompDataUapi {
                            nr: e.nr,
                            arch: e.arch,
                            ip: e.ip,
                            args: e.args,
                        },
                    };
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            &uapi as *const SeccompNotifUapi as *const u8,
                            argp as *mut u8,
                            core::mem::size_of::<SeccompNotifUapi>(),
                        );
                    }
                    0
                }
            }
        }
        1 => { // SECCOMP_IOCTL_NOTIF_SEND
            if !crate::memory::space::validate_user_read_range(
                argp,
                core::mem::size_of::<SeccompNotifRespUapi>(),
            ) {
                return super::EFAULT;
            }
            let resp: SeccompNotifRespUapi = unsafe {
                let mut tmp = core::mem::MaybeUninit::<SeccompNotifRespUapi>::uninit();
                core::ptr::copy_nonoverlapping(
                    argp as *const u8,
                    tmp.as_mut_ptr() as *mut u8,
                    core::mem::size_of::<SeccompNotifRespUapi>(),
                );
                tmp.assume_init()
            };
            if listener.complete(resp.id, resp.error, resp.val) {
                0
            } else {
                (-2i64) as u64 // -ENOENT
            }
        }
        2 => { // SECCOMP_IOCTL_NOTIF_ID_VALID
            if !crate::memory::space::validate_user_read_range(argp, 8) {
                return super::EFAULT;
            }
            let id = unsafe { core::ptr::read_unaligned(argp as *const u64) };
            if listener.id_valid(id) {
                0
            } else {
                (-2i64) as u64 // -ENOENT
            }
        }
        _ => (-25i64) as u64, // -ENOTTY
    }
}

impl SeccompFilter {
    /// Parse and validate a `sock_fprog` from userspace.
    ///
    /// Returns `EINVAL` if the program is malformed (bad length, invalid
    //  instructions, out-of-bounds jumps).
    pub fn install(
        prog: &SockFprog,
        listener: Option<Arc<SeccompListener>>,
    ) -> Result<Self, u64> {
        if prog.len == 0 || prog.len > 4096 {
            return Err(super::EINVAL);
        }

        // Snapshot the program from userspace FIRST, then validate the
        // snapshot. Validating through the user pointer and copying
        // afterwards would let a racing thread rewrite instructions
        // between check and copy (SMP TOCTOU). Callers must have
        // range-validated `prog.filter` (validate_user_read_range)
        // before reaching here.
        let filter: Vec<SockFilter> = unsafe {
            core::slice::from_raw_parts(prog.filter, prog.len as usize)
        }
        .to_vec();

        // Validate every instruction.
        for (i, insn) in filter.iter().enumerate() {
            validate_insn(insn, i, filter.len())?;
        }

        // The last instruction must be a return (fail-closed if it falls off).
        let last = filter[filter.len() - 1];
        if (last.code & BPF_CLASS_MASK) != BPF_RET {
            return Err(super::EINVAL);
        }

        Ok(Self {
            instructions: filter,
            listener,
        })
    }

    /// Evaluate the filter against a syscall's `seccomp_data`.
    ///
    /// `args` are the syscall's six arguments (rdi, rsi, rdx, r10, r8, r9)
    /// and `ip` is the userspace instruction pointer — the real values,
    /// so argument-keyed filters (`LD ABS` on args[n], IP, arch) decide
    /// on the actual syscall the way Linux's `seccomp_data` does.
    ///
    /// No allocation; bounded loop over instructions.
    pub fn evaluate(&self, nr: u32, args: &[u64; 6], ip: u64) -> SeccompAction {
        // struct seccomp_data (64 bytes on x86-64):
        //   nr@0 (u32), arch@4 (u32), instruction_pointer@8 (u64),
        //   args[0..6]@16 (u64 each, 8-byte stride).
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_le_bytes());
        data[4..8].copy_from_slice(&AUDIT_ARCH_X86_64.to_le_bytes());
        data[8..16].copy_from_slice(&ip.to_le_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + i * 8..24 + i * 8].copy_from_slice(&a.to_le_bytes());
        }

        let mut a: u32 = 0;
        let mut x: u32 = 0;
        let mut mem: [u32; 16] = [0; 16];

        let mut pc: usize = 0;
        while pc < self.instructions.len() {
            let insn = self.instructions[pc];
            let class = insn.code & BPF_CLASS_MASK;
            pc += 1;

            match class {
                BPF_LD => {
                    let mode = insn.code & 0xe0;
                    let size = insn.code & 0x18;
                    let nbytes = match size {
                        BPF_W => 4,
                        BPF_H => 2,
                        BPF_B => 1,
                        _ => return SeccompAction::KillProcess,
                    };
                    let val = match mode {
                        BPF_IMM => insn.k,
                        BPF_ABS => match load_abs(&data, insn.k, nbytes) {
                            Some(v) => v,
                            None => return SeccompAction::KillProcess,
                        },
                        BPF_MEM => mem[insn.k as usize % 16],
                        _ => return SeccompAction::KillProcess, // invalid → fail closed
                    };
                    a = val;
                }
                BPF_LDX => {
                    let mode = insn.code & 0xe0;
                    let size = insn.code & 0x18;
                    let nbytes = match size {
                        BPF_W => 4,
                        BPF_H => 2,
                        BPF_B => 1,
                        _ => return SeccompAction::KillProcess,
                    };
                    let val = match mode {
                        BPF_IMM => insn.k,
                        BPF_ABS => match load_abs(&data, insn.k, nbytes) {
                            Some(v) => v,
                            None => return SeccompAction::KillProcess,
                        },
                        BPF_MEM => mem[insn.k as usize % 16],
                        _ => return SeccompAction::KillProcess,
                    };
                    x = val;
                }
                BPF_ST => {
                    mem[insn.k as usize % 16] = a;
                }
                BPF_STX => {
                    mem[insn.k as usize % 16] = x;
                }
                BPF_ALU => {
                    let op = insn.code & 0xf0;
                    let src = insn.code & 0x08;
                    let val = if src == 0 { insn.k } else { x };
                    match op {
                        BPF_ADD => a = a.wrapping_add(val),
                        BPF_SUB => a = a.wrapping_sub(val),
                        BPF_MUL => a = a.wrapping_mul(val),
                        BPF_DIV => {
                            if val == 0 {
                                return SeccompAction::KillProcess;
                            }
                            a = a / val;
                        }
                        BPF_OR => a |= val,
                        BPF_AND => a &= val,
                        BPF_XOR => a ^= val,
                        BPF_LSH => a = a.wrapping_shl(val % 32),
                        BPF_RSH => a = a.wrapping_shr(val % 32),
                        BPF_NEG => a = a.wrapping_neg(),
                        _ => return SeccompAction::KillProcess,
                    }
                }
                BPF_JMP => {
                    let op = insn.code & 0xf0;
                    if op == BPF_JA {
                        // Unconditional cBPF jump uses `k`, not `jt`
                        // (matches `validate_insn` below). Using `jt` (0)
                        // made every `BPF_JA` fall through into the next
                        // instruction — breaking Chromium's 650-insn
                        // seccomp-bpf BST and trapping mprotect/write/
                        // rt_sigreturn/rt_sigaction!
                        pc = pc.wrapping_add(insn.k as usize);
                    } else {
                        let rhs = if insn.code & 0x08 != 0 { x } else { insn.k };
                        let cond = match op {
                            BPF_JEQ => a == rhs,
                            BPF_JGT => a > rhs,
                            BPF_JGE => a >= rhs,
                            BPF_JSET => (a & rhs) != 0,
                            _ => return SeccompAction::KillProcess,
                        };
                        if cond {
                            pc = pc.wrapping_add(insn.jt as usize);
                        } else {
                            pc = pc.wrapping_add(insn.jf as usize);
                        }
                    }
                    if pc >= self.instructions.len() {
                        return SeccompAction::KillProcess; // fell off → fail closed
                    }
                }
                BPF_RET => {
                    return SeccompAction::from_ret(insn.k);
                }
                BPF_MISC => {
                    match insn.code & 0xf0 {
                        BPF_TAX => x = a,
                        BPF_TXA => a = x,
                        _ => return SeccompAction::KillProcess,
                    }
                }
                _ => return SeccompAction::KillProcess,
            }
        }

        SeccompAction::KillProcess // fell off end → fail closed
    }
}

/// Validate a single cBPF instruction.
fn validate_insn(insn: &SockFilter, idx: usize, total: usize) -> Result<(), u64> {
    let class = insn.code & BPF_CLASS_MASK;

    match class {
        BPF_LD | BPF_LDX => {
            let mode = insn.code & 0xe0;
            let size = insn.code & 0x18;
            // Seccomp cBPF loads come from IMM, the seccomp_data buffer
            // (ABS), or scratch memory (MEM). LEN/MSH (packet-protocol
            // modes) are meaningless here and rejected by Linux too.
            if !matches!(mode, BPF_IMM | BPF_ABS | BPF_MEM) {
                return Err(super::EINVAL);
            }
            let nbytes: u32 = match size {
                BPF_W => 4,
                BPF_H => 2,
                BPF_B => 1,
                _ => return Err(super::EINVAL),
            };
            if mode == BPF_ABS && insn.k.saturating_add(nbytes) > 64 {
                // Load would read past struct seccomp_data (64 bytes).
                return Err(super::EINVAL);
            }
        }
        BPF_ST | BPF_STX => {
            if insn.k >= 16 {
                return Err(super::EINVAL);
            }
        }
        BPF_ALU => {
            let op = insn.code & 0xf0;
            if !matches!(
                op,
                BPF_ADD | BPF_SUB | BPF_MUL | BPF_DIV | BPF_OR | BPF_AND | BPF_XOR | BPF_LSH | BPF_RSH | BPF_NEG
            ) {
                return Err(super::EINVAL);
            }
        }
        BPF_JMP => {
            let op = insn.code & 0xf0;
            if !matches!(op, BPF_JA | BPF_JEQ | BPF_JGT | BPF_JGE | BPF_JSET) {
                return Err(super::EINVAL);
            }
            // Compute the jump target and verify it's in bounds.
            let target: usize = match op {
                BPF_JA => idx.wrapping_add(1).wrapping_add(insn.k as usize),
                _ => {
                    let taken = idx.wrapping_add(1).wrapping_add(insn.jt as usize);
                    let not_taken = idx.wrapping_add(1).wrapping_add(insn.jf as usize);
                    // Both targets must be valid.
                    if taken >= total || not_taken >= total {
                        return Err(super::EINVAL);
                    }
                    taken // just check bounds; either is fine
                }
            };
            if op == BPF_JA && target >= total {
                return Err(super::EINVAL);
            }
        }
        BPF_RET => {
            let src = insn.code & 0x08;
            if !matches!(src, BPF_K | BPF_X) {
                return Err(super::EINVAL);
            }
        }
        BPF_MISC => {
            if !matches!(insn.code & 0xf0, BPF_TAX | BPF_TXA) {
                return Err(super::EINVAL);
            }
        }
        _ => return Err(super::EINVAL),
    }
    Ok(())
}

// sock_filter k field accessor (kept for documentation; k field is used directly)
#[allow(dead_code)]
trait JumpTarget {
    fn kt(&self) -> u32;
}

#[allow(dead_code)]
impl JumpTarget for SockFilter {
    fn kt(&self) -> u32 {
        self.k
    }
}

/// Load `nbytes` (1/2/4) little-endian bytes from the `seccomp_data`
/// buffer at absolute `offset`. Returns None outside the 64-byte
/// struct — install-time validation rejects such loads; the eval-time
/// None is fail-closed defence in depth.
fn load_abs(data: &[u8; 64], offset: u32, nbytes: usize) -> Option<u32> {
    let off = offset as usize;
    if off + nbytes > data.len() {
        return None;
    }
    let mut v: u32 = 0;
    for i in 0..nbytes {
        v |= (data[off + i] as u32) << (8 * i);
    }
    Some(v)
}

#[cfg(test)]
impl SeccompFilter {
    fn evaluate_nr(&self, nr: u32) -> SeccompAction {
        self.evaluate(nr, &[0; 6], 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_filter(instructions: &[SockFilter]) -> SockFprog {
        SockFprog {
            len: instructions.len() as u16,
            filter: instructions.as_ptr(),
        }
    }

    #[test]
    fn allow_filter_passes_all_syscalls() {
        // BPF_RET | BPF_K with SECCOMP_RET_ALLOW
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::Allow);
        assert_eq!(f.evaluate_nr(42), SeccompAction::Allow);
        assert_eq!(f.evaluate_nr(u32::MAX), SeccompAction::Allow);
    }

    #[test]
    fn errno_filter_returns_errno() {
        // Return -EPERM for all syscalls
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ERRNO | 1, // EPERM = 1
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        assert_eq!(
            f.evaluate_nr(0),
            SeccompAction::Errno(1),
            "should return Errno(EPERM)"
        );
    }

    #[test]
    fn trap_filter() {
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_TRAP,
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::Trap);
    }

    #[test]
    fn kill_process_filter() {
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::KillProcess);
    }

    #[test]
    fn unknown_action_fail_closed() {
        // Unknown action bits → fail closed to KillProcess
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: 0xdead_beef, // not a valid seccomp action
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::KillProcess);
    }

    #[test]
    fn empty_filter_rejected() {
        let prog = SockFprog {
            len: 0,
            filter: core::ptr::null(),
        };
        assert_eq!(
            SeccompFilter::install(&prog, None),
            Err(super::super::EINVAL),
            "empty filter should be rejected"
        );
    }

    #[test]
    fn non_return_last_instruction_rejected() {
        // Last instruction is not a RET → should be rejected
        let insns = [
            SockFilter {
                code: BPF_LD | BPF_W | BPF_IMM,
                jt: 0,
                jf: 0,
                k: 42,
            },
            SockFilter {
                code: BPF_ALU | BPF_ADD | BPF_K,
                jt: 0,
                jf: 0,
                k: 1,
            },
        ];
        let prog = make_filter(&insns);
        assert_eq!(
            SeccompFilter::install(&prog, None),
            Err(super::super::EINVAL),
            "non-RET last instruction should be rejected"
        );
    }

    #[test]
    fn conditional_jump_filter() {
        // If nr == 0, return ALLOW; otherwise return ERRNO(ENOSYS)
        // BPF_LD W ABS off=0 (nr) → A = nr
        // BPF_JMP JEQ k=0 jt=1 jf=0 → if A == 0, pc += 2 (to RET ALLOW)
        // BPF_RET K SECCOMP_RET_ERRNO | ENOSYS
        // BPF_RET K SECCOMP_RET_ALLOW
        let insns = [
            SockFilter {
                code: BPF_LD | BPF_W | BPF_ABS,
                jt: 0,
                jf: 0,
                k: OFFSET_NR,
            },
            SockFilter {
                code: BPF_JMP | BPF_JEQ,
                jt: 1,
                jf: 0,
                k: 0,
            },
            SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO | 38, // ENOSYS = 38
            },
            SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            },
        ];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::Allow);
        assert_eq!(
            f.evaluate_nr(1),
            SeccompAction::Errno(38),
            "non-zero should return ENOSYS"
        );
    }

    #[test]
    fn fell_off_end_fail_closed() {
        // Filter with no RET at all → install should reject (last not RET)
        let insns = [SockFilter {
            code: BPF_LD | BPF_W | BPF_IMM,
            jt: 0,
            jf: 0,
            k: 0,
        }];
        let prog = make_filter(&insns);
        assert_eq!(
            SeccompFilter::install(&prog, None),
            Err(super::super::EINVAL),
            "filter without RET should be rejected"
        );
    }

    #[test]
    fn arg_keyed_filter_uses_real_args() {
        // LD ABS args[0] low32; == 42 → ALLOW, else ERRNO(EPERM=1).
        // This is the case the placeholder load_abs got wrong (arg0
        // returned nr): the same nr must flip with the argument.
        let insns = [
            SockFilter { code: BPF_LD | BPF_W | BPF_ABS, jt: 0, jf: 0, k: OFFSET_ARGS },
            SockFilter { code: BPF_JMP | BPF_JEQ, jt: 1, jf: 0, k: 42 },
            SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO | 1 },
            SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog, None).expect("install should succeed");
        let hit = [42u64, 0, 0, 0, 0, 0];
        let miss = [41u64, 0, 0, 0, 0, 0];
        assert_eq!(f.evaluate(2, &hit, 0), SeccompAction::Allow);
        assert_eq!(f.evaluate(2, &miss, 0), SeccompAction::Errno(1));
        // High half of arg0 via ABS offset+4 must not match low word 42.
        let high = [0x2a_u64 << 32, 0, 0, 0, 0, 0];
        assert_eq!(f.evaluate(2, &high, 0), SeccompAction::Errno(1));
    }

    #[test]
    fn abs_load_past_seccomp_data_rejected() {
        // LD ABS at offset 62 with W size reads 62..66 > 64 → EINVAL.
        let insns = [
            SockFilter { code: BPF_LD | BPF_W | BPF_ABS, jt: 0, jf: 0, k: 62 },
            SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        let prog = make_filter(&insns);
        assert_eq!(
            SeccompFilter::install(&prog, None),
            Err(super::super::EINVAL),
            "ABS load past seccomp_data must be rejected"
        );
    }

    #[test]
    fn strict_mode_filter_allows_only_strict_syscalls() {
        let f = strict_mode_filter();
        // Ensure the generated program itself passes the BPF validator.
        let prog = make_filter(&f.instructions);
        SeccompFilter::install(&prog, None).expect("strict_mode_filter must pass validator");

        // Allowed on Linux x86_64 SECCOMP_SET_MODE_STRICT:
        // read(0), write(1), rt_sigreturn(15), exit(60), exit_group(231).
        for nr in [0, 1, 15, 60, 231] {
            assert_eq!(
                f.evaluate_nr(nr),
                SeccompAction::Allow,
                "strict mode must allow syscall {nr}"
            );
        }

        // Everything else must be killed.
        for nr in [2, 39, 59, 230, 3, u32::MAX] {
            assert_eq!(
                f.evaluate_nr(nr),
                SeccompAction::KillProcess,
                "strict mode must kill syscall {nr}"
            );
        }
    }

    #[test]
    fn trace_and_log_ret_values_match_linux_uapi() {
        assert_eq!(SECCOMP_RET_TRACE, 0x7ff0_0000);
        assert_eq!(SECCOMP_RET_LOG, 0x7ffc_0000);
        // TRACE is unimplemented -> fail closed; LOG -> Allow (no log sink).
        assert_eq!(SeccompAction::from_ret(SECCOMP_RET_TRACE), SeccompAction::KillProcess);
        assert_eq!(SeccompAction::from_ret(SECCOMP_RET_LOG), SeccompAction::Allow);
    }
}
