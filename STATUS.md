# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Chromium bring-up: **MAJOR BREAKTHROUGH** — fixed missing `EDX:EAX = 0x7`
  RFBM in `xsave`/`xrstor` (`crates/kernel-arch/src/cpu.rs`), which had been
  using the heap address of `FpuBuf` as the xstate mask and silently skipping
  x87/SSE/AVX save & restore on context switches. Both Chromium builds now
  run with zero browser crashes.

## Fixed this session (uncommitted)
- **`xsave`/`xrstor` missing `EDX:EAX = 0x7` (`crates/kernel-arch/src/cpu.rs`):**
  switched `xsaveopt` to `xsave` and explicitly passed `in("eax") 0x7u32,
  in("edx") 0u32` (matching `XCR0 = 0x7`). Eliminated all random `pid=4`
  `SIGSEGV`/`GPF`/ICU-`0xaa` corruptions.
- **`gpf_entry` live GPR dump (`crates/kernel/src/interrupts.rs`):** naked
  stub pushing all 15 GPRs in AGENTS.md §4 order (`gpf-live`).
- **`sys_madvise(MADV_DONTNEED)` TOCTOU (`crates/kernel/src/syscalls/mem.rs`):**
  acquire `mm_arc.write()` before snapshotting VMAs; handle `prot == 0`.
- **NSS root certs (`scripts/build-fs.sh` + `disk.img`):** staged
  `p11-kit-trust.so` + `libnssckbi.so`; HTTPS TLS verification works.
- Earlier: `/proc/self/exe`, `SCM_CREDENTIALS`, `FrameAllocLock`, Mojo epoll
  `interest_target`, `libsoftokn3`/`libfreebl*`.

## Latest results (kernel `18c06cf1f0880011da27cd3db137a098`)
- `probe_run16` (Arch 159): **0 panics, 0 `pid=4` crashes, 0 NSS errors**;
  fetched & **committed navigation** to `https://example.com`
  (`ReceiveResponseToCommitNavigation` recorded 2 samples, `Chrome.Headless.Action`
  recorded 1). Exited `CHROME_RC=147` (`Stopped(SIGSTOP)`) when a renderer
  hit bad Mojo msg (`memory_instrumentation.mojom.ClientProcess`) and
  `chrome_crashpad_handler` called `ptrace(PTRACE_ATTACH)`.
- `fchromium_probe39` (Fedora 141): **0 panics, 0 `pid=4` crashes, 0 ICU
  `0xaa` GPFs**; ran 150s making live HTTPS calls to Google.
- `probe_run15` once hit `RAW SPIN DEADLOCK on FRAME_ALLOCATOR`
  (`space.rs:5617` / `slab.rs:495`, `pid=22 tid=168`) — did not repeat in 16/39.

## Temporary diagnostics in tree (remove before finishing)
- `[poll4-park]`, `[ep4*]`, `[sp4]`, `[cl4]`, `[clrm]`, `[fds]`, nginx debug
  config, `ulimit -c unlimited` on `chromium_fedora_probe`, earlier diag prints.

## Next Step
1. Stop `chrome_crashpad_handler` from `SIGSTOP`-ing `pid=4` (pass
   `--disable-crash-reporter` or fix `PTRACE_ATTACH` tracer/waitpid routing
   in `syscalls/misc.rs`), and see why `probe_run16` didn't emit `Example Domain`
   to stdout.
2. Re-run `chromium_probe` (and `chromium_fedora_probe`) to get `CHROME_RC=0`
   + `Example Domain`.
3. Investigate occasional `FRAME_ALLOCATOR` `space.rs:5617`/`slab.rs:495`
   deadlock and `memory_instrumentation` bad Mojo message if still seen.
4. Remove temp diags, restore nginx config, run `scripts/verify-verus-pins.sh`.
