# Security — known issues & hardening notes

Living list of security-relevant defects found while developing DragOS.
Severity is judged for a single-user desktop guest (the current threat
model), not multi-tenant hosting. "Fixed" entries stay here as a record
of the bug class to re-audit when touching the same code.

---

## SEC-1 (FIXED) — virtio-gpu slot DMA buffer overflow

`crates/kernel/src/drivers/virtio/gpu.rs` (`slot_bufs`, `submit_3d`,
`submit_3d_async`): per-head DMA slot buffers were allocated once at
first-use size and never grown. A later, larger submit on the same
control-queue slot (e.g. a ~148 KiB first-frame shader-compile submit
after ~100-byte pings) copied `cmd_len` bytes into the stale small
buffer, overflowing into adjacent kernel heap. Symptom in userspace:
heap corruption in the submitting client (niri aborted with
`corrupted double-linked list` on first frames; mywima survived only
because its submit sizes happened to be monotonic per slot).

Fix: slots grow on demand to fit the request (head is freshly
`alloc_head`'d, so no in-flight command holds it), plus hard length
guards before both copy sites. **Invariant:** any future per-slot or
cached scratch buffer must be sized by the request, never by first
use; every `copy_nonoverlapping` into a DMA buffer needs a preceding
length check.

## SEC-2 (FIXED) — memfd seal bit wrong (F_SEAL_WRITE for F_SEAL_SEAL)

`crates/kernel/src/fs/tmpfs.rs` (`seal_unsealable`): memfds created
without `MFD_ALLOW_SEALING` were preset to `0x8` (F_SEAL_WRITE)
instead of `0x1` (F_SEAL_SEAL). Seals are a security boundary for
shared memory (they are what makes a memfd safe to hand to another
process); the wrong bit both over-restricted writes and misreported
state to `F_GET_SEALS` consumers. Fixed to `0x1`.

## SEC-3 (OPEN, high) — DRM dumb-buffer mmap is not owner-scoped

`handle_virtgpu_map` returns a resource's raw guest-physical base as
the mmap offset, and the `/dev/dri/*` mmap path resolves any offset
that falls inside *any* live dumb buffer
(`drm/types.rs::resolve_dumb_mmap`) — with no check that the buffer
belongs to the calling process/file. Guest physical allocation is a
predictable bump allocator, so any process holding a DRM fd can guess
another process's framebuffer/blob phys range and mmap it read-write:
cross-process framebuffer theft/corruption.

Linux scopes this through per-file GEM handle tables
(`drm_gem_object_lookup` on the caller's file) and never exposes phys
offsets. Direction: resolve mmap offsets only against buffers owned
by the caller's file/process (`owner_pid` already tracked on
`DumbBuffer`/`VirtuGpuResource3d`), and stop returning raw phys from
`DRM_VIRTGPU_MAP` in favour of an opaque per-file offset table (the
`mmap_offsets` side table already exists for one path).

## SEC-4 (OPEN, medium) — AF_UNIX bind performs no directory check

`sys_bind` (AF_UNIX arm) registers a filesystem-path listener without
checking write permission on the parent directory. Any uid can
pre-bind another user's socket path (e.g. squat
`/run/user/1000/wayland-0` before the real compositor starts) and
impersonate the server, harvesting whatever clients send it.
Linux requires `w` on the parent directory at bind time for
filesystem sockets. Direction: apply the same
`check_create_dir`-style DAC check in the bind path (and apply the
sticky-directory rule on unlink).

## SEC-5 (OPEN, medium) — crash-loop DoS → kernel OOM panic

Observed in run mode: niri exiting on startup in a draginit restart
loop leaked kernel resources until the kernel heap was exhausted and
the kernel panicked (`memory allocation of 196608 bytes failed` →
system halt, screenshot-verified). A userspace-triggerable path to a
system-wide halt is a DoS surface: any unprivileged process able to
crash-loop a privileged daemon (or itself, if it allocates kernel
resources per iteration) can wedge the machine.

Direction: audit per-process kernel resource cleanup on exit
(DRM resources/blobs/syncobjs/DMA slot buffers — several already
track `owner_pid`; verify every allocation site has an exit-path
free), and add draginit restart rate-limiting/backoff ceilings so a
crash-looping unit stops instead of spinning.

## SEC-6 (OPEN, low) — simplified capability model

Capabilities are derived wholesale from "mapped euid == 0"
(`recompute_caps` in `syscalls/proc.rs`): no bounding set, no
securebits, and `setuid` from root sets all three ids at once.
Deviation from Linux is documented in `fs/perm.rs`, but it means
uid transitions are coarser than userland may assume (e.g. a
setuid-root binary gets the full set; `PR_SET_KEEPCAPS` semantics do
not exist). Revisit if setuid binaries other than the compositor
enter the image.

## SEC-7 (OPEN, low) — kernel panic reachable via `block_current_thread`

Observed once in run mode: `block_current_thread: no current
thread` panic (wait.rs) shortly after niri exec, freezing the guest.
The `expect()` assumes a current thread always exists; some caller
path (worker/thread-creation window) violated that. A panic is a
system halt, so this is a DoS if userspace can reach it reliably.
Direction: audit `block_current_thread` callers for
no-current contexts (kthreads, clone windows, IRQ-adjacent paths)
and degrade to a no-op/EINVAL instead of `expect`.

## Notes — things that are done right (keep them that way)

- File DAC is checked at open time against the caller's effective
  creds (`fs/perm.rs`); `setuid(1000)` genuinely costs access.
- `SO_PEERCRED` reports the *peer's* credentials on AF_UNIX
  (both directions installed at bind/connect/accept — AGENTS.md §11).
- Compositors should not run as root: niri runs as uid 1000 via
  seatd-mediated device access. mywima still runs as uid 0
  (DRM master + input) — acceptable for now, worth revisiting.
- Unimplemented DRM ioctls return `ENOTTY`, never success
  (AGENTS.md §0) — a wrong success is worse than an error.

---
**See also:** [`README.md`](README.md) · [`containers.md`](containers.md) · [`linux-vs-dragos-syscalls.md`](linux-vs-dragos-syscalls.md) · [`debugging-and-audits.md`](debugging-and-audits.md)
