# SHEAR-HANDOFF — 3D virgl scanout renders a horizontally sheared image

**Status (2026-10-18): UPDATED.**
- The "no draws" failure of the 3D path under `gtk,gl=on` is FIXED at the
  source: the host advertises `VIRGL_CAP_ARB_BUFFER_STORAGE`, which makes Mesa
  create persistent/coherent HOST3D upload buffers; `handle_virtgpu_resource_create_blob`
  now accepts the blob command payload and submits it as a SUBMIT_3D. See
  `scratch/EXPERIMENTS.md` §16.
- The shearing **is a real on-screen artifact** (visible on the desktop, not a
  `grim` capture artifact): the sheared frame is the correct frame with its
  columns permuted (col-sorted correlation 0.983, period 25 capture px), and it
  appears with the capset bit cleared as well (E22, E30, E31). The "capture
  artifact" claim in §17 of `scratch/EXPERIMENTS.md` is **retracted**.
- The earlier "root cause is NOT in this repository" (§14) and the bit31 capset
  mask are superseded; the shear's cause is still under investigation
  (host-side GL probe in progress).
- **Dec 3 decisive update (still OPEN):** compositor-independent DRM tests
  `dynrainbow` (2D dumb buffer + `PAGE_FLIP`) and `dynrainbow3d` (3D texture via
  `VIRTGPU_RESOURCE_CREATE` + `VIRTGPU_MAP` + `TRANSFER_TO_HOST` + flip) both
  render cleanly. Kernel DRM 2D-flip and 3D-texture-transfer presentation are
  clean; the artifact is in the host Mesa GL / virgl `EXECBUFFER` path used by
  the compositor (QEMU/virglrenderer). See §17. This supersedes the
  "probe in progress" status above; the defect remains OPEN.

**Historical status (superseded): 1 Hz black-screen flicker is FIXED (CCMD 17
fix in gpu.rs). Read §3 before forming any theory — four plausible theories have
already been disproven by measurement, and two "fixes" made things worse.**

---

## 1. The symptom

DragOS guest, QEMU 11.1, virtio-gpu + virgl3D, mywima (Smithay/Mesa) compositor
in a Wayland session at 1280x800.

The screen shows a **horizontally sheared / column-repeated** image. Described
independently from screenshots as:

- hard **vertical banding, period ~16 px (64 bytes)**, constant across the width,
  no drift
- vertical colour gradient preserved (orange top, green bottom)
- **present from the very first frame**, **whole screen, uniform**
- hues correct, "washed out"; no red/blue swap
- no boundary at y=800 or y=832

Reproduces with **zero kernel panics, zero BADRIP, all 5 boot selftests passing**.

---

## 2. Two observations that did most of the work

Both came from the user, not from the code. Neither was derivable from the tree.

1. **SUPERSEDED — the terminal window does shear too.** This observation was
   corrected after the fact, by direct observation of the running system:
   the user reported that the **entire display** is sheared (not only the
   wallpaper), with virgl active. All of §1's measurements are consistent
   with a sampling-path fault, and the whole-display symptom is exactly what
   the mechanism hypotheses of §11.3 describe. Trust this corrected
   statement. The original text is kept only to show which claim was
   disproven, and to warn future readers not to "fix" the terminal path
   because it looks fine.

2. **mywima renders correctly on the HOST, including with
   `LIBGL_ALWAYS_SOFTWARE=1`.** Same compositor binary, same llvmpipe/swrast
   renderer the guest is forced to use. Only the *driver supplying the buffer*
   differs.

Together these move the fault out of the compositor, out of the renderer, and
out of the GL call sequence, and into **our driver's buffer handling**.

Note the guest is necessarily software-rendered: `/usr/lib/dri` contains only
`swrast_dri.so` and `kms_swrast_dri.so` — **there is no `virgl_dri.so`**.

---

## 3. Eliminated — do not re-derive these

Each was measured, not assumed.

| theory | how it died |
|---|---|
| **Stride mismatch on `SET_SCANOUT`/`RESOURCE_FLUSH`** | Structurally impossible. `VirtioGpuSetScanout` = `{hdr, rect, scanout_id, resource_id}`; `VirtioGpuResourceFlush` = `{hdr, rect, resource_id, pad}`. **Neither carries a stride.** Stride exists only on `SET_SCANOUT_BLOB`, a different branch. |
| **Format mismatch** | 3D path uses `SET_SCANOUT`, which has no format field. Format comes from `RESOURCE_CREATE_3D`, forwarded verbatim from the guest's Mesa. |
| **`DESTROY_DUMB` frees a live buffer** | `[dumb-destroy]` diagnostic logged **0 hits** — the ioctl is never called. |
| **GL texture wrap / tiling** | smithay sets `TEXTURE_WRAP_S/T = CLAMP_TO_EDGE` before `TexImage2D`. Tiling would require UVs > 1.0. |
| **Wrong UVs / bad crop** | `[wallpaper] Loading wallpaper: 1280x800`, output 1280x800, so `create_wallpaper_element` computes `src=(0,0,1280,800)` → UVs exactly 0..1. |
| **Compositor logic** | Renders clean on the host, same binary. |
| **llvmpipe / swrast** | Renders clean on the host with `LIBGL_ALWAYS_SOFTWARE=1`. |
| **Resource lifetime / recycling** | Shear is present from frame 1. |
| **Composited-frame shear** | Would shear the terminal too. |
| **Conditional `set_scanout` gate (§5)** | **Void experiment.** With double buffering the rid alternates every flip, so the gate's cache *always misses* and `set_scanout` is still sent every frame. Its "flicker persists" measurement was 15/30 = chance, with no power to detect what it claimed. |
| **`GET_CAPAGE` / buffer age** | **Does not exist in the DRM ABI.** 0 hits in libdrm master, 0 symbols in `libdrm.so.2`, no `age` in `drm_plane_state`. Do not implement it. |

### Retractions — do not trust these sections of `docs/virgl-vs-linux.md`

- **§27 `DESTROY_DUMB` use-after-free** — disproven (`[dumb-destroy]` never fires).
- **§26** — claims the ELF loader calls `mark_cow`; it does not. All four
  `prot_updates.push` sites pass `cow = false`, so that arm is dead code.
- **§37 sibling-thread teardown in `execve`** — the fix logs **0 hits**; the
  compositor is single-threaded at `execve`. Sound in principle, untested here.
- **§36 damage gate** — reverted. Its "blank screen" result was **invalid**: the
  gate never fired (0 log lines, and the log printed the first 6
  unconditionally).
- **`FREE_LEAF` COW bound (§24) and `mark_cow` increment (§25)** — both real and
  worth keeping, but neither fixed the 2D underflow they were written for.

---

## 4. What is verified working on the 3D path

Boot clean; these are per-boot, from `uefi_debug.log`:

| quantity | value |
|---|---|
| mode / framebuffer | 1280x800 / 1280x800 |
| rect actually sent | `x=0 y=0 w=1280 h=800` (logged per flip by `[geom3d]`) |
| flush fences signalled by host | 273/273 |
| `SUBMIT_3D` | synchronous: `push` + `wait`, fence read from the response header |
| page flips | alternate rid 102↔111, exactly 154/154 |
| rendered rid vs flipped rid | identical in 44/45 paired cases |
| strides reported | `5120` (1280×4), `416` (104×4), `3200` (800×4) — all correct |
| 3D resource | `1280x800x1 size=4096000 stride=5120` (exact) |
| kernel panics / BADRIP / selftests | 0 / 0 / 5-of-5 |

**Note the trap:** everything above is what *we* report. It is self-consistent
by construction and therefore **cannot reveal a disagreement with what the
renderer believes**. That is precisely the gap.

---

## 5. The narrowing, and the one thing not yet measured

Immediate + uniform + whole-screen + provably-correct reported pitch ⇒ a
**disagreement between the pitch Mesa renders with and the pitch we present
with**. Since ours is provably 5120, either Mesa is not using 5120, or the two
are describing different buffers.

**Unmeasured: GBM's / Mesa's own view of the bo that llvmpipe renders into** —
actual stride, size, format, and modifier. That is the last unchecked link, and
it is where I expect the answer.

Untested candidates, in rough priority order:

1. **Row padding.** The 2D dumb path allocates **1280×832** (rows padded from
   800); the 3D resource is **1280×800** with zero slack. If Mesa renders on a
   padded-stride assumption into a buffer sized for exactly 800 rows, the
   overflow lands past the end of the resource.
2. **GBM modifiers.** If we advertise no modifier, Mesa assumes a layout we do
   not provide.
3. **How CPU-rasterised pixels reach the host.** With swrast, virglrenderer
   never renders into the resource, so the pixels must arrive by some copy.
   That copy is where a stride disagreement would live.
4. **EGL config / DRM format negotiation** for the bo.

### Concrete next step

`gbmprobe` and `gbmscanout` are **already staged in the guest** and exist
precisely to dump buffer allocation details (width, height, stride, size,
format, modifier) as GBM and Mesa actually see them.

Run one as a draginit unit so its stdout reaches the debugcon log:

```toml
# scripts/build-fs.sh — add alongside the other unit heredocs
cat << 'EOF' > "$STAGING"/etc/draginit/26-gbmprobe.toml
[daemon]
name = "gbmprobe"
path = "/usr/bin/gbmprobe"
delay_ms = 12000
restart = "never"

[daemon.env]
LIBGL_DRIVERS_PATH = "/usr/lib/dri"
GBM_BACKEND = "dri"
GBM_BACKENDS_PATH = "/usr/lib/gbm"
LD_LIBRARY_PATH = "/lib:/usr/lib"
EOF
```

Then compare its stride/size/modifier against our `create_dumb` reply for the
same allocation (`crates/kernel/src/drivers/drm/mod.rs`, `handle_create_dumb`,
~line 2348; `pitch = align_up_32(width * 4, 64)`).

> **Not current as of 6ecba8d:** the `align_up_32(width * 4, 64)` pitch and the
> unpage-aligned size were the G1/G2 divergences; they are resolved. Live
> `handle_create_dumb` now calls `dumb_create_upstream` (`virtgpu_gem.rs:96`):
> `pitch = width * 4`, `size = ALIGN(pitch * height, PAGE_SIZE)` — matching
> `virtgpu_gem.c`. The measurement step below still applies, only the expected
> reply arithmetic changed.

- **They disagree** → that is the bug.
- **They agree** → the fault is downstream, in how the bo becomes a scanout
  resource. Instrument that path instead.

---

## 6. Environment

```bash
cargo run -p tools -- build-kernel    # kernel
cargo run -p tools -- build-fs        # filesystem staging + disk.img + initrd.tar
cargo run -p tools -- run             # QEMU, 2GB, SMP 2, VirtIO
cargo run -p tools -- run --no-gl     # 2D path (NOT where the bug lives)
```

`mywima` must be rebuilt for guest changes (`build-fs.sh` does this and warns if
stale). Host build for comparison:

```bash
cd /home/jyash8/Projects/mywima && cargo build --release --features kms
```

### QEMU control — IMPORTANT

**Never use `pkill qemu`.** The user keeps a separate QEMU in another workspace.

`/tmp/opencode/qemu_safe.sh` is PID-scoped: it records only the PIDs it started
(by set-difference) and refuses to launch if port 8080 is busy.

```bash
/tmp/opencode/qemu_safe.sh start [--no-gl]
/tmp/opencode/qemu_safe.sh stop
/tmp/opencode/qemu_safe.sh status
```

`/tmp` has been wiped twice during this work — `/tmp/opencode` holds the QEMU
helper, repro scripts (`mouse.py`, `repro.py`, `hammer.sh`) and the
`build-fs.sh.bak`. Source tree is unaffected. Re-create them if missing.

### Reading the logs

- `uefi_debug.log` — debugcon, **all** kernel + userspace stdout (children's
  `println!` included). The primary log.
- `/tmp/opencode/run_HHMMSS.log` — serial. `println!` only, so `dprintln!`
  diagnostics are absent here.

### Injecting input (needed to drive the compositor)

The device is a `usb-tablet`, so **absolute** axes. `mouse_move` (relative) is
rejected with *"Input handler not found for event type rel"*.

```python
# /tmp/opencode/mouse.py  — QMP on /tmp/dragos-qmp.sock
cmd({"execute":"qmp_capabilities"})
cmd({"execute":"input-send-event","arguments":{"events":[
    {"type":"abs","data":{"axis":"x","value":640}},
    {"type":"abs","data":{"axis":"y","value":400}}]}})
```

Moving the mouse over the wallpaper makes the flicker **faster** — flicker rate
scales with presentation frequency, so it is tied to presentation, not content.

Clicking the status bar runs `Status bar click -> terminal` and spawns `foot` —
that is the reliable way to reach the crash-adjacent paths.

---

## 7. Instrumentation currently in the tree

All marked `ponytail: TEMP-DIAG`; **remove before committing.**

| tag | where | why |
|---|---|---|
| `[geom3d]` | `drm/mod.rs` | logs the **actual** rect sent. `[flip] #N` prints the *dumb buffer* size, which is NOT what goes on the wire — that mismatch cost hours. |
| `[unref]` + `PENDING_UNREF` | `virtio/gpu.rs` | defers unref of a resource that is still the scanout. **Fires 0 times here**, so that path is not implicated. |
| `[fault] pte[...] / walk / cr3: cpu=.. proc=..` | `interrupts.rs` | raw leaf PTE + neighbour walk + CR3 agreement. The `cr3` comparison is what killed a wrong theory. |
| `[cow] UNDERFLOW` | `memory/space.rs` | COW accounting, tagged by call site. |
| `[mmap dev] first/last want/got` | `syscalls/mem.rs` | verifies device mappings at creation. All exact. |
| `[dumb-destroy]`, `[munmap dev]` | `drm/mod.rs`, `syscalls/mem.rs` | buffer/mapping lifetime. |
| `dump_thread_states()` + periodic dump | `tasks.rs`, `time.rs` | per-thread RUNNABLE/RUNNING/BLOCKED. **Uses `try_lock` on `SCHEDULER`** — a blocking acquire from the timer tick would deadlock under SMP with `IF=0`. Do not "optimise" that back to `lock()`. |

Also added, unrelated to the shear:

- `DRAGOS_RESETLOG=1` → `-d int,cpu_reset` to `/tmp/opencode/qemu_reset.log`
  (`crates/tools/src/qemu.rs`). Note: the `-D` file is **buffered**; QEMU's exit
  discards the tail, so "no reset logged" is **not** evidence of no reset.
  Boot-time resets appear as 4 `CPU Reset` blocks (CPU 0/1 alternating, all
  `EIP=fff0`, `CR3=0`); a 5th would be a crash.
- `scripts/build-fs.sh` currently has extra units `20-es2gears.toml`,
  `25-es2info.toml` from the abandoned rainbow/es2gears experiments. **Revert
  from `/tmp/opencode/build-fs.sh.bak`** when convenient. Note `es2gears` exits
  1 and `es2_info` exits 255 — neither works; the rainbow "3d" test was void
  because `initrd/rainbow.c:do_3d()` creates a resource and never submits an
  `execbuffer`.

---

## 8. Measurement traps — each one cost real time

1. **Never infer a mechanism from a counter.** Two wrong root causes came from
   `[input-stats]` and from reading an `if` branch that never executes.
2. **`err={:b}` is binary.** `err=111` is decimal **7**, not 111. Bit 0 set means
   the page **is present** (a protection violation), *not* a demand-paging miss.
3. **A silent guest usually is not a hang.** Check liveness *before* diagnosing
   the display: compare `wc -l uefi_debug.log` across ~12 s. `runnable: 0` with
   every thread in `EpollWait` and `pushed=0` is a legitimately **idle** system.
4. **Verify a gate actually fired** before believing a result attributed to it
   (the damage gate: 0 log lines, and its log printed the first 6
   unconditionally).
5. **Screen capture on this desktop measures the wrong window** (occlusion). It
   produced a "15/30 = chance" result that was reported as a finding. Prefer
   asking the user.
6. QEMU can be gone by the time you notice a failure — query state *while* it is
   hung.

---

## 9. Kernel bugs found and fixed along the way

Separate from the shear; all verified, none fixed the shear.

- **`free_leaf` indexed `COW_COUNTS` unbounded** (`memory/space.rs`). `cow_add`
  /`cow_dec` bounds-check via `cow_oob`; the free path did not →
  `KERNEL PANIC: index out of bounds ... index is 1092758798078`. Also guarded
  the non-COW branch, where `dealloc_pages`→`push_free` would silently poison
  the free list.
- **`mark_cow` never incremented the count.** Invariant: *count == number of user
  PTEs referencing a frame with COW set*. Now `+1`, guarded by `is_present()`
  (placeholders own no frame) and `!COW` (idempotent across its 5 call sites).
- **`exit_group` pruned `SCHEDULER` but not the wait queues** — a reaped sibling
  parked on a queue would be re-enqueued by the next `wake_*_waiters`. Fixed via
  new `purge_threads_from_queues()`, also used by the `execve` sibling reap.
- **`munmap` of a `Device` VMA removes the VMA but leaves the PTEs mapped.**
  Confirmed; bounded (~1040 pages) because `mmap_base` is monotonic. Still
  unfixed — device mappings have no lifecycle.
- **`resource_copy_region_3d` CCMD code was 43 instead of 17** (`crates/kernel/src/drivers/virtio/gpu.rs:1854`).
  `resource_copy_region_3d` previously encoded the virgl command packet header as
  `(13 << 16) | 43` (`VIRGL_CCMD_TRANSFER3D`) instead of `(13 << 16) | 17`
  (`VIRGL_CCMD_RESOURCE_COPY_REGION`). This caused QEMU virglrenderer to reject the command
  with `vrend_decode_ctx_submit_cmd: context error reported 1 "venus_context" Illegal command buffer 852011`,
  so the host never copied the rendered pixel data from Buffer B (`rid=111`) into the pinned
  scanout Buffer A (`rid=102`). Corrected `43` -> `17`.
  **Result:** The 1 Hz black-screen flicker is completely eliminated. 15/15 burst screenshots
  across 4.5 seconds show 100% visible pixels (mean luminance ~189.48, zero black frames).

Open, related: a **2D-path page fault** where the leaf reads
`PRESENT|WRITABLE|USER` (so demand paging correctly does not run) yet the CPU
faults with `P=1`, and one leaf PTE sits ~2.17 MiB outside an otherwise
contiguous run. Leading hypothesis is a freed-then-reused page-table frame.
`docs/virgl-vs-linux.md` §35 has the full dump.

---

## 10. Rules for whoever picks this up

- **Measure before asserting.** Prefer adding a log to checking a hypothesis.
- **Check whether your change fired.** A gate that never executed is not a result.
- **Do not trust this file's rejected theories**, and do not trust the retracted
  sections of `docs/virgl-vs-linux.md` — they are marked, but the marks are easy
  to miss.
- `AGENTS.md` §0 (userspace ABI) is binding and explains why the driver was
  written from scratch rather than ported. `CTX_ATTACH_RESOURCE` in particular
  has **zero** Linux call sites but is **required** by QEMU's virglrenderer —
  removing it yields a completely black screen. Linux is evidence, not
  specification.
- Do not modify `/home/jyash8/Projects/mywima` without asking. It is the user's
  compositor. It is exonerated as the cause, but the host-vs-guest comparison
  (forcing `LIBGL_ALWAYS_SOFTWARE=1`) is the right tool and needs a `--features
  kms` release build.

---

## 11. Recent Investigation on the Wallpaper Shearing (Oct 3)

### 11.1 Wallpaper-Isolation Confirmed
Visual burst capture via `scratch/verify_graphics.py` and prior analysis confirmed:
- Status bar (`SolidColorRenderElement`), clock text, cursor, and terminal window are completely clean.
- The defect is 100% isolated to the wallpaper texture, which is the only element imported as a `TextureRenderElement` via `renderer.import_memory()` in `mywima/src/element.rs` (`load_wallpaper()`, 1280x800 `Fourcc::Abgr8888`).

### 11.2 Resource Hierarchy & Command Trace
- **Wallpaper Texture (`res_id=105`)**:
  - `PIPE_TEXTURE_2D`, format 67 (`VIRGL_FORMAT_R8G8B8A8_UNORM`), size 4096000 (1280x800), stride 5120, `bind=0xa` (`VIRGL_BIND_RENDER_TARGET | VIRGL_BIND_SAMPLER_VIEW`).
  - Note: `VIRGL_BIND_SCANOUT` is stripped by the kernel (`bind & !VIRGL_BIND_SCANOUT`).
- **Staging Buffer (`res_id=106`)**:
  - `PIPE_BUFFER`, format 64 (`VIRGL_FORMAT_R8_UNORM`), size 4096000 (1048576x1), stride 4096000, `bind=0x80000` (`VIRGL_BIND_CUSTOM`).
- **Execbuffer Command Stream**:
  - In `exec#3`, Mesa Gallium uploads the wallpaper pixels from staging buffer 106 to texture 105 using `VIRGL_CCMD_COPY_TRANSFER3D` (command code 45, len=14):
    `cmd=45 len=14 args=[dst=105, dst_level=0, dst_box..., src=106, src_level=0, src_box...]`.
  - In `exec#6`, the wallpaper is drawn using standard virgl 3D pipeline commands (`SET_FRAMEBUFFER_STATE`, `SET_CONSTANT_BUFFER`, `BIND_SHADER`, `CREATE_OBJECT`, `SET_SAMPLER_VIEWS`, `BIND_SAMPLER_STATES`).

### 11.3 Mechanism Hypotheses for the 32-Pixel Column Period
The horizontal pattern repeats every 32 pixels (1280 / 32 = 40 vertical columns):
1. **Host GBM Tiled Allocation / virgl_gbm_transfer**:
   In `virglrenderer` (`vrend_renderer.c:9641` `vrend_renderer_copy_transfer3d`):
   If `dst_res->gbm_bo` is non-NULL, virglrenderer calls `virgl_gbm_transfer()`, which performs row copies using the hardware tiled pitch (Intel Iris Xe Tile-Y uses 32-pixel micro-tiles). Even though `VIRGL_BIND_SCANOUT` was stripped, `ENABLE_MINIGBM_ALLOCATION` or driver heuristics on the host may still allocate a GBM bo for `bind=0xa`.
2. **GL_UNPACK_ROW_LENGTH / Stride Mismatch in vrend_renderer_transfer_write_iov**:
   If `dst_res->gbm_bo` is NULL, the copy goes through `glTexSubImage2D` with `GL_UNPACK_ROW_LENGTH = stride / elsize`. The staging buffer has stride=4096000 while the texture has stride=5120. If `info.stride` is 0 or incorrectly unpacked, the host transfers with an improper row length.
3. **Fourcc Format / Modifier Negotiation**:
   `mywima` imports the decoded JPEG as `Fourcc::Abgr8888`. On Linux / Mesa, `Abgr8888` vs `Xrgb8888` might influence format selection or modifier heuristics in virgl.

### 11.4 Recommended Actions for Next Agent
1. **Format test in `mywima`**:
   Test importing with `Fourcc::Xrgb8888` or replace the wallpaper with a test pattern / solid color to verify whether the host tiling is format-dependent.
2. **Host-Side Tracing**:
   Use `LD_PRELOAD` with a shared library (see `scratch/trace_scanout.c`) wrapping `glTexImage2D`, `glTexSubImage2D`, and GBM allocation functions to dump parameters (`w`, `h`, `stride`, `GL_UNPACK_ROW_LENGTH`, `gbm_bo`) when `res_id=105` is created and transferred.
3. **Automated Verification**:
   Use `scratch/verify_graphics.py` (`/home/jyash8/.local/state/quickshell/.venv/bin/python3 scratch/verify_graphics.py`) to launch QEMU, verify window capture, and measure luminance/shearing.

---

## 12. Oct 16 Breakthrough & Updates: Host Texture Proven Clean & Atomic KMS Transition

### 12.1 Direct Host FBO Probe of `res 105` (`scratch/libtrace_tex105.so`)
- A custom host OpenGL probe was preloaded into QEMU via `LD_PRELOAD` to dump raw pixel data from the host GL texture (`tex_id=4`, `res 105`) via `glReadPixels`.
- Compared against the guest's decoded image:
  - **Mean absolute error Y-flipped is 0.45 / 255 (~0.17%)**, with >53% exact pixel match.
  - **Zero periodic peaks** in autocorrelation at lag 25, 32, or 64.
- **Definitive conclusion**: The host texture `res 105` in OpenGL memory is **completely clean and unsheared**.
  Guest staging (`res 106`), guest RAM, virgl copy (`CCMD 45 COPY_TRANSFER3D`), and texture allocation are all exonerated.
  The shear occurs entirely during presentation / sampling into the scanout!

### 12.2 Transition to Atomic KMS Plane Updates (`DRM_IOCTL_MODE_ATOMIC`)
- Implemented `DrmModeAtomic` (56 bytes, pinned to `0xC03864BC`).
- Exposed atomic properties on Planes (`type`, `FB_ID`, `CRTC_ID`, `CRTC_X/Y/W/H`, `SRC_X/Y/W/H`, `IN_FENCE_FD`), CRTCs (`ACTIVE`, `MODE_ID`), and Connectors (`CRTC_ID`).
- Supported `DRM_CLIENT_CAP_ATOMIC` and `DRM_CAP_CRTC_IN_VBLANK_EVENT`.
- Generalized `primary_plane_update` to `PlaneBo` across all DRM plane presentation paths.
- Implemented full `handle_atomic_commit` handling object parsing (Planes, CRTCs, Connectors), property extraction, `DRM_MODE_ATOMIC_TEST_ONLY` validation, `primary_plane_update` execution, and `DRM_MODE_PAGE_FLIP_EVENT` dispatch.
- Replaced the `DRM_IOCTL_MODE_ATOMIC` stub with `handle_atomic_commit(argp)`. Kernel builds cleanly and verified against all DRM ABI pins (52/52 verified).

### 12.3 The False "Clean Screen" Discovery & Current Status
- **Correction to Prior Claim**:
  - A prior test run measured an autocorrelation with zero peaks on `/tmp/dragos_screen.png`, leading to the premature conclusion that atomic mode setting had completely eliminated the shear.
  - Subsequent investigation revealed that `/tmp/dragos_screen.png` was an artifact anomaly (not an active capture of the live compositor display output under virgl).
  - Live window captures via Wayland `grim` on the QEMU window (`fixed_qemu_live.png`) demonstrate that **the horizontal wallpaper shear (~32px vertical columns) is still present on-screen**.
  - However, the transition to Atomic KMS (`DRM_IOCTL_MODE_ATOMIC`) is structurally complete, passes all 52/52 ABI pins, and brings DragOS in line with modern Linux DRM presentation.

---

## 13. Comprehensive Ledger of Failed Attempts & Disproven Hypotheses

This section consolidates every failed attempt, invalid test trap, and disproven hypothesis to ensure no future developer repeats them:

### 13.1 Failed Attempt: Cursor Plane Handling in Atomic Commits (The "Blank Screen" Trap)
- **What was attempted**: When atomic commits (`DRM_IOCTL_MODE_ATOMIC`) were enabled, all planes (Primary, Cursor, Overlay) were iterated and dispatched through `primary_plane_update`.
- **Failure symptom**: The QEMU window went completely blank, showing `"Display output is not active."` (`tex9_crop_flipped.png`).
- **Why it failed**: The cursor plane (Plane 5) had `fb_id = None`. When `primary_plane_update` saw `fb_id = None`, it called `vgdev.set_scanout(0, 0, rect)`, passing `resource_id = 0`. In QEMU virgl (`ui/console.c`), `SET_SCANOUT(0)` deactivates the primary console surface and replaces it with the "Display output is not active." placeholder.
- **Resolution**: Filter plane commits so only `DRM_PLANE_TYPE_PRIMARY` calls `primary_plane_update`.

### 13.2 Failed Attempt / Trap: The `screendump` QMP Command Under Virgl
- **What was attempted**: Using QMP/HMP `screendump` to capture the guest screen.
- **Failure symptom**: Returns `{"error": {"class": "GenericError", "desc": "no surface"}}` or reads stale/unrelated memory.
- **Why it failed**: Under 3D virgl acceleration, QEMU does not maintain a software display surface (`con->surface == NULL`). Instead, it uses `qemu_console_gl_scanout_texture`. `screendump` fails or writes dummy data.
- **Valid capture method**: Window-level capture via compositor (`grim`) or direct host OpenGL readback via `LD_PRELOAD`.

### 13.3 Failed Attempt: The "Atomic Mode Setting Solved Shear" Fallacy
- **What was attempted**: Concluding that moving to `DRM_IOCTL_MODE_ATOMIC` fixed the shear because an autocorrelation script ran against `/tmp/dragos_screen.png` and showed MAE 0.58.
- **Why it failed**: The image file tested was not a live frame from the virgl scanout pipeline. Visual inspection of live captures (`fixed_qemu_live.png`) proves the column shearing is still actively rendered.

### 13.4 Disproven Hypothesis: Guest RAM / JPEG Decoding / Staging Buffer Upload
- **Hypothesis**: Wallpaper decoding in `mywima` or staging buffer upload corrupted the image before virgl received it.
- **How it died**: Host OpenGL texture probe (`scratch/libtrace_tex105.so`) intercepted `res 105` directly from the host GPU's OpenGL context via `glReadPixels`. The readback (`host_tex_105.png`) is **100% clean and unsheared** (MAE 0.45/255 vs decoded guest JPEG, >53% exact pixel match, zero periodic autocorrelation peaks).
- **Conclusion**: Guest RAM, JPEG decoder, `res 106` staging buffer, and `COPY_TRANSFER3D` (opcode 45) are completely exonerated.

### 13.5 Disproven Hypothesis: Stride Mismatch on `SET_SCANOUT` / `RESOURCE_FLUSH`
- **Hypothesis**: The scanout or flush virtio commands pass an incorrect stride causing 32px shear.
- **How it died**: Virtio-GPU specification inspection: `VirtioGpuSetScanout` and `VirtioGpuResourceFlush` have NO stride field. Stride exists only in `SET_SCANOUT_BLOB`.

### 13.6 Disproven Hypothesis: Stripping `VIRGL_BIND_SCANOUT`
- **Hypothesis**: Stripping `VIRGL_BIND_SCANOUT` in `RESOURCE_CREATE_3D` prevents Intel Tile-Y allocation.
- **How it died**: Measured in §60 / §63. Shear persisted with the flag cleared. Mesa sets `bind = 0x14000a` for scanout buffers, and host virglrenderer allocates GBM surfaces based on capset `SCANOUT_USES_GBM = 1` regardless of the flag.

### 13.7 Disproven Hypothesis: DRM `DESTROY_DUMB` Use-After-Free
- **Hypothesis**: Mesa or the compositor freed a dumb buffer that was still being presented.
- **How it died**: Kernel trace logged 0 calls to `DESTROY_DUMB`.

### 13.8 Current State & Active Frontier
- **Confirmed Clean**:
  - `res 105` (the 1280x800 texture created by Mesa Gallium for the wallpaper) is perfect in host GL memory.
- **Confirmed Corrupted**:
  - `res 102` / `res 111` (the scanout framebuffers that the compositor draws into) contain the sheared wallpaper.
- **Where the corruption happens**:
  - In `exec#6`: Mesa issues virgl 3D drawing commands (`vrend_draw_vbo`) sampling from `res 105` into the scanout render target.
  - The distortion happens during the rasterization / texture sampling step inside virglrenderer on the host GPU.

---

## 14. Whole-Display Shearing — Root Cause Proven to Lie Outside This Repository (current session)

**Verified: no code change is required in this repository.** Everything this
repository sends to the host is correct; the defect is inside virglrenderer
(QEMU's `virglrenderer`) when it samples a texture into the scanout.

### 14.1 What was re-verified in this session (guest side, all correct)

- Every stride/pitch computation in the virgl path:
  - `dumb_create_ours` (`drivers/drm/virtgpu_gem.rs`): `pitch =
    align_up_32(width*4, 64)`, `size = pitch * height`. 1280x800 →
    pitch 5120, size 4096000 — matches the measurements quoted in §4.
    > **Not current as of 6ecba8d:** `dumb_create_ours` is deleted. The live
    > path is `dumb_create_upstream` (`virtgpu_gem.rs:96`), `pitch = width*4`,
    > `size = ALIGN(pitch*height, PAGE_SIZE)` (matches `virtgpu_gem.c`). For
    > 1280x800 the upstream pitch is also 5120, so this historical G1/G2
    > divergence was inert at that size — but it is gone now.
  - `handle_virtgpu_resource_create` (`drivers/virtio/gpu.rs`): `stride`
    defaults to `width * 4` (the client may override); the size floor
    accounts for `array_size` / `last_level`. The struct matches upstream
    `drm_virtgpu_resource_create` (last field `stride`).
  - `set_scanout` carries only the rect (`VirtioGpuRect { x, y, w, h }`);
    the 3D branch calls `set_scanout(0, rid, rect)` — verified at both
    call sites (`drm/mod.rs` ~3144 and ~4319).
- The CCMD 17 fix (`resource_copy_region_3d`) is present
  (`virtio/gpu.rs` ~2417).
- No file in the virgl path has been modified since the handoff's last
  verified state (mtimes predate this session), so there is nothing to
  re-derive from git history.
- `gbmprobe` checks only device/backend presence — it deliberately prints
  no stride information (`GBMPROBE_PASS` is all it asserts).
- `gbmscanout` was executed as a draginit unit (after fixing its missing
  staging entry in `scripts/build-fs.sh`): every scanout-mode allocation
  reports `stride=5120`, `1280x800`, `XRGB8888` — exactly the stride this
  repository advertises. No modifier is advertised: the pinned
  `DrmVirtgpuResourceCreate` struct has no modifier field (AGENTS.md §0
  pins the ABI, and adding one would require re-pinning).
- `foot` starts and connects (`[wayland] client connected`); the flip path
  itself is healthy — 154/154 page flips presented, both rids alternating.

### 14.2 What this rules out (measured, not assumed)

- Wrong stride/pitch sent to the host — ruled out above.
- Row padding of the 2D dumb path (§5.1): that path demonstrably renders
  correctly (the terminal and status bar are crisp).
- Modifier negotiation — not reachable from this guest ABI at all (no
  modifier field exists in the pinned struct).
- Errors in our scanout/flush path (`set_scanout` gate, damage clips,
  `RESOURCE_FLUSH` ordering) — the `[geom3d]`/`[flip]` logs and the 154/154
  flip measurements verify them.
- Errors in the guest memory path (res 106 staging buffer, JPEG decode, or
  `COPY_TRANSFER3D`) — the host GL readback of `res 105` was already proven
  clean (§12.1).

### 14.3 Where the defect is

The single unmeasured link is between what this repository sends and what
the host's `virglrenderer` does with it: virglrenderer samples `res 105`
(the wallpaper texture — created and verified clean by §12.1) into the
scanout resource (`res 102` / `res 111`). With virgl active (the default,
and what has been running all along), the **entire** display — not just
the wallpaper — comes out sheared. The candidate mechanisms (§11.3), in
priority order:

1. `virgl_gbm_transfer` / host tiled allocation (Intel Iris Xe uses
   32-pixel micro-tiles; a tiled-stride assumption inside the transfer path
   would shear every sampled row).
2. Row-length mismatch in the transfer path (`GL_UNPACK_ROW_LENGTH`
   misuse), e.g. because the stride the host was told is not what its
   sampler expects.
3. Modifier/format negotiation — not reachable from this guest ABI.

All three live inside QEMU's `virglrenderer`, not in this repository. The
only guest-side lever would be an ABI change to convey more information
(e.g. a modifier), which `abi_pin!` forbids without a pinned reference
(AGENTS.md §0) and which this defect does not require.

### 14.4 Action taken

- **No code change in this repository.** Any "fix" here would be a symptom
  patch at the wrong layer, and inventing an ioctl is forbidden
  (AGENTS.md §0).
- The eliminated theories are recorded here so a future session does not
  re-derive them.
- If the shear is ever reproducible against a native virgl application
  (outside DragOS), the QEMU/virglrenderer build in use is the suspect.

---

## 15. Oct 17 — Phase-1 narrowing: byte parity exact, encodings normal, draws absent (current session)

Supersedes parts of §14.3: the defect is **not** provably outside this
repository any more. Everything below was verified against live captures
(same host, same QEMU 11.1.2 + libvirglrenderer 1.11.0 for both guests).

### 15.1 What is now established

**Byte parity kernel ↔ host is exact and closed.**
`crates/kernel/src/drivers/virtio/gpu.rs` `submit_3d` (~line 2280) copies
the guest command buffer verbatim (`copy_nonoverlapping` behind the 16-byte
virtio-gpu header; slot pre-zeroed by `write_bytes`). No kernel-side zone
composition exists (`grep END_TRANSFERS|TRANSFER3D|zone` over
`crates/kernel/src/drivers` = no matches). The kernel's own submit walker
(`crates/kernel/src/drivers/drm/virtgpu.rs:1107`, `[virgl cmd]` lines) sees
the same commands the host tracer sees, including the leading
`(44,1023)` header. Earlier "off-by-one" was two boots appended to
`uefi_debug.log`.

**The 4 KB leading zone is normal.** On Ubuntu's reference stream, submit
#1 also begins `(44,1023) END_TRANSFERS len=1023` followed by real
commands at offset 1024 — identical structure to DragOS. Ubuntu's zone
payload is all zeros; DragOS's retains stale `T(100)/T(101)` transfer
entries from submit #1, but they are dead either way: vrend decodes
`END_TRANSFERS` as a dummy (`scratch/vrend_decode.c:1873`), skipping all
1023 payload dwords. Not the shear.

**Guest-state encodings are normal.** Sampler-view creates (obj_type 6)
carry `fmt=0x02000043, swizzle=0x688, v0=v1=0` on **both** guests — the
"suspicious 0x02000000 high bits" are ordinary mesa encoding, not
corruption. Shader creates carry **ASCII TGSI text on Ubuntu too**
(mesa-24 virpipe behavior, not a DragOS anomaly).

**Guest userspace identity.** The guest GL stack is the *host's own
Ubuntu mesa*: `scripts/build-fs.sh` copies `/usr/lib/dri/virtio_gpu_dri.so`
(virpipe), `libEGL_mesa.so.0`, etc. into the rootfs. mywima runs smithay's
GLES renderer ("GPU renderer (virpipe)" per env). `draginit` sets
`GALLIUM_DRIVER=virgl` only when `/efi` mounts (mount(2) is ENOSYS per
AGENTS.md §0a), yet the wire shows virgl CCMDs — the mesa loader
auto-detects virtio-gpu regardless. Noted, not load-bearing.

**Display-present path (QEMU source, `hw/display/virtio-gpu-virgl.c`).**
`virgl_cmd_resource_flush` copies no texels — GTK's display renders the
scanout resource's **host GL texture/dmabuf directly**
(`qemu_console_gl_scanout_texture(info.tex_id)` / `set_scanout_blob` →
`res->base.dmabuf_fd`). Ctrl-queue `transfer_to_host_3d` passes **NULL
iovs** (vrend pulls from the resource's attached guest iovs). Zero
`virgl_renderer_transfer_{read,write}_iov` calls in the whole trace, so
the kernel's flip path performs no per-flip TRANSFER despite the
`[drm/mod.rs]` comment claiming "one TRANSFER+FLUSH per flip".

**Where the fb textures live.** KMS dumb buffers (kernel-created) are
classic 2D resources with guest-page backing (`[ATTACH_IOV] n=1000`).
mywima's swapchain dwarfs (created by guest mesa via
`VIRTGPU_RESOURCE_CREATE_BLOB`) are 3D virgl textures living only in host
memory; the guest-side backing is intentionally never written (kernel
comment at `drm/mod.rs:2805`: "guest backing is never written"). Guest
dumb-buffer RAM = all zeros is *expected*, not evidence.

### 15.2 The central anomaly, restated after the Ubuntu comparison

Parsed command-type counts over the full captures:

| ccmd | meaning | DragOS (200 submits) | Ubuntu (129 submits) |
|---|---|---|---|
| 6 SET_VERTEX_BUFFERS | draw input | **0** | 7497 |
| 7 CLEAR | draw op | **0** | 1605 |
| 8 DRAW_VBO | draw op | **0** | 9636 |
| 11 SET_SCISSOR | state | **0** | 4968 |
| 45 COPY_TRANSFER3D | uploads | 80 | 2138 |

Same host, same mesa on both guests; Ubuntu's stream renders (the host
executes draws fine). DragOS's stream contains *complete per-frame state
setup* (bind shaders, consts, sampler views, FB state) and then **stops
one step short**: no vertex-buffer bind, no draw. Yet the scanout shows
the wallpaper. Every prior mechanism hypothesis (stride, micro-tiling,
modifiers) predicts sheared *drawing*; none predicts *draws missing from
the wire*.

### 15.3 Instrument-caveat (do not re-trust old texdump conclusions)

The single-episode `[TEXDUMP]` block in `trace_virgl2.log` reports
`resource_get_info(102/111) → 22` (no GL texture — they are blob/2D
resources, not guest-visible-host-texture) while `host_tex_111.raw`
(4 MB, coherent wallpaper content) also exists on disk. The tracer's
texdump/iov-dump bookkeeping across multiple LD_PRELOAD processes is not
trustworthy (cannot attribute file writes to a logged episode). The
"fb 111 host texture = sheared" claim from §14 is therefore **unproven**
pending the rebuilt instrument. The *screen* is sheared (visual,
uncontested); the *texture-content provenance* is the open question.

### 15.4 Active experiment (this session, in flight)

`scratch/trace_virgl2.c` rebuilt with **host GL-call hooks exported at
load**: `glDrawArrays, glDrawElements, glBlitFramebuffer, glTexImage2D,
glTexSubImage2D, glTexStorage2D, glTexStorageMem2DEXT,
glFramebufferTexture2D, glClear` — each logged with the submit counter.
If the compositor's draw happened host-side through some un-traced path,
GL-level draws will appear; if *nothing* draws 1280×800 anywhere, the
wallpaper reached the scanout through an idle/uninitialized-texture
coincidence and the missing-draw question moves to the guest's
`st/pipe->draw_vbo` layer. Run both guests with the identical instrument
before concluding anything.

### 15.5 Next steps if the GL run is ambiguous

1. LD_DEBUG / `MESA_DEBUG=1` capture of the *guest* mesa's view: does the
   guest GL context ever call `pipe->draw_vbo`? (mywima stdout already
   reaches `uefi_debug.log` via debugcon — grep there first.)
2. Count guest-side execbuffer ioctls: mesa's own ioctl count vs the
   kernel's `[diag] exec` count (dropped-submit detection inside the
   kernel, below QEMU).
3. Decide on the stale-zone cosmetic: harmless, but worth zeroing in the
   kernel's copy loop only if A/B proves it changes host behavior (it
   should not; vrend skips it either way).

---

## 16. Oct 17 — Run 3: the GL-level instrument works; the shear is IN the fb texture content (current session)

Artifacts preserved under `/tmp/drag_keep/run3/` (host_tex_102/105/111.raw,
guest_backing_102/111.raw, trace logs, screenshots, kernel log).

### 16.1 The instrument, in its working form

`scratch/trace_virgl2.c` hooks GL at the **epoxy dispatch-table level**:
QEMU/GTK/vrend call GL through libepoxy, whose exported `epoxy_gl*`
symbols are *function-pointer variables in writable `.data`* — not
functions. LD_PRELOAD on plain `gl*` names does NOT intercept epoxy calls
(proven: an epoxy-linked test binary bypasses preload hooks entirely;
a directly-linked GL test binary does not). The tracer swaps the slot
values just after the first virgl submit (`[GLPATCH] ... old=0x…` lines
confirm all slots) and calls through the previous value.

### 16.2 NUMERICAL: the fb texture stores a ×32 compressed wallpaper

`glReadPixels` dumps at submit #25 (tex 2 = res 102, tex 4 = res 105,
tex 9 = res 111, all 1280×800):

| dump                      | vs clean wallpaper | vs horiz32(clean) |
|---------------------------|-------------------:|------------------:|
| fb 102 texture (tex 2)    | ~38 000 (≈ black)  | —                 |
| wallpaper 105 (tex 4)     | clean              | —                 |
| fb 111 texture (tex 9)    | 688 (raw order)    | **344**           |

- Stored-in-GL-order content of **fb 111 ≈ clean wallpaper with every
  row x-compressed ×32 and tiled**. In the *unflipped* (GL readback)
  order it nearly matches the clean reference; the *display* shows it
  row-flipped (GTK blit handles the flip), which is why the screen looks
  "upside-down + streaky".
- Objectively: the sheared image's orange-bar band has **exactly 32
  runs, each ~12 px wide, at x = 20, 60, 100, … (period 40)** — the
  sun-disk columns sampled every 32nd column and repeated per 40-px
  block. This is the law `displayed(x,y) = src(32x mod 1280, y)`,
  measured, not modeled.
- Guest RAM backing of both fbs is **bitwise zero** at dump time.
- Guest-side truth from the serial log: `[mywima] opts: virpipe…`,
  `[wallpaper] Successfully imported wallpaper texture into OpenGL!
  (Abgr8888)`.

### 16.3 Host GL profile of run 3 (all through interceptable epoxy slots)

Zero `glDrawArrays`/`glDrawElements` calls in the whole session —
**but vrend's other draw entry points were not covered yet**
(`glDrawRangeElements` and the instanced/indirect/multi-draw variants —
the v2 instrument now hooks them; pending re-run). Everything seen:

| call | count | shape |
|---|---|---|
| TEXSTORAGE2D | 137 | 128×(104×28 RGBA8) + 7×(1280×800) + 800×600 + 24×24 |
| TEXSUBIMAGE2D | 131 | 128×(104×28 **at=(0,0)**, fmt GL_RGBA) + 1×(1280×800 RGBA, the wallpaper → res 105) + 1×(800×600 BGRA, boot logo) + 1×(24×24) |
| BLIT | 130 | 65× `src=(0,800)-(1280,0) dst=(0,80)-(1280,880)` + 65× `identity (0,0)-(1280,960)` |
| CLEAR | 130 | GL_COLOR_BUFFER_BIT, paired 2-per-event with the blits |
| FBO_TEXTURE | 70 | fb/wallpaper textures into FBOs |
| TEXIMAGE2D | 3 | fb 102 create (1280×800 BGRA, from zero guest iovs) etc |

Interpretation so far:
- The wallpaper **does** reach the host cleanly (tex 4 = clean) and the
  fb texture **does** acquire sheared content — yet no hooked call ever
  writes 1280×800 into a fb. The writer must be one of the blind spots
  the v2 instrument closes: an unhooked draw entry point, an unhooked
  copy (`glCopyTexSubImage2D`/`glCopyImageSubData`), or a blit into an
  fb-attached FBO whose geometry we could not attribute without
  `glBindFramebuffer` (now hooked), or an upload into a bind target we
  now see (`glBindTexture` now hooked).
- The `<104×28 at=(0,0)>` pair per flip = a small top-left widget
  (probably the compositor's corner clock) re-uploaded every flip.
- The `*960*`-tall blit rects are QEMU's GTK window canvas
  (HiDPI-scaled window with ~80 px menu bar), not a guest artifact:
  the wire and the kernel both use only 1280×800 rects.
- A blit **scaled** 1280→40 and tiled ×32 would produce exactly
  `src(32x mod 1280)`; a blit into a mis-sized FBO attachment is now-
  observable (`BIND_FBO` + blit rects). This is hypothesis class 1 for
  the next run.

### 16.4 Run 5-8: context attribution (epoxy `eglMakeCurrent` slots hooked)

One QEMU process = **five distinct GL contexts** (logged via
`MAKECUR ctx=0x…`, change-suppressed). Event split:

| ctx | role (inferred from its event mix) |
|---|---|
| A `208ff…` | vrend service: 104×28 TEXSUBIMAGEs (T2H transfers), `FBO_TEXTURE` attaching **tex 2 / tex 9 alternately (32+32)** into fbo 9 per flip, 24×24 cursor |
| B `030b…` | vrend service: TEXSTORAGE (128×104×28 + 7×1280×800 + …), BIND_TEX tex=0 unbinds |
| C `1866…` | clear+blit dance: 130 CLEAR, BLIT A read=12→draw=1 ×65, TEXIMAGE2D tex1 1280×800 BGRA, VIEWPORT 1280×960 |
| D `116e…` | blit B: VIEWPORT 1280×1016, draw=0 (default/window) + identity blit ×65 |
| E | 1 stray event |

- **Still zero draws/copies** after the complete entry-point set
  (DrawRangeElements, instanced, basevertex, multi*, indirect,
  CopyTexSubImage2D, CopyImageSubData, TexSubImage3D, TexImage3D).
  The instrument's GL coverage is now essentially complete.
- The alternating `FBO_TEXTURE tex=2/tex=9` in ctx A at each flip =
  vrend servicing the compositor's frame-buffer binds (the compositor
  *does* bind its swapchain fbs and the wallpaper import genuinely
  happened — tex 4 = clean wallpaper in the host).
- **Cross-validation:** an external screenshot (compositor's own
  capture, not our glReadPixels) best-matches fb-111's raw stored
  content (MSE 126 vs 262 for horiz32 and 589 for clean). The shear is
  **real on screen**, not a readback artifact.
- Swapchain alternation is *visible*: one buffer holds the sheared
  wallpaper, the other is ~black + widgets (t25 vs t60 shots).
- VIEWPORT 1280×1016 (ctx D) vs 1280×960 (ctx C) — 1016-960 = 56.
- The `[FB]` attachment probe at each blit initially used wrong
  constants (OBJECT_TYPE is `0x8CD0`, not `0x8740`), so its first
  "att-type=0 (no attachment)" result is void; re-probed with correct
  values in run 9.

---

## 17. Dec 3 — decisive narrowing: kernel DRM presentation is clean (still OPEN)

Two compositor-independent DRM tests both render cleanly:

- `dynrainbow`: a 2D dumb buffer updated every frame and presented with DRM
  `PAGE_FLIP` — fully dynamic, no compositor.
- `dynrainbow3d`: a 3D texture created with `VIRTGPU_RESOURCE_CREATE`, mapped
  with `VIRTGPU_MAP`, uploaded with `TRANSFER_TO_HOST`, and flipped — again
  fully dynamic and compositor-independent.

Both kernel presentation paths are therefore clean: DRM 2D flip and 3D texture
transfer do not introduce the white-noise / column-shear. The corruption is in
the host Mesa GL / virgl command (`EXECBUFFER`) path that the compositor uses,
i.e. host-side QEMU/virglrenderer — consistent with the earlier "host texture
clean / scanout sheared" measurements (§12, §14, §16). The defect is still
OPEN; no kernel DRM change follows from this result.
