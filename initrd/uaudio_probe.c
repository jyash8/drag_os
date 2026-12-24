/* uaudio_probe: verify the USB audio class driver
 * (crates/kernel/src/drivers/usb/uaudio.rs) through the ALSA sound core,
 * using only the raw ALSA UAPI (no libasound, so the probe is static).
 *
 * QEMU is started with DRAGOS_USB_AUDIO=1 (crates/tools/src/qemu.rs adds
 * `-device usb-audio` to the xHCI bus), so the guest should see a USB
 * Audio Class 1 device registering its own sound card with a playback
 * (and capture) PCM.
 *
 * What it does:
 *   1. enumerates /dev/snd (readdir) and scans /dev/snd/controlC0..31,
 *      printing every card's control-device info and selecting the card
 *      whose id/driver is USB (card N discovery - registration order is
 *      not assumed: AC97 is card 0 on every boot and USB registers late);
 *   2. opens /dev/snd/pcmC<N>D0p, queries the supported hw params
 *      (HW_REFINE), then asks for 48 kHz S16 stereo (44.1 kHz / the
 *      queried minimum rate and channel count if the device cannot do
 *      that), calls HW_PARAMS and prints the negotiated setup;
 *   3. writes a short silence buffer through SNDRV_PCM_IOCTL_WRITEI_FRAMES
 *      (not write(2): the VFS PCM write arm passes bytes to a frames-based
 *      transfer) and drains it;
 *   4. opens /dev/snd/controlC<N> and reads whatever mixer elements the
 *      card exposes (the USB Feature Unit elements are optional - the
 *      driver indexes them but ctl.rs may not expose any yet), printing
 *      count/name/type/value for each.
 *
 * Markers (grep-able from the serial log):
 *   UAUDIO_SND_ENTRY <name>
 *   UAUDIO_CARD_INFO n=<n> id=<id> driver=<driver> name=<name>
 *   UAUDIO_CARD n=<n>
 *   UAUDIO_HW_QUERY formats=<hex> rate=[<lo> <hi>] channels=[<lo> <hi>] ...
 *   UAUDIO_PARAMS ok rate=<r> ch=<c> fmt=<f> period=<frames> buffer=<frames>
 *   UAUDIO_WRITE ok frames=<n>
 *   UAUDIO_DRAIN ok
 *   UAUDIO_CTL elements=<n> [elem numid=.. name=.. type=.. value=..]
 *   UAUDIO_PASS                    (all mandatory stages passed)
 *   UAUDIO_FAIL <stage> errno=<e> (<str>)   (first failure, then done)
 *   UAUDIO_DONE failures=<n>
 *
 * Host self-check (no /dev/snd, no /dev/ttyS0): the probe prints the
 * no-device path and exits 1 without crashing:
 *   gcc -O2 -Wall -Wextra initrd/uaudio_probe.c -o /tmp/uaudio_probe
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include <sound/asound.h>

#define MAX_CARDS 32

static int failures;

static void fail(const char *stage) {
    printf("UAUDIO_FAIL %s errno=%d (%s)\n", stage, errno, strerror(errno));
    fflush(stdout);
    failures++;
}

/* AGENTS.md 0a: program stdout (the VT TtyDevice) never reaches COM1, the
 * harness's only input, so the probe writes to the serial port itself. */
static void redirect_serial(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2) close(fd);
    }
}

/* ---------------- hw params helpers (ALSA UAPI, no libasound) ------------ */

static struct snd_interval *iv(struct snd_pcm_hw_params *p, unsigned k) {
    return &p->intervals[k - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
}

/* snd_pcm_hw_params_any: every mask all-ones, every interval [0, UINT_MAX]. */
static void hw_params_any(struct snd_pcm_hw_params *p) {
    memset(p, 0, sizeof(*p));
    for (unsigned k = SNDRV_PCM_HW_PARAM_FIRST_MASK;
         k <= SNDRV_PCM_HW_PARAM_LAST_MASK; k++)
        memset(&p->masks[k], 0xff, sizeof(p->masks[k]));
    for (unsigned k = SNDRV_PCM_HW_PARAM_FIRST_INTERVAL;
         k <= SNDRV_PCM_HW_PARAM_LAST_INTERVAL; k++) {
        struct snd_interval *i = iv(p, k);
        i->min = 0;
        i->max = UINT_MAX;
        i->openmin = 0;
        i->openmax = 0;
        i->integer = 0;
        i->empty = 0;
    }
    p->info = ~0u;
    p->msbits = ~0u;
    p->rate_num = ~0u;
    p->rate_den = ~0u;
    p->fifo_size = ~0u;
}

static int mask_test(const struct snd_mask *m, unsigned v) {
    if (v >= SNDRV_MASK_MAX) return 0;
    return (m->bits[v / 32] >> (v % 32)) & 1u;
}

static int mask_first(const struct snd_mask *m) {
    for (unsigned w = 0; w < sizeof(m->bits) / sizeof(m->bits[0]); w++)
        if (m->bits[w]) return (int)(w * 32 + __builtin_ctz(m->bits[w]));
    return -1;
}

static void mask_single(struct snd_mask *m, unsigned v) {
    memset(m, 0, sizeof(*m));
    m->bits[v / 32] = 1u << (v % 32);
}

static void interval_single(struct snd_interval *i, unsigned v) {
    i->min = i->max = v;
    i->openmin = 0;
    i->openmax = 0;
    i->integer = 1;
    i->empty = 0;
}

/* Bytes per sample for the formats the sound core can hand out. The probe
 * asks for S16_LE first; the fallbacks cover whatever the device reports. */
static unsigned sample_bytes(unsigned fmt) {
    switch (fmt) {
    case SNDRV_PCM_FORMAT_S8:
    case SNDRV_PCM_FORMAT_U8:
        return 1;
    case SNDRV_PCM_FORMAT_S16_LE:
    case SNDRV_PCM_FORMAT_S16_BE:
    case SNDRV_PCM_FORMAT_U16_LE:
    case SNDRV_PCM_FORMAT_U16_BE:
        return 2;
    case SNDRV_PCM_FORMAT_S24_3LE:
    case SNDRV_PCM_FORMAT_S24_3BE:
        return 3;
    case SNDRV_PCM_FORMAT_S24_LE:
    case SNDRV_PCM_FORMAT_S32_LE:
        return 4;
    default:
        return 2;
    }
}

/* ---------------- card discovery ----------------------------------------- */

/* List /dev/snd. The ALSA nodes are resolved by the kernel at lookup time
 * (fs/mod.rs lookup_snd) and /dev/snd itself is a plain directory, so the
 * listing may be empty even with cards registered - it is informational,
 * the scan below is what actually finds the card. */
static void scan_snd_dir(int *pcm_cards, int *npcm) {
    DIR *d = opendir("/dev/snd");
    if (!d) {
        printf("UAUDIO_SND_DIR absent errno=%d\n", errno);
        fflush(stdout);
        return;
    }
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
        if (e->d_name[0] == '.' &&
            (e->d_name[1] == 0 || (e->d_name[1] == '.' && e->d_name[2] == 0)))
            continue;
        printf("UAUDIO_SND_ENTRY %s\n", e->d_name);
        int card, dev;
        char tail;
        if (sscanf(e->d_name, "pcmC%dD%d%c", &card, &dev, &tail) == 3 &&
            tail == 'p' && dev == 0 && card >= 0 && card < MAX_CARDS &&
            *npcm < MAX_CARDS)
            pcm_cards[(*npcm)++] = card;
    }
    closedir(d);
    fflush(stdout);
}

/* Read card info from /dev/snd/controlC<n>. Returns 0 and fills the strings
 * when the control node exists, -1 otherwise. */
static int card_info(int n, char *id, size_t idlen, char *driver,
                     size_t drvlen, char *name, size_t namelen) {
    char path[64];
    snprintf(path, sizeof(path), "/dev/snd/controlC%d", n);
    int fd = open(path, O_RDWR);
    if (fd < 0) return -1;
    struct snd_ctl_card_info info;
    memset(&info, 0, sizeof(info));
    int r = ioctl(fd, SNDRV_CTL_IOCTL_CARD_INFO, &info);
    close(fd);
    if (r < 0) return -1;
    snprintf(id, idlen, "%s", (const char *)info.id);
    snprintf(driver, drvlen, "%s", (const char *)info.driver);
    snprintf(name, namelen, "%s", (const char *)info.name);
    return 0;
}

/* Walk every controlC<n> the kernel resolves and pick the USB audio card.
 * pcm_cards (from the /dev/snd listing) is tried first, then the rest. */
static int find_usb_card(const int *pcm_cards, int npcm) {
    int order[MAX_CARDS];
    int n = 0;
    for (int i = 0; i < npcm && n < MAX_CARDS; i++) order[n++] = pcm_cards[i];
    for (int c = 0; c < MAX_CARDS && n < MAX_CARDS; c++) {
        int seen = 0;
        for (int i = 0; i < npcm; i++)
            if (pcm_cards[i] == c) seen = 1;
        if (!seen) order[n++] = c;
    }
    int usb = -1;
    for (int i = 0; i < n; i++) {
        int c = order[i];
        char id[16], drv[16], nm[32];
        if (card_info(c, id, sizeof(id), drv, sizeof(drv), nm, sizeof(nm)) < 0)
            continue;
        printf("UAUDIO_CARD_INFO n=%d id=%s driver=%s name=%s\n", c, id, drv,
               nm);
        fflush(stdout);
        if (usb < 0 && (strcmp(id, "USB") == 0 || strncmp(drv, "USB", 3) == 0))
            usb = c;
    }
    return usb;
}

/* ---------------- PCM playback ------------------------------------------- */

static int probe_pcm(int card) {
    char path[64];
    snprintf(path, sizeof(path), "/dev/snd/pcmC%dD0p", card);
    int fd = open(path, O_RDWR);
    if (fd < 0) {
        fail("open-playback");
        return -1;
    }
    printf("UAUDIO_PCM_OPEN path=%s\n", path);
    fflush(stdout);

    struct snd_pcm_hw_params p;
    hw_params_any(&p);
    p.rmask = ~0u; /* refine everything, like alsa-lib's hw_refine */
    if (ioctl(fd, SNDRV_PCM_IOCTL_HW_REFINE, &p) < 0) {
        fail("hw-refine");
        close(fd);
        return -1;
    }
    const struct snd_interval *rate_iv = iv(&p, SNDRV_PCM_HW_PARAM_RATE);
    const struct snd_interval *ch_iv = iv(&p, SNDRV_PCM_HW_PARAM_CHANNELS);
    const struct snd_interval *pb_iv = iv(&p, SNDRV_PCM_HW_PARAM_PERIOD_BYTES);
    const struct snd_interval *bb_iv = iv(&p, SNDRV_PCM_HW_PARAM_BUFFER_BYTES);
    printf("UAUDIO_HW_QUERY formats=0x%08x%08x rate=[%u %u] channels=[%u %u] "
           "period_bytes=[%u %u] buffer_bytes_max=%u\n",
           p.masks[SNDRV_PCM_HW_PARAM_FORMAT].bits[1],
           p.masks[SNDRV_PCM_HW_PARAM_FORMAT].bits[0], rate_iv->min,
           rate_iv->max, ch_iv->min, ch_iv->max, pb_iv->min, pb_iv->max,
           bb_iv->max);
    fflush(stdout);

    /* Pick the requested setup from what the device said it supports:
     * 48 kHz S16 stereo when possible, else the queried bounds. The rate
     * interval can be the [min, max] hull of a *discrete* rate mask, so a
     * value inside the interval is not necessarily in the mask: HW_PARAMS
     * is retried with the queried minimum rate if the preferred one is
     * rejected. */
    unsigned fmt = mask_test(&p.masks[SNDRV_PCM_HW_PARAM_FORMAT],
                             SNDRV_PCM_FORMAT_S16_LE)
                       ? SNDRV_PCM_FORMAT_S16_LE
                       : (unsigned)mask_first(&p.masks[SNDRV_PCM_HW_PARAM_FORMAT]);
    unsigned ch = (ch_iv->min <= 2 && 2 <= ch_iv->max) ? 2 : ch_iv->min;
    unsigned rates_try[2];
    int nrates = 0;
    rates_try[nrates++] = (rate_iv->min <= 48000 && 48000 <= rate_iv->max)
                              ? 48000
                              : ((rate_iv->min <= 44100 && 44100 <= rate_iv->max)
                                     ? 44100
                                     : rate_iv->min);
    if (rate_iv->min != rates_try[0]) rates_try[nrates++] = rate_iv->min;
    if ((int)fmt < 0 || ch == 0 || rates_try[0] == 0) {
        errno = EINVAL;
        fail("no-usable-format");
        close(fd);
        return -1;
    }

    struct snd_pcm_hw_params q;
    int ok = 0;
    for (int a = 0; a < nrates && !ok; a++) {
        q = p;
        mask_single(&q.masks[SNDRV_PCM_HW_PARAM_ACCESS],
                    SNDRV_PCM_ACCESS_RW_INTERLEAVED);
        mask_single(&q.masks[SNDRV_PCM_HW_PARAM_FORMAT], fmt);
        interval_single(iv(&q, SNDRV_PCM_HW_PARAM_CHANNELS), ch);
        interval_single(iv(&q, SNDRV_PCM_HW_PARAM_RATE), rates_try[a]);
        q.rmask = ~0u;
        if (ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &q) == 0) ok = 1;
    }
    if (!ok) {
        fail("hw-params");
        close(fd);
        return -1;
    }
    unsigned got_rate = iv(&q, SNDRV_PCM_HW_PARAM_RATE)->min;
    unsigned got_ch = iv(&q, SNDRV_PCM_HW_PARAM_CHANNELS)->min;
    unsigned got_fmt = (unsigned)mask_first(&q.masks[SNDRV_PCM_HW_PARAM_FORMAT]);
    unsigned period = iv(&q, SNDRV_PCM_HW_PARAM_PERIOD_SIZE)->min;
    unsigned buffer = iv(&q, SNDRV_PCM_HW_PARAM_BUFFER_SIZE)->min;
    printf("UAUDIO_PARAMS ok rate=%u ch=%u fmt=%u period=%u buffer=%u\n",
           got_rate, got_ch, got_fmt, period, buffer);
    fflush(stdout);

    if (ioctl(fd, SNDRV_PCM_IOCTL_PREPARE) < 0) {
        fail("prepare");
        close(fd);
        return -1;
    }

    /* A short silence buffer: two periods, capped so the probe stays quick
     * (the USB isoc engine consumes at ~1 ms per packet). */
    unsigned frame_bytes = sample_bytes(got_fmt) * got_ch;
    unsigned frames = period ? period * 2 : 2048;
    if (frames > 8192) frames = 8192;
    unsigned char *buf = calloc(frames, frame_bytes);
    if (!buf) {
        fail("calloc");
        close(fd);
        return -1;
    }
    unsigned long done = 0;
    int recovered = 0;
    while (done < frames) {
        struct snd_xferi x;
        memset(&x, 0, sizeof(x));
        x.buf = buf + done * frame_bytes;
        x.frames = frames - done;
        if (ioctl(fd, SNDRV_PCM_IOCTL_WRITEI_FRAMES, &x) < 0) {
            int e = errno;
            if (!recovered && (e == EPIPE || e == ESTRPIPE)) {
                recovered = 1;
                ioctl(fd, SNDRV_PCM_IOCTL_PREPARE);
                continue;
            }
            errno = e;
            fail("writei");
            free(buf);
            close(fd);
            return -1;
        }
        if (x.result <= 0) break;
        done += (unsigned long)x.result;
    }
    free(buf);
    if (done != frames) {
        errno = EIO;
        fail("writei-short");
        close(fd);
        return -1;
    }
    printf("UAUDIO_WRITE ok frames=%lu\n", done);
    fflush(stdout);

    if (ioctl(fd, SNDRV_PCM_IOCTL_DRAIN) < 0) {
        fail("drain");
        close(fd);
        return -1;
    }
    printf("UAUDIO_DRAIN ok\n");
    fflush(stdout);
    close(fd);
    return 0;
}

/* ---------------- control elements (optional) ---------------------------- */

/* Print whatever mixer elements the card exposes. The USB Feature Unit is
 * parsed by uaudio.rs but only reaches /dev/snd/controlC<n> once ctl.rs
 * carries the element variants, so zero elements is a valid answer and NOT
 * a probe failure: this section reports, it does not assert. */
static void list_controls(int card) {
    char path[64];
    snprintf(path, sizeof(path), "/dev/snd/controlC%d", card);
    int fd = open(path, O_RDWR);
    if (fd < 0) {
        printf("UAUDIO_CTL open failed errno=%d\n", errno);
        fflush(stdout);
        return;
    }
    struct snd_ctl_elem_list list;
    memset(&list, 0, sizeof(list));
    if (ioctl(fd, SNDRV_CTL_IOCTL_ELEM_LIST, &list) < 0) {
        printf("UAUDIO_CTL list failed errno=%d\n", errno);
        fflush(stdout);
        close(fd);
        return;
    }
    unsigned count = list.count;
    if (count > 32) count = 32;
    printf("UAUDIO_CTL elements=%u\n", list.count);
    fflush(stdout);
    if (count == 0) {
        close(fd);
        return;
    }
    struct snd_ctl_elem_id ids[32];
    memset(ids, 0, sizeof(ids));
    memset(&list, 0, sizeof(list));
    list.space = count;
    list.pids = ids;
    if (ioctl(fd, SNDRV_CTL_IOCTL_ELEM_LIST, &list) < 0) {
        printf("UAUDIO_CTL ids failed errno=%d\n", errno);
        fflush(stdout);
        close(fd);
        return;
    }
    for (unsigned i = 0; i < list.used && i < count; i++) {
        struct snd_ctl_elem_info info;
        memset(&info, 0, sizeof(info));
        info.id = ids[i];
        if (ioctl(fd, SNDRV_CTL_IOCTL_ELEM_INFO, &info) < 0) continue;
        struct snd_ctl_elem_value val;
        memset(&val, 0, sizeof(val));
        val.id = ids[i];
        long value = -1;
        int have = ioctl(fd, SNDRV_CTL_IOCTL_ELEM_READ, &val) == 0;
        if (have) value = val.value.integer.value[0];
        printf("UAUDIO_CTL elem numid=%u name=%s type=%u count=%u min=%ld "
               "max=%ld value=%ld\n",
               info.id.numid, info.id.name, info.type, info.count,
               info.value.integer.min, info.value.integer.max, value);
        fflush(stdout);
    }
    close(fd);
}

int main(void) {
    redirect_serial();
    setvbuf(stdout, NULL, _IONBF, 0);
    alarm(60);

    printf("UAUDIO_PROBE start\n");
    fflush(stdout);

    int pcm_cards[MAX_CARDS];
    int npcm = 0;
    scan_snd_dir(pcm_cards, &npcm);

    int card = find_usb_card(pcm_cards, npcm);
    if (card < 0) {
        errno = ENODEV;
        fail("no-usb-card");
        printf("UAUDIO_DONE failures=%d\n", failures);
        return 1;
    }
    printf("UAUDIO_CARD n=%d\n", card);
    fflush(stdout);

    probe_pcm(card);
    list_controls(card);

    if (failures) {
        printf("UAUDIO_DONE failures=%d\n", failures);
        return 1;
    }
    printf("UAUDIO_PASS\n");
    return 0;
}
