# Roadmap — DragOS Phased Milestones

Status key: `[x]` implemented + verified by guest probe/test ·
`[~]` in progress · `[ ]` planned (stub or doc only).

## Phase 1 — Bootable kernel core `[x]`
UEFI boot, memory map/HHDM setup, frame allocator, GDT/IDT, LAPIC
one-shot timer, ext4 root + tar initrd fallback, serial/VT console.

## Phase 2 — SMP scheduling & determinism `[x]` (one known flake)
Timer-preemptive SMP scheduler, lock-order invariants (AGENTS.md §1–10),
signal delivery, mm-lock. Open: ~1-in-5 boot compositor death from the
demand-page corruption class (demand_probe repro; fix in flight).

## Phase 3 — POSIX syscall surface `[x]` core, `[ ]` sweep
241/386 syscall numbers dispatched; core file/process/signal/epoll/
timerfd/futex/IPC behaviour verified by probes. Remaining: LTP-subset
measurement + partial-semantics audit (docs/TODO.md).

## Phase 4 — Filesystems & namespaces `[x]`, propagation `[ ]`
ext2/ext4/tmpfs/vfat/procfs/sysfs/cgroupfs; user/mount/pid/uts/ipc/net/
cgroup namespaces; real bubblewrap acceptance PASS.
Remaining: proper mount peer-group propagation (MS_SHARED/SLAVE/PRIVATE).

## Phase 5 — Networking `[x]` base, `[ ]` container networking
AF_UNIX (+SCM_RIGHTS/SO_PEERCRED), AF_INET/UDP via smoltcp, netlink
dumps. Remaining for Docker: veth/bridge creation via rtnetlink,
iptables/nftables, eBPF.

## Phase 6 — Graphics (DRM/KMS/VirtGPU) `[~]`
DRM uapi ABI-pinned to libdrm; virtio-gpu virgl + Venus Vulkan
(verified: RTX 3050 host enumeration); mywima compositor runs under GL.
Remaining: mywima --no-gl crash loop; Firefox GUI verification.

## Phase 7 — Modern async & security `[x]`
io_uring complete 6.12 opcode surface (Hybrid C workers + SQPOLL);
seccomp incl. USER_NOTIF; cgroups v2 (pids/memory enforced, cpu
accounted); vDSO timekeeping. Remaining: cpu bandwidth throttling,
io/hugetlb cgroup controllers, Verus proof linkage remediation.

## Phase 8 — Applications `[~]`
nginx static serving PASS; bubblewrap PASS; Firefox (official tarball):
passes startup/IPC/shmem setup, DOM output + GUI pixel verification open.
niri: binary fetch/evaluation pending (niri-wm/niri v26.04).

## Phase 9 — Container runtime readiness `[ ]`
Blocked on: overlayfs, eBPF, veth/bridge, filter rules, device cgroup
enforcement. Target order: runc `--network=none` + vfs storage first,
then bridge networking.

## Phase 10 — LinuxKPI / real hardware `[ ]` (plans written)
Clean-room LinuxKPI headers + Rust `extern "C"` shims + vendored LTS
drivers. Sequence: KPI core → virtio-net oracle → simpledrm →
virtio-gpu → real NICs/GPUs. Deferred: module loader phase 2, IOMMU,
true RCU, threaded IRQs, SR-IOV/RDMA/auxbus/PM, vmalloc semantics.
(Detail: docs/superpowers/plans/2026-12-05-linuxkpi-*.md)

## Phase 11 — Polish / parity `[ ]`
PTY/TTY Linux parity pass; procfs pidns-local translation; syscall
compliance sweep + LTP subset; ARM64 seam is doc-only
(docs/superpowers/plans/2026-12-05-arch-seam.md).
