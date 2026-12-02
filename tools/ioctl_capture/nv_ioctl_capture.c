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
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>
#ifdef NV_CAPTURE_IO_URING
#include <liburing.h>
#endif

enum { OUTPUT_BUFFER_SIZE = 1 << 16 };
static FILE *out;
static char output_buffer[OUTPUT_BUFFER_SIZE];
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_once_t resolve_once = PTHREAD_ONCE_INIT;
static pthread_once_t output_once = PTHREAD_ONCE_INIT;
static unsigned long seq;
static int (*real_ioctl)(int, unsigned long, ...);
static int output_failed;

static void resolve_ioctl(void) {
    real_ioctl = dlsym(RTLD_NEXT, "ioctl");
}

static void report_output_error(void) {
    if (!output_failed) {
        output_failed = 1;
        dprintf(STDERR_FILENO, "NV_CAPTURE_ERROR: writing trace: %s\n", strerror(errno));
    }
}

#ifdef NV_CAPTURE_IO_URING
/* Keep one append in flight so records are ordered and the next ioctl can run
 * while the kernel writes the current chunk. The buffer lives until exit even
 * if a ring error prevents us from collecting a completion. */
static struct {
    struct io_uring ring;
    FILE *sink;
    pid_t owner;
    size_t pending;
    int error;
    char data[OUTPUT_BUFFER_SIZE];
} capture_ring;

static int write_all(int fd, const char *buf, size_t len) {
    while (len) {
        ssize_t count = write(fd, buf, len);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return count == 0 ? EIO : errno;
        buf += count;
        len -= (size_t)count;
    }
    return 0;
}

static int finish_append(void) {
    if (capture_ring.error || !capture_ring.pending) return capture_ring.error;

    struct io_uring_cqe *cqe;
    int rc;
    do rc = io_uring_wait_cqe(&capture_ring.ring, &cqe); while (rc == -EINTR);
    if (rc < 0) return capture_ring.error = -rc;

    rc = cqe->res;
    io_uring_cqe_seen(&capture_ring.ring, cqe);
    if (rc == -EINTR || rc == -EOPNOTSUPP) rc = 0;
    if (rc < 0) return capture_ring.error = -rc;
    if ((size_t)rc > capture_ring.pending) return capture_ring.error = EIO;

    capture_ring.error = write_all(fileno(capture_ring.sink), capture_ring.data + rc,
                                   capture_ring.pending - (size_t)rc);
    capture_ring.pending = 0;
    return capture_ring.error;
}

static ssize_t ring_write(void *cookie, const char *buf, size_t len) {
    FILE *sink = cookie;
    if (capture_ring.owner != getpid()) {
        /* A forked child cannot submit to or reap the parent's ring. */
        errno = write_all(fileno(sink), buf, len);
        return errno ? 0 : (ssize_t)len;
    }

    int err = finish_append();
    if (err) {
        errno = err;
        return 0;
    }
    if (!len) return 0;
    if (len > sizeof capture_ring.data) {
        errno = write_all(fileno(sink), buf, len);
        return errno ? 0 : (ssize_t)len;
    }

    struct io_uring_sqe *sqe = io_uring_get_sqe(&capture_ring.ring);
    if (!sqe) {
        errno = capture_ring.error = EIO;
        return 0;
    }
    memcpy(capture_ring.data, buf, len);
    io_uring_prep_write(sqe, fileno(sink), capture_ring.data, len, (uint64_t)-1);
    sqe->flags |= IOSQE_ASYNC;
    int rc;
    do rc = io_uring_submit(&capture_ring.ring); while (rc == -EINTR);
    if (rc != 1) {
        errno = capture_ring.error = rc < 0 ? -rc : EIO;
        return 0;
    }
    capture_ring.pending = len;
    return (ssize_t)len;
}

static int ring_close(void *cookie) {
    FILE *sink = cookie;
    int err = 0;
    if (capture_ring.owner == getpid()) {
        err = finish_append();
        io_uring_queue_exit(&capture_ring.ring);
    }
    int rc = fclose(sink);
    if (err) {
        errno = err;
        return -1;
    }
    return rc;
}

static FILE *with_io_uring(FILE *sink) {
    struct stat st;
    if (fstat(fileno(sink), &st) || !S_ISREG(st.st_mode)) return sink;
    int rc = io_uring_queue_init(2, &capture_ring.ring, 0);
    if (rc < 0) {
        fprintf(stderr, "NV_CAPTURE: io_uring unavailable: %s\n", strerror(-rc));
        return sink;
    }
    FILE *async = fopencookie(sink, "w", (cookie_io_functions_t){.write = ring_write, .close = ring_close});
    if (!async) {
        io_uring_queue_exit(&capture_ring.ring);
        return sink;
    }
    capture_ring.sink = sink;
    capture_ring.owner = getpid();
    return async;
}
#endif

static void close_output(void) {
    pthread_mutex_lock(&lock);
    if (out && fclose(out) == EOF) report_output_error();
    out = NULL;
    pthread_mutex_unlock(&lock);
}

static void before_fork(void) {
    pthread_mutex_lock(&lock);
    if (out && fflush(out) == EOF) report_output_error();
#ifdef NV_CAPTURE_IO_URING
    if (capture_ring.owner == getpid()) {
        int err = finish_append();
        if (err) {
            errno = err;
            report_output_error();
        }
    }
#endif
}

static void after_fork(void) {
    pthread_mutex_unlock(&lock);
}

static void open_output(void) {
    const char *path = getenv("NV_CAPTURE_OUT");
    int fd = path ? open(path, O_WRONLY | O_APPEND | O_CLOEXEC | O_CREAT | O_NOFOLLOW, 0600)
                  : fcntl(STDERR_FILENO, F_DUPFD_CLOEXEC, 3);
    if (fd < 0 || !(out = fdopen(fd, "a"))) {
        report_output_error();
        if (fd >= 0) close(fd);
        return;
    }
#ifdef NV_CAPTURE_IO_URING
    if (path) out = with_io_uring(out);
#endif
    setvbuf(out, output_buffer, _IOFBF, sizeof output_buffer);
    pthread_atfork(before_fork, after_fork, after_fork);
    atexit(close_output);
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

static void hex(const unsigned char *b, size_t n) {
    static const char digits[] = "0123456789abcdef";
    char encoded[4096];
    while (n) {
        size_t chunk = n < sizeof encoded / 2 ? n : sizeof encoded / 2;
        for (size_t i = 0; i < chunk; i++) {
            encoded[i * 2] = digits[b[i] >> 4];
            encoded[i * 2 + 1] = digits[b[i] & 15];
        }
        fwrite(encoded, 2, chunk, out);
        b += chunk;
        n -= chunk;
    }
}

static void json_path(const unsigned char *path) {
    for (; *path; path++) {
        if (*path == '\\' || *path == '"') fputc('\\', out);
        if (*path < 0x20 || *path >= 0x7f) fprintf(out, "\\u%04x", (unsigned)*path);
        else fputc(*path, out);
    }
}

int ioctl(int fd, unsigned long req, ...) {
    int entry_errno = errno;
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    pthread_once(&resolve_once, resolve_ioctl);

    char link[64], dev[128];
    int nv = 0;
    if (fd >= 0) {
        snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
        ssize_t dn = readlink(link, dev, sizeof dev - 1);
        if (dn > 0) {
            dev[dn] = 0;
            nv = strncmp(dev, "/dev/nvidia", 11) == 0;
        }
    }
    if (!nv) {
        errno = entry_errno;
        return real_ioctl ? real_ioctl(fd, req, arg) : syscall(SYS_ioctl, fd, req, arg);
    }

    pthread_once(&output_once, open_output);
    unsigned type = (req >> 8) & 0xff, nr = req & 0xff;
    size_t size = (req >> 16) & 0x3fff;
    int is_rm = type == 'F';
    size_t cap = is_rm ? size : 512;
    if (cap > 1024) cap = 1024;

    static __thread unsigned char top_in[1024], top_out[1024], pin[1 << 16], pout[1 << 16];
    size_t plen = 0;
    uint64_t pptr = 0;
    pid_t pid = getpid();
    size_t top_in_n = safe_read(pid, arg, top_in, cap);
    size_t len_offset = nr == 0x2b && size >= 48 ? 32 : 24;
    if (is_rm && (nr == 0x2a || nr == 0x2b) && top_in_n >= len_offset + 4) {
        uint32_t l = 0;
        memcpy(&pptr, top_in + 16, 8);
        memcpy(&l, top_in + len_offset, 4);
        if (pptr) plen = l > sizeof pin ? sizeof pin : l;
    }
    size_t pin_n = plen ? safe_read(pid, (void *)(uintptr_t)pptr, pin, plen) : 0;

    errno = entry_errno;
    int rc = real_ioctl ? real_ioctl(fd, req, arg) : syscall(SYS_ioctl, fd, req, arg);
    int err = errno;

    size_t top_out_n = safe_read(pid, arg, top_out, cap);
    size_t pout_n = plen ? safe_read(pid, (void *)(uintptr_t)pptr, pout, plen) : 0;
    pthread_mutex_lock(&lock);
    if (out) {
        fprintf(out, "{\"seq\":%lu,\"tid\":%ld,\"dev\":\"",
                seq++, (long)syscall(SYS_gettid));
        json_path((const unsigned char *)dev);
        fprintf(out, "\",\"request\":\"0x%lx\",\"nr\":\"0x%x\",\"rc\":%d,\"errno\":%d,\"in\":\"",
                req, nr, rc, rc < 0 ? err : 0);
        hex(top_in, top_in_n);
        fprintf(out, "\",\"out\":\"");
        hex(top_out, top_out_n);
        fprintf(out, "\"");
        if (plen) {
            fprintf(out, ",\"pin\":\"");
            hex(pin, pin_n);
            fprintf(out, "\",\"pout\":\"");
            hex(pout, pout_n);
            fprintf(out, "\"");
        }
        fprintf(out, "}\n");
#ifdef NV_CAPTURE_IO_URING
        if (capture_ring.owner != pid && fflush(out) == EOF) report_output_error();
#else
        if (fflush(out) == EOF) report_output_error();
#endif
        if (ferror(out)) report_output_error();
    }
    pthread_mutex_unlock(&lock);
    errno = err;
    return rc;
}
