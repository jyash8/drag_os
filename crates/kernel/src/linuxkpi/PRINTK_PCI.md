# LinuxKPI printk C backend + PCI driver registry — contract note

Scope: the C-visible `printk` backend appended to `hooks.rs`, and
`pci.rs` (`pci_register_driver` / `pci_unregister_driver`). This file is
this slice's report doc; it is not wired into any index. Parent-owned
integration steps are listed verbatim at the end.

Headers matched (read first, signatures checked against them):

- `crates/linuxkpi/include/linux/kernel.h` — `int printk(const char *fmt, ...);`
  plus the `KERN_*` (`"<0>"`..`"<7>"`) level prefixes.
- `crates/linuxkpi/include/linux/pci.h` — `struct pci_dev`,
  `struct pci_device_id`, `struct pci_driver`,
  `int pci_register_driver(struct pci_driver *driver);`,
  `void pci_unregister_driver(struct pci_driver *driver);`

## printk (`hooks.rs`, appended section)

Sink: formatted output is forwarded in **one** call to the existing
`kpi_print(level, bytes, len)` hook, i.e. to `crate::dprint!` —
QEMU isa-debugcon `0x402` → `uefi_debug.log`. Per AGENTS.md §0a this
does **not** reach COM1/serial, so no test assertion may rely on printk
output being harness-visible. No newline is added; the caller's `\n`
(for example `printk(KERN_ERR "...\n")`, as in the virtio-net oracle)
is forwarded verbatim, as are any embedded NUL bytes produced by `%c`.

Buffering: all formatting happens in a fixed 1024-byte stack buffer
(`PrintkOut`). No heap allocation, no KPI-kernel locks taken by this
code (the only lock in the path is `kpi_print`'s pre-existing debugcon
leaf lock). At most 1023 content bytes are stored (one byte is reserved
for the terminating NUL, placed after the stored content); further
output bytes are counted but dropped. 1 KiB of stack is acceptable
against the 16 KiB per-CPU syscall stack (AGENTS.md §16.8); a caller on
a smaller/deeper kernel stack must budget for it.

Level prefix: a leading `<n>` (`n` = `0`..`7`, the `KERN_*` macros) at
byte 0 of the format string is consumed as the level passed to
`kpi_print` (so output is tagged `[kpi:<n>:<NAME>]` by `kpi_print`) and
is excluded from both the emitted text and the returned length. Without
a valid prefix the level defaults to 6 (INFO, the linuxkpi crate's
`LOG_INFO`). `<8>`, `<x>`, a prefix not at byte 0, etc. are ordinary
literal text at the default level.

### Supported conversions

| Format | Vararg read as | Output |
|---|---|---|
| `%d`, `%i` | `c_int` (`int`) | signed decimal |
| `%u` | `u32` (`unsigned int`) | unsigned decimal |
| `%ld`, `%li` | `i64` (`long`, LP64) | signed decimal |
| `%lu` | `u64` (`unsigned long`, LP64) | unsigned decimal |
| `%x` | `u32` | hex, lower case, no `0x`, no leading zeros (`0` → `0`) |
| `%X` | `u32` | hex, upper case, no `0x`, no leading zeros |
| `%lx` | `u64` | hex, lower case, no `0x`, no leading zeros |
| `%lX` | `u64` | hex, upper case — accepted superset of the required list |
| `%s` | `*const c_char` | bytes up to NUL; NULL → `(null)` |
| `%c` | `c_int` (`int`, promoted) | low byte only (`value as u8`), counts as 1 byte even if 0 |
| `%p` | `*const c_void` | hex, lower case, no `0x`, no leading zeros; NULL → `(null)` |
| `%%` | — (no arg) | literal `%` |

NULL handling choice: neither DragOS header states a NULL rule for
`%s`/`%p`. Both print `(null)`, following the upstream Linux kernel
`vsnprintf` convention, so Linux-ported drivers observe identical text.
For `%p` this is a deliberate choice documented here (a bare `0` would
also have been defensible; it was not chosen).

### Unsupported conversions — literal, no argument consumed

Anything not in the table above is an *unknown conversion*: `%` plus
the following character is copied to the output verbatim and **no**
vararg is consumed. Consequences, precisely:

- `%5d`, `%-10s`, `%.3d` (width/precision/flags) print literally
  (`%5`, then `d`/`s` as ordinary text) and consume nothing.
- `%f`/`%e`/`%g` (floating point), `%n` (never honoured — no
  write-through-format-string path), `%lld`/`%llu`/`%llx`, `%zu`,
  `%hhd`, `%jd`, `%p` extensions such as `%pI4`, and positional `arg$`
  forms all print literally per the rule above (`%ll` → `%l` literal
  then `l` as text, etc.).
- `%l` not followed by `d i u x X` (including `%l` at end of string):
  emits `%l` literally, consumes nothing; the next byte is then
  processed as ordinary format text.
- A lone trailing `%` (format string ends immediately after it) emits
  a single literal `%`.

Callers must therefore not pass varargs for unsupported conversions
(they would be misaligned for any later supported conversion — the
same hazard as a truncated C `printf`, and un-detectable here).

### Return value and edge cases

- Returns the would-be length of the formatted output: every byte the
  untruncated output would contain, excluding the terminating NUL and
  excluding a consumed `<n>` level prefix, clamped to `c_int::MAX`.
  On truncation the return value still reports the full length, not
  the stored length — callers that care can compare against their
  expected length, but the surplus bytes are gone.
- `fmt == NULL`: emits nothing (no `kpi_print` call) and returns 0.
  Upstream Linux would BUG on this; the divergence is deliberate —
  the print path must never panic recursively (same policy as
  `kpi_print`'s own NULL handling).
- Empty format (or format containing only a level prefix): no
  `kpi_print` call is made; returns 0.
- `%s` strings and the format string are copied byte-wise; non-UTF-8
  bytes are forwarded as-is and `kpi_print` applies its existing
  valid-prefix-plus-omission-note handling.

Caller contract (standard C variadic): `fmt` is a valid NUL-terminated
string for the call, and the arguments match the supported conversions
in count and type. Each `VaList::next_arg` read carries its own `// SAFETY:`
comment in `hooks.rs`.

## PCI registry (`pci.rs`)

`pci_register_driver` / `pci_unregister_driver` match `pci.h` exactly.
Rust mirrors are pinned by `const` layout asserts against **this**
header (the header itself warns its skeleton is not upstream-Linux
layout-compatible):

- `PciDev` (`unsigned short vendor`, `unsigned short device`,
  `unsigned int class_code`): size 8, align 4, offsets 0/2/4.
- `PciDeviceId` (five `unsigned int`, then `unsigned long`: LP64
  `usize` at offset 24): size 32, align 8, offsets 0/4/8/12/16/24.
- `PciDriver` (`const char *`, `const struct pci_device_id *`, probe,
  remove): size 32, align 8, offsets 0/8/16/24. Probe/remove are
  `Option<extern "C" fn(...)>` (asserted pointer-sized), `None` = NULL
  in C. Exact callback types:
  `extern "C" fn(*mut PciDev, *const PciDeviceId) -> c_int` and
  `extern "C" fn(*mut PciDev)` (aliases `PciProbeFn`/`PciRemoveFn`).

Registry: `static PCI_DRIVERS: SpinLock<Vec<PciDriverEntry>>` (named
`KPI_PCI`), capacity 16, each entry holding the `*mut PciDriver` plus
the `name` pointer snapshot read from the struct at registration time.
No other state is kept; in particular there is no drvdata storage (see
below) and no device list.

Semantics (header is silent on most of these; choices pinned here):

| Case | Result |
|---|---|
| register NULL | `-EINVAL` (-22), nothing stored |
| register same pointer twice | `-EEXIST` (-17), existing entry untouched |
| register distinct pointer reusing a `name` | 0 — name uniqueness NOT enforced (recorded for diagnostics/future matching only) |
| register when 16 already held | `-ENOMEM` (-12) — errno channel exists, so no panic; see `pci.rs` docs for the Vec-growth allocation-failure caveat |
| register success | 0, entry appended |
| unregister NULL | panic (void return: no error channel; same policy as `netdevice.rs`/`dma.rs` void entry points) |
| unregister not-registered pointer | panic, as above |
| unregister success | entry removed; no callback invoked |

Errno numbers/`-EINVAL`/`-EEXIST` spellings are copied from
`netdevice.rs`'s pinned constants. The header promises only "0 or a
negative errno" for registration, so all of the above are compatible
with it.

Probe dispatch — none, deliberately: this tree has no PCI enumeration,
so there is nothing to match `id_table` against and no `probe` (or
`remove`) callback is ever called. Future parent work: a PCI core that
enumerates devices, then for each device finds a registered driver
whose `id_table` matches (every non-`PCI_ANY_ID` field equal), and
calls `probe`. That loop must copy candidate entries out from under
`PCI_DRIVERS` and drop the lock *before* invoking driver code —
`PCI_DRIVERS` is a leaf spinlock (AGENTS.md §1: taken standalone, never
while holding `SCHEDULER`/`CPUS[k]`/wait queues/`process.lock()`/
`FRAME_ALLOCATOR`/`mm_lock`, never across a callback), and a driver
that (un)registers from inside its own probe would otherwise
self-deadlock.

Drvdata accessors — none, deliberately: `pci.h` states drvdata helpers
are "deliberately not declared yet", and its `struct pci_dev` has no
drvdata field. No `pci_set_drvdata`/`pci_get_drvdata` is defined here;
adding side storage without a declared signature to match would only
have to be undone when the header grows the field (future parent work).

## Parent integration steps (verbatim)

This slice intentionally did not touch `lib.rs`, `mod.rs`, or
`anchors.rs`. To land:

1. **`crates/kernel/src/lib.rs`** — add the variadic gate next to the
   existing feature line (line 3), i.e. add this line:

   ```rust
   #![feature(c_variadic)]
   ```

   Without the gate (on toolchains where `c_variadic` is still
   unstable) `hooks.rs`'s `printk` definition does not compile. (No
   other `lib.rs` change is needed: `pub mod linuxkpi;` already exists.)
   Toolchain note: on the currently installed nightly `c_variadic` is
   stable (since 1.99), so the line draws a harmless
   `stable_features` *warning*, not an error — and the VaList read API
   on that toolchain is `next_arg()` (used in `hooks.rs`), not the old
   `arg()`. Keep the line until the toolchain pin makes it redundant.

2. **`crates/kernel/src/linuxkpi/mod.rs`** — add `pub mod pci;` to the
   module list (alphabetically after `pub mod netdevice;`):

   ```rust
   pub mod pci;
   ```

3. **`crates/kernel/src/linuxkpi/anchors.rs`** — symbol retention for
   the three new C entry points, in the existing style:

   a. In the hooks section of `KPI_ANCHORS`, after the
      `mutex_trylock` entry, add:

      ```rust
      (super::hooks::printk as unsafe extern "C" fn(*const c_char, ...)) as *const (),
      ```

   b. Add an import among the sibling-type imports at the top
      (`use super::pci::PciDriver;`) and, before the closing `]);` of
      `KPI_ANCHORS`, add:

      ```rust
      // --- pci.rs (include/linux/pci.h)
      (super::pci::pci_register_driver as extern "C" fn(*mut PciDriver) -> c_int) as *const (),
      (super::pci::pci_unregister_driver as extern "C" fn(*mut PciDriver)) as *const (),
      ```

   c. Bump the count: `KPI_ANCHOR_COUNT` 45 → **48** (43 → 46 anchored
      functions, +2 statics unchanged), updating the doc comment above
      it to match. Optionally update the module doc's module list to
      mention `pci`.

   Exact signatures being anchored, for reference without re-reading:

   ```rust
   pub unsafe extern "C" fn printk(fmt: *const c_char, ap: core::ffi::VaList) -> c_int
   pub extern "C" fn pci_register_driver(driver: *mut PciDriver) -> c_int
   pub extern "C" fn pci_unregister_driver(driver: *mut PciDriver)
   ```

   with `PciDriver` the `#[repr(C)]` mirror in `pci.rs`
   (`name: *const c_char`, `id_table: *const PciDeviceId`,
   `probe: Option<PciProbeFn>`, `remove: Option<PciRemoveFn>`).

4. **Verification the parent should run** (this slice was rustfmt-only
   by instruction — no cargo/QEMU): the normal kernel build gate
   (`cargo run -p tools -- build-kernel`), plus an `nm` check that
   `printk`, `pci_register_driver`, and `pci_unregister_driver` survive
   linking (the anchors are what guarantee this), and — if a C driver
   is linked against them — a boot-log check that output lands in
   `uefi_debug.log` (debugcon), not on COM1.
