/* Opt-in stdout/stderr file redirection for processes launched via liblaunch_sim's
 * launch_sim_spawn (where fd=-1 defaults are required by darlingserver).
 * Dormant unless XSIM_SPAWN_STDOUT_PATH or XSIM_SPAWN_STDERR_PATH is set. Both may name one file.
 * XSIM_SPAWN_LINE_BUFFERED makes stdout reach the file line by line, as on a terminal.
 */
#ifdef __linux__
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#else
extern const char *getenv(const char *name);
extern int unsetenv(const char *name);
extern int open(const char *path, int oflag, ...);
extern int dup2(int oldfd, int newfd);
extern int close(int fd);
extern int setvbuf(void *stream, char *buf, int mode, unsigned long size);
extern void *__stdoutp;
#define stdout __stdoutp

#define _IOLBF 1
#define O_WRONLY 0x0001
#define O_APPEND 0x0008
#define O_CREAT 0x0200
#define O_TRUNC 0x0400
#endif

static void redirect_stream(const char *env_key, int target_fd) {
    const char *path = getenv(env_key);
    if (!path || path[0] == '\0') {
        return;
    }
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0644);
    if (fd >= 0 && fd != target_fd) {
        (void)dup2(fd, target_fd);
        (void)close(fd);
    }
    (void)unsetenv(env_key);
}

__attribute__((constructor))
static void xsim_spawn_stdio_init(void) {
    redirect_stream("XSIM_SPAWN_STDOUT_PATH", 1);
    redirect_stream("XSIM_SPAWN_STDERR_PATH", 2);
    if (getenv("XSIM_SPAWN_LINE_BUFFERED")) {
        (void)unsetenv("XSIM_SPAWN_LINE_BUFFERED");
        (void)setvbuf(stdout, 0, _IOLBF, 0);
    }
}
