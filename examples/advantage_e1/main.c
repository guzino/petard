#include "window.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/*
 * Command file protocol (one command per line):
 *   PUSH n   — push integer n into the sliding window
 *   SUM      — print window_sum
 *   COUNT    — print window_count
 *
 * Window capacity is 8. When full, PUSH replaces the oldest value.
 */

static int handle_line(Window *w, const char *line, FILE *out) {
    char cmd[32];
    int n = 0;
    if (sscanf(line, "%31s", cmd) != 1) {
        return 0;
    }
    if (strcmp(cmd, "PUSH") == 0) {
        if (sscanf(line, "%*s %d", &n) == 1) {
            window_push(w, n);
        }
    } else if (strcmp(cmd, "SUM") == 0) {
        fprintf(out, "%ld\n", window_sum(w));
    } else if (strcmp(cmd, "COUNT") == 0) {
        fprintf(out, "%zu\n", window_count(w));
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s commands.txt\n", argv[0]);
        return 2;
    }
    FILE *f = fopen(argv[1], "r");
    if (!f) {
        perror(argv[1]);
        return 2;
    }
    Window w;
    window_init(&w);
    char buf[128];
    while (fgets(buf, sizeof buf, f)) {
        handle_line(&w, buf, stdout);
    }
    fclose(f);
    return 0;
}
