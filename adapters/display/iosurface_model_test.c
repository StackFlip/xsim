#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define XSIM_OSSERIALIZE_NO_CF
#include "iosurface_model.h"
#include "iosurface_osserialize.h"

static void test_plane_state_fill_and_packed(void)
{
    struct xsim_surface_request req = {0};
    req.width = 64;
    req.height = 32;
    req.pixel_format = 0x42475241u; /* BGRA */

    struct xsim_surface_geometry geom;
    assert(xsim_surface_compute(&req, &geom) == 0);
    assert(geom.layout.plane_count == 0);
    assert(geom.bytes_per_row >= 64u * 4u);
    assert(geom.allocation_bytes >= (uint64_t)geom.bytes_per_row * 32u);
    assert(xsim_layout_valid(&geom.layout, req.width, req.height, geom.bytes_per_row,
                             geom.allocation_bytes));

    struct xsim_surface_plane plane0;
    assert(xsim_layout_plane(&geom.layout, req.width, req.height, geom.bytes_per_row,
                             geom.allocation_bytes, 0, &plane0) == 0);
    assert(xsim_layout_plane(&geom.layout, req.width, req.height, geom.bytes_per_row,
                             geom.allocation_bytes, 1, &plane0) == -1);

    struct xsim_plane_state wire;
    xsim_plane_state_fill(&wire, &plane0, 4096);
    assert(wire.unloaded_sentinel == 0);
    assert(wire.width == 64);
    assert(wire.height == 32);
    assert(wire.offset == 4096);
    assert(wire.bytes_per_row == geom.bytes_per_row);
    assert(wire.size == plane0.size);
    assert(wire.bytes_per_element == 4);
    assert(wire.element_width == 1);
    assert(wire.element_height == 1);
}

static void test_synthesized_yuv_formats(void)
{
    static const uint32_t yuv_formats[2] = {0x34323076u, 0x34323066u}; /* 420v, 420f */
    for (size_t i = 0; i < 2; ++i) {
        struct xsim_surface_request req = {0};
        req.width = 192;
        req.height = 108;
        req.pixel_format = yuv_formats[i];

        struct xsim_surface_geometry geom;
        assert(xsim_surface_compute(&req, &geom) == 0);
        assert(geom.layout.plane_count == 2);
        assert(xsim_layout_valid(&geom.layout, req.width, req.height, geom.bytes_per_row,
                                 geom.allocation_bytes));

        struct xsim_surface_plane y_plane = {0}, uv_plane = {0};
        assert(xsim_layout_plane(&geom.layout, req.width, req.height, geom.bytes_per_row,
                                 geom.allocation_bytes, 0, &y_plane) == 0);
        assert(xsim_layout_plane(&geom.layout, req.width, req.height, geom.bytes_per_row,
                                 geom.allocation_bytes, 1, &uv_plane) == 0);
        assert(xsim_layout_plane(&geom.layout, req.width, req.height, geom.bytes_per_row,
                                 geom.allocation_bytes, 2, &uv_plane) == -1);
        assert(y_plane.width == 192 && y_plane.height == 108 && y_plane.bytes_per_element == 1);
        assert(uv_plane.width == 96 && uv_plane.height == 54 && uv_plane.bytes_per_element == 2);
        assert(uv_plane.offset >= y_plane.size);

        struct xsim_plane_state wire;
        /* The client adds the offset to the start of the mapping, where the header page is. */
        xsim_plane_state_fill(&wire, &uv_plane, 4096);
        assert(wire.width == 96 && wire.height == 54);
        assert(wire.offset == 4096 + uv_plane.offset);
        assert(wire.bytes_per_row == uv_plane.bytes_per_row);
        assert(wire.bytes_per_element == 2);
    }
}

static void test_explicit_planar_info(void)
{
    struct xsim_surface_request req = {0};
    req.width = 128;
    req.height = 64;
    req.pixel_format = 0x34323076u;
    req.has_plane_info = 1;
    req.plane_count = 2;
    req.planes[0].width = 128;
    req.planes[0].height = 64;
    req.planes[0].bytes_per_element = 1;
    req.planes[1].width = 64;
    req.planes[1].height = 32;
    req.planes[1].bytes_per_element = 2;

    struct xsim_surface_geometry geom;
    assert(xsim_surface_compute(&req, &geom) == 0);
    assert(geom.layout.plane_count == 2);
    assert(geom.allocation_bytes >= (uint64_t)geom.layout.planes[1].offset + geom.layout.planes[1].size);
}

static void test_cross_process_rwlock(void)
{
    uint32_t word = 0;
    uint32_t p1_reads = 0, p1_writes = 0;
    uint32_t p2_reads = 0, p2_writes = 0;

    /* Concurrent shared read locks across peers and recursive read lock on p1. */
    assert(xsim_rw_try_lock(&word, &p1_reads, &p1_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(xsim_rw_try_lock(&word, &p2_reads, &p2_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(xsim_rw_try_lock(&word, &p1_reads, &p1_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(p1_reads == 2 && p2_reads == 1);

    /* Writer must fail while p2 still holds a read lock. */
    assert(xsim_rw_try_lock(&word, &p1_reads, &p1_writes, 0) == 1);
    assert(xsim_rw_unlock(&word, &p2_reads, &p2_writes, XSIM_LOCK_READ_ONLY) == 0);

    /* p1 holds sole read lock; write acquisition upgrades cleanly and recurses. */
    assert(xsim_rw_try_lock(&word, &p1_reads, &p1_writes, 0) == 0);
    assert(xsim_rw_try_lock(&word, &p1_reads, &p1_writes, 0) == 0);
    assert(xsim_rw_try_lock(&word, &p1_reads, &p1_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(p1_writes == 2 && p1_reads == 3);

    /* Peer 2 cannot take read or write lock while p1 holds write lock. */
    assert(xsim_rw_try_lock(&word, &p2_reads, &p2_writes, XSIM_LOCK_READ_ONLY) == 1);
    assert(xsim_rw_try_lock(&word, &p2_reads, &p2_writes, 0) == 1);

    /* Release p1 write locks and read locks back to zero. */
    assert(xsim_rw_unlock(&word, &p1_reads, &p1_writes, 0) == 0);
    assert(xsim_rw_unlock(&word, &p1_reads, &p1_writes, 0) == 0);
    assert(xsim_rw_unlock(&word, &p1_reads, &p1_writes, 0) == -1);
    assert(xsim_rw_unlock(&word, &p1_reads, &p1_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(xsim_rw_unlock(&word, &p1_reads, &p1_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(xsim_rw_unlock(&word, &p1_reads, &p1_writes, XSIM_LOCK_READ_ONLY) == 0);
    assert(word == 0);

    /* After p1 releases everything, p2 can take a write lock. */
    assert(xsim_rw_try_lock(&word, &p2_reads, &p2_writes, 0) == 0);
    assert(xsim_rw_unlock(&word, &p2_reads, &p2_writes, 0) == 0);
    assert(word == 0);
}

static void test_remote_lock_ledger_and_unwind(void)
{
    int peer_a = 1, peer_b = 2;
    struct xsim_alloc_locks alloc = {0};
    struct xsim_peer_locks ref_a = {0}, ref_b = {0};

    assert(xsim_ledger_idle(&alloc));

    /* Peer A & Peer B share read access concurrently. */
    assert(xsim_ledger_check_lock(&alloc, &ref_a, &peer_a, XSIM_LOCK_READ_ONLY) == XSIM_LEDGER_OK);
    xsim_ledger_commit_lock(&alloc, &ref_a, &peer_a, XSIM_LOCK_READ_ONLY);
    assert(xsim_ledger_check_lock(&alloc, &ref_b, &peer_b, XSIM_LOCK_READ_ONLY) == XSIM_LEDGER_OK);
    xsim_ledger_commit_lock(&alloc, &ref_b, &peer_b, XSIM_LOCK_READ_ONLY);
    assert(xsim_ledger_check_lock(&alloc, &ref_a, &peer_a, 0) == XSIM_LEDGER_BUSY);

    /* Unlock B; A upgrades its read lock to recursive write locks. */
    assert(xsim_ledger_check_unlock(&ref_b, 0) == XSIM_LEDGER_INVALID);
    assert(xsim_ledger_check_unlock(&ref_b, XSIM_LOCK_READ_ONLY) == XSIM_LEDGER_OK);
    xsim_ledger_commit_unlock(&alloc, &ref_b, XSIM_LOCK_READ_ONLY);
    assert(xsim_ledger_check_lock(&alloc, &ref_a, &peer_a, 2u) == XSIM_LEDGER_OK);
    xsim_ledger_commit_lock(&alloc, &ref_a, &peer_a, 2u);
    assert(xsim_ledger_check_lock(&alloc, &ref_a, &peer_a, 0u) == XSIM_LEDGER_OK);
    xsim_ledger_commit_lock(&alloc, &ref_a, &peer_a, 0u);
    assert(xsim_ledger_check_lock(&alloc, &ref_b, &peer_b, XSIM_LOCK_READ_ONLY) == XSIM_LEDGER_BUSY);
    assert(alloc.write_options == 2u);

    /* Simulate disconnect unwind for Peer A. */
    while (ref_a.read_count > 0) {
        xsim_ledger_commit_unlock(&alloc, &ref_a, XSIM_LOCK_READ_ONLY);
    }
    while (ref_a.write_count > 0) {
        xsim_ledger_commit_unlock(&alloc, &ref_a, alloc.write_options & 2u);
    }
    assert(xsim_ledger_idle(&alloc));
    assert(alloc.write_owner == 0 && alloc.write_options == 0);
}

static void test_compressed_aux_header_planar_surfaces(void)
{
    /* Live iOS 26.5 'xf20' 88x88 aux-header planar surface. */
    struct xsim_surface_request xf20 = {0};
    xf20.width = 88;
    xf20.height = 88;
    xf20.bytes_per_row = 2028;
    xf20.pixel_format = 0x78663230u; /* xf20 */
    xf20.bytes_per_element = 1;
    xf20.has_bytes_per_element = 1;
    xf20.element_width = 1;
    xf20.element_height = 1;
    xf20.alloc_size = 178528;
    xf20.has_plane_info = 1;
    xf20.plane_count = 2;
    xf20.plane_offset_mask = 0x3u;
    xf20.planes[0] = (struct xsim_surface_plane){
        .width = 88, .height = 88, .offset = 36608, .bytes_per_row = 512, .size = 118848, .bytes_per_element = 2
    };
    xf20.plane_element_width[0] = 1;
    xf20.plane_element_height[0] = 1;
    xf20.planes[1] = (struct xsim_surface_plane){
        .width = 44, .height = 44, .offset = 137024, .bytes_per_row = 512, .size = 59456, .bytes_per_element = 4
    };
    xf20.plane_element_width[1] = 1;
    xf20.plane_element_height[1] = 1;

    struct xsim_surface_geometry geom;
    assert(xsim_surface_compute(&xf20, &geom) == 0);
    assert(geom.allocation_bytes == 178528u);
    assert(geom.layout.plane_count == 2u);
    assert(xsim_layout_valid(&geom.layout, xf20.width, xf20.height, geom.bytes_per_row,
                             geom.allocation_bytes) == 1);

    struct xsim_surface_plane p0 = {0}, p1 = {0};
    assert(xsim_layout_plane(&geom.layout, xf20.width, xf20.height, geom.bytes_per_row,
                             geom.allocation_bytes, 0, &p0) == 0);
    assert(xsim_layout_plane(&geom.layout, xf20.width, xf20.height, geom.bytes_per_row,
                             geom.allocation_bytes, 1, &p1) == 0);
    assert(p0.offset == 36608u && p0.size == 118848u);
    assert(p1.offset == 137024u && p1.size == 59456u);

    /* Live iOS 26.5 '420f' 88x88 aux-header planar surface. */
    struct xsim_surface_request f420 = {0};
    f420.width = 88;
    f420.height = 88;
    f420.bytes_per_row = 1016;
    f420.pixel_format = 0x34323066u; /* 420f */
    f420.bytes_per_element = 1;
    f420.has_bytes_per_element = 1;
    f420.element_width = 1;
    f420.element_height = 1;
    f420.alloc_size = 89472;
    f420.has_plane_info = 1;
    f420.plane_count = 2;
    f420.plane_offset_mask = 0x3u;
    f420.planes[0] = (struct xsim_surface_plane){
        .width = 88, .height = 88, .offset = 18368, .bytes_per_row = 256, .size = 59456, .bytes_per_element = 1
    };
    f420.plane_element_width[0] = 1;
    f420.plane_element_height[0] = 1;
    f420.planes[1] = (struct xsim_surface_plane){
        .width = 44, .height = 44, .offset = 68608, .bytes_per_row = 256, .size = 29760, .bytes_per_element = 2
    };
    f420.plane_element_width[1] = 1;
    f420.plane_element_height[1] = 1;

    struct xsim_surface_geometry geom420;
    assert(xsim_surface_compute(&f420, &geom420) == 0);
    assert(geom420.allocation_bytes == 89472u);
    assert(xsim_layout_valid(&geom420.layout, f420.width, f420.height, geom420.bytes_per_row,
                             geom420.allocation_bytes) == 1);

    /* Negative: alloc_size < sum(plane sizes) (118848 + 59456 = 178304). */
    struct xsim_surface_request small_alloc = xf20;
    small_alloc.alloc_size = 178303u;
    assert(xsim_surface_compute(&small_alloc, &geom) != 0);
    struct xsim_surface_layout bad_sum_layout = {
        .magic = XSIM_SURFACE_LAYOUT_MAGIC,
        .plane_count = 2,
        .bytes_per_element = 1,
        .element_width = 1,
        .element_height = 1,
        .planes = {xf20.planes[0], xf20.planes[1]},
    };
    bad_sum_layout.planes[0].element_width = 1;
    bad_sum_layout.planes[0].element_height = 1;
    bad_sum_layout.planes[1].element_width = 1;
    bad_sum_layout.planes[1].element_height = 1;
    assert(xsim_layout_valid(&bad_sum_layout, 88, 88, 2028, 178303u) == 0);

    /* Negative: plane pixel span overflows alloc_size (170000 + 512*44 = 192528 > 178528). */
    struct xsim_surface_request oob_offset = xf20;
    oob_offset.planes[1].offset = 170000u;
    assert(xsim_surface_compute(&oob_offset, &geom) != 0);
    struct xsim_surface_layout bad_off_layout = bad_sum_layout;
    bad_off_layout.planes[1].offset = 170000u;
    assert(xsim_layout_valid(&bad_off_layout, 88, 88, 2028, 178528u) == 0);

    /* Negative: single explicit plane with size > alloc_size must fail both. */
    struct xsim_surface_request oversize_plane = {0};
    oversize_plane.width = 64;
    oversize_plane.height = 64;
    oversize_plane.bytes_per_row = 256;
    oversize_plane.pixel_format = 0x42475241u;
    oversize_plane.alloc_size = 16384u;
    oversize_plane.has_plane_info = 1;
    oversize_plane.plane_count = 1;
    oversize_plane.plane_offset_mask = 1u;
    oversize_plane.planes[0] = (struct xsim_surface_plane){
        .width = 64, .height = 64, .offset = 0, .bytes_per_row = 256, .size = 20000u, .bytes_per_element = 4
    };
    oversize_plane.plane_element_width[0] = 1;
    oversize_plane.plane_element_height[0] = 1;
    assert(xsim_surface_compute(&oversize_plane, &geom) != 0);
    struct xsim_surface_layout bad_single = {
        .magic = XSIM_SURFACE_LAYOUT_MAGIC,
        .plane_count = 1,
        .bytes_per_element = 4,
        .element_width = 1,
        .element_height = 1,
        .planes = {oversize_plane.planes[0]},
    };
    bad_single.planes[0].element_width = 1;
    bad_single.planes[0].element_height = 1;
    assert(xsim_layout_valid(&bad_single, 64, 64, 256, 16384u) == 0);
}

static void test_unlock_resolution_and_osserialize(void)
{
    uint32_t eff = 99u;
    struct xsim_peer_locks empty = {0, 0};
    assert(xsim_ledger_resolve_unlock(&empty, 0u, &eff) == XSIM_LEDGER_INVALID);
    assert(xsim_ledger_resolve_unlock(&empty, XSIM_LOCK_READ_ONLY, &eff) == XSIM_LEDGER_INVALID);

    struct xsim_peer_locks ro = {1u, 0u};
    assert(xsim_ledger_resolve_unlock(&ro, XSIM_LOCK_READ_ONLY, &eff) == XSIM_LEDGER_OK && eff == 1u);
    assert(xsim_ledger_resolve_unlock(&ro, 0u, &eff) == XSIM_LEDGER_OK && eff == XSIM_LOCK_READ_ONLY);
    assert(xsim_ledger_resolve_unlock(&ro, 2u | 8u, &eff) == XSIM_LEDGER_OK && eff == (2u | XSIM_LOCK_READ_ONLY));

    struct xsim_peer_locks wr = {0u, 1u};
    assert(xsim_ledger_resolve_unlock(&wr, 0u, &eff) == XSIM_LEDGER_OK && eff == 0u);
    assert(xsim_ledger_resolve_unlock(&wr, XSIM_LOCK_READ_ONLY, &eff) == XSIM_LEDGER_OK && eff == 0u);
    assert(xsim_ledger_resolve_unlock(&wr, 3u | 16u, &eff) == XSIM_LEDGER_OK && eff == 2u);

    /* Apple IOKit OSSerializeBinary float tokens (len 63 -> Float64, len 31 -> Float32). */
    assert(xsim_osser_number_kind(63u) == XSIM_OSSER_NUM_FLOAT64);
    assert(xsim_osser_number_kind(31u) == XSIM_OSSER_NUM_FLOAT32);
    assert(xsim_osser_number_kind(32u) == XSIM_OSSER_NUM_SINT32);
    assert(xsim_osser_number_kind(64u) == XSIM_OSSER_NUM_SINT64);

    assert(xsim_osser_encode_number_word(XSIM_OSSER_NUM_FLOAT64, 0u) == 0x0400003fu);
    assert(xsim_osser_encode_number_word(XSIM_OSSER_NUM_FLOAT32, 0u) == 0x0400001fu);
    assert(xsim_osser_encode_number_word(XSIM_OSSER_NUM_SINT32, 32u) == 0x04000020u);
    assert(xsim_osser_encode_number_word(XSIM_OSSER_NUM_SINT64, 64u) == 0x04000040u);

    struct xsim_osser_buf b = {0, 0, 0, 0};
    xsim_osser_buf_word(&b, XSIM_OSSER_SIG, malloc, realloc);
    xsim_osser_buf_word(&b, xsim_osser_encode_number_word(XSIM_OSSER_NUM_FLOAT64, 0u) | XSIM_OSSER_END_COLLECTION,
                        malloc, realloc);
    xsim_osser_buf_f64(&b, 3.0, malloc, realloc);
    xsim_osser_buf_word(&b, xsim_osser_encode_number_word(XSIM_OSSER_NUM_FLOAT32, 0u), malloc, realloc);
    xsim_osser_buf_f64(&b, (double)1.5f, malloc, realloc);
    xsim_osser_buf_word(&b, XSIM_OSSER_STRING | 3u, malloc, realloc);
    xsim_osser_buf_bytes_padded(&b, "abc", 3u, malloc, realloc);
    assert(!b.err && b.len == 36u);
    assert(xsim_osser_has_binary_sig(b.data, b.len) == 1);
    assert(xsim_osser_read_u32(b.data + 4) == 0x8400003fu);
    assert(xsim_osser_read_f64(b.data + 8) == 3.0);
    assert(xsim_osser_read_u32(b.data + 16) == 0x0400001fu);
    assert((float)xsim_osser_read_f64(b.data + 20) == 1.5f);
    assert(b.data[28 + 4] == 'a' && b.data[28 + 5] == 'b' && b.data[28 + 6] == 'c' && b.data[28 + 7] == 0);
    free(b.data);
}

int main(void)
{
    test_plane_state_fill_and_packed();
    test_synthesized_yuv_formats();
    test_explicit_planar_info();
    test_cross_process_rwlock();
    test_remote_lock_ledger_and_unwind();
    test_compressed_aux_header_planar_surfaces();
    test_unlock_resolution_and_osserialize();
    puts("iosurface_model_test: OK");
    return 0;
}
