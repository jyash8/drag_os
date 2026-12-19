/* regs_canary.c - discriminator for a kernel register/XSAVE clobber across
 * preemption and page faults.
 *
 * Each of 4 threads runs rounds of: pin unique constants into the
 * callee-saved GPRs (rbx, r12-r15) and XMM0-15, then perform
 * mmap + touch (a demand page fault) + sched_yield (invites SMP
 * preemption) + munmap via raw syscalls, and finally dump every
 * pinned register so C can verify it. The pin/dump half is a
 * hand-written assembly routine (round_asm) so the compiler cannot
 * allocate around the canaries.
 *
 * Prints REGFAIL thread=<n> reg=<name> expected=<x> got=<y> on a clobber,
 * REGS_CANARY_OK when all threads pass, and REGS_DONE always.
 * Exit code 0 iff no failures.
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define NTHREADS 4
#define ITERS    4000

/* in  : gpr[0..4] = rbX,r12,r13,r14,r15 ; xmm[0..3] = pattern
 * out : gpr[0..4] = read back         ; xmmo[0..15] = xmm0..15 read back */
struct round {
    unsigned long gpr[5];      /* 0   : rbx,r12,r13,r14,r15            */
    unsigned long xmm[4][2];   /* 40  : 16-byte patterns p0..p3        */
    unsigned long xmmo[16][2]; /* 104 : xmm0..15 read back             */
    unsigned long ymmo[16][4]; /* 360 : ymm0..15 read back (AVX2 only) */
};

__attribute__((noinline))
static void round_asm(struct round *r)
{
    __asm__ __volatile__(
        "push %%rbx\n\t"
        "push %%r12\n\t"
        "push %%r13\n\t"
        "push %%r14\n\t"
        "push %%r15\n\t"
        "push %%rdi\n\t"                 /* save struct ptr */
        /* pin GPR canaries */
        "mov 0(%%rdi), %%rbx\n\t"
        "mov 8(%%rdi), %%r12\n\t"
        "mov 16(%%rdi), %%r13\n\t"
        "mov 24(%%rdi), %%r14\n\t"
        "mov 32(%%rdi), %%r15\n\t"
        /* pin XMM0-15: pattern p0,p1,p2,p3 repeated */
        "movdqu 40(%%rdi), %%xmm0\n\t"
        "movdqu 56(%%rdi), %%xmm1\n\t"
        "movdqu 72(%%rdi), %%xmm2\n\t"
        "movdqu 88(%%rdi), %%xmm3\n\t"
        "movdqu 40(%%rdi), %%xmm4\n\t"
        "movdqu 56(%%rdi), %%xmm5\n\t"
        "movdqu 72(%%rdi), %%xmm6\n\t"
        "movdqu 88(%%rdi), %%xmm7\n\t"
        "movdqu 40(%%rdi), %%xmm8\n\t"
        "movdqu 56(%%rdi), %%xmm9\n\t"
        "movdqu 72(%%rdi), %%xmm10\n\t"
        "movdqu 88(%%rdi), %%xmm11\n\t"
        "movdqu 40(%%rdi), %%xmm12\n\t"
        "movdqu 56(%%rdi), %%xmm13\n\t"
        "movdqu 72(%%rdi), %%xmm14\n\t"
        "movdqu 88(%%rdi), %%xmm15\n\t"
        /* mmap(NULL,4096,RW,PRIVATE|ANON,-1,0) */
        "xor %%rdi, %%rdi\n\t"
        "mov $4096, %%rsi\n\t"
        "mov $3, %%rdx\n\t"
        "mov $0x22, %%r10\n\t"
        "mov $-1, %%r8\n\t"
        "xor %%r9, %%r9\n\t"
        "mov $9, %%rax\n\t"
        "syscall\n\t"
        /* touch -> demand page fault */
        "movb $1, (%%rax)\n\t"
        "push %%rax\n\t"
        /* sched_yield (nr 24) -> invites preemption */
        "mov $24, %%rax\n\t"
        "syscall\n\t"
        /* munmap(addr, 4096) */
        "pop %%rdi\n\t"
        "mov $4096, %%rsi\n\t"
        "mov $11, %%rax\n\t"
        "syscall\n\t"
        "pop %%rdi\n\t"                 /* struct ptr back */
        /* dump GPRs */
        "mov %%rbx, 0(%%rdi)\n\t"
        "mov %%r12, 8(%%rdi)\n\t"
        "mov %%r13, 16(%%rdi)\n\t"
        "mov %%r14, 24(%%rdi)\n\t"
        "mov %%r15, 32(%%rdi)\n\t"
        /* dump XMM0-15 */
        "movdqu %%xmm0, 104(%%rdi)\n\t"
        "movdqu %%xmm1, 120(%%rdi)\n\t"
        "movdqu %%xmm2, 136(%%rdi)\n\t"
        "movdqu %%xmm3, 152(%%rdi)\n\t"
        "movdqu %%xmm4, 168(%%rdi)\n\t"
        "movdqu %%xmm5, 184(%%rdi)\n\t"
        "movdqu %%xmm6, 200(%%rdi)\n\t"
        "movdqu %%xmm7, 216(%%rdi)\n\t"
        "movdqu %%xmm8, 232(%%rdi)\n\t"
        "movdqu %%xmm9, 248(%%rdi)\n\t"
        "movdqu %%xmm10, 264(%%rdi)\n\t"
        "movdqu %%xmm11, 280(%%rdi)\n\t"
        "movdqu %%xmm12, 296(%%rdi)\n\t"
        "movdqu %%xmm13, 312(%%rdi)\n\t"
        "movdqu %%xmm14, 328(%%rdi)\n\t"
        "movdqu %%xmm15, 344(%%rdi)\n\t"
        "pop %%r15\n\t"
        "pop %%r14\n\t"
        "pop %%r13\n\t"
        "pop %%r12\n\t"
        "pop %%rbx\n\t"
        : /* no outputs: results are stored through the pointer */
        : [r] "D"(r)
        : "memory", "rax", "rcx", "rdx", "rsi", "r8", "r9", "r10", "r11",
          "cc");
}

/* AVX2 variant: same pin/syscall/dump shape but for the YMM registers,
 * whose upper 128-bit halves are NOT covered by the XMM canary above.
 * Compiled without -mavx, so the compiler itself never touches YMM. */
__attribute__((noinline))
static void round_asm_ymm(struct round *r)
{
    __asm__ __volatile__(
        "push %%rbx\n\t"
        "push %%r12\n\t"
        "push %%r13\n\t"
        "push %%r14\n\t"
        "push %%r15\n\t"
        "push %%rdi\n\t"
        "mov 0(%%rdi), %%rbx\n\t"      /* reuse gpr canaries */
        "mov 8(%%rdi), %%r12\n\t"
        "mov 16(%%rdi), %%r13\n\t"
        "mov 24(%%rdi), %%r14\n\t"
        "mov 32(%%rdi), %%r15\n\t"
        "vmovdqu 40(%%rdi), %%ymm0\n\t"
        "vmovdqu 72(%%rdi), %%ymm1\n\t"
        "vmovdqu 40(%%rdi), %%ymm2\n\t"
        "vmovdqu 72(%%rdi), %%ymm3\n\t"
        "vmovdqu 40(%%rdi), %%ymm4\n\t"
        "vmovdqu 72(%%rdi), %%ymm5\n\t"
        "vmovdqu 40(%%rdi), %%ymm6\n\t"
        "vmovdqu 72(%%rdi), %%ymm7\n\t"
        "vmovdqu 40(%%rdi), %%ymm8\n\t"
        "vmovdqu 72(%%rdi), %%ymm9\n\t"
        "vmovdqu 40(%%rdi), %%ymm10\n\t"
        "vmovdqu 72(%%rdi), %%ymm11\n\t"
        "vmovdqu 40(%%rdi), %%ymm12\n\t"
        "vmovdqu 72(%%rdi), %%ymm13\n\t"
        "vmovdqu 40(%%rdi), %%ymm14\n\t"
        "vmovdqu 72(%%rdi), %%ymm15\n\t"
        "xor %%rdi, %%rdi\n\t"
        "mov $4096, %%rsi\n\t"
        "mov $3, %%rdx\n\t"
        "mov $0x22, %%r10\n\t"
        "mov $-1, %%r8\n\t"
        "xor %%r9, %%r9\n\t"
        "mov $9, %%rax\n\t"
        "syscall\n\t"
        "movb $1, (%%rax)\n\t"
        "push %%rax\n\t"
        "mov $24, %%rax\n\t"
        "syscall\n\t"
        "pop %%rdi\n\t"
        "mov $4096, %%rsi\n\t"
        "mov $11, %%rax\n\t"
        "syscall\n\t"
        "pop %%rdi\n\t"
        "vmovdqu %%ymm0, 360(%%rdi)\n\t"
        "vmovdqu %%ymm1, 392(%%rdi)\n\t"
        "vmovdqu %%ymm2, 424(%%rdi)\n\t"
        "vmovdqu %%ymm3, 456(%%rdi)\n\t"
        "vmovdqu %%ymm4, 488(%%rdi)\n\t"
        "vmovdqu %%ymm5, 520(%%rdi)\n\t"
        "vmovdqu %%ymm6, 552(%%rdi)\n\t"
        "vmovdqu %%ymm7, 584(%%rdi)\n\t"
        "vmovdqu %%ymm8, 616(%%rdi)\n\t"
        "vmovdqu %%ymm9, 648(%%rdi)\n\t"
        "vmovdqu %%ymm10, 680(%%rdi)\n\t"
        "vmovdqu %%ymm11, 712(%%rdi)\n\t"
        "vmovdqu %%ymm12, 744(%%rdi)\n\t"
        "vmovdqu %%ymm13, 776(%%rdi)\n\t"
        "vmovdqu %%ymm14, 808(%%rdi)\n\t"
        "vmovdqu %%ymm15, 840(%%rdi)\n\t"
        "vzeroupper\n\t"
        "pop %%r15\n\t"
        "pop %%r14\n\t"
        "pop %%r13\n\t"
        "pop %%r12\n\t"
        "pop %%rbx\n\t"
        :
        : [r] "D"(r)
        : "memory", "rax", "rcx", "rdx", "rsi", "r8", "r9", "r10", "r11", "cc");
}

static int have_avx2;

static volatile int failures;
static const char *const gpr_names[5] = {"rbx", "r12", "r13", "r14", "r15"};

static void fail(int t, const char *reg, unsigned long exp, unsigned long got)
{
    __sync_fetch_and_add(&failures, 1);
    printf("REGFAIL thread=%d reg=%s expected=%#lx got=%#lx\n", t, reg, exp, got);
}

static int detect_avx2(void)
{
    unsigned int a = 0, b = 0, c = 0, d = 0;
    __asm__ __volatile__("cpuid" : "+a"(a), "=b"(b), "=c"(c), "=d"(d) : : "memory");
    if (a < 7) return 0;
    unsigned int eax7 = 7, ebx7 = 0, ecx7 = 0, edx7 = 0;
    __asm__ __volatile__("cpuid"
        : "+a"(eax7), "=b"(ebx7), "=c"(ecx7), "=d"(edx7)
        : "c"(0) : "memory");
    return (ebx7 >> 5) & 1; /* AVX2 */
}

static void round_once(int t, unsigned long seed)
{
    struct round r;
    memset(&r, 0, sizeof r);
    for (int i = 0; i < 5; i++)
        r.gpr[i] = seed + 0x1111111111111111UL * (unsigned long)(i + 1);
    r.xmm[0][0] = seed ^ 0xa5a5a5a5a5a5a5a5UL; r.xmm[0][1] = ~seed;
    r.xmm[1][0] = seed + 0x0101010101010101UL; r.xmm[1][1] = seed * 3;
    r.xmm[2][0] = seed ^ 0x5a5a5a5a5a5a5a5aUL; r.xmm[2][1] = seed >> 1;
    r.xmm[3][0] = seed + 0xf0f0f0f0f0f0f0f0UL; r.xmm[3][1] = seed | 0x8000;

    round_asm(&r);
    if (have_avx2) {
        round_asm_ymm(&r);
    }

    for (int i = 0; i < 5; i++)
        if (r.gpr[i] != seed + 0x1111111111111111UL * (unsigned long)(i + 1))
            fail(t, gpr_names[i], seed + 0x1111111111111111UL * (unsigned long)(i + 1), r.gpr[i]);
    if (have_avx2)
        for (int i = 0; i < 16; i++) {
            int pi0 = (i % 2) ? 2 : 0;
            for (int k = 0; k < 4; k++) {
                int pk = pi0 + (k / 2), h = k % 2;
                unsigned long exp = r.xmm[pk][h];
                unsigned long got = r.ymmo[i][k];
                if (exp != got) {
                    char name[10];
                    snprintf(name, sizeof name, "ymm%d%s", i, k >= 2 ? "h" : "l");
                    fail(t, name, exp, got);
                }
            }
        }
    for (int i = 0; i < 16; i++)
        for (int k = 0; k < 2; k++) {
            unsigned long exp = r.xmm[i % 4][k];
            unsigned long got = r.xmmo[i][k];
            if (exp != got) {
                char name[8];
                snprintf(name, sizeof name, "xmm%d", i);
                fail(t, name, exp, got);
            }
        }
}

static void *worker(void *arg)
{
    int t = (int)(long)arg;
    unsigned long seed = 0x1000 + (unsigned long)t * 0x1010;
    for (int i = 0; i < ITERS && !failures; i++)
        round_once(t, seed + (unsigned long)i);
    return NULL;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    have_avx2 = detect_avx2();
    printf("REGS_CANARY avx2=%d ymm_checked=%d\n", have_avx2, have_avx2);
    pthread_t th[NTHREADS];
    for (int i = 0; i < NTHREADS; i++) {
        if (pthread_create(&th[i], NULL, worker, (void *)(long)i) != 0) {
            printf("REGFAIL pthread_create thread=%d\n", i);
            failures++;
        }
    }
    for (int i = 0; i < NTHREADS; i++)
        pthread_join(th[i], NULL);
    if (failures == 0)
        printf("REGS_CANARY_OK\n");
    printf("REGS_DONE failures=%d\n", failures);
    return failures ? 1 : 0;
}
