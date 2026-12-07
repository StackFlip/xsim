/* Published Skywalk user ABI subset. Attribute objects have real owned
 * storage. This backend has no Nexus/channel transport, so opening or using a
 * channel reports unsupported; it never supplies a fake ring or descriptor.
 */
#include <stddef.h>
#include <stdint.h>
extern void *malloc(size_t);
extern void free(void *);
extern int *__error(void);
extern void abort(void) __attribute__((noreturn));
extern void _simple_dprintf(int, const char *, ...);

struct channel_attr { uint64_t values[33]; };
typedef struct channel_attr *channel_attr_t;

channel_attr_t os_channel_attr_create(void)
{
    channel_attr_t attribute = malloc(sizeof(*attribute));
    if (attribute) for (unsigned int index = 0; index < 33; index++) attribute->values[index] = 0;
    return attribute;
}

void os_channel_attr_destroy(channel_attr_t attribute) { free(attribute); }

int os_channel_attr_get(channel_attr_t attribute, int type, uint64_t *value)
{
    if (!attribute || !value || type < 0 || type > 32 || type == 8 || type == 16 ||
        type == 17 || type == 27) return 22;
    *value = type == 7 ? 1 : attribute->values[type];
    return 0;
}

int os_channel_attr_set(channel_attr_t attribute, int type, uint64_t value)
{
    if (!attribute) return 22;
    switch (type) {
    case 6: case 10: case 12: case 27: attribute->values[type] = (uint32_t)value; return 0;
    case 7: return value ? 0 : 45;
    case 9: case 11:
        if (value > 1) return 22;
        attribute->values[type] = value; return 0;
    case 24: case 26: case 28: case 31: attribute->values[type] = value != 0; return 0;
    case 0: case 1: case 2: case 3: case 4: case 5: case 14: case 15: case 18:
    case 19: case 20: case 21: case 22: case 23: case 25: case 29: case 30: case 32:
        return 45;
    default: return 22;
    }
}

static int unavailable(void) { *__error() = 45; return -1; }

void *os_channel_create_extended(const uint8_t *uuid, uint32_t port, int direction,
                                 uint32_t ring, channel_attr_t attributes)
{
    (void)uuid; (void)port; (void)direction; (void)ring; (void)attributes;
    unavailable();
    return NULL;
}
void *os_channel_create(const uint8_t *uuid, uint32_t port)
{
    return os_channel_create_extended(uuid, port, 0, UINT32_MAX, NULL);
}
int os_channel_get_fd(const void *channel) { (void)channel; return unavailable(); }
int os_channel_read_attr(const void *channel, channel_attr_t attributes)
{
    (void)channel; (void)attributes;
    return unavailable();
}
int os_channel_sync(const void *channel, int mode)
{
    (void)channel;
    return mode < 0 || mode > 1 ? 22 : unavailable();
}
uint32_t os_channel_ring_id(const void *channel, int type)
{
    (void)channel; (void)type;
    unavailable();
    return UINT32_MAX;
}
void *os_channel_tx_ring(const void *channel, uint32_t id)
{
    (void)channel; (void)id;
    unavailable();
    return NULL;
}
void *os_channel_rx_ring(const void *channel, uint32_t id) { return os_channel_tx_ring(channel, id); }
void *os_channel_get_next_slot(const void *ring, const void *slot, void *properties)
{
    (void)ring; (void)slot; (void)properties;
    unavailable();
    return NULL;
}
int os_channel_advance_slot(void *ring, const void *slot) { (void)ring; (void)slot; return 45; }
void os_channel_set_slot_properties(const void *ring, const void *slot, const void *properties)
{
    (void)ring; (void)slot; (void)properties;
    _simple_dprintf(2, "xsim: Skywalk slot mutation requires an unavailable channel backend\n");
    abort();
}
void os_channel_destroy(void *channel)
{
    if (channel) {
        _simple_dprintf(2, "xsim: cannot destroy a foreign Skywalk channel\n");
        abort();
    }
}
