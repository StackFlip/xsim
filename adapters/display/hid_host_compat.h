#ifndef XSIM_DISPLAY_HID_HOST_COMPAT_H
#define XSIM_DISPLAY_HID_HOST_COMPAT_H
#include <stdint.h>
/* Configure before starting the original HID consumer. The caller supplies a
 * real parent-host bootstrap send right. The module retains a separate ref.
 * A child bootstrap port must never be substituted for the parent port. */
int xsim_hid_host_use_parent_port(uint32_t parent);
void xsim_hid_host_clear_parent_port(void);
#endif
