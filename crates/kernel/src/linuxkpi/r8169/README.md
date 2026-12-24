# Vendored Linux r8169 driver

Unmodified upstream source of the Realtek r8169 Gigabit Ethernet driver,
used to exercise the DragOS LinuxKPI surface with a real Linux driver (the
same template as `../e1000/`).

## Provenance

- Upstream: Linux kernel, `drivers/net/ethernet/realtek/`
- Version: **v6.12** (tag `v6.12` of `torvalds/linux`; annotated tag object
  `06090c9b622a7e1f797e775db4c035e0d779b76e` dereferences to commit
  `adc218676eef25575469234709c2d87185ca223a`, tagged 2024-11-17).
- Retrieved from the GitHub mirror of the same tree:
  `https://raw.githubusercontent.com/torvalds/linux/v6.12/drivers/net/ethernet/realtek/<file>`
  (retrieval date: 2026-12-20).
- Why v6.12 and not `master`: `artifacts/r8169-kpi/SCOPE.md` §1 recommends
  v6.12 so the port matches the e1000 port's vintage, and a tag is
  reproducible while `master` moves. The task's `master` URL base was a
  fetch permission, not a pin.

The local kernel tree at `/usr/src/linux` is 7.3.6-arch1 and ships **no**
r8169 `.c` sources (only the Kconfig/headers), so the source was fetched
from the web as instructed. Its headers were only a sanity reference.

## File set

At v6.12 the r8169 driver is exactly these six files (verified against the
GitHub contents API for the directory), plus the shared Realtek directory
`Makefile` (the only Makefile in that directory; its r8169 lines are
`r8169-y += r8169_main.o r8169_firmware.o r8169_phy_config.o`,
`r8169-$(CONFIG_R8169_LEDS) += r8169_leds.o`, `obj-$(CONFIG_R8169) += r8169.o`):

```
Makefile
r8169.h
r8169_firmware.c
r8169_firmware.h
r8169_leds.c
r8169_main.c
r8169_phy_config.c
```

## Integrity

Each file matches the upstream git blob SHA-1 (computed here with
`sha1sum` over `"blob <length>\0" + content`, the equivalent of
`git hash-object`; no git command was run in this workspace):

```
046adf503ff492e04a0e0aaff314ed9c82f303ae  Makefile
e2db944e6fa8bd4031b12f23116ea11a2b07b75c  r8169.h
ed6e721b15552b91a119c6ec3278138388c3e7d9  r8169_firmware.c
7dc348ed834574391f7c5b11dc42eddb066ead5d  r8169_firmware.h
e10bee706bc691b8c32ec2410baa8d4279de69a0  r8169_leds.c
713a89bb21e93b926e65b08819b29dc2f3ebdc9c  r8169_main.c
cf29b120848269a0ca13a00e45743023239e8316  r8169_phy_config.c
```

Totals: 7 files, 195,674 bytes, 7,403 lines.

## NEVER EDIT THESE FILES

Everything under `linux-src/` is upstream source and must stay
byte-identical to the pinned version. Porting fixes belong in the KPI
headers/glue around it (`../include/`, `../mod.rs`, or the canonical
`crates/linuxkpi/include` tree). If a change to the driver seems
necessary, that is a KPI gap to fix or to report - not a driver edit.
Re-verify integrity with:

```
cd linux-src
for f in *; do
  { printf 'blob %d\0' "$(wc -c < "$f")"; cat "$f"; } | sha1sum
done
```

against the list above.

## License

The vendored files are GPL-2.0 (Realtek / Linux kernel developers). The
KPI glue written by DragOS is separate; see the repository license.
