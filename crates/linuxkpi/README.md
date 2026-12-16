# DragOS LinuxKPI — foundation crate (`crates/linuxkpi/`)

The first slice (milestone **M0**) of LinuxKPI support for DragOS:
a dependency-free, `#![no_std]` Rust crate plus clean-room C headers
describing the public Linux kernel API surface, so upstream Linux
drivers can eventually be compiled against DragOS instead of being
hand-translated driver-by-driver.

Plan documents (read these first):

- `docs/superpowers/plans/2026-12-05-linuxkpi-structure.md` — recommended
  tree, design decisions, driver sequencing. **Wins on layout.**
- `docs/superpowers/plans/2026-12-05-linuxkpi-support-list.md` — what
  primitives must exist, per-subsystem semantics and traps. **Wins on
  what must exist.**
- `docs/superpowers/plans/2026-12-05-linuxkpi-drm-plan.md` — GPU/DRM
  sequencing and verification gates.

## Clean-room rule (non-negotiable)

Headers and Rust shims in this crate are written from the **public
Linux KPI API surface** — names, signatures, struct shapes drivers
use, errno/log-level numbers. No upstream (GPL) kernel source text is
copied, and no other project's shim headers (e.g. FreeBSD linuxkpi)
are copied either; the structure doc's decision 2 is explicit that
FreeBSD's headers assume different primitives underneath. Struct
layouts that cross the Rust/C boundary are pinned with static asserts
at integration time (the AGENTS.md §0 `abi_pin!` discipline applied
in-kernel) — until then they are marked provisional in the headers.

## Where this sits in the sequencing

| Milestone | Driver / work | Proves |
|---|---|---|
| **M0** | KPI core: alloc, locks, waits, IRQ registry, PCI table, DMA, netdev stub — **this crate is the M0 foundation slice only** | the primitives below exist with documented semantics + debug asserts |
| M1 | virtio-net (upstream C) | PCI + IRQ + DMA + NAPI→smoltcp; the oracle NIC (QEMU always has the device) |
| M2 | simpledrm | DRM core basics on the shared KPI |
| M3 | virtio-gpu (upstream C) | GEM/PRIME, atomic modeset; replaces the hand-translated Rust driver at a render-parity gate |
| M4 | e1000 / igc (upstream Intel) | real NICs, MSI-X, multiqueue-lite |
| M5 | iavf / ice | datacenter NICs; SR-IOV/RDMA/AER stubbed `-EOPNOTSUPP`, documented |
| M6 | vmwgfx → nouveau → amdgpu/i915 | full GPU stack |

## Contents

```
crates/linuxkpi/
  Cargo.toml            no_std crate; NOT yet a workspace member (see TODOs)
  src/lib.rs            Rust foundation shims (edition 2021, no deps)
  include/linux/*.h     clean-room C headers (declarations/shape only)
  README.md             this file
```

### Rust (`src/lib.rs`)

- **Allocators (real):** `kmalloc`/`kzalloc`/`kzmalloc`/`kvzalloc`/
  `kfree`/`kvfree` as `#[no_mangle] extern "C"` over `alloc`. A
  one-word size prefix before the returned pointer lets `kfree(ptr)`
  (no size argument, like Linux) reconstruct the layout. Alignment
  16 (≥ any scalar on x86_64; the smallest slab class, AGENTS.md
  §16.4). Failure returns null → caller `-ENOMEM`.
- **Printing (hook-declared):** `printk!`/`pr_info!`/`pr_err!`/
  `pr_warn!` macros and `log_str`/`log_at` forward to the single
  `kpi_print` extern hook. The hook is declared, not defined —
  undefined until the kernel provides it, so misuse fails at link
  time rather than pretending to work.
- **Locks (opaque types + hooks):** `KpiSpinLock`/`KpiMutex`
  (single-word placeholder layouts mirroring the C headers) with
  `kpi_spin_*`/`kpi_mutex_*` hook declarations. `mutex_trylock`
  semantics (immediate 0 when contended, never park) are documented
  for the kernel-side implementation; the current internal-Rust stub
  in `crates/kernel/.../drivers/linuxkpi/mutex.rs` that always blocks
  must not be copied into that implementation (support-list §2).
- **Delays (hook-declared):** `udelay`/`mdelay` forward to
  `kpi_udelay`/`kpi_mdelay` declarations.
- **Macros:** `container_of!` (via `core::mem::offset_of!`),
  `bug_on!` → `panic!`, `warn_on!` → log through the print hook and
  return the condition. Errno and log-level constants mirror the C
  headers.

### Headers (`include/linux/`)

`types.h` (`u8`…`u64`, `dma_addr_t`, `gfp_t`), `kernel.h`
(`container_of`, `ARRAY_SIZE`, `min`/`max`, `likely`/`unlikely`,
`BUG_ON`/`WARN_ON`, `printk` decl), `slab.h` (alloc decls +
`GFP_KERNEL`/`GFP_ATOMIC`), `spinlock.h`, `mutex.h`, `module.h`
(`MODULE_LICENSE`/`MODULE_AUTHOR` no-ops, `THIS_MODULE` null
sentinel), `interrupt.h` (`request_irq`/`free_irq` decls), `pci.h`
(`pci_dev` skeleton + `pci_register_driver` decl), `errno.h`
(ABI numbers), `list.h` (`list_head`, `INIT_LIST_HEAD`,
`list_entry`), `wait.h` (`wait_queue_head_t` skeleton). Plain
old-style C (no `//` comments, no GNU extensions beyond the guarded
`__builtin_expect` in `likely`/`unlikely`), include guards throughout.

## How drivers will build against this later (Kbuild-style shim plan)

Per the plan docs — **phase 1 is static linking only** (no module
loader; that is phase 2 and reuses this header/impl split unchanged):

1. A pinned upstream tree (Linux 6.12 LTS) is vendored under
   `third_party/drivers/` with a manifest (version, excluded files +
   reasons). Vendored files are **never edited in place**; local
   changes go in a `patches/` series (drm-kmod workflow).
2. The kernel build (`crates/kernel/build.rs`, following the existing
   vDSO host-gcc precedent) compiles enabled driver C sources with
   host gcc: `-ffreestanding -fno-builtin -m64 -mcmodel=kernel
   -nostdinc -I crates/linuxkpi/include …`, archives the objects,
   and links them into the kernel image. Each driver sits behind a
   Cargo feature (opt-in; default build stays lean — AGENTS.md
   dependency-size rule).
3. Runtime semantics live on the Rust side behind `extern "C"`
   entry points the headers declare (`kmalloc`, `spin_lock_irqsave`,
   the `kpi_*` hooks, …), implemented in the kernel over DragOS
   primitives with matching *semantics* (sleepability, IRQ context),
   not just signatures.
4. Per driver: at most one small `*_dragos.c` glue file (probe
   attachment, firmware request, netdev registration). If a driver
   needs more, the KPI is missing a primitive — fix the KPI, not the
   driver.
5. Firmware is data: `request_firmware` reads `/lib/firmware/…` from
   the initrd; missing firmware is a probe `-ENOENT`, never a panic.

Note on layout: the structure doc recommends headers under
`third_party/linuxkpi/include/` and Rust impls under
`crates/kernel/src/linuxkpi/`. This foundation slice follows the
tasking for this session instead (`crates/linuxkpi/` crate +
`include/linux/` headers). Reconciling the two — moving headers, or
keeping them here and growing the crate into the impl home — is an
integration decision for the parent session (TODO 2 below).

## Current limitations

- **Not wired in.** Not a workspace member, no kernel dependency, no
  kernel-side hook definitions. Nothing in this crate is in the
  kernel image yet. (Deliberately: this slice was built in parallel
  with other work; shared files are owned by the parent session.)
- **Allocator semantics are partial.** GFP flags are accepted but
  ignored: the DragOS global allocator never parks, so `GFP_KERNEL`
  is non-sleeping-but-failable here (documented divergence,
  support-list §1), and the `GFP_ATOMIC` bit is an internal
  placeholder, not the Linux `___GFP_ATOMIC` value. The try-lock
  emergency-allocation path for IRQ context does not exist yet.
- **Lock semantics are hook-shaped only.** No real sleeping mutex, no
  wait queues, no spinlock lock-class assignment yet. The AGENTS.md
  §1 corollary (never acquire a waiting lock while holding a
  spinlock/`FRAME_ALLOCATOR`/`process.lock()`) and the sleep-in-atomic
  debug assert are obligations for the kernel-side implementations.
- **Layouts unpinned.** Spinlock/mutex placeholders, the `pci_dev`
  skeleton, and `wait_queue_head_t` are single-purpose skeletons,
  marked as such in the headers. No `_Static_assert`/`const assert`
  pairs exist yet.
- **`THIS_MODULE` is NULL** (phase-1 static linking), and
  `module_init`/`module_exit` are intentionally undefined rather
  than no-op (a no-op would silently drop driver init functions).
- **Print path allocates** in `log_at` (`alloc::format!`). Acceptable
  for a foundation; the final hook must be try-lock-and-drop safe in
  IRQ context and follow the AGENTS.md §0a COM1 sink rules for
  anything a test asserts on.
- **No DMA/IRQ/PCI/netdev implementation** — headers declare the
  shapes (`request_irq`, `pci_register_driver`); the registries are
  M0 kernel-side work. RCU patterns (`kfree_rcu` etc.) are forbidden
  in v1 ports until grace-period semantics exist (support-list §2).

## Integration TODO list

1. **Workspace membership:** add `"crates/linuxkpi"` to `members` in
   the root `Cargo.toml`; decide how `crates/kernel` depends on it
   (direct dependency vs. feature-gated, per-driver opt-in).
2. **Layout home:** reconcile this crate's `include/linux/` with the
   structure doc's `third_party/linuxkpi/include/` recommendation;
   grow kernel-side Rust impls (per that doc, under
   `crates/kernel/src/linuxkpi/`) or expand this crate — pick one.
3. **Kernel-side hook definitions:** implement every `kpi_*` extern
   declared in `src/lib.rs` (print, spinlock incl. irqsave over the
   DragOS `SpinLock`, mutex over wait-queue parking, delays) plus
   the C-visible entry points the headers declare (`printk`,
   `kpi_bug_on`, `kpi_warn_on`, `spin_lock`…, `request_irq`,
   `pci_register_driver`, …). Assign each KPI lock a class in the
   AGENTS.md §1 total order; add the sleep-in-atomic debug assert
   (support-list "Debug enforcement proposals").
4. **Pin the layouts:** `_Static_assert` (C) ↔ `const assert` (Rust)
   for every shared struct, following the AGENTS.md §0 pin
   discipline; pin errno/GFP/log-level constants with a check
   script (cf. `scripts/verify-drm-pins.sh`). Decide GFP bit values
   (adopt Linux `___GFP_*` bits recommended) before any driver
   depends on them.
5. **Delay calibration:** `kpi_udelay`/`kpi_mdelay` from the
   clocksource/vDSO counter — explicitly not AGENTS.md §7's
   `calibrate_lapic` stub.
6. **Build integration:** `build.rs` C compilation of vendored
   drivers (flags above), per-driver Cargo features, vendoring
   manifest. First oracle is **virtio-net (M1)**: it must run
   through PCI + IRQ registry + DMA + NAPI→smoltcp netdev shim, not
   around them. Then simpledrm → virtio-gpu (C) → e1000/igc →
   iavf/ice → vmwgfx/nouveau/amdgpu/i915, each as a verification gate
   (boot smoke, `kms_fault`, render parity where applicable).
7. **Validation of this slice before integration:** this foundation
   was written without running cargo (parallel work owns the shared
   target dir). Before relying on it, run the crate through
   `cargo check` on the kernel's nightly/`x86_64-unknown-none`
   config and compile a smoke C file against the headers with the
   exact driver flags.

## Batch 2 (M0.5) — virtio-net oracle header surface + layout pins

Written against `src/lib.rs` (586 lines) and
`crates/kernel/src/linuxkpi/hooks.rs` (772 lines) as read for this
batch; the existing Rust virtio-net driver
(`crates/kernel/src/drivers/virtio/net.rs` — DMA-backed RX/TX
buffers, MAC from device config, poll/repost/send over a single
lock) informed which APIs the oracle reaches for first (coherent
DMA buffers, a netdev identity/registration shape), without copying
any of its code. All new headers are plain C89-style like M0
(`/* */` comments only, include guards, no GNU extensions beyond
the guarded `__inline__` noted below). "Declared only" below means
declared in the header and intentionally **undefined**: calling it
fails at link time until the kernel-side implementation lands, per
the foundation rule.

- **`linux/workqueue.h`** — *declares:* `struct workqueue_struct`
  (opaque kernel-owned skeleton), `struct work_struct` (handler
  pointer + kernel-owned `pending` word), `work_func_t`,
  `DECLARE_WORK`/`INIT_WORK`, `extern system_wq`, `queue_work`,
  `schedule_work` (macro over `system_wq`), `flush_work`.
  *Undefined/unimplemented:* all scheduling itself (worker
  execution is a kernel-hook TODO; today's Rust-internal stub
  workqueue is not an implementation of these symbols).
  `delayed_work`/`queue_delayed_work`/`cancel_work_sync` are
  intentionally not declared yet (they need the timer impl and
  wake semantics pinned first). Header documents the §1 corollary:
  flushing is sleeping and must never run under a spinlock/
  `FRAME_ALLOCATOR`/`process.lock()` or in IRQ context.
- **`linux/timer.h`** — *declares:* `extern jiffies`,
  `struct timer_list` skeleton (callback/`expires`/`data`/`flags`),
  `DEFINE_TIMER`, `from_timer` (over `container_of` from
  `kernel.h`), `timer_setup`/`mod_timer`/`del_timer`.
  *Intentionally absent:* any tick-rate constant (`HZ`,
  `msecs_to_jiffies` …) — LAPIC calibration is a stub (AGENTS.md
  §7), so no rate is invented here; `del_timer_sync` (sleeping
  semantics need the wait-queue impl; `del_timer` explicitly does
  not wait for a running callback); a pinned `mod_timer` return
  convention (defined with the impl). Callback atomic-context
  rules are documented in the header.
- **`linux/dma-mapping.h`** — *declares:* `enum dma_data_direction`
  (`DMA_BIDIRECTIONAL/TO_DEVICE/FROM_DEVICE/NONE`, public values),
  `DMA_MAPPING_ERROR`, `dma_alloc_coherent`/`dma_free_coherent`,
  `dma_map_single`/`dma_unmap_single`,
  `dma_sync_single_for_cpu`/`dma_sync_single_for_device`; GFP flags
  follow `slab.h` (placeholder bits and all). *Intentionally
  absent:* scatterlist API, dma-buf/fence, and `struct device`
  mask fields (forward-declared only; device model is M0
  kernel-side work). v1 model stated in-header: no IOMMU, identity
  mapping, but drivers must still call map/unmap/sync exactly as
  Linux requires.
- **`linux/netdevice.h`** — *declares (identity skeleton only, in
  the `pci_dev` spirit):* `struct net_device` (`name[IFNAMSIZ]`,
  `dev_addr[6]`, `irq`, `mem_start/end`, `ioport_start/end`,
  `struct device *dev`), `IFNAMSIZ`, `NET_NAME_*` constants,
  `alloc_etherdev`/`free_netdev`/`register_netdev`/
  `unregister_netdev`, and `netdev_priv()` (spelled `__inline__`
  so the header also parses under `-std=c90`; contract: valid
  only for `alloc_etherdev` allocations, whose private storage
  follows the struct). *Intentionally absent:* the ops vtable
  (`ndo_*`), NAPI, and ethtool surface — they land with the
  smoltcp-backed netdev implementation (support-list §9) rather
  than being frozen ahead of that design. All entry points are
  declared only.
- **`linux/skbuff.h`** — created because `netdevice.h` includes
  it: a driver including only `netdevice.h` then still gets a
  complete `struct sk_buff` for its packet code. Skeleton-grade:
  `data`/`len` fields only, plus `alloc_skb`/`dev_alloc_skb`/
  `kfree_skb`/`consume_skb` declared only. Headroom/tailroom
  bookkeeping, queue linkage, and `skb_put`-style helpers are
  intentionally absent until the `sk_buff`→frame-buffer
  translation layer defines them.

### Layout-pin status (Batch 2)

Rust-side `const` asserts added in `src/lib.rs` (after the mutex
impl), pinning only types that already have Rust mirrors:

| Type (Rust ↔ C) | Size/align(/offset) | Status |
|---|---|---|
| `KpiSpinLock` ↔ `spinlock_t` | 4/4, `state` @ 0 | **Pinned Rust-side; agrees exactly** with `hooks.rs:127-134` (4/4/0). No disagreement found. |
| `KpiMutex` ↔ `struct mutex` | 4/4, `locked` @ 0 | **Pinned Rust-side; agrees exactly** with `hooks.rs:127-134` (4/4/0). |
| `DmaAddr` ↔ `dma_addr_t` | 8/8 | Pinned Rust-side (new). |
| `GfpFlags` ↔ `gfp_t` | 4/4 | Pinned Rust-side (new). |

Still **unpinned**, by design: the C `_Static_assert` halves for
all four rows above (integration work, AGENTS.md §0 discipline —
`spinlock.h`/`mutex.h` were outside this batch's owned files);
`list_head` and `wait_queue_head_t` (no Rust mirror exists in
`lib.rs`, so per this batch's rules none was invented — noted
here instead); and every Batch 2 skeleton (`work_struct`,
`timer_list`, `net_device`, `sk_buff`, `workqueue_struct` — no
Rust mirrors yet; they grow and get pinned when their kernel-side
implementations land). Note the older "Layouts unpinned" bullet
above is superseded for spinlock/mutex/`dma_addr_t`/`gfp_t` on the
Rust side by the table above.

`src/lib.rs` formatting note: the added pin block is
rustfmt-clean in isolation, but the file carries five pre-existing
`rustfmt --edition 2021 --check` hunks in untouched M0 code; those
were left alone (this batch's edit lane for `lib.rs` is the pin
asserts only) for the parent to format at integration.

### Integration notes for the parent

- **No integration steps beyond review are expected:** the five
  headers are additive, and the `lib.rs` change is compile-time
  asserts only (the crate is still not a workspace member, so
  nothing new links until TODO 1 above). Nothing in existing
  headers was modified.
- When the kernel-side implementations land, define (or the C
  oracle driver link-fails loudly, by design): `queue_work`,
  `flush_work`, `system_wq`; `timer_setup`, `mod_timer`,
  `del_timer`, `jiffies`; the six DMA entry points;
  `alloc_etherdev`, `free_netdev`, `register_netdev`,
  `unregister_netdev`; `alloc_skb`, `dev_alloc_skb`, `kfree_skb`,
  `consume_skb`. Assign each new lock/queue a class in the
  AGENTS.md §1 total order at that point (workqueue/timer
  internals especially), and add the C `_Static_assert`s for the
  pinned rows.
- Verification performed for this batch (no cargo/QEMU run, per
  lane rules): each new header standalone under
  `cc -fsyntax-only` and `cc -std=c90 -fsyntax-only` with
  `-I crates/linuxkpi/include` — pass; a smoke TU including **all**
  `linux/*.h` headers in two opposite orders (M0-then-Batch-2 and
  reverse), exercising `DECLARE_WORK`/`INIT_WORK`,
  `DEFINE_TIMER`/`from_timer`, `LIST_HEAD_INIT`/`INIT_LIST_HEAD`,
  `DEFINE_SPINLOCK`, DMA direction constants, and `netdev_priv()`
  — pass under both default std and `-std=c90`, clean with
  `-Wall -Wextra` too. `cargo check` of the crate remains to be
  done at integration (TODO 7 above); the pin asserts are
  const-evaluable and mirror-tested against `hooks.rs`, but the
  crate has not been compiled in this batch.

## Build step (item 2) — vendored-C compilation via `build.rs`

Implements the `build.rs` half of TODO 6 above (per-driver Cargo
features and the vendoring manifest remain parent/sibling work).
Landed files: `build.rs` (this step), a `[build-dependencies] cc = "1"`
entry in `Cargo.toml` (host-only; `cc` itself never enters the kernel
image — only the compiled C archive does), and `oracle/README.md`
(the directory/linking contract — read it before dropping `.c`
files in; the virtio-net oracle lane owns adding sources there).

### What `build.rs` does

1. Emits rerun triggers first (see below), so they exist even when
   there is nothing to compile yet.
2. Collects **top-level** `oracle/*.c` only (sorted; subdirectories
   ignored by design), plus recursive `include/**/*.h` for triggers.
3. **Empty oracle ⇒ successful no-op:** if `oracle/` is missing or
   holds no top-level `.c`, it prints one `cargo:warning` and
   returns *without invoking the C compiler*. Plain `cargo check`
   of the library therefore works with no C toolchain present and
   before the oracle lane lands — this is also the state this step
   ships in (no placeholder `.c` was created).
4. Otherwise compiles with `cc::Build::try_compile("linuxkpi_oracle")`
   (`try_compile`, not the panicking `compile` of current `cc` 1.x,
   so the host path can warn instead of dying), include paths
   `include/` then `oracle/`, define `__KERNEL__=1`, `.pic(false)`.
   `try_compile` archives `$OUT_DIR/liblinuxkpi_oracle.a` and emits
   `cargo:rustc-link-search=native=$OUT_DIR` +
   `cargo:rustc-link-lib=static=linuxkpi_oracle` itself; `build.rs`
   deliberately does not hand-print duplicates.
5. Target split (recorded assumption — this crate is
   `x86_64-unknown-none`-only):
   - **Kernel target** (`TARGET` is `x86_64-unknown-none`, or
     `CARGO_CFG_TARGET_OS=none` on x86_64): full kernel flags, and a
     compile failure **panics with context**. Silently skipping
     would ship a kernel image missing the driver with no error
     anywhere.
   - **Host target:** x86_64-linux hosts get a portable smoke
     compile (no `-mcmodel=kernel`); *any* failure downgrades to a
     `cargo:warning` so `cargo check`, rust-analyzer, and docs stay
     green on machines with no/odd C toolchains. Non-Linux or
     non-x86_64 hosts (and other bare-metal targets) skip with a
     warning. **Consequence:** host-check green never proves the
     oracle C compiles — only the kernel-target build does.
6. Rerun triggers: `cargo:rerun-if-changed` for the `oracle/` and
   `include/` directories (catches creation/deletion of new files),
   plus one per existing `oracle/*.c` and `include/**/*.h`. Once any
   trigger is emitted cargo stops defaulting to "any package file",
   so unrelated edits do not rerun C compilation (`cc` additionally
   emits its own env-change triggers for the compiler it picks).

### Flags

Common (both paths): `-std=gnu11 -ffreestanding -fno-builtin
-fno-stack-protector -fno-common`, define `__KERNEL__=1`, plus a
kernel-noise `-Wno-*` set (sign-compare, unused-parameter/function/
variable/but-set-variable, missing-field-initializers,
implicit-fallthrough, missing-prototypes, cast-function-type,
address-of-packed-member). Warnings are never promoted (`-Werror`
is not added).

Kernel target adds: `-m64 -mcmodel=kernel -fno-pic -mno-red-zone
-mno-sse -mno-mmx -mno-avx -fno-unwind-tables
-fno-asynchronous-unwind-tables` — the plan's
`-ffreestanding -fno-builtin -m64 -mcmodel=kernel -I include` core,
plus the standard kernel restrictions (no red zone to lose to an
interrupt, no vector/FPU state in kernel C, no `.eh_frame` —
`kernel.ld` has no such output section and there is no unwinder),
and `.pic(false)` for the static relocation model.

Deliberate deviation from the plan flag list above:
**`-nostdinc` is not used.** The headers `#include <stddef.h>`,
which today only the compiler's freestanding header directory
provides; `-nostdinc` would break every header until a DragOS
freestanding-header set exists. `-I include` still wins for
`<linux/...>`, and on `x86_64-unknown-none` hosted headers such as
`<stdio.h>` do not exist, so including one fails loudly as intended.
No `CONFIG_*` macro is predefined (no header checks any; inventing
values could enable wrong driver paths — coordinate per driver).

### Integration steps for the parent (in order)

1. **Workspace + dependency (TODO 1, parent-owned):** add
   `"crates/linuxkpi"` to `members` in the root `Cargo.toml`; decide
   the kernel's dependency shape (direct vs. per-driver
   feature-gated). Note `cc = "1"` is a host-only build-dependency;
   expect a `Cargo.lock` update in the same change.
2. **Anchor coordination (symbol-retention lane):** ensure exactly
   one always-linked reference to the driver's entry point
   (`virtio_net_driver_init`) exists and kernel init calls it.
   Without it the archive member is GC'd at link with no error —
   see `oracle/README.md` "How the entry point reaches the final
   link". Do not let the driver lane and retention lane both define
   the anchor.
3. **Build serially** via `cargo run -p tools -- build-kernel`
   (kernel target is where oracle C compilation is authoritative
   and fatal-on-error).
4. **Verify symbols:** `nm` the archive in the linuxkpi `OUT_DIR`
   *and* the final kernel ELF — the entry point must survive into
   the ELF, not just exist in the `.a`.
5. **TODO 7 validation still owed by whoever runs cargo:** kernel
   `cargo check` plus a smoke C TU compiled with the exact flags
   above (this step was verified by reading + `rustfmt` only, per
   lane rules — no cargo was run).

### Failure modes

- **No host C compiler** (gcc/clang reachable by `cc`): kernel build
  fails in `build.rs` with the panic message above, once oracle
  sources exist; empty-oracle builds are unaffected by design.
- **Host `cargo check` warning** `host compilation … failed`:
  smoke compile failed on this machine; the kernel build will fail
  the same way — treat the warning as a real diagnostic, not noise.
- **`-mcmodel=kernel` rejected** by a non-GNU/Clang `cc` compiler:
  flags are GNU-style by design (matching the kernel target); pick
  gcc/clang via `CC` rather than weakening the flags.
- **Undefined KPI/`kpi_*` symbols at final link:** expected until
  the kernel-side hooks land (TODO 3) — fail-loud is the design;
  never stub them in the driver.
- **Driver silently absent from the image:** unreferenced archive
  member (missing anchor, step 2) — the only silent failure mode,
  hence the `nm` check in step 4.
- **`cc` API drift:** this script uses `try_compile`/`define`/
  `pic`/`files`/`include`/`flag`, verified against `cc` 1.4–1.12;
  `Cargo.toml` pins only `cc = "1"`, so a future breaking 1.x would
  surface as a build-script compile error at the next lockfile
  update — fix there, not by pinning blindly now.

## Oracle (item 4) — virtio-net clean-room driver skeleton

Landed files (this lane only): `oracle/virtio_net.c` (new), the
appended fields/helpers in `include/linux/netdevice.h` and
`include/linux/skbuff.h`, and this section. Written from the
public virtio specification (PCI transport + network-device
sections), the KPI header surface as found, and a behavioural
reading of the in-tree Rust driver (`drivers/virtio/net.rs`:
rx queue 0 / tx queue 1, status/feature sequence, posted-and-
refilled RX buffers, single-flight TX) — no upstream Linux
driver source text. The entry-point name `virtio_net_driver_init`
was picked by this lane and matches the `oracle/README.md`
contract and the build-step section above (checked after both
landed; reconcile only if the parent changes the contract).

### Driver structure map (`oracle/virtio_net.c`)

- **Entry/registration:** `virtio_net_driver_init()` →
  `pci_register_driver(&vnet_pci_driver)` (id table: vendor
  `0x1af4`, modern `0x1041` + transitional `0x1000`; probe
  refuses transitional devices with `-EOPNOTSUPP` — modern
  transport only). `virtio_net_driver_exit()` unregisters.
- **Probe** (`virtio_net_probe`, `pci_driver.probe` shape):
  `alloc_etherdev(sizeof(priv))`, assign `netdev_ops`, explicit
  priv initialisation, transport attach (shim), feature
  negotiation (reset → ACKNOWLEDGE → read offered features →
  require `VIRTIO_F_VERSION_1` → mask accepted features to
  MTU|MAC|VERSION_1 only → DRIVER|FEATURES_OK → readback check),
  MAC from device config offset 0 (zero-MAC rejected), MTU from
  config offset 10 (fallback 1500), queue setup+enable for
  rx 0 / tx 1, then `register_netdev`. Error paths unwind
  hw → `free_netdev` in order.
- **Open** (`ndo_open`): refill all 32 RX slots
  (`dev_alloc_skb(2048, GFP_KERNEL)` + `skb_put` sizing, posted
  under the leaf spinlock, published outside it), then set
  DRIVER_OK, `IFF_UP|IFF_RUNNING`, wake queue. Partial refill
  degrades with a warning; zero posted fails open.
- **Xmit** (`ndo_start_xmit`, single-flight): checks running /
  stopped / frame length, builds a 2-descriptor chain in priv
  (zeroed 10-byte non-mergeable net header read-only + packet
  read-only, NEXT on the header), submits via shim. OK consumes
  the skb (owned by the chain until poll reaps it);
  BUSY (queue stopped, chain busy, or shim failure) keeps the
  skb with the caller and is preceded by `netif_stop_queue()`.
- **RX poll** (`virtio_net_poll(dev, budget)`, NAPI-shaped but
  plain today): reaps TX completion first (consume + wake
  queue), then budget-loop: harvest used-rx id/len, detach slot
  under lock, validate length, `skb_pull` the header,
  `skb_trim` to the device-written frame length, count the
  frame dropped (no stack handoff exists — see stubs), free,
  refill the slot (`GFP_ATOMIC`).
- **Stop** (`ndo_stop`): clear running/RUNNING, stop queue,
  refuse with `-EOPNOTSUPP` while TX is in flight, disable
  queues, release RX skbs, clear DRIVER_OK.
- **Stats** (`ndo_get_stats64`): snapshot priv counters under
  `spin_lock_irqsave`. **Hard-IRQ skeleton**
  (`virtio_net_hardirq`, `irq_handler_t` shape, cookie =
  `net_device *`): IRQ_NONE until transport/registry exist.
  **Remove** mirrors probe in reverse via a shim lookup that
  returns NULL until pci drvdata exists (documented no-op).

### Real vs shimmed/stubbed (explicit inventory)

Real driver logic (runs correctly once the shim + kernel-side
dispatch exist): probe sequencing and unwinding, feature
masking/readback, MAC/MTU sourcing rules, RX slot refill and
completion accounting, TX chain construction and
stop/wake/BUSY pairing, stats accounting, lock discipline
(no alloc/free under priv->lock; allocation before lock in
refill, detach-under-lock/free-outside in release paths).

Stubbed — every device-touching entry point in the shim section
returns `-EOPNOTSUPP` (marked `TODO(oracle)` in the source):
`vnet_hw_attach`, `set_status`, `get_status`, `read_features`,
`write_features`, `read_mac`, `read_mtu`, `queue_setup`,
`queue_enable`, `queue_disable`, `submit_rx`, `submit_tx`,
`notify`, `poll_rx`, `poll_tx`, `irq_ready`. Consequences that
are deliberate, not accidental: probe fails at attach
(`-EOPNOTSUPP`); open would fail at the first refill submit;
xmit returns BUSY (never fake-OK) if it ever got that far;
poll harvests nothing; the hard-IRQ handler always answers
IRQ_NONE; remove finds no device until drvdata exists.
Also stubbed by absence: the RX stack handoff (frames counted
`rx_dropped`, never `rx_packets`, until a receive path to the
smoltcp shim exists), TX drain in stop, multiqueue/control
virtqueue, MRG_RXBUF/GSO/checksum offloads (never negotiated),
and legacy transport (explicit `-EOPNOTSUPP` in probe).

### Header extensions made here + kernel-side status

`netdevice.h` (M0.5 declarations unchanged; appended only):
`ETH_ALEN`, `IFF_UP`/`IFF_RUNNING`, `NETDEV_TX_OK`/`NETDEV_TX_BUSY`,
`struct rtnl_link_stats64` (10×u64 counters, 80 B),
`struct netdev_queue { unsigned int stopped; }`,
`struct net_device_ops` (exactly the four fields the driver
uses: `ndo_open`, `ndo_stop`, `ndo_start_xmit`,
`ndo_get_stats64` — no set-mac/ethtool/NAPI fields ahead of
kernel semantics), appended `net_device` fields
`netdev_ops`@72, `mtu`@80, `flags`@84, `tx_queue`@88
(size 72→96, align 8; all M0.5 offsets unchanged), and the
pure-inline `netif_queue_stopped`/`netif_stop_queue`/
`netif_wake_queue` helpers.

`skbuff.h` (M0.5 declarations unchanged; appended only):
appended `sk_buff` fields `head`@16, `cap`@24 (size 16→32,
align 8; `data`@0/`len`@8 unchanged) and pure-inline
`skb_headroom`/`skb_tailroom`/`skb_put`/`skb_pull`/`skb_trim`
(fail-closed NULL/0 on NULL head or window overflow — a
documented deviation from Linux's BUG_ON-on-overflow).

Kernel-side status of each (verified by reading
`crates/kernel/src/linuxkpi/{netdevice,dma,hooks,workqueue,timer}.rs`):
**already real:** `alloc_etherdev`/`free_netdev`/
`register_netdev`/`unregister_netdev` and
`alloc_skb`/`dev_alloc_skb`/`kfree_skb`/`consume_skb`
(identity-only registration; sized skb registry),
`dma_alloc_coherent`/`dma_map_single` family (identity,
HHDM-only — heap skb buffers are *rejected* by
`dma_map_single`, which is why the shim section does not map
skb data), spinlock/mutex hooks, delays, `system_wq`-only
workqueue, timer registry.
**header-only until parent lands it:** the new `net_device`/
`sk_buff` fields (Rust mirrors in `netdevice.rs` still assert
72/16 bytes and `alloc_skb` does not set `head`/`cap` — the
helpers fail closed until then), ops *dispatch* (nothing
kernel-side calls `ndo_*` yet), and NAPI. No kernel-side
behaviour is invented by these headers; the gaps are the
parent steps below.

### Parent integration steps (in order)

1. **Item 1 — workspace:** add `crates/linuxkpi` to the root
   workspace (see TODO 1 / build-step section); the crate's
   `cc` build-dependency then compiles `oracle/*.c`.
2. **Item 2 — build:** already landed (`build.rs` +
   `oracle/README.md` contract); this driver was verified
   against its exact kernel flag set (below). Confirm the
   entry name once, then leave `build.rs` untouched.
3. **Item 3 — anchors:** (a) exactly one always-linked
   reference to `virtio_net_driver_init` from kernel init
   (symbol-retention lane; `nm`-verify in archive *and* ELF);
   (b) grow the Rust mirrors: `NetDevice` 72→96 B with asserts
   for the offsets above, `Skb` 16→32 B likewise, and set
   `head`/`cap` in `alloc_skb`; (c) kernel-side symbols the
   driver links against: `pci_register_driver`/
   `pci_unregister_driver` (declared in `pci.h`, no definition
   found), `printk` C backend, plus drvdata accessors in
   `pci.h` for remove; (d) assign priv->lock a class in the
   AGENTS.md §1 total order. Hooks/skb/netdev/dma/workqueue/
   timer symbols listed under "already real" above need no
   new definitions, only link confirmation.
4. **Oracle link / live bring-up:** call
   `virtio_net_driver_init()` after PCI + netdev registry
   init on the boot trail; then the still-missing kernel
   pieces, in dependency order: virtio transport shim
   (capability walk, BAR windows, coherent virtqueue rings,
   doorbell — decides the HHDM-vs-bounce-buffer question for
   skb data), IRQ delivery (`request_irq` registry or
   MSI-X, feeding `virtio_net_hardirq`), netdev ops dispatch
   + RX handoff to the smoltcp shim (replaces the poll drop
   path; then frames count as `rx_packets`), and NAPI
   schedule/complete mapped onto poll-from-timer/workqueue
   (no `napi_struct` is declared anywhere yet — do not freeze
   its shape in this driver).

Blockers for a live bring-up, consolidated: virtqueue MMIO
transport (no `linux/virtio.h`, no `pci_iomap`/drvdata in the
KPI surface; spec constants currently live in the driver and
move when that header lands); interrupt delivery (no
`request_irq` definition found); NAPI kernel side (absent);
skb→stack receive path (absent — poll drops on purpose);
endian helpers (absent — safe today only because the TX header
is all-zero; any nonzero header field needs them); a KPI
`linux/string.h` (absent — the driver uses byte loops);
the 10-byte vs 12-byte net-header question above (verify
against QEMU's modern device at first live probe); and
transitional-device configs (QEMU `-device virtio-net-pci`
presenting legacy id `0x1000` will probe-refuse until legacy
transport exists — launch the modern interface for the first
live test).

### Verification (this lane, no cargo/QEMU per lane rules)

- `cc -fsyntax-only -I crates/linuxkpi/include
  crates/linuxkpi/oracle/virtio_net.c` — pass; clean under
  `-Wall -Wextra`; also pass under `-std=c89/c90/c99/c11/gnu17`
  and under the build-step lane's exact kernel flag set
  (`-std=gnu11 -ffreestanding -fno-builtin -m64
  -mcmodel=kernel ...`, syntax-only on the host).
- Header standalone + smoke TU (ops table use, all four
  `netif_*`/`skb_*` helpers) under default std and `-std=c90`
  with `-Wall -Wextra` — pass (one forward-declaration warning
  found and fixed in `netdevice.h`).
- Layout offsets above verified with a throwaway host program
  under `/tmp/opencode/bg-agent-kpi-oracle/` (not in tree):
  `net_device` 96/8 with appended offsets 72/80/84/88,
  `sk_buff` 32/8 with `head`@16/`cap`@24 — exactly as
  documented in the headers.
- `cargo check`, kernel link, and any QEMU run remain owed at
  integration (steps 3–4 above); nothing in this slice was
  compiled into a kernel image.

## Known source-compatibility divergences (F1)

- `spin_lock_irqsave`: the DragOS KPI header accepts BOTH the Linux
  2-arg macro form `spin_lock_irqsave(lock, flags)` and the KPI 1-arg
  form returning the flags word (`spinlock.h` macro dispatch over
  `kpi_spin_lock_irqsave`). Drivers written against upstream Linux
  source compile unchanged; the 1-arg form remains for in-tree use.
