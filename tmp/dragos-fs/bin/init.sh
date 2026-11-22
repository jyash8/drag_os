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
