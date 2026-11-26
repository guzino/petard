/*
 * Copyright 2026 Guzino (https://github.com/guzino)
 * SPDX-License-Identifier: Apache-2.0
 *
 * Tiny target for petard Phase 0 breakpoint demos.
 * Built into the sandbox image as /usr/local/bin/hello
 * and also available as source under /workspace/hello.c
 */

#include <stdio.h>
#include <unistd.h>

volatile int marker = 0x51515253;

int main(void) {
    puts("petard hello: starting");
    for (int i = 0; i < 5; i++) {
        marker = i;
        printf("petard hello: tick %d marker=%d\n", i, marker);
        fflush(stdout);
        sleep(1);
    }
    puts("petard hello: done");
    return 0;
}
