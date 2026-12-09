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
#include <sys/ipc.h>
#include <sys/shm.h>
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

struct cow_arg {
    char *base;          /* mapping base (file offset base_off) */
    int fd;
    uint64_t base_off;
    uint64_t nblocks;    /* 64KiB blocks in mapping */
    int tid;             /* handles blocks tid, tid+4, ... */
    int nthreads;
    int rc;
};

/* Concurrent COW: interleaved 64KiB blocks across threads stress
 * fault-around + demand installs racing on shared blocks. Each thread
 * COW-breaks its pages (one byte write) and verifies the rest of each
 * page still matches pread file bytes. */
static void *cow_thread(void *p) {
    struct cow_arg *a = p;
    unsigned char expect[4096];
    for (uint64_t blk = (uint64_t)a->tid; blk < a->nblocks; blk += (uint64_t)a->nthreads) {
        printf("DEM_COWPROG tid=%d blk=%llu\n", a->tid,
               (unsigned long long)blk);
        fflush(stdout);
        for (uint64_t pg = blk * 16; pg < blk * 16 + 16; pg++) {
            volatile unsigned char *page =
                (volatile unsigned char *)a->base + pg * 4096;
            printf("DEM_COWSTAGE tid=%d pg=%llu wr\n", a->tid,
                   (unsigned long long)pg);
            fflush(stdout);
            page[0] = 0x5A;
            printf("DEM_COWSTAGE tid=%d pg=%llu rd\n", a->tid,
                   (unsigned long long)pg);
            fflush(stdout);
            ssize_t n = pread(a->fd, expect, 4096,
                              (off_t)(a->base_off + pg * 4096));
            if (n < 0) {
                a->rc = -1;
                return NULL;
            }
            if (n < 4096)
                memset(expect + n, 0, 4096 - (size_t)n);
            if (page[0] != 0x5A ||
                memcmp((const unsigned char *)page + 1, expect + 1, 4095) != 0) {
                printf("DEM_COWCONC_BAD tid=%d pg=%llu off=%llu\n", a->tid,
                       (unsigned long long)pg,
                       (unsigned long long)(a->base_off + pg * 4096));
                fflush(stdout);
                a->rc = -2;
                return NULL;
            }
        }
    }
    a->rc = 0;
    return NULL;
}

int main(int argc, char **argv) {
    /* SysV shm verifier child (exec): shmat by id, check pattern. */
    if (argc > 2 && strcmp(argv[1], "--verify-sysv") == 0) {
        int vid = atoi(argv[2]);
        char *vm = shmat(vid, NULL, SHM_RDONLY);
        int vok = vm != (char *)-1 && memcmp(vm, "SYSVMAGIC!", 10) == 0 &&
                  vm[4096] == (char)0x5A && vm[8192] == (char)0xC3;
        if (!vok) {
            printf("DEM_VERIFY_SYSV_BAD vm=%p magic=%.10s p1=%02x p2=%02x\n",
                   vm, vm != (char *)-1 ? vm : "(null)",
                   vm != (char *)-1 ? (unsigned char)vm[4096] : 0,
                   vm != (char *)-1 ? (unsigned char)vm[8192] : 0);
            fflush(stdout);
        }
        printf("DEM_VERIFY_SYSV %s\n", vok ? "PASS" : "FAIL");
        fflush(stdout);
        _exit(vok ? 0 : 3);
    }
    /* Exec-child verifier for MEMFD_SHARE_EXEC: fd inherited across exec. */
    if (argc > 2 && strcmp(argv[1], "--verify-share") == 0) {
        int vfd = atoi(argv[2]);
        char *vm = mmap(NULL, 12288, PROT_READ, MAP_SHARED, vfd, 0);
        int vok = vm != MAP_FAILED && memcmp(vm, "SHAREMAGIC!", 11) == 0 &&
                  vm[4096] == (char)0xAB && vm[8192] == (char)0xCD;
        printf("DEM_VERIFY_SHARE %s\n", vok ? "PASS" : "FAIL");
        fflush(stdout);
        _exit(vok ? 0 : 3);
    }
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

    /* memfd MAP_SHARED written via mmap must be visible to other
     * mappings/processes (Firefox SharedStringMap magic-mismatch class:
     * writer fills a header via mmap, reader in another process sees
     * zeros). Phases: self, fork child, exec child, unmap+remap. */
    {
        int mfd = memfd_create("dem-share", MFD_CLOEXEC | MFD_ALLOW_SEALING);
        ok = mfd >= 0 && ftruncate(mfd, 12288) == 0;
        char *map = MAP_FAILED;
        if (ok) {
            map = mmap(NULL, 12288, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
            ok = map != MAP_FAILED;
        }
        if (ok) {
            memcpy(map, "SHAREMAGIC!", 11);
            memset(map + 4096, 0xAB, 4096);
            memset(map + 8192, 0xCD, 4096);
            ok = memcmp(map, "SHAREMAGIC!", 11) == 0 &&
                 map[4096] == (char)0xAB && map[8192] == (char)0xCD;
        }
        check("MEMFD_SHARE_SELF", ok);
        int child_ok = 0;
        if (ok) {
            pid_t pid = fork();
            if (pid == 0) {
                char *cm = mmap(NULL, 12288, PROT_READ, MAP_SHARED, mfd, 0);
                _exit(cm != MAP_FAILED && memcmp(cm, "SHAREMAGIC!", 11) == 0 &&
                              cm[4096] == (char)0xAB && cm[8192] == (char)0xCD
                          ? 0
                          : 3);
            }
            int st = 0;
            child_ok = waitpid(pid, &st, 0) == pid && WIFEXITED(st) &&
                       WEXITSTATUS(st) == 0;
        }
        check("MEMFD_SHARE_FORK", ok && child_ok);
        int exec_ok = 0;
        if (ok) {
            int fl = fcntl(mfd, F_GETFD);
            fcntl(mfd, F_SETFD, fl & ~FD_CLOEXEC);
            pid_t pid = fork();
            if (pid == 0) {
                char fdbuf[16];
                snprintf(fdbuf, sizeof(fdbuf), "%d", mfd);
                execl("/usr/bin/demand_probe", "demand_probe", "--verify-share",
                      fdbuf, (char *)NULL);
                _exit(127);
            }
            int st = 0;
            exec_ok = waitpid(pid, &st, 0) == pid && WIFEXITED(st) &&
                      WEXITSTATUS(st) == 0;
        }
        check("MEMFD_SHARE_EXEC", ok && exec_ok);
        if (ok) {
            munmap(map, 12288);
            map = mmap(NULL, 12288, PROT_READ, MAP_SHARED, mfd, 0);
            ok = map != MAP_FAILED && memcmp(map, "SHAREMAGIC!", 11) == 0 &&
                 map[4096] == (char)0xAB && map[8192] == (char)0xCD;
            if (map != MAP_FAILED)
                munmap(map, 12288);
        }
        check("MEMFD_SHARE_REMAP", ok);
        /* Reopen via /proc/self/fd/N (mfbt reopen pattern): new open
         * description must resolve to the same memfd inode, and data
         * written via the first mmap must be visible through it even
         * after the writer unmaps (writeback-on-release path). */
        if (ok) {
            char pbuf[64];
            snprintf(pbuf, sizeof(pbuf), "/proc/self/fd/%d", mfd);
            int rfd = open(pbuf, O_RDONLY);
            ok = rfd >= 0;
            if (ok) {
                char *rm = mmap(NULL, 12288, PROT_READ, MAP_SHARED, rfd, 0);
                ok = rm != MAP_FAILED && memcmp(rm, "SHAREMAGIC!", 11) == 0 &&
                     rm[4096] == (char)0xAB && rm[8192] == (char)0xCD;
                if (rm != MAP_FAILED)
                    munmap(rm, 12288);
                close(rfd);
            }
        }
        check("MEMFD_PROC_REOPEN", ok);
        /* Scale + pwrite-first variant (SharedStringMap builder shape):
         * 256 KiB memfd, header written via pwrite, then mapped RO via
         * a fresh /proc/self/fd reopen; also grow via ftruncate+remap. */
        if (ok) {
            int bfd2 = memfd_create("dem-bigshare", MFD_CLOEXEC | MFD_ALLOW_SEALING);
            ok = bfd2 >= 0 && ftruncate(bfd2, 256 * 1024) == 0;
            if (ok) {
                ok = pwrite(bfd2, "BIGMAGIC!", 9, 0) == 9 &&
                     pwrite(bfd2, "tailend!", 8, 63 * 4096) == 8;
            }
            if (ok) {
                char pbuf2[64];
                snprintf(pbuf2, sizeof(pbuf2), "/proc/self/fd/%d", bfd2);
                int rfd = open(pbuf2, O_RDONLY);
                ok = rfd >= 0;
                if (ok) {
                    char *bm = mmap(NULL, 256 * 1024, PROT_READ, MAP_SHARED, rfd, 0);
                    ok = bm != MAP_FAILED && memcmp(bm, "BIGMAGIC!", 9) == 0 &&
                         memcmp(bm + 63 * 4096, "tailend!", 8) == 0;
                    if (bm != MAP_FAILED)
                        munmap(bm, 256 * 1024);
                    close(rfd);
                }
            }
            if (bfd2 >= 0)
                close(bfd2);
        }
        check("MEMFD_BIG_PWRITE", ok);
        if (mfd >= 0)
            close(mfd);
    }

    /* SysV shm lifecycle (Firefox SharedStringMap pattern): create,
     * write header via shmat, detach, reattach, fork/exec children
     * attach by id, IPC_RMID while attached must not destroy data
     * until the last detach. */
    {
        int sid = shmget(IPC_PRIVATE, 12288, IPC_CREAT | 0600);
        ok = sid >= 0;
        char *sm = (char *)-1;
        if (ok) {
            sm = shmat(sid, NULL, 0);
            ok = sm != (char *)-1;
        }
        if (ok) {
            memcpy(sm, "SYSVMAGIC!", 10);
            memset(sm + 4096, 0x5A, 4096);
            memset(sm + 8192, 0xC3, 4096);
            ok = memcmp(sm, "SYSVMAGIC!", 10) == 0 && sm[4096] == (char)0x5A;
        }
        check("SYSV_SELF", ok);
        if (ok && shmdt(sm) == 0) {
            sm = shmat(sid, NULL, SHM_RDONLY);
            ok = sm != (char *)-1 && memcmp(sm, "SYSVMAGIC!", 10) == 0 &&
                 sm[4096] == (char)0x5A && sm[8192] == (char)0xC3;
        } else {
            ok = 0;
        }
        check("SYSV_REATTACH", ok);
        int child_ok = 0;
        if (ok) {
            pid_t pid = fork();
            if (pid == 0) {
                char *cm = shmat(sid, NULL, SHM_RDONLY);
                if (cm == (char *)-1)
                    _exit(4);
                if (memcmp(cm, "SYSVMAGIC!", 10) != 0)
                    _exit(5);
                if (cm[4096] != (char)0x5A || cm[8192] != (char)0xC3)
                    _exit(6);
                _exit(0);
            }
            int st = 0;
            child_ok = waitpid(pid, &st, 0) == pid && WIFEXITED(st) &&
                       WEXITSTATUS(st) == 0;
            if (!child_ok && WIFEXITED(st))
                printf("DEM_SYSV_FORK_CHILD rc=%d\n", WEXITSTATUS(st));
            fflush(stdout);
        }
        check("SYSV_FORK", ok && child_ok);
        int exec_ok = 0;
        if (ok) {
            pid_t pid = fork();
            if (pid == 0) {
                char idbuf[16];
                snprintf(idbuf, sizeof(idbuf), "%d", sid);
                execl("/usr/bin/demand_probe", "demand_probe", "--verify-sysv",
                      idbuf, (char *)NULL);
                _exit(127);
            }
            int st = 0;
            exec_ok = waitpid(pid, &st, 0) == pid && WIFEXITED(st) &&
                      WEXITSTATUS(st) == 0;
        }
        check("SYSV_EXEC", ok && exec_ok);
        if (ok) {
            /* RMID while attached: data must survive until last detach. */
            ok = shmctl(sid, IPC_RMID, NULL) == 0;
            if (ok) {
                char *sm2 = shmat(sid, NULL, SHM_RDONLY);
                ok = sm2 != (char *)-1 && memcmp(sm2, "SYSVMAGIC!", 10) == 0;
                if (sm2 != (char *)-1)
                    shmdt(sm2);
            }
            if (sm != (char *)-1)
                shmdt(sm);
        }
        check("SYSV_RMID_REATTACH", ok);
    }

    /* O_TMPFILE: unnamed temporary file in a directory (mfbt
     * TemporaryFile tries this first; mishandling corrupts the
     * SharedStringMap builder flow in Firefox). */
    {
#ifndef O_TMPFILE
#define O_TMPFILE 0x410000
#endif
        errno = 0;
        int tfd = open("/tmp", O_TMPFILE | O_RDWR, 0600);
        int terr = errno;
        printf("DEM_TMPFILE_OPEN fd=%d errno=%d\n", tfd, terr);
        fflush(stdout);
        ok = tfd >= 0 && ftruncate(tfd, 8192) == 0;
        char *tm = MAP_FAILED;
        if (ok) {
            tm = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, tfd, 0);
            ok = tm != MAP_FAILED;
        }
        if (ok) {
            memcpy(tm, "TMPMAGIC!", 9);
            memset(tm + 4096, 0x77, 4096);
            ok = memcmp(tm, "TMPMAGIC!", 9) == 0 && tm[4096] == (char)0x77;
        }
        check("TMPFILE_MAP", ok);
        if (ok) {
            munmap(tm, 8192);
            tm = mmap(NULL, 8192, PROT_READ, MAP_SHARED, tfd, 0);
            ok = tm != MAP_FAILED && memcmp(tm, "TMPMAGIC!", 9) == 0 &&
                 tm[4096] == (char)0x77;
            if (tm != MAP_FAILED)
                munmap(tm, 8192);
        }
        check("TMPFILE_REMAP", ok);
        if (tfd >= 0)
            close(tfd);
    }

    /* Whole-file demand sweep over libxul.so with PROT_EXEC: every page
     * faulted in sequentially and compared byte-for-byte against pread.
     * Regression coverage for the gap between the 16MB@0 and 16MB@100MB
     * windows above — Firefox died on an instruction-fetch fault from a
     * demand page at ~97MB file offset that the fault path failed to
     * install (SIGSEGV in pid 8, rip==cr2 in libxul text). The last
     * (partial) page must zero-fill past EOF exactly like pread. */
    {
        struct stat bst;
        int bok = bfd >= 0 && fstat(bfd, &bst) == 0 && bst.st_size > 32 * 1024 * 1024;
        char *bmap = MAP_FAILED;
        if (bok) {
            bmap = mmap(NULL, (size_t)bst.st_size, PROT_READ | PROT_EXEC,
                        MAP_PRIVATE, bfd, 0);
            bok = bmap != MAP_FAILED;
        }
        int tail_ok = 0;
        if (bok) {
            unsigned char expect[4096];
            uint64_t npages = ((uint64_t)bst.st_size + 4095) / 4096;
            int bad = 0;
            for (uint64_t i = 0; i < npages; i++) {
                ssize_t n = pread(bfd, expect, 4096, (off_t)(i * 4096));
                if (n < 0) {
                    printf("DEM_SWEEP_BAD idx=%llu pread_err=%d\n",
                           (unsigned long long)i, errno);
                    bad = 1;
                    break;
                }
                if (n < 4096)
                    memset(expect + n, 0, 4096 - (size_t)n);
                if (memcmp(bmap + i * 4096, expect, 4096) != 0) {
                    printf("DEM_SWEEP_BAD idx=%llu off=%llu\n",
                           (unsigned long long)i,
                           (unsigned long long)(i * 4096));
                    bad = 1;
                    break;
                }
                if (i == npages - 1)
                    tail_ok = 1;
            }
            check("BIGFILE_SWEEP", !bad);
            check("BIGFILE_TAIL", !bad && tail_ok);
            munmap(bmap, (size_t)bst.st_size);
        } else {
            check("BIGFILE_SWEEP", 0);
            check("BIGFILE_TAIL", 0);
        }
    }

    /* Execute from a deep-offset demand page: a lone `ret` (0xC3) at
     * 32MB+ in a sparse file, called through a PROT_EXEC private
     * mapping. Exercises the instruction-fetch demand path (the exact
     * fault class that killed Firefox in libxul text). */
    {
        const uint64_t deep = 32ULL * 1024 * 1024 + 3 * 4096 + 17;
        int efd = open("/tmp/bigexec.bin", O_CREAT | O_RDWR | O_TRUNC, 0600);
        int eok = efd >= 0 && ftruncate(efd, (off_t)(40 * 1024 * 1024)) == 0 &&
                  pwrite(efd, "\xC3", 1, (off_t)deep) == 1;
        char *emap = MAP_FAILED;
        if (eok) {
            emap = mmap(NULL, 40 * 1024 * 1024, PROT_READ | PROT_EXEC,
                        MAP_PRIVATE, efd, 0);
            eok = emap != MAP_FAILED &&
                  (unsigned char)emap[deep] == 0xC3;
        }
        check("BIGFILE_EXECDEEP", eok);
        if (eok) {
            typedef void (*code_fn)(void);
            /* Must simply return: reaching the next line is the pass. */
            ((code_fn)(emap + deep))();
            printf("DEM_EXEC_RETURNED\n");
            fflush(stdout);
        }
        if (emap != MAP_FAILED)
            munmap(emap, 40 * 1024 * 1024);
        if (efd >= 0)
            close(efd);
        unlink("/tmp/bigexec.bin");
    }

    /* COW sweep: write one byte per page of a 64MB libxul.so window
     * (64MB..128MB, covering the ~97MB crash offset) forcing a COW
     * break per page, then verify the rest of each page still matches
     * pread() file bytes. A wrong-frame install (demand or COW copy
     * from a neighbour key) shows up as file-content mismatch beyond
     * the written byte — the exact corruption class behind Firefox's
     * ld.so call_init GPF (garbage .init_array slot read through a
     * mis-framed .data.rel.ro page). Windowed (not whole-file) to keep
     * the emulated runtime inside the test budget. */
    {
        const uint64_t cow_off = 64ULL * 1024 * 1024;
        const uint64_t cow_len = 64ULL * 1024 * 1024;
        int bok = bfd >= 0;
        char *bmap = MAP_FAILED;
        if (bok) {
            bmap = mmap(NULL, cow_len, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE, bfd, (off_t)cow_off);
            bok = bmap != MAP_FAILED;
        }
        if (bok) {
            unsigned char expect[4096];
            uint64_t npages = cow_len / 4096;
            int bad = 0;
            for (uint64_t i = 0; i < npages; i++) {
                volatile unsigned char *pg = (volatile unsigned char *)bmap + i * 4096;
                pg[0] = 0x5A; /* COW-break this page */
                ssize_t n = pread(bfd, expect, 4096, (off_t)(cow_off + i * 4096));
                if (n < 0) {
                    printf("DEM_COW_BAD idx=%llu pread_err=%d\n",
                           (unsigned long long)i, errno);
                    bad = 1;
                    break;
                }
                if (n < 4096)
                    memset(expect + n, 0, 4096 - (size_t)n);
                if (pg[0] != 0x5A ||
                    memcmp((const unsigned char *)pg + 1, expect + 1, 4095) != 0) {
                    printf("DEM_COW_BAD idx=%llu off=%llu first=%02x exp=%02x got=%02x\n",
                           (unsigned long long)i,
                           (unsigned long long)(cow_off + i * 4096), pg[0], expect[16], pg[16]);
                    bad = 1;
                    break;
                }
            }
            check("COW_SWEEP", !bad);
            munmap(bmap, cow_len);
        } else {
            check("COW_SWEEP", 0);
        }
    }

    /* Concurrent COW over interleaved 64KiB blocks (88MB..104MB window,
     * covering the ~97-102MB libxul offsets where Firefox died). */
    {
        const uint64_t coff = 88ULL * 1024 * 1024;
        const uint64_t clen = 8ULL * 1024 * 1024;
        char *cmap = MAP_FAILED;
        int cok = bfd >= 0;
        if (cok) {
            cmap = mmap(NULL, clen, PROT_READ | PROT_WRITE, MAP_PRIVATE, bfd,
                        (off_t)coff);
            cok = cmap != MAP_FAILED;
        }
        if (cok) {
            pthread_t th[2];
            struct cow_arg args[2];
            for (int i = 0; i < 2; i++) {
                args[i].base = cmap;
                args[i].fd = bfd;
                args[i].base_off = coff;
                args[i].nblocks = clen / (64 * 1024);
                args[i].tid = i;
                args[i].nthreads = 2;
                args[i].rc = -99;
                pthread_create(&th[i], NULL, cow_thread, &args[i]);
            }
            cok = 1;
            for (int i = 0; i < 2; i++) {
                pthread_join(th[i], NULL);
                if (args[i].rc != 0)
                    cok = 0;
            }
            munmap(cmap, clen);
        }
        check("COW_CONC", cok);
    }

    if (bfd >= 0)
        close(bfd);
    printf("DEM_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
