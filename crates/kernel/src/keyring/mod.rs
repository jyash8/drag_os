//! Kernel keyrings: `add_key(2)`, `request_key(2)` and `keyctl(2)`.
//!
//! ## What is modelled
//!
//! The subset of Linux's key management facility that a userspace program
//! can actually observe on this kernel: two key types (`user` and
//! `keyring`), the three process-scoped keyrings (thread, process, session)
//! plus the per-uid user / user-session keyrings, serial-number lookup,
//! permissions, links, search and the `KEYCTL_*` operations that do not
//! need a request-key upcall or asymmetric crypto.
//!
//! Anything the kernel cannot service is refused with the errno Linux
//! would use for a kernel without that feature (`ENODEV` for an
//! unregistered key type, `ENOKEY` for a request that nobody can
//! construct, `EOPNOTSUPP` for an operation a key type does not provide).
//! A key is never invented to make a call succeed.
//!
//! ## Where the state lives
//!
//! `Process` and `Thread` do not carry keyring pointers (this module may
//! not modify them), so the slots live here, keyed by pid/tid, and every
//! entry keeps a `Weak` reference to the owning `Process`/`Thread`: a
//! reused pid can never inherit a dead process's keyrings, because the
//! identity check fails and the entry is rebuilt.
//!
//! Inheritance is therefore *lazy*: a child's first keyring syscall
//! inherits the parent's process/session keyring (and request-key default)
//! as they are at that moment, and an entry whose owner has exited is
//! released by the periodic sweep. The observable deviation from Linux is
//! narrow and documented in `artifacts/keyring2/REPORT.md`.
//!
//! ## Locking (AGENTS.md §1)
//!
//! Lock order is `PROCESS_KEYS`/`THREAD_KEYS`/`USER_*` → `KEYS` →
//! `KEYRING_LINK` → a key's payload lock. No payload lock is ever held
//! while taking a table lock, and a keyring's payload lock is never held
//! while locking another keyring: tree walks clone the children out and
//! drop the lock before descending. `process.lock()` is taken only by
//! `Caller::current` and is released before any keyring lock is touched.

use alloc::{
    collections::BTreeMap,
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::tasks::{Process, ProcessStatus, Thread, ThreadHandle};

pub mod syscalls;
pub use syscalls::{sys_add_key, sys_keyctl, sys_request_key};

// ===========================================================================
// Errno
// ===========================================================================
//
// The syscall handlers return the raw u64 ABI value (negative errno in
// two's complement), like the rest of `arch/x86_64/syscalls`. The keyring
// specific numbers (ENOKEY..EKEYREJECTED) are not in `errno.rs`, so they
// are defined here beside the code that returns them.

pub const EPERM: u64 = (-1i64) as u64;
pub const ENOENT: u64 = (-2i64) as u64;
pub const ENOMEM: u64 = (-12i64) as u64;
pub const EACCES: u64 = (-13i64) as u64;
pub const EFAULT: u64 = (-14i64) as u64;
pub const EEXIST: u64 = (-17i64) as u64;
pub const ENODEV: u64 = (-19i64) as u64;
pub const ENOTDIR: u64 = (-20i64) as u64;
pub const EINVAL: u64 = (-22i64) as u64;
pub const EDEADLK: u64 = (-35i64) as u64;
pub const ENAMETOOLONG: u64 = (-36i64) as u64;
pub const EOVERFLOW: u64 = (-75i64) as u64;
pub const EOPNOTSUPP: u64 = (-95i64) as u64;
pub const EDQUOT: u64 = (-122i64) as u64;
pub const ENOKEY: u64 = (-126i64) as u64;
pub const EKEYEXPIRED: u64 = (-127i64) as u64;
pub const EKEYREVOKED: u64 = (-128i64) as u64;
pub const EKEYREJECTED: u64 = (-129i64) as u64;

// ===========================================================================
// Userspace ABI constants (include/linux/keyctl.h, include/linux/key.h)
// ===========================================================================

/// Special keyring shortcut IDs (`linux/keyctl.h`).
pub const KEY_SPEC_THREAD_KEYRING: i32 = -1;
pub const KEY_SPEC_PROCESS_KEYRING: i32 = -2;
pub const KEY_SPEC_SESSION_KEYRING: i32 = -3;
pub const KEY_SPEC_USER_KEYRING: i32 = -4;
pub const KEY_SPEC_USER_SESSION_KEYRING: i32 = -5;
pub const KEY_SPEC_GROUP_KEYRING: i32 = -6;
pub const KEY_SPEC_REQKEY_AUTH_KEY: i32 = -7;
pub const KEY_SPEC_REQUESTOR_KEYRING: i32 = -8;

/// request-key default keyring selectors (`linux/keyctl.h`).
pub const KEY_REQKEY_DEFL_NO_CHANGE: i32 = -1;
pub const KEY_REQKEY_DEFL_DEFAULT: i32 = 0;
pub const KEY_REQKEY_DEFL_THREAD_KEYRING: i32 = 1;
pub const KEY_REQKEY_DEFL_PROCESS_KEYRING: i32 = 2;
pub const KEY_REQKEY_DEFL_SESSION_KEYRING: i32 = 3;
pub const KEY_REQKEY_DEFL_USER_KEYRING: i32 = 4;
pub const KEY_REQKEY_DEFL_USER_SESSION_KEYRING: i32 = 5;
pub const KEY_REQKEY_DEFL_GROUP_KEYRING: i32 = 6;
pub const KEY_REQKEY_DEFL_REQUESTOR_KEYRING: i32 = 7;

/// `KEYCTL_*` operation numbers (`linux/keyctl.h`).
pub const KEYCTL_GET_KEYRING_ID: i32 = 0;
pub const KEYCTL_JOIN_SESSION_KEYRING: i32 = 1;
pub const KEYCTL_UPDATE: i32 = 2;
pub const KEYCTL_REVOKE: i32 = 3;
pub const KEYCTL_CHOWN: i32 = 4;
pub const KEYCTL_SETPERM: i32 = 5;
pub const KEYCTL_DESCRIBE: i32 = 6;
pub const KEYCTL_CLEAR: i32 = 7;
pub const KEYCTL_LINK: i32 = 8;
pub const KEYCTL_UNLINK: i32 = 9;
pub const KEYCTL_SEARCH: i32 = 10;
pub const KEYCTL_READ: i32 = 11;
pub const KEYCTL_INSTANTIATE: i32 = 12;
pub const KEYCTL_NEGATE: i32 = 13;
pub const KEYCTL_SET_REQKEY_KEYRING: i32 = 14;
pub const KEYCTL_SET_TIMEOUT: i32 = 15;
pub const KEYCTL_ASSUME_AUTHORITY: i32 = 16;
pub const KEYCTL_GET_SECURITY: i32 = 17;
pub const KEYCTL_SESSION_TO_PARENT: i32 = 18;
pub const KEYCTL_REJECT: i32 = 19;
pub const KEYCTL_INSTANTIATE_IOV: i32 = 20;
pub const KEYCTL_INVALIDATE: i32 = 21;
pub const KEYCTL_GET_PERSISTENT: i32 = 22;
pub const KEYCTL_DH_COMPUTE: i32 = 23;
pub const KEYCTL_PKEY_QUERY: i32 = 24;
pub const KEYCTL_PKEY_ENCRYPT: i32 = 25;
pub const KEYCTL_PKEY_DECRYPT: i32 = 26;
pub const KEYCTL_PKEY_SIGN: i32 = 27;
pub const KEYCTL_PKEY_VERIFY: i32 = 28;
pub const KEYCTL_RESTRICT_KEYRING: i32 = 29;
pub const KEYCTL_MOVE: i32 = 30;
pub const KEYCTL_CAPABILITIES: i32 = 31;
pub const KEYCTL_WATCH_KEY: i32 = 32;

/// `KEYCTL_MOVE_EXCL`.
pub const KEYCTL_MOVE_EXCL: u32 = 0x0000_0001;

/// Capability bits returned by `KEYCTL_CAPABILITIES`.
pub const KEYCTL_CAPS0_CAPABILITIES: u8 = 0x01;
pub const KEYCTL_CAPS0_PERSISTENT_KEYRINGS: u8 = 0x02;
pub const KEYCTL_CAPS0_DIFFIE_HELLMAN: u8 = 0x04;
pub const KEYCTL_CAPS0_PUBLIC_KEY: u8 = 0x08;
pub const KEYCTL_CAPS0_BIG_KEY: u8 = 0x10;
pub const KEYCTL_CAPS0_INVALIDATE: u8 = 0x20;
pub const KEYCTL_CAPS0_RESTRICT_KEYRING: u8 = 0x40;
pub const KEYCTL_CAPS0_MOVE: u8 = 0x80;
pub const KEYCTL_CAPS1_NS_KEYRING_NAME: u8 = 0x01;
pub const KEYCTL_CAPS1_NS_KEY_TAG: u8 = 0x02;
pub const KEYCTL_CAPS1_NOTIFICATIONS: u8 = 0x04;

// Permission bit layout (`include/linux/key.h`): six bits per class, four
// classes. A class is indexed by `(perm >> (class * 8)) & 0x3f`.
pub const KEY_POS_VIEW: u32 = 0x0100_0000;
pub const KEY_POS_READ: u32 = 0x0200_0000;
pub const KEY_POS_WRITE: u32 = 0x0400_0000;
pub const KEY_POS_SEARCH: u32 = 0x0800_0000;
pub const KEY_POS_LINK: u32 = 0x1000_0000;
pub const KEY_POS_SETATTR: u32 = 0x2000_0000;
pub const KEY_POS_ALL: u32 = 0x3f00_0000;
pub const KEY_USR_VIEW: u32 = 0x0001_0000;
pub const KEY_USR_READ: u32 = 0x0002_0000;
pub const KEY_USR_WRITE: u32 = 0x0004_0000;
pub const KEY_USR_SEARCH: u32 = 0x0008_0000;
pub const KEY_USR_LINK: u32 = 0x0010_0000;
pub const KEY_USR_SETATTR: u32 = 0x0020_0000;
pub const KEY_USR_ALL: u32 = 0x003f_0000;
pub const KEY_GRP_ALL: u32 = 0x0000_3f00;
pub const KEY_OTH_ALL: u32 = 0x0000_003f;
/// Every permission bit userspace may pass to `KEYCTL_SETPERM`.
pub const KEY_ALL_PERM: u32 = 0x3f3f_3f3f;

/// Permission bit indices (`enum key_need_perm` minus the non-bit cases).
pub const NEED_VIEW: u32 = 0;
pub const NEED_READ: u32 = 1;
pub const NEED_WRITE: u32 = 2;
pub const NEED_SEARCH: u32 = 3;
pub const NEED_LINK: u32 = 4;
pub const NEED_SETATTR: u32 = 5;

/// A key's gid when the key has no group (Linux `INVALID_GID`).
pub const INVALID_GID: u32 = u32::MAX;

/// Maximum description length including NUL (`KEY_MAX_DESC_SIZE`).
pub const KEY_MAX_DESC_SIZE: usize = 4096;
/// Maximum type-name length including NUL (`char type[32]`).
pub const KEY_MAX_TYPE_SIZE: usize = 32;
/// Maximum payload for a `user` key (`user_preparse`: `datalen > 32767`).
pub const USER_KEY_MAX_PAYLOAD: usize = 32767;
/// Maximum payload for `add_key` before the type sees it.
pub const ADD_KEY_MAX_PAYLOAD: usize = 1024 * 1024 - 1;
/// Maximum payload for `KEYCTL_UPDATE`.
pub const UPDATE_MAX_PAYLOAD: usize = 4096;
/// Search depth limit (`KEYRING_SEARCH_MAX_DEPTH`).
pub const KEYRING_SEARCH_MAX_DEPTH: u32 = 6;

// Default permission masks, matching the `keyring_alloc`/`key_alloc`
// callers in Linux's process_keys.c and key.c.
const PERM_THREAD_DEFAULT: u32 = KEY_POS_ALL | KEY_USR_VIEW;
const PERM_PROCESS_DEFAULT: u32 = KEY_POS_ALL | KEY_USR_VIEW;
const PERM_SESSION_DEFAULT: u32 = KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ;
const PERM_JOIN_DEFAULT: u32 = KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ | KEY_USR_LINK;
const PERM_UID_DEFAULT: u32 = (KEY_POS_ALL & !KEY_POS_SETATTR) | KEY_USR_ALL;

// Internal key state flags (a subset of Linux's KEY_FLAG_*).
const FLAG_REVOKED: u32 = 1 << 0;
const FLAG_INVALIDATED: u32 = 1 << 1;

// ===========================================================================
// Key types and payload
// ===========================================================================

/// The key types this kernel implements. A name outside this set is
/// unregistered, exactly as on a Linux kernel without that key-type module
/// loaded: `add_key`/`request_key` answer `ENODEV`, never a fake key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyType {
    Keyring,
    User,
    Logon,
}

impl KeyType {
    pub fn name(self) -> &'static str {
        match self {
            KeyType::Keyring => "keyring",
            KeyType::User => "user",
            KeyType::Logon => "logon",
        }
    }

    pub fn from_name(name: &str) -> Option<KeyType> {
        match name {
            "keyring" => Some(KeyType::Keyring),
            "user" => Some(KeyType::User),
            "logon" => Some(KeyType::Logon),
            _ => None,
        }
    }
}

/// A key's payload. `Keyring` owns one link per (type, description) pair,
/// indexed here by serial (Linux's assoc array is indexed by type+desc and
/// holds at most one object per index; `keyring_link_internal` reproduces
/// that by evicting a same-type same-description entry before inserting).
pub enum Payload {
    Keyring(BTreeMap<u32, Arc<Key>>),
    User(Vec<u8>),
    /// Payload erased by revoke.
    Revoked,
}

/// One key object. Shared by every keyring link and every syscall handle
/// through `Arc`; the serial registry holds only a `Weak`, so a key lives
/// exactly as long as a keyring (or a syscall) references it.
pub struct Key {
    pub serial: u32,
    pub ktype: KeyType,
    pub description: String,
    pub uid: AtomicU32,
    pub gid: AtomicU32,
    pub perm: AtomicU32,
    pub flags: AtomicU32,
    /// Absolute expiry in `time::TICKS` milliseconds; 0 = no expiry.
    pub expiry_ms: AtomicU64,
    /// Keyring restriction state: 0 = unrestricted, 1 = reject every link
    /// (the `KEYCTL_RESTRICT_KEYRING` NULL-type restriction). Named
    /// restrictions need a key type with `lookup_restriction`, which no
    /// supported type has.
    pub restriction: AtomicU8,
    pub payload: SpinLock<Payload>,
}

impl Key {
    pub fn is_keyring(&self) -> bool {
        self.ktype == KeyType::Keyring
    }

    pub fn perm(&self) -> u32 {
        self.perm.load(Ordering::Relaxed)
    }

    pub fn uid(&self) -> u32 {
        self.uid.load(Ordering::Relaxed)
    }

    pub fn gid(&self) -> u32 {
        self.gid.load(Ordering::Relaxed)
    }

    pub fn flags(&self) -> u32 {
        self.flags.load(Ordering::Relaxed)
    }

    /// Linux `key_validate`: invalidated keys are gone (`ENOKEY`), revoked
    /// keys are `EKEYREVOKED`, expired keys `EKEYEXPIRED`.
    pub fn validate(&self) -> Result<(), u64> {
        let flags = self.flags();
        if flags & FLAG_INVALIDATED != 0 {
            return Err(ENOKEY);
        }
        if flags & FLAG_REVOKED != 0 {
            return Err(EKEYREVOKED);
        }
        let expiry = self.expiry_ms.load(Ordering::Relaxed);
        if expiry != 0 && now_ms() >= expiry {
            return Err(EKEYEXPIRED);
        }
        Ok(())
    }
}

fn now_ms() -> u64 {
    crate::time::TICKS.load(Ordering::Relaxed) as u64
}

// ===========================================================================
// Global state
// ===========================================================================

/// Serial registry. It holds one strong reference per key; the sweep drops
/// that reference once the key has no other owner (no keyring link, no
/// syscall handle), which models Linux's delayed key garbage collection:
/// an unlinked key stays addressable by serial until the next sweep and
/// answers permission/state errors instead of vanishing with `ENOKEY`.
static KEYS: SpinLock<BTreeMap<u32, Arc<Key>>> = SpinLock::named("KEYRING_KEYS", BTreeMap::new());

/// Per-process keyring slots and request-key default.
static PROCESS_KEYS: SpinLock<BTreeMap<u64, ProcessKeys>> =
    SpinLock::named("KEYRING_PROCESS", BTreeMap::new());

/// Per-thread keyring slots.
static THREAD_KEYS: SpinLock<BTreeMap<u64, ThreadKeys>> =
    SpinLock::named("KEYRING_THREAD", BTreeMap::new());

/// Per-uid user and user-session keyrings (Linux `user_struct` keyrings).
static USER_KEYRINGS: SpinLock<BTreeMap<u32, Arc<Key>>> =
    SpinLock::named("KEYRING_USER", BTreeMap::new());
static USER_SESSION_KEYRINGS: SpinLock<BTreeMap<u32, Arc<Key>>> =
    SpinLock::named("KEYRING_USER_SESSION", BTreeMap::new());

/// Serialises keyring mutations so the cycle check and the insertion that
/// depends on it cannot interleave (Linux `keyring_serialise_link_lock`).
static KEYRING_LINK: SpinLock<()> = SpinLock::named("KEYRING_LINK", ());

static NEXT_SERIAL: AtomicU32 = AtomicU32::new(0x1000);
static SWEEP_TICKS: AtomicU32 = AtomicU32::new(0);

struct ProcessKeys {
    /// Identity of the owning `Process`: a reused pid must not inherit.
    proc_weak: Weak<SpinLock<Process>>,
    process_keyring: Option<Arc<Key>>,
    session_keyring: Option<Arc<Key>>,
    reqkey_defl: i32,
}

struct ThreadKeys {
    thread_weak: Weak<SpinLock<Thread>>,
    keyring: Arc<Key>,
    /// `exe_path` observed when this thread keyring was installed. Linux
    /// clears the thread keyring on exec; without an exec hook we detect
    /// the exec by the image path changing (documented approximation).
    exe_path: String,
}

// ===========================================================================
// Caller snapshot
// ===========================================================================

/// Everything about the calling task a keyring operation needs, copied out
/// under `process.lock()` once. Holding the snapshot instead of the lock is
/// what keeps `process.lock()` out of the keyring lock order entirely.
pub struct Caller {
    pub pid: u64,
    pub ppid: u64,
    pub tid: u64,
    pub sid: u64,
    pub uid: u32,
    pub euid: u32,
    pub gid: u32,
    pub egid: u32,
    pub fsuid: u32,
    pub fsgid: u32,
    pub groups: Vec<u32>,
    pub cap_effective: u32,
    pub exe_path: String,
    pub process: Arc<SpinLock<Process>>,
    pub thread: ThreadHandle,
}

impl Caller {
    pub fn current() -> Option<Caller> {
        let thread = crate::tasks::current_thread()?;
        let tid = thread.lock().id;
        let process = crate::tasks::thread_process(&thread);
        let (pid, ppid, sid, uid, euid, gid, egid, fsuid, fsgid, groups, cap_effective, exe_path) = {
            let p = process.lock();
            (
                p.pid,
                p.ppid,
                p.sid,
                p.uid,
                p.euid,
                p.gid,
                p.egid,
                p.fsuid,
                p.fsgid,
                p.groups.clone(),
                p.cap_effective,
                p.exe_path.clone(),
            )
        };
        Some(Caller {
            pid,
            ppid,
            tid,
            sid,
            uid,
            euid,
            gid,
            egid,
            fsuid,
            fsgid,
            groups,
            cap_effective,
            exe_path,
            process,
            thread,
        })
    }
}

// ===========================================================================
// Serial registry and key construction
// ===========================================================================

fn alloc_serial() -> u32 {
    loop {
        let raw = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed) & 0x7fff_ffff;
        if raw == 0 {
            continue;
        }
        if !KEYS.lock().contains_key(&raw) {
            return raw;
        }
    }
}

/// Publish a new key and hand back the owning handle. The registry holds one
/// reference of its own until the sweep decides the key is garbage, so a key
/// stays addressable by serial while it is linked or in use.
fn new_key(
    ktype: KeyType,
    description: String,
    uid: u32,
    gid: u32,
    perm: u32,
    payload: Payload,
) -> Arc<Key> {
    let serial = alloc_serial();
    let key = Arc::new(Key {
        serial,
        ktype,
        description,
        uid: AtomicU32::new(uid),
        gid: AtomicU32::new(gid),
        perm: AtomicU32::new(perm),
        flags: AtomicU32::new(0),
        expiry_ms: AtomicU64::new(0),
        restriction: AtomicU8::new(0),
        payload: SpinLock::new(payload),
    });
    let mut reg = KEYS.lock();
    reg.retain(|_, k| Arc::strong_count(k) > 1);
    reg.insert(serial, key.clone());
    key
}

fn new_keyring(description: &str, uid: u32, gid: u32, perm: u32) -> Arc<Key> {
    new_key(
        KeyType::Keyring,
        String::from(description),
        uid,
        gid,
        perm,
        Payload::Keyring(BTreeMap::new()),
    )
}

fn lookup_serial(serial: i32) -> Option<Arc<Key>> {
    if serial <= 0 {
        return None;
    }
    KEYS.lock().get(&(serial as u32)).cloned()
}

/// Linux `key_create_or_update` default permission mask. The `read` bit is
/// only granted to types with a read op (`user`, `keyring`; not `logon`),
/// and the `write` bit to types that can update or are keyrings.
fn default_new_perm(ktype: KeyType) -> u32 {
    let mut perm = KEY_POS_VIEW | KEY_POS_SEARCH | KEY_POS_LINK | KEY_POS_SETATTR | KEY_USR_VIEW;
    match ktype {
        KeyType::User | KeyType::Keyring => perm |= KEY_POS_READ,
        KeyType::Logon => {}
    }
    match ktype {
        KeyType::Keyring | KeyType::User | KeyType::Logon => perm |= KEY_POS_WRITE,
    }
    perm
}

// ===========================================================================
// Possession and permission checks (Linux security/keys/permission.c)
// ===========================================================================

fn class_perms_raw(key: &Key, caller: &Caller) -> u32 {
    let perm = key.perm();
    let uid = key.uid();
    let gid = key.gid();
    if uid == caller.fsuid {
        (perm >> 16) & 0xff
    } else if gid != INVALID_GID
        && (perm & KEY_GRP_ALL) != 0
        && (gid == caller.fsgid || caller.groups.contains(&gid))
    {
        (perm >> 8) & 0xff
    } else {
        perm & 0xff
    }
}

/// True iff `key` is reachable from the caller's process keyrings (directly
/// or through nested keyrings), Linux `is_key_possessed` + possession-aware
/// search. Descent uses the possessor permission class, as the search does
/// when it starts from a possessed keyring.
fn possesses(serial: u32, caller: &Caller) -> bool {
    let roots = caller_roots(caller);
    let mut stack: Vec<(Arc<Key>, u32)> = roots.into_iter().map(|k| (k, 0u32)).collect();
    let mut visited: Vec<u32> = Vec::new();
    while let Some((key, depth)) = stack.pop() {
        if visited.contains(&key.serial) {
            continue;
        }
        visited.push(key.serial);
        // A key only counts as possessed if it can be found, i.e. it grants
        // Search to the caller through the possessor class (the search from
        // a possessed keyring propagates possession down the tree).
        if !have_perm_possessed(&key, caller, NEED_SEARCH) {
            continue;
        }
        if key.serial == serial {
            return true;
        }
        if depth >= KEYRING_SEARCH_MAX_DEPTH {
            continue;
        }
        if let Some(children) = keyring_children(&key) {
            for child in children {
                if child.serial == serial {
                    if have_perm_possessed(&child, caller, NEED_SEARCH) {
                        return true;
                    }
                } else if child.is_keyring() {
                    stack.push((child, depth + 1));
                }
            }
        }
    }
    false
}

fn have_perm_possessed(key: &Key, caller: &Caller, need: u32) -> bool {
    let mut kperm = class_perms_raw(key, caller);
    kperm |= (key.perm() >> 24) & 0xff;
    kperm & (1 << need) != 0
}

fn have_perm(key: &Key, caller: &Caller, need: u32, possessed: bool) -> bool {
    let mut kperm = class_perms_raw(key, caller);
    // Possession is a property of the reference, computed once by resolve()
    // (Linux's KEY_FLAG_POSSESSED on key_ref_t), never re-derived here.
    if possessed {
        kperm |= (key.perm() >> 24) & 0xff;
    }
    kperm & (1 << need) != 0
}

pub fn check_perm(key: &Key, caller: &Caller, need: u32, possessed: bool) -> Result<(), u64> {
    if have_perm(key, caller, need, possessed) {
        Ok(())
    } else {
        Err(EACCES)
    }
}

// ===========================================================================
// Keyring payload operations
// ===========================================================================

fn keyring_children(key: &Key) -> Option<Vec<Arc<Key>>> {
    if !key.is_keyring() {
        return None;
    }
    let guard = key.payload.lock();
    match &*guard {
        Payload::Keyring(map) => Some(map.values().cloned().collect()),
        _ => None,
    }
}

/// The key a `key_create_or_update` would update: same type+description and
/// not invalidated/revoked (expired keys are still updated, as in Linux).
fn keyring_find_for_update(keyring: &Key, ktype: KeyType, description: &str) -> Option<Arc<Key>> {
    let guard = keyring.payload.lock();
    match &*guard {
        Payload::Keyring(map) => map
            .values()
            .find(|k| {
                k.ktype == ktype
                    && k.description.as_str() == description
                    && k.flags() & (FLAG_REVOKED | FLAG_INVALIDATED) == 0
            })
            .cloned(),
        _ => None,
    }
}

/// True iff `target`'s serial is reachable from keyring `start` (including
/// `start` itself). Used to refuse cycles on link. Fails closed (returns
/// true) past the depth bound, so a pathological tree can never create a
/// reference cycle.
fn keyring_reaches(start: &Arc<Key>, target: u32) -> bool {
    let mut stack: Vec<Arc<Key>> = alloc::vec![start.clone()];
    let mut visited: Vec<u32> = Vec::new();
    while let Some(key) = stack.pop() {
        if key.serial == target {
            return true;
        }
        if visited.contains(&key.serial) {
            continue;
        }
        visited.push(key.serial);
        if visited.len() > 128 {
            return true;
        }
        if let Some(children) = keyring_children(&key) {
            for child in children {
                if child.is_keyring() {
                    stack.push(child);
                }
            }
        }
    }
    false
}

/// Link `key` into `dest` with no permission checks (kernel-internal use and
/// after the syscall layer checked them). At most one link per
/// (type, description) is kept, Linux assoc-array semantics.
fn keyring_link_internal(dest: &Arc<Key>, key: Arc<Key>) -> Result<(), u64> {
    if !dest.is_keyring() {
        return Err(ENOTDIR);
    }
    let _serialise = KEYRING_LINK.lock();
    if dest.restriction.load(Ordering::Relaxed) != 0 {
        return Err(EPERM);
    }
    if key.is_keyring() && keyring_reaches(&key, dest.serial) {
        return Err(EDEADLK);
    }
    let mut guard = dest.payload.lock();
    let Payload::Keyring(map) = &mut *guard else {
        return Err(ENOTDIR);
    };
    let duplicate = map
        .iter()
        .find(|(_, k)| k.ktype == key.ktype && k.description == key.description)
        .map(|(serial, _)| *serial);
    if let Some(serial) = duplicate {
        map.remove(&serial);
    }
    map.insert(key.serial, key);
    Ok(())
}

fn keyring_unlink(dest: &Key, key: &Key) -> Result<(), u64> {
    if !dest.is_keyring() {
        return Err(ENOTDIR);
    }
    let _serialise = KEYRING_LINK.lock();
    let mut guard = dest.payload.lock();
    let Payload::Keyring(map) = &mut *guard else {
        return Err(ENOTDIR);
    };
    if map.remove(&key.serial).is_some() {
        Ok(())
    } else {
        Err(ENOENT)
    }
}

fn keyring_clear(dest: &Key) -> Result<(), u64> {
    if !dest.is_keyring() {
        return Err(ENOTDIR);
    }
    let _serialise = KEYRING_LINK.lock();
    let mut guard = dest.payload.lock();
    let Payload::Keyring(map) = &mut *guard else {
        return Err(ENOTDIR);
    };
    map.clear();
    Ok(())
}

fn keyring_move(key: Arc<Key>, from: &Arc<Key>, to: &Arc<Key>, excl: bool) -> Result<(), u64> {
    if Arc::ptr_eq(from, to) {
        return Ok(());
    }
    if !from.is_keyring() || !to.is_keyring() {
        return Err(ENOTDIR);
    }
    let _serialise = KEYRING_LINK.lock();
    if to.restriction.load(Ordering::Relaxed) != 0 {
        return Err(EPERM);
    }

    {
        let guard = from.payload.lock();
        let Payload::Keyring(map) = &*guard else {
            return Err(ENOTDIR);
        };
        if !map.contains_key(&key.serial) {
            return Err(ENOENT);
        }
    }
    if key.is_keyring() && keyring_reaches(&key, to.serial) {
        return Err(EDEADLK);
    }
    {
        let guard = to.payload.lock();
        let Payload::Keyring(map) = &*guard else {
            return Err(ENOTDIR);
        };
        let duplicate = map
            .values()
            .any(|k| k.ktype == key.ktype && k.description == key.description);
        if duplicate && excl {
            return Err(EEXIST);
        }
    }

    {
        let mut guard = from.payload.lock();
        if let Payload::Keyring(map) = &mut *guard {
            map.remove(&key.serial);
        }
    }
    {
        let mut guard = to.payload.lock();
        let Payload::Keyring(map) = &mut *guard else {
            return Err(ENOTDIR);
        };
        let duplicate = map
            .iter()
            .find(|(_, k)| k.ktype == key.ktype && k.description == key.description)
            .map(|(serial, _)| *serial);
        if let Some(serial) = duplicate {
            map.remove(&serial);
        }
        map.insert(key.serial, key);
    }
    Ok(())
}

/// Linux keyring search over one tree. `possessed` is the possession bit of
/// the starting reference (true for the process keyrings and KEY_SPEC_*).
/// `skip_expired` is Linux's `KEYRING_SEARCH_SKIP_EXPIRED`: request_key skips
/// expired keys and keeps looking, keyctl search reports `EKEYEXPIRED`.
fn search_tree(
    root: &Arc<Key>,
    ktype: KeyType,
    description: &str,
    caller: &Caller,
    possessed: bool,
    skip_expired: bool,
) -> Result<Arc<Key>, u64> {
    if !root.is_keyring() {
        return Err(ENOTDIR);
    }
    check_perm(root, caller, NEED_SEARCH, possessed)?;

    let mut last_err = ENOKEY;
    if root.ktype == ktype && root.description.as_str() == description {
        match root.validate() {
            Ok(()) => match check_perm(root, caller, NEED_SEARCH, possessed) {
                Ok(()) => return Ok(root.clone()),
                Err(e) => last_err = e,
            },
            Err(e) => {
                if !(skip_expired && e == EKEYEXPIRED) {
                    last_err = e;
                }
            }
        }
    }

    let mut stack: Vec<(Arc<Key>, u32)> = alloc::vec![(root.clone(), 0u32)];
    let mut visited: Vec<u32> = Vec::new();
    while let Some((ring, depth)) = stack.pop() {
        if visited.contains(&ring.serial) {
            continue;
        }
        visited.push(ring.serial);
        let Some(children) = keyring_children(&ring) else {
            continue;
        };
        for child in children {
            if child.ktype == ktype && child.description.as_str() == description {
                match child.validate() {
                    Ok(()) => match check_perm(&child, caller, NEED_SEARCH, possessed) {
                        Ok(()) => return Ok(child),
                        Err(e) => last_err = e,
                    },
                    Err(e) => {
                        if !(skip_expired && e == EKEYEXPIRED) {
                            last_err = e;
                        }
                    }
                }
            }
            if child.is_keyring()
                && depth + 1 <= KEYRING_SEARCH_MAX_DEPTH
                && have_perm(&child, caller, NEED_SEARCH, possessed)
            {
                stack.push((child, depth + 1));
            }
        }
    }
    Err(last_err)
}

/// Search the caller's process keyrings (thread, process, then session /
/// user-session), Linux `search_process_keyrings`.
fn search_process_keyrings(
    ktype: KeyType,
    description: &str,
    caller: &Caller,
    skip_expired: bool,
) -> Result<Arc<Key>, u64> {
    let roots = caller_roots(caller);
    if roots.is_empty() {
        return Err(EACCES);
    }
    let mut saw_nokey = false;
    let mut last_err: Option<u64> = None;
    for root in roots {
        match search_tree(&root, ktype, description, caller, true, skip_expired) {
            Ok(key) => return Ok(key),
            Err(e) if e == ENOKEY => saw_nokey = true,
            Err(e) => last_err = Some(e),
        }
    }
    if saw_nokey {
        Err(ENOKEY)
    } else {
        Err(last_err.unwrap_or(EACCES))
    }
}

// ===========================================================================
// Process / thread / user keyring slots
// ===========================================================================

fn caller_roots(caller: &Caller) -> Vec<Arc<Key>> {
    let mut roots = Vec::new();
    if let Some(k) = peek_thread_keyring(caller) {
        roots.push(k);
    }
    if let Some(k) = peek_process_keyring(caller) {
        roots.push(k);
    }
    if let Some(k) = peek_session_keyring(caller) {
        roots.push(k);
    } else {
        let user_session = USER_SESSION_KEYRINGS.lock().get(&caller.uid).cloned();
        if let Some(k) = user_session {
            roots.push(k);
        }
    }
    roots
}

fn peek_thread_keyring(caller: &Caller) -> Option<Arc<Key>> {
    let tbl = THREAD_KEYS.lock();
    let entry = tbl.get(&caller.tid)?;
    let owner = entry.thread_weak.upgrade()?;
    if !Arc::ptr_eq(&owner, &caller.thread) {
        return None;
    }
    Some(entry.keyring.clone())
}

fn peek_process_keyring(caller: &Caller) -> Option<Arc<Key>> {
    let tbl = PROCESS_KEYS.lock();
    let entry = tbl.get(&caller.pid)?;
    let owner = entry.proc_weak.upgrade()?;
    if !Arc::ptr_eq(&owner, &caller.process) {
        return None;
    }
    entry.process_keyring.clone()
}

fn peek_session_keyring(caller: &Caller) -> Option<Arc<Key>> {
    let tbl = PROCESS_KEYS.lock();
    let entry = tbl.get(&caller.pid)?;
    let owner = entry.proc_weak.upgrade()?;
    if !Arc::ptr_eq(&owner, &caller.process) {
        return None;
    }
    entry.session_keyring.clone()
}

fn entry_owned_by(entry: &ProcessKeys, process: &Arc<SpinLock<Process>>) -> bool {
    entry
        .proc_weak
        .upgrade()
        .map(|p| Arc::ptr_eq(&p, process))
        .unwrap_or(false)
}

/// Ensure the calling process has a slot. A missing/stale slot inherits the
/// parent's process and session keyrings and request-key default, which is
/// what fork copies in Linux; doing it at first use (there is no fork hook
/// available to this module) is the documented approximation.
fn ensure_process_entry(caller: &Caller) {
    ensure_entry_for(&caller.process, caller.pid, caller.ppid);
}

fn ensure_entry_for(process: &Arc<SpinLock<Process>>, pid: u64, ppid: u64) {
    {
        let tbl = PROCESS_KEYS.lock();
        if let Some(entry) = tbl.get(&pid) {
            if entry_owned_by(entry, process) {
                return;
            }
        }
    }

    // Read the parent's slot without holding a keyring lock while touching
    // the parent Process (lock order: never process.lock under a keyring
    // table lock).
    let (parent_weak, parent_process, parent_session, parent_defl) = {
        let tbl = PROCESS_KEYS.lock();
        match tbl.get(&ppid) {
            Some(entry) => (
                Some(entry.proc_weak.clone()),
                entry.process_keyring.clone(),
                entry.session_keyring.clone(),
                entry.reqkey_defl,
            ),
            None => (None, None, None, KEY_REQKEY_DEFL_DEFAULT),
        }
    };
    let parent_ok = match parent_weak {
        Some(weak) => match weak.upgrade() {
            Some(parent) => parent.lock().pid == ppid,
            None => false,
        },
        None => false,
    };
    let (process_keyring, session_keyring, reqkey_defl) = if parent_ok {
        (parent_process, parent_session, parent_defl)
    } else {
        (None, None, KEY_REQKEY_DEFL_DEFAULT)
    };

    let mut tbl = PROCESS_KEYS.lock();
    match tbl.get(&pid) {
        Some(entry) if entry_owned_by(entry, process) => {}
        _ => {
            tbl.insert(
                pid,
                ProcessKeys {
                    proc_weak: Arc::downgrade(process),
                    process_keyring,
                    session_keyring,
                    reqkey_defl,
                },
            );
        }
    }
}

fn with_process_entry<R>(caller: &Caller, f: impl FnOnce(&mut ProcessKeys) -> R) -> R {
    with_process_entry_for(&caller.process, f)
}

fn with_process_entry_for<R>(
    process: &Arc<SpinLock<Process>>,
    f: impl FnOnce(&mut ProcessKeys) -> R,
) -> R {
    let (pid, ppid) = {
        let p = process.lock();
        (p.pid, p.ppid)
    };
    ensure_entry_for(process, pid, ppid);
    let mut tbl = PROCESS_KEYS.lock();
    if !tbl.contains_key(&pid) {
        tbl.insert(
            pid,
            ProcessKeys {
                proc_weak: Arc::downgrade(process),
                process_keyring: None,
                session_keyring: None,
                reqkey_defl: KEY_REQKEY_DEFL_DEFAULT,
            },
        );
    }
    f(tbl.get_mut(&pid).unwrap())
}

fn process_keyring(caller: &Caller, create: bool) -> Result<Arc<Key>, u64> {
    if let Some(key) = with_process_entry(caller, |e| e.process_keyring.clone()) {
        return Ok(key);
    }
    if !create {
        return Err(ENOKEY);
    }
    let key = new_keyring("_pid", caller.uid, caller.gid, PERM_PROCESS_DEFAULT);
    Ok(with_process_entry(caller, |e| {
        if let Some(current) = e.process_keyring.clone() {
            return current;
        }
        e.process_keyring = Some(key.clone());
        key
    }))
}

fn session_keyring(caller: &Caller, create: bool) -> Arc<Key> {
    if let Some(key) = with_process_entry(caller, |e| e.session_keyring.clone()) {
        return key;
    }
    if create {
        let key = new_keyring("_ses", caller.uid, caller.gid, PERM_SESSION_DEFAULT);
        return with_process_entry(caller, |e| {
            if let Some(current) = e.session_keyring.clone() {
                return current;
            }
            e.session_keyring = Some(key.clone());
            key
        });
    }
    // Linux falls back to the user-session keyring when no session keyring
    // is installed and the caller did not ask for one to be created.
    user_keyrings(caller).1
}

fn thread_keyring(caller: &Caller, create: bool) -> Result<Arc<Key>, u64> {
    // Exec clears the thread keyring in Linux. We cannot hook exec, so an
    // entry recorded under a different image path is treated as pre-exec.
    {
        let mut tbl = THREAD_KEYS.lock();
        let stale = match tbl.get(&caller.tid) {
            Some(entry) => {
                entry.exe_path != caller.exe_path
                    || entry
                        .thread_weak
                        .upgrade()
                        .map(|t| !Arc::ptr_eq(&t, &caller.thread))
                        .unwrap_or(true)
            }
            None => false,
        };
        if stale {
            tbl.remove(&caller.tid);
        }
    }
    {
        let tbl = THREAD_KEYS.lock();
        if let Some(entry) = tbl.get(&caller.tid) {
            if let Some(owner) = entry.thread_weak.upgrade() {
                if Arc::ptr_eq(&owner, &caller.thread) {
                    return Ok(entry.keyring.clone());
                }
            }
        }
    }
    if !create {
        return Err(ENOKEY);
    }
    let key = new_keyring("_tid", caller.uid, caller.gid, PERM_THREAD_DEFAULT);
    let mut tbl = THREAD_KEYS.lock();
    if let Some(entry) = tbl.get(&caller.tid) {
        if entry
            .thread_weak
            .upgrade()
            .map(|t| Arc::ptr_eq(&t, &caller.thread))
            .unwrap_or(false)
            && entry.exe_path == caller.exe_path
        {
            return Ok(entry.keyring.clone());
        }
    }
    tbl.insert(
        caller.tid,
        ThreadKeys {
            thread_weak: Arc::downgrade(&caller.thread),
            keyring: key.clone(),
            exe_path: caller.exe_path.clone(),
        },
    );
    Ok(key)
}

/// The calling process's user and user-session keyrings, created on demand
/// (Linux `look_up_user_keyrings`). The user keyring is linked into the
/// user-session keyring once, as Linux does.
fn user_keyrings(caller: &Caller) -> (Arc<Key>, Arc<Key>) {
    let uid = caller.uid;
    let user = {
        let mut tbl = USER_KEYRINGS.lock();
        match tbl.get(&uid) {
            Some(key) => key.clone(),
            None => {
                let key = new_keyring(&format!("_uid.{}", uid), uid, INVALID_GID, PERM_UID_DEFAULT);
                tbl.insert(uid, key.clone());
                key
            }
        }
    };
    let user_session = {
        let mut tbl = USER_SESSION_KEYRINGS.lock();
        match tbl.get(&uid) {
            Some(key) => key.clone(),
            None => {
                let key = new_keyring(
                    &format!("_uid_ses.{}", uid),
                    uid,
                    INVALID_GID,
                    PERM_UID_DEFAULT,
                );
                tbl.insert(uid, key.clone());
                key
            }
        }
    };
    let _ = keyring_link_internal(&user_session, user.clone());
    (user, user_session)
}

/// Find a named keyring (Linux `find_keyring_by_name`): published keyrings
/// only (dot-prefixed names are not published), not revoked, and granting
/// Search permission to the caller.
fn find_keyring_by_name(name: &str, caller: &Caller) -> Option<Arc<Key>> {
    let candidates: Vec<Arc<Key>> = {
        let reg = KEYS.lock();
        reg.values()
            .filter(|k| {
                k.is_keyring() && k.description.as_str() == name && !k.description.starts_with('.')
            })
            .cloned()
            .collect()
    };
    for key in candidates {
        if key.flags() & FLAG_REVOKED != 0 {
            continue;
        }
        if have_perm(&key, caller, NEED_SEARCH, false) {
            return Some(key);
        }
    }
    None
}

// ===========================================================================
// Serial-number resolution (Linux lookup_user_key)
// ===========================================================================

/// Resolve a `key_serial_t` (special negative ID or positive serial) to a
/// key. Returns the key and whether the reference is possessed: true for
/// every KEY_SPEC_* keyring (Linux's `make_key_ref(..., 1)`), and for a
/// serial that is reachable from the caller's process keyrings (Linux's
/// possession search, which deliberately ignores key state).
pub fn resolve(id: i32, create: bool, caller: &Caller) -> Result<(Arc<Key>, bool), u64> {
    resolve_inner(id, create, caller, true)
}

/// `resolve` without `key_validate`. Used where Linux passes
/// `KEY_LOOKUP_PARTIAL` + a deferred or unlink permission: `KEYCTL_READ`
/// validates inside the read op, and `KEYCTL_UNLINK` must succeed on a
/// revoked key (it only touches the keyring link).
pub fn resolve_deferred(id: i32, create: bool, caller: &Caller) -> Result<(Arc<Key>, bool), u64> {
    resolve_inner(id, create, caller, false)
}

fn resolve_inner(
    id: i32,
    create: bool,
    caller: &Caller,
    validate: bool,
) -> Result<(Arc<Key>, bool), u64> {
    let (key, possessed) = match id {
        KEY_SPEC_THREAD_KEYRING => (thread_keyring(caller, create)?, true),
        KEY_SPEC_PROCESS_KEYRING => (process_keyring(caller, create)?, true),
        KEY_SPEC_SESSION_KEYRING => (session_keyring(caller, create), true),
        KEY_SPEC_USER_KEYRING => (user_keyrings(caller).0, true),
        KEY_SPEC_USER_SESSION_KEYRING => (user_keyrings(caller).1, true),
        // Linux: "group keyrings are not yet supported" -> EINVAL.
        KEY_SPEC_GROUP_KEYRING => return Err(EINVAL),
        // No request-key upcall exists, so there is never an auth key or
        // a requestor keyring.
        KEY_SPEC_REQKEY_AUTH_KEY => return Err(ENOKEY),
        KEY_SPEC_REQUESTOR_KEYRING => return Err(ENOKEY),
        id if id < 0 => return Err(EINVAL),
        serial => {
            let key = lookup_serial(serial).ok_or(ENOKEY)?;
            let possessed = possesses(serial as u32, caller);
            (key, possessed)
        }
    };
    if validate {
        key.validate()?;
    }
    Ok((key, possessed))
}

/// Resolve plus a permission check, the shape almost every keyctl op uses.
pub fn resolve_checked(
    id: i32,
    create: bool,
    caller: &Caller,
    need: u32,
) -> Result<(Arc<Key>, bool), u64> {
    let (key, possessed) = resolve(id, create, caller)?;
    check_perm(&key, caller, need, possessed)?;
    Ok((key, possessed))
}

// ===========================================================================
// Reading a key
// ===========================================================================

/// Linux `keyring_read`/`user_read`: returns the total payload length and
/// copies at most `out.len()` bytes into `out`.
pub fn read_key(key: &Key, out: Option<&mut [u8]>) -> Result<usize, u64> {
    key.validate()?;
    // "logon" keys have no read op in Linux: the payload is write-only.
    if key.ktype == KeyType::Logon {
        return Err(EOPNOTSUPP);
    }
    let guard = key.payload.lock();
    match &*guard {
        Payload::User(data) => {
            let total = data.len();
            if let Some(buf) = out {
                let n = buf.len().min(total);
                buf[..n].copy_from_slice(&data[..n]);
            }
            Ok(total)
        }
        Payload::Keyring(map) => {
            let total = map.len() * 4;
            if let Some(buf) = out {
                if buf.len() % 4 != 0 {
                    return Err(EINVAL);
                }
                let mut off = 0;
                for serial in map.keys() {
                    if off + 4 > buf.len() {
                        break;
                    }
                    buf[off..off + 4].copy_from_slice(&serial.to_ne_bytes());
                    off += 4;
                }
            }
            Ok(total)
        }
        Payload::Revoked => Err(EKEYREVOKED),
    }
}

/// Replace a `user` key's payload (Linux `key_update` + `user_update`).
pub fn update_user_key(key: &Key, data: Vec<u8>) -> Result<(), u64> {
    let mut guard = key.payload.lock();
    match &mut *guard {
        Payload::User(current) => {
            // user_preparse runs after key_update's type check in Linux.
            if data.is_empty() || data.len() > USER_KEY_MAX_PAYLOAD {
                return Err(EINVAL);
            }
            *current = data;
            // user_update() resets expiry to the preparse value (no expiry).
            key.expiry_ms.store(0, Ordering::Relaxed);
            Ok(())
        }
        Payload::Keyring(_) => Err(EOPNOTSUPP),
        Payload::Revoked => Err(EKEYREVOKED),
    }
}

/// Erase a key's payload on revoke (Linux `user_revoke`/`keyring_revoke`).
pub fn revoke_key(key: &Key) {
    key.flags.fetch_or(FLAG_REVOKED, Ordering::Relaxed);
    let mut guard = key.payload.lock();
    match &mut *guard {
        Payload::User(_) => *guard = Payload::Revoked,
        Payload::Keyring(map) => map.clear(),
        Payload::Revoked => {}
    }
}

pub fn invalidate_key(key: &Key) {
    key.flags.fetch_or(FLAG_INVALIDATED, Ordering::Relaxed);
}

// ===========================================================================
// Lazy lifecycle: inheritance of dead entries
// ===========================================================================

/// Periodic housekeeping, run at syscall entry: releases keyrings owned by
/// exited processes/threads and garbage-collects links to invalidated keys.
/// Linux does this from the key garbage collector; without exit hooks this
/// is the closest equivalent, and the deviation (an exited process's
/// keyrings live until the next sweep) is documented in the report.
pub fn sweep() {
    let tick = SWEEP_TICKS.fetch_add(1, Ordering::Relaxed);
    if tick % 32 != 0 {
        return;
    }

    // Thread entries: the Weak identity is the liveness test.
    {
        let mut tbl = THREAD_KEYS.lock();
        tbl.retain(|_, entry| entry.thread_weak.strong_count() > 0);
    }

    // Process entries: drop zombies and dead identities. Liveness checks
    // happen with no keyring lock held (PROCESS_TABLE and process.lock are
    // both off-limits under one of our locks).
    let candidates: Vec<(u64, Weak<SpinLock<Process>>)> = {
        let tbl = PROCESS_KEYS.lock();
        tbl.iter()
            .map(|(pid, e)| (*pid, e.proc_weak.clone()))
            .collect()
    };
    let mut dead: Vec<(u64, Weak<SpinLock<Process>>)> = Vec::new();
    for (pid, weak) in candidates {
        match weak.upgrade() {
            None => dead.push((pid, weak)),
            Some(process) => {
                let in_table = {
                    let table = crate::tasks::PROCESS_TABLE.lock();
                    table
                        .get(&pid)
                        .map(|current| Arc::ptr_eq(current, &process))
                        .unwrap_or(false)
                };
                if in_table && process.lock().status == ProcessStatus::Zombie {
                    dead.push((pid, weak));
                }
            }
        }
    }
    if !dead.is_empty() {
        let mut tbl = PROCESS_KEYS.lock();
        for (pid, weak) in dead {
            let same = tbl
                .get(&pid)
                .map(|entry| Weak::ptr_eq(&entry.proc_weak, &weak))
                .unwrap_or(false);
            if same {
                tbl.remove(&pid);
            }
        }
    }

    // Keyring GC: drop links to invalidated keys, as Linux's key GC does.
    let keyrings: Vec<Arc<Key>> = {
        let reg = KEYS.lock();
        reg.values().filter(|k| k.is_keyring()).cloned().collect()
    };
    for keyring in keyrings {
        let mut guard = keyring.payload.lock();
        if let Payload::Keyring(map) = &mut *guard {
            map.retain(|_, key| key.flags() & FLAG_INVALIDATED == 0);
        }
    }

    // Registry GC last: everything the sweep released above has had its
    // external references dropped by now, so a key with only the registry's
    // own reference is garbage (Linux's delayed key GC).
    {
        let mut reg = KEYS.lock();
        reg.retain(|_, key| Arc::strong_count(key) > 1);
    }
}
