use std::path::PathBuf;
use std::process::Command;

/// Split off the next whitespace-delimited token, returning it with the
/// remainder (leading whitespace already trimmed).
fn next_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(i) => Some((&s[..i], s[i..].trim_start())),
        None => Some((s, "")),
    }
}

fn is_hex_token(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| c.is_ascii_hexdigit())
}

/// Find the byte offset of a `label:` definition in a nasm listing.
///
/// nasm's `-l` listing is columnar:
///
/// ```text
///      99 000000A8 0000000000000000        entry_slot: dq 0
///     ^^^  ^^^^^^  ^^^^^^^^^^^^^^^^        ^^^^^^^^^^^ source column
///     line   offset   encoded bytes
/// ```
///
/// The offset column is only trustworthy for a *definition*, so the label has
/// to begin the source column. A line that merely *references* the symbol
/// (`mov eax, [cr3_slot]`) also contains the name, and matching on a bare
/// substring would silently return the wrong offset.
fn listing_offset(listing: &str, label: &str) -> Option<usize> {
    let want = format!("{label}:");
    for line in listing.lines() {
        // Comment and blank lines have no offset column at all, and they are
        // the *first* lines of a nasm listing. So a line that cannot be parsed
        // is skipped, never propagated: `?` here would abandon the search
        // before reaching the definition.
        let Some((lineno, mut rest)) = next_token(line) else {
            continue;
        };
        if lineno.parse::<u32>().is_err() {
            continue;
        }
        // Column 2: offset, always 8 hex digits.
        let Some((offset, after)) = next_token(rest) else {
            continue;
        };
        if offset.len() != 8 || !is_hex_token(offset) {
            continue;
        }
        rest = after;
        // Column 3: encoded bytes, in whitespace-separated hex groups. Consume
        // them all, then the source column begins.
        while let Some((token, tail)) = next_token(rest) {
            if is_hex_token(token) {
                rest = tail;
            } else {
                break;
            }
        }
        if rest.starts_with(&want) {
            return usize::from_str_radix(offset, 16).ok();
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=src/arch/x86_64/trampoline.asm");
    println!("cargo:rerun-if-changed=src/vdso_blob.rs");
    println!("cargo:rerun-if-changed=vdso/link.ld");
    println!("cargo:rerun-if-changed=vdso/vdso.lds");
    build_vdso();

    let src = "src/arch/x86_64/trampoline.asm";
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let bin = out.join("trampoline.bin");
    let lst = out.join("trampoline.lst");

    // `-l` emits the listing that carries the symbol offsets. Without it the
    // kernel would have to hard-code them, and the Rust constants and the
    // assembly layout would be two hand-maintained copies of one fact.
    let status = Command::new("nasm")
        .args(["-f", "bin", "-l"])
        .arg(&lst)
        .args(["-o"])
        .arg(&bin)
        .arg(src)
        .status()
        .expect("failed to run nasm; is it installed?");
    assert!(status.success(), "nasm failed");

    println!("cargo:rustc-env=TRAMPOLINE_BIN={}", bin.display());

    let listing = std::fs::read_to_string(&lst)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", lst.display()));
    let blob_len = std::fs::metadata(&bin)
        .unwrap_or_else(|e| panic!("failed to stat {}: {e}", bin.display()))
        .len() as usize;

    let emit = |label: &str| {
        let off = listing_offset(&listing, label).unwrap_or_else(|| {
            panic!(
                "trampoline.asm: no definition of `{label}` found in the nasm \
                 listing. The kernel patches this slot at a fixed offset, and \
                 a missing or renamed label means the offsets in \
                 `trampoline.rs` no longer describe the blob."
            )
        });
        // The slots are u64 and patched in place, so each must be 8-aligned and
        // wholly inside the blob. Catching it here turns a silent
        // "APs jump to garbage" into a build failure.
        assert_eq!(off % 8, 0, "`{label}` is not 8-aligned at {off:#x}");
        assert!(
            off + 8 <= blob_len,
            "`{label}` at {off:#x} runs past the {blob_len:#x}-byte trampoline blob"
        );
        off
    };

    let entry = emit("entry_slot");
    let cr3 = emit("cr3_slot");
    let stack = emit("stack_slot");

    // The three slots are written independently, so overlap would corrupt one
    // with another. They are adjacent by construction; assert it rather than
    // assume it.
    for (a, b, na, nb) in [
        (entry, cr3, "entry_slot", "cr3_slot"),
        (cr3, stack, "cr3_slot", "stack_slot"),
    ] {
        assert_eq!(
            a + 8,
            b,
            "`{na}` ({a:#x}) and `{nb}` ({b:#x}) are not adjacent 8-byte slots"
        );
    }

    // Emitted as Rust integer literals rather than env vars: `str::parse` is
    // not a const fn, so `const { env!(..).parse() }` does not compile. A
    // generated file keeps the value a literal the optimiser can see, and
    // leaves a single place to look for where an offset came from.
    std::fs::write(
        out.join("trampoline_offsets.rs"),
        format!(
            "// GENERATED by crates/kernel/build.rs from trampoline.asm.\n\
             // Do not edit: these are the byte offsets of `entry_slot`,\n\
             // `cr3_slot` and `stack_slot` in the assembled blob.\n\
             pub const ENTRY: usize = {entry:#x};\n\
             pub const CR3: usize = {cr3:#x};\n\
             pub const STACK: usize = {stack:#x};\n"
        ),
    )
    .expect("failed to write trampoline_offsets.rs");

    // Separate from the trampoline derivation above: the e1000 C driver is
    // an independent link input and never touches the nasm offsets.
    build_e1000();
    build_r8169();
    build_vboxvideo();
    build_vmwgfx();
}

/// Compile the vendored, unmodified Linux e1000 driver
/// (`src/linuxkpi/e1000/linux-src/`) against the DragOS KPI headers and
/// archive it as `libe1000_kpi.a` for the kernel link.
///
/// Only runs when the `oracle-net` feature is enabled (cargo exports
/// `CARGO_FEATURE_ORACLE_NET`): that is the same feature that gates the Rust
/// glue referencing the driver's `module_init` wrapper
/// (`src/linuxkpi/e1000/mod.rs`), so a default build neither compiles nor
/// links the C driver. Uses plain `gcc`/`ar` through `Command` - the same
/// toolchain access as the nasm/rustc/ld steps above, no new Cargo
/// dependency.
fn build_e1000() {
    if std::env::var_os("CARGO_FEATURE_ORACLE_NET").is_none() {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let kpi = manifest.join("src/linuxkpi/e1000");
    let src = kpi.join("linux-src");
    let include = kpi.join("include");
    let canonical = manifest.join("../linuxkpi/include");

    // Rerun triggers: the directory watches catch file creation/deletion
    // (the first oracle source, a renamed header); editing any watched file
    // reruns this script. The driver sources and both include roots are
    // inputs to the objects below.
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", include.display());
    println!("cargo:rerun-if-changed={}", canonical.display());
    for f in ["e1000_main", "e1000_hw", "e1000_ethtool", "e1000_param"] {
        println!("cargo:rerun-if-changed={}", src.join(format!("{f}.c")).display());
    }

    // Same target classification as crates/linuxkpi/build.rs: the real
    // kernel build applies kernel codegen flags; a host `cargo check` only
    // syntax-checks with portable flags.
    let target = std::env::var("TARGET").unwrap_or_default();
    let target_os_none = std::env::var("CARGO_CFG_TARGET_OS")
        .map(|value| value == "none")
        .unwrap_or(false);
    let kernel_target =
        target.starts_with("x86_64") && (target.ends_with("-unknown-none") || target_os_none);

    // -nostdinc (as in artifacts/e1000-kpi/compile-check.sh) makes a missing
    // KPI header a hard error instead of silently resolving to a host uapi
    // header; the compiler's own freestanding include dir provides
    // <stddef.h>/<stdarg.h>.
    let gcc_include = String::from_utf8(
        Command::new("gcc")
            .arg("-print-file-name=include")
            .output()
            .expect("failed to run gcc for its include dir")
            .stdout,
    )
    .expect("gcc include dir is not UTF-8");
    let gcc_include = gcc_include.trim();
    assert!(!gcc_include.is_empty(), "gcc reported an empty include dir");

    let mut objects = Vec::new();
    for f in ["e1000_main", "e1000_hw", "e1000_ethtool", "e1000_param"] {
        let obj = out.join(format!("{f}.o"));
        let mut cmd = Command::new("gcc");
        cmd.args([
            "-std=gnu11",
            "-ffreestanding",
            "-fno-builtin",
            "-fno-stack-protector",
            "-fno-common",
            "-fno-strict-aliasing",
            "-O2",
            "-nostdinc",
        ])
        .arg("-isystem")
        .arg(gcc_include)
        .arg("-I")
        .arg(&include)
        .arg("-I")
        .arg(&canonical)
        .arg("-I")
        .arg(&src)
        .arg("-include")
        .arg("linux/e1000_kpi_ext.h");
        if kernel_target {
            // Mirrors the linuxkpi crate's KERNEL_FLAGS: static relocation,
            // kernel code model (kernel.ld links high), no red zone (an
            // interrupt can land on this stack), scalar codegen only.
            cmd.args([
                "-m64",
                "-mcmodel=kernel",
                "-fno-pic",
                "-mno-red-zone",
                "-mno-sse",
                "-mno-mmx",
                "-mno-avx",
                "-fno-unwind-tables",
                "-fno-asynchronous-unwind-tables",
            ]);
        }
        cmd.arg("-c").arg("-o").arg(&obj).arg(src.join(format!("{f}.c")));
        let status = cmd.status().expect("failed to run gcc for e1000");
        assert!(status.success(), "e1000 C compilation failed for {f}.c");
        objects.push(obj);
    }

    // `D` = deterministic archive (stable member metadata): the archive is a
    // pure function of the objects, so a rebuild of unchanged sources keeps
    // the same bytes.
    let lib = out.join("libe1000_kpi.a");
    let status = Command::new("ar")
        .arg("crsD")
        .arg(&lib)
        .args(&objects)
        .status()
        .expect("failed to run ar for e1000");
    assert!(status.success(), "e1000 archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=e1000_kpi");
}

/// Build the vDSO shared object (src/vdso_blob.rs) with the host
/// rustc + GNU ld, mirroring Ferrite's vdso/build.sh. Emits
/// `VDSO_BIN=<out>/vdso.so`; vdso.rs `include_bytes!`s it.

/// Build the vendored upstream Linux v6.12 `r8169` driver
/// (`src/linuxkpi/r8169/linux-src/`) against the DragOS KPI headers and
/// link it as `libr8169_kpi.a`.
///
/// Only runs when the `oracle-r8169` feature is enabled. A default build
/// neither compiles nor links the C driver.
fn build_r8169() {
    if std::env::var_os("CARGO_FEATURE_ORACLE_R8169").is_none() {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let kpi = manifest.join("src/linuxkpi/r8169");
    let src = kpi.join("linux-src");
    let include = kpi.join("include");
    let canonical = manifest.join("../linuxkpi/include");

    println!("cargo:rerun-if-changed={}", include.display());
    println!("cargo:rerun-if-changed={}", canonical.display());
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_ORACLE_R8169");

    // Optional `r8169_leds.c` is intentionally excluded (CONFIG_R8169_LEDS=0).
    let files = ["r8169_firmware", "r8169_phy_config", "r8169_main"];
    for f in files {
        println!("cargo:rerun-if-changed={}", src.join(format!("{f}.c")).display());
    }

    let target = std::env::var("TARGET").unwrap_or_default();
    let kernel_target = target.contains("x86_64") && target.contains("none");

    let gcc_include = String::from_utf8(
        Command::new("gcc")
            .arg("-print-file-name=include")
            .output()
            .expect("failed to run gcc for its include dir")
            .stdout,
    )
    .expect("gcc include dir is not UTF-8");
    let gcc_include = gcc_include.trim();
    assert!(!gcc_include.is_empty(), "gcc reported an empty include dir");

    let mut objects = Vec::new();
    for f in files {
        let obj = out.join(format!("{f}.o"));
        let mut cmd = Command::new("gcc");
        cmd.args([
            "-ffreestanding",
            "-fno-builtin",
            "-fno-stack-protector",
            "-fno-common",
            "-fno-strict-aliasing",
            "-O2",
            "-nostdinc",
        ])
        .arg("-isystem")
        .arg(gcc_include)
        .arg("-I")
        .arg(&include)
        .arg("-I")
        .arg(&canonical)
        .arg("-I")
        .arg(&src)
        .arg("-include")
        .arg("linux/r8169_kpi_ext.h");
        if kernel_target {
            cmd.args([
                "-m64",
                "-mcmodel=kernel",
                "-fno-pic",
                "-mno-red-zone",
                "-mno-sse",
                "-mno-mmx",
                "-mno-avx",
                "-fno-unwind-tables",
                "-fno-asynchronous-unwind-tables",
            ]);
        }
        cmd.arg("-c").arg("-o").arg(&obj).arg(src.join(format!("{f}.c")));
        let status = cmd.status().expect("failed to run gcc for r8169");
        assert!(status.success(), "r8169 C compilation failed for {f}.c");
        objects.push(obj);
    }

    let lib = out.join("libr8169_kpi.a");
    let status = Command::new("ar")
        .arg("crsD")
        .arg(&lib)
        .args(&objects)
        .status()
        .expect("failed to run ar for r8169");
    assert!(status.success(), "r8169 archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=r8169_kpi");
}

/// Build the vendored upstream Linux v6.12 `vboxvideo` driver
/// (`src/linuxkpi/vboxvideo/linux-src/`) against the DragOS KPI headers and
/// link it as `libvboxvideo_kpi.a`.
///
/// Only runs when the `oracle-vboxvideo` feature is enabled. A default build
/// neither compiles nor links the C driver.
fn build_vboxvideo() {
    if std::env::var_os("CARGO_FEATURE_ORACLE_VBOXVIDEO").is_none() {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let kpi = manifest.join("src/linuxkpi/vboxvideo");
    let src = kpi.join("linux-src");
    let canonical = manifest.join("../linuxkpi/include");
    let include = kpi.join("include");

    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", include.display());
    println!("cargo:rerun-if-changed={}", canonical.display());
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_ORACLE_VBOXVIDEO");

    let files = [
        "hgsmi_base",
        "modesetting",
        "vbva_base",
        "vbox_drv",
        "vbox_hgsmi",
        "vbox_irq",
        "vbox_main",
        "vbox_mode",
        "vbox_ttm",
    ];
    for f in files {
        println!("cargo:rerun-if-changed={}", src.join(format!("{f}.c")).display());
    }

    let target = std::env::var("TARGET").unwrap_or_default();
    let target_os_none = std::env::var("CARGO_CFG_TARGET_OS")
        .map(|value| value == "none")
        .unwrap_or(false);
    let kernel_target =
        target.starts_with("x86_64") && (target.ends_with("-unknown-none") || target_os_none);

    let gcc_include = String::from_utf8(
        Command::new("gcc")
            .arg("-print-file-name=include")
            .output()
            .expect("failed to run gcc for its include dir")
            .stdout,
    )
    .expect("gcc include dir is not UTF-8");
    let gcc_include = gcc_include.trim();
    assert!(!gcc_include.is_empty(), "gcc reported an empty include dir");

    let mut objects = Vec::new();
    for f in files {
        let obj = out.join(format!("vboxvideo_{f}.o"));
        let mut cmd = Command::new("gcc");
        cmd.args([
            "-std=gnu11",
            "-ffreestanding",
            "-fno-builtin",
            "-fno-stack-protector",
            "-fno-common",
            "-fno-strict-aliasing",
            "-O2",
            "-nostdinc",
        ])
        .arg("-isystem")
        .arg(gcc_include)
        .arg("-I")
        .arg(&include)
        .arg("-I")
        .arg(&canonical)
        .arg("-I")
        .arg(&src)
        .arg("-include")
        .arg("linux/vbox_kpi_ext.h");
        if kernel_target {
            cmd.args([
                "-m64",
                "-mcmodel=kernel",
                "-fno-pic",
                "-mno-red-zone",
                "-mno-sse",
                "-mno-mmx",
                "-mno-avx",
                "-fno-unwind-tables",
                "-fno-asynchronous-unwind-tables",
            ]);
        }
        cmd.arg("-c").arg("-o").arg(&obj).arg(src.join(format!("{f}.c")));
        let status = cmd.status().expect("failed to run gcc for vboxvideo");
        assert!(status.success(), "vboxvideo C compilation failed for {f}.c");
        objects.push(obj);
    }

    let lib = out.join("libvboxvideo_kpi.a");
    let _ = std::fs::remove_file(&lib);
    let status = Command::new("ar")
        .arg("crsD")
        .arg(&lib)
        .args(&objects)
        .status()
        .expect("failed to run ar for vboxvideo");
    assert!(status.success(), "vboxvideo archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=vboxvideo_kpi");
}

/// Build the vendored upstream Linux v6.12 `vmwgfx` 3D DRM driver
/// (`src/linuxkpi/vmwgfx/linux-src/`) against the DragOS KPI headers and
/// archive it as `libvmwgfx_kpi.a`.
///
/// Only runs when the `oracle-vmwgfx` feature is enabled. A default build
/// neither compiles nor links the C driver.
fn build_vmwgfx() {
    if std::env::var_os("CARGO_FEATURE_ORACLE_VMWGFX").is_none() {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let kpi = manifest.join("src/linuxkpi/vmwgfx");
    let src = kpi.join("linux-src");
    let canonical = manifest.join("../linuxkpi/include");
    let include = kpi.join("include");

    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", include.display());
    println!("cargo:rerun-if-changed={}", canonical.display());
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_ORACLE_VMWGFX");

    let files = [
        "ttm_object",
        "vmwgfx_binding",
        "vmwgfx_blit",
        "vmwgfx_bo",
        "vmwgfx_cmd",
        "vmwgfx_cmdbuf",
        "vmwgfx_cmdbuf_res",
        "vmwgfx_context",
        "vmwgfx_cotable",
        "vmwgfx_devcaps",
        "vmwgfx_drv",
        "vmwgfx_execbuf",
        "vmwgfx_fence",
        "vmwgfx_gem",
        "vmwgfx_gmr",
        "vmwgfx_gmrid_manager",
        "vmwgfx_ioctl",
        "vmwgfx_irq",
        "vmwgfx_kms",
        "vmwgfx_ldu",
        "vmwgfx_mob",
        "vmwgfx_msg",
        "vmwgfx_overlay",
        "vmwgfx_page_dirty",
        "vmwgfx_prime",
        "vmwgfx_resource",
        "vmwgfx_scrn",
        "vmwgfx_shader",
        "vmwgfx_simple_resource",
        "vmwgfx_so",
        "vmwgfx_stdu",
        "vmwgfx_streamoutput",
        "vmwgfx_surface",
        "vmwgfx_system_manager",
        "vmwgfx_ttm_buffer",
        "vmwgfx_va",
        "vmwgfx_validation",
        "vmwgfx_vkms",
    ];
    for f in files {
        println!("cargo:rerun-if-changed={}", src.join(format!("{f}.c")).display());
    }

    let target = std::env::var("TARGET").unwrap_or_default();
    let target_os_none = std::env::var("CARGO_CFG_TARGET_OS")
        .map(|value| value == "none")
        .unwrap_or(false);
    let kernel_target =
        target.starts_with("x86_64") && (target.ends_with("-unknown-none") || target_os_none);

    let gcc_include = String::from_utf8(
        Command::new("gcc")
            .arg("-print-file-name=include")
            .output()
            .expect("failed to run gcc for its include dir")
            .stdout,
    )
    .expect("gcc include dir is not UTF-8");
    let gcc_include = gcc_include.trim();
    assert!(!gcc_include.is_empty(), "gcc reported an empty include dir");

    let mut objects = Vec::new();
    for f in files {
        let obj = out.join(format!("vmwgfx_{f}.o"));
        let mut cmd = Command::new("gcc");
        cmd.args([
            "-std=gnu11",
            "-ffreestanding",
            "-fno-builtin",
            "-fno-stack-protector",
            "-fno-common",
            "-fno-strict-aliasing",
            "-Wno-int-conversion",
            "-Wno-incompatible-pointer-types",
            "-O2",
            "-nostdinc",
        ])
        .arg("-isystem")
        .arg(gcc_include)
        .arg("-I")
        .arg(&include)
        .arg("-I")
        .arg(&canonical)
        .arg("-I")
        .arg(&src)
        .arg("-include")
        .arg("linux/vmwgfx_kpi_ext.h");
        if kernel_target {
            cmd.args([
                "-m64",
                "-mcmodel=kernel",
                "-fno-pic",
                "-mno-red-zone",
                "-mno-sse",
                "-mno-mmx",
                "-mno-avx",
                "-fno-unwind-tables",
                "-fno-asynchronous-unwind-tables",
            ]);
        }
        cmd.arg("-c").arg("-o").arg(&obj).arg(src.join(format!("{f}.c")));
        let status = cmd.status().expect("failed to run gcc for vmwgfx");
        assert!(status.success(), "vmwgfx C compilation failed for {f}.c");
        objects.push(obj);
    }

    let lib = out.join("libvmwgfx_kpi.a");
    let _ = std::fs::remove_file(&lib);
    let status = Command::new("ar")
        .arg("crsD")
        .arg(&lib)
        .args(&objects)
        .status()
        .expect("failed to run ar for vmwgfx");
    assert!(status.success(), "vmwgfx archive failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=vmwgfx_kpi");
}

fn build_vdso() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out.join("vdso_blob.o");
    let so = out.join("vdso.so");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());

    let status = Command::new(&rustc)
        .args(["--edition", "2021", "--crate-type", "lib", "--emit=obj"])
        .args(["--crate-name", "dragos_vdso"])
        .args(["--target", "x86_64-unknown-linux-gnu"])
        .args([
            "-C", "panic=abort",
            "-C", "opt-level=3",
            "-C", "relocation-model=pic",
            "-C", "debuginfo=0",
            "-C", "codegen-units=1",
        ])
        .arg("-o")
        .arg(&obj)
        .arg(manifest.join("src/vdso_blob.rs"))
        .status()
        .expect("failed to run rustc for vdso blob");
    assert!(status.success(), "vdso blob rustc failed");

    let status = Command::new("ld")
        .args(["-shared", "-nostdlib", "-zmax-page-size=4096", "--gc-sections"])
        .arg(format!("--version-script={}", manifest.join("vdso/vdso.lds").display()))
        .arg(format!("-T{}", manifest.join("vdso/link.ld").display()))
        .args(["-soname=linux-vdso.so.1", "--hash-style=both", "--eh-frame-hdr", "-znorelro", "--build-id=none"])
        .arg("-o")
        .arg(&so)
        .arg(&obj)
        .status()
        .expect("failed to run ld for vdso blob; is binutils installed?");
    assert!(status.success(), "vdso blob ld failed");

    println!("cargo:rustc-env=VDSO_BIN={}", so.display());
}

