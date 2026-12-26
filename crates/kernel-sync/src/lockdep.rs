//! Lock dependency checker (Linux-lockdep shaped, best effort).
//!
//! Compiled with the `lockdep` cargo feature (plus `test`, so the pure
//! graph tests run in a plain kernel test build). Design, enabling and
//! limits: `artifacts/coherence-audit/LOCKDEP.md`.
//!
//! Hard rules that keep the checker from perturbing what it checks:
//! - Atomics only: no `SpinLock`/`RawSpinLock`/`SleepMutex` is ever taken
//!   here.
//! - No allocation: every table is a fixed-size static.
//! - Bounded work: class CAS retries are capped at 4, the held chain is
//!   16 entries per CPU, BFS expands each class at most once.
//! - No printing on the normal acquisition path: a report is one-shot per
//!   (held, acquired) pair or per IRQ-inversion class.

use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::hooks::{cpu_id as current_cpu_id, MAX_CPUS};

/// Classes in the fixed table. Class id is `slot + 1`; 0 = untracked.
pub const MAX_CLASSES: usize = 256;
/// Adjacency words per class row (`MAX_CLASSES` bits).
const WORDS: usize = MAX_CLASSES / 64;
/// Held-lock chain entries per CPU.
pub const MAX_HELD: usize = 16;
/// Lowest address considered part of the kernel-static mapping: only
/// names/files at or above it are ever dereferenced by a report (same
/// rule as `spinlock::spin_wait_name`).
const KERNEL_STATIC_MIN: usize = 0xffff_ffff_8000_0000;

/// Lock address per class slot (0 = slot free).
static CLASS_ADDR: [AtomicUsize; MAX_CLASSES] = [const { AtomicUsize::new(0) }; MAX_CLASSES];
/// Address of the owning lock's inline `name` array, cached for reports.
static CLASS_NAME: [AtomicUsize; MAX_CLASSES] = [const { AtomicUsize::new(0) }; MAX_CLASSES];
/// `GRAPH[h][word(a)]` bit `a`: lock `h` was held while `a` was acquired.
static GRAPH: [[AtomicU64; WORDS]; MAX_CLASSES] =
    [const { [const { AtomicU64::new(0) }; WORDS] }; MAX_CLASSES];
/// One-shot dedupe for cycle reports: bit `(h, a)` already reported.
static REPORTED: [[AtomicU64; WORDS]; MAX_CLASSES] =
    [const { [const { AtomicU64::new(0) }; WORDS] }; MAX_CLASSES];

/// Per-CPU held chain: class id per slot (0 = free slot).
static HELD: [[AtomicU16; MAX_HELD]; MAX_CPUS] =
    [const { [const { AtomicU16::new(0) }; MAX_HELD] }; MAX_CPUS];
/// Acquisition site of each held entry, for the cycle report.
static HELD_FILE: [[AtomicUsize; MAX_HELD]; MAX_CPUS] =
    [const { [const { AtomicUsize::new(0) }; MAX_HELD] }; MAX_CPUS];
static HELD_FILE_LEN: [[AtomicU32; MAX_HELD]; MAX_CPUS] =
    [const { [const { AtomicU32::new(0) }; MAX_HELD] }; MAX_CPUS];
static HELD_LINE: [[AtomicU32; MAX_HELD]; MAX_CPUS] =
    [const { [const { AtomicU32::new(0) }; MAX_HELD] }; MAX_CPUS];
/// Owning thread id of each held entry (0 = unknown/boot). Prevents
/// preemptible `RawSpinLock`s left in `HELD[cpu]` by a descheduled thread
/// from fabricating fake cycle edges against the newly scheduled thread.
static HELD_TID: [[AtomicU64; MAX_HELD]; MAX_CPUS] =
    [const { [const { AtomicU64::new(0) }; MAX_HELD] }; MAX_CPUS];
/// Occupied held entries per CPU. A plain count, kept exact by
/// construction: one `fetch_add` per claimed slot, one `fetch_sub` per
/// cleared slot (a slot is cleared only by the guard that claimed it).
static HELD_DEPTH: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// Pushes that found all 16 slots occupied (bounded, never grows).
static HELD_OVERFLOW: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// IRQ-state observations per class: acquired with IF=1 / IF=0 seen.
static IRQ_ENABLED_SEEN: [AtomicBool; MAX_CLASSES] =
    [const { AtomicBool::new(false) }; MAX_CLASSES];
static IRQ_DISABLED_SEEN: [AtomicBool; MAX_CLASSES] =
    [const { AtomicBool::new(false) }; MAX_CLASSES];
/// One-shot IRQ-inversion warning per class.
static IRQ_WARNED: [AtomicBool; MAX_CLASSES] = [const { AtomicBool::new(false) }; MAX_CLASSES];
/// First acquisition site observed for each IRQ state, so the one-shot
/// inversion warning names both sides instead of only the class number.
/// Dereferenced only through `file_at` (kernel-static window), like
/// `HELD_FILE`.
static IRQ_ENABLED_SITE: [AtomicUsize; MAX_CLASSES] = [const { AtomicUsize::new(0) }; MAX_CLASSES];
static IRQ_ENABLED_SITE_LEN: [AtomicU32; MAX_CLASSES] = [const { AtomicU32::new(0) }; MAX_CLASSES];
static IRQ_ENABLED_SITE_LINE: [AtomicU32; MAX_CLASSES] = [const { AtomicU32::new(0) }; MAX_CLASSES];
static IRQ_DISABLED_SITE: [AtomicUsize; MAX_CLASSES] = [const { AtomicUsize::new(0) }; MAX_CLASSES];
static IRQ_DISABLED_SITE_LEN: [AtomicU32; MAX_CLASSES] = [const { AtomicU32::new(0) }; MAX_CLASSES];
static IRQ_DISABLED_SITE_LINE: [AtomicU32; MAX_CLASSES] = [const { AtomicU32::new(0) }; MAX_CLASSES];

/// Per-CPU "inside the checker" flag: suppresses recursion when a
/// report's own print path takes a lock.
static IN_CHECK: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// This CPU's kernel index, or `None` if it is out of the per-CPU range.
fn cpu_index() -> Option<usize> {
    let cpu = current_cpu_id() as usize;
    if cpu < MAX_CPUS { Some(cpu) } else { None }
}

/// Class id for `addr`, claiming a table slot on first sight.
///
/// Lock-free: scan for the address, CAS it into the first free slot. The
/// loser of a claim race keeps scanning and finds the winner's entry.
/// Retries are capped at 4 so a pathological race can never spin here.
fn class_for(addr: usize, name_ptr: usize) -> u16 {
    if addr == 0 {
        return 0;
    }
    for _attempt in 0..4 {
        for slot in 0..MAX_CLASSES {
            let cur = CLASS_ADDR[slot].load(Ordering::Relaxed);
            if cur == addr {
                return (slot + 1) as u16;
            }
            if cur == 0
                && CLASS_ADDR[slot]
                    .compare_exchange(0, addr, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                CLASS_NAME[slot].store(name_ptr, Ordering::Relaxed);
                return (slot + 1) as u16;
            }
        }
    }
    0
}

/// Cached class lookup: one relaxed load once the lock has a class.
pub fn class_of(cache: &AtomicU16, addr: usize, name_ptr: usize) -> u16 {
    let cached = cache.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let class = class_for(addr, name_ptr);
    if class != 0 {
        cache.store(class, Ordering::Relaxed);
    }
    class
}

/// Pure BFS: is `to` reachable from `from` in the graph whose row `n` is
/// `row(n, word)`? Bitset frontier plus bitset visited, so each class is
/// expanded at most once (bounded by `MAX_CLASSES` rounds and
/// `MAX_CLASSES * WORDS` row reads). Out-of-range ids are rejected.
///
/// `from == to` is reachable by definition: re-acquiring a lock this CPU
/// already holds is a deadlock regardless of any edge.
fn reachable_with<F: Fn(usize, usize) -> u64>(row: F, from: usize, to: usize) -> bool {
    if from >= MAX_CLASSES || to >= MAX_CLASSES {
        return false;
    }
    if from == to {
        return true;
    }
    let mut visited = [0u64; WORDS];
    let mut frontier = [0u64; WORDS];
    visited[from / 64] |= 1u64 << (from % 64);
    frontier[from / 64] |= 1u64 << (from % 64);
    for _round in 0..MAX_CLASSES {
        let mut next = [0u64; WORDS];
        for word in 0..WORDS {
            let mut bits = frontier[word];
            while bits != 0 {
                let node = word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                // Target test on the raw row: `to` may already be
                // "visited" when it is the start (cycle back to `from`).
                if row(node, to / 64) & (1u64 << (to % 64)) != 0 {
                    return true;
                }
                for w in 0..WORDS {
                    next[w] |= row(node, w) & !visited[w];
                }
            }
        }
        let mut any_new = false;
        for w in 0..WORDS {
            if next[w] != 0 {
                any_new = true;
                visited[w] |= next[w];
            }
        }
        if !any_new {
            return false;
        }
        frontier = next;
    }
    false
}

/// BFS over the real adjacency matrix. Class ids are 1-based here.
fn reachable(from: u16, to: u16) -> bool {
    let (from, to) = (from as usize, to as usize);
    if from == 0 || to == 0 || from > MAX_CLASSES || to > MAX_CLASSES {
        return false;
    }
    reachable_with(
        |node, word| GRAPH[node][word].load(Ordering::Relaxed),
        from - 1,
        to - 1,
    )
}

/// Inline lock name, dereferenced only from the kernel-static window.
fn name_at(ptr: usize) -> &'static str {
    if ptr < KERNEL_STATIC_MIN {
        return "?";
    }
    // SAFETY: ptr is a live lock's inline 32-byte `name` array; the range
    // check restricts reads to the kernel-static mapping, which is never
    // unmapped (heap locks fall below it and are never read).
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, 32) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(32);
    core::str::from_utf8(&bytes[..end]).unwrap_or("?")
}

/// `Location::file` string, dereferenced only from the kernel-static
/// window (file strings live in .rodata for the life of the kernel).
fn file_at(ptr: usize, len: usize) -> &'static str {
    if ptr < KERNEL_STATIC_MIN || len == 0 {
        return "?";
    }
    // SAFETY: ptr/len came from a &'static str recorded at acquire time;
    // the range check keeps the read in the never-unmapped kernel image.
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
    core::str::from_utf8(bytes).unwrap_or("?")
}

fn class_name(class: u16) -> &'static str {
    if class == 0 || class as usize > MAX_CLASSES {
        return "?";
    }
    name_at(CLASS_NAME[(class - 1) as usize].load(Ordering::Relaxed))
}

/// Remember the first acquisition site observed for one IRQ state.
fn note_site(
    file: &AtomicUsize,
    len: &AtomicU32,
    line: &AtomicU32,
    caller: &core::panic::Location<'_>,
) {
    if file
        .compare_exchange(
            0,
            caller.file().as_ptr() as usize,
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .is_ok()
    {
        len.store(caller.file().len() as u32, Ordering::Relaxed);
        line.store(caller.line(), Ordering::Relaxed);
    }
}

/// Classify one acquisition's IRQ state, or `None` when it says nothing
/// about the inversion hazard.
///
/// `caller_enabled` is IF at the `lock()` call site; `still_enabled` is IF
/// when the checker runs on the contended slow path. The two lock kinds
/// differ in what happens to interrupts in between:
///
/// - `SpinLock` masks IRQs for the whole hold, so a caller that had IF=1
///   still reaches the checker with IF=0 (`still_enabled` false). That is
///   NOT the inversion hazard: no interrupt can be delivered on this CPU
///   while the lock is held; cross-CPU contention is what the dependency
///   graph covers.
/// - `RawSpinLock` restores the caller's flags after the failed acquire
///   attempt, so a `lock()` from a context with IF=1 reaches the checker
///   with IF=1 (`still_enabled` true). A holder running with IRQs enabled
///   is preemptible, and an interrupt on the same CPU can then try the
///   same lock -- the real inversion.
///
/// An IRQ-disabled caller is an IRQ-disabled observation either way.
fn irq_observation(caller_enabled: bool, still_enabled: bool) -> Option<bool> {
    match (caller_enabled, still_enabled) {
        (false, _) => Some(false),
        (true, true) => Some(true),
        // IRQs were on at the call site but the lock masked them before
        // the checker ran: an irq-masking lock, harmless from IRQ state
        // alone.
        (true, false) => None,
    }
}

/// Record one IRQ-state observation for `class`; warn once if both states
/// have been seen (the classic IRQ-inversion hazard, not a proven
/// deadlock).
fn record_irq_state(
    class: u16,
    observed: Option<bool>,
    caller: &core::panic::Location<'_>,
) {
    let Some(irq_enabled) = observed else { return };
    let index = (class - 1) as usize;
    if irq_enabled {
        note_site(
            &IRQ_ENABLED_SITE[index],
            &IRQ_ENABLED_SITE_LEN[index],
            &IRQ_ENABLED_SITE_LINE[index],
            caller,
        );
    } else {
        note_site(
            &IRQ_DISABLED_SITE[index],
            &IRQ_DISABLED_SITE_LEN[index],
            &IRQ_DISABLED_SITE_LINE[index],
            caller,
        );
    }
    let (this, other) = if irq_enabled {
        (&IRQ_ENABLED_SEEN[index], &IRQ_DISABLED_SEEN[index])
    } else {
        (&IRQ_DISABLED_SEEN[index], &IRQ_ENABLED_SEEN[index])
    };
    this.store(true, Ordering::Relaxed);
    if other.load(Ordering::Relaxed) && !IRQ_WARNED[index].swap(true, Ordering::Relaxed) {
        crate::dprintln!(
            "LOCKDEP IRQ INVERSION: '{}' (class {}) has been acquired both with IRQs enabled and with IRQs disabled (process context vs IRQ context) [irq-on {}:{} irq-off {}:{}]",
            class_name(class),
            class,
            file_at(
                IRQ_ENABLED_SITE[index].load(Ordering::Relaxed),
                IRQ_ENABLED_SITE_LEN[index].load(Ordering::Relaxed) as usize
            ),
            IRQ_ENABLED_SITE_LINE[index].load(Ordering::Relaxed),
            file_at(
                IRQ_DISABLED_SITE[index].load(Ordering::Relaxed),
                IRQ_DISABLED_SITE_LEN[index].load(Ordering::Relaxed) as usize
            ),
            IRQ_DISABLED_SITE_LINE[index].load(Ordering::Relaxed),
        );
    }
}

/// One-shot report for "held h, acquiring a closes a cycle a -> ... -> h".
fn report_cycle(
    held: u16,
    acquired: u16,
    cpu: usize,
    slot: usize,
    caller: &core::panic::Location<'_>,
) {
    let h = (held - 1) as usize;
    let a = (acquired - 1) as usize;
    let bit = 1u64 << (a % 64);
    if REPORTED[h][a / 64].fetch_or(bit, Ordering::Relaxed) & bit != 0 {
        return;
    }
    let held_file = file_at(
        HELD_FILE[cpu][slot].load(Ordering::Relaxed),
        HELD_FILE_LEN[cpu][slot].load(Ordering::Relaxed) as usize,
    );
    let held_line = HELD_LINE[cpu][slot].load(Ordering::Relaxed);
    crate::dprintln!(
        "LOCKDEP CYCLE: held '{}' (class {}) acquired at {}:{} -> trying to acquire '{}' (class {}) at {}:{}",
        class_name(held),
        held,
        held_file,
        held_line,
        class_name(acquired),
        acquired,
        caller.file(),
        caller.line()
    );
}

/// Slow-path hook: called once per contended acquisition, BEFORE the
/// lock is taken. Checks every currently held lock against the graph,
/// reports cycles, then records the new held -> acquired edges.
pub fn on_contend(class: u16, caller: &core::panic::Location<'_>, irq_enabled: bool) {
    if class == 0 {
        return;
    }
    let Some(cpu) = cpu_index() else { return };
    if IN_CHECK[cpu].swap(true, Ordering::Relaxed) {
        return;
    }
    // `irq_enabled` is the caller's state before the lock did anything;
    // re-read IF now: a lock that masks IRQs for the hold (SpinLock) has
    // them off here, a preemptible RawSpinLock hold still has them on.
    record_irq_state(
        class,
        irq_observation(irq_enabled, crate::hooks::irq_enabled()),
        caller,
    );
    let my_tid = crate::hooks::tid();
    for slot in 0..MAX_HELD {
        let held = HELD[cpu][slot].load(Ordering::Relaxed);
        if held == 0 {
            continue;
        }
        let held_tid = HELD_TID[cpu][slot].load(Ordering::Relaxed);
        if my_tid != 0 && held_tid != 0 && held_tid != my_tid {
            continue;
        }
        if reachable(class, held) {
            report_cycle(held, class, cpu, slot, caller);
        }
        let h = (held - 1) as usize;
        let a = (class - 1) as usize;
        GRAPH[h][a / 64].fetch_or(1u64 << (a % 64), Ordering::Relaxed);
    }
    IN_CHECK[cpu].store(false, Ordering::Relaxed);
}

/// Record an acquired lock in this CPU's held chain. Returns the exact
/// `(cpu, slot)` the guard must clear on release.
pub fn push_held(class: u16, caller: &core::panic::Location<'_>) -> Option<(u8, u8)> {
    if class == 0 {
        return None;
    }
    let cpu = cpu_index()?;
    for slot in 0..MAX_HELD {
        if HELD[cpu][slot]
            .compare_exchange(0, class, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            HELD_FILE[cpu][slot].store(caller.file().as_ptr() as usize, Ordering::Relaxed);
            HELD_FILE_LEN[cpu][slot].store(caller.file().len() as u32, Ordering::Relaxed);
            HELD_LINE[cpu][slot].store(caller.line(), Ordering::Relaxed);
            HELD_TID[cpu][slot].store(crate::hooks::tid(), Ordering::Relaxed);
            HELD_DEPTH[cpu].fetch_add(1, Ordering::Relaxed);
            return Some((cpu as u8, slot as u8));
        }
    }
    HELD_OVERFLOW[cpu].fetch_add(1, Ordering::Relaxed);
    None
}

/// Remove a held-chain entry. Uses the exact `(cpu, slot)` recorded at
/// acquire time, so it is correct even if the holder migrated; the CAS on
/// the class prevents clearing a slot that has since been reused.
pub fn pop_held(entry: Option<(u8, u8)>, class: u16) {
    let Some((cpu, slot)) = entry else { return };
    let (cpu, slot) = (cpu as usize, slot as usize);
    if cpu >= MAX_CPUS || slot >= MAX_HELD || class == 0 {
        return;
    }
    if HELD[cpu][slot].load(Ordering::Relaxed) == class {
        HELD_TID[cpu][slot].store(0, Ordering::Relaxed);
    }
    if HELD[cpu][slot]
        .compare_exchange(class, 0, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        HELD_DEPTH[cpu].fetch_sub(1, Ordering::Relaxed);
    }
}

/// Fixed-table usage snapshot: `(assigned classes, held-chain overflows,
/// held entries)`.
pub fn stats() -> (usize, u32, u32) {
    let classes = CLASS_ADDR
        .iter()
        .filter(|slot| slot.load(Ordering::Relaxed) != 0)
        .count();
    let overflow = HELD_OVERFLOW
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .sum::<u32>();
    let held = HELD_DEPTH
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .sum::<u32>();
    (classes, overflow, held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    /// Flat adjacency matrix: `m[node * WORDS + word]`.
    fn adj(edges: &[(usize, usize)]) -> Vec<u64> {
        let mut m = vec![0u64; MAX_CLASSES * WORDS];
        for &(from, to) in edges {
            m[from * WORDS + to / 64] |= 1u64 << (to % 64);
        }
        m
    }

    fn reach(m: &[u64], from: usize, to: usize) -> bool {
        reachable_with(|node, word| m[node * WORDS + word], from, to)
    }

    #[test_case]
    fn reachable_follows_chain() {
        let m = adj(&[(1, 2), (2, 3), (3, 4)]);
        assert!(reach(&m, 1, 4));
        assert!(!reach(&m, 4, 1), "edges are directed");
    }

    #[test_case]
    fn reachable_detects_cycle() {
        let m = adj(&[(0, 1), (1, 2), (2, 0)]);
        assert!(reach(&m, 0, 0), "cycle back to the start");
        assert!(reach(&m, 1, 0));
    }

    #[test_case]
    fn ab_ba_acquisition_predicate() {
        // A -> B already recorded: acquiring B while holding A is fine...
        let mut m = adj(&[(0, 1)]);
        assert!(!reach(&m, 1, 0), "no B -> A path yet");
        // ...but once B -> A is recorded, acquiring A while holding B
        // closes A -> B -> A.
        m[1 * WORDS] |= 1u64; // edge B(1) -> A(0)
        assert!(reach(&m, 0, 1));
    }

    #[test_case]
    fn reachable_of_self_is_recursion() {
        let m = adj(&[]);
        assert!(reach(&m, 7, 7), "a lock is trivially reachable from itself");
    }

    #[test_case]
    fn invalid_class_ids_are_rejected() {
        let m = adj(&[(0, 1)]);
        assert!(!reach(&m, MAX_CLASSES, 0));
        assert!(!reach(&m, 0, MAX_CLASSES));
        assert!(!reach(&m, usize::MAX, 1));
    }

    #[test_case]
    fn irq_observation_excludes_irq_masking_locks() {
        // Caller had IRQs on but the lock masked them before the checker
        // ran (SpinLock): the hold itself is IRQ-safe, no hazard.
        assert_eq!(irq_observation(true, false), None);
        // Caller had IRQs on and they are still on in the checker
        // (RawSpinLock): the holder is preemptible, a real inversion.
        assert_eq!(irq_observation(true, true), Some(true));
        // Caller had IRQs off: IRQ context or an irqsave region.
        assert_eq!(irq_observation(false, false), Some(false));
        assert_eq!(irq_observation(false, true), Some(false));
    }

    #[test_case]
    fn reachable_across_word_boundary() {
        // Classes 63/64/65 straddle the first 64-bit word boundary.
        let m = adj(&[(63, 64), (64, 65)]);
        assert!(reach(&m, 63, 65));
        assert!(reach(&m, 64, 65));
        assert!(!reach(&m, 65, 63));
    }
}
