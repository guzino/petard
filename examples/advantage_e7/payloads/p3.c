/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p3[256];

int payload_p3(void) {
    unsigned acc = 3;
    for (unsigned k = 0; k < 256; k++) {
        g_p3[k] = (g_p3[k] + k + 3) * 2654435761u;
        acc ^= g_p3[k];
    }
    return (int)(acc & 0xffffu);
}
