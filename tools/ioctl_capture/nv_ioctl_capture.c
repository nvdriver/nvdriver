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

static int output_fd = -1;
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

/* A regular O_APPEND file serializes individual writes across processes. If a
 * write is short, report a failed capture instead of appending the rest after
 * another process might already have written its own record. */
static int append_once(const char *data, size_t len) {
    ssize_t count;
    do count = write(output_fd, data, len); while (count < 0 && errno == EINTR);
    if (count < 0) return errno;
    return (size_t)count == len ? 0 : EIO;
}

#ifdef NV_CAPTURE_IO_URING
enum { OUTPUT_BUFFER_SIZE = 1 << 16 };
/* Keep a batch of complete records in flight while the next batch fills. */
static struct {
    struct io_uring ring;
    pid_t owner;
    size_t queued;
    size_t pending;
    int error;
    char batch[OUTPUT_BUFFER_SIZE];
    char in_flight[OUTPUT_BUFFER_SIZE];
} capture_ring;

static int finish_append(void) {
    if (capture_ring.error || !capture_ring.pending) return capture_ring.error;

    struct io_uring_cqe *cqe;
    int rc;
    do rc = io_uring_wait_cqe(&capture_ring.ring, &cqe); while (rc == -EINTR);
    if (rc < 0) return capture_ring.error = -rc;

    rc = cqe->res;
    io_uring_cqe_seen(&capture_ring.ring, cqe);
    if (rc == -EINTR || rc == -EOPNOTSUPP) {
        capture_ring.error = append_once(capture_ring.in_flight, capture_ring.pending);
    } else if (rc < 0) {
        capture_ring.error = -rc;
    } else if ((size_t)rc != capture_ring.pending) {
        capture_ring.error = EIO;
    }
    capture_ring.pending = 0;
    return capture_ring.error;
}

static int submit_batch(void) {
    if (!capture_ring.queued) return capture_ring.error;
    int err = finish_append();
    if (err) return err;

    struct io_uring_sqe *sqe = io_uring_get_sqe(&capture_ring.ring);
    if (!sqe) return capture_ring.error = EIO;
    memcpy(capture_ring.in_flight, capture_ring.batch, capture_ring.queued);
    io_uring_prep_write(sqe, output_fd, capture_ring.in_flight, capture_ring.queued, (uint64_t)-1);
    sqe->flags |= IOSQE_ASYNC;
    int rc;
    do rc = io_uring_submit(&capture_ring.ring); while (rc == -EINTR);
    if (rc != 1) return capture_ring.error = rc < 0 ? -rc : EIO;
    capture_ring.pending = capture_ring.queued;
    capture_ring.queued = 0;
    return 0;
}

static int append_ring_record(const char *data, size_t len) {
    if (capture_ring.error) return capture_ring.error;
    if (len > sizeof capture_ring.batch - capture_ring.queued) {
        int err = submit_batch();
        if (err) return err;
    }
    if (len > sizeof capture_ring.batch) {
        int err = finish_append();
        return err ? err : append_once(data, len);
    }
    memcpy(capture_ring.batch + capture_ring.queued, data, len);
    capture_ring.queued += len;
    return 0;
}

static void init_ring(void) {
    struct stat st;
    if (fstat(output_fd, &st) || !S_ISREG(st.st_mode)) return;
    int rc = io_uring_queue_init(2, &capture_ring.ring, 0);
    if (rc < 0) {
        fprintf(stderr, "NV_CAPTURE: io_uring unavailable: %s\n", strerror(-rc));
        return;
    }
    capture_ring.owner = getpid();
}
#endif

static void flush_output(void) {
#ifdef NV_CAPTURE_IO_URING
    if (capture_ring.owner == getpid()) {
        int err = submit_batch();
        if (!err) err = finish_append();
        if (err) {
            errno = err;
            report_output_error();
        }
    }
#endif
}

static void close_output(void) {
    pthread_mutex_lock(&lock);
    flush_output();
#ifdef NV_CAPTURE_IO_URING
    if (capture_ring.owner == getpid()) io_uring_queue_exit(&capture_ring.ring);
#endif
    if (output_fd >= 0 && close(output_fd) < 0) report_output_error();
    output_fd = -1;
    pthread_mutex_unlock(&lock);
}

static void before_fork(void) {
    pthread_mutex_lock(&lock);
    flush_output();
}

static void after_fork(void) {
    pthread_mutex_unlock(&lock);
}

static void open_output(void) {
    const char *path = getenv("NV_CAPTURE_OUT");
    output_fd = path ? open(path, O_WRONLY | O_APPEND | O_CLOEXEC | O_CREAT | O_NOFOLLOW, 0600)
                     : fcntl(STDERR_FILENO, F_DUPFD_CLOEXEC, 3);
    if (output_fd < 0) {
        report_output_error();
        return;
    }
#ifdef NV_CAPTURE_IO_URING
    if (path) init_ring();
#endif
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

static void hex(FILE *out, const unsigned char *b, size_t n) {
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

static void json_path(FILE *out, const unsigned char *path) {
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
    char *data = NULL;
    size_t data_len = 0;
    if (output_fd >= 0 && !output_failed) {
        FILE *out = open_memstream(&data, &data_len);
        if (!out) {
            report_output_error();
            goto unlock;
        }
        fprintf(out, "{\"seq\":%lu,\"tid\":%ld,\"dev\":\"",
                seq++, (long)syscall(SYS_gettid));
        json_path(out, (const unsigned char *)dev);
        fprintf(out, "\",\"request\":\"0x%lx\",\"nr\":\"0x%x\",\"rc\":%d,\"errno\":%d,\"in\":\"",
                req, nr, rc, rc < 0 ? err : 0);
        hex(out, top_in, top_in_n);
        fprintf(out, "\",\"out\":\"");
        hex(out, top_out, top_out_n);
        fprintf(out, "\"");
        if (plen) {
            fprintf(out, ",\"pin\":\"");
            hex(out, pin, pin_n);
            fprintf(out, "\",\"pout\":\"");
            hex(out, pout, pout_n);
            fprintf(out, "\"");
        }
        fprintf(out, "}\n");
        int write_err = ferror(out) ? EIO : 0;
        if (fclose(out) == EOF) write_err = errno;
        if (!write_err) {
#ifdef NV_CAPTURE_IO_URING
            if (capture_ring.owner == pid)
                write_err = append_ring_record(data, data_len);
            else
#endif
                write_err = append_once(data, data_len);
        }
        if (write_err) {
            errno = write_err;
            report_output_error();
        }
    }
unlock:
    free(data);
    pthread_mutex_unlock(&lock);
    errno = err;
    return rc;
}
