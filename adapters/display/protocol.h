#ifndef XSIM_DISPLAY_PROTOCOL_H
#define XSIM_DISPLAY_PROTOCOL_H

#include <stdint.h>

/* Explicit little-endian fields, never a native C structure on the wire. */
#define XSIM_FRAME_HEADER_SIZE 48u
#define XSIM_FRAME_MAGIC 0x46535358u /* XSSF */
#define XSIM_FRAME_VERSION 1u
#define XSIM_FRAME_BGRA 0x42475241u
#define XSIM_FRAME_RGBA 0x52474241u
#define XSIM_FRAME_DIAGNOSTIC 1u
#define XSIM_FRAME_MAX_DIMENSION 16384u
#define XSIM_FRAME_MAX_BYTES (128u * 1024u * 1024u)

static inline void xsim_write_u32(unsigned char *p, uint32_t v)
{
    for (unsigned i = 0; i != 4; ++i) p[i] = (unsigned char)(v >> (i * 8));
}

static inline void xsim_write_u64(unsigned char *p, uint64_t v)
{
    for (unsigned i = 0; i != 8; ++i) p[i] = (unsigned char)(v >> (i * 8));
}

static inline uint32_t xsim_read_u32(const unsigned char *p)
{
    uint32_t v = 0;
    for (unsigned i = 0; i != 4; ++i) v |= (uint32_t)p[i] << (i * 8);
    return v;
}

static inline uint64_t xsim_read_u64(const unsigned char *p)
{
    uint64_t v = 0;
    for (unsigned i = 0; i != 8; ++i) v |= (uint64_t)p[i] << (i * 8);
    return v;
}

/* Header offsets: magic 0, version 4, size 8, flags 12, sequence 16,
 * width 24, height 28, bytesPerRow 32, pixelFormat 36, payloadBytes 40. */

#endif
