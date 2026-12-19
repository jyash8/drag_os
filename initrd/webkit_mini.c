/* webkit_mini: the smallest modern-browser comparison on DragOS.
 *
 * A WebKitGTK (webkit2gtk-4.1, GTK3) launcher: one WebKitWebView in a
 * GtkWindow, loading argv[1] (default: a data: URL that draws text, so
 * success is visible with no network). This is a *different engine*
 * from the staged Firefox (Gecko/libxul) -- if both load a page, the
 * display/GL/Wayland stack is engine-independent, not tuned to one
 * browser.
 *
 * Markers (harness reads COM1):
 *   WEBKIT_MINI_START url=<...>
 *   WEBKIT_LOADED title=<...>          load finished
 *   WEBKIT_FAIL <error>               load failed / no display (exit 1)
 *   WEBKIT_MINI_DONE timeout=<0|1>    within timeout+1 s (default 21 s);
 *                                    WEBKIT_TIMEOUT_SECS overrides the bound;
 *                                    exit 0 iff loaded
 *
 * Output goes to /dev/ttyS0 (AGENTS.md 0a: userspace stdout is not COM1).
 *
 * Build (dynamic -- WebKit has no static libs):
 *   gcc -O2 -o webkit_mini webkit_mini.c \
 *       $(pkg-config --cflags --libs webkit2gtk-4.1 gtk+-3.0)
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <gtk/gtk.h>
#include <webkit2/webkit2.h>

#define LOAD_TIMEOUT_SECS 20

static int loaded;
static int finished;

/* One exit point: guarantees exactly one WEBKIT_MINI_DONE line. */
static void finish(int rc, int timeout) {
    if (finished)
        return;
    finished = 1;
    printf("WEBKIT_MINI_DONE timeout=%d\n", timeout);
    fflush(stdout);
    exit(rc);
}

static int timeout_secs = LOAD_TIMEOUT_SECS;

static gboolean on_watchdog(gpointer data) {
    (void)data;
    if (!loaded)
        printf("WEBKIT_FAIL timeout after %ds\n", timeout_secs);
    finish(loaded ? 0 : 1, loaded ? 0 : 1);
    return G_SOURCE_REMOVE;
}

/* Give the compositor a moment to present the finished load, then exit. */
static gboolean on_quit(gpointer data) {
    (void)data;
    finish(0, 0);
    return G_SOURCE_REMOVE;
}

static void on_load_changed(WebKitWebView *view, WebKitLoadEvent ev, gpointer data) {
    (void)data;
    switch (ev) {
    case WEBKIT_LOAD_STARTED: {
        const char *uri = webkit_web_view_get_uri(view);
        printf("WEBKIT_LOAD_STARTED uri=%s\n", uri ? uri : "?");
        fflush(stdout);
        break;
    }
    case WEBKIT_LOAD_FINISHED: {
        const char *title = webkit_web_view_get_title(view);
        loaded = 1;
        printf("WEBKIT_LOADED title=%s\n", title ? title : "(null)");
        fflush(stdout);
        g_timeout_add(1000, on_quit, NULL);
        break;
    }
    default:
        break;
    }
}

static gboolean on_load_failed(WebKitWebView *view, WebKitLoadEvent ev,
                               gchar *uri, GError *error, gpointer data) {
    (void)view; (void)ev; (void)data;
    printf("WEBKIT_FAIL uri=%s error=%s\n", uri ? uri : "?",
           error ? error->message : "unknown");
    fflush(stdout);
    finish(1, 0);
    return TRUE;
}

int main(int argc, char **argv) {
    /* COM1 is the harness's only read path; make stdout/stderr it. */
    int fd = open("/dev/ttyS0", O_WRONLY | O_NOCTTY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    setvbuf(stdout, NULL, _IONBF, 0);

    /* No bubblewrap sandbox: the guest kernel is what is under test, and
     * the web/network process split only adds bwrap to the failure surface.
     * No accelerated compositing: the guest GL stack is software (softpipe)
     * and WebKit's GL compositor is the part most likely to fail for
     * reasons unrelated to what this probe proves. */
    setenv("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS", "1", 1);
    setenv("WEBKIT_FORCE_SANDBOX", "0", 1);
    setenv("WEBKIT_DISABLE_COMPOSITING_MODE", "1", 1);
    setenv("WEBKIT_DISABLE_DMABUF_RENDERER", "1", 1);
    if (!getenv("LIBGL_ALWAYS_SOFTWARE"))
        setenv("LIBGL_ALWAYS_SOFTWARE", "1", 1);

    /* Default target draws text with no network: success is visible. */
    const char *url = argc > 1 ? argv[1]
        : "data:text/html,<title>webkit-mini</title>"
          "<body%20style='background:white;color:black'>"
          "<h1%20style='font-size:48px'>DragOS%20WebKitGTK%20OK</h1>";

    printf("WEBKIT_MINI_START url=%s webkit=%d.%d.%d\n", url,
           webkit_get_major_version(), webkit_get_minor_version(),
           webkit_get_micro_version());
    fflush(stdout);

    if (!gtk_init_check(&argc, &argv)) {
        printf("WEBKIT_FAIL gtk_init: no display (set WAYLAND_DISPLAY/XDG_RUNTIME_DIR)\n");
        fflush(stdout);
        return 1;
    }

    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "webkit_mini");
    gtk_window_set_default_size(GTK_WINDOW(window), 1280, 800);
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);

    GtkWidget *view = webkit_web_view_new();
    gtk_container_add(GTK_CONTAINER(window), view);
    g_signal_connect(view, "load-changed", G_CALLBACK(on_load_changed), NULL);
    g_signal_connect(view, "load-failed", G_CALLBACK(on_load_failed), NULL);

    gtk_widget_show_all(window);

    /* Bounded run: default 20 s, overridable for slow (emulated) boots. */
    if (getenv("WEBKIT_TIMEOUT_SECS"))
        timeout_secs = atoi(getenv("WEBKIT_TIMEOUT_SECS"));
    if (timeout_secs <= 0)
        timeout_secs = LOAD_TIMEOUT_SECS;
    g_timeout_add_seconds(timeout_secs, on_watchdog, NULL);
    webkit_web_view_load_uri(WEBKIT_WEB_VIEW(view), url);

    gtk_main();
    /* gtk_main only returns on window destroy: treat as a failed run. */
    if (!loaded)
        printf("WEBKIT_FAIL window closed before load\n");
    finish(loaded ? 0 : 1, 0);
    return 0;
}
