#ifndef XSIM_METAL_VULKAN_IPC_H
#define XSIM_METAL_VULKAN_IPC_H

#include <stdint.h>

#define XSIM_MVH_MAGIC 0x31564d58u /* "XMV1" little-endian */

enum {
    XSIM_MVH_OP_PING = 0u,
    XSIM_MVH_OP_NEW_PROCESS = 1u,
    XSIM_MVH_OP_RELEASE_PROCESS = 2u,
    XSIM_MVH_OP_NEW_BUFFER = 3u,
    XSIM_MVH_OP_NEW_COMMAND_QUEUE = 4u,
    XSIM_MVH_OP_DELETE_OBJECT = 5u,
    XSIM_MVH_OP_COMPUTE_INFO = 6u,
    XSIM_MVH_OP_NEW_TEXTURE = 7u,
    XSIM_MVH_OP_NEW_SAMPLER = 8u,
    XSIM_MVH_OP_NEW_DEPTH_STENCIL = 9u,
    XSIM_MVH_OP_NEW_FUNCTION = 10u,
    XSIM_MVH_OP_REPLACE_REGION = 11u,
    XSIM_MVH_OP_GET_BYTES = 12u,
    XSIM_MVH_OP_NEW_RENDER_PIPELINE = 13u,
    XSIM_MVH_OP_NEW_TEXTURE_VIEW = 14u,
    XSIM_MVH_OP_SYNC_BUFFER = 15u,
    XSIM_MVH_OP_SUBMIT_COMMAND_BUFFER = 16u,
    XSIM_MVH_OP_TEXTURE_ALIGNMENT = 17u,
    XSIM_MVH_OP_NEW_COMPUTE_PIPELINE = 18u,
    XSIM_MVH_OP_NEW_TEXTURE_VIEW_EX = 19u,
    XSIM_MVH_OP_NEW_FENCE = 20u,
    XSIM_MVH_OP_PRESENT_IOSURFACE = 21u,
    XSIM_MVH_OP_GET_PRESENTED_DMABUF = 22u,
    XSIM_MVH_OP_READBACK_IOSURFACE = 23u,
    XSIM_MVH_OP_SYNC_BUFFERS_BATCH = 24u,
    XSIM_MVH_OP_RELEASE_IOSURFACE = 28u,
    XSIM_MVH_OP_NEW_EVENT = 29u,
    XSIM_MVH_OP_SET_EVENT_VALUE = 30u,
    XSIM_MVH_OP_NOTIFY_EVENT = 31u,
    XSIM_MVH_OP_LISTEN_EVENTS = 32u,
    XSIM_MVH_OP_HEAP_SIZE_AND_ALIGN = 33u,
    XSIM_MVH_OP_NEW_HEAP = 34u,
    XSIM_MVH_OP_HEAP_USAGE = 35u,
    XSIM_MVH_OP_NEW_IN_HEAP = 36u,
    XSIM_MVH_OP_MAKE_ALIASABLE = 37u,
    XSIM_MVH_OP_NEW_ARGUMENT_LAYOUT = 38u,
    XSIM_MVH_OP_NEW_ARGUMENT_ENCODER = 39u,
    XSIM_MVH_OP_SET_ARGUMENTS = 40u,
    XSIM_MVH_OP_CONSTANT_DATA_OFFSET = 41u,
    XSIM_MVH_OP_GPU_ADDRESS = 42u,
    XSIM_MVH_OP_GPU_RESOURCE_ID = 43u,
    XSIM_MVH_OP_EVENT_VALUE = 44u,
    XSIM_MVH_OP_NEW_EVENT_HANDLE = 45u,
    XSIM_MVH_OP_NEW_EVENT_WITH_HANDLE = 46u,
    XSIM_MVH_OP_DELETE_EVENT_HANDLE = 47u
};

#define XSIM_MVH_WRITTEN_LAZY_GPU_BIT 0x80000000u
#define XSIM_MVH_WRITTEN_SHMEM_BUF_BIT 0x40000000u
#define XSIM_MVH_WRITTEN_HOST_IMPORTED_BIT 0x20000000u

#define XSIM_MVH_FLAG_HAS_SHMEM_FD 1u
#define XSIM_MVH_FLAG_INLINE_BYTES 2u
#define XSIM_MVH_FLAG_HAS_DMABUF_FD 4u
#define XSIM_MVH_FLAG_ASYNC_SHMEM_WRITEBACK 8u
#define XSIM_MVH_FLAG_SYNC_TO_SHMEM 16u

#define XSIM_MVH_MAX_INLINE_BYTES (64u * 1024u * 1024u)
#define XSIM_MVH_MAX_RESP_PAYLOAD XSIM_MVH_MAX_INLINE_BYTES

struct XsimMvhReq {
    uint32_t magic;
    uint32_t op;
    uint64_t process_ref;
    uint64_t arg0;
    uint64_t arg1;
    uint64_t arg2;
    uint32_t flags;
    uint32_t payload_len;
};

struct XsimMvhResp {
    uint32_t magic;
    uint32_t status;      /* 0 = ok, non-zero = error (optional UTF-8 message in payload) */
    uint64_t value0;      /* process_ref / buffer_ref / queue_ref */
    uint64_t value1;      /* registry_id / secondary info */
    uint32_t flags;
    uint32_t payload_len; /* error string or binary reply (e.g. 32B computeInfo) */
};

typedef struct xsim_mvh_texture_view_ex_req {
    uint32_t base_ref;
    uint32_t pixel_format;
    uint32_t texture_type;
    uint32_t reserved;
    uint32_t level_start;
    uint32_t level_len;
    uint32_t slice_start;
    uint32_t slice_len;
} xsim_mvh_texture_view_ex_req_t;

typedef char xsim_mvh_req_size_check[sizeof(struct XsimMvhReq) == 48 ? 1 : -1];
typedef char xsim_mvh_resp_size_check[sizeof(struct XsimMvhResp) == 32 ? 1 : -1];
typedef char xsim_mvh_texture_view_ex_req_size_check[sizeof(xsim_mvh_texture_view_ex_req_t) == 32 ? 1 : -1];

#endif
