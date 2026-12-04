/* getcpu_probe.c — getcpu(2) syscall probe (syscall 309).
 *
 * Invokes getcpu(&cpu, &node, NULL) and asserts:
 *   - the syscall returns 0
 *   - the reported cpu is a valid index: 0 <= cpu < MAX_CPUS (4)
 *   - node == 0 (single-node kernel)
 *
 * The kernel is SMP (-smp 2) with no per-thread affinity, so cpu need not be
 * 0 on every run; only the range check is required.
 *
 * Prints GETCPU_PASS on success, GETCPU_FAIL:<reason> on failure.
 * Exit code 0 on success, 1 on failure.
 */
#include <stdio.h>
#include <unistd.h>

long syscall(long n, ...);

#define MAX_CPUS 4

int main(void) {
    unsigned int cpu = 0xFFFFFFFFu;
    unsigned int node = 0xFFFFFFFFu;

    long rc = syscall(309, &cpu, &node, NULL);
    if (rc != 0) {
        printf("GETCPU_FAIL:syscall returned %ld\n", rc);
        return 1;
    }

    if (cpu >= MAX_CPUS) {
        printf("GETCPU_FAIL:cpu=%u out of range [0,%u)\n", cpu, MAX_CPUS);
        return 1;
    }

    if (node != 0) {
        printf("GETCPU_FAIL:node=%u want=0\n", node);
        return 1;
    }

    printf("GETCPU_PASS:cpu=%u node=0\n", cpu);
    return 0;
}
