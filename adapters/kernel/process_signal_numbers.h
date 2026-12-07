#ifndef XSIM_PROCESS_SIGNAL_NUMBERS_H
#define XSIM_PROCESS_SIGNAL_NUMBERS_H
/* Preserve Darling's existing Darwin-to-Linux mapping, including its
 * emulated STOP (Linux STKFLT). Signal 7 is unused by Darwin. */
static inline int xsim_linux_signal(int signal) {
    static const unsigned char map[32]={0,1,2,3,4,5,6,0,8,9,7,11,31,13,14,15,23,16,20,18,17,21,22,29,24,25,26,27,28,30,10,12};
    return signal >= 0 && signal < 32 ? map[signal] : 0;
}
#endif
