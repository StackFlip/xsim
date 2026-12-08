#ifndef XSIM_DISPLAY_PROTOCOL_H
#define XSIM_DISPLAY_PROTOCOL_H

#include <stdint.h>

/* Explicit little-endian fields, never a native C structure on the wire. */
#define XSIM_FRAME_HEADER_SIZE 48u
#define XSIM_FRAME_MAGIC 0x46535358u /* XSSF */
#define XSIM_FRAME_VERSION 1u
#define XSIM_FRAME_VERSION_SHM 2u
#define XSIM_FRAME_BGRA 0x42475241u
#define XSIM_FRAME_RGBA 0x52474241u
#define XSIM_FRAME_DIAGNOSTIC 1u
#define XSIM_FRAME_FLAG_SHM_RING 2u
#define XSIM_FRAME_MAX_DIMENSION 16384u
#define XSIM_FRAME_MAX_BYTES (128u * 1024u * 1024u)

/* Shared-memory triple-buffered frame ring (`frames.shm`).
 * 64-byte little-endian header at offset 0:
 *   0: magic (XSFR), 4: version (1), 8: header_size (64), 12: slot_count (3),
 *   16: slot_capacity (u64), 24: latest_sequence (u64), 32: latest_slot (u32),
 *   36: width (u32), 40: height (u32), 44: bytes_per_row (u32),
 *   48: pixel_format (u32), 52: payload_bytes (u64), 60: reserved (u32).
 * Slot `i` (`0..slot_count-1`) occupies offset `64 + i * slot_capacity`.
 * In XSSF v2 doorbells, `version = 2`,
 * `flags = (base_flags & 1) | XSIM_FRAME_FLAG_SHM_RING | ((slot & 0xffu) << 8)`,
 * and 0 pixel bytes follow on the Unix socket. */
#define XSIM_FRAME_SHM_MAGIC 0x52465358u /* XSFR */
#define XSIM_FRAME_SHM_VERSION 1u
#define XSIM_FRAME_SHM_HEADER_SIZE 64u
#define XSIM_FRAME_SHM_SLOTS 3u
#define XSIM_FRAME_SHM_SLOT_ALIGN 4096u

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
