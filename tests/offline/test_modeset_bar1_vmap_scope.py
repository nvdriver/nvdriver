#!/usr/bin/env python3
"""Compiled-C regression for scoped Kepler/fbdev BAR1 vmap drain in free_memory()."""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
MODESET = REPO_ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, signature: str) -> str:
    start = source.index(signature)
    open_brace = source.index("{", start)
    depth = 0
    for i in range(open_brace, len(source)):
        if source[i] == "{":
            depth += 1
        elif source[i] == "}":
            depth -= 1
            if depth == 0:
                return source[start : i + 2]
    raise AssertionError(signature)


def cc_cmd():
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define __force
#define U32_MAX 0xffffffffU
#define EOPNOTSUPP 95
#define ENOMEM 12
#define EBUSY 16
#define EINVAL 22

struct list_head { struct list_head *next, *prev; };
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }

struct mutex { pthread_mutex_t m; };
static void mutex_init(struct mutex *m) { pthread_mutex_init(&m->m, NULL); }
static void mutex_lock(struct mutex *m) { pthread_mutex_lock(&m->m); }
static void mutex_unlock(struct mutex *m) { pthread_mutex_unlock(&m->m); }
static unsigned long jiffies = 0UL;
static inline bool time_after(unsigned long a, unsigned long b) { return (long)(b - a) < 0; }
static bool kms_mutex_lock_until(struct mutex *m, unsigned long deadline)
{
    (void)deadline;
    mutex_lock(m);
    return true;
}

struct wait_queue_head {
    pthread_mutex_t m;
    pthread_cond_t c;
    pthread_cond_t waiting_c;
    unsigned int waiters;
};
static void init_waitqueue_head(struct wait_queue_head *wq) {
    pthread_mutex_init(&wq->m, NULL);
    pthread_cond_init(&wq->c, NULL);
    pthread_cond_init(&wq->waiting_c, NULL);
    wq->waiters = 0;
}
#define wake_up_all(wq) do { \
    pthread_mutex_lock(&(wq)->m); \
    pthread_cond_broadcast(&(wq)->c); \
    pthread_mutex_unlock(&(wq)->m); \
} while (0)
#define wait_event(wq, cond) do { \
    pthread_mutex_lock(&(wq).m); \
    while (!(cond)) { \
        (wq).waiters++; \
        pthread_cond_broadcast(&(wq).waiting_c); \
        pthread_cond_wait(&(wq).c, &(wq).m); \
        (wq).waiters--; \
    } \
    pthread_mutex_unlock(&(wq).m); \
} while (0)

struct nv_rs_kms_bar1_revoker {
    struct list_head link;
    int (*revoke)(struct nv_rs_kms_bar1_revoker *rev, unsigned long deadline,
                  bool permanent);
};
struct nv_rs_kms_memory {
    u64 size;
    bool is_vidmem;
    bool bar1_revoked;
    bool bar1_suspended;
    bool bar1_peer_suspended;
    u64 bar1_phys;
    u64 bar1_cookie;
    struct mutex bar1_lock;
    struct mutex bar1_revoke_lock;
    struct list_head bar1_revokers;
    void *kmap_addr;
    u32 bar1_vmap_count;
    struct wait_queue_head bar1_vmap_wq;
};
struct nv_rs_kms_device {
    struct { bool is_gsp_rm; } caps;
};

static int ioremap_calls;
static int iounmap_calls;
static void __iomem *ioremap_wc(u64 phys, u64 size) {
    assert(phys && size);
    ioremap_calls++;
    return (void __iomem *)(uintptr_t)0x12340000ULL;
}
static void iounmap(void __iomem *addr) {
    assert(addr);
    iounmap_calls++;
}
"""

CASES = r"""
struct zap_arg {
    struct nv_rs_kms_memory *mem;
    volatile int finished;
};
static void *zap_worker(void *p) {
    struct zap_arg *a = p;
    kms_zap_mem_bar1_revokers_until(a->mem, jiffies + 1000UL, true);
    a->finished = 1;
    return NULL;
}

int main(void) {
    struct nv_rs_kms_memory mem;
    struct nv_rs_kms_device dev = { { 0 } };
    struct zap_arg arg;
    struct timespec ts;
    pthread_t th;
    void *addr1 = NULL, *addr2 = NULL;
    int wait_rc = 0;
    bool blocked;

    memset(&mem, 0, sizeof(mem));
    mutex_init(&mem.bar1_lock);
    mutex_init(&mem.bar1_revoke_lock);
    INIT_LIST_HEAD(&mem.bar1_revokers);
    init_waitqueue_head(&mem.bar1_vmap_wq);

    /* Scoped mapping rules: only pre-GSP, static, non-dynamic video memory. */
    assert(kms_fbdev_vmap(&dev, &mem, &addr1) == -EOPNOTSUPP);
    mem.is_vidmem = true;
    dev.caps.is_gsp_rm = true;
    assert(kms_fbdev_vmap(&dev, &mem, &addr1) == -EOPNOTSUPP);
    dev.caps.is_gsp_rm = false;
    mem.bar1_cookie = 1;
    assert(kms_fbdev_vmap(&dev, &mem, &addr1) == -EOPNOTSUPP);
    mem.bar1_cookie = 0;
    assert(kms_fbdev_vmap(&dev, &mem, &addr1) == -EOPNOTSUPP);
    mem.bar1_phys = 0x1000;
    mem.size = 0x2000;
    assert(kms_fbdev_vmap(&dev, &mem, &addr1) == 0);
    assert(kms_fbdev_vmap(&dev, &mem, &addr2) == 0);
    assert(addr1 && addr1 == addr2 && mem.bar1_vmap_count == 2U);
    assert(ioremap_calls == 1);

    /* free_memory() reaches kms_zap_mem_bar1_revokers(): it waits for the
     * scoped holder instead of timing out or freeing BAR1 early. */
    memset(&arg, 0, sizeof(arg));
    arg.mem = &mem;
    assert(pthread_create(&th, NULL, zap_worker, &arg) == 0);
    assert(clock_gettime(CLOCK_REALTIME, &ts) == 0);
    ts.tv_sec += 5;
    pthread_mutex_lock(&mem.bar1_vmap_wq.m);
    while (mem.bar1_vmap_wq.waiters == 0U && wait_rc == 0)
        wait_rc = pthread_cond_timedwait(&mem.bar1_vmap_wq.waiting_c,
                                         &mem.bar1_vmap_wq.m, &ts);
    pthread_mutex_unlock(&mem.bar1_vmap_wq.m);
    blocked = !arg.finished && iounmap_calls == 0 && mem.kmap_addr != NULL;
    assert(wait_rc == 0 && blocked);

    kms_fbdev_vunmap(&dev, &mem, addr1);
    assert(mem.bar1_vmap_count == 1U && !arg.finished && iounmap_calls == 0);
    kms_fbdev_vunmap(&dev, &mem, addr2);
    assert(pthread_join(th, NULL) == 0);
    assert(arg.finished && mem.bar1_vmap_count == 0U && mem.bar1_revoked);
    assert(mem.kmap_addr == NULL && iounmap_calls == 1);
    assert(kms_fbdev_vmap(&dev, &mem, &addr1) == -EOPNOTSUPP);
    return 0;
}
"""


class TestModesetBar1VmapScope(unittest.TestCase):
    def test_fbdev_scoped_bar1_vmap_drains_before_aperture_free(self) -> None:
        source = MODESET.read_text(encoding="utf-8")
        funcs = "\n".join(
            extract_function(source, signature)
            for signature in (
                "static bool kms_bar1_vmap_idle(",
                "static int kms_fbdev_vmap(",
                "static void kms_fbdev_vunmap(",
                "static int kms_zap_mem_bar1_revokers_until(",
            )
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "kms_bar1_vmap_scope"
            subprocess.run(
                [
                    *cc_cmd(),
                    "-std=gnu11",
                    "-pthread",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-x",
                    "c",
                    "-",
                    "-o",
                    str(exe),
                ],
                input="\n".join((HARNESS, funcs, CASES)),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True, timeout=15, cwd=tmp)


if __name__ == "__main__":
    unittest.main()
