/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p4[256];

int payload_p4(void) {
    unsigned acc = 4;
    for (unsigned k = 0; k < 256; k++) {
        g_p4[k] = (g_p4[k] + k + 4) * 2654435761u;
        acc ^= g_p4[k];
    }
    return (int)(acc & 0xffffu);
}
