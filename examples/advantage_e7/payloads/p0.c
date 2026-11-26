/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p0[256];

int payload_p0(void) {
    unsigned acc = 0;
    for (unsigned k = 0; k < 256; k++) {
        g_p0[k] = (g_p0[k] + k + 0) * 2654435761u;
        acc ^= g_p0[k];
    }
    return (int)(acc & 0xffffu);
}
