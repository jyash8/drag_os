/* LTP-derived credentials & security probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   getuid01/geteuid01/getgid01/getegid01  basic identity queries
 *   getresuid01/getresgid01                real/effective/saved id queries
 *   getgroups01/setgroups01                supplementary group list & EPERM
 *   setuid01/setgid01/setreuid01/setregid01/setresuid01/setresgid01
 *                                          privilege transitions & EPERM drop
 *   umask01                                umask return/mask & fork inheritance
 *   sysinfo01/uname01                      basic system metadata validity
 *   getrandom01/getrandom02                SYS_getrandom bytes & invalid flags
 *   prctl06/seccomp01                      no_new_privs & seccomp mode probe
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <grp.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <stdint.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/utsname.h>

static void test_identity_queries(void)
{
    uid_t uid = getuid();
    uid_t euid = geteuid();
    gid_t gid = getgid();
    gid_t egid = getegid();
    uid_t ruid = (uid_t)-1, reuid = (uid_t)-1, suid = (uid_t)-1;
    gid_t rgid = (gid_t)-1, regid = (gid_t)-1, sgid = (gid_t)-1;
    int ok;

    errno = 0;
    ok = getresuid(&ruid, &reuid, &suid) == 0 &&
         ruid == uid && reuid == euid;
    ltp_check("CRED_GETRESUID_MATCH", ok);

    errno = 0;
    ok = getresgid(&rgid, &regid, &sgid) == 0 &&
         rgid == gid && regid == egid;
    ltp_check("CRED_GETRESGID_MATCH", ok);

    errno = 0;
    ok = getresuid(NULL, NULL, NULL) == 0 &&
         getresgid(NULL, NULL, NULL) == 0;
    ltp_check("CRED_GETRESID_NULL_PTR", ok);
}

static void test_groups(void)
{
    int n;
    gid_t probe;
    pid_t pid;
    int sig = 0;
    int rc;

    errno = 0;
    n = getgroups(0, NULL);
    ltp_check("CRED_GETGROUPS_COUNT", n >= 0);

    errno = 0;
    ltp_check("CRED_GETGROUPS_NEG_EINVAL",
              getgroups(-1, &probe) == -1 && errno == EINVAL);

    if (geteuid() != 0)
        return;

    pid = fork();
    if (pid == 0) {
        gid_t set[2] = { 100, 200 };
        gid_t got[4] = { 0, 0, 0, 0 };
        gid_t one = 999;
        int c;

        if (setgroups(2, set) != 0)
            _exit(1);
        c = getgroups(4, got);
        if (c != 2 || got[0] != 100 || got[1] != 200)
            _exit(2);
        /* size < count still returns full count (Linux semantics) */
        c = getgroups(1, got);
        if (c != 2 || got[0] != 100)
            _exit(3);
        if (setgroups(0, NULL) != 0)
            _exit(4);
        if (getgroups(0, NULL) != 0)
            _exit(5);
        /* drop privilege and confirm setgroups is denied with EPERM */
        if (setuid(1000) != 0)
            _exit(6);
        errno = 0;
        if (setgroups(1, &one) != -1 || errno != EPERM)
            _exit(7);
        _exit(0);
    }
    rc = ltp_wait_child(pid, &sig);
    ltp_check("CRED_SETGROUPS_AND_EPERM", rc == 0);
}

static void test_id_transitions(void)
{
    pid_t pid;
    int sig = 0;
    int rc;

    if (geteuid() != 0)
        return;

    pid = fork();
    if (pid == 0) {
        uid_t r, e, s;
        gid_t gr, ge, gs;

        /* setresuid / setreuid while keeping real/saved root */
        if (setresuid((uid_t)-1, 1000, 2000) != 0)
            _exit(1);
        if (getresuid(&r, &e, &s) != 0 || r != 0 || e != 1000 || s != 2000)
            _exit(2);
        if (setreuid(0, 0) != 0)
            _exit(3);
        if (getresuid(&r, &e, &s) != 0 || r != 0 || e != 0 || s != 2000)
            _exit(4);

        /* setresgid / setregid while keeping real/saved root */
        if (setresgid((gid_t)-1, 1000, 2000) != 0)
            _exit(5);
        if (getresgid(&gr, &ge, &gs) != 0 || gr != 0 || ge != 1000 || gs != 2000)
            _exit(6);
        if (setregid(0, 0) != 0)
            _exit(7);
        if (getresgid(&gr, &ge, &gs) != 0 || gr != 0 || ge != 0 || gs != 2000)
            _exit(8);

        /* permanent gid drop -> setgid(0) fails EPERM */
        if (setgid(1000) != 0)
            _exit(9);
        if (getresgid(&gr, &ge, &gs) != 0 || gr != 1000 || ge != 1000 || gs != 1000)
            _exit(10);
        errno = 0;
        if (setgid(0) != -1 || errno != EPERM)
            _exit(11);

        /* permanent uid drop -> setuid(0) and setresuid(0, -1, -1) fail EPERM */
        if (setuid(1000) != 0)
            _exit(12);
        if (getresuid(&r, &e, &s) != 0 || r != 1000 || e != 1000 || s != 1000)
            _exit(13);
        errno = 0;
        if (setuid(0) != -1 || errno != EPERM)
            _exit(14);
        errno = 0;
        if (setresuid(0, (uid_t)-1, (uid_t)-1) != -1 || errno != EPERM)
            _exit(15);

        _exit(0);
    }
    rc = ltp_wait_child(pid, &sig);
    ltp_check("CRED_ID_TRANSITIONS_DROP_EPERM", rc == 0);
}

static void test_umask_fork(void)
{
    mode_t orig = umask(0027);
    pid_t pid;
    int sig = 0;
    int ok;

    ok = umask(0027) == 0027;
    ltp_check("CRED_UMASK_RETURN_PREV", ok);

    pid = fork();
    if (pid == 0) {
        mode_t inherited = umask(0077);
        _exit(inherited == 0027 ? 0 : 1);
    }
    ok = ltp_wait_child(pid, &sig) == 0 && umask(01755) == 0027;
    ltp_check("CRED_UMASK_FORK_INHERIT", ok);

    ok = umask(orig) == 0755;
    ltp_check("CRED_UMASK_MASK_0777", ok);
}

static void test_sysinfo_uname(void)
{
    struct sysinfo si;
    struct utsname u;
    int ok;

    memset(&si, 0, sizeof(si));
    errno = 0;
    ok = sysinfo(&si) == 0 &&
         si.totalram > 0 &&
         si.mem_unit > 0 &&
         si.procs >= 1 &&
         si.uptime >= 0;
    ltp_check("CRED_SYSINFO_VALID", ok);

    memset(&u, 0, sizeof(u));
    errno = 0;
    ok = uname(&u) == 0 &&
         u.sysname[0] != '\0' &&
         u.release[0] != '\0' &&
         u.machine[0] != '\0';
    ltp_check("CRED_UNAME_VALID", ok);
}

static void test_getrandom(void)
{
    uint8_t buf[32];
    long r;
    int nonzero = 0;
    size_t i;

    memset(buf, 0, sizeof(buf));
    errno = 0;
    r = syscall(SYS_getrandom, buf, sizeof(buf), 0);
    for (i = 0; i < sizeof(buf); i++) {
        if (buf[i] != 0)
            nonzero = 1;
    }
    ltp_check("CRED_GETRANDOM_NONZERO", r == (long)sizeof(buf) && nonzero);

    errno = 0;
    r = syscall(SYS_getrandom, buf, 0, 0);
    ltp_check("CRED_GETRANDOM_ZERO_LEN", r == 0);

    errno = 0;
    r = syscall(SYS_getrandom, buf, 16, 0x8000u);
    ltp_check("CRED_GETRANDOM_BAD_FLAGS_EINVAL", r == -1 && errno == EINVAL);
}

static void test_seccomp_probe(void)
{
    int mode;
    int nnp;
    pid_t pid;
    int sig = 0;
    int rc;

    errno = 0;
    mode = prctl(PR_GET_SECCOMP, 0, 0, 0, 0);
    ltp_check("CRED_SECCOMP_INITIAL_OFF", mode == 0);

    errno = 0;
    nnp = prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0);
    ltp_check("CRED_NO_NEW_PRIVS_INITIAL", nnp == 0);

    pid = fork();
    if (pid == 0) {
        struct sock_filter insns[] = {
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog prog = {
            .len = (unsigned short)(sizeof(insns) / sizeof(insns[0])),
            .filter = insns,
        };

        if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0)
            _exit(1);
        if (prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1)
            _exit(2);
        if (prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog, 0, 0) != 0)
            _exit(3);
        if (prctl(PR_GET_SECCOMP, 0, 0, 0, 0) != 2)
            _exit(4);
        _exit(0);
    }
    rc = ltp_wait_child(pid, &sig);
    ltp_check("CRED_SECCOMP_FILTER_MODE", rc == 0);
}

int main(void)
{
    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    test_identity_queries();
    test_groups();
    test_id_transitions();
    test_umask_fork();
    test_sysinfo_uname();
    test_getrandom();
    test_seccomp_probe();

    return ltp_done();
}
