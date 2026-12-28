//! Linux-compatible OOM killer (`oom_badness` + `/proc/<pid>/oom_score*`).
//!
//! Lock ordering (AGENTS.md §1):
//! `try_oom_kill()` MUST only be called with NO `FRAME_ALLOCATOR`, NO
//! `process.lock()`, and NO `mm_lock` held. It uses `try_lock()` for
//! `PROCESS_TABLE`, `FRAME_ALLOCATOR`, and candidate `Process` locks so it
//! never deadlocks from an allocation-failure or page-fault path.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::abi::SIGKILL;
use crate::memory::vma::VmaKind;
use crate::sync::spinlock::SpinLock;
use crate::tasks::{Process, ProcessStatus, PROCESS_TABLE};

/// Linux `OOM_SCORE_ADJ_MIN` (process is immune to OOM killer).
pub const OOM_SCORE_ADJ_MIN: i16 = -1000;
/// Linux `OOM_SCORE_ADJ_MAX`.
pub const OOM_SCORE_ADJ_MAX: i16 = 1000;
/// Linux legacy `OOM_DISABLE` (`oom_adj`).
pub const OOM_ADJ_DISABLE: i16 = -17;
/// Linux legacy `OOM_ADJUST_MIN`.
pub const OOM_ADJ_MIN: i16 = -16;
/// Linux legacy `OOM_ADJUST_MAX`.
pub const OOM_ADJ_MAX: i16 = 15;

static OOM_KILLS: AtomicU64 = AtomicU64::new(0);

/// Number of OOM kills issued since boot.
pub fn oom_kill_count() -> u64 {
    OOM_KILLS.load(Ordering::Relaxed)
}

/// Convert legacy `/proc/<pid>/oom_adj` (`-17..=15`) to `oom_score_adj` (`-1000..=1000`).
pub fn oom_adj_to_score_adj(oom_adj: i16) -> i16 {
    if oom_adj <= OOM_ADJ_DISABLE {
        return OOM_SCORE_ADJ_MIN;
    }
    if oom_adj >= OOM_ADJ_MAX {
        return OOM_SCORE_ADJ_MAX;
    }
    // Linux formula: oom_adj * 1000 / 17 (rounded toward zero).
    ((oom_adj as i32) * 1000 / 17) as i16
}

/// Convert `oom_score_adj` (`-1000..=1000`) to legacy `oom_adj` (`-17..=15`).
pub fn score_adj_to_oom_adj(score_adj: i16) -> i16 {
    if score_adj <= OOM_SCORE_ADJ_MIN {
        return OOM_ADJ_DISABLE;
    }
    if score_adj >= OOM_SCORE_ADJ_MAX {
        return OOM_ADJ_MAX;
    }
    let adj = ((score_adj as i32) * 17) / 1000;
    adj.clamp(OOM_ADJ_MIN as i32, OOM_ADJ_MAX as i32) as i16
}

/// Estimate committed memory pages (4 KiB) owned by `p`.
///
/// Uses `try_lock()` on `p.mm.vmas` so callers in OOM/procfs paths never block.
/// Returns 0 if the VMA list is currently contended.
pub fn process_mem_pages(p: &Process) -> u64 {
    let vmas = match p.mm.vmas.try_lock() {
        Some(g) => g,
        None => return 0,
    };
    let mut pages = 0u64;
    for v in vmas.vmas.iter() {
        let len_pages = v.end.saturating_sub(v.start) / 4096;
        match &v.kind {
            VmaKind::Anonymous
            | VmaKind::Heap
            | VmaKind::File { .. }
            | VmaKind::MappedFile { .. } => {
                pages = pages.saturating_add(len_pages);
            }
            _ => {}
        }
    }
    pages
}

/// Compute Linux-style OOM badness score in pages (0 = unkillable).
///
/// Returns 0 when `pid <= 1`, `oom_score_adj <= -1000`, or `total_pages == 0`.
pub fn compute_badness(pid: u64, mem_pages: u64, oom_score_adj: i16, total_pages: u64) -> u64 {
    if pid <= 1 || oom_score_adj <= OOM_SCORE_ADJ_MIN || total_pages == 0 {
        return 0;
    }
    let adj = (oom_score_adj as i64).clamp(OOM_SCORE_ADJ_MIN as i64, OOM_SCORE_ADJ_MAX as i64);
    let adj_points = adj.saturating_mul(total_pages as i64) / 1000;
    let points = (mem_pages as i64).saturating_add(adj_points);
    if points <= 0 {
        1
    } else {
        points as u64
    }
}

/// Compute `/proc/<pid>/oom_score` normalized to `0..=1000` (Linux scale).
pub fn compute_oom_score(pid: u64, mem_pages: u64, oom_score_adj: i16, total_pages: u64) -> u64 {
    if oom_score_adj <= OOM_SCORE_ADJ_MIN || total_pages == 0 {
        return 0;
    }
    // Scale badness relative to total usable RAM; cap at 1000 (or 2000 on Linux).
    // For PID 1, still report 0 because it is immune.
    let badness = compute_badness(pid, mem_pages, oom_score_adj, total_pages);
    let scaled = badness.saturating_mul(1000) / total_pages;
    scaled.min(1000)
}

/// Total usable physical memory in 4 KiB pages (best-effort `try_lock`).
pub fn usable_pages() -> u64 {
    crate::memory::FRAME_ALLOCATOR
        .try_lock()
        .map(|a| a.memory_stats().1 / 4096)
        .unwrap_or(0)
        .max(1)
}

/// Attempt to kill the highest-scoring eligible process via `SIGKILL`.
///
/// Returns `true` if a victim was selected and signaled (or already has a
/// pending `SIGKILL` in flight), or `false` if no killable victim exists or
/// the process table is contended.
///
/// Precondition: caller MUST NOT hold `FRAME_ALLOCATOR`, any `process.lock()`,
/// or any `mm_lock`.
pub fn try_oom_kill() -> bool {
    let total_pages = usable_pages();

    // Snapshot candidate Arcs without blocking on PROCESS_TABLE, using
    // fixed stack storage: OOM killer must not allocate heap to run.
    const MAX_OOM_PROCS: usize = 64;
    let mut procs: [Option<Arc<SpinLock<Process>>>; MAX_OOM_PROCS] =
        core::array::from_fn(|_| None);
    let mut n_procs = 0usize;
    if let Some(table) = PROCESS_TABLE.try_lock() {
        for proc in table.values() {
            if n_procs >= MAX_OOM_PROCS {
                break;
            }
            procs[n_procs] = Some(proc.clone());
            n_procs += 1;
        }
    } else {
        return false;
    }

    let sigkill_bit = 1u64 << (SIGKILL - 1);
    let mut best: Option<(u64, u64, u64, i16, Arc<SpinLock<Process>>)> = None;
    let mut already_killing = false;

    for proc_arc in procs[..n_procs].iter().flatten() {
        let p = match proc_arc.try_lock() {
            Some(g) => g,
            None => continue,
        };
        if p.pid <= 1 || p.status == ProcessStatus::Zombie {
            continue;
        }
        if (p.pending & sigkill_bit) != 0 {
            already_killing = true;
            continue;
        }
        let mem_pages = process_mem_pages(&p);
        let score = compute_badness(p.pid, mem_pages, p.oom_score_adj, total_pages);
        if score == 0 {
            continue;
        }
        let take = match best {
            None => true,
            Some((best_score, best_pid, _, _, _)) => {
                score > best_score || (score == best_score && p.pid > best_pid)
            }
        };
        if take {
            best = Some((score, p.pid, mem_pages, p.oom_score_adj, proc_arc.clone()));
        }
    }

    let (score, victim_pid, mem_pages, adj, victim_arc) = match best {
        Some(v) => v,
        None => return already_killing,
    };

    let mut comm_buf = [0u8; 32];
    let mut comm_len = 0usize;
    {
        let mut p = match victim_arc.try_lock() {
            Some(g) => g,
            None => return already_killing,
        };
        if p.status == ProcessStatus::Zombie || (p.pending & sigkill_bit) != 0 {
            return true;
        }
        p.pending |= sigkill_bit;
        p.sigqueue.push_back(crate::tasks::SigInfo {
            signo: SIGKILL,
            code: crate::tasks::SI_KERNEL,
            pid: 0,
            value: 0,
        });
        if p.status == ProcessStatus::Stopped {
            p.status = ProcessStatus::Running;
            p.stopped.store(false, Ordering::Release);
        }
        let name = p.exe_path.split('/').last().unwrap_or("");
        for &b in name.as_bytes() {
            if comm_len >= comm_buf.len() {
                break;
            }
            comm_buf[comm_len] = b;
            comm_len += 1;
        }
    }
    let comm = core::str::from_utf8(&comm_buf[..comm_len]).unwrap_or("?");

    OOM_KILLS.fetch_add(1, Ordering::Relaxed);
    crate::dprintln!(
        "[oom-kill] pid={} comm={} score={} pages={} adj={} total_pages={} kill_n={}",
        victim_pid,
        comm,
        score,
        mem_pages,
        adj,
        total_pages,
        OOM_KILLS.load(Ordering::Relaxed)
    );
    crate::println!(
        "[oom-kill] Out of memory: Killed process {} ({}) score={} pages={} adj={}",
        victim_pid,
        comm,
        score,
        mem_pages,
        adj
    );

    // Wake sleeping/blocked threads so the victim exits promptly and frees RAM.
    crate::tasks::wake_sleep_waiters_for_pid(victim_pid);
    crate::tasks::wake_blocked_for_pid(victim_pid);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid1_and_min_adj_are_immune() {
        assert_eq!(compute_badness(1, 50_000, 0, 100_000), 0);
        assert_eq!(compute_badness(42, 50_000, OOM_SCORE_ADJ_MIN, 100_000), 0);
        assert_eq!(compute_oom_score(1, 50_000, 0, 100_000), 0);
        assert_eq!(compute_oom_score(42, 50_000, OOM_SCORE_ADJ_MIN, 100_000), 0);
    }

    #[test]
    fn higher_rss_or_adj_scores_higher() {
        let small = compute_badness(10, 1000, 0, 100_000);
        let big = compute_badness(11, 20_000, 0, 100_000);
        let boosted = compute_badness(12, 1000, 500, 100_000);
        assert!(big > small);
        assert!(boosted > big);
        assert_eq!(compute_oom_score(12, 1000, 500, 100_000), 510);
    }

    #[test]
    fn legacy_oom_adj_roundtrip() {
        assert_eq!(oom_adj_to_score_adj(-17), -1000);
        assert_eq!(oom_adj_to_score_adj(15), 1000);
        assert_eq!(oom_adj_to_score_adj(0), 0);
        assert_eq!(score_adj_to_oom_adj(-1000), -17);
        assert_eq!(score_adj_to_oom_adj(1000), 15);
        assert_eq!(score_adj_to_oom_adj(0), 0);
    }
}
