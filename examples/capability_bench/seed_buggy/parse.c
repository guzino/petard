#include "parse.h"
#include <stdio.h>

int parse_apply_line(Ledger *l, const char *line, FILE *out) {
    char op = 0;
    int id = 0, amount = 0;
    if (sscanf(line, " %c", &op) != 1) return 0;
    if (op == '+') {
        if (sscanf(line, " + %d %d", &id, &amount) == 2) {
            ledger_add(l, id, amount);
        }
    } else if (op == '-') {
        if (sscanf(line, " - %d", &id) == 1) {
            ledger_soft_delete(l, id);
        }
    } else if (op == '?') {
        if (sscanf(line, " ? %d", &id) == 1) {
            int amt = 0;
            if (ledger_find(l, id, &amt) == 0) {
                fprintf(out, "%d\n", amt);
            } else {
                fprintf(out, "missing\n");
            }
        }
    } else if (op == '=') {
        fprintf(out, "%d\n", ledger_sum(l));
    }
    return 0;
}

int parse_run_file(Ledger *l, const char *path, FILE *out) {
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    char buf[256];
    while (fgets(buf, sizeof buf, f)) {
        parse_apply_line(l, buf, out);
    }
    fclose(f);
    return 0;
}
