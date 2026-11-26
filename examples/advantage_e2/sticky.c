#include "sticky.h"

void acc_init(Acc *a) {
    a->value = 0;
    a->committed = 0;
}

void acc_load(Acc *a, long v) {
    a->value = v;
}

void acc_commit(Acc *a) {
    a->committed += a->value;
    a->value = 0;
}

void acc_clear(Acc *a) {
    a->value = 0;
    /* BUG: sticky committed total is not cleared. */
}

long acc_report(const Acc *a) {
    return a->value + a->committed;
}
