/* Host Linux /var/run/mDNSResponder IPC bridge for iOS Simulator (x86_64 / arm64). */
#define _POSIX_C_SOURCE 200809L
#define _DEFAULT_SOURCE

#include <arpa/inet.h>
#include <arpa/nameser.h>
#include <errno.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <resolv.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

enum {
    XSIM_DNSSD_VERSION = 1u,
    XSIM_DNSSD_DAEMON_VERSION = 288112000u,
    XSIM_DNSSD_MAX_DATALEN = 65536u,
    XSIM_CANCEL_RING_CAP = 256u,
    XSIM_MAX_ADDR_ITEMS = 64u,

    XSIM_OP_CONNECTION_REQUEST = 1u,
    XSIM_OP_QUERY_REQUEST = 8u,
    XSIM_OP_GETPROPERTY_REQUEST = 13u,
    XSIM_OP_ADDRINFO_REQUEST = 15u,
    XSIM_OP_CANCEL_REQUEST = 63u,

    XSIM_OP_QUERY_REPLY = 68u,
    XSIM_OP_ADDRINFO_REPLY = 72u,

    XSIM_FLAG_MORE_COMING = 0x1u,
    XSIM_FLAG_ADD = 0x2u,

    XSIM_ERR_NOERROR = 0,
    XSIM_ERR_NO_SUCH_NAME = -65538,
    XSIM_ERR_BAD_PARAM = -65540,
    XSIM_ERR_UNSUPPORTED = -65544,
    XSIM_ERR_NO_SUCH_RECORD = -65554,

    XSIM_RRTYPE_A = 1u,
    XSIM_RRTYPE_AAAA = 28u,
    XSIM_RRCLASS_IN = 1u,
};

#pragma pack(push, 1)
struct xsim_ipc_msg_hdr {
    uint32_t version;
    uint32_t datalen;
    uint32_t ipc_flags;
    uint32_t op;
    uint8_t client_context[8];
    uint32_t reg_index;
};
#pragma pack(pop)

_Static_assert(sizeof(struct xsim_ipc_msg_hdr) == 28, "ipc_msg_hdr size");

struct xsim_reply_item {
    int32_t err;
    uint16_t rrtype;
    uint16_t rrclass;
    uint16_t rdlen;
    uint32_t ttl;
    int is_add;
    uint8_t rdata[4096];
};

struct xsim_conn {
    int sd;
    int is_shared;
    int closed;
    int refcount;
    pthread_mutex_t write_mu;
    pthread_mutex_t cancel_mu;
    uint8_t cancelled[XSIM_CANCEL_RING_CAP][8];
    size_t cancel_count;
    size_t cancel_head;
};

struct xsim_resolve_task {
    struct xsim_conn *conn;
    uint32_t op;
    uint32_t flags;
    uint32_t ifindex;
    uint32_t protocol;
    uint16_t rrtype;
    uint16_t rrclass;
    uint8_t ctx[8];
    char name[1024];
};

static volatile sig_atomic_t g_stop = 0;
static FILE *g_log = NULL;
static pthread_mutex_t g_log_mu = PTHREAD_MUTEX_INITIALIZER;

static void on_signal(int sig) {
    (void)sig;
    g_stop = 1;
}

static void log_msg(const char *fmt, ...) {
    va_list ap;
    pthread_mutex_lock(&g_log_mu);
    FILE *out = g_log ? g_log : stderr;
    va_start(ap, fmt);
    vfprintf(out, fmt, ap);
    va_end(ap);
    fflush(out);
    pthread_mutex_unlock(&g_log_mu);
}

static uint16_t read_be16(const uint8_t *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | (uint16_t)p[1]);
}

static uint32_t read_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static void write_be16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v >> 8);
    p[1] = (uint8_t)(v & 0xffu);
}

static void write_be32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v >> 24);
    p[1] = (uint8_t)((v >> 16) & 0xffu);
    p[2] = (uint8_t)((v >> 8) & 0xffu);
    p[3] = (uint8_t)(v & 0xffu);
}

static void conn_retain(struct xsim_conn *c) {
    pthread_mutex_lock(&c->write_mu);
    c->refcount++;
    pthread_mutex_unlock(&c->write_mu);
}

static void conn_release(struct xsim_conn *c) {
    int free_now = 0;
    pthread_mutex_lock(&c->write_mu);
    c->refcount--;
    if (c->refcount == 0) {
        free_now = 1;
    }
    pthread_mutex_unlock(&c->write_mu);
    if (free_now) {
        if (c->sd >= 0) {
            close(c->sd);
        }
        pthread_mutex_destroy(&c->write_mu);
        pthread_mutex_destroy(&c->cancel_mu);
        free(c);
    }
}

static void conn_mark_cancelled(struct xsim_conn *c, const uint8_t ctx[8]) {
    pthread_mutex_lock(&c->cancel_mu);
    for (size_t i = 0; i < c->cancel_count; ++i) {
        if (memcmp(c->cancelled[i], ctx, 8) == 0) {
            pthread_mutex_unlock(&c->cancel_mu);
            return;
        }
    }
    if (c->cancel_count < XSIM_CANCEL_RING_CAP) {
        memcpy(c->cancelled[c->cancel_count++], ctx, 8);
    } else {
        memcpy(c->cancelled[c->cancel_head], ctx, 8);
        c->cancel_head = (c->cancel_head + 1u) % XSIM_CANCEL_RING_CAP;
    }
    pthread_mutex_unlock(&c->cancel_mu);
}

static int conn_is_cancelled(struct xsim_conn *c, const uint8_t ctx[8]) {
    int found = 0;
    pthread_mutex_lock(&c->cancel_mu);
    for (size_t i = 0; i < c->cancel_count; ++i) {
        if (memcmp(c->cancelled[i], ctx, 8) == 0) {
            found = 1;
            break;
        }
    }
    pthread_mutex_unlock(&c->cancel_mu);
    return found;
}

static int send_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, p + sent, len - sent, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        sent += (size_t)n;
    }
    return 0;
}

static int send_be32(int fd, int32_t val) {
    uint8_t b[4];
    write_be32(b, (uint32_t)val);
    return send_all(fd, b, sizeof(b));
}

static int recv_exact_with_fd(int sd, uint8_t *buf, size_t len, int *errsd_out) {
    size_t got = 0;
    while (got < len) {
        struct iovec iov;
        iov.iov_base = buf + got;
        iov.iov_len = len - got;

        char cbuf[CMSG_SPACE(sizeof(int) * 4)];
        memset(cbuf, 0, sizeof(cbuf));

        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf;
        msg.msg_controllen = sizeof(cbuf);

        ssize_t n = recvmsg(sd, &msg, 0);
        if (n < 0) {
            if (errno == EINTR) {
                if (g_stop) {
                    return -1;
                }
                continue;
            }
            return -1;
        }

        for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm != NULL; cm = CMSG_NXTHDR(&msg, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS &&
                cm->cmsg_len >= CMSG_LEN(sizeof(int))) {
                size_t nfds = (cm->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                const int *fds = (const int *)CMSG_DATA(cm);
                for (size_t i = 0; i < nfds; ++i) {
                    if (fds[i] >= 0) {
                        if (*errsd_out < 0) {
                            *errsd_out = fds[i];
                        } else {
                            close(fds[i]);
                        }
                    }
                }
            }
        }

        if (n == 0) {
            return (got == 0) ? 0 : -1;
        }
        got += (size_t)n;
    }
    return 1;
}

static void send_reply_batch(
    struct xsim_conn *c,
    uint32_t reply_op,
    const uint8_t ctx[8],
    const char *name,
    const struct xsim_reply_item *items,
    size_t count
) {
    size_t name_len = strlen(name) + 1u;
    pthread_mutex_lock(&c->write_mu);
    if (c->closed || c->sd < 0 || conn_is_cancelled(c, ctx)) {
        pthread_mutex_unlock(&c->write_mu);
        return;
    }
    for (size_t i = 0; i < count; ++i) {
        if (conn_is_cancelled(c, ctx)) {
            break;
        }
        const struct xsim_reply_item *it = &items[i];
        uint32_t cb_flags = (it->is_add ? XSIM_FLAG_ADD : 0u) |
                            ((i + 1u < count) ? XSIM_FLAG_MORE_COMING : 0u);
        uint32_t datalen = (uint32_t)(12u + name_len + 2u + 2u + 2u + (size_t)it->rdlen + 4u);
        size_t total = 28u + datalen;
        uint8_t *pkt = (uint8_t *)malloc(total);
        if (!pkt) {
            break;
        }

        write_be32(pkt + 0x00, XSIM_DNSSD_VERSION);
        write_be32(pkt + 0x04, datalen);
        write_be32(pkt + 0x08, 0u);
        write_be32(pkt + 0x0c, reply_op);
        memcpy(pkt + 0x10, ctx, 8u);
        write_be32(pkt + 0x18, 0u);

        uint8_t *p = pkt + 28u;
        write_be32(p + 0, cb_flags);
        write_be32(p + 4, 0u);
        write_be32(p + 8, (uint32_t)it->err);
        p += 12u;
        memcpy(p, name, name_len);
        p += name_len;
        write_be16(p + 0, it->rrtype);
        write_be16(p + 2, it->rrclass);
        write_be16(p + 4, it->rdlen);
        p += 6u;
        if (it->rdlen > 0u) {
            memcpy(p, it->rdata, it->rdlen);
            p += it->rdlen;
        }
        write_be32(p, it->ttl);

        int rc = send_all(c->sd, pkt, total);
        free(pkt);
        if (rc != 0) {
            break;
        }
    }
    pthread_mutex_unlock(&c->write_mu);
}

static void normalize_lookup_name(const char *src, char *dst, size_t dst_cap) {
    size_t n = strlen(src);
    if (n >= dst_cap) {
        n = dst_cap - 1u;
    }
    memcpy(dst, src, n);
    dst[n] = '\0';
    while (n > 1u && dst[n - 1u] == '.') {
        dst[--n] = '\0';
    }
}

static int has_dup_addr(
    const struct xsim_reply_item *items,
    size_t count,
    uint16_t rrtype,
    const uint8_t *addr,
    uint16_t addrlen
) {
    for (size_t i = 0; i < count; ++i) {
        if (items[i].rrtype == rrtype && items[i].rdlen == addrlen &&
            memcmp(items[i].rdata, addr, addrlen) == 0) {
            return 1;
        }
    }
    return 0;
}

static void run_addrinfo_task(struct xsim_resolve_task *t) {
    char lookup_name[1024];
    normalize_lookup_name(t->name, lookup_name, sizeof(lookup_name));

    int want_v4 = (t->protocol == 0u || (t->protocol & 1u) != 0u);
    int want_v6 = (t->protocol == 0u || (t->protocol & 2u) != 0u);

    struct addrinfo hints;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = (want_v4 && !want_v6) ? AF_INET :
                      (!want_v4 && want_v6) ? AF_INET6 : AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;

    struct addrinfo *res = NULL;
    int gai_rc = (lookup_name[0] != '\0') ? getaddrinfo(lookup_name, NULL, &hints, &res) : EAI_NONAME;

    struct xsim_reply_item v4_items[XSIM_MAX_ADDR_ITEMS];
    struct xsim_reply_item v6_items[XSIM_MAX_ADDR_ITEMS];
    size_t v4_n = 0, v6_n = 0;

    if (gai_rc == 0 && res != NULL) {
        for (struct addrinfo *ai = res; ai != NULL; ai = ai->ai_next) {
            if (ai->ai_family == AF_INET && want_v4 &&
                ai->ai_addrlen >= sizeof(struct sockaddr_in) && v4_n < XSIM_MAX_ADDR_ITEMS) {
                const struct sockaddr_in *sin = (const struct sockaddr_in *)ai->ai_addr;
                if (!has_dup_addr(v4_items, v4_n, XSIM_RRTYPE_A, (const uint8_t *)&sin->sin_addr, 4u)) {
                    struct xsim_reply_item *it = &v4_items[v4_n++];
                    memset(it, 0, sizeof(*it));
                    it->err = XSIM_ERR_NOERROR;
                    it->rrtype = XSIM_RRTYPE_A;
                    it->rrclass = XSIM_RRCLASS_IN;
                    it->rdlen = 4u;
                    it->ttl = 60u;
                    it->is_add = 1;
                    memcpy(it->rdata, &sin->sin_addr, 4u);
                }
            } else if (ai->ai_family == AF_INET6 && want_v6 &&
                       ai->ai_addrlen >= sizeof(struct sockaddr_in6) && v6_n < XSIM_MAX_ADDR_ITEMS) {
                const struct sockaddr_in6 *sin6 = (const struct sockaddr_in6 *)ai->ai_addr;
                if (!has_dup_addr(v6_items, v6_n, XSIM_RRTYPE_AAAA, (const uint8_t *)&sin6->sin6_addr, 16u)) {
                    struct xsim_reply_item *it = &v6_items[v6_n++];
                    memset(it, 0, sizeof(*it));
                    it->err = XSIM_ERR_NOERROR;
                    it->rrtype = XSIM_RRTYPE_AAAA;
                    it->rrclass = XSIM_RRCLASS_IN;
                    it->rdlen = 16u;
                    it->ttl = 60u;
                    it->is_add = 1;
                    memcpy(it->rdata, &sin6->sin6_addr, 16u);
                }
            }
        }
        freeaddrinfo(res);
    }

    struct xsim_reply_item out[XSIM_MAX_ADDR_ITEMS * 2u + 2u];
    size_t out_n = 0;

    if (v4_n == 0 && v6_n == 0) {
        if (gai_rc == EAI_NONAME) {
            struct xsim_reply_item *it = &out[out_n++];
            memset(it, 0, sizeof(*it));
            it->err = XSIM_ERR_NO_SUCH_NAME;
            it->rrtype = want_v4 ? XSIM_RRTYPE_A : XSIM_RRTYPE_AAAA;
            it->rrclass = XSIM_RRCLASS_IN;
        } else {
            if (want_v4) {
                struct xsim_reply_item *it = &out[out_n++];
                memset(it, 0, sizeof(*it));
                it->err = XSIM_ERR_NO_SUCH_RECORD;
                it->rrtype = XSIM_RRTYPE_A;
                it->rrclass = XSIM_RRCLASS_IN;
            }
            if (want_v6) {
                struct xsim_reply_item *it = &out[out_n++];
                memset(it, 0, sizeof(*it));
                it->err = XSIM_ERR_NO_SUCH_RECORD;
                it->rrtype = XSIM_RRTYPE_AAAA;
                it->rrclass = XSIM_RRCLASS_IN;
            }
        }
    } else {
        if (want_v4) {
            if (v4_n > 0) {
                for (size_t i = 0; i < v4_n; ++i) {
                    out[out_n++] = v4_items[i];
                }
            } else {
                struct xsim_reply_item *it = &out[out_n++];
                memset(it, 0, sizeof(*it));
                it->err = XSIM_ERR_NO_SUCH_RECORD;
                it->rrtype = XSIM_RRTYPE_A;
                it->rrclass = XSIM_RRCLASS_IN;
            }
        }
        if (want_v6) {
            if (v6_n > 0) {
                for (size_t i = 0; i < v6_n; ++i) {
                    out[out_n++] = v6_items[i];
                }
            } else {
                struct xsim_reply_item *it = &out[out_n++];
                memset(it, 0, sizeof(*it));
                it->err = XSIM_ERR_NO_SUCH_RECORD;
                it->rrtype = XSIM_RRTYPE_AAAA;
                it->rrclass = XSIM_RRCLASS_IN;
            }
        }
    }

    log_msg("xsim-mdns-bridge addrinfo host=%s proto=%u v4=%zu v6=%zu gai=%d\n",
            t->name, t->protocol, v4_n, v6_n, gai_rc);
    if (!conn_is_cancelled(t->conn, t->ctx) && out_n > 0) {
        send_reply_batch(t->conn, XSIM_OP_ADDRINFO_REPLY, t->ctx, t->name, out, out_n);
    }
}

static void run_query_task(struct xsim_resolve_task *t) {
    char lookup_name[1024];
    normalize_lookup_name(t->name, lookup_name, sizeof(lookup_name));

    struct xsim_reply_item out[XSIM_MAX_ADDR_ITEMS];
    size_t out_n = 0;

    if ((t->rrtype == XSIM_RRTYPE_A || t->rrtype == XSIM_RRTYPE_AAAA) &&
        t->rrclass == XSIM_RRCLASS_IN) {
        struct addrinfo hints;
        memset(&hints, 0, sizeof(hints));
        hints.ai_family = (t->rrtype == XSIM_RRTYPE_A) ? AF_INET : AF_INET6;
        hints.ai_socktype = SOCK_STREAM;

        struct addrinfo *res = NULL;
        int gai_rc = (lookup_name[0] != '\0') ? getaddrinfo(lookup_name, NULL, &hints, &res) : EAI_NONAME;
        if (gai_rc == 0 && res != NULL) {
            for (struct addrinfo *ai = res; ai != NULL && out_n < XSIM_MAX_ADDR_ITEMS; ai = ai->ai_next) {
                if (t->rrtype == XSIM_RRTYPE_A && ai->ai_family == AF_INET &&
                    ai->ai_addrlen >= sizeof(struct sockaddr_in)) {
                    const struct sockaddr_in *sin = (const struct sockaddr_in *)ai->ai_addr;
                    if (!has_dup_addr(out, out_n, XSIM_RRTYPE_A, (const uint8_t *)&sin->sin_addr, 4u)) {
                        struct xsim_reply_item *it = &out[out_n++];
                        memset(it, 0, sizeof(*it));
                        it->err = XSIM_ERR_NOERROR;
                        it->rrtype = XSIM_RRTYPE_A;
                        it->rrclass = XSIM_RRCLASS_IN;
                        it->rdlen = 4u;
                        it->ttl = 60u;
                        it->is_add = 1;
                        memcpy(it->rdata, &sin->sin_addr, 4u);
                    }
                } else if (t->rrtype == XSIM_RRTYPE_AAAA && ai->ai_family == AF_INET6 &&
                           ai->ai_addrlen >= sizeof(struct sockaddr_in6)) {
                    const struct sockaddr_in6 *sin6 = (const struct sockaddr_in6 *)ai->ai_addr;
                    if (!has_dup_addr(out, out_n, XSIM_RRTYPE_AAAA, (const uint8_t *)&sin6->sin6_addr, 16u)) {
                        struct xsim_reply_item *it = &out[out_n++];
                        memset(it, 0, sizeof(*it));
                        it->err = XSIM_ERR_NOERROR;
                        it->rrtype = XSIM_RRTYPE_AAAA;
                        it->rrclass = XSIM_RRCLASS_IN;
                        it->rdlen = 16u;
                        it->ttl = 60u;
                        it->is_add = 1;
                        memcpy(it->rdata, &sin6->sin6_addr, 16u);
                    }
                }
            }
            freeaddrinfo(res);
        }
        if (out_n == 0) {
            struct xsim_reply_item *it = &out[out_n++];
            memset(it, 0, sizeof(*it));
            it->err = (gai_rc == EAI_NONAME) ? XSIM_ERR_NO_SUCH_NAME : XSIM_ERR_NO_SUCH_RECORD;
            it->rrtype = t->rrtype;
            it->rrclass = t->rrclass;
        }
        log_msg("xsim-mdns-bridge query name=%s rrtype=%u count=%zu gai=%d\n",
                t->name, (unsigned)t->rrtype, out_n, gai_rc);
    } else {
        struct __res_state rs;
        memset(&rs, 0, sizeof(rs));
        int32_t neg_err = XSIM_ERR_NO_SUCH_RECORD;
        if (res_ninit(&rs) == 0) {
            uint8_t ans[4096];
            int anslen = res_nquery(&rs, lookup_name, t->rrclass, t->rrtype, ans, sizeof(ans));
            if (anslen > 0) {
                ns_msg handle;
                if (ns_initparse(ans, anslen, &handle) == 0) {
                    int n_an = ns_msg_count(handle, ns_s_an);
                    for (int i = 0; i < n_an && out_n < XSIM_MAX_ADDR_ITEMS; ++i) {
                        ns_rr rr;
                        if (ns_parserr(&handle, ns_s_an, i, &rr) == 0 &&
                            ns_rr_type(rr) == t->rrtype &&
                            ns_rr_rdlen(rr) <= sizeof(out[0].rdata)) {
                            struct xsim_reply_item *it = &out[out_n++];
                            memset(it, 0, sizeof(*it));
                            it->err = XSIM_ERR_NOERROR;
                            it->rrtype = (uint16_t)ns_rr_type(rr);
                            it->rrclass = (uint16_t)ns_rr_class(rr);
                            it->rdlen = (uint16_t)ns_rr_rdlen(rr);
                            it->ttl = (uint32_t)ns_rr_ttl(rr);
                            it->is_add = 1;
                            if (it->rdlen > 0u) {
                                memcpy(it->rdata, ns_rr_rdata(rr), it->rdlen);
                            }
                        }
                    }
                }
            } else if (h_errno == HOST_NOT_FOUND) {
                neg_err = XSIM_ERR_NO_SUCH_NAME;
            }
            res_nclose(&rs);
        }
        if (out_n == 0) {
            struct xsim_reply_item *it = &out[out_n++];
            memset(it, 0, sizeof(*it));
            it->err = neg_err;
            it->rrtype = t->rrtype;
            it->rrclass = t->rrclass;
        }
        log_msg("xsim-mdns-bridge query_dns name=%s rrtype=%u count=%zu\n",
                t->name, (unsigned)t->rrtype, out_n);
    }

    if (!conn_is_cancelled(t->conn, t->ctx) && out_n > 0) {
        send_reply_batch(t->conn, XSIM_OP_QUERY_REPLY, t->ctx, t->name, out, out_n);
    }
}

static void *resolve_worker(void *arg) {
    struct xsim_resolve_task *t = (struct xsim_resolve_task *)arg;
    if (t->op == XSIM_OP_ADDRINFO_REQUEST) {
        run_addrinfo_task(t);
    } else if (t->op == XSIM_OP_QUERY_REQUEST) {
        run_query_task(t);
    }
    conn_release(t->conn);
    free(t);
    return NULL;
}

static int send_ack(struct xsim_conn *c, int errsd, int32_t code) {
    if (errsd >= 0) {
        int rc = send_be32(errsd, code);
        close(errsd);
        return rc;
    }
    pthread_mutex_lock(&c->write_mu);
    int rc = (!c->closed && c->sd >= 0) ? send_be32(c->sd, code) : -1;
    pthread_mutex_unlock(&c->write_mu);
    return rc;
}

static int parse_cstr(const uint8_t *buf, size_t len, size_t *off, char *dst, size_t dst_cap) {
    size_t i = *off;
    while (i < len && buf[i] != '\0') {
        i++;
    }
    if (i >= len) {
        return -1;
    }
    size_t slen = i - *off;
    if (dst != NULL && dst_cap > 0u) {
        size_t copy_len = (slen < dst_cap - 1u) ? slen : (dst_cap - 1u);
        if (copy_len > 0u) {
            memcpy(dst, buf + *off, copy_len);
        }
        dst[copy_len] = '\0';
    }
    *off = i + 1u;
    return 0;
}

static void spawn_resolve_task(struct xsim_resolve_task *t) {
    pthread_t th;
    pthread_attr_t attr;
    if (pthread_attr_init(&attr) != 0) {
        conn_release(t->conn);
        free(t);
        return;
    }
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    if (pthread_create(&th, &attr, resolve_worker, t) != 0) {
        pthread_attr_destroy(&attr);
        conn_release(t->conn);
        free(t);
        return;
    }
    pthread_attr_destroy(&attr);
}

static void *client_thread(void *arg) {
    struct xsim_conn *c = (struct xsim_conn *)arg;

    for (;;) {
        uint8_t raw_hdr[28];
        int errsd = -1;
        int rc = recv_exact_with_fd(c->sd, raw_hdr, sizeof(raw_hdr), &errsd);
        if (rc <= 0) {
            if (errsd >= 0) {
                close(errsd);
            }
            break;
        }

        uint32_t version = read_be32(raw_hdr + 0x00);
        uint32_t datalen = read_be32(raw_hdr + 0x04);
        uint32_t op = read_be32(raw_hdr + 0x0c);
        uint8_t ctx[8];
        memcpy(ctx, raw_hdr + 0x10, 8u);

        if (version != XSIM_DNSSD_VERSION || datalen > XSIM_DNSSD_MAX_DATALEN) {
            if (errsd >= 0) {
                close(errsd);
            }
            break;
        }

        uint8_t *payload = NULL;
        if (datalen > 0u) {
            payload = (uint8_t *)malloc(datalen);
            if (!payload) {
                if (errsd >= 0) {
                    close(errsd);
                }
                break;
            }
            int prc = recv_exact_with_fd(c->sd, payload, datalen, &errsd);
            if (prc <= 0) {
                free(payload);
                if (errsd >= 0) {
                    close(errsd);
                }
                break;
            }
        }

        if (op == XSIM_OP_CONNECTION_REQUEST) {
            if (errsd >= 0) {
                close(errsd);
                errsd = -1;
            }
            c->is_shared = 1;
            if (send_ack(c, -1, XSIM_ERR_NOERROR) != 0) {
                free(payload);
                break;
            }
        } else if (op == XSIM_OP_CANCEL_REQUEST) {
            if (errsd >= 0) {
                close(errsd);
                errsd = -1;
            }
            conn_mark_cancelled(c, ctx);
        } else if (op == XSIM_OP_GETPROPERTY_REQUEST) {
            if (errsd >= 0) {
                close(errsd);
                errsd = -1;
            }
            char prop[256];
            size_t off = 0;
            if (parse_cstr(payload ? payload : (const uint8_t *)"", datalen, &off, prop, sizeof(prop)) == 0 &&
                strcmp(prop, "DaemonVersion") == 0) {
                uint8_t resp[12];
                write_be32(resp + 0, (uint32_t)XSIM_ERR_NOERROR);
                write_be32(resp + 4, 4u);
                write_be32(resp + 8, XSIM_DNSSD_DAEMON_VERSION);
                pthread_mutex_lock(&c->write_mu);
                int s_rc = (!c->closed && c->sd >= 0) ? send_all(c->sd, resp, sizeof(resp)) : -1;
                pthread_mutex_unlock(&c->write_mu);
                if (s_rc != 0) {
                    free(payload);
                    break;
                }
            } else {
                send_ack(c, -1, XSIM_ERR_BAD_PARAM);
            }
        } else if (op == XSIM_OP_ADDRINFO_REQUEST) {
            size_t off = 0;
            if (errsd >= 0) {
                if (parse_cstr(payload ? payload : (const uint8_t *)"", datalen, &off, NULL, 0) != 0) {
                    send_ack(c, errsd, XSIM_ERR_BAD_PARAM);
                    free(payload);
                    continue;
                }
            }
            if (off + 12u > datalen) {
                send_ack(c, errsd, XSIM_ERR_BAD_PARAM);
                free(payload);
                continue;
            }
            uint32_t flags = read_be32(payload + off + 0u);
            uint32_t ifindex = read_be32(payload + off + 4u);
            uint32_t protocol = read_be32(payload + off + 8u);
            off += 12u;

            char hostname[1024];
            if (parse_cstr(payload, datalen, &off, hostname, sizeof(hostname)) != 0) {
                send_ack(c, errsd, XSIM_ERR_BAD_PARAM);
                free(payload);
                continue;
            }

            if (send_ack(c, errsd, XSIM_ERR_NOERROR) != 0) {
                free(payload);
                break;
            }

            struct xsim_resolve_task *task = (struct xsim_resolve_task *)calloc(1u, sizeof(*task));
            if (task) {
                conn_retain(c);
                task->conn = c;
                task->op = op;
                task->flags = flags;
                task->ifindex = ifindex;
                task->protocol = protocol;
                memcpy(task->ctx, ctx, 8u);
                memcpy(task->name, hostname, sizeof(task->name));
                spawn_resolve_task(task);
            }
        } else if (op == XSIM_OP_QUERY_REQUEST) {
            size_t off = 0;
            if (errsd >= 0) {
                if (parse_cstr(payload ? payload : (const uint8_t *)"", datalen, &off, NULL, 0) != 0) {
                    send_ack(c, errsd, XSIM_ERR_BAD_PARAM);
                    free(payload);
                    continue;
                }
            }
            if (off + 8u > datalen) {
                send_ack(c, errsd, XSIM_ERR_BAD_PARAM);
                free(payload);
                continue;
            }
            uint32_t flags = read_be32(payload + off + 0u);
            uint32_t ifindex = read_be32(payload + off + 4u);
            off += 8u;

            char fullname[1024];
            if (parse_cstr(payload, datalen, &off, fullname, sizeof(fullname)) != 0 ||
                off + 4u > datalen) {
                send_ack(c, errsd, XSIM_ERR_BAD_PARAM);
                free(payload);
                continue;
            }
            uint16_t rrtype = read_be16(payload + off + 0u);
            uint16_t rrclass = read_be16(payload + off + 2u);

            if (send_ack(c, errsd, XSIM_ERR_NOERROR) != 0) {
                free(payload);
                break;
            }

            struct xsim_resolve_task *task = (struct xsim_resolve_task *)calloc(1u, sizeof(*task));
            if (task) {
                conn_retain(c);
                task->conn = c;
                task->op = op;
                task->flags = flags;
                task->ifindex = ifindex;
                task->rrtype = rrtype;
                task->rrclass = rrclass;
                memcpy(task->ctx, ctx, 8u);
                memcpy(task->name, fullname, sizeof(task->name));
                spawn_resolve_task(task);
            }
        } else {
            log_msg("xsim-mdns-bridge unsupported op=%u datalen=%u\n", op, datalen);
            send_ack(c, errsd, XSIM_ERR_UNSUPPORTED);
        }

        free(payload);
    }

    pthread_mutex_lock(&c->write_mu);
    c->closed = 1;
    if (c->sd >= 0) {
        shutdown(c->sd, SHUT_RDWR);
        close(c->sd);
        c->sd = -1;
    }
    pthread_mutex_unlock(&c->write_mu);
    conn_release(c);
    return NULL;
}

static int mkdir_p_parent(const char *path) {
    char tmp[1024];
    size_t len = strlen(path);
    if (len == 0u || len >= sizeof(tmp)) {
        return -1;
    }
    memcpy(tmp, path, len + 1u);
    char *slash = strrchr(tmp, '/');
    if (!slash || slash == tmp) {
        return 0;
    }
    *slash = '\0';
    for (char *p = tmp + 1; *p != '\0'; ++p) {
        if (*p == '/') {
            *p = '\0';
            if (mkdir(tmp, 0755) != 0 && errno != EEXIST) {
                return -1;
            }
            *p = '/';
        }
    }
    if (mkdir(tmp, 0755) != 0 && errno != EEXIST) {
        return -1;
    }
    return 0;
}

int main(int argc, char **argv) {
    const char *sock_path = NULL;
    const char *log_path = NULL;
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--socket") == 0 && i + 1 < argc) {
            sock_path = argv[++i];
        } else if (strcmp(argv[i], "--log") == 0 && i + 1 < argc) {
            log_path = argv[++i];
        } else {
            fprintf(stderr, "Usage: %s --socket <path> [--log <path>]\n", argv[0]);
            return 2;
        }
    }
    if (!sock_path || sock_path[0] == '\0') {
        fprintf(stderr, "Missing required --socket <path>\n");
        return 2;
    }

    if (log_path && log_path[0] != '\0') {
        g_log = fopen(log_path, "a");
        if (!g_log) {
            fprintf(stderr, "Failed to open log file %s: %s\n", log_path, strerror(errno));
            return 2;
        }
        setvbuf(g_log, NULL, _IOLBF, 0);
    } else {
        g_log = stderr;
        setvbuf(stderr, NULL, _IOLBF, 0);
    }

    signal(SIGPIPE, SIG_IGN);
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_signal;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);

    if (mkdir_p_parent(sock_path) != 0) {
        log_msg("xsim-mdns-bridge mkdir_p failed for %s: %s\n", sock_path, strerror(errno));
        return 3;
    }

    struct sockaddr_un sun;
    memset(&sun, 0, sizeof(sun));
    sun.sun_family = AF_UNIX;
    if (strlen(sock_path) >= sizeof(sun.sun_path)) {
        log_msg("xsim-mdns-bridge socket path too long (%zu): %s\n", strlen(sock_path), sock_path);
        return 3;
    }
    strcpy(sun.sun_path, sock_path);

    unlink(sock_path);
    int lfd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (lfd < 0) {
        log_msg("xsim-mdns-bridge socket failed: %s\n", strerror(errno));
        return 3;
    }
    if (bind(lfd, (const struct sockaddr *)&sun, (socklen_t)sizeof(sun)) != 0) {
        log_msg("xsim-mdns-bridge bind failed path=%s: %s\n", sock_path, strerror(errno));
        close(lfd);
        return 3;
    }
    chmod(sock_path, 0666);
    if (listen(lfd, 128) != 0) {
        log_msg("xsim-mdns-bridge listen failed: %s\n", strerror(errno));
        close(lfd);
        unlink(sock_path);
        return 3;
    }

    log_msg("xsim-mdns-bridge ready socket=%s\n", sock_path);

    while (!g_stop) {
        struct pollfd pfd;
        pfd.fd = lfd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int prc = poll(&pfd, 1, 250);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (prc == 0 || !(pfd.revents & POLLIN)) {
            continue;
        }

        int cfd = accept(lfd, NULL, NULL);
        if (cfd < 0) {
            if (errno == EINTR || errno == EAGAIN) {
                continue;
            }
            break;
        }

        struct xsim_conn *c = (struct xsim_conn *)calloc(1u, sizeof(*c));
        if (!c) {
            close(cfd);
            continue;
        }
        c->sd = cfd;
        c->refcount = 1;
        pthread_mutex_init(&c->write_mu, NULL);
        pthread_mutex_init(&c->cancel_mu, NULL);

        pthread_t th;
        pthread_attr_t attr;
        if (pthread_attr_init(&attr) == 0) {
            pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
            if (pthread_create(&th, &attr, client_thread, c) != 0) {
                pthread_attr_destroy(&attr);
                conn_release(c);
                continue;
            }
            pthread_attr_destroy(&attr);
        } else {
            conn_release(c);
        }
    }

    close(lfd);
    unlink(sock_path);
    if (g_log && g_log != stderr) {
        fclose(g_log);
        g_log = NULL;
    }
    return 0;
}
