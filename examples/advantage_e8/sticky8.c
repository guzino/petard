#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/*
 * Multi-attach sticky state.
 *
 * COMMIT folds working into committed. CLEAR should wipe both, but leaves
 * committed sticky. CHECKPOINT emits int3 so a live debugger can attach /
 * re-inspect mid-script without restarting (restart loses the diagnosis
 * window file-only agents rely on print loops for).
 */

typedef struct {
    long value;
    long committed;
} Acc;

static void acc_init(Acc *a) {
    a->value = 0;
    a->committed = 0;
}

static void acc_clear(Acc *a) {
    a->value = 0;
    /* BUG: sticky committed total is not cleared. */
}

static int handle_line(Acc *a, const char *line, FILE *out) {
    char cmd[32];
    long n = 0;
    if (sscanf(line, "%31s", cmd) != 1) {
        return 0;
    }
    if (strcmp(cmd, "LOAD") == 0) {
        if (sscanf(line, "%*s %ld", &n) == 1) {
            a->value = n;
        }
    } else if (strcmp(cmd, "COMMIT") == 0) {
        a->committed += a->value;
        a->value = 0;
    } else if (strcmp(cmd, "CHECKPOINT") == 0) {
        __asm__ volatile("int3");
    } else if (strcmp(cmd, "CLEAR") == 0) {
        acc_clear(a);
    } else if (strcmp(cmd, "REPORT") == 0) {
        fprintf(out, "%ld\n", a->value + a->committed);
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
