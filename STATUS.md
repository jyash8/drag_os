# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox: startup corruption chain FIXED (demand writeback poisoning of
  libgkcodecs — three-layer fix, disk verified clean). Headless now loads
  fully, stalls post-connect (~150 s, no DOM). Niri render proof pending.
- Ferrite wave-2 landed: prof (/proc/prof), NVMe write-fence policy,
  drm_sync (sync_file fds), IOAPIC+TSC-deadline, alloc-free dispatch.
- Scheduler step 3 DONE: per-CPU RB run queues are the live dispatch path
  (tick pop_front local-first, idle local/global/steal, wake_to_local,
  stopped-skip pick). GS-entry fault fixed (tick pick/enqueue source
  mismatch + idle-path churn). Canaries pass: timer/procsys/demand
  (timer still intermittently times out pre-existing).
- Ferrite sync tiers landed (eda5008): RawSpinLock + SleepMutex (ext4
  superblock/journal/inode), PCID shootdowns, per-socket poll wait
  queues, IRQ-driven virtio-net RX, MIN_RUN gate + AP slice rearm.
  Canaries green on the full set; Firefox dilation root remains
  cli-lock convoys on IRQ-path locks (SCHEDULER/FRAME_ALLOCATOR).

## Working / Verified
- Boot → SMP scheduler → draginit (PID 1) → shell (lib,main,smp,tasks.rs)
- Syscalls: 264/386 dispatched incl. full io_uring 65/65 (io_uring_probe PASS)
- Namespaces + bubblewrap acceptance (fs/ns.rs, mount.rs; bwrap_accept PASS)
- cgroups v2 hierarchy + pids/memory (fs/cgroup.rs; cgroup_probe PASS)
- /proc + /sys pass (procfs.rs, sysfs.rs; proc_sys_probe PASS)
- DRM/KMS + VirtGPU/Venus (drm/, virtio/gpu.rs; vulkansmoke PASS)
- AF_UNIX + SCM_RIGHTS + SO_PEERCRED, AF_INET/UDP via smoltcp (net.rs)
- vDSO timekeeping; seccomp incl. USER_NOTIF
- mmap correctness incl. MAP_SHARED fork, GROWSDOWN, beyond-EOF SIGBUS (mmap_probe PASS)
- PTY parity: VMIN/VTIME, packet mode, hangup/SIGHUP, group kill (pty_probe PASS)
- Verus: 414 proofs / 20 modules / 0 errors, pins 40/40 (§13; buddy/timer_wheel/sheaf added)
- Ptrace options/events + SYSCALL_INFO (ptrace_probe PASS)
- Fault-path hardening: try_lock_spin snapshots, rt_sigaction restructure,
  loader retain-before-install, 4KiB stack guard slack (4 probes PASS)
- ext4 JBD2 recovery + write-path journaling (fs/ext4/jbd2.rs; replay+ring commits verified)
- Ferrite batches: clock_settime, itimers, personality, creat/mknod/linkat, fadvise64, preadv(2), copy_file_range, execveat (ferrite_probe PASS)
- Correctness: utimensat, rt_sigpending/timedwait, setfsuid/gid, splice/tee/vmsplice, /dev/kmsg, pidfd, process_vm, cpio (correctness_probe PASS)
- LinuxKPI (integrated): headers+shim crate, hooks/netdev/irq/pci/printk
  wired, 53 symbols anchored (nm); virtio-net C oracle linked, dormant

## Broken / Blockers
- Firefox headless: loads fully, hangs after nsHttpChannel::Connect
  (AwaitingCacheCallbacks); no crash. Suspects: IPC poll wake, shootdown
  ack timeouts (acks=2/3 on -smp 4), content-process spawn.
- ALSA capture open hangs (playback PB_WRITE/PB_DRAIN PASS; syncfile_probe
  and proc_sys_probe PASS on wave-2 kernel).
- 1-in-5 boot flake mitigated, needs soak.
- niri: first-render corruption FIXED (niri_launch PASS); session socket +
  grim work (see niri_probe session). Host QMP screendump = "no surface".
- mywima crash-loops under --no-gl (pre-existing).
- ~122 syscall numbers unimplemented; no measured LTP rate.
- Mount propagation no-op; procfs pids global-synthetic.
- No overlayfs/eBPF/veth/iptables → Docker cannot run yet.
- Security: docs/security.md (SEC-3 dumb-mmap ownership open).

## Next Step
1. Firefox headless on the Ferrite-tier kernel → niri_session/niri_domain
   pixel proof. Remaining Ferrite gaps: tickless timer wheel (full),
   per-socket queues for unix/epoll, EEVDF parity slices.
2. USB: DRAGOS_USB_STORAGE=1 usb_storage_probe + HID regression.
3. Commit accumulated uncommitted tree. (HEAD eda5008)
