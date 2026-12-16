# LinuxKPI netdevice/skbuff Rust mirrors — oracle-slice growth report

Scope: `crates/kernel/src/linuxkpi/netdevice.rs` grown to match the
current on-disk C headers
(`crates/linuxkpi/include/linux/netdevice.h`,
`crates/linuxkpi/include/linux/skbuff.h`).
No other file was changed by this slice (see "Parent integration").

Offsets below were verified against the C headers with the host C
compiler (`offsetof`/`sizeof`/`_Alignof` over both headers) and
against the Rust mirrors with a standalone `rustc` replica of the
const asserts. No cargo/QEMU build was run in this lane; the kernel
build is the parent's step 1 below.

## `struct net_device` → `NetDevice` (72 → 96 bytes, align 8)

Existing fields and offsets are unchanged; the four oracle fields
are appended after `dev`.

| Field | C type | C offset / size | Rust field / type | Rust offset / size |
|---|---|---|---|---|
| `name` | `char[IFNAMSIZ]` (16) | 0 / 16 | `name: [u8; 16]` | 0 / 16 |
| `dev_addr` | `unsigned char[6]` | 16 / 6 (+2 pad) | `dev_addr: [u8; 6]` | 16 / 6 |
| `irq` | `unsigned int` | 24 / 4 (+4 pad) | `irq: u32` | 24 / 4 |
| `mem_start` | `unsigned long` | 32 / 8 | `mem_start: u64` | 32 / 8 |
| `mem_end` | `unsigned long` | 40 / 8 | `mem_end: u64` | 40 / 8 |
| `ioport_start` | `unsigned long` | 48 / 8 | `ioport_start: u64` | 48 / 8 |
| `ioport_end` | `unsigned long` | 56 / 8 | `ioport_end: u64` | 56 / 8 |
| `dev` | `struct device *` | 64 / 8 | `dev: *mut c_void` | 64 / 8 |
| `netdev_ops` | `const struct net_device_ops *` | **72 / 8** | `netdev_ops: *const c_void` (opaque) | **72 / 8** |
| `mtu` | `unsigned int` | **80 / 4** | `mtu: u32` | **80 / 4** |
| `flags` | `unsigned int` | **84 / 4** | `flags: u32` | **84 / 4** |
| `tx_queue` | `struct netdev_queue` (embedded) | **88 / 4** (+4 tail pad) | `tx_queue: NetdevQueue` (embedded) | **88 / 4** |
| — | whole struct | **96 / align 8** | `NetDevice` | **96 / align 8** |

### `struct netdev_queue` → `NetdevQueue` (new mirror, 4 bytes, align 4)

| Field | C type | C offset / size | Rust field / type | Rust offset / size |
|---|---|---|---|---|
| `stopped` | `unsigned int` | 0 / 4 | `stopped: u32` | 0 / 4 |

Deviation note (header wins over the task summary): `tx_queue` is
*not* a pointer in the current header — it is a `struct
netdev_queue` embedded in `net_device`, and the header inlines
`netif_stop_queue`/`netif_wake_queue`/`netif_queue_stopped` write
`dev->tx_queue.stopped` (a `u32` at offset 88). Mirroring it as
`*const c_void` would coincidentally keep the parent size at 96 but
misrepresent those accesses, so it is mirrored as the embedded
4-byte struct. Total size and offsets are identical either way;
the embedded form is the faithful one.

## `struct sk_buff` → `Skb` (16 → 32 bytes, align 8)

| Field | C type | C offset / size | Rust field / type | Rust offset / size |
|---|---|---|---|---|
| `data` | `unsigned char *` | 0 / 8 | `data: *mut u8` | 0 / 8 |
| `len` | `unsigned int` | 8 / 4 (+4 pad) | `len: u32` | 8 / 4 |
| `head` | `unsigned char *` | **16 / 8** | `head: *mut u8` | **16 / 8** |
| `cap` | `unsigned int` | **24 / 4** (+4 tail pad) | `cap: u32` | **24 / 4** |
| — | whole struct | **32 / align 8** | `Skb` | **32 / align 8** |

All sizes, alignments, and every field offset above are pinned by
`const` asserts in `netdevice.rs` (including the pre-existing
fields, unchanged).

## Allocator changes

- `alloc_etherdev`: no code-path change needed — it already
  allocates one `alloc_zeroed` block of
  `size_of::<NetDevice>() + sizeof_priv`, so the block (and the
  `netdev_priv()` offset, now **+96** per the C `sizeof`) grows
  automatically. The zeroing now covers the new fields:
  `netdev_ops == NULL`, `mtu == 0`, `flags == 0`,
  `tx_queue.stopped == 0`. No other defaults are invented;
  `register_netdev` does not set or validate these fields (the
  driver sets `netdev_ops`/`mtu`/`flags` before registration, as
  in Linux). Documented in the `alloc_etherdev` doc comment and
  the module docs. Registry `total_size` bookkeeping is unchanged
  and now records the 96-based total for `free_netdev`.
- `skb_alloc_impl` (behind `alloc_skb`/`dev_alloc_skb`): the
  single-block layout is unchanged in form —
  `size_of::<Skb>()` (now 32) + `size` bytes — but the packet
  buffer now starts at `base + 32`, and the init block now also
  writes, under its `// SAFETY:` comment:
  - `head = buffer start` (same pointer as `data`), and
  - `cap = size` (the allocation total minus the `Skb` header),
  
  so the skbuff.h invariant `head <= data` and `head + cap`
  bounds the packet buffer holds from allocation, `len` still
  starts at 0, and the header helpers now work as intended on
  these skbs (`skb_headroom == 0`, `skb_tailroom == size`
  initially; `skb_pull` increases headroom, `skb_put` is bounded
  by tailroom instead of failing closed on a NULL `head`).
  `kfree_skb`/`consume_skb` are unchanged (the registry
  reconstructs the layout from the recorded total).
- `register_netdev`/`unregister_netdev`/`lookup_registered`/
  `free_netdev`: unchanged. In particular registration still
  records identity only — it never reads or writes `netdev_ops`,
  `mtu`, `flags`, or `tx_queue`.

## Not mirrored (deliberately opaque or absent)

- `struct net_device_ops` (C: 32 bytes, align 8; function
  pointers `ndo_open`@0, `ndo_stop`@8, `ndo_start_xmit`@16,
  `ndo_get_stats64`@24): **only the pointer storage** exists in
  the mirror, as `*const c_void` (same opaque style as the
  pre-existing `dev` field). There is no Rust vtable mirror and
  no dispatch/signature pinning — a future dispatch slice should
  decide whether to mirror it as typed
  `Option<extern "C" fn(...)>` fields (the toolchain for that
  exists, cf. `TimerCallback` in `timer.rs`) and pin its offsets
  the same way.
- `struct rtnl_link_stats64` (C: 80 bytes, align 8; ten `u64`
  counters at offsets 0, 8, …, 72): not mirrored. Nothing on the
  Rust side references it (it is reachable only through the opaque
  `netdev_ops` vtable's `ndo_get_stats64`), and no kernel code
  fills it. Mirror it alongside any future ops dispatch.
- `struct device` (the `dev` field) and `struct net_device`
  self-reference inside the ops signatures: pre-existing opaque
  `c_void` handling, unchanged.
- `IFF_UP`/`IFF_RUNNING` and `NETDEV_TX_OK`/`NETDEV_TX_BUSY`: C
  header macros only. The `flags` storage exists, but no Rust
  code defines, sets, or reads these bits yet, and there is no
  xmit dispatch to return `NETDEV_TX_*` from.
- `NET_SKB_PAD` headroom reservation in `dev_alloc_skb`: still
  not reserved (`head == data` at allocation). Pre-existing
  documented divergence, unchanged. `gfp` flags remain accepted
  and ignored, also unchanged.

## Parent integration steps

1. **Build the kernel** (parent lane): `cargo run -p tools --
   build-kernel`. The updated const asserts (96/32 sizes, all
   field offsets, `NetdevQueue` 4/4) are the compile gate.
2. **Anchors unaffected — verified by inspection, no edit
   needed.** `anchors.rs` uses only the type names `NetDevice`/
   `Skb` (import at its line 71, still valid — both names and
   module paths are unchanged) and the eight `netdevice.rs`
   function signatures, none of which changed (they pass/return
   pointers to the structs). No new `#[unsafe(no_mangle)]` item
   was added (`NetdevQueue` is a plain type), so
   `KPI_ANCHOR_COUNT` and the anchor table need no change. The
   parent `nm` retention spot-check for `alloc_etherdev`,
   `alloc_skb`, etc. should be unaffected.
3. **Other mirror consumers — none found.** Searched `crates/`
   for `NetDevice`/`Skb`/`netdev_ops`/`tx_queue` outside
   `netdevice.rs`: only `anchors.rs` (above) and prose mentions
   in the linuxkpi `README.md`. Nothing constructs a `NetDevice`
   or `Skb` by struct literal (allocation is `alloc_zeroed` +
   field writes), so the added fields break no construction
   site. (Read-only grep at time of writing; concurrent sibling
   work may have added consumers since — re-grep is cheap.)
4. **ABI bump consequence:** any driver object compiled against
   the *old* headers (72-byte `net_device`, priv at +72; 16-byte
   `sk_buff`) is incompatible with this kernel and must be
   rebuilt against the current headers (96 / +96; 32). There is
   no compat shim, by design of the pinned-assert approach.
5. **Docs owned by others:** update the linuxkpi `README.md`
   oracle section ("parent mirror update" item) and `STATUS.md`
   from their owning lanes; this slice intentionally did not
   touch either.
6. **Optional follow-up (not this slice):** if the parent wants
   the C↔Rust offset agreement machine-checked rather than
   manually verified, turn the scratch C `offsetof` program used
   here into a small parent-owned check script next to
   `scripts/verify-drm-pins.sh`. The Rust side is already pinned
   by const asserts; only the C side of the comparison is
   currently manual.

## Verification performed in this lane

- `rustfmt --edition 2024 --check
  crates/kernel/src/linuxkpi/netdevice.rs` — clean (exit 0).
- C side: small program including both headers, printing
  `sizeof`/`offsetof` for every field above — matched the table
  (run from scratch under `/tmp/opencode/bg-agent-kpi-mirrors/`).
- Rust side: standalone `rustc --edition 2024` replica of the
  three structs + const asserts — passed (96/32).
- Not run (outside this lane's rules): cargo build, kernel boot,
  QEMU tests. Parent step 1 is the real gate.

## Gfx/net extension (2026-12-14): receive-path fields + NAPI mirror

Second growth of the same mirrors, same method (C `offsetof`/`sizeof`
checked with the host compiler; Rust const asserts are the compile
gate):

| C struct | old | new | appended fields |
|---|---|---|---|
| `struct sk_buff` (`Skb`) | 32 / align 8 | **40 / align 8** | `protocol` (`unsigned short`) @28, `dev` (`struct net_device *`) @32 |
| `struct net_device` (`NetDevice`) | 96 / align 8 | **96 / align 8** | `carrier` (`unsigned int`) @92 — fills the old tail padding, so the size does not change |
| `struct napi_struct` (`napi::NapiStruct`, new) | — | **40 / align 8** | `dev`@0, `poll`@8, `weight`@16, `state`@20, `work` (`struct work_struct`) @24 |
| `struct kref` (`kref::Kref`, new) | — | **4 / align 4** | `refcount`@0 (stored as `AtomicU32`; C is `unsigned int`) |
| `struct idr` (`idr::Idr`, new) | — | **8 / align 8** | opaque state pointer @0 (C header: `void *idr_state`) |

All existing offsets are unchanged. `skb_alloc_impl` still zeroes the
block, so `protocol == 0` / `dev == NULL` at allocation; only
`eth_type_trans` writes them. `alloc_etherdev` still allocates
`sizeof(NetDevice) + sizeof_priv`, so `netdev_priv()` is unchanged at
+96. NAPI/kref/idr layouts are asserted in their own modules
(`napi.rs`, `kref.rs`, `idr.rs`).

## KPI e1000 phase 1 (2026-12-15): net_device/sk_buff/pci_dev growth

Third growth of the same mirrors, driven by the unmodified Linux v6.12
e1000 driver (`crates/kernel/src/linuxkpi/e1000/linux-src/`). C layout
numbers were checked with `_Static_assert(offsetof/sizeof)` against the
preview headers (`artifacts/kpi-e1000-p1/layout-check.c`, compiles
clean); the Rust const asserts are the compile gate.

| C struct | old | new | appended fields |
|---|---|---|---|
| `struct net_device` (`NetDevice`) | 96 / align 8 | **384 / align 8** | `stats`@96 (184), `features`@280, `hw_features`@288, `vlan_features`@296, `priv_flags`@304, `ethtool_ops`@312, `addr_len`@320, `watchdog_timeo`@324, `min_mtu`@328, `max_mtu`@332, `uc`@336, `mc`@360 |
| `struct sk_buff` (`Skb`) | 40 / align 8 | **56 / align 8** | `ip_summed`@40, `no_fcs`@41, `csum_start`@42, `csum_offset`@44, `data_len`@48, `truesize`@52 |
| `struct pci_dev` (`pci::PciDev`) | 12 / align 4 | **64 / align 8** | `dev` (`struct device`, embedded)@16, `irq`@48, `revision`@52, `subsystem_vendor`@54, `subsystem_device`@56 |
| `struct pci_driver` (`pci::PciDriver`) | 32 / align 8 | **64 / align 8** | `driver` (`struct device_driver`)@32, `shutdown`@48, `err_handler`@56 |
| `struct device` (`pci::Device`, new) | — | **32 / align 8** | `init_name`@0, `parent`@8, `driver_data`@16, `power`@24 (`struct dev_pm_info`, 2 bytes) |
| `struct device_driver` (`pci::DeviceDriver`, new) | — | **16 / align 8** | `name`@0, `pm`@8 |

All existing offsets are unchanged (append-only). `NetDeviceStats` is
field-for-field Linux v6.12 order (23 × `usize`; Linux types each as a
union of `unsigned long`/`atomic_long_t`, both 8 bytes on x86_64).
`netdev_hw_addr_list` is the subset `{list, count}` (Linux also keeps an
rb tree). `no_fcs` is Linux's 1-bit flag flattened to a byte (the KPI
does not reproduce Linux bitfield packing; layout is unpinned).

Allocator/registry consequences:

- `alloc_etherdev`: still one `alloc_zeroed` block of
  `size_of::<NetDevice>() + sizeof_priv`, so `netdev_priv()` moves to
  **+384** in both C and Rust. It now also self-links `uc.list` and
  `mc.list` (empty lists): the C `netdev_for_each_uc_addr`/
  `netdev_for_each_mc_addr` macros call `list_for_each_entry`, which
  dereferences `head->next`, so a zeroed head would fault on the first
  iteration.
- `skb_alloc_impl`: `alloc_zeroed` covers the new fields
  (`ip_summed == CHECKSUM_NONE`, `no_fcs == 0`, `data_len == 0`, ...);
  no extra writes needed.
- `probe_registered_drivers` (`pci.rs`): the `PciDev` is now built with
  the embedded `struct device` named `0000:bb:dd.f` (leaked once per
  probe; `pci_name()` returns it), `irq` from
  the new `irq::alloc_irq_vector()` pool allocator (0 when exhausted;
  returned on the no-claim path), `revision`/`subsystem_*` read from PCI
  config space (0x08 / 0x2C). `parent`/`power.can_wakeup` stay unset
  until the device model fills them from the PCI bridge/PM capability.
- `register_netdev` (`netdevice.rs`): mirrors `pdev->irq` into
  `netdev->irq` through the embedded device object
  (`pci_dev_from_device`, the `to_pci_dev` container_of contract) -
  e1000 never assigns `netdev->irq` itself, but the KPI IRQ routing
  reads it.
- `struct net_device_ops` (`NetdevOps`): **deliberate prefix mirror**.
  C is now 112 bytes (14 pointers); Rust models only the first four
  callbacks the kernel dispatchers call. Rust never reads past
  `ndo_get_stats64`, so the prefix view is safe; a dispatcher for an
  appended callback requires growing the mirror and every Rust-side
  vtable initialiser (e.g. `drivers/wifi/mod.rs`) in lockstep.
- `struct ethtool_ops` stays opaque (`*const c_void`), as before.

## KPI e1000 phase 3 (2026-12-15): link-completeness mirrors

Fourth growth, from making the unmodified e1000 objects link against the
KPI (every symbol they reference now has a kernel-side definition or a
documented no-op). The Rust const asserts in each module are the compile
gate; the C side is checked by `artifacts/e1000-kpi/compile-check.sh` and
the adapter's `_Static_assert`.

| C struct | old | new | change |
|---|---|---|---|
| `struct napi_struct` (`napi::NapiStruct`) | 40 / align 8 | **48 / align 8** | `skb` (`struct sk_buff *`, kernel-owned frag chain for `napi_get_frags`) @40; C header (`crates/linuxkpi/include/linux/netdevice.h`) grew the same field |
| `struct skb_shared_info` (`netdevice::SkbSharedInfo`, new) | — | **296 / align 8** | trailer at `skb_end_pointer()`: `flags`@0, `meta_len`@1, `nr_frags`@2, `tx_flags`@3, `gso_size`@4, `gso_segs`@6, `frag_list`@8, `gso_type`@16, `frags`@24 (17 × `SkbFrag` 16 bytes); adapter header pins the same total with `_Static_assert` |
| `skb_frag_t` (`netdevice::SkbFrag`, new) | — | **16 / align 8** | `page`@0, `len`@8, `offset`@12 |
| `struct page` (`mm::Page`, new; opaque to C) | — | **16 / align 8** | `phys: u64`@0, `refcount: AtomicU32`@8 - kernel-owned representation of the opaque C type |
| `struct delayed_work` (`workqueue::DelayedWork`, new) | — | **64 / align 8** | `work`@0, `timer`@16, `wq`@48, `cpu`@56 (adapter header layout); the timer's `data` word carries the owner pointer |

Allocator consequences:

- `skb_alloc_impl` now reserves `size_of::<SkbSharedInfo>()` (296) after
  the `size`-byte data area: `cap` stays the data size and the trailer is
  addressable at `head + cap`, exactly Linux's `skb_end_pointer()`
  model. Every skb allocation grows by 296 bytes.
- `netdev_alloc_frag` is a KPI-kmalloc allocation and `skb_free_frag` its
  `kfree`; `napi_build_skb` now has Linux's `build_skb` shape: the skb
  header is a standalone block whose `head` points at the frag (the
  shared-info trailer lives at the frag's `skb_end_pointer()`), and
  `kfree_skb` releases the frag through `skb_free_frag` (Linux's
  `head_frag`/`skb_free_head` rule). The skb registry records which
  backing shape each live skb has.
