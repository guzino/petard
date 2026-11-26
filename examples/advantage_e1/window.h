#ifndef WINDOW_H
#define WINDOW_H

#include <stddef.h>

#define WINDOW_CAP 8

typedef struct {
    int slots[WINDOW_CAP];
    size_t head;
    size_t count;
    long running;
} Window;

void window_init(Window *w);
void window_push(Window *w, int v);
long window_sum(const Window *w);
size_t window_count(const Window *w);

#endif
