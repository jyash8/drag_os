
// Read-path integrity probe: catches INTERMITTENT file-page corruption.
// Reference = one full read per file; then R rounds of fresh open+read
// (and one mmap pass) compare every 64K chunk against it. A mismatch
// means the same file delivered different bytes on different reads --
// the page-cache/DSO-cache class that would also corrupt llvmpipe code
// and data at runtime.
#include <stdio.h>
#include <fcntl.h>
#include <unistd.h>
#include <stdint.h>
#include <string.h>
#include <errno.h>
#include <sys/mman.h>
#include <sys/stat.h>

#define CHUNK (64 * 1024)
#define ROUNDS 40
#define MAXBUF (8 << 20)

static unsigned char ref[MAXBUF];
static unsigned char buf[MAXBUF];

static uint64_t fnv1a(const unsigned char *p, size_t n) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < n; i++) { h ^= p[i]; h *= 0x100000001b3ULL; }
    return h;
}

static ssize_t slurp(const char *path, unsigned char *dst, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    size_t n = 0;
    while (n < cap) {
        ssize_t r = read(fd, dst + n, cap - n);
        if (r <= 0) break;
        n += (size_t)r;
    }
    close(fd);
    return (ssize_t)n;
}

static void check(const char *path) {
    ssize_t refn = slurp(path, ref, MAXBUF);
    if (refn < 0) { printf("FCHK open-fail %s errno=%d\n", path, errno); return; }
    size_t n = (size_t)refn;
    uint64_t refh = fnv1a(ref, n);
    int mism = 0;
    for (int r = 0; r < ROUNDS; r++) {
        ssize_t m = slurp(path, buf, MAXBUF);
        if (m != refn) {
            printf("FCHK MISMATCH-LEN %s round=%d got=%zd want=%zd\n", path, r, m, refn);
            if (++mism >= 5) return;
            continue;
        }
        for (size_t off = 0; off < n; off += CHUNK) {
            size_t cl = n - off; if (cl > CHUNK) cl = CHUNK;
            uint64_t a = fnv1a(ref + off, cl), b = fnv1a(buf + off, cl);
            if (a != b) {
                printf("FCHK MISMATCH %s round=%d off=%zu ref=%016llx got=%016llx\n",
                       path, r, off, (unsigned long long)a, (unsigned long long)b);
                if (++mism >= 5) return;
            }
        }
    }
    // one mmap pass against the reference
    int fd = open(path, O_RDONLY);
    if (fd >= 0) {
        unsigned char *m = mmap(NULL, n, PROT_READ, MAP_PRIVATE, fd, 0);
        if (m != MAP_FAILED) {
            for (size_t off = 0; off < n; off += CHUNK) {
                size_t cl = n - off; if (cl > CHUNK) cl = CHUNK;
                uint64_t a = fnv1a(ref + off, cl), b = fnv1a(m + off, cl);
                if (a != b) {
                    printf("FCHK MMAP-MISMATCH %s off=%zu ref=%016llx got=%016llx\n",
                           path, off, (unsigned long long)a, (unsigned long long)b);
                    if (++mism >= 5) break;
                }
            }
            munmap(m, n);
        }
        close(fd);
    }
    printf("FCHK %s len=%zu fnv=%016llx rounds=%d mismatches=%d\n", path, n,
           (unsigned long long)refh, ROUNDS, mism);
}

int main(void) {
    check("/etc/fonts/fonts.conf");
    check("/usr/share/fonts/JetBrainsMonoNLNerdFontPropo-Regular.ttf");
    printf("FCHK-SUMMARY done\n");
    return 0;
}
