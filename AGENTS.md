# AGENTS.md — DragOS Kernel Invariants

This kernel prioritizes **determinism**: every execution path must follow
a predictable trail. The invariants below are rules that must not be
broken without a stated reason, a safety argument, and a reference to
where the invariant is established.

When modifying the kernel, verify your changes against these invariants.
If you must break one, state: (1) why it is safe, (2) where the
replacement invariant is established.

---

## Build & Test Quick Reference

All build, run, and test operations are via the `tools` crate:

```
cargo run -p tools -- build          # Build fs, kernel, bootloader
cargo run -p tools -- build-kernel   # Build kernel (release, x86_64-unknown-none)
cargo run -p tools -- build-fs       # Build filesystem staging (initrd.tar & disk.img)
cargo run -p tools -- run             # Launch QEMU (2GB RAM, SMP 2, VirtIO, Audio)
cargo run -p tools -- test            # Run automated test suite
```

Use `cargo run -p tools -- --help` for full command list.

## Temporary Files & Artifacts

All temporary files, scratch scripts, test binaries, and generated logs/artifacts **must** be placed under `/artifacts/` (which is already ignored in `.gitignore`). Do not leave temporary files in the repository root or `/tmp/` when working on repo tasks.

---

## Session Workflow (read first)

1. **Read `STATUS.md` at the start of every session** — it is the
   compact living snapshot (current focus / working / broken / next
   step). `docs/TODO.md` is the long-form backlog behind it.
2. **Update `STATUS.md` in place before finishing a task** (keep it
   under 50 lines; move detail into `docs/TODO.md`, not STATUS).
3. One subagent at a time for implementation work (shared builds/QEMU/
   git interfere); read-only parallel investigation is fine.
4. Screenshot verification: host/QMP screendump of the QEMU guest
   where possible (virgl scanouts need `egl-headless,gl=on` — see
   `crates/tools/src/qemu.rs` comments).

## Coding Constraints (summary — details in the invariants below)

- Freestanding `#![no_std]` kernel (`crates/kernel/src/lib.rs`);
  `alloc` only, no std. Nightly toolchain (`rust-toolchain.toml`),
  target `x86_64-unknown-none`, static relocation model, `kernel.ld`.
- Every `unsafe` block must carry a safety argument in a comment
  (existing style throughout `crates/kernel/src`); invariants that
  must not be broken state why safe + where the replacement invariant
  is established (see the preamble of this file).
- Lock ordering is total (Section 1) — verify every change against
  it and against the mm-lock corollary (never take `mm_lock` while
  holding `FRAME_ALLOCATOR` or `process.lock()`).
- Userspace ABI is Linux-verbatim (Section 0): compute ioctl numbers
  from `_IOC` encodings, pin with `abi_pin!`, verify pins with
  `scripts/verify-drm-pins.sh`; unimplemented-but-valid ioctls return
  `ENOTTY`, never `EINVAL`/success.
- Test assertions must reach COM1 (Section 0a): program output goes
  to the VT + debugcon, not serial — redirect test stdout to
  `/dev/ttyS0` in the probe.
- Guest probe programs live in `initrd/*.c`, are compiled by
  `scripts/build-fs.sh` into the initrd, and run via registered
  `TestCase`s in `crates/tools/src/test_runner.rs`.
- Formatting/lint: no repo-wide rustfmt gate is enforced in CI
  (none exists); match surrounding style. `cargo check` via
  `cargo run -p tools -- build-kernel` is the compile gate.
- Temporary files/artifacts go under `/artifacts/` (gitignored) or
  `/tmp/opencode/` for scratch logs — never the repo root or `/tmp`.

## Sensitive Files — Do Not Modify Casually

| Path | Why |
|------|-----|
| `kernel.ld` | Kernel text base `0xffffffff80000000`; defines `__kernel_text_start/end` used by the BADRIP check (AGENTS §16.3). Wrong extents panic every dispatch. |
| `crates/kernel/src/arch/x86_64/syscalls/mod.rs` | Syscall dispatch table + `syscall_entry` ABI (IF masking, swapgs contract). |
| `crates/kernel/src/interrupts.rs`, `arch/x86_64/time.rs` handlers | Interrupt entry, `swapgs` discipline (Section 4b), LAPIC one-shot rearm (Section 3). |
| `crates/kernel/src/smp.rs` timer/park branches | Lock order SCHEDULER → CPUS[k] → wait queues → process.lock (Section 1); context-switch frame layout (Section 4). |
| `crates/kernel/build.rs` + `trampoline.asm` | AP trampoline slot offsets are build-derived from the nasm listing (Section 16.1) — build asserts alignment/in-blob/adjacency on any `.asm` edit; fix the `.asm`, never hand-edit generated offsets. |
| `crates/kernel/src/arch/x86_64/gdt.rs`, `smp.rs` per-CPU GDT/TSS | Two GDTs (global + per-CPU); `lgdt` must pair with CS reload (Section 16.7). |
| `crates/drm-uapi/src/lib.rs` | DRM ioctl ABI pins (Section 0); any struct/number change must re-run `scripts/verify-drm-pins.sh`. |
| `crates/kernel/src/memory/frame.rs`, `dsocache.rs`, `space.rs` | Frame lifetime/COW/DSO-cache accounting — the 1-in-5 boot flake class lives here; see `docs/TODO.md`. |
| `scripts/build-fs.sh` | Disk-image staging incl. debugfs symlink handling (a past agent bug here broke Firefox's `/proc/self/exe`). |
| `OVMF_CODE.fd` / `OVMF_VARS.fd`, `esp/` | Firmware + ESP contents staged by `build-fs`; QEMU pflash drives. |

## 0a. The test harness talks to the guest over COM1 — and only COM1

`cargo run -p tools -- test` drives QEMU with `-serial mon:stdio` and both
writes and reads that stream. The kernel side is **asymmetric**, and the
asymmetry is silent:

| direction | path |
|---|---|
| harness → guest | QEMU serial → COM1 RX IRQ → `tty::input_byte(1, ..)` → VT 1 |
| guest → harness | a **`TtyDevice` write** → VT cell buffer + debugcon |

A `TtyDevice` write — which is what fds 0/1/2 are, and therefore what *every*
program's stdout is — goes to `vt::write_str` **and** `dprint!`. `dprint!` is
the debugcon port `0x402`, wired by QEMU to `file:uefi_debug.log`
(`debugcon.rs:10`). It does **not** reach COM1. Only `print!` does.

**So no userspace stdout is visible to the harness by default.** Test-mode
output is redirected to `/dev/ttyS0` (`VNode::SerialDevice`, the COM1 port
itself) in `userspace/draginit/src/main.rs: exec_shell`.

**Rules:**
- Anything a test asserts on must reach serial. Adding a program whose output
  the harness needs to read means adding a `/dev/ttyS0` redirection, not
  relying on stdout.
- Do not "tidy" the `headless: true` in `test_runner.rs`. `spawn_headless()`
  only redirects stdio; `build_command()` branches on `headless`, and `false`
  makes it call `clean_test_mode()` — deleting the flag the harness just wrote.
- Do not reintroduce a `print!` into the `TtyDevice` write arm. That duplication
  was deliberately undone: it made full-screen VT dumps unreadable by mixing
  program bytes into the kernel's `[kms]`/`[input]` lines (`vfs.rs`, write arm).
- **Kernel `panic!` powers off via ACPI in test mode (`BOOT_TEST_MODE`):**
  after `cli()`, `force_unlock_serial()`, `force_unlock_kernel_locks()`,
  and printing the panic message, location, and `panic_rsp` stack words,
  the `#[cfg(not(test))]` panic handler checks
  `BOOT_TEST_MODE.load(Ordering::Relaxed)`. When true (set by the
  bootloader only for harness boots), it mirrors the panic line to
  debugcon (`dprintln!`, so `uefi_debug.log` survives even if the serial
  FIFO drops tail bytes) and serial (`println!`), then calls
  `arch::x86_64::acpi::poweroff()` instead of entering `loop { hlt(); }`.
  Interactive boots (`BOOT_TEST_MODE == false`) keep the halt-and-inspect
  loop.
  Established: `panic.rs:panic`.
  **If you break this:** a panicking test guest hangs in `hlt()` and
  burns the harness's full timeout (300–1200s) after panic output is
  already printed, or interactive boots power off before the panic can be
  inspected.

**Symptom when broken:** every test fails identically with "Timed out waiting
for shell prompt" — including tests that pass in isolation. That uniformity is
the tell: a real kernel bug fails one test, a sink bug fails all of them.

**Also note:** `mount(2)` is now dispatched (`165 => sys_mount`) and the pseudo mount table is consulted
by the lookup path. Real FAT12/16/32 support is implemented in `fs/vfat.rs` (read/write, LFN, sync,
umount/remount). Disk/partition mounts resolve `/dev/...`, `PARTUUID=`, and `UUID=`
through the block registry (`fs/mount.rs`, `drivers/block.rs`); `vfat_probe` and
`disk_probe` cover these paths.
(`/proc` only *appears* to mount — `/proc/self/fd/N` readlink is faked inside `sys_readlinkat`.)

**Not every user-visible failure is a test failure.** The same sink problem
silently disabled `ssh_probe`/`sshd_probe` for as long as it stood, because
their output was as unreachable as the test program's. If a feature "does not
work over SSH", check the sink before concluding the daemon is broken.

---

## 0. Userspace ABI — a program must not be able to tell this isn't Linux

A userspace program (libdrm, Mesa, foot, anything) compiles against
`<drm/*.h>` and passes the resulting macro to `ioctl(2)` **verbatim**. There is
no negotiation and no fallback: if the kernel's number differs, the ioctl is
either unservable or — much worse — serviced by the *wrong handler*, which
returns success while doing something else. The second case is not a bug that
shows up as an error; it is silent corruption that surfaces much later as
garbage geometry or a hang.

**Rules:**
- Every `DRM_IOCTL_*` constant is computed from the `_IOC` encoding of
  (direction, `'d'`, request number, `size_of::<payload struct>()`) — the same
  arithmetic `<asm-generic/ioctl.h>` does — never a hand-written hex literal.
  A struct whose layout changes therefore changes the encoded size with it.
  Established: `crates/drm-uapi/src/lib.rs` (`ioc`/`drm_ioctl`/`drm_ioctl_t`).
- Every number is pinned to the value libdrm actually sends by the `abi_pin!`
  block in the same file. Editing a struct layout or a request number without
  updating that reference is a **compile error**, not a runtime surprise. This
  is the mechanism that makes the rest of this section self-enforcing.
- **`abi_pin!` cannot validate its own reference, so run
  `scripts/verify-drm-pins.sh` after editing the pin block or any probed struct.**
  An assert only proves the code agrees with the *pinned* value. `SYNCOBJ_WAIT_BINARY`
  was pinned to a number `<drm/drm.h>` never defines, and the pin "verified" it
  against that same wrong value — a green check structurally incapable of failing.
  The script expands the real macros with the C preprocessor and diffs them. It
  is independent of the kernel crate; `scripts/generate-drm-ioctls.sh` is **not**,
  since it derives from `drm-uapi` itself and would reproduce the same mistake.
  Note the pin block's stated reference is **libdrm 26.2**; this host ships
  **2.4.134**, so confirm the vintage before treating a diff as authoritative.
- The dispatcher matches the **full 32-bit value**, so direction and size bits
  matter as much as `nr`.
- An ioctl that exists upstream but is unimplemented here must return
  **`ENOTTY`**, never `EINVAL` and never a success. `ENOTTY` is what libdrm and
  Mesa probe for to fall back gracefully. `EINVAL` reads as "you sent garbage".
  Established: `drm_ioctl`'s catch-all arm in `crates/kernel/src/drivers/drm/mod.rs`.
- Do **not** invent ioctls. Linux has no `VIRTGPU_CONTEXT_CREATE`/
  `CONTEXT_DESTROY`; a virgl context is created implicitly by the first
  `EXECBUFFER` and a Venus context by `VIRTGPU_CONTEXT_INIT`. Claiming a
  request number that upstream assigns to something else is how `RESOURCE_INFO`
  came to silently create a context instead of answering. Establishing a
  context internally is fine; giving it an ioctl is not.
- Guest test programs must `#include "drm_ioctls.h"`, which is generated from
  this crate by `scripts/generate-drm-ioctls.sh`. Hand-copied hex literals in
  `initrd/*.c` are how a probe and the kernel ended up agreeing on a wrong
  number and passing a test that proved nothing. Run the generator after any
  change to the constants.
- Probe structs are part of the ABI too. A field-order mistake in a probe's own
  `struct` silently tests the wrong thing: `mesarepro` declared `uint64_t addr`
  before the `uint32_t` fields, so 8-byte alignment inserted 4 bytes of padding
  and the kernel read `size = 0` and rejected every capset query. Declare
  probe structs in the same order as the kernel's.

**If you break this:** clients fail in ways they cannot diagnose. Two real
instances: `MODE_GETGAMMA` aliased `MODE_CURSOR` (a cursor update returned 0
having done nothing), and `drm_virtgpu_execbuffer` carried a 4-byte `pad` Linux
does not have, which shifted the whole syncobj tail and made every Venus/virgl
submit read 8 bytes past the end of the client's payload.

**Corollary — correct numbers are necessary, not sufficient.** Fixing the ABI
made a previously-latent routing bug fatal. `handle_virtgpu_execbuffer` picked a
context for a plain (non-`RING_IDX`) submit by matching `capset_id ==
VIRTIO_GPU_CAPSET_VIRGL`; a real client asks for **VIRGL2** (2), matched nothing,
and the kernel built a *second* context that the client did not know about — so
the compositor drew into a context the host never gave it and the screen went
black. A plain submit now selects any non-Venus context
(`virtgpu.rs`, `handle_virtgpu_execbuffer`). The general rule: when a client
enumerates an ID space, accept every value in it rather than one hard-coded
member. A narrow match is a silent no-match.

---

## Mywima Dependency Invariants

- **Always optimize mywima's dependencies for size**: Disable unused crate default features (e.g. in `smithay`, `image`, and other dependencies), strip unneeded image decoders / protocols / backends, and ensure binary footprint on the root filesystem and initrd remains minimal.

---

## 1. Lock Ordering

All spinlocks must be acquired in a consistent global order. Violating
this produces cross-core deadlocks that are non-deterministic and hard
to reproduce.

**Established order (outermost → innermost):**

```
SCHEDULER  →  CPUS[k]  →  wait-queues (KEYBOARD/CHILD/PIPE/FUTEX)  →  process.lock()
```

**Rules:**
- Never hold `CPUS[k]` and then acquire `SCHEDULER`. The reverse
  (`SCHEDULER` → `CPUS[k]`) is the only permitted direction.
  Established: `smp.rs:376-378` (`timer_tick_on_core`).
- Never call `current_thread()` or `set_current_thread()` while
  already holding `CPUS[cpu_id]`. These functions lock `CPUS` internally.
  Use the already-held `cpu_slot` guard directly.
  Established: `spinlock.rs:26-43` (non-reentrant SpinLock).
- `process.lock()` is always the **innermost** lock. Always take
  `SCHEDULER` (if needed) before `process.lock()`, never the reverse.
  Established: `tasks.rs:496-501` (exit_current_thread comment).
- Wait-queue locks (`KEYBOARD_WAIT_QUEUE`, `CHILD_WAIT_QUEUE`,
  `PIPE_WAIT_QUEUE`, `FUTEX_WAIT_QUEUE`, `INPUT_WAIT_QUEUE`) are taken
  **after** `SCHEDULER` and `CPUS[k]` but **before** `process.lock()`.
  Established: `smp.rs` park branch.
- **Data-queue locks vs `SCHEDULER` (`STDIN_BUFFER`, `INPUT_EVENT_QUEUE`):**
  producers take the data queue, push, **release it**, and only then take
  `SCHEDULER` (via `wake_*_waiters`). Park branches hold
  `SCHEDULER → CPUS[k]` and probe the data queue with **`try_lock`
  only — never a blocking lock**. On try_lock failure they treat the
  queue as non-empty (the holder is mid-push and its wake-up will find
  them registered in the wait queue). This asymmetric pattern is what
  makes the producer/park pair deadlock-free despite being "reversed".
  Established: `smp.rs` Keyboard + Input park branches;
  `ps2_mouse.rs` / `usb/xhci.rs` `push_event`.
- **Per-process `mm_lock` (`tasks/mm_lock.rs`, `mmap_lock` analogue):**
  outermost mm lock — order is `mm_lock` → `process.lock()` →
  `FRAME_ALLOCATOR` → `COW_COUNTS`/`DSO_CACHE`. Fault-installation
  paths (`cow_write_fault`, demand paging, `stack_demand_fault`,
  `dispatch_demand_fault`) take it **read**; fork/clone table copy,
  exec/exit teardown (`destroy_address_space_with_vmas`), `munmap`,
  `mprotect` PTE updates and `unmap_user_range` take it **write**.
  Never fetch the Arc with a blocking `process.lock()` on a fault
  path — a fault taken inside `with_current_process` (`mod.rs:407`)
  re-enters it same-CPU; use `Thread.mm_lock` /
  `tasks::fault_mm_lock()` (FAULT_MM stash next to FAULT_PROC), and
  the stash-aware `tasks::fault_tid()` for owner checks instead of
  `current_thread()`. Wait loops spin with interrupts **enabled**
  (the holder may be preempted on this core; IF=0 would starve it) —
  corollary: **never acquire `mm_lock` while holding
  `FRAME_ALLOCATOR` or `process.lock()`**. The enabled-interrupt wait
  lets the timer preempt this CPU onto a thread that takes that same
  spinlock → same-CPU reentry panic (hit 2026-12-05: PF handler held
  FRAME_ALLOCATOR across `demand_paging_fault_ext`'s mm-read;
  `unmap_user_range` therefore does *not* take the mm-lock itself —
  callers take mm-write first, then FRAME_ALLOCATOR).
  Established: `tasks/mm_lock.rs`; Epiphany-boot wedge root-cause fix
  2026-12-05 (fork-vs-fault torn PTEs / COW desync).
- **Per-table page-table locks (`PT_INSTALL_LOCKS`; `memory/space.rs`)**
  sit inside the mm lock: order is `mm_lock` → per-table PT lock →
  `FRAME_ALLOCATOR`. The former single global `PAGE_TABLE_INSTALL_LOCK`
  was DELETED (2026-12-14, zero `.lock()` callers remained; the
  256-slot per-table array is kept, probed by `space::any_ptl_locked()`).
  Hot demand/file installs are lock-free CAS; the locks remain for the
  COW sentinel protocol (`cow_write_fault`) and leaf-absent table
  creation (huge split/promotion — see §16.14). Never take one while
  holding `FRAME_ALLOCATOR` or `process.lock()` (that inverts PT →
  FRAME). Detail lives in §16.14 only; do not duplicate it here.
  Established: `memory/space.rs` per-table lock array.
- **Packed `sched_state` word (`Thread.sched_state: AtomicU32`, Ferrite shape):**
  `(State, on_cpu)` in one CAS word (New=0 Runnable=1 Running=2 Sleeping=3
  Dead=5 × OFF=0 ON=1 WAKE_PENDING=2) is the SINGLE truth for enqueue
  eligibility. `sched_rq::enqueue` is the only CAS gate: Wake mode
  Sleeping/New→Runnable links, Running→sets WAKE_PENDING (never links);
  Preempt mode Running→Runnable links. `pick_next` transitions to
  Running+ON and clears `rq_self` (the tree's strong self-ref, set at
  enqueue). Park fallthrough transitions via `try_sleep` CAS loop
  (Slept / RacedWake / AlreadyRunnable) — never force-store Sleeping.
  Wake paths must claim via the CAS (their `pending_block` match+clear
  is payload hygiene only, not the gate). Dead is purge-only (exec
  siblings); voluntary exit never marks Dead. Established:
  `sched_rq.rs` (pack_state/try_sleep), `smp.rs` park fallthrough.
- **RB owner-tag membership (`RbLinks.owner`):** `RbLinks.in_tree` is a
  node-local flag visible across all per-CPU run queues, so `in_tree`
  (and `RbTree::contains`) only proves the node is in *some* tree, not
  *this* tree. `RunQueue::enqueue` stamps `g.rb.owner = &self.tree as *const _ as u64`
  (and `RbTree::erase` clears it to `0`). Any cross-CPU removal loop
  (such as `purge_threads_from_queues` calling `rq.remove(h)`) must
  verify `g.rb.in_tree && g.rb.owner == (&self.tree as *const _ as u64)`
  before calling `self.tree.erase(node)` and clearing `rq_self`.
  Established: `sched_rb.rs:RbLinks` / `RbTree::erase`;
  `sched_rq.rs:RunQueue::enqueue` / `RunQueue::remove`.
  **If you break this:** `erase()` on a non-owning tree splices the
  node's real links into the wrong tree and underflows that tree's `len`
  (wrapping `len` to `0xffff...`, producing link cycles and
  `collect_nodes` capacity-overflow panics during teardown).
- **COM1 deferred-wake discipline (`COM1_WAKE_DIRTY`):**
  `com1_interrupt_handler` (IRQ context) must **only** drain the UART
  FIFO (`0x3F8`) into `tty::input_byte(1, byte)`, queue any non-`None`
  `tty::Action` into `COM1_ACTIONS`, and set
  `COM1_WAKE_DIRTY.store(true, Release)` before EOI. It must **never**
  acquire `SCHEDULER`, drain wait queues, or dispatch TTY signals
  (`sys_kill_pgrp` → `PROCESS_TABLE`/`SCHEDULER`) in IRQ context. The
  idle-service half (`service_com1_wakeups`, called from `cpu_idle_loop`
  in process context with no locks held) swaps `COM1_WAKE_DIRTY`, runs
  `wake_keyboard_waiters()` and `wake_pipe_waiters()`, and dispatches
  `COM1_ACTIONS` via `tty::dispatch(a, 1)`.
  Established: `interrupts.rs:com1_interrupt_handler` /
  `service_com1_wakeups`; `smp.rs:cpu_idle_loop`.
  **If you break this:** taking `SCHEDULER` or `PROCESS_TABLE` inside
  `com1_interrupt_handler` while an interrupted context or peer core
  holds locks causes `SPIN DEADLOCK` panics.

**Exception:** `exit_current_thread` takes `PROCESS_TABLE` briefly,
drops it, then takes `process.lock()`, drops it, then takes `SCHEDULER`.
This is safe because `PROCESS_TABLE` is never held across a scheduling
boundary. Established: `tasks.rs:503-519`.

---

## 2. Interrupt Disable/Enable

The kernel uses a cooperative interrupt-masking model. Spinlocks
automically disable interrupts on acquire and restore on release.

**Rules:**
- `SpinLock::lock()` calls `cli()`; `Drop` calls `sti()` only if
  interrupts were enabled before lock.
  Established: `spinlock.rs:27-28, 103-105`.
- `syscall_entry` enters with `IF=0` (masked by `IA32_FMASK = 0x200`), and
  `syscall_rust_handler` enables interrupts (`sti()`) for the syscall body
  (like Linux) and disables them (`cli()`) before returning to `syscall_entry`.
  Spinlocks (`SpinLock::lock()`) disable interrupts (`cli()`) while held and
  restore `IF` on `Drop` (`spin_lock_irqsave` semantics).
- `cpu_idle_loop` calls `sti()` before `hlt`. Required so the LAPIC
  timer or any IRQ can retire the `hlt`.
  Established: `smp.rs:601-604`.
- `ap_entry` calls `sti()` before entering `ap_idle_loop`.
  Established: `smp.rs:361`.
- Timer/keyboard/COM1 IDT entries are **interrupt gates** (`type_attr
  = 0x8E`), which auto-clear `IF` on entry. No handler needs to
  explicitly `cli()`.
  Established: `idt.rs:32`.

**If you break this:** you either deadlock (spinlock held across an
interrupt that tries the same lock) or you lose IRQs (IF never
re-enabled after a handler). Both are fatal and non-deterministic.

---

## 3. Timer — One-Shot with Rearm

The LAPIC timer is configured in **one-shot mode**, not periodic.
Every timer interrupt handler must re-arm the timer.

**Rules:**
- `lapic_timer_start` writes `LAPIC_LVT_TIMER = vector` (bit 17 = 0
  = one-shot). Established: `apic.rs:148-151`.
- `timer_rust_handler` must call `lapic_timer_rearm()` after `lapic_eoi()`
  and before scheduling work. Removing the rearm call dead-stalls the
  kernel — the timer fires once and never again.
  Established: `time.rs:204-206`.
- `yield_rust_handler` does **NOT** call `lapic_eoi()` or rearm — it
  handles `int 0x81` (software interrupt, no LAPIC involvement).
  Yield-vs-timer discrimination at tick entry is return-address-based
  (see §16.15).
  Established: `time.rs:192-196`.
- EOI order: `lapic_eoi()` → `lapic_timer_rearm()` →
  `timer_tick_on_core()`. This is the SDM-recommended sequence.
  Established: `time.rs:204-206`.

**If you break this:** the kernel either deadlocks (no timer = no
preemption) or floods with interrupts (rearm called twice = double-fire).

---

## 4. Context Switch Frame Layout

The timer/yield interrupt handlers save and restore exactly 15 GPRs
(r15..rax) on the kernel stack, followed by the CPU's iretq frame
(RIP, CS, RFLAGS, [RSP, SS]).

**Rules:**
- The GPR save order in `timer_interrupt_handler` and
  `yield_interrupt_handler` is: r15, r14, r13, r12, r11, r10, r9, r8,
  rbp, rdi, rsi, rdx, rcx, rbx, rax. The restore is the exact reverse.
  Established: `time.rs:102-116` (push), `time.rs:120-134` (pop).
- `CpuContext` (`tasks.rs:100-109`) is `#[repr(C)]` with fields in
  this same order. Any code that reads/writes the frame via
  `CpuContext` must match this layout exactly.
- `thread.stack_ptr` points to the rax slot (lowest address). The
  iretq frame starts at `stack_ptr + 15*8 = stack_ptr + 120`.
- For **user-mode** interrupts, the CPU pushes 5 words (RIP, CS,
  RFLAGS, RSP, SS). For **kernel-mode** interrupts, only 3 words
  (RIP, CS, RFLAGS). `can_deliver()` checks `CS == USER_CODE_SELECTOR`
  to distinguish. Signals are only delivered on user-mode frames.
  Established: `tasks.rs:618-626`.

**If you break this:** `iretq` returns to garbage addresses, or signal
delivery corrupts the user's register state.

---

## 4b. `swapgs` on every `extern "x86-interrupt"` handler entering from user mode

Rust's `x86-interrupt` ABI does **not** emit `swapgs`. The IDT entries
are interrupt gates (auto-clear IF), but GS is left exactly as the user
had it. Any `x86-interrupt` handler that can fire from user mode must
swap GS on entry and again on every exit path that returns to user via
`iretq`. Panicking handlers don't need it.

**Rules:**
- On entry, check `(stack_frame.code_segment & 3) == 3`. If true, swapgs.
- Save the `from_user` flag; mirror the swapgs on **every** `return` path.
- If the handler exits via `switch_to_stack_and_iretq` (e.g. calling
  `exit_current_thread`), that helper does its own swapgs when returning
  to user — entering the same handler with swapgs + exiting via that
  helper = 2 swaps, balanced. Don't add a third.
- Established: `interrupts.rs:104-152` (page fault handler).
- The timer/yield naked handlers in `time.rs` already do their own
  conditional swapgs. The `x86-interrupt` keyboard/COM1 handlers do it
  too. They are correct.

**If you forget:** After one user PF that triggers
`exit_current_thread`, `KERNEL_GS_BASE` ends up holding whatever the
user's GS was (often 0). The next `syscall` on that core tries to write
`gs:[8]` (= `0x8`), faults in the kernel, and panics with `cr2=0x8,
err=0b1010`. Symptom: doom (or any SIGSEGV-ing user process) leaves the
core stuck on every subsequent syscall.

---

## 5. `current_thread()` Returns a Clone

`current_thread()` returns `Option<Thread>` (a **clone**, not a
reference). The `Thread` struct contains `Arc<SpinLock<Process>>`, so
the process is shared. But any **value field** (fs_base, sigmask,
pending, etc.) mutated on the local clone is **lost** unless
`set_current_thread(Some(t))` is called to write it back.

**Rules:**
- After mutating any `Thread` field on a local variable obtained from
  `current_thread()`, always call `set_current_thread(Some(t))` before
  returning from the syscall.
  Established: `tasks.rs:324-333`.
- Never call `current_thread()` while holding `CPUS[cpu_id]` — it
  re-locks the same spinlock and deadlocks.
  Established: `spinlock.rs:29-37` (non-reentrant).

**If you break this:** either the change is silently lost (fs_base not
set, signal mask not updated) or the kernel deadlocks.

---

## 6. Execution Trail — kernel_main to First User Instruction

The boot-to-userspace path must remain deterministic and
uninterruptible until the first `iretq` to user mode.

**Trail:**
1. `kernel_main` → `kernel::init` (GDT, IDT, syscalls, FRAME_ALLOCATOR).
2. `pci::init` → `fs::mount_root` → `smp::boot_aps`.
3. `init_lapic()` → `lapic_timer_start()` (BSP timer).
4. `exec_initrd(path)` → `fs::lookup` → `load_elf` → `load_image`
   (map PT_LOAD segments) → `apply_relocations` (fix up GOT for PIE) →
   `prepare_user_stack` (build auxv) → `register_exec_thread` (create
   Thread with `stack_ptr=0`) → `write_cr3(new_pml4)` →
   `execute_and_resume(entry, stack)`.
5. `execute_and_resume` saves callee-saved regs to `SHELL_CTX`, calls
   `jump_to_user_mode`.
6. `jump_to_user_mode` builds iretq frame (SS, RSP, RFLAGS=0x202, CS,
   RIP=entry), clears GPRs, `iretq` → **first user instruction**.

**Rules:**
- Relocations for PIE binaries must be applied **after** segments are
  mapped but **before** `update_prot_4k` strips WRITABLE from reloc
  target pages. If pages are already read-only, the write faults in
  supervisor mode and panics. Established: `loader.rs:216`.
- `register_exec_thread` creates the initial thread with `stack_ptr=0`.
  The first timer tick sets it to the real value. The thread is never
  enqueued with `stack_ptr=0` — it's installed as `current` directly.
  Every pick funnel additionally gates on `resume_frame_usable`
  (smp.rs: zero/unaligned/non-kernel sp rejected; kernel-CS rip must
  be at/above the kernel text base; user-CS rip!=0 with canonical
  rsp/ss), the exit funnel checks before its iretq, and the exec
  morph tail shape-checks its stamped frame -- belt-and-suspenders
  over BADRIP2 in `resume_with_signals`.
  Established: `tasks.rs:431`; `smp.rs:resume_frame_usable`.

**If you break this:** the user binary runs with an unpopulated GOT
(all function pointers are null), causing an infinite loop or fault
in libc init. This is the symptom: only `arch_prctl` fires, then
silence.

---

## 7. LAPIC Initialization

The LAPIC must be explicitly enabled before the timer is started.

**Rules:**
- `init_lapic()` sets `APIC_BASE_ENABLE` (bit 11) in the MSR and
  `SVR_APIC_ENABLE` (bit 8) in the Spurious Vector Register.
  Established: `apic.rs:62-67`.
- On the BSP, `init_lapic()` is called **before** `lapic_timer_start()`.
  Established: `main.rs:41-45`.
- On APs, `init_lapic()` is **not** called (relies on QEMU
  enabling the APIC at reset). On real hardware, APs must call
  `init_lapic()` before `lapic_timer_start()`.
  Established: `smp.rs:352` (missing — see TODO).
- `calibrate_lapic()` is a **stub** that stores `LAPIC_TICKS_PER_MS =
  1_000_000`. It is **never called**. If wired up with a different
  value, the timer period changes by that factor. The default
  `1_000_000` with divide-by-1 gives ~1ms on QEMU's 1GHz LAPIC.
  Established: `apic.rs:156-163`.

**If you break this:** the timer either never fires (APIC disabled) or
fires at the wrong rate (wrong calibration constant).

---

## 8. Signal Delivery — Only on Return to User Mode

Signals are delivered only when the saved interrupt frame has
`CS == USER_CODE_SELECTOR` (0x23). Kernel-mode frames skip delivery.

**Rules:**
- `can_deliver(sp)` checks `ctx.cs == USER_CODE_SELECTOR`. If the
  frame is a kernel frame, signals are deferred until the next
  user-mode boundary.
  Established: `tasks.rs:618-626`.
- `resume_with_signals` is called on every dispatch path (timer tick,
  yield, run_thread_on_core, exit). It either returns `Some(sp)` (no
  signal or handler installed) or `None` (SIG_DFL termination). The
  caller must handle `None` by calling `exit_current_thread`.
  Established: `tasks.rs:819-827`.
- `Delivery::Die(code)` carries the signal number + 128. Call sites
  must propagate `code`, not hardcode `128 + 2`.
  Established: `tasks.rs:717-719` (bug at `smp.rs:448, 493, 519` —
  hardcodes `128+2` instead of propagating `code`).
- **Exec boundary death for running siblings (`purge_killed`):** in
  `sys_execve_path`, the exec'ing thread removes sibling threads from
  `p.threads` and calls `purge_threads_from_queues`. Classification is
  by guard-holding risk, not just `ST_RUNNING` (Batch II purge-class,
  2026-12-11): **Dead-class** -- removed from run/wait queues, marked
  `ST_DEAD` via `sched_rq::mark_dead`, `purge_done` set when not
  current -- only for siblings provably guard-free: `ST_SLEEPING` on
  `purge_dead_eligible` park variants (Keyboard/Input/Pipe/Child/Vfork/
  Futex/Syncobj/Epoll/JobControl/VirtgpuFence/SocketWait -- every park
  site drops its guards before parking), already-`ST_DEAD`, and not
  current on any CPU. **Boundary-class** (everything else: `ST_RUNNING`,
  `ST_RUNNABLE`, `ST_NEW`, `ST_SLEEPING` on `Sleep`/`IoWait`/`None`):
  `purge_killed = true` + `WAKE_PENDING` only -- no retains, no RQ erase,
  no `mark_dead` -- because the sibling must reach its user boundary to
  drop constructed guards; a Dead-erased guard-holder leaks the lock
  forever (the `FRAME_TO_KEY`/`BLK_DEV` wedge class). `pending_block` is
  cleared only for `ST_RUNNING`.
  the next user-mode boundary (`can_deliver(sp)` true in
  `resume_with_signals`), `t.purge_killed` returns `Err(PURGE_KILLED)` so
  `timer_tick_on_core` / `exit_thread_internal` exits the sibling
  **thread-only** (`was_purged` suppresses last-thread teardown, because
  the exec'ing thread owns all old-image mm/fd teardown and morphs the
  same `Process`).
  Established: `arch/x86_64/syscalls/proc.rs:sys_execve_path`;
  `tasks/wait.rs:purge_threads_from_queues`;
  `tasks.rs:resume_with_signals` / `exit_thread_internal`;
  `smp.rs:timer_tick_on_core`.
  **If you break this:** marking a running sibling `ST_DEAD` mid-syscall
  deadlocks other cores on leaked spinlocks (`FRAME_ALLOCATOR`), while
  letting a `purge_killed` sibling take the last-thread exit branch
  marks the newly exec'd `Process` `Zombie`, steals its fd table, and
  destroys its address space under the exec'ing thread.

**Formal verification (Verus, AGENTS.md §13):**
- `can_deliver_never_kernel()` — `can_deliver` returns false for `CS == 0x8`.
- `can_deliver_always_user()` — `can_deliver` returns true for `CS == 0x23`.
- `die_code_is_128_plus_sig()` — `die_code(sig) == 128 + sig`.
- `die_code_min_129()` — die code >= 129 for sig >= 1.
- `ready_excludes_masked()` — `ready & sigmask == 0` (blocked signals never delivered).
- `die_code_only_for_fatal()` — die code only used for fatal signals.
- `stop_not_kill()` — job-control stop signals are not SIGKILL.
- `sigcont_not_kill()` — SIGCONT is not fatal.
- `die_codes_distinct()` — distinct fatal signals have distinct die codes.
- 30 proofs, 0 errors.

**If you break this:** either signals are delivered in kernel mode
(corrupting the kernel stack) or the wrong exit code is reported.

---

## 9. CR3 and Address Space

Each `Process` has its own PML4 (top-level page table). `process.cr3`
holds the physical address. Context switch compares and conditionally
flushes.

**Rules:**
- `write_cr3` is only called when `read_cr3() != target_cr3`. This
  avoids unnecessary TLB flushes when switching between threads of
  the same process.
  Established: `smp.rs:429-431, 500-502` (timer tick),
  `tasks.rs:554-557` (exit).
- `exec_initrd` switches CR3 to `new_pml4` **before** loading segments,
  so `load_image`'s `mapper_for(read_cr3())` operates on the user
  address space.
  Established: `exec.rs:70-72`.
- `KERNEL_CR3` is used when no user thread is running (idle loop).
  Established: `smp.rs:418-420, 460-462, 570-572`.

**If you break this:** either the kernel writes to the wrong address
space (corrupting another process) or performs unnecessary TLB flushes
(degraded performance).

---

## 10. Determinism Principles

These are the meta-rules that the specific invariants above serve.

1. **Every execution path is a trail.** From `kernel_main` to the first
   user instruction, from a syscall entry to its return, from a timer
   interrupt to `iretq` — every step must be traceable. No hidden
   state, no "magic" jumps. If you can't draw the control flow on
   paper, it's wrong.

2. **No hidden preemption.** Interrupts are disabled in syscall
   handlers and spinlock-held regions. The only place a syscall
   voluntarily yields is `block_current_thread` (with `sti; int 0x81`).
   Everywhere else, the syscall runs to completion atomically.

3. **Lock ordering is total.** There is one global order for all
   spinlocks. No lock is ever taken in reverse order. This eliminates
   one entire class of non-deterministic deadlocks.

4. **The timer is the heartbeat.** The LAPIC timer drives preemption.
   It fires in one-shot mode and must be re-armed every tick. If the
   rearm is removed, the kernel freezes. If the timer fires too fast,
   the kernel floods. The calibration constant must match the LAPIC
   bus clock.

5. **Thread state lives on the kernel stack.** `stack_ptr` points to
   the saved `CpuContext` on the thread's kernel stack. There is no
   separate "thread context" struct. This avoids dual-representation
   bugs. The only exception is `fs_base` (stored in the `Thread` struct
   and restored via `wrmsr` on dispatch).

6. **`current_thread()` returns a clone.** Mutations need write-back.
   This is a deliberate trade-off (no lifetime gymnastics in no_std)
   but a persistent footgun. If you forget `set_current_thread`, the
   change is silently lost.

---

## 11. Socket Peer Credentials (`SO_PEERCRED`) and Netlink Dumps

AF_UNIX connected sockets track peer credentials `(pid, uid, gid)` for
`SO_PEERCRED`, which must return the **peer's** credentials, not the caller's —
dbus-daemon's EXTERNAL auth compares the uid the client claims against the
accepted socket's value. Both directions are installed:
- **Accepted (server) end:** the connector's creds, captured at `sys_connect`,
  queued in the listener's `pending`, installed by `sys_accept4`.
- **Connecting (client) end:** the *listener's* creds. The binder's cred is
  captured into `SockInner.own_cred` at `sys_bind` and installed as the client
  socket's `peer_cred` when `sys_connect` completes the transition to
  `Connected`. (Documented approximation: a listener fd created/passed before
  `bind` reports the binder's cred, not a later listener's.)
- **`socketpair()` ends:** the creator's creds on both ends.

**Rules:**
- `SockInner` carries `peer_cred: Option<(u32, u32, u32)>` (the peer, for
  `SO_PEERCRED`) and `own_cred: Option<(u32, u32, u32)>` (this socket's
  binder/creator cred), where the triple is `(pid, uid, gid)`. Both default
  `None` at `sys_socket`. The pid stored is the global kernel pid; there is no
  pid-namespace translation on this path.
- `sys_bind` (AF_UNIX arm) captures the binder's cred from `current_thread()`
  and sets `own_cred = Some(..)` when it installs `Listening`. It is the only
  site that constructs `Listening`, and only from `Unbound`.
- `sys_connect` (AF_UNIX) captures the connector's cred and pushes it into the
  listener's `pending` queue as `(stream, client_end, cred, client_addr)`
  (rejecting with `ECONNREFUSED` when `pending.len() >= backlog`), **and**
  installs the listener's `own_cred` (falling back to `(0,0,0)` if the listener
  somehow has none) as the client socket's `peer_cred`. Never install the
  client's own cred on the client end — that launders the old fallback bug
  into a formally-satisfying wrong answer. `sys_connect` applies no
  precondition on the client socket's prior kind; it overwrites it.
- `sys_accept4` pops the cred from `pending` and sets the accepted socket's
  `peer_cred = Some(cred)`; its `own_cred` copies the listener's.
- `sys_getsockopt(SO_PEERCRED)` returns `peer_cred` when `Some`, else falls
  back to `current_thread()` creds. After the C3 fix every `Connected`
  AF_UNIX socket has `Some` by construction at all three sites, so the
  fallback is unreachable for connected AF_UNIX sockets; it remains only for
  netlink/inet and non-connected sockets, which have no peer.
- `sys_socketpair` sets `peer_cred = own_cred = Some(current_cred)` on both
  ends (both belong to the caller).
- `sys_getsockname` on a netlink socket reports the socket's own bound port id:
  the AF_NETLINK arm writes `nl_pid` = the current process's pid (autobind) and
  `nl_groups = 1`. The `nl_pid == 0` rule applies instead to the *source* address
  of kernel-sent messages: both recv paths fill `pid = 0` (and `groups = 0`) —
  the `recvfrom` source address and the `recvmsg` message name — which is what
  glibc's `__check_pf` filters (it skips replies whose source port is nonzero).

**Established:** `crates/kernel/src/arch/x86_64/syscalls/net.rs`
- `SockInner` struct (`:109`, `peer_cred :119`, `own_cred :123`)
- `sys_bind` AF_UNIX arm (`:903`; binder cred captured `:966`, `own_cred`
  installed `:977` with `Listening`)
- `sys_connect` AF_UNIX branch (`:1082`; pending push `:1235`, listener
  `own_cred` read `:1228`, client `peer_cred` installed `:1257`)
- `sys_accept4` AF_UNIX branch (`:1276`; accepted `peer_cred` `:1452`)
- `sys_socketpair` (`:2495`; both ends `:2517-2518`)
- `sys_getsockopt` SO_PEERCRED arm (`:2545`)
- `sys_getsockname` AF_NETLINK arm (`:2793-2806`; function at `:2742`) — own
  `nl_pid` = current pid, `nl_groups = 1`
- netlink source-address fill (`pid = 0`, `groups = 0`): `sys_recvfrom`
  (`:1775-1779`), `sys_recvmsg` (`:2295-2299`)

**Enforcement:** by construction at the three `SockKind::Connected` sites
above (`sys_connect` client end, `sys_accept4`, `sys_socketpair`) plus the
`own_cred` capture in `sys_bind`. No runtime `verify_*` checker exists for
these invariants — `grep "fn verify_"` over `net.rs` returns nothing; an
earlier revision of this section cited `verify_peer_cred_connected()`,
`verify_sock_kind_transition()`, `verify_stream_buffers()`,
`verify_listening_pending()` and `verify_sock_invariants()`, none of which
ever existed. The backlog bound (`pending.len() < backlog` at connect,
clamped `1..=128` at listen) and the head-cred install at accept are the
payload facts; "Connected is terminal" holds only by enumeration of the
kind-writing sites, not by a runtime transition guard. The Verus model in
`crates/kernel-spec/src/sockets.rs` states these construction relations
over a payload-carrying miniature (unlinked per §13/C1); buffer accounting
and SCM_RIGHTS are not modelled there.

**If you break this:** dbus-daemon EXTERNAL auth fails (`REJECTED`), the portal
never reaches `RequestName`, and `xdg_portal_bus` fails. Non-loopback netlink dumps
without `NLMSG_DONE` cause glibc `__check_pf` to hang forever in `getaddrinfo`.

---

## 12. Mount Namespace Invariants

Mount namespaces control filesystem visibility per process. `unshare(CLONE_NEWNS)`
creates a new namespace; `mount()`, `umount2()`, `pivot_root()`, `chroot()` modify it.
Bubblewrap depends on this subsystem.

**Rules:**
- `resolve_mount_in()` returns the longest-matching mount; on a tie (same mountpoint
  length), the **last** entry wins because `mount_add` appends and Linux stacks new
  mounts on top of older ones at the same point. `pivot_root(".", ".")` relies on
  this: the old-root layer is appended after the new tree and must be visible until
  detached by `umount2("/", MNT_DETACH)`.
- `MountNamespace::clone_from()` produces a namespace whose mount list is identical to
  the source — same mountpoints, roots, flags, layers, and order. The `Vec` is
  independent (Arc clones share data, but the Vec is separate).
- `pivot_mounts(new_root, put_old)`: mounts under `new_root` get `new_root` prefix
  stripped and become `/`-prefixed; mounts not under `new_root` move under `put_old`.
  For `pivot_root(".", ".")` (put_old == `/`), old-tree mounts keep their paths and
  are all tagged with the same layer id; a single `umount2("/", MNT_DETACH)` removes
  them all. New tree precedes old tree in the Vec.
- `open_count` (AtomicUsize) is never negative; `record_open()`/`record_close()` are
  balanced. `mount_remove` returns EBUSY when `open_count > 0` and not `MNT_DETACH`.
- Removing `/` with `layer != 0` (pivot_root stacked layer) removes the entire layer,
  not just the topmost entry. Removing `/` with `layer == 0` and only one entry is
  EINVAL (no root left).

**Established:** `crates/kernel/src/fs/mount.rs`
- `resolve_mount_in()` — longest match, last-on-tie
- `MountNamespace::clone_from()` (`crates/kernel/src/fs/ns.rs:167-177`) — Arc-clones each entry in order into a fresh `Vec`
- `pivot_mounts()` — new tree before old tree, correct path transformations
- `mount_remove()` — layer detachment, EBUSY check
- `mount_add()` — appends (stacking semantics)
- `set_mount_flags()` — `mount_setattr` syscall

No runtime `verify_*` checkers exist for these invariants; they hold by
inspection of the kernel code above, not by any debug-build checker.

**If you break this:** bubblewrap's `unshare(CLONE_NEWNS)` + bind mounts +
`pivot_root` + `umount2(MNT_DETACH)` sequence fails. Files appear at wrong paths
or not at all. Root appears missing after pivot.

---

## 13. Verus Formal Verification Framework

The kernel uses [Verus](https://verus.tools/) (an SMT-backed verifier for Rust)
to formally prove kernel invariants. Verus modules live in
`crates/kernel-spec/src/` and are compiled separately from the kernel (they do
not affect the kernel binary).

**Modules:** (all seventeen in `crates/kernel-spec/src/`; counts are Verus
`verified` per module — first nine from the 2026-12-05 Task 6 run, next seven
added 2026-12-08, `sched_rq.rs` added 2026-12-09)
- `signals.rs` (30) — Signal delivery invariants (AGENTS.md §8): `can_deliver` user-mode
  only (CS check + pointer/alignment guards), resume gate, `Delivery::Die(code) == 128 + sig`,
  signal mask respected, distinct die codes for distinct fatal signals.
- `mounts.rs` (4) — Mount namespace invariants (AGENTS.md §12): longest-match/last-on-tie
  over an abstract mount list, clone_from equivalence, pivot_root structure (C2 adjudication).
- `sockets.rs` (15) — Socket invariants (AGENTS.md §11): peer_cred construction relations
  over a payload-carrying miniature, backlog bound (C3/I4).
- `sysv_ipc.rs` (15) — System V IPC errno/nowait alignment with `ipc/sysv.rs` (C7).
- `epoll.rs` (25) — epoll readiness probe and interest filter, inotify arm (I3).
- `seccomp.rs` (12) — Seccomp filter stack, fail-closed model; LOG/USER_NOTIF
  action mapping + seccomp_data load bound (interpreter sequencing unmodelled).
- `virtqueue.rs` (44) — VirtQueue descriptor free-set allocation (no double-alloc,
  push_at rollback), retired-completion FIFO ordering, free-only-on-retire.
- `locks.rs` (21) — Byte-range file locks: overlap symmetry, remove_range
  coverage preservation/splitting, conflict predicate (Pid vs Ofd owners).
- `fence_outcomes.rs` (18) — VirtGPU fence outcome recording (idempotent,
  exactly-once take), release cascade set correctness, monotonic id freshness,
  CTX_BUSY issue-only-when-idle.
- `predicates.rs` (20) — faccessat class-bit rules, legacy getdents reclen
  arithmetic, PCI id-match/wildcard predicate.
- `slab.rs` (18) — Slab allocator invariants: allocation freshness, size-class
  capacity (`max(size,align)`), conservation; models the guarded contract and
  proves the raw kernel double-free duplicate-head witness (kernel now guards
  with FREE_MAGIC at `memory/slab.rs`).
- `flock_range.rs` (15) — fcntl lock range resolution (`flock_range` in
  `fsio.rs`): whence bases, negative/overflow rejection, EOF sentinel;
  syscall-info payload lengths/layout (`PTRACE_GET_SYSCALL_INFO`).
- `demand_fault.rs` (27) — Demand-fault dispatch policy (`filemmap.rs`):
  snapshot classification, same-CPU/contended => Failed (never NotFile for
  a file VMA), PROT_NONE gate, beyond-EOF rule, cache-key agreement,
  post-I/O reverification identity. Policy only — file I/O correctness is
  guest-probe territory (`demand_probe` BIGFILE_* checks).
- `sched_rq.rs` (30) — Per-CPU run-queue dispatch (`sched_rq.rs`/`sched_rb.rs`):
  (vruntime,tid) key order totality/transitivity, stopped-skip pick
  characterisation (first non-stopped in key order; None iff all stopped),
  single-owner enqueue guard no-op, tid-uniqueness preservation. Abstract
  sorted-sequence model only — RB pointer surgery and sorted-insert
  position are NOT proved (kernel `debug_validate` + host model tests cover
  the implementation); no kernel constants referenced, pins unchanged.
- `buddy.rs` (27) — Binary buddy allocator (`memory/frame.rs`):
  split halves partition the parent, pop conserves total pages,
  alloc preserves free/allocated disjointness (freshness),
  alignment in recursive int form; buddy-xor involution omitted
  (variable-shift reasoning limits in this Verus version).
- `timer_wheel.rs` (32) — Global deadline wheel + shootdown acks
  (`time.rs` TIMER_WHEEL/`expire_timers`, `smp.rs`
  shootdown_common): expiry partition (due<=now prefix, rest
  future suffix, length conservation), GLOBAL_NEXT minimality,
  wake soundness (woken => pending expired) + stale classification,
  round-completion ack coverage (cross-round acks filtered by
  round tag; no phantom completion under lock serialization).
- `sheaf.rs` (43) — Per-CPU magazine slab (`memory/slab.rs`
  PerCpuSlab): mag/depot/allocd pairwise disjoint + nodup +
  frontier bound preserved by alloc/refill/dealloc/drain;
  conservation across transitions (carve only growth, by exactly
  the chunk); double-free no-op in model (kernel panics).

**Status:** 406 verified, 0 errors across all seventeen modules (re-counted 2026-12-14; 119 from
2026-12-05 Task 6 run + 163 added 2026-12-08: virtqueue 44, locks 21,
fence_outcomes 18, predicates 20, slab 18, flock_range 15, demand_fault 27
+ 30 added 2026-12-09: sched_rq 30 + 102 added 2026-12-10: buddy 27,
  timer_wheel 32, sheaf 43 − 18 removed 2026-12-13: mount_tree 1 +
paging 8 + cred_mapping 9 deleted as duplicates — mount_tree asserted
nothing, cred_mapping had drifted stale vs `fs/ns.rs`, paging setters
already covered by `shared` host tests). The modules remain standalone
hand-copied models — not compiled or linked
against the kernel binary (audit C1) — with hand-copied constants pinned against kernel
values by `scripts/verify-verus-pins.sh` (44 checked, 0 mismatched as of
2026-12-13, including virtqueue/slab constants).
Modules verified after the list above (counts from their own verus runs;
the §13 total predates them - re-run every module for a current total):
`syncobj.rs` (32, syncobj timeline/wait/signal/eventfd), `vma_gap.rs` (5,
mmap gap search: in-bounds, disjoint, no starvation), `mm_rwlock.rs` (22,
mm reader table incl. the full acquire/release/reclaim algebra),
`shootdown.rs` (26, now covering the real completion protocol: round-tagged
acks, sticky completion, dirty-slot freezing, seqlock payload, pcid/gen
packing - plus the original PCID-slot invariant), `seccomp_inherit.rs` (21, per-thread seccomp inheritance: clone/fork copy, exec keeps, TSYNC atomic, no cross-thread leakage), `pipe_model.rs` (55, pipe FIFO/data-before-EOF/EOF-iff-empty-and-closed/park-wake/ESPIPE semantics), `teardown_put.rs` (36, address-space teardown ref conservation: puts+leaks==leaves, leak only on failed flush, whole-AS loss witnesses for the ~387k leaked-page modes), `dsocache_lifetime.rs` (16,
DSO cache frame lifetime + flush-before-free: F4 deferred puts, F2 round
tags, I2 eviction, I4 timeout leak, with witness traces refuting the pre-fix
designs), `tty_canon.rs` (13, canonical line discipline
delivery/wake invariant), `mqueue.rs` (63, POSIX mqueue park/wake: no lost
wake via baseline-before-recheck, no over-provision, FIFO within priority and
priority order, park holds no lock, timeout/signal escapes; headline
`trace_keeps_invariants`). Note `sheaf.rs` and `slab.rs` have also grown
since the counts above (49 and 22 at last run).

Task 7 Step 8 (full verification) remains open and may adjust these deltas.

**Rules:**
- Verus modules use `verus!` blocks with `use vstd::prelude::*;`.
- Proofs use `by (compute)`, `by (bit_vector)`, or `by (linear_arith)` tactic hints.
- Quantifiers need `#[trigger]` annotations on the trigger terms.
- `Seq<char>` does not implement `Clone`, `Copy`, `PartialEq`, or `Eq` — use
  `u64` IDs or compare fields individually.
- Run verification with:
  `/home/jyash8/.cargo/bin/verus crates/kernel-spec/src/<module>.rs --verify-root`

**If you break this:** a Verus proof failure means an invariant is not guaranteed
for all inputs — not necessarily a runtime bug, but a gap in the formal guarantee.

---

## 16. Undocumented-but-Load-Bearing Invariants

The invariants in §1–§15 are stated. These are **not**: they are assumptions
the code depends on, which are enforced only by a constant happening to be
right today. Each was verified against the current tree. A change to any of
them fails silently, or fails as an unrelated-looking fault far from the cause.

---

### 16.1 AP trampoline slot offsets are build-derived, not hand-computed

`trampoline.rs` patches three u64 slots in the assembled trampoline blob
(`entry_slot`, `cr3_slot`, `stack_slot` in `trampoline.asm`):

```rust
pub const BLOB_ENTRY_OFF: usize = trampoline_offsets::ENTRY;
pub const BLOB_CR3_OFF:   usize = trampoline_offsets::CR3;
pub const BLOB_STACK_OFF: usize = trampoline_offsets::STACK;
```

The offsets are **derived at build time**, not hand-maintained:
`crates/kernel/build.rs` assembles `trampoline.asm` with `nasm -f bin -l`
(emitting a listing), looks each slot label up in that listing, and
asserts every offset is 8-aligned, wholly inside the blob, and that the
three slots are adjacent — then writes the generated
`trampoline_offsets.rs` (`ENTRY`/`CR3`/`STACK`) into `OUT_DIR`, which
`trampoline.rs` `include!`s. There is a single source of truth (the `.asm`
labels); the Rust constants and the assembler layout cannot diverge
silently. (Values are unchanged at 0xA8/0xB0/0xB8 as of this writing,
but that is now an output, not an edit site.)

**Rules:**
- Never hand-edit the generated offsets or reintroduce literal slot
  constants in `trampoline.rs`. Any edit to `trampoline.asm` is safe to
  make layout-wise — the build re-derives the offsets — but it must keep
  the `entry_slot`/`cr3_slot`/`stack_slot` labels, 8-alignment,
  in-blob bounds, and adjacency, or the build asserts fail. Fix the
  `.asm`, not the generated file.
- `gdt_desc` computes its own base as `gdt` with an *absolute* reference
  (`dd gdt`) and relies on the blob being linked with `ORG=0x8000`. If the
  blob is ever linked at a different ORG, the descriptor points at the wrong
  place — this is why `nasm -w+implicit-abs-deprecated` is only a warning here.

**If you break this:** a renamed/misaligned/non-adjacent slot is a build
failure in `build.rs` (loud, at compile time) rather than APs jumping to
garbage after INIT-SIPI. If the asserts are removed, the old failure mode
returns: APs triple-fault or jump into random kernel memory, and with
`smp: 2` the symptom is a hang during `boot_aps`, not a crash attributable
to the trampoline.

### 16.2 `MAX_CPUS` bounds every per-CPU array, and QEMU must be run under it

`MAX_CPUS = 4` in `smp.rs`, and `CPUS`, `CPU_APIC_IDS`, `IDLE_STACK_TOPS`, and
`CpuStateArray` are all fixed-size arrays of that length. `detect_cpu_count()`
counts MADT entries and stores CPU index only `while count < MAX_CPUS`
(`smp.rs:130`) — the `count += 1` is outside the bound, so discovery does not
stop, it just stops *recording*.

Separately, `APIC_ID_TO_CPU_INDEX` is `[AtomicU8; 256]` indexed by **raw
apic_id**, and `smp.rs:133` writes `APIC_ID_TO_CPU_INDEX[apic_id as usize]`
with no bound check.

**Rules:**
- The test harness runs `-smp 2` (`qemu.rs:20`) against `MAX_CPUS = 4`. Do not
  raise `-smp` above `MAX_CPUS` to "test SMP harder" without raising
  `MAX_CPUS` first. Above 4 CPUs, `CPUS[k]` for the 5th index does not exist,
  and the `CPUS` array is indexed by kernel CPU index throughout.
- Only 8-bit (xAPIC) APIC IDs are supported. A machine presenting an APIC ID
  ≥ 256 would index out of bounds at `smp.rs:133`. There is no runtime guard.
- `MAX_CPUS` is a compile-time constant baked into array types, so raising it
  changes the size of several statics. It is not a runtime knob.

**If you break this:** with more CPUs than `MAX_CPUS`, the extra cores are
discovered but get no `CPUS[]` slot, so `timer_tick_on_core` on them indexes
past the array — memory corruption whose symptom appears on a *different*
core than the cause.

### 16.3 The BADRIP kernel-text bounds are linker-derived

`ktext_bounds()` (`tasks.rs`) reads `__kernel_text_start` / `__kernel_text_end`
from `kernel.ld` - the same symbols the linker emits - and is used by the
BADRIP checks (`resume_frame_usable`, the exit funnel) to `panic` on a
kernel-mode RIP outside the kernel's own text. The old hand-maintained
`KTEXT_START`/`KTEXT_END` constants were DELETED (2026-12-21): the fallback
constant was ~2.9 MiB stale, and a stale bound turns every dispatch into a
BADRIP panic under load.

**Rules:**
- Never reintroduce a hand-written text bound. If a new address range is
  needed, add it as a separate accepted range sourced from the linker or the
  module loader.
- The window is deliberately the kernel's own `.text` only. A loadable-module
  window (see `docs/module-system.md` §12.1) must be a **separate** accepted
  range, not a widening of this one - widening would mask a genuine wild
  pointer into kernel data.
- User frames (`cs == 0x23`) are exempt; only `cs == 8` is checked.

**If you break this:** a stale bound panics every scheduler dispatch; a
too-wide one silently accepts corruption.

### 16.4 Slab size classes: allocations over 2048 bytes take a different path

`BLOCK_SIZES = [16, 32, 64, 128, 256, 512, 1024, 2048]`
(`memory/slab.rs:6`). `list_index` returns `None` for anything larger, and
those go to `fallback_alloc` → `LinkedListAllocator::allocate_first_fit`
bump-style allocation.

**Rules:**
- Adding a size class changes the meaning of the array indices in the free
  lists, so it is not a purely additive change. `list_heads` is indexed by
  position in `BLOCK_SIZES`.
- The `assert!`s at `slab.rs:127-128` require `size_of::<ListNode>()` and its
  alignment to be ≤ the *smallest* class. They are debug asserts, so this is
  not checked in release.
- `layout.size().max(layout.align())` is what selects the class, not
  `layout.size()` alone. An over-aligned allocation can land in a larger class
  than its size implies.
- A separate tracer fires for `size() >= 1 MiB` (`slab.rs:63`) — that is a
  diagnostic threshold, **not** an allocation limit. There is no large-allocation
  cap; the fallback just consumes the heap until it fails.

**If you break this:** an over-aligned `alloc` silently returns a block from
the wrong class, and the mismatch surfaces later as corruption in whatever
assumed the requested alignment.

### 16.5 HHDM and the `phys_offset` convention: physical memory is mapped twice

`HHDM_BASE = 0xffff800000000000` maps **all** physical memory, so any physical
address is valid as `HHDM_BASE + phys`. `Mapper::new_with_offset` carries this
`phys_offset` (`shared/src/memory/mapper.rs:22`) and every page-table walk
re-adds it (`table_from_phys`).

**Rules:**
- A `PhysAddr` is **never** dereferenced directly. It must be offset by
  `HHDM_BASE` first. `space.rs:236` reads
  `let phys_offset = HHDM_BASE.0;` for exactly this.
- The high half of a PML4 is the kernel's, and that split is load-bearing:
  `create_address_space` copies entries **256..512** from the current CR3 into
  the new table, so a fresh address space inherits the kernel's mappings and
  therefore stays kernel-accessible (`space.rs:96`). `fork_address_space`
  additionally copies entries 0..256 for the user half. Any code building a
  new address space must preserve the 256 boundary — a table that copies the
  user half but not the kernel half faults on every kernel address, and one
  that copies all 512 shares user pages it should not.
- This is also why a module or heap address must be checked against HHDM's
  covered range before being treated as unambiguous — see
  `docs/module-system.md` §4.

**If you break this:** dereferencing a raw `PhysAddr` faults in supervisor
mode at an address that looks like a wild kernel pointer.

### 16.6 The kernel heap is outside the `code-model=kernel` sign-extendable range

`HEAP_START = 0xFFFF_9000_0000_0000` (`memory/heap.rs:10`), 256 MiB. This is
**below** `0xffffffff80000000`, the lowest address representable as a
sign-extended 32-bit value, which is what the x86-64 `kernel` code model
assumes.

**Rules:**
- The `code-model=kernel` assumption covers kernel text and kernel data, not
  the heap. The kernel already relies on this: `HEAP_START as *mut u8` is a
  64-bit pointer.
- A 32-bit-representable pointer may **not** be used for heap memory. This is
  the constraint that fixes the loadable-module window to
  `0xffffffffa0000000` and not a `0xFFFF_B…` address.
- `R_X86_64_32S` relocations are only valid for addresses that sign-extend
  back to themselves. Any new subsystem that introduces a 32-bit relocation
  must check this.

**If you break this:** an address truncates silently, and the fault appears at
a plausible-looking low address.

### 16.7 There are two GDTs — a global singleton and a per-CPU copy

`GDT` is a global `Lazy<Gdt>` built from the global `TSS` (`gdt.rs:100`), and
`CpuLocal` *also* carries its own `gdt: Gdt` field (`smp.rs:77`), built per
core by `build_per_cpu_gdt` and installed with `load_per_cpu` (`smp.rs:241,246`).
Both exist and both are loaded with `lgdt`.

**Rules:**
- Any `lgdt` on a core must be paired with `reload_cs_after_lgdt()` on that
  core (`smp.rs:347` on the AP path). The first `iretq` after an `lgdt` would
  fault reloading `CS=0x18` from the *previous* descriptor table, because the
  far-return reload re-reads the GDT. Skipping this is the single easiest way
  to break AP bring-up.
- The per-CPU `Gdt` is an **in-memory struct referenced by descriptor**, not a
  pointer to a static. It must live in kernel memory that outlives its use —
  hence the `gdt must outlive use` requirement documented at `gdt.rs:148`. It
  lives inside `CPUS[k]`, which is a kernel static, so this holds today.
- The TSS is likewise per-CPU. Each `CpuLocal` embeds its own `tss`, and
  `build_per_cpu_gdt(tss_static)` bakes a descriptor to *that* field's address;
  the address is stable because `CPUS` is a static that never moves
  (`smp.rs:236-241`, with the safety argument in the comment). `ltr` then
  points the TR at that core's own TSS, and `rsp0` is set per core. Using the
  global `TSS` on a second core would give that core a descriptor naming the
  *first* core's TSS, so a ring-3 entry would land on the wrong stack.
- The BSP path is the exception that proves the rule: `lib.rs:110` notes
  `init_bsp()` re-`lgdt`/`ltr`s this core's own GDT, so the global `GDT` is
  effectively a bootstrap artifact. Do not add a third path that loads one and
  forgets the other.

**If you break this:** the core faults on its first `iretq` after the reload,
which reads as a mysterious userspace-entry crash rather than a GDT problem —
and if `rsp0` is wrong, it reads as stack corruption on a *different* core.

### 16.8 Syscall stack is shared per-CPU and reused across syscalls

`SYSCALL_STACK` is a single static (`syscalls/mod.rs:268`, 16 KiB). The comment
at `syscalls/mod.rs:187` records the invariant: the CPU's
`CpuState.kernel_stack` is *overwritten* with the calling thread's
`syscall_stack_top`, and **two CPUs never run syscalls on this stack**.

**Rules:**
- A syscall handler must not assume it can grow the stack. The 16 KiB budget
  is the real limit; a deep call chain in a handler overflows into whatever is
  below and corrupts the next syscall.
- Because the stack is per-CPU and reused, a handler must not leave live state
  on it across a voluntary yield. `block_current_thread` re-enters via
  `sti; int 0x81` and the resume path must reconstruct everything it needs.
- Handlers that never return are typed `-> !` (`syscalls/mod.rs:307`) so the
  dispatcher does not emit a return. This is a type-level invariant, not a
  convention.

**If you break this:** the corruption appears in an unrelated later syscall on
the same core, attributed to the wrong handler.

### 16.9 IDT is global, not per-CPU

`IDT` is a single `Lazy<Idt>` loaded once (`interrupts.rs:101`). The GDT is
per-CPU (§16.7) but the IDT is not.

**Rules:**
- The IDT descriptor points at a kernel static, so it is valid on every core
  without a reload. A **new** per-CPU IDT would need an `lidt` on each AP.
- Interrupt gate entries (not trap gates) are required for handler 0x81/yield
  and the timer: the `crt` vs `tf` bit changes whether IF survives entry
  (`idt.rs:32`, invariant 2).

**If you break this:** a core that has not loaded the IDT takes a triple fault
on its first interrupt.

### 16.10 Frame refcounts live in PageMeta (COW_COUNTS deleted)

`PageMeta.refcount` (AtomicU32, `memory/frame.rs`) counts buddy owner
(1 at alloc) + one per PTE mapping + DSO-cache residency — the Linux
`get_page`/`put_page` shape. It replaced the separate COW_COUNTS table
(sized from the bootloader memory map, §16.10's old hazard), the
COUNTED_SHARED two-scheme accounting (fork-desync class), the
PAGE_REFS alloc bitmap, and `CachedPage.refs`.

**Rules:**
- Every PTE install takes exactly one ref (demand install retains,
  fork copy adds, zero-page install adds); every PTE removal drops
  exactly one (`cow_put_page` in free_leaf/unmap, COW-break put).
  Cache residency is its own +1 taken at insert (buddy alloc ref) —
  eviction frees only at refcount==1 and drops the last via dealloc.
- Refcount adds for cache lookups happen UNDER the DSO_CACHE lock
  (add-after-unlock opens an eviction window: evictor sees ==1,
  frees, caller installs a reused frame).
- `put_page` ignores non-ALLOC frames (non-RAM PTE bits). Meta coverage
  is **not** a static 8 GiB array any more: `init` sizes `NPAGES` to
  actual RAM (highest PFN over all memory regions), capped at what the
  largest usable sub-range — after the caller's exclusions (initrd,
  kernel image, BootInfo/memory-map, live CR3 tables) are subtracted —
  fits for `NPAGES * size_of::<PageMeta>()` bytes. Frames at/above
  `NPAGES` have no entry and stay unguarded — the same beyond-coverage
  semantics the old static 8 GiB array had (`meta_of`/`meta_of_mut`
  return `None`; `page_refcount` reads 0; refcount ops are no-ops).
  `META`/`NPAGES` are published exactly once, during single-core
  `init` before any decomposition or AP bring-up (every covered page
  is marked RESERVED first, so the zeroed FREE/order-0 state can never
  alias a coalesce probe), and are read lock-free afterwards;
  pre-init lookups return `None` (null base / `NPAGES` 0).
  Established: `memory/frame.rs:PageMeta` placement notes,
  `meta_of`/`meta_of_mut`/`page_refcount`; `BootInfoFrameAllocator::init`
  (dynamic-placement block: `max_pfn` sizing, largest-region cap,
  single `META`/`NPAGES` publication, RESERVED marking).
- `dealloc_pages` requires refcount<=1 per page (1 = sole owner ref
  returned; 0 = already put-to-zero by teardown collect).
- Free-path residency is **claimed, not read**: `dealloc_pages`,
  `pcp_free_one` and `pcp_free_huge` CAS-claim `in_pcp` 0->1 BEFORE
  state/refcount validation (the loser panics `BUDDY DOUBLE FREE`).
  The buddy path takes only `FRAME_ALLOCATOR`, the PCP paths only
  their per-CPU PCP lock -- validating before claiming let a
  duplicate free racing both paths alias one frame into the buddy
  freelist AND a PCP list (double handout -> `alloc_zeroed` over a
  live kernel stack). `dealloc_pages` releases the claim (`in_pcp=0`)
  after finalizing state/refcount; a duplicate racing that gap then
  hits the non-ALLOC adopt check and panics.
  Established: `memory/frame.rs:dealloc_pages` / `pcp_free_one` /
  `pcp_free_huge` claim blocks (2026-12-11).

**If you break this:** a missed/extra ref either leaks frames until
OOM or frees a live frame into a second VA — the aliasing corruption
shape behind the arena-crash class. The flip-in-place condition is
`refcount==1` at fault time; never resurrect per-scheme counters.

### 16.11 Kernel/syscall stacks carry a 4 KiB sacrificial slack below the usable base

`alloc_kernel_stack`/`alloc_syscall_stack` (`tasks.rs`) allocate
`SIZE + STACK_GUARD_SLACK` and return the top; the canary word sits at the
*allocation* base, and `debug_journal_dispatch` reads it at
`top - SIZE - STACK_GUARD_SLACK`. Deep syscall paths (exec + nested fault
handling) can overrun the usable base by a few words; the slack absorbs
that inside the stack's own allocation instead of the preceding heap block
(a slab chunk may hold live BTree nodes — an `edge.height` assertion was
traced to exactly this). An overrun trips the canary only when it reaches
the slack's bottom, i.e. the last word before the heap neighbour.

**Rules:**
- Stack sizes in the canary check must stay `SIZE + STACK_GUARD_SLACK`;
  changing one without the other either reads the wrong word (false
  smashes) or loses the detection point.
- If you add a new stack allocation site, route it through these two
  allocators — a bare heap block reintroduces unguarded overflow into the
  heap.

**If you break this:** marginal stack overflows silently corrupt heap
neighbours and surface far from the cause as unrelated assertions.

### 16.12 Scrutinee-temporary `SpinLockGuard`s outlive `if let` / `match` bodies

In Rust, a temporary `SpinLockGuard` created inside the scrutinee of an
`if let`, `match`, or `while let` expression is not dropped until the
**entire** `if let` / `match` statement finishes. When the body diverges
(e.g., `cpu_idle_loop`) or calls a helper that acquires the same or a
conflicting lock (e.g., `wake_futex_waiters` scanning threads), the guard
remains held across that call.

**Rules:**
- Never lock a `SpinLock` directly in an `if let` / `match` scrutinee
  when the body can diverge, call into the scheduler/waiters, or take
  another lock.
- Bind the value in a scoped block first (`let block_next = { RQS[cpu_id as usize].lock().pick_next() };`)
  or copy out the needed field (`let ctid_opt = t.lock().clear_child_tid;`)
  before branching on it.
  Established: `smp.rs:timer_tick_on_core`; `tasks.rs:exit_thread_internal`.

**If you break this:** `timer_tick_on_core` leaks `RQS[k]` into
`cpu_idle_loop` and self-deadlocks on the idle loop's first pick, and
`exit_thread_internal` holds a `Thread` lock across `wake_futex_waiters`
and triggers a same-CPU reentry panic.

### 16.13 `mmap` uses sorted-VMA gap search under the VMA lock, not a bump pointer

Unhinted `mmap` (`sys_mmap`, `mmap_device`, and `sys_mremap` relocation)
allocates virtual ranges via `VmaList::find_range(p.mmap_base.0, aligned_len)`,
which searches sorted VMAs for the first free gap at or after `mmap_base`
(`find_gap`) bounded by `USER_TOP = 0x0000_8000_0000_0000`, with a single
wrap-around fallback to `0x1_0000`.

**Rules:**
- Never replace gap search with a monotonic bump allocator on `mmap_base`.
- Hold `p.mm.vmas.lock()` (`vg`) continuously across `find_range` and
  `vg.insert(vma)` so a concurrent `mmap` cannot steal the discovered gap
  before insertion.
  Established: `memory/vma.rs:VmaList::find_gap` / `VmaList::find_range`;
  `arch/x86_64/syscalls/mem.rs:sys_mmap` / `mmap_device`.

**If you break this:** a pure bump allocator marches `mmap_base` into
occupied high reservations (e.g., a 1 GiB JIT reserve) and fails every
subsequent `mmap` with `ENOMEM` despite free space below it; dropping
the VMA lock between `find_range` and `insert` races concurrent `mmap`s
into overlapping `insert` failures.

### 16.14 THP: 2 MiB huge anon PMDs are per-page-accounted and split-on-partial-op; promotion must not widen past the huge-blind mapper audit

`try_huge_anon_install` (in `memory/space.rs`) can satisfy an aligned
anon write fault with one present HUGE PMD covering a whole 2 MiB
chunk, backed by one order-9 (512-page) buddy block. It is
fallback-heavy: every doubt returns `Decline` and the unchanged 4K
demand path runs.

**Rules:**
- **Per-page refs on huge blocks.** `alloc_pages` marks every page of
  the order-9 block `refcount=1` at allocation (§16.10 accounting: one
  ref per 4K frame the PMD covers). Split needs **no refcount
  transfer** — each new PTE simply inherits its own page's existing
  reference. Teardown of a huge PMD puts all 512 pages individually
  (`cow_put_page`); the buddy coalesces them back to order 9.
- **Promotion gates (all must hold; any doubt declines to 4K).**
  Write fault exactly at a 2 MiB-aligned VA on the anon demand path
  (`fill.is_none()` in `demand_paging_fault_with_source`); the whole
  chunk lies inside ONE VMA passing `Vma::huge_chunk_eligible`
  (private `Anonymous`, non-growdown, not shared, `PROT_READ|PROT_WRITE`
  — never file/cache/device/shm/stack/heap kinds). Empty PMD slot: CAS
  install (present HUGE = loser frees its block; never overwrite a COW
  sentinel). PT present: promote **only** if all 512 leaves are still
  pure demand placeholders — sentinelize under the per-table PT
  lock, then CAS the PMD; any present/foreign
  leaf aborts and rolls the sentinels back exactly (a read-first-touch
  of a chunk therefore disables promotion for it). Read faults never
  install huge. Do not add promotion sites that bypass
  `demand_paging_fault_with_source` eligibility.
- **Split hooks.** Any operation that needs 4K leaves over (part of) a
  chunk must split first: `unmap_user_range` pre-splits overlapping
  chunks (full-chunk split failure clears the PMD and collects all
  512 pages; partial cover keeps the PMD and logs — never silently
  drop the unmap); fork splits the parent PMD in place before the
  per-page COW copy (the child never sees a huge entry);
  `cow_write_fault` splits at entry before its 4K walk;
  `destroy_address_space_with_vmas` puts all 512 pages;
  `sys_mprotect` and `sys_mremap` (MAYMOVE) run `split_huge_at` over
  the range before their 4K loops. `split_huge_at` returns whether a
  PMD was actually split: a caller that cannot tolerate a surviving
  PMD must check it and fail the operation rather than proceed
  huge-blind (an unapplied `mprotect` downgrade, or a stale PMD at
  the old VA after `mremap`). Fault-side 4K fallbacks must re-check
  `huge_pmd_cr3` under the PT lock before `map_4k`
  (`demand_paging_fault_with_source` fallback,
  `demand_paging_fault_ext` zero-page path,
  `demand_paging_fault_use_frame` fallback): `Mapper::ensure_pt` is
  huge-blind and walks a huge PMD as a page table.
- **Promotion widening requires the huge-blind mapper audit.** Keep
  promotion behind the single entry point `try_huge_anon_install`
  (if a master gate is added, it lives there, checked first).
  Before widening promotion past the gates above, or flipping any
  such gate on,
  close this audit: every `Mapper::map_range`/`map_4k`/`map_demand_4k`
  caller that can target a user CR3 already containing huge PMDs must
  split-or-skip or be proven fresh-range-only — including
  `map_demand_range` itself; `sys_mprotect`/`sys_mremap` must
  split-or-fail on a surviving PMD (above); and promotion must decline
  whenever eligibility resolved via the faulting `mm` can disagree
  with the tables actually walked (the exec load window: HW CR3
  already the new pml4 while the `Thread.mm` mirror still names the
  old `Mm`). Callers to classify first: io_uring registered buffers
  (`arch/x86_64/syscalls/io_uring.rs`), the ELF loader
  (`elf/loader.rs`), SysV IPC shm attach (`ipc/sysv.rs`). Re-grep
  tree-wide before widening and classify the rest too (`sys_mmap`
  device map and `sys_mremap` new range in `syscalls/mem.rs`, growdown
  stack `map_range` in `space.rs`, `sys_get_fb_info` in
  `syscalls/fsio.rs`, kernel-side `mmio`/`vmalloc`/`vdso` maps,
  `map_demand_range` in `space.rs`).
- **Orphaned-PT leak accepted.** Promotion over an existing PT
  sentinelizes its 512 leaves and CASes the PMD; the orphaned PT page
  (4 KiB per chunk) is leaked, never freed: lock-free demand-CAS
  spinners may still hold leaf pointers into it and there is no
  grace-period reclamation, so freeing it would be a UAF.
- **Lock discipline.** Fault install holds mm READ; unmap/fork paths
  hold mm WRITE. A per-table PT lock is taken inside that
  (§1 cross-ref; PT → FRAME order) — `split_huge_at` takes it itself,
  so do not hold it when calling. On split, same translation before
  and after, so the split itself needs no shootdown; callers that then
  clear/modify PTEs flush per their existing contracts.

**Established:** `memory/space.rs` huge-section header,
`try_huge_anon_install`/`split_huge_at`/`split_pmd_huge_entry`/
`huge_pmd_cr3`; `memory/vma.rs:Vma::huge_chunk_eligible` /
`HUGE_PAGE_SIZE`; split hooks in `unmap_user_range`, fork
(`fork_address_space_with_vmas`), `cow_write_fault`,
`destroy_address_space_with_vmas`, and `sys_mprotect`/`sys_mremap` in
`arch/x86_64/syscalls/mem.rs`. Install + split hooks: `da7b949`,
`918255f` (huge-PMD races at the 4K fallback).

**If you break this:** a `map_4k`/`map_range` walk over a huge PMD
writes PTEs into frame 0 of the user block — once that frame is freed
and reused as a kernel stack/`Thread`, the write lands in a live
dispatch frame (the FF exec-PF signature: kernel PF on a static under
a garbage frame after a `rip=0` GP). Promoting inside the exec window
sentinelizes loader tables on stale-`Mm` eligibility; skipping a
split leaves a stale RW PMD after an `mprotect` downgrade or a stale
mapping at the old VA after `mremap`; freeing the orphaned PT UAFs
lock-free CAS spinners.

---

**Audit outcome (2026-12-11, `docs/thp-maprange-audit.md`):** all 33
`map_range`/`map_4k` caller rows classified. Since `f7124a7` the shared
`ensure_table` refuses present-HUGE intermediates (`Err(AlreadyMapped)`),
so no corruption-reachable site remains; the flip is blocked only on
three semantic must-fixes (shmat fixed-address attach, io_uring_mmap
MAP_FIXED replace, `sys_get_fb_info` error propagation -- sketches in
the audit doc). `THP_ENABLED` stays `false` until those land AND a
clean FF exec verdict on the merged tree.

### 16.15 Voluntary-yield vs timer-tick discrimination is a hand-maintained return-address window

`timer_tick_on_core` is entered from both `timer_rust_handler`
(LAPIC) and `yield_rust_handler` (`int 0x81`) with no flag argument.
The naked shim in `smp.rs` discriminates by return address (`[rsp]`
at entry): yield iff the return address is within `YIELD_CALL_WINDOW`
(0x80) bytes past `yield_rust_handler` start AND not within that
window past `timer_rust_handler` start (unsigned compares, so a
layout reorder wraps huge and can never alias). Measured on the
2026-12-11 build: yield ret at +6 (fn 0x1f), timer ret at +0x4d0
(fn 0x52b) -- >9x margin both sides. Yield-origin ticks bypass the
MIN_RUN same-thread gate and force one pick excluding current, which
is what lets a preempted RawSpinLock holder win the CPU back from
spinning waiters (the `ffh_v13` FRAME_ALLOCATOR starvation class;
the spinlock-side vruntime charge alone was insufficient).

**Rules:**
- If either handler's code before its `call timer_tick_on_core`
  changes materially, re-measure both offsets (`nm`/`objdump` the
  built `kernel.elf`) and re-check the 0x80 window in the same
  change -- same discipline as §16.1.
- The shim must stay naked (never inlined into a caller) so `[rsp]`
  is exactly the caller's return address.

**If you break this:** RawSpinLock tail-yields starve preempted
holders again (2B-spin panic under FF-class thread churn), or timer
ticks take the yield path and preemption selection degrades silently.

### 16.16 Lock-holder discipline: holders unwind, parks are bounded and recoverable

Two structural rules for lock holders (Linux's "never sleep holding a lock" and
"never abandon a task holding a lock"), in the form this kernel enforces them.

**Rules:**
- **A holder leaves through an unwinding path.** No divergent exit may run with
  a guard live: the exec morph drops every heap/Arc local before its iretq
  (`arch/x86_64/syscalls/proc.rs:2165-2182`), the exit funnel drops its tail
  before `switch_to_stack_and_iretq` (`tasks.rs:2932-2953,3010`), dispatch
  drops `CPUS` before iretq (`smp.rs:3594-3605`), and signal-delivery iretqs
  hold no guard (`sig.rs:107-136`; `tasks.rs:3526-3539`). The exit funnel
  asserts `FRAME_ALLOCATOR` empty (`tasks.rs:2924-2930`) and `CPUS` empty
  (`smp.rs:3603`); a thread resumed to USER while owning an mm read hold is a
  bug reported by `[mmtrail]` (`tasks.rs:4176-4219`;
  `syscalls/mod.rs:1571-1579`).
- **A dying holder's locks are force-released, never dropped on the floor.**
  A thread can die while parked, abandoning its stack without unwinding a
  single `Drop`, so `exit_thread_internal` releases the locks known to be
  held across parks: `BLK_DEV` via `release_blkdev_if_holder`
  (`tasks.rs:2168`, `drivers/virtio/blk.rs:180-187`) and the mm read hold via
  `release_read_hold_of` (`tasks.rs:2185`, `tasks/mm_lock.rs:128-148`). A lock
  that can be held across a park must join that recovery list, or be provably
  never held there. `SleepMutex` is the sleepable exception (its wait loop
  parks by design, `arch/sync/spinlock.rs:1133-1149`).
- **A park under a lock must be bounded and waker-independent.** Parking while
  holding a lock is permitted only when the park registers a deadline (the
  timer wheel guarantees a re-test) and the wake path never needs the held
  lock. virtio-blk is the model: `Sleep` slices under the caller's `BLK_DEV`
  guard, `BLK_WAITER_TID`-published wake, `try_lock`-only drain
  (`drivers/virtio/blk.rs:150-174,711-806`; holders `drivers/block.rs:69`,
  `memory/filemmap.rs:1287`, `fs/vfs.rs:734`). `RawSpinLock` waiters likewise
  yield, never park, because they may hold outer locks
  (`arch/sync/spinlock.rs:619-655`).
- **Never Dead-erase a guard holder.** `purge_dead_eligible` lists exactly the
  park variants whose sites drop every guard before parking; ambiguous
  variants stay boundary-class and unwind to the user boundary (§8).
  Established: `tasks/wait.rs:364-383`.

Formerly-known violations, now closed (keep them closed): `dispatch_demand_fault`
no longer holds the mm READ across file-backed I/O (mm-read only around the
snapshot and install phases, `memory/filemmap.rs:1209-1215,1235`), `sys_semop`
parks guard-free (`ipc/sysv.rs:1382-1501`), and `semctl` GETALL/SETALL copies
user memory outside `a.values` (`ipc/sysv.rs:1120-1186`). The mm_lock
READ→WRITE upgrade was reviewed: the per-thread reader table closes the
attribution leak; a genuine same-thread upgrade stays a fatal self-deadlock by
design. See `artifacts/coherence-audit/MM-READ-LEAK-FIX.md`.

**If you break this:** a parked holder the waker must lock through wedges the
machine (the ffh_v8/v10b `BLK_DEV` quiesce); a guard abandoned by a divergent
iretq leaks into later syscalls on the same thread (`[mmtrail]` TO-USER, the mm
READ->WRITE upgrade panic); a Dead-erased guard holder leaks its lock forever
(the `FRAME_TO_KEY`/`BLK_DEV` wedge class).

## Known Bugs (as of this writing)

All previously known bugs are **FIXED**:

1. ~~**`smp.rs:484` — deadlock in same-thread path.**~~ **FIXED**
2. ~~**`smp.rs:448, 493, 519` — hardcoded `128+2` exit code.**~~ **FIXED**
3. ~~**`apic.rs:65` — SVR spurious vector not set.**~~ **FIXED**
4. ~~**`loader.rs:216` — relocations applied after `update_prot_4k`.**~~ **FIXED**
5. ~~**`apic.rs:162` — `calibrate_lapic` stub stores 1000 (wrong).**~~ **FIXED**
6. ~~**`tasks.rs:595` — `FPU_SCRATCH` is global, not per-CPU.**~~ **FIXED**
7. ~~**`interrupts.rs:104` — page fault handler missing swapgs.**~~ **FIXED**
8. ~~**`smp.rs` Keyboard park — SMP lost-wakeup on stdin.**~~ **FIXED**
9. ~~**No FPU save/restore on context switch.**~~ **FIXED**
10. ~~**`epoll.rs` — `sys_epoll_wait` parks on `PipeWait` but input IRQs only wake `INPUT_WAIT_QUEUE`.**~~ **FIXED**

**Current runtime issue (not a kernel bug):**
- `mywima` (KMS compositor) exits with `Error: Could not write to XDG_RUNTIME_DIR` when
  launched as `mywima --kms`. The `test_runner.rs` `kms_fault` case runs `mywima` with
  `XDG_RUNTIME_DIR=/tmp` set; without this env var mywima fails to create its Wayland
  socket at `/run/user/1000` (owned by uid 1000 but mywima runs as uid 0). No kernel
  change required — set `XDG_RUNTIME_DIR=/tmp` when launching mywima.

**To verify mywima KMS path:**
```
cargo run -p tools -- test kms_fault --verbose
```
(Expected: `KMS Session active (direct, no libseat) on seat: seat0` printed by mywima,
followed by `MYWIMA_RC=0` and `DONE`.)
