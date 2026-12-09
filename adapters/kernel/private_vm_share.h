/* Self-task private-anonymous VM_SHARE conversion. Included by anonymous_vm.c.
 * XNU xnu-12377.1.9 vm_memory_entry.c:742-751 requires copy=FALSE. A copy is
 * therefore only staging: mremap installs its shared backing at the source
 * address while userfaultfd blocks writes, including unpopulated-page writes.
 * VM_INHERIT_COPY still applies to the source (vm_map.c:13943-13957). Fork
 * stages private snapshots before the actual fork; the child installs those
 * COW snapshots before returning. No helper thread or descriptor persists.
 * Raw Linux VM changes bypass the Darwin barrier. Read-only (PROT_READ)
 * private file mappings convert under the self-task lock() without UFFD,
 * since no thread can write to a PROT_READ mapping and Darwin protections
 * serialize on lock(). Writable private file mappings, multiple source VMAs,
 * unsupported flavours, and missing UFFD for anonymous ranges stay unsupported.
 */
#ifndef XSIM_PRIVATE_VM_SHARE_H
#define XSIM_PRIVATE_VM_SHARE_H

struct share_api { uint64_t api,features,ioctls; };
struct share_range { uint64_t address,size; };
struct share_register { struct share_range range;uint64_t mode,ioctls; };
struct share_wp { struct share_range range;uint64_t mode; };
struct share_region { uint64_t address,end,inode;int protection,shared,anonymous; };
struct share_snapshot { uint64_t address,size,staging;int uffd; };
enum { SHARE_LIMIT=16*1024*1024 };
#define SHARE_FEATURES ((1ULL<<12)|(1ULL<<13))

static int share_error(long value) { return value<0 && value>=-4095; }
static void share_close(long fd)
{
    if(fd>=0)__linux_syscall(SYS_CLOSE,fd,0,0,0,0,0);
}
static uint64_t share_number(const char **cursor,unsigned int base)
{
    uint64_t value=0;const char *p=*cursor;
    for(;;p++){
        unsigned int d=*p>='0'&&*p<='9'?(unsigned int)(*p-'0'):
            *p>='a'&&*p<='f'?(unsigned int)(*p-'a'+10):base;
        if(d>=base)break;
        if(value>(UINT64_MAX-d)/base){value=UINT64_MAX;break;}
        value=value*base+d;
    }
    *cursor=p;return value;
}
static void share_spaces(const char **p) { while(**p==' '||**p=='\t')(*p)++; }
static int share_parse(const char *line,uint64_t address,struct share_region *region)
{
    const char *p=line;
    uint64_t low=share_number(&p,16);if(*p++!='-')return 0;
    uint64_t high=share_number(&p,16);if(address<low||address>=high)return 0;
    share_spaces(&p);
    int protection=(p[0]=='r'?1:0)|(p[1]=='w'?2:0)|(p[2]=='x'?4:0);
    int shared=p[3]=='s';p+=4;share_spaces(&p);
    share_number(&p,16);share_spaces(&p);
    uint64_t major=share_number(&p,16);if(*p++!=':')return 0;
    uint64_t minor=share_number(&p,16);share_spaces(&p);
    uint64_t inode=share_number(&p,10);share_spaces(&p);
    *region=(struct share_region){low,high,inode,protection,shared,
        !major&&!minor&&!inode&&!*p};
    return 1;
}
struct share_procmap_query {
    uint64_t size,query_flags,query_addr;
    uint64_t vma_start,vma_end,vma_flags,vma_page_size,vma_offset,inode;
    uint32_t dev_major,dev_minor,vma_name_size,build_id_size;
    uint64_t vma_name_addr,build_id_addr;
};
_Static_assert(sizeof(struct share_procmap_query)==104,"Linux procmap_query ABI");
static atomic_int share_procmap_supported=1;
static int share_region_at(uint64_t address,struct share_region *region)
{
    long fd=__linux_syscall(SYS_OPENAT,-100,(long)"/proc/self/maps",0x80000,0,0,0);
    if(fd<0)return 0;
    if(atomic_load_explicit(&share_procmap_supported,memory_order_relaxed)){
        long rc;
        struct share_procmap_query q;
        do{
            q=(struct share_procmap_query){.size=sizeof(q),.query_addr=address};
            rc=__linux_syscall(16,fd,(long)0xc0686611UL,(long)&q,0,0,0);
        }while(rc==-4);
        if(rc==0){
            int anonymous=0,fallback=0;
            if(!q.dev_major&&!q.dev_minor&&!q.inode){
                char name_buf[256];
                long rc2;
                struct share_procmap_query q2;
                do{
                    q2=(struct share_procmap_query){
                        .size=sizeof(q2),
                        .query_addr=address,
                        .vma_name_size=(uint32_t)sizeof(name_buf),
                        .vma_name_addr=(uint64_t)(uintptr_t)name_buf,
                    };
                    rc2=__linux_syscall(16,fd,(long)0xc0686611UL,(long)&q2,0,0,0);
                }while(rc2==-4);
                if(rc2==0){
                    q=q2;
                    anonymous=(q2.vma_name_size==0);
                }else if(rc2==-36){
                    anonymous=0;
                }else if(rc2==-2||rc2==-3){
                    share_close(fd);return 0;
                }else{
                    fallback=1;
                }
            }
            if(!fallback){
                *region=(struct share_region){
                    q.vma_start,
                    q.vma_end,
                    q.inode,
                    (int)(q.vma_flags&7ULL),
                    (q.vma_flags&8ULL)!=0,
                    anonymous,
                };
                share_close(fd);return 1;
            }
        }else if(rc==-2||rc==-3){
            share_close(fd);return 0;
        }else if(rc==-25||rc==-95||rc==-38){
            atomic_store_explicit(&share_procmap_supported,0,memory_order_relaxed);
        }
    }
    char input[4096],line[1024];size_t used=0;int overflow=0,found=0;long got;
    while(!found&&(got=__linux_syscall(0,fd,(long)input,sizeof(input),0,0,0))>0){
        for(long i=0;i<got;i++){
            if(input[i]=='\n'){
                line[used]=0;
                if(!overflow&&share_parse(line,address,region)){found=1;break;}
                used=0;overflow=0;
            }else if(used<sizeof(line)-1)line[used++]=input[i];
            else overflow=1;
        }
    }
    share_close(fd);return found;
}
static atomic_int share_uffd_user_only=0;
static long share_uffd(void)
{
    /* No USER_MODE_ONLY first; fall back to UFFD_USER_MODE_ONLY (bit 0) in
     * rootless containers where vm.unprivileged_userfaultfd=0 denies -EPERM. */
    long fd;
    if(atomic_load_explicit(&share_uffd_user_only,memory_order_relaxed)){
        fd=__linux_syscall(323,0x80000|1,0,0,0,0,0);
    }else{
        fd=__linux_syscall(323,0x80000,0,0,0,0,0);
        if(fd==-1){
            atomic_store_explicit(&share_uffd_user_only,1,memory_order_relaxed);
            fd=__linux_syscall(323,0x80000|1,0,0,0,0,0);
        }
    }
    if(fd<0)return fd;
    struct share_api api={0xaa,SHARE_FEATURES,0};
    if(__linux_syscall(16,fd,0xc018aa3f,(long)&api,0,0,0)||
       (api.features&SHARE_FEATURES)!=SHARE_FEATURES){share_close(fd);return -95;}
    return fd;
}
static int share_protect(long fd,uint64_t address,uint64_t size)
{
    struct share_register reg={{address,size},2,0};
    struct share_wp wp={{address,size},1};
    return __linux_syscall(16,fd,0xc020aa00,(long)&reg,0,0,0)||
        !(reg.ioctls&(1ULL<<6))||
        __linux_syscall(16,fd,0xc018aa06,(long)&wp,0,0,0);
}
static int share_convert(uint64_t address,uint64_t size,long *keep_fd_out)
{
    if(keep_fd_out)*keep_fd_out=-1;
    struct share_region region;
    if(!share_region_at(address,&region)||region.shared||
       (region.anonymous?(region.protection!=3&&region.protection!=1):region.protection!=1)||
       size>UINT64_MAX-address||address+size>region.end)return K_NOT_SUPPORTED;
    for(int i=0;i<max_used_slot;i++){
        if(overlaps(address,size,&objects[i]))return K_NOT_SUPPORTED;
    }
    int slot=obj_alloc_slot();
    if(slot<0)return K_RESOURCE_SHORTAGE;
    long uffd=-1;
    if(region.anonymous){
        uffd=share_uffd();if(uffd<0)return K_NOT_SUPPORTED;
    }
    long fd=__linux_syscall(SYS_MEMFD_CREATE,(long)"xsim-private-export",MFD_CLOEXEC,0,0,0,0);
    long staging=-1;int result=K_RESOURCE_SHORTAGE;
    if(fd<0||__linux_syscall(SYS_FTRUNCATE,fd,(long)size,0,0,0,0))goto done;
    staging=__linux_syscall(SYS_MMAP,0,(long)size,3,MAP_SHARED,fd,0);
    if(share_error(staging)){staging=-1;goto done;}
    if(uffd>=0&&share_protect(uffd,address,size)){result=K_NOT_SUPPORTED;goto done;}
    if(!copy_memory((void *)(uintptr_t)staging,address,size,0)){result=K_INVALID_ADDRESS;goto done;}
    if(region.protection!=3&&__linux_syscall(SYS_MPROTECT,staging,(long)size,region.protection,0,0,0)){
        result=K_NOT_SUPPORTED;goto done;
    }
    if(__linux_syscall(25,staging,(long)size,(long)size,3,(long)address,0)!=(long)address)
        goto done;
    staging=-1;
    obj_set(slot,(struct object){address,size,(int)xsim_fast_pid(),0,
        (region.protection==3)?7:region.protection,0,1,region.protection,0});
    result=0;
    if(keep_fd_out){*keep_fd_out=fd;fd=-1;}
done:
    /* Closing UFFD removes WP and wakes blocked writers on the new pages.
     * Before successful mremap every failure leaves the original mapping. */
    share_close(uffd);share_close(fd);
    if(staging!=-1)__linux_syscall(SYS_MUNMAP,staging,(long)size,0,0,0,0);
    return result;
}
static void share_snapshots_finish(struct share_snapshot *snapshots,int count,int child)
{
    for(int i=0;i<count;i++){
        struct share_snapshot *s=&snapshots[i];
        if(child){
            if(__linux_syscall(25,(long)s->staging,(long)s->size,(long)s->size,3,(long)s->address,0)!=(long)s->address)
                __linux_syscall(231,127,0,0,0,0,0); /* no child continues with false SHARE inheritance */
        }else __linux_syscall(SYS_MUNMAP,(long)s->staging,(long)s->size,0,0,0,0);
        share_close(s->uffd);
    }
}
static int share_snapshots_prepare(struct share_snapshot *snapshots,int *count)
{
    *count=0;
    for(int i=0;i<max_used_slot;i++)if(objects[i].converted){
        struct object *o=&objects[i];struct share_region r;
        if(!share_region_at(o->address,&r)||!r.shared||r.address>o->address||
           r.end<o->address+o->size||!(r.protection&1))goto unsupported;
        long fd=share_uffd();if(fd<0)goto unsupported;
        if(share_protect(fd,o->address,o->size)){share_close(fd);goto unsupported;}
        long staging=__linux_syscall(SYS_MMAP,0,(long)o->size,3,0x22,-1,0);
        if(share_error(staging)){share_close(fd);goto unsupported;}
        struct share_snapshot *s=&snapshots[(*count)++];
        *s=(struct share_snapshot){o->address,o->size,(uint64_t)staging,(int)fd};
        if(!copy_memory((void *)(uintptr_t)staging,o->address,o->size,0)||
           __linux_syscall(SYS_MPROTECT,staging,(long)o->size,r.protection,0,0,0))goto unsupported;
    }
    return 0;
unsupported:
    share_snapshots_finish(snapshots,*count,0);*count=0;return -45;
}
#endif
