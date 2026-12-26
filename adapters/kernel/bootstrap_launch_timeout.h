#ifndef XSIM_BOOTSTRAP_LAUNCH_TIMEOUT_H
#define XSIM_BOOTSTRAP_LAUNCH_TIMEOUT_H
/* The time limit of the boot helpers. A slow or emulated computer raises it with one setting. */
#define XSIM_LAUNCH_TIMEOUT_ENV "XSIM_BOOTSTRAP_LAUNCH_TIMEOUT_SECS"
#define XSIM_LAUNCH_TIMEOUT_MIN 10u
#define XSIM_LAUNCH_TIMEOUT_MAX 900u
#define XSIM_LAUNCH_TIMEOUT_DEFAULT 120u
#define XSIM_EXIT_LAUNCH_TIMEOUT 124

/* Parse a strictly decimal value in MIN..=MAX, or 0 for no limit; anything else yields the default. */
static unsigned xsim_parse_timeout(const char *text)
{
    if (!text || !*text) return XSIM_LAUNCH_TIMEOUT_DEFAULT;
    if (text[0] == '0' && !text[1]) return 0;
    unsigned long value = 0;
    for (; *text; ++text) {
        if (*text < '0' || *text > '9') return XSIM_LAUNCH_TIMEOUT_DEFAULT;
        value = value * 10 + (unsigned long)(*text - '0');
        if (value > XSIM_LAUNCH_TIMEOUT_MAX) return XSIM_LAUNCH_TIMEOUT_DEFAULT;
    }
    if (value < XSIM_LAUNCH_TIMEOUT_MIN) return XSIM_LAUNCH_TIMEOUT_DEFAULT;
    return (unsigned)value;
}

#endif
