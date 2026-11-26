/* Copyright 2026 Guzino (https://github.com/guzino)
 * SPDX-License-Identifier: Apache-2.0
 *
 * Dogfood target: intentional off-by-one in the sum loop (i <= n).
 */
#include <stdio.h>

int main(void) {
    int n = 5;
    int sum = 0;
    for (int i = 0; i <= n; i++) {
        sum += i;
        printf("i=%d sum=%d\n", i, sum);
    }
    printf("final sum=%d (expect 10 if fixed to i < n)\n", sum);
    return sum;
}
