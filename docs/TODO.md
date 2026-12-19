# TODO — DragOS Desktop

## Open: the compositor still dies at startup about one boot in five

**Symptom:** the compositor (pid 3) dies during startup and the console
shows "Display output is not active." Two signatures have been seen:

* the original one: a null read in the dynamic loader,
  `UNRESOLVABLE USER PAGE FAULT: pid=3 cr2=0x8 rip=0x7f000000fde7`
  (`add rcx,[rsi+8]` with rsi zero);
* the current one: a null-ish **write** from inside a library,
  `pid=3 cr2=0x19 rip=0x700000213006 err=0x6` -- `err=0x6` is
  `P=0 W=1 U=1`, so the program itself wrote through a null pointer at
  offset 0x19. It lands immediately after *another* process finished an
  `execve` (`[execve] destroying old cr3`, `[exit_group] pid=2`).

The second signature is a *different* fault, so the first one may well be
fixed; the common factor is still "a page the kernel handed out was not
what the file contains".

**How the original signature was pinned down:** the loader's offset was
disassembled out of the guest image (`debugfs -R "dump
/lib/ld-linux-x86-64.so.2"`), which resolved `0x7f000000fde7` to
`_dl_relocate_object_no_relro+0x340`, i.e. `rsi = map->l_info[DT_SYMTAB]`
was NULL -- a library's dynamic section had been read as garbage. A
per-page kernel diagnostic then showed the zero pages belonged to
`/lib/libsystemd.so.0` and `/lib/libX11.so.6`; `debugfs -R "ex <424>"`
proved those pages were genuine holes in the file, so the reads were
*correct* and the corruption had to come from elsewhere.

**Fixed along the way** (all real, all wrong, none of them individually
proven to be the crash):

1. A file read that *failed* was mapped as a page of zeros.
2. A read that stopped in the *middle* of a page was mapped with a zeroed
   tail.
3. A failed *block-map* lookup in ext4 was reported as a *hole*.
4. The tmpfs DSO cache id was the address of a heap allocation, so a
   closed file's id was reused by the next file of the same size.
5. The ext2/ext4 cache ids were bare inode numbers. An inode number is
   unique only *within* a filesystem, and the guest mounts the root image,
   `disk2.img` and the initrd at once, so the same `(inode, offset)` named
   several files. Ids are now allocated centrally
   (`vfs::next_dso_id`) and combined per filesystem.
6. `dsocache::lookup()` returned a frame and released the lock; the caller
   then took the reference in a second call. A concurrent `release` (last
   unmap) or OOM `evict_lru` could free the frame in between, and the freed
   frame was then re-inserted and mapped. `lookup_and_retain` now does both
   under one lock, and the plain `lookup` is gone.

**Where to look next:** the frame lifetime of a file page across *process
teardown*. The current crash follows another process's `execve`/exit,
which is exactly when `destroy_address_space` walks the page tables and
calls `release_file_page_from_frame_dirty`. Three things there do not add
up:

* `mark_cow()` adds a COW-table count for a `FILE_CACHE` frame, but
  nothing ever subtracts one for it: `destroy_address_space`'s
  `FILE_CACHE` branch `continue`s before `free_leaf`, and
  `cow_write_fault` clears `FILE_CACHE` without a matching decrement. The
  table drifts upward; `free_leaf`'s underflow clamp keeps that from
  turning into a panic, and hides it.
* `retain_from_frame()` (fork) silently does nothing when the frame is not
  in `DSO_CACHE`, so the child can hold a mapping with no reference.
* `fork_address_space` shares `FILE_CACHE` PTEs directly, including
  writable ones, without converting them to COW.

A first experiment was run: **12 boots with `-smp 1`, all clean**, with
the compositor starting every time, against roughly 5 faults in 25 boots
at `-smp 2`. That is suggestive (the chance of 12 clean runs at the
two-CPU rate is about 7%) but it is **not** a proof of a race: with one
CPU the processes no longer overlap, and that hides a page-lifetime bug
just as well as it hides an actual race. What it does say is that the
fault needs concurrency to be observed, so the next step is to find the
specific shared object, not to read more code single-threaded.

Two concrete concurrency suspects, in the order worth checking:

* **No TLB shootdown.** Every PTE rewrite here -- `mark_cow`,
  `cow_write_fault`, the demand-paging install -- finishes with
  `invlpg`/`write_cr3`, which is local to the CPU that ran it. If another
  thread of the same process (on the other CPU) still holds a stale
  *writable* translation for a page that was just turned into a COW copy,
  its write lands in the DSO cache frame itself -- i.e. straight into a
  copy of a library file that every other process maps.
* **A `release` racing a map.** `destroy_address_space` of one process
  decrements cache refs while another process faults the same page; if the
  count is ever one short, the frame is handed back to the allocator while
  the other process still maps it. `retain_from_frame` doing nothing when
  the frame is absent from `DSO_CACHE` is the obvious way to become one
  short.

**Watch the harness when reproducing this.** `cargo run -p tools -- test`
leaves `/test_mode` on the root image, and a later manual boot then runs
the *test* shell instead of the compositor: no `KMS backend started`
line appears and there is never a fault, which reads exactly like "the
bug is gone". Run `build-fs` first (it regenerates `disk.img`), or
`debugfs -w -R "rm /test_mode" disk.img`. A soak that does not print
`backend=1` for most runs is measuring nothing.

**This is not only a compositor problem.** `cargo run -p tools -- test`
is green (20/20, repeated), but `... -- test --gl` is flaky: over several
runs, `drm_flip` and `rainbow` timed out once each, in different runs,
and each of them passed in the runs where the other failed. They are
dynamically linked GL clients, so the same fault reaches any process that
maps a handful of shared libraries. Treat a `--gl` timeout as this bug
before treating it as a GL regression.

(The `mpv_sdl` case that used to sit in that list was not this bug at
all: it ran a binary that is not in the guest and expected a string
nothing prints. It has been replaced by `venus_probe`, which checks the
Venus path and covers the ring-index fix -- see
`fix(virtgpu): honour the ring count a client declares`.)

**Note:** the compositor-side crash handler cannot help with a
kernel-detected fault, because the kernel kills the thread itself
(`exit_current_thread(139)`) rather than raising SIGSEGV. Delivering the
signal first would let the process print its own backtrace; that is
still open.

**2026-12-11 update:** the same exec-adjacent corruption signature
(rip=0 saved kernel frames at sibling execve, victim rotating) is now
the top Firefox blocker ("framezero", see Done block below). Suspect
this 1-in-5 compositor death is the same family (both land immediately
after another process's execve) — unproven; the frame-funnel
instrumentation now in tree (framegate/tick checks/PCP pop diag) will
catch it in the act on a compositor boot too.

## Fixed: an intermittent fault killed the compositor at startup

**Symptom:** in roughly one boot in five the compositor dies before it
finishes starting up. The guest then shows "Display output is not
active." on the console, because the kernel took the framebuffer back.

**What is known:**

* The kernel reports it:
  `UNRESOLVABLE USER PAGE FAULT: pid=3 cr2=0x700019848000,
  rip=0x7f000000fc63, err=111`.
* The faulting instruction pointer is in the **dynamic loader**
  (the interpreter is mapped at `0x7f00_0000_0000`), and the faulting
  write goes to `0x700019848000`, which is inside the **mmap region**
  (`mmap_base` is `0x7000_0000_0000`). So: the loader is writing to a
  file-backed mapping and the kernel cannot resolve the page.
* The kernel's DSO cache is the suspect. `file_demand_paging_fault()`
  looks the page up in the cache; on a miss it returns false, and the
  mapped-file branch has no way to re-read the file, so the fault is
  unresolvable. The cache is keyed by two different key spaces -- the
  inode for the mapped-file path and the vnode cache id for the regular
  file path -- and the frame-to-key reverse map is shared between them.
* The kernel does **not** deliver SIGSEGV for this: it calls
  `exit_current_thread(139)` itself, so the compositor's own crash
  handler never runs (the handler now avoids allocating, but it is not
  reached for a kernel-detected fault).

**How it was found:** the kernel's own fault dump (the PTE, the covering
VMA and the neighbouring-page walk) is printed to the debugcon log. It
showed the faulting instruction to be `add rcx,[rsi+8]` with rsi zero --
a null dereference inside the dynamic loader, on data the loader had just
read from a file. The demand-paging path read the page and *ignored the
result*: a read that failed left the buffer zeroed, and the zeroed buffer
was mapped as if it were the file's content.

**How it was fixed:** a read that failed, or that stopped in the middle
of a page, now fails the fault instead of being presented as file
content. Thirty consecutive boots without a crash, against roughly one
in four before.

**Note:** the compositor-side crash handler cannot help with a
kernel-detected fault, because the kernel kills the thread itself
(`exit_current_thread(139)`) rather than raising SIGSEGV. Delivering
the signal first would let the process print its own backtrace; that is
still open.


The "foot terminal content does not update" issue is **fixed**. The root
causes and fixes are recorded in the commit messages of
`mywima: keep the terminal alive and repaint it`,
`mywima: window lifecycle, keyboard focus and on-screen placement`,
`mywima: animate a window moving to its new place` and
`mywima: stop drawing a frame that shows nothing new`.

Summary of what was actually wrong (none of it was a compositor redraw bug):

1. **The client quit on `EAGAIN`.** `wayland_client`'s read guard returns
   `Err(WouldBlock)` when the socket has no data after all. The client
   treated that as fatal and exited, destroying its `xdg_toplevel` — so the
   terminal *disappeared* and stopped reacting to the keyboard. The compositor
   was fine; the client had left.
2. **The client deadlocked on its own buffer release.** It refused to draw
   again until the compositor released the buffer it had just committed, but
   a compositor only releases a buffer when the client commits a
   *replacement*. One frame, then a deadlock. The client now paces on
   `wl_surface.frame()` callbacks, which is the protocol-sanctioned "you may
   redraw now" signal.
3. **The compositor kept the keyboard focus on a dead surface.**
   `toplevel_destroyed` only fires on an explicit `xdg_toplevel.destroy`, and
   the `wl_surface` usually outlives it — so the dead window stayed in the
   workspace and the focus was never given back. The destroyed window is now
   removed explicitly.
4. **Windows could hang off the screen.** Floating windows were centred
   while their size was still unknown and were never re-clamped; the resize
   grabs had no upper bound and one of them clamped the position to a
   *negative* x.
5. **A window that says it is not resizable was tiled anyway.** xdg-shell has
   no "resizable" boolean, but the de-facto convention is
   `set_min_size(w, h) == set_max_size(w, h)`. Such a window now floats and
   is never configured outside the bounds the client declared.

## Completed this session
- Kernel: `reap_gpu_fences` try_lock + bounded `wait_for` (no system-wide freeze)
- Compositor: `flush_clients` no longer panics on dead sockets
- Compositor: grab-mode button release delivered (mouse works after drag)
- Compositor: status bar geometry fix (output_y offset)
- Compositor: border_gap 10 → 0
- Compositor: floating windows are re-mapped after a fullscreen/maximized
  window goes away (their location is remembered; `Space::unmap_elem` discards
  it, so they used to stay invisible forever)
- Compositor: a fullscreen/maximized window whose client died is detected in
  the render loop and dropped, so the screen is not left reserved for it
- Compositor: windows that declare a fixed size (`set_min_size == set_max_size`)
  float by default instead of being tiled
- Compositor: floating windows are centred on the output without hanging off
  the screen; tiled windows are clamped to the output; resizes are clamped to
  the output and to the 100px minimum
- Compositor: a window that moves to a new place (tiling, floating, a window
  appearing or disappearing) animates into it — position and size, over
  180ms by default (`animation_duration_ms`, 0 switches it off)
- Compositor: the idle frame rate went from ~48 fps to ~1 fps. The title bar
  and the clock are rasterised once instead of once per frame, and the
  terminal only redraws when its content changed
- Client: `EAGAIN` no longer treated as a fatal read error
- Client: redraw paced on frame callbacks instead of buffer release
- Client: one shared memory pool for the whole session (it used to be
  recreated on every resize, which meant a new file and a new set of pages
  for the compositor to map, for every frame of an animation)
- SDL test: handles `SDL_WINDOWEVENT_CLOSE` (close shortcut works)
- Async submit: attempted, reverted (caused regressions); sync path with mitigations retained

---

## Done 2026-12-11 — Firefox blocker batches I–VI + claim-first

Six verifier-passed batches (details in git log merges + audit docs):

- **Exec/frame lifetime**: cli-before-CAS RawSpinLock/SleepMutex
  acquires; purge classification — Dead-class only for provably
  guard-free sleepers, boundary death otherwise (closed the
  FRAME_TO_KEY/BLK_DEV guard-holder wedges); park-arm identity pops;
  `resume_frame_usable` framegate at all pick funnels + exit funnel +
  morph-tail shape check; late exec frame build + no_preempt pin;
  exec device-frame ownership (PageMeta DEVICE bit) + pre-exec VMA
  snapshot destroy; failed-exec mm restore. Audits:
  `docs/stack-zero-audit.md`, `docs/stackptr-writers-audit.md` (no
  provable lifetime hole in owned globs).
- **COW/fault**: CAS-classified ext zero-page + stack installs;
  phys-0 copy guard; CAS mark_cow; copy-form FILE_CACHE sentinel
  classified resident everywhere + PF pre-check routing (closed the
  ld.so GLOB_DAT write-loss behind FF's memset IFUNC crash);
  MADV_DONTNEED device-frame skip.
- **IO/net**: blk bounded Sleep-slice parks (lost-INTx IoWait class
  closed; pipelining still gated OFF pending retest); epoll
  ONESHOT + producer edge generations (ET drain-refill closed for
  pipes/unix/inet/eventfd/timerfd); AF_UNIX partial writes +
  EPIPE/SIGPIPE; io_uring CR3 via switch_mm helpers.
- **ABI/security**: MAP_DEVICE stripped from userspace mmap (was an
  arbitrary-phys RW primitive; fbtest.c relied on it — needs a
  /dev/fb0 route); futex WAKE_OP/bitset/robust-PI-bit masking, PI
  ops honest ENOSYS (full pi_state plan:
  `docs/futex-pi-audit-addendum.md`); sendmmsg + renameat2 flags +
  ext4 rename via link/unlink; ENOSYS-hit trace (TEMP-DIAG) — FF
  hits only rseq=334 ENOSYS in steady state (correct-by-design).
- **Sched/locks**: SleepMutex tid-keyed reentry (was cpu-keyed
  false panic); RawSpinLock waiter vruntime charge + voluntary-yield
  forced pick (return-address shim, AGENTS §16.15); shootdown
  per-round acks + ONLINE mask + frozen-heartbeat proceed;
  FRAME->vmas lock inversion dropped.
- **Allocator**: claim-first `in_pcp` CAS in all free paths
  (duplicate-free cross-path alias now panics instead of
  double-handing a frame, AGENTS §16.10); exec FS/GS zero +
  arch_prctl store-then-wrmsr; FP snapshot from target buffer.
- **vmstress**: FULL PASS incl EXECBURST+FORKCOW (~8s; was 600s
  timeout), phases reordered EXECBURST-first.
- **THP audit** (`docs/thp-maprange-audit.md`): all 33 map_range
  callers classified; `ensure_table` refuses HUGE since f7124a7 so
  no corruption-reachable site remains. Flip blocked on 3 semantic
  must-fixes (shmat fixed-addr, io_uring_mmap MAP_FIXED, fb_info
  Err propagation). Gate stays OFF.

**Remaining FF blocker — "framezero":** a saved kernel frame arrives
at iretq with rip=0/cs=8, victim rotating (shell/wrapper/FF-main —
whoever is parked at a sibling execve). Fully instrumented 2026-12-11
(framegate, tick checked-return, tick save-side, PCP pop, PageMeta
meta dump): no funnel fires, i.e. the frame is valid at every check.
Suspect same family as the compositor 1-in-5 signatures above
(exec-adjacent corruption; unproven). Next: pin the writer.

## Tracked follow-up sub-projects (committed 2026-12-05)

Spec: `docs/superpowers/specs/2026-12-05-pid1-reaping-design.md`
(sub-project 1: PID 1 protection + reaping — complete 2026-12-05:
`pid1_reap_probe` PASS, regression job_control/job_control_stop/epoll_basic/
nginx_server PASS, Verus 114/0 across nine modules — Task 6. Boot smoke:
Epiphany-startup wedge on both Task 6 boots — correlates with the serialized
TLB shootdown (0353b57, pre-dates this sub-project), not the PID1 changes;
see the Task 6 report for the cross-boot evidence).
The items below are out of scope for that spec but **must be
scheduled and completed after it lands**, each with its own
spec → plan → implementation cycle. Do not drop them silently;
tick off only when implemented and verified.

- [x] **2. draginit supervisor rework** — DONE 2026-12-05 (81c4988 +
  Task 2 commit): event-driven loop (SIGCHLD self-pipe — DragOS
  signalfd is a stub — + timerfd deadlines; 100 ms tick fallback),
  exponential per-service restart backoff (`backoff_cap_ms`, absent =
  fixed delay), working `on-failure` (both spellings), ≥60 s stable-run
  attempt reset. Verified: crash-loop unit (200 ms→5 s cap) ran 14× in
  a ~110 s boot window (vs ~500 fixed-delay), on-failure/exit-0 unit
  ran exactly once, units start in dependency order, regressions
  pid1/seccomp/vdso/job_control PASS, boots panic-free. Per-service
  stdio pipe prefixing deferred (stretch, spec §A).
- [ ] **3. Seccomp hardening** — audit install path
  (`no_new_privs`, CAP_SYS_ADMIN, TSYNC, RET_TRAP/SIGSYS delivery,
  USER_NOTIF decision) and tighten; extend Verus proofs.
  Progress 2026-12-05 (commit 0788d3f): audit Criticals/Highs fixed —
  fork inheritance, real seccomp_data args/IP, RET_ERRNO sign,
  RET_TRAP→SIGSYS, install range-validation + copy-first snapshot,
  no_new_privs/CAP_SYS_ADMIN gate; guest probe `seccomp_probe` PASS.
  Remaining: filter-count limits (decided: keep Linux's per-prog
  4096-insn cap only; no invented process-wide cap), Verus cBPF
  interpreter sequencing (load semantics + LOG/USER_NOTIF mapping
  modelled 2026-12-05; LD/JMP/ALU execution still unmodelled, I1).
  Done since: USER_NOTIF full listener protocol (NEW_LISTENER fd,
  RECV/SEND/ID_VALID ioctls, poll/epoll readiness, close-unblocks
  with -ENOSYS), SECCOMP_GET_ACTION_AVAIL + GET_NOTIF_SIZES ops,
  TSYNC accepted (filters are process-wide by construction).
- [x] **4. Cgroups v2** — DONE 2026-12-06: one global hierarchy
  (`fs/cgroup.rs`) with a mountable cgroup2 fs (boot-mounted at
  `/sys/fs/cgroup`; `mount -t cgroup2` roots at the caller's cgroup
  namespace, which CLONE_NEWCGROUP roots at the current cgroup).
  mkdir/rmdir, `cgroup.procs`/`threads` moves (membership computed
  by PROCESS_TABLE scan — nothing stored to desync),
  `cgroup.controllers`/`subtree_control` (with the no-internal-process
  rule), `cgroup.events`/`kill`/`freeze`, `/proc/self/cgroup`.
  Controllers: pids (max enforced at fork with -EAGAIN), memory
  (max enforced at anon mmap/brk with -ENOMEM; current = hierarchical
  anon+heap VMA bytes), cpu (weight/max stored + reported, stat
  usage accounted per tick; bandwidth throttling not enforced).
  Controller files are always present (Linux gates visibility on
  subtree_control enablement in the parent — deviation noted).
  Guest probe `cgroup_probe` PASS; regressions incl. bwrap_accept
  and io_uring_probe PASS.
- [x] **5. Bubblewrap acceptance** — DONE 2026-12-06 (4e717bb):
  `bwrap_stage` + `bwrap_accept` PASS — real host bwrap 0.13.1 runs an
  unprivileged (uid 1000) `--unshare-all --die-with-parent` sandbox
  end-to-end (userns maps incl. nested recursive mapping, tmpfs
  rootfs, pivot_root + old-root detach, /proc + /sys binds, payload
  `uid=1000 PID=2 BWRAP_ACCEPT_OK`, matching host ground truth).
  Regressions: `bwrap_test`, `pid1_reap_probe`, `seccomp_probe`,
  `job_control`, `vdso_probe` PASS. Gap-fix list is in the commit
  body (procfs idmaps, rtnetlink dumps, openat2, fchdir,
  mount canonicalization/pivot semantics, dentry invalidation).
- [ ] **6. Verus remediation** — audit 2026-12-05 (`/tmp/opencode/verus_audit.md`):
  all 9 modules verify (105 proofs, 0 errors, no axioms) but are unlinked
  hand-copies (C1: nothing pins proofs to kernel constants); C2 mounts
  vacuous, C3 sockets peer-cred lemma assumes its conclusion and kernel
  client `Connected` has `peer_cred=None` (`net.rs:1233`) contradicting
  §11, C4 signals unfolds definitions, C5 paging `pte_write` diverges
  from `page.rs`, C6 cred_mapping stub, C7 sysv_ipc divergent cases;
  I1 seccomp BPF `evaluate()` unmodelled, I2 mount_tree predicate too
  weak, I3 epoll pipe/depth divergences, M1 AGENTS §13 stale counts.
  Integrated into the pid1/reaping plan as Task 7
  (`docs/superpowers/plans/2026-12-05-pid1-reaping.md`).
- [x] **Kernel bugs found by Verus Step 6 audit** — FIXED 2026-12-05 (5bb9e01). (a) `fs/ns.rs`
  `map_uid`/`unmap_uid`/`map_gid` return identity for ANY empty map,
  contradicting the empty-child OVERFLOW_ID unit test/comment
  (`ns.rs:88-90,102-103,116-117,366-372`): fix mapping or fix test+comment
  to match intended semantics. (b) `sys_shmat` never increments
  `nattch` (`ipc/sysv.rs:196-245`; only creation + `fetch_sub` in
  `dec_nattch`): attach accounting broken, `shmdt` at nattch 0 wraps.
- [x] **Epiphany-boot wedge follow-up (gates bubblewrap acceptance)** —
  DONE 2026-12-06. Root-cause fix `e1a18f0` (per-process mm-lock,
  `tasks/mm_lock.rs`): fault paths take mm read, fork/exec-teardown/
  munmap/mprotect take mm write, closing the fork-vs-COW-fault torn-PTE
  race (and COW-count desync) that corrupted heap structures under
  Epiphany startup load (mode-A BTreeMap panic in inotify watches;
  slab poison + frame guards never fired because the writer was
  page-table-level, not allocator-level). Boot-smoke matrix complete
  (vv1–vv3 + final boots: Epiphany reached, zero panics/underflows);
  bubblewrap acceptance (item 5) green. The VK swapchain leak is a
  separate item (see Epiphany debug entry below).
- [x] **Ptrace permission audit** — DONE 2026-12-06 (6c49a08). Attach
  permission check landed 2026-12-05 (5bb9e01); the `pid=0` fail-open
  remainder is fixed: ptrace injection sites (PTRACE_KILL, CONT/DETACH,
  ptrace_stop) record the tracer pid, genuine kernel sends use the new
  `SI_KERNEL` code, and `queued_init_killstop_permitted` fails closed
  for pid-0 user sends.
- [x] **SA_NOCLDWAIT guest coverage** — DONE 2026-12-05 (5bb9e01, probe case 3b). Auto-reap NoCldWait arm and
  adoption-time (site b) auto-reap arms are code-reviewed only; add a
  handler+SA_NOCLDWAIT probe case (handler runs, wait4→ECHILD,
  /proc gone) before sub-project sign-off claims full coverage.
- [ ] **LinuxKPI deferred items** (explicitly deferred 2026-12-05 per
  `2026-12-05-linuxkpi-support-list.md` §Non-goals — do not build in
  KPI v1): loadable module loader phase 2 (also reconcile the
  `module/mod.rs` header vs dispatcher wiring discrepancy noted
  there), IOMMU support, true RCU grace semantics, threaded IRQs
  with dedicated threads, SR-IOV/RDMA/auxbus/PM driver stubs,
  `vmalloc`/`kvmalloc` large-object semantics. Revisit only when a
  concrete driver requires one.
- [ ] **Mount propagation (proper Linux peer-group model)** — today
  `MS_SHARED/MS_SLAVE/MS_PRIVATE` are accepted no-ops (`fs/mount.rs`
  constants only, no propagation). Implement peer groups + master
  links so mount/umount events propagate per Linux semantics
  (bwrap `--make-rshared/--make-slave` fidelity). Decided 2026-12-05
  as a standalone sub-project after io_uring.
- [ ] **procfs proper (pidns-local translation)** — procfs is
  global-synthetic (global pids in listings, no local translation).
  Bwrap acceptance (item 5) forced down payments: `/proc/sys/kernel/
  overflowuid|gid`, pid-targeted `uid_map/gid_map/setgroups`,
  interface dumps. Remaining: local-pid enumeration/lookup in
  child pidns, `/proc/<pid>/status` etc. Decided 2026-12-05 as a
  standalone sub-project after io_uring.
- [ ] **Syscall compliance sweep + LTP-subset measurement** — ~264/386
  syscall numbers dispatched, many partial-semantics.
  `docs/linux-vs-dragos-syscalls.md` tiers the missing by impact.
  Sweep: audit every partial handler against Linux 6.12, fix by
  impact; stage a small LTP subset (like bwrap staging) and record
  pass/skip/fail per category here. No measured LTP % exists yet.
  Method note (2026-12-11): the TEMP-DIAG `[enosys]` dispatch trace
  (mod.rs) measures what real workloads actually hit — Firefox in
  steady state hits only rseq(334) ENOSYS, which is correct-by-design
  (glibc falls back). Prefer trace-driven targets over the static list.
- [ ] **Browser graphics/content debug (Firefox now; Epiphany removed
  2026-12-06, 9c461b8)** — Epiphany/WebKit had `VK_ERROR_TOO_MANY_OBJECTS`
  + WebProcess crash loops; root causes found in
  `docs/epiphany-swapchain-investigation.md` (H4 frame-allocator
  free-list exhaustion was primary — fixed via sorted full coalescing;
  H1 deferred GEM_CLOSE ruled out by counters, H5/cleanup/counters
  landed 96427d6). Firefox (official tarball) staged in /usr/lib/firefox;
  verified 2026-12-11: reaches real HTTP/2 navigation activity
  (socket transport, PR_Write, ReadSegments) in good runs under the
  150s `--screenshot` oracle (FF159 removed `--dump-dom`; wrapper
  verifies PNG magic/size, host-side exit 0 + valid 1280x800 PNG with
  MOZ_WEBRENDER_SOFTWARE=1). TLS backend now staged (glib-networking
  disk-sync fixed in build-fs.sh). Remaining blockers, in order:
  (1) **framezero** — saved kernel frame rip=0 at exec churn, writer
  unpinned despite full funnel instrumentation (see Done block above);
  (2) FF-side first-data null-deref class (`OnDataAvailable`),
  root unpinned, masked until (1) clears; (3) occasional
  `VK_ERROR_TOO_MANY_OBJECTS` during GDK/Vulkan probe.
  Env matrix if needed: `GSK_RENDERER=cairo|gl`,
  `WEBKIT_DISABLE_DMABUF_RENDERER=1`, `LIBGL_ALWAYS_SOFTWARE=1`.
  Zen Browser inherits the same Gecko flags in principle; stock FF
  remains the target. After first clean load: niri pixel proof
  (host/QMP screendump), then THP flip (3 must-fixes above).
- [x] **io_uring completion (2026-12-06)** — Linux 6.12 opcode surface
  done: Hybrid C execution (inline NOP/restriction fast path in
  `consume_sq`, per-ring kernel workers with owner-mm pinning,
  SQPOLL poller thread), file/network/timeout/poll/buffer-ring/
  multishot/MSG_RING/ASYNC_CANCEL opcode groups, SINGLE_MMAP + CQE32,
  register audit (PROBE/RESTRICTIONS/EVENTFD/ENABLE_RINGS/
  FILES_UPDATE/UNREGISTER_*; constants corrected to Linux numbering),
  `-EOPNOTSUPP` for URING_CMD. Final coverage pass added the last 19
  opcodes (FILES_UPDATE, EPOLL_CTL/WAIT, SPLICE/TEE, the *AT pathname
  group via new `sys_linkat`, xattr group -> `-EOPNOTSUPP` on this fs,
  WAITID via new `sys_waitid`, FUTEX_WAIT/WAKE/WAITV, FIXED_FD_INSTALL)
  plus tmpfs hardlink support (`FileNode::link` + weak-self recovery);
  all 65 opcodes now have handling. Guest probe `io_uring_probe`
  covers ~70 markers incl. CQ overflow backpressure, fork during
  in-flight read, and close-cancel; regressions green (pid1_reap,
  seccomp, vdso, job_control, epoll_basic, sendfile). Known v1
  simplifications:
  LINK_TIMEOUT chain expiry approximated as a plain timeout; SQPOLL
  poll granularity is 1 tick (`sq_thread_idle` not honoured as a park
  duration); the shared pbuf-ring mmap page is not populated (buffer
  ids come from CQE flags only); SQE128/NO_MMAP setups return -EINVAL.

## mm read held across blocking file I/O (fault path) - leak

Evidence (2026-12-16): `[mm-lock] READ->WRITE UPGRADE ... at mem.rs:69
(read held since memory/filemmap.rs:1080) holder_alive=true same_thread=true`,
reproduced intermittently under the mywima_apps test. `[mmtrail]` shows a
thread resumed to USER (cs=0x23) while the read was still counted, and later
syscalls inherit it; a wild jump in llvmpipe JIT code coexists. The kernel
ELF keeps symbols (`file` says not stripped), so panic stacks are
symbolizable via addr2line.

Plan (do not half-apply):
1. Move the mm read guard out of `dispatch_demand_fault`'s whole-dispatch
   scope: take it for the snapshot/revalidate phases, drop it around
   `prefetch_fault_block` and the `read_file_page` call in
   `file_demand_paging_fault` (filemmap.rs:918), which can park on disk I/O.
2. Re-take the read for the cache insert and `demand_paging_fault_use_frame`
   install phases and re-run the existing identity revalidation
   (`reverified`, filemmap.rs:929) after re-acquiring - the VMA may have
   changed while unlocked.
3. Keep the fault-around loop's invariants in mind: it documents that the
   mm-read lock is held across the whole dispatch. Either move it under the
   re-acquired guard or reduce it to per-page revalidation.
4. Regression gates: mounttest, kms_fault, mywima_apps capture, firefox boot,
   plus a boot loop for the intermittent upgrade panic.
5. Remove the TEMP-DIAG `[mmtrail]`/`[ext4-diag]`/`[vmap]` prints once green.

## Session findings 2026-12-16 (post-swarm batch)

### mywima render (active goal)
- Present path PROVEN: atomic commits carry real dumb buffers (fb 8/12,
  rids 1/2) and `primary_plane_update ok=true`. The black screen is the
  RENDERED CONTENT, not scanout delivery.
- Content is black in most captures; the wallpaper appeared once (with a
  36-row black band at the top). Client textures reported black.
- Mesa debug (`MESA_DEBUG=1 LIBGL_DEBUG=verbose`) reports no GL errors.
- fbcap evidence is unobtainable so far: the guest fbcap hangs or its PPMs
  do not persist; with snapshot=on guest writes are discarded by design.

### mm read leak / READ->WRITE UPGRADE
- `same_thread=true` compares the Thread heap address, but Thread objects
  are Arc-allocated and can be reused after free -> the verdict is NOT
  conclusive for tid reuse. The strong-Arc holder (swarm track mmlock-hold)
  removes that ambiguity.
- Acquire sites observed: memory/filemmap.rs:1080 (file fault dispatch) and
  memory/space.rs:3188 (demand_paging_fault_ext). The leak is therefore not
  file-specific.
- [mmtrail] TO-USER-RESUME (cs=0x23) fires repeatedly for several tids, and
  [mmtrail] TO-USER at syscall exit fires too - but resume_with_signals runs
  on every dispatch, so a park/preempt resume also matches; only a
  live-thread vs dead-thread identity check separates the cases.
- The file-fault refactor (I/O outside mm read, revalidation after) did NOT
  eliminate the panic in validation runs.

### gfx-parity (verified report artifacts/gfx-parity/REPORT.md)
- No 100% parity. UAPI surface complete. Ranked substrate gaps: no
  dma_resv/implicit fences; global out-fence cascade; in-fence/in-syncobj
  not honored; synchronous masked busy-wait submit. Genuine bugs B1-B4
  (hostmem BAR leak, VIRTGPU_WAIT poisoned by unrelated fences, ...).

### Disk / build
- disk.img staging: QEMU snapshot=on (guest writes discarded), sentinel
  checked sync with one retry, no stamp on a broken image. /bin on disk is a
  curated 16-file set by design, not a partial mirror.

## 2D shadow scanout for the virtio-gpu display (planned 2026-12-18)

Why: `[xfer-diag]` proves the 3D scanout host texture holds the composited
frame (`nonzero=1024000/1024000 first=ff141218`), yet the user sees black -
the residual fault is QEMU's GTK/virgl UI blit (see
`artifacts/qemu-src/UI-BLIT-PROPOSAL.md`; HMP screendump under egl-headless
answers `no surface`). The text console proves the virtio-gpu 2D scanout
displays correctly, so mirroring the 3D frame into a 2D scanout renders.

Plan (kernel, `drivers/drm/virtgpu_plane.rs` + `drm/mod.rs`):
1. Lazy per-output shadow state: `{ rid: u32, w: u32, h: u32 }` in a static,
   allocated from the DRM id allocator on first 3D present.
2. Create the 2D resource once (`VirtioGpuDriver::create_resource_2d`,
   gpu.rs:1008) with the dumb 2D format and ATTACH_BACKING of the SAME guest
   frames as the 3D dumb buffer (`db.phys`, `db.pages`) - no extra memory,
   no memcpy: after TRANSFER_FROM_HOST_3D the pages hold the frame.
3. Per 3D present: `transfer_from_host_3d(rid3d, full, 0, 0, pitch, 0)`
   (proven working), then `transfer_to_host_2d(shadow, full, 0)` (2D upload
   from the aliased pages), `set_scanout(output, shadow_rid, rect)` (once,
   or on size change), `flush_resource(shadow_rid, full)`.
4. Gate behind the existing 3D branch; keep the 3D flush for the GL path.
5. Verify with `mywima_apps_virgl --gl`: the window must show the desktop
   (2D scanout), not black. Remove the [xfer-diag] bounded diag afterwards.
Risks: QEMU may reject a second resource aliasing attached pages (test);
scanout id ownership when switching between 3D and shadow resources must be
strictly serialized under GLOBAL_VIRTIO_GPU (already held at the commit).

## Page-fault GPR capture (planned 2026-12-18)

Goal: `[ffsegvdiag]` should print the faulting instruction's source registers
(rdx/rax/rdi/rsi) and classify each against the VMA dump, to pin the shared
wild-pointer crash (mywima JIT + non-JIT libgallium `movss`, firefox).

Why it is not a one-line diag: `page_fault_handler` is a plain
`extern "x86-interrupt"` fn (interrupts.rs:570) with no naked GPR-saving stub,
so the interrupted GPRs live in compiler-chosen prologue slots, not a known
layout.

Plan (sensitive entry point - do as its own reviewed change, with boots):
1. Add a naked `page_fault_entry` in interrupts.rs mirroring the timer stub
   (time.rs): push the 15 GPRs (r15..rax, AGENTS §4 order) ON TOP of the #PF
   error code slot, then `mov rdi, rsp` and call the Rust inner handler.
2. Inner handler takes `*mut CpuContext`, reconstructs the InterruptStackFrame
   from the iretq frame at `ctx + 15*8 + error-code word`, and keeps the
   existing swapgs discipline (`from_user` from the saved CS).
3. Port every `stack_frame` use in the current handler to the reconstructed
   frame; keep behaviour byte-identical for the resolve path.
4. In `[ffsegvdiag]`, print rdx/rax/rdi/rsi from the context and run the same
   VMA classification used for cr2.
Verification: boot the shadow-enabled desktop, archive the first wild-pointer
crash, and check that the `.text` bytes at rip still decode to the same
instruction with the new dump.
