"""Verbatim HSHUB request code of gpu_owner.c with a scripted runtime worker.

Single-threaded: each wait of a caller runs one scripted step of the runtime thread. Callers that
race for runtime_hshub_lock are covered by test_gpu_owner_hshub_race.py.
"""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from ._modeset_source import extract_function
else:
    from _modeset_source import extract_function

OWNER_C = Path(__file__).parents[2] / "kernel-open/nvidia/gpu_owner.c"


def owner_struct(source: str) -> str:
    """The owner struct and the runtime wait constants, verbatim."""
    start = source.index("enum nv_rs_worker_state {")
    return source[start:source.index("\n", source.index("#define NV_RS_RUNTIME_IDLE_POLL_NS", start))] + "\n"


PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef struct { int v; } atomic_t;
typedef struct { int held; } spinlock_t;
typedef struct { int unused; } wait_queue_head_t;
struct mutex { int held; };
struct completion { int done; };
struct work_struct { int unused; };
struct delayed_work { int unused; };
struct miscdevice { int unused; };
struct nv_rs_gpu_key { int unused; };
struct nv_rs_pci { int unused; };
struct task_struct { int unused; };
/*STRUCT*/
static struct nv_rs_gpu_owner owner;
static struct task_struct runtime_thread;
static struct nv_rs_pci pci;
#define current (&runtime_thread)
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_store_release(p, v) (*(p) = (v))
#define NSEC_PER_MSEC 1000000UL
#define TASK_IDLE 0
#define ns_to_ktime(ns) (ns)
#define NV_RS_WAIT_TIMEOUT(mod, exp, ...) (exp)
#define wait_event_idle_timeout(q, cond, t) ((void)(cond))
#define __wait_event_hrtimeout(q, cond, t, state) ((void)(cond))
static int atomic_read(atomic_t *p) { return p->v; }
static int atomic_cmpxchg(atomic_t *p, int old, int new_value)
{
    int was = p->v;
    if (was == old)
        p->v = new_value;
    return was;
}
static unsigned long msecs_to_jiffies(unsigned long ms) { return ms; }
static void spin_lock(spinlock_t *l) { assert(++l->held == 1); }
static void spin_unlock(spinlock_t *l) { assert(--l->held == 0); }
static void mutex_lock(struct mutex *m) { assert(++m->held == 1); }
static void mutex_unlock(struct mutex *m) { assert(--m->held == 0); }
static void wake_up(wait_queue_head_t *q) { (void)q; }
static struct nv_rs_gpu_owner *find_runtime_owner(struct nv_rs_pci *p) { (void)p; return &owner; }
static void reinit_completion(struct completion *c) { c->done = 0; }
static void complete(struct completion *c) { c->done++; }
/* One entry for each wait of a caller: what the thread does during it. */
static void (*script[8])(void);
static int waits;
/* The wait that ends as a timeout although the completion arrived at its end. */
static int expired_wait;
static unsigned long wait_for_completion_timeout(struct completion *c, unsigned long timeout)
{
    int n = waits++;
    /* A caller waits with runtime_hshub_lock held and runtime_gr_reset_spin released. */
    assert(n < 8 && owner.runtime_hshub_lock.held == 1 && !owner.runtime_gr_reset_spin.held);
    /* A completion that is left over ends the wait before the thread can act. */
    if (script[n] && !c->done)
        script[n]();
    if (n + 1 == expired_wait || !c->done)
        return 0;
    c->done--;
    return timeout;
}
static int nv_rs_pci_call_while_operational(struct nv_rs_pci *p, void (*f)(void *), void *ctx)
{
    (void)p;
    if (f)
        f(ctx);
    return 0;
}
static void nv_rs_runtime_publish_ready_cb(void *ctx) { (void)ctx; }
static void nv_rs_rm_api_lock(void) {}
static void nv_rs_rm_api_unlock(void) {}
static void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *p) { (void)p; }
static void nv_rs_pci_power_get_noresume(struct nv_rs_pci *p) { (void)p; }
void nv_rs_runtime_gr_reset_complete(struct nv_rs_pci *p, int rc);
void nv_rs_runtime_gr_reset_complete(struct nv_rs_pci *p, int rc) { (void)p; (void)rc; }
void nv_rs_runtime_hshub_complete(struct nv_rs_pci *pci, int rc);
"""

MAIN = r"""
#define CHECK(cond) do { if (!(cond)) { fprintf(stderr, "line %d: %s\n", __LINE__, #cond); return 1; } } while (0)

/* What the runtime thread has taken. Only cfg0 tells the requests apart. */
static u32 taken[4];
static int request_at(u32 cfg0, u64 seq)
{
    return nv_rs_runtime_request_hshub_update(&pci, cfg0, 0, 0, 0, seq);
}
/* A request that is built from a fresh snapshot. */
static int request(u32 cfg0) { return request_at(cfg0, nv_rs_runtime_hshub_seq(&pci)); }
static int event(void) { return nv_rs_runtime_park_wait(&pci); }
static void claim(void)
{
    assert(event() == 3);
    nv_rs_runtime_hshub_get_args(&pci, taken);
}
static void finish(void) { nv_rs_runtime_hshub_complete(&pci, 0); }
static void fail(void) { nv_rs_runtime_hshub_complete(&pci, -5); }
static void claim_and_finish(void) { claim(); finish(); }
static void claim_and_fail(void) { claim(); fail(); }
/* The thread finds only stale words and refuses them without taking them. */
static void refuse_stale(void) { assert(event() == 2); }
static void stop_thread(void)
{
    owner.runtime_stop_req = true;
    assert(event() == 0);
}

static void reset(void)
{
    owner = (struct nv_rs_gpu_owner){ .runtime_parked = true, .runtime_task = &runtime_thread };
    memset(script, 0, sizeof(script));
    memset(taken, 0, sizeof(taken));
    waits = expired_wait = 0;
}

static int run(const char *name)
{
    u64 seq;

    reset();
    if (!strcmp(name, "unclaimed")) {
        /* The thread is in a long tick for the whole wait: the words stay queued. */
        CHECK(request(1) == -ETIMEDOUT && waits == 1);
        /* Nothing completed, so the next words are fresh and replace the queued ones. */
        CHECK(request(2) == -ETIMEDOUT && waits == 2);
        claim();
        CHECK(taken[0] == 2);
        finish();
        CHECK(event() == 2);
        script[2] = claim_and_finish;
        CHECK(request(3) == 0 && taken[0] == 3);
    } else if (!strcmp(name, "claimed")) {
        /* The thread ends the request during the second wait; its rc is the result. */
        script[0] = claim;
        script[1] = fail;
        CHECK(request(1) == -5 && waits == 2);
    } else if (!strcmp(name, "stuck")) {
        script[0] = claim;
        CHECK(request(1) == -EINPROGRESS && waits == 2);
        /* The first request ends during the next one, whose words predate it: they are
         * refused, and the first request's result is not credited to the second. */
        script[2] = finish;
        script[3] = refuse_stale;
        CHECK(request(2) == -EAGAIN && waits == 4 && taken[0] == 1);
        script[4] = claim_and_fail;
        CHECK(request(3) == -5 && waits == 5 && taken[0] == 3);
    } else if (!strcmp(name, "completion_at_timeout")) {
        script[0] = claim_and_finish;
        expired_wait = 1;
        CHECK(request(1) == 0 && waits == 1);
        /* The completion that nobody took must not end the next wait. */
        script[1] = claim_and_finish;
        CHECK(request(2) == 0 && taken[0] == 2);
    } else if (!strcmp(name, "stale_snapshot")) {
        /* The words hold the routes of all peers, so an old copy must not be applied. */
        seq = nv_rs_runtime_hshub_seq(&pci);
        script[0] = claim_and_finish;
        CHECK(request(1) == 0);
        CHECK(request_at(2, seq) == -EAGAIN);
        CHECK(waits == 1 && event() == 2);
        /* -ENODEV permits a direct write, so it must not hide an old copy. */
        owner.runtime_stop_req = true;
        CHECK(request_at(2, seq) == -EAGAIN);
        CHECK(request(3) == -ENODEV && waits == 1);
    } else if (!strcmp(name, "stop_refuses")) {
        /* A stop refuses fresh queued words with -ENODEV. */
        CHECK(request(1) == -ETIMEDOUT);
        owner.runtime_stop_req = true;
        CHECK(event() == 0 && owner.runtime_hshub_rc == -ENODEV && !owner.runtime_hshub_claimed_seq);
        CHECK(owner.runtime_hshub_done_seq == owner.runtime_hshub_pending_seq);
        /* Words queued behind an update that completed since are refused with -EAGAIN. */
        reset();
        script[0] = claim;
        CHECK(request(1) == -EINPROGRESS);
        script[2] = finish;
        script[3] = stop_thread;
        CHECK(request(2) == -EAGAIN && waits == 4 && taken[0] == 1);
    } else {
        CHECK(!strcmp(name, "stop"));
        /* A stop does not hide a request that the thread still holds. */
        script[0] = claim;
        CHECK(request(1) == -EINPROGRESS && waits == 2);
        owner.runtime_stop_req = true;
        CHECK(request(2) == -EINPROGRESS);
        finish();
        CHECK(request(3) == -ENODEV && waits == 2);
        /* The thread stops and does not take the open request. */
        reset();
        owner.runtime_hshub_pending_seq = 1;
        owner.runtime_stop_req = true;
        CHECK(event() == 0 && !owner.runtime_hshub_claimed_seq && taken[0] == 0);
        CHECK(owner.runtime_hshub_done_seq == 1 && owner.runtime_hshub_rc == -ENODEV);
    }
    CHECK(!owner.runtime_gr_reset_spin.held && !owner.runtime_hshub_lock.held);
    return 0;
}

int main(int argc, char **argv)
{
    (void)argc;
    return run(argv[1]);
}
"""


class HshubRequestTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        source = OWNER_C.read_text(encoding="utf-8")
        signatures = (
            "static bool nv_rs_runtime_hshub_pending_stale(",
            "static bool nv_rs_runtime_hshub_claim(",
            "static void nv_rs_runtime_refuse_requests(",
            "int nv_rs_runtime_park_wait(",
            "void nv_rs_runtime_hshub_get_args(",
            "u64 nv_rs_runtime_hshub_seq(",
            "void nv_rs_runtime_hshub_complete(",
            "int nv_rs_runtime_request_hshub_update(",
        )
        functions = "\n".join(extract_function(source, s) for s in signatures)
        program = PRELUDE.replace("/*STRUCT*/", owner_struct(source)) + functions + "\n" + MAIN
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        src, cls.binary = os.path.join(tmp.name, "t.c"), os.path.join(tmp.name, "t")
        Path(src).write_text(program, encoding="utf-8")
        subprocess.run([os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", src, "-o", cls.binary], check=True)

    def run_case(self, case: str) -> None:
        done = subprocess.run([self.binary, case], capture_output=True, text=True, timeout=10)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_unclaimed_words_stay_queued_and_the_newest_win(self):
        self.run_case("unclaimed")

    def test_a_claimed_request_returns_its_own_result(self):
        self.run_case("claimed")

    def test_a_late_completion_is_not_credited_to_the_next_request(self):
        self.run_case("stuck")

    def test_a_completion_at_the_timeout_is_the_result(self):
        self.run_case("completion_at_timeout")

    def test_an_old_snapshot_is_refused(self):
        self.run_case("stale_snapshot")

    def test_a_stop_refuses_queued_words(self):
        self.run_case("stop_refuses")

    def test_a_stop_takes_nothing_and_hides_nothing(self):
        self.run_case("stop")


if __name__ == "__main__":
    unittest.main()
