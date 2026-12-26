# Debugging, Audits & Root-Cause Index

Consolidated index of kernel audits, browser investigations, and resolved
historical defects. See [`README.md`](README.md) for the knowledge-base hub and
[`tooling.md`](tooling.md) for QEMU/debugcon/GDB procedures.

## 1. Active & Reference Audits in `docs/`

| Doc | Focus | Key Takeaway |
|-----|-------|--------------|
| [`stack-zero-audit.md`](stack-zero-audit.md) | Kernel stack lifetime (`tasks.rs`, `frame.rs`) | Verified stack lifetime/drop side is sound after zeroed-stack PF investigation. |
| [`stackptr-writers-audit.md`](stackptr-writers-audit.md) | Cross-CPU `Thread.stack_ptr` writers | Enumerates all writers and cross-CPU value races. |
| [`futex-pi-audit-addendum.md`](futex-pi-audit-addendum.md) | `sys_futex` PI ops | Evidence-gated decision (no code change) + future implementation plan. |
| [`thp-maprange-audit.md`](thp-maprange-audit.md) | THP huge-blind `map_range` callers | Precondition audit for `AGENTS.md §16.14` before widening THP promotion. |
| [`mesa-gather-bug-report.md`](mesa-gather-bug-report.md) | llvmpipe AVX2 `vpgatherdd` fault | Tracks 256-bit gather faulting on unmapped address. |
| [`epiphany-swapchain-investigation.md`](epiphany-swapchain-investigation.md) | Epiphany `VK_ERROR_TOO_MANY_OBJECTS` | Source audit of WebProcess crash loop / swapchain pressure. |

## 2. Recent Session Reports in `artifacts/` (gitignored local reports)

- `artifacts/LOCKDEP-IRQ-AUDIT.md` — Root cause of `FRAME_ALLOCATOR`, `DSO_CACHE`, and `FRAME_TO_KEY` IRQ inversions (`RawSpinLock` does not mask IRQs for the hold) + `DSO_HITS` nesting artifact.
- `artifacts/landlock-vfs-hooks.md` — Landlock policy core design + unapplied `fsio.rs` hook patch sketch.
- `artifacts/roadmap-hardening-report.md` — Status of the 6 non-Chromium roadmap hardening tasks (4/6 done; Verus specs & demand-paged `execve` pending).
- `artifacts/firefox-check6/` — Firefox 159 multi-process run (`rounds=158410 timeouts=0`, HTTP/2 200; child `pid=12` exited via `libmozsandbox.so` `SetRemoteDataDecoderSandbox` `MOZ_CRASH(98)` with `MOZ_DISABLE_RDD_SANDBOX` unset and reporter fd `-1`).
- `artifacts/fedora-sandbox16/` / `artifacts/fedora-sandbox17/` — Full sandboxed multi-process Fedora Chromium passing runs.

## 3. Resolved Historical Issues (Consolidated)

### White Noise / Diagonal Shearing in `foot` under `mywima` *(formerly `WHITE-NOISE-ROOT-CAUSE.md`)*
- **Symptom:** `mywima` chrome rendered cleanly while `foot` (`wl_shm`) showed diagonal shearing/noise inside its `1260x705` tiled area (`stride=5040`, not 64-byte aligned).
- **Root causes fixed:**
  - `crates/kernel/src/drivers/virtio/gpu.rs`: added missing `padding: u32` to `VirtioGpuRespCapsetInfo` (40 B Linux match).
  - `crates/kernel/src/drivers/drm/virtgpu.rs`: checked `so.is_signaled()` before `SYNCOBJ_RESET`; guarded `dumb_buffers.insert` with `phys.0 != 0`.
  - `crates/kernel/src/drivers/drm/mod.rs`: `SYNCOBJ_WAIT` uses absolute `CLOCK_MONOTONIC`; validated `fb_id` before mutating `crtc.fb_id`; fixed `MODE_RMFB`/`GEM_CLOSE`/`PRIME_FD_TO_HANDLE` errnos; added `renderD128` gating and synthetic mmap offsets.
  - `crates/kernel/src/memory/space.rs`: protected `VmaKind::Device` VMAs from COW splitting and `dealloc_pages()` on teardown.
- **Verified:** `mmap_cow` + `kms_fault` passed; `artifacts/mywima_verify.png` clean.

### VirtIO-Net Bring-up *(formerly `virtio-net-future.md`)*
- Superseded: smoltcp TCP, UDP, IPv6, DNS, Unix sockets, HTTP/2, and TLS all pass (`curl_h2_probe`, `dnsprobe2`, sandboxed Chromium, Firefox 159).

### Mount Namespaces *(formerly `mount-namespace-plan.md`)*
- Implemented in `crates/kernel/src/fs/{ns,mount}.rs` and formally modeled in `crates/kernel-spec/src/mounts.rs`. See [`containers.md`](containers.md) and [`linux-vs-dragos-fs.md`](linux-vs-dragos-fs.md).

---
**See also:** [`README.md`](README.md) · [`architecture.md`](architecture.md) · [`tooling.md`](tooling.md) · [`kernel-roadmap.md`](kernel-roadmap.md)
