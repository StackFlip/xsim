/* Self-task anonymous mappings for the observed firehose allocation.
 * XNU xnu-12377.1.9 vm_map.c:3322-3383 gives each purgeable allocation its
 * own initially NONVOLATILE object. Only that initial state is implemented;
 * state changes require a reclamation backend and return NOT_SUPPORTED.
 * VM_INHERIT_NONE is backed by actual Linux MADV_DONTFORK, never ignored.
 * v40: the pages belong to an actual Linux memory file (memfd) mapped
 * shared, so a later MAP_MEM_VM_SHARE named entry (vm_memory_entry.c:742-751)
 * can share those very pages with another task instead of copying them. The
 * descriptor is closed right after mapping; the mapping keeps the file alive.
 * A named entry is mapped by the server into this task's address space; the
 * adapter applies the requested VM_INHERIT_NONE itself with MADV_DONTFORK.
 */
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>
#ifdef XSIM_SANDBOX_BACKEND
#include "sandbox.h"
#endif
extern long __linux_syscall(long,long,long,long,long,long,long);
#ifdef XSIM_SOURCE_BINDINGS
extern void xsim_raw__kernelrpc_mach_vm_deallocate(void);
#define XSIM_VM_DEALLOCATE_ENTRY ((uintptr_t)&xsim_raw__kernelrpc_mach_vm_deallocate)
#else
#define XSIM_VM_DEALLOCATE_ENTRY ((uintptr_t)__linux_syscall+XSIM_VM_DEALLOCATE_MIG_DELTA)
#endif
extern uint32_t mach_task_self_;
extern int mach_port_deallocate(uint32_t,uint32_t);
extern int xsim_original_mach_vm_map(uint32_t,uint64_t *,uint64_t,uint64_t,int,uint32_t,uint64_t,int,int,int,int);
extern int xsim_original_mach_make_memory_entry_64(uint32_t,uint64_t *,uint64_t,int,uint32_t *,uint32_t);
extern int xsim_original_mach_vm_protect(uint32_t,uint64_t,uint64_t,int,int);
extern long xsim_original_sys_mprotect(void *,size_t,int);
extern int xsim_original_mach_vm_deallocate(uint32_t,uint64_t,uint64_t);
extern long xsim_original_sys_fork(void),xsim_original_sys_mmap(void *,size_t,int,int,int,int64_t);
extern long xsim_original_sys_munmap(void *,size_t);
enum { K_INVALID_ADDRESS=1,K_PROTECTION_FAILURE=2,K_INVALID_ARGUMENT=4,K_RESOURCE_SHORTAGE=6,K_NOT_SUPPORTED=46 };
enum { SYS_CLOSE=3,SYS_MMAP=9,SYS_MPROTECT=10,SYS_MUNMAP=11,SYS_MADVISE=28,SYS_GETPID=39,
       SYS_FTRUNCATE=77,SYS_FSTATFS=138,SYS_OPENAT=257,SYS_MEMFD_CREATE=319,MFD_CLOEXEC=1,MAP_SHARED=1,
       MAP_PRIVATE=2,MAP_FIXED=0x10,MAP_ANONYMOUS=0x20,MAP_NORESERVE=0x4000,MADV_DONTFORK=10,
       VM_INHERIT_SHARE=0,VM_INHERIT_COPY=1,VM_INHERIT_NONE=2,
       VM_FLAGS_ANYWHERE=1,VM_FLAGS_OVERWRITE=0x4000,VM_FLAGS_ALIAS_MASK=0xFF000000U };
enum { PAGE=4096,COUNT=4096 };
struct object { uint64_t address,size;int pid,purgeable,maximum,named,converted,current,fixed_anon; };
struct xsim_vm_iovec { void *base;size_t size; };
static struct object objects[COUNT];
/* A fork child inherits this word but has a different real Linux PID. It
 * can clear a copied parent lock without waiting for a nonexistent thread.
 * The DONTFORK mappings themselves are absent from that child.
 */
struct lock_token { uint64_t mask,owner;unsigned int pid; };
static atomic_uint_least64_t lock_owner;
static unsigned int lock_depth;
static struct lock_token lock(void)
{
    struct lock_token token={0};uint64_t blocked=UINT64_MAX;
    /* A signal callback cannot replace the source while its own interrupted
     * thread awaits extraction. Nested internal allocator calls may reenter. */
    __linux_syscall(14,2,(long)&blocked,(long)&token.mask,8,0,0);
    token.pid=(unsigned int)__linux_syscall(39,0,0,0,0,0,0);
    unsigned int tid=(unsigned int)__linux_syscall(186,0,0,0,0,0,0);
    token.owner=((uint64_t)token.pid<<32)|tid;
    for(;;){
        uint64_t owner=0;
        if(atomic_compare_exchange_weak_explicit(&lock_owner,&owner,token.owner,
                    memory_order_acquire,memory_order_relaxed)){lock_depth=1;break;}
        if(owner==token.owner){lock_depth++;break;}
        if((unsigned int)(owner>>32)!=token.pid)atomic_compare_exchange_strong_explicit(
                    &lock_owner,&owner,0,memory_order_relaxed,memory_order_relaxed);
    }
    for(int i=0;i<COUNT;i++)if(objects[i].pid!=(int)token.pid){
        if(objects[i].fixed_anon&&objects[i].size)objects[i].pid=(int)token.pid;
        else objects[i]=(struct object){0};
    }
    return token;
}
static void unlock(struct lock_token token)
{
    if(atomic_load_explicit(&lock_owner,memory_order_relaxed)==token.owner&&!--lock_depth)
        atomic_store_explicit(&lock_owner,0,memory_order_release);
    __linux_syscall(14,2,(long)&token.mask,0,8,0,0);
}
static int copy_memory(void *local,uint64_t remote,size_t size,int write)
{
    struct xsim_vm_iovec here={local,size},there={(void *)(uintptr_t)remote,size};
    long pid=__linux_syscall(39,0,0,0,0,0,0);
    return __linux_syscall(write?311:310,pid,(long)&here,1,(long)&there,1,0)==(long)size;
}
static int overlaps(uint64_t a,uint64_t size,const struct object *o)
{
    return o->size&&a<o->address+o->size&&o->address<a+size;
}
static void forget(uint64_t address,uint64_t size)
{
    if(size>UINT64_MAX-address)size=UINT64_MAX-address;
    for(int i=0;i<COUNT;i++)if(overlaps(address,size,&objects[i]))objects[i]=(struct object){0};
}
#include "memory_entry_share.h"
#include "private_vm_share.h"
static struct share_snapshot fork_snapshots[COUNT];
static char *xsim_append_hex(char *cursor,uint64_t v)
{
    char buf[16];int n=0;
    do{buf[n++]="0123456789abcdef"[v&0xf];v>>=4;}while(v);
    while(n)*cursor++=buf[--n];
    return cursor;
}
static void xsim_maybe_register_shared_backing(uint32_t task,uint64_t allocated,uint64_t rounded,int current)
{
    static atomic_int map_files_state=0;
    int state=atomic_load_explicit(&map_files_state,memory_order_acquire);
    if(state==1)return;
    if(state==0){
        char path[96],*p=path;
        const char *pre="/proc/self/map_files/";
        while(*pre)*p++=*pre++;
        p=xsim_append_hex(p,allocated);
        *p++='-';
        p=xsim_append_hex(p,allocated+rounded);
        *p='\0';
        long probe=__linux_syscall(SYS_OPENAT,-100,(long)path,0x80000,0,0,0);
        if(probe>=0){
            __linux_syscall(SYS_CLOSE,probe,0,0,0,0,0);
            atomic_store_explicit(&map_files_state,1,memory_order_release);
            return;
        }
        if(probe==-1||probe==-13)atomic_store_explicit(&map_files_state,-1,memory_order_release);
    }
    if(!(current&1))__linux_syscall(SYS_MPROTECT,(long)allocated,PAGE,(long)(current|1),0,0,0);
    uint32_t perm=(current&2)?0x400003U:0x400001U;
    uint64_t sz=PAGE;uint32_t tmp_port=0;
    if(xsim_original_mach_make_memory_entry_64(task,&sz,allocated,(int)perm,&tmp_port,0)!=0&&perm==0x400003U){
        sz=PAGE;tmp_port=0;
        xsim_original_mach_make_memory_entry_64(task,&sz,allocated,0x400001,&tmp_port,0);
    }
    if(tmp_port)mach_port_deallocate(task,tmp_port);
    if(!(current&1))__linux_syscall(SYS_MPROTECT,(long)allocated,PAGE,(long)current,0,0,0);
}
int xsim_mach_vm_map(uint32_t task,uint64_t *address,uint64_t size,uint64_t mask,
    int flags,uint32_t object,uint64_t offset,int copy,int current,int maximum,int inheritance)
{
    /* Other operations retain the checked existing implementation. The new
     * path accepts only a tuple whose whole mapping policy has a backend.
     * max=ALL imposes no extra restriction on later protection changes.
     */
    if(task!=mach_task_self_)return K_NOT_SUPPORTED;
    if(object){
        /* A named entry is mapped by the server (vm_map.c:4182-4199 checks)
         * as an actual Linux shared mapping, which fork children inherit:
         * VM_INHERIT_SHARE. NONE is applied here with MADV_DONTFORK under the
         * same fork lock. The server admits private mappings of COPY entries
         * and refuses private mappings of SHARE entries.
         */
        if((copy!=0&&copy!=1)||inheritance!=VM_INHERIT_NONE)return K_NOT_SUPPORTED;
        /* libxpc maps both large DATA (copy=1) and xpc_shmem (copy=0) with
         * paired VM_PROT_IS_MASK protections (0x43/0x43). When cur==max with
         * VM_PROT_IS_MASK, XNU vm_map.c:4176-4181 resolves both to the same
         * masked protection, so the actual VMA protection mapped by the server
         * equals the ceiling. Other mask shapes still lack a ceiling query. */
        int masked_equal=(current==maximum)&&((current&0x40)!=0);
        int recorded_maximum=maximum;
        int recorded_current=current;
        if(!masked_equal&&((current|maximum)&0x40))return K_NOT_SUPPORTED;
        if(!size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
        uint64_t rounded=0,mapped=0,hint=0;
        if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
        mapped=hint;
        struct lock_token token=lock();unsigned int pid=token.pid;int slot=-1;
        for(int i=0;i<COUNT;i++)if(!objects[i].size&&!objects[i].named){slot=i;break;}
        if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
        objects[slot]=(struct object){0,0,(int)pid,0,maximum,2,0,0,0};
        /* The generated stub receives our private slot. Caller copyout happens
         * only after inheritance is established and can be rolled back. */
        int result=xsim_original_mach_vm_map(task,&mapped,size,mask,flags,object,offset,copy,current,maximum,VM_INHERIT_SHARE);
        if(result){objects[slot]=(struct object){0};unlock(token);return result;}
        uint64_t base=mapped&~(uint64_t)(PAGE-1);
        rounded=(size+(mapped-base)+PAGE-1)&~(uint64_t)(PAGE-1);
        if(masked_equal){
            struct share_region region;
            if(!share_region_at(base,&region)||region.address>base||region.end<base+rounded){
                uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
                int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
                int cleanup=deallocate(task,base,rounded);
                objects[slot]=(struct object){0};
                unlock(token);return cleanup?cleanup:K_NOT_SUPPORTED;
            }
            recorded_maximum=region.protection;
            recorded_current=region.protection;
        }
        int advice=__linux_syscall(SYS_MADVISE,(long)base,(long)rounded,MADV_DONTFORK,0,0,0);
        int copied=!advice&&copy_memory(&mapped,(uintptr_t)address,sizeof(mapped),1);
        if(!copied){
            uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
            int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
            int cleanup=deallocate(task,base,rounded);
            copy_memory(&hint,(uintptr_t)address,sizeof(hint),1);
            objects[slot]=(struct object){0};
            unlock(token);return cleanup?cleanup:(advice?K_NOT_SUPPORTED:K_INVALID_ADDRESS);
        }
        forget(base,rounded);
        objects[slot]=(struct object){base,rounded,(int)pid,0,recorded_maximum,1,0,recorded_current,0};
        unlock(token);return 0;
    }
    if(offset||copy)return K_NOT_SUPPORTED;
    if(inheritance==VM_INHERIT_COPY&&!(flags&VM_FLAGS_ANYWHERE)&&(flags&VM_FLAGS_OVERWRITE)){
        /* Fixed zero-filled anonymous overwrite (used by WTF::makePagesFreezable
         * before lowering maximum protection via mach_vm_protect set_maximum=1).
         * VM_FLAGS_PERMANENT (0x80) and other unbacked flag bits return K_NOT_SUPPORTED
         * so callers fall back cleanly to ordinary VM_FLAGS_OVERWRITE (0x4000). */
        if(((uint32_t)flags&~(VM_FLAGS_OVERWRITE|VM_FLAGS_ALIAS_MASK))!=0)return K_NOT_SUPPORTED;
        if(mask>PAGE-1||(mask&(mask+1))||maximum<0||(maximum&~7)||current<0||(current&~maximum)||
           !size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
        uint64_t hint=0;
        if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
        uint64_t rounded=(size+PAGE-1)&~(uint64_t)(PAGE-1);
        if((hint&(PAGE-1))||(hint&mask)||hint>UINT64_MAX-rounded)return K_INVALID_ARGUMENT;
        struct lock_token token=lock();unsigned int pid=token.pid;
        for(int i=0;i<COUNT;i++)if((objects[i].named||objects[i].converted)&&overlaps(hint,rounded,&objects[i])){
            unlock(token);return K_NOT_SUPPORTED;
        }
        int slot=-1;
        for(int i=0;i<COUNT;i++)if(!objects[i].size&&!objects[i].named){slot=i;break;}
        if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
        long allocated=__linux_syscall(SYS_MMAP,(long)hint,(long)rounded,current,MAP_PRIVATE|MAP_ANONYMOUS|MAP_FIXED,-1,0);
        if((uint64_t)allocated!=hint){unlock(token);return K_RESOURCE_SHORTAGE;}
        forget(hint,rounded);
        objects[slot]=(struct object){hint,rounded,(int)pid,0,maximum,0,0,current,1};
        unlock(token);return 0;
    }
    if(inheritance==VM_INHERIT_COPY&&(flags&VM_FLAGS_ANYWHERE)&&!(flags&VM_FLAGS_OVERWRITE)&&
       ((uint32_t)flags&~(VM_FLAGS_ANYWHERE|VM_FLAGS_ALIAS_MASK))==0&&(maximum!=7||mask!=0)){
        /* Aligned/capped VM_INHERIT_COPY reservation (used by WTF::OSAllocator
         * and JSC StructureMemoryManager). Avoids Darling's MIG RPC refusal
         * when max != VM_PROT_ALL or a power-of-two alignment mask is requested. */
        if(maximum<0||(maximum&~7)||current<0||(current&~maximum)||
           !size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
        if(mask==UINT64_MAX||(mask&(mask+1)))return K_INVALID_ARGUMENT;
        uint64_t rounded=(size+PAGE-1)&~(uint64_t)(PAGE-1);
        uint64_t align=(mask>=PAGE)?(mask+1):PAGE;
        if(!align||rounded>(uint64_t)INT64_MAX-align)return K_INVALID_ARGUMENT;
        uint64_t hint=0;
        if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
        struct lock_token token=lock();unsigned int pid=token.pid;
        int slot=-1;
        if(maximum!=7){
            for(int i=0;i<COUNT;i++)if(!objects[i].size&&!objects[i].named){slot=i;break;}
            if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
        }
        long raw=__linux_syscall(SYS_MMAP,(long)(hint&~(uint64_t)(PAGE-1)),(long)rounded,current,MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE,-1,0);
        if(raw<0&&raw>=-4095){unlock(token);return K_RESOURCE_SHORTAGE;}
        uint64_t result=(uint64_t)raw;
        if(mask&&(result&mask)!=0){
            __linux_syscall(SYS_MUNMAP,raw,(long)rounded,0,0,0,0);
            uint64_t span=rounded+align;
            raw=__linux_syscall(SYS_MMAP,0,(long)span,current,MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE,-1,0);
            if(raw<0&&raw>=-4095){unlock(token);return K_RESOURCE_SHORTAGE;}
            uint64_t base=(uint64_t)raw;
            result=(base+mask)&~mask;
            uint64_t prefix=result-base;
            uint64_t suffix=(base+span)-(result+rounded);
            if(prefix)__linux_syscall(SYS_MUNMAP,(long)base,(long)prefix,0,0,0,0);
            if(suffix)__linux_syscall(SYS_MUNMAP,(long)(result+rounded),(long)suffix,0,0,0,0);
        }
        if(!copy_memory(&result,(uintptr_t)address,sizeof(result),1)){
            __linux_syscall(SYS_MUNMAP,(long)result,(long)rounded,0,0,0,0);
            unlock(token);return K_INVALID_ADDRESS;
        }
        forget(result,rounded);
        if(slot>=0)objects[slot]=(struct object){result,rounded,(int)pid,0,maximum,0,0,current,1};
        unlock(token);return 0;
    }
    if(inheritance!=2){
        struct lock_token token=lock();
        int result=xsim_original_mach_vm_map(task,address,size,mask,flags,object,offset,copy,current,maximum,inheritance);
        unlock(token);return result;
    }
    if(mask||(maximum!=7&&maximum!=3)||current<0||(current&~maximum)||
       ((uint32_t)flags&~0xff000003U)||!(flags&1)||!size||size>INT64_MAX-PAGE)return K_NOT_SUPPORTED;
    uint64_t hint=0;
    if(!copy_memory(&hint,(uintptr_t)address,sizeof(hint),0))return K_INVALID_ADDRESS;
    uint64_t rounded=(size+PAGE-1)&~(uint64_t)(PAGE-1);
    struct lock_token token=lock();unsigned int pid=token.pid;int slot=-1;
    for(int i=0;i<COUNT;i++)if(!objects[i].size&&!objects[i].named){slot=i;break;}
    if(slot<0){unlock(token);return K_RESOURCE_SHORTAGE;}
    /* maxALL uses an executable-capable memory file. The exact original
     * logd maxRW tuple uses a fresh unlinked file on a NOEXEC tmpfs mount,
     * so even raw Linux mprotect cannot add executable permission. */
    long fd=maximum==7?
        __linux_syscall(SYS_MEMFD_CREATE,(long)"xsim-anonymous",MFD_CLOEXEC,0,0,0,0):
        __linux_syscall(SYS_OPENAT,-100,(long)"/dev/shm",0x490002,0600,0,0);
    if(fd<0){unlock(token);return K_RESOURCE_SHORTAGE;}
    if(maximum==3){
        uint64_t filesystem[16]={0};
        if(__linux_syscall(SYS_FSTATFS,fd,(long)filesystem,0,0,0,0)||
            !(filesystem[10]&8)){
            __linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);unlock(token);return K_NOT_SUPPORTED;
        }
    }
    if(__linux_syscall(SYS_FTRUNCATE,fd,(long)rounded,0,0,0,0)){
        __linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);unlock(token);return K_RESOURCE_SHORTAGE;
    }
    long allocated=__linux_syscall(SYS_MMAP,(long)(hint&~(uint64_t)(PAGE-1)),(long)rounded,current,MAP_SHARED,fd,0);
    if(allocated<0&&allocated>=-4095){__linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);unlock(token);return K_RESOURCE_SHORTAGE;}
    xsim_maybe_register_shared_backing(task,(uint64_t)allocated,rounded,current);
    __linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);
    if(__linux_syscall(SYS_MADVISE,allocated,(long)rounded,MADV_DONTFORK,0,0,0)){
        __linux_syscall(SYS_MUNMAP,allocated,(long)rounded,0,0,0,0);unlock(token);return K_NOT_SUPPORTED;
    }
    uint64_t result=(uint64_t)allocated;
    if(!copy_memory(&result,(uintptr_t)address,sizeof(result),1)){
        __linux_syscall(SYS_MUNMAP,allocated,(long)rounded,0,0,0,0);unlock(token);return K_INVALID_ADDRESS;
    }
    /* A new actual mapping can reuse a range that a raw unmap removed. */
    forget(result,rounded);
    objects[slot]=(struct object){result,rounded,(int)pid,(flags&2)!=0,maximum,0,0,current,0};
    unlock(token);return 0;
}
/* The same self-task barrier covers extraction and every local mapping and
 * protection operation implemented here. The server must also serialize
 * remote VM operations before a general concurrent-use claim is valid. */
int xsim_mach_make_memory_entry_64(uint32_t task,uint64_t *size,uint64_t offset,
    int permission,uint32_t *handle,uint32_t parent)
{
    if(task!=mach_task_self_)return K_NOT_SUPPORTED;
    struct lock_token token=lock();
    int result=xsim_original_mach_make_memory_entry_64(task,size,offset,permission,handle,parent);
    if(result==K_NOT_SUPPORTED&&!parent&&xsim_share_flags_supported((unsigned int)permission)&&(permission&0x3)&&!(permission&0x4)){
        uint64_t requested=0;uint32_t initial=0;
        if(!copy_memory(&requested,(uintptr_t)size,sizeof(requested),0)||
           !copy_memory(&initial,(uintptr_t)handle,sizeof(initial),0)||
           !copy_memory(&requested,(uintptr_t)size,sizeof(requested),1)||
           !copy_memory(&initial,(uintptr_t)handle,sizeof(initial),1))result=K_INVALID_ADDRESS;
        else if(requested&&requested<=SHARE_LIMIT&&offset<=UINT64_MAX-requested-(PAGE-1)){
            uint64_t base=offset&~(uint64_t)(PAGE-1);
            uint64_t extent=((offset+requested+PAGE-1)&~(uint64_t)(PAGE-1))-base;
            long keep_fd=-1;
            result=share_convert(base,extent,&keep_fd);
            if(!result)result=xsim_original_mach_make_memory_entry_64(task,size,offset,permission,handle,parent);
            if(keep_fd>=0)__linux_syscall(SYS_CLOSE,keep_fd,0,0,0,0,0);
        }
    }
    unlock(token);return result;
}
static int page_range_exact(uint64_t address,uint64_t size,uint64_t *base_out,uint64_t *rounded_out)
{
    if(!size||size>UINT64_MAX-(PAGE-1)||address>UINT64_MAX-size-(PAGE-1))return 0;
    uint64_t base=address&~(uint64_t)(PAGE-1);
    uint64_t end=(address+size+PAGE-1)&~(uint64_t)(PAGE-1);
    *base_out=base;
    *rounded_out=end-base;
    return 1;
}
static int find_exact_object(uint64_t base,uint64_t rounded)
{
    for(int i=0;i<COUNT;i++){
        if(objects[i].size==rounded&&objects[i].address==base)return i;
    }
    return -1;
}
static void update_exact_current(uint64_t address,uint64_t size,int protection)
{
    uint64_t base=0,rounded=0;
    if((protection&~7)||!page_range_exact(address,size,&base,&rounded))return;
    int idx=find_exact_object(base,rounded);
    if(idx>=0)objects[idx].current=protection;
}
static int exceeds_maximum(uint64_t address,uint64_t size,int protection)
{
    if(size>UINT64_MAX-address)return 1;
    for(int i=0;i<COUNT;i++)if(objects[i].size&&overlaps(address,size,&objects[i])&&
        (protection&~objects[i].maximum))return 1;
    return 0;
}
long xsim_sys_mprotect(void *address,size_t size,int protection)
{
    struct lock_token token=lock();
    if(exceeds_maximum((uintptr_t)address,size,protection)){unlock(token);return -13;}
    extern long xsim_signing_prepare_write(uint64_t,uint64_t) __attribute__((weak));
    if((protection&2)&&xsim_signing_prepare_write){
        long error=xsim_signing_prepare_write((uintptr_t)address,size);
        if(error){unlock(token);return error;}
    }
    long result=xsim_original_sys_mprotect(address,size,protection);
    if(!result)update_exact_current((uintptr_t)address,size,protection);
    unlock(token);return result;
}
int xsim_mach_vm_protect(uint32_t task,uint64_t address,uint64_t size,int maximum,int protection)
{
    if(task!=mach_task_self_)return K_NOT_SUPPORTED;
    struct lock_token token=lock();
    if(maximum){
        uint64_t base=0,rounded=0;
        if((protection&~7)||!page_range_exact(address,size,&base,&rounded)){
            unlock(token);return K_INVALID_ARGUMENT;
        }
        int idx=find_exact_object(base,rounded);
        if(idx<0){unlock(token);return K_NOT_SUPPORTED;}
        if(protection&~objects[idx].maximum){unlock(token);return K_PROTECTION_FAILURE;}
        int new_cur=objects[idx].current&protection;
        extern long xsim_signing_prepare_write(uint64_t,uint64_t) __attribute__((weak));
        if((new_cur&2)&&xsim_signing_prepare_write&&xsim_signing_prepare_write(base,rounded)){
            unlock(token);return K_NOT_SUPPORTED;
        }
        if(__linux_syscall(SYS_MPROTECT,(long)base,(long)rounded,(long)new_cur,0,0,0)){
            unlock(token);return K_INVALID_ADDRESS;
        }
        objects[idx].maximum=protection;
        objects[idx].current=new_cur;
        unlock(token);return 0;
    }
    if(exceeds_maximum(address,size,protection)){unlock(token);return K_PROTECTION_FAILURE;}
    extern long xsim_signing_prepare_write(uint64_t,uint64_t) __attribute__((weak));
    if((protection&2)&&xsim_signing_prepare_write&&xsim_signing_prepare_write(address,size)){
        unlock(token);return K_NOT_SUPPORTED;
    }
    int result=xsim_original_mach_vm_protect(task,address,size,maximum,protection);
    if(!result)update_exact_current(address,size,protection);
    unlock(token);return result;
}
int xsim_mach_vm_deallocate(uint32_t task,uint64_t address,uint64_t size)
{
    int (*call)(uint32_t,uint64_t,uint64_t)=xsim_original_mach_vm_deallocate;
    if(task!=mach_task_self_)return call(task,address,size);
    if(size&&size<=UINT64_MAX-(PAGE-1)&&address<=UINT64_MAX-size-(PAGE-1)){
        uint64_t end=(address+size+PAGE-1)&~(uint64_t)(PAGE-1);
        address&=~(uint64_t)(PAGE-1);size=end-address;
    }
    struct lock_token token=lock();
    int any_overlap=0,all_fixed_anon=1;
    if(size&&address<=UINT64_MAX-size){
        for(int i=0;i<COUNT;i++)if(overlaps(address,size,&objects[i])){
            any_overlap=1;
            if(!objects[i].fixed_anon||objects[i].named||objects[i].converted){all_fixed_anon=0;break;}
        }
    }
    if(any_overlap&&all_fixed_anon){
        uint64_t end=address+size;
        int splits_needed=0,free_slots=0;
        for(int i=0;i<COUNT;i++){
            if(objects[i].size&&overlaps(address,size,&objects[i])&&
               objects[i].address<address&&end<objects[i].address+objects[i].size)splits_needed++;
            else if(!objects[i].size&&!objects[i].named)free_slots++;
        }
        if(splits_needed>free_slots){unlock(token);return K_RESOURCE_SHORTAGE;}
        int unmap_err=__linux_syscall(SYS_MUNMAP,(long)address,(long)size,0,0,0,0)?K_INVALID_ADDRESS:0;
        if(unmap_err){unlock(token);return unmap_err;}
        for(int i=0;i<COUNT;i++)if(objects[i].size&&overlaps(address,size,&objects[i])){
            uint64_t oa=objects[i].address,oend=oa+objects[i].size;
            if(address<=oa&&oend<=end){
                objects[i]=(struct object){0};
            }else if(oa<address&&oend<=end){
                objects[i].size=address-oa;
            }else if(address<=oa&&end<oend){
                objects[i].address=end;
                objects[i].size=oend-end;
            }else{
                struct object suffix={end,oend-end,objects[i].pid,0,objects[i].maximum,0,0,objects[i].current,1};
                objects[i].size=address-oa;
                for(int j=0;j<COUNT;j++)if(!objects[j].size&&!objects[j].named){objects[j]=suffix;break;}
            }
        }
        unlock(token);return 0;
    }
    for(int i=0;i<COUNT;i++)if(overlaps(address,size,&objects[i])){
        if(objects[i].converted){
            if(address>objects[i].address||address+size<objects[i].address+objects[i].size){unlock(token);return K_NOT_SUPPORTED;}
            for(int j=0;j<COUNT;j++)if(objects[j].named&&overlaps(address,size,&objects[j])){unlock(token);return K_NOT_SUPPORTED;}
            int result=__linux_syscall(SYS_MUNMAP,(long)address,(long)size,0,0,0,0)?K_INVALID_ADDRESS:0;
            if(!result)forget(address,size);
            unlock(token);return result;
        }
        if(address!=objects[i].address||size>UINT64_MAX-(PAGE-1)||
           ((size+PAGE-1)&~(uint64_t)(PAGE-1))!=objects[i].size){unlock(token);return K_NOT_SUPPORTED;}
        int result;
        if(objects[i].named){
            uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
            int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
            result=deallocate(task,address,objects[i].size);
        }else result=__linux_syscall(11,(long)address,(long)objects[i].size,0,0,0,0)?K_INVALID_ADDRESS:0;
        if(!result)objects[i]=(struct object){0};
        unlock(token);return result;
    }
    int result=call(task,address,size);
    unlock(token);return result;
}
static int partial_named_overlap(uint64_t address,uint64_t size)
{
    if(size>UINT64_MAX-address)return 1;
    for(int i=0;i<COUNT;i++)if((objects[i].named||objects[i].converted)&&overlaps(address,size,&objects[i])&&
        (address>objects[i].address||address+size<objects[i].address+objects[i].size))return 1;
    return 0;
}
long xsim_sys_munmap(void *address,size_t size)
{
    struct lock_token token=lock();
    if(partial_named_overlap((uintptr_t)address,size)){unlock(token);return -45;}
    for(int i=0;i<COUNT;i++)if(objects[i].named&&overlaps((uintptr_t)address,size,&objects[i])){
        uintptr_t entry=XSIM_VM_DEALLOCATE_ENTRY;
        int (*deallocate)(uint32_t,uint64_t,uint64_t)=(void *)entry;
        int result=deallocate(mach_task_self_,(uintptr_t)address,size);
        if(!result)forget((uintptr_t)address,size);
        unlock(token);return result?-45:0;
    }
    long result=xsim_original_sys_munmap(address,size);
    if(!result&&size)forget((uintptr_t)address,size);
    unlock(token);return result;
}
long xsim_sys_mmap(void *address,size_t size,int protection,int flags,int fd,int64_t offset)
{
    struct lock_token token=lock();
    if(flags&0x10)for(int i=0;i<COUNT;i++)if((objects[i].named||objects[i].converted)&&overlaps((uintptr_t)address,size,&objects[i])){unlock(token);return -45;}
    /* XNU bsd/kern/kern_mman.c:485-531 & vm_statistics.h:278-295: MAP_ANON
     * accepts VM_FLAGS_{ALIAS_MASK,SUPERPAGE_MASK,PURGABLE,4GB_CHUNK}
     * (0xFF070006) in fd and ignores offset. Back every MAP_SHARED|MAP_ANON
     * mapping with a memfd instead of Linux's fd-less /dev/zero (deleted). */
    if((flags&0x1003)==0x1001&&(fd==-1||((uint32_t)fd&~0xFF070006U)==0)&&
       size&&size<=(size_t)(INT64_MAX-PAGE)&&
       (protection&~7)==0&&mach_task_self_&&(!(flags&0x10)||!((uintptr_t)address&(PAGE-1)))){
        uint64_t rounded=((uint64_t)size+PAGE-1)&~(uint64_t)(PAGE-1);
        long mfd=__linux_syscall(SYS_MEMFD_CREATE,(long)"xsim-anon-shared",MFD_CLOEXEC,0,0,0,0);
        if(mfd>=0){
            if(!__linux_syscall(SYS_FTRUNCATE,mfd,(long)rounded,0,0,0,0)){
                int lflags=MAP_SHARED|((flags&0x10)?MAP_FIXED:0);
                long mapped=__linux_syscall(SYS_MMAP,(long)(uintptr_t)address,(long)rounded,protection&7,lflags,mfd,0);
                if(!(mapped<0&&mapped>=-4095)){
                    xsim_maybe_register_shared_backing(mach_task_self_,(uint64_t)mapped,rounded,protection&7);
                    __linux_syscall(SYS_CLOSE,mfd,0,0,0,0,0);
                    forget((uintptr_t)mapped,rounded);
                    unlock(token);return mapped;
                }
            }
            __linux_syscall(SYS_CLOSE,mfd,0,0,0,0,0);
        }
    }
    long result=xsim_original_sys_mmap(address,size,protection,flags,fd,offset);
    /* In particular, a successful MAP_FIXED replacement is a new object.
     * Failed replacements retain the existing mapping and its state record.
     */
    if(result>=0&&size)forget((uintptr_t)result,size);
    if(result>0&&!(result<0&&result>=-4095)&&
       (flags&0x1003)==0x0001&&fd>=0&&size&&
       size<=(size_t)(INT64_MAX-PAGE)&&(protection&1)&&mach_task_self_){
        uint64_t rounded=((uint64_t)size+PAGE-1)&~(uint64_t)(PAGE-1);
        xsim_maybe_register_shared_backing(mach_task_self_,(uint64_t)result,rounded,protection&7);
    }
    unlock(token);return result;
}
long xsim_sys_fork(void)
{
    /* This is the actual checked fork entry, also used by vfork and spawn.
     * Fork cannot snapshot the interval between mmap and MADV_DONTFORK.
     * Child-side helpers may reacquire the copied lock using the new PID.
     */
#ifdef XSIM_SANDBOX_BACKEND
    struct xsim_sandbox_fork origin;
    xsim_sandbox_fork_prepare(&origin);
#endif
    struct lock_token token=lock();
    int snapshot_count=0;
    long prepared=share_snapshots_prepare(fork_snapshots,&snapshot_count);
    if(prepared){unlock(token);return prepared;}
#ifdef XSIM_SANDBOX_BACKEND
    xsim_sandbox_fork_arm(&origin);
#endif
    long result=xsim_original_sys_fork();
    share_snapshots_finish(fork_snapshots,snapshot_count,result==0);
#ifdef XSIM_SANDBOX_BACKEND
    xsim_sandbox_fork_after(&origin,result);
#endif
    unlock(token);
#ifdef XSIM_SANDBOX_BACKEND
    xsim_sandbox_fork_finish(&origin,result);
    token=lock();xsim_sandbox_fork_retire(&origin);unlock(token);
#endif
    return result;
}
int xsim_mach_vm_purgable_control(uint32_t task,uint64_t address,int control,int *state)
{
    /* No unsupported operation reaches the legacy aborting server stub. */
    if(task!=mach_task_self_||control!=1)return K_NOT_SUPPORTED;
    struct lock_token token=lock();int found=0;
    for(int i=0;i<COUNT;i++)if(objects[i].purgeable&&objects[i].size&&
        objects[i].address<=address&&address<objects[i].address+objects[i].size){found=1;break;}
    if(!found){unlock(token);return K_NOT_SUPPORTED;}
    int actual=0;
    int result=copy_memory(&actual,(uintptr_t)state,sizeof(actual),1)?0:K_INVALID_ADDRESS;
    unlock(token);return result;
}
