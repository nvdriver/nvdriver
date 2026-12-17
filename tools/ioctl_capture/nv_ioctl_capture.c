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
#include <limits.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

static FILE *out;
static int out_fd = -1;
static const char *capture_status_path;
static int failure_fd = -1;
static int fork_fd = -1;
static pid_t output_pid;
static pid_t writer_pid;
static int capture_failed;
static int completion_published;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_once_t ioctl_once = PTHREAD_ONCE_INIT;
static unsigned long seq;
static int (*real_ioctl)(int, unsigned long, ...);

static void resolve_real_ioctl(void) {
    real_ioctl = dlsym(RTLD_NEXT, "ioctl");
}

static int write_all_fd(int fd, const char *buffer, size_t length) {
    size_t written = 0;
    while (written < length) {
        ssize_t count = write(fd, buffer + written, length - written);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return -1;
        written += (size_t)count;
    }
    return 0;
}

static size_t append_text(char *buffer, size_t capacity, size_t offset, const char *text) {
    while (*text && offset < capacity) buffer[offset++] = *text++;
    return offset;
}

static size_t append_pid(char *buffer, size_t capacity, size_t offset, long pid) {
    char digits[24];
    size_t count = 0;
    unsigned long value = pid < 0 ? 0 : (unsigned long)pid;
    do {
        digits[count++] = (char)('0' + value % 10);
        value /= 10;
    } while (value && count < sizeof digits);
    while (count && offset < capacity) buffer[offset++] = digits[--count];
    return offset;
}

static void report_failure(const char *phase) {
    int saved_errno = errno;
    char line[256];
    size_t offset = 0;
    offset = append_text(line, sizeof line, offset, "capture failure phase=");
    offset = append_text(line, sizeof line, offset, phase);
    offset = append_text(line, sizeof line, offset, " pid=");
    offset = append_pid(line, sizeof line, offset, (long)getpid());
    if (offset < sizeof line) line[offset++] = '\n';
    if (failure_fd < 0 || write_all_fd(failure_fd, line, offset) != 0)
        (void)write_all_fd(STDERR_FILENO, line, offset);
    errno = saved_errno;
}

static void report_fork(void) {
    if (fork_fd < 0) {
        report_failure("fork-channel");
        return;
    }
    char line[64];
    size_t offset = 0;
    offset = append_text(line, sizeof line, offset, "fork pid=");
    offset = append_pid(line, sizeof line, offset, (long)getpid());
    if (offset < sizeof line) line[offset++] = '\n';
    if (write_all_fd(fork_fd, line, offset) != 0) report_failure("fork-record");
}

static int publish_status(const char *kind, int complete) {
    if (!capture_status_path) return 0;
    char final_path[PATH_MAX], temporary_path[PATH_MAX], line[64];
    long pid = (long)getpid();
    int final_length = snprintf(final_path, sizeof final_path, "%s.%s.%ld",
                                capture_status_path, kind, pid);
    int temporary_length = snprintf(temporary_path, sizeof temporary_path, "%s.tmp.%s.%ld",
                                   capture_status_path, kind, pid);
    if (final_length < 0 || final_length >= (int)sizeof final_path ||
        temporary_length < 0 || temporary_length >= (int)sizeof temporary_path)
        return -1;
    int length;
    if (strcmp(kind, "started") == 0)
        length = snprintf(line, sizeof line, "started pid=%ld\n", pid);
    else
        length = snprintf(line, sizeof line, "complete=%d pid=%ld\n", complete, pid);
    if (length < 0 || length >= (int)sizeof line) return -1;

    unlink(final_path);
    unlink(temporary_path);
    int fd = open(temporary_path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    if (fd < 0) return -1;
    if (fchmod(fd, 0644) != 0) {
        close(fd);
        unlink(temporary_path);
        return -1;
    }
    size_t written = 0;
    while (written < (size_t)length) {
        ssize_t count = write(fd, line + written, (size_t)length - written);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) {
            close(fd);
            unlink(temporary_path);
            return -1;
        }
        written += (size_t)count;
    }
    int failed = fsync(fd) != 0;
    if (close(fd) != 0) failed = 1;
    if (!failed && rename(temporary_path, final_path) != 0) failed = 1;
    if (failed) {
        unlink(temporary_path);
        return -1;
    }
    return 0;
}

static void open_capture_out_locked(void) {
    const char *path = getenv("NV_CAPTURE_OUT");
    output_pid = getpid();
    writer_pid = 0;
    completion_published = 0;
    capture_failed = 0;
    if (path) {
        int fd = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
        if (fd >= 0) {
            out = fdopen(fd, "a");
            if (out) {
                out_fd = fd;
                setvbuf(out, NULL, _IOFBF, 1 << 16);
            } else {
                close(fd);
            }
        }
        if (!out) {
            capture_failed = 1;
            report_failure("transcript-open");
        }
    } else {
        out = fopen("/dev/stderr", "a");
        if (out) setvbuf(out, NULL, _IOFBF, 1 << 16);
    }
}

static void ensure_writer(void) {
    pid_t pid = getpid();
    pthread_mutex_lock(&lock);
    if (output_pid != pid) {
        /* A forked child must not flush or reuse the parent's copied stdio state. */
        out_fd = -1;
        out = NULL;
        open_capture_out_locked();
    }
    if (writer_pid != pid) {
        writer_pid = pid;
        if (publish_status("started", 0) != 0) {
            capture_failed = 1;
            report_failure("writer-registration");
        }
    }
    pthread_mutex_unlock(&lock);
}

static void prepare_fork(void) {
    pthread_mutex_lock(&lock);
    if (out && (fflush(out) != 0 || ferror(out))) {
        capture_failed = 1;
        report_failure("fork-prepare-flush");
    }
}

static void parent_fork(void) {
    pthread_mutex_unlock(&lock);
}

static void child_fork(void) {
    pthread_mutex_unlock(&lock);
    /* The prepare hook flushed the copied stdio buffer.  Leave its FILE
     * object registered for process-exit cleanup, but stop using it here. */
    out_fd = -1;
    out = NULL;
    output_pid = 0;
    writer_pid = 0;
    capture_failed = 0;
    completion_published = 0;
    ioctl_once = (pthread_once_t)PTHREAD_ONCE_INIT;
    real_ioctl = NULL;
    report_fork();
}

static int parse_channel_fd(const char *text) {
    if (!text || !*text) return -1;
    char *end = NULL;
    errno = 0;
    long value = strtol(text, &end, 10);
    if (errno || end == text || *end || value < 3 || value > INT_MAX) return -1;
    if (fcntl((int)value, F_GETFD) < 0) return -1;
    return (int)value;
}

__attribute__((constructor)) static void init_capture(void) {
    capture_status_path = getenv("NV_CAPTURE_STATUS");
    if (capture_status_path) {
        failure_fd = parse_channel_fd(getenv("NV_CAPTURE_FAILURE_FD"));
        fork_fd = parse_channel_fd(getenv("NV_CAPTURE_FORK_FD"));
        if (failure_fd < 0) report_failure("failure-channel");
        if (fork_fd < 0) report_failure("fork-channel");
    }
    if (pthread_atfork(prepare_fork, parent_fork, child_fork) != 0 &&
        capture_status_path)
        report_failure("fork-handler");
}

__attribute__((destructor)) static void finish_capture_out(void) {
    pid_t pid = getpid();
    pthread_mutex_lock(&lock);
    if (writer_pid != pid) {
        pthread_mutex_unlock(&lock);
        return;
    }
    if (out && (fflush(out) != 0 || ferror(out) || fsync(fileno(out)) != 0)) {
        capture_failed = 1;
        report_failure("transcript-flush");
    }
    completion_published = 1;
    if (publish_status("done", capture_failed ? 0 : 1) != 0) {
        capture_failed = 1;
        report_failure("writer-completion");
    }
    pthread_mutex_unlock(&lock);
}

static size_t safe_read(const void *p, void *dst, size_t n) {
    size_t done = 0;
    if (!p) return 0;
    while (done < n) {
        size_t step = 4096 - (((uintptr_t)p + done) & 4095);
        if (step > n - done) step = n - done;
        struct iovec l = {(char *)dst + done, step}, r = {(char *)p + done, step};
        if (process_vm_readv(getpid(), &l, 1, &r, 1, 0) != (ssize_t)step) break;
        done += step;
    }
    return done;
}

static void hex(const unsigned char *b, size_t n) {
    for (size_t i = 0; i < n; i++) fprintf(out, "%02x", b[i]);
}

static void json_str(const char *s) {
    for (const unsigned char *p = (const unsigned char *)s; *p; p++) {
        if (*p == '"' || *p == '\\') {
            fputc('\\', out);
            fputc(*p, out);
        } else if (*p < 0x20) {
            fprintf(out, "\\u%04x", *p);
        } else {
            fputc(*p, out);
        }
    }
}

int ioctl(int fd, unsigned long req, ...) {
    int saved_errno = errno;
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);

    pthread_once(&ioctl_once, resolve_real_ioctl);
    if (!real_ioctl) {
        errno = ENOSYS;
        return -1;
    }

    char link[64], dev[128];
    int nv = 0;
    if (fd >= 0) {
        snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
        ssize_t dn = readlink(link, dev, sizeof dev - 1);
        if (dn > 0) {
            dev[dn] = 0;
            nv = strncmp(dev, "/dev/nvidia", 11) == 0;
            if (!nv && getenv("NV_CAPTURE_DRM") && strncmp(dev, "/dev/dri/", 9) == 0)
                nv = 1;
        }
    }
    if (!nv) {
        errno = saved_errno;
        return real_ioctl(fd, req, arg);
    }

    ensure_writer();
    unsigned type = (req >> 8) & 0xff, nr = req & 0xff;
    size_t size = (req >> 16) & 0x3fff;
    int is_rm = type == 'F';
    int is_drm = type == 'd';
    int is_nvkms = type == 'm';
    size_t cap = (is_rm || is_drm || is_nvkms) ? size : 512;
    if (cap > 1024) cap = 1024;

    static __thread unsigned char top_in[1024], top_out[1024], pin[1 << 16], pout[1 << 16];
    size_t top_in_n = 0, plen = 0;
    uint64_t pptr = 0;
    if (out) {
        top_in_n = safe_read(arg, top_in, cap);
        if (is_rm && (nr == 0x2a || nr == 0x2b)) {
            uint32_t l = 0;
            if (nr == 0x2a && top_in_n >= 28) {
                memcpy(&pptr, top_in + 16, 8);
                memcpy(&l, top_in + 24, 4);
            } else if (nr == 0x2b && size >= 48 && top_in_n >= 36) {
                memcpy(&pptr, top_in + 16, 8);
                memcpy(&l, top_in + 32, 4);
            } else if (nr == 0x2b && size < 48 && top_in_n >= 28) {
                memcpy(&pptr, top_in + 16, 8);
                memcpy(&l, top_in + 24, 4);
            }
            if (pptr != 0) {
                plen = l > sizeof pin ? sizeof pin : l;
            }
        } else if (is_nvkms && nr == 0 && top_in_n >= 16) {
            uint32_t l = 0;
            memcpy(&l, top_in + 4, 4);
            memcpy(&pptr, top_in + 8, 8);
            if (pptr != 0)
                plen = l > sizeof pin ? sizeof pin : l;
        } else if (is_drm && (nr == 0x41 || nr == 0x49 || nr == 0x4d || nr == 0x54) && top_in_n >= 24) {
            uint64_t l = 0;
            memcpy(&pptr, top_in + 8, 8);
            memcpy(&l, top_in + 16, 8);
            if (pptr != 0)
                plen = l > sizeof pin ? sizeof pin : (size_t)l;
        }
    }
    size_t pin_n = plen ? safe_read((void *)(uintptr_t)pptr, pin, plen) : 0;

    errno = saved_errno;
    struct timespec ts0 = {0, 0}, ts1 = {0, 0};
    clock_gettime(CLOCK_MONOTONIC, &ts0);
    int rc = real_ioctl(fd, req, arg);
    int err = errno;
    clock_gettime(CLOCK_MONOTONIC, &ts1);
    long long dur_ns = (long long)(ts1.tv_sec - ts0.tv_sec) * 1000000000LL + (long long)(ts1.tv_nsec - ts0.tv_nsec);
    if (dur_ns < 0) dur_ns = 0;

    if (out) {
        size_t top_out_n = safe_read(arg, top_out, cap);
        size_t pout_n = plen ? safe_read((void *)(uintptr_t)pptr, pout, plen) : 0;
        pthread_mutex_lock(&lock);
        fprintf(out, "{\"seq\":%lu,\"tid\":%ld,\"dur_ns\":%lld,\"dev\":\"",
                seq++, (long)syscall(SYS_gettid), dur_ns);
        json_str(dev);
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
        if (fflush(out) != 0 || ferror(out)) {
            capture_failed = 1;
            report_failure("transcript-write");
        }
        if (completion_published) {
            capture_failed = 1;
            if (publish_status("done", 0) != 0) {
                capture_failed = 1;
                report_failure("writer-late-write");
            }
        }
        pthread_mutex_unlock(&lock);
    }
    errno = err;
    return rc;
}
