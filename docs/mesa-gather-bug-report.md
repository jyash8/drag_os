# llvmpipe: 256-bit AVX2 gather (`vpgatherdd`) faults on a never-mapped address

Legend: **(tree)** = evidence in this repository; **(session)** = this session's QEMU serial log (not archived).

## Summary

With AVX2 visible to the guest, llvmpipe's 256-bit codegen emits a VEX `vpgatherdd`
that reads from an address which was never mapped in the faulting process. The fault
is a user-mode, not-present data read (`err=0b100`), with `cr2` in the `0x5555...`
PIE window far above `brk`, no covering VMA, and no page-directory entry for the
address. The instruction pointer lies in an anonymous RX JIT page in the
`0x7000_0000_0000` mmap region. Two independent clients hit the identical shape: the
mywima Wayland/KMS compositor and Firefox. Restricting llvmpipe to 128-bit vectors
avoids it; softpipe (no JIT) does not crash; it still reproduces on one CPU, so it is
not a cross-CPU TLB/PCID race. The guest kernel has been excluded as the source:
file reads are byte-exact, GPR/XMM/YMM state survives preemption and page faults,
and no other process's VMA covers the faulting address. **This is a Mesa llvmpipe
bug, not a kernel memory bug.**

## Fault signature

Kernel dump format: `crates/kernel/src/interrupts.rs:1015-1018`; extra fields `:1019-1118`.

- `err=100` is printed as binary (`interrupts.rs:1016`): `0b100` = P=0, W=0, U=1,
  I/D=0 -> user-mode, not-present, **data read** (not instruction fetch).
- `cr2` is in the PIE/heap window (`0x5555...`, layout at `docs/architecture.md:56-58`),
  e.g. `cr2=0x555559951180` (`artifacts/run-ssh3.log:367`), `0x55555991c580`
  (`artifacts/run-ssh2.log:331`), `0x555596fee340` (`artifacts/run-ssh5.log:403`),
  `0x55555a1504e0` (`artifacts/run-panicfix.log:386`) - all `pid=6` (mywima),
  all `err=100`, all with `rip=0x7000...` in the JIT/mmap region. **(tree)**
- `cr2 - brk = 50237148` in one captured instance (`[ffsegvdiag] brk=... cr2-brk=...`,
  emitted at `interrupts.rs:1030-1034`). **(session)**
- `[ffsegvdiag] levels pml4=1 pdpt=1 pd=0 pt_leaves=0`: PML4 and PDPT are present but
  the PD entry is absent. `probe_levels` (`crates/kernel/src/memory/space.rs:818-839`)
  exists exactly to tell "never mapped" (no tables) from "mapped then unmapped"
  (tables present, leaf gone); this is the **never mapped** case. **(session)**
- No VMA within 64 KiB of `cr2` (`interrupts.rs:1058-1067` prints this); the full
  bounded VMA dump shows the address never had a mapping. **(session)**
- Cross-process scan (`interrupts.rs:1037-1057`, `try_lock`-only over every process's
  VMAs) printed **no** `cr2 COVERED in pid=...` line - the address is not valid in any
  sibling address space either. **(session)**
- `rip` is inside an anonymous RX VMA (`prot=5`, `kind=Anonymous`) in the mmap region
  (`[ffsegvdiag] rip ... in vma ...`, `interrupts.rs:1096-1102`) - a JIT code page.
  **(session)**
- The 16 bytes dumped by `code@rip` (`interrupts.rs:1084-1095`) decode to VEX
  `vpgatherdd`. The decode is offline disassembly of that dump, not a tool in this
  tree. **(session)**
- The archived logs predate `[ffsegvdiag]`; they establish the repeating shape
  (`err=100`, `cr2` in `0x5555...`, `rip` in `0x7000...`). Across boots the low bits of
  `rip` recur (`0x...c84f8c`) while `cr2` varies - consistent with one JIT code site
  gathering different data (inferred, not proven).

## Independent victims

- **mywima compositor** (`pid=6`, started at `artifacts/run-ssh2.log:177`): four
  archived logs above, each ending `[THREAD-EXIT] ... code=139` (SIGSEGV). **(tree)**
- **Firefox**: `scripts/build-fs.sh:737-744` records that "llvmpipe's JIT crashes
  firefox with the shared wild-gather fault" and routes Firefox to `virpipe`. **(tree)**

## Kernel-side exclusions (all this session unless cited)

- **File reads are byte-exact**: 40 rounds plus mmap, host-side hashes; the old
  zero-fill corruption signature is gone (`STATUS.md:19-21`). **(tree)**
- **Register/XSAVE state survives preemption and faults**: `regs_canary` pins GPRs,
  XMM0-15 and (on AVX2) the upper halves of YMM0-15 across mmap + demand fault +
  `sched_yield` + munmap, and reports no clobber (`initrd/regs_canary.c:126-202`;
  registered at `crates/tools/src/test_runner.rs:816-817`). **(tree)**
- **Single-CPU reproduction**: `DRAGOS_QEMU_SMP=1` still crashes (`STATUS.md:15`;
  override at `crates/tools/src/qemu.rs:73-75`), excluding cross-CPU TLB/PCID.
- **No cross-process VMA cover** (above): not a pointer valid in a sibling address space.

## Crash rate by configuration

| Configuration | Result | Source |
|---|---|---|
| llvmpipe, 256-bit vectors (default) | **8/8 boots crashed** | `STATUS.md:13-14` |
| llvmpipe, `LP_NATIVE_VECTOR_WIDTH=128` | **0/4 boots** ("128-bit vectors reduce it") | `STATUS.md:14`; `scripts/build-fs.sh:1058-1060` |
| softpipe (no JIT) | **0/5 runs** | session; softpipe is the non-JIT rasterizer per `scripts/build-fs.sh:1068-1070` |
| AVX2 hidden (`DRAGOS_QEMU_CPU=host,-avx2`) | **one crash still observed** (run count not recorded) | session; override documented at `crates/tools/src/qemu.rs:129-134` |
| `-smp 1` (`DRAGOS_QEMU_SMP=1`) | **still crashed** | `STATUS.md:15` |

The AVX2-hidden data point contradicts a pure AVX2-gather attribution; it may be a
different crash or an incomplete hiding of AVX2.

## Environment

- Mesa **26.3.1** (Arch package): `/usr/lib/libgallium-26.3.1-arch1.3.so`, listed
  read-only from `disk.img` with `debugfs`. **(tree)**
- LLVM **23.1**: `libLLVM.so.23.1` is staged by `scripts/build-fs.sh:99`. **(tree)**
- Renderer: llvmpipe through `MESA_LOADER_DRIVER_OVERRIDE=swrast` (default Gallium
  driver; comparisons use `GALLIUM_DRIVER=softpipe`) - `scripts/build-fs.sh:1058-1071`.
- QEMU with KVM, `-cpu host` (`crates/tools/src/qemu.rs:120-134`) on a 12th Gen
  Intel Core **i5-12500H** (host `/proc/cpuinfo`), so the guest sees AVX2. Guest
  kernel: DragOS x86_64.

## Minimal reproducer (suggested)

No standalone shader reproducer has been isolated yet; the current repro is a full
client. Suggested reduction, in order:

1. On any Linux host with AVX2 and llvmpipe 26.3.1, run mywima or Firefox with
   `LIBGL_ALWAYS_SOFTWARE=1` and `LP_NATIVE_VECTOR_WIDTH=256` (default), and confirm
   the SIGSEGV disappears with `LP_NATIVE_VECTOR_WIDTH=128`.
2. Reduce to a single GL draw whose fragment/vertex path lowers to a 256-bit
   `vpgatherdd` (the kernel `code@rip` dump already confirms the gather faults).
3. Keep a one-CPU run in the matrix - it removes scheduling as a variable.

## Requested investigation

- **llvmpipe gather lowering**: how the 256-bit gather base/index vector is built,
  masked, and clamped; whether inactive lanes are correctly masked (masked gather
  lanes must not fault), and whether an index lane can carry uninitialized or
  unbounded data at this width.
- **JIT cache**: whether 128-bit and 256-bit variants of the same shader can collide
  or be reused incorrectly (hypothesis raised by "128-bit avoids it" plus the
  AVX2-hidden crash). A cache-key or codegen-variant mismatch would explain the
  same fault appearing in unrelated clients.
- Correlate the faulting JIT page (`rip` VMA) with the shader that produced it,
  attaching the generated IR/code if possible.
