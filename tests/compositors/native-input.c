#define _GNU_SOURCE
#include <ctype.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>
#include <xkbcommon/xkbcommon.h>
#include "virtual-keyboard.h"
#include "virtual-pointer.h"

static struct wl_seat *seat;
static struct zwp_virtual_keyboard_manager_v1 *km;
static struct zwlr_virtual_pointer_manager_v1 *pm;
static struct zwp_virtual_keyboard_v1 *keyboard;
static struct zwlr_virtual_pointer_v1 *pointer;
static struct wl_display *display;
static uint32_t stamp = 100;

static void global(void *data, struct wl_registry *registry, uint32_t name, const char *interface, uint32_t version) {
    if (!strcmp(interface, "wl_seat")) seat = wl_registry_bind(registry, name, &wl_seat_interface, 1);
    if (!strcmp(interface, "zwp_virtual_keyboard_manager_v1")) km = wl_registry_bind(registry, name, &zwp_virtual_keyboard_manager_v1_interface, 1);
    if (!strcmp(interface, "zwlr_virtual_pointer_manager_v1")) pm = wl_registry_bind(registry, name, &zwlr_virtual_pointer_manager_v1_interface, 1);
}
static void removed(void *data, struct wl_registry *registry, uint32_t name) {}
static const struct wl_registry_listener registry_listener = { global, removed };
static void flush(void) { if (wl_display_roundtrip(display) < 0) exit(3); usleep(2000); }
static void key(uint32_t code, uint32_t modifiers) {
    zwp_virtual_keyboard_v1_modifiers(keyboard, modifiers, 0, 0, 0);
    zwp_virtual_keyboard_v1_key(keyboard, stamp++, code, WL_KEYBOARD_KEY_STATE_PRESSED);
    flush();
    zwp_virtual_keyboard_v1_key(keyboard, stamp++, code, WL_KEYBOARD_KEY_STATE_RELEASED);
    zwp_virtual_keyboard_v1_modifiers(keyboard, 0, 0, 0, 0);
    flush();
}
static void text(const char *text) {
    const char *rows[] = { "qwertyuiop", "asdfghjkl", "zxcvbnm", "1234567890" };
    const int starts[] = {16, 30, 44, 2};
    for (; *text; text++) {
        int found = 0;
        for (int row = 0; row < 4; row++) {
            const char *match = strchr(rows[row], tolower((unsigned char)*text));
            if (match) { key(starts[row] + match - rows[row], isupper((unsigned char)*text) ? 1 : 0); found = 1; break; }
        }
        if (!found) {
            switch (*text) {
                case ' ': key(57, 0); break;
                case '.': key(52, 0); break;
                case '-': key(12, 0); break;
                case '#': key(4, 1); break;
                default: fprintf(stderr, "Unsupported text character: %c\n", *text); exit(4);
            }
        }
    }
}
int main(void) {
    const char *owned = getenv("SWIRL_PRIVATE_COMPOSITOR_TEST");
    const char *runtime = getenv("XDG_RUNTIME_DIR");
    if (!owned || strcmp(owned, "1") || !runtime || strncmp(runtime, "/tmp/swirl-native-comp-", 23)) {
        fprintf(stderr, "An owned Swirl test display is required\n");
        return 1;
    }
    setbuf(stdout, NULL);
    display = wl_display_connect(NULL);
    if (!display) return 1;
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, NULL);
    flush();
    if (!seat || !km || !pm) return 2;
    keyboard = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(km, seat);
    pointer = zwlr_virtual_pointer_manager_v1_create_virtual_pointer(pm, seat);
    struct xkb_context *context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    struct xkb_rule_names names = { .layout = "us" };
    struct xkb_keymap *map = xkb_keymap_new_from_names(context, &names, XKB_KEYMAP_COMPILE_NO_FLAGS);
    char *keymap = xkb_keymap_get_as_string(map, XKB_KEYMAP_FORMAT_TEXT_V1);
    size_t length = strlen(keymap) + 1;
    int fd = memfd_create("swirl-private-keymap", MFD_CLOEXEC);
    if (fd < 0 || write(fd, keymap, length) != length) return 5;
    zwp_virtual_keyboard_v1_keymap(keyboard, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd, length);
    close(fd); free(keymap); xkb_keymap_unref(map); xkb_context_unref(context);
    flush(); puts("ready");
    char line[1024];
    while (fgets(line, sizeof(line), stdin)) {
        uint32_t x, y, width, height, code, modifiers;
        int amount;
        line[strcspn(line, "\n")] = 0;
        if (sscanf(line, "click %u %u %u %u", &x, &y, &width, &height) == 4 || sscanf(line, "rightclick %u %u %u %u", &x, &y, &width, &height) == 4 || sscanf(line, "move %u %u %u %u", &x, &y, &width, &height) == 4) {
            zwlr_virtual_pointer_v1_motion_absolute(pointer, stamp++, x, y, width, height);
            zwlr_virtual_pointer_v1_frame(pointer); flush();
            if (!strncmp(line, "click", 5) || !strncmp(line, "rightclick", 10)) {
                uint32_t button = !strncmp(line, "rightclick", 10) ? 273 : 272;
                zwlr_virtual_pointer_v1_button(pointer, stamp++, button, WL_POINTER_BUTTON_STATE_PRESSED);
                zwlr_virtual_pointer_v1_frame(pointer); flush();
                zwlr_virtual_pointer_v1_button(pointer, stamp++, button, WL_POINTER_BUTTON_STATE_RELEASED);
                zwlr_virtual_pointer_v1_frame(pointer); flush();
            }
        } else if (sscanf(line, "button %u", &code) == 1) {
            zwlr_virtual_pointer_v1_button(pointer, stamp++, 272, code ? WL_POINTER_BUTTON_STATE_PRESSED : WL_POINTER_BUTTON_STATE_RELEASED);
            zwlr_virtual_pointer_v1_frame(pointer); flush();
        } else if (sscanf(line, "scroll %d", &amount) == 1) {
            zwlr_virtual_pointer_v1_axis(pointer, stamp++, WL_POINTER_AXIS_VERTICAL_SCROLL, wl_fixed_from_int(amount));
            zwlr_virtual_pointer_v1_frame(pointer); flush();
        } else if (sscanf(line, "mods %u", &modifiers) == 1) {
            zwp_virtual_keyboard_v1_modifiers(keyboard, modifiers, 0, 0, 0); flush();
        } else if (sscanf(line, "down %u %u", &code, &modifiers) == 2) {
            zwp_virtual_keyboard_v1_modifiers(keyboard, modifiers, 0, 0, 0);
            zwp_virtual_keyboard_v1_key(keyboard, stamp++, code, WL_KEYBOARD_KEY_STATE_PRESSED); flush();
        } else if (sscanf(line, "up %u", &code) == 1) {
            zwp_virtual_keyboard_v1_key(keyboard, stamp++, code, WL_KEYBOARD_KEY_STATE_RELEASED);
            zwp_virtual_keyboard_v1_modifiers(keyboard, 0, 0, 0, 0); flush();
        } else if (sscanf(line, "key %u %u", &code, &modifiers) == 2) key(code, modifiers);
        else if (!strncmp(line, "text ", 5)) text(line + 5);
        else if (!strcmp(line, "quit")) break;
        else { fprintf(stderr, "Unknown input command\n"); return 6; }
        puts("ok");
    }
    zwlr_virtual_pointer_v1_destroy(pointer);
    zwp_virtual_keyboard_v1_destroy(keyboard);
    wl_display_roundtrip(display); wl_display_disconnect(display);
    return 0;
}
