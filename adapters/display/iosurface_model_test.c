#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "iosurface_model.h"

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
    xsim_plane_state_fill(&wire, &plane0);
    assert(wire.unloaded_sentinel == 0);
    assert(wire.width == 64);
    assert(wire.height == 32);
    assert(wire.offset == 0);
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
        xsim_plane_state_fill(&wire, &uv_plane);
        assert(wire.width == 96 && wire.height == 54);
        assert(wire.offset == uv_plane.offset);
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

int main(void)
{
    test_plane_state_fill_and_packed();
    test_synthesized_yuv_formats();
    test_explicit_planar_info();
    test_cross_process_rwlock();
    test_remote_lock_ledger_and_unwind();
    puts("iosurface_model_test: OK");
    return 0;
}
