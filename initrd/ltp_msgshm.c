/* LTP-derived SysV message-queue/shared-memory probe -- ORIGINAL code
 * modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   msgget01  create a queue, send a message, receive it back
 *   msgsnd01  msgsnd enqueues the message (type + text preserved)
 *   msgrcv01  msgrcv selection by msgtyp: 0 = first, >0 = exact type,
 *             <0 = lowest type <= |msgtyp|; MSG_NOERROR truncation
 *   msgctl01  IPC_STAT of a message queue
 *   shmat01   shmat: NULL address, aligned address, unaligned+SHM_RND
 *             (rounds down to SHMLBA), SHM_RDONLY write -> SIGSEGV;
 *             IPC_STAT nattch/segsz
 *   shmdt01   after shmdt the attachment is unmapped (SIGSEGV on touch)
 *   shmctl01  IPC_STAT reports the segment size and attach count
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <signal.h>
#include <stdint.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/msg.h>
#include <sys/shm.h>

struct msg_payload {
    long mtype;
    char mtext[128];
};

static int fault_signal(void (*touch)(void *), void *arg)
{
    pid_t pid = fork();
    int sig = 0;

    if (pid == 0) {
        touch(arg);
        _exit(0);
    }
    ltp_wait_child(pid, &sig);
    return sig;
}

static void touch_read(void *p)
{
    volatile char c = *(volatile char *)p;

    (void)c;
}

static void touch_write(void *p)
{
    *(volatile char *)p = 'W';
}

static int msg_send(int qid, long type, const char *text)
{
    struct msg_payload m;

    memset(&m, 0, sizeof(m));
    m.mtype = type;
    strncpy(m.mtext, text, sizeof(m.mtext) - 1);
    return msgsnd(qid, &m, strlen(text) + 1, 0);
}

static ssize_t msg_recv(int qid, long type, int flags, long *got_type, char *out)
{
    struct msg_payload m;
    ssize_t n;

    memset(&m, 0, sizeof(m));
    n = msgrcv(qid, &m, sizeof(m.mtext), type, flags);
    if (n >= 0) {
        *got_type = m.mtype;
        memcpy(out, m.mtext, (size_t)n);
    }
    return n;
}

int main(void)
{
    long ps = sysconf(_SC_PAGESIZE);
    ltp_serial();

    int ok;
    int qid, shmid;
    long type = 0;
    char text[128];

    /* ---- msgget01/msgsnd01/msgrcv01: round trip ---- */
    qid = msgget(IPC_PRIVATE, IPC_CREAT | 0666);
    ok = qid >= 0;
    if (ok) {
        ok = msg_send(qid, 1, "hello-msg") == 0;
        memset(text, 0, sizeof(text));
        ok = ok && msg_recv(qid, 0, 0, &type, text) == 10 && type == 1 &&
             strcmp(text, "hello-msg") == 0;
        msgctl(qid, IPC_RMID, NULL);
    }
    ltp_check("MSG_SND_RCV", ok);

    /* ---- msgrcv01: msgtyp selection among queued messages ---- */
    qid = msgget(IPC_PRIVATE, IPC_CREAT | 0666);
    ok = qid >= 0;
    if (ok) {
        ok = msg_send(qid, 10, "ten") == 0 && msg_send(qid, 20, "twenty") == 0 &&
             msg_send(qid, 5, "five") == 0;
        memset(text, 0, sizeof(text));
        ok = ok && msg_recv(qid, 20, 0, &type, text) == 7 && type == 20 &&
             strcmp(text, "twenty") == 0;
        ok = ok && msg_recv(qid, 0, 0, &type, text) == 4 && type == 10 &&
             strcmp(text, "ten") == 0;
        ok = ok && msg_recv(qid, -15, 0, &type, text) == 5 && type == 5 &&
             strcmp(text, "five") == 0;
        msgctl(qid, IPC_RMID, NULL);
    }
    ltp_check("MSG_TYPE_SELECT", ok);

    /* ---- msgrcv: empty queue + IPC_NOWAIT -> ENOMSG ---- */
    qid = msgget(IPC_PRIVATE, IPC_CREAT | 0666);
    ok = qid >= 0;
    if (ok) {
        errno = 0;
        ok = msg_recv(qid, 0, IPC_NOWAIT, &type, text) == -1 && errno == ENOMSG;
        msgctl(qid, IPC_RMID, NULL);
    }
    ltp_check("MSG_NOWAIT_ENOMSG", ok);

    /* ---- msgsnd/msgrcv errno cases ---- */
    qid = msgget(IPC_PRIVATE, IPC_CREAT | 0666);
    ok = qid >= 0;
    if (ok) {
        struct msg_payload m;

        memset(&m, 0, sizeof(m));
        m.mtype = 0; /* must be > 0 */
        errno = 0;
        ok = msgsnd(qid, &m, 4, 0) == -1 && errno == EINVAL;
        ok = ok && msg_send(qid, 1, "0123456789") == 0;
        errno = 0; /* buffer smaller than the message -> E2BIG */
        ok = ok && msgrcv(qid, &m, 4, 0, 0) == -1 && errno == E2BIG;
        ok = ok && msgrcv(qid, &m, 4, 0, MSG_NOERROR) == 4; /* truncated */
        errno = 0;
        ok = ok && msgctl(qid, 0x1234, NULL) == -1 && errno == EINVAL;
        msgctl(qid, IPC_RMID, NULL);
    }
    ltp_check("MSG_ERRNOS", ok);

    /* ---- a blocked msgrcv is woken by msgsnd ---- */
    qid = msgget(IPC_PRIVATE, IPC_CREAT | 0666);
    ok = qid >= 0;
    if (ok) {
        pid_t pid = fork();
        int sig = 0;

        if (pid == 0) {
            struct msg_payload m;
            int n;

            alarm(5); /* bound the wait: default SIGALRM action */
            n = msgrcv(qid, &m, sizeof(m.mtext), 0, 0);
            _exit(n > 0 && m.mtype == 7 ? 0 : 1);
        }
        usleep(100000);
        ok = msg_send(qid, 7, "wake") == 0 && ltp_wait_child(pid, &sig) == 0;
        msgctl(qid, IPC_RMID, NULL);
    }
    ltp_check("MSG_WAIT_WAKE", ok);

    /* ---- shmat01 #1: NULL address; data persists across detach ---- */
    shmid = shmget(IPC_PRIVATE, ps, IPC_CREAT | 0666);
    ok = shmid >= 0;
    if (ok) {
        char *a = shmat(shmid, NULL, 0);
        struct shmid_ds ds;

        ok = a != (void *)-1;
        if (ok) {
            strcpy(a, "shm-data");
            ok = shmctl(shmid, IPC_STAT, &ds) == 0 && ds.shm_segsz == (size_t)ps &&
                 ds.shm_nattch == 1 && shmdt(a) == 0;
        }
        if (ok) {
            char *b = shmat(shmid, NULL, 0);

            ok = b != (void *)-1 && strcmp(b, "shm-data") == 0 && shmdt(b) == 0;
        }
        shmctl(shmid, IPC_RMID, NULL);
    }
    ltp_check("SHM_ATTACH_NULL", ok);

    /* ---- shmat01 #2: page-aligned requested address is honoured ---- */
    shmid = shmget(IPC_PRIVATE, ps, IPC_CREAT | 0666);
    void *want = mmap(NULL, ps, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = shmid >= 0 && want != MAP_FAILED && munmap(want, ps) == 0;
    if (ok) {
        char *a = shmat(shmid, want, 0);

        ok = a == want;
        if (a != (void *)-1)
            shmdt(a);
        shmctl(shmid, IPC_RMID, NULL);
    }
    ltp_check("SHM_ATTACH_ALIGNED", ok);

    /* ---- shmat01 #3: unaligned + SHM_RND rounds down to SHMLBA ---- */
    shmid = shmget(IPC_PRIVATE, ps, IPC_CREAT | 0666);
    want = mmap(NULL, 2 * ps, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = shmid >= 0 && want != MAP_FAILED && munmap(want, 2 * ps) == 0;
    if (ok) {
        char *hint = (char *)want + ps - 1;
        char *a = shmat(shmid, hint, SHM_RND);

        /* x86 SHMLBA == PAGE_SIZE */
        ok = a == (char *)((uintptr_t)hint & ~((uintptr_t)ps - 1));
        if (a != (void *)-1)
            shmdt(a);
        shmctl(shmid, IPC_RMID, NULL);
    }
    ltp_check("SHM_RND_ROUND", ok);

    /* ---- shmat01 #4: SHM_RDONLY attaches read-only -> SIGSEGV on write ---- */
    shmid = shmget(IPC_PRIVATE, ps, IPC_CREAT | 0666);
    ok = shmid >= 0;
    if (ok) {
        char *a = shmat(shmid, NULL, SHM_RDONLY);

        ok = a != (void *)-1 && fault_signal(touch_write, a) == SIGSEGV;
        if (a != (void *)-1)
            shmdt(a);
        shmctl(shmid, IPC_RMID, NULL);
    }
    ltp_check("SHM_RDONLY_SIGSEGV", ok);

    /* ---- shmdt01: a detached attachment is unmapped ---- */
    shmid = shmget(IPC_PRIVATE, ps, IPC_CREAT | 0666);
    ok = shmid >= 0;
    if (ok) {
        char *a = shmat(shmid, NULL, 0);

        ok = a != (void *)-1;
        if (ok) {
            a[0] = 'x';
            ok = shmdt(a) == 0 && fault_signal(touch_read, a) == SIGSEGV;
        }
        shmctl(shmid, IPC_RMID, NULL);
    }
    ltp_check("SHMDT_FAULT", ok);

    /* ---- shmctl01: IPC_STAT size/attach accounting ---- */
    shmid = shmget(IPC_PRIVATE, 3 * ps, IPC_CREAT | 0666);
    ok = shmid >= 0;
    if (ok) {
        char *a = shmat(shmid, NULL, 0);

        ok = a != (void *)-1;
        if (ok) {
            struct shmid_ds ds;

            ok = shmctl(shmid, IPC_STAT, &ds) == 0 && ds.shm_segsz == (size_t)(3 * ps) &&
                 ds.shm_nattch == 1;
            shmdt(a);
        }
        shmctl(shmid, IPC_RMID, NULL);
    }
    ltp_check("SHMCTL_STAT", ok);

    return ltp_done();
}
