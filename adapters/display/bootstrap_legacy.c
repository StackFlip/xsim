/* Compatibility with the actual Darling launchd job.defs look_up2 routine.
 * Wire sizes/dispositions are checked against generated MIG output. */
#include "bootstrap_legacy.h"
#include <stddef.h>

struct Header { uint32_t bits, size, remote, local, voucher; int32_t id; };
struct Port { uint32_t name, pad; uint16_t pad2; uint8_t disposition, type; };
#pragma pack(push, 4)
struct Lookup {
    struct Header header;
    unsigned char ndr[8];
    char name[128];
    int32_t target;
    unsigned char instance[16];
    uint64_t flags;
};
struct Reply { struct Header header; uint32_t count; struct Port port; };
struct UserContext { struct Header header; unsigned char ndr[8]; uint32_t uid; };
#pragma pack(pop)
_Static_assert(sizeof(struct Lookup) == 188, "MIG404 request ABI");
_Static_assert(sizeof(struct Reply) == 40, "MIG404 success reply ABI");
_Static_assert(sizeof(struct UserContext) == 36, "MIG418 request ABI");
extern const unsigned char NDR_record[8];
extern uint32_t mach_reply_port(void), mach_task_self_;
extern int mach_port_destroy(uint32_t, uint32_t);
extern int mach_port_deallocate(uint32_t, uint32_t);
extern int mach_msg(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t);
extern void mach_msg_destroy(void *);

union Message { struct Lookup lookup; struct UserContext context; struct Reply reply; unsigned char bytes[512]; };

static int request(union Message *message, uint32_t bootstrap, uint32_t size, int32_t id, uint32_t *port)
{
    uint32_t reply_port = mach_reply_port();
    if (!reply_port || reply_port == UINT32_MAX) return 3;
    message->lookup.header = (struct Header){19u | (21u << 8), size, bootstrap, reply_port, 0, id};
    for (size_t i = 0; i < 8; ++i) message->lookup.ndr[i] = NDR_record[i];
    /* Real timeouts bound absent/dead host services. Unknown replies fail. */
    int result = mach_msg(message, 1u | 2u | 0x10u | 0x100u,
                          size, sizeof(*message), reply_port, 5000, 0);
    mach_port_destroy(mach_task_self_, reply_port);
    if (result) return result;
    struct Header *header = &message->reply.header;
    if (header->id == id + 100 && !header->remote && !(header->bits & 0x80000000u) && header->size == 36) {
        int error = *(const int32_t *)(message->bytes + 32);
        return error ? error : -300;
    }
    if (header->id != id + 100 || header->remote || !(header->bits & 0x80000000u) || header->size != 40 ||
        message->reply.count != 1 || message->reply.port.type != 0 ||
        message->reply.port.disposition != 17 || !message->reply.port.name ||
        message->reply.port.name == UINT32_MAX) {
        mach_msg_destroy(message);
        return -300; /* MIG_TYPE_ERROR */
    }
    *port = message->reply.port.name;
    return 0;
}

static int lookup(uint32_t bootstrap, const char *name, size_t length, uint32_t *port)
{
    union Message message = {0};
    for (size_t i = 0; i < length; ++i) message.lookup.name[i] = name[i];
    return request(&message, bootstrap, sizeof(struct Lookup), 404, port);
}

int xsim_bootstrap_legacy_user_context(uint32_t bootstrap, uint32_t *port)
{
    if (port) *port = 0;
    if (!bootstrap || bootstrap == UINT32_MAX || !port) return 4;
    union Message message = {0};
    return request(&message, bootstrap, sizeof(struct UserContext), 418, port);
}

int xsim_bootstrap_legacy_lookup(uint32_t bootstrap, const char *name, uint32_t *port)
{
    if (port) *port = 0;
    if (!bootstrap || bootstrap == UINT32_MAX || !name || !port) return 4;
    size_t length = 0;
    while (length < 128 && name[length]) ++length;
    if (!length || length == 128) return 4;
    int result = lookup(bootstrap, name, length, port);
    if (result != 1099) return result; /* VPROC_ERR_TRY_PER_USER */
    /* Mirror liblaunch's actual bootstrap_look_up3 fallback. uid=0 is the
     * original API argument; launchd chooses the context from the audit token.
     * This dedicated returned send right is ours; bootstrap remains borrowed. */
    uint32_t user_context = 0;
    result = xsim_bootstrap_legacy_user_context(bootstrap, &user_context);
    if (result) return result;
    result = lookup(user_context, name, length, port);
    mach_port_deallocate(mach_task_self_, user_context);
    return result;
}
