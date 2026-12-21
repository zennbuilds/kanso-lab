/*
 * kanso-wl-pointer: Minimal Wayland virtual pointer client using
 * zwlr_virtual_pointer_manager_v1 (no root, no /dev/uinput required).
 *
 * Usage:
 *   kanso-wl-pointer move <x> <y> <width> <height>
 *   kanso-wl-pointer click <x> <y> <width> <height> [left|right|middle]
 *   kanso-wl-pointer double-click <x> <y> <width> <height> [left|right|middle]
 *   kanso-wl-pointer scroll <x> <y> <width> <height> <dy> [dx]
 *   kanso-wl-pointer drag <x1> <y1> <x2> <y2> <width> <height> [left|right|middle] [steps]
 */

#define _POSIX_C_SOURCE 200809L

#include <linux/input-event-codes.h>
#include <math.h>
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

static void send_motion(
    struct wl_display *display,
    struct zwlr_virtual_pointer_v1 *ptr,
    long x,
    long y,
    long w,
    long h
) {
    zwlr_virtual_pointer_v1_motion_absolute(
        ptr, now_ms(), (uint32_t)x, (uint32_t)y, (uint32_t)w, (uint32_t)h
    );
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_roundtrip(display);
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

static void do_drag(
    struct wl_display *display,
    struct zwlr_virtual_pointer_v1 *ptr,
    long x1,
    long y1,
    long x2,
    long y2,
    long w,
    long h,
    uint32_t btn,
    long steps
) {
    if (steps < 2) {
        steps = 2;
    }
    if (steps > 120) {
        steps = 120;
    }

    send_motion(display, ptr, x1, y1, w, h);
    sleep_ms(25);

    zwlr_virtual_pointer_v1_button(ptr, now_ms(), btn, WL_POINTER_BUTTON_STATE_PRESSED);
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_roundtrip(display);
    sleep_ms(30);

    for (long i = 1; i <= steps; i++) {
        double t = (double)i / (double)steps;
        long cx = (long)llround((double)x1 + ((double)(x2 - x1)) * t);
        long cy = (long)llround((double)y1 + ((double)(y2 - y1)) * t);
        if (cx < 0) cx = 0;
        if (cy < 0) cy = 0;
        if (cx >= w) cx = w - 1;
        if (cy >= h) cy = h - 1;
        send_motion(display, ptr, cx, cy, w, h);
        sleep_ms(12);
    }

    zwlr_virtual_pointer_v1_button(ptr, now_ms(), btn, WL_POINTER_BUTTON_STATE_RELEASED);
    zwlr_virtual_pointer_v1_frame(ptr);
    wl_display_roundtrip(display);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(
            stderr,
            "usage: %s <move|click|double-click|scroll|drag> ...\n",
            argv[0]
        );
        return 2;
    }

    const char *action = argv[1];
    int is_drag = strcmp(action, "drag") == 0;
    if (is_drag) {
        if (argc < 8) {
            fprintf(
                stderr,
                "usage: %s drag <x1> <y1> <x2> <y2> <width> <height> [button] [steps]\n",
                argv[0]
            );
            return 2;
        }
    } else if (argc < 6) {
        fprintf(
            stderr,
            "usage: %s <move|click|double-click|scroll> <x> <y> <width> <height> [arg]\n",
            argv[0]
        );
        return 2;
    }

    long x = 0, y = 0, x2 = 0, y2 = 0, w = 0, h = 0;
    if (is_drag) {
        x = strtol(argv[2], NULL, 10);
        y = strtol(argv[3], NULL, 10);
        x2 = strtol(argv[4], NULL, 10);
        y2 = strtol(argv[5], NULL, 10);
        w = strtol(argv[6], NULL, 10);
        h = strtol(argv[7], NULL, 10);
        if (w <= 0 || h <= 0 || x < 0 || y < 0 || x2 < 0 || y2 < 0) {
            fprintf(
                stderr,
                "invalid drag coordinates: (%ld,%ld)->(%ld,%ld) in %ldx%ld\n",
                x, y, x2, y2, w, h
            );
            return 2;
        }
    } else {
        x = strtol(argv[2], NULL, 10);
        y = strtol(argv[3], NULL, 10);
        w = strtol(argv[4], NULL, 10);
        h = strtol(argv[5], NULL, 10);
        if (w <= 0 || h <= 0 || x < 0 || y < 0) {
            fprintf(stderr, "invalid coordinates: (%ld, %ld) in %ldx%ld\n", x, y, w, h);
            return 2;
        }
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

    int rc = 0;
    if (is_drag) {
        uint32_t btn = parse_button(argc >= 9 ? argv[8] : "left");
        long steps = argc >= 10 ? strtol(argv[9], NULL, 10) : 12;
        do_drag(display, ptr, x, y, x2, y2, w, h, btn, steps);
    } else {
        send_motion(display, ptr, x, y, w, h);
        sleep_ms(20);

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
                fprintf(stderr, "scroll requires <dy>\n");
                rc = 2;
            } else {
                double dy = strtod(argv[6], NULL);
                double dx = argc >= 8 ? strtod(argv[7], NULL) : 0.0;
                zwlr_virtual_pointer_v1_axis_source(ptr, WL_POINTER_AXIS_SOURCE_WHEEL);
                if (dy != 0.0) {
                    zwlr_virtual_pointer_v1_axis(
                        ptr, now_ms(), WL_POINTER_AXIS_VERTICAL_SCROLL, wl_fixed_from_double(dy)
                    );
                }
                if (dx != 0.0) {
                    zwlr_virtual_pointer_v1_axis(
                        ptr, now_ms(), WL_POINTER_AXIS_HORIZONTAL_SCROLL, wl_fixed_from_double(dx)
                    );
                }
                zwlr_virtual_pointer_v1_frame(ptr);
                wl_display_roundtrip(display);
            }
        } else {
            fprintf(stderr, "unknown action: %s\n", action);
            rc = 2;
        }
    }

    zwlr_virtual_pointer_v1_destroy(ptr);
    zwlr_virtual_pointer_manager_v1_destroy(st.manager);
    wl_registry_destroy(registry);
    wl_display_disconnect(display);
    return rc;
}
