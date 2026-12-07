#include "codesign.h"

enum { XSIM_EPERM = 1, XSIM_E2BIG = 7, XSIM_EINVAL = 22, XSIM_EBADEXEC = 85 };
enum { SUPERBLOB = 0xfade0cc0U, CODEDIRECTORY = 0xfade0c02U };

struct sha256 {
    uint32_t state[8];
    uint64_t bytes;
    unsigned used;
    uint8_t block[64];
};

static uint32_t be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | p[3];
}

static uint64_t be64(const uint8_t *p) {
    return ((uint64_t)be32(p) << 32) | be32(p + 4);
}

static uint32_t rotate(uint32_t x, unsigned n) {
    return (x >> n) | (x << (32 - n));
}

static void sha256_block(struct sha256 *s, const uint8_t *p) {
    static const uint32_t k[64] = {
        0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
        0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
        0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
        0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
        0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
        0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
        0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
        0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2,
    };
    uint32_t w[64];
    for (unsigned i = 0; i < 16; ++i) w[i] = be32(p + 4 * i);
    for (unsigned i = 16; i < 64; ++i) {
        uint32_t a = w[i - 15], b = w[i - 2];
        w[i] = w[i - 16] + (rotate(a, 7) ^ rotate(a, 18) ^ (a >> 3)) +
               w[i - 7] + (rotate(b, 17) ^ rotate(b, 19) ^ (b >> 10));
    }
    uint32_t a=s->state[0], b=s->state[1], c=s->state[2], d=s->state[3];
    uint32_t e=s->state[4], f=s->state[5], g=s->state[6], h=s->state[7];
    for (unsigned i = 0; i < 64; ++i) {
        uint32_t t1 = h + (rotate(e, 6) ^ rotate(e, 11) ^ rotate(e, 25)) +
                      ((e & f) ^ (~e & g)) + k[i] + w[i];
        uint32_t t2 = (rotate(a, 2) ^ rotate(a, 13) ^ rotate(a, 22)) +
                      ((a & b) ^ (a & c) ^ (b & c));
        h=g; g=f; f=e; e=d+t1; d=c; c=b; b=a; a=t1+t2;
    }
    s->state[0]+=a; s->state[1]+=b; s->state[2]+=c; s->state[3]+=d;
    s->state[4]+=e; s->state[5]+=f; s->state[6]+=g; s->state[7]+=h;
}

static void sha256_init(struct sha256 *s) {
    static const uint32_t initial[8] = {
        0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,
        0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19,
    };
    for (unsigned i=0; i<8; ++i) s->state[i]=initial[i];
    s->bytes=0; s->used=0;
}

/* SHA-1 is retained for older CodeDirectories accepted by XNU. */
static void small_block(struct sha256 *s, unsigned type) {
    if (type != 1) { sha256_block(s, s->block); return; }
    uint32_t w[80];
    for (unsigned i=0; i<16; ++i) w[i]=be32(s->block+4*i);
    for (unsigned i=16; i<80; ++i) w[i]=rotate(w[i-3]^w[i-8]^w[i-14]^w[i-16], 31);
    uint32_t a=s->state[0], b=s->state[1], c=s->state[2], d=s->state[3], e=s->state[4];
    for (unsigned i=0; i<80; ++i) {
        uint32_t f, k;
        if (i<20) { f=(b&c)|(~b&d); k=0x5a827999; }
        else if (i<40) { f=b^c^d; k=0x6ed9eba1; }
        else if (i<60) { f=(b&c)|(b&d)|(c&d); k=0x8f1bbcdc; }
        else { f=b^c^d; k=0xca62c1d6; }
        uint32_t t=rotate(a,27)+f+e+k+w[i];
        e=d; d=c; c=rotate(b,2); b=a; a=t;
    }
    s->state[0]+=a; s->state[1]+=b; s->state[2]+=c; s->state[3]+=d; s->state[4]+=e;
}

static void small_update(struct sha256 *s, const uint8_t *p, unsigned size, unsigned type) {
    s->bytes += size;
    if (type != 1) {
        if (s->used && s->used + size >= 64) {
            unsigned fill_n = 64 - s->used;
            for (unsigned i = 0; i < fill_n; ++i) s->block[s->used + i] = p[i];
            sha256_block(s, s->block);
            s->used = 0;
            p += fill_n;
            size -= fill_n;
        }
        while (size >= 64) {
            sha256_block(s, p);
            p += 64;
            size -= 64;
        }
    }
    while (size--) {
        s->block[s->used++] = *p++;
        if (s->used == 64) { small_block(s, type); s->used=0; }
    }
}

static void small_finish(struct sha256 *s, uint8_t *hash, unsigned type) {
    uint64_t bits = s->bytes * 8;
    s->block[s->used++] = 0x80;
    if (s->used > 56) {
        while (s->used < 64) s->block[s->used++] = 0;
        small_block(s, type); s->used = 0;
    }
    while (s->used < 56) s->block[s->used++] = 0;
    for (unsigned i=0; i<8; ++i) s->block[56+i] = bits >> (56-8*i);
    small_block(s, type);
    for (unsigned i=0; i<(type == 1 ? 20U : 32U); ++i) hash[i] = s->state[i/4] >> (24-8*(i%4));
}

struct sha384 {
    uint64_t state[8], bytes;
    unsigned used;
    uint8_t block[128];
};

static uint64_t rotate64(uint64_t x, unsigned n) {
    return (x >> n) | (x << (64 - n));
}

static void sha384_block(struct sha384 *s) {
    static const uint64_t k[80] = {
        0x428a2f98d728ae22ULL,0x7137449123ef65cdULL,0xb5c0fbcfec4d3b2fULL,0xe9b5dba58189dbbcULL,
        0x3956c25bf348b538ULL,0x59f111f1b605d019ULL,0x923f82a4af194f9bULL,0xab1c5ed5da6d8118ULL,
        0xd807aa98a3030242ULL,0x12835b0145706fbeULL,0x243185be4ee4b28cULL,0x550c7dc3d5ffb4e2ULL,
        0x72be5d74f27b896fULL,0x80deb1fe3b1696b1ULL,0x9bdc06a725c71235ULL,0xc19bf174cf692694ULL,
        0xe49b69c19ef14ad2ULL,0xefbe4786384f25e3ULL,0x0fc19dc68b8cd5b5ULL,0x240ca1cc77ac9c65ULL,
        0x2de92c6f592b0275ULL,0x4a7484aa6ea6e483ULL,0x5cb0a9dcbd41fbd4ULL,0x76f988da831153b5ULL,
        0x983e5152ee66dfabULL,0xa831c66d2db43210ULL,0xb00327c898fb213fULL,0xbf597fc7beef0ee4ULL,
        0xc6e00bf33da88fc2ULL,0xd5a79147930aa725ULL,0x06ca6351e003826fULL,0x142929670a0e6e70ULL,
        0x27b70a8546d22ffcULL,0x2e1b21385c26c926ULL,0x4d2c6dfc5ac42aedULL,0x53380d139d95b3dfULL,
        0x650a73548baf63deULL,0x766a0abb3c77b2a8ULL,0x81c2c92e47edaee6ULL,0x92722c851482353bULL,
        0xa2bfe8a14cf10364ULL,0xa81a664bbc423001ULL,0xc24b8b70d0f89791ULL,0xc76c51a30654be30ULL,
        0xd192e819d6ef5218ULL,0xd69906245565a910ULL,0xf40e35855771202aULL,0x106aa07032bbd1b8ULL,
        0x19a4c116b8d2d0c8ULL,0x1e376c085141ab53ULL,0x2748774cdf8eeb99ULL,0x34b0bcb5e19b48a8ULL,
        0x391c0cb3c5c95a63ULL,0x4ed8aa4ae3418acbULL,0x5b9cca4f7763e373ULL,0x682e6ff3d6b2b8a3ULL,
        0x748f82ee5defb2fcULL,0x78a5636f43172f60ULL,0x84c87814a1f0ab72ULL,0x8cc702081a6439ecULL,
        0x90befffa23631e28ULL,0xa4506cebde82bde9ULL,0xbef9a3f7b2c67915ULL,0xc67178f2e372532bULL,
        0xca273eceea26619cULL,0xd186b8c721c0c207ULL,0xeada7dd6cde0eb1eULL,0xf57d4f7fee6ed178ULL,
        0x06f067aa72176fbaULL,0x0a637dc5a2c898a6ULL,0x113f9804bef90daeULL,0x1b710b35131c471bULL,
        0x28db77f523047d84ULL,0x32caab7b40c72493ULL,0x3c9ebe0a15c9bebcULL,0x431d67c49c100d4cULL,
        0x4cc5d4becb3e42b6ULL,0x597f299cfc657e2aULL,0x5fcb6fab3ad6faecULL,0x6c44198c4a475817ULL,
    };
    uint64_t w[80];
    for (unsigned i=0; i<16; ++i) w[i]=be64(s->block+8*i);
    for (unsigned i=16; i<80; ++i) {
        uint64_t a=w[i-15], b=w[i-2];
        w[i]=w[i-16]+(rotate64(a,1)^rotate64(a,8)^(a>>7))+w[i-7]+
             (rotate64(b,19)^rotate64(b,61)^(b>>6));
    }
    uint64_t a=s->state[0], b=s->state[1], c=s->state[2], d=s->state[3];
    uint64_t e=s->state[4], f=s->state[5], g=s->state[6], h=s->state[7];
    for (unsigned i=0; i<80; ++i) {
        uint64_t t1=h+(rotate64(e,14)^rotate64(e,18)^rotate64(e,41))+
                    ((e&f)^(~e&g))+k[i]+w[i];
        uint64_t t2=(rotate64(a,28)^rotate64(a,34)^rotate64(a,39))+
                    ((a&b)^(a&c)^(b&c));
        h=g; g=f; f=e; e=d+t1; d=c; c=b; b=a; a=t1+t2;
    }
    s->state[0]+=a; s->state[1]+=b; s->state[2]+=c; s->state[3]+=d;
    s->state[4]+=e; s->state[5]+=f; s->state[6]+=g; s->state[7]+=h;
}

struct digest {
    unsigned type;
    union { struct sha256 small; struct sha384 large; } state;
};

static void digest_init(struct digest *d, unsigned type) {
    d->type=type;
    if (type==4) {
        static const uint64_t initial[8]={
            0xcbbb9d5dc1059ed8ULL,0x629a292a367cd507ULL,0x9159015a3070dd17ULL,0x152fecd8f70e5939ULL,
            0x67332667ffc00b31ULL,0x8eb44a8768581511ULL,0xdb0c2e0d64f98fa7ULL,0x47b5481dbefa4fa4ULL,
        };
        for (unsigned i=0; i<8; ++i) d->state.large.state[i]=initial[i];
        d->state.large.bytes=0; d->state.large.used=0;
    } else {
        sha256_init(&d->state.small);
        if (type==1) {
            static const uint32_t initial[5]={0x67452301,0xefcdab89,0x98badcfe,0x10325476,0xc3d2e1f0};
            for (unsigned i=0; i<5; ++i) d->state.small.state[i]=initial[i];
        }
    }
}

static void digest_update(struct digest *d, const uint8_t *p, unsigned size) {
    if (d->type!=4) { small_update(&d->state.small,p,size,d->type); return; }
    struct sha384 *s=&d->state.large;
    s->bytes+=size;
    while (size--) {
        s->block[s->used++]=*p++;
        if (s->used==128) { sha384_block(s); s->used=0; }
    }
}

static void digest_finish(struct digest *d, uint8_t *hash) {
    if (d->type!=4) { small_finish(&d->state.small,hash,d->type); return; }
    struct sha384 *s=&d->state.large;
    uint64_t bits=s->bytes*8;
    s->block[s->used++]=0x80;
    if (s->used>112) {
        while (s->used<128) s->block[s->used++]=0;
        sha384_block(s); s->used=0;
    }
    /* Signatures are capped at 40 MiB: the high length word is zero. */
    while (s->used<120) s->block[s->used++]=0;
    for (unsigned i=0; i<8; ++i) s->block[120+i]=bits>>(56-8*i);
    sha384_block(s);
    for (unsigned i=0; i<48; ++i) hash[i]=s->state[i/8]>>(56-8*(i%8));
}

/* A bounded view of the signature, never of the signed code pages. On x86_64,
 * kern_descrip.c reads fs_blob_size bytes and zero-fills any EOF residual.
 * Scan the entire blob before parsing, preserving that read-error precedence.
 */
struct blob_reader {
    xsim_read_at read_at;
    void *context;
    uint64_t base;
    uint32_t size, eof, offset, used;
    uint8_t bytes[65536];
};

static long fill(struct blob_reader *r, uint32_t offset) {
    unsigned size=r->size-offset;
    if (size>sizeof(r->bytes)) size=sizeof(r->bytes);
    r->offset=offset; r->used=0;
    while (r->used<size && offset+r->used<r->eof) {
        unsigned request=size-r->used;
        if (request>r->eof-offset-r->used) request=r->eof-offset-r->used;
        long n=r->read_at(r->context,r->bytes+r->used,(int)request,
                          (int64_t)(r->base+offset+r->used));
        if (n<0) return n;
        if ((unsigned long)n>request) return -XSIM_EINVAL;
        if (n==0) { r->eof=offset+r->used; break; }
        r->used+=(unsigned)n;
    }
    while (r->used<size) r->bytes[r->used++]=0;
    return 0;
}

static long ensure_window(struct blob_reader *r, uint32_t offset, unsigned *avail) {
    if (offset<r->offset || offset-r->offset>=r->used) {
        long error=fill(r,offset);
        if (error) return error;
    }
    unsigned at=offset-r->offset;
    *avail=r->used-at;
    return 0;
}

static long read_blob(struct blob_reader *r, uint32_t offset, void *out, unsigned size) {
    if (offset>r->size || size>r->size-offset) return -XSIM_EBADEXEC;
    uint8_t *p=out;
    while (size) {
        unsigned n=0;
        long error=ensure_window(r,offset,&n);
        if (error) return error;
        if (n>size) n=size;
        const uint8_t *src=r->bytes+(offset-r->offset);
        for (unsigned i=0; i<n; ++i) p[i]=src[i];
        p+=n; offset+=n; size-=n;
    }
    return 0;
}

static long terminated(struct blob_reader *r, uint32_t start, uint32_t length) {
    if (start>r->size || length>r->size-start) return -XSIM_EBADEXEC;
    while (length) {
        unsigned n=0;
        long error=ensure_window(r,start,&n);
        if (error) return error;
        if (n>length) n=length;
        const uint8_t *p=r->bytes+(start-r->offset);
        for (unsigned i=0; i<n; ++i) if (!p[i]) return 0;
        start+=n; length-=n;
    }
    return -XSIM_EBADEXEC;
}

struct directory {
    uint32_t offset, length, hash_offset, special_slots, limit;
    unsigned type, hash_size, page_shift, rank;
};

static long validate_directory(struct blob_reader *r, uint32_t offset,
                                uint32_t length, struct directory *cd) {
    /* sizeof(CS_CodeDirectory) is 112 on x86_64 (four tail-padding bytes),
     * even for older versions; the last defined field ends at byte 108. */
    uint8_t h[108];
    if (length<112) return -XSIM_EBADEXEC;
    long error=read_blob(r,offset,h,sizeof(h));
    if (error) return error;
    unsigned type=h[37], size=type==1||type==3?20:type==2?32:type==4?48:0;
    uint32_t hash_offset=be32(h+16), special=be32(h+24), slots=be32(h+28);
    if (be32(h)!=CODEDIRECTORY || h[39]!=12 || !size || h[36]!=size ||
        hash_offset>length || special>hash_offset/size || slots>(length-hash_offset)/size)
        return -XSIM_EBADEXEC;
    uint32_t version=be32(h+8), scatter=be32(h+44);
    if (version>=0x20100 && scatter) {
        if (scatter>length) return -XSIM_EBADEXEC;
        uint32_t pages=0;
        for (;;) {
            uint8_t item[24];
            if (length-scatter<sizeof(item)) return -XSIM_EBADEXEC;
            error=read_blob(r,offset+scatter,item,sizeof(item));
            if (error) return error;
            uint32_t count=be32(item);
            if (!count) break;
            if (count>UINT32_MAX-pages) return -XSIM_EBADEXEC;
            pages+=count; scatter+=sizeof(item);
        }
    }
    uint32_t ident=be32(h+20), team=be32(h+48);
    if (ident>length) return -XSIM_EBADEXEC;
    if (ident && (error=terminated(r,offset+ident,length-ident))) return error;
    if (version>=0x20200 && team) {
        if (team>length) return -XSIM_EBADEXEC;
        if ((error=terminated(r,offset+team,length-team))) return error;
    }
    if (version>=0x20600 && h[96]) {
        uint32_t start=be32(h+100), size=be32(h+104);
        if (start>length || size>length-start) return -XSIM_EBADEXEC;
    }
    *cd=(struct directory){offset,length,hash_offset,special,be32(h+32),
                           type,size,h[39],type==1?1:type==3?2:type==2?3:4};
    return 0;
}

static long hash_blob(struct blob_reader *r, uint32_t offset, uint32_t length,
                       unsigned type, uint8_t hash[48]) {
    if (offset>r->size || length>r->size-offset) return -XSIM_EBADEXEC;
    struct digest digest;
    digest_init(&digest,type);
    while (length) {
        unsigned n=0;
        long error=ensure_window(r,offset,&n);
        if (error) return error;
        if (n>length) n=length;
        digest_update(&digest,r->bytes+(offset-r->offset),n);
        offset+=n; length-=n;
    }
    digest_finish(&digest,hash);
    return 0;
}

static long validate_blob(struct blob_reader *r, struct xsim_signature_info *info) {
    uint8_t h[12];
    if (r->size<8) return -XSIM_EBADEXEC;
    long error=read_blob(r,0,h,8);
    if (error) return error;
    uint32_t magic=be32(h), length=be32(h+4), count=0;
    if (length>r->size) return -XSIM_EBADEXEC;
    struct directory best={0};
    /* Slots 5/7 are entitlements, 8..11 are signed launch/library constraints. */
    uint32_t special_offset[7]={0}, special_length[7]={0};
    unsigned seen=0;
    if (magic==CODEDIRECTORY) {
        error=validate_directory(r,0,length,&best);
        if (error) return error;
    } else if (magic==SUPERBLOB) {
        if (length<12) return -XSIM_EBADEXEC;
        error=read_blob(r,8,h,4);
        if (error) return error;
        count=be32(h);
        if (count>(length-12)/8) return -XSIM_EBADEXEC;
        for (uint32_t i=0; i<count; ++i) {
            error=read_blob(r,12+i*8,h,8);
            if (error) return error;
            uint32_t type=be32(h), offset=be32(h+4);
            if (offset>length || length-offset<8) return -XSIM_EBADEXEC;
            error=read_blob(r,offset,h,8);
            if (error) return error;
            uint32_t sub_magic=be32(h), size=be32(h+4);
            if (size>length-offset) return -XSIM_EBADEXEC;
            if (type==0 || (type>=0x1000 && type<0x1005)) {
                struct directory cd;
                error=validate_directory(r,offset,size,&cd);
                if (error) return error;
                if (!best.rank || cd.rank>best.rank) best=cd;
                else if (cd.rank==best.rank) return -XSIM_EBADEXEC;
            } else if (type==5 || (type>=7 && type<=11)) {
                unsigned bit=1U<<(type-5);
                uint32_t wanted=type==5?0xfade7171U:type==7?0xfade7172U:0xfade8181U;
                if (sub_magic!=wanted || (seen&bit)) return -XSIM_EBADEXEC;
                seen|=bit; special_offset[type-5]=offset; special_length[type-5]=size;
            }
        }
        if (!best.rank) return -XSIM_EBADEXEC;
    } else return -XSIM_EBADEXEC;

    uint8_t hash[48], expected[48];
    error=hash_blob(r,best.offset,best.length,best.type,hash);
    if (error) return error;
    for (unsigned i=0; i<20; ++i) info->cdhash[i]=hash[i];
    /* ubc_subr.c:4445 validates slots 8..11 here. Slots 5/7 are checked
     * through the separate AMFI/entitlement interfaces, outside this stage. */
    for (unsigned slot=8; slot<=11; ++slot) {
        unsigned present=seen&(1U<<(slot-5));
        if (best.special_slots<slot) {
            if (present) return -XSIM_EPERM;
            continue;
        }
        error=read_blob(r,best.offset+best.hash_offset-slot*best.hash_size,
                         expected,best.hash_size);
        if (error) return error;
        for (unsigned i=0; i<best.hash_size; ++i) hash[i]=0;
        if (present) {
            error=hash_blob(r,special_offset[slot-5],special_length[slot-5],best.type,hash);
            if (error) return error;
        }
        unsigned different=0;
        for (unsigned i=0; i<best.hash_size; ++i) different|=hash[i]^expected[i];
        if (different) return -XSIM_EPERM;
    }
    uint64_t mask=((uint64_t)1<<best.page_shift)-1;
    info->end_offset=((uint64_t)best.limit+mask)&~mask;
    info->hash_type=(uint8_t)best.type;
    return 0;
}

long xsim_validate_file_signature(xsim_read_at read_at, void *context,
                                  const struct xsim_file_signature *sig,
                                  struct xsim_signature_info *info) {
    if (!read_at || !sig || !info) return -XSIM_EINVAL;
    if (sig->blob_size>40U*1024*1024) return -XSIM_E2BIG;
    if (sig->file_start<0 || sig->blob_start>INT64_MAX-(uint64_t)sig->file_start ||
        sig->blob_size>INT64_MAX-((uint64_t)sig->file_start+sig->blob_start))
        return -XSIM_EINVAL;
    /* Do not initialize unused cache bytes: a large aggregate initializer
     * emits an external memset in the freestanding dyld payload. fill()
     * initializes every byte before read_blob() can consume it. */
    struct blob_reader r;
    r.read_at=read_at; r.context=context;
    r.base=(uint64_t)sig->file_start+sig->blob_start;
    r.size=(uint32_t)sig->blob_size; r.eof=r.size;
    r.offset=0; r.used=0;
    for (uint32_t offset=0; offset<r.size;) {
        long error=fill(&r,offset);
        if (error) return error;
        offset+=r.used;
        if (offset>=r.eof) break;
    }
    struct xsim_signature_info result={0};
    long error=validate_blob(&r,&result);
    if (!error) *info=result;
    return error;
}
long xsim_register_file_signature(xsim_read_at read_at, void *context,
                                  struct xsim_file_signature *sig) {
    struct xsim_signature_info info;
    long error=xsim_validate_file_signature(read_at,context,sig,&info);
    if (!error) sig->file_start=(int64_t)info.end_offset;
    return error;
}
