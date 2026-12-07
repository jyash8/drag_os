/* Demand-paging stress: verify contents of faulted-in pages for
 * file-backed mappings (ext4 libxul, tmpfs, memfd), under sequential,
 * random, concurrent-thread, fork, and split-VMA access patterns.
 * Any wrong-page install shows up as a checksum mismatch. Output to
 * /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <stdint.h>

static int failures;
static void check(const char *name, int ok) {
    printf("DEM_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static uint64_t fnv(const unsigned char *p, size_t n) {
    uint64_t h = 1469598103934665603ULL;
    for (size_t i = 0; i < n; i++) {
        h ^= p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

/* Verify page `idx` of mapping at `base` (file offset base_off) matches
 * pread() bytes from fd at base_off + idx*4096. */
static int verify_page(char *base, int fd, uint64_t base_off, uint64_t idx) {
    unsigned char expect[4096];
    ssize_t n = pread(fd, expect, 4096, (off_t)(base_off + idx * 4096));
    if (n < 0)
        return -1;
    if (n < 4096)
        memset(expect + n, 0, 4096 - n);
    unsigned char *actual = (unsigned char *)base + idx * 4096;
    if (fnv(actual, 4096) != fnv(expect, 4096)) {
        uint32_t ai, ei, ai2;
        memcpy(&ai, actual, 4);
        memcpy(&ei, expect, 4);
        /* Re-read mapped page + neighbours to see if corruption is
         * transient (TLB) or persistent (frame contents). */
        memcpy(&ai2, actual, 4);
        uint32_t nb_next = 0, nb_prev = 0;
        memcpy(&nb_prev, actual - 4096, 4);
        memcpy(&nb_next, actual + 4096, 4);
        printf("DEM_BAD idx=%llu va=%p actual_idx=%u expect_idx=%u actual_b=%02x expect_b=%02x reread=%u prev=%u next=%u\n",
               (unsigned long long)idx, (void *)actual, ai, ei, actual[16], expect[16], ai2,
               nb_prev, nb_next);
        {
            char *m2 = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd,
                            (off_t)(base_off + idx * 4096));
            uint32_t rv = 0xdeadbeef;
            if (m2 != MAP_FAILED) {
                memcpy(&rv, m2, 4);
                munmap(m2, 4096);
            }
            unsigned char rb[4096];
            ssize_t rn = pread(fd, rb, 4096, (off_t)(base_off + idx * 4096));
            uint32_t pv = 0xdeadbeef;
            if (rn >= 4)
                memcpy(&pv, rb, 4);
            printf("DEM_BAD_REMAP idx=%llu remap_u32=%u pread_u32=%u\n",
                   (unsigned long long)idx, rv, pv);
        }
        fflush(stdout);
        return -2;
    }
    return 0;
}

static uint32_t rng_state;
static uint32_t rnd(void) {
    rng_state = rng_state * 1664525u + 1013904223u;
    return rng_state >> 16;
}

#define MB (1024 * 1024)
#define NPAGES_16MB (16 * MB / 4096)

static int verify_random(char *base, int fd, uint64_t base_off, int npages,
                         uint32_t seed) {
    rng_state = seed;
    for (int i = 0; i < npages; i++) {
        uint64_t idx = rnd() % npages;
        if (verify_page(base, fd, base_off, idx) != 0) {
            printf("DEM_MISMATCH idx=%llu off=%llu\n",
                   (unsigned long long)idx,
                   (unsigned long long)(base_off + idx * 4096));
            fflush(stdout);
            return -1;
        }
    }
    return 0;
}

struct conc_arg {
    char *base;
    int fd;
    uint64_t base_off;
    int npages;
    uint32_t seed;
    int rc;
};

static void *conc_thread(void *p) {
    struct conc_arg *a = p;
    a->rc = verify_random(a->base, a->fd, a->base_off, a->npages, a->seed);
    return NULL;
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("DEM_START\n");
    fflush(stdout);

    const char *bigpath = "/usr/lib/firefox/libxul.so";
    int bfd = open(bigpath, O_RDONLY);
    int ok = bfd >= 0;
    check("OPEN_BIG", ok);

    char *map = MAP_FAILED;
    if (ok) {
        map = mmap(NULL, 16 * MB, PROT_READ, MAP_PRIVATE, bfd, 0);
        ok = map != MAP_FAILED;
    }
    /* Sequential fault-in of first 16MB. */
    if (ok) {
        int bad = 0;
        for (int i = 0; i < NPAGES_16MB; i++) {
            if (verify_page(map, bfd, 0, i) != 0) {
                printf("DEM_SEQ_MISMATCH idx=%d\n", i);
                bad = 1;
                break;
            }
        }
        check("EXT4_SEQ", !bad);
    } else {
        check("EXT4_SEQ", 0);
    }

    /* Random access over a second window (offset 100MB). */
    if (map != MAP_FAILED)
        munmap(map, 16 * MB);
    map = mmap(NULL, 16 * MB, PROT_READ, MAP_PRIVATE, bfd, 100 * MB);
    ok = map != MAP_FAILED && verify_random(map, bfd, 100 * MB, NPAGES_16MB, 12345) == 0;
    check("EXT4_RAND", ok);

    /* Concurrent threads faulting the same pages (shared mapping). */
    if (map != MAP_FAILED)
        munmap(map, 16 * MB);
    map = mmap(NULL, 16 * MB, PROT_READ, MAP_SHARED, bfd, 100 * MB);
    ok = map != MAP_FAILED;
    if (ok) {
        pthread_t th[8];
        struct conc_arg args[8];
        for (int i = 0; i < 8; i++) {
            args[i].base = map;
            args[i].fd = bfd;
            args[i].base_off = 100 * MB;
            args[i].npages = NPAGES_16MB;
            args[i].seed = 777 + i * 131;
            args[i].rc = -99;
            pthread_create(&th[i], NULL, conc_thread, &args[i]);
        }
        ok = 1;
        for (int i = 0; i < 8; i++) {
            pthread_join(th[i], NULL);
            if (args[i].rc != 0)
                ok = 0;
        }
    }
    check("EXT4_CONC", ok);

    /* Fork: children fault + verify random pages. */
    ok = map != MAP_FAILED;
    if (ok) {
        ok = 1;
        for (int c = 0; c < 4; c++) {
            pid_t pid = fork();
            if (pid == 0) {
                int rc = verify_random(map, bfd, 100 * MB, NPAGES_16MB,
                                       4242 + c * 999);
                _exit(rc == 0 ? 0 : 5);
            }
            int st = 0;
            if (pid < 0 || waitpid(pid, &st, 0) != pid || !WIFEXITED(st) ||
                WEXITSTATUS(st) != 0)
                ok = 0;
        }
    }
    check("FORK_FAULT", ok);
    if (map != MAP_FAILED)
        munmap(map, 16 * MB);

    /* Split VMA: protect middle, unmap head, verify the tail.
     * map = B (4MB @ file 100MB; libxul.so is ~189MB and pages at/past
     * EOF must SIGBUS, not zero-fill). After mprotect(B+1MB,1MB,NONE) and
     * munmap(B,1MB): tail is [B+2MB, B+4MB) at file offset 102MB.
     * verify_page(map, fd, 200MB, idx) reads VA map+idx*4096 and
     * expects pread at 200MB+idx*4096 — correct for the tail pieces
     * idx=512 (B+2MB), 768+17, 1023 (B+4MB-4K). */
    map = mmap(NULL, 4 * MB, PROT_READ, MAP_PRIVATE, bfd, 100 * MB);
    ok = map != MAP_FAILED;
    if (ok) {
        ok = mprotect(map + MB, MB, PROT_NONE) == 0 &&
             munmap(map, MB) == 0 &&
             verify_page(map, bfd, 100 * MB, 2 * 256) == 0 &&
             verify_page(map, bfd, 100 * MB, 3 * 256 + 17) == 0 &&
             verify_page(map, bfd, 100 * MB, 4 * 256 - 1) == 0;
    }
    check("SPLIT_VMA", ok);
    if (map != MAP_FAILED)
        munmap(map + MB, 3 * MB);

    /* tmpfs file: pattern-filled, random verify. */
    {
        int tfd = open("/tmp/dem_big.dat", O_CREAT | O_RDWR | O_TRUNC, 0644);
        ok = tfd >= 0;
        if (ok) {
            for (int i = 0; i < NPAGES_16MB && ok; i++) {
                unsigned char page[4096];
                memset(page, (i * 7) & 0xff, sizeof(page));
                memcpy(page, &i, sizeof(i));
                ok = pwrite(tfd, page, 4096, (off_t)i * 4096) == 4096;
            }
        }
        char *tm = MAP_FAILED;
        if (ok) {
            tm = mmap(NULL, 16 * MB, PROT_READ, MAP_PRIVATE, tfd, 0);
            if (tm != MAP_FAILED) {
                int first = verify_page(tm, tfd, 0, 255);
            }
            ok = tm != MAP_FAILED &&
                 verify_random(tm, tfd, 0, NPAGES_16MB, 999) == 0;
        }
        if (tm != MAP_FAILED) {
            int again = verify_page(tm, tfd, 0, 255);
        }
        check("TMPFS_RAND", ok);
        if (tm != MAP_FAILED)
            munmap(tm, 16 * MB);
        if (tfd >= 0) {
            close(tfd);
            unlink("/tmp/dem_big.dat");
        }
    }

    /* memfd: pattern-filled, random verify. */
    {
        int mfd = memfd_create("dem-big", 0);
        ok = mfd >= 0 && ftruncate(mfd, 16 * MB) == 0;
        if (ok) {
            for (int i = 0; i < NPAGES_16MB && ok; i++) {
                unsigned char page[4096];
                memset(page, (i * 13) & 0xff, sizeof(page));
                memcpy(page, &i, sizeof(i));
                ok = pwrite(mfd, page, 4096, (off_t)i * 4096) == 4096;
            }
        }
        char *mm = MAP_FAILED;
        if (ok) {
            mm = mmap(NULL, 16 * MB, PROT_READ, MAP_SHARED, mfd, 0);
            ok = mm != MAP_FAILED &&
                 verify_random(mm, mfd, 0, NPAGES_16MB, 31337) == 0;
        }
        check("MEMFD_RAND", ok);
        if (mm != MAP_FAILED)
            munmap(mm, 16 * MB);
        if (mfd >= 0)
            close(mfd);
    }

    if (bfd >= 0)
        close(bfd);
    printf("DEM_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
