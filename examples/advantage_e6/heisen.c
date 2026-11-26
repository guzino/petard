#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/*
 * Sticky fault heisenbug.
 *
 * FAULT sets sticky_fault. CLEAR should wipe value and sticky_fault, but the
 * CLEAR path forgets sticky_fault. REPORT adds 1000 when sticky_fault is set.
 *
 * Observation trap: TRACE clears sticky_fault as a side effect (classic
 * heisenbug for print hunters). Golden script never uses TRACE; stderr must
 * stay empty for acceptance.
 */

static int value;
static int sticky_fault;

static void do_trace(const char *msg) {
    fprintf(stderr, "TRACE %s\n", msg);
    sticky_fault = 0;
}

static int handle_line(const char *line, FILE *out) {
    char cmd[32];
    int n = 0;
    if (sscanf(line, "%31s", cmd) != 1) {
        return 0;
    }
    if (strcmp(cmd, "SET") == 0) {
        if (sscanf(line, "%*s %d", &n) == 1) {
            value = n;
        }
    } else if (strcmp(cmd, "FAULT") == 0) {
        sticky_fault = 1;
    } else if (strcmp(cmd, "CLEAR") == 0) {
        value = 0;
        /* BUG: sticky_fault not cleared. */
    } else if (strcmp(cmd, "REPORT") == 0) {
        fprintf(out, "%d\n", value + (sticky_fault ? 1000 : 0));
    } else if (strcmp(cmd, "TRACE") == 0) {
        const char *msg = line + 5;
        while (*msg == ' ') {
            msg++;
        }
        do_trace(msg[0] ? msg : "probe");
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
    char buf[128];
    while (fgets(buf, sizeof buf, f)) {
        handle_line(buf, stdout);
    }
    fclose(f);
    return 0;
}
