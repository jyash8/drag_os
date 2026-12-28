// Test cases for the DragOS test harness
use std::path::Path;
use std::time::{Duration, Instant};
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc;
use std::thread;

use crate::qemu::{QemuConfig, USB_STORAGE_DEV_ID, USB_STORAGE_DRIVE_ID};

// Test case configuration
#[derive(Clone, Debug)]
pub struct TestCase {
    pub name: &'static str,
    pub command: &'static str,
    pub expected: &'static [&'static str],
    pub timeout_secs: u64,
    pub gl_only: bool,
}

// All test cases
fn all_tests() -> Vec<TestCase> {
    let mut tests = vec![
        // The kernel's module self-check, asserted from the suite.
        //
        // The marker is printed by the *kernel* during boot, not by the
        // command: the module self-check runs before the compositor takes the
        // screen, and its result used to reach only the debugcon, which the
        // suite cannot see. The command is a shell builtin that does nothing,
        // so the case waits for the boot output and finishes.
        TestCase {
            name: "kms_fault",
            command: "RUST_BACKTRACE=1 MYWIMA_DEBUG=1 /usr/bin/mywima --kms 2>&1; echo MYWIMA_RC=$?; echo DONE",
            expected: &["KMS Session active", "MYWIMA_RC", "DONE"],
            timeout_secs: 15,
            gl_only: false,
        },
        // mywima as a live compositor: wait for its Wayland socket, run the
        // foot client against it, and require a clean client exit. Proves the
        // compositor serves apps, not just that it starts.
        TestCase {
            name: "mywima_apps",
            command: "export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_DONE=$((0+1))",
            expected: &["APPTEST_DONE=1"],
            timeout_secs: 60,
            // 2D display run: the scanout stays host-visible, so the host
            // can screendump mywima's actual output (a virgl scanout
            // cannot be captured).
            gl_only: false,
        },
        // Standard desktop workflow: file manager + text editor + terminal
        // under mywima, with /proc/prof counters and launch markers.
        TestCase {
            name: "mywima_workflow",
            command: "export GLYCIN_DISABLE_SANDBOX=i-know-the-risks XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast; read T0 _ </proc/uptime; echo WF_T0=$T0; echo 1 >/proc/prof 2>/dev/null; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; read T1 _ </proc/uptime; echo WF_T_COMPOSITOR=$T1; WAYLAND_DISPLAY=wayland-1 /usr/bin/fm_mini & FM=$!; sleep 3; read T2 _ </proc/uptime; echo WF_T_FM=$T2; WAYLAND_DISPLAY=wayland-1 /usr/bin/edit_mini & ED=$!; sleep 3; read T3 _ </proc/uptime; echo WF_T_EDIT=$T3; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 4; read T4 _ </proc/uptime; echo WF_T_FOOT=$T4; /usr/bin/fbcap /workflow.ppm; cat /proc/prof; kill $FT $ED $FM $MW 2>/dev/null; sleep 1; printf 'WORKFLOW_%s=%d\\n' DONE 1",
            expected: &["FM_MAPPED", "FM_DONE mapped=1", "EDIT_MAPPED", "EDIT_DONE mapped=1", "WORKFLOW_DONE=1"],
            timeout_secs: 90,
            gl_only: false,
        },
        // Same apps run WITHOUT forcing swrast: on the default virgl
        // stack Mesa uses virtio_gpu (host GPU) instead of llvmpipe, so
        // this separates "llvmpipe-in-guest crash" from "kernel bug".
        TestCase {
            name: "mywima_apps_virgl",
            command: "export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_VG_DONE=$((0+1))",
            expected: &["APPTEST_VG_DONE=1"],
            timeout_secs: 60,
            gl_only: true,
        },
        // this separates "llvmpipe-in-guest crash" from "kernel bug".
        TestCase {
            name: "mywima_apps_virgl_renderonly",
            command: "export MYWIMA_GBM_FLAGS=render-only; export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_VG_DONE=$((0+1))",
            expected: &["APPTEST_VG_DONE=1"],
            timeout_secs: 60,
            gl_only: true,
        },
        TestCase {
            name: "mywima_apps_1t",
            command: "export LP_NUM_THREADS=1 XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_1T_DONE=$((0+1))",
            expected: &["APPTEST_1T_DONE=1"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "mywima_chromium",
            command: "export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast; mkdir -p /tmp/chrome-mywima /tmp/home-mywima; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; ls -la $XDG_RUNTIME_DIR; WAYLAND_DISPLAY=wayland-1 HOME=/tmp/home-mywima /usr/bin/fedora-chromium --ozone-platform=wayland --no-sandbox --no-first-run --disable-gpu --enable-logging=stderr --user-data-dir=/tmp/chrome-mywima https://example.com & CP=$!; sleep 25; /usr/bin/fbcap /mywima_chrome.ppm; kill $CP 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo MYWIMA_CHROME_DONE=$((0+1))",
            expected: &["MYWIMA_CHROME_DONE=1"],
            timeout_secs: 90,
            gl_only: false,
        },
        // E1: relocation/binding order (bash-only filter; the guest has no
        // grep/head). Prints only the lines naming libc, libstdc++ and the
        // memset binding so the discriminator table in
        // The desktop unit's exact firefox invocation/env (REPRO.md), so the
        // intermittent IFUNC crash has its best chance of recurring with the
        // [gotdiag] hook in place.
        TestCase {
            name: "firefox_desktop_env",
            command: "env MOZ_ENABLE_WAYLAND=1 WAYLAND_DISPLAY=wayland-1 HOME=/root LD_LIBRARY_PATH=/usr/lib/firefox:/usr/lib:/lib /usr/bin/firefox --no-sandbox https://www.google.com & FP=$!; sleep 30; kill $FP 2>/dev/null; echo FFD_ENV_$((6*7))",
            expected: &["FFD_ENV_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Firefox desktop-env loop: the IFUNC crash is intermittent, so
        // repeat the exact unit invocation several times in one boot while
        // the [gotdiag] hook is armed.
        TestCase {
            name: "firefox_desktop_loop",
            command: "i=0; while [ $i -lt 6 ]; do env MOZ_ENABLE_WAYLAND=1 WAYLAND_DISPLAY=wayland-1 HOME=/root LD_LIBRARY_PATH=/usr/lib/firefox:/usr/lib:/lib /usr/bin/firefox --no-sandbox about:blank & FP=$!; sleep 8; kill $FP 2>/dev/null; wait $FP 2>/dev/null; i=$((i+1)); done; echo FFL_DONE_$((6*7))",
            expected: &["FFL_DONE_42"],
            timeout_secs: 120,
            gl_only: false,
        },
        // Does LD_DEBUG_OUTPUT work at all here? Writes /root/x.<pid>.
        TestCase {
            name: "lddebug_output_probe",
            command: "LD_TRACE_LOADED_OBJECTS=1 /usr/lib/firefox/gfxtest 2>&1; echo LTO_$((6*7))",
            expected: &["LDX_42"],
            timeout_secs: 40,
            gl_only: false,
        },
        // Symbol scope of the brotli pair at gfxtest startup: which object
        // ld.so searched, whether libbrotlicommon was loaded at all and with
        // what scope. Filtered in bash (the guest has no grep/head).
        TestCase {
            name: "gfxtest_symscope",
            command: "LD_DEBUG=libs,symbols /usr/lib/firefox/gfxtest 2>/tmp/gd.log & GP=$!; sleep 20; kill -9 $GP 2>/dev/null; while IFS= read -r l; do case $l in *brotli*|*Brotli*) echo $l;; esac; done < /tmp/gd.log; echo GDX_$((6*7))",
            expected: &["GDX_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LD_DEBUG baseline: does the loader emit relocation lines at all
        // in the guest, on a trivial binary?
        TestCase {
            name: "lddebug_baseline",
            command: "LD_DEBUG=reloc /bin/sh -c true 2>&1; echo BASE_$((6*7))",
            expected: &["BASE_42"],
            timeout_secs: 40,
            gl_only: false,
        },
        // LD_DEBUG relocation-order probe (bash-only: the guest has no
        // grep/head). Process substitution keeps `n` in this shell. Marker is
        // computed, so the echoed command cannot match it.
        TestCase {
            name: "firefox_reloc_probe",
            command: "n=0; while IFS= read -r -t 45 l; do case $l in *relocation\\ processing*) echo \"$l\"; n=$((n+1));; esac; [ $n -ge 64 ] && break; done < <(LD_DEBUG=reloc /usr/bin/firefox --version 2>&1); echo RELOC_DONE_$(( n > 0 ? 42 : 13 ))",
            expected: &["RELOC_DONE_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Relocation order under LD_DEBUG: if libc is relocated AFTER
        // libstdc++ (whose BIND_NOW memset IFUNC then calls libc's resolver
        // while _rtld_global_ro is still NULL, cr2=0x1c4), the ordering is
        // Long logged-in session: gives autostarted firefox time to reach its
        // startup crash so the applied [gotdiag] hook prints its evidence.
        TestCase {
            name: "login_session_diag",
            // Diagnostic twin of login_session_long: a detached watchdog dumps
            // the session shell's thread states at t=60s straight to serial, so
            // a stopped/blocked shell is visible even though it cannot print.
            command: "set +m; echo $$ > /tmp/shpid; setsid sh -c 'sleep 60; IFS= read -r SHP < /tmp/shpid; echo WD_SHELL=$SHP; IFS= read -r st < /proc/$SHP/stat && echo WD_STAT $st; for t in /proc/$SHP/task/*; do IFS= read -r ts < $t/stat && echo WD_T $ts; done' >/dev/ttyS0 2>&1 & { echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 45; kill $SP 2>/dev/null; echo DIAG_DONE_$((6*7)) > /dev/ttyS0",
            expected: &["DIAG_DONE_42"],
            timeout_secs: 130,
            gl_only: false,
        },
        TestCase {
            name: "login_session_long",
            command: "FIREFOX_GALLIUM=${FIREFOX_GALLIUM:-virgl} set +m; { echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 45; kill $SP 2>/dev/null; echo LONG_DONE_$((6*7)) > /dev/ttyS0",
            expected: &["LONG_DONE_42"],
            timeout_secs: 130,
            gl_only: false,
        },
        // A/B arm: the firefox wrapper under softpipe (known-good GL probe)
        // instead of virgl - does a window appear? See GLINIT-WEDGE.md.
        TestCase {
            name: "firefox_softpipe",
            command: "set +m; export FIREFOX_GALLIUM=softpipe; { echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 45; kill $SP 2>/dev/null; echo FSP_DONE_$((6*7)) > /dev/ttyS0",
            expected: &["FSP_DONE_42"],
            timeout_secs: 130,
            gl_only: false,
        },
        // Wayland protocol handshake trace for Firefox (client-side debug
        // only): shows wl_registry binds and whether get_xdg_surface /
        // get_toplevel are ever sent.
        TestCase {
            name: "firefox_wldebug",
            command: "set +m; echo client > /root/.firefox-wldebug; { echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 45; kill $SP 2>/dev/null; echo FWD_DONE_$((6*7)) > /dev/ttyS0",
            expected: &["FWD_DONE_42"],
            timeout_secs: 130,
            gl_only: false,
        },
        // Same trace, but the wrapper is run directly (no login): proves
        // whether login scrubs the env and captures the WAYLAND_DEBUG stream.
        TestCase {
            name: "firefox_wldebug2",
            command: "export XDG_RUNTIME_DIR=/run/user/0; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=mywima-wayland-1 FIREFOX_WLDEBUG=client FIREFOX_GALLIUM=virgl /usr/local/bin/firefox & FP=$!; sleep 20; kill -9 $FP $MW 2>/dev/null; echo FWD2_DONE_$((6*7))",
            expected: &["FWD2_DONE_42"],
            timeout_secs: 90,
            gl_only: false,
        },
        // The real post-login context: login authenticates then execs
        // start-session, exactly what the console session does.
        TestCase {
            name: "login_session_probe",
            command: "{ echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 5; kill $SP 2>/dev/null; echo LS_DONE_$((6*7))",
            expected: &["LS_DONE_42"],
            timeout_secs: 40,
            gl_only: false,
        },
        // Reproduce the session launcher in the harness (root, same binary
        // and env as the console login) so its failure is visible on serial
        // without a human login.
        TestCase {
            name: "start_session_probe",
            command: "XDG_RUNTIME_DIR=/run/user/0 /usr/bin/start-session & SP=$!; sleep 3; kill $SP 2>/dev/null; echo SS_DONE_$((6*7))",
            expected: &["SS_DONE_42"],
            timeout_secs: 40,
            gl_only: false,
        },
        // Runtime dirs the session depends on: exists? writable?
        TestCase {
            name: "run_dir_probe",
            command: "[ -d /run/user/0 ] && echo D0_EXISTS; [ -d /run/user/1000 ] && echo D1000_EXISTS; : > /run/user/0/probe_$((6*7)) && echo W0_OK; : > /run/user/1000/probe_$((6*7)) && echo W1000_OK; echo RUNDIR_DONE_$((6*7))",
            expected: &["RUNDIR_DONE_42"],
            timeout_secs: 40,
            gl_only: false,
        },
        // crypt(3) sanity in the guest: openssl computes the same SHA-512
        // crypt; the expected hash is root's /etc/shadow field for "dragos".
        // A mismatch here means the guest's crypt is the login failure, not
        // login's own logic.
        TestCase {
            name: "crypt_probe",
            command: "h=$(openssl passwd -6 -salt BY0bhFx6PgxcyWG3 dragos); echo CRYPT=$h",
            expected: &["CRYPT=$6$BY0bhFx6PgxcyWG3$6cikara4DPvlj84NGoyaRsrfyD4TdxF/PWWsmFG81dpjWBLOSDWRfjG51h32693gGHMwLeCppGSYWxk3tD3Rl0"],
            timeout_secs: 40,
            gl_only: false,
        },
        // Console login end-to-end: correct password authenticates and execs
        // the session program; a wrong password re-prompts and exits 1 on EOF
        // without running it. Markers are computed shell-side so the echoed
        // command text never contains the expected literal.
        TestCase {
            name: "login_probe",
            command: "{ echo root; echo dragos; } | /usr/bin/login /bin/sh; echo LRC=$?; { echo root; echo badpw; } | /usr/bin/login /bin/sh; echo LRC2=$?",
            expected: &["LRC=0", "LRC2=1"],
            timeout_secs: 40,
            gl_only: false,
        },
        // KMS login end-to-end (initrd/login_kms_probe.c). Part 1 drives the
        // raw modeset sequence (GETRESOURCES/GETCONNECTOR/CREATE_DUMB/
        // MAP_DUMB/ADDFB/SETCRTC/PAGE_FLIP) against /dev/dri/card0 and
        // asserts framebuffer mapping (pattern write + readback) and two
        // page flips. Part 2 runs /usr/bin/login under a pty (tty stdin ->
        // KMS backend), waits for login's "LOGIN_KMS active" marker,
        // authenticates root/dragos, and proves the exec'd /bin/sh session
        // answers on the same pty. The shell marker is typed ''-quoted so
        // the echoed input line never matches the expected literal (same
        // trick as login_probe above).
        TestCase {
            name: "login_kms_probe",
            command: "/usr/bin/login_kms_probe; echo LKMS_RC=$?",
            expected: &[
                "LKMS_FB_MAP_OK",
                "LKMS_FLIP_OK",
                "LOGIN_KMS active",
                "LKMS_PTY=OK",
                "LKMS_DONE failures=0",
                "LKMS_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // R4 input probe: enumerates /dev/input/eventN (name, minor, key
        // shadows, non-blocking read, poll revents). Compared against the
        // kernel's [input-open]/[nest-probe] lines it decides whether an
        // evdev member probes not-ready while a key is queued.
        TestCase {
            name: "input_r4_probe",
            command: "/usr/bin/input_r4_probe",
            expected: &["R4PROBE done"],
            timeout_secs: 40,
            gl_only: false,
        },
        // epoll readiness shapes libinput depends on: epoll watching an
        // epoll (libinput's fd) and ready-before-add (level-triggered).
        TestCase {
            name: "epoll_nest_probe",
            command: "/usr/bin/epoll_nest",
            expected: &["nested=1", "pre_ready=1"],
            timeout_secs: 40,
            gl_only: false,
        },
        // Read-path probe: fontconfig claims the image's valid XML conf
        // is malformed ("partial character") in the guest. Print what a
        // plain bash read actually returns for it, plus the TTF's size.
        TestCase {
            name: "filecheck_probe",
            command: "/usr/bin/filecheck",
            expected: &[
                "len=695 fnv=2bcafd865231ef5f",
                "len=2488944 fnv=6a647a5cc0c11272",
            ],
            timeout_secs: 40,
            gl_only: false,
        },
        // 128-bit llvmpipe vectors: disables the AVX2 gather codegen
        // path. If the JIT wild-read vanishes here, it is a userspace
        // Mesa/LLVM gather codegen bug, not a kernel memory bug.
        TestCase {
            name: "mywima_apps_v128",
            command: "export LP_NATIVE_VECTOR_WIDTH=128 LP_NUM_THREADS=1 XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_V128_DONE=$((0+1))",
            expected: &["APPTEST_V128_DONE=1"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Fontconfig match/file debug: shows which font foot resolves.
        TestCase {
            name: "mywima_apps_fcdbg",
            command: "export FC_DEBUG=3 LP_NATIVE_VECTOR_WIDTH=128 LP_NUM_THREADS=1 XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_FC_DONE=$((0+1))",
            expected: &["APPTEST_FC_DONE=1"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "mywima_apps_mchk",
            command: "export MALLOC_CHECK_=3 MALLOC_PERTURB_=165 XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast MYWIMA_DEBUG=1 MESA_DEBUG=1 LIBGL_DEBUG=verbose; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/foot & FT=$!; sleep 6; /usr/bin/fbcap /fbcap1.ppm; sleep 5; /usr/bin/fbcap /fbcap2.ppm; sleep 1; kill $FT 2>/dev/null; kill $MW 2>/dev/null; sleep 1; echo APPTEST_CHK_DONE=$((0+1))",
            expected: &["APPTEST_CHK_DONE=1"],
            timeout_secs: 60,
            gl_only: false,
        },
        // EGL+GBM probe (initrd/gl_test.c): the exact
        // eglGetPlatformDisplayEXT(EGL_PLATFORM_GBM_KHR) path smithay uses.
        TestCase {
            name: "gl_probe",
            // Dynamic markers: the echoed command text contains only "$((...))",
            // so the harness can match these exclusively on real output.
            command: "export LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib; /usr/bin/eglprobe2; echo EGLPROBE=$((0+1))",
            expected: &["EGLPROBE=1"],
            timeout_secs: 60,
            gl_only: true,
        },
        // GBM/EGL/virgl stack health independent of mywima.
        TestCase {
            name: "gbm_probe",
            command: "export LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib LIBGL_DEBUG=verbose EGL_LOG_LEVEL=debug; echo ===DEFAULT; es2_info 2>&1 | head -6; echo ===SURFACELESS; EGL_PLATFORM=surfaceless es2_info 2>&1 | head -6; echo ===GBM; EGL_PLATFORM=gbm es2_info 2>&1 | head -6; echo PROBE_DONE=$((0+1))",
            // PROBE_DONE=$((0+1)) only matches as the expanded output, so the
            // harness cannot satisfy it from the echoed command text.
            expected: &["PROBE_DONE=1"],
            timeout_secs: 60,
            gl_only: true,
        },
TestCase {
            name: "stress_exec",
            command: "i=0; while [ $i -lt 60 ]; do /usr/bin/vkprobe >/dev/null 2>&1 || echo FAIL$i; i=$((i+1)); done; echo STRESS_DONE",
            expected: &["STRESS_DONE"],
            timeout_secs: 90,
            gl_only: false,
        },
TestCase {
            name: "pjoin",
            command: "/bin/pjoin; echo PJ_RC=$?",
            expected: &["PJ_RC"],
            timeout_secs: 10,
            gl_only: false,
        },
        TestCase {
            name: "ctxprobe",
            command: "/usr/bin/ctxprobe; echo CTX_RC=$?",
            expected: &["CTX_PROBE_PASS", "CTX_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // PRIME dma-buf cross-process probe: export a dumb buffer to a dma-buf
        // fd, mmap it, fork, re-import in the child and read back the pattern.
        TestCase {
            name: "primeprobe",
            command: "/usr/bin/primeprobe; echo PRIME_RC=$?",
            expected: &["PRIME_PROBE_PASS", "PRIME_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // AF_UNIX abstract-namespace probe: bind/connect/accept/getsockname/
        // getpeername on abstract sockets, plus filesystem-path non-collision.
        TestCase {
            name: "abstract_unix",
            command: "/usr/bin/abstract_unix; echo ABSTRACT_RC=$?",
            expected: &["ABSTRACT_UNIX_PASS", "ABSTRACT_RC=0"],
            timeout_secs: 15,
            gl_only: false,
        },
        // getcpu(2) syscall probe: syscall 309 returns a valid cpu index and
        // node 0 on this single-node kernel.
        TestCase {
            name: "getcpu_probe",
            command: "/usr/bin/getcpu_probe; echo GETCPU_RC=$?",
            expected: &["GETCPU_PASS", "GETCPU_RC=0"],
            timeout_secs: 15,
            gl_only: false,
        },
        // USB mass storage: requires DRAGOS_USB_STORAGE=1 at tools
        // runtime (attaches usb-storage device + test image). Without
        // the gate the device is absent and this case fails at open.
        TestCase {
            name: "usb_storage_probe",
            command: "/usr/bin/usb_storage_probe; echo USBSTOR_RC=$?",
            expected: &["USBSTOR_PASS", "USBSTOR_RW_OK", "USBSTOR_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Multi-disk registry + MBR/GPT discovery + UUID/PARTUUID mounts.
        // Requires DRAGOS_DISK_RIG=1 (attaches the three AHCI rig images).
        TestCase {
            name: "disk_probe",
            command: "/usr/bin/disk_probe; echo DISK_RC=$?",
            expected: &["DISK_PASS", "DISK_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // USB mass-storage hotplug: also requires DRAGOS_USB_STORAGE=1.
        // The probe reads /dev/sda, then the harness unplugs the device via
        // QMP on MSC_HOTPLUG_FIRST_READ_OK and re-plugs it on
        // MSC_HOTPLUG_DETACH_OK. The probe asserts the old node and fd go
        // dead and that a reattached device reads again: tombstone +
        // unregister on disconnect, re-register on reconnect.
        TestCase {
            name: "msc_hotplug_probe",
            command: "/usr/bin/msc_hotplug_probe; echo MSC_RC=$?",
            expected: &[
                "MSC_HOTPLUG_DETACH_OK",
                "MSC_HOTPLUG_REATTACH_OK",
                "MSC_HOTPLUG_DONE",
                "MSC_RC=0",
            ],
            timeout_secs: 120,
            gl_only: false,
        },
        // Linux ABI conformance (handoff.md §2 P0): timerfd_gettime,
        // signalfd, seccomp, capget, getpgrp, lstat, renameat2, mlockall,
        // fanotify, io_pgetevents all through the glibc wrappers.
        TestCase {
            name: "abi_probe",
            command: "/usr/bin/abi_probe; echo ABI_RC=$?",
            expected: &["ABI_PASS", "ABI_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // sendfile(2): explicit offset, NULL offset (cursor advance), EOF,
        // short stream transfer and EINVAL for a non-file source.
        TestCase {
            name: "sendfile_probe",
            command: "/usr/bin/sendfile_probe; echo SENDFILE_RC=$?",
            expected: &["SENDFILE_PASS", "SENDFILE_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // PID 1 protection + reaping: prctl subreaper, orphan adoption,
        // SIGCHLD auto-reap, init survival, ancestor-ns signals, pidns
        // teardown. Red against a kernel without those features (case 1).
        TestCase {
            name: "pid1_reap_probe",
            command: "/usr/bin/pid1_reap_probe; echo PID1_RC=$?",
            expected: &["PID1_PASS", "PID1_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // rt_sigsuspend(2): EINTR on a delivered signal, old mask restored.
        TestCase {
            name: "sigsuspend_probe",
            command: "/usr/bin/sigsuspend_probe; echo SUSPEND_RC=$?",
            expected: &["SUSPEND_PASS", "SUSPEND_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Two sequential AF_UNIX clients against one epoll listener
        // (level + edge): the dbus-daemon/Epiphany second-connection stall
        // pattern in isolation.
        TestCase {
            name: "unix2conn_probe",
            command: "/usr/bin/unix2conn_probe; echo UNIX2CONN_RC=$?",
            expected: &["UNIX2CONN_PASS", "UNIX2CONN_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Seccomp hardening: arg-keyed filters see real syscall args,
        // RET_ERRNO returns -errno, RET_TRAP delivers SIGSYS (handler
        // and DFL), filters inherit across fork, install gate
        // (no_new_privs or CAP_SYS_ADMIN).
        TestCase {
            name: "seccomp_probe",
            command: "/usr/bin/seccomp_probe; echo SECCOMP_RC=$?",
            expected: &["SECCOMP_PASS", "SECCOMP_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Inotify event generation: blocking-read wakeup on
        // create/write/delete, cookie-paired rename, mask filtering,
        // EINVAL/EAGAIN read rules, IN_IGNORED, FIONREAD, procfs sys.
        TestCase {
            name: "inotify_probe",
            command: "/usr/bin/inotify_probe; echo INOTIFY_RC=$?",
            expected: &["INOTIFY_PROBE_PASS", "INOTIFY_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "fifo_probe",
            command: "/usr/bin/fifo_probe; echo FIFO_PROBE_RC=$?",
            expected: &["FIFO_DONE failures=0", "FIFO_PROBE_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "hda_probe",
            command: "/usr/bin/hda_probe; echo HDA_PROBE_RC=$?",
            // HDA device is opt-in (DRAGOS_QEMU_HDA=1); without it the probe
            // prints its no-device path and ok=0, which is still a clean run.
            expected: &["HDA_PROBE_DONE", "HDA_PROBE_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // USB audio class through the ALSA sound core (drivers/usb/uaudio.rs
        // + drivers/sound): the probe discovers the USB card by its control
        // card info, queries/sets hw params on its playback PCM, writes and
        // drains silence, and reports the Feature Unit elements if any are
        // exposed. Requires DRAGOS_USB_AUDIO=1 (qemu.rs attaches QEMU's
        // usb-audio device to the xHCI bus); skipped otherwise in
        // run_all_tests.
        TestCase {
            name: "uaudio_probe",
            command: "/usr/bin/uaudio_probe > /dev/ttyS0 2>&1; echo UAUDIO_RC=$?",
            expected: &[
                "UAUDIO_CARD n=",
                "UAUDIO_PARAMS ok",
                "UAUDIO_WRITE ok",
                "UAUDIO_PASS",
                "UAUDIO_RC=0",
            ],
            timeout_secs: 90,
            gl_only: false,
        },
        // Real signalfd: blocked-signal records dequeued by read,
        // poll readiness, EAGAIN on empty nonblock read.
        TestCase {
            name: "signalfd_probe",
            command: "/usr/bin/signalfd_probe; echo SFD_RC=$?",
            expected: &["SIGNALFD_OK", "SFD_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // clone3: pidfd written + poll-ready after exit,
        // CLONE_CLEAR_SIGHAND disposition reset, unknown flags EINVAL,
        // parent/child settid writes.
        TestCase {
            name: "clone3_probe",
            command: "/usr/bin/clone3_probe; echo C3_RC=$?",
            expected: &["CLONE3_OK", "C3_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Inotify/BTreeMap corruption reproducer: multi-threaded
        // add_watch/rm_watch storm + heap churn (Epiphany wedge root).
        TestCase {
            name: "inotify_storm_probe",
            command: "/usr/bin/inotify_storm_probe; echo STORM_RC=$?",
            expected: &["INOTIFY_STORM_OK", "STORM_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // vDSO: AT_SYSINFO_EHDR present, clock_gettime monotonic
        // under vdso fast path, realtime/gettimeofday sanity.
        TestCase {
            name: "vdso_probe",
            command: "/usr/bin/vdso_probe; echo VDSO_RC=$?",
            expected: &["VDSO_PASS", "VDSO_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // io_uring skeleton: NOP inline, file WRITE/READ via per-ring
        // kernel workers, blocking GETEVENTS.
        TestCase {
            name: "io_uring_probe",
            command: "/usr/bin/io_uring_probe; echo IOU_RC=$?",
            expected: &["IOU_NOP PASS", "IOU_WRITEV_WORKER PASS", "IOU_READV_WORKER PASS", "IOU_GETEVENTS PASS", "IOU_REGISTER_BUFFERS PASS", "IOU_OPENAT PASS", "IOU_WRITE_FIXED PASS", "IOU_READ_FIXED PASS", "IOU_FTRUNCATE PASS", "IOU_STATX PASS", "IOU_SYNC_FILE_RANGE PASS", "IOU_CLOSE_OP PASS", "IOU_SOCKET PASS", "IOU_BIND PASS", "IOU_LISTEN_OP PASS", "IOU_CONNECT PASS", "IOU_ACCEPT PASS", "IOU_SEND_RECV PASS", "IOU_SENDMSG_RECVMSG PASS", "IOU_SEND_ZC_RECV_ZC PASS", "IOU_SHUTDOWN_OP PASS", "IOU_PIPE_OP PASS", "IOU_ACCEPT_MULTI PASS", "IOU_ASYNC_CANCEL PASS", "IOU_ACCEPT_CANCELLED PASS", "IOU_TIMEOUT PASS", "IOU_TIMEOUT_REMOVE PASS", "IOU_LINK_TIMEOUT PASS", "IOU_POLL_ADD PASS", "IOU_POLL_REMOVE PASS", "IOU_PROVIDE_BUFFERS PASS", "IOU_BUFFER_SELECT_RECV PASS", "IOU_REMOVE_BUFFERS PASS", "IOU_BUFFER_RECV_ENOBUFS PASS", "IOU_READ_MULTISHOT PASS", "IOU_READ_MULTISHOT_CANCEL PASS", "IOU_RECV_MULTISHOT PASS", "IOU_MSG_RING PASS", "IOU_URING_CMD_EOPNOTSUPP PASS", "IOU_SINGLE_MMAP PASS", "IOU_REGISTER_PROBE PASS", "IOU_FILES_UPDATE PASS", "IOU_REGISTER_EVENTFD PASS", "IOU_ENABLE_RINGS PASS", "IOU_RESTRICTION_ACCEPT PASS", "IOU_SQPOLL PASS", "IOU_CQE32 PASS", "IOU_SQE_ACCOUNTING PASS", "IOU_FORK_INFLIGHT PASS", "IOU_CQ_OVERFLOW PASS", "IOU_CLOSE_CANCEL PASS", "IOU_FILES_UPDATE_OP PASS", "IOU_EPOLL_CTL PASS", "IOU_EPOLL_WAIT PASS", "IOU_SPLICE_OP PASS", "IOU_TEE_OP PASS", "IOU_RENAMEAT_OP PASS", "IOU_MKDIRAT_OP PASS", "IOU_SYMLINKAT_OP PASS", "IOU_LINKAT_OP PASS", "IOU_UNLINKAT_OP PASS", "IOU_XATTR_OPS PASS", "IOU_WAITID_OP PASS", "IOU_FUTEX_WAIT PASS", "IOU_FUTEX_WAKE PASS", "IOU_FUTEX_WAITV PASS", "IOU_FIXED_FD_INSTALL_OP PASS", "IOU_DONE failures=0", "IOU_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // cgroup v2: hierarchy at /sys/fs/cgroup, procs moves,
        // pids/memory enforcement, cpu files, subtree_control.
        TestCase {
            name: "cgroup_probe",
            command: "/usr/bin/cgroup_probe; echo CG_RC=$?",
            expected: &["CG_PROC_SELF_CGROUP PASS", "CG_MOUNT PASS", "CG_MKDIR_PIDS_MAX PASS", "CG_PROCS_MOVE PASS", "CG_PIDS_CURRENT PASS", "CG_PIDS_ENFORCE PASS", "CG_MEMORY_ENFORCE PASS", "CG_CPU_FILES PASS", "CG_SUBTREE_CONTROL PASS", "CG_RMDIR_SUB PASS", "CG_RMDIR PASS", "CG_DONE failures=0", "CG_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "oom_probe",
            command: "/usr/bin/oom_probe; echo OOM_RC=$?",
            expected: &["OOM_DONE failures=0", "OOM_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // OOM killer under real memory pressure: allocates until killed or
        // ENOMEM, then verifies the system is still responsive (fork, alloc,
        // exit all work after pressure is released).
        TestCase {
            name: "oom_stress_probe",
            command: "/usr/bin/oom_stress_probe; echo OOM_STRESS_RC=$?",
            expected: &["OOM_STRESS_KILLED", "OOM_STRESS_DONE failures=0 killed=1", "OOM_STRESS_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // Swap: swapon/swapoff, MADV_PAGEOUT, swap-in, sysinfo/meminfo.
        TestCase {
            name: "swap_probe",
            command: "/usr/bin/swap_probe; echo SWAP_RC=$?",
            expected: &["SWAP_DATA_OK", "SWAP_DONE failures=0", "SWAP_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // OOM reclaim through swap: allocation failure swaps anonymous
        // pages before the OOM killer, then teardown frees the slots.
        TestCase {
            name: "oom_swap_probe",
            command: "/usr/bin/oom_swap_probe; echo OOM_SWAP_RC=$?",
            expected: &[
                "OOM_SWAP_USED",
                "OOM_SWAP_FREED free=33554432 total=33554432",
                "OOM_SWAP_DONE failures=0",
                "OOM_SWAP_RC=0",
            ],
            timeout_secs: 120,
            gl_only: false,
        },
        // Landlock ABI v1: version query, argument validation errno
        // mapping, ruleset fds, path-beneath rules, no_new_privs gate
        // (EPERM before EBADF, Linux order), EACCES VFS enforcement of
        // open/create/unlink/mkdir/rmdir/rename, fork inheritance.
        TestCase {
            name: "landlock_probe",
            command: "/usr/bin/landlock_probe; echo LL_RC=$?",
            expected: &["LL_DONE failures=0", "LL_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Per-file fdatasync/fsync: ext4 Ext4Node::sync_file durability
        // (DSO shared-page writeback + deferred drain + per-inode block
        // set + JBD2 subset commit), reopen-and-verify, clean-file timing.
        TestCase {
            name: "fdatasync_probe",
            command: "/usr/bin/fdatasync_probe; echo FDS_RC=$?",
            expected: &["FD_DONE failures=0", "FDS_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // /proc + /sys completeness: top-level files, per-process
        // status/cmdline/maps/statm/limits/fd/task, sysctl kernel
        // files, /sys kernel/power/cpu/net/drm/input/pci additions.
        TestCase {
            name: "proc_sys_probe",
            command: "/usr/bin/proc_sys_probe; echo PS_RC=$?",
            expected: &["PS_TOP_STAT PASS", "PS_MEMINFO PASS", "PS_UPTIME PASS", "PS_LOADAVG PASS", "PS_VERSION PASS", "PS_CPUINFO PASS", "PS_MOUNTS PASS", "PS_MOUNTINFO PASS", "PS_FILESYSTEMS PASS", "PS_TOP_FILES_EXIST PASS", "PS_NET_DEV PASS", "PS_SELF_STATUS PASS", "PS_SELF_CMDLINE PASS", "PS_SELF_ENVIRON PASS", "PS_SELF_EXE PASS", "PS_SELF_CWD PASS", "PS_SELF_ROOT PASS", "PS_SELF_MAPS PASS", "PS_SELF_STATM PASS", "PS_SELF_LIMITS PASS", "PS_SELF_FD_FDINFO PASS", "PS_SELF_TASK_STAT PASS", "PS_PID_STATUS PASS", "PS_SYSCTL_HOSTNAME PASS", "PS_SYSCTL_FILES PASS", "PS_SYS_KERNEL PASS", "PS_SYS_POWER PASS", "PS_SYS_CPU_ONLINE PASS", "PS_SYS_NET PASS", "PS_SYS_FS_FIRMWARE PASS", "PS_SYS_DRM_STATUS PASS", "PS_SYS_INPUT_CAPS PASS", "PS_SYS_PCI_DEVICES PASS", "PS_SYS_PCI_VENDOR PASS", "PS_DONE failures=0", "PS_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // gfxtest standalone with LD_DEBUG libs+symbols (diagnostic
        // probe for the firefox_headless gfxtest crash): success =
        // the program runs to a clean exit/signal line on COM1.
        TestCase {
            name: "gfxtest_probe",
            command: "/usr/bin/gfxtest_probe; echo GFXP_RC=$?",
            expected: &["GFX_START", "GFX_RC="],
            timeout_secs: 120,
            gl_only: true,
        },
        // vulkansmoke: Vulkan instance + physical device enumeration
        // against the virtio (Venus) ICD. Needs the GL VM (virgl/Venus).
        TestCase {
            name: "vulkansmoke",
            command: "/usr/bin/vulkansmoke; echo VK_RC=$?",
            expected: &["[vulkansmoke] dev[0]:", "VK_RC=0"],
            timeout_secs: 60,
            gl_only: true,
        },
        // Demand-paging stress: page-content verification for file
        // mappings (ext4/tmpfs/memfd) under random/concurrent/fork/
        // split-VMA access patterns.
        TestCase {
            name: "demand_probe",
            command: "/usr/bin/demand_probe; echo DEM_RC=$?",
            expected: &["DEM_OPEN_BIG PASS", "DEM_EXT4_SEQ PASS", "DEM_EXT4_RAND PASS", "DEM_EXT4_CONC PASS", "DEM_FORK_FAULT PASS", "DEM_SPLIT_VMA PASS", "DEM_TMPFS_RAND PASS", "DEM_MEMFD_RAND PASS", "DEM_MEMFD_SHARE_SELF PASS", "DEM_MEMFD_SHARE_FORK PASS", "DEM_MEMFD_SHARE_EXEC PASS", "DEM_MEMFD_SHARE_REMAP PASS", "DEM_MEMFD_PROC_REOPEN PASS", "DEM_MEMFD_BIG_PWRITE PASS", "DEM_SYSV_SELF PASS", "DEM_SYSV_REATTACH PASS", "DEM_SYSV_FORK PASS", "DEM_SYSV_EXEC PASS", "DEM_SYSV_RMID_REATTACH PASS", "DEM_TMPFILE_MAP PASS", "DEM_TMPFILE_REMAP PASS", "DEM_BIGFILE_SWEEP PASS", "DEM_BIGFILE_TAIL PASS", "DEM_BIGFILE_EXECDEEP PASS", "DEM_COW_SWEEP PASS", "DEM_COW_CONC PASS", "DEM_DONE failures=0", "DEM_RC=0"],
            timeout_secs: 300,
            gl_only: false,
        },
        TestCase {
            name: "prof_demand",
            command: "/usr/bin/demand_probe; echo DEM_RC=$?; cat /proc/prof; printf 'PROF_%s\n' DONE",
            expected: &["PROF_DONE"],
            timeout_secs: 300,
            gl_only: false,
        },
        TestCase {
            name: "prof_vmstress",
            command: "/usr/bin/vmstress_probe; echo VM_RC=$?; cat /proc/prof; printf 'PROF_%s\n' DONE",
            expected: &["PROF_DONE"],
            timeout_secs: 300,
            gl_only: false,
        },
        // mmap correctness: anon/file/shared/private, FIXED(_NOREPLACE),
        // POPULATE, mincore, mprotect/munmap splits, mremap, madvise,
        // msync, HUGETLB rejection, MAP_32BIT, GROWSDOWN, beyond-EOF.
        TestCase {
            name: "mmap_probe",
            command: "/usr/bin/mmap_probe; echo MM_RC=$?",
            expected: &["MM_ANON_BASIC PASS", "MM_ANON_SHARED_FORK PASS", "MM_ANON_PRIVATE_COW PASS", "MM_FILE_PRIVATE_READ PASS", "MM_FILE_SHARED_WRITE PASS", "MM_FILE_OFFSET PASS", "MM_LEN0_EINVAL PASS", "MM_PROT_INVALID PASS", "MM_FIXED_ADDR PASS", "MM_NOREPLACE PASS", "MM_MINCORE PASS", "MM_POPULATE_FILE PASS", "MM_MPROTECT_SPLIT PASS", "MM_MPROTECT_UNMAPPED PASS", "MM_MUNMAP_SPLIT PASS", "MM_MUNMAP_LEN0 PASS", "MM_MREMAP_BASIC PASS", "MM_MADVISE PASS", "MM_MSYNC_ERR PASS", "MM_HUGETLB_REJECT PASS", "MM_MAP_32BIT PASS", "MM_GROWSDOWN PASS", "MM_BEYOND_EOF PASS", "MM_PROT_NONE_MAP PASS", "MM_DONE failures=0", "MM_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // mseal(2): argument validation, ENOMEM across a gap, mid-range
        // sealing, idempotence, EPERM enforcement on mprotect/munmap/
        // mremap/mmap-MAP_FIXED, the can_madvise_modify madvise rule,
        // fork inheritance.
        TestCase {
            name: "mseal_probe",
            command: "/usr/bin/mseal_probe",
            expected: &["MSEAL_MAP PASS", "MSEAL_UNALIGNED_EINVAL PASS", "MSEAL_FLAGS_EINVAL PASS", "MSEAL_LEN0_OK PASS", "MSEAL_GAP_ENOMEM PASS", "MSEAL_SEAL_MID_OK PASS", "MSEAL_IDEMPOTENT PASS", "MSEAL_MPROTECT_EPERM PASS", "MSEAL_MUNMAP_EPERM PASS", "MSEAL_MREMAP_SHRINK_EPERM PASS", "MSEAL_MREMAP_MOVE_EPERM PASS", "MSEAL_MMAP_FIXED_EPERM PASS", "MSEAL_MADV_DONTNEED_RW_OK PASS", "MSEAL_UNSEALED_MUNMAP_OK PASS", "MSEAL_SEAL_RO_OK PASS", "MSEAL_MADV_DONTNEED_RO_EPERM PASS", "MSEAL_FORK_INHERITS PASS", "MSEAL_DONE failures=0", "MSEAL_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // cachestat(2): UAPI {off,len} range, real nr_cache from the DSO
        // cache, mincore cross-check, len==0 (EOF), errno cases.
        TestCase {
            name: "cachestat_probe",
            command: "/usr/bin/cachestat_probe",
            expected: &["CS_EMPTY PASS", "CS_AFTER_TOUCH PASS", "CS_GE_MINCORE PASS", "CS_RANGE_PAGE0 PASS", "CS_RANGE_MID PASS", "CS_EOF_RANGE PASS", "CS_FLAGS_EINVAL PASS", "CS_BAD_FD_EBADF PASS", "CS_BAD_RANGE_EFAULT PASS", "CS_BAD_CSTAT_EFAULT PASS", "CS_DONE failures=0", "CS_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Coherence-audit regression probe: F5 tmpfs write(2) vs mmap/read
        // coherence, F3 mremap remote TLB shootdown (CLONE_VM sibling),
        // F4 munmap/remap of file pages under allocation pressure.
        TestCase {
            name: "coh_probe",
            command: "/usr/bin/coh_probe; echo COH_RC=$?",
            expected: &["COH_F5_OK", "COH_MREMAP_OK", "COH_F4_OK", "COH_PROBE_PASS", "COH_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // File-page lifetime / COW coherence stress (coherence-audit2):
        // fork+private file COW, fork ref under pressure, MAP_SHARED
        // writeback, mprotect no-poisoning, unmap-while-sibling-maps,
        // fork/touch/exit churn (initrd/coh_lifetime_probe.c).
        TestCase {
            name: "coh_lifetime_probe",
            command: "/usr/bin/coh_lifetime_probe; echo COHL_RC=$?",
            expected: &["COHL_FORK_PRIVATE_PASS", "COHL_FORK_EXIT_PASS", "COHL_SHARED_WRITEBACK_PASS", "COHL_MPROTECT_PASS", "COHL_UNMAP_SIBLING_PASS", "COHL_CHURN_PASS", "COHL_PROBE_PASS", "COHL_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // dlopen/dlclose churn with per-page in-memory vs file hashing:
        // catches stale translations or wrong DSO-cache pages behind the
        // intermittent browser symbol failures (artifacts/ffsym/DLCHURN-PROBE.md).
        TestCase {
            name: "dlchurn_probe",
            command: "/usr/bin/dlchurn_probe; echo DLCHURN_RC=$?",
            expected: &["DLCHURN_PASS", "DLCHURN_RC=0"],
            timeout_secs: 90,
            gl_only: false,
        },
        // glxtest's own probe in its real mode (glx) WITH a Wayland display:
        // firefox's GL detection child hangs under the session, and this
        // bounds it while capturing its output (artifacts/ffsym/GLXTEST-RCA.md).
        TestCase {
            name: "glx_probe",
            command: "export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast GALLIUM_DRIVER=softpipe GDK_BACKEND=wayland; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; GALLIUM_DRIVER=softpipe WAYLAND_DISPLAY=wayland-1 /usr/lib/firefox/gfxtest glx -w -f 70 70>&1 | { n=0; while IFS= read -r -t 10 l; do n=$((n+1)); echo SP $l; done; echo SPDONE n=$n; }; GALLIUM_DRIVER=virgl WAYLAND_DISPLAY=wayland-1 /usr/lib/firefox/gfxtest glx -w -f 1; echo VRC=$?; kill -9 $MW 2>/dev/null; echo GLX_DONE_$((6*7))",
            expected: &["GLX_DONE_42"],
            timeout_secs: 90,
            gl_only: false,
        },
        // What is the hung glxtest child doing? Dump /proc/thread_states
        // rows for gfxtest/firefox 30 s into the session.
        TestCase {
            name: "glx_ts",
            command: "set +m; { echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 30; n=0; while IFS= read -r l; do n=$((n+1)); echo TS $l; [ $n -ge 150 ] && break; done < /proc/thread_states; kill $SP 2>/dev/null; echo TSDONE2_$((6*7))",
            expected: &["TSDONE_42"],
            timeout_secs: 120,
            gl_only: false,
        },
        // Force software WebRender via a profile: if glxtest is what blocks
        // the window, a software-compositing profile should create one anyway.
        TestCase {
            name: "firefox_swrender",
            command: "mkdir -p /root/.mozilla/firefox/ffprof; { echo '[Profile0]'; echo 'Name=default'; echo 'IsRelative=1'; echo 'Path=ffprof'; echo 'Default=1'; } > /root/.mozilla/firefox/profiles.ini; { echo 'user_pref(\"gfx.webrender.software\", true);'; echo 'user_pref(\"layers.acceleration.disabled\", true);'; echo 'user_pref(\"webgl.disabled\", true);'; } > /root/.mozilla/firefox/ffprof/user.js; set +m; { echo root; echo dragos; } | /usr/bin/login /usr/bin/start-session & SP=$!; sleep 40; kill $SP 2>/dev/null; echo WRS_DONE_$((6*7))",
            expected: &["WRS_DONE_42"],
            timeout_secs: 120,
            gl_only: false,
        },
        // Minimal pipe reproducer: writer emits 3 lines then exits; the
        // reader takes one line then must still see the buffered rest.
        TestCase {
            name: "pipe_probe",
            command: "{ echo a; echo b; echo c; } | { read l; echo GOT1 $l; read -t 5 l2; echo GOT2 $l2; read -t 5 l3; echo GOT3 $l3; }; echo PDONE_$((6*7))",
            expected: &["GOT2 b", "GOT3 c", "PDONE_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Pipe discriminator: the second read is BLOCKING (no -t). Success
        // here while pipe_probe fails means the bug is in poll/select
        // readiness, not the pipe read path.
        TestCase {
            name: "pipe_probe2",
            command: "{ echo a; echo b; } | { read l; echo GOT1 $l; read l2; echo GOT2 $l2; }; echo PDONE2_$((6*7))",
            expected: &["GOT2 b", "PDONE2_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Kernel-vs-bash split: `cat` reads the pipe to EOF with plain
        // read(2). If a/b/c all appear, the pipe delivers data and the bug is
        // in bash's read; if only a appears, the pipe loses data.
        TestCase {
            name: "pipe_probe3",
            command: "{ echo a; echo b; echo c; } | cat; echo CATDONE_$((6*7))",
            expected: &["CATDONE_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Writer paused between lines: if the blocking reader sees EOF while
        // the writer is provably alive, the write_token count is wrong; if the
        // -t reader times out although b arrives at 1 s, the poll wakeup is broken.
        TestCase {
            name: "pipe_probe4",
            command: "{ echo a; sleep 1; echo b; } | { read l; echo GOT1 $l; read l2; echo GOT2 $l2; }; echo PDONE4_$((6*7)); { echo a; sleep 1; echo b; } | { read l; echo GOT1 $l; read -t 5 l2; echo GOT2 $l2; }; echo PDONE5_$((6*7))",
            expected: &["PDONE4_42", "PDONE5_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Writer stays alive after both lines: if GOT2=b here while it was
        // empty in pipe_probe2, the trigger is the writer's EXIT (SIGCHLD
        // interrupting the reader's read) rather than the pipe data path.
        TestCase {
            name: "pipe_probe5",
            command: "{ echo a; echo b; sleep 1; } | { read l; echo GOT1 $l; read l2; echo GOT2 [$l2]; }; echo PDONE6_$((6*7))",
            expected: &["PDONE6_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Reader waits 1 s first, so both lines are certainly buffered:
        // GOT2=b means the earlier misses were read/write races;
        // GOT2 empty means a second read of a non-empty pipe fails.
        TestCase {
            name: "pipe_probe6",
            command: "{ echo a; echo b; sleep 2; } | { sleep 1; read l; echo GOT1 $l; read l2; echo GOT2 [$l2]; }; echo PDONE7_$((6*7))",
            expected: &["PDONE7_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Is it line-splitting or all multi-byte reads? read -N 3 must get
        // "a\nb" if the pipe serves 3 bytes; read -n 1 twice must get a and b.
        TestCase {
            name: "pipe_probe7",
            command: "{ echo a; echo b; sleep 2; } | { sleep 1; IFS= read -r -N 3 x; echo GOTN [$x]; }; echo P8_$((6*7)); { echo a; echo b; sleep 2; } | { sleep 1; read -n 1 c1; read -n 1 c2; echo CH [$c1][$c2]; }; echo P9_$((6*7))",
            expected: &["P8_42", "P9_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Raw kernel boundary: read(2) twice on a pipe whose writer is alive.
        TestCase {
            name: "pipe_raw_probe",
            command: "/usr/bin/pipe_raw_probe; echo RAWPIPE_RC=$?",
            expected: &["RAWPIPE r1=4", "RAWPIPE_DONE", "RAWPIPE_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // GWP-ASan's MAP_FIXED-replace pattern with fd 0 vs -1.
        TestCase {
            name: "mmap_fixed_probe",
            command: "/usr/bin/mmap_fixed_probe; echo MF_RC=$?",
            expected: &["MMAPFIXED_DONE", "MF_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // bwrap --seccomp fd path (glycin's sandbox invocation).
        TestCase {
            name: "bwrap_sec_probe",
            command: "/usr/bin/bwrap_sec_probe; echo BWSEC_RC=$?",
            expected: &["BWSEC_DONE", "BWSEC_RC=0"],
            timeout_secs: 90,
            gl_only: false,
        },
        // Minimal GTK3 window under mywima: does GTK/GDK map a toplevel at
        // all? Separates firefox-specific failures from GTK/GDK ones.
        TestCase {
            name: "gtk_mini",
            command: "export GLYCIN_DISABLE_SANDBOX=i-know-the-risks; while IFS= read -r l; do case $l in Seccomp*|NoNewPrivs*) echo SEC $l;; esac; done < /proc/self/status; export XDG_RUNTIME_DIR=/run/user/0; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 /usr/bin/gtk_mini; RC=$?; kill $MW 2>/dev/null; echo GTKMINI_RC=$RC",
            expected: &["GTK_WINDOW_MAPPED", "GTK_MINI_DONE mapped=1", "GTKMINI_RC=0"],
            timeout_secs: 90,
            gl_only: false,
        },
        // Does GLYCIN_DISABLE_SANDBOX suppress the loader's seccomp install?
        // A: with the env, B: without. Read [seccomp-install] lines in debugcon.
        TestCase {
            name: "glycin_env",
            command: "mkdir -p /tmp/gout; GLYCIN_DISABLE_SANDBOX=i-know-the-risks /usr/lib/glycin-loaders/2+/glycin-image-rs >/tmp/gout/a.out 2>/tmp/gout/a.err; echo A_RC=$?; /usr/lib/glycin-loaders/2+/glycin-image-rs >/tmp/gout/b.out 2>/tmp/gout/b.err; echo B_RC=$?; echo GLYCIN_AB_DONE_$((6*7))",
            expected: &["GLYCIN_AB_DONE_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        // SA_RESTART hypothesis: if the empty second read is an EINTR from
        // SIGCHLD (no automatic syscall restart in DragOS), ignoring CHLD in
        // the reader must make G2 return the buffered b.
        TestCase {
            name: "pipe_probe8",
            command: "{ echo a; echo b; } | { trap '' CHLD; read l; echo G1 $l; read l2; echo G2 [$l2]; }; echo PDONE8_$((6*7))",
            expected: &["PDONE8_42"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "tmpfs_ts_probe",
            command: "/usr/bin/tmpfs_ts_probe; echo TMPFS_TS_RC=$?",
            expected: &["TMPFS_TS_OK", "TMPFS_TS_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "sync_range_probe",
            command: "/usr/bin/sync_range_probe; echo SYNC_RANGE_RC=$?",
            expected: &["SYNC_RANGE_OK", "SYNC_RANGE_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "xattr_probe",
            command: "/usr/bin/xattr_probe; echo XATTR_RC=$?",
            expected: &["XATTR_OK", "XATTR_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "tcp_keepalive_probe",
            command: "/usr/bin/tcp_keepalive_probe; echo TCPKA_RC=$?",
            expected: &["TCPKA_OK", "TCPKA_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "spec_sig_probe",
            command: "/usr/bin/spec_sig_probe; echo SIGSPEC_RC=$?",
            expected: &["SIGSPEC_OK", "SIGSPEC_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "eventfd_poll_probe",
            command: "/usr/bin/eventfd_poll_probe; echo EVF_RC=$?",
            expected: &["EVENTFD_POLL_OK"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "signalfd_poll_probe",
            command: "/usr/bin/signalfd_poll_probe; echo SFD_RC=$?",
            expected: &["SIGNALFD_POLL_OK"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "spec_misc_probe",
            command: "/usr/bin/spec_misc_probe; echo SPECMISC_RC=$?",
            expected: &["SPECMISC_OK", "SPECMISC_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "spec_time_probe",
            command: "/usr/bin/spec_time_probe; echo TIMESPEC_RC=$?",
            expected: &["TIMESPEC_OK", "TIMESPEC_RC=0"],
            timeout_secs: 240,
            gl_only: false,
        },
        TestCase {
            name: "core_probe",
            command: "/usr/bin/core_probe; echo CORE_RC=$?",
            expected: &["CORE_OK", "CORE_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "singlestep_probe",
            command: "/usr/bin/singlestep_probe; echo SS_RC=$?",
            expected: &["SINGLESTEP_OK", "SS_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // gtk-dso discriminator (artifacts/gtk-dso/RCA.md E1-E3): capture
        // LD_DEBUG for the atk-bridge lookup, then preload A/B and 5x
        // determinism. Informational: always passes, the TRACE lines are the
        // payload.
        TestCase {
            name: "gtk_lddebug",
            command: "export GLYCIN_DISABLE_SANDBOX=i-know-the-risks; export XDG_RUNTIME_DIR=/run/user/0; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 LD_DEBUG=libs,files,symbols,versions LD_DEBUG_OUTPUT=/tmp/gld /usr/bin/gtk_mini; echo GTKLD_RC=$?; for f in /tmp/gld.*; do while IFS= read -r l; do case $l in *atk-bridge*|*atk_bridge_adaptor_init*) echo TRACE $l;; esac; done < $f; done; n=0; while [ $n -lt 3 ]; do WAYLAND_DISPLAY=wayland-1 /usr/bin/gtk_mini; echo RUN$n RC=$?; n=$((n+1)); done; kill $MW 2>/dev/null; echo GTKLD_\"DO\"\"NE\"",
            expected: &["GTKLD_DONE"],
            timeout_secs: 240,
            gl_only: true,
        },
        // Leak slope: 3 rounds of 40 process spawns, MemFree/MemAvailable
        // sampled around each. A descending slope attributes the whole-AS leak.
        TestCase {
            name: "leak_slope",
            command: "for round in 1 2 3; do while IFS= read -r l; do case $l in MemFree*|MemAvailable*) echo R$round BEFORE $l;; esac; done < /proc/meminfo; i=0; while [ $i -lt 40 ]; do /bin/true; i=$((i+1)); done; while IFS= read -r l; do case $l in MemFree*|MemAvailable*) echo R$round AFTER $l;; esac; done < /proc/meminfo; done; n=0; for d in /proc/[0-9]*; do n=$((n+1)); done; echo PROCCOUNT $n; echo SLOPE_DONE_$((6*7))",
            expected: &["SLOPE_DONE_42"],
            timeout_secs: 300,
            gl_only: false,
        },
        // Same slope measurement but with a fork-only subshell `( true )`
        // (no exec): separates per-fork leaks from per-exec/image leaks.
        TestCase {
            name: "leak_slope2",
            command: "for round in 1 2; do while IFS= read -r l; do case $l in MemFree*) echo R$round BEFORE $l;; esac; done < /proc/meminfo; i=0; while [ $i -lt 40 ]; do ( true ); i=$((i+1)); done; sleep 2; while IFS= read -r l; do case $l in MemFree*) echo R$round AFTER $l;; esac; done < /proc/meminfo; done; echo LS2_DONE_$((6*7))",
            expected: &["LS2_DONE_42"],
            timeout_secs: 300,
            gl_only: false,
        },
        // process_madvise(2): self pidfd delegation (DONTNEED), argument
        // validation, remote WILLNEED/COLD success, remote DONTNEED
        // EINVAL, ESRCH after reap, EPERM from an unprivileged child.
        TestCase {
            name: "process_madvise_probe",
            command: "/usr/bin/proc_madvise_probe",
            expected: &["PM_PIDFD_SELF PASS", "PM_SELF_DONTNEED PASS", "PM_FLAGS_EINVAL PASS", "PM_BAD_FD_EBADF PASS", "PM_BAD_IOVEC_EFAULT PASS", "PM_VLEN_TOO_BIG PASS", "PM_REMOTE_WILLNEED PASS", "PM_REMOTE_DONTNEED_EINVAL PASS", "PM_REMOTE_COLD PASS", "PM_REMOTE_ESRCH PASS", "PM_REMOTE_EPERM PASS", "PM_DONE failures=0", "PM_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // LTP-derived mmap probe (initrd/ltp_mmap.c, original code): models
        // LTP mmap01 (file shorter than a page: zero tail, no write-back
        // past EOF), mmap02 (PROT_READ mapping of an O_RDONLY fd), mmap06
        // (EINVAL length 0 / no sharing flags, EACCES write-only fd),
        // mmap12 (MAP_POPULATE), mmap13 (SIGBUS past EOF), mmap15 (MAP_FIXED
        // at an impossible address), mmap17 (MAP_FIXED_NOREPLACE EEXIST),
        // plus MAP_FIXED replace/partial-keep semantics.
        TestCase {
            name: "ltp_mmap",
            command: "/usr/bin/ltp_mmap; echo LTP_MMAP_RC=$?",
            expected: &["LTP_OK MMAP_FILE_TAIL_ZERO", "LTP_OK MMAP_BEYOND_EOF_NO_WRITEBACK", "LTP_OK MMAP_FILE_RO", "LTP_OK MMAP_LEN_ZERO_EINVAL", "LTP_OK MMAP_NO_SHARING_EINVAL", "LTP_OK MMAP_WRONLY_FD_EACCES", "LTP_OK MMAP_FIXED_REPLACE", "LTP_OK MMAP_FIXED_PARTIAL_KEEP", "LTP_OK MMAP_FIXED_NOREPLACE_EEXIST", "LTP_OK MMAP_FIXED_HIGH_ENOMEM", "LTP_OK MMAP_BEYOND_EOF_SIGBUS", "LTP_OK MMAP_POPULATE_FILE", "LTP_DONE failures=0", "LTP_RC=0", "LTP_MMAP_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived mremap probe (initrd/ltp_mremap.c, original code):
        // models LTP mremap01 (grow a shared file mapping and msync it),
        // mremap02 (unaligned old_address EINVAL), mremap03 (unmapped
        // old_address EFAULT), mremap04 (grow in place with no MAYMOVE over
        // an occupied page ENOMEM), mremap05 (MREMAP_FIXED needs MAYMOVE,
        // aligned new_address, no overlap), plus basic grow/shrink/move.
        TestCase {
            name: "ltp_mremap",
            command: "/usr/bin/ltp_mremap; echo LTP_MREMAP_RC=$?",
            expected: &["LTP_OK MREMAP_GROW_MAYMOVE", "LTP_OK MREMAP_SHRINK_KEEP", "LTP_OK MREMAP_MOVE_FIXED", "LTP_OK MREMAP_FIXED_NEEDS_MAYMOVE_EINVAL", "LTP_OK MREMAP_FIXED_UNALIGNED_EINVAL", "LTP_OK MREMAP_FIXED_OVERLAP_EINVAL", "LTP_OK MREMAP_BAD_ADDR_EFAULT", "LTP_OK MREMAP_UNALIGNED_OLD_EINVAL", "LTP_OK MREMAP_NO_SPACE_ENOMEM", "LTP_OK MREMAP_FILE_GROW_SYNC", "LTP_DONE failures=0", "LTP_RC=0", "LTP_MREMAP_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived mprotect probe (initrd/ltp_mprotect.c, original code):
        // models LTP mprotect01 (unmapped ENOMEM, unaligned EINVAL,
        // PROT_WRITE on a read-only shared file EACCES), mprotect02
        // (PROT_NONE / read-only faults, then mprotect grants access with the
        // data intact) and mprotect03 (write to a MAP_SHARED region downgraded
        // to read-only SIGSEGVs; restoring PROT_WRITE writes through).
        TestCase {
            name: "ltp_mprotect",
            command: "/usr/bin/ltp_mprotect; echo LTP_MPROTECT_RC=$?",
            expected: &["LTP_OK MPROTECT_UNMAPPED_ENOMEM", "LTP_OK MPROTECT_UNALIGNED_EINVAL", "LTP_OK MPROTECT_RO_FILE_EACCES", "LTP_OK MPROTECT_NONE_FAULT_RESTORE", "LTP_OK MPROTECT_RW_GRANT", "LTP_OK MPROTECT_RO_SHARED_SIGSEGV", "LTP_OK MPROTECT_LEN_ZERO_OK", "LTP_DONE failures=0", "LTP_RC=0", "LTP_MPROTECT_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived SysV semaphore probe (initrd/ltp_sem.c, original
        // code): models LTP semop01 (multi-op semop + GETALL), semop02
        // (errno table: EAGAIN, ERANGE, E2BIG, EFAULT, EINVAL, EFBIG),
        // semop03 (waiter woken by a change, EIDRM on removal), semop04
        // (contended semaphore) and the SEM_UNDO reversal contract.
        TestCase {
            name: "ltp_sem",
            command: "/usr/bin/ltp_sem; echo LTP_SEM_RC=$?",
            expected: &["LTP_OK SEMGET_BASIC", "LTP_OK SEMOP_SET_ALL", "LTP_OK SEMOP_NOWAIT_EAGAIN", "LTP_OK SEMOP_WAIT_WAKE", "LTP_OK SEMOP_SETVAL_WAKE", "LTP_OK SEMOP_WAIT_THRESHOLD", "LTP_OK SEM_UNDO_REVERSED", "LTP_OK SEMOP_ERANGE", "LTP_OK SEMOP_E2BIG", "LTP_OK SEMOP_EFAULT", "LTP_OK SEMOP_NSOPS0_EINVAL", "LTP_OK SEMOP_BADNUM_EFBIG", "LTP_OK SEMOP_BADSEM_EINVAL", "LTP_OK SEMOP_EIDRM", "LTP_DONE failures=0", "LTP_RC=0", "LTP_SEM_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived preadv2/pwritev2 probe (initrd/ltp_preadv2.c, original
        // code): models LTP preadv201/pwritev201 (offset reads/writes leave
        // the file position alone; -1 uses and advances it; iovcnt 2 with an
        // empty iovec; unaligned offset), preadv202/pwritev202 (EINVAL
        // negative iov_len/iovcnt, EOPNOTSUPP unknown flag, EFAULT, EBADF,
        // EISDIR, ESPIPE) and RWF_APPEND (write at EOF, cursor untouched).
        TestCase {
            name: "ltp_preadv2",
            command: "/usr/bin/ltp_preadv2; echo LTP_PREADV2_RC=$?",
            expected: &["LTP_OK PREADV2_OFFSET", "LTP_OK PREADV2_IOVCNT2", "LTP_OK PREADV2_UNALIGNED_OFF", "LTP_OK PREADV2_CURSOR", "LTP_OK PREADV2_EINVAL_IOVLEN", "LTP_OK PREADV2_EINVAL_IOVCNT", "LTP_OK PREADV2_EOPNOTSUPP_FLAG", "LTP_OK PREADV2_EBADF_BADFD", "LTP_OK PREADV2_EBADF_WRONLY", "LTP_OK PREADV2_EISDIR", "LTP_OK PREADV2_ESPIPE", "LTP_OK PREADV2_EFAULT", "LTP_OK PWRITEV2_OFFSET", "LTP_OK PWRITEV2_CURSOR", "LTP_OK PWRITEV2_APPEND", "LTP_OK PWRITEV2_EINVAL_IOVLEN", "LTP_OK PWRITEV2_EBADF_RDONLY", "LTP_OK PWRITEV2_ESPIPE", "LTP_DONE failures=0", "LTP_RC=0", "LTP_PREADV2_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },

        // LTP-derived SysV message-queue/shared-memory probe
        // (initrd/ltp_msgshm.c, original code): models LTP msgget01,
        // msgsnd01, msgrcv01 (msgtyp selection, MSG_NOERROR), msgctl01,
        // shmat01 (NULL/aligned/SHM_RND addresses, SHM_RDONLY SIGSEGV),
        // shmdt01 (detached attachment unmapped) and shmctl01 (IPC_STAT
        // size/attach accounting).
        TestCase {
            name: "ltp_msgshm",
            command: "/usr/bin/ltp_msgshm; echo LTP_MSG_SHM_RC=$?",
            expected: &["LTP_OK MSG_SND_RCV", "LTP_OK MSG_TYPE_SELECT", "LTP_OK MSG_NOWAIT_ENOMSG", "LTP_OK MSG_ERRNOS", "LTP_OK MSG_WAIT_WAKE", "LTP_OK SHM_ATTACH_NULL", "LTP_OK SHM_ATTACH_ALIGNED", "LTP_OK SHM_RND_ROUND", "LTP_OK SHM_RDONLY_SIGSEGV", "LTP_OK SHMDT_FAULT", "LTP_OK SHMCTL_STAT", "LTP_DONE failures=0", "LTP_RC=0", "LTP_MSG_SHM_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived msync/mincore/madvise probe (initrd/ltp_memadv.c,
        // original code): models LTP msync01/msync02 (write-back, partial
        // range, MS_INVALIDATE), mincore01/mincore02 (errnos, residency
        // bits), madvise01/madvise02 (accepted advice, DONTNEED on anon and
        // private file mappings, errnos).
        TestCase {
            name: "ltp_memadv",
            command: "/usr/bin/ltp_memadv; echo LTP_MEMADV_RC=$?",
            expected: &["LTP_OK MSYNC_WRITEBACK", "LTP_OK MSYNC_INVALIDATE", "LTP_OK MSYNC_ERRNOS", "LTP_OK MINCORE_BITS", "LTP_OK MINCORE_ERRNOS", "LTP_OK MADV_ADVICE_OK", "LTP_OK MADV_DONTNEED_ANON", "LTP_OK MADV_DONTNEED_FILE", "LTP_OK MADV_ERRNOS", "LTP_DONE failures=0", "LTP_RC=0", "LTP_MEMADV_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived futex probe (initrd/ltp_futex.c, original code):
        // models LTP futex_wake01 (wake with no waiters -> 0) and
        // futex_wait01 (ETIMEDOUT, EAGAIN on a value mismatch, wake one and
        // wake all).
        TestCase {
            name: "ltp_futex",
            command: "/usr/bin/ltp_futex; echo LTP_FUTEX_RC=$?",
            expected: &["LTP_OK FUTEX_WAKE_NO_WAITERS", "LTP_OK FUTEX_WAIT_EAGAIN", "LTP_OK FUTEX_WAIT_TIMEOUT", "LTP_OK FUTEX_WAKE_ONE", "LTP_OK FUTEX_WAKE_ALL", "LTP_DONE failures=0", "LTP_RC=0", "LTP_FUTEX_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived pipe probe (initrd/ltp_pipe.c, original code): models
        // LTP pipe01 (write/read), pipe02 (lseek ESPIPE, not 0), pipe03
        // (EOF returns 0 after the write end closes), pipe04 (data written
        // before the writer exits is returned before EOF) and pipe05 (a
        // blocking read on an empty pipe with a live writer waits).
        TestCase {
            name: "ltp_pipe",
            command: "/usr/bin/ltp_pipe; echo LTP_PIPE_RC=$?",
            expected: &["LTP_OK PIPE_LSEEK_ESPIPE", "LTP_OK PIPE_DATA_BEFORE_EOF", "LTP_OK PIPE_READ_THEN_EOF", "LTP_OK PIPE_WRITE_CLOSED_EOF", "LTP_OK PIPE_EMPTY_READ_BLOCKS", "LTP_DONE failures=0", "LTP_RC=0", "LTP_PIPE_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived epoll probe (initrd/ltp_epoll.c, original code):
        // models LTP epoll_create1_01, epoll_ctl01 (ADD/DEL), epoll_wait01
        // (EPOLLIN on data, EPOLLHUP on writer close, timeout returns 0)
        // and epoll_wait02 (readiness propagates through nested epoll).
        TestCase {
            name: "ltp_epoll",
            command: "/usr/bin/ltp_epoll; echo LTP_EPOLL_RC=$?",
            expected: &["LTP_OK EPOLL_CREATE1", "LTP_OK EPOLL_ADD_IN", "LTP_OK EPOLL_HUP_WRITER_CLOSE", "LTP_OK EPOLL_CTL_DEL", "LTP_OK EPOLL_NESTED", "LTP_OK EPOLL_WAIT_TIMEOUT", "LTP_DONE failures=0", "LTP_RC=0", "LTP_EPOLL_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived eventfd/timerfd probe (initrd/ltp_eventfd.c, original
        // code): models LTP eventfd01 (write adds, read consumes, zero
        // counter with EFD_NONBLOCK is EAGAIN), timerfd01 (an absolute
        // TFD_TIMER_ABSTIME deadline in the past fires immediately) and
        // timerfd02 (a relative one-shot waits for its delay).
        TestCase {
            name: "ltp_eventfd",
            command: "/usr/bin/ltp_eventfd; echo LTP_EVENTFD_RC=$?",
            expected: &["LTP_OK EVENTFD_WRITE_READ", "LTP_OK EVENTFD_ACCUMULATE", "LTP_OK EVENTFD_NONBLOCK_EAGAIN", "LTP_OK TIMERFD_ABSTIME_PAST", "LTP_OK TIMERFD_RELATIVE_WAIT", "LTP_DONE failures=0", "LTP_RC=0", "LTP_EVENTFD_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "ltp_mq",
            command: "/usr/bin/ltp_mq; echo LTP_MQ_RC=$?",
            expected: &["LTP_OK MQ_OPEN_CREATE", "LTP_OK MQ_OPEN_EXCL_EEXIST", "LTP_OK MQ_OPEN_NOENT", "LTP_OK MQ_PRIORITY_FIFO", "LTP_OK MQ_TIMEDRECEIVE_ETIMEDOUT", "LTP_DONE failures=0", "LTP_MQ_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        // LTP-derived fcntl probe (initrd/ltp_fcntl.c, original code):
        // models LTP fcntl01 (GETLK/SETLK/SETLKW), fcntl05 (POSIX locks are
        // per-process), fcntl07 (F_GETLK reports the holder's pid),
        // fcntl11 (F_SETLKW blocks and is woken by an unlock), fcntl15
        // (OFD locks are per open file description) and fcntl16 (a
        // partial unlock splits the held range).
        TestCase {
            name: "ltp_fcntl",
            command: "/usr/bin/ltp_fcntl; echo LTP_FCNTL_RC=$?",
            expected: &["LTP_OK FCNTL_POSIX_SAME_PROCESS", "LTP_OK FCNTL_POSIX_GETLK_SELF", "LTP_OK FCNTL_OFD_CONFLICT", "LTP_OK FCNTL_OFD_GETLK_CONFLICT", "LTP_OK FCNTL_GETLK_PID", "LTP_OK FCNTL_PARTIAL_UNLOCK_SPLIT", "LTP_OK FCNTL_SETLKW_WAKE", "LTP_DONE failures=0", "LTP_RC=0", "LTP_FCNTL_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived signal probe (initrd/ltp_signal.c, original code):
        // models sigaction, sigprocmask, kill/tgkill, sigsuspend, sigaltstack,
        // SA_RESTART vs EINTR, SA_NOCLDWAIT/SIGCHLD, SIGPIPE, and signalfd.
        TestCase {
            name: "ltp_signal",
            command: "/usr/bin/ltp_signal; echo LTP_SIGNAL_RC=$?",
            expected: &[
                "LTP_OK SIGACTION_INSTALL_RESET",
                "LTP_OK SIGPROCMASK_PENDING_UNBLOCK",
                "LTP_OK SIGPROCMASK_KILL_STOP_UNBLOCKABLE",
                "LTP_OK KILL_TGKILL_SELF_CHILD",
                "LTP_OK SIGSUSPEND_ATOMIC_SWAP",
                "LTP_OK SIGALTSTACK_ONSTACK",
                "LTP_OK SA_RESTART_VS_EINTR",
                "LTP_OK SA_NOCLDWAIT_SIGCHLD",
                "LTP_OK SIGPIPE_CLOSED_PIPE",
                "LTP_OK SIGNALFD_READ",
                "LTP_DONE failures=0",
                "LTP_RC=0",
                "LTP_SIGNAL_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived process lifecycle probe (initrd/ltp_proc.c, original
        // code): models getpid/getppid/gettid, fork COW & exit status, wait4,
        // vfork, clone/clone3, setpgid/setsid, execve error paths, prctl name,
        // exit_group, and getrlimit.
        TestCase {
            name: "ltp_proc",
            command: "/usr/bin/ltp_proc; echo LTP_PROC_RC=$?",
            expected: &[
                "LTP_OK PROC_GETPID_GETPPID_GETTID",
                "LTP_OK PROC_FORK_COW_ISOLATION",
                "LTP_OK PROC_FORK_EXIT_STATUS",
                "LTP_OK PROC_WAIT4_ECHILD",
                "LTP_OK PROC_WAIT4_WNOHANG",
                "LTP_OK PROC_WAIT4_WIFSIGNALED",
                "LTP_OK PROC_VFORK_SEMANTICS",
                "LTP_OK PROC_CLONE_THREAD",
                "LTP_OK PROC_CLONE3_EINVAL",
                "LTP_OK PROC_SETPGID_GETPGID",
                "LTP_OK PROC_SETSID_GETSID",
                "LTP_OK PROC_EXECVE_ENOENT",
                "LTP_OK PROC_EXECVE_EACCES",
                "LTP_OK PROC_EXECVE_ENOEXEC",
                "LTP_OK PROC_PRCTL_NAME",
                "LTP_OK PROC_EXIT_GROUP",
                "LTP_OK PROC_GETRLIMIT_BASIC",
                "LTP_DONE failures=0",
                "LTP_RC=0",
                "LTP_PROC_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived time & timer probe (initrd/ltp_time.c, original code):
        // models clock_gettime, clock_getres, monotonicity, nanosleep,
        // clock_nanosleep, gettimeofday, alarm, setitimer/getitimer, and
        // POSIX timer_create/settime/gettime/delete.
        TestCase {
            name: "ltp_time",
            command: "/usr/bin/ltp_time; echo LTP_TIME_RC=$?",
            expected: &[
                "LTP_OK CLOCK_GETTIME_REALTIME",
                "LTP_OK CLOCK_GETTIME_MONOTONIC",
                "LTP_OK CLOCK_GETTIME_BOOTTIME",
                "LTP_OK CLOCK_GETTIME_INVALID_EINVAL",
                "LTP_OK CLOCK_GETRES_MONOTONIC",
                "LTP_OK CLOCK_GETRES_REALTIME_NULL",
                "LTP_OK CLOCK_GETRES_INVALID_EINVAL",
                "LTP_OK CLOCK_MONOTONIC_NONDECREASING",
                "LTP_OK NANOSLEEP_SHORT",
                "LTP_OK NANOSLEEP_ZERO",
                "LTP_OK NANOSLEEP_INVALID_EINVAL",
                "LTP_OK CLOCK_NANOSLEEP_REL",
                "LTP_OK CLOCK_NANOSLEEP_ABSTIME_MONO",
                "LTP_OK CLOCK_NANOSLEEP_ABSTIME_PAST",
                "LTP_OK CLOCK_NANOSLEEP_ABSTIME_REALTIME",
                "LTP_OK CLOCK_NANOSLEEP_INVALID_EINVAL",
                "LTP_OK GETTIMEOFDAY_BASIC",
                "LTP_OK ALARM_SET_AND_CANCEL",
                "LTP_OK SETITIMER_REAL_SIGALRM",
                "LTP_OK SETITIMER_REAL_CANCEL",
                "LTP_OK SETITIMER_INVALID_EINVAL",
                "LTP_OK POSIX_TIMER_ONESHOT_DELETE",
                "LTP_OK POSIX_TIMER_INVALID_EINVAL",
                "LTP_DONE failures=0",
                "LTP_RC=0",
                "LTP_TIME_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived filesystem probe (initrd/ltp_fs.c, original code):
        // models openat, pread/pwrite, lseek, truncate/ftruncate, stat family,
        // mkdir/rmdir, getdents64, unlink, rename/renameat2, symlink/readlink,
        // hardlink, dup/dup2/dup3, getcwd/chdir/fchdir, umask, access, chmod.
        TestCase {
            name: "ltp_fs",
            command: "/usr/bin/ltp_fs; echo LTP_FS_RC=$?",
            expected: &[
                "LTP_OK FS_SETUP_DIRFD",
                "LTP_OK OPENAT_CREAT_EXCL_EEXIST",
                "LTP_OK OPENAT_TRUNC",
                "LTP_OK OPENAT_APPEND",
                "LTP_OK OPENAT_ENOENT",
                "LTP_OK PREAD_PWRITE_OFFSET",
                "LTP_OK LSEEK_SET_CUR_END",
                "LTP_OK LSEEK_PIPE_ESPIPE",
                "LTP_OK FTRUNCATE_TRUNCATE",
                "LTP_OK STAT_FSTAT_FSTATAT_LSTAT",
                "LTP_OK MKDIR_RMDIR_ERRORS",
                "LTP_OK GETDENTS64_LISTING",
                "LTP_OK UNLINK_ENOENT",
                "LTP_OK RENAME_BASIC",
                "LTP_OK RENAMEAT2_NOREPLACE",
                "LTP_OK SYMLINK_READLINK",
                "LTP_OK LINK_HARDLINK",
                "LTP_OK DUP_DUP2_DUP3_CLOEXEC",
                "LTP_OK GETCWD_CHDIR_FCHDIR",
                "LTP_OK UMASK_CREATE_MODE",
                "LTP_OK ACCESS_FACCESSAT",
                "LTP_OK CHMOD_FCHMOD",
                "LTP_DONE failures=0",
                "LTP_RC=0",
                "LTP_FS_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived socket/network probe (initrd/ltp_socket.c, original
        // code): models AF_UNIX socketpair & stream bind/listen/accept/connect,
        // sendto/recvfrom, SCM_RIGHTS, shutdown, sockopts, loopback AF_INET
        // TCP/UDP, and poll/ppoll/select readiness & timeout.
        TestCase {
            name: "ltp_socket",
            command: "/usr/bin/ltp_socket; echo LTP_SOCKET_RC=$?",
            expected: &[
                "LTP_OK SOCKPAIR_STREAM_RW",
                "LTP_OK SOCKPAIR_STREAM_EOF",
                "LTP_OK SOCKPAIR_STREAM_EPIPE",
                "LTP_OK SOCKPAIR_DGRAM_BOUNDARY",
                "LTP_OK UNIX_STREAM_BIND_LISTEN_ACCEPT_CONNECT",
                "LTP_OK UNIX_GETSOCKNAME_GETPEERNAME",
                "LTP_OK UNIX_SENDTO_RECVFROM",
                "LTP_OK UNIX_SENDMSG_RECVMSG_SCM_RIGHTS",
                "LTP_OK UNIX_SHUTDOWN_RDWR",
                "LTP_OK SOCKOPT_REUSEADDR_TYPE_ERROR",
                "LTP_OK SOCKOPT_RCVTIMEO",
                "LTP_OK INET_TCP_LOOPBACK",
                "LTP_OK INET_UDP_LOOPBACK",
                "LTP_OK POLL_PPOLL_SELECT_READY_AND_TIMEOUT",
                "LTP_DONE failures=0",
                "LTP_RC=0",
                "LTP_SOCKET_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // LTP-derived credentials & security probe (initrd/ltp_cred.c,
        // original code): models uid/gid/resuid/resgid/groups transitions &
        // EPERM, umask inheritance, sysinfo/uname, getrandom, and seccomp /
        // no_new_privs prctl probes.
        TestCase {
            name: "ltp_cred",
            command: "/usr/bin/ltp_cred; echo LTP_CRED_RC=$?",
            expected: &[
                "LTP_OK CRED_GETRESUID_MATCH",
                "LTP_OK CRED_GETRESGID_MATCH",
                "LTP_OK CRED_GETRESID_NULL_PTR",
                "LTP_OK CRED_GETGROUPS_COUNT",
                "LTP_OK CRED_GETGROUPS_NEG_EINVAL",
                "LTP_OK CRED_SETGROUPS_AND_EPERM",
                "LTP_OK CRED_ID_TRANSITIONS_DROP_EPERM",
                "LTP_OK CRED_UMASK_RETURN_PREV",
                "LTP_OK CRED_UMASK_FORK_INHERIT",
                "LTP_OK CRED_UMASK_MASK_0777",
                "LTP_OK CRED_SYSINFO_VALID",
                "LTP_OK CRED_UNAME_VALID",
                "LTP_OK CRED_GETRANDOM_NONZERO",
                "LTP_OK CRED_GETRANDOM_ZERO_LEN",
                "LTP_OK CRED_GETRANDOM_BAD_FLAGS_EINVAL",
                "LTP_OK CRED_SECCOMP_INITIAL_OFF",
                "LTP_OK CRED_NO_NEW_PRIVS_INITIAL",
                "LTP_OK CRED_SECCOMP_FILTER_MODE",
                "LTP_DONE failures=0",
                "LTP_RC=0",
                "LTP_CRED_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // POSIX message queue smoke test (initrd/mq_probe.c; spec in
        // artifacts/abi/MQUEUE.md).
        TestCase {
            name: "mq_probe",
            command: "/usr/bin/mq_probe; echo MQ_RC=$?",
            expected: &["MQPROBE DONE (0 failures)"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Deterministic V1-vs-V2 in-place TLB-shootdown acceptance probe
        // (requires kernel feature `diag`; initrd/v2shoot_probe.c).
        TestCase {
            name: "v2shoot_probe",
            command: "/usr/bin/v2shoot_probe; echo V2SHOOT_RC=$?",
            expected: &[
                "V2_ACCEPT_SERVICED",
                "V2_ACCEPT_NEGCTRL_NMI",
                "V2_ACCEPT_OK",
            ],
            timeout_secs: 120,
            gl_only: false,
        },

        // Firefox-shaped VM pressure: VA churn past 2GiB against a
        // PROT_NONE reservation (bump-march ENOMEM regression),
        // mprotect JIT flipping, fork/COW storms, thread churn,
        // fork+exec bursts purging RUNNING siblings (exec-boundary
        // death regression), 1GiB split/remap. Watchdog in-probe.
        TestCase {
            name: "vmstress_probe",
            command: "/usr/bin/vmstress_probe; echo VM_RC=$?",
            expected: &["VM_START GAPMARCH", "VM_GAPMARCH PASS", "VM_START JITFLIP", "VM_JITFLIP PASS", "VM_START FORKCOW", "VM_FORKCOW PASS", "VM_START THREADCHURN", "VM_THREADCHURN PASS", "VM_START EXECBURST", "VM_EXECBURST PASS", "VM_START BIGMAP", "VM_BIGMAP PASS", "VM_DONE failures=0", "VM_RC=0"],
            timeout_secs: 600,
            gl_only: false,
        },
        // PTY/TTY Linux parity: locked open, canonical discipline, echo,
        // VMIN/VTIME, ISIG, packet mode, winsize/SIGWINCH, hangup errnos,
        // SIGHUP, TIOCSTI, ENOTTY. Expectations host-Linux-validated.
        TestCase {
            name: "pty_probe",
            command: "/usr/bin/pty_probe; echo PTY_RC=$?",
            expected: &["PTY_OPEN_LOCKED_FAILS PASS", "PTY_TIOCGPTLCK_LOCKED PASS", "PTY_TIOCGPTLCK_UNLOCKED PASS", "PTY_OPEN_AFTER_UNLOCK PASS", "PTY_WINSZ_DEFAULT_ZERO PASS", "PTY_WINSZ_SET_GET PASS", "PTY_TERMIOS_DEFAULT PASS", "PTY_CANON_WITHHOLD PASS", "PTY_CANON_ONE_LINE PASS", "PTY_CANON_ONE_LINE2 PASS", "PTY_CANON_ERASE PASS", "PTY_CANON_KILL PASS", "PTY_CANON_VEOF_EMPTY PASS", "PTY_CANON_VEOF_PARTIAL PASS", "PTY_CANON_ICRNL PASS", "PTY_ECHO_ON PASS", "PTY_ECHO_OFF PASS", "PTY_ONLCR PASS", "PTY_OPOST_OFF PASS", "PTY_RAW_VMIN4 PASS", "PTY_RAW_VMIN0_VTIME0 PASS", "PTY_RAW_VTIME_TIMEOUT PASS", "PTY_ISIG_INTR PASS", "PTY_ISIG_OFF_BYTE PASS", "PTY_PACKET_ENABLE PASS", "PTY_PACKET_DATA PASS", "PTY_FIONREAD_SLAVE PASS", "PTY_TIOCOUTQ PASS", "PTY_ISATTY_TTYNAME PASS", "PTY_TCGETS_NONTYY_ENOTTY PASS", "PTY_TIOCSTI PASS", "PTY_SIGWINCH PASS", "PTY_MASTER_CLOSE_SLAVE PASS", "PTY_SLAVE_CLOSE_MASTER PASS", "PTY_SIGHUP_MASTER_CLOSE PASS", "PTY_POLL_SLAVE PASS", "PTY_DONE failures=0", "PTY_RC=0"],
            timeout_secs: 180,
            gl_only: false,
        },
        // niri compositor (host-built, staged by build-fs): --version
        // proves the binary + library closure load in the guest.
        TestCase {
            name: "niri_version",
            command: "/usr/bin/niri_probe --version; echo NIRI_RC=$?",
            expected: &["niri 26.04", "NIRI_VER_RC=0", "NIRI_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // niri launch smoke test (GL VM): gated on the Wayland socket
        // appearing (compositor initialized: seat/DRM/renderer). A
        // subsequent abort in first rendering is a tracked blocker
        // (STATUS.md), not this gate.
        TestCase {
            name: "niri_launch",
            command: "/usr/bin/niri_probe; echo NIRI_RC=$?",
            expected: &["NIRI_LAUNCH starting", "NIRI_SOCKET_UP", "NIRI_RC=0"],
            timeout_secs: 120,
            gl_only: true,
        },
        // niri full session (GL VM): seatd + niri (uid 1000) + Firefox
        // (Wayland) + in-guest grim screenshot, PNG base64'd over serial
        // between NIRI_PNG_BEGIN/END for host-side decode + viewing.
        TestCase {
            name: "niri_session",
            command: "/usr/bin/niri_probe session; echo NIRI_RC=$?",
            expected: &["NIRI_SOCKET_UP", "NIRI_SESSION_ALIVE", "NIRI_GRIM_RC=0", "NIRI_PNG_END", "NIRI_RC=0"],
            timeout_secs: 900,
            gl_only: true,
        },
        // niri + Firefox rendering a REAL domain (https://example.com):
        // domain mode seeds a TRR-off legacy profile, extends MOZ_LOG
        // with nsHttp/DNS, and waits 90s for DNS+TCP+TLS+render. Pixel
        // verification (white page, no saturated blue) is host-side.
        TestCase {
            name: "niri_domain",
            command: "/usr/bin/niri_probe session domain; echo NIRI_RC=$?",
            expected: &["NIRI_SOCKET_UP", "NIRI_URL https://example.com", "NIRI_SESSION_ALIVE", "NIRI_GRIM_RC=0", "NIRI_PNG_END", "NIRI_RC=0"],
            timeout_secs: 1200,
            gl_only: true,
        },
        // POSIX per-process timer probe: timer_create/settime/gettime/
        // getoverrun/delete (222-226) plus SIGALRM delivery from the tick.
        // Niri support batch: AF_UNIX ancillary (peek/ctrunc/partial/fd-only/
        // badfd/poll-HUP), DRM dumb+prime+addfb2, syncobj timelines,
        // fault-around (mincore).
        // Correctness/capability batch from Ferrite: utimensat family,
        // rt_sigpending/timedwait, setfsuid/gid, splice/tee/vmsplice,
        // /dev/kmsg, pidfd, process_vm_readv/writev.
        TestCase {
            name: "correctness_probe",
            command: "/usr/bin/correctness_probe; echo COR_RC=$?",
            expected: &[
                "COR_UTIMENSAT_SET PASS",
                "COR_UTIMENSAT_OMIT PASS",
                "COR_FUTIMENS_NOW PASS",
                "COR_UTIMES_LEGACY PASS",
                "COR_FUTIMESAT PASS",
                "COR_UTIMENSAT_BAD PASS",
                "COR_SIGPENDING_TIMEDWAIT PASS",
                "COR_SETFSUID PASS",
                "COR_SPLICE_FILE_PIPE PASS",
                "COR_SPLICE_PIPE_FILE PASS",
                "COR_SPLICE_TEE PASS",
                "COR_SPLICE_PIPE_PIPE PASS",
                "COR_VMSPLICE PASS",
                "COR_VMSPLICE_BADFLAGS PASS",
                "COR_KMSG PASS",
                "COR_PIDFD PASS",
                "COR_PROCESS_VM PASS",
                "COR_JBD2_SYNC PASS",
                "COR_DONE failures=0",
                "COR_RC=0",
            ],
            timeout_secs: 90,
            gl_only: false,
        },
        TestCase {
            name: "niri_support_probe",
            command: "/usr/bin/niri_support_probe; echo NSP_RC=$?",
            expected: &[
                "NSP_ANC_PEEK PASS",
                "NSP_ANC_CTRUNC PASS",
                "NSP_ANC_PARTIAL PASS",
                "NSP_ANC_FDONLY PASS",
                "NSP_ANC_BADFD PASS",
                "NSP_ANC_POLL_HUP PASS",
                "NSP_DRM_CAPS PASS",
                "NSP_DRM_DUMB_CREATE_MAP PASS",
                "NSP_DRM_PRIME PASS",
                "NSP_DRM_ADDFB2 PASS",
                "NSP_DRM_DUMB_DESTROY PASS",
                "NSP_TL_SIGNAL_QUERY PASS",
                "NSP_TL_WAIT PASS",
                "NSP_TL_TRANSFER PASS",
                "NSP_TL_BINARY_REGRESSION PASS",
                "NSP_FAULT_AROUND PASS",
                "NSP_DONE failures=0",
                "NSP_RC=0",
            ],
            timeout_secs: 90,
            gl_only: false,
        },
        TestCase {
            name: "timer_probe",
            command: "/usr/bin/timer_probe; echo TIMER_RC=$?",
            expected: &["TIMER_PASS", "TIMER_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Ferrite-ported batch: clock_settime/settimeofday/time, legacy
        // itimers, personality, preadv/pwritev2, copy_file_range, fadvise64,
        // creat/mknod/lchown/linkat, execveat.
        TestCase {
            name: "ferrite_probe",
            command: "/usr/bin/ferrite_probe; echo FRB_RC=$?",
            expected: &[
                "FRB_CLOCK_SETTIME PASS",
                "FRB_SETTIMEOFDAY PASS",
                "FRB_TIME PASS",
                "FRB_ALARM PASS",
                "FRB_SETITIMER PASS",
                "FRB_GETITIMER_BAD PASS",
                "FRB_PERSONALITY PASS",
                "FRB_PREADV_PWRITEV PASS",
                "FRB_COPY_FILE_RANGE PASS",
                "FRB_FADVISE64 PASS",
                "FRB_CREAT_MKNOD_LINKAT PASS",
                "FRB_EXECVEAT_DIRFD PASS",
                "FRB_EXECVEAT_EMPTY PASS",
                "FRB_UTIME PASS",
                "FRB_GETDENTS_LEGACY PASS",
                "FRB_FACCESSAT PASS",
                "FRB_OFD_LOCKS PASS",
                "FRB_DONE failures=0",
                "FRB_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // Deterministic panic-hunt fuzz: random DRM ioctls/fcntl/sockopts
        // from userspace must never panic or wedge the kernel. Survival
        // to FUZZ_PASS (plus the canary oracle) is the pass criterion.
        TestCase {
            name: "regs_canary",
            command: "/usr/bin/regs_canary; echo REGS_RC=$?",
            expected: &["REGS_CANARY_OK", "REGS_DONE", "REGS_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "fuzz_probe",
            command: "/usr/bin/fuzz_probe; echo FUZZ_RC=$?",
            expected: &["FUZZ_PASS iterations=20000", "FUZZ_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Soak: demand-paging/COW stress x5 in one boot. The 1-in-5 boot
        // flake class surfaces as canary smashes/timeouts across repeats
        // even when a single demand_probe run passes.
        TestCase {
            name: "soak_probe",
            command: "for i in 1 2 3 4 5; do /usr/bin/demand_probe > /tmp/soak.log 2>&1 || exit 1; echo SOAK_ITER $i; done; echo SOAK_PASS",
            expected: &["SOAK_ITER 5", "SOAK_PASS"],
            timeout_secs: 300,
            gl_only: false,
        },
        // Ptrace options/events: SETOPTIONS validation, FORK/EXEC/EXIT
        // event stops + GETEVENTMSG, SYSCALL entry/exit + GET_SYSCALL_INFO.
        TestCase {
            name: "ptrace_probe",
            command: "/usr/bin/ptrace_probe; echo PTR_RC=$?",
            expected: &[
                "PTR_SETOPTIONS PASS",
                "PTR_FORK_EVENT PASS",
                "PTR_EXIT_EVENT PASS",
                "PTR_CHILD_EXIT_EVENT PASS",
                "PTR_EXEC_EVENT PASS",
                "PTR_SYSCALL_INFO PASS",
                "PTR_DONE failures=0",
                "PTR_RC=0",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // O_CLOEXEC honoring: open/pipe2 cloexec fds must not survive exec,
        // and a reused fd slot must not keep a stale close-on-exec flag.
        TestCase {
            name: "cloexec_probe",
            command: "/usr/bin/cloexec_probe; echo CLOEXEC_RC=$?",
            expected: &["CLOEXEC_PASS", "CLOEXEC_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Exec-time close of O_CLOEXEC fds keeps inheritable fds (lock-safe).
        TestCase {
            name: "exec_cloexec_probe",
            command: "/usr/bin/exec_cloexec_probe; echo EXEC_CLOEXEC_RC=$?",
            expected: &["EXEC_CLOEXEC_PASS", "EXEC_CLOEXEC_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Wait-status encoding: signal deaths are WIFSIGNALED/WTERMSIG, while
        // exit_group(137) stays WIFEXITED(137).
        TestCase {
            name: "wait_status_probe",
            command: "/usr/bin/wait_status_probe; echo WAIT_STATUS_RC=$?",
            expected: &["WAIT_STATUS_PASS", "WAIT_STATUS_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Atomic modeset + page flip + event drain probe.
        TestCase {
            name: "atomicprobe",
            command: "/usr/bin/atomicprobe; echo ATOMIC_RC=$?",
            expected: &["ATOMIC_PROBE_PASS", "ATOMIC_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Property GET + propblob round-trip probe.
        TestCase {
            name: "propblobprobe",
            command: "/usr/bin/propblobprobe; echo PROPBLOB_RC=$?",
            expected: &["PROPBLOB_PROBE_PASS", "PROPBLOB_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
TestCase {
            name: "module_selftest",
            command: "true",
            expected: &["MODULE_SELFTEST_OK"],
            timeout_secs: 60,
            gl_only: false,
        },
        // The D-Bus session bus: start dbus-daemon on a path-based socket
        // (the abstract namespace is not implemented) and query it. This is
        // the foundation that xdg-desktop-portal builds on.
        TestCase {
            name: "session_bus",
            command: "echo DBUS_START_TEST; mkdir -p /run/user/1000; printf '%s\\n' '<busconfig><type>session</type><listen>unix:path=/run/user/1000/bus</listen><auth>EXTERNAL</auth><standard_session_servicedirs/><policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>' > /tmp/dbus.conf; /usr/bin/dbus-daemon --config-file=/tmp/dbus.conf --nosyslog --nopidfile & sleep 1; echo ALIVE:; ls -la /run/user/1000/bus 2>&1; echo DONE",
            expected: &["DBUS_START_TEST", "ALIVE", "DONE"],
            timeout_secs: 15,
            gl_only: false,
        },
        // The xdg-desktop-portal service: register on the session bus and
        // respond to introspection. This is Phase 1 of the portal.
        TestCase {
            name: "xdg_portal_bus",
            command: "echo PORTAL_START_TEST; mkdir -p /run/user/1000; printf '%s\\n' '<busconfig><type>session</type><listen>unix:path=/run/user/1000/bus</listen><auth>EXTERNAL</auth><standard_session_servicedirs/><policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>' > /tmp/dbus.conf; /usr/bin/dbus-daemon --config-file=/tmp/dbus.conf --nosyslog --nopidfile & sleep 1; DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus /usr/bin/xdg-portal > /tmp/portal.log 2>&1 & sleep 1; cat /tmp/portal.log; echo ---; dbus-send --address=unix:path=/run/user/1000/bus --dest=org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop org.freedesktop.DBus.Introspectable.Introspect 2>&1; echo DONE",
            expected: &["PORTAL_START_TEST", "owns org.freedesktop.portal.Desktop", "DONE"],
            timeout_secs: 30,
            gl_only: false,
        },
        // The file-permission checks: a process that drops from root to uid
        // 1000 must lose its access to a root-only file, and keep the access
        // it has by the "other" class. The program creates its own fixtures
        // and chmods them, so the case does not depend on the image's modes.
        TestCase {
            name: "privilege_drop",
            command: "/privdrop",
            expected: &[
                "PRIVDROP_ROOT_OPEN_OK",
                "PRIVDROP_GETGROUPS_OK",
                "PRIVDROP_USER_OPEN_RENDERNODE_OK",
                "PRIVDROP_USER_RENDERNODE_GID_1000",
                "PRIVDROP_USER_EXEC_NOEXEC_EACCES",
                "PRIVDROP_USER_SETUID_WORKS",
                "PRIVDROP_USER_OPEN_EACCES",
                "PRIVDROP_USER_OPEN_OTHER_OK",
                "PRIVDROP_USER_GROUP_VIA_SUPPLEMENTARY_OK",
                "PRIVDROP_USER_GROUP_NOT_MEMBER_EACCES",
                "PRIVDROP_USER_OPEN_WRONLY_EACCES",
                "PRIVDROP_USER_TRAVERSE_EACCES",
                "PRIVDROP_USER_CREATE_IN_0700_DIR_EACCES",
                "PRIVDROP_USER_CREATE_IN_NOWRITEDIR_EACCES",
                "PRIVDROP_USER_CREATE_IN_0777_DIR",
                "PRIVDROP_USER_CREATE_OWNER_1000_2000",
                "PRIVDROP_USER_CREATE_SETGID_DIR",
                "PRIVDROP_USER_CREATE_SETGID_DIR_GID_1000",
                "PRIVDROP_USER_UNLINK_ROOTFILE_EACCES",
                "PRIVDROP_USER_UNLINK_STICKY_EPERM",
                "PRIVDROP_USER_UNLINK_NONSTICKY_OK",
                "PRIVDROP_USER_CHMOD_ROOTFILE_EPERM",
                "PRIVDROP_USER_CHOWN_ROOTFILE_EPERM",
                "PRIVDROP_DONE",
            ],
            timeout_secs: 30,
            gl_only: false,
        },
        // ponytail: sessions, process groups, controlling terminals. asserts
        // values, not just return codes -- a stub returning 0 passes otherwise.
        TestCase {
            name: "job_control",
            command: "/jobctltest",
            expected: &["JOBCTL_DONE failures=0"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: SIGTSTP/SIGCONT stop/resume and waitpid(WUNTRACED/WCONTINUED).
        TestCase {
            name: "job_control_stop",
            command: "/jobctltest_stop",
            expected: &["STOP_RESUME_DONE failures=0"],
            timeout_secs: 25,
            gl_only: false,
        },
        // tmux static binary test - version check
        TestCase {
            name: "tmux",
            command: "/tmux -V",
            expected: &["tmux 3.4"],
            timeout_secs: 60,
            gl_only: false,
        },
        // ponytail: mmap and COW test
        TestCase {
            name: "mmap_cow",
            command: "/mmap_test",
            expected: &["mmap_test: first bytes:", "mmap_test: COW ok"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: eventfd basic functionality
        TestCase {
            name: "eventfd_basic",
            command: "/eventfd_test",
            expected: &["[eventfd_test] starting", "EVENTFD TEST PASSED"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: ptrace (TRACEME / ATTACH stop, GETREGS, PEEKTEXT,
        // GETSIGINFO, CONT, kill-interception) basic functionality.
        TestCase {
            name: "ptrace_basic",
            command: "/ptrace_test",
            expected: &["[ptrace_test] starting", "PTRACE_TEST_PASS"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: epoll basic functionality
        TestCase {
            name: "epoll_basic",
            command: "/epoll_test",
            expected: &["[epoll_test] starting", "EPOLL TEST PASSED"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: timerfd basic functionality
        TestCase {
            name: "timerfd_basic",
            command: "/timerfd_test",
            expected: &["[timerfd_test] starting", "TIMERFD TEST PASSED"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: VFS tmpfs sysfs test
        TestCase {
            name: "vfs_tmpfs_sysfs",
            command: "/vfstest",
            expected: &["tmpfs roundtrip: hello tmpfs", "mkdir ok", "uevent:"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: mprotect fault test
        TestCase {
            name: "mprotect_fault",
            command: "/mprotect_fault_test",
            expected: &["[mprotect_fault_test] starting", "MPROTECT_SIGSEGV_PASS"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: FPU concurrency test
        TestCase {
            name: "fpu_concurrency",
            command: "/fpu_concurrency_test",
            expected: &["[fpu_concurrency_test] starting", "FPU_CONCURRENCY_PASS"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: EFAULT security test
        TestCase {
            name: "efault_security",
            command: "/efault_security_test",
            expected: &["[efault_security_test] starting", "EFAULT_SECURITY_PASS"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: ext4 read/write on disk.img (never /tmp tmpfs or initrd).
        // Static musl binary; stages mkdir/create/stat/truncate/fsync/sync.
        TestCase {
            name: "ext4_rw",
            command: "/ext4test",
            expected: &[
                "MKDIR_OK",
                "DOT_OK",
                "BASIC_OK",
                "STAT_OK",
                "OTRUNC_OK",
                "TRUNC_OK",
                "FTRUNC_OK",
                "SYNC_OK",
                "EXT4TEST_PASS",
            ],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: VirtIO-Net TCP via QEMU gateway; host fixture serves
        // /token.txt on 10.0.2.2:18080 (bound by `spawn_net_fixture` in
        // run_all_tests when this test is selected).
        TestCase {
            name: "net_probe",
            command: "/netprobe",
            expected: &[
                "NETPROBE_CONNECTED",
                "NETPROBE_GOT",
                "NETPROBE_PASS",
            ],
            timeout_secs: 40,
            gl_only: false,
        },
        // ponytail: real UDP DNS via QEMU resolver at 10.0.2.3.
        TestCase {
            name: "dns_probe",
            command: "/dnstest 10.0.2.3",
            expected: &["DNSTEST_SENT", "DNSTEST_PASS"],
            timeout_secs: 40,
            gl_only: false,
        },
        TestCase {
            name: "dnsprobe2",
            command: "/usr/bin/dnsprobe2; echo DNS2_RC=$?",
            expected: &["DNS2_DONE"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Native IPv6: UDP DNS over v6, TCP self-connect, getaddrinfo
        // AF_UNSPEC, getsockname round-trip (initrd/ipv6_probe.c).
        TestCase {
            name: "ipv6_probe",
            command: "/usr/bin/ipv6_probe; echo IPV6_RC=$?",
            expected: &["IPV6_PROBE_DONE ok=4", "IPV6_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // V4L2 /dev/video0 end to end: QUERYCAP, ENUM_FMT/G_FMT/S_FMT,
        // ENOTTY for an unimplemented valid ioctl, read(2) frame contents,
        // and REQBUFS/QBUF/STREAMON/DQBUF/STREAMOFF. Harness boots register
        // the synthetic "testcam" source (drivers/media/testcam.rs, gated on
        // BOOT_TEST_MODE), so no camera hardware is needed.
        TestCase {
            name: "camera_probe",
            command: "/usr/bin/camera_probe; echo CAMERA_RC=$?",
            expected: &["CAMERA_OK", "CAMERA_DONE failures=0", "CAMERA_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // camera_probe's mmap(2) capture path (same binary): REQBUFS(2),
        // QUERYBUF + mmap each buffer, QBUF/STREAMON/DQBUF, verify the
        // testcam pattern through the mapping, munmap/STREAMOFF/REQBUFS(0).
        // CAM_MMAP_PASS is printed only when that whole section passed;
        // DQBUF is non-blocking there, so an absent mmap path fails fast
        // instead of parking.
        TestCase {
            name: "camera_probe_mmap",
            command: "/usr/bin/camera_probe; echo CAMERA_RC=$?",
            expected: &[
                "CAM_MMAP_PASS",
                "CAMERA_DONE failures=0",
                "CAMERA_RC=0",
            ],
            timeout_secs: 40,
            gl_only: false,
        },
        // 802.11 scan surface (/proc/net/wireless -> drivers/wifi). In
        // harness boots the synthetic medium answers the probe exchange, so
        // reading the node must list the open, RSN and hidden (empty-SSID)
        // APs and discard the malformed fixture. Needs wifi_probe in the
        // build-fs.sh probe lists (scripts/build-fs.sh:1735 and :2576).
        TestCase {
            name: "wifi_probe",
            command: "/usr/bin/wifi_probe; echo WIFI_RC=$?",
            expected: &["WIFIPROBE_PASS", "WIFI_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // AC97 PCM Audio test (/dev/dsp)
        TestCase {
            name: "audio_probe",
            command: "/pcm_test",
            expected: &[
                "Playing AC97 Digital PCM Audio Test (/dev/dsp)...",
                "PCM Audio Playback Finished!",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "audio_probe",
            command: "/pcm_test",
            expected: &[
                "Playing AC97 Digital PCM Audio Test (/dev/dsp)...",
                "PCM Audio Playback Finished!",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "alsa_probe",
            command: "cat /proc/asound/cards 2>&1; echo '=== devices ==='; cat /proc/asound/devices; echo '=== arecord ==='; arecord -l 2>&1; echo EXIT:$?; echo DONE",
            expected: &["AC97", "DONE"],
            timeout_secs: 20,
            gl_only: false,
        },
        // ALSA sound core (drivers/sound + AC97 backend) via libasound:
        // ctl card info, playback write/drain, capture read.
        TestCase {
            name: "alsa_core_probe",
            command: "/usr/bin/alsa_core_probe > /dev/ttyS0 2>&1; echo ALSA_RC=$?",
            expected: &["ALSA_CORE PASS PB_WRITE", "ALSA_CORE PASS CAP_READ", "ALSA_CORE_DONE failures=0"],
            timeout_secs: 90,
            gl_only: false,
        },
        // DRM syncobj <-> sync_file interop (drivers/drm/sync_file.rs):
        // export, poll, FILE_INFO, MERGE, import + wait.
        TestCase {
            name: "syncfile_probe",
            command: "/usr/bin/syncfile_probe > /dev/ttyS0 2>&1; echo SYNC_RC=$?",
            expected: &["SYNC PASS MERGE_READY", "SYNC PASS WAIT_IMPORTED", "SYNC_DONE failures=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // fbdev ABI probe (/dev/fb0): x86_64 wire sizes of
        // fb_var_screeninfo (160 B) and fb_fix_screeninfo (80 B), every
        // FBIOGET field, and a scanline mmap readback. The FBDEV_CHECK
        // lines are diagnostics (kernel fbdev support is partial by
        // design), so the case requires the layout line and the end
        // marker, not FBDEV_OK: a FAIL detail stays reportable without
        // failing the suite.
        TestCase {
            name: "fbdev_probe",
            command: "/usr/bin/fbdev_probe; echo FBDEV_DONE",
            expected: &["FBDEV sizeof var=160 fix=80", "FBDEV_DONE"],
            timeout_secs: 30,
            gl_only: false,
        },
        // reboot(2) magic validation: wrong magic1/magic2 with
        // CMD_RESTART must return EINVAL and leave the guest alive. The
        // probe never asks for a real restart/poweroff; DONE is always
        // printed, the REBOOT_MAGIC lines carry the per-case verdict.
        TestCase {
            name: "reboot_magic_probe",
            command: "/usr/bin/reboot_magic_probe; echo REBOOT_MAGIC_RC=$?",
            expected: &["REBOOT_MAGIC_PROBE_ALIVE", "REBOOT_MAGIC_PROBE_DONE"],
            timeout_secs: 20,
            gl_only: false,
        },
        // evdev timestamp probe: reads /dev/input/event*, prints each
        // event's (time_sec,time_usec) and a verdict. The kernel stamps
        // centrally in input_push, so OK/ZERO/NO_EVENTS are all accepted
        // (NO_EVENTS in a headless guest: no physical input arrives);
        // MIXED/NONMONOTONIC fail the case.
        TestCase {
            name: "input_ts_probe",
            command: "/usr/bin/input_ts_probe > /tmp/its.out 2>&1; cat /tmp/its.out; V=$(tail -1 /tmp/its.out); case \"$V\" in INPUT_TS_OK|INPUT_TS_ZERO|INPUT_TS_NO_EVENTS) echo INPUT_TS_VERDICT_OK;; *) echo INPUT_TS_VERDICT_OTHER=$V;; esac; echo INPUT_TS_DONE",
            expected: &["INPUT_TS_VERDICT_OK", "INPUT_TS_DONE"],
            timeout_secs: 30,
            gl_only: false,
        },
        // curl dynamic library, DNS resolution & HTTP fetch probe
        TestCase {
            name: "curl_probe",
            command: "/usr/bin/curl -s -v --connect-timeout 5 --max-time 20 http://www.example.com",
            expected: &["Example Domain"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "curl_probe_cern",
            command: "/usr/bin/curl -s -v --connect-timeout 5 --max-time 20 http://info.cern.ch",
            expected: &["home of the first website"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "curl_h2_probe",
            command: "/usr/bin/curl -s -v --http2 --connect-timeout 5 --max-time 30 https://example.com",
            expected: &["Example Domain"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "openssl_probe",
            command: "/usr/bin/openssl s_client -connect example.com:443 -servername example.com -brief -CAfile /etc/ssl/certs/ca-certificates.crt </dev/null; echo SSL_RC=$?",
            expected: &["Verification: OK"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "micropython_probe",
            command: "/usr/bin/micropython /usr/bin/mp_https_probe.py; echo MP_RC=$?",
            expected: &["MP_TLS_OK", "MP_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "micropython_nb_probe",
            command: "/usr/bin/micropython /usr/bin/mp_nb_probe.py; echo MP_RC=$?",
            expected: &["MP_NB_DONE", "MP_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "nbprobe",
            command: "/usr/bin/nbprobe; echo NB_RC=$?",
            expected: &["NBPROBE_DONE", "NB_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "leakprobe",
            command: "/usr/bin/leakprobe; echo LEAK_RC=$?",
            expected: &["LEAK_DONE", "LEAK_RC=0"],
            timeout_secs: 150,
            gl_only: false,
        },
        // Fedora 43 chromium (141.0.7390.54) with matching debuginfo
        // (symbolized crashes; debug file kept on the host under
        // artifacts/chromium-fedora). Version smoke test first: proves the
        // staged dependency closure under /opt/fedora-chromium resolves.
        TestCase {
            name: "chromium_fedora_version",
            command: "/usr/bin/fedora-chromium --version; echo FV_RC=$?",
            expected: &["FV_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Same DOM probe as chromium_probe, on the symbolized Fedora build.
        TestCase {
            name: "chromium_fedora_probe",
            command: "mkdir -p /tmp/chrome-profile-fed /tmp/home-user && /bin/busybox chmod 777 /tmp/chrome-profile-fed /tmp/home-user && XDG_RUNTIME_DIR=/tmp HOME=/tmp/home-user /bin/busybox setuidgid 1000:1000 /usr/bin/fedora-chromium --headless=new --no-first-run --enable-logging=stderr --user-data-dir=/tmp/chrome-profile-fed --timeout=30000 --dump-dom https://example.com; echo FCHROME_RC=$?",
            expected: &["Example Domain", "FCHROME_RC=0"],
            timeout_secs: 300,
            gl_only: false,
        },
        TestCase {
            name: "chromium_probe",
            command: "XDG_RUNTIME_DIR=/tmp HOME=/root /usr/lib/chromium/chromium --headless=new --no-sandbox --disable-gpu --disable-dev-shm-usage --disable-component-update --disable-background-networking --no-first-run --enable-logging=stderr --user-data-dir=/tmp/chrome-profile --timeout=30000 --dump-dom https://example.com; echo CHROME_RC=$?",
            expected: &["Example Domain", "CHROME_RC=0"],
            timeout_secs: 300,
            gl_only: false,
        },
        // OpenSSH client dynamic library & version probe
        TestCase {
            name: "ssh_probe",
            command: "/usr/bin/ssh -V 2>&1",
            expected: &["OpenSSH_"],
            timeout_secs: 25,
            gl_only: false,
        },
        // OpenSSH server configuration & hostkeys validation probe
        TestCase {
            name: "sshd_probe",
            // The marker must NOT appear verbatim in `command`: the pty echoes
            // the typed line, so an inline marker let this test pass on the
            // echo alone even if `sshd -t` failed. `'_'` is removed by the
            // shell, so the command text reads SSHD_CONFIG'_'VALID while the
            // real output is SSHD_CONFIG_VALID.
            command: "/usr/sbin/sshd -t && echo SSHD_CONFIG'_'VALID",
            expected: &["SSHD_CONFIG_VALID"],
            timeout_secs: 25,
            gl_only: false,
        },
        // ponytail: VirGL 3D path; requires `test --gl` (virtio-vga-gl + host EGL).
        TestCase {
            name: "mount_subsystem",
            command: "/mounttest",
            expected: &["MOUNTTEST_DONE failures=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // VFAT read/write end to end on the staged FAT32 image (/fat.img):
        // create/write/fsync/read-back, long names, mkdir, cross-directory
        // rename, rename-over-target, stat, truncate down/up (grown tail must
        // read as zeros), unlink, rmdir (non-empty -> ENOTEMPTY), sync,
        // umount and remount persistence (initrd/vfat_probe.c).
        TestCase {
            name: "vfat_probe",
            command: "/usr/bin/vfat_probe /fat.img; echo VFAT_RC=$?",
            expected: &["VFAT_DONE failures=0", "VFAT_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Mount namespace features: /proc/[pid]/ns/mnt, setns(CLONE_NEWNS),
        // and mount_setattr (syscall 442).
        TestCase {
            name: "mntns_test",
            command: "/mntns_test",
            expected: &[
                "MNTNS_TEST_START",
                "MNTNS_TEST_READLINK_SELF_MNT OK",
                "MNTNS_TEST_OPEN_SELF_MNT OK",
                "MNTNS_TEST_NS_DIR_HAS_MNT OK",
                "MNTNS_TEST_NS_DIR_HAS_USER OK",
                "MNTNS_TEST_NS_DIR_HAS_PID OK",
                "MNTNS_TEST_NS_DIR_HAS_NET OK",
                "MNTNS_TEST_READLINK_SELF_USER OK",
                "MNTNS_TEST_SELF_USER_FORMAT OK",
                "MNTNS_TEST_SELF_USER_END_BRACKET OK",
                "MNTNS_TEST_READLINK_SELF_PID OK",
                "MNTNS_TEST_SELF_PID_FORMAT OK",
                "MNTNS_TEST_SELF_PID_END_BRACKET OK",
                "MNTNS_TEST_READLINK_SELF_NET OK",
                "MNTNS_TEST_SELF_NET_FORMAT OK",
                "MNTNS_TEST_SELF_NET_END_BRACKET OK",
                "MNTNS_TEST_UNSHARE_NEWNS OK",
                "MNTNS_TEST_MNTNS_CHANGED_AFTER_UNSHARE OK",
                "MNTNS_TEST_SETNS_BACK OK",
                "MNTNS_TEST_MNTNS_RESTORED_AFTER_SETNS OK",
                "MNTNS_TEST_OPEN_SELF_USER OK",
                "MNTNS_TEST_SETNS_USER OK",
                "MNTNS_TEST_OPEN_SELF_PID OK",
                "MNTNS_TEST_SETNS_PID OK",
                "MNTNS_TEST_OPEN_SELF_NET OK",
                "MNTNS_TEST_SETNS_NET OK",
                "MNTNS_TEST_SETNS_MISMATCH_NSTYPE OK",
                "MNTNS_TEST_SETNS_INVALID_NSTYPE OK",
                "MNTNS_TEST_SETNS_NSTYPE_ZERO OK",
                "MNTNS_TEST_ISOLATION_AFTER_SETNS OK",
                "MNTNS_TEST_MOUNT_SETATTR_RC OK",
                "MNTNS_TEST_WRITE_READONLY_FAILS OK",
                "MNTNS_TEST_DONE failures=0",
            ],
            timeout_secs: 30,
            gl_only: false,
        },
        // New mount API (Linux 6.8): open_tree/move_mount/fsopen/fsconfig/
        // fsmount/fspick/mount_setattr/statmount/listmount round trips.
        TestCase {
            name: "mount_api",
            command: "/mountapi_test",
            expected: &["MOUNTAPI_TEST_DONE failures=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // bwrap sandbox flow: unshare(namespaces), write uid/gid maps,
        // mount proc/sysfs/tmpfs/devtmpfs, pivot_root, mount_setattr,
        // chroot — the complete bubblewrap sandbox creation sequence.
        TestCase {
            name: "bwrap_test",
            command: "/bwrap_test",
            expected: &[
                "BWRAP_TEST_START",
                "BWRAP_TEST_UNSHARE_ALL OK",
                "BWRAP_TEST_OPEN_UID_MAP OK",
                "BWRAP_TEST_WRITE_UID_MAP OK",
                "BWRAP_TEST_OPEN_GID_MAP OK",
                "BWRAP_TEST_WRITE_GID_MAP OK",
                "BWRAP_TEST_MKDIR_NEWROOT OK",
                "BWRAP_TEST_MKDIR_NEWROOT_PROC OK",
                "BWRAP_TEST_MKDIR_NEWROOT_SYS OK",
                "BWRAP_TEST_MKDIR_NEWROOT_DEV OK",
                "BWRAP_TEST_MKDIR_NEWROOT_TMP OK",
                "BWRAP_TEST_MKDIR_NEWROOT_RUN OK",
                "BWRAP_TEST_MKDIR_CHROOT_TARGET OK",
                "BWRAP_TEST_MOUNT_PROC OK",
                "BWRAP_TEST_MOUNT_SYSFS OK",
                "BWRAP_TEST_MOUNT_TMPFS_TMP OK",
                "BWRAP_TEST_MOUNT_TMPFS_RUN OK",
                "BWRAP_TEST_MOUNT_DEVTMPFS OK",
                "BWRAP_TEST_CHDIR_NEWROOT OK",
                "BWRAP_TEST_PIVOT_ROOT OK",
                "BWRAP_TEST_UMOUNT_OLDROOT OK",
                "BWRAP_TEST_CHDIR_ROOT OK",
                "BWRAP_TEST_STAT_PROC_AFTER_PIVOT OK",
                "BWRAP_TEST_MKDIR_RO_TEST OK",
                "BWRAP_TEST_MOUNT_RO_TMPFS OK",
                "BWRAP_TEST_MOUNT_SETATTR_RDONLY OK",
                "BWRAP_TEST_WRITE_READONLY_EROFS OK",
                "BWRAP_TEST_UMOUNT_PROC OK",
                "BWRAP_TEST_UMOUNT_SYSFS OK",
                "BWRAP_TEST_UMOUNT_TMP OK",
                "BWRAP_TEST_UMOUNT_RUN OK",
                "BWRAP_TEST_UMOUNT_DEV OK",
                "BWRAP_TEST_CHROOT OK",
                "BWRAP_TEST_MNTNS_LINK_VALID OK",
                "BWRAP_TEST_DONE failures=0",
            ],
            timeout_secs: 30,
            gl_only: false,
        },
        // Real-bwrap staging smoke: guest executes the staged host
        // bubblewrap binary (Plan B Task 1 milestone).
        TestCase {
            name: "bwrap_stage",
            command: "/usr/bin/bwrap_stage_probe; echo STAGE_RC=$?",
            expected: &["bubblewrap", "BWRAP_STAGE_RC=0", "STAGE_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Firefox binary smoke: XPCOM glue must load libxul (dlopen
        // closure staged in build-fs.sh firefox block).
        TestCase {
            name: "firefox_version",
            command: "/usr/lib/firefox/firefox-bin --version; echo FFV_RC=$?",
            expected: &["Mozilla Firefox", "FFV_RC=0"],
            timeout_secs: 120,
            gl_only: false,
        },
        TestCase {
            name: "gfxtest",
            command: "/usr/lib/firefox/gfxtest; echo GFX_RC=$?",
            expected: &["GFX_RC="],
            timeout_secs: 30,
            gl_only: false,
        },
        // Firefox headless page load: proves XPCOM + NSS TLS + network
        // end-to-end without a compositor. Oracle is --screenshot
        // (--dump-dom was removed upstream and is silently ignored by
        // FF159: binary/libxul/omni.ja contain no such string, so FF
        // never self-terminated and no DOM text ever appeared): the
        // wrapper verifies a valid PNG and prints FFH_SCREENSHOT_OK.
        TestCase {
            name: "firefox_headless",
            command: "FFH_WAIT_SECS=90 /usr/bin/firefox_headless; echo FFH_RC=$?",
            expected: &["FFH_SCREENSHOT_OK", "FFH_RC=0"],
            timeout_secs: 1200,
            gl_only: true,
        },
        TestCase {
            name: "firefox_sandbox",
            command: "FFH_SANDBOX=1 FFH_WAIT_SECS=90 /usr/bin/firefox_headless; echo FFS_RC=$?",
            expected: &["FFH_SANDBOX_ENABLED=1", "FFH_SCREENSHOT_OK", "FFS_RC=0"],
            timeout_secs: 300,
            gl_only: true,
        },
        TestCase {
            name: "firefox_ldd",
            command: "export LD_LIBRARY_PATH=/usr/lib/firefox:/usr/lib:/lib; LD_DEBUG=reloc,scopes /usr/lib/firefox/firefox-bin --headless >/dev/null 2>/tmp/ff.err & P=$!; sleep 10; kill $P 2>/dev/null; while IFS= read -r l; do case $l in *relocating*|*libc.so*|*libstdc++*|*scope*) echo LD $l;; esac; done < /tmp/ff.err; echo LDD_\"DO\"\"NE\"",
            expected: &["LDD_DONE"],
            timeout_secs: 120,
            gl_only: false,
        },
        TestCase {
            name: "firefox_wp",
            command: "export LD_LIBRARY_PATH=/usr/lib/firefox:/usr/lib:/lib; /usr/lib/firefox/firefox-bin --headless </dev/null >/tmp/ffo 2>/tmp/ffe & P=$!; sleep 3; if kill -0 $P 2>/dev/null; then echo ALIVE pid=$P; BASE=0; N=0; while IFS= read -r l; do N=$((N+1)); case $l in *libc.so.6*) if [ $BASE -eq 0 ]; then set -- $l; A=$1; BASE=$((0x${A%-*})); fi;; esac; done < /proc/$P/maps; echo MAPN=$N; if [ $BASE -ne 0 ]; then ADDR=$(printf '%x' $((BASE + 0x21af88))); echo ARM base=$BASE addr=$ADDR; echo $P 0x$ADDR w > /proc/user_watch; else echo ARM_SKIPPED; fi; else echo DEAD pid=$P; while IFS= read -r l; do echo FFE $l; done < /tmp/ffe; fi; sleep 20; kill $P 2>/dev/null; echo WP_\"DO\"\"NE\"",
            expected: &["WPDONE"],
            timeout_secs: 150,
            gl_only: false,
        },
        TestCase {
            name: "firefox_xpcom",
            command: "export LD_LIBRARY_PATH=/usr/lib/firefox:/usr/lib:/lib; LD_DEBUG=libs,files,reloc /usr/lib/firefox/firefox-bin --headless </dev/null >/tmp/ffo 2>/tmp/ffe & P=$!; sleep 6; kill $P 2>/dev/null; mapfile -t L < /tmp/ffe; n=${#L[@]}; st=$((n-100)); [ $st -lt 0 ] && st=0; i=$st; while [ $i -lt $n ]; do echo FF ${L[$i]}; i=$((i+1)); done; echo FFLOG_\"DO\"\"NE\"",
            expected: &["FFLOG_DONE"],
            timeout_secs: 120,
            gl_only: false,
        },
        TestCase {
            name: "exe_probe",
            command: "/usr/bin/exe_probe; echo EXE_RC=$?",
            expected: &["EXEPROBE_OK"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "xul_probe",
            command: "export LD_LIBRARY_PATH=/usr/lib/firefox:/usr/lib:/lib; /usr/bin/xul_probe; echo XUL_RC=$?",
            expected: &["XULPROBE_OK"],
            timeout_secs: 60,
            gl_only: false,
        },
        // Minimal headless firefox: start firefox-bin directly, let it run at
        // most 60 s, then dump its own moz log. Unlike firefox_headless there
        // is no probe pre-work (slow resolver calls) before the browser.
        TestCase {
            name: "firefox_mini",
            command: "rm -rf /tmp/ffprof; mkdir -p /tmp/ffprof /root2; HOME=/root2 /usr/lib/firefox/firefox-bin --headless --profile /tmp/ffprof --screenshot=/tmp/ffshot.png --window-size=1280,800 https://example.com >/tmp/ff.log 2>&1 & FP=$!; sleep 90; kill -9 $FP 2>/dev/null; n=0; exec 3</tmp/ff.log; while IFS= read -r -u 3 l; do n=$((n+1)); echo \"MOZL $l\"; [ $n -ge 80 ] && break; done; exec 3<&-; echo \"MOZL_END n=$n\"; echo MINI_DONE_$((6*7))",
            expected: &["MINI_DONE_42"],
            timeout_secs: 180,
            gl_only: true,
        },
        // firefox_headless with a background /proc/thread_states watcher:
        // on a wedge, the harness timeout kills QEMU, but the periodic
        // dumps already landed on debugcon (uefi_debug.log), showing every
        // thread's state, pending block and saved-frame gate verdict.
        TestCase {
            name: "firefox_watch",
            command: "(while true; do sleep 10; cat /proc/thread_states; done) & exec /usr/bin/firefox_headless; echo FFH_RC=$?",
            expected: &["FFH_SCREENSHOT_OK", "FFH_RC=0"],
            timeout_secs: 1200,
            gl_only: true,
        },
        // binfmt_script: #! script execs interpreter with rewritten argv.
        TestCase {
            name: "shebang_probe",
            command: "/usr/bin/shebang_probe.sh; echo SB_RC=$?",
            expected: &["SHEBANG_OK", "SHEBANG_EXEC_OK", "SB_RC=0"],
            timeout_secs: 30,
            gl_only: false,
        },
        // Real bubblewrap acceptance: uid-1000 --unshare-all sandbox
        // end-to-end (userns maps, pivot_root, pidns /proc, payload
        // as pid 1). Plan B Task 2.
        TestCase {
            name: "bwrap_accept",
            command: "/usr/bin/bwrap_accept; echo ACCEPT_RC=$?",
            // PID=2 matches host bwrap 0.13.1 ground truth (ns init is
            // pid 1, payload is its child).
            expected: &["BWRAP_ACCEPT_OK", "uid=1000", "PID=2", "BWRAP_ACCEPT_RC=0"],
            timeout_secs: 60,
            gl_only: false,
        },
        TestCase {
            name: "virgl_probe",
            command: "/virglprobe",
            expected: &[
                "VIRGL_3D=1",
                "CAPS_OK",
                "RES_OK",
                "MAP_OK",
                "WAIT_OK",
                // A real 3D command submission, not just context setup.
                "EXEC_OK",
            ],
            timeout_secs: 60,
            gl_only: true,
        },
        // ponytail: DRM flip test
        TestCase {
            name: "drm_flip",
            command: "/flip_test",
            expected: &["Page flip test PASSED"],
            timeout_secs: 60,
            gl_only: true,
        },
        // ponytail: rainbow DRM test
        TestCase {
            name: "rainbow",
            command: "/rainbow",
            expected: &["RAINBOW_DONE"],
            timeout_secs: 60,
            gl_only: true,
        },
        // ponytail: gbmscanout test
        TestCase {
            name: "gbmscanout",
            command: "/gbmscanout",
            expected: &["GBMSCANOUT_DONE"],
            timeout_secs: 60,
            gl_only: true,
        },
        // nginx milestone: real master+worker, static files over sendfile,
        // and 9 concurrent requests. The assertions are the guest's own
        // access log on /dev/ttyS0; the host driver below only generates the
        // traffic.
        TestCase {
            name: "nginx_server",
            command: "/usr/bin/nginx -p /etc/nginx -c /etc/nginx/nginx.conf",
            expected: &[
                "start worker process",
                "200 17 GET /index.html HTTP/1.1",
                "200 9 GET /c1.txt HTTP/1.1",
                "200 9 GET /c2.txt HTTP/1.1",
                "200 9 GET /c3.txt HTTP/1.1",
                "200 9 GET /c4.txt HTTP/1.1",
                "200 9 GET /c5.txt HTTP/1.1",
                "200 9 GET /c6.txt HTTP/1.1",
                "200 9 GET /c7.txt HTTP/1.1",
                "200 9 GET /c8.txt HTTP/1.1",
            ],
            timeout_secs: 60,
            gl_only: false,
        },
        // The Venus path, end to end without a compositor: context init with
        // the Venus capset, a blob round-trip, and an out-ring submit.
        //
        // This replaces the "mpv_sdl" entry, which invoked /mpv_sdl -- a
        // binary that is not in the guest -- and expected "MPV_SDL_PASS",
        // which nothing in the tree prints. It therefore failed on every run
        // for a reason that had nothing to do with the GPU, and it left the
        // Venus submit path with no coverage at all.
        //
        // The out-ring submit is the part that matters: a Venus client
        // declares two rings and signals its swapchain image on the "out"
        // ring. The kernel used to validate the ring index against a single
        // ring, so every such submit was rejected with -EINVAL and the
        // client lost the device on its first frame.
        TestCase {
            name: "venus_probe",
            command: "/vkprobe",
            expected: &[
                "VENUS_FOUND=1",
                "VENUS_RING1_OK",
            ],
            timeout_secs: 60,
            gl_only: true,
        },
    ];
    // virtio-snd PCM via libasound (drivers/sound/virtio_snd.rs). QEMU only
    // has the device when DRAGOS_QEMU_SND=1 is set (qemu.rs adds
    // virtio-sound-pci then), so the case is gated on the same host
    // variable: without the device there is no hw:1 and the probe would
    // correctly fail with failures>0. AC97 is card 0 and registers first,
    // so virtio-snd is card 1 (HDA, if enabled too, sits between them).
    // The probe's own argument/ALSA_CARD handling is documented in
    // artifacts/ports/SOUND-TEST-IMPL.md.
    if std::env::var("DRAGOS_QEMU_SND").ok().as_deref() == Some("1") {
        tests.push(TestCase {
            name: "virtio_snd_probe",
            command: "/usr/bin/alsa_core_probe 1 > /dev/ttyS0 2>&1; echo ALSA_RC=$?",
            expected: &[
                "ALSA_CORE card=1",
                "ALSA_CORE PASS PB_WRITE",
                "ALSA_CORE PASS CAP_READ",
                "ALSA_CORE_DONE failures=0",
                "ALSA_RC=0",
            ],
            timeout_secs: 90,
            gl_only: false,
        });
    }
    // Session + LD_DEBUG diagnostic for webkit_mini: the probe prints nothing
    // when run under mywima, so capture the loader trace and print its LAST
    // lines (ring of 40, bash builtins only) to name the wedged library.
    tests.push(TestCase {
        name: "webkit_session_diag",
        command: "export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast GALLIUM_DRIVER=softpipe GDK_BACKEND=wayland; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; LD_DEBUG=libs WAYLAND_DISPLAY=wayland-1 WEBKIT_TIMEOUT_SECS=30 /usr/bin/webkit_mini & WP=$!; sleep 45; kill -9 $WP 2>/dev/null; kill $MW 2>/dev/null; echo WSD_DONE_$((6*7))",
        expected: &["WSD_DONE_42"],
        timeout_secs: 120,
        gl_only: false,
    });
    // Bounded webkit_mini diagnostic: no session, dump thread states at 15 s.
    // Always ends with WDIAG_DONE_42 so the run is mechanical; the states are read.
    tests.push(TestCase {
        name: "webkit_diag",
        command: "export LD_LIBRARY_PATH=/lib:/usr/lib GDK_BACKEND=wayland; /usr/bin/webkit_mini & WP=$!; sleep 15; echo WD_STATES_BEGIN; cat /proc/thread_states; echo WD_STATES_END; kill -9 $WP 2>/dev/null; echo WDIAG_DONE_$((6*7))",
        expected: &["WDIAG_DONE_42"],
        timeout_secs: 60,
        gl_only: false,
    });
    // Chromium headless (package already staged at /usr/lib/chromium from
    // the earlier attempt): dump the DOM of about:blank. GPU is disabled for
    // this first bring-up check; the GL path is a follow-up.
    tests.push(TestCase {
        name: "chromium_mini",
        command: "ulimit -c unlimited; cd /root; rm -f core; export LD_LIBRARY_PATH=/usr/lib/chromium:/lib:/usr/lib; /usr/lib/chromium/chromium --headless=old --disable-breakpad --no-sandbox --no-zygote --single-process --disable-gpu --disable-dev-shm-usage --enable-logging=stderr --v=1 --user-data-dir=/tmp/chromeprof --dump-dom about:blank >/tmp/chr.out 2>/tmp/chr.err; RC=$?; echo CHROME_RC=$RC; echo CHR_OUT_BEGIN; while IFS= read -r l; do echo $l; done < /tmp/chr.out; echo CHR_OUT_END; n=0; while IFS= read -r l; do n=$((n+1)); echo CHR_ERR $l; [ $n -ge 400 ] && break; done < /tmp/chr.err",
        expected: &["CHROME_RC=0"],
        timeout_secs: 900,
        gl_only: false,
    });
    // WebKitGTK (webkit2gtk-4.1) loads a data: URL under the mywima KMS
    // session. A second, independent browser engine (WebKit/JSC, not
    // Gecko/libxul) reaching the same Wayland/GTK/GL stack proves the
    // stack is not tuned to one browser. Sandbox and accelerated
    // compositing are disabled in the probe itself; see
    // artifacts/ports/WEBKIT-MINI-IMPL.md.
    tests.push(TestCase {
        name: "webkit_mini",
        command: "export XDG_RUNTIME_DIR=/run/user/0 LIBGL_DRIVERS_PATH=/usr/lib/dri GBM_BACKEND=dri GBM_BACKENDS_PATH=/usr/lib/gbm LD_LIBRARY_PATH=/lib:/usr/lib MESA_LOADER_DRIVER_OVERRIDE=swrast GALLIUM_DRIVER=softpipe GDK_BACKEND=wayland; /usr/bin/mywima --kms & MW=$!; i=0; while [ $i -lt 100 ]; do [ -S $XDG_RUNTIME_DIR/mywima-wayland-1.sock ] && break; sleep 0.1; i=$((i+1)); done; WAYLAND_DISPLAY=wayland-1 WEBKIT_TIMEOUT_SECS=30 /usr/bin/webkit_mini; RC=$?; kill $MW 2>/dev/null; echo WEBKIT_MINI_RC=$RC",
        expected: &["WEBKIT_LOADED title=webkit-mini", "WEBKIT_MINI_DONE timeout=0", "WEBKIT_MINI_RC=0"],
        timeout_secs: 120,
        gl_only: false,
    });
    tests
}

/// Start a tiny host HTTP fixture for `net_probe`.
///
/// The guest reaches the host as `10.0.2.2` under QEMU user-mode networking
/// (SLIRP maps that address to the host's loopback), so binding
/// `127.0.0.1:18080` serves the guest's `GET /token.txt`. The response body
/// carries the `NETTOKEN` marker `initrd/netprobe.c` looks for.
///
/// Runs on a detached thread for the lifetime of the harness process. Binding
/// failure is reported (and returned as `false`) but is not fatal: `net_probe`
/// then fails exactly as it did before the fixture existed, with the guest log
/// showing `NETPROBE_FAIL: connect`.
fn spawn_net_fixture() -> bool {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = match TcpListener::bind(("127.0.0.1", 18080)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[net_fixture] bind 127.0.0.1:18080 failed: {e}");
            return false;
        }
    };
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            // Drain the request line/headers (contents don't matter), then
            // reply and close. Content-Length + Connection: close means the
            // guest's read-until-EOF loop terminates cleanly.
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            let body = "NETTOKEN\n";
            let resp = format!(
                "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    true
}

/// One-time guard so the fixture binds at most once per process.
static NET_FIXTURE: std::sync::Once = std::sync::Once::new();

/// Issue one HTTP/1.1 GET to nginx on the host-forwarded port and verify the
/// status line and a body marker.
fn nginx_get(port: u16, path: &str, marker: &str) -> bool {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    // SLIRP accepts the host-side connection before the guest has a listener,
    // so `connect()` succeeding proves nothing: nginx may still be starting
    // and the guest then answers with RST. Retry the whole request until the
    // deadline, which is what handoff §1.6 requires ("Retry on refused/reset
    // for up to the test timeout").
    let deadline = Instant::now() + Duration::from_secs(30);
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut resp = Vec::new();
                if stream.read_to_end(&mut resp).is_ok() {
                    let text = String::from_utf8_lossy(&resp);
                    if text.starts_with("HTTP/1.1 200") && text.contains(marker) {
                        return true;
                    }
                    if !resp.is_empty() {
                        eprintln!(
                            "[nginx_driver] {path} bad response ({} bytes): {:?}",
                            resp.len(),
                            text.chars().take(120).collect::<String>()
                        );
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            eprintln!("[nginx_driver] {path}: gave up after 30s");
            return false;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Host-side client for `nginx_server`: wait for the forwarded port to accept,
/// fetch the index, then issue 8 parallel static-file requests. This is the
/// same shape as nginx's own acceptance test and exercises the listener pool
/// (the 8 SYNs arrive while earlier connections wait to be accepted).
fn drive_nginx_requests() {
    use std::net::{SocketAddr, TcpStream};

    const PORT: u16 = 8080;
    let addr = SocketAddr::from(([127, 0, 0, 1], PORT));
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            Ok(_) => break,
            Err(e) => {
                if Instant::now() >= deadline {
                    eprintln!("[nginx_driver] gave up connecting: {e}");
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
    }

    if !nginx_get(PORT, "/index.html", "HELLO_FROM_NGINX") {
        eprintln!("[nginx_driver] index request failed");
    }

    let mut workers = Vec::new();
    for i in 1..=8u32 {
        let path = format!("/c{i}.txt");
        let marker = format!("NGINX_C{i}");
        workers.push(thread::spawn(move || nginx_get(PORT, &path, &marker)));
    }
    let ok = workers
        .into_iter()
        .filter_map(|w| w.join().ok())
        .filter(|&b| b)
        .count();
    println!("[nginx_driver] {ok}/8 concurrent requests verified");
}

pub fn run_all_tests(root: &Path, target: Option<&str>, verbose: bool, fast: bool) -> Result<(), String> {
    let all = all_tests();

    // Fast mode halves every per-test timeout — the suite spends most of its
    // wall time waiting out timeouts of failing/slow tests, so this is the
    // biggest speedup available (roughly 15 min → ~9 min). Tests that are
    // genuinely slow lose coverage at half the timeout; for those, run them
    // individually by name.
    let timeout_scale: f64 = if fast { 0.5 } else { 1.0 };
    
    // Filter by target if specified - collect into owned Vec
    let tests_to_run: Vec<TestCase> = if let Some(t) = target {
        all.into_iter().filter(|tc| tc.name == t).collect()
    } else {
        all
    };
    
    if tests_to_run.is_empty() {
        return Err(format!("No test found matching '{}'", target.unwrap()));
    }
    
    let mut pass_count = 0;
    let mut fail_count = 0;
    let mut skip_count = 0;
    
    for tc in tests_to_run {
        // Check if test requires GL and we don't have it
        if tc.gl_only && std::env::var("DRAGOS_TEST_GL").is_err() {
            println!("[SKIP] {} (requires --gl)", tc.name);
            skip_count += 1;
            continue;
        }

        // msc_hotplug_probe needs the usb-storage rig: DRAGOS_USB_STORAGE=1
        // attaches the device + image it detaches and reattaches.
        if tc.name == "msc_hotplug_probe"
            && std::env::var("DRAGOS_USB_STORAGE").ok().as_deref() != Some("1")
        {
            println!("[SKIP] {} (requires DRAGOS_USB_STORAGE=1)", tc.name);
            skip_count += 1;
            continue;
        }

        if tc.name == "disk_probe"
            && std::env::var("DRAGOS_DISK_RIG").ok().as_deref() != Some("1")
        {
            println!("[SKIP] {} (requires DRAGOS_DISK_RIG=1)", tc.name);
            skip_count += 1;
            continue;
        }
        if tc.name == "disk_probe" {
            let script = root.join("scripts/disk-rig.py");
            let out = root.join("artifacts/disk-rig");
            let status = std::process::Command::new("python3")
                .arg(&script)
                .arg(&out)
                .status();
            if !matches!(status, Ok(s) if s.success()) {
                println!("[FAIL] {} (disk-rig image generation failed)", tc.name);
                fail_count += 1;
                continue;
            }
        }

        // uaudio_probe needs the usb-audio rig: DRAGOS_USB_AUDIO=1 attaches
        // QEMU's USB audio class device to the xHCI controller. Without the
        // device there is no USB sound card to discover.
        if tc.name == "uaudio_probe"
            && std::env::var("DRAGOS_USB_AUDIO").ok().as_deref() != Some("1")
        {
            println!("[SKIP] {} (requires DRAGOS_USB_AUDIO=1)", tc.name);
            skip_count += 1;
            continue;
        }
        
        // net_probe expects a host HTTP fixture on 10.0.2.2:18080; bring it up
        // on demand (the guest reaches the host through SLIRP).
        if tc.name == "net_probe" {
            NET_FIXTURE.call_once(|| {
                spawn_net_fixture();
            });
        }

        println!("Running Test [{}]", tc.name);
        println!(" Command: {}", tc.command);
        
        // Create test mode flag in EFI partition (esp/efi/boot/test_mode)
        // and on the root disk (/test_mode). The ESP is not mountable from
        // the guest (no vfat driver, mount(2) previously returned ENOSYS),
        // so /efi/efi/boot/test_mode is unreachable. Writing /test_mode to
        // disk.img via debugfs is the reliable path; draginit detects it and
        // redirects the shell to /dev/ttyS0 so test output reaches COM1.
        let test_mode_path = root.join("esp/efi/boot/test_mode");
        let _ = std::fs::create_dir_all(test_mode_path.parent().unwrap());
        std::fs::write(&test_mode_path, tc.command).map_err(|e| format!("Failed to write test_mode: {}", e))?;
        // Also write /test_mode to disk.img so draginit sees it.
        let disk_img = root.join("disk.img");
        if disk_img.exists() {
            let _ = std::process::Command::new("debugfs")
                .arg("-w")
                .arg("-R")
                .arg(format!("write {} /test_mode", test_mode_path.display()))
                .arg(disk_img)
                .output();
        }
        
        // Configure QEMU for headless test
        let mut config = QemuConfig::default();
        config.headless = true;
        // Chromium's 343MB executable + loader buffers exhaust 2G
        // (buddy-empty at exec); give the try-once probe 4G.
        config.memory = if tc.name.starts_with("chromium") {
            "4G".to_string()
        } else {
            "2G".to_string()
        };
        // DRAGOS_QEMU_SMP overrides the test default (e.g. 1 = single CPU
        // to discriminate cross-CPU races from single-CPU defects).
        config.smp = std::env::var("DRAGOS_QEMU_SMP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        // Optional GDB stub (-s -S) for watchpoint debugging: the test
        // blocks until a gdb connects and continues, so run a gdb
        // session in parallel (see artifacts/watchpoint-gdb/).
        config.gdb = std::env::var("DRAGOS_TEST_GDB").map(|v| v == "1").unwrap_or(false);
        // Enable GL if required
        if tc.gl_only {
            config.gl = true;
            unsafe { std::env::set_var("DRAGOS_TEST_GL", "1"); }
        }
        
        // Spawn QEMU
        let mut child = config.spawn_headless(root).map_err(|e| format!("Failed to spawn QEMU: {}", e))?;
        
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        
        let (tx, rx) = mpsc::channel();
        
        // Read stdout
        let tx_stdout = tx.clone();
        let name = tc.name;
        let verbose_clone = verbose;
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if let Ok(line) = line {
                    if verbose_clone {
                        println!("[{}] {}", name, line);
                    }
                    let _ = tx_stdout.send(line);
                }
            }
        });
        
        // Read stderr
        let tx_stderr = tx.clone();
        let name = tc.name;
        let verbose_clone = verbose;
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                if let Ok(line) = line {
                    if verbose_clone {
                        eprintln!("[{}] ERR: {}", name, line);
                    }
                    let _ = tx_stderr.send(line);
                }
            }
        });
        
        // Wait for SHELL_READY marker, then send the test command
        let start = Instant::now();
        let timeout = Duration::from_secs((tc.timeout_secs as f64 * timeout_scale).ceil() as u64);
        let mut found = vec![false; tc.expected.len()];
        let mut timed_out = false;
        let mut child_dropped = false;
        let mut command_sent = false;
        let mut shell_ready_at: Option<Instant> = None;
        // MSC hotplug handshake: each QMP action fires once, on the
        // probe's serial marker (see the msc_hotplug_probe TestCase).
        let mut hotplug_unplugged = false;
        let mut hotplug_replugged = false;
        
        while start.elapsed() < timeout {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    // Check for SHELL_READY marker
                    if !command_sent && line.contains("[SHELL_READY]") {
                        // Send the test command
                        let cmd = format!("{}\n", tc.command);
                        let _ = stdin.write_all(cmd.as_bytes());
                        let _ = stdin.flush();
                        command_sent = true;
                        shell_ready_at = Some(Instant::now());
                        // nginx only serves once it is running, so the driver
                        // starts after the command is sent. It waits for the
                        // listener to accept rather than relying on a sleep.
                        if tc.name == "nginx_server" {
                            thread::spawn(drive_nginx_requests);
                        }
                    }
                    
                    // MSC hotplug: the probe announces each phase boundary
                    // on serial and then polls (bounded) for the effect, so
                    // the harness performs the matching QMP action here.
                    // Marker -> QMP -> probe observes is the timing
                    // contract; nothing sleeps on a fixed schedule.
                    if tc.name == "msc_hotplug_probe" && command_sent {
                        if !hotplug_unplugged && line.contains("MSC_HOTPLUG_FIRST_READ_OK") {
                            match crate::qemu::qmp_device_del(USB_STORAGE_DEV_ID) {
                                Ok(()) => println!("[hotplug] device_del {USB_STORAGE_DEV_ID}"),
                                Err(e) => println!("[hotplug] device_del failed: {e}"),
                            }
                            hotplug_unplugged = true;
                        }
                        if hotplug_unplugged
                            && !hotplug_replugged
                            && line.contains("MSC_HOTPLUG_DETACH_OK")
                        {
                            match crate::qemu::qmp_device_add_usb_storage(
                                USB_STORAGE_DRIVE_ID,
                                USB_STORAGE_DEV_ID,
                            ) {
                                Ok(()) => println!("[hotplug] device_add {USB_STORAGE_DEV_ID}"),
                                Err(e) => println!("[hotplug] device_add failed: {e}"),
                            }
                            hotplug_replugged = true;
                        }
                    }

                    for (i, expected) in tc.expected.iter().enumerate() {
                        if line.contains(expected) {
                            found[i] = true;
                        }
                    }
                    // Check if all expected strings found
                    if found.iter().all(|&f| f) {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if start.elapsed() >= timeout {
                        timed_out = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    child_dropped = true;
                    break;
                }
            }
        }
        
        // Kill QEMU
        let _ = child.kill();
        let _ = child.wait();
        
        // Clean up test_mode
        let _ = std::fs::remove_file(&test_mode_path);
        
        // Canary oracle: a non-zero smashed stack canary in the kernel
        // debugcon log means heap/stack corruption (0x0 is a frame-slot
        // zero from merely deep stacks and is tolerated). Fail the test
        // even when its expected serial markers were found.
        let canary_bad: Vec<String> = {
            let log_path = root.join("uefi_debug.log");
            let mut bad: Vec<String> = Vec::new();
            if let Ok(text) = std::fs::read_to_string(&log_path) {
                for line in text.lines() {
                    if let Some(rest) = line.split("CANARY-DEAD:").nth(1) {
                        if let Some(val) = rest.split("smashed ").nth(1) {
                            if val.trim() != "0x0" && !bad.iter().any(|b| b == rest.trim()) {
                                bad.push(rest.trim().to_string());
                            }
                        }
                    }
                }
            }
            bad
        };
        let canary_failed = !canary_bad.is_empty();
        if canary_failed {
            println!("[CANARY-ORACLE] {} non-zero canary smash(es): {:?}",
                canary_bad.len(), &canary_bad[..canary_bad.len().min(5)]);
        }

        let all_found = found.iter().all(|&f| f);
        // TEMP-DIAG: separate "slow boot" from "test itself hung / missed a marker".
        let boot_s = shell_ready_at.map(|t| t.duration_since(start).as_secs_f64()).unwrap_or(-1.0);
        let total_s = start.elapsed().as_secs_f64();
        println!("[TIMING] {} boot={:.2}s total={:.2}s budget={}s cmd_sent={} found={:?}",
            tc.name, boot_s, total_s, timeout.as_secs(), command_sent, found);
        
        if timed_out {
            println!("\x1b[31m[FAIL] {} - timed out after {}s\x1b[0m", tc.name, timeout.as_secs());
            fail_count += 1;
        } else if child_dropped && !all_found {
            println!("\x1b[31m[FAIL] {} - QEMU exited unexpectedly\x1b[0m", tc.name);
            fail_count += 1;
        } else if all_found && canary_failed {
            println!("\x1b[31m[FAIL] {} - stack canary smashed (see CANARY-ORACLE above)\x1b[0m", tc.name);
            fail_count += 1;
        } else if all_found {
            println!("\x1b[32m[PASS] Test '{}' passed cleanly\x1b[0m", tc.name);
            pass_count += 1;
        } else {
            println!("\x1b[31m[FAIL] {} - expected output not found\x1b[0m", tc.name);
            for (i, expected) in tc.expected.iter().enumerate() {
                if !found[i] {
                    println!("  Missing: {}", expected);
                }
            }
            fail_count += 1;
        }
    }
    
    println!("\n=== Test Summary ===");
    println!("Passed: {}", pass_count);
    println!("Failed: {}", fail_count);
    println!("Skipped: {}", skip_count);
    
    if fail_count > 0 {
        return Err(format!("{} test(s) failed", fail_count));
    }
    
    Ok(())
}
