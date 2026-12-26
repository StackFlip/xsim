/* Qt input packets become Mach events sent to the guest's registered receive
 * port: our own message when xsim's input library registered, an Indigo event
 * when Apple's did. Application dispatch remains the guest's job.
 *
 * Registrations are received for the bridge's whole lifetime, as CoreSimulator's
 * IndigoLegacyHIDServices does from a dispatch source (handleReceive, VM 0x5153).
 * The newest live registrant replaces the previous event port (setEventSendPort:,
 * VM 0x5361) and the replaced send right is released (CoreSimDeviceIO
 * -[SimMachPort dealloc], VM 0x5c17). One Mach thread owns every client right;
 * a reader thread forwards whole Qt packets to a private port in the same set. */
#include "indigo_wire.h"
#include "input_protocol.h"
#include "iosurface_export.h"
#include "bootstrap_legacy.h"
#include "frame_sha256.h"
extern uint32_t mach_task_self_, bootstrap_port;
extern int mach_port_allocate(uint32_t,int,uint32_t *), mach_port_insert_right(uint32_t,uint32_t,uint32_t,int);
extern int mach_port_deallocate(uint32_t,uint32_t), mach_port_destroy(uint32_t,uint32_t);
extern int mach_port_move_member(uint32_t,uint32_t,uint32_t), mach_port_type(uint32_t,uint32_t,uint32_t *);
extern int mach_port_get_refs(uint32_t,uint32_t,int,uint32_t *), mach_port_mod_refs(uint32_t,uint32_t,int,int);
extern int mach_port_request_notification(uint32_t,uint32_t,int,uint32_t,uint32_t,int,uint32_t *);
extern int mach_port_get_attributes(uint32_t,uint32_t,int,void *,uint32_t *);
extern int bootstrap_register(uint32_t,const char *,uint32_t);
extern int mach_msg(void *,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t,uint32_t);
extern void mach_msg_destroy(void *);
extern uint64_t mach_absolute_time(void);
extern int printf(const char *,...), fflush(void *), close(int), shutdown(int,int);
extern long read(int,void *,unsigned long), strtol(const char *,char **,int);
extern int *__error(void);
extern char *getenv(const char *);
extern int getpid(void);
extern int pthread_create(void **,const void *,void *(*)(void *),void *), pthread_join(void *,void **);

#define FORWARDED_PACKET 0x5851494eu /* Private reader-to-Mach-thread message ids. */
#define FORWARDED_END 0x5851454eu
#define DEAD_NAME_NOTIFICATION 72u   /* osfmk/mach/notify.h MACH_NOTIFY_DEAD_NAME */
#define SEND_INVALID_DEST 0x10000003
#define RECEIVE_TOO_LARGE 0x10004004

static int trace_origin;
static uint64_t last_touch_ts, last_key_ts;

struct Client { uint32_t port; int own, audit_available; uint32_t audit[8]; };
struct Bridge {
    uint32_t listener, input;
    struct Client target;
    unsigned long accepted, refused, retired, replaced, undelivered;
};
struct Reader { int fd; uint32_t port; };

static void read_audit(const unsigned char *message, unsigned capacity, struct Client *client)
{
    uint32_t size=xsim_read_u32(message+4);
    client->audit_available=0;
    if(size>capacity || size>UINT32_MAX-3) return;
    uint32_t offset=(size+3)&~3u;
    if(offset<=capacity && capacity-offset>=52 && !xsim_read_u32(message+offset) &&
       xsim_read_u32(message+offset+4)>=52 && xsim_read_u32(message+offset+4)<=capacity-offset) {
        for(unsigned i=0;i<8;++i) client->audit[i]=xsim_read_u32(message+offset+20+i*4);
        client->audit_available=1;
    }
}

static void observe_registration(const unsigned char *message, const struct Client *client)
{
    printf("Indigo registration provenance: host_pid=%d destination_port=%u audit_available=%d",
           getpid(),xsim_read_u32(message+8),client->audit_available);
    if(client->audit_available) printf(" audit_pid=%u audit_generation=%u audit=%u,%u,%u,%u,%u,%u,%u,%u",
        client->audit[5],client->audit[7],client->audit[0],client->audit[1],client->audit[2],client->audit[3],
        client->audit[4],client->audit[5],client->audit[6],client->audit[7]);
    else printf(" audit_pid=unavailable");
    printf("\n");fflush(0);
}

/* osfmk/mach/port.h mach_port_status_t: mps_qlimit and mps_msgcount are words 3 and 4.
 * The count includes notifications queued on the listener, not only registrations. */
static void queue_state(uint32_t port, uint32_t *queued, uint32_t *limit)
{
    uint32_t status[10]={0}, words=10;
    *queued=*limit=UINT32_MAX;
    if(!mach_port_get_attributes(mach_task_self_,port,2,status,&words) && words==10) { *limit=status[3]; *queued=status[4]; }
}

struct TouchState { int touching[2]; double x[2]; double y[2]; };

static const uint32_t k_button_codes[5] = {
    XSIM_BUTTON_HOME, XSIM_BUTTON_LOCK, XSIM_BUTTON_RINGER, XSIM_BUTTON_VOLUME_UP, XSIM_BUTTON_VOLUME_DOWN
};

static int button_slot(uint32_t code)
{
    for (int i = 0; i < 5; ++i) {
        if (k_button_codes[i] == code) return i;
    }
    return -1;
}

static int send_indigo(const struct Client *client,uint64_t sequence,int cleanup,uint32_t type,
                       const struct TouchState *touch,int use_multi,uint32_t code,uint32_t state)
{
    unsigned char message[XSIM_INDIGO_MULTITOUCH_SIZE] __attribute__((aligned(8)));
    _Static_assert(sizeof(struct xsim_input_event)<=sizeof(message),"input event fits");
    uint32_t port=client->port;
    uint64_t time=mach_absolute_time();
    if(type==XSIM_INPUT_TOUCH) {
        uint64_t real_now=time;
        if(state==XSIM_INPUT_DOWN) {
            if(last_touch_ts && time<=last_touch_ts) time=last_touch_ts+1000000ULL;
        } else if(last_touch_ts) {
            uint64_t spaced=last_touch_ts+4000000ULL;
            uint64_t cap=real_now+64000000ULL;
            if(time<spaced) time=spaced<cap?spaced:cap;
            if(time<=last_touch_ts) time=last_touch_ts+1000ULL;
        }
        last_touch_ts=time;
    }
    uint32_t size=XSIM_INDIGO_TOUCH_SIZE;
    if(type==XSIM_INPUT_KEYBOARD) {
        if(last_key_ts && time<=last_key_ts) time=last_key_ts+1000000ULL;
        last_key_ts=time;
    }
    if(client->own) {
        struct xsim_input_event *event=(void *)message;
        *event=(struct xsim_input_event){.bits=19,.size=sizeof(*event),.remote_port=port,.id=XSIM_INPUT_EVENT,
            .time=time,.type=type,.code=code,.state=state,
            .touching={(uint32_t)touch->touching[0],(uint32_t)touch->touching[1]},
            .x={touch->x[0],touch->x[1]},.y={touch->y[0],touch->y[1]}};
        size=sizeof(*event);
    } else if(type==XSIM_INPUT_KEYBOARD) {
        xsim_indigo_keyboard(message,port,time,7,code,state==XSIM_INPUT_DOWN);
        size=XSIM_INDIGO_KEYBOARD_SIZE;
    } else if(type==XSIM_INPUT_BUTTON) {
        xsim_indigo_button(message,port,time,code,state==XSIM_INPUT_DOWN);
        size=XSIM_INDIGO_KEYBOARD_SIZE;
    } else if(use_multi) {
        int m0=(touch->touching[0] && code==0 && state==XSIM_INPUT_MOVE);
        int m1=(touch->touching[1] && code==1 && state==XSIM_INPUT_MOVE);
        xsim_indigo_multitouch(message,port,time,touch->x[0],touch->y[0],touch->touching[0],m0,
                               touch->x[1],touch->y[1],touch->touching[1],m1);
        size=XSIM_INDIGO_MULTITOUCH_SIZE;
    } else {
        unsigned slot=code<2?code:0u;
        xsim_indigo_touch(message,port,time,touch->x[slot],touch->y[slot],state!=XSIM_INPUT_UP,state==XSIM_INPUT_MOVE);
    }
    char hash[65],payload_hash[65];
    if(trace_origin) {
        unsigned char digest[32];const char *hex="0123456789abcdef";
        xsim_frame_sha256(message,size,digest);
        for(unsigned i=0;i<32;++i){hash[2*i]=hex[digest[i]>>4];hash[2*i+1]=hex[digest[i]&15];}
        hash[64]=0;
        xsim_frame_sha256(message+24,size-24,digest);
        for(unsigned i=0;i<32;++i){payload_hash[2*i]=hex[digest[i]>>4];payload_hash[2*i+1]=hex[digest[i]&15];}
        payload_hash[64]=0;
    }
    int result=mach_msg(message,1|0x10,size,0,0,5000,0);
    if(trace_origin) {
        uint32_t target=type==XSIM_INPUT_KEYBOARD?XSIM_INDIGO_KEYBOARD_TARGET:type==XSIM_INPUT_BUTTON?XSIM_INDIGO_MAIN_SCREEN_BUTTONS_TARGET:XSIM_INDIGO_MAIN_SCREEN_TARGET;
        printf("Indigo input provenance: host_pid=%d input_sequence=%llu cleanup_release=%d destination_port=%u timestamp=%llu type=%u state=%u code=%u target=%u message_bytes=%u message_sha256=%s payload_bytes=%u payload_sha256=%s send_result=%d registration_audit_available=%d",
            getpid(),(unsigned long long)sequence,cleanup,port,(unsigned long long)time,type,state,code,
            target,size,hash,size-24,payload_hash,result,client->audit_available);
        if(client->audit_available) printf(" registration_audit_pid=%u registration_audit_generation=%u",client->audit[5],client->audit[7]);
        else printf(" registration_audit_pid=unavailable");
        printf("\n");fflush(0);
    }
    return result;
}

/* XNU adds the dead-name notification's reference when it converts the send
 * right (osfmk/ipc/ipc_right.c:715-726). Releases the actual count of a name that
 * is really dead and returns it; 0 means the name is not a dead name. */
static long release_dead(uint32_t port)
{
    uint32_t type=0,refs=0;
    if(mach_port_type(mach_task_self_,port,&type) || !(type&0x00100000u)) return 0;
    if(mach_port_get_refs(mach_task_self_,port,4,&refs) || !refs || refs>INT32_MAX ||
       mach_port_mod_refs(mach_task_self_,port,4,-(int)refs)) return -1;
    return refs;
}

/* A notification alone is a hint; only a really dead right retires the client. */
static int retire(struct Bridge *bridge,const char *cause)
{
    uint32_t port=bridge->target.port,type=0;
    long refs=port?release_dead(port):0;
    if(refs<=0) return (int)refs;
    struct Client old=bridge->target;
    bridge->target=(struct Client){0};
    ++bridge->retired;
    type=0;
    int after=mach_port_type(mach_task_self_,port,&type);
    printf("Indigo client retired: host_pid=%d event_port=%u cause=%s dead_refs_released=%ld type_after_result=%d audit_pid=%u\n",
           getpid(),port,cause,refs,after,old.audit_available?old.audit[5]:0); fflush(0);
    return after==15?1:-1; /* KERN_INVALID_NAME after the final release. */
}

/* Original SimHIDSystem sends a 24-byte header, id 0, with this service as
 * COPY_SEND and its new event receive right as MAKE_SEND (SimulatorHID
 * -[SimHIDSystem initUsingHIDService:error:], VM 0x55b2-0x55d7); it arrives
 * as MOVE_SEND. -[SimMachPort initWithMachPort:options:error:] (CoreSimDeviceIO
 * VM 0x589c-0x591f) refuses a null or dead port and one with no send right. */
static int registration(struct Bridge *bridge,unsigned char *message,unsigned capacity)
{
    struct Client client={.port=xsim_read_u32(message+8)};
    uint32_t bits=xsim_read_u32(message),size=xsim_read_u32(message+4),id=xsim_read_u32(message+20),type=0;
    client.own=id==XSIM_INPUT_REGISTER;
    read_audit(message,capacity,&client);
    if(trace_origin) observe_registration(message,&client);
    const char *refusal=0;
    if(size!=24 || (id && !client.own) || (bits&0x80000000u) || (bits&0x1f)!=17 || !client.port) refusal="not an Indigo registration";
    else if(client.port==0xffffffffu) refusal="event port died before the registration was received";
    else if(mach_port_type(mach_task_self_,client.port,&type) || !(type&0x00010000u)) refusal="event port is no longer a live send right";
    else if(client.port==bridge->target.port) {
        /* The current client registered the same port again; the receive
         * merged it into the existing name (ipc_kmsg.c:3393-3401). */
        int result=mach_port_deallocate(mach_task_self_,client.port);
        printf("Indigo registration repeated by the current client: host_pid=%d event_port=%u duplicate_release_result=%d\n",
               getpid(),client.port,result); fflush(0);
        return result?-1:0;
    } else {
        uint32_t previous=0;
        /* XNU refuses a dead-name request on a name that is already dead
         * (osfmk/ipc/ipc_right.c:587-622). */
        if(mach_port_request_notification(mach_task_self_,client.port,DEAD_NAME_NOTIFICATION,0,bridge->listener,21,&previous))
            refusal="event port died before its death could be watched";
        if(previous) mach_port_deallocate(mach_task_self_,previous);
    }
    if(refusal) {
        ++bridge->refused;
        mach_msg_destroy(message);
        printf("Indigo registration refused: host_pid=%d reason=%s bits=0x%x size=%u event_port=%u id=%u audit_pid=%u\n",
               getpid(),refusal,bits,size,client.port,id,client.audit_available?client.audit[5]:0); fflush(0);
        return 0;
    }
    struct Client old=bridge->target;
    const char *replaced="none";
    bridge->target=client;
    ++bridge->accepted;
    if(old.port) {
        ++bridge->replaced;
        long refs=release_dead(old.port);
        if(!refs) {
            /* Releasing the last reference cancels the dead-name request;
             * XNU then posts a port-deleted notification (ipc_right.c:1092-1124).
             * A client that dies at this moment leaves the notification's
             * reference on a dead name, released by the second check. */
            if(mach_port_deallocate(mach_task_self_,old.port)) return -1;
            refs=release_dead(old.port);
        }
        if(refs<0) return -1;
        replaced=refs?"dead":"live";
    }
    uint32_t queued=0,limit=0;
    queue_state(bridge->listener,&queued,&limit);
    printf("Indigo registration accepted: host_pid=%d registration=%lu library=%s event_port=%u audit_pid=%u audit_generation=%u replaced_port=%u replaced=%s replaced_audit_pid=%u listener_queued=%u listener_queue_limit=%u\n",
           getpid(),bridge->accepted,client.own?"xsim":"Apple",client.port,client.audit_available?client.audit[5]:0,client.audit_available?client.audit[7]:0,
           old.port,replaced,old.audit_available?old.audit[5]:0,queued,limit); fflush(0);
    return 0;
}

static int forward(uint32_t port,uint32_t id,const unsigned char *body,uint32_t length)
{
    unsigned char message[24+XSIM_INPUT_SIZE] __attribute__((aligned(8)))={0};
    xsim_write_u32(message,19); xsim_write_u32(message+4,24+length); xsim_write_u32(message+8,port);
    xsim_write_u32(message+20,id);
    for(uint32_t i=0;i<length;++i) message[24+i]=body[i];
    return mach_msg(message,1,24+length,0,0,0,0);
}

/* This thread holds no client right. It reads whole Qt packets and forwards
 * them unchanged; the Mach thread validates and delivers them in order. */
static void *read_qt(void *argument)
{
    struct Reader *reader=argument;
    unsigned char packet[XSIM_INPUT_SIZE],end[4]={0};
    for(;;) {
        unsigned length=0;
        while(length<sizeof(packet)) {
            long count=read(reader->fd,packet+length,sizeof(packet)-length);
            if(count<0 && *__error()==4) continue;
            if(count<=0) { if(count<0 || length) end[0]=6; break; }
            length+=(unsigned)count;
        }
        if(length!=sizeof(packet)) break;
        if(forward(reader->port,FORWARDED_PACKET,packet,sizeof(packet))) return 0;
    }
    forward(reader->port,FORWARDED_END,end,sizeof(end));
    return 0;
}

int main(int argc,char **argv)
{
    if(argc<2 || argc>3) { printf("Usage: indigo-input-bridge <Darwin-Qt-input-socket> [event-limit]\n"); return 2; }
    long limit=argc==3?strtol(argv[2],0,10):0;
    if(limit<0 || limit>1000000) return 2;
    const char *trace=getenv("XSIM_INDIGO_TRACE_ORIGIN");
    trace_origin=trace && trace[0]=='1' && !trace[1];
    struct Bridge bridge={0};
    uint32_t set=0;
    if(mach_port_allocate(mach_task_self_,1,&bridge.listener) || mach_port_insert_right(mach_task_self_,bridge.listener,bridge.listener,20) ||
       mach_port_allocate(mach_task_self_,1,&bridge.input) || mach_port_insert_right(mach_task_self_,bridge.input,bridge.input,20) ||
       mach_port_allocate(mach_task_self_,3,&set) || mach_port_move_member(mach_task_self_,bridge.listener,set) ||
       mach_port_move_member(mach_task_self_,bridge.input,set)) return 3;
    uint32_t context=0;
    int registration_result=xsim_bootstrap_host_context(bootstrap_port,&context);
    if(!registration_result) registration_result=bootstrap_register(context,"IndigoHIDRegistrationPort",bridge.listener);
    if(context) mach_port_deallocate(mach_task_self_,context);
    if(registration_result) return 3;
    int fd=xsim_display_connect(argv[1]);
    if(fd<0) return 5;
    struct Reader reader={fd,bridge.input};
    void *thread=0;
    if(pthread_create(&thread,0,read_qt,&reader)) return 5;
    printf("Continuous Indigo registration listener ready\n");
    printf("Indigo registrations are received for the bridge lifetime: host_pid=%d listener_port=%u input_port=%u port_set=%u qt_input_connected=1\n",
           getpid(),bridge.listener,bridge.input,set); fflush(0);
    unsigned char keys[256]={0},buttons[5]={0}; struct TouchState touch={0};
    uint64_t previous=0; long delivered=0; int failure=0, reader_ended=0;
    for(;;) {
        unsigned char message[1024] __attribute__((aligned(8)))={0};
        int result=mach_msg(message,2|0x03000000,0,sizeof(message),set,0,0);
        if(result==RECEIVE_TOO_LARGE) {
            /* Without MACH_RCV_LARGE the kernel dequeues and destroys it. */
            printf("Indigo registration port dropped an oversized message\n"); fflush(0);
            continue;
        }
        if(result) { printf("Indigo receive failed: result=0x%x\n",result); fflush(0); failure=4; break; }
        uint32_t local=xsim_read_u32(message+12),id=xsim_read_u32(message+20);
        if(local==bridge.listener) {
            if(id==DEAD_NAME_NOTIFICATION) {
                int retired=0;
                if(xsim_read_u32(message+4)==36 && !(xsim_read_u32(message)&0x80000000u) &&
                   bridge.target.port && xsim_read_u32(message+32)==bridge.target.port)
                    retired=retire(&bridge,"dead-name notification");
                mach_msg_destroy(message);
                if(retired<0) { failure=10; break; }
            } else if(id>=64 && id<=72) mach_msg_destroy(message); /* Port-deleted and other notifications. */
            else if(registration(&bridge,message,sizeof(message))) { failure=10; break; }
            continue;
        }
        if(local!=bridge.input || (xsim_read_u32(message)&0x80000000u)) { mach_msg_destroy(message); continue; }
        if(id==FORWARDED_END) { failure=message[24]; reader_ended=1; break; }
        if(id!=FORWARDED_PACKET || xsim_read_u32(message+4)!=24+XSIM_INPUT_SIZE) { mach_msg_destroy(message); continue; }
        const unsigned char *packet=message+24;
        uint32_t type=xsim_read_u32(packet+12), code=xsim_read_u32(packet+40),state=xsim_read_u32(packet+44);
        uint64_t sequence=xsim_read_u64(packet+16);
        double x=xsim_input_double(packet+24),y=xsim_input_double(packet+32);
        int bslot=type==XSIM_INPUT_BUTTON?button_slot(code):-1;
        int valid=xsim_read_u32(packet)==XSIM_INPUT_MAGIC && xsim_read_u32(packet+4)==XSIM_INPUT_VERSION &&
                  xsim_read_u32(packet+8)==XSIM_INPUT_SIZE && sequence>previous;
        if(type==XSIM_INPUT_KEYBOARD) valid=valid && code>0 && code<256 && x==0 && y==0 &&
            ((state==XSIM_INPUT_DOWN && !keys[code]) || (state==XSIM_INPUT_UP && keys[code]));
        else if(type==XSIM_INPUT_BUTTON) valid=valid && bslot>=0 && x==0 && y==0 &&
            ((state==XSIM_INPUT_DOWN && !buttons[bslot]) || (state==XSIM_INPUT_UP && buttons[bslot]));
        else if(type==XSIM_INPUT_TOUCH) valid=valid && code<2u && x>=0 && x<=1 && y>=0 && y<=1 &&
            ((state==XSIM_INPUT_DOWN && !touch.touching[code]) || ((state==XSIM_INPUT_UP || state==XSIM_INPUT_MOVE) && touch.touching[code]));
        else valid=0;
        if(!valid) { printf("Rejected malformed or out-of-order Qt input\n"); failure=7; break; }
        previous=sequence;
        int use_multi=0;
        if(type==XSIM_INPUT_KEYBOARD) keys[code]=state==XSIM_INPUT_DOWN;
        else if(type==XSIM_INPUT_BUTTON) buttons[bslot]=state==XSIM_INPUT_DOWN;
        else {
            int prev_active=touch.touching[0]+touch.touching[1];
            touch.touching[code]=state!=XSIM_INPUT_UP;
            touch.x[code]=x; touch.y[code]=y;
            use_multi=(prev_active==2) || (touch.touching[0] && touch.touching[1]);
        }
        if(!bridge.target.port) {
            ++bridge.undelivered;
            printf("Qt input not delivered: no live registered Indigo client: sequence=%llu type=%u state=%u code=%u\n",
                   (unsigned long long)sequence,type,state,code); fflush(0);
            continue;
        }
        result=send_indigo(&bridge.target,sequence,0,type,&touch,use_multi,code,state);
        if(result) {
            ++bridge.undelivered;
            printf("Qt input not delivered: send_result=0x%x event_port=%u sequence=%llu type=%u state=%u code=%u\n",
                   result,bridge.target.port,(unsigned long long)sequence,type,state,code); fflush(0);
            if(result==SEND_INVALID_DEST && retire(&bridge,"send to a dead event port")<0) { failure=10; break; }
            continue;
        }
        ++delivered;
        printf("Qt input delivered as actual Indigo Mach event: sequence=%llu type=%u state=%u code=%u x=%f y=%f event_port=%u audit_pid=%u\n",
               (unsigned long long)sequence,type,state,code,x,y,bridge.target.port,
               bridge.target.audit_available?bridge.target.audit[5]:0); fflush(0);
        if(limit && delivered>=limit) break;
    }
    /* Release any held input when the Qt channel closes, using real events. */
    if(bridge.target.port) {
        for(unsigned finger=0;finger<2;++finger) {
            if(touch.touching[finger]) {
                touch.touching[finger]=0;
                int multi=touch.touching[1-finger];
                send_indigo(&bridge.target,previous,1,XSIM_INPUT_TOUCH,&touch,multi,finger,XSIM_INPUT_UP);
            }
        }
        for(unsigned code=1;code<256;++code)
            if(keys[code]) send_indigo(&bridge.target,previous,1,XSIM_INPUT_KEYBOARD,&touch,0,code,XSIM_INPUT_UP);
        for(unsigned idx=0;idx<5;++idx)
            if(buttons[idx]) send_indigo(&bridge.target,previous,1,XSIM_INPUT_BUTTON,&touch,0,k_button_codes[idx],XSIM_INPUT_UP);
        if(retire(&bridge,"bridge exit")==0) mach_port_deallocate(mach_task_self_,bridge.target.port);
    }
    /* Destroying the private port fails a blocked forward; shutdown ends a blocked read. */
    mach_port_destroy(mach_task_self_,bridge.input);
    if(!reader_ended) shutdown(fd,0);
    pthread_join(thread,0);
    close(fd); mach_port_destroy(mach_task_self_,bridge.listener); mach_port_destroy(mach_task_self_,set);
    printf("Continuous Indigo sender cleanup completed: delivered=%ld undelivered=%lu registrations_accepted=%lu refused=%lu replaced=%lu retired=%lu application input verification=false\n",
           delivered,bridge.undelivered,bridge.accepted,bridge.refused,bridge.replaced,bridge.retired); fflush(0);
    return failure;
}
