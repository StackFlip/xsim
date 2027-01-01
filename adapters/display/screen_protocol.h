/* Messages between the screen library inside iOS (screen_client_sim.m) and the
 * screen server outside it (screen_server.c). Both sides are ours and are built
 * together, so the structures are the wire format and VERSION guards a mismatch.
 * Every request carries one Mach port descriptor and gets one reply. */
#ifndef XSIM_SCREEN_PROTOCOL_H
#define XSIM_SCREEN_PROTOCOL_H

#include <stdint.h>

#define XSIM_SCREEN_SERVICE "com.apple.CoreSimulator.SimFramebufferServer"
/* The image checks it too. The library and the server come from one preparation, so a longer reply needs no new one. */
#define XSIM_SCREEN_VERSION 1u
#define XSIM_SCREEN_MESSAGE 0x58534352 /* XSCR */
#define XSIM_SCREEN_NAME_SIZE 64u

enum xsim_screen_operation {
    XSIM_SCREEN_CONNECT = 1, /* Port: dies with the client. Reply: session and display. */
    XSIM_SCREEN_CREATE_SWAPCHAIN = 2, /* Reply: swapchain. */
    XSIM_SCREEN_PRESENT = 3, /* Port: the surface, or none if the server may know it already. */
    XSIM_SCREEN_DESTROY_SWAPCHAIN = 4,
};

enum xsim_screen_status {
    XSIM_SCREEN_OK = 0,
    XSIM_SCREEN_IO_ERROR = 5,
    XSIM_SCREEN_BUSY = 16,
    XSIM_SCREEN_INVALID = 22,
    XSIM_SCREEN_TOO_MANY = 24,
    XSIM_SCREEN_UNKNOWN_SURFACE = 1000, /* Send the request again with the surface's port. */
};

struct xsim_mach_header {
    uint32_t bits, size, remote_port, local_port, voucher_port;
    int32_t id;
};

struct xsim_mach_port_descriptor {
    uint32_t port, reserved;
    uint16_t reserved2;
    uint8_t disposition, type;
};

struct xsim_screen_rect { uint32_t x, y, width, height; };

struct xsim_screen_request {
    struct xsim_mach_header header;
    uint32_t descriptor_count;
    struct xsim_mach_port_descriptor port;
    uint32_t version, operation;
    unsigned char session[16];
    uint32_t swapchain, surface_id;
    uint64_t sequence, time;
    struct xsim_screen_rect damage;
};

struct xsim_screen_display {
    uint32_t width, height, scale, refresh_centihz;
    uint32_t canvas_width, canvas_height; /* What iOS draws. A mini's panel has fewer pixels. */
    char name[XSIM_SCREEN_NAME_SIZE], uid[XSIM_SCREEN_NAME_SIZE];
};

struct xsim_screen_reply {
    struct xsim_mach_header header;
    uint32_t version, status;
    unsigned char session[16];
    uint32_t swapchain, reserved;
    uint64_t present_time, next_time;
    struct xsim_screen_display display;
};

_Static_assert(sizeof(struct xsim_mach_header) == 24, "Mach header");
_Static_assert(sizeof(struct xsim_mach_port_descriptor) == 12, "Mach port descriptor");
_Static_assert(sizeof(struct xsim_screen_request) == 104, "screen request");
_Static_assert(sizeof(struct xsim_screen_reply) == 224, "screen reply");

#endif
