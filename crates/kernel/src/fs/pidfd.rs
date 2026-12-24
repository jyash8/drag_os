//! `pidfd(2)` file descriptor node: an opaque handle naming a process.
//!
//! Created by `pidfd_open` (434), consumed by `pidfd_send_signal` (424).
//! The node carries only the target pid; liveness is resolved against
//! PROCESS_TABLE at send time (a pidfd to a since-reaped process yields
//! ESRCH, as on Linux). Poll-readiness (POLLIN iff the target exited)
//! is implemented at the syscall layer: `epoll.rs:pidfd_exited` plus
//! the PidFdNode downcast arms in epoll readiness and fsio/poll —
//! FileNode has no poll hook, so this node stays a plain pid carrier.

use alloc::sync::Arc;

use crate::syscalls::Stat;
use crate::errno::sys::{EINVAL, ENOTDIR};
use crate::fs::vfs::FileNode;

pub struct PidFdNode(pub u64);

impl FileNode for PidFdNode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, u64> {
        Err(EINVAL)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, u64> {
        Err(EINVAL)
    }
    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(ENOTDIR)
    }
    fn create(&self, _name: &str, _is_dir: bool, _mode: u32, _uid: u32, _gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        Err(ENOTDIR)
    }
    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(EINVAL)
    }
    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        st.st_mode = 0o010000 | 0o600; // S_IFIFO | 0600 (Linux pidfd fstat)
        st.st_ino = self.0;
        st.st_nlink = 1;
        st.st_blksize = 4096;
        st
    }
    fn is_dir(&self) -> bool {
        false
    }
    fn size(&self) -> usize {
        0
    }
    fn list_dir(&self) -> Result<alloc::vec::Vec<(alloc::string::String, bool)>, u64> {
        Err(ENOTDIR)
    }
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}
