#ifndef XSIM_SPAWNATTR_H
#define XSIM_SPAWNATTR_H

#include <stddef.h>
#include <stdint.h>

/* Owned extension of Darling's pinned x86_64 opaque object. The new integer
 * occupies its four implicit alignment bytes. Every old field and the total
 * allocation size retain their original layout. This is NOT Apple's modern
 * _posix_spawnattr layout. The build must verify the exact legacy provider. */
struct xsim_spawnattr_legacy {
    int16_t flags, flags_padding;
    uint32_t sigdefault, sigmask;
    int32_t pgroup, binprefs[4], pcontrol, apptype;
    uint64_t cpumonitor_percent, cpumonitor_interval, reserved;
    int16_t jetsam_flags, short_padding;
    int32_t priority, memlimit_active, memlimit_inactive;
    uint64_t qos_clamp;
    int32_t darwin_role, thread_limit;
    uint64_t max_addr;
    uint8_t no_smt, tecs;
    int32_t platform, subcpuprefs[4];
    uint32_t options;
    int32_t dataless_iopolicy;
    void *ports, *mac_extensions, *coalition_info, *persona_info;
    void *posix_cred_info, *subsystem_root_path;
};

_Static_assert(sizeof(void *) == 8, "spawn attributes require x86_64");
_Static_assert(sizeof(struct xsim_spawnattr_legacy) == 0xb8, "legacy allocation size");
_Static_assert(offsetof(struct xsim_spawnattr_legacy, options) == 0x80, "legacy options");
_Static_assert(offsetof(struct xsim_spawnattr_legacy, dataless_iopolicy) == 0x84, "legacy padding");
_Static_assert(offsetof(struct xsim_spawnattr_legacy, ports) == 0x88, "legacy port actions");
_Static_assert(offsetof(struct xsim_spawnattr_legacy, subsystem_root_path) == 0xb0, "legacy final pointer");

enum { XSIM_SPAWN_OPTION_DATALESS_IOPOLICY = 0x4 };

int posix_spawnattr_setdataless_iopolicy_np(void **restrict, int);
/* Returns a positive Darwin errno, to be negated at the syscall boundary.
 * The public original posix_spawn wrapper preserves errno and returns that
 * positive error to its caller. No child or SETEXEC side effect occurs here. */
int xsim_spawnattr_check_description(const void *);

long xsim_sys_iopolicysys(int, void *);

/* Metadata bit 0 is nano; bit 1 selects dataless, bits 2..3 hold policy. */
static inline uint64_t xsim_spawnattr_metadata_flags(const struct xsim_spawnattr_legacy *a)
{
    return ((a->flags & 0x200) ? 1u : 0u) |
        ((a->options & XSIM_SPAWN_OPTION_DATALESS_IOPOLICY) ?
         (2u | ((uint64_t)(uint32_t)a->dataless_iopolicy << 2)) : 0u);
}
#endif
