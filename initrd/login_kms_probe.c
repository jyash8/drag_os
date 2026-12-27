// login_kms_probe.c — end-to-end probe for the DRM/KMS backend of
// userspace/login/login.c. Registered as the "login_kms_probe" TestCase in
// crates/tools/src/test_runner.rs.
//
// Part 1 — raw KMS sequence against /dev/dri/card0, the same legacy
//          modeset trail login.c uses (GETRESOURCES -> GETCONNECTOR ->
//          CREATE_DUMB x2 -> MAP_DUMB/mmap -> ADDFB x2 -> SETCRTC ->
//          PAGE_FLIP x2), with assertions:
//            * resources + a display mode are reported,
//            * both dumb buffers mmap successfully and the mapping is live
//              (pattern written, read back at corners/center, the two
//              buffers provably distinct),
//            * ADDFB registers both framebuffers, SETCRTC modesets, and two
//              PAGE_FLIPs commit.
//          Cleanup (RMFB + DESTROY_DUMB) leaves the CRTC ready for Part 2.
//          Like login.c, SET_MASTER is never called.
//
// Part 2 — pty-driven login: /usr/bin/login is exec'd on a fresh pty slave
//          (setsid + TIOCSCTTY), so isatty(stdin) is true and login picks
//          the KMS backend. The probe waits for login's "LOGIN_KMS active"
//          marker (forwarded to stdout, i.e. COM1 in test mode), then types
//          root/dragos, and after the session execs /bin/sh verifies the
//          shell answers on the same pty. The shell marker is typed with
//          ''-quoting so the echoed input line never matches the expected
//          literal (same trick as the login_probe TestCase).
//
// Verdict: every hard failure increments `failures`; the last line is
// "LKMS_DONE failures=N" and the exit status is N>0.
//
// Build (scripts/build-fs.sh probe loop):
//   gcc -O2 -D_GNU_SOURCE -pthread -static -I<repo>/initrd
//       -o login_kms_probe login_kms_probe.c
// DRM ioctl numbers come from the generated header (AGENTS.md section 0:
// never hand-copy them); the wire structs mirror the kernel uapi exactly,
// identical to the definitions initrd/kms_player.c and login.c prove
// against this kernel.
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "drm_ioctls.h"

// ── wire-format structs (identical to login.c / kms_player.c; field order
// is part of the ABI — AGENTS.md section 0) ──
struct kms_mode_modeinfo {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh, flags, type;
    char name[32];
};
struct kms_mode_card_res {
    uint64_t fb_id_ptr, crtc_id_ptr, connector_id_ptr, encoder_id_ptr;
    uint32_t count_fbs, count_crtcs, count_connectors, count_encoders;
    uint32_t min_width, max_width, min_height, max_height;
};
struct kms_mode_get_connector {
    uint64_t encoders_ptr, modes_ptr, props_ptr, prop_values_ptr;
    uint32_t count_modes, count_props, count_encoders, encoder_id;
    uint32_t connector_id, connector_type, connector_type_id, connection;
    uint32_t mm_width, mm_height, subpixel, pad;
};
struct kms_mode_fb_cmd {
    uint32_t fb_id, width, height, pitch, bpp, depth, handle, pad;
};
struct kms_mode_crtc {
    uint64_t set_connectors_ptr;
    uint32_t count_connectors, crtc_id, fb_id, x, y, gamma_size, mode_valid;
    struct kms_mode_modeinfo mode;
};
struct kms_mode_create_dumb {
    uint32_t height, width, bpp, flags, handle, pitch;
    uint64_t size;
};
struct kms_mode_map_dumb {
    uint32_t handle, pad;
    uint64_t offset;
};
struct kms_mode_destroy_dumb {
    uint32_t handle;
};
struct kms_mode_page_flip {
    uint32_t crtc_id, fb_id, flags, reserved;
    uint64_t user_data;
};
struct kms_mode_rmfb {
    uint32_t fb_id;
    uint32_t pad;
};

static int failures;

static void fail(const char *stage, const char *detail) {
    failures++;
    printf("LKMS FAIL %s: %s (errno=%d %s)\n", stage, detail, errno,
           strerror(errno));
}

static void msleep(int ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    (void)nanosleep(&ts, NULL);
}

// ═══════════════════════ Part 1: raw KMS sequence ═══════════════════════

// PAGE_FLIP can legitimately report EBUSY while a previous flip is pending;
// retry a few times before giving up (login's render loop just retries on
// the next frame, the probe has no loop to hide in).
static int flip_retry(int drm, uint32_t crtc_id, uint32_t fb_id) {
    for (int i = 0; i < 5; i++) {
        struct kms_mode_page_flip flip;
        memset(&flip, 0, sizeof flip);
        flip.crtc_id = crtc_id;
        flip.fb_id = fb_id;
        if (ioctl(drm, DRM_IOCTL_MODE_PAGE_FLIP, &flip) == 0)
            return 0;
        msleep(20);
    }
    return -1;
}

static void part1_kms(void) {
    int drm = open("/dev/dri/card0", O_RDWR);
    if (drm < 0) {
        fail("P1_OPEN", "open /dev/dri/card0");
        return;
    }
    printf("LKMS_P1_OPEN_OK\n");

    // Resource counts, then ids (two-pass, as in kms_player/login.c).
    struct kms_mode_card_res res;
    memset(&res, 0, sizeof res);
    if (ioctl(drm, DRM_IOCTL_MODE_GETRESOURCES, &res) < 0) {
        fail("P1_RES_COUNT", "GETRESOURCES");
        close(drm);
        return;
    }
    uint32_t crtc_ids[8] = {0}, connector_ids[8] = {0};
    res.crtc_id_ptr = (uint64_t)(uintptr_t)crtc_ids;
    res.connector_id_ptr = (uint64_t)(uintptr_t)connector_ids;
    if (ioctl(drm, DRM_IOCTL_MODE_GETRESOURCES, &res) < 0) {
        fail("P1_RES_IDS", "GETRESOURCES");
        close(drm);
        return;
    }
    if (res.count_crtcs == 0 || res.count_connectors == 0 ||
        crtc_ids[0] == 0 || connector_ids[0] == 0) {
        printf("LKMS FAIL P1_RES: crtcs=%u connectors=%u\n", res.count_crtcs,
               res.count_connectors);
        failures++;
        close(drm);
        return;
    }
    printf("LKMS_P1_RES_OK crtcs=%u connectors=%u crtc0=%u conn0=%u\n",
           res.count_crtcs, res.count_connectors, crtc_ids[0],
           connector_ids[0]);

    // Display mode: first connector with at least one mode (login.c uses
    // connector[0]; iterate for robustness against multi-connector cards).
    uint32_t crtc_id = crtc_ids[0];
    struct kms_mode_modeinfo mode;
    memset(&mode, 0, sizeof mode);
    int mode_found = 0;
    for (unsigned i = 0; i < res.count_connectors && i < 8; i++) {
        struct kms_mode_modeinfo modes[8];
        memset(modes, 0, sizeof modes);
        struct kms_mode_get_connector conn;
        memset(&conn, 0, sizeof conn);
        conn.connector_id = connector_ids[i];
        conn.modes_ptr = (uint64_t)(uintptr_t)modes;
        conn.count_modes = 8;
        if (ioctl(drm, DRM_IOCTL_MODE_GETCONNECTOR, &conn) < 0)
            continue;
        if (conn.count_modes >= 1 && modes[0].hdisplay != 0 &&
            modes[0].vdisplay != 0) {
            mode = modes[0];
            mode_found = 1;
            break;
        }
    }
    if (!mode_found) {
        fail("P1_MODE", "no connector reported a display mode");
        close(drm);
        return;
    }
    uint32_t w = mode.hdisplay, h = mode.vdisplay;
    printf("LKMS_P1_MODE_OK %ux%u connector=%u\n", w, h, connector_ids[0]);

    // Two dumb buffers -> two mappings -> two framebuffers.
    uint32_t handles[2] = {0}, fbs[2] = {0};
    void *map[2] = {NULL, NULL};
    size_t maplen[2] = {0, 0};
    uint32_t pitch = 0;
    int rc = 0;
    for (int i = 0; i < 2; i++) {
        struct kms_mode_create_dumb creq;
        memset(&creq, 0, sizeof creq);
        creq.width = w;
        creq.height = h;
        creq.bpp = 32;
        if (ioctl(drm, DRM_IOCTL_MODE_CREATE_DUMB, &creq) < 0) {
            fail("P1_CREATE_DUMB", "CREATE_DUMB");
            rc = -1;
            break;
        }
        handles[i] = creq.handle;
        pitch = creq.pitch;
        struct kms_mode_map_dumb mreq;
        memset(&mreq, 0, sizeof mreq);
        mreq.handle = creq.handle;
        if (ioctl(drm, DRM_IOCTL_MODE_MAP_DUMB, &mreq) < 0) {
            fail("P1_MAP_DUMB", "MAP_DUMB");
            rc = -1;
            break;
        }
        maplen[i] = (size_t)creq.size;
        map[i] = mmap(NULL, creq.size, PROT_READ | PROT_WRITE, MAP_SHARED,
                      drm, (off_t)mreq.offset);
        if (map[i] == MAP_FAILED) {
            fail("P1_MMAP", "mmap dumb buffer");
            map[i] = NULL;
            rc = -1;
            break;
        }
    }
    if (rc != 0)
        goto cleanup_p1;
    printf("LKMS_P1_DUMB_OK pitch=%u size=%llu handles=%u,%u\n", pitch,
           (unsigned long long)maplen[0], handles[0], handles[1]);

    // Mapping assertion: fill each buffer with a distinct solid color, then
    // read the pixels back through the same mapping. Full-buffer fill (not
    // just the sample pixels) proves every page of the mapping is writable;
    // the distinct colors prove the two mappings are distinct frames.
    const uint32_t color[2] = {0x00FF0000u, 0x0000FF00u}; // red, green (XRGB)
    for (int i = 0; i < 2; i++) {
        uint32_t *p = (uint32_t *)map[i];
        size_t dwords = maplen[i] / 4;
        for (size_t j = 0; j < dwords; j++)
            p[j] = color[i];
    }
    int map_ok = 1;
    for (int i = 0; i < 2; i++) {
        volatile uint32_t *p = (volatile uint32_t *)map[i];
        uint32_t sx[5], sy[5];
        sx[0] = 0;
        sy[0] = 0;
        sx[1] = w - 1;
        sy[1] = 0;
        sx[2] = 0;
        sy[2] = h - 1;
        sx[3] = w - 1;
        sy[3] = h - 1;
        sx[4] = w / 2;
        sy[4] = h / 2;
        for (int j = 0; j < 5; j++) {
            uint32_t got = p[(size_t)sy[j] * (pitch / 4) + sx[j]];
            if (got != color[i]) {
                printf("LKMS FAIL P1_FBMAP: fb%d pixel(%u,%u)=%08x want %08x\n",
                       i, sx[j], sy[j], got, color[i]);
                map_ok = 0;
            }
        }
    }
    // Distinctness: the two buffers must not alias the same frame memory.
    if (map_ok) {
        volatile uint32_t *a = (volatile uint32_t *)map[0];
        volatile uint32_t *b = (volatile uint32_t *)map[1];
        if (a[0] == b[0]) {
            printf("LKMS FAIL P1_FBMAP: fb0 and fb1 alias the same memory\n");
            map_ok = 0;
        }
    }
    if (!map_ok) {
        failures++;
        goto cleanup_p1;
    }
    printf("LKMS_FB_MAP_OK w=%u h=%u pitch=%u\n", w, h, pitch);

    // Register both framebuffers.
    for (int i = 0; i < 2; i++) {
        struct kms_mode_fb_cmd fb;
        memset(&fb, 0, sizeof fb);
        fb.width = w;
        fb.height = h;
        fb.pitch = pitch;
        fb.bpp = 32;
        fb.depth = 24;
        fb.handle = handles[i];
        if (ioctl(drm, DRM_IOCTL_MODE_ADDFB, &fb) < 0) {
            fail("P1_ADDFB", "ADDFB");
            goto cleanup_p1;
        }
        fbs[i] = fb.fb_id;
        if (fbs[i] == 0) {
            printf("LKMS FAIL P1_ADDFB: fb id 0\n");
            failures++;
            goto cleanup_p1;
        }
    }
    printf("LKMS_P1_ADDFB_OK fb0=%u fb1=%u\n", fbs[0], fbs[1]);

    // Modeset with fb0, then flip to fb1 and back.
    struct kms_mode_crtc set;
    memset(&set, 0, sizeof set);
    set.crtc_id = crtc_id;
    set.fb_id = fbs[0];
    set.mode_valid = 1;
    set.mode = mode;
    if (ioctl(drm, DRM_IOCTL_MODE_SETCRTC, &set) < 0) {
        fail("P1_SETCRTC", "SETCRTC");
        goto cleanup_p1;
    }
    printf("LKMS_P1_SETCRTC_OK\n");

    if (flip_retry(drm, crtc_id, fbs[1]) != 0) {
        fail("P1_FLIP", "PAGE_FLIP to fb1");
        goto cleanup_p1;
    }
    msleep(30); // let the first flip land before the second
    if (flip_retry(drm, crtc_id, fbs[0]) != 0) {
        fail("P1_FLIP", "PAGE_FLIP back to fb0");
        goto cleanup_p1;
    }
    printf("LKMS_FLIP_OK\n");

cleanup_p1:
    // Leave the CRTC clean for Part 2 (login modesets its own buffers).
    for (int i = 0; i < 2; i++) {
        if (map[i] != NULL) {
            munmap(map[i], maplen[i]);
            map[i] = NULL;
        }
        if (fbs[i] != 0) {
            struct kms_mode_rmfb rm = {.fb_id = fbs[i]};
            if (ioctl(drm, DRM_IOCTL_MODE_RMFB, &rm) < 0) {
                printf("LKMS FAIL P1_CLEAN: RMFB %u errno=%d %s\n", fbs[i],
                       errno, strerror(errno));
                failures++;
            }
            fbs[i] = 0;
        }
        if (handles[i] != 0) {
            struct kms_mode_destroy_dumb dd = {.handle = handles[i]};
            if (ioctl(drm, DRM_IOCTL_MODE_DESTROY_DUMB, &dd) < 0) {
                printf("LKMS FAIL P1_CLEAN: DESTROY_DUMB %u errno=%d %s\n",
                       handles[i], errno, strerror(errno));
                failures++;
            }
            handles[i] = 0;
        }
    }
    close(drm);
    printf("LKMS_P1_CLEAN_OK\n");
}

// ═══════════════════════ Part 2: pty-driven login ═══════════════════════

// Everything read from the pty master is accumulated here (bounded) and
// forwarded to stdout, so the harness sees login's markers on COM1 and a
// timeout can dump what login actually said.
static char ptylog[32768];
static size_t ptylog_len;

static void ptylog_reset(void) {
    ptylog_len = 0;
    ptylog[0] = '\0';
}

// Read from the master until `needle` shows up, `timeout_ms` expires, or the
// master hangs up. Returns 1 (found), 0 (timeout), -1 (EOF/hangup/poll
// error). Data is forwarded to stdout as it arrives.
static int pty_read_needle(int mfd, const char *needle, int timeout_ms) {
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    unsigned char buf[1024];
    for (;;) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        long elapsed_ms = (now.tv_sec - start.tv_sec) * 1000L +
                          (now.tv_nsec - start.tv_nsec) / 1000000L;
        if (elapsed_ms >= timeout_ms)
            return 0;
        struct pollfd pfd = {.fd = mfd, .events = POLLIN};
        int pr = poll(&pfd, 1, 100);
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (pr == 0)
            continue;
        ssize_t n = read(mfd, buf, sizeof buf);
        if (n > 0) {
            (void)fwrite(buf, 1, (size_t)n, stdout);
            if (ptylog_len + (size_t)n < sizeof ptylog - 1) {
                memcpy(ptylog + ptylog_len, buf, (size_t)n);
                ptylog_len += (size_t)n;
                ptylog[ptylog_len] = '\0';
            }
            if (strstr(ptylog, needle) != NULL)
                return 1;
        } else if (n == 0 || (n < 0 && errno != EAGAIN && errno != EINTR)) {
            return -1; // master EOF/hangup: login died
        }
    }
}

static void part2_pty_login(void) {
    if (access("/usr/bin/login", X_OK) != 0) {
        fail("P2_LOGIN", "/usr/bin/login missing or not executable");
        return;
    }

    // Fresh pty; login's stdin will be the slave, so isatty() is true and
    // login picks the KMS backend (LOGIN_CONSOLE stays unset).
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    if (m < 0) {
        fail("P2_OPENPT", "posix_openpt");
        return;
    }
    if (grantpt(m) != 0) {
        // Not fatal on its own: the slave may still be openable (ptyrun
        // never calls grantpt). Report it, keep going.
        printf("LKMS WARN P2_GRANTPT: errno=%d %s\n", errno, strerror(errno));
    }
    if (unlockpt(m) != 0) {
        fail("P2_UNLOCKPT", "unlockpt");
        close(m);
        return;
    }
    char slave_path[128];
    if (ptsname_r(m, slave_path, sizeof slave_path) != 0) {
        fail("P2_PTSNAME", "ptsname_r");
        close(m);
        return;
    }
    int s = open(slave_path, O_RDWR | O_NOCTTY);
    if (s < 0) {
        fail("P2_OPEN_SLAVE", slave_path);
        close(m);
        return;
    }
    printf("LKMS_P2_PTY_OK %s\n", slave_path);

    pid_t pid = fork();
    if (pid < 0) {
        fail("P2_FORK", "fork");
        close(m);
        close(s);
        return;
    }
    if (pid == 0) {
        // Child: own session, own controlling terminal, login on 0/1/2.
        (void)setsid();
        (void)ioctl(s, TIOCSCTTY, 0);
        (void)dup2(s, STDIN_FILENO);
        (void)dup2(s, STDOUT_FILENO);
        (void)dup2(s, STDERR_FILENO);
        if (s > 2)
            close(s);
        close(m); // master must not survive into login
        unsetenv("LOGIN_CONSOLE");
        execl("/usr/bin/login", "login", "/bin/sh", (char *)NULL);
        _exit(127); // exec failed: visible as an early master EOF
    }
    close(s);

    ptylog_reset();

    // Phase A: the KMS backend must come up. "LOGIN_KMS active" is printed
    // by login after the first successful modeset+flip (login.c).
    int r = pty_read_needle(m, "LOGIN_KMS active", 15000);
    if (r == 1) {
        printf("LKMS_KMS=OK\n");
    } else {
        if (strstr(ptylog, "KMS init failed") != NULL)
            fail("P2_KMS_MARKER", "login reported KMS init failure");
        else if (r == -1)
            fail("P2_KMS_MARKER", "login exited before printing the marker");
        else
            fail("P2_KMS_MARKER", "timeout waiting for 'LOGIN_KMS active'");
        printf("---- pty log (%zu bytes) ----\n", ptylog_len);
        fwrite(ptylog, 1, ptylog_len, stdout);
        printf("\n---- end pty log ----\n");
        goto reap;
    }

    // Phase B: credentials. Raw-mode stdin takes the bytes verbatim; '\n'
    // submits each field (kms_key accepts \r and \n).
    ptylog_reset();
    ssize_t wr = write(m, "root\n", 5);
    if (wr != 5) {
        fail("P2_WRITE_USER", "write root");
        goto reap;
    }
    msleep(300);
    wr = write(m, "dragos\n", 7);
    if (wr != 7) {
        fail("P2_WRITE_PW", "write password");
        goto reap;
    }

    // Phase C: after auth, login execs /bin/sh (the session program) on the
    // same pty with a sane tty. Verify the shell answers. The ''-quoting
    // keeps the echoed input line from containing the literal marker.
    msleep(500);
    wr = write(m, "echo LKMS_SHEL''L_OK\n", 21);
    if (wr != 21) {
        fail("P2_WRITE_CMD", "write shell command");
        goto reap;
    }
    r = pty_read_needle(m, "LKMS_SHELL_OK", 8000);
    if (r == 1) {
        printf("LKMS_PTY=OK\n");
    } else {
        if (strstr(ptylog, "Login incorrect") != NULL)
            fail("P2_SHELL", "login rejected the credentials");
        else if (r == -1)
            fail("P2_SHELL", "login/shell exited before the marker");
        else
            fail("P2_SHELL", "timeout waiting for the session shell");
        printf("---- pty log (%zu bytes) ----\n", ptylog_len);
        fwrite(ptylog, 1, ptylog_len, stdout);
        printf("\n---- end pty log ----\n");
    }

reap:
    // Let the shell quit, then make sure no zombie is left behind.
    (void)write(m, "exit\n", 5);
    for (int i = 0; i < 20; i++) {
        pid_t done = waitpid(pid, NULL, WNOHANG);
        if (done == pid || done < 0)
            break;
        msleep(100);
    }
    kill(pid, SIGKILL); // no-op if already reaped
    (void)waitpid(pid, NULL, 0);
    close(m);
}

int main(void) {
    setbuf(stdout, NULL); // markers must reach serial unbuffered
    printf("LKMS_PROBE_START\n");
    part1_kms();
    part2_pty_login();
    printf("LKMS_DONE failures=%d\n", failures);
    return failures > 0 ? 1 : 0;
}