#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/param.h>
#include <unistd.h>

static ssize_t read_with_gate(int fd, void *buffer, size_t length) {
    const char *target = getenv("FIEF_TEST_READ_TARGET");
    const char *release = getenv("FIEF_TEST_READ_RELEASE");
    const char *entered = getenv("FIEF_TEST_READ_ENTERED");
    char path[MAXPATHLEN];
    size_t prefix = target ? strlen(target) : 0;
    if (target && release && entered && access(release, F_OK) != 0 &&
        fcntl(fd, F_GETPATH, path) == 0 && strncmp(path, target, prefix) == 0 &&
        path[prefix] == '/') {
        int marker = open(entered, O_WRONLY | O_CREAT, 0600);
        if (marker >= 0) {
            write(marker, "1", 1);
            close(marker);
        }
        while (access(release, F_OK) != 0) {
            usleep(10000);
        }
    }
    return read(fd, buffer, length);
}

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    ssize_t (*replacement)(int, void *, size_t);
    ssize_t (*original)(int, void *, size_t);
} read_gate = {read_with_gate, read};
