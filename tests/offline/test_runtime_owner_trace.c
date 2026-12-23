// Single-thread deterministic host schedule. No kernel headers or device access.
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>

#ifdef NDEBUG
#error "Worker trace requires active assertions"
#endif

struct task_struct { int result; unsigned puts; };
struct pm_state { bool suspended, resume_failed; };
struct nv_rs_pci { int id; };
struct nv_rs_gpu_owner {
    struct nv_rs_pci *pci;
    struct task_struct *runtime_task;
    struct pm_state *gpu;
    bool open_removing, aer_recovering;
    int runtime_starting;
    int key, runtime_error;
    bool runtime_parked, runtime_started, runtime_stopping, runtime_stop_req;
    bool runtime_lock;
    unsigned runtime_stopped, runtime_stop;
    int runtime_wq;
};

static struct task_struct *current;
static struct nv_rs_gpu_owner *active;
static char trace[64];
static size_t length;
static unsigned stop_wakes, stop_waits;

struct scenario {
    const char *name, *expected;
    int result;
    int injected_join, expected_error;
};
static const struct scenario *test;

void record(struct nv_rs_pci *pci, unsigned char tag)
{
    assert(pci == active->pci && length + 1 < sizeof(trace));
    trace[length++] = tag;
    trace[length] = 0;
}

#define completion_done(p) (*(p))
#define nv_rs_gpu_pm_is_suspended(gpu) ((gpu)->suspended)
#define nv_rs_gpu_pm_has_resume_failed(gpu) ((gpu)->resume_failed)
#define nv_rs_open_trace(tag) assert(active->runtime_stopped)
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_store_release(p, v) (*(p) = (v))
#define smp_load_acquire(p) (*(p))
#define atomic_read(p) (*(p))
#define dev_warn(...) ((void)0)
#define jiffies 1UL
#define time_before(a, b) ((a) < (b))
#define time_after_eq(a, b) ((a) >= (b))
#define msecs_to_jiffies(ms) (ms)
#define msleep(ms) assert(false)
#define wake_up(q) wake_runtime(q)
#define try_wait_for_completion(p) try_wait_completion(p)
#define wait_for_completion_timeout(p, ms) wait_completion_timeout((p), (ms))

static void check_stop_counts(unsigned expected)
{
    assert(stop_wakes == expected && stop_waits == expected && active->runtime_stop == expected);
}

static void wake_runtime(const int *wq)
{
    assert(wq == &active->runtime_wq && active->runtime_lock);
    assert(active->runtime_stopping && !active->runtime_started && active->runtime_stop_req);
    check_stop_counts(stop_wakes);
    ++stop_wakes;
}

static unsigned try_wait_completion(const unsigned *p)
{
    assert(p == &active->runtime_stopped && active->runtime_lock);
    return *p;
}

static unsigned wait_completion_timeout(const unsigned *p, unsigned long ms)
{
    unsigned done = try_wait_completion(p);
    assert(stop_wakes == stop_waits + 1 && active->runtime_stop == stop_wakes);
    assert(ms == (stop_waits ? 10000UL : 1UL));
    ++stop_waits;
    return ms && done;
}

static void mutex_lock(bool *held) { assert(!*held); *held = true; }
static void mutex_unlock(bool *held) { assert(*held); *held = false; }
static bool mutex_trylock(bool *held)
{
    if (*held)
        return false;
    mutex_lock(held);
    return true;
}

static void complete(unsigned *p)
{
    ++*p;
    assert(p == &active->runtime_stop && active->runtime_lock && *p == stop_wakes);
}

static void check_task_ref(const struct task_struct *task)
{
    assert(task == current && !task->puts && active->runtime_lock);
}

static int kthread_stop(struct task_struct *task)
{
    check_task_ref(task);
    assert(active->runtime_stopped);
    check_stop_counts(stop_wakes);
    record(active->pci, 'J');
    return test->injected_join ? test->injected_join : task->result;
}

static void put_task_struct(struct task_struct *task)
{
    check_task_ref(task);
    ++task->puts;
}

static int nv_rs_gpu_first_open(int *key)
{
    assert(key == &active->key && active->runtime_stopped);
    record(active->pci, 'O');
    return -ECANCELED;
}

#include "worker.inc"

static void check_reuse(struct nv_rs_gpu_owner *owner)
{
    owner->runtime_started = true;
    assert(open_gpu_locked(owner) == 0);
    // Between the two release stores in stop_impl, reuse would otherwise win.
    owner->runtime_stopping = true;
    assert(open_gpu_locked(owner) == -EBUSY);
    owner->runtime_stopping = false;
}

static void stop_worker(struct nv_rs_gpu_owner *owner)
{
    assert(!nv_rs_gpu_owner_runtime_stop_impl(owner, 1, false, NULL));
    check_stop_counts(1);
    assert(owner->runtime_stopping && owner->runtime_task == current);
    assert(open_gpu_locked(owner) == -EBUSY);
    mutex_lock(&owner->runtime_lock);
    assert(!nv_rs_gpu_owner_runtime_reclaim_locked(owner));
    mutex_unlock(&owner->runtime_lock);
}

static void join_worker(struct nv_rs_gpu_owner *owner, bool removal)
{
    check_stop_counts(1);
    assert(owner->runtime_stopping && owner->runtime_task == current && !current->puts);
    assert(!nv_rs_runtime_stop_pending(owner));
    assert(open_gpu_locked(owner) == -ECANCELED);
    if (removal) {
        int stop_err = 1;
        assert(nv_rs_gpu_owner_runtime_stop_impl(owner, 0, true, &stop_err));
        check_stop_counts(2);
        assert(stop_err == test->expected_error);
    } else {
        mutex_lock(&owner->runtime_lock);
        assert(nv_rs_gpu_owner_runtime_reclaim_locked(owner));
        mutex_unlock(&owner->runtime_lock);
        check_stop_counts(1);
    }
    assert(!owner->runtime_lock && !owner->runtime_task && !owner->runtime_stopping);
    assert(!owner->runtime_parked && current->puts == 1);
    assert(owner->runtime_error == test->expected_error);
}

static void run_scenario(struct pm_state *pm, struct nv_rs_pci *target, bool removal)
{
    struct task_struct worker = {0};
    struct nv_rs_gpu_owner owner = {
        .pci = target, .runtime_task = &worker, .gpu = pm,
        .runtime_error = 1, .runtime_parked = true,
    };
    active = &owner;
    current = &worker;
    length = stop_wakes = stop_waits = 0;
    assert(open_gpu_locked(active) == -EBUSY);
    check_reuse(&owner);
    stop_worker(&owner);

    // Model the worker reporting its result and retiring after the timeout.
    assert(owner.runtime_parked);
    worker.result = owner.runtime_error = test->result;
    owner.runtime_stopped = UINT_MAX;
    join_worker(&owner, removal);
    printf("%s  %s  worker=%d owner=%d join=%s\n", test->name, trace, worker.result,
           owner.runtime_error, removal ? "removal" : "reclaim");
    assert(strcmp(trace, test->expected) == 0);
    current = NULL;
    active = NULL;
}

int main(void)
{
    static const struct scenario cases[] = {
        {"bounded stop", "OJ", .result = 0},
        {"worker error precedes join error", "OJ",
         .result = -16, .injected_join = -4, .expected_error = -16},
        {"late join fails", "OJ", .injected_join = -4, .expected_error = -4},
    };
    struct pm_state pm = {0};
    struct nv_rs_pci target = {1};
    for (size_t i = 0; i < sizeof(cases) / sizeof(*cases); i++) {
        test = &cases[i];
        run_scenario(&pm, &target, false);
        run_scenario(&pm, &target, true);
    }
    return 0;
}
