// LD_PRELOAD shim: records every ioctl a userspace process sends to /dev/nvidia* as JSON lines.
// It only reads the caller's memory (before and after the real ioctl); it changes nothing.
//
//   gcc -shared -fPIC -O1 -o nv_ioctl_capture.so nv_ioctl_capture.c -ldl
//   NV_CAPTURE_OUT=/path/capture.jsonl LD_PRELOAD=./nv_ioctl_capture.so <workload>
//
// Per record: seq, tid, dev, request, nr, rc, errno, "in" (top-level struct before), "out" (after),
// and for RM_CONTROL (0x2a) / RM_ALLOC (0x2b) the nested parameter buffer "pin"/"pout".
// Nested pointers inside a parameter buffer are not followed. UVM requests carry no size in the
// request number, so up to 512 readable bytes are dumped; so is an RM_ALLOC whose paramsSize is 0
// (R620 clients leave it 0 and RM sizes the params by class), with bytes past the class's params.
// In NV_CAPTURE_OUT "%p" becomes the process id and "%c" its name, and a forked child opens its own
// file, so one setting can cover a whole desktop session.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

static FILE *out, *inherited_out;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_once_t ioctl_once = PTHREAD_ONCE_INIT;
static pthread_once_t out_once = PTHREAD_ONCE_INIT;
static unsigned long seq;
static int (*real_ioctl)(int, unsigned long, ...);

static void resolve_real_ioctl(void) {
    real_ioctl = dlsym(RTLD_NEXT, "ioctl");
}

static void flush_before_fork(void) {
    pthread_mutex_lock(&lock);
    if (out) fflush(out);
}

static void unlock_after_fork(void) {
    pthread_mutex_unlock(&lock);
}

static void reset_after_fork(void) {
    // Closed by open_capture_out, outside the fork handler; flush_before_fork left it empty.
    if (out) inherited_out = out;
    out = NULL;
    seq = 0;
    out_once = (pthread_once_t)PTHREAD_ONCE_INIT;
    pthread_mutex_unlock(&lock);
}

__attribute__((constructor)) static void register_fork_handlers(void) {
    pthread_atfork(flush_before_fork, unlock_after_fork, reset_after_fork);
}

static void open_capture_out_locked(void) {
    if (inherited_out) {
        fclose(inherited_out);
        inherited_out = NULL;
    }
    const char *path = getenv("NV_CAPTURE_OUT");
    char name[4096], comm[32] = "unknown";
    if (path && strchr(path, '%')) {
        FILE *c = fopen("/proc/self/comm", "r");
        if (c) {
            if (fgets(comm, sizeof comm, c)) comm[strcspn(comm, "\n/")] = 0;
            fclose(c);
        }
        size_t n = 0;
        for (const char *s = path; *s; s++) {
            int w;
            if (s[0] == '%' && (s[1] == 'p' || s[1] == 'c')) {
                w = s[1] == 'p' ? snprintf(name + n, sizeof name - n, "%d", (int)getpid())
                                : snprintf(name + n, sizeof name - n, "%s", comm);
                s++;
            } else {
                w = snprintf(name + n, sizeof name - n, "%c", *s);
            }
            if (w < 0 || (size_t)w >= sizeof name - n) {
                // Opening the truncated prefix would append to some other file.
                fprintf(stderr, "nv_ioctl_capture: NV_CAPTURE_OUT expands past %zu bytes; not capturing\n",
                        sizeof name - 1);
                return;
            }
            n += (size_t)w;
        }
        name[n] = 0;
        path = name;
    }
    // "e": close-on-exec, so a lock held across exec is released with the descriptor.
    out = fopen(path ? path : "/dev/stderr", "ae");
    if (out) setvbuf(out, NULL, _IOFBF, 1 << 16);
}

// Under lock so a fork from another thread sees inherited_out and out either before or after.
static void open_capture_out(void) {
    pthread_mutex_lock(&lock);
    open_capture_out_locked();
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

    pthread_once(&out_once, open_capture_out);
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
            if (nr == 0x2b && l == 0)
                l = 512;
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
        // Processes appending to one literal NV_CAPTURE_OUT: a record over the stdio buffer is
        // several write()s, so exclude the others across the whole record.
        int locked;
        while ((locked = flock(fileno(out), LOCK_EX)) < 0 && errno == EINTR)
            ;
        static int warned;
        if (locked < 0 && !warned) {
            // shortcut: an fs without flock still gets the records; fine with a "%p" per-process file
            warned = 1;
            fprintf(stderr, "nv_ioctl_capture: cannot lock the capture file (%s); records from other processes may interleave\n",
                    strerror(errno));
        }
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
        fflush(out);
        if (locked == 0) flock(fileno(out), LOCK_UN);
        pthread_mutex_unlock(&lock);
    }
    errno = err;
    return rc;
}
