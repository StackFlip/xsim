#ifndef XSIM_IOSURFACE_MODEL_H
#define XSIM_IOSURFACE_MODEL_H
/* Pure, allocation-free IOSurface model shared by the host IOSurface port
 * (iosurface_cpu.m), the IOSurface.Remote server and the offline unit test
 * (iosurface_model_test.c). No libc, Darwin or CoreFoundation dependency:
 * pixel-format geometry, the planar layout stored in the shared surface
 * header, the cross-process reader/writer lock word, the per-peer lock
 * ledger of IOSurface.Remote, and the simulator client's PlaneState record. */
#include <stddef.h>
#include <stdint.h>
#include "protocol.h"

#define XSIM_SURFACE_MAX_PLANES 16u
#define XSIM_SURFACE_LAYOUT_MAGIC 0x4c505358u /* 'XSPL' little-endian */
#define XSIM_SURFACE_ROW_ALIGN 64u
#define XSIM_SURFACE_MAX_BPE 0xffffu
#define XSIM_SURFACE_MAX_ELEMENT 0xffu

/* ---- Planar layout stored in the shared header page ------------------- */

/* Offsets are relative to the surface base address (pixel start). */
struct xsim_surface_plane {
    uint32_t width, height, offset, bytes_per_row, size, bytes_per_element;
    uint8_t element_width, element_height;
    uint16_t reserved0;
    uint32_t reserved1;
};
_Static_assert(sizeof(struct xsim_surface_plane) == 32, "fixed plane record");

struct xsim_surface_layout {
    uint32_t magic, plane_count, bytes_per_element;
    uint8_t element_width, element_height;
    uint16_t reserved;
    struct xsim_surface_plane planes[XSIM_SURFACE_MAX_PLANES];
};
_Static_assert(sizeof(struct xsim_surface_layout) == 16 + 32 * XSIM_SURFACE_MAX_PLANES,
               "fixed layout record");

/* ---- Apple simulator IOSurface client wire records --------------------- */

/* SurfaceState word indices decoded from the iOS 26.5 simulator client. */
#define XSIM_STATE_ID 1u
#define XSIM_STATE_ALLOC_SIZE 2u
#define XSIM_STATE_WIDTH 3u
#define XSIM_STATE_HEIGHT 4u
#define XSIM_STATE_BYTES_PER_ROW 5u
#define XSIM_STATE_PIXEL_OFFSET 6u
#define XSIM_STATE_PIXEL_FORMAT 7u
#define XSIM_STATE_PLANE_COUNT 9u
#define XSIM_STATE_BYTES_PER_ELEMENT 10u
#define XSIM_STATE_ELEMENT_WIDTH 11u
#define XSIM_STATE_ELEMENT_HEIGHT 12u
#define XSIM_STATE_SEED 13u
#define XSIM_STATE_WORDS 18u

/* "PlaneState" reply of Method 6, copied verbatim by the client into
 * +0x78 + index * 0x48. A 0xffff word at +0x02 marks an unloaded plane. */
struct xsim_plane_state {
    uint16_t reserved0;
    uint16_t unloaded_sentinel;
    uint32_t width, height, offset, bytes_per_row, size;
    uint32_t reserved1[4];
    uint16_t bytes_per_element;
    uint8_t element_width, element_height;
    uint32_t reserved2[7];
};
_Static_assert(sizeof(struct xsim_plane_state) == 0x48, "PlaneState is 72 bytes");
_Static_assert(offsetof(struct xsim_plane_state, unloaded_sentinel) == 0x02, "sentinel");
_Static_assert(offsetof(struct xsim_plane_state, width) == 0x04, "plane width");
_Static_assert(offsetof(struct xsim_plane_state, height) == 0x08, "plane height");
_Static_assert(offsetof(struct xsim_plane_state, offset) == 0x0c, "plane offset");
_Static_assert(offsetof(struct xsim_plane_state, bytes_per_row) == 0x10, "plane bytes per row");
_Static_assert(offsetof(struct xsim_plane_state, size) == 0x14, "plane size");
_Static_assert(offsetof(struct xsim_plane_state, bytes_per_element) == 0x28, "plane bpe");
_Static_assert(offsetof(struct xsim_plane_state, element_width) == 0x2a, "plane element width");
_Static_assert(offsetof(struct xsim_plane_state, element_height) == 0x2b, "plane element height");

/* The client computes a plane's address from the start of the mapping, so its
 * offset includes the header page (`pixel_offset`). */
static inline void xsim_plane_state_fill(struct xsim_plane_state *s, const struct xsim_surface_plane *p,
                                         uint32_t pixel_offset)
{
    *s = (struct xsim_plane_state){0};
    s->width = p->width;
    s->height = p->height;
    s->offset = pixel_offset + p->offset;
    s->bytes_per_row = p->bytes_per_row;
    s->size = p->size;
    s->bytes_per_element = (uint16_t)p->bytes_per_element;
    s->element_width = p->element_width;
    s->element_height = p->element_height;
}

/* ---- Pixel formats ----------------------------------------------------- */

/* planes == 0: packed (bpe/ew/eh describe one element). planes 2/3: YpCbCr
 * bi-/tri-planar; plane 0 uses bpe/ew, chroma planes use cbpe/cew over a
 * (width >> xs, height >> ys) grid, rounded up. */
struct xsim_format {
    uint32_t code;
    uint8_t bpe, ew, eh, planes, cbpe, cew, xs, ys;
};

static inline const struct xsim_format *xsim_format_lookup(uint32_t code)
{
    static const struct xsim_format table[] = {
        {0x4c303038u, 1, 1, 1, 0, 0, 0, 0, 0}, /* L008 */
        {0x41303038u, 1, 1, 1, 0, 0, 0, 0, 0}, /* A008 */
        {0x43303038u, 1, 1, 1, 0, 0, 0, 0, 0}, /* C008 */
        {0x4c353535u, 2, 1, 1, 0, 0, 0, 0, 0}, /* L555 */
        {0x4c353635u, 2, 1, 1, 0, 0, 0, 0, 0}, /* L565 */
        {0x35353531u, 2, 1, 1, 0, 0, 0, 0, 0}, /* 5551 */
        {0x34343434u, 2, 1, 1, 0, 0, 0, 0, 0}, /* 4444 */
        {0x32433038u, 2, 1, 1, 0, 0, 0, 0, 0}, /* 2C08 */
        {0x4c413038u, 2, 1, 1, 0, 0, 0, 0, 0}, /* LA08 */
        {0x4c413838u, 2, 1, 1, 0, 0, 0, 0, 0}, /* LA88 */
        {0x52473838u, 2, 1, 1, 0, 0, 0, 0, 0}, /* RG88 */
        {0x4c303136u, 2, 1, 1, 0, 0, 0, 0, 0}, /* L016 */
        {0x4c303068u, 2, 1, 1, 0, 0, 0, 0, 0}, /* L00h */
        {0x52313666u, 2, 1, 1, 0, 0, 0, 0, 0}, /* R16f */
        {0x62313667u, 2, 1, 1, 0, 0, 0, 0, 0}, /* b16g */
        {0x00000018u, 3, 1, 1, 0, 0, 0, 0, 0}, /* 24RGB */
        {0x32344247u, 3, 1, 1, 0, 0, 0, 0, 0}, /* 24BG */
        {0x00000020u, 4, 1, 1, 0, 0, 0, 0, 0}, /* 32ARGB */
        {0x42475241u, 4, 1, 1, 0, 0, 0, 0, 0}, /* BGRA */
        {0x52474241u, 4, 1, 1, 0, 0, 0, 0, 0}, /* RGBA */
        {0x41524742u, 4, 1, 1, 0, 0, 0, 0, 0}, /* ARGB */
        {0x41424752u, 4, 1, 1, 0, 0, 0, 0, 0}, /* ABGR */
        {0x5231306bu, 4, 1, 1, 0, 0, 0, 0, 0}, /* R10k */
        {0x6c313072u, 4, 1, 1, 0, 0, 0, 0, 0}, /* l10r */
        {0x42473130u, 4, 1, 1, 0, 0, 0, 0, 0}, /* BG10 */
        {0x77333072u, 4, 1, 1, 0, 0, 0, 0, 0}, /* w30r */
        {0x32433068u, 4, 1, 1, 0, 0, 0, 0, 0}, /* 2C0h */
        {0x32433136u, 4, 1, 1, 0, 0, 0, 0, 0}, /* 2C16 */
        {0x4c303066u, 4, 1, 1, 0, 0, 0, 0, 0}, /* L00f */
        {0x62343872u, 6, 1, 1, 0, 0, 0, 0, 0}, /* b48r */
        {0x52476841u, 8, 1, 1, 0, 0, 0, 0, 0}, /* RGhA */
        {0x52476861u, 8, 1, 1, 0, 0, 0, 0, 0}, /* RGha */
        {0x6c363472u, 8, 1, 1, 0, 0, 0, 0, 0}, /* l64r */
        {0x77343061u, 8, 1, 1, 0, 0, 0, 0, 0}, /* w40a */
        {0x62363461u, 8, 1, 1, 0, 0, 0, 0, 0}, /* b64a */
        {0x3243306fu, 8, 1, 1, 0, 0, 0, 0, 0}, /* 2C0f */
        {0x52476641u, 16, 1, 1, 0, 0, 0, 0, 0}, /* RGfA */
        {0x52476661u, 16, 1, 1, 0, 0, 0, 0, 0}, /* RGfa */
        {0x32767579u, 4, 2, 1, 0, 0, 0, 0, 0}, /* 2vuy */
        {0x79757673u, 4, 2, 1, 0, 0, 0, 0, 0}, /* yuvs */
        {0x79757666u, 4, 2, 1, 0, 0, 0, 0, 0}, /* yuvf */
        {0x76323130u, 16, 6, 1, 0, 0, 0, 0, 0}, /* v210 */
        {0x34323076u, 1, 1, 1, 2, 2, 1, 1, 1}, /* 420v */
        {0x34323066u, 1, 1, 1, 2, 2, 1, 1, 1}, /* 420f */
        {0x78343230u, 2, 1, 1, 2, 4, 1, 1, 1}, /* x420 */
        {0x78663230u, 2, 1, 1, 2, 4, 1, 1, 1}, /* xf20 */
        {0x70343230u, 4, 3, 1, 2, 8, 3, 1, 1}, /* p420 */
        {0x34323276u, 1, 1, 1, 2, 2, 1, 1, 0}, /* 422v */
        {0x34323266u, 1, 1, 1, 2, 2, 1, 1, 0}, /* 422f */
        {0x78343232u, 2, 1, 1, 2, 4, 1, 1, 0}, /* x422 */
        {0x78663232u, 2, 1, 1, 2, 4, 1, 1, 0}, /* xf22 */
        {0x70343232u, 4, 3, 1, 2, 8, 3, 1, 0}, /* p422 */
        {0x34343476u, 1, 1, 1, 2, 2, 1, 0, 0}, /* 444v */
        {0x34343466u, 1, 1, 1, 2, 2, 1, 0, 0}, /* 444f */
        {0x78343434u, 2, 1, 1, 2, 4, 1, 0, 0}, /* x444 */
        {0x78663434u, 2, 1, 1, 2, 4, 1, 0, 0}, /* xf44 */
        {0x70343434u, 4, 3, 1, 2, 8, 3, 0, 0}, /* p444 */
        {0x79343230u, 1, 1, 1, 3, 1, 1, 1, 1}, /* y420 */
        {0x66343230u, 1, 1, 1, 3, 1, 1, 1, 1}, /* f420 */
    };
    for (size_t i = 0; i < sizeof(table) / sizeof(table[0]); ++i) {
        if (table[i].code == code) return &table[i];
    }
    return 0;
}

/* Default packed bytes per element of a known pixel format; 0 if unknown or
 * planar. Legacy (pre-layout) shared headers derive geometry from this. */
static inline unsigned xsim_surface_format_bpe(uint32_t format)
{
    const struct xsim_format *f = xsim_format_lookup(format);
    return f && !f->planes ? f->bpe : 0u;
}

/* ---- Geometry ---------------------------------------------------------- */

static inline uint64_t xsim_div_ceil(uint64_t a, uint64_t b) { return (a + b - 1u) / b; }
static inline uint64_t xsim_align_up(uint64_t v, uint64_t a) { return (v + a - 1u) & ~(a - 1u); }
static inline uint64_t xsim_min_row_bytes(uint32_t width, uint32_t ew, uint32_t bpe)
{
    return xsim_div_ceil(width, ew ? ew : 1u) * bpe;
}

/* Creation request decoded from an IOSurface properties dictionary. Every
 * zero plane field means "unspecified", except offsets, which are explicit
 * only when their bit is set in plane_offset_mask. */
struct xsim_surface_request {
    uint32_t width, height, bytes_per_row, pixel_format;
    uint32_t bytes_per_element, element_width, element_height, alloc_size;
    uint32_t plane_count; /* entries of IOSurfacePlaneInfo; may exceed the cap */
    uint32_t plane_offset_mask;
    uint8_t has_bytes_per_element, has_plane_info, has_client_address, reserved;
    struct xsim_surface_plane planes[XSIM_SURFACE_MAX_PLANES];
    uint32_t plane_element_width[XSIM_SURFACE_MAX_PLANES];
    uint32_t plane_element_height[XSIM_SURFACE_MAX_PLANES];
};

struct xsim_surface_geometry {
    uint32_t bytes_per_row;
    uint64_t allocation_bytes;
    struct xsim_surface_layout layout;
};

static inline const char *xsim_plane_resolve(struct xsim_surface_plane *p, uint32_t ew, uint32_t eh,
                                             int has_offset, uint64_t *cursor)
{
    if (!p->width || !p->height) return "plane width or height missing";
    if (p->width > XSIM_FRAME_MAX_DIMENSION || p->height > XSIM_FRAME_MAX_DIMENSION)
        return "plane dimension above limit";
    if (ew > XSIM_SURFACE_MAX_ELEMENT || eh > XSIM_SURFACE_MAX_ELEMENT) return "plane element size above 255";
    p->element_width = (uint8_t)(ew ? ew : 1u);
    p->element_height = (uint8_t)(eh ? eh : 1u);
    if (!p->bytes_per_element) p->bytes_per_element = 1u;
    if (p->bytes_per_element > XSIM_SURFACE_MAX_BPE) return "plane bytes per element above 65535";
    uint64_t min_row = xsim_min_row_bytes(p->width, p->element_width, p->bytes_per_element);
    if (!p->bytes_per_row) {
        uint64_t row = xsim_align_up(min_row, XSIM_SURFACE_ROW_ALIGN);
        if (row > XSIM_FRAME_MAX_BYTES) return "plane bytes per row above limit";
        p->bytes_per_row = (uint32_t)row;
    }
    if (p->bytes_per_row < min_row) return "plane bytes per row below width * bytes per element";
    uint64_t need = (uint64_t)p->bytes_per_row * xsim_div_ceil(p->height, p->element_height);
    if (need > XSIM_FRAME_MAX_BYTES) return "plane size above limit";
    if (!p->size) p->size = (uint32_t)need;
    if (p->size < need) return "plane size below bytes per row * rows";
    if (p->size > XSIM_FRAME_MAX_BYTES) return "plane size above limit";
    if (!has_offset) {
        uint64_t offset = xsim_align_up(*cursor, XSIM_SURFACE_ROW_ALIGN);
        if (offset > XSIM_FRAME_MAX_BYTES) return "plane offset above limit";
        p->offset = (uint32_t)offset;
        uint64_t end = offset + p->size;
        if (end > XSIM_FRAME_MAX_BYTES) return "plane end above limit";
        if (end > *cursor) *cursor = end;
    } else {
        /* Apple compressed/aux-header planar surfaces place an inline metadata
         * header before p->offset while including it in p->size, so
         * p->offset + p->size double-counts the header. Check the pixel span. */
        uint64_t pixel_end = (uint64_t)p->offset + need;
        if (pixel_end > XSIM_FRAME_MAX_BYTES) return "plane end above limit";
        if (pixel_end > *cursor) *cursor = pixel_end;
    }
    return 0;
}

/* Expand a known planar pixel format into unspecified-offset plane records. */
static inline void xsim_synthesize_planes(struct xsim_surface_request *req, const struct xsim_format *f)
{
    req->plane_count = f->planes;
    req->plane_offset_mask = 0;
    for (uint32_t i = 0; i < f->planes; ++i) {
        int chroma = i != 0;
        uint32_t xs = chroma ? f->xs : 0u, ys = chroma ? f->ys : 0u;
        req->planes[i] = (struct xsim_surface_plane){0};
        req->planes[i].width = (uint32_t)xsim_div_ceil(req->width, 1u << xs);
        req->planes[i].height = (uint32_t)xsim_div_ceil(req->height, 1u << ys);
        req->planes[i].bytes_per_element = chroma ? f->cbpe : f->bpe;
        req->plane_element_width[i] = chroma ? f->cew : f->ew;
        req->plane_element_height[i] = 1u;
    }
}

static inline const char *xsim_compute_planar(struct xsim_surface_request *req, struct xsim_surface_geometry *out,
                                              uint64_t *cursor)
{
    if (req->plane_count > XSIM_SURFACE_MAX_PLANES) return "more than 16 planes";
    uint64_t size_sum = 0;
    for (uint32_t i = 0; i < req->plane_count; ++i) {
        struct xsim_surface_plane *p = &req->planes[i];
        const char *why = xsim_plane_resolve(p, req->plane_element_width[i], req->plane_element_height[i],
                                             (req->plane_offset_mask >> i) & 1u, cursor);
        if (why) return why;
        size_sum += p->size;
        if (size_sum > XSIM_FRAME_MAX_BYTES) return "total plane size above limit";
        if (size_sum > *cursor) *cursor = size_sum;
        out->layout.planes[i] = *p;
    }
    out->layout.plane_count = req->plane_count;
    out->bytes_per_row = req->bytes_per_row;
    out->layout.bytes_per_element = req->has_bytes_per_element ? req->bytes_per_element : 0u;
    return 0;
}

static inline const char *xsim_compute_packed(const struct xsim_surface_request *req, const struct xsim_format *f,
                                              struct xsim_surface_geometry *out, uint64_t *cursor)
{
    uint32_t bpe = req->has_bytes_per_element ? req->bytes_per_element : (f ? f->bpe : 0u);
    if (!bpe) return f ? "zero bytes per element" : "unknown pixel format without IOSurfaceBytesPerElement";
    if (bpe > XSIM_SURFACE_MAX_BPE) return "bytes per element above 65535";
    uint64_t min_row = xsim_min_row_bytes(req->width, out->layout.element_width, bpe);
    uint64_t row = req->bytes_per_row ? req->bytes_per_row : xsim_align_up(min_row, XSIM_SURFACE_ROW_ALIGN);
    if (row < min_row) return "bytes per row below width * bytes per element";
    uint64_t bytes = row * xsim_div_ceil(req->height, out->layout.element_height);
    if (row > XSIM_FRAME_MAX_BYTES || bytes > XSIM_FRAME_MAX_BYTES) return "pixel bytes above limit";
    out->bytes_per_row = (uint32_t)row;
    out->layout.bytes_per_element = bpe;
    *cursor = bytes;
    return 0;
}

/* Returns 0 and fills *out on success; otherwise a static failure reason.
 * May rewrite req->planes when a planar format is synthesized. */
static inline const char *xsim_surface_compute(struct xsim_surface_request *req, struct xsim_surface_geometry *out)
{
    *out = (struct xsim_surface_geometry){0};
    if (!req->width || !req->height) return "width or height missing or zero";
    if (req->width > XSIM_FRAME_MAX_DIMENSION || req->height > XSIM_FRAME_MAX_DIMENSION)
        return "dimension above limit";
    const struct xsim_format *f = xsim_format_lookup(req->pixel_format);
    uint32_t ew = req->element_width ? req->element_width : (f && !f->planes ? f->ew : 1u);
    uint32_t eh = req->element_height ? req->element_height : (f && !f->planes ? f->eh : 1u);
    if (ew > XSIM_SURFACE_MAX_ELEMENT || eh > XSIM_SURFACE_MAX_ELEMENT) return "element size above 255";
    out->layout.magic = XSIM_SURFACE_LAYOUT_MAGIC;
    out->layout.element_width = (uint8_t)ew;
    out->layout.element_height = (uint8_t)eh;
    uint64_t cursor = 0;
    const char *why;
    if (req->has_plane_info) {
        if (!req->plane_count) return "empty IOSurfacePlaneInfo";
        why = xsim_compute_planar(req, out, &cursor);
    } else if (f && f->planes && !req->has_bytes_per_element) {
        xsim_synthesize_planes(req, f);
        why = xsim_compute_planar(req, out, &cursor);
    } else {
        why = xsim_compute_packed(req, f, out, &cursor);
    }
    if (why) return why;
    uint64_t alloc = req->alloc_size ? req->alloc_size : cursor;
    if (alloc < cursor) return "IOSurfaceAllocSize below required bytes";
    if (!alloc || alloc > XSIM_FRAME_MAX_BYTES) return "allocation bytes above limit";
    out->allocation_bytes = alloc;
    return 0;
}

static inline int xsim_plane_valid(const struct xsim_surface_plane *p, uint64_t alloc)
{
    if (!p->width || !p->height || p->width > XSIM_FRAME_MAX_DIMENSION ||
        p->height > XSIM_FRAME_MAX_DIMENSION || !p->element_width || !p->element_height ||
        !p->bytes_per_element || p->bytes_per_element > XSIM_SURFACE_MAX_BPE) return 0;
    uint64_t min_row = xsim_min_row_bytes(p->width, p->element_width, p->bytes_per_element);
    uint64_t need = (uint64_t)p->bytes_per_row * xsim_div_ceil(p->height, p->element_height);
    return p->bytes_per_row >= min_row && p->size >= need && p->size <= alloc && need <= alloc &&
        (uint64_t)p->offset <= alloc - need;
}

/* Validates a layout read back from shared memory. */
static inline int xsim_layout_valid(const struct xsim_surface_layout *l, uint32_t width, uint32_t height,
                                    uint32_t stride, uint64_t alloc)
{
    if (l->magic != XSIM_SURFACE_LAYOUT_MAGIC || l->plane_count > XSIM_SURFACE_MAX_PLANES ||
        !l->element_width || !l->element_height) return 0;
    if (!l->plane_count) {
        uint64_t min_row = xsim_min_row_bytes(width, l->element_width, l->bytes_per_element);
        return l->bytes_per_element && l->bytes_per_element <= XSIM_SURFACE_MAX_BPE && stride >= min_row &&
            alloc >= (uint64_t)stride * xsim_div_ceil(height, l->element_height);
    }
    uint64_t size_sum = 0;
    for (uint32_t i = 0; i < l->plane_count; ++i) {
        if (!xsim_plane_valid(&l->planes[i], alloc)) return 0;
        size_sum += l->planes[i].size;
        if (size_sum > alloc) return 0;
    }
    return 1;
}

/* Plane `index` of a surface. Non-planar surfaces answer index 0 with their
 * surface-level geometry, as IOSurfaceGet*OfPlane(surface, 0) does. */
static inline int xsim_layout_plane(const struct xsim_surface_layout *l, uint32_t width, uint32_t height,
                                    uint32_t stride, uint64_t alloc, uint32_t index,
                                    struct xsim_surface_plane *out)
{
    if (l->plane_count) {
        if (index >= l->plane_count || index >= XSIM_SURFACE_MAX_PLANES) return -1;
        *out = l->planes[index];
        return 0;
    }
    if (index) return -1;
    *out = (struct xsim_surface_plane){0};
    out->width = width;
    out->height = height;
    out->bytes_per_row = stride;
    out->size = alloc > UINT32_MAX ? UINT32_MAX : (uint32_t)alloc;
    out->bytes_per_element = l->bytes_per_element;
    out->element_width = l->element_width;
    out->element_height = l->element_height;
    return 0;
}

/* ---- Cross-process reader/writer lock word ----------------------------- */

/* Bit 31 = writer; bits 0..30 = number of processes/objects holding a read
 * slot. Each object takes at most one read slot and holds recursion locally.
 * Results: 0 locked/unlocked, 1 contended (retry), -1 invalid request. */
#define XSIM_RW_WRITER 0x80000000u
#define XSIM_RW_READERS 0x7fffffffu
#define XSIM_LOCK_READ_ONLY 1u

static inline int xsim_rw_try_read(uint32_t *word, uint32_t *reads, uint32_t writes)
{
    if (*reads == UINT32_MAX) return -1;
    if (*reads) { ++*reads; return 0; }
    if (writes) { __atomic_add_fetch(word, 1u, __ATOMIC_ACQUIRE); *reads = 1; return 0; }
    uint32_t w = __atomic_load_n(word, __ATOMIC_RELAXED);
    for (;;) {
        if ((w & XSIM_RW_WRITER) || (w & XSIM_RW_READERS) == XSIM_RW_READERS) return 1;
        if (__atomic_compare_exchange_n(word, &w, w + 1u, 0, __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) break;
    }
    *reads = 1;
    return 0;
}

static inline int xsim_rw_try_write(uint32_t *word, uint32_t reads, uint32_t *writes)
{
    if (*writes == UINT32_MAX) return -1;
    if (*writes) { ++*writes; return 0; }
    uint32_t expected = reads ? 1u : 0u; /* only our own read slot may remain */
    if (!__atomic_compare_exchange_n(word, &expected, expected | XSIM_RW_WRITER, 0,
                                     __ATOMIC_ACQUIRE, __ATOMIC_RELAXED)) return 1;
    *writes = 1;
    return 0;
}

static inline int xsim_rw_try_lock(uint32_t *word, uint32_t *reads, uint32_t *writes, uint32_t options)
{
    return (options & XSIM_LOCK_READ_ONLY) ? xsim_rw_try_read(word, reads, *writes)
                                           : xsim_rw_try_write(word, *reads, writes);
}

static inline int xsim_rw_unlock(uint32_t *word, uint32_t *reads, uint32_t *writes, uint32_t options)
{
    if (options & XSIM_LOCK_READ_ONLY) {
        if (!*reads) return -1;
        if (--*reads == 0) __atomic_sub_fetch(word, 1u, __ATOMIC_RELEASE);
        return 0;
    }
    if (!*writes) return -1;
    if (--*writes == 0) __atomic_and_fetch(word, ~XSIM_RW_WRITER, __ATOMIC_RELEASE);
    return 0;
}

/* ---- IOSurface.Remote per-peer lock ledger ----------------------------- */

struct xsim_peer_locks { uint32_t read_count, write_count; };
struct xsim_alloc_locks {
    const void *write_owner;
    uint32_t write_count, total_reads, write_options;
};

enum { XSIM_LEDGER_OK = 0, XSIM_LEDGER_BUSY = 1, XSIM_LEDGER_INVALID = 2 };

/* Readers share; one peer may write, recursively, and may also hold its own
 * reads. A peer can never wait on a lock only another XPC message can free. */
static inline int xsim_ledger_check_lock(const struct xsim_alloc_locks *a, const struct xsim_peer_locks *r,
                                         const void *peer, uint32_t options)
{
    if (a->write_owner && a->write_owner != peer) return XSIM_LEDGER_BUSY;
    if (options & XSIM_LOCK_READ_ONLY)
        return r->read_count == UINT32_MAX || a->total_reads == UINT32_MAX ? XSIM_LEDGER_INVALID : XSIM_LEDGER_OK;
    if (a->total_reads != r->read_count) return XSIM_LEDGER_BUSY;
    return r->write_count == UINT32_MAX ? XSIM_LEDGER_INVALID : XSIM_LEDGER_OK;
}

static inline int xsim_ledger_idle(const struct xsim_alloc_locks *a)
{
    return !a->total_reads && !a->write_count;
}

static inline void xsim_ledger_commit_lock(struct xsim_alloc_locks *a, struct xsim_peer_locks *r,
                                           const void *peer, uint32_t options)
{
    if (options & XSIM_LOCK_READ_ONLY) { ++r->read_count; ++a->total_reads; return; }
    if (!a->write_count) { a->write_owner = peer; a->write_options = options; }
    ++r->write_count;
    ++a->write_count;
}

static inline int xsim_ledger_check_unlock(const struct xsim_peer_locks *r, uint32_t options)
{
    uint32_t held = (options & XSIM_LOCK_READ_ONLY) ? r->read_count : r->write_count;
    return held ? XSIM_LEDGER_OK : XSIM_LEDGER_INVALID;
}

/* Resolves the effective unlock options for this peer's ledger. When the caller
 * asks to unlock read/write without matching its held mode, falls back to the
 * opposite held mode rather than rejecting with 0xe00002c2 and leaking locks. */
static inline int xsim_ledger_resolve_unlock(const struct xsim_peer_locks *r, uint32_t options,
                                             uint32_t *resolved_options)
{
    uint32_t opts = options & 3u;
    if (opts & XSIM_LOCK_READ_ONLY) {
        if (r->read_count > 0u) { *resolved_options = opts; return XSIM_LEDGER_OK; }
        if (r->write_count > 0u) { *resolved_options = opts & ~XSIM_LOCK_READ_ONLY; return XSIM_LEDGER_OK; }
        return XSIM_LEDGER_INVALID;
    }
    if (r->write_count > 0u) { *resolved_options = opts; return XSIM_LEDGER_OK; }
    if (r->read_count > 0u) { *resolved_options = opts | XSIM_LOCK_READ_ONLY; return XSIM_LEDGER_OK; }
    return XSIM_LEDGER_INVALID;
}

static inline void xsim_ledger_commit_unlock(struct xsim_alloc_locks *a, struct xsim_peer_locks *r, uint32_t options)
{
    if (options & XSIM_LOCK_READ_ONLY) { --r->read_count; --a->total_reads; return; }
    --r->write_count;
    if (--a->write_count == 0) { a->write_owner = 0; a->write_options = 0; }
}

#endif
