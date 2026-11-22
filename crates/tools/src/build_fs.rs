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
    stage_netsurf(&staging, root)?;
    stage_draginit_tomls(&staging, root)?;
    stage_init_sh(&staging)?;
    stage_etc(&staging)?;

    // Package initrd.tar (the bootloader loads esp/efi/boot/initrd.tar)
    package_initrd(root, &staging)?;

    println!("==> [tools] Filesystem staging complete at {}", staging.display());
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
    let excluded_prefixes = [
        "etc/ssh/ssh_host_",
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

/// Stage fonts (.ttf files) and fontconfig .uuid markers.
fn stage_fonts(staging: &Path) -> Result<(), String> {
    let fonts_dir = staging.join("usr/share/fonts");
    fs::create_dir_all(&fonts_dir).map_err(|e| format!("Failed to create fonts dir: {}", e))?;

    let font_files = [
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/TTF/JetBrainsMonoNLNerdFontPropo-Regular.ttf",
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
uid = 0
gid = 0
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
WAYLAND_DISPLAY = "/run/user/1000/wayland-1"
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
WAYLAND_DISPLAY = "/run/user/1000/wayland-1"
XDG_RUNTIME_DIR = "/run/user/1000"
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
WAYLAND_DISPLAY = "/run/user/1000/wayland-1"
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
/usr/sbin/sshd 2>/dev/null || /sbin/sshd 2>/dev/null || true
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
        "Port 22\nListenAddress 0.0.0.0\nHostKey /etc/ssh/ssh_host_ed25519_key\nHostKey /etc/ssh/ssh_host_rsa_key\nHostKey /etc/ssh/ssh_host_ecdsa_key\nPermitRootLogin yes\nPasswordAuthentication yes\nPermitEmptyPasswords yes\nUsePAM no\nStrictModes no\nPidFile /run/sshd.pid\nSubsystem sftp internal-sftp\nLogLevel INFO\n",
    ).map_err(|e| format!("Failed to write sshd_config: {}", e))?;

    fs::write(
        ssh_dir.join("ssh_config"),
        "Host *\n    StrictHostKeyChecking no\n    UserKnownHostsFile /dev/null\n",
    ).map_err(|e| format!("Failed to write ssh_config: {}", e))?;

    Ok(())
}
