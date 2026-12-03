#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

enum { FAKE_FD = 555, PAYLOAD = 65536 };

static void emit(unsigned count, unsigned char tag, unsigned bytes)
{
    unsigned char payload[PAYLOAD], arg[32] = {0};
    uint64_t pointer = (uintptr_t)payload;
    uint32_t length = bytes;
    memset(payload, tag, sizeof payload);
    memcpy(arg + 16, &pointer, sizeof pointer);
    memcpy(arg + 24, &length, sizeof length);
    for (unsigned i = 0; i < count; i++) {
        errno = EDOM;
        if (ioctl(FAKE_FD, (sizeof arg << 16) | ('F' << 8) | 0x2a, arg) || errno != EDOM)
            abort();
    }
}

static void late_ioctl(void)
{
    emit(1, 0xcc, 8);
}

int main(int argc, char **argv)
{
    if (argc == 2 && strcmp(argv[1], "small-only") == 0) {
        emit(1, 0x22, 4096);
        _exit(0);
    }
    if (argc == 2 && strcmp(argv[1], "quick-exit") == 0) {
        emit(1, 0xbb, PAYLOAD);
        emit(1, 0x22, 64);
        _exit(0);
    }
    if (atexit(late_ioctl))
        return 2;
    emit(1, 0x11, 16);
    pid_t child = fork();
    if (child == 0) {
        emit(24, 0xaa, PAYLOAD);
        _exit(0);
    }
    if (child < 0)
        return 3;
    emit(24, 0xbb, PAYLOAD);
    emit(180, 0x22, 64);
    int status;
    if (waitpid(child, &status, 0) != child || status)
        return 4;
    return 0;
}
