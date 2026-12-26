# Containers & LinuxKPI — gap analysis and roadmap

What it takes to run a real container runtime (runc / crun, then
Docker/containerd) on DragOS, and where the LinuxKPI driver work stands.
Companion: [`missing_syscalls.md`](missing_syscalls.md) (number-level
detail), [`security.md`](security.md), ROADMAP Phase 9/10.

## What already works (verified)

- **Namespaces**: user, mount, pid, uts, ipc, net (struct exists;
  `unshare(CLONE_NEWNET)` path), cgroup — all types present in
  `fs/ns.rs`, exercised end-to-end by real bubblewrap acceptance
  (`bwrap_accept` PASS: `--unshare-all` sandbox matches host ground
  truth pid/uid layout).
- **pivot_root / mount stacking**: `pivot_root(".", ".")` +
  `umount2(MNT_DETACH)` layer semantics proven by bubblewrap.
- **cgroups v2**: global hierarchy mountable at `/sys/fs/cgroup`,
  `pids` enforced at fork, `memory` enforced at anon mmap/brk,
  `cpu.weight/max/stat` accounted (`cgroup_probe` PASS).
- **Seccomp** incl. `USER_NOTIF`, `TSYNC`, `RET_TRAP`→SIGSYS
  (`seccomp_probe` PASS) — runc’s default profile shape is covered.
- **Capabilities**: `capget`/`capset` dispatched; user-namespace
  uid/gid mapping model exists (`verus/cred_mapping.rs`).
- **Process plumbing**: `clone3`, `waitid`, pidfd-adjacent signals,
  `/proc/<pid>/fd` magic symlinks, io_uring (full 6.12 opcodes).

## Gap matrix (what a runtime actually needs, in dependency order)

| # | Feature | Status | Why runtimes need it | Future module |
|---|---------|--------|----------------------|---------------|
| 1 | **New mount API** (`fsopen`/`fsconfig`/`fsmount`/`move_mount`/`open_tree`/`fspick`, `statmount`/`listmount`) | Stub `ENOSYS` arms exist | crun/runc ≥1.2 use it for safe, race-free mount setup; `statmount` replaces `/proc/self/mountinfo` scraping | `fsio::mount` |
| 2 | **Mount propagation** (`MS_SHARED`/`MS_SLAVE`/`MS_PRIVATE` peer groups) | No-op record only | Container rootfs bind propagation, Docker volume semantics | `fsio::mount` |
| 3 | **pidfd family** (`pidfd_open`/`pidfd_send_signal`/`pidfd_getfd`) | Stub `ENOSYS` | Race-free process signalling/supervision (runc uses pidfd when available, falls back to kill-by-pid) | `proc` |
| 4 | **`openat2` + `RESOLVE_*`** | Stub `ENOSYS` | Race-free path resolution (crun, containerd); `RESOLVE_IN_ROOT` for rootfs safety | `fsio` |
| 5 | **overlayfs** | Absent | The standard image layer filesystem (Docker/containerd default graphdriver) | `fsio::overlay` (new) |
| 6 | **veth pairs + bridge via rtnetlink** | Netlink *dumps* implemented; link creation absent | Default bridge networking (`--network=bridge`): veth end in container netns, bridge on host | `net` |
| 7 | **netfilter** (iptables/nftables) | Absent | Port publishing, NAT, default DROP policies | `net` (new `netfilter` sublayer) |
| 8 | **eBPF** (`bpf` syscall) | Absent | CNI plugins, observability, some runtimes’ probes | `bpf` (new) — largest single item |
| 9 | **cgroup devices controller** | Absent (ROADMAP Phase 7) | Device access policy for containers (default-deny device lists) | `fs/cgroup.rs` |
| 10 | **cgroup cpu bandwidth** (`cpu.max` enforcement beyond accounting) | Accounted, not throttled | CPU limits that actually throttle | `fs/cgroup.rs` |
| 11 | `landlock_*` | Stub `ENOSYS` | Optional sandboxing (not needed by runc; systemd-style units only) | `landlock` (new) |
| 12 | `userfaultfd` | Absent | CRIU checkpoint/restore only — defer | `mem` |

## Phased roadmap

- **Phase A — runc `--network=none` + vfs storage (discovery first).**
  Fetch a static runc/crun binary, stage a minimal rootfs (busybox),
  and run `runc run` end-to-end. Most of the classical surface already
  exists; this smoke test enumerates the real gaps empirically
  (expected first hits: pidfd or `openat2` probes falling back
  gracefully, mountinfo shape, `/proc/self/mounts` fidelity).
- **Phase B — mount API + pidfd + openat2.** Items 1–4 above. These
  unblock modern crun/runc paths properly instead of fallbacks, and
  `statmount`/`listmount` replace mountinfo scraping.
- **Phase C — overlayfs + propagation.** Item 5 + `MS_SHARED` peer
  groups, so image layers and volume binds behave like Docker.
- **Phase D — networking.** veth/bridge over rtnetlink on top of the
  smoltcp stack, then a netfilter subset (filter table + NAT for
  `-p` publishing). Design note: our net stack is smoltcp-centric;
  veth pairs are kernel objects that must plug into it — this is a
  design task, not just syscall plumbing.
- **Phase E — eBPF.** Verifier + JIT/interpreter is a project on its
  own; only needed for CNI/observability parity, not for basic
  container execution. Defer until A–D land.

## LinuxKPI status

**Plans only, no code yet** (2026-12-05 series in
`docs/superpowers/plans/2026-12-05-linuxkpi-*.md`). Decisions already
made there and in ROADMAP Phase 10:

- Clean-room headers (FreeBSD linuxkpi model), Rust `extern "C"`
  implementations over native primitives; vendored upstream drivers
  (LTS 6.12) + patch series, one small glue file per driver;
  static-first, opt-in features; firmware from initrd.
- Sequence: **KPI core → virtio-net oracle → simpledrm → virtio-gpu
  → real NICs/GPUs**, each a verification gate.
- Explicitly deferred in v1: module-loader phase 2, IOMMU, true RCU,
  threaded IRQs, SR-IOV/RDMA/auxbus/PM stubs, vmalloc semantics
  (see `2026-12-05-linuxkpi-support-list.md` §Non-goals).

Concrete first step when picked up: a compile-only `crates/linuxkpi`
skeleton (header tree layout + allocation/locking/wait primitives
with the debug-enforcement proposals from the support list), then
the virtio-net oracle port to prove the shim over smoltcp. This is
independent of the container track and can proceed in parallel.

## Security notes (container-relevant)

- The dumb-buffer mmap ownership issue (SEC-3 in `security.md`)
  matters more once containers exist: phys offsets are predictable
  and resolution is not owner-scoped — a container could mmap host
  framebuffers. Fix before multi-process container isolation is
  trusted.
- AF_UNIX bind without dir DAC (SEC-4) allows socket squatting on
  other users’ runtime dirs — relevant to container runtime sockets.
- Crash-loop resource leaks (SEC-5) apply to runtimes too: a
  container crash-looping the *runtime* must not wedge the kernel.

---
**See also:** [`README.md`](README.md) · [`security.md`](security.md) · [`linux-vs-dragos-fs.md`](linux-vs-dragos-fs.md) · [`missing_syscalls.md`](missing_syscalls.md) · [`architecture.md`](architecture.md)
