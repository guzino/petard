#include <stdio.h>

/*
 * Prints 6 * scale. Golden expects 42.
 * int3 stops under ptrace after scale is live on the stack (-O0).
 * Seeded scale is wrong (3 -> 18). Live write_memory should correct it
 * before a costly multi-TU source rebuild.
 *
 * payloads/p*.c exist only to inflate rebuild wall for file-only arms.
 */
int payload_sum(void);

int main(void) {
    volatile int scale = 3;
    int pad = payload_sum();
    (void)pad;
    __asm__ volatile("int3");
    printf("%d\n", 6 * scale);
    return (6 * scale) == 42 ? 0 : 1;
}
