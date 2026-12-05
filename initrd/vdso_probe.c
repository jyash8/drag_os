/* vdso_probe: AT_SYSINFO_EHDR present, clock_gettime monotonicity
 * under the vDSO fast path, realtime sanity, gettimeofday. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);

    unsigned long ehdr = getauxval(AT_SYSINFO_EHDR);
    if (ehdr == 0) {
        printf("VDSO_FAIL: AT_SYSINFO_EHDR is 0\n");
        return 1;
    }
    printf("VDSO_EHDR=%#lx\n", ehdr);

    struct timespec prev, now;
    if (clock_gettime(CLOCK_MONOTONIC, &prev) != 0) {
        printf("VDSO_FAIL: mono clock_gettime errno=%d\n", errno);
        return 1;
    }
    struct timespec start = prev;
    for (int i = 0; i < 200000; i++) {
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
            printf("VDSO_FAIL: mono iter %d errno=%d\n", i, errno);
            return 1;
        }
        if (now.tv_sec < prev.tv_sec ||
            (now.tv_sec == prev.tv_sec && now.tv_nsec < prev.tv_nsec)) {
            printf("VDSO_FAIL: not monotonic at %d: %ld.%09ld -> %ld.%09ld\n",
                   i, (long)prev.tv_sec, prev.tv_nsec,
                   (long)now.tv_sec, now.tv_nsec);
            return 1;
        }
        prev = now;
    }
    long long elapsed_ms =
        (long long)(now.tv_sec - start.tv_sec) * 1000 +
        (now.tv_nsec - start.tv_nsec) / 1000000;
    printf("VDSO_MONO_OK elapsed_ms=%lld\n", elapsed_ms);

    /* Speed sanity: glibc clock_gettime (vdso if honored) vs raw
     * syscall(SYS_clock_gettime) back-to-back. Report both; vdso
     * path should be much faster than the trap path. */
    {
        struct timespec a, b;
        clock_gettime(CLOCK_MONOTONIC, &a);
        for (int i = 0; i < 200000; i++)
            clock_gettime(CLOCK_MONOTONIC, &b);
        clock_gettime(CLOCK_MONOTONIC, &b);
        long long vdso_ms = (long long)(b.tv_sec - a.tv_sec) * 1000 +
                            (b.tv_nsec - a.tv_nsec) / 1000000;
        clock_gettime(CLOCK_MONOTONIC, &a);
        for (int i = 0; i < 200000; i++)
            syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &b);
        clock_gettime(CLOCK_MONOTONIC, &b);
        long long raw_ms = (long long)(b.tv_sec - a.tv_sec) * 1000 +
                           (b.tv_nsec - a.tv_nsec) / 1000000;
        printf("VDSO_SPEED glibc_ms=%lld raw_syscall_ms=%lld AT_SYSINFO=%#lx\n",
               vdso_ms, raw_ms, getauxval(AT_SYSINFO));

        /* Direct vdso call via AT_SYSINFO pointer. */
        typedef int (*vdso_cgt_t)(int, struct timespec *);
        vdso_cgt_t direct = (vdso_cgt_t)getauxval(AT_SYSINFO);
        struct timespec dts;
        int drc = direct(CLOCK_MONOTONIC, &dts);
        clock_gettime(CLOCK_MONOTONIC, &a);
        for (int i = 0; i < 200000; i++)
            direct(CLOCK_MONOTONIC, &dts);
        clock_gettime(CLOCK_MONOTONIC, &b);
        long long direct_ms = (long long)(b.tv_sec - a.tv_sec) * 1000 +
                              (b.tv_nsec - a.tv_nsec) / 1000000;
        printf("VDSO_DIRECT rc=%d sec=%lld direct_ms=%lld\n", drc,
               (long long)dts.tv_sec, direct_ms);
        if (drc != 0) {
            printf("VDSO_FAIL direct clock_gettime rc=%d\n", drc);
            return 1;
        }
        if (direct_ms * 4 >= raw_ms) {
            printf("VDSO_FAIL vdso fast path not engaged: direct_ms=%lld raw_ms=%lld\n",
                   direct_ms, raw_ms);
            return 1;
        }
    }

    struct timespec rt;
    if (clock_gettime(CLOCK_REALTIME, &rt) != 0 || rt.tv_sec < 1000000000) {
        printf("VDSO_FAIL: realtime sec=%lld\n", (long long)rt.tv_sec);
        return 1;
    }
    struct timeval tv;
    if (gettimeofday(&tv, NULL) != 0 || tv.tv_sec < 1000000000) {
        printf("VDSO_FAIL: gettimeofday sec=%lld\n", (long long)tv.tv_sec);
        return 1;
    }
    /* vdso realtime and gettimeofday must roughly agree (<2s apart). */
    long long d = (long long)rt.tv_sec - (long long)tv.tv_sec;
    if (d < -2 || d > 2) {
        printf("VDSO_FAIL: rt/gettimeofday disagree by %lld s\n", d);
        return 1;
    }
    printf("VDSO_PASS\n");
    return 0;
}
