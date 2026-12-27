//! build_fs.rs — Builds the DragOS filesystem staging (initrd.tar & disk.img).
//!
//! This is a Rust port of scripts/build-fs.sh, staged incrementally.
//! Each function here handles one logical group of staging work.

use std::fs;
use std::path::Path;

pub fn build_fs(root: &Path) -> Result<(), String> {
    println!("==> [tools] Building filesystem (initrd.tar & disk.img)");

    let staging = root.join("tmp").join("dragos-fs");
    fs::remove_dir_all(&staging).ok();
    fs::create_dir_all(&staging)
        .map_err(|e| format!("Failed to create staging dir: {}", e))?;

    stage_dirs(&staging)?;
    stage_configs(&staging, root)?;
    stage_fonts(&staging)?;
    stage_probes(&staging, root)?;
    stage_netsurf(&staging, root)?;
    stage_epiphany(&staging)?;
    stage_sshd(&staging, root)?;
    stage_dropbear(&staging, root)?;
    stage_draginit_tomls(&staging, root)?;
    stage_init_sh(&staging)?;
    stage_etc(&staging)?;

    // Package initrd.tar (the bootloader loads esp/efi/boot/initrd.tar)
    package_initrd(root, &staging)?;

    // Create esp_fat32.img (FAT32 disk image) from the ESP directory,
    // since the ESP is too large for QEMU's fat: backend (FAT16 limit ~516MB).
    create_esp_fat32_img(root)?;

    println!("==> [tools] Filesystem staging complete at {}", staging.display());
    Ok(())
}

/// Create esp_fat32.img — a FAT32 disk image populated from esp/efi/boot/.
/// Needed because QEMU's `fat:` backend defaults to FAT16 and cannot handle
/// directories larger than ~516MB. Uses mtools (no root required).
pub(crate) fn create_esp_fat32_img(root: &Path) -> Result<(), String> {
    let esp_dir = root.join("esp");
    let img_path = root.join("esp_fat32.img");

    // Remove any existing image
    let _ = fs::remove_file(&img_path);

    // Create a 2GB sparse FAT32 image
    let status = std::process::Command::new("truncate")
        .args(["-s", "2G", &img_path.to_string_lossy()])
        .status()
        .map_err(|e| format!("Failed to truncate esp_fat32.img: {}", e))?;
    if !status.success() {
        return Err("Failed to create esp_fat32.img (truncate)".to_string());
    }

    // Format as FAT32
    let status = std::process::Command::new("mkfs.vfat")
        .args(["-F", "32", &img_path.to_string_lossy()])
        .status()
        .map_err(|e| format!("Failed to mkfs.vfat esp_fat32.img: {}", e))?;
    if !status.success() {
        return Err("Failed to format esp_fat32.img".to_string());
    }

    // Copy all ESP contents to the image using mtools with -i flag.
    // We set HOME to a temp dir so mtools doesn't pick up a stale ~/.mtoolsrc
    // that might point to a different image.
    let tmp_home = std::env::temp_dir().join("dragos-mtools-home");
    fs::create_dir_all(&tmp_home).ok();

    let efi_boot = esp_dir.join("efi").join("boot");
    if efi_boot.exists() {
        // Create EFI/BOOT directory on image (must create parent first)
        let _ = std::process::Command::new("mmd")
            .env("HOME", &tmp_home)
            .args(["-i", &img_path.to_string_lossy(), "::/EFI"])
            .status();
        let _ = std::process::Command::new("mmd")
            .env("HOME", &tmp_home)
            .args(["-i", &img_path.to_string_lossy(), "::/EFI/BOOT"])
            .status();

        // Copy all files from esp/efi/boot/ to image::/EFI/BOOT/
        // mcopy needs a directory target (trailing slash), not an explicit file path.
        for entry in fs::read_dir(&efi_boot).map_err(|e| format!("Failed to read ESP boot dir: {}", e))? {
            let entry = entry.map_err(|e| format!("Failed to read ESP boot entry: {}", e))?;
            let path = entry.path();
            if path.is_file() {
                let name = path.file_name().unwrap().to_string_lossy();
                let status = std::process::Command::new("mcopy")
                    .env("HOME", &tmp_home)
                    .args(["-i", &img_path.to_string_lossy(), &path.to_string_lossy(), "::/EFI/BOOT/"])
                    .status()
                    .map_err(|e| format!("Failed to mcopy {}: {}", name, e))?;
                if !status.success() {
                    eprintln!("[WARN] Failed to copy {} to esp_fat32.img", name);
                }
            }
        }
    }

    println!("==> [tools] Created esp_fat32.img ({} bytes)", img_path.display());
    Ok(())
}

/// Package the staging directory into initrd.tar at esp/efi/boot/initrd.tar.
/// Keeps initrd minimal: excludes large data, pseudo-filesystems, per-boot generated files.
fn package_initrd(root: &Path, staging: &Path) -> Result<(), String> {
    let esp_dir = root.join("esp/efi/boot");
    fs::create_dir_all(&esp_dir).map_err(|e| format!("Failed to create esp dir: {}", e))?;

    let tar_path = esp_dir.join("initrd.tar");
    let file = fs::File::create(&tar_path).map_err(|e| format!("Failed to create initrd.tar: {}", e))?;
    let mut tar = tar::Builder::new(file);

    // Excluded paths: large data, pseudo-filesystems, per-boot generated files
    // NOTE: etc/ssh/ssh_host_ is NOT excluded — host keys are generated at build
    // time and must be in the initrd for sshd to start.
    let excluded_prefixes = [
        "root/Pictures/Wallpapers/",
        "proc/",
        "dev/",
        "sys/",
        "tmp/",
    ];

    add_dir_to_tar(&mut tar, staging, staging, &excluded_prefixes)?;

    tar.into_inner().map_err(|e| format!("Failed to finalize tar: {}", e))?;
    Ok(())
}

/// Recursively add files from `dir` to the tar archive.
fn add_dir_to_tar(
    tar: &mut tar::Builder<fs::File>,
    staging: &Path,
    dir: &Path,
    excluded_prefixes: &[&str],
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("Failed to read dir {}: {}", dir.display(), e))? {
        let entry = entry.map_err(|e| format!("Failed to read dir entry: {}", e))?;
        let path = entry.path();
        let rel = path.strip_prefix(staging).map_err(|e| format!("Path prefix error: {}", e))?;
        let rel_str = rel.to_string_lossy();

        if excluded_prefixes.iter().any(|prefix| rel_str.starts_with(prefix)) {
            continue;
        }

        if path.is_dir() {
            add_dir_to_tar(tar, staging, &path, excluded_prefixes)?;
        } else if path.is_file() {
            tar.append_path_with_name(path.clone(), rel)
                .map_err(|e| format!("Failed to add {} to tar: {}", rel.display(), e))?;
        }
    }
    Ok(())
}

/// Stage core FHS directory structure.
fn stage_dirs(staging: &Path) -> Result<(), String> {
    let dirs = [
        "bin", "sbin", "etc", "lib", "lib64", "usr/bin", "usr/lib",
        "dev", "dev/dri", "dev/input", "dev/snd", "dev/shm", "dev/pts",
        "proc", "sys", "tmp", "var", "root", "run", "run/sshd",
    ];
    for d in dirs {
        fs::create_dir_all(staging.join(d))
            .map_err(|e| format!("Failed to create {}: {}", d, e))?;
    }
    fs::set_permissions(staging.join("tmp"), std::os::unix::fs::PermissionsExt::from_mode(0o1777))
        .map_err(|e| format!("Failed to chmod /tmp: {}", e))?;
    Ok(())
}

/// Stage /etc config files (passwd, group, hosts, resolv.conf, etc.).
fn stage_configs(staging: &Path, root: &Path) -> Result<(), String> {
    let etc = staging.join("etc");
    fs::create_dir_all(&etc).map_err(|e| format!("Failed to create /etc: {}", e))?;

    fs::write(
        etc.join("passwd"),
        "root:x:0:0:root:/root:/bin/sh\nuser:x:1000:1000:user:/root:/bin/sh\nsshd:x:74:74:Privilege-separated SSH:/var/empty:/bin/sh\nnobody:x:65534:65534:nobody:/nonexistent:/bin/false\n",
    ).map_err(|e| format!("Failed to write /etc/passwd: {}", e))?;

    // /etc/shadow: root password hash so password auth works (dropbear uses
    // crypt()/getpwnam just like OpenSSH). The password field in /etc/passwd
    // is "x" (shadow placeholder); without a shadow file, password auth fails.
    // Root password: "dragos" (SHA-512). User has no password hash (locked).
    fs::write(
        etc.join("shadow"),
        "root:$6$BY0bhFx6PgxcyWG3$6cikara4DPvlj84NGoyaRsrfyD4TdxF/PWWsmFG81dpjWBLOSDWRfjG51h32693gGHMwLeCppGSYWxk3tD3Rl0:19645:0:99999:7:::\nuser:*:19645:0:99999:7:::\n",
    ).map_err(|e| format!("Failed to write /etc/shadow: {}", e))?;
    fs::set_permissions(&etc.join("shadow"), std::os::unix::fs::PermissionsExt::from_mode(0o640))
        .map_err(|e| format!("Failed to chmod shadow: {}", e))?;

    fs::write(
        etc.join("group"),
        "root:x:0:\nuser:x:1000:\nsshd:x:74:\nnobody:x:65534:\nnogroup:x:65534:\n",
    ).map_err(|e| format!("Failed to write /etc/group: {}", e))?;

    fs::write(
        etc.join("hosts"),
        "127.0.0.1   localhost dragos\n::1         localhost ip6-localhost ip6-loopback\n",
    ).map_err(|e| format!("Failed to write /etc/hosts: {}", e))?;

    fs::write(
        etc.join("resolv.conf"),
        "nameserver 10.0.2.3\nnameserver 1.1.1.1\nnameserver 8.8.8.8\n",
    ).map_err(|e| format!("Failed to write /etc/resolv.conf: {}", e))?;

    // Copy /etc/ld-musl-x86_64.path if present
    let ld_musl_path = root.join("initrd/lib/ld-musl-x86_64.so.1");
    if ld_musl_path.exists() {
        fs::copy(&ld_musl_path, staging.join("lib/ld-musl-x86_64.so.1"))
            .map_err(|e| format!("Failed to copy ld-musl: {}", e))?;
    }

    Ok(())
}

/// Stage fonts (.ttf/.ttc files) and fontconfig .uuid markers.
fn stage_fonts(staging: &Path) -> Result<(), String> {
    let fonts_dir = staging.join("usr/share/fonts");
    fs::create_dir_all(&fonts_dir).map_err(|e| format!("Failed to create fonts dir: {}", e))?;

    // Base Latin + mono, then CJK + Arabic coverage so example.com / general
    // web text stops rendering as tofu boxes (docs/next-steps.md §2). The CJK
    // font is the FULL regular-weight Noto Sans CJK collection (~19 MB;
    // JP/KR/SC/TC/HK faces) -- a subset was considered and rejected because
    // any curated CJK subset risks missing glyphs (tofu is the bug being
    // fixed) and subsetting needs a host fontTools/pyftsubset dependency.
    // Mirrors scripts/build-fs.sh; keep the two lists in sync.
    let font_files = [
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/TTF/JetBrainsMonoNLNerdFontPropo-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansArabic-Regular.ttf",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    ];
    for f in font_files {
        let src = Path::new(f);
        if src.exists() {
            let dst = fonts_dir.join(src.file_name().unwrap());
            fs::copy(src, &dst).map_err(|e| format!("Failed to copy {}: {}", f, e))?;
        }
    }

    // Create .uuid files so fontconfig trusts font directories.
    for uuid_content in ["dragos-fonts-uuid-00000000-0000-0000-0000-000000000001"] {
        let uuid_path = fonts_dir.join(".uuid");
        fs::write(&uuid_path, uuid_content)
            .map_err(|e| format!("Failed to write fonts/.uuid: {}", e))?;
        break; // only write once
    }

    // Copy X11 locale data for fontconfig/Pango/GTK.
    let x11_locale_src = Path::new("/usr/share/X11/locale");
    if x11_locale_src.exists() {
        let x11_locale_dst = staging.join("usr/share/X11/locale");
        fs::create_dir_all(&x11_locale_dst).map_err(|e| format!("Failed to create X11 locale dir: {}", e))?;
        copy_dir_all(x11_locale_src, &x11_locale_dst)?;
    }

    // Copy locale.alias
    let locale_alias_src = Path::new("/usr/share/locale/locale.alias");
    if locale_alias_src.exists() {
        let locale_dst = staging.join("usr/share/locale/locale.alias");
        fs::create_dir_all(locale_dst.parent().unwrap()).map_err(|e| format!("Failed to create locale dir: {}", e))?;
        fs::copy(locale_alias_src, &locale_dst).map_err(|e| format!("Failed to copy locale.alias: {}", e))?;
    }

    Ok(())
}

/// Stage guest test probes compiled from `initrd/*.c`.
///
/// Mirrors the probe loop in `scripts/build-fs.sh`: each `initrd/<name>.c`
/// is compiled with host gcc (`-O2 -D_GNU_SOURCE -pthread -static`) and
/// staged at both `$STAGING/usr/bin/<name>` and `$STAGING/<name>` so the
/// guest can run it whether its rootfs is initrd or disk.img.
fn stage_probes(staging: &Path, root: &Path) -> Result<(), String> {
    let probe_names = [
        "ltp_mmap", "ltp_mremap", "ltp_mprotect", "ltp_sem", "ltp_preadv2",
        "ltp_msgshm", "ltp_memadv", "ltp_futex", "ltp_pipe", "ltp_epoll",
        "ltp_eventfd", "ltp_fcntl", "ltp_mq", "ltp_signal", "ltp_proc",
        "ltp_time", "ltp_fs", "ltp_socket", "ltp_cred", "mq_probe",
        "v2shoot_probe", "cloexec_probe", "exec_cloexec_probe",
        "wait_status_probe", "abi_probe", "sendfile_probe", "sigsuspend_probe",
        "unix2conn_probe", "pid1_reap_probe", "seccomp_probe",
        "inotify_storm_probe", "inotify_probe", "vdso_probe",
        "bwrap_stage_probe", "bwrap_accept", "firefox_headless",
        "io_uring_probe", "cgroup_probe", "oom_probe", "oom_stress_probe", "landlock_probe",
        "fdatasync_probe", "proc_sys_probe", "gfxtest_probe", "demand_probe",
        "mmap_probe", "mseal_probe", "cachestat_probe", "proc_madvise_probe",
        "vmstress_probe", "pty_probe", "niri_probe", "ferrite_probe",
        "niri_support_probe", "correctness_probe", "fuzz_probe",
        "ptrace_probe", "signalfd_probe", "clone3_probe", "mountapi_test",
        "login_kms_probe", "fbdev_probe", "reboot_magic_probe",
        "input_ts_probe", "fifo_probe", "hda_probe", "uaudio_probe",
        "ipv6_probe", "camera_probe", "vfat_probe", "regs_canary",
        "wifi_probe", "coh_probe", "coh_lifetime_probe", "dlchurn_probe",
        "pipe_raw_probe", "mmap_fixed_probe", "bwrap_sec_probe",
        "tmpfs_ts_probe", "sync_range_probe", "xattr_probe", "core_probe",
        "singlestep_probe", "tcp_keepalive_probe", "spec_sig_probe",
        "spec_misc_probe", "spec_time_probe", "eventfd_poll_probe",
        "signalfd_poll_probe", "exe_probe", "xul_probe", "fbcap",
    ];
    let usr_bin = staging.join("usr/bin");
    fs::create_dir_all(&usr_bin).map_err(|e| format!("Failed to create usr/bin: {}", e))?;
    for name in &probe_names {
        let src = root.join("initrd").join(format!("{name}.c"));
        if !src.exists() {
            continue;
        }
        let bin = root.join("initrd").join(*name);
        let status = std::process::Command::new("gcc")
            .args([
                "-O2",
                "-D_GNU_SOURCE",
                "-pthread",
                "-static",
                "-o",
                bin.to_str().expect("initrd path must be UTF-8"),
                src.to_str().expect("initrd path must be UTF-8"),
            ])
            .status()
            .map_err(|e| format!("Failed to run gcc for {name}: {e}"))?;
        if !status.success() {
            eprintln!("[build-fs] WARNING: could not build {name} (host gcc), skipping");
            continue;
        }
        // Stage at usr/bin/<name> and /<name> (root, like other test binaries).
        let dst_usr = usr_bin.join(name);
        fs::copy(&bin, &dst_usr)
            .map_err(|e| format!("Failed to copy {name} to usr/bin: {e}"))?;
        fs::set_permissions(&dst_usr, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod {name} usr/bin: {e}"))?;
        let dst_root = staging.join(name);
        fs::copy(&bin, &dst_root)
            .map_err(|e| format!("Failed to copy {name} to root: {e}"))?;
        fs::set_permissions(&dst_root, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod {name} root: {e}"))?;
        println!("[build-fs] {name} built from source");
    }
    Ok(())
}

/// Recursively copy a directory (used for X11 locale, etc.).
fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("Failed to create {}: {}", dst.display(), e))?;
    for entry in fs::read_dir(src).map_err(|e| format!("Failed to read dir {}: {}", src.display(), e))? {
        let entry = entry.map_err(|e| format!("Failed to read dir entry: {}", e))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_all(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| format!("Failed to copy {} to {}: {}", src_path.display(), dst_path.display(), e))?;
        }
    }
    Ok(())
}

/// Stage NetSurf browser binary and wrapper.
fn stage_netsurf(staging: &Path, root: &Path) -> Result<(), String> {
    let netsurf_bin = Path::new("/tmp/netsurf_patched");
    if netsurf_bin.exists() {
        let dst = staging.join("usr/bin/netsurf");
        fs::create_dir_all(staging.join("usr/bin")).map_err(|e| format!("Failed to create usr/bin: {}", e))?;
        fs::copy(netsurf_bin, &dst).map_err(|e| format!("Failed to copy netsurf: {}", e))?;
        fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod netsurf: {}", e))?;
    }

    // Stage netsurf-wrap wrapper script.
    let netsurf_launch = Path::new("/tmp/netsurf_launch");
    if netsurf_launch.exists() {
        let wrap = staging.join("usr/bin/netsurf-wrap");
        let content = "#!/bin/sh\nexec /usr/bin/netsurf \"$@\"\n";
        fs::write(&wrap, content).map_err(|e| format!("Failed to write netsurf-wrap: {}", e))?;
        fs::set_permissions(&wrap, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod netsurf-wrap: {}", e))?;
    }

    // Stage test HTML page.
    let root_dir = staging.join("root");
    fs::create_dir_all(&root_dir).map_err(|e| format!("Failed to create /root: {}", e))?;
    let test_html = root_dir.join("test.html");
    let html_content = r#"<!DOCTYPE html>
<html>
<head><title>DragOS NetSurf Test</title></head>
<body style="background: white; color: black; padding: 20px; font-family: sans-serif;">
<h1>DragOS Web View</h1>
<p>NetSurf is running on DragOS with Wayland.</p>
<p>If you can read this text, rendering is working.</p>
</body>
</html>"#;
    fs::write(&test_html, html_content).map_err(|e| format!("Failed to write test.html: {}", e))?;
    fs::write(staging.join("test.html"), html_content).map_err(|e| format!("Failed to write /test.html: {}", e))?;

    // Stage SearchEngines file (needed at startup).
    let netsurf_dir = staging.join("usr/share/netsurf");
    fs::create_dir_all(&netsurf_dir).map_err(|e| format!("Failed to create netsurf dir: {}", e))?;
    let search_engines = netsurf_dir.join("SearchEngines");
    let se_content = "# NetSurf search engine configuration\n# Format: name\tshortcut\turl\nGoogle\t\tgoogle\t\thttps://www.google.com/search?q=%s\nBing\t\tbing\t\thttps://www.bing.com/search?q=%s\nDuckDuckGo\tddg\t\thttps://duckduckgo.com/?q=%s\n";
    fs::write(&search_engines, se_content).map_err(|e| format!("Failed to write SearchEngines: {}", e))?;

    // Stage mntns_test binary (compiled from initrd/mntns_test.c).
    let mntns_src = root.join("initrd/mntns_test.c");
    let mntns_bin = root.join("initrd/mntns_test");
    if mntns_src.exists() {
        // Compile with host gcc.
        let _ = std::process::Command::new("gcc")
            .args(["-O2", "-static", "-o"])
            .arg(&mntns_bin)
            .arg(&mntns_src)
            .status();
    }
    if mntns_bin.exists() {
        // Stage at /usr/bin/mntns_test and /mntns_test (root, like other test binaries).
        let dst_usr = staging.join("usr/bin/mntns_test");
        let dst_root = staging.join("mntns_test");
        fs::create_dir_all(staging.join("usr/bin")).map_err(|e| format!("Failed to create usr/bin: {}", e))?;
        fs::copy(&mntns_bin, &dst_usr).map_err(|e| format!("Failed to copy mntns_test: {}", e))?;
        fs::set_permissions(&dst_usr, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod mntns_test: {}", e))?;
        fs::copy(&mntns_bin, &dst_root).map_err(|e| format!("Failed to copy mntns_test to root: {}", e))?;
        fs::set_permissions(&dst_root, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod mntns_test root: {}", e))?;
    }

    // Stage bwrap_test binary (compiled from initrd/bwrap_test.c).
    let bwrap_src = root.join("initrd/bwrap_test.c");
    let bwrap_bin = root.join("initrd/bwrap_test");
    if bwrap_src.exists() {
        // Compile with host gcc.
        let _ = std::process::Command::new("gcc")
            .args(["-O2", "-static", "-o"])
            .arg(&bwrap_bin)
            .arg(&bwrap_src)
            .status();
    }
    if bwrap_bin.exists() {
        // Stage at /usr/bin/bwrap_test and /bwrap_test (root, like other test binaries).
        let dst_usr = staging.join("usr/bin/bwrap_test");
        let dst_root = staging.join("bwrap_test");
        fs::create_dir_all(staging.join("usr/bin")).map_err(|e| format!("Failed to create usr/bin: {}", e))?;
        fs::copy(&bwrap_bin, &dst_usr).map_err(|e| format!("Failed to copy bwrap_test: {}", e))?;
        fs::set_permissions(&dst_usr, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod bwrap_test: {}", e))?;
        fs::copy(&bwrap_bin, &dst_root).map_err(|e| format!("Failed to copy bwrap_test to root: {}", e))?;
        fs::set_permissions(&dst_root, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod bwrap_test root: {}", e))?;
    }

    Ok(())
}

/// Stage Epiphany browser and WebKitGTK shared libraries.
fn stage_epiphany(staging: &Path) -> Result<(), String> {
    let ephy_extract = Path::new("/tmp/opencode/ephy_extract");
    if !ephy_extract.exists() {
        return Ok(());
    }

    // Stage epiphany binary.
    let src_bin = ephy_extract.join("usr/bin/epiphany");
    if src_bin.exists() {
        let dst = staging.join("usr/bin/epiphany");
        fs::create_dir_all(staging.join("usr/bin")).map_err(|e| format!("Failed to create usr/bin: {}", e))?;
        fs::copy(&src_bin, &dst).map_err(|e| format!("Failed to copy epiphany: {}", e))?;
        fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod epiphany: {}", e))?;
    }

    // Stage libephy*.so shared libraries.
    let src_lib_dir = ephy_extract.join("usr/lib/epiphany");
    if src_lib_dir.exists() {
        let dst_lib_dir = staging.join("usr/lib/epiphany");
        fs::create_dir_all(&dst_lib_dir).map_err(|e| format!("Failed to create usr/lib/epiphany: {}", e))?;
        for entry in fs::read_dir(&src_lib_dir).map_err(|e| format!("Failed to read epiphany lib dir: {}", e))? {
            let entry = entry.map_err(|e| format!("Failed to read epiphany lib entry: {}", e))?;
            let path = entry.path();
            if path.is_file() {
                let dst = dst_lib_dir.join(path.file_name().unwrap());
                fs::copy(&path, &dst).map_err(|e| format!("Failed to copy {}: {}", path.display(), e))?;
                fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                    .map_err(|e| format!("Failed to chmod {}: {}", dst.display(), e))?;
            }
        }
    }

    // Stage WebKitGTK process binaries needed by Epiphany at runtime.
    let src_webkit_dir = ephy_extract.join("usr/lib/webkitgtk-6.0");
    if src_webkit_dir.exists() {
        let dst_webkit_dir = staging.join("usr/lib/webkitgtk-6.0");
        fs::create_dir_all(&dst_webkit_dir).map_err(|e| format!("Failed to create usr/lib/webkitgtk-6.0: {}", e))?;
        for proc in ["WebKitWebProcess", "WebKitNetworkProcess", "WebKitGPUProcess"] {
            let src = src_webkit_dir.join(proc);
            if src.exists() {
                let dst = dst_webkit_dir.join(proc);
                fs::copy(&src, &dst).map_err(|e| format!("Failed to copy {}: {}", proc, e))?;
                fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                    .map_err(|e| format!("Failed to chmod {}: {}", dst.display(), e))?;
            }
        }
    }

    // Stage general shared libraries from ephy_extract/usr/lib (webkitgtk, javascriptcore, soup, etc.)
    // Copy ALL files with ".so" in their name (including versioned symlinks like libglib-2.0.so.0).
    // fs::copy follows symlinks, so symlinked libs become regular files at the destination — fine for runtime.
    let src_general_lib_dir = ephy_extract.join("usr/lib");
    if src_general_lib_dir.exists() {
        let dst_general_lib_dir = staging.join("usr/lib");
        fs::create_dir_all(&dst_general_lib_dir).map_err(|e| format!("Failed to create usr/lib: {}", e))?;
        for entry in fs::read_dir(&src_general_lib_dir).map_err(|e| format!("Failed to read general lib dir: {}", e))? {
            let entry = entry.map_err(|e| format!("Failed to read general lib entry: {}", e))?;
            let path = entry.path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if name.contains(".so") {
                let dst = dst_general_lib_dir.join(path.file_name().unwrap());
                if path.is_symlink() {
                    // Recreate symlink as a regular file copy of the target (runtime-friendly)
                    if let Ok(target) = std::fs::read_link(&path) {
                        if target.is_absolute() || target.starts_with("..") {
                            // Absolute or parent-ref symlink: copy the resolved file content instead
                            if path.is_file() {
                                let _ = fs::copy(&path, &dst).map_err(|e| format!("Failed to copy symlink {}: {}", path.display(), e));
                                let _ = fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755));
                            }
                        } else {
                            let _ = std::os::unix::fs::symlink(&target, &dst);
                        }
                    }
                } else if path.is_file() {
                    fs::copy(&path, &dst).map_err(|e| format!("Failed to copy {}: {}", path.display(), e))?;
                    let _ = fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755));
                }
            }
        }
    }

    Ok(())
}

/// Stage OpenSSH server (sshd) binary, host keys, and authorized_keys so that
/// `cargo run -p tools -- ssh` can log into the guest over forwarded port 2222.
fn stage_sshd(staging: &Path, root: &Path) -> Result<(), String> {
    // Find sshd binary on the host.
    let sshd_candidates = ["/usr/sbin/sshd", "/usr/bin/sshd", "/sbin/sshd"];
    let sshd_bin = sshd_candidates
        .iter()
        .find(|p| Path::new(p).exists())
        .map(Path::new)
        .ok_or_else(|| "sshd binary not found on host".to_string())?;

    // Copy sshd binary to /usr/sbin/sshd in the guest.
    let dst_sshd = staging.join("usr/sbin/sshd");
    fs::create_dir_all(staging.join("usr/sbin")).map_err(|e| format!("Failed to create usr/sbin: {}", e))?;
    fs::copy(sshd_bin, &dst_sshd).map_err(|e| format!("Failed to copy sshd: {}", e))?;
    fs::set_permissions(&dst_sshd, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| format!("Failed to chmod sshd: {}", e))?;

    // Copy sshd-session privilege separation helper.
    let sshd_session_candidates = ["/usr/lib/ssh/sshd-session", "/usr/libexec/sshd-session"];
    let sshd_session_bin = sshd_session_candidates
        .iter()
        .find(|p| Path::new(p).exists())
        .map(Path::new)
        .ok_or_else(|| "sshd-session binary not found on host".to_string())?;
    let dst_sshd_session = staging.join("usr/lib/ssh/sshd-session");
    fs::create_dir_all(staging.join("usr/lib/ssh")).map_err(|e| format!("Failed to create usr/lib/ssh: {}", e))?;
    fs::copy(sshd_session_bin, &dst_sshd_session).map_err(|e| format!("Failed to copy sshd-session: {}", e))?;
    fs::set_permissions(&dst_sshd_session, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| format!("Failed to chmod sshd-session: {}", e))?;

    // sshd shared library dependencies (from ldd output).
    let sshd_libs = [
        "/lib64/ld-linux-x86-64.so.2",
        "/usr/lib/libcrypto.so.4",
        "/usr/lib/libc.so.6",
        "/usr/lib/libz.so.1",
        "/usr/lib/libzstd.so.1",
        "/usr/lib/libm.so.6",
        "/usr/lib/libbrotlienc.so.1",
        "/usr/lib/libbrotlidec.so.1",
        "/usr/lib/libbrotlicommon.so.1",
        // sshd-session additional deps
        "/usr/lib/libcrypt.so.2",
        "/usr/lib/libcom_err.so.2",
        "/usr/lib/libpam.so.0",
        "/usr/lib/libgssapi_krb5.so.2",
        "/usr/lib/libkrb5.so.3",
        "/usr/lib/libaudit.so.1",
        "/usr/lib/libcap-ng.so.0",
        "/usr/lib/libresolv.so.2",
        "/usr/lib/libkeyutils.so.1",
        "/usr/lib/libk5crypto.so.3",
        "/usr/lib/libkrb5support.so.0",
        "/usr/lib/libnsl.so.1",
        "/usr/lib/libnss_files.so.2",
        "/usr/lib/libnss_dns.so.2",
        "/usr/lib/libcap.so.2",
    ];
    for lib in &sshd_libs {
        let src = Path::new(lib);
        if !src.exists() {
            return Err(format!("sshd dependency not found: {}", lib));
        }
        let dst = staging.join(lib.strip_prefix("/").unwrap());
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
        }
        fs::copy(src, &dst).map_err(|e| format!("Failed to copy {}: {}", lib, e))?;
        let _ = fs::set_permissions(&dst, std::os::unix::fs::PermissionsExt::from_mode(0o755));
    }

    // Generate SSH host keys and stage them at /etc/ssh/.
    let ssh_dir = staging.join("etc/ssh");
    fs::create_dir_all(&ssh_dir).map_err(|e| format!("Failed to create etc/ssh: {}", e))?;

    let host_key_types = [("ed25519", "ssh_host_ed25519_key"), ("rsa", "ssh_host_rsa_key"), ("ecdsa", "ssh_host_ecdsa_key")];
    for (algo, name) in host_key_types {
        let key_path = ssh_dir.join(name);
        if !key_path.exists() {
            let status = std::process::Command::new("ssh-keygen")
                .args(["-t", algo, "-f", key_path.to_str().unwrap(), "-N", "", "-q"])
                .status()
                .map_err(|e| format!("Failed to run ssh-keygen for {}: {}", name, e))?;
            if !status.success() {
                return Err(format!("ssh-keygen failed for {}", name));
            }
        }
        // Key was generated directly at key_path; just set permissions.
        let dst_key = ssh_dir.join(name);
        fs::set_permissions(&dst_key, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|e| format!("Failed to chmod host key {}: {}", name, e))?;
    }

    // Set up authorized_keys for root with the dev key's public key.
    let dev_key_pub = root.join(".dragos_dev_key.pub");
    if dev_key_pub.exists() {
        let root_ssh_dir = staging.join("root/.ssh");
        fs::create_dir_all(&root_ssh_dir).map_err(|e| format!("Failed to create root/.ssh: {}", e))?;
        let dst_auth = root_ssh_dir.join("authorized_keys");
        fs::copy(&dev_key_pub, &dst_auth).map_err(|e| format!("Failed to copy authorized_keys: {}", e))?;
        fs::set_permissions(&dst_auth, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|e| format!("Failed to chmod authorized_keys: {}", e))?;
        // Also set root/.ssh directory permissions (sshd StrictModes may check this).
        fs::set_permissions(&root_ssh_dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .map_err(|e| format!("Failed to chmod root/.ssh: {}", e))?;
    } else {
        return Err(".dragos_dev_key.pub not found; cannot set up authorized_keys".to_string());
    }

    Ok(())
}

/// Stage dropbear SSH server binary + host keys into the guest rootfs.
///
/// Dropbear is a single-binary SSH server that needs no sshd-session helper,
/// PAM, or privilege separation — it works on this kernel where OpenSSH's
/// sshd-session aborts in glibc's abort() hlt trap. Draginit's
/// `bootstrap_env()` (userspace/draginit/src/main.rs:271) already tries to
/// spawn dropbear at /usr/sbin/dropbear, /usr/bin/dropbear, or /sbin/dropbear
/// if the binary is present; this stage provides it.
fn stage_dropbear(staging: &Path, root: &Path) -> Result<(), String> {
    // Find the prebuilt dropbear server binary (built from dropbear source,
    // staged at initrd/dropbear) or fall back to host system paths.
    let dropbear_candidates: Vec<std::path::PathBuf> = vec![
        root.join("initrd/dropbear"),
        Path::new("/usr/sbin/dropbear").to_path_buf(),
        Path::new("/usr/bin/dropbear").to_path_buf(),
        Path::new("/sbin/dropbear").to_path_buf(),
    ];
    let dropbear_bin = dropbear_candidates
        .iter()
        .find(|p| p.exists())
        .ok_or_else(|| "dropbear binary not found (expected at initrd/dropbear or a host system path)".to_string())?;

    // Copy dropbear binary to /usr/sbin/dropbear in the guest.
    let dst_dropbear = staging.join("usr/sbin/dropbear");
    fs::create_dir_all(staging.join("usr/sbin")).map_err(|e| format!("Failed to create usr/sbin: {}", e))?;
    fs::copy(dropbear_bin, &dst_dropbear).map_err(|e| format!("Failed to copy dropbear: {}", e))?;
    fs::set_permissions(&dst_dropbear, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| format!("Failed to chmod dropbear: {}", e))?;

    // Find dropbearkey for generating host keys.
    let dropbearkey_candidates: Vec<std::path::PathBuf> = vec![
        root.join("initrd/dropbearkey"),
        Path::new("/usr/sbin/dropbearkey").to_path_buf(),
        Path::new("/usr/bin/dropbearkey").to_path_buf(),
    ];
    let dropbearkey_bin = dropbearkey_candidates
        .iter()
        .find(|p| p.exists())
        .ok_or_else(|| "dropbearkey binary not found (expected at initrd/dropbearkey or a host system path)".to_string())?;

    // Generate dropbear host keys at /etc/dropbear/.
    let dropbear_dir = staging.join("etc/dropbear");
    fs::create_dir_all(&dropbear_dir).map_err(|e| format!("Failed to create etc/dropbear: {}", e))?;

    let host_key_types = [
        ("rsa", "dropbear_rsa_host_key", "2048"),
        ("ecdsa", "dropbear_ecdsa_host_key", "521"),
        ("ed25519", "dropbear_ed25519_host_key", ""),
    ];
    for (algo, name, key_size) in host_key_types {
        let key_path = dropbear_dir.join(name);
        if !key_path.exists() {
            let mut args = vec!["-t", algo, "-f", key_path.to_str().unwrap()];
            if !key_size.is_empty() {
                args.push("-s");
                args.push(key_size);
            }
            let status = std::process::Command::new(&dropbearkey_bin)
                .args(&args)
                .status()
                .map_err(|e| format!("Failed to run dropbearkey for {}: {}", name, e))?;
            if !status.success() {
                return Err(format!("dropbearkey failed for {}", name));
            }
        }
        fs::set_permissions(&key_path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|e| format!("Failed to chmod host key {}: {}", name, e))?;
    }

    // Ensure authorized_keys for root (dropbear reads /root/.ssh/authorized_keys
    // by default, same as OpenSSH). stage_sshd() already copies it, but make
    // sure it's present even if stage_sshd is skipped.
    let dev_key_pub = root.join(".dragos_dev_key.pub");
    if dev_key_pub.exists() {
        let root_ssh_dir = staging.join("root/.ssh");
        fs::create_dir_all(&root_ssh_dir).map_err(|e| format!("Failed to create root/.ssh: {}", e))?;
        let dst_auth = root_ssh_dir.join("authorized_keys");
        if !dst_auth.exists() {
            fs::copy(&dev_key_pub, &dst_auth).map_err(|e| format!("Failed to copy authorized_keys: {}", e))?;
        }
        fs::set_permissions(&dst_auth, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|e| format!("Failed to chmod authorized_keys: {}", e))?;
        fs::set_permissions(&root_ssh_dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .map_err(|e| format!("Failed to chmod root/.ssh: {}", e))?;
    }

    Ok(())
}

/// Stage draginit TOML daemon configs.
fn stage_draginit_tomls(staging: &Path, _root: &Path) -> Result<(), String> {
    let draginit_dir = staging.join("etc/draginit");
    fs::create_dir_all(&draginit_dir).map_err(|e| format!("Failed to create /etc/draginit: {}", e))?;

    // Clear any existing TOMLs (staging tree may persist between builds)
    if let Ok(entries) = fs::read_dir(&draginit_dir) {
        for entry in entries.flatten() {
            if entry.path().extension().map_or(false, |ext| ext == "toml") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    // 05-dbus.toml
    fs::write(
        draginit_dir.join("05-dbus.toml"),
        r#"[daemon]
name = "dbus-daemon"
path = "/usr/bin/dbus-daemon"
args = ["--config-file=/usr/share/dbus-1/session.conf", "--nosyslog", "--nopidfile"]
uid = 1000
gid = 1000
delay_ms = 0
restart = "never"
restart_delay_ms = 2000
wait_path = "/run/user/1000/bus"
wait_timeout_ms = 3000
[daemon.env]
DBUS_SESSION_BUS_ADDRESS = "unix:path=/run/user/1000/bus"
XDG_RUNTIME_DIR = "/run/user/1000"
"#,
    ).map_err(|e| format!("Failed to write 05-dbus.toml: {}", e))?;

    // 10-seatd.toml
    fs::write(
        draginit_dir.join("10-seatd.toml"),
        r#"[daemon]
name = "seatd"
path = "/usr/bin/seatd"
uid = 0
gid = 0
delay_ms = 0
restart = "never"
restart_delay_ms = 2000
wait_path = "/run/seatd.sock"
wait_timeout_ms = 3000
"#,
    ).map_err(|e| format!("Failed to write 10-seatd.toml: {}", e))?;

    // 20-mywima.toml
    fs::write(
        draginit_dir.join("20-mywima.toml"),
        r#"[daemon]
name = "mywima"
path = "/usr/bin/mywima"
uid = 1000
gid = 1000
need = ["dbus-daemon", "seatd"]
delay_ms = 0
restart = "on_failure"
restart_delay_ms = 2000
wait_path = "/run/user/1000/wayland-1"
wait_timeout_ms = 8000
[daemon.env]
LIBGL_DRIVERS_PATH = "/usr/lib/dri"
GBM_BACKEND = "dri"
GBM_BACKENDS_PATH = "/usr/lib/gbm"
LD_LIBRARY_PATH = "/lib:/usr/lib"
LIBGL_DEBUG = "verbose"
MESA_DEBUG = "1"
XDG_RUNTIME_DIR = "/run/user/1000"
WAYLAND_DISPLAY = "wayland-1"
DBUS_SESSION_BUS_ADDRESS = "unix:path=/run/user/1000/bus"
"#,
    ).map_err(|e| format!("Failed to write 20-mywima.toml: {}", e))?;

    // 25-foot.toml
    fs::write(
        draginit_dir.join("25-foot.toml"),
        r#"[daemon]
name = "foot"
path = "/usr/bin/foot"
uid = 1000
gid = 1000
need = ["mywima"]
delay_ms = 0
restart = "never"

[daemon.env]
# NAME not path: libwayland joins XDG_RUNTIME_DIR/$WAYLAND_DISPLAY itself.
WAYLAND_DISPLAY = "wayland-1"
XDG_RUNTIME_DIR = "/run/user/1000"
# foot renders via EGL/GLES: same Mesa/GBM discovery the mywima unit declares.
LIBGL_DRIVERS_PATH = "/usr/lib/dri"
GBM_BACKEND = "dri"
GBM_BACKENDS_PATH = "/usr/lib/gbm"
LD_LIBRARY_PATH = "/lib:/usr/lib"
XDG_SESSION_TYPE = "wayland"
"#,
    ).map_err(|e| format!("Failed to write 25-foot.toml: {}", e))?;

    // 32-netsurf.toml
    fs::write(
        draginit_dir.join("32-netsurf.toml"),
        r#"[daemon]
name = "netsurf"
path = "/usr/bin/netsurf"
uid = 1000
gid = 1000
need = ["mywima"]
delay_ms = 1500
restart = "never"
args = ["/test.html"]

[daemon.env]
WAYLAND_DISPLAY = "wayland-1"
XDG_RUNTIME_DIR = "/run/user/1000"
XDG_CURRENT_DESKTOP = "DragOS"
GDK_BACKEND = "wayland"
LD_LIBRARY_PATH = "/lib:/usr/lib"
HOME = "/run/user/1000"
XDG_CONFIG_HOME = "/run/user/1000/.config"
XDG_CACHE_HOME = "/run/user/1000/.cache"
XDG_DATA_DIRS = "/usr/share"
NETSURFRES = "/usr/share/netsurf"
GDK_PIXBUF_MODULE_FILE = "/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"
LANG = "C.UTF-8"
LC_ALL = "C.UTF-8"
"#,
    ).map_err(|e| format!("Failed to write 32-netsurf.toml: {}", e))?;

    Ok(())
}

/// Stage /bin/init.sh startup script.
fn stage_init_sh(staging: &Path) -> Result<(), String> {
    let bin_dir = staging.join("bin");
    fs::create_dir_all(&bin_dir).map_err(|e| format!("Failed to create /bin: {}", e))?;

    let init_sh = r#"#!/bin/sh
export PATH=/usr/local/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
export HOME=/root
export XDG_RUNTIME_DIR=/run
export XDG_CURRENT_DESKTOP=DragOS
export XDG_CONFIG_HOME=/root/.config
export XCURSOR_THEME=Adwaita
export XCURSOR_SIZE=24
export XCURSOR_PATH=/usr/share/icons
export GTK_THEME=adw-gtk3
export ICON_THEME=Adwaita
export CURSOR_THEME=Adwaita
# VirGL: QEMU --gl creates esp/efi/boot/virgl flag; mount esp and auto-select
mkdir -p /efi 2>/dev/null
mount -t vfat /dev/vda1 /efi 2>/dev/null || mount -t vfat /dev/sda1 /efi 2>/dev/null || true

# proc: libgbm/libdrm use /proc/self/fd/N symlink resolution; without it gbm_create_device fails
mkdir -p /proc/self/fd /proc/self /proc 2>/dev/null || true
mount -t proc proc /proc 2>/dev/null || true
unset GALLIUM_DRIVER
echo "[init] using auto-selected GBM/EGL driver" > /dev/console 2>/dev/null || true
# Speed: Mesa shader cache (saves ~2s on second boot)
export MESA_SHADER_CACHE_DIR=/tmp
export MESA_SHADER_CACHE_MAX_SIZE=32M
mkdir -p /tmp 2>/dev/null
mkdir -p /tmp/mesa_shader_cache 2>/dev/null
chmod 1777 /tmp/mesa_shader_cache 2>/dev/null || true
mkdir -p /run/sshd /var/empty 2>/dev/null || true
# SSH is provided by dropbear, launched by draginit's bootstrap_env()
# (userspace/draginit/src/main.rs:271). OpenSSH sshd is intentionally NOT
# started here: it would conflict with dropbear on port 22, and OpenSSH
# 10.x's sshd-session helper aborts in glibc's abort() hlt trap on this
# kernel (see main.rs:266-269).
# Test harness (`cargo run -p tools -- test`) sets a flag and expects an
# interactive shell. It writes the flag in TWO places (test_runner.rs):
#   - esp/efi/boot/test_mode, i.e. /efi/efi/boot/test_mode once /efi is mounted
#   - /test_mode in the root filesystem, via `debugfs write`
#
# The /efi forms need `mount -t vfat`, but mount(2) is not dispatched by the
# kernel at all (no 165 arm in syscalls/mod.rs), so the vfat mount fails with
# ENOSYS and /efi is never populated. /test_mode lives in the root fs, which IS
# mounted, so it is the only flag the guest can actually see.
if [ "$DRAGOS_TEST_MODE" = "1" ] || [ -f /test_mode ] || [ -f /efi/efi/boot/test_mode ] || [ -f /efi/EFI/BOOT/test_mode ]; then
  echo "[SHELL_READY]" > /dev/ttyS0
  if [ -x /usr/bin/ptyrun ]; then
    exec /usr/bin/ptyrun /bin/sh > /dev/ttyS0 2>&1
  fi
  exec /bin/sh > /dev/ttyS0 2>&1
fi
echo "[init] starting seatd + clients"
/usr/bin/seatd &
WAYLAND_DISPLAY=wayland-1 /usr/bin/foot &
[ -x /usr/bin/socktest ] && /usr/bin/socktest
if [ -x /usr/bin/ptyrun ]; then
    /usr/bin/ptyrun /bin/sh &
fi
# Give the backgrounded seatd a moment to bind before mywima's libseat open
# (which fails with ENOENT otherwise, and mywima exits 1 with no graphics).
# NOTE: do NOT poll for /run/seatd.sock here: pathname unix binds are served
# from an in-memory table without linking a visible dirent, so no filesystem
# test (-S, -e, ls, stat) can ever observe the socket. One bounded sleep is
# the whole synchronization (bind completes in <1s once seatd runs).
echo "[init] waiting for seatd"
sleep 2
echo "[init] exec draginit"
exec /usr/bin/draginit
"#;
    fs::write(bin_dir.join("init.sh"), init_sh)
        .map_err(|e| format!("Failed to write init.sh: {}", e))?;
    fs::set_permissions(bin_dir.join("init.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| format!("Failed to chmod init.sh: {}", e))?;
    Ok(())
}

/// Stage /etc fonts.conf, GTK settings, SSH config, etc.
fn stage_etc(staging: &Path) -> Result<(), String> {
    let etc = staging.join("etc");
    fs::create_dir_all(&etc).map_err(|e| format!("Failed to create /etc: {}", e))?;

    // GTK settings
    let gtk_dir = etc.join("gtk-3.0");
    fs::create_dir_all(&gtk_dir).map_err(|e| format!("Failed to create /etc/gtk-3.0: {}", e))?;
    fs::write(
        gtk_dir.join("settings.ini"),
        "[Settings]\ngtk-theme-name = adw-gtk3\ngtk-icon-theme-name = Adwaita\ngtk-font-name = Sans 10\ngtk-cursor-theme-name = Adwaita\ngtk-cursor-theme-size = 24\ngtk-xft-antialias = 1\ngtk-xft-hinting = 1\ngtk-xft-hintstyle = hintmedium\ngtk-xft-rgba = rgb\n",
    ).map_err(|e| format!("Failed to write GTK settings: {}", e))?;

    // SSH config
    let ssh_dir = etc.join("ssh");
    fs::create_dir_all(&ssh_dir).map_err(|e| format!("Failed to create /etc/ssh: {}", e))?;
    fs::write(
        ssh_dir.join("sshd_config"),
        "Port 22\nListenAddress 0.0.0.0\nHostKey /etc/ssh/ssh_host_ed25519_key\nHostKey /etc/ssh/ssh_host_rsa_key\nHostKey /etc/ssh/ssh_host_ecdsa_key\nPermitRootLogin yes\nPasswordAuthentication yes\nPermitEmptyPasswords yes\nUsePAM no\nUsePrivilegeSeparation no\nStrictModes no\nPidFile /run/sshd.pid\nSubsystem sftp internal-sftp\nLogLevel DEBUG3\n",
    ).map_err(|e| format!("Failed to write sshd_config: {}", e))?;

    fs::write(
        ssh_dir.join("ssh_config"),
        "Host *\n    StrictHostKeyChecking no\n    UserKnownHostsFile /dev/null\n",
    ).map_err(|e| format!("Failed to write ssh_config: {}", e))?;

    Ok(())
}
