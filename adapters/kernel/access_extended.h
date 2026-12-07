/* XNU xnu-12377.1.9 vfs_syscalls.c:7001-7208. Backend returns Darwin errno. */
struct xsim_accessx_descriptor { uint32_t offset; int32_t flags; int32_t pad[2]; };
static long accessx_run(const void *entries,size_t size,int *results,uint32_t uid)
{
    (void)uid; /* XNU :6970 TODO; :7037 uses real credentials, not uap->uid. */
    if(size>16384)return -12;
    if(size<18)return -22;
    unsigned char buffer[16384];int output[100];
    if(AX_COPY(buffer,entries,size,0))return -14;
    buffer[size-1]=0;
    struct xsim_accessx_descriptor *d=(void *)buffer;
    size_t maximum=(size-2)/16,count=maximum;
    for(size_t i=0;i<count;i++) {
        size_t j=d[i].offset/16;
        if(j>maximum || (j && j<=i) || d[i].offset>=size || (!j && !i))return -22;
        if(j && j<count)count=j;
    }
    if(count>100)return -12;
    const char *path=0;
    for(size_t i=0;i<count;i++) {
        if(d[i].offset)path=(const char *)buffer+d[i].offset;
        int e=AX_CHECK(path,d[i].flags);
        if(e && e!=2 && e!=13 && e!=1 && e!=20 && e!=45)return -e;
        output[i]=e;
    }
    return AX_COPY(results,output,count*sizeof(int),1)?-14:0;
}
