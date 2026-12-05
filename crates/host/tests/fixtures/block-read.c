#include <fcntl.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/param.h>
#include <unistd.h>

static void wait_for_release(int fd, const char *operation) {
    const char *wanted_operation = getenv("FIEF_TEST_READ_OPERATION");
    const char *target = getenv("FIEF_TEST_READ_TARGET");
    const char *release = getenv("FIEF_TEST_READ_RELEASE");
    const char *entered = getenv("FIEF_TEST_READ_ENTERED");
    const char *wanted_thread = getenv("FIEF_TEST_READ_THREAD");
    char path[MAXPATHLEN];
    char thread[64];
    size_t prefix = target ? strlen(target) : 0;
    if (wanted_operation && strcmp(wanted_operation, operation) == 0 &&
        target && release && entered && access(release, F_OK) != 0 &&
        fcntl(fd, F_GETPATH, path) == 0 && strncmp(path, target, prefix) == 0 &&
        (path[prefix] == '/' || path[prefix] == '\0') &&
        (!wanted_thread ||
         (pthread_getname_np(pthread_self(), thread, sizeof(thread)) == 0 &&
          strcmp(thread, wanted_thread) == 0))) {
        int marker = open(entered, O_WRONLY | O_CREAT, 0600);
        if (marker >= 0) {
            write(marker, "1", 1);
            close(marker);
        }
        while (access(release, F_OK) != 0) {
            usleep(10000);
        }
    }
}

static ssize_t read_with_gate(int fd, void *buffer, size_t length) {
    wait_for_release(fd, "read");
    return read(fd, buffer, length);
}

static ssize_t pread_with_gate(int fd, void *buffer, size_t length, off_t offset) {
    wait_for_release(fd, "pread");
    return pread(fd, buffer, length, offset);
}

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    ssize_t (*replacement)(int, void *, size_t);
    ssize_t (*original)(int, void *, size_t);
} read_gate = {read_with_gate, read};

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    ssize_t (*replacement)(int, void *, size_t, off_t);
    ssize_t (*original)(int, void *, size_t, off_t);
} pread_gate = {pread_with_gate, pread};
