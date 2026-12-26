/* Wire records between the Linux host power bridge (native/iokit_power_bridge.c)
 * and darlingserver's IOKit power root domain. One record per SOCK_SEQPACKET
 * message, host byte order; both ends run on the same x86_64 host.
 *
 * Bridge to server:
 *   HELLO      sent once, after the bridge holds a logind delay inhibitor for
 *              "sleep" and its PrepareForSleep match is installed. status is 0
 *              or a negative errno; value is logind's InhibitDelayMaxUSec, or 0
 *              on a computer without logind, where no SLEEP follows.
 *   SLEEP      logind PrepareForSleep(true). The server answers ACK_SLEEP with
 *              the same sequence once every notified client has responded.
 *   WAKE       logind PrepareForSleep(false). value is 1 if the bridge holds a
 *              delay inhibitor again, 0 if logind refused it (status).
 *   BUS_LOST   the system bus connection ended; the bridge closes next.
 * Server to bridge:
 *   ACK_SLEEP  the bridge closes its inhibitor so logind may suspend.
 *   STATE      diagnostic only: value = user clients << 32 | interest
 *              notifiers, sequence = current sleep serial.
 *
 * FLAG_SYNTHETIC marks a SLEEP or WAKE that came from the bridge's labeled test
 * control socket instead of logind. It exists only when the bridge was started
 * with --test-control.
 */
#ifndef XSIM_IOKIT_POWER_BRIDGE_H
#define XSIM_IOKIT_POWER_BRIDGE_H

#include <stdint.h>

#define XSIM_IOKIT_POWER_MAGIC 0x57504958u /* "XIPW" */
#define XSIM_IOKIT_POWER_VERSION 1
#define XSIM_IOKIT_POWER_ENV "XSIM_IOKIT_POWER_BRIDGE"

enum xsim_iokit_power_type {
    XSIM_IOKIT_POWER_HELLO = 1,
    XSIM_IOKIT_POWER_SLEEP = 2,
    XSIM_IOKIT_POWER_WAKE = 3,
    XSIM_IOKIT_POWER_BUS_LOST = 4,
    XSIM_IOKIT_POWER_ACK_SLEEP = 16,
    XSIM_IOKIT_POWER_STATE = 17,
    /* Never on the wire: the server's own record that the bridge socket closed. */
    XSIM_IOKIT_POWER_DISCONNECTED = 32,
};

enum {
    XSIM_IOKIT_POWER_FLAG_SYNTHETIC = 1u << 0,
    XSIM_IOKIT_POWER_FLAG_PREPARING = 1u << 1,  /* HELLO: PreparingForSleep was true */
    XSIM_IOKIT_POWER_FLAG_TEST_CONTROL = 1u << 2, /* HELLO: a test control socket is open */
};

struct xsim_iokit_power_record {
    uint32_t magic;
    uint16_t version;
    uint16_t type;
    uint32_t flags;
    int32_t status;
    uint64_t sequence;
    uint64_t value;
};

#ifdef __cplusplus
static_assert(sizeof(struct xsim_iokit_power_record) == 32, "fixed record size");
#else
_Static_assert(sizeof(struct xsim_iokit_power_record) == 32, "fixed record size");
#endif

#endif
