/* vmstress_probe: Firefox-shaped VM pressure in miniature.
 * Phases (each prints VM_<phase> PASS/FAIL, final VM_DONE failures=N):
 *   GAPMARCH   - >2GiB of VA churn (anon + file mmap/munmap) against a
 *                384MiB PROT_NONE reservation; the old bump allocator
 *                marched mmap_base into the reservation and then
 *                failed every mmap with ENOMEM (FF jemalloc abort).
 *   JITFLIP    - mprotect RW<->RX flipping on a 128MiB reservation,
 *                executing patched stubs, from 4 threads.
 *   FORKCOW    - pattern-verified COW breaks: sequential fork+write
 *                children plus writer threads running across forks.
 *   THREADCHURN- 480 pthread create/join cycles, 256KiB stacks.
 *   EXECBURST  - child spawns spinning mmap siblings then execve
 *                (exec purge of RUNNING siblings mid-syscall).
 *   BIGMAP     - 1GiB mapping, partial mprotect/munmap/re-map splits.
 * Output to stdout (harness redirects to /dev/ttyS0, AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <signal.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <stdint.h>

static int failures;
static uint64_t rng_state = 0x9e3779b97f4a7c15ULL;
static uint64_t rnd64(void) {
    uint64_t z = (rng_state += 0x9e3779b97f4a7c15ULL);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
    return z ^ (z >> 31);
}
static void check(const char *name, int ok) {
    printf("VM_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok) failures++;
}
static void watchdog(int sig) { (void)sig; _exit(99); }

/* ---------------- GAPMARCH ---------------- */
static int phase_gapmarch(void) {
    int ok = 1;
    char *rsv = mmap(NULL, 384u << 20, PROT_NONE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (rsv == MAP_FAILED) return 0;
    /* temp file for file-mmap churn */
    char tmpl[] = "/tmp/vmstressXXXXXX";
    int fd = mkstemp(tmpl);
    if (fd < 0) return 0;
    static unsigned char pat[4096];
    for (int i = 0; i < 4096; i++) pat[i] = (unsigned char)(i * 31 + 7);
    for (off_t off = 0; off < (4 << 20); off += 4096)
        if (write(fd, pat, 4096) != 4096) { ok = 0; break; }

    void *live[64];
    size_t live_len[64];
    int nlive = 0;
    for (int it = 0; it < 800 && ok; it++) {
        size_t len = ((size_t)(rnd64() % 512) + 1) << 12; /* 4K..2M */
        if ((it % 10) == 0) len = (size_t)((rnd64() % 64) + 1) << 20; /* 1..64M */
        char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) { ok = 0; break; }
        p[0] = (char)it;
        if (p[0] != (char)it) ok = 0;
        if (len > 4096) {
            p[len - 4096] = (char)(it >> 8);
            if (p[len - 4096] != (char)(it >> 8)) ok = 0;
        }
        if (nlive < 64 && (rnd64() % 10) < 7) {
            live[nlive] = p; live_len[nlive] = len; nlive++;
        } else {
            if (munmap(p, len) != 0) ok = 0;
        }
        if (nlive > 0 && (rnd64() % 3) == 0) {
            int k = (int)(rnd64() % (uint64_t)nlive);
            if (munmap(live[k], live_len[k]) != 0) ok = 0;
            live[k] = live[--nlive]; live_len[k] = live_len[nlive];
        }
    }
    for (int i = 0; i < 120 && ok; i++) {
        size_t len = ((size_t)(rnd64() % 1024) + 1) << 12;
        off_t off = (off_t)(rnd64() % 1024) << 12;
        char *p = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, off);
        if (p == MAP_FAILED) { ok = 0; break; }
        if (memcmp(p, pat, 64) != 0) ok = 0;
        if (munmap(p, len) != 0) ok = 0;
    }
    for (int i = 0; i < nlive; i++) munmap(live[i], live_len[i]);
    munmap(rsv, 384u << 20);
    close(fd);
    unlink(tmpl);
    return ok;
}

/* ---------------- JITFLIP ---------------- */
static char *jit_base;
static int jit_ok[4];
static void *jit_thread(void *arg) {
    long id = (long)arg;
    char *mine = jit_base + id * (32u << 20);
    uint64_t s = 0x1234 + (uint64_t)id * 977;
    for (int it = 0; it < 300; it++) {
        size_t off = (size_t)((s = s * 6364136223846793005ULL + 1) >> 33) % ((32u << 20) / 4096);
        char *pg = mine + off * 4096;
        uint32_t want = (uint32_t)(0xC0FFEE00 + it);
        if (mprotect(pg, 4096, PROT_READ | PROT_WRITE) != 0) { jit_ok[id] = 0; return NULL; }
        /* mov eax, want; ret */
        pg[0] = (char)0xB8;
        memcpy(pg + 1, &want, 4);
        pg[5] = (char)0xC3;
        if (mprotect(pg, 4096, PROT_READ | PROT_EXEC) != 0) { jit_ok[id] = 0; return NULL; }
        uint32_t (*fn)(void) = (uint32_t (*)(void))pg;
        if (fn() != want) { jit_ok[id] = 0; return NULL; }
        if (id == 0 && (it % 50) == 49) {
            if (mprotect(mine, 32u << 20, PROT_NONE) != 0) { jit_ok[id] = 0; return NULL; }
            if (mprotect(mine, 32u << 20, PROT_READ | PROT_EXEC) != 0) { jit_ok[id] = 0; return NULL; }
        }
    }
    return NULL;
}
static int phase_jitflip(void) {
    jit_base = mmap(NULL, 128u << 20, PROT_NONE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (jit_base == MAP_FAILED) return 0;
    pthread_t th[4];
    for (long i = 0; i < 4; i++) {
        jit_ok[i] = 1;
        if (pthread_create(&th[i], NULL, jit_thread, (void *)i) != 0) return 0;
    }
    int ok = 1;
    for (int i = 0; i < 4; i++) if (pthread_join(th[i], NULL) != 0) ok = 0;
    for (int i = 0; i < 4; i++) if (!jit_ok[i]) ok = 0;
    munmap(jit_base, 128u << 20);
    return ok;
}

/* ---------------- FORKCOW ---------------- */
static unsigned char patbyte(size_t page) { return (unsigned char)(((page * 1315423911u) >> 8) ^ 0xA5); }
static unsigned char *cow_base;
static size_t cow_pages;
static volatile int cow_stop;
static void *cow_thread(void *arg) {
    uint64_t id = (uint64_t)arg;
    uint64_t s = 0xABCDEF + id * 2654435761ULL;
    while (!cow_stop) {
        size_t pg = (size_t)(((s = s * 6364136223846793005ULL + 1442695040888963407ULL) >> 33) % cow_pages);
        cow_base[pg * 4096] = (unsigned char)id; /* COW-break the parent page */
        cow_base[pg * 4096] = patbyte(pg);       /* restore */
    }
    return NULL;
}
static int phase_forkcow(void) {
    /* 16 MiB (was 64 MiB): the phase must finish well inside the
       harness budget so EXECBURST is reachable — per-fork PTE copy
       cost scales with region size. Race structure unchanged. */
    cow_pages = 16u << 20 >> 12;
    cow_base = mmap(NULL, 16u << 20, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (cow_base == MAP_FAILED) return 0;
    for (size_t i = 0; i < cow_pages; i++) cow_base[i * 4096] = patbyte(i);
    int ok = 1;
    /* sequential fork+write children */
    for (int batch = 0; batch < 2 && ok; batch++) {
        for (int c = 0; c < 10 && ok; c++) {
            pid_t pid = fork();
            if (pid == 0) {
                uint64_t s = 0x777 + (uint64_t)(batch * 10 + c);
                for (int w = 0; w < 50; w++) {
                    size_t pg = (size_t)(((s = s * 6364136223846793005ULL + 1) >> 33) % cow_pages);
                    cow_base[pg * 4096] = 0xEE;
                }
                _exit(0);
            }
            if (pid < 0) { ok = 0; break; }
            int st; if (waitpid(pid, &st, 0) < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 0) ok = 0;
        }
        for (size_t i = 0; i < cow_pages; i += 97)
            if (cow_base[i * 4096] != patbyte(i)) { ok = 0; break; }
    }
    /* writer threads across forks */
    if (ok) {
        pthread_t th[4];
        cow_stop = 0;
        for (uint64_t i = 0; i < 4; i++)
            if (pthread_create(&th[i], NULL, cow_thread, (void *)i) != 0) ok = 0;
        for (int c = 0; c < 8 && ok; c++) {
            pid_t pid = fork();
            if (pid == 0) {
                size_t bad = 0;
                for (size_t i = 0; i < cow_pages; i += 251)
                    if (cow_base[i * 4096] != patbyte(i) && cow_base[i * 4096] > 3) bad++;
                _exit(bad ? 4 : 0);
            }
            if (pid < 0) { ok = 0; break; }
            int st; if (waitpid(pid, &st, 0) < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 0) ok = 0;
        }
        cow_stop = 1;
        for (int i = 0; i < ok; i++) pthread_join(th[i], NULL);
        for (size_t i = 0; i < cow_pages; i += 613)
            if (cow_base[i * 4096] != patbyte(i) && cow_base[i * 4096] > 3) { ok = 0; break; }
    }
    munmap(cow_base, 16u << 20);
    return ok;
}

/* ---------------- THREADCHURN ---------------- */
static void *churn_thread(void *arg) {
    long id = (long)arg;
    volatile char buf[4096];
    for (int i = 0; i < 4096; i++) buf[i] = (char)(id + i);
    char *p = malloc(64 * 1024);
    if (!p) return (void *)1;
    p[0] = (char)id; p[65535] = (char)(id + 1);
    int bad = (p[0] != (char)id || p[65535] != (char)(id + 1) || buf[4000] != (char)(id + 4000));
    free(p);
    return bad ? (void *)1 : NULL;
}
static int phase_threadchurn(void) {
    int ok = 1;
    for (int round = 0; round < 30 && ok; round++) {
        pthread_t th[16];
        pthread_attr_t at;
        pthread_attr_init(&at);
        pthread_attr_setstacksize(&at, 256 * 1024);
        for (long i = 0; i < 16; i++)
            if (pthread_create(&th[i], &at, churn_thread, (void *)i) != 0) { ok = 0; break; }
        pthread_attr_destroy(&at);
        if (!ok) break;
        for (int i = 0; i < 16; i++) {
            void *r = NULL;
            if (pthread_join(th[i], &r) != 0 || r != NULL) ok = 0;
        }
    }
    return ok;
}

/* ---------------- EXECBURST ---------------- */
static void *spin_mapper(void *arg) {
    (void)arg;
    for (;;) {
        char *p = mmap(NULL, 1u << 20, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) continue;
        p[0] = 1; p[(1u << 20) - 4096] = 2;
        munmap(p, 1u << 20);
    }
    return NULL;
}
static int vmchild(void) {
    int fd = open("/tmp/vmstress_pat", O_RDONLY);
    if (fd < 0) _exit(3);
    char *p = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
    if (p == MAP_FAILED) _exit(3);
    for (int i = 0; i < 4096; i++) if ((unsigned char)p[i] != (unsigned char)(i * 7 + 1)) _exit(4);
    char *q = mmap(NULL, 16u << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (q == MAP_FAILED) _exit(5);
    q[0] = 9;
    _exit(0);
}
static int phase_execburst(void) {
    int fd = open("/tmp/vmstress_pat", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return 0;
    unsigned char buf[4096];
    for (int i = 0; i < 4096; i++) buf[i] = (unsigned char)(i * 7 + 1);
    if (write(fd, buf, 4096) != 4096) { close(fd); return 0; }
    close(fd);
    int ok = 1;
    for (int it = 0; it < 15 && ok; it++) {
        pid_t pid = fork();
        if (pid == 0) {
            pthread_t th[3];
            for (int i = 0; i < 3; i++) pthread_create(&th[i], NULL, spin_mapper, NULL);
            usleep(3000);
            char *av[] = {(char *)"/usr/bin/vmstress_probe", (char *)"--vmchild", NULL};
            char exe[256];
            ssize_t n = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
            if (n > 0) { exe[n] = 0; av[0] = exe; execv(exe, av); }
            execv("/usr/bin/vmstress_probe", av);
            execv("/vmstress_probe", av);
            _exit(6);
        }
        if (pid < 0) { ok = 0; break; }
        int st;
        if (waitpid(pid, &st, 0) < 0 || !WIFEXITED(st) || WEXITSTATUS(st) != 0) ok = 0;
    }
    unlink("/tmp/vmstress_pat");
    return ok;
}

/* ---------------- BIGMAP ---------------- */
static int phase_bigmap(void) {
    int ok = 1;
    size_t total = 1u << 30;
    char *p = mmap(NULL, total, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return 0;
    for (size_t off = 0; off < total && ok; off += 4096 * 64) {
        p[off] = (char)(off / 4096);
        if (p[off] != (char)(off / 4096)) ok = 0;
    }
    /* split: middle 512MiB -> RX, verify head/tail patterns intact */
    if (mprotect(p + (256u << 20), 512u << 20, PROT_READ | PROT_EXEC) != 0) ok = 0;
    if (p[0] != 0) ok = 0;
    if (p[total - 4096 * 64] != (char)((total - 4096 * 64) / 4096)) ok = 0;
    /* munmap middle, remap different prot FIXED */
    if (munmap(p + (256u << 20), 512u << 20) != 0) ok = 0;
    char *q = mmap(p + (256u << 20), 512u << 20, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (q != p + (256u << 20)) ok = 0;
    else { q[0] = 42; if (q[0] != 42) ok = 0; }
    if (p[0] != 0) ok = 0;
    munmap(p, total);
    return ok;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--vmchild") == 0) return vmchild();
    signal(SIGALRM, watchdog);
    alarm(540);
#define PHASE(n, fn) do { printf("VM_START %s\n", n); fflush(stdout); check(n, fn()); } while (0)
    PHASE("GAPMARCH", phase_gapmarch);
    PHASE("JITFLIP", phase_jitflip);
    /* EXECBURST before FORKCOW: FORKCOW's COW-break shootdown storm
       can consume the whole harness budget, masking EXECBURST. */
    PHASE("EXECBURST", phase_execburst);
    PHASE("FORKCOW", phase_forkcow);
    PHASE("THREADCHURN", phase_threadchurn);
    PHASE("BIGMAP", phase_bigmap);
#undef PHASE
    printf("VM_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
