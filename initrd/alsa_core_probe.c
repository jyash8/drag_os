/* alsa_core_probe: exercise the new ALSA sound core (drivers/sound)
 * through libasound: ctl card info, playback hw_params + write/drain,
 * capture hw_params + read. Prints machine-checkable markers.
 *
 * Card selection: argv[1] (an ALSA card number) or the ALSA_CARD
 * environment variable, default 0. Every hw:X,Y open derives from it
 * (PCM: hw:<card>,0; ctl: hw:<card>). On the test harness boot AC97 is
 * card 0 and virtio-snd registers after it, so `alsa_core_probe 1` (or
 * ALSA_CARD=1) exercises virtio-snd when QEMU was started with
 * DRAGOS_QEMU_SND=1. The capture read is the same path for every card,
 * so the virtio-snd capture substream is covered by the same CAP_READ
 * check as AC97's once the card is selected. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <unistd.h>
#include <alsa/asoundlib.h>

static int failures;
/* Card chosen from argv[1] / ALSA_CARD (default 0) and the ALSA device
 * names derived from it. */
static int card;
static char pcm_dev[32];
static char ctl_dev[32];

static void check(const char *name, int ok) {
    printf("ALSA_CORE %s %s\n", ok ? "PASS" : "FAIL", name);
    fflush(stdout);
    if (!ok) failures++;
}

/* Parse a card number: 0..31 as decimal, -1 on anything else. */
static int parse_card(const char *s) {
    char *end = NULL;
    long v = strtol(s, &end, 10);
    if (end == s || *end != '\0' || v < 0 || v > 31) return -1;
    return (int)v;
}

static snd_pcm_t *open_params(snd_pcm_stream_t stream, const char *tag) {
    snd_pcm_t *h = NULL;
    printf("ALSA_CORE snd_pcm_open enter stream=%d tag=%s dev=%s\n", (int)stream, tag, pcm_dev);
    fflush(stdout);
    int err = snd_pcm_open(&h, pcm_dev, stream, 0);
    printf("ALSA_CORE snd_pcm_open returned err=%d h=%p\n", err, (void *)h);
    fflush(stdout);
    if (err < 0 || !h) {
        printf("ALSA_CORE open %s err=%d (%s)\n", tag, err, snd_strerror(err));
        fflush(stdout);
        return NULL;
    }
    snd_pcm_hw_params_t *p = NULL;
    snd_pcm_hw_params_alloca(&p);
    err = snd_pcm_hw_params_any(h, p);
    if (err < 0) goto fail;
    err = snd_pcm_hw_params_set_access(h, p, SND_PCM_ACCESS_RW_INTERLEAVED);
    if (err < 0) goto fail;
    err = snd_pcm_hw_params_set_format(h, p, SND_PCM_FORMAT_S16_LE);
    if (err < 0) goto fail;
    err = snd_pcm_hw_params_set_channels(h, p, 2);
    if (err < 0) goto fail;
    unsigned int rate = 44100;
    err = snd_pcm_hw_params_set_rate_near(h, p, &rate, NULL);
    if (err < 0) goto fail;
    snd_pcm_uframes_t period = 1024, buffer = 4096;
    err = snd_pcm_hw_params_set_period_size_near(h, p, &period, NULL);
    if (err < 0) goto fail;
    err = snd_pcm_hw_params_set_buffer_size_near(h, p, &buffer);
    if (err < 0) goto fail;
    err = snd_pcm_hw_params(h, p);
    if (err < 0) goto fail;
    printf("ALSA_CORE params %s rate=%u period=%lu buffer=%lu\n", tag, rate,
           (unsigned long)period, (unsigned long)buffer);
    fflush(stdout);
    return h;
fail:
    printf("ALSA_CORE params %s err=%d (%s)\n", tag, err, snd_strerror(err));
    fflush(stdout);
    snd_pcm_close(h);
    return NULL;
}

int main(int argc, char **argv) {
    alarm(60);
    setvbuf(stdout, NULL, _IONBF, 0);

    /* Card argument: argv[1] wins over ALSA_CARD, which wins over 0. */
    const char *card_src = "default";
    if (argc > 1) {
        card = parse_card(argv[1]);
        if (card < 0) {
            printf("ALSA_CORE usage: %s [card] (0..31)\n", argv[0]);
            return 2;
        }
        card_src = "argv";
    } else {
        const char *env = getenv("ALSA_CARD");
        if (env && *env) {
            card = parse_card(env);
            if (card < 0) {
                printf("ALSA_CORE bad ALSA_CARD=%s\n", env);
                return 2;
            }
            card_src = "env";
        }
    }
    snprintf(pcm_dev, sizeof(pcm_dev), "hw:%d,0", card);
    snprintf(ctl_dev, sizeof(ctl_dev), "hw:%d", card);
    printf("ALSA_CORE card=%d source=%s pcm=%s ctl=%s\n", card, card_src, pcm_dev, ctl_dev);
    fflush(stdout);

    /* ctl: card info */
    snd_ctl_t *ctl = NULL;
    int err = snd_ctl_open(&ctl, ctl_dev, 0);
    check("CTL_OPEN", err == 0 && ctl != NULL);
    if (ctl) {
        snd_ctl_card_info_t *info = NULL;
        snd_ctl_card_info_alloca(&info);
        err = snd_ctl_card_info(ctl, info);
        check("CTL_CARDINFO", err == 0);
        if (err == 0) {
            printf("ALSA_CORE card id=%s driver=%s name=%s\n",
                   snd_ctl_card_info_get_id(info),
                   snd_ctl_card_info_get_driver(info),
                   snd_ctl_card_info_get_name(info));
            fflush(stdout);
        }
        snd_ctl_close(ctl);
    }

    /* playback: write one buffer of sine, drain */
    snd_pcm_t *pb = open_params(SND_PCM_STREAM_PLAYBACK, "playback");
    check("PB_PARAMS", pb != NULL);
    if (pb) {
        enum { FRAMES = 4096, CH = 2 };
        short *buf = malloc(FRAMES * CH * sizeof(short));
        for (int i = 0; i < FRAMES; i++) {
            double t = 2.0 * 3.141592653589793 * 440.0 * i / 44100.0;
            short v = (short)(sin(t) * 12000.0);
            buf[i * CH] = v;
            buf[i * CH + 1] = v;
        }
        snd_pcm_sframes_t written = 0;
        while (written < FRAMES) {
            snd_pcm_sframes_t n = snd_pcm_writei(pb, buf + written * CH, FRAMES - written);
            if (n < 0) {
                n = snd_pcm_recover(pb, (int)n, 0);
                if (n < 0) break;
                continue;
            }
            written += n;
        }
        printf("ALSA_CORE pb written=%ld\n", (long)written);
        fflush(stdout);
        check("PB_WRITE", written == FRAMES);
        err = snd_pcm_drain(pb);
        check("PB_DRAIN", err == 0);
        printf("ALSA_CORE pb close enter\n");
        fflush(stdout);
        snd_pcm_close(pb);
        printf("ALSA_CORE pb close returned\n");
        fflush(stdout);
        free(buf);
        printf("ALSA_CORE pb buffer freed\n");
        fflush(stdout);
    }

    /* capture: read one period (bounded loop with progress prints —
     * an unbounded recover loop hid the first capture failure).
     * TEMP-DIAG order swap: open capture BEFORE playback to test whether
     * playback-close state poisons the capture open. */
    printf("ALSA_CORE cap-first open...\n");
    fflush(stdout);
    snd_pcm_t *cap = open_params(SND_PCM_STREAM_CAPTURE, "capture");
    printf("ALSA_CORE cap open done cap=%p\n", (void *)cap);
    fflush(stdout);
    check("CAP_PARAMS", cap != NULL);
    if (cap) {
        enum { FRAMES = 1024, CH = 2 };
        short *buf = malloc(FRAMES * CH * sizeof(short));
        snd_pcm_sframes_t got = 0;
        int tries = 0;
        while (got < FRAMES && tries++ < 200) {
            snd_pcm_sframes_t n = snd_pcm_readi(cap, buf + got * CH, FRAMES - got);
            if (n < 0) {
                printf("ALSA_CORE cap readi err=%ld (%s) try=%d\n", (long)n,
                       snd_strerror((int)n), tries);
                fflush(stdout);
                n = snd_pcm_recover(cap, (int)n, 0);
                if (n < 0) break;
                continue;
            }
            got += n;
            if (tries % 20 == 0) {
                printf("ALSA_CORE cap progress got=%ld try=%d\n", (long)got, tries);
                fflush(stdout);
            }
        }
        printf("ALSA_CORE cap read=%ld first=%d\n", (long)got, got > 0 ? buf[0] : -1);
        fflush(stdout);
        check("CAP_READ", got == FRAMES);
        snd_pcm_close(cap);
        free(buf);
    }

    printf("ALSA_CORE_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
