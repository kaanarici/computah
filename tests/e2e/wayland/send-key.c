// Independent libei client of Computah's ConnectToEIS fd. Only the REPL sends F8.
#include <libei-1.0/libei.h>
#include <linux/input-event-codes.h>
#include <poll.h>
#include <unistd.h>

int main(void) {
    struct ei *ei = ei_new_sender(NULL);
    if (ei_setup_backend_fd(ei, STDIN_FILENO) != 0) return 1;
    struct pollfd pfd = { .fd = ei_get_fd(ei), .events = POLLIN };
    while (poll(&pfd, 1, 3000) > 0) {
        ei_dispatch(ei);
        struct ei_event *event;
        while ((event = ei_get_event(ei))) {
            enum ei_event_type type = ei_event_get_type(event);
            if (type == EI_EVENT_DISCONNECT) return 2;
            if (type == EI_EVENT_SEAT_ADDED)
                ei_seat_bind_capabilities(ei_event_get_seat(event), EI_DEVICE_CAP_KEYBOARD, NULL);
            if (type == EI_EVENT_DEVICE_RESUMED) {
                struct ei_device *dev = ei_event_get_device(event);
                if (ei_device_has_capability(dev, EI_DEVICE_CAP_KEYBOARD)) {
                    ei_device_start_emulating(dev, 1);
                    ei_device_keyboard_key(dev, KEY_F9, true);
                    ei_device_frame(dev, ei_now(ei));
                    ei_device_keyboard_key(dev, KEY_F9, false);
                    ei_device_frame(dev, ei_now(ei));
                    ei_device_stop_emulating(dev);
                    ei_dispatch(ei);
                    ei_event_unref(event);
                    ei_unref(ei);
                    return 0;
                }
            }
            ei_event_unref(event);
        }
    }
    return 3;
}
