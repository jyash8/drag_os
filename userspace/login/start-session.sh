#!/bin/sh
# start-session -- per-user graphical session launcher.
#
# Installed as /usr/bin/start-session and exec'd by login(1) after it has
# authenticated the user and dropped to that account's uid/gid. It starts the
# mywima compositor, waits (bounded) for its Wayland socket, launches a
# terminal on it, and stays in the foreground for as long as they run.
#
# Everything here runs as the logged-in user: no root privilege is assumed or
# requested. Strict POSIX sh on purpose (the guest's /bin/sh is bash today,
# but this script needs nothing beyond the standard).

set -u

log() { echo "start-session: $*" >&2; }

# No `id` binary in the image: $UID is set by this shell (bash), and login(1)
# always exports XDG_RUNTIME_DIR, so uid is only a last-resort fallback.
uid=${UID:-0}

# XDG_RUNTIME_DIR: the per-user directory Wayland sockets and other session
# files live in. login(1) creates it (0700, owned by the user) before the
# setuid, but recreate it if we were started some other way. umask makes
# mkdir create it 0700 from the start; the chmod is a no-op when login
# already did the right thing and fails harmlessly on someone else's dir.
runtime=${XDG_RUNTIME_DIR:-/run/user/$uid}
if [ -z "$runtime" ] || [ "$runtime" = "/run/user/" ]; then
    runtime=/run/user/$uid
fi
XDG_RUNTIME_DIR=$runtime
export XDG_RUNTIME_DIR
log "runtime=$runtime uid=$uid xdg_env=${XDG_RUNTIME_DIR:-unset}"
if ( : > "$runtime/.probe_$$" ); then log "probe-ok $runtime"; else log "probe-FAIL $runtime rc=$?"; fi
[ -w "$runtime" ] && log "runtime-writable" || log "runtime-NOT-writable"
[ -O "$runtime" ] && log "owner-is-euid" || log "OWNER-NOT-EUID"
[ -G "$runtime" ] && log "group-is-egid" || log "GROUP-NOT-EGID"
[ -x "$runtime" ] && log "x-ok" || log "X-NOT-OK"
[ -r "$runtime" ] && log "r-ok" || log "R-NOT-OK"
if [ ! -d "$runtime" ]; then
    (umask 077 && mkdir -p "$runtime")
fi
chmod 0700 "$runtime" 2>/dev/null || true

# PATH: login(1) already exported a sane one; only fill it in when absent.
PATH=${PATH:-/usr/local/bin:/usr/bin:/bin}
export PATH
# login(1) may leave HOME unset in the session environment; firefox needs it
# for its profile directory.
[ -z "$HOME" ] && export HOME=/root
# Debug hook: enable libwayland client tracing for firefox only. login scrubs
# the environment, so the toggle travels as a file created before login.
if [ -r /root/.firefox-wldebug ]; then
    FIREFOX_WLDEBUG=$(sed -n 1p /root/.firefox-wldebug)
    export FIREFOX_WLDEBUG
fi

# The session bus, when draginit's dbus unit is up (its socket is
# $runtime/bus). Clients inherit this; mywima itself does not need it.
if [ -S "$runtime/bus" ] && [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
    DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus"
    export DBUS_SESSION_BUS_ADDRESS
fi

# mywima's environment (mirrors the old 20-mywima.toml draginit unit):
#   LIBGL_DRIVERS_PATH / GBM_* / LD_LIBRARY_PATH -- Mesa and GBM discovery
#   MESA_LOADER_DRIVER_OVERRIDE=swrast + GALLIUM_DRIVER=softpipe -- software GL
#   LP_NATIVE_VECTOR_WIDTH=128 -- llvmpipe's AVX2 gather codegen does a wild read
#   MYWIMA_DAMAGE_LOG=1 -- per-frame [kms-damage] diagnostics on the console
export LIBGL_DRIVERS_PATH=/usr/lib/dri
export GBM_BACKEND=dri
export GBM_BACKENDS_PATH=/usr/lib/gbm
# /lib and /usr/lib both hold copies of every library (different inodes:
# the disk sync writes each staged lib to BOTH paths), and ld.so can then map
# one soname twice, tripping `_dl_check_map_versions: needed != NULL' in
# firefox. Search ONE directory only: the sync guarantees /usr/lib has every
# lib the staged /lib had (it writes each to both).
export LD_LIBRARY_PATH=/lib64:/usr/lib64:/usr/lib
# Deterministic gdk-pixbuf module loading: GTK aborts intermittently on icon
# load ("image_loader: {}, image_editor: {}"), and the compiled-in cache path
# search is the variable. Point it at the staged cache explicitly.
export GDK_PIXBUF_MODULE_FILE=/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache
# Software GL was forced to get a visible desktop while the virgl UI blit is
# broken, but softpipe makes firefox's glxtest child so slow that its fixed
# poll timeout expires ("ManageChildProcess(glxtest): poll failed"). Prefer the
# real GPU driver when the virtio-gpu is present; fall back to software only
# when there is no DRM device at all.
# Software GL on purpose (measured 2026-12-18): with the virtio-gpu driver
# the window is BLACK even though the host texture holds the frame
# ([xfer-diag]) -- QEMU's virgl UI blit is broken host-side. Software GL is
# the only configuration that actually renders the desktop to the user.
# softpipe (no JIT) is chosen over llvmpipe because llvmpipe's gather codegen
# crashes intermittently; LP_NATIVE_VECTOR_WIDTH=128 keeps the crash rarer.
export MESA_LOADER_DRIVER_OVERRIDE=swrast
export GALLIUM_DRIVER=softpipe
# Glycin (gdk-pixbuf's PNG loader) sandboxes its loader with bwrap, which
# needs user namespaces DragOS does not provide; its in-process fallback
# installs a seccomp filter that kills the app on memfd_create. Disable the
# sandbox: without user namespaces there is no sandbox to have.
export GLYCIN_DISABLE_SANDBOX=1
export LP_NATIVE_VECTOR_WIDTH=128
export MYWIMA_DAMAGE_LOG=1

# Session identity for every Wayland client in the session (foot, chromium,
# portals, toolkits). mywima sets these with setenv() in ITS OWN process, which
# only its children see; sibling processes (and anything they spawn) never do.
# XDG_SESSION_TYPE=wayland is also what toolkit ozone/platform auto-detection
# keys off, so clients pick the Wayland backend without --ozone-platform flags.
export XDG_SESSION_TYPE=wayland
export XDG_CURRENT_DESKTOP=mywima
export XDG_SESSION_DESKTOP=mywima
# USER/LOGNAME: login(1) exports both, but start-session can also be started
# directly (test shell, ssh). Chromium derives its profile dir name from $USER;
# when unset, recover it from /etc/passwd by uid instead of leaving it blank.
if [ -z "${USER:-}" ] && [ -r /etc/passwd ]; then
    USER=$(sed -n "s/^\\([^:]*\\):[^:]*:$uid:.*/\\1/p" /etc/passwd | head -n 1)
    export USER
fi
[ -n "${USER:-}" ] && export LOGNAME=${LOGNAME:-$USER}

# Start the compositor. The subshell exec's it, so mywima replaces that shell
# and $compositor_pid is the compositor itself (kill works directly).
( exec /usr/bin/mywima --kms ) &
compositor_pid=$!

terminal_pid=
cleanup() {
    [ -n "$terminal_pid" ] && kill "$terminal_pid" 2>/dev/null
    kill "$compositor_pid" 2>/dev/null
}
trap cleanup EXIT HUP INT TERM

# Bounded (30 s) wait for the Wayland socket. mywima publishes
# mywima-wayland-1.sock; wayland-1 is the compatibility name that clients
# (foot, socktest, the kernel app tests) connect to. Give up early if the
# compositor died -- waiting out the timeout would only delay the terminal.
socket=
i=0
while [ "$i" -lt 30 ]; do
    for candidate in mywima-wayland-1.sock wayland-1 wayland-0; do
        if [ -S "$runtime/$candidate" ]; then
            socket=$candidate
            break
        fi
    done
    [ -n "$socket" ] && break
    if ! kill -0 "$compositor_pid" 2>/dev/null; then
        log "mywima exited before creating a Wayland socket"
        exit 1
    fi
    sleep 1
    i=$((i + 1))
done

if [ -n "$socket" ]; then
    # libwayland resolves a relative WAYLAND_DISPLAY under XDG_RUNTIME_DIR.
    WAYLAND_DISPLAY=$socket
    export WAYLAND_DISPLAY
    if [ -z "${TERM:-}" ]; then
        TERM=xterm
        export TERM
    fi
    /usr/bin/foot &
    terminal_pid=$!
else
    log "no Wayland socket after 30s; starting without a terminal"
fi

# Stay resident for the user's session. When a terminal was started, the
# session ends with it: wait for foot specifically, then let the EXIT trap
# kill the compositor. A bare `wait` would also wait for mywima, so closing
# the terminal would leave the session (and the console) held forever.
# Without a terminal, fall back to waiting for whichever child runs.
if [ -n "$terminal_pid" ]; then
    wait "$terminal_pid"
else
    wait
fi
exit 0
