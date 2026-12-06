# Epiphany swapchain investigation — `VK_ERROR_TOO_MANY_OBJECTS` + WebProcess crash loop

**Date:** 2026-12-06
**Status: INVESTIGATION**

Read-only source audit. No builds or tests were run. The guest serial logs for
boots vm_vv1–vv3 were **not present** in `/tmp/opencode/` at audit time (that
directory contains only probe binaries/logs such as `damageprobe/`,
`primeprobe/`, `build_bwrap_diag*.log`), so log-derived symptoms below are
taken from the task brief and from `docs/TODO.md:348-358`, which records the
same failure. Every kernel file:line cited was verified with read/grep.

---

## 1. Symptom recap and the two-stack split

Epiphany (GNOME Web, WebKitGTK 2.54.3 guest binary, staged by
`scripts/build-fs.sh:1748-1770`) launches: window and toolbar render, web
page stays blank. Serial logs show, within seconds:

- repeated `vkCreateSwapchainKHR(): Too many objects of the type have
  already been created. (VK_ERROR_TOO_MANY_OBJECTS)` (`-10`) from GDK;
- repeated `epiphany: Web process crashed` (WebKitWebProcess start/crash
  loop), while WebKitNetworkProcess starts OK;
- sometimes `Gsk-CRITICAL: Failed to load shader program: Compilation
  failure in shader gskgpuroundedcolor` (and `gskgpuconvert`).

Identical at 4 GiB and 8 GiB guest RAM. The earlier boot wedge at Epiphany
startup is fixed (mm-lock); this is separate. mywima (Smithay, direct
DRM/KMS) and foot render fine; GTK4 clients are the failing case.

Two different graphics stacks are involved, and they fail semi-independently:

1. **Epiphany UI process — GTK4/GDK.** GDK's Vulkan renderer asks Mesa's
   virtio Vulkan driver (Venus) for a WSI swapchain: `vkCreateSwapchainKHR`.
   From Mesa's design (guest-side knowledge, not in this repo): Venus WSI
   images are backed by per-image buffer objects (blobs / 3D resources
   created through `VIRTGPU_RESOURCE_CREATE` / `VIRTGPU_RESOURCE_CREATE_BLOB`
   and destroyed with `drmCloseBufferHandle`, i.e. `GEM_CLOSE`), presented
   to the Wayland compositor as dma-buf/`zwp_linux_buffer_params` buffers or
   copied. `vkDestroySwapchainKHR` must destroy every image BO. When Mesa's
   backing allocation fails, the loader surfaces a `VkResult` — the
   `-10 TOO_MANY_OBJECTS` here is Mesa/GDK's report, **not** a kernel errno;
   the kernel-side causes that produce it are ENOMEM from resource create,
   host rejection of `RESOURCE_CREATE_3D`/blob, or exhaustion of a fixed
   kernel table (all audited below). The toolbar still renders because GDK
   falls back to GL/cairo when Vulkan fails.

2. **WebKitWebProcess — GL TextureMapper / GPU process compositing.**
   Web content is rendered with GL and presented to the UI process. A
   crash loop here blanks the page even if the UI shell paints. This stack
   needs an EGL/GL context on `/dev/dri/renderD128` (node exists:
   `crates/kernel/src/fs/devdri.rs:72-82`, comment
   `crates/kernel/src/lib.rs:220`), PRIME/dma-buf import of compositor
   buffers, and — unless the sandbox is fully disabled — a bubblewrap-style
   sandbox launcher (§5).

mywima differs from both: it is the compositor. It creates a small, fixed
pool of scanout buffers (double-buffering), imports client dma-bufs via
`PRIME_FD_TO_HANDLE`, creates kernel FBs from them (`MODE_ADDFB2`), flips,
and destroys FBs in the natural order (FB dropped before the client is told
the buffer is released). That ordering is exactly the one the buggy
destroy paths below happen to survive. Epiphany/GDK-Venus and WebKit churn
buffers in the opposite order (destroy while a compositor FB still
references them, destroy on process crash), which is where the leaks are.

---

## 2. Resource lifecycle audit (task 1)

### 2.1 Where objects live

One global, process-agnostic namespace — there is no per-file/per-fd GEM
handle table:

- `DrmDevice::dumb_buffers: BTreeMap<u32, DumbBuffer>` and
  `gem_objects: BTreeMap<u32, GemObject>`
  (`crates/kernel/src/drivers/drm/types.rs:170-197`).
- Handles come from a monotonic `next_id` (`types.rs:222-226`,
  `alloc_id()`), never reused.
- `VirtgpuManager::resources: BTreeMap<u32, VirtgpuResource3d>` keyed by the
  **same** BO handle (`crates/kernel/src/drivers/drm/virtgpu.rs:155-185`),
  plus `contexts` keyed by ctx id.
- Host virtio-gpu resource ids come from one shared monotonic
  `RESOURCE_ID_COUNTER` starting at 1
  (`crates/kernel/src/drivers/virtio/gpu.rs:35`), used by both the 2D dumb
  path (`gpu.rs:1508-1511`, called at
  `crates/kernel/src/drivers/drm/mod.rs:3744`) and the 3D/blob paths
  (`virtgpu.rs:175-178`). (The stale comment at `virtgpu.rs:198-205`
  describing two allocators starting at 1 and 100 no longer matches the
  code; the unified counter is correct and ids cannot collide.)
- `VirtuGpuResource3d` (`virtgpu.rs:125-153`) has **no `owner_pid` field** —
  ownership is only recorded on the mirrored `DumbBuffer`
  (`types.rs:92-94`). This matters in §2.5.

Resource create registers the object in **both** tables with the same
handle and host rid:

- `RESOURCE_CREATE` (3D): manager entry `virtgpu.rs:633-657`, then a
  `dumb_buffers` mirror with `is_3d: true` and `owner_pid` set
  (`virtgpu.rs:659-682`). Host failure frees the guest pages and returns
  ENOMEM (`virtgpu.rs:613-627`) — correct.
- `RESOURCE_CREATE_BLOB`: manager entry `virtgpu.rs:2356-2376`; the dumb
  mirror is inserted **only if `phys.0 != 0`** (`virtgpu.rs:2378-2399`),
  i.e. only for GUEST blobs. HOST3D / HOST3D_GUEST blobs (Venus ring blobs,
  Mesa virgl upload buffers) get **no dumb entry and no owner record**.

`RESOURCE_INFO` answers from the dumb mirror first, then the manager
(`virtgpu.rs:732-758`), ENOENT only if in neither. The dispatcher
(`crates/kernel/src/drivers/drm/mod.rs:971-981, 989-1015`) returns ENOTTY
for unhandled ioctls, per AGENTS.md §0 — correct, and there correctly is
no `VIRTGPU_RESOURCE_UNREF`/`CONTEXT_DESTROY` ioctl (upstream has none;
GEM close and fd teardown are the reclaim paths —
`crates/drm-uapi/src/lib.rs:122-139`, `mod.rs:4011-4013`).

### 2.2 `GEM_CLOSE` — the only 3D reclaim path, and it strands objects

`handle_gem_close` (`mod.rs:3974-4105`) is the sole path that can release a
3D/blob resource to the host (comment at `mod.rs:4007-4014` says so, and
the code is clearly the product of a recent double-unref fix — see the
ledger at `virtgpu.rs:189-254`). It still has an ordering defect:

1. **The dumb mirror is removed first, unconditionally**
   (`mod.rs:3996-4005`). Only `pool_rid` is kept.
2. The still-referenced check runs *after* removal
   (`mod.rs:4015-4021`): FB lookup still works (separate table), but the
   `find_dumb(handle).map(|d| d.map_count > 0)` arm now always sees the
   entry already gone — the map_count deferral is dead code, and a buffer
   destroyed while mapped has its pages freed under live PTEs (the
   use-after-free `handle_destroy_dumb` is careful to avoid at
   `mod.rs:3892-3916`).
3. If an FB references the handle, it prints `deferred` and **returns 0
   success** (`mod.rs:4022-4025`). Mesa/libdrm forgets the handle.
4. If the manager `refcount > 0` after decrement, it likewise returns 0
   (`mod.rs:4027-4037`) — with the dumb entry already gone.
5. `handle_rm_fb` (`mod.rs:2814-2829`) merely removes the FB row. Nothing
   retries a deferred close when the last FB/mmap goes away.
6. Process-exit cleanup (§2.5) scans only `dumb_buffers`, so an object
   stranded by step 3/4 is invisible to every reclaim path. The manager
   entry, host rid (never unref'd), and guest pages leak permanently.

This is not hypothetical for the Wayland presentation path: the compositor
imports a client buffer with `PRIME_FD_TO_HANDLE`, which returns the
**same global handle** (`mod.rs:4288`), and creates an FB from it. The
client (GDK/Venus swapchain, WebKit) then destroys its image BO with
`GEM_CLOSE` while the compositor's FB still references that handle →
deferred-success → permanent leak of one host texture + ~4 MiB of guest
pages per swapchain image. A GDK retry loop recreating swapchains leaks
at that rate per attempt.

Two smaller `GEM_CLOSE` defects:

- Pure 2D dumb buffers closed via `GEM_CLOSE` (not `MODE_DESTROY_DUMB`)
  hit the `pool_rid` tail at `mod.rs:4099-4102`: host rid unref'd, but the
  guest pages are **never returned** — the `DumbBuffer` (with phys/pages)
  was removed at step 1 and only its rid was kept. (The comment at
  `mod.rs:4013-4014` claims "the page release below stays", but the page
  release at `mod.rs:4083-4097` only runs for manager entries.)
- Unknown handle returns `EINVAL` (`mod.rs:4103-4104`) after the dumb
  removal side effect — a second close of an already-deferred handle
  therefore reports failure for an object the kernel still (invisibly)
  holds in the manager table.

### 2.3 `MODE_DESTROY_DUMB` vs `GEM_CLOSE` cross-table hazards

`handle_destroy_dumb` (`mod.rs:3842-3918`) removes the dumb entry, unrefs
the host rid, and frees pages iff `map_count == 0` — but never touches
`mgr.resources`. For a 3D resource (registered in both tables,
§2.1) destroyed this way, a later `GEM_CLOSE` double-unrefs the host rid
and double-frees the pages. The in-tree ledger comment records exactly
this having happened in measurement: ~470 host `INVALID_RESOURCE_ID`
rejections per 90 s (`virtgpu.rs:191-210`, `mod.rs:3985-3990`). The current
`GEM_CLOSE` was rewritten to tolerate it (single unref from whichever
table), but `DESTROY_DUMB`-first ordering still double-frees pages into
the frame allocator, whose double-free guard panics
(`crates/kernel/src/memory/frame.rs:207-211`) or, if the frames were
already reallocated, aliases live memory. Conversely
`GEM_CLOSE`-first makes a later `DESTROY_DUMB` return ENOENT
(`mod.rs:3860-3863`). Which destroy Mesa issues depends on the backend
(GBM-dumb → `MODE_DESTROY_DUMB`; virgl/Venus winsys → `GEM_CLOSE`), and
since 3D resources sit in the dumb table too, both orderings reach the
same handles. `map_count` accounting itself is: incremented on DRM-fd
mmap (`crates/kernel/src/arch/x86_64/syscalls/mod.rs:744-751`), on
dma-buf-fd mmap (`syscalls/mod.rs:794-801`), and on PRIME export
(`mod.rs:4155`); decremented on munmap
(`crates/kernel/src/arch/x86_64/syscalls/mem.rs:179-185`, saturating) and
on `DmaBufFile::drop` (`types.rs:140-150`).

### 2.4 Blob create failure leaks guest pages; contexts are never destroyed

- `handle_virtgpu_resource_create_blob`: guest pages are allocated at
  `virtgpu.rs:2243-2252`; the cmd-payload submit failure returns EINVAL
  (`virtgpu.rs:2317-2324`) and the host-create failure returns ENOMEM
  (`virtgpu.rs:2348-2351`) — **neither frees the pages**, unlike
  `RESOURCE_CREATE` (`virtgpu.rs:620-626`). Once the host starts rejecting
  creates (see H1/H2), every retry leaks pages and the ENOMEM becomes
  self-sustaining. The rid/handle consumed are simply burned (monotonic
  counters, harmless).
- Contexts: `mgr.contexts.insert` at `virtgpu.rs:1216` (implicit virgl,
  from EXECBUFFER) and `virtgpu.rs:2524` (CONTEXT_INIT) are the only two
  writes; there is no `contexts.remove` anywhere. `ctx_destroy`
  (`gpu.rs:1921-1944`) and `ctx_detach_resource` (`gpu.rs:1974-1998`)
  exist but have **zero callers** in `crates/kernel/src` (grep-verified).
  EXECBUFFER attaches every referenced BO to the context on every submit
  (`virtgpu.rs:1319-1366`, attach at `:1326`) and nothing ever detaches.
  Every VkInstance/context creation by a churny client (GDK Vulkan
  fallback retries) permanently adds a host context and its ring blobs.

### 2.5 Process-exit cleanup misses most of what a crashing client owned

`cleanup_process_resources` (`mod.rs:4660-4717`), called from thread exit:

- collects handles only from `dumb_buffers` where `owner_pid == pid`
  (`mod.rs:4667-4671`) and `gem_objects` (`mod.rs:4691-4701`);
- for each dumb handle it removes the entry and unrefs the host rid
  (`mod.rs:4675-4687`) — but **never removes the manager entry and never
  calls `dealloc_pages`**. A crashed process's 3D resources leak their
  manager entries and guest pages forever (host rid *is* unref'd);
- HOST3D blobs have no dumb entry (§2.1) and `VirtuGpuResource3d` has no
  owner field (§2.1), so they are not even candidates: manager entry,
  host rid, and hostmem-window allocation leak per crashed process;
- objects already stranded by a deferred `GEM_CLOSE` (§2.2 has no dumb
  entry) are likewise invisible.

This is the amplifier for the WebProcess crash loop: whatever crashes
WebKitWebProcess the first time, every restart leaks a full working set
of GL/Venus resources (guest pages + manager entries + host blobs), and
each subsequent start is closer to ENOMEM. It also explains why the
failure arrives "within seconds" and does not improve with more RAM:
host-side resources and kernel table entries are the scarce resource,
and they leak per crash regardless of guest RAM size.

### 2.6 PRIME / dma-buf refcount asymmetry

- `PRIME_FD_TO_HANDLE` increments the manager `refcount`
  (`mod.rs:4245-4251`) and attaches the resource to the caller's context
  (`mod.rs:4257-4279`).
- There is no matching decrement on dma-buf fd close: `DmaBufFile::drop`
  (`types.rs:140-150`) only decrements the dumb mirror's `map_count`,
  found by physical-address scan — which silently does nothing if the
  dumb entry was already removed by `GEM_CLOSE` (§2.2 step 1).
- `prime_handles` (fd-number → handle, global, no pid key) is inserted at
  `mod.rs:4205` and `:4285` and **never removed** (grep: zero
  `prime_handles.remove` in the tree). Entries from dead processes
  persist and cross-process fd-number collisions overwrite each other.
- `mmap_offsets` (`types.rs:264-270`) similarly only ever inserts — every
  `MAP_DUMB` (`mod.rs:3834`) permanently adds an entry.
- Net effect: a buffer whose importer closes the fd without `GEM_CLOSE`
  (or whose exporter closed first) can sit at `refcount > 0` /
  `map_count > 0` forever, making both destroy paths report success
  while keeping the object (H6).

### 2.7 Fixed-size tables

- **Frame allocator free runs:** `MAX_FREE_RUNS = 4096`
  (`crates/kernel/src/memory/frame.rs:10`), a fixed
  `[(u64,u64); 4096]` array (`frame.rs:16`). `push_free`
  (`frame.rs:112-140`) coalesces with only the *first* adjacent run found
  and returns (no transitive/three-way merge), and when the table is full
  the free is **silently dropped** — the comment at `frame.rs:138-139`
  admits "free list is full, pages leaked". Allocation is bump-from-region
  (`frame.rs:178-204`) after first-fit from the free list
  (`frame.rs:85-105`). Free-run count is **independent of RAM size**,
  matching the 4 GiB == 8 GiB symptom: under swapchain churn with
  interleaved long-lived allocations, fragmentation fills 4096 runs
  quickly, after which every freed image leaks its pages and the bump
  pointer races to the end of RAM.
- Syncobjs (`crates/kernel/src/drivers/drm/syncobj.rs:41-55`) and the
  rid ledger `LIVE_RIDS` (`virtgpu.rs:216`) are unbounded `BTreeMap`/`Vec`
  with monotonic ids — growth/memory and O(n) scan costs, but no hard
  limit.
- `PENDING_UNREF` (scanout-deferred host unrefs,
  `crates/kernel/src/drivers/virtio/gpu.rs:623-624, 1522-1555`) is reaped
  only from `set_scanout` (`gpu.rs:1289`); bounded by distinct scanout
  rids, not a plausible exhaustion source. `unref_resource` itself is
  correctly single-shot now (`gpu.rs:1572+` comment: no explicit
  DETACH_BACKING).

### 2.8 Dumb-buffer create path (task 2) — mostly sound

`handle_create_dumb` (`mod.rs:3668-3802`): pitch/size now match upstream
(`virtgpu_gem::dumb_create_upstream`, `mod.rs:3702-3714`); host 2D create
failure falls back to the GOP blit path with an unref attempt
(`mod.rs:3750-3770`); pages from `FRAME_ALLOCATOR` (`mod.rs:3721-3724`,
ENOMEM on failure). Only leak: if `GLOBAL_DRM` is None at insert time it
returns ENOMEM (`mod.rs:3775`) after allocating pages + host resource —
unreachable in practice (device exists before any client runs). This is
the path mywima/foot scanout and GBM-dumb use; it is not where Epiphany
dies, but its buffers share the tables in §2.1, so §2.2/§2.3 apply to
them too.

---

## 3. Ranked hypotheses

| # | Hypothesis | Primary evidence | Predicted signature |
|---|---|---|---|
| H1 | **Deferred `GEM_CLOSE` strands presented swapchain images.** Close removes the dumb mirror before the FB/refcount checks and returns success; RMFB/process-exit never retry. Each GDK/Venus image presented to mywima (FB created from the same global handle) and then destroyed by the client leaks host texture + guest pages. GDK's retry loop leaks per attempt → Mesa resource-create ENOMEM → `VK_ERROR_TOO_MANY_OBJECTS`. | `mod.rs:3996-4025`, `4027-4037`; `handle_rm_fb` `mod.rs:2814-2829`; cleanup scans only dumb `mod.rs:4667-4671`; same-handle import `mod.rs:4288` | `gem_close deferred` prints at a rate matching swapchain recreates; `mgr.resources` count and host-live rids climb monotonically; RESOURCE_CREATE/BLOB ENOMEM rate rises over tens of seconds; leak stops if the client never presents (e.g. `GSK_RENDERER=cairo` avoids Vulkan swapchain churn — see §4) |
| H2 | **Crash-loop leak in process-exit cleanup.** `cleanup_process_resources` never removes manager entries or frees 3D pages, and cannot see HOST3D blobs at all. Every WebKitWebProcess crash leaks its GL/Venus working set; restarts accelerate exhaustion. | `mod.rs:4660-4717` (no `dealloc_pages`/`resources.remove` in the dumb loop); no dumb mirror for host blobs `virtgpu.rs:2378`; no `owner_pid` on `VirtuGpuResource3d` `virtgpu.rs:125-153` | Manager-entry count steps up at each `Web process crashed`, never down; step size ≈ web process's resource count; HOST3D (Venus ring/upload) rids accumulate on host even when guest pages don't |
| H3 | **Host contexts leak per graphics-instance creation.** `ctx_destroy`/`ctx_detach_resource` have zero callers; `contexts` is insert-only. GDK retrying Vulkan (and WebKit restarting GL) adds a host context + ring blobs each time. | `gpu.rs:1921,1974` definitions only (grep: no callers); inserts `virtgpu.rs:1216,2524`; attach-per-submit never detached `virtgpu.rs:1326` | `contexts.len()` and host context count grow with each launch/retry; failures begin after a *count* threshold, quickly and RAM-independently |
| H4 | **Frame-allocator free-run exhaustion.** 4096-run free list, single-neighbor coalescing, silent drop when full. Independent of RAM size → matches 4 GiB == 8 GiB. | `frame.rs:10,16,112-140` | `free_count` pinned at 4096 while `alloc_stats` alloc−dealloc gap grows; bump region nears end; ENOMEM from `alloc_pages` in create paths (`virtgpu.rs:482`, `mod.rs:3721`) with plenty of nominally-free RAM |
| H5 | **Blob-create failure page leak (spiral amplifier).** Failed HOST3D/GUEST blob creates leak guest pages, so once H1–H3 start host rejections, ENOMEM persists even if the host recovers. | `virtgpu.rs:2317-2324,2348-2351` vs correct free at `virtgpu.rs:620-626` | Guest-page leak continues after host-create failures stop; alloc−dealloc gap grows at blob-failure rate |
| H6 | **PRIME refcount/map_count asymmetry strands buffers.** `FD_TO_HANDLE` +refcount, fd close never −refcount; `DmaBufFile::drop` map_count decrement no-ops after dumb removal; `prime_handles`/`mmap_offsets` never pruned. | `mod.rs:4245-4251` vs `types.rs:140-150`; `mod.rs:4205,4285` (no removes); `types.rs:264-270` | Objects stuck at `refcount>0` observed via repeated `gem_close … kept alive` (`mod.rs:4032-4035`) or `SKIP RECLAIM (live mapping)` (`mod.rs:3908-3915`) with no live client fd |
| H7 | **Cross-path double-destroy corruption.** `DESTROY_DUMB`-first on a 3D handle leaves the manager entry → later `GEM_CLOSE` double-unrefs (measured historically) and double-frees pages. | `mod.rs:3842-3918` (no manager touch); ledger comment `virtgpu.rs:191-210`; double-free panic `frame.rs:209-211` | `[rid] UNKNOWN unref` / host `0x1203` errors, or `FRAME DOUBLE FREE` panic; would likely present as kernel panic/corruption rather than clean ENOMEM loop — ranked last |

GSK shader failures (`gskgpuroundedcolor`/`gskgpuconvert`) are treated as
a *symptom*, not a root cause: they appear "sometimes", the toolbar still
renders (GDK falls back), and they are consistent with the UI process
dropping from Vulkan to its GL renderer mid-churn, where host virgl
shader translation is weakest. H1–H3 predict exactly the resource pressure
under which such fallbacks start failing too.

---

## 4. Instrumentation plan

Add counters (Atomics or fields on `VirtgpuManager`/`DrmDevice`), printed
to serial (`dprint!`) every ~5 s and on every create-path ENOMEM. All
sites are existing `dprintln!` locations — no new plumbing needed.

**Counters to add:**

1. `DRM` (in `mod.rs`): `gem_close_total`, `gem_close_freed_mgr`,
   `gem_close_freed_pool2d`, `gem_close_deferred_fb`,
   `gem_close_deferred_refcount`, `gem_close_no_record`;
   `destroy_dumb_total`, `destroy_dumb_skipped_reclaim`;
   `create_dumb`, `create_dumb_enomem`; `rmfb_total`.
2. `VIRTGPU` (in `virtgpu.rs`): `res_create_total/enomem_pages/enomem_host`,
   `blob_create_total/enomem_pages/enomem_host/einval_cmd`;
   `ctx_init_total`, `implicit_ctx_total`; periodic dump of
   `mgr.resources.len()`, `mgr.contexts.len()`, sum of `refcount>1`
   entries.
3. `PRIME` (in `mod.rs`): `handle_to_fd_total`, `fd_to_handle_total`,
   `prime_handles.len()`, `mmap_offsets.len()`.
4. `FRAME_ALLOCATOR` (`frame.rs`): expose `free_count`, max watermark,
   and `alloc_stats()` (`frame.rs:53-55` already tracks alloc/dealloc
   totals) in the periodic dump.
5. `GPU` (`gpu.rs`): `PENDING_UNREF.len()`, host-live rid count
   (`LIVE_RIDS.len()` already maintained at `virtgpu.rs:216-254`).
6. Process cleanup (`mod.rs:4660`): count removed per exit, split by
   dumb/gem/manager-visible.

**Expected readings per hypothesis:**

- **H1:** `gem_close_deferred_fb` increments in lockstep with swapchain
  destroys; `mgr.resources.len()` and `LIVE_RIDS.len()` grow during
  Epiphany run, flat during foot-only run; `res_create_enomem_host`
  starts after growth crosses some level.
- **H2:** `mgr.resources.len()` steps up at each WebProcess crash
  (timestamp-correlate with `Web process crashed`); step persists after
  process exit.
- **H3:** `mgr.contexts.len()` grows per launch/retry and never shrinks;
  flat if GDK stops retrying Vulkan (cairo renderer).
- **H4:** `free_count == 4096` saturated, watermark hit early; alloc−dealloc
  gap grows while host creates still succeed.
- **H5:** `blob_create_enomem_host` followed by continued page-gap growth
  even in intervals with zero host failures.
- **H6:** repeated `kept alive` prints (`mod.rs:4033`) for the same
  handle; `prime_handles.len()`/`mmap_offsets.len()` climb without bound.

Discriminating experiment order: (a) launch Epiphany with
`GSK_RENDERER=cairo` (no Vulkan/GL in UI process) — if the UI-process
leak counters go flat, H1/H3 (UI-side) are confirmed as the
swapchain-error source; (b) watch counters across one WebProcess crash
cycle to confirm/refute H2's step pattern; (c) check `free_count`
saturation timing for H4.

---

## 5. WebKitWebProcess: sandbox audit (task 3)

Staging **already disables the sandbox** in the Epiphany unit:
`WEBKIT_FORCE_SANDBOX = "0"` and
`WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS = "1"`
(`scripts/build-fs.sh:936-937`, unit at `:922-949`), plus
`GLYCIN_DISABLE_SANDBOX` at `:939`. The guest binaries are the Arch
WebKitGTK 2.54.3 package staged at `scripts/build-fs.sh:1748-1770`
(`WebKitWebProcess`, `WebKitNetworkProcess`, `WebKitGPUProcess`); the
extract tree was not present at audit time, so binary-level sandbox
support could not be strings-checked — but with the env above set, a
correctly built WebKitGTK should not invoke bubblewrap/landlock at all.
The consistent observation that **WebKitNetworkProcess starts OK** also
fits: the network process's sandbox is seccomp-only, whereas the web
process is the one that needs the bwrap/landlock machinery. If the env
somehow fails to reach the web process (it is spawned by the UI process,
inheriting its environment — but Epiphany is launched via
`/bin/sh -c exec ...` at `build-fs.sh:926`, and the unit env is applied
by draginit to the shell, which execs Epiphany), the failure mode below
applies. Verify propagation by dumping `/proc/<webprocess-pid>/environ`
or by counting the syscalls below — currently uncountable without
instrumentation (§4).

Kernel-side readiness for what a sandboxed WebKit would need:

| Syscall | Number | DragOS state |
|---|---|---|
| `landlock_create_ruleset` / `add_rule` / `restrict_self` | 444 / 445 / 446 | **No dispatch arm** → catch-all ENOSYS (`syscalls/mod.rs:1163-1165`); the comment at `syscalls/mod.rs:1123` explicitly notes "real landlock numbers are 444-446" while stubbing 454 |
| `pidfd_open` / `pidfd_send_signal` / `pidfd_getfd` / `process_madvise` | 434 / 438 / 439 / 440 | No dispatch arms (grep-verified) → ENOSYS |
| `clone3` | 435 | Implemented via `sys_clone` (`syscalls/mod.rs:882`; clone3 arg parsing `syscalls/proc.rs:309-359`) |
| `seccomp` (+ USER_NOTIF) | 317 | Implemented (`syscalls/mod.rs:949`); filter evaluation incl. `UserNotif` park-and-wake at `syscalls/mod.rs:527-611` |
| `unshare` / `setns` / `mount` / `umount2` / `pivot_root` / `mount_setattr` | 272 / 308 / 165 / 166 / — / 442 | Dispatched (`syscalls/mod.rs:1046, 1119, 913-914, 1153`) |
| `memfd_create`, `io_uring_setup/enter/register` | 319, 425–427 | Dispatched (`syscalls/mod.rs:1112, 1130-1143`) |

Verdict: landlock/pidfd ENOSYS is the right answer *shape* for a client
that probes (WebKit checks availability and degrades), but a sandboxed
bubblewrap launch that *requires* them would exit — reported upstream as
a web-process crash. Because the staged env disables the sandbox, this
is **not** the leading explanation; it becomes leading only if §6's
sandbox toggle changes behaviour or if syscall counting shows 444–446
being called despite the env. Independent WebProcess crash candidates
that survive sandbox-off: GL/EGL context creation on the render node
failing under the same resource pressure (H1/H2), and WebKit's dmabuf
renderer requiring modifier/dmabuf-feedback support the compositor path
may not provide (`WEBKIT_DISABLE_DMABUF_RENDERER`, §6).

---

## 6. Env-toggle discrimination matrix

All toggles go in the Epiphany unit env (`scripts/build-fs.sh:932-948`).
Note draginit already forces `LIBGL_ALWAYS_SOFTWARE=0` + virgl
`GALLIUM_DRIVER` when virgl is detected
(`userspace/draginit/src/main.rs:258-267`), and the unit env is applied
on top for the Epiphany process tree.

| Toggle | H1 (deferred-close swapchain leak) | H2 (crash-cleanup leak) | H3 (context leak) | H4 (free-run exhaustion) | H5/H6 | WebProcess sandbox/dmabuf |
|---|---|---|---|---|---|---|
| `GSK_RENDERER=cairo` | **Swapchain errors vanish** (no Vulkan WSI in UI process); page may still blank if WebProcess dies independently | UI-side leak stops; WebProcess steps remain | Context growth stops in UI process | Slows (less churn) | Unchanged | No effect on WebProcess |
| `GSK_RENDERER=gl` (force GL, skip Vulkan probe) | Same as cairo for the `-10` error; GL renderer path exercised instead | — | No Venus contexts created | Slows | — | — |
| `WEBKIT_DISABLE_DMABUF_RENDERER=1` | No change to UI swapchain | No change | No change | No change | — | **Page appears / crash loop stops** if dmabuf renderer was the WebProcess killer; no change ⇒ demote dmabuf |
| `WEBKIT_DISABLE_COMPOSITING_MODE=1` | No change | No change | No change | No change | — | Page renders in software (TextureMapper CPU path) if GL compositing/GPUProcess was crashing; also removes `gskgpu*` shader dependence in web content |
| `LIBGL_ALWAYS_SOFTWARE=1` | No change (Vulkan unaffected) | WebProcess GL goes llvmpipe: if crash loop stops, WebProcess death was virgl-side (shader/context), and leak rates change character | No Venus change | Slower leak | — | GSK `gskgpu*` criticals should vanish if they were virgl shader-translation failures |
| Sandbox re-enabled (remove `WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS`, keep `WEBKIT_FORCE_SANDBOX=1`) | No change | No change | No change | No change | — | **Worse**: expect immediate WebProcess exec failure via bwrap/landlock ENOSYS (§5). If identical to baseline, env was never reaching the process — fix propagation first, then re-test |
| Sandbox env already off (baseline) + confirm via `/proc/<pid>/environ` | — | — | — | — | — | If 444–446 still called (syscall trace), env propagation is broken → treat sandbox as live hypothesis |

Reading the matrix: the symptom pair (`-10` errors **and** WebProcess
crashes) needs at least one UI-side cause (H1/H3/H4) and one
web-process cause (H2 amp­lify­ing an independent WebProcess death — dmabuf,
GL compositing, or sandbox). `GSK_RENDERER=cairo` + counters (§4) is the
single most informative run: it kills the entire Vulkan/swapchain branch
while leaving WebKit untouched, separating the two stacks in one boot.

---

## 7. Suggested fix order (for the implementing pass, not done here)

1. **Restructure `handle_gem_close`** (`mod.rs:3974-4105`): peek (don't
   remove) the dumb mirror; compute still-referenced/refcount first;
   only remove entries when actually freeing. Record deferred closes in
   a small `BTreeMap<handle, …>` retried from `handle_rm_fb`, munmap
   reaching `map_count==0`, and `DmaBufFile::drop` — or, simpler and
   closer to Linux, make the *last* close do the work by keeping the
   handle alive in the table until refs drop (refcount the FB/mmap
   references instead of deferring the close itself).
2. **Complete `cleanup_process_resources`** (`mod.rs:4660-4717`): add
   `owner_pid` to `VirtuGpuResource3d` (set at both create sites,
   `virtgpu.rs:633`, `:2356`), iterate manager resources by owner,
   remove entries, unref host rids, and `dealloc_pages` for guest-backed
   objects (skip HOST3D). Include blobs regardless of dumb-mirror
   presence.
3. **Free pages on blob-create failure** (`virtgpu.rs:2317-2324`,
   `2348-2351`), mirroring `virtgpu.rs:620-626`.
4. **Destroy contexts on teardown**: call `ctx_destroy` (`gpu.rs:1921`)
   and remove from `mgr.contexts` when the owning process exits (needs
   the owner tracking from #2; upstream destroys contexts at file
   release). Detach resources (`gpu.rs:1974`) before unref where the
   host requires it — verify against QEMU virglrenderer behaviour
   before adding per-submit detaches (§2.4 comment warns this host
   differs from Linux).
5. **Frame allocator**: full three-way coalescing in `push_free`
   (`frame.rs:112-140`) and a spill path (e.g. merge smallest runs or a
   secondary list) instead of silent drop at 4096 runs; add the
   `free_count` watermark from §4 permanently.
6. **PRIME bookkeeping**: decrement manager refcount on dma-buf fd
   close; prune `prime_handles` on close (key by (pid,fd) or validate
   against the fd table); prune `mmap_offsets` on final munmap.
7. **Unify destroy semantics**: make `MODE_DESTROY_DUMB` and
   `GEM_CLOSE` funnel into one `release_handle(handle)` helper that
   handles both tables exactly once (the §2.2/§2.3 split is the root
   shape of H1/H7).

Per `docs/TODO.md:348-358`, the long-term option remains upstream
virtio-gpu via LinuxKPI, which would replace these paths wholesale; the
fixes above are the measure-twice short term.
