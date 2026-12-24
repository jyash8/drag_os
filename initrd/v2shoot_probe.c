#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#define DIAG_PATH "/proc/v2shoot_diag"

struct diag_snap {
    unsigned long long mode;
    unsigned long long entered_mask;
    unsigned long long active_mask;
    unsigned long long done;
    unsigned long long target_cpu;
    unsigned long long init_cpu;
    unsigned long long spins;
    unsigned long long svc_calls;
    unsigned long long svc_serviced;
    unsigned long long completed;
    unsigned long long ack_bits;
    unsigned long long nmi_sent;
    unsigned long long nmi_seen;
    unsigned long long nmi_recovered;
    unsigned long long nmi_panicked;
    unsigned long long sd_served_inplace;
};

static int pin_cpu(int cpu) {
    unsigned long mask = 1UL << cpu;
    return (int)syscall(SYS_sched_setaffinity, 0, sizeof(mask), &mask);
}

static int write_cmd(const char *cmd) {
    int fd = open(DIAG_PATH, O_WRONLY);
    if (fd < 0) return -1;
    size_t len = strlen(cmd);
    ssize_t n = write(fd, cmd, len);
    close(fd);
    return (n == (ssize_t)len) ? 0 : -1;
}

static int read_snap(struct diag_snap *s) {
    char buf[512];
    int fd = open(DIAG_PATH, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = '\0';
    memset(s, 0, sizeof(*s));
    int parsed = sscanf(
        buf,
        "mode=%llu entered_mask=0x%llx active_mask=0x%llx done=%llu "
        "target_cpu=%llu init_cpu=%llu spins=%llu svc_calls=%llu "
        "svc_serviced=%llu completed=%llu ack_bits=0x%llx nmi_sent=%llu "
        "nmi_seen=%llu nmi_recovered=%llu nmi_panicked=%llu "
        "sd_served_inplace=%llu",
        &s->mode, &s->entered_mask, &s->active_mask, &s->done,
        &s->target_cpu, &s->init_cpu, &s->spins, &s->svc_calls,
        &s->svc_serviced, &s->completed, &s->ack_bits, &s->nmi_sent,
        &s->nmi_seen, &s->nmi_recovered, &s->nmi_panicked,
        &s->sd_served_inplace);
    return (parsed == 16) ? 0 : -1;
}

struct spin_arg {
    int target_cpu;
    int serviced;
    volatile uint8_t *page;
    int rc;
};

static void *spinner_thread(void *vp) {
    struct spin_arg *a = (struct spin_arg *)vp;
    if (pin_cpu(a->target_cpu) != 0) {
        fprintf(stderr, "FAIL: pin target_cpu=%d errno=%d\n", a->target_cpu, errno);
        a->rc = 1;
        return NULL;
    }
    /* Ensure the page is resident in target_cpu's TLB before entering 0xDF. */
    a->page[0] = 0x5A;
    (void)a->page[0];
    const char *cmd = a->serviced ? "spin_serviced" : "spin_negctrl";
    if (write_cmd(cmd) != 0) {
        fprintf(stderr, "FAIL: write_cmd(%s) errno=%d\n", cmd, errno);
        a->rc = 2;
        return NULL;
    }
    a->rc = 0;
    return NULL;
}

static int run_leg(const char *label, int serviced, int target_cpu, int init_cpu,
                   volatile uint8_t *page, struct diag_snap *out_before,
                   struct diag_snap *out_after) {
    if (read_snap(out_before) != 0) {
        fprintf(stderr, "FAIL[%s]: cannot read %s (is kernel built with feature diag?)\n",
                label, DIAG_PATH);
        return 1;
    }
    if (write_cmd("reset") != 0) {
        fprintf(stderr, "FAIL[%s]: reset failed errno=%d\n", label, errno);
        return 1;
    }

    struct spin_arg arg = {
        .target_cpu = target_cpu,
        .serviced = serviced,
        .page = page,
        .rc = -1,
    };
    pthread_t th;
    if (pthread_create(&th, NULL, spinner_thread, &arg) != 0) {
        fprintf(stderr, "FAIL[%s]: pthread_create errno=%d\n", label, errno);
        return 1;
    }

    /* Wait until target_cpu is confirmed inside the 0xDF IRQ handler (IF=0). */
    struct diag_snap mid;
    int entered = 0;
    for (int i = 0; i < 5000; i++) {
        if (read_snap(&mid) == 0 && (mid.entered_mask & (1ULL << target_cpu))) {
            entered = 1;
            break;
        }
        usleep(1000);
    }
    if (!entered) {
        fprintf(stderr, "FAIL[%s]: target_cpu=%d never entered 0xDF IRQ\n",
                label, target_cpu);
        (void)write_cmd("reset");
        pthread_join(th, NULL);
        return 1;
    }

    char shoot_cmd[64];
    snprintf(shoot_cmd, sizeof(shoot_cmd), "shoot 0x%llx",
             (unsigned long long)(uintptr_t)page);
    if (write_cmd(shoot_cmd) != 0) {
        fprintf(stderr, "FAIL[%s]: write_cmd(%s) errno=%d\n",
                label, shoot_cmd, errno);
        pthread_join(th, NULL);
        return 1;
    }

    pthread_join(th, NULL);
    if (arg.rc != 0) {
        return 1;
    }
    if (read_snap(out_after) != 0) {
        fprintf(stderr, "FAIL[%s]: final read_snap failed\n", label);
        return 1;
    }

    printf("[%s] target=%d init=%d entered=0x%llx completed=%llu ack_bits=0x%llx "
           "spins=%llu svc_calls=%llu svc_serviced=%llu "
           "nmi_sent=%llu->%llu nmi_rec=%llu->%llu sd_inplace=%llu->%llu\n",
           label, target_cpu, init_cpu, out_after->entered_mask,
           out_after->completed, out_after->ack_bits, out_after->spins,
           out_after->svc_calls, out_after->svc_serviced,
           out_before->nmi_sent, out_after->nmi_sent,
           out_before->nmi_recovered, out_after->nmi_recovered,
           out_before->sd_served_inplace, out_after->sd_served_inplace);
    fflush(stdout);
    return 0;
}

int main(void) {
    int ncpus = (int)sysconf(_SC_NPROCESSORS_ONLN);
    if (ncpus < 2) {
        fprintf(stderr, "FAIL: need >= 2 CPUs, got %d\n", ncpus);
        return 1;
    }
    int init_cpu = 0;
    int target_cpu = 1;
    if (pin_cpu(init_cpu) != 0) {
        fprintf(stderr, "FAIL: pin init_cpu=%d errno=%d\n", init_cpu, errno);
        return 1;
    }

    volatile uint8_t *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED) {
        fprintf(stderr, "FAIL: mmap errno=%d\n", errno);
        return 1;
    }
    page[0] = 0xA5;

    struct diag_snap b1, a1, b2, a2;
    if (run_leg("serviced", 1, target_cpu, init_cpu, page, &b1, &a1) != 0) {
        return 1;
    }
    int serviced_ok =
        (a1.completed == 1) &&
        ((a1.ack_bits & (1ULL << target_cpu)) != 0) &&
        (a1.nmi_sent == b1.nmi_sent) &&
        (a1.nmi_recovered == b1.nmi_recovered) &&
        (a1.svc_serviced >= 1) &&
        (a1.sd_served_inplace > b1.sd_served_inplace);
    if (!serviced_ok) {
        fprintf(stderr, "FAIL[serviced]: acceptance criteria not met\n");
        return 1;
    }
    printf("V2_ACCEPT_SERVICED\n");
    fflush(stdout);

    if (run_leg("negctrl", 0, target_cpu, init_cpu, page, &b2, &a2) != 0) {
        return 1;
    }
    int negctrl_ok =
        (a2.nmi_sent > b2.nmi_sent) &&
        ((a2.nmi_recovered > b2.nmi_recovered) || (a2.completed == 0)) &&
        (a2.svc_serviced == 0);
    if (!negctrl_ok) {
        fprintf(stderr, "FAIL[negctrl]: negative control did not hit NMI recovery\n");
        return 1;
    }
    printf("V2_ACCEPT_NEGCTRL_NMI\n");
    printf("V2_ACCEPT_OK\n");
    fflush(stdout);
    return 0;
}
