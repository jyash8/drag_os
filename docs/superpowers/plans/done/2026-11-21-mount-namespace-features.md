# STATUS: IMPLEMENTED — this plan describes a feature now present in the kernel source.
# Archived under plans/done/ so it is not mistaken for pending work. See docs/superpowers/PROGRESS.md.

---

# Mount Namespace Features Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement remaining mount namespace features in DragOS: `/proc/[pid]/ns/mnt` (and `/proc/self/ns/mnt`) pseudo-filesystem symlinks, `setns(2)` support for mount namespaces (`CLONE_NEWNS`), and `mount_setattr(2)` syscall (nr 442) so sandbox engines like `bubblewrap` and modern containerized runtimes can introspect, switch, and reconfigure mount namespaces.

**Architecture:** 
1. Expose `/proc/[pid]/ns/` and `/proc/self/ns/` directory nodes in `procfs.rs`, providing `mnt` magic symlink target (`mnt:[inode]`) representing the process's `MountNamespace`.
2. Implement nsfs-backed file descriptor mechanism when `/proc/[pid]/ns/*` is opened with `O_RDONLY` (or `CLONE_NEWNS` type checks), retaining an `Arc<MountNamespace>`.
3. Implement `sys_setns(fd, nstype)` in `misc.rs` for `CLONE_NEWNS`, validating permissions (`CAP_SYS_ADMIN` in user namespace) and replacing the current process's `p.namespaces.mntns`.
4. Implement `sys_mount_setattr(dfd, path, flags, uattr, usize)` in `fsio.rs` (syscall #442), connecting user-provided `mount_attr` structures to existing `fs::mount::set_mount_flags` primitives.
5. Invariants from [AGENTS.md](file:///home/jyash8/Projects/drag_os/AGENTS.md) strictly observed: lock ordering `SCHEDULER -> CPUS[k] -> wait-queues -> process.lock()`, COM1 serial test sink redirection in guest tests.

**Tech Stack:** Rust (`no_std`), x86_64, C (test suite in `initrd/mntns_test.c`).

**Spec:** Linux man pages `mount_namespaces(7)`, `setns(2)`, `mount_setattr(2)`, and DragOS [docs/mount-namespace-plan.md](file:///home/jyash8/Projects/drag_os/docs/mount-namespace-plan.md).

## Global Constraints

- Never break spinlock ordering: `SCHEDULER -> CPUS[k] -> wait-queues -> process.lock()`.
- Test sink rule: Any test asserting on userspace output must redirect output to `/dev/ttyS0` (COM1).
- Unimplemented features must return standard Linux errnos (`ENOTSUP`, `EINVAL`, `EPERM`, `EBADF`).
- All kernel modifications must build cleanly via `cargo run -p tools -- build-kernel`.

## Review Focus

1. **`setns` permission checks:** Switching mount namespace requires `CAP_SYS_ADMIN` in both current user namespace and target mount namespace's owning user namespace; unprivileged caller must get `EPERM`.
2. **`setns` type mismatch:** Passing `nstype != 0` and `nstype != CLONE_NEWNS` to a mount namespace fd must return `EINVAL`.
3. **`/proc/self/ns/mnt` inode stability:** Reading `/proc/self/ns/mnt` link target must yield `mnt:[<unique_id>]` where the id matches across opens of the same namespace instance.
4. **`mount_setattr` AT_EMPTY_PATH and relative path:** Must resolve path correctly relative to `dfd`, parse `struct mount_attr` with size check (return `EINVAL` if size is smaller than Linux header struct), and apply `MOUNT_ATTR_RDONLY` via `set_mount_flags`.
5. **Mount isolation after setns:** Mount operations in the switched namespace must not pollute the original namespace.

---

### Task 1: Add Unique Namespace IDs to `MountNamespace` and `procfs` ns directory

**Files:**
- Modify: `crates/kernel/src/fs/ns.rs`
- Modify: `crates/kernel/src/fs/procfs.rs`

**Interfaces:**
- Consumes: `MountNamespace` in `fs::ns`.
- Produces: `MountNamespace::id: u64`, `/proc/self/ns` and `/proc/[pid]/ns` directory listing and `read_link` support for `mnt`.

- [ ] **Step 1: Add monotonic unique ID to `MountNamespace`**

In `crates/kernel/src/fs/ns.rs`:
Add static atomic counter `NEXT_MNTNS_ID: AtomicU64 = AtomicU64::new(0xF000_0001);` (matching standard Linux nsfs inode range `0xF0000000+`).
Include `pub id: u64` in `MountNamespace`. Initialize in `new_root` and `clone_from` using `NEXT_MNTNS_ID.fetch_add(1, Ordering::Relaxed)`.

- [ ] **Step 2: Add `/proc/self/ns` and `/proc/[pid]/ns` to `procfs.rs`**

In `crates/kernel/src/fs/procfs.rs`:
Extend `ProcNode` with:
```rust
SelfNsDir,
SelfNsEntry { name: String, target_ino: u64 },
PidNsDir { pid: u64 },
PidNsEntry { pid: u64, name: String, target_ino: u64 },
```
In `resolve_proc(path: &str)`:
Handle `self/ns` -> `ProcNode::SelfNsDir`.
Handle `self/ns/mnt` -> inspect `p.namespaces.mntns.id` and return `ProcNode::SelfNsEntry { name: "mnt".into(), target_ino: id }`.
Handle `<pid>/ns` and `<pid>/ns/mnt` by looking up the process in `PROCESS_TABLE`.

In `impl FileNode for ProcNode`:
Implement `read_link(&self)`: for `SelfNsEntry { name, target_ino }` and `PidNsEntry { name, target_ino, .. }`, return `Ok(format!("{}:[{}]", name, target_ino))`.
Implement `list_dir(&self)`: for `SelfNsDir`, return `Ok(vec![("mnt".into(), false)])`.

- [ ] **Step 3: Verify kernel compilation**

Run: `cargo run -p tools -- build-kernel`
Expected: PASS with no compilation errors.

- [ ] **Step 4: Commit**

```bash
git add crates/kernel/src/fs/ns.rs crates/kernel/src/fs/procfs.rs
git commit -m "fs/procfs: add /proc/[pid]/ns/mnt symlink support"
```

---

### Task 2: Implement nsfs VNode and File Descriptor Opening for Namespaces

**Files:**
- Modify: `crates/kernel/src/fs/procfs.rs`
- Modify: `crates/kernel/src/fs/vfs.rs`
- Modify: `crates/kernel/src/fs/mod.rs`

**Interfaces:**
- Consumes: `ProcNode::SelfNsEntry` / `PidNsEntry`.
- Produces: `VNode::Namespace(Arc<MountNamespace>)` or file descriptor that can be passed to `setns`.

- [ ] **Step 1: Define `VNode::Namespace` or dedicated `NamespaceNode`**

In `crates/kernel/src/fs/vfs.rs`:
Add variant to `VNode`:
```rust
pub enum NamespaceKind {
    Mount(Arc<crate::fs::ns::MountNamespace>),
    User(Arc<crate::fs::ns::UserNamespace>),
    Pid(Arc<crate::fs::ns::PidNamespace>),
    Net(Arc<crate::fs::ns::NetNamespace>),
}

// In VNode enum:
Namespace(NamespaceKind),
```
Ensure `clone_vnode` and matching arms in `vfs.rs` handle `VNode::Namespace`.

- [ ] **Step 2: Connect opening of `/proc/*/ns/*` to return `VNode::Namespace`**

In `crates/kernel/src/fs/mod.rs` (or `procfs.rs`):
When resolving or opening a `ProcNode::SelfNsEntry { name, .. }` where `name == "mnt"`:
Return `VNode::Namespace(NamespaceKind::Mount(p.namespaces.mntns.clone()))`.
If opened for a specific `<pid>`, fetch that process's `p.namespaces.mntns.clone()`.

- [ ] **Step 3: Verify kernel builds cleanly**

Run: `cargo run -p tools -- build-kernel`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git add crates/kernel/src/fs/vfs.rs crates/kernel/src/fs/procfs.rs crates/kernel/src/fs/mod.rs
git commit -m "fs: wire nsfs namespace vnodes for /proc/self/ns open"
```

---

### Task 3: Implement `sys_setns` for Mount Namespaces (`CLONE_NEWNS`)

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/misc.rs`

**Interfaces:**
- Consumes: `sys_setns(fd: i32, nstype: i32) -> u64`, `VNode::Namespace(NamespaceKind::Mount(m))`.
- Produces: Mount namespace switching on current process.

- [ ] **Step 1: Implement `sys_setns` logic in `misc.rs`**

In `crates/kernel/src/arch/x86_64/syscalls/misc.rs`:
Update `sys_setns(fd: i32, nstype: i32) -> u64`:
1. Check `current_thread()` -> return `ESRCH` if none.
2. Lock process to inspect `fd_table[fd]`. If missing, return `EBADF`.
3. Check `vnode`: if not `VNode::Namespace(kind)`, return `EINVAL`.
4. Validate `nstype`: if `nstype != 0 && nstype != CLONE_NEWNS`, return `EINVAL`.
5. Under `NamespaceKind::Mount(target_mntns)`:
   - Check permissions: caller must have `CAP_SYS_ADMIN` in current `p.namespaces.userns` and `CAP_SYS_ADMIN` in `target_mntns.owner` (Linux capability rule).
   - If unauthorized, return `EPERM`.
   - Update `p.namespaces.mntns = Arc::clone(target_mntns)`.
6. Return `0` on success.

- [ ] **Step 2: Verify kernel build**

Run: `cargo run -p tools -- build-kernel`
Expected: PASS.

- [ ] **Step 3: Commit**

```bash
git add crates/kernel/src/arch/x86_64/syscalls/misc.rs
git commit -m "syscalls: implement sys_setns for CLONE_NEWNS"
```

---

### Task 4: Implement `sys_mount_setattr` (Syscall #442)

**Files:**
- Modify: `crates/kernel/src/arch/x86_64/syscalls/fsio.rs`
- Modify: `crates/kernel/src/arch/x86_64/syscalls/mod.rs`
- Modify: `crates/kernel/src/fs/mount.rs`

**Interfaces:**
- Consumes: `sys_mount_setattr(dfd: i32, path: u64, flags: u32, uattr: u64, usize: usize) -> u64`.
- Produces: Atomic mount attribute modifications on mountpoints (e.g. `MOUNT_ATTR_RDONLY`, `MOUNT_ATTR_NOSUID`, `MOUNT_ATTR_NODEV`, `MOUNT_ATTR_NOEXEC`).

- [ ] **Step 1: Define `struct mount_attr` ABI in `fsio.rs`**

```rust
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MountAttr {
    pub attr_set: u64,
    pub attr_clr: u64,
    pub propagation: u64,
    pub userns_fd: u64,
}

pub const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
pub const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
pub const MOUNT_ATTR_NODEV:  u64 = 0x0000_0004;
pub const MOUNT_ATTR_NOEXEC: u64 = 0x0000_0008;
```

- [ ] **Step 2: Implement `sys_mount_setattr` in `fsio.rs`**

1. Validate `usize < core::mem::size_of::<MountAttr>()`: if smaller, return `EINVAL`.
2. Copy `MountAttr` from user pointer `uattr`.
3. Resolve path: if `path == 0` (or empty) and `flags & AT_EMPTY_PATH != 0`, resolve from `dfd`. Otherwise read path string and canonicalize.
4. Convert `attr_set` and `attr_clr` to DragOS `MS_RDONLY`, `MS_NOSUID`, `MS_NODEV`, `MS_NOEXEC` flags.
5. Call `crate::fs::mount::set_mount_flags(&canonical, set_flags, clr_flags)`.
6. Return `0` on success, or appropriate errno.

- [ ] **Step 3: Register syscall #442 in `syscalls/mod.rs`**

In `crates/kernel/src/arch/x86_64/syscalls/mod.rs`:
Map `442 => fsio::sys_mount_setattr(arg1 as i32, arg2, arg3 as u32, arg4, arg5 as usize)`.

- [ ] **Step 4: Verify kernel build**

Run: `cargo run -p tools -- build-kernel`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/kernel/src/arch/x86_64/syscalls/fsio.rs crates/kernel/src/arch/x86_64/syscalls/mod.rs crates/kernel/src/fs/mount.rs
git commit -m "syscalls: implement mount_setattr (nr 442)"
```

---

### Task 5: Integration Test Suite for Mount Namespaces

**Files:**
- Create: `initrd/mntns_test.c`
- Modify: `crates/tools/src/test_runner.rs`
- Modify: `scripts/build-fs.sh`

**Interfaces:**
- Consumes: `/mntns_test` in QEMU guest test harness.
- Produces: Verified test output on COM1 serial.

- [ ] **Step 1: Write `initrd/mntns_test.c`**

Create test exercising:
1. COM1 serial output redirection (`/dev/ttyS0`).
2. Readlink `/proc/self/ns/mnt` (assert format matches `mnt:[0-9]+`).
3. `open("/proc/self/ns/mnt", O_RDONLY)` succeeds and returns valid fd.
4. `unshare(CLONE_NEWNS)`:
   - Check that new `/proc/self/ns/mnt` has a different inode ID.
   - `mount("tmpfs", "/tmp", "tmpfs", 0, NULL)` in child namespace.
5. `setns(fd, CLONE_NEWNS)` to restore parent mount namespace:
   - Check that `/proc/self/ns/mnt` matches the original inode ID.
   - Check that `/tmp` in restored namespace does not see child's mount.
6. `mount_setattr`:
   - Call `syscall(442, AT_FDCWD, "/mnt", 0, &attr, sizeof(attr))` with `MOUNT_ATTR_RDONLY`.
   - Verify writes through `/mnt` return `EROFS`.

- [ ] **Step 2: Add `mntns_test` to `build-fs.sh` and `test_runner.rs`**

Register `mntns_test` in `test_runner.rs` test suite.

- [ ] **Step 3: Run automated test suite**

Run: `cargo run -p tools -- test`
Expected: `mntns_test` PASS with `MOUNTNS_TEST_DONE failures=0`.

- [ ] **Step 4: Commit**

```bash
git add initrd/mntns_test.c crates/tools/src/test_runner.rs scripts/build-fs.sh
git commit -m "test: add integration test suite for mount namespace features"
```
