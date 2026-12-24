/* mmap_fixed_probe: the GWP-ASan pattern - reserve PROT_NONE anon, then
 * MAP_FIXED-replace one page (MarkPageInaccessible), with fd 0 vs -1.
 * Prints each result or errno so the EINVAL source is named. */
#include <sys/mman.h>
#include <stdio.h>
#include <errno.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>

static void show(const char *what, void *r) {
    if (r == MAP_FAILED)
        printf("%s FAIL errno=%d (%s)\n", what, errno, strerror(errno));
    else
        printf("%s OK %p\n", what, r);
}

int main(void) {
    int s = open("/dev/ttyS0", O_WRONLY);
    if (s >= 0) { dup2(s, 1); dup2(s, 2); }
    size_t pg = (size_t)sysconf(_SC_PAGESIZE);
    void *base = mmap(NULL, 16 * pg, PROT_NONE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    show("reserve", base);
    if (base == MAP_FAILED) return 1;
    void *a = mmap((char *)base + 1 * pg, pg, PROT_NONE,
                   MAP_FIXED | MAP_ANONYMOUS | MAP_PRIVATE, 0, 0);
    show("fixed_fd0", a);
    void *b = mmap((char *)base + 2 * pg, pg, PROT_NONE,
                   MAP_FIXED | MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    show("fixed_fd-1", b);
    void *c = mmap((char *)base + 3 * pg, pg, PROT_READ | PROT_WRITE,
                   MAP_FIXED | MAP_ANONYMOUS | MAP_PRIVATE, 0, 0);
    show("fixed_rw_fd0", c);
    int m = mprotect((char *)base + 4 * pg, pg, PROT_READ | PROT_WRITE);
    printf("mprotect rc=%d errno=%d\n", m, errno);
    printf("MMAPFIXED_DONE\n");
    return 0;
}
