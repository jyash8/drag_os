# Vendored Linux e1000 driver

Unmodified upstream source of the Intel PRO/1000 driver, used to exercise the
DragOS LinuxKPI surface with a real Linux driver.

## Provenance

- Upstream: Linux kernel, `drivers/net/ethernet/intel/e1000/`
- Version: **v6.12** (tag `v6.12` of `torvalds/linux`)
- Retrieved from the GitHub mirror of the same tree:
  `https://raw.githubusercontent.com/torvalds/linux/v6.12/drivers/net/ethernet/intel/e1000/<file>`
  (git.kernel.org was bot-protected from this environment).
- Retrieval date: 2026-12-15.

The local kernel tree at `/usr/src/linux` is 7.3.6-arch1 and does **not**
ship the e1000 driver (only `idpf`, `ixd`, `libeth`, `libie` under
`drivers/net/ethernet/intel/`), so the source was fetched from the web as
instructed. Its headers were used only as a sanity reference.

## Integrity

Each file matches the upstream git blob SHA-1 (verified with
`git hash-object` after download):

```
79491dec47e193115a484d3cb1512bb32f2a0194  Makefile
75f3fd1d8d6ee59e27234a1ee6a0faf131e9ffc8  e1000.h
d06d29c6c0370d222c91e30cf6dee53c10c7d53a  e1000_ethtool.c
f9328f2e669f8bd64d18bb9f7490dfab68493c06  e1000_hw.c
95cdd17134e5e533b0ca2be25123023449c2a466  e1000_hw.h
ab7ae418d294856de783970320577729de2fc9d5  e1000_main.c
e966bb2907977c3160674db5248642ace38da0b2  e1000_osdep.h
f4154ca7fcb41c7ff074feb0a36ce063bc5f6ba7  e1000_param.c
```

(File-set note: modern kernels ship no `e1000_defines.h`/`e1000_osdep.c`/
`e1000_compat.h`; defines live in `e1000_hw.h` and the OS glue in
`e1000_osdep.h`. The vendored set is the complete v6.12 directory.)

## NEVER EDIT THESE FILES

Everything under `linux-src/` is upstream source and must stay byte-identical
to the pinned version. Porting fixes belong in the KPI headers/glue around it
(`../include/`, `../mod.rs`, or the canonical `crates/linuxkpi/include`
tree). If a change to the driver seems necessary, that is a KPI gap to fix or
to report - not a driver edit. Re-verify integrity with:

```
for f in linux-src/*; do git hash-object "$f"; done
```

against the list above.

## License

The vendored files are GPL-2.0 (Intel Corporation / Linux kernel
developers). The KPI glue written by DragOS is separate; see the repository
license.
