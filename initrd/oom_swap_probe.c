/* oom_swap_probe: prove allocation-failure reclaim swaps anonymous pages
 * before the OOM killer is needed, and prove child teardown frees slots. */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;
static void fail(const char *step) {
    printf("OOM_SWAP_FAIL %s errno=%d\n", step, errno);
    fflush(stdout);
    failures++;
}

int main(void) {
    struct sysinfo si;
    if (syscall(SYS_swapon, "/swap.img", 0) != 0) {
        fail("swapon");
        return 1;
    }
    memset(&si, 0, sizeof(si));
    syscall(SYS_sysinfo, &si);
    unsigned long long total = si.totalswap;
    printf("OOM_SWAP_ON total=%llu free=%llu ram_free=%llu\n",
           total, (unsigned long long)si.freeswap,
           (unsigned long long)si.freeram);
    fflush(stdout);
    if (total == 0) fail("total_zero");

    pid_t pid = fork();
    if (pid < 0) {
        fail("fork");
        return 1;
    }
    if (pid == 0) {
        // Let the parent run its polling loop and break its COW pages
        // while RAM is still free.
        usleep(200000);
        const size_t chunk = 4 * 1024 * 1024;
        for (;;) {
            void *m = mmap(NULL, chunk, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (m == MAP_FAILED) {
                printf("OOM_SWAP_CHILD_ENOMEM errno=%d\n", errno);
                fflush(stdout);
                _exit(2);
            }
            volatile unsigned char *b = (volatile unsigned char *)m;
            for (size_t off = 0; off < chunk; off += 4096) {
                b[off] = 1;
                if ((off & (256 * 4096 - 1)) == 0) usleep(1000);
            }
            usleep(1000);
        }
    }

    int saw_used = 0;
    int child_gone = 0;
    unsigned long long used_free = 0;
    for (int i = 0; i < 60000; i++) {
        memset(&si, 0, sizeof(si));
        syscall(SYS_sysinfo, &si);
        if (si.freeswap < total) {
            saw_used = 1;
            used_free = si.freeswap;
            break;
        }
        int st = 0;
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid) {
            child_gone = 1;
            printf("OOM_SWAP_CHILD_EXITED status=%d\n", st);
            fflush(stdout);
            break;
        }
        usleep(500);
    }
    if (!saw_used) {
        fail(child_gone ? "child_exited_without_swap" : "timed_out_waiting_swap");
        if (!child_gone) {
            kill(pid, SIGKILL);
            waitpid(pid, NULL, 0);
        }
    } else {
        dprintf(1, "OOM_SWAP_USED free=%llu total=%llu\n", used_free, total);
        // Let the child continue until the swap is exhausted and the OOM
        // killer ends it (the child must not merely return ENOMEM).
        int st = 0;
        pid_t r = 0;
        for (int i = 0; i < 60000; i++) {
            r = waitpid(pid, &st, WNOHANG);
            if (r == pid) break;
            usleep(500);
        }
        if (r != pid) {
            fail("child_not_killed_after_swap_full");
            kill(pid, SIGKILL);
            waitpid(pid, &st, 0);
        } else if (!WIFSIGNALED(st)) {
            printf("OOM_SWAP_FAIL child_exit_without_signal status=%d\n", st);
            fflush(stdout);
            failures++;
        } else {
            printf("OOM_SWAP_KILLED sig=%d\n", WTERMSIG(st));
            fflush(stdout);
        }
        for (int i = 0; i < 1000; i++) {
            memset(&si, 0, sizeof(si));
            syscall(SYS_sysinfo, &si);
            if (si.freeswap == total) break;
            usleep(1000);
        }
        printf("OOM_SWAP_FREED free=%llu total=%llu\n",
               (unsigned long long)si.freeswap, total);
        fflush(stdout);
        if (si.freeswap != total) fail("slots_leaked_after_kill");
    }

    if (syscall(SYS_swapoff, "/swap.img", 0) != 0) fail("swapoff");
    printf("OOM_SWAP_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
