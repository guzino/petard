/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p2[256];

int payload_p2(void) {
    unsigned acc = 2;
    for (unsigned k = 0; k < 256; k++) {
        g_p2[k] = (g_p2[k] + k + 2) * 2654435761u;
        acc ^= g_p2[k];
    }
    return (int)(acc & 0xffffu);
}
