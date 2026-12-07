/* Freestanding iOS Simulator (platform 7) minimal MIG host adapter for
 * com.apple.SystemConfiguration.configd backed by live Linux/container net state.
 */
#include <stddef.h>
#include <stdint.h>

extern uint32_t mach_task_self_;
extern uint32_t bootstrap_port;
extern const uint64_t NDR_record;

extern int bootstrap_check_in(uint32_t bp, const char *service_name, uint32_t *sp);
extern int mach_msg(void *msg, int option, uint32_t send_size, uint32_t rcv_size,
                    uint32_t rcv_name, uint32_t timeout, uint32_t notify);
extern int mach_port_deallocate(uint32_t task, uint32_t name);
extern int mach_vm_deallocate(uint32_t task, uint64_t address, uint64_t size);

extern int open(const char *path, int oflag, ...);
extern long read(int fd, void *buf, size_t count);
extern int close(int fd);
extern int printf(const char *, ...);
extern int snprintf(char *str, size_t size, const char *format, ...);
extern int fflush(void *);
extern void *memset(void *, int, size_t);
extern void *memcpy(void *, const void *, size_t);
extern int memcmp(const void *, const void *, size_t);
extern size_t strlen(const char *);
extern int strcmp(const char *, const char *);
extern unsigned long strtoul(const char *, char **, int);

struct xsim_sockaddr {
    uint8_t sa_len;
    uint8_t sa_family;
    char sa_data[14];
};

struct xsim_in_addr {
    uint32_t s_addr;
};

struct xsim_sockaddr_in {
    uint8_t sin_len;
    uint8_t sin_family;
    uint16_t sin_port;
    struct xsim_in_addr sin_addr;
    char sin_zero[8];
};

struct xsim_ifaddrs {
    struct xsim_ifaddrs *ifa_next;
    char *ifa_name;
    unsigned int ifa_flags;
    struct xsim_sockaddr *ifa_addr;
    struct xsim_sockaddr *ifa_netmask;
    struct xsim_sockaddr *ifa_dstaddr;
    void *ifa_data;
};

extern int getifaddrs(struct xsim_ifaddrs **ifap);
extern void freeifaddrs(struct xsim_ifaddrs *ifa);
extern const char *inet_ntop(int af, const void *src, char *dst, uint32_t size);

enum {
    X_AF_INET = 2,
    X_IFF_UP = 0x1,
    X_IFF_LOOPBACK = 0x8,
    X_O_RDONLY = 0,

    X_MACH_SEND_MSG = 0x1,
    X_MACH_RCV_MSG = 0x2,
    X_MACH_MSG_SUCCESS = 0,
    X_MACH_MSGH_BITS_COMPLEX = 0x80000000u,
    X_MACH_MSG_PORT_DESCRIPTOR = 0,
    X_MACH_MSG_OOL_DESCRIPTOR = 1,
    X_MACH_MSG_OOL_PORTS_DESCRIPTOR = 2,
    X_MACH_MSG_OOL_VOLATILE_DESCRIPTOR = 3,
    X_MACH_MSG_TYPE_MAKE_SEND = 20,
    X_MACH_MSG_VIRTUAL_COPY = 1,

    X_MIG_BAD_ID = -303,
    X_SC_STATUS_OK = 0,
    X_SC_STATUS_NO_KEY = 1001,

    X_MSG_CONFIGOPEN = 20000,
    X_MSG_CONFIGGET = 20010,
    X_MSG_CONFIGGET_M = 20016,
    X_MSG_NOTIFYVIAPORT = 20021,
    X_MSG_NOTIFYCANCEL = 20024,
    X_MSG_NOTIFYSET = 20025,
};

#pragma pack(push, 4)
struct xsim_mach_msg_header {
    uint32_t msgh_bits;
    uint32_t msgh_size;
    uint32_t msgh_remote_port;
    uint32_t msgh_local_port;
    uint32_t msgh_voucher_port;
    int32_t msgh_id;
};

struct xsim_mach_port_desc {
    uint32_t name;
    uint32_t pad1;
    uint16_t pad2;
    uint8_t disposition;
    uint8_t type;
};

struct xsim_mach_ool_desc {
    uint64_t address;
    uint8_t deallocate;
    uint8_t copy;
    uint8_t pad1;
    uint8_t type;
    uint32_t size;
};

struct xsim_reply_configopen {
    struct xsim_mach_msg_header hdr;
    uint32_t msgh_descriptor_count;
    struct xsim_mach_port_desc server;
    uint64_t ndr;
    int32_t sc_status;
};

struct xsim_reply_configget {
    struct xsim_mach_msg_header hdr;
    uint32_t msgh_descriptor_count;
    struct xsim_mach_ool_desc data;
    uint64_t ndr;
    uint32_t data_cnt;
    int32_t new_instance;
    int32_t sc_status;
};

struct xsim_reply_configget_m {
    struct xsim_mach_msg_header hdr;
    uint32_t msgh_descriptor_count;
    struct xsim_mach_ool_desc data;
    uint64_t ndr;
    uint32_t data_cnt;
    int32_t sc_status;
};

struct xsim_reply_notify_status {
    struct xsim_mach_msg_header hdr;
    uint64_t ndr;
    int32_t ret_code;
    int32_t sc_status;
};

struct xsim_reply_mig_error {
    struct xsim_mach_msg_header hdr;
    uint64_t ndr;
    int32_t ret_code;
};
#pragma pack(pop)

_Static_assert(sizeof(struct xsim_mach_msg_header) == 24, "mach header size");
_Static_assert(sizeof(struct xsim_mach_port_desc) == 12, "port desc size");
_Static_assert(sizeof(struct xsim_mach_ool_desc) == 16, "ool desc size");
_Static_assert(sizeof(struct xsim_reply_configopen) == 0x34, "configopen reply size");
_Static_assert(sizeof(struct xsim_reply_configget) == 0x40, "configget reply size");
_Static_assert(sizeof(struct xsim_reply_configget_m) == 0x3c, "configget_m reply size");
_Static_assert(sizeof(struct xsim_reply_notify_status) == 0x28, "notify reply size");
_Static_assert(sizeof(struct xsim_reply_mig_error) == 0x24, "mig error reply size");

struct xsim_net_snapshot {
    char ifname[32];
    char ip[32];
    char mask[32];
    char gateway[32];
    char dns_servers[8][64];
    size_t dns_count;
    char search_domains[8][128];
    size_t search_count;
};

static char g_xml_buf[16384];

static size_t read_text_file(const char *primary, const char *fallback, char *buf, size_t cap) {
    if (cap == 0u) return 0u;
    int fd = open(primary, X_O_RDONLY);
    if (fd < 0 && fallback != NULL) {
        fd = open(fallback, X_O_RDONLY);
    }
    if (fd < 0) {
        buf[0] = '\0';
        return 0u;
    }
    size_t used = 0u;
    while (used + 1u < cap) {
        long n = read(fd, buf + used, cap - 1u - used);
        if (n <= 0) break;
        used += (size_t)n;
    }
    close(fd);
    buf[used] = '\0';
    return used;
}

static int is_space(char ch) {
    return ch == ' ' || ch == '\t' || ch == '\r';
}

static void parse_default_route(char *gw_ifname, size_t gw_if_cap, char *gw_ip, size_t gw_ip_cap) {
    gw_ifname[0] = '\0';
    gw_ip[0] = '\0';

    char buf[8192];
    size_t n = read_text_file("/Volumes/SystemRoot/proc/net/route", "/proc/net/route", buf, sizeof(buf));
    if (n == 0u) return;

    char *cur = buf;
    while (*cur != '\0') {
        char *eol = cur;
        while (*eol != '\0' && *eol != '\n') eol++;
        if (*eol == '\n') {
            *eol = '\0';
            eol++;
        }

        char *cols[8] = {0};
        int ncols = 0;
        char *p = cur;
        while (*p != '\0' && ncols < 8) {
            while (*p != '\0' && is_space(*p)) p++;
            if (*p == '\0') break;
            cols[ncols++] = p;
            while (*p != '\0' && !is_space(*p)) p++;
            if (*p != '\0') {
                *p = '\0';
                p++;
            }
        }

        if (ncols >= 4 && strcmp(cols[1], "00000000") == 0) {
            unsigned long flags = strtoul(cols[3], NULL, 16);
            if ((flags & 0x2ul) != 0ul) {
                uint32_t gw_raw = (uint32_t)strtoul(cols[2], NULL, 16);
                if (gw_raw != 0u) {
                    struct xsim_in_addr ga;
                    ga.s_addr = gw_raw;
                    inet_ntop(X_AF_INET, &ga, gw_ip, (uint32_t)gw_ip_cap);
                    snprintf(gw_ifname, gw_if_cap, "%s", cols[0]);
                    return;
                }
            }
        }
        cur = eol;
    }
}

static void parse_resolv_conf(struct xsim_net_snapshot *net) {
    char buf[4096];
    size_t n = read_text_file("/etc/resolv.conf", "/Volumes/SystemRoot/etc/resolv.conf", buf, sizeof(buf));
    if (n == 0u) return;

    char *cur = buf;
    while (*cur != '\0') {
        char *eol = cur;
        while (*eol != '\0' && *eol != '\n') eol++;
        if (*eol == '\n') {
            *eol = '\0';
            eol++;
        }
        for (char *c = cur; *c != '\0'; ++c) {
            if (*c == '#' || *c == ';') {
                *c = '\0';
                break;
            }
        }

        char *toks[12] = {0};
        int ntoks = 0;
        char *p = cur;
        while (*p != '\0' && ntoks < 12) {
            while (*p != '\0' && is_space(*p)) p++;
            if (*p == '\0') break;
            toks[ntoks++] = p;
            while (*p != '\0' && !is_space(*p)) p++;
            if (*p != '\0') {
                *p = '\0';
                p++;
            }
        }
        if (ntoks >= 2 && strcmp(toks[0], "nameserver") == 0 && net->dns_count < 8u) {
            snprintf(net->dns_servers[net->dns_count], sizeof(net->dns_servers[0]), "%s", toks[1]);
            net->dns_count++;
        } else if (ntoks >= 2 &&
                   (strcmp(toks[0], "search") == 0 || strcmp(toks[0], "domain") == 0)) {
            for (int i = 1; i < ntoks && net->search_count < 8u; ++i) {
                snprintf(net->search_domains[net->search_count], sizeof(net->search_domains[0]), "%s", toks[i]);
                net->search_count++;
            }
        }
        cur = eol;
    }
}

static void gather_net_snapshot(struct xsim_net_snapshot *net) {
    memset(net, 0, sizeof(*net));
    parse_default_route(net->ifname, sizeof(net->ifname), net->gateway, sizeof(net->gateway));
    parse_resolv_conf(net);

    struct xsim_ifaddrs *ifap = NULL;
    if (getifaddrs(&ifap) == 0 && ifap != NULL) {
        int matched_route_if = 0;
        for (struct xsim_ifaddrs *p = ifap; p != NULL; p = p->ifa_next) {
            if (!p->ifa_name || !p->ifa_addr) continue;
            if ((p->ifa_flags & X_IFF_UP) == 0u || (p->ifa_flags & X_IFF_LOOPBACK) != 0u) continue;
            if (p->ifa_addr->sa_family != X_AF_INET) continue;
            const struct xsim_sockaddr_in *sin = (const struct xsim_sockaddr_in *)p->ifa_addr;
            if (sin->sin_addr.s_addr == 0u) continue;

            int is_preferred = (net->ifname[0] != '\0' && strcmp(p->ifa_name, net->ifname) == 0);
            if (net->ip[0] == '\0' || (is_preferred && !matched_route_if)) {
                snprintf(net->ifname, sizeof(net->ifname), "%s", p->ifa_name);
                inet_ntop(X_AF_INET, &sin->sin_addr, net->ip, (uint32_t)sizeof(net->ip));
                if (p->ifa_netmask && p->ifa_netmask->sa_family == X_AF_INET) {
                    const struct xsim_sockaddr_in *nm = (const struct xsim_sockaddr_in *)p->ifa_netmask;
                    inet_ntop(X_AF_INET, &nm->sin_addr, net->mask, (uint32_t)sizeof(net->mask));
                } else {
                    snprintf(net->mask, sizeof(net->mask), "255.255.255.0");
                }
                if (is_preferred) {
                    matched_route_if = 1;
                }
            }
        }
        freeifaddrs(ifap);
    }

    if (net->ifname[0] == '\0') {
        snprintf(net->ifname, sizeof(net->ifname), "eth0");
    }
    if (net->ip[0] == '\0') {
        snprintf(net->ip, sizeof(net->ip), "127.0.0.1");
        snprintf(net->mask, sizeof(net->mask), "255.0.0.0");
    }
}

struct xsim_xml_writer {
    char *buf;
    size_t cap;
    size_t pos;
};

static void xml_raw(struct xsim_xml_writer *w, const char *s) {
    size_t n = strlen(s);
    if (w->pos < w->cap) {
        size_t avail = w->cap - 1u - w->pos;
        size_t copy_n = (n < avail) ? n : avail;
        if (copy_n > 0u) {
            memcpy(w->buf + w->pos, s, copy_n);
        }
        w->pos += copy_n;
        w->buf[w->pos] = '\0';
    }
}

static void xml_escaped(struct xsim_xml_writer *w, const char *s) {
    for (const char *p = s; *p != '\0'; ++p) {
        if (*p == '<') xml_raw(w, "&lt;");
        else if (*p == '>') xml_raw(w, "&gt;");
        else if (*p == '&') xml_raw(w, "&amp;");
        else {
            char one[2] = {*p, '\0'};
            xml_raw(w, one);
        }
    }
}

static void xml_string_elem(struct xsim_xml_writer *w, const char *s) {
    xml_raw(w, "<string>");
    xml_escaped(w, s);
    xml_raw(w, "</string>");
}

static void xml_key(struct xsim_xml_writer *w, const char *k) {
    xml_raw(w, "<key>");
    xml_escaped(w, k);
    xml_raw(w, "</key>");
}

static void xml_header(struct xsim_xml_writer *w) {
    xml_raw(w,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" "
            "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
            "<plist version=\"1.0\">\n");
}

static void xml_footer(struct xsim_xml_writer *w) {
    xml_raw(w, "</plist>\n");
}

static void emit_dict_setup_global_ipv4(struct xsim_xml_writer *w) {
    xml_raw(w, "<dict>");
    xml_key(w, "ServiceOrder");
    xml_raw(w, "<array>");
    xml_string_elem(w, "xsim-primary");
    xml_raw(w, "</array></dict>");
}

static void emit_dict_setup_iface(struct xsim_xml_writer *w, const struct xsim_net_snapshot *net) {
    xml_raw(w, "<dict>");
    xml_key(w, "DeviceName");
    xml_string_elem(w, net->ifname);
    xml_key(w, "Type");
    xml_string_elem(w, "Ethernet");
    xml_raw(w, "</dict>");
}

static void emit_dict_state_ipv4(struct xsim_xml_writer *w, const struct xsim_net_snapshot *net) {
    xml_raw(w, "<dict>");
    xml_key(w, "Addresses");
    xml_raw(w, "<array>");
    xml_string_elem(w, net->ip);
    xml_raw(w, "</array>");
    xml_key(w, "InterfaceName");
    xml_string_elem(w, net->ifname);
    if (net->gateway[0] != '\0') {
        xml_key(w, "Router");
        xml_string_elem(w, net->gateway);
    }
    xml_key(w, "SubnetMasks");
    xml_raw(w, "<array>");
    xml_string_elem(w, net->mask);
    xml_raw(w, "</array></dict>");
}

static void emit_dict_state_dns(struct xsim_xml_writer *w, const struct xsim_net_snapshot *net) {
    xml_raw(w, "<dict>");
    if (net->dns_count > 0u) {
        xml_key(w, "ServerAddresses");
        xml_raw(w, "<array>");
        for (size_t i = 0; i < net->dns_count; ++i) {
            xml_string_elem(w, net->dns_servers[i]);
        }
        xml_raw(w, "</array>");
    }
    if (net->search_count > 0u) {
        xml_key(w, "SearchDomains");
        xml_raw(w, "<array>");
        for (size_t i = 0; i < net->search_count; ++i) {
            xml_string_elem(w, net->search_domains[i]);
        }
        xml_raw(w, "</array>");
    }
    xml_raw(w, "</dict>");
}

static void emit_dict_state_proxies(struct xsim_xml_writer *w) {
    xml_raw(w, "<dict/>");
}

static void emit_dict_iface_link(struct xsim_xml_writer *w) {
    xml_raw(w, "<dict>");
    xml_key(w, "Active");
    xml_raw(w, "<true/></dict>");
}

static void xml_data_base64(struct xsim_xml_writer *w, const unsigned char *src, size_t len) {
    static const char b64[] =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    xml_raw(w, "<data>");
    for (size_t i = 0u; i < len; i += 3u) {
        unsigned int a = src[i];
        unsigned int b = (i + 1u < len) ? src[i + 1u] : 0u;
        unsigned int c = (i + 2u < len) ? src[i + 2u] : 0u;
        unsigned int triple = (a << 16u) | (b << 8u) | c;
        char quad[5];
        quad[0] = b64[(triple >> 18u) & 0x3fu];
        quad[1] = b64[(triple >> 12u) & 0x3fu];
        quad[2] = (i + 1u < len) ? b64[(triple >> 6u) & 0x3fu] : '=';
        quad[3] = (i + 2u < len) ? b64[triple & 0x3fu] : '=';
        quad[4] = '\0';
        xml_raw(w, quad);
    }
    xml_raw(w, "</data>\n");
}

static void emit_wrapped_xml_entry(
    struct xsim_xml_writer *outer,
    const char *key,
    const char *inner_xml,
    size_t inner_len
) {
    xml_key(outer, key);
    xml_data_base64(outer, (const unsigned char *)inner_xml, inner_len);
}

static size_t build_multiple_xml(const struct xsim_net_snapshot *net, char *out, size_t cap) {
    char link_key[96];
    snprintf(link_key, sizeof(link_key), "State:/Network/Interface/%s/Link", net->ifname);

    const char *keys[6] = {
        "Setup:/Network/Global/IPv4",
        "Setup:/Network/Service/xsim-primary/Interface",
        "State:/Network/Service/xsim-primary/IPv4",
        "State:/Network/Service/xsim-primary/DNS",
        "State:/Network/Service/xsim-primary/Proxies",
        link_key,
    };

    struct xsim_xml_writer w = {out, cap, 0u};
    xml_header(&w);
    xml_raw(&w, "<dict>\n");

    for (int i = 0; i < 6; ++i) {
        char inner[2048];
        struct xsim_xml_writer iw = {inner, sizeof(inner), 0u};
        xml_header(&iw);
        switch (i) {
            case 0: emit_dict_setup_global_ipv4(&iw); break;
            case 1: emit_dict_setup_iface(&iw, net); break;
            case 2: emit_dict_state_ipv4(&iw, net); break;
            case 3: emit_dict_state_dns(&iw, net); break;
            case 4: emit_dict_state_proxies(&iw); break;
            case 5: emit_dict_iface_link(&iw); break;
        }
        xml_footer(&iw);
        emit_wrapped_xml_entry(&w, keys[i], inner, iw.pos);
    }

    xml_raw(&w, "</dict>\n");
    xml_footer(&w);
    return w.pos;
}

static int buf_contains_ascii(const uint8_t *hay, size_t hlen, const char *needle) {
    size_t nlen = strlen(needle);
    if (!hay || nlen == 0u || hlen < nlen) return 0;
    for (size_t i = 0; i + nlen <= hlen; ++i) {
        if (memcmp(hay + i, needle, nlen) == 0) {
            return 1;
        }
    }
    return 0;
}

static size_t build_single_key_xml(
    const struct xsim_net_snapshot *net,
    const uint8_t *raw_key_plist,
    uint32_t raw_key_len,
    char *out,
    size_t cap,
    int *found
) {
    *found = 1;
    struct xsim_xml_writer w = {out, cap, 0u};
    char link_key[96];
    snprintf(link_key, sizeof(link_key), "State:/Network/Interface/%s/Link", net->ifname);

    if (buf_contains_ascii(raw_key_plist, raw_key_len, "Setup:/Network/Global/IPv4")) {
        xml_header(&w);
        emit_dict_setup_global_ipv4(&w);
        xml_raw(&w, "\n");
        xml_footer(&w);
        return w.pos;
    }
    if (buf_contains_ascii(raw_key_plist, raw_key_len, "Setup:/Network/Service/xsim-primary/Interface")) {
        xml_header(&w);
        emit_dict_setup_iface(&w, net);
        xml_raw(&w, "\n");
        xml_footer(&w);
        return w.pos;
    }
    if (buf_contains_ascii(raw_key_plist, raw_key_len, "State:/Network/Service/xsim-primary/IPv4")) {
        xml_header(&w);
        emit_dict_state_ipv4(&w, net);
        xml_raw(&w, "\n");
        xml_footer(&w);
        return w.pos;
    }
    if (buf_contains_ascii(raw_key_plist, raw_key_len, "State:/Network/Service/xsim-primary/DNS")) {
        xml_header(&w);
        emit_dict_state_dns(&w, net);
        xml_raw(&w, "\n");
        xml_footer(&w);
        return w.pos;
    }
    if (buf_contains_ascii(raw_key_plist, raw_key_len, "State:/Network/Service/xsim-primary/Proxies")) {
        xml_header(&w);
        emit_dict_state_proxies(&w);
        xml_raw(&w, "\n");
        xml_footer(&w);
        return w.pos;
    }
    if (buf_contains_ascii(raw_key_plist, raw_key_len, link_key)) {
        xml_header(&w);
        emit_dict_iface_link(&w);
        xml_raw(&w, "\n");
        xml_footer(&w);
        return w.pos;
    }
    *found = 0;
    return 0u;
}

static void cleanup_incoming_descriptors(const uint8_t *msg, uint32_t buf_cap) {
    const struct xsim_mach_msg_header *hdr = (const struct xsim_mach_msg_header *)msg;
    if ((hdr->msgh_bits & X_MACH_MSGH_BITS_COMPLEX) == 0u) return;
    if (sizeof(*hdr) + 4u > buf_cap) return;

    uint32_t dcount = 0;
    memcpy(&dcount, msg + sizeof(*hdr), sizeof(dcount));
    size_t off = sizeof(*hdr) + 4u;
    for (uint32_t i = 0; i < dcount; ++i) {
        if (off + 12u > buf_cap) break;
        uint8_t dtype = msg[off + 11u];
        if (dtype == X_MACH_MSG_PORT_DESCRIPTOR) {
            struct xsim_mach_port_desc pd;
            memcpy(&pd, msg + off, sizeof(pd));
            if (pd.name != 0u) {
                mach_port_deallocate(mach_task_self_, pd.name);
            }
            off += sizeof(pd);
        } else if (dtype == X_MACH_MSG_OOL_DESCRIPTOR || dtype == X_MACH_MSG_OOL_VOLATILE_DESCRIPTOR) {
            if (off + sizeof(struct xsim_mach_ool_desc) > buf_cap) break;
            struct xsim_mach_ool_desc od;
            memcpy(&od, msg + off, sizeof(od));
            if (od.address != 0u && od.size > 0u) {
                mach_vm_deallocate(mach_task_self_, od.address, od.size);
            }
            off += sizeof(od);
        } else if (dtype == X_MACH_MSG_OOL_PORTS_DESCRIPTOR) {
            if (off + 16u > buf_cap) break;
            off += 16u;
        } else {
            break;
        }
    }
}

static void send_reply(void *reply, uint32_t reply_size) {
    const struct xsim_mach_msg_header *hdr = (const struct xsim_mach_msg_header *)reply;
    int rc = mach_msg(reply, X_MACH_SEND_MSG, reply_size, 0u, 0u, 0u, 0u);
    printf("xsim-configd-host reply id=%d size=%u rc=0x%x\n", hdr->msgh_id, reply_size, (unsigned)rc);
    fflush(0);
}

int main(void) {
    uint32_t service_port = 0;
    int ci = bootstrap_check_in(bootstrap_port, "com.apple.SystemConfiguration.configd", &service_port);
    printf("xsim-configd-host check_in rc=%d port=%u\n", ci, service_port);
    fflush(0);
    if (ci != 0 || service_port == 0u) {
        return 2;
    }

    printf("xsim-configd-host ready port=%u\n", service_port);
    fflush(0);

    for (;;) {
        _Alignas(8) uint8_t rx[8192];
        memset(rx, 0, sizeof(rx));
        int rc = mach_msg(rx, X_MACH_RCV_MSG, 0u, (uint32_t)sizeof(rx), service_port, 0u, 0u);
        if (rc != X_MACH_MSG_SUCCESS) {
            printf("xsim-configd-host mach_msg_rcv rc=0x%x\n", (unsigned)rc);
            fflush(0);
            return 3;
        }

        const struct xsim_mach_msg_header *req = (const struct xsim_mach_msg_header *)rx;
        printf("xsim-configd-host recv id=%d bits=0x%x size=%u rport=%u\n",
               req->msgh_id, req->msgh_bits, req->msgh_size, req->msgh_remote_port);
        fflush(0);
        uint32_t remote_bits = req->msgh_bits & 0x1fu;
        if (req->msgh_remote_port == 0u) {
            cleanup_incoming_descriptors(rx, (uint32_t)sizeof(rx));
            continue;
        }

        if (req->msgh_id == X_MSG_CONFIGOPEN) {
            cleanup_incoming_descriptors(rx, (uint32_t)sizeof(rx));
            struct xsim_reply_configopen rep;
            memset(&rep, 0, sizeof(rep));
            rep.hdr.msgh_bits = X_MACH_MSGH_BITS_COMPLEX | remote_bits;
            rep.hdr.msgh_size = (uint32_t)sizeof(rep);
            rep.hdr.msgh_remote_port = req->msgh_remote_port;
            rep.hdr.msgh_local_port = 0u;
            rep.hdr.msgh_id = X_MSG_CONFIGOPEN + 100;
            rep.msgh_descriptor_count = 1u;
            rep.server.name = service_port;
            rep.server.disposition = X_MACH_MSG_TYPE_MAKE_SEND;
            rep.server.type = X_MACH_MSG_PORT_DESCRIPTOR;
            rep.ndr = NDR_record;
            rep.sc_status = X_SC_STATUS_OK;
            send_reply(&rep, (uint32_t)sizeof(rep));
        } else if (req->msgh_id == X_MSG_CONFIGGET_M) {
            cleanup_incoming_descriptors(rx, (uint32_t)sizeof(rx));
            struct xsim_net_snapshot net;
            gather_net_snapshot(&net);
            size_t xml_len = build_multiple_xml(&net, g_xml_buf, sizeof(g_xml_buf));

            struct xsim_reply_configget_m rep;
            memset(&rep, 0, sizeof(rep));
            rep.hdr.msgh_bits = X_MACH_MSGH_BITS_COMPLEX | remote_bits;
            rep.hdr.msgh_size = (uint32_t)sizeof(rep);
            rep.hdr.msgh_remote_port = req->msgh_remote_port;
            rep.hdr.msgh_local_port = 0u;
            rep.hdr.msgh_id = X_MSG_CONFIGGET_M + 100;
            rep.msgh_descriptor_count = 1u;
            rep.data.address = (uint64_t)(uintptr_t)g_xml_buf;
            rep.data.deallocate = 0u;
            rep.data.copy = X_MACH_MSG_VIRTUAL_COPY;
            rep.data.type = X_MACH_MSG_OOL_DESCRIPTOR;
            rep.data.size = (uint32_t)xml_len;
            rep.ndr = NDR_record;
            rep.data_cnt = (uint32_t)xml_len;
            rep.sc_status = X_SC_STATUS_OK;
            send_reply(&rep, (uint32_t)sizeof(rep));
        } else if (req->msgh_id == X_MSG_CONFIGGET) {
            struct xsim_net_snapshot net;
            gather_net_snapshot(&net);

            const uint8_t *raw_key = NULL;
            uint32_t raw_key_len = 0u;
            if ((req->msgh_bits & X_MACH_MSGH_BITS_COMPLEX) != 0u) {
                uint32_t dcount = 0u;
                memcpy(&dcount, rx + sizeof(*req), sizeof(dcount));
                if (dcount >= 1u && rx[sizeof(*req) + 4u + 11u] == X_MACH_MSG_OOL_DESCRIPTOR) {
                    struct xsim_mach_ool_desc od;
                    memcpy(&od, rx + sizeof(*req) + 4u, sizeof(od));
                    raw_key = (const uint8_t *)(uintptr_t)od.address;
                    raw_key_len = od.size;
                }
            }

            int found = 0;
            size_t xml_len = build_single_key_xml(&net, raw_key, raw_key_len, g_xml_buf, sizeof(g_xml_buf), &found);
            cleanup_incoming_descriptors(rx, (uint32_t)sizeof(rx));

            struct xsim_reply_configget rep;
            memset(&rep, 0, sizeof(rep));
            rep.hdr.msgh_bits = X_MACH_MSGH_BITS_COMPLEX | remote_bits;
            rep.hdr.msgh_size = (uint32_t)sizeof(rep);
            rep.hdr.msgh_remote_port = req->msgh_remote_port;
            rep.hdr.msgh_local_port = 0u;
            rep.hdr.msgh_id = X_MSG_CONFIGGET + 100;
            rep.msgh_descriptor_count = 1u;
            rep.data.address = found ? (uint64_t)(uintptr_t)g_xml_buf : 0u;
            rep.data.deallocate = 0u;
            rep.data.copy = X_MACH_MSG_VIRTUAL_COPY;
            rep.data.type = X_MACH_MSG_OOL_DESCRIPTOR;
            rep.data.size = found ? (uint32_t)xml_len : 0u;
            rep.ndr = NDR_record;
            rep.data_cnt = found ? (uint32_t)xml_len : 0u;
            rep.new_instance = found ? 1 : 0;
            rep.sc_status = found ? X_SC_STATUS_OK : X_SC_STATUS_NO_KEY;
            send_reply(&rep, (uint32_t)sizeof(rep));
        } else if (req->msgh_id == X_MSG_NOTIFYVIAPORT ||
                   req->msgh_id == X_MSG_NOTIFYCANCEL ||
                   req->msgh_id == X_MSG_NOTIFYSET) {
            cleanup_incoming_descriptors(rx, (uint32_t)sizeof(rx));
            struct xsim_reply_notify_status rep;
            memset(&rep, 0, sizeof(rep));
            rep.hdr.msgh_bits = remote_bits;
            rep.hdr.msgh_size = (uint32_t)sizeof(rep);
            rep.hdr.msgh_remote_port = req->msgh_remote_port;
            rep.hdr.msgh_local_port = 0u;
            rep.hdr.msgh_id = req->msgh_id + 100;
            rep.ndr = NDR_record;
            rep.ret_code = 0;
            rep.sc_status = X_SC_STATUS_OK;
            send_reply(&rep, (uint32_t)sizeof(rep));
        } else {
            printf("xsim-configd-host unsupported msgh_id=%d\n", req->msgh_id);
            fflush(0);
            cleanup_incoming_descriptors(rx, (uint32_t)sizeof(rx));
            struct xsim_reply_mig_error rep;
            memset(&rep, 0, sizeof(rep));
            rep.hdr.msgh_bits = remote_bits;
            rep.hdr.msgh_size = (uint32_t)sizeof(rep);
            rep.hdr.msgh_remote_port = req->msgh_remote_port;
            rep.hdr.msgh_local_port = 0u;
            rep.hdr.msgh_id = req->msgh_id + 100;
            rep.ndr = NDR_record;
            rep.ret_code = X_MIG_BAD_ID;
            send_reply(&rep, (uint32_t)sizeof(rep));
        }
    }
}
