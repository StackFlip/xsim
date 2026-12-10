#ifndef XSIM_DISPLAY_INDIGO_WIRE_H
#define XSIM_DISPLAY_INDIGO_WIRE_H
#include "protocol.h"
/* The supplied Intel SimulatorKit/SimulatorHID ABI uses 160-byte records.
 * This is a wire encoder, not an IOHID implementation. */
#define XSIM_INDIGO_RECORD_SIZE 160u
#define XSIM_INDIGO_KEYBOARD_SIZE 192u
#define XSIM_INDIGO_TOUCH_SIZE 352u
#define XSIM_INDIGO_MULTITOUCH_SIZE 512u
#define XSIM_INDIGO_KEYBOARD_TARGET 100u
#define XSIM_INDIGO_MAIN_SCREEN_TARGET 50u
#define XSIM_INDIGO_MAIN_SCREEN_BUTTONS_TARGET 51u
static void xsim_indigo_double(unsigned char *out, double value)
{ union { double value; uint64_t bits; } storage = {value}; xsim_write_u64(out, storage.bits); }
static void xsim_indigo_header(unsigned char *out, uint32_t port, uint32_t size, uint8_t records)
{
    for (uint32_t i = 0; i < size; ++i) out[i] = 0;
    xsim_write_u32(out, 19); xsim_write_u32(out + 4, size); xsim_write_u32(out + 8, port);
    xsim_write_u32(out + 24, XSIM_INDIGO_RECORD_SIZE); out[28] = records;
}
static inline void xsim_indigo_keyboard(unsigned char *out, uint32_t port, uint64_t time,
                                       uint32_t page, uint32_t usage, int down)
{
    xsim_indigo_header(out, port, XSIM_INDIGO_KEYBOARD_SIZE, 1);
    unsigned char *data = out + 32;
    xsim_write_u32(data, 2); xsim_write_u64(data + 4, time);
    xsim_write_u32(data + 16, 10001); /* Original HID arbitrary source. */
    xsim_write_u32(data + 20, down ? 1 : 2); xsim_write_u32(data + 24, XSIM_INDIGO_KEYBOARD_TARGET);
    xsim_write_u32(data + 28, usage); xsim_write_u32(data + 36, page);
    /* Timestamp is already in Mach units, so the original decoder's +0x91
     * conversion bit remains clear. */
}
static inline void xsim_indigo_button(unsigned char *out, uint32_t port, uint64_t time,
                                      uint32_t source, int down)
{
    xsim_indigo_header(out, port, XSIM_INDIGO_KEYBOARD_SIZE, 1);
    unsigned char *data = out + 32;
    xsim_write_u32(data, 2); xsim_write_u64(data + 4, time);
    xsim_write_u32(data + 16, source); /* 0 = IndigoButtonEventSourceHomeButton (0x0C/0x40). */
    xsim_write_u32(data + 20, down ? 1 : 2);
    xsim_write_u32(data + 24, XSIM_INDIGO_MAIN_SCREEN_BUTTONS_TARGET);
}
static inline void xsim_indigo_touch(unsigned char *out, uint32_t port, uint64_t time,
                                    double x, double y, int down, int moving)
{
    xsim_indigo_header(out, port, XSIM_INDIGO_TOUCH_SIZE, 2);
    for (unsigned record = 0; record < 2; ++record) {
        unsigned char *data = out + 32 + record * XSIM_INDIGO_RECORD_SIZE;
        xsim_write_u32(data, 11); xsim_write_u64(data + 4, time);
        xsim_write_u32(data + 16, record ? 1 : 0x400002);
        xsim_write_u32(data + 20, record ? 2 : 1);
        xsim_write_u32(data + 24, moving ? 4 : 3);
        xsim_indigo_double(data + 28, x); xsim_indigo_double(data + 36, y);
        xsim_indigo_double(data + 52, down ? 1 : 0);
        xsim_write_u32(data + 68, down ? 1 : 0); xsim_write_u32(data + 72, down ? 1 : 0);
        xsim_write_u32(data + 76, XSIM_INDIGO_MAIN_SCREEN_TARGET); xsim_write_u32(data + 80, record ? 2 : 1);
        xsim_write_u32(data + 84, 2);
    }
}
static inline void xsim_indigo_multitouch(unsigned char *out, uint32_t port, uint64_t time,
                                          double x0, double y0, int down0, int moving0,
                                          double x1, double y1, int down1, int moving1)
{
    xsim_indigo_header(out, port, XSIM_INDIGO_MULTITOUCH_SIZE, 3);
    const double xs[3] = {(x0 + x1) * 0.5, x0, x1};
    const double ys[3] = {(y0 + y1) * 0.5, y0, y1};
    const int downs[3] = {(down0 || down1) ? 1 : 0, down0 ? 1 : 0, down1 ? 1 : 0};
    const int moves[3] = {(moving0 || moving1) ? 1 : 0, moving0 ? 1 : 0, moving1 ? 1 : 0};
    for (unsigned record = 0; record < 3; ++record) {
        unsigned char *data = out + 32 + record * XSIM_INDIGO_RECORD_SIZE;
        xsim_write_u32(data, 11); xsim_write_u64(data + 4, time);
        xsim_write_u32(data + 16, record ? 1u : 0x400002u);
        xsim_write_u32(data + 20, record + 1u);
        xsim_write_u32(data + 24, moves[record] ? 4u : 3u);
        xsim_indigo_double(data + 28, xs[record]); xsim_indigo_double(data + 36, ys[record]);
        xsim_indigo_double(data + 52, downs[record] ? 1.0 : 0.0);
        xsim_write_u32(data + 68, downs[record] ? 1u : 0u); xsim_write_u32(data + 72, downs[record] ? 1u : 0u);
        xsim_write_u32(data + 76, XSIM_INDIGO_MAIN_SCREEN_TARGET); xsim_write_u32(data + 80, record + 1u);
        xsim_write_u32(data + 84, 2u);
    }
}
#endif
