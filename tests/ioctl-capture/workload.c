#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

enum { FAKE_FD = 555, PAYLOAD = 65536 };

static void emit(unsigned count, unsigned char tag, unsigned bytes)
{
    unsigned char payload[PAYLOAD + 1], arg[32] = {0};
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

static void prepare_fork(void)
{
    emit(1, 0xdd, 8);
}

static void child_after_fork(void)
{
    emit(1, 0xee, 8);
}

static void *contended_writer(void *opaque)
{
    int *pipes = opaque;
    void (*pause_write)(int, int) = dlsym(RTLD_DEFAULT, "nv_capture_fixture_pause_write");
    if (!pause_write)
        abort();
    pause_write(pipes[1], pipes[2]);
    emit(1, 0x77, 8);
    return NULL;
}

static int fork_with_writer_locked(void)
{
    int pipes[4];
    pthread_t writer;
    char ready;
    if (pipe(pipes) || pipe(pipes + 2) || pthread_atfork(NULL, NULL, child_after_fork))
        return 2;
    emit(1, 0x11, 16);
    if (pthread_create(&writer, NULL, contended_writer, pipes) || read(pipes[0], &ready, 1) != 1)
        return 3;
    pid_t child = fork();
    if (child == 0)
        _exit(0);
    int status;
    if (child < 0 || waitpid(child, &status, 0) != child || status)
        return 4;
    return write(pipes[3], &ready, 1) == 1 && !pthread_join(writer, NULL) ? 0 : 5;
}

int main(int argc, char **argv)
{
    if (argc == 2 && strcmp(argv[1], "incomplete-child") == 0) {
        emit(1, 0x11, 16);
        pid_t child = fork();
        if (child == 0) {
            if (setenv("NV_CAPTURE_FIXTURE_INTERRUPT_IOCTL", "1", 1))
                _exit(2);
            emit(1, 0x22, 8);
            _exit(3);
        }
        int status;
        return child > 0 && waitpid(child, &status, 0) == child
            && WIFEXITED(status) && WEXITSTATUS(status) == 23 ? 0 : 4;
    }
    if (argc == 2 && strcmp(argv[1], "fork-contended") == 0)
        return fork_with_writer_locked();
    if (argc == 2 && strcmp(argv[1], "fork-handlers") == 0) {
        if (pthread_atfork(prepare_fork, NULL, child_after_fork))
            return 2;
        emit(1, 0x11, 16);
        pid_t child = fork();
        if (child == 0)
            _exit(0);
        int status;
        return child > 0 && waitpid(child, &status, 0) == child && status == 0 ? 0 : 3;
    }
    if (argc == 2 && strcmp(argv[1], "exec") == 0) {
        emit(1, 0x11, PAYLOAD);
        execl("/proc/self/exe", argv[0], "after-exec", (char *)NULL);
        return 4;
    }
    if (argc == 2 && strcmp(argv[1], "after-exec") == 0) {
        emit(1, 0x44, 32);
        return 0;
    }
    if (argc == 2 && strcmp(argv[1], "oversize") == 0) {
        emit(1, 0x33, PAYLOAD + 1);
        return 0;
    }
    if (argc == 2 && strcmp(argv[1], "errno-only") == 0) {
        int rc = ioctl(FAKE_FD, (32 << 16) | ('F' << 8) | 0x2a, (void *)NULL);
        return rc == -1 && errno == EFAULT ? 0 : 4;
    }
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
