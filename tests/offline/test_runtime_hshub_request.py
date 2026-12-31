"""Verbatim HSHUB request code of gpu_owner.c with a scripted runtime worker."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

OWNER_C = Path(__file__).parents[2] / "kernel-open/nvidia/gpu_owner.c"


def function(signature: str) -> str:
    source = OWNER_C.read_text(encoding="utf-8")
    start = source.index("\n" + signature + "(") + 1
    return source[start:source.index("\n}", start) + 2] + "\n"


def restart() -> str:
    """The part of the runtime start that resets the HSHUB request."""
    body = function("int nv_rs_gpu_owner_runtime_start")
    start = body.index("spin_lock(&owner->runtime_hshub_spin);")
    end = "spin_unlock(&owner->runtime_hshub_spin);"
    body = body[start:body.index(end, start) + len(end)]
    return "static void restart_request(struct nv_rs_gpu_owner *owner)\n{\n    " + body + "\n}\n"


PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
typedef unsigned int u32;
typedef int atomic_t;
struct completion { int done; };
struct nv_rs_pci { int unused; };
struct nv_rs_gpu_owner {
    struct completion runtime_hshub_done, runtime_gr_reset_done;
    bool runtime_parked, runtime_stop_req, runtime_hshub_req, runtime_pm_parked;
    u32 runtime_hshub_cfg[4];
    u32 runtime_hshub_state, runtime_hshub_seq, runtime_hshub_token;
    int runtime_hshub_rc, runtime_wq, runtime_hshub_spin;
    atomic_t runtime_gr_reset_state;
    void *runtime_task;
};
static struct nv_rs_gpu_owner owner;
/* Not &owner: the driver code has a local of that name. */
static int runtime_thread;
static struct nv_rs_pci pci;
#define current ((void *)&runtime_thread)
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_store_release(p, v) (*(p) = (v))
#define atomic_read(p) (*(p))
#define msecs_to_jiffies(ms) (ms)
#define spin_lock(l) assert(++*(l) == 1)
#define spin_unlock(l) assert(--*(l) == 0)
#define wake_up(q) ((void)(q))
#define wait_event_idle_timeout(q, cond, t) ((void)(cond))
static int atomic_cmpxchg(atomic_t *p, int old, int new_value)
{
    int was = *p;
    if (was == old)
        *p = new_value;
    return was;
}
static struct nv_rs_gpu_owner *find_runtime_owner(struct nv_rs_pci *p) { (void)p; return &owner; }
static void reinit_completion(struct completion *c) { c->done = 0; }
static void complete(struct completion *c) { c->done++; }
/* One entry for each wait of a caller: what the thread does during it. */
static void (*script[4])(void);
static int waits;
/* The wait that ends as a timeout although the completion arrived at its end. */
static int expired_wait;
static unsigned long wait_for_completion_timeout(struct completion *c, unsigned long timeout)
{
    int n = waits++;
    assert(n < 4 && !owner.runtime_hshub_spin);
    /* A completion that is left over ends the wait before the thread can act. */
    if (script[n] && !c->done)
        script[n]();
    if (n + 1 == expired_wait || !c->done)
        return 0;
    c->done--;
    return timeout;
}
static int nv_rs_pci_call_unless_suspend_revoked(struct nv_rs_pci *p, void (*f)(void *), void *ctx)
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
"""

MAIN = r"""
#define CHECK(cond) do { if (!(cond)) { fprintf(stderr, "line %d: %s\n", __LINE__, #cond); return 1; } } while (0)

/* What the runtime thread has taken. Only cfg0 tells the requests apart. */
static u32 taken[4];
static int request_at(u32 cfg0, u32 seq)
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
static int other_rc;
static void second_caller(void) { other_rc = request(2); }
static void claim_finish_second_caller(void) { claim_and_finish(); second_caller(); }
static void restart(void) { restart_request(&owner); }

static void reset(void)
{
    owner = (struct nv_rs_gpu_owner){ .runtime_parked = true, .runtime_task = &runtime_thread };
    memset(script, 0, sizeof(script));
    memset(taken, 0, sizeof(taken));
    waits = expired_wait = 0;
}

static int run(const char *name)
{
    u32 seq;

    reset();
    if (!strcmp(name, "unclaimed")) {
        /* The thread is in a long tick for the whole wait of the caller. */
        CHECK(request(1) == -ETIMEDOUT);
        CHECK(event() != 3);
        CHECK(waits == 1);
        script[1] = claim_and_finish;
        CHECK(request(2) == 0 && taken[0] == 2);
    } else if (!strcmp(name, "claimed")) {
        /* The thread ends the request during the second wait; its rc is the result. */
        script[0] = claim;
        script[1] = fail;
        CHECK(request(1) == -5 && waits == 2);
    } else if (!strcmp(name, "stuck")) {
        script[0] = claim;
        CHECK(request(1) == -EBUSY);
        CHECK(waits == 2);
        /* The next caller must not get the end of the first request as its own. */
        script[2] = finish;
        CHECK(request(2) == -EINPROGRESS);
        CHECK(waits == 2 && taken[0] == 1 && event() != 3);
        finish();
        script[2] = claim_and_fail;
        CHECK(request(3) == -5 && waits == 3 && taken[0] == 3);
    } else if (!strcmp(name, "completion_at_timeout")) {
        script[0] = claim_and_finish;
        expired_wait = 1;
        CHECK(request(1) == 0 && waits == 1);
        /* The completion that nobody took must not end the next wait. */
        script[1] = claim_and_finish;
        CHECK(request(2) == 0 && taken[0] == 2);
    } else if (!strcmp(name, "two_callers")) {
        /* The first request is still open. */
        script[0] = second_caller;
        CHECK(request(1) == -ETIMEDOUT && other_rc == -EINPROGRESS && waits == 1);
        /* The first request is done, but its caller has not read the result yet. */
        reset();
        script[0] = claim_finish_second_caller;
        script[1] = claim_and_fail;
        CHECK(request(1) == -EBUSY && other_rc == -5 && taken[0] == 2);
    } else if (!strcmp(name, "stale_snapshot")) {
        /* The words hold the routes of all peers, so an old copy must not be applied. */
        seq = nv_rs_runtime_hshub_seq(&pci);
        script[0] = claim_and_finish;
        CHECK(request(1) == 0);
        CHECK(request_at(2, seq) == -EAGAIN);
        CHECK(waits == 1 && event() != 3);
        /* -ENODEV permits a direct write, so it must not hide an old copy. */
        owner.runtime_stop_req = true;
        CHECK(request_at(2, seq) == -EAGAIN);
    } else if (!strcmp(name, "restart")) {
        seq = nv_rs_runtime_hshub_seq(&pci);
        script[0] = restart;
        CHECK(request(1) == -EBUSY);
        CHECK(event() != 3);
        CHECK(request_at(2, seq) == -EAGAIN);
        script[1] = claim_and_finish;
        CHECK(request(3) == 0 && taken[0] == 3);
    } else {
        CHECK(!strcmp(name, "stop"));
        /* A stop does not hide a request that the thread still holds. */
        script[0] = claim;
        CHECK(request(1) == -EBUSY);
        owner.runtime_stop_req = true;
        CHECK(request(2) == -EINPROGRESS);
        finish();
        CHECK(request(3) == -ENODEV && waits == 2);
        /* The thread stops and does not take the open request. */
        reset();
        owner.runtime_hshub_state = 1;
        owner.runtime_hshub_req = true;
        owner.runtime_stop_req = true;
        CHECK(event() == 0 && owner.runtime_hshub_state == 1);
    }
    CHECK(!owner.runtime_hshub_spin);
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
        signatures = (
            "static bool nv_rs_runtime_hshub_claim",
            "u32 nv_rs_runtime_hshub_seq",
            "void nv_rs_runtime_hshub_complete",
            "void nv_rs_runtime_hshub_get_args",
            "int nv_rs_runtime_park_wait",
            "int nv_rs_runtime_request_hshub_update",
        )
        source = PRELUDE + "".join(map(function, signatures)) + restart() + MAIN
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        src, cls.binary = os.path.join(tmp.name, "t.c"), os.path.join(tmp.name, "t")
        Path(src).write_text(source, encoding="utf-8")
        subprocess.run([os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", src, "-o", cls.binary], check=True)

    def run_case(self, case: str) -> None:
        done = subprocess.run([self.binary, case], capture_output=True, text=True, timeout=10)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_an_unclaimed_request_is_withdrawn(self):
        self.run_case("unclaimed")

    def test_a_claimed_request_returns_its_own_result(self):
        self.run_case("claimed")

    def test_a_late_completion_is_not_credited_to_the_next_request(self):
        self.run_case("stuck")

    def test_a_completion_at_the_timeout_is_the_result(self):
        self.run_case("completion_at_timeout")

    def test_two_callers_never_share_a_result(self):
        self.run_case("two_callers")

    def test_an_old_snapshot_is_refused(self):
        self.run_case("stale_snapshot")

    def test_a_restart_drops_the_open_request(self):
        self.run_case("restart")

    def test_a_stop_takes_nothing_and_hides_nothing(self):
        self.run_case("stop")


if __name__ == "__main__":
    unittest.main()
