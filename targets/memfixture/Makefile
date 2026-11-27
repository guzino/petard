# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0

CC ?= gcc
CFLAGS ?= -O0 -g -fno-omit-frame-pointer -no-pie

memfixture: memfixture.c
	$(CC) $(CFLAGS) -o $@ $<

clean:
	rm -f memfixture

.PHONY: clean
