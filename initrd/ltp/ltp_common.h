/* Shared scaffolding for the LTP-derived probes (initrd/ltp_*.c).
 *
 * These probes are ORIGINAL programs: they model the semantics of the
 * named LTP tests without copying LTP code (LTP is GPLv2; see
 * artifacts/ltp-port/REPORT.md for the reference list and licensing note).
 *
 * Output discipline: every probe writes to /dev/ttyS0 when it exists so
 * the test harness can read the result over COM1 (AGENTS.md section 0a).
 *
 * Line protocol:
 *   LTP_OK <check>            check passed
 *   LTP_FAIL name=<check> errno=<e>   check failed (errno of the call
 *                                    under test; callers set errno = 0
 *                                    immediately before that call)
 *   LTP_DONE failures=<n>     final tally
 *   LTP_RC=<n>                process exit code (0 iff no failures)
 */
#ifndef LTP_COMMON_H
#define LTP_COMMON_H

#include <stdio.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>

static int ltp_failures;

#if defined(__GNUC__)
#define LTP_UNUSED __attribute__((unused))
#else
#define LTP_UNUSED
#endif

static void ltp_serial(void)
{
    int fd = open("/dev/ttyS0", O_WRONLY);

    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
}

static void ltp_check(const char *name, int ok)
{
    if (ok) {
        printf("LTP_OK %s\n", name);
    } else {
        printf("LTP_FAIL name=%s errno=%d\n", name, errno);
        ltp_failures++;
    }
    fflush(stdout);
}

/* Wait for a child. Returns its exit code, or -1 when it died from a
 * signal (that signal is stored in *sig) or the wait itself failed.
 * *sig is always initialised (0 = clean exit). */
static int LTP_UNUSED ltp_wait_child(pid_t pid, int *sig)
{
    int st = 0;

    *sig = 0;
    if (pid <= 0 || waitpid(pid, &st, 0) != pid)
        return -1;
    if (WIFSIGNALED(st)) {
        *sig = WTERMSIG(st);
        return -1;
    }
    return WIFEXITED(st) ? WEXITSTATUS(st) : -2;
}

static int ltp_done(void)
{
    printf("LTP_DONE failures=%d\n", ltp_failures);
    printf("LTP_RC=%d\n", ltp_failures ? 1 : 0);
    fflush(stdout);
    return ltp_failures ? 1 : 0;
}

#endif /* LTP_COMMON_H */
