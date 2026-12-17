/* LTP-derived SysV semaphore probe -- ORIGINAL code modelling LTP
 * semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   semop01  a multi-op semop applies every op; semctl GETALL reads them
 *            back (ops carry SEM_UNDO)
 *   semop02  errno table: EAGAIN for IPC_NOWAIT on a blocking op,
 *            ERANGE past SEMVMX, E2BIG past SEMOPM, EFAULT for a bad
 *            sops pointer, EINVAL for nsops 0 / bad sem_num / bad semid
 *   semop03  a waiter is released by a change (semop and semctl SETVAL)
 *            and gets EIDRM when the set is removed underneath it
 *   semop04  producers/consumers contend on one semaphore (here: a
 *            blocked negative op must wake once the threshold is met)
 * plus the SEM_UNDO contract of semop(2): a process's undo list is
 * applied when it exits.
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <sys/ipc.h>
#include <sys/sem.h>
#include <time.h>

#define SEMVMX_LINUX 32767 /* <linux/sem.h> */
#define SEMOPM_501 501     /* one past the default SEMOPM (500 on x86_64) */

union semun {
    int val;
    struct semid_ds *buf;
    unsigned short *array;
};

struct opres {
    int rc;
    int err;
};

static int new_set(int nsems)
{
    return semget(IPC_PRIVATE, nsems, IPC_CREAT | 0666);
}

static int set_val(int id, int num, int val)
{
    union semun u;

    u.val = val;
    return semctl(id, num, SETVAL, u);
}

static int get_val(int id, int num)
{
    return semctl(id, num, GETVAL);
}

static void rm_set(int id)
{
    semctl(id, 0, IPC_RMID);
}

/* Fork a child that runs ONE semtimedop (bounded by timeout_ms) and
 * writes {rc, errno} to a pipe. Returns the pipe read end, -1 on error;
 * *pid receives the child. */
static int spawn_semop(int semid, short num, short op, short flg, int timeout_ms,
                       pid_t *pid)
{
    int pfd[2];

    if (pipe(pfd) != 0)
        return -1;
    pid_t c = fork();
    if (c == 0) {
        close(pfd[0]);
        struct sembuf sb = {num, op, flg};
        struct timespec ts = {timeout_ms / 1000, (timeout_ms % 1000) * 1000000L};
        int rc = semtimedop(semid, &sb, 1, &ts);
        struct opres r = {rc, errno};

        write(pfd[1], &r, sizeof(r));
        close(pfd[1]);
        _exit(0);
    }
    close(pfd[1]);
    if (c < 0) {
        close(pfd[0]);
        return -1;
    }
    *pid = c;
    return pfd[0];
}

static struct opres collect_semop(int rfd, pid_t pid)
{
    struct opres r = {-2, 0};
    int sig = 0;

    read(rfd, &r, sizeof(r));
    close(rfd);
    ltp_wait_child(pid, &sig);
    return r;
}

int main(void)
{
    ltp_serial();

    int ok;
    struct sembuf sb = {0, 0, 0};
    struct opres r;
    pid_t pid;
    int id, rfd;

    /* ---- semget: fresh set starts at zero ---- */
    id = new_set(4);
    ok = id >= 0 && get_val(id, 0) == 0 && get_val(id, 3) == 0;
    ltp_check("SEMGET_BASIC", ok);

    /* ---- semop01: one call applies four ops (WITH SEM_UNDO) ---- */
    ok = id >= 0;
    if (ok) {
        struct sembuf sops[4];
        unsigned short got[4] = {0xffff, 0xffff, 0xffff, 0xffff};
        union semun u;
        int i;

        u.array = got;
        for (i = 0; i < 4; i++) {
            sops[i].sem_num = (short)i;
            sops[i].sem_op = (short)(i * i);
            sops[i].sem_flg = SEM_UNDO;
        }
        errno = 0;
        ok = semop(id, sops, 4) == 0 && semctl(id, 0, GETALL, u) == 0 &&
             got[0] == 0 && got[1] == 1 && got[2] == 4 && got[3] == 9;
    }
    ltp_check("SEMOP_SET_ALL", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- semop02: IPC_NOWAIT on a would-block op is EAGAIN; the same
     * op on a satisfied value succeeds ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, 0) == 0;
    if (ok) {
        sb.sem_num = 0;
        sb.sem_op = -1;
        sb.sem_flg = IPC_NOWAIT;
        errno = 0;
        ok = semop(id, &sb, 1) == -1 && errno == EAGAIN;
        set_val(id, 0, 1);
        sb.sem_op = 0; /* wait-for-zero on a non-zero value */
        errno = 0;
        ok = ok && semop(id, &sb, 1) == -1 && errno == EAGAIN;
        set_val(id, 0, 0);
        errno = 0;
        ok = ok && semop(id, &sb, 1) == 0;
    }
    ltp_check("SEMOP_NOWAIT_EAGAIN", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- semop02/04: a negative op blocks until the value covers it ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, 0) == 0;
    if (ok) {
        rfd = spawn_semop(id, 0, -1, 0, 5000, &pid);
        ok = rfd >= 0;
        if (ok) {
            usleep(100000); /* let the child park */
            struct sembuf up = {0, 1, 0};

            ok = semop(id, &up, 1) == 0;
            r = collect_semop(rfd, pid);
            ok = ok && r.rc == 0 && get_val(id, 0) == 0;
        }
    }
    ltp_check("SEMOP_WAIT_WAKE", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- semop03: semctl SETVAL also wakes a waiter ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, 0) == 0;
    if (ok) {
        rfd = spawn_semop(id, 0, -1, 0, 5000, &pid);
        ok = rfd >= 0;
        if (ok) {
            usleep(100000);
            ok = set_val(id, 0, 1) == 0;
            r = collect_semop(rfd, pid);
            ok = ok && r.rc == 0 && get_val(id, 0) == 0;
        }
    }
    ltp_check("SEMOP_SETVAL_WAKE", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- semop02: a -5 wait is not satisfied by 3; it is by 5 ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, 3) == 0;
    if (ok) {
        rfd = spawn_semop(id, 0, -5, 0, 500, &pid);
        ok = rfd >= 0;
        if (ok) {
            r = collect_semop(rfd, pid);
            ok = r.rc == -1 && r.err == EAGAIN && get_val(id, 0) == 3;
        }
    }
    if (ok) {
        rfd = spawn_semop(id, 0, -5, 0, 5000, &pid);
        ok = rfd >= 0;
        if (ok) {
            usleep(100000);
            struct sembuf up = {0, 2, 0};

            ok = semop(id, &up, 1) == 0;
            r = collect_semop(rfd, pid);
            ok = ok && r.rc == 0 && get_val(id, 0) == 0;
        }
    }
    ltp_check("SEMOP_WAIT_THRESHOLD", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- SEM_UNDO: a child's adjustment is reversed when it exits ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, 1) == 0;
    if (ok) {
        pid = fork();
        if (pid == 0) {
            struct sembuf up = {0, 1, SEM_UNDO};

            if (semop(id, &up, 1) != 0)
                _exit(2);
            _exit(get_val(id, 0) == 2 ? 0 : 3);
        }
        int sig = 0;
        int rc = ltp_wait_child(pid, &sig);

        ok = rc == 0 && get_val(id, 0) == 1;
    }
    ltp_check("SEM_UNDO_REVERSED", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- semop02: remaining errno cases ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, SEMVMX_LINUX) == 0;
    sb.sem_num = 0;
    sb.sem_op = 1;
    sb.sem_flg = 0;
    errno = 0;
    ok = ok && semop(id, &sb, 1) == -1 && errno == ERANGE &&
         get_val(id, 0) == SEMVMX_LINUX;
    ltp_check("SEMOP_ERANGE", ok);

    errno = 0;
    ok = semop(id, &sb, SEMOPM_501) == -1 && errno == E2BIG;
    ltp_check("SEMOP_E2BIG", ok);

    errno = 0;
    ok = semop(id, (struct sembuf *)0xdead0000UL, 1) == -1 && errno == EFAULT;
    ltp_check("SEMOP_EFAULT", ok);

    sb.sem_op = 1;
    errno = 0;
    ok = semop(id, &sb, 0) == -1 && errno == EINVAL;
    ltp_check("SEMOP_NSOPS0_EINVAL", ok);

    struct sembuf bad = {99, 1, 0};

    errno = 0;
    ok = semop(id, &bad, 1) == -1 && errno == EFBIG;
    ltp_check("SEMOP_BADNUM_EFBIG", ok);

    errno = 0;
    ok = semop(-1, &sb, 1) == -1 && errno == EINVAL;
    ltp_check("SEMOP_BADSEM_EINVAL", ok);
    if (id >= 0)
        rm_set(id);

    /* ---- semop03: a waiter gets EIDRM when the set is removed ---- */
    id = new_set(1);
    ok = id >= 0 && set_val(id, 0, 0) == 0;
    if (ok) {
        int removed = 0;

        rfd = spawn_semop(id, 0, -1, 0, 5000, &pid);
        ok = rfd >= 0;
        if (ok) {
            usleep(100000);
            removed = semctl(id, 0, IPC_RMID) == 0;
            r = collect_semop(rfd, pid);
            ok = removed && r.rc == -1 && r.err == EIDRM;
        }
        if (!removed)
            rm_set(id);
    }
    ltp_check("SEMOP_EIDRM", ok);

    return ltp_done();
}
