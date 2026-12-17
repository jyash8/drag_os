/*
 * pcm_test: PCM playback probe.
 *
 * Default (ALSA_CARD unset): legacy OSS /dev/dsp, the AC97 path the
 * `audio_probe` test case expects. Output lines are unchanged.
 *
 * ALSA_CARD=<n> set: play the same tone through the ALSA sound core at
 * hw:<n>,0 instead. Card numbers follow registration order, so on a QEMU
 * boot with every sound device enabled AC97 is 0, HDA is 1 and virtio-snd
 * is 2. This is the only way to address a card other than 0 from a probe:
 * /dev/dsp always means card 0.
 *
 * The ALSA path is compiled in only with -DHAVE_ALSA (and -lasound), so the
 * default static build and its OSS behaviour are untouched.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <math.h>
#include <stdint.h>

#ifdef HAVE_ALSA
#include <alsa/asoundlib.h>
#endif

#define SAMPLE_RATE 44100
#define DURATION_SEC 2
#define FREQ 440.0
#define PI 3.141592653589793

static int16_t sample_at(int i, int rate) {
    double t = (double)i / rate;
    return (int16_t)(sin(2.0 * PI * FREQ * t) * 16384.0);
}

/* Legacy OSS path: /dev/dsp, mono S16. */
static int play_oss(void) {
    int fd = open("/dev/dsp", O_WRONLY);
    if (fd < 0) {
        printf("Failed to open /dev/dsp!\n");
        return 1;
    }

    int total_samples = SAMPLE_RATE * DURATION_SEC;
    int16_t buffer[2048];
    int buf_idx = 0;

    for (int i = 0; i < total_samples; i++) {
        buffer[buf_idx++] = sample_at(i, SAMPLE_RATE);
        if (buf_idx >= 2048) {
            write(fd, buffer, buf_idx * sizeof(int16_t));
            buf_idx = 0;
        }
    }

    if (buf_idx > 0) {
        write(fd, buffer, buf_idx * sizeof(int16_t));
    }

    close(fd);
    return 0;
}

#ifdef HAVE_ALSA
/* ALSA path: stereo S16 through hw:<card>,0. */
static int play_alsa(int card) {
    char dev[32];
    snprintf(dev, sizeof(dev), "hw:%d,0", card);

    snd_pcm_t *h = NULL;
    int err = snd_pcm_open(&h, dev, SND_PCM_STREAM_PLAYBACK, 0);
    if (err < 0) {
        printf("Failed to open %s: %s\n", dev, snd_strerror(err));
        return 1;
    }

    /* 48 kHz first: virtio-snd and HDA advertise exactly that; 44.1 kHz
     * is the fallback for cards that only do the AC97-native rate.
     * soft_resample=1 lets libasound adapt a mismatch. 200 ms latency
     * keeps the ALSA buffer inside the 64 KiB cap every DragOS backend
     * declares. */
    unsigned int rates[2] = {48000, 44100};
    unsigned int rate = 0;
    for (int i = 0; i < 2 && rate == 0; i++) {
        err = snd_pcm_set_params(h, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED,
                                 2, rates[i], 1, 200000);
        if (err >= 0) {
            rate = rates[i];
        }
    }
    if (rate == 0) {
        printf("Failed to configure %s: %s\n", dev, snd_strerror(err));
        snd_pcm_close(h);
        return 1;
    }

    enum { FRAMES = 1024, CH = 2 };
    int16_t buffer[FRAMES * CH];
    int total = rate * DURATION_SEC;
    int done = 0;
    while (done < total) {
        int n = total - done;
        if (n > FRAMES) {
            n = FRAMES;
        }
        for (int i = 0; i < n; i++) {
            int16_t v = sample_at(done + i, rate);
            buffer[i * CH] = v;
            buffer[i * CH + 1] = v;
        }
        snd_pcm_sframes_t w = snd_pcm_writei(h, buffer, n);
        if (w < 0) {
            w = snd_pcm_recover(h, (int)w, 0);
            if (w < 0) {
                printf("Write to %s failed: %s\n", dev, snd_strerror((int)w));
                snd_pcm_close(h);
                return 1;
            }
            continue;
        }
        done += (int)w;
    }

    snd_pcm_drain(h);
    snd_pcm_close(h);
    return 0;
}
#endif /* HAVE_ALSA */

int main(void) {
    const char *card_env = getenv("ALSA_CARD");

    if (card_env != NULL && card_env[0] != '\0') {
#ifdef HAVE_ALSA
        int card = atoi(card_env);
        printf("Playing PCM Audio Test (ALSA hw:%d,0)...\n", card);
        if (play_alsa(card) != 0) {
            return 1;
        }
#else
        printf("ALSA_CARD=%s set, but this probe was built without ALSA support "
               "(rebuild with -DHAVE_ALSA -lasound)\n", card_env);
        return 1;
#endif
    } else {
        printf("Playing AC97 Digital PCM Audio Test (/dev/dsp)...\n");
        if (play_oss() != 0) {
            return 1;
        }
    }

    printf("PCM Audio Playback Finished!\n");
    return 0;
}
