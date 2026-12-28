/* swap_probe: verify swapon/swapoff, MADV_PAGEOUT, swap-in, and sysinfo. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;
static void fail(const char *step) {
    printf("SWAP_FAIL %s errno=%d\n", step, errno);
    fflush(stdout);
    failures++;
}

int main(void) {
    struct sysinfo si;
    memset(&si, 0, sizeof(si));
    if (syscall(SYS_sysinfo, &si) != 0) { fail("sysinfo0"); }
    printf("SWAP_BEFORE total=%llu free=%llu\n",
           (unsigned long long)si.totalswap,
           (unsigned long long)si.freeswap);
    fflush(stdout);

    if (syscall(SYS_swapon, "/swap.img", 0) != 0) { fail("swapon"); }
    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    printf("SWAP_ON total=%llu free=%llu\n",
           (unsigned long long)si.totalswap,
           (unsigned long long)si.freeswap);
    fflush(stdout);
    if (si.totalswap == 0) fail("swap_total_zero");
    if (si.freeswap != si.totalswap) fail("swap_free_not_equal");
    unsigned long long total_swap = si.totalswap;

    size_t len = 4 * 1024 * 1024;
    void *p = mmap((void *)0x200001000ULL, len, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (p == MAP_FAILED) { fail("mmap"); return 1; }
    unsigned char *b = (unsigned char *)p;
    for (size_t off = 0; off < len; off += 4096) {
        b[off] = (unsigned char)(0x5a ^ ((off >> 12) & 0xff));
        b[off + 1] = (unsigned char)((off >> 12) & 0xff);
    }
    if (madvise(p, len, 21 /* MADV_PAGEOUT */) != 0) { fail("madvise_pageout"); }
    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    printf("SWAP_AFTER_PAGEOUT total=%llu free=%llu\n",
           (unsigned long long)si.totalswap,
           (unsigned long long)si.freeswap);
    fflush(stdout);
    if (si.freeswap >= total_swap) fail("no_pages_swapped");

    /* Fork while pages are swapped out: child slots must be duplicated. */
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork");
    } else if (pid == 0) {
        int cbad = 0;
        for (size_t off = 0; off < len; off += 4096) {
            unsigned char want0 = (unsigned char)(0x5a ^ ((off >> 12) & 0xff));
            unsigned char want1 = (unsigned char)((off >> 12) & 0xff);
            if (b[off] != want0 || b[off + 1] != want1) cbad++;
        }
        _exit(cbad ? 1 : 0);
    } else {
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            fail("fork_child_read");
        } else {
            printf("SWAP_FORK_OK\n");
            fflush(stdout);
        }
    }

    int bad = 0;
    for (size_t off = 0; off < len; off += 4096) {
        unsigned char want0 = (unsigned char)(0x5a ^ ((off >> 12) & 0xff));
        unsigned char want1 = (unsigned char)((off >> 12) & 0xff);
        if (b[off] != want0 || b[off + 1] != want1) {
            bad++;
        }
    }
    if (bad) {
        printf("SWAP_FAIL data_mismatch bad=%d\n", bad);
        failures++;
    } else {
        printf("SWAP_DATA_OK\n");
    }
    fflush(stdout);

    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    printf("SWAP_AFTER_READ total=%llu free=%llu\n",
           (unsigned long long)si.totalswap,
           (unsigned long long)si.freeswap);
    fflush(stdout);
    if (si.freeswap != total_swap) fail("swap_slots_not_freed");

    munmap(p, len);

    /* Munmap with swapped pages must release their slots. */
    size_t len2 = 1 * 1024 * 1024;
    void *q = mmap((void *)0x200001000ULL, len2, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (q == MAP_FAILED) { fail("mmap2"); return 1; }
    for (size_t off = 0; off < len2; off += 4096) ((unsigned char *)q)[off] = 0x33;
    if (madvise(q, len2, 21) != 0) fail("madvise2");
    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    if (si.freeswap >= total_swap) fail("no_swap_for_unmap");
    munmap(q, len2);
    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    printf("SWAP_UNMAP_FREE free=%llu\n", (unsigned long long)si.freeswap);
    fflush(stdout);
    if (si.freeswap != total_swap) fail("unmap_slots_not_freed");
    if (syscall(SYS_swapoff, "/swap.img") != 0) { fail("swapoff"); }
    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    printf("SWAP_OFF total=%llu free=%llu\n",
           (unsigned long long)si.totalswap,
           (unsigned long long)si.freeswap);
    fflush(stdout);
    if (si.totalswap != 0) fail("swapoff_total_nonzero");

    printf("SWAP_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
