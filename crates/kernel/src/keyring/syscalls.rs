//! `add_key(2)`, `request_key(2)` and `keyctl(2)` entry points.
//!
//! Every handler follows the same shape as the rest of
//! `arch/x86_64/syscalls`: arguments arrive raw from the dispatcher, user
//! pointers are copied with the fixup-capable uaccess helpers, and the
//! return value is either a non-negative result or a two's-complement
//! negative errno.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::*;
use crate::memory::space::read_user_cstring;
use crate::memory::uaccess;
use crate::tasks::ProcessStatus;

fn current_caller() -> Result<Caller, u64> {
    Caller::current().ok_or(EPERM)
}

/// Linux `key_get_type_from_user`: 1..=31 bytes, no leading dot.
fn read_type(ptr: u64) -> Result<String, u64> {
    let name = read_user_cstring(ptr).ok_or(EFAULT)?;
    if name.is_empty() || name.len() >= KEY_MAX_TYPE_SIZE {
        return Err(EINVAL);
    }
    if name.starts_with('.') {
        return Err(EPERM);
    }
    Ok(name)
}

/// A required description string (request_key, keyctl search): the pointer
/// may not be NULL, but the string may be empty (Linux only rejects it where
/// a key is actually allocated).
fn read_description(ptr: u64) -> Result<String, u64> {
    if ptr == 0 {
        return Err(EFAULT);
    }
    let description = read_user_cstring(ptr).ok_or(EFAULT)?;
    if description.len() >= KEY_MAX_DESC_SIZE {
        return Err(ENAMETOOLONG);
    }
    Ok(description)
}

/// `add_key`'s optional description: NULL or "" both mean "none".
fn read_description_optional(ptr: u64) -> Result<Option<String>, u64> {
    if ptr == 0 {
        return Ok(None);
    }
    let description = read_user_cstring(ptr).ok_or(EFAULT)?;
    if description.len() >= KEY_MAX_DESC_SIZE {
        return Err(ENAMETOOLONG);
    }
    if description.is_empty() {
        Ok(None)
    } else {
        Ok(Some(description))
    }
}

fn copy_user_payload(ptr: u64, len: usize) -> Result<Vec<u8>, u64> {
    let mut buf = alloc::vec![0u8; len];
    uaccess::copy_from_user(&mut buf, ptr).map_err(|_| EFAULT)?;
    Ok(buf)
}

fn copy_out(ptr: u64, bytes: &[u8]) -> Result<(), u64> {
    uaccess::copy_to_user(ptr, bytes).map_err(|_| EFAULT)
}

// ===========================================================================
// add_key(2)
// ===========================================================================

pub fn sys_add_key(
    type_ptr: u64,
    desc_ptr: u64,
    payload_ptr: u64,
    plen: usize,
    ringid: i32,
) -> u64 {
    sweep();
    match add_key_impl(type_ptr, desc_ptr, payload_ptr, plen, ringid) {
        Ok(serial) => serial as u64,
        Err(e) => e,
    }
}

fn add_key_impl(
    type_ptr: u64,
    desc_ptr: u64,
    payload_ptr: u64,
    plen: usize,
    ringid: i32,
) -> Result<u32, u64> {
    if plen > ADD_KEY_MAX_PAYLOAD {
        return Err(EINVAL);
    }
    let type_name = read_type(type_ptr)?;
    let description = read_description_optional(desc_ptr)?;
    if let Some(desc) = &description {
        if desc.starts_with('.') && type_name.starts_with("keyring") {
            return Err(EPERM);
        }
    }
    // Pull the payload in before touching any keyring state, as Linux does.
    let payload = if plen > 0 {
        Some(copy_user_payload(payload_ptr, plen)?)
    } else {
        None
    };

    let caller = current_caller()?;
    let (ring, ring_possessed) = resolve(ringid, true, &caller)?;
    check_perm(&ring, &caller, NEED_WRITE, ring_possessed)?;

    let ktype = KeyType::from_name(&type_name).ok_or(ENODEV)?;
    if !ring.is_keyring() {
        return Err(ENOTDIR);
    }
    let desc = description.ok_or(EINVAL)?;

    // Type-specific payload validation (Linux preparse).
    let prepared = match ktype {
        KeyType::Keyring => {
            if plen != 0 {
                return Err(EINVAL);
            }
            Payload::Keyring(BTreeMap::new())
        }
        KeyType::User | KeyType::Logon => {
            let data = payload.unwrap_or_default();
            if data.is_empty() || data.len() > USER_KEY_MAX_PAYLOAD {
                return Err(EINVAL);
            }
            if ktype == KeyType::Logon {
                // logon_vet_description: a "qualified" description with a
                // colon that is not the first character.
                match desc.find(':') {
                    None | Some(0) => return Err(EINVAL),
                    Some(_) => {}
                }
            }
            Payload::User(data)
        }
    };

    // key_create_or_update: an updatable key of the same type+description in
    // the destination keyring is updated in place instead of duplicated.
    if let Some(existing) = keyring_find_for_update(&ring, ktype, &desc) {
        if let Payload::User(data) = &prepared {
            check_perm(&existing, &caller, NEED_WRITE, ring_possessed)?;
            update_user_key(&existing, data.clone())?;
            return Ok(existing.serial);
        }
        // Keyrings have no update op: fall through and replace the link.
    }

    let key = new_key(
        ktype,
        desc,
        caller.fsuid,
        caller.fsgid,
        default_new_perm(ktype),
        prepared,
    );
    keyring_link_internal(&ring, key.clone())?;
    Ok(key.serial)
}

// ===========================================================================
// request_key(2)
// ===========================================================================

pub fn sys_request_key(type_ptr: u64, desc_ptr: u64, callout_ptr: u64, destringid: i32) -> u64 {
    sweep();
    match request_key_impl(type_ptr, desc_ptr, callout_ptr, destringid) {
        Ok(serial) => serial as u64,
        Err(e) => e,
    }
}

fn request_key_impl(
    type_ptr: u64,
    desc_ptr: u64,
    callout_ptr: u64,
    destringid: i32,
) -> Result<u32, u64> {
    let type_name = read_type(type_ptr)?;
    let description = read_description(desc_ptr)?;
    let callout = if callout_ptr != 0 {
        Some(read_description(callout_ptr)?)
    } else {
        None
    };

    let caller = current_caller()?;
    let dest = if destringid != 0 {
        let (ring, possessed) = resolve(destringid, true, &caller)?;
        check_perm(&ring, &caller, NEED_WRITE, possessed)?;
        Some(ring)
    } else {
        None
    };

    // key_type_lookup itself returns -ENOKEY for an unregistered type;
    // only add_key maps that to ENODEV.
    let ktype = KeyType::from_name(&type_name).ok_or(ENOKEY)?;

    // request_key searches the process keyrings and skips expired keys
    // (KEYRING_SEARCH_SKIP_EXPIRED) rather than failing on them.
    match search_process_keyrings(ktype, &description, &caller, true) {
        Ok(key) => {
            if let Some(dest) = dest {
                check_perm(&key, &caller, NEED_LINK, true)?;
                keyring_link_internal(&dest, key.clone())?;
            }
            Ok(key.serial)
        }
        Err(e) => {
            // With callout_info Linux asks /sbin/request-key to construct
            // the key; this kernel has no usermode-helper exec for that, so
            // the honest result is what request_key returns when the
            // construction fails.
            if callout.is_some() {
                Err(ENOKEY)
            } else {
                Err(e)
            }
        }
    }
}

// ===========================================================================
// keyctl(2)
// ===========================================================================

pub fn sys_keyctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> u64 {
    sweep();
    let caller = match current_caller() {
        Ok(c) => c,
        Err(e) => return e,
    };
    let result = match option {
        KEYCTL_GET_KEYRING_ID => keyctl_get_keyring_id(&caller, arg2 as i32, arg3 as i32),
        KEYCTL_JOIN_SESSION_KEYRING => keyctl_join_session_keyring(&caller, arg2),
        KEYCTL_UPDATE => keyctl_update(&caller, arg2 as i32, arg3, arg4),
        KEYCTL_REVOKE => keyctl_revoke(&caller, arg2 as i32),
        KEYCTL_CHOWN => keyctl_chown(&caller, arg2 as i32, arg3, arg4),
        KEYCTL_SETPERM => keyctl_setperm(&caller, arg2 as i32, arg3),
        KEYCTL_DESCRIBE => keyctl_describe(&caller, arg2 as i32, arg3, arg4),
        KEYCTL_CLEAR => keyctl_clear(&caller, arg2 as i32),
        KEYCTL_LINK => keyctl_link(&caller, arg2 as i32, arg3 as i32),
        KEYCTL_UNLINK => keyctl_unlink(&caller, arg2 as i32, arg3 as i32),
        KEYCTL_SEARCH => keyctl_search(&caller, arg2 as i32, arg3, arg4, arg5 as i32),
        KEYCTL_READ => keyctl_read(&caller, arg2 as i32, arg3, arg4),
        KEYCTL_INSTANTIATE => keyctl_instantiate(arg3, arg4),
        KEYCTL_NEGATE => keyctl_negate(arg3),
        KEYCTL_SET_REQKEY_KEYRING => keyctl_set_reqkey_keyring(&caller, arg2),
        KEYCTL_SET_TIMEOUT => keyctl_set_timeout(&caller, arg2 as i32, arg3),
        KEYCTL_ASSUME_AUTHORITY => keyctl_assume_authority(arg2 as i32),
        KEYCTL_GET_SECURITY => keyctl_get_security(&caller, arg2 as i32, arg3, arg4),
        KEYCTL_SESSION_TO_PARENT => keyctl_session_to_parent(&caller),
        KEYCTL_REJECT => keyctl_reject(arg4),
        KEYCTL_INSTANTIATE_IOV => keyctl_instantiate_iov(),
        KEYCTL_INVALIDATE => keyctl_invalidate(&caller, arg2 as i32),
        KEYCTL_GET_PERSISTENT => Err(EOPNOTSUPP),
        KEYCTL_DH_COMPUTE => keyctl_dh_compute(&caller, arg2, arg4),
        KEYCTL_PKEY_QUERY => keyctl_pkey_query(&caller, arg2 as i32, arg3),
        KEYCTL_PKEY_ENCRYPT | KEYCTL_PKEY_DECRYPT | KEYCTL_PKEY_SIGN | KEYCTL_PKEY_VERIFY => {
            keyctl_pkey_op(&caller, arg2)
        }
        KEYCTL_RESTRICT_KEYRING => keyctl_restrict_keyring(&caller, arg2 as i32, arg3, arg4),
        KEYCTL_MOVE => keyctl_move(&caller, arg2 as i32, arg3 as i32, arg4 as i32, arg5),
        KEYCTL_CAPABILITIES => keyctl_capabilities(arg2, arg3),
        KEYCTL_WATCH_KEY => keyctl_watch_key(&caller, arg2 as i32),
        _ => Err(EOPNOTSUPP),
    };
    match result {
        Ok(value) => value,
        Err(e) => e,
    }
}

fn keyctl_get_keyring_id(caller: &Caller, id: i32, create: i32) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, create != 0, caller)?;
    check_perm(&key, caller, NEED_SEARCH, possessed)?;
    Ok(key.serial as u64)
}

fn keyctl_join_session_keyring(caller: &Caller, name_ptr: u64) -> Result<u64, u64> {
    let name = if name_ptr != 0 {
        let name = read_user_cstring(name_ptr).ok_or(EFAULT)?;
        if name.len() >= KEY_MAX_DESC_SIZE {
            return Err(ENAMETOOLONG);
        }
        if name.starts_with('.') {
            return Err(EPERM);
        }
        Some(name)
    } else {
        None
    };

    let keyring = match name {
        // Anonymous session keyring: always a fresh one.
        None => new_keyring("_ses", caller.uid, caller.gid, PERM_SESSION_DEFAULT),
        Some(name) => match find_keyring_by_name(&name, caller) {
            Some(existing) => {
                // Linux returns 0 when the "new" keyring is already current.
                let current = peek_session_keyring(caller);
                if current.map(|c| Arc::ptr_eq(&c, &existing)).unwrap_or(false) {
                    return Ok(0);
                }
                existing
            }
            None => new_keyring(&name, caller.uid, caller.gid, PERM_JOIN_DEFAULT),
        },
    };
    let serial = keyring.serial;
    with_process_entry(caller, |entry| entry.session_keyring = Some(keyring));
    Ok(serial as u64)
}

fn keyctl_update(caller: &Caller, id: i32, payload_ptr: u64, plen: u64) -> Result<u64, u64> {
    let plen = plen as usize;
    if plen > UPDATE_MAX_PAYLOAD {
        return Err(EINVAL);
    }
    let data = if plen > 0 {
        copy_user_payload(payload_ptr, plen)?
    } else {
        Vec::new()
    };
    let (key, possessed) = resolve(id, false, caller)?;
    check_perm(&key, caller, NEED_WRITE, possessed)?;
    update_user_key(&key, data)?;
    Ok(0)
}

fn keyctl_revoke(caller: &Caller, id: i32) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, false, caller)?;
    if !have_perm(&key, caller, NEED_WRITE, possessed) {
        check_perm(&key, caller, NEED_SETATTR, possessed)?;
    }
    revoke_key(&key);
    Ok(0)
}

fn keyctl_chown(caller: &Caller, id: i32, user: u64, group: u64) -> Result<u64, u64> {
    let user = user as u32;
    let group = group as u32;
    // Linux: both -1 is a successful no-op (keyctl_chown_key initialises
    // ret = 0 before the "nothing to change" early exit).
    if user == u32::MAX && group == u32::MAX {
        return Ok(0);
    }
    let (key, possessed) = resolve(id, true, caller)?;
    check_perm(&key, caller, NEED_SETATTR, possessed)?;

    let mut privileged = false;
    if user != u32::MAX && user != key.uid() {
        privileged = true;
    }
    if group != u32::MAX
        && group != key.gid()
        && group != caller.fsgid
        && group != caller.egid
        && !caller.groups.contains(&group)
    {
        privileged = true;
    }
    if privileged && caller.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
        return Err(EACCES);
    }

    if user != u32::MAX {
        key.uid.store(user, Ordering::Relaxed);
    }
    if group != u32::MAX {
        key.gid.store(group, Ordering::Relaxed);
    }
    Ok(0)
}

fn keyctl_setperm(caller: &Caller, id: i32, perm: u64) -> Result<u64, u64> {
    let perm = perm as u32;
    if perm & !KEY_ALL_PERM != 0 {
        return Err(EINVAL);
    }
    let (key, possessed) = resolve(id, true, caller)?;
    check_perm(&key, caller, NEED_SETATTR, possessed)?;
    if key.uid() == caller.fsuid || caller.cap_effective & crate::fs::perm::CAP_SYS_ADMIN != 0 {
        key.perm.store(perm, Ordering::Relaxed);
        Ok(0)
    } else {
        Err(EACCES)
    }
}

fn keyctl_describe(caller: &Caller, id: i32, buffer: u64, buflen: u64) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, false, caller)?;
    check_perm(&key, caller, NEED_VIEW, possessed)?;

    let gid = if key.gid() == INVALID_GID {
        65534
    } else {
        key.gid()
    };
    let info = alloc::format!(
        "{};{};{};{:08x};",
        key.ktype.name(),
        key.uid(),
        gid,
        key.perm()
    );
    let total = info.len() + key.description.len() + 1;
    if buffer != 0 && buflen as usize >= total {
        copy_out(buffer, info.as_bytes())?;
        copy_out(buffer + info.len() as u64, key.description.as_bytes())?;
        copy_out(buffer + (info.len() + key.description.len()) as u64, &[0u8])?;
    }
    Ok(total as u64)
}

fn keyctl_clear(caller: &Caller, id: i32) -> Result<u64, u64> {
    let (keyring, possessed) = resolve(id, true, caller)?;
    check_perm(&keyring, caller, NEED_WRITE, possessed)?;
    keyring_clear(&keyring)?;
    Ok(0)
}

fn keyctl_link(caller: &Caller, id: i32, ringid: i32) -> Result<u64, u64> {
    let (keyring, ring_possessed) = resolve(ringid, true, caller)?;
    check_perm(&keyring, caller, NEED_WRITE, ring_possessed)?;
    let (key, key_possessed) = resolve(id, true, caller)?;
    check_perm(&key, caller, NEED_LINK, key_possessed)?;
    keyring_link_internal(&keyring, key)?;
    Ok(0)
}

fn keyctl_unlink(caller: &Caller, id: i32, ringid: i32) -> Result<u64, u64> {
    let (keyring, ring_possessed) = resolve(ringid, false, caller)?;
    check_perm(&keyring, caller, NEED_WRITE, ring_possessed)?;
    // KEY_NEED_UNLINK: no permission on the key itself is required, and
    // Linux skips key validation for this need (a revoked key unlinks).
    let (key, _) = resolve_deferred(id, false, caller)?;
    keyring_unlink(&keyring, &key)?;
    Ok(0)
}

fn keyctl_search(
    caller: &Caller,
    ringid: i32,
    type_ptr: u64,
    desc_ptr: u64,
    destringid: i32,
) -> Result<u64, u64> {
    let type_name = read_type(type_ptr)?;
    let description = read_description(desc_ptr)?;

    let (keyring, ring_possessed) = resolve(ringid, false, caller)?;
    check_perm(&keyring, caller, NEED_SEARCH, ring_possessed)?;

    let dest = if destringid != 0 {
        let (ring, possessed) = resolve(destringid, true, caller)?;
        check_perm(&ring, caller, NEED_WRITE, possessed)?;
        Some(ring)
    } else {
        None
    };

    let ktype = KeyType::from_name(&type_name).ok_or(ENOKEY)?;
    let found = search_tree(&keyring, ktype, &description, caller, ring_possessed, false)?;
    if let Some(dest) = dest {
        check_perm(&found, caller, NEED_LINK, true)?;
        keyring_link_internal(&dest, found.clone())?;
    }
    Ok(found.serial as u64)
}

fn keyctl_read(caller: &Caller, id: i32, buffer: u64, buflen: u64) -> Result<u64, u64> {
    // KEY_DEFER_PERM_CHECK: validation and permission are handled below,
    // inside the read, exactly as keyctl_read_key does.
    let (key, possessed) = resolve_deferred(id, false, caller)?;
    // Linux: direct READ permission, or the key is possessed and therefore
    // readable through the search path.
    if !have_perm(&key, caller, NEED_READ, possessed) && !possessed {
        return Err(EACCES);
    }
    // keyring_read refuses a buffer whose length is not a whole number of
    // key serials, before looking at the ring's contents.
    if key.is_keyring() && buffer != 0 && buflen % 4 != 0 {
        return Err(EINVAL);
    }

    let total = read_key(&key, None)?;
    if buffer == 0 || buflen == 0 {
        return Ok(total as u64);
    }
    let n = total.min(buflen as usize);
    let mut tmp = alloc::vec![0u8; n];
    let copied = read_key(&key, Some(&mut tmp))?.min(n);
    copy_out(buffer, &tmp[..copied])?;
    Ok(total as u64)
}

fn keyctl_set_reqkey_keyring(caller: &Caller, defl: u64) -> Result<u64, u64> {
    let defl = defl as i32;
    let old = with_process_entry(caller, |entry| entry.reqkey_defl);
    if defl == KEY_REQKEY_DEFL_NO_CHANGE {
        return Ok(old as u64);
    }
    match defl {
        KEY_REQKEY_DEFL_DEFAULT
        | KEY_REQKEY_DEFL_SESSION_KEYRING
        | KEY_REQKEY_DEFL_USER_KEYRING
        | KEY_REQKEY_DEFL_USER_SESSION_KEYRING
        | KEY_REQKEY_DEFL_REQUESTOR_KEYRING => {}
        KEY_REQKEY_DEFL_THREAD_KEYRING => {
            thread_keyring(caller, true)?;
        }
        KEY_REQKEY_DEFL_PROCESS_KEYRING => {
            process_keyring(caller, true)?;
        }
        _ => return Err(EINVAL),
    }
    with_process_entry(caller, |entry| entry.reqkey_defl = defl);
    Ok(old as u64)
}

fn keyctl_set_timeout(caller: &Caller, id: i32, timeout: u64) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, true, caller)?;
    check_perm(&key, caller, NEED_SETATTR, possessed)?;
    if timeout == 0 {
        key.expiry_ms.store(0, Ordering::Relaxed);
    } else {
        let ms = timeout.saturating_mul(1000);
        key.expiry_ms
            .store(now_ms().saturating_add(ms), Ordering::Relaxed);
    }
    Ok(0)
}

fn keyctl_assume_authority(id: i32) -> Result<u64, u64> {
    if id < 0 {
        return Err(EINVAL);
    }
    if id == 0 {
        // Clearing an authority that was never assumed is a no-op.
        return Ok(0);
    }
    // No request-key auth key can exist without the request-key upcall.
    Err(ENOKEY)
}

fn keyctl_get_security(caller: &Caller, id: i32, buffer: u64, buflen: u64) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, false, caller)?;
    check_perm(&key, caller, NEED_VIEW, possessed)?;
    // No LSM labels: Linux returns the empty string (length 1 including NUL).
    if buffer != 0 && buflen > 0 {
        copy_out(buffer, &[0u8])?;
    }
    Ok(1)
}

fn keyctl_session_to_parent(caller: &Caller) -> Result<u64, u64> {
    let (keyring, possessed) = resolve(KEY_SPEC_SESSION_KEYRING, false, caller)?;
    check_perm(&keyring, caller, NEED_LINK, possessed)?;
    if keyring.uid() != caller.euid {
        return Err(EACCES);
    }

    let parent = {
        let table = crate::tasks::PROCESS_TABLE.lock();
        table.get(&caller.ppid).cloned()
    };
    let parent = parent.ok_or(EPERM)?;
    if caller.ppid <= 1 {
        return Err(EPERM);
    }
    {
        let p = parent.lock();
        if p.threads_count != 1
            || p.status == ProcessStatus::Zombie
            || p.uid != caller.euid
            || p.euid != caller.euid
            || p.suid != caller.euid
            || p.gid != caller.egid
            || p.egid != caller.egid
            || p.sgid != caller.egid
        {
            return Err(EPERM);
        }
    }

    let same = with_process_entry_for(&parent, |entry| {
        entry
            .session_keyring
            .as_ref()
            .map(|current| Arc::ptr_eq(current, &keyring))
            .unwrap_or(false)
    });
    if same {
        return Ok(0);
    }
    with_process_entry_for(&parent, |entry| entry.session_keyring = Some(keyring));
    Ok(0)
}

fn keyctl_reject(error: u64) -> Result<u64, u64> {
    let error = error as u32;
    // Linux rejects non-errno values and the internal restart codes.
    if error == 0 || error >= 4095 || error == 512 || error == 513 || error == 514 || error == 516 {
        return Err(EINVAL);
    }
    // No instantiation authority is ever held.
    Err(EPERM)
}

fn keyctl_instantiate(payload: u64, plen: u64) -> Result<u64, u64> {
    if plen as usize > ADD_KEY_MAX_PAYLOAD {
        return Err(EINVAL);
    }
    let _ = payload;
    Err(EPERM)
}

fn keyctl_negate(timeout: u64) -> Result<u64, u64> {
    let _ = timeout;
    Err(EPERM)
}

fn keyctl_instantiate_iov() -> Result<u64, u64> {
    Err(EPERM)
}

fn keyctl_invalidate(caller: &Caller, id: i32) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, false, caller)?;
    check_perm(&key, caller, NEED_SEARCH, possessed)?;
    invalidate_key(&key);
    Ok(0)
}

fn keyctl_move(caller: &Caller, id: i32, from_id: i32, to_id: i32, flags: u64) -> Result<u64, u64> {
    let flags = flags as u32;
    if flags & !KEYCTL_MOVE_EXCL != 0 {
        return Err(EINVAL);
    }
    let (key, key_possessed) = resolve(id, true, caller)?;
    check_perm(&key, caller, NEED_LINK, key_possessed)?;
    let (from, from_possessed) = resolve(from_id, false, caller)?;
    check_perm(&from, caller, NEED_WRITE, from_possessed)?;
    let (to, to_possessed) = resolve(to_id, true, caller)?;
    check_perm(&to, caller, NEED_WRITE, to_possessed)?;
    keyring_move(key, &from, &to, flags & KEYCTL_MOVE_EXCL != 0)?;
    Ok(0)
}

fn keyctl_capabilities(buffer: u64, buflen: u64) -> Result<u64, u64> {
    // Advertised: the ops that really work. No persistent keyrings, DH,
    // public-key crypto, big keys or key notifications on this kernel.
    let caps: [u8; 2] = [
        KEYCTL_CAPS0_CAPABILITIES
            | KEYCTL_CAPS0_INVALIDATE
            | KEYCTL_CAPS0_RESTRICT_KEYRING
            | KEYCTL_CAPS0_MOVE,
        0,
    ];
    let buflen = buflen as usize;
    if buflen > 0 {
        let n = buflen.min(caps.len());
        copy_out(buffer, &caps[..n])?;
        if buflen > n {
            let zeros = alloc::vec![0u8; buflen - n];
            copy_out(buffer + n as u64, &zeros)?;
        }
    }
    Ok(caps.len() as u64)
}

fn keyctl_restrict_keyring(
    caller: &Caller,
    id: i32,
    type_ptr: u64,
    restriction_ptr: u64,
) -> Result<u64, u64> {
    let (keyring, possessed) = resolve(id, false, caller)?;
    check_perm(&keyring, caller, NEED_SETATTR, possessed)?;
    if !keyring.is_keyring() {
        return Err(ENOTDIR);
    }

    if type_ptr != 0 {
        // Named restrictions come from the key type's lookup_restriction;
        // neither supported type has one.
        if restriction_ptr == 0 {
            return Err(EINVAL);
        }
        let type_name = read_type(type_ptr)?;
        // Upstream copies the restriction string before asking the type to
        // interpret it, so a bad pointer is EFAULT even for a type that has
        // no restriction support.
        let _restriction = read_user_cstring(restriction_ptr).ok_or(EFAULT)?;
        return match KeyType::from_name(&type_name) {
            Some(_) => Err(ENOENT),
            None => Err(ENOKEY),
        };
    }
    if restriction_ptr != 0 {
        return Err(EINVAL);
    }
    // NULL type: reject every future link.
    let _serialise = KEYRING_LINK.lock();
    if keyring.restriction.load(Ordering::Relaxed) != 0 {
        return Err(EEXIST);
    }
    keyring.restriction.store(1, Ordering::Relaxed);
    Ok(0)
}

fn keyctl_watch_key(caller: &Caller, id: i32) -> Result<u64, u64> {
    let (key, possessed) = resolve(id, false, caller)?;
    check_perm(&key, caller, NEED_VIEW, possessed)?;
    // No watch queue / key notification support.
    Err(EOPNOTSUPP)
}

fn keyctl_dh_compute(caller: &Caller, params_ptr: u64, _outlen: u64) -> Result<u64, u64> {
    // struct keyctl_dh_params { s32 priv; s32 prime; s32 base; }
    let mut raw = [0u8; 12];
    uaccess::copy_from_user(&mut raw, params_ptr).map_err(|_| EFAULT)?;
    let priv_id = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let (key, possessed) = resolve(priv_id, false, caller)?;
    check_perm(&key, caller, NEED_READ, possessed)?;
    // No Diffie-Hellman support in any key type.
    Err(EOPNOTSUPP)
}

fn keyctl_pkey_query(caller: &Caller, id: i32, type_ptr: u64) -> Result<u64, u64> {
    if type_ptr != 0 {
        return Err(EINVAL);
    }
    let (key, possessed) = resolve(id, false, caller)?;
    check_perm(&key, caller, NEED_SEARCH, possessed)?;
    Err(EOPNOTSUPP)
}

fn keyctl_pkey_op(caller: &Caller, params_ptr: u64) -> Result<u64, u64> {
    // struct keyctl_pkey_params { s32 key_id; u32 in_len; ... }
    let mut raw = [0u8; 8];
    uaccess::copy_from_user(&mut raw, params_ptr).map_err(|_| EFAULT)?;
    let key_id = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let (key, possessed) = resolve(key_id, false, caller)?;
    check_perm(&key, caller, NEED_SEARCH, possessed)?;
    Err(EOPNOTSUPP)
}
