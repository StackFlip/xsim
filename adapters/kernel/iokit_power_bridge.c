/* Linux host power bridge for darlingserver's IOKit power root domain.
 *
 * Runs on the host as the desktop user, outside every container, and is the
 * only xsim component that talks to logind. It uses exactly these logind
 * operations on org.freedesktop.login1.Manager:
 *   - a match on the PrepareForSleep signal,
 *   - reads of InhibitDelayMaxUSec and PreparingForSleep,
 *   - Inhibit("sleep", who, why, "delay").
 * It never calls Suspend, Hibernate, PowerOff, Reboot or any other method.
 *
 * One darlingserver connects to --socket (SOCK_SEQPACKET, mode 0600). While it
 * stays connected the bridge holds one delay inhibitor, so logind waits, at
 * most InhibitDelayMaxUSec, for the server's IOKit clients to respond before
 * suspending. PrepareForSleep(true) becomes SLEEP and the server's ACK_SLEEP
 * closes the inhibitor. PrepareForSleep(false) takes a new inhibitor and
 * becomes WAKE. Records are in native/iokit_power_bridge.h.
 *
 * --test-control PATH opens a second socket where a test driver writes 'S' or
 * 'W'. These become SLEEP or WAKE records flagged SYNTHETIC and go through the
 * same inhibitor steps, and the log names them synthetic. Without this option
 * no synthetic event can exist.
 *
 * --owner NAME (required) names the owning workstream in the inhibitor's
 * "who" ("xsim-linux iOS power bridge: NAME"), so every inhibitor logind lists
 * can be attributed. Each owner runs its own bridge on its own socket.
 *
 * Every step is appended to --log (a new file) as one JSON object per line.
 * --bus ADDRESS uses another bus instead of the system bus; tests use it with
 * a private bus.
 *
 * A computer without logind, such as a container or WSL without systemd, has no
 * sleep to announce. The bridge then serves its sockets and holds no inhibitor.
 *
 * Exit codes: 0 stopped by SIGTERM or SIGINT, 2 setup failed (sockets or log),
 * 3 the bus connection ended.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <systemd/sd-bus.h>
#include <time.h>
#include <unistd.h>

#include "iokit_power_bridge.h"

#define LOGIN1 "org.freedesktop.login1"
#define LOGIN1_PATH "/org/freedesktop/login1"
#define MANAGER "org.freedesktop.login1.Manager"
#define WHO_PREFIX "xsim-linux iOS power bridge: "
#define WHY "iOS Simulator IOKit power clients acknowledge system sleep"
enum { CONTROL_CLIENTS = 4 };

static FILE *event_log;
static sd_bus *bus;
static int listen_fd = -1, server_fd = -1, control_fd = -1, control_clients[CONTROL_CLIENTS];
static int inhibitor_fd = -1;
static uint64_t sequence, pending_sleep, delay_max_usec;
static bool asleep;
static char who[96];
static volatile sig_atomic_t stop_requested;

static void log_event(const char *event, const char *format, ...)
{
    struct timespec real, mono;
    clock_gettime(CLOCK_REALTIME, &real);
    clock_gettime(CLOCK_MONOTONIC, &mono);
    fprintf(event_log, "{\"time\":%lld.%06ld,\"monotonic\":%lld.%06ld,\"event\":\"%s\"", (long long)real.tv_sec,
            real.tv_nsec / 1000, (long long)mono.tv_sec, mono.tv_nsec / 1000, event);
    if (format && *format) {
        va_list arguments;
        va_start(arguments, format);
        fputc(',', event_log);
        vfprintf(event_log, format, arguments);
        va_end(arguments);
    }
    fputs("}\n", event_log);
    fflush(event_log);
}

static int send_record(uint16_t type, uint32_t flags, int32_t status, uint64_t record_sequence, uint64_t value)
{
    struct xsim_iokit_power_record record = {XSIM_IOKIT_POWER_MAGIC, XSIM_IOKIT_POWER_VERSION, type, flags, status,
                                             record_sequence, value};
    if (server_fd < 0) {
        return -ENOTCONN;
    }
    return send(server_fd, &record, sizeof(record), MSG_NOSIGNAL) == (ssize_t)sizeof(record) ? 0 : -errno;
}

static int take_inhibitor(void)
{
    if (!bus) {
        return 0;
    }
    sd_bus_error error = SD_BUS_ERROR_NULL;
    sd_bus_message *reply = NULL;
    int fd = -1;
    int result = sd_bus_call_method(bus, LOGIN1, LOGIN1_PATH, MANAGER, "Inhibit", &error, &reply, "ssss",
                                    "sleep", who, WHY, "delay");
    if (result >= 0) {
        result = sd_bus_message_read(reply, "h", &fd);
    }
    if (result >= 0) {
        inhibitor_fd = fcntl(fd, F_DUPFD_CLOEXEC, 3);
        result = inhibitor_fd < 0 ? -errno : 0;
    }
    log_event("inhibitor-take", "\"result\":%d,\"fd\":%d,\"error\":\"%s\"", result, inhibitor_fd,
              error.name ? error.name : "");
    sd_bus_error_free(&error);
    sd_bus_message_unref(reply);
    return result;
}

static void release_inhibitor(const char *reason)
{
    if (inhibitor_fd >= 0) {
        close(inhibitor_fd);
        log_event("inhibitor-release", "\"reason\":\"%s\",\"fd\":%d", reason, inhibitor_fd);
        inhibitor_fd = -1;
    }
}

static void drop_server(const char *reason)
{
    if (server_fd < 0) {
        return;
    }
    close(server_fd);
    server_fd = -1;
    pending_sleep = 0;
    log_event("server-disconnected", "\"reason\":\"%s\"", reason);
    release_inhibitor("server disconnected");
}

/* PrepareForSleep, or a labeled test command when synthetic is true. */
static uint64_t transition(bool start, bool synthetic)
{
    uint32_t flags = synthetic ? XSIM_IOKIT_POWER_FLAG_SYNTHETIC : 0;
    uint64_t current = ++sequence;
    log_event(start ? "sleep" : "wake", "\"sequence\":%llu,\"synthetic\":%s,\"server\":%s,\"inhibitor\":%s",
              (unsigned long long)current, synthetic ? "true" : "false", server_fd >= 0 ? "true" : "false",
              inhibitor_fd >= 0 ? "true" : "false");
    if (start) {
        asleep = true;
        if (server_fd >= 0) {
            pending_sleep = current;
            int result = send_record(XSIM_IOKIT_POWER_SLEEP, flags, 0, current, 0);
            if (result) {
                drop_server("sleep record not sent");
            }
        }
        return current;
    }
    asleep = false;
    pending_sleep = 0;
    if (server_fd >= 0) {
        int status = inhibitor_fd >= 0 ? 0 : take_inhibitor();
        if (send_record(XSIM_IOKIT_POWER_WAKE, flags, status, current, inhibitor_fd >= 0)) {
            drop_server("wake record not sent");
        }
    }
    return current;
}

static int on_prepare_for_sleep(sd_bus_message *message, void *userdata, sd_bus_error *error)
{
    (void)userdata;
    (void)error;
    int start = 0;
    int result = sd_bus_message_read(message, "b", &start);
    if (result < 0) {
        log_event("prepare-for-sleep-unreadable", "\"result\":%d", result);
        return 0;
    }
    transition(start, false);
    return 0;
}

static void accept_server(void)
{
    int fd = accept4(listen_fd, NULL, NULL, SOCK_CLOEXEC);
    if (fd < 0) {
        return;
    }
    struct ucred peer = {0};
    socklen_t length = sizeof(peer);
    getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &peer, &length);
    if (server_fd >= 0) {
        log_event("server-refused", "\"pid\":%d,\"uid\":%d,\"reason\":\"a server is already connected\"", peer.pid, peer.uid);
        close(fd);
        return;
    }
    server_fd = fd;
    int status = inhibitor_fd >= 0 ? 0 : take_inhibitor();
    uint32_t flags = (asleep ? XSIM_IOKIT_POWER_FLAG_PREPARING : 0) |
                     (control_fd >= 0 ? XSIM_IOKIT_POWER_FLAG_TEST_CONTROL : 0);
    log_event("server-connected", "\"pid\":%d,\"uid\":%d,\"gid\":%d,\"hello_status\":%d", peer.pid, peer.uid, peer.gid, status);
    if (send_record(XSIM_IOKIT_POWER_HELLO, flags, status, sequence, delay_max_usec) || status) {
        drop_server(status ? "no inhibitor" : "hello not sent");
    }
}

static void read_server(void)
{
    while (server_fd >= 0) {
        struct xsim_iokit_power_record record;
        ssize_t length = recv(server_fd, &record, sizeof(record), MSG_DONTWAIT);
        if (length < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) {
            return;
        }
        if (length != (ssize_t)sizeof(record) || record.magic != XSIM_IOKIT_POWER_MAGIC ||
            record.version != XSIM_IOKIT_POWER_VERSION) {
            drop_server(length == 0 ? "closed by server" : "invalid record");
            return;
        }
        if (record.type == XSIM_IOKIT_POWER_ACK_SLEEP) {
            bool current = pending_sleep && record.sequence == pending_sleep;
            log_event("server-ack-sleep", "\"sequence\":%llu,\"current\":%s", (unsigned long long)record.sequence,
                      current ? "true" : "false");
            if (current) {
                pending_sleep = 0;
                release_inhibitor("all IOKit clients responded");
            }
        } else if (record.type == XSIM_IOKIT_POWER_STATE) {
            log_event("server-state", "\"sleep_serial\":%llu,\"user_clients\":%llu,\"interest_notifiers\":%llu",
                      (unsigned long long)record.sequence, (unsigned long long)(record.value >> 32),
                      (unsigned long long)(record.value & 0xffffffffu));
        } else {
            log_event("server-record-unknown", "\"type\":%u", record.type);
        }
    }
}

static void accept_control(void)
{
    int fd = accept4(control_fd, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (fd < 0) {
        return;
    }
    for (int index = 0; index < CONTROL_CLIENTS; ++index) {
        if (control_clients[index] < 0) {
            control_clients[index] = fd;
            return;
        }
    }
    close(fd);
}

static void read_control(int index)
{
    char command;
    ssize_t length = recv(control_clients[index], &command, 1, 0);
    if (length <= 0) {
        close(control_clients[index]);
        control_clients[index] = -1;
        return;
    }
    char answer[96];
    if ((command == 'S' || command == 'W') && server_fd >= 0) {
        uint64_t current = transition(command == 'S', true);
        snprintf(answer, sizeof(answer), "ok sequence=%llu inhibitor=%d", (unsigned long long)current, inhibitor_fd >= 0);
    } else {
        snprintf(answer, sizeof(answer), "refused command=%c server=%d", command, server_fd >= 0);
        log_event("test-control-refused", "\"command\":%d,\"server\":%s", command, server_fd >= 0 ? "true" : "false");
    }
    send(control_clients[index], answer, strlen(answer), MSG_NOSIGNAL);
}

static int make_listener(const char *path)
{
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    if (strlen(path) >= sizeof(address.sun_path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    strcpy(address.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) {
        return -1;
    }
    mode_t mask = umask(0177);
    int result = bind(fd, (struct sockaddr *)&address, sizeof(address));
    umask(mask);
    if (result || listen(fd, 4)) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }
    return fd;
}

static void on_signal(int number)
{
    (void)number;
    stop_requested = 1;
}

static int open_bus(const char *address)
{
    if (!address) {
        return sd_bus_open_system(&bus);
    }
    int result = sd_bus_new(&bus);
    if (result >= 0) result = sd_bus_set_address(bus, address);
    if (result >= 0) result = sd_bus_set_bus_client(bus, 1);
    if (result >= 0) result = sd_bus_start(bus);
    return result;
}

int main(int argc, char **argv)
{
    const char *socket_path = NULL, *control_path = NULL, *log_path = NULL, *bus_address = NULL, *owner = NULL;
    for (int index = 1; index + 1 < argc; index += 2) {
        if (!strcmp(argv[index], "--socket")) socket_path = argv[index + 1];
        else if (!strcmp(argv[index], "--test-control")) control_path = argv[index + 1];
        else if (!strcmp(argv[index], "--log")) log_path = argv[index + 1];
        else if (!strcmp(argv[index], "--bus")) bus_address = argv[index + 1];
        else if (!strcmp(argv[index], "--owner")) owner = argv[index + 1];
        else socket_path = NULL, index = argc;
    }
    bool owner_ok = owner && *owner && strlen(owner) <= 32;
    for (const char *c = owner; owner_ok && *c; ++c) {
        owner_ok = (*c >= 'a' && *c <= 'z') || (*c >= '0' && *c <= '9') || *c == '-';
    }
    if (!socket_path || !log_path || !owner_ok || argc % 2 == 0) {
        fprintf(stderr, "usage: %s --socket PATH --log NEW-FILE --owner NAME [--test-control PATH] [--bus ADDRESS]\n"
                        "NAME is 1-32 characters of a-z, 0-9 and -\n", argv[0]);
        return 2;
    }
    snprintf(who, sizeof(who), "%s%s", WHO_PREFIX, owner);
    int log_fd = open(log_path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0644);
    if (log_fd < 0 || !(event_log = fdopen(log_fd, "w"))) {
        perror(log_path);
        return 2;
    }
    for (int index = 0; index < CONTROL_CLIENTS; ++index) {
        control_clients[index] = -1;
    }
    struct sigaction action = {.sa_handler = on_signal};
    sigaction(SIGTERM, &action, NULL);
    sigaction(SIGINT, &action, NULL);
    signal(SIGPIPE, SIG_IGN);

    sd_bus_error error = SD_BUS_ERROR_NULL;
    int preparing = 0;
    int result = open_bus(bus_address);
    if (result >= 0) {
        result = sd_bus_match_signal(bus, NULL, LOGIN1, LOGIN1_PATH, MANAGER, "PrepareForSleep", on_prepare_for_sleep, NULL);
    }
    if (result >= 0) {
        result = sd_bus_get_property_trivial(bus, LOGIN1, LOGIN1_PATH, MANAGER, "InhibitDelayMaxUSec", &error, 't', &delay_max_usec);
    }
    if (result >= 0) {
        result = sd_bus_get_property_trivial(bus, LOGIN1, LOGIN1_PATH, MANAGER, "PreparingForSleep", &error, 'b', &preparing);
    }
    const char *unique = NULL;
    if (result >= 0) {
        sd_bus_get_unique_name(bus, &unique);
    }
    log_event("logind", "\"result\":%d,\"error\":\"%s\",\"bus\":\"%s\",\"unique_name\":\"%s\",\"inhibit_delay_max_usec\":%llu,\"preparing_for_sleep\":%s",
              result, error.name ? error.name : "", bus_address ? bus_address : "system", unique ? unique : "",
              (unsigned long long)delay_max_usec, preparing ? "true" : "false");
    sd_bus_error_free(&error);
    if (result < 0) {
        bus = sd_bus_close_unref(bus);
    }
    asleep = preparing;

    listen_fd = make_listener(socket_path);
    if (listen_fd < 0) {
        log_event("socket-failed", "\"path\":\"%s\",\"errno\":%d", socket_path, errno);
        return 2;
    }
    if (control_path && (control_fd = make_listener(control_path)) < 0) {
        log_event("socket-failed", "\"path\":\"%s\",\"errno\":%d", control_path, errno);
        unlink(socket_path);
        return 2;
    }
    log_event("ready", "\"pid\":%d,\"socket\":\"%s\",\"test_control\":\"%s\",\"who\":\"%s\"", getpid(), socket_path,
              control_path ? control_path : "", who);

    int exit_code = 0;
    while (!stop_requested) {
        struct pollfd fds[4 + CONTROL_CLIENTS];
        int count = 0;
        fds[count++] = (struct pollfd){bus ? sd_bus_get_fd(bus) : -1, bus ? sd_bus_get_events(bus) : 0, 0};
        fds[count++] = (struct pollfd){listen_fd, POLLIN, 0};
        fds[count++] = (struct pollfd){server_fd, POLLIN, 0};
        fds[count++] = (struct pollfd){control_fd, POLLIN, 0};
        for (int index = 0; index < CONTROL_CLIENTS; ++index) {
            fds[count++] = (struct pollfd){control_clients[index], POLLIN, 0};
        }
        uint64_t timeout_usec = UINT64_MAX;
        if (bus) sd_bus_get_timeout(bus, &timeout_usec);
        int timeout = -1;
        if (timeout_usec != UINT64_MAX) {
            struct timespec now;
            clock_gettime(CLOCK_MONOTONIC, &now);
            uint64_t now_usec = (uint64_t)now.tv_sec * 1000000 + (uint64_t)now.tv_nsec / 1000;
            timeout = timeout_usec > now_usec ? (int)((timeout_usec - now_usec + 999) / 1000) : 0;
        }
        if (poll(fds, count, timeout) < 0 && errno != EINTR) {
            log_event("poll-failed", "\"errno\":%d", errno);
            exit_code = 2;
            break;
        }
        do {
            result = bus ? sd_bus_process(bus, NULL) : 0;
        } while (result > 0);
        if (result < 0) {
            log_event("bus-lost", "\"result\":%d", result);
            send_record(XSIM_IOKIT_POWER_BUS_LOST, 0, result, sequence, 0);
            exit_code = 3;
            break;
        }
        if (fds[1].revents & POLLIN) accept_server();
        if (server_fd >= 0 && fds[2].fd == server_fd && fds[2].revents) read_server();
        if (control_fd >= 0 && (fds[3].revents & POLLIN)) accept_control();
        for (int index = 0; index < CONTROL_CLIENTS; ++index) {
            if (control_clients[index] >= 0 && fds[4 + index].fd == control_clients[index] && fds[4 + index].revents) {
                read_control(index);
            }
        }
    }
    drop_server(stop_requested ? "bridge stopping" : "bridge failed");
    release_inhibitor("bridge stopping");
    unlink(socket_path);
    if (control_path) {
        unlink(control_path);
    }
    log_event("stopped", "\"exit_code\":%d", exit_code);
    sd_bus_flush_close_unref(bus);
    return exit_code;
}
