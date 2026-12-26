# Ferrite Ports — Design, Semantics, and Verification

This document records every feature ported from Ferrite
(`/tmp/opencode/ferrite`, the reference tree used during development)
into DragOS, **except kexec**, which was explicitly excluded by project
decision. Each section states what was ported, the exact semantics
implemented, deliberate divergences, and how it is verified. Kernel
invariants referenced as §N are sections of `AGENTS.md`.

Companion documents: `STATUS.md` (living snapshot),
`docs/missing_syscalls.md` (syscall coverage table).

---

## 1. Minor legacy syscalls (78 getdents, 132 utime, 219 restart_syscall)

Ferrite dispatched 199 syscall numbers; DragOS dispatched all but four
of them. The three implementable gaps are now closed (320
kexec_file_load remains intentionally unimplemented — see §9).

### 1.1 Legacy `getdents` (78)

- **Semantics:** identical cursor semantics to `getdents64` (217), but
  records use the legacy `struct linux_dirent` layout: `u64 d_ino,
  u64 d_off, u16 d_reclen, char d_name[]`, with `d_type` stored in the
  **last byte** of each record (there is no type field in the legacy
  struct). `reclen` is 8-aligned and includes room for the NUL
  terminator plus the trailing type byte.
- **Implementation:** `sys_getdents`/`sys_getdents64` share
  `sys_getdents_impl(fd, dirp, count, is64)`; packing lives in
  `fs/dirent.rs` (`pack_dirent` legacy vs `pack_dirent64`), including
  the TAR-backed directory path (`list_dir_into(..., is64)`).
- **Verified invariants** (Verus `predicates.rs`, 20 proofs): reclen
  multiple of 8; reclen covers header+name+NUL+type byte; type index
  `reclen-1` strictly past the NUL terminator index (never clobbers
  name/NUL); dirent64 equivalents.

### 1.2 `utime` (132)

- **Semantics:** `struct utimbuf { time_t actime; time_t modtime; }`
  whole-second form. NULL buffer sets both times to now (Linux rule).
  Negative seconds are `EINVAL` (consistent with DragOS's existing
  `utimes` unsigned-epoch on-disk representation).
- **Implementation:** `sys_utime` parses the 16-byte utimbuf and feeds
  the existing `do_utimensat` core shared with
  `utimensat`/`utimes`/`futimesat` (including its permission rules:
  owner-or-root may set arbitrary times; others need write permission
  and now-only).

### 1.3 `restart_syscall` (219)

- Kernel-internal restart point; never a legitimate userspace call.
  Ferrite stubs it `EINTR`; DragOS now matches (`219 => EINTR`).
  No behavioural risk: the kernel's own signal-restart paths do not
  dispatch through userspace.

## 2. Byte-range file locks: POSIX + OFD + flock (Ferrite `fs/locks.rs`)

DragOS previously had whole-file POSIX locks keyed by `(inode, pid)`
with `F_SETLKW` silently non-blocking and `flock(2)` a success stub.
The lock core was replaced with Ferrite's semantics:

- **Owners:** `LockOwner::Pid(pid)` for classic POSIX locks;
  `LockOwner::Ofd(open_file_id)` for `F_OFD_GETLK/SETLK/SETLKW`
  (36/37/38), where the OFD identity is the `OpenFile` Arc address —
  stable across dup/fork shares, which is exactly OFD ownership.
  OFD conflicts report `l_pid = 0`, per Linux.
- **Ranges:** inclusive `[start, end]` byte ranges resolved from
  `l_whence` (SEEK_SET/SEEK_CUR from the FsNode cursor/SEEK_END from
  node size) + `l_start`/`l_len`; `l_len == 0` means to-EOF;
  negative `l_len` and negative resolved start are `EINVAL`.
  Partial unlock/re-lock **splits** existing ranges of the same owner
  (remnants survive) — `remove_lock_range`, identical algorithm to
  Ferrite.
- **Conflict rule:** an exclusive request conflicts with any
  overlapping other-owner lock; a shared request conflicts only with
  overlapping exclusive locks; same-owner never conflicts.
- **Blocking waits:** `F_SETLKW`/`F_OFD_SETLKW` and blocking `flock`
  park on the broad PipeWait queue and re-test (the epoll pattern
  already used throughout the kernel); every release wakes all
  waiters. A pending deliverable signal returns `EINTR`.
- **Release semantics:**
  - POSIX: closing *any* fd of a process to an inode drops all its
    POSIX locks on that inode (Linux any-close rule) — hooked in
    `sys_close`, `sys_close_range`, and exec cloexec teardown; all
    remaining POSIX locks are dropped at process exit
    (`release_all_posix_locks` in `exit_current_thread`).
  - OFD + `flock`: released when the last reference to the open file
    description closes (`release_open_file` strong-count guard, and
    the exit path's per-fd loop). Fork children share the OFD, so
    their closes do not release the parent's locks.
  - `flock(2)` on non-FsNode files (pipes/sockets/devices) remains an
    accepted no-op, preserving prior behaviour; real locking applies
    to regular files.
- **Verification:** `FRB_OFD_LOCKS` in `ferrite_probe` (OFD conflict
  across processes, GETLK self-check, POSIX any-close drop, flock
  EX/NB conflict + unlock); Verus `locks.rs` (21 proofs: overlap
  symmetry/reflexivity, remove_range coverage preservation both
  directions, remnant bounds, conflict predicate cases, EOF sentinel
  semantics) and `flock_range.rs` (15 proofs: whence bases,
  negative/overflow rejection, EOF range semantics). Not modelled in
  Verus: the BTreeMap keying, blocking park loop, signal handling,
  close/exit release paths.

## 3. `faccessat` real mode checking

DragOS's `faccessat` was existence-only. It now implements Linux
semantics (mirroring Ferrite): flag validation
(`AT_SYMLINK_NOFOLLOW|AT_EACCESS|AT_EMPTY_PATH`), `mode & !7` is
`EINVAL`, existence via `stat_internal`/`stat_internal_nofollow`
(or `fstat_internal` for `AT_EMPTY_PATH`), then a permission check:
root passes R/W unconditionally and X_OK iff any execute bit is set
(directories exempt); non-root uses owner/group (incl. supplementary
groups)/other class bits from the fsuid-mapped creds. Verified by
`FRB_FACCESSAT` (root X_OK denial on mode-000 file, missing-path
ENOENT, bad-flag EINVAL) and Verus `predicates.rs` (root rules,
class precedence, grant subset property).

## 4. Entropy upgrade (Ferrite `random.rs`)

- **Construction:** ChaCha20 (10 double-rounds, 64-bit counter,
  zero nonce) with **fast key erasure**: after each fill, the key is
  replaced with the next keystream block, so emitted bytes cannot be
  used to derive future output.
- **Seeding:** once at kernel init from 4× RDRAND words mixed with
  the bootloader ASLR seed, rdtsc, tick count, and CPU id. On
  RDRAND-less hosts the rdtsc/boot-seed mix still varies per boot,
  with correspondingly less entropy (documented limitation).
- **Surfaces fixed:** `getrandom(2)` and VNode `/dev/urandom` already
  used `fill_random`; the tmpfs `/dev/random`+`/dev/urandom` nodes
  previously served a **deterministic LCG**
  (`((offset+i)*1103515245+12345)`) — replaced with the CSPRNG
  (offset ignored, Linux urandom semantics).
- **Safety:** the ChaCha block transmute (`[u32;16]`→`[u8;64]`) carries
  an explicit safety argument at the site (AGENTS.md unsafe policy).

## 5. Structured kernel logs (Ferrite `klog.rs`, adapted)

- **Capture:** both print choke points — COM1 `print!`
  (`serial_macro::_print`) and debugcon `dprint!`
  (`debugcon::_dprint`) — forward every fragment through
  `kmsg::CaptureWriter`, which additionally feeds the log ring.
  Lines are timestamped `[secs.mmm]` (monotonic) on completion and
  appended to the existing 64 KiB `/dev/kmsg` ring.
- **Allocation-free capture (hard requirement):** capture runs on
  pre-heap early-boot prints and fault paths, so it uses a fixed
  static line buffer and stack-built entries with manual digit
  formatting — zero allocation. (The first implementation used a
  `Vec` line buffer and panicked boot with "memory allocation of
  8 bytes failed" when early prints preceded heap init; caught by
  `ferrite_probe` immediately. This class of bug — diagnostics that
  allocate — is why the capture path is try-lock-only throughout:
  contended capture in a fault context drops the entry instead of
  deadlocking the printer.)
- **Surfaces:** `/dev/kmsg` (chardev 1:11, cursor reads — unchanged)
  and new `/proc/kmsg` (snapshot read of the whole ring; documented
  divergence from Linux's blocking-stream semantics, consistent with
  DragOS's other stateless procfs files).
- **Not ported:** Ferrite's fbcon truecolor presentation layer and
  `/var/log/ferrite-*.log` file persistence (cosmetic/persistence
  choices, no functional gap for headless/serial operation).

## 6. Robustness work prompted by the porting effort

Recorded here because several items were motivated by failures found
while porting/testing above:

- **Stack-canary oracle (measurement):** `check_thread` now reports
  each smashed stack canary once per tid (dedupe set, try-locked), and
  the test harness fails any test whose `uefi_debug.log` contains a
  non-zero canary smash. `0x0` smashes (frame-slot zeroes from merely
  deep stacks) are tolerated.
- **Bounded waits:** `VIRTGPU_WAIT` no longer busy-spins for up to
  15 s — it parks in bounded Sleep slices, opportunistically reaps
  fences, and returns `EINTR` on pending signals. The spinlock slow-
  holder path now panics with the full holder trail after 60 rounds
  (~minutes) of a holder neither progressing nor waiting on another
  lock, instead of wedging every core forever (the pre-existing
  AB-BA cycle detection is unchanged).
- **Slab double-free guard:** slab `dealloc` now checks a `FREE_MAGIC`
  word at block offset 8 (set while free, cleared on alloc) and
  panics on double-free, instead of duplicating the block on the free
  list. Motivated directly by the Verus slab lane below, which proved
  the raw kernel path duplicates the head on double-free.
- **Syscall fuzzing:** `fuzz_probe` (deterministic LCG, 20 000
  iterations over random DRM ioctls/fcntl/sockopts with NULL and
  misaligned argument variants) runs under the canary oracle.
- **Soak test:** `soak_probe` runs `demand_probe` five times in one
  boot to surface the 1-in-5 flake class statistically.
- **Verus lanes added 2026-12-08** (all standalone models, 0 errors):
  `virtqueue.rs` (44), `locks.rs` (21), `fence_outcomes.rs` (18),
  `predicates.rs` (20), `slab.rs` (18) — see AGENTS.md §13.

## 7. Ptrace options, events, and syscall tracing (Ferrite `task/ptrace.rs`)

DragOS had core ptrace (attach/cont/peeks/pokes/regs/siginfo) but
`PTRACE_SINGLESTEP|PTRACE_SYSCALL` returned `EIO` and no event
options existed. This slice adds, on the existing stop/resume
machinery (`ptrace_stop`/`ptrace_resume`, job-control park):

- **`PTRACE_SETOPTIONS` (0x4200)** — validates against the known
  `PTRACE_O_*` mask (`0x003000ff`); unknown bits are `EINVAL`. Stored
  on the tracee (`Process.ptrace_flags`, shared with the existing
  SEIZE storage).
- **`PTRACE_GETEVENTMSG` (0x4201)** — returns the tracee's last event
  message: child pid for FORK/VFORK/CLONE events, `(exit_code<<8)`
  for EXIT, 0 for EXEC.
- **Event stops** — when the tracer set the matching option, the
  child stops *before running* on fork/clone (FORK=1/VFORK=2,
  distinguished by `CLONE_VFORK`), after exec image load
  (EXEC=4, before first user instruction), and before teardown on
  exit (EXIT=6, only while the tracer is alive). `wait4` encodes
  events as `(event<<16)|(SIGTRAP<<8)|0x7f`, cleared on resume.
  Children inherit the parent's tracer (correct Linux semantics);
  thread-clone events are not generated (process-level stops only).
- **`PTRACE_SYSCALL` + `PTRACE_GET_SYSCALL_INFO` (0x420e)** — a new
  per-process syscall-stop mode, entered only via `PTRACE_SYSCALL`
  resume and cleared by CONT/DETACH (a plain CONT must not stop at
  syscall boundaries — an early version of this slice got exactly
  that wrong and deadlocked traced children at their first syscall).
  Entry/exit stops record nr/args/ret/RIP/RSP on the thread;
  GET_SYSCALL_INFO copies the 88-byte struct and returns the Linux
  payload length per op (entry 80, exit 33, none 24). With
  `O_TRACESYSGOOD`, wait4 reports the stop as `SIGTRAP|0x80`.
  Seccomp early-return paths bypass the exit stop (documented).
- **`PTRACE_GETFPREGS`/`SETFPREGS`** — copy the 512-byte fxsave image
  to/from the stopped tracee's per-thread FPU buffer.
- **`PTRACE_SINGLESTEP` — FIXED (post-audit)** — implemented via `#DB`/TF:
  `crates/kernel/src/syscalls/misc.rs:3268,3322,3436-3464` (`PTRACE_SINGLESTEP`
  arms `X86_EFLAGS_TF`; `ptrace_resume()` clears TF on CONT/SYSCALL/DETACH) and
  `crates/kernel/src/interrupts.rs:266-287,478-496`. *(was: returned `EIO` with no
  `#DB`/TF path.)*
- **Descendant tracing:** traced children inherit the parent's tracer
  *and* its `ptrace_flags` (options follow the tracer relationship), are
  appended to the tracer's wait set so `waitpid` reports their FORK/EXIT
  event stops, and the tracer is woken on a traced descendant's final
  exit. Synthetic event stops consume their queued SIGTRAP on
  `PTRACE_CONT(sig=0)` so exec/fork-event parks don't re-stop after resume.
- **Verification:** `ptrace_probe` (SETOPTIONS validation, FORK +
  EXIT events with eventmsg checks, EXEC event, SYSCALL_INFO
  entry/exit around `getpid`) under the canary oracle — all PASS.

## 8. Known limitations / deliberate divergences

- OOM still panics via the global allocator's error handler on true
  heap exhaustion. Mitigations in place: cgroup `memory.max`
  enforcement on mmap/brk growth paths, frame-allocator double-free
  panics at the source. Full conversion to `ENOMEM`-returning
  allocation in hot paths is future work (see `docs/security.md`
  SEC-5).
- `flock` on non-regular files is an accepted no-op (see §2).
- `/proc/kmsg` is a snapshot, not a blocking stream (see §5).
- VFAT is read + partial-write; Ferrite's FAT32 is comparable in
  scope — no port needed beyond DragOS's existing implementation.
- virtio block/net synchronous waits still spin-wait (bounded budgets)
  under the device lock; converting them to IRQ-driven parking is
  future work alongside MSI-X delivery for the LinuxKPI transport.

## 9. Remaining Ferrite features

Refreshed 2026-12-20 against the tree. The 2026-12-08 audit that shaped
the old priority list was overtaken by the USB, sound, media and net
ports; per-driver detail lives in `artifacts/ports/` (`MSC-*.md`,
`SOUND-*.md`, `V4L2-*.md`, `UVC-*.md`).

### Already covered in DragOS

- **USB mass storage** (Ferrite `usb/msc.rs`) — xHCI bulk transfers,
  BOT/SCSI and `/dev/sd<a>`; see `artifacts/ports/MSC-*.md`.
- **Sound** (Ferrite `sound/`) — ALSA core plus AC97, HDA, virtio-snd
  and USB audio; see `artifacts/ports/SOUND-*.md`.
- **UVC webcam + V4L2** (Ferrite `usb/uvc.rs` and its V4L2 layer) —
  V4L2 `/dev/video*`, UVC isochronous capture, testcam and mmap
  buffers; see `artifacts/ports/V4L2-*.md` and `UVC-HARDEN-IMPL.md`.
- **IGC NIC** (Ferrite `net/igc.rs`) — Intel I225 in
  `crates/drivers-net/src/igc.rs`, wired from PCI init; compile-only
  (no IGC model in QEMU).

### Still missing
- **Dev-only instrumentation** (Ferrite LLVM PGO runtime `/proc/pgo`) —
  deliberately skipped, zero user value. (`/proc/prof` is not missing:
  the cycle-counter profiler was ported to `crates/kernel/src/prof.rs`,
  feature `prof`, off by default.)
- **Driver tails** — the remaining-work sections of each driver's IMPL
  report are authoritative (e.g. MSC latency and SCSI limits, HDA
  stream IRQs and mixer depth, USB-audio feedback, ALSA timer/seq
  nodes, UVC hardware-only verification, V4L2 sizing/alt details).

### Deliberate divergences

- **aarch64 port** (`crates/kernel/src/arch/aarch64/mod.rs:128-331`,
  `unimplemented!` M5–M7 stubs) — deferred by project decision; scaffold
  only and not part of the x86-64 ABI backlog.

- **NVIDIA modeset** (Ferrite `nvidia/` + `nv_rs/`) - deliberately
  rejected, not deferred: it cannot be tested without real hardware, and
  NVIDIA support is planned through the LinuxKPI route instead (the
  `drm-kpi`/`nvidia` scoping work; `nvdriver` is the Rust reference
  implementation). Intel, the nearer target, is scoped in
  `artifacts/intel-gpu/SCOPE.md` (xe with `DISPLAY=n` before i915).

- See §8 for the kept divergences (OOM panic, `flock` on non-regular
  files, `/proc/kmsg` snapshot, VFAT scope, synchronous virtio waits).
- kexec (320 `kexec_file_load`) remains unimplemented by project
  decision (see the document intro).

---
**See also:** [`README.md`](README.md) · [`linux-vs-dragos-compatibility.md`](linux-vs-dragos-compatibility.md) · [`architecture.md`](architecture.md) · [`tooling.md`](tooling.md)
