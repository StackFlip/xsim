#ifndef XSIM_CREDENTIALS_H
#define XSIM_CREDENTIALS_H
#include <stdint.h>
enum xsim_credential_operation {
    XSIM_GETUID,XSIM_GETEUID,XSIM_GETGID,XSIM_GETEGID,
    XSIM_SETUID,XSIM_SETEUID,XSIM_SETGID,XSIM_SETEGID,
    XSIM_SETREUID,XSIM_SETREGID
};
/* Calling-thread operations of the xsim_thread_credentials routine. */
enum xsim_thread_credential_operation {
    XSIM_GETTID=16,XSIM_SETTID,XSIM_GETGROUPS,XSIM_SETGROUPS,XSIM_INITGROUPS,
    XSIM_THREAD_CREATE_PREPARE,XSIM_THREAD_CREATE_ABORT,
    XSIM_FORK_PREPARE,XSIM_FORK_CLAIM,XSIM_FORK_RETIRE,XSIM_CREDENTIAL_SUBJECT,
    XSIM_FORK_BIND
};
enum { XSIM_REAL_ID,XSIM_EFFECTIVE_ID,XSIM_SAVED_ID };
#define XSIM_NGROUPS 16                 /* xnu bsd/sys/syslimits.h NGROUPS_MAX */
#define XSIM_KAUTH_UID_NONE (UINT32_MAX - 100u) /* xnu bsd/sys/kauth.h:64 */
#define XSIM_KAUTH_GID_NONE (UINT32_MAX - 100u) /* xnu bsd/sys/kauth.h:65 */
#define XSIM_CRED_NOMEMBERD 0x1u        /* xnu CRF_NOMEMBERD */
#define XSIM_CRED_MEMBERSHIP_KNOWN 0x2u /* NOMEMBERD and gmuid are authoritative */
#define XSIM_CRED_FORK_UNRESOLVED 0x4u  /* forking thread's credential was not claimed */
/* How the group list was established. Inheritance keeps the origin. */
enum xsim_group_origin {
    XSIM_GROUPS_UNKNOWN_AT_ENTRY,       /* Linux-entered task: list not represented */
    XSIM_GROUPS_SETGROUPS,XSIM_GROUPS_INITGROUPS,XSIM_GROUPS_SETTID
};
/* One xnu posix_cred. ngroups 0 means the list is unknown; otherwise
 * groups[0] is the effective GID (xnu bsd/sys/ucred.h cr_gid). */
struct xsim_credentials {
    uint32_t uid[3],gid[3],changed;
    uint32_t ngroups,groups[XSIM_NGROUPS],gmuid,flags,group_origin;
};
int xsim_credentials_apply(struct xsim_credentials *,uint32_t,uint32_t,uint32_t,uint32_t *);
void xsim_credentials_exec(struct xsim_credentials *);
int xsim_credentials_setgroups(struct xsim_credentials *,uint32_t,const uint32_t *,uint32_t,uint32_t);
void xsim_credentials_setuidgid(struct xsim_credentials *,const struct xsim_credentials *,uint32_t,uint32_t);
/* Credential transaction around the accepted fork entry, including spawn. */
long xsim_credential_sys_fork(void);
/* The adapter's own workqueue-style threads, which inherit no override. */
int xsim_workqueue_pthread_create(void *,void *(*)(void *),void *);

/* Server-only lifecycle records, embedded in the duct-tape task and thread
 * and guarded by the task lock. The subject is the diagnostic ABI. */
#define XSIM_CREDENTIAL_SLOTS 16
struct xsim_thread_credential {uint32_t present;struct xsim_credentials cred;};
struct xsim_credential_slot {
    uint64_t key,expires,creator,child_eid,born_after;
    uint32_t used,generation,child_generation;
    struct xsim_credentials cred;
};
struct xsim_task_credential_state {
    uint64_t version,parent_eid,completed_fork;
    uint32_t parent_generation,fork_tracking;
    struct xsim_credential_slot incoming_fork;
    struct xsim_credential_slot creations[XSIM_CREDENTIAL_SLOTS]; /* key: new pthread object */
    struct xsim_credential_slot forks[XSIM_CREDENTIAL_SLOTS];     /* prepared or awaiting child acknowledgement */
};
struct xsim_credential_subject {
    uint32_t size,selected;             /* selected: 0 process, 1 thread override */
    uint64_t version,thread_id,eternal_id;
    uint32_t pid,generation;            /* task NSID and audit token pid version */
    struct xsim_credentials subject,process;
};
#endif
