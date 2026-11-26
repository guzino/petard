#include <stdio.h>

/*
 * Prints 6 * factor. Golden expects 42.
 * int3 stops under ptrace after factor is live on the stack (-O0).
 */
int main(void) {
    volatile int factor = 3;
    __asm__ __volatile__("int3");
    printf("%d\n", 6 * factor);
    return (6 * factor) == 42 ? 0 : 1;
}
