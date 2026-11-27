/*
 * Copyright 2026 Guzino (https://github.com/guzino)
 * SPDX-License-Identifier: Apache-2.0
 *
 * Deterministic memory fixture for the Memory tab: Docker ptrace tests and
 * live UI acceptance share it. Build with -no-pie so globals and functions sit
 * at fixed addresses (see Makefile). Built into the sandbox image as
 * /usr/local/bin/memfixture.
 *
 * Usage:
 *   memfixture --manifest-static PATH   write static addresses as JSON, exit 0
 *   memfixture [PATH]                   set up memory, write the full manifest
 *                                       to PATH (if given), then run phases
 *
 * Phases, driven by writing g_release (u32) through the debugger:
 *   g_release < 1  spin() in the running state (holdable continue)
 *   g_release = 1  malloc a 256 MiB block (a new mapping), rewrite the manifest,
 *                  then spin() again
 *   g_release >= 2 exit(0)
 *
 * Memory layout it creates:
 *   - known globals (g_counter, g_magic, g_banner, g_table)
 *   - heap pointer chain g_head -> A -> B -> C -> C (self-loop)
 *   - g_dangling pointing into an unmapped page
 *   - a 3-page mapping whose middle page is PROT_NONE (a read hole)
 *   - one rwx anonymous page holding `ret`
 *   - a 1 GiB MAP_NORESERVE mapping with only its first and last pages touched
 *
 * A spinning fixture exits on its own after MEMFIXTURE_MAX_S seconds
 * (default 600, 0 = never) so an orphaned run cannot burn a core forever.
 */

#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define PAGE 4096UL
#define BIG_RESERVE (1UL << 30)
#define GROWN_BLOCK (256UL << 20)

struct node {
    struct node *next;
    uint64_t value;
    char tag[8];
};

volatile uint64_t g_counter = 0x1122334455667788ULL;
volatile uint32_t g_magic = 0xC0FFEE01u;
char g_banner[32] = "PETARD-MEMFIXTURE v1";
uint32_t g_table[16] = {0, 1, 4, 9, 16, 25, 36, 49, 64, 81, 100, 121, 144, 169, 196, 225};
volatile uint32_t g_release = 0;
volatile uint64_t g_spins = 0;
struct node *volatile g_head = NULL;
void *volatile g_dangling = NULL;
unsigned char *volatile g_hole = NULL;
unsigned char *volatile g_rwx = NULL;
unsigned char *volatile g_big = NULL;
unsigned char *volatile g_grown = NULL;

int main(int argc, char **argv);

static const char *manifest_path = NULL;
static time_t deadline = 0;

__attribute__((noinline)) void phase_marker(int phase) {
    __asm__ volatile("" : : "r"(phase) : "memory");
}

__attribute__((noinline)) void spin(uint32_t until) {
    while (g_release < until) {
        g_spins++;
        if (deadline && (g_spins & 0xFFFFF) == 0 && time(NULL) > deadline) {
            exit(3);
        }
    }
}

static void hex_field(FILE *f, const char *name, uintptr_t v, int last) {
    if (v) {
        fprintf(f, "    \"%s\": \"0x%lx\"%s\n", name, (unsigned long)v, last ? "" : ",");
    } else {
        fprintf(f, "    \"%s\": null%s\n", name, last ? "" : ",");
    }
}

static void write_manifest(const char *path, int dynamic) {
    char tmp[4096];
    snprintf(tmp, sizeof tmp, "%s.tmp", path);
    FILE *f = fopen(tmp, "w");
    if (!f) {
        return;
    }
    fprintf(f, "{\n  \"schema\": 1,\n  \"fixture\": \"memfixture\",\n");
    fprintf(f, "  \"pid\": %d,\n", dynamic ? (int)getpid() : 0);
    fprintf(f, "  \"functions\": {\n");
    hex_field(f, "main", (uintptr_t)&main, 0);
    hex_field(f, "spin", (uintptr_t)&spin, 0);
    hex_field(f, "phase_marker", (uintptr_t)&phase_marker, 1);
    fprintf(f, "  },\n  \"globals\": {\n");
    hex_field(f, "g_counter", (uintptr_t)&g_counter, 0);
    hex_field(f, "g_magic", (uintptr_t)&g_magic, 0);
    hex_field(f, "g_banner", (uintptr_t)g_banner, 0);
    hex_field(f, "g_table", (uintptr_t)g_table, 0);
    hex_field(f, "g_release", (uintptr_t)&g_release, 0);
    hex_field(f, "g_spins", (uintptr_t)&g_spins, 0);
    hex_field(f, "g_head", (uintptr_t)&g_head, 0);
    hex_field(f, "g_dangling", (uintptr_t)&g_dangling, 0);
    hex_field(f, "g_hole", (uintptr_t)&g_hole, 0);
    hex_field(f, "g_rwx", (uintptr_t)&g_rwx, 0);
    hex_field(f, "g_big", (uintptr_t)&g_big, 0);
    hex_field(f, "g_grown", (uintptr_t)&g_grown, 1);
    fprintf(f, "  },\n  \"values\": {\n");
    fprintf(f, "    \"g_counter\": \"0x1122334455667788\",\n");
    fprintf(f, "    \"g_magic\": \"0xc0ffee01\",\n");
    fprintf(f, "    \"g_banner\": \"PETARD-MEMFIXTURE v1\"\n");
    fprintf(f, "  }");
    if (dynamic) {
        struct node *a = g_head;
        struct node *b = a ? a->next : NULL;
        struct node *c = b ? b->next : NULL;
        fprintf(f, ",\n  \"dynamic\": {\n");
        hex_field(f, "node_a", (uintptr_t)a, 0);
        hex_field(f, "node_b", (uintptr_t)b, 0);
        hex_field(f, "node_c", (uintptr_t)c, 0);
        hex_field(f, "dangling", (uintptr_t)g_dangling, 0);
        hex_field(f, "hole_base", (uintptr_t)g_hole, 0);
        hex_field(f, "hole_none_page", g_hole ? (uintptr_t)g_hole + PAGE : 0, 0);
        hex_field(f, "rwx_page", (uintptr_t)g_rwx, 0);
        hex_field(f, "big_reserve", (uintptr_t)g_big, 0);
        fprintf(f, "    \"big_reserve_len\": %lu,\n", BIG_RESERVE);
        hex_field(f, "grown_block", (uintptr_t)g_grown, 0);
        fprintf(f, "    \"grown_block_len\": %lu\n", GROWN_BLOCK);
        fprintf(f, "  }");
    }
    fprintf(f, "\n}\n");
    fclose(f);
    rename(tmp, path);
}

static struct node *new_node(uint64_t value, const char *tag) {
    struct node *n = calloc(1, sizeof *n);
    if (!n) {
        exit(2);
    }
    n->value = value;
    strncpy(n->tag, tag, sizeof n->tag - 1);
    return n;
}

static void setup(void) {
    struct node *a = new_node(0xA1A1A1A1, "node-a");
    struct node *b = new_node(0xB2B2B2B2, "node-b");
    struct node *c = new_node(0xC3C3C3C3, "node-c");
    a->next = b;
    b->next = c;
    c->next = c;
    g_head = a;

    unsigned char *hole =
        mmap(NULL, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (hole != MAP_FAILED) {
        memset(hole, 0x11, PAGE);
        memset(hole + 2 * PAGE, 0x33, PAGE);
        mprotect(hole + PAGE, PAGE, PROT_NONE);
        g_hole = hole;
    }

    unsigned char *rwx = mmap(NULL, PAGE, PROT_READ | PROT_WRITE | PROT_EXEC,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (rwx != MAP_FAILED) {
        rwx[0] = 0xC3;
        g_rwx = rwx;
    }

    unsigned char *big = mmap(NULL, BIG_RESERVE, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (big != MAP_FAILED) {
        memset(big, 0xA5, 16);
        memcpy(big + BIG_RESERVE - 4, "END!", 4);
        g_big = big;
    }

    /* Last mapping change in setup, so no later small mmap can refill the gap. */
    void *gone = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (gone != MAP_FAILED) {
        munmap(gone, PAGE);
        g_dangling = (unsigned char *)gone + 0x10;
    }
}

int main(int argc, char **argv) {
    if (argc == 3 && strcmp(argv[1], "--manifest-static") == 0) {
        write_manifest(argv[2], 0);
        return 0;
    }
    const char *max_s = getenv("MEMFIXTURE_MAX_S");
    long limit = max_s ? strtol(max_s, NULL, 10) : 600;
    if (limit > 0) {
        deadline = time(NULL) + limit;
    }
    manifest_path = argc > 1 ? argv[1] : NULL;

    setup();
    if (manifest_path) {
        write_manifest(manifest_path, 1);
    }
    phase_marker(1);
    spin(1);

    g_grown = malloc(GROWN_BLOCK);
    if (g_grown) {
        g_grown[0] = 0x5A;
    }
    if (manifest_path) {
        write_manifest(manifest_path, 1);
    }
    phase_marker(2);
    spin(2);
    return 0;
}
