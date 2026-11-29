# STATUS: IMPLEMENTED — design now reflected in the kernel source.
# Archived under specs/done/.

---

# Sandbox Namespaces for Glycin / NetSurf — Design

**Date:** 2026-11-18
**Status:** Draft for review
**Scope:** Kernel namespace subsystem (user, mount, pid, uts, ipc, net, cgroup),
per-process filesystem root, mountable pseudo-filesystems, seccomp BPF, and
credential/capability plumbing sufficient for real `bwrap --unshare-all`.

---

## 1. Context

NetSurf's GTK frontend loads toolbar icons through glycin 2.2.6. Glycin runs
every external image loader under bubblewrap:

```
bwrap --unshare-all --die-with-parent --chdir / \
      --ro-bind /usr /usr --dev /dev ... --seccomp FD <loader> --dbus-fd N
```

DragOS today:

- `unshare(2)` and `setns(2)` return 0 without creating anything.
- `seccomp(2)` accepts a filter and ignores it.
- `chroot(2)` validates the path and returns 0 without changing the root.
- `pivot_root(2)`, `mknodat(2)`, `symlinkat(2)`, `sethostname(2)` are absent.
- The mount table is global and pseudo-filesystems (`/proc`, `/dev`, `/tmp`)
  are hardcoded path arms, not mountable trees.
- One global smoltcp `Interface`/`SocketSet`; no per-namespace networking.
- No SysV IPC API.
- `Process.ns` and `MountNamespace` exist as dormant scaffolding; nothing sets
  them.

A fake `/usr/bin/bwrap` shim was staged. It ignores every isolation option and
execs the loader; the loader exits 1 and glycin's async worker panics, so
`nsgtk_new_scaffolding` never completes.

## 2. Goal

Make the real bubblewrap binary work end-to-end with **honest** isolation: the
glycin loader runs inside the sandbox bwrap describes, loads images, and NetSurf
proceeds to render. No syscall reports success without performing the operation
it names.

Success criteria:

1. Real `bwrap` with glycin's exact argv exits 0 in the guest.
2. A guest `sandbox_test` proves uid/gid maps, mount isolation, pivot_root,
   device binds, seccomp errno, UTS/PID/IPC/NET separation.
3. `cargo run -p tools -- test` passes (including `pagecache_*`).
4. Boot, desktop, and existing programs behave unchanged in the initial
   namespaces.

## 3. Non-goals and honest gaps

- **cgroups do not exist in this kernel.** The cgroup namespace is a real object
  owning an empty hierarchy. Mounting `cgroup2` returns `ENODEV` rather than
  pretending.
- **SysV IPC is not implemented.** The IPC namespace owns the (empty) IPC
  tables; isolation is vacuous but honest. Adding SysV IPC itself is out of
  scope.
- **Mount propagation peer groups are not modeled.** `MS_SLAVE`/`MS_PRIVATE`
  are accepted no-ops because clones do not propagate, which is the property
  bwrap asks for.
- **User namespaces support a single contiguous mapping per id space** (bwrap
  writes one line). Multiple extents are accepted if the parser is trivial.
- **No setuid-bwrap path.** Only unprivileged user namespaces.
- **No namespace file descriptors** (`/proc/self/ns/*`, `setns`). `setns`
  returns `ENOTSUP` rather than lying.

## 4. Architecture

### 4.1 Namespace objects

New module `crates/kernel/src/fs/ns.rs`:

```rust
pub struct UserNamespace {
    pub uid_map: SpinLock<Vec<IdExtent>>,   // (inside, outside, len)
    pub gid_map: SpinLock<Vec<IdExtent>>,
    pub setgroups_allowed: AtomicBool,
    pub owner_kuid: u32,
}

pub struct MountNamespace {
    pub mounts: SpinLock<Vec<Arc<Mount>>>,
    pub owner: Arc<UserNamespace>,
}

pub struct UtsNamespace { pub hostname: SpinLock<String> }

pub struct PidNamespace {
    pub parent: Option<Arc<PidNamespace>>,
    /// global pid -> namespace-local pid
    pub members: SpinLock<BTreeMap<u64, u32>>,
    pub next: AtomicU32,
}

pub struct IpcNamespace { /* empty tables; reserved for SysV IPC */ }

pub struct NetNamespace {
    pub iface: SpinLock<Option<Interface>>,
    pub sockets: SpinLock<Option<SocketSet<'static>>>,
    pub abstract_unix: SpinLock<BTreeMap<String, ...>>,
    pub loopback_only: bool,
}

pub struct CgroupNamespace { /* no hierarchy exists */ }
```

`Process` gains:

```rust
pub root: String,                          // default "/"
pub userns: Arc<UserNamespace>,
pub mntns: Arc<MountNamespace>,
pub utsns: Arc<UtsNamespace>,
pub pidns: Arc<PidNamespace>,
pub ipcns: Arc<IpcNamespace>,
pub netns: Arc<NetNamespace>,
pub cgroupns: Arc<CgroupNamespace>,
pub no_new_privs: bool,
pub pdeath_sig: i32,
pub seccomp: Vec<SeccompFilter>,
```

The root namespace is created at boot; every process starts in it. `fork`
clones the `Arc`s; `clone`/`unshare` replace the ones named by flags.

### 4.2 Clone and unshare semantics

- `CLONE_NEWUSER`: new `UserNamespace` with empty maps. The creator receives
  full capabilities **in that namespace** (Linux semantics). Kernel uid/gid are
  unchanged; namespace-visible ids are unmapped (overflow 65534) until a map is
  written.
- `CLONE_NEWNS`: new `MountNamespace` whose mount vector is a clone of the
  parent's (shared `Arc<Mount>` entries), owner = current userns.
- `CLONE_NEWPID`: new `PidNamespace`; the child is namespace pid 1. A process
  can only enter a pid namespace by creating it (no setns).
- `CLONE_NEWUTS`, `CLONE_NEWIPC`, `CLONE_NEWNET`, `CLONE_NEWCGROUP`: fresh
  objects. New netns starts with loopback only.
- Namespace flags require `CAP_SYS_ADMIN` in the current userns (for NEWNS,
  NEWPID, NEWUTS, NEWIPC, NEWNET, NEWCGROUP); NEWUSER is unprivileged.
- `unshare(flags)` applies the same transitions to the calling process.

### 4.3 Filesystem root and mounts

- `Process.root` is the physical prefix for absolute paths. `cwd` is stored
  physical. `lookup` resolves `root + absolute_path` or `cwd + relative_path`.
  `getcwd` strips `root`.
- Mount entries are keyed by **physical** path. Because bwrap opens fds before
  `pivot_root`, physical keys stay valid across the pivot; no rewriting needed.
- `chroot(path)` and `pivot_root(new, put_old)` set `root = physical(new)`.
  `pivot_root` additionally records the old root at `put_old`; `umount2`
  removes it.
- `Mount.root` becomes:

```rust
pub enum MountRoot {
    Fs(Arc<dyn FileNode>),
    VNode(VNode),      // file bind (e.g. /dev/null over a tmpfs file)
    Proc,              // pseudo proc tree, dispatched by rel path
    Dev,               // pseudo dev tree
}
```

- `mount()`:
  - target must exist; `/proc/self/fd/N` targets resolve through the open fd's
    recorded path.
  - `MS_BIND` of a directory or file; `MS_REC` accepted (no submount tracking).
  - `tmpfs`, `devtmpfs`, `proc`, `devpts` create the appropriate roots.
  - `MS_REMOUNT|MS_BIND|MS_RDONLY` flips a read-only bit on the mount entry;
    writes through a read-only mount return `EROFS`.
  - `nosuid/nodev/noexec` are stored and enforced (`noexec` on execve).
  - Requires `CAP_SYS_ADMIN` in the mount namespace's owner userns.
- `umount2` removes the top mount at the target; `MNT_DETACH` accepted.

### 4.4 Pseudo-filesystems as mountable trees

- **tmpfs**: add `Symlink(target)` and `Device(DevKind)` node kinds. Symlinks
  resolve during lookup (bounded depth). Device nodes dispatch to the existing
  `VNode` device behaviors (`null/zero/full/random/urandom/tty`).
- **proc**: a real `FileNode` tree that supports `self`, `self/fd/N`,
  `self/uid_map`, `self/gid_map`, `self/setgroups`, plus the existing
  `asound` entries. `uid_map`/`gid_map`/`setgroups` are writable and update the
  current userns. Bind-mounting `/proc` yields this tree.
- **dev**: the existing virtual device nodes exposed through a `MountRoot::Dev`
  dispatcher, so `--dev /dev` produces a working `/dev` without mknod.
- `mknodat` creates regular files and device nodes in tmpfs; `symlinkat`
  creates symlinks; `mkdirat` already exists.

### 4.5 Seccomp

New module `crates/kernel/src/arch/x86_64/syscalls/seccomp.rs`:

- `seccomp(SECCOMP_SET_MODE_FILTER, flags, prog)` and
  `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, prog)` read and validate a
  `sock_fprog` (length, bounds, instruction opcodes), copy it, and append it to
  the process filter list.
- The syscall dispatcher evaluates every filter before dispatch:
  - `SECCOMP_RET_ALLOW` → continue.
  - `SECCOMP_RET_ERRNO` → return `-errno`.
  - `SECCOMP_RET_TRAP` → deliver `SIGSYS`.
  - `SECCOMP_RET_KILL_PROCESS` / `KILL_THREAD` → terminate.
  - Unknown actions → `KILL_PROCESS` (fail closed).
- Filters stack: a syscall must be allowed by all filters.
- `PR_SET_NO_NEW_PRIVS` recorded; required before unprivileged seccomp.

### 4.6 Credentials, capabilities, prctl

- `getuid/geteuid/getgid/getegid` map kernel ids through `userns`.
- `setuid/setgid/setreuid/setresuid/...` map namespace ids back to kernel ids
  and require `CAP_SETUID`/`CAP_SETGID` in the namespace.
- File DAC checks keep using kernel ids (`perm::Creds` unchanged).
- Add `CAP_SYS_ADMIN`, `CAP_SETPCAP`, `CAP_SYS_CHROOT`, `CAP_MKNOD` bits; they
  gate namespace, mount, chroot, and mknod operations.
- `capset(2)` updates the process capability word.
- `prctl`: `PR_SET_PDEATHSIG` recorded and applied when the parent exits;
  `PR_SET_NO_NEW_PRIVS`; `PR_SET_DUMPABLE`; `PR_CAPBSET_READ/DROP`; `PR_SET_NAME`
  (exists).

### 4.7 Network namespaces — full virtualized stack

- Each `NetNamespace` owns its own smoltcp `Interface` and `SocketSet`.
- The initial netns owns the virtio-net device and the static
  10.0.2.15/24 configuration.
- A new netns owns a loopback device (`127.0.0.1/8`, `::1`) and no external
  interface. It has its own routing table and ARP table.
- `InetInner`/`UdpInner`/`UnixSocket` carry `Arc<NetNamespace>`; every socket
  operation uses that namespace's `SocketSet`, never a global.
- `poll()` iterates every live netns (initial first), so loopback traffic in a
  sandbox is serviced without touching the host NIC.
- Abstract Unix sockets are per-netns; filesystem Unix sockets are scoped by
  the mount namespace, as on Linux.
- Sockets with no route fail `ENETUNREACH`; no silent fallback to the initial
  namespace.

### 4.8 PID namespaces

- Global pid remains the scheduler identity (`Process.pid`).
- Each `PidNamespace` maps global pid → namespace-local pid; the first process
  is local pid 1.
- `getpid`, `getppid`, `gettid`, `tgkill`, `kill`, `wait4`, and `/proc` translate
  at the syscall boundary. A process outside the namespace cannot address a
  member by its local pid.
- Signals delivered by the kernel (SIGCHLD etc.) keep using global pids
  internally.

### 4.9 UTS / IPC / cgroup namespaces

- `uname(2)` reports `utsns.hostname`; `sethostname(2)`/`setdomainname(2)`
  update it (requires `CAP_SYS_ADMIN`).
- `IpcNamespace` owns empty SysV tables. No IPC syscalls exist yet; the object
  is the isolation point for when they do.
- `CgroupNamespace` owns an empty hierarchy. `mount -t cgroup2` returns
  `ENODEV`.

## 5. Lock ordering

Existing order is unchanged:

```
SCHEDULER → CPUS[k] → wait-queues → process.lock()
```

New locks:

- `process.lock()` is held only to clone/replace `Arc` namespace handles, then
  released. Never hold it while locking a namespace's inner lock.
- Mount namespace lock (`MountNamespace.mounts`) is taken after `process.lock()`
  is dropped; it never takes `process.lock()` while held.
- Net namespace `iface` then `sockets`; both `try_lock` in the poll path, as
  today. Socket operations take `sockets` only.
- Seccomp filters are read from a `Thread` clone in the dispatcher; no lock is
  held across dispatch.

## 6. Files and syscall dispatch

| Area | File |
|---|---|
| Namespace objects | `crates/kernel/src/fs/ns.rs` (new) |
| Process/thread fields | `crates/kernel/src/tasks.rs` |
| Mount table, root, mount kinds | `crates/kernel/src/fs/mount.rs` |
| Path resolution, pseudo dispatch | `crates/kernel/src/fs/mod.rs` |
| tmpfs symlink/device nodes | `crates/kernel/src/fs/tmpfs.rs` |
| proc tree | `crates/kernel/src/fs/procfs.rs` (new) or `fs/mod.rs` |
| clone/unshare/setns, uname, pid translation | `crates/kernel/src/arch/x86_64/syscalls/proc.rs` |
| mount/pivot_root/chroot/mknodat/symlinkat | `crates/kernel/src/arch/x86_64/syscalls/fsio.rs` |
| seccomp/prctl/capset | `crates/kernel/src/arch/x86_64/syscalls/misc.rs`, `arch/x86_64/syscalls/seccomp.rs` (new) |
| network namespace | `crates/kernel/src/net/mod.rs`, `syscalls/net.rs` |
| capability bits | `crates/kernel/src/fs/perm.rs` |
| dispatcher | `crates/kernel/src/arch/x86_64/syscalls/mod.rs` |

New syscalls to dispatch: `pivot_root` 155, `mknodat` 259, `symlinkat` 266,
`sethostname` 170, `setdomainname` 171, `capset` 126, `setns` 308 (ENOTSUP).

## 7. Testing

1. **`initrd/sandbox_test.c`** — performs bwrap's sequence directly:
   - `clone(CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWPID|CLONE_NEWUTS|CLONE_NEWIPC|CLONE_NEWNET|SIGCHLD)`
   - write `0 <uid> 1` to `/proc/self/uid_map` and gid_map, deny setgroups
   - `mount` tmpfs, create dirs/symlinks/device files, bind `/usr`, `pivot_root`
   - `chdir("/")`, `execve("/usr/bin/true")`
   - child asserts `getpid() == 1`, hostname changed, `/root` invisible,
     seccomp errno on a blocked syscall.
   - prints `SANDBOX PASS` on serial.
2. **Real bwrap** in the guest with glycin's exact argv; require exit 0.
3. **NetSurf**: confirm icon load completes and `nsgtk_new_scaffolding`
   reaches `creation complete`.
4. **Regression**: `cargo run -p tools -- test pagecache_*`, then full
   `cargo run -p tools -- test`.

## 8. Risks and mitigations

- **Path resolution is on every syscall.** Add root/mount changes behind
  `root == "/"` fast paths; keep the initial namespace byte-for-byte behavior.
- **PID translation touches signals and wait.** Translate only at syscall
  boundaries; internal scheduling keeps global pids.
- **Network refactor.** Keep the initial netns path identical; new namespaces
  are additive. `poll()` handles an empty sandbox namespace cheaply.
- **Seccomp interpreter.** Validate the program fully at install time; evaluate
  with a bounded loop and no allocation.
- **Mount namespace leakage.** `fork` shares, `unshare(CLONE_NEWNS)` copies;
  never mutate another namespace's mount vector.
- **Lock inversion.** Namespace locks are innermost; never take
  `process.lock()` while holding one.
