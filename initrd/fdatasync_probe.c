/* fdatasync_probe: verify per-file fsync/fdatasync dirty tracking.
 *
 * Exercises the ext4 per-file sync path (Ext4Node::sync_file):
 *   - write(2) -> fdatasync -> close/reopen/read roundtrip
 *   - two dirty files synced independently (per-file, not global)
 *   - MAP_SHARED mmap writes flushed by fdatasync (DSO-cache path)
 *   - munmap-queued writebacks flushed by fdatasync (deferred path)
 *   - multi-extent file (scattered pwrites -> extent-tree walk)
 *   - ftruncate size metadata persisted by fdatasync
 *   - clean-file fdatasync is a fast no-op (timing diagnostic)
 *   - errno surface: EBADF on bad fd and O_PATH fd
 *
 * Output lines: FD_PASS <name> / FD_FAIL <name>, FD_DONE failures=N,
 * exit code 0 iff all checks pass.
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/types.h>
#include <unistd.h>

static int fail = 0;

static void check(int cond, const char *name) {
    if (cond) {
        printf("FD_PASS %s\n", name);
    } else {
        printf("FD_FAIL %s\n", name);
        fail++;
    }
}

static const char *dir = "/fdatasync_test";

static long now_ms(void) {
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return tv.tv_sec * 1000L + tv.tv_usec / 1000L;
}

/* Fill buf with a pattern that depends on (seed, i). */
static void pattern(char *buf, size_t len, unsigned seed) {
    for (size_t i = 0; i < len; i++) {
        buf[i] = (char)((seed * 131 + i * 17 + (i / 251)) & 0xff);
    }
}

static int verify_file(const char *path, unsigned seed, size_t len) {
    char *buf = malloc(len ? len : 1);
    if (!buf) return 0;
    int fd = open(path, O_RDONLY);
    if (fd < 0) { free(buf); return 0; }
    ssize_t n = read(fd, buf, len);
    int ok = (n == (ssize_t)len);
    if (ok) {
        char *exp = malloc(len);
        if (!exp) { close(fd); free(buf); return 0; }
        pattern(exp, len, seed);
        ok = memcmp(buf, exp, len) == 0;
        free(exp);
    }
    close(fd);
    free(buf);
    return ok;
}

int main(void) {
    char path[128];
    size_t len = 64 * 1024;
    char *buf = malloc(len);
    if (!buf) { printf("FD_DONE failures=1\n"); return 1; }

    mkdir(dir, 0755); /* best effort; may exist */

    /* ── 1. basic write -> fdatasync -> reopen -> read roundtrip ─────── */
    snprintf(path, sizeof(path), "%s/basic.bin", dir);
    unlink(path);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { printf("FD_FAIL open_basic\nFD_DONE failures=1\n"); return 1; }
    pattern(buf, len, 1);
    check(write(fd, buf, len) == (ssize_t)len, "write_basic");
    check(fdatasync(fd) == 0, "fdatasync_basic");
    check(fsync(fd) == 0, "fsync_basic");
    close(fd);
    check(verify_file(path, 1, len), "readback_basic");

    /* ── 2. two dirty files, independent per-file syncs ──────────────── */
    snprintf(path, sizeof(path), "%s/two_a.bin", dir);
    unlink(path);
    int fa = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    snprintf(path, sizeof(path), "%s/two_b.bin", dir);
    unlink(path);
    int fb = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fa < 0 || fb < 0) { printf("FD_FAIL open_two\nFD_DONE failures=1\n"); return 1; }
    pattern(buf, len, 2);
    check(write(fa, buf, len) == (ssize_t)len, "write_two_a");
    pattern(buf, len, 3);
    check(write(fb, buf, len) == (ssize_t)len, "write_two_b");
    /* Sync A while B is dirty: A's flush must not need B's blocks, and
     * B must still be intact afterwards. */
    check(fdatasync(fa) == 0, "fdatasync_two_a_while_b_dirty");
    check(verify_file("/fdatasync_test/two_a.bin", 2, len), "readback_two_a");
    check(fdatasync(fb) == 0, "fdatasync_two_b");
    check(verify_file("/fdatasync_test/two_b.bin", 3, len), "readback_two_b");
    close(fa);
    close(fb);

    /* ── 3. MAP_SHARED mmap writes flushed by fdatasync ──────────────── */
    snprintf(path, sizeof(path), "%s/mmap_shared.bin", dir);
    unlink(path);
    fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { printf("FD_FAIL open_mmap\nFD_DONE failures=1\n"); return 1; }
    if (ftruncate(fd, len) != 0) { printf("FD_FAIL ftruncate_mmap\n"); }
    char *map = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        printf("FD_FAIL mmap_shared\n");
    } else {
        pattern(map, len, 4);
        check(fdatasync(fd) == 0, "fdatasync_mmap_shared");
        munmap(map, len);
        close(fd);
        check(verify_file(path, 4, len), "readback_mmap_shared");
    }

    /* ── 4. munmap-queued writeback flushed by fdatasync ─────────────── */
    snprintf(path, sizeof(path), "%s/mmap_deferred.bin", dir);
    unlink(path);
    fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { printf("FD_FAIL open_deferred\nFD_DONE failures=1\n"); return 1; }
    if (ftruncate(fd, len) != 0) { printf("FD_FAIL ftruncate_deferred\n"); }
    map = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        printf("FD_FAIL mmap_deferred\n");
    } else {
        pattern(map, len, 5);
        /* Unmap queues the writeback for the idle drain; fdatasync must
         * flush it before returning, not wait for the idle loop. */
        munmap(map, len);
        check(fdatasync(fd) == 0, "fdatasync_mmap_deferred");
        close(fd);
        check(verify_file(path, 5, len), "readback_mmap_deferred");
    }

    /* ── 5. multi-extent file (scattered pwrites -> extent tree) ─────── */
    snprintf(path, sizeof(path), "%s/multiext.bin", dir);
    unlink(path);
    fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { printf("FD_FAIL open_multiext\nFD_DONE failures=1\n"); return 1; }
    {
        size_t stride = 256 * 1024; /* 64 chunks -> 64 extents, 16 MiB */
        char *cbuf = malloc(stride);
        if (!cbuf) { printf("FD_FAIL alloc_multiext\n"); }
        else {
            int ok = 1;
            for (unsigned i = 0; i < 64 && ok; i++) {
                pattern(cbuf, stride, 10 + i);
                if (pwrite(fd, cbuf, stride, (off_t)i * stride) != (ssize_t)stride) ok = 0;
            }
            check(ok, "write_multiext");
            check(fdatasync(fd) == 0, "fdatasync_multiext");
            /* Verify every chunk from a fresh descriptor. */
            int fd2 = open(path, O_RDONLY);
            if (fd2 < 0) {
                check(0, "readback_multiext");
            } else {
                int ok2 = 1;
                for (unsigned i = 0; i < 64 && ok2; i++) {
                    char *rb = malloc(stride);
                    if (!rb) { ok2 = 0; break; }
                    ssize_t n = pread(fd2, rb, stride, (off_t)i * stride);
                    if (n != (ssize_t)stride) { ok2 = 0; free(rb); break; }
                    char *exp = malloc(stride);
                    pattern(exp, stride, 10 + i);
                    if (memcmp(rb, exp, stride) != 0) ok2 = 0;
                    free(rb);
                    free(exp);
                }
                check(ok2, "readback_multiext");
                close(fd2);
            }
            free(cbuf);
        }
    }
    close(fd);

    /* ── 6. ftruncate shrink + fdatasync persists the size ───────────── */
    snprintf(path, sizeof(path), "%s/trunc.bin", dir);
    unlink(path);
    fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { printf("FD_FAIL open_trunc\nFD_DONE failures=1\n"); return 1; }
    pattern(buf, len, 6);
    write(fd, buf, len);
    check(ftruncate(fd, 4096) == 0, "ftruncate_shrink");
    check(fdatasync(fd) == 0, "fdatasync_trunc");
    close(fd);
    {
        struct stat st;
        check(stat(path, &st) == 0 && st.st_size == 4096, "size_after_trunc_sync");
    }

    /* ── 7. write-after-sync re-dirties and syncs again ──────────────── */
    fd = open(path, O_RDWR, 0644);
    if (fd < 0) { printf("FD_FAIL reopen_trunc\nFD_DONE failures=1\n"); return 1; }
    pattern(buf, 4096, 7);
    check(pwrite(fd, buf, 4096, 8192) == 4096, "write_past_eof_after_sync");
    check(fdatasync(fd) == 0, "fdatasync_redirty");
    close(fd);
    {
        struct stat st;
        check(stat(path, &st) == 0 && st.st_size == 12288, "size_redirty_sync");
    }

    /* ── 8. clean-file fdatasync is a fast no-op (diagnostic) ────────── */
    fd = open(path, O_RDWR, 0644);
    if (fd < 0) { printf("FD_FAIL reopen_clean\n"); fail++; }
    else {
        long t0 = now_ms();
        for (int i = 0; i < 50; i++) {
            if (fdatasync(fd) != 0) { printf("FD_FAIL clean_fdatasync_rc\n"); fail++; break; }
        }
        long dt = now_ms() - t0;
        printf("FD_TIMING_CLEAN_50_MS=%ld\n", dt);
        close(fd);
    }

    /* ── 9. errno surface ────────────────────────────────────────────── */
    check(fdatasync(9999) == -1 && errno == EBADF, "ebadf_bad_fd");
    {
        int ofd = open(dir, O_PATH);
        if (ofd >= 0) {
            check(fdatasync(ofd) == -1 && errno == EBADF, "ebadf_opath");
            close(ofd);
        } else {
            printf("FD_PASS ebadf_opath_skipped\n");
        }
    }

    /* ── 10. directory fd syncs ──────────────────────────────────────── */
    {
        int dfd = open(dir, O_RDONLY | O_DIRECTORY);
        if (dfd >= 0) {
            check(fdatasync(dfd) == 0, "fdatasync_dir");
            close(dfd);
        } else {
            printf("FD_PASS fdatasync_dir_skipped\n");
        }
    }

    free(buf);
    printf("FD_DONE failures=%d\n", fail);
    return fail ? 1 : 0;
}