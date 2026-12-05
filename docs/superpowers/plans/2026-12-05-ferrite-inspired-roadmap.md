# Ferrite-Inspired Roadmap — Future Work Plans

Date: 2026-12-05
Source: https://github.com/lxe/ferrite (from-scratch Rust Linux-ABI kernel)
Status: PLANS ONLY — none approved for implementation yet except where
noted. Each item gets its own spec → plan → implementation cycle when
scheduled; this doc is the scoping record so nothing is lost.

Sequencing notes:
- Item P2 (PCID) and P5 (buddy allocator) interact with the open
  Epiphany-wedge corruption hunt: do NOT start either until the wedge
  root cause is identified (both change CR3/allocator behaviour under
  investigation). The wedge follow-up in docs/TODO.md gates them.
- Item C1 (differential testing) is cheap and unblocks confidence for
  everything else — recommended first.

---

## C1. Differential testing vs host Linux

**Goal:** Run guest probe binaries on host Linux, diff marker output
against the guest run. Catches wrong test expectations (we shipped
three such bugs in one session: seccomp errno sign, placeholder
seccomp_data, vDSO header zeroing) that guest-only tests can't see.

**Files:** create `scripts/run-probes-host.sh`; reuse `initrd/*_probe.c`
sources with the same gcc flags as build-fs.sh (`-static`).

**Steps:**
1. Script builds selected probes (seccomp_probe, inotify_storm_probe,
   vdso_probe, abi_probe) statically to /tmp/opencode/hostprobes/.
2. Runs each on host with timeout, captures stdout markers.
3. Compares marker sets against the guest expected lists
   (hardcode per-probe expected markers in the script, mirroring
   test_runner.rs expectations).
4. Exit nonzero on any mismatch; print unified diff.

**Safety:** NEVER run pid1_reap_probe on host (case 4 kills PID 1).
Maintain an explicit allowlist in the script.

**Verification:** script passes for seccomp/vdso/inotify probes today;
deliberately mutating one expectation makes it fail.

## C2. Syscall + SMP fuzzers

**Goal:** Randomised syscall-sequence fuzzer in guest (Ferrite has
fuzz.sh/fuzz-smp.sh). Target: the class of corruption bugs that only
manifest under odd interleavings (current Epiphany wedge).

**Files:** create `initrd/fuzz_probe.c` (seeded PRNG, weighted syscall
mix: mmap/munmap/mprotect, clone/fork/exit, inotify, epoll, futex,
socketpair, pipe, timerfd; multi-threaded variant for SMP races).

**Steps:**
1. Fuzzer runs N seeds × M ops, each op validated only for
   non-crashing (kernel panic = failure signal via harness timeout).
2. Harness case runs fixed seed batch (deterministic, CI-stable);
   seed printed on failure for reproduction.
3. Optional: host-Linux differential mode (same seed → same marker
   log suffix) reusing C1 machinery later.

**Verification:** 10k+ ops across seeds without kernel panic;
a deliberately seeded bad op (e.g. double-close race) is caught.

## C3. FSGSBASE

**Goal:** Allow Ring-3 `WRFSBASE`/`WRGSBASE`/`RDFSBASE`/`RDGSBASE`
(CR4.FSGSBASE=1) so runtimes using FSGSBASE TLS fast paths work.
DragOS currently saves/restores FS base via MSR writes on context
switch (`arch_prctl` + thread fs_base restore).

**Files:** `crates/kernel/src/arch/x86_64/` cpu init (CR4), `smp.rs`
per-CPU CR4 setup, context-switch FS/GS base handling audit.

**Steps:**
1. Check userspace fault behaviour need: with FSGSBASE enabled,
   kernel must still swap FS base on kernel entry (already handles
   via MSR save/restore in switch paths — audit every entry/exit).
2. Enable CR4.FSGSBASE on BSP+APs; verify `arch_prctl(ARCH_SET_FS)`
   still works (MSR write path unchanged).
3. Guest probe: inline asm wrfsbase/rdfsbase round-trip.

**Verification:** probe passes; TLS-using binaries (rustc guest) still run.

## C4. getrandom vDSO

**Goal:** `__vdso_getrandom` (glibc 2.36+) served from Ring 3 with
ChaCha20 over an ergonomic per-process state — removes a syscall
from every glibc entropy init. Depends on current vDSO (P1).

**Files:** `crates/kernel/src/vdso_blob.rs` (add ChaCha block fn +
getrandom entry), `crates/kernel/src/vdso.rs` (per-process state
page adjacent to vvar, entropy reseed via existing getrandom syscall
path — kernel fills state through a dedicated mapping the vdso
reseeds from on FORK/clone via syscall slow path).

**Steps:**
1. Design state layout: vdso-owned user buffer (only vdso writes
   keystream with kernel-seeded key; kernel reseeds on demand via
   the syscall fallback when vdso detects fork/empty state).
2. Implement slow path: syscall getrandom fills state when vdso
   requests reseed (return -EAGAIN-style internal code → glibc
   wrapper falls to syscall — check glibc fallback contract).
3. Probe: getrandom() via glibc fast path returns distinct,
   sane bytes across calls.

**Verification:** vdso_probe extension; entropy quality sanity
(no repeated outputs across 1e5 calls).

## C5. smoltcp adoption (decision-gated)

**Goal:** Replace hand-rolled TCP in `syscalls/net.rs` with smoltcp
(Ferrite ships a thin fork with rate-limited neighbour discovery).
Only schedule if net-stack bugs keep arriving; current stack passes
nginx/Epiphany workloads.

**Files:** `third_party/smoltcp` (vendored, as Ferrite), net.rs
backend trait wrapping existing socketpair/unix paths unchanged.

**Steps:** 1) vendor + pin version; 2) adapt DragOS socket/VMA
plumbing to smoltcp Interface behind existing SockInner API;
3) differential net tests vs current stack (nginx_server, unix probes).

## C6. io_uring decision

**Goal:** Resolve partial io_uring: either complete it or fail
cleanly with ENOSYS at setup (Ferrite's choice). Programs probe
once then fail mid-use on partial support — worse than either.

**Files:** `crates/kernel/src/arch/x86_64/syscalls/io_uring.rs`.

**Steps:** 1) Audit current op coverage vs liburing's probe mask;
2) decide: complete NOP/READV/WRITEV/POLL_ADD/ACCEPT/CLOSE family
or ENOSYS at io_uring_setup; 3) record decision in spec.

---

## P1. vDSO timekeeping — IN PROGRESS (verifying)

**Goal:** `clock_gettime`/`gettimeofday`/`time`/`clock_getres` in
Ring 3 via shared vvar page (Ferrite design): measured direct call
15ns vs 2.8µs syscall. Kernel: TSC calibration anchored to kernel
monotonic epoch, per-tick seqlock refresh of rt_offset/base_sec.
Bugs found & fixed during bring-up: calibration must run with
interrupts enabled; vvar/blob PTEs must be excluded from fork COW
accounting and destroy freeing (shared frames); tail-zero offset bug.

**Files:** `crates/kernel/src/vdso.rs`, `src/vdso_blob.rs`,
`vdso/{link.ld,vdso.lds}`, build.rs vdso step, `elf/{loader,stack}.rs`
mapping+auxv, `time.rs` tick hook. Probe: `vdso_probe`.

**Remaining:** confirm glibc lookup succeeds after header-zero fix
(glibc_ms ≈ direct_ms), commit, remove probe diagnostics.

## P2. PCID / INVPCID

**Goal:** Per-process 12-bit PCIDs with lazy assignment + generation
rollover. Context switches within a process skip TLB flush entirely
(CR3 write with no-flush bit); cross-process still flushes via PCID
tag mismatch naturally. Shootdowns (COW/unmap/fork) become INVPCID
invocations instead of CR3-reload IPIs + ack waits — most of the
shootdown machinery (and its wedge-adjacent pain) goes away.

**Files:** `smp.rs` (CR3 write sites, shootdown), `tasks.rs`
(context switch, exec CR3), `memory/space.rs` (flush calls),
CPU init (CR4.PCIDE), per-process pcid field.

**Steps:**
1. Audit every write_cr3 / flush call site; classify flush-needed vs not.
2. Enable PCIDE; assign PCID 0 to kernel-idle CR3, allocate per
   address space from a 4095-entry table with generation bump +
   full flush on wrap.
3. INVPCID for single-address invalidation (type 1), all-context
   (type 3) on rollover; keep IPI path for remote cores' INVPCID.
4. Keep Picbid-disabled fallback path behind CPUID check.

**Verification:** pid1_reap_probe + job_control + Epiphany boot;
no TLB shootdown timeouts; stale-TLB correctness probe (COW TLB
coherency across cores under fork storm).

**Prerequisite:** wedge root cause identified first (see TODO).

## P3. Tickless idle + halt-polling

**Goal:** Stop the 1ms LAPIC heartbeat when idle: TSC-deadline or
long LAPIC one-shot deadlines for next timer, adaptive halt-poll
(spin briefly after last runnable, then hlt; MWAIT where available).
Idle guest host CPU → ~0%.

**Files:** `time.rs` (timer rearm/deadline), `smp.rs` idle loops,
scheduler next-deadline queries (timers, epoll timeouts, futex).

**Verification:** idle 60s boot → QEMU CPU <5%; timerfd/epoll
timeout accuracy unchanged (existing probes).

## P4. Path-lookup dcache

**Goal:** Cache resolved paths (mount + component walk) keyed by
(dirfd, path) with invalidation on mount changes and negative
entries. Kills the stat/open storm cost visible in Epiphany boot
debugcon.

**Files:** `fs/mod.rs` lookup path (find by name), mount.rs
(invalidation hooks).

**Verification:** Epiphany boot debugcon line count/time drops;
mount/unmount correctness probes still pass.

## P5. Buddy frame allocator + per-page refcounts

**Goal:** Replace run-list allocator (frame.rs) with buddy allocator
+ per-page refcount array (Ferrite model) + per-CPU order-0 caches.
Refcounts make double-free structurally impossible and detectable;
order-0 caches speed the hot single-page path.

**Files:** `memory/frame.rs`, `memory/space.rs` free_leaf ladders
(refcount decrements instead of direct dealloc), COW table becomes
the refcount array (unify accounting).

**Steps:**
1. Keep FrameAllocator trait; swap implementation behind it.
2. Convert free_leaf/COW paths to refcount ops; panic on underflow
   (replacing current "treat as sole owner" tolerance).
3. Per-CPU caches after correctness lands.

**Verification:** frame guards from wedge hunt become redundant
(assert they never fire across boot matrix); Epiphany boots ×5.

**Prerequisite:** wedge root cause identified first — P5 may itself
be the structural fix if corruption is allocator-side; decide from
root-cause evidence before starting.

## P6. Per-CPU run queues + work stealing

**Goal:** Replace global SCHEDULER spinlock with per-CPU queues +
stealing (Ferrite model). Removes cli-masked global lock from every
schedule decision. Only worth it when MAX_CPUS grows beyond 2–4.

**Files:** `smp.rs`, `sched.rs`, `tasks.rs` wake paths.

**Prerequisite:** P2/P5 settled; SMP>2 validation harness exists.

## P7. Per-process futex hash tables

**Goal:** Replace global FUTEX_WAIT_QUEUE linear scans with
per-process hash tables (Ferrite model). WebKit thread pools are
futex-heavy; wake latency/contention drops.

**Files:** `tasks/wait.rs` futex machinery, `proc.rs` futex sites,
`Process` futex table field (fork semantics: private futexes are
per-process; shared futexes keyed by physical page — keep global
fallback for MAP_SHARED addrs).
