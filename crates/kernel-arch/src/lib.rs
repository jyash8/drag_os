//! x86_64 architecture leaf primitives, moved out of the kernel tree.
//!
//! This crate holds only modules whose dependencies are the HAL
//! (`kernel-hal`), already-extracted crates (`kernel-sync`, the pure
//! `shared` address types), or nothing at all: CPUID/MSR/port-IO
//! instructions, CPU control-register/FPU primitives, debug registers, the
//! IDT/TSS/GDT structures, the 8259 PIC, the CR2/TLB paging helpers, the
//! `stac`/`clac` user-copy stubs and the ChaCha20 CSPRNG engine. Everything
//! that touches kernel handlers, the scheduler, SMP state or driver
//! dispatch stays in `kernel::arch::x86_64` and re-exports what moved so
//! every `crate::arch::x86_64::...` path is unchanged.
//!
//! # Invariants this crate must not hide
//!
//! - **HHDM (AGENTS.md §16.5):** no module here dereferences a `PhysAddr`.
//!   `io`/`port` touch I/O space, `paging` touches CR2 and the TLB only,
//!   `cpu`'s CR3 accessors only move a `PhysAddr` into/out of a control
//!   register, and `gdt`/`tss`/`idt` build control structures from virtual
//!   addresses. The `HHDM_BASE + phys` convention is neither re-implemented
//!   nor bypassed.
//! - **`swapgs` pairing (§4b):** `cpu::swapgs` is the bare instruction with
//!   its safety contract; the entry/exit pairing stays in the kernel's
//!   interrupt handlers.
//! - **User-copy fixups (page-fault handler contract):** `uaccess` only
//!   carries the instruction encoding and fixup labels. The extern
//!   declarations and the RIP-range classification that the page-fault
//!   handler consults live in `kernel::memory::uaccess`.
//! - **Two GDTs (§16.7):** `gdt` exposes the global `GDT` `Lazy` plus
//!   `build_gdt`/`load_per_cpu`/`reload_cs_after_lgdt`. Per-CPU `Gdt` and
//!   `TaskStateSegment` instances live inside the kernel's `CPUS[k]` static
//!   (kernel-owned storage); this crate only provides the primitives that
//!   build and load them. `lgdt` must stay paired with a CS reload on the
//!   caller's core.
//! - **Global IDT (§16.9):** `idt` provides the `Idt`/`IdtEntry` types and
//!   the `lidt` load. The single global IDT instance lives in the kernel's
//!   `interrupts.rs`; this crate never instantiates a second one.
#![no_std]

extern crate alloc;

pub mod abi;
pub mod cpu;
pub mod cpuid;
pub mod debug;
pub mod gdt;
pub mod idt;
pub mod io;
pub mod msr;
pub mod paging;
pub mod pic;
pub mod port;
pub mod random;
pub mod tss;
pub mod uaccess;
