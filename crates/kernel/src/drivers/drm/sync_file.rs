//! `sync_file` file descriptors wrapping a `DmaFence` (pollable with
//! POLLIN; `SYNC_IOC_MERGE` / `SYNC_IOC_FILE_INFO`), adapted from
//! Ferrite's drm_sync.rs to DragOS seams: fds are installed with
//! `alloc_fd_for_vnode` as `VNode::SyncFile`, and user-memory access
//! goes through the shared `sound::uaccess` shim.
//!
//! A merged fence signals when BOTH inputs signal (sync_file merge
//! semantics are AND, unlike a timeline's watermark): remaining-count
//! callbacks on each input decrement and the last one signals the merge.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use crate::drivers::linuxkpi::fence::DmaFence;
use crate::errno::*;
use crate::fs::vfs::VNode;

// _IOWR('>', …) per <linux/sync_file.h> (type 0x3e): MERGE=3 INFO=4
// SET_DEADLINE=5. (Ferrite's constants carried the same values; the
// probe's _IOWR('!') was the mismatch.)
const SYNC_IOC_MERGE: u32 = 0xc030_3e03;
const SYNC_IOC_FILE_INFO: u32 = 0xc038_3e04;
const SYNC_IOC_SET_DEADLINE: u32 = 0x4010_3e05;
const O_CLOEXEC: u64 = 0o2000000;

/// Install `fence` as a new sync_file fd in the caller's fd table.
pub fn create_fd(fence: Arc<DmaFence>, cloexec: bool) -> Result<i32, u64> {
    let flags = if cloexec { O_CLOEXEC } else { 0 };
    let (_, fd) = crate::syscalls::epoll::alloc_fd_for_vnode(
        VNode::SyncFile { fence },
        flags,
    )?;
    Ok(fd as i32)
}

/// The fence behind `fd` if it is a sync_file, else None.
pub fn fence_from_fd(fd: i32) -> Option<Arc<DmaFence>> {
    if fd < 0 {
        return None;
    }
    let t = crate::tasks::current_thread()?;
    let proc = t.lock().process.clone();
    let p = proc.lock();
    let of = p.files.lock().fd_table.get(fd as usize)?.clone()?;
    match &of.lock().vnode {
        VNode::SyncFile { fence } => Some(fence.clone()),
        _ => None,
    }
}

/// The syncobj behind `fd` if it is a syncobj file, else None.
pub fn syncobj_from_fd(fd: i32) -> Option<Arc<crate::sync::spinlock::SpinLock<crate::drivers::drm::syncobj::SyncObj>>> {
    if fd < 0 {
        return None;
    }
    let t = crate::tasks::current_thread()?;
    let proc = t.lock().process.clone();
    let p = proc.lock();
    let of = p.files.lock().fd_table.get(fd as usize)?.clone()?;
    match &of.lock().vnode {
        VNode::SyncObjFile { obj } => Some(obj.clone()),
        _ => None,
    }
}

/// sync_file ioctls. Returns the DragOS syscall-shaped result
/// (Ok = ioctl return value, Err = negated errno as u64).
pub fn ioctl(fence: &Arc<DmaFence>, cmd: u32, arg: u64) -> Result<i64, u64> {
    crate::drivers::sound::sys_result(ioctl_inner(fence, cmd, arg))
}

fn ioctl_inner(fence: &Arc<DmaFence>, cmd: u32, arg: u64) -> KResult<i64> {
    use crate::drivers::sound::uaccess;
    match cmd {
        SYNC_IOC_SET_DEADLINE => Ok(0), // deadline hints are advisory; Ferrite ignores too
        SYNC_IOC_MERGE => {
            // struct sync_merge_data { char name[32]; s32 fd2; s32 fence; u32 flags; u32 pad; }
            let mut b = [0u8; 48];
            uaccess::copy_from_user(&mut b, arg)?;
            let fd2 = i32::from_ne_bytes(b[32..36].try_into().unwrap());
            let f2 = fence_from_fd(fd2).ok_or(EINVAL)?;
            let merged = Arc::new(DmaFence::new());
            if fence.is_signaled() && f2.is_signaled() {
                merged.signal();
            } else {
                let rem = Arc::new(AtomicU32::new(
                    (!fence.is_signaled()) as u32 + (!f2.is_signaled()) as u32,
                ));
                if !fence.is_signaled() {
                    let m = merged.clone();
                    let r = rem.clone();
                    fence.add_callback(alloc::boxed::Box::new(move || {
                        if r.fetch_sub(1, Ordering::AcqRel) == 1 {
                            m.signal();
                        }
                    }));
                }
                if !f2.is_signaled() {
                    let m = merged.clone();
                    let r = rem.clone();
                    f2.add_callback(alloc::boxed::Box::new(move || {
                        if r.fetch_sub(1, Ordering::AcqRel) == 1 {
                            m.signal();
                        }
                    }));
                }
            }
            let out_fd = create_fd(merged, true).map_err(|e| Errno((-(e as i64)) as i32))?;
            b[36..40].copy_from_slice(&out_fd.to_ne_bytes());
            uaccess::copy_to_user(arg, &b)?;
            Ok(0)
        }
        SYNC_IOC_FILE_INFO => {
            // struct sync_file_info { char name[32]; s32 status; u32 flags; u32 num_fences; u32 pad; u64 sync_fence_info; }
            let mut b = [0u8; 56];
            uaccess::copy_from_user(&mut b, arg)?;
            b[0..7].copy_from_slice(b"dragos\0");
            let status: i32 = if fence.is_signaled() { 1 } else { 0 };
            b[32..36].copy_from_slice(&status.to_ne_bytes());
            b[36..40].copy_from_slice(&0u32.to_ne_bytes());
            let num_fences = u32::from_ne_bytes(b[40..44].try_into().unwrap());
            b[40..44].copy_from_slice(&1u32.to_ne_bytes());
            let ptr = u64::from_ne_bytes(b[48..56].try_into().unwrap());
            if num_fences >= 1 && ptr != 0 {
                // struct sync_fence_info (linux/sync_file.h): 80 bytes.
                let mut fi = [0u8; 80];
                fi[0..7].copy_from_slice(b"dragos\0");
                fi[32..39].copy_from_slice(b"dragos\0");
                fi[64..68].copy_from_slice(&status.to_ne_bytes());
                let ts = if status > 0 { fence.timestamp_ns().max(1) } else { 0 };
                fi[72..80].copy_from_slice(&ts.to_ne_bytes());
                uaccess::copy_to_user(ptr, &fi)?;
            }
            uaccess::copy_to_user(arg, &b)?;
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}
