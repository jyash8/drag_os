// wifi_probe: end-to-end gate for the 802.11 scan surface.
//
// In harness boots the WiFi driver's synthetic medium is active
// (drivers/wifi/synthetic.rs, gated on BOOT_TEST_MODE or the /test_mode
// marker), so reading /proc/net/wireless runs a real probe-request /
// probe-response exchange and renders the scan table -- no radio is needed.
// The node itself is the scan trigger: a read at offset 0 performs the scan
// (fs/mod.rs WifiScanNode -> drivers::wifi::scan + write_scan_results).
//
// Fixtures from synthetic.rs: DragOS-Open (ch 6, OPEN), DragOS-Secure
// (ch 11, RSN), DragOS-Hidden (ch 1, answers a wildcard probe with an empty
// SSID), DragOS-Broken (truncated IE -- the parser must discard the whole
// frame), DragOS-Silent (beacon-only, never answers a probe).
//
// Output contract (test_runner.rs asserts these):
//   WIFIPROBE_PASS
//   WIFI_RC=0        (appended by the shell command)
// Any failed check prints WIFIPROBE_FAIL <what>.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int failures;

static void fail(const char *what)
{
    printf("WIFIPROBE_FAIL %s\n", what);
    failures++;
}

int main(void)
{
    /* AGENTS.md §0a: the harness reads COM1, so our own stdout/stderr must
     * be the serial port before anything is asserted. */
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        close(sfd);
    }

    printf("WIFIPROBE_START\n");

    int fd = open("/proc/net/wireless", O_RDONLY);
    if (fd < 0) {
        printf("WIFIPROBE_FAIL open errno=%d (%s)\n", errno, strerror(errno));
        printf("WIFIPROBE_DONE failures=1\n");
        return 1;
    }

    static char buf[4096];
    size_t total = 0;
    for (;;) {
        ssize_t n = read(fd, buf + total, sizeof(buf) - 1 - total);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            printf("WIFIPROBE_FAIL read errno=%d (%s)\n", errno,
                   strerror(errno));
            failures++;
            break;
        }
        if (n == 0)
            break;
        total += (size_t)n;
        if (total >= sizeof(buf) - 1)
            break;
    }
    close(fd);
    buf[total] = '\0';

    if (total == 0)
        fail("empty-table");

    int lines = 0;
    int saw_open = 0, saw_secure = 0, saw_hidden = 0, saw_broken = 0;

    char *line = buf;
    while (line && *line) {
        char *nl = strchr(line, '\n');
        if (nl)
            *nl = '\0';
        lines++;
        printf("WIFIPROBE_LINE %s\n", line);

        if (strstr(line, "DragOS-Open")) {
            saw_open = strstr(line, "ch=6 ") != NULL &&
                       strstr(line, " OPEN") != NULL &&
                       strstr(line, "RSN") == NULL;
        } else if (strstr(line, "DragOS-Secure")) {
            saw_secure = strstr(line, "ch=11 ") != NULL &&
                         strstr(line, " RSN") != NULL;
        } else if (strstr(line, "02:aa:00:00:00:03")) {
            /* Hidden AP: bssid line whose SSID field is empty, i.e. the
             * channel field follows the bssid after spaces only. */
            const char *p = line + strlen("02:aa:00:00:00:03");
            while (*p == ' ')
                p++;
            saw_hidden = strncmp(p, "ch=1 ", 5) == 0 &&
                         strstr(p, "OPEN") != NULL;
        }
        if (strstr(line, "DragOS-Broken") || strstr(line, "02:aa:00:00:00:04"))
            saw_broken = 1;

        line = nl ? nl + 1 : NULL;
    }

    printf("WIFIPROBE_TABLE lines=%d open=%d secure=%d hidden=%d broken=%d\n",
           lines, saw_open, saw_secure, saw_hidden, saw_broken);

    if (!saw_open)
        fail("open-ap");
    if (!saw_secure)
        fail("secure-ap-rsn");
    if (!saw_hidden)
        fail("hidden-ap-empty-ssid");
    if (saw_broken)
        fail("malformed-ap-present");
    if (lines != 3)
        fail("line-count");

    printf("WIFIPROBE_DONE failures=%d\n", failures);
    if (failures == 0)
        printf("WIFIPROBE_PASS\n");
    return failures ? 1 : 0;
}
