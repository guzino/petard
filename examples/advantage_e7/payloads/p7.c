/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p7[256];

int payload_p7(void) {
    unsigned acc = 7;
    for (unsigned k = 0; k < 256; k++) {
        g_p7[k] = (g_p7[k] + k + 7) * 2654435761u;
        acc ^= g_p7[k];
    }
    return (int)(acc & 0xffffu);
}
