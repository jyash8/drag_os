// Core-dump gate for the delivered sig-delivery core writer: a child with a
// raised RLIMIT_CORE dies on SIGSEGV (default action) and must leave an
// ELF64 ET_CORE file named "core" in the cwd. FINAL verdict, no worker could
// run this (the verifier flagged the IRQ-context VFS-I/O hazard here).
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <signal.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <sys/stat.h>
#include <unistd.h>

int main(void) {
    struct rlimit rl = { 64u * 1024u * 1024u, RLIM_INFINITY };
    if (setrlimit(RLIMIT_CORE, &rl)) { printf("CORE_SETRLIMIT_FAIL %s\n", strerror(errno)); return 1; }
    if (chdir("/tmp")) { printf("CORE_CHDIR_FAIL\n"); return 2; }
    unlink("core");
    pid_t c = fork();
    if (c == 0) {
        signal(SIGSEGV, SIG_DFL);
        *(volatile int *)0 = 42;   // deliberate fault
        _exit(0);
    }
    int st = 0;
    if (waitpid(c, &st, 0) != c) { printf("CORE_WAIT_FAIL\n"); return 3; }
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGSEGV) { printf("CORE_CHILD_NOT_SEGV st=%d\n", st); return 4; }
    struct stat sb;
    if (stat("core", &sb)) { printf("CORE_MISSING errno=%s\n", strerror(errno)); return 5; }
    if (sb.st_size < 4096) { printf("CORE_TOO_SMALL %ld\n", (long)sb.st_size); return 6; }
    FILE *f = fopen("core", "rb");
    if (!f) { printf("CORE_OPEN_FAIL\n"); return 7; }
    unsigned char h[20] = {0};
    size_t got = fread(h, 1, sizeof h, f);
    fclose(f);
    if (got != sizeof h || memcmp(h, "\x7f" "ELF", 4) != 0 || h[4] != 2 || h[16] != 4) {
        printf("CORE_BAD_HEADER got=%zu e=%d%d%d%d type=%u\n", got, h[0], h[1], h[2], h[3], h[16]);
        return 8;
    }
    unlink("core");
    printf("CORE_OK\n");
    return 0;
}
