//! /proc pseudo-filesystem tree.
//!
//! Handles /proc/self, /proc/self/fd/N, /proc/self/uid_map, /proc/self/gid_map,
//! /proc/self/setgroups, /proc/asound/* entries, and the pid-namespace
//! translation of every pid that crosses the procfs boundary (see the
//! "PID-namespace translation" section below).

use crate::sync::spinlock::SpinLock;
use crate::syscalls::Stat;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use crate::fs::ns::PidNamespace;
use crate::fs::vfs::{FileNode, VNode};
use crate::tasks::PROCESS_TABLE;

// ────────────────────────────────────────────────────────────────────────────
// PID-namespace translation at the procfs boundary
// ────────────────────────────────────────────────────────────────────────────
//
// The kernel keeps one global pid per process (PROCESS_TABLE key, Thread.id,
// Process.pid). A reader inside a pid namespace must never see those numbers:
// every pid that crosses into user-visible content is translated here, and
// every numeric /proc lookup is translated back. Nothing else in the kernel
// changes identity.

/// The pid namespace `pid` actually belongs to, starting from `stored`
/// (`Process.namespaces.pidns`) and walking up until the process is a member.
///
/// `Process.namespaces.pidns` is the namespace this kernel's `unshare(2)`/
/// `setns(2)` replace, i.e. the pid namespace *future children* are created
/// in (Linux `nsproxy.pid_ns_for_children`). The caller itself is never moved
/// into it: its identity stays registered in the namespace chain it was born
/// in (setns/unshare deliberately do not re-register the caller; Linux moves
/// only children). So a process's own view resolves by membership: walk up
/// from the stored namespace to the first one that holds it. Without that
/// walk a process that unshared a pid namespace would read an empty `/proc`
/// and `/proc/self/*` would stop resolving - Linux keeps the caller's
/// `/proc` view in its old namespace (the pidns is bound at mount time),
/// which is what the membership walk reproduces.
fn membership_pidns(pid: u64, stored: &Arc<PidNamespace>) -> Arc<PidNamespace> {
    let mut ns = Arc::clone(stored);
    loop {
        // `members` is a leaf lock, taken here with no process lock held.
        if ns.to_local_pid(pid).is_some() {
            return ns;
        }
        // Clone before assigning: the parent link is read through `ns`, so
        // the borrow must end before `ns` is replaced.
        let Some(parent) = ns.parent.clone() else {
            return ns;
        };
        ns = parent;
    }
}

/// PID namespace the calling process belongs to. `None` when there is no
/// user context (kernel-internal lookup): the global view, where translation
/// is the identity.
pub(crate) fn reader_pidns() -> Option<Arc<PidNamespace>> {
    let thread = crate::tasks::current_thread()?;
    let (pid, stored) = {
        let process = thread.lock().process.clone();
        let p = process.lock();
        (p.pid, Arc::clone(&p.namespaces.pidns))
    };
    Some(membership_pidns(pid, &stored))
}

/// True when `ancestor` is `ns` itself or one of its ancestors.
///
/// Namespace ids are unique and the parent chain terminates at the root
/// namespace, so the walk is bounded by the namespace nesting depth.
fn pidns_is_ancestor_or_self(ancestor: &PidNamespace, ns: &PidNamespace) -> bool {
    let mut cur = ns;
    loop {
        if cur.id == ancestor.id {
            return true;
        }
        match &cur.parent {
            Some(parent) => cur = parent,
            None => return false,
        }
    }
}

/// Global *process* pid -> the pid the reader sees. `None` when the process
/// has no identity in the reader's namespace (it must be invisible: ENOENT).
///
/// Process identities use the process-only translation: the generic
/// `to_local` falls back to thread tids, and a tid numerically equal to some
/// pid must never be mistaken for that process (leader tid != process pid in
/// this kernel, so the two id spaces overlap arbitrarily).
fn to_reader_pid(ns: Option<&PidNamespace>, global: u64) -> Option<u64> {
    match ns {
        Some(n) => n.to_local_pid(global).map(|l| l as u64),
        None => Some(global),
    }
}

/// Global *thread* tid -> the tid the reader sees. Thread-only translation:
/// never satisfied by a process pid that happens to share the number.
fn to_reader_tid(ns: Option<&PidNamespace>, global: u64) -> Option<u64> {
    match ns {
        Some(n) => n.to_local_tid(global).map(|l| l as u64),
        None => Some(global),
    }
}

/// Reader-visible pid -> global pid. `None` when no process carries that
/// local pid (including numeric overflow: a pid that cannot exist is ENOENT,
/// never a wild table probe).
fn to_global(ns: Option<&PidNamespace>, local: u64) -> Option<u64> {
    match ns {
        Some(n) => n.to_global(u32::try_from(local).ok()?),
        None => Some(local),
    }
}

/// Reader-visible *thread* tid -> global tid, restricted to the threads of
/// process `pid` (already resolved to a global process pid).
///
/// `PidNamespace` has no local-tid -> global-tid map, so the candidate set is
/// the process's own thread list: a local tid only ever names a thread of the
/// process the path selected, which also makes `/proc/<pid>/task/<tid>` reject
/// a tid belonging to another process (or a process pid that numerically
/// equals a thread tid) instead of aliasing it.
fn global_tid_in_process(pid: u64, local_tid: u64, ns: Option<&PidNamespace>) -> Option<u64> {
    let target = PROCESS_TABLE.lock().get(&pid).cloned()?;
    // Snapshot under try_lock (never a blocking lock: a wedged target must
    // not hang a /proc lookup), then translate with no process lock held -
    // `members` is a namespace lock and stays innermost.
    let tids: Vec<u64> = {
        let p = target.try_lock()?;
        p.threads.keys().copied().collect()
    };
    match ns {
        Some(n) => {
            let local = u32::try_from(local_tid).ok()?;
            tids.into_iter()
                .find(|global| n.to_local_tid(*global) == Some(local))
        }
        None => tids.into_iter().find(|global| *global == local_tid),
    }
}

/// Resolve a numeric /proc entry name to the global pid of a process
/// *visible* from `ns`, or `None` (the caller reports ENOENT).
///
/// Visibility is the Linux pid-namespace rule: a process is visible iff its
/// namespace is `ns` itself or a descendant of it. A process in an ancestor
/// namespace has no pid in `ns` and must not be reachable (the namespace's
/// own init, local pid 1, is a member and stays visible).
fn visible_global_pid(ns: Option<&PidNamespace>, local: u64) -> Option<u64> {
    let global = to_global(ns, local)?;
    let target = { PROCESS_TABLE.lock().get(&global).cloned()? };
    if let Some(reader) = ns {
        // Root is the top of every chain: the identity view needs no check.
        if reader.parent.is_some() {
            // try_lock, never a blocking lock: a wedged target must not
            // hang a /proc lookup. On contention the membership check in
            // `to_global` already stands.
            if let Some(g) = target.try_lock() {
                if !pidns_is_ancestor_or_self(reader, &g.namespaces.pidns) {
                    return None;
                }
            }
        }
    }
    Some(global)
}

/// Local pids of every process visible from `ns`, sorted for a stable
/// readdir order.
fn visible_local_pids(ns: Option<&PidNamespace>) -> Vec<u64> {
    let mut pids = Vec::new();
    match ns {
        Some(n) if n.parent.is_some() => {
            let procs: Vec<Arc<SpinLock<crate::tasks::Process>>> =
                PROCESS_TABLE.lock().values().cloned().collect();
            for p in procs {
                // try_lock: readdir must not hang on a wedged process.
                // A process whose lock is busy is omitted for this pass.
                if let Some(g) = p.try_lock() {
                    if pidns_is_ancestor_or_self(n, &g.namespaces.pidns) {
                        if let Some(local) = n.to_local_pid(g.pid) {
                            pids.push(local as u64);
                        }
                    }
                }
            }
        }
        // Root (identity) and the kernel-internal view list the table as-is,
        // exactly as before namespaces were considered: no process lock and
        // no translation is needed.
        _ => {
            pids.extend(PROCESS_TABLE.lock().keys().copied());
        }
    }
    pids.sort_unstable();
    pids
}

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
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
    let s = core::str::from_utf8(buf).map_err(|_| crate::errno::sys::EINVAL)?;
    let s = s.trim();

    // Parse "inside outside length"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(crate::errno::sys::EINVAL);
    }

    let inside: u32 = parts[0].parse().map_err(|_| crate::errno::sys::EINVAL)?;
    let outside: u32 = parts[1].parse().map_err(|_| crate::errno::sys::EINVAL)?;
    let len: u32 = parts[2].parse().map_err(|_| crate::errno::sys::EINVAL)?;

    if len == 0 {
        return Err(crate::errno::sys::EINVAL);
    }

    let mut map = if is_gid {
        userns.gid_map.lock()
    } else {
        userns.uid_map.lock()
    };

    // Only one extent is supported (bwrap writes a single line)
    if !map.is_empty() {
        return Err(crate::errno::sys::EINVAL);
    }

    map.push(crate::fs::ns::IdExtent { inside, outside, len });
    Ok(())
}

/// Write to /proc/self/setgroups: "deny" or "allow"
pub fn write_setgroups(userns: &Arc<crate::fs::ns::UserNamespace>, buf: &[u8]) -> Result<(), u64> {
    let s = core::str::from_utf8(buf).map_err(|_| crate::errno::sys::EINVAL)?;
    let s = s.trim();
    if s == "deny" {
        userns.setgroups_allowed.store(false, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    } else if s == "allow" {
        userns.setgroups_allowed.store(true, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    } else {
        Err(crate::errno::sys::EINVAL)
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
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
/// utime/stime are in USER_HZ clock ticks (Linux unit; the scheduler
/// accounts milliseconds and the value is scaled at output). Fields we do
/// not track are 0.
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
    let ns = reader_pidns();
    stat_content_in(pid, None, ns.as_deref())
}

/// `/proc/<pid>/task/<tid>/stat`: the pid field is the thread id `tid`.
/// `tid` is the kernel-global thread id; both it and the process fields are
/// translated into the reader's namespace inside `stat_content_in`.
pub fn stat_content_disp(pid: u64, tid: u64) -> Option<String> {
    let ns = reader_pidns();
    stat_content_in(pid, Some(tid), ns.as_deref())
}

/// Shared body of the stat generators. Every pid field is translated into
/// `ns`; a pid with no identity there (a group/session leader outside the
/// namespace) is printed as 0, exactly as Linux does. `tid`, when present,
/// is a **global** thread id (the resolver translated the path's local tid);
/// the `pid` field of a task stat is that thread's local tid, while
/// ppid/pgrp/session are process-level fields translated as process ids.
fn stat_content_in(pid: u64, tid: Option<u64>, ns: Option<&PidNamespace>) -> Option<String> {
    let target = PROCESS_TABLE.lock().get(&pid).map(Arc::clone)?;
    // Never block a /proc reader on a wedged target (a blocking lock
    // here hung the Firefox probe at its first /proc/<pid>/stat dump).
    let p = target.try_lock()?;

    let disp = match tid {
        Some(t) => to_reader_tid(ns, t)?,
        None => to_reader_pid(ns, p.pid)?,
    };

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
            pid: disp,
            comm,
            state,
            ppid: to_reader_pid(ns, p.ppid).unwrap_or(0),
            pgrp: to_reader_pid(ns, p.pgid).unwrap_or(0),
            session: to_reader_pid(ns, p.sid).unwrap_or(0),
            tty_nr: 0,
            tpgid: 0,
            flags: 0,
            minflt: 0,
            cminflt: 0,
            majflt: 0,
            cmajflt: 0,
            // /proc stat fields are USER_HZ ticks (see sys_times).
            utime: p.utime / crate::syscalls::proc::MS_PER_USER_HZ,
            stime: p.stime / crate::syscalls::proc::MS_PER_USER_HZ,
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
// Content generators for top-level and per-process files
// ────────────────────────────────────────────────────────────────────────────

pub(crate) fn proc_by_pid(pid: u64) -> Option<Arc<SpinLock<crate::tasks::Process>>> {
    PROCESS_TABLE.lock().get(&pid).cloned()
}

fn all_procs() -> Vec<Arc<SpinLock<crate::tasks::Process>>> {
    PROCESS_TABLE.lock().values().cloned().collect()
}

fn top_stat_content(ns: Option<&PidNamespace>) -> String {
    let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    let procs = all_procs();
    let (mut user, mut system, mut running, mut blocked, mut max_pid) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for p in &procs {
        let g = p.lock();
        user += g.utime;
        system += g.stime;
        // `processes` below is a pre-existing approximation of Linux's
        // fork counter; it must not leak a global pid into a child
        // namespace, so it tracks the highest *reader-visible* pid.
        let local = match ns {
            Some(n) => {
                if pidns_is_ancestor_or_self(n, &g.namespaces.pidns) {
                    n.to_local_pid(g.pid).map(|l| l as u64)
                } else {
                    None
                }
            }
            None => Some(g.pid),
        };
        if let Some(l) = local {
            max_pid = max_pid.max(l);
        }
        match g.status {
            crate::tasks::ProcessStatus::Running => running += 1,
            crate::tasks::ProcessStatus::Stopped => blocked += 1,
            crate::tasks::ProcessStatus::Zombie => {}
        }
    }
    let ncpu = crate::smp::CPU_COUNT.load(core::sync::atomic::Ordering::Relaxed).max(1) as u64;
    // utime/stime are accounted in milliseconds; /proc/stat reports
    // USER_HZ ticks like times(2) (see syscalls::proc::MS_PER_USER_HZ).
    let (user, system) = (
        user / crate::syscalls::proc::MS_PER_USER_HZ,
        system / crate::syscalls::proc::MS_PER_USER_HZ,
    );
    let total_idle = ticks.saturating_sub(
        (user + system).saturating_mul(crate::syscalls::proc::MS_PER_USER_HZ),
    );
    let mut s = String::new();
    let cpu_line = |name: &str, u: u64, sy: u64, idle: u64| -> String {
        format!("{} {} 0 {} {} 0 0 0 0 0 0\n", name, u, sy, idle)
    };
    s.push_str(&cpu_line("cpu", user, system, total_idle));
    for i in 0..ncpu {
        s.push_str(&cpu_line(
            &format!("cpu{}", i),
            user / ncpu,
            system / ncpu,
            total_idle / ncpu,
        ));
    }
    let now_sec = crate::time::realtime_nanos() / 1_000_000_000;
    let btime = now_sec.saturating_sub((ticks / 1000) as i64);
    s.push_str(&format!(
        "processes {}\nprocs_running {}\nprocs_blocked {}\nbtime {}\n",
        max_pid, running, blocked, btime
    ));
    s
}

fn meminfo_content() -> String {
    let (total_bytes, usable_bytes) = crate::memory::FRAME_ALLOCATOR.lock().memory_stats();
    let free_kib = crate::memory::FRAME_ALLOCATOR.lock().free_frames() * 4;
    let total_kib = usable_bytes / 1024;
    let _ = total_bytes;
    // Anon committed across all processes (same accounting as cgroup
    // memory.current, summed over the whole table).
    let mut anon: u64 = 0;
    for p in all_procs() {
        let g = p.lock();
        for v in g.mm.vmas.lock().vmas.iter() {
            if matches!(v.kind, crate::memory::vma::VmaKind::Anonymous | crate::memory::vma::VmaKind::Heap) {
                anon += v.end.saturating_sub(v.start);
            }
        }
    }
    let (swap_total, swap_free) = crate::memory::swap::stats();
    format!(
        "MemTotal:       {} kB\nMemFree:        {} kB\nMemAvailable:   {} kB\nBuffers:        0 kB\nCached:         0 kB\nSwapCached:     0 kB\nActive:         0 kB\nInactive:       0 kB\nSwapTotal:      {} kB\nSwapFree:       {} kB\nDirty:          0 kB\nWriteback:      0 kB\nAnonPages:      {} kB\nMapped:         0 kB\nShmem:          0 kB\nSlab:           0 kB\nSReclaimable:   0 kB\nSUnreclaim:     0 kB\nPageTables:     0 kB\nCommitLimit:    {} kB\nCommitted_AS:   {} kB\nVmallocTotal:   0 kB\n",
        total_kib,
        free_kib,
        free_kib,
        swap_total * 4,
        swap_free * 4,
        anon / 1024,
        total_kib,
        anon / 1024
    )
}

fn uptime_content() -> String {
    let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as f64;
    let up = ticks / 100.0;
    format!("{:.2} {:.2}\n", up, up)
}

fn loadavg_content() -> String {
    let (mut running, mut threads) = (0u64, 0u64);
    for p in all_procs() {
        let g = p.lock();
        threads += g.threads.len().max(1) as u64;
        if matches!(g.status, crate::tasks::ProcessStatus::Running) {
            running += 1;
        }
    }
    format!("0.00 0.00 0.00 {}/{}\n", running, threads)
}

fn cpu_brand() -> String {
    let max = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    if max < 0x8000_0004 {
        return "DragOS Virtual CPU".to_string();
    }
    let mut bytes = [0u8; 48];
    for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].iter().enumerate() {
        let r = core::arch::x86_64::__cpuid(*leaf);
        bytes[i * 16..i * 16 + 4].copy_from_slice(&r.eax.to_le_bytes());
        bytes[i * 16 + 4..i * 16 + 8].copy_from_slice(&r.ebx.to_le_bytes());
        bytes[i * 16 + 8..i * 16 + 12].copy_from_slice(&r.ecx.to_le_bytes());
        bytes[i * 16 + 12..i * 16 + 16].copy_from_slice(&r.edx.to_le_bytes());
    }
    let s = String::from_utf8_lossy(&bytes);
    let s = s.trim_matches(char::from(0)).trim();
    if s.is_empty() {
        "DragOS Virtual CPU".to_string()
    } else {
        s.to_string()
    }
}

fn cpuinfo_content() -> String {
    let ncpu = crate::smp::CPU_COUNT.load(core::sync::atomic::Ordering::Relaxed).max(1);
    let brand = cpu_brand();
    let mut s = String::new();
    for i in 0..ncpu {
        s.push_str(&format!(
            "processor\t: {}\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nmodel\t\t: 0\nmodel name\t: {}\ncpu MHz\t\t: 2000.000\ncache size\t: 0 KB\nflags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 syscall nx lm constant_tsc\n\n",
            i, brand
        ));
    }
    s
}

fn mounts_content(target: &Arc<SpinLock<crate::tasks::Process>>, info: bool) -> String {
    // Capture the namespace id together with the mount vector: the
    // propagation side tables are keyed by (namespace, mount), and
    // dropping the process lock before the per-mount lookups keeps the
    // lock order (process -> mounts -> PROPAGATION) intact.
    let (mounts, ns_id): (Vec<Arc<crate::fs::mount::Mount>>, u64) = {
        let p = target.lock();
        (p.namespaces.mntns.mounts.lock().clone(), p.namespaces.mntns.id)
    };
    let mut s = String::new();
    for (i, m) in mounts.iter().enumerate() {
        let src = m.source.clone().unwrap_or_else(|| m.fstype.to_string());
        let mut opts: Vec<&str> = Vec::new();
        opts.push(if m.flags & crate::fs::mount::MS_RDONLY != 0 { "ro" } else { "rw" });
        if m.flags & crate::fs::mount::MS_NOSUID != 0 {
            opts.push("nosuid");
        }
        if m.flags & crate::fs::mount::MS_NODEV != 0 {
            opts.push("nodev");
        }
        if m.flags & crate::fs::mount::MS_NOEXEC != 0 {
            opts.push("noexec");
        }
        let opts_s = opts.join(",");
        if info {
            // Linux fs/proc_namespace.c show_mnt_opts order: shared,
            // master, propagate_from, unbindable. /proc/mounts (info ==
            // false) never prints these.
            let (prop, peer, master, from) =
                crate::fs::mount::propagation_fields(ns_id, m.id);
            let mut tag = String::new();
            if prop & crate::fs::mount::MS_SHARED != 0 {
                tag.push_str(&format!(" shared:{}", peer));
            }
            if prop & crate::fs::mount::MS_SLAVE != 0 {
                tag.push_str(&format!(" master:{}", master));
            }
            if from != 0 {
                tag.push_str(&format!(" propagate_from:{}", from));
            }
            if prop & crate::fs::mount::MS_UNBINDABLE != 0 {
                tag.push_str(" unbindable");
            }
            s.push_str(&format!(
                "{} 0 0:0 / {} {}{} - {} {} -\n",
                i + 1,
                m.mountpoint,
                opts_s,
                tag,
                m.fstype,
                src
            ));
        } else {
            s.push_str(&format!(
                "{} {} {} {} 0 0\n",
                src, m.mountpoint, m.fstype, opts_s
            ));
        }
    }
    s
}

fn vma_totals(p: &crate::tasks::Process) -> (u64, u64, u64, u64) {
    // (total, resident-ish, text, data) in pages; resident counts
    // anon+heap+file-backed committed bytes (no RSS walk available).
    let (mut total, mut resident, mut text, mut data) = (0u64, 0u64, 0u64, 0u64);
    for v in p.mm.vmas.lock().vmas.iter() {
        let pages = (v.end.saturating_sub(v.start)) / 4096;
        total += pages;
        match &v.kind {
            crate::memory::vma::VmaKind::Anonymous | crate::memory::vma::VmaKind::Heap => {
                resident += pages;
                data += pages;
            }
            crate::memory::vma::VmaKind::File { .. } | crate::memory::vma::VmaKind::MappedFile { .. } => {
                resident += pages;
                text += pages;
            }
            _ => {}
        }
    }
    (total, resident, text, data)
}

fn status_content(pid: u64, ns: Option<&PidNamespace>) -> Option<String> {
    let target = proc_by_pid(pid)?;
    let p = target.try_lock()?;
    // Namespace-local ids: Pid/Tgid share the process id, PPid and
    // TracerPid are 0 when that process lives outside the reader's
    // namespace (Linux prints 0 for an invisible parent/tracer). Process
    // identities use the process-only translation so a thread tid that
    // numerically equals a pid cannot leak in.
    let disp = to_reader_pid(ns, p.pid).unwrap_or(0);
    let ppid = to_reader_pid(ns, p.ppid).unwrap_or(0);
    let tracer = to_reader_pid(ns, p.tracer_pid).unwrap_or(0);
    let comm_full = p.exe_path.split('/').last().unwrap_or("");
    let comm: String = comm_full.chars().take(15).collect();
    let (state_word, state_char) = match p.status {
        crate::tasks::ProcessStatus::Running => ("R (running)", 'R'),
        crate::tasks::ProcessStatus::Stopped => ("T (stopped)", 'T'),
        crate::tasks::ProcessStatus::Zombie => ("Z (zombie)", 'Z'),
    };
    let _ = state_char;
    let (total, resident, _text, _data) = vma_totals(&p);
    let mut sig_cgt: u64 = 0;
    let mut sig_ign: u64 = 0;
    // Index i is signal i+1 (signo-1 layout); the padding slot at NSIG is
    // not a signal, so only the first NSIG slots are displayed (1u64 << i
    // would also overflow at i == 64).
    for (i, a) in p.sigactions.iter().enumerate().take(crate::tasks::NSIG as usize) {
        if a.sa_handler == 1 {
            sig_ign |= 1u64 << i;
        } else if a.sa_handler != 0 {
            sig_cgt |= 1u64 << i;
        }
    }
    // SigBlk is per-thread (Thread.sigmask); report the union over the
    // process's threads. try_lock under the held process lock: a thread
    // lock held elsewhere is skipped, never waited on (lock order).
    let mut sig_blk: u64 = 0;
    for t in p.threads.values() {
        if let Some(g) = t.try_lock() {
            sig_blk |= g.sigmask;
        }
    }
    let groups: Vec<String> = p.groups.iter().map(|g| g.to_string()).collect();
    let mut out = format!(
        "Name:\t{}\nUmask:\t{:04o}\nState:\t{}\nTgid:\t{}\nNgid:\t0\nPid:\t{}\nPPid:\t{}\nTracerPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nFDSize:\t{}\nGroups:\t{}\nVmPeak:\t{} kB\nVmSize:\t{} kB\nVmRSS:\t{} kB\nThreads:\t{}\nSigPnd:\t{:016x}\nSigBlk:\t{:016x}\nSigIgn:\t{:016x}\nSigCgt:\t{:016x}\nCapInh:\t{:016x}\nCapPrm:\t{:016x}\nCapEff:\t{:016x}\nCapBnd:\t{:016x}\n",
        comm,
        p.umask,
        state_word,
        disp,
        disp,
        ppid,
        tracer,
        p.uid,
        p.euid,
        p.suid,
        p.euid,
        p.gid,
        p.egid,
        p.sgid,
        p.egid,
        p.files.lock().fd_table.len(),
        groups.join(" "),
        total * 4,
        total * 4,
        resident * 4,
        p.threads.len(),
        p.pending,
        sig_blk,
        sig_ign,
        sig_cgt,
        p.cap_inheritable,
        p.cap_permitted,
        p.cap_effective,
        p.cap_permitted,
    );
    // Seccomp mode as Linux reports it: 0 disabled, 2 filter installed.
    // Needed to see inherited sandbox filters (a SIGSYS death is otherwise
    // unattributable - see the [seccomp] kill diagnostic).
    // Linux reports the main thread's seccomp mode here.
    let seccomp_mode = p
        .threads
        .get(&p.pid)
        .and_then(|t| t.try_lock().map(|g| if g.seccomp.is_empty() { 0 } else { 2 }))
        .unwrap_or(0);
    out.push_str(&format!("Seccomp:\t{}\n", seccomp_mode));
    Some(out)
}

fn maps_content(pid: u64) -> Option<String> {
    let target = proc_by_pid(pid)?;
    // try_lock: a wedged foreign target must not wedge the reader (observed).
    // Retry briefly so momentary contention in a multi-threaded process (e.g.
    // Firefox reading /proc/self/maps across multiple read() calls) does not
    // return an empty string and trigger a premature EOF before `[stack]`.
    let mut vmas: Option<Vec<crate::memory::vma::Vma>> = None;
    for _ in 0..1024 {
        if let Some(p) = target.try_lock() {
            if let Some(g) = p.mm.vmas.try_lock() {
                vmas = Some(g.vmas.clone());
                break;
            }
        }
        core::hint::spin_loop();
    }
    let Some(mut vmas) = vmas else {
        #[cfg(feature = "diag")]
        crate::dprintln!("[maps-miss] pid={} try_lock failed", pid);
        return None;
    };
    vmas.sort_by_key(|v| v.start);
    let mut s = String::new();
    for v in &vmas {
        let prot = v.prot;
        let perms = format!(
            "{}{}{}{}",
            if prot & 1 != 0 { 'r' } else { '-' },
            if prot & 2 != 0 { 'w' } else { '-' },
            if prot & 4 != 0 { 'x' } else { '-' },
            if v.flags & crate::memory::vma::MAP_SHARED != 0 { 's' } else { 'p' }
        );
        // The dev column prints the same st_dev stat reports for the vnode,
        // decoded to the major:minor form Linux uses. MappedFile VMAs store
        // only a cache id (no device), so they keep 00:00 -- a VMA dev field
        // is the real fix there and lives outside this change.
        let (offset, inode, path, dev) = match &v.kind {
            crate::memory::vma::VmaKind::File { file, offset } => {
                // Clone out and drop the OpenFile guard: stat may park on a
                // filesystem inode mutex, which must not happen under it.
                let (path, vnode) = {
                    let f = file.lock();
                    (f.path.clone(), f.vnode.clone())
                };
                let dev = match &vnode {
                    crate::fs::vfs::VNode::FsNode { node, .. } => node.stat().st_dev,
                    _ => crate::fs::vfs::DEV_ANON,
                };
                (*offset, 0u64, path, dev)
            }
            crate::memory::vma::VmaKind::MappedFile { inode, offset } => (*offset, *inode, String::new(), crate::fs::vfs::DEV_ANON),
            crate::memory::vma::VmaKind::Heap => (0, 0, "[heap]".to_string(), crate::fs::vfs::DEV_ANON),
            crate::memory::vma::VmaKind::Stack => (0, 0, "[stack]".to_string(), crate::fs::vfs::DEV_ANON),
            _ => (0, 0, String::new(), crate::fs::vfs::DEV_ANON),
        };
        let (dev_major, dev_minor) = crate::fs::vfs::decode_dev(dev);
        s.push_str(&format!(
            "{:x}-{:x} {} {:08x} {:02x}:{:02x} {} {}\n",
            v.start, v.end, perms, offset, dev_major, dev_minor, inode, path
        ));
    }
    Some(s)
}

fn statm_content(pid: u64) -> Option<String> {
    let target = proc_by_pid(pid)?;
    let p = target.try_lock()?;
    let (total, resident, text, data) = vma_totals(&p);
    Some(format!("{} {} 0 {} 0 {} 0\n", total, resident, text, data))
}

fn limits_content(pid: u64) -> Option<String> {
    let target = proc_by_pid(pid)?;
    let p = target.lock();
    const NAMES: [&str; 16] = [
        "Max cpu time", "Max file size", "Max data size", "Max stack size",
        "Max core file size", "Max resident set", "Max processes", "Max open files",
        "Max locked memory", "Max address space", "Max file locks", "Max pending signals",
        "Max msgqueue size", "Max nice priority", "Max realtime priority", "Max realtime timeout",
    ];
    const UNITS: [&str; 16] = [
        "seconds", "bytes", "bytes", "bytes", "bytes", "bytes", "", "files",
        "bytes", "bytes", "locks", "signals", "bytes", "priority", "priority", "microseconds",
    ];
    let fmt = |v: u64| -> String {
        if v == crate::tasks::RLIM_INFINITY {
            "unlimited".to_string()
        } else {
            v.to_string()
        }
    };
    let mut s = String::new();
    s.push_str("Limit                     Soft Limit           Hard Limit           Units\n");
    for (i, r) in p.rlimits.iter().enumerate() {
        let unit = UNITS.get(i).copied().unwrap_or("");
        s.push_str(&format!(
            "{:<25} {:<20} {:<20} {}\n",
            NAMES.get(i).copied().unwrap_or("Limit"),
            fmt(r.rlim_cur),
            fmt(r.rlim_max),
            unit
        ));
    }
    Some(s)
}

fn boot_id_string() -> String {
    static BOOT_ID: SpinLock<Option<String>> = SpinLock::new(None);
    let mut g = BOOT_ID.lock();
    if let Some(s) = g.as_ref() {
        return s.clone();
    }
    let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    let seed = ticks ^ 0xA076_1D64_78BD_642F;
    let s = format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (seed & 0xFFFF_FFFF) as u32,
        ((seed >> 32) & 0xFFFF) as u16,
        ((seed >> 16) & 0x0FFF) as u16,
        (((seed >> 8) & 0x3FFF) | 0x8000) as u16,
        seed & 0xFFFF_FFFF_FFFF
    );
    *g = Some(s.clone());
    s
}

fn fdinfo_content(pid: u64, fd: i32) -> Option<String> {
    let target = proc_by_pid(pid)?;
    let slot = {
        let p = target.lock();
        p.files.lock().fd_table.get(fd as usize).cloned().flatten()?
    };
    let of = slot.lock();
    let pos = match &of.vnode {
        crate::fs::vfs::VNode::FsNode { cursor, .. } => *cursor as u64,
        _ => 0,
    };
    Some(format!("pos:\t{}\nflags:\t{:o}\n", pos, of.flags))
}

// ────────────────────────────────────────────────────────────────────────────
// /proc/asound
// ────────────────────────────────────────────────────────────────────────────
//
// Everything here is generated from the live sound-core registry - the same
// source /dev/snd resolves names from (fs/mod.rs `lookup_snd`): the card list,
// each card's PCM/control devices and their ALSA minors. A card that is not
// registered has no entry, and a path that names it stops resolving (ENOENT).
// Nothing is invented for a card the registry does not describe.

/// Live sound cards.
///
/// `drivers::sound` exposes `card(n)` and `next_card_number()` only (there is
/// no public iterator). Card numbers are the registration sequence and
/// `next_card_number()` is the current count, so the range covers every
/// present card; `filter_map` skips a hole if a future unregister creates one.
fn sound_cards() -> Vec<Arc<crate::drivers::sound::Card>> {
    (0..crate::drivers::sound::next_card_number())
        .filter_map(crate::drivers::sound::card)
        .collect()
}

/// The substream for (card, PCM device, direction), if it exists.
fn sound_pcm(
    card: u32,
    device: u32,
    stream: usize,
) -> Option<Arc<crate::drivers::sound::pcm::Substream>> {
    let c = crate::drivers::sound::card(card)?;
    let pcm = c.pcms.iter().find(|p| p.device == device)?;
    pcm.streams[stream].clone()
}

/// /proc/asound/cards - Linux's `snd_card_info_read` layout:
/// `%2i [%-15s]: %s - %s` (number, id, driver, shortname) + longname line.
fn asound_cards_content() -> String {
    let mut out = String::new();
    for c in sound_cards() {
        out.push_str(&format!(
            "{:2} [{:<15}]: {} - {}\n",
            c.number, c.id, c.driver, c.shortname
        ));
        out.push_str(&format!("                      {}\n", c.longname));
    }
    out
}

/// /proc/asound/devices - Linux's `snd_minor_info_read` layout:
/// `%3i: [%2i- %2i]: <comment>` for devices, `[%2i]` for the control node.
/// The first number is the ALSA minor, so it matches stat(2) on /dev/snd.
fn asound_devices_content() -> String {
    use crate::drivers::sound::{
        CAPTURE, MINOR_CONTROL, MINOR_PCM_CAPTURE, MINOR_PCM_PLAYBACK, PLAYBACK,
    };
    let mut out = String::new();
    for c in sound_cards() {
        let base = c.number * 32;
        out.push_str(&format!(
            "{:3}: [{:2}]: control\n",
            base + MINOR_CONTROL as u32,
            c.number
        ));
        for p in &c.pcms {
            if p.streams[PLAYBACK].is_some() {
                out.push_str(&format!(
                    "{:3}: [{:2}- {:2}]: digital audio playback\n",
                    base + MINOR_PCM_PLAYBACK as u32 + p.device,
                    c.number,
                    p.device
                ));
            }
            if p.streams[CAPTURE].is_some() {
                out.push_str(&format!(
                    "{:3}: [{:2}- {:2}]: digital audio capture\n",
                    base + MINOR_PCM_CAPTURE as u32 + p.device,
                    c.number,
                    p.device
                ));
            }
        }
    }
    out
}

/// /proc/asound/pcm - Linux's `snd_pcm_info_read` layout:
/// `%02i-%02i: <id> : <name>[: playback N][: capture N]`.
fn asound_pcm_content() -> String {
    use crate::drivers::sound::{CAPTURE, PLAYBACK};
    let mut out = String::new();
    for c in sound_cards() {
        for p in &c.pcms {
            out.push_str(&format!(
                "{:02}-{:02}: {} : {}",
                c.number, p.device, p.id, p.name
            ));
            if p.streams[PLAYBACK].is_some() {
                out.push_str(" : playback 1");
            }
            if p.streams[CAPTURE].is_some() {
                out.push_str(" : capture 1");
            }
            out.push('\n');
        }
    }
    out
}

/// /proc/asound/card<N>/pcm<dev><p|c>/info - the fields of Linux's
/// `snd_pcm_substream_info_read` the registry actually carries.
fn asound_pcm_info_content(card: u32, device: u32, stream: usize) -> Option<String> {
    use crate::drivers::sound::PLAYBACK;
    let sub = sound_pcm(card, device, stream)?;
    let m = &sub.meta;
    Some(format!(
        "card: {}\ndevice: {}\nsubdevice: 0\nstream: {}\nid: {}\nname: {}\nsubname: {}\n",
        m.card,
        m.device,
        if stream == PLAYBACK { "PLAYBACK" } else { "CAPTURE" },
        m.id,
        m.name,
        m.subname
    ))
}

/// `pcm<device><p|c>` -> (device, direction).
fn parse_pcm_leaf(name: &str) -> Option<(u32, usize)> {
    let rest = name.strip_prefix("pcm")?;
    let (dev, stream) = if let Some(dev) = rest.strip_suffix('p') {
        (dev, crate::drivers::sound::PLAYBACK)
    } else if let Some(dev) = rest.strip_suffix('c') {
        (dev, crate::drivers::sound::CAPTURE)
    } else {
        return None;
    };
    Some((dev.parse().ok()?, stream))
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
    /// /proc/<pid>/fd/N — symlink in another process's fd directory
    PidFd { pid: u64, fd: usize },
    /// /proc/self/uid_map
    UidMap,
    /// /proc/self/gid_map
    GidMap,
    /// /proc/self/setgroups
    SetGroups,
    /// Diag-only write-only trigger for the per-thread hardware watchpoint:
    /// `echo "pid va [len]" > /proc/user_watch` (va in hex, 0/- disarms).
    UserWatch,
    /// /proc/asound/cards
    AsoundCards,
    /// /proc/asound/devices
    AsoundDevices,
    /// /proc/asound/pcm
    AsoundPcm,
    /// /proc/asound/version
    AsoundVersion,
    /// /proc/asound/card<N> directory
    AsoundCardDir { card: u32 },
    /// /proc/asound/card<N>/id
    AsoundCardId { card: u32 },
    /// /proc/asound/card<N>/pcm<dev><p|c> directory
    AsoundPcmDir { card: u32, device: u32, stream: usize },
    /// /proc/asound/card<N>/pcm<dev><p|c>/info
    AsoundPcmInfo { card: u32, device: u32, stream: usize },
    /// /proc/<pid>/stat — process status with CPU time (utime/stime in ticks).
    ProcStat { pid: u64 },
    /// /proc/self/cgroup — "0::/<path>" (unified hierarchy line).
    SelfCgroup,
    /// /proc/<pid>/cgroup.
    PidCgroup { pid: u64 },
    /// Top-level generated files.
    TopStat,
    TopMeminfo,
    TopUptime,
    TopKmsg,
    TopProf,
    TopLoadavg,
    /// On-demand full thread-state dump (debugcon) - see dump_thread_states.
    ThreadStates,
    /// Diag-only V1-vs-V2 in-place TLB-shootdown acceptance trigger.
    #[cfg(feature = "diag")]
    V2ShootDiag,
    TopVersion,
    TopCpuinfo,
    TopFilesystems,
    TopCmdline,
    TopKallsyms,
    /// /proc/net directory + dev file.
    NetDir,
    NetDev,
    /// /proc/sys/kernel directory + files (hostname/domainname writable).
    SysKernelDir,
    SysKernelFile { name: String },
    /// /proc/sys/fs directory (currently only `inotify` inside).
    SysFsDir,
    /// /proc/sys/fs/inotify directory.
    SysFsInotifyDir,
    /// /proc/sys/fs/inotify/{max_user_watches,max_user_instances,
    /// max_queued_events} — read-only, Linux default values.
    SysFsInotifyFile { name: String },
    /// Per-process files (self variants resolve to the current pid).
    PidStatus { pid: u64 },
    PidCmdline { pid: u64 },
    PidEnviron { pid: u64 },
    PidExe { pid: u64 },
    SelfCwd,
    PidCwd { pid: u64 },
    SelfRoot,
    PidRoot { pid: u64 },
    SelfFdDir,
    PidFdDir { pid: u64 },
    SelfFdInfo { fd: i32 },
    PidFdInfo { pid: u64, fd: i32 },
    PidMaps { pid: u64 },
    PidStatm { pid: u64 },
    PidLimits { pid: u64 },
    PidOomScore { pid: u64 },
    PidOomScoreAdj { pid: u64 },
    PidOomAdj { pid: u64 },
    MountsFile { pid: Option<u64>, info: bool },
    PidTaskDir { pid: u64 },
    PidTaskStat { pid: u64, tid: u64 },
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
        // grandchild's ppid). These are the *reader's* local pids: a
        // process with no identity in the reader's pid namespace is not
        // listed at all (Linux's visibility rule).
        let mut entries = vec![
            "self".into(),
            "asound".into(),
            "sys".into(),
            "stat".into(),
            "meminfo".into(),
            "uptime".into(),
            "kmsg".into(),
            "prof".into(),
            "loadavg".into(),
            "version".into(),
            "cpuinfo".into(),
            "mounts".into(),
            "mountinfo".into(),
            "filesystems".into(),
            "cmdline".into(),
            "kallsyms".into(),
            "net".into(),
            #[cfg(feature = "diag")]
            "v2shoot_diag".into(),
        ];
        // Translate the pid set into the reader's namespace first (the
        // helper drops the table lock before per-pid formatting): the
        // guard must not live across String allocations.
        let ns = reader_pidns();
        for pid in visible_local_pids(ns.as_deref()) {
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
                    Some(ProcFile { node: ProcNode::SelfFdDir }) // /proc/self/fd directory
                }
            } else if parts[1] == "uid_map" {
                Some(ProcFile { node: ProcNode::UidMap })
            } else if parts[1] == "gid_map" {
                Some(ProcFile { node: ProcNode::GidMap })
            } else if parts[1] == "setgroups" {
                Some(ProcFile { node: ProcNode::SetGroups })
            } else if parts[1] == "user_watch" {
                Some(ProcFile { node: ProcNode::UserWatch })
            } else if parts[1] == "cgroup" {
                Some(ProcFile { node: ProcNode::SelfCgroup })
            } else if parts[1] == "stat" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::ProcStat { pid } })
            } else if parts[1] == "exe" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::SelfExe })
            } else if parts[1] == "cwd" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::SelfCwd })
            } else if parts[1] == "root" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::SelfRoot })
            } else if parts[1] == "status" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidStatus { pid } })
            } else if parts[1] == "cmdline" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidCmdline { pid } })
            } else if parts[1] == "environ" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidEnviron { pid } })
            } else if parts[1] == "maps" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidMaps { pid } })
            } else if parts[1] == "statm" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidStatm { pid } })
            } else if parts[1] == "limits" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidLimits { pid } })
            } else if parts[1] == "oom_score" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidOomScore { pid } })
            } else if parts[1] == "oom_score_adj" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidOomScoreAdj { pid } })
            } else if parts[1] == "oom_adj" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::PidOomAdj { pid } })
            } else if parts[1] == "mounts" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::MountsFile { pid: Some(pid), info: false } })
            } else if parts[1] == "mountinfo" && parts.len() == 2 {
                let pid = crate::tasks::get_current_pid();
                Some(ProcFile { node: ProcNode::MountsFile { pid: Some(pid), info: true } })
            } else if parts[1] == "fdinfo" {
                if parts.len() == 3 {
                    parts[2].parse::<i32>().ok().map(|fd| ProcFile { node: ProcNode::SelfFdInfo { fd } })
                } else if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::SelfFdDir })
                } else {
                    None
                }
            } else if parts[1] == "task" {
                let pid = crate::tasks::get_current_pid();
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::PidTaskDir { pid } })
                } else if parts.len() == 4 && parts[3] == "stat" {
                    // The path names a local tid; store the global tid so the
                    // stat generator translates it exactly once (and only
                    // for a thread of this process).
                    let local_tid = parts[2].parse::<u64>().ok()?;
                    let ns = reader_pidns();
                    let tid = global_tid_in_process(pid, local_tid, ns.as_deref())?;
                    Some(ProcFile { node: ProcNode::PidTaskStat { pid, tid } })
                } else {
                    None
                }
            } else if parts[1] == "ns" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::SelfNsDir })
                } else if matches!(parts[2], "mnt" | "user" | "pid" | "net") {
                    let thread = crate::tasks::current_thread()?;
                    let (pid, stored, mnt_id, user_id, net_id) = {
                        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                        (
                            p.pid,
                            Arc::clone(&p.namespaces.pidns),
                            p.namespaces.mntns.id,
                            p.namespaces.userns.id,
                            p.namespaces.netns.id,
                        )
                    };
                    // For "pid": the caller's *own* pid namespace, not the
                    // children-target one unshare/setns installed.
                    let ino = match parts[2] {
                        "mnt" => mnt_id,
                        "user" => user_id,
                        "pid" => membership_pidns(pid, &stored).id,
                        "net" => net_id,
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
        // /proc/<pid>/... — the numeric name is the *reader's* local pid;
        // translate it back to the kernel's global identity. Invisible or
        // unparsable pids (including numeric overflow) are ENOENT: a
        // reaped pid, a pid of an ancestor namespace, or a number that
        // cannot be a pid must never resolve.
        pid_str if pid_str.parse::<u64>().is_ok() => {
            let local: u64 = pid_str.parse().unwrap();
            let ns = reader_pidns();
            let pid = visible_global_pid(ns.as_deref(), local)?;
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
            } else if parts[1] == "status" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidStatus { pid } })
            } else if parts[1] == "cmdline" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidCmdline { pid } })
            } else if parts[1] == "environ" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidEnviron { pid } })
            } else if parts[1] == "exe" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidExe { pid } })
            } else if parts[1] == "cwd" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidCwd { pid } })
            } else if parts[1] == "root" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidRoot { pid } })
            } else if parts[1] == "maps" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidMaps { pid } })
            } else if parts[1] == "statm" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidStatm { pid } })
            } else if parts[1] == "limits" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidLimits { pid } })
            } else if parts[1] == "oom_score" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidOomScore { pid } })
            } else if parts[1] == "oom_score_adj" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidOomScoreAdj { pid } })
            } else if parts[1] == "oom_adj" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::PidOomAdj { pid } })
            } else if parts[1] == "mounts" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::MountsFile { pid: Some(pid), info: false } })
            } else if parts[1] == "mountinfo" && parts.len() == 2 {
                Some(ProcFile { node: ProcNode::MountsFile { pid: Some(pid), info: true } })
            } else if parts[1] == "fd" {
                if parts.len() == 3 {
                    parts[2].parse::<usize>().ok().map(|fd| ProcFile { node: ProcNode::PidFd { pid, fd } })
                } else if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::PidFdDir { pid } })
                } else {
                    None
                }
            } else if parts[1] == "fdinfo" {
                if parts.len() == 3 {
                    parts[2].parse::<i32>().ok().map(|fd| ProcFile { node: ProcNode::PidFdInfo { pid, fd } })
                } else if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::PidFdDir { pid } })
                } else {
                    None
                }
            } else if parts[1] == "task" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::PidTaskDir { pid } })
                } else if parts.len() == 4 && parts[3] == "stat" {
                    // `parts[2]` is the reader's local tid; the stat generator
                    // takes a global tid (translated back exactly once).
                    let local_tid = parts[2].parse::<u64>().ok()?;
                    let ns = reader_pidns();
                    let tid = global_tid_in_process(pid, local_tid, ns.as_deref())?;
                    Some(ProcFile { node: ProcNode::PidTaskStat { pid, tid } })
                } else {
                    None
                }
            } else if parts[1] == "ns" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::PidNsDir { pid } })
                } else if matches!(parts[2], "mnt" | "user" | "pid" | "net") {
                    let target = PROCESS_TABLE.lock().get(&pid).map(|p| Arc::clone(p))?;
                    // Snapshot under the process lock, translate after it is
                    // dropped (`members` is a namespace lock, kept innermost).
                    let (stored, mnt_id, user_id, net_id) = {
                        let p = target.lock();
                        (
                            Arc::clone(&p.namespaces.pidns),
                            p.namespaces.mntns.id,
                            p.namespaces.userns.id,
                            p.namespaces.netns.id,
                        )
                    };
                    // For "pid": the target's own pid namespace, not the
                    // children-target one unshare/setns installed.
                    let ino = match parts[2] {
                        "mnt" => mnt_id,
                        "user" => user_id,
                        "pid" => membership_pidns(pid, &stored).id,
                        "net" => net_id,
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
                Some(ProcFile { node: ProcNode::Dir(vec!["kernel".into(), "fs".into()]) })
            } else if parts[1] == "fs" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::SysFsDir })
                } else if parts.len() == 3 && parts[2] == "inotify" {
                    Some(ProcFile { node: ProcNode::SysFsInotifyDir })
                } else if parts.len() == 4
                    && parts[2] == "inotify"
                    && matches!(
                        parts[3],
                        "max_user_watches" | "max_user_instances" | "max_queued_events"
                    )
                {
                    Some(ProcFile {
                        node: ProcNode::SysFsInotifyFile { name: parts[3].to_string() },
                    })
                } else {
                    None
                }
            } else if parts[1] == "kernel" {
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::SysKernelDir })
                } else if parts.len() == 3 && parts[2] == "overflowuid" {
                    Some(ProcFile { node: ProcNode::SysKernelOverflowUid })
                } else if parts.len() == 3 && parts[2] == "overflowgid" {
                    Some(ProcFile { node: ProcNode::SysKernelOverflowGid })
                } else if parts.len() == 3
                    && matches!(
                        parts[2],
                        "hostname" | "domainname" | "ostype" | "osrelease" | "version"
                            | "pid_max" | "threads-max" | "panic" | "boot_id"
                    )
                {
                    Some(ProcFile {
                        node: ProcNode::SysKernelFile { name: parts[2].to_string() },
                    })
                } else {
                    None
                }
            } else {
                None
            }
        }
        "asound" => {
            if parts.len() == 1 {
                let mut entries = vec![
                    String::from("cards"),
                    String::from("devices"),
                    String::from("pcm"),
                    String::from("version"),
                ];
                for c in sound_cards() {
                    entries.push(format!("card{}", c.number));
                }
                Some(ProcFile { node: ProcNode::Dir(entries) })
            } else if parts.len() == 2 && parts[1] == "cards" {
                Some(ProcFile { node: ProcNode::AsoundCards })
            } else if parts.len() == 2 && parts[1] == "devices" {
                Some(ProcFile { node: ProcNode::AsoundDevices })
            } else if parts.len() == 2 && parts[1] == "pcm" {
                Some(ProcFile { node: ProcNode::AsoundPcm })
            } else if parts.len() == 2 && parts[1] == "version" {
                Some(ProcFile { node: ProcNode::AsoundVersion })
            } else if let Some(n) =
                parts[1].strip_prefix("card").and_then(|s| s.parse::<u32>().ok())
            {
                // A card path resolves only while the card is registered:
                // once it is gone the lookup is ENOENT, never a stale listing.
                crate::drivers::sound::card(n)?;
                if parts.len() == 2 {
                    Some(ProcFile { node: ProcNode::AsoundCardDir { card: n } })
                } else if parts.len() == 3 && parts[2] == "id" {
                    Some(ProcFile { node: ProcNode::AsoundCardId { card: n } })
                } else if parts.len() == 3 {
                    let (device, stream) = parse_pcm_leaf(parts[2])?;
                    sound_pcm(n, device, stream)?;
                    Some(ProcFile { node: ProcNode::AsoundPcmDir { card: n, device, stream } })
                } else if parts.len() == 4 && parts[3] == "info" {
                    let (device, stream) = parse_pcm_leaf(parts[2])?;
                    sound_pcm(n, device, stream)?;
                    Some(ProcFile { node: ProcNode::AsoundPcmInfo { card: n, device, stream } })
                } else {
                    None
                }
            } else {
                None
            }
        }
        "stat" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopStat }),
        "meminfo" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopMeminfo }),
        "uptime" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopUptime }),
        "kmsg" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopKmsg }),
        "prof" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopProf }),
        "loadavg" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopLoadavg }),
        "thread_states" if parts.len() == 1 => Some(ProcFile { node: ProcNode::ThreadStates }),
        #[cfg(feature = "diag")]
        "v2shoot_diag" if parts.len() == 1 => Some(ProcFile { node: ProcNode::V2ShootDiag }),
        "version" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopVersion }),
        "cpuinfo" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopCpuinfo }),
        "filesystems" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopFilesystems }),
        "cmdline" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopCmdline }),
        "kallsyms" if parts.len() == 1 => Some(ProcFile { node: ProcNode::TopKallsyms }),
        "mounts" if parts.len() == 1 => {
            Some(ProcFile { node: ProcNode::MountsFile { pid: None, info: false } })
        }
        "mountinfo" if parts.len() == 1 => {
            Some(ProcFile { node: ProcNode::MountsFile { pid: None, info: true } })
        }
        "net" => {
            if parts.len() == 1 {
                Some(ProcFile { node: ProcNode::NetDir })
            } else if parts.len() == 2 && parts[1] == "dev" {
                Some(ProcFile { node: ProcNode::NetDev })
            } else {
                None
            }
        }
        _ => None,
    }
}

impl FileNode for ProcNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        // Resolve the reader's namespace once, before any target lock: the
        // content generators translate pids into it, and taking the
        // reader's own process lock inside a target lock would deadlock
        // on /proc/self/*.
        let ns_arc = reader_pidns();
        let ns = ns_arc.as_deref();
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
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                format!("/proc/self/exe -> {}\n", p.exe_path)
            }
            ProcNode::SelfFd { fd } => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(0),
                };
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                if let Some(Some(slot)) = p.files.lock().fd_table.get(*fd) {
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
            ProcNode::UserWatch => {
                "diag watchpoint trigger: echo \"pid va [len]\" > /proc/user_watch (hex va, len 1|2|4|8; va 0 disarms)\n".into()
            }
            ProcNode::ProcStat { pid } => match stat_content_in(*pid, None, ns) {
                Some(s) => s,
                None => String::new(),
            },
            ProcNode::SetGroups => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(0),
                };
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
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
            ProcNode::TopStat => top_stat_content(ns),
            ProcNode::TopMeminfo => meminfo_content(),
            ProcNode::TopUptime => uptime_content(),
            ProcNode::TopKmsg => crate::fs::kmsg::snapshot_string(),
            ProcNode::TopProf => crate::prof::format_table(),
            ProcNode::TopLoadavg => loadavg_content(),
            #[cfg(feature = "diag")]
            ProcNode::V2ShootDiag => crate::smp::v2shoot_diag_status(),
            ProcNode::ThreadStates => {
                // On-demand scheduler snapshot: runs in process context
                // (no kernel locks held), and dump_thread_states uses
                // try_lock throughout, so it cannot deadlock against a
                // wedge - it reports one instead. Output goes to debugcon.
                crate::tasks::dump_thread_states("proc-read");
                String::new()
            }
            ProcNode::TopVersion => {
                "Linux version 6.12.0-dragos (gcc) #1 SMP PREEMPT_DYNAMIC DragOS\n".to_string()
            }
            ProcNode::TopCpuinfo => cpuinfo_content(),
            ProcNode::TopFilesystems => {
                "nodev\tproc\nnodev\tsysfs\nnodev\ttmpfs\nnodev\tcgroup2\nnodev\tdevtmpfs\nnodev\tdevpts\n\text4\n\text2\nnodev\tvfat\n".to_string()
            }
            ProcNode::TopCmdline => String::new(),
            ProcNode::TopKallsyms => String::new(),
            ProcNode::NetDir | ProcNode::SysKernelDir | ProcNode::SysFsDir
            | ProcNode::SysFsInotifyDir => String::new(),
            ProcNode::SysFsInotifyFile { name } => match name.as_str() {
                "max_user_watches" => "524288\n".to_string(),
                "max_user_instances" => "1024\n".to_string(),
                "max_queued_events" => "16384\n".to_string(),
                _ => String::new(),
            },
            ProcNode::NetDev => {
                "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n  eth0:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n".to_string()
            }
            ProcNode::SysKernelFile { name } => match name.as_str() {
                "hostname" | "domainname" => {
                    let thread = crate::tasks::current_thread();
                    match thread {
                        Some(t) => {
                            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                            let v = if name == "hostname" {
                                p.namespaces.utsns.hostname.lock().clone()
                            } else {
                                p.namespaces.utsns.domainname.lock().clone()
                            };
                            format!("{}\n", v)
                        }
                        None => String::new(),
                    }
                }
                "ostype" => "Linux\n".to_string(),
                "osrelease" => "6.12.0-dragos\n".to_string(),
                "version" => "#1 SMP PREEMPT_DYNAMIC DragOS\n".to_string(),
                "pid_max" | "threads-max" => "4194304\n".to_string(),
                "panic" => "0\n".to_string(),
                "boot_id" => format!("{}\n", boot_id_string()),
                _ => String::new(),
            },
            ProcNode::PidStatus { pid } => status_content(*pid, ns).unwrap_or_default(),
            ProcNode::PidCmdline { pid } => match proc_by_pid(*pid) {
                Some(t) => String::from_utf8_lossy(&t.lock().cmdline).into_owned(),
                None => String::new(),
            },
            ProcNode::PidEnviron { pid } => match proc_by_pid(*pid) {
                Some(t) => String::from_utf8_lossy(&t.lock().environ).into_owned(),
                None => String::new(),
            },
            ProcNode::PidMaps { pid } => maps_content(*pid).unwrap_or_default(),
            ProcNode::PidStatm { pid } => statm_content(*pid).unwrap_or_default(),
            ProcNode::PidLimits { pid } => limits_content(*pid).unwrap_or_default(),
            ProcNode::PidOomScore { pid } => {
                let score = proc_by_pid(*pid)
                    .and_then(|t| t.try_lock().map(|p| {
                        let mem = crate::memory::oom::process_mem_pages(&p);
                        let total = crate::memory::oom::usable_pages();
                        crate::memory::oom::compute_oom_score(p.pid, mem, p.oom_score_adj, total)
                    }))
                    .unwrap_or(0);
                format!("{}\n", score)
            }
            ProcNode::PidOomScoreAdj { pid } => {
                let adj = proc_by_pid(*pid)
                    .and_then(|t| t.try_lock().map(|p| p.oom_score_adj))
                    .unwrap_or(0);
                format!("{}\n", adj)
            }
            ProcNode::PidOomAdj { pid } => {
                let adj = proc_by_pid(*pid)
                    .and_then(|t| t.try_lock().map(|p| crate::memory::oom::score_adj_to_oom_adj(p.oom_score_adj)))
                    .unwrap_or(0);
                format!("{}\n", adj)
            }
            ProcNode::MountsFile { pid, info } => {
                let target = match pid {
                    Some(p) => proc_by_pid(*p),
                    None => crate::tasks::current_thread().map(|t| t.lock().process.clone()),
                };
                match target {
                    Some(t) => mounts_content(&t, *info),
                    None => String::new(),
                }
            }
            ProcNode::SelfFdInfo { fd } => {
                let pid = crate::tasks::current_thread().map(|t| crate::tasks::thread_process(&t).lock().pid);
                match pid {
                    Some(p) => fdinfo_content(p, *fd).unwrap_or_default(),
                    None => String::new(),
                }
            }
            ProcNode::PidFdInfo { pid, fd } => fdinfo_content(*pid, *fd).unwrap_or_default(),
            ProcNode::PidTaskStat { pid, tid } => stat_content_in(*pid, Some(*tid), ns).unwrap_or_default(),
            ProcNode::PidExe { .. }
            | ProcNode::SelfCwd
            | ProcNode::PidCwd { .. }
            | ProcNode::SelfRoot
            | ProcNode::PidRoot { .. }
            | ProcNode::SelfFdDir
            | ProcNode::PidFdDir { .. }
            | ProcNode::PidFd { .. }
            | ProcNode::PidTaskDir { .. } => String::new(),
            ProcNode::AsoundCards => asound_cards_content(),
            ProcNode::AsoundDevices => asound_devices_content(),
            ProcNode::AsoundPcm => asound_pcm_content(),
            ProcNode::AsoundVersion => String::new(),
            ProcNode::AsoundCardDir { .. } | ProcNode::AsoundPcmDir { .. } => String::new(),
            ProcNode::AsoundCardId { card } => match crate::drivers::sound::card(*card) {
                Some(c) => format!("{}\n", c.id),
                None => return Err(crate::errno::sys::ENOENT),
            },
            ProcNode::AsoundPcmInfo { card, device, stream } => {
                match asound_pcm_info_content(*card, *device, *stream) {
                    Some(s) => s,
                    None => return Err(crate::errno::sys::ENOENT),
                }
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

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize, u64> {
        match self {
            ProcNode::UidMap => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                write_id_map(&p.namespaces.userns, buf, false)?;
                // Writing uid_map can change the mapped uid, which affects
                // capability ownership inside a user namespace. Recompute
                // caps so a process that mapped root-outside → 0-inside
                // regains its capabilities (bubblewrap's flow).
                drop(p);
                let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
                // On Linux, writing uid_map never revokes the capabilities
                // granted to a child user namespace's owner by
                // unshare/clone(CLONE_NEWUSER) — Chromium maps 1000->1000 and
                // still needs CAP_SYS_ADMIN/CAP_SYS_CHROOT inside its userns.
                let owns_child_userns = !p.namespaces.userns.is_root
                    && p.namespaces.userns.owner_kuid == p.euid;
                if !owns_child_userns {
                    crate::syscalls::proc::recompute_caps(&mut p);
                }
                Ok(buf.len())
            }
            ProcNode::GidMap => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                write_id_map(&p.namespaces.userns, buf, true)?;
                drop(p);
                let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
                let owns_child_userns = !p.namespaces.userns.is_root
                    && p.namespaces.userns.owner_kuid == p.euid;
                if !owns_child_userns {
                    crate::syscalls::proc::recompute_caps(&mut p);
                }
                Ok(buf.len())
            }
            ProcNode::SetGroups => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                write_setgroups(&p.namespaces.userns, buf)?;
                Ok(buf.len())
            }
            ProcNode::UserWatch => {
                // "pid va [len]": arm DR0 as a write watchpoint on every
                // thread of `pid` (DRs are per-thread and follow the thread
                // across switches, see Thread.dr). va 0 disarms.
                let text = core::str::from_utf8(buf).map_err(|_| crate::errno::sys::EINVAL)?;
                let mut it = text.split_whitespace();
                let pid: u64 = it
                    .next()
                    .ok_or(crate::errno::sys::EINVAL)?
                    .parse()
                    .map_err(|_| crate::errno::sys::EINVAL)?;
                let va_s = it.next().ok_or(crate::errno::sys::EINVAL)?;
                let va = if va_s == "-" {
                    0
                } else {
                    u64::from_str_radix(va_s.trim_start_matches("0x"), 16)
                        .map_err(|_| crate::errno::sys::EINVAL)?
                };
                let len: u64 = it.next().map(|l| l.parse().unwrap_or(8)).unwrap_or(8);
                let len_bits: u64 = match len {
                    1 => 0b00,
                    2 => 0b01,
                    8 => 0b10,
                    4 => 0b11,
                    _ => return Err(crate::errno::sys::EINVAL),
                };
                // DR7: L0 enable, RW0=01 (write), LEN0.
                let dr7 = if va == 0 { 0 } else { 1 | (0b01 << 16) | (len_bits << 18) };
                let proc_arc = crate::tasks::PROCESS_TABLE
                    .lock()
                    .get(&pid)
                    .cloned()
                    .ok_or(crate::errno::sys::ESRCH)?;
                let threads: alloc::vec::Vec<_> =
                    { let p = proc_arc.lock(); p.threads.values().cloned().collect() };
                let n = threads.len();
                for t in threads {
                    let mut g = t.lock();
                    g.dr[0] = va;
                    g.dr[4] = dr7;
                }
                crate::dprintln!("[user-watch] pid={} va={:#x} dr7={:#x} threads={}", pid, va, dr7, n);
                Ok(buf.len())
            }
            ProcNode::PidUidMap { pid } => {
                let userns = match pid_userns(*pid) {
                    Some(u) => u,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                if !idmap_write_permitted(*pid, &userns) {
                    return Err(crate::errno::sys::EACCES);
                }
                write_id_map(&userns, buf, false)?;
                Ok(buf.len())
            }
            ProcNode::PidGidMap { pid } => {
                let userns = match pid_userns(*pid) {
                    Some(u) => u,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                if !idmap_write_permitted(*pid, &userns) {
                    return Err(crate::errno::sys::EACCES);
                }
                // Unprivileged gid_map writes require setgroups=deny first
                // (Linux rule; bwrap writes "deny" before gid_map).
                let cap_setgid = crate::tasks::current_thread()
                    .map(|t| crate::tasks::thread_process(&t).lock().cap_effective & (1 << 6) != 0)
                    .unwrap_or(false);
                if !cap_setgid
                    && userns.setgroups_allowed.load(core::sync::atomic::Ordering::Relaxed)
                {
                    return Err(crate::errno::sys::EACCES);
                }
                write_id_map(&userns, buf, true)?;
                Ok(buf.len())
            }
            ProcNode::PidSetGroups { pid } => {
                let userns = match pid_userns(*pid) {
                    Some(u) => u,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                if !idmap_write_permitted(*pid, &userns) {
                    return Err(crate::errno::sys::EACCES);
                }
                write_setgroups(&userns, buf)?;
                Ok(buf.len())
            }
            // /proc/prof: any write resets the cycle counters.
            ProcNode::PidOomScoreAdj { pid } => {
                let text = core::str::from_utf8(buf).map_err(|_| crate::errno::sys::EINVAL)?;
                let val: i16 = text.trim_matches(|c: char| c == '\n' || c == '\r' || c == '\0' || c == ' ')
                    .parse()
                    .map_err(|_| crate::errno::sys::EINVAL)?;
                if !(crate::memory::oom::OOM_SCORE_ADJ_MIN..=crate::memory::oom::OOM_SCORE_ADJ_MAX).contains(&val) {
                    return Err(crate::errno::sys::EINVAL);
                }
                let target = proc_by_pid(*pid).ok_or(crate::errno::sys::ESRCH)?;
                let cur_euid = crate::tasks::current_thread()
                    .map(|t| crate::tasks::thread_process(&t).lock().euid)
                    .unwrap_or(0);
                let mut p = target.lock();
                if val < p.oom_score_adj && cur_euid != 0 {
                    return Err(crate::errno::sys::EACCES);
                }
                p.oom_score_adj = val;
                Ok(buf.len())
            }
            ProcNode::PidOomAdj { pid } => {
                let text = core::str::from_utf8(buf).map_err(|_| crate::errno::sys::EINVAL)?;
                let val: i16 = text.trim_matches(|c: char| c == '\n' || c == '\r' || c == '\0' || c == ' ')
                    .parse()
                    .map_err(|_| crate::errno::sys::EINVAL)?;
                if !(crate::memory::oom::OOM_ADJ_DISABLE..=crate::memory::oom::OOM_ADJ_MAX).contains(&val) {
                    return Err(crate::errno::sys::EINVAL);
                }
                let score_adj = crate::memory::oom::oom_adj_to_score_adj(val);
                let target = proc_by_pid(*pid).ok_or(crate::errno::sys::ESRCH)?;
                let cur_euid = crate::tasks::current_thread()
                    .map(|t| crate::tasks::thread_process(&t).lock().euid)
                    .unwrap_or(0);
                let mut p = target.lock();
                if score_adj < p.oom_score_adj && cur_euid != 0 {
                    return Err(crate::errno::sys::EACCES);
                }
                p.oom_score_adj = score_adj;
                Ok(buf.len())
            }
            ProcNode::TopProf => {
                crate::prof::reset();
                Ok(buf.len())
            }
            // /proc/v2shoot_diag (cfg(feature = "diag")): V1-vs-V2 in-place
            // TLB-shootdown acceptance trigger.
            #[cfg(feature = "diag")]
            ProcNode::V2ShootDiag => {
                let text = core::str::from_utf8(buf)
                    .map_err(|_| crate::errno::sys::EINVAL)?;
                let cmd = text.trim_matches(|c: char| c == '\n' || c == '\r' || c == '\0' || c == ' ');
                let mut parts = cmd.split_whitespace();
                match parts.next() {
                    Some("reset") => {
                        crate::smp::v2shoot_diag_reset();
                        Ok(buf.len())
                    }
                    Some("spin_serviced") => {
                        let n = parts
                            .next()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        crate::smp::v2shoot_diag_trigger_spin(true, n);
                        Ok(buf.len())
                    }
                    Some("spin_negctrl") => {
                        let n = parts
                            .next()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        crate::smp::v2shoot_diag_trigger_spin(false, n);
                        Ok(buf.len())
                    }
                    Some("shoot") => {
                        let addr = match parts.next() {
                            None => 0,
                            Some(s) if s.starts_with("0x") || s.starts_with("0X") => {
                                u64::from_str_radix(&s[2..], 16)
                                    .map_err(|_| crate::errno::sys::EINVAL)?
                            }
                            Some(s) => s.parse::<u64>()
                                .map_err(|_| crate::errno::sys::EINVAL)?,
                        };
                        let _ = crate::smp::v2shoot_diag_shoot(addr);
                        Ok(buf.len())
                    }
                    _ => Err(crate::errno::sys::EINVAL),
                }
            }
            ProcNode::SysKernelFile { name } if name == "hostname" || name == "domainname" => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Err(crate::errno::sys::ESRCH),
                };
                let text = core::str::from_utf8(buf)
                    .map_err(|_| crate::errno::sys::EINVAL)?;
                let v = text.trim_end_matches(['\n', '\0']);
                if v.len() > 64 {
                    return Err(crate::errno::sys::EINVAL);
                }
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                if name == "hostname" {
                    *p.namespaces.utsns.hostname.lock() = v.to_string();
                } else {
                    *p.namespaces.utsns.domainname.lock() = v.to_string();
                }
                Ok(buf.len())
            }
            _ => Err(crate::errno::sys::EROFS),
        }
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        // All /proc nodes live on one synthetic filesystem. This keeps them
        // from aliasing the (st_dev, st_ino) pairs glibc's loader dedups
        // loaded objects on. st_ino stays 0 (the plan's `identity()` does
        // not exist in this tree); proc files are not mmap'd libraries, so
        // the dev is what separates them from every real filesystem.
        st.st_dev = crate::fs::vfs::DEV_PROC;
        st.st_mode = match self {
            ProcNode::Dir(_)
            | ProcNode::SelfNsDir
            | ProcNode::PidNsDir { .. }
            | ProcNode::SysKernelDir
            | ProcNode::SysFsDir
            | ProcNode::SysFsInotifyDir
            | ProcNode::NetDir
            | ProcNode::SelfFdDir
            | ProcNode::PidFdDir { .. }
            | ProcNode::PidTaskDir { .. } => 0o40000 | 0o755,
            ProcNode::AsoundCardDir { .. } | ProcNode::AsoundPcmDir { .. } => 0o40000 | 0o755,
            ProcNode::SelfExe => 0o120000 | 0o777, // symlink
            ProcNode::PidExe { .. }
            | ProcNode::SelfCwd
            | ProcNode::PidCwd { .. }
            | ProcNode::SelfRoot
            | ProcNode::PidRoot { .. } => 0o120000 | 0o777, // symlink
            ProcNode::SelfFd { .. } | ProcNode::PidFd { .. } => 0o120000 | 0o777, // symlink
            ProcNode::SelfNsEntry { .. } | ProcNode::PidNsEntry { .. } => 0o120000 | 0o777, // symlink
            ProcNode::UidMap | ProcNode::GidMap | ProcNode::SetGroups | ProcNode::UserWatch => 0o100000 | 0o644,
            ProcNode::PidUidMap { .. } | ProcNode::PidGidMap { .. } | ProcNode::PidSetGroups { .. } | ProcNode::PidOomScoreAdj { .. } | ProcNode::PidOomAdj { .. } => 0o100000 | 0o644,
            ProcNode::ProcStat { .. } => 0o100000 | 0o444,
            ProcNode::SelfCgroup | ProcNode::PidCgroup { .. } => 0o100000 | 0o444,
            ProcNode::SysKernelFile { .. } | ProcNode::TopProf => 0o100000 | 0o644,
            #[cfg(feature = "diag")]
            ProcNode::V2ShootDiag => 0o100000 | 0o644,
            ProcNode::TopStat
            | ProcNode::TopMeminfo
            | ProcNode::TopUptime
            | ProcNode::TopKmsg
            | ProcNode::TopLoadavg
            | ProcNode::ThreadStates
            | ProcNode::TopVersion
            | ProcNode::TopCpuinfo
            | ProcNode::TopFilesystems
            | ProcNode::TopCmdline
            | ProcNode::TopKallsyms
            | ProcNode::NetDev
            | ProcNode::PidStatus { .. }
            | ProcNode::PidCmdline { .. }
            | ProcNode::PidEnviron { .. }
            | ProcNode::PidMaps { .. }
            | ProcNode::PidStatm { .. }
            | ProcNode::PidLimits { .. }
            | ProcNode::PidOomScore { .. }
            | ProcNode::MountsFile { .. }
            | ProcNode::SelfFdInfo { .. }
            | ProcNode::PidFdInfo { .. }
            | ProcNode::PidTaskStat { .. } => 0o100000 | 0o444,
            ProcNode::AsoundCards | ProcNode::AsoundDevices | ProcNode::AsoundPcm | ProcNode::AsoundVersion => 0o100000 | 0o444,
            ProcNode::AsoundCardId { .. } | ProcNode::AsoundPcmInfo { .. } => 0o100000 | 0o444,
            ProcNode::SysKernelOverflowUid | ProcNode::SysKernelOverflowGid => 0o100000 | 0o444,
            // Read-only (Linux defaults; writes are refused with EROFS).
            ProcNode::SysFsInotifyFile { .. } => 0o100000 | 0o444,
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
                    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                    (
                        p.namespaces.userns.map_uid(p.euid),
                        p.namespaces.userns.map_gid(p.egid),
                    )
                })
            }
            ProcNode::PidUidMap { pid }
            | ProcNode::PidGidMap { pid }
            | ProcNode::PidSetGroups { pid }
            | ProcNode::PidOomScoreAdj { pid }
            | ProcNode::PidOomAdj { pid } => Some(pid_owner_ids(*pid)),
            _ => None,
        };
        if let Some((u, g)) = owner {
            st.st_uid = u;
            st.st_gid = g;
        }
        // Linux procfs link counts: files and symlinks have one link,
        // directories have 2 plus their subdirectory count. A /proc
        // directory that reported 0 made Chromium's zygote NOTREACHED() on
        // /proc/self/task (it requires nlink >= 3 = 2 + at least one
        // thread) and die with SIGTRAP before it could ping the browser.
        if self.is_dir() {
            st.st_nlink = 2;
            if let ProcNode::PidTaskDir { pid } = self {
                // One subdirectory per thread, exactly what list_dir shows.
                st.st_nlink = 2
                    + match proc_by_pid(*pid) {
                        Some(t) => t.lock().threads.len() as u64,
                        None => 0,
                    };
            }
        } else {
            st.st_nlink = 1;
        }
        st
    }

    fn is_dir(&self) -> bool {
        matches!(
            self,
            ProcNode::Dir(_)
                | ProcNode::SelfNsDir
                | ProcNode::PidNsDir { .. }
                | ProcNode::SysKernelDir
                | ProcNode::SysFsDir
                | ProcNode::SysFsInotifyDir
                | ProcNode::NetDir
                | ProcNode::SelfFdDir
                | ProcNode::PidFdDir { .. }
                | ProcNode::PidTaskDir { .. }
                | ProcNode::AsoundCardDir { .. }
                | ProcNode::AsoundPcmDir { .. }
        )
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
            ProcNode::SelfFdDir => {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return Ok(Vec::new()),
                };
                let proc = thread.lock().process.clone();
                Ok(proc
                    .lock()
                    .files.lock().fd_table
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_some())
                    .map(|(i, _)| (i.to_string(), false))
                    .collect())
            }
            ProcNode::PidFdDir { pid } => match proc_by_pid(*pid) {
                Some(t) => Ok(t
                    .lock()
                    .files.lock().fd_table
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_some())
                    .map(|(i, _)| (i.to_string(), false))
                    .collect()),
                None => Ok(Vec::new()),
            }
            ProcNode::PidTaskDir { pid } => {
                // Thread ids are namespace pids too: list only the ones with
                // an identity in the reader's namespace. Thread-only
                // translation - a tid must never be satisfied by a process
                // pid that numerically equals it (leader tid != pid).
                let ns_arc = reader_pidns();
                let ns = ns_arc.as_deref();
                match proc_by_pid(*pid) {
                    Some(t) => Ok(t
                        .lock()
                        .threads
                        .keys()
                        .filter_map(|tid| to_reader_tid(ns, *tid))
                        .map(|tid| (tid.to_string(), true))
                        .collect()),
                    None => Ok(Vec::new()),
                }
            }
            ProcNode::SysKernelDir => Ok([
                "hostname",
                "domainname",
                "ostype",
                "osrelease",
                "version",
                "pid_max",
                "threads-max",
                "panic",
                "boot_id",
                "overflowuid",
                "overflowgid",
            ]
            .iter()
            .map(|n| (n.to_string(), false))
            .collect()),
            ProcNode::SysFsDir => Ok(vec![("inotify".into(), true)]),
            ProcNode::SysFsInotifyDir => Ok([
                "max_user_watches",
                "max_user_instances",
                "max_queued_events",
            ]
            .iter()
            .map(|n| (n.to_string(), false))
            .collect()),
            ProcNode::NetDir => Ok(vec![("dev".into(), false)]),
            ProcNode::AsoundCardDir { card } => match crate::drivers::sound::card(*card) {
                Some(c) => {
                    let mut entries = vec![(String::from("id"), false)];
                    for p in &c.pcms {
                        for (dir, suffix) in [
                            (crate::drivers::sound::PLAYBACK, 'p'),
                            (crate::drivers::sound::CAPTURE, 'c'),
                        ] {
                            if p.streams[dir].is_some() {
                                entries.push((format!("pcm{}{suffix}", p.device), true));
                            }
                        }
                    }
                    Ok(entries)
                }
                None => Ok(Vec::new()),
            },
            ProcNode::AsoundPcmDir { .. } => Ok(vec![(String::from("info"), false)]),
            _ => Ok(Vec::new()),
        }
    }

    fn unlink(&self, _name: &str) -> Result<(), u64> {
        Err(crate::errno::sys::EPERM)
    }

    fn read_link(&self) -> Result<alloc::string::String, u64> {
        match self {
            ProcNode::SelfNsEntry { name, target_ino }
            | ProcNode::PidNsEntry { name, target_ino, .. } => {
                Ok(format!("{}:[{}]", name, target_ino))
            }
            ProcNode::SelfExe => {
                if let Some(thread) = crate::tasks::current_thread() {
                    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                    if !p.exe_path.is_empty() {
                        return Ok(p.exe_path.clone());
                    }
                }
                Ok(alloc::string::String::from("/bin/mywima"))
            }
            ProcNode::PidExe { pid } => match proc_by_pid(*pid) {
                Some(t) => Ok(t.lock().exe_path.clone()),
                None => Err(crate::errno::sys::ENOENT),
            },
            ProcNode::SelfCwd => {
                if let Some(thread) = crate::tasks::current_thread() {
                    return Ok(crate::tasks::thread_process(&thread).lock().cwd.clone());
                }
                Err(crate::errno::sys::ENOENT)
            }
            ProcNode::PidCwd { pid } => match proc_by_pid(*pid) {
                Some(t) => Ok(t.lock().cwd.clone()),
                None => Err(crate::errno::sys::ENOENT),
            },
            ProcNode::SelfRoot => {
                if let Some(thread) = crate::tasks::current_thread() {
                    let r = crate::tasks::thread_process(&thread).lock().root.clone();
                    return Ok(if r.is_empty() { "/".to_string() } else { r });
                }
                Err(crate::errno::sys::ENOENT)
            }
            ProcNode::PidRoot { pid } => match proc_by_pid(*pid) {
                Some(t) => {
                    let r = t.lock().root.clone();
                    Ok(if r.is_empty() { "/".to_string() } else { r })
                }
                None => Err(crate::errno::sys::ENOENT),
            },
            ProcNode::SelfFd { fd } => {
                if let Some(thread) = crate::tasks::current_thread() {
                    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                    if let Some(Some(slot)) = p.files.lock().fd_table.get(*fd) {
                        let file = slot.lock();
                        if !file.path.is_empty() {
                            return Ok(file.path.clone());
                        }
                    }
                }
                Ok(alloc::string::String::from("/dev/null"))
            }
            ProcNode::PidFd { pid, fd } => {
                let t = proc_by_pid(*pid)
                    .ok_or(crate::errno::sys::ENOENT)?;
                let p = t.lock();
                match p.files.lock().fd_table.get(*fd) {
                    Some(Some(slot)) => {
                        let file = slot.lock();
                        if !file.path.is_empty() {
                            return Ok(file.path.clone());
                        }
                        Ok(alloc::string::String::from("/dev/null"))
                    }
                    _ => Err(crate::errno::sys::ENOENT),
                }
            }
            _ => Err(crate::errno::sys::EINVAL),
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
