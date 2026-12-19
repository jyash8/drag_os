/* madv_probe.c - kernel-ABI discriminators for the wild-pointer corruption
 * investigation.
 *
 * Each test isolates one kernel path that can turn a stale/wild pointer into
 * corruption, and prints one machine-parseable line:
 *
 *   1. MADV_DONTNEED must drop the PTEs and refault zero-filled anonymous
 *      pages (mm/madvise.c discard).  If a stale TLB entry or a leftover PTE
 *      survives, the pre-fill pattern (0xAA) is still readable - exactly the
 *      "old contents after unmap" shape of a wild access.  Checked on mmap,
 *      malloc and sbrk regions so different VMA kinds are covered.
 *   2. MADV_FREE is a lazy discard: reads may legally return the old bytes or
 *      zero, but any *other* byte proves real payload corruption.  A
 *      following write must then be fully visible (reuse path).
 *   3. mprotect(PROT_NONE) must invalidate stale TLB entries; a read that
 *      does not fault means the CPU still holds the RW translation, i.e.
 *      permission changes are not flushed (stale-TLB corruption).
 *   4. The 128-byte red zone below %rsp belongs to the interrupted leaf
 *      function.  Signal delivery must place its frame below it; a clobber
 *      means the kernel saved the sigframe over live user data (the
 *      wild-pointer-class stack corruption).
 *   5. pthread_mutex + futex: two threads inside the critical section at
 *      once (or a thread never waking) means a lost wakeup - the classic
 *      futex bug that later surfaces as corrupted shared state.
 *
 * Build (static, as staged by build-fs.sh):
 *   gcc -O2 -D_GNU_SOURCE -pthread -static -o madv_probe madv_probe.c
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static int failures;

/* ------------------------------------------------------------------ */
/* 1. MADV_DONTNEED zeroing                                            */
/* ------------------------------------------------------------------ */

static size_t count_nonzero(const unsigned char *p, size_t n)
{
    size_t nz = 0;
    for (size_t i = 0; i < n; i++)
        nz += (p[i] != 0);
    return nz;
}

static void madv_dontneed_case(const char *region, unsigned char *p, size_t n)
{
    memset(p, 0xAA, n);
    errno = 0;
    int rc = madvise(p, n, MADV_DONTNEED);
    if (rc != 0) {
        printf("MADV_ZERO region=%s ok=0 madvise_errno=%d\n", region, errno);
        failures++;
        return;
    }
    /* A correct discard refaults fresh zero pages here.  Any 0xAA byte is a
     * stale mapping of memory the kernel claims to have dropped. */
    size_t nz = count_nonzero(p, n);
    printf("MADV_ZERO region=%s ok=%d nonzero=%zu\n", region, nz == 0, nz);
    if (nz != 0)
        failures++;
}

static void test_madv_dontneed(void)
{
    size_t n = 64 * 1024;

    unsigned char *p = mmap(NULL, n, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        printf("MADV_ZERO region=mmap64k ok=0 mmap_errno=%d\n", errno);
        failures++;
    } else {
        madv_dontneed_case("mmap64k", p, n);
        munmap(p, n);
    }

    unsigned char *m = malloc(256 * 1024);
    if (!m) {
        printf("MADV_ZERO region=malloc256k ok=0 malloc_failed\n");
        failures++;
    } else {
        /* malloc returns 16-byte alignment with its chunk header just below
         * the pointer.  MADV_DONTNEED (and DragOS's aligned-down sys_madvise)
         * would zero that header, so only advise whole pages strictly inside
         * the allocation. */
        uintptr_t base = ((uintptr_t)m + 4095) & ~(uintptr_t)4095;
        size_t len = ((uintptr_t)m + 256 * 1024 - base) & ~(size_t)4095;
        if (len)
            madv_dontneed_case("malloc256k", (unsigned char *)base, len);
        free(m);
    }

    /* Grow the break directly: this is the brk VMA kind, not a heap arena
     * chunk and not an mmap.  Never shrunk again (malloc owns the rest of
     * the break; leaving it grown avoids racing the allocator). */
    long want = 64 * 1024;
    char *b = sbrk(want);
    if (b == (char *)-1) {
        printf("MADV_ZERO region=brk64k ok=0 sbrk_errno=%d\n", errno);
        failures++;
    } else {
        uintptr_t base = ((uintptr_t)b + 4095) & ~(uintptr_t)4095;
        size_t len = ((size_t)((uintptr_t)b + (uintptr_t)want - base)) & ~(size_t)4095;
        if (len)
            madv_dontneed_case("brk64k", (unsigned char *)base, len);
    }
}

/* ------------------------------------------------------------------ */
/* 2. MADV_FREE lazy discard + reuse                                    */
/* ------------------------------------------------------------------ */

static void test_madv_free(void)
{
    size_t n = 64 * 1024;
    unsigned char *p = mmap(NULL, n, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        printf("MADV_FREE ok=0 mmap_errno=%d\n", errno);
        failures++;
        return;
    }
    memset(p, 0xBB, n);
    errno = 0;
    int rc = madvise(p, n, MADV_FREE);
    if (rc != 0) {
        printf("MADV_FREE rc=%d errno=%d unsupported=1\n", rc, errno);
        if (errno != EINVAL && errno != ENOSYS)
            failures++;
        munmap(p, n);
        return;
    }
    size_t old = 0, zero = 0, other = 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = p[i];
        if (c == 0xBB)
            old++;
        else if (c == 0)
            zero++;
        else
            other++;
    }
    /* Linux allows either old contents (not reclaimed yet) or zero
     * (reclaimed).  Anything else is a genuine corruption of the payload. */
    printf("MADV_FREE old=%zu zero=%zu other=%zu\n", old, zero, other);
    if (other)
        failures++;

    /* Force reuse by touching every byte, then read back. */
    memset(p, 0xCC, n);
    size_t bad = 0;
    for (size_t i = 0; i < n; i++)
        if (p[i] != 0xCC)
            bad++;
    printf("MADV_FREE_REUSE ok=%d bad=%zu\n", bad == 0, bad);
    if (bad)
        failures++;
    munmap(p, n);
}

/* ------------------------------------------------------------------ */
/* 3. mprotect must flush the TLB                                      */
/* ------------------------------------------------------------------ */

static sigjmp_buf mprot_jmp;

static void mprot_segv(int sig)
{
    (void)sig;
    siglongjmp(mprot_jmp, 1);
}

static void test_mprotect_tlb(void)
{
    long ps = sysconf(_SC_PAGESIZE);
    if (ps <= 0)
        ps = 4096;
    size_t n = (size_t)ps;
    unsigned char *p = mmap(NULL, n, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        printf("MPROT_FAULTS ok=0 mmap_errno=%d\n", errno);
        failures++;
        return;
    }
    p[0] = 0x5A;
    p[n - 1] = 0xA5;

    struct sigaction sa, old;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = mprot_segv;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGSEGV, &sa, &old);

    int faulted = 0, data_ok = 0;
    if (mprotect(p, n, PROT_NONE) != 0) {
        printf("MPROT_FAULTS ok=0 mprotect_errno=%d\n", errno);
        failures++;
    } else {
        if (sigsetjmp(mprot_jmp, 1) == 0) {
            volatile unsigned char v = p[0]; /* stale RW TLB -> no fault */
            (void)v;
        } else {
            faulted = 1;                    /* handler longjmp'd out */
        }
        /* Restore and prove the payload survived the fault round-trip. */
        if (mprotect(p, n, PROT_READ | PROT_WRITE) == 0 &&
            p[0] == 0x5A && p[n - 1] == 0xA5)
            data_ok = 1;
        printf("MPROT_FAULTS ok=%d data_ok=%d\n", faulted, data_ok);
        if (!faulted || !data_ok)
            failures++;
    }
    sigaction(SIGSEGV, &old, NULL);
    munmap(p, n);
}

/* ------------------------------------------------------------------ */
/* 4. Signal delivery must not clobber the 128-byte red zone           */
/* ------------------------------------------------------------------ */

static volatile sig_atomic_t rz_ticks;
static volatile sig_atomic_t rz_target;
static unsigned long rz_expected[16];
static volatile unsigned long rz_after[16];

extern void rz_hold(void);

static void rz_alrm(int sig)
{
    (void)sig;
    rz_ticks = rz_ticks + 1;
}

/* Leaf-only by construction: no call, no push, no stack adjustment, so the
 * 128 bytes below %rsp are touched by nothing except signal delivery.  The
 * spin is bounded by an iteration cap in case signals are never delivered.
 * Local labels 1..4 keep the blob self-contained. */
__asm__(
    ".text\n"
    ".globl rz_hold\n"
    ".type rz_hold, @function\n"
    "rz_hold:\n"
    "  leaq rz_expected(%rip), %rsi\n"
    "  leaq -128(%rsp), %rdi\n"
    "  movl $16, %ecx\n"
    "1:\n"
    "  movq (%rsi), %rax\n"
    "  movq %rax, (%rdi)\n"
    "  addq $8, %rsi\n"
    "  addq $8, %rdi\n"
    "  decl %ecx\n"
    "  jnz 1b\n"
    "  movl $0x20000000, %ecx\n"      /* iteration cap */
    "2:\n"
    "  movl rz_ticks(%rip), %eax\n"
    "  cmpl rz_target(%rip), %eax\n"
    "  jge 3f\n"
    "  pause\n"
    "  decl %ecx\n"
    "  jnz 2b\n"
    "3:\n"
    "  leaq -128(%rsp), %rsi\n"
    "  leaq rz_after(%rip), %rdi\n"
    "  movl $16, %ecx\n"
    "4:\n"
    "  movq (%rsi), %rax\n"
    "  movq %rax, (%rdi)\n"
    "  addq $8, %rsi\n"
    "  addq $8, %rdi\n"
    "  decl %ecx\n"
    "  jnz 4b\n"
    "  ret\n"
    ".size rz_hold, .-rz_hold\n"
);

static void test_redzone(void)
{
    for (int i = 0; i < 16; i++)
        rz_expected[i] = 0x1122334455667700UL + (unsigned long)i;

    struct sigaction sa, old;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = rz_alrm;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGALRM, &sa, &old);

    struct itimerval it;
    memset(&it, 0, sizeof it);
    it.it_interval.tv_usec = 1000; /* 1 kHz */
    it.it_value.tv_usec = 1000;
    rz_ticks = 0;
    rz_target = 2000;             /* ~2 s */

    int ok = 0, bad = 0;
    errno = 0;
    if (setitimer(ITIMER_REAL, &it, NULL) != 0) {
        printf("REDZONE ok=0 setitimer_errno=%d\n", errno);
    } else {
        rz_hold();
        memset(&it, 0, sizeof it); /* disarm */
        setitimer(ITIMER_REAL, &it, NULL);
        for (int i = 0; i < 16; i++)
            if (rz_after[i] != rz_expected[i])
                bad++;
        /* ticks == 0 means no signal ever landed: the red zone was never
         * actually exercised, so do not report a pass. */
        ok = (bad == 0 && rz_ticks > 0);
        printf("REDZONE ok=%d bad=%d ticks=%d target=%d\n",
               ok, bad, (int)rz_ticks, (int)rz_target);
    }
    if (!ok)
        failures++;
    sigaction(SIGALRM, &old, NULL);
}

/* ------------------------------------------------------------------ */
/* 5. Futex exclusion: never two threads in the critical section       */
/* ------------------------------------------------------------------ */

#define FUTEX_THREADS 4

static pthread_mutex_t f_mu = PTHREAD_MUTEX_INITIALIZER;
static volatile int f_owner;      /* CAS-guarded: 0 = nobody inside      */
static volatile int f_violations; /* two threads inside at once         */
static volatile long f_counter;   /* increments done inside the lock    */
static volatile int f_done[FUTEX_THREADS];
static long f_loops[FUTEX_THREADS];
static struct timespec f_deadline;

static int ts_reached(const struct timespec *now, const struct timespec *deadline)
{
    return now->tv_sec > deadline->tv_sec ||
           (now->tv_sec == deadline->tv_sec && now->tv_nsec >= deadline->tv_nsec);
}

static void *futex_worker(void *arg)
{
    long idx = (long)arg;
    long n = 0;
    for (;;) {
        pthread_mutex_lock(&f_mu);
        int prev = __sync_val_compare_and_swap(&f_owner, 0, (int)idx + 1);
        if (prev != 0) {
            f_violations++; /* another thread is already inside */
        } else {
            f_counter++;
            __sync_lock_release(&f_owner);
        }
        pthread_mutex_unlock(&f_mu);
        n++;
        if ((n & 0xFF) == 0) {
            struct timespec now;
            clock_gettime(CLOCK_MONOTONIC, &now);
            if (ts_reached(&now, &f_deadline))
                break;
        }
    }
    f_loops[idx] = n;
    f_done[idx] = 1;
    return NULL;
}

static void test_futex(void)
{
    clock_gettime(CLOCK_MONOTONIC, &f_deadline);
    f_deadline.tv_sec += 2;

    pthread_t th[FUTEX_THREADS];
    int created = 0;
    for (long i = 0; i < FUTEX_THREADS; i++)
        if (pthread_create(&th[i], NULL, futex_worker, (void *)i) == 0)
            created++;

    /* Bounded wait: a lost wakeup parks a thread forever, so never block in
     * pthread_join before the deadline has passed. */
    struct timespec join_dl = f_deadline;
    join_dl.tv_sec += 2;
    int all_done = 0;
    while (!all_done) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (ts_reached(&now, &join_dl))
            break;
        all_done = 1;
        for (int i = 0; i < created; i++)
            if (!f_done[i])
                all_done = 0;
        if (!all_done) {
            struct timespec nap = { 0, 10 * 1000 * 1000 };
            nanosleep(&nap, NULL);
        }
    }
    if (all_done)
        for (int i = 0; i < created; i++)
            pthread_join(th[i], NULL);

    long expect = 0;
    for (int i = 0; i < created; i++)
        expect += f_loops[i];
    int ok = all_done && created == FUTEX_THREADS &&
             f_violations == 0 && f_counter == expect;
    printf("FUTEX_EXCL ok=%d violations=%d counter=%ld expect=%ld timedout=%d\n",
           ok, f_violations, f_counter, expect, !all_done);
    if (!ok)
        failures++;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    test_madv_dontneed();
    test_madv_free();
    test_mprotect_tlb();
    test_redzone();
    test_futex();
    printf("MADVPROBE done failures=%d\n", failures);
    return failures ? 1 : 0;
}
