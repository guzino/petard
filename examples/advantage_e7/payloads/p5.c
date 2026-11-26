/* Compile ballast for E7 rebuild-tax demo. */
static volatile unsigned g_p5[256];

int payload_p5(void) {
    unsigned acc = 5;
    for (unsigned k = 0; k < 256; k++) {
        g_p5[k] = (g_p5[k] + k + 5) * 2654435761u;
        acc ^= g_p5[k];
    }
    return (int)(acc & 0xffffu);
}
