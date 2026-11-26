/* Sum payload ballast so all TUs link. */
int payload_p0(void);
int payload_p1(void);
int payload_p2(void);
int payload_p3(void);
int payload_p4(void);
int payload_p5(void);
int payload_p6(void);
int payload_p7(void);

int payload_sum(void) {
    return payload_p0() + payload_p1() + payload_p2() + payload_p3()
         + payload_p4() + payload_p5() + payload_p6() + payload_p7();
}
