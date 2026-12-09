# TRANSPORT — virtio-net oracle: IRQ registry + virtio PCI transport step

Written by the transport lane. This document is the integration
contract for the two new kernel-side pieces landed beside the
oracle driver:

- `crates/kernel/src/linuxkpi/irq.rs` — `request_irq`/`free_irq`
  registry + `dispatch_irq` + generic IDT trampolines.
- `crates/linuxkpi/include/linux/virtio.h` — public-spec virtio
  constants/structures/accessors + two parent-required externs.

and the corresponding rewrite of `crates/linuxkpi/oracle/virtio_net.c`
(every hw-shim body is now a real code path; see the status table
in §3). Nothing in this lane edited `mod.rs`, `anchors.rs`,
`interrupts.rs`, or any header owned by the mirror lane.

Verified in-lane (host only, no cargo/QEMU run by this lane):

```
rustfmt --edition 2024 --check crates/kernel/src/linuxkpi/irq.rs   # clean
cc -fsyntax-only -std=gnu11 -Wall -Wextra -I crates/linuxkpi/include \
    crates/linuxkpi/oracle/virtio_net.c                            # clean, no warnings
cc -fsyntax-only -std=gnu11 -Wall -Wextra -D__KERNEL__=1 -ffreestanding \
    -I crates/linuxkpi/include crates/linuxkpi/oracle/virtio_net.c # clean
```

---

## 1. IRQ hook design

### What exists today (observed)

- There is **no generic IRQ registry or dispatch hook** in the
  tree. `crate::interrupts::IDT` is a `Lazy<Idt>` (loaded once,
  global on all CPUs — AGENTS.md §16.9) whose initializer
  hard-codes each vector (`interrupts.rs` IDT block, `set_handler`
  calls for timer/yield/keyboard/COM1/mouse/xHCI/TLB-shootdown).
  A KPI handler therefore cannot be hooked without parent edits
  to `interrupts.rs`; this lane drafts that patch verbatim below
  instead of editing the file.
- All entries are interrupt gates (`type_attr = 0x8E`,
  `arch/x86_64/idt.rs`), so **IF=0 on entry** for every handler.
- The model handler is xHCI's (`interrupts.rs` xHCI handler):
  conditional `swapgs` (from-user check, AGENTS.md §4b) →
  driver routine → `lapic_eoi()` → conditional `swapgs` back.
  No PIC EOI (MSI-X vector via LAPIC). Keyboard/COM1 additionally
  PIC-EOI (ISA lines) — not applicable to PCI vectors ≥ 0x40.

### irq.rs design (matched to the above)

- **Registry**: bounded static `SpinLock<IrqRegistry>`,
  `MAX_IRQ_HANDLERS = 32` entries `{irq, handler, dev_id, flags,
  name[32]}`, leaf lock (AGENTS.md §1 innermost). The lock is
  never held across a handler call (snapshot-then-call, the
  `timer.rs` extraction pattern).
- **`request_irq(irq, handler, flags, name, dev_id)`** matches
  `interrupt.h` exactly (`int`, `irq_handler_t`). Returns:
  `0` · `-EINVAL` NULL handler · `-EBUSY` duplicate
  `(irq, dev_id)` or unshared line · `-ENOMEM` registry full
  (documented choice: this API has an error channel, unlike the
  void sibling APIs that panic) · `-EOPNOTSUPP` for
  `IRQF_PERCPU`|`IRQF_ONESHOT` (no per-CPU/threaded delivery
  exists; silently accepting would misstate semantics).
  Sharing requires `IRQF_SHARED` on **both** registrations.
  `name` is copied (31 bytes, diagnostic only).
- **`free_irq(irq, dev_id)`** matches the header (`void`): removes
  the entry; a non-matching pair **panics** (no error channel —
  sibling convention for void APIs, cf. `unregister_netdev`).
  Caller must quiesce the device first (header contract); a
  handler freed mid-dispatch may run once from the snapshot —
  documented, same race `del_timer` has.
- **`pub fn dispatch_irq(irq: u32) -> bool`** — snapshots matching
  handlers under the lock, calls them lock-free with
  `(irq as c_int, dev_id)`, returns true iff any returned
  non-`IRQ_NONE`. `IRQ_WAKE_THREAD` counts as handled but wakes
  nothing (no threaded infra — named gap in the module docs).
- **Trampolines**: macro-generated `extern "x86-interrupt"` fns
  for the reserved pool **0x50..=0x57** (`KPI_IRQ_VECTOR_FIRST`/
  `KPI_IRQ_VECTOR_COUNT`), each replicating the xHCI pattern
  exactly (conditional swapgs → `dispatch_irq(vec)` →
  `lapic_eoi()` → swapgs). EOI is sent even when nothing claimed
  the interrupt (a delivered LAPIC interrupt must be acked).
- **`pub fn install_kpi_irq_hooks(idt: &mut Idt, cs: u16)`** —
  installs the pool into the under-construction IDT. Intended to
  be called once from the `Lazy<Idt>` initializer in
  `interrupts.rs` (before `lidt`; the IDT is global, §16.9).
- **irq numbers == IDT vectors** in this milestone (xHCI already
  works this way: `XHCI_INTERRUPT_ID` is both MSI-X message data
  and IDT index). There is no irq-desc allocator; vectors outside
  the pool may register but never fire until the parent installs
  an entry for them (documented in irq.rs).
- **Handler restrictions** (module docs pin them): interrupt-gate
  context, IF=0, atomic — no sleeping, no sleeping mutex, no
  `GFP_KERNEL`; leaf spinlocks, MMIO, waiter wakeups (keyboard
  pattern), and `queue_work` (IRQ-safe per `workqueue.rs`) are
  the established shapes. Handlers must not call
  `request_irq`/`free_irq` for their own irq.

### Parent patch drafts (verbatim)

**Patch 1 — `crates/kernel/src/linuxkpi/mod.rs`** (add after
`pub mod hooks;`):

```rust
pub mod irq;
```

**Patch 2 — `crates/kernel/src/interrupts.rs`** (in the
`Lazy<Idt>` initializer, immediately before the closing `idt`
expression — i.e. after the TLB-shootdown `set_handler` line and
before the final `idt`):

```rust
    // LinuxKPI device vectors (pool 0x50..=0x57): generic
    // request_irq trampolines (linuxkpi/irq.rs; anchor in
    // oracle/TRANSPORT.md). Installed at IDT build time - the
    // global IDT is loaded once (AGENTS.md section 16.9).
    crate::linuxkpi::irq::install_kpi_irq_hooks(&mut idt, cs);

    idt
```

No other `interrupts.rs` change is needed: EOI and swapgs live in
the irq.rs trampolines (xHCI pattern), and the vectors are simply
additional gates in the one global IDT.

**Patch 3 — `crates/kernel/src/linuxkpi/anchors.rs`** (append two
entries to `KPI_ANCHORS`, bump `KPI_ANCHOR_COUNT` by 2 — 45 → 47
as read at draft time; adjust to the then-actual count):

```rust
    // --- irq.rs (include/linux/interrupt.h)
    (super::irq::request_irq
        as extern "C" fn(u32, super::irq::IrqHandler, usize, *const c_char, *mut c_void)
            -> c_int) as *const (),
    (super::irq::free_irq as extern "C" fn(u32, *mut c_void)) as *const (),
```

(`c_char`/`c_void` are already imported in anchors.rs.)

---

## 2. virtio.h provenance

`crates/linuxkpi/include/linux/virtio.h` contains only public
specification facts (constant values, field offsets, structure
layouts) from the virtio specification v1.2, cited by chapter
name in the header comments:

| Header content | Spec source (chapter) |
|---|---|
| PCI vendor/device ids (0x1af4; modern net 0x1041, transitional net 0x1000) | PCI transport: device discovery |
| Capability types COMMON/NOTIFY/ISR/DEVICE_CFG (1–4) | PCI transport: PCI capabilities |
| `struct virtio_pci_common_cfg` field offsets (56 bytes) | PCI transport: common configuration structure |
| Device status bits (ACKNOWLEDGE/DRIVER/DRIVER_OK/FEATURES_OK/FAILED) | device status field (common configuration) |
| Notify doorbell semantics (queue index → notify window + `queue_notify_off × multiplier`) | PCI transport: notification structure |
| ISR byte bits (QUEUE/CONFIG) | PCI transport: ISR status |
| Split-ring layouts + flags (`virtio_vring_desc/avail/used`, NEXT/WRITE) | split virtqueue: descriptor table, available ring, used ring |
| Feature bits VERSION_1 (32), MTU (3), MAC (5), STATUS (16), CTRL_VQ (17) | feature-bits introduction; network device: feature bits |
| `struct virtio_net_config` (mac/status/max_pairs/mtu/speed/segments) + link-status bits | network device: device configuration layout |

Cross-check: every common-config offset was verified against the
in-tree Rust driver (`drivers/virtio/mod.rs` register constants),
which programs real QEMU hardware — behaviour, not copied text.
The driver additionally `_Static_assert`s the salient offsets at
compile time. Deliberate omissions, documented in the header:

- **No legacy-transport registers** (queue_pfn etc.): the driver
  is modern-only and refuses transitional devices in probe.
- **No `VIRTIO_NET_F_SPEED` define**: this driver does not
  negotiate SPEED, and the value was not guessed without a
  verifiable source in-lane. Add it (with the negotiated read
  path) when speed reporting lands.
- CTRL_VQ is defined (public numbering) but **not negotiated**
  (no control virtqueue in this two-queue driver).

MMIO access choice (headers read first): `linux/pci.h` declares
**no BAR-mapping API** (identity skeleton: vendor/device/class
only), so virtio.h provides volatile typed accessors
(`virtio_cfg_read8/16/32`, `virtio_cfg_write8/16/32`) over a
capability-window base pointer, plus the two parent-required
definitions below. Preconditions documented in the header:
spec-aligned offsets (true for every field touched) and
x86_64 little-endian == virtio little-endian (no KPI endian
helpers exist yet).

---

## 3. Shim-by-shim status (stub delta: 16 → 3 + 2 definitions)

The skeleton's 16 `TODO(oracle)` hw-shim functions are **all now
real bodies**. Remaining gaps are named missing primitives, not
driver stubs:

| Shim function | Before | Now | Missing primitive / notes |
|---|---|---|---|
| `vnet_hw_attach` | `-EOPNOTSUPP` | **real** | resolves caps via `kpi_virtio_capability_base` (parent def, below) |
| `vnet_hw_set_status` / `get_status` | stub | **real** | common-cfg volatile access |
| `vnet_hw_read_features` / `write_features` | stub | **real** | feature-select sequencing |
| `vnet_hw_read_mac` / `read_mtu` | stub | **real** | device-cfg window (+ new `read_link_status` for negotiated STATUS) |
| `vnet_hw_queue_setup` | stub | **real** | select→size→coherent rings→programme addrs→latch doorbell; pow2/nonzero validated |
| `vnet_hw_queue_enable` / `disable` | stub | **real** | `queue_enable` 1/0 (0 = spec queue reset; stop relies on it) |
| `vnet_hw_submit_rx` | stub | **real**(signature changed to slot-index) | posts bounce-pool descriptor by slot |
| `vnet_hw_submit_tx` | stub | **real** | flattens chain into coherent TX bounce, 1 descriptor |
| `vnet_hw_notify` | stub | **real** | writes queue index to its doorbell |
| `vnet_hw_poll_rx` / `poll_tx` | stub | **real** | shared used-ring harvest; `-EAGAIN` when drained |
| `vnet_hw_irq_ready` | stub | **real** | ISR read (acks) or non-consuming used-ring peek |
| `vnet_hw_netdev_of` (17th, remove path) | always NULL | **real** | driver-local pdev map (no drvdata in pci.h — see below) |

Driver-level changes that rode along: `open()` registers
`virtio_net_hardirq` via `request_irq` (vector from hw; 0 →
visible poll-only warning, never faked); hardirq acks + queues
`poll_work` on `system_wq` (`vnet_poll_work_fn`, requeues while
budget consumed); `stop()` quiesces in order (running=0 →
queue_disable → `free_irq` → `flush_work` → consume TX →
release RX → status) — the old TX-in-flight `-EOPNOTSUPP` refusal
is gone (queue reset quiesces the device first, per spec);
probe records link status (STATUS negotiated) and `dev->irq`.

**Remaining stubs — 3 code sites + 2 parent definitions:**

1. **Legacy transport** — probe returns `-EOPNOTSUPP` for
   transitional device 0x1000 (`TODO(transport): legacy transport`).
   Missing: legacy queue_pfn programming path (deliberate
   non-goal of virtio.h).
2. **RX stack handoff** — completed frames are bounce-copied,
   header-stripped, counted `rx_dropped`, freed
   (`TODO(transport)` in poll). Missing: `netif_receive_*` in
   `netdevice.h` (frozen mirror-lane spec — read-only for this
   lane) + kernel-side dispatch to smoltcp.
3. **Carrier signalling** — link status is read/logged/stored at
   probe only (`TODO(transport)`). Missing: `netif_carrier_on/off`
   in `netdevice.h`.
4. **`kpi_virtio_capability_base`** (parent definition, §4 step 4)
   — driver code is complete; link-loud until defined.
5. **`kpi_virtio_irq_vector`** (parent definition, §4 step 4) —
   returns 0 until the parent programmes MSI-X/IOAPIC; driver
   degrades to poll-only in that case.

Not stubs (named future work, no `-EOPNOTSUPP` emitted):
multiqueue/control-virtqueue (not negotiated), NAPI type (poll is
scheduled via the real system workqueue interim), KPI endian
helpers (x86_64 LE assumption documented), SPEED feature (see §2).

DMA decision (was deferred in the skeleton): the kernel DMA
implementation rejects heap pointers in `dma_map_single`
(HHDM-only), and skbs are heap allocations — so payloads bounce
through coherent buffers owned by the shim (RX: `VNET_RX_BUFS` ×
2 KiB pool, one slot per driver slot; TX: one 2 KiB buffer,
header+payload flattened to a single descriptor, mirroring the
Rust driver's single-tx-buffer shape). An HHDM-backed skb
allocator would retire the bounce later; parent-side choice.

---

## 4. Parent integration steps (in order)

1. **mod line**: apply Patch 1 (`pub mod irq;` in
   `crates/kernel/src/linuxkpi/mod.rs`). This lane deliberately
   did not add it.
2. **IDT hook**: apply Patch 2 (§1) in
   `crates/kernel/src/interrupts.rs`. One call inside the
   `Lazy<Idt>` initializer; nothing else in that file changes.
3. **Anchors**: apply Patch 3 (§1) in
   `crates/kernel/src/linuxkpi/anchors.rs` (`request_irq`/
   `free_irq`, count 45 → 47 as drafted — recheck the actual
   count, sibling lanes may have moved it).
4. **Transport definitions** (new kernel-side code, parent-owned
   lane; suggested home `crates/kernel/src/linuxkpi/pci.rs` or the
   PCI module — parent's call):
   - Grow `struct pci_dev` (header `linux/pci.h` + its Rust
     mirror) with addressing state (bus/dev/fn or a BDF word) —
     the skeleton carries only vendor/device/class, so no
     capability walk can key on it today. The PCI registration
     core (parent) records it at probe.
   - `kpi_virtio_capability_base(pdev, cap_type, mult_out)`:
     walk the vendor-capability list (capability id 0x09) of the
     device, match `cfg_type == cap_type`, map the BAR window
     (primitives exist kernel-side: `PciAddress::map_bar` +
     capability reads in `arch/x86_64/pci.rs`; the virtio cap walk
     currently private in `drivers/virtio/mod.rs` `find_cap` is
     the model — generalise/export it rather than duplicating).
     Return NULL when absent; for NOTIFY_CFG store the
     multiplier (0/short-cap fallback is the kernel side's call;
     driver treats 0 as 4).
   - `kpi_virtio_irq_vector(pdev)`: assign a vector from the
     irq.rs pool (0x50..=0x57) and programme delivery — MSI-X
     table entry (model: xHCI MSI-X setup in
     `drivers/usb/xhci.rs`) or `ioapic_route_irq` for a legacy
     line. Return 0 when no vector is routable (driver goes
     poll-only).
   - Anchor both new definitions in `anchors.rs` in the same
     change (count +2 more), signatures per `virtio.h`.
5. **Build + symbol check** (parent; this lane ran neither cargo
   nor QEMU):
   ```
   cargo run -p tools -- build          # via the tools crate, serial
   nm <kernel ELF> | grep -E 'request_irq|free_irq|kpi_virtio_(capability_base|irq_vector)|virtio_net_driver_init'
   ```
   Expect: `request_irq`/`free_irq` retained via anchors;
   `kpi_virtio_*` present once step 4 lands (undefined-symbol
   link errors naming them before that are the designed
   link-loud behaviour, not a regression); `virtio_net_driver_init`
   retention/call wiring is the pre-existing parent item in
   `oracle/README.md`.
6. **Runtime check** (parent, when transport + a routable vector
   exist): boot with the oracle driver called from init; expect
   probe → open (IRQ registered, no poll-only warning) → frame
   TX/RX counters moving (RX still counted as dropped until the
   `netif_receive` handoff in §3.2 lands — that counter is the
   tell that the bounce/poll path ran).

### Ownership respected (for the parent's diff review)

Touched by this lane, and only these:
`crates/kernel/src/linuxkpi/irq.rs` (new),
`crates/linuxkpi/include/linux/virtio.h` (new),
`crates/linuxkpi/oracle/virtio_net.c` (edited),
`crates/linuxkpi/oracle/TRANSPORT.md` (new, this file).
Scratch verification files lived under
`/tmp/opencode/bg-agent-kpi-transport/`.
