/* CoreAudio HAL interpose bridge exchanging 48 kHz stereo f32le PCM with
 * host `xsim-serve` over a Unix socket (XSA0 output, XSI0 input).
 *
 * Zero idle overhead: constructor reads environment variables only and never
 * connects a socket or spawns a thread until `AudioDeviceStart` is called on
 * a virtual device. */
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
extern int mach_timebase_info(uint32_t info[2]);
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
#define XSIM_AUDIO_INPUT_DEVICE_ID 0x1003u
#define XSIM_AUDIO_INPUT_STREAM_ID 0x1004u

/* AudioToolbox does not use a device itself, but an aggregate device that it
 * makes of the default ones. */
#define XSIM_AGGREGATE_BASE 0x1100u
#define XSIM_MAX_AGGREGATES 16u
#define DIR_OUTPUT 1u
#define DIR_INPUT 2u

#define XSIM_SAMPLE_RATE 48000.0
#define XSIM_CHANNELS 2u
#define XSIM_FRAMES_PER_BUF 512u
#define XSIM_BYTES_PER_FRAME 8u
#define XSIM_PCM_BYTES (XSIM_FRAMES_PER_BUF * XSIM_BYTES_PER_FRAME)
#define XSIM_MIN_FRAMES 64u
#define XSIM_MAX_FRAMES 4096u
#define XSIM_OUTPUT_UID "xsim-virtual-audio-out"
#define XSIM_INPUT_UID "xsim-virtual-audio-in"

#define noErr 0
#define kAudioHardwareBadObjectError 560947818
#define kAudioHardwareUnknownPropertyError 2003332927
#define kAudioHardwareBadPropertySizeError 560227702
#define kAudioHardwareUnspecifiedError 2003329396
#define kAudioHardwareNotRunningError 1937010544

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
#define SEL_DEVICE_FORMAT 0x73666d74u     /* 'sfmt' */
#define SEL_CLASS 0x636c6173u             /* 'clas' */
#define CLASS_DEVICE 0x61646576u          /* 'adev' */
#define CLASS_AGGREGATE 0x61616767u       /* 'aagg' */
#define CLASS_STREAM 0x61737472u          /* 'astr' */
#define SEL_LATENCY 0x6c746e63u           /* 'ltnc' */
#define SEL_SAFETY_OFFSET 0x73616674u     /* 'saft' */
#define SEL_STREAM_DIRECTION 0x73646972u  /* 'sdir' */
#define SEL_STEREO_PAIR 0x64636832u       /* 'dch2' */
#define SEL_CHANNEL_LAYOUT 0x73726e64u    /* 'srnd' */
#define SEL_COMPOSITION 0x61636f6du       /* 'acom' */
#define SEL_STREAM_USAGE 0x73757365u      /* 'suse' */
#define SEL_DEVICE_FOR_UID 0x64756964u    /* 'duid' */
#define SEL_UID_TO_DEVICE 0x75696464u     /* 'uidd' */
#define SCOPE_OUTPUT 0x6f757470u          /* 'outp' */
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

/* AudioChannelLayout with one description for each channel. */
struct StereoChannelLayout {
    uint32_t mChannelLayoutTag; /* 0: the descriptions say it */
    uint32_t mChannelBitmap;
    uint32_t mNumberChannelDescriptions;
    struct {
        uint32_t mChannelLabel; /* 1 left, 2 right */
        uint32_t mChannelFlags;
        float mCoordinates[3];
    } mChannelDescriptions[XSIM_CHANNELS];
};

struct AudioValueTranslation {
    void *mInputData;
    uint32_t mInputDataSize;
    void *mOutputData;
    uint32_t mOutputDataSize;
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
extern int32_t AudioDeviceStartAtTime(uint32_t, AudioDeviceIOProcID, struct AudioTimeStamp *, uint32_t);
extern int32_t AudioDeviceGetNearestStartTime(uint32_t, struct AudioTimeStamp *, uint32_t);
extern int32_t AudioDeviceTranslateTime(uint32_t, const struct AudioTimeStamp *, struct AudioTimeStamp *);
extern int32_t AudioHardwareCreateAggregateDevice(const void *, uint32_t *);
extern int32_t AudioHardwareDestroyAggregateDevice(uint32_t);
extern unsigned char AudioObjectExists(uint32_t);

/* Resolve socket operations missing from the minimal libSystem link stub. */
typedef long (*ReadFn)(int, void *, unsigned long);
typedef int (*ShutdownFn)(int, int);

struct IOProcSlot {
    uint32_t device_id;
    ReadFn read_fn;
    ShutdownFn shutdown_fn;
    int stopping;
    int used;
    int is_block;
    int running;
    AudioDeviceIOProc fn;
    void *client_data;
    void *block;
    void *thread;
    int sock_fd;  /* speaker */
    int input_fd; /* microphone */
    uint64_t sample_cursor;
};

#define MAX_IOPROCS 8
static __attribute__((aligned(8))) unsigned char g_lock[64];
static int g_lock_ready;
static int g_enabled;
static char g_socket_path[128];
static struct IOProcSlot g_slots[MAX_IOPROCS];
static uint32_t g_buffer_frames = XSIM_FRAMES_PER_BUF;
static struct {
    uint32_t directions; /* 0: free */
    uint32_t frames;
    const void *description; /* CFDictionary */
} g_aggregates[XSIM_MAX_AGGREGATES];
static uint64_t g_clock_start; /* host time of sample 0, for all devices */
static double g_ticks_per_frame;

__attribute__((constructor))
static void xsim_audio_init(void)
{
    pthread_mutex_init(g_lock, 0);
    g_lock_ready = 1;
    uint32_t timebase[2] = {1u, 1u};
    mach_timebase_info(timebase);
    g_ticks_per_frame = 1e9 / XSIM_SAMPLE_RATE * timebase[1] / timebase[0];
    g_clock_start = mach_absolute_time();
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

static uint32_t aggregate_directions(uint32_t id)
{
    uint32_t i = id - XSIM_AGGREGATE_BASE;
    return i < XSIM_MAX_AGGREGATES ? __atomic_load_n(&g_aggregates[i].directions, __ATOMIC_ACQUIRE) : 0u;
}

/* What a device or stream of ours carries; 0 for everything else. */
static uint32_t directions(uint32_t id)
{
    if (!g_enabled) return 0u;
    if (id == XSIM_AUDIO_DEVICE_ID || id == XSIM_AUDIO_STREAM_ID) return DIR_OUTPUT;
    if (id == XSIM_AUDIO_INPUT_DEVICE_ID || id == XSIM_AUDIO_INPUT_STREAM_ID) return DIR_INPUT;
    return aggregate_directions(id);
}

static int is_our_object(uint32_t id)
{
    return directions(id) != 0u;
}

static int is_our_device(uint32_t id)
{
    return is_our_object(id) && id != XSIM_AUDIO_STREAM_ID && id != XSIM_AUDIO_INPUT_STREAM_ID;
}

/* The directions of an object that a property of this scope is about. */
static uint32_t directions_in(uint32_t id, uint32_t scope)
{
    uint32_t all = directions(id);
    return scope == SCOPE_OUTPUT ? all & DIR_OUTPUT : scope == SCOPE_INPUT ? all & DIR_INPUT : all;
}

static uint32_t *buffer_frames(uint32_t id)
{
    static uint32_t input_frames = XSIM_FRAMES_PER_BUF;
    if (aggregate_directions(id)) return &g_aggregates[id - XSIM_AGGREGATE_BASE].frames;
    return directions(id) == DIR_INPUT ? &input_frames : &g_buffer_frames;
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

typedef const void *(*CFFn)(const void *);
typedef const void *(*CFGetFn)(const void *, const void *);

static const void *cf_retain(const void *object)
{
    CFFn retain = (CFFn)dlsym(RTLD_DEFAULT_PTR, "CFRetain");
    return retain && object ? retain(object) : 0;
}

static void cf_release(const void *object)
{
    typedef void (*ReleaseFn)(const void *);
    ReleaseFn release = (ReleaseFn)dlsym(RTLD_DEFAULT_PTR, "CFRelease");
    if (release && object) release(object);
}

/* The value of a key in the description of an aggregate device, or all of it.
 * The caller releases it. */
static const void *copy_description(uint32_t id, const char *key)
{
    const void *value = 0;
    CFGetFn get = (CFGetFn)dlsym(RTLD_DEFAULT_PTR, "CFDictionaryGetValue");
    void *name = key ? make_cfstring(key) : 0;
    lock_audio();
    const void *description = aggregate_directions(id) ? g_aggregates[id - XSIM_AGGREGATE_BASE].description : 0;
    if (description && (!key || (get && name))) value = cf_retain(key ? get(description, name) : description);
    unlock_audio();
    cf_release(name);
    return value;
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

static int send_stream_header(int fd, uint32_t direction)
{
    unsigned char hdr[16];
    hdr[0] = 'X'; hdr[1] = 'S'; hdr[2] = direction == DIR_INPUT ? 'I' : 'A'; hdr[3] = '0';
    put_u32_le(hdr + 4, 1u);
    put_u32_le(hdr + 8, 48000u);
    put_u16_le(hdr + 12, (uint16_t)XSIM_CHANNELS);
    put_u16_le(hdr + 14, 1u); /* format 1 = f32le */
    return write_all_fd(fd, hdr, sizeof(hdr));
}

static int read_all_fd(ReadFn read_fn, int fd, void *buf, unsigned long len)
{
    unsigned char *p = buf;
    while (len > 0) {
        long n = read_fn(fd, p, len);
        if (n < 0 && *__error() == 4) continue;
        if (n <= 0 || (unsigned long)n > len) return -1;
        p += n;
        len -= (unsigned long)n;
    }
    return 0;
}

static void sleep_until(uint64_t host_time)
{
    uint64_t now = mach_absolute_time();
    if (host_time <= now) return;
    double ns = (double)(host_time - now) / g_ticks_per_frame * (1e9 / XSIM_SAMPLE_RATE);
    struct xsim_timespec wait = {(long)(ns / 1e9), 0};
    wait.tv_nsec = (long)(ns - (double)wait.tv_sec * 1e9);
    nanosleep(&wait, 0);
}

static uint64_t host_time_of(double sample)
{
    return g_clock_start + (uint64_t)(int64_t)(sample * g_ticks_per_frame);
}

static double sample_of(uint64_t host_time)
{
    return (double)(int64_t)(host_time - g_clock_start) / g_ticks_per_frame;
}

static struct AudioTimeStamp stamp(double sample, uint64_t host_time)
{
    struct AudioTimeStamp t = {0};
    t.mSampleTime = sample;
    t.mHostTime = host_time;
    t.mRateScalar = 1.0;
    t.mFlags = 7u; /* sample + host + rate */
    return t;
}

/* Slot registration and the sockets stay owned until the worker exits.
 * Never hold the registry lock across a callback or a blocking read/write. */
static int invoke_io(struct IOProcSlot *slot, const struct AudioBufferList *in_abl,
                     struct AudioBufferList *out_abl, uint32_t frames)
{
    lock_audio();
    if (!slot->running) {
        unlock_audio();
        return 0;
    }
    uint64_t cursor = slot->sample_cursor;
    slot->sample_cursor += frames;
    unlock_audio();

    /* The input was recorded one buffer ago, and the output plays one buffer
     * from now. */
    struct AudioTimeStamp now = stamp((double)cursor, host_time_of((double)cursor));
    struct AudioTimeStamp input = {0}, output = {0};
    if (in_abl) {
        double at = (double)cursor - (double)frames;
        input = stamp(at, host_time_of(at));
    }
    if (out_abl) {
        double at = (double)(cursor + frames);
        output = stamp(at, host_time_of(at));
    }
    /* A device without a direction passes an empty list, never NULL. */
    const struct AudioBufferList none_in = {0};
    struct AudioBufferList none_out = {0};
    if (!in_abl) in_abl = &none_in;
    if (!out_abl) out_abl = &none_out;
    if (slot->is_block) {
        AudioDeviceIOBlock block = (AudioDeviceIOBlock)slot->block;
        block(&now, in_abl, &input, out_abl, &output);
    } else {
        slot->fn(slot->device_id, &now, in_abl, &input, out_abl, &output, slot->client_data);
    }
    return 1;
}

/* Fills `pcm` with microphone audio. `packet` keeps what is left of the last
 * packet for the next call. */
struct MicPacket {
    unsigned char pcm[XSIM_PCM_BYTES];
    uint32_t used, length;
};

static int read_microphone(struct IOProcSlot *slot, struct MicPacket *packet, unsigned char *pcm, uint32_t bytes)
{
    while (bytes > 0) {
        if (packet->used == packet->length) {
            unsigned char len[4];
            if (read_all_fd(slot->read_fn, slot->input_fd, len, sizeof(len)) != 0) return -1;
            uint32_t n = (uint32_t)len[0] | ((uint32_t)len[1] << 8) | ((uint32_t)len[2] << 16) | ((uint32_t)len[3] << 24);
            if (!n || n > sizeof(packet->pcm) || n % XSIM_BYTES_PER_FRAME) return -1;
            if (read_all_fd(slot->read_fn, slot->input_fd, packet->pcm, n) != 0) return -1;
            packet->used = 0;
            packet->length = n;
        }
        uint32_t n = packet->length - packet->used;
        if (n > bytes) n = bytes;
        memcpy(pcm, packet->pcm + packet->used, n);
        packet->used += n;
        pcm += n;
        bytes -= n;
    }
    return 0;
}

static void *audio_thread(void *arg)
{
    struct IOProcSlot *slot = arg;
    _Alignas(float) unsigned char in_pcm[XSIM_MAX_FRAMES * XSIM_BYTES_PER_FRAME];
    _Alignas(float) unsigned char out_pkt[4 + XSIM_MAX_FRAMES * XSIM_BYTES_PER_FRAME];
    struct MicPacket packet;
    packet.used = packet.length = 0;
    for (;;) {
        uint32_t frames = __atomic_load_n(buffer_frames(slot->device_id), __ATOMIC_RELAXED);
        uint32_t bytes = frames * XSIM_BYTES_PER_FRAME;
        /* The host sends microphone audio at the pace of a real device.
         * Without it the clock sets the pace. */
        if (slot->input_fd >= 0) {
            if (read_microphone(slot, &packet, in_pcm, bytes) != 0) break;
        } else {
            sleep_until(host_time_of((double)slot->sample_cursor));
        }
        /* After a pause, such as a suspended process, go on from now. */
        double late = sample_of(mach_absolute_time()) - (double)slot->sample_cursor;
        if (late > XSIM_SAMPLE_RATE / 5.0) slot->sample_cursor += (uint64_t)late;

        struct AudioBufferList in_abl = {1u, {{XSIM_CHANNELS, bytes, in_pcm}}};
        struct AudioBufferList out_abl = {1u, {{XSIM_CHANNELS, bytes, out_pkt + 4}}};
        int output = slot->sock_fd >= 0;
        if (output) memset(out_pkt + 4, 0, bytes);
        if (!invoke_io(slot, slot->input_fd >= 0 ? &in_abl : 0, output ? &out_abl : 0, frames)) break;
        if (!output) continue;
        uint32_t out_bytes = out_abl.mBuffers[0].mDataByteSize;
        if (out_bytes == 0 || out_bytes > bytes) out_bytes = bytes;
        put_u32_le(out_pkt, out_bytes);
        if (write_all_fd(slot->sock_fd, out_pkt, 4u + out_bytes) != 0) break;
    }
    lock_audio();
    if (slot->sock_fd >= 0) close(slot->sock_fd);
    if (slot->input_fd >= 0) close(slot->input_fd);
    slot->sock_fd = -1;
    slot->input_fd = -1;
    slot->running = 0;
    unlock_audio();
    return 0;
}

static int query_prop_size(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t *out_size)
{
    uint32_t sel = addr->mSelector;
    if (obj == kAudioObjectSystemObject) {
        if (sel == SEL_DEVICES) {
            *out_size = 8u;
            return noErr;
        }
        if (sel == SEL_DEFAULT_OUTPUT || sel == SEL_SYSTEM_OUTPUT || sel == SEL_DEFAULT_INPUT) {
            *out_size = 4u;
            return noErr;
        }
        return kAudioHardwareUnknownPropertyError;
    }
    if (!is_our_object(obj)) return kAudioHardwareBadObjectError;
    switch (sel) {
    case SEL_CLASS:
    case SEL_IS_ALIVE:
    case SEL_IS_RUNNING:
    case SEL_RUNNING_SOMEWHERE:
    case SEL_HOG_MODE:
    case SEL_BUFFER_FRAMES:
    case SEL_STREAM_ACTIVE:
    case SEL_STREAM_DIRECTION:
    case SEL_LATENCY:
    case SEL_SAFETY_OFFSET:
        *out_size = 4u;
        return noErr;
    case SEL_STREAMS:
        *out_size = 4u * (uint32_t)__builtin_popcount(directions_in(obj, addr->mScope));
        return noErr;
    case SEL_COMPOSITION:
        if (!aggregate_directions(obj)) return kAudioHardwareUnknownPropertyError;
        *out_size = 8u;
        return noErr;
    case SEL_NOMINAL_RATE:
    case SEL_NAME:
    case SEL_DEVICE_UID:
        *out_size = 8u;
        return noErr;
    case SEL_STEREO_PAIR:
        *out_size = 8u;
        return noErr;
    case SEL_CHANNEL_LAYOUT:
        if (!directions_in(obj, addr->mScope)) return kAudioHardwareUnknownPropertyError;
        *out_size = (uint32_t)sizeof(struct StereoChannelLayout);
        return noErr;
    case SEL_AVAIL_RATES:
    case SEL_BUFFER_RANGE:
        *out_size = (uint32_t)sizeof(struct AudioValueRange);
        return noErr;
    case SEL_STREAM_CONFIG:
        *out_size = directions_in(obj, addr->mScope) ? (uint32_t)sizeof(struct AudioBufferList) : 4u;
        return noErr;
    case SEL_DEVICE_FORMAT:
        if (!directions_in(obj, addr->mScope)) return kAudioHardwareUnknownPropertyError;
        *out_size = (uint32_t)sizeof(struct AudioStreamBasicDescription);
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

static int query_format_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t needed, void *out)
{
    uint32_t sel = addr->mSelector;
    switch (sel) {
    case SEL_AVAIL_RATES:
    case SEL_BUFFER_RANGE: {
        struct AudioValueRange rng;
        rng.mMinimum = (sel == SEL_AVAIL_RATES) ? XSIM_SAMPLE_RATE : (double)XSIM_MIN_FRAMES;
        rng.mMaximum = (sel == SEL_AVAIL_RATES) ? XSIM_SAMPLE_RATE : (double)XSIM_MAX_FRAMES;
        memcpy(out, &rng, sizeof(rng));
        return noErr;
    }
    case SEL_STREAM_CONFIG: {
        struct AudioBufferList abl;
        memset(&abl, 0, sizeof(abl));
        if (directions_in(obj, addr->mScope)) {
            abl.mNumberBuffers = 1u;
            abl.mBuffers[0].mNumberChannels = XSIM_CHANNELS;
            abl.mBuffers[0].mDataByteSize = __atomic_load_n(buffer_frames(obj), __ATOMIC_RELAXED) * XSIM_BYTES_PER_FRAME;
        }
        memcpy(out, &abl, needed);
        return noErr;
    }
    case SEL_DEVICE_FORMAT:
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
    case SEL_COMPOSITION:
    case SEL_NAME:
    case SEL_DEVICE_UID: {
        const void *own = copy_description(obj, sel == SEL_COMPOSITION ? 0 : sel == SEL_NAME ? "name" : "uid");
        if (own || sel == SEL_COMPOSITION) {
            memcpy(out, &own, sizeof(own));
            return own ? noErr : kAudioHardwareUnspecifiedError;
        }
        const char *name = directions(obj) == DIR_INPUT ? "xsim Virtual Microphone" : "xsim Virtual Audio";
        const char *uid = directions(obj) == DIR_INPUT ? XSIM_INPUT_UID : XSIM_OUTPUT_UID;
        void *cf = make_cfstring(sel == SEL_NAME ? name : uid);
        if (!cf) return kAudioHardwareUnknownPropertyError;
        memcpy(out, &cf, 8u);
        return noErr;
    }
    default:
        return kAudioHardwareUnknownPropertyError;
    }
}

static int query_prop_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t *size, void *out)
{
    uint32_t needed = 0;
    int st = query_prop_size(obj, addr, &needed);
    if (st != noErr) return st;
    if (!size || (!out && needed) || *size < needed) return kAudioHardwareBadPropertySizeError;
    *size = needed;
    if (needed == 0) return noErr;
    uint32_t sel = addr->mSelector;
    if (obj == kAudioObjectSystemObject) {
        const uint32_t devices[] = {XSIM_AUDIO_DEVICE_ID, XSIM_AUDIO_INPUT_DEVICE_ID};
        memcpy(out, devices + (sel == SEL_DEFAULT_INPUT), needed);
        return noErr;
    }
    switch (sel) {
    case SEL_IS_ALIVE:
    case SEL_STREAM_ACTIVE:
    case SEL_STREAM_DIRECTION: {
        uint32_t v = (sel == SEL_STREAM_DIRECTION && directions(obj) != DIR_INPUT) ? 0u : 1u;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_IS_RUNNING:
    case SEL_RUNNING_SOMEWHERE: {
        uint32_t v = 0u;
        lock_audio();
        for (int i = 0; i < MAX_IOPROCS; ++i) {
            if (g_slots[i].used && g_slots[i].running && (directions(g_slots[i].device_id) & directions(obj))) {
                v = 1u;
                break;
            }
        }
        unlock_audio();
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_CLASS: {
        uint32_t v = aggregate_directions(obj) ? CLASS_AGGREGATE : is_our_device(obj) ? CLASS_DEVICE : CLASS_STREAM;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_HOG_MODE: {
        int32_t v = -1;
        memcpy(out, &v, 4u);
        return noErr;
    }
    case SEL_BUFFER_FRAMES: {
        uint32_t frames = __atomic_load_n(buffer_frames(obj), __ATOMIC_RELAXED);
        memcpy(out, &frames, 4u);
        return noErr;
    }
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
        const uint32_t streams[] = {XSIM_AUDIO_STREAM_ID, XSIM_AUDIO_INPUT_STREAM_ID};
        memcpy(out, streams + (directions_in(obj, addr->mScope) == DIR_INPUT), needed);
        return noErr;
    }
    case SEL_STEREO_PAIR: {
        const uint32_t pair[XSIM_CHANNELS] = {1u, 2u};
        memcpy(out, pair, sizeof(pair));
        return noErr;
    }
    case SEL_CHANNEL_LAYOUT: {
        struct StereoChannelLayout layout;
        memset(&layout, 0, sizeof(layout));
        layout.mNumberChannelDescriptions = XSIM_CHANNELS;
        for (uint32_t c = 0; c < XSIM_CHANNELS; ++c) layout.mChannelDescriptions[c].mChannelLabel = c + 1u;
        memcpy(out, &layout, sizeof(layout));
        return noErr;
    }
    case SEL_NOMINAL_RATE: {
        double r = XSIM_SAMPLE_RATE;
        memcpy(out, &r, 8u);
        return noErr;
    }
    default:
        return query_format_data(obj, addr, needed, out);
    }
}

static int handles_property(uint32_t obj, const struct AudioObjectPropertyAddress *addr)
{
    if (!g_enabled || !addr) return 0;
    if (is_our_object(obj)) return 1;
    if (obj != kAudioObjectSystemObject) return 0;
    uint32_t size;
    return query_prop_size(obj, addr, &size) == noErr;
}

static unsigned char xsim_has_prop(uint32_t obj, const struct AudioObjectPropertyAddress *addr)
{
    if (!handles_property(obj, addr)) return AudioObjectHasProperty(obj, addr);
    uint32_t size;
    return query_prop_size(obj, addr, &size) == noErr;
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
    if (out_sz && handles_property(obj, addr)) {
        return query_prop_size(obj, addr, out_sz);
    }
    return AudioObjectGetPropertyDataSize(obj, addr, qsz, qd, out_sz);
}

/* Our device with this UID, or 0. */
static uint32_t device_for_uid(const void *uid)
{
    typedef unsigned char (*EqualFn)(const void *, const void *);
    EqualFn equal = (EqualFn)dlsym(RTLD_DEFAULT_PTR, "CFEqual");
    if (!equal || !uid) return 0u;
    for (uint32_t i = 0; i < XSIM_MAX_AGGREGATES + 2u; ++i) {
        const uint32_t base[] = {XSIM_AUDIO_DEVICE_ID, XSIM_AUDIO_INPUT_DEVICE_ID};
        uint32_t id = i < 2u ? base[i] : XSIM_AGGREGATE_BASE + i - 2u;
        const void *own = i < 2u ? make_cfstring(i ? XSIM_INPUT_UID : XSIM_OUTPUT_UID) : copy_description(id, "uid");
        int same = own && equal(own, uid);
        cf_release(own);
        if (same) return id;
    }
    return 0u;
}

/* Looks up a device of ours by its UID: 1 when that is what was asked and it
 * was found. */
static int find_device(const struct AudioObjectPropertyAddress *addr, uint32_t qsz, const void *qd, uint32_t *sz, void *out)
{
    const void *uid = 0;
    uint32_t id;
    if (!g_enabled || !addr || !sz || !out) return 0;
    if (addr->mSelector == SEL_DEVICE_FOR_UID && *sz >= sizeof(struct AudioValueTranslation)) {
        struct AudioValueTranslation t;
        memcpy(&t, out, sizeof(t));
        if (!t.mInputData || t.mInputDataSize < sizeof(uid) || !t.mOutputData || t.mOutputDataSize < sizeof(id)) return 0;
        memcpy(&uid, t.mInputData, sizeof(uid));
        if (!(id = device_for_uid(uid))) return 0;
        memcpy(t.mOutputData, &id, sizeof(id));
        return 1;
    }
    if (addr->mSelector == SEL_UID_TO_DEVICE && qd && qsz >= sizeof(uid) && *sz >= sizeof(id)) {
        memcpy(&uid, qd, sizeof(uid));
        if (!(id = device_for_uid(uid))) return 0;
        memcpy(out, &id, sizeof(id));
        *sz = sizeof(id);
        return 1;
    }
    return 0;
}

static int32_t xsim_get_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t qsz, const void *qd, uint32_t *sz, void *out)
{
    if (handles_property(obj, addr)) {
        return query_prop_data(obj, addr, sz, out);
    }
    if (obj == kAudioObjectSystemObject && find_device(addr, qsz, qd, sz, out)) return noErr;
    return AudioObjectGetPropertyData(obj, addr, qsz, qd, sz, out);
}

/* Which of our devices a description of an aggregate device names. */
static uint32_t described_directions(const void *description)
{
    typedef const void *(*AtFn)(const void *, long);
    typedef long (*CountFn)(const void *);
    typedef unsigned char (*EqualFn)(const void *, const void *);
    CFGetFn get = (CFGetFn)dlsym(RTLD_DEFAULT_PTR, "CFDictionaryGetValue");
    AtFn at = (AtFn)dlsym(RTLD_DEFAULT_PTR, "CFArrayGetValueAtIndex");
    CountFn count = (CountFn)dlsym(RTLD_DEFAULT_PTR, "CFArrayGetCount");
    EqualFn equal = (EqualFn)dlsym(RTLD_DEFAULT_PTR, "CFEqual");
    if (!g_enabled || !description || !get || !at || !count || !equal) return 0u;

    const void *names[] = {make_cfstring("subdevices"), make_cfstring("uid"), make_cfstring(XSIM_OUTPUT_UID),
                           make_cfstring(XSIM_INPUT_UID)};
    uint32_t found = 0u;
    if (names[0] && names[1] && names[2] && names[3]) {
        const void *devices = get(description, names[0]);
        for (long i = 0, n = devices ? count(devices) : 0; i < n; ++i) {
            const void *uid = get(at(devices, i), names[1]);
            if (uid && equal(uid, names[2])) found |= DIR_OUTPUT;
            if (uid && equal(uid, names[3])) found |= DIR_INPUT;
        }
    }
    for (int i = 0; i < 4; ++i) cf_release(names[i]);
    return found;
}

static void describe_aggregate(uint32_t i, const void *description, uint32_t dirs)
{
    const void *kept = cf_retain(description);
    lock_audio();
    const void *old = g_aggregates[i].description;
    g_aggregates[i].description = kept;
    __atomic_store_n(&g_aggregates[i].directions, dirs, __ATOMIC_RELEASE);
    unlock_audio();
    cf_release(old);
}

static int32_t xsim_set_data(uint32_t obj, const struct AudioObjectPropertyAddress *addr, uint32_t qsz, const void *qd, uint32_t sz, const void *data)
{
    if (is_our_object(obj) && addr) {
        if (addr->mSelector == SEL_BUFFER_FRAMES && data && sz == 4u) {
            uint32_t req = 0;
            memcpy(&req, data, 4u);
            if (req < XSIM_MIN_FRAMES) req = XSIM_MIN_FRAMES;
            if (req > XSIM_MAX_FRAMES) req = XSIM_MAX_FRAMES;
            __atomic_store_n(buffer_frames(obj), req, __ATOMIC_RELAXED);
            return noErr;
        }
        if (addr->mSelector == SEL_NOMINAL_RATE) {
            if (!data || sz != sizeof(double)) return kAudioHardwareBadPropertySizeError;
            double rate;
            memcpy(&rate, data, sizeof(rate));
            return rate == XSIM_SAMPLE_RATE ? noErr : kAudioHardwareUnspecifiedError;
        }
        if (addr->mSelector == SEL_COMPOSITION && aggregate_directions(obj) && data && sz == sizeof(void *)) {
            const void *description;
            memcpy(&description, data, sizeof(description));
            uint32_t dirs = described_directions(description);
            if (!dirs) return kAudioHardwareUnspecifiedError;
            describe_aggregate(obj - XSIM_AGGREGATE_BASE, description, dirs);
            return noErr;
        }
        /* Both channel settings are always left and right, and a callback gets
         * all streams, whichever it says it uses. */
        if (addr->mSelector == SEL_STEREO_PAIR || addr->mSelector == SEL_CHANNEL_LAYOUT ||
            addr->mSelector == SEL_STREAM_USAGE) {
            return noErr;
        }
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

static struct IOProcSlot *alloc_slot(uint32_t dev, int is_block, AudioDeviceIOProc fn, void *cd, AudioDeviceIOBlock blk)
{
    for (int i = 0; i < MAX_IOPROCS; ++i) {
        if (!g_slots[i].used) {
            memset(&g_slots[i], 0, sizeof(g_slots[i]));
            g_slots[i].device_id = dev;
            g_slots[i].used = 1;
            g_slots[i].is_block = is_block;
            g_slots[i].fn = fn;
            g_slots[i].client_data = cd;
            g_slots[i].sock_fd = -1;
            g_slots[i].input_fd = -1;
            if (is_block && blk) {
                typedef void *(*BlockCopyFn)(const void *);
                BlockCopyFn copy_fn = (BlockCopyFn)dlsym(RTLD_DEFAULT_PTR, "_Block_copy");
                if (!copy_fn || !(g_slots[i].block = copy_fn((const void *)blk))) {
                    g_slots[i].used = 0;
                    return 0;
                }
            }
            return &g_slots[i];
        }
    }
    return 0;
}

static struct IOProcSlot *find_slot(uint32_t dev, AudioDeviceIOProcID pid)
{
    for (int i = 0; i < MAX_IOPROCS; ++i) {
        if (g_slots[i].used && g_slots[i].device_id == dev && (AudioDeviceIOProcID)&g_slots[i] == pid) return &g_slots[i];
    }
    return 0;
}

static int32_t xsim_create_ioproc(uint32_t dev, AudioDeviceIOProc proc, void *cd, AudioDeviceIOProcID *out_id)
{
    if (!is_our_device(dev)) return AudioDeviceCreateIOProcID(dev, proc, cd, out_id);
    if (!proc || !out_id) return kAudioHardwareUnspecifiedError;
    lock_audio();
    struct IOProcSlot *slot = alloc_slot(dev, 0, proc, cd, 0);
    unlock_audio();
    if (!slot) return kAudioHardwareUnspecifiedError;
    *out_id = (AudioDeviceIOProcID)slot;
    return noErr;
}

static int32_t xsim_create_ioproc_block(AudioDeviceIOProcID *out_id, uint32_t dev, void *dq, AudioDeviceIOBlock blk)
{
    if (!is_our_device(dev)) return AudioDeviceCreateIOProcIDWithBlock(out_id, dev, dq, blk);
    if (!blk || !out_id) return kAudioHardwareUnspecifiedError;
    lock_audio();
    struct IOProcSlot *slot = alloc_slot(dev, 1, 0, 0, blk);
    unlock_audio();
    if (!slot) return kAudioHardwareUnspecifiedError;
    *out_id = (AudioDeviceIOProcID)slot;
    return noErr;
}

static int32_t stop_io(uint32_t dev, AudioDeviceIOProcID pid, int destroy)
{
    lock_audio();
    struct IOProcSlot *slot = find_slot(dev, pid);
    if (!slot || slot->stopping) {
        unlock_audio();
        return kAudioHardwareBadObjectError;
    }
    slot->stopping = 1;
    slot->running = 0;
    void *th = slot->thread;
    if (slot->sock_fd >= 0) slot->shutdown_fn(slot->sock_fd, 2); /* SHUT_RDWR */
    if (slot->input_fd >= 0) slot->shutdown_fn(slot->input_fd, 2);
    unlock_audio();

    /* Shutdown wakes a blocked read. Only the worker closes its descriptor.
     * Keep the slot reserved until the last callback returns. */
    int status = th ? pthread_join(th, 0) : 0;
    lock_audio();
    slot->stopping = 0;
    if (status != 0) {
        unlock_audio();
        return kAudioHardwareUnspecifiedError;
    }
    slot->thread = 0;
    void *blk = destroy ? slot->block : 0;
    if (destroy) memset(slot, 0, sizeof(*slot));
    unlock_audio();
    if (blk) {
        typedef void (*BlockRelFn)(const void *);
        BlockRelFn rel_fn = (BlockRelFn)dlsym(RTLD_DEFAULT_PTR, "_Block_release");
        if (rel_fn) rel_fn(blk);
    }
    return noErr;
}

static int32_t xsim_destroy_ioproc(uint32_t dev, AudioDeviceIOProcID pid)
{
    if (!is_our_device(dev)) return AudioDeviceDestroyIOProcID(dev, pid);
    return stop_io(dev, pid, 1);
}

static int open_stream(uint32_t direction)
{
    int fd = connect_audio_socket(g_socket_path);
    if (fd >= 0 && send_stream_header(fd, direction) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int32_t xsim_device_start(uint32_t dev, AudioDeviceIOProcID pid)
{
    if (!is_our_device(dev)) return AudioDeviceStart(dev, pid);
    lock_audio();
    struct IOProcSlot *slot = find_slot(dev, pid);
    if (!slot || slot->stopping) {
        unlock_audio();
        return kAudioHardwareBadObjectError;
    }
    if (slot->running) {
        unlock_audio();
        return noErr;
    }
    /* Reap a worker that exited after host disconnect before restarting. */
    if (slot->thread && (slot->sock_fd >= 0 || slot->input_fd >= 0 || pthread_join(slot->thread, 0) != 0)) {
        unlock_audio();
        return kAudioHardwareUnspecifiedError;
    }
    slot->thread = 0;
    slot->shutdown_fn = (ShutdownFn)dlsym(RTLD_DEFAULT_PTR, "shutdown");
    slot->read_fn = (ReadFn)dlsym(RTLD_DEFAULT_PTR, "read");
    uint32_t dirs = directions(dev);
    if ((dirs & DIR_OUTPUT) && slot->shutdown_fn) slot->sock_fd = open_stream(DIR_OUTPUT);
    if ((dirs & DIR_INPUT) && slot->shutdown_fn && slot->read_fn) slot->input_fd = open_stream(DIR_INPUT);
    void *th = 0;
    slot->running = 1;
    slot->sample_cursor = (uint64_t)sample_of(mach_absolute_time());
    if (((dirs & DIR_OUTPUT) && slot->sock_fd < 0) || ((dirs & DIR_INPUT) && slot->input_fd < 0) ||
        pthread_create(&th, 0, audio_thread, slot) != 0) {
        slot->running = 0;
        if (slot->sock_fd >= 0) close(slot->sock_fd);
        if (slot->input_fd >= 0) close(slot->input_fd);
        slot->sock_fd = -1;
        slot->input_fd = -1;
        unlock_audio();
        return kAudioHardwareUnspecifiedError;
    }
    slot->thread = th;
    unlock_audio();
    return noErr;
}

/* The devices have run since the process started, so any time will do. */
static int32_t xsim_device_start_at(uint32_t dev, AudioDeviceIOProcID pid, struct AudioTimeStamp *when, uint32_t flags)
{
    if (!is_our_device(dev)) return AudioDeviceStartAtTime(dev, pid, when, flags);
    return xsim_device_start(dev, pid);
}

static int32_t xsim_nearest_start(uint32_t dev, struct AudioTimeStamp *when, uint32_t flags)
{
    if (!is_our_device(dev)) return AudioDeviceGetNearestStartTime(dev, when, flags);
    return noErr;
}

static int32_t xsim_device_stop(uint32_t dev, AudioDeviceIOProcID pid)
{
    if (!is_our_device(dev)) return AudioDeviceStop(dev, pid);
    return stop_io(dev, pid, 0);
}

static int32_t xsim_get_time(uint32_t dev, struct AudioTimeStamp *ts)
{
    if (!is_our_device(dev) || !ts) return AudioDeviceGetCurrentTime(dev, ts);
    int running = 0;
    lock_audio();
    for (int i = 0; i < MAX_IOPROCS; ++i) running |= g_slots[i].running && g_slots[i].device_id == dev;
    unlock_audio();
    if (!running) return kAudioHardwareNotRunningError;
    uint64_t now = mach_absolute_time();
    *ts = stamp(sample_of(now), now);
    return noErr;
}

static int32_t xsim_translate_time(uint32_t dev, const struct AudioTimeStamp *from, struct AudioTimeStamp *to)
{
    if (!is_our_device(dev) || !from || !to) return AudioDeviceTranslateTime(dev, from, to);
    if (from->mFlags & 1u) {
        *to = stamp(from->mSampleTime, host_time_of(from->mSampleTime));
    } else if (from->mFlags & 2u) {
        *to = stamp(sample_of(from->mHostTime), from->mHostTime);
    } else {
        return kAudioHardwareUnspecifiedError;
    }
    return noErr;
}

static int32_t xsim_create_aggregate(const void *description, uint32_t *out_id)
{
    uint32_t dirs = described_directions(description);
    if (!dirs || !out_id) return AudioHardwareCreateAggregateDevice(description, out_id);
    for (uint32_t i = 0; i < XSIM_MAX_AGGREGATES; ++i) {
        uint32_t none = 0u;
        if (!__atomic_compare_exchange_n(&g_aggregates[i].directions, &none, dirs, 0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
            continue;
        }
        g_aggregates[i].frames = XSIM_FRAMES_PER_BUF;
        describe_aggregate(i, description, dirs);
        *out_id = XSIM_AGGREGATE_BASE + i;
        return noErr;
    }
    return kAudioHardwareUnspecifiedError;
}

static int32_t xsim_destroy_aggregate(uint32_t dev)
{
    if (!g_enabled || !aggregate_directions(dev)) return AudioHardwareDestroyAggregateDevice(dev);
    describe_aggregate(dev - XSIM_AGGREGATE_BASE, 0, 0u);
    return noErr;
}

static unsigned char xsim_exists(uint32_t obj)
{
    return is_our_object(obj) ? 1 : AudioObjectExists(obj);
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
XSIM_AUDIO_INTERPOSE(xsim_device_start_at, AudioDeviceStartAtTime);
XSIM_AUDIO_INTERPOSE(xsim_nearest_start, AudioDeviceGetNearestStartTime);
XSIM_AUDIO_INTERPOSE(xsim_translate_time, AudioDeviceTranslateTime);
XSIM_AUDIO_INTERPOSE(xsim_create_aggregate, AudioHardwareCreateAggregateDevice);
XSIM_AUDIO_INTERPOSE(xsim_destroy_aggregate, AudioHardwareDestroyAggregateDevice);
XSIM_AUDIO_INTERPOSE(xsim_exists, AudioObjectExists);
