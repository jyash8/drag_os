# STATUS: IMPLEMENTED — this plan describes a feature now present in the kernel source.
# Archived under plans/done/ so it is not mistaken for pending work. See docs/superpowers/PROGRESS.md.

---

# Sandbox Namespaces Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make real `bubblewrap` (bwrap) work end-to-end in DragOS so glycin's image loaders run in an honest sandbox and NetSurf renders web content. Adds user, mount, pid, uts, ipc, net, and cgroup namespaces, per-process filesystem root, mountable pseudo-filesystems, seccomp cBPF, and credential/capability plumbing — never reporting success for an operation not performed.

**Architecture:** New `crates/kernel/src/fs/ns.rs` namespace objects on `Process`; `clone`/`unshare` create/copy them; `mount`/`pivot_root`/`chroot` operate on a per-process root keyed by physical paths; pseudo-filesystems (`proc`, `dev`, `tmpfs`, `devpts`) become mountable trees; `crates/kernel/src/arch/x86_64/syscalls/seccomp.rs` is a real cBPF interpreter evaluated in the syscall dispatcher; `crates/kernel/src/net/mod.rs` gives each net namespace its own smoltcp interface/socket set. Lock order preserved (`SCHEDULER → CPUS[k] → wait-queues → process.lock()`; namespace locks innermost, taken only after `process.lock()` is dropped).

**Tech Stack:** Rust (no_std kernel, `spinlock`, `smoltcp`), x86-64, guest test C (`initrd/sandbox_test.c`), host QEMU + glycin.

**Spec:** `docs/superpowers/specs/2026-11-18-sandbox-namespaces-design.md` (commit d32e0f6)

## Global Constraints

- AGENTS.md invariants: lock ordering; never hand-write DRM UAPI numbers; no syscall success without effect; `current_thread()` clone requires `set_current_thread()` write-back; timer one-shot rearm.
- Every new kernel crate/struct is `#[repr(C)]`-safe where ABI-adjacent; no allocation in seccomp evaluation loop.
- Network: initial namespace keeps virtio-net + 10.0.2.15/24; new namespaces are loopback-only smoltcp stacks.
- cgroups do not exist in this kernel; `mount -t cgroup2` → `ENODEV`.
- SysV IPC API is not implemented; IPC namespace owns empty tables.

## Review Focus (uncovered failure modes → owning task)

1. **PID inside vs outside namespace:** a process must not address another namespace's member by its local PID → Task 4 tests `getpid()==1` in a cloned PID namespace and that external kill by local pid fails.
2. **Bind-mount over `/proc` then `pivot_root`:** pre-pivot `/proc/self/fd/N` targets must still resolve after pivot (physical keys) → Task 7 test does pivot then reads `/proc/self/fd/N`.
3. **Seccomp fail-closed:** an unrecognized `RET_*` action kills the process → Task 8 test installs such a filter and expects `SIGSYS`/termination.
4. **Mount read-only remount:** writes through an `MS_RDONLY|MS_REMOUNT|MS_BIND` mount → `EROFS` → Task 7 test.
5. **Loopback-only new netns:** no route to external host → `ENETUNREACH` → Task 9 test.
6. **No namespace fd leak via setns:** `setns` → `ENOTSUP` → Task 5 test.

---

## Phase V — Formal Verification (Verus)

Verus models the core algorithms abstractly (standalone `.rs` files verified with the `verus` binary, not the kernel crate itself, since the kernel is `no_std` with complex deps). Each model proves a safety property; the kernel implementation is then tested against the model via the runtime tests in Phases 1–5.

### Task V.1: Mount tree state machine

**Files:**
- Create: `docs/superpowers/verus/mount_tree.vrs`

**Interfaces:**
- Consumes: nothing.
- Produces: Verus model of `mount`/`umount2`/`pivot_root` on a mount tree; predicates `no_cycles(tree)`, `root_escapes(tree, path)`.

- [ ] **Step 1:** Write Verus model: mount tree as a map from mountpoint → (source, fstype, flags, parent); `mount` operation adds/replaces; `umount2` removes; `pivot_root` swaps root. Prove `no_cycles` is invariant under all three ops.

Run: `verus docs/superpowers/verus/mount_tree.vrs` → Expected: FAIL (file doesn't exist)

- [ ] **Step 2:** Implement model + `no_cycles` invariant proof.

Run: `verus docs/superpowers/verus/mount_tree.vrs` → Expected: PASS (verified)

- [ ] **Step 3:** Commit.

```bash
git add docs/superpowers/verus/mount_tree.vrs
git commit -m "verify(sandbox): mount tree no-cycles invariant"
```

### Task V.2: Path resolution stays within root

**Files:**
- Create: `docs/superpowers/verus/path_resolution.vrs`

**Interfaces:**
- Consumes: mount tree model (Task V.1).
- Produces: Verus model of path resolution; predicate `resolves_within_root(root, tree, path)`.

- [ ] **Step 1:** Write Verus model: resolution walks components, crosses mount points via bind mounts, applies `pivot_root` new root. Prove that for any path, resolution never yields a vnode outside the current root (modulo bind mounts explicitly placed there).

Run: `verus docs/superpowers/verus/path_resolution.vrs` → Expected: FAIL

- [ ] **Step 2:** Implement model + proof.

Run: `verus docs/superpowers/verus/path_resolution.vrs` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add docs/superpowers/verus/path_resolution.vrs
git commit -m "verify(sandbox): path resolution stays within root"
```

### Task V.3: Seccomp evaluation fail-closed

**Files:**
- Create: `docs/superpowers/verus/seccomp.vrs`

**Interfaces:**
- Consumes: nothing.
- Produces: Verus model of seccomp filter stack evaluation; predicate `fail_closed(filters, nr)` → every filter must return ALLOW, unknown actions → KILL.

- [x] **Step 1:** Write Verus model: filter list, evaluation order, actions (ALLOW/ERRNO/TRAP/KILL/unknown). Prove that if any filter returns non-ALLOW, the syscall does not proceed; unknown actions kill.

Run: `verus docs/superpowers/verus/seccomp.vrs` → Expected: FAIL

- [x] **Step 2:** Implement model + proof.

Run: `verus docs/superpowers/verus/seccomp.vrs` → Expected: PASS (verified; `docs/superpowers/verus/seccomp.vrs`)

- [ ] **Step 3:** Commit.

```bash
git add docs/superpowers/verus/seccomp.vrs
git commit -m "verify(sandbox): seccomp fail-closed"
```

### Task V.4: Credential mapping monotonicity

**Files:**
- Create: `docs/superpowers/verus/cred_mapping.vrs`

**Interfaces:**
- Consumes: nothing.
- Produces: Verus model of uid/gid map (inside→outside extents); predicate `map_monotonic(map)` → mapping never maps two inside ids to the same outside id, never maps outside root uid back in without explicit map entry.

- [ ] **Step 1:** Write Verus model: id extents, `kuid_map(uid)` / `kuid_unmap(kuid)`. Prove monotonicity and that unmapped ids map to overflow (65534).

Run: `verus docs/superpowers/verus/cred_mapping.vrs` → Expected: FAIL

- [ ] **Step 2:** Implement model + proof.

Run: `verus docs/superpowers/verus/cred_mapping.vrs` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add docs/superpowers/verus/cred_mapping.vrs
git commit -m "verify(sandbox): credential mapping monotonic"
```

---

## Phase 1 — Namespace core objects + Process plumbing + clone/unshare

### Task 1.1: Namespace object structs

**Files:**
- Create: `crates/kernel/src/fs/ns.rs`

**Interfaces:**
- Consumes: nothing (new module).
- Produces: `UserNamespace`, `MountNamespace`, `UtsNamespace`, `PidNamespace`, `IpcNamespace`, `NetNamespace`, `CgroupNamespace` with the locks and fields from the spec section 4.1 (uid/gid maps as `Vec<IdExtent>`, mount vector, hostname, pid members map, net iface/sockets, empty tables).

- [ ] **Step 1:** Write unit tests in `crates/kernel/src/fs/ns.rs` asserting default constructed namespaces have empty maps/lists and `owner_kuid == 0`, `hostname == "localhost"`, `next pid == 1`.

Run: `cargo test -p kernel fs::ns` → Expected: FAIL (module/test not found)

- [ ] **Step 2:** Implement `ns.rs` with the structs, `IdExtent`, `default()` constructors, and helper `userns_map(userns, uid) -> u32` / `unmap(userns, kuid) -> u32` (identity mapping when maps empty).

Run: `cargo test -p kernel fs::ns` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/fs/ns.rs
git commit -m "feat(sandbox): add namespace object structs"
```

### Task 1.2: Process namespace fields + root

**Files:**
- Modify: `crates/kernel/src/tasks.rs` — `Process` struct gains `root`, `userns`, `mntns`, `utsns`, `pidns`, `ipcns`, `netns`, `cgroupns`, `no_new_privs`, `pdeath_sig`, `seccomp`.
- Modify: `crates/kernel/src/tasks.rs` — `Thread::new`/`clone` init all namespace `Arc`s from parent; `fork` clones them.

**Interfaces:**
- Consumes: namespace structs from Task 1.1.
- Produces: `Process::default_root_ns()` constructor; thread/clone init.

- [ ] **Step 1:** Test: a freshly created process has `root == "/"`, all namespace `Arc`s non-null, and `fork()`ed child shares them (`Arc::ptr_eq`).

Run: `cargo test -p kernel tasks::ns_default` → Expected: FAIL

- [ ] **Step 2:** Add fields and constructors; root-namespace builder called from `kernel_main`/init for the initial process.

Run: `cargo test -p kernel tasks::ns_default` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/tasks.rs
git commit -m "feat(sandbox): namespace fields on Process + root"
```

### Task 1.3: clone/unshare namespace transitions

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — `sys_clone` `CLONE_NEW*` arms replace namespace `Arc`s; `CLONE_NEWUSER` unprivileged, others require `CAP_SYS_ADMIN`; NEWPID child = local pid 1.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/mod.rs` — nothing new (clone already dispatched at 56/435).
- Modify: `crates/kernel/src/arch/x86_64/syscalls/misc.rs` — `sys_unshare` applies same transitions to caller (returns 0, EINVAL on unknown flags).

**Interfaces:**
- Consumes: `Process` namespace fields (Task 1.2), `perm::caps` check helper.
- Produces: `sys_clone`/`sys_unshare` namespace transitions; `clone(CLONE_NEWUSER|...)` child usable.

- [ ] **Step 1:** Test: `clone(CLONE_NEWUSER)` child has a distinct `userns` `Arc` from parent; `clone(CLONE_NEWPID)` child `getpid() == 1`; clone with unknown flag → `EINVAL`.

Run: `cargo test -p kernel syscalls::clone_ns` → Expected: FAIL

- [ ] **Step 2:** Implement clone/unshare transitions.

Run: `cargo test -p kernel syscalls::clone_ns` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/proc.rs crates/kernel/src/arch/x86_64/syscalls/misc.rs
git commit -m "feat(sandbox): clone/unshare namespace transitions"
```

### Task 1.4: setns + clone3 validation

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/misc.rs` — `sys_setns` returns `ENOTSUP`.

**Interfaces:**
- Consumes: nothing.
- Produces: `sys_setns` → `ENOTSUP`.

- [ ] **Step 1:** Test: `setns(fd, nstype)` → `ENOTSUP` (never lies).

Run: `cargo test -p kernel syscalls::setns` → Expected: FAIL

- [ ] **Step 2:** Return `ENOTSUP`.

Run: `cargo test -p kernel syscalls::setns` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/misc.rs
git commit -m "feat(sandbox): setns returns ENOTSUP"
```

---

## Phase 2 — Filesystem root, mount table, pseudo-filesystems as mounts

### Task 2.1: Physical-path path resolution + Process.root

**Files:**
- Modify: `crates/kernel/src/fs/mod.rs` — `lookup`/`lookup_relative_to_checked` prefix absolute paths with `root`; `cwd` stays physical; `getcwd` strips `root`.
- Modify: `crates/kernel/src/fs/mount.rs` — mount keys stay physical paths; `resolve_mount_current` unchanged keys.

**Interfaces:**
- Consumes: `Process.root` (Task 1.2).
- Produces: physical path resolution; initial namespace (`root == "/"`) byte-for-byte unchanged.

- [ ] **Step 1:** Test: open `/etc/hostname` with `root="/"` resolves as before; with `root="/sandbox"` and `chroot` not yet set (manual root override in test) resolves `/sandbox/etc/hostname`.

Run: `cargo test -p kernel fs::root_resolve` → Expected: FAIL

- [ ] **Step 2:** Implement root prefixing with fast path `root == "/"`.

Run: `cargo test -p kernel fs::root_resolve` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/fs/mod.rs crates/kernel/src/fs/mount.rs
git commit -m "feat(sandbox): physical-path resolution with Process.root"
```

### Task 2.2: MountRoot enum + mountable pseudo filesystems

**Files:**
- Modify: `crates/kernel/src/fs/mount.rs` — `Mount.root` becomes `MountRoot { Fs, VNode, Proc, Dev }`; `mount()` handles target existence, `/proc/self/fd/N` target resolution via fd path, `MS_BIND` file/dir, `MS_REMOUNT|MS_RDONLY` read-only bit, `nosuid/nodev/noexec` storage/enforcement, `CAP_SYS_ADMIN` gate.
- Modify: `crates/kernel/src/fs/mod.rs` — mount resolution dispatches `MountRoot::Proc`/`Dev` by rel path; `MountRoot::VNode` returns the bound vnode directly.

**Interfaces:**
- Consumes: `OpenFile.path` (already recorded at open, fsio.rs:320), `perm::CAP_SYS_ADMIN`.
- Produces: `mount(ft, source, flags)` pseudo + bind; `umount2` removal.

- [ ] **Step 1:** Test: `mount("tmpfs","/tmp","tmpfs")` then open `/tmp/file` works; bind-mount `/usr` over `/mnt/usr` then read a file; `MS_RDONLY` remount then write → `EROFS`; non-admin bind → `EPERM`.

Run: `cargo test -p kernel fs::mount_ops` → Expected: FAIL

- [ ] **Step 2:** Implement mount/umount for tmpfs, bind, remount-read-only.

Run: `cargo test -p kernel fs::mount_ops` → Expected: PASS

- [ ] **Step 3:** Test: proc/dev dispatch — `mount("proc","/proc","proc")` then open `/proc/self` and `/proc/self/fd/0` resolve; `mount("dev","/dev","devtmpfs")` then `/dev/null` readable.

Run: `cargo test -p kernel fs::mount_ops` (added assertions) → Expected: PASS (extend same task's test file)

- [ ] **Step 4:** Commit.

```bash
git add crates/kernel/src/fs/mount.rs crates/kernel/src/fs/mod.rs
git commit -m "feat(sandbox): MountRoot + mountable proc/dev/tmpfs"
```

### Task 2.3: tmpfs symlinks + device nodes

**Files:**
- Modify: `crates/kernel/src/fs/tmpfs.rs` — `TmpFsNode` gains `Symlink(target)` and `Device(kind)`; `lookup` resolves symlinks (bounded depth); `stat` reports mode; read/write dispatch device behaviors.

**Interfaces:**
- Consumes: nothing new.
- Produces: tmpfs symlink/device support for `--dev` and symlinkat.

- [ ] **Step 1:** Test: create symlink `a -> b`, read it back; create device `null`, read → EOF.

Run: `cargo test -p kernel fs::tmpfs_symlink_dev` → Expected: FAIL

- [ ] **Step 2:** Implement symlink/device node kinds.

Run: `cargo test -p kernel fs::tmpfs_symlink_dev` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/fs/tmpfs.rs
git commit -m "feat(sandbox): tmpfs symlinks + device nodes"
```

### Task 2.4: procfs tree + self/fd + uid/gid_map/setgroups

**Files:**
- Create: `crates/kernel/src/fs/procfs.rs` — real proc tree: `self`, `self/fd/N` (fd's recorded path), `self/uid_map`, `self/gid_map`, `self/setgroups` (writable, update userns), existing `asound` entries.
- Modify: `crates/kernel/src/fs/mod.rs` — route `proc/` through procfs tree instead of hardcoded arms (keep `/proc` itself and `/proc/self` directory arms for compatibility, then procfs for deeper).

**Interfaces:**
- Consumes: `OpenFile.path`, userns map helpers (Task 1.1).
- Produces: proc tree mountable; `uid_map`/`gid_map` write updates current userns (single extent, `setgroups` deny allowed).

- [ ] **Step 1:** Test: open `/proc/self/fd/N` returns the fd's target vnode; write `0 1000 1` to `/proc/self/uid_map` then `getuid()` reports mapped id; `setgroups` deny.

Run: `cargo test -p kernel fs::procfs` → Expected: FAIL

- [ ] **Step 2:** Implement procfs tree + writable map files.

Run: `cargo test -p kernel fs::procfs` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/fs/procfs.rs crates/kernel/src/fs/mod.rs
git commit -m "feat(sandbox): procfs tree with self/fd and uid/gid maps"
```

### Task 2.5: chroot, pivot_root, mknodat, symlinkat, uname/sethostname

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/fsio.rs` — `sys_chroot` sets `root`; add `sys_pivot_root(new, put_old)` sets `root` + records old root at `put_old`; add `sys_mknodat`/`sys_symlinkat` (tmpfs leaf creation); add `sys_umount2` removal support.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/mod.rs` — dispatch `pivot_root` 155, `mknodat` 259, `symlinkat` 266.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — `sys_uname` reports `utsns.hostname`; add `sys_sethostname`/`sys_setdomainname` (170/171).

**Interfaces:**
- Consumes: mount table (Task 2.2), procfs (Task 2.4), utsns (Task 1.1).
- Produces: chroot/pivot_root/mknodat/symlinkat/uname/sethostname.

- [ ] **Step 1:** Test: `chroot("/sandbox")` then `/` resolves under sandbox; `pivot_root(new, old)` then old root reachable at `old`; `mknodat` creates device; `uname` nodename changes after `sethostname`.

Run: `cargo test -p kernel syscalls::fs_root` → Expected: FAIL

- [ ] **Step 2:** Implement chroot/pivot_root/mknodat/symlinkat/uname/sethostname.

Run: `cargo test -p kernel syscalls::fs_root` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/fsio.rs crates/kernel/src/arch/x86_64/syscalls/mod.rs crates/kernel/src/arch/x86_64/syscalls/proc.rs
git commit -m "feat(sandbox): chroot/pivot_root/mknodat/symlinkat/uname/sethostname"
```

---

## Phase 3 — Seccomp + credentials + capabilities + prctl

### Task 3.1: cBPF seccomp interpreter

**Files:**
- Create: `crates/kernel/src/arch/x86_64/syscalls/seccomp.rs` — `SeccompFilter`, `sock_fprog` parse/validate, interpreter loop (ALLOW/ERRNO/TRAP/KILL), stack evaluation.

**Interfaces:**
- Consumes: nothing.
- Produces: `SeccompFilter::install(&prog) -> Result<(), u64>`; `evaluate(nr) -> Action`.

- [ ] **Step 1:** Test: install ALLOW filter → syscall proceeds; install ERRNO filter for `getpid` → `getpid()` returns `-errno`; install unknown action → fail-closed kill.

Run: `cargo test -p kernel syscalls::seccomp` → Expected: FAIL

- [ ] **Step 2:** Implement parser + interpreter.

Run: `cargo test -p kernel syscalls::seccomp` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/seccomp.rs
git commit -m "feat(sandbox): cBPF seccomp interpreter"
```

### Task 3.2: seccomp/prctl/capset dispatch + creds

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/misc.rs` — `sys_seccomp(SECCOMP_SET_MODE_FILTER)` and `prctl(PR_SET_SECCOMP)` install filter; `prctl(PR_SET_NO_NEW_PRIVS)` recorded; `PR_SET_PDEATHSIG` recorded; `PR_CAPBSET_READ/DROP`; `sys_capset` updates caps; `PR_SET_DUMPABLE`.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/mod.rs` — dispatch `seccomp` (already 316? check), `capset` 126.
- Modify: `crates/kernel/src/fs/perm.rs` — add `CAP_SYS_ADMIN`, `CAP_SETPCAP`, `CAP_SYS_CHROOT`, `CAP_MKNOD`; `Creds::caps` includes them; `bypasses_dac` root check.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — `getuid/geteuid/getgid/getegid` map through userns; `setuid/setgid/setreuid/setresuid` map back requiring `CAP_SETUID`/`CAP_SETGID`.

**Interfaces:**
- Consumes: seccomp filter (Task 3.1), userns map (Task 1.1), `Process.seccomp`.
- Produces: seccomp/prctl/capset/creds behavior.

- [ ] **Step 1:** Test: `prctl(PR_SET_SECCOMP, FILTER)` then blocked syscall → `SIGSYS`/termination; `capset` changes caps; `setuid` in userns maps correctly; `CAP_SYS_ADMIN` gates mount.

Run: `cargo test -p kernel syscalls::seccomp_prctl` → Expected: FAIL

- [ ] **Step 2:** Implement dispatch + creds mapping.

Run: `cargo test -p kernel syscalls::seccomp_prctl` → Expected: PASS

- [ ] **Step 3:** Wire seccomp evaluation into the syscall dispatcher (evaluate all filters before dispatch; ALLOW continues).

Run: `cargo test -p kernel syscalls::seccomp_dispatch` → Expected: PASS

- [ ] **Step 4:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/misc.rs crates/kernel/src/arch/x86_64/syscalls/mod.rs crates/kernel/src/fs/perm.rs crates/kernel/src/arch/x86_64/syscalls/proc.rs
git commit -m "feat(sandbox): seccomp/prctl/capset + credential mapping"
```

---

## Phase 4 — Full virtualized network namespace

### Task 4.1: NetNamespace owns smoltcp Interface + SocketSet

**Files:**
- Modify: `crates/kernel/src/net/mod.rs` — `NET`/`SOCKETS` statics replaced by per-namespace; `NetNamespace { iface, sockets, abstract_unix, loopback_only }`; initial ns owns virtio-net + 10.0.2.15/24; new ns owns loopback (`127.0.0.1/8`).
- Modify: `crates/kernel/src/arch/x86_64/syscalls/net.rs` — `InetInner`/`UdpInner`/`UnixSocket` carry `Arc<NetNamespace>`; socket ops use that namespace's `SocketSet`.

**Interfaces:**
- Consumes: `Process.netns` (Task 1.2).
- Produces: per-namespace network stack; `poll()` iterates live netns.

- [ ] **Step 1:** Test: initial namespace socket connect works (unchanged); new netns socket → `ENETUNREACH` to external, loopback `127.0.0.1` accepted.

Run: `cargo test -p kernel net::netns` → Expected: FAIL

- [ ] **Step 2:** Implement per-namespace net stack + poll iteration.

Run: `cargo test -p kernel net::netns` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/net/mod.rs crates/kernel/src/arch/x86_64/syscalls/net.rs
git commit -m "feat(sandbox): per-net-namespace smoltcp stack"
```

### Task 4.2: PID namespace translation at syscall boundary

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — `getpid/getppid/gettid/tgkill/kill/wait4` translate global↔local pid via `pidns`; internal scheduling keeps global pids.

**Interfaces:**
- Consumes: `Process.pidns` (Task 1.2).
- Produces: pid translation; `/proc` pid entries (Task 2.4) consistent.

- [ ] **Step 1:** Test: `clone(CLONE_NEWPID)` child `getpid() == 1`; parent `getpid()` unchanged; child cannot signal parent by child's local pid.

Run: `cargo test -p kernel syscalls::pidns` → Expected: FAIL

- [ ] **Step 2:** Implement pid translation.

Run: `cargo test -p kernel syscalls::pidns` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/proc.rs
git commit -m "feat(sandbox): pid namespace translation"
```

### Task 4.3: UTS + IPC + cgroup namespaces

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/proc.rs` — `sys_uname` reports `utsns.hostname`; `sys_sethostname` updates it (`CAP_SYS_ADMIN`).
- Modify: `crates/kernel/src/arch/x86_64/syscalls/fsio.rs` — `sys_mount("cgroup2", ...)` → `ENODEV`.
- Modify: `crates/kernel/src/arch/x86_64/syscalls/mod.rs` — dispatch `sethostname` 170, `setdomainname` 171.

**Interfaces:**
- Consumes: `utsns`/`ipcns`/`cgroupns` (Task 1.1).
- Produces: uts/ipc/cgroup namespace behavior.

- [ ] **Step 1:** Test: `sethostname("sandbox")` then `uname` nodename is "sandbox"; `mount cgroup2` → `ENODEV`.

Run: `cargo test -p kernel syscalls::uts_ipc_cgroup` → Expected: FAIL

- [ ] **Step 2:** Implement.

Run: `cargo test -p kernel syscalls::uts_ipc_cgroup` → Expected: PASS

- [ ] **Step 3:** Commit.

```bash
git add crates/kernel/src/arch/x86_64/syscalls/proc.rs crates/kernel/src/arch/x86_64/syscalls/fsio.rs crates/kernel/src/arch/x86_64/syscalls/mod.rs
git commit -m "feat(sandbox): uts/ipc/cgroup namespaces"
```

---

## Phase 5 — bwrap + glycin + NetSurf verification

### Task 5.1: sandbox_test guest program

**Files:**
- Create: `initrd/sandbox_test.c` — performs bwrap's sequence: clone(CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWPID|CLONE_NEWUTS|CLONE_NEWIPC|CLONE_NEWNET|SIGCHLD); write uid/gid maps; deny setgroups; mount tmpfs; mknod device; symlink; bind /usr; pivot_root; exec /usr/bin/true; child asserts `getpid()==1`, hostname changed, `/root` invisible, seccomp errno on blocked syscall; prints `SANDBOX PASS`.
- Modify: `scripts/build-fs.sh` — stage `sandbox_test` and add draginit unit.

**Interfaces:**
- Consumes: all namespace/mount/seccomp syscalls (Tasks 1–4).
- Produces: guest test binary; serial output `SANDBOX PASS`.

- [ ] **Step 1:** Write test; add unit + draginit unit; stage into disk.img.

Run: `cargo run -p tools -- build-fs` → Expected: binary present in disk.img

- [ ] **Step 2:** Run under QEMU; assert `SANDBOX PASS` on serial.

Run: `cargo run -p tools -- run` → Expected: `SANDBOX PASS` appears

- [ ] **Step 3:** Commit.

```bash
git add initrd/sandbox_test.c scripts/build-fs.sh
git commit -m "feat(sandbox): guest sandbox_test + staging"
```

### Task 5.2: Real bwrap with glycin argv + NetSurf

**Files:**
- Modify: `scripts/build-fs.sh` — stage real `bwrap` (dynamically linked, needs host libs copied) + glycin loaders + libs.
- Modify: `32-netsurf.toml` — ensure `GLYCIN_DISABLE_SANDBOX` NOT set (we want real sandbox now).
- Test: run real bwrap with glycin's exact argv in guest → exit 0.
- Test: launch NetSurf; confirm `nsgtk_new_scaffolding` reaches `creation complete` and page renders (kms renders climb, as before).

**Interfaces:**
- Consumes: all namespace/mount/seccomp syscalls.
- Produces: working bwrap sandbox; NetSurf renders web content.

- [ ] **Step 1:** Stage real bwrap + glycin libs into disk.img; run bwrap with glycin argv → exit 0.

Run: guest `bwrap ... -- /usr/lib/glycin-loaders/2+/glycin-image-rs ...` → Expected: exit 0

- [ ] **Step 2:** Launch NetSurf; confirm icon load completes and `creation complete` log; kms renders climb; screenshot via grim on GTK display.

Run: QEMU `gtk,gl=on` + Netsurf → Expected: rendered page screenshot captured

- [ ] **Step 3:** Full regression: `cargo run -p tools -- test pagecache_*` then full `cargo run -p tools -- test`.

Run: `cargo run -p tools -- test` → Expected: all pass

- [ ] **Step 4:** Commit.

```bash
git add scripts/build-fs.sh 32-netsurf.toml
git commit -m "feat(sandbox): real bwrap + glycin + NetSurf render"
```

---

## Self-review against spec

- Spec 4.1 namespace objects → Tasks 1.1–1.2 ✓
- Spec 4.2 clone/unshare → Tasks 1.3–1.4 ✓
- Spec 4.3 root/mounts → Tasks 2.1–2.5 ✓
- Spec 4.4 pseudo-filesystems → Tasks 2.2–2.4 ✓
- Spec 4.5 seccomp → Tasks 3.1–3.2 ✓
- Spec 4.6 creds/caps/prctl → Task 3.2 ✓
- Spec 4.7 network namespaces → Tasks 4.1 ✓
- Spec 4.8 pid namespaces → Task 4.2 ✓
- Spec 4.9 uts/ipc/cgroup → Task 4.3 ✓
- Spec lock ordering → preserved in all tasks (namespace locks innermost) ✓
- Spec non-goals (cgroups ENODEV, no SysV API, no setns, single mapping) → Tasks 1.4/4.3 ✓

Plan complete and saved to `docs/superpowers/plans/2026-11-18-sandbox-namespaces.md`. Please review the plan. Does it capture what you want?

**Execution method:** You have not yet specified an execution method for this plan.

- **Subagent-driven** - A fresh subagent implements each task and a fresh reviewer checks it before the next one starts, then a whole-branch review at the end. Most thorough; costs a fresh context per task and per review. Recommended here because tasks chain on each other's interfaces (namespace structs → process fields → clone → mount → seccomp → net) and a shipped mistake would break boot/test.
- **Native** - I implement every task myself in this session, then one fresh reviewer checks the whole branch. Cheapest and fastest.

Which approach should we use?
