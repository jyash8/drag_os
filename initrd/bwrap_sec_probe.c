/* bwrap_sec_probe: does bwrap --seccomp FD work in this guest?
 * glycin sandboxes its image loader exactly this way; if the fd path fails,
 * glycin concludes bwrap is unavailable and falls back to an in-process
 * seccomp filter that kills the host app on memfd_create.
 * Variants, one factor apart:
 *   A: bwrap --unshare-all ... --seccomp FD /usr/bin/true  (glycin's call)
 *   B: bwrap --unshare-all ... /usr/bin/true                (control)
 *   C: bwrap ... --seccomp FD /usr/bin/true                 (no unshare-all) */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <errno.h>
#include <sys/wait.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <sys/prctl.h>
#include <sched.h>

static int bpf_fd(void) {
    /* One-instruction allow-all filter: proves the fd path, not the policy. */
    struct sock_filter insn = BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
    int fd = open("/tmp/bwrap-sec.bpf", O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0) return -1;
    if (write(fd, &insn, sizeof insn) != (ssize_t)sizeof insn) { close(fd); return -1; }
    lseek(fd, 0, SEEK_SET);
    return fd;
}

static int run(const char *label, int with_seccomp, int unshare_all, int secfd) {
    int errp[2];
    if (pipe(errp) != 0) { printf("BWSEC %s pipe_fail\n", label); return -1; }
    pid_t pid = fork();
    if (pid == 0) {
        close(errp[0]);
        dup2(errp[1], 2);
        close(errp[1]);
        char fdbuf[16];
        snprintf(fdbuf, sizeof fdbuf, "%d", secfd);
        if (secfd >= 0) fcntl(secfd, F_SETFD, 0);
        if (with_seccomp && unshare_all)
            execl("/usr/bin/bwrap", "bwrap", "--unshare-all", "--die-with-parent",
                  "--chdir", "/", "--ro-bind", "/", "/", "--dev", "/dev",
                  "--clearenv", "--seccomp", fdbuf, "/bin/true", (char *)0);
        else if (with_seccomp)
            execl("/usr/bin/bwrap", "bwrap",
                  "--chdir", "/", "--ro-bind", "/", "/", "--dev", "/dev",
                  "--clearenv", "--seccomp", fdbuf, "/bin/true", (char *)0);
        else
            execl("/usr/bin/bwrap", "bwrap", "--unshare-all", "--die-with-parent",
                  "--chdir", "/", "--ro-bind", "/", "/", "--dev", "/dev",
                  "--clearenv", "/bin/true", (char *)0);
        _exit(127);
    }
    close(errp[1]);
    int st = 0;
    waitpid(pid, &st, 0);
    char buf[513];
    ssize_t n = read(errp[0], buf, sizeof buf - 1);
    close(errp[0]);
    if (n < 0) n = 0;
    buf[n] = 0;
    int code = WIFEXITED(st) ? WEXITSTATUS(st) : 128 + (WIFSIGNALED(st) ? WTERMSIG(st) : 0);
    printf("BWSEC %s exited=%d code=%d signaled=%d sig=%d stderr=[%s]\n",
           label, WIFEXITED(st), WIFEXITED(st) ? WEXITSTATUS(st) : -1,
           WIFSIGNALED(st), WIFSIGNALED(st) ? WTERMSIG(st) : 0, buf);
    return code;
}

int main(void) {
    int s = open("/dev/ttyS0", O_WRONLY);
    if (s >= 0) { dup2(s, 1); dup2(s, 2); }
    int fd = bpf_fd();
    printf("BWSEC bpf_fd=%d\n", fd);
    /* D: the same allow-all filter through prctl directly, no bwrap. */
    {
        struct sock_filter insn = BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
        struct sock_fprog prog = { .len = 1, .filter = &insn };
        errno = 0;
        long r = prctl(PR_SET_SECCOMP, 2 /* FILTER */, &prog, 0, 0);
        printf("BWSEC D_prctl ret=%ld errno=%d\n", r, errno);
    }
    /* E: unshare a mount namespace first (bwrap's flow), then prctl. */
    {
        errno = 0;
        int u = unshare(CLONE_NEWNS);
        printf("BWSEC E_unshare ret=%d errno=%d\n", u, errno);
        struct sock_filter insn = BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
        struct sock_fprog prog = { .len = 1, .filter = &insn };
        errno = 0;
        long r = prctl(PR_SET_SECCOMP, 2, &prog, 0, 0);
        printf("BWSEC E_prctl_after_unshare ret=%ld errno=%d\n", r, errno);
    }
    int a = run("A_seccomp_unshare", 1, 1, fd);
    int b = run("B_control", 0, 1, fd);
    int c = run("C_seccomp_nounshare", 1, 0, fd);
    printf("BWSEC_RESULT A=%d B=%d C=%d\n", a, b, c);
    printf("BWSEC_DONE\n");
    return 0;
}
