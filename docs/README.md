# DragOS Knowledge Base

Central index for DragOS documentation, organized by domain and connected across
invariants, subsystems, tooling, compatibility audits, and active investigations.

> **Start here every session:** [`../STATUS.md`](../STATUS.md) (living snapshot, ≤50 lines)
> → [`../AGENTS.md`](../AGENTS.md) (normative kernel invariants)
> → [`architecture.md`](architecture.md) (system map)
> → [`tooling.md`](tooling.md) (build, QEMU, probes, Verus).

## Knowledge Map

```mermaid
flowchart LR
    STATUS["STATUS.md"] --> KB["docs/README.md (this hub)"]
    AGENTS["AGENTS.md (invariants)"] --> ARCH["architecture.md"]
    KB --> ARCH
    KB --> TOOLS["tooling.md"]
    KB --> COMPAT["linux-vs-dragos-compatibility.md"]
    KB --> DEBUG["debugging-and-audits.md"]
    KB --> ROADMAP["kernel-roadmap.md"]
    ARCH --> CONT["containers.md"]
    ARCH --> MOD["module-system.md"]
    ARCH --> KPI["linuxkpi.md"]
    ARCH --> SEC["security.md"]
    ARCH --> TTY["tty-status.md"]
    COMPAT --> MISS["missing_syscalls.md"]
    COMPAT --> FERR["ferrite-ports.md"]
    COMPAT --> VIRGL["virgl-vs-linux.md"]
    COMPAT --> TOUCH["touchpad-taps-vs-linux.md"]
    ROADMAP --> TODO["TODO.md"]
    ROADMAP --> PROG["PROGRESS.md"]
    ROADMAP --> DEF["deferred-work.md"]
```

## 1. Core Architecture & Invariants

| Doc | Role |
|-----|------|
| [`../AGENTS.md`](../AGENTS.md) | **Normative invariants** — lock order (§1), IRQ masking (§2), LAPIC one-shot (§3), `CpuContext`/`swapgs` (§4/§4b), ABI pins (§0), COM1 test sink (§0a), refcounting (§16.10), THP (§16.14). |
| [`architecture.md`](architecture.md) | Boot-to-userspace flow, workspace crate map (`kernel`, `kernel-sync`, `kernel-ipc`, `kernel-drivers`, `kernel-arch`, `kernel-hal`, `kernel-sched`, `kernel-spec`, `shared`, `drm-uapi`, `tools`), memory layout. |
| [`REQUIREMENTS.md`](REQUIREMENTS.md) | Target specification as currently implemented. |
| [`kernel_architecture_uml.md`](kernel_architecture_uml.md) | Extended UML/Mermaid diagrams (also see `kernel_uml_mermaid.mmd`, `kernel_graph_codebase.svg`, `obsidian_diagram.mmd`). |

## 2. Build, Test, Verification & Tooling

| Doc / Dir | Role |
|-----------|------|
| [`tooling.md`](tooling.md) | **Canonical machinery guide** — `cargo run -p tools -- ...`, `esp_fat32.img` repack invariant, `DRAGOS_*` env vars, `scripts/*.sh`, `initrd/*.c` probes, COM1 vs debugcon, Verus `crates/kernel-spec/`. |
| [`../crates/tools/`](../crates/tools/) | Build, QEMU launcher, and automated guest test harness (`test_runner.rs`). |
| [`../scripts/`](../scripts/) | `build-fs.sh`, `verify-drm-pins.sh`, `verify-verus-pins.sh`, `generate-drm-ioctls.sh`, QEMU debug helpers. |
| [`../crates/kernel-spec/`](../crates/kernel-spec/) | Standalone Verus formal models (not linked into the kernel). |

## 3. Subsystems

| Area | Doc | Related Code |
|------|-----|--------------|
| Namespaces, cgroups, containers | [`containers.md`](containers.md) | `crates/kernel/src/fs/{ns,cgroup,mount}.rs` |
| Security, seccomp, caps, Landlock | [`security.md`](security.md) | `crates/kernel/src/syscalls/{seccomp,landlock}.rs`, `fs/perm.rs` |
| Loadable kernel modules | [`module-system.md`](module-system.md) | `crates/kernel/src/module/` |
| LinuxKPI driver compatibility | [`linuxkpi.md`](linuxkpi.md) | `crates/linuxkpi/`, `crates/kernel/src/linuxkpi/` |
| TTY & terminal discipline | [`tty-status.md`](tty-status.md) | `crates/kernel/src/tty/` |
| Wayland compositor substrate | [`mywima-substrate.md`](mywima-substrate.md) | `userspace/mywima/`, `drivers/drm/` |
| Desktop portal (D-Bus) | [`xdg-desktop-portal-plan.md`](xdg-desktop-portal-plan.md) | `userspace/xdg-portal/` |
| Slab/SLUB allocator migration | [`SLAB_MIGRATION_PLAN.md`](SLAB_MIGRATION_PLAN.md) | `crates/kernel/src/memory/{frame,slab}.rs` |

## 4. Linux Compatibility & Reference Ports

| Doc | Scope |
|-----|-------|
| [`linux-vs-dragos-compatibility.md`](linux-vs-dragos-compatibility.md) | **Compatibility hub** — cross-kernel deviations reconciled against the live tree. |
| [`linux-vs-dragos-syscalls.md`](linux-vs-dragos-syscalls.md) | Syscall ABI & semantics vs Linux. |
| [`linux-vs-dragos-mm.md`](linux-vs-dragos-mm.md) | `mmap`, COW, demand paging, page tables, THP. |
| [`linux-vs-dragos-fs.md`](linux-vs-dragos-fs.md) | VFS, ext2/ext4, tmpfs, procfs, mount namespaces. |
| [`linux-vs-dragos-signals-threads.md`](linux-vs-dragos-signals-threads.md) | Signals, `clone`/`clone3`, threads, futexes. |
| [`linux-vs-dragos-network.md`](linux-vs-dragos-network.md) | smoltcp TCP/UDP/IPv6/Unix sockets, DNS. |
| [`linux-vs-dragos-drm-kms.md`](linux-vs-dragos-drm-kms.md) | DRM/KMS, PRIME/DMA-BUF, syncobj, renderD128. |
| [`linux-vs-dragos-virtio.md`](linux-vs-dragos-virtio.md) | VirtIO blk/net/gpu transport & ABI. |
| [`virgl-vs-linux.md`](virgl-vs-linux.md) | VirGL/VirtIO-GPU command semantics vs upstream Linux. |
| [`touchpad-taps-vs-linux.md`](touchpad-taps-vs-linux.md) | Input/touchpad gesture handling vs libinput. |
| [`missing_syscalls.md`](missing_syscalls.md) | Missing Linux x86_64 syscalls (note reconciliation header). |
| [`ferrite-ports.md`](ferrite-ports.md) | Features ported from the Ferrite reference tree. |

## 5. Debugging, Audits & Investigations

See [`debugging-and-audits.md`](debugging-and-audits.md) for the consolidated index
of kernel audits, browser RCAs, resolved historical defects (including the
former `WHITE-NOISE-ROOT-CAUSE.md`), and pointers to `artifacts/` reports.

## 6. Roadmap, Progress & Backlog

| Doc | Role |
|-----|------|
| [`../STATUS.md`](../STATUS.md) | Current verified browser/test status and deployed kernel MD5. |
| [`handoff-next-agent.md`](handoff-next-agent.md) | Self-contained handoff for the next agent (2026-12-26). |
| [`next-steps.md`](next-steps.md) | Compact list of remaining kernel items (saved 2026-12-26). |
| [`kernel-roadmap.md`](kernel-roadmap.md) | Prioritized hardening + sandboxed Firefox roadmap. |
| [`TODO.md`](TODO.md) | Long-form engineering backlog. |
| [`PROGRESS.md`](PROGRESS.md) | Historical verification log. |
| [`deferred-work.md`](deferred-work.md) | Explicitly deferred P1–P6 follow-ups. |
| [`roadmap/README.md`](roadmap/README.md) | Architecture remediation handoff (`executed.md`, `remaining.md`). |

## 7. Historical Archives

- `docs/superpowers/plans/` and `docs/superpowers/specs/` — dated feature plans and design specs (`done/` holds completed milestones).
- `docs/superpowers/verus/` — early `.vrs` sketches (current models live in [`../crates/kernel-spec/`](../crates/kernel-spec/)).
- `docs/reference/` — external GPU driver notes and agent briefs.

*(Consolidated/removed on 2026-12-26: `virtio-net-future.md`, `mount-namespace-plan.md`, `WHITE-NOISE-ROOT-CAUSE.md`, `handoff-2026-12-11.md`, `obsidian_simple.mmd`.)*
