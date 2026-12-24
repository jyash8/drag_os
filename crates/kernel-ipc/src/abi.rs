//! Minimal Linux x86_64 errno and ABI types used by `kernel-ipc` so the crate
//! has zero dependency on the kernel's `errno` or `syscalls` modules.

#[allow(non_camel_case_types)]
pub type key_t = i32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// Negated Linux errno values matching `crate::errno::sys` / `crate::syscalls::E*`.
pub mod sys {
    pub const ENOENT: u64 = (-2i64) as u64;
    pub const EINTR: u64 = (-4i64) as u64;
    pub const E2BIG: u64 = (-7i64) as u64;
    pub const EBADF: u64 = (-9i64) as u64;
    pub const EAGAIN: u64 = (-11i64) as u64;
    pub const ENOMEM: u64 = (-12i64) as u64;
    pub const EACCES: u64 = (-13i64) as u64;
    pub const EFAULT: u64 = (-14i64) as u64;
    pub const EBUSY: u64 = (-16i64) as u64;
    pub const EEXIST: u64 = (-17i64) as u64;
    pub const ENOTDIR: u64 = (-20i64) as u64;
    pub const EINVAL: u64 = (-22i64) as u64;
    pub const EFBIG: u64 = (-27i64) as u64;
    pub const ENOSPC: u64 = (-28i64) as u64;
    pub const ERANGE: u64 = (-34i64) as u64;
    pub const ENAMETOOLONG: u64 = (-36i64) as u64;
    pub const ENOMSG: u64 = (-42i64) as u64;
    pub const EIDRM: u64 = (-43i64) as u64;
    pub const EMSGSIZE: u64 = (-90i64) as u64;
    pub const ETIMEDOUT: u64 = (-110i64) as u64;
}

pub use sys::*;
