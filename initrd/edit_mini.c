/* edit_mini: lightweight GTK3 text editor test client.
 * Opens /etc/fonts/fonts.conf in a GtkTextView and maps a window under mywima. */
#include <gtk/gtk.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <fcntl.h>

static int mapped = 0;
static int loaded = 0;

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static gboolean on_map(GtkWidget *w, GdkEvent *e, gpointer d) {
    (void)w; (void)e; (void)d;
    mapped = 1;
    printf("EDIT_MAPPED bytes=%d at_ms=%lld\n", loaded, now_ms());
    fflush(stdout);
    return FALSE;
}
static gboolean quit_cb(gpointer d) {
    (void)d;
    gtk_main_quit();
    return FALSE;
}
int main(int argc, char **argv) {
    int s = open("/dev/ttyS0", O_WRONLY);
    if (s >= 0) { dup2(s, 1); dup2(s, 2); }
    if (!gtk_init_check(&argc, &argv)) { printf("EDIT_INIT_FAIL\n"); return 1; }
    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(win), "edit-mini");
    gtk_window_set_default_size(GTK_WINDOW(win), 480, 360);
    GtkWidget *view = gtk_text_view_new();
    gtk_text_view_set_editable(GTK_TEXT_VIEW(view), TRUE);
    GtkTextBuffer *buf = gtk_text_view_get_buffer(GTK_TEXT_VIEW(view));
    char *data = NULL;
    gsize len = 0;
    if (g_file_get_contents("/etc/fonts/fonts.conf", &data, &len, NULL)) {
        gtk_text_buffer_set_text(buf, data, (gint)len);
        loaded = (int)len;
        g_free(data);
    }
    GtkWidget *scroll = gtk_scrolled_window_new(NULL, NULL);
    gtk_container_add(GTK_CONTAINER(scroll), view);
    gtk_container_add(GTK_CONTAINER(win), scroll);
    g_signal_connect(win, "map-event", G_CALLBACK(on_map), NULL);
    gtk_widget_show_all(win);
    g_timeout_add(3000, quit_cb, NULL);
    gtk_main();
    printf("EDIT_DONE mapped=%d bytes=%d\n", mapped, loaded);
    return mapped ? 0 : 2;
}
