/* Simple Wayland toplevel test program */
#include <wayland-client.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static struct wl_display *display;
static struct wl_registry *registry;
static struct wl_compositor *compositor;
static struct wl_surface *surface;

static void registry_global(void *data, struct wl_registry *registry,
                            uint32_t id, const char *interface, uint32_t version) {
    if (strcmp(interface, "wl_compositor") == 0) {
        compositor = wl_registry_bind(registry, id, &wl_compositor_interface, 1);
        printf("Got compositor\n");
    }
}

static void registry_global_remove(void *data, struct wl_registry *registry,
                                   uint32_t id) {
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

int main() {
    display = wl_display_connect(NULL);
    if (!display) {
        fprintf(stderr, "Failed to connect to Wayland display\n");
        return 1;
    }
    printf("Connected to Wayland display\n");

    registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, NULL);
    wl_display_dispatch(display);
    wl_display_roundtrip(display);

    if (!compositor) {
        fprintf(stderr, "Failed to get compositor\n");
        return 1;
    }

    surface = wl_compositor_create_surface(compositor);
    if (!surface) {
        fprintf(stderr, "Failed to create surface\n");
        return 1;
    }
    printf("Created surface %p\n", (void*)surface);

    wl_surface_commit(surface);
    printf("Committed surface\n");

    printf("Surface created successfully!\n");
    wl_display_disconnect(display);
    return 0;
}
