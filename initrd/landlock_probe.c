/* landlock_probe: verify Landlock ABI v1 syscall surface and VFS
 * enforcement end-to-end: version query, argument validation errno
 * mapping, ruleset fds, path-beneath rules, the no_new_privs gate on
 * restrict_self, EACCES denial of open/create/unlink/mkdir/rmdir/rename
 * outside the granted subtree, access inside the granted subtree, and
 * fork inheritance of the restricted domain.
 *
 * Output lines: LL_PASS <name> / LL_FAIL <name>, LL_DONE failures=N,
 * exit code 0 iff all checks pass. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

/* ── Linux UAPI (<linux/landlock.h>, ABI v1) local copies ───────────── */
#define LL_CREATE_RULESET_VERSION (1U << 0)
#define LL_RULE_PATH_BENEATH 1U
#define LL_ACCESS_FS_EXECUTE (1ULL << 0)
#define LL_ACCESS_FS_WRITE_FILE (1ULL << 1)
#define LL_ACCESS_FS_READ_FILE (1ULL << 2)
#define LL_ACCESS_FS_READ_DIR (1ULL << 3)
#define LL_ACCESS_FS_REMOVE_DIR (1ULL << 4)
#define LL_ACCESS_FS_REMOVE_FILE (1ULL << 5)
#define LL_ACCESS_FS_MAKE_DIR (1ULL << 7)
#define LL_ACCESS_FS_MAKE_REG (1ULL << 8)
#define LL_ABI_V1 1

struct ll_ruleset_attr {
    unsigned long long handled_access_fs;
};

struct ll_path_beneath_attr {
    unsigned long long allowed_access;
    int parent_fd;
} __attribute__((packed));

static int ll_create_ruleset(const struct ll_ruleset_attr *attr, size_t size,
                             unsigned int flags) {
    return (int)syscall(444, attr, size, flags);
}

static int ll_add_rule(int ruleset_fd, unsigned int rule_type,
                       const void *rule_attr, unsigned int flags) {
    return (int)syscall(445, ruleset_fd, rule_type, rule_attr, flags);
}

static int ll_restrict_self(int ruleset_fd, unsigned int flags) {
    return (int)syscall(446, ruleset_fd, flags);
}

/* ── harness ────────────────────────────────────────────────────────── */
static int fail = 0;

static void check(int cond, const char *name) {
    if (cond) {
        printf("LL_PASS %s\n", name);
    } else {
        printf("LL_FAIL %s\n", name);
        fail++;
    }
}

#define LL_ALLOW_DIR "/tmp/ll_allow"
#define LL_DENY_DIR "/tmp/ll_deny"
#define LL_ALLOW_FILE LL_ALLOW_DIR "/file.txt"
#define LL_DENY_FILE LL_DENY_DIR "/secret.txt"

static int write_file(const char *path, const char *data) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return -1;
    ssize_t n = write(fd, data, strlen(data));
    close(fd);
    return n < 0 ? -1 : 0;
}

static int cleanup_tree(void) {
    /* Best effort: repeated probe runs must start from a clean slate. */
    unlink(LL_ALLOW_DIR "/created.txt");
    unlink(LL_ALLOW_DIR "/file.txt");
    unlink(LL_ALLOW_DIR "/rn_src.txt");
    unlink(LL_ALLOW_DIR "/subdir");
    unlink(LL_DENY_FILE);
    unlink(LL_DENY_DIR "/rn_dst.txt");
    rmdir(LL_DENY_DIR "/sub");
    rmdir(LL_DENY_DIR "/newdir");
    rmdir(LL_ALLOW_DIR "/subdir");
    rmdir(LL_ALLOW_DIR);
    rmdir(LL_DENY_DIR);
    return 0;
}

int main(void) {
    struct ll_ruleset_attr rs_attr;
    struct ll_path_beneath_attr pb_attr;
    long ret;

    cleanup_tree();

    /* ── 1. ABI version query ─────────────────────────────────────── */
    errno = 0;
    ret = ll_create_ruleset(NULL, 0, LL_CREATE_RULESET_VERSION);
    check(ret >= 1 && errno == 0, "LL_ABI_VERSION");

    /* Version query with non-zero attr/size is EINVAL. */
    errno = 0;
    ret = ll_create_ruleset((void *)&rs_attr, 0, LL_CREATE_RULESET_VERSION);
    check(ret < 0 && errno == EINVAL, "LL_VERSION_ATTR_EINVAL");

    /* ── 2. create_ruleset argument validation ───────────────────── */
    errno = 0;
    ret = ll_create_ruleset(NULL, 0, 2U); /* unknown flag */
    check(ret < 0 && errno == EINVAL, "LL_BAD_FLAG_EINVAL");

    errno = 0;
    ret = ll_create_ruleset((void *)&rs_attr, 4, 0); /* size < struct */
    check(ret < 0 && errno == EINVAL, "LL_SMALL_SIZE_EINVAL");

    errno = 0;
    ret = ll_create_ruleset(NULL, 8, 0); /* null attr with size */
    check(ret < 0 && errno == EFAULT, "LL_NULL_ATTR_EFAULT");

    errno = 0;
    rs_attr.handled_access_fs = 0; /* empty mask */
    ret = ll_create_ruleset(&rs_attr, 8, 0);
    check(ret < 0 && errno == EINVAL, "LL_EMPTY_MASK_EINVAL");

    /* ── 3. Set up fixture, baseline (unrestricted) access ───────── */
    check(mkdir(LL_ALLOW_DIR, 0755) == 0, "LL_SETUP_ALLOW_DIR");
    check(mkdir(LL_DENY_DIR, 0755) == 0, "LL_SETUP_DENY_DIR");
    check(write_file(LL_ALLOW_FILE, "allow-me") == 0, "LL_SETUP_ALLOW_FILE");
    check(write_file(LL_DENY_FILE, "deny-me") == 0, "LL_SETUP_DENY_FILE");
    check(write_file(LL_ALLOW_DIR "/rn_src.txt", "rn") == 0, "LL_SETUP_RENAME_SRC");
    check(mkdir(LL_DENY_DIR "/sub", 0755) == 0, "LL_SETUP_DENY_SUBDIR");

    int bfd = open(LL_DENY_FILE, O_RDONLY);
    check(bfd >= 0, "LL_BASELINE_OPEN_BEFORE_RESTRICT");
    if (bfd >= 0) close(bfd);

    /* ── 4. Ruleset fd + rules ────────────────────────────────────── */
    rs_attr.handled_access_fs = LL_ACCESS_FS_READ_FILE |
                                LL_ACCESS_FS_WRITE_FILE |
                                LL_ACCESS_FS_READ_DIR |
                                LL_ACCESS_FS_REMOVE_FILE |
                                LL_ACCESS_FS_REMOVE_DIR |
                                LL_ACCESS_FS_MAKE_DIR |
                                LL_ACCESS_FS_MAKE_REG;
    errno = 0;
    int rsfd = ll_create_ruleset(&rs_attr, sizeof(rs_attr), 0);
    check(rsfd >= 0 && errno == 0, "LL_RULESET_FD");

    /* add_rule argument validation. */
    pb_attr.allowed_access = LL_ACCESS_FS_READ_FILE;
    pb_attr.parent_fd = bfd >= 0 ? bfd : 0;
    errno = 0;
    ret = ll_add_rule(rsfd, 99U, &pb_attr, 0); /* unknown rule type */
    check(ret < 0 && errno == EINVAL, "LL_ADD_BAD_TYPE_EINVAL");

    errno = 0;
    ret = ll_add_rule(rsfd, LL_RULE_PATH_BENEATH, &pb_attr, 1U);
    check(ret < 0 && errno == EINVAL, "LL_ADD_BAD_FLAGS_EINVAL");

    errno = 0;
    ret = ll_add_rule(-1, LL_RULE_PATH_BENEATH, &pb_attr, 0);
    check(ret < 0 && errno == EBADF, "LL_ADD_BAD_FD_EBADF");

    errno = 0;
    ret = ll_add_rule(rsfd, LL_RULE_PATH_BENEATH, NULL, 0);
    check(ret < 0 && errno == EFAULT, "LL_ADD_NULL_ATTR_EFAULT");

    /* Path-beneath rule: allow everything handled under LL_ALLOW_DIR. */
    int allow_dir_fd = open(LL_ALLOW_DIR, O_RDONLY);
    check(allow_dir_fd >= 0, "LL_OPEN_PARENT_FD");
    if (allow_dir_fd >= 0) {
        pb_attr.allowed_access = LL_ACCESS_FS_READ_FILE |
                                 LL_ACCESS_FS_WRITE_FILE |
                                 LL_ACCESS_FS_READ_DIR |
                                 LL_ACCESS_FS_REMOVE_FILE |
                                 LL_ACCESS_FS_MAKE_DIR |
                                 LL_ACCESS_FS_MAKE_REG;
        pb_attr.parent_fd = allow_dir_fd;
        errno = 0;
        ret = ll_add_rule(rsfd, LL_RULE_PATH_BENEATH, &pb_attr, 0);
        check(ret == 0 && errno == 0, "LL_ADD_RULE_OK");
    } else {
        check(0, "LL_ADD_RULE_OK");
    }

    /* ── 5. restrict_self requires PR_SET_NO_NEW_PRIVS ────────────── */
    errno = 0;
    ret = ll_restrict_self(rsfd, 0);
    check(ret < 0 && errno == EPERM, "LL_RESTRICT_NO_NNP_EPERM");

    errno = 0;
    ret = prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    check(ret == 0, "LL_SET_NO_NEW_PRIVS");

    /* Bad-fd restrict AFTER no_new_privs (Linux checks the NNP gate
     * before the fd lookup, so only this ordering yields EBADF). */
    errno = 0;
    ret = ll_restrict_self(999, 0);
    check(ret < 0 && errno == EBADF, "LL_RESTRICT_BAD_FD_EBADF");

    errno = 0;
    ret = ll_restrict_self(rsfd, 0);
    check(ret == 0 && errno == 0, "LL_RESTRICT_OK");

    /* ── 6. Enforcement: allowed subtree ──────────────────────────── */
    int afd = open(LL_ALLOW_FILE, O_RDONLY);
    check(afd >= 0, "LL_OPEN_ALLOWED");
    if (afd >= 0) {
        char buf[32];
        ssize_t n = read(afd, buf, sizeof(buf) - 1);
        close(afd);
        check(n == (ssize_t)strlen("allow-me") &&
              memcmp(buf, "allow-me", n) == 0, "LL_READ_ALLOWED");
    } else {
        check(0, "LL_READ_ALLOWED");
    }

    errno = 0;
    int wfd = open(LL_ALLOW_FILE, O_WRONLY);
    check(wfd >= 0 && errno == 0, "LL_WRITE_ALLOWED_OPEN");
    if (wfd >= 0) close(wfd);

    errno = 0;
    int cfd = open(LL_ALLOW_DIR "/created.txt", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    check(cfd >= 0, "LL_CREATE_ALLOWED");
    if (cfd >= 0) close(cfd);

    errno = 0;
    ret = mkdir(LL_ALLOW_DIR "/subdir", 0755);
    check(ret == 0, "LL_MKDIR_ALLOWED");

    /* ── 7. Enforcement: denied subtree ────────────────────────────── */
    errno = 0;
    int dfd = open(LL_DENY_FILE, O_RDONLY);
    check(dfd < 0 && errno == EACCES, "LL_OPEN_DENIED_EACCES");
    if (dfd >= 0) close(dfd);

    errno = 0;
    int dcr = open(LL_DENY_DIR "/new.txt", O_WRONLY | O_CREAT, 0644);
    check(dcr < 0 && errno == EACCES, "LL_CREATE_DENIED_EACCES");
    if (dcr >= 0) close(dcr);

    errno = 0;
    ret = unlink(LL_DENY_FILE);
    check(ret < 0 && errno == EACCES, "LL_UNLINK_DENIED_EACCES");

    errno = 0;
    ret = mkdir(LL_DENY_DIR "/newdir", 0755);
    check(ret < 0 && errno == EACCES, "LL_MKDIR_DENIED_EACCES");

    errno = 0;
    ret = rmdir(LL_DENY_DIR "/sub");
    check(ret < 0 && errno == EACCES, "LL_RMDIR_DENIED_EACCES");

    /* rename allowed -> denied fails on the destination MAKE_REG check
     * (source REMOVE_FILE is granted). */
    errno = 0;
    ret = rename(LL_ALLOW_DIR "/rn_src.txt", LL_DENY_DIR "/rn_dst.txt");
    check(ret < 0 && errno == EACCES, "LL_RENAME_DENIED_EACCES");

    /* unlink inside the allowed subtree is granted. */
    errno = 0;
    ret = unlink(LL_ALLOW_DIR "/rn_src.txt");
    check(ret == 0, "LL_UNLINK_ALLOWED");

    /* ── 8. Fork inherits the restricted domain ────────────────────── */
    pid_t pid = fork();
    if (pid == 0) {
        int cfd2 = open(LL_DENY_FILE, O_RDONLY);
        if (cfd2 >= 0) close(cfd2);
        _exit(cfd2 < 0 && errno == EACCES ? 0 : 1);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "LL_FORK_INHERITS");

    if (allow_dir_fd >= 0) close(allow_dir_fd);
    close(rsfd);

    printf("LL_DONE failures=%d\n", fail);
    return fail ? 1 : 0;
}
