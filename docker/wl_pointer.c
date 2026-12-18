/*
 * kanso-wl-pointer: Minimal Wayland virtual pointer client using
 * zwlr_virtual_pointer_manager_v1 (no root, no /dev/uinput required).
 *
 * Usage:
 *   kanso-wl-pointer move <x> <y> <width> <height>
 *   kanso-wl-pointer click <x> <y> <width> <height> [left|right|middle]
 *   kanso-wl-pointer double-click <x> <y> <width> <height> [left|right|middle]
 *   kanso-wl-pointer scroll <x> <y> <width> <height> <delta>
 */

#define _POSIX_C_SOURCE 200809L

#include <linux/input-event-codes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>

#include "wlr-virtual-pointer-unstable-v1-client-protocol.h"

struct state {
    struct zwlr_virtual_pointer_manager_v1 *manager;
};

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)(ts.tv_sec * 1000u + ts.tv_nsec / 1000000u);
}

static void sleep_ms(unsigned int ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

static void registry_global(
    void *data,
    struct wl_registry *registry,
    uint32_t name,
    const char *interface,
    uint32_t version
) {
    struct state *st = data;
    if (strcmp(interface, zwlr_virtual_pointer_manager_v1_interface.name) == 0) {
        uint32_t ver = version < 2 ? version : 2;
        st->manager = wl_registry_bind(
            registry, name, &zwlr_virtual_pointer_manager_v1_interface, ver
        );
    }
}

static void registry_global_remove(void *data, struct wl_registry *registry, uint32_t name) {
    (void)data;
    (void)registry;
    (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static uint32_t parse_button(const char *name) {
    if (!name || strcmp(name, "left") == 0) {
        return BTN_LEFT;
    }
    if (strcmp(name, "right") == 0) {
        return BTN_RIGHT;
    }
    if (strcmp(name, "middle") == 0) {
        return BTN_MIDDLE;
    }
    fprintf(stderr, "unknown button: %s (expected left, right, or middle)\n", name);
    exit(2);
}

static void do_click(struct wl_display *display, struct zwlr_virtual_pointer_v1 *ptr, uint32_t btn) {
    zwlr_virtual_pointer_v1_button(ptr, now_ms(), btn, WL_POINTER_BUTTON_STATE_PRESSED);
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_flush(display);
    sleep_ms(35);

    zwlr_virtual_pointer_v1_button(ptr, now_ms(), btn, WL_POINTER_BUTTON_STATE_RELEASED);
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_roundtrip(display);
}

int main(int argc, char **argv) {
    if (argc < 6) {
        fprintf(
            stderr,
            "usage: %s <move|click|double-click|scroll> <x> <y> <width> <height> [arg]\n",
            argv[0]
        );
        return 2;
    }

    const char *action = argv[1];
    long x = strtol(argv[2], NULL, 10);
    long y = strtol(argv[3], NULL, 10);
    long w = strtol(argv[4], NULL, 10);
    long h = strtol(argv[5], NULL, 10);
    if (w <= 0 || h <= 0 || x < 0 || y < 0) {
        fprintf(stderr, "invalid coordinates: (%ld, %ld) in %ldx%ld\n", x, y, w, h);
        return 2;
    }

    struct wl_display *display = wl_display_connect(NULL);
    if (!display) {
        fprintf(stderr, "failed to connect to Wayland display\n");
        return 1;
    }

    struct state st = {0};
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, &st);
    wl_display_roundtrip(display);

    if (!st.manager) {
        fprintf(stderr, "compositor does not expose zwlr_virtual_pointer_manager_v1\n");
        wl_registry_destroy(registry);
        wl_display_disconnect(display);
        return 1;
    }

    struct zwlr_virtual_pointer_v1 *ptr =
        zwlr_virtual_pointer_manager_v1_create_virtual_pointer(st.manager, NULL);
    wl_display_roundtrip(display);

    zwlr_virtual_pointer_v1_motion_absolute(
        ptr, now_ms(), (uint32_t)x, (uint32_t)y, (uint32_t)w, (uint32_t)h
    );
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_roundtrip(display);
    sleep_ms(25);

    if (strcmp(action, "move") == 0) {
        /* Already positioned */
    } else if (strcmp(action, "click") == 0) {
        uint32_t btn = parse_button(argc >= 7 ? argv[6] : "left");
        do_click(display, ptr, btn);
    } else if (strcmp(action, "double-click") == 0) {
        uint32_t btn = parse_button(argc >= 7 ? argv[6] : "left");
        do_click(display, ptr, btn);
        sleep_ms(60);
        do_click(display, ptr, btn);
    } else if (strcmp(action, "scroll") == 0) {
        if (argc < 7) {
            fprintf(stderr, "scroll requires <delta>\n");
            return 2;
        }
        double delta = strtod(argv[6], NULL);
        zwlr_virtual_pointer_v1_axis_source(ptr, WL_POINTER_AXIS_SOURCE_WHEEL);
        zwlr_virtual_pointer_v1_axis(
            ptr, now_ms(), WL_POINTER_AXIS_VERTICAL_SCROLL, wl_fixed_from_double(delta)
        );
        zwlr_virtual_pointer_v1_frame(ptr);
        wl_display_roundtrip(display);
    } else {
        fprintf(stderr, "unknown action: %s\n", action);
        zwlr_virtual_pointer_v1_destroy(ptr);
        zwlr_virtual_pointer_manager_v1_destroy(st.manager);
        wl_registry_destroy(registry);
        wl_display_disconnect(display);
        return 2;
    }

    zwlr_virtual_pointer_v1_destroy(ptr);
    zwlr_virtual_pointer_manager_v1_destroy(st.manager);
    wl_registry_destroy(registry);
    wl_display_disconnect(display);
    return 0;
}
