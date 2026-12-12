#ifndef XSIM_IOSURFACE_OSSERIALIZE_H
#define XSIM_IOSURFACE_OSSERIALIZE_H
/* Clean-room OSSerializeBinary v1 (0x000000d3) codec for IOSurface.Remote.
 * Handles Apple iOS 26.5 IOKit Float32 (kOSSerializeNumber|31 -> 8B double)
 * and Float64 (kOSSerializeNumber|63 -> 8B double) tokens that Darling's
 * IOKitUser decoder mis-decoded as SInt64 integers. */

#include <stddef.h>
#include <stdint.h>

#define XSIM_OSSER_SIG 0x000000d3u
#define XSIM_OSSER_DICT 0x01000000u
#define XSIM_OSSER_ARRAY 0x02000000u
#define XSIM_OSSER_SET 0x03000000u
#define XSIM_OSSER_NUMBER 0x04000000u
#define XSIM_OSSER_SYMBOL 0x08000000u
#define XSIM_OSSER_STRING 0x09000000u
#define XSIM_OSSER_DATA 0x0a000000u
#define XSIM_OSSER_BOOL 0x0b000000u
#define XSIM_OSSER_OBJECT 0x0c000000u
#define XSIM_OSSER_TYPE_MASK 0x7f000000u
#define XSIM_OSSER_DATA_MASK 0x00ffffffu
#define XSIM_OSSER_END_COLLECTION 0x80000000u

#define XSIM_OSSER_FLOAT32_LEN 31u
#define XSIM_OSSER_FLOAT64_LEN 63u
#define XSIM_OSSER_MAX_OBJECTS 8192u
#define XSIM_OSSER_MAX_DEPTH 64u
#define XSIM_OSSER_MAX_BYTES (1024u * 1024u)

enum xsim_osser_number_kind {
    XSIM_OSSER_NUM_SINT32 = 0,
    XSIM_OSSER_NUM_SINT64 = 1,
    XSIM_OSSER_NUM_FLOAT32 = 2,
    XSIM_OSSER_NUM_FLOAT64 = 3
};

static inline uint32_t xsim_osser_read_u32(const unsigned char *p)
{
    uint32_t v = 0;
    __builtin_memcpy(&v, p, sizeof(v));
    return v;
}

static inline double xsim_osser_read_f64(const unsigned char *p)
{
    double d = 0.0;
    __builtin_memcpy(&d, p, sizeof(d));
    return d;
}

static inline int xsim_osser_has_binary_sig(const void *buf, size_t len)
{
    if (!buf || len < 4u) return 0;
    return xsim_osser_read_u32((const unsigned char *)buf) == XSIM_OSSER_SIG;
}

static inline enum xsim_osser_number_kind xsim_osser_number_kind(uint32_t len)
{
    if (len == XSIM_OSSER_FLOAT32_LEN) return XSIM_OSSER_NUM_FLOAT32;
    if (len == XSIM_OSSER_FLOAT64_LEN) return XSIM_OSSER_NUM_FLOAT64;
    if (len <= 32u) return XSIM_OSSER_NUM_SINT32;
    return XSIM_OSSER_NUM_SINT64;
}

static inline uint32_t xsim_osser_encode_number_word(enum xsim_osser_number_kind kind, uint32_t int_bits)
{
    if (kind == XSIM_OSSER_NUM_FLOAT32) return XSIM_OSSER_NUMBER | XSIM_OSSER_FLOAT32_LEN;
    if (kind == XSIM_OSSER_NUM_FLOAT64) return XSIM_OSSER_NUMBER | XSIM_OSSER_FLOAT64_LEN;
    uint32_t bits = (kind == XSIM_OSSER_NUM_SINT32)
        ? ((int_bits && int_bits <= 32u) ? int_bits : 32u)
        : ((int_bits > 32u && int_bits <= 64u) ? int_bits : 64u);
    return XSIM_OSSER_NUMBER | bits;
}

struct xsim_osser_buf {
    unsigned char *data;
    size_t len;
    size_t cap;
    int err;
};

static inline void xsim_osser_buf_reserve(struct xsim_osser_buf *b, size_t extra,
                                          void *(*alloc_fn)(size_t),
                                          void *(*realloc_fn)(void *, size_t))
{
    if (b->err || extra > XSIM_OSSER_MAX_BYTES || b->len > XSIM_OSSER_MAX_BYTES - extra) {
        b->err = 1;
        return;
    }
    size_t need = b->len + extra;
    if (need <= b->cap) return;
    size_t ncap = b->cap ? b->cap : 256u;
    while (ncap < need) ncap *= 2u;
    unsigned char *next = b->data ? (unsigned char *)realloc_fn(b->data, ncap)
                                  : (unsigned char *)alloc_fn(ncap);
    if (!next) {
        b->err = 1;
        return;
    }
    b->data = next;
    b->cap = ncap;
}

static inline void xsim_osser_buf_word(struct xsim_osser_buf *b, uint32_t word,
                                       void *(*alloc_fn)(size_t),
                                       void *(*realloc_fn)(void *, size_t))
{
    xsim_osser_buf_reserve(b, 4u, alloc_fn, realloc_fn);
    if (b->err) return;
    __builtin_memcpy(b->data + b->len, &word, 4u);
    b->len += 4u;
}

static inline void xsim_osser_buf_bytes_padded(struct xsim_osser_buf *b, const void *src, size_t n,
                                               void *(*alloc_fn)(size_t),
                                               void *(*realloc_fn)(void *, size_t))
{
    size_t padded = (n + 3u) & ~((size_t)3u);
    xsim_osser_buf_reserve(b, padded, alloc_fn, realloc_fn);
    if (b->err) return;
    if (padded) __builtin_memset(b->data + b->len, 0, padded);
    if (n && src) __builtin_memcpy(b->data + b->len, src, n);
    b->len += padded;
}

static inline void xsim_osser_buf_f64(struct xsim_osser_buf *b, double v,
                                      void *(*alloc_fn)(size_t),
                                      void *(*realloc_fn)(void *, size_t))
{
    xsim_osser_buf_bytes_padded(b, &v, sizeof(v), alloc_fn, realloc_fn);
}

static inline void xsim_osser_buf_i64(struct xsim_osser_buf *b, int64_t v,
                                      void *(*alloc_fn)(size_t),
                                      void *(*realloc_fn)(void *, size_t))
{
    xsim_osser_buf_bytes_padded(b, &v, sizeof(v), alloc_fn, realloc_fn);
}

#ifndef XSIM_OSSERIALIZE_NO_CF

extern void *malloc(size_t);
extern void *calloc(size_t, size_t);
extern void *realloc(void *, size_t);
extern void free(void *);
extern const void *CFRetain(const void *);
extern void CFRelease(const void *);
extern unsigned long CFGetTypeID(const void *);
extern unsigned long CFBooleanGetTypeID(void);
extern unsigned char CFBooleanGetValue(const void *);
extern unsigned long CFNumberGetTypeID(void);
extern long CFNumberGetType(const void *);
extern unsigned char CFNumberGetValue(const void *, long, void *);
extern const void *CFNumberCreate(const void *, long, const void *);
extern unsigned long CFStringGetTypeID(void);
extern long CFStringGetLength(const void *);
extern long CFStringGetMaximumSizeForEncoding(long, uint32_t);
extern unsigned char CFStringGetCString(const void *, char *, long, uint32_t);
extern const void *CFStringCreateWithBytes(const void *, const unsigned char *, long, uint32_t, unsigned char);
extern unsigned long CFDataGetTypeID(void);
extern const unsigned char *CFDataGetBytePtr(const void *);
extern long CFDataGetLength(const void *);
extern const void *CFDataCreate(const void *, const unsigned char *, long);
extern unsigned long CFArrayGetTypeID(void);
extern void *CFArrayCreateMutable(const void *, long, const void *);
extern long CFArrayGetCount(const void *);
extern const void *CFArrayGetValueAtIndex(const void *, long);
extern void CFArrayAppendValue(void *, const void *);
extern unsigned long CFDictionaryGetTypeID(void);
extern void *CFDictionaryCreateMutable(const void *, long, const void *, const void *);
extern long CFDictionaryGetCount(const void *);
extern void CFDictionaryGetKeysAndValues(const void *, const void **, const void **);
extern void CFDictionarySetValue(void *, const void *, const void *);
extern unsigned long CFSetGetTypeID(void);
extern void *CFSetCreateMutable(const void *, long, const void *);
extern long CFSetGetCount(const void *);
extern void CFSetGetValues(const void *, const void **);
extern void CFSetAddValue(void *, const void *);

extern const void *kCFBooleanTrue;
extern const void *kCFBooleanFalse;
extern const unsigned char kCFTypeArrayCallBacks;
extern const unsigned char kCFTypeSetCallBacks;
extern const unsigned char kCFTypeDictionaryKeyCallBacks;
extern const unsigned char kCFTypeDictionaryValueCallBacks;

#define XSIM_CF_STRING_UTF8 0x08000100u
#define XSIM_CF_NUMBER_SINT32 3L
#define XSIM_CF_NUMBER_SINT64 4L
#define XSIM_CF_NUMBER_FLOAT32 5L
#define XSIM_CF_NUMBER_FLOAT64 6L
#define XSIM_CF_NUMBER_LONGLONG 11L

struct xsim_osser_dec {
    const unsigned char *buf;
    size_t len;
    size_t pos;
    const void **objs;
    uint32_t obj_count;
    uint32_t obj_cap;
    const void *stack[XSIM_OSSER_MAX_DEPTH];
    uint32_t depth;
    const void *result;
    const void *parent;
    const void *sym;
    uint32_t container_kind; /* 0 = none, 1 = dict, 2 = array, 3 = set */
};

static inline int xsim_osser_dec_track(struct xsim_osser_dec *d, const void *obj)
{
    if (d->obj_count >= XSIM_OSSER_MAX_OBJECTS) return 0;
    if (d->obj_count >= d->obj_cap) {
        uint32_t ncap = d->obj_cap ? d->obj_cap * 2u : 64u;
        if (ncap > XSIM_OSSER_MAX_OBJECTS) ncap = XSIM_OSSER_MAX_OBJECTS;
        const void **next = d->objs ? (const void **)realloc(d->objs, (size_t)ncap * sizeof(*next))
                                    : (const void **)calloc(ncap, sizeof(*next));
        if (!next) return 0;
        d->objs = next;
        d->obj_cap = ncap;
    }
    d->objs[d->obj_count++] = obj;
    return 1;
}

static inline uint32_t xsim_osser_cf_container_kind(const void *obj)
{
    if (!obj) return 0u;
    unsigned long tid = CFGetTypeID(obj);
    if (tid == CFDictionaryGetTypeID()) return 1u;
    if (tid == CFArrayGetTypeID()) return 2u;
    if (tid == CFSetGetTypeID()) return 3u;
    return 0u;
}

static inline const void *xsim_osser_dec_number(struct xsim_osser_dec *d, uint32_t len)
{
    if (d->len - d->pos < 8u) return 0;
    const unsigned char *p = d->buf + d->pos;
    d->pos += 8u;
    enum xsim_osser_number_kind kind = xsim_osser_number_kind(len);
    if (kind == XSIM_OSSER_NUM_FLOAT64) {
        double val = xsim_osser_read_f64(p);
        return CFNumberCreate(0, XSIM_CF_NUMBER_FLOAT64, &val);
    }
    if (kind == XSIM_OSSER_NUM_FLOAT32) {
        float val = (float)xsim_osser_read_f64(p);
        return CFNumberCreate(0, XSIM_CF_NUMBER_FLOAT32, &val);
    }
    if (kind == XSIM_OSSER_NUM_SINT32) {
        int32_t val = (int32_t)xsim_osser_read_u32(p);
        return CFNumberCreate(0, XSIM_CF_NUMBER_SINT32, &val);
    }
    int64_t val = 0;
    __builtin_memcpy(&val, p, sizeof(val));
    return CFNumberCreate(0, XSIM_CF_NUMBER_SINT64, &val);
}

static inline const void *xsim_osser_dec_string(struct xsim_osser_dec *d, uint32_t len, int is_sym)
{
    if (is_sym && !len) return 0;
    uint32_t str_len = is_sym ? (len - 1u) : len;
    size_t padded = (((size_t)len + 3u) >> 2) * 4u;
    if (d->len - d->pos < padded) return 0;
    const unsigned char *p = d->buf + d->pos;
    d->pos += padded;
    if (is_sym && p[str_len] != 0) return 0;
    const void *s = CFStringCreateWithBytes(0, p, (long)str_len, XSIM_CF_STRING_UTF8, 0);
    if (!s) s = CFStringCreateWithBytes(0, p, (long)str_len, 0u, 0); /* MacRoman fallback */
    return s;
}

static inline const void *xsim_osser_dec_token(struct xsim_osser_dec *d, uint32_t key,
                                                int *is_ref_out, uint32_t *new_kind_out)
{
    uint32_t type = key & XSIM_OSSER_TYPE_MASK;
    uint32_t len = key & XSIM_OSSER_DATA_MASK;
    *is_ref_out = 0;
    *new_kind_out = 0;
    if (type == XSIM_OSSER_DICT) {
        *new_kind_out = len ? 1u : 0u;
        return CFDictionaryCreateMutable(0, (long)len, &kCFTypeDictionaryKeyCallBacks,
                                         &kCFTypeDictionaryValueCallBacks);
    }
    if (type == XSIM_OSSER_ARRAY) {
        *new_kind_out = len ? 2u : 0u;
        return CFArrayCreateMutable(0, (long)len, &kCFTypeArrayCallBacks);
    }
    if (type == XSIM_OSSER_SET) {
        *new_kind_out = len ? 3u : 0u;
        return CFSetCreateMutable(0, (long)len, &kCFTypeSetCallBacks);
    }
    if (type == XSIM_OSSER_OBJECT) {
        if (len >= d->obj_count) return 0;
        *is_ref_out = 1;
        return d->objs[len];
    }
    if (type == XSIM_OSSER_NUMBER) return xsim_osser_dec_number(d, len);
    if (type == XSIM_OSSER_SYMBOL || type == XSIM_OSSER_STRING)
        return xsim_osser_dec_string(d, len, type == XSIM_OSSER_SYMBOL);
    if (type == XSIM_OSSER_DATA) {
        size_t padded = (((size_t)len + 3u) >> 2) * 4u;
        if (d->len - d->pos < padded) return 0;
        const void *out = CFDataCreate(0, d->buf + d->pos, (long)len);
        d->pos += padded;
        return out;
    }
    if (type == XSIM_OSSER_BOOL) return CFRetain(len ? kCFBooleanTrue : kCFBooleanFalse);
    return 0;
}

static inline int xsim_osser_dec_attach(struct xsim_osser_dec *d, const void *obj)
{
    if (d->container_kind == 1u) {
        if (d->sym) {
            if (obj != d->parent) CFDictionarySetValue((void *)d->parent, d->sym, obj);
            d->sym = 0;
            return 1;
        }
        if (CFGetTypeID(obj) != CFStringGetTypeID()) return 0;
        d->sym = obj;
        return 1;
    }
    if (d->container_kind == 2u) { CFArrayAppendValue((void *)d->parent, obj); return 1; }
    if (d->container_kind == 3u) { CFSetAddValue((void *)d->parent, obj); return 1; }
    if (d->result) return 0;
    d->result = obj;
    return 1;
}

static inline const void *xsim_osserialize_unserialize_cf(const void *buf, size_t len)
{
    if (!xsim_osser_has_binary_sig(buf, len) || len > XSIM_OSSER_MAX_BYTES) return 0;
    struct xsim_osser_dec d = {(const unsigned char *)buf, len, 4u, 0, 0, 0, {0}, 0, 0, 0, 0, 0};
    int finished = 0;
    int ok = 1;
    while (ok && d.len - d.pos >= 4u) {
        uint32_t key = xsim_osser_read_u32(d.buf + d.pos);
        d.pos += 4u;
        int end = (key & XSIM_OSSER_END_COLLECTION) != 0u;
        int is_ref = 0;
        uint32_t new_kind = 0;
        const void *obj = xsim_osser_dec_token(&d, key, &is_ref, &new_kind);
        if (!obj || (!is_ref && !xsim_osser_dec_track(&d, obj))) {
            if (obj && !is_ref) CFRelease(obj);
            ok = 0;
            break;
        }
        if (!xsim_osser_dec_attach(&d, obj)) { ok = 0; break; }
        if (new_kind) {
            if (!end) {
                if (d.depth + 1u >= XSIM_OSSER_MAX_DEPTH) { ok = 0; break; }
                d.stack[++d.depth] = d.parent;
            }
            d.parent = obj;
            d.container_kind = new_kind;
            end = 0;
        }
        if (end) {
            if (d.sym) { ok = 0; break; }
            if (!d.depth) { finished = 1; break; }
            d.parent = d.stack[d.depth--];
            d.container_kind = d.parent ? xsim_osser_cf_container_kind(d.parent) : 0u;
            if (d.parent && !d.container_kind) { ok = 0; break; }
        }
    }
    const void *ret = (ok && finished && d.result && !d.sym && d.depth == 0) ? CFRetain(d.result) : 0;
    for (uint32_t i = 0; i < d.obj_count; ++i) CFRelease(d.objs[i]);
    free(d.objs);
    return ret;
}

static inline int xsim_osser_enc_number(struct xsim_osser_buf *b, const void *obj, uint32_t end_bit)
{
    long ntype = CFNumberGetType(obj);
    if (ntype == XSIM_CF_NUMBER_FLOAT32 || ntype == 12L ||
        ntype == XSIM_CF_NUMBER_FLOAT64 || ntype == 13L || ntype == 16L) {
        double val = 0.0;
        if (!CFNumberGetValue(obj, XSIM_CF_NUMBER_FLOAT64, &val)) return 0;
        int f32 = (ntype == XSIM_CF_NUMBER_FLOAT32 || ntype == 12L);
        if (f32) val = (double)(float)val;
        uint32_t word = xsim_osser_encode_number_word(f32 ? XSIM_OSSER_NUM_FLOAT32 : XSIM_OSSER_NUM_FLOAT64, 0u);
        xsim_osser_buf_word(b, word | end_bit, malloc, realloc);
        xsim_osser_buf_f64(b, val, malloc, realloc);
        return !b->err;
    }
    int64_t ival = 0;
    if (!CFNumberGetValue(obj, XSIM_CF_NUMBER_LONGLONG, &ival)) return 0;
    uint32_t bits = 64u;
    if (ntype == 1L || ntype == 7L) bits = 8u;
    else if (ntype == 2L || ntype == 8L) bits = 16u;
    else if (ntype == XSIM_CF_NUMBER_SINT32 || ntype == 9L) bits = 32u;
    enum xsim_osser_number_kind kind = bits <= 32u ? XSIM_OSSER_NUM_SINT32 : XSIM_OSSER_NUM_SINT64;
    xsim_osser_buf_word(b, xsim_osser_encode_number_word(kind, bits) | end_bit, malloc, realloc);
    xsim_osser_buf_i64(b, ival, malloc, realloc);
    return !b->err;
}

static inline int xsim_osser_enc_string(struct xsim_osser_buf *b, const void *obj, int as_sym, uint32_t end_bit)
{
    long utf16_len = CFStringGetLength(obj);
    long max_bytes = CFStringGetMaximumSizeForEncoding(utf16_len, XSIM_CF_STRING_UTF8) + 1L;
    if (max_bytes <= 0 || max_bytes > 65536L) return 0;
    char *tmp = (char *)malloc((size_t)max_bytes);
    if (!tmp) return 0;
    unsigned char ok = CFStringGetCString(obj, tmp, max_bytes, XSIM_CF_STRING_UTF8);
    if (!ok) { free(tmp); return 0; }
    size_t slen = 0;
    while (tmp[slen]) ++slen;
    size_t wire_len = as_sym ? (slen + 1u) : slen;
    if (wire_len > XSIM_OSSER_DATA_MASK) { free(tmp); return 0; }
    uint32_t tag = as_sym ? XSIM_OSSER_SYMBOL : XSIM_OSSER_STRING;
    xsim_osser_buf_word(b, tag | (uint32_t)wire_len | end_bit, malloc, realloc);
    xsim_osser_buf_bytes_padded(b, tmp, wire_len, malloc, realloc);
    free(tmp);
    return !b->err;
}

static inline int xsim_osser_enc_node(struct xsim_osser_buf *b, const void *obj,
                                      uint32_t end_bit, uint32_t depth);

static inline int xsim_osser_enc_dict(struct xsim_osser_buf *b, const void *obj,
                                      uint32_t end_bit, uint32_t depth)
{
    long cnt = CFDictionaryGetCount(obj);
    if (cnt < 0 || (uint64_t)cnt > XSIM_OSSER_DATA_MASK) return 0;
    xsim_osser_buf_word(b, XSIM_OSSER_DICT | (uint32_t)cnt | end_bit, malloc, realloc);
    if (b->err || !cnt) return !b->err;
    const void **keys = (const void **)calloc((size_t)cnt, sizeof(*keys));
    const void **vals = (const void **)calloc((size_t)cnt, sizeof(*vals));
    if (!keys || !vals) { free(keys); free(vals); return 0; }
    CFDictionaryGetKeysAndValues(obj, keys, vals);
    int ok = 1;
    for (long i = 0; i < cnt && ok; ++i) {
        if (!keys[i] || CFGetTypeID(keys[i]) != CFStringGetTypeID()) { ok = 0; break; }
        ok = xsim_osser_enc_string(b, keys[i], 1, 0u) &&
             xsim_osser_enc_node(b, vals[i], (i + 1 == cnt) ? XSIM_OSSER_END_COLLECTION : 0u, depth + 1u);
    }
    free(keys);
    free(vals);
    return ok;
}

static inline int xsim_osser_enc_seq(struct xsim_osser_buf *b, const void *obj, int is_set,
                                     uint32_t end_bit, uint32_t depth)
{
    long cnt = is_set ? CFSetGetCount(obj) : CFArrayGetCount(obj);
    if (cnt < 0 || (uint64_t)cnt > XSIM_OSSER_DATA_MASK) return 0;
    uint32_t tag = is_set ? XSIM_OSSER_SET : XSIM_OSSER_ARRAY;
    xsim_osser_buf_word(b, tag | (uint32_t)cnt | end_bit, malloc, realloc);
    if (b->err || !cnt) return !b->err;
    const void **vals = is_set ? (const void **)calloc((size_t)cnt, sizeof(*vals)) : 0;
    if (is_set && !vals) return 0;
    if (is_set) CFSetGetValues(obj, vals);
    int ok = 1;
    for (long i = 0; i < cnt && ok; ++i) {
        const void *elem = is_set ? vals[i] : CFArrayGetValueAtIndex(obj, i);
        ok = xsim_osser_enc_node(b, elem, (i + 1 == cnt) ? XSIM_OSSER_END_COLLECTION : 0u, depth + 1u);
    }
    free(vals);
    return ok;
}

static inline int xsim_osser_enc_node(struct xsim_osser_buf *b, const void *obj,
                                      uint32_t end_bit, uint32_t depth)
{
    if (!obj || depth >= XSIM_OSSER_MAX_DEPTH) return 0;
    unsigned long tid = CFGetTypeID(obj);
    if (tid == CFDictionaryGetTypeID()) return xsim_osser_enc_dict(b, obj, end_bit, depth);
    if (tid == CFArrayGetTypeID()) return xsim_osser_enc_seq(b, obj, 0, end_bit, depth);
    if (tid == CFSetGetTypeID()) return xsim_osser_enc_seq(b, obj, 1, end_bit, depth);
    if (tid == CFStringGetTypeID()) return xsim_osser_enc_string(b, obj, 0, end_bit);
    if (tid == CFNumberGetTypeID()) return xsim_osser_enc_number(b, obj, end_bit);
    if (tid == CFBooleanGetTypeID()) {
        uint32_t bv = CFBooleanGetValue(obj) ? 1u : 0u;
        xsim_osser_buf_word(b, XSIM_OSSER_BOOL | bv | end_bit, malloc, realloc);
        return !b->err;
    }
    if (tid == CFDataGetTypeID()) {
        long dlen = CFDataGetLength(obj);
        if (dlen < 0 || (uint64_t)dlen > XSIM_OSSER_DATA_MASK) return 0;
        xsim_osser_buf_word(b, XSIM_OSSER_DATA | (uint32_t)dlen | end_bit, malloc, realloc);
        xsim_osser_buf_bytes_padded(b, CFDataGetBytePtr(obj), (size_t)dlen, malloc, realloc);
        return !b->err;
    }
    return 0;
}

static inline const void *xsim_osserialize_serialize_cf(const void *root)
{
    if (!root) return 0;
    struct xsim_osser_buf b = {0, 0, 0, 0};
    xsim_osser_buf_word(&b, XSIM_OSSER_SIG, malloc, realloc);
    const void *data = 0;
    if (!b.err && xsim_osser_enc_node(&b, root, XSIM_OSSER_END_COLLECTION, 0u)) {
        data = CFDataCreate(0, b.data, (long)b.len);
    }
    free(b.data);
    return data;
}

#endif /* !XSIM_OSSERIALIZE_NO_CF */
#endif
