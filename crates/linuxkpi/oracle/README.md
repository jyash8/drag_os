# `crates/linuxkpi/oracle/` — C driver (oracle) contract

This directory holds top-level C driver sources compiled into the
`linuxkpi` crate by `../build.rs` (integration TODO 6, build half;
see `../README.md`, "Build step (item 2)"). The first and, for now,
only consumer is the **virtio-net oracle driver** (milestone M1):
upstream-shaped C exercised against the clean-room KPI headers in
`../include/linux/`, ahead of simpledrm / virtio-gpu / real NICs.

This file is the contract between three lanes:

- the **driver lane** (drops `.c` files here),
- the **build lane** (`build.rs`, already landed — do not re-specify
  flags here, change them there), and
- the **parent/integration lane** (workspace membership, kernel
  dependency, and the symbol-retention anchor — see below).

## Directory contract

- **Only top-level `*.c` files are compiled.** `build.rs` collects
  `oracle/*.c` (sorted, non-recursive). A `.c` in a subdirectory is
  silently *not* compiled today; if a future driver needs
  subdirectories, that is a deliberate `build.rs` change coordinated
  with the parent, not a drop-in.
- **Top-level `*.h` files are allowed** and are on the include path
  (`-I oracle/`), so a driver `.c` may `#include "my_driver.h"`.
  Headers are never compiled on their own.
- **Everything placed at the top level as `*.c` goes into the kernel
  archive.** There is no per-file opt-out and no host-test main():
  a test program with its own `main`, or a throwaway probe, must not
  live here as `*.c` (it would pollute/conflict with the kernel
  link). If a placeholder `.c` is ever unavoidable, name it
  `throwaway_*.c`, mark it clearly in its header comment, and delete
  it before integration — do not leave it for the parent to find.
- Files are named `snake_case.c`: one driver per file where
  possible, plus at most one small `*_dragos.c` glue file per driver
  (probe attachment / registration glue, per the structure doc) —
  e.g. `virtio_net_oracle.c` / `virtio_net_dragos.c`. If a driver
  needs more glue than that, the KPI is missing a primitive; fix the
  KPI, not the driver (structure doc, decision 3).

## Entry-point naming (the retention contract)

Each driver exposes exactly one non-static entry point:

```c
int virtio_net_driver_init(void);   /* 0 on success, negative errno */
```

- Naming: `<driver>_driver_init`, C linkage, `extern` (never
  `static`), defined once across all of `oracle/`.
- Return convention is Linux-style: `0` on success, `-ENODEV` /
  `-ENOMEM` / … (values from `<linux/errno.h>`) on failure. A failed
  init must have unwound anything it registered.
- `module_init` / `module_exit` / `EXPORT_SYMBOL` must **not** be
  used: `include/linux/module.h` intentionally does not define them
  (a no-op macro would silently drop driver init), and phase 1 has
  no module loader. `*_driver_init` *is* the registration mechanism.
- The entry point is responsible for registering the driver with the
  KPI registries (PCI table walk, IRQ, netdev registration…) using
  the hooked primitives — `build.rs` only compiles and archives; it
  never calls anything.

### How the entry point reaches the final link (read this)

`build.rs` archives the objects with `cc::Build::try_compile`, which
emits (into `$OUT_DIR`):

```
cargo:rustc-link-search=native=$OUT_DIR
cargo:rustc-link-lib=static=linuxkpi_oracle     →  liblinuxkpi_oracle.a
```

A static archive member is pulled into the final kernel image
**only if it resolves a symbol referenced by already-linked code**.
An entry point that nothing references is garbage-collected at link
time with no error — the symptom is "driver init never runs", not a
link failure. Therefore, at integration (parent-owned, coordinated
with the symbol-retention lane — not this directory):

1. Rust/kernel code declares `extern "C" { fn virtio_net_driver_init() -> c_int; }`
   (or the retention anchor of choice: an always-linked
   `#[used]`/`#[export_name]` shim — pick **one**, owned by the
   retention lane, and do not duplicate the symbol here).
2. Kernel init calls it (and propagates/logs a negative return).
3. The parent verifies with `nm` on both the archive and the final
   kernel ELF that `virtio_net_driver_init` survived — presence in
   the `.a` alone proves nothing.

A driver whose init is only called from another unreferenced oracle
object is in the same trap: the whole unreferenced chain is dropped.

## Header usage rules

- Include the clean-room KPI headers by their public path:
  `#include <linux/types.h>`, `<linux/kernel.h>`, `<linux/slab.h>`,
  `<linux/spinlock.h>`, `<linux/mutex.h>`, `<linux/pci.h>`,
  `<linux/interrupt.h>`, `<linux/dma-mapping.h>`, `<linux/netdevice.h>`,
  `<linux/skbuff.h>`, `<linux/workqueue.h>`, `<linux/timer.h>`,
  `<linux/list.h>`, `<linux/wait.h>`, `<linux/errno.h>`,
  `<linux/module.h>` — whatever exists in `../include/linux/` at the
  time (the set grows per milestone; check the directory, and the
  `../README.md` Batch notes, rather than assuming a header exists).
- The only other headers guaranteed are the compiler's freestanding
  ones used by our headers today (`<stddef.h>`; `<stdarg.h>` /
  `<stdint.h>` likewise come from the compiler). **No hosted libc**:
  `<stdio.h>`, `<stdlib.h>`, `<string.h>` etc. do not exist on the
  kernel target and including one fails the build loudly — that is
  the intended behaviour, not a missing sysroot to paper over.
  Consequently do not call `memcpy`/`memset`/`strlen` & friends
  unless/until a KPI header declares them; an undeclared call fails
  at final link, which is the loud signal to add the primitive to
  the KPI instead of declaring it locally in the driver.
- Do not locally redeclare KPI functions the headers already declare
  (signatures are the pinned ABI surface, AGENTS.md §0 discipline);
  if a needed primitive is missing, that is KPI work for the parent
  lane. Declared-but-undefined KPI entries are also by design:
  calling one fails at final link until its kernel-side hook lands.
- `__KERNEL__` is defined by the build (`-D__KERNEL__=1`, see
  `build.rs`); drivers must not define or undefine it. No
  `CONFIG_*` macro is predefined — if a driver needs config-gated
  paths, coordinate the exact macro/value with the parent rather
  than inventing one (an invented value can silently select a
  wrong code path).
- Compilation is `-std=gnu11 -ffreestanding` (kernel target adds
  `-mcmodel=kernel` etc. — full list in `../build.rs`): GNU89-era
  kernel idioms are fine, hosted/C23-only assumptions are not.
  Our headers stay C89-style; keep driver code compilable the same
  way (`/* */` comments, no `//` in headers you add here).

## Clean-room provenance rule (non-negotiable)

`../include/` and `../src/` are clean-room (public KPI surface only,
no copied upstream source text — see `../README.md`). The same rule
applies to anything adapted into this directory:

- **Default: write/adapt clean-room code against the public KPI
  surface.** Do not drop in copied upstream (GPL) driver source
  text, and do not copy another project's shim (e.g. FreeBSD
  linuxkpi) code or headers, without explicit parent approval.
- **If** code here is adapted from an upstream source, its file
  header must record provenance before it is merged: upstream
  project + version/commit, original file name(s), licence, and a
  one-line summary of DragOS changes. No provenance note = assumed
  clean-room; a reviewer must be able to tell which it is at a
  glance. (The plan docs' longer-term home for verbatim vendored
  trees is `third_party/drivers/` with a manifest and patch series
  — that is a parent decision; `oracle/` is the pre-integration
  staging area and does not change that rule.)
- Never copy code from outside this repo's own history into this
  directory without the provenance note above.

## How the parent integrates this directory

1. Add `crates/linuxkpi` to workspace `members` and depend on it
   from the kernel (feature-gated per driver if desired) — root
   `Cargo.toml` / kernel `Cargo.toml` are parent-owned.
2. Land/confirm the retention anchor referencing
   `virtio_net_driver_init` (symbol-retention lane) and have kernel
   init call it.
3. Build serially via the tools crate (`build-kernel`), then
   `nm`-check the archive and the final ELF (see above). Host
   `cargo check` green is **not** proof the C compiled (see
   `../README.md` failure modes) — the kernel-target build is.
4. Record the driver in a vendoring/provenance manifest when the
   parent moves it to its long-term home; update this file's
   "first consumer" note if the directory's role changes.

## Failure modes (driver-lane view)

| Symptom | Likely cause |
|---|---|
| Kernel build fails in `build.rs` with a cc error | Real C compile error (or no host gcc/clang — `cc` needs one). Fix the C; do not suppress by editing flags ad hoc. |
| Host `cargo check` shows a `linuxkpi: host compilation … failed` *warning* | Host-path smoke compile failed; kernel build will fail the same way. Warning-by-design so editors/docs stay usable. |
| Final kernel link: undefined `kpi_*` / KPI symbol | The called KPI primitive's kernel-side hook has not landed yet (by design — fail loud, never stub silently). |
| Final kernel link: undefined `memcpy` etc. | Hosted-libc assumption; add the primitive to the KPI headers instead of a local declaration. |
| Driver init never runs, no link error | Entry point garbage-collected: no retention anchor references `<driver>_driver_init`. See above. |
| Duplicate-symbol link error | Two `oracle/*.c` (or Rust side) define the same entry/KPI symbol. Entry points are unique per driver; KPI symbols belong to the kernel hooks, never here. |
| New `.c` file ignored | Subdirectory (top-level only), wrong extension/case (`*.C` is not collected), or `cargo` did not rerun `build.rs` — check `cargo:rerun-if-changed` coverage in `../build.rs` before assuming. |
