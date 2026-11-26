#ifndef PARSE_H
#define PARSE_H
#include "ledger.h"
#include <stdio.h>
int parse_apply_line(Ledger *l, const char *line, FILE *out);
int parse_run_file(Ledger *l, const char *path, FILE *out);
#endif
