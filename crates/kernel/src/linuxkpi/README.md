# DragOS LinuxKPI — kernel-side hooks (`crates/kernel/src/linuxkpi/`)

Definitions for the `extern "C"` hooks that `crates/linuxkpi/src/lib.rs`
only declares, written against DragOS primitives. This directory is
**not yet linked into the kernel**: the parent integration session adds
the module line (steps below). Nothing here modifies existing files.

Companion docs: `crates/linuxkpi/README.md` (the foundation crate),
`docs/superpowers/plans/2026-12-05-linuxkpi-support-list.md` and
`...-linuxkpi-structure.md`. Invariants binding this code: AGENTS.md
§1 (lock ordering), §2 (irqsave spinlocks), §0a (COM1 test sink), §10
(determinism/no hidden preemption).

## Files

- `mod.rs` — module root (`pub mod hooks;`) + invariant summary.
- `hooks.rs` — all hook definitions, C-name wrappers, side tables.
- `netdevice.rs` / `napi.rs` / `dma.rs` / `timer.rs` / `workqueue.rs` /
  `wait.rs` / `pci.rs` / `irq.rs` / `virtio.rs` — the driver-facing
  subsystems described below.
- `kref.rs` / `idr.rs` — graphics-object cores (reference counting,
  integer-id tables).
- `io.rs` / `genalloc.rs` — MMIO/port-I/O accessors and the generic
  memory pool (vboxvideo-priority driver dependencies).
- `anchors.rs` — symbol-retention registry (every C-visible entry point).
- `README.md` — this file.

## Hook-by-hook mapping

Declared signatures are from `crates/linuxkpi/src/lib.rs` unless marked
(header). Return-value conventions are the crate's (`!= 0` = acquired).

| Declared | Implemented as | Semantics / limitations |
|---|---|---|
| `void kpi_print(c_int level, const u8 *text, usize len)` | `kpi_print` → `crate::dprint!` (`debugcon.rs`) | `[kpi:<level>:<NAME>] <text>` to isa-debugcon 0x402 (`uefi_debug.log`), allocation-free, CPU-serialized by the debugcon leaf lock. **Not COM1** (§0a: test assertions must not read this). NULL/empty = silent no-op; invalid UTF-8 prints valid prefix + omission note (no alloc). No trailing newline added. |
| `void kpi_spin_lock(KpiSpinLock *)` | side-table `SpinLock<()>` acquire | Irqsave-style (IF masked while held, §2) — plain lock intentionally maps onto the irqsave primitive per `spinlock.h` note. See "Side tables" below. |
| `void kpi_spin_unlock(KpiSpinLock *)` | slot release + saved-IF restore | Restores lock-time IF. Same-CPU/same-context pairing required. |
| `usize kpi_spin_lock_irqsave(KpiSpinLock *)` | acquire, return `was_enabled as usize` (1 = IF was on) | Flags opaque to caller; must be passed back unchanged, same CPU. |
| `void kpi_spin_unlock_irqrestore(KpiSpinLock *, usize)` | release, sti iff `flags & 1`, else cli | Flags authoritative (slot copy ignored). |
| `c_int kpi_spin_trylock(KpiSpinLock *)` | slot `try_lock` → 1/0 | Success = held with IF masked; failure = IF unchanged, never spins. |
| `void kpi_mutex_init(KpiMutex *)` | claim slot, assert free, word = 0 | Zero-init mutexes also work without init (slot claimed on first use). |
| `void kpi_mutex_lock(KpiMutex *)` | preemptible busy-retry on slot `try_lock` | **M0 placeholder, not a sleeping mutex** (see "Mutex" below). Mutually exclusive; IF restored to caller's for the hold. |
| `void kpi_mutex_unlock(KpiMutex *)` | masked `force_unlock` + saved-IF restore | Double-unlock panics. |
| `c_int kpi_mutex_trylock(KpiMutex *)` | single `try_lock` → 1/0 | 0 immediately when contended (never parks — preserved from the crate contract; do not copy the old always-blocks stub noted in `crates/linuxkpi/README.md`). |
| `void kpi_udelay(u32)` | spin loop, `us * 5` `spin_loop()` | Same uncalibrated basis as `time::busy_wait_ms` (5000 spins ≈ 1 ms assumed). Order-of-magnitude only; see Delays below. |
| `void kpi_mdelay(u32)` | `crate::time::busy_wait_ms(ms)` | Busy-waits even for large values (Linux `mdelay` parity); kernel code needing sleeps should park instead. |
| `void kpi_bug_on(int, const char *, int, const char *)` (header `linux/kernel.h`) | panic with caller file/line/expr when condition ≠ 0 | C `BUG_ON` macro calls unconditionally with `!!(cond)`; check lives here. NULL strings → `"?"`. |
| `int kpi_warn_on(int, const char *, int, const char *)` (header) | dprintln `[kpi] WARN_ON(...)` when condition ≠ 0; return condition unchanged | Matches kernel.h "returns its condition argument". |
| `void spin_lock_init(spinlock_t *)` (header `linux/spinlock.h`) | claim slot, assert free, word = 0 | No `kpi_spin_init` exists in the crate; this wrapper fills the gap. Optional: zero-init locks work without it. |
| `void spin_lock / spin_unlock(spinlock_t *)`, `int spin_trylock`, `ulong spin_lock_irqsave`, `void spin_unlock_irqrestore` (header) | one-line wrappers over the `kpi_spin_*` definitions | `unsigned long` == `usize` on this target, as in the crate declarations. |
| `void mutex_init / mutex_lock / mutex_unlock(struct mutex *)`, `int mutex_trylock` (header `linux/mutex.h`) | one-line wrappers over the `kpi_mutex_*` definitions | Mutex placeholder caveats below apply identically. |

Not implemented here (declared elsewhere, deliberately or by scope):

- **`int printk(const char *fmt, ...)`** (`linux/kernel.h`): variadic
  C definitions need `#![feature(c_variadic)]` in the *kernel crate
  root* (parent-owned `crates/kernel/src/lib.rs`) plus `va_list`
  plumbing. Left undefined on purpose — a fixed-arity placeholder
  would link but silently drop format arguments, violating the
  foundation crate's "fail loudly at link time" rule. C drivers
  calling `printk` will not link until the parent adds it (sketch:
  feature-gate in `lib.rs`, then
  `#[no_mangle] pub unsafe extern "C" fn printk(fmt: *const c_char, mut args: ...) -> c_int`
  forwarding the formatted result to `kpi_print(LOG_INFO, …)`).
- `request_irq`/`free_irq` (`interrupt.h`), `pci_register_driver`
  (`pci.h`), DMA helpers: declared as shapes in headers only; no
  `kpi_*` externs exist for them in the crate, so they are M0
  kernel-side registry work for later milestones, not this slice.
- `kmalloc` family: already *defined* in the linuxkpi crate
  (`#[no_mangle]`), no kernel-side hook needed.

### Signature mismatches found

None against `crates/linuxkpi/src/lib.rs`: all twelve externs there
(print, 5 spin, 4 mutex, 2 delay) are implemented with identical
types and arity. Notes for the parent instead of mismatches:

- `kpi_bug_on`/`kpi_warn_on` are **not** declared in the crate's
  `lib.rs` (its Rust `bug_on!`/`warn_on!` macros are self-contained:
  `panic!` and `kpi_warn_at`→`kpi_print`). The implemented signatures
  match `include/linux/kernel.h` exactly; they exist for C callers.
- Lock types: the crate's `KpiSpinLock`/`KpiMutex` have private
  fields, and the crate is not a workspace member, so `hooks.rs`
  defines local `#[repr(C)]` mirrors and const-asserts
  size/align/offset (4/4/0). Pointers are ABI-identical; symbols are
  what link. If the crate layout is ever pinned to something else,
  these asserts must change in the same commit.
- `kpi_spin_trylock`/`kpi_mutex_trylock` return `c_int` 1/0, matching
  both the header (`int`) and the crate's `!= 0` interpretation.

## Side tables (spinlock/mutex storage)

Both placeholder layouts are one `u32` word; DragOS `SpinLock<T>`
(`crates/kernel/src/arch/sync/spinlock.rs`) additionally carries
holder-CPU/RIP/file/line diagnostics, same-CPU-reentry and AB-BA
deadlock panics, and `SPIN_WAIT_ON` tracking. That state cannot live
in 4 bytes, so each lock address maps via a lock-free CAS-claimed
static side table (64 spin / 32 mutex slots, ~90 B each in `.bss`) to
a real `SpinLock<()>`. Properties:

- No global table lock is ever held (claim is a per-slot CAS scan),
  so §1 ordering cannot be inverted and nested KPI locks work.
  The sequential load→CAS per slot guarantees one slot per address
  under races (see `spin_slot_for` in `hooks.rs`).
- Exhaustion **panics loudly** — never degrades to unlocked/no-op.
  Raise `MAX_SPIN_SLOTS`/`MAX_MUTEX_SLOTS` if a driver set needs more.
- Slots never recycle. Unlock-before-free (Linux contract) makes
  address reuse by a new lock safe; never free a held lock.
- `SpinLockGuard` cannot cross the C ABI: acquisition
  `mem::forget`s the guard, release uses `force_unlock` +
  per-slot `saved_if_enabled` (written only by the holder
  post-acquire) to replicate guard-drop IF restore. Known cosmetic
  loss: `force_unlock` leaves stale holder metadata until next
  acquire, and `SpinLock` holder line diagnostics name `hooks.rs`.
- The driver-visible word is mirrored 1 = held / 0 = free as debug
  state only; drivers must not touch it (headers say so too).
- Class assignment (§1): KPI spinlocks sit at the innermost level
  (like `process.lock()`): acquiring one while holding
  `SCHEDULER`/`CPUS[k]`/wait-queues is the permitted direction;
  acquiring any of those (or `mm_lock`/`FRAME_ALLOCATOR`) while
  **holding** a KPI spinlock is forbidden. The claim scan takes no
  lock, so lock acquisition itself adds no ordering edge.
- Long-term fix at layout pinning: grow `KpiSpinLock`/`KpiMutex` to
  embed the real primitive, delete the tables, pin with
  `abi_pin!`-style asserts (§0 discipline).

## Mutex: what M0 does and does not promise

`kpi_mutex_lock` busy-retries `try_lock`. Failed attempts restore
entry IF, so the timer can preempt and run a same-CPU holder — no
masked-spin livelock. On success the caller's IF is restored for the
hold (sleeping-lock shape), and unlock re-masks across the release.

It is **not** a Linux mutex yet: no parking, no FIFO/fairness,
burns CPU under contention, no owner tracking, and entry with IF
masked only *warns* (`[kpi] WARNING … sleep-in-atomic shape`) instead
of asserting — there is no preempt-count infrastructure to assert
against yet. Callers must still never call it in IRQ context or
while holding a spinlock/`FRAME_ALLOCATOR`/`process.lock()` (§1
corollary); with IF masked and a same-CPU holder it can spin until
preempted becomes impossible (holder on another CPU still works).

Real sleeping semantics need (parent-owned files): a
`PendingBlock::Mutex { addr }` (or similar) variant in
`crates/kernel/src/tasks/wait.rs`, its park branch alongside the
existing queues in `smp.rs`, and a wake path on unlock — mirroring
the `Futex` park/wake shape but keyed on the kernel mutex address,
with the §1 order `SCHEDULER → … → wait queue` and the data-queue
try-lock discipline from §1. Do not shoehorn the futex queue
(user-address keyed) for this.

## Delays: calibration limits

No exported TSC frequency exists: vDSO calibration (`vdso.rs`,
200-tick window) is private, and `calibrate_lapic()` is the fixed
stub §7 warns about — neither is used here. `kpi_udelay` counts
`spin_loop()`s on the `busy_wait_ms` basis (5/µs) and `kpi_mdelay`
calls `busy_wait_ms` directly, so the two agree with each other and
with existing kernel users but are only order-of-magnitude accurate
(CPU frequency, QEMU host load, vCPU throttling all move the real
duration; sub-µs requests may return immediately). Both are safe with
IF masked (no tick dependence). TODO(parent): expose the vDSO-measured
TSC Hz from `vdso.rs`, then reimplement both as TSC-deadline loops.

## Integration steps for the parent (serial, in order)

1. **Module line (required):** add `pub mod linuxkpi;` to
   `crates/kernel/src/lib.rs` (near the other `pub mod` lines).
   Nothing else in the kernel tree changes for the hooks to link.
2. **No Cargo change is required for `hooks.rs` alone** — it uses no
   `linuxkpi` crate types (local mirrors, const-asserted) and only
   existing kernel items (`crate::dprint!`, `SpinLock`,
   `interrupts::{interrupts_enabled,enable_interrupts,disable_interrupts}`,
   `crate::time::busy_wait_ms`). Verified by `rustfmt` parse only;
   **not yet compile-verified** (cargo was off-limits during parallel
   work) — first integration step is `cargo run -p tools -- build-kernel`.
3. **Workspace membership (required only when Rust-side callers of
   the crate's `log_str`/`KpiSpinLock::lock` etc. are linked):** add
   `"crates/linuxkpi"` to `members` in the root `Cargo.toml`, and in
   `crates/kernel/Cargo.toml` add
   `linuxkpi = { path = "../linuxkpi" }` (decide feature-gating per
   the crate README TODO 1). The hooks then satisfy the crate's
   undefined `kpi_*` symbols at final link; check with `nm` that
   `kpi_print`, `kpi_spin_*`, `kpi_mutex_*`, `kpi_udelay`,
   `kpi_mdelay`, `kpi_bug_on`, `kpi_warn_on` are defined (T) once.
   Optional follow-up: replace the mirror types in `hooks.rs` with
   `linuxkpi::{KpiSpinLock, KpiMutex}` aliases — note their fields
   are private to the crate, so the word access in `hooks.rs`
   (raw-pointer offset-0 view) would be unchanged.
4. **`printk` variadic (only if a C driver needs it):** add
   `#![feature(c_variadic)]` to `crates/kernel/src/lib.rs` and
   implement `printk` as sketched above. Until then C `printk`
   callers fail at link time — intended.
5. **Pin the layouts** (§0 discipline): C `_Static_assert` ↔ Rust
   const assert for `spinlock_t`/`struct mutex` (already asserted
   Rust-side here), errno/GFP/log-level check script, and confirm
   the libdrm-vintage caveat pattern from `verify-drm-pins.sh`. The
   side tables should be deleted once the pinned layout embeds the
   real `SpinLock` (crate + header change in the same commit).
6. **Mutex parking + sleep-in-atomic assert** (see Mutex section):
   `tasks/wait.rs` variant + `smp.rs` park branch + wake on unlock,
   then replace the busy-retry loop. Add a preempt-count-based assert
   when that infrastructure exists; the IF-masked warning stays until
   then.
7. **Delay calibration:** expose TSC Hz from `vdso.rs` (pub getter),
   switch `kpi_udelay`/`kpi_mdelay` to TSC deadlines.
8. **Smoke test after linking:** boot log line via
   `linuxkpi::log_str` (or a temporary `kpi_print` call) must appear
   in `uefi_debug.log` (debugcon), **not** be asserted over COM1
   (§0a); run `cargo run -p tools -- test` to confirm no regression
   in the existing suite. A mutex contention smoke (two kernel
   threads, same CPU) is the sharpest M0 check for the placeholder.

## M0.5 kernel-side implementations (workqueue/timer/DMA/netdevice/skbuff)

Appended by the background implementation slice. These files define
every symbol the five Batch-2 headers
(`crates/linuxkpi/include/linux/{workqueue,timer,dma-mapping,netdevice,skbuff}.h`)
declare. `mod.rs` (owned by this slice) now declares
`pub mod dma; pub mod hooks; pub mod netdevice; pub mod timer; pub mod workqueue;`
(the `pub mod linuxkpi;` line in `crates/kernel/src/lib.rs` already
exists — parent-owned, untouched here). Per-file module docs carry
the full contracts; the tables below are the index. Layout pins are
Rust-side const asserts in each file (the C `_Static_assert` halves
remain integration work, §0 discipline): `workqueue_struct` 4/4
`flags`@0; `work_struct` 16/8 `func`@0 `pending`@8;
`timer_list` 32/8 `function`@0 `expires`@8 `data`@16 `flags`@24;
`net_device` 72/8 `name`@0 `dev_addr`@16 `irq`@24 `mem_start`@32
`mem_end`@40 `ioport_start`@48 `ioport_end`@56 `dev`@64;
`sk_buff` 16/8 `data`@0 `len`@8.

### Per-symbol implementation map

| Declared (header) | Defined in | Semantics / limitations |
|---|---|---|
| `extern struct workqueue_struct *system_wq` (`workqueue.h`) | `workqueue.rs` (`SYSTEM_WQ_STORAGE` + exported `system_wq` variable) | The one supported queue. |
| `bool queue_work(wq, work)` | `workqueue.rs` | Runs asynchronously on a dedicated kthread (`kthread_spawn`, parks on `PendingBlock::IoWait` with this queue's own ring key, woken via `wake_io_waiters` after releasing the leaf queue lock — §1 producer pattern; same shape as io_uring workers). Returns true iff newly queued. `pending` word is a 4-state kernel machine (idle/queued/running/running-again), so requeue-while-running works. Fixed 64-entry ring, no allocation (IRQ-callback-safe after first spawn); overflow and non-`system_wq` queues and NULL handler panic loudly. First call lazily spawns the worker (needs post-init context; see `ensure_started`). |
| `void flush_work(work)` | `workqueue.rs` | Parks in 1-tick `PendingBlock::Sleep` slices re-testing the state word. Panics if called with IF masked or from the item's own handler (self-deadlock guard). Header macros `DECLARE_WORK`/`INIT_WORK`/`schedule_work` need no symbol. |
| `extern volatile unsigned long jiffies` (`timer.h`) | `timer.rs` (`static mut jiffies: u64`) | Mirrors `crate::time::TICKS` (1 jiffy = 1 tick ≈ nominal 1 ms; **no HZ invented**, per header). Updated only by `tick_update_cpu0` — inactive until the parent tick patch below lands. |
| `void timer_setup(timer, function, flags)` | `timer.rs` | Stores callback, zeroes `expires`/`data`, stores flags; disarms any pending instance. Panics on NULL timer and non-zero flags (only 0 defined). |
| `int mod_timer(timer, expires)` | `timer.rs` | **Return pinned here:** 1 = was pending (rearmed), 0 = was not armed. Past expiry fires on next tick scan, never synchronously. Panics on NULL timer/callback and registry overflow (32 armed). |
| `int del_timer(timer)` | `timer.rs` | **Return pinned here:** 1 = removed a pending timer, 0 = not pending. Does not wait for an extracted/running callback (header contract). |
| `void *dma_alloc_coherent(dev, size, *dma_handle, gfp)` (`dma-mapping.h`) | `dma.rs` | Physically contiguous frames via `FRAME_ALLOCATOR.alloc_pages`, zeroed, CPU address = `HHDM_BASE + phys`, `*dma_handle = phys`. NULL return (+ `DMA_MAPPING_ERROR` stored) on size 0/overflow/alloc failure; panics on NULL `dma_handle`. `dev`/`gfp` ignored (no device model; allocator never parks — documented divergence). Equivalent core to the existing `memory::dma::dma_alloc_coherent` phys helper; called directly here so alloc/free pairing is checked in one place. |
| `void dma_free_coherent(dev, size, cpu_addr, dma_handle)` | `dma.rs` | Cross-checks `cpu_addr == HHDM_BASE + dma_handle`, panics on mismatch; frees `ceil(size/PAGE)` frames. NULL `cpu_addr` is a no-op. |
| `dma_addr_t dma_map_single(dev, ptr, size, direction)` | `dma.rs` | Identity: `ptr - HHDM_BASE`. **HHDM buffers only** — heap pointers return `DMA_MAPPING_ERROR` (their `ptr - HHDM_BASE` is not their true frame; loud probe-time failure beats a bogus bus address). Also error on NULL/0/invalid direction/overflow. |
| `void dma_unmap_single(dev, dma_addr, size, direction)` | `dma.rs` | Validates (panic on invalid direction, `DMA_MAPPING_ERROR` handle, overflow), then no teardown exists under identity mapping. |
| `void dma_sync_single_for_cpu(...)`, `dma_sync_single_for_device(...)` | `dma.rs` | Same validation, then a true no-op + `SeqCst` fence: x86 DMA is coherent and the mapping is identity, so no cache maintenance exists to do (header anticipates this). |
| `struct net_device *alloc_etherdev(sizeof_priv)` (`netdevice.h`) | `netdevice.rs` | One zeroed block `sizeof(net_device) + sizeof_priv` (`netdev_priv()`-compatible), recorded in a 16-entry registry (size needed for free since the struct has no size field). NULL on failure/registry-full/overflow. Alignment 8 (documented limitation for priv). |
| `void free_netdev(dev)` | `netdevice.rs` | NULL no-op. Panics on still-registered or foreign/double-freed device. |
| `int register_netdev(dev)` | `netdevice.rs` | **Errnos pinned here:** 0 ok; `-EINVAL` NULL/foreign/unterminated name; `-EBUSY` already registered; `-EEXIST` duplicate registered name. Empty name auto-assigned smallest free `eth<N>` (written back). Records name/MAC snapshots. **Identity only:** no ops vtable/link/userspace visibility yet (oracle-milestone work). A Rust-side `lookup_registered(name)` helper is provided for parent/oracle glue (not C ABI). |
| `void unregister_netdev(dev)` | `netdevice.rs` | Clears the registered flag (allocation kept for `free_netdev`). Panics on NULL/foreign/unregistered. |
| `struct sk_buff *alloc_skb(size, flags)` (`skbuff.h`) | `netdevice.rs` | Single block: `sk_buff` + `size` data bytes; `data` = buffer start, `len` = 0. Sized 32-entry registry for free-path reconstruction/validation. NULL on failure/overflow/registry-full. `flags` ignored (documented). |
| `struct sk_buff *dev_alloc_skb(size, flags)` | `netdevice.rs` | Identical to `alloc_skb` in this skeleton (no headroom field exists for `NET_SKB_PAD` yet). |
| `void kfree_skb(skb)`, `void consume_skb(skb)` | `netdevice.rs` | NULL no-op; foreign/double free panics; otherwise frees the single block. Behaviourally identical (Linux differs only in tracepoints). |

### Workqueue engine decision (bridge vs new)

**New implementation, not a bridge.** The pre-existing
`crates/kernel/src/drivers/linuxkpi/workqueue.rs` (`WorkQueue`/
`DRM_WORKQUEUE`) was read first: its items are Rust
`Box<dyn FnOnce() + Send>` closures, its only execution entry is a
synchronous `flush()` drain in the caller's context, and nothing in
the tree calls that drain — it cannot represent C
`work_struct`/`work_func_t` items, `pending` semantics, or async
execution. `crate::worker` drains closures from the CPU idle loop
(`smp.rs`), which is async but likewise cannot express per-item
state or `flush_work`. The new queue therefore runs on a dedicated
`kthread_spawn` worker parked on `PendingBlock::IoWait` (the proven
io_uring worker pattern; ring key = this queue's static address, so
it never collides with io_uring phys ring ids). `drivers/linuxkpi`
code is untouched.

### Parent integration steps (serial)

1. **Tick patch (required for timers/jiffies), pick ONE — verbatim
   drafts below.** Until it lands, `jiffies` reads 0 and no KPI
   timer fires (defined-but-undriven, never fake).
2. **First compile:** this slice was verified with
   `rustfmt --edition 2021` only (cargo/QEMU are lane-forbidden
   during parallel work). Run `cargo run -p tools -- build-kernel`
   first; expect possible type-level fixes, reported back if any.
3. **Symbol check:** `nm` on the kernel image should show each of
   `system_wq`, `queue_work`, `flush_work`, `jiffies`, `timer_setup`,
   `mod_timer`, `del_timer`, `dma_alloc_coherent`,
   `dma_free_coherent`, `dma_map_single`, `dma_unmap_single`,
   `dma_sync_single_for_cpu`, `dma_sync_single_for_device`,
   `alloc_etherdev`, `free_netdev`, `register_netdev`,
   `unregister_netdev`, `alloc_skb`, `dev_alloc_skb`, `kfree_skb`,
   `consume_skb` defined exactly once (the Rust
   `memory::dma::dma_alloc_coherent` helper is a mangled Rust
   symbol, not a collision).
4. **Optional:** pre-spawn the workqueue worker at init (else it
   spawns lazily on first `queue_work`): after the final `sti();`
   in `crate::init` (`crates/kernel/src/lib.rs`) add
   `crate::linuxkpi::workqueue::ensure_started();`
5. **Smoke checks:** a timer armed for `jiffies + 5` fires ~5 ticks
   after the tick patch; a queued work item's handler runs off the
   queuing thread; `dma_alloc_coherent`/`dma_map_single` round-trip
   on the returned HHDM pointer; `register_netdev` on a named
   device returns 0 and a second registration `-EBUSY`. Assert via
   debugcon (`uefi_debug.log`), never COM1 (§0a).

#### Drafted parent patch A (primary): `crates/kernel/src/vdso.rs`

Current text (lines 231–234) is:

```rust
pub fn tick_update() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
```

Drafted replacement (insertion before the `READY` gate, so jiffies
advances even before the vDSO vvar is published; the scan is
idempotent per tick, so the existing `set_realtime_nanos` call
through `tick_update` is harmless):

```diff
 pub fn tick_update() {
+    // LinuxKPI: mirror TICKS into `jiffies` and expire KPI timers
+    // (CPU0 per-tick; must precede the READY gate below).
+    crate::linuxkpi::timer::tick_update_cpu0();
     if !READY.load(Ordering::Relaxed) {
         return;
     }
```

#### Drafted alternative (pick one, not both): `crates/kernel/src/time.rs`

In `timer_rust_handler`'s CPU0 block, immediately after the
`crate::time::expire_posix_timers(...)` call, add:

```rust
        crate::linuxkpi::timer::tick_update_cpu0();
```

### Remaining undefined — and why

Within the five headers: **none.** Every declared symbol is now
defined above (`del_timer_sync`, `delayed_work`,
`cancel_work_sync`, scatterlist DMA, the `ndo_*` ops/NAPI surface
are intentionally *not declared* in the headers, so there is
nothing to define; they land with their header designs). Honest
remaining gaps are semantic, documented in each file: timers are
undriven until the tick patch; only `system_wq` exists (no queue
allocator declared); `dma_map_single` accepts HHDM buffers only;
netdev registration is identity-only (no TX/RX path); skb has no
headroom/queue fields (not in the skeleton struct).

## Symbol retention (item 3) — `anchors.rs`

Appended by the KPI-anchors background slice. `anchors.rs` (new,
`pub mod anchors;` in `mod.rs`) retains every C-visible entry point
the five sibling modules define, so the final kernel link keeps
them (verifiable with `nm`). It edits nothing else, and in
particular does **not** apply the `kernel.ld` patch drafted below
(`kernel.ld` is sensitive per AGENTS.md — parent decision).

### Mechanism

The kernel crate is a library (`src/lib.rs`: `pub mod linuxkpi;`)
linked into the binary crate (`src/main.rs`: `kernel_main`,
`ENTRY(kernel_main)` in `kernel.ld`, `-Tkernel.ld` from
`.cargo/config.toml`). Nothing references the KPI C symbols yet, so
on an rlib-linked kernel the unreferenced `#[unsafe(no_mangle)]`
items were section-GC'd / not pulled from the archive (parent
verified with `nm` before this slice: only `jiffies` and the
Rust-side `tick_update_cpu0` survived, via the vDSO tick call in
`crates/kernel/src/vdso.rs` → `tick_update_cpu0` → `jiffies`).

`KPI_ANCHORS: [usize; KPI_ANCHOR_COUNT]` is a `#[used]` static,
placed by `#[unsafe(link_section = ".rodata.linuxkpi_anchors")]`
(edition 2024 unsafe-attribute form) in a section already matched
by `kernel.ld`'s existing `*(.rodata*)` glob, and reachable as
`crate::linuxkpi::anchors::KPI_ANCHORS` from the crate root. Its
initializer references each KPI item **by Rust symbol path** with
an explicit `as extern "C" fn(…) -> …` signature cast (the two
exported statics contribute `addr_of!(…) as usize`),
so a rename, removal, or signature change in a sibling module
fails compilation here — this table is the registry, and adding a
`#[no_mangle]` item elsewhere requires adding an anchor entry and
bumping `KPI_ANCHOR_COUNT` in the same change. Addresses are
stored as `usize` and never called through or dereferenced; the
file contains no `unsafe` blocks (the `link_section` attribute
carries its SAFETY comment inline). `#[used]` makes the compiler
emit the table despite no Rust reader; its relocations are what
keep the referents in the final image. Retention relies on the
rustc target defaults plus `#[used]`: `kernel.ld` has no `KEEP()`
and `.cargo/config.toml` passes no `--gc-sections` /
`--whole-archive` flags of its own.

### Anchored symbols (152 = 150 functions + 2 statics)

(The inventory below is the original 45-symbol anchor slice. It has since grown
with the KPI-conformance entries in `anchors.rs`: the 8-symbol crate allocator
family, `netif_receive_skb`, `init_waitqueue_head`, the PCI enable/master/iomap/
iounmap quartet and the C `udelay`/`mdelay` wrappers.)

Inventory method: `grep '#[unsafe(no_mangle)]'` over the five
frozen sibling files (re-run immediately before writing the
table; counts identical to the full reads: `hooks.rs` 772 lines,
`timer.rs` 324, `dma.rs` 286, `netdevice.rs` 567,
`workqueue.rs` 483) — 45 hits, exactly the symbols below.

- **`hooks.rs` (24):** `kpi_print`, `kpi_spin_lock`,
  `kpi_spin_unlock`, `kpi_spin_lock_irqsave`,
  `kpi_spin_unlock_irqrestore`, `kpi_spin_trylock`,
  `kpi_mutex_init`, `kpi_mutex_lock`, `kpi_mutex_unlock`,
  `kpi_mutex_trylock`, `kpi_udelay`, `kpi_mdelay`, `kpi_bug_on`,
  `kpi_warn_on`, `spin_lock_init`, `spin_lock`, `spin_unlock`,
  `spin_trylock`, `spin_lock_irqsave`, `spin_unlock_irqrestore`,
  `mutex_init`, `mutex_lock`, `mutex_unlock`, `mutex_trylock`.
- **`workqueue.rs` (3):** `system_wq` (static address),
  `queue_work`, `flush_work`.
- **`timer.rs` (4):** `jiffies` (static address), `timer_setup`,
  `mod_timer`, `del_timer`.
- **`dma.rs` (6):** `dma_alloc_coherent`, `dma_free_coherent`,
  `dma_map_single`, `dma_unmap_single`,
  `dma_sync_single_for_cpu`, `dma_sync_single_for_device`.
- **`netdevice.rs` (8):** `alloc_etherdev`, `free_netdev`,
  `register_netdev`, `unregister_netdev`, `alloc_skb`,
  `dev_alloc_skb`, `kfree_skb`, `consume_skb`.

### Intentionally unanchored (not referenced — do not add)

- **Macros/inlines only:** `module_init`/`module_exit` are
  intentionally not defined as macros (`module.h:11-14`), and
  `THIS_MODULE`/`MODULE_*`, `container_of`, `INIT_WORK` and
  friends, `netdev_priv`, list macros, etc. are macros/inlines
  expanded at the driver call site.
- **Rust-only helpers (not `#[no_mangle]` C ABI, excluded by the
  inventory definition):** `timer::tick_update_cpu0` (already
  rooted by the `vdso.rs` tick call), `workqueue::ensure_started`,
  `netdevice::lookup_registered`. Private statics/side tables are
  retained transitively through the anchored entry points.

  (Updated at I6: `printk`, `pci_register_driver`/
  `pci_unregister_driver`, `request_irq`/`free_irq`,
  `init_waitqueue_head`, `kcalloc`/`kmalloc_array` and the companion
  crate's allocator family are all defined and anchored now; the
  older text claiming they were undefined was stale.)
- **No symbol exists:** `module_init`/`module_exit` are
  intentionally not defined as macros (`module.h:11-14`), and
  `THIS_MODULE`/`MODULE_*`, `container_of`, `INIT_WORK` and
  friends, `netdev_priv`, list macros, etc. are macros/inlines
  expanded at the driver call site.
- **Rust-only helpers (not `#[no_mangle]` C ABI, excluded by the
  inventory definition):** `timer::tick_update_cpu0` (already
  rooted by the `vdso.rs` tick call — it survived the pre-anchor
  `nm` check for exactly that reason), `workqueue::ensure_started`,
  `netdevice::lookup_registered`. Private statics/side tables are
  retained transitively through the anchored entry points.

### Parent verification (serial, after integrating)

This slice was verified with `rustfmt --edition 2024` on
`anchors.rs` only (cargo/QEMU are lane-forbidden during parallel
work; `mod.rs` itself is rustfmt-clean, though rustfmt reports
pre-existing edition-2024 diffs in the frozen siblings — not
touched here). The first real compile is the parent's:

1. `cargo run -p tools -- build-kernel` — must compile. (If the
   nightly rejects the `addr_of!(…) as usize` static-initializer
   casts, split the two statics into typed pointer anchors,
   e.g. `pub static JIFFIES_ANCHOR: *const u64 =
   core::ptr::addr_of!(super::timer::jiffies);`, and drop
   `KPI_ANCHOR_COUNT` to 68.)
2. `nm` the built kernel (`target/x86_64-unknown-none/release/kernel`,
   per `crates/tools/src/builder.rs`): the anchor table itself
   must appear (`nm … | grep -i anchors`, `nm -C` demangles
   `KPI_ANCHORS`), and each of the 45 symbols above must be
   defined **exactly once** — functions as `T`, `system_wq` as
   `D`, `jiffies` as `B` (placement letters may vary; defined
   exactly once is the assertion). Quick loop:
   `for s in kpi_print kpi_spin_lock kpi_spin_unlock kpi_spin_lock_irqsave kpi_spin_unlock_irqrestore kpi_spin_trylock kpi_mutex_init kpi_mutex_lock kpi_mutex_unlock kpi_mutex_trylock kpi_udelay kpi_mdelay kpi_bug_on kpi_warn_on spin_lock_init spin_lock spin_unlock spin_trylock spin_lock_irqsave spin_unlock_irqrestore mutex_init mutex_lock mutex_unlock mutex_trylock system_wq queue_work flush_work jiffies timer_setup mod_timer del_timer dma_alloc_coherent dma_free_coherent dma_map_single dma_unmap_single dma_sync_single_for_cpu dma_sync_single_for_device alloc_etherdev free_netdev register_netdev unregister_netdev alloc_skb dev_alloc_skb kfree_skb consume_skb; do nm target/x86_64-unknown-none/release/kernel | grep -cw "$s"; done`
   (expect `1` forty-five times; the table costs 360 bytes of
   `.rodata` plus the previously-stripped KPI code now retained).
3. Negative check: `printk` and the other unanchored names above
   must still be **absent** (no accidental definitions).
4. Regression: `cargo run -p tools -- test` per the integration
   steps above.

### Contingency: drafted `kernel.ld` KEEP patch (parent decision)

Apply **only if** step 2 shows `KPI_ANCHORS` or any anchored
symbol still stripped despite `#[used]` (i.e. the target's
default `--gc-sections` discarding the table anyway). Minimal
change — one `KEEP` line, first inside the existing `.rodata`
output section; it does not touch `.text` or the
`__kernel_text_start`/`__kernel_text_end` definitions
(AGENTS.md §16.3 BADRIP bounds) but is still a sensitive-file
edit for the parent to make:

```diff
     .rodata ALIGN(4K) :
     {
+        /* LinuxKPI symbol-retention anchors (linuxkpi/anchors.rs):
+         * keep the anchor table — and through its relocations the
+         * KPI entry points it references — under --gc-sections.
+         * See crates/kernel/src/linuxkpi/README.md. */
+        KEEP(*(.rodata.linuxkpi_anchors))
         *(.rodata*)
     }
```

Then rebuild (`build-kernel`) and re-run the `nm` loop above.
A broader `KEEP(*(.text*))` was considered and rejected as the
draft: it would retain all dead kernel text, not just the KPI
surface.

## Gfx/net driver-surface extension (kref/idr/NAPI/skb receive path)

Appended by the gfx/net extension slice. New modules `kref.rs`, `idr.rs`,
`napi.rs`; additions to `hooks.rs` and `netdevice.rs`; new headers
`include/linux/kref.h` and `include/linux/idr.h`, plus growth in
`kernel.h`, `slab.h`, `netdevice.h` and `skbuff.h`. Every new
`#[unsafe(no_mangle)]` item is anchored (`KPI_ANCHOR_COUNT` 70 -> 152)
and exported by name (`module/exports.rs`, phase-3 block) so a loadable
module can resolve it.

| Symbol(s) | Defined in | Semantics / documented divergence |
|---|---|---|
| `kref_init/get/get_unless_zero/put/read` | `kref.rs` | Real atomic refcount (Release/Acquire pairing; last put runs the release callback exactly once). Panics on zero-count get/put (use-after-free / underflow) and NULL. |
| `idr_init/destroy/alloc/alloc_u32/find/get_next/remove/is_empty` | `idr.rs` | Real lowest-free-first id allocator over a heap `BTreeMap<u32, void*>` under a leaf lock. Caller serializes one idr (Linux contract). `end <= 0` = INT_MAX cap; ids above `u32::MAX` cannot be stored. |
| `netif_napi_add/del`, `napi_enable/disable`, `napi_schedule(_prep)`, `napi_reschedule`, `napi_complete(_done)` | `napi.rs` | Poll is deferred onto the `system_wq` worker (process context) instead of the NET_RX softirq; SCHED/DISABLE/MISSED state machine closes the schedule-vs-complete race. No per-CPU softnet, GRO, RPS, busy-poll or threaded NAPI. `netif_napi_add` pre-spawns the worker so a later IRQ-context schedule never spawns a thread from IRQ. |
| `eth_type_trans` | `netdevice.rs` | Parses the 14-byte Ethernet header, sets the appended `skb->protocol`/`skb->dev`, pulls the header and records the pulled length so the RX bridge can restore it. No mac/network-header tracking, pkt_type or RX checksum (fields do not exist); in-band VLAN untagging happens in the bridge (`rx_enqueue_skb`), where Linux's receive core does it, and the tag is stored kernel-side (`skb_vlan_tag_present`/`_get`). |
| `netif_rx` | `netdevice.rs` | `NET_RX_SUCCESS`/`NET_RX_DROP`; copies into the kernel RX queue and frees the skb synchronously (no backlog/softirq), same model as `netif_receive_skb`. |
| `netif_carrier_on/off/ok` | `netdevice.rs` | `carrier` word appended at offset 92 (struct stays 96 bytes); atomic on the Rust side, so `ok` is a symbol rather than a plain-read inline. |
| `msleep` | `hooks.rs` | Parks on `PendingBlock::Sleep` in one-tick slices; warns and busy-waits instead of BUGging when called with IF masked or no thread (early-boot probe divergence). |
| `usleep_range` | `hooks.rs` | Always busy-waits at least `min` via `kpi_udelay` (atomic-context legal); `max` accepted and ignored. |
| `kmemdup`, `kstrdup`, `kstrndup` | `crates/linuxkpi/src/lib.rs` | Real copies over the kmalloc family (`checked_add` guard; NULL and zero-length rules documented there). Declared in `slab.h` since the shim has no `string.h`. |
| `ioremap`, `ioremap_wc`, `read[bwlq]`, `write[bwlq]`, relaxed variants, `memcpy_fromio/toio`, `memset_io`, `in[bwl]`, `out[bwl]` | `io.rs` | Real uncached device mapping in the kernel MMIO window (`memory::mmio::map_device_memory`, PRESENT/WRITABLE/NX/MMIO/CACHE_DISABLE) with a side table so `iounmap` can recover the length; never an HHDM alias of a BAR (HHDM is the RAM direct map only). `ioremap_wc` == `ioremap` (no PAT plumbing). MMIO = volatile natural-width loads/stores, NULL panics; port I/O forwards to the arch primitives. |
| `pci_set_drvdata`, `pci_get_drvdata`, `pci_resource_start/len/flags` | `pci.rs` | Driver data stored in a fixed lock-free side table keyed by the `pci_dev` address (the pinned skeleton struct has no drvdata field; slots never recycle, documented). BAR resource queries decode the packed bdf on demand: start/len from the arch BAR read (I/O BARs are sized by the standard all-ones probe through the public config accessors), flags `IORESOURCE_MEM`/`IORESOURCE_IO`/0. |
| `gen_pool_create/add_virt/alloc/dma_alloc/free/virt_to_phys/destroy/size/avail` | `genalloc.rs` | Real first-fit pool with per-region phys tracking and coalescing that never crosses a region (DMA contiguity). Fixed tables; foreign/double free panic. `devm_gen_pool_create` remains (devres). |
| `skb_push`, `skb_reserve`, `skb_headlen`, `skb_is_nonlinear` | `skbuff.h` (inline) | Fail-closed bounds checks against the head/cap invariant; no paged data exists, so `skb_is_nonlinear` is 0. |

Layout changes (Rust const asserts in `netdevice.rs` are the pin):
`sk_buff` 32 -> 40 bytes (`protocol`@28, `dev`@32), `net_device`
stays 96 with `carrier`@92 filling the former tail padding.

Still absent (deliberately, no silent stubs): the C-ABI `dma_fence`
surface (`dma_fence_init/signal/wait/add_callback`, `dma_fence_ops`),
`drm_gem`/`drm_mm`/dma-buf object cores, `sg_alloc_table`/scatterlist
DMA, `ethtool_ops`, `skb_queue_*`/frag lists, `pci_alloc_irq_vectors`
(MSI-X vector allocation generalised beyond the xHCI hand-programmed
pattern), `napi_alloc_skb`, and `ida_*`. Each needs header growth plus
kernel-side dispatch/state (not a one-line alias), and a fake success
would violate the crate's fail-loudly rule; they are listed in
`artifacts/kpi-gfx-net/REPORT.md` with the same plan.

## vboxvideo-first priority (scope change, 2026-12-14)

Graphics KPI work is prioritized for the stock Linux `vboxvideo` DRM driver
(VirtualBox VBoxVGA/VBoxSVGA, PCI `80EE:BEEF`). Reading the public driver
source shows its *KPI-visible* (non-DRM) needs are:

- MMIO: `readl`/`writel` on the VRAM/guest-heap mapping (`vbox_irq.c`
  host flags), `memcpy_fromio`/`memcpy_toio`/`memset_io` on HGSMI buffers.
- Port I/O: `inl`/`inw`/`outw`/`outl` (VRAM size, VBE index/data,
  HGSMI guest/host ports), plus `mb()`.
- PCI: `pci_set_drvdata`/`pci_get_drvdata`, `pci_resource_start/len`,
  `pcim_enable_device`, `pcim_request_region`, `pcim_iomap_range`,
  `pcim_iounmap`.
- Memory: `gen_pool_create`/`gen_pool_add_virt`/`gen_pool_dma_alloc`/
  `gen_pool_virt_to_phys`/`gen_pool_free`/`gen_pool_destroy` for the HGSMI
  guest heap (created by `devm_gen_pool_create`, which needs devres).
- Sleeping/locking: `mutex_*` (already present), `msleep`/`usleep_range`,
  `request_irq`/`free_irq` (present), `schedule_work`/`flush_work`/`INIT_WORK`
  (present), `kref`/`idr` (used by the DRM core it links against).
- Header macros: `clamp_t`, `U32_MAX`, `BIT`, `GENMASK`, `ALIGN`,
  `DIV_ROUND_UP`, `__iomem`, `__force`, `__must_check`, `ERR_PTR`/`IS_ERR`.

All of the above now exist (`io.rs`, `genalloc.rs`, `pci.rs`, `hooks.rs`,
`kref.rs`, `idr.rs`, and the matching headers). **vboxvideo still cannot
actually run**: the dominant remaining dependency is the Linux DRM core
itself (`drm_dev_alloc`/`drm_dev_register`, `drm_gem_vram_helper` + TTM,
atomic modeset helpers, fbdev client setup, `devm_drm_dev_alloc`), which does
not exist in this kernel -- DragOS has its own Rust DRM/KMS implementation
under `drivers/drm`, not a Linux DRM core. That is a separate, large
milestone (`docs/superpowers/plans/2026-12-05-linuxkpi-drm-plan.md` items 4-6),
not a symbol slice. vmwgfx (VMSVGA) would additionally need the whole TTM
submission path and is *less* realistic than vboxvideo, not more.
