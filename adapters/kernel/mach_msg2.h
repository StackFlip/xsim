#ifndef XSIM_MACH_MSG2_H
#define XSIM_MACH_MSG2_H

#include <stdint.h>

struct xsim_mach_header {
    uint32_t bits, size, remote, local, voucher;
    int32_t id;
};

struct xsim_mach_vector {
    uint64_t data, receive_address;
    uint32_t send_size, receive_size;
};

int mach_msg2_internal(void *data, uint64_t options, uint64_t bits_and_send_size,
                       uint64_t remote_and_local, uint64_t voucher_and_id,
                       uint64_t descriptors_and_receive_port,
                       uint64_t receive_size_and_priority, uint64_t timeout);

#endif
