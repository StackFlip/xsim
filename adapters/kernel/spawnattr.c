#include "spawnattr.h"

enum { DARWIN_EFAULT = 14, DARWIN_EINVAL = 22, DARWIN_ENOTSUP = 45 };

/* Use byte access to an existing opaque allocation. Its effective C type
 * belongs to the unchanged host library, not our layout declaration. */
int posix_spawnattr_setdataless_iopolicy_np(void **restrict attr, int policy)
{
    if (!attr || !*attr) return DARWIN_EINVAL;
    unsigned char *object = *attr;
    uint32_t options;
    int32_t stored_policy = policy;
    __builtin_memcpy(&options, object + offsetof(struct xsim_spawnattr_legacy, options), sizeof(options));
    __builtin_memcpy(object + offsetof(struct xsim_spawnattr_legacy, dataless_iopolicy), &stored_policy, sizeof(stored_policy));
    options |= XSIM_SPAWN_OPTION_DATALESS_IOPOLICY;
    __builtin_memcpy(object + offsetof(struct xsim_spawnattr_legacy, options), &options, sizeof(options));
    /* Apple's public setter stores every integer. Validation belongs to
     * spawn, not attribute construction. No process policy is applied here. */
    return 0;
}

int xsim_spawnattr_check_description(const void *description)
{
    if (!description) return 0;
    struct descriptor_prefix { size_t size; const unsigned char *object; } prefix;
    __builtin_memcpy(&prefix, description, sizeof(prefix));
    if (!prefix.size) return prefix.object ? DARWIN_EINVAL : 0;
    if (!prefix.object) return DARWIN_EFAULT;
    /* Reject unrecognized allocation layouts before reading an attribute.
     * The unchanged public host wrapper describes precisely 0xb8 bytes. */
    if (prefix.size != sizeof(struct xsim_spawnattr_legacy)) {
        return DARWIN_ENOTSUP;
    }
    uint16_t flags;
    int32_t role, apptype;
    __builtin_memcpy(&flags, prefix.object + offsetof(struct xsim_spawnattr_legacy, flags), sizeof(flags));
    __builtin_memcpy(&role, prefix.object + offsetof(struct xsim_spawnattr_legacy, darwin_role), sizeof(role));
    __builtin_memcpy(&apptype, prefix.object + offsetof(struct xsim_spawnattr_legacy, apptype), sizeof(apptype));
    /* The stored Darwin roles 1..4 have exact category/role answers.
     * Current scheduler-policy queries remain explicitly unsupported.
     * Scheduling stays at the accepted uniform model (promotion: none). */
    if (apptype && apptype != 0x100 && apptype != 0x200 && apptype != 0x400 && apptype != 0x300 && apptype != 0x600) return DARWIN_ENOTSUP;
    if (role < 0 || role > 4) return DARWIN_ENOTSUP;
    uint64_t qos_clamp;
    __builtin_memcpy(&qos_clamp, prefix.object + offsetof(struct xsim_spawnattr_legacy, qos_clamp), sizeof(qos_clamp));
    /* XNU kern_exec.c:2621-2641/task_policy.c:2175-2176: a clamp
     * needs a separate backend; reject before any port or file effect. */
    if (qos_clamp) return DARWIN_ENOTSUP;
    uint32_t options;
    __builtin_memcpy(&options, prefix.object + offsetof(struct xsim_spawnattr_legacy, options), sizeof(options));
    if (!(options & XSIM_SPAWN_OPTION_DATALESS_IOPOLICY)) {
        return 0;
    }
    int32_t policy;
    __builtin_memcpy(&policy, prefix.object + offsetof(struct xsim_spawnattr_legacy, dataless_iopolicy), sizeof(policy));
    if (policy < 0 || policy > 2) return DARWIN_EINVAL;
#ifdef XSIM_WATCHPORTS_ENABLED
    return 0;
#else
    /* A build without the server transport cannot apply this policy. */
    return DARWIN_ENOTSUP;
#endif
}

#ifdef XSIM_WATCHPORTS_ENABLED
#include "watchports.h"
extern long __linux_syscall(long,long,long,long,long,long,long);
static int policy_copy(void *local, void *remote, int write)
{
    struct {void *base; size_t size;} l={local,12}, r={remote,12};
    long pid=__linux_syscall(39,0,0,0,0,0,0);
    return __linux_syscall(write?311:310,pid,(long)&l,1,(long)&r,1,0)==12?0:14;
}
#endif
long xsim_sys_iopolicysys(int command, void *request)
{
    if (command != 1 && command != 2) return -DARWIN_EINVAL;
#ifdef XSIM_WATCHPORTS_ENABLED
    struct {int scope,type,policy;} param;
    if (policy_copy(&param,request,0)) return -DARWIN_EFAULT;
    if (param.type != 3) return -DARWIN_ENOTSUP;
    if (param.scope < 0 || param.scope > 1 ||
        (command == 2 && (param.policy < 0 || param.policy > 2))) return -DARWIN_EINVAL;
    uint64_t value=0;
    int error=xsim_watchports_rpc(command+10,0,0,param.scope,param.policy,&value);
    if (error) return error;
    if (command == 1) {
        param.policy=(int)value;
        if (policy_copy(&param,request,1)) return -DARWIN_EFAULT;
    }
    return 0;
#else
    (void)request;
    return -DARWIN_ENOTSUP;
#endif
}

extern int __iopolicysys(int, void *);
extern int *__error(void);

/* The pinned host GET wrapper overwrites errno with -1 after the standard
 * syscall stub has already converted a negative kernel error. Keep that
 * conversion intact; only a successful backend may supply a policy value. */
int xsim_getiopolicy_np(int type, int scope)
{
    struct { int scope, type, policy; } request = {scope, type, 0};
    int result = __iopolicysys(1, &request);
    if (result == -1) return -1;
    if (result != 0) { *__error() = result; return -1; }
    return request.policy;
}
