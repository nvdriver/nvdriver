#include <liburing.h>
#include <unistd.h>

int __real_io_uring_queue_init(unsigned entries, struct io_uring *ring, unsigned flags);
int __real_io_uring_submit_and_wait(struct io_uring *ring, unsigned wait_nr);

int __wrap_io_uring_queue_init(unsigned entries, struct io_uring *ring, unsigned flags)
{
    static const char marker[] = "fixture: ring setup\n";
    write(STDERR_FILENO, marker, sizeof marker - 1);
    return __real_io_uring_queue_init(entries, ring, flags);
}

int __wrap_io_uring_submit_and_wait(struct io_uring *ring, unsigned wait_nr)
{
    static const char marker[] = "fixture: ring submit\n";
    write(STDERR_FILENO, marker, sizeof marker - 1);
    return __real_io_uring_submit_and_wait(ring, wait_nr);
}
