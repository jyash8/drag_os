use std::path::{Path, PathBuf};
use std::process::Command;

pub fn project_root() -> PathBuf {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap());
    let mut p = manifest_dir;
    while p.ends_with("tools") || p.ends_with("crates") {
        p = p.parent().unwrap().to_path_buf();
    }
    // `main` resolves the root once at startup, before dispatching any
    // command, so this is the single builder entry point the `test` path
    // passes through (`main.rs`: `let root = builder::project_root();` then
    // `test_runner::run_all_tests`). `tools test` never builds, so warn --
    // only for `test`, so `build`/`run` are unaffected -- when the artifacts
    // QEMU boots are older than the tree. See `check_test_freshness`.
    if std::env::args().nth(1).as_deref() == Some("test") {
        let _ = check_test_freshness(&p);
    }
    p
}

pub fn build_fs(root: &Path) -> Result<(), String> {
    println!("==> [tools] Building filesystem (initrd.tar & disk.img)");
    let script = root.join("scripts/build-fs.sh");
    if !script.exists() {
        return Err(format!("Script not found: {}", script.display()));
    }
    let status = Command::new("bash")
        .arg(&script)
        .current_dir(root)
        .status()
        .map_err(|e| format!("Failed to execute build-fs.sh: {}", e))?;

    if status.success() {
        // `scripts/build-fs.sh` writes `esp/efi/boot/{kernel.elf,initrd.tar}`
        // but never touches `esp_fat32.img`, which is the disk QEMU actually
        // boots. Without this repack the image keeps the previous kernel and
        // the previous initrd (and therefore the previous test binaries), so
        // `tools test` silently exercises code that is not in the tree. The
        // repack is cheap: the image is sparse and only `esp/efi/boot/` is
        // copied into it.
        crate::build_fs::create_esp_fat32_img(root)?;
        println!("==> [tools] Filesystem build successful");
        Ok(())
    } else {
        Err(format!("build-fs.sh failed with exit status: {}", status))
    }
}

pub fn build_kernel(root: &Path) -> Result<(), String> {
    println!("==> [tools] Building DragOS kernel (release, x86_64-unknown-none)");
    let mut args = vec![
        "build",
        "--release",
        "-p",
        "kernel",
        "--target",
        "x86_64-unknown-none",
    ];
    // Optional kernel features by env, e.g. DRAGOS_KERNEL_FEATURES=oracle-net
    // builds the LinuxKPI C virtio-net oracle instead of the Rust driver.
    if let Ok(feats) = std::env::var("DRAGOS_KERNEL_FEATURES") {
        if !feats.is_empty() {
            args.push("--features");
            args.push(feats.leak());
        }
    }
    let status = Command::new("cargo")
        .args(&args)
        .current_dir(root)
        .status()
        .map_err(|e| format!("Failed to run cargo build for kernel: {}", e))?;

    if !status.success() {
        return Err(format!("Kernel cargo build failed with exit status: {}", status));
    }

    let src = root.join("target/x86_64-unknown-none/release/kernel");
    let esp_dir = root.join("esp/efi/boot");
    std::fs::create_dir_all(&esp_dir)
        .map_err(|e| format!("Failed to create esp directory {}: {}", esp_dir.display(), e))?;

    let dst_kernel = esp_dir.join("kernel");
    let dst_elf = esp_dir.join("kernel.elf");

    std::fs::copy(&src, &dst_kernel)
        .map_err(|e| format!("Failed to copy kernel to {}: {}", dst_kernel.display(), e))?;
    std::fs::copy(&src, &dst_elf)
        .map_err(|e| format!("Failed to copy kernel to {}: {}", dst_elf.display(), e))?;

    println!("==> [tools] Kernel deployed to {}", dst_elf.display());
    Ok(())
}

pub fn build_bootloader(root: &Path) -> Result<(), String> {
    let dst = root.join("esp/efi/boot/bootx64.efi");
    if dst.exists() {
        println!("==> [tools] Drago bootloader already present at {}", dst.display());
        return Ok(());
    }
    println!("==> [tools] Building Drago bootloader (release, x86_64-unknown-uefi)");
    let status = Command::new("cargo")
        .args([
            "build",
            "--release",
            "-p",
            "bootloader",
            "--target",
            "x86_64-unknown-uefi",
        ])
        .current_dir(root)
        .status()
        .map_err(|e| format!("Failed to run cargo build for bootloader: {}", e))?;

    if !status.success() {
        return Err(format!("Bootloader cargo build failed with exit status: {}", status));
    }

    let src = root.join("target/x86_64-unknown-uefi/release/bootloader.efi");
    let esp_dir = root.join("esp/efi/boot");
    std::fs::create_dir_all(&esp_dir)
        .map_err(|e| format!("Failed to create esp directory {}: {}", esp_dir.display(), e))?;

    std::fs::copy(&src, &dst)
        .map_err(|e| format!("Failed to copy bootloader to {}: {}", dst.display(), e))?;

    println!("==> [tools] Bootloader deployed to {}", dst.display());
    Ok(())
}

pub fn build_all(root: &Path) -> Result<(), String> {
    // Order is load-bearing: `build_fs` packs `esp/efi/boot/` into
    // `esp_fat32.img`, and that image is what QEMU actually boots. Building
    // the filesystem first packs the *previous* kernel into the image and
    // then overwrites `esp/efi/boot/kernel.elf` with the new one, so every
    // `test` run boots a kernel that does not match the working tree.
    //
    // That failure is silent: the tests pass or fail on old code, and the
    // line numbers in a panic refer to a source file that no longer exists
    // in that form. Build the kernel first, then pack the ESP.
    build_kernel(root)?;
    build_fs(root)?;
    build_bootloader(root)?;
    verify_image_has_deployed_kernel(root)?;
    Ok(())
}

/// Assert that the kernel packed into `esp_fat32.img` is byte-identical to the
/// one `build_kernel` just deployed.
///
/// `tools test` does not build, so the image is the only thing that decides
/// which kernel the guest runs. A mismatch is never benign: the tests then
/// exercise code that is not in the working tree, and a panic's file:line
/// points into a source file that no longer exists in that form. Making the
/// check explicit turns a silent one-build lag into a hard failure.
fn verify_image_has_deployed_kernel(root: &Path) -> Result<(), String> {
    let img = root.join("esp_fat32.img");
    let deployed = root.join("esp/efi/boot/kernel.elf");
    let tmp = std::env::temp_dir().join("dragos-image-kernel.elf");
    let _ = std::fs::remove_file(&tmp);

    let status = Command::new("mcopy")
        .args([
            "-o",
            "-i",
            &img.to_string_lossy(),
            "::/efi/boot/kernel.elf",
            &tmp.to_string_lossy(),
        ])
        .status()
        .map_err(|e| format!("Failed to run mcopy for image verification: {}", e))?;
    if !status.success() {
        return Err("Failed to extract kernel.elf from esp_fat32.img".to_string());
    }

    let want = std::fs::read(&deployed)
        .map_err(|e| format!("Failed to read {}: {}", deployed.display(), e))?;
    let got = std::fs::read(&tmp)
        .map_err(|e| format!("Failed to read {}: {}", tmp.display(), e))?;
    let _ = std::fs::remove_file(&tmp);

    if want != got {
        return Err(format!(
            "esp_fat32.img contains a stale kernel ({} bytes) but {} is {} bytes. \
             The image is what QEMU boots, so `tools test` would run the wrong code. \
             Ensure build_kernel() runs before build_fs().",
            got.len(),
            deployed.display(),
            want.len()
        ));
    }
    println!("==> [tools] Verified esp_fat32.img kernel matches the deployed kernel");
    Ok(())
}

/// File modification time, or `None` if the path is absent/unreadable.
fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Warn when the artifacts `tools test` boots are older than what is in the
/// tree. `tools test` does not build: QEMU boots `esp_fat32.img`, which
/// `build_fs` packed from `esp/efi/boot/` the last time `tools build` ran. If
/// the kernel or the initrd has been rebuilt since that pack, the suite runs
/// old code and a failure points at source files that may no longer exist in
/// that form.
///
/// This never fails the run (some tests are host-only), so the `Err` variant
/// is reserved for a future hard mode and callers may ignore it. Missing
/// files are treated as "nothing to compare" -- a fresh checkout with no
/// build artifacts has nothing to warn about.
///
/// Called from `project_root` only when the command is `test`.
pub fn check_test_freshness(root: &Path) -> Result<(), String> {
    const WARNING: &str = "WARNING: esp image is stale (kernel/initrd newer) - run `cargo run -p tools -- build` first; continuing may test OLD code";

    let esp_boot = root.join("esp/efi/boot");
    let esp_kernel = esp_boot.join("kernel.elf");
    let initrd = esp_boot.join("initrd.tar");
    let image = root.join("esp_fat32.img");

    // The kernel `cargo build` output is `kernel` (not `kernel.elf`) under
    // `target/x86_64-unknown-none/release/` unless `CARGO_TARGET_DIR` says
    // otherwise; accept `kernel.elf` too in case a different toolchain
    // layout produced it, and use whichever is newest.
    let target_dir = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => root.join("target"),
    };
    let kernel_release = target_dir.join("x86_64-unknown-none/release");
    let kernel_out = ["kernel.elf", "kernel"]
        .iter()
        .map(|name| kernel_release.join(name))
        .filter_map(|path| mtime(&path).map(|t| (path, t)))
        .max_by_key(|(_, t)| *t);

    let mut stale: Vec<String> = Vec::new();

    // Kernel built but not deployed into the ESP directory.
    if let Some((built_path, built_at)) = &kernel_out {
        match mtime(&esp_kernel) {
            Some(deployed_at) if *built_at > deployed_at => stale.push(format!(
                "{} is newer than {}",
                built_path.display(),
                esp_kernel.display()
            )),
            None => stale.push(format!(
                "{} is missing but the kernel was built",
                esp_kernel.display()
            )),
            _ => {}
        }
    }

    // Staged in esp/efi/boot but not packed into the image QEMU boots.
    // `build_kernel` also deploys into esp/efi/boot, so a kernel-only build
    // leaves the deployed kernel newer than the image.
    for staged in [&esp_kernel, &initrd] {
        if let (Some(staged_at), Some(image_at)) = (mtime(staged), mtime(&image)) {
            if staged_at > image_at {
                stale.push(format!(
                    "{} is newer than {}",
                    staged.display(),
                    image.display()
                ));
            }
        }
    }

    if !stale.is_empty() {
        eprintln!("{}", WARNING);
        for reason in &stale {
            eprintln!("  stale: {}", reason);
        }
    }
    Ok(())
}
