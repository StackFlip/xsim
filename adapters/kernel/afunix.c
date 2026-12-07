/* Real AF_UNIX filesystem names through an authenticated short prefix mount.
 * /v must be a bind mount of the actual Darling root. Repeated separators
 * encode only the caller's zero padding, so Linux retains the original BSD
 * sockaddr length across process, descriptor and socket lifetimes. No table
 * associates a socket descriptor with a fabricated pathname.
 */
#include <stddef.h>
#include <stdint.h>
extern void *memcpy(void *,const void *,size_t);
extern void *memset(void *,int,size_t);
extern int memcmp(const void *,const void *,size_t);
extern size_t strlen(const char *);
extern void *malloc(size_t);
extern void free(void *);
extern int __linux_syscall(int,long,long,long,long,long,long);
#ifndef XSIM_AF_EXPAND
#error Checked pinned helper offsets are required
#endif
#define HELPER(name,type) ((type)((uintptr_t)&__linux_syscall + XSIM_AF_##name))
struct path_args { char path[4096]; unsigned flags; int directory; };
struct address { unsigned char bytes[110]; unsigned length; };
struct message { void *name; unsigned namelen; void *iov; int iovlen; void *control; unsigned controllen; int flags; };
_Static_assert(sizeof(struct message)==48,"Darwin msghdr ABI");
static long translated(long value)
{
    return value<0?HELPER(ERRNO,int (*)(int))((int)value):value;
}
static int copy(void *to,const void *from,size_t size,int output)
{
    if(!size)return 0;
    struct {void *base;size_t size;} local={output?(void *)from:to,size}, remote={output?to:(void *)from,size};
    int pid=__linux_syscall(39,0,0,0,0,0,0);
    return __linux_syscall(output?311:310,pid,(long)&local,1,(long)&remote,1,0)==(int)size?0:-14;
}
static int cancel(void) { return HELPER(CANCELED,int (*)(int))(0)==0?-4:0; }
static int local_socket(int fd)
{
    int family=0; unsigned size=sizeof(family);
    int result=__linux_syscall(55,fd,1,39,(long)&family,(long)&size,0);
    return result<0?(int)translated(result):family==1;
}
static int received_address(struct address *out,const unsigned char *raw,unsigned length,int fd);
/* XNU uipc_send SOCK_DGRAM (bsd/kern/uipc_usrreq.c:565-582) appends the
 * datagram to the receiver with sbappendaddr; when the receiver has no room
 * sbconcat_mbufs refuses it and sbappendaddr frees it and reports ENOBUFS
 * (bsd/kern/uipc_socket2.c:1238-1242,1397-1408). The sender's own so_snd is
 * never charged, so sosendcheck does not wait (bsd/kern/uipc_socket.c:1934-1966)
 * and sendit returns the error (bsd/kern/uipc_syscalls.c:1371-1381). Linux
 * instead waits in unix_wait_for_peer. For AF_UNIX SOCK_DGRAM only, the one
 * call (never the descriptor flags) is made non-waiting. Linux EAGAIN is
 * reported as ENOBUFS only when the sender's own write allocation is below
 * its send buffer, i.e. the receiver queue was full. Exhaustion of the
 * Linux sender buffer keeps its previous result (waiting when the caller
 * waits), because XNU has no corresponding condition. */
#define DARWIN_MSG_DONTWAIT 0x80
#define DARWIN_EAGAIN 35
#define DARWIN_ENOBUFS 55
static int local_datagram(int fd)
{
    int value=0;unsigned size=sizeof(value);
    if(__linux_syscall(55,fd,1,39,(long)&value,(long)&size,0)<0 || value!=1)return 0;
    size=sizeof(value);
    return __linux_syscall(55,fd,1,3,(long)&value,(long)&size,0)==0 && value==2;
}
static int receiver_full(int fd)
{
    int buffer=0,queued=0;unsigned size=sizeof(buffer);
    if(__linux_syscall(55,fd,1,7,(long)&buffer,(long)&size,0)<0)return 0;
    if(__linux_syscall(16,fd,0x5411,(long)&queued,0,0,0)<0)return 0; /* SIOCOUTQ */
    return queued<buffer;
}
static int caller_nonblocking(int fd,int flags)
{
    if(flags&DARWIN_MSG_DONTWAIT)return 1;
    int status=__linux_syscall(72,fd,3,0,0,0,0);
    return status>=0 && (status&0x800);
}
static int expand(struct path_args *path)
{
    path->flags=1;
    path->directory=HELPER(ATFD,int (*)(int))(-2);
    return (int)translated(HELPER(EXPAND,int (*)(void *))(path));
}
static int root_alias(char *root)
{
    struct path_args path={.path="/"};
    int error=expand(&path);
    if(error)return error;
    size_t length=strlen(path.path);
    while(length>1 && path.path[length-1]=='/')path.path[--length]=0;
    uint64_t actual[18],alias[18];
    error=__linux_syscall(4,(long)path.path,(long)actual,0,0,0,0);
    if(error<0)return (int)translated(error);
    error=__linux_syscall(4,(long)"/v",(long)alias,0,0,0,0);
    if(error<0)return -45;
    if(actual[0]!=alias[0] || actual[1]!=alias[1])return -45;
    memcpy(root,path.path,length+1);
    return 0;
}
static int normalized(const char *path,size_t n)
{
    if(n<2 || path[0]!='/' || path[n-1]=='/')return 0;
    for(size_t i=1;i<n;) {
        size_t begin=i;
        while(i<n && path[i]!='/')i++;
        size_t component=i-begin;
        if(!component || (component==1 && path[begin]=='.') ||
           (component==2 && path[begin]=='.' && path[begin+1]=='.'))return 0;
        i++;
    }
    return 1;
}
/* 0 local address, 1 another family (caller forwards), negative Darwin error. */
static int input(struct address *out,const void *address,unsigned length)
{
    unsigned char header[2];
    if(length<2)return -22;
    if(copy(header,address,2,0))return -14;
    if(header[1]!=1)return 1;
    if(length>106)return -63;
    unsigned char bsd[106]={0};
    if(copy(bsd,address,length,0))return -14;
    size_t n=0,available=length-2;
    while(n<available && bsd[2+n])n++;
    if(!n)return -22;
    for(size_t i=n;i<available;i++)if(bsd[2+i])return -45;
    char guest[105]={0};memcpy(guest,bsd+2,n);
    struct path_args path={0};memcpy(path.path,guest,n+1);
    int error=expand(&path);
    if(error)return error;
    size_t host_length=strlen(path.path);
    char root[4096];
    int alias_error=root_alias(root);
    if(!alias_error && normalized(guest,n)) {
        size_t root_length=strlen(root);
        if(host_length==root_length+n && !memcmp(path.path,root,root_length) &&
           !memcmp(path.path+root_length,guest,n)) {
            size_t padding=available-n;
            memset(out,0,sizeof(*out));out->bytes[0]=1;
            out->bytes[2]='/';out->bytes[3]='v';
            memset(out->bytes+4,'/',padding);
            memcpy(out->bytes+4+padding,guest,n);
            out->length=(unsigned)(5+padding+n);
            return 0;
        }
    }
    /* Legacy short names remain usable during host startup. Expanded names
     * that do not fit are rejected before the kernel can create a wrong node. */
    if(host_length>103)return -45;
    memset(out,0,sizeof(*out));out->bytes[0]=1;
    memcpy(out->bytes+2,path.path,host_length+1);
    out->length=(unsigned)host_length+3;
    return 0;
}
static int output(struct address *out,const unsigned char *linux_address,unsigned length)
{
    memset(out,0,sizeof(*out));out->bytes[1]=1;
    if(length<=2) {out->length=16;out->bytes[0]=16;return 0;}
    if(length>110 || linux_address[0]!=1 || linux_address[1])return -22;
    size_t n=0;
    while(n<length-2 && linux_address[2+n])n++;
    if(!n || n==length-2)return -45; /* no Linux abstract or unterminated names */
    const char *name=(const char *)linux_address+2;
    if(n>=4 && name[0]=='/' && name[1]=='v' && name[2]=='/') {
        char root[4096];int error=root_alias(root);if(error)return error;
        size_t separators=0;
        while(2+separators<n && name[2+separators]=='/')separators++;
        size_t guest_length=n-1-separators, padding=separators-1;
        const char *guest=name+1+separators;
        if(!normalized(guest,guest_length) || guest_length+padding>104)return -45;
        memcpy(out->bytes+2,guest,guest_length);
        out->length=(unsigned)(2+guest_length+padding);
    } else {
        /* Older short names are translated in a large local buffer, never
         * in the caller's potentially short sockaddr storage. */
        char path[4120]={0};memcpy(path,name,n);
        int error=HELPER(UNEXPAND,int (*)(void *))(path);
        if(error<0)return (int)translated(error);
        size_t guest_length=strlen(path);
        if(guest_length>103)return -63;
        memcpy(out->bytes+2,path,guest_length+1);
        out->length=(unsigned)guest_length+3;
    }
    out->bytes[0]=(unsigned char)out->length;
    return 0;
}
/* XNU SOCK_STREAM has no PR_ADDR: a receive has no source sockaddr.
 * Unnamed datagrams still return the actual AF_LOCAL sun_noname address. */
static int received_address(struct address *out,const unsigned char *raw,unsigned length,int fd)
{
    if(!length) {
        int type=0;unsigned size=sizeof(type);
        int error=__linux_syscall(55,fd,1,3,(long)&type,(long)&size,0);
        if(error<0)return (int)translated(error);
        if(type!=2){memset(out,0,sizeof(*out));return 0;}
    }
    return output(out,raw,length);
}
static int address_copyout(void *name,unsigned *length,unsigned capacity,const struct address *address)
{
    unsigned count=capacity<address->length?capacity:address->length;
    if(copy(name,address->bytes,count,1))return -14;
    return copy(length,&address->length,sizeof(*length),1);
}
long xsim_sys_bind(int fd,const void *name,unsigned length)
{
    struct address address;int error=input(&address,name,length);
    if(error==1)return HELPER(BIND,long (*)(int,const void *,unsigned))(fd,name,length);
    if(error)return error;
    return translated(__linux_syscall(49,fd,(long)address.bytes,address.length,0,0,0));
}
long xsim_sys_connect_nocancel(int fd,const void *name,unsigned length)
{
    struct address address;int error=input(&address,name,length);
    if(error==1)return HELPER(CONNECT,long (*)(int,const void *,unsigned))(fd,name,length);
    if(error)return error;
    return translated(__linux_syscall(42,fd,(long)address.bytes,address.length,0,0,0));
}
long xsim_sys_connect(int fd,const void *name,unsigned length)
{ int error=cancel();return error?error:xsim_sys_connect_nocancel(fd,name,length); }
static long query(int fd,void *name,unsigned *length,int peer)
{
    int domain=local_socket(fd);
    if(domain<0)return domain;
    if(!domain) {
        long (*original)(int,void *,unsigned *)=peer?HELPER(GETPEERNAME,long (*)(int,void *,unsigned *)):HELPER(GETSOCKNAME,long (*)(int,void *,unsigned *));
        return original(fd,name,length);
    }
    unsigned capacity;
    if(copy(&capacity,length,sizeof(capacity),0))return -14;
    if(capacity && !name)return -14;
    unsigned char raw[110]={0};unsigned used=sizeof(raw);
    int error=__linux_syscall(peer?52:51,fd,(long)raw,(long)&used,0,0,0);
    if(error<0)return translated(error);
    struct address address;error=output(&address,raw,used);
    return error?error:address_copyout(name,length,capacity,&address);
}
long xsim_sys_getsockname(int fd,void *name,unsigned *length) { return query(fd,name,length,0); }
long xsim_sys_getpeername(int fd,void *name,unsigned *length) { return query(fd,name,length,1); }
long xsim_sys_accept_nocancel(int fd,void *name,unsigned *length)
{
    int domain=local_socket(fd);if(domain<0)return domain;
    if(!domain)return HELPER(ACCEPT,long (*)(int,void *,unsigned *))(fd,name,length);
    unsigned capacity=0;
    if(name && copy(&capacity,length,sizeof(capacity),0))return -14;
    unsigned char raw[110]={0};unsigned used=sizeof(raw);
    int result=__linux_syscall(43,fd,(long)raw,(long)&used,0,0,0);
    if(result<0)return translated(result);
    int parent_flags=__linux_syscall(72,fd,3,0,0,0,0), child_flags=__linux_syscall(72,result,3,0,0,0,0);
    int error=0;
    if(parent_flags<0 || child_flags<0)error=(int)translated(parent_flags<0?parent_flags:child_flags);
    else if(parent_flags&0x800)error=(int)translated(__linux_syscall(72,result,4,child_flags|0x800,0,0,0));
    struct address address;
    if(!error && name)error=output(&address,raw,used);
    if(!error && name)error=address_copyout(name,length,capacity,&address);
    if(error) {__linux_syscall(3,result,0,0,0,0,0);return error;}
    return result;
}
long xsim_sys_accept(int fd,void *name,unsigned *length)
{ int error=cancel();return error?error:xsim_sys_accept_nocancel(fd,name,length); }
static long sendto_once(int fd,const void *data,size_t size,int flags,const void *name,unsigned length)
{
    if(!name)return HELPER(SENDTO,long (*)(int,const void *,size_t,int,const void *,unsigned))(fd,data,size,flags,name,length);
    struct address address;int error=input(&address,name,length);
    if(error==1)return HELPER(SENDTO,long (*)(int,const void *,size_t,int,const void *,unsigned))(fd,data,size,flags,name,length);
    if(error)return error;
    int linux_flags=HELPER(FLAGS,int (*)(int))(flags);
    return translated(__linux_syscall(44,fd,(long)data,size,linux_flags,(long)address.bytes,address.length));
}
long xsim_sys_sendto_nocancel(int fd,const void *data,size_t size,int flags,const void *name,unsigned length)
{
    if(!local_datagram(fd))return sendto_once(fd,data,size,flags,name,length);
    long result=sendto_once(fd,data,size,flags|DARWIN_MSG_DONTWAIT,name,length);
    if(result!=-DARWIN_EAGAIN)return result;
    if(receiver_full(fd))return -DARWIN_ENOBUFS;
    return caller_nonblocking(fd,flags)?result:sendto_once(fd,data,size,flags,name,length);
}
long xsim_sys_sendto(int fd,const void *data,size_t size,int flags,const void *name,unsigned length)
{ int error=cancel();return error?error:xsim_sys_sendto_nocancel(fd,data,size,flags,name,length); }
long xsim_sys_recvfrom_nocancel(int fd,void *data,size_t size,int flags,void *name,unsigned *length)
{
    int domain=local_socket(fd);if(domain<0)return domain;
    if(!domain || !name)return HELPER(RECVFROM,long (*)(int,void *,size_t,int,void *,unsigned *))(fd,data,size,flags,name,length);
    unsigned capacity;if(copy(&capacity,length,sizeof(capacity),0))return -14;
    unsigned char raw[110]={0};unsigned used=sizeof(raw);
    int linux_flags=HELPER(FLAGS,int (*)(int))(flags);
    long result=__linux_syscall(45,fd,(long)data,size,linux_flags,(long)raw,(long)&used);
    if(result<0)return translated(result);
    struct address address;int error=received_address(&address,raw,used,fd);
    if(!error)error=address_copyout(name,length,capacity,&address);
    return error?error:result;
}
long xsim_sys_recvfrom(int fd,void *data,size_t size,int flags,void *name,unsigned *length)
{ int error=cancel();return error?error:xsim_sys_recvfrom_nocancel(fd,data,size,flags,name,length); }
/* Keep the existing ancillary-data and descriptor transfer backend. Only the
 * address is replaced; its scratch storage is never the user's short buffer. */
static long sendmsg_once(int fd,const struct message *message,int flags)
{
    struct message local;if(copy(&local,message,sizeof(local),0))return -14;
    struct address address;
    if(!local.name && local.namelen)return -14;
    if(local.name && local.namelen) {
        int error=input(&address,local.name,local.namelen);
        if(error<0)return error;
        if(!error) {
            address.bytes[0]=0;address.bytes[1]=1;
            local.name=address.bytes;local.namelen=address.length;
        }
    }
    return HELPER(SENDMSG,long (*)(int,const struct message *,int))(fd,&local,flags);
}
long xsim_sys_sendmsg_nocancel(int fd,const struct message *message,int flags)
{
    if(!local_datagram(fd))return sendmsg_once(fd,message,flags);
    long result=sendmsg_once(fd,message,flags|DARWIN_MSG_DONTWAIT);
    if(result!=-DARWIN_EAGAIN)return result;
    if(receiver_full(fd))return -DARWIN_ENOBUFS;
    return caller_nonblocking(fd,flags)?result:sendmsg_once(fd,message,flags);
}
long xsim_sys_sendmsg(int fd,const struct message *message,int flags)
{ int error=cancel();return error?error:xsim_sys_sendmsg_nocancel(fd,message,flags); }
static void close_rights(const unsigned char *control,unsigned size)
{
    for(unsigned position=0;size-position>=12;) {
        unsigned length;int level,type;
        memcpy(&length,control+position,4);memcpy(&level,control+position+4,4);memcpy(&type,control+position+8,4);
        if(length<12 || length>size-position)break;
        if(level==0xffff && type==1)for(unsigned i=12;i+4<=length;i+=4) {
            int fd;memcpy(&fd,control+position+i,4);__linux_syscall(3,fd,0,0,0,0,0);
        }
        unsigned step=(length+3)&~3U;if(step>size-position)break;position+=step;
    }
}
long xsim_sys_recvmsg_nocancel(int fd,struct message *message,int flags)
{
    int domain=local_socket(fd);if(domain<0)return domain;
    if(!domain)return HELPER(RECVMSG,long (*)(int,struct message *,int))(fd,message,flags);
    struct message local;if(copy(&local,message,sizeof(local),0))return -14;
    void *name=local.name,*control=local.control;unsigned capacity=local.namelen,control_capacity=local.controllen;
    unsigned char raw[110]={0},*scratch=0;
    if(name){local.name=raw;local.namelen=sizeof(raw);}
    /* Stage ancillary output too: if address/header copyout fails after a
     * real receive, every transferred descriptor must be closed, not leaked.
     * The checked legacy converter uses four-byte BSD control alignment. */
    if(control && local.controllen) {
        if(local.controllen>65536)return -45;
        scratch=malloc((size_t)local.controllen+32);
        if(!scratch)return -12;
        memset(scratch,0,(size_t)local.controllen+32);local.control=scratch;
    }
    long result=HELPER(RECVMSG,long (*)(int,struct message *,int))(fd,&local,flags);
    if(result<0){free(scratch);return result;}
    int error=0;
    /* The legacy Linux-to-BSD converter can return more than the caller's
     * original capacity due to different cmsg alignment. Refuse publication
     * and dispose every received right; never overrun the user's buffer. */
    if(scratch && local.controllen>control_capacity)error=-45;
    if(!error && name) {
        /* Pinned recvmsg.c changes only bsd_family, not the pathname. */
        raw[0]=1;raw[1]=0;
        struct address address;error=received_address(&address,raw,local.namelen,fd);
        if(!error)error=address_copyout(name,&message->namelen,capacity,&address);
        if(!error)local.namelen=address.length;
    }
    if(!error && scratch)error=copy(control,scratch,local.controllen,1);
    local.name=name;local.control=control;
    if(!error)error=copy(message,&local,sizeof(local),1);
    if(error && scratch)close_rights(scratch,local.controllen);
    free(scratch);
    return error?error:result;
}
long xsim_sys_recvmsg(int fd,struct message *message,int flags)
{ int error=cancel();return error?error:xsim_sys_recvmsg_nocancel(fd,message,flags); }
