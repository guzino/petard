#include "ledger.h"
#include "parse.h"
#include <stdio.h>

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s script\n", argv[0]);
        return 2;
    }
    Ledger led;
    ledger_init(&led);
    if (parse_run_file(&led, argv[1], stdout) != 0) {
        return 2;
    }
    return 0;
}
