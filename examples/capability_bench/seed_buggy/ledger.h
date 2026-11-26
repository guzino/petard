#ifndef LEDGER_H
#define LEDGER_H
#include <stddef.h>
#define LEDGER_CAP 64
#define FLAG_DELETED 1u
typedef struct {
    int id;
    int amount_cents;
    unsigned flags;
} Entry;
typedef struct {
    Entry items[LEDGER_CAP];
    size_t len;
} Ledger;
void ledger_init(Ledger *l);
int ledger_add(Ledger *l, int id, int amount_cents);
int ledger_soft_delete(Ledger *l, int id);
int ledger_find(const Ledger *l, int id, int *amount_out);
int ledger_sum(const Ledger *l);
#endif
