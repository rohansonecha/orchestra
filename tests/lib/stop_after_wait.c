// Preloaded into the TUI by tests/key_burst.py. Once $STOP_FILE exists, the
// program stops itself (SIGSTOP) right after a wait for input that timed out,
// as if it lost the CPU at that moment. Stops once.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <unistd.h>

int epoll_wait(int fd, struct epoll_event *events, int max, int timeout) {
    static int (*real)(int, struct epoll_event *, int, int);
    if (!real) real = dlsym(RTLD_NEXT, "epoll_wait");
    int n = real(fd, events, max, timeout);
    const char *file = getenv("STOP_FILE");
    if (n == 0 && timeout > 0 && file && unlink(file) == 0) raise(SIGSTOP);
    return n;
}
