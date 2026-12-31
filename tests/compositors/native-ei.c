/* Private KWin input fixture. The caller owns both its bus and libei FD. */
#include <libei.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static struct ei *context;
static struct ei_device *pointer, *keyboard;

static void dispatch(void) {
    ei_dispatch(context);
    struct ei_event *event;
    while ((event = ei_get_event(context))) {
        enum ei_event_type type = ei_event_get_type(event);
        struct ei_device *device = ei_event_get_device(event);
        if (type == EI_EVENT_SEAT_ADDED)
            ei_seat_bind_capabilities(ei_event_get_seat(event), EI_DEVICE_CAP_POINTER_ABSOLUTE,
                                     EI_DEVICE_CAP_BUTTON, EI_DEVICE_CAP_KEYBOARD, NULL);
        if (type == EI_EVENT_DEVICE_RESUMED) {
            ei_device_start_emulating(device, 1);
            if (ei_device_has_capability(device, EI_DEVICE_CAP_POINTER_ABSOLUTE)) {
                ei_device_unref(pointer);
                pointer = ei_device_ref(device);
            }
            if (ei_device_has_capability(device, EI_DEVICE_CAP_KEYBOARD)) {
                ei_device_unref(keyboard);
                keyboard = ei_device_ref(device);
            }
        }
        if (type == EI_EVENT_DISCONNECT ||
            ((type == EI_EVENT_DEVICE_PAUSED || type == EI_EVENT_DEVICE_REMOVED) &&
             (device == pointer || device == keyboard))) {
            fprintf(stderr, "Private KWin input device disconnected or paused\n");
            exit(3);
        }
        ei_event_unref(event);
    }
}

static void frame(struct ei_device *device) {
    ei_device_frame(device, ei_now(context));
    ei_dispatch(context);
    usleep(2000);
}

int main(int argc, char **argv) {
    const char *owned = getenv("SWIRL_PRIVATE_COMPOSITOR_TEST");
    const char *runtime = getenv("XDG_RUNTIME_DIR");
    if (argc != 2 || !owned || strcmp(owned, "1") || !runtime ||
        strncmp(runtime, "/tmp/swirl-native-comp-", 23)) {
        fprintf(stderr, "An owned Swirl test session is required\n");
        return 1;
    }
    setbuf(stdout, NULL);
    context = ei_new_sender(NULL);
    ei_configure_name(context, "swirl-private-test");
    if (ei_setup_backend_fd(context, atoi(argv[1])) != 0) return 2;
    uint64_t deadline = ei_now(context) + 10000000;
    while (!pointer || !keyboard) {
        if (ei_now(context) >= deadline) return 4;
        dispatch();
        struct pollfd wait = { .fd = ei_get_fd(context), .events = POLLIN };
        poll(&wait, 1, 100);
    }
    puts("ready");
    char line[256];
    while (1) {
        struct pollfd waits[] = {
            { .fd = ei_get_fd(context), .events = POLLIN },
            { .fd = STDIN_FILENO, .events = POLLIN },
        };
        if (poll(waits, 2, -1) < 0) return 5;
        if (waits[0].revents) dispatch();
        if (!(waits[1].revents & POLLIN)) {
            if (waits[1].revents) break;
            continue;
        }
        if (!fgets(line, sizeof(line), stdin)) break;
        unsigned int x, y, width, height, code, modifiers;
        if (sscanf(line, "move %u %u %u %u", &x, &y, &width, &height) == 4 ||
            sscanf(line, "click %u %u %u %u", &x, &y, &width, &height) == 4) {
            ei_device_pointer_motion_absolute(pointer, x, y);
            frame(pointer);
            if (!strncmp(line, "click", 5)) {
                ei_device_button_button(pointer, 272, true);
                frame(pointer);
                ei_device_button_button(pointer, 272, false);
                frame(pointer);
            }
        } else if (sscanf(line, "key %u %u", &code, &modifiers) == 2 && modifiers == 0) {
            ei_device_keyboard_key(keyboard, code, true);
            frame(keyboard);
            ei_device_keyboard_key(keyboard, code, false);
            frame(keyboard);
        } else {
            fprintf(stderr, "Unsupported private input command\n");
            return 6;
        }
        puts("ok");
    }
    ei_device_unref(pointer);
    ei_device_unref(keyboard);
    ei_unref(context);
    return 0;
}
