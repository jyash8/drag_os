#!/bin/bash
# Build minimal filesystem image for DragOS QEMU
# This script sets up a clean, structured FHS initrd with core execution environment
set -e

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "Building minimal filesystem image..."

STAGING="/tmp/dragos-fs"
rm -rf "$STAGING"
mkdir -p "$STAGING"

# Standard FHS directory structure
mkdir -p "$STAGING"/bin
mkdir -p "$STAGING"/sbin
mkdir -p "$STAGING"/etc
mkdir -p "$STAGING"/lib/firmware/amdgpu
mkdir -p "$STAGING"/lib/firmware/i915
mkdir -p "$STAGING"/usr/bin
mkdir -p "$STAGING"/usr/lib
mkdir -p "$STAGING"/dev
mkdir -p "$STAGING"/dev/dri
mkdir -p "$STAGING"/dev/input
mkdir -p "$STAGING"/dev/snd
mkdir -p "$STAGING"/dev/shm
mkdir -p "$STAGING"/dev/pts
mkdir -p "$STAGING"/proc
mkdir -p "$STAGING"/sys
mkdir -p "$STAGING"/tmp
chmod 1777 "$STAGING"/tmp
mkdir -p "$STAGING"/var
mkdir -p "$STAGING"/root
mkdir -p "$STAGING"/home/user
chown -R 1000:1000 "$STAGING"/home/user 2>/dev/null || true

# Standard configuration files in /etc
printf "/lib:/usr/lib" > "$STAGING"/etc/ld-musl-x86_64.path
cat << 'EOF' > "$STAGING"/etc/passwd
root:x:0:0:root:/root:/bin/sh
user:x:1000:1000:user:/home/user:/bin/sh
sshd:x:74:74:Privilege-separated SSH:/var/empty:/bin/sh
nobody:x:65534:65534:nobody:/nonexistent:/bin/false
EOF

# /etc/shadow: root password hash so password auth works (dropbear uses
# crypt()/getpwnam just like OpenSSH). Without a shadow file, password auth
# fails because /etc/passwd uses "x" as a shadow placeholder.
# Root account password is "dragos"; the user account is locked (*).
cat << 'EOF' > "$STAGING"/etc/shadow
root:$6$BY0bhFx6PgxcyWG3$6cikara4DPvlj84NGoyaRsrfyD4TdxF/PWWsmFG81dpjWBLOSDWRfjG51h32693gGHMwLeCppGSYWxk3tD3Rl0:19645:0:99999:7:::
user:$6$FdzuxzlENplIITZz$cTxZ47hqaOoPb0jUc5dlxLcy2Qx705SHF0h9lbGhoCWXyL3t/fdh/ZhSzCrJxeDsIQpa7GKtjs.XMMA5qSNZY0:19645:0:99999:7:::
EOF
chmod 640 "$STAGING/etc/shadow" 2>/dev/null || true

cat << 'EOF' > "$STAGING"/etc/group
root:x:0:
user:x:1000:
sshd:x:74:
nobody:x:65534:
nogroup:x:65534:
EOF

cat << 'EOF' > "$STAGING"/etc/hosts
127.0.0.1   localhost dragos
::1         localhost ip6-localhost ip6-loopback
EOF

cat << 'EOF' > "$STAGING"/etc/resolv.conf
nameserver 10.0.2.3
nameserver 1.1.1.1
nameserver 8.8.8.8
EOF

cat << 'EOF' > "$STAGING"/etc/nsswitch.conf
passwd: files
group: files
hosts: files dns
networks: files
services: files
protocols: files
EOF

cat << 'EOF' > "$STAGING"/etc/drirc
<driconf>
    <device>
        <application name="Default">
        </application>
    </device>
</driconf>
EOF
cp -p "$STAGING"/etc/drirc "$STAGING"/root/.drirc

# Musl dynamic linker and standard libraries
mkdir -p "$STAGING"/lib64

# Glibc dynamic linker and libraries (for glibc binaries like mywima)
for lib in ld-linux-x86-64.so.2 libc.so.6 libm.so.6 libgcc_s.so.1 libgbm.so.1 libseat.so.1 libudev.so.1 \
           libinput.so.10 libpixman-1.so.0 libxkbcommon.so.0 libdrm.so.2 libevdev.so.2 libexpat.so.1 \
           libffi.so.8 libglib-2.0.so.0 libgobject-2.0.so.0 libgudev-1.0.so.0 liblua5.4.so.5.4 \
           libmtdev.so.1 libpcre2-8.so.0 libsystemd.so.0 libwacom.so.9 libcap.so.2 libz.so.1 libzstd.so.1 \
           libnss_dns.so.2 libnss_files.so.2 libnss_compat.so.2 \
           libcairo.so.2 libdisplay-info.so.3 libfontconfig.so.1 libfreetype.so.6 \
           libfribidi.so.0 libgio-2.0.so.0 libgmodule-2.0.so.0 libgraphite2.so.3 \
           libharfbuzz.so.0 liblua.so.5.5 libpango-1.0.so.0 libpangocairo-1.0.so.0 \
           libpangoft2-1.0.so.0 libpipewire-0.3.so.0 libpng16.so.16 libthai.so.0 \
           libblkid.so.1 libbrotlicommon.so.1 libbrotlidec.so.1 libbz2.so.1.0 \
           libdatrie.so.1 libmount.so.1 libXext.so.6 libXrender.so.1 libxcb-render.so.0 \
           libjpeg.so.8 \
           libgallium-*.so libLLVM.so.23.1 libSPIRV-Tools.so libsensors.so.5 \
           libxcb.so.1 libxcb-randr.so.0 libxcb-sync.so.1 libxcb-present.so.0 libxshmfence.so.1 \
           libxcb-xfixes.so.0 libxcb-dri3.so.0 libelf.so.1 libdrm_amdgpu.so.1 libdrm_intel.so.1 \
           libX11-xcb.so.1 libstdc++.so.6 libedit.so.0 libxml2.so.16 libXau.so.6 libXdmcp.so.6 \
           libpciaccess.so.0 libncursesw.so.6 libicuuc.so.78 libicudata.so.78 \
           libEGL.so.1 libEGL_mesa.so.0 libGLESv2.so.2 libGLdispatch.so.0 libGL.so.1 libGLX.so.0 libGLX_mesa.so.0 \
            libX11.so.6 libxcb-shm.so.0 libwayland-client.so.0 libwayland-server.so.0; do
    src=$(find /usr/lib /lib64 /lib /usr/lib/gcc -name "$lib" 2>/dev/null | head -n 1)
    if [ -n "$src" ] && [ -f "$src" ]; then
        cp -L "$src" "$STAGING"/lib/
        [ "$lib" = "ld-linux-x86-64.so.2" ] && cp -L "$src" "$STAGING"/lib64/
    fi
done
ldconfig -r "$STAGING" 2>/dev/null || echo "[build-fs] WARNING: ldconfig failed, glibc binaries need LD_LIBRARY_PATH"

# niri compositor: host-built binary (vendored deps build, see STATUS.md).
# Absent host = skip with a warning, matching the firefox staging degrade.
if [ -f "$HOME/Downloads/niri-bin" ]; then
    cp -L "$HOME/Downloads/niri-bin" "$STAGING"/usr/bin/niri
    chmod +x "$STAGING"/usr/bin/niri
    echo "[build-fs] niri staged ($(stat -c%s "$STAGING/usr/bin/niri") bytes)"
else
    echo "[build-fs] WARN: ~/Downloads/niri-bin not found, skipping niri"
fi

# Stage binary and all of its runtime shared libraries via ldd
stage_bin_with_libs() {
    local bin="$1"
    [ -f "$bin" ] || return 0
    local bname=$(basename "$bin")
    cp -L "$bin" "$STAGING/usr/bin/$bname"
    cp -L "$bin" "$STAGING/bin/$bname"
    chmod +x "$STAGING/usr/bin/$bname" "$STAGING/bin/$bname"
    for lib in $(ldd "$bin" 2>/dev/null | grep -o '/[^ ]*' || true); do
        if [ -f "$lib" ]; then
            local lname=$(basename "$lib")
            cp -L "$lib" "$STAGING/usr/lib/$lname" 2>/dev/null || true
            cp -L "$lib" "$STAGING/lib/$lname" 2>/dev/null || true
            if echo "$lib" | grep -q "ld-linux"; then
                cp -L "$lib" "$STAGING/lib64/$lname" 2>/dev/null || true
            fi
        fi
    done
}

# curl/wget/ssh/sshd staging with full runtime library dependencies
for bin in curl wget ssh sshd ssh-keygen mpv openssl; do
    if [ -f "/usr/bin/$bin" ]; then
        stage_bin_with_libs "/usr/bin/$bin"
    elif [ -f "/usr/sbin/$bin" ]; then
        stage_bin_with_libs "/usr/sbin/$bin"
    fi
done

# MicroPython: AUR package binary (micropython 1.29.0-1) fetched to
# artifacts/micropython_pkg/ -- host /usr/bin/micropython only exists
# if the package was pacman -Ued. ldd closure is libc/libm/libffi
# (mbedtls is bundled static, readline is internal).
for mpbin in "$ROOT/artifacts/micropython_pkg/micropython" "/tmp/opencode/micropython_pkg/root/usr/bin/micropython" "/usr/bin/micropython"; do
    if [ -f "$mpbin" ]; then
        stage_bin_with_libs "$mpbin"
        break
    fi
done
# MicroPython HTTPS probe script (micropython_probe TestCase).
if [ -f "$ROOT/initrd/mp_https_probe.py" ]; then
    cp -p "$ROOT/initrd/mp_https_probe.py" "$STAGING/usr/bin/mp_https_probe.py"
    chmod +x "$STAGING/usr/bin/mp_https_probe.py"
fi
if [ -f "$ROOT/initrd/mp_nb_probe.py" ]; then
    cp -p "$ROOT/initrd/mp_nb_probe.py" "$STAGING/usr/bin/mp_nb_probe.py"
    chmod +x "$STAGING/usr/bin/mp_nb_probe.py"
fi

# Chromium 159 (Arch package binary in artifacts/chromium_pkg/) --
# try-once discriminator for the FF socket-transport stall. Trimmed:
# en-US locale only, no chrome-sandbox (guest runs --no-sandbox).
# Libs only (no stage_bin_with_libs: it would duplicate the 328MB
# binary into /usr/bin and /bin).
CHROME_SRC="$ROOT/artifacts/chromium_pkg/usr/lib/chromium"
if [ -f "$CHROME_SRC/chromium" ]; then
    mkdir -p "$STAGING/usr/lib/chromium/locales"
    for f in chromium resources.pak icudtl.dat chrome_100_percent.pak chrome_200_percent.pak v8_context_snapshot.bin libEGL.so libGLESv2.so libvulkan.so.1 libvk_swiftshader.so vk_swiftshader_icd.json chrome_crashpad_handler; do
        if [ -f "$CHROME_SRC/$f" ]; then
            cp -p "$CHROME_SRC/$f" "$STAGING/usr/lib/chromium/$f"
        fi
    done
    if [ -f "$CHROME_SRC/locales/en-US.pak" ]; then
        cp -p "$CHROME_SRC/locales/en-US.pak" "$STAGING/usr/lib/chromium/locales/en-US.pak"
    fi
    chmod +x "$STAGING/usr/lib/chromium/chromium" "$STAGING/usr/lib/chromium/chrome_crashpad_handler" 2>/dev/null || true
    for lib in $(ldd "$CHROME_SRC/chromium" 2>/dev/null | grep -o '/[^ ]*'); do
        if [ -f "$lib" ]; then
            cp -L "$lib" "$STAGING/usr/lib/$(basename "$lib")" 2>/dev/null || true
            cp -L "$lib" "$STAGING/lib/$(basename "$lib")" 2>/dev/null || true
        fi
    done
    # NSS loads softokn/freebl/nssckbi with dlopen, so ldd misses them. Stage
    # them for Chromium's NSS init (crypto/nss_util.cc) and root cert trust.
    for lib in /usr/lib/libsoftokn3.so /usr/lib/libfreebl3.so /usr/lib/libfreeblpriv3.so /usr/lib/libnssckbi.so; do
        if [ -f "$lib" ]; then
            cp -L "$lib" "$STAGING/usr/lib/$(basename "$lib")" 2>/dev/null || true
            cp -L "$lib" "$STAGING/lib/$(basename "$lib")" 2>/dev/null || true
        fi
    done
    if [ -f /usr/lib/pkcs11/p11-kit-trust.so ]; then
        mkdir -p "$STAGING/usr/lib/pkcs11"
        cp -L /usr/lib/pkcs11/p11-kit-trust.so "$STAGING/usr/lib/pkcs11/p11-kit-trust.so" 2>/dev/null || true
    fi
    echo "[build-fs] chromium staged (trimmed, artifacts/chromium_pkg)"
else
    echo "[build-fs] WARNING: artifacts/chromium_pkg missing -- chromium_probe will fail at exec" >&2
fi

# D-Bus daemon and tools, needed for the session bus that xdg-desktop-portal
# runs on. Staged with stage_bin_with_libs so libdbus-1, libexpat, libaudit,
# libcap-ng, libsystemd and the dynamic linker come along.
for bin in dbus-daemon dbus-send; do
    if [ -f "/usr/bin/$bin" ]; then
        stage_bin_with_libs "/usr/bin/$bin"
    elif [ -f "/usr/sbin/$bin" ]; then
        stage_bin_with_libs "/usr/sbin/$bin"
    fi
done

# bubblewrap: the real host binary (+ libcap closure) for the bwrap_accept
# acceptance probe. Fail loudly: acceptance is meaningless without it, and
# a stale copy in disk.img must never mask a missing staging step.
if [ -f /usr/bin/bwrap ]; then
    stage_bin_with_libs /usr/bin/bwrap
else
    echo "[build-fs] ERROR: host /usr/bin/bwrap not found (needed for bwrap_accept)" >&2
    exit 1
fi

# NetSurf browser binary, staged from /tmp build artifacts.
# Uses /tmp/netsurf_patched which fixes fetch_file_register to call
# lwc_intern_string("file", ...) for corestring_lwc_file, instead of
# the original's __assert_fail that aborted on "file://" URLs.
if [ -f "/tmp/netsurf_patched" ]; then
    cp -L "/tmp/netsurf_patched" "/tmp/netsurf"
    stage_bin_with_libs "/tmp/netsurf"
fi
if [ -f "/tmp/netsurf_launch" ]; then
    cat > "$STAGING"/usr/bin/netsurf-wrap <<'NETSURF_WRAP_EOF'
#!/bin/sh
# NetSurf wrapper: exec the patched binary which fixes corestring_lwc_file
# initialization so file:/// URLs load correctly.
exec /usr/bin/netsurf "$@"
NETSURF_WRAP_EOF
    chmod +x "$STAGING"/usr/bin/netsurf-wrap
fi

# Stage a simple test HTML page for NetSurf to load.
mkdir -p "$STAGING"/root
cat > "$STAGING"/root/test.html <<'TESTHTML_EOF'
<!DOCTYPE html>
<html>
<head><title>DragOS NetSurf Test</title></head>
<body style="background: white; color: black; padding: 20px; font-family: sans-serif;">
<h1>DragOS Web View</h1>
<p>NetSurf is running on DragOS with Wayland.</p>
<p>If you can read this text, rendering is working.</p>
</body>
</html>
TESTHTML_EOF

# Stage fonts for text rendering.
# Base Latin + mono, then CJK + Arabic coverage so example.com / general web
# text stops rendering as tofu boxes (docs/next-steps.md §2). The CJK font is
# the FULL regular-weight Noto Sans CJK collection (~19 MB; JP/KR/SC/TC/HK
# faces). A subset was considered and rejected: any curated CJK subset risks
# missing glyphs (tofu is the bug being fixed), and subsetting needs a host
# fontTools/pyftsubset dependency that would break build determinism and
# complicate the Rust port (crates/tools/src/build_fs.rs). Size impact:
# +19 MB CJK + 0.23 MB Arabic ~= 0.6% of the 3.2 GB disk image. Missing-font
# hosts degrade gracefully via the [ -f ] guard, matching the existing pattern.
mkdir -p "$STAGING"/usr/share/fonts
for f in \
    /usr/share/fonts/noto/NotoSans-Regular.ttf \
    /usr/share/fonts/noto/NotoSans-Bold.ttf \
    /usr/share/fonts/TTF/JetBrainsMonoNLNerdFontPropo-Regular.ttf \
    /usr/share/fonts/noto/NotoSansArabic-Regular.ttf \
    /usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc; do
    [ -f "$f" ] && cp -L "$f" "$STAGING"/usr/share/fonts/
done

# Shared MIME database: GTK's icon loading consults it ("pixbuf loaders or the
# mime database could not be found" -> gtkiconhelper assertion -> firefox
# aborts). Only the generated cache and the glob/icon tables are needed.
if [ -f /usr/share/mime/mime.cache ]; then
    mkdir -p "$STAGING"/usr/share/mime
    cp -p /usr/share/mime/mime.cache "$STAGING"/usr/share/mime/ 2>/dev/null || true
    cp -p /usr/share/mime/globs2 "$STAGING"/usr/share/mime/ 2>/dev/null || true
    cp -p /usr/share/mime/icons "$STAGING"/usr/share/mime/ 2>/dev/null || true
    cp -p /usr/share/mime/generic-icons "$STAGING"/usr/share/mime/ 2>/dev/null || true
    cp -p /usr/share/mime/types "$STAGING"/usr/share/mime/ 2>/dev/null || true
fi
# The /etc/fonts/conf.d symlinks point into /usr/share/fontconfig/conf.default,
# which the host layout provides separately from /etc/fonts: stage it too, or
# every conf.d entry dangles and fontconfig logs "partial character" errors.
mkdir -p "$STAGING"/usr/share/fontconfig/conf.default
cp -L /usr/share/fontconfig/conf.default/*.conf "$STAGING"/usr/share/fontconfig/conf.default/ 2>/dev/null || true
# Create fontconfig .uuid files so fontconfig trusts font directories.
echo "dragos-fonts-uuid-00000000-0000-0000-0000-000000000001" > "$STAGING"/usr/share/fonts/.uuid
for d in "$STAGING"/usr/share/fonts/*/; do
    [ -d "$d" ] && echo "dragos-fonts-uuid-00000000-0000-0000-0000-000000000001" > "$d/.uuid" 2>/dev/null || true
done

# Do NOT pre-generate fontconfig caches — hash mismatches between sysroot
# and guest paths cause fontconfig to ignore them. Fontconfig will generate
# caches at first run in the writable cache dir below.

# Stage NetSurf SearchEngines file (needed at startup, crashes if missing).
mkdir -p "$STAGING"/usr/share/netsurf
cat > "$STAGING"/usr/share/netsurf/SearchEngines <<'SEARCH_ENGINES_EOF'
# NetSurf search engine configuration
# Format: name	shortcut	url
Google		google		https://www.google.com/search?q=%s
Bing		bing		https://www.bing.com/search?q=%s
DuckDuckGo	ddg		https://duckduckgo.com/?q=%s
SEARCH_ENGINES_EOF

# D-Bus session bus configuration file — dbus-daemon refuses to start without it.
mkdir -p "$STAGING/usr/share/dbus-1"
cp -p /usr/share/dbus-1/session.conf "$STAGING/usr/share/dbus-1/session.conf" 2>/dev/null || true

# Standard GNU coreutils (the basic file, shell and text manipulation utilities
# expected on any Linux system). These are dynamically linked against glibc/musl
# and are staged with their runtime library dependencies.
for bin in \
    cat chmod chown cp -p cut date dd df dir dirname du echo env false \
    find fold head hostid id install join link ln logname ls mkdir \
    mkfifo mknod mv nice nl nohost nohup od paste pathchk pinky pr \
    printenv printf pwd readlink rm rmdir seq sleep sort split stat \
    stty sum sync tac tail tee test touch tr true uname unlink uptime \
    users wc who whoami yes; do
    if [ -f "/usr/bin/$bin" ]; then
        stage_bin_with_libs "/usr/bin/$bin"
    fi
done

# zellij: a terminal multiplexer, used here as the end-to-end check on the
# terminal layer. It is the strictest client available -- it immediately puts
# the tty into raw mode, queries TIOCGWINSZ to size itself, and draws with
# absolute cursor positioning and SGR colour. It therefore fails if any of
# those are wrong, where a shell would hide the same defect.
#
# Staged with the same ldd closure as the other glibc binaries above, so it
# runs against the guest's glibc rather than the host's.
if [ -f "/usr/bin/zellij" ]; then
    stage_bin_with_libs "/usr/bin/zellij"
fi

if [ -f "$STAGING/usr/bin/sshd" ] || [ -f "$STAGING/bin/sshd" ]; then
    mkdir -p "$STAGING/usr/sbin" "$STAGING/sbin"
    SSHD_SRC="$STAGING/usr/bin/sshd"
    [ -f "$SSHD_SRC" ] || SSHD_SRC="$STAGING/bin/sshd"
    cp -L "$SSHD_SRC" "$STAGING/usr/sbin/sshd"
    cp -L "$SSHD_SRC" "$STAGING/sbin/sshd"
    chmod +x "$STAGING/usr/sbin/sshd" "$STAGING/sbin/sshd"
fi

for helper in sshd-session sshd-auth; do
    if [ -f "/usr/lib/ssh/$helper" ]; then
        mkdir -p "$STAGING/usr/lib/ssh"
        cp -L "/usr/lib/ssh/$helper" "$STAGING/usr/lib/ssh/$helper"
        chmod +x "$STAGING/usr/lib/ssh/$helper"
        stage_bin_with_libs "/usr/lib/ssh/$helper"
    fi
done

# Handle versioned libcrypto/libssl wildcards and ca-certs
for pat in libcrypto.so.* libssl.so.* libldap*.so* liblber*.so* libsasl2.so*; do
    src=$(find /usr/lib /lib64 /lib -name "$pat" 2>/dev/null | head -n 1)
    [ -n "$src" ] && [ -f "$src" ] && cp -L "$src" "$STAGING"/lib/ 2>/dev/null || true
    [ -n "$src" ] && [ -f "$src" ] && cp -L "$src" "$STAGING"/usr/lib/ 2>/dev/null || true
done
for pat in libSDL3.so* libSDL2*.so*; do
    for src in $(find /usr/lib /lib64 /lib -name "$pat" 2>/dev/null || true); do
        [ -f "$src" ] || continue
        bname=$(basename "$src")
        cp -L "$src" "$STAGING/lib/$bname" 2>/dev/null || true
        cp -L "$src" "$STAGING/usr/lib/$bname" 2>/dev/null || true
    done
done
if [ -f "$ROOT/initrd/libvulkan_virtio.so" ]; then
    cp -p "$ROOT/initrd/libvulkan_virtio.so" "$STAGING/usr/lib/" 2>/dev/null || true
    cp -p "$ROOT/initrd/libvulkan_virtio.so" "$STAGING/lib/" 2>/dev/null || true
fi
if [ -f "$ROOT/initrd/virtio_icd.json" ]; then
    mkdir -p "$STAGING/usr/share/vulkan/icd.d"
    cp -p "$ROOT/initrd/virtio_icd.json" "$STAGING/usr/share/vulkan/icd.d/" 2>/dev/null || true
fi
if [ -f "$STAGING/usr/lib/libvulkan_virtio.so" ]; then
    for lib in $(ldd "$STAGING/usr/lib/libvulkan_virtio.so" 2>/dev/null | grep -o '/[^ ]*' || true); do
        [ -f "$lib" ] || continue
        lname=$(basename "$lib")
        [ -f "$STAGING/usr/lib/$lname" ] && [ -f "$STAGING/lib/$lname" ] && continue
        cp -L "$lib" "$STAGING/usr/lib/$lname" 2>/dev/null || true
        cp -L "$lib" "$STAGING/lib/$lname" 2>/dev/null || true
    done
fi
mkdir -p "$STAGING/etc/ssl/certs" && cp -p /etc/ssl/certs/ca-certificates.crt "$STAGING/etc/ssl/certs/" 2>/dev/null || true
mkdir -p "$STAGING/usr/lib/locale" && cp -r /usr/lib/locale/C.utf8 "$STAGING/usr/lib/locale/" 2>/dev/null || true
cp -p /usr/lib/locale/locale-archive "$STAGING/usr/lib/locale/" 2>/dev/null || true

# Locale data for fontconfig/Pango/GTK.
mkdir -p "$STAGING/usr/share/locale"
cp -r /usr/share/locale/locale.alias "$STAGING/usr/share/locale/" 2>/dev/null || true
mkdir -p "$STAGING/usr/share/X11/locale"
cp -r /usr/share/X11/locale/* "$STAGING/usr/share/X11/locale/" 2>/dev/null || true

# GTK+3 theme, icons, cursors, and settings (from host).
mkdir -p "$STAGING/usr/share/themes/adw-gtk3"
cp -r /usr/share/themes/adw-gtk3/* "$STAGING/usr/share/themes/adw-gtk3/" 2>/dev/null || true
mkdir -p "$STAGING/usr/share/icons/Adwaita"
cp -r /usr/share/icons/Adwaita/* "$STAGING/usr/share/icons/Adwaita/" 2>/dev/null || true
mkdir -p "$STAGING/usr/share/icons/hicolor"
cp -r /usr/share/icons/hicolor/* "$STAGING/usr/share/icons/hicolor/" 2>/dev/null || true
mkdir -p "$STAGING/etc/gtk-3.0"
cat > "$STAGING/etc/gtk-3.0/settings.ini" <<'GTK_SETTINGS_EOF'
[Settings]
gtk-theme-name = adw-gtk3
gtk-icon-theme-name = Adwaita
gtk-font-name = Sans 10
gtk-cursor-theme-name = Adwaita
gtk-cursor-theme-size = 24
gtk-toolbar-style = GTK_TOOLBAR_BOTH
gtk-toolbar-icon-size = GTK_ICON_SIZE_LARGE_TOOLBAR
gtk-button-images = 1
gtk-menu-images = 1
gtk-enable-event-sounds = 0
gtk-enable-input-feedback-sounds = 0
gtk-xft-antialias = 1
gtk-xft-hinting = 1
gtk-xft-hintstyle = hintmedium
gtk-xft-rgba = rgb
GTK_SETTINGS_EOF

# SSH Configuration, host keys, and privilege separation
mkdir -p "$STAGING/etc/ssh" "$STAGING/var/empty" "$STAGING/run/sshd" "$STAGING/usr/share/empty.sshd"
chmod 755 "$STAGING/var/empty" "$STAGING/run/sshd" "$STAGING/usr/share/empty.sshd" 2>/dev/null || true
# Host keys are CACHED, not regenerated per build: STAGING is wiped every
# run, so unconditional generation made every image different. Reuse the
# cached keys when present; otherwise generate once and cache them.
SSH_KEY_CACHE="$ROOT/artifacts/build-cache/ssh-keys"
mkdir -p "$SSH_KEY_CACHE"
for kt in ed25519 rsa ecdsa; do
    tgt="$STAGING/etc/ssh/ssh_host_${kt}_key"
    if [ -f "$SSH_KEY_CACHE/ssh_host_${kt}_key" ]; then
        cp -p "$SSH_KEY_CACHE/ssh_host_${kt}_key" "$tgt"
        cp -p "$SSH_KEY_CACHE/ssh_host_${kt}_key.pub" "$tgt.pub" 2>/dev/null || true
    else
        case "$kt" in
            ed25519) ssh-keygen -t ed25519 -f "$tgt" -N "" -q 2>/dev/null || true ;;
            rsa) ssh-keygen -t rsa -b 2048 -f "$tgt" -N "" -q 2>/dev/null || true ;;
            ecdsa) ssh-keygen -t ecdsa -f "$tgt" -N "" -q 2>/dev/null || true ;;
        esac
        cp -p "$tgt" "$SSH_KEY_CACHE/" 2>/dev/null || true
        cp -p "$tgt.pub" "$SSH_KEY_CACHE/" 2>/dev/null || true
    fi
done
chmod 600 "$STAGING"/etc/ssh/ssh_host_*_key 2>/dev/null || true
chmod 644 "$STAGING"/etc/ssh/ssh_host_*_key.pub 2>/dev/null || true

# Developer dev keypair for host SSH client tooling (`cargo run -p tools -- ssh`)
DEV_KEY="$ROOT/.dragos_dev_key"
if [ ! -f "$DEV_KEY" ]; then
    ssh-keygen -t ed25519 -f "$DEV_KEY" -N "" -C "dragos-dev" -q 2>/dev/null || true
fi
mkdir -p "$STAGING/root/.ssh"
chmod 700 "$STAGING/root/.ssh" 2>/dev/null || true
if [ -f "$DEV_KEY.pub" ]; then
    cat "$DEV_KEY.pub" > "$STAGING/root/.ssh/authorized_keys"
    chmod 600 "$STAGING/root/.ssh/authorized_keys" 2>/dev/null || true
fi

cat << 'EOF' > "$STAGING/etc/ssh/sshd_config"
Port 22
ListenAddress 0.0.0.0
HostKey /etc/ssh/ssh_host_ed25519_key
HostKey /etc/ssh/ssh_host_rsa_key
HostKey /etc/ssh/ssh_host_ecdsa_key
PermitRootLogin yes
PasswordAuthentication yes
PermitEmptyPasswords yes
UsePAM no
UsePrivilegeSeparation no
StrictModes no
PidFile /run/sshd.pid
Subsystem sftp internal-sftp
LogLevel DEBUG3
EOF

cat << 'EOF' > "$STAGING/etc/ssh/ssh_config"
Host *
    StrictHostKeyChecking no
    UserKnownHostsFile /dev/null
EOF

# Dropbear SSH server: single-binary SSH server that needs no sshd-session
# helper, PAM, or privilege separation (works on this kernel where OpenSSH's
# sshd-session aborts in glibc's abort() hlt trap). Draginit's bootstrap_env()
# spawns dropbear at /usr/sbin/dropbear, /usr/bin/dropbear, or /sbin/dropbear
# if the binary is present (userspace/draginit/src/main.rs:271).
DROPBEAR_BIN=""
for p in "$ROOT/initrd/dropbear" /usr/sbin/dropbear /usr/bin/dropbear /sbin/dropbear; do
    if [ -f "$p" ]; then DROPBEAR_BIN="$p"; break; fi
done
DROPBEARKEY_BIN=""
for p in "$ROOT/initrd/dropbearkey" /usr/sbin/dropbearkey /usr/bin/dropbearkey; do
    if [ -f "$p" ]; then DROPBEARKEY_BIN="$p"; break; fi
done
if [ -n "$DROPBEAR_BIN" ] && [ -n "$DROPBEARKEY_BIN" ]; then
    mkdir -p "$STAGING/usr/sbin" "$STAGING/etc/dropbear"
    cp "$DROPBEAR_BIN" "$STAGING/usr/sbin/dropbear"
    chmod 755 "$STAGING/usr/sbin/dropbear"
    # Host keys are CACHED, not regenerated per build (STAGING is wiped
    # every run; regenerating made the image nondeterministic). Same
    # pattern as the OpenSSH keys above.
    DB_KEY_CACHE="$ROOT/artifacts/build-cache/dropbear-keys"
    mkdir -p "$DB_KEY_CACHE"
    for spec in "rsa:-t rsa -s 2048" "ecdsa:-t ecdsa -s 521" "ed25519:-t ed25519"; do
        kt=${spec%%:*}
        opts=${spec#*:}
        tgt="$STAGING/etc/dropbear/dropbear_${kt}_host_key"
        if [ -f "$DB_KEY_CACHE/dropbear_${kt}_host_key" ]; then
            cp -p "$DB_KEY_CACHE/dropbear_${kt}_host_key" "$tgt"
            cp -p "$DB_KEY_CACHE/dropbear_${kt}_host_key.pub" "$tgt.pub" 2>/dev/null || true
        else
            "$DROPBEARKEY_BIN" $opts -f "$tgt" 2>/dev/null || true
            cp -p "$tgt" "$DB_KEY_CACHE/" 2>/dev/null || true
            cp -p "$tgt.pub" "$DB_KEY_CACHE/" 2>/dev/null || true
        fi
    done
    chmod 600 "$STAGING"/etc/dropbear/dropbear_*_host_key 2>/dev/null || true
    # authorized_keys (dropbear reads /root/.ssh/authorized_keys by default).
    # Already copied above for sshd, but ensure it exists for dropbear too.
fi

# Ensure sshd user exists in /etc/passwd and /etc/group
if [ -f "$STAGING/etc/passwd" ]; then
    grep -q "sshd:" "$STAGING/etc/passwd" || echo "sshd:x:74:74:Privilege-separated SSH:/var/empty:/bin/sh" >> "$STAGING/etc/passwd"
fi
if [ -f "$STAGING/etc/group" ]; then
    grep -q "sshd:" "$STAGING/etc/group" || echo "sshd:x:74:" >> "$STAGING/etc/group"
fi

# Terminal binaries and deps (foot/weston) + fallback minimal wayland client
for bin in foot weston-terminal footclient; do
  [ -f /usr/bin/$bin ] && cp -L /usr/bin/$bin "$STAGING"/usr/bin/
done
# Also stage kitty if available (optional fallback, not required for autostart)
[ -f /usr/bin/kitty ] && cp -L /usr/bin/kitty "$STAGING"/usr/bin/ 2>/dev/null || true
for lib in libwayland-client.so.0 libwayland-cursor.so.0 libfontconfig.so.1 libfreetype.so.6; do
  src=$(find /usr/lib -name "$lib" 2>/dev/null | head -n1); [ -n "$src" ] && cp -L "$src" "$STAGING"/usr/lib/ && cp -L "$src" "$STAGING"/lib/
done
mkdir -p "$STAGING"/usr/share/foot "$STAGING"/etc/fonts
cp -r /usr/share/foot "$STAGING"/usr/share/ 2>/dev/null || true
cp -r /etc/fonts "$STAGING"/etc/ 2>/dev/null || true
RUST_FOOT=$ROOT/userspace/mywima/target/release/foot
if [ -f "$RUST_FOOT" ]; then
  echo "[build-fs] Staging Rust foot client (with libs)..."
  stage_bin_with_libs "$RUST_FOOT"
  chmod +x "$STAGING/usr/bin/foot" "$STAGING/bin/foot"
fi
# If no foot/weston was staged, build minimal Wayland SHM client as foot
if [ ! -f "$STAGING/usr/bin/foot" ] && [ ! -f "$STAGING/usr/bin/weston-terminal" ]; then
  echo "[build-fs] No host terminal found, building minimal Wayland SHM client as foot..."
  TMPDIR=$(mktemp -d)
  cat > "$TMPDIR/minimal_foot.c" <<'MINFOOT_EOF'
#define _POSIX_C_SOURCE 200809L
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <time.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <fcntl.h>
#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"
static struct wl_compositor *compositor = NULL;
static struct wl_shm *shm = NULL;
static struct xdg_wm_base *wm_base = NULL;
static struct wl_surface *surface = NULL;
static struct xdg_surface *xdg_surface = NULL;
static struct xdg_toplevel *toplevel = NULL;
static int configured = 0;
static int width = 800, height = 600;
static void randname(char *buf){struct timespec ts; clock_gettime(CLOCK_REALTIME,&ts); long r=ts.tv_nsec; for(int i=0;i<6;i++){buf[i]='A'+(r&15)+(r&16)*2; r>>=5;}}
static int create_shm_file(off_t size){
    long sc_memfd=319; int fd=syscall(sc_memfd,"wl_foot_shm",1);
    if(fd<0){char name[]="/tmp/wl_shm-XXXXXX"; fd=mkstemp(name); if(fd>=0) unlink(name);}
    if(fd>=0){if(ftruncate(fd,size)<0){close(fd);return -1;}}
    return fd;
}
static void draw_and_commit(){
    int stride=width*4; int size=stride*height;
    int fd=create_shm_file(size); if(fd<0){fprintf(stderr,"foot: shm alloc failed\n"); return;}
    void *data=mmap(NULL,size,PROT_READ|PROT_WRITE,MAP_SHARED,fd,0); if(data==MAP_FAILED){close(fd);return;}
    uint32_t *pixels=data;
    for(int y=0;y<height;y++) for(int x=0;x<width;x++){uint32_t col=0xFFFFFFFF; if(x<4||x>=width-4||y<4||y>=height-4) col=0xFF333333; else if(y<30) col=0xFF444444; pixels[y*width+x]=col;}
    for(int y=50;y<150;y++) for(int x=50;x<250;x++) pixels[y*width+x]=0xFF55FF55;
    for(int y=200;y<300;y++) for(int x=100;x<300;x++) pixels[y*width+x]=0xFF5555FF;
    struct wl_shm_pool *pool=wl_shm_create_pool(shm,fd,size);
    struct wl_buffer *buffer=wl_shm_pool_create_buffer(pool,0,width,height,stride,WL_SHM_FORMAT_XRGB8888);
    wl_surface_attach(surface,buffer,0,0); wl_surface_commit(surface);
    wl_shm_pool_destroy(pool); close(fd); munmap(data,size);
}
static void xdg_surface_handle_configure(void *d, struct xdg_surface *s, uint32_t serial){xdg_surface_ack_configure(s,serial); if(!configured){configured=1; draw_and_commit();}}
static const struct xdg_surface_listener xdg_surface_listener={xdg_surface_handle_configure};
static void xdg_toplevel_handle_configure(void *d, struct xdg_toplevel *t,int32_t w,int32_t h,struct wl_array *s){}
static void xdg_toplevel_handle_close(void *d, struct xdg_toplevel *t){exit(0);}
static const struct xdg_toplevel_listener toplevel_listener={xdg_toplevel_handle_configure,xdg_toplevel_handle_close};
static void wm_base_ping(void *d, struct xdg_wm_base *b,uint32_t serial){xdg_wm_base_pong(b,serial);}
static const struct xdg_wm_base_listener wm_base_listener={wm_base_ping};
static void registry_global(void *d, struct wl_registry *reg,uint32_t id,const char *iface,uint32_t ver){if(strcmp(iface,wl_compositor_interface.name)==0) compositor=wl_registry_bind(reg,id,&wl_compositor_interface,4); else if(strcmp(iface,wl_shm_interface.name)==0) shm=wl_registry_bind(reg,id,&wl_shm_interface,1); else if(strcmp(iface,xdg_wm_base_interface.name)==0) wm_base=wl_registry_bind(reg,id,&xdg_wm_base_interface,1);}
static void registry_remove(void *d, struct wl_registry *r,uint32_t id){}
static const struct wl_registry_listener registry_listener={registry_global,registry_remove};
int main(int argc,char **argv){
    struct wl_display *display=wl_display_connect(NULL); if(!display){fprintf(stderr,"no wayland display\n"); return 1;}
    struct wl_registry *registry=wl_display_get_registry(display); wl_registry_add_listener(registry,&registry_listener,NULL); wl_display_roundtrip(display);
    if(!compositor||!shm||!wm_base){fprintf(stderr,"missing globals\n"); return 1;}
    xdg_wm_base_add_listener(wm_base,&wm_base_listener,NULL);
    surface=wl_compositor_create_surface(compositor); xdg_surface=xdg_wm_base_get_xdg_surface(wm_base,surface);
    xdg_surface_add_listener(xdg_surface,&xdg_surface_listener,NULL); toplevel=xdg_surface_get_toplevel(xdg_surface);
    xdg_toplevel_add_listener(toplevel,&toplevel_listener,NULL); xdg_toplevel_set_title(toplevel,"foot"); xdg_toplevel_set_app_id(toplevel,"foot");
    wl_surface_commit(surface); while(wl_display_dispatch(display)!=-1){}
    return 0;
}
MINFOOT_EOF
  wayland-scanner client-header /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$TMPDIR/xdg-shell-client-protocol.h" 2>/dev/null
  wayland-scanner private-code /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$TMPDIR/xdg-shell-protocol.c" 2>/dev/null
  gcc -o "$TMPDIR/foot" "$TMPDIR/minimal_foot.c" "$TMPDIR/xdg-shell-protocol.c" $(pkg-config --cflags --libs wayland-client 2>/dev/null) -lrt 2>/dev/null && cp -p "$TMPDIR/foot" "$STAGING/usr/bin/foot" && cp -p "$TMPDIR/foot" "$STAGING/bin/foot" && chmod +x "$STAGING/usr/bin/foot" "$STAGING/bin/foot" && echo "[build-fs] Minimal foot client staged"
  rm -rf "$TMPDIR"
fi
# Ensure foot also at /bin/foot for PATH without /usr/bin
[ -f "$STAGING/usr/bin/foot" ] && cp -p "$STAGING/usr/bin/foot" "$STAGING/bin/foot" 2>/dev/null || true

# Copy GBM and DRI driver modules
mkdir -p "$STAGING"/usr/lib/gbm "$STAGING"/usr/lib/dri
if [ -f /usr/lib/gbm/dri_gbm.so ]; then
    cp -L /usr/lib/gbm/dri_gbm.so "$STAGING"/usr/lib/gbm/
    cp -L /usr/lib/gbm/dri_gbm.so "$STAGING"/usr/lib/gbm/virtio_gpu_gbm.so
fi
for drv in libdril_dri.so kms_swrast_dri.so swrast_dri.so virtio_gpu_dri.so vkms_dri.so; do
    [ -f "/usr/lib/dri/$drv" ] && cp -L "/usr/lib/dri/$drv" "$STAGING"/usr/lib/dri/
done
# gdk-pixbuf loaders (+ generated cache): GTK aborts at startup without them
# ("could not load a pixbuf ... pixbuf loaders or the mime database could not
# be found" -> gtkiconhelper assertion -> mozalloc_abort), which is what was
# killing firefox in the session before it ever reached its own code.
GDK_PIXBUF_DIR=/usr/lib/gdk-pixbuf-2.0/2.10.0
if [ -d "$GDK_PIXBUF_DIR/loaders" ]; then
    mkdir -p "$STAGING$GDK_PIXBUF_DIR/loaders"
    for l in "$GDK_PIXBUF_DIR"/loaders/*.so; do
        [ -f "$l" ] && cp -L "$l" "$STAGING$GDK_PIXBUF_DIR/loaders/"
    done
    if command -v gdk-pixbuf-query-loaders >/dev/null; then
        gdk-pixbuf-query-loaders "$STAGING$GDK_PIXBUF_DIR"/loaders/*.so > "$STAGING$GDK_PIXBUF_DIR/loaders.cache" 2>/dev/null || true
        # The query tool records the paths it was given. At runtime the tree
        # lives at /, not at $STAGING, so a cache with staging paths names
        # nothing: gdk-pixbuf reports Config { image_loader: {}, ... } and GTK
        # aborts on the first icon. Strip the staging prefix.
        sed -i "s|$STAGING||g" "$STAGING$GDK_PIXBUF_DIR/loaders.cache" 2>/dev/null || true
    fi
fi

# Glycin loaders: gdk-pixbuf 2.44 has no builtin PNG - it delegates to glycin,
# whose loaders are external executables registered by conf.d/*.conf. Without
# them GTK cannot decode even its own GResource icons (gdk-pixbuf
# CORRUPT_IMAGE -> gtkiconhelper assertion -> abort). Only image-rs is staged:
# it covers PNG/JPEG/GIF/WebP; the heif/jxl/svg backends are dead weight here.
GLYCIN_CONF_DIR=/usr/share/glycin-loaders/2+/conf.d
GLYCIN_BIN_DIR=/usr/lib/glycin-loaders/2+
if [ -f "$GLYCIN_CONF_DIR/glycin-image-rs.conf" ]; then
    mkdir -p "$STAGING$GLYCIN_CONF_DIR"
    cp -L "$GLYCIN_CONF_DIR/glycin-image-rs.conf" "$STAGING$GLYCIN_CONF_DIR/" 2>/dev/null || true
fi
if [ -x "$GLYCIN_BIN_DIR/glycin-image-rs" ]; then
    mkdir -p "$STAGING$GLYCIN_BIN_DIR"
    cp -L "$GLYCIN_BIN_DIR/glycin-image-rs" "$STAGING$GLYCIN_BIN_DIR/" 2>/dev/null || true
    chmod +x "$STAGING$GLYCIN_BIN_DIR/glycin-image-rs" 2>/dev/null || true
    for glib in $(ldd "$GLYCIN_BIN_DIR/glycin-image-rs" 2>/dev/null | grep -o '/[^ ]*' || true); do
        [ -f "$glib" ] && cp -L "$glib" "$STAGING/usr/lib/$(basename "$glib")" 2>/dev/null || true
    done
fi

# GL probe apps (mesa-demos) + their libs missing from the base list.
# es2gears_wayland is the Wayland-native GLES2 proof app (no X server needed).
for bin in es2gears_wayland es2_info; do
    [ -f "/usr/bin/$bin" ] && cp -L "/usr/bin/$bin" "$STAGING/usr/bin/"
done
for lib in libdecor-0.so.0 libwayland-egl.so.1; do
    src=$(find /usr/lib /lib64 /lib -name "$lib" 2>/dev/null | head -n 1)
    if [ -n "$src" ] && [ -f "$src" ]; then
        cp -L "$src" "$STAGING"/lib/
        cp -L "$src" "$STAGING"/usr/lib/
    fi
done

# Host C++ standard library
[ -f /usr/lib/libstdc++.so.6 ] && cp -L /usr/lib/libstdc++.so.6 "$STAGING"/lib/libstdc++.so.6 && cp -L /usr/lib/libstdc++.so.6 "$STAGING"/usr/lib/libstdc++.so.6

# Musl dynamic linker and standard libraries
MUSL_LIB="/home/jyash8/Projects/drag_os/x86_64-linux-musl-native/lib"
[ -f /home/jyash8/Projects/drag_os/initrd/lib/ld-musl-x86_64.so.1 ] && cp -p /home/jyash8/Projects/drag_os/initrd/lib/ld-musl-x86_64.so.1 "$STAGING"/lib/
if [ -d "$MUSL_LIB" ]; then
    [ -f "$MUSL_LIB/libc.so" ] && cp -p "$MUSL_LIB/libc.so" "$STAGING"/lib/
    [ -f "$MUSL_LIB/libc.so" ] && cp -p "$MUSL_LIB/libc.so" "$STAGING"/lib/libm.so
    [ -f "$MUSL_LIB/libc.so" ] && cp -p "$MUSL_LIB/libc.so" "$STAGING"/lib/libpthread.so
    [ -f "$MUSL_LIB/libc.so" ] && cp -p "$MUSL_LIB/libc.so" "$STAGING"/lib/librt.so
    [ -f "$MUSL_LIB/libc.so" ] && cp -p "$MUSL_LIB/libc.so" "$STAGING"/lib/libdl.so
fi

# Wallpaper staging (mywima expects ~/Pictures/Wallpapers/random_wallpaper.png)
mkdir -p "$STAGING"/root/Pictures/Wallpapers
if [ -f $ROOT/userspace/mywima/src/assets/default_wallpaper.jpg ]; then
    cp -p $ROOT/userspace/mywima/src/assets/default_wallpaper.jpg "$STAGING"/root/Pictures/Wallpapers/random_wallpaper.jpg
    cp -p $ROOT/userspace/mywima/src/assets/default_wallpaper.jpg "$STAGING"/root/Pictures/Wallpapers/random_wallpaper.png 2>/dev/null || true
    if command -v convert >/dev/null 2>&1; then
        convert "$STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg" -resize 1280x800! "$STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg" 2>/dev/null || true
        convert "$STAGING/root/Pictures/Wallpapers/random_wallpaper.png" -resize 1280x800! "$STAGING/root/Pictures/Wallpapers/random_wallpaper.png" 2>/dev/null || true
    elif command -v ffmpeg >/dev/null 2>&1; then
        ffmpeg -y -i "$STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg" -vf scale=1280:800 -q:v 2 "$STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg" 2>/dev/null || true
    fi
    # fallback: if convert/ffmpeg not available, mywima will resize at runtime (Triangle)
fi
# Patch staged mywima config to use .jpg (JPEG) so image::open succeeds without conversion
if [ -f "$STAGING/root/.config/mywima/config.toml" ]; then
    sed -i 's|random_wallpaper.png|random_wallpaper.jpg|g' "$STAGING/root/.config/mywima/config.toml" 2>/dev/null || true
    sed -i 's|random_wallpaper.png|random_wallpaper.jpg|g' "$STAGING/root/.config/mwm/config.toml" 2>/dev/null || true
fi

# mywima compositor binary
# mywima compositor binary and configuration
mkdir -p "$STAGING"/root/.config/mywima
mkdir -p "$STAGING"/root/.config/mwm
if [ -f $ROOT/userspace/mywima/config.toml.example ]; then
    cp -p $ROOT/userspace/mywima/config.toml.example "$STAGING"/root/.config/mywima/config.toml
    cp -p $ROOT/userspace/mywima/config.toml.example "$STAGING"/root/.config/mwm/config.toml
fi

# Build the compositor before staging it.
#
# This script used to just `cp -p target/release/mywima`, which silently shipped
# whatever binary happened to be lying in the mywima workspace. That produced a
# real misdiagnosis: mywima's source was newer than its binary (11:39 vs 11:25),
# so the guest ran an older compositor than the one on disk, and rebuilding
# produced a different hash (docs/virgl-vs-linux.md §20). With the compositor in
# the critical path of every graphics comparison, "stale binary" is a way to
# confidently diagnose a kernel bug that is really an old client.
#
# On failure we warn loudly and fall back to the existing binary rather than
# aborting the whole filesystem build -- a compositor build failure should not
# cost us the kernel, initrd and test clients.
MYWIMA_DIR=$ROOT/userspace/mywima
if [ -f "$MYWIMA_DIR/Cargo.toml" ]; then
    echo "[build-fs] Building mywima compositor..."
    if ! (cd "$MYWIMA_DIR" && cargo build --release) >/tmp/dragos-mywima-build.log 2>&1; then
        echo "[WARN] mywima build FAILED -- staging the previous binary if one exists."
        echo "[WARN] This means the guest may run a compositor older than its source."
        echo "[WARN] First 15 lines:"
        head -15 /tmp/dragos-mywima-build.log | sed 's/^/[WARN]   /'
    fi

    # Verify the binary is not older than the source it came from. A failed
    # build leaves the old binary in place, and that is precisely the case worth
    # shouting about.
    MYWIMA_BIN="$MYWIMA_DIR/target/release/mywima"
    if [ -f "$MYWIMA_BIN" ]; then
        NEWEST_SRC=$(find "$MYWIMA_DIR/src" -name '*.rs' -newer "$MYWIMA_BIN" 2>/dev/null | head -1)
        if [ -n "$NEWEST_SRC" ]; then
            echo "[WARN] mywima binary is OLDER than its source:"
            echo "[WARN]   binary: $MYWIMA_BIN"
            echo "[WARN]   source: $NEWEST_SRC"
            echo "[WARN] The guest will run a compositor that does not match the tree."
        fi
    fi
fi

# Firefox runs on the GPU GL stack (virpipe over virtio-gpu) even when the
# compositor is on softpipe for display: llvmpipe's JIT crashes firefox with
# the shared wild-gather fault, and softpipe is far too slow for a browser.
# /usr/local/bin comes first in the session PATH.
mkdir -p "$STAGING/usr/local/bin"
cat << 'WRAP' > "$STAGING/usr/local/bin/firefox"
#!/bin/sh
# virgl (NOT virpipe): virpipe selects Mesa's vtest transport, which needs a
# virgl render server socket at /tmp/.virgl_test - absent in this guest, so
# any GL client aborted on the vtest handshake (SOCK-ENOTSOCK-RCA). `virgl` is
# the DRM-based Gallium driver that talks to our virtio-gpu directly.
# Preloads: the atk bridge (libgtk-3 references atk_bridge_adaptor_init
# lazily) and the X helper set (dlopen-local dependency scope otherwise
# reports undefined X symbols at XPCOMGlueLoad).
GALLIUM_DRIVER=${FIREFOX_GALLIUM:-virgl}
export GALLIUM_DRIVER
# WAYLAND_DEBUG for firefox only (the compositor shares libwayland and
# would flood the log): FIREFOX_WLDEBUG=client traces the protocol.
# Read the debug toggle here as well: the env chain through login/mywima
# has proven unreliable, the file is the durable channel.
WAYLAND_DEBUG=1
export WAYLAND_DEBUG  # DIAG: hardcoded one run (revert after the trace)
[ -z "$HOME" ] && HOME=/root && export HOME
echo "[wrapper] gallium=$GALLIUM_DRIVER wldebug=${WAYLAND_DEBUG:-none} wayland=${WAYLAND_DISPLAY:-unset} home=$HOME" >/dev/ttyS0
# Prefer firefox's own bundled library set (NSS/NSPR/sqlite/xul ...) over
# the system copies in /usr/lib: they ship as a matched set, and mixing the
# two trips ld.so's _dl_check_map_versions assertion (dl-version.c:204
# "needed != NULL") now that /proc/self/exe lets firefox find its own dir.
LD_LIBRARY_PATH="/usr/lib/firefox${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export LD_LIBRARY_PATH
LD_PRELOAD="libatk-bridge-2.0.so.0 libXdamage.so.1 libXfixes.so.3 libXcursor.so.1 libXrandr.so.2 libXcomposite.so.1 libXinerama.so.1"
export LD_PRELOAD
# Sandbox off: DragOS does not provide the seccomp/user-ns surface Firefox's
# content, GPU, GMP and RDD sandboxes need. Env vars only - firefox-bin has no
# --no-sandbox flag (checked with --help), so passing one would just become a
# bogus argument.
MOZ_DISABLE_CONTENT_SANDBOX=1
MOZ_DISABLE_GMP_SANDBOX=1
MOZ_DISABLE_RDD_SANDBOX=1
MOZ_DISABLE_GPU_SANDBOX=1
export MOZ_DISABLE_CONTENT_SANDBOX MOZ_DISABLE_GMP_SANDBOX MOZ_DISABLE_RDD_SANDBOX MOZ_DISABLE_GPU_SANDBOX
exec /usr/lib/firefox/firefox-bin "$@"
WRAP
chmod +x "$STAGING/usr/local/bin/firefox"

if [ -f $ROOT/userspace/mywima/target/release/mywima ]; then
    mkdir -p "$STAGING"/usr/bin
    cp -p $ROOT/userspace/mywima/target/release/mywima "$STAGING"/usr/bin/mywima
    chmod +x "$STAGING"/usr/bin/mywima
    stage_bin_with_libs "$ROOT/userspace/mywima/target/release/mywima"
elif [ -f $ROOT/userspace/mywima/mywima ]; then
    mkdir -p "$STAGING"/usr/bin
    cp -p $ROOT/userspace/mywima/mywima "$STAGING"/usr/bin/mywima
    chmod +x "$STAGING"/usr/bin/mywima
    stage_bin_with_libs "$ROOT/userspace/mywima/mywima"
elif [ -f /home/jyash8/Projects/drag_os/esp/efi/boot/mywima ]; then
    mkdir -p "$STAGING"/usr/bin
    cp -p /home/jyash8/Projects/drag_os/esp/efi/boot/mywima "$STAGING"/usr/bin/mywima
    chmod +x "$STAGING"/usr/bin/mywima
    stage_bin_with_libs "/home/jyash8/Projects/drag_os/esp/efi/boot/mywima"
fi
# login(1) + per-user session launcher (userspace/login/). Dynamic link is
# required: this host has no static libcrypt (only libcrypt.so), and the guest
# stages the same shared library for dropbear/openssh already.
if [ -f "$ROOT/userspace/login/login.c" ]; then
    if gcc -O2 -I"$ROOT/initrd" -o /tmp/opencode/dragos-login "$ROOT/userspace/login/login.c" -lcrypt 2>/dev/null; then
        cp -p /tmp/opencode/dragos-login "$STAGING/usr/bin/login"
        cp -p /tmp/opencode/dragos-login "$STAGING/bin/login"
        echo "[build-fs] login built from source"
    fi
fi
if [ -f "$ROOT/userspace/login/start-session.sh" ]; then
    cp -p "$ROOT/userspace/login/start-session.sh" "$STAGING/usr/bin/start-session"
    cp -p "$ROOT/userspace/login/start-session.sh" "$STAGING/bin/start-session"
    chmod +x "$STAGING/usr/bin/start-session" "$STAGING/bin/start-session"
fi

# sdl_vulkan_test: SDL2 + Vulkan render test (verifies end-to-end 3D accel:
# instance, device, swapchain, present). Built on host, staged with its guest
# runtime libs (libSDL2, libvulkan, wayland-client, xkbcommon, libEGL).
if [ -f "$ROOT/initrd/sdl_vulkan_test.c" ]; then
    SDL_CFLAGS_LIBS=$(sdl2-config --cflags --libs 2>/dev/null || echo "-lSDL2")
    SDL_TEST_BIN="/tmp/sdl_vulkan_test"
    if gcc -O2 -o "$SDL_TEST_BIN" "$ROOT/initrd/sdl_vulkan_test.c" \
        $SDL_CFLAGS_LIBS -lvulkan -lm \
        || gcc -O2 -o "$SDL_TEST_BIN" "$ROOT/initrd/sdl_vulkan_test.c" -lSDL2 -lvulkan -lm; then
        stage_bin_with_libs "$SDL_TEST_BIN"
    else
        echo "[build-fs] WARNING: could not build sdl_vulkan_test (missing host vulkan/SDL2 headers), skipping" >&2
    fi
fi

if [ -f "$ROOT/initrd/pure_vulkan_test.c" ]; then
    PVK_TEST_BIN="/tmp/pure_vulkan_test"
    if gcc -O2 -o "$PVK_TEST_BIN" "$ROOT/initrd/pure_vulkan_test.c" -lvulkan \
        || gcc -O2 -o "$PVK_TEST_BIN" "$ROOT/initrd/pure_vulkan_test.c" -lvulkan; then
        stage_bin_with_libs "$PVK_TEST_BIN"
    else
        echo "[build-fs] WARNING: could not build pure_vulkan_test (missing vulkan headers), skipping" >&2
    fi
fi

if [ -f /usr/bin/seatd ]; then
    mkdir -p "$STAGING"/usr/bin
    cp -p /usr/bin/seatd "$STAGING"/usr/bin/seatd
    chmod +x "$STAGING"/usr/bin/seatd
fi

# grim (Wayland screenshot via wlr-screencopy; used by niri_probe session
# mode to capture the guest framebuffer in-guest).
if [ -f /usr/bin/grim ]; then
    mkdir -p "$STAGING"/usr/bin
    cp -p /usr/bin/grim "$STAGING"/usr/bin/grim
    chmod +x "$STAGING"/usr/bin/grim
fi

# ALSA utilities (aplay, arecord, amixer, speaker-test)
for alsa_bin in aplay arecord amixer speaker-test; do
    if [ -f /usr/bin/$alsa_bin ]; then
        mkdir -p "$STAGING"/usr/bin
        cp -p /usr/bin/$alsa_bin "$STAGING"/usr/bin/$alsa_bin
        chmod +x "$STAGING"/usr/bin/$alsa_bin
    fi
done

# PipeWire (audio server for xdg-desktop-portal ScreenCast/RemoteDesktop)
for pw_bin in pipewire wireplumber pipewire-pulse pw-cli pw-dump pw-mon pw-cat; do
    if [ -f /usr/bin/$pw_bin ]; then
        stage_bin_with_libs /usr/bin/$pw_bin
    fi
done

# PipeWire libs and modules
if [ -d /usr/lib/pipewire-0.3 ]; then
    mkdir -p "$STAGING"/usr/lib/pipewire-0.3
    cp -r /usr/lib/pipewire-0.3/* "$STAGING"/usr/lib/pipewire-0.3/ 2>/dev/null || true
fi
if [ -d /usr/lib/spa-0.2 ]; then
    mkdir -p "$STAGING"/usr/lib/spa-0.2
    cp -r /usr/lib/spa-0.2/* "$STAGING"/usr/lib/spa-0.2/ 2>/dev/null || true
fi

# PipeWire config
if [ -d /usr/share/pipewire ]; then
    mkdir -p "$STAGING"/usr/share/pipewire
    cp -r /usr/share/pipewire/* "$STAGING"/usr/share/pipewire/ 2>/dev/null || true
fi

# libpipewire and libspa
for pwlib in /usr/lib/libpipewire-0.3.so* /usr/lib/libspa-0.2*.so*; do
    [ -f "$pwlib" ] && cp -L "$pwlib" "$STAGING"/usr/lib/ 2>/dev/null || true
done

# Stage sine wave test file
if [ -f "$ROOT/initrd/sine440.wav" ]; then
    mkdir -p "$STAGING"/usr/share/sounds 2>/dev/null || true
    cp -p "$ROOT/initrd/sine440.wav" "$STAGING"/usr/share/sounds/sine440.wav
fi

# ALSA configuration and library files
if [ -d /usr/share/alsa ]; then
    mkdir -p "$STAGING"/usr/share/alsa
    cp -r /usr/share/alsa/* "$STAGING"/usr/share/alsa/ 2>/dev/null || true
fi
if [ -d /usr/lib/alsa-lib ]; then
    mkdir -p "$STAGING"/usr/lib/alsa-lib
    cp -r /usr/lib/alsa-lib/* "$STAGING"/usr/lib/alsa-lib/ 2>/dev/null || true
fi

# xdg-portal: userspace D-Bus portal service (static musl, no ld.so dependency).
# Owns org.freedesktop.portal.Desktop and implements OpenURI, Inhibit, Settings,
# Trash, Secret.
if [ -d "$ROOT/userspace/xdg-portal" ]; then
  (cd "$ROOT/userspace/xdg-portal" && CARGO_NET_OFFLINE=true cargo build --release --target x86_64-unknown-linux-musl 2>/dev/null) || true
  if [ -f "$ROOT/userspace/xdg-portal/target/x86_64-unknown-linux-musl/release/xdg-portal" ]; then
    cp -p "$ROOT/userspace/xdg-portal/target/x86_64-unknown-linux-musl/release/xdg-portal" "$STAGING"/usr/bin/xdg-portal
    chmod +x "$STAGING"/usr/bin/xdg-portal
    echo "[build-fs] xdg-portal staged in /usr/bin"
  fi
fi

# draginit: Rust PID 1 (static musl, no ld.so dependency). Daemons come from
# /etc/draginit/*.toml so no shell init is needed on the boot path.
if [ -d "$ROOT/userspace/draginit" ]; then
  (cd "$ROOT/userspace/draginit" && CARGO_NET_OFFLINE=true cargo build --release --target x86_64-unknown-linux-musl 2>/dev/null) || true
  if [ -f "$ROOT/userspace/draginit/target/x86_64-unknown-linux-musl/release/draginit" ]; then
    mkdir -p "$STAGING"/usr/bin
    cp -p "$ROOT/userspace/draginit/target/x86_64-unknown-linux-musl/release/draginit" "$STAGING"/usr/bin/draginit
    chmod +x "$STAGING"/usr/bin/draginit
    echo "[build-fs] draginit staged in /usr/bin"
  fi
fi
mkdir -p "$STAGING"/etc/draginit
# Unit order matters: draginit spawns in filename order, and `delay_ms` sleeps
# BEFORE the spawn. The compositor has to be up before anything connects to
# WAYLAND_DISPLAY, so it is numbered first. This was previously 50-mywima,
# which meant foot (20) and socktest (30) ran *before* the compositor created
# its socket and both died with
#   [draginit] foot (pid 4) exited (exit 1)
#   socktest: connect(wayland-0) failed: No such file or directory
# leaving a session with no terminal at all — while the compositor carried on
# running and looked like a graphics fault.
# Clear the unit directory first. The staging tree persists between builds, so
# renaming or renumbering a unit leaves the previous file behind and draginit
# then starts each daemon twice — which is how a stale 50-mywima.toml and a
# new 10-mywima.toml ended up coexisting and racing each other.
rm -f "$STAGING"/etc/draginit/*.toml
mkdir -p "$STAGING"/etc/draginit

# ── Module self-test fixture ───────────────────────────────────────────────
# docs/module-system.md §8.1 phase 2. The kernel parses this at boot to prove
# the ELF validator agrees with a file our own toolchain actually produces,
# rather than with a hand-written byte array. Built with the exact flags §5.1
# specifies for a module, and independently of .cargo/config.toml so the
# kernel's build settings cannot leak in.
# 2.5 KiB, so it costs nothing in the initrd.
FIXTURE_SRC="$ROOT/modules/fixture/lib.rs"
FIXTURE_OBJ="$STAGING/modules/fixture.o"
if [ -f "$FIXTURE_SRC" ]; then
    mkdir -p "$STAGING/modules"
    if rustc --edition 2024 --crate-type lib --target x86_64-unknown-none \
        -C opt-level=2 -C relocation-model=static -C code-model=kernel \
        --emit=obj -o "$FIXTURE_OBJ" "$FIXTURE_SRC" 2>/tmp/dragos-fixture-err.log; then
        echo "[INFO]: module fixture staged at /modules/fixture.o ($(stat -c%s "$FIXTURE_OBJ") B)"
    else
        echo "[WARN]: module fixture build failed; selftest will report SKIPPED"
        cat /tmp/dragos-fixture-err.log | head -5
    fi
else
    echo "[WARN]: $FIXTURE_SRC missing; module selftest will report SKIPPED"
fi

# A module that asks for a symbol the kernel does not export. The loader must
# refuse it, with the name reported and nothing left behind (docs/module-system.md
# §6.2). Without this, "the load is refused" would be an untested claim.
BADFIXTURE_SRC="$ROOT/modules/fixture_unresolvable/lib.rs"
BADFIXTURE_OBJ="$STAGING/modules/unresolvable.o"
if [ -f "$BADFIXTURE_SRC" ]; then
    mkdir -p "$STAGING/modules"
    if rustc --edition 2024 --crate-type lib --target x86_64-unknown-none \
        -C opt-level=2 -C relocation-model=static -C code-model=kernel \
        --emit=obj -o "$BADFIXTURE_OBJ" "$BADFIXTURE_SRC" 2>/tmp/dragos-badfixture-err.log; then
        echo "[INFO]: module fixture staged at /modules/unresolvable.o ($(stat -c%s "$BADFIXTURE_OBJ") B)"
    else
        echo "[WARN]: module unresolvable-fixture build failed; the refusal check will report SKIPPED"
        cat /tmp/dragos-badfixture-err.log | head -5
    fi
else
    echo "[WARN]: $BADFIXTURE_SRC missing; the refusal check will report SKIPPED"
fi

# A module that binds to *another module's* export. It is loaded after the
# good fixture, so it is the test for the second half of docs/module-system.md
# §6.2: resolution looks in the kernel's export table and then in the export
# tables of the modules that are already loaded.
CONSUMER_SRC="$ROOT/modules/fixture_consumer/lib.rs"
CONSUMER_OBJ="$STAGING/modules/consumer.o"
if [ -f "$CONSUMER_SRC" ]; then
    mkdir -p "$STAGING/modules"
    if rustc --edition 2024 --crate-type lib --target x86_64-unknown-none \
        -C opt-level=2 -C relocation-model=static -C code-model=kernel \
        --emit=obj -o "$CONSUMER_OBJ" "$CONSUMER_SRC" 2>/tmp/dragos-consumer-err.log; then
        echo "[INFO]: module fixture staged at /modules/consumer.o ($(stat -c%s "$CONSUMER_OBJ") B)"
    else
        echo "[WARN]: module consumer-fixture build failed; the cross-module check will report SKIPPED"
        cat /tmp/dragos-consumer-err.log | head -5
    fi
else
    echo "[WARN]: $CONSUMER_SRC missing; the cross-module check will report SKIPPED"
fi

cat << 'EOF' > "$STAGING"/etc/draginit/05-dbus.toml
[daemon]
name = "dbus-daemon"
path = "/bin/sh"
# stderr -> /dev/ttyS0: D-Bus-activated children (WebKitNetworkProcess,
# WebKitWebProcess) inherit dbus-daemon's stderr, and draginit does not
# redirect daemon stdio. Without this their crash/assert output is lost.
args = ["-c", "exec /usr/bin/dbus-daemon --config-file=/usr/share/dbus-1/session.conf --address=unix:path=/run/user/1000/bus --nosyslog --nopidfile >/dev/ttyS0 2>&1"]
# Runs as root: under the uid-1000/seatd session libinput sees no input
# devices at all (no DeviceAdded; zero callbacks), while the root direct
# session gets keyboard/pointer events. XDG_RUNTIME_DIR stays /run/user/1000
# so the uid-1000 clients (foot) can reach the socket.
delay_ms = 0
restart = "never"
restart_delay_ms = 2000
wait_path = "/run/user/1000/bus"
wait_timeout_ms = 3000
[daemon.env]
DBUS_SESSION_BUS_ADDRESS = "unix:path=/run/user/1000/bus"
XDG_RUNTIME_DIR = "/run/user/1000"
EOF

cat << 'EOF' > "$STAGING"/etc/draginit/08-portal.toml
[daemon]
name = "xdg-portal"
path = "/usr/bin/xdg-portal"
uid = 1000
gid = 1000
need = ["dbus-daemon"]
delay_ms = 100
restart = "never"
[daemon.env]
DBUS_SESSION_BUS_ADDRESS = "unix:path=/run/user/1000/bus"
XDG_RUNTIME_DIR = "/run/user/1000"
EOF

cat << 'EOF' > "$STAGING"/etc/draginit/10-seatd.toml
[daemon]
name = "seatd"
path = "/usr/bin/seatd"
uid = 0
gid = 0
delay_ms = 0
restart = "never"
restart_delay_ms = 2000
wait_path = "/run/seatd.sock"
wait_timeout_ms = 3000
EOF

# Console login (getty-style) instead of starting the compositor directly:
# draginit runs /usr/bin/login on the console; after authentication it drops
# to the account's uid/gid and execs /usr/bin/start-session, which starts
# mywima + foot AS THAT USER (the Linux desktop-session shape).
if [ -f "$ROOT/userspace/login/20-login.toml" ]; then
    cp -p "$ROOT/userspace/login/20-login.toml" "$STAGING/etc/draginit/20-login.toml"
    rm -f "$STAGING/etc/draginit/20-mywima.toml" "$STAGING/etc/draginit/25-foot.toml"
else
cat << 'EOF' > "$STAGING"/etc/draginit/20-mywima.toml
[daemon]
name = "mywima"
# --kms is the mode every passing test uses (kms_fault); without it mywima
# takes its nested-compositor default and exits 1 when no parent display
# exists. Output is redirected to the serial port because a daemon's stdout
# is the VT, invisible to the harness -- and its startup errors were
# otherwise unreadable.
path = "/bin/sh"
args = ["-c", "exec /usr/bin/mywima --kms > /dev/ttyS0 2>&1"]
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
# llvmpipe AVX2 gather codegen crashes the JIT with a wild read
# (also on -smp 1). 128-bit vectors reduce it; harmless for virgl.
LP_NATIVE_VECTOR_WIDTH = "128"
# Force the software GL driver even when the virtio-gpu is present:
# the virgl scanout content stays black in this VM while the software
# path is known to draw (wallpaper rendered), and a swrast render into a
# 2D dumb buffer is also host-visible. Removed once virgl content is fixed.
MESA_LOADER_DRIVER_OVERRIDE = "swrast"
# Per-frame damage diagnostics ([kms-damage] lines on the serial console).
MYWIMA_DAMAGE_LOG = "1"
# softpipe: Mesa's non-JIT software rasterizer. The llvmpipe JIT has been
# observed executing wild gathers (corrupted data) intermittently; softpipe
# trades speed for avoiding that JIT entirely.
GALLIUM_DRIVER = "softpipe"
XDG_RUNTIME_DIR = "/run/user/1000"
WAYLAND_DISPLAY = "wayland-1"
DBUS_SESSION_BUS_ADDRESS = "unix:path=/run/user/1000/bus"
EOF
fi

if [ ! -f "$STAGING"/etc/draginit/20-login.toml ]; then
cat << 'EOF' > "$STAGING"/etc/draginit/25-foot.toml
[daemon]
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
# foot renders via EGL/GLES: it needs the same Mesa/GBM discovery the
# mywima unit declares, or it falls back to fbdev/software probing.
LIBGL_DRIVERS_PATH = "/usr/lib/dri"
GBM_BACKEND = "dri"
GBM_BACKENDS_PATH = "/usr/lib/gbm"
LD_LIBRARY_PATH = "/lib:/usr/lib"
XDG_SESSION_TYPE = "wayland"
EOF
fi

# cat << 'EOF' > "$STAGING"/etc/draginit/32-netsurf.toml
# [daemon]
# name = "netsurf"
# path = "/usr/bin/netsurf"
# uid = 1000
# gid = 1000
# need = ["mywima"]
# delay_ms = 1500
# restart = "never"
# args = ["/test.html"]
# 
# [daemon.env]
# WAYLAND_DISPLAY = "wayland-1"
# XDG_RUNTIME_DIR = "/run/user/1000"
# XDG_CURRENT_DESKTOP = "DragOS"
# GDK_BACKEND = "wayland"
# LD_LIBRARY_PATH = "/lib:/usr/lib"
# HOME = "/run/user/1000"
# XDG_CONFIG_HOME = "/run/user/1000/.config"
# XDG_CACHE_HOME = "/run/user/1000/.cache"
# XDG_DATA_DIRS = "/usr/share"
# NETSURFRES = "/usr/share/netsurf"
# GDK_PIXBUF_MODULE_FILE = "/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"
# LANG = "C.UTF-8"
# LC_ALL = "C.UTF-8"
# EOF
if [ ! -f "$STAGING"/etc/draginit/20-login.toml ]; then
cat << 'EOF' > "$STAGING"/etc/draginit/35-firefox.toml
[daemon]
name = "firefox"
path = "/bin/sh"
args = ["-c", "exec /usr/bin/firefox --no-sandbox https://www.google.com >/dev/ttyS0 2>&1"]
uid = 1000
gid = 1000
need = ["mywima"]
delay_ms = 4000

[daemon.env]
WAYLAND_DISPLAY = "wayland-1"
XDG_RUNTIME_DIR = "/run/user/1000"
MOZ_ENABLE_WAYLAND = "1"
HOME = "/home/user"
USER = "user"
XDG_CONFIG_HOME = "/home/user/.config"
XDG_CACHE_HOME = "/home/user/.cache"
XDG_DATA_HOME = "/home/user/.local/share"
XDG_DATA_DIRS = "/usr/share"
LD_LIBRARY_PATH = "/usr/lib/firefox:/usr/lib:/lib"
DBUS_SESSION_BUS_ADDRESS = "unix:path=/run/user/1000/bus"
G_DEBUG = "fatal-warnings=0,fatal-criticals=0"
EOF
fi
# Optional niri session (DRAGOS_NIRI_SESSION=1 at build time): replace the
# mywima+foot units with niri as the session compositor, for screenshot /
# bring-up runs. Default builds are unchanged.
mkdir -p "$STAGING"/etc/niri
cat << 'EOF' > "$STAGING"/etc/niri/config.kdl
input {
    keyboard {
        xkb {
            layout "us"
        }
    }
}
EOF
if [ "${DRAGOS_NIRI_SESSION:-}" = "1" ]; then
    rm -f "$STAGING"/etc/draginit/20-mywima.toml "$STAGING"/etc/draginit/25-foot.toml
    cat << 'EOF' > "$STAGING"/etc/draginit/20-niri.toml
[daemon]
name = "niri"
path = "/usr/bin/niri"
args = ["--session", "--config", "/etc/niri/config.kdl"]
uid = 1000
gid = 1000
need = ["seatd"]
delay_ms = 0
restart = "on_failure"
restart_delay_ms = 2000
wait_path = "/run/user/1000/wayland-0"
wait_timeout_ms = 8000

[daemon.env]
XDG_RUNTIME_DIR = "/run/user/1000"
HOME = "/home/user"
USER = "user"
LD_LIBRARY_PATH = "/lib:/usr/lib"
LIBGL_DRIVERS_PATH = "/usr/lib/dri"
GBM_BACKEND = "dri"
GBM_BACKENDS_PATH = "/usr/lib/gbm"
EOF
    sed -i 's/need = \["mywima"\]/need = ["niri"]/' "$STAGING"/etc/draginit/35-firefox.toml
    sed -i 's|WAYLAND_DISPLAY = "wayland-1"|WAYLAND_DISPLAY = "wayland-0"|' "$STAGING"/etc/draginit/35-firefox.toml
fi
cat << 'EOF' > "$STAGING"/etc/draginit/35-fixed-size-test.toml
[daemon]
name = "fixed_size_test"
path = "/usr/bin/fixed_size_test"
delay_ms = 800
restart = "never"

[daemon.env]
WAYLAND_DISPLAY = "wayland-1"
EOF
cat << 'EOF' > "$STAGING"/etc/draginit/40-socktest.toml
[daemon]
name = "socktest"
path = "/usr/bin/socktest"
delay_ms = 0
restart = "never"

[daemon.env]
# Must be the same path the compositor bound (see the note in 30-foot.toml).
WAYLAND_DISPLAY = "wayland-1"
EOF
cat << 'EOF' > "$STAGING"/etc/draginit/45-vulkansmoke.toml
[daemon]
name = "vulkansmoke"
path = "/usr/bin/vulkansmoke"
delay_ms = 0
restart = "never"

[daemon.env]
LD_LIBRARY_PATH = "/lib:/usr/lib"
VK_ICD_FILENAMES = "/usr/share/vulkan/icd.d/virtio_icd.json"
EOF
# cat << 'EOF' > "$STAGING"/etc/draginit/46-sdl-vulkan-test.toml
# [daemon]
# name = "sdl_vulkan_test"
# path = "/usr/bin/sdl_vulkan_test"
# delay_ms = 1500
# restart = "never"
# 
# [daemon.env]
# WAYLAND_DISPLAY = "wayland-1"
# WAYLAND_DEBUG = "1"
# VN_DEBUG = "init,result,vtest"
# LD_LIBRARY_PATH = "/lib:/usr/lib"
# VK_ICD_FILENAMES = "/usr/share/vulkan/icd.d/virtio_icd.json"
# EOF
# cat << 'EOF' > "$STAGING"/etc/draginit/49-pure-vulkan-test.toml
# [daemon]
# name = "pure_vulkan_test"
# path = "/usr/bin/pure_vulkan_test"
# delay_ms = 2500
# restart = "never"
# 
# [daemon.env]
# WAYLAND_DISPLAY = "wayland-1"
# LD_LIBRARY_PATH = "/lib:/usr/lib"
# VK_ICD_FILENAMES = "/usr/share/vulkan/icd.d/virtio_icd.json"
# EOF

# Startup init script
cat << 'EOF' > "$STAGING"/bin/init.sh
#!/bin/sh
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
# kernel.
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
EOF
chmod +x "$STAGING"/bin/init.sh
# Host-gcc fallback for the small static helpers that the musl block below
# would otherwise build. That whole block is skipped when the musl cross-compiler
# is absent, and the consequence was not a warning but a *silently broken
# session*: /usr/bin/ptyrun and /usr/bin/sleep were absent, draginit's unit
# files still referenced them, and every spawn failed with
#
#   [execve] lookup failed for /usr/bin/ptyrun
#   [draginit] shell (pid 6) exited (exit 127)
#
# so there was no shell and no terminal in the guest, and the only thing left
# running was the compositor. Build them here with the host compiler, and let
# the completeness check at the end of this script report anything still
# missing rather than leaving it to be discovered in a guest log.
if command -v gcc >/dev/null 2>&1; then
  for spec in "ptyrun:ptyrun.c" "sleep:sleep.c" "socktest:socktest.c" "vulkansmoke:vulkansmoke.c"; do
    b=${spec%%:*}
    src=${spec##*:}
    if [ ! -f "$ROOT/initrd/$b" ] && [ -f "$ROOT/initrd/$src" ]; then
      # sleep.c uses dprintf, which glibc headers hide behind _GNU_SOURCE.
      # vulkansmoke links libvulkan directly: dynamic link (guest stages
      # libvulkan.so.1 + the virtio ICD); -static can never resolve vk*.
      if [ "$b" = "vulkansmoke" ]; then
        build_cmd="gcc -O2 -D_GNU_SOURCE -o $ROOT/initrd/$b $ROOT/initrd/$src -lvulkan"
      else
        build_cmd="gcc -O2 -D_GNU_SOURCE -static -o $ROOT/initrd/$b $ROOT/initrd/$src"
      fi
      if eval "$build_cmd" 2>/dev/null; then
        echo "[build-fs] $b built from source (host gcc)"
      else
        echo "[build-fs] WARNING: could not build $b from $src" >&2
      fi
    fi
  done
  # Stage them: the musl block below is the *other* place these get copied, and
  # it is skipped entirely when the cross-compiler is missing.
  for b in ptyrun sleep socktest vulkansmoke; do
    if [ -x "$ROOT/initrd/$b" ]; then
      cp -p "$ROOT/initrd/$b" "$STAGING/usr/bin/$b" 2>/dev/null || true
      cp -p "$ROOT/initrd/$b" "$STAGING/bin/$b" 2>/dev/null || true
      cp -p "$ROOT/initrd/$b" "$STAGING/$b" 2>/dev/null || true
    fi
  done
  # mkdirtest probes which syscall glibc's mkdir() issues and what the kernel
  # answers to it. zellij dies with ENOSYS inside fs::create_dir, and the
  # syscall census only reports the top 12 -- so the failing number was not
  # visible and had to be measured directly.
  if [ -f "$ROOT/initrd/mkdirtest.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/mkdirtest" "$ROOT/initrd/mkdirtest.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/mkdirtest" "$STAGING/usr/bin/mkdirtest" 2>/dev/null || true
      cp -p "$ROOT/initrd/mkdirtest" "$STAGING/mkdirtest" 2>/dev/null || true
    fi
  fi
  # ptyposixtest walks the POSIX pty API (posix_openpt/grantpt/unlockpt/
  # ptsname_r) that glibc's openpty(3) uses. zellij stalled at "spawning tabs"
  # with no panes and no error while ptyrun worked, because ptyrun opens
  # /dev/ptmx and openpty goes through syscall 622, which was undispatched.
  # jobctltest covers sessions, process groups, controlling terminals and
  # pthread_join -- all of which previously returned plausible success while
  # changing nothing (setpgid), returned the wrong value (getpgid returned the
  # pid), or were not dispatched at all (getpgrp, pthread_join's wake). Each
  # case asserts the value, because a stub that returns 0 produces no error to
  # trace.
  # rawttytest issues TIOCSCTTY as a raw syscall as well as through glibc's
  # ioctl wrapper, because an ENOTTY with no matching kernel trace means the
  # syscall never arrived -- and that has to be distinguishable from the kernel
  # answering ENOTTY. Ground truth from Linux: both routes return EPERM.
  # tmpfsw checks that a write to a /tmp file is visible on a later read.
  # zellij's log file opens, gets written, and reads back empty, which is what
  # made it look like the session had stalled with no diagnostics at all.
  if [ -f "$ROOT/initrd/tmpfsw.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/tmpfsw" "$ROOT/initrd/tmpfsw.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/tmpfsw" "$STAGING/usr/bin/tmpfsw" 2>/dev/null || true
      cp -p "$ROOT/initrd/tmpfsw" "$STAGING/tmpfsw" 2>/dev/null || true
    fi
  fi
  if [ -f "$ROOT/initrd/insmod.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/insmod" "$ROOT/initrd/insmod.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/insmod" "$STAGING/usr/bin/insmod" 2>/dev/null || true
      cp -p "$ROOT/initrd/insmod" "$STAGING/bin/insmod" 2>/dev/null || true
      cp -p "$ROOT/initrd/insmod" "$STAGING/insmod" 2>/dev/null || true
      echo "[build-fs] insmod built from source (host gcc)"
      cp -p "$ROOT/initrd/tmpfsw" "$STAGING/usr/bin/tmpfsw" 2>/dev/null || true
      cp -p "$ROOT/initrd/tmpfsw" "$STAGING/tmpfsw" 2>/dev/null || true
    fi
  fi
  if [ -f "$ROOT/initrd/rawttytest.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/rawttytest" "$ROOT/initrd/rawttytest.c" 2>/dev/null \
       || gcc -O2 -o "$ROOT/initrd/rawttytest" "$ROOT/initrd/rawttytest.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/rawttytest" "$STAGING/usr/bin/rawttytest" 2>/dev/null || true
      cp -p "$ROOT/initrd/rawttytest" "$STAGING/rawttytest" 2>/dev/null || true
    fi
  fi
  if [ -f "$ROOT/initrd/jobctltest.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -pthread -o "$ROOT/initrd/jobctltest" "$ROOT/initrd/jobctltest.c" 2>/dev/null \
       || gcc -O2 -pthread -o "$ROOT/initrd/jobctltest" "$ROOT/initrd/jobctltest.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/jobctltest" "$STAGING/usr/bin/jobctltest" 2>/dev/null || true
      cp -p "$ROOT/initrd/jobctltest" "$STAGING/jobctltest" 2>/dev/null || true
    fi
  fi
  # jobctltest_stop: SIGTSTP/SIGCONT stop/resume and waitpid(WUNTRACED/WCONTINUED)
  if [ -f "$ROOT/initrd/jobctltest_stop.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/jobctltest_stop" "$ROOT/initrd/jobctltest_stop.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/jobctltest_stop" "$STAGING/usr/bin/jobctltest_stop" 2>/dev/null || true
      cp -p "$ROOT/initrd/jobctltest_stop" "$STAGING/jobctltest_stop" 2>/dev/null || true
    fi
  fi
  # procstress: growing process-scale stress. Ramps concurrent live processes
  # and verifies every child is reaped with its own exit status.
  if [ -f "$ROOT/initrd/procstress.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/procstress" "$ROOT/initrd/procstress.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/procstress" "$STAGING/usr/bin/procstress" 2>/dev/null || true
      cp -p "$ROOT/initrd/procstress" "$STAGING/procstress" 2>/dev/null || true
    fi
  fi
  if [ -f "$ROOT/initrd/ptyposixtest.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/ptyposixtest" "$ROOT/initrd/ptyposixtest.c" -lutil 2>/dev/null \
       || gcc -O2 -o "$ROOT/initrd/ptyposixtest" "$ROOT/initrd/ptyposixtest.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/ptyposixtest" "$STAGING/usr/bin/ptyposixtest" 2>/dev/null || true
      cp -p "$ROOT/initrd/ptyposixtest" "$STAGING/ptyposixtest" 2>/dev/null || true
    fi
  fi
  # privdrop: starts as root, drops to uid 1000, and asserts that the drop
  # actually cost it something. This is the test for the file-permission
  # checks; it creates and chmods its own fixtures, so it does not depend on
  # the image's modes.
  if [ -f "$ROOT/initrd/privdrop.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -static -o "$ROOT/initrd/privdrop" "$ROOT/initrd/privdrop.c" 2>/dev/null \
       || gcc -O2 -o "$ROOT/initrd/privdrop" "$ROOT/initrd/privdrop.c" 2>/dev/null; then
      cp -p "$ROOT/initrd/privdrop" "$STAGING/usr/bin/privdrop" 2>/dev/null || true
      cp -p "$ROOT/initrd/privdrop" "$STAGING/privdrop" 2>/dev/null || true
    fi
  fi
fi

if [ -f "$ROOT/initrd/mesarepro.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -Wall -O2 -pthread -o "$ROOT/initrd/mesarepro" "$ROOT/initrd/mesarepro.c" -lgbm 2>/dev/null; then
    echo "[build-fs] mesarepro built from source (host gcc)"
  else
    echo "[build-fs] WARNING: could not build mesarepro (missing libgbm), skipping" >&2
  fi
  if gcc -Wall -O2 -rdynamic -o "$ROOT/initrd/vkprobe" "$ROOT/initrd/vkprobe.c" -lvulkan 2>/dev/null; then
    echo "[build-fs] vkprobe built from source (host gcc)"
  else
    echo "[build-fs] WARNING: could not build vkprobe (missing libvulkan headers), skipping" >&2
  fi
  if gcc -Wall -O2 -I/usr/include/libdrm -o "$ROOT/initrd/drmprobe" "$ROOT/initrd/drmprobe.c" -ldrm 2>/dev/null; then
    echo "[build-fs] drmprobe built from source (host gcc)"
  else
    echo "[build-fs] WARNING: could not build drmprobe (missing libdrm), skipping" >&2
  fi
  # virglprobe and gbmprobe only need libc. Prefer the musl toolchain for a
  # static binary (it runs before any dynamic loader is up); fall back to the
  # host gcc, which the guest can also run since the image carries glibc.
  if [ ! -x "$ROOT/x86_64-linux-musl-native/bin/gcc" ]; then
    if gcc -Wall -O2 -o "$ROOT/initrd/virglprobe" "$ROOT/initrd/virglprobe.c" 2>/dev/null &&
       gcc -Wall -O2 -o "$ROOT/initrd/gbmprobe" "$ROOT/initrd/gbmprobe.c" 2>/dev/null; then
      echo "[build-fs] virglprobe/gbmprobe built from source (host gcc, dynamic)"
    else
      echo "[build-fs] WARNING: no musl toolchain and host gcc could not build" \
           "virglprobe/gbmprobe; those will be stale"
    fi
    # gbmscanout calls gbm_create_device, so it links libgbm; the musl
    # cross toolchain here ships no libgbm.a, so build it dynamically
    # against the host's libgbm (the image carries the same library).
    if gcc -Wall -O2 -o "$ROOT/initrd/gbmscanout" "$ROOT/initrd/gbmscanout.c" -lgbm 2>/dev/null; then
      echo "[build-fs] gbmscanout built from source (host gcc, dynamic)"
    else
      echo "[build-fs] WARNING: gbmscanout could not be built; it will be stale"
    fi
  fi
fi

if [ -x "$ROOT/x86_64-linux-musl-native/bin/gcc" ]; then
  "$ROOT/x86_64-linux-musl-native/bin/gcc" -Wall -Wextra -Werror -static -O2 \
    -o "$ROOT/initrd/virglprobe" "$ROOT/initrd/virglprobe.c" || exit 1
  "$ROOT/x86_64-linux-musl-native/bin/gcc" -Wall -Wextra -static -O2 \
    -o "$ROOT/initrd/gbmprobe" "$ROOT/initrd/gbmprobe.c" || exit 1
  if [ -f "$ROOT/initrd/player_musl.c" ]; then
    "$ROOT/x86_64-linux-musl-native/bin/gcc" -Wall -Wextra -static -O2 \
      -o "$STAGING/bin/player" "$ROOT/initrd/player_musl.c" \
      && chmod +x "$STAGING/bin/player" \
      && cp -p "$STAGING/bin/player" "$ROOT/initrd/player" \
      && cp -p "$STAGING/bin/player" "$ROOT/initrd/mplayer" \
      && cp -p "$STAGING/bin/player" "$STAGING/bin/mplayer" \
      && cp -p "$STAGING/bin/player" "$STAGING/usr/bin/player" \
      && cp -p "$STAGING/bin/player" "$STAGING/player" \
      && echo "[build-fs] player built from source"
  fi
  "$ROOT/x86_64-linux-musl-native/bin/gcc" -static -O2 \
    -o "$STAGING/bin/kms_player" "$ROOT/initrd/kms_player.c" \
    && chmod +x "$STAGING/bin/kms_player" \
    && echo "[build-fs] kms_player built from source"
  "$ROOT/x86_64-linux-musl-native/bin/gcc" -static -O2 \
    -o "$STAGING/bin/ptyrun" "$ROOT/initrd/ptyrun.c" \
    && chmod +x "$STAGING/bin/ptyrun" \
    && echo "[build-fs] ptyrun built from source"
  "$ROOT/x86_64-linux-musl-native/bin/gcc" -static -O2 \
    -o "$STAGING/bin/sleep" "$ROOT/initrd/sleep.c" \
    && chmod +x "$STAGING/bin/sleep" \
    && echo "[build-fs] sleep built from source"
  if [ -f "$ROOT/initrd/ext4test.c" ]; then
    "$ROOT/x86_64-linux-musl-native/bin/gcc" -static -O2 \
      -o "$ROOT/initrd/ext4test" "$ROOT/initrd/ext4test.c" \
      && chmod +x "$ROOT/initrd/ext4test" \
      && echo "[build-fs] ext4test built from source"
  fi
  if [ -f "$ROOT/initrd/wl_player.c" ] && command -v wayland-scanner >/dev/null 2>&1; then
    wayland-scanner client-header /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$ROOT/initrd/xdg-shell-client-protocol.h" 2>/dev/null || true
    wayland-scanner private-code /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$ROOT/initrd/xdg-shell-protocol.c" 2>/dev/null || true
    gcc -O2 -o "$STAGING/bin/wl_player" "$ROOT/initrd/wl_player.c" "$ROOT/initrd/xdg-shell-protocol.c" $(pkg-config --cflags --libs wayland-client 2>/dev/null) -lrt -lm 2>/dev/null \
      && chmod +x "$STAGING/bin/wl_player" \
      && cp -p "$STAGING/bin/wl_player" "$ROOT/initrd/wl_player" \
      && cp -p "$STAGING/bin/wl_player" "$STAGING/usr/bin/wl_player" \
      && cp -p "$STAGING/bin/wl_player" "$STAGING/wl_player" \
      && echo "[build-fs] wl_player (Wayland video player) built from source"
  fi
elif [ -f /tmp/opencode/kms_player ]; then
  cp -p /tmp/opencode/kms_player "$STAGING/bin/kms_player"
  chmod +x "$STAGING/bin/kms_player"
fi
# A Wayland client that declares a fixed window size
# (xdg_toplevel.set_min_size == set_max_size). The compositor is expected to
# float such a window instead of tiling it. Built with the host toolchain
# (it is a dynamically linked Wayland client, not a musl static one).
if [ -f "$ROOT/initrd/fixed_size_test.c" ] && command -v wayland-scanner >/dev/null 2>&1; then
  wayland-scanner client-header /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$ROOT/initrd/xdg-shell-client-protocol.h" 2>/dev/null || true
  wayland-scanner private-code /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$ROOT/initrd/xdg-shell-protocol.c" 2>/dev/null || true
  gcc -O2 -o "/tmp/opencode/fixed_size_test" "$ROOT/initrd/fixed_size_test.c" "$ROOT/initrd/xdg-shell-protocol.c" $(pkg-config --cflags --libs wayland-client 2>/dev/null) -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/fixed_size_test" \
    && cp -p "/tmp/opencode/fixed_size_test" "$STAGING/bin/fixed_size_test" \
    && stage_bin_with_libs "/tmp/opencode/fixed_size_test" \
    && cp -p "/tmp/opencode/fixed_size_test" "$STAGING/usr/bin/fixed_size_test" \
    && cp -p "/tmp/opencode/fixed_size_test" "$ROOT/initrd/fixed_size_test" \
    && echo "[build-fs] fixed_size_test built from source"
fi

# PRIME dma-buf cross-process probe: export a dumb buffer to a dma-buf fd,
# mmap it, fork, re-import in the child and read back the pattern.
# Verifies PRIME_HANDLE_TO_FD, PRIME_FD_TO_HANDLE and dma-buf fd mmap.
if [ -f "$ROOT/initrd/primeprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/primeprobe" "$ROOT/initrd/primeprobe.c" -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/primeprobe" \
    && cp -p "/tmp/opencode/primeprobe" "$STAGING/bin/primeprobe" \
    && stage_bin_with_libs "/tmp/opencode/primeprobe" \
    && cp -p "/tmp/opencode/primeprobe" "$STAGING/usr/bin/primeprobe" \
    && cp -p "/tmp/opencode/primeprobe" "$ROOT/initrd/primeprobe" \
    && echo "[build-fs] primeprobe built from source"
fi


# Gamma GET/SET guest probe.
if [ -f "$ROOT/initrd/gammaprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/gammaprobe" "$ROOT/initrd/gammaprobe.c" -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/gammaprobe" \
    && cp -p "/tmp/opencode/gammaprobe" "$STAGING/bin/gammaprobe" \
    && stage_bin_with_libs "/tmp/opencode/gammaprobe" \
    && cp -p "/tmp/opencode/gammaprobe" "$STAGING/usr/bin/gammaprobe" \
    && cp -p "/tmp/opencode/gammaprobe" "$ROOT/initrd/gammaprobe" \
    && echo "[build-fs] gammaprobe built from source"
fi

# DIRTYFB damage clipping probe.
if [ -f "$ROOT/initrd/damageprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/damageprobe" "$ROOT/initrd/damageprobe.c" -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/damageprobe" \
    && cp -p "/tmp/opencode/damageprobe" "$STAGING/bin/damageprobe" \
    && stage_bin_with_libs "/tmp/opencode/damageprobe" \
    && cp -p "/tmp/opencode/damageprobe" "$STAGING/usr/bin/damageprobe" \
    && cp -p "/tmp/opencode/damageprobe" "$ROOT/initrd/damageprobe" \
    && echo "[build-fs] damageprobe built from source"
fi

# VT activate + KDSETMODE probe.
if [ -f "$ROOT/initrd/vtprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/vtprobe" "$ROOT/initrd/vtprobe.c" -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/vtprobe" \
    && cp -p "/tmp/opencode/vtprobe" "$STAGING/bin/vtprobe" \
    && stage_bin_with_libs "/tmp/opencode/vtprobe" \
    && cp -p "/tmp/opencode/vtprobe" "$STAGING/usr/bin/vtprobe" \
    && cp -p "/tmp/opencode/vtprobe" "$ROOT/initrd/vtprobe" \
    && echo "[build-fs] vtprobe built from source"
fi

# ctxprobe context_init capset verify probe.
if [ -f "$ROOT/initrd/ctxprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/ctxprobe" "$ROOT/initrd/ctxprobe.c" -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/ctxprobe" \
    && cp -p "/tmp/opencode/ctxprobe" "$STAGING/bin/ctxprobe" \
    && stage_bin_with_libs "/tmp/opencode/ctxprobe" \
    && cp -p "/tmp/opencode/ctxprobe" "$STAGING/usr/bin/ctxprobe" \
    && cp -p "/tmp/opencode/ctxprobe" "$ROOT/initrd/ctxprobe" \
    && echo "[build-fs] ctxprobe built from source"
fi

# AF_UNIX abstract-namespace probe (static musl-compatible, built with host gcc).
if [ -f "$ROOT/initrd/abstract_unix.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -O2 -D_GNU_SOURCE -static -o "$ROOT/initrd/abstract_unix" "$ROOT/initrd/abstract_unix.c" 2>/dev/null; then
    chmod +x "$ROOT/initrd/abstract_unix"
    cp -p "$ROOT/initrd/abstract_unix" "$STAGING/usr/bin/abstract_unix" 2>/dev/null || true
    cp -p "$ROOT/initrd/abstract_unix" "$STAGING/abstract_unix" 2>/dev/null || true
    echo "[build-fs] abstract_unix built from source"
  else
    echo "[build-fs] WARNING: could not build abstract_unix" >&2
  fi
fi

# getcpu(2) syscall probe (syscall 309).
if [ -f "$ROOT/initrd/getcpu_probe.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -O2 -D_GNU_SOURCE -static -o "$ROOT/initrd/getcpu_probe" "$ROOT/initrd/getcpu_probe.c" 2>/dev/null; then
    chmod +x "$ROOT/initrd/getcpu_probe"
    cp -p "$ROOT/initrd/getcpu_probe" "$STAGING/usr/bin/getcpu_probe" 2>/dev/null || true
    cp -p "$ROOT/initrd/getcpu_probe" "$STAGING/getcpu_probe" 2>/dev/null || true
    echo "[build-fs] getcpu_probe built from source"
  else
    echo "[build-fs] WARNING: could not build getcpu_probe" >&2
  fi
fi

# usb_storage_probe: USB mass-storage /dev/sda read+write probe.
if [ -f "$ROOT/initrd/usb_storage_probe.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -O2 -D_GNU_SOURCE -static -o "$ROOT/initrd/usb_storage_probe" "$ROOT/initrd/usb_storage_probe.c" 2>/dev/null; then
    chmod +x "$ROOT/initrd/usb_storage_probe"
    cp -p "$ROOT/initrd/usb_storage_probe" "$STAGING/usr/bin/usb_storage_probe" 2>/dev/null || true
    cp -p "$ROOT/initrd/usb_storage_probe" "$STAGING/usb_storage_probe" 2>/dev/null || true
    echo "[build-fs] usb_storage_probe built from source"
  else
    echo "[build-fs] WARNING: could not build usb_storage_probe" >&2
  fi
fi

# msc_hotplug_probe: USB mass-storage /dev/sda read+write probe.
if [ -f "$ROOT/initrd/msc_hotplug_probe.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -O2 -D_GNU_SOURCE -static -o "$ROOT/initrd/msc_hotplug_probe" "$ROOT/initrd/msc_hotplug_probe.c" 2>/dev/null; then
    chmod +x "$ROOT/initrd/msc_hotplug_probe"
    cp -p "$ROOT/initrd/msc_hotplug_probe" "$STAGING/usr/bin/msc_hotplug_probe" 2>/dev/null || true
    cp -p "$ROOT/initrd/msc_hotplug_probe" "$STAGING/msc_hotplug_probe" 2>/dev/null || true
    echo "[build-fs] msc_hotplug_probe built from source"
  else
    echo "[build-fs] WARNING: could not build msc_hotplug_probe" >&2
  fi
fi

# disk_probe: multi-disk /dev, partition table and UUID/PARTUUID mount probe.
if [ -f "$ROOT/initrd/disk_probe.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -O2 -D_GNU_SOURCE -static -o "$ROOT/initrd/disk_probe" "$ROOT/initrd/disk_probe.c" 2>/dev/null; then
    chmod +x "$ROOT/initrd/disk_probe"
    cp -p "$ROOT/initrd/disk_probe" "$STAGING/usr/bin/disk_probe" 2>/dev/null || true
    cp -p "$ROOT/initrd/disk_probe" "$STAGING/disk_probe" 2>/dev/null || true
    echo "[build-fs] disk_probe built from source"
  else
    echo "[build-fs] WARNING: could not build disk_probe" >&2
  fi
fi

# nginx 1.26.3 (built on the host with --without-http_rewrite_module
# --without-pcre --without-http_gzip_module; see handoff.md §1.6).
#
# The access log goes to /dev/ttyS0 so the test harness can assert on the
# status/byte-count markers; daemon off keeps the master in the foreground of
# the serial-attached shell.
if [ -f "$ROOT/initrd/nginx" ]; then
  stage_bin_with_libs "$ROOT/initrd/nginx"
  mkdir -p "$STAGING/etc/nginx/logs" "$STAGING/usr/share/nginx/html"
  # Temp paths live under the nginx root, not /tmp: /tmp is a runtime tmpfs and
  # nginx creates only the leaf directory, so a missing parent fails at startup.
  mkdir -p "$STAGING/usr/share/nginx/tmp/client_body" \
           "$STAGING/usr/share/nginx/tmp/proxy" \
           "$STAGING/usr/share/nginx/tmp/fastcgi" \
           "$STAGING/usr/share/nginx/tmp/uwsgi" \
           "$STAGING/usr/share/nginx/tmp/scgi"
  : > "$STAGING/etc/nginx/logs/error.log"
  cat > "$STAGING/etc/nginx/nginx.conf" <<'NGINX_CONF'
daemon off;
master_process on;
user root;
worker_processes 1;
error_log /dev/ttyS0 notice;
pid /tmp/nginx.pid;
events { worker_connections 64; }
http {
    sendfile on;
    log_format marker '$status $body_bytes_sent $request';
    access_log /dev/ttyS0 marker;
    client_body_temp_path /usr/share/nginx/tmp/client_body;
    proxy_temp_path       /usr/share/nginx/tmp/proxy;
    fastcgi_temp_path     /usr/share/nginx/tmp/fastcgi;
    uwsgi_temp_path       /usr/share/nginx/tmp/uwsgi;
    scgi_temp_path        /usr/share/nginx/tmp/scgi;
    server {
        listen 80;
        root /usr/share/nginx/html;
    }
}
NGINX_CONF
  printf 'HELLO_FROM_NGINX\n' > "$STAGING/usr/share/nginx/html/index.html"
  n=1
  while [ "$n" -le 8 ]; do
    printf 'NGINX_C%s\n' "$n" > "$STAGING/usr/share/nginx/html/c$n.txt"
    n=$((n + 1))
  done
  echo "[build-fs] nginx staged with config and static files"
fi

# POSIX per-process timer probe (syscalls 222-226).
if [ -f "$ROOT/initrd/timer_probe.c" ] && command -v gcc >/dev/null 2>&1; then
  if gcc -O2 -D_GNU_SOURCE -static -o "$ROOT/initrd/timer_probe" "$ROOT/initrd/timer_probe.c" 2>/dev/null; then
    chmod +x "$ROOT/initrd/timer_probe"
    cp -p "$ROOT/initrd/timer_probe" "$STAGING/usr/bin/timer_probe" 2>/dev/null || true
    cp -p "$ROOT/initrd/timer_probe" "$STAGING/timer_probe" 2>/dev/null || true
    echo "[build-fs] timer_probe built from source"
  else
    echo "[build-fs] WARNING: could not build timer_probe" >&2
  fi
fi

# Three small probes below share one build/stage shape: compile static,
# stage at /usr/bin/<name> and /<name>.
# webkit_mini: WebKitGTK launcher -- DYNAMIC on purpose (WebKit ships no
# static libs), so it cannot go through the static probe loop below.
# Runs on the mywima Wayland session; see artifacts/ports/WEBKIT-MINI-IMPL.md.
# gtk_mini: minimal GTK3 window client (dynamic, like webkit_mini).
if [ -f "$ROOT/initrd/gtk_mini.c" ] && command -v gcc >/dev/null 2>&1 \
   && pkg-config --exists gtk+-3.0 2>/dev/null; then
  if gcc -O2 -o /tmp/opencode/gtk_mini "$ROOT/initrd/gtk_mini.c" \
       $(pkg-config --cflags --libs gtk+-3.0) 2>/dev/null; then
    chmod +x /tmp/opencode/gtk_mini
    cp -p /tmp/opencode/gtk_mini "$ROOT/initrd/gtk_mini"
    cp -p /tmp/opencode/gtk_mini "$STAGING/usr/bin/gtk_mini"
    cp -p /tmp/opencode/gtk_mini "$STAGING/gtk_mini"
    stage_bin_with_libs /tmp/opencode/gtk_mini
    echo "[build-fs] gtk_mini built from source (host gcc, dynamic)"
  else
    echo "[build-fs] WARNING: could not build gtk_mini" >&2
  fi
fi
if [ -f "$ROOT/initrd/webkit_mini.c" ] && command -v gcc >/dev/null 2>&1 \
   && pkg-config --exists webkit2gtk-4.1 gtk+-3.0 2>/dev/null; then
  if gcc -O2 -o /tmp/opencode/webkit_mini "$ROOT/initrd/webkit_mini.c" \
       $(pkg-config --cflags --libs webkit2gtk-4.1 gtk+-3.0) 2>/dev/null; then
    chmod +x /tmp/opencode/webkit_mini
    cp -p /tmp/opencode/webkit_mini "$ROOT/initrd/webkit_mini"
    cp -p /tmp/opencode/webkit_mini "$STAGING/usr/bin/webkit_mini"
    cp -p /tmp/opencode/webkit_mini "$STAGING/webkit_mini"
    stage_bin_with_libs /tmp/opencode/webkit_mini
    echo "[build-fs] webkit_mini built from source (host gcc, dynamic)"
  else
    echo "[build-fs] WARNING: could not build webkit_mini" >&2
  fi
fi
# Desktop workflow GTK clients: lightweight file manager and text editor.
for dapp in fm_mini edit_mini; do
  if [ -f "$ROOT/initrd/$dapp.c" ] && command -v gcc >/dev/null 2>&1 \
     && pkg-config --exists gtk+-3.0 2>/dev/null; then
    if gcc -O2 -o "/tmp/opencode/$dapp" "$ROOT/initrd/$dapp.c" \
         $(pkg-config --cflags --libs gtk+-3.0) 2>/dev/null; then
      chmod +x "/tmp/opencode/$dapp"
      cp -p "/tmp/opencode/$dapp" "$ROOT/initrd/$dapp"
      cp -p "/tmp/opencode/$dapp" "$STAGING/usr/bin/$dapp"
      cp -p "/tmp/opencode/$dapp" "$STAGING/$dapp"
      stage_bin_with_libs "/tmp/opencode/$dapp"
      echo "[build-fs] $dapp built from source (host gcc, dynamic)"
    else
      echo "[build-fs] WARNING: could not build $dapp" >&2
    fi
  fi
done
for probe in ltp_mmap ltp_mremap ltp_mprotect ltp_sem ltp_preadv2 ltp_msgshm ltp_memadv ltp_futex ltp_pipe ltp_epoll ltp_eventfd ltp_fcntl ltp_mq ltp_signal ltp_proc ltp_time ltp_fs ltp_socket ltp_cred mq_probe v2shoot_probe cloexec_probe exec_cloexec_probe wait_status_probe abi_probe sendfile_probe sigsuspend_probe unix2conn_probe pid1_reap_probe seccomp_probe inotify_storm_probe inotify_probe vdso_probe bwrap_stage_probe bwrap_accept firefox_headless io_uring_probe cgroup_probe oom_probe oom_stress_probe swap_probe oom_swap_probe landlock_probe fdatasync_probe proc_sys_probe gfxtest_probe demand_probe mmap_probe mseal_probe cachestat_probe proc_madvise_probe vmstress_probe pty_probe niri_probe ferrite_probe niri_support_probe correctness_probe fuzz_probe ptrace_probe signalfd_probe clone3_probe mountapi_test login_kms_probe fbdev_probe reboot_magic_probe input_ts_probe fifo_probe hda_probe uaudio_probe ipv6_probe camera_probe vfat_probe regs_canary disk_probe wifi_probe coh_probe coh_lifetime_probe dlchurn_probe pipe_raw_probe mmap_fixed_probe bwrap_sec_probe tmpfs_ts_probe sync_range_probe xattr_probe core_probe singlestep_probe tcp_keepalive_probe spec_sig_probe spec_misc_probe spec_time_probe eventfd_poll_probe signalfd_poll_probe exe_probe xul_probe fbcap; do
  # (shebang_probe.sh staged separately below)
  if [ -f "$ROOT/initrd/$probe.c" ] && command -v gcc >/dev/null 2>&1; then
    if gcc -O2 -D_GNU_SOURCE -pthread -static -o "$ROOT/initrd/$probe" "$ROOT/initrd/$probe.c" 2>/dev/null; then
      chmod +x "$ROOT/initrd/$probe"
      cp -p "$ROOT/initrd/$probe" "$STAGING/usr/bin/$probe" 2>/dev/null || true
      cp -p "$ROOT/initrd/$probe" "$STAGING/$probe" 2>/dev/null || true
      echo "[build-fs] $probe built from source"
    else
      echo "[build-fs] WARNING: could not build $probe" >&2
    fi
  fi
done

# Shebang (binfmt_script) probe: plain script, no compile step.
if [ -f "$ROOT/initrd/shebang_probe.sh" ]; then
  cp -p "$ROOT/initrd/shebang_probe.sh" "$STAGING/usr/bin/shebang_probe.sh" && chmod +x "$STAGING/usr/bin/shebang_probe.sh"
  echo "[build-fs] shebang_probe.sh staged"
fi

# ALSA core probe: dynamic link (no static libasound on the host),
# library closure staged like atomicprobe below.
if [ -f "$ROOT/initrd/alsa_core_probe.c" ]; then
  gcc -O2 -o "/tmp/opencode/alsa_core_probe" "$ROOT/initrd/alsa_core_probe.c" -lasound -lm 2>/dev/null \
    && chmod +x "/tmp/opencode/alsa_core_probe" \
    && cp -p "/tmp/opencode/alsa_core_probe" "$STAGING/usr/bin/alsa_core_probe" \
    && stage_bin_with_libs "/tmp/opencode/alsa_core_probe" \
    && cp -p "/tmp/opencode/alsa_core_probe" "$ROOT/initrd/alsa_core_probe" \
    && echo "[build-fs] alsa_core_probe built from source"
fi

# sync_file probe: raw DRM ioctls only, no extra libraries.
if [ -f "$ROOT/initrd/syncfile_probe.c" ]; then
  gcc -O2 -o "/tmp/opencode/syncfile_probe" "$ROOT/initrd/syncfile_probe.c" 2>/dev/null \
    && chmod +x "/tmp/opencode/syncfile_probe" \
    && cp -p "/tmp/opencode/syncfile_probe" "$STAGING/usr/bin/syncfile_probe" \
    && cp -p "/tmp/opencode/syncfile_probe" "$ROOT/initrd/syncfile_probe" \
    && echo "[build-fs] syncfile_probe built from source"
fi

# Atomic modeset + page flip + event guest probe.
# Verifies TEST_ONLY no-op, real commit applies fb, and flip-complete event
# drains with matching user_data.
if [ -f "$ROOT/initrd/input_r4_probe.c" ]; then
  gcc -O2 -static -o "$ROOT/initrd/input_r4_probe" "$ROOT/initrd/input_r4_probe.c" 2>/dev/null \
    && chmod +x "$ROOT/initrd/input_r4_probe" \
    && cp -p "$ROOT/initrd/input_r4_probe" "$STAGING/usr/bin/input_r4_probe" \
    && cp -p "$ROOT/initrd/input_r4_probe" "$STAGING/bin/input_r4_probe" \
    && echo "[build-fs] input_r4_probe built from source"
fi

if [ -f "$ROOT/initrd/epoll_nest.c" ]; then
  gcc -O2 -static -o "$ROOT/initrd/epoll_nest" "$ROOT/initrd/epoll_nest.c" 2>/dev/null \
    && chmod +x "$ROOT/initrd/epoll_nest" \
    && cp -p "$ROOT/initrd/epoll_nest" "$STAGING/usr/bin/epoll_nest" \
    && cp -p "$ROOT/initrd/epoll_nest" "$STAGING/bin/epoll_nest" \
    && echo "[build-fs] epoll_nest built from source"
fi

if [ -f "$ROOT/initrd/filecheck.c" ]; then
  gcc -O2 -static -o "$ROOT/initrd/filecheck" "$ROOT/initrd/filecheck.c" 2>/dev/null \
    && chmod +x "$ROOT/initrd/filecheck" \
    && cp -p "$ROOT/initrd/filecheck" "$STAGING/usr/bin/filecheck" \
    && cp -p "$ROOT/initrd/filecheck" "$STAGING/bin/filecheck" \
    && echo "[build-fs] filecheck built from source"
fi

if [ -f "$ROOT/initrd/atomicprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/atomicprobe" "$ROOT/initrd/atomicprobe.c" -lrt 2>/dev/null \
    && chmod +x "/tmp/opencode/atomicprobe" \
    && cp -p "/tmp/opencode/atomicprobe" "$STAGING/bin/atomicprobe" \
    && stage_bin_with_libs "/tmp/opencode/atomicprobe" \
    && cp -p "/tmp/opencode/atomicprobe" "$STAGING/usr/bin/atomicprobe" \
    && cp -p "/tmp/opencode/atomicprobe" "$ROOT/initrd/atomicprobe" \
    && echo "[build-fs] atomicprobe built from source"
fi

# Property GET + propblob round-trip guest probe.
# Verifies MODE_GETPROPERTY returns expected properties and
# CREATEPROPBLOB/GETPROPBLOB/DESTROYPROPBLOB round-trip correctly.
if [ -f "$ROOT/initrd/propblobprobe.c" ]; then
  gcc -O2 -o "/tmp/opencode/propblobprobe" "$ROOT/initrd/propblobprobe.c" 2>/dev/null \
    && chmod +x "/tmp/opencode/propblobprobe" \
    && cp -p "/tmp/opencode/propblobprobe" "$STAGING/bin/propblobprobe" \
    && stage_bin_with_libs "/tmp/opencode/propblobprobe" \
    && cp -p "/tmp/opencode/propblobprobe" "$STAGING/usr/bin/propblobprobe" \
    && cp -p "/tmp/opencode/propblobprobe" "$ROOT/initrd/propblobprobe" \
    && echo "[build-fs] propblobprobe built from source"
fi

if [ -f /tmp/opencode/vidtest.rgb32 ]; then
  cp -p /tmp/opencode/vidtest.rgb32 "$STAGING/vidtest.rgb32"
fi
if [ ! -f "$ROOT/clip.rgb32" ] && [ -f "$ROOT/video.mp4" ] && command -v ffmpeg >/dev/null 2>&1; then
  ffmpeg -y -v error -ss 0 -t 10 -i "$ROOT/video.mp4" \
    -vf scale=320:200,fps=30 -f rawvideo -pix_fmt rgb32 "$ROOT/clip.rgb32" \
    -ar 44100 -ac 2 -f s16le "$ROOT/clip.pcm" \
    && echo "[build-fs] test clip extracted"
fi
for f in clip.rgb32 clip.pcm vidtest.rgb32; do
  if [ -f "$ROOT/$f" ]; then
    cp -p "$ROOT/$f" "$STAGING/$f"
  elif [ -f /tmp/opencode/$f ]; then
    cp -p /tmp/opencode/$f "$STAGING/$f"
  fi
done

# Libinput and glvnd data files and udev seat metadata
if [ -d /usr/share/libinput ]; then
    mkdir -p "$STAGING"/usr/share
    cp -r /usr/share/libinput "$STAGING"/usr/share/
fi
if [ -d /usr/share/glvnd ]; then
    mkdir -p "$STAGING"/usr/share
    cp -r /usr/share/glvnd "$STAGING"/usr/share/
    # In DragOS virtual guest, remove nvidia proprietary JSON so libglvnd only probes mesa
    rm -f "$STAGING"/usr/share/glvnd/egl_vendor.d/*nvidia*.json 2>/dev/null || true
fi
# XKB keymap config (xkeyboard-config-2) - required by libxkbcommon
if [ -d /usr/share/xkeyboard-config-2 ]; then
    mkdir -p "$STAGING"/usr/share
    cp -r /usr/share/xkeyboard-config-2 "$STAGING"/usr/share/
fi
if [ -d /usr/share/X11/xkb ]; then
# Terminfo database (required by tmux, ncurses apps)
if [ -d /usr/share/terminfo ]; then
    mkdir -p "$STAGING"/usr/share/terminfo
    # Copy essential terminfo entries for tmux: screen, screen-256color, xterm, xterm-256color, linux, vt100
    for dir in a b c d e f g h i j k l m n o p q r s t u v w x y z 0 1 2 3 4 5 6 7 8 9; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
    # Also copy uppercase directories
    for dir in A B C D E F G H I J K L M N O P Q R S T U V W X Y Z; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
fi
# termcap (legacy, some apps still use it)
if [ -f /etc/termcap ]; then
    cp -p /etc/termcap "$STAGING"/etc/termcap 2>/dev/null || true
fi
    mkdir -p "$STAGING"/usr/share/X11
# Terminfo database (required by tmux, ncurses apps)
if [ -d /usr/share/terminfo ]; then
    mkdir -p "$STAGING"/usr/share/terminfo
    # Copy essential terminfo entries for tmux: screen, screen-256color, xterm, xterm-256color, linux, vt100
    for dir in a b c d e f g h i j k l m n o p q r s t u v w x y z 0 1 2 3 4 5 6 7 8 9; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
    # Also copy uppercase directories
    for dir in A B C D E F G H I J K L M N O P Q R S T U V W X Y Z; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
fi
# termcap (legacy, some apps still use it)
if [ -f /etc/termcap ]; then
    cp -p /etc/termcap "$STAGING"/etc/termcap 2>/dev/null || true
fi
    cp -r /usr/share/X11/xkb "$STAGING"/usr/share/X11/
# Terminfo database (required by tmux, ncurses apps)
if [ -d /usr/share/terminfo ]; then
    mkdir -p "$STAGING"/usr/share/terminfo
    # Copy essential terminfo entries for tmux: screen, screen-256color, xterm, xterm-256color, linux, vt100
    for dir in a b c d e f g h i j k l m n o p q r s t u v w x y z 0 1 2 3 4 5 6 7 8 9; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
    # Also copy uppercase directories
    for dir in A B C D E F G H I J K L M N O P Q R S T U V W X Y Z; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
fi
# termcap (legacy, some apps still use it)
if [ -f /etc/termcap ]; then
    cp -p /etc/termcap "$STAGING"/etc/termcap 2>/dev/null || true
fi
fi
# Terminfo database (required by tmux, ncurses apps)
if [ -d /usr/share/terminfo ]; then
    mkdir -p "$STAGING"/usr/share/terminfo
    # Copy essential terminfo entries for tmux: screen, screen-256color, xterm, xterm-256color, linux, vt100
    for dir in a b c d e f g h i j k l m n o p q r s t u v w x y z 0 1 2 3 4 5 6 7 8 9; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
    # Also copy uppercase directories
    for dir in A B C D E F G H I J K L M N O P Q R S T U V W X Y Z; do
        [ -d /usr/share/terminfo/$dir ] && cp -r /usr/share/terminfo/$dir "$STAGING"/usr/share/terminfo/ 2>/dev/null || true
    done
fi
# termcap (legacy, some apps still use it)
if [ -f /etc/termcap ]; then
    cp -p /etc/termcap "$STAGING"/etc/termcap 2>/dev/null || true
fi
# Cursor themes (X11/xcursor) - required for compositor cursor rendering
if [ -d /usr/share/icons ]; then
    mkdir -p "$STAGING"/usr/share/icons/default/cursors
    mkdir -p "$STAGING"/usr/share/icons/Adwaita/cursors
    mkdir -p "$STAGING"/usr/share/icons/default
    if [ -f /usr/share/icons/default/index.theme ] && [ -s /usr/share/icons/default/index.theme ]; then
        cp -p /usr/share/icons/default/index.theme "$STAGING"/usr/share/icons/default/
    else
        printf "[Icon Theme]\nInherits=Adwaita\n" > "$STAGING"/usr/share/icons/default/index.theme
    fi
    [ -f /usr/share/icons/Adwaita/index.theme ] && cp -p /usr/share/icons/Adwaita/index.theme "$STAGING"/usr/share/icons/Adwaita/
    if [ -d /usr/share/icons/Adwaita/cursors ]; then
        cp -L /usr/share/icons/Adwaita/cursors/* "$STAGING"/usr/share/icons/Adwaita/cursors/ 2>/dev/null || true
        cp -L /usr/share/icons/Adwaita/cursors/* "$STAGING"/usr/share/icons/default/cursors/ 2>/dev/null || true
    fi
fi
rm -rf "$STAGING"/run/udev

# Firmware binaries
[ -f /home/jyash8/Projects/drag_os/initrd/lib/firmware/amdgpu/navi10_pfp.bin ] && cp -p /home/jyash8/Projects/drag_os/initrd/lib/firmware/amdgpu/navi10_pfp.bin "$STAGING"/lib/firmware/amdgpu/
[ -f /home/jyash8/Projects/drag_os/initrd/lib/firmware/i915/kbl_dmc_ver1_04.bin ] && cp -p /home/jyash8/Projects/drag_os/initrd/lib/firmware/i915/kbl_dmc_ver1_04.bin "$STAGING"/lib/firmware/i915/

# Core user-space utilities into /bin
if [ -f /home/jyash8/Projects/drag_os/initrd/bash ]; then
  cp -p /home/jyash8/Projects/drag_os/initrd/bash "$STAGING"/bin/sh
  mkdir -p "$STAGING"/usr/bin
  cp -p /home/jyash8/Projects/drag_os/initrd/bash "$STAGING"/bin/bash
  cp -p /home/jyash8/Projects/drag_os/initrd/bash "$STAGING"/usr/bin/bash
elif [ -f /home/jyash8/Projects/drag_os/initrd/sh ]; then
  cp -p /home/jyash8/Projects/drag_os/initrd/sh "$STAGING"/bin/sh
fi
if [ -f /home/jyash8/Projects/drag_os/initrd/sh ]; then
  cp -p /home/jyash8/Projects/drag_os/initrd/sh "$STAGING"/bin/dash
fi
[ -f /home/jyash8/Projects/drag_os/initrd/bin/ls ] && cp -p /home/jyash8/Projects/drag_os/initrd/bin/ls "$STAGING"/bin/ls
[ -f /home/jyash8/Projects/drag_os/initrd/bin/cat ] && cp -p /home/jyash8/Projects/drag_os/initrd/bin/cat "$STAGING"/bin/cat
[ -f /home/jyash8/Projects/drag_os/initrd/reboot ] && cp -p /home/jyash8/Projects/drag_os/initrd/reboot "$STAGING"/bin/reboot
[ -f /home/jyash8/Projects/drag_os/initrd/poweroff ] && cp -p /home/jyash8/Projects/drag_os/initrd/poweroff "$STAGING"/bin/poweroff
BUSYBOX="$ROOT/vendor/busybox-1.36.1/busybox"
if [ -f "$BUSYBOX" ]; then
  # Copy busybox once per applet name so multi-call invocation works
  # (busybox dispatches on argv[0]). Network applets are needed to bring
  # up eth0 under QEMU user-mode networking (DHCP) so curl/wget/ssh work.
  for applet in busybox mount mkdir umount ip udhcpc ifconfig route; do
    cp -p "$BUSYBOX" "$STAGING"/bin/$applet
    chmod +x "$STAGING"/bin/$applet
  done
# SSH daemon and client utilities

if [ -f /usr/sbin/sshd ]; then

  mkdir -p "$STAGING"/usr/sbin

  cp -p /usr/sbin/sshd "$STAGING"/usr/sbin/

  chmod +x "$STAGING"/usr/sbin/sshd

fi

if [ -f /usr/bin/ssh ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/ssh "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/ssh

fi

if [ -f /usr/bin/ssh-keygen ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/ssh-keygen "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/ssh-keygen

fi

if [ -f /usr/bin/scp ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/scp "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/scp

fi

if [ -f /usr/bin/sftp ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/sftp "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/sftp

fi

fi

if [ -f /usr/bin/ssh-keygen ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/ssh-keygen "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/ssh-keygen

fi

if [ -f /usr/bin/scp ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/scp "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/scp

fi

if [ -f /usr/bin/sftp ]; then

  mkdir -p "$STAGING"/usr/bin

  cp -p /usr/bin/sftp "$STAGING"/usr/bin/

  chmod +x "$STAGING"/usr/bin/sftp
mkdir -p "$STAGING"/usr/local/sbin
mkdir -p "$STAGING"/usr/local/bin

fi


if [ -f /tmp/socktest ]; then
  cp -p /tmp/socktest "$STAGING"/bin/socktest 2>/dev/null || true
  chmod +x "$STAGING"/bin/socktest 2>/dev/null || true
fi
if [ -f /tmp/inputtest ]; then
  cp -p /tmp/inputtest "$STAGING"/bin/inputtest 2>/dev/null || true
  chmod +x "$STAGING"/bin/inputtest 2>/dev/null || true
fi
# Standard tests and demo utilities into /usr/bin
for b in hello test_musl fork_test clone_test dso_test drm_test flip_test fbtest test_write doom sig_test cpptest cppthread loop_test mmap_test eventfd_test epoll_test timerfd_test mprotect_fault_test fpu_concurrency_test efault_security_test wm test_tokio drm_event_test drm_cursor_test input_test libevdev_test libinput_test vfstest epoll_input_test ext4test privdrop netprobe dnstest dnsprobe2 inotify_probe nbprobe leakprobe virglprobe gbmprobe gbmscanout gbm_test_guest mesarepro ptyprobe pcm_test usb_storage_probe msc_hotplug_probe disk_probe tmux mounttest mntns_test mountapi_test bwrap_test ptrace_test signalfd_probe clone3_probe fbdev_probe reboot_magic_probe input_ts_probe fifo_probe hda_probe; do
    if [ -f "/home/jyash8/Projects/drag_os/initrd/$b" ]; then
        cp -p "/home/jyash8/Projects/drag_os/initrd/$b" "$STAGING/usr/bin/$b"
        # Root compatibility alias
        cp -p "/home/jyash8/Projects/drag_os/initrd/$b" "$STAGING/$b"
    fi
done

# Doom WAD data file
if [ -f /home/jyash8/Projects/drag_os/initrd/doom1.wad ]; then
    cp -p /home/jyash8/Projects/drag_os/initrd/doom1.wad "$STAGING"/doom1.wad
fi

# Dynamic C++ and Threading test binaries from /tmp if built there
if [ -f /tmp/cpptest ] && [ ! -f /home/jyash8/Projects/drag_os/initrd/cpptest ]; then
    cp -p /tmp/cpptest "$STAGING"/usr/bin/cpptest
    cp -p /tmp/cpptest "$STAGING"/cpptest
fi
if [ -f /tmp/cppthread ] && [ ! -f /home/jyash8/Projects/drag_os/initrd/cppthread ]; then
    cp -p /tmp/cppthread "$STAGING"/usr/bin/cppthread
    cp -p /tmp/cppthread "$STAGING"/cppthread
fi

# Firefox browser (official tarball extracted to /tmp/opencode/firefox_extract
# or artifacts/firefox_extract; a firefox-*.tar.* in artifacts or /tmp/opencode
# is extracted when needed; self-contained tree under usr/lib/firefox + system
# libs via ldd closure).
FIREFOX_EXTRACT=/tmp/opencode/firefox_extract
if [ ! -f "$FIREFOX_EXTRACT/firefox-bin" ] && [ -f "$ROOT/artifacts/firefox_extract/firefox-bin" ]; then
    FIREFOX_EXTRACT="$ROOT/artifacts/firefox_extract"
fi
if [ ! -f "$FIREFOX_EXTRACT/firefox-bin" ]; then
    for _fftar in /tmp/opencode/firefox-*.tar.xz /tmp/opencode/firefox-*.tar.bz2 /tmp/opencode/firefox-*.tar.gz \
                 "$ROOT"/artifacts/firefox-*.tar.xz "$ROOT"/artifacts/firefox-*.tar.bz2 "$ROOT"/artifacts/firefox-*.tar.gz; do
        if [ -f "$_fftar" ]; then
            mkdir -p "$FIREFOX_EXTRACT"
            tar -xf "$_fftar" -C "$FIREFOX_EXTRACT" --strip-components=1 2>/dev/null && break || true
        fi
    done
fi
if [ -f "$FIREFOX_EXTRACT/firefox-bin" ]; then
    mkdir -p "$STAGING/usr/bin" "$STAGING/usr/lib/firefox"
    cp -a "$FIREFOX_EXTRACT"/. "$STAGING/usr/lib/firefox/"
    # Symlink (not a shell wrapper: shebang script exec hangs in the
    # guest shell; ld.so $ORIGIN follows the link to the real dir).
    ln -sf ../lib/firefox/firefox-bin "$STAGING/usr/bin/firefox"
    chmod +x "$STAGING/usr/lib/firefox/firefox-bin"
    stage_bin_with_libs "$FIREFOX_EXTRACT/firefox-bin"
    # libmozsandbox is dlopen'd at runtime (not in firefox-bin's ldd
    # closure): without its deps (librt.so.1 et al.) XPCOM glue load
    # fails with "Couldn't load XPCOM" before any window appears.
    stage_bin_with_libs "$STAGING/usr/lib/firefox/libmozsandbox.so"
    # librt.so.1 was injected directly into disk.img before; copy it
    # explicitly at the guest path (host multiarch location included).
    for _librt in /usr/lib/librt.so.1 /lib/x86_64-linux-gnu/librt.so.1 /usr/lib/x86_64-linux-gnu/librt.so.1; do
        if [ -f "$_librt" ]; then
            cp -L "$_librt" "$STAGING/usr/lib/librt.so.1" 2>/dev/null || true
            cp -L "$_librt" "$STAGING/lib/librt.so.1" 2>/dev/null || true
            break
        fi
    done
    ln -sf usr/lib/firefox/firefox-bin "$STAGING/firefox"
    # libxul.so is dlopen'd by the stub at runtime: its closure (gtk3,
    # atk, epoxy, X11, ...) is not in firefox-bin's ldd output. Stage
    # it explicitly (closure only, not another copy of libxul itself).
    for lib in $(ldd "$FIREFOX_EXTRACT/libxul.so" 2>/dev/null | grep -o '/[^ ]*'); do
        if [ -f "$lib" ]; then cp -L "$lib" "$STAGING/usr/lib/$(basename "$lib")" 2>/dev/null || true; fi
    done
    # GLib TLS backend + CA bundle (HTTPS clients; Epiphany's filter
    # downloads already proved the guest otherwise has no TLS).
    # GIO dlopens TLS backends from libgio's compiled-in module dir
    # (/usr/lib/gio/modules for the host libgio staged flat into the
    # guest), so the module must land at that exact guest path; a flat
    # /usr/lib copy is never scanned. Host location differs by distro
    # (Arch: /usr/lib/gio/modules, Debian/Ubuntu multiarch:
    # /usr/lib/x86_64-linux-gnu/gio/modules). Fail-soft: a host without
    # glib-networking skips with a warning naming the package instead
    # of silently shipping a guest with no TLS backend (the disk.img
    # sync for this dir is next to the gbm/dri syncs below).
    GIO_GNUTLS=""
    for _cand in /usr/lib/gio/modules/libgiognutls.so \
                 /usr/lib/x86_64-linux-gnu/gio/modules/libgiognutls.so; do
        if [ -f "$_cand" ]; then GIO_GNUTLS="$_cand"; break; fi
    done
    if [ -n "$GIO_GNUTLS" ]; then
        mkdir -p "$STAGING/usr/lib/gio/modules"
        cp -p "$GIO_GNUTLS" "$STAGING/usr/lib/gio/modules/"
        for lib in $(ldd "$GIO_GNUTLS" 2>/dev/null | grep -o '/[^ ]*'); do
            if [ -f "$lib" ]; then cp -L "$lib" "$STAGING/usr/lib/$(basename "$lib")" 2>/dev/null || true; fi
        done
        echo "[build-fs] GLib TLS backend staged: $GIO_GNUTLS -> /usr/lib/gio/modules/libgiognutls.so (+ ldd closure in /usr/lib)"
    else
        echo "[build-fs] WARNING: libgiognutls.so not found on host - guest will have no GIO TLS backend (\"TLS support is not available\"). Install glib-networking (Arch: pacman -S glib-networking; Debian/Ubuntu: apt install glib-networking)." >&2
    fi
    if [ -f /etc/ssl/certs/ca-certificates.crt ]; then
        rm -rf "$STAGING/etc/ssl/certs"
        mkdir -p "$STAGING/etc/ssl/certs"
        cp -p /etc/ssl/certs/ca-certificates.crt "$STAGING/etc/ssl/certs/"
    fi
    # Desktop gschemas (also used by GTK clients generally).
    mkdir -p "$STAGING/usr/share/glib-2.0/schemas"
    if [ -d /usr/share/glib-2.0/schemas ]; then
        cp -p /usr/share/glib-2.0/schemas/org.gnome.desktop.*.gschema.xml \
              /usr/share/glib-2.0/schemas/org.gnome.desktop.enums.xml \
              "$STAGING"/usr/share/glib-2.0/schemas/ 2>/dev/null || true
    fi
    if command -v glib-compile-schemas >/dev/null 2>&1; then
        glib-compile-schemas "$STAGING"/usr/share/glib-2.0/schemas 2>/dev/null || true
    fi
    echo "[build-fs] firefox staged in /usr/lib/firefox"
else
    echo "[build-fs] WARNING: firefox_extract missing — firefox will NOT be staged (35-firefox unit will fail at exec)" >&2
fi

# Root compatibility symlinks/copies
cp -p "$STAGING"/bin/sh "$STAGING"/sh
[ -f "$STAGING"/bin/ls ] && cp -p "$STAGING"/bin/ls "$STAGING"/ls
[ -f "$STAGING"/bin/cat ] && cp -p "$STAGING"/bin/cat "$STAGING"/cat
[ -f /home/jyash8/Projects/drag_os/initrd/hello.txt ] && cp -p /home/jyash8/Projects/drag_os/initrd/hello.txt "$STAGING"/hello.txt

# ── Base userland: GNU coreutils + essential text tools ───────────────
# Staged from the host so the guest has the standard tool set (grep and
# friends were missing, which silently broke test pipelines that pipe
# through them). Each tool lands once in /usr/bin (already on PATH).
for u in arch b2sum base32 base64 basename basenc cat chgrp chmod chown \
         cksum comm cp csplit cut date dd df dir dircolors dirname du echo \
         env expand expr factor false fmt fold groups head hostid id install \
         join link ln logname ls md5sum mkdir mkfifo mknod mktime mv nice nl \
         nohup nproc numfmt od paste pathchk pr printenv printf ptx pwd \
         readlink realpath rm rmdir seq sha1sum sha224sum sha256sum \
         sha384sum sha512sum shred shuf sleep sort split stat stdbuf stty \
         sum sync tac tail tee test timeout touch tr true truncate tsort \
         tty uname unexpand uniq unlink uptime users vdir wc who whoami yes \
         grep sed awk gawk find xargs diff cmp file which; do
    src=$(command -v "$u" 2>/dev/null) || continue
    [ -f "$src" ] || continue
    [ -e "$STAGING/usr/bin/$u" ] && continue
    cp -L "$src" "$STAGING/usr/bin/$u" 2>/dev/null && chmod +x "$STAGING/usr/bin/$u"
done

# ── Shared-library closure ────────────────────────────────────────────
# Whatever was staged must be runnable: for every staged ELF, copy the
# shared libraries ldd resolves that are not staged yet, repeating until
# the set is closed (transitive dependencies included). This is what
# keeps "the binary is there but a .so is not" from happening silently.
for _round in 1 2 3 4 5; do
    added=0
    while IFS= read -r -d '' f; do
        magic=$(od -An -N4 -tx1 "$f" 2>/dev/null | tr -d ' \n')
        [ "$magic" = "7f454c46" ] || continue
        while IFS= read -r lib; do
            case "$lib" in /*) ;; *) continue ;; esac
            [ -f "$lib" ] || continue
            base=$(basename "$lib")
            case "$base" in ld-linux*|linux-vdso*|ld64*) continue ;; esac
            [ -e "$STAGING/lib/$base" ] && continue
            [ -e "$STAGING/lib64/$base" ] && continue
            cp -L "$lib" "$STAGING/lib/$base" && added=$((added + 1))
        done < <(ldd "$f" 2>/dev/null | awk '$2 == "=>" && $3 ~ /^\// { print $3 } /^\// { print $1 }')
    done < <(find "$STAGING/bin" "$STAGING/sbin" "$STAGING/usr/bin" "$STAGING/usr/lib" "$STAGING/lib" -type f -print0 2>/dev/null)
    [ "$added" -eq 0 ] && break
done
echo "[build-fs] library closure complete"

# Build differential manifest (content hash per staged file) before packaging,
# so the tar cache below can compare against it.
MANIFEST="$ROOT/.build-fs.manifest"
MANIFEST_OLD="$ROOT/.build-fs.manifest.old"
if [ -f "$MANIFEST" ]; then cp "$MANIFEST" "$MANIFEST_OLD"; else rm -f "$MANIFEST_OLD"; touch "$MANIFEST_OLD"; fi
find "$STAGING" -type f -print0 | xargs -0 -r sha256sum 2>/dev/null | while read -r h pp; do
    rel="${pp#$STAGING/}"
    case "$rel" in etc/ssh/ssh_host_*|root/Pictures/Wallpapers/*|proc/*|dev/*|sys/*) continue ;; esac
    sz=$(stat -c '%s' "$pp" 2>/dev/null || echo 0)
    printf '%s\t%s\t%s\n' "$rel" "$sz" "$h"
done | LC_ALL=C sort > "$ROOT/.build-fs.manifest.new"

# Package as TAR initrd (bootloader loads esp/efi/boot/initrd.tar)
mkdir -p /home/jyash8/Projects/drag_os/esp/efi/boot
rm -f /home/jyash8/Projects/drag_os/esp/efi/boot/initrd.tar
if [ -f "$ROOT/disk.img" ]; then
    TMP_INITRD=$(mktemp -d)
    mkdir -p "$TMP_INITRD"/bin "$TMP_INITRD"/root/Pictures/Wallpapers "$TMP_INITRD"/root/.config/mywima
    mkdir -p "$TMP_INITRD"/usr/lib/gbm "$TMP_INITRD"/usr/lib/dri
    mkdir -p "$TMP_INITRD"/lib "$TMP_INITRD"/usr/lib
    cp -p "$STAGING"/bin/sh "$TMP_INITRD"/bin/ 2>/dev/null || true
    cp -p "$STAGING"/usr/bin/tmux "$TMP_INITRD"/usr/bin/tmux 2>/dev/null || true
    cp -p "$STAGING"/usr/bin/tmux "$TMP_INITRD"/tmux 2>/dev/null || true
    cp -p "$STAGING"/usr/bin/flip_test "$TMP_INITRD"/usr/bin/flip_test 2>/dev/null || true
    cp -p "$STAGING"/usr/bin/flip_test "$TMP_INITRD"/flip_test 2>/dev/null || true
    cp -p "$STAGING"/bin/init.sh "$TMP_INITRD"/bin/ 2>/dev/null || true
     ln -sf /bin/init.sh "$TMP_INITRD"/init
     mkdir -p "$TMP_INITRD"/etc/draginit
    mkdir -p "$TMP_INITRD"/etc "$TMP_INITRD"/root
    mkdir -p "$TMP_INITRD"/usr/lib/locale
    cp -p "$STAGING"/usr/lib/locale/locale-archive "$TMP_INITRD"/usr/lib/locale/ 2>/dev/null || true
    cp -p "$STAGING"/etc/drirc "$TMP_INITRD"/etc/drirc 2>/dev/null || true
    cp -p "$STAGING"/root/.drirc "$TMP_INITRD"/root/.drirc 2>/dev/null || true
    # GBM/DRI libraries remain on disk.img
    # cp -r "$STAGING"/usr/lib/gbm/* "$TMP_INITRD"/usr/lib/gbm/ 2>/dev/null || true
    # cp -r "$STAGING"/usr/lib/dri/* "$TMP_INITRD"/usr/lib/dri/ 2>/dev/null || true
    # # Dependencies for swrast_dri.so (libgbm, libgallium, libLLVM, libSPIRV-Tools, libzstd)
    # cp -p "$STAGING"/lib/libgbm*.so* "$TMP_INITRD"/lib/ 2>/dev/null || true
    # cp -p "$STAGING"/lib/libgallium-*.so "$TMP_INITRD"/lib/ 2>/dev/null || true
    # cp -p "$STAGING"/lib/libLLVM*.so* "$TMP_INITRD"/lib/ 2>/dev/null || true
    # cp -p "$STAGING"/lib/libSPIRV-Tools*.so "$TMP_INITRD"/lib/ 2>/dev/null || true
    # cp -p "$STAGING"/lib/libzstd*.so* "$TMP_INITRD"/lib/ 2>/dev/null || true
    # Dynamic linker (required for glibc binaries like mywima)
    cp -p "$STAGING"/lib64/ld-linux-x86-64.so.2 "$TMP_INITRD"/lib64/ 2>/dev/null || true
    cp -p "$STAGING"/lib/ld-linux-x86-64.so.2 "$TMP_INITRD"/lib/ 2>/dev/null || true
    # Wallace for verification even in minimal initrd
    [ -f "$STAGING/root/Pictures/Wallpapers/random_wallpaper.png" ] && cp -p "$STAGING/root/Pictures/Wallpapers/random_wallpaper.png" "$TMP_INITRD/root/Pictures/Wallpapers/" 2>/dev/null || true
    tar --sort=name --mtime="@0" --owner=0 --group=0 --numeric-owner -cf /home/jyash8/Projects/drag_os/esp/efi/boot/initrd.tar -C "$TMP_INITRD" .
    rm -rf "$TMP_INITRD"
    echo "[build-fs] Tiny initrd (disk.img present) - fast boot"
else
    tar --sort=name --mtime="@0" --owner=0 --group=0 --numeric-owner --exclude='*icudata*' -cf /home/jyash8/Projects/drag_os/esp/efi/boot/initrd.tar -C "$STAGING" .
fi
# Commit the new differential manifest now that disk.img is up to date.
if [ -f "$ROOT/.build-fs.manifest.new" ]; then
    mv "$ROOT/.build-fs.manifest.new" "$ROOT/.build-fs.manifest"
fi
rm -f "$ROOT/.build-fs.manifest.old"

echo "Filesystem image setup complete."
ls -lh /home/jyash8/Projects/drag_os/esp/efi/boot/initrd.tar

# ── Sync test binaries and libraries into the ext2/ext4 root disk (disk.img) ─
# Idempotency fast path: the disk sync below only mirrors $STAGING onto
# disk.img, and the manifest is its exact content hash. When the manifest
# is unchanged there is nothing to mirror, so skip the whole (slow,
# metadata-mutating) debugfs/e2fsck section.
DISK_STAMP="$ROOT/.build-fs.disk-stamp"
MANIFEST_HASH=$(sha256sum "$ROOT/.build-fs.manifest" 2>/dev/null | cut -d' ' -f1)
# The stamp alone is not enough: the guest mounts disk.img read-write and a
# guest crash can damage it without changing staging. Trust the stamp only
# if a sentinel we know we staged is still present; otherwise resync.
_manifest_sentinel_ok() {
    [ -f "$ROOT/disk.img" ] || return 1
    # debugfs exits 0 even for a missing file, so the presence test must
    # inspect the output, not the exit status.
    debugfs -R "stat /bin/sh" "$ROOT/disk.img" 2>/dev/null | grep -q "Inode:"
}
_sync_disk() {
if [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null \
   && { [ "$MANIFEST_HASH" != "$(cat "$DISK_STAMP" 2>/dev/null)" ] || ! _manifest_sentinel_ok; }; then
  # Invalidate BEFORE mutating: a run that dies mid-sync must never leave a
  # stamp claiming disk.img is up to date (that let a damaged image - empty
  # /bin - survive a "successful" rebuild because the manifest matched).
  rm -f "$DISK_STAMP"
  img_size=$(stat -c%s "$ROOT/disk.img" 2>/dev/null || echo 0)
  if [ "$img_size" -lt 4294967296 ]; then
    qemu-img resize -f raw "$ROOT/disk.img" 4096M >/dev/null 2>&1 || true
    e2fsck -fy "$ROOT/disk.img" >/dev/null 2>&1 || true
    resize2fs "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  debugfs -w -R "mkdir /proc" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /proc/self" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /proc/self/fd" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev/dri" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev/input" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev/snd" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /lib64" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/bin" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/gbm" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/dri" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/lib/gbm" ]; then
    for f in $(ls "$STAGING"/usr/lib/gbm); do
      debugfs -w -R "rm /usr/lib/gbm/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/lib/gbm/$f /usr/lib/gbm/$f" "$ROOT/disk.img" >/dev/null 2>&1
    done
  fi
  if [ -d "$STAGING/usr/lib/dri" ]; then
    for f in $(ls "$STAGING"/usr/lib/dri); do
      debugfs -w -R "rm /usr/lib/dri/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/lib/dri/$f /usr/lib/dri/$f" "$ROOT/disk.img" >/dev/null 2>&1
    done
  fi
  if [ -d "$STAGING/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders" ]; then
    debugfs -w -R "mkdir /usr/lib/gdk-pixbuf-2.0" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "mkdir /usr/lib/gdk-pixbuf-2.0/2.10.0" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "mkdir /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders" "$ROOT/disk.img" >/dev/null 2>&1 || true
    for f in $(ls "$STAGING"/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders); do
      debugfs -w -R "rm /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/$f /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/$f" "$ROOT/disk.img" >/dev/null 2>&1
    done
  fi
  if [ -f "$STAGING/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache" ]; then
    debugfs -w -R "rm /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache" "$ROOT/disk.img" >/dev/null 2>&1
  fi
  # Glycin loader (the real PNG decoder behind gdk-pixbuf 2.44): the flat
  # $STAGING/usr/lib/* batch skips directories, so like the GIO module below
  # it needs a dedicated sync or GTK aborts on its own GResource icons.
  debugfs -w -R "mkdir /usr/lib/glycin-loaders" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/glycin-loaders/2+" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -x "$STAGING/usr/lib/glycin-loaders/2+/glycin-image-rs" ]; then
    debugfs -w -R "rm /usr/lib/glycin-loaders/2+/glycin-image-rs" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/lib/glycin-loaders/2+/glycin-image-rs /usr/lib/glycin-loaders/2+/glycin-image-rs" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "sif /usr/lib/glycin-loaders/2+/glycin-image-rs mode 0100755" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  debugfs -w -R "mkdir /usr/share/glycin-loaders" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/glycin-loaders/2+" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/glycin-loaders/2+/conf.d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -f "$STAGING/usr/share/glycin-loaders/2+/conf.d/glycin-image-rs.conf" ]; then
    debugfs -w -R "rm /usr/share/glycin-loaders/2+/conf.d/glycin-image-rs.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/share/glycin-loaders/2+/conf.d/glycin-image-rs.conf /usr/share/glycin-loaders/2+/conf.d/glycin-image-rs.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # GLib TLS GIO module (staged into $STAGING/usr/lib/gio/modules in the
  # firefox block above). The flat $STAGING/usr/lib/* BATCH loops skip
  # directories, so without this dedicated sync (mirroring gbm/dri) the
  # module reaches staging/initrd.tar but never disk.img, and the guest
  # GIO TLS backend lookup finds nothing ("TLS support is not available").
  debugfs -w -R "mkdir /usr/lib/gio" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/gio/modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -f "$STAGING/usr/lib/gio/modules/libgiognutls.so" ]; then
    debugfs -w -R "rm /usr/lib/gio/modules/libgiognutls.so" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/lib/gio/modules/libgiognutls.so /usr/lib/gio/modules/libgiognutls.so" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # Batch sync runtime libraries, system config, SSL certs, and networking/SSH binaries
  BATCH="/tmp/dragos-lib-etc-sync-$$.cmd"
  {
    echo "mkdir /lib"
    echo "mkdir /lib64"
    echo "mkdir /usr"
    echo "mkdir /usr/lib"
    echo "mkdir /usr/lib/ssh"
    echo "mkdir /usr/bin"
    echo "mkdir /usr/sbin"
    echo "mkdir /bin"
    echo "mkdir /sbin"
    echo "mkdir /etc"
    echo "mkdir /etc/ssh"
    echo "mkdir /etc/ssl"
    echo "mkdir /etc/ssl/certs"
    echo "mkdir /var"
    echo "mkdir /var/empty"
    echo "mkdir /run"
    echo "mkdir /run/sshd"
    echo "mkdir /usr/share"
    echo "mkdir /usr/share/empty.sshd"
    echo "mkdir /root"
    echo "mkdir /root/.ssh"
    if [ -f "$STAGING/root/.ssh/authorized_keys" ]; then
      echo "rm /root/.ssh/authorized_keys"
      echo "write $STAGING/root/.ssh/authorized_keys /root/.ssh/authorized_keys"
    fi
    if [ -f "$STAGING/root/.drirc" ]; then
      echo "rm /root/.drirc"
      echo "write $STAGING/root/.drirc /root/.drirc"
    fi

    for f in "$STAGING"/lib/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /lib/$bname"
        echo "write $f /lib/$bname"
        echo "rm /usr/lib/$bname"
        echo "write $f /usr/lib/$bname"
      fi
    done
    for f in "$STAGING"/usr/lib/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /usr/lib/$bname"
        echo "write $f /usr/lib/$bname"
        echo "rm /lib/$bname"
        echo "write $f /lib/$bname"
      fi
    done
    for f in "$STAGING"/lib64/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /lib64/$bname"
        echo "write $f /lib64/$bname"
      fi
    done
    # usr-merge style dedupe: the loops above write every staged library to
    # BOTH /lib and /usr/lib as separate inodes. ld.so can then map one
    # soname twice and abort (_dl_check_map_versions: needed != NULL), which
    # is what kills firefox. The /usr/lib copies are authoritative; drop the
    # /lib duplicates (the default loader search still covers /usr/lib).
    if [ -d "$STAGING/lib" ]; then
      for f in $(ls "$STAGING"/lib); do
        echo "rm /lib/$f"
      done
    fi
    for f in "$STAGING"/etc/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /etc/$bname"
        echo "write $f /etc/$bname"
      fi
    done
    for f in "$STAGING"/etc/ssh/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /etc/ssh/$bname"
        echo "write $f /etc/ssh/$bname"
      fi
    done
    if [ -f "$STAGING/etc/ssl/certs/ca-certificates.crt" ]; then
      echo "rm /etc/ssl/certs/ca-certificates.crt"
      echo "write $STAGING/etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt"
    fi
    if [ -f "$STAGING/usr/lib/locale/locale-archive" ]; then
      echo "mkdir /usr/lib/locale"
      echo "rm /usr/lib/locale/locale-archive"
      echo "write $STAGING/usr/lib/locale/locale-archive /usr/lib/locale/locale-archive"
    fi
for bin in curl wget ssh sshd ssh-keygen mpv openssl micropython mp_https_probe.py mp_nb_probe.py draginit mywima zellij foot sdl_vulkan_test pure_vulkan_test firefox dbus-daemon dbus-send xdg-portal aplay arecord amixer speaker-test pipewire wireplumber pipewire-pulse pw-cat pw-cli bwrap filecheck epoll_nest login start-session webkit_mini gtk_mini; do
      # Symlinks must be created as symlinks: debugfs write materializes
      # the target content as a regular file, breaking /proc/self/exe
      # resolution (Firefox XPCOMGlueLoad derives libxul's dir from it).
      if [ -L "$STAGING/usr/bin/$bin" ]; then
        echo "rm /usr/bin/$bin"
        echo "symlink /usr/bin/$bin $(readlink "$STAGING/usr/bin/$bin")"
      elif [ -f "$STAGING/usr/bin/$bin" ]; then
        echo "rm /usr/bin/$bin"
        echo "write $STAGING/usr/bin/$bin /usr/bin/$bin"
      fi
      if [ -L "$STAGING/usr/sbin/$bin" ]; then
        echo "rm /usr/sbin/$bin"
        echo "symlink /usr/sbin/$bin $(readlink "$STAGING/usr/sbin/$bin")"
      elif [ -f "$STAGING/usr/sbin/$bin" ]; then
        echo "rm /usr/sbin/$bin"
        echo "write $STAGING/usr/sbin/$bin /usr/sbin/$bin"
      fi
    done
    # zellij and foot also need to be reachable as bare names, since users
    # type `zellij` not `/usr/bin/zellij` and the guest shell does not always
    # have /usr/bin on its PATH.
    for bin in zellij foot; do
      if [ -f "$STAGING/usr/bin/$bin" ]; then
        echo "rm /bin/$bin"
        echo "write $STAGING/usr/bin/$bin /bin/$bin"
      fi
    done
    for bin in draginit mywima; do
      if [ -f "$STAGING/usr/bin/$bin" ]; then
        echo "rm /bin/$bin"
        echo "write $STAGING/usr/bin/$bin /bin/$bin"
      fi
    done
    if [ -d "$STAGING/usr/lib/ssh" ]; then
      for f in "$STAGING"/usr/lib/ssh/*; do
        if [ -f "$f" ]; then
          bname=$(basename "$f")
          echo "rm /usr/lib/ssh/$bname"
          echo "write $f /usr/lib/ssh/$bname"
        fi
      done
    fi
  } > "$BATCH"
  # Remove every draginit unit already in the image before writing the new set.
  # disk.img is persistent and this sync only ever *adds* files, so renaming a
  # unit (e.g. 50-mywima -> 10-mywima, so the compositor starts before its
  # clients) left the old file in place and draginit started each daemon twice.
  # Staging is cleaned, but the image was not, so the deletion belongs here.
  for u in $(debugfs -R "ls /etc/draginit" "$ROOT/disk.img" 2>/dev/null \
             | tr ' ' '\n' | grep '\.toml$'); do
    echo "rm /etc/draginit/$u"
  done >> "$BATCH"
  for u in "$STAGING"/etc/draginit/*.toml; do
    [ -f "$u" ] || continue
    bname=$(basename "$u")
    echo "rm /etc/draginit/$bname"
    echo "write $u /etc/draginit/$bname"
  done >> "$BATCH"
  # zellij's config tree. It probes layouts/ and themes/ while loading its
  # config and rewriting it to disk; both were absent, so the probe returned
  # ENOENT and the session stopped dead before it created a pane. Stage a
  # minimal layout (one tab, one pane) so "spawning tabs" has something to
  # spawn, and a themes dir so the listing succeeds.
  #
  # The files are written here rather than pre-seeded into $STAGING, because
  # build-fs cleans $STAGING on entry -- anything copied in beforehand is gone
  # by the time this runs.
  ZJ_SRC="$ROOT/initrd/zellij-config"
  if [ -d "$ZJ_SRC" ]; then
    echo "mkdir /root/.config/zellij"
    for sub in layouts themes; do
      [ -d "$ZJ_SRC/$sub" ] || continue
      echo "mkdir /root/.config/zellij/$sub"
      for f in "$ZJ_SRC/$sub"/*; do
        [ -f "$f" ] || continue
        bname=$(basename "$f")
        echo "rm /root/.config/zellij/$sub/$bname"
        echo "write $f /root/.config/zellij/$sub/$bname"
      done
    done
  fi >> "$BATCH"
# Fedora 43 chromium (with matching debuginfo kept on the host) as a
# symbolized browser for bring-up: one self-contained tree carrying its
# whole dependency closure. Optional - the artifact lives under
# artifacts/ (gitignored), assembled by artifacts/chromium-fedora
# (fill_closure_files.py resolves the closure by file ownership).
# disk.img is patched file-by-file, so generate a debugfs batch: rm first
# so rebuilds are idempotent, then write (debugfs preserves the mode).
FEDORA_CHROMIUM="$ROOT/artifacts/chromium-fedora/guest"
if [ -d "$FEDORA_CHROMIUM/opt/fedora-chromium" ]; then
    FBATCH=$(mktemp)
    {
        echo "mkdir /opt"
        echo "mkdir /opt/fedora-chromium"
        ( cd "$FEDORA_CHROMIUM/opt/fedora-chromium"
          find . -mindepth 1 -type d | while read -r d; do
              echo "mkdir /opt/fedora-chromium/${d#./}"
          done
          find . -type f | while read -r f; do
              echo "rm /opt/fedora-chromium/${f#./}"
              echo "write $FEDORA_CHROMIUM/opt/fedora-chromium/${f#./} /opt/fedora-chromium/${f#./}"
          done )
        echo "rm /usr/bin/fedora-chromium"
        echo "write $FEDORA_CHROMIUM/usr/bin/fedora-chromium /usr/bin/fedora-chromium"
    } > "$FBATCH"
    debugfs -w -f "$FBATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$FBATCH"
    echo "[build-fs] fedora chromium staged into disk.img"
fi

  debugfs -w -f "$BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
  rm -f "$BATCH"

MANIFEST="$ROOT/.build-fs.manifest"
MANIFEST_OLD="$ROOT/.build-fs.manifest.old"
if [ -f "$MANIFEST" ]; then
    cp -p "$MANIFEST" "$MANIFEST_OLD"
else
    rm -f "$MANIFEST_OLD"
    touch "$MANIFEST_OLD"
fi
find "$STAGING" -type f -print0 | xargs -0 -r sha256sum 2>/dev/null | \
  awk '{ h=$1; $1=""; sub(/^  /,""); p=$0; printf "%s\t", p }' >/dev/null 2>&1
# Build manifest as "<rel>\t<size>\t<sha256>" for every staged file.
: # (already generated)
find "$STAGING" -type f -print0 | xargs -0 -r sha256sum 2>/dev/null | while read -r h p; do
    rel="${p#$STAGING/}"
    case "$rel" in
        etc/ssh/ssh_host_*|root/Pictures/Wallpapers/*|proc/*|dev/*|sys/*) continue ;;
    esac
    sz=$(stat -c '%s' "$p" 2>/dev/null || echo 0)
    printf '%s\t%s\t%s\n' "$rel" "$sz" "$h"
done | LC_ALL=C sort > "$ROOT/.build-fs.manifest.new"
_manifest_sig() {
    awk -F '\t' -v p="$1" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD"
}
_manifest_sig_new() {
    awk -F '\t' -v p="$1" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new"
}

  for f in webkit_mini fork_test clone_test sig_test test_musl test_tokio hello \
           libinput_test libevdev_test input_test epoll_input_test vfstest \
           mmap_test eventfd_test epoll_test timerfd_test \
           mprotect_fault_test fpu_concurrency_test efault_security_test \
           ext4test privdrop gbmscanout rainbow drm_event_test netprobe dnstest dnsprobe2 inotify_probe nbprobe leakprobe virglprobe gbmprobe gbm_test_guest mesarepro ptyprobe pcm_test usb_storage_probe msc_hotplug_probe syncfile_probe vkprobe drmprobe \
           ptyrun socktest sleep player kms_player mkdirtest ptyposixtest jobctltest jobctltest_stop rawttytest tmpfsw procstress tmux mounttest mntns_test mountapi_test bwrap_test flip_test vulkansmoke ptrace_test \
           atomicprobe ctxprobe primeprobe propblobprobe abstract_unix getcpu_probe \
           ltp_mmap ltp_mremap ltp_mprotect ltp_sem ltp_preadv2 ltp_msgshm ltp_memadv ltp_futex ltp_pipe ltp_epoll ltp_eventfd ltp_fcntl ltp_mq ltp_signal ltp_proc ltp_time ltp_fs ltp_socket ltp_cred mq_probe v2shoot_probe timer_probe cloexec_probe exec_cloexec_probe wait_status_probe abi_probe sendfile_probe sigsuspend_probe unix2conn_probe pid1_reap_probe seccomp_probe inotify_storm_probe vdso_probe bwrap_stage_probe bwrap_accept firefox_headless io_uring_probe cgroup_probe oom_probe oom_stress_probe swap_probe oom_swap_probe landlock_probe fdatasync_probe proc_sys_probe gfxtest_probe demand_probe mmap_probe mseal_probe cachestat_probe proc_madvise_probe vmstress_probe pty_probe niri_probe ferrite_probe niri_support_probe correctness_probe fuzz_probe ptrace_probe signalfd_probe clone3_probe login_kms_probe fbdev_probe reboot_magic_probe input_ts_probe fifo_probe hda_probe uaudio_probe ipv6_probe camera_probe vfat_probe regs_canary disk_probe wifi_probe coh_probe coh_lifetime_probe dlchurn_probe pipe_raw_probe mmap_fixed_probe bwrap_sec_probe alsa_core_probe shebang_probe.sh nginx tmpfs_ts_probe sync_range_probe xattr_probe core_probe singlestep_probe tcp_keepalive_probe spec_sig_probe spec_misc_probe spec_time_probe eventfd_poll_probe signalfd_poll_probe exe_probe xul_probe; do
    [ -f "$ROOT/initrd/$f" ] && {
      _r="initrd/$f"
      _sig=$(awk -F '\t' -v p="$_r" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD" 2>/dev/null || true)
      _nsig=$(awk -F '\t' -v p="$_r" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new" 2>/dev/null || true)
      if [ "$_sig" = "$_nsig" ] && [ -n "$_sig" ]; then
        : # unchanged, skip
      else
        debugfs -w -R "rm /usr/bin/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "write $ROOT/initrd/$f /usr/bin/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "rm /$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "write $ROOT/initrd/$f /$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      fi
    }
  done
  # niri compositor binary (host-built in ~/Downloads/niri-bin, staged into
  # $STAGING/usr/bin/niri above; the disk image is patched per file).
  if [ -f "$STAGING/usr/bin/niri" ]; then
    # Unconditional (not manifest-guarded): the first staging build committed
    # niri's hash to the manifest before this write existed, which would
    # otherwise skip the write forever.
    debugfs -w -R "rm /usr/bin/niri" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/niri /usr/bin/niri" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "mkdir /etc/niri" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /etc/niri/config.kdl" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/etc/niri/config.kdl /etc/niri/config.kdl" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/usr/bin/grim" ]; then
    debugfs -w -R "rm /usr/bin/grim" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/grim /usr/bin/grim" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # nginx config, static root and temp paths (handoff.md §1.6). The disk image
  # is patched per file, not rebuilt from $STAGING, so each one is copied here.
  for d in /etc/nginx /etc/nginx/logs /usr/share/nginx /usr/share/nginx/html \
           /usr/share/nginx/tmp /usr/share/nginx/tmp/client_body \
           /usr/share/nginx/tmp/proxy /usr/share/nginx/tmp/fastcgi \
           /usr/share/nginx/tmp/uwsgi /usr/share/nginx/tmp/scgi; do
    debugfs -w -R "mkdir $d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  done
  if [ -f "$STAGING/etc/nginx/nginx.conf" ]; then
    debugfs -w -R "rm /etc/nginx/nginx.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/etc/nginx/nginx.conf /etc/nginx/nginx.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  : > "$STAGING/etc/nginx/logs/error.log"
  debugfs -w -R "rm /etc/nginx/logs/error.log" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $STAGING/etc/nginx/logs/error.log /etc/nginx/logs/error.log" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/nginx/html" ]; then
    for f in "$STAGING/usr/share/nginx/html"/*; do
      [ -f "$f" ] || continue
      _b=$(basename "$f")
      debugfs -w -R "rm /usr/share/nginx/html/$_b" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $f /usr/share/nginx/html/$_b" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/libinput" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/libinput" ]; then
    for f in $(ls "$STAGING/usr/share/libinput"); do
      debugfs -w -R "write $STAGING/usr/share/libinput/$f /usr/share/libinput/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/glvnd" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/glvnd/egl_vendor.d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/vulkan" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/vulkan/icd.d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/usr/share/vulkan/icd.d/virtio_icd.json" ] && { debugfs -w -R "rm /usr/share/vulkan/icd.d/virtio_icd.json" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/share/vulkan/icd.d/virtio_icd.json /usr/share/vulkan/icd.d/virtio_icd.json" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  debugfs -w -R "mkdir /etc/mpv" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/etc/mpv/mpv.conf" ] && { debugfs -w -R "rm /etc/mpv/mpv.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/etc/mpv/mpv.conf /etc/mpv/mpv.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  debugfs -w -R "mkdir /etc/fonts" "$ROOT/disk.img" >/dev/null 2>&1 || true
  # The sync only WRITES files: units deleted from staging survive in the
  # image forever. With console login in charge, the old direct-start units
  # must actually disappear or draginit starts foot/firefox with no session.
  if [ -f "$STAGING/etc/draginit/20-login.toml" ]; then
    for stale in 20-mywima 25-foot 35-firefox; do
      debugfs -w -R "rm /etc/draginit/$stale.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  # Fonts staged into $STAGING/usr/share/fonts were in the manifest but never
  # written to disk.img (the BATCH loops above only cover /lib, /usr/lib,
  # /etc flat files): the guest booted with NO fonts, fontconfig fell back to
  # nothing and foot's cell metrics collapsed (num_rows=0 -> its window never
  # mapped). Sync them, plus the conf.default files the /etc/fonts/conf.d
  # symlinks point at.
  if [ -f "$STAGING/usr/local/bin/firefox" ]; then
    debugfs -w -R "mkdir /usr/local" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "mkdir /usr/local/bin" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /usr/local/bin/firefox" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/local/bin/firefox /usr/local/bin/firefox" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "sif /usr/local/bin/firefox mode 0100755" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  debugfs -w -R "mkdir /usr/share/mime" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/mime" ]; then
    for f in $(ls "$STAGING/usr/share/mime"); do
      [ -f "$STAGING/usr/share/mime/$f" ] || continue
      debugfs -w -R "rm /usr/share/mime/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/share/mime/$f /usr/share/mime/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/fonts" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/fonts" ]; then
    for f in $(ls "$STAGING/usr/share/fonts"); do
      [ -f "$STAGING/usr/share/fonts/$f" ] || continue
      debugfs -w -R "rm /usr/share/fonts/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/share/fonts/$f /usr/share/fonts/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/fontconfig" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/fontconfig/conf.default" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/fontconfig/conf.default" ]; then
    for f in $(ls "$STAGING/usr/share/fontconfig/conf.default"); do
      [ -f "$STAGING/usr/share/fontconfig/conf.default/$f" ] || continue
      debugfs -w -R "rm /usr/share/fontconfig/conf.default/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/share/fontconfig/conf.default/$f /usr/share/fontconfig/conf.default/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  [ -f "$STAGING/etc/fonts/fonts.conf" ] && { debugfs -w -R "rm /etc/fonts/fonts.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/etc/fonts/fonts.conf /etc/fonts/fonts.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  debugfs -w -R "mkdir /usr/share/fonts" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/fonts/truetype" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/dbus-1" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/usr/share/dbus-1/session.conf" ] && { debugfs -w -R "rm /usr/share/dbus-1/session.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/share/dbus-1/session.conf /usr/share/dbus-1/session.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # ALSA config
  if [ -d "$STAGING/usr/share/alsa" ]; then
    # Create directory structure first
    find "$STAGING/usr/share/alsa" -type d | while read d; do
        rel="${d#$STAGING/}"
        [ "$rel" = "usr/share/alsa" ] && continue
        debugfs -w -R "mkdir $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
    # Then write all files
    find "$STAGING/usr/share/alsa" -type f | while read f; do
        rel="${f#$STAGING/}"
        debugfs -w -R "write $f $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/fonts/truetype/noto" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf" ] && { debugfs -w -R "rm /usr/share/fonts/truetype/noto/NotoSans-Regular.ttf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf /usr/share/fonts/truetype/noto/NotoSans-Regular.ttf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  if [ -d "$STAGING/usr/share/glvnd/egl_vendor.d" ]; then
    for f in $(ls "$STAGING/usr/share/glvnd/egl_vendor.d"); do
      debugfs -w -R "rm /usr/share/glvnd/egl_vendor.d/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/share/glvnd/egl_vendor.d/$f /usr/share/glvnd/egl_vendor.d/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  # Firefox libraries and data (binary itself is synced by the BATCH
  # bin list above; these are the private lib dirs and /usr/share payloads).
  for epidir in usr/lib/firefox usr/lib/chromium; do
    if [ -d "$STAGING/$epidir" ]; then
      find "$STAGING/$epidir" -type d | while read d; do
        rel="${d#$STAGING/}"
        debugfs -w -R "mkdir $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
      done
      find "$STAGING/$epidir" -type f | while read f; do
        rel="${f#$STAGING/}"
        debugfs -w -R "rm $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "write $f $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
      done
    fi
  done
  for epifile in usr/share/glib-2.0/schemas/org.gnome.desktop.background.gschema.xml \
                 usr/share/glib-2.0/schemas/org.gnome.desktop.enums.xml \
                 usr/share/glib-2.0/schemas/gschemas.compiled \
                 ; do
    if [ -f "$STAGING/$epifile" ]; then
      epidir=$(dirname "$epifile")
      debugfs -w -R "mkdir $epidir" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "rm $epifile" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/$epifile $epifile" "$ROOT/disk.img" >/dev/null 2>&1 || true
    fi
  done
  # Sync XKB keymap config (xkeyboard-config-2) - required by libxkbcommon
  if [ -d "$STAGING/usr/share/xkeyboard-config-2" ]; then
    debugfs -w -R "mkdir /usr/share/xkeyboard-config-2" "$ROOT/disk.img" >/dev/null 2>&1 || true
    for d in compat geometry keycodes rules symbols types; do
      debugfs -w -R "mkdir /usr/share/xkeyboard-config-2/$d" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
    cp -r "$STAGING/usr/share/xkeyboard-config-2/." /tmp/xkb-staging/ 2>/dev/null || (rm -rf /tmp/xkb-staging && cp -r "$STAGING/usr/share/xkeyboard-config-2" /tmp/xkb-staging)
    find /tmp/xkb-staging -type f | while read -r f; do
      rel="${f#/tmp/xkb-staging/}"
      debugfs -w -R "rm /usr/share/xkeyboard-config-2/$rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $f /usr/share/xkeyboard-config-2/$rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
    rm -rf /tmp/xkb-staging
  fi
  if [ -d "$STAGING/usr/share/X11/xkb" ]; then
    debugfs -w -R "mkdir /usr/share/X11/xkb" "$ROOT/disk.img" >/dev/null 2>&1 || true
    # Use batch file for reliability with many files
    BATCH="/tmp/xkb-sync-$$.cmd"
    { echo "mkdir /usr/share/X11/xkb";
      find "$STAGING/usr/share/X11/xkb" -type f | while read -r f; do
        rel="${f#$STAGING/usr/share/X11/xkb/}"
        d="$(dirname "/usr/share/X11/xkb/$rel")"
        echo "mkdir $d" 2>/dev/null
        echo "rm /usr/share/X11/xkb/$rel"
        echo "write $f /usr/share/X11/xkb/$rel"
      done; } > "$BATCH"
    debugfs -w -f "$BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$BATCH"
  fi
  # Sync cursor themes - required for compositor cursor rendering
  # Terminfo database (for tmux, ncurses apps)
  if [ -d "$STAGING/usr/share/terminfo" ]; then
    debugfs -w -R "mkdir /usr/share/terminfo" "$ROOT/disk.img" >/dev/null 2>&1 || true
    for dir in $(ls "$STAGING/usr/share/terminfo"); do
      debugfs -w -R "mkdir /usr/share/terminfo/$dir" "$ROOT/disk.img" >/dev/null 2>&1 || true
      for f in $(ls "$STAGING/usr/share/terminfo/$dir"); do
        debugfs -w -R "write $STAGING/usr/share/terminfo/$dir/$f /usr/share/terminfo/$dir/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      done
    done
  fi
  # termcap (legacy)
  if [ -f "$STAGING/etc/termcap" ]; then
    debugfs -w -R "rm /etc/termcap" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/etc/termcap /etc/termcap" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -d "$STAGING/usr/share/icons" ]; then
    BATCH="/tmp/cursor-sync-$$.cmd"
    { echo "mkdir /usr/share/icons";
      for theme in default Adwaita; do
        if [ -d "$STAGING/usr/share/icons/$theme" ]; then
          echo "mkdir /usr/share/icons/$theme"
          echo "mkdir /usr/share/icons/$theme/cursors"
          [ -f "$STAGING/usr/share/icons/$theme/index.theme" ] && echo "write $STAGING/usr/share/icons/$theme/index.theme /usr/share/icons/$theme/index.theme"
          if [ -d "$STAGING/usr/share/icons/$theme/cursors" ]; then
            find "$STAGING/usr/share/icons/$theme/cursors" -type f | while read -r f; do
              base="$(basename "$f")"
              echo "rm /usr/share/icons/$theme/cursors/$base"
              echo "write $f /usr/share/icons/$theme/cursors/$base"
            done
          fi
        fi
      done; } > "$BATCH"
    debugfs -w -f "$BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$BATCH"
  fi
  debugfs -w -R "rm /test_mode" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /run" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/.config" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/.config/mywima" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/.config/mwm" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING"/root/.config/mywima/config.toml ] && { debugfs -w -R "rm /root/.config/mywima/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/root/.config/mywima/config.toml /root/.config/mywima/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING"/root/.config/mwm/config.toml ] && { debugfs -w -R "rm /root/.config/mwm/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/root/.config/mwm/config.toml /root/.config/mwm/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # Wallpaper sync to ext2 disk
  debugfs -w -R "mkdir /root/Pictures" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/Pictures/Wallpapers" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -f "$STAGING/root/Pictures/Wallpapers/random_wallpaper.png" ]; then
    debugfs -w -R "rm /root/Pictures/Wallpapers/random_wallpaper.png" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/root/Pictures/Wallpapers/random_wallpaper.png /root/Pictures/Wallpapers/random_wallpaper.png" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg" ]; then
    debugfs -w -R "rm /root/Pictures/Wallpapers/random_wallpaper.jpg" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg /root/Pictures/Wallpapers/random_wallpaper.jpg" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/bin/sh" ]; then debugfs -w -R "rm /bin/sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/sh /bin/sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/bin/bash" ]; then debugfs -w -R "rm /bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/bash /bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/usr/bin/bash" ]; then debugfs -w -R "rm /usr/bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/bash /usr/bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/bin/dash" ]; then debugfs -w -R "rm /bin/dash" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/dash /bin/dash" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/bin/ptyrun" ]; then debugfs -w -R "rm /bin/ptyrun" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/ptyrun /bin/ptyrun" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  for applet in busybox mount mkdir umount cat; do
    if [ -f "$STAGING/bin/$applet" ]; then debugfs -w -R "rm /bin/$applet" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/$applet /bin/$applet" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  done
  if [ -f "$STAGING/bin/sleep" ]; then debugfs -w -R "rm /bin/sleep" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/sleep /bin/sleep" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  [ -f "$STAGING/bin/ls" ] && { debugfs -w -R "rm /bin/ls" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/ls /bin/ls" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/seatd" ] && { debugfs -w -R "rm /usr/bin/seatd" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/seatd /usr/bin/seatd" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/bin/init.sh" ] && { debugfs -w -R "rm /bin/init.sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/init.sh /bin/init.sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/draginit" ] && { debugfs -w -R "rm /usr/bin/draginit" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/draginit /usr/bin/draginit" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # Module self-test fixture (docs/module-system.md §8.1 phase 2). The kernel
  # reads this at boot to prove the ELF validator agrees with a file our own
  # toolchain produces. Staged into disk.img, not just the tar initrd, because
  # the self-check runs after mount_root.
  if [ -f "$STAGING/modules/fixture.o" ]; then
    debugfs -w -R "mkdir /modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /modules/fixture.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/modules/fixture.o /modules/fixture.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    echo "[INFO]: module fixture written to disk.img:/modules/fixture.o"
  fi
  if [ -f "$STAGING/modules/unresolvable.o" ]; then
    debugfs -w -R "mkdir /modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /modules/unresolvable.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/modules/unresolvable.o /modules/unresolvable.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    echo "[INFO]: module unresolvable fixture written to disk.img:/modules/unresolvable.o"
  fi
  if [ -f "$STAGING/modules/consumer.o" ]; then
    debugfs -w -R "mkdir /modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /modules/consumer.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/modules/consumer.o /modules/consumer.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    echo "[INFO]: module consumer fixture written to disk.img:/modules/consumer.o"
  fi
  debugfs -w -R "mkdir /etc/draginit" "$ROOT/disk.img" >/dev/null 2>&1 || true
  for f in "$STAGING"/etc/draginit/*.toml; do
    [ -f "$f" ] || continue
    bname=$(basename "$f")
    debugfs -w -R "rm /etc/draginit/$bname" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $f /etc/draginit/$bname" "$ROOT/disk.img" >/dev/null 2>&1 || true
  done
  [ -f "$STAGING/usr/bin/mywima" ] && { debugfs -w -R "rm /usr/bin/mywima" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/mywima /usr/bin/mywima" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/socktest" ] && { debugfs -w -R "rm /usr/bin/socktest" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/socktest /usr/bin/socktest" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/inputtest" ] && { debugfs -w -R "rm /usr/bin/inputtest" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/inputtest /usr/bin/inputtest" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/kms_player" ] && { debugfs -w -R "rm /usr/bin/kms_player" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/kms_player /usr/bin/kms_player" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  if [ -f "$STAGING/usr/bin/player" ]; then
    debugfs -w -R "rm /usr/bin/player" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/player /usr/bin/player" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /usr/bin/mplayer" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/player /usr/bin/mplayer" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/usr/bin/wl_player" ]; then
    debugfs -w -R "rm /usr/bin/wl_player" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/wl_player /usr/bin/wl_player" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$ROOT/video.mp4" ] && command -v ffmpeg >/dev/null 2>&1; then
    if [ ! -f "$ROOT/initrd/video.vid" ] || [ "$(head -c 4 "$ROOT/initrd/video.vid")" != "DRGJ" ]; then
      python3 "$ROOT/initrd/mkdrgj.py" "$ROOT/video.mp4" "$ROOT/initrd/video.vid" \
        && echo "[build-fs] DRGJ color video generated"
    fi
  fi
  if [ -f "$ROOT/initrd/video.vid" ]; then
    debugfs -w -R "rm /video.vid" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $ROOT/initrd/video.vid /video.vid" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$ROOT/initrd/video.mp4" ]; then
    debugfs -w -R "rm /video.mp4" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $ROOT/initrd/video.mp4 /video.mp4" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  [ -f "$STAGING/vidtest.rgb32" ] && { debugfs -w -R "rm /vidtest.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/vidtest.rgb32 /vidtest.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/clip.rgb32" ] && { debugfs -w -R "rm /clip.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/clip.rgb32 /clip.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/clip.pcm" ] && { debugfs -w -R "rm /clip.pcm" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/clip.pcm /clip.pcm" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # Sync terminal binaries + GL probes to disk.img
  for tbin in foot weston-terminal footclient kitty es2gears_wayland es2_info mpv fixed_size_test; do
    [ -f "$STAGING/usr/bin/$tbin" ] && { debugfs -w -R "rm /usr/bin/$tbin" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/$tbin /usr/bin/$tbin" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  done
  # Also ensure /usr/bin/foot exists on disk if we built minimal client at /tmp/foot fallback
  if [ -f "$STAGING/usr/bin/foot" ]; then
    debugfs -w -R "rm /usr/bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/foot /usr/bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/foot /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/bin/foot" ]; then
    debugfs -w -R "rm /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/bin/foot /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # (curl/wget/ssh/sshd/ca-certs/resolv.conf already synced via batch block above)

  # Reconcile metadata after the debugfs writes above.
  #
  # debugfs implements `rm` + `write` as a real unlink followed by a fresh
  # allocation, so replacing a file orphans its old inode and leaves the group
  # bitmaps and descriptor counts describing the pre-write state. One -fy pass
  # reconnects or frees those inodes and rebuilds the summaries.
  #
  # This must run last. It is also what makes the image safe to ship as a stock
  # modern ext4: metadata_csum and metadata_csum_seed stay enabled (what
  # mkfs.ext4 produces by default) because the DragOS ext4 driver implements
  # those checksums on every write path -- inode, directory block, group
  # descriptor, bitmaps and superblock.
  if command -v e2fsck >/dev/null 2>&1; then
    e2fsck -fy "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
fi

# ── disk2.img: second ext4 image for mount(2) loopback testing ─────────────
# Swap file for swapon/swapoff tests. Created once, non-sparse, so the
# ext4 swap_geometry helper sees contiguous 4 KiB blocks.
if [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null 2>&1; then
  if ! debugfs -R "stat /swap.img" "$ROOT/disk.img" 2>/dev/null | grep -q "Type: regular"; then
    mkdir -p /tmp/opencode
    SWAP_TMP=/tmp/opencode/swap.img
    head -c 33554432 /dev/urandom > "$SWAP_TMP"
    debugfs -w -R "rm /swap.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $SWAP_TMP /swap.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$SWAP_TMP"
    echo "[build-fs] swap.img staged into disk.img"
  fi
fi

DISK2="$ROOT/disk2.img"
if [ ! -f "$DISK2" ] && command -v mke2fs >/dev/null 2>&1; then
  S2=$(mktemp -d)
  printf 'MOUNT_SENTINEL\n' > "$S2/hello.txt"
  if mke2fs -q -t ext4 -F -b 4096 -d "$S2" "$DISK2" 8192 >/dev/null 2>&1; then
    echo "[build-fs] disk2.img built (8192 x 4K blocks)"
  else
    echo "[build-fs] WARNING: mke2fs failed for disk2.img"
  fi
  rm -rf "$S2"
fi
if [ -f "$DISK2" ] && [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null 2>&1; then
  debugfs -w -R "rm /disk2.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $DISK2 /disk2.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  echo "[build-fs] disk2.img staged at /disk2.img"
fi

# ── fat32.img: FAT32 image for the vfat driver probe (mount loopback) ─────
FAT32="$ROOT/fat32.img"
if [ ! -f "$FAT32" ] && command -v mkfs.vfat >/dev/null 2>&1; then
  rm -f "$FAT32"
  if mkfs.vfat -F 32 -n DRAGOS -C "$FAT32" 65536 >/dev/null 2>&1; then
    echo "[build-fs] fat32.img built (64 MiB FAT32)"
  else
    echo "[build-fs] WARNING: mkfs.vfat failed for fat32.img"
  fi
fi
if [ -f "$FAT32" ] && [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null 2>&1; then
  debugfs -w -R "rm /fat.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $FAT32 /fat.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  echo "[build-fs] fat32.img staged at /fat.img"
fi

# Add mywima compositor
if [ -f "$STAGING/bin/mywima" ]; then
    chmod +x "$STAGING/bin/mywima" 2>/dev/null || true
    echo "[INFO]: mywima compositor staged in /bin"
fi

# Firefox browser (pre-built from Arch package)
FIREFOX_SRC=/home/jyash8/Downloads/firefox-extract
if [ -d "$FIREFOX_SRC/usr/lib/firefox" ]; then
    mkdir -p "$STAGING"/usr/lib/firefox
    cp -rp "$FIREFOX_SRC"/usr/lib/firefox/* "$STAGING"/usr/lib/firefox/
    mkdir -p "$STAGING"/usr/bin
    ln -sf ../lib/firefox/firefox-bin "$STAGING"/usr/bin/firefox
    chmod +x "$STAGING"/usr/bin/firefox
    echo "[build-fs] Firefox browser staged"

    # Also write Firefox directory tree to disk.img (best-effort)
    if [ -d "$STAGING/usr/lib/firefox" ]; then
        echo "[build-fs] Staging Firefox directory tree to disk.img (large)..."
        find "$STAGING/usr/lib/firefox" -type d | while read -r d; do
            rel="${d#$STAGING/}"
            debugfs -w -R "mkdir $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
        done
        find "$STAGING/usr/lib/firefox" -type f | while read -r f; do
            rel="${f#$STAGING/}"
            _sig=$(awk -F '\t' -v p="$rel" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD" 2>/dev/null || true)
            _nsig=$(awk -F '\t' -v p="$rel" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new" 2>/dev/null || true)
            if [ "$_sig" = "$_nsig" ] && [ -n "$_sig" ]; then
                : # unchanged, skip this file
            else
                debugfs -w -R "write $f $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
            fi
        done
        # Launcher
        if [ -f "$STAGING/usr/bin/firefox" ]; then
            _rel="usr/bin/firefox"
            _sig=$(awk -F '\t' -v p="$_rel" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD" 2>/dev/null || true)
            _nsig=$(awk -F '\t' -v p="$_rel" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new" 2>/dev/null || true)
            if [ "$_sig" != "$_nsig" ] || [ -z "$_sig" ]; then
                debugfs -w -R "rm /usr/bin/firefox" "$ROOT/disk.img" >/dev/null 2>&1 || true
                debugfs -w -R "write $STAGING/usr/bin/firefox /usr/bin/firefox" "$ROOT/disk.img" >/dev/null 2>&1 || true
            fi
        fi
        echo "[build-fs] Firefox directory tree staged"
    fi
fi


echo "Filesystem image setup complete."
ls -lh /home/jyash8/Projects/drag_os/esp/efi/boot/initrd.tar

# ── Sync test binaries and libraries into the ext2/ext4 root disk (disk.img) ─
if [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null; then
  img_size=$(stat -c%s "$ROOT/disk.img" 2>/dev/null || echo 0)
  if [ "$img_size" -lt 4294967296 ]; then
    qemu-img resize -f raw "$ROOT/disk.img" 4096M >/dev/null 2>&1 || true
    e2fsck -fy "$ROOT/disk.img" >/dev/null 2>&1 || true
    resize2fs "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  debugfs -w -R "mkdir /proc" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /proc/self" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /proc/self/fd" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev/dri" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev/input" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /dev/snd" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /lib64" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/bin" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/gbm" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/dri" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/lib/gbm" ]; then
    for f in $(ls "$STAGING"/usr/lib/gbm); do
      debugfs -w -R "rm /usr/lib/gbm/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/lib/gbm/$f /usr/lib/gbm/$f" "$ROOT/disk.img" >/dev/null 2>&1
    done
  fi
  if [ -d "$STAGING/usr/lib/dri" ]; then
    for f in $(ls "$STAGING"/usr/lib/dri); do
      debugfs -w -R "rm /usr/lib/dri/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/lib/dri/$f /usr/lib/dri/$f" "$ROOT/disk.img" >/dev/null 2>&1
    done
  fi
  # GLib TLS GIO module (staged into $STAGING/usr/lib/gio/modules in the
  # firefox block above). The flat $STAGING/usr/lib/* BATCH loops skip
  # directories, so without this dedicated sync (mirroring gbm/dri) the
  # module reaches staging/initrd.tar but never disk.img, and the guest
  # GIO TLS backend lookup finds nothing ("TLS support is not available").
  debugfs -w -R "mkdir /usr/lib/gio" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/lib/gio/modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -f "$STAGING/usr/lib/gio/modules/libgiognutls.so" ]; then
    debugfs -w -R "rm /usr/lib/gio/modules/libgiognutls.so" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/lib/gio/modules/libgiognutls.so /usr/lib/gio/modules/libgiognutls.so" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # Batch sync runtime libraries, system config, SSL certs, and networking/SSH binaries
  BATCH="/tmp/dragos-lib-etc-sync-$$.cmd"
  {
    echo "mkdir /lib"
    echo "mkdir /lib64"
    echo "mkdir /usr"
    echo "mkdir /usr/lib"
    echo "mkdir /usr/lib/ssh"
    echo "mkdir /usr/bin"
    echo "mkdir /usr/sbin"
    echo "mkdir /bin"
    echo "mkdir /sbin"
    echo "mkdir /etc"
    echo "mkdir /etc/ssh"
    echo "mkdir /etc/ssl"
    echo "mkdir /etc/ssl/certs"
    echo "mkdir /var"
    echo "mkdir /var/empty"
    echo "mkdir /run"
    echo "mkdir /run/sshd"
    echo "mkdir /usr/share"
    echo "mkdir /usr/share/empty.sshd"
    echo "mkdir /root"
    echo "mkdir /root/.ssh"
    if [ -f "$STAGING/root/.ssh/authorized_keys" ]; then
      echo "rm /root/.ssh/authorized_keys"
      echo "write $STAGING/root/.ssh/authorized_keys /root/.ssh/authorized_keys"
    fi
    if [ -f "$STAGING/root/.drirc" ]; then
      echo "rm /root/.drirc"
      echo "write $STAGING/root/.drirc /root/.drirc"
    fi

    for f in "$STAGING"/lib/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /lib/$bname"
        echo "write $f /lib/$bname"
        echo "rm /usr/lib/$bname"
        echo "write $f /usr/lib/$bname"
      fi
    done
    for f in "$STAGING"/usr/lib/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /usr/lib/$bname"
        echo "write $f /usr/lib/$bname"
        echo "rm /lib/$bname"
        echo "write $f /lib/$bname"
      fi
    done
    for f in "$STAGING"/lib64/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /lib64/$bname"
        echo "write $f /lib64/$bname"
      fi
    done
    # usr-merge style dedupe (second sync block): drop the /lib duplicates so
    # a soname exists at exactly one path (see the first block's note).
    if [ -d "$STAGING/lib" ]; then
      for f in $(ls "$STAGING"/lib); do
        echo "rm /lib/$f"
      done
    fi
    for f in "$STAGING"/etc/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /etc/$bname"
        echo "write $f /etc/$bname"
      fi
    done
    for f in "$STAGING"/etc/ssh/*; do
      if [ -f "$f" ]; then
        bname=$(basename "$f")
        echo "rm /etc/ssh/$bname"
        echo "write $f /etc/ssh/$bname"
      fi
    done
    if [ -f "$STAGING/etc/ssl/certs/ca-certificates.crt" ]; then
      echo "rm /etc/ssl/certs/ca-certificates.crt"
      echo "write $STAGING/etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt"
    fi
    if [ -f "$STAGING/usr/lib/locale/locale-archive" ]; then
      echo "mkdir /usr/lib/locale"
      echo "rm /usr/lib/locale/locale-archive"
      echo "write $STAGING/usr/lib/locale/locale-archive /usr/lib/locale/locale-archive"
    fi
for bin in curl wget ssh sshd ssh-keygen mpv openssl micropython mp_https_probe.py mp_nb_probe.py draginit mywima zellij foot sdl_vulkan_test pure_vulkan_test firefox dbus-daemon dbus-send xdg-portal aplay arecord amixer speaker-test pipewire wireplumber pipewire-pulse pw-cat pw-cli bwrap login start-session webkit_mini gtk_mini input_r4_probe; do
      # Symlinks must be created as symlinks: debugfs write materializes
      # the target content as a regular file, breaking /proc/self/exe
      # resolution (Firefox XPCOMGlueLoad derives libxul's dir from it).
      if [ -L "$STAGING/usr/bin/$bin" ]; then
        echo "rm /usr/bin/$bin"
        echo "symlink /usr/bin/$bin $(readlink "$STAGING/usr/bin/$bin")"
      elif [ -f "$STAGING/usr/bin/$bin" ]; then
        echo "rm /usr/bin/$bin"
        echo "write $STAGING/usr/bin/$bin /usr/bin/$bin"
      fi
      if [ -L "$STAGING/usr/sbin/$bin" ]; then
        echo "rm /usr/sbin/$bin"
        echo "symlink /usr/sbin/$bin $(readlink "$STAGING/usr/sbin/$bin")"
      elif [ -f "$STAGING/usr/sbin/$bin" ]; then
        echo "rm /usr/sbin/$bin"
        echo "write $STAGING/usr/sbin/$bin /usr/sbin/$bin"
      fi
    done
    # zellij and foot also need to be reachable as bare names, since users
    # type `zellij` not `/usr/bin/zellij` and the guest shell does not always
    # have /usr/bin on its PATH.
    for bin in zellij foot; do
      if [ -f "$STAGING/usr/bin/$bin" ]; then
        echo "rm /bin/$bin"
        echo "write $STAGING/usr/bin/$bin /bin/$bin"
      fi
    done
    for bin in draginit mywima; do
      if [ -f "$STAGING/usr/bin/$bin" ]; then
        echo "rm /bin/$bin"
        echo "write $STAGING/usr/bin/$bin /bin/$bin"
      fi
    done
    if [ -d "$STAGING/usr/lib/ssh" ]; then
      for f in "$STAGING"/usr/lib/ssh/*; do
        if [ -f "$f" ]; then
          bname=$(basename "$f")
          echo "rm /usr/lib/ssh/$bname"
          echo "write $f /usr/lib/ssh/$bname"
        fi
      done
    fi
  } > "$BATCH"
  # Remove every draginit unit already in the image before writing the new set.
  # disk.img is persistent and this sync only ever *adds* files, so renaming a
  # unit (e.g. 50-mywima -> 10-mywima, so the compositor starts before its
  # clients) left the old file in place and draginit started each daemon twice.
  # Staging is cleaned, but the image was not, so the deletion belongs here.
  for u in $(debugfs -R "ls /etc/draginit" "$ROOT/disk.img" 2>/dev/null \
             | tr ' ' '\n' | grep '\.toml$'); do
    echo "rm /etc/draginit/$u"
  done >> "$BATCH"
  for u in "$STAGING"/etc/draginit/*.toml; do
    [ -f "$u" ] || continue
    bname=$(basename "$u")
    echo "rm /etc/draginit/$bname"
    echo "write $u /etc/draginit/$bname"
  done >> "$BATCH"
  # zellij's config tree. It probes layouts/ and themes/ while loading its
  # config and rewriting it to disk; both were absent, so the probe returned
  # ENOENT and the session stopped dead before it created a pane. Stage a
  # minimal layout (one tab, one pane) so "spawning tabs" has something to
  # spawn, and a themes dir so the listing succeeds.
  #
  # The files are written here rather than pre-seeded into $STAGING, because
  # build-fs cleans $STAGING on entry -- anything copied in beforehand is gone
  # by the time this runs.
  ZJ_SRC="$ROOT/initrd/zellij-config"
  if [ -d "$ZJ_SRC" ]; then
    echo "mkdir /root/.config/zellij"
    for sub in layouts themes; do
      [ -d "$ZJ_SRC/$sub" ] || continue
      echo "mkdir /root/.config/zellij/$sub"
      for f in "$ZJ_SRC/$sub"/*; do
        [ -f "$f" ] || continue
        bname=$(basename "$f")
        echo "rm /root/.config/zellij/$sub/$bname"
        echo "write $f /root/.config/zellij/$sub/$bname"
      done
    done
  fi >> "$BATCH"
  debugfs -w -f "$BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
  rm -f "$BATCH"
  for f in webkit_mini fork_test clone_test sig_test test_musl test_tokio hello \
           libinput_test libevdev_test input_test epoll_input_test vfstest \
           mmap_test eventfd_test epoll_test timerfd_test \
           mprotect_fault_test fpu_concurrency_test efault_security_test \
           ext4test privdrop gbmscanout rainbow drm_event_test netprobe dnstest dnsprobe2 inotify_probe nbprobe leakprobe virglprobe gbmprobe gbm_test_guest mesarepro ptyprobe pcm_test usb_storage_probe msc_hotplug_probe syncfile_probe vkprobe drmprobe \
           ptyrun socktest sleep player kms_player mkdirtest ptyposixtest jobctltest jobctltest_stop rawttytest tmpfsw procstress tmux ltp_mmap ltp_mremap ltp_mprotect ltp_sem ltp_preadv2 ltp_msgshm ltp_memadv ltp_futex ltp_pipe ltp_epoll ltp_eventfd ltp_fcntl ltp_mq ltp_signal ltp_proc ltp_time ltp_fs ltp_socket ltp_cred mq_probe v2shoot_probe mounttest mountapi_test flip_test vulkansmoke ptrace_test signalfd_probe clone3_probe fbdev_probe reboot_magic_probe input_ts_probe fifo_probe hda_probe uaudio_probe ipv6_probe camera_probe vfat_probe regs_canary eventfd_poll_probe signalfd_poll_probe coh_lifetime_probe exe_probe xul_probe; do
    [ -f "$ROOT/initrd/$f" ] && {
      _r="initrd/$f"
      _sig=$(awk -F '\t' -v p="$_r" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD" 2>/dev/null || true)
      _nsig=$(awk -F '\t' -v p="$_r" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new" 2>/dev/null || true)
      if [ "$_sig" = "$_nsig" ] && [ -n "$_sig" ]; then
        : # unchanged, skip
      else
        debugfs -w -R "rm /usr/bin/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "write $ROOT/initrd/$f /usr/bin/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "rm /$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "write $ROOT/initrd/$f /$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      fi
    }
  done
  # niri compositor binary (host-built in ~/Downloads/niri-bin, staged into
  # $STAGING/usr/bin/niri above; the disk image is patched per file).
  if [ -f "$STAGING/usr/bin/niri" ]; then
    # Unconditional (not manifest-guarded): the first staging build committed
    # niri's hash to the manifest before this write existed, which would
    # otherwise skip the write forever.
    debugfs -w -R "rm /usr/bin/niri" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/niri /usr/bin/niri" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "mkdir /etc/niri" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /etc/niri/config.kdl" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/etc/niri/config.kdl /etc/niri/config.kdl" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/usr/bin/grim" ]; then
    debugfs -w -R "rm /usr/bin/grim" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/grim /usr/bin/grim" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # nginx config, static root and temp paths (handoff.md §1.6). The disk image
  # is patched per file, not rebuilt from $STAGING, so each one is copied here.
  for d in /etc/nginx /etc/nginx/logs /usr/share/nginx /usr/share/nginx/html \
           /usr/share/nginx/tmp /usr/share/nginx/tmp/client_body \
           /usr/share/nginx/tmp/proxy /usr/share/nginx/tmp/fastcgi \
           /usr/share/nginx/tmp/uwsgi /usr/share/nginx/tmp/scgi; do
    debugfs -w -R "mkdir $d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  done
  if [ -f "$STAGING/etc/nginx/nginx.conf" ]; then
    debugfs -w -R "rm /etc/nginx/nginx.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/etc/nginx/nginx.conf /etc/nginx/nginx.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  : > "$STAGING/etc/nginx/logs/error.log"
  debugfs -w -R "rm /etc/nginx/logs/error.log" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $STAGING/etc/nginx/logs/error.log /etc/nginx/logs/error.log" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/nginx/html" ]; then
    for f in "$STAGING/usr/share/nginx/html"/*; do
      [ -f "$f" ] || continue
      _b=$(basename "$f")
      debugfs -w -R "rm /usr/share/nginx/html/$_b" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $f /usr/share/nginx/html/$_b" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/libinput" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -d "$STAGING/usr/share/libinput" ]; then
    for f in $(ls "$STAGING/usr/share/libinput"); do
      debugfs -w -R "write $STAGING/usr/share/libinput/$f /usr/share/libinput/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/glvnd" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/glvnd/egl_vendor.d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/vulkan" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/vulkan/icd.d" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/usr/share/vulkan/icd.d/virtio_icd.json" ] && { debugfs -w -R "rm /usr/share/vulkan/icd.d/virtio_icd.json" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/share/vulkan/icd.d/virtio_icd.json /usr/share/vulkan/icd.d/virtio_icd.json" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  debugfs -w -R "mkdir /etc/mpv" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/etc/mpv/mpv.conf" ] && { debugfs -w -R "rm /etc/mpv/mpv.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/etc/mpv/mpv.conf /etc/mpv/mpv.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  debugfs -w -R "mkdir /etc/fonts" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/etc/fonts/fonts.conf" ] && { debugfs -w -R "rm /etc/fonts/fonts.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/etc/fonts/fonts.conf /etc/fonts/fonts.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  debugfs -w -R "mkdir /usr/share/fonts" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/fonts/truetype" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /usr/share/dbus-1" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/usr/share/dbus-1/session.conf" ] && { debugfs -w -R "rm /usr/share/dbus-1/session.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/share/dbus-1/session.conf /usr/share/dbus-1/session.conf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # ALSA config
  if [ -d "$STAGING/usr/share/alsa" ]; then
    # Create directory structure first
    find "$STAGING/usr/share/alsa" -type d | while read d; do
        rel="${d#$STAGING/}"
        [ "$rel" = "usr/share/alsa" ] && continue
        debugfs -w -R "mkdir $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
    # Then write all files
    find "$STAGING/usr/share/alsa" -type f | while read f; do
        rel="${f#$STAGING/}"
        debugfs -w -R "write $f $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  debugfs -w -R "mkdir /usr/share/fonts/truetype/noto" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf" ] && { debugfs -w -R "rm /usr/share/fonts/truetype/noto/NotoSans-Regular.ttf" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf /usr/share/fonts/truetype/noto/NotoSans-Regular.ttf" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  if [ -d "$STAGING/usr/share/glvnd/egl_vendor.d" ]; then
    for f in $(ls "$STAGING/usr/share/glvnd/egl_vendor.d"); do
      debugfs -w -R "rm /usr/share/glvnd/egl_vendor.d/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/usr/share/glvnd/egl_vendor.d/$f /usr/share/glvnd/egl_vendor.d/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
  fi
  # Firefox libraries and data (binary itself is synced by the BATCH
  # bin list above; these are the private lib dirs and /usr/share payloads).
  for epidir in usr/lib/firefox usr/lib/chromium; do
    if [ -d "$STAGING/$epidir" ]; then
      find "$STAGING/$epidir" -type d | while read d; do
        rel="${d#$STAGING/}"
        debugfs -w -R "mkdir $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
      done
      find "$STAGING/$epidir" -type f | while read f; do
        rel="${f#$STAGING/}"
        debugfs -w -R "rm $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
        debugfs -w -R "write $f $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
      done
    fi
  done
  for epifile in usr/share/glib-2.0/schemas/org.gnome.desktop.background.gschema.xml \
                 usr/share/glib-2.0/schemas/org.gnome.desktop.enums.xml \
                 usr/share/glib-2.0/schemas/gschemas.compiled \
                 ; do
    if [ -f "$STAGING/$epifile" ]; then
      epidir=$(dirname "$epifile")
      debugfs -w -R "mkdir $epidir" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "rm $epifile" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $STAGING/$epifile $epifile" "$ROOT/disk.img" >/dev/null 2>&1 || true
    fi
  done
  # Sync XKB keymap config (xkeyboard-config-2) - required by libxkbcommon
  if [ -d "$STAGING/usr/share/xkeyboard-config-2" ]; then
    debugfs -w -R "mkdir /usr/share/xkeyboard-config-2" "$ROOT/disk.img" >/dev/null 2>&1 || true
    for d in compat geometry keycodes rules symbols types; do
      debugfs -w -R "mkdir /usr/share/xkeyboard-config-2/$d" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
    cp -r "$STAGING/usr/share/xkeyboard-config-2/." /tmp/xkb-staging/ 2>/dev/null || (rm -rf /tmp/xkb-staging && cp -r "$STAGING/usr/share/xkeyboard-config-2" /tmp/xkb-staging)
    find /tmp/xkb-staging -type f | while read -r f; do
      rel="${f#/tmp/xkb-staging/}"
      debugfs -w -R "rm /usr/share/xkeyboard-config-2/$rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
      debugfs -w -R "write $f /usr/share/xkeyboard-config-2/$rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
    rm -rf /tmp/xkb-staging
  fi
  if [ -d "$STAGING/usr/share/X11/xkb" ]; then
    debugfs -w -R "mkdir /usr/share/X11/xkb" "$ROOT/disk.img" >/dev/null 2>&1 || true
    # Use batch file for reliability with many files
    BATCH="/tmp/xkb-sync-$$.cmd"
    { echo "mkdir /usr/share/X11/xkb";
      find "$STAGING/usr/share/X11/xkb" -type f | while read -r f; do
        rel="${f#$STAGING/usr/share/X11/xkb/}"
        d="$(dirname "/usr/share/X11/xkb/$rel")"
        echo "mkdir $d" 2>/dev/null
        echo "rm /usr/share/X11/xkb/$rel"
        echo "write $f /usr/share/X11/xkb/$rel"
      done; } > "$BATCH"
    debugfs -w -f "$BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$BATCH"
  fi
  # Sync cursor themes - required for compositor cursor rendering
  # Terminfo database (for tmux, ncurses apps)
  if [ -d "$STAGING/usr/share/terminfo" ]; then
    debugfs -w -R "mkdir /usr/share/terminfo" "$ROOT/disk.img" >/dev/null 2>&1 || true
    for dir in $(ls "$STAGING/usr/share/terminfo"); do
      debugfs -w -R "mkdir /usr/share/terminfo/$dir" "$ROOT/disk.img" >/dev/null 2>&1 || true
      for f in $(ls "$STAGING/usr/share/terminfo/$dir"); do
        debugfs -w -R "write $STAGING/usr/share/terminfo/$dir/$f /usr/share/terminfo/$dir/$f" "$ROOT/disk.img" >/dev/null 2>&1 || true
      done
    done
  fi
  # termcap (legacy)
  if [ -f "$STAGING/etc/termcap" ]; then
    debugfs -w -R "rm /etc/termcap" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/etc/termcap /etc/termcap" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -d "$STAGING/usr/share/icons" ]; then
    BATCH="/tmp/cursor-sync-$$.cmd"
    { echo "mkdir /usr/share/icons";
      for theme in default Adwaita; do
        if [ -d "$STAGING/usr/share/icons/$theme" ]; then
          echo "mkdir /usr/share/icons/$theme"
          echo "mkdir /usr/share/icons/$theme/cursors"
          [ -f "$STAGING/usr/share/icons/$theme/index.theme" ] && echo "write $STAGING/usr/share/icons/$theme/index.theme /usr/share/icons/$theme/index.theme"
          if [ -d "$STAGING/usr/share/icons/$theme/cursors" ]; then
            find "$STAGING/usr/share/icons/$theme/cursors" -type f | while read -r f; do
              base="$(basename "$f")"
              echo "rm /usr/share/icons/$theme/cursors/$base"
              echo "write $f /usr/share/icons/$theme/cursors/$base"
            done
          fi
        fi
      done; } > "$BATCH"
    debugfs -w -f "$BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$BATCH"
  fi
  debugfs -w -R "rm /test_mode" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /run" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/.config" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/.config/mywima" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/.config/mwm" "$ROOT/disk.img" >/dev/null 2>&1 || true
  [ -f "$STAGING"/root/.config/mywima/config.toml ] && { debugfs -w -R "rm /root/.config/mywima/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/root/.config/mywima/config.toml /root/.config/mywima/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING"/root/.config/mwm/config.toml ] && { debugfs -w -R "rm /root/.config/mwm/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/root/.config/mwm/config.toml /root/.config/mwm/config.toml" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # Wallpaper sync to ext2 disk
  debugfs -w -R "mkdir /root/Pictures" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "mkdir /root/Pictures/Wallpapers" "$ROOT/disk.img" >/dev/null 2>&1 || true
  if [ -f "$STAGING/root/Pictures/Wallpapers/random_wallpaper.png" ]; then
    debugfs -w -R "rm /root/Pictures/Wallpapers/random_wallpaper.png" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/root/Pictures/Wallpapers/random_wallpaper.png /root/Pictures/Wallpapers/random_wallpaper.png" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg" ]; then
    debugfs -w -R "rm /root/Pictures/Wallpapers/random_wallpaper.jpg" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/root/Pictures/Wallpapers/random_wallpaper.jpg /root/Pictures/Wallpapers/random_wallpaper.jpg" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/bin/sh" ]; then debugfs -w -R "rm /bin/sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/sh /bin/sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/bin/bash" ]; then debugfs -w -R "rm /bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/bash /bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/usr/bin/bash" ]; then debugfs -w -R "rm /usr/bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/bash /usr/bin/bash" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/bin/dash" ]; then debugfs -w -R "rm /bin/dash" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/dash /bin/dash" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  if [ -f "$STAGING/bin/ptyrun" ]; then debugfs -w -R "rm /bin/ptyrun" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/ptyrun /bin/ptyrun" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  for applet in busybox mount mkdir umount cat; do
    if [ -f "$STAGING/bin/$applet" ]; then debugfs -w -R "rm /bin/$applet" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/$applet /bin/$applet" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  done
  if [ -f "$STAGING/bin/sleep" ]; then debugfs -w -R "rm /bin/sleep" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/sleep /bin/sleep" "$ROOT/disk.img" >/dev/null 2>&1 || true; fi
  [ -f "$STAGING/bin/ls" ] && { debugfs -w -R "rm /bin/ls" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/ls /bin/ls" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/seatd" ] && { debugfs -w -R "rm /usr/bin/seatd" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/seatd /usr/bin/seatd" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/bin/init.sh" ] && { debugfs -w -R "rm /bin/init.sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/bin/init.sh /bin/init.sh" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/draginit" ] && { debugfs -w -R "rm /usr/bin/draginit" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/draginit /usr/bin/draginit" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # Module self-test fixture (docs/module-system.md §8.1 phase 2). The kernel
  # reads this at boot to prove the ELF validator agrees with a file our own
  # toolchain produces. Staged into disk.img, not just the tar initrd, because
  # the self-check runs after mount_root.
  if [ -f "$STAGING/modules/fixture.o" ]; then
    debugfs -w -R "mkdir /modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /modules/fixture.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/modules/fixture.o /modules/fixture.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    echo "[INFO]: module fixture written to disk.img:/modules/fixture.o"
  fi
  if [ -f "$STAGING/modules/unresolvable.o" ]; then
    debugfs -w -R "mkdir /modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /modules/unresolvable.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/modules/unresolvable.o /modules/unresolvable.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    echo "[INFO]: module unresolvable fixture written to disk.img:/modules/unresolvable.o"
  fi
  if [ -f "$STAGING/modules/consumer.o" ]; then
    debugfs -w -R "mkdir /modules" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /modules/consumer.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/modules/consumer.o /modules/consumer.o" "$ROOT/disk.img" >/dev/null 2>&1 || true
    echo "[INFO]: module consumer fixture written to disk.img:/modules/consumer.o"
  fi
  debugfs -w -R "mkdir /etc/draginit" "$ROOT/disk.img" >/dev/null 2>&1 || true
  for f in "$STAGING"/etc/draginit/*.toml; do
    [ -f "$f" ] || continue
    bname=$(basename "$f")
    debugfs -w -R "rm /etc/draginit/$bname" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $f /etc/draginit/$bname" "$ROOT/disk.img" >/dev/null 2>&1 || true
  done
  [ -f "$STAGING/usr/bin/mywima" ] && { debugfs -w -R "rm /usr/bin/mywima" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/mywima /usr/bin/mywima" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/socktest" ] && { debugfs -w -R "rm /usr/bin/socktest" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/socktest /usr/bin/socktest" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/inputtest" ] && { debugfs -w -R "rm /usr/bin/inputtest" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/inputtest /usr/bin/inputtest" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/usr/bin/kms_player" ] && { debugfs -w -R "rm /usr/bin/kms_player" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/kms_player /usr/bin/kms_player" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  if [ -f "$STAGING/usr/bin/player" ]; then
    debugfs -w -R "rm /usr/bin/player" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/player /usr/bin/player" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /usr/bin/mplayer" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/player /usr/bin/mplayer" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/usr/bin/wl_player" ]; then
    debugfs -w -R "rm /usr/bin/wl_player" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/wl_player /usr/bin/wl_player" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$ROOT/video.mp4" ] && command -v ffmpeg >/dev/null 2>&1; then
    if [ ! -f "$ROOT/initrd/video.vid" ] || [ "$(head -c 4 "$ROOT/initrd/video.vid")" != "DRGJ" ]; then
      python3 "$ROOT/initrd/mkdrgj.py" "$ROOT/video.mp4" "$ROOT/initrd/video.vid" \
        && echo "[build-fs] DRGJ color video generated"
    fi
  fi
  if [ -f "$ROOT/initrd/video.vid" ]; then
    debugfs -w -R "rm /video.vid" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $ROOT/initrd/video.vid /video.vid" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$ROOT/initrd/video.mp4" ]; then
    debugfs -w -R "rm /video.mp4" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $ROOT/initrd/video.mp4 /video.mp4" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  [ -f "$STAGING/vidtest.rgb32" ] && { debugfs -w -R "rm /vidtest.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/vidtest.rgb32 /vidtest.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/clip.rgb32" ] && { debugfs -w -R "rm /clip.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/clip.rgb32 /clip.rgb32" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  [ -f "$STAGING/clip.pcm" ] && { debugfs -w -R "rm /clip.pcm" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/clip.pcm /clip.pcm" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  # Sync terminal binaries + GL probes to disk.img
  for tbin in foot weston-terminal footclient kitty es2gears_wayland es2_info mpv fixed_size_test; do
    [ -f "$STAGING/usr/bin/$tbin" ] && { debugfs -w -R "rm /usr/bin/$tbin" "$ROOT/disk.img" >/dev/null 2>&1 || true; debugfs -w -R "write $STAGING/usr/bin/$tbin /usr/bin/$tbin" "$ROOT/disk.img" >/dev/null 2>&1 || true; }
  done
  # Also ensure /usr/bin/foot exists on disk if we built minimal client at /tmp/foot fallback
  if [ -f "$STAGING/usr/bin/foot" ]; then
    debugfs -w -R "rm /usr/bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/foot /usr/bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "rm /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/usr/bin/foot /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  if [ -f "$STAGING/bin/foot" ]; then
    debugfs -w -R "rm /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $STAGING/bin/foot /bin/foot" "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
  # (curl/wget/ssh/sshd/ca-certs/resolv.conf already synced via batch block above)

  # Reconcile metadata after the debugfs writes above.
  #
  # debugfs implements `rm` + `write` as a real unlink followed by a fresh
  # allocation, so replacing a file orphans its old inode and leaves the group
  # bitmaps and descriptor counts describing the pre-write state. One -fy pass
  # reconnects or frees those inodes and rebuilds the summaries.
  #
  # This must run last. It is also what makes the image safe to ship as a stock
  # modern ext4: metadata_csum and metadata_csum_seed stay enabled (what
  # mkfs.ext4 produces by default) because the DragOS ext4 driver implements
  # those checksums on every write path -- inode, directory block, group
  # descriptor, bitmaps and superblock.
  if command -v e2fsck >/dev/null 2>&1; then
    e2fsck -fy "$ROOT/disk.img" >/dev/null 2>&1 || true
  fi
fi

# ── disk2.img: second ext4 image for mount(2) loopback testing ─────────────
# Swap file for swapon/swapoff tests. Created once, non-sparse, so the
# ext4 swap_geometry helper sees contiguous 4 KiB blocks.
if [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null 2>&1; then
  if ! debugfs -R "stat /swap.img" "$ROOT/disk.img" 2>/dev/null | grep -q "Type: regular"; then
    mkdir -p /tmp/opencode
    SWAP_TMP=/tmp/opencode/swap.img
    head -c 33554432 /dev/urandom > "$SWAP_TMP"
    debugfs -w -R "rm /swap.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $SWAP_TMP /swap.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
    rm -f "$SWAP_TMP"
    echo "[build-fs] swap.img staged into disk.img"
  fi
fi

DISK2="$ROOT/disk2.img"
if [ ! -f "$DISK2" ] && command -v mke2fs >/dev/null 2>&1; then
  S2=$(mktemp -d)
  printf 'MOUNT_SENTINEL\n' > "$S2/hello.txt"
  if mke2fs -q -t ext4 -F -b 4096 -d "$S2" "$DISK2" 8192 >/dev/null 2>&1; then
    echo "[build-fs] disk2.img built (8192 x 4K blocks)"
  else
    echo "[build-fs] WARNING: mke2fs failed for disk2.img"
  fi
  rm -rf "$S2"
fi
if [ -f "$DISK2" ] && [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null 2>&1; then
  debugfs -w -R "rm /disk2.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $DISK2 /disk2.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  echo "[build-fs] disk2.img staged at /disk2.img"
fi

# ── fat32.img: FAT32 image for the vfat driver probe (mount loopback) ─────
FAT32="$ROOT/fat32.img"
if [ ! -f "$FAT32" ] && command -v mkfs.vfat >/dev/null 2>&1; then
  rm -f "$FAT32"
  if mkfs.vfat -F 32 -n DRAGOS -C "$FAT32" 65536 >/dev/null 2>&1; then
    echo "[build-fs] fat32.img built (64 MiB FAT32)"
  else
    echo "[build-fs] WARNING: mkfs.vfat failed for fat32.img"
  fi
fi
if [ -f "$FAT32" ] && [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null 2>&1; then
  debugfs -w -R "rm /fat.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $FAT32 /fat.img" "$ROOT/disk.img" >/dev/null 2>&1 || true
  echo "[build-fs] fat32.img staged at /fat.img"
fi

# Add mywima compositor
if [ -f "$STAGING/bin/mywima" ]; then
    chmod +x "$STAGING/bin/mywima" 2>/dev/null || true
    echo "[INFO]: mywima compositor staged in /bin"
fi

# Firefox browser (pre-built from Arch package)
FIREFOX_SRC=/home/jyash8/Downloads/firefox-extract
if [ -d "$FIREFOX_SRC/usr/lib/firefox" ]; then
    mkdir -p "$STAGING"/usr/lib/firefox
    cp -rp "$FIREFOX_SRC"/usr/lib/firefox/* "$STAGING"/usr/lib/firefox/
    mkdir -p "$STAGING"/usr/bin
    ln -sf ../lib/firefox/firefox-bin "$STAGING"/usr/bin/firefox
    chmod +x "$STAGING"/usr/bin/firefox
    echo "[build-fs] Firefox browser staged"

    # Also write Firefox directory tree to disk.img (best-effort)
    if [ -d "$STAGING/usr/lib/firefox" ]; then
        echo "[build-fs] Staging Firefox directory tree to disk.img (large)..."
        find "$STAGING/usr/lib/firefox" -type d | while read -r d; do
            rel="${d#$STAGING/}"
            debugfs -w -R "mkdir $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
        done
        find "$STAGING/usr/lib/firefox" -type f | while read -r f; do
            rel="${f#$STAGING/}"
            _sig=$(awk -F '\t' -v p="$rel" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD" 2>/dev/null || true)
            _nsig=$(awk -F '\t' -v p="$rel" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new" 2>/dev/null || true)
            if [ "$_sig" = "$_nsig" ] && [ -n "$_sig" ]; then
                : # unchanged, skip this file
            else
                debugfs -w -R "write $f $rel" "$ROOT/disk.img" >/dev/null 2>&1 || true
            fi
        done
        # Launcher
        if [ -f "$STAGING/usr/bin/firefox" ]; then
            _rel="usr/bin/firefox"
            _sig=$(awk -F '\t' -v p="$_rel" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD" 2>/dev/null || true)
            _nsig=$(awk -F '\t' -v p="$_rel" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new" 2>/dev/null || true)
            if [ "$_sig" != "$_nsig" ] || [ -z "$_sig" ]; then
                debugfs -w -R "rm /usr/bin/firefox" "$ROOT/disk.img" >/dev/null 2>&1 || true
                debugfs -w -R "write $STAGING/usr/bin/firefox /usr/bin/firefox" "$ROOT/disk.img" >/dev/null 2>&1 || true
            fi
        fi
        echo "[build-fs] Firefox directory tree staged"
    fi
fi

# ── Differential manifest (only apply changed files to disk.img) ─────────────
# Save the previous manifest (if any) and generate a fresh one from the staging
# tree.  Each line is: <relative_path>\t<size>\t<mtime>.  A file is skipped on
# the write into disk.img when its previous entry matches the new one, so a
# re-run with nothing changed is effectively instant.
MANIFEST="$ROOT/.build-fs.manifest"
MANIFEST_OLD="$ROOT/.build-fs.manifest.old"
if [ -f "$MANIFEST" ]; then
    cp -p "$MANIFEST" "$MANIFEST_OLD"
else
    rm -f "$MANIFEST_OLD"
    touch "$MANIFEST_OLD"
fi

# Stage git-managed kernel? no.  Build the new manifest (relative paths only).
find "$STAGING" -type f -print0 | xargs -0 -r sha256sum 2>/dev/null | \
  awk '{ h=$1; $1=""; sub(/^  /,""); p=$0; printf "%s\t", p }' >/dev/null 2>&1
# Build manifest as "<rel>\t<size>\t<sha256>" for every staged file.
: # (already generated)
# Manifest already generated earlier this run.

# Helper: look up a file's signature in manifest given its relative path.
_manifest_sig() {
    # arg1 = relative path
    awk -F '\t' -v p="$1" '$1==p {print $2":"$3; exit}' "$MANIFEST_OLD"
}
_manifest_sig_new() {
    awk -F '\t' -v p="$1" '$1==p {print $2":"$3; exit}' "$ROOT/.build-fs.manifest.new"
}

# Deletions: paths present in the OLD manifest but absent now -> rm from disk.img.
if [ -f "$MANIFEST" ]; then
    comm -23 <(awk -F '\t' '{print $1}' "$MANIFEST_OLD") \
             <(awk -F '\t' '{print $1}' "$ROOT/.build-fs.manifest.new") 2>/dev/null \
    | while read -r p; do
        [ -z "$p" ] && continue
        debugfs -w -R "rm /$p" "$ROOT/disk.img" >/dev/null 2>&1 || true
    done
fi

# Move new manifest into place at end (rename happens below after all writes).


# Every binary referenced by a draginit unit, plus the compositor, must exist.
#
# A unit whose path is missing does not fail the build — it fails at runtime,
# once per boot, as `[execve] lookup failed for /usr/bin/ptyrun` and
# `[draginit] shell (pid 6) exited (exit 127)`. That cost a long debugging
# detour: the session had no shell and no terminal, so the compositor was the
# only thing running and it looked like a graphics fault. Derive the list from
# the units themselves so it cannot drift from what is actually started.
#
# The check is a warning, not an error: a host legitimately may lack a
# terminal. But it prints the exact missing paths and the units that want them,
# at build time, where someone is actually looking.
# ── Generic symlink reconciliation ──────────────────────────────────────
# debugfs `write` materializes symlink targets as regular files, and the
# find-based syncs above use `-type f`, so staging symlinks outside the
# BATCH bin list never became links in the image (they survived only as
# leftovers from the original mkfs-style population). Recreate every
# staging symlink as a real symlink in one batch, after all staging
# mutations (including both Firefox blocks above) are complete.
if [ -f "$ROOT/disk.img" ] && command -v debugfs >/dev/null; then
  SYMLINK_BATCH="/tmp/dragos-symlink-sync-$$.cmd"
  : > "$SYMLINK_BATCH"
  find "$STAGING" -type l -print0 | while IFS= read -r -d '' f; do
    rel="${f#$STAGING/}"
    tgt=$(readlink "$f")
    case "$rel" in
      *[[:space:]]*) echo "[build-fs] WARN: skipping symlink with whitespace in path: /$rel" >&2; continue ;;
    esac
    case "$tgt" in
      *[[:space:]]*) echo "[build-fs] WARN: skipping symlink with whitespace in target: /$rel -> $tgt" >&2; continue ;;
    esac
    dtype=$(debugfs -R "stat /$rel" "$ROOT/disk.img" 2>/dev/null | sed -n 's/.*Type: \([a-z]*\).*/\1/p')
    [ "$dtype" = "directory" ] && continue
    dir=$(dirname "$rel")
    while [ "$dir" != "." ]; do printf 'mkdir /%s\n' "$dir" >> "$SYMLINK_BATCH"; dir=$(dirname "$dir"); done
    printf 'rm /%s\nsymlink /%s %s\n' "$rel" "$rel" "$tgt" >> "$SYMLINK_BATCH"
  done
  debugfs -w -f "$SYMLINK_BATCH" "$ROOT/disk.img" >/dev/null 2>&1 || true
  rm -f "$SYMLINK_BATCH"
  e2fsck -fy "$ROOT/disk.img" >/dev/null 2>&1 || true
fi
}

# The mirror swallows every debugfs error, so a partial sync is only
# detectable by its result. Run it, verify the sentinels, retry once
# (a batch abort is not deterministic), then fail loudly rather than
# stamping - or booting - a broken image.
_sync_disk
if [ -f "$ROOT/disk.img" ] && ! _manifest_sentinel_ok; then
  echo "[build-fs] WARNING: disk.img sentinels missing after sync - retrying" >&2
  _sync_disk
fi
if [ -f "$ROOT/disk.img" ]; then
  if _manifest_sentinel_ok; then
    [ -n "$MANIFEST_HASH" ] && echo "$MANIFEST_HASH" > "$DISK_STAMP"
  else
    echo "[build-fs] ERROR: disk.img sentinels still missing after retry" >&2
    exit 1
  fi
fi

MISSING=""
for unit in "$STAGING"/etc/draginit/*.toml; do
  [ -f "$unit" ] || continue
  upath=$(sed -n 's/^path[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' "$unit" | head -1)
  [ -n "$upath" ] || continue
  [ -x "$STAGING$upath" ] || MISSING="$MISSING\n  $(basename "$unit") -> $upath"
done
if [ -n "$MISSING" ]; then
  echo ""
  echo "[build-fs] WARNING: draginit units reference binaries that are NOT staged:" >&2
  printf "$MISSING\n" >&2
  echo "[build-fs]   These will fail at exec with 'lookup failed' and exit 127." >&2
  echo "[build-fs]   Either build the binary, or remove the unit from the image." >&2
  echo ""
fi
