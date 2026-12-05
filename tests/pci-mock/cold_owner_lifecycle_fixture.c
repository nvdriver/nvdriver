// SPDX-License-Identifier: MIT
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <pthread.h>
#include <stdio.h>
#include <time.h>
#include "../../kernel-open/nvidia/cold_owner_lifecycle.h"
#include "../../kernel-open/nvidia/terminal_owner_retry.h"

static unsigned int queue_init_calls;
static unsigned int queue_destroy_calls;
static unsigned int driver_register_calls;
static unsigned int driver_unregister_calls;
static unsigned int pending_owners;
static bool stale_generation;
static pthread_mutex_t pending_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t pending_changed;
static unsigned int async_failures;
static int queue_init_result;
static int driver_register_result;

static int queue_init(void)
{
    queue_init_calls++;
    return queue_init_result;
}
static void queue_destroy(void)
{
    struct timespec deadline;

    assert(clock_gettime(CLOCK_MONOTONIC, &deadline) == 0);
    deadline.tv_sec += 15;
    assert(pthread_mutex_lock(&pending_lock) == 0);
    while (pending_owners)
        assert(pthread_cond_timedwait(&pending_changed, &pending_lock,
                                     &deadline) == 0);
    assert(pthread_mutex_unlock(&pending_lock) == 0);
    assert(pending_owners == 0);
    queue_destroy_calls++;
}
static int driver_register(void)
{
    driver_register_calls++;
    return driver_register_result;
}
static void driver_unregister(void)
{
    driver_unregister_calls++;
    if (pending_owners && stale_generation) {
        /* Model production terminal reconciliation of the same retained owner
         * before queue_destroy waits for its final release. */
        stale_generation = false;
        pending_owners--;
    }
}

static const struct nv_rs_cold_owner_lifecycle_ops ops = {
    queue_init, queue_destroy, driver_register, driver_unregister,
};

static void reset(void)
{
    queue_init_calls = queue_destroy_calls = 0;
    driver_register_calls = driver_unregister_calls = 0;
    queue_init_result = driver_register_result = 0;
    pending_owners = 0;
    stale_generation = false;
    async_failures = 0;
}

static void *persistent_conflict_worker(void *unused)
{
    unsigned int failures = 0;

    (void)unused;
    while (nv_rs_terminal_retire_retry(&failures))
        ;
    assert(pthread_mutex_lock(&pending_lock) == 0);
    async_failures = failures;
    pending_owners--;
    assert(pthread_cond_signal(&pending_changed) == 0);
    assert(pthread_mutex_unlock(&pending_lock) == 0);
    return NULL;
}

int main(void)
{
    pthread_condattr_t attr;

    assert(pthread_condattr_init(&attr) == 0);
    assert(pthread_condattr_setclock(&attr, CLOCK_MONOTONIC) == 0);
    assert(pthread_cond_init(&pending_changed, &attr) == 0);
    assert(pthread_condattr_destroy(&attr) == 0);

    reset();
    queue_init_result = -ENOMEM;
    assert(nv_rs_cold_owner_register(&ops) == -ENOMEM);
    assert(queue_init_calls == 1 && driver_register_calls == 0);
    assert(queue_destroy_calls == 0 && driver_unregister_calls == 0);

    reset();
    driver_register_result = -ENODEV;
    assert(nv_rs_cold_owner_register(&ops) == -ENODEV);
    assert(queue_init_calls == 1 && driver_register_calls == 1);
    assert(queue_destroy_calls == 1 && driver_unregister_calls == 0);

    reset();
    assert(nv_rs_cold_owner_register(&ops) == 0);
    assert(queue_init_calls == 1 && driver_register_calls == 1);
    assert(queue_destroy_calls == 0 && driver_unregister_calls == 0);
    nv_rs_cold_owner_unregister(&ops);
    assert(driver_unregister_calls == 1 && queue_destroy_calls == 1);

    reset();
    assert(nv_rs_cold_owner_register(&ops) == 0);
    pending_owners = 1;
    stale_generation = true;
    nv_rs_cold_owner_unregister(&ops);
    assert(driver_unregister_calls == 1);
    assert(pending_owners == 0 && !stale_generation);
    assert(queue_destroy_calls == 1);

    reset();
    {
        pthread_t worker;

        pending_owners = 1;
        assert(pthread_create(&worker, NULL, persistent_conflict_worker, NULL) == 0);
        queue_destroy();
        assert(pthread_join(worker, NULL) == 0);
    }
    assert(queue_destroy_calls == 1 && pending_owners == 0);
    assert(async_failures == NV_RS_TERMINAL_RETIRE_MAX_FAILURES);

    assert(pthread_cond_destroy(&pending_changed) == 0);
    puts("cold owner lifecycle: 24 checks passed");
    return 0;
}
