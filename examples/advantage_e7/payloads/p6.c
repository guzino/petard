/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p6[256];

int payload_p6(void) {
    unsigned acc = 6;
    for (unsigned k = 0; k < 256; k++) {
        g_p6[k] = (g_p6[k] + k + 6) * 2654435761u;
        acc ^= g_p6[k];
    }
    return (int)(acc & 0xffffu);
}
