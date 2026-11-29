//! POSIX Message Queues (mq_*).
//!
//! Syscall numbers (x86_64):
//!   240 mq_open, 241 mq_unlink, 242 mq_timedsend, 243 mq_timedreceive,
//!   244 mq_notify, 245 mq_getsetattr.

use super::sysv::*;
use crate::arch::x86_64::syscalls::*;

pub fn sys_mq_open(_name_ptr: u64, _oflag: i32, _mode: u32, _attr_ptr: u64) -> u64 {
    ENOSYS
}

pub fn sys_mq_unlink(_name_ptr: u64) -> u64 {
    ENOSYS
}

pub fn sys_mq_timedsend(_mqdes: i32, _msg_ptr: u64, _msg_len: usize, _msg_prio: u32, _abs_timeout_ptr: u64) -> u64 {
    ENOSYS
}

pub fn sys_mq_timedreceive(_mqdes: i32, _msg_ptr: u64, _msg_len: usize, _msg_prio: u32, _abs_timeout_ptr: u64) -> u64 {
    ENOSYS
}

pub fn sys_mq_notify(_mqdes: i32, _sevp_ptr: u64) -> u64 {
    ENOSYS
}

pub fn sys_mq_getsetattr(_mqdes: i32, _new_attr_ptr: u64, _old_attr_ptr: u64) -> u64 {
    ENOSYS
}
