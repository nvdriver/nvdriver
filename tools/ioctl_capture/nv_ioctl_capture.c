// LD_PRELOAD shim: records every ioctl a userspace process sends to /dev/nvidia* as JSON lines.
// It only reads the caller's memory (before and after the real ioctl); it changes nothing.
//
//   gcc -shared -fPIC -O1 -o nv_ioctl_capture.so nv_ioctl_capture.c -ldl
//   NV_CAPTURE_OUT=/path/capture.jsonl LD_PRELOAD=./nv_ioctl_capture.so <workload>
//
// Per record: seq, tid, dev, request, nr, rc, errno, "in" (top-level struct before), "out" (after),
// and for RM_CONTROL (0x2a) / RM_ALLOC (0x2b) the nested parameter buffer "pin"/"pout".
// Nested pointers inside a parameter buffer are not followed. UVM requests carry no size in the
// request number, so up to 512 readable bytes are dumped.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>
#ifdef NV_CAPTURE_IO_URING
#include <liburing.h>
#endif

enum {
    TOP_BYTES = 1024,
    NESTED_BYTES = 1 << 16,
    DEVICE_BYTES = 128,
    /* Two hex snapshots of each buffer, the escaped path, and JSON metadata. */
    RECORD_BYTES = 4 * (TOP_BYTES + NESTED_BYTES) + 6 * DEVICE_BYTES + 512,
};
static int capture_fd = -1;
static int status_fd = -1;
static int regular_output;
static pid_t capture_owner;
static char record[RECORD_BYTES];
static _Thread_local char forked_record[RECORD_BYTES];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_once_t resolve_once = PTHREAD_ONCE_INIT;
static pthread_once_t output_once = PTHREAD_ONCE_INIT;
static atomic_ulong seq;
static int (*real_ioctl)(int, unsigned long, ...);
static atomic_int output_failed;

static void resolve_ioctl(void) {
    real_ioctl = dlsym(RTLD_NEXT, "ioctl");
}

static int write_status(const char *message) {
    if (status_fd < 0) return 0;
    size_t size = strlen(message);
    ssize_t written;
    do written = write(status_fd, message, size); while (written < 0 && errno == EINTR);
    return written >= 0 && (size_t)written == size;
}

static void report_output_error(int err) {
    if (!atomic_exchange_explicit(&output_failed, 1, memory_order_relaxed)) {
        const char *message = err == EFBIG
            ? "NV_CAPTURE_ERROR: RM parameters exceed the 65536-byte capture limit\n"
            : "NV_CAPTURE_ERROR: capturing trace failed\n";
        if (err == EFAULT)
            message = "NV_CAPTURE_ERROR: incomplete required RM snapshot\n";
        if (!write_status(message))
            dprintf(STDERR_FILENO, "%s", message);
    }
}

static int append_bytes(const char *buf, size_t len) {
    while (len) {
        ssize_t count = write(capture_fd, buf, len);
        if (count < 0 && errno == EINTR) continue;
        if (count < 0) return errno;
        if (count == 0 || (regular_output && (size_t)count != len)) return EIO;
        buf += count;
        len -= (size_t)count;
    }
    return 0;
}

#ifdef NV_CAPTURE_IO_URING
enum { RING_MIN_RECORD_BYTES = 64 * 1024 };
static struct io_uring capture_ring;
static pid_t ring_owner;
static int ring_active;

static void close_ring(void) {
    if (ring_active) io_uring_queue_exit(&capture_ring);
    ring_active = 0;
    ring_owner = 0;
}

static void finish_ring(void) {
    if (capture_owner != getpid()) return;
    int cancel_state;
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &cancel_state);
    pthread_mutex_lock(&lock);
    if (ring_owner == getpid()) close_ring();
    /* Earlier atexit handlers can still append using the trace descriptor. */
    pthread_mutex_unlock(&lock);
    pthread_setcancelstate(cancel_state, NULL);
}

static int start_ring(void) {
    int rc = io_uring_queue_init(2, &capture_ring, 0);
    if (rc < 0) {
        dprintf(STDERR_FILENO, "NV_CAPTURE: io_uring unavailable: %s\n", strerror(-rc));
        ring_owner = 0;
        return 0;
    }
    ring_active = 1;
    if (atexit(finish_ring)) {
        dprintf(STDERR_FILENO, "NV_CAPTURE: io_uring unavailable: cannot register cleanup\n");
        close_ring();
    }
    return ring_active;
}
static int append_with_ring(const char *buffer, size_t len) {
    /* Complete each append before returning to the workload. _exit() and
     * exec can both bypass normal exit handlers. */
    struct io_uring_sqe *sqe = io_uring_get_sqe(&capture_ring);
    if (!sqe) return EIO;
    io_uring_prep_write(sqe, capture_fd, buffer, len, (uint64_t)-1);
    int rc;
    do rc = io_uring_submit_and_wait(&capture_ring, 1); while (rc == -EINTR);
    if (rc < 0) return -rc;
    struct io_uring_cqe *cqe;
    do rc = io_uring_wait_cqe(&capture_ring, &cqe); while (rc == -EINTR);
    if (rc < 0) return -rc;

    rc = cqe->res;
    io_uring_cqe_seen(&capture_ring, cqe);
    if (rc == -EOPNOTSUPP) {
        dprintf(STDERR_FILENO, "NV_CAPTURE: io_uring unavailable: trace writes are unsupported\n");
        close_ring();
        return append_bytes(buffer, len);
    }
    if (rc == -EINTR) return append_bytes(buffer, len);
    if (rc < 0) return -rc;
    /* A suffix would be a separate append and could cross another writer's
     * record. Treat a short regular-file write as an incomplete trace. */
    return (size_t)rc == len ? 0 : EIO;
}
#endif

static int append_record(const char *buffer, size_t len, pid_t pid) {
#ifdef NV_CAPTURE_IO_URING
    if (len >= RING_MIN_RECORD_BYTES && ring_owner == pid && (ring_active || start_ring()))
        return append_with_ring(buffer, len);
#else
    (void)pid;
#endif
    return append_bytes(buffer, len);
}

static void open_output(void) {
    const char *path = getenv("NV_CAPTURE_OUT");
    const char *status = getenv("NV_CAPTURE_STATUS");
    if (status) {
        status_fd = open(status, O_WRONLY | O_APPEND | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
        if (status_fd < 0) {
            report_output_error(errno);
            return;
        }
        struct stat output_status;
        if (fstat(status_fd, &output_status) < 0 || !S_ISREG(output_status.st_mode)) {
            close(status_fd);
            status_fd = -1;
            report_output_error(EINVAL);
            return;
        }
    }
    int fd = path ? open(path, O_WRONLY | O_APPEND | O_CLOEXEC | O_CREAT | O_NOFOLLOW | O_NONBLOCK, 0600)
                  : fcntl(STDERR_FILENO, F_DUPFD_CLOEXEC, 3);
    if (fd < 0) {
        report_output_error(errno);
        return;
    }
    struct stat st;
    if (fstat(fd, &st) < 0) {
        report_output_error(errno);
        close(fd);
        return;
    }
    regular_output = S_ISREG(st.st_mode);
    if (path && !regular_output) {
        report_output_error(EINVAL);
        close(fd);
        return;
    }
    /* Pin a shared lock to the open trace descriptor itself. A forked
     * process that retains the descriptor can still append to the trace. */
    if (status_fd >= 0 && flock(fd, LOCK_SH | LOCK_NB) < 0) {
        report_output_error(errno);
        close(fd);
        return;
    }
    capture_owner = getpid();
    capture_fd = fd;
#ifdef NV_CAPTURE_IO_URING
    if (path) ring_owner = capture_owner;
#endif
}

static size_t safe_read(pid_t pid, const void *p, void *dst, size_t n) {
    enum { PAGE = 4096, MAX_IOV = 17 };
    struct iovec remote[MAX_IOV], local = {dst, n};
    size_t done = 0;
    int count = 0;
    uintptr_t address = (uintptr_t)p;
    if (!address || !n || n > UINTPTR_MAX - address || n > (MAX_IOV - 1) * PAGE) return 0;
    while (done < n) {
        size_t step = PAGE - ((address + done) % PAGE);
        if (step > n - done) step = n - done;
        remote[count++] = (struct iovec){(void *)(address + done), step};
        done += step;
    }
    ssize_t copied = process_vm_readv(pid, &local, 1, remote, count, 0);
    return copied < 0 ? 0 : (size_t)copied;
}

static char *hex(char *dst, const unsigned char *bytes, size_t len) {
    static const char digits[] = "0123456789abcdef";
    for (size_t i = 0; i < len; i++) {
        dst[i * 2] = digits[bytes[i] >> 4];
        dst[i * 2 + 1] = digits[bytes[i] & 15];
    }
    return dst + len * 2;
}

static char *literal(char *dst, const char *s) {
    size_t len = strlen(s);
    memcpy(dst, s, len);
    return dst + len;
}

static char *json_path(char *dst, const unsigned char *path) {
    for (; *path; path++) {
        if (*path < 0x20 || *path >= 0x7f) {
            dst = hex(literal(dst, "\\u00"), path, 1);
        } else {
            if (*path == '\\' || *path == '"') *dst++ = '\\';
            *dst++ = *path;
        }
    }
    return dst;
}

int ioctl(int fd, unsigned long req, ...) {
    int entry_errno = errno;
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    pthread_once(&resolve_once, resolve_ioctl);

    char link[64], dev[DEVICE_BYTES];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t dn = fd >= 0 ? readlink(link, dev, sizeof dev - 1) : -1;
    int nv = 0;
    if (dn > 0) {
        dev[dn] = 0;
        nv = strncmp(dev, "/dev/nvidia", 11) == 0;
        if (!nv && getenv("NV_CAPTURE_DRM") && strncmp(dev, "/dev/dri/", 9) == 0)
            nv = 1;
    }
    if (nv) pthread_once(&output_once, open_output);
    int recording = nv && capture_fd >= 0 && !atomic_load_explicit(&output_failed, memory_order_relaxed);
    /* Record work before entering the ioctl. Process exit closes the locks,
     * so a started record stays visible even if the process cannot finish it. */
    if (recording && status_fd >= 0 && !write_status("NV_CAPTURE_BEGIN\n")) {
        report_output_error(EIO);
        recording = 0;
    }
    if (!recording) {
        errno = entry_errno;
        return real_ioctl ? real_ioctl(fd, req, arg) : syscall(SYS_ioctl, fd, req, arg);
    }

    unsigned type = (req >> 8) & 0xff, nr = req & 0xff;
    size_t size = (req >> 16) & 0x3fff;
    int is_rm = type == 'F';
    int is_drm = type == 'd';
    int is_nvkms = type == 'm';
    int required_output = is_rm && (nr == 0x29 || nr == 0x2a || nr == 0x2b);
    size_t cap = (is_rm || is_drm || is_nvkms) ? size : 512;
    if (cap > TOP_BYTES) cap = TOP_BYTES;

    static __thread unsigned char top_in[TOP_BYTES], top_out[TOP_BYTES], pin[NESTED_BYTES], pout[NESTED_BYTES];
    size_t top_in_n = 0, plen = 0;
    uint32_t params_size = 0;
    uint64_t pptr = 0;
    pid_t pid = getpid();
    top_in_n = safe_read(pid, arg, top_in, cap);
    size_t len_offset = nr == 0x2b && size >= 48 ? 32 : 24;
    if (is_rm && (nr == 0x2a || nr == 0x2b) && top_in_n >= len_offset + 4) {
        memcpy(&pptr, top_in + 16, 8);
        memcpy(&params_size, top_in + len_offset, 4);
        if (pptr) plen = params_size > sizeof pin ? sizeof pin : params_size;
    } else if (is_nvkms && nr == 0 && top_in_n >= 16) {
        uint32_t l = 0;
        memcpy(&l, top_in + 4, 4);
        memcpy(&pptr, top_in + 8, 8);
        if (pptr) plen = l > sizeof pin ? sizeof pin : l;
    } else if (is_drm && (nr == 0x41 || nr == 0x49 || nr == 0x4d || nr == 0x54) && top_in_n >= 24) {
        uint64_t l = 0;
        memcpy(&pptr, top_in + 8, 8);
        memcpy(&l, top_in + 16, 8);
        if (pptr) plen = l > sizeof pin ? sizeof pin : (size_t)l;
    }
    size_t pin_n = plen ? safe_read(pid, (void *)(uintptr_t)pptr, pin, plen) : 0;

    errno = entry_errno;
    int rc = real_ioctl ? real_ioctl(fd, req, arg) : syscall(SYS_ioctl, fd, req, arg);
    int err = errno;

    size_t top_out_n = safe_read(pid, arg, top_out, cap);
    size_t pout_n = plen ? safe_read(pid, (void *)(uintptr_t)pptr, pout, plen) : 0;
    int cancel_state;
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &cancel_state);
    /* A forked process uses its own scratch buffer and the append descriptor.
     * Its handlers may run while the parent's writer mutex is held. */
    int owns_writer = pid == capture_owner;
    char *buffer = owns_writer ? record : forked_record;
    if (owns_writer) pthread_mutex_lock(&lock);
    if (rc >= 0 && required_output) {
        if (pptr && params_size > sizeof pout)
            report_output_error(EFBIG);
        else if (top_in_n != size || top_out_n != size || (pptr && pout_n != params_size))
            report_output_error(EFAULT);
    }
    if (!atomic_load_explicit(&output_failed, memory_order_relaxed)) {
        /* Fixed-width numeric fields fit the 512-byte metadata budget. */
        unsigned long sequence = atomic_fetch_add_explicit(&seq, 1, memory_order_relaxed);
        char *dst = buffer + sprintf(buffer, "{\"seq\":%lu,\"tid\":%ld,\"dev\":\"",
                                     sequence, (long)syscall(SYS_gettid));
        dst = json_path(dst, (const unsigned char *)dev);
        dst += sprintf(dst, "\",\"request\":\"0x%lx\",\"nr\":\"0x%x\",\"rc\":%d,\"errno\":%d,\"in\":\"",
                       req, nr, rc, rc < 0 ? err : 0);
        dst = hex(dst, top_in, top_in_n);
        dst = hex(literal(dst, "\",\"out\":\""), top_out, top_out_n);
        if (plen) {
            dst = hex(literal(dst, "\",\"pin\":\""), pin, pin_n);
            dst = hex(literal(dst, "\",\"pout\":\""), pout, pout_n);
        }
        dst = literal(dst, "\"}\n");
        int write_err = append_record(buffer, (size_t)(dst - buffer), pid);
        if (write_err) {
            report_output_error(write_err);
        } else if (status_fd >= 0) {
            if (!write_status("NV_CAPTURE_OK\n")) report_output_error(EIO);
        }
    }
    if (owns_writer) pthread_mutex_unlock(&lock);
    pthread_setcancelstate(cancel_state, NULL);
    errno = err;
    return rc;
}
