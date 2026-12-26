#ifndef XSIM_DISPLAY_INPUT_PROTOCOL_H
#define XSIM_DISPLAY_INPUT_PROTOCOL_H
#include "protocol.h"
#define XSIM_INPUT_MAGIC 0x494d5358u
#define XSIM_INPUT_VERSION 1u
#define XSIM_INPUT_SIZE 48u
#define XSIM_INPUT_TOUCH 1u
#define XSIM_INPUT_KEYBOARD 2u
#define XSIM_INPUT_BUTTON 3u
#define XSIM_BUTTON_HOME 0u
#define XSIM_BUTTON_LOCK 1u
#define XSIM_BUTTON_RINGER 401u
#define XSIM_BUTTON_VOLUME_UP 405u
#define XSIM_BUTTON_VOLUME_DOWN 406u
#define XSIM_INPUT_DOWN 1u
#define XSIM_INPUT_UP 2u
#define XSIM_INPUT_MOVE 3u
/* Little-endian packet: magic/version/size/type, sequence64, normalized
 * x/y doubles, HID keyboard usage32, touch finger index (0 or 1), or
 * Indigo button source32 (0=Home, 1=Lock, 401=Ringer, 405=VolUp, 406=VolDown),
 * state32. Keyboard pages are fixed to keyboard7; buttons target main screen buttons.
 * The Darwin sender creates Mach timestamps and owns all Mach rights. */
/* Mach messages between indigo-input-bridge and xsim's own input library inside iOS (input_client_sim.m). Both are
 * ours and are built together. The last character of an id is the version, so two different builds refuse each other. */
#define XSIM_INPUT_REGISTER 0x58495231 /* XIR1: the library's event port, as the message's reply port. */
#define XSIM_INPUT_EVENT 0x58494531 /* XIE1 */
struct xsim_input_event {
    uint32_t bits, size, remote_port, local_port, voucher_port;
    int32_t id;
    uint64_t time; /* mach_absolute_time */
    uint32_t type, code, state, touching[2], reserved; /* type, code and state as in the packet above. */
    double x[2], y[2];
};
_Static_assert(sizeof(struct xsim_input_event) == 88, "input event");
static inline double xsim_input_double(const unsigned char *data)
{ union { uint64_t bits; double value; } storage = {xsim_read_u64(data)}; return storage.value; }
#endif
