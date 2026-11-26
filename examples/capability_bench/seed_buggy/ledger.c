#include "ledger.h"

void ledger_init(Ledger *l) { l->len = 0; }

int ledger_add(Ledger *l, int id, int amount_cents) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id && (l->items[i].flags & FLAG_DELETED)) {
            l->items[i].amount_cents = amount_cents;
            l->items[i].flags = 0;
            return 0;
        }
    }
    if (l->len >= LEDGER_CAP) return -1;
    l->items[l->len].id = id;
    l->items[l->len].amount_cents = amount_cents;
    l->items[l->len].flags = 0;
    l->len++;
    return 0;
}

int ledger_soft_delete(Ledger *l, int id) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id && !(l->items[i].flags & FLAG_DELETED)) {
            l->items[i].flags |= FLAG_DELETED;
            return 0;
        }
    }
    return -1;
}

/* BUG2: first id match wins even when soft-deleted */
int ledger_find(const Ledger *l, int id, int *amount_out) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id) {
            if (amount_out) *amount_out = l->items[i].amount_cents;
            return 0;
        }
    }
    return -1;
}

/* BUG1: includes soft-deleted amounts */
int ledger_sum(const Ledger *l) {
    int s = 0;
    for (size_t i = 0; i < l->len; i++) {
        s += l->items[i].amount_cents;
    }
    return s;
}
