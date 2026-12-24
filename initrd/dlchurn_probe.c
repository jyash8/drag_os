/* dlchurn_probe.c -- dlopen/dlclose churn integrity probe.
 *
 * Evidence probe for LOADER-RCA.md H1 (stale TLB/PCID translation across a
 * remapped VA) and H2 (the DSO cache serves a wrong/stale page for a DSO
 * page).
 *
 * Each round:
 *   1. dlopen("/usr/lib/libXdamage.so.1", RTLD_NOW|RTLD_LOCAL),
 *      dlsym("XDamageCreate"), hash every readable page of every newly
 *      loaded object against pread() of the backing file at the same
 *      offsets (segment geometry from dl_iterate_phdr, page list also
 *      cross-checked against a hand-parsed /proc/self/maps), dlclose.
 *   2. Same for libbrotlicommon.so.1 / "BrotliTransformDictionaryWord".
 *
 * A page that differs from the file is a DLCHURN_MISMATCH. Two failure
 * shapes are distinguished by the per-mismatch diagnostics:
 *   - stale translation: the page still holds bytes of a *previous*
 *     occupant of that VA. DLCHURN_ALIAS compares against the hash
 *     recorded at the same VA in the previous round.
 *   - DSO-cache mix-up: the page holds a different offset of a file.
 *     DLCHURN_NEIGHBOUR compares against pread at +/- one page, and
 *     DLCHURN_FRESH re-maps the page (it can come back from the same cache
 *     frame, which tells cache-level corruption from a bad PTE).
 *
 * Bounded: 20 rounds, fixed buffers, per-round page cap, 45s alarm
 * watchdog. Output goes to /dev/ttyS0 (AGENTS.md section 0a), so the test
 * harness on COM1 sees every marker.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <setjmp.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define PAGE_SZ 4096UL
#define ROUNDS 20
#define MAX_OBJ 64
#define MAX_SEG 12
#define MAX_MAPS 1024
#define MAPS_BUF_CAP (256 * 1024)
#define ALIAS_SLOTS 8192
#define PAGE_CAP_CHURN 8192 /* per dlopen: 32 MiB hashed */
#define MAX_MISMATCH_DIAG 8
#define NAME_LEN 192

static int failures;
static int open_fails;
static int sym_fails;
static int mismatches;
static int map_offs;
static int faults;

static void out(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    fflush(stdout);
}

/* ---- watchdog ---------------------------------------------------------- */

static volatile sig_atomic_t g_round;

static void watchdog(int sig) {
    (void)sig;
    char b[80];
    int n = snprintf(b, sizeof b, "DLCHURN_TIMEOUT round=%d\n", (int)g_round);
    if (n > 0) {
        ssize_t w = write(1, b, (size_t)n);
        (void)w;
    }
    _exit(3);
}

/* ---- fault guard around reads of the library's pages ------------------- */

static sigjmp_buf g_jmp;
static volatile sig_atomic_t g_guarding;
static volatile unsigned long g_guard_va;

static void fault_handler(int sig) {
    if (g_guarding) {
        char b[128];
        int n = snprintf(b, sizeof b, "DLCHURN_FAULT sig=%d va=0x%lx\n", sig,
                         g_guard_va);
        if (n > 0) {
            ssize_t w = write(1, b, (size_t)n);
            (void)w;
        }
        g_guarding = 0;
        siglongjmp(g_jmp, 1);
    }
    _exit(4);
}

static int guarded_copy(unsigned long va, unsigned char *dst) {
    g_guard_va = va;
    if (sigsetjmp(g_jmp, 1) != 0)
        return -1;
    g_guarding = 1;
    memcpy(dst, (const void *)va, PAGE_SZ);
    g_guarding = 0;
    return 0;
}

/* ---- FNV-1a ------------------------------------------------------------- */

static unsigned long long fnv(const unsigned char *p, size_t n) {
    unsigned long long h = 1469598103934665603ULL;
    for (size_t i = 0; i < n; i++) {
        h ^= p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

/* ---- per-VA alias table (direct mapped, previous round kept) ------------ */

struct alias {
    unsigned long va;
    unsigned long file_off;
    unsigned long long mem_h;
    unsigned long long file_h;
    int round;
    int valid;
    char lib[48];
};

static struct alias aliases_cur[ALIAS_SLOTS];
static struct alias aliases_prev[ALIAS_SLOTS];

/* ---- loaded objects (dl_iterate_phdr) ----------------------------------- */

struct seg {
    unsigned long va_start; /* page aligned */
    unsigned long file_off; /* page aligned */
    unsigned long len;
    int prot; /* PF_* */
};

struct obj {
    char name[NAME_LEN];
    unsigned long base;
    int nseg;
    struct seg seg[MAX_SEG];
    unsigned long relro_start;
    unsigned long relro_end;
    int has_relro;
};

static struct obj objs[MAX_OBJ];
static int nobj;

static char initial_names[MAX_OBJ][NAME_LEN];
static int n_initial;

static int gather_cb(struct dl_phdr_info *info, size_t sz, void *data) {
    (void)sz;
    (void)data;
    if (nobj >= MAX_OBJ)
        return 0;
    struct obj *o = &objs[nobj++];
    memset(o, 0, sizeof *o);
    snprintf(o->name, sizeof o->name, "%s",
             info->dlpi_name && info->dlpi_name[0] ? info->dlpi_name
                                                   : "[main]");
    o->base = (unsigned long)info->dlpi_addr;
    for (int i = 0; i < info->dlpi_phnum; i++) {
        const ElfW(Phdr) *ph = &info->dlpi_phdr[i];
        if (ph->p_type == PT_LOAD && o->nseg < MAX_SEG) {
            unsigned long va = o->base + (unsigned long)ph->p_vaddr;
            unsigned long pad = va & (PAGE_SZ - 1);
            struct seg *s = &o->seg[o->nseg++];
            s->va_start = va & ~(PAGE_SZ - 1);
            s->file_off = ((unsigned long)ph->p_offset) & ~(PAGE_SZ - 1);
            s->len = (unsigned long)ph->p_filesz + pad;
            s->prot = ph->p_flags;
        } else if (ph->p_type == PT_GNU_RELRO) {
            o->has_relro = 1;
            o->relro_start = o->base + (unsigned long)ph->p_vaddr;
            o->relro_end = o->relro_start + (unsigned long)ph->p_memsz;
        }
    }
    return 0;
}

static void gather_objects(void) {
    nobj = 0;
    dl_iterate_phdr(gather_cb, NULL);
}

static void snapshot_initial(void) {
    gather_objects();
    n_initial = nobj;
    for (int i = 0; i < nobj; i++)
        memcpy(initial_names[i], objs[i].name, NAME_LEN);
}

static int name_in_initial(const char *n) {
    for (int i = 0; i < n_initial; i++)
        if (strcmp(initial_names[i], n) == 0)
            return 1;
    return 0;
}

static int object_present(const char *needle) {
    gather_objects();
    for (int i = 0; i < nobj; i++)
        if (strstr(objs[i].name, needle))
            return 1;
    return 0;
}

static int obj_owns_range(const struct obj *o, unsigned long s,
                          unsigned long e) {
    for (int i = 0; i < o->nseg; i++) {
        unsigned long ss = o->seg[i].va_start;
        unsigned long ee = ss + o->seg[i].len;
        if (s < ee && e > ss)
            return 1;
    }
    return 0;
}

/* phdr-derived file offset for `va`, preferring a segment whose geometry
 * agrees with `maps_off` (adjacent PT_LOADs can share a page). Returns
 * (unsigned long)-1 when no segment covers va. */
static unsigned long obj_file_off(const struct obj *o, unsigned long va,
                                  unsigned long maps_off) {
    unsigned long first = (unsigned long)-1;
    for (int i = 0; i < o->nseg; i++) {
        const struct seg *s = &o->seg[i];
        if (va >= s->va_start && va < s->va_start + s->len) {
            unsigned long cand = s->file_off + (va - s->va_start);
            if (cand == maps_off)
                return cand;
            if (first == (unsigned long)-1)
                first = cand;
        }
    }
    return first;
}

/* True if a page is legitimately modified after load: inside a writable
 * PT_LOAD (relocations) or the GNU_RELRO range (relocated then mprotect'd
 * read-only). Such pages must never be compared against the file. */
static int page_modified(const struct obj *o, unsigned long va) {
    unsigned long end = va + PAGE_SZ;
    if (o->has_relro && va < o->relro_end && end > o->relro_start)
        return 1;
    for (int i = 0; i < o->nseg; i++)
        if ((o->seg[i].prot & PF_W) && va < o->seg[i].va_start + o->seg[i].len &&
            end > o->seg[i].va_start)
            return 1;
    return 0;
}

/* ---- /proc/self/maps ---------------------------------------------------- */

struct mapent {
    unsigned long start, end, off;
    char perms[8];
    unsigned long ino;
    char path[160];
};

static char maps_buf[MAPS_BUF_CAP];

static int read_maps_raw(void) {
    int fd = open("/proc/self/maps", O_RDONLY);
    if (fd < 0)
        return -1;
    size_t n = 0;
    while (n + 1 < MAPS_BUF_CAP) {
        ssize_t r = read(fd, maps_buf + n, MAPS_BUF_CAP - 1 - n);
        if (r < 0) {
            if (errno == EINTR)
                continue;
            break;
        }
        if (r == 0)
            break;
        n += (size_t)r;
    }
    close(fd);
    maps_buf[n] = 0;
    return (int)n;
}

static int parse_maps(struct mapent *ents, int max) {
    if (read_maps_raw() <= 0)
        return 0;
    int cnt = 0;
    char *p = maps_buf;
    while (*p && cnt < max) {
        char *nl = strchr(p, '\n');
        if (!nl)
            break;
        *nl = 0;
        unsigned long s, e, o, ino;
        unsigned dm, dn;
        char perms[8];
        int pos = 0;
        int m = sscanf(p, "%lx-%lx %7s %lx %x:%x %lu %n", &s, &e, perms, &o, &dm,
                       &dn, &ino, &pos);
        if (m >= 7) {
            struct mapent *me = &ents[cnt++];
            me->start = s;
            me->end = e;
            me->off = o;
            snprintf(me->perms, sizeof me->perms, "%s", perms);
            me->ino = ino;
            me->path[0] = 0;
            if (pos > 0) {
                char *q = p + pos;
                while (*q == ' ')
                    q++;
                snprintf(me->path, sizeof me->path, "%s", q);
            }
        }
        p = nl + 1;
    }
    return cnt;
}

/* ---- page comparison --------------------------------------------------- */

static unsigned char membuf[PAGE_SZ];
static unsigned char filebuf[PAGE_SZ];
static unsigned char tmpbuf[PAGE_SZ];
static int diag_count;
static int map_off_prints;

static void record_alias(unsigned long va, unsigned long off,
                         unsigned long long mh, unsigned long long fh,
                         int round, const char *lib) {
    struct alias *a = &aliases_cur[(va >> 12) & (ALIAS_SLOTS - 1)];
    a->valid = 1;
    a->va = va;
    a->file_off = off;
    a->mem_h = mh;
    a->file_h = fh;
    a->round = round;
    snprintf(a->lib, sizeof a->lib, "%s", lib);
}

static void mismatch_diag(int round, const char *lib, int fd,
                          unsigned long va, unsigned long off,
                          unsigned long long mh, unsigned long long fh) {
    int first = -1;
    for (int i = 0; i < (int)PAGE_SZ; i++) {
        if (membuf[i] != filebuf[i]) {
            first = i;
            break;
        }
    }
    out("DLCHURN_MISMATCH round=%d va=0x%lx file=0x%lx lib=%s first=0x%x "
        "mem=%02x file=%02x\n",
        round, va, off, lib, first, first >= 0 ? membuf[first] : 0,
        first >= 0 ? filebuf[first] : 0);

    if (diag_count >= MAX_MISMATCH_DIAG)
        return;
    diag_count++;

    /* Re-read: a transient stale entry may refill correctly. */
    if (guarded_copy(va, tmpbuf) == 0) {
        unsigned long long rh = fnv(tmpbuf, PAGE_SZ);
        out("DLCHURN_RECHECK va=0x%lx same_mem=%d eq_file=%d\n", va,
            rh == mh, rh == fh);
    }

    /* +-1 page: a cache key/offset skew shows as a neighbour match. */
    const long deltas[2] = {-(long)PAGE_SZ, (long)PAGE_SZ};
    for (int i = 0; i < 2; i++) {
        long no = (long)off + deltas[i];
        if (no < 0)
            continue;
        ssize_t r = pread(fd, tmpbuf, PAGE_SZ, (off_t)no);
        if (r <= 0)
            continue;
        memset(tmpbuf + r, 0, PAGE_SZ - (size_t)r);
        out("DLCHURN_NEIGHBOUR va=0x%lx delta=%ld match_mem=%d\n", va,
            deltas[i], fnv(tmpbuf, PAGE_SZ) == mh);
    }

    /* Fresh mmap of the same page: if it also differs from the file the
     * DSO cache itself is handing out the wrong frame; if it matches the
     * file, the library's PTE/TLB entry is the suspect. */
    void *fm = mmap(NULL, PAGE_SZ, PROT_READ, MAP_PRIVATE, fd, (off_t)off);
    if (fm != MAP_FAILED) {
        unsigned long long fh2 = fnv((const unsigned char *)fm, PAGE_SZ);
        out("DLCHURN_FRESH va=0x%lx file_match=%d mem_match=%d\n", va,
            fh2 == fh, fh2 == mh);
        munmap(fm, PAGE_SZ);
    }

    /* Previous round at this VA: did the page keep the old occupant's
     * bytes across a dlclose/dlopen? cross_lib=1 means the previous
     * occupant was a different object, i.e. a mem hit is stale state and
     * not a legitimate re-map of the same library. */
    struct alias *pa = &aliases_prev[(va >> 12) & (ALIAS_SLOTS - 1)];
    if (pa->valid && pa->va == va) {
        out("DLCHURN_ALIAS va=0x%lx prev_round=%d prev_lib=%s cross_lib=%d "
            "mem_eq_prev_mem=%d mem_eq_prev_file=%d\n",
            va, pa->round, pa->lib, strcmp(pa->lib, lib) != 0,
            mh == pa->mem_h, mh == pa->file_h);
    }
}

static void compare_page(int round, const char *lib, int fd,
                         unsigned long long fsize, unsigned long va,
                         unsigned long off) {
    if (off >= fsize)
        return;
    int slot = (int)((va >> 12) & (ALIAS_SLOTS - 1));
    struct alias *cur = &aliases_cur[slot];
    if (cur->valid && cur->va == va && cur->round == round &&
        cur->file_off == off)
        return; /* already checked this page this round */

    if (guarded_copy(va, membuf) != 0) {
        faults++;
        failures++;
        record_alias(va, off, 0, 0, round, lib);
        return;
    }
    unsigned long long mh = fnv(membuf, PAGE_SZ);

    ssize_t r = pread(fd, filebuf, PAGE_SZ, (off_t)off);
    if (r < 0) {
        out("DLCHURN_PREAD_ERR va=0x%lx file=0x%lx errno=%d\n", va, off,
            errno);
        return;
    }
    memset(filebuf + r, 0, PAGE_SZ - (size_t)r);
    unsigned long long fh = fnv(filebuf, PAGE_SZ);

    if (mh != fh) {
        mismatches++;
        failures++;
        mismatch_diag(round, lib, fd, va, off, mh, fh);
    }
    record_alias(va, off, mh, fh, round, lib);
}

/* ---- per-object verification ------------------------------------------ */

static void verify_object_phdr(int round, struct obj *o, int *pages) {
    int fd = open(o->name, O_RDONLY);
    if (fd < 0) {
        out("DLCHURN_OBJ_OPEN lib=%s errno=%d\n", o->name, errno);
        return;
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(fd);
        return;
    }
    out("DLCHURN_OBJ round=%d lib=%s base=0x%lx segs=%d size=%lld\n", round,
        o->name, o->base, o->nseg, (long long)st.st_size);
    for (int i = 0; i < o->nseg; i++) {
        struct seg *s = &o->seg[i];
        if (!(s->prot & PF_R) || (s->prot & PF_W))
            continue;
        for (unsigned long k = 0; k < s->len; k += PAGE_SZ) {
            if (*pages >= PAGE_CAP_CHURN)
                goto done;
            unsigned long va = s->va_start + k;
            unsigned long off = s->file_off + k;
            if (page_modified(o, va))
                continue;
            compare_page(round, o->name, fd, (unsigned long long)st.st_size,
                         va, off);
            (*pages)++;
        }
    }
done:
    close(fd);
}

static void verify_object_maps(int round, struct obj *o, struct mapent *ents,
                               int nents, int verbose, int *pages) {
    int fd = -1;
    struct stat st;
    for (int i = 0; i < nents; i++) {
        struct mapent *e = &ents[i];
        if (e->perms[0] != 'r')
            continue;
        if (!obj_owns_range(o, e->start, e->end))
            continue;
        if (fd < 0) {
            fd = open(o->name, O_RDONLY);
            if (fd < 0 || fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
                if (fd >= 0)
                    close(fd);
                return;
            }
        }
        if (verbose)
            out("DLCHURN_MAPS round=%d lib=%s va=0x%lx-0x%lx off=0x%lx "
                "perms=%s ino=%lu path=%s\n",
                round, o->name, e->start, e->end, e->off, e->perms, e->ino,
                e->path[0] ? e->path : "-");
        for (unsigned long va = e->start; va < e->end; va += PAGE_SZ) {
            if (*pages >= PAGE_CAP_CHURN)
                goto done;
            unsigned long moff = e->off + (va - e->start);
            unsigned long poff = obj_file_off(o, va, moff);
            if (poff != (unsigned long)-1 && poff != moff) {
                map_offs++;
                if (map_off_prints < 12) {
                    map_off_prints++;
                    out("DLCHURN_MAPS_OFF round=%d lib=%s va=0x%lx maps=0x%lx "
                        "phdr=0x%lx perms=%s\n",
                        round, o->name, va, moff, poff, e->perms);
                }
                moff = poff; /* hash the loader-owned geometry, not maps */
            }
            if (page_modified(o, va))
                continue;
            compare_page(round, o->name, fd, (unsigned long long)st.st_size,
                         va, moff);
            (*pages)++;
        }
    }
done:
    if (fd >= 0)
        close(fd);
}

static void verify_round(int round, int verbose) {
    gather_objects();
    struct mapent ents[MAX_MAPS];
    int nents = parse_maps(ents, MAX_MAPS);
    if (nents == 0)
        out("DLCHURN_MAPS_EMPTY round=%d\n", round);
    int empty_path = 0;
    for (int i = 0; i < nents; i++)
        if (!ents[i].path[0])
            empty_path++;
    int newobjs = 0;
    int pages = 0;
    for (int i = 0; i < nobj; i++) {
        if (name_in_initial(objs[i].name))
            continue;
        newobjs++;
        verify_object_phdr(round, &objs[i], &pages);
        verify_object_maps(round, &objs[i], ents, nents, verbose && round == 1,
                           &pages);
    }
    out("DLCHURN_MAPS_SUM round=%d entries=%d empty_path=%d new_objs=%d "
        "pages=%d\n",
        round, nents, empty_path, newobjs, pages);
}

/* ---- one dlopen/dlsym/verify/dlclose cycle ------------------------------ */

/* A statically linked binary that dlopen()s pays for a fresh copy of the
 * shared libc/ld on every cycle; glibc's second dlopen after that copy was
 * unloaded takes tens of seconds (measured on the host: >60s, vs 0.001s
 * when the copy stays). Pin the loader + libc once, before the initial
 * object snapshot, so the round churn only maps/unmaps the X/brotli
 * groups and the pinned copies stay out of the verified set. */
static void *dlopen_first(const char *const *paths, int n) {
    for (int i = 0; i < n; i++)
        if (access(paths[i], R_OK) == 0 || strchr(paths[i], '/') == NULL) {
            void *h = dlopen(paths[i], RTLD_NOW | RTLD_GLOBAL);
            if (h)
                return h;
        }
    return NULL;
}

static void pin_loader_libc(void) {
    static const char *const libc_paths[] = {"libc.so.6", "/lib/libc.so.6",
                                            "/usr/lib/libc.so.6"};
    static const char *const ld_paths[] = {"ld-linux-x86-64.so.2",
                                          "/lib64/ld-linux-x86-64.so.2",
                                          "/lib/ld-linux-x86-64.so.2"};
    void *lc = dlopen_first(libc_paths, 3);
    void *ld = dlopen_first(ld_paths, 3);
    out("DLCHURN_PIN libc=%p ld=%p ok=%d\n", lc, ld, (lc && ld) ? 1 : 0);
}

static void churn_one(int round, const char *libpath, const char *basename,
                      const char *symname) {
    char cands[3][256];
    snprintf(cands[0], sizeof cands[0], "%s", libpath);
    snprintf(cands[1], sizeof cands[1], "/lib/%s", basename);
    snprintf(cands[2], sizeof cands[2], "%s", basename);
    /* Exactly one dlopen attempt: a retry after a failed one could paper
     * over the very stale state this probe looks for. */
    const char *chosen = NULL;
    for (int i = 0; i < 3; i++) {
        if (access(cands[i], R_OK) == 0) {
            chosen = cands[i];
            break;
        }
    }
    if (!chosen)
        chosen = cands[2]; /* bare soname: let the loader search */
    void *h = dlopen(chosen, RTLD_NOW | RTLD_LOCAL);
    if (!h) {
        const char *err = dlerror();
        open_fails++;
        failures++;
        out("DLCHURN_OPEN round=%d lib=%s ok=0 path=%s err=%s\n", round,
            basename, chosen, err ? err : "?");
        return;
    }
    out("DLCHURN_OPEN round=%d lib=%s ok=1 path=%s handle=%p\n", round,
        basename, chosen, h);

    dlerror();
    void *s = dlsym(h, symname);
    const char *serr = s ? NULL : dlerror();
    out("DLCHURN_SYM round=%d lib=%s sym=%s ok=%d%s%s\n", round, basename,
        symname, s ? 1 : 0, serr ? " err=" : "", serr ? serr : "");
    if (!s) {
        sym_fails++;
        failures++;
    }

    verify_round(round, 1);

    dlclose(h);
    int gone = !object_present(basename);
    out("DLCHURN_UNLOAD round=%d lib=%s gone=%d\n", round, basename, gone);
}

/* ---- main -------------------------------------------------------------- */

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }

    signal(SIGALRM, watchdog);
    alarm(45);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = fault_handler;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = SA_NODEFER;
    sigaction(SIGSEGV, &sa, NULL);
    sigaction(SIGBUS, &sa, NULL);

    out("DLCHURN_START rounds=%d pid=%d\n", ROUNDS, (int)getpid());
    pin_loader_libc();
    snapshot_initial();

    for (int round = 1; round <= ROUNDS; round++) {
        g_round = round;
        churn_one(round, "/usr/lib/libXdamage.so.1", "libXdamage.so.1",
                  "XDamageCreate");
        churn_one(round, "/usr/lib/libbrotlicommon.so.1",
                  "libbrotlicommon.so.1", "BrotliTransformDictionaryWord");
        // libstdc++ is the IFUNC 'Relink' victim: a wrong page here would
        // garble its dynamic section or the memset reference.
        churn_one(round, "/usr/lib/libstdc++.so.6", "libstdc++.so.6",
                  "_ZNSt6localeC1Ev");
        memcpy(aliases_prev, aliases_cur, sizeof aliases_cur);
        memset(aliases_cur, 0, sizeof aliases_cur);
    }

    alarm(0);
    out("DLCHURN_DONE rounds=%d failures=%d open_fail=%d sym_fail=%d "
        "mismatch=%d map_off=%d faults=%d\n",
        ROUNDS, failures, open_fails, sym_fails, mismatches, map_offs, faults);
    if (failures == 0)
        out("DLCHURN_PASS rounds=%d\n", ROUNDS);
    else
        out("DLCHURN_FAIL rounds=%d failures=%d\n", ROUNDS, failures);
    return failures ? 1 : 0;
}
