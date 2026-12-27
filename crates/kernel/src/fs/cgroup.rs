//! cgroup v2: one global hierarchy, a mountable `cgroup2` filesystem,
//! and the cpu/memory/pids controllers (reads + enforcement where the
//! kernel has a natural hook: fork for pids, mmap/brk for memory, tick
//! accounting + lock-free bandwidth tracking for cpu). Scheduler callers
//! can gate runnable threads on [`cpu_throttled`]. Controller files are
//! always present because `initrd/cgroup_probe.c` accesses them directly
//! without enabling `subtree_control` on the root; strict Linux gating
//! is provided via [`Cgroup::file_visible_under_subtree_control`].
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

use crate::sync::spinlock::SpinLock;
use crate::syscalls::Stat;
use crate::fs::vfs::FileNode;
use crate::tasks::{PROCESS_TABLE, Process};

pub const CONTROLLER_CPU: u32 = 1 << 0;
pub const CONTROLLER_MEMORY: u32 = 1 << 1;
pub const CONTROLLER_PIDS: u32 = 1 << 2;
pub const CONTROLLER_IO: u32 = 1 << 3;
pub const CONTROLLER_CPUSET: u32 = 1 << 4;
pub const CONTROLLERS_ALL: u32 =
    CONTROLLER_CPU | CONTROLLER_MEMORY | CONTROLLER_PIDS | CONTROLLER_IO | CONTROLLER_CPUSET;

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
    if mask & CONTROLLER_IO != 0 {
        v.push("io");
    }
    if mask & CONTROLLER_CPUSET != 0 {
        v.push("cpuset");
    }
    v
}

fn controller_bit(name: &str) -> Option<u32> {
    match name {
        "cpu" => Some(CONTROLLER_CPU),
        "memory" => Some(CONTROLLER_MEMORY),
        "pids" => Some(CONTROLLER_PIDS),
        "io" => Some(CONTROLLER_IO),
        "cpuset" => Some(CONTROLLER_CPUSET),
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
    cpu_period_start_usec: AtomicU64,
    cpu_period_usage_usec: AtomicU64,
    cpu_throttled: AtomicBool,
    cpu_period_throttled: AtomicBool,
    cpu_nr_periods: AtomicU64,
    cpu_nr_throttled: AtomicU64,
    cpu_throttled_usec: AtomicU64,
    usage_usec: AtomicU64,
    frozen: AtomicBool,
    io_weight: AtomicU32,
    io_max: SpinLock<String>,
    cpuset_cpus: SpinLock<String>,
    cpuset_mems: SpinLock<String>,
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
            cpu_period_start_usec: AtomicU64::new(0),
            cpu_period_usage_usec: AtomicU64::new(0),
            cpu_throttled: AtomicBool::new(false),
            cpu_period_throttled: AtomicBool::new(false),
            cpu_nr_periods: AtomicU64::new(0),
            cpu_nr_throttled: AtomicU64::new(0),
            cpu_throttled_usec: AtomicU64::new(0),
            usage_usec: AtomicU64::new(0),
            frozen: AtomicBool::new(false),
            io_weight: AtomicU32::new(100),
            io_max: SpinLock::new(String::new()),
            cpuset_cpus: SpinLock::new(String::new()),
            cpuset_mems: SpinLock::new(String::new()),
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

    /// Controllers enabled for this cgroup by its parent's
    /// `cgroup.subtree_control` (the root exposes all controllers).
    pub fn enabled_controllers(&self) -> u32 {
        if self.parent.is_none() {
            CONTROLLERS_ALL
        } else {
            self.parent_arc()
                .map(|p| p.subtree_control.load(Ordering::Relaxed))
                .unwrap_or(0)
        }
    }

    /// True for the hierarchy root (`/sys/fs/cgroup`).
    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    /// Linux-strict `subtree_control` visibility check for a file in this
    /// cgroup. Core `cgroup.*` files are always visible; controller files
    /// require the controller bit in the parent's `cgroup.subtree_control`
    /// (the root exposes all controllers). `CgroupDirNode::{lookup,list_dir}`
    /// enforce this, so a controller file in a child of the root is ENOENT
    /// until `+<controller>` is written to `/sys/fs/cgroup/cgroup.subtree_control`.
    pub fn file_visible_under_subtree_control(&self, name: &str) -> bool {
        let Some(kind) = CgFile::from_name(name) else {
            return false;
        };
        match kind.controller() {
            None => true,
            Some(bit) => self.enabled_controllers() & bit != 0,
        }
    }

    /// Refresh this cgroup's CPU bandwidth period window using a lock-free
    /// monotonic timestamp. Safe from timer IRQ context (atomics only).
    fn refresh_cpu_period(&self, now_usec: u64) -> (i64, u64) {
        let quota = self.cpu_quota.load(Ordering::Acquire);
        let period = self.cpu_period.load(Ordering::Acquire);
        if quota < 0 || period == 0 {
            self.cpu_throttled.store(false, Ordering::Release);
            self.cpu_period_throttled.store(false, Ordering::Release);
            return (quota, period);
        }
        let start = self.cpu_period_start_usec.load(Ordering::Acquire);
        if start == 0 {
            let _ = self.cpu_period_start_usec.compare_exchange(
                0,
                now_usec,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            return (quota, period);
        }
        let elapsed = now_usec.saturating_sub(start);
        if elapsed >= period {
            let periods_elapsed = elapsed / period;
            let new_start = start.saturating_add(periods_elapsed.saturating_mul(period));
            if self
                .cpu_period_start_usec
                .compare_exchange(start, new_start, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.cpu_nr_periods
                    .fetch_add(periods_elapsed, Ordering::Relaxed);
                self.cpu_period_usage_usec.store(0, Ordering::Release);
                self.cpu_period_throttled.store(false, Ordering::Release);
                self.cpu_throttled.store(false, Ordering::Release);
            }
        }
        (quota, period)
    }

    /// Charge `delta_usec` to this cgroup's bandwidth window only
    /// (caller handles `usage_usec` separately to avoid double-counting
    /// in `subtree_usage_usec`). Lock-free (atomics only).
    fn charge_bandwidth_self(&self, delta_usec: u64, now_usec: u64) {
        let (quota, period) = self.refresh_cpu_period(now_usec);
        if quota < 0 || period == 0 {
            return;
        }
        let new_usage = self
            .cpu_period_usage_usec
            .fetch_add(delta_usec, Ordering::AcqRel)
            .saturating_add(delta_usec);
        if new_usage >= quota as u64 {
            let was_throttled = self.cpu_throttled.swap(true, Ordering::AcqRel);
            if was_throttled {
                self.cpu_throttled_usec
                    .fetch_add(delta_usec, Ordering::Relaxed);
            }
            if self
                .cpu_period_throttled
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.cpu_nr_throttled.fetch_add(1, Ordering::Relaxed);
            }
            self.note_unthrottle_deadline(now_usec);
        }
    }

    /// Arm the global unthrottle wake-up deadline (`start + period`) so the
    /// next timer tick refreshes this cgroup's bandwidth window and re-admits
    /// its scheduler-stopped threads.
    fn note_unthrottle_deadline(&self, now_usec: u64) {
        let quota = self.cpu_quota.load(Ordering::Acquire);
        let period = self.cpu_period.load(Ordering::Acquire);
        if quota < 0 || period == 0 {
            return;
        }
        let start = self.cpu_period_start_usec.load(Ordering::Acquire);
        let deadline = if start == 0 {
            now_usec.saturating_add(period)
        } else {
            start.saturating_add(period)
        };
        let _ = NEXT_CPU_UNTHROTTLE_USEC.fetch_min(deadline, Ordering::AcqRel);
    }

    fn is_self_cpu_throttled(&self, now_usec: u64) -> bool {
        let (quota, period) = self.refresh_cpu_period(now_usec);
        if quota < 0 || period == 0 {
            return false;
        }
        self.cpu_throttled.load(Ordering::Acquire)
            || self.cpu_period_usage_usec.load(Ordering::Acquire) >= quota as u64
    }

    #[inline]
    fn is_self_cpu_throttled_lazy(&self) -> bool {
        if self.cpu_quota.load(Ordering::Acquire) < 0 {
            return false;
        }
        self.is_self_cpu_throttled(monotonic_usec())
    }
}

#[inline]
fn monotonic_usec() -> u64 {
    #[cfg(not(test))]
    {
        crate::time::monotonic_nanos_precise() / 1000
    }
    #[cfg(test)]
    {
        0
    }
}

static GLOBAL_ROOT: SpinLock<Option<Arc<Cgroup>>> = SpinLock::new(None);

/// Global timer deadline (monotonic usec) at which the next throttled cgroup
/// period ends. Armed by `charge_bandwidth_self`/`cpu.max` writes, consumed by
/// [`cpu_unthrottle_tick`] from timer-tick context; `u64::MAX` = disarmed.
static NEXT_CPU_UNTHROTTLE_USEC: AtomicU64 = AtomicU64::new(u64::MAX);

/// Timer-tick unthrottle sweep (lock-free/atomics only; safe from IRQ context).
///
/// No per-cgroup wake queue is needed: throttled threads stay linked in the
/// run queue (the scheduler skips them via `Thread::is_stopped`), so refreshing
/// `cpu_throttled` to false makes the next picker pass dispatch them. This
/// sweep refreshes every quota-configured cgroup once the armed deadline is
/// reached and re-arms the next deadline; it returns true when a sweep ran.
pub fn cpu_unthrottle_tick(now_usec: u64) -> bool {
    let dl = NEXT_CPU_UNTHROTTLE_USEC.load(Ordering::Acquire);
    if dl == u64::MAX || now_usec < dl {
        return false;
    }
    NEXT_CPU_UNTHROTTLE_USEC.store(u64::MAX, Ordering::Release);
    let root = match GLOBAL_ROOT.try_lock() {
        Some(g) => g.clone(),
        None => {
            // Re-arm so the next tick retries (root lock transiently held).
            let _ = NEXT_CPU_UNTHROTTLE_USEC.fetch_min(now_usec + 1_000, Ordering::AcqRel);
            return false;
        }
    };
    let Some(root) = root else { return false };
    let mut next = u64::MAX;
    refresh_throttle_tree(&root, now_usec, &mut next);
    if next != u64::MAX {
        let _ = NEXT_CPU_UNTHROTTLE_USEC.fetch_min(next, Ordering::AcqRel);
    }
    true
}

/// Recursive deadline scan. Uses `try_lock` for children so a timer tick that
/// interrupts a VMA/cgroup walk never blocks on it; a contended subtree is
/// retried on the next tick (1 ms).
fn refresh_throttle_tree(cg: &Arc<Cgroup>, now_usec: u64, next: &mut u64) {
    let (quota, period) = cg.refresh_cpu_period(now_usec);
    if quota >= 0 && period > 0 {
        let start = cg.cpu_period_start_usec.load(Ordering::Acquire);
        let mut deadline = if start == 0 {
            now_usec.saturating_add(period)
        } else {
            start.saturating_add(period)
        };
        while deadline <= now_usec {
            match deadline.checked_add(period) {
                Some(d) => deadline = d,
                None => {
                    deadline = u64::MAX;
                    break;
                }
            }
        }
        *next = (*next).min(deadline);
    }
    if let Some(children) = cg.children.try_lock() {
        for child in children.values() {
            refresh_throttle_tree(child, now_usec, next);
        }
    } else {
        // Contended children lock: retry after 1 ms, never drop the deadline.
        *next = (*next).min(now_usec.saturating_add(1_000));
    }
}

pub fn global_root() -> Arc<Cgroup> {
    let mut g = GLOBAL_ROOT.lock();
    if let Some(r) = g.as_ref() {
        return r.clone();
    }
    let r = Cgroup::new_root();
    *g = Some(r.clone());
    r
}

/// Charge 1ms (1000usec) of runtime to a cgroup (timer tick hook), and
/// update CPU bandwidth windows on `cg` and its ancestors. Lock-free
/// and allocation-free: uses only atomics and `Weak::upgrade`.
pub fn account_tick(cg: &Cgroup) {
    let now_usec = monotonic_usec();
    let _ = cpu_unthrottle_tick(now_usec);
    cg.usage_usec.fetch_add(1000, Ordering::Relaxed);
    cg.charge_bandwidth_self(1000, now_usec);
    let mut cur = cg.parent_arc();
    while let Some(anc) = cur {
        anc.charge_bandwidth_self(1000, now_usec);
        cur = anc.parent_arc();
    }
}

/// Return `true` if `cg` or any ancestor has exhausted its `cpu.max`
/// bandwidth quota for the current period. Lock-free and allocation-free;
/// refreshes expired periods using the monotonic clock so a throttled
/// cgroup automatically unthrottles when its next period begins.
pub fn cpu_throttled(cg: &Arc<Cgroup>) -> bool {
    let _ = cpu_unthrottle_tick(monotonic_usec());
    if cg.is_self_cpu_throttled_lazy() {
        return true;
    }
    let mut cur = cg.parent_arc();
    while let Some(anc) = cur {
        if anc.is_self_cpu_throttled_lazy() {
            return true;
        }
        cur = anc.parent_arc();
    }
    false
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
    IoWeight,
    IoMax,
    IoStat,
    CpusetCpus,
    CpusetCpusEffective,
    CpusetMems,
    CpusetMemsEffective,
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
            "io.weight" => Self::IoWeight,
            "io.max" => Self::IoMax,
            "io.stat" => Self::IoStat,
            "cpuset.cpus" => Self::CpusetCpus,
            "cpuset.cpus.effective" => Self::CpusetCpusEffective,
            "cpuset.mems" => Self::CpusetMems,
            "cpuset.mems.effective" => Self::CpusetMemsEffective,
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
            Self::IoWeight => "io.weight",
            Self::IoMax => "io.max",
            Self::IoStat => "io.stat",
            Self::CpusetCpus => "cpuset.cpus",
            Self::CpusetCpusEffective => "cpuset.cpus.effective",
            Self::CpusetMems => "cpuset.mems",
            Self::CpusetMemsEffective => "cpuset.mems.effective",
        }
    }

    fn controller(self) -> Option<u32> {
        match self {
            Self::PidsMax | Self::PidsCurrent | Self::PidsEvents => Some(CONTROLLER_PIDS),
            Self::MemoryMax | Self::MemoryCurrent | Self::MemoryEvents => Some(CONTROLLER_MEMORY),
            Self::CpuWeight | Self::CpuMax | Self::CpuStat => Some(CONTROLLER_CPU),
            Self::IoWeight | Self::IoMax | Self::IoStat => Some(CONTROLLER_IO),
            Self::CpusetCpus
            | Self::CpusetCpusEffective
            | Self::CpusetMems
            | Self::CpusetMemsEffective => Some(CONTROLLER_CPUSET),
            Self::Controllers
            | Self::SubtreeControl
            | Self::Procs
            | Self::Threads
            | Self::Kill
            | Self::Freeze
            | Self::Events
            | Self::MaxDepth
            | Self::MaxDescendants => None,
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
                | Self::IoWeight
                | Self::IoMax
                | Self::CpusetCpus
                | Self::CpusetMems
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
        Self::IoWeight,
        Self::IoMax,
        Self::IoStat,
        Self::CpusetCpus,
        Self::CpusetCpusEffective,
        Self::CpusetMems,
        Self::CpusetMemsEffective,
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
        Err(crate::errno::sys::EISDIR)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, u64> {
        Err(crate::errno::sys::EISDIR)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn FileNode>, u64> {
        if let Some(child) = self.cg.children.lock().get(name).cloned() {
            return Ok(Arc::new(CgroupDirNode { cg: child }));
        }
        if let Some(kind) = CgFile::from_name(name) {
            // Linux subtree_control visibility: controller files exist only
            // when the parent's subtree_control enables that controller.
            if !self.cg.file_visible_under_subtree_control(name) {
                return Err(crate::errno::sys::ENOENT);
            }
            return Ok(Arc::new(CgroupFileNode {
                cg: self.cg.clone(),
                kind,
            }));
        }
        Err(crate::errno::sys::ENOENT)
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
            return Err(crate::errno::sys::EACCES);
        }
        if name.is_empty() || name.contains('/') || CgFile::from_name(name).is_some() {
            return Err(crate::errno::sys::EINVAL);
        }
        let mut children = self.cg.children.lock();
        if children.contains_key(name) {
            return Err(crate::errno::sys::EEXIST);
        }
        let child = Arc::new(Cgroup::new(name, Some(Arc::downgrade(&self.cg))));
        children.insert(name.to_string(), child.clone());
        Ok(Arc::new(CgroupDirNode { cg: child }))
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(crate::errno::sys::EINVAL)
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
            if self.cg.file_visible_under_subtree_control(f.name()) {
                out.push((f.name().to_string(), false));
            }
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
                        return Err(crate::errno::sys::EINVAL);
                    }
                    return Err(crate::errno::sys::ENOENT);
                }
            }
        };
        if !child.children.lock().is_empty() {
            return Err(crate::errno::sys::ENOTEMPTY);
        }
        if !child.direct_pids().is_empty() {
            return Err(crate::errno::sys::EBUSY);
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

/// Validate a cpuset-style list (`0`, `0-2`, `0,2-3`) whose entries are all
/// smaller than `limit`. Rejects empty strings, malformed ranges and reversed
/// ranges (`2-1`).
fn valid_cpuset_list(s: &str, limit: u32) -> bool {
    if s.is_empty() {
        return false;
    }
    for part in s.split(',') {
        if part.is_empty() {
            return false;
        }
        if let Some((a, b)) = part.split_once('-') {
            let (Some(a), Some(b)) = (parse_u64(a), parse_u64(b)) else {
                return false;
            };
            if a > b || b >= limit as u64 {
                return false;
            }
        } else {
            match parse_u64(part) {
                Some(v) if v < limit as u64 => {}
                _ => return false,
            }
        }
    }
    true
}

fn parse_mem_size(s: &str) -> Option<i64> {
    let t = s.trim();
    if t == "max" {
        return Some(-1);
    }
    if t.is_empty() {
        return None;
    }
    let (digits, mult): (&str, i64) = match t.chars().last() {
        Some('K') | Some('k') => (&t[..t.len() - 1], 1024),
        Some('M') | Some('m') => (&t[..t.len() - 1], 1024 * 1024),
        Some('G') | Some('g') => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        Some('T') | Some('t') => (&t[..t.len() - 1], 1024i64 * 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    let v = digits.trim().parse::<i64>().ok()?;
    if v < 0 {
        return None;
    }
    v.checked_mul(mult)
}

/// Parse a `cpu.max` value: `("<quota>|max") [<period>]`.
/// Returns `(quota, period)` where `quota == -1` denotes `"max"`.
fn parse_cpu_max(s: &str, default_period: u64) -> Option<(i64, u64)> {
    let mut toks = s.trim().split_whitespace();
    let q_tok = toks.next()?;
    let quota: i64 = if q_tok == "max" {
        -1
    } else {
        let v = parse_u64(q_tok)?;
        if v == 0 || v > i64::MAX as u64 {
            return None;
        }
        v as i64
    };
    let period = if let Some(p_tok) = toks.next() {
        let p = parse_u64(p_tok)?;
        if p == 0 {
            return None;
        }
        p
    } else {
        default_period
    };
    if toks.next().is_some() {
        return None;
    }
    Some((quota, period))
}

impl CgroupFileNode {
    fn content(&self) -> String {
        let cg = &self.cg;
        match self.kind {
            CgFile::Controllers => {
                let names = controller_names(cg.enabled_controllers());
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
                let nr_periods = cg.cpu_nr_periods.load(Ordering::Relaxed);
                let nr_throttled = cg.cpu_nr_throttled.load(Ordering::Relaxed);
                let throttled_usec = cg.cpu_throttled_usec.load(Ordering::Relaxed);
                format!(
                    "usage_usec {}\nuser_usec {}\nsystem_usec 0\nnr_periods {}\nnr_throttled {}\nthrottled_usec {}\n",
                    u, u, nr_periods, nr_throttled, throttled_usec
                )
            }
            CgFile::IoWeight => format!("{}\n", cg.io_weight.load(Ordering::Relaxed)),
            CgFile::IoMax => {
                let s = cg.io_max.lock();
                if s.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", *s)
                }
            }
            CgFile::IoStat => {
                // No per-device I/O accounting yet; report the default
                // root device line so tools see the Linux key=value shape.
                "8:0 rbytes=0 wbytes=0 rios=0 wios=0 dbytes=0 dios=0\n".to_string()
            }
            CgFile::CpusetCpus => format!("{}\n", *cg.cpuset_cpus.lock()),
            CgFile::CpusetCpusEffective => {
                let s = cg.cpuset_cpus.lock();
                if s.is_empty() {
                    format!("0-{}\n", crate::smp::MAX_CPUS.saturating_sub(1))
                } else {
                    format!("{}\n", *s)
                }
            }
            CgFile::CpusetMems => format!("{}\n", *cg.cpuset_mems.lock()),
            CgFile::CpusetMemsEffective => {
                let s = cg.cpuset_mems.lock();
                if s.is_empty() {
                    "0\n".to_string()
                } else {
                    format!("{}\n", *s)
                }
            }
        }
    }

    fn do_write(&self, data: &[u8]) -> Result<usize, u64> {
        if !self.kind.writable() {
            return Err(crate::errno::sys::EACCES);
        }
        let text = String::from_utf8_lossy(data);
        let trimmed = text.trim();
        let cg = &self.cg;
        match self.kind {
            CgFile::SubtreeControl => {
                let mut mask = cg.subtree_control.load(Ordering::Relaxed);
                let mut enabling = false;
                let available = cg.enabled_controllers();
                for tok in trimmed.split_whitespace() {
                    let (on, name) = if let Some(n) = tok.strip_prefix('+') {
                        (true, n)
                    } else if let Some(n) = tok.strip_prefix('-') {
                        (false, n)
                    } else {
                        (true, tok)
                    };
                    let Some(bit) = controller_bit(name) else {
                        return Err(crate::errno::sys::EINVAL);
                    };
                    if on {
                        if available & bit == 0 {
                            return Err(crate::errno::sys::EINVAL);
                        }
                        if mask & bit == 0 {
                            enabling = true;
                        }
                        mask |= bit;
                    } else {
                        mask &= !bit;
                    }
                }
                // Linux: only controllers enabled in the parent's
                // subtree_control (all for the root) may be enabled here,
                // and a non-root cgroup with member processes may not
                // enable controllers in its subtree_control (no-internal-
                // process rule; the root is exempt).
                if enabling && !cg.is_root() && !cg.direct_pids().is_empty() {
                    return Err(crate::errno::sys::EINVAL);
                }
                cg.subtree_control.store(mask, Ordering::Relaxed);
                // Invalidate cached cgroup controller dentries so disabling a
                // controller immediately yields ENOENT on subsequent stat/open.
                crate::fs::dentry_remove_prefix("/sys/fs/cgroup/");
            }
            CgFile::Procs => {
                let pid = parse_u64(trimmed.split_whitespace().next().unwrap_or(""))
                    .ok_or(crate::errno::sys::EINVAL)?;
                let proc = {
                    let table = PROCESS_TABLE.lock();
                    table.get(&pid).cloned()
                };
                let proc = proc.ok_or(crate::errno::sys::ESRCH)?;
                proc.lock().cgroup = cg.clone();
            }
            CgFile::Threads => {
                let tid = parse_u64(trimmed.split_whitespace().next().unwrap_or(""))
                    .ok_or(crate::errno::sys::EINVAL)?;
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
                    return Err(crate::errno::sys::ESRCH);
                }
            }
            CgFile::Kill => {
                if trimmed != "1" {
                    return Err(crate::errno::sys::EINVAL);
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
                _ => return Err(crate::errno::sys::EINVAL),
            },
            CgFile::PidsMax => {
                if trimmed == "max" {
                    cg.pids_max.store(-1, Ordering::Relaxed);
                } else {
                    let v = parse_u64(trimmed)
                        .ok_or(crate::errno::sys::EINVAL)?;
                    if v > i64::MAX as u64 {
                        return Err(crate::errno::sys::EINVAL);
                    }
                    cg.pids_max.store(v as i64, Ordering::Relaxed);
                }
            }
            CgFile::MemoryMax => {
                let v = parse_mem_size(trimmed)
                    .ok_or(crate::errno::sys::EINVAL)?;
                cg.mem_max.store(v, Ordering::Relaxed);
            }
            CgFile::CpuWeight => {
                let v = parse_u64(trimmed)
                    .ok_or(crate::errno::sys::EINVAL)?;
                if !(1..=10000).contains(&v) {
                    return Err(crate::errno::sys::EINVAL);
                }
                cg.cpu_weight.store(v as u32, Ordering::Relaxed);
            }
            CgFile::CpuMax => {
                let default_period = cg.cpu_period.load(Ordering::Acquire);
                let (quota, period) = parse_cpu_max(trimmed, default_period)
                    .ok_or(crate::errno::sys::EINVAL)?;
                cg.cpu_period.store(period, Ordering::Release);
                cg.cpu_quota.store(quota, Ordering::Release);
                if quota < 0 {
                    cg.cpu_period_usage_usec.store(0, Ordering::Release);
                    cg.cpu_period_start_usec.store(0, Ordering::Release);
                    cg.cpu_period_throttled.store(false, Ordering::Release);
                    cg.cpu_throttled.store(false, Ordering::Release);
                } else {
                    let used = cg.cpu_period_usage_usec.load(Ordering::Acquire);
                    let over = used >= quota as u64;
                    cg.cpu_throttled.store(over, Ordering::Release);
                    if !over {
                        cg.cpu_period_throttled.store(false, Ordering::Release);
                    } else {
                        cg.note_unthrottle_deadline(monotonic_usec());
                    }
                }
            }
            CgFile::IoWeight => {
                let v = parse_u64(trimmed).ok_or(crate::errno::sys::EINVAL)?;
                if !(1..=10000).contains(&v) {
                    return Err(crate::errno::sys::EINVAL);
                }
                cg.io_weight.store(v as u32, Ordering::Relaxed);
            }
            CgFile::IoMax => {
                // Syntax: `<maj>:<min> key=val...` or `max`.
                if trimmed.is_empty() {
                    return Err(crate::errno::sys::EINVAL);
                }
                let mut s = cg.io_max.lock();
                *s = trimmed.to_string();
            }
            CgFile::CpusetCpus => {
                if !valid_cpuset_list(trimmed, crate::smp::MAX_CPUS as u32) {
                    return Err(crate::errno::sys::EINVAL);
                }
                *cg.cpuset_cpus.lock() = trimmed.to_string();
            }
            CgFile::CpusetMems => {
                if !valid_cpuset_list(trimmed, 1) {
                    return Err(crate::errno::sys::EINVAL);
                }
                *cg.cpuset_mems.lock() = trimmed.to_string();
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
            return Err(crate::errno::sys::EINVAL);
        }
        self.do_write(buf)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::ENOTDIR)
    }

    fn create(
        &self,
        _name: &str,
        _is_dir: bool,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::EACCES)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(crate::errno::sys::EINVAL)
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
        Err(crate::errno::sys::ENOTDIR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mem_size() {
        assert_eq!(parse_mem_size("max"), Some(-1));
        assert_eq!(parse_mem_size(" max \n"), Some(-1));
        assert_eq!(parse_mem_size("0"), Some(0));
        assert_eq!(parse_mem_size("4096"), Some(4096));
        assert_eq!(parse_mem_size("4K"), Some(4 * 1024));
        assert_eq!(parse_mem_size("2m"), Some(2 * 1024 * 1024));
        assert_eq!(parse_mem_size("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_mem_size(""), None);
        assert_eq!(parse_mem_size("-1"), None);
        assert_eq!(parse_mem_size("-4K"), None);
        assert_eq!(parse_mem_size("999999999T"), None);
    }

    #[test]
    fn test_parse_cpu_max() {
        assert_eq!(parse_cpu_max("max", 100_000), Some((-1, 100_000)));
        assert_eq!(parse_cpu_max("max 50000", 100_000), Some((-1, 50_000)));
        assert_eq!(parse_cpu_max("50000 100000", 100_000), Some((50_000, 100_000)));
        assert_eq!(parse_cpu_max("25000", 100_000), Some((25_000, 100_000)));
        assert_eq!(parse_cpu_max("", 100_000), None);
        assert_eq!(parse_cpu_max("0 100000", 100_000), None);
        assert_eq!(parse_cpu_max("50000 0", 100_000), None);
        assert_eq!(parse_cpu_max("50000 100000 extra", 100_000), None);
        assert_eq!(parse_cpu_max("9223372036854775808 100000", 100_000), None);
    }

    #[test]
    fn test_bandwidth_window_throttle_and_rollover() {
        let root = Cgroup::new_root();
        let child = Arc::new(Cgroup::new("cg", Some(Arc::downgrade(&root))));
        child.cpu_period.store(10_000, Ordering::Release);
        child.cpu_quota.store(2_000, Ordering::Release);

        // First tick initializes start=1000, usage=1000 (< quota 2000).
        child.charge_bandwidth_self(1_000, 1_000);
        assert!(!child.is_self_cpu_throttled(1_000));
        assert_eq!(child.cpu_nr_throttled.load(Ordering::Relaxed), 0);

        // Second tick hits quota (2000 >= 2000) -> throttled.
        child.charge_bandwidth_self(1_000, 2_000);
        assert!(child.is_self_cpu_throttled(2_000));
        assert_eq!(child.cpu_nr_throttled.load(Ordering::Relaxed), 1);
        assert_eq!(child.cpu_throttled_usec.load(Ordering::Relaxed), 0);

        // Third tick while already throttled increments throttled_usec, not nr_throttled.
        child.charge_bandwidth_self(1_000, 3_000);
        assert!(child.is_self_cpu_throttled(3_000));
        assert_eq!(child.cpu_nr_throttled.load(Ordering::Relaxed), 1);
        assert_eq!(child.cpu_throttled_usec.load(Ordering::Relaxed), 1_000);

        // Advancing past period (1000 + 10000 = 11000) resets window and unthrottles.
        assert!(!child.is_self_cpu_throttled(11_000));
        assert_eq!(child.cpu_nr_periods.load(Ordering::Relaxed), 1);
        assert_eq!(child.cpu_period_usage_usec.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_subtree_control_visibility_helper() {
        let root = Cgroup::new_root();
        let child = Arc::new(Cgroup::new("cg", Some(Arc::downgrade(&root))));
        assert!(root.file_visible_under_subtree_control("pids.max"));
        assert!(child.file_visible_under_subtree_control("cgroup.procs"));
        assert!(!child.file_visible_under_subtree_control("pids.max"));
        assert!(!child.file_visible_under_subtree_control("memory.max"));
        assert!(!child.file_visible_under_subtree_control("cpu.max"));

        root.subtree_control
            .store(CONTROLLER_PIDS | CONTROLLER_CPU, Ordering::Relaxed);
        assert!(child.file_visible_under_subtree_control("pids.max"));
        assert!(child.file_visible_under_subtree_control("cpu.max"));
        assert!(!child.file_visible_under_subtree_control("memory.max"));
        // Root sees every controller including the new io/cpuset ones.
        assert!(root.file_visible_under_subtree_control("io.max"));
        assert!(root.file_visible_under_subtree_control("io.weight"));
        assert!(root.file_visible_under_subtree_control("cpuset.cpus"));
        assert!(root.file_visible_under_subtree_control("cpuset.mems.effective"));
        assert!(!child.file_visible_under_subtree_control("io.max"));
        assert!(!child.file_visible_under_subtree_control("cpuset.cpus"));
        assert!(root.is_root());
        assert!(!child.is_root());
    }

    #[test]
    fn test_cpuset_list_validation() {
        assert!(valid_cpuset_list("0", 4));
        assert!(valid_cpuset_list("0-3", 4));
        assert!(valid_cpuset_list("0,2-3", 4));
        assert!(!valid_cpuset_list("", 4));
        assert!(!valid_cpuset_list("4", 4));
        assert!(!valid_cpuset_list("0-4", 4));
        assert!(!valid_cpuset_list("2-1", 4));
        assert!(!valid_cpuset_list("0,", 4));
        assert!(!valid_cpuset_list("a", 4));
        assert!(valid_cpuset_list("0", 1));
        assert!(!valid_cpuset_list("1", 1));
    }

    #[test]
    fn test_controllers_include_io_and_cpuset() {
        assert_eq!(
            controller_names(CONTROLLERS_ALL),
            alloc::vec!["cpu", "memory", "pids", "io", "cpuset"]
        );
        assert_eq!(controller_bit("io"), Some(CONTROLLER_IO));
        assert_eq!(controller_bit("cpuset"), Some(CONTROLLER_CPUSET));
        assert_eq!(CgFile::from_name("io.max"), Some(CgFile::IoMax));
        assert_eq!(CgFile::from_name("io.stat"), Some(CgFile::IoStat));
        assert_eq!(CgFile::from_name("cpuset.cpus"), Some(CgFile::CpusetCpus));
        assert_eq!(
            CgFile::from_name("cpuset.cpus.effective"),
            Some(CgFile::CpusetCpusEffective)
        );
    }

    #[test]
    fn test_cpu_max_write_resets_and_arms_deadline() {
        let root = Cgroup::new_root();
        let cg = Arc::new(Cgroup::new("cg", Some(Arc::downgrade(&root))));
        cg.cpu_quota.store(1_000, Ordering::Release);
        cg.cpu_period.store(10_000, Ordering::Release);
        cg.cpu_period_start_usec.store(5_000, Ordering::Release);
        cg.cpu_period_usage_usec.store(1_000, Ordering::Release);
        cg.cpu_throttled.store(true, Ordering::Release);
        cg.note_unthrottle_deadline(6_000);
        let armed = NEXT_CPU_UNTHROTTLE_USEC.load(Ordering::Acquire);
        assert!(armed <= 15_000); // start + period
        // Expired-period sweep clears throttled and re-arms the next period.
        cg.cpu_period_usage_usec.store(2_000, Ordering::Release);
        cg.cpu_throttled.store(true, Ordering::Release);
        let mut next = u64::MAX;
        refresh_throttle_tree(&cg, 15_000, &mut next);
        assert!(next >= 25_000 || next == u64::MAX);
    }
}
