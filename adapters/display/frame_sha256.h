#ifndef XSIM_DISPLAY_FRAME_SHA256_H
#define XSIM_DISPLAY_FRAME_SHA256_H

/* Hash the exact copied pixel payload without introducing a Darwin crypto
 * provider dependency. Qt and PNG readback verify this hash independently. */
#include <stdint.h>
struct xsim_frame_hash {
    uint32_t state[8];
    uint64_t bytes;
    unsigned used;
    unsigned char block[64];
};
static uint32_t xsim_frame_rotr(uint32_t value, unsigned count)
{ return (value >> count) | (value << (32 - count)); }
static void xsim_frame_hash_block(struct xsim_frame_hash *s, const unsigned char *p)
{
    static const uint32_t constants[64] = {
        0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
        0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
        0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
        0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
        0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
        0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
        0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
        0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2,
    };
    uint32_t words[64];
    for (unsigned i = 0; i < 16; ++i) {
        const unsigned char *v = p + i * 4;
        words[i] = ((uint32_t)v[0] << 24) | ((uint32_t)v[1] << 16) | ((uint32_t)v[2] << 8) | v[3];
    }
    for (unsigned i = 16; i < 64; ++i) {
        uint32_t a = words[i - 15], b = words[i - 2];
        words[i] = words[i - 16] + (xsim_frame_rotr(a, 7) ^ xsim_frame_rotr(a, 18) ^ (a >> 3)) +
                   words[i - 7] + (xsim_frame_rotr(b, 17) ^ xsim_frame_rotr(b, 19) ^ (b >> 10));
    }
    uint32_t a=s->state[0], b=s->state[1], c=s->state[2], d=s->state[3];
    uint32_t e=s->state[4], f=s->state[5], g=s->state[6], h=s->state[7];
    for (unsigned i = 0; i < 64; ++i) {
        uint32_t one = h + (xsim_frame_rotr(e, 6) ^ xsim_frame_rotr(e, 11) ^ xsim_frame_rotr(e, 25)) +
                       ((e & f) ^ (~e & g)) + constants[i] + words[i];
        uint32_t two = (xsim_frame_rotr(a, 2) ^ xsim_frame_rotr(a, 13) ^ xsim_frame_rotr(a, 22)) +
                       ((a & b) ^ (a & c) ^ (b & c));
        h=g; g=f; f=e; e=d+one; d=c; c=b; b=a; a=one+two;
    }
    s->state[0]+=a; s->state[1]+=b; s->state[2]+=c; s->state[3]+=d;
    s->state[4]+=e; s->state[5]+=f; s->state[6]+=g; s->state[7]+=h;
}
static void xsim_frame_sha256(const void *pixels, unsigned long size, unsigned char digest[32])
{
    struct xsim_frame_hash s = {.state = {0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,
                                        0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19}, .bytes = size};
    const unsigned char *p = pixels;
    while (size--) {
        s.block[s.used++] = *p++;
        if (s.used == 64) { xsim_frame_hash_block(&s, s.block); s.used = 0; }
    }
    uint64_t bits = s.bytes * 8;
    s.block[s.used++] = 0x80;
    if (s.used > 56) {
        while (s.used < 64) s.block[s.used++] = 0;
        xsim_frame_hash_block(&s, s.block); s.used = 0;
    }
    while (s.used < 56) s.block[s.used++] = 0;
    for (unsigned i = 0; i < 8; ++i) s.block[56 + i] = (unsigned char)(bits >> (56 - i * 8));
    xsim_frame_hash_block(&s, s.block);
    for (unsigned i = 0; i < 32; ++i) digest[i] = (unsigned char)(s.state[i / 4] >> (24 - (i % 4) * 8));
}
#endif
