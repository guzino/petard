#include "window.h"

void window_init(Window *w) {
    w->head = 0;
    w->count = 0;
    w->running = 0;
}

void window_push(Window *w, int v) {
    if (w->count < WINDOW_CAP) {
        size_t idx = (w->head + w->count) % WINDOW_CAP;
        w->slots[idx] = v;
        w->running += v;
        w->count++;
        return;
    }
    size_t out_idx = w->head;
    w->slots[out_idx] = v;
    w->running += v;
    w->head = (w->head + 1) % WINDOW_CAP;
}

long window_sum(const Window *w) {
    return w->running;
}

size_t window_count(const Window *w) {
    return w->count;
}
