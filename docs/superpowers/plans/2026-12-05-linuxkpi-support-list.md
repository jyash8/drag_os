# LinuxKPI support list — primitives DragOS must provide for external drivers

Date: 2026-12-05
Status: RESEARCH — inventory only; no implementation started. Every
"exists today" claim below was verified by read/grep on 2026-12-05.

Related:
- `docs/superpowers/plans/2026-12-05-linuxkpi-structure.md` — the
  recommended tree (`crates/kernel/src/linuxkpi/`, clean-room headers
  under `third_party/linuxkpi/include/`, vendored drivers under
  `third_party/drivers/`, static-first) and the driver sequence this
  list is keyed to. Where the two docs differ, the structure doc
  wins on layout; this doc wins on *what must exist*.
- `docs/superpowers/plans/2026-08-08-linux-kpi-complexity.md` — older
  sizing. Its gap table is partly stale (PCI enumeration exists,
  `request_firmware` exists, a worker queue exists — but none is
  exposed as a KPI primitive yet); its risk ranking (semantics traps
  > mechanics) still holds.
- `docs/superpowers/plans/2026-12-05-arch-seam.md` — the arch seam
  this list assumes: `pci.rs` config transport, IRQ entry, and
  `read_cr3`/`invlpg` must be behind hooks before C drivers call
  them, or every driver re-imports x86_64 internals.
- `docs/superpowers/plans/2026-12-05-io-uring-completion.md` Task 1 —
  the planned parkable kernel-thread primitive
  (`kthread_spawn(entry: fn(u64) -> !, arg: u64) -> u64`,
  `KERNEL_THREAD_PROC`, `PendingBlock::IoWait`). **Not yet in tree**
  (grep 2026-12-05: no `kthread_spawn`/`KERNEL_THREAD_PROC`/`IoWait`
  anywhere). Workqueues, threaded IRQs, and `delayed_work` all depend
  on it; this list marks those "blocked on Task 1".
- `AGENTS.md` §1 (lock ordering + `mm_lock` corollary), §2 (interrupt
  masking), §0a (test sink), §16.4 (slab classes). The mm-lock
  corollary — *never acquire a lock that can wait while holding
  `FRAME_ALLOCATOR` or `process.lock()`, because wait loops run with
  interrupts enabled and the timer can preempt onto a thread that
  re-enters the same spinlock* (2026-12-05 PF-handler incident) — is
  the single most important constraint on every sleeping primitive
  below.

## Milestone key (first driver that exercises each primitive)

From the structure doc's sequencing (prompt order; the structure doc
inserts vmwgfx → nouveau between virtio-gpu and amdgpu/i915, at the
same milestone 6):

- **M0** KPI core (alloc/lock/irq/workqueue/timer/pci/dma/netdev stub)
- **M1** virtio-net (upstream C) — the oracle NIC
- **M2** simpledrm
- **M3** virtio-gpu (upstream C)
- **M4** e1000 / igc (upstream Intel)
- **M5** iavf / ice
- **M6** amdgpu / i915 (via vmwgfx → nouveau)

"Exists today" means a Rust-internal equivalent exists that a KPI
wrapper could be built on this week — **not** that an
`extern "C"` Linux-shaped primitive exists. Today (grep-verified)
there is no `kmalloc`, `request_irq`, `timer_list`, `struct device`,
or C compilation unit; the existing
`crates/kernel/src/drivers/linuxkpi/` stub is 288 LOC total
(`mod.rs` 11, `fence.rs` 72, `gem.rs` 95, `mutex.rs` 45,
`workqueue.rs` 65) and is internal Rust, used by the hand-written
DRM code.

---

## 1. Allocation — kmalloc/GFP semantics

**Exists today:** global allocator is
`SpinLock<FixedSizeBlockAllocator>` wrapping a slab
(`memory/slab.rs`: classes 16…2048 B, `linked_list_allocator::Heap`
fallback for larger, `list_index` bug-class documented AGENTS.md
§16.4) over a 256 MiB heap at `HEAP_START = 0xFFFF_9000_0000_0000`
(`memory/heap.rs:10–18`). FRAME_ALLOCATOR (`memory/frame.rs`) hands
out pages. Rust `alloc::{vec, Box, Arc}` is used kernel-wide.
**Missing:** any C-shaped API — `kmalloc/kzalloc/kcalloc/
kmalloc_array/krealloc/kfree`, `GFP_KERNEL`/`GFP_ATOMIC`/`GFP_DMA`/
`__GFP_ZERO` semantics, `kmem_cache` (named slab caches), `vmalloc`
(non-contiguous large), `alloc_page`/`__get_free_pages` page API,
`devm_kmalloc` (devres-managed).
**Semantics to define:** `GFP_ATOMIC` = must-not-sleep allocation in
IRQ/atomic context: today's allocator *always* takes
`ALLOCATOR.lock()` (a cli spinlock) — from IRQ context that is a
same-CPU reentry panic if the interrupted context held it
(`arch/sync/spinlock.rs:98–138`), and a deadlock if another CPU
holds it while spinning with IF=0. GFP_ATOMIC therefore needs a
`try_lock` fast path (pre-reserved emergency slab free-list) and a
failure return (`NULL` → driver `-ENOMEM` path), never a park.
`GFP_KERNEL` *may* sleep in Linux; on DragOS it currently cannot
(allocator never parks) — v1 defines `GFP_KERNEL` as
non-sleeping-but-failable and documents the divergence; parking
allocation becomes possible only after the kernel-thread primitive
(Task 1) gives a sleepable context to park *in*, and even then the
AGENTS.md §1 corollary forbids GFP_KERNEL-with-sleep while holding
any spinlock.
**Trap:** drivers allocate with GFP_KERNEL under a spinlock all the
time in Linux ports gone wrong; the debug assert in §Debug must
fire there, not a hang.
**First exercised:** M0 (core), really exercised M1 (virtio-net
allocates descriptor rings + skb-equivalents), M4 (igc descriptor
rings, MSI-X tables).

## 2. Locking

### spinlock_t / spin_lock_irqsave — maps cleanly

**Exists today:** `arch/sync/spinlock.rs` `SpinLock<T>::lock()`
(line 79) disables interrupts on acquire and restores the prior IF
on drop (line 337–339) — exactly `spin_lock_irqsave` semantics
(AGENTS.md §2). `try_lock()` (line 253) exists. Extensive holder
diagnostics: `holder_cpu/holder_rip/holder_file/holder_line`,
`SPIN_WAIT_ON[16]` cycle exposure (lines 10–18, 141–144),
same-CPU reentry panic (128–138), AB-BA deadlock panic (186–199).
**Missing:** C `spinlock_t` type + `spin_lock_init/lock/unlock/
lock_irqsave/lock_irqrestore/lock_bh` (bh half is a documented
no-op — DragOS has no bottom-half concept distinct from IRQ), and
`raw_spinlock` alias.
**Traps:** (a) DragOS spinlocks busy-spin with IF=0; a holder that
sleeps (mutex/workqueue flush under spinlock) starves the CPU —
the §Debug assert must catch sleep-while-spinlock-held using the
existing `holder_cpu` + `is_locked_by_current_cpu()` (lines
235–238) machinery. (b) Lock-order inversions vs AGENTS.md §1
(`SCHEDULER → CPUS[k] → wait-queues → process.lock()`, `mm_lock`
outermost-of-mm) — KPI locks must be assigned a class in that order
documented per primitive; the existing DRM AB-BA history
(`drivers/drm/mod.rs:3846, 3878`) is the cautionary tale.
**First exercised:** M0.

### mutex — the hard one; current stub is a lie

**Exists today:** `drivers/linuxkpi/mutex.rs` `LinuxMutex<T>` wraps
`SpinLock` and its `try_lock()` *always blocks* and returns `Some`
(lines 24–27) — acceptable as an internal Rust placeholder, wrong
as a Linux `mutex` (a driver calling `mutex_trylock` under a
spinlock would deadlock/reentry-panic instead of failing).
**Missing:** a real sleeping mutex. Design (per structure doc §1):
park on a wait queue via `PendingBlock` (see §3 waits),
`mutex_lock` asserts sleepable-context (not IRQ, not under
spinlock, not GFP_ATOMIC), `mutex_trylock` returns `-EAGAIN`
equivalent (0) when contended without parking.
**Traps:** the AGENTS.md §1 corollary verbatim — never call
`mutex_lock` while holding `FRAME_ALLOCATOR`/`process.lock()`/any
spinlock; wait loops spin with interrupts **enabled** (§1 mm-lock
note), so a preempted holder of a spinlock on the same CPU is the
2026-12-05 incident pattern. Also: `mutex_lock` in IRQ handler
context must panic in debug, never park (there is no thread to
park).
**First exercised:** M0 (asserts), M2 (simpledrm modeset locks are
the classic first real mutex user), M3.

### rwlock, semaphore, completions, rcu — must build / reality check

**Exists today:** none of the four (grep: no `Semaphore`,
`Completion` type, or RCU outside Verus comments). Synchronization
today = `SpinLock` + `Arc` clones + `PendingBlock` parks.
- **rwlock:** v1 = spinlock-backed rwlock (writers exclude,
  `read_lock` increments a counter under the spinlock). Document:
  it is *not* preemptible-reader semantics; readers spin-hold IF=0
  briefly. Real sleeping `rw_semaphore` only if a driver proves
  need (igc/iavf use them for reset paths — likely M4).
- **semaphore:** v1 on wait queue + atomic count (down/up/
  down_trylock/down_timeout). Easy once waits exist; M0/M1.
- **completion:** `init_completion/complete/wait_for_completion`
  (+ timeout/interruptible variants) on wait queue + atomic
  done-count. M0; really exercised M3 (fence waits), M1
  (probe-remove synchronization).
- **RCU reality check:** DragOS has no RCU, no preempt-disable
  primitive, and no grace-period machinery. `rcu_read_lock()` as a
  v1 **no-op is only sound if** no KPI code frees an object readers
  may still touch — i.e. RCU-protected free-after-unlock (Linux
  `kfree_rcu` patterns in netdev/DRM lists) is **forbidden in v1
  ports**; use `Arc`/kref refcounting on the Rust side and
  `synchronize_rcu()` = "wait until all CPUs are in idle/parked
  state" stub only if a driver demands it (documented
  approximation). `call_rcu` defers to the workqueue (M3+). This
  must be in the header docs, not discovered per-driver.
**First exercised:** rwlock/semaphore/completion M0–M1; RCU
reality constraints first bite at M4 (igc list walks).

## 3. Waits — wait queues, wait_event family

**Exists today:** the substrate is real and proven:
`PendingBlock` enum (`tasks/wait.rs:27–56`: `Keyboard, ChildWait,
PipeWait, Futex{…}, EpollWait{deadline}, Input{reader,dev},
JobControl, Sleep{deadline}, Syncobj{…}`), six global
`SpinLock<VecDeque<Thread>>` queues (`wait.rs:4–9`:
`CHILD/KEYBOARD/INPUT/PIPE/FUTEX/SYNCOBJ_WAIT_QUEUE`),
`block_current_thread` (`sti; int 0x81`, `wait.rs:699`), `wake_*`
helpers per queue. Lock discipline is established and subtle
(AGENTS.md §1: producers push under the data-queue lock, *release*,
then take `SCHEDULER`; park branches probe with `try_lock` only).
**Missing:** generic `wait_queue_head_t` as an object (today queues
are six hardcoded globals + one `PendingBlock` variant per use —
a driver cannot create a queue), `wait_event*` /
`wait_event_interruptible*` / `wait_event_timeout` runtime halves
(the C macros live in shim headers; the runtime needs:
prepare-to-wait / condition re-check loop / park / wake-one vs
wake-all / exclusive waits), `wake_up`/`wake_up_interruptible`
wake-one semantics, signal interruption (`-ERESTARTSYS` →
`-EINTR` mapping drivers expect).
**Design constraint:** each KPI wait queue needs a `PendingBlock`
variant or a keyed generalization (the io_uring plan's
`IoWait{ring_id}` is the precedent for keyed parking — generalize
that pattern rather than adding a variant per driver). Wakeups
from IRQ context must use the existing producer pattern
(§1 data-queue note), never `SCHEDULER`-first.
**Traps:** lost wakeup between condition-check and park (the
epoll park comment `wait.rs:32–37` documents the accepted
bounded-loss shape — drivers' `wait_event` loops must not depend
on stronger guarantees than documented); `wait_event` with
condition already true must not park.
**First exercised:** M0, M1 (NAPI/link-state waits).

## 4. Timers / workqueues

**Exists today:** three disjoint pieces.
(a) *Tick:* `time::TICKS` (1 ms LAPIC-derived, `time.rs:7`),
POSIX timers (`expire_posix_timers`, `time.rs:282`), timerfd in
`syscalls/epoll.rs`.
(b) *Worker:* `worker.rs` — a global FIFO `VecDeque<Box<dyn
FnOnce>>`, `schedule()` + `run_worker_tasks()` drain
(caller-driven, no dedicated thread yet).
(c) *linuxkpi stub:* `drivers/linuxkpi/workqueue.rs` —
`WorkQueue::queue_work/flush` where `flush()` runs items
**synchronously on the caller's stack** (line 43–55) and a global
`DRM_WORKQUEUE` (line 65). Synchronous flush under a spinlock is
exactly the sleep-in-atomic trap (§Debug).
**Missing:** `timer_list` (`timer_setup/mod_timer/del_timer` over
tick deadlines), `delayed_work`/`queue_delayed_work`,
global/ordered/`WQ_*` workqueues with dedicated kernel threads,
`flush_work`/`cancel_work_sync`, `schedule_work` semantics
(callable from IRQ, runs in process context). **Blocked on**
io_uring Task 1's `kthread_spawn` for real worker threads — until
then workqueues are `worker.rs`-backed and synchronous-flush
callers must be audited.
**Traps:** timer callbacks run in atomic (tick/IRQ-adjacent)
context: they may only `mod_timer`/`queue_work`/atomic-store —
never sleep, never take `process.lock()`, never `mm_lock`
(§1 corollary). `del_timer` vs in-flight callback races need the
standard "callback may still run" contract documented.
**First exercised:** M0 (timer_list over TICKS), M1 (link-watch
delayed_work), M3 (fence/gamma deferred work).

## 5. IRQ — request_irq registry, MSI/MSI-X, threaded IRQs

**Exists today:** handlers are hard-wired at IDT build time
(`interrupts.rs:67–95`): exceptions + vectors 32 (timer), 33
(keyboard), 36 (COM1), 44 (mouse), `0x40` (xHCI), `0x81` (yield),
`0xFE` (TLB shootdown). IOAPIC routing exists as a primitive
(`ioapic_route_irq/mask_irq/unmask_irq`, `ioapic.rs:245–262`).
**MSI-X precedent exists but is hand-rolled and single-vector:**
`drivers/usb/xhci.rs:912–956` finds cap `0x11`, programs table
entry 0 with message addr `0xFEE0_0000 | lapic_id<<12` and data =
`XHCI_INTERRUPT_ID`, enables MSI-X bit 15, handler
`xhci_interrupt_handler` → `Xhci::handle_interrupt()` (line 2083).
That proves the LAPIC-message-address trick; it is not a registry.
**Missing:** `request_irq/free_irq` registry (irq number →
`irq_handler_t` + dev_id chain, `IRQF_SHARED`/edge-vs-level flags),
`irq_chip` abstraction over IOAPIC/MSI, generic
`pci_enable_msi/pci_enable_msix/pci_alloc_irq_vectors` allocation
(above the xHCI one-off), `disable_irq/enable_irq` (+`_nosync`),
threaded IRQs (`request_threaded_irq` → IRQ thread via the
kernel-thread primitive; v1 fallback: run threadfn on workqueue —
documented approximation), `devm_request_irq`.
**Traps:** handlers run with IF=0 (interrupt gate, AGENTS.md §2):
no sleeping, no `mutex_lock`, no GFP_KERNEL; `free_irq` must
quiesce in-flight handlers before freeing dev_id (the
`synchronize_irq` contract — implement as wait for handler-count
zero on the registry lock, never spin with IF=0 held long).
Vector allocation must respect the existing fixed vectors
(0x40 xHCI, 0xFE shootdown are not allocatable).
**First exercised:** M0 (registry), M1 (virtio-net IRQ; virtio-pci
MSI-X if QEMU presents it), M4 (igc MSI-X multiqueue — the first
real multi-vector MSI-X consumer).

## 6. PCI — driver registration, BARs, drvdata/devres

**Exists today:** full enumeration in `arch/x86_64/pci.rs`
(**under `arch/` only because config access uses ports
`0xCF8/0xCFC`** — the arch-seam doc moves the transport to a hook,
ECAM on ARM64): `PciAddress::read_bar` with proper size-probing
(130–186), `map_bar` (189–194, via `memory/mmio.rs:
map_device_memory` bump allocator over `KERNEL_MMIO_BASE`),
`find_capability` (197), `enable_memory_and_master` (114),
`vendor_id/device_id/class_code` accessors, config read/write
u8/u16/u32 (213–231). `scan()` (248–345) currently **hardcodes
probe calls inline** per vendor/class (AC97, HDA, AHCI, NVMe,
virtio-gpu 0x1050, virtio-net 0x1000/0x1041, virtio-blk, xHCI) —
this is the anti-pattern the KPI replaces.
**Missing:** `pci_driver`/`pci_device_id` table registration +
match/probe/remove/remove-shutdown lifecycle, `pci_register_driver`
walk at boot (KPI core, M0), `pci_iomap`/`pci_iounmap` lifetimes
(today's MMIO bump allocator never unmaps — `mmio.rs` has
`unmap_device_memory` but the bump pointer only grows; add a
free-list ordocument leak-per-probe for v1 and require release()),
`pci_enable_device/disable_device/pci_set_master/pci_clear_master`
(command-register semantics beyond today's one-way enable),
`pci_set_drvdata/pci_get_drvdata`, devres (`pcim_enable_device`,
`pcim_iomap`, managed allocs freed at remove), `pci_resource_*`
accessors, AER/reset stubs returning `-EOPNOTSUPP` documented.
**Traps:** probe order vs AGENTS.md §6 boot trail additions;
`remove()` must be callable with device IRQs live (disable first);
BAR sizing must restore command register (existing code does —
keep, it is §16-class load-bearing).
**First exercised:** M0 (table walk, virtio-net re-registered
through it), M1 (virtio-net C probe), M4 (igc/ice probe/remove).

## 7. Device model — struct device, class/device_create, devtmpfs

**Exists today:** no `struct device`. Partial analogues:
`fs/sysfs.rs` input registration (`sysfs_register_input`, used by
`cpu.rs:94`), `fs/devdri.rs`/`fs/devinput.rs` static device nodes
(DRM card0/renderD128 created at `drm_init`, not at probe),
`drivers/uevent.rs` (uevent emission), global driver singletons
(`GLOBAL_AC97`, `BLK_DEV`, `XHCI` — one instance per type, not
per device).
**Missing:** minimal `struct device` (parent, drvdata, release,
device-tree/devres list), `class_create`/`device_create`/
`device_destroy` creating `/dev/...` nodes + sysfs entries at
probe/remove, `get_device/put_device` (refcount §10), devtmpfs
interplay: DragOS mounts no devtmpfs automounter today (nodes
appear because init code creates them); KPI device_create must
create the VNode *and* trigger the mount-namespace-visible node
(AGENTS.md §12 mount rules apply — nodes under `/dev` in the
init mount ns, cloned into unshared namespaces per
`clone_from` semantics), `dev_err`/`dev_info` (§9 printk).
**Traps:** probe failure must unregister everything created so far
(the devres discipline is the mechanism, §6); multiple identical
devices (two NICs — M4 igc + M1 virtio-net coexist) forbid the
today's singleton pattern.
**First exercised:** M0 (minimal model), M1 (`/dev` netdev
appearance is via netdev §8, but `struct device` lifecycle is
proved here), M2 (`/dev/dri/card*` via device_create instead of
`drm_init` statics).

## 8. DMA — coherent alloc, scatterlist, dma-buf/fence, no IOMMU

**Exists today:** `memory/dma.rs` (90 LOC): `SgTable::alloc`
(per-page `SgEntry` list, line 46), `dma_alloc_coherent` returning
bare `PhysAddr` (73–76), `DmaBufHandle` wrapping an `SgTable`
(81–90). DMA address = physical address, stated explicitly at
line 28–32 ("On x86-64 without IOMMU this is identical"). DRM-side:
`DmaBufFile` shim (`drivers/drm/types.rs:122`) implements the
observable PRIME export/import contract (`drm/mod.rs:4109–4236`)
without real dma-buf ops; `linuxkpi/fence.rs` `DmaFence` is a
seqno + callback list with busy-wait `wait()` (line 54–58).
**Missing:** Linux-shaped `dma_alloc_coherent(dev, size,
&dma_handle, GFP)` returning (virt, bus) pair +
`dma_free_coherent`; streaming API (`dma_map_single/sg`,
`dma_sync_single_for_cpu/device`) — on x86_64 identity-mapped
these are no-ops *today*, but on ARM64 (arch-seam doc) they must
flush caches, so the KPI must expose them now or drivers will
hardcode the x86 assumption; scatterlist lib proper
(`sg_init_table/sg_set_buf/sg_next`, chunked allocation,
`for_each_sg`); dma-buf core (`dma_buf_export`, ops file with
`mmap/attach/detach/map_dma_buf/unmap_dma_buf`, `dma_buf_fd/
get`), `dma_resv` (reservation ww-lock), `dma_fence` completion
chain (`dma_fence_add_callback` exists in spirit in fence.rs;
`dma_fence_wait` must park on a wait queue, not busy-spin as
today's `wait()` does), `sync_file` export.
**IOMMU absence implications (state in headers):** identity DMA
means (a) drivers requiring IOMMU groups/SVM/PASID (parts of
iavf/ice, amdgpu gfxoff/HMM) get `-EOPNOTSUPP` documented stubs,
(b) no isolation — a buggy driver can DMA anywhere (acceptable
for M1–M4 on QEMU/real HW given the kernel already identity-maps
BARs), (c) `dma_mask`/`coherent_dma_mask` are advisory values
set to phys-raw; 32-bit-mask drivers (old e1000 paths at M4)
need bounce buffers only above 4 GiB phys — QEMU `virt`/PC both
present RAM below that for test configs; real-HW >4 GiB is M4+
work. Deferral reason in §Non-goals.
**First exercised:** M0 (coherent/sg), M1 (virtio-net descriptor
DMA + bounce), M2/M3 (dma-buf/PRIME replacing the `DmaBufFile`
shim, fence waits).

## 9. Netdev — net_device/NAPI/ethtool over smoltcp

**Exists today:** `crates/kernel/src/net/mod.rs` — smoltcp behind
`phy::Device` (`VirtioNetDevice::receive/transmit/capabilities`,
MTU 1514), one global `Interface` + `SocketSet` under
`SpinLock`s, static `10.0.2.15/24`, and a `poll()` driven from
timer context using `try_lock` on both locks (the documented
reentrancy-safe shape). Rust virtio-net driver it wraps:
`drivers/virtio/net.rs` (`poll_rx`, `send`, `with_rx_buf`,
`repost_rx`).
**Missing:** `net_device` object + ops vtable drivers register
(`ndo_open/stop/start_xmit/set_mac_address`, stats),
NAPI (`napi_struct`, `napi_schedule` from IRQ → poll on timer/
workqueue with budget, `napi_complete`), `alloc_etherdev`/
`register_netdev`/`unregister_netdev`, `sk_buff`→frame-buffer
translation layer (drivers hand us complete frames; smoltcp
tokens need owned buffers — today's shim copies out under the
driver lock then *releases before* calling into smoltcp, the
documented deadlock-avoidance shape to preserve), ethtool ops
subset (`get_link/set_link` real; `get_drvinfo/get_settings/
get_ringparam` canned values drivers probe for — answer
truthfully, never fake capabilities a driver then relies on),
link-state carrier reporting.
**Traps:** Linux NAPI assumes interrupt-driven polling with
softirq budgets; DragOS polls from timer — the shim must
translate `napi_schedule`→"poll soon" without inventing
observable semantics (structure doc risk, still #1 for M1);
`poll()`'s try_lock-drop-on-contention must become visible as
backpressure, not silent frame loss; GRO/page_pool expectations
documented as unsupported in v1.
**First exercised:** M1 (virtio-net C is the oracle — it must run
through netdev+NAPI, not around it), M4 (igc).

## 10. Printk/logging, firmware, per-CPU, atomics/bitops/endian, delay, kref

Grouped small primitives; each row: exists / missing / first use.

- **printk:** exists — `serial_macro.rs` `print!/println!`
  (COM1, lines 23/28), `dprint!` (debugcon `0x402`, AGENTS.md
  §0a), `tprintln!`; kernel log is printk-to-serial only.
  Missing — `printk` levels (`KERN_*`), `pr_*`/`dev_printk`/
  `dev_err/dev_warn/dev_info`, ring buffer with `/dev/kmsg`
  readback. Trap: print paths take console locks — `printk` from
  IRQ/spinlock context must `try_lock`-and-drop (precedent:
  `net::poll` try_lock shape) or it becomes a §1 lock-order bug;
  §0a sink rules apply to anything a test asserts on.
  **First:** M0.
- **firmware:** exists — `fs/firmware.rs:37 request_firmware`
  reads `/lib/firmware/<path>`, 64 MiB cap, in-memory cache.
  Missing — C wrapper signature + `request_firmware_nowait`
  deferral (workqueue), `firmware` struct with `data/size`
  + release pairing. Trap: missing firmware = `-ENOENT` from
  probe, never panic (structure doc decision 5). **First:** M0
  wrapper; really M4 (igc needs none, ice/amdgpu do — M5/M6).
- **per-CPU:** exists — fixed arrays sized `MAX_CPUS` (4):
  `CPUS: [SpinLock<Option<CpuLocal>>; MAX_CPUS]` (`smp.rs:95`),
  `CpuLocal{current, tss, gdt, idle/df stacks}` (`smp.rs:80`),
  `CPU_APIC_IDS`, `IDLE_STACK_TOPS`. Missing — `DEFINE_PER_CPU` /
  `this_cpu_ptr` / `get_cpu_ptr` C surface (map to indexed arrays
  keyed by the arch `current_cpu()` hook) and per-CPU *allocation*
  (`alloc_percpu`). Trap: AGENTS.md §16.2 — arrays are compile-time
  sized; a 5th CPU must fail discovery loudly, not index OOB.
  **First:** M0.
- **atomics/bitops:** exists — `core::sync::atomic` everywhere;
  ad-hoc u64 bit ops in drivers. Missing — Linux atomic vocabulary
  wrappers are unnecessary in Rust impls but C headers need
  `atomic_t/atomic64_t` + ops used by drivers (`atomic_inc_not_zero`
  → refcount §below), bitops (`set_bit/test_and_set_bit/
  find_first_bit/find_next_bit` — the bitmap/find-bit family igc/
  ice use heavily, implement once over `[u64]`). Memory-ordering
  mapping: x86_64 TSO makes most Linux barriers no-ops; document
  that `smp_mb()` etc. compile to compiler fences on x86_64 and
  real barriers on ARM64 (arch-seam) — drivers must not be
  encouraged to rely on TSO. **First:** M0/M1.
- **endian:** exists — ad-hoc `u16::from_le_bytes` etc.
  (`drivers/drm/mod.rs:628`, `xHCI:195`), comments referencing
  `le32_to_cpu` (not code). Missing — `cpu_to_le16/32/64`,
  `le16/32/64_to_cpu`, BE variants, `get_unaligned_leXX`/
  `put_unaligned_leXX` (unaligned MMIO reads are a real driver
  pattern). x86_64+ARM64-LE make LE helpers identity — the trap
  is *byte-swapped device registers* (some NIC/DRM paths), which
  helpers must actually swap. **First:** M0, exercised M4.
- **delay:** exists — `time::busy_wait_ms` (spin on `TICKS`,
  `time.rs:67`), `cpu_relax`. Missing — `udelay/ndelay`
  (calibrate from the vDSO clocksource counter, arch-seam hook —
  *not* `calibrate_lapic`'s fixed stub, AGENTS.md §7),
  `msleep/usleep_range` (park on `PendingBlock::Sleep` deadline;
  sleepable-context assert applies). Trap: `udelay` in IRQ
  context is legal-but-bounded (cap documented, e.g. ≤10 ms
  warn in debug); `msleep` in IRQ/atomics must assert-fire.
  **First:** M0 (udelay), M1 (msleep in reset paths, M4).
- **kref/refcount:** exists — `Arc` + `strong_count` ad hoc, COW
  counts with `checked_add().expect("COW count overflow")`
  (AGENTS.md §16.10 — the house style). Missing — C `kref`
  (`kref_init/get/put` with release callback) + `refcount_t`
  checked semantics (saturating-panic on overflow/underflow in
  debug) for objects C drivers own that Rust `Arc` cannot type.
  **First:** M0, exercised M3 (GEM objects), M6.

## Debug enforcement proposals

All three reuse diagnostics DragOS already has; none needs new
infrastructure beyond per-CPU context counters.

1. **Sleep-in-atomic assert (the headline check).**
   Per-CPU context record (in `CpuLocal`): `irq_depth` (increment
   in trap entry/exit — the arch hook from arch-seam doc),
   `spinlocks_held` count maintained by `SpinLock::lock/drop`
   (holder fields already exist, `spinlock.rs:235–250`),
   `in_atomic` derived = `irq_depth > 0 || spinlocks_held > 0`.
   `assert_sleepable()` called at entry of `mutex_lock`,
   `wait_event` park path, `msleep`, `GFP_KERNEL` alloc (when the
   sleeping variant lands), `flush_work`. Failure panics with the
   existing same-CPU reentry format (`spinlock.rs:128–138`:
   lock addr/name/cpu/caller/holder line/stack words) extended
   with context source (IRQ vs spinlock-held + which lock).
   This is the §1 mm-lock corollary turned into a machine check:
   the 2026-12-05 incident (PF holder preempted onto same lock)
   is exactly `spinlocks_held > 0` at a wait-loop entry.
2. **GFP context tracking.** `kmalloc(size, gfp)` wrapper records
   last-context per CPU (`Process/Irq/Atomic`); `GFP_ATOMIC` from
   `Process` context is legal-but-warned (drivers must not drift
   into relying on sleeping allocation being "usually available");
   `GFP_KERNEL` from `Irq`/`Atomic` context assert-fires (proposal
   1). GFP_ATOMIC allocation itself goes through a `try_lock`
   emergency free-list on the allocator (slab.rs) returning NULL
   on contention — never parks, never blocks with IF=0.
3. **Lock-order classes.** Assign every KPI lock a class rank in
   the AGENTS.md §1 global order (documented in a header comment
   table: `mm ≺ SCHEDULER ≺ CPUS ≺ wait-queues ≺ process.lock ≺
   KPI-spinlocks ≺ KPI-mutexes(leaf)` — exact placement per
   primitive as they land) and a debug check in the
   `SpinLock` wrapper/king `mutex_lock`: acquiring a lock whose
   class ≤ deepest held class on this CPU warns/panics in debug
   builds (lockdep-lite, single-CPU holder tracking only — no
   cross-CPU graph, keep it cheap). The existing
   `SPIN DEADLOCK` panic (spinlock.rs:186) remains the backstop.

Enforcement is debug-only (`#[cfg(debug_assertions)]` counts,
zero-cost in release except the GFP_ATOMIC try_lock path, which
is required for correctness anyway).

## Explicit non-goals / deferrals

- **Loadable module loader: phase 2.** `crates/kernel/src/module/`
  exists (~2,750 LOC: `elf.rs` parse/validate, `reloc.rs`
  two-pass relocator, `loader.rs`, `exports.rs`, `slot.rs`,
  `selftest.rs`) and `init_module`/`finit_module` are wired in the
  dispatcher (`syscalls/mod.rs:943, 947`) — note `module/mod.rs`'s
  header still claims only parse/validate is implemented, which
  the implementing session should reconcile — and the KPI phase-1
  plan is static-linked
  drivers (structure doc decision 4). Drivers must not require
  `EXPORT_SYMBOL` resolution, vermagic matching against a C-built
  `.ko`, or GOT/PLT module relocation until phase 2 explicitly
  reviews it. The header/impl split is designed so phase 2 is
  additive (symbol export + relocs), not a rewrite.
- **IOMMU:** deferred entirely (§8). Identity DMA + documented
  `-EOPNOTSUPP` for IOMMU-dependent features until a driver
  (amdgpu at M6, or ice at M5) proves it is on the critical path.
  Reason: no consumer before M5/M6, and the SMMU programming model
  is a subsystem of its own.
- **True RCU grace semantics:** deferred (§2). v1 = forbidden
  patterns + refcounts. Revisit only if igc/ice list-walk code
  cannot be ported without it (M4 decision point).
- **Threaded IRQs with dedicated threads:** deferred behind
  io_uring Task 1's kernel-thread primitive; v1 = workqueue
  deferral. Reason: no thread to park *in* until Task 1 lands,
  and polling drivers (xHCI today) show deferral works.
- **SR-IOV, RDMA/auxbus, runtime PM (`runtime_suspend/resume`),
  AER:** stubbed `-EOPNOTSUPP` at M5 (iavf/ice) per structure doc;
  documented in headers so driver probe paths degrade instead of
  misprobing.
- **`vmalloc`/`kvmalloc` large-object semantics:** deferred until
  a driver needs >2 MiB contiguous-to-core allocations (firmware
  at M5/M6 is the first candidate; today's fallback Heap covers
  it via `alloc::vec`).
- **C++ drivers, Rust-target drivers:** out of scope — KPI serves
  upstream C drivers; native Rust drivers (today's virtio/DRM)
  stay native and are gradually replaced (M1/M3), not KPI-wrapped.

## Sequencing note

M0 is the long pole (~7–10 subsystem-weeks per the 2026-08-08
estimate, structure doc concurs) and is *not* parallelizable
beyond the primitive groups above: alloc+spinlock wrappers first
(they unblock everything), then waits+mutex (the semantics core),
then timer/workqueue (blocked on io_uring Task 1 — schedule Task 1
first or accept the `worker.rs` shim for M0→M1), then IRQ registry
+ PCI table + device model (the registration core), then DMA +
netdev stub. Each M1–M6 driver is a verification gate for the
groups it touches, per the structure doc's table — if a driver
needs a primitive not in this list, the primitive is added at M0
quality (asserts included), not hacked into the driver.
