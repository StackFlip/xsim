/* Observe the original host trampoline handshake/spawn without changing it. */
#include <stdint.h>
#include <stddef.h>
extern int bootstrap_check_in(uint32_t, const char *, uint32_t *);
extern int posix_spawn(int *, const char *, const void *, const void *, char *const *, char *const *);
extern int posix_spawnattr_getflags(const void *, short *);
extern int fprintf(void *, const char *, ...);
extern void *__stderrp;
extern int strncmp(const char *, const char *, size_t);
struct mach_header {uint32_t bits,size,remote,local,voucher;int32_t id;};
typedef int (*demux_function)(struct mach_header *,struct mach_header *);
extern int xpc_pipe_try_receive(uint32_t,void **,uint32_t *,demux_function,uint32_t,uint64_t);
extern int posix_spawnattr_setspecialport_np(void *,uint32_t,int);
static demux_function pending_demux;
static int observed_demux(struct mach_header *request,struct mach_header *reply)
{
    int result=pending_demux(request,reply);
    fprintf(__stderrp,"XSIM_TANK_DEMUX request_id=%d request_bits=%#x remote=%u local=%u result=%d reply_id=%d reply_bits=%#x reply_size=%u reply_remote=%u\n",
            request->id,request->bits,request->remote,request->local,result,reply->id,reply->bits,reply->size,reply->remote);
    if(reply->bits&0x80000000U) {
        uint32_t *words=(void *)reply;
        fprintf(__stderrp,"XSIM_TANK_REPLY_COMPLEX count=%u descriptor_name=%u descriptor_bits=%#x\n",words[6],words[7],words[9]);
    }
    return result;
}
static int observed_pipe(uint32_t,void **,uint32_t *,demux_function,uint32_t,uint64_t);
#ifndef XSIM_TRACE_NO_SPAWN
static int observed_special(void *,uint32_t,int);
#endif
struct pipe_record {int (*replacement)(uint32_t,void **,uint32_t *,demux_function,uint32_t,uint64_t);int (*original)(uint32_t,void **,uint32_t *,demux_function,uint32_t,uint64_t);};
struct special_record {int (*replacement)(void *,uint32_t,int);int (*original)(void *,uint32_t,int);};
__attribute__((used,section("__DATA,__interpose")))
static const struct pipe_record pipe_record={observed_pipe,xpc_pipe_try_receive};
#ifndef XSIM_TRACE_NO_SPAWN
__attribute__((used,section("__DATA,__interpose")))
static const struct special_record special_record={observed_special,posix_spawnattr_setspecialport_np};
#endif
static int observed_pipe(uint32_t port,void **object,uint32_t *local,demux_function demux,uint32_t size,uint64_t flags)
{
    /* The supplied holding tank performs exactly two sequential receives. */
    pending_demux=demux;
    fprintf(__stderrp,"XSIM_TANK_RECEIVE port=%u max_reply=%u flags=%llu\n",port,size,(unsigned long long)flags);
    int result=((const volatile struct pipe_record *)&pipe_record)->original(port,object,local,demux?observed_demux:0,size,flags);
    fprintf(__stderrp,"XSIM_TANK_RECEIVE_RESULT result=%d object=%p local=%u\n",result,object?*object:0,local?*local:0);
    return result;
}
#ifndef XSIM_TRACE_NO_SPAWN
static int observed_special(void *attr,uint32_t port,int which)
{
    int result=((const volatile struct special_record *)&special_record)->original(attr,port,which);
    fprintf(__stderrp,"XSIM_SPAWN_SPECIAL_PORT attr=%p port=%u which=%d result=%d\n",attr,port,which,result);return result;
}
#endif

typedef int (*check_in_function)(uint32_t, const char *, uint32_t *);
typedef int (*spawn_function)(int *, const char *, const void *, const void *, char *const *, char *const *);
struct check_in_record { check_in_function replacement, original; };
struct spawn_record { spawn_function replacement, original; };
static int observed_check_in(uint32_t, const char *, uint32_t *);
#ifndef XSIM_TRACE_NO_SPAWN
static int observed_spawn(int *, const char *, const void *, const void *, char *const *, char *const *);
#endif
__attribute__((used, section("__DATA,__interpose")))
static const struct check_in_record check_in = {observed_check_in, bootstrap_check_in};
#ifndef XSIM_TRACE_NO_SPAWN
__attribute__((used, section("__DATA,__interpose")))
static const struct spawn_record spawn = {observed_spawn, posix_spawn};
#endif

static int observed_check_in(uint32_t bootstrap, const char *name, uint32_t *port)
{
    int result = ((const volatile struct check_in_record *)&check_in)->original(bootstrap, name, port);
    fprintf(__stderrp, "XSIM_CHECK_IN name=%s result=%d port=%u\n", name, result, result ? 0 : *port);
    return result;
}

#ifndef XSIM_TRACE_NO_SPAWN
static int observed_spawn(int *pid, const char *path, const void *actions, const void *attributes,
                          char *const *arguments, char *const *environment)
{
    short flags = 0;
    if (attributes) posix_spawnattr_getflags(attributes, &flags);
    fprintf(__stderrp, "XSIM_SPAWN path=%s flags=%u argv0=%s\n", path, (unsigned short)flags,
            arguments && arguments[0] ? arguments[0] : "<none>");
    if (environment) for (size_t i = 0; environment[i]; ++i) {
        if (!strncmp(environment[i], "DYLD_ROOT_PATH=", 15) ||
            !strncmp(environment[i], "IPHONE_SIMULATOR_ROOT=", 22) ||
            !strncmp(environment[i], "SIMULATOR_ROOT=", 15) ||
            !strncmp(environment[i], "SIMULATOR_SHARED_RESOURCES_DIRECTORY=", 37))
            fprintf(__stderrp, "XSIM_CHILD_ENV %s\n", environment[i]);
    }
    int result = ((const volatile struct spawn_record *)&spawn)->original(pid, path, actions, attributes,
                                                                            arguments, environment);
    fprintf(__stderrp, "XSIM_SPAWN_RETURN result=%d pid=%d\n", result, result || !pid ? -1 : *pid);
    return result;
}
#endif
