use core::{
    alloc::Layout,
    sync::atomic::{AtomicU64, Ordering},
};

use alloc::{
    alloc::alloc_zeroed,
    collections::{BTreeMap, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use shared::memory::address::{PhysAddr, VirtAddr};

use crate::{
    arch::{
        Arch, Current,
        x86_64::{
            abi::{
                RT_SIGFRAME_SIZE, RtSigFrame, SA_NOCLDWAIT, SIGCHLD, SIGCONT, SIG_DFL, SIG_IGN,
                SIGIO, SIGKILL, SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGWINCH, SigAction,
            },
            gdt::{USER_CODE_SELECTOR, USER_DATA_SELECTOR},
            msr::{IA32_FS_BASE, IA32_KERNEL_GS_BASE, wrmsr},
            tss::set_rsp0,
        },
    },
    fs::vfs::{OpenFile, SignalFdSiginfo, VNode},
};

use crate::fs::ns::PidNamespace;
use crate::smp::CPUS;

mod wait;
pub use wait::*;
mod signal;
pub use signal::*;
mod mm_lock;
pub use mm_lock::{MmLock, MmReadGuard, MmWriteGuard};

static NEXT_TID: AtomicU64 = AtomicU64::new(1);

pub fn next_tid() -> u64 {
    NEXT_TID.fetch_add(1, Ordering::Relaxed)
}

// ── Fork/exit lifetime accounting (diag builds) ──────────────────────
//
// Decisive counters for the per-fork kernel-memory loss documented in
// artifacts/memory/FORK-EXIT-LEAK.md. Each alloc/free pair's delta is
// the number of objects of that kind still alive, so a spawn-N slope
// attributes the loss to exactly one lifetime (Process, Thread, kernel
// stack, page table) instead of inferring it from MemFree alone.
// Increments are one Relaxed add and are compiled out without `diag`
// (`diag_add` below); the `[fork-diag]` summary line is printed by
// `memory::space::fork_diag_summary` from the idle loop (same cadence
// as `[as-loss]`, plus a line whenever a counter changed).
pub mod fork_diag {
    use core::sync::atomic::AtomicU64;

    /// Process objects created (Process::new + Process::fork_from).
    pub static FORK_CREATED: AtomicU64 = AtomicU64::new(0);
    /// Process objects destroyed (Process::drop).
    pub static EXIT_DESTROYED: AtomicU64 = AtomicU64::new(0);
    /// Thread objects created (Thread::new).
    pub static THREADS_ALLOC: AtomicU64 = AtomicU64::new(0);
    /// Owning Thread instances destroyed (Thread::drop with stacks_owned).
    pub static THREADS_FREE: AtomicU64 = AtomicU64::new(0);
    /// Kernel stacks allocated (alloc_kernel_stack).
    pub static KSTACK_ALLOC: AtomicU64 = AtomicU64::new(0);
    /// Kernel stacks returned to the heap (Thread::drop dealloc).
    pub static KSTACK_FREE: AtomicU64 = AtomicU64::new(0);
    /// Kernel stacks whose dealloc Thread::drop's range guard refused
    /// (a bogus stack top: a bug, not a normal event).
    pub static KSTACK_FREE_SKIP: AtomicU64 = AtomicU64::new(0);
    /// Page-table pages allocated for an address space (create + fork
    /// copies + huge splits, all in memory/space.rs).
    pub static AS_TABLES_ALLOC: AtomicU64 = AtomicU64::new(0);
    /// Page-table pages reached by a teardown walk.
    pub static AS_TABLES_SEEN: AtomicU64 = AtomicU64::new(0);
    /// Page-table pages a teardown walk actually returned to the buddy.
    pub static AS_TABLES_FREE: AtomicU64 = AtomicU64::new(0);
    /// Page-table pages a teardown walk could not retire: their
    /// allocator ref did not reach zero, or the batch was leaked on a
    /// flush timeout.
    pub static AS_TABLES_HELD: AtomicU64 = AtomicU64::new(0);
    /// Dispatches through `run_thread_on_core` (the idle-loop dispatch
    /// funnel). The pre-fix Process-handle leak was exactly one strong
    /// ref per dispatch, so this is the growth witness compared against
    /// `proc_delta` in the `[proc-arc]` line (PROC-ARC-HUNT).
    pub static IDLE_DISPATCH: AtomicU64 = AtomicU64::new(0);
}

/// Bump a fork/exit diag counter. Compiles to nothing without `diag`.
#[inline(always)]
pub fn diag_add(c: &AtomicU64, n: u64) {
    #[cfg(feature = "diag")]
    c.fetch_add(n, Ordering::Relaxed);
    #[cfg(not(feature = "diag"))]
    {
        let _ = (c, n);
    }
}

/// Note one idle-loop dispatch (`run_thread_on_core`). The Process handle
/// that frame used to abandon (PROC-ARC-HUNT) scaled with this count;
/// kept as the attribution witness for `proc_delta`. No-op without `diag`.
#[inline(always)]
pub fn diag_note_idle_dispatch() {
    diag_add(&fork_diag::IDLE_DISPATCH, 1);
}

/// Companion to the `[fork-diag]` line (which lives in `memory/space.rs`):
/// prints the idle-dispatch count beside the Process/Thread deltas so a
/// retained-Process slope is attributed to the idle dispatch path from
/// one log. Rate-limited to 256 ticks; called from the idle loop with no
/// locks held. `PROCESS_TABLE` is try_lock only (never blocks the idler).
#[cfg(feature = "diag")]
pub fn diag_proc_arc_line() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    if now < LAST.load(Ordering::Relaxed).saturating_add(256) {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    let (fork_created, exit_destroyed, threads_alloc, threads_free, _, _, _) =
        fork_diag_values();
    let table = PROCESS_TABLE
        .try_lock()
        .map(|t| t.len() as u64)
        .unwrap_or(u64::MAX);
    crate::dprintln!(
        "[proc-arc] idle_dispatch={} proc_delta={} proc_table={} thread_delta={}",
        fork_diag::IDLE_DISPATCH.load(Ordering::Relaxed),
        fork_created as i64 - exit_destroyed as i64,
        table,
        threads_alloc as i64 - threads_free as i64,
    );
}

/// Increment one `fork_diag` counter: `diag_add!(KSTACK_ALLOC, 1)`.
macro_rules! diag_add {
    ($name:ident, $n:expr) => {
        crate::tasks::diag_add(&crate::tasks::fork_diag::$name, $n)
    };
}

/// `(fork_created, exit_destroyed, threads_alloc, threads_free,
/// kstack_alloc, kstack_free, kstack_free_skip)` for the `[fork-diag]`
/// summary in `memory::space::as_loss_summary`.
pub fn fork_diag_values() -> (u64, u64, u64, u64, u64, u64, u64) {
    (
        fork_diag::FORK_CREATED.load(Ordering::Relaxed),
        fork_diag::EXIT_DESTROYED.load(Ordering::Relaxed),
        fork_diag::THREADS_ALLOC.load(Ordering::Relaxed),
        fork_diag::THREADS_FREE.load(Ordering::Relaxed),
        fork_diag::KSTACK_ALLOC.load(Ordering::Relaxed),
        fork_diag::KSTACK_FREE.load(Ordering::Relaxed),
        fork_diag::KSTACK_FREE_SKIP.load(Ordering::Relaxed),
    )
}

pub static PROCESS_TABLE: SpinLock<BTreeMap<u64, Arc<SpinLock<Process>>>> =
    SpinLock::named("PROCESS_TABLE", BTreeMap::new());

pub const KERNEL_STACK_SIZE: usize = 64 * 1024;

/// The stack arena's slot geometry is the VA side of these sizes
/// (`memory/vmalloc.rs`): the arena maps exactly one slack page plus the
/// usable pages above a guard page. Keep them in lockstep -- a mismatch
/// would silently move the canary off `top - SIZE - SLACK`.
const _: () = {
    assert!(
        KERNEL_STACK_SIZE as u64
            == crate::memory::vmalloc::STACK_SLOT_USABLE_PAGES
                * shared::memory::address::PAGE_SIZE
    );
    assert!(
        STACK_GUARD_SLACK as u64
            == crate::memory::vmalloc::STACK_SLOT_SLACK_PAGES
                * shared::memory::address::PAGE_SIZE
    );
};

// TEMP-DIAG stack-overflow canary (iret-to-garbage panic): magic word at the
// base of every kernel/syscall stack; checked on every dispatch. A smashed
// canary proves overflow (deep syscall + nested IRQs). Remove after root cause.
pub const STACK_CANARY: u64 = 0xDEADBEEFCAFEBABE;

/// Sacrificial slack allocated below every stack's usable region, inside
/// the same allocation. Deep syscall paths (exec + nested fault handling
/// under IF=0) can overrun the usable base by a few words; without slack
/// those writes land in the preceding heap block — which may be a slab
/// chunk holding live BTree nodes / other stacks — and surface far away
/// as e.g. a BTreeMap height assertion or a smashed neighbour canary.
/// The canary word sits at the *allocation* base (below the slack), and
/// debug_journal_dispatch reads top - SIZE - SLACK: an overrun trips it
/// exactly when it reaches the slack's bottom — the last word before the
/// heap neighbour — while overruns within the slack corrupt only dead
/// space inside our own allocation.
pub const STACK_GUARD_SLACK: usize = 4096;

/// Sentinel word painted over the usable region of every newly allocated
/// kernel stack under `#[cfg(feature = "diag")]` to measure high-water usage
/// before replacing `STACK_GUARD_SLACK` with a real guard page.
/// (`alloc_kernel_stack` has no `tid` parameter, so a fixed non-canonical
/// pattern is used instead of embedding `tid`.)
#[cfg(feature = "diag")]
const STACK_HWM_SENTINEL: u64 = 0xA5A5_5A5A_A5A5_A5A5;

/// Paint `[base + STACK_GUARD_SLACK, base + STACK_GUARD_SLACK + KERNEL_STACK_SIZE)`
/// with `STACK_HWM_SENTINEL`, leaving `STACK_CANARY` at `base` untouched.
#[cfg(feature = "diag")]
#[inline]
unsafe fn paint_kernel_stack_hwm(base: u64) {
    let usable = (base + STACK_GUARD_SLACK as u64) as *mut u64;
    let words = KERNEL_STACK_SIZE / core::mem::size_of::<u64>();
    for i in 0..words {
        // SAFETY: caller just allocated `KERNEL_STACK_SIZE + STACK_GUARD_SLACK`
        // bytes at `base` with 16-byte alignment; `usable + i` stays strictly
        // inside `[base + STACK_GUARD_SLACK, base + STACK_GUARD_SLACK + KERNEL_STACK_SIZE)`.
        unsafe { usable.add(i).write_volatile(STACK_HWM_SENTINEL) };
    }
}

/// Scan a dying thread's kernel stack from `usable_base` upward to `top` for
/// the first non-sentinel word (the deepest touched stack slot) and report
/// `[stack-hwm]` via `dprintln!`. Allocation-free; `diag`-only.
#[cfg(feature = "diag")]
unsafe fn report_kernel_stack_hwm(tid: u64, base: u64, top: u64) {
    let usable_base = base + STACK_GUARD_SLACK as u64;
    if top <= usable_base {
        return;
    }
    let words = ((top - usable_base) as usize) / core::mem::size_of::<u64>();
    let ptr = usable_base as *const u64;
    let mut first_touched = words;
    for i in 0..words {
        // SAFETY: `base` points to a live allocation of
        // `KERNEL_STACK_SIZE + STACK_GUARD_SLACK` bytes being dropped now
        // (last-Arc drop: no other CPU holds a reference); `i < words` keeps
        // reads strictly within the usable region.
        let w = unsafe { ptr.add(i).read_volatile() };
        if w != STACK_HWM_SENTINEL {
            first_touched = i;
            break;
        }
    }
    let used = (words - first_touched) * core::mem::size_of::<u64>();
    let headroom = first_touched * core::mem::size_of::<u64>();
    crate::dprintln!(
        "[stack-hwm] tid={} top={:#x} used={}/{} headroom={}",
        tid,
        top,
        used,
        KERNEL_STACK_SIZE,
        headroom
    );
}

/// TEMP-DIAG (wild-jump hunt): owner of each live kernel stack, keyed by
/// its top. At a fault the stack under `rsp` can then be attributed: an
/// owner different from the running thread means stack aliasing (one
/// stack used by two threads), which a plain sentinel cannot tell.
/// Lock-free fixed table, diag builds only. Delete after the hunt.
#[cfg(feature = "diag")]
const STACK_OWNER_SLOTS: usize = 512;
#[cfg(feature = "diag")]
static STACK_OWNER_TOP: [core::sync::atomic::AtomicU64; STACK_OWNER_SLOTS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; STACK_OWNER_SLOTS];
#[cfg(feature = "diag")]
static STACK_OWNER_TID: [core::sync::atomic::AtomicU64; STACK_OWNER_SLOTS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; STACK_OWNER_SLOTS];

#[cfg(feature = "diag")]
pub fn record_stack_owner(top: u64, tid: u64) {
    if top == 0 {
        return;
    }
    for i in 0..STACK_OWNER_SLOTS {
        let t = STACK_OWNER_TOP[i].load(Ordering::Relaxed);
        if t == top || t == 0 {
            if STACK_OWNER_TOP[i]
                .compare_exchange(t, top, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                STACK_OWNER_TID[i].store(tid, Ordering::Relaxed);
                return;
            }
        }
    }
}

#[cfg(feature = "diag")]
pub fn clear_stack_owner(top: u64) {
    for i in 0..STACK_OWNER_SLOTS {
        if STACK_OWNER_TOP[i].load(Ordering::Relaxed) == top {
            STACK_OWNER_TID[i].store(0, Ordering::Relaxed);
            STACK_OWNER_TOP[i].store(0, Ordering::Relaxed);
            return;
        }
    }
}

/// Owner tid of the kernel stack containing `sp`, if recorded.
/// Lock-free (atomics only): safe from the fault/panic path.
#[cfg(feature = "diag")]
pub fn stack_owner_of(sp: u64) -> Option<u64> {
    let span = (KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64;
    for i in 0..STACK_OWNER_SLOTS {
        let top = STACK_OWNER_TOP[i].load(Ordering::Relaxed);
        if top != 0 && sp < top && sp >= top.saturating_sub(span) {
            return Some(STACK_OWNER_TID[i].load(Ordering::Relaxed));
        }
    }
    None
}

/// Allocate a 64 KiB kernel stack and return its top.
///
/// Primary path: a fixed slot in the vmalloc-window stack arena
/// (`memory::vmalloc::alloc_stack`), with an unmapped guard page directly
/// below the canary/slack page, so an overflow faults instead of
/// corrupting a neighbour. The canary stays at `top - SIZE - SLACK` and
/// the layout stays `[canary][slack][usable]` from the top down
/// (AGENTS.md §16.11).
///
/// Fallback: when the arena is exhausted (more than
/// `vmalloc::STACK_SLOTS` live stacks) or a frame allocation fails, the
/// historical contiguous heap allocation is used. `free_kernel_stack`
/// tells the two apart by the exact slot-top match.
pub fn alloc_kernel_stack() -> u64 {
    // Arena first; the fallback keeps the old behaviour under exhaustion
    // instead of panicking on a hard slot cap.
    let top = match crate::memory::vmalloc::alloc_stack() {
        Some(top) => top,
        None => {
            let layout =
                Layout::from_size_align(KERNEL_STACK_SIZE + STACK_GUARD_SLACK, 16).unwrap();
            let ptr = unsafe { alloc_zeroed(layout) } as u64;
            assert_ne!(ptr, 0, "Kernel heap exhausted");
            ptr + (KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64
        }
    };
    diag_add!(KSTACK_ALLOC, 1);
    let base = top - (KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64;
    #[cfg(feature = "diag")]
    // SAFETY: `base` is the first byte above the stack's guard page (arena
    // slot) or the base of the heap fallback allocation; either way
    // `[base, top)` is mapped and owned exclusively by this stack.
    unsafe {
        paint_kernel_stack_hwm(base)
    };
    // SAFETY: `base` is mapped, 8-aligned and owned by this stack (see
    // above); the canary word is the §16.11 canary at the slack's base.
    unsafe { (base as *mut u64).write_volatile(STACK_CANARY) };
    // TEMP-DIAG (stack lifetime): correlate alloc/free pairs for the
    // framezero victim stack. Delete after FF audit.
    #[cfg(feature = "diag")]
    {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 512 {
            crate::dprintln!("[stkalloc] top={:#x}", top);
        }
    }
    top
}

/// Free one kernel stack returned by `alloc_kernel_stack` (only
/// `Thread::drop` frees stacks). `tid` is diagnostic-only.
///
/// Arena tops go back to `vmalloc::free_stack` (unmap, range shootdown,
/// frames, FIFO tail). Heap-fallback tops go back to the allocator exactly
/// as before. A top that matches neither is counted in
/// `KSTACK_FREE_SKIP` (a bogus stack top: a bug, not a normal event).
pub fn free_kernel_stack(top: u64, tid: u64) {
    #[cfg(feature = "diag")]
    clear_stack_owner(top);
    #[cfg(not(feature = "diag"))]
    let _ = tid; // diagnostic-only parameter
    // Never free the stack this thread executes on: the exit funnel stashes
    // the dying thread's handle so it drops only after the RSP switch
    // (`tasks.rs` exit-funnel comment, "its kernel stack is the executing
    // stack"). Unmapping it under ourselves is fatal, so fail loudly.
    let total = (KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64;
    let rsp = crate::arch::x86_64::cpu::read_rsp();
    if top > rsp && rsp >= top.saturating_sub(total) {
        // Name the owner relationship before dying: is the Thread being
        // dropped the one this CPU is executing? try_lock only - the
        // fault/panic path must never re-enter CPUS or a Thread lock.
        let cpu = crate::smp::current_cpu_id() as usize;
        let cur_tid = crate::smp::CPUS
            .get(cpu)
            .and_then(|l| l.try_lock())
            .and_then(|g| g.as_ref().and_then(|c| c.current.clone()))
            .and_then(|h| h.try_lock().map(|t| t.id));
        // Frame-writer stamps for this stack: tick / exec / deliver / ...
        dump_frame_writers(rsp, false);
        // TEMP-DIAG: scan the live stack for kernel-text return addresses
        // so the caller chain of the offending Thread::drop is recoverable
        // from the debugcon log.
        #[cfg(feature = "diag")]
        {
            let (lo, hi) = ktext_bounds();
            let mut a = rsp;
            let limit = core::cmp::min(top, rsp.saturating_add(0x2000));
            let mut n = 0;
            while a + 8 <= limit && n < 96 {
                // SAFETY: `a` walks the live kernel stack [rsp, top).
                let w = unsafe { *(a as *const u64) };
                if w >= lo && w < hi {
                    crate::dprintln!("[panic-bt] +{:#x} {:#x}", a - rsp, w);
                    n += 1;
                }
                a += 8;
            }
        }
        panic!(
            "freeing the executing kernel stack: top={:#x} rsp={:#x} tid={} is_current={} cur_tid={:?} cpu={}",
            top, rsp, tid, cur_tid == Some(tid), cur_tid, cpu
        );
    }
    if crate::memory::vmalloc::is_stack_top(top) {
        #[cfg(feature = "diag")]
        {
            let base = top - (KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64;
            // SAFETY: arena base..top is mapped (guard is below `base`) and
            // this is the owning instance's last reference.
            unsafe { report_kernel_stack_hwm(tid, base, top) };
            static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 512 {
                crate::dprintln!("[stkfree] tid={} base={:#x} top={:#x}", tid, base, top);
            }
        }
        crate::memory::vmalloc::free_stack(top);
        diag_add!(KSTACK_FREE, 1);
        return;
    }
    if top >= total {
        let base = top - total;
        // Range guard rejects dummy tops (test threads pass 0): a real
        // heap block -- small-class slab chunks and >2048B direct-buddy
        // blocks alike -- is an HHDM pointer.
        if base >= shared::boot::boot_info::HHDM_BASE.0 && base % 16 == 0 {
            let layout =
                Layout::from_size_align(KERNEL_STACK_SIZE + STACK_GUARD_SLACK, 16).unwrap();
            // TEMP-DIAG (stack lifetime + high-water): see alloc site.
            #[cfg(feature = "diag")]
            {
                // SAFETY: last-Arc drop before `dealloc`; `base` owns
                // `KERNEL_STACK_SIZE + STACK_GUARD_SLACK` bytes.
                unsafe { report_kernel_stack_hwm(tid, base, top) };
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 512 {
                    crate::dprintln!("[stkfree] tid={} base={:#x} top={:#x}", tid, base, top);
                }
            }
            // SAFETY: `base` came from `alloc_zeroed` with this exact layout
            // (heap fallback in alloc_kernel_stack) and is owned solely by
            // this dying thread.
            unsafe { alloc::alloc::dealloc(base as *mut u8, layout) };
            diag_add!(KSTACK_FREE, 1);
            return;
        }
    }
    diag_add!(KSTACK_FREE_SKIP, 1);
}

/// Allocates a small dedicated stack used by `syscall_entry` so that a thread's
/// syscall frame is not clobbered by another thread's syscalls (the previous
/// single global `SYSCALL_STACK` corrupted frames across fork/exec).
pub const SYSCALL_STACK_BYTES: usize = 49152;

pub fn alloc_syscall_stack() -> u64 {
    // ponytail: 16KB to match the original global; 4KB overflows deep syscall paths.
    // +STACK_GUARD_SLACK below the usable base (see alloc_kernel_stack).
    let layout =
        Layout::from_size_align(SYSCALL_STACK_BYTES + STACK_GUARD_SLACK, 16).unwrap();
    let ptr = unsafe { alloc_zeroed(layout) } as u64;
    assert_ne!(ptr, 0, "Kernel heap exhausted");
    unsafe { (ptr as *mut u64).write_volatile(STACK_CANARY) };
    ptr + (SYSCALL_STACK_BYTES + STACK_GUARD_SLACK) as u64
}

pub const THREAD_FRAME_SIZE: u64 = 0xA0;

pub fn build_child_kernel_stack(
    user_rsp: u64,
    user_rip: u64,
    user_rflags: u64,
    r9: u64,
    rbx: u64,
    rbp: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    child_rdx: u64,
    child_r8: u64,
    child_r10: u64,
) -> (u64, u64, u64) {
    let stack_top = alloc_kernel_stack();
    // Single-stack model: syscalls run on the kernel stack directly
    // (Linux shape); no dedicated syscall stack is allocated.
    let syscall_stack_top = 0u64;
    #[cfg(feature = "dsp_verbose")]
    crate::dprintln!(
        "[KSTK] build frame base={:#x} ktop={:#x} systop={:#x} rip={:#x}",
        stack_top - THREAD_FRAME_SIZE, stack_top, syscall_stack_top, user_rip
    );
    let base = stack_top - THREAD_FRAME_SIZE;
    // TEMP-DIAG (T2): this builder writes rip/cs/rsp slots.
    stamp_frame_writer(base, FRAME_WRITER_CHILD_STACK);
    let frame = base as *mut u64;

    unsafe {
        *frame.add(0) = 0; // rax (fork returns 0 in child)
        *frame.add(1) = rbx;
        *frame.add(2) = 0; // rcx (scratch)
        // Initial rdx on the child's resume frame. Clone3 children must
        // resume the syscall return with the parent's user registers;
        // glibc's __GI___clone3 child path is `call *%rdx` and expects the
        // thread-function pointer (the syscall's user rdx) here — the frame
        // otherwise seeds 0, so the child calls NULL. For fork/clone
        // children it stays the scratch 0 it always was.
        *frame.add(3) = child_rdx;
        *frame.add(4) = 0; // rsi (scratch)
        *frame.add(5) = 0; // rdi (scratch)
        *frame.add(6) = rbp;
        // Initial r8 on the child's resume frame. Clone3 children resume the
        // syscall return with the parent's user registers; glibc's __clone3
        // child path is `mov %r8,%rdi; call *%rdx`, i.e. r8 carries the
        // thread-function argument (the thread descriptor). Seeding it 0
        // calls start_thread(NULL), which faults at 0x618 and never stores
        // pd->result — pthread_join then reads 0. For fork/clone children it
        // stays the scratch 0 it always was.
        *frame.add(7) = child_r8;
        *frame.add(8) = r9; // r9
        // Preserve r10 (syscall arg4) for clone/clone3 children (Linux
        // preserves caller registers across clone except rax=0 and
        // rcx/r11 clobbered by SYSCALL).
        *frame.add(9) = child_r10;
        *frame.add(10) = 0; // r11 (scratch)
        *frame.add(11) = r12;
        *frame.add(12) = r13;
        *frame.add(13) = r14;
        *frame.add(14) = r15;

        *frame.add(15) = user_rip; // rip
        *frame.add(16) = USER_CODE_SELECTOR as u64; // cs
        *frame.add(17) = user_rflags; // rflags
        *frame.add(18) = user_rsp; // rsp
        *frame.add(19) = USER_DATA_SELECTOR as u64; // ss
    }
    (base, stack_top, syscall_stack_top)
}

/// Build a resume frame for a pure kernel thread: same CpuContext layout
/// as `build_child_kernel_stack`, but CS/SS are the kernel selectors and
/// RSP is the kernel stack top minus 8 (SysV entry alignment: rsp%16==8
/// at function entry, as if a call had pushed a return address).
/// RDI (slot 5) carries the entry argument.
pub fn build_kernel_thread_stack(entry_addr: u64, arg: u64) -> (u64, u64, u64) {
    let stack_top = alloc_kernel_stack();
    // Single-stack model: syscalls run on the kernel stack directly
    // (Linux shape); no dedicated syscall stack is allocated.
    let syscall_stack_top = 0u64;
    let base = stack_top - THREAD_FRAME_SIZE;
    let frame = base as *mut u64;
    unsafe {
        for i in 0..15 {
            *frame.add(i) = 0;
        }
        *frame.add(5) = arg; // rdi
        *frame.add(15) = entry_addr; // rip
        *frame.add(16) = crate::arch::x86_64::gdt::KERNEL_CODE_SELECTOR as u64;
        *frame.add(17) = 0x202; // rflags IF=1
        *frame.add(18) = stack_top - 8; // rsp (fake return slot)
        *frame.add(19) = crate::arch::x86_64::gdt::KERNEL_DATA_SELECTOR as u64;
    }
    (base, stack_top, syscall_stack_top)
}

/// Shared dummy process for kernel threads: never inserted into
/// PROCESS_TABLE (PID 1 must never see/reap these), cr3 = kernel.
static KERNEL_THREAD_PROC: SpinLock<Option<Arc<SpinLock<Process>>>> =
    SpinLock::new(None);

pub fn kernel_thread_proc() -> Arc<SpinLock<Process>> {
    let mut g = KERNEL_THREAD_PROC.lock();
    if g.is_none() {
        let p = Process::new(
            next_pid(),
            0,
            // SAFETY: KERNEL_CR3 is set once during early boot init,
            // before any kthread can be spawned.
            unsafe { crate::arch::x86_64::cpu::KERNEL_CR3 },
            10,
        );
        *g = Some(Arc::new(SpinLock::new(p)));
    }
    g.clone().unwrap()
}

/// Spawn a parkable kernel thread running `entry(arg)`.
///
/// The thread is a plain `Thread` on a dummy kernel process (never in
/// PROCESS_TABLE, never signal-delivered: `can_deliver` requires a user
/// CS, and this thread's resume frame is kernel CS). It parks via
/// `block_current_thread(PendingBlock::IoWait { ring_id })` and is
/// woken by `wake_io_waiters(ring_id)`. The wake-seq baseline is
/// captured HERE at spawn time so a wake racing the first park is not
/// lost. Entry functions must not return (wrap work in a park loop);
/// returning would resume into garbage — a `-> !` type enforces it.
pub fn kthread_spawn(entry: fn(u64) -> !, arg: u64) -> u64 {
    let tid = next_tid();
    let (stack_ptr, kernel_stack_top, syscall_stack_top) =
        build_kernel_thread_stack(entry as usize as u64, arg);
    let mut thread = Thread::new(
        tid,
        kernel_thread_proc(),
        stack_ptr,
        kernel_stack_top,
        syscall_stack_top,
        10,
        0,
    );
    thread.pipe_seq_baseline = IO_WAKE_SEQ.load(Ordering::Relaxed);
    let h = thread_handle(thread);
    crate::sched::rq_push(crate::smp::current_cpu_id() as usize, &h, true);
    tid
}


#[rustfmt::skip]
#[derive(Debug, Default, Clone,Copy)]
#[repr(C)]
pub struct CpuContext {
    pub rax: u64, pub rbx: u64, pub rcx: u64, pub rdx: u64,
    pub rsi: u64, pub rdi: u64, pub rbp: u64, pub r8: u64,
    pub r9:  u64, pub r10: u64, pub r11: u64, pub r12: u64,
    pub r13: u64, pub r14: u64, pub r15: u64, pub rip: u64,
    pub cs: u64,pub rflags: u64,pub rsp: u64, pub ss: u64
}

// ponytail: queue for readability — bitmask retained for fast ready check, queue carries si_value/pid
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigInfo {
    pub signo: i32,
    pub code: i32, // SI_USER=0, SI_QUEUE=-1
    pub pid: u64,
    pub value: i64,
}
pub const SI_USER: i32 = 0;
pub const SI_QUEUE: i32 = -1;
/// AIO/`timer_create` completion (Linux `SI_TIMER`).
pub const SI_TIMER: i32 = -2;
/// Explicit kernel-internal send. The PID-1 delivery guard keys
/// permission on this code instead of the old `pid == 0` fail-open
/// (ptrace-injected signals recorded pid 0 and bypassed the guard).
pub const SI_KERNEL: i32 = -128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStatus {
    Running,
    Stopped,
    Zombie,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct RLimit {
    pub rlim_cur: u64,
    pub rlim_max: u64,
}

/// Per-thread FPU state. The kernel itself is compiled without SSE/AVX
/// (integer-only), so the only FPU users are user threads and the CPU FPU
/// registers leak across context switches unless we save/restore them. This is
/// the modern form of AGENTS invariant: save on park/switch, restore before the
/// iretq into the next thread.
///
/// `Box<FpuBuf>` is shared by all clones of a Thread (like Arc), so the
/// fxsave/fxrstor buffer is unique per logical thread, never per-clone.
#[repr(C, align(64))]
pub struct FpuBuf {
    // XSAVEOPT area for XCR0=0x7 (x87|SSE|AVX): 512B legacy FXSAVE
    // area + 256B YMM area + header, rounded to Ferrite's 1024B.
    // fxsave/fxrstor would silently discard upper YMM halves on
    // every context switch (AVX corruption in JIT/NSS code).
    pub data: [u8; 1024],
}

// ── rt_sigframe FPU image layout (XSAVE, XCR0 = x87|SSE|AVX) ─────────────
//
// `deliver_pending` places the interrupted thread's XSAVE image in a
// 64-byte-aligned area below the rt_sigframe, points
// `SigContext.fpstate` (offset 184 in arch/x86_64/abi.rs) at it and
// advertises it with `uc_flags & UC_FP_XSTATE`; `rt_sigreturn`
// (syscalls/sig.rs) validates and restores it. XCR0 = 0x7
// (arch/x86_64/cpu.rs:init_fpu_sse), so the image is the 512-byte legacy
// FXSAVE area + the 64-byte XSAVE header + the 256-byte YMM area, rounded
// to FpuBuf's 1024 bytes.
pub const FP_XSTATE_BYTES: u64 = 1024;
/// `FP_XSTATE_MAGIC2` ("SXFP") written just past the XSAVE image (Linux
/// x86 FP_XSTATE_MAGIC2): lets `rt_sigreturn` tell this extended image
/// from a legacy 512-byte FXSAVE one, and proves delivery wrote the area.
pub const FP_XSTATE_MAGIC2: u32 = 0x4650_5853;
pub const FP_XSTATE_MAGIC2_OFF: u64 = FP_XSTATE_BYTES;
/// XSAVE header offsets inside the image (SDM: the header follows the
/// 512-byte legacy area): XSTATE_BV, XCOMP_BV, then 48 reserved bytes.
pub const FP_XSTATE_XSTATE_BV_OFF: u64 = 512;
pub const FP_XSTATE_XCOMP_BV_OFF: u64 = 520;
pub const FP_XSTATE_HDR_RESERVED_OFF: u64 = 528;
pub const FP_XSTATE_HDR_RESERVED_LEN: usize = 48;
/// MXCSR inside the legacy area. Bits 16..=31 are reserved: XRSTOR raises
/// #GP when they are set, and a #GP in kernel mode is a kernel panic.
pub const FP_MXCSR_OFF: u64 = 24;
pub const FP_MXCSR_RESERVED: u32 = 0xffff_0000;
/// State components XCR0 enables (x87|SSE|AVX): XSTATE_BV may name no
/// others, or XRSTOR raises #GP.
pub const FP_XCR0_SUPPORTED: u64 = 0x7;
/// `UContext.uc_flags` bits (Linux x86: UC_FP_XSTATE | UC_SIGCONTEXT_SS |
/// UC_STRICT_RESTORE_SS). Delivery sets all three; `rt_sigreturn` honours
/// UC_FP_XSTATE when deciding whether `fpstate` is an extended image.
pub const UC_FP_XSTATE: u64 = 1;
pub const UC_SIGCONTEXT_SS: u64 = 2;
pub const UC_STRICT_RESTORE_SS: u64 = 4;

pub fn fpu_save_to(addr: u64) {
    // SAFETY: addr is a 64B-aligned FpuBuf (init/Arc<FpuBuf>); XSAVEOPT
    // requires 64B alignment. XCR0=0x7 set by init_fpu_sse on BSP+APs.
    unsafe {
        Current::fpu_save(addr as *mut u8);
    }
}

pub fn fpu_restore_from(addr: u64) {
    // SAFETY: as fpu_save_to (XRSTOR reads XCR0-selected components;
    // xstate_bv in the buffer header selects saved components).
    unsafe {
        Current::fpu_restore(addr as *const u8);
    }
}

impl FpuBuf {
    /// Capture the current CPU FPU state (used to seed a fresh thread so the
    /// buffer always holds a valid fxsave image, never a zero MXCSR).
    pub fn init() -> alloc::sync::Arc<FpuBuf> {
        let b = alloc::sync::Arc::new(FpuBuf { data: [0; 1024] });
        fpu_save_to(core::ptr::addr_of!(b.data) as u64);
        b
    }
}

pub const RLIMIT_CPU: usize = 0;
pub const RLIMIT_FSIZE: usize = 1;
pub const RLIMIT_DATA: usize = 2;
pub const RLIMIT_STACK: usize = 3;
pub const RLIMIT_CORE: usize = 4;
pub const RLIMIT_RSS: usize = 5;
pub const RLIMIT_NPROC: usize = 6;
pub const RLIMIT_NOFILE: usize = 7;
pub const RLIMIT_MEMLOCK: usize = 8;
pub const RLIMIT_AS: usize = 9;
pub const RLIM_NLIMITS: usize = 16;
pub const RLIM_INFINITY: u64 = !0;

pub fn default_rlimits() -> [RLimit; RLIM_NLIMITS] {
    let mut limits = [RLimit { rlim_cur: RLIM_INFINITY, rlim_max: RLIM_INFINITY }; RLIM_NLIMITS];
    limits[RLIMIT_STACK] = RLimit {
        rlim_cur: 8 * 1024 * 1024, // 8 MB default stack limit
        rlim_max: 8 * 1024 * 1024,
    };
    limits[RLIMIT_NOFILE] = RLimit {
        rlim_cur: 1024,
        rlim_max: 4096,
    };
    // Core dumps are opt-in, as on Linux distributions (soft 0, hard
    // unlimited): a crashing probe must not silently fill the disk, and
    // a program that wants a core raises the soft limit itself. The
    // hard limit stays infinity so unprivileged programs can.
    limits[RLIMIT_CORE] = RLimit {
        rlim_cur: 0,
        rlim_max: RLIM_INFINITY,
    };
    limits
}

/// Shared file-descriptor table (CLONE_FILES).
#[derive(Clone)]
pub struct FilesStruct {
    pub fd_table: Vec<Option<Arc<SpinLock<OpenFile>>>>,
    /// Per-fd close-on-exec flag, parallel to `fd_table` (index == fd).
    pub fd_cloexec: Vec<bool>,
    pub stdin_nonblock: bool,
}

pub struct Process {
    pub pid: u64,
    pub ppid: u64,
    pub cr3: PhysAddr,
    /// TLB metadata of this address space: PCID, generation and the
    /// mask of CPUs running it. Shared (`Arc`) with every Process that
    /// names the same PML4 -- `CLONE_VM`/vfork siblings -- so a mapping
    /// change on either side shoots down every CPU running the space.
    /// See `memory::space::AsTlb` (and VFORK-MT.md). The PCID is freed
    /// exactly once, by the last AsTlb owner, never from here.
    pub as_tlb: alloc::sync::Arc<crate::memory::space::AsTlb>,
    pub heap_brk: VirtAddr,
    pub mmap_base: VirtAddr,
    pub mm: alloc::sync::Arc<crate::memory::vma::Mm>,
    /// System V shared-memory segments currently attached (shmid values),
    /// tracked so `nattch` is decremented when the process exits without
    /// calling `shmdt`.
    pub shm_attachments: Vec<i32>,
    /// File descriptor table. Wrapped in Arc<SpinLock> so CLONE_FILES can
    /// share it between parent and child. Access via `p.files.lock()`.
    pub files: Arc<SpinLock<FilesStruct>>,
    pub status: ProcessStatus,
    /// Atomic flag for quick stopped check without locking (avoids deadlock with scheduler).
    pub stopped: core::sync::atomic::AtomicBool,
    /// The signal that caused this process to stop (for waitpid).
    pub stop_signal: i32,
    /// Whether this process has been continued after being stopped (for WCONTINUED).
    pub continued: bool,
    pub exit_code: i32,
    /// Signal number that killed this process, or 0 for a normal exit.
    ///
    /// `wait4` reports `WIFSIGNALED`/`WTERMSIG` from this field instead of
    /// decoding `exit_code`. Without it, a program that called
    /// `exit_group(137)` (i.e. exit code 137) was indistinguishable from
    /// one killed by `SIGKILL` (also `128 + 9`). Only `exit_signal` sets it;
    /// a plain `exit_group(code)` leaves it 0, so the raw `exit_code` ABI is
    /// unchanged.
    pub death_signal: i32,
    /// Core-dump claim for this dying process: 0 = none yet, 1 = a dump is
    /// in progress (or died inside one). Set by `try_core_dump` before any
    /// I/O and never reset: the process is dying, and a fault inside the
    /// dump must not start a second one. See tasks/signal.rs.
    pub core_dump_state: u8,
    pub children: Vec<Arc<SpinLock<Process>>>,
    // wait_queue removed: child-wait blocking uses the global CHILD_WAIT_QUEUE
    // instead.  Keeping a per-process VecDeque<Thread> created a second
    // ownership site that was never actually read back by any wakeup path.
    /// Per-signal dispositions, indexed by `signo - 1` (Linux's
    /// `sighand->action[sig-1]` convention). `NSIG_SLOTS` covers every
    /// signal 1..=NSIG (64): glibc reserves 32 `SIGCANCEL` for
    /// pthread_cancel and 33 `SIGSETXID` for cross-thread setuid, RT
    /// signals run 34..=64. Index 64 is unused padding.
    pub sigactions: [SigAction; NSIG_SLOTS],
    pub pending: u64,
    pub sigqueue: VecDeque<SigInfo>,
    pub canary: u64,
    pub priority: u8,
    pub nice: i32,
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    /// File-system uid/gid (`setfsuid`/`setfsgid`): the identity file-access
    /// checks run as. Follows euid/egid on credential changes (see proc.rs
    /// setuid/setresid sync points); defaults to euid/egid at creation.
    pub fsuid: u32,
    pub fsgid: u32,
    /// File-creation mask, set by `umask(2)`.
    ///
    /// Needed because `umask` was not dispatched, so it returned the
    /// dispatcher's ENOSYS default. Programs that read it back treat a
    /// negative return as the *old* mask, so they got `-38` — which `nix`'s
    /// `Mode::from_bits_truncate` rejects, and zellij died at its umask probe
    /// with "[BUG] umask returned invalid Mode" before reaching any of its own
    /// logic.
    pub umask: u32,
    /// The supplementary group list (`getgroups(2)`).
    ///
    /// Access checks classify a caller against the file's group by its
    /// **effective gid or any supplementary group**; a system that consulted
    /// only the primary gid would deny a user their own shared files. Empty
    /// for root's initial processes, which is Linux's own default.
    pub groups: alloc::vec::Vec<u32>,
    /// The capability bits this process holds. See `crate::fs::perm`.
    ///
    /// A uid-0 process starts with all of them and loses them when it drops
    /// its uid — otherwise `setuid(1000)` would change only what `getuid`
    /// reports while every access check kept the root bypasses.
    pub caps: u32,
    /// Effective capabilities — those actually checked during access checks.
    pub cap_effective: u32,
    /// Permitted capabilities — the ceiling on what can be made effective.
    pub cap_permitted: u32,
    /// Inheritable capabilities — those preserved across exec.
    pub cap_inheritable: u32,
    /// Bounding capabilities — limiting set for `execve(2)` and `PR_CAPBSET_*`.
    pub cap_bounding: u32,
    /// Ambient capabilities — preserved across `execve(2)` for unprivileged programs.
    pub cap_ambient: u32,
    // ── Job control ────────────────────────────────────────────────────────────
    //
    // Real session/process-group state, which did not exist: `setpgid` was a
    // stub returning 0 and `setsid` just returned the pid. A program could
    // therefore create a session, believe it had a controlling terminal (its
    // `TIOCSCTTY` also returned 0 without recording anything), and then never
    // learn that a `SIGTTIN` should have stopped it. Everything below is what
    // makes `TIOCSCTTY` mean something and gives `ISIG` a group to signal.
    //
    // Invariant: `pgid` is a *pid* (the group leader's), not a separate counter.
    // A thread inherits the process's values and `fork_from` copies them, which
    // is why a child lands in its parent's group unless it moves.

    /// Process group id. Equals `pid` for a group leader.
    pub pgid: u64,
    /// Session id. Equals `pid` for a session leader.
    pub sid: u64,
    /// The VT this process group has as its controlling terminal, or 0 for
    /// none. Only meaningful when `sid` matches the session that claimed it.
    pub ctty_vt: u16,
    /// The VT this session owns, or 0. Set by `TIOCSCTTY`; a session may have
    /// at most one controlling terminal, which is the rule `TIOCSCTTY` enforces.
    pub ctty_owner_sid: u64,
    pub cwd: String,
    /// Filesystem root for this process (default "/"). Absolute user paths are
    /// resolved as `root + path`; `chroot`/`pivot_root` move it.
    pub root: String,
    /// All namespaces for this process. Cloned on fork, replaced on unshare.
    pub namespaces: crate::fs::ns::NamespaceSet,
    /// This process's cgroup (v2). Inherited on fork; moved by writes
    /// to cgroup.procs/cgroup.threads. Membership for controller
    /// accounting is computed by scanning PROCESS_TABLE (fs/cgroup.rs).
    pub cgroup: alloc::sync::Arc<crate::fs::cgroup::Cgroup>,
    /// `PR_SET_NO_NEW_PRIVS` — once set, cannot be cleared.
    pub no_new_privs: bool,
    /// Stacked Landlock domain (shared across fork/clone of this process).
    pub landlock: alloc::sync::Arc<SpinLock<crate::syscalls::landlock::LandlockDomain>>,
    /// Fast-path flag: true once any Landlock layer is active.
    pub landlock_active: core::sync::atomic::AtomicBool,
    /// Linux `/proc/<pid>/oom_score_adj` (`-1000..=1000`). Inherited on fork.
    pub oom_score_adj: i16,
    /// `PR_SET_PDEATHSIG` — signal sent when the parent dies.
    pub pdeath_sig: i32,
    /// `PR_SET_CHILD_SUBREAPER` — orphaned descendants are reparented here
    /// instead of to PID 1. Set via prctl(36); children do not inherit it.
    pub is_child_subreaper: bool,
    /// Per-process mm RW lock (mmap_lock analogue): page-fault paths
    /// take it read-shared, fork/exec-teardown/munmap/mprotect take it
    /// write-exclusive. See tasks/mm_lock.rs. Arc so fault paths can
    /// clone it without holding process.lock().
    pub mm_lock: alloc::sync::Arc<MmLock>,
    pub exe_path: String,
    /// /proc/<pid>/cmdline + environ contents (NUL-joined strings with
    /// trailing NUL, captured at execve; empty for kernel-spawned procs).
    pub cmdline: Vec<u8>,
    pub environ: Vec<u8>,
    pub threads_count: usize,
    /// Every thread belonging to this process, by tid.
    ///
    /// `threads_count` alone was not enough, and the symptom was a threaded
    /// client silently losing threads. A thread calling `exit_group` found no
    /// way to find its siblings, so it marked the process a zombie and dropped
    /// the count to zero while the others kept running — the process was over
    /// from the group's point of view but its threads were still scheduled.
    /// zellij (client + server + screen + wasm threads) lost its client this
    /// way and the server then logged "No client ids in screen found" forever.
    ///
    /// Holding the `Thread` means holding its kernel stack pointer, so this is
    /// also what makes it possible to signal or reap an individual thread.
    pub threads: BTreeMap<u64, ThreadHandle>,
    /// CPU time accounted for `times`/`getrusage`, in timer ticks (1ms).
    /// `utime` counts ticks with the thread in user mode, `stime` in kernel.
    pub utime: u64,
    pub stime: u64,
    /// CPU time of *reaped* children (`tms_cutime`/`tms_cstime`,
    /// `getrusage(RUSAGE_CHILDREN)`, and the parent half of wait4's
    /// rusage). A child's own accumulated children time is folded in
    /// on reap, so grandchildren propagate (Linux `wait_task_zombie`).
    pub cutime: u64,
    pub cstime: u64,
    pub rlimits: [RLimit; RLIM_NLIMITS],
    // ── ptrace (PTRACE_*) ────────────────────────────────────────────────────────
    //
    // Minimal ptrace support: enough of the protocol for a tracer to attach,
    // stop, inspect (registers/memory), continue, and detach a tracee. The
    // stop/continue machinery is shared with job control (`ProcessStatus` +
    // `stopped` + `stop_signal`), which is what makes `waitpid(WUNTRACED)`
    // report a ptrace-stop with the right encoding.

    /// pid of the tracer, 0 when not traced. Set by `PTRACE_TRACEME`
    /// (the tracee's own syscall, stores its ppid) or `PTRACE_ATTACH`/
    /// `PTRACE_SEIZE` (the tracer's syscall, stores its pid).
    pub tracer_pid: u64,
    /// Snapshot of the traced process's current thread (kernel stack frame)
    /// captured when it entered a ptrace-stop. Register/memory access run
    /// against `*this`.
    pub ptrace_thread: Option<ThreadHandle>,
    /// The signal whose delivery was intercepted as a ptrace-stop (0 when the
    /// process is running or stopped by ordinary job control). The tracer
    /// re-delivers it via `PTRACE_CONT(pid, sig)` / `PTRACE_DETACH`.
    pub ptrace_sig: i32,
    /// Options from `PTRACE_SEIZE`/`PTRACE_SETOPTIONS` (PTRACE_O_*).
    pub ptrace_flags: u32,
    /// Last ptrace event message for this tracee (PTRACE_GETEVENTMSG):
    /// new child pid for FORK/VFORK/CLONE events, exit status for EXIT.
    pub ptrace_eventmsg: u64,
    /// Last ptrace event code (PTRACE_EVENT_*) for the current stop;
    /// 0 = not an event stop. Encoded into wait4 status bit 16+.
    pub ptrace_event: u8,
    /// Current stop is a syscall-entry/exit stop (wait4 reports
    /// SIGTRAP|0x80 when PTRACE_O_TRACESYSGOOD-style encoding applies).
    pub ptrace_syscall_stop: bool,
    /// Syscall-stop mode: set only by a PTRACE_SYSCALL resume, cleared
    /// by CONT/DETACH. Boundary stops fire only in this mode (Linux
    /// semantics — a plain CONT must not stop at syscall boundaries).
    pub ptrace_syscall_mode: bool,
    /// CLONE_VFORK completion (vfork audit A/C): sticky done-flag on
    /// the CHILD process, armed by the cloning parent (`Some`, 0 =
    /// pending) and taken+latched to 1 by `release_vfork` on the
    /// child's successful exec or last-thread exit. On `Process`
    /// (shared Arc, not a Thread clone) so it survives the in-place
    /// exec morph and any thread of the child can release it.
    pub vfork_done: Option<Arc<core::sync::atomic::AtomicU32>>,
    /// `CLONE_FS` (`0x200`): when set, `chroot`/`fchroot`/`chdir` also
    /// propagate to this parent process (Chromium's `DropFileSystemAccess`
    /// runs `chroot("/proc/self/fdinfo"); chdir("/");` in a `CLONE_VM |
    /// CLONE_FS | CLONE_VFORK` helper child and expects the parent to be
    /// confined after the child exits).
    pub fs_parent: Option<alloc::sync::Weak<SpinLock<Process>>>,
}

impl Process {
    pub fn new(pid: u64, ppid: u64, cr3: PhysAddr, priority: u8) -> Self {
    diag_add!(FORK_CREATED, 1);
    let tty_arc = Arc::new(SpinLock::new(OpenFile {
            vnode: crate::fs::vfs::VNode::TtyDevice { vt: 0 },
            flags: 0,
            path: alloc::string::String::from("/dev/tty"),
        }));
        Self {
            pid,
            ppid,
            cr3,
            as_tlb: crate::memory::space::AsTlb::new(),
            heap_brk: VirtAddr(0),
            mmap_base: VirtAddr(0x0000_7000_0000_0000),
            files: Arc::new(SpinLock::new(FilesStruct {
                fd_table: alloc::vec![Some(tty_arc.clone()), Some(tty_arc.clone()), Some(tty_arc)], // 0: stdin, 1: stdout, 2: stderr
                fd_cloexec: alloc::vec![false, false, false],
                stdin_nonblock: false,
            })),
            status: ProcessStatus::Running,
            stop_signal: 0,
            continued: false,
            exit_code: 0,
            death_signal: 0,
            core_dump_state: 0,
            stopped: core::sync::atomic::AtomicBool::new(false),
            children: Vec::new(),
            // wait_queue removed — see Process struct comment.
            sigactions: [SigAction::default(); NSIG_SLOTS],
            pending: 0,
            sigqueue: VecDeque::new(),
            canary: 0xCAFEBABE,
            priority,
            nice: 0,
            uid: 0,
            euid: 0,
            suid: 0,
            umask: 0o022,
            groups: Vec::new(),
            caps: crate::fs::perm::CAP_ALL,
            cap_effective: crate::fs::perm::CAP_ALL,
            cap_permitted: crate::fs::perm::CAP_ALL,
            cap_inheritable: 0,
            cap_bounding: crate::fs::perm::CAP_ALL,
            cap_ambient: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            fsuid: 0,
            fsgid: 0,
            mm: crate::memory::vma::Mm::new_empty(),
            shm_attachments: Vec::new(),
            pgid: pid,
            sid: pid,
            ctty_vt: 0,
            ctty_owner_sid: 0,
            cwd: String::from("/"),
            root: String::from("/"),
            namespaces: crate::fs::ns::NamespaceSet::new_root(),
            cgroup: crate::fs::cgroup::global_root(),
            no_new_privs: false,
            landlock: alloc::sync::Arc::new(SpinLock::new(
                crate::syscalls::landlock::LandlockDomain::new(),
            )),
            landlock_active: core::sync::atomic::AtomicBool::new(false),
            oom_score_adj: 0,
            pdeath_sig: 0,
            is_child_subreaper: false,
            mm_lock: alloc::sync::Arc::new(MmLock::new()),
            exe_path: String::new(),
            cmdline: Vec::new(),
            environ: Vec::new(),
            threads_count: 1,
            threads: BTreeMap::new(),
            utime: 0,
            stime: 0,
            cutime: 0,
            cstime: 0,
            rlimits: default_rlimits(),
            tracer_pid: 0,
            ptrace_thread: None,
            ptrace_sig: 0,
            ptrace_flags: 0,
            ptrace_eventmsg: 0,
            ptrace_event: 0,
            ptrace_syscall_stop: false,
            ptrace_syscall_mode: false,
            vfork_done: None,
            fs_parent: None,
        }
    }

    pub fn fork_from(&self, child_pid: u64, child_cr3: PhysAddr) -> Self {
        self.fork_from_with_vmas(child_pid, child_cr3, self.mm.vmas.lock().clone())
    }

    /// Fork taking the VMA snapshot from the caller: the fork path already
    /// holds the mm-write lock for its address-space copy, so cloning the
    /// list again under process.lock() is a redundant 41 KiB allocation in
    /// a critical section (thread-lock-rca2 fix B).
    pub fn fork_from_with_vmas(
        &self,
        child_pid: u64,
        child_cr3: PhysAddr,
        vmas_snap: crate::memory::vma::VmaList,
    ) -> Self {
        diag_add!(FORK_CREATED, 1);
        let new_files = {
            let g = self.files.lock();
            Arc::new(SpinLock::new(FilesStruct {
                fd_table: g.fd_table.clone(),
                fd_cloexec: g.fd_cloexec.clone(),
                stdin_nonblock: g.stdin_nonblock,
            }))
        };
        for &shmid in &self.shm_attachments {
            crate::ipc::sysv::shm_inc_nattch(shmid);
        }
        Self {
            pid: child_pid,
            ppid: self.pid,
            cr3: child_cr3,
            // A copied address space is a new TLB domain; the
            // CLONE_VM share path overwrites this with the parent's.
            as_tlb: crate::memory::space::AsTlb::new(),
            heap_brk: self.heap_brk,
            mmap_base: self.mmap_base,
            files: new_files,
            status: ProcessStatus::Running,
            stop_signal: 0,
            continued: false,
            exit_code: 0,
            death_signal: 0,
            core_dump_state: 0,
            stopped: core::sync::atomic::AtomicBool::new(false),
            children: Vec::new(),
            // wait_queue removed — see Process struct comment.
            sigactions: self.sigactions,
            pending: 0,
            sigqueue: VecDeque::new(),
            canary: 0xCAFEBABE,
            priority: self.priority,
            nice: self.nice,
            uid: self.uid,
            euid: self.euid,
            suid: self.suid,
            umask: self.umask,
            groups: self.groups.clone(),
            caps: self.caps,
            cap_effective: self.cap_effective,
            cap_permitted: self.cap_permitted,
            cap_inheritable: self.cap_inheritable,
            cap_bounding: self.cap_bounding,
            cap_ambient: self.cap_ambient,
            gid: self.gid,
            egid: self.egid,
            sgid: self.sgid,
            fsuid: self.fsuid,
            fsgid: self.fsgid,
            mm: crate::memory::vma::Mm::from_table(vmas_snap),
            shm_attachments: self.shm_attachments.clone(),
            // A forked child starts in its parent's process group and session,
            // with no controlling terminal of its own. That is the POSIX rule
            // and it is what makes a shell's `fork(); setpgid();` the only way
            // to put a job in the background.
            pgid: self.pgid,
            sid: self.sid,
            ctty_vt: 0,
            ctty_owner_sid: 0,
            cwd: self.cwd.clone(),
            root: self.root.clone(),
            namespaces: crate::fs::ns::NamespaceSet::fork_from(&self.namespaces),
            cgroup: self.cgroup.clone(),
            no_new_privs: self.no_new_privs,
            landlock: self.landlock.clone(),
            landlock_active: core::sync::atomic::AtomicBool::new(
                self.landlock_active.load(core::sync::atomic::Ordering::Relaxed),
            ),
            oom_score_adj: self.oom_score_adj,
            pdeath_sig: self.pdeath_sig,
            // Children do not inherit the subreaper flag (Linux semantics).
            is_child_subreaper: false,
            // Seccomp filters are inherited across fork/clone (Linux):
            // the Vec<Arc<..>> clone shares the filter programs.
            // Fresh mm lock for the child's own address space.
            mm_lock: alloc::sync::Arc::new(MmLock::new()),
            exe_path: self.exe_path.clone(),
            cmdline: self.cmdline.clone(),
            environ: self.environ.clone(),
            threads_count: 1,
            threads: BTreeMap::new(),
            utime: 0,
            stime: 0,
            cutime: 0,
            cstime: 0,
            rlimits: self.rlimits,
            tracer_pid: 0,
            ptrace_thread: None,
            ptrace_sig: 0,
            ptrace_flags: 0,
            ptrace_eventmsg: 0,
            ptrace_event: 0,
            ptrace_syscall_stop: false,
            ptrace_syscall_mode: false,
            vfork_done: None,
            fs_parent: None,
        }
    }
}

/// True iff `p` is PID 1 in its own PID namespace.
///
/// Callers must hold `p`'s lock or a snapshot. This takes no locks itself
/// beyond `to_local_pid`'s internal `members` lock, which is a leaf lock: no
/// caller may hold `members` when calling this.
pub fn is_init_process(p: &Process) -> bool {
    p.namespaces.pidns.to_local_pid(p.pid) == Some(1)
}

/// True iff `ancestor` is a strict ancestor of `ns` in the pid-namespace
/// parent chain (`ns` itself does not count: a same-namespace sender is
/// never an ancestor of its own namespace's init).
///
/// Compared by `id`, not `Arc::ptr_eq`: ids come from the monotonic
/// `NEXT_PIDNS_ID` counter (fs/ns.rs), are unique per `PidNamespace`
/// construction, and are never reused, so id equality is at least as
/// strong as allocation identity. Parent links today do store
/// `Arc::clone` of the parent allocation (clone NEWPID in proc.rs,
/// unshare in misc.rs; fork shares via `Arc::clone` in `fork_from`), so
/// `ptr_eq` would also work — but `id` stays correct even if a parent
/// link is ever rebuilt as a fresh `Arc`. Takes no locks: `parent` is an
/// immutable `Option<Arc>` set at construction.
fn pidns_is_strict_ancestor(ancestor: &PidNamespace, ns: &PidNamespace) -> bool {
    let mut cur = ns.parent.as_ref();
    while let Some(a) = cur {
        if a.id == ancestor.id {
            return true;
        }
        cur = a.parent.as_ref();
    }
    false
}

/// PID-1 signal protection predicate (spec §4): may a sender in
/// `sender_ns` deliver `sig` to `target`?
///
/// - Non-init target → always permitted.
/// - `SIGCONT`/`SIGCHLD` → always permitted (the innocuous signals
///   Linux lets through to init).
/// - `SIGKILL`/`SIGSTOP` → permitted iff `sender_ns` is a strict
///   ancestor of the target init's pid namespace. Same-namespace
///   senders — including init signalling itself — are dropped.
/// - Anything else → permitted iff a handler is installed on the
///   target for `sig` (`sa_handler != SIG_DFL`; `SIG_IGN` counts as an
///   installed disposition — permitted here, ignored at delivery).
///
/// Locks `target` alone, briefly. The caller must hold no process lock
/// (AGENTS.md §1: the spinlock is non-reentrant, and `sender_ns` must be
/// cloned-and-dropped beforehand for the same reason).
pub fn signal_permitted_to(
    target: &SpinLock<Process>,
    sig: i32,
    sender_ns: Option<&Arc<PidNamespace>>,
) -> bool {
    if !(1..=NSIG).contains(&sig) {
        return true; // callers validate the range; defer to their EINVAL
    }
    let p = target.lock();
    if !is_init_process(&p) {
        return true;
    }
    if sig == SIGCHLD || sig == SIGCONT {
        return true;
    }
    if sig == SIGKILL || sig == SIGSTOP {
        // `None` = kernel-internal sender (Linux SEND_SIG_PRIV): the
        // kernel lives in the initial pid namespace, which is a strict
        // ancestor of every namespace that has a parent -- exactly the
        // chain walk's result for the parentless root ns.
        return match sender_ns {
            Some(ns) => pidns_is_strict_ancestor(ns, &p.namespaces.pidns),
            None => p.namespaces.pidns.parent.is_some(),
        };
    }
    p.sigactions[(sig - 1) as usize].sa_handler != SIG_DFL
}

/// Clone `pid`'s pid namespace out of `PROCESS_TABLE`: brief table lock
/// (Arc cloned, table dropped), then that process's lock alone — the
/// established exit-path pattern. No lock is held on entry or exit, so
/// this is safe to call from the delivery pre-pass after the target's
/// lock has been dropped (AGENTS.md §1).
fn sender_pidns(pid: u64) -> Option<Arc<PidNamespace>> {
    let proc = PROCESS_TABLE.lock().get(&pid).cloned();
    let proc = proc?;
    let p = proc.lock();
    Some(Arc::clone(&p.namespaces.pidns))
}

/// Queued-sender permission for a SIGKILL/SIGSTOP already queued to a
/// namespace init (spec §4 delivery rule): permitted iff the sender is
/// explicit kernel-internal (`SI_KERNEL`) or its pid namespace is a
/// strict ancestor of `target_ns`. User sends record the sender's real
/// pid (ptrace injection sites included — they used to record pid 0 and
/// fail open here; fixed by recording the tracer pid + `SI_KERNEL` for
/// genuine kernel sends). `None` (pending bit with no queued SigInfo —
/// legacy kernel paths) retains its effect. Identical semantics at
/// both delivery boundaries (`deliver_pending` and
/// `apply_pending_signals_sync`) via this one helper.
///
/// The caller must hold **no** process lock (`sender_pidns` takes
/// `PROCESS_TABLE` briefly, then the sender's lock alone; §1).
pub(crate) fn queued_init_killstop_permitted(
    sender: Option<(u64, i32)>,
    target_ns: &PidNamespace,
) -> bool {
    match sender {
        None => true,
        Some((_, code)) if code == SI_KERNEL => true,
        Some((sp, _)) => sender_pidns(sp)
            .map(|sns| pidns_is_strict_ancestor(&sns, target_ns))
            .unwrap_or(false),
    }
}

/// First queued sender `(pid, code)` for `sig` (thread queue first,
/// then process queue — the same precedence `deliver_pending` pops
/// with). Caller holds `p`'s lock (or another guarantee the queues are
/// stable).
fn peek_queued_sender_pid(t: &Thread, p: &Process, sig: i32) -> Option<(u64, i32)> {
    t.sigqueue
        .iter()
        .chain(p.sigqueue.iter())
        .find(|i| i.signo == sig)
        .map(|i| (i.pid, i.code))
}

/// Delivery-time PID-1 verdict for one pending `sig` on `t`'s process
/// (spec §4), shared by `deliver_pending` and
/// `apply_pending_signals_sync` so the two boundaries cannot diverge:
///
/// - `None` — the guard does not apply (not an init, a handler is
///   installed, or `sig` ∈ {SIGCHLD, SIGCONT}): normal handling.
/// - `Some(true)` — SIGKILL/SIGSTOP from an ancestor namespace (or a
///   kernel-internal send): delivery may act.
/// - `Some(false)` — init with SIG_DFL and no permission: delivery
///   must drop/defer, never die/stop.
///
/// Takes only brief internal locks and holds none on return; the
/// caller must hold no process lock on entry (§1). The verdict is a
/// snapshot — callers re-check init/handler under their own lock at
/// the application point and fail closed (see `deliver_pending`).
pub(crate) fn init_delivery_verdict(t: &Thread, sig: i32) -> Option<bool> {
    if !(1..=NSIG).contains(&sig) || sig == SIGCHLD || sig == SIGCONT {
        return None;
    }
    let p = t.process.lock();
    if !is_init_process(&p) || p.sigactions[(sig - 1) as usize].sa_handler != SIG_DFL {
        return None;
    }
    if sig == SIGKILL || sig == SIGSTOP {
        let sender_pid = peek_queued_sender_pid(t, &p, sig);
        let target_ns = Arc::clone(&p.namespaces.pidns);
        drop(p);
        return Some(queued_init_killstop_permitted(sender_pid, &target_ns));
    }
    Some(false)
}

impl Drop for Process {
    fn drop(&mut self) {
        diag_add!(EXIT_DESTROYED, 1);
        // The AsTlb (and with it the PCID) is released after this body,
        // by its own Drop when the last Process owner drops the Arc --
        // never here: a CLONE_VM sibling may still be running the space.
        // Detach any shared-memory segments still attached, decrementing their
        // attach count. A segment marked IPC_RMID with zero attaches frees its
        // frames here. The frames themselves are not freed by destroy_address_space
        // (they carry PageTableFlags::SHARED), so the segment owns their lifetime.
        for &shmid in &self.shm_attachments {
            crate::ipc::sysv::shm_dec_nattch(shmid);
        }
        if self.cr3.0 != 0 {
            // Build the teardown VMA snapshot fallibly. This Drop can run
            // under OOM (the exit path just freed the victim), where cloning
            // a large VMA list would panic the kernel in the allocator.
            let mut snap = crate::memory::vma::VmaList::default();
            let mut have_snap = false;
            {
                let vg = self.mm.vmas.lock();
                if snap.vmas.try_reserve(vg.vmas.len()).is_ok() {
                    for v in &vg.vmas {
                        snap.vmas.push(v.clone());
                    }
                    have_snap = true;
                } else {
                    // Retry with only Device VMAs: they are the only entries
                    // the teardown needs for device-frame classification.
                    let dev_n = vg
                        .vmas
                        .iter()
                        .filter(|v| {
                            matches!(v.kind, crate::memory::vma::VmaKind::Device { .. })
                        })
                        .count();
                    if dev_n == 0 {
                        have_snap = true;
                    } else if snap.vmas.try_reserve(dev_n).is_ok() {
                        for v in &vg.vmas {
                            if matches!(v.kind, crate::memory::vma::VmaKind::Device { .. }) {
                                snap.vmas.push(v.clone());
                            }
                        }
                        have_snap = true;
                    }
                }
            }
            let snap_opt = if have_snap { Some(&snap) } else { None };
            // This Drop can run inside a fault path that still holds the mm
            // READ lock (the last reference drops there when a fault kills
            // the process). Taking mm-WRITE for the teardown then is the
            // READ->WRITE upgrade the lock detector panics on, so defer to
            // the idle loop when this thread holds the read lock.
            if self.mm_lock.self_holds_read() {
                crate::memory::space::defer_address_space_destroy(
                    self.cr3,
                    if have_snap { Some(snap) } else { None },
                );
            } else {
                crate::memory::space::destroy_address_space_with_vmas(self.cr3, snap_opt);
            }
        }
    }
}
/// Shared handle to a thread's mutable state. The scheduler carries
/// these (not Thread clones), so every core/queue sees one object:
/// the §5 clone/write-back footgun class is gone by construction.
/// Lock rule: the Thread guard is a LEAF-ish lock — never hold it
/// while taking process.lock() (copy fields out, drop, then lock).
pub type ThreadHandle = alloc::sync::Arc<SpinLock<Thread>>;

pub struct Thread {
    pub id: u64,
    pub name: [u8; 16],
    pub process: Arc<SpinLock<Process>>, // Multiple threads can share one process
    /// A PTRACE_SINGLESTEP resume is pending: arm RFLAGS.TF on the next
    /// user-return frame (consumed by resume_with_signals).
    pub ptrace_single_step: bool,
    /// Per-thread hardware debug-register context (DR0-DR3, DR7; DR6 is
    /// cleared on restore). Saved/restored across every context switch so
    /// a watchpoint follows the THREAD, not the CPU (artifacts/frameq).
    pub dr: [u64; 5],
    /// This process's mm RW-lock Arc, mirrored from
    /// `Process.mm_lock` at construction so fault paths can take the
    /// mm-lock without locking `process` (a fault taken while a
    /// syscall holds `process.lock()` on this CPU — e.g. inside
    /// `with_current_process` — would otherwise same-CPU re-enter).
    /// Set once in `Thread::new`, never mutated on clones.
    pub mm_lock: alloc::sync::Arc<MmLock>,
    /// This process's `Mm` (VMA table) Arc, mirrored from `Process.mm` at
    /// construction like `mm_lock`, so fault paths can lock the VMA table
    /// without touching `process.lock()`. Exec swaps `Process.mm`; threads
    /// forked/cloned after exec mirror the new Arc at their construction.
    pub mm: alloc::sync::Arc<crate::memory::vma::Mm>,
    // NOTE: `context` has been removed. The authoritative CPU context lives on
    // the kernel stack at `stack_ptr` as a `CpuContext`-shaped frame built by
    // the interrupt handler. Use `context_from_stack(thread.lock().stack_ptr)` to
    // read or mutate it. A separate `context` copy-field would create two
    // contradictory representations of the same architectural state.
    pub fs_base: u64,           // For Thread Local Storage
    pub gs_base: u64,           // User GS base (arch_prctl ARCH_SET_GS)
    pub stack_ptr: u64,         // Saved RSP pointing at the in-kernel CpuContext frame
    pub stack_limit: u64,       // Lowest valid user/RSP address (guard page base - 1)
    pub kernel_stack_top: u64,  // Top of the thread's Ring 0 stack
    pub syscall_stack_top: u64, // Unused (0): syscalls run on kernel_stack_top (single-stack).
    /// Tops of kernel stacks this thread used to run on, abandoned by exec
    /// morphs: `sys_execve_path` installs a freshly built stack and never
    /// returns to the old one, and `Thread::drop` only frees the current
    /// top. Entries are freed by the owning instance's `Thread::drop` (which
    /// runs on a live stack, so the deallocs are safe) using the
    /// `alloc_kernel_stack` layout. Deferred rather than freed at the morph
    /// because the morphing thread is still executing on the old stack until
    /// `switch_to_stack_and_iretq`.
    pub abandoned_stacks: Vec<u64>,
    pub sigmask: u64,           // Signal mask
    pub pending: u64,
    pub sigqueue: VecDeque<SigInfo>,
    /// Installed seccomp filters (empty = no filtering). Linux keeps these
    /// per-thread (task_struct): a filter installed by one thread gates only
    /// that thread unless SECCOMP_FILTER_FLAG_TSYNC widens it. Storing them
    /// per-process let an image loader's sandbox kill its host application.
    pub seccomp: Vec<alloc::sync::Arc<crate::syscalls::seccomp::SeccompFilter>>,
    pub priority: u8,
    pub nice: i32,
    pub vruntime: u64,
    /// Set by a syscall when this thread wants to park itself into a wait queue.
    /// Consumed by `timer_tick_on_core()` on the next timer interrupt, which
    /// moves the thread from the CPU's `current` slot into the appropriate
    /// wait queue.  Storing this on the thread (not in a global) ensures that
    /// only the CPU currently running this thread can ever read or clear it,
    /// eliminating the SMP race where another CPU's timer interrupt could steal
    /// a blocking request that belongs to a different core.
    pub pending_block: Option<PendingBlock>,
    /// CLONE_VFORK park: this thread's sticky done-flag while it is
    /// the suspended vfork parent (`park_vfork_done`). The smp park
    /// arm probes it register-then-recheck; cleared when the park
    /// returns. CPU-local-current ownership like `pending_block`:
    /// written via the CPUS slot, never through a clone (invariant 5).
    pub vfork_wait: Option<Arc<core::sync::atomic::AtomicU32>>,
    /// Exec-purge boundary death: set by purge_threads_from_queues on
    /// a sibling that was RUNNING on another CPU at exec time.
    /// resume_with_signals turns it into PURGE_KILLED at the next
    /// user-mode boundary, so the thread finishes its current
    /// syscall (dropping locks) before dying thread-only. Not set
    /// for non-running siblings (those are marked Dead directly).
    pub purge_killed: bool,
    /// Exec-purge exited barrier: set when this purged sibling can no
    /// longer execute in (or write exit-path pointers against) the old
    /// AS — by purge itself for non-running siblings already erased
    /// everywhere and not current, else at the tail of
    /// exit_thread_internal when was_purged. sys_execve_path spins on
    /// this for all siblings before morphing/destroying (W1 barrier).
    pub purge_done: core::sync::atomic::AtomicBool,
    /// Last syscall number entered by this thread (0 = none yet).
    /// Written once per syscall entry (write-back with the entry clone);
    /// read by the NMI hang dump to show what parked threads were doing.
    /// Plain u64: only ever written through the CPU-local current slot or
    /// an owned queue value, never shared mutably.
    pub last_syscall_nr: u64,
    /// `PIPE_WAKE_SEQ` observed when this thread last successfully parked as
    /// `PendingBlock::PipeWait` (or self-resumed because a wake raced the
    /// park). The park branch compares it to the live sequence: if it advanced,
    /// a producer pushed to the pty/pipe/socket *after* this thread's
    /// empty-check but before the park, and the wake would otherwise be lost.
    /// See `timer_tick_on_core`'s `PipeWait` arm.
    pub pipe_seq_baseline: u64,
    /// `JOB_CONTROL_SEQ` observed before this thread last tested its
    /// `JobControl` park predicate (`park_until_stopped_cleared`). The park
    /// branch compares it after enqueueing on `PIPE_WAIT_QUEUE`: if it
    /// advanced, a resume ran in the predicate->park window and the thread
    /// resumes in place instead of sleeping through it.
    pub job_seq_baseline: u64,
    /// Packed scheduler state word (Ferrite `sched_state` shape):
    /// `(State, on_cpu)` in one AtomicU32 -- the single CAS truth for
    /// sleep/runnable/running/dead transitions. Access only via the
    /// real Thread object (ThreadHandle data_ptr / t.lock()), never
    /// through a value clone: current_thread() snapshots would carry
    /// a stale copy. See sched_rq.rs state helpers.
    pub sched_state: core::sync::atomic::AtomicU32,
    pub clear_child_tid: Option<u64>,
    /// Robust futex list head (set_robust_list) for exit_robust_list walk.
    pub robust_list_head: u64,
    /// Self-reference held while linked in a run-queue tree: the
    /// intrusive RB tree stores raw node pointers, so the tree
    /// itself must own a strong ref (Linux get_task_struct at
    /// enqueue). Set by sched_rq::enqueue, cleared at pick/erase.
    /// Without it, kthread_spawn's local handle was the ONLY ref and
    /// dropped at spawn return, freeing the Thread (and stacks)
    /// under the live tree link.
    pub rq_self: Option<ThreadHandle>,
    /// True only on the owning instance (created by Thread::new inside
    /// Arc<SpinLock<Thread>>): Drop frees both stacks. Value clones
    /// (Clone impl) carry false and never free.
    pub stacks_owned: bool,
    /// Saved FPU/SSE state. Only restored when this thread is iretq'd back in,
    /// only saved when the thread is parked/switched out. `Arc` so all clones
    /// of a Thread share one buffer (Box would deep-copy on clone).
    pub fpu: alloc::sync::Arc<FpuBuf>,
    /// FPU state captured when a signal handler was delivered (pre-handler
    /// state); restored by rt_sigreturn. Per-thread, so no locking needed.
    /// ponytail: replaces the old global/per-CPU scratch (SMP-racy + deadlocked).
    pub uc_fpu: alloc::sync::Arc<FpuBuf>,
    /// Alternate signal stack (sigaltstack). ss_sp is the stack base, ss_size
    /// its length, ss_flags SS_DISABLE means no alternate stack. Zero-initialised
    /// means the thread uses its normal stack for signal handlers.
    pub alt_stack: crate::arch::x86_64::abi::StackT,
    /// User GPRs captured at the most recent syscall entry, in CpuContext
    /// slot order [rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15].
    /// Used by deliver_self_signal_sync to build a sigframe whose captured
    /// context is the interrupted user state — without it, callee-saved
    /// registers (rbp above all) were zeroed across handler return.
    pub syscall_user_regs: [u64; 15],
    /// User RSP captured at the same syscall entry as `syscall_user_regs`
    /// (the syscall ABI passes it nowhere in registers; CpuState.user_stack
    /// is per-CPU and overwritten by other threads, so per-thread storage is
    /// the only preemption-safe source).
    pub syscall_user_rsp: u64,
    /// PTRACE_GET_SYSCALL_INFO snapshot for this thread: op
    /// (0 none, 1 entry, 2 exit), syscall number, entry args, exit
    /// return value, user RIP/RSP at the stop. Written by the syscall
    /// handler entry/exit ptrace stops (syscalls/mod.rs).
    /// Intrusive RB-tree links for the per-CPU run queues (sched_rb).
    /// Only touched under the owning queue's lock; `in_tree` guards
    /// double-linking. Embedded here so enqueue never allocates.
    pub rb: crate::sched_rb::RbLinks,
    pub syscall_info_op: u8,
    pub syscall_info_nr: u64,
    pub syscall_info_args: [u64; 6],
    pub syscall_info_ret: i64,
    pub syscall_info_rip: u64,
    pub syscall_info_sp: u64,
    /// TSC timestamp of last dispatch-in (resume funnel) + vruntime then:
    /// Ferrite-style minimum-run gate (wakeup preemption only after the
    /// running thread had its minimum slice; see smp.rs CFS gate).
    pub last_sched_in_tsc: u64,
    pub vruntime_at_sched_in: u64,
    /// Kernel CPU index this thread last dispatched-in on (Ferrite
    /// `last_cpu` shape), for cache-warm wake placement in
    /// `sched::pick_wake_cpu`. `u32::MAX` = never dispatched / unknown.
    /// Atomic (not plain u64) so the single dispatch funnel
    /// (`smp::install_current_atomic`) and lock-free readers in
    /// `sched.rs` can touch it via `data_ptr` — the sched_state
    /// pattern — without taking Thread.lock() at install sites
    /// where other locks are already held; a plain field would
    /// also be lost on Thread value clones (AGENTS §5).
    pub last_cpu: core::sync::atomic::AtomicU32,
    /// TEMP-DIAG (T5 dispatch-ownership witness): kernel CPU index
    /// currently executing this thread, 0xFF = not running. CAS at
    /// `smp::install_current_atomic` / cleared at take/park. A CAS
    /// failure names a double dispatch (two CPUs, one stack). Delete
    /// with the framezero diag set after the FF audit.
    pub running_cpu: core::sync::atomic::AtomicU8,
    /// EEVDF virtual deadline (vruntime units): granted slice end,
    /// (re)computed at enqueue when expired. RB key is (deadline,
    /// vruntime, tid) — earliest-deadline-first dispatch.
    pub sched_deadline: u64,
    /// TSC of last vruntime accounting (delta-based sched_account).
    pub last_account_tsc: u64,
}

impl Clone for Thread {
    /// Value clone for construction-time copies only (spawn paths wrap
    /// in a handle immediately). RB links always reset: a clone must
    /// never alias the original's tree position.
    fn clone(&self) -> Thread {
        Thread {
            id: self.id,
            name: self.name,
            process: self.process.clone(),
            ptrace_single_step: false, // fresh thread: never inherit a pending step
            dr: [0; 5], // clone: debug registers are per-thread, never inherited
            mm_lock: self.mm_lock.clone(),
            mm: self.mm.clone(),
            fs_base: self.fs_base,
            gs_base: self.gs_base,
            stack_ptr: self.stack_ptr,
            stack_limit: self.stack_limit,
            kernel_stack_top: self.kernel_stack_top,
            syscall_stack_top: self.syscall_stack_top,
            // Abandoned stacks are owned by the owning instance only
            // (Drop early-returns for clones, and a clone must never
            // free a stack the owner still accounts for).
            abandoned_stacks: Vec::new(),
            sigmask: self.sigmask,
            pending: self.pending,
            sigqueue: self.sigqueue.clone(),
            seccomp: self.seccomp.clone(),
            priority: self.priority,
            nice: self.nice,
            vruntime: self.vruntime,
            pending_block: self.pending_block,
            vfork_wait: self.vfork_wait.clone(),
            purge_killed: self.purge_killed,
            purge_done: core::sync::atomic::AtomicBool::new(
                self.purge_done.load(core::sync::atomic::Ordering::Relaxed),
            ),
            last_syscall_nr: self.last_syscall_nr,
            pipe_seq_baseline: self.pipe_seq_baseline,
            job_seq_baseline: self.job_seq_baseline,
            // Fresh thread: NEVER copy the parent's sched_state. The
            // parent is Running+ON at clone time; copying it makes
            // the child's initial enqueue (wake-style, preempt=false)
            // hit the Running->WAKE_PENDING arm and never link into
            // any run tree -- the child then never dispatches (the
            // silent fork-child hang). New threads start ST_NEW.
            sched_state: core::sync::atomic::AtomicU32::new(
                crate::sched_rq::pack_state(crate::sched_rq::ST_NEW, crate::sched_rq::OC_OFF),
            ),
            clear_child_tid: self.clear_child_tid,
            robust_list_head: self.robust_list_head,
            rq_self: None,
            stacks_owned: false,
            // Deep copy (NOT Arc-share): parent/child sharing one
            // FpuBuf lets concurrent XSAVE/XRSTOR cross-contaminate
            // XMM state -- vectorized copies then move garbage
            // pointers in user land (the FF tid-corruption class).
            // Linux fork semantics: child inherits a snapshot.
            fpu: {
                let b = FpuBuf::init();
                // SAFETY: both buffers are this thread's own 1024B
                // [u8;1024] FpuBuf allocations (init/Arc<FpuBuf>).
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        core::ptr::addr_of!(self.fpu.data) as *const u8,
                        core::ptr::addr_of!(b.data) as *mut u8,
                        1024,
                    );
                }
                b
            },
            uc_fpu: {
                let b = FpuBuf::init();
                // SAFETY: as above.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        core::ptr::addr_of!(self.uc_fpu.data) as *const u8,
                        core::ptr::addr_of!(b.data) as *mut u8,
                        1024,
                    );
                }
                b
            },
            alt_stack: self.alt_stack,
            syscall_user_regs: self.syscall_user_regs,
            syscall_user_rsp: self.syscall_user_rsp,
            rb: crate::sched_rb::RbLinks::new(),
            syscall_info_op: self.syscall_info_op,
            syscall_info_nr: self.syscall_info_nr,
            syscall_info_args: self.syscall_info_args,
            syscall_info_ret: self.syscall_info_ret,
            syscall_info_rip: self.syscall_info_rip,
            syscall_info_sp: self.syscall_info_sp,
            last_sched_in_tsc: self.last_sched_in_tsc,
            vruntime_at_sched_in: self.vruntime_at_sched_in,
            last_cpu: core::sync::atomic::AtomicU32::new(
                self.last_cpu.load(core::sync::atomic::Ordering::Relaxed),
            ),
            // Clones are value snapshots (current_thread()): the
            // ownership witness belongs to the owning instance only.
            running_cpu: core::sync::atomic::AtomicU8::new(0xFF),
            sched_deadline: self.sched_deadline,
            last_account_tsc: self.last_account_tsc,
        }
    }
}

impl Thread {
    pub fn new(
        id: u64,
        process: Arc<SpinLock<Process>>,
        stack_ptr: u64,
        kernel_stack_top: u64,
        syscall_stack_top: u64,
        priority: u8,
        stack_limit: u64,
    ) -> Self {
        let (nice, mm_lock, mm) = {
            let p = process.lock();
            (p.nice, p.mm_lock.clone(), p.mm.clone())
        };
        diag_add!(THREADS_ALLOC, 1);
        #[cfg(feature = "diag")]
        record_stack_owner(kernel_stack_top, id);
        // INVARIANT: stack_ptr must point inside this thread's kernel stack,
        // at kernel_stack_top - THREAD_FRAME_SIZE (the CpuContext base).
        // A wrong value here corrupts user registers on iretq (e.g. rsp=0x58).
        if stack_ptr != 0 {
            assert!(
                stack_ptr == kernel_stack_top - THREAD_FRAME_SIZE as u64,
                "Thread::new BAD STACK: tid={} stack_ptr={:#x} kernel_stack_top={:#x}",
                id, stack_ptr, kernel_stack_top
            );
        }
        Self {
            id,
            name: [0; 16],
            process,
            ptrace_single_step: false,
            dr: [0; 5],
            mm_lock,
            mm,
            fs_base: 0,
            gs_base: 0,
            stack_ptr,
            stack_limit,
            kernel_stack_top,
            syscall_stack_top,
            abandoned_stacks: Vec::new(),
            sigmask: 0,
            pending: 0,
            sigqueue: VecDeque::new(),
            seccomp: Vec::new(),
            priority,
            nice,
            vruntime: 0,
            pending_block: None,
            vfork_wait: None,
            purge_killed: false,
            purge_done: core::sync::atomic::AtomicBool::new(false),
            last_syscall_nr: 0,
            pipe_seq_baseline: 0,
            job_seq_baseline: 0,
            sched_state: core::sync::atomic::AtomicU32::new(crate::sched_rq::pack_state(
                crate::sched_rq::ST_NEW,
                crate::sched_rq::OC_OFF,
            )),
            clear_child_tid: None,
            robust_list_head: 0,
            rq_self: None,
            stacks_owned: true,
            fpu: FpuBuf::init(),
            uc_fpu: FpuBuf::init(),
            alt_stack: crate::arch::x86_64::abi::StackT {
                ss_sp: 0,
                ss_flags: SS_DISABLE,
                ss_size: 0,
            },
            syscall_user_regs: [0; 15],
            syscall_user_rsp: 0,
            rb: crate::sched_rb::RbLinks::new(),
            syscall_info_op: 0,
            syscall_info_nr: 0,
            syscall_info_args: [0; 6],
            syscall_info_ret: 0,
            syscall_info_rip: 0,
            syscall_info_sp: 0,
            last_sched_in_tsc: 0,
            vruntime_at_sched_in: 0,
            last_cpu: core::sync::atomic::AtomicU32::new(u32::MAX),
            running_cpu: core::sync::atomic::AtomicU8::new(0xFF),
            sched_deadline: 0,
            last_account_tsc: 0,
        }
    }

    /// Raw address of this thread's FPU buffer, shared by all clones and only
    /// valid while the owning Thread (or any of its clones) is alive.
    pub fn fpu_buf_addr(&self) -> u64 {
        (&self.fpu.data[0]) as *const u8 as u64
    }

    /// Save the live CPU FPU state (which, since the kernel is integer-only,
    /// is this thread's own user FPU state) into this thread's buffer.
    pub fn fpu_save(&self) {
        fpu_save_to(self.fpu_buf_addr());
    }

    /// Restore this thread's last saved FPU state from its buffer.
    pub fn fpu_restore(&self) {
        fpu_restore_from(self.fpu_buf_addr());
    }
}

use crate::sync::spinlock::SpinLock;

/// Wake/park serialization lock (AGENTS §1 outermost). Payload-less
/// since P3: the runqueue lives in crate::sched::RQS; this lock only
/// serializes seq-bump/drain windows in tasks::wait and net socket wakes.
pub static SCHEDULER: SpinLock<()> = SpinLock::named("SCHEDULER", ());

/// Wrap a fresh Thread value in its shared handle.
pub fn thread_handle(t: Thread) -> ThreadHandle {
    alloc::sync::Arc::new(SpinLock::new(t))
}

/// Clone `h`'s process Arc under a short-lived guard. Use instead of
/// `h.lock().process.lock()` chains, which hold the Thread guard
/// across process.lock() (lock-order inversion vs paths that take
/// process first) and drop a temporary early.
pub fn thread_process(h: &ThreadHandle) -> alloc::sync::Arc<SpinLock<Process>> {
    h.lock().process.clone()
}

/// Returns the current thread for the CPU running this code (Arc bump).
#[track_caller]
pub fn current_thread() -> Option<ThreadHandle> {
    let cpu_id = crate::smp::current_cpu_id();
    // Lock-free fast path (Ferrite current() shape, stage 1: atomic
    // load via CPU_STATES index; GS-relative asm deferred). The
    // IRQ-masked load+clone window excludes same-CPU switch/drop
    // interleaving (only this CPU writes its own slot, and
    // install_current_atomic stores the ptr before dropping the old
    // Arc), so a non-null loaded ptr is always live. Null
    // (transition/early boot) falls back to the locked slot below.
    let irq_flags = Current::irq_save();
    // Stage 1 load via the CPU_STATES index. (GS-relative asm load
    // was tried and reverted: active GS base is 0 during early boot
    // before the first entry swapgs, so gs:[off] faults at bringup;
    // Ferrite's discipline assumes percpu GS from the first call.
    // Revisit only with bringup-time GS_BASE programming.)
    let raw = crate::smp::with_cpu_state_ref(|st| {
        st.current_data.load(core::sync::atomic::Ordering::Acquire)
    });
    let out = if raw.is_null() {
        None
    } else {
        // SAFETY: see above. from_raw+clone+forget nets exactly one
        // strong ref for the returned handle.
        let a = unsafe { alloc::sync::Arc::from_raw(raw) };
        let o = a.clone();
        core::mem::forget(a);
        Some(o)
    };
    Current::irq_restore(irq_flags);
    if let Some(o) = out {
        return Some(o);
    }
    // Slow path: try_lock only. The atomic is null exactly during the
    // tick take->install window where this CPU's CPUS slot is held by
    // the tick handler itself -- a blocking lock here reenters and
    // panics (observed SAME-CPU REENTRY on CPUS[2]). None is the
    // honest answer there; fault capture falls back to the stash.
    let cpu_slot = &CPUS[cpu_id as usize];
    match cpu_slot.try_lock() {
        Some(slot) => slot.as_ref().and_then(|c| c.current.clone()),
        None => None,
    }
}

/// Panic-path only: release this CPU's current Process SpinLock and the
/// nested VMA-table lock if this CPU holds them, so peers waiting in
/// get_current_process()/get_current_pid() do not wedge against a halted
/// holder (same rationale as FRAME_ALLOCATOR::force_unlock, AGENTS §16.16:
/// a panic does not unwind, so no guard is ever dropped).
///
/// # Safety
/// Only for the panic handler, after interrupts are disabled on this CPU.
pub unsafe fn force_unlock_current_process() {
    let raw = crate::smp::with_cpu_state_ref(|st| {
        st.current_data.load(core::sync::atomic::Ordering::Acquire)
    });
    if raw.is_null() {
        return;
    }
    // SAFETY: panic path on this CPU; the slot keeps the Thread alive until
    // replaced; the reconstructed Arc is forgotten without dropping.
    let a = unsafe { alloc::sync::Arc::from_raw(raw) };
    // SAFETY: panic path; data_ptr is the lock-free address of the Thread
    // behind the SpinLock, kept alive by `a` for the duration.
    let th = unsafe { &*a.data_ptr() };
    let proc_ptr = alloc::sync::Arc::as_ptr(&th.process);
    // SAFETY: proc_ptr is a live SpinLock owned by the Thread in `a`.
    if unsafe { (*proc_ptr).is_locked_by_current_cpu() } {
        // SAFETY: held by this CPU; the kernel is halting anyway.
        unsafe { (*proc_ptr).force_unlock() };
        if th.mm.vmas.is_locked_by_current_cpu() {
            // SAFETY: as above, for the VMA table lock nested inside it.
            unsafe { th.mm.vmas.force_unlock() };
        }
    }
    core::mem::forget(a);
}

// ── Diag: last futex park per tid ─────────────────────────────────────
// Names the lock behind a futex wait even when the pending block was later
// replaced by Sleep timeout slices (the SMP=1 hang shape).
static FUTEX_D_TID: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(u64::MAX) }; 64];
static FUTEX_D_ADDR: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 64];
static FUTEX_D_EXP: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 64];

pub fn record_futex_park(tid: u64, uaddr: u64, expected: u32) {
    use core::sync::atomic::Ordering::Relaxed;
    let slot = (tid as usize) & 63;
    FUTEX_D_ADDR[slot].store(uaddr, Relaxed);
    FUTEX_D_EXP[slot].store(expected as u64, Relaxed);
    FUTEX_D_TID[slot].store(tid, Relaxed);
}

pub fn futex_park_of(tid: u64) -> Option<(u64, u32)> {
    use core::sync::atomic::Ordering::Relaxed;
    let slot = (tid as usize) & 63;
    if FUTEX_D_TID[slot].load(Relaxed) == tid {
        Some((
            FUTEX_D_ADDR[slot].load(Relaxed),
            FUTEX_D_EXP[slot].load(Relaxed) as u32,
        ))
    } else {
        None
    }
}

/// Returns the current process for the CPU running this code.
#[track_caller]
pub fn current_process() -> Option<Arc<SpinLock<Process>>> {
    current_thread().map(|t| t.lock().process.clone())
}

/// Returns the PID of the current thread.
#[track_caller]
pub fn get_current_pid() -> u64 {
    current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().pid)
        .unwrap_or(0)
}

/// Sets the current thread for the CPU running this code.
#[track_caller]
pub fn set_current_thread(t: Option<ThreadHandle>) {
    let cpu_id = crate::smp::current_cpu_id();
    let mut slot = CPUS[cpu_id as usize].lock();
    crate::smp::install_current_atomic(slot.as_mut().unwrap(), t);
}

/// Per-CPU fault-path process stash. resume_with_signals() touches user
/// memory (signal frames) while CPUS[me] is held, so a demand fault there
/// cannot use current_thread() (same-CPU re-entry panic). The dispatcher
/// stashes the switching thread's process around resume; the PF handler's
/// demand lookups prefer it via fault_process(). Set/clear regions run with
/// IF=0, so no async tick can observe a stale entry; cleared on every return
/// from resume (and in exit_current_thread after the clear_child_tid write).
/// Established: smp.rs run_thread_on_core / timer_tick_on_core.
pub static FAULT_PROC: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];

/// Per-CPU fault-path stash of the switching thread's mm-lock Arc and
/// tid, alongside FAULT_PROC. Same lifetime/discipline: the Thread is
/// owned by the dispatcher across resume, and Thread clones share the
/// Arc, so the raw pointer stays valid. Lets fault-path mm-lock
/// acquisition avoid both `process.lock()` (may be held by an outer
/// syscall frame on this CPU) and `CPUS[me].lock()` via
/// `current_thread()` (held across resume_with_signals).
pub static FAULT_MM: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
/// Per-CPU fault-path stash of the switching thread's `Mm` Arc, alongside
/// FAULT_MM (same lifetime discipline). Lets demand-fault VMA lookups take
/// `Mm.vmas` directly under the mm-read lock they already hold, with no
/// `process.lock()` involvement at all.
pub static FAULT_MMAR: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
pub static FAULT_TID: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];

/// Ownership slot for the two Arcs stashed by [`fault_stash_set_process`].
/// The raw pointers in FAULT_MM/FAULT_MMAR must stay valid for the whole
/// stashed region, but the region can outlive any caller-owned clone (a
/// worker parks and re-pins), so the stash owns its own clones -- and
/// [`fault_stash_clear`] drops them, instead of `mem::forget` leaking one
/// MmLock + Mm per set forever (a pinned address space / OOM class).
struct FaultOwnedSlot(
    core::cell::UnsafeCell<Option<(alloc::sync::Arc<MmLock>, alloc::sync::Arc<crate::memory::vma::Mm>)>>,
);
// SAFETY: per-CPU slot. Only the CPU owning index `me` ever touches it, and
// only from ordinary thread context in set/clear (never from the fault path,
// which reads the raw pointer atomics instead). Same-CPU execution is
// serialized by construction, so no data race exists; the only cross-CPU
// access would be a bug, and the fields are plain owned Arcs.
unsafe impl Sync for FaultOwnedSlot {}

static FAULT_OWNED: [FaultOwnedSlot; crate::smp::MAX_CPUS] =
    [const { FaultOwnedSlot(core::cell::UnsafeCell::new(None)) }; crate::smp::MAX_CPUS];

/// TEMP-DIAG (GOAL s3): stash lifecycle counters + last caller lines, so a
/// FAULT-NOLOCK dump can say whether the stash was never set (fault outside
/// any stash region) or set-but-cleared (missing/late clear). Delete with
/// the rest of the GOAL s3 traces.
pub static FAULT_STASH_SETS: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
pub static FAULT_STASH_CLRS: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static FAULT_STASH_SET_LINE: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static FAULT_STASH_CLR_LINE: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];

/// Stash `t`'s process/mm-lock/tid for the fault path on this CPU. The
/// Arcs stay alive in the dispatcher's owned thread across resume, so
/// the raw pointers are valid. Covers the take->install window in the
/// tick where the lock-free current atomic is null (installed thread
/// not yet published) and a resume fault must still resolve its mm.
#[track_caller]
pub fn fault_stash_set(t: &ThreadHandle) {
    let me = crate::smp::current_cpu_id() as usize;
    FAULT_STASH_SETS[me].fetch_add(1, Ordering::Relaxed);
    FAULT_STASH_SET_LINE[me].store(core::panic::Location::caller().line() as u64, Ordering::Relaxed);
    let g = t.lock();
    FAULT_PROC[me].store(Arc::as_ptr(&g.process) as u64, Ordering::Relaxed);
    FAULT_MM[me].store(Arc::as_ptr(&g.mm_lock) as u64, Ordering::Relaxed);
    FAULT_MMAR[me].store(Arc::as_ptr(&g.mm) as u64, Ordering::Relaxed);
    FAULT_TID[me].store(g.id, Ordering::Relaxed);
}

/// Stash an explicit process for the fault path (kernel workers whose
/// current thread is the dummy kernel process, not the ring owner).
/// Same lifetime discipline: the caller must keep the Arc alive across
/// the stashed region (workers hold `Arc<RingContext>` → owner).
#[track_caller]
pub fn fault_stash_set_process(p: &Arc<SpinLock<Process>>) {
    let me = crate::smp::current_cpu_id() as usize;
    FAULT_STASH_SETS[me].fetch_add(1, Ordering::Relaxed);
    FAULT_STASH_SET_LINE[me].store(core::panic::Location::caller().line() as u64, Ordering::Relaxed);
    FAULT_PROC[me].store(Arc::as_ptr(p) as u64, Ordering::Relaxed);
    let (mm, mmstruct) = {
        let p = p.lock();
        (p.mm_lock.clone(), p.mm.clone())
    };
    // Keep the clones alive in this CPU's owned slot (dropped by
    // fault_stash_clear) and publish their addresses. The slot can already
    // hold a pair: consecutive sets without a clear are legal (io_uring
    // re-pins after each park). Publish the NEW pointers first, then drop
    // the old pair -- a stale pointer must never be droppable while it is
    // still visible in FAULT_MM/FAULT_MMAR.
    // SAFETY: FAULT_OWNED[me] is touched only by this CPU (see FaultOwnedSlot).
    let prev = unsafe {
        core::ptr::replace(FAULT_OWNED[me].0.get(), Some((mm, mmstruct)))
    };
    // SAFETY: read back the just-stored pair; it lives until the next set or
    // fault_stash_clear, both on this CPU.
    let (mm_ptr, mmar_ptr) = unsafe {
        (*FAULT_OWNED[me].0.get()).as_ref().map(|(m, a)| {
            (Arc::as_ptr(m) as u64, Arc::as_ptr(a) as u64)
        }).unwrap()
    };
    FAULT_MM[me].store(mm_ptr, Ordering::Relaxed);
    FAULT_MMAR[me].store(mmar_ptr, Ordering::Relaxed);
    FAULT_TID[me].store(0, Ordering::Relaxed);
    drop(prev);
}

/// Clear this CPU's fault stash (see above for discipline).
#[track_caller]
pub fn fault_stash_clear() {
    let me = crate::smp::current_cpu_id() as usize;
    FAULT_STASH_CLRS[me].fetch_add(1, Ordering::Relaxed);
    FAULT_STASH_CLR_LINE[me].store(core::panic::Location::caller().line() as u64, Ordering::Relaxed);
    FAULT_PROC[me].store(0, Ordering::Relaxed);
    FAULT_MM[me].store(0, Ordering::Relaxed);
    FAULT_MMAR[me].store(0, Ordering::Relaxed);
    FAULT_TID[me].store(0, Ordering::Relaxed);
    // Release the owned clones published above (clearing the pointers first
    // means nothing can observe them afterwards). Usually refcount-only
    // drops: the owner Process still holds its own MmLock/Mm.
    // SAFETY: FAULT_OWNED[me] is touched only by this CPU (see FaultOwnedSlot).
    let owned = unsafe { core::ptr::replace(FAULT_OWNED[me].0.get(), None) };
    drop(owned);
}

/// Mm-lock Arc for fault-path acquisition, without touching
/// `process.lock()` or `CPUS[me].lock()`: lock-free current_thread
/// (stage-1 fast path) + immutable mm_lock field read via data_ptr
/// (set once in Thread::new; no Thread-lock reentry in fault
/// context). Stash fallback only when there is no current thread
/// (io_uring owner override regions set it explicitly).
pub fn fault_mm_lock() -> Option<Arc<MmLock>> {
    if let Some(t) = current_thread() {
        // SAFETY: mm_lock field is set once at Thread::new and never
        // mutated; clone via data_ptr avoids the Thread lock (held
        // across resume_with_signals in fault context).
        return Some(unsafe { (*t.data_ptr()).mm_lock.clone() });
    }
    let me = crate::smp::current_cpu_id() as usize;
    let raw = FAULT_MM[me].load(Ordering::Relaxed);
    if raw != 0 {
        // SAFETY: reconstructed without disturbing the strong count
        // (clone + forget nets zero); the Arc is alive in the dispatcher.
        unsafe {
            let a = Arc::from_raw(raw as *const MmLock);
            let out = a.clone();
            core::mem::forget(a);
            Some(out)
        }
    } else {
        None
    }
}

/// `Mm` Arc for fault-path VMA lookups, without touching
/// `process.lock()`: lock-free current + immutable mm mirror read
/// via data_ptr. The mirror is refreshed by exec on the same
/// thread (sys_execve tail) before user entry, so post-exec faults
/// see the new image's table; stash fallback for owner-override
/// (io_uring) regions and no-current contexts.
pub fn fault_mm_arc() -> Option<alloc::sync::Arc<crate::memory::vma::Mm>> {
    if let Some(t) = current_thread() {
        // SAFETY: mm field read via data_ptr (see fault_mm_lock);
        // exec updates the mirror on this same thread before entry.
        return Some(unsafe { (*t.data_ptr()).mm.clone() });
    }
    let me = crate::smp::current_cpu_id() as usize;
    let raw = FAULT_MMAR[me].load(Ordering::Relaxed);
    if raw != 0 {
        // SAFETY: reconstructed without disturbing the strong count
        // (clone + forget nets zero); the Arc is alive in the dispatcher.
        unsafe {
            let a = Arc::from_raw(raw as *const crate::memory::vma::Mm);
            let out = a.clone();
            core::mem::forget(a);
            Some(out)
        }
    } else {
        None
    }
}

/// Current tid for mm-lock owner checks, without `current_thread()`'s
/// blocking CPUS lock: stash first (io_uring owner regions write 0,
/// dispatch stashes are gone), else lock-free current's immutable id.
pub fn fault_tid() -> u64 {
    let me = crate::smp::current_cpu_id() as usize;
    let stashed = FAULT_TID[me].load(Ordering::Relaxed);
    if stashed != 0 {
        return stashed;
    }
    // SAFETY: id is set once at Thread::new and immutable.
    current_thread().map(|t| unsafe { (*t.data_ptr()).id }).unwrap_or(0)
}

/// Capture the faulting process ONCE for a whole fault handling
/// (Ferrite `Mm::fault(&self)` shape): lock-free current_thread is
/// authoritative even under CPUS-hold (resume windows publish the
/// atomic before the slot swap), so no dispatch stash is needed;
/// the io_uring owner stash remains as fallback when there is no
/// current thread. Callers must thread the returned Arc through
/// every helper instead of re-calling fault_process(): the capture
/// can be invalidated by a dispatch if this handler is preempted
/// mid-way (mm-read waits enable IRQs), which made later lookups
/// run against the wrong address space.
pub fn fault_capture_proc() -> Option<Arc<SpinLock<Process>>> {
    if let Some(t) = current_thread() {
        // SAFETY: process field set once at Thread::new, never mutated
        // (exec morphs in place on the same Process Arc).
        return Some(unsafe { (*t.data_ptr()).process.clone() });
    }
    fault_process()
}

/// Process for fault-path demand paging: stashed (lock-free) if inside a
/// resume dispatch, else the installed current thread. If CPUS[me] is held
/// (demand fault under dispatch without a stash — a bug), dumps forensics
/// and returns None instead of re-entry-panicking and masking the fault.
#[track_caller]
pub fn fault_process() -> Option<Arc<SpinLock<Process>>> {
    let me = crate::smp::current_cpu_id() as usize;
    let raw = FAULT_PROC[me].load(Ordering::Relaxed);
    if raw != 0 {
        // SAFETY: reconstructed without disturbing the strong count
        // (clone + forget nets zero); the Arc is alive in the dispatcher.
        unsafe {
            let a = Arc::from_raw(raw as *const SpinLock<Process>);
            let out = a.clone();
            core::mem::forget(a);
            Some(out)
        }
    } else if let Some(t) = current_thread() {
        // Lock-free installed-current fallback. `current_data` is
        // published by the owning CPU independently of the CPUS lock,
        // so a *remote* waker that momentarily holds this CPU's slot
        // (wake_midpark_cpus) does not make the current process
        // unknown. Dumping FAULT-NOLOCK in that window was a false
        // positive: FF printed 113 of them while the faulting PTE was
        // present by dump time. Read the process field via data_ptr:
        // the Thread lock may be held by an interrupted frame on this
        // CPU (same reason fault_capture_proc does it).
        // SAFETY: process field set once at Thread::new, never mutated
        // (exec morphs in place on the same Process Arc).
        Some(unsafe { (*t.data_ptr()).process.clone() })
    } else if let Some(slot) = CPUS[me].try_lock() {
        // current_thread() was None but the slot is free: idle (or a
        // transient empty window). Nothing to resolve, and no forensics:
        // this is not a demand fault under a held CPUS lock.
        slot.as_ref()
            .and_then(|c| c.current.as_ref())
            .map(|t| t.lock().process.clone())
    } else {
                // Demand fault under CPUS-hold with no stash: dump forensics
                // (stack words resolve the caller via nm) and fail gracefully
                // instead of re-entry-panicking and masking the fault.
                #[cfg(feature = "diag")]
                {
                let rsp: u64 = crate::arch::x86_64::cpu::read_rsp();
                // TEMP-DIAG (GOAL s3): name the fault and the stash history.
                let (fcr2, frip, ferr, frsp) = crate::interrupts::pf_recent(me);
                let (htid, hline, hrip, byme) = (
                    crate::smp::CPUS[me].holder_tid(),
                    crate::smp::CPUS[me].holder_line(),
                    crate::smp::CPUS[me].holder_rip(),
                    crate::smp::CPUS[me].is_locked_by_current_cpu(),
                );
                let cur = crate::smp::with_cpu_state_ref(|st| {
                    st.current_data.load(Ordering::Acquire)
                }) as usize;
                // GS-vs-indexed CpuState identity (a mismatch means
                // install/take and with_cpu_state disagree about which
                // cell is this CPU's) and the two PTE probes that decide
                // "demand failing" vs "stale TLB" for the repeating fault.
                let gs_state = crate::smp::with_cpu_state_ref(|st| st as *const _ as usize);
                let idx_state = crate::smp::cpu_state_addr(me);
                let idx_cur = crate::smp::cpu_state_current_data(me);
                let caller = core::panic::Location::caller().line();
                let cr3 = Current::root();
                let (pte_cr2, pte_rip) = (
                    crate::memory::space::probe_leaf_pte(cr3, fcr2),
                    crate::memory::space::probe_leaf_pte(cr3, frip),
                );
                crate::dprintln!(
                    "FAULT-NOLOCK cpu={} caller@L{} rsp={:#x} cr2={:#x} rip={:#x} err={:#x} frsp={:#x} cur={:#x} idx_cur={:#x} gs_state={:#x} idx_state={:#x} byme={} holder_tid={} holder@L{} rip={:#x} cr3={:#x} pte(cr2)={:x?} pte(rip)={:x?} sets={} clrs={} set@L{} clr@L{} stash=[p={:#x} mm={:#x} mmar={:#x} tid={:#x}]",
                    me,
                    caller,
                    rsp,
                    fcr2,
                    frip,
                    ferr,
                    frsp,
                    cur,
                    idx_cur,
                    gs_state,
                    idx_state,
                    byme as u8,
                    htid,
                    hline,
                    hrip,
                    cr3.0,
                    pte_cr2,
                    pte_rip,
                    FAULT_STASH_SETS[me].load(Ordering::Relaxed),
                    FAULT_STASH_CLRS[me].load(Ordering::Relaxed),
                    FAULT_STASH_SET_LINE[me].load(Ordering::Relaxed),
                    FAULT_STASH_CLR_LINE[me].load(Ordering::Relaxed),
                    FAULT_PROC[me].load(Ordering::Relaxed),
                    FAULT_MM[me].load(Ordering::Relaxed),
                    FAULT_MMAR[me].load(Ordering::Relaxed),
                    FAULT_TID[me].load(Ordering::Relaxed),
                );
                for i in 0..16u64 {
                    let w = unsafe { ((rsp + i * 8) as *const u64).read_volatile() };
                    crate::dprintln!("  stk[{:#x}] = {:#x}", i * 8, w);
                }
                }
                None
    }
}
pub fn register_exec_thread(cr3: PhysAddr, uid: u32, gid: u32, exe_path: &str) {
    let leader_id = next_tid();
    let mut p = Process::new(leader_id, 0, cr3, 10);
    p.uid = uid;
    p.euid = uid;
    p.suid = uid;
    p.gid = gid;
    p.egid = gid;
    p.sgid = gid;
    p.caps = if uid == 0 { crate::fs::perm::CAP_ALL } else { 0 };
    p.cap_effective = if uid == 0 { crate::fs::perm::CAP_ALL } else { 0 };
    p.cap_permitted = if uid == 0 { crate::fs::perm::CAP_ALL } else { 0 };
    p.cap_inheritable = if uid == 0 { crate::fs::perm::CAP_ALL } else { 0 };
    p.cap_bounding = crate::fs::perm::CAP_ALL;
    p.cap_ambient = 0;
    p.exe_path = alloc::string::String::from(exe_path);
    p.namespaces = crate::fs::ns::NamespaceSet::new_root();
    p.namespaces.pidns.register(p.pid);
    // The boot process's first thread registers alongside the process (root
    // namespace: both are identity no-ops, but every creation path registers).
    let boot_pidns = Arc::clone(&p.namespaces.pidns);
    let boot_pid = p.pid;
    let process = Arc::new(SpinLock::new(p));
    PROCESS_TABLE
        .lock()
        .insert(process.lock().pid, process.clone());

    // The pre-exec thread handle is NOT re-enqueued: exec replaces it
    // wholesale (new Process + Thread installed below), so the old
    // object must never be dispatched again. The previous code
    // enqueued it "to resume after exec", which later resumed a stale
    // mid-execve kernel frame in the destroyed address space
    // (double teardown/release of the old AS) -- a corruption source
    // correlated with fork+exec bursts. When the exec'd program
    // exits, exit_current_thread picks the next runnable thread or
    // the CPU idles; there is no return to the execve caller (Linux
    // exec keeps one task, and that task is the new Thread below).

    let stack_top = alloc_kernel_stack();
    let syscall_stack_top = 0u64; // single-stack model (see build_child_kernel_stack)
    #[cfg(feature = "dsp_verbose")]
    crate::dprintln!(
        "[KSTK] register_exec ktop={:#x} systop={:#x}",
        stack_top, syscall_stack_top
    );
    crate::smp::with_cpu_tss(|tss| crate::arch::x86_64::tss::set_rsp0(tss, stack_top));
    crate::smp::with_cpu_state(|state| state.kernel_stack = stack_top);
    THREADS_ACTIVE.store(true, core::sync::atomic::Ordering::Relaxed);
    let first_tid = leader_id;
    let first = thread_handle(Thread::new(
        first_tid,
        process.clone(),
        0, // stack_ptr will be set correctly upon execution
        stack_top,
        syscall_stack_top,
        10, // Default priority
        stack_top,        // stack_limit: set to kernel_stack_top (check disabled until page fault handler config)
    ));
    boot_pidns.register_thread(first_tid, boot_pid);
    // Register in the process's own thread list, for the same reason clone does:
    // "a runnable thread is always in Process::threads" has to hold from the
    // very first thread, or the first exit_group finds an empty list and cannot
    // reap anything.
    process.lock().threads.insert(first.lock().id, first.clone());
    // Direct-install state fix (prev-compete): this thread becomes
    // `current` without ever passing through pick_next's tail, so its
    // birth state (ST_NEW) must be raised to Running+ON here. Leaving
    // it NEW made the tick's prev candidate look like a broken linked
    // node (v65 seq=6: pick returned None, loader lost). Safety: the
    // thread is exclusively owned by this CPU from install until the
    // first tick; no peer can observe the transition.
    crate::sched_rq::force_state(&first, crate::sched_rq::ST_RUNNING, crate::sched_rq::OC_ON);
    set_current_thread(Some(first));
}

pub use crate::arch::x86_64::cpu::switch_to_stack_and_iretq;

impl Drop for Thread {
    fn drop(&mut self) {
        if !self.stacks_owned {
            return;
        }
        diag_add!(THREADS_FREE, 1);
        // Free every kernel stack this thread has run on: the current top
        // plus each stack an exec morph abandoned (`sys_execve_path` pushes
        // the old top before installing the freshly built stack). Only the
        // owning instance frees; value clones carry stacks_owned=false and
        // an empty abandoned list. Last-Arc drop implies no dispatch
        // references remain (RQ/waitqueue strong refs + slot
        // install-before-drop discipline).
        //
        // Arena stacks are unmapped and their frames returned by
        // `free_kernel_stack` -> `vmalloc::free_stack`; heap-fallback
        // stacks keep the historical dealloc. The vmalloc FIFO ring delays
        // VA reuse, and the arena guard page catches an overflow instead of
        // a neighbour's corruption (AGENTS.md §16.11).
        unsafe {
            for top in core::iter::once(self.kernel_stack_top)
                .chain(self.abandoned_stacks.iter().copied())
            {
                // The save-table entries of this stack lifetime can never
                // be resumed now; consume them so a recycled stack VA
                // cannot fire them later as a STALE-REUSE false positive.
                #[cfg(feature = "diag")]
                crate::smp::fz_consume_stack(top);
                free_kernel_stack(top, self.id);
            }
            if self.syscall_stack_top >= (SYSCALL_STACK_BYTES + STACK_GUARD_SLACK) as u64 {
                let base =
                    self.syscall_stack_top - (SYSCALL_STACK_BYTES + STACK_GUARD_SLACK) as u64;
                if base >= shared::boot::boot_info::HHDM_BASE.0 && base % 16 == 0 {
                    let layout = alloc::alloc::Layout::from_size_align(
                        SYSCALL_STACK_BYTES + STACK_GUARD_SLACK,
                        16,
                    )
                    .unwrap();
                    alloc::alloc::dealloc(base as *mut u8, layout);
                }
            }
        }
    }
}

pub fn exit_current_thread(exit_code: i32) -> ! {
    exit_thread_internal(exit_code, false)
}

pub fn exit_group(exit_code: i32) -> ! {
    exit_thread_internal(exit_code, true)
}

/// Terminate the current process because the fatal signal `sig` killed it.
///
/// Records `sig` in `Process::death_signal` so that `wait4` reports
/// `WIFSIGNALED`/`WTERMSIG` instead of `WIFEXITED` with `exit_code ==
/// 128 + sig` (AGENTS.md §8). That raw value is kept too, so the
/// `exit_code` ABI does not change; what changes is that a program calling
/// `exit_group(137)` (exit code 137) is no longer indistinguishable from
/// one killed by `SIGKILL` (`128 + 9`).
///
/// A fatal signal kills the whole thread group, hence `exit_group` rather
/// than `exit_current_thread`.
/// Exit due to a fatal signal from process context (syscall return path).
pub fn exit_signal(sig: i32) -> ! {
    exit_signal_ctx(sig, false)
}

/// Exit due to a fatal signal; `from_irq` is true when called from an
/// exception/interrupt handler. Core dumps are skipped in that case:
/// the dump performs synchronous VFS I/O (which can park on BLK_DEV)
/// and must never run in interrupt context (artifacts/blk-handler-rca).
pub fn exit_signal_ctx(sig: i32, from_irq: bool) -> ! {
    // A pending SIGKILL (for example from the OOM killer) overrides the
    // fault that happened to kill this task. Otherwise a page fault on
    // an OOM victim would report SIGSEGV and run a core-dump attempt
    // instead of dying with SIGKILL.
    let mut sig = sig;
    if sig != SIGKILL {
        if let Some(t) = current_thread() {
            let kill_pending = {
                let g = t.lock();
                let proc = g.process.clone();
                let tpending = g.pending;
                drop(g);
                let p = proc.lock();
                (tpending | p.pending) & (1u64 << (SIGKILL - 1)) != 0
            };
            if kill_pending {
                sig = SIGKILL;
            }
        }
    }
    // Linux do_coredump() runs before the group exit for a fatal
    // core-dumping default action, with the mm still installed. Kept
    // outside the process-lock block below: the dumper takes process/VFS
    // locks itself (AGENTS §1, non-reentrant).
    if crate::tasks::sig_default_core(sig) {
        crate::tasks::try_core_dump_ctx(sig, from_irq);
    }
    if let Some(t) = current_thread() {
        let (proc, tid) = {
            let g = t.lock();
            (g.process.clone(), g.id)
        };
        let pid = {
            let mut p = proc.lock();
            p.death_signal = sig;
            p.pid
        };
        // TEMP-DIAG (GOAL s3): every fatal-signal exit, so a SIGSEGV death
        // is attributable even when the fault handler's serial output is
        // lost. Delete after the FF SIGSEGV classification.
        static NF: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NF.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
            // Best-effort provenance: the interrupted user RIP from the
            // thread's saved frame and the last CR2 (meaningful only for
            // fault signals - SIGSEGV/SIGBUS/SIGILL/SIGTRAP - but printed
            // always so an unexpected SIGTRAP/SIGABRT also has context).
            let user_rip = {
                let g = t.lock();
                let sp = g.stack_ptr;
                // F6: shape-gate the deref (non-zero, 8-aligned, inside this
                // thread's own kernel stack). A corrupted stack_ptr must
                // degrade this diagnostic to rip=0, never fault nested.
                if saved_frame_ptr_ok(sp, g.kernel_stack_top) {
                    // SAFETY: saved_frame_ptr_ok requires sp to be a
                    // non-zero, 8-aligned kernel address inside this
                    // thread's kernel stack -- context_from_stack's contract.
                    unsafe { crate::tasks::context_from_stack(sp) }.rip
                } else {
                    0
                }
            };
            let cr2 = crate::arch::x86_64::paging::read_cr2();
            // Frame metadata of the faulting address: the ffsegvdiag block is
            // rate-limited to the first 16 faults per boot, so the fatal line
            // is the only always-on place to see whether cr2's page is mapped
            // and whether its frame is aliased (rc>1 / st!=ALLOC / pcp!=0).
            let page_info = {
                let p = t.lock().process.clone();
                let g = p.lock();
                crate::memory::space::probe_leaf_pte(g.cr3, cr2 & !0xfff).map(|(flags, phys)| {
                    let meta = crate::memory::frame::page_meta_diag_words((phys >> 12) as usize);
                    (flags, meta)
                })
            };
            crate::dprintln!(
                "[fatal-exit] sig={} pid={} tid={} rip={:#x} cr2={:#x} page={:x?}",
                sig, pid, tid, user_rip, cr2, page_info
            );
        }
    }
    exit_group(128 + sig)
}

/// Send the standard SIGCHLD parent notification for `child_pid`'s exit:
/// pending bit 1<<16 + queued `SigInfo`, lock dropped, then wake pipe
/// waiters. This is the exit path's established parent-notification
/// pattern, factored out so the direct-parent case and the
/// adopted-already-zombie-orphan case below stay byte-identical.
///
/// Task 4: SIGCHLD auto-reap disposition of `parent`, read from its
/// SIGCHLD entry (`sigactions[16]`, SIGCHLD=17). `SIG_IGN` → dead
/// children are fully reaped at death and no SIGCHLD is queued; a
/// custom handler installed with `SA_NOCLDWAIT` → fully reaped but
/// SIGCHLD is still queued; otherwise the child lingers as a zombie
/// until `wait4`. Callers read this under the parent lock, in the
/// same hold that removes (site a) or refuses to push (site b) the
/// child, so the disposition and the removal cannot race a concurrent
/// `sigaction` change on the parent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoReap {
    No,
    Ignore,
    NoCldWait,
}

fn parent_auto_reaps(parent: &Process) -> AutoReap {
    let action = &parent.sigactions[16];
    if action.sa_handler == SIG_IGN {
        AutoReap::Ignore
    } else if action.sa_handler != SIG_DFL && action.sa_flags & SA_NOCLDWAIT != 0 {
        AutoReap::NoCldWait
    } else {
        AutoReap::No
    }
}

/// Deposit a copy of `info` into every signalfd in `proc`'s fd table
/// whose mask includes `info.signo` (Linux `signalfd(2)` dequeue
/// semantics: the record is queued here at signal-generation time;
/// the pending bit/sigqueue entry is untouched, so normal delivery
/// still happens for unblocked signals — a blocked signal simply also
/// becomes readable from the signalfd, which is the case signalfd
/// exists for).
///
/// The caller must hold **no** locks (AGENTS.md §1): this snapshots
/// the fd table under `proc` alone, drops it, then takes each
/// OpenFile and SignalFdState lock one at a time, and wakes pipe
/// waiters only after all locks are released. Fork-shared signalfds
/// (same Arc in parent and child tables) would in principle receive
/// one copy per table entry; deduped by Arc identity below so a
/// shared OFD gets exactly one record per signal, as on Linux.
pub fn signalfd_deposit(proc: &Arc<SpinLock<Process>>, info: &SigInfo) {
    if !(1..=64).contains(&info.signo) {
        return;
    }
    let bit = 1u64 << (info.signo - 1);
    let fds: Vec<Arc<SpinLock<OpenFile>>> = {
        let p = proc.lock();
        p.files.lock().fd_table.iter().flatten().cloned().collect()
    };
    if fds.is_empty() {
        return;
    }
    let rec = SignalFdSiginfo {
        ssi_signo: info.signo as u32,
        ssi_errno: 0,
        ssi_code: info.code,
        ssi_pid: info.pid as u32,
        // SigInfo carries no sender uid; Linux would fill the real
        // cred uid here. 0 is the documented approximation.
        ssi_uid: 0,
        __pad2: [0; 108],
    };
    let mut deposited = false;
    let mut seen: Vec<*const SpinLock<crate::fs::vfs::SignalFdState>> = Vec::new();
    for of in fds {
        let st_arc = {
            let g = of.lock();
            match &g.vnode {
                VNode::SignalFd(s) => Some(s.clone()),
                _ => None,
            }
        };
        if let Some(s) = st_arc {
            let key = &*s as *const SpinLock<crate::fs::vfs::SignalFdState>;
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let mut st = s.lock();
            if st.mask & bit != 0 && st.queue.len() < 1024 {
                st.queue.push_back(rec);
                st.edge_gen += 1;
                deposited = true;
            }
        }
    }
    if deposited {
        wake_pipe_waiters();
    }
}

/// Pure SIGCHLD send: pending bit + queued `SigInfo`, lock dropped,
/// then wake pipe waiters. Auto-reap gating (Task 4) lives at the two
/// call sites in `exit_thread_internal`, which consult
/// `parent_auto_reaps` against the (post-reparenting) parent/adopter
/// and remove the child before deciding whether this send runs.
fn notify_child_exit(parent: &Arc<SpinLock<Process>>, child_pid: u64) {
    let info = SigInfo { signo: 17, code: SI_USER, pid: child_pid, value: 0 };
    {
        let mut pp = parent.lock();
        pp.pending |= 1 << 16;
        // ponytail: queue carries readable siginfo; bitmask is fast check
        pp.sigqueue.push_back(info);
    }
    // signalfd: a SIGCHLD-masked signalfd in the parent dequeues a copy.
    signalfd_deposit(parent, &info);
    // ponytail: wake any thread blocked in select()/poll() waiting on this
    // signal (e.g. dropbear's main loop waiting for child exit via SIGCHLD).
    // Without this, the parent stays blocked forever and the SSH session
    // hangs after the command completes.
    wake_pipe_waiters();
}

/// Find the process that adopts `orphan` now that its parent has died
/// (spec §2). Walks the ppid chain upward from the orphan's parent,
/// locking each candidate alone and holding PROCESS_TABLE only briefly
/// to clone its Arc (AGENTS.md §1):
///   1. nearest ancestor with `is_child_subreaper` resident in the
///      orphan's pid namespace (`namespaces.pidns` Arc ptr-equal);
///   2. the init (local pid 1) of the orphan's pid namespace;
///   3. nearest subreaper ancestor above the namespace boundary — only
///      reached when the namespace init itself is dead (pidns teardown),
///      so orphans escape a dying namespace instead of leaking there;
///   4. the global init (pid 1).
/// Zombies are never adopters: the walk continues past them via their
/// stored `ppid` (the dying process is already marked Zombie by the
/// caller, so it is excluded by the same rule). A visited set breaks
/// any ppid cycle. Returns None only if nothing alive qualifies; the
/// caller then keeps the orphan's dead ppid (spec §2 edge case).
fn resolve_adopter(orphan: &Arc<SpinLock<Process>>) -> Option<Arc<SpinLock<Process>>> {
    let (orphan_pid, orphan_ppid, orphan_pidns) = {
        let p = orphan.lock();
        (p.pid, p.ppid, Arc::clone(&p.namespaces.pidns))
    };

    let mut visited: Vec<u64> = alloc::vec![orphan_pid];
    let mut out_of_ns_subreaper: Option<Arc<SpinLock<Process>>> = None;
    let mut next_pid = orphan_ppid;
    while next_pid != 0 && !visited.contains(&next_pid) {
        visited.push(next_pid);
        let candidate = PROCESS_TABLE.lock().get(&next_pid).cloned();
        let Some(candidate) = candidate else { break };
        let (cand_ppid, cand_alive, cand_subreaper, cand_same_ns) = {
            let p = candidate.lock();
            (
                p.ppid,
                p.status != ProcessStatus::Zombie,
                p.is_child_subreaper,
                Arc::ptr_eq(&p.namespaces.pidns, &orphan_pidns),
            )
        };
        if cand_alive {
            if cand_subreaper && cand_same_ns {
                return Some(candidate);
            }
            if cand_subreaper && out_of_ns_subreaper.is_none() {
                out_of_ns_subreaper = Some(candidate);
            }
        }
        next_pid = cand_ppid;
    }

    // Fallbacks, in precedence order: this namespace's init (2), the
    // recorded out-of-namespace subreaper (3), the global init (4).
    // Snapshot the Arcs under the table lock, then lock each alone.
    let snapshot: Vec<Arc<SpinLock<Process>>> = PROCESS_TABLE.lock().values().cloned().collect();
    let mut global_init: Option<Arc<SpinLock<Process>>> = None;
    for cand in &snapshot {
        let (pid, alive, same_ns, cand_is_init) = {
            let p = cand.lock();
            (
                p.pid,
                p.status != ProcessStatus::Zombie,
                Arc::ptr_eq(&p.namespaces.pidns, &orphan_pidns),
                is_init_process(&p),
            )
        };
        if !alive {
            continue;
        }
        if same_ns && cand_is_init && pid != orphan_pid {
            return Some(cand.clone());
        }
        if pid == 1 && global_init.is_none() {
            global_init = Some(cand.clone());
        }
    }
    out_of_ns_subreaper.or(global_init)
}

/// Walk the dying thread's robust futex list (Linux exit_robust_list;
/// Ferrite task/futex.rs shape): for each entry whose futex word is
/// owned by this tid, cmpxchg it to OWNER_DIED (keeping WAITERS) and
/// wake one waiter. Head layout: {next, futex_offset, pending};
/// entry futex word at entry+futex_offset. Reads are probe-guarded
/// (present in the dying mm, still current here); entries on absent
/// pages are skipped (fixup uaccess reads land with the uaccess task).
fn exit_robust_list_walk(head_ptr: u64, tid: u64) {
    if head_ptr == 0 {
        return;
    }
    // Linux fetch_robust_entry: bit 0 of EVERY robust-list pointer
    // (head next, each entry next, and list_op_pending) is
    // FUTEX_ROBUST_MOD_PI; the entry address is the value with that
    // bit masked off. Unmasked, a PI robust mutex's futex word was
    // read/written one byte off and OWNER_DIED was never set, and
    // the walk continued at a misaligned address and stopped early.
    const FUTEX_ROBUST_MOD_PI: u64 = 0x1;
    let fetch = |ptr: u64| (ptr & !FUTEX_ROBUST_MOD_PI, ptr & FUTEX_ROBUST_MOD_PI != 0);
    // Fixup reads (demand variant): unreadable list memory ends the
    // walk for that entry instead of faulting the dying thread.
    let Ok(first_raw) = crate::memory::uaccess::read::<u64>(head_ptr) else { return };
    let (first, mut cur_pi) = fetch(first_raw);
    let Ok(off) = crate::memory::uaccess::read::<i64>(head_ptr + 8) else { return };
    let pending_raw = crate::memory::uaccess::read::<u64>(head_ptr + 16).unwrap_or(0);
    let (pending, pending_pi) = fetch(pending_raw);
    let handle = |entry: u64, pi: bool, is_pending: bool| {
        let fa = (entry as i64).wrapping_add(off) as u64;
        if fa & 3 != 0 {
            // Linux handle_futex_death rejects unaligned futex words
            // (and exit_robust_list aborts the walk on that failure).
            // DragOS instead skips this entry and continues: benign
            // divergence -- an unaligned word was never a valid futex
            // the dying thread could own, and later entries may still
            // need OWNER_DIED.
            return;
        }
        if let Ok(v) = crate::memory::uaccess::read::<u32>(fa) {
            if v & 0x3fff_ffff == (tid as u32) & 0x3fff_ffff {
                let nv = (v & 0x8000_0000) | 0x4000_0000;
                let swapped = crate::memory::uaccess::cmpxchg32(fa, v, nv)
                    .map(|prev| prev == v)
                    .unwrap_or(false);
                // Linux wakes PI futexes in exit_pi_state (rtmutex
                // handoff), not here. DragOS parks no PI waiters
                // (LOCK_PI is ENOSYS), so !pi matches current state.
                if swapped && !pi && v & 0x8000_0000 != 0 {
                    crate::tasks::wake_futex_waiters(fa, 1, 0, false);
                }
            } else if is_pending && !pi && (v & 0x3fff_ffff == 0 || v & 0x8000_0000 == 0) {
                // Linux handle_futex_death pending_op case: the dying
                // thread never finished acquiring (not the owner).
                // If the word is free or lacks WAITERS, a waiter woken
                // by the dying thread's unlock path may have died
                // before acquiring -- wake the next one, no OWNER_DIED.
                crate::tasks::wake_futex_waiters(fa, 1, 0, false);
            }
        }
    };
    let mut e = first;
    let mut n = 0usize;
    while e != head_ptr && e != 0 && n < 2048 {
        let next_raw = crate::memory::uaccess::read::<u64>(e).unwrap_or(0);
        let (next, next_pi) = fetch(next_raw);
        if e != pending {
            handle(e, cur_pi, false);
        }
        e = next;
        cur_pi = next_pi;
        n += 1;
    }
    if pending != 0 {
        handle(pending, pending_pi, true);
    }
}

fn exit_thread_internal(exit_code: i32, is_group_exit: bool) -> ! {
    // Abandoned-frame lock release (see release_blkdev_if_holder).
    crate::drivers::virtio::blk::release_blkdev_if_holder(fault_tid());
    // Same recovery for a thread that parked holding GLOBAL_VIRTIO_GPU
    // (the 3D submit park; AGENTS §16.16 - a lock held across a park must
    // be released by the exit path).
    crate::drivers::virtio::gpu::release_gpudev_if_holder(fault_tid());
    // Per-CPU `current`, never the global — a thread belongs to exactly one core.
    let old_thread = current_thread().expect("No current thread to exit!");
    // NOTE: voluntary exit does NOT mark sched_state Dead (that is
    // reserved for exec-purged siblings, see purge_threads_from_queues).
    // A tick preempting this teardown must requeue-and-resume it like
    // any kernel path; marking Dead here would drop it from every
    // queue mid-teardown with locks held.
    let old_proc = old_thread.lock().process.clone();
    let old_tid = old_thread.lock().id;
    let old_ctid = old_thread.lock().clear_child_tid;
    // Same abandoned-frame class for the mm read lock: a thread exiting
    // while it owns an mm read hold leaks it (the stack is abandoned, the
    // guard never drops) and wedges every later writer on that mm. The
    // process guard is released before the mm state lock is taken.
    {
        let mm_arc = old_proc.lock().mm_lock.clone();
        mm_arc.release_read_hold_of(old_tid);
    }
    // TEMP-DIAG (FF launcher child fate): exits of FF children.
    // GOAL-2: also pid6's own non-leader threads (a signaler thread
    // of the hung futex waiter exiting early is invisible otherwise).
    #[cfg(feature = "diag")]
    if get_current_pid() >= 7 || (get_current_pid() == 6 && old_tid != 6) {
        static NFE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NFE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 120 {
            crate::dprintln!("[ffexit] pid={} tid={} code={} group={}", get_current_pid(), old_tid, exit_code, is_group_exit);
        }
    }
    // Exec-purged sibling: the exec'ing thread owns ALL process/mm
    // teardown for the old image (and morphs this same Process into
    // the new one). This thread must exit as a plain non-last thread
    // even though purge already removed it from the thread list and
    // the morph may have reset threads_count — otherwise it takes
    // the last-thread branch, marks the NEW image Zombie, steals
    // its fd table, and destroys its AS under the execer
    // (BUDDY DOUBLE ALLOC cascade, vmstress EXECBURST).
    let was_purged = old_thread.lock().purge_killed;

    // PTRACE_O_TRACEEXIT: stop before any teardown so the tracer can
    // inspect the dying process (eventmsg = exit status). Only when the
    // tracer is still alive — a dead tracer must not strand the exit.
    // `exit_tracer_pid` is retained for the ChildWait wake at the tail:
    // a tracer blocked in waitpid on a traced *descendant* (whose real
    // parent is the tracee, not the tracer) must also be woken when the
    // descendant finally exits, or it sleeps forever.
    let exit_tracer_pid: u64;
    {
        let (tracer, opts) = {
            let p = old_proc.lock();
            (p.tracer_pid, p.ptrace_flags)
        };
        exit_tracer_pid = tracer;
        if tracer != 0 && opts & (1 << 6) != 0 {
            let tracer_alive = PROCESS_TABLE
                .lock()
                .get(&tracer)
                .map(|tp| tp.lock().status != ProcessStatus::Zombie)
                .unwrap_or(false);
            if tracer_alive {
                {
                    let mut p = old_proc.lock();
                    p.ptrace_eventmsg = ((exit_code as i64) << 8) as u64;
                    p.ptrace_event = 6; // PTRACE_EVENT_EXIT
                }
                crate::syscalls::ptrace_stop(
                    &old_proc,
                    crate::arch::x86_64::abi::SIGTRAP,
                );
                park_until_stopped_cleared(|| {
                    !old_proc
                        .lock()
                        .stopped
                        .load(core::sync::atomic::Ordering::Acquire)
                });
            }
        }
    }

    // Robust futex walk before teardown drops the mm (Linux
    // exit_robust_list): owned robust mutexes become OWNER_DIED and
    // their waiters are woken instead of hanging forever.
    {
        let head = old_thread.lock().robust_list_head;
        exit_robust_list_walk(head, old_tid);
    }

    set_current_thread(None);

    let is_last_thread;
    let ppid;
    let mut old_fds = alloc::vec::Vec::new();
    // Pid namespace of the dying thread's process: its tid membership is
    // dropped below, after the process lock is released.
    let exit_pidns;
    let (child_pid, old_thread_id) = { let g = old_thread.lock(); (g.process.lock().pid, g.id) };
    if exit_code != 0 {
        crate::println!("[THREAD-EXIT] pid={} tid={} code={} is_group={}", child_pid, old_thread_id, exit_code, is_group_exit);
    }
    // Sibling threads that `exit_group` must remove from the run queue. Taken
    // under the process lock and acted on after it is dropped: waking a thread
    // takes SCHEDULER, and holding `process.lock()` across that inverts the
    // lock order (invariant 1 — process.lock() is innermost).
    let mut siblings_to_kill: Vec<ThreadHandle> = Vec::new();
    {
        let mut p = old_proc.lock();
        exit_pidns = Arc::clone(&p.namespaces.pidns);
        // Always drop this thread from the list. Doing it only on the
        // group-exit path left the entry behind for a plain thread exit, so the
        // list grew monotonically and every later exit believed it had
        // siblings to wait for.
        p.threads.remove(&old_tid);
        // Break the Process -> Thread -> Process reference cycle a stale
        // ptrace_thread handle would close once this thread is gone: the
        // handle keeps the Thread alive, the Thread's `process` field keeps
        // this Process alive, so Process::drop never runs and the whole
        // address space leaks (an ownerless image in the rc1 histogram,
        // never reported by PROCESS_TABLE). Clear only the exiting thread's
        // own entry here; a stopped sibling's handle stays for its tracer.
        let ptrace_is_exiting = p
            .ptrace_thread
            .as_ref()
            .map(|h| Arc::ptr_eq(h, &old_thread))
            .unwrap_or(false);
        if ptrace_is_exiting {
            p.ptrace_thread = None;
        }
        if is_group_exit {
            // The whole group is going. Any thread still queued would keep
            // running against a process already marked dead — the exact state
            // that made zellij's server outlive its client.
            siblings_to_kill = p.threads.values().cloned().collect();
            p.threads.clear();
            // No thread survives to be inspected: a retained ptrace
            // handle here would pin one of the killed siblings (and,
            // through it, this Process) forever.
            p.ptrace_thread = None;
            p.status = ProcessStatus::Zombie;
            p.exit_code = exit_code;
            p.threads_count = 0;
            is_last_thread = true;
            ppid = p.ppid;
            old_fds = core::mem::take(&mut p.files.lock().fd_table);
        } else if p.threads_count > 1 || was_purged {
            // Purge-killed sibling: never last-thread teardown (see
            // was_purged above), even if the morph reset the count.
            p.threads_count = p.threads_count.saturating_sub(1);
            is_last_thread = false;
            ppid = 0;
        } else {
            // Last thread: nothing is left to inspect, so drop any
            // remaining ptrace handle (it would cycle with this Process).
            p.ptrace_thread = None;
            p.status = ProcessStatus::Zombie;
            p.exit_code = exit_code;
            p.threads_count = 0;
            is_last_thread = true;
            ppid = p.ppid;
            old_fds = core::mem::take(&mut p.files.lock().fd_table);
        }
    }

    // Threads are pids of their namespace: drop this thread's tid membership
    // from the process's pidns chain. Idempotent -- an exec-purged sibling may
    // already have been unregistered by the exec path or the group-exit sweep.
    exit_pidns.unregister_tid(old_tid);

    // CLONE_VFORK: a last-thread exit releases the suspended vfork
    // parent (audit C3) — covers _exit/exit_group/fatal signals.
    // Gated on is_last_thread: an exec-purged sibling (was_purged,
    // never last) must never wake the parent. Placed before pidns
    // teardown below. Caveat (audit): a PTRACE_O_TRACEEXIT stop above
    // precedes this release; if the tracer IS the vfork parent that
    // ordering can stall — accepted, matches pre-existing TRACEEXIT
    // behaviour for plain forks.
    if is_last_thread {
        crate::tasks::release_vfork(&old_proc);
    }

    // Release the dying process's DRM resources. Done AFTER the process lock is
    // dropped: `cleanup_process_resources` takes GLOBAL_DRM -> GLOBAL_VIRTIO_GPU,
    // and AGENTS.md puts process.lock() innermost, so holding process.lock()
    // across those locks would reverse the order. Only the last thread of the
    // process owns all of its buffers, so this runs for group exits and
    // last-thread exits alike. (A non-last thread shares the same process and
    // must not free buffers the surviving threads still use.)
    if is_last_thread {
        crate::drivers::drm::cleanup_process_resources(child_pid);
        // POSIX file locks die with the process (OFD/flock locks are
        // released per-fd in the old_fds loop below at last close).
        crate::syscalls::fsio::release_all_posix_locks(child_pid);
    }

    // Remove the dying group's other threads from the run queue *and* every
    // wait queue. `SCHEDULER` alone was not enough: a sibling parked on a wait
    // queue was never pruned, so the next `wake_*_waiters` re-enqueued it and
    // it ran against a process already marked dead.
    if !siblings_to_kill.is_empty() {
        let dead: alloc::collections::BTreeSet<u64> =
            siblings_to_kill.iter().map(|t| t.lock().id).collect();
        crate::tasks::purge_threads_from_queues(&dead, &siblings_to_kill);
        // Purged siblings never run their own exit path: their tid
        // memberships are dropped here (same pidns as this process).
        for tid in &dead {
            exit_pidns.unregister_tid(*tid);
        }
    }

    // A reaped sibling never runs its own exit path, so its `CLONE_CHILD_CLEARTID`
    // word is never zeroed and its futex is never woken. glibc's
    // `pthread_join` blocks on exactly that word, so without this a joiner
    // waits forever for a thread that has already been removed from the run
    // queue — a hang introduced by the reaping above, and precisely the case
    // that made adding thread reaping look like it broke joining.
    //
    // Done after the run-queue removal so a thread cannot be both reaped and
    // subsequently run its own exit path.
    for t in &siblings_to_kill {
        // Copy out first: the scrutinee guard would otherwise live
        // across the wake_futex_waiters call below, whose CPU scan
        // re-locks this same thread (same-CPU reentry panic).
        let ctid_opt = t.lock().clear_child_tid;
        if let Some(ctid_addr) = ctid_opt {
            if crate::memory::space::validate_user_write_range(ctid_addr, 4) {
                unsafe {
                    core::ptr::write_volatile(ctid_addr as *mut u32, 0);
                }
                // Cross-process wake: the parent (or join) is a different
                // process from the child whose ctid is being cleared, so the
                // futex is effectively shared (private=false).
                wake_futex_waiters(ctid_addr, 1, child_pid, false);
            }
        }
    }

    for opt_v in old_fds {
        if let Some(v) = opt_v {
            // mount open-count accounting
            {
                let of = v.lock();
                crate::fs::mount::record_close(&of.path);
            }
            let vnode_kind = { v.lock().vnode.clone() };
            if matches!(vnode_kind, crate::fs::vfs::VNode::Pipe { .. }) {
                wake_pipe_waiters();
            }
            // ponytail: last-close evdev release (same as sys_close) — fork
            // children share the OpenFile; a child's exit must not unregister
            // the parent's stream. Dup'd fds (0/1/2 sharing one OpenFile)
            // release on the final one.
            if alloc::sync::Arc::strong_count(&v) == 1 {
                match &vnode_kind {
                    crate::fs::vfs::VNode::PtyMaster(pty) => crate::fs::pty::pty_release(pty, true),
                    crate::fs::vfs::VNode::PtySlave(pty) => crate::fs::pty::pty_release(pty, false),
                    crate::fs::vfs::VNode::SeccompListener(l) => l.close(),
                    crate::fs::vfs::VNode::SndPcmDevice { sub } => sub.release(),
                    crate::fs::vfs::VNode::InputEventDevice { .. }
                    | crate::fs::vfs::VNode::InputMiceDevice { .. } => {
                        crate::drivers::keyboard::input_unregister(alloc::sync::Arc::as_ptr(&v) as usize);
                    }
                    // VNode::DmaBuf deliberately has no arm here: the fd
                    // carries no res_id snapshot (always None) and its
                    // DmaBufFile::Drop owns the fd's reference -- map pin,
                    // manager refcount and deferred-close retry. The old arm
                    // unref'd a host resource unconditionally, regardless of
                    // framebuffer/import references, which could destroy a
                    // live scanout; see artifacts/drm-prime/REPORT.md §5 M1.
                    _ => {}
                }
                crate::syscalls::fsio::release_ofd_flock_for_openfile(&v, &vnode_kind);
            }
        }
    }

    if let Some(ctid_addr) = old_ctid {
        if crate::memory::space::validate_user_write_range(ctid_addr, 4) {
            unsafe {
                core::ptr::write_volatile(ctid_addr as *mut u32, 0);
            }
            let pid = old_proc.lock().pid;
            // Cross-process wake (see above): private=false.
            wake_futex_waiters(ctid_addr, 1, pid, false);
        }
    }

    // The fault stash (if set by a resume that died via SIG_DFL) has served
    // the write above; clear it so later faults on this CPU resolve against
    // the correct process instead of this dying one.
    fault_stash_clear();

    // ── Reparenting, pidns teardown, global-init panic ──────────────────────
    // Last thread only: the process is already marked Zombie and its fd
    // table taken above. Lock discipline (AGENTS.md §1): PROCESS_TABLE is
    // held only to clone Arc snapshots; process locks are taken one at a
    // time and dropped before wake_* calls (which take SCHEDULER).
    if is_last_thread {
        // Drain the dying process's children and snapshot its namespace
        // under its lock, alone.
        let (orphans, dying_pidns, dying_is_init, dying_is_global_init) = {
            let mut p = old_proc.lock();
            // Root-ness via the pidns parent chain: the global namespace
            // is the parentless root, and in it local pid == global pid
            // (fs/ns.rs PidNamespace::to_local), so global init ⇔ init in
            // a parentless ns ⇔ global pid 1. The pid==1 guard keeps any
            // sequential-local false positive in a fresh root object from
            // being mistaken for the global init.
            let global_init = is_init_process(&p)
                && p.namespaces.pidns.parent.is_none()
                && p.pid == 1;
            (
                core::mem::take(&mut p.children),
                Arc::clone(&p.namespaces.pidns),
                is_init_process(&p),
                global_init,
            )
        };

        // Pidns teardown (spec §2/§5): a dying namespace init SIGKILLs
        // every other member of its namespace. Queued through normal
        // signal delivery (AGENTS.md §8) — a victim parked in pause()
        // is woken below and dies at its next delivery boundary.
        if dying_is_init && !dying_is_global_init {
            // Victims: every live process in the dying namespace OR any
            // descendant namespace (walk the candidate's pidns parent
            // chain to the dying ns id — Linux kills the whole subtree).
            // Rescan until a full pass finds no new victim: a process
            // forked into the namespace after the snapshot would
            // otherwise survive teardown. Each pass must kill at least
            // one new pid to continue, so the loop terminates.
            let mut killed_pids: Vec<u64> = Vec::new();
            for _pass in 0..8 {
                let members: Vec<Arc<SpinLock<Process>>> =
                    PROCESS_TABLE.lock().values().cloned().collect();
                let mut new_kills = 0usize;
                for cand in &members {
                    let mut p = cand.lock();
                    if p.pid == child_pid
                        || p.status == ProcessStatus::Zombie
                        || killed_pids.contains(&p.pid)
                    {
                        continue;
                    }
                    let mut in_scope = false;
                    let mut cur = p.namespaces.pidns.clone();
                    loop {
                        if cur.id == dying_pidns.id {
                            in_scope = true;
                            break;
                        }
                        match &cur.parent {
                            Some(par) => cur = par.clone(),
                            None => break,
                        }
                    }
                    if !in_scope {
                        continue;
                    }
                    p.pending |= 1u64 << (SIGKILL - 1);
                    p.sigqueue.push_back(SigInfo {
                        signo: SIGKILL,
                        code: SI_USER,
                        pid: child_pid,
                        value: 0,
                    });
                    // A stopped victim must become dispatchable or the
                    // queued SIGKILL is never delivered (pick_next skips
                    // stopped threads forever). Mirrors sys_kill's
                    // stopped branch: queue the signal, then clear the
                    // stopped state so the scheduler reaches it.
                    if p.status == ProcessStatus::Stopped {
                        p.status = ProcessStatus::Running;
                        p.stopped.store(false, Ordering::Release);
                    }
                    killed_pids.push(p.pid);
                    new_kills += 1;
                }
                if new_kills == 0 {
                    break;
                }
            }
            // No process lock held here.
            for pid in killed_pids {
                wake_parked_for_pid(pid);
                wake_blocked_for_pid(pid);
            }
            wake_pipe_waiters();
        }

        // Reparent each drained orphan to its adopter (spec §2). If an
        // orphan is already a zombie, the adopter's SIGCHLD disposition
        // (Task 4, `parent_auto_reaps`) decides its fate in the push hold
        // below: auto-reap → never pushed, removed from PROCESS_TABLE,
        // SIGCHLD queued only for SA_NOCLDWAIT; otherwise the standard
        // notify_child_exit send.
        //
        // The adopter can die between resolve_adopter and the push (the
        // fallback scan widens the window): pushing onto a zombie after
        // its own exit-path drain would leak the orphan in a dead
        // process's list. So liveness is rechecked *under the adopter
        // lock, in the same hold as the push* — either the push lands
        // before the adopter's Zombie marking (and its drain, which
        // takes this same lock, sees the orphan and re-resolves it) or
        // the check refuses. On refusal, re-resolve. Bounded retries:
        // each failure means a distinct candidate died concurrently;
        // after MAX_ADOPT_ATTEMPTS the orphan keeps its dead ppid, the
        // spec §2 no-adopter edge case, rather than spinning here.
        const MAX_ADOPT_ATTEMPTS: usize = 4;
        for orphan in &orphans {
            for _attempt in 0..MAX_ADOPT_ATTEMPTS {
                let Some(adopter) = resolve_adopter(orphan) else {
                    break;
                };
                let (adopter_pid, orphan_pid, orphan_zombie, orphan_pidns) = {
                    let adopter_pid = adopter.lock().pid;
                    let mut op = orphan.lock();
                    let orphan_pid = op.pid;
                    op.ppid = adopter_pid;
                    let zombie = op.status == ProcessStatus::Zombie;
                    let pidns = op.namespaces.pidns.clone();
                    (adopter_pid, orphan_pid, zombie, pidns)
                };
                // Liveness + auto-reap disposition + push in ONE adopter
                // lock hold: the disposition read and the push/removal
                // are coherent (no sigaction change can slip between
                // them). An already-zombie orphan the adopter auto-reaps
                // is never pushed; it is removed from PROCESS_TABLE
                // below, after this lock is dropped (sys_wait4's order:
                // children entry first, table entry second, never both
                // locks held).
                // `handled` = the orphan was dealt with in this attempt:
                // pushed onto the adopter, or auto-reaped by it (never
                // pushed). Only a dead adopter makes it false (retry).
                let (handled, adopt_reap) = {
                    let mut ap = adopter.lock();
                    if ap.status != ProcessStatus::Zombie {
                        let reap = if orphan_zombie {
                            parent_auto_reaps(&ap)
                        } else {
                            AutoReap::No
                        };
                        if reap == AutoReap::No {
                            ap.children.push(orphan.clone());
                        }
                        (true, reap)
                    } else {
                        (false, AutoReap::No)
                    }
                };
                if !handled {
                    // Adopter died after resolving (its ppid chain will
                    // be walked past by the next resolve_adopter call,
                    // zombies being skipped). Retry with a fresh resolve;
                    // no SIGCHLD is sent to a dead adopter.
                    continue;
                }
                if orphan_zombie {
                    if adopt_reap != AutoReap::No {
                        PROCESS_TABLE.lock().remove(&orphan_pid);
                        orphan_pidns.unregister(orphan_pid);
                        if adopt_reap == AutoReap::NoCldWait {
                            notify_child_exit(&adopter, orphan_pid);
                        }
                    } else {
                        notify_child_exit(&adopter, orphan_pid);
                    }
                    // Lost-wakeup compensation: the orphan's own exit
                    // already ran its CHILD_WAIT_QUEUE wake against its
                    // *old* ppid, so an adopter parked in wait4 would
                    // never be woken for this adopted zombie (or, when
                    // auto-reaped, to rescan and return ECHILD). Sweep
                    // its wait queues by pid (no process lock held here —
                    // wake_parked_for_pid takes SCHEDULER -> wait-queues
                    // with try_lock, AGENTS.md §1).
                    wake_parked_for_pid(adopter_pid);
                }
                break;
            }
            // No adopter (or retries exhausted): orphan keeps its dead
            // ppid (spec §2 edge case).
        }

        // Global PID 1 exiting is fatal (spec §5): deterministic halt
        // after the reparenting/teardown steps above. No lock is held
        // at this point. A non-global namespace init exits normally as
        // a zombie for its ancestor-namespace parent to reap.
        if dying_is_global_init {
            panic!("Attempted to kill init");
        }
    }

    // ── Parent notification ───────────────────────────────────────────────────
    // LOCK ORDER INVARIANT: process/PROCESS_TABLE locks must never be held at
    // the same time as SCHEDULER.  Resolve the parent Arc and signal it *before*
    // taking SCHEDULER, so we never cross with sys_wait4's ordering:
    //   sys_wait4:        parent.lock().process → child.process → PROCESS_TABLE
    //   exit (old/bad):   SCHEDULER → PROCESS_TABLE → parent.lock().process  ← AB-BA
    //   exit (fixed):     PROCESS_TABLE (brief) → parent.lock().process → SCHEDULER
    // Stale-ppid race: `ppid` was captured when this process was marked
    // Zombie, before the reparenting block and the fd/DRM teardown above
    // — a long window. If the parent dies inside it, the parent's own
    // exit drain adopts this (already-zombie) process at site (b): ppid
    // rewritten to the adopter, pushed there or auto-reaped by it, and
    // the adopter notified. Deciding from the captured ppid would act on
    // a DEAD parent's disposition — including table-removing a child
    // legitimately adopted by a `No` adopter and still waitable. So
    // re-read the CURRENT ppid under this process's lock (alone):
    //   - ppid changed ⇒ adoption already happened at site (b): it pushed
    //     (or auto-reaped) and queued the single SIGCHLD (none when the
    //     adopter Ignore-reaped). Skip BOTH removal and notification
    //     here — notifying again would queue a second SigInfo for the
    //     same death (the pending bit coalesces; the sigqueue does not).
    //   - ppid unchanged ⇒ decide under the parent lock, and act ONLY on
    //     a children position-hit in that same hold. Position miss ⇒ the
    //     zombie was already handled elsewhere (the parent's wait4
    //     reaped it, or its drain took the list — incl. the no-adopter
    //     edge, where the child keeps its dead ppid): skip both removal
    //     and notification rather than trusting a stale/dead parent.
    //     The hit gate also closes the residual race where adoption
    //     happens between the ppid re-read above and the parent lock:
    //     by then the dead parent's list is drained, so we miss + skip.
    let cur_ppid = if is_last_thread {
        old_proc.lock().ppid
    } else {
        0
    };
    let parent_arc: Option<alloc::sync::Arc<crate::sync::spinlock::SpinLock<Process>>> =
        if is_last_thread && cur_ppid != 0 {
            PROCESS_TABLE.lock().get(&cur_ppid).cloned()
            // PROCESS_TABLE lock dropped immediately at end of expression
        } else {
            None
        };

    // Parent notification, gated on the parent's SIGCHLD disposition
    // (Task 4, spec §3): the disposition read and the removal from the
    // parent's `children` happen in ONE parent-lock hold, mirroring
    // sys_wait4's zombie cleanup (proc.rs Phase C) — Arc-identity
    // position search, entry removed under the parent lock, then
    // PROCESS_TABLE entry removed after the parent lock is dropped
    // (nesting the table lock inside the parent lock would reverse
    // sys_getpgid's PROCESS_TABLE -> process order). Fully reaped ⇒
    // absent from PROCESS_TABLE ⇒ kill(pid, 0) ESRCH and /proc/<pid>
    // gone (procfs enumerates the table). No SCHEDULER held anywhere
    // here; notify_child_exit drops the parent lock before waking
    // pipe waiters.
    if let Some(ref p) = parent_arc {
        if cur_ppid == ppid {
            let (disposition, hit) = {
                let mut pp = p.lock();
                let disposition = parent_auto_reaps(&pp);
                let pos =
                    pp.children.iter().position(|c| Arc::ptr_eq(c, &old_proc));
                if disposition != AutoReap::No
                    && let Some(pos) = pos
                {
                    pp.children.remove(pos);
                }
                (disposition, pos.is_some())
            };
            if hit {
                match disposition {
                    AutoReap::No => notify_child_exit(p, child_pid),
                    AutoReap::Ignore => {
                        PROCESS_TABLE.lock().remove(&child_pid);
                        let dns = old_proc.lock().namespaces.pidns.clone();
                        dns.unregister(child_pid);
                    }
                    AutoReap::NoCldWait => {
                        PROCESS_TABLE.lock().remove(&child_pid);
                        let dns = old_proc.lock().namespaces.pidns.clone();
                        dns.unregister(child_pid);
                        notify_child_exit(p, child_pid);
                    }
                }
            }
        }
    }

    // ── DRM display restoration on last-thread exit ──────────────────────────
    // If this was the last thread of the process and the process was DRM master,
    // restore VT mode to text and keyboard mode to text before the scheduler runs.
    if is_last_thread {
        // Drop GLOBAL_DRM *before* touching the KMS backend. `set_scanout`
        // re-acquires GLOBAL_DRM to resolve the framebuffer, and SpinLock is
        // non-reentrant — holding both here is a same-CPU reentry panic.
        // It also violates the AGENTS.md lock order, which puts the backend
        // outside the device lock: GLOBAL_DRM -> GLOBAL_VIRTIO_GPU.
        let restore_scanout = {
            let mut dev = crate::drivers::drm::GLOBAL_DRM.lock();
            match dev.as_mut() {
                Some(device) if device.master_pid == Some(child_pid) => {
                    device.master_pid = None;
                    device.master_file = None;
                    // Restore VT mode to VT_AUTO (text mode)
                    crate::syscalls::fsio::CONSOLE_KD_MODE.store(0, core::sync::atomic::Ordering::SeqCst);
                    crate::syscalls::fsio::CONSOLE_KB_MODE.store(2, core::sync::atomic::Ordering::SeqCst);
                    crate::graphics::terminal::WRITER.lock().clear();
                    // SAFETY: set once at boot, read-only afterwards.
                    unsafe { crate::graphics::FRAMEBUFFER_INFO }.map(|fb| fb.address.0)
                }
                _ => None,
            }
        }; // GLOBAL_DRM released here
        if let Some(fb_phys) = restore_scanout {
            // Scrutinee fix (AGENTS §16.12; fs::sync_all fs/mod.rs:66):
            // clone the Arc out under a brief guard first. page_flip
            // re-takes GLOBAL_DRM -> GLOBAL_VIRTIO_GPU (kms.rs:108/126);
            // it must not run under the KMS_BACKEND guard.
            let backend = { crate::drivers::drm::kms::KMS_BACKEND.lock().clone() };
            if let Some(backend) = backend {
                backend.page_flip(fb_phys);
            }
        }
    }

    // ── Scheduler operations ─────────────────────────────────────────────────
    // Now take SCHEDULER. Inside this block we only touch the run queues
    // and the wait queues — never any process or PROCESS_TABLE locks.
    let _sched = SCHEDULER.lock();
    let next: Option<ThreadHandle>;

    {
        if is_last_thread {
            // No runqueue purge here (P3): the heap retain this replaced
            // was a no-op (heap provably empty, all pushes delegate to
            // RQS). Group-exit siblings were already classified+purged
            // by the `purge_threads_from_queues` call above
            // (Dead-class erased from RQS at wait.rs phase 3;
            // Boundary-class must stay linked to reach its user
            // boundary, AGENTS §8) -- a by-pid RQS sweep here would
            // break exactly that class split. Plain last-thread exit
            // has no live siblings by construction.
            let keep = |t: &ThreadHandle| -> bool {
                let Some(th) = t.try_lock() else { return true };
                let proc = th.process.clone();
                drop(th);
                proc.try_lock().map(|p| p.pid != child_pid).unwrap_or(true)
            };

            // Purge sibling threads from wait-queues
            KEYBOARD_WAIT_QUEUE.lock().retain(|t| keep(t));
            PIPE_WAIT_QUEUE.lock().retain(|t| keep(t));
            FUTEX_WAIT_QUEUE.lock().retain(|t| keep(t));
            INPUT_WAIT_QUEUE.lock().retain(|t| keep(t));
            // DRM syncobj waiters too. Leaving them queued would let a later
            // SYNCOBJ_SIGNAL re-enqueue a thread whose process is already
            // gone, dispatching it against a zombie process.
            SYNCOBJ_WAIT_QUEUE.lock().retain(|t| keep(t));
            VFORK_WAIT_QUEUE.lock().retain(|t| keep(t));

            if ppid != 0 || exit_tracer_pid != 0 {
                // Wake any thread from the parent that is blocked in
                // waitpid/wait4 — and likewise the ptrace tracer when the
                // dying process is a traced descendant of it (ppid is the
                // tracee there, not the tracer).
                let mut child_wait = CHILD_WAIT_QUEUE.lock();
                let mut kept = VecDeque::new();
                while let Some(t) = child_wait.pop_front() {
                    // try_lock BOTH levels: this runs under SCHEDULER +
                    // CHILD_WAIT_QUEUE; a blocking process.lock() here inverts
                    // §1 (process is innermost) and the old match arm for
                    // contention was unreachable behind the catch-all. On
                    // contention keep the entry for a later pass (same
                    // contract as the retains above). The Arc copy drops the
                    // Thread guard before the process probe.
                    let t_pid = match t.try_lock() {
                        Some(th) => {
                            let proc = th.process.clone();
                            drop(th);
                            proc.try_lock().map(|p| p.pid)
                        }
                        None => None,
                    };
                    match t_pid {
                        Some(t_pid) if t_pid == ppid || (exit_tracer_pid != 0 && t_pid == exit_tracer_pid) => {
                            // Claim-gated (see wake_pipe_waiters): only
                            // enqueue if still parked.
                            let claimed = {
                                let mut g = t.lock();
                                let c = g.pending_block.is_some();
                                if c {
                                    g.pending_block = None;
                                }
                                c
                            };
                            if claimed {
                                crate::sched::wake_to_local(&t, 4);
                            }
                        }
                         _ => {
                            // pid mismatch or lock contention -- keep in
                            // queue for a later pass.
                            kept.push_back(t);
                        }
                    }
                }
                *child_wait = kept;
                drop(child_wait); // ponytail: release BEFORE the CPUS loop below so we
                                  // hold wait-queues only with the established
                                  // SCHEDULER -> CPUS[k] order, never SCHEDULER ->
                                  // wait-queue -> CPUS[k].
                // Lost-wakeup: parent may have set ChildWait but not yet been
                // parked by timer_tick (still in CPUS[current].pending_block).
                // Check current slots directly and wake.
                for cpu_id in 0..crate::smp::MAX_CPUS {
                    // Clear-only (midpark idiom, cf. wake_midpark_cpus):
                    // the matched thread is still installed as current
                    // heading into sti;int 0x81. Clearing pending_block
                    // makes its yield handler treat the park as a
                    // voluntary yield: it saves stack_ptr and enqueues
                    // the thread exactly once. The previous take()+enqueue
                    // removed it from the slot before its frame was saved,
                    // so a later dispatch resumed a STALE stack_ptr
                    // (corrupted user registers -- pid6 arena crashes
                    // correlated with child-exit bursts).
                    let mut cpu_guard = crate::smp::CPUS[cpu_id].lock();
                    if let Some(cpu) = cpu_guard.as_mut() {
                        if let Some(t) = cpu.current.as_mut() {
                            let should_wake = t.lock().pending_block == Some(crate::tasks::PendingBlock::ChildWait)
                                && t.lock().process.try_lock().map(|p| p.pid == ppid).unwrap_or(false);
                            if should_wake {
                                t.lock().pending_block = None;
                            }
                        }
                    }
                }
            }
        }

        next = crate::sched::RQS[crate::smp::current_cpu_id() as usize].lock().pick_next();
    }

    // MUST stay explicit: arms below diverge (-> !), so a scope-end drop
    // would never run and the lock would stay held forever.
    drop(_sched);


    let (next_proc, next_stack_ptr) = match next {
        Some(ref t) => {
            let g = t.lock();
            let proc = g.process.clone();
            let sp = g.stack_ptr;
            drop(g);
            (Some(proc), Some(sp))
        }
        None => (None, None),
    };

    // Exec exited-barrier release (last safe point: robust walk +
    // ctid writes above are this thread's final old-AS touches).
    if was_purged {
        old_thread
            .lock()
            .purge_done
            .store(true, core::sync::atomic::Ordering::Release);
    }

    match &next_proc {
        Some(proc) => crate::smp::switch_to_process(proc),
        // F11 exit window: kernel CR3 load FIRST, then retire this
        // CPU's active-mm tracking (see switch_to_kernel_cr3). The
        // raw CR3 write alone left active_mm_cr3 naming the dying
        // mm until cpu_idle_loop_inner cleared it, so a shootdown
        // IPI in between could take the handler's active branch and
        // mark that mm's pcid_gen slot clean having flushed only
        // kernel PCID 0 -- the next NOFLUSH dispatch of the mm would
        // then reuse stale entries whose frames the completed
        // shootdown frees.
        None => {
            let _f = Current::irq_save();
            crate::smp::switch_to_kernel_cr3();
            Current::irq_restore(_f);
        }
    }

    // TEMP-DIAG (guard leak hunt): this funnel diverges via
    // switch_to_stack_and_iretq, abandoning the dying thread's
    // stack frames WITHOUT unwinding. Any FRAME_ALLOCATOR guard
    // live in those frames leaks forever (phase=5-but-held
    // signature, ffh_v38). Assert before the abandonment; the
    // panic names the acquisition site via holder_line.
    if crate::memory::FRAME_ALLOCATOR.is_locked_by_current_cpu() {
        panic!(
            "exit funnel with FRAME_ALLOCATOR held: holder_line={} holder_tid={} (guard would leak across stack switch)",
            crate::memory::FRAME_ALLOCATOR.holder_line(),
            crate::memory::FRAME_ALLOCATOR.holder_tid()
        );
    }

    // I1 abandoned-frame Arc-leak fix: every exit below DIVERGES
    // without unwinding this frame -- Ok arm via
    // switch_to_stack_and_iretq, framegate/STOPPED/None arms via
    // cpu_idle_loop, Err arm via the exit_signal recursion (whose
    // own funnel re-runs this block on this same stack). Function-
    // scope Arc locals not dropped by here would leak one ref each
    // per exit, pinning Thread.stack + Process (AS teardown in
    // Process::drop never runs; leakprobe +65536 buddy frames/exit).
    // Drop order: plain refs first, old_thread LAST via stash_dead
    // (its kernel stack is the executing stack -- dropping it here
    // would free the stack we stand on; finish_switch drops it
    // after the rsp switch). was_purged store above already read
    // old_thread; no arm below uses any of these locals again
    // (next_thread is inside `next`, not next_proc). No ST_DEAD
    // marking here (1943-47 rationale: teardown-complete point only;
    // the drain drops regardless of sched_state). Tail holds no
    // locks (_sched dropped above; FRAME asserted above) -- AGENTS §1.
    drop(old_proc);
    drop(siblings_to_kill);
    drop(next_proc);
    drop(parent_arc);
    // `exit_pidns` is not used below and this frame never unwinds
    // (every arm diverges): without this explicit drop one pidns Arc
    // leaks per thread exit.
    drop(exit_pidns);
    crate::smp::stash_dead(old_thread);

    match next_stack_ptr {
        Some(_ptr) => {
            let next_thread = next.unwrap();
            // Frame gate (exec-dispatch shape): this funnel popped
            // from SCHEDULER without the stack_ptr usability check
            // every smp.rs funnel applies. resume_frame_usable
            // covers stack_ptr==0 (never-dispatched sentinel),
            // unaligned / non-kernel sp, and bad CS/RIP/RSP/SS --
            // and carries its own rate-limited [framegate] log.
            // Never iretq (or deref, cf. the dsp_verbose probe
            // below) into such a frame: requeue + park exactly
            // like the STOPPED arm below, so cpu_idle_loop own
            // gate strands the thread instead of dispatching it.
            if !crate::smp::resume_frame_usable(&next_thread) {
                fault_stash_clear();
                crate::sched::rq_push(crate::smp::current_cpu_id() as usize, &next_thread, true);
                // F11 park window: kernel CR3 + active-mm retire
                // BEFORE sti (see switch_to_kernel_cr3). active_mm
                // here is next_proc's, installed by switch_to_process
                // above; this CPU is parking, not running it.
                {
                    let _f = Current::irq_save();
                    crate::smp::switch_to_kernel_cr3();
                    Current::irq_restore(_f);
                }
                crate::arch::x86_64::cpu::cli();
                // The requeued thread now has its own queue ref; this
                // frame diverges into idle without unwinding, so drop the
                // local handle explicitly (one Arc per park otherwise).
                drop(next_thread);
                crate::smp::cpu_idle_loop(crate::smp::current_cpu_id() as usize);
            }
            {
                let g = next_thread.lock();
                unsafe {
                    wrmsr(IA32_FS_BASE, g.fs_base);
                    wrmsr(IA32_KERNEL_GS_BASE, g.gs_base);
                    crate::smp::with_cpu_tss(|tss| set_rsp0(tss, g.kernel_stack_top));
                }
                crate::smp::with_cpu_state(|state| state.kernel_stack = g.kernel_stack_top);
                g.fpu_restore();
            }
            // Debug: check if can_deliver would return true by reading CS from frame
            // (gated: fires on every thread exit at desktop scale)
            #[cfg(feature = "diag")]
            if cfg!(feature = "dsp_verbose") {
                // F6: shape-gate the deref, and print after dropping the lock.
                let frame = {
                    let g = next_thread.lock();
                    let sp0 = g.stack_ptr;
                    if saved_frame_ptr_ok(sp0, g.kernel_stack_top) {
                        // SAFETY: saved_frame_ptr_ok requires sp0 to be a
                        // non-zero, 8-aligned kernel address inside this
                        // thread's kernel stack.
                        let ctx = unsafe { &*(sp0 as *const crate::tasks::CpuContext) };
                        Some((ctx.cs, ctx.rip, ctx.rsp, sp0))
                    } else {
                        None
                    }
                };
                if let Some((cs, rip, rsp, sp0)) = frame {
                    crate::dprintln!("[SIGCHK] frame.cs={:#x} rip={:#x} rsp={:#x} (user={}) stack_ptr={:#x} in_kernel={}",
                        cs, rip, rsp, (cs & 3) == 3, sp0, crate::smp::current_cpu_id());
                }
            }
            // Deliver pending signals BEFORE taking ownership via set_current_thread.
            // resume_with_signals returns the stack pointer to iretq into, or None
            // if the signal's default action is to terminate the thread.
            // Stash for fault-path demand paging (see fault_process).
            let resume_res = {
                let mut g = next_thread.lock();
                crate::tasks::resume_with_signals(&mut g)
            };
            match resume_res {
                Ok(sp) => {
                    // Keep IF=0 across installing `next_thread` and switching
                    // RSP off the exiting thread's stack: `set_current_thread`
                    // drops `CPUS[cpu]` and would otherwise restore IF=1 while
                    // RSP still points at the old stack, letting a timer tick
                    // save the old stack pointer into `next_thread.stack_ptr`
                    // ([framesave-bad]/[stackgate] rip=set_current_thread+0x126).
                    // `switch_to_stack_and_iretq` restores `next_thread`'s RFLAGS.
                    crate::arch::x86_64::cpu::cli();
                    set_current_thread(Some(next_thread));
                    crate::smp::assert_no_cpus_leak("exit_current_thread");
                    unsafe { switch_to_stack_and_iretq(sp) }
                }
                Err(STOPPED) => {
                    // The thread was stopped (SIGTSTP/SIGSTOP), not killed.
                    // Re-queue it so it keeps its saved frame and can be
                    // resumed by SIGCONT, then park this core.
                    //
                    // Treating this as termination would kill a merely-stopped
                    // process, and re-entering `exit_current_thread` would reap
                    // it out from under a parent about to `waitpid(WUNTRACED)`
                    // on it. Parking (rather than returning) matters because
                    // `pick_next` skips stopped threads, so there is nothing
                    // here to iretq into.
                    fault_stash_clear();
                    crate::sched::rq_push(crate::smp::current_cpu_id() as usize, &next_thread, true);
                    // F11 park window: kernel CR3 + active-mm retire
                    // BEFORE sti (see switch_to_kernel_cr3). active_mm
                    // here is next_proc's, installed by switch_to_process
                    // above; this CPU is parking, not running it.
                    {
                        let _f = Current::irq_save();
                        crate::smp::switch_to_kernel_cr3();
                        Current::irq_restore(_f);
                    }
                    crate::arch::x86_64::cpu::cli();
                    // Same abandoned-frame drop as the framegate arm: the
                    // requeued thread is owned by its run queue now.
                    drop(next_thread);
                    crate::smp::cpu_idle_loop(crate::smp::current_cpu_id() as usize);
                }
                Err(code) => {
                    // Signal delivery requested thread termination. The `Die`
                    // code is `128 + sig`; decode it so `wait4` reports
                    // WIFSIGNALED instead of WIFEXITED.
                    // ponytail: restore current first — the callee starts with
                    // current_thread().expect(), and current is None here.
                    // Hold IF=0 so a tick cannot save the exiting thread's RSP
                    // into `next_thread.stack_ptr` before exit switches away.
                    crate::arch::x86_64::cpu::cli();
                    set_current_thread(Some(next_thread));
                    // Exec-purged sibling (group exit marked it purge_killed):
                    // thread-only death. Passing -2 to exit_signal decoded to
                    // sig=-130 and recursed group-wide, tearing down a Process
                    // whose other threads were still running (smp.rs sites
                    // already special-case this).
                    if code == PURGE_KILLED {
                        exit_current_thread(128 + 9);
                    }
                    exit_signal(code - 128);
                }
            }
        }
        _ => {
            // No runnable thread right now.  Rather than halting this CPU
            // permanently (which would mean CPU 0 can never run another
            // process after the last one exits), enter the same idle loop
            // used by APs.  The BSP will pick up the next thread pushed to
            // SCHEDULER by a fork/exec syscall or an unblocked waiter.
            //
            // Switch back to the kernel CR3 first so that we're not running
            // on a user address space that is about to be freed -- and
            // retire this CPU's active-mm tracking with it (F11 exit
            // window: kernel CR3 FIRST, then active bit + active_mm_cr3,
            // BEFORE sti; see switch_to_kernel_cr3). The None arm above
            // already ran this; it is idempotent, and repeating it here
            // keeps the window closed on every path into cpu_idle_loop.
            {
                let _f = Current::irq_save();
                crate::smp::switch_to_kernel_cr3();
                Current::irq_restore(_f);
            }
            crate::arch::x86_64::cpu::sti();
            // Print the "idle" transition only occasionally: under low-frequency
            // schedulers the old unconditional print made `cargo run -p tools
            // -- run` scroll faster than any single QEMU window refresh.
            let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed);
            static LAST_IDLE_PRINT: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            let last = LAST_IDLE_PRINT.load(core::sync::atomic::Ordering::Relaxed);
            if last == 0 || now.saturating_sub(last) >= 10_000 {
                LAST_IDLE_PRINT.store(now, core::sync::atomic::Ordering::Relaxed);
                crate::tprintln!("CPU{}: no runnable thread, entering idle loop",
                    crate::smp::current_cpu_id());
            }
            let my_id = crate::smp::current_cpu_id() as usize;
            crate::smp::cpu_idle_loop(my_id)
        }
    }
}

pub fn fxsave_scratch() {
    crate::smp::with_cpu_state(|st| {
        // SAFETY: st.fpu_scratch is a 16B-aligned 512B FXSAVE buffer owned
        // exclusively by this CPU while running here.
        unsafe {
            crate::arch::x86_64::cpu::fxsave(core::ptr::addr_of!(st.fpu_scratch) as u64);
        }
    });
}
pub fn fxrstor_scratch() {
    crate::smp::with_cpu_state_ref(|st| {
        // SAFETY: as fxsave_scratch.
        unsafe {
            crate::arch::x86_64::cpu::fxrstor(core::ptr::addr_of!(st.fpu_scratch) as u64);
        }
    });
}


/// Move every parked thread belonging to `pid` from the wait queues back onto
/// the run queue.
///
/// Used when a stopped process is continued (`SIGCONT`): the thread that
/// stopped itself inside a tty read is asleep in a wait queue, and nothing
/// else would ever dispatch it again.
///
/// Lock order: SCHEDULER -> wait-queue, the established order.
pub fn wake_parked_for_pid(pid: u64) {
    let _sched = SCHEDULER.lock();
    // Advance the job-control wake sequence before sweeping: a thread that
    // has tested its stop predicate but not yet enqueued on a wait queue
    // observes this in the park branch's register-then-recheck instead of
    // sleeping through the wake (the sweep below only walks queued threads).
    JOB_CONTROL_SEQ.fetch_add(1, Ordering::Relaxed);

    let sweep = |wq: &'static SpinLock<VecDeque<ThreadHandle>>| {
        let mut q = wq.lock();
        let mut kept = VecDeque::with_capacity(q.len());
        while let Some(t) = q.pop_front() {
            let t_pid = t.lock().process.lock().pid;
            match t_pid {
                t_pid if t_pid == pid => {
                    // Claim-gated (see wake_pipe_waiters): only enqueue
                    // if still parked; a running thread lingering in
                    // the queue until self-removal must not re-enqueue.
                    let claimed = {
                        let mut g = t.lock();
                        let c = g.pending_block.is_some();
                        if c {
                            g.pending_block = None;
                        }
                        c
                    };
                    if claimed {
                        crate::sched::wake_to_local(&t, 4);
                    }
                }
                 _ => {
                    kept.push_back(t);
                }
            }
        }
        *q = kept;
    };

    sweep(&CHILD_WAIT_QUEUE);
    sweep(&PIPE_WAIT_QUEUE);
    sweep(&FUTEX_WAIT_QUEUE);
    sweep(&INPUT_WAIT_QUEUE);
    sweep(&KEYBOARD_WAIT_QUEUE);
    sweep(&SYNCOBJ_WAIT_QUEUE);
    // Clear a waiter of `pid` still installed as a CPU's `current` (park
    // reason set, wait-queue push not done): the sweeps above cannot see it,
    // and a ptrace stop / SIGCONT that lands in that window would otherwise
    // be lost forever.
    crate::tasks::wake_midpark_cpus_for_pid(pid);
}

pub fn can_deliver(frame_ptr: u64) -> bool {
    // Use the CpuContext frame abstraction instead of a bare pointer add(16)
    // magic offset so that this check stays correct if the frame layout changes.
    if !kernel_ptr_ok(frame_ptr) || frame_ptr & 7 != 0 {
        return false;
    }
    let ctx = unsafe { &*(frame_ptr as *const CpuContext) };
    ctx.cs == USER_CODE_SELECTOR as u64
}

/// Returns a mutable reference to the `CpuContext` frame saved on the kernel
/// stack at `stack_ptr`.  This is the **authoritative** CPU context for the
/// thread; modifying it changes the values restored by `switch_to_stack_and_iretq`.
///
/// # Safety
/// `stack_ptr` must be a valid, 8-byte-aligned kernel address pointing to a
/// complete `CpuContext` frame (i.e. built by the interrupt stub).
#[inline]
pub unsafe fn context_from_stack<'a>(stack_ptr: u64) -> &'a mut CpuContext {
    unsafe { &mut *(stack_ptr as *mut CpuContext) }
}

/// True if `p` is a canonical high-half kernel address. Deliberately broader
/// than the kernel heap window: the initial thread is legitimately interrupted
/// on the boot stack before it switches to its heap-allocated ring-0 stack, so
/// frame/stack pointers can briefly point outside the heap without corruption.
fn kernel_ptr_ok(p: u64) -> bool {
    p >= 0xffff_8000_0000_0000
}

fn thread_in_frame_ok(t: &Thread) -> bool {
    // User frames have a 20-word layout (CS offset +16 == 0x23).
    // Kernel-mode interrupt frames are only 18 words (no RSP/SS push because
    // there is no privilege transition).  Reading word +18 or +19 on a kernel
    // frame reads past the interrupt-pushed data into whatever was on the stack
    // before — this caused the previous version to invoke UB.
    //
    // Fix: read CS from offset +16 first (valid for both frame types), then
    // only read RSP/SS for user frames.
    if !kernel_ptr_ok(t.stack_ptr) || t.stack_ptr & 7 != 0 {
        return false;
    }
    // SAFETY: stack_ptr is a valid, aligned kernel address per the check above.
    let ctx = unsafe { &*(t.stack_ptr as *const CpuContext) };
    match ctx.cs {
        cs if cs == USER_CODE_SELECTOR as u64 => {
            // Full user frame: validate RIP, RSP and SS.
            ctx.rip != 0
                && ctx.rsp < 0x0000_8000_0000_0000
                && ctx.ss == USER_DATA_SELECTOR as u64
        }
        0x8 => {
            // Kernel-mode interrupt frame: only RIP is architectural.
            // RSP and SS were NOT pushed by the CPU (no ring change).
            ctx.rip != 0
        }
        _ => false,
    }
}

/// Shape gate for dereferencing `Thread.stack_ptr` in a diagnostic path:
/// non-zero, 8-aligned, canonical high-half kernel address, and inside the
/// thread's own kernel-stack allocation.
///
/// `stack_ptr` points at the `rax` slot of the saved `CpuContext` at the top
/// of the thread's kernel stack (AGENTS §4). Diagnostics must never trust it:
/// a single corrupted field turns a diagnostic into a nested fault, and an
/// NMI/panic dump is exactly where the corruption is discovered. This gate
/// supplies the argument `context_from_stack` requires; callers still write
/// the usual SAFETY comment for the read itself.
///
/// Deliberately strict: a thread still executing on the boot stack before its
/// first switch to its heap-allocated kernel stack is reported as "no frame"
/// (diag-only false negative, never a fault).
pub fn saved_frame_ptr_ok(sp: u64, kernel_stack_top: u64) -> bool {
    if sp == 0 || sp & 7 != 0 || !kernel_ptr_ok(sp) {
        return false;
    }
    let total = (KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64;
    kernel_stack_top >= total && sp >= kernel_stack_top - total && sp < kernel_stack_top
}

static INV_VIOLATED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

// TEMP-DIAG BADRIP hunt (iret-to-SCHEDULER panic): kernel .text bounds.
//
// The live bound is `KTEXT_BOUNDS`, derived at boot from the kernel's own
// linker-provided `.text` symbols (see `init_ktext_bounds`), because a
// hand-maintained constant silently rots: .text grew from 0x1425a4 to
// 0x1653cf when the module loader landed, overran the old window by ~21 KiB,
// and every thread preempted in the new code panicked with
// `BADRIP ... would iretq to data 0xffffffff80165186` -- an address that was
// perfectly valid kernel text. AGENTS.md §16.3 predicted exactly this and
// noted that "nothing enforces it". Now it is enforced by measurement.
//
// The pre-init fallback in `ktext_bounds()` reads the same linker symbols
// directly, so there is no hand-maintained constant left to go stale. (The
// previous fallback, 0xffffffff80166000, was ~2.9 MiB short of the real text
// end 0xffffffff804468c6 and would have rejected valid kernel RIPs if
// derivation had ever failed.)

// Live end of kernel `.text`, supplied by the linker.
//
// `kernel.ld` emits `__kernel_text_start` / `__kernel_text_end` around `.text`.
// Using the linker's answer rather than a Rust constant means the bound cannot
// go stale when code is added -- which is exactly how the previous constant
// broke (see the note above).
//
// Plain `//`, not `///`: extern blocks cannot carry doc comments, so the `///`
// form attached to nothing and warned as an unused doc comment.
unsafe extern "C" {
    static __kernel_text_start: u8;
    static __kernel_text_end: u8;
}

/// `[__kernel_text_start, __kernel_text_end)` — the linker-measured `.text`.
///
/// Read once into a static so the dispatch path does not take a symbol address
/// on every check, and so the values can be logged at boot.
pub static KTEXT_BOUNDS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Read the linker's `.text` bounds.
///
/// The end is sign-extended back from 32 bits. `code-model=kernel` addresses
/// are all in the top 2 GiB, so `0xffffffff801656af` truncates to `0x801656af`
/// -- and comparing a full-width RIP against that truncated bound rejects every
/// valid address. That bug shipped for one run and produced exactly the
/// symptom it was meant to detect (BADRIP on a good address), so the conversion
/// is spelled out rather than left implicit.
///
/// # Safety
/// Must be called once during single-threaded boot, before any dispatch.
pub unsafe fn init_ktext_bounds() -> (u64, u64) {
    let start = core::ptr::addr_of!(__kernel_text_start) as u64;
    let end = core::ptr::addr_of!(__kernel_text_end) as u64;
    let end32 = (end & 0xffff_ffff) as u32;
    let end_sext = end32 as i32 as i64 as u64;
    KTEXT_BOUNDS.store((start << 32) | (end_sext & 0xffff_ffff), Ordering::Relaxed);
    (start, end)
}

/// `(start, end)` of kernel `.text`, falling back to the linker symbols
/// directly if [`init_ktext_bounds`] has not run.
pub fn ktext_bounds() -> (u64, u64) {
    let packed = KTEXT_BOUNDS.load(Ordering::Relaxed);
    if packed == 0 {
        // Fallback for the window before `init_ktext_bounds` runs (very early
        // dispatch) and if derivation is ever skipped. Reading the linker
        // symbols at runtime is always accurate; a hand-maintained constant
        // is not (the old one was ~2.9 MiB stale).
        // SAFETY: `addr_of!` only forms the address of the extern symbols
        // (link-time addresses in the kernel image); it reads no memory.
        let start = core::ptr::addr_of!(__kernel_text_start) as u64;
        let end = core::ptr::addr_of!(__kernel_text_end) as u64;
        return (start, end);
    }
    // Sign-extend BOTH halves: they are code-model=kernel addresses whose
    // top 32 bits are all ones. Packing kept only the low 32 bits, so a plain
    // `packed >> 32` yields 0x8000_0000 -- and the resulting window
    // [0x8000_0000, end) then accepted HHDM pointers and stack sentinels as
    // "kernel text", silently defeating the BADRIP check (AGENTS.md §16.3).
    let start = ((packed >> 32) as u32) as i32 as i64 as u64;
    let end32 = (packed & 0xffff_ffff) as u32;
    // Sign-extend, matching init_ktext_bounds. Must not be dropped: without it
    // `end` is 0x8016_56af and no real RIP ever compares less than it.
    let end = end32 as i32 as i64 as u64;
    (start, end)
}

// Loadable-module window (docs/module-system.md §4). Kept as a SEPARATE range
// from the kernel-text bound rather than widening it: widening would make this
// check accept a genuine wild pointer into kernel *data*, which is exactly the
// corruption this diagnostic exists to catch. Two ranges, two meanings.
//
// `0xffffffffa0000000` was chosen in the design doc so the window is inside the
// `code-model=kernel` sign-extendable range (every 32S relocation must encode
// its own address) and outside HHDM's covered range (so a module address is
// never ambiguous with a physical address). Verified here: the heap is
// 0xFFFF_9000_0000_0000, MMIO is 0xFFFF_A000_0000_0000, HHDM starts at
// 0xFFFF_8000_0000_0000 -- all in the upper half, none of which can overlap a
// 0xffffffffa... address.
const MODULE_START: u64 = 0xffffffffa0000000;
const MODULE_END: u64 = 0xffffffffa4000000; // window + 64 MiB

/// True if `rip` is a plausible kernel-mode code address: kernel `.text`, or a
/// loaded module's text within the module window.
///
/// Both BADRIP call sites share this so the two checks cannot drift. Note the
/// module window is accepted *unconditionally* -- no module is loaded yet, so
/// there is no slot table to consult, and an empty window simply contains no
/// valid thread RIP. Tighten this if a slot allocator lands: an unloaded
/// window should ideally be rejected rather than trusted.
fn kernel_text_rip_ok(rip: u64) -> bool {
    let (start, end) = ktext_bounds();
    (rip >= start && rip < end) || (rip >= MODULE_START && rip < MODULE_END)
}

pub fn check_thread(t: &Thread, at: &str) {
    // A kernel-mode resume frame must point into .text. A data address here
    // (e.g. &SCHEDULER from stale stack garbage) faults identically at iretq
    // microseconds later with far less context — catch it here instead.
    // User frames (cs=0x23) carry user RIPs and are exempt.
    if kernel_ptr_ok(t.stack_ptr) && t.stack_ptr & 7 == 0 {
        let ctx = unsafe { &*(t.stack_ptr as *const CpuContext) };
        if ctx.cs == 8 && !kernel_text_rip_ok(ctx.rip) {
            crate::dprintln!("BADRIP[{}]: tid={} stack={:#x} rip={:#x} (not kernel .text or module window)",
                at, t.id, t.stack_ptr, ctx.rip);
            panic!("BADRIP[{}]: tid={} would iretq to data {:#x}", at, t.id, ctx.rip);
        }
    }
    let rawproc = unsafe { core::ptr::read_volatile(&t.process as *const _ as *const u64) };
    // `stack_ptr == 0` is the documented sentinel for "registered as `current`
    // but never dispatched yet" (see `register_exec_thread`). It is not a
    // corruption signal: the pop paths check for it explicitly right after
    // this call. Reporting it as `bad` made every legitimately-parked initial
    // thread trip the diagnostic during boot.
    let bad = rawproc == 0
        || !kernel_ptr_ok(rawproc)
        || !kernel_ptr_ok(t.kernel_stack_top)
        || (t.stack_ptr != 0 && !thread_in_frame_ok(t));
    if bad && !INV_VIOLATED.load(core::sync::atomic::Ordering::Relaxed) {
        INV_VIOLATED.store(true, core::sync::atomic::Ordering::Relaxed);
        // The diagnostic must not assume `stack_ptr` is readable: `bad` is also
        // set when stack_ptr is 0 (thread registered but not yet dispatched) or
        // otherwise outside the kernel range. Dereferencing it here turned a
        // benign invariant report into a page fault at cr2=0x80 (CpuContext.cs
        // is at offset 0x80, so a null stack_ptr read address 0x80).
        let (cs, rip) = if kernel_ptr_ok(t.stack_ptr) && t.stack_ptr & 7 == 0 {
            let ctx = unsafe { &*(t.stack_ptr as *const CpuContext) };
            (ctx.cs, ctx.rip)
        } else {
            (u64::MAX, u64::MAX)
        };
        crate::dprintln!("INV1[{}]: id={} thread={:#x} rawproc={:#x} stack={:#x} kstack={:#x} sstack={:#x} cs={:#x} rip={:#x}",
            at, t.id, &t as *const _ as u64, rawproc, t.stack_ptr, t.kernel_stack_top, t.syscall_stack_top,
            cs, rip);
        // ponytail: don't panic in production, allow ls to proceed and return to shell
        INV_VIOLATED.store(false, core::sync::atomic::Ordering::Relaxed);
        return;
    }
}

/// Synchronously terminate on a newly-fatal signal, mirroring what
/// deliver_pending() would do at the next user boundary.
///
/// Linux checks pending-unblocked signals before the raising syscall
/// returns; glibc abort() depends on it (unblock SIGABRT → raise → must
/// die, never fall through to its hlt trap). Our tick/context-switch
/// delivery can miss tight sequences entirely (no tick fires between the
/// unblock and the trap), so queue/unblock sites call this to die
/// immediately when the signal is fatal under SIG_DFL. Custom-handler,
/// ignored, and still-masked signals are left for the normal tick path.
/// Only ever targets the calling thread itself; cross-process kills rely
/// on the tick path as before.
/// Linux SIG_DFL dispositions that never terminate: ignore-by-default
/// (CHLD, URG, WINCH, IO) plus job-control stop/continue (STOP, TSTP, CONT),
/// which suspend or resume but never kill. Everything else with SIG_DFL is
/// fatal (128+sig). Single source of truth for both delivery paths.
pub fn sig_default_nonfatal(sig: i32) -> bool {
    matches!(
        sig,
        SIGCHLD
            | SIGURG
            | SIGWINCH
            | SIGIO
            | SIGCONT
            | SIGSTOP
            | SIGTSTP
            | SIGTTIN
            | SIGTTOU
    )
}

/// Linux `_NSIG` on x86-64: the highest valid signal number. Real-time
/// signals occupy 32..=64 (glibc reserves 32 `SIGCANCEL` and 33
/// `SIGSETXID`; `SIGRTMIN` is 34). Every send/mask/disposition bound in
/// the kernel is `1..=NSIG` (0 stays valid only for the kill existence
/// probe), matching Linux `valid_signal()`.
pub const NSIG: i32 = 64;

/// Width of `Process.sigactions`: slot `signo - 1` for every signal
/// 1..=NSIG, plus one unused padding slot. `sigactions[sig - 1]` is the
/// only indexing convention (Linux's `action[sig-1]`); the padding slot
/// is never read by a signal number.
pub const NSIG_SLOTS: usize = NSIG as usize + 1;

/// Mask bits of the two signals that can never be blocked (Linux
/// `sig_kernel_only`): SIGKILL and SIGSTOP. Every mask store filters
/// them out (`set_current_blocked` semantics) and every delivery gate
/// treats them as unblocked even if a mask somehow carries them.
pub const SIG_KILLSTOP_MASK: u64 = (1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1));

pub fn check_fatal_signal(sig: i32) {
    // Every valid signal (RT included) has a disposition slot.
    if sig < 1 || sig > NSIG {
        return;
    }
    // Never fatal under SIG_DFL (mirrors deliver_pending).
    if sig_default_nonfatal(sig) {
        return;
    }
    let t = match current_thread() {
        Some(t) => t,
        None => return,
    };
    let (handler, masked, pending, init) = {
        let (proc, tmask, tpending) = {
            let g = t.lock();
            (g.process.clone(), g.sigmask, g.pending)
        };
        let p = proc.lock();
        (
            p.sigactions[(sig - 1) as usize].sa_handler,
            tmask,
            (tpending | p.pending) & (1u64 << (sig - 1)),
            is_init_process(&p),
        )
    };
    if handler != crate::arch::x86_64::abi::SIG_DFL {
        return; // custom handler or SIG_IGN: tick path handles it
    }
    // PID-1 protection (spec §4): handler is SIG_DFL here (the check
    // above returned otherwise), so a namespace init never dies from
    // the synchronous self-check either — SIGKILL included: a self-send
    // comes from its own namespace, never an ancestor. The pending bit
    // stays queued and deliver_pending's guard drops it at the user
    // boundary. SIGCHLD/SIGCONT already returned via
    // sig_default_nonfatal; the explicit excludes keep the rule visible.
    if init && sig != SIGCHLD && sig != SIGCONT {
        return;
    }
    if masked & (1u64 << (sig - 1)) != 0 && sig != SIGKILL && sig != SIGSTOP {
        return; // still blocked: stays queued (KILL/STOP are never blockable)
    }
    if pending == 0 {
        return;
    }
    // AGENTS §16.16: exit_signal diverges without unwinding this frame.
    // `t` is the current-thread handle cloned above; the CPU's current slot
    // still owns the thread, so drop the local instead of leaking one
    // Thread ref (which would pin its Process and address space forever).
    drop(t);
    exit_signal(sig);
}

/// check_fatal_signal() for every signal (call after sigprocmask changes
/// the mask — unblocking may release a queued fatal signal).
pub fn check_any_fatal() {
    for sig in 1..=NSIG {
        check_fatal_signal(sig);
    }
}

/// Unmasked pending signals of the current thread: `(thread | process) & !sigmask`.
/// The one ready-set idiom (cf. `signal.rs` delivery paths), factored out for
/// park-side interrupt checks (`wait.rs:block_current_thread`), `sys_futex`
/// post-wake EINTR, and `epoll_wait`'s post-park check. Thread lock is dropped
/// before the process lock (expression-scoped temp), per AGENTS §1.
pub fn signal_ready() -> u64 {
    let Some(t) = current_thread() else { return 0 };
    let (tpend, mask, proc) = {
        let g = t.lock();
        (g.pending, g.sigmask, g.process.clone())
    };
    // SIGKILL/SIGSTOP always interrupt: they are never blockable.
    (tpend | proc.lock().pending) & (!mask | SIG_KILLSTOP_MASK)
}

/// Deliver a pending unmasked custom-handler signal synchronously on syscall
/// exit (e.g. `kill(getpid(), sig)`), using the saved user RIP/RSP/RFLAGS in
/// `CpuState` and `deliver_pending` + `switch_to_stack_and_iretq`.
pub fn deliver_self_signal_sync(ret_val: u64) {
    // Only safe when CpuState still holds THIS thread's user context (the
    // syscall-exit path restores it under cli). Preemptible callers must
    // use deliver_self_signal_sync_at with the entry snapshot.
    let (user_rsp, user_rip, user_rflags) = crate::smp::with_cpu_state_ref(|s| {
        (s.user_stack, s.user_rip, s.user_rflags)
    });
    deliver_self_signal_sync_at(ret_val, user_rip, user_rsp, user_rflags)
}

/// `deliver_self_signal_sync` with an explicit user context (rip, rsp,
/// rflags), for callers that run with interrupts enabled and therefore
/// cannot trust the per-CPU `CpuState` (another thread's syscall on this
/// CPU may have overwritten it).
pub fn deliver_self_signal_sync_at(
    ret_val: u64,
    user_rip: u64,
    user_rsp: u64,
    user_rflags: u64,
) {
    let t = match current_thread() {
        Some(t) => t,
        None => return,
    };
    let has_custom = {
        let (proc, tmask, tpending) = {
            let g = t.lock();
            (g.process.clone(), g.sigmask, g.pending)
        };
        let p = proc.lock();
        let ready = (tpending | p.pending) & !tmask;
        if ready == 0 {
            false
        } else {
            let sig = ready.trailing_zeros() as usize;
            let h = p.sigactions[sig].sa_handler;
            h != crate::arch::x86_64::abi::SIG_DFL && h != crate::arch::x86_64::abi::SIG_IGN
        }
    };
    if !has_custom {
        return;
    }
    if user_rip == 0 || user_rsp == 0 {
        return;
    }
    // Alt-stack pre-fault, BEFORE the thread lock below: delivery builds
    // the signal frame under that lock, where a demand fault would
    // self-deadlock, so a SA_ONSTACK frame requires its pages already
    // mapped+writable. No scheduler/thread/mm lock is held here, so this
    // is a legal point to fault. Best-effort: a failure leaves delivery
    // to fall back as before (a no-op unless a SA_ONSTACK handler is
    // pending and the alt stack is enabled).
    prefault_altstack_for_delivery(&t, user_rsp);
    // Build a 20-u64 CpuContext + iretq frame on the heap-allocated scratch
    // (or kernel stack) — 160 bytes. GPR slots come from the entry snapshot
    // (slot order [rax,rbx,rcx,rdx,rsi,rdi,rbp,r8..r15]); the previous code
    // zeroed them all and put ret_val in slot 14 (r15), so rt_sigreturn
    // restored rbp/rbx/r12-r15 as 0 and the interrupted function faulted at
    // its `leave`.
    let mut frame = [0u64; 20];
    frame[0..15].copy_from_slice(&t.lock().syscall_user_regs);
    frame[0] = ret_val; // rax — the syscall return value at the interruption point
    frame[15] = user_rip;
    frame[16] = crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64;
    frame[17] = user_rflags;
    frame[18] = user_rsp;
    frame[19] = crate::arch::x86_64::gdt::USER_DATA_SELECTOR as u64;
    let frame_ptr = frame.as_mut_ptr() as u64;
    let delivered = {
        let mut g = t.lock();
        // deliver_pending snapshots uc_fpu from the thread's fpu buffer,
        // but on this path the buffer still holds dispatch-time state
        // while the live CPU holds this thread's current (user-modified)
        // FP state — refresh the buffer from the CPU first. Harmless if
        // delivery then declines: the buffer matches the live registers
        // either way.
        g.fpu_save();
        deliver_pending(&mut g, frame_ptr)
    };
    if let Delivery::Handled = delivered {
        crate::arch::x86_64::cpu::cli();
        set_current_thread(Some(t));
        unsafe { switch_to_stack_and_iretq(frame_ptr) }
    }
}

pub fn deliver_pending(current: &mut Thread, frame_ptr: u64) -> Delivery {
    // ── PID-1 delivery guard, pre-pass (spec §4) ─────────────────────
    // Delivery has no sender argument, but every queued signal carries
    // its sender's global pid in `SigInfo.pid` (sys_kill/tgkill record
    // `my_pid`). For a SIG_DFL SIGKILL/SIGSTOP aimed at a namespace
    // init, resolve that sender's pid namespace here — with every
    // process lock dropped first (TABLE brief → sender alone, §1) — so
    // the guard below can re-apply the send-site rule at delivery:
    // ancestor-sent 9/19 still kills/stops the init (probe case 5b),
    // same-namespace 9/19 queued via an unguarded path is dropped.
    // The verdict is keyed by sig; the application point re-checks
    // is-init/handler under the lock and fails closed for 9/19 if the
    // lowest ready sig changed in between.
    let init_sender_permitted: Option<(i32, bool)> = {
        let process = current.process.clone();
        // try_lock (tick context, v99 FF deadlock): the interrupted
        // syscall frame may hold proc.lock on this CPU; defer
        // delivery to the next tick instead of self-deadlocking.
        let Some(p) = process.try_lock() else {
            return Delivery::None;
        };
        // KILL/STOP are exempt from the mask: never blockable.
        let ready0 = (current.pending | p.pending) & (!current.sigmask | SIG_KILLSTOP_MASK);
        if ready0 == 0 {
            None
        } else {
            let sig0 = ready0.trailing_zeros() as i32 + 1;
            drop(p);
            // Shared resolution (init/handler re-checked inside): the
            // syscall-boundary path in apply_pending_signals_sync uses
            // the same helper, so the two boundaries cannot diverge.
            init_delivery_verdict(current, sig0).map(|v| (sig0, v))
        }
    };
    let process = current.process.clone();
    // try_lock: see init pre-pass above (tick-context deferral).
    let Some(mut p) = process.try_lock() else {
        return Delivery::None;
    };
    let ready = current.pending | p.pending;
    // KILL/STOP are exempt from the mask: never blockable.
    let ready = ready & (!current.sigmask | SIG_KILLSTOP_MASK);
    if ready == 0 {
        return Delivery::None;
    }
    // ptrace: a traced process stops on any pending signal (except SIGKILL /
    // SIGCONT) instead of delivering it. We cannot wake the tracer here —
    // this path runs with SCHEDULER held — which mirrors job-control stops,
    // whose parent wake is done by sys_kill (the sender). The stop itself is
    // what matters: waitpid(WUNTRACED) reports it, and PTRACE_CONT resumes.
    if p.tracer_pid != 0 {
        let ptrace_res = ptrace_trap(current, &mut *p);
        if ptrace_res.is_some() {
            p.ptrace_thread = None; // stamped by ptrace_stop with the handle
            return Delivery::Stopped;
        }
    }
    let sig = ready.trailing_zeros() as i32 + 1;
    let action = p.sigactions[(sig - 1) as usize];
    // ponytail: queue is readable source of truth; bitmask is fast check. Pop queued info if present.
    let mut queued: Option<SigInfo> = None;
    if let Some(pos) = current.sigqueue.iter().position(|i| i.signo == sig) {
        queued = Some(current.sigqueue.remove(pos).unwrap());
    } else if let Some(pos) = p.sigqueue.iter().position(|i| i.signo == sig) {
        queued = Some(p.sigqueue.remove(pos).unwrap());
    }
    let p_cr3 = p.cr3;
    let p = &mut *p;
    
    // Helper to clear the signal bit
    let clear_signal_bit = |current: &mut Thread, proc: &mut Process| {
        if queued.is_some() {
            let still = current.sigqueue.iter().any(|i| i.signo == sig) || proc.sigqueue.iter().any(|i| i.signo == sig);
            if !still {
                current.pending &= !(1u64 << (sig - 1));
                proc.pending &= !(1u64 << (sig - 1));
            }
        } else {
            current.pending &= !(1u64 << (sig - 1));
            proc.pending &= !(1u64 << (sig - 1));
        }
    };

    // PID-1 delivery guard (spec §4), applied before any Die/Stopped is
    // produced (AGENTS.md §8): a namespace init with SIG_DFL for this
    // signal drops it — SIGCHLD/SIGCONT exempt, and SIGKILL/SIGSTOP
    // exempt only when the pre-pass proved an ancestor-namespace sender
    // (keyed match on sig; a changed lowest-ready sig fails closed).
    // SIG_IGN never reaches here (its own arm below ignores), and a
    // custom handler is real delivery, which the send site already
    // authorised. The pending bit is cleared so the signal does not
    // re-fire on every subsequent dispatch.
    if is_init_process(p)
        && action.sa_handler == SIG_DFL
        && sig != SIGCHLD
        && sig != SIGCONT
    {
        let ancestor_permitted = (sig == SIGKILL || sig == SIGSTOP)
            && matches!(init_sender_permitted, Some((gsig, true)) if gsig == sig);
        if !ancestor_permitted {
            clear_signal_bit(current, p);
            return Delivery::None;
        }
    }

    match action.sa_handler {
        0 => {
            if sig_default_nonfatal(sig) {
                // Job control stop signals: stop the process instead of ignoring
                if sig == SIGTSTP || sig == SIGSTOP || sig == SIGTTIN || sig == SIGTTOU {
                    clear_signal_bit(current, p);
                    // Stop the process: mark as stopped and remove from run queue
                    p.status = ProcessStatus::Stopped;
                    p.stopped.store(true, core::sync::atomic::Ordering::Release);
                    // Save the stop signal for waitpid
                    p.stop_signal = sig;
                    return Delivery::Stopped;
                }
                // SIGCONT resumes a stopped process
                if sig == SIGCONT {
                    if p.stopped.load(core::sync::atomic::Ordering::Acquire) {
                        p.status = ProcessStatus::Running;
                        p.stopped.store(false, core::sync::atomic::Ordering::Release);
                        p.stop_signal = 0;
                        p.continued = true; // Mark as continued for waitpid(WCONTINUED)
                        // Process stays in run queue; scheduler will pick it up now that it's not stopped
                    }
                    clear_signal_bit(current, p);
                    return Delivery::None;
                }
                clear_signal_bit(current, p);
                return Delivery::None; // ignored / unsupported
            }
            return Delivery::Die(128 + sig);
        }
        1 => {
            clear_signal_bit(current, p);
            Delivery::None // SIG_IGN
        }
        handler => {
            // Use CpuContext abstraction instead of raw pointer arithmetic.
            // SAFETY: frame_ptr is a valid kernel stack address holding a CpuContext
            // (validated by can_deliver() before this function is called).
            let ctx = unsafe { context_from_stack(frame_ptr) };
            // Linux get_sigframe(): the redzone comes off the interrupted
            // sp before the alternate-stack decision, while "already on the
            // alternate stack" is judged from the interrupted sp itself.
            let user_rsp = ctx.rsp.saturating_sub(128);

            // Alternate signal stack (sigaltstack(2) + SA_ONSTACK): run the
            // handler on the top of the enabled alternate stack unless this
            // delivery is already nested on it (sas_ss_flags != 0). An
            // SS_AUTODISARM stack reads as disarmed here and is reset after
            // delivery, so nested signals do not reuse the handler's frame.
            let alt = current.alt_stack;
            let nested_altstack = crate::tasks::on_sig_stack(&alt, ctx.rsp);
            let mut entering_altstack = false;
            let mut frame_base = user_rsp;
            #[cfg(feature = "diag")]
            crate::dprintln!(
                "[altstack] flags={:#x} onstack={} sasp={:#x} sasz={:#x} ssflags={:#x} ursp={:#x}",
                action.sa_flags, nested_altstack, alt.ss_sp, alt.ss_size,
                alt.ss_flags, user_rsp
            );
            if action.sa_flags & SA_ONSTACK != 0
                && crate::tasks::sas_ss_flags(&alt, user_rsp) == 0
            {
                entering_altstack = true;
                frame_base = alt.ss_sp.saturating_add(alt.ss_size);
            }

            // Ferrite shape: FP area (XSAVE image + MAGIC2 trailer)
            // below the redzone, sigframe below that. The FP image
            // in the USER frame (not a kernel buffer) is what makes
            // nested signals safe: each delivery level owns its own
            // copy, so sigreturn of an inner handler cannot clobber
            // the outer context's XMM state (the old single uc_fpu
            // buffer lost it -- corrupted pointers in FF threads
            // taking signals mid-vector-op).
            const FP_IMG: u64 = FP_XSTATE_BYTES;
            const FP_TRAILER: u64 = 4; // sizeof(FP_XSTATE_MAGIC2)
            // Guard against integer underflow: if the base is smaller than
            // the frame the subtraction would wrap around into kernel
            // address space. The layout itself is `sigframe_layout`
            // (shared with the alt-stack pre-fault, which must agree on
            // exactly which pages a delivery touches).
            let layout = sigframe_layout;
            let (mut fp_addr, mut frame_addr) = match layout(frame_base) {
                Some(v) => v,
                None => return Delivery::None,
            };
            // The frame must fit entirely inside the alternate stack
            // [ss_sp, ss_sp+ss_size] and its pages must already be mapped:
            // this path holds CPUS/SCHEDULER, so a demand fault here would
            // self-deadlock. A too-small or unmapped alternate stack falls
            // back to the normal stack instead of losing the signal.
            if entering_altstack {
                let alt_top = alt.ss_sp.saturating_add(alt.ss_size);
                let on_alt = crate::tasks::on_sig_stack_raw(&alt, frame_addr);
                let fp_fits = fp_addr
                    .checked_add(FP_IMG + FP_TRAILER)
                    .map_or(false, |end| end <= alt_top);
                let fmap = crate::memory::space::user_pages_mapped_cr3(
                    p_cr3,
                    frame_addr,
                    RT_SIGFRAME_SIZE as usize,
                    true,
                );
                let fpmap = crate::memory::space::user_pages_mapped_cr3(
                    p_cr3,
                    fp_addr,
                    (FP_IMG + FP_TRAILER) as usize,
                    true,
                );
                let fits = on_alt && fp_fits && fmap && fpmap;
                #[cfg(feature = "diag")]
                {
                    let raw_f = crate::memory::space::user_page_flags_cr3(p_cr3, frame_addr)
                        .map(|f| f.bits())
                        .unwrap_or(0);
                    let raw_p = crate::memory::space::user_page_flags_cr3(p_cr3, fp_addr)
                        .map(|f| f.bits())
                        .unwrap_or(0);
                    crate::dprintln!(
                        "[altstack] fits={} onalt={} fpfits={} fmap={} fpmap={} frame={:#x} fp={:#x} cr3={:#x} raw_frame={:#x} raw_fp={:#x}",
                        fits, on_alt, fp_fits, fmap, fpmap, frame_addr, fp_addr, p_cr3.0, raw_f, raw_p
                    );
                }
                if !fits {
                    match layout(user_rsp) {
                        Some(v) => {
                            fp_addr = v.0;
                            frame_addr = v.1;
                        }
                        None => return Delivery::None,
                    }
                }
            } else if nested_altstack && !crate::tasks::on_sig_stack_raw(&alt, frame_addr) {
                // Nested delivery would run off the bottom of the alternate
                // stack: defer until the handler unwinds (Linux force-
                // SIGSEGVs here; deferring never loses the signal).
                return Delivery::None;
            }
            // If user_rsp is a kernel address, frame_addr lands in kernel memory.
            // Writing the sigframe there would zero-fill kernel data (e.g. Thread.process).
            // If the sigframe pages aren't mapped yet, defer: this path runs with
            // CPUS/SCHEDULER held, so demand-faulting here would self-deadlock.
            // The signal stays pending and is retried at the next user boundary.
            if frame_addr >= 0xffff_8000_0000_0000
                || !crate::memory::space::user_pages_mapped_cr3(p_cr3, frame_addr, RT_SIGFRAME_SIZE as usize, true)
                || !crate::memory::space::user_pages_mapped_cr3(p_cr3, fp_addr, (FP_IMG + FP_TRAILER) as usize, true)
            {
                return Delivery::None;
            }
            // Validate the handler is a canonical user address.
            if !crate::memory::space::user_pages_mapped_cr3(p_cr3, handler, 1, false) {
                crate::println!("BAD-SIG: sig={} handler={:#x} restorer={:#x}",
                    sig, handler, action.sa_restorer);
                return Delivery::None;
            }
            // Restorer selection, Linux `setup_rt_frame` shape: the user's
            // restorer is honoured only when it was installed with
            // SA_RESTORER; otherwise the kernel supplies one. Linux x86-64
            // points at the vDSO's `__kernel_rt_sigreturn`; this kernel's
            // vDSO exports only the time calls (vdso/vdso.lds), so synthesize
            // the equivalent trampoline
            //     mov eax, __NR_rt_sigreturn ; syscall
            // in the siginfo tail of the sigframe (offset 80 of the 128-byte
            // siginfo; every field the kernel writes ends at 40, so the tail
            // is padding for all siginfo types). The frame's pages are
            // already checked mapped+writable above, so the stub slot needs
            // no separate check -- unlike the fp_addr - 16 alignment gap,
            // which can sit in an unmapped page when fp_addr is page-aligned
            // and would defer the signal forever. The stack is executable in
            // this kernel (stack pages are mapped PRESENT|WRITABLE|USER
            // without NO_EXECUTE, elf/loader.rs + memory/space.rs
            // stack_demand_fault), so the handler's `ret` can execute it.
            // A missing restorer used to refuse delivery outright (BAD-SIG),
            // losing the signal for every runtime that does not set
            // SA_RESTORER.
            let user_restorer = action.sa_restorer != 0
                && crate::memory::space::user_pages_mapped_cr3(p_cr3, action.sa_restorer, 1, false);
            let use_synth_restorer =
                action.sa_flags & crate::arch::x86_64::abi::SA_RESTORER == 0 || !user_restorer;
            let restorer = if use_synth_restorer {
                frame_addr + 312 + 80 // &sf.info[80]
            } else {
                action.sa_restorer
            };
            clear_signal_bit(current, p);
            let _ = p;
            // TEMP-DIAG (wrong-mm write guard): the sigframe (+FP
            // area) writes below must land in THIS thread's mm.
            // A stale fault stash / mismatched CR3 here would write
            // the frame into another process's stack (same VAs).
            if Current::root().0 & !0xfff != p_cr3.0 & !0xfff
            {
                static NCR3: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if NCR3.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                    crate::dprintln!(
                        "[deliver-cr3] tid={} hw_cr3={:#x} thread_cr3={:#x} frame={:#x}",
                        current.id,
                        Current::root().0,
                        p_cr3.0,
                        frame_addr
                    );
                }
            }
            let sigframe = frame_addr as *mut RtSigFrame;

            // capture queued info before p is dropped
            let info = queued.unwrap_or(SigInfo { signo: sig, code: SI_USER, pid: 0, value: 0 });
            unsafe {
                // Zero the entire signal frame, not just 1 byte.
                core::ptr::write_bytes(sigframe, 0, 1);
                let sf = &mut *sigframe;
                // ponytail: queue makes siginfo readable — Linux siginfo_t layout: signo@0, errno@4, code@8, pid@16, uid@20, value@24
                {
                    let p = sf.info.as_mut_ptr();
                    core::ptr::write_unaligned(p.add(0) as *mut i32, info.signo);
                    core::ptr::write_unaligned(p.add(4) as *mut i32, 0);
                    core::ptr::write_unaligned(p.add(8) as *mut i32, info.code);
                    if info.signo == 31 && info.code == 1 {
                        // Linux _sifields._sigsys (SYS_SECCOMP):
                        //   si_call_addr @ 16 (u64), si_syscall @ 24 (i32), si_arch @ 28 (u32).
                        let packed = info.value as u64;
                        core::ptr::write_unaligned(p.add(16) as *mut u64, info.pid);
                        core::ptr::write_unaligned(p.add(24) as *mut i32, packed as u32 as i32);
                        core::ptr::write_unaligned(p.add(28) as *mut u32, (packed >> 32) as u32);
                    } else {
                        core::ptr::write_unaligned(p.add(16) as *mut i32, info.pid as i32);
                        core::ptr::write_unaligned(p.add(20) as *mut i32, 0);
                        core::ptr::write_unaligned(p.add(24) as *mut i32, info.value as i32);
                        core::ptr::write_unaligned(p.add(28) as *mut i32, 0);
                        // also store full 64-bit at 24 for our test's sival_ptr
                        core::ptr::write_unaligned(p.add(32) as *mut u64, info.value as u64);
                    }
                }
                if use_synth_restorer {
                    // 8-byte trampoline: b8 0f 00 00 00 (mov eax,15)
                    // 0f 05 (syscall) 90 (nop). rt_sigreturn is syscall 15
                    // (syscalls/mod.rs dispatch) and reads the frame from
                    // the user rsp the syscall leaves at frame_addr + 8.
                    let s = restorer as *mut u8;
                    core::ptr::write_volatile(s, 0xb8);
                    core::ptr::write_unaligned(s.add(1) as *mut u32, 15u32);
                    core::ptr::write_volatile(s.add(5), 0x0f);
                    core::ptr::write_volatile(s.add(6), 0x05);
                    core::ptr::write_volatile(s.add(7), 0x90);
                }
                sf.pretcode = restorer;
                let mc = &mut sf.uc.uc_mcontext;
                mc.r8  = ctx.r8;
                mc.r9  = ctx.r9;
                mc.r10 = ctx.r10;
                mc.r11 = ctx.r11;
                mc.r12 = ctx.r12;
                mc.r13 = ctx.r13;
                mc.r14 = ctx.r14;
                mc.r15 = ctx.r15;
                mc.rdi = ctx.rdi;
                mc.rsi = ctx.rsi;
                mc.rbp = ctx.rbp;
                mc.rbx = ctx.rbx;
                mc.rdx = ctx.rdx;
                mc.rax = ctx.rax;
                mc.rcx = ctx.rcx;
                mc.rsp = ctx.rsp;
                mc.rip = ctx.rip;
                mc.eflags = ctx.rflags;
                mc.cs = USER_CODE_SELECTOR as u16;
                mc.ss = USER_DATA_SELECTOR as u16;
                mc.oldmask = current.sigmask;
                sf.uc.uc_sigmask = current.sigmask;
                // Linux __save_altstack(): the stored alternate-stack
                // triple, so rt_sigreturn can restore it (and re-arm an
                // SS_AUTODISARM stack that is disarmed after this delivery).
                sf.uc.uc_stack = alt;

                // Snapshot the interrupted FPU state into uc_fpu BEFORE the
                // handler clobbers it. Copy from the thread's own fpu buffer,
                // NOT xsaveopt of the live CPU registers: most dispatch
                // paths (timer_tick_on_core cross-thread, run_thread_on_core)
                // call resume_with_signals BEFORE fpu_restore(), so the CPU
                // still holds the previous thread's FPU state here — the old
                // xsaveopt saved the WRONG thread's registers into uc_fpu and
                // rt_sigreturn then restored them into this thread's
                // interrupted context, corrupting its XMM/YMM/x87 state
                // across every handled signal delivered at dispatch. The
                // fpu buffer is authoritative on those paths (refreshed at
                // tick entry by fpu_save, smp.rs; restored-then-copied on
                // the exit path, tasks.rs exit resume), and the syscall-exit
                // sync path refreshes it from the live CPU first
                // (deliver_self_signal_sync). SAFETY: both are this thread's
                // own Arc<FpuBuf> ([u8; 1024], 64B-aligned); writing uc_fpu
                // through the Arc pointer follows the existing discipline
                // at this site (the old code wrote it via xsaveopt the
                // same way), under the caller's thread guard.
                core::ptr::copy_nonoverlapping(
                    core::ptr::addr_of!(current.fpu.data) as *const u8,
                    core::ptr::addr_of!(current.uc_fpu.data) as *mut u8,
                    current.uc_fpu.data.len(),
                );
                // Ferrite shape: also write the XSAVE image into the
                // user stack FP area below the sigframe and point
                // mc.fpstate at it (with MAGIC2 trailer), so nested
                // deliveries each own their FP snapshot. uc_flags
                // advertises it (UC_FP_XSTATE|UC_SIGCONTEXT_SS|
                // UC_STRICT_RESTORE_SS = 7, Linux values).
                sf.uc.uc_flags = UC_FP_XSTATE | UC_SIGCONTEXT_SS | UC_STRICT_RESTORE_SS;
                mc.fpstate = fp_addr;
                core::ptr::copy_nonoverlapping(
                    core::ptr::addr_of!(current.fpu.data) as *const u8,
                    fp_addr as *mut u8,
                    FP_IMG as usize,
                );
                (fp_addr as *mut u32).add(FP_IMG as usize / 4).write_unaligned(FP_XSTATE_MAGIC2); // FP_XSTATE_MAGIC2 trailer
                // Handler entry flags: TF/DF/AC clear (Ferrite shape);
                // the interrupted context's flags stay in mc.eflags
                // for sigreturn to restore verbatim.
                mc.eflags = ctx.rflags;

                // Deliver to the handler via the same iretq frame.
                // TEMP-DIAG (T2): name this writer before mutating
                // rip/rsp of the parked frame.
                stamp_frame_writer(frame_ptr, FRAME_WRITER_DELIVER);
                ctx.rflags &= !0x40500u64; // TF(0x100) | DF(0x400) | AC(0x40000)
                ctx.rdi = sig as u64;       // arg1 = signum
                ctx.rsi = frame_addr + 312; // arg2 = &siginfo
                ctx.rdx = frame_addr + 8;   // arg3 = &ucontext
                ctx.rip = handler;
                ctx.rsp = frame_addr;       // user RSP = &pretcode

                if action.sa_flags & crate::arch::x86_64::abi::SA_NODEFER == 0 {
                    // SIGKILL/SIGSTOP in sa_mask (or in the handled signal's
                    // own bit) are silently dropped: Linux filters them on
                    // every mask store via set_current_blocked().
                    current.sigmask |=
                        ((1u64 << (sig - 1)) | action.sa_mask) & !SIG_KILLSTOP_MASK;
                }
            }

            // Linux signal_delivered(): an SS_AUTODISARM alternate stack is
            // disarmed for the whole handler; rt_sigreturn re-arms it from
            // the ucontext saved above. This also keeps a nested signal from
            // reusing the frame the handler is running on.
            if current.alt_stack.ss_flags & SS_AUTODISARM != 0 {
                current.alt_stack = crate::arch::x86_64::abi::StackT {
                    ss_sp: 0,
                    ss_flags: SS_DISABLE,
                    ss_size: 0,
                };
            }

            Delivery::Handled
        }
    }
}

/// Deliver pending signals to `t` right before it is iretq'd back to user mode.
/// Returns the stack pointer to iretq into, or `None` if the signal's default
/// action is to terminate the thread (in which case the thread was not resumed).
///
/// Only delivers when the saved frame is a user-mode frame (`can_deliver`).
// TEMP-DIAG dispatch journal (iret-to-SCHEDULER hunt): per-CPU ring of the
// last 8 dispatches (tid, sp, frame rip, thread stack top, in-own-stack).
// Written at the single resume_with_signals funnel; dumped by the PF handler
// at panic. try_lock on read; write side runs on its own CPU. The journal
// tells us exactly what the switch path was handed (vs. what faulted).
#[derive(Clone, Copy)]
pub struct DjEntry {
    pub tid: u64,
    pub sp: u64,
    pub rip: u64,
    pub top: u64,
    pub in_range: bool,
}
pub static DISPATCH_J: [crate::sync::spinlock::SpinLock<[DjEntry; 8]>; 4] =
    [const { crate::sync::spinlock::SpinLock::new([DjEntry { tid: u64::MAX, sp: 0, rip: 0, top: 0, in_range: false }; 8]) }; 4];
pub static DISPATCH_JIDX: [core::sync::atomic::AtomicUsize; 4] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; 4];

// TEMP-DIAG (T2 writer stamps): ring of (sp, writer_id, cpu) stored
// immediately before every saved-frame mutator writes ctx.rip/cs/rsp.
// [framezero-mut] dumps matching entries, naming the writer without
// hardware watchpoints. Delete with the framezero diag set after the
// FF audit.
pub const FRAME_WRITER_DELIVER: u8 = 1;
pub const FRAME_WRITER_PTRACE_SETREGS: u8 = 2;
pub const FRAME_WRITER_PTRACE_SETREGSET: u8 = 3;
pub const FRAME_WRITER_SIGRETURN: u8 = 4;
pub const FRAME_WRITER_EXEC: u8 = 5;
pub const FRAME_WRITER_CHILD_STACK: u8 = 6;
static FRAME_WRITER_SP: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 64];
/// `writer_id | (cpu << 8)`.
static FRAME_WRITER_ID: [core::sync::atomic::AtomicU32; 64] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 64];
static FRAME_WRITER_IDX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn frame_writer_name(id: u32) -> &'static str {
    match id {
        x if x == FRAME_WRITER_DELIVER as u32 => "deliver_pending",
        x if x == FRAME_WRITER_PTRACE_SETREGS as u32 => "ptrace-setregs",
        x if x == FRAME_WRITER_PTRACE_SETREGSET as u32 => "ptrace-setregset",
        x if x == FRAME_WRITER_SIGRETURN as u32 => "rt_sigreturn",
        x if x == FRAME_WRITER_EXEC as u32 => "exec-morph",
        x if x == FRAME_WRITER_CHILD_STACK as u32 => "child-stack",
        _ => "?",
    }
}

/// TEMP-DIAG (T2): record that `writer` is about to mutate the saved
/// frame at `sp`. Lock-free ring; multiple CPUs may interleave.
pub fn stamp_frame_writer(sp: u64, writer: u8) {
    let cpu = crate::smp::current_cpu_id();
    let idx = FRAME_WRITER_IDX.fetch_add(1, core::sync::atomic::Ordering::Relaxed) as usize & 63;
    FRAME_WRITER_SP[idx].store(sp, core::sync::atomic::Ordering::Relaxed);
    FRAME_WRITER_ID[idx].store(
        writer as u32 | (cpu << 8),
        core::sync::atomic::Ordering::Relaxed,
    );
}

/// TEMP-DIAG (T2): print the most recent writer stamps for `sp`
/// (exact frame or same 4K page), newest first. Returns the number
/// printed; `quiet` suppresses the "none" line.
pub fn dump_frame_writers(sp: u64, quiet: bool) -> u32 {
    let now = FRAME_WRITER_IDX.load(core::sync::atomic::Ordering::Relaxed) as usize;
    let page = sp & !0xfffu64;
    let mut printed = 0u32;
    let mut k = 1usize;
    while k <= 64 && k <= now && printed < 8 {
        let idx = (now - k) & 63;
        let w = FRAME_WRITER_SP[idx].load(core::sync::atomic::Ordering::Relaxed);
        if w == sp || (w & !0xfffu64) == page {
            let id = FRAME_WRITER_ID[idx].load(core::sync::atomic::Ordering::Relaxed);
            crate::dprintln!(
                "[framezero-writer] sp={:#x} stamp={:#x} writer={} cpu={} age={} same_frame={}",
                sp,
                w,
                frame_writer_name(id & 0xff),
                id >> 8,
                k,
                w == sp
            );
            printed += 1;
        }
        k += 1;
    }
    if printed == 0 && !quiet {
        crate::dprintln!("[framezero-writer] sp={:#x} none", sp);
    }
    printed
}

// TEMP-DIAG (user-return GPR snapshot): per-CPU snapshot of the GPRs the
// naked handler will iretq to user with, recorded at the single resume
// funnel (resume_with_signals). [gpf-user] prints it to decide whether a
// non-canonical user register came from the kernel frame (values at
// iretq) or was computed in user mode. Delete after the FF audit.
static UR_TID: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(u64::MAX) }; crate::smp::MAX_CPUS];
static UR_RIP: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RSP: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RAX: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RDX: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RDI: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RSI: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RCX: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RBX: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_RBP: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_R8: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static UR_SEQ: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];

fn user_ret_snapshot(tid: u64, sp: u64) {
    // SAFETY: sp was accepted by can_deliver: an aligned HHDM kernel
    // pointer holding a CpuContext; the dispatch path keeps it stable
    // until the naked iretq.
    let ctx = unsafe { &*(sp as *const CpuContext) };
    let cpu = crate::smp::current_cpu_id() as usize;
    UR_TID[cpu].store(tid, core::sync::atomic::Ordering::Relaxed);
    UR_RIP[cpu].store(ctx.rip, core::sync::atomic::Ordering::Relaxed);
    UR_RSP[cpu].store(ctx.rsp, core::sync::atomic::Ordering::Relaxed);
    UR_RAX[cpu].store(ctx.rax, core::sync::atomic::Ordering::Relaxed);
    UR_RDX[cpu].store(ctx.rdx, core::sync::atomic::Ordering::Relaxed);
    UR_RDI[cpu].store(ctx.rdi, core::sync::atomic::Ordering::Relaxed);
    UR_RSI[cpu].store(ctx.rsi, core::sync::atomic::Ordering::Relaxed);
    UR_RCX[cpu].store(ctx.rcx, core::sync::atomic::Ordering::Relaxed);
    UR_RBX[cpu].store(ctx.rbx, core::sync::atomic::Ordering::Relaxed);
    UR_RBP[cpu].store(ctx.rbp, core::sync::atomic::Ordering::Relaxed);
    UR_R8[cpu].store(ctx.r8, core::sync::atomic::Ordering::Relaxed);
    UR_SEQ[cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// TEMP-DIAG: print the per-CPU user-return GPR snapshot for `tid`
/// (see user_ret_snapshot).
pub fn dump_user_ret_snapshot(tid: u64) {
    use core::sync::atomic::Ordering::Relaxed;
    let cpu = crate::smp::current_cpu_id() as usize;
    let stid = UR_TID[cpu].load(Relaxed);
    if stid != tid {
        crate::dprintln!("  gpf-gpr cpu={} snaptid={} != tid={}", cpu, stid, tid);
        return;
    }
    crate::dprintln!(
        "  gpf-gpr cpu={} seq={} rip={:#x} rsp={:#x} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x}",
        cpu,
        UR_SEQ[cpu].load(Relaxed),
        UR_RIP[cpu].load(Relaxed),
        UR_RSP[cpu].load(Relaxed),
        UR_RAX[cpu].load(Relaxed),
        UR_RBX[cpu].load(Relaxed),
        UR_RCX[cpu].load(Relaxed),
        UR_RDX[cpu].load(Relaxed),
        UR_RSI[cpu].load(Relaxed),
        UR_RDI[cpu].load(Relaxed),
        UR_RBP[cpu].load(Relaxed),
        UR_R8[cpu].load(Relaxed)
    );
}

/// Tids (x2 + stack-kind) whose canary smash was already reported.
/// Dedupe keeps the harness canary oracle signal clean: one line per
/// smashed stack, not one per dispatch after the smash.
static CANARY_REPORTED: crate::sync::spinlock::SpinLock<alloc::collections::BTreeSet<u64>> =
    crate::sync::spinlock::SpinLock::new(alloc::collections::BTreeSet::new());

fn canary_report_once(key: u64) -> bool {
    // try_lock: dispatch path (IF=0) must never spin on the report set.
    match CANARY_REPORTED.try_lock() {
        Some(mut set) => set.insert(key),
        None => false,
    }
}

pub fn debug_journal_dispatch(t: &Thread, sp: u64) {
    let cpu = crate::smp::current_cpu_id() as usize;
    if cpu >= crate::smp::MAX_CPUS {
        return;
    }
    let (rip, in_range) = if kernel_ptr_ok(sp) && sp & 7 == 0 {
        let ctx = unsafe { &*(sp as *const CpuContext) };
        (ctx.rip, sp >= t.kernel_stack_top.wrapping_sub(KERNEL_STACK_SIZE as u64) && sp < t.kernel_stack_top)
    } else {
        (0, false)
    };
    #[cfg(not(feature = "diag"))]
    let _ = (rip, in_range);
    // Journal write is diag-gated (try_lock per dispatch).
    #[cfg(feature = "diag")]
    if let Some(mut g) = DISPATCH_J[cpu].try_lock() {
        let i = (DISPATCH_JIDX[cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed) & 7) as usize;
        g[i] = DjEntry { tid: t.id, sp, rip, top: t.kernel_stack_top, in_range };
    }
    // Canary check (see alloc_*_stack): smashed base = stack overflow
    // into the guard word. Read-only volatile loads; report once per
    // (tid, stack) — the test harness canary oracle fails runs whose
    // debugcon log contains a non-zero smash (see test_runner.rs).
    let kcan = unsafe { ((t.kernel_stack_top.wrapping_sub((KERNEL_STACK_SIZE + STACK_GUARD_SLACK) as u64)) as *const u64).read_volatile() };
    if kcan != STACK_CANARY && canary_report_once(t.id * 2 + 1) {
        crate::debugcon::_dprint(format_args!("CANARY-DEAD: tid={} kstack base smashed {:#x}\n", t.id, kcan));
    }
    let scan = if t.syscall_stack_top != 0 {
        unsafe { ((t.syscall_stack_top.wrapping_sub((SYSCALL_STACK_BYTES + STACK_GUARD_SLACK) as u64)) as *const u64).read_volatile() }
    } else {
        STACK_CANARY // single-stack: no syscall stack to check
    };
    if scan != STACK_CANARY && canary_report_once(t.id * 2) {
        crate::debugcon::_dprint(format_args!("CANARY-DEAD: tid={} sstack base smashed {:#x}\n", t.id, scan));
    }
}

/// #DF stack-overflow classifier: if `rsp` or `cr2` lies in the guard page
/// of a stack-arena slot, print `KERNEL STACK OVERFLOW tid=... slot=...` and
/// return the slot.
///
/// Wiring (diagnostic-only, one line in the double-fault handler; documented
/// in `artifacts/stackguard/VMAP-STACK.md`): a stack overflow pushes the
/// #PF frame into the unmapped guard, which faults again and raises #DF on
/// the IST stack; CR2 then holds the guard address from the second fault,
/// and the interrupted RSP is somewhere in or under the guard. CR2 is
/// checked first because a kernel-mode #DF frame's `stack_pointer` field is
/// not architectural (no RSP push without a privilege change) -- it is only
/// a secondary hint.
///
/// Lock-free by necessity (#DF context): `CPUS` is `try_lock` (a #DF may
/// interrupt its holder; a busy slot reports tid=0), and the debugcon print
/// takes no serial lock.
pub fn report_stack_overflow(rsp: u64, cr2: u64) -> Option<usize> {
    use crate::memory::vmalloc;
    let addr = if vmalloc::stack_guard_slot(cr2).is_some() {
        cr2
    } else if vmalloc::stack_guard_slot(rsp).is_some() {
        rsp
    } else {
        return None;
    };
    let slot = vmalloc::stack_guard_slot(addr)?;
    // Find the owning CPU/thread WITHOUT touching the LAPIC: CR3 may be
    // unusable in #DF, so no MMIO (the handler's own caution). The owner is
    // whichever CPU's current thread has this slot's top as its stack top.
    let top = vmalloc::stack_slot_top(slot);
    let mut tid = 0u64;
    let mut owner_cpu = usize::MAX;
    for (k, l) in crate::smp::CPUS.iter().enumerate() {
        let cur = match l.try_lock() {
            Some(g) => g.as_ref().and_then(|c| c.current.clone()),
            None => None,
        };
        if let Some(t) = cur {
            if let Some(g) = t.try_lock() {
                if g.kernel_stack_top == top {
                    tid = g.id;
                    owner_cpu = k;
                    break;
                }
            }
        }
    }
    crate::dprintln!(
        "KERNEL STACK OVERFLOW tid={} cpu={} slot={} rsp={:#x} cr2={:#x} guard={:#x} top={:#x}",
        tid,
        owner_cpu,
        slot,
        rsp,
        cr2,
        vmalloc::stack_slot_base(slot),
        top
    );
    Some(slot)
}

pub fn resume_with_signals(t: &mut Thread) -> Result<u64, i32> {
    // TEMP-DIAG (mm read leak hunt): this is the interrupt/dispatch
    // return-to-user choke point (the syscall-exit check never fired). A
    // thread about to resume in user mode must not still own an mm read
    // hold -- that guard would outlive its Rust frame and wedge the mm.
    // try_lock: scheduler context must never block on process.lock().
    if let Some(p) = t.process.try_lock() {
        let mm_arc = p.mm_lock.clone();
        let tid = t.id;
        drop(p);
        if mm_arc.self_holds_read() {
            // Only a resume whose saved iretq frame returns to USER mode
            // leaks the guard; a kernel-mode resume is the legitimate
            // park/preempt case (the fault continues and drops it).
            // Frame layout: stack_ptr+120 = RIP, +128 = CS (AGENTS §4).
            let sp = t.stack_ptr;
            let to_user = sp != 0
                && sp & 7 == 0
                && sp >= 0xffff_8000_0000_0000;
            if to_user {
                // SAFETY: shape-checked kernel stack pointer; reading the
                // saved iretq frame is what resume_frame_usable does too.
                let (rip, cs) = unsafe {
                    (
                        core::ptr::read_volatile((sp + 120) as *const u64),
                        core::ptr::read_volatile((sp + 128) as *const u64),
                    )
                };
                if cs & 3 == 3 {
                    // SAFETY: reads the stack pointer only.
                    let rsp_at_check: u64 = crate::arch::x86_64::cpu::read_rsp();
                    let (guard_rsp, site, line) = mm_arc.read_acquire_info();
                    crate::dprintln!(
                        "[mmtrail] TO-USER-RESUME with mm read held tid={} cs={:#x} user_rip={:#x} cur_rsp={:#x} guard_rsp={:#x} unwound={} acquired_at={}:{} purge_killed={}",
                        tid, cs, rip, rsp_at_check, guard_rsp, rsp_at_check > guard_rsp,
                        site, line, t.purge_killed
                    );
                    let _ = ();
                    // Dump the current kernel stack upward (older frames):
                    // the return addresses reveal the non-unwinding path
                    // that leaked the guard. Symbolized offline.
                    // SAFETY: reading below the current stack top is safe
                    // in-frame memory; the dump is bounded and diag-only.
                    let rsp_now: u64 = crate::arch::x86_64::cpu::read_rsp();
                    for i in 0..256u64 {
                        // SAFETY: stack memory above rsp is this thread's
                        // own kernel stack; volatile read, diag only.
                        let v = unsafe {
                            core::ptr::read_volatile((rsp_now + i * 8) as *const u64)
                        };
                        if (0xffff_ffff_8000_0000..0xffff_ffff_8100_0000).contains(&v) {
                            crate::dprintln!("[mmtrail]  kret {:#x}", v);
                        }
                    }
                }
            }
        }
    }
    let now_tsc = Current::cycles();
    t.last_sched_in_tsc = now_tsc;
    // NOTE: last_account_tsc is deliberately NOT reset here (v84
    // prevwin livelock): resetting on every same-thread dispatch
    // discards the sub-ms accounting remainder, so 750us MIN_RUN
    // ticks never accumulate a chargeable ms and vruntime/deadline
    // freeze (prev wins merges forever). The account block in
    // timer_tick_on_core_inner snaps the base to last_sched_in_tsc
    // only after a >1ms gap (genuinely preempted/sleeping).
    t.vruntime_at_sched_in = t.vruntime;
    // Ferrite slice: AP timers rearm to slice end (4ms) instead of the
    // 1ms heartbeat; CPU0 keeps 1ms for housekeeping cadence.
    crate::smp::with_cpu_state(|st| {
        st.slice_end_tsc = now_tsc + crate::prof::tsc_khz() * 4;
    });
    let sp = t.stack_ptr;
    #[cfg(feature = "diag")]
    if sp == 0 || sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        use core::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        if N.fetch_add(1, Ordering::Relaxed) < 16 {
            crate::dprintln!(
                "[resume-badsp] tid={} sp={:#x} ktop={:#x} purge={}",
                t.id, sp, t.kernel_stack_top, t.purge_killed
            );
        }
    }
    // TEMP-DIAG (fz-id): verify the frame against the save table before
    // any frame mutation (BADRIP2 below only reads; signal delivery
    // writes later). Read-only; consumes the entry.
    #[cfg(feature = "diag")]
    crate::smp::fz_check_resume(t, sp);
    debug_journal_dispatch(t, sp);
    // TEMP-DIAG BADRIP2 hunt (iret-to-SCHEDULER panic): every dispatch funnels
    // through here, after check_thread but immediately before any frame
    // mutation/iretq. A kernel-mode resume RIP outside .text is a forged
    // frame; iretq would fault identically with less context. Panic now.
    // User frames (cs=0x23) carry user RIPs and are exempt.
    if kernel_ptr_ok(sp) && sp & 7 == 0 {
        let ctx = unsafe { &*(sp as *const CpuContext) };
        if ctx.cs == 8 && !kernel_text_rip_ok(ctx.rip) {
            crate::dprintln!("BADRIP2: tid={} stack={:#x} rip={:#x} (not kernel .text or module window)",
                t.id, sp, ctx.rip);
            panic!("BADRIP2: tid={} would iretq to data {:#x}", t.id, ctx.rip);
        }
    }
    if !can_deliver(sp) {
        return Ok(sp);
    }
    if t.ptrace_single_step {
        t.ptrace_single_step = false;
        // SAFETY: can_deliver(sp) proved sp is an aligned kernel pointer to
        // a complete CpuContext; this is the frame about to be iretq'd.
        unsafe { context_from_stack(sp) }.rflags |= crate::interrupts::X86_EFLAGS_TF;
    }
    // Exec-purged running sibling: die here, at the user boundary,
    // thread-only. Kernel frames never reach this (can_deliver
    // above), so the current syscall always completes first.
    if t.purge_killed {
        return Err(PURGE_KILLED);
    }
    // TEMP-DIAG (T3 own-stack gate, diagnostic only): delivery writes
    // rip/rsp into the frame at sp; a foreign sp is the H1/H2
    // signature. Exempt tid 1 (bootstrap stack) and the no_preempt pin
    // (exec-morph window runs on the pre-morph stack). Delete after
    // the FF audit.
    {
        let no_preempt = crate::smp::with_cpu_state_ref(|st| st.no_preempt);
        if t.id != 1 && no_preempt == 0 && t.kernel_stack_top > 69632 {
            let ktop = t.kernel_stack_top;
            if !(sp >= ktop - 69632 && sp < ktop) {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                    // SAFETY: can_deliver(sp) above proved sp is an
                    // aligned HHDM kernel pointer holding a CpuContext.
                    let ctx = unsafe { &*(sp as *const CpuContext) };
                    crate::dprintln!(
                        "[stackgate-deliver] tid={} sp={:#x} ktop={:#x} no_preempt={} rip={:#x} cs={:#x}",
                        t.id, sp, ktop, no_preempt, ctx.rip, ctx.cs
                    );
                }
            }
        }
    }
    let out = match deliver_pending(t, sp) {
        Delivery::None | Delivery::Handled => Ok(sp),
        Delivery::Die(code) => {
            // TEMP-DIAG (firefox crash): the SIGSEGV that kills firefox
            // exits without hitting the page-fault diag, so print the user
            // context of the fatal delivery itself.
            if code == 128 + 11 {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                    // SAFETY: sp is a validated CpuContext (can_deliver gate).
                    let ctx = unsafe { context_from_stack(sp) };
                    crate::dprintln!(
                        "[die-segv] tid={} rip={:#x} rsp={:#x} rdi={:#x} rax={:#x}",
                        t.id, ctx.rip, ctx.rsp, ctx.rdi, ctx.rax
                    );
                }
            }
            Err(code)
        }
        Delivery::Stopped => {
            // The process is Stopped: it must not return to user mode, and it
            // stays in the run queue so it keeps its saved kernel-stack frame.
            // `pick_next` skips stopped processes, so clearing the flag on
            // SIGCONT is all that is needed to make it runnable again.
            // Parent wakeup is handled by sys_kill (which sends the signal),
            // not here — SCHEDULER is held at this call site and taking it
            // again would deadlock.
            Err(STOPPED)
        }
    };
    if out.is_ok() {
        // TEMP-DIAG: snapshot the GPRs the naked handler will restore.
        user_ret_snapshot(t.id, sp);
    }
    out
}
