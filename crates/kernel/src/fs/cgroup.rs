//! cgroup v2: one global hierarchy, a mountable `cgroup2` filesystem,
//! and the cpu/memory/pids controllers (reads + enforcement where the
//! kernel has a natural hook: fork for pids, mmap/brk for memory, tick
//! accounting for cpu.stat). CPU *bandwidth* throttling is not enforced
//! (weight/max are stored and reported; see TODO note). Controller
//! files are always present (Linux gates them on subtree_control
//! enablement in the parent; we keep the enablement state readable/
//! writable but don't gate visibility).
//!
//! Membership is *computed*, not stored: a process's cgroup is the
//! `cgroup` field on its Process, and subtree queries scan
//! PROCESS_TABLE. That keeps fork/exit/move consistent by construction
//! (no set to desync on the exit path).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::arch::x86_64::syscalls::Stat;
use crate::fs::vfs::FileNode;
use crate::tasks::{PROCESS_TABLE, Process};

pub const CONTROLLER_CPU: u32 = 1 << 0;
pub const CONTROLLER_MEMORY: u32 = 1 << 1;
pub const CONTROLLER_PIDS: u32 = 1 << 2;
pub const CONTROLLERS_ALL: u32 = CONTROLLER_CPU | CONTROLLER_MEMORY | CONTROLLER_PIDS;

fn controller_names(mask: u32) -> Vec<&'static str> {
    let mut v = Vec::new();
    if mask & CONTROLLER_CPU != 0 {
        v.push("cpu");
    }
    if mask & CONTROLLER_MEMORY != 0 {
        v.push("memory");
    }
    if mask & CONTROLLER_PIDS != 0 {
        v.push("pids");
    }
    v
}

fn controller_bit(name: &str) -> Option<u32> {
    match name {
        "cpu" => Some(CONTROLLER_CPU),
        "memory" => Some(CONTROLLER_MEMORY),
        "pids" => Some(CONTROLLER_PIDS),
        _ => None,
    }
}

pub struct Cgroup {
    name: String,
    parent: Option<Weak<Cgroup>>,
    children: SpinLock<BTreeMap<String, Arc<Cgroup>>>,
    subtree_control: AtomicU32,
    pids_max: AtomicI64,
    pids_events_max: AtomicU64,
    mem_max: AtomicI64,
    mem_events_max: AtomicU64,
    cpu_weight: AtomicU32,
    cpu_quota: AtomicI64, // -1 = max
    cpu_period: AtomicU64,
    usage_usec: AtomicU64,
    frozen: AtomicBool,
}

impl Cgroup {
    fn new(name: &str, parent: Option<Weak<Cgroup>>) -> Self {
        Self {
            name: name.to_string(),
            parent,
            children: SpinLock::new(BTreeMap::new()),
            subtree_control: AtomicU32::new(0),
            pids_max: AtomicI64::new(-1),
            pids_events_max: AtomicU64::new(0),
            mem_max: AtomicI64::new(-1),
            mem_events_max: AtomicU64::new(0),
            cpu_weight: AtomicU32::new(100),
            cpu_quota: AtomicI64::new(-1),
            cpu_period: AtomicU64::new(100_000),
            usage_usec: AtomicU64::new(0),
            frozen: AtomicBool::new(false),
        }
    }

    fn new_root() -> Arc<Self> {
        Arc::new(Self::new("", None))
    }

    pub fn parent_arc(&self) -> Option<Arc<Cgroup>> {
        self.parent.as_ref().and_then(|w| w.upgrade())
    }

    /// Absolute path from the global root ("/" for the root itself).
    pub fn path(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = self.parent_arc();
        // Walk up collecting names; self's own name is the last part.
        if !self.name.is_empty() {
            parts.push(self.name.clone());
        }
        while let Some(p) = cur {
            if p.name.is_empty() {
                break;
            }
            parts.push(p.name.clone());
            cur = p.parent_arc();
        }
        parts.reverse();
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    /// Path relative to `ns_root` (for /proc/self/cgroup): "/" when the
    /// cgroup is the ns root, "/a/b" below it, absolute path otherwise.
    /// Paths are unique in one hierarchy (names are unique per parent
    /// and cgroups can't be renamed), so prefix comparison is exact.
    pub fn path_relative_to(&self, ns_root: &Cgroup) -> String {
        let full = self.path();
        let base = ns_root.path();
        if full == base {
            return "/".to_string();
        }
        if base == "/" {
            return full;
        }
        match full.strip_prefix(&base) {
            Some(rest) if rest.starts_with('/') => rest.to_string(),
            _ => full,
        }
    }

    pub fn is_descendant_of(&self, anc: &Cgroup) -> bool {
        let base = anc.path();
        let full = self.path();
        full == base || full.starts_with(&format!("{}/", base.trim_end_matches('/')))
    }

    fn ancestors_incl_self(self: &Arc<Self>) -> Vec<Arc<Cgroup>> {
        let mut v = Vec::new();
        let mut cur = Some(self.clone());
        while let Some(c) = cur {
            let next = c.parent_arc();
            v.push(c);
            cur = next;
        }
        v
    }

    /// Processes (global pids) whose cgroup is this node or below it.
    pub fn subtree_pids(&self) -> Vec<u64> {
        let procs: Vec<Arc<SpinLock<Process>>> = {
            let table = PROCESS_TABLE.lock();
            table.values().cloned().collect()
        };
        let mut out = Vec::new();
        for p in procs {
            let (pid, cg) = {
                let g = p.lock();
                (g.pid, g.cgroup.clone())
            };
            if cg.is_descendant_of(self) {
                out.push(pid);
            }
        }
        out.sort_unstable();
        out
    }

    /// Processes directly in this cgroup.
    pub fn direct_pids(&self) -> Vec<u64> {
        let procs: Vec<Arc<SpinLock<Process>>> = {
            let table = PROCESS_TABLE.lock();
            table.values().cloned().collect()
        };
        let mut out = Vec::new();
        for p in procs {
            let (pid, cg) = {
                let g = p.lock();
                (g.pid, g.cgroup.clone())
            };
            if cg.path() == self.path() {
                out.push(pid);
            }
        }
        out.sort_unstable();
        out
    }

    pub fn subtree_count(&self) -> u64 {
        self.subtree_pids().len() as u64
    }

    /// Sum of anonymous + heap VMA lengths over the subtree (the
    /// memory.current approximation: virtual anon committed, not RSS).
    pub fn subtree_anon_len(&self) -> u64 {
        let procs: Vec<Arc<SpinLock<Process>>> = {
            let table = PROCESS_TABLE.lock();
            table.values().cloned().collect()
        };
        let mut total: u64 = 0;
        for p in procs {
            let g = p.lock();
            if !g.cgroup.is_descendant_of(self) {
                continue;
            }
            for v in g.mm.vmas.lock().vmas.iter() {
                if matches!(
                    v.kind,
                    crate::memory::vma::VmaKind::Anonymous | crate::memory::vma::VmaKind::Heap
                ) {
                    total = total.saturating_add(v.end.saturating_sub(v.start));
                }
            }
        }
        total
    }

    /// Hierarchical cpu usage: own ticks + descendants'.
    pub fn subtree_usage_usec(&self) -> u64 {
        let mut total = self.usage_usec.load(Ordering::Relaxed);
        let kids: Vec<Arc<Cgroup>> = self.children.lock().values().cloned().collect();
        for k in kids {
            total = total.saturating_add(k.subtree_usage_usec());
        }
        total
    }
}

static GLOBAL_ROOT: SpinLock<Option<Arc<Cgroup>>> = SpinLock::new(None);

pub fn global_root() -> Arc<Cgroup> {
    let mut g = GLOBAL_ROOT.lock();
    if let Some(r) = g.as_ref() {
        return r.clone();
    }
    let r = Cgroup::new_root();
    *g = Some(r.clone());
    r
}

/// Charge 1ms (1000usec) of runtime to a cgroup (timer tick hook).
pub fn account_tick(cg: &Cgroup) {
    cg.usage_usec.fetch_add(1000, Ordering::Relaxed);
}

/// pids enforcement: may `parent_cg`'s process create a new process?
/// Checks pids.max on the cgroup and every ancestor (subtree counts).
pub fn check_pids_limit(parent_cg: &Arc<Cgroup>) -> bool {
    for anc in parent_cg.ancestors_incl_self() {
        let max = anc.pids_max.load(Ordering::Relaxed);
        if max >= 0 && anc.subtree_count() >= max as u64 {
            anc.pids_events_max.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    true
}

/// memory enforcement for an anonymous allocation of `add` bytes on
/// behalf of `cg`: checks memory.max on the cgroup and ancestors
/// against hierarchical anon committed + add.
pub fn check_memory_charge(cg: &Arc<Cgroup>, add: u64) -> bool {
    for anc in cg.ancestors_incl_self() {
        let max = anc.mem_max.load(Ordering::Relaxed);
        if max >= 0 {
            let cur = anc.subtree_anon_len();
            if cur.saturating_add(add) > max as u64 {
                anc.mem_events_max.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
    }
    true
}

// ────────────────────────────────────────────────────────────────────
// Filesystem nodes
// ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum CgFile {
    Controllers,
    SubtreeControl,
    Procs,
    Threads,
    Kill,
    Freeze,
    Events,
    MaxDepth,
    MaxDescendants,
    PidsMax,
    PidsCurrent,
    PidsEvents,
    MemoryMax,
    MemoryCurrent,
    MemoryEvents,
    CpuWeight,
    CpuMax,
    CpuStat,
}

impl CgFile {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "cgroup.controllers" => Self::Controllers,
            "cgroup.subtree_control" => Self::SubtreeControl,
            "cgroup.procs" => Self::Procs,
            "cgroup.threads" => Self::Threads,
            "cgroup.kill" => Self::Kill,
            "cgroup.freeze" => Self::Freeze,
            "cgroup.events" => Self::Events,
            "cgroup.max.depth" => Self::MaxDepth,
            "cgroup.max.descendants" => Self::MaxDescendants,
            "pids.max" => Self::PidsMax,
            "pids.current" => Self::PidsCurrent,
            "pids.events" => Self::PidsEvents,
            "memory.max" => Self::MemoryMax,
            "memory.current" => Self::MemoryCurrent,
            "memory.events" => Self::MemoryEvents,
            "cpu.weight" => Self::CpuWeight,
            "cpu.max" => Self::CpuMax,
            "cpu.stat" => Self::CpuStat,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Controllers => "cgroup.controllers",
            Self::SubtreeControl => "cgroup.subtree_control",
            Self::Procs => "cgroup.procs",
            Self::Threads => "cgroup.threads",
            Self::Kill => "cgroup.kill",
            Self::Freeze => "cgroup.freeze",
            Self::Events => "cgroup.events",
            Self::MaxDepth => "cgroup.max.depth",
            Self::MaxDescendants => "cgroup.max.descendants",
            Self::PidsMax => "pids.max",
            Self::PidsCurrent => "pids.current",
            Self::PidsEvents => "pids.events",
            Self::MemoryMax => "memory.max",
            Self::MemoryCurrent => "memory.current",
            Self::MemoryEvents => "memory.events",
            Self::CpuWeight => "cpu.weight",
            Self::CpuMax => "cpu.max",
            Self::CpuStat => "cpu.stat",
        }
    }

    fn writable(self) -> bool {
        matches!(
            self,
            Self::SubtreeControl
                | Self::Procs
                | Self::Threads
                | Self::Kill
                | Self::Freeze
                | Self::PidsMax
                | Self::MemoryMax
                | Self::CpuWeight
                | Self::CpuMax
        )
    }

    const ALL: &'static [CgFile] = &[
        Self::Controllers,
        Self::SubtreeControl,
        Self::Procs,
        Self::Threads,
        Self::Kill,
        Self::Freeze,
        Self::Events,
        Self::MaxDepth,
        Self::MaxDescendants,
        Self::PidsMax,
        Self::PidsCurrent,
        Self::PidsEvents,
        Self::MemoryMax,
        Self::MemoryCurrent,
        Self::MemoryEvents,
        Self::CpuWeight,
        Self::CpuMax,
        Self::CpuStat,
    ];
}

pub struct CgroupDirNode {
    cg: Arc<Cgroup>,
}

pub fn root_dir_node() -> Arc<dyn FileNode> {
    Arc::new(CgroupDirNode { cg: global_root() })
}

pub fn dir_node_for(cg: Arc<Cgroup>) -> Arc<dyn FileNode> {
    Arc::new(CgroupDirNode { cg })
}

impl FileNode for CgroupDirNode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize, u64> {
        Err(crate::arch::x86_64::syscalls::EISDIR)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, u64> {
        Err(crate::arch::x86_64::syscalls::EISDIR)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn FileNode>, u64> {
        if let Some(child) = self.cg.children.lock().get(name).cloned() {
            return Ok(Arc::new(CgroupDirNode { cg: child }));
        }
        if let Some(kind) = CgFile::from_name(name) {
            return Ok(Arc::new(CgroupFileNode {
                cg: self.cg.clone(),
                kind,
            }));
        }
        Err(crate::arch::x86_64::syscalls::ENOENT)
    }

    fn create(
        &self,
        name: &str,
        is_dir: bool,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        if !is_dir {
            return Err(crate::arch::x86_64::syscalls::EACCES);
        }
        if name.is_empty() || name.contains('/') || CgFile::from_name(name).is_some() {
            return Err(crate::arch::x86_64::syscalls::EINVAL);
        }
        let mut children = self.cg.children.lock();
        if children.contains_key(name) {
            return Err(crate::arch::x86_64::syscalls::EEXIST);
        }
        let child = Arc::new(Cgroup::new(name, Some(Arc::downgrade(&self.cg))));
        children.insert(name.to_string(), child.clone());
        Ok(Arc::new(CgroupDirNode { cg: child }))
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(crate::arch::x86_64::syscalls::EINVAL)
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        st.st_mode = 0o40000 | 0o755;
        st.st_nlink = 2;
        st
    }

    fn is_dir(&self) -> bool {
        true
    }

    fn size(&self) -> usize {
        0
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        let mut out: Vec<(String, bool)> = self
            .cg
            .children
            .lock()
            .keys()
            .map(|n| (n.clone(), true))
            .collect();
        for f in CgFile::ALL {
            out.push((f.name().to_string(), false));
        }
        Ok(out)
    }

    fn unlink(&self, name: &str) -> Result<(), u64> {
        let child = {
            let children = self.cg.children.lock();
            match children.get(name) {
                Some(c) => c.clone(),
                None => {
                    if CgFile::from_name(name).is_some() {
                        return Err(crate::arch::x86_64::syscalls::EINVAL);
                    }
                    return Err(crate::arch::x86_64::syscalls::ENOENT);
                }
            }
        };
        if !child.children.lock().is_empty() {
            return Err(crate::arch::x86_64::syscalls::ENOTEMPTY);
        }
        if !child.direct_pids().is_empty() {
            return Err(crate::arch::x86_64::syscalls::EBUSY);
        }
        self.cg.children.lock().remove(name);
        Ok(())
    }
}

pub struct CgroupFileNode {
    cg: Arc<Cgroup>,
    kind: CgFile,
}

fn parse_u64(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok()
}

fn parse_mem_size(s: &str) -> Option<i64> {
    let t = s.trim();
    if t == "max" {
        return Some(-1);
    }
    let (digits, mult): (&str, i64) = match t.chars().last() {
        Some('K') | Some('k') => (&t[..t.len() - 1], 1024),
        Some('M') | Some('m') => (&t[..t.len() - 1], 1024 * 1024),
        Some('G') | Some('g') => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        Some('T') | Some('t') => (&t[..t.len() - 1], 1024i64 * 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    digits.trim().parse::<i64>().ok().map(|v| v.saturating_mul(mult))
}

impl CgroupFileNode {
    fn content(&self) -> String {
        let cg = &self.cg;
        match self.kind {
            CgFile::Controllers => {
                let mask = if cg.parent.is_none() {
                    CONTROLLERS_ALL
                } else {
                    cg.parent_arc()
                        .map(|p| p.subtree_control.load(Ordering::Relaxed))
                        .unwrap_or(0)
                };
                let names = controller_names(mask);
                if names.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", names.join(" "))
                }
            }
            CgFile::SubtreeControl => {
                let names = controller_names(cg.subtree_control.load(Ordering::Relaxed));
                if names.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", names.join(" "))
                }
            }
            CgFile::Procs => cg
                .direct_pids()
                .iter()
                .map(|p| format!("{}\n", p))
                .collect::<Vec<_>>()
                .join(""),
            CgFile::Threads => {
                let procs: Vec<Arc<SpinLock<Process>>> = {
                    let table = PROCESS_TABLE.lock();
                    table.values().cloned().collect()
                };
                let mut tids: Vec<u64> = Vec::new();
                for p in procs {
                    let g = p.lock();
                    if Arc::ptr_eq(&g.cgroup, cg) || g.cgroup.path() == cg.path() {
                        if g.threads.is_empty() {
                            tids.push(g.pid);
                        } else {
                            tids.extend(g.threads.keys().copied());
                        }
                    }
                }
                tids.sort_unstable();
                tids.iter().map(|t| format!("{}\n", t)).collect::<Vec<_>>().join("")
            }
            CgFile::Kill => String::new(),
            CgFile::Freeze => format!("{}\n", cg.frozen.load(Ordering::Relaxed) as u32),
            CgFile::Events => format!(
                "populated {}\nfrozen {}\n",
                (cg.subtree_count() > 0) as u32,
                cg.frozen.load(Ordering::Relaxed) as u32
            ),
            CgFile::MaxDepth | CgFile::MaxDescendants => "max\n".to_string(),
            CgFile::PidsMax => match cg.pids_max.load(Ordering::Relaxed) {
                -1 => "max\n".to_string(),
                v => format!("{}\n", v),
            },
            CgFile::PidsCurrent => format!("{}\n", cg.subtree_count()),
            CgFile::PidsEvents => format!("max {}\n", cg.pids_events_max.load(Ordering::Relaxed)),
            CgFile::MemoryMax => match cg.mem_max.load(Ordering::Relaxed) {
                -1 => "max\n".to_string(),
                v => format!("{}\n", v),
            },
            CgFile::MemoryCurrent => format!("{}\n", cg.subtree_anon_len()),
            CgFile::MemoryEvents => {
                format!("max {}\n", cg.mem_events_max.load(Ordering::Relaxed))
            }
            CgFile::CpuWeight => format!("{}\n", cg.cpu_weight.load(Ordering::Relaxed)),
            CgFile::CpuMax => {
                let q = cg.cpu_quota.load(Ordering::Relaxed);
                let p = cg.cpu_period.load(Ordering::Relaxed);
                if q < 0 {
                    format!("max {}\n", p)
                } else {
                    format!("{} {}\n", q, p)
                }
            }
            CgFile::CpuStat => {
                let u = cg.subtree_usage_usec();
                format!(
                    "usage_usec {}\nuser_usec {}\nsystem_usec 0\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n",
                    u, u
                )
            }
        }
    }

    fn do_write(&self, data: &[u8]) -> Result<usize, u64> {
        if !self.kind.writable() {
            return Err(crate::arch::x86_64::syscalls::EACCES);
        }
        let text = String::from_utf8_lossy(data);
        let trimmed = text.trim();
        let cg = &self.cg;
        match self.kind {
            CgFile::SubtreeControl => {
                let mut mask = cg.subtree_control.load(Ordering::Relaxed);
                let mut enabling = false;
                for tok in trimmed.split_whitespace() {
                    let (on, name) = if let Some(n) = tok.strip_prefix('+') {
                        (true, n)
                    } else if let Some(n) = tok.strip_prefix('-') {
                        (false, n)
                    } else {
                        (true, tok)
                    };
                    let Some(bit) = controller_bit(name) else {
                        return Err(crate::arch::x86_64::syscalls::EINVAL);
                    };
                    if on {
                        if mask & bit == 0 {
                            enabling = true;
                        }
                        mask |= bit;
                    } else {
                        mask &= !bit;
                    }
                }
                if enabling && !cg.direct_pids().is_empty() {
                    // no-internal-process rule (root included, as Linux)
                    return Err(crate::arch::x86_64::syscalls::EINVAL);
                }
                cg.subtree_control.store(mask, Ordering::Relaxed);
            }
            CgFile::Procs => {
                let pid = parse_u64(trimmed.split_whitespace().next().unwrap_or(""))
                    .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                let proc = {
                    let table = PROCESS_TABLE.lock();
                    table.get(&pid).cloned()
                };
                let proc = proc.ok_or(crate::arch::x86_64::syscalls::ESRCH)?;
                proc.lock().cgroup = cg.clone();
            }
            CgFile::Threads => {
                let tid = parse_u64(trimmed.split_whitespace().next().unwrap_or(""))
                    .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                let procs: Vec<Arc<SpinLock<Process>>> = {
                    let table = PROCESS_TABLE.lock();
                    table.values().cloned().collect()
                };
                let mut found = false;
                for p in procs {
                    let mut g = p.lock();
                    if g.pid == tid || g.threads.contains_key(&tid) {
                        g.cgroup = cg.clone();
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(crate::arch::x86_64::syscalls::ESRCH);
                }
            }
            CgFile::Kill => {
                if trimmed != "1" {
                    return Err(crate::arch::x86_64::syscalls::EINVAL);
                }
                for pid in cg.subtree_pids() {
                    // Clone first: scrutinee guard would hold
                    // PROCESS_TABLE across the per-process lock.
                    let p = PROCESS_TABLE.lock().get(&pid).cloned();
                    if let Some(p) = p {
                        p.lock().pending |= 1u64 << 8; // SIGKILL
                    }
                    crate::tasks::wake_blocked_for_pid(pid);
                }
            }
            CgFile::Freeze => match trimmed {
                "1" => cg.frozen.store(true, Ordering::Relaxed),
                "0" => cg.frozen.store(false, Ordering::Relaxed),
                _ => return Err(crate::arch::x86_64::syscalls::EINVAL),
            },
            CgFile::PidsMax => {
                if trimmed == "max" {
                    cg.pids_max.store(-1, Ordering::Relaxed);
                } else {
                    let v = parse_u64(trimmed)
                        .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                    cg.pids_max.store(v as i64, Ordering::Relaxed);
                }
            }
            CgFile::MemoryMax => {
                let v = parse_mem_size(trimmed)
                    .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                cg.mem_max.store(v, Ordering::Relaxed);
            }
            CgFile::CpuWeight => {
                let v = parse_u64(trimmed)
                    .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                if !(1..=10000).contains(&v) {
                    return Err(crate::arch::x86_64::syscalls::EINVAL);
                }
                cg.cpu_weight.store(v as u32, Ordering::Relaxed);
            }
            CgFile::CpuMax => {
                let mut toks = trimmed.split_whitespace();
                let q_tok = toks.next().ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                let quota: i64 = if q_tok == "max" {
                    -1
                } else {
                    let v = parse_u64(q_tok)
                        .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                    if v == 0 {
                        return Err(crate::arch::x86_64::syscalls::EINVAL);
                    }
                    v as i64
                };
                cg.cpu_quota.store(quota, Ordering::Relaxed);
                if let Some(p_tok) = toks.next() {
                    let p = parse_u64(p_tok)
                        .ok_or(crate::arch::x86_64::syscalls::EINVAL)?;
                    if p == 0 {
                        return Err(crate::arch::x86_64::syscalls::EINVAL);
                    }
                    cg.cpu_period.store(p, Ordering::Relaxed);
                }
            }
            _ => unreachable!(),
        }
        Ok(data.len())
    }
}

impl FileNode for CgroupFileNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        let content = self.content();
        let bytes = content.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(bytes.len() - offset);
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        if offset != 0 {
            return Err(crate::arch::x86_64::syscalls::EINVAL);
        }
        self.do_write(buf)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::arch::x86_64::syscalls::ENOTDIR)
    }

    fn create(
        &self,
        _name: &str,
        _is_dir: bool,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::arch::x86_64::syscalls::EACCES)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(crate::arch::x86_64::syscalls::EINVAL)
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        let mode = if self.kind.writable() { 0o644 } else { 0o444 };
        st.st_mode = 0o100000 | mode;
        st.st_nlink = 1;
        st.st_size = self.content().len() as i64;
        st
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn size(&self) -> usize {
        self.content().len()
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        Err(crate::arch::x86_64::syscalls::ENOTDIR)
    }
}
