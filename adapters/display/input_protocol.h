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
static inline double xsim_input_double(const unsigned char *data)
{ union { uint64_t bits; double value; } storage = {xsim_read_u64(data)}; return storage.value; }
#endif
