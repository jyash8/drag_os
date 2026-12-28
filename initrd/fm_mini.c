/* fm_mini: lightweight GTK3 file manager test client.
 * Lists /usr/bin and maps a window under mywima. Prints timings to serial. */
#include <gtk/gtk.h>
#include <stdio.h>
#include <string.h>
#include <dirent.h>
#include <time.h>
#include <unistd.h>
#include <fcntl.h>

static int mapped = 0;
static int row_count = 0;

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static gboolean on_map(GtkWidget *w, GdkEvent *e, gpointer d) {
    (void)w; (void)e; (void)d;
    mapped = 1;
    printf("FM_MAPPED rows=%d at_ms=%lld\n", row_count, now_ms());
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
    if (!gtk_init_check(&argc, &argv)) { printf("FM_INIT_FAIL\n"); return 1; }
    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(win), "fm-mini");
    gtk_window_set_default_size(GTK_WINDOW(win), 420, 360);
    GtkWidget *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 4);
    GtkWidget *path = gtk_label_new("/usr/bin");
    gtk_box_pack_start(GTK_BOX(box), path, FALSE, FALSE, 4);
    GtkWidget *list = gtk_list_box_new();
    GtkWidget *scroll = gtk_scrolled_window_new(NULL, NULL);
    gtk_container_add(GTK_CONTAINER(scroll), list);
    gtk_box_pack_start(GTK_BOX(box), scroll, TRUE, TRUE, 0);
    DIR *dir = opendir("/usr/bin");
    if (dir) {
        struct dirent *ent;
        while ((ent = readdir(dir)) != NULL) {
            if (ent->d_name[0] == '.') continue;
            GtkWidget *row = gtk_label_new(ent->d_name);
            gtk_label_set_xalign(GTK_LABEL(row), 0.0f);
            gtk_list_box_insert(GTK_LIST_BOX(list), row, -1);
            row_count++;
            if (row_count >= 64) break;
        }
        closedir(dir);
    }
    gtk_container_add(GTK_CONTAINER(win), box);
    g_signal_connect(win, "map-event", G_CALLBACK(on_map), NULL);
    gtk_widget_show_all(win);
    g_timeout_add(3000, quit_cb, NULL);
    gtk_main();
    printf("FM_DONE mapped=%d rows=%d\n", mapped, row_count);
    return mapped ? 0 : 2;
}
