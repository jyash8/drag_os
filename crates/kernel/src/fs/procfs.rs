//! /proc pseudo-filesystem tree.
//!
//! Handles /proc/self, /proc/self/fd/N, /proc/self/uid_map, /proc/self/gid_map,
//! /proc/self/setgroups, and /proc/asound/* entries.

use crate::arch::sync::spinlock::SpinLock;
use crate::arch::x86_64::syscalls::Stat;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use crate::fs::ns::MountNamespace;
use crate::fs::vfs::{FileNode, VNode};
use crate::tasks::PROCESS_TABLE;

// ────────────────────────────────────────────────────────────────────────────
// /proc/self/uid_map and /proc/self/gid_map content
// ────────────────────────────────────────────────────────────────────────────

/// Format a uid/gid map entry: "inside outside length\n"
fn map_entry(inside: u32, outside: u32, len: u32) -> String {
    format!("{} {} {}\n", inside, outside, len)
}

/// Read the current process's uid map as a string.
pub fn uid_map_content() -> String {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return String::new(),
    };
    let p = thread.process.lock();
    let userns = &p.namespaces.userns;
    let map = userns.uid_map.lock();
    if map.is_empty() {
        // Identity mapping
        format!("0 0 4294967295\n")
    } else {
        let mut s = String::new();
        for e in map.iter() {
            s.push_str(&map_entry(e.inside, e.outside, e.len));
        }
        s
    }
}

/// Read the current process's gid map as a string.
pub fn gid_map_content() -> String {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return String::new(),
    };
    let p = thread.process.lock();
    let userns = &p.namespaces.userns;
    let map = userns.gid_map.lock();
    if map.is_empty() {
        format!("0 0 4294967295\n")
    } else {
        let mut s = String::new();
        for e in map.iter() {
            s.push_str(&map_entry(e.inside, e.outside, e.len));
        }
        s
    }
}

/// Write a uid/gid map entry: "inside outside length\n"
/// Returns Ok(()) on success, or an errno.
pub fn write_id_map(userns: &Arc<crate::fs::ns::UserNamespace>, buf: &[u8], is_gid: bool) -> Result<(), u64> {
    let s = core::str::from_utf8(buf).map_err(|_| crate::arch::x86_64::syscalls::EINVAL)?;
    let s = s.trim();

    // Parse "inside outside length"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(crate::arch::x86_64::syscalls::EINVAL);
    }

    let inside: u32 = parts[0].parse().map_err(|_| crate::arch::x86_64::syscalls::EINVAL)?;
    let outside: u32 = parts[1].parse().map_err(|_| crate::arch::x86_64::syscalls::EINVAL)?;
    let len: u32 = parts[2].parse().map_err(|_| crate::arch::x86_64::syscalls::EINVAL)?;

    if len == 0 {
        return Err(crate::arch::x86_64::syscalls::EINVAL);
    }

    let mut map = if is_gid {
        userns.gid_map.lock()
    } else {
        userns.uid_map.lock()
    };

    // Only one extent is supported (bwrap writes a single line)
    if !map.is_empty() {
        return Err(crate::arch::x86_64::syscalls::EINVAL);
    }

    map.push(crate::fs::ns::IdExtent { inside, outside, len });
    Ok(())
}

/// Write to /proc/self/setgroups: "deny" or "allow"
pub fn write_setgroups(userns: &Arc<crate::fs::ns::UserNamespace>, buf: &[u8]) -> Result<(), u64> {
    let s = core::str::from_utf8(buf).map_err(|_| crate::arch::x86_64::syscalls::EINVAL)?;
    let s = s.trim();
    if s == "deny" {
        userns.setgroups_allowed.store(false, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    } else if s == "allow" {
        userns.setgroups_allowed.store(true, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    } else {
        Err(crate::arch::x86_64::syscalls::EINVAL)
    }
}

/// Map content for an arbitrary userns (empty map renders identity,
/// matching uid_map_content/gid_map_content behaviour).
fn map_content_for(userns: &crate::fs::ns::UserNamespace, is_gid: bool) -> String {
    let map = if is_gid {
        userns.gid_map.lock()
    } else {
        userns.uid_map.lock()
    };
    if map.is_empty() {
        "0 0 4294967295\n".to_string()
    } else {
        let mut s = String::new();
        for e in map.iter() {
            s.push_str(&map_entry(e.inside, e.outside, e.len));
        }
        s
    }
}

/// Target process's userns by global pid (None if reaped/unknown).
fn pid_userns(pid: u64) -> Option<Arc<crate::fs::ns::UserNamespace>> {
    let proc = PROCESS_TABLE.lock().get(&pid)?.clone();
    Some(proc.lock().namespaces.userns.clone())
}

/// (euid, egid) of a pid for proc stat ownership (0,0 if unknown).
fn pid_owner_ids(pid: u64) -> (u32, u32) {
    match PROCESS_TABLE.lock().get(&pid) {
        Some(p) => {
            let p = p.lock();
            (p.euid, p.egid)
        }
        None => (0, 0),
    }
}

/// Linux idmap-write permission, reduced to DragOS's cred model:
/// self-write, CAP_SETUID, or userns creator (owner_kuid == writer euid).
fn idmap_write_permitted(target_pid: u64, userns: &crate::fs::ns::UserNamespace) -> bool {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return false,
    };
    let p = thread.process.lock();
    if p.pid == target_pid {
        return true;
    }
    if p.cap_effective & (1 << 7) != 0 {
        return true; // CAP_SETUID
    }
    userns.owner_kuid == p.euid
}

/// /proc/<pid>/stat — process status with CPU time.
///
/// Fields (space-separated, Linux-compatible):
///   pid (comm) state ppid pgrp session tty_nr tpgid flags minflt cminflt
///   majflt cmajflt utime stime cutime cstime priority nice num_threads
///   itrealvalue starttime vsize rss
///
/// utime/stime are in timer ticks (1 ms). Fields we do not track are 0.
struct ProcStat {
    pid: u64,
    comm: String,
    state: char,
    ppid: u64,
    pgrp: u64,
    session: u64,
    tty_nr: u64,
    tpgid: u64,
    flags: u64,
    minflt: u64,
    cminflt: u64,
    majflt: u64,
    cmajflt: u64,
    utime: u64,
    stime: u64,
    cutime: i64,
    cstime: i64,
    priority: i64,
    nice: i64,
    num_threads: u64,
    itrealvalue: u64,
    starttime: u64,
    vsize: u64,
    rss: u64,
}

// Manual Debug impl so the output matches the Linux /proc/<pid>/stat layout
// (space-separated values with comm in parentheses) rather than Rust's
// default `Struct { field: value, ... }` representation.
impl core::fmt::Debug for ProcStat {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} ({}) {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}\n",
            self.pid,
            self.comm,
            self.state,
            self.ppid,
            self.pgrp,
            self.session,
            self.tty_nr,
            self.tpgid,
            self.flags,
            self.minflt,
            self.cminflt,
            self.majflt,
            self.cmajflt,
            self.utime,
            self.stime,
            self.cutime,
            self.cstime,
            self.priority,
            self.nice,
            self.num_threads,
            self.itrealvalue,
            self.starttime,
            self.vsize,
            self.rss,
        )
    }
}

pub fn stat_content(pid: u64) -> Option<String> {
    let target = PROCESS_TABLE.lock().get(&pid).map(Arc::clone)?;
    let p = target.lock();

    let comm = p
        .exe_path
        .split('/')
        .last()
        .unwrap_or("")
        .replace('(', "\\(")
        .replace(')', "\\)");

    let state = match p.status {
        crate::tasks::ProcessStatus::Running => 'R',
        crate::tasks::ProcessStatus::Stopped => 'T',
        crate::tasks::ProcessStatus::Zombie => 'Z',
    };

    Some(format!(
        "{:?}",
        ProcStat {
            pid: p.pid,
            comm,
            state,
            ppid: p.ppid,
            pgrp: p.pgid,
            session: p.sid,
            tty_nr: 0,
            tpgid: 0,
            flags: 0,
            minflt: 0,
            cminflt: 0,
            majflt: 0,
            cmajflt: 0,
            utime: p.utime,
            stime: p.stime,
            cutime: 0,
            cstime: 0,
            priority: p.nice as i64,
            nice: p.nice as i64,
            num_threads: p.threads.len() as u64,
            itrealvalue: 0,
            starttime: 0,
            vsize: 0,
            rss: 0,
        }
    ))
}

// ────────────────────────────────────────────────────────────────────────────
// Proc file node
// ────────────────────────────────────────────────────────────────────────────

pub enum ProcNode {
    /// A directory of proc entries
    Dir(Vec<String>),
    /// /proc/self — symlink to the process's executable
    SelfExe,
    /// /proc/self/ns — directory containing namespace symlinks
    SelfNsDir,
    /// /proc/self/ns/{mnt,user,pid,net} — symlink to the process's namespace
    SelfNsEntry { name: String, target_ino: u64 },
    /// /proc/<pid>/ns — directory containing namespace symlinks for a pid
    PidNsDir { pid: u64 },
    /// /proc/<pid>/ns/{mnt,user,pid,net} — symlink to a pid's namespace
    PidNsEntry { pid: u64, name: String, target_ino: u64 },
    /// /proc/self/fd/N — the fd's target vnode
    SelfFd { fd: usize },
    /// /proc/self/uid_map
    UidMap,
    /// /proc/self/gid_map
    GidMap,
    /// /proc/self/setgroups
    SetGroups,
    /// /proc/asound/cards
    AsoundCards,
    /// /proc/asound/devices
    AsoundDevices,
    /// /proc/asound/pcm
    AsoundPcm,
    /// /proc/asound/version
    AsoundVersion,
    /// /proc/<pid>/stat — process status with CPU time (utime/stime in ticks).
    ProcStat { pid: u64 },
    /// /proc/self/cgroup — "0::/<path>" (unified hierarchy line).
    SelfCgroup,
    /// /proc/<pid>/cgroup.
    PidCgroup { pid: u64 },
    /// /proc/<pid>/uid_map — parent-written maps (bubblewrap flow).
    PidUidMap { pid: u64 },
    /// /proc/<pid>/gid_map
    PidGidMap { pid: u64 },
    /// /proc/<pid>/setgroups
    PidSetGroups { pid: u64 },
    /// /proc/sys/kernel/overflowuid — nobody uid (65534). Read by
    /// bubblewrap before userns setup; ENOENT is fatal to it.
    SysKernelOverflowUid,
    /// /proc/sys/kernel/overflowgid — nobody gid (65534).
    SysKernelOverflowGid,
}

/// Resolve a cleaned /proc path (without the "proc/" prefix) to a ProcFile.
pub fn resolve_proc(clean: &str) -> Option<ProcFile> {
    let parts: Vec<&str> = clean.split('/').filter(|c| !c.is_empty()).collect();
    if parts.is_empty() {
        // Enumerate numeric pid entries alongside the static ones:
        // /proc/<pid>/stat already resolves by number below, but a
        // directory listing that omits them makes processes undiscoverable
        // via readdir (pid1_reap_probe case 6 scans /proc for the
        // grandchild's ppid). Global pids, matching stat_content.
        let mut entries = vec!["self".into(), "asound".into(), "sys".into()];
        // Clone the pid set first, drop the table lock, then format: the
        // guard must not live across per-pid String allocations.
        let pids: Vec<u64> = PROCESS_TABLE.lock().keys().copied().collect();
        for pid in pids {
            entries.push(pid.to_string());
        }
        return Some(ProcFile {
            node: ProcNode::Dir(entries),
        });
    }

    match parts[0] {
        "self" => {
            if parts.len() == 1 {
                Some(ProcFile { node: ProcNode::SelfExe })
            } else if parts[1] == "fd" {
                if parts.len() == 3 {
                    if let Ok(fd) = parts[2].parse::<usize>() {
                        Some(ProcFile { node: ProcNode::SelfFd { fd } })
                    } else {
                        None
                    }
                } else {
                    Some(ProcFile { node: ProcNode::Dir(vec![]) }) // /proc/self/fd directory
                }
            } else if parts[1] == "uid_map" {
                Some(ProcFile { node: ProcNode::UidMap })
            } else if parts[1] == "gid_map" {
                Some(ProcFile { node: ProcNode::GidMap })
            } else if parts[1] == "setgroups" {
                Some(ProcFile { node: ProcNode::SetGroups })
            } else if parts[1] == "cgroup" {
                Some(ProcFile { node: ProcNode::SelfCgroup })
            } else if parts[1] == "ns" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::SelfNsDir })
                } else if matches!(parts[2], "mnt" | "user" | "pid" | "net") {
                    let thread = crate::tasks::current_thread()?;
                    let p = thread.process.lock();
                    let ino = match parts[2] {
                        "mnt" => p.namespaces.mntns.id,
                        "user" => p.namespaces.userns.id,
                        "pid" => p.namespaces.pidns.id,
                        "net" => p.namespaces.netns.id,
                        _ => unreachable!(),
                    };
                    Some(ProcFile { node: ProcNode::SelfNsEntry { name: parts[2].into(), target_ino: ino } })
                } else {
                    None
                }
            } else {
                None
            }
        }
        // /proc/<pid>/ns/* — look the process up in the global table.
        pid_str if pid_str.parse::<u64>().is_ok() => {
            let pid: u64 = pid_str.parse().unwrap();
            // A reaped pid (wait4 or SIG_IGN/SA_NOCLDWAIT auto-reap) is
            // gone from PROCESS_TABLE, so /proc/<pid> must not resolve —
            // previously any numeric name returned an empty Dir.
            if !PROCESS_TABLE.lock().contains_key(&pid) {
                return None;
            }
            if parts.len() == 1 {
                Some(ProcFile { node: ProcNode::Dir(vec![]) })
            } else if parts[1] == "stat" {
                Some(ProcFile { node: ProcNode::ProcStat { pid } })
            } else if parts[1] == "uid_map" {
                Some(ProcFile { node: ProcNode::PidUidMap { pid } })
            } else if parts[1] == "gid_map" {
                Some(ProcFile { node: ProcNode::PidGidMap { pid } })
            } else if parts[1] == "setgroups" {
                Some(ProcFile { node: ProcNode::PidSetGroups { pid } })
            } else if parts[1] == "cgroup" {
                Some(ProcFile { node: ProcNode::PidCgroup { pid } })
            } else if parts[1] == "ns" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::PidNsDir { pid } })
                } else if matches!(parts[2], "mnt" | "user" | "pid" | "net") {
                    let target = PROCESS_TABLE.lock().get(&pid).map(|p| Arc::clone(p))?;
                    let p = target.lock();
                    let ino = match parts[2] {
                        "mnt" => p.namespaces.mntns.id,
                        "user" => p.namespaces.userns.id,
                        "pid" => p.namespaces.pidns.id,
                        "net" => p.namespaces.netns.id,
                        _ => unreachable!(),
                    };
                    Some(ProcFile { node: ProcNode::PidNsEntry { pid, name: parts[2].into(), target_ino: ino } })
                } else {
                    None
                }
            } else {
                None
            }
        }
        "sys" => {
            if parts.len() == 1 {
                Some(ProcFile { node: ProcNode::Dir(vec!["kernel".into()]) })
            } else if parts[1] == "kernel" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::Dir(vec!["overflowuid".into(), "overflowgid".into()]) })
                } else if parts[2] == "overflowuid" {
                    Some(ProcFile { node: ProcNode::SysKernelOverflowUid })
                } else if parts[2] == "overflowgid" {
                    Some(ProcFile { node: ProcNode::SysKernelOverflowGid })
                } else {
                    None
                }
            } else {
                None
            }
        }
        "asound" => {
            if parts.len() == 1 {
                Some(ProcFile { node: ProcNode::Dir(vec!["cards".into(), "devices".into(), "pcm".into(), "version".into()]) })
            } else if parts[1] == "cards" {
                Some(ProcFile { node: ProcNode::AsoundCards })
            } else if parts[1] == "devices" {
                Some(ProcFile { node: ProcNode::AsoundDevices })
            } else if parts[1] == "pcm" {
                Some(ProcFile { node: ProcNode::AsoundPcm })
            } else if parts[1] == "version" {
                Some(ProcFile { node: ProcNode::AsoundVersion })
            } else {
                None
            }
        }
        _ => None,
    }
}

impl FileNode for ProcNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        let content: String = match self {
            ProcNode::Dir(_)
            | ProcNode::SelfNsDir
            | ProcNode::PidNsDir { .. }
            | ProcNode::SelfNsEntry { .. }
            | ProcNode::PidNsEntry { .. } => String::new(),
            ProcNode::SysKernelOverflowUid | ProcNode::SysKernelOverflowGid => "65534\n".to_string(),
            ProcNode::SelfExe => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(0),
                };
                let p = thread.process.lock();
                format!("/proc/self/exe -> {}\n", p.exe_path)
            }
            ProcNode::SelfFd { fd } => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(0),
                };
                let p = thread.process.lock();
                if let Some(Some(slot)) = p.fd_table.get(*fd) {
                    let vnode = slot.lock().clone_vnode();
                    // Use a simple identifier instead of Debug
                    match vnode {
                        VNode::FsNode { .. } => format!("fsnode\n"),
                        _ => format!("vnode\n"),
                    }
                } else {
                    return Ok(0);
                }
            }
            ProcNode::UidMap => uid_map_content(),
            ProcNode::GidMap => gid_map_content(),
            ProcNode::PidUidMap { pid } => match pid_userns(*pid) {
                Some(u) => map_content_for(&u, false),
                None => String::new(),
            },
            ProcNode::PidGidMap { pid } => match pid_userns(*pid) {
                Some(u) => map_content_for(&u, true),
                None => String::new(),
            },
            ProcNode::PidSetGroups { pid } => match pid_userns(*pid) {
                Some(u) => {
                    if u.setgroups_allowed.load(core::sync::atomic::Ordering::Relaxed) {
                        "allow\n".into()
                    } else {
                        "deny\n".into()
                    }
                }
                None => String::new(),
            },
            ProcNode::ProcStat { pid } => match stat_content(*pid) {
                Some(s) => s,
                None => String::new(),
            },
            ProcNode::SetGroups => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(0),
                };
                let p = thread.process.lock();
                if p.namespaces.userns.setgroups_allowed.load(core::sync::atomic::Ordering::Relaxed) {
                    "allow\n".into()
                } else {
                    "deny\n".into()
                }
            }
            ProcNode::SelfCgroup => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(0),
                };
                let p = thread.process.lock();
                format!("0::{}\n", p.cgroup.path_relative_to(&p.namespaces.cgroupns.root))
            }
            ProcNode::PidCgroup { pid } => {
                let target = PROCESS_TABLE.lock().get(pid).cloned();
                match target {
                    Some(t) => {
                        let p = t.lock();
                        format!("0::{}\n", p.cgroup.path_relative_to(&p.namespaces.cgroupns.root))
                    }
                    None => String::new(),
                }
            }
            ProcNode::AsoundCards => {
                core::str::from_utf8(b" 0 [AC97          ]: AC97 - Intel 82801AA-ICH\n                      Intel 82801AA-ICH with ALC203 at irq 5\n")
                    .unwrap_or("")
                    .to_string()
            }
            ProcNode::AsoundDevices => {
                core::str::from_utf8(b"  0: [0- 0]: digital audio playback\n  1: [0- 0]: digital audio capture\n  3: [0- 0]: timer\n")
                    .unwrap_or("")
                    .to_string()
            }
            ProcNode::AsoundPcm => {
                core::str::from_utf8(b"00-00: AC97 HiFi : AC97 HiFi : playback 1 : capture 1\n")
                    .unwrap_or("")
                    .to_string()
            }
            ProcNode::AsoundVersion => {
                String::new()
            }
        };

        let bytes = content.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let n = (bytes.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        match self {
            ProcNode::UidMap => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::arch::x86_64::syscalls::ESRCH),
                };
                let p = thread.process.lock();
                write_id_map(&p.namespaces.userns, buf, false)?;
                // Writing uid_map can change the mapped uid, which affects
                // capability ownership inside a user namespace. Recompute
                // caps so a process that mapped root-outside → 0-inside
                // regains its capabilities (bubblewrap's flow).
                drop(p);
                let mut p = thread.process.lock();
                crate::arch::x86_64::syscalls::proc::recompute_caps(&mut p);
                Ok(buf.len())
            }
            ProcNode::GidMap => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::arch::x86_64::syscalls::ESRCH),
                };
                let p = thread.process.lock();
                write_id_map(&p.namespaces.userns, buf, true)?;
                drop(p);
                let mut p = thread.process.lock();
                crate::arch::x86_64::syscalls::proc::recompute_caps(&mut p);
                Ok(buf.len())
            }
            ProcNode::SetGroups => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::arch::x86_64::syscalls::ESRCH),
                };
                let p = thread.process.lock();
                write_setgroups(&p.namespaces.userns, buf)?;
                Ok(buf.len())
            }
            ProcNode::PidUidMap { pid } => {
                let userns = match pid_userns(*pid) {
                    Some(u) => u,
                    None => return Err(crate::arch::x86_64::syscalls::ESRCH),
                };
                if !idmap_write_permitted(*pid, &userns) {
                    return Err(crate::arch::x86_64::syscalls::EACCES);
                }
                write_id_map(&userns, buf, false)?;
                Ok(buf.len())
            }
            ProcNode::PidGidMap { pid } => {
                let userns = match pid_userns(*pid) {
                    Some(u) => u,
                    None => return Err(crate::arch::x86_64::syscalls::ESRCH),
                };
                if !idmap_write_permitted(*pid, &userns) {
                    return Err(crate::arch::x86_64::syscalls::EACCES);
                }
                // Unprivileged gid_map writes require setgroups=deny first
                // (Linux rule; bwrap writes "deny" before gid_map).
                let cap_setgid = crate::tasks::current_thread()
                    .map(|t| t.process.lock().cap_effective & (1 << 6) != 0)
                    .unwrap_or(false);
                if !cap_setgid
                    && userns.setgroups_allowed.load(core::sync::atomic::Ordering::Relaxed)
                {
                    return Err(crate::arch::x86_64::syscalls::EACCES);
                }
                write_id_map(&userns, buf, true)?;
                Ok(buf.len())
            }
            ProcNode::PidSetGroups { pid } => {
                let userns = match pid_userns(*pid) {
                    Some(u) => u,
                    None => return Err(crate::arch::x86_64::syscalls::ESRCH),
                };
                if !idmap_write_permitted(*pid, &userns) {
                    return Err(crate::arch::x86_64::syscalls::EACCES);
                }
                write_setgroups(&userns, buf)?;
                Ok(buf.len())
            }
            _ => Err(crate::arch::x86_64::syscalls::EROFS),
        }
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        st.st_mode = match self {
            ProcNode::Dir(_) | ProcNode::SelfNsDir | ProcNode::PidNsDir { .. } => 0o40000 | 0o755,
            ProcNode::SelfExe => 0o120000 | 0o777, // symlink
            ProcNode::SelfFd { .. } => 0o120000 | 0o777, // symlink
            ProcNode::SelfNsEntry { .. } | ProcNode::PidNsEntry { .. } => 0o120000 | 0o777, // symlink
            ProcNode::UidMap | ProcNode::GidMap | ProcNode::SetGroups => 0o100000 | 0o644,
            ProcNode::PidUidMap { .. } | ProcNode::PidGidMap { .. } | ProcNode::PidSetGroups { .. } => 0o100000 | 0o644,
            ProcNode::ProcStat { .. } => 0o100000 | 0o444,
            ProcNode::SelfCgroup | ProcNode::PidCgroup { .. } => 0o100000 | 0o444,
            ProcNode::AsoundCards | ProcNode::AsoundDevices | ProcNode::AsoundPcm | ProcNode::AsoundVersion => 0o100000 | 0o444,
            ProcNode::SysKernelOverflowUid | ProcNode::SysKernelOverflowGid => 0o100000 | 0o444,
        };
        // Map files are owned by the target process (Linux proc inodes
        // carry the task's euid/egid) so the creating parent passes the
        // VFS write check for /proc/<pid>/uid_map.
        let owner = match self {
            ProcNode::UidMap | ProcNode::GidMap | ProcNode::SetGroups => {
                // Owner is the *mapped* uid: inside a fresh userns (pre-
                // map) creds report overflow 65534, and DAC compares
                // against the mapped view (perm::current_creds). Using
                // kuid here made bwrap's in-child self-map write fail
                // EACCES at open. Post-map both sides agree on 0.
                crate::tasks::current_thread().map(|t| {
                    let p = t.process.lock();
                    (
                        p.namespaces.userns.map_uid(p.euid),
                        p.namespaces.userns.map_gid(p.egid),
                    )
                })
            }
            ProcNode::PidUidMap { pid }
            | ProcNode::PidGidMap { pid }
            | ProcNode::PidSetGroups { pid } => Some(pid_owner_ids(*pid)),
            _ => None,
        };
        if let Some((u, g)) = owner {
            st.st_uid = u;
            st.st_gid = g;
        }
        st
    }

    fn is_dir(&self) -> bool {
        matches!(self, ProcNode::Dir(_) | ProcNode::SelfNsDir | ProcNode::PidNsDir { .. })
    }

    fn size(&self) -> usize {
        0
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        match self {
            ProcNode::Dir(entries) => Ok(entries.iter().map(|e| (e.clone(), true)).collect()),
            ProcNode::SelfNsDir | ProcNode::PidNsDir { .. } => {
                Ok(vec![
                    ("mnt".into(), false),
                    ("user".into(), false),
                    ("pid".into(), false),
                    ("net".into(), false),
                ])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn unlink(&self, _name: &str) -> Result<(), u64> {
        Err(crate::arch::x86_64::syscalls::EPERM)
    }

    fn read_link(&self) -> Result<alloc::string::String, u64> {
        match self {
            ProcNode::SelfNsEntry { name, target_ino }
            | ProcNode::PidNsEntry { name, target_ino, .. } => {
                Ok(format!("{}:[{}]", name, target_ino))
            }
            ProcNode::SelfExe => {
                if let Some(thread) = crate::tasks::current_thread() {
                    let p = thread.process.lock();
                    if !p.exe_path.is_empty() {
                        return Ok(p.exe_path.clone());
                    }
                }
                Ok(alloc::string::String::from("/bin/mywima"))
            }
            ProcNode::SelfFd { fd } => {
                if let Some(thread) = crate::tasks::current_thread() {
                    let p = thread.process.lock();
                    if let Some(Some(slot)) = p.fd_table.get(*fd) {
                        let file = slot.lock();
                        if !file.path.is_empty() {
                            return Ok(file.path.clone());
                        }
                    }
                }
                Ok(alloc::string::String::from("/dev/null"))
            }
            _ => Err(crate::arch::x86_64::syscalls::EINVAL),
        }
    }

    fn cache_id(&self) -> u64 {
        0
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(0)
    }

    fn create(&self, _name: &str, _is_dir: bool, _mode: u32, _uid: u32, _gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        Err(0)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(0)
    }
}

/// Wrapper that adapts a ProcNode into a FileNode for use in VNode::FsNode.
pub struct ProcFile {
    pub node: ProcNode,
}

impl FileNode for ProcFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        self.node.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        self.node.write_at(offset, buf)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(0)
    }

    fn create(&self, _name: &str, _is_dir: bool, _mode: u32, _uid: u32, _gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        Err(0)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(0)
    }

    fn stat(&self) -> Stat {
        self.node.stat()
    }

    fn chmod(&self, _mode: u32) -> Result<(), u64> {
        Err(0)
    }

    fn chown(&self, _uid: u32, _gid: u32) -> Result<(), u64> {
        Err(0)
    }

    fn is_dir(&self) -> bool {
        self.node.is_dir()
    }

    fn size(&self) -> usize {
        self.node.size()
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        self.node.list_dir()
    }

    fn read_link(&self) -> Result<alloc::string::String, u64> {
        self.node.read_link()
    }

    fn unlink(&self, _name: &str) -> Result<(), u64> {
        Err(0)
    }

    fn cache_id(&self) -> u64 {
        0
    }
}
