/* alsa_core_probe: exercise the new ALSA sound core (drivers/sound)
 * through libasound: ctl card info, playback hw_params + write/drain,
 * capture hw_params + read. Prints machine-checkable markers. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <unistd.h>
#include <alsa/asoundlib.h>

static int failures;

static void check(const char *name, int ok) {
    printf("ALSA_CORE %s %s\n", ok ? "PASS" : "FAIL", name);
    fflush(stdout);
    if (!ok) failures++;
}

static snd_pcm_t *open_params(snd_pcm_stream_t stream, const char *tag) {
    snd_pcm_t *h = NULL;
    printf("ALSA_CORE snd_pcm_open enter stream=%d tag=%s\n", (int)stream, tag);
    fflush(stdout);
    int err = snd_pcm_open(&h, "hw:0,0", stream, 0);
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

int main(void) {
    alarm(60);
    setvbuf(stdout, NULL, _IONBF, 0);

    /* ctl: card info */
    snd_ctl_t *ctl = NULL;
    int err = snd_ctl_open(&ctl, "hw:0", 0);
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
