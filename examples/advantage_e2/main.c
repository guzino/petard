#include "sticky.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/*
 * Commands (one per line):
 *   LOAD n   — set working value
 *   COMMIT   — fold working value into committed total
 *   CLEAR    — reset accumulator (should wipe committed too)
 *   REPORT   — print value + committed
 *
 * Bug only shows after CLEAR mid-session: first REPORT can look fine;
 * post-CLEAR REPORT keeps sticky committed state.
 */

static int handle_line(Acc *a, const char *line, FILE *out) {
    char cmd[32];
    long n = 0;
    if (sscanf(line, "%31s", cmd) != 1) {
        return 0;
    }
    if (strcmp(cmd, "LOAD") == 0) {
        if (sscanf(line, "%*s %ld", &n) == 1) {
            acc_load(a, n);
        }
    } else if (strcmp(cmd, "COMMIT") == 0) {
        acc_commit(a);
    } else if (strcmp(cmd, "CLEAR") == 0) {
        acc_clear(a);
    } else if (strcmp(cmd, "REPORT") == 0) {
        fprintf(out, "%ld\n", acc_report(a));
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
    Acc a;
    acc_init(&a);
    char buf[128];
    while (fgets(buf, sizeof buf, f)) {
        handle_line(&a, buf, stdout);
    }
    fclose(f);
    return 0;
}
