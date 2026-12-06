/* CPU-only stand-in for the recorder's ioctl and memory-sampling dependencies. */
#define _GNU_SOURCE
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

enum { FAKE_FD = 555 };
static _Thread_local int ioctl_seen;

ssize_t readlink(const char *path, char *dst, size_t capacity)
{
    static const char device[] = "/dev/nvidia\"fixture\\device";
    if (strcmp(path, "/proc/self/fd/555") != 0)
        return syscall(SYS_readlink, path, dst, capacity);
    size_t count = sizeof device - 1;
    if (count > capacity)
        count = capacity;
    memcpy(dst, device, count);
    return count;
}

ssize_t process_vm_readv(pid_t pid, const struct iovec *local, unsigned long local_count,
                         const struct iovec *remote, unsigned long remote_count,
                         unsigned long flags)
{
    if (pid != getpid() || local_count != 1 || flags)
        abort();
    size_t copied = 0;
    for (unsigned long i = 0; i < remote_count; i++) {
        if (remote[i].iov_len > local[0].iov_len - copied)
            abort();
        memcpy((char *)local[0].iov_base + copied, remote[i].iov_base, remote[i].iov_len);
        copied += remote[i].iov_len;
    }
    if (ioctl_seen && local[0].iov_len == 4096 && getenv("NV_CAPTURE_FIXTURE_SHORT_OUTPUT"))
        return copied - 1;
    return copied;
}

int ioctl(int fd, unsigned long request, ...)
{
    if (fd != FAKE_FD || (request & 0xff) != 0x2a)
        abort();
    ioctl_seen = 1;
    return 0;
}
