//! User memory access with exception fixups (Ferrite `mm/uaccess.rs` shape).
//!
//! All copies go through one `rep movsb` stub (`stac`/`clac` for SMAP).
//! A fault on the stub is either demand-faulted by the page-fault
//! handler and retried (`copy_from_user`/`copy_to_user`), or redirected
//! to a fixup stub that returns the bytes-not-copied count (nofault
//! variant: never invokes demand paging, for lock-held contexts).
//! The PF handler consults `fixup_nofault` first (before any demand
//! dispatch) and `fixup_for` after demand handling has failed.

use core::arch::global_asm;

use crate::arch::x86_64::syscalls::{EFAULT, EINVAL};
use crate::smp::USER_END;

global_asm!(r#"
.text
.global uaccess_copy
uaccess_copy:
    mov %rdx, %rcx
    stac
.global uaccess_insn
uaccess_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_fixup
uaccess_fixup:
    clac
    mov %rcx, %rax
    ret

/* no-fault user copy: (dst, src, n) -> 0 ok / nonzero fault without invoking demand paging */
.global uaccess_copy_nofault
uaccess_copy_nofault:
    mov %rdx, %rcx
    stac
.global uaccess_nofault_insn
uaccess_nofault_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_nofault_fixup
uaccess_nofault_fixup:
    clac
    mov $1, %eax
    ret

/* no-fault scatter-to-user copy: (dst, runs_ptr, count) -> 0 ok / 1 fault (ONE stac/clac) */
.global uaccess_copy_runs_nofault
uaccess_copy_runs_nofault:
    test %rdx, %rdx
    jz 2f
    mov %rsi, %r8
    mov %rdx, %r9
    stac
1:  mov (%r8), %rsi
    mov 8(%r8), %rcx
.global uaccess_runs_nofault_insn
uaccess_runs_nofault_insn:
    rep movsb
    add $16, %r8
    dec %r9
    jnz 1b
    clac
2:  xor %eax, %eax
    ret
.global uaccess_runs_nofault_fixup
uaccess_runs_nofault_fixup:
    clac
    mov $1, %eax
    ret

/* zero user memory: (dst, len) -> 0 ok / nonzero fault */
.global uaccess_clear
uaccess_clear:
    xor %eax, %eax
    stac
.global uaccess_clear_s
uaccess_clear_s:
    cmp $1, %rsi
    jne 1f
    movb $0, (%rdi)
    clac
    ret
1:  mov %rsi, %rcx
    rep stosb
.global uaccess_clear_e
uaccess_clear_e:
    clac
    ret
.global uaccess_clear_fixup
uaccess_clear_fixup:
    clac
    mov $-1, %eax
    ret

/* u32 compare-exchange on user memory: (ptr, expected, new) -> old in eax, rdx=0 ok / 1 fault */
.global uaccess_cmpxchg32
uaccess_cmpxchg32:
    mov %esi, %eax
    xor %ecx, %ecx
    stac
.global uaccess_cmpxchg_insn
uaccess_cmpxchg_insn:
    lock cmpxchg %edx, (%rdi)
    clac
    mov %rcx, %rdx
    ret
.global uaccess_cmpxchg_fixup
uaccess_cmpxchg_fixup:
    clac
    mov $1, %edx
    ret
"#, options(att_syntax));

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CopyRun {
    pub src: *const u8,
    pub len: usize,
}

unsafe extern "C" {
    fn uaccess_copy(dst: *mut u8, src: *const u8, n: usize) -> usize;
    fn uaccess_copy_nofault(dst: *mut u8, src: *const u8, n: usize) -> usize;
    fn uaccess_copy_runs_nofault(dst: *mut u8, runs: *const CopyRun, count: usize) -> usize;
    fn uaccess_clear(dst: *mut u8, n: usize) -> usize;
    fn uaccess_cmpxchg32(p: *mut u32, expected: u32, new: u32) -> u128;
    static uaccess_insn: u8;
    static uaccess_fixup: u8;
    static uaccess_nofault_insn: u8;
    static uaccess_nofault_fixup: u8;
    static uaccess_runs_nofault_insn: u8;
    static uaccess_runs_nofault_fixup: u8;
    static uaccess_clear_s: u8;
    static uaccess_clear_e: u8;
    static uaccess_clear_fixup: u8;
    static uaccess_cmpxchg_insn: u8;
    static uaccess_cmpxchg_fixup: u8;
}

/// Kernel fault RIP inside a nofault copy stub -> fixup RIP. Checked by
/// the PF handler BEFORE any demand dispatch (nofault copies must never
/// invoke demand paging: callers may hold mm/PT locks).
pub fn fixup_nofault(rip: u64) -> Option<u64> {
    unsafe {
        if rip == &uaccess_nofault_insn as *const u8 as u64 {
            return Some(&uaccess_nofault_fixup as *const u8 as u64);
        }
        if rip == &uaccess_runs_nofault_insn as *const u8 as u64 {
            return Some(&uaccess_runs_nofault_fixup as *const u8 as u64);
        }
    }
    None
}

/// Kernel fault RIP inside a demand-variant copy stub -> fixup RIP.
/// Consulted after demand handling has failed for this fault.
pub fn fixup_for(rip: u64) -> Option<u64> {
    unsafe {
        if rip == &uaccess_insn as *const u8 as u64 {
            return Some(&uaccess_fixup as *const u8 as u64);
        }
        if rip >= &uaccess_clear_s as *const u8 as u64
            && rip < &uaccess_clear_e as *const u8 as u64
        {
            return Some(&uaccess_clear_fixup as *const u8 as u64);
        }
        if rip == &uaccess_cmpxchg_insn as *const u8 as u64 {
            return Some(&uaccess_cmpxchg_fixup as *const u8 as u64);
        }
    }
    None
}

#[inline]
pub fn check(addr: u64, len: usize) -> Result<(), u64> {
    let end = addr.wrapping_add(len as u64);
    if end < addr || end > USER_END {
        return Err(EFAULT);
    }
    Ok(())
}

/// Copy from user without invoking demand paging (caller validated via
/// `check` or present pages). Returns false on fault.
#[inline(always)]
pub fn copy_from_user_nofault(dst: &mut [u8], src: u64) -> bool {
    if dst.is_empty() {
        return true;
    }
    // SAFETY: dst is a valid kernel buffer; src range checked by caller.
    // A fault inside the stub redirects to the fixup (returns 1).
    unsafe { uaccess_copy_nofault(dst.as_mut_ptr(), src as *const u8, dst.len()) == 0 }
}

/// Copy to user without invoking demand paging. Returns false on fault.
#[inline(always)]
pub fn copy_to_user_nofault(dst: u64, src: &[u8]) -> bool {
    if src.is_empty() {
        return true;
    }
    // SAFETY: src is a valid kernel buffer; dst range checked by caller.
    unsafe { uaccess_copy_nofault(dst as *mut u8, src.as_ptr(), src.len()) == 0 }
}

/// Scatter-copy runs into user memory under one stac/clac, no demand
/// paging. Returns false on fault (partial copy already done).
pub fn copy_runs_to_user_nofault(dst: u64, runs: &[CopyRun], total: usize) -> bool {
    if total == 0 || runs.is_empty() {
        return true;
    }
    if check(dst, total).is_err() {
        return false;
    }
    // SAFETY: runs describe valid kernel buffers (caller contract);
    // dst range checked above.
    unsafe { uaccess_copy_runs_nofault(dst as *mut u8, runs.as_ptr(), runs.len()) == 0 }
}

pub fn copy_from_user(dst: &mut [u8], src: u64) -> Result<(), u64> {
    check(src, dst.len())?;
    if dst.is_empty() {
        return Ok(());
    }
    // SAFETY: dst valid kernel buffer; fault inside stub either
    // demand-faults + retries (PF handler) or fixups with rcx!=0.
    if unsafe { uaccess_copy(dst.as_mut_ptr(), src as *const u8, dst.len()) } != 0 {
        return Err(EFAULT);
    }
    Ok(())
}

pub fn copy_to_user(dst: u64, src: &[u8]) -> Result<(), u64> {
    check(dst, src.len())?;
    if src.is_empty() {
        return Ok(());
    }
    // SAFETY: src valid kernel buffer; see copy_from_user.
    if unsafe { uaccess_copy(dst as *mut u8, src.as_ptr(), src.len()) } != 0 {
        return Err(EFAULT);
    }
    Ok(())
}

/// Copy up to `dst.len()` bytes from user memory; Err(EFAULT) if 0 copied.
pub fn copy_from_user_partial(dst: &mut [u8], src: u64) -> Result<usize, u64> {
    check(src, dst.len())?;
    if dst.is_empty() {
        return Ok(0);
    }
    // SAFETY: as copy_from_user; return value is bytes NOT copied.
    let rem = unsafe { uaccess_copy(dst.as_mut_ptr(), src as *const u8, dst.len()) };
    let copied = dst.len() - rem;
    if copied == 0 {
        Err(EFAULT)
    } else {
        Ok(copied)
    }
}

/// Copy up to `src.len()` bytes into user memory; Err(EFAULT) if 0 copied.
pub fn copy_to_user_partial(dst: u64, src: &[u8]) -> Result<usize, u64> {
    check(dst, src.len())?;
    if src.is_empty() {
        return Ok(0);
    }
    // SAFETY: as copy_to_user; return value is bytes NOT copied.
    let rem = unsafe { uaccess_copy(dst as *mut u8, src.as_ptr(), src.len()) };
    let copied = src.len() - rem;
    if copied == 0 {
        Err(EFAULT)
    } else {
        Ok(copied)
    }
}

/// Zero user memory (range checked).
pub fn clear_user(dst: u64, len: usize) -> Result<(), u64> {
    check(dst, len)?;
    if len == 0 {
        return Ok(());
    }
    // SAFETY: dst range checked; fault fixups with rax=-1.
    if unsafe { uaccess_clear(dst as *mut u8, len) } != 0 {
        return Err(EFAULT);
    }
    Ok(())
}

pub fn read<T: Copy>(addr: u64) -> Result<T, u64> {
    let mut v = core::mem::MaybeUninit::<T>::uninit();
    let b = unsafe {
        core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, core::mem::size_of::<T>())
    };
    copy_from_user(b, addr)?;
    // SAFETY: fully initialized by the successful copy above.
    Ok(unsafe { v.assume_init() })
}

pub fn read_nofault<T: Copy>(addr: u64) -> Result<T, u64> {
    let mut v = core::mem::MaybeUninit::<T>::uninit();
    let b = unsafe {
        core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, core::mem::size_of::<T>())
    };
    if !copy_from_user_nofault(b, addr) {
        return Err(EFAULT);
    }
    // SAFETY: fully initialized by the successful copy above.
    Ok(unsafe { v.assume_init() })
}

pub fn write<T: Copy>(addr: u64, v: &T) -> Result<(), u64> {
    let b = unsafe { core::slice::from_raw_parts(v as *const T as *const u8, core::mem::size_of::<T>()) };
    copy_to_user(addr, b)
}

/// Atomic cmpxchg on a user u32. Ok(prev) / Err(EFAULT|EINVAL).
pub fn cmpxchg32(addr: u64, expected: u32, new: u32) -> Result<u32, u64> {
    check(addr, 4)?;
    if addr & 3 != 0 {
        return Err(EINVAL);
    }
    // SAFETY: addr range/alignment checked; fault fixups with rdx=1.
    let r = unsafe { uaccess_cmpxchg32(addr as *mut u32, expected, new) };
    if (r >> 64) as u64 != 0 {
        return Err(EFAULT);
    }
    Ok(r as u32)
}
