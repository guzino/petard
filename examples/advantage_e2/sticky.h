#ifndef STICKY_H
#define STICKY_H

typedef struct {
    long value;
    long committed;
} Acc;

void acc_init(Acc *a);
void acc_load(Acc *a, long v);
void acc_commit(Acc *a);
void acc_clear(Acc *a);
long acc_report(const Acc *a);

#endif
