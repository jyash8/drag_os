#define _GNU_SOURCE
/* reboot_magic_probe: verify reboot(2) magic validation WITHOUT ever
 * asking for a real restart or power-off.
 *
 * Case 1: wrong magic1 + valid magic2 + CMD_RESTART -> EINVAL, guest alive.
 * Case 2: valid magic1 + wrong magic2 + CMD_RESTART -> EINVAL, guest alive.
 *
 * The optional --cad-positive case uses valid magics with CMD_CAD_OFF, a
 * command that by definition does not reboot, to prove the kernel is not
 * merely rejecting every call. The final line is always
 * REBOOT_MAGIC_PROBE_DONE. */
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <sys/syscall.h>

#define REBOOT_MAGIC1      0xfee1deadUL
#define REBOOT_MAGIC2      0x28121969UL
#define REBOOT_CMD_RESTART 0x01234567UL
#define REBOOT_CMD_CAD_OFF 0x00000000UL

static int fails;

static void run_case(const char *name, unsigned long m1, unsigned long m2,
                     unsigned long cmd, int expect_errno) {
    errno = 0;
    long r = syscall(SYS_reboot, m1, m2, cmd, 0UL);
    int e = errno;
    int ok = (expect_errno == 0) ? (r == 0) : (r == -1 && e == expect_errno);
    const char *verdict;
    if (ok)
        verdict = "PASS";
    else if (r == -1 && e == EPERM && expect_errno != EPERM)
        verdict = "SKIP_EPERM"; /* non-root: CAP_SYS_BOOT is checked first */
    else
        verdict = "FAIL";
    printf("REBOOT_MAGIC %s magic1=0x%lx magic2=0x%lx cmd=0x%lx ret=%ld errno=%d (%s) expected_errno=%d %s\n",
           name, m1, m2, cmd, r, e, strerror(e), expect_errno, verdict);
    fflush(stdout);
    if (strcmp(verdict, "FAIL") == 0)
        fails++;
}

int main(int argc, char **argv) {
    printf("REBOOT_MAGIC_PROBE start pid=%d uid=%d euid=%d\n",
           (int)getpid(), (int)getuid(), (int)geteuid());
    fflush(stdout);

    /* Wrong magic1: must never reboot. */
    run_case("bad_magic1", 0xdeadbeefUL, REBOOT_MAGIC2, REBOOT_CMD_RESTART, EINVAL);
    /* Valid magic1, wrong magic2: must never reboot. */
    run_case("bad_magic2", REBOOT_MAGIC1, 0xdeadbeefUL, REBOOT_CMD_RESTART, EINVAL);

    /* Optional positive control; CAD_OFF never reboots. */
    if (argc > 1 && strcmp(argv[1], "--cad-positive") == 0)
        run_case("cad_off_positive", REBOOT_MAGIC1, REBOOT_MAGIC2,
                 REBOOT_CMD_CAD_OFF, 0);

    printf("REBOOT_MAGIC_PROBE_ALIVE pid=%d\n", (int)getpid());
    printf("REBOOT_MAGIC_PROBE_DONE fails=%d\n", fails);
    fflush(stdout);
    return fails ? 1 : 0;
}
