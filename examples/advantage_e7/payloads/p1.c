/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p1[256];

int payload_p1(void) {
    unsigned acc = 1;
    for (unsigned k = 0; k < 256; k++) {
        g_p1[k] = (g_p1[k] + k + 1) * 2654435761u;
        acc ^= g_p1[k];
    }
    return (int)(acc & 0xffffu);
}
