#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

// Controlled wall time for one disposable server. Leave monotonic waits real.
int clock_gettime(clockid_t id, struct timespec *out) {
    const char *path = getenv("FIXTURE_CLOCK");
    if (id == CLOCK_REALTIME && path) {
        int fd = open(path, O_RDONLY);
        if (fd >= 0) {
            char buf[32] = {0};
            ssize_t n = read(fd, buf, sizeof(buf) - 1);
            close(fd);
            if (n > 0) {
                out->tv_sec = atoll(buf);
                out->tv_nsec = 0;
                return 0;
            }
        }
    }
    return syscall(SYS_clock_gettime, id, out);
}
