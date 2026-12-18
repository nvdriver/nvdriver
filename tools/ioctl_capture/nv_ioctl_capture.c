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
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

static int out_fd = -1;
static int out_owned;
static dev_t out_fd_device;
static ino_t out_fd_inode;
static int out_fd_flags;
static const char *capture_status_path;
static const char *capture_out_path;
static const char *capture_run_id;
static char instance_id[17];
static char exec_pending_instances[1024];
static size_t outstanding_ioctls;
static int writer_registration_failed;
static int failure_fd = -1;
static int fork_fd = -1;
static pid_t output_pid;
static pid_t writer_pid;
static int capture_failed;
static int completion_published;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_once_t ioctl_once = PTHREAD_ONCE_INIT;
static pthread_once_t fork_once = PTHREAD_ONCE_INIT;
static unsigned long seq;
static unsigned long admission_counter;
static __thread int fork_cancel_state;
struct outstanding_call {
    char path[PATH_MAX];
    pid_t owner_pid;
};
static int (*real_ioctl)(int, unsigned long, ...);
static pid_t (*real_fork)(void);

static void resolve_real_ioctl(void) {
    real_ioctl = dlsym(RTLD_NEXT, "ioctl");
}

static void resolve_real_fork(void) {
    real_fork = dlsym(RTLD_NEXT, "fork");
}

static int write_all_fd_raw(int fd, const char *buffer, size_t length) {
    size_t written = 0;
    while (written < length) {
        ssize_t count = write(fd, buffer + written, length - written);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return -1;
        written += (size_t)count;
    }
    return 0;
}

static int write_all_fd(int fd, const char *buffer, size_t length) {
    sigset_t blocked_signal;
    sigset_t old_mask;
    sigemptyset(&blocked_signal);
    sigaddset(&blocked_signal, SIGXFSZ);
    if (pthread_sigmask(SIG_BLOCK, &blocked_signal, &old_mask) != 0)
        return write_all_fd_raw(fd, buffer, length);
    int result = write_all_fd_raw(fd, buffer, length);
    /* Restoring the caller's mask also preserves any SIGXFSZ that was pending
     * before the capture-owned write or became pending during it. */
    (void)pthread_sigmask(SIG_SETMASK, &old_mask, NULL);
    return result;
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

static void report_fork_event(const char *kind, const char *role, long pid) {
    if (fork_fd < 0) {
        report_failure("fork-channel");
        return;
    }
    char line[96];
    size_t offset = 0;
    offset = append_text(line, sizeof line, offset, "fork ");
    offset = append_text(line, sizeof line, offset, kind);
    if (role[0]) {
        offset = append_text(line, sizeof line, offset, " ");
        offset = append_text(line, sizeof line, offset, role);
    }
    offset = append_text(line, sizeof line, offset, "=");
    offset = append_pid(line, sizeof line, offset, pid);
    if (offset < sizeof line) line[offset++] = '\n';
    if (write_all_fd(fork_fd, line, offset) != 0)
        report_failure("fork-record");
}

static void report_fork(void) {
    report_fork_event("pid", "", (long)getpid());
}

static int status_directory(char output[PATH_MAX]) {
    if (!capture_status_path) return -1;
    const char *separator = strrchr(capture_status_path, '/');
    if (!separator || separator == capture_status_path) return -1;
    size_t length = (size_t)(separator - capture_status_path);
    if (length >= PATH_MAX) return -1;
    memcpy(output, capture_status_path, length);
    output[length] = 0;
    return 0;
}

static int create_outstanding_marker(struct outstanding_call *call) {
    char directory[PATH_MAX];
    if (status_directory(directory) != 0) return -1;
    unsigned long counter = __sync_add_and_fetch(&admission_counter, 1);
    call->owner_pid = getpid();
    int length = snprintf(
        call->path,
        PATH_MAX,
        "%s/.outstanding.%ld.%ld.%lu",
        directory,
        (long)getpid(),
        (long)syscall(SYS_gettid),
        counter
    );
    if (length < 0 || length >= PATH_MAX) {
        call->path[0] = 0;
        return -1;
    }
    int fd = open(
        call->path,
        O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC,
        0600
    );
    if (fd < 0) {
        call->path[0] = 0;
        return -1;
    }
    int close_result = close(fd);
    if (close_result != 0) {
        unlink(call->path);
        call->path[0] = 0;
        return -1;
    }
    return 0;
}

static void remove_outstanding_marker(struct outstanding_call *call) {
    if (call->path[0]) {
        if (call->owner_pid == getpid()
            && unlink(call->path) != 0 && errno != ENOENT)
            report_failure("outstanding-marker-cleanup");
        call->path[0] = 0;
    }
}

static int has_outstanding_markers(pid_t pid) {
    char directory[PATH_MAX];
    if (status_directory(directory) != 0) return 0;
    DIR *stream = opendir(directory);
    if (!stream) return -1;
    char prefix[64];
    int prefix_length = snprintf(prefix, sizeof prefix, ".outstanding.%ld.", (long)pid);
    int found = 0;
    struct dirent *entry;
    while (prefix_length > 0 && (entry = readdir(stream)) != NULL) {
        if (strncmp(entry->d_name, prefix, (size_t)prefix_length) == 0) {
            found = 1;
            break;
        }
    }
    closedir(stream);
    return found;
}

pid_t fork(void) {
    pthread_once(&fork_once, resolve_real_fork);
    if (!real_fork) {
        errno = ENOSYS;
        return -1;
    }
    pid_t result = real_fork();
    if (result < 0 && capture_status_path) {
        int saved_errno = errno;
        report_fork_event("failed", "parent", (long)getpid());
        errno = saved_errno;
    }
    return result;
}

static int make_instance_id(char output[17]) {
    unsigned char random_bytes[8];
    size_t generated = 0;
    while (generated < sizeof random_bytes) {
        ssize_t count = getrandom(random_bytes + generated,
                                  sizeof random_bytes - generated, 0);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return -1;
        generated += (size_t)count;
    }
    static const char digits[] = "0123456789abcdef";
    for (size_t index = 0; index < sizeof random_bytes; index++) {
        output[index * 2] = digits[random_bytes[index] >> 4];
        output[index * 2 + 1] = digits[random_bytes[index] & 0x0f];
    }
    output[16] = 0;
    return 0;
}

static int pending_contains(const char *list, const char *instance) {
    size_t instance_length = strlen(instance);
    const char *cursor = list;
    while (*cursor) {
        const char *end = strchr(cursor, ',');
        size_t length = end ? (size_t)(end - cursor) : strlen(cursor);
        if (length == instance_length && memcmp(cursor, instance, length) == 0)
            return 1;
        if (!end) break;
        cursor = end + 1;
    }
    return 0;
}

static int append_pending_instance(const char *instance) {
    char current[1024];
    current[0] = 0;
    const char *environment = getenv("NV_CAPTURE_PENDING");
    if (environment) {
        const char *separator = strchr(environment, ':');
        if (separator) {
            char owner[32];
            size_t owner_length = (size_t)(separator - environment);
            if (owner_length < sizeof owner) {
                memcpy(owner, environment, owner_length);
                owner[owner_length] = 0;
                if (strtol(owner, NULL, 10) == (long)getpid()) {
                    const char *instances = separator + 1;
                    if (strlen(instances) >= sizeof current) return -1;
                    memcpy(current, instances, strlen(instances) + 1);
                }
            }
        }
    }
    if (pending_contains(current, instance)) return 0;
    size_t current_length = strlen(current);
    size_t instance_length = strlen(instance);
    if (current_length) {
        if (current_length + 1 >= sizeof current) return -1;
        current[current_length++] = ',';
    }
    if (current_length + instance_length >= sizeof current) return -1;
    memcpy(current + current_length, instance, instance_length + 1);
    char value[1100];
    int length = snprintf(value, sizeof value, "%ld:%s", (long)getpid(), current);
    if (length < 0 || length >= (int)sizeof value) return -1;
    return setenv("NV_CAPTURE_PENDING", value, 1);
}

static int publish_status(const char *kind, int complete, const char *instance) {
    if (!capture_status_path) return 0;
    char final_path[PATH_MAX], temporary_path[PATH_MAX], line[96];
    long pid = (long)getpid();
    int final_length = snprintf(final_path, sizeof final_path, "%s.%s.%ld.%s",
                                capture_status_path, kind, pid, instance);
    int temporary_length = snprintf(temporary_path, sizeof temporary_path,
                                   "%s.tmp.%s.%ld.%s",
                                   capture_status_path, kind, pid, instance);
    if (final_length < 0 || final_length >= (int)sizeof final_path ||
        temporary_length < 0 || temporary_length >= (int)sizeof temporary_path)
        return -1;
    int length;
    if (strcmp(kind, "started") == 0)
        length = snprintf(line, sizeof line, "started pid=%ld instance=%s\n",
                          pid, instance);
    else
        length = snprintf(line, sizeof line, "complete=%d pid=%ld instance=%s\n",
                          complete, pid, instance);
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
    if (write_all_fd(fd, line, (size_t)length) != 0) {
        close(fd);
        unlink(temporary_path);
        return -1;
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

static int output_fd_owned(void) {
    if (!out_owned || out_fd < 0) return 0;
    struct stat metadata;
    int flags = fcntl(out_fd, F_GETFL);
    if (fstat(out_fd, &metadata) != 0 || flags < 0) return 0;
    return metadata.st_dev == out_fd_device &&
           metadata.st_ino == out_fd_inode &&
           flags == out_fd_flags;
}

static void close_owned_output_fd(void) {
    if (!out_owned || out_fd < 0 || !output_fd_owned()) return;
    close(out_fd);
}

static int adopt_output_fd(int fd) {
    struct stat metadata;
    int flags = fcntl(fd, F_GETFL);
    if (fstat(fd, &metadata) != 0 || flags < 0) return -1;
    out_fd = fd;
    out_owned = 1;
    out_fd_device = metadata.st_dev;
    out_fd_inode = metadata.st_ino;
    out_fd_flags = flags;
    return 0;
}

static void open_capture_out_locked(void) {
    const char *path = capture_status_path ? capture_out_path : getenv("NV_CAPTURE_OUT");
    output_pid = getpid();
    writer_pid = 0;
    completion_published = 0;
    capture_failed = 0;
    out_fd = -1;
    out_owned = 0;
    if (path && *path) {
        int fd = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
        if (fd >= 0) {
            if (adopt_output_fd(fd) != 0) {
                close(fd);
                capture_failed = 1;
                report_failure("transcript-metadata");
            }
        } else {
            capture_failed = 1;
            report_failure("transcript-open");
        }
    } else if (!capture_status_path) {
        int fd = open("/dev/stderr", O_WRONLY | O_APPEND | O_CLOEXEC);
        if (fd < 0) {
            capture_failed = 1;
            report_failure("transcript-stderr-open");
        } else if (adopt_output_fd(fd) != 0) {
            close(fd);
            capture_failed = 1;
            report_failure("transcript-stderr-metadata");
        }
    } else {
        capture_failed = 1;
        report_failure("transcript-path");
    }
}

static int ensure_writer(struct outstanding_call *call) {
    pid_t pid = getpid();
    int ready = 0;
    int old_cancel_state;
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
    pthread_mutex_lock(&lock);
    if (output_pid != pid) {
        close_owned_output_fd();
        open_capture_out_locked();
    }
    if (writer_pid != pid) {
        writer_registration_failed = 0;
        instance_id[0] = 0;
        if (capture_status_path) {
            if (make_instance_id(instance_id) != 0) {
                capture_failed = 1;
                report_failure("writer-instance");
                pthread_mutex_unlock(&lock);
                pthread_setcancelstate(old_cancel_state, NULL);
                return -1;
            }
        }
        writer_pid = pid;
        if (capture_status_path) {
            if (publish_status("started", 0, instance_id) != 0) {
                capture_failed = 1;
                writer_registration_failed = 1;
                report_failure("writer-registration");
            } else if (append_pending_instance(instance_id) != 0) {
                capture_failed = 1;
                report_failure("writer-instance-environment");
            }
        }
    }
    if (completion_published) {
        capture_failed = 1;
        if (publish_status("done", 0, instance_id) != 0)
            report_failure("writer-late-admission");
    }
    ready = writer_pid == pid && output_fd_owned() && !writer_registration_failed;
    if (ready) {
        outstanding_ioctls++;
        if (capture_status_path && create_outstanding_marker(call) != 0) {
            outstanding_ioctls--;
            ready = 0;
            capture_failed = 1;
            report_failure("outstanding-marker-create");
        }
    }
    pthread_mutex_unlock(&lock);
    pthread_setcancelstate(old_cancel_state, NULL);
    return ready ? 0 : -1;
}

static void prepare_fork(void) {
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &fork_cancel_state);
    pthread_mutex_lock(&lock);
    if (capture_status_path)
        report_fork_event("pending", "parent", (long)getpid());
}

static void parent_fork(void) {
    if (capture_status_path)
        report_fork_event("complete", "parent", (long)getpid());
    pthread_mutex_unlock(&lock);
    pthread_setcancelstate(fork_cancel_state, NULL);
}

static void child_fork(void) {
    pthread_mutex_unlock(&lock);
    if (!capture_status_path && output_fd_owned()) {
        /* A standalone fork keeps the parent's selected transcript identity even
         * if the child later changes directory. */
        output_pid = getpid();
        writer_pid = getpid();
    } else {
        close_owned_output_fd();
        out_fd = -1;
        out_owned = 0;
        output_pid = 0;
        writer_pid = 0;
    }
    writer_registration_failed = 0;
    instance_id[0] = 0;
    exec_pending_instances[0] = 0;
    outstanding_ioctls = 0;
    capture_failed = 0;
    completion_published = 0;
    ioctl_once = (pthread_once_t)PTHREAD_ONCE_INIT;
    real_ioctl = NULL;
    if (capture_status_path) report_fork();
    pthread_setcancelstate(fork_cancel_state, NULL);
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
    capture_out_path = getenv("NV_CAPTURE_OUT");
    capture_run_id = getenv("NV_CAPTURE_RUN_ID");
    exec_pending_instances[0] = 0;
    if (capture_status_path) {
        failure_fd = parse_channel_fd(getenv("NV_CAPTURE_FAILURE_FD"));
        fork_fd = parse_channel_fd(getenv("NV_CAPTURE_FORK_FD"));
        if (failure_fd < 0) report_failure("failure-channel");
        if (fork_fd < 0) report_failure("fork-channel");
        const char *pending = getenv("NV_CAPTURE_PENDING");
        if (pending) {
            const char *separator = strchr(pending, ':');
            if (separator) {
                char owner[32];
                size_t owner_length = (size_t)(separator - pending);
                if (owner_length < sizeof owner) {
                    memcpy(owner, pending, owner_length);
                    owner[owner_length] = 0;
                    if (strtol(owner, NULL, 10) == (long)getpid()) {
                        const char *instances = separator + 1;
                        if (strlen(instances) >= sizeof exec_pending_instances) {
                            report_failure("pending-instance-environment");
                        } else {
                            memcpy(exec_pending_instances, instances, strlen(instances) + 1);
                        }
                    }
                }
            }
        }
    }
    if (pthread_atfork(prepare_fork, parent_fork, child_fork) != 0 &&
        capture_status_path)
        report_failure("fork-handler");
}

__attribute__((destructor)) static void finish_capture_out(void) {
    pid_t pid = getpid();
    int old_cancel_state;
    pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
    pthread_mutex_lock(&lock);
    if (outstanding_ioctls) {
        capture_failed = 1;
        report_failure("outstanding-ioctls");
    }
    int marker_state = has_outstanding_markers(pid);
    if (marker_state != 0) {
        capture_failed = 1;
        report_failure("outstanding-ioctl-marker");
    }
    if (writer_pid == pid) {
        if (out_owned && !output_fd_owned()) {
            capture_failed = 1;
            report_failure("transcript-descriptor");
        } else if (capture_status_path && out_owned && fsync(out_fd) != 0) {
            capture_failed = 1;
            report_failure("transcript-flush");
        }
        completion_published = 1;
        if (publish_status("done", capture_failed ? 0 : 1, instance_id) != 0) {
            capture_failed = 1;
            report_failure("writer-completion");
        }
    }
    if (exec_pending_instances[0]) {
        char pending_copy[sizeof exec_pending_instances];
        memcpy(pending_copy, exec_pending_instances, sizeof pending_copy);
        char *cursor = pending_copy;
        while (cursor && *cursor) {
            char *separator = strchr(cursor, ',');
            if (separator) *separator = 0;
            if (*cursor &&
                publish_status("done", capture_failed ? 0 : 1, cursor) != 0) {
                capture_failed = 1;
                report_failure("writer-completion");
            }
            cursor = separator ? separator + 1 : NULL;
        }
    }
    pthread_mutex_unlock(&lock);
    pthread_setcancelstate(old_cancel_state, NULL);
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

struct capture_buffer {
    char *data;
    size_t length;
    size_t capacity;
};

static void buffer_free(struct capture_buffer *buffer) {
    free(buffer->data);
    buffer->data = NULL;
    buffer->length = 0;
    buffer->capacity = 0;
}

static int buffer_reserve(struct capture_buffer *buffer, size_t additional) {
    if (additional > SIZE_MAX - buffer->length - 1) return -1;
    size_t required = buffer->length + additional + 1;
    if (required <= buffer->capacity) return 0;
    size_t capacity = buffer->capacity ? buffer->capacity : 4096;
    while (capacity < required) {
        if (capacity > SIZE_MAX / 2) {
            capacity = required;
            break;
        }
        capacity *= 2;
    }
    char *data = realloc(buffer->data, capacity);
    if (!data) return -1;
    buffer->data = data;
    buffer->capacity = capacity;
    return 0;
}

static int buffer_append_bytes(struct capture_buffer *buffer,
                               const char *data, size_t length) {
    if (buffer_reserve(buffer, length) != 0) return -1;
    memcpy(buffer->data + buffer->length, data, length);
    buffer->length += length;
    buffer->data[buffer->length] = 0;
    return 0;
}

static int buffer_append_text(struct capture_buffer *buffer, const char *text) {
    return buffer_append_bytes(buffer, text, strlen(text));
}

static int buffer_append_format(struct capture_buffer *buffer, const char *format, ...) {
    va_list args;
    va_start(args, format);
    va_list copy;
    va_copy(copy, args);
    int needed = vsnprintf(NULL, 0, format, copy);
    va_end(copy);
    if (needed < 0) {
        va_end(args);
        return -1;
    }
    if (buffer_reserve(buffer, (size_t)needed) != 0) {
        va_end(args);
        return -1;
    }
    int written = vsnprintf(buffer->data + buffer->length,
                            buffer->capacity - buffer->length, format, args);
    va_end(args);
    if (written != needed) return -1;
    buffer->length += (size_t)written;
    return 0;
}

static int buffer_append_hex(struct capture_buffer *buffer,
                             const unsigned char *data, size_t length) {
    static const char digits[] = "0123456789abcdef";
    if (buffer_reserve(buffer, length * 2) != 0) return -1;
    for (size_t index = 0; index < length; index++) {
        buffer->data[buffer->length++] = digits[data[index] >> 4];
        buffer->data[buffer->length++] = digits[data[index] & 0x0f];
    }
    buffer->data[buffer->length] = 0;
    return 0;
}

static int buffer_append_json_string(struct capture_buffer *buffer, const char *text) {
    if (buffer_append_text(buffer, "\"") != 0) return -1;
    for (const unsigned char *cursor = (const unsigned char *)text; *cursor; cursor++) {
        if (*cursor == '"' || *cursor == '\\') {
            if (buffer_append_text(buffer, "\\") != 0 ||
                buffer_append_bytes(buffer, (const char *)cursor, 1) != 0)
                return -1;
        } else if (*cursor < 0x20) {
            if (buffer_append_format(buffer, "\\u%04x", *cursor) != 0) return -1;
        } else if (buffer_append_bytes(buffer, (const char *)cursor, 1) != 0) {
            return -1;
        }
    }
    return buffer_append_text(buffer, "\"");
}

int ioctl(int fd, unsigned long req, ...) {
    int saved_errno = errno;
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    struct outstanding_call outstanding = {0};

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

    int writer_ready = ensure_writer(&outstanding);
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
    if (writer_ready == 0) {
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

    if (writer_ready == 0) {
        size_t top_out_n = safe_read(arg, top_out, cap);
        size_t pout_n = plen ? safe_read((void *)(uintptr_t)pptr, pout, plen) : 0;
        int old_cancel_state;
        pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel_state);
        pthread_mutex_lock(&lock);
        struct capture_buffer record = {0};
        int build_failed =
            buffer_append_format(
                &record,
                "{\"run\":\"%s\",\"seq\":%lu,\"tid\":%ld,\"dur_ns\":%lld,\"dev\":",
                capture_run_id ? capture_run_id : "",
                seq++,
                (long)syscall(SYS_gettid),
                dur_ns
            ) != 0 ||
            buffer_append_json_string(&record, dev) != 0 ||
            buffer_append_format(&record, ",\"request\":\"0x%lx\",\"nr\":\"0x%x\",\"rc\":%d,\"errno\":%d,\"in\":\"",
                                 req, nr, rc, rc < 0 ? err : 0) != 0 ||
            buffer_append_hex(&record, top_in, top_in_n) != 0 ||
            buffer_append_text(&record, "\",\"out\":\"") != 0 ||
            buffer_append_hex(&record, top_out, top_out_n) != 0 ||
            buffer_append_text(&record, "\"") != 0;
        if (!build_failed && plen) {
            build_failed =
                buffer_append_text(&record, ",\"pin\":\"") != 0 ||
                buffer_append_hex(&record, pin, pin_n) != 0 ||
                buffer_append_text(&record, "\",\"pout\":\"") != 0 ||
                buffer_append_hex(&record, pout, pout_n) != 0 ||
                buffer_append_text(&record, "\"") != 0;
        }
        if (!build_failed) build_failed = buffer_append_text(&record, "}\n") != 0;
        if (build_failed) {
            capture_failed = 1;
            report_failure("transcript-buffer");
        } else if (!output_fd_owned()) {
            capture_failed = 1;
            report_failure("transcript-descriptor");
        } else if (write_all_fd(out_fd, record.data, record.length) != 0) {
            capture_failed = 1;
            report_failure("transcript-write");
        } else if (capture_status_path && fsync(out_fd) != 0) {
            capture_failed = 1;
            report_failure("transcript-writeback");
        }
        buffer_free(&record);
        remove_outstanding_marker(&outstanding);
        if (outstanding_ioctls) outstanding_ioctls--;
        if (completion_published) {
            capture_failed = 1;
            if (publish_status("done", 0, instance_id) != 0) {
                capture_failed = 1;
                report_failure("writer-late-write");
            }
        }
        pthread_mutex_unlock(&lock);
        pthread_setcancelstate(old_cancel_state, NULL);
    }
    errno = err;
    return rc;
}
