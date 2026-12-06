/* /proc + /sys completeness probe: top-level files, per-process
 * files (status/cmdline/maps/statm/limits/fd/fdinfo/task), exe/cwd/
 * root links, sysctl kernel files, net/dev, and the new /sys dirs
 * (kernel/power/fs/devices/system/cpu, class/net, drm status, input
 * capabilities, pci devices). Output to /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <dirent.h>
#include <limits.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/wait.h>

static int failures;
static void check(const char *name, int ok) {
    printf("PS_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int read_file(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = 0;
    return (int)n;
}

static int write_file(const char *path, const char *s) {
    int fd = open(path, O_WRONLY);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, s, strlen(s));
    close(fd);
    return n == (ssize_t)strlen(s) ? 0 : -1;
}

static int contains(const char *hay, const char *needle) {
    return strstr(hay, needle) != NULL;
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("PS_START\n");
    fflush(stdout);

    static char buf[8192];
    int ok;

    ok = read_file("/proc/stat", buf, sizeof(buf)) > 0 &&
         strncmp(buf, "cpu ", 4) == 0 && contains(buf, "\ncpu0 ") &&
         contains(buf, "\nbtime ") && contains(buf, "procs_running");
    check("TOP_STAT", ok);

    ok = read_file("/proc/meminfo", buf, sizeof(buf)) > 0 &&
         contains(buf, "MemTotal:") && contains(buf, "MemAvailable:");
    check("MEMINFO", ok);

    double up = 0, idle = 0;
    ok = read_file("/proc/uptime", buf, sizeof(buf)) > 0 &&
         sscanf(buf, "%lf %lf", &up, &idle) == 2 && up > 0;
    check("UPTIME", ok);

    ok = read_file("/proc/loadavg", buf, sizeof(buf)) > 0 && contains(buf, "/");
    check("LOADAVG", ok);

    ok = read_file("/proc/version", buf, sizeof(buf)) > 0 &&
         contains(buf, "Linux version");
    check("VERSION", ok);

    ok = read_file("/proc/cpuinfo", buf, sizeof(buf)) > 0 &&
         contains(buf, "processor") && contains(buf, "model name");
    check("CPUINFO", ok);

    ok = read_file("/proc/mounts", buf, sizeof(buf)) > 0 &&
         contains(buf, " /proc ") && contains(buf, "cgroup2");
    check("MOUNTS", ok);

    ok = read_file("/proc/self/mountinfo", buf, sizeof(buf)) > 0 &&
         contains(buf, " - proc ");
    check("MOUNTINFO", ok);

    ok = read_file("/proc/filesystems", buf, sizeof(buf)) > 0 &&
         contains(buf, "cgroup2") && contains(buf, "proc");
    check("FILESYSTEMS", ok);

    ok = access("/proc/cmdline", F_OK) == 0 && access("/proc/kallsyms", F_OK) == 0;
    check("TOP_FILES_EXIST", ok);

    ok = read_file("/proc/net/dev", buf, sizeof(buf)) > 0 && contains(buf, "lo:");
    check("NET_DEV", ok);

    /* Per-process files via /proc/self. */
    ok = read_file("/proc/self/status", buf, sizeof(buf)) > 0 &&
         contains(buf, "Name:") && contains(buf, "Pid:") &&
         contains(buf, "Threads:") && contains(buf, "SigCgt:") &&
         contains(buf, "VmSize:");
    check("SELF_STATUS", ok);

    ok = read_file("/proc/self/cmdline", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "/usr/bin/proc_sys_probe") == 0;
    check("SELF_CMDLINE", ok);

    ok = access("/proc/self/environ", F_OK) == 0;
    check("SELF_ENVIRON", ok);

    char linkbuf[PATH_MAX];
    ssize_t ln = readlink("/proc/self/exe", linkbuf, sizeof(linkbuf) - 1);
    ok = ln > 0 && (linkbuf[ln] = 0, strcmp(linkbuf, "/usr/bin/proc_sys_probe") == 0);
    check("SELF_EXE", ok);

    char cwd0[PATH_MAX], cwd1[PATH_MAX];
    ssize_t cln = readlink("/proc/self/cwd", cwd1, sizeof(cwd1) - 1);
    if (cln > 0)
        cwd1[cln] = 0;
    ok = getcwd(cwd0, sizeof(cwd0)) != NULL && cln > 0 && strcmp(cwd0, cwd1) == 0;
    check("SELF_CWD", ok);

    ln = readlink("/proc/self/root", linkbuf, sizeof(linkbuf) - 1);
    if (ln > 0)
        linkbuf[ln] = 0;
    ok = ln > 0 && strcmp(linkbuf, "/") == 0;
    check("SELF_ROOT", ok);

    {
        int mfd = open("/usr/bin/proc_sys_probe", O_RDONLY);
        void *mm = mfd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, mfd, 0) : MAP_FAILED;
        ok = read_file("/proc/self/maps", buf, sizeof(buf)) > 0 &&
             contains(buf, "r-xp") && contains(buf, "/usr/bin/proc_sys_probe");
        check("SELF_MAPS", ok);
        if (mm != MAP_FAILED)
            munmap(mm, 4096);
        if (mfd >= 0)
            close(mfd);
    }

    unsigned long s1, s2, s3, s4, s5, s6;
    ok = read_file("/proc/self/statm", buf, sizeof(buf)) > 0 &&
         sscanf(buf, "%lu %lu %lu %lu %lu %lu", &s1, &s2, &s3, &s4, &s5, &s6) == 6 &&
         s1 > 0;
    check("SELF_STATM", ok);

    ok = read_file("/proc/self/limits", buf, sizeof(buf)) > 0 &&
         contains(buf, "Max open files") && contains(buf, "unlimited");
    check("SELF_LIMITS", ok);

    /* fd listing + fdinfo */
    int saw_fd0 = 0;
    DIR *d = opendir("/proc/self/fd");
    ok = d != NULL;
    if (d) {
        struct dirent *e;
        while ((e = readdir(d)) != NULL)
            if (strcmp(e->d_name, "0") == 0)
                saw_fd0 = 1;
        closedir(d);
    }
    ok = ok && saw_fd0 &&
         read_file("/proc/self/fdinfo/0", buf, sizeof(buf)) > 0 &&
         contains(buf, "pos:") && contains(buf, "flags:");
    check("SELF_FD_FDINFO", ok);

    /* task/<tid>/stat for our own main thread */
    char tpath[64], selfpath[64];
    snprintf(tpath, sizeof(tpath), "/proc/self/task/%d/stat", (int)getpid());
    snprintf(selfpath, sizeof(selfpath), "/proc/self/stat");
    char buf2[1024];
    int tn = read_file(tpath, buf, sizeof(buf));
    int sn = read_file(selfpath, buf2, sizeof(buf2));
    ok = tn > 0 && sn > 0;
    check("SELF_TASK_STAT", ok);

    /* /proc/<pid>/status by numeric pid */
    snprintf(tpath, sizeof(tpath), "/proc/%d/status", (int)getpid());
    ok = read_file(tpath, buf, sizeof(buf)) > 0 && contains(buf, "Pid:");
    check("PID_STATUS", ok);

    /* sysctl kernel files */
    ok = read_file("/proc/sys/kernel/hostname", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "dragos\n") == 0 &&
         write_file("/proc/sys/kernel/hostname", "testhost\n") == 0 &&
         read_file("/proc/sys/kernel/hostname", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "testhost\n") == 0 &&
         write_file("/proc/sys/kernel/hostname", "dragos\n") == 0;
    check("SYSCTL_HOSTNAME", ok);

    ok = read_file("/proc/sys/kernel/ostype", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "Linux\n") == 0 &&
         read_file("/proc/sys/kernel/pid_max", buf, sizeof(buf)) > 0 &&
         atoi(buf) > 0 &&
         read_file("/proc/sys/kernel/boot_id", buf, sizeof(buf)) == 37;
    check("SYSCTL_FILES", ok);

    /* /sys additions */
    ok = read_file("/sys/kernel/uevent_seqnum", buf, sizeof(buf)) > 0;
    check("SYS_KERNEL", ok);

    ok = read_file("/sys/power/state", buf, sizeof(buf)) > 0 &&
         contains(buf, "freeze") && contains(buf, "mem") &&
         write_file("/sys/power/state", "mem\n") == 0;
    check("SYS_POWER", ok);

    ok = read_file("/sys/devices/system/cpu/online", buf, sizeof(buf)) > 0 &&
         buf[0] == '0';
    check("SYS_CPU_ONLINE", ok);

    ok = read_file("/sys/class/net/lo/address", buf, sizeof(buf)) > 0 &&
         contains(buf, ":") &&
         read_file("/sys/class/net/lo/mtu", buf, sizeof(buf)) > 0 &&
         atoi(buf) == 65536;
    check("SYS_NET", ok);

    struct stat st;
    ok = stat("/sys/fs/cgroup", &st) == 0 && S_ISDIR(st.st_mode) &&
         stat("/sys/firmware", &st) == 0 && S_ISDIR(st.st_mode);
    check("SYS_FS_FIRMWARE", ok);

    ok = read_file("/sys/class/drm/card0/status", buf, sizeof(buf)) > 0 &&
         contains(buf, "connected");
    check("SYS_DRM_STATUS", ok);

    ok = read_file("/sys/class/input/event0/capabilities/ev", buf, sizeof(buf)) >= 0 &&
         access("/sys/class/input/event0/capabilities/key", F_OK) == 0;
    check("SYS_INPUT_CAPS", ok);

    ok = read_file("/sys/bus/pci/devices/0000:00:02.0/device", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "0x1050\n") == 0;
    check("SYS_PCI_DEVICES", ok);

    ok = read_file("/sys/devices/pci0000:00/0000:00:02.0/vendor", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "0x1af4\n") == 0;
    check("SYS_PCI_VENDOR", ok);

    printf("PS_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
