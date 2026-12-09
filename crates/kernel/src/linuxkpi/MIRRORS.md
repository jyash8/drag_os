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
