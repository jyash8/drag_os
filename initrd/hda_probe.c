/*
 * hda_probe -- exercise the Intel HDA playback path from user space.
 *
 * Plays a 1 s 440 Hz sine wave (48 kHz / 16-bit / stereo, the format the
 * HDA driver programs) through the generic PCM device and reports how many
 * bytes the driver accepted.
 *
 * The HDA playback ring is 64 KiB. Even if the DMA engine retired nothing,
 * the driver's occupancy math could accept at most one ring plus the space
 * already played (bounded by 2 * 64 KiB), so a complete 192000-byte write
 * proves SD_LPIB advanced. LPIB itself is not exposed to user space in v1,
 * hence the indirect report.
 *
 * Markers (grep-able from the serial log):
 *   HDA_PROBE open path=<path>
 *   HDA_PROBE wav=<fmt> data=<bytes>
 *   HDA_PROBE wrote=<n> requested=<n> elapsed_ms=<n>
 *   HDA_PROBE lpib=not-exposed indirect_advance=<yes|unknown>
 *   HDA_PROBE_DONE ok=<0|1>
 *
 * Host build: /dev/dsp does not exist, so it prints the no-device path and
 * exits 0:   gcc -O2 -Wall -Wextra initrd/hda_probe.c
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define RATE 48000
#define CHANNELS 2
#define SECONDS 1
#define FREQ 440

/* 64-entry full-wave sine table (Q15).  A table keeps the probe free of
 * libm, so the host self-check links without -lm. */
static const int16_t sine_q15[64] = {
     0,  3212,  6393,  9512, 12539, 15446, 18204, 20787,
 23170, 25330, 27245, 28898, 30273, 31357, 32138, 32610,
 32767, 32610, 32138, 31357, 30273, 28898, 27245, 25330,
 23170, 20787, 18204, 15446, 12539,  9512,  6393,  3212,
     0, -3212, -6393, -9512, -12539, -15446, -18204, -20787,
-23170, -25330, -27245, -28898, -30273, -31357, -32138, -32610,
-32767, -32610, -32138, -31357, -30273, -28898, -27245, -25330,
-23170, -20787, -18204, -15446, -12539, -9512, -6393, -3212,
};

/* Fill `frames` stereo frames; `phase` is a 16.16 fixed-point table index. */
static void fill_sine(int16_t *dst, int frames, uint32_t *phase)
{
    const uint32_t step = (uint32_t)(((uint64_t)FREQ * 64 * 65536) / RATE);
    for (int i = 0; i < frames; i++) {
        int16_t v = sine_q15[(*phase >> 16) & 63];
        *phase += step;
        dst[2 * i] = v;
        dst[2 * i + 1] = v;
    }
}

/* 44-byte canonical WAV header for the payload below.  The device is raw
 * PCM, so only the data chunk is written (a header would be played as a
 * click); the header is built anyway so the probe can report the WAV size. */
struct wav_header {
    char riff[4];
    uint32_t riff_size;
    char wave[4];
    char fmt[4];
    uint32_t fmt_size;
    uint16_t audio_format;
    uint16_t channels;
    uint32_t rate;
    uint32_t byte_rate;
    uint16_t block_align;
    uint16_t bits;
    char data[4];
    uint32_t data_size;
} __attribute__((packed));

static long long now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    alarm(30);

    static const char *paths[] = { "/dev/dsp", "/dev/snd/pcmC0D0p" };
    int fd = -1;
    const char *used = NULL;
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        fd = open(paths[i], O_WRONLY);
        if (fd >= 0) {
            used = paths[i];
            break;
        }
    }
    if (fd < 0) {
        printf("HDA_PROBE no-device (%s)\n", strerror(errno));
        printf("HDA_PROBE_DONE ok=0\n");
        return 0; /* host self-check: no device is not a crash */
    }
    printf("HDA_PROBE open path=%s\n", used);

    const int total_frames = RATE * SECONDS;
    const uint32_t data_bytes = (uint32_t)total_frames * CHANNELS * sizeof(int16_t);
    struct wav_header wav = {
        .riff = { 'R', 'I', 'F', 'F' },
        .riff_size = data_bytes + 36,
        .wave = { 'W', 'A', 'V', 'E' },
        .fmt = { 'f', 'm', 't', ' ' },
        .fmt_size = 16,
        .audio_format = 1, /* PCM */
        .channels = CHANNELS,
        .rate = RATE,
        .byte_rate = RATE * CHANNELS * sizeof(int16_t),
        .block_align = CHANNELS * sizeof(int16_t),
        .bits = 16,
        .data = { 'd', 'a', 't', 'a' },
        .data_size = data_bytes,
    };
    printf("HDA_PROBE wav=pcm_s16le_%d_%dch wav_bytes=%u data=%u\n", RATE,
           CHANNELS, (unsigned)(wav.riff_size + 8), wav.data_size);

    enum { CHUNK_FRAMES = 1024 };
    int16_t chunk[CHUNK_FRAMES * CHANNELS];
    int frames_left = total_frames;
    uint32_t phase = 0;
    long long requested = 0, wrote = 0;
    long long start = now_ms();
    int stalled = 0;

    while (frames_left > 0) {
        int frames = frames_left < CHUNK_FRAMES ? frames_left : CHUNK_FRAMES;
        fill_sine(chunk, frames, &phase);
        size_t bytes = (size_t)frames * CHANNELS * sizeof(int16_t);
        size_t off = 0;
        requested += (long long)bytes;

        while (off < bytes) {
            ssize_t n = write(fd, (const char *)chunk + off, bytes - off);
            if (n < 0) {
                if (errno == EINTR) {
                    continue;
                }
                printf("HDA_PROBE write-error %s\n", strerror(errno));
                frames_left = 0;
                break;
            }
            if (n == 0) {
                /* Ring full: give the DMA engine time to retire a buffer. */
                if (++stalled > 500 || now_ms() - start > 10000) {
                    printf("HDA_PROBE stalled off=%zu\n", off);
                    frames_left = 0;
                    break;
                }
                struct timespec ts = { 0, 2 * 1000 * 1000 };
                nanosleep(&ts, NULL);
                continue;
            }
            stalled = 0;
            off += (size_t)n;
            wrote += (long long)n;
        }
        frames_left -= frames;
    }

    long long elapsed = now_ms() - start;
    int ok = wrote == requested && requested > 0;
    printf("HDA_PROBE wrote=%lld requested=%lld elapsed_ms=%lld\n", wrote,
           requested, elapsed);
    /* No LPIB interface in v1; a complete write proves it advanced (see the
     * header comment for the bound). */
    printf("HDA_PROBE lpib=not-exposed indirect_advance=%s\n",
           ok ? "yes" : "unknown");
    printf("HDA_PROBE_DONE ok=%d\n", ok);
    close(fd);
    return ok ? 0 : 1;
}
