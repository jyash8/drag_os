/* gtk_mini: the smallest GTK3 window client. Proves whether GTK/GDK can
 * create and map an xdg_toplevel under mywima at all, independent of firefox.
 * Prints GTK_WINDOW_MAPPED when the window is mapped, GTK_INIT_FAIL on no
 * display, and GTK_MINI_DONE after a bounded main-loop run. */
#include <gtk/gtk.h>
#include <stdio.h>
#include <unistd.h>
#include <fcntl.h>

static int mapped = 0;
static gboolean on_map(GtkWidget *w, GdkEvent *e, gpointer d) {
    (void)w; (void)e; (void)d;
    mapped = 1;
    printf("GTK_WINDOW_MAPPED\n");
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
    if (!gtk_init_check(&argc, &argv)) { printf("GTK_INIT_FAIL\n"); return 1; }
    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(win), "gtk-mini");
    gtk_window_set_default_size(GTK_WINDOW(win), 320, 200);
    g_signal_connect(win, "map-event", G_CALLBACK(on_map), NULL);
    gtk_widget_show_all(win);
    g_timeout_add(3000, quit_cb, NULL);
    gtk_main();
    printf("GTK_MINI_DONE mapped=%d\n", mapped);
    return mapped ? 0 : 2;
}
