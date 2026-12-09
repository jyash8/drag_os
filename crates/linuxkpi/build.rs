//! Build script for the `linuxkpi` crate.
//!
//! Implements the build half of `README.md`'s integration TODO 6
//! ("Build step (item 2)"): when a driver lane drops C sources into
//! `oracle/` (first consumer: the virtio-net oracle, M1), compile them
//! against the clean-room headers in `include/linux/` and archive the
//! objects as a static library linked with this crate. See
//! `oracle/README.md` for the directory/linking contract this script
//! implements, and the appended section in `README.md` for the flags,
//! integration steps, and failure modes.
//!
//! Contract, in short:
//!
//! - Only **top-level** `oracle/*.c` files are compiled (subdirectories
//!   are ignored; extending that is a deliberate `build.rs` change, not
//!   a drop-in). Files are sorted before being handed to `cc` so the
//!   archive member order is deterministic.
//! - **Empty oracle is a successful no-op.** If `oracle/` is missing or
//!   contains no top-level `.c` file, this script emits a
//!   `cargo:warning`, sets the rerun triggers below, and returns
//!   without invoking the C compiler at all. A plain `cargo check` of
//!   the library therefore works with no C toolchain present and
//!   before the oracle lane has landed anything.
//! - `cc::Build::try_compile("linuxkpi_oracle")` produces
//!   `$OUT_DIR/liblinuxkpi_oracle.a` and makes `cc` itself emit
//!   `cargo:rustc-link-search=native=$OUT_DIR` and
//!   `cargo:rustc-link-lib=static=linuxkpi_oracle` — this script does
//!   not hand-print those lines (hand-printing would double-emit).
//!   `try_compile` (returning `Result`) is used rather than `compile`
//!   (which panics internally in current `cc` 1.x) so the host-check
//!   path below can downgrade a compiler failure to a warning.
//! - Rerun triggers are emitted explicitly and *first* (even on the
//!   empty path, so adding the first `.c`/header reruns this script):
//!   the `oracle/` and `include/` directories (creation/deletion of
//!   files), plus one `cargo:rerun-if-changed` per existing
//!   `oracle/*.c` file and per `include/**/*.h` header. Nothing else
//!   is watched, so unrelated edits do not rerun C compilation; in
//!   particular no default "any package file" watching applies once
//!   any `rerun-if-changed` line has been emitted.

use std::env;
use std::path::{Path, PathBuf};

/// Archive/lib name handed to `cc`. `cc` turns this into
/// `liblinuxkpi_oracle.a` in `$OUT_DIR` and emits the matching
/// `rustc-link-lib=static=linuxkpi_oracle` directive. Whether any
/// given object is *pulled* from the archive at final link time
/// depends on a referenced entry point — that anchoring contract
/// lives in `oracle/README.md`, not here.
const ARCHIVE_NAME: &str = "linuxkpi_oracle";

/// Flags applied on both the kernel-target and host-check paths.
///
/// `-std=gnu11` because both the headers (`__inline__`,
/// `__builtin_expect`) and kernel-style driver code use GNU idioms.
/// `-ffreestanding -fno-builtin`: there is no hosted libc in the
/// kernel; the compiler must not synthesize hosted-library calls.
/// `-fno-stack-protector`: the kernel provides no `__stack_chk_fail`
/// runtime, and distro compilers default to SSP instrumentation.
/// `-fno-common`: tentative-definition merging would hide duplicate
/// globals that the static kernel link must reject loudly.
///
/// The `-Wno-*` set silences kernel-code noise that carries no signal
/// at oracle stage (adapted drivers routinely trigger it). Warnings
/// are deliberately *not* promoted to errors: `-Werror` is never
/// added, so a warning that matters still shows in build output.
const COMMON_FLAGS: &[&str] = &[
    "-std=gnu11",
    "-ffreestanding",
    "-fno-builtin",
    "-fno-stack-protector",
    "-fno-common",
    "-Wno-sign-compare",
    "-Wno-unused-parameter",
    "-Wno-unused-function",
    "-Wno-unused-variable",
    "-Wno-unused-but-set-variable",
    "-Wno-missing-field-initializers",
    "-Wno-implicit-fallthrough",
    "-Wno-missing-prototypes",
    "-Wno-cast-function-type",
    "-Wno-address-of-packed-member",
];

/// Extra flags for the real kernel target only.
///
/// These mirror the kernel-side plan flags in `README.md`
/// (`-m64 -mcmodel=kernel`, matching DragOS's high-half kernel text
/// and static relocation model) plus the standard Linux-kernel code
/// generation restrictions:
///
/// - `-fno-pic` (and `.pic(false)` below): kernel objects are
///   non-PIC; `-mcmodel=kernel` rejects PIC mode outright.
/// - `-mno-red-zone`: an interrupt can land on this stack at any
///   time; the SysV red zone must not hold live kernel state.
/// - `-mno-sse/-mmx/-avx`: kernel C compiles scalar only, so codegen
///   never silently uses vector/FPU state a driver has not saved.
/// - `-fno-unwind-tables -fno-asynchronous-unwind-tables`:
///   `kernel.ld` has no `.eh_frame` output section and there is no
///   unwinder to consume one.
///
/// Deliberate deviation from the plan's flag list: **no `-nostdinc`**.
/// The clean-room headers `#include <stddef.h>`, which only the
/// compiler's own freestanding header directory provides today;
/// `-nostdinc` would make every header fail until a DragOS
/// freestanding-header set exists. `-I include` is ordered first by
/// `cc`, so `<linux/...>` still resolves to our clean-room headers,
/// and on the `x86_64-unknown-none` target a hosted header such as
/// `<stdio.h>` simply does not exist — including one fails loudly.
const KERNEL_FLAGS: &[&str] = &[
    "-m64",
    "-mcmodel=kernel",
    "-fno-pic",
    "-mno-red-zone",
    "-mno-sse",
    "-mno-mmx",
    "-mno-avx",
    "-fno-unwind-tables",
    "-fno-asynchronous-unwind-tables",
];

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set by cargo"));
    let oracle_dir = manifest_dir.join("oracle");
    let include_dir = manifest_dir.join("include");

    let c_files = collect_top_level_c_files(&oracle_dir);
    let header_files = collect_headers_recursive(&include_dir);

    // Triggers first: they must exist even when there is nothing to
    // compile yet, or dropping the first oracle file/header in later
    // would not rerun this script.
    emit_rerun_if_changed(&oracle_dir, &include_dir, &c_files, &header_files);

    if c_files.is_empty() {
        println!(
            "cargo:warning=linuxkpi: no oracle/*.c sources found; \
             skipping C compilation (empty-oracle case)"
        );
        return;
    }

    let target = env::var("TARGET").unwrap_or_default();
    let target_os_none = env::var("CARGO_CFG_TARGET_OS")
        .map(|value| value == "none")
        .unwrap_or(false);
    let kernel_target =
        target.starts_with("x86_64") && (target.ends_with("-unknown-none") || target_os_none);

    if kernel_target {
        // The real build: a C compile failure here is a hard error.
        // Silently skipping would produce a kernel image with the
        // driver missing and no diagnostic anywhere.
        if let Err(error) = compile_oracle(&c_files, &include_dir, &oracle_dir, true) {
            panic!(
                "linuxkpi: failed to compile oracle/*.c for kernel target \
                 `{target}`: {error}. A working host C compiler (gcc or \
                 clang) reachable by `cc` is required once oracle sources \
                 exist; see oracle/README.md failure modes."
            );
        }
        return;
    }

    if target_os_none {
        // A bare-metal target this crate does not support (it is
        // x86_64-unknown-none only). Warn, do not attempt GNU x86
        // flags against another architecture's compiler.
        println!(
            "cargo:warning=linuxkpi: skipping oracle/*.c compilation for \
             unsupported target `{target}` (this crate targets \
             x86_64-unknown-none)"
        );
        return;
    }

    // Host check path (plain `cargo check`/`cargo build` on a dev
    // machine, rust-analyzer, docs): `-mcmodel=kernel` and friends are
    // meaningless or rejected by non-Linux host compilers, so compile
    // as a portable syntax/smoke check if the host looks like
    // x86_64-linux, and downgrade *any* failure to a warning. The
    // kernel-target build above is where oracle C compilation is
    // authoritative and failures are fatal.
    if !target.starts_with("x86_64") || !target.contains("linux") {
        println!(
            "cargo:warning=linuxkpi: skipping oracle/*.c compilation for \
             host target `{target}`; oracle C is compiled for \
             x86_64-unknown-none kernel builds"
        );
        return;
    }
    if let Err(error) = compile_oracle(&c_files, &include_dir, &oracle_dir, false) {
        println!(
            "cargo:warning=linuxkpi: host compilation of oracle/*.c failed \
             and was skipped: {error}. Host `cargo check` stays green; \
             kernel-target builds will fail loudly on the same error."
        );
    }
}

/// Compile `c_files` into the static archive via `cc`.
///
/// The returned error is pre-rendered to a `String` so callers do not
/// need to name `cc`'s error type.
fn compile_oracle(
    c_files: &[PathBuf],
    include_dir: &Path,
    oracle_dir: &Path,
    kernel_target: bool,
) -> Result<(), String> {
    let mut build = cc::Build::new();
    build
        .files(c_files)
        // Clean-room headers first: `<linux/...>` resolves here.
        .include(include_dir)
        // Sibling driver headers sitting next to the `.c` files.
        .include(oracle_dir)
        // The one feature macro the build defines. Our headers do not
        // gate on it today; adapted kernel driver code commonly does,
        // and kernel-space compilation is the accurate claim. No
        // `CONFIG_*` macros are defined: none of the headers checks
        // any, and inventing values could enable wrong code paths in
        // a driver — per-driver config belongs with the driver lane.
        .define("__KERNEL__", Some("1"))
        // Static relocation model, matching the kernel build; also
        // what `cc` already defaults to for bare-metal targets, made
        // explicit so a future default change cannot silently flip
        // oracle objects to PIC and break `-mcmodel=kernel`.
        .pic(false);
    for flag in COMMON_FLAGS {
        build.flag(flag);
    }
    if kernel_target {
        for flag in KERNEL_FLAGS {
            build.flag(flag);
        }
    }
    build
        .try_compile(ARCHIVE_NAME)
        .map_err(|error| format!("{error}"))
}

/// Top-level `oracle/*.c` only, sorted for deterministic archives.
/// A missing directory yields an empty vec (the empty-oracle case).
fn collect_top_level_c_files(oracle_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let entries = match std::fs::read_dir(oracle_dir) {
        Ok(entries) => entries,
        Err(_) => return files,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_c = path.extension().and_then(|ext| ext.to_str()) == Some("c");
        if is_c && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Every `include/**/*.h`, recursively, sorted. Used only for rerun
/// triggers; the compiler finds headers through `-I include`.
fn collect_headers_recursive(include_dir: &Path) -> Vec<PathBuf> {
    let mut headers = Vec::new();
    let mut stack = vec![include_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("h") {
                headers.push(path);
            }
        }
    }
    headers.sort();
    headers
}

/// Emit the complete rerun-trigger set. Directory watches catch the
/// creation/deletion of files that do not exist yet (notably the
/// first oracle `.c`); per-file lines give exact triggers for files
/// that exist now. Absolute paths keep this independent of the
/// directory `cargo` happens to be invoked from.
fn emit_rerun_if_changed(
    oracle_dir: &Path,
    include_dir: &Path,
    c_files: &[PathBuf],
    header_files: &[PathBuf],
) {
    println!("cargo:rerun-if-changed={}", oracle_dir.display());
    println!("cargo:rerun-if-changed={}", include_dir.display());
    for file in c_files {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    for file in header_files {
        println!("cargo:rerun-if-changed={}", file.display());
    }
}
