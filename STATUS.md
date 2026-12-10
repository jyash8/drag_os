# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox: starts in seconds (dilation ~1.0×), real TLS/H2 traffic —
  but still crashes pid6 main/workers at ~15–50s in most runs
  (arena null-derefs, SIGILL on JIT code, stack 0x42-pattern) with
  teardown `capacity overflow` panics after. Root writer/corruption
  source UNPINNED after this session's long hunt; panic-handler
  stack dump now lands the allocation site next occurrence.
- Wave landed (see plans/2026-12-10-sched-state-exec.md): packed
  sched_state CAS word, claim-gated wakes, COW clear-flush-install,
  zero-page clobber fix, exec purge Dead, PageMeta refcount
  unification (COW_COUNTS deleted) + deferred carving, uaccess
  fixups, robust-futex walk, vmalloc recycling, slice-end arming,
  lock-free current (stage 1), try_sleep park CAS, GETEVENTS
  baseline fix, rq_self tree lifetime, signal guard-drop fix,
  sentinel routing in PF handler, stack Drop freeing, NMI/#MC IST.
- Niri render proof pending (blocked on FF stability first).

## Working / Verified
- Boot → SMP scheduler → draginit (PID 1) → shell (lib,main,smp,tasks.rs)
- Syscalls: 264/386 dispatched incl. full io_uring (probe completes;
  4 ops FAIL cleanly: FILES_UPDATE/EPOLL_CTL/EPOLL_WAIT/SPLICE)
- Namespaces + bubblewrap acceptance (fs/ns.rs, mount.rs; bwrap_accept PASS)
- cgroups v2 hierarchy + pids/memory (fs/cgroup.rs; cgroup_probe PASS)
- /proc + /sys pass (procfs.rs, sysfs.rs; proc_sys_probe PASS, flaky ~1/4)
- DRM/KMS + VirtGPU/Venus (drm/, virtio/gpu.rs; vulkansmoke PASS)
- AF_UNIX + SCM_RIGHTS + SO_PEERCRED, AF_INET/UDP via smoltcp (net.rs)
- vDSO timekeeping; seccomp incl. USER_NOTIF
- mmap correctness incl. MAP_SHARED fork, GROWSDOWN, beyond-EOF SIGBUS (mmap_probe PASS)
- PTY parity: VMIN/VTIN, packet mode, hangup/SIGHUP, group kill (pty_probe PASS)
- Verus: 414 proofs / 20 modules / 0 errors, pins 40/40 (§13)
- Ptrace options/events + SYSCALL_INFO (ptrace_probe PASS)
- Fault-path hardening: try_lock_spin snapshots, rt_sigaction restructure,
  loader retain-before-install, 4KiB stack guard slack (4 probes PASS)
- ext4 JBD2 recovery + write-path journaling (replay+ring verified)
- Ferrite batches: clock_settime, itimers, personality, creat/mknod/linkat, fadvise64, preadv(2), copy_file_range, execveat
- Correctness: utimensat, rt_sigpending/timedwait, setfsuid/gid, splice/tee/vmsplice, /dev/kmsg, pidfd, process_vm, cpio
- LinuxKPI (integrated): headers+shim crate, hooks/netdb/irq/pci/printk
- Canaries timer/demand/proc pass most runs (timer ~1/4 timeout flake,
  demand intermittent 300s hang ~1/6 runs — same lost-wake class)

## Broken / Blockers
- Firefox headless: pid6 crashes 15–50s (arena corruption signatures
  vary run to run); ~1/3 runs hang early at crashhelper exec stage.
  Suspects: remaining stale-TLB/aliasing window (mprotect loop,
  fork flush window, exec sibling window), not yet isolated.
- io_uring_probe: completes; 4 ops fail cleanly (see above) + shell
  echo EFAULT after DONE can starve harness marker (60s timeout).
- ALSA capture open hangs (playback PB_WRITE/PB_DRAIN PASS).
- 1-in-5 boot flake mitigated, needs soak.
- niri: first-render corruption FIXED (niri_launch PASS); session socket +
  grim work. Host QMP screendump = "no surface".
- mywima crash-loops under --no-gl (pre-existing).
- ~122 syscall numbers unimplemented; no measured LTP rate.
- Mount propagation no-op; procfs pids global-synthetic.
- No overlayfs/eBPF/veth/iptables → Docker cannot run yet.
- Security: docs/security.md (SEC-3 dumb-mmap ownership open).

## Next Step
1. Pin pid6 corruption: panic stk dump on capacity-overflow +
   ffsegvdiag at crash + idle thread dumps (all landed) → identify
   writer (stale-TLB vs refcount vs exec-sibling window).
2. Task 17: RawSpinLock wait-chain (lockdep-lite). Task 6 finish:
   revert spinlock TEMP-DIAG, GS stage-2 retry with bringup GS.
3. Firefox stable 150s+ → niri_session/niri_domain pixel proof.
4. USB: DRAGOS_USB_STORAGE=1 usb_storage_probe + HID regression.
