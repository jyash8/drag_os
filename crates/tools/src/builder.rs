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
