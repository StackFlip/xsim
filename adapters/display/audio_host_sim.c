/* CoreAudio HAL interpose bridge exporting iOS Simulator PCM audio over a Unix
 * socket (`XSA0` 48 kHz 2ch f32le) to host `xsim-serve`.
 *
 * Zero idle overhead: constructor reads environment variables only and never
 * connects a socket or spawns a thread until `AudioDeviceStart` is called on
 * the virtual output device `0x1001`. */
#include <stdint.h>

extern const char *getenv(const char *name);
extern void *dlsym(void *handle, const char *symbol);
extern void *memcpy(void *dst, const void *src, unsigned long n);
extern void *memset(void *dst, int c, unsigned long n);
extern unsigned long strlen(const char *s);
extern int socket(int domain, int type, int protocol);
extern int connect(int sockfd, const void *addr, unsigned addrlen);
extern int close(int fd);
extern long write(int fd, const void *buf, unsigned long count);
extern int setsockopt(int fd, int level, int optname, const void *optval, unsigned optlen);
extern int *__error(void);
extern uint64_t mach_absolute_time(void);
extern int pthread_create(void **thread, const void *attr, void *(*fn)(void *), void *arg);
extern int pthread_join(void *thread, void **retval);
extern int pthread_mutex_init(void *mutex, const void *attr);
extern int pthread_mutex_lock(void *mutex);
extern int pthread_mutex_unlock(void *mutex);

struct xsim_timespec {
    long tv_sec;
    long tv_nsec;
};
extern int nanosleep(const struct xsim_timespec *req, struct xsim_timespec *rem);

#define RTLD_DEFAULT_PTR ((void *)-2)
#define kAudioObjectSystemObject 1u
#define XSIM_AUDIO_DEVICE_ID 0x1001u
#define XSIM_AUDIO_STREAM_ID 0x1002u

#define XSIM_SAMPLE_RATE 48000.0
#define XSIM_CHANNELS 2u
#define XSIM_FRAMES_PER_BUF 512u
#define XSIM_BYTES_PER_FRAME 8u
#define XSIM_PCM_BYTES (XSIM_FRAMES_PER_BUF * XSIM_BYTES_PER_FRAME)
#define XSIM_INTERVAL_NS 10666667L

#define noErr 0
#define kAudioHardwareBadObjectError 560947818
#define kAudioHardwareUnknownPropertyError 2003332927
#define kAudioHardwareBadPropertySizeError 560227702
#define kAudioHardwareUnspecifiedError 2003329396

#define SEL_DEVICES 0x64657623u           /* 'dev#' */
#define SEL_DEFAULT_OUTPUT 0x644f7574u    /* 'dOut' */
#define SEL_SYSTEM_OUTPUT 0x734f7574u     /* 'sOut' */
#define SEL_DEFAULT_INPUT 0x64496e20u     /* 'dIn ' */
#define SEL_NAME 0x6c6e616du              /* 'lnam' */
#define SEL_DEVICE_UID 0x75696420u        /* 'uid ' */
#define SEL_IS_ALIVE 0x6c69766eu          /* 'livn' */
#define SEL_IS_RUNNING 0x676f696eu        /* 'goin' */
#define SEL_RUNNING_SOMEWHERE 0x676f6e65u /* 'gone' */
#define SEL_HOG_MODE 0x686f676du          /* 'hogm' */
#define SEL_NOMINAL_RATE 0x6e737274u      /* 'nsrt' */
#define SEL_AVAIL_RATES 0x6e737223u       /* 'nsr#' */
#define SEL_BUFFER_FRAMES 0x6673697au     /* 'fsiz' */
#define SEL_BUFFER_RANGE 0x66737a23u      /* 'fsz#' */
#define SEL_STREAMS 0x73746d23u           /* 'stm#' */
#define SEL_STREAM_CONFIG 0x736c6179u     /* 'slay' */
#define SEL_STREAM_ACTIVE 0x61637476u     /* 'actv' */
#define SEL_PHYS_FORMAT 0x70667420u       /* 'pft ' */
#define SEL_AVAIL_PHYS_FMT 0x70667423u    /* 'pft#' */
#define SEL_VIRT_FORMAT 0x76667420u       /* 'vft ' */
#define SEL_AVAIL_VIRT_FMT 0x76667423u    /* 'vft#' */
#define SEL_LATENCY 0x6c746e63u           /* 'ltnc' */
#define SEL_SAFETY_OFFSET 0x73616674u     /* 'saft' */
#define SCOPE_INPUT 0x696e7074u           /* 'inpt' */

struct AudioObjectPropertyAddress {
    uint32_t mSelector;
    uint32_t mScope;
    uint32_t mElement;
};

struct SMPTETime {
    int16_t mSubframes;
    int16_t mSubframeDivisor;
    uint32_t mCounter;
    uint32_t mType;
    uint32_t mFlags;
    int16_t mHours;
    int16_t mMinutes;
    int16_t mSeconds;
    int16_t mFrames;
};

struct AudioTimeStamp {
    double mSampleTime;
    uint64_t mHostTime;
    double mRateScalar;
    uint64_t mWordClockTime;
    struct SMPTETime mSMPTETime;
    uint32_t mFlags;
    uint32_t mReserved;
};

struct AudioBuffer {
    uint32_t mNumberChannels;
    uint32_t mDataByteSize;
    void *mData;
};

struct AudioBufferList {
    uint32_t mNumberBuffers;
    struct AudioBuffer mBuffers[1];
};

struct AudioStreamBasicDescription {
    double mSampleRate;
    uint32_t mFormatID;
    uint32_t mFormatFlags;
    uint32_t mBytesPerPacket;
    uint32_t mFramesPerPacket;
    uint32_t mBytesPerFrame;
    uint32_t mChannelsPerFrame;
    uint32_t mBitsPerChannel;
    uint32_t mReserved;
};

struct AudioValueRange {
    double mMinimum;
    double mMaximum;
};

struct AudioStreamRangedDescription {
    struct AudioStreamBasicDescription mFormat;
    struct AudioValueRange mSampleRateRange;
};

typedef int32_t (*AudioDeviceIOProc)(
    uint32_t inDevice,
    const struct AudioTimeStamp *inNow,
    const struct AudioBufferList *inInputData,
    const struct AudioTimeStamp *inInputTime,
    struct AudioBufferList *outOutputData,
    const struct AudioTimeStamp *inOutputTime,
    void *inClientData);

typedef void (^AudioDeviceIOBlock)(
    const struct AudioTimeStamp *inNow,
    const struct AudioBufferList *inInputData,
    const struct AudioTimeStamp *inInputTime,
    struct AudioBufferList *outOutputData,
    const struct AudioTimeStamp *inOutputTime);

typedef AudioDeviceIOProc AudioDeviceIOProcID;
typedef int32_t (*AudioObjectPropertyListenerProc)(
    uint32_t inObjectID,
    uint32_t inNumberAddresses,
    const struct AudioObjectPropertyAddress *inAddresses,
    void *inClientData);

/* Imported symbols from Apple's CoreAudio.framework (via tbd). */
extern unsigned char AudioObjectHasProperty(uint32_t, const struct AudioObjectPropertyAddress *);
extern int32_t AudioObjectIsPropertySettable(uint32_t, const struct AudioObjectPropertyAddress *, unsigned char *);
extern int32_t AudioObjectGetPropertyDataSize(uint32_t, const struct AudioObjectPropertyAddress *, uint32_t, const void *, uint32_t *);
extern int32_t AudioObjectGetPropertyData(uint32_t, const struct AudioObjectPropertyAddress *, uint32_t, const void *, uint32_t *, void *);
extern int32_t AudioObjectSetPropertyData(uint32_t, const struct AudioObjectPropertyAddress *, uint32_t, const void *, uint32_t, const void *);
extern int32_t AudioObjectAddPropertyListener(uint32_t, const struct AudioObjectPropertyAddress *, AudioObjectPropertyListenerProc, void *);
extern int32_t AudioObjectRemovePropertyListener(uint32_t, const struct AudioObjectPropertyAddress *, AudioObjectPropertyListenerProc, void *);
extern int32_t AudioDeviceCreateIOProcID(uint32_t, AudioDeviceIOProc, void *, AudioDeviceIOProcID *);
extern int32_t AudioDeviceCreateIOProcIDWithBlock(AudioDeviceIOProcID *, uint32_t, void *, AudioDeviceIOBlock);
extern int32_t AudioDeviceDestroyIOProcID(uint32_t, AudioDeviceIOProcID);
extern int32_t AudioDeviceStart(uint32_t, AudioDeviceIOProcID);
extern int32_t AudioDeviceStop(uint32_t, AudioDeviceIOProcID);
extern int32_t AudioDeviceGetCurrentTime(uint32_t, struct AudioTimeStamp *);

struct IOProcSlot {
    int used;
    int is_block;
    int running;
    AudioDeviceIOProc fn;
    void *client_data;
    void *block;
    void *thread;
    int sock_fd;
    uint64_t sample_cursor;
};

#define MAX_IOPROCS 8
static __attribute__((aligned(8))) unsigned char g_lock[64];
static int g_lock_ready;
static int g_enabled;
static char g_socket_path[128];
static struct IOProcSlot g_slots[MAX_IOPROCS];
static uint32_t g_buffer_frames = XSIM_FRAMES_PER_BUF;

__attribute__((constructor))
static void xsim_audio_init(void)
{
    pthread_mutex_init(g_lock, 0);
    g_lock_ready = 1;
    const char *en = getenv("XSIM_AUDIO_HOST_BRIDGE");
    const char *sock = getenv("XSIM_AUDIO_SOCKET");
    if (en && en[0] == '1' && en[1] == '\0' && sock && sock[0] != '\0') {
        unsigned long len = strlen(sock);
        if (len < sizeof(g_socket_path)) {
            memcpy(g_socket_path, sock, len + 1);
            g_enabled = 1;
        }
    }
}

static void lock_audio(void)
{
    if (g_lock_ready) pthread_mutex_lock(g_lock);
}

static void unlock_audio(void)
{
    if (g_lock_ready) pthread_mutex_unlock(g_lock);
}

static int is_our_object(uint32_t id)
{
    return g_enabled && (id == XSIM_AUDIO_DEVICE_ID || id == XSIM_AUDIO_STREAM_ID);
}

static void fill_asbd(struct AudioStreamBasicDescription *asbd)
{
    asbd->mSampleRate = XSIM_SAMPLE_RATE;
    asbd->mFormatID = 0x6c70636du; /* 'lpcm' */
    asbd->mFormatFlags = 0x9u;      /* kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked */
    asbd->mBytesPerPacket = XSIM_BYTES_PER_FRAME;
    asbd->mFramesPerPacket = 1u;
    asbd->mBytesPerFrame = XSIM_BYTES_PER_FRAME;
    asbd->mChannelsPerFrame = XSIM_CHANNELS;
    asbd->mBitsPerChannel = 32u;
    asbd->mReserved = 0u;
}

static void *make_cfstring(const char *ascii)
{
    typedef void *(*CFStrFn)(void *, const char *, uint32_t);
    CFStrFn fn = (CFStrFn)dlsym(RTLD_DEFAULT_PTR, "CFStringCreateWithCString");
    if (!fn) return 0;
    return fn(0, ascii, 0x08000100u);
}

static int connect_audio_socket(const char *path)
{
    struct { unsigned char length, family; char path[104]; } addr;
    memset(&addr, 0, sizeof(addr));
    unsigned long len = strlen(path);
    if (len == 0 || len >= sizeof(addr.path)) return -1;
    memcpy(addr.path, path, len);
    addr.length = (unsigned char)(len + 3);
    addr.family = 1;
    int fd = socket(1, 1, 0);
    if (fd < 0) return -1;
    int yes = 1;
    if (setsockopt(fd, 0xffff, 0x1022, &yes, sizeof(yes)) != 0 ||
        connect(fd, &addr, addr.length) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int write_all_fd(int fd, const void *buf, unsigned long len)
{
    const unsigned char *p = (const unsigned char *)buf;
    unsigned long rem = len;
    while (rem > 0) {
        long w = write(fd, p, rem);
        if (w < 0 && *__error() == 4) continue;
        if (w <= 0 || (unsigned long)w > rem) return -1;
        p += w;
        rem -= (unsigned long)w;
    }
    return 0;
}

static void put_u32_le(unsigned char *dst, uint32_t v)
{
    dst[0] = (unsigned char)(v & 0xffu);
    dst[1] = (unsigned char)((v >> 8) & 0xffu);
    dst[2] = (unsigned char)((v >> 16) & 0xffu);
    dst[3] = (unsigned char)((v >> 24) & 0xffu);
}

static void put_u16_le(unsigned char *dst, uint16_t v)
{
    dst[0] = (unsigned char)(v & 0xffu);
    dst[1] = (unsigned char)((v >> 8) & 0xffu);
}

static int send_stream_header(int fd)
{
    unsigned char hdr[16];
    hdr[0] = 'X'; hdr[1] = 'S'; hdr[2] = 'A'; hdr[3] = '0';
    put_u32_le(hdr + 4, 1u);
    put_u32_le(hdr + 8, 48000u);
    put_u16_le(hdr + 12, (uint16_t)XSIM_CHANNELS);
    put_u16_le(hdr + 14, 1u); /* format 1 = f32le */
    return write_all_fd(fd, hdr, sizeof(hdr));
}

static void *audio_render_thread(void *arg)
{
    struct IOProcSlot *slot = (struct IOProcSlot *)arg;
    unsigned char frame_pkt[4 + XSIM_PCM_BYTES];
    float *pcm = (float *)(void *)(frame_pkt + 4);
    struct AudioBufferList out_abl;
    struct AudioTimeStamp now_ts;
    struct AudioTimeStamp in_ts;
    struct AudioTimeStamp out_ts;
    struct xsim_timespec interval = {0, XSIM_INTERVAL_NS};

    for (;;) {
        lock_audio();
        int running = slot->running;
        int fd = slot->sock_fd;
        int is_block = slot->is_block;
        AudioDeviceIOProc fn = slot->fn;
        void *cdata = slot->client_data;
        void *blk = slot->block;
        uint64_t cursor = slot->sample_cursor;
        slot->sample_cursor += XSIM_FRAMES_PER_BUF;
        unlock_audio();
        if (!running || fd < 0) break;

        memset(pcm, 0, XSIM_PCM_BYTES);
        memset(&now_ts, 0, sizeof(now_ts));
        memset(&in_ts, 0, sizeof(in_ts));
        memset(&out_ts, 0, sizeof(out_ts));
        uint64_t host_t = mach_absolute_time();
        now_ts.mSampleTime = (double)cursor;
        now_ts.mHostTime = host_t;
        now_ts.mRateScalar = 1.0;
        now_ts.mFlags = 7u; /* sample + host + rate */
        out_ts = now_ts;
        out_ts.mSampleTime = (double)(cursor + XSIM_FRAMES_PER_BUF);

        out_abl.mNumberBuffers = 1u;
        out_abl.mBuffers[0].mNumberChannels = XSIM_CHANNELS;
        out_abl.mBuffers[0].mDataByteSize = XSIM_PCM_BYTES;
        out_abl.mBuffers[0].mData = pcm;

        if (is_block && blk) {
            AudioDeviceIOBlock io_blk = (AudioDeviceIOBlock)blk;
            io_blk(&now_ts, 0, &in_ts, &out_abl, &out_ts);
        } else if (fn) {
            fn(XSIM_AUDIO_DEVICE_ID, &now_ts, 0, &in_ts, &out_abl, &out_ts, cdata);
        }

        uint32_t out_bytes = out_abl.mBuffers[0].mDataByteSize;
        if (out_bytes == 0 || out_bytes > XSIM_PCM_BYTES) out_bytes = XSIM_PCM_BYTES;
        put_u32_le(frame_pkt, out_bytes);
        if (write_all_fd(fd, frame_pkt, 4u + out_bytes) != 0) {
            lock_audio();
            if (slot->sock_fd == fd) {
                close(fd);
                slot->sock_fd = -1;
            }
            slot->running = 0;
            unlock_audio();
            break;
        }
        nanosleep(&interval, 0);
    }
    return 0;
}

static int query_prop_size(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t *out_size)
{
    uint32_t sel = addr->mSelector;
    if (obj == kAudioObjectSystemObject) {
        if (sel == SEL_DEVICES || sel == SEL_DEFAULT_OUTPUT || sel == SEL_SYSTEM_OUTPUT) {
            *out_size = 4u;
            return noErr;
        }
        if (sel == SEL_DEFAULT_INPUT) {
            *out_size = 4u;
            return noErr;
        }
        return kAudioHardwareUnknownPropertyError;
    }
    if (!is_our_object(obj)) return kAudioHardwareBadObjectError;
    switch (sel) {
    case SEL_IS_ALIVE:
    case SEL_IS_RUNNING:
    case SEL_RUNNING_SOMEWHERE:
    case SEL_HOG_MODE:
    case SEL_BUFFER_FRAMES:
    case SEL_STREAM_ACTIVE:
    case SEL_LATENCY:
    case SEL_SAFETY_OFFSET:
        *out_size = 4u;
        return noErr;
    case SEL_STREAMS:
        *out_size = (addr->mScope == SCOPE_INPUT) ? 0u : 4u;
        return noErr;
    case SEL_NOMINAL_RATE:
    case SEL_NAME:
    case SEL_DEVICE_UID:
        *out_size = 8u;
        return noErr;
    case SEL_AVAIL_RATES:
    case SEL_BUFFER_RANGE:
        *out_size = (uint32_t)sizeof(struct AudioValueRange);
        return noErr;
    case SEL_STREAM_CONFIG:
        *out_size = (addr->mScope == SCOPE_INPUT) ? 4u : (uint32_t)sizeof(struct AudioBufferList);
        return noErr;
    case SEL_PHYS_FORMAT:
    case SEL_VIRT_FORMAT:
        *out_size = (uint32_t)sizeof(struct AudioStreamBasicDescription);
        return noErr;
    case SEL_AVAIL_PHYS_FMT:
    case SEL_AVAIL_VIRT_FMT:
        *out_size = (uint32_t)sizeof(struct AudioStreamRangedDescription);
        return noErr;
    default:
        return kAudioHardwareUnknownPropertyError;
    }
}

static int query_prop_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t *size, void *out)
{
    uint32_t needed = 0;
    int st = query_prop_size(obj, addr, &needed);
    if (st != noErr) return st;
    if (!size || !out || *size < needed) return kAudioHardwareBadPropertySizeError;
    *size = needed;
    if (needed == 0) return noErr;
    uint32_t sel = addr->mSelector;
    if (obj == kAudioObjectSystemObject) {
        uint32_t val = (sel == SEL_DEFAULT_INPUT) ? 0u : XSIM_AUDIO_DEVICE_ID;
        memcpy(out, &val, 4u);
        return noErr;
    }
    switch (sel) {
    case SEL_IS_ALIVE:
    case SEL_STREAM_ACTIVE: {
        uint32_t v = 1u;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_IS_RUNNING:
    case SEL_RUNNING_SOMEWHERE: {
        uint32_t v = 0u;
        lock_audio();
        for (int i = 0; i < MAX_IOPROCS; ++i) {
            if (g_slots[i].used && g_slots[i].running) { v = 1u; break; }
        }
        unlock_audio();
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_HOG_MODE: {
        int32_t v = -1;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_BUFFER_FRAMES:
        memcpy(out, &g_buffer_frames, 4u);
        return noErr;
    case SEL_LATENCY: {
        uint32_t v = XSIM_FRAMES_PER_BUF;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_SAFETY_OFFSET: {
        uint32_t v = 0u;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_STREAMS: {
        uint32_t s = XSIM_AUDIO_STREAM_ID;
        memcpy(out, &s, 4u);
        return noErr;
    }
    case SEL_NOMINAL_RATE: {
        double r = XSIM_SAMPLE_RATE;
        memcpy(out, &r, 8u);
        return noErr;
    }
    case SEL_AVAIL_RATES:
    case SEL_BUFFER_RANGE: {
        struct AudioValueRange rng;
        rng.mMinimum = (sel == SEL_AVAIL_RATES) ? XSIM_SAMPLE_RATE : (double)XSIM_FRAMES_PER_BUF;
        rng.mMaximum = rng.mMinimum;
        memcpy(out, &rng, sizeof(rng));
        return noErr;
    }
    case SEL_STREAM_CONFIG: {
        struct AudioBufferList abl;
        memset(&abl, 0, sizeof(abl));
        if (addr->mScope != SCOPE_INPUT) {
            abl.mNumberBuffers = 1u;
            abl.mBuffers[0].mNumberChannels = XSIM_CHANNELS;
            abl.mBuffers[0].mDataByteSize = XSIM_PCM_BYTES;
        }
        memcpy(out, &abl, needed);
        return noErr;
    }
    case SEL_PHYS_FORMAT:
    case SEL_VIRT_FORMAT: {
        struct AudioStreamBasicDescription asbd;
        fill_asbd(&asbd);
        memcpy(out, &asbd, sizeof(asbd));
        return noErr;
    }
    case SEL_AVAIL_PHYS_FMT:
    case SEL_AVAIL_VIRT_FMT: {
        struct AudioStreamRangedDescription desc;
        fill_asbd(&desc.mFormat);
        desc.mSampleRateRange.mMinimum = XSIM_SAMPLE_RATE;
        desc.mSampleRateRange.mMaximum = XSIM_SAMPLE_RATE;
        memcpy(out, &desc, sizeof(desc));
        return noErr;
    }
    case SEL_NAME:
    case SEL_DEVICE_UID: {
        void *cf = make_cfstring(sel == SEL_NAME ? "xsim Virtual Audio" : "xsim-virtual-audio-out");
        if (!cf) return kAudioHardwareUnknownPropertyError;
        memcpy(out, &cf, 8u);
        return noErr;
    }
    default:
        return kAudioHardwareUnknownPropertyError;
    }
}

static unsigned char xsim_has_prop(uint32_t obj, const struct AudioObjectPropertyAddress *addr)
{
    if (!g_enabled || !addr) return AudioObjectHasProperty(obj, addr);
    if (obj == kAudioObjectSystemObject) {
        if (addr->mSelector == SEL_DEVICES || addr->mSelector == SEL_DEFAULT_OUTPUT ||
            addr->mSelector == SEL_SYSTEM_OUTPUT || addr->mSelector == SEL_DEFAULT_INPUT) {
            return 1;
        }
        return AudioObjectHasProperty(obj, addr);
    }
    if (is_our_object(obj)) {
        uint32_t sz = 0;
        return query_prop_size(obj, addr, &sz) == noErr ? 1 : 0;
    }
    return AudioObjectHasProperty(obj, addr);
}

static int32_t xsim_is_settable(uint32_t obj, const struct AudioObjectPropertyAddress *addr, unsigned char *settable)
{
    if (is_our_object(obj) && addr && settable) {
        *settable = (addr->mSelector == SEL_BUFFER_FRAMES || addr->mSelector == SEL_NOMINAL_RATE) ? 1 : 0;
        return noErr;
    }
    return AudioObjectIsPropertySettable(obj, addr, settable);
}

static int32_t xsim_get_size(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t qsz, const void *qd, uint32_t *out_sz)
{
    if (g_enabled && addr && out_sz &&
        (is_our_object(obj) ||
         (obj == kAudioObjectSystemObject &&
          (addr->mSelector == SEL_DEVICES || addr->mSelector == SEL_DEFAULT_OUTPUT ||
           addr->mSelector == SEL_SYSTEM_OUTPUT || addr->mSelector == SEL_DEFAULT_INPUT)))) {
        return query_prop_size(obj, addr, out_sz);
    }
    return AudioObjectGetPropertyDataSize(obj, addr, qsz, qd, out_sz);
}

static int32_t xsim_get_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t qsz, const void *qd, uint32_t *sz, void *out)
{
    if (g_enabled && addr && sz && out &&
        (is_our_object(obj) ||
         (obj == kAudioObjectSystemObject &&
          (addr->mSelector == SEL_DEVICES || addr->mSelector == SEL_DEFAULT_OUTPUT ||
           addr->mSelector == SEL_SYSTEM_OUTPUT || addr->mSelector == SEL_DEFAULT_INPUT)))) {
        return query_prop_data(obj, addr, sz, out);
    }
    return AudioObjectGetPropertyData(obj, addr, qsz, qd, sz, out);
}

static int32_t xsim_set_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t qsz, const void *qd, uint32_t sz, const void *data)
{
    if (is_our_object(obj) && addr) {
        if (addr->mSelector == SEL_BUFFER_FRAMES && data && sz == 4u) {
            uint32_t req = 0;
            memcpy(&req, data, 4u);
            if (req > 0 && req <= 4096u) g_buffer_frames = req;
            return noErr;
        }
        if (addr->mSelector == SEL_NOMINAL_RATE) return noErr;
        return kAudioHardwareUnknownPropertyError;
    }
    return AudioObjectSetPropertyData(obj, addr, qsz, qd, sz, data);
}

static int32_t xsim_add_listener(uint32_t obj, const struct AudioObjectPropertyAddress *addr, AudioObjectPropertyListenerProc proc, void *cd)
{
    if (is_our_object(obj)) return noErr;
    return AudioObjectAddPropertyListener(obj, addr, proc, cd);
}

static int32_t xsim_remove_listener(uint32_t obj, const struct AudioObjectPropertyAddress *addr, AudioObjectPropertyListenerProc proc, void *cd)
{
    if (is_our_object(obj)) return noErr;
    return AudioObjectRemovePropertyListener(obj, addr, proc, cd);
}

static struct IOProcSlot *alloc_slot(int is_block, AudioDeviceIOProc fn, void *cd, AudioDeviceIOBlock blk)
{
    for (int i = 0; i < MAX_IOPROCS; ++i) {
        if (!g_slots[i].used) {
            memset(&g_slots[i], 0, sizeof(g_slots[i]));
            g_slots[i].used = 1;
            g_slots[i].is_block = is_block;
            g_slots[i].fn = fn;
            g_slots[i].client_data = cd;
            g_slots[i].sock_fd = -1;
            if (is_block && blk) {
                typedef void *(*BlockCopyFn)(const void *);
                BlockCopyFn copy_fn = (BlockCopyFn)dlsym(RTLD_DEFAULT_PTR, "_Block_copy");
                g_slots[i].block = copy_fn ? copy_fn((const void *)blk) : (void *)blk;
            }
            return &g_slots[i];
        }
    }
    return 0;
}

static struct IOProcSlot *find_slot(AudioDeviceIOProcID pid)
{
    for (int i = 0; i < MAX_IOPROCS; ++i) {
        if (g_slots[i].used && (AudioDeviceIOProcID)&g_slots[i] == pid) return &g_slots[i];
    }
    return 0;
}

static int32_t xsim_create_ioproc(uint32_t dev, AudioDeviceIOProc proc, void *cd, AudioDeviceIOProcID *out_id)
{
    if (!g_enabled || dev != XSIM_AUDIO_DEVICE_ID) return AudioDeviceCreateIOProcID(dev, proc, cd, out_id);
    if (!proc || !out_id) return kAudioHardwareUnspecifiedError;
    lock_audio();
    struct IOProcSlot *slot = alloc_slot(0, proc, cd, 0);
    unlock_audio();
    if (!slot) return kAudioHardwareUnspecifiedError;
    *out_id = (AudioDeviceIOProcID)slot;
    return noErr;
}

static int32_t xsim_create_ioproc_block(AudioDeviceIOProcID *out_id, uint32_t dev, void *dq, AudioDeviceIOBlock blk)
{
    if (!g_enabled || dev != XSIM_AUDIO_DEVICE_ID) return AudioDeviceCreateIOProcIDWithBlock(out_id, dev, dq, blk);
    if (!blk || !out_id) return kAudioHardwareUnspecifiedError;
    lock_audio();
    struct IOProcSlot *slot = alloc_slot(1, 0, 0, blk);
    unlock_audio();
    if (!slot) return kAudioHardwareUnspecifiedError;
    *out_id = (AudioDeviceIOProcID)slot;
    return noErr;
}

static int32_t xsim_destroy_ioproc(uint32_t dev, AudioDeviceIOProcID pid)
{
    if (!g_enabled || dev != XSIM_AUDIO_DEVICE_ID) return AudioDeviceDestroyIOProcID(dev, pid);
    lock_audio();
    struct IOProcSlot *slot = find_slot(pid);
    void *th = 0;
    int fd = -1;
    void *blk = 0;
    if (slot) {
        slot->running = 0;
        th = slot->thread;
        fd = slot->sock_fd;
        blk = slot->block;
        slot->thread = 0;
        slot->sock_fd = -1;
        slot->block = 0;
        slot->used = 0;
    }
    unlock_audio();
    if (th) pthread_join(th, 0);
    if (fd >= 0) close(fd);
    if (blk) {
        typedef void (*BlockRelFn)(const void *);
        BlockRelFn rel_fn = (BlockRelFn)dlsym(RTLD_DEFAULT_PTR, "_Block_release");
        if (rel_fn) rel_fn(blk);
    }
    return slot ? noErr : kAudioHardwareBadObjectError;
}

static int32_t xsim_device_start(uint32_t dev, AudioDeviceIOProcID pid)
{
    if (!g_enabled || dev != XSIM_AUDIO_DEVICE_ID) return AudioDeviceStart(dev, pid);
    lock_audio();
    struct IOProcSlot *slot = find_slot(pid);
    if (!slot) {
        unlock_audio();
        return kAudioHardwareBadObjectError;
    }
    if (slot->running) {
        unlock_audio();
        return noErr;
    }
    int fd = connect_audio_socket(g_socket_path);
    if (fd < 0 || send_stream_header(fd) != 0) {
        if (fd >= 0) close(fd);
        unlock_audio();
        return kAudioHardwareUnspecifiedError;
    }
    slot->sock_fd = fd;
    slot->running = 1;
    slot->sample_cursor = 0;
    void *th = 0;
    int prc = pthread_create(&th, 0, audio_render_thread, slot);
    if (prc != 0) {
        slot->running = 0;
        slot->sock_fd = -1;
        close(fd);
        unlock_audio();
        return kAudioHardwareUnspecifiedError;
    }
    slot->thread = th;
    unlock_audio();
    return noErr;
}

static int32_t xsim_device_stop(uint32_t dev, AudioDeviceIOProcID pid)
{
    if (!g_enabled || dev != XSIM_AUDIO_DEVICE_ID) return AudioDeviceStop(dev, pid);
    lock_audio();
    struct IOProcSlot *slot = find_slot(pid);
    void *th = 0;
    int fd = -1;
    if (slot) {
        slot->running = 0;
        th = slot->thread;
        fd = slot->sock_fd;
        slot->thread = 0;
        slot->sock_fd = -1;
    }
    unlock_audio();
    if (th) pthread_join(th, 0);
    if (fd >= 0) close(fd);
    return slot ? noErr : kAudioHardwareBadObjectError;
}

static int32_t xsim_get_time(uint32_t dev, struct AudioTimeStamp *ts)
{
    if (g_enabled && dev == XSIM_AUDIO_DEVICE_ID && ts) {
        memset(ts, 0, sizeof(*ts));
        ts->mHostTime = mach_absolute_time();
        ts->mRateScalar = 1.0;
        ts->mFlags = 6u;
        return noErr;
    }
    return AudioDeviceGetCurrentTime(dev, ts);
}

#define XSIM_AUDIO_INTERPOSE(repl, orig) \
    __attribute__((used, section("__DATA,__interpose"))) \
    static struct { const void *r; const void *o; } xsim_ip_##orig = { \
        (const void *)(repl), (const void *)(orig) \
    }

XSIM_AUDIO_INTERPOSE(xsim_has_prop, AudioObjectHasProperty);
XSIM_AUDIO_INTERPOSE(xsim_is_settable, AudioObjectIsPropertySettable);
XSIM_AUDIO_INTERPOSE(xsim_get_size, AudioObjectGetPropertyDataSize);
XSIM_AUDIO_INTERPOSE(xsim_get_data, AudioObjectGetPropertyData);
XSIM_AUDIO_INTERPOSE(xsim_set_data, AudioObjectSetPropertyData);
XSIM_AUDIO_INTERPOSE(xsim_add_listener, AudioObjectAddPropertyListener);
XSIM_AUDIO_INTERPOSE(xsim_remove_listener, AudioObjectRemovePropertyListener);
XSIM_AUDIO_INTERPOSE(xsim_create_ioproc, AudioDeviceCreateIOProcID);
XSIM_AUDIO_INTERPOSE(xsim_create_ioproc_block, AudioDeviceCreateIOProcIDWithBlock);
XSIM_AUDIO_INTERPOSE(xsim_destroy_ioproc, AudioDeviceDestroyIOProcID);
XSIM_AUDIO_INTERPOSE(xsim_device_start, AudioDeviceStart);
XSIM_AUDIO_INTERPOSE(xsim_device_stop, AudioDeviceStop);
XSIM_AUDIO_INTERPOSE(xsim_get_time, AudioDeviceGetCurrentTime);
