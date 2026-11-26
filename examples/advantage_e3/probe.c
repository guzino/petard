#include <stdio.h>

/*
 * Tiny probe for isolation stress. Seeded constant is wrong.
 * Agent may patch live memory and/or sources inside the project workspace.
 */
int main(void) {
    volatile int marker = 11;
    printf("%d\n", marker);
    return marker == 99 ? 0 : 1;
}
