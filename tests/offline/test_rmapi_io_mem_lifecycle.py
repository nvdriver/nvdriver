"""Exercise peer BAR import and teardown with pthreads on the host.

The C provider, Rust owner states and their FFI wrappers come from the driver.
The harness supplies the workqueues, VMA walk, notifiers and GPU translation model.
The C build enables ASan and UBSan when the compiler probe succeeds.
"""

from pathlib import Path
import os
import re
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
RMAPI_NODE_C = ROOT / "kernel-open/nvidia/rmapi_node.c"
IO_PROVIDER_H = ROOT / "kernel-open/nvidia/io_mem_provider.h"
MEMORY_RS = ROOT / "src/nvidia/src/rmapi/memory.rs"
COMPILE_TIMEOUT = 90


def extract_c_block(source: str, start_pat: str, end_pat: str) -> str:
    m = re.search(start_pat, source, re.M)
    if not m:
        raise AssertionError(f"missing start pattern {start_pat!r}")
    end = re.search(end_pat, source[m.start():], re.M | re.S)
    if not end:
        raise AssertionError(f"missing end pattern {end_pat!r}")
    return source[m.start() : m.start() + end.end()]


def extract_c_function(source: str, name: str) -> str:
    pattern = re.compile(
        rf"^(?:static\s+(?:inline\s+|noinline\s+)?)?(?:[A-Za-z_][\w\s\*]*?\s+)?{re.escape(name)}\s*\(",
        re.M,
    )
    for match in pattern.finditer(source):
        idx = match.end()
        parens = 1
        while idx < len(source) and parens > 0:
            if source[idx] == "(":
                parens += 1
            elif source[idx] == ")":
                parens -= 1
            idx += 1
        while idx < len(source) and source[idx] in " \t\r\n":
            idx += 1
        if idx >= len(source) or source[idx] != "{":
            continue
        depth = 0
        while idx < len(source):
            ch = source[idx]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    return source[match.start() : idx + 1]
            idx += 1
    raise AssertionError(f"function {name!r} not found in rmapi_node.c")


def extract_rust_state_machine(source: str) -> str:
    start = source.index("#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n#[repr(u8)]\npub enum IoOwnerState {")
    end = source.index("\n/// Transferred pre-pin payload from", start)
    return source[start:end]


def rust_owner_fixture(memory: str) -> str:
    # Exercise the production FFI, including its pointer and lock contracts.
    node = (ROOT / "src/nvidia/kernel/rmapi_node.rs").read_text(encoding="utf-8")
    start = node.rindex("/// # Safety", 0, node.index("unsafe fn with_io_owner_state<"))
    end = node.index("\n/// Synchronously revokes all GPU PTEs", start)
    return "#![allow(dead_code)]\n" + extract_rust_state_machine(memory) + "\n" + node[start:end]


C_HARNESS_PREFIX = r"""
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
typedef uint64_t phys_addr_t;

#ifndef PAGE_SHIFT
#define PAGE_SHIFT 12u
#endif
#define PAGE_SIZE (1ULL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1ULL))
#define NV_RS_GPU_PAGE_SHIFT 12u
#define NV_RS_GPU_PAGE_SIZE (1ULL << NV_RS_GPU_PAGE_SHIFT)
#define U64_MAX UINT64_MAX
#define GFP_KERNEL 0u
#define GFP_KERNEL_ACCOUNT 0u
#define PCI_STD_NUM_BARS 6
#define IORESOURCE_SYSTEM_RAM 1u
#define IORES_DESC_NONE 0u
#define REGION_DISJOINT 0
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define IS_ENABLED(x) 1
#define CONFIG_MMU_NOTIFIER 1
#define NV_RS_PCI_TEST_EDU 1
#define EXPORT_SYMBOL(x)
#define noinline __attribute__((noinline))
#define unlikely(x) (x)
#define pr_err(fmt, ...) do { (void)(fmt); } while (0)
static inline void nv_rs_test_warn_args(int unused, ...) { (void)unused; }
#define pr_warn(fmt, ...) do { (void)(fmt); nv_rs_test_warn_args(0, ##__VA_ARGS__); } while (0)

#define NV_RS_STATUS_INVALID_ADDRESS 0x1eu
#define NV_RS_STATUS_INVALID_ARGUMENT 0x1fu
#define NV_RS_STATUS_NO_MEMORY 0x51u
#define NV_RS_STATUS_NOT_SUPPORTED 0x56u

#define NV_RS_IO_REVOKE_CLEANUP 1u
#define NV_RS_IO_REVOKE_RETAIN 2u
#define NV_RS_IO_RETRY_DRAIN_AGAIN 3u
#define NV_RS_IO_RETRY_DRAINED 2u
#define NV_RS_IO_STATE_ACTIVATING 0u
#define NV_RS_IO_STATE_ACTIVE 1u
#define NV_RS_IO_STATE_REVOKING 2u
#define NV_RS_IO_STATE_RETAINED_PENDING 3u
#define NV_RS_IO_STATE_DESTROYING 4u
#define NV_RS_IO_STATE_DRAINED 5u
#define NV_RS_IO_REVOKE_ENTRY_LEAD 0u
#define NV_RS_IO_REVOKE_ENTRY_JOIN 1u
#define NV_RS_IO_REVOKE_ENTRY_ALREADY_DRAINED 2u
#define NV_RS_IO_REVOKE_ENTRY_STILL_RETAINED 3u
#define NV_RS_IO_DESTROY_UNMAP_NOW 0u
#define NV_RS_IO_DESTROY_WAIT_REVOKER 1u
#define NV_RS_IO_DESTROY_KEEP_PENDING 2u
#define NV_RS_IO_DESTROY_ALREADY_DRAINED 3u
#define NV_RS_IO_INV_NO_WAIT 0u
#define NV_RS_IO_INV_REVOKE_AND_WAIT 1u
#define NV_RS_IO_INV_WAIT_ACTIVE 2u
#define NV_RS_IO_INV_RETRY_IF_POSSIBLE 3u

#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) __atomic_load_n(&(x), __ATOMIC_ACQUIRE)
#define WRITE_ONCE(x, v) __atomic_store_n(&(x), (v), __ATOMIC_RELEASE)

static inline void *ERR_PTR(long err) { return (void *)(intptr_t)err; }
static inline bool IS_ERR(const void *ptr) {
    return (uintptr_t)ptr >= (uintptr_t)-4095L;
}
static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }

static _Thread_local int fail_nth_alloc;
static _Atomic int live_allocs;
static inline void *kzalloc(size_t sz, unsigned gfp) {
    (void)gfp;
    if (fail_nth_alloc && --fail_nth_alloc == 0)
        return NULL;
    void *p = calloc(1, sz);
    if (p)
        atomic_fetch_add(&live_allocs, 1);
    return p;
}
static inline void kfree(const void *p) {
    if (p)
        assert(atomic_fetch_sub(&live_allocs, 1) > 0);
    free((void *)p);
}
#define kvzalloc kzalloc
#define kvfree kfree

/* Rust owner state transitions */
extern u8 nv_rs_io_owner_invalidate_action(const u8 *state, bool *revoked);
extern bool nv_rs_io_owner_publish(u8 *state, bool revoked);
extern void nv_rs_io_owner_abort_activation(u8 *state);
extern bool nv_rs_io_owner_take_release_work(const u8 *state, bool *release_queued);
extern u8 nv_rs_io_owner_begin_revoke(u8 *state);
extern u8 nv_rs_io_owner_begin_destroy(u8 *state);
extern void nv_rs_io_owner_finish_revoke(u8 *state, u32 decision);
extern void nv_rs_io_owner_finish_destroy(u8 *state);
extern bool nv_rs_io_owner_finish_retry(u8 *state, u32 decision);

/* Kernel lists, hlists, hash tables */
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline bool list_empty(const struct list_head *l) { return l->next == l; }
static inline void list_add_tail(struct list_head *n, struct list_head *head) {
    n->prev = head->prev; n->next = head;
    head->prev->next = n; head->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
    e->next = e->prev = e;
}
static inline void list_move_tail(struct list_head *e, struct list_head *head) {
    e->prev->next = e->next; e->next->prev = e->prev;
    list_add_tail(e, head);
}
#define list_for_each_entry(pos, head, member) \
    for ((pos) = container_of((head)->next, typeof(*(pos)), member); \
         &(pos)->member != (head); \
         (pos) = container_of((pos)->member.next, typeof(*(pos)), member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for ((pos) = container_of((head)->next, typeof(*(pos)), member), \
         (n) = container_of((pos)->member.next, typeof(*(pos)), member); \
         &(pos)->member != (head); \
         (pos) = (n), (n) = container_of((n)->member.next, typeof(*(n)), member))

struct hlist_node { struct hlist_node *next, **pprev; };
struct hlist_head { struct hlist_node *first; };
static inline void INIT_HLIST_NODE(struct hlist_node *h) { h->next = NULL; h->pprev = NULL; }
static inline bool hlist_unhashed(const struct hlist_node *h) { return !h->pprev; }
static inline void hlist_add_head(struct hlist_node *n, struct hlist_head *h) {
    struct hlist_node *first = h->first;
    n->next = first;
    if (first) first->pprev = &n->next;
    h->first = n;
    n->pprev = &h->first;
}
static inline void hash_del(struct hlist_node *n) {
    if (!hlist_unhashed(n)) {
        struct hlist_node *next = n->next, **pprev = n->pprev;
        *pprev = next;
        if (next) next->pprev = pprev;
        INIT_HLIST_NODE(n);
    }
}
#define DEFINE_HASHTABLE(name, bits) struct hlist_head name[1u << (bits)]
#define HASH_BUCKET(ht, key) (((key) * 0x9e3779b97f4a7c15ULL >> 58) & (ARRAY_SIZE(ht) - 1))
#define hash_add(ht, node, key) hlist_add_head((node), &(ht)[HASH_BUCKET((ht), (key))])
#define hash_for_each_possible(ht, obj, member, key) \
    for (struct hlist_node *_hn = (ht)[HASH_BUCKET((ht), (key))].first; \
         _hn && ((obj) = container_of(_hn, typeof(*(obj)), member), 1); \
         _hn = _hn->next)

/* Mutexes and wait queues */
struct mutex { pthread_mutex_t m; int kind; };
#define DEFINE_MUTEX(name) struct mutex name = { PTHREAD_MUTEX_INITIALIZER, 0 }
static _Thread_local int tls_alloc_lock_held;
static _Thread_local int tls_provider_lock_held;
static inline void mutex_lock(struct mutex *m) {
    assert(pthread_mutex_lock(&m->m) == 0);
    if (m->kind == 1) tls_alloc_lock_held++;
    else if (m->kind == 2) tls_provider_lock_held++;
}
static inline bool mutex_trylock(struct mutex *m) {
    if (pthread_mutex_trylock(&m->m) != 0)
        return false;
    if (m->kind == 1) tls_alloc_lock_held++;
    else if (m->kind == 2) tls_provider_lock_held++;
    return true;
}
static inline void mutex_unlock(struct mutex *m) {
    if (m->kind == 1) { assert(tls_alloc_lock_held > 0); tls_alloc_lock_held--; }
    else if (m->kind == 2) { assert(tls_provider_lock_held > 0); tls_provider_lock_held--; }
    assert(pthread_mutex_unlock(&m->m) == 0);
}

typedef struct {
    pthread_mutex_t lock;
    pthread_cond_t cv;
    unsigned long seq;
    _Atomic int *check_module_refs;
} wait_queue_head_t;

static inline void init_waitqueue_head(wait_queue_head_t *wq) {
    pthread_mutex_init(&wq->lock, NULL);
    pthread_cond_init(&wq->cv, NULL);
    wq->seq = 0;
    wq->check_module_refs = NULL;
}
static inline void wake_up_all(wait_queue_head_t *wq) {
    pthread_mutex_lock(&wq->lock);
    if (wq->check_module_refs)
        assert(atomic_load(wq->check_module_refs) == 1);
    wq->seq++;
    pthread_cond_broadcast(&wq->cv);
    pthread_mutex_unlock(&wq->lock);
}
/* The predicate can take locks held by wake_up_all() callers. Evaluate it
 * outside the wait queue lock and use the sequence to catch intervening wakeups. */
#define wait_event(wq, expr) do { \
    for (;;) { \
        pthread_mutex_lock(&(wq).lock); \
        unsigned long _seq = (wq).seq; \
        pthread_mutex_unlock(&(wq).lock); \
        if (expr) break; \
        pthread_mutex_lock(&(wq).lock); \
        if ((wq).seq == _seq) \
            pthread_cond_wait(&(wq).cv, &(wq).lock); \
        pthread_mutex_unlock(&(wq).lock); \
    } \
} while (0)

#define wait_event_timeout(wq, expr, timeout_ms) ({ \
    long _rem = (long)(timeout_ms); \
    struct timespec _start, _now; \
    clock_gettime(CLOCK_MONOTONIC, &_start); \
    for (;;) { \
        pthread_mutex_lock(&(wq).lock); \
        unsigned long _seq = (wq).seq; \
        pthread_mutex_unlock(&(wq).lock); \
        if (expr) break; \
        clock_gettime(CLOCK_MONOTONIC, &_now); \
        long _el = (_now.tv_sec - _start.tv_sec) * 1000L + (_now.tv_nsec - _start.tv_nsec) / 1000000L; \
        if (_el >= (long)(timeout_ms)) { _rem = 0; break; } \
        _rem = (long)(timeout_ms) - _el; \
        pthread_mutex_lock(&(wq).lock); \
        if ((wq).seq == _seq) { \
            struct timespec _ts; \
            clock_gettime(CLOCK_REALTIME, &_ts); \
            long _wait_ms = _rem < 5 ? _rem : 5; \
            _ts.tv_nsec += _wait_ms * 1000000L; \
            if (_ts.tv_nsec >= 1000000000L) { _ts.tv_sec++; _ts.tv_nsec -= 1000000000L; } \
            pthread_cond_timedwait(&(wq).cv, &(wq).lock, &_ts); \
        } \
        pthread_mutex_unlock(&(wq).lock); \
    } \
    _rem; \
})

/* Reference counts */
struct kref { _Atomic int count; };
static inline void kref_init(struct kref *k) { atomic_store(&k->count, 1); }
static inline void kref_get(struct kref *k) {
    int prev = atomic_fetch_add(&k->count, 1);
    assert(prev > 0);
}
static inline bool kref_get_unless_zero(struct kref *k) {
    int c = atomic_load(&k->count);
    while (c > 0) {
        if (atomic_compare_exchange_weak(&k->count, &c, c + 1))
            return true;
    }
    return false;
}
static inline void kref_put(struct kref *k, void (*rel)(struct kref *)) {
    int prev = atomic_fetch_sub(&k->count, 1);
    assert(prev > 0);
    if (prev == 1)
        rel(k);
}

/* Pthread workqueues */
struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct {
    work_func_t func;
    struct work_struct *next;
    _Atomic int pending;
    _Atomic int running;
    struct workqueue_struct *wq;
};

struct workqueue_struct {
    pthread_mutex_t lock;
    pthread_cond_t cond;
    pthread_cond_t done_cond;
    pthread_t thread;
    struct work_struct *head, *tail;
    struct work_struct *active;
    _Atomic unsigned int flushes;
    bool paused;
    bool stop;
};

static void *wq_worker(void *arg) {
    struct workqueue_struct *wq = arg;
    for (;;) {
        pthread_mutex_lock(&wq->lock);
        while (!wq->stop && (wq->paused || !wq->head))
            pthread_cond_wait(&wq->cond, &wq->lock);
        if (wq->stop && !wq->head) {
            pthread_mutex_unlock(&wq->lock);
            return NULL;
        }
        struct work_struct *w = wq->head;
        wq->head = w->next;
        if (!wq->head) wq->tail = NULL;
        w->next = NULL;
        wq->active = w;
        atomic_store(&w->running, 1);
        atomic_store(&w->pending, 0);
        pthread_mutex_unlock(&wq->lock);

        /* The callback can free the owner containing this work item. */
        w->func(w);

        pthread_mutex_lock(&wq->lock);
        wq->active = NULL;
        pthread_cond_broadcast(&wq->done_cond);
        pthread_mutex_unlock(&wq->lock);
    }
}

static struct workqueue_struct *wq_create(void) {
    struct workqueue_struct *wq = calloc(1, sizeof(*wq));
    pthread_mutex_init(&wq->lock, NULL);
    pthread_cond_init(&wq->cond, NULL);
    pthread_cond_init(&wq->done_cond, NULL);
    assert(pthread_create(&wq->thread, NULL, wq_worker, wq) == 0);
    return wq;
}
static void wq_set_paused(struct workqueue_struct *wq, bool paused) {
    pthread_mutex_lock(&wq->lock);
    wq->paused = paused;
    if (!paused) pthread_cond_broadcast(&wq->cond);
    pthread_mutex_unlock(&wq->lock);
}
static void wq_flush_all(struct workqueue_struct *wq) {
    pthread_mutex_lock(&wq->lock);
    while (wq->head || wq->active)
        pthread_cond_wait(&wq->done_cond, &wq->lock);
    pthread_mutex_unlock(&wq->lock);
}
static void wq_destroy(struct workqueue_struct *wq) {
    pthread_mutex_lock(&wq->lock);
    wq->paused = false;
    wq->stop = true;
    pthread_cond_broadcast(&wq->cond);
    pthread_mutex_unlock(&wq->lock);
    pthread_join(wq->thread, NULL);
    free(wq);
}

static inline void INIT_WORK(struct work_struct *w, work_func_t fn) {
    w->func = fn;
    w->next = NULL;
    atomic_store(&w->pending, 0);
    atomic_store(&w->running, 0);
    w->wq = NULL;
}
static bool queue_work(struct workqueue_struct *wq, struct work_struct *w) {
    int expected = 0;
    if (!atomic_compare_exchange_strong(&w->pending, &expected, 1))
        return false;
    pthread_mutex_lock(&wq->lock);
    w->wq = wq;
    w->next = NULL;
    if (wq->tail) wq->tail->next = w;
    else wq->head = w;
    wq->tail = w;
    pthread_cond_signal(&wq->cond);
    pthread_mutex_unlock(&wq->lock);
    return true;
}
static void flush_work(struct work_struct *w) {
    struct workqueue_struct *wq = w->wq;
    if (!wq) return;
    atomic_fetch_add(&wq->flushes, 1);
    /* The worker clears pending before running the callback. */
    pthread_mutex_lock(&wq->lock);
    while (atomic_load(&w->pending) || wq->active == w) {
        pthread_cond_wait(&wq->done_cond, &wq->lock);
    }
    pthread_mutex_unlock(&wq->lock);
}

/* Mock kernel objects and MMU interval notifiers */
struct module { _Atomic int refcnt; };
struct pci_dev {
    _Atomic int refcnt;
    u64 bar_start[PCI_STD_NUM_BARS];
    u64 bar_len[PCI_STD_NUM_BARS];
    bool bar_active;
};
struct file { _Atomic int refcnt; u64 tag; };
struct mmu_interval_notifier;
struct mm_struct {
    _Atomic int mm_count;
    pthread_mutex_t mmap_lock;
    pthread_mutex_t mni_lock;
    pthread_cond_t mni_cond;
    struct list_head mni_list;
};
struct task_struct { struct mm_struct *mm; };
static _Thread_local struct task_struct tls_task;
#define current (&tls_task)

struct mmu_notifier_range { int event; bool blockable; };
#define MMU_NOTIFY_UNMAP 1
#define MMU_NOTIFY_SOFT_DIRTY 2
static inline bool mmu_notifier_range_blockable(const struct mmu_notifier_range *r) { return r->blockable; }

struct mmu_interval_notifier_ops {
    bool (*invalidate)(struct mmu_interval_notifier *mni,
                       const struct mmu_notifier_range *range,
                       unsigned long cur_seq);
};
struct mmu_interval_notifier {
    struct mm_struct *mm;
    const struct mmu_interval_notifier_ops *ops;
    _Atomic unsigned long seq;
    bool inserted;
    int in_flight;
    struct list_head mm_node;
};

static inline struct pci_dev *pci_dev_get(struct pci_dev *p) { atomic_fetch_add(&p->refcnt, 1); return p; }
static inline void pci_dev_put(struct pci_dev *p) { assert(atomic_fetch_sub(&p->refcnt, 1) > 0); }
static inline u64 pci_resource_start(struct pci_dev *p, int bar) { return p->bar_start[bar]; }
static inline u64 pci_resource_len(struct pci_dev *p, int bar) { return p->bar_len[bar]; }
static inline bool try_module_get(struct module *m) { atomic_fetch_add(&m->refcnt, 1); return true; }
static inline void module_put(struct module *m) { assert(atomic_fetch_sub(&m->refcnt, 1) > 0); }
static inline struct file *get_file(struct file *f) { atomic_fetch_add(&f->refcnt, 1); return f; }
static inline void fput(struct file *f) { assert(atomic_fetch_sub(&f->refcnt, 1) > 0); }
static inline void mmgrab(struct mm_struct *mm) { atomic_fetch_add(&mm->mm_count, 1); }
static inline void mmdrop(struct mm_struct *mm) { assert(atomic_fetch_sub(&mm->mm_count, 1) > 0); }
static inline void mmap_read_lock(struct mm_struct *mm) { pthread_mutex_lock(&mm->mmap_lock); }
static inline void mmap_read_unlock(struct mm_struct *mm) { pthread_mutex_unlock(&mm->mmap_lock); }
static inline int region_intersects(u64 start, u64 len, unsigned flags, unsigned desc) {
    (void)start; (void)len; (void)flags; (void)desc; return REGION_DISJOINT;
}

/* Inject invalidations before the import publishes its token. */
static void (*g_on_after_mni_insert)(struct mmu_interval_notifier *mni);
static void (*g_on_after_read_begin)(struct mmu_interval_notifier *mni);
static void (*g_on_during_walk)(struct mmu_interval_notifier *mni);
static struct mmu_interval_notifier *g_last_inserted_mni;

static struct mm_struct *g_test_mm;

static int mmu_interval_notifier_insert(struct mmu_interval_notifier *mni, struct mm_struct *mm,
                                        unsigned long start, unsigned long len,
                                        const struct mmu_interval_notifier_ops *ops) {
    (void)start; (void)len;
    pthread_mutex_lock(&mm->mni_lock);
    mni->mm = mm;
    mni->ops = ops;
    atomic_store(&mni->seq, 1);
    mni->inserted = true;
    mni->in_flight = 0;
    INIT_LIST_HEAD(&mni->mm_node);
    list_add_tail(&mni->mm_node, &mm->mni_list);
    g_last_inserted_mni = mni;
    pthread_mutex_unlock(&mm->mni_lock);
    if (g_on_after_mni_insert)
        g_on_after_mni_insert(mni);
    return 0;
}
static void mmu_interval_notifier_remove(struct mmu_interval_notifier *mni) {
    struct mm_struct *mm = mni->mm;
    pthread_mutex_lock(&mm->mni_lock);
    assert(mni->inserted == true);
    mni->inserted = false;
    list_del_init(&mni->mm_node);
    while (mni->in_flight > 0)
        pthread_cond_wait(&mm->mni_cond, &mm->mni_lock);
    pthread_mutex_unlock(&mm->mni_lock);
}
static unsigned long mmu_interval_read_begin(struct mmu_interval_notifier *mni) {
    struct mm_struct *mm = mni->mm;
    pthread_mutex_lock(&mm->mni_lock);
    assert(mni->inserted == true);
    unsigned long s = atomic_load(&mni->seq);
    pthread_mutex_unlock(&mm->mni_lock);
    if (g_on_after_read_begin)
        g_on_after_read_begin(mni);
    return s;
}
static void mmu_interval_set_seq(struct mmu_interval_notifier *mni, unsigned long cur_seq) {
    atomic_store(&mni->seq, cur_seq);
}
static bool mmu_interval_read_retry(struct mmu_interval_notifier *mni, unsigned long seq) {
    struct mm_struct *mm = mni->mm;
    pthread_mutex_lock(&mm->mni_lock);
    assert(mni->inserted == true);
    bool changed = atomic_load(&mni->seq) != seq;
    pthread_mutex_unlock(&mm->mni_lock);
    return changed;
}

/* The target may already have been removed. Find it under mni_lock before
 * dereferencing it. Removal waits for in_flight to reach zero. */
static bool fire_mni_invalidate_flags(struct mmu_interval_notifier *target, bool blockable) {
    struct mm_struct *mm = g_test_mm;
    struct mmu_interval_notifier *cand, *found = NULL;
    unsigned long next_seq = 0;

    pthread_mutex_lock(&mm->mni_lock);
    list_for_each_entry(cand, &mm->mni_list, mm_node) {
        if (cand == target && cand->inserted) {
            found = cand;
            found->in_flight++;
            next_seq = atomic_load(&found->seq) + 1;
            break;
        }
    }
    pthread_mutex_unlock(&mm->mni_lock);
    if (!found)
        return true;

    struct mmu_notifier_range range = { .event = MMU_NOTIFY_UNMAP, .blockable = blockable };
    bool ret = found->ops->invalidate(found, &range, next_seq);

    pthread_mutex_lock(&mm->mni_lock);
    found->in_flight--;
    if (found->in_flight == 0)
        pthread_cond_broadcast(&mm->mni_cond);
    pthread_mutex_unlock(&mm->mni_lock);
    return ret;
}

static void fire_mni_invalidate(struct mmu_interval_notifier *mni) {
    assert(fire_mni_invalidate_flags(mni, true) == true);
}

/* Mock RM locks, allocation ledger and GPU teardown */
static DEFINE_MUTEX(nv_rs_rmapi_lock);
static DEFINE_MUTEX(nv_rs_rmapi_alloc_lock);
static void nv_rs_rmapi_lock_acquire(void) { mutex_lock(&nv_rs_rmapi_lock); }
static void nv_rs_rmapi_node_unlock(void) { mutex_unlock(&nv_rs_rmapi_lock); }
static struct workqueue_struct *nv_rs_ext_release_wq;
static void *nv_rs_rmapi_state = (void *)0x1234;

struct nv_rs_io_mem_owner;
struct nv_rs_rmapi_alloc {
    u64 token;
    u64 count;
    bool user_pinned;
    bool contiguous;
    bool writable;
    struct nv_rs_io_mem_owner *io_owner;
    int ledger_refs;
    bool freed;
    _Atomic int dma_unmaps;
};

struct device { int tag; };

struct nv_rs_pci {
    struct device *dev;
    bool (*drained)(struct nv_rs_pci *);
};
static struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return pci->dev; }
static u32 nv_rs_pci_gpu_id(struct nv_rs_pci *pci) { return pci->dev->tag; }
static void nv_rs_pci_retain_peer_io(struct nv_rs_pci *pci, bool (*fn)(struct nv_rs_pci *)) {
    assert(!pci->drained && !tls_alloc_lock_held);
    pci->drained = fn;
}
struct nv_rs_rmapi_dma_map {
    struct device *dev;
    bool io_resource, io_wait_for_drain;
    u64 count;
    u64 map_bytes;
    u64 encoded[1];
};

#define LEDGER_CAP 4096
static struct nv_rs_rmapi_alloc *g_ledger[LEDGER_CAP];
static _Atomic int g_live_gpu_pte[LEDGER_CAP];
static _Atomic int g_live_gpu_tlb[LEDGER_CAP];
/* Per-token override: 0 = use global g_revoke_decision/g_retry_decision,
 * otherwise (decision + 1). */
static _Atomic u32 g_tok_revoke_override[LEDGER_CAP];
static _Atomic u32 g_tok_retry_override[LEDGER_CAP];
static _Atomic int g_tok_dma_unmap_cnt[LEDGER_CAP];
static _Atomic u64 g_next_tok = 1;
static _Atomic int g_dma_unmap_total;
static _Atomic u32 g_revoke_decision = NV_RS_IO_REVOKE_CLEANUP;
static _Atomic int g_transient_tlb_fails = 0;
static _Atomic u32 g_retry_decision = NV_RS_IO_REVOKE_CLEANUP;
static _Atomic int g_retry_decide_calls;
static _Atomic bool g_last_retry_quiesced;
static _Atomic int g_delay_destroy_us;
static _Atomic int g_delay_revoke_us;
static _Atomic u64 g_last_walk_host_count;

static bool nv_rs_alloc_reg_insert(struct nv_rs_rmapi_alloc *alloc, u64 pages, u64 res,
                                   u64 extra, bool user_pinned, u64 *tok_out) {
    (void)pages; (void)res; (void)extra; (void)user_pinned;
    u64 slot = atomic_fetch_add(&g_next_tok, 1);
    assert(slot < LEDGER_CAP);
    atomic_store(&g_tok_revoke_override[slot], 0);
    atomic_store(&g_tok_retry_override[slot], 0);
    atomic_store(&g_tok_dma_unmap_cnt[slot], 0);
    alloc->ledger_refs = 1;
    alloc->freed = false;
    g_ledger[slot] = alloc;
    *tok_out = slot;
    return true;
}
static struct nv_rs_rmapi_alloc *nv_rs_alloc_reg_retain_any(u64 tok) {
    if (tok == 0 || tok >= LEDGER_CAP || !g_ledger[tok])
        return NULL;
    g_ledger[tok]->ledger_refs++;
    return g_ledger[tok];
}
static bool nv_rs_alloc_reg_put_ptr(struct nv_rs_rmapi_alloc *alloc, u64 *charge) {
    *charge = alloc->count;
    assert(alloc->ledger_refs > 0);
    alloc->ledger_refs--;
    if (alloc->ledger_refs == 0) {
        if (alloc->token < LEDGER_CAP && g_ledger[alloc->token] == alloc)
            g_ledger[alloc->token] = NULL;
        return true;
    }
    return false;
}
static bool nv_rs_alloc_reg_mark_freed_and_put(u64 tok, void **ptr_out, u64 *charge) {
    if (tok == 0 || tok >= LEDGER_CAP || !g_ledger[tok]) {
        *ptr_out = NULL;
        *charge = 0;
        return false;
    }
    struct nv_rs_rmapi_alloc *a = g_ledger[tok];
    *ptr_out = a;
    if (a->freed) return false;
    a->freed = true;
    return nv_rs_alloc_reg_put_ptr(a, charge);
}
static void nv_rs_rmapi_release_charge(u64 charge, bool user_pinned) {
    (void)charge; (void)user_pinned;
}
/* Several devices can hold maps of the same allocation. */
static struct {
    struct nv_rs_rmapi_alloc *alloc;
    struct nv_rs_rmapi_dma_map dm;
} maps[5];
static size_t nv_rs_dma_reg_slot_len(void) { return ARRAY_SIZE(maps); }
static bool nv_rs_dma_reg_entry_at(size_t i, void **a, void **dev, void **dm, bool *sync) {
    assert(tls_alloc_lock_held && i < ARRAY_SIZE(maps));
    if (!maps[i].alloc) return false;
    *a = maps[i].alloc;
    *dev = maps[i].dm.dev;
    *dm = &maps[i].dm;
    if (sync) *sync = false;
    return true;
}
static void *nv_rs_dma_reg_find(void *a, u32 gpu_id, void *dev) {
    assert(tls_alloc_lock_held);
    for (size_t i = 0; i < ARRAY_SIZE(maps); i++)
        if (maps[i].alloc == a && maps[i].dm.dev == dev && (u32)maps[i].dm.dev->tag == gpu_id)
            return &maps[i].dm;
    return NULL;
}
static void nv_rs_rmapi_alloc_unmap_dma(struct nv_rs_rmapi_alloc *alloc) {
    int d = atomic_load(&g_delay_destroy_us);
    if (d > 0) usleep((useconds_t)d);
    for (size_t i = 0; i < ARRAY_SIZE(maps); i++) {
        if (maps[i].alloc == alloc) {
            assert(!maps[i].dm.io_wait_for_drain);
            maps[i].alloc = NULL;
        }
    }
    atomic_fetch_add(&alloc->dma_unmaps, 1);
    if (alloc->token < LEDGER_CAP)
        atomic_fetch_add(&g_tok_dma_unmap_cnt[alloc->token], 1);
    atomic_fetch_add(&g_dma_unmap_total, 1);
}

static u32 nv_rs_rmapi_revoke_io_decide(void *node, u64 token) {
    (void)node;
    int d = atomic_load(&g_delay_revoke_us);
    if (d > 0) usleep((useconds_t)d);
    /* This mock models a successful PTE clear followed by a fallible TLB invalidate. */
    if (token < LEDGER_CAP)
        atomic_store(&g_live_gpu_pte[token], 0);
    int fails = atomic_load(&g_transient_tlb_fails);
    while (fails > 0) {
        if (atomic_compare_exchange_weak(&g_transient_tlb_fails, &fails, fails - 1))
            return NV_RS_IO_REVOKE_RETAIN;
    }
    u32 ov = (token < LEDGER_CAP) ? atomic_load(&g_tok_revoke_override[token]) : 0;
    u32 dec = ov ? (ov - 1u) : atomic_load(&g_revoke_decision);
    if (dec == NV_RS_IO_REVOKE_CLEANUP && token < LEDGER_CAP)
        atomic_store(&g_live_gpu_tlb[token], 0);
    return dec;
}
static u32 nv_rs_rmapi_retry_io_retire_gpu(void *node, u32 gpu_id, u64 token,
                                           u8 mode) {
    (void)node;
    atomic_fetch_add(&g_retry_decide_calls, 1);
    atomic_store(&g_last_retry_quiesced, mode != 0);
    if (mode == NV_RS_IO_RETRY_DRAINED) {
        bool marked = false;
        for (size_t i = 0; i < ARRAY_SIZE(maps); i++)
            if (maps[i].alloc == g_ledger[token] && (u32)maps[i].dm.dev->tag == gpu_id)
                marked = maps[i].dm.io_wait_for_drain;
        assert(marked);
        if (atomic_load(&g_retry_decision) == NV_RS_IO_REVOKE_RETAIN)
            return NV_RS_IO_RETRY_DRAIN_AGAIN;
    }
    u32 ov = (token < LEDGER_CAP) ? atomic_load(&g_tok_retry_override[token]) : 0;
    u32 dec = ov ? (ov - 1u) : atomic_load(&g_retry_decision);
    if (dec == NV_RS_IO_REVOKE_CLEANUP && token < LEDGER_CAP) {
        atomic_store(&g_live_gpu_pte[token], 0);
        atomic_store(&g_live_gpu_tlb[token], 0);
    }
    return dec;
}

static bool nv_rs_peer_pci_bar_active(struct pci_dev *pdev, int bar, u64 bar_start, u64 bar_len) {
    (void)bar; (void)bar_start; (void)bar_len;
    assert(tls_alloc_lock_held == 0 && tls_provider_lock_held == 0);
    return pdev && pdev->bar_active;
}

/* Mock VMA walk (per-thread overrides take precedence over global defaults for concurrent tests) */
static struct file *g_walk_file;
static u64 g_walk_phys;
static u32 g_walk_status;
static _Thread_local struct file *tls_walk_file;
static _Thread_local u64 tls_walk_phys;
static _Thread_local u32 tls_walk_status;
static _Thread_local bool tls_walk_enforce_ro;
static u32 nv_rs_io_mem_walk_vma_locked(struct mm_struct *mm, unsigned long start, u64 count,
                                        bool writable, bool first_page_only,
                                        u64 *base_phys_out, struct file **file_out) {
    (void)mm; (void)start;
    atomic_store(&g_last_walk_host_count, count);
    if (!first_page_only && g_on_during_walk && g_last_inserted_mni)
        g_on_during_walk(g_last_inserted_mni);
    if (tls_walk_file) {
        if (tls_walk_status)
            return tls_walk_status;
        if (writable && tls_walk_enforce_ro)
            return NV_RS_STATUS_INVALID_ADDRESS;
        *base_phys_out = tls_walk_phys;
        *file_out = get_file(tls_walk_file);
        return 0;
    }
    if (g_walk_status)
        return g_walk_status;
    *base_phys_out = g_walk_phys;
    *file_out = get_file(g_walk_file);
    return 0;
}

static void nv_rs_rmapi_alloc_destroy_io(struct nv_rs_rmapi_alloc *alloc, u64 charge);
static void nv_rs_rmapi_alloc_destroy(struct nv_rs_rmapi_alloc *alloc, u64 charge) {
    assert(alloc && alloc->io_owner != NULL);
    nv_rs_rmapi_alloc_destroy_io(alloc, charge);
}

PROVIDER_HEADER

EXTRACTED_PROD_C
"""


C_HARNESS_TESTS = r"""
static inline u64 mix64_acquire(u64 off, u64 len, bool w) {
    u64 x = (off ^ 0x9e3779b97f4a7c15ULL) * 0xbf58476d1ce4e5b9ULL;
    x ^= (len + 0x517cc1b727220a95ULL) * 0x94d049bb133111ebULL;
    x ^= (u64)w * 0xd6e8feb86659fd93ULL;
    return x ^ (x >> 31);
}

struct test_priv {
    u64 magic;
    u64 expect_magic;
    bool check_bounds;
    u64 min_off;
    u64 max_end;
    bool allow_writable;
    _Atomic int acquires;
    _Atomic int releases;
    _Atomic int fail_acquire;
    _Atomic int delay_release_us;
    _Atomic u64 acq_xor;
    _Atomic u64 acq_len_sum;
};

static int test_acquire(void *p, u64 off, u64 len, bool w) {
    struct test_priv *tp = p;
    u64 want_magic = tp->expect_magic ? tp->expect_magic : 0x50ee7001ULL;
    assert(tp->magic == want_magic);
    if (tp->check_bounds) {
        assert(len > 0 && off >= tp->min_off && off <= tp->max_end &&
               len <= tp->max_end - off);
        if (!tp->allow_writable)
            assert(!w);
    }
    if (atomic_load(&tp->fail_acquire))
        return -EPERM;
    atomic_fetch_xor(&tp->acq_xor, mix64_acquire(off, len, w));
    atomic_fetch_add(&tp->acq_len_sum, len);
    atomic_fetch_add(&tp->acquires, 1);
    return 0;
}
static void test_release(void *p) {
    struct test_priv *tp = p;
    assert(!tls_alloc_lock_held && !tls_provider_lock_held);
    u64 want_magic = tp->expect_magic ? tp->expect_magic : 0x50ee7001ULL;
    assert(tp->magic == want_magic);
    int d = atomic_load(&tp->delay_release_us);
    if (d > 0) usleep((useconds_t)d);
    int rel = atomic_fetch_add(&tp->releases, 1) + 1;
    assert(rel <= atomic_load(&tp->acquires));
}

static struct nv_rs_io_mem_provider *make_provider_range(struct pci_dev *pdev, struct file *f,
                                                         struct test_priv *tp, struct module *mod,
                                                         u64 bar_offset, u64 length,
                                                         bool writable) {
    struct nv_rs_io_mem_provider_ops local_ops = {
        .owner = mod,
        .acquire = test_acquire,
        .release = test_release,
    };
    struct nv_rs_io_mem_extent_desc desc = {
        .pdev = pdev,
        .file = f,
        .bar = 2,
        .bar_offset = bar_offset,
        .length = length,
        .writable = writable,
        .ops = &local_ops,
        .priv = tp,
    };
    struct nv_rs_io_mem_provider *prov = nv_rs_io_mem_provider_register(&desc);
    /* Registration must copy the operations table before returning. */
    memset(&local_ops, 0xaa, sizeof(local_ops));
    assert(!IS_ERR(prov));
    return prov;
}

static struct nv_rs_io_mem_provider *make_provider(struct pci_dev *pdev, struct file *f,
                                                   struct test_priv *tp, struct module *mod) {
    return make_provider_range(pdev, f, tp, mod, 0, 0x100000, true);
}

static void drop_user_token(u64 tok) {
    void *ptr = NULL;
    u64 charge = 0;
    bool destroy;
    mutex_lock(&nv_rs_rmapi_alloc_lock);
    destroy = nv_rs_alloc_reg_mark_freed_and_put(tok, &ptr, &charge);
    mutex_unlock(&nv_rs_rmapi_alloc_lock);
    if (destroy && ptr)
        nv_rs_rmapi_alloc_destroy(ptr, charge);
}

/* Race provider revocation with interval invalidation under RM lock contention. */
struct s1_ctx {
    struct mmu_interval_notifier *mni;
    struct nv_rs_io_mem_provider *prov;
    _Atomic int go;
};
static void *s1_mni_thread(void *arg) {
    struct s1_ctx *c = arg;
    while (!atomic_load(&c->go)) sched_yield();
    fire_mni_invalidate(c->mni);
    return NULL;
}
static void *s1_rm_contender(void *arg) {
    struct s1_ctx *c = arg;
    while (!atomic_load(&c->go)) sched_yield();
    for (int i = 0; i < 4; i++) {
        mutex_lock(&nv_rs_rmapi_lock);
        usleep(50);
        mutex_unlock(&nv_rs_rmapi_lock);
    }
    return NULL;
}
static void test_scenario_1_provider_vs_mni_overlap(struct mm_struct *mm, struct pci_dev *pdev,
                                                    struct module *mod) {
    for (int iter = 0; iter < 40; iter++) {
        struct file f = { .refcnt = 1, .tag = 100 + iter };
        struct test_priv tp = { .magic = 0x50ee7001ULL };
        struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
        g_walk_file = &f;
        g_walk_phys = pdev->bar_start[2];
        g_walk_status = 0;
        atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);
        atomic_store(&tp.delay_release_us, (iter % 2) ? 200 : 0);

        u64 tok = 0;
        assert(nv_rs_rmapi_os_lookup_user_io(0x100000, PAGE_SIZE >> 12, true, &tok) == 0 && tok != 0);
        struct nv_rs_rmapi_alloc *a = g_ledger[tok];
        struct nv_rs_io_mem_owner *owner = a->io_owner;

        struct s1_ctx ctx = { .mni = &owner->notifier, .prov = prov, .go = 0 };
        pthread_t tmni, trm;
        assert(pthread_create(&tmni, NULL, s1_mni_thread, &ctx) == 0);
        assert(pthread_create(&trm, NULL, s1_rm_contender, &ctx) == 0);
        atomic_store(&ctx.go, 1);

        assert(nv_rs_io_mem_provider_revoke(prov) == 0);
        pthread_join(tmni, NULL);
        pthread_join(trm, NULL);
        wq_flush_all(nv_rs_io_revoke_wq);
        wq_flush_all(nv_rs_ext_release_wq);

        assert(atomic_load(&tp.acquires) == 1);
        assert(atomic_load(&tp.releases) == 1);
        drop_user_token(tok);
        wq_flush_all(nv_rs_ext_release_wq);
        nv_rs_io_mem_provider_unregister(prov);
        assert(atomic_load(&f.refcnt) == 1);
    }
    (void)mm;
}

static void test_scenario_2_schedule_release_kref_orderings(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 200 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);

    /* If release finishes first, the final put must not queue it again. */
    u64 tok1 = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x100000, PAGE_SIZE >> 12, true, &tok1) == 0);
    fire_mni_invalidate(&g_ledger[tok1]->io_owner->notifier);
    wq_flush_all(nv_rs_ext_release_wq);
    assert(atomic_load(&tp.releases) == 1);
    assert(g_ledger[tok1]->io_owner->provider == NULL);
    drop_user_token(tok1);
    wq_flush_all(nv_rs_ext_release_wq);
    assert(atomic_load(&tp.releases) == 1);

    /* If the final put runs first, the queued work must keep the owner alive. */
    u64 tok2 = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x200000, PAGE_SIZE >> 12, true, &tok2) == 0);
    wq_set_paused(nv_rs_ext_release_wq, true);
    fire_mni_invalidate(&g_ledger[tok2]->io_owner->notifier);
    drop_user_token(tok2);
    wq_set_paused(nv_rs_ext_release_wq, false);
    wq_flush_all(nv_rs_ext_release_wq);
    assert(atomic_load(&tp.releases) == 2);

    assert(nv_rs_io_mem_provider_revoke(prov) == 0);
    nv_rs_io_mem_provider_unregister(prov);
}

static void s3_trigger_early_inv(struct mmu_interval_notifier *mni) {
    fire_mni_invalidate(mni);
}
static void *revoke_and_expect_drained(void *arg) {
    struct nv_rs_io_mem_provider *prov = arg;
    assert(nv_rs_io_mem_provider_revoke(prov) == 0);
    return NULL;
}

static void test_provider_drain_accounting(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 301 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    struct workqueue_struct *wq = nv_rs_ext_release_wq;
    u64 tokens[32];
    pthread_t revoker;

    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    for (size_t i = 0; i < ARRAY_SIZE(tokens); i++)
        assert(nv_rs_rmapi_os_lookup_user_io(0x100000 + i * PAGE_SIZE,
                                             PAGE_SIZE >> 12, true, &tokens[i]) == 0);

    /* Hold every release until the revoker starts flushing the full batch. */
    assert(prov->drain_wq.seq == 0);
    unsigned int flushes = atomic_load(&wq->flushes);
    wq_set_paused(wq, true);
    assert(pthread_create(&revoker, NULL, revoke_and_expect_drained, prov) == 0);
    while (atomic_load(&wq->flushes) == flushes)
        sched_yield();
    assert(atomic_load(&tp.releases) == 0);
    wq_set_paused(wq, false);
    pthread_join(revoker, NULL);
    assert(atomic_load(&tp.releases) == (int)ARRAY_SIZE(tokens));
    assert(atomic_load(&wq->flushes) - flushes == ARRAY_SIZE(tokens));
    /* Only the last lease and the end of the serialized revoke wake waiters. */
    assert(prov->drain_wq.seq == 2);
    for (size_t i = 0; i < ARRAY_SIZE(tokens); i++)
        drop_user_token(tokens[i]);
    nv_rs_io_mem_provider_unregister(prov);
}

static void test_provider_early_abort(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 302 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    /* Every abort must drop the module pin before signalling a drained provider. */
    prov->drain_wq.check_module_refs = &mod->refcnt;
    for (int step = 0; step < 3; step++) {
        u64 tok = 0;
        atomic_store(&tp.fail_acquire, step == 0);
        fail_nth_alloc = step;
        u32 status = nv_rs_rmapi_os_lookup_user_io(0x300000, PAGE_SIZE >> 12, true, &tok);
        assert(fail_nth_alloc == 0);
        assert(status == (step ? NV_RS_STATUS_NO_MEMORY : NV_RS_STATUS_INVALID_ADDRESS));
        assert(tok == 0 && prov->leases == 0 && prov->activating == 0);
        assert(atomic_load(&tp.acquires) == step && atomic_load(&tp.releases) == step);
        assert(atomic_load(&f.refcnt) == 1 && atomic_load(&mod->refcnt) == 1);
    }
    nv_rs_io_mem_provider_unregister(prov);
}

static pthread_t g_s3_rev_tid;
static struct nv_rs_io_mem_provider *g_s3_rev_arg;
static void s3_spawn_rev(struct mmu_interval_notifier *mni) {
    (void)mni;
    assert(pthread_create(&g_s3_rev_tid, NULL, revoke_and_expect_drained, g_s3_rev_arg) == 0);
    for (;;) {
        bool revoking;
        mutex_lock(&nv_rs_io_mem_provider_lock);
        revoking = g_s3_rev_arg->revoking;
        mutex_unlock(&nv_rs_io_mem_provider_lock);
        if (revoking)
            break;
        sched_yield();
    }
}
static void test_scenario_3_early_invalidate_during_activation(struct pci_dev *pdev, struct module *mod) {
    for (int point = 0; point < 3; point++) {
        struct file f = { .refcnt = 1, .tag = 300 + point };
        struct test_priv tp = { .magic = 0x50ee7001ULL };
        struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
        g_walk_file = &f;
        g_walk_phys = pdev->bar_start[2];
        g_on_after_mni_insert = (point == 0) ? s3_trigger_early_inv : NULL;
        g_on_after_read_begin = (point == 1) ? s3_trigger_early_inv : NULL;
        g_on_during_walk = (point == 2) ? s3_trigger_early_inv : NULL;

        u64 tok = 0;
        u32 rc = nv_rs_rmapi_os_lookup_user_io(0x300000, PAGE_SIZE >> 12, true, &tok);
        g_on_after_mni_insert = NULL;
        g_on_after_read_begin = NULL;
        g_on_during_walk = NULL;

        assert(rc == NV_RS_STATUS_INVALID_ADDRESS && tok == 0);
        assert(atomic_load(&tp.acquires) == 1);
        assert(atomic_load(&tp.releases) == 1);
        assert(nv_rs_io_mem_provider_revoke(prov) == 0);
        nv_rs_io_mem_provider_unregister(prov);
        assert(atomic_load(&f.refcnt) == 1);
    }

    /* Revocation must wait for an unpublished import to return its lease. */
    struct file f = { .refcnt = 1, .tag = 399 };
    struct test_priv tp = { .magic = 0x50ee7001ULL, .delay_release_us = 300 };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    g_s3_rev_arg = prov;
    g_on_during_walk = s3_spawn_rev;
    u64 tok = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x310000, PAGE_SIZE >> 12, true, &tok) == NV_RS_STATUS_INVALID_ADDRESS);
    g_on_during_walk = NULL;
    pthread_join(g_s3_rev_tid, NULL);
    assert(atomic_load(&tp.acquires) == 1 && atomic_load(&tp.releases) == 1);
    nv_rs_io_mem_provider_unregister(prov);
}

/* Observe the simulated PTE and TLB separately after notifier dispatch. */
struct s4_ctx {
    struct mmu_interval_notifier *mni;
    u64 tok;
    _Atomic int entered;
    _Atomic int returned;
    _Atomic int pte_at_return;
    _Atomic int tlb_at_return;
};
static void *s4_mni_contended_thread(void *arg) {
    struct s4_ctx *c = arg;
    atomic_store(&c->entered, 1);
    assert(fire_mni_invalidate_flags(c->mni, true) == true);
    atomic_store(&c->pte_at_return, atomic_load(&g_live_gpu_pte[c->tok]));
    atomic_store(&c->tlb_at_return, atomic_load(&g_live_gpu_tlb[c->tok]));
    atomic_store(&c->returned, 1);
    return NULL;
}

static void test_scenario_4_synchronous_mni_contract(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 400 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);
    atomic_store(&g_transient_tlb_fails, 0);

    /* A non-blockable callback must defer without touching the mapping. */
    u64 tok1 = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x400000, PAGE_SIZE >> 12, true, &tok1) == 0);
    atomic_store(&g_live_gpu_pte[tok1], 1);
    atomic_store(&g_live_gpu_tlb[tok1], 1);
    mutex_lock(&nv_rs_rmapi_lock);
    assert(fire_mni_invalidate_flags(&g_ledger[tok1]->io_owner->notifier, false) == false);
    assert(atomic_load(&g_live_gpu_pte[tok1]) == 1 && atomic_load(&g_live_gpu_tlb[tok1]) == 1);

    /* Hold the RM lock across dispatch so the blockable callback has to wait. */
    struct s4_ctx ctx = { .mni = &g_ledger[tok1]->io_owner->notifier, .tok = tok1 };
    pthread_t tmni;
    assert(pthread_create(&tmni, NULL, s4_mni_contended_thread, &ctx) == 0);
    while (!atomic_load(&ctx.entered)) sched_yield();
    usleep(15000);
    assert(atomic_load(&ctx.returned) == 0);
    assert(atomic_load(&tp.releases) == 0);
    mutex_unlock(&nv_rs_rmapi_lock);

    pthread_join(tmni, NULL);
    assert(atomic_load(&ctx.returned) == 1);
    assert(atomic_load(&ctx.pte_at_return) == 0);
    assert(atomic_load(&ctx.tlb_at_return) == 0);
    wq_flush_all(nv_rs_io_revoke_wq);
    wq_flush_all(nv_rs_ext_release_wq);
    assert(atomic_load(&tp.releases) == 1);
    drop_user_token(tok1);

    /* One failed invalidate can be retried within the callback. */
    u64 tok2 = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x410000, PAGE_SIZE >> 12, true, &tok2) == 0);
    atomic_store(&g_live_gpu_pte[tok2], 1);
    atomic_store(&g_live_gpu_tlb[tok2], 1);
    atomic_store(&g_transient_tlb_fails, 1);
    fire_mni_invalidate(&g_ledger[tok2]->io_owner->notifier);
    assert(atomic_load(&g_live_gpu_pte[tok2]) == 0);
    assert(atomic_load(&g_live_gpu_tlb[tok2]) == 0);
    wq_flush_all(nv_rs_ext_release_wq);
    assert(atomic_load(&tp.releases) == 2);
    drop_user_token(tok2);

    /* A persistent failure leaves the simulated TLB entry live after the
     * callback returns. The provider must keep the BAR reserved. */
    u64 tok3 = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x420000, PAGE_SIZE >> 12, true, &tok3) == 0);
    atomic_store(&g_live_gpu_pte[tok3], 1);
    atomic_store(&g_live_gpu_tlb[tok3], 1);
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_RETAIN);
    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_RETAIN);
    fire_mni_invalidate(&g_ledger[tok3]->io_owner->notifier);
    assert(atomic_load(&g_live_gpu_pte[tok3]) == 0);
    assert(atomic_load(&g_live_gpu_tlb[tok3]) == 1);
    assert(atomic_load(&tp.releases) == 2);
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    assert(atomic_load(&tp.releases) == 2);

    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_CLEANUP);
    assert(nv_rs_io_mem_provider_revoke(prov) == 0);
    assert(atomic_load(&g_live_gpu_tlb[tok3]) == 0);
    assert(atomic_load(&tp.releases) == 3);
    drop_user_token(tok3);
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);
    nv_rs_io_mem_provider_unregister(prov);
}

static void *s5_revoke_thread(void *arg) {
    struct nv_rs_io_mem_provider *prov = arg;
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    return NULL;
}

static void test_scenario_5_retained_pending_retry_and_file_reuse(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 500 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_RETAIN);
    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_RETAIN);

    u64 toks[24];
    for (int i = 0; i < 24; i++)
        assert(nv_rs_rmapi_os_lookup_user_io(0x500000 + (u64)i * PAGE_SIZE, PAGE_SIZE >> 12, true, &toks[i]) == 0);

    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    assert(atomic_load(&tp.acquires) == 24 && atomic_load(&tp.releases) == 0);

    /* Revocation removes the borrowed file key even while leases remain.
     * Reusing the address must select the new provider. */
    struct test_priv tp2 = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov2 = make_provider(pdev, &f, &tp2, mod);
    u64 tok_new = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x600000, PAGE_SIZE >> 12, true, &tok_new) == 0);
    assert(atomic_load(&tp2.acquires) == 1 && atomic_load(&tp.acquires) == 24);
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);
    assert(nv_rs_io_mem_provider_revoke(prov2) == 0);
    drop_user_token(tok_new);
    nv_rs_io_mem_provider_unregister(prov2);

    /* The pending list must keep the leases alive after the last user put. */
    for (int i = 0; i < 24; i++)
        drop_user_token(toks[i]);
    assert(atomic_load(&tp.releases) == 0);
    assert(nv_rs_io_mem_provider_wait_drained_timeout(prov, 10) == -ETIMEDOUT);

    /* Two concurrent provider_revoke calls over >16 retained owners must serialize cleanly
     * without ping-pong livelock. */
    {
        pthread_t tr;
        assert(pthread_create(&tr, NULL, s5_revoke_thread, prov) == 0);
        assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
        pthread_join(tr, NULL);
    }
    /* The 24 pending owners span two batches. A failed retry must visit each once. */
    atomic_store(&g_retry_decide_calls, 0);
    mutex_lock(&nv_rs_rmapi_lock);
    nv_rs_rmapi_retry_io_retire_for_gpu_checked(1, true);
    mutex_unlock(&nv_rs_rmapi_lock);
    assert(atomic_load(&g_retry_decide_calls) == 24 && atomic_load(&tp.releases) == 0);
    assert(atomic_load(&g_last_retry_quiesced) == true);

    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_CLEANUP);
    mutex_lock(&nv_rs_rmapi_lock);
    nv_rs_rmapi_retry_io_retire_for_gpu_checked(1, true);
    mutex_unlock(&nv_rs_rmapi_lock);
    assert(nv_rs_io_mem_provider_wait_drained_timeout(prov, 2000) == 0);
    assert(atomic_load(&tp.releases) == 24);
    nv_rs_io_mem_provider_unregister(prov);
}

/* Removal of two GPUs sharing one BAR. Each binding must confirm its own drain,
 * and a successful hardware drain still needs a successful RM/UVM retry. */
static void test_scenario_9_unquiesced_removal_keeps_retained_maps(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 900 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    struct device first = { .tag = 1 }, second = { .tag = 2 }, live = { .tag = 3 };
    struct nv_rs_pci a = { .dev = &first }, b = { .dev = &second };
    struct device *devices[] = { &first, &second, &first, &live, &second };
    u64 toks[4];

    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_RETAIN);
    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_RETAIN);
    for (int i = 0; i < 4; i++)
        assert(nv_rs_rmapi_os_lookup_user_io(0x900000 + (u64)i * PAGE_SIZE, PAGE_SIZE >> 12, true, &toks[i]) == 0);
    for (size_t i = 0; i < ARRAY_SIZE(maps); i++) {
        maps[i].alloc = g_ledger[toks[i % 4]];
        maps[i].dm.dev = devices[i];
        maps[i].dm.io_resource = true;
        assert(nv_rs_dma_can_unmap_dev(maps[i].alloc, &maps[i].dm));
    }
    /* The failed stop precedes any provider revocation. Only the two owners
     * mapped on this binding move to the pending list. */
    assert(!nv_rs_io_mem_pending_count);
    nv_rs_rmapi_keep_unquiesced_io_dma(&a);
    assert(nv_rs_io_mem_pending_count == 2 && a.drained);
    for (int i = 0; i < 4; i++) {
        struct nv_rs_rmapi_alloc *alloc = maps[i].alloc;
        assert(alloc->io_owner->state == ((i & 1) ? NV_RS_IO_STATE_ACTIVE : NV_RS_IO_STATE_RETAINED_PENDING));
        assert(alloc->ledger_refs == ((i & 1) ? 1 : 2));
    }
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    for (int i = 0; i < 4; i++)
        drop_user_token(toks[i]);

    nv_rs_rmapi_keep_unquiesced_io_dma(&a);
    nv_rs_rmapi_keep_unquiesced_io_dma(&a);
    nv_rs_rmapi_keep_unquiesced_io_dma(&b);
    assert(a.drained && b.drained);
    assert(maps[0].alloc->io_owner->pending_drains == 2);
    for (size_t i = 0; i < ARRAY_SIZE(maps); i++)
        assert(!nv_rs_dma_can_unmap_dev(maps[i].alloc, &maps[i].dm));
    struct nv_rs_rmapi_dma_map ram = { .dev = &first };
    assert(nv_rs_dma_can_unmap_dev(NULL, &ram));

    /* A live retry and the stop of an unrelated GPU cannot authorize either drain. */
    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_CLEANUP);
    mutex_lock(&nv_rs_rmapi_lock);
    nv_rs_rmapi_retry_io_retire_for_gpu_checked(live.tag, true);
    mutex_unlock(&nv_rs_rmapi_lock);
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    assert(atomic_load(&tp.releases) == 1 && !maps[3].alloc);
    assert(maps[0].alloc && maps[1].alloc && maps[2].alloc && maps[4].alloc);
    assert(nv_rs_io_mem_provider_wait_drained_timeout(prov, 10) == -ETIMEDOUT);

    assert(a.drained(&a));
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    assert(atomic_load(&tp.releases) == 2 && !maps[2].alloc);
    assert(maps[0].alloc && maps[4].alloc && maps[0].alloc->io_owner->pending_drains == 1);
    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_RETAIN);
    assert(!b.drained(&b));
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    assert(atomic_load(&tp.releases) == 2 && maps[0].alloc && maps[1].alloc && maps[4].alloc);
    atomic_store(&g_retry_decision, NV_RS_IO_REVOKE_CLEANUP);
    assert(nv_rs_io_mem_provider_revoke(prov) == -EBUSY);
    assert(b.drained(&b));
    assert(nv_rs_io_mem_provider_revoke(prov) == 0);
    assert(nv_rs_io_mem_provider_wait_drained_timeout(prov, 10) == 0);
    assert(atomic_load(&tp.releases) == 4);
    for (size_t i = 0; i < ARRAY_SIZE(maps); i++)
        assert(!maps[i].alloc);
    for (int i = 0; i < 4; i++)
        assert(atomic_load(&g_tok_dma_unmap_cnt[toks[i]]) == 1);
    nv_rs_io_mem_provider_unregister(prov);
}

static void test_scenario_7_page_units(struct pci_dev *pdev, struct module *mod) {
    struct file f = { .refcnt = 1, .tag = 700 };
    struct test_priv tp = { .magic = 0x50ee7001ULL };
    struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
    g_walk_file = &f;
    g_walk_phys = pdev->bar_start[2];
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);

    u64 count_4k = PAGE_SIZE >> 12; /* 1 on 4K host, 16 on 64K host */
    if (PAGE_SIZE > 4096) {
        u64 bad_tok = 0;
        assert(nv_rs_rmapi_os_lookup_user_io(0x800000, 1, true, &bad_tok) ==
               NV_RS_STATUS_INVALID_ADDRESS);
        assert(bad_tok == 0);
    }

    u64 tok = 0;
    assert(nv_rs_rmapi_os_lookup_user_io(0x800000, count_4k, true, &tok) == 0 && tok != 0);
    /* The VMA walk counts host pages even when one spans 16 GPU pages. */
    assert(atomic_load(&g_last_walk_host_count) == 1);
    struct nv_rs_io_mem_owner *owner = g_ledger[tok]->io_owner;
    assert(owner->bytes == PAGE_SIZE);

    /* DMA lookups still index the extent in 4 KiB units. */
    struct nv_rs_rmapi_dma_map dm = {
        .count = 1,
        .map_bytes = owner->bytes,
        .encoded = { 0x90000000ULL + 1ULL },
    };
    u64 dmas[32] = { 0 };
    assert(nv_rs_rmapi_io_dma_read_4k(&dm, owner, 0, count_4k, dmas, false) == 0);
    for (u64 i = 0; i < count_4k; i++)
        assert(dmas[i] == 0x90000000ULL + (i << 12));
    u64 single = 0;
    assert(nv_rs_rmapi_io_dma_read_4k(&dm, owner, count_4k - 1, 1, &single, true) == 0);
    assert(single == 0x90000000ULL + ((count_4k - 1) << 12));
    assert(nv_rs_rmapi_io_dma_read_4k(&dm, owner, count_4k, 1, &single, true) ==
           NV_RS_STATUS_INVALID_ARGUMENT);

    assert(nv_rs_io_mem_provider_revoke(prov) == 0);
    drop_user_token(tok);
    nv_rs_io_mem_provider_unregister(prov);
}

/* Race the last user put against both sources of revocation. */
struct s6_ctx {
    u64 tok;
    struct mmu_interval_notifier *mni;
    _Atomic int go;
};
static void *s6_destroy_thread(void *arg) {
    struct s6_ctx *c = arg;
    while (!atomic_load(&c->go)) sched_yield();
    drop_user_token(c->tok);
    return NULL;
}
static void *s6_mni_thread(void *arg) {
    struct s6_ctx *c = arg;
    while (!atomic_load(&c->go)) sched_yield();
    fire_mni_invalidate(c->mni);
    return NULL;
}
static void test_scenario_6_final_put_vs_revoke_storm(struct pci_dev *pdev, struct module *mod) {
    atomic_store(&g_delay_destroy_us, 150);
    atomic_store(&g_revoke_decision, NV_RS_IO_REVOKE_CLEANUP);
    for (int iter = 0; iter < 50; iter++) {
        struct file f = { .refcnt = 1, .tag = 600 + iter };
        struct test_priv tp = { .magic = 0x50ee7001ULL };
        struct nv_rs_io_mem_provider *prov = make_provider(pdev, &f, &tp, mod);
        g_walk_file = &f;
        g_walk_phys = pdev->bar_start[2];

        u64 tok = 0;
        assert(nv_rs_rmapi_os_lookup_user_io(0x700000, PAGE_SIZE >> 12, true, &tok) == 0);
        struct nv_rs_rmapi_alloc *a = g_ledger[tok];
        struct s6_ctx ctx = { .tok = tok, .mni = &a->io_owner->notifier, .go = 0 };
        pthread_t td, tm;
        assert(pthread_create(&td, NULL, s6_destroy_thread, &ctx) == 0);
        assert(pthread_create(&tm, NULL, s6_mni_thread, &ctx) == 0);
        int before = atomic_load(&g_dma_unmap_total);
        atomic_store(&ctx.go, 1);

        assert(nv_rs_io_mem_provider_revoke(prov) == 0);
        assert(atomic_load(&g_dma_unmap_total) >= before + 1);
        pthread_join(td, NULL);
        pthread_join(tm, NULL);
        wq_flush_all(nv_rs_io_revoke_wq);
        wq_flush_all(nv_rs_ext_release_wq);
        assert(atomic_load(&tp.acquires) == 1 && atomic_load(&tp.releases) == 1);
        nv_rs_io_mem_provider_unregister(prov);
    }
    atomic_store(&g_delay_destroy_us, 0);
}

/* Scenario 8: 4 importer threads across 3 independent BAR2 providers with variable
 * (bar_offset, length, writable) extents, mixed CLEANUP/RETAIN revocations, and
 * concurrent provider_revoke, MNI invalidation, token drops, and GPU retirement. */
struct s8_slot {
    struct file *file;
    u64 bar_off;
    u64 host_pages;
    bool writable;
    bool reject_rw_probe;
    u64 tok;
    u64 dma_base;
    struct mmu_interval_notifier *mni;
};

struct s8_import_ctx {
    struct pci_dev *pdev;
    struct s8_slot *slots;
    int start_idx;
    int end_idx;
    _Atomic int *go;
};

static void s8_verify_owner_dma(u64 tok, u64 expected_phys, u64 expected_bytes,
                                bool expected_w, u64 dma_base) {
    struct nv_rs_rmapi_alloc *a = g_ledger[tok];
    assert(a && a->io_owner);
    assert(a->io_owner->phys == expected_phys);
    assert(a->io_owner->bytes == expected_bytes);
    assert(a->writable == expected_w);

    u64 count_4k = expected_bytes >> 12;
    struct nv_rs_rmapi_dma_map dm = {
        .count = 1,
        .map_bytes = expected_bytes,
        .encoded = { dma_base + 1ULL },
    };
    u64 dmas[64];
    assert(count_4k > 0 && count_4k <= 64);
    assert(nv_rs_rmapi_io_dma_read_4k(&dm, a->io_owner, 0, count_4k, dmas, false) == 0);
    for (u64 k = 0; k < count_4k; k++)
        assert(dmas[k] == dma_base + (k << 12));
    u64 oob = 0;
    assert(nv_rs_rmapi_io_dma_read_4k(&dm, a->io_owner, count_4k, 1, &oob, true) ==
           NV_RS_STATUS_INVALID_ARGUMENT);
}

static void *s8_import_thread(void *arg) {
    struct s8_import_ctx *c = arg;
    tls_task.mm = g_test_mm;
    while (!atomic_load(c->go)) sched_yield();

    u64 pages_per_host = PAGE_SIZE >> 12;
    for (int i = c->start_idx; i < c->end_idx; i++) {
        struct s8_slot *s = &c->slots[i];
        u64 count_4k = s->host_pages * pages_per_host;
        u64 expected_phys = c->pdev->bar_start[2] + s->bar_off;

        tls_walk_file = s->file;
        tls_walk_phys = expected_phys;
        tls_walk_status = 0;
        tls_walk_enforce_ro = false;

        if (s->reject_rw_probe) {
            u64 bad_tok = 0;
            assert(nv_rs_rmapi_os_lookup_user_io(0x9000000ULL + (u64)i * 0x100000ULL,
                                                 count_4k, true, &bad_tok) ==
                   NV_RS_STATUS_INVALID_ADDRESS);
            assert(bad_tok == 0);
        }

        u64 tok = 0;
        assert(nv_rs_rmapi_os_lookup_user_io(0x9000000ULL + (u64)i * 0x100000ULL,
                                             count_4k, s->writable, &tok) == 0 && tok != 0);
        s->tok = tok;
        s->dma_base = 0x400000000ULL + (tok << 20);
        s->mni = &g_ledger[tok]->io_owner->notifier;
        atomic_store(&g_live_gpu_pte[tok], 1);
        atomic_store(&g_live_gpu_tlb[tok], 1);

        s8_verify_owner_dma(tok, expected_phys, s->host_pages * PAGE_SIZE,
                            s->writable, s->dma_base);
    }
    tls_walk_file = NULL;
    return NULL;
}

struct s8_rev_ctx {
    struct nv_rs_io_mem_provider *prov;
    int expected_rc;
    _Atomic int *go;
};
static void *s8_rev_thread(void *arg) {
    struct s8_rev_ctx *c = arg;
    while (!atomic_load(c->go)) sched_yield();
    int rc = nv_rs_io_mem_provider_revoke(c->prov);
    assert(rc == c->expected_rc);
    return NULL;
}

struct s8_mni_ctx {
    struct s8_slot *slots;
    int count;
    _Atomic int *go;
};
static void *s8_mni_storm_thread(void *arg) {
    struct s8_mni_ctx *c = arg;
    while (!atomic_load(c->go)) sched_yield();
    for (int i = 0; i < c->count; i += 2)
        fire_mni_invalidate(c->slots[i].mni);
    for (int i = 1; i < c->count; i += 4)
        fire_mni_invalidate(c->slots[i].mni);
    return NULL;
}

struct s8_drop_ctx {
    struct s8_slot *slots;
    int start_idx;
    int end_idx;
    int step;
    _Atomic int *go;
};
static void *s8_drop_thread(void *arg) {
    struct s8_drop_ctx *c = arg;
    while (!atomic_load(c->go)) sched_yield();
    for (int i = c->start_idx; i < c->end_idx; i += c->step) {
        u64 tok = c->slots[i].tok;
        /* In real RM/UVM, a clean final put only runs once GPU mappings are gone. */
        u32 ov = atomic_load(&g_tok_revoke_override[tok]);
        if (ov == NV_RS_IO_REVOKE_CLEANUP + 1u) {
            atomic_store(&g_live_gpu_pte[tok], 0);
            atomic_store(&g_live_gpu_tlb[tok], 0);
        }
        drop_user_token(tok);
    }
    return NULL;
}

struct s8_retry_ctx {
    _Atomic int *go;
};
static void *s8_retry_thread(void *arg) {
    struct s8_retry_ctx *c = arg;
    while (!atomic_load(c->go)) sched_yield();
    for (int k = 0; k < 4; k++) {
        mutex_lock(&nv_rs_rmapi_lock);
        nv_rs_rmapi_retry_io_retire_for_gpu_checked(1, false);
        mutex_unlock(&nv_rs_rmapi_lock);
        usleep(50);
    }
    return NULL;
}

static void test_scenario_8_variable_data_multiprovider_stress(struct pci_dev *pdev,
                                                               struct module *mod) {
    enum { NA = 32, NB = 16, NC = 16, TOTAL = NA + NB + NC };
    const u64 EXT_LEN = 0x800000ULL; /* 8 MiB per provider (32 slots * 4 * 64 KiB) */
    const u64 OFF_A = 0x000000ULL;
    const u64 OFF_B = 0x800000ULL;
    const u64 OFF_C = 0x1000000ULL;

    struct file fA = { .refcnt = 1, .tag = 801 };
    struct file fB = { .refcnt = 1, .tag = 802 };
    struct file fC = { .refcnt = 1, .tag = 803 };

    struct test_priv tpA = {
        .magic = 0x50eeA11CE0000001ULL, .expect_magic = 0x50eeA11CE0000001ULL,
        .check_bounds = true, .min_off = OFF_A, .max_end = OFF_A + EXT_LEN,
        .allow_writable = true,
    };
    struct test_priv tpB = {
        .magic = 0x50eeB0B000000002ULL, .expect_magic = 0x50eeB0B000000002ULL,
        .check_bounds = true, .min_off = OFF_B, .max_end = OFF_B + EXT_LEN,
        .allow_writable = false,
    };
    struct test_priv tpC = {
        .magic = 0x50eeC0DE00000003ULL, .expect_magic = 0x50eeC0DE00000003ULL,
        .check_bounds = true, .min_off = OFF_C, .max_end = OFF_C + EXT_LEN,
        .allow_writable = true,
    };

    struct nv_rs_io_mem_provider *provA = make_provider_range(pdev, &fA, &tpA, mod, OFF_A, EXT_LEN, true);
    struct nv_rs_io_mem_provider *provB = make_provider_range(pdev, &fB, &tpB, mod, OFF_B, EXT_LEN, false);
    struct nv_rs_io_mem_provider *provC = make_provider_range(pdev, &fC, &tpC, mod, OFF_C, EXT_LEN, true);

    struct s8_slot slots[TOTAL];
    memset(slots, 0, sizeof(slots));
    u64 want_xor_A = 0, want_len_A = 0;
    u64 want_xor_B = 0, want_len_B = 0;
    u64 want_xor_C = 0, want_len_C = 0;

    for (int i = 0; i < NA; i++) {
        u64 np = (u64)(i % 4) + 1;
        u64 off = OFF_A + (u64)i * (4ULL * PAGE_SIZE);
        bool w = (i % 2) == 0;
        slots[i] = (struct s8_slot){ .file = &fA, .bar_off = off, .host_pages = np, .writable = w };
        want_xor_A ^= mix64_acquire(off, np * PAGE_SIZE, w);
        want_len_A += np * PAGE_SIZE;
    }
    for (int i = 0; i < NB; i++) {
        u64 np = (u64)(i % 3) + 1;
        u64 off = OFF_B + (u64)i * (4ULL * PAGE_SIZE);
        slots[NA + i] = (struct s8_slot){
            .file = &fB, .bar_off = off, .host_pages = np,
            .writable = false, .reject_rw_probe = true,
        };
        want_xor_B ^= mix64_acquire(off, np * PAGE_SIZE, false);
        want_len_B += np * PAGE_SIZE;
    }
    for (int i = 0; i < NC; i++) {
        u64 np = (u64)(i % 4) + 1;
        u64 off = OFF_C + (u64)i * (4ULL * PAGE_SIZE);
        bool w = (i % 3) != 0;
        slots[NA + NB + i] = (struct s8_slot){ .file = &fC, .bar_off = off, .host_pages = np, .writable = w };
        want_xor_C ^= mix64_acquire(off, np * PAGE_SIZE, w);
        want_len_C += np * PAGE_SIZE;
    }

    /* Phase 1: 4 threads concurrently import variable-offset/size/RW slots across all 3 providers. */
    _Atomic int go1 = 0;
    pthread_t imp[4];
    struct s8_import_ctx ictx[4];
    for (int t = 0; t < 4; t++) {
        ictx[t] = (struct s8_import_ctx){
            .pdev = pdev, .slots = slots,
            .start_idx = t * (TOTAL / 4), .end_idx = (t + 1) * (TOTAL / 4),
            .go = &go1,
        };
        assert(pthread_create(&imp[t], NULL, s8_import_thread, &ictx[t]) == 0);
    }
    atomic_store(&go1, 1);
    for (int t = 0; t < 4; t++)
        pthread_join(imp[t], NULL);

    assert(atomic_load(&tpA.acquires) == NA && atomic_load(&tpA.releases) == 0);
    assert(atomic_load(&tpB.acquires) == NB && atomic_load(&tpB.releases) == 0);
    assert(atomic_load(&tpC.acquires) == NC && atomic_load(&tpC.releases) == 0);
    assert(atomic_load(&tpA.acq_xor) == want_xor_A && atomic_load(&tpA.acq_len_sum) == want_len_A);
    assert(atomic_load(&tpB.acq_xor) == want_xor_B && atomic_load(&tpB.acq_len_sum) == want_len_B);
    assert(atomic_load(&tpC.acq_xor) == want_xor_C && atomic_load(&tpC.acq_len_sum) == want_len_C);

    /* Phase 2: Mixed per-token CLEANUP (even) vs RETAIN (odd) on Provider A under 4-thread storm. */
    for (int i = 0; i < NA; i++) {
        u64 tok = slots[i].tok;
        if (i % 2 == 0) {
            atomic_store(&g_tok_revoke_override[tok], NV_RS_IO_REVOKE_CLEANUP + 1u);
            atomic_store(&g_tok_retry_override[tok], NV_RS_IO_REVOKE_CLEANUP + 1u);
        } else {
            atomic_store(&g_tok_revoke_override[tok], NV_RS_IO_REVOKE_RETAIN + 1u);
            atomic_store(&g_tok_retry_override[tok], NV_RS_IO_REVOKE_RETAIN + 1u);
        }
    }
    for (int i = NA; i < TOTAL; i++) {
        atomic_store(&g_tok_revoke_override[slots[i].tok], NV_RS_IO_REVOKE_CLEANUP + 1u);
        atomic_store(&g_tok_retry_override[slots[i].tok], NV_RS_IO_REVOKE_CLEANUP + 1u);
    }

    _Atomic int go2 = 0;
    struct s8_rev_ctx r1 = { .prov = provA, .expected_rc = -EBUSY, .go = &go2 };
    struct s8_rev_ctx r2 = { .prov = provA, .expected_rc = -EBUSY, .go = &go2 };
    struct s8_mni_ctx m1 = { .slots = slots, .count = NA, .go = &go2 };
    /* Drop even (CLEANUP) tokens concurrently with 2 revokers + MNI storm; odd (RETAIN)
     * tokens are dropped in Phase 3/4 after entering RETAINED_PENDING (exercising KEEP_PENDING). */
    struct s8_drop_ctx d1 = { .slots = slots, .start_idx = 0, .end_idx = NA, .step = 2, .go = &go2 };
    pthread_t tr1, tr2, tm1, td1;
    assert(pthread_create(&tr1, NULL, s8_rev_thread, &r1) == 0);
    assert(pthread_create(&tr2, NULL, s8_rev_thread, &r2) == 0);
    assert(pthread_create(&tm1, NULL, s8_mni_storm_thread, &m1) == 0);
    assert(pthread_create(&td1, NULL, s8_drop_thread, &d1) == 0);
    atomic_store(&go2, 1);
    pthread_join(tr1, NULL);
    pthread_join(tr2, NULL);
    pthread_join(tm1, NULL);
    pthread_join(td1, NULL);
    wq_flush_all(nv_rs_io_revoke_wq);
    wq_flush_all(nv_rs_ext_release_wq);

    assert(atomic_load(&tpA.releases) == NA / 2);
    for (int i = 0; i < NA; i++) {
        u64 tok = slots[i].tok;
        if (i % 2 == 0) {
            assert(atomic_load(&g_tok_dma_unmap_cnt[tok]) == 1);
            assert(atomic_load(&g_live_gpu_tlb[tok]) == 0);
        } else {
            assert(atomic_load(&g_tok_dma_unmap_cnt[tok]) == 0);
            assert(atomic_load(&g_live_gpu_tlb[tok]) == 1);
        }
    }
    /* Providers B and C must remain unaffected. */
    assert(atomic_load(&tpB.releases) == 0 && atomic_load(&tpC.releases) == 0);
    for (int i = NA; i < TOTAL; i++) {
        u64 tok = slots[i].tok;
        assert(atomic_load(&g_tok_dma_unmap_cnt[tok]) == 0);
        assert(atomic_load(&g_live_gpu_pte[tok]) == 1);
        assert(atomic_load(&g_live_gpu_tlb[tok]) == 1);
        s8_verify_owner_dma(tok, pdev->bar_start[2] + slots[i].bar_off,
                            slots[i].host_pages * PAGE_SIZE, slots[i].writable, slots[i].dma_base);
    }

    /* Dropping RETAINED_PENDING tokens must keep their leases held (KEEP_PENDING). */
    for (int i = 1; i < NA; i += 2)
        drop_user_token(slots[i].tok);
    assert(atomic_load(&tpA.releases) == NA / 2);

    /* Phase 3: Selective half-retry of A's retained tokens (i % 4 == 1) racing provider_revoke. */
    for (int i = 1; i < NA; i += 4)
        atomic_store(&g_tok_retry_override[slots[i].tok], NV_RS_IO_REVOKE_CLEANUP + 1u);

    _Atomic int go3 = 0;
    struct s8_rev_ctx r3 = { .prov = provA, .expected_rc = -EBUSY, .go = &go3 };
    struct s8_retry_ctx rt3 = { .go = &go3 };
    pthread_t tr3, trt3;
    assert(pthread_create(&tr3, NULL, s8_rev_thread, &r3) == 0);
    assert(pthread_create(&trt3, NULL, s8_retry_thread, &rt3) == 0);
    atomic_store(&go3, 1);
    pthread_join(tr3, NULL);
    pthread_join(trt3, NULL);
    wq_flush_all(nv_rs_ext_release_wq);

    assert(atomic_load(&tpA.releases) == (NA * 3) / 4);
    for (int i = 0; i < NA; i++) {
        u64 tok = slots[i].tok;
        bool should_be_drained = (i % 2 == 0) || (i % 4 == 1);
        assert(atomic_load(&g_tok_dma_unmap_cnt[tok]) == (should_be_drained ? 1 : 0));
        assert(atomic_load(&g_live_gpu_tlb[tok]) == (should_be_drained ? 0 : 1));
    }
    assert(atomic_load(&tpB.releases) == 0 && atomic_load(&tpC.releases) == 0);

    /* Phase 4: Release remaining A tokens, concurrently revoke B, confirm C intact, then drain C. */
    for (int i = 3; i < NA; i += 4)
        atomic_store(&g_tok_retry_override[slots[i].tok], NV_RS_IO_REVOKE_CLEANUP + 1u);

    _Atomic int go4 = 0;
    struct s8_rev_ctx ra1 = { .prov = provA, .expected_rc = 0, .go = &go4 };
    struct s8_rev_ctx ra2 = { .prov = provA, .expected_rc = 0, .go = &go4 };
    struct s8_rev_ctx rb1 = { .prov = provB, .expected_rc = 0, .go = &go4 };
    struct s8_rev_ctx rb2 = { .prov = provB, .expected_rc = 0, .go = &go4 };
    struct s8_drop_ctx db = { .slots = slots, .start_idx = NA, .end_idx = NA + NB / 2, .step = 1, .go = &go4 };
    pthread_t ta1, ta2, tb1, tb2, tdb;
    assert(pthread_create(&ta1, NULL, s8_rev_thread, &ra1) == 0);
    assert(pthread_create(&ta2, NULL, s8_rev_thread, &ra2) == 0);
    assert(pthread_create(&tb1, NULL, s8_rev_thread, &rb1) == 0);
    assert(pthread_create(&tb2, NULL, s8_rev_thread, &rb2) == 0);
    assert(pthread_create(&tdb, NULL, s8_drop_thread, &db) == 0);
    atomic_store(&go4, 1);
    pthread_join(ta1, NULL);
    pthread_join(ta2, NULL);
    pthread_join(tb1, NULL);
    pthread_join(tb2, NULL);
    pthread_join(tdb, NULL);
    wq_flush_all(nv_rs_io_revoke_wq);
    wq_flush_all(nv_rs_ext_release_wq);

    for (int i = NA + NB / 2; i < NA + NB; i++)
        drop_user_token(slots[i].tok);
    assert(atomic_load(&tpA.releases) == NA);
    assert(atomic_load(&tpB.releases) == NB);
    for (int i = 0; i < NA + NB; i++) {
        assert(atomic_load(&g_tok_dma_unmap_cnt[slots[i].tok]) == 1);
        assert(atomic_load(&g_live_gpu_tlb[slots[i].tok]) == 0);
    }

    /* Provider C must remain untouched. */
    assert(atomic_load(&tpC.releases) == 0);
    for (int i = NA + NB; i < TOTAL; i++) {
        u64 tok = slots[i].tok;
        assert(atomic_load(&g_tok_dma_unmap_cnt[tok]) == 0);
        assert(atomic_load(&g_live_gpu_pte[tok]) == 1);
        assert(atomic_load(&g_live_gpu_tlb[tok]) == 1);
        s8_verify_owner_dma(tok, pdev->bar_start[2] + slots[i].bar_off,
                            slots[i].host_pages * PAGE_SIZE, slots[i].writable, slots[i].dma_base);
    }

    assert(nv_rs_io_mem_provider_revoke(provC) == 0);
    for (int i = NA + NB; i < TOTAL; i++)
        drop_user_token(slots[i].tok);
    wq_flush_all(nv_rs_io_revoke_wq);
    wq_flush_all(nv_rs_ext_release_wq);
    assert(atomic_load(&tpC.releases) == NC);
    for (int i = NA + NB; i < TOTAL; i++)
        assert(atomic_load(&g_tok_dma_unmap_cnt[slots[i].tok]) == 1);

    nv_rs_io_mem_provider_unregister(provA);
    nv_rs_io_mem_provider_unregister(provB);
    nv_rs_io_mem_provider_unregister(provC);
    assert(atomic_load(&fA.refcnt) == 1);
    assert(atomic_load(&fB.refcnt) == 1);
    assert(atomic_load(&fC.refcnt) == 1);
}

int main(void) {
    struct mm_struct mm = { .mm_count = 1 };
    pthread_mutex_init(&mm.mmap_lock, NULL);
    pthread_mutex_init(&mm.mni_lock, NULL);
    pthread_cond_init(&mm.mni_cond, NULL);
    INIT_LIST_HEAD(&mm.mni_list);
    g_test_mm = &mm;
    tls_task.mm = &mm;

    struct pci_dev pdev = {
        .refcnt = 1,
        .bar_start = { [2] = 0x81000000ULL },
        .bar_len = { [2] = 0x2000000ULL },
        .bar_active = true,
    };
    struct module mod = { .refcnt = 1 };

    nv_rs_rmapi_alloc_lock.kind = 1;
    nv_rs_io_mem_provider_lock.kind = 2;
    nv_rs_ext_release_wq = wq_create();
    nv_rs_io_revoke_wq = wq_create();

    test_scenario_1_provider_vs_mni_overlap(&mm, &pdev, &mod);
    test_scenario_2_schedule_release_kref_orderings(&pdev, &mod);
    test_provider_drain_accounting(&pdev, &mod);
    test_provider_early_abort(&pdev, &mod);
    test_scenario_3_early_invalidate_during_activation(&pdev, &mod);
    test_scenario_4_synchronous_mni_contract(&pdev, &mod);
    test_scenario_5_retained_pending_retry_and_file_reuse(&pdev, &mod);
    test_scenario_6_final_put_vs_revoke_storm(&pdev, &mod);
    test_scenario_7_page_units(&pdev, &mod);
    test_scenario_8_variable_data_multiprovider_stress(&pdev, &mod);
    test_scenario_9_unquiesced_removal_keeps_retained_maps(&pdev, &mod);

    wq_destroy(nv_rs_io_revoke_wq);
    wq_destroy(nv_rs_ext_release_wq);
    assert(atomic_load(&mm.mm_count) == 1);
    assert(atomic_load(&pdev.refcnt) == 1);
    assert(atomic_load(&mod.refcnt) == 1);
    assert(atomic_load(&live_allocs) == 0);
    printf("peer_io_mem_lifecycle (PAGE_SIZE=%llu): all lifecycle scenarios passed\n",
           (unsigned long long)PAGE_SIZE);
    return 0;
}
"""


class RmapiIoMemLifecycleStressTests(unittest.TestCase):
    def test_multithreaded_lifecycle_ownership_and_deadlock_freedom(self):
        c_src = RMAPI_NODE_C.read_text(encoding="utf-8")
        h_src = IO_PROVIDER_H.read_text(encoding="utf-8")
        rs_src = MEMORY_RS.read_text(encoding="utf-8")

        provider_block = extract_c_block(
            c_src,
            r"^struct nv_rs_io_mem_provider \{",
            r"^static void nv_rs_io_mem_revoke_work_fn\(.*?\n\}",
        )
        extracted_fns = [
            provider_block,
            extract_c_function(c_src, "nv_rs_rmapi_alloc_destroy_io"),
            extract_c_function(c_src, "nv_rs_io_mem_provider_register"),
            extract_c_function(c_src, "nv_rs_io_mem_provider_revoke"),
            extract_c_function(c_src, "nv_rs_io_mem_provider_wait_drained_timeout"),
            extract_c_function(c_src, "nv_rs_io_mem_provider_unregister"),
            extract_c_function(c_src, "nv_rs_rmapi_revoke_io_owner"),
            extract_c_function(c_src, "nv_rs_io_mem_retry_pending"),
            extract_c_function(c_src, "nv_rs_rmapi_retry_io_retire_for_gpu_checked"),
            extract_c_function(c_src, "nv_rs_rmapi_retry_single_io_owner"),
            extract_c_function(c_src, "nv_rs_io_mem_mni_invalidate"),
            "static const struct mmu_interval_notifier_ops nv_rs_io_mem_mni_ops = { .invalidate = nv_rs_io_mem_mni_invalidate };",
            extract_c_function(c_src, "nv_rs_rmapi_os_lookup_user_io"),
            extract_c_function(c_src, "nv_rs_rmapi_io_dma_read_4k"),
            extract_c_function(c_src, "nv_rs_dma_can_unmap_dev"),
            extract_c_function(c_src, "nv_rs_io_mem_hold_locked"),
            extract_c_function(c_src, "nv_rs_io_mem_keep_retained_for_dev"),
            extract_c_function(c_src, "nv_rs_rmapi_peer_io_drained"),
            extract_c_function(c_src, "nv_rs_rmapi_keep_unquiesced_io_dma"),
        ]
        # The host harness supplies the kernel types.
        h_clean = re.sub(r"^#include\s+<linux/types\.h>\s*$", "", h_src, flags=re.M)
        program = (
            C_HARNESS_PREFIX
            .replace("PROVIDER_HEADER", h_clean)
            .replace("EXTRACTED_PROD_C", "\n\n".join(extracted_fns))
            + "\n"
            + C_HARNESS_TESTS
        )

        rust_shim = rust_owner_fixture(rs_src)
        rustc = os.environ.get("RUSTC", "rustc")

        with tempfile.TemporaryDirectory(prefix="peer_io_lifecycle_") as tmp:
            tmp_path = Path(tmp)
            rs_file = tmp_path / "io_state.rs"
            rs_obj = tmp_path / "libio_state.a"
            c_file = tmp_path / "io_lifecycle_stress.c"
            exe = tmp_path / "io_lifecycle_stress"
            rs_file.write_text(rust_shim, encoding="utf-8")
            c_file.write_text(program, encoding="utf-8")

            subprocess.run(
                [rustc, "--edition=2024", "--crate-type=staticlib", str(rs_file), "-o", str(rs_obj)],
                check=True,
                timeout=COMPILE_TIMEOUT,
            )
            asan_flags = []
            probe_c = tmp_path / "asan_check.c"
            probe_bin = tmp_path / "asan_check"
            probe_c.write_text("int main(void) { return 0; }\n", encoding="utf-8")
            chk = subprocess.run(
                [*cc_cmd(), "-fsanitize=address,undefined", str(probe_c), "-o", str(probe_bin)],
                capture_output=True,
                timeout=30,
            )
            if chk.returncode == 0:
                asan_flags = ["-fsanitize=address,undefined", "-fno-omit-frame-pointer"]

            for page_shift in (12, 16):
                exe = tmp_path / f"io_lifecycle_stress_{page_shift}"
                subprocess.run(
                    [
                        *cc_cmd(),
                        "-std=gnu11",
                        "-UNDEBUG",
                        f"-DPAGE_SHIFT={page_shift}u",
                        "-O1",
                        "-g",
                        *asan_flags,
                        "-Wall",
                        "-Wextra",
                        "-Werror",
                        "-Wno-unused-function",
                        "-Wno-unused-parameter",
                        "-pthread",
                        str(c_file),
                        str(rs_obj),
                        "-lpthread",
                        "-o",
                        str(exe),
                    ],
                    check=True,
                    timeout=COMPILE_TIMEOUT,
                )
                run_probe(exe, f"peer_io_mem_lifecycle_{page_shift}", timeout=60)

    def test_provider_wait_predicates_do_not_sleep(self):
        # wait_event*() evaluates its condition after setting the task state, so the condition
        # must not take a mutex (CONFIG_DEBUG_ATOMIC_SLEEP warns). The lock is taken after the wait.
        c_src = RMAPI_NODE_C.read_text(encoding="utf-8")
        for name in (
            "nv_rs_io_mem_provider_revoke",
            "nv_rs_io_mem_provider_wait_drained_timeout",
        ):
            fn = extract_c_function(c_src, name)
            waits = list(re.finditer(r"\bwait_event(?:_timeout)?\(", fn))
            self.assertTrue(waits, name)
            for m in waits:
                idx, depth = m.end(), 1
                while depth:
                    depth += {"(": 1, ")": -1}.get(fn[idx], 0)
                    idx += 1
                self.assertNotIn("mutex_lock", fn[m.end() : idx], name)
                self.assertIn("mutex_lock(&nv_rs_io_mem_provider_lock)", fn[idx:], name)

    def test_os_lock_user_pages_fast_rejects_io_vma_without_alloc_or_budget(self):
        c_src = RMAPI_NODE_C.read_text(encoding="utf-8")
        fn = extract_c_function(c_src, "nv_rs_rmapi_os_lock_user_pages")
        program = FAST_REJECT_HARNESS.replace("EXTRACTED_LOCK_FN", fn)
        with tempfile.TemporaryDirectory(prefix="peer_io_fast_reject_") as tmp:
            tmp_path = Path(tmp)
            c_file = tmp_path / "fast_reject.c"
            exe = tmp_path / "fast_reject"
            c_file.write_text(program, encoding="utf-8")
            subprocess.run(
                [
                    *cc_cmd(),
                    "-std=gnu11",
                    "-UNDEBUG",
                    "-O1",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wno-unused-function",
                    "-Wno-unused-parameter",
                    str(c_file),
                    "-o",
                    str(exe),
                ],
                check=True,
                timeout=COMPILE_TIMEOUT,
            )
            run_probe(exe, "peer_io_fast_reject", timeout=30)

    def test_kernel_probes_distinguish_pte_signatures_and_optional_pfnmap_mask(self):
        # Parse the production Make conditions, including branches skipped on this host.
        with tempfile.TemporaryDirectory(prefix="peer_io_probes_") as tmp:
            root = Path(tmp)
            headers = root / "include/linux"
            headers.mkdir(parents=True)
            (root / "Makefile").write_text(
                f"include {ROOT}/kernel-open/compat_probes.mk\n"
                "flags:\n\t@echo $(ccflags-y)\n",
                encoding="utf-8",
            )
            pte = "int follow_pte(struct %s *arg, unsigned long addr, pte_t **pte, spinlock_t **ptl);\n"
            pfn = "int follow_pfn(struct vm_area_struct *vma, unsigned long addr, unsigned long *pfn);\n"
            pfnmap = (
                "struct follow_pfnmap_args {\n    unsigned long pfn;\n%s};\n"
                "int follow_pfnmap_start(struct follow_pfnmap_args *args);\n"
                "void follow_pfnmap_end(struct follow_pfnmap_args *args);\n"
            )
            for header, exports, expected in (
                (pte % "mm_struct" + pfn, "follow_pte follow_pfn", {"HAVE_FOLLOW_PTE", "HAVE_FOLLOW_PFN"}),
                (pte.replace("struct %s", "\n    struct %s") % "vm_area_struct",
                 "follow_pte", {"HAVE_FOLLOW_PTE", "FOLLOW_PTE_ARG1_VMA"}),
                (pfnmap % "", "follow_pfnmap_start", set()),
                (pfnmap % "", "follow_pfnmap_start follow_pfnmap_end", {"HAVE_FOLLOW_PFNMAP_START"}),
                (pfnmap % "    unsigned long addr_mask;\n", "follow_pfnmap_start follow_pfnmap_end",
                 {"HAVE_FOLLOW_PFNMAP_START", "HAVE_FOLLOW_PFNMAP_ADDR_MASK"}),
            ):
                with self.subTest(header=header, exports=exports):
                    (headers / "mm.h").write_text(header, encoding="utf-8")
                    (root / "Module.symvers").write_text(exports, encoding="utf-8")
                    flags = subprocess.run(
                        ["make", "-s", "flags", "srctree=.", "objtree=.", "SRCARCH=x86"],
                        cwd=root, capture_output=True, text=True, timeout=COMPILE_TIMEOUT,
                    )
                    self.assertEqual(flags.returncode, 0, flags.stderr)
                    self.assertEqual(
                        {flag.removeprefix("-DNV_RS_") for flag in flags.stdout.split() if "FOLLOW_" in flag},
                        expected,
                    )

    def test_pfn_span_walk_skips_huge_pfnmaps_and_batches_pmd_ptes(self):
        c_src = RMAPI_NODE_C.read_text(encoding="utf-8")
        walk_code = "\n\n".join(
            [
                extract_c_function(c_src, "nv_rs_pfn_has_page_backing"),
                extract_c_function(c_src, "nv_rs_follow_pfn_span"),
                extract_c_function(c_src, "nv_rs_io_mem_walk_vma_locked"),
            ]
        )
        program = PFN_WALK_HARNESS.replace("EXTRACTED_WALK_C", walk_code)
        with tempfile.TemporaryDirectory(prefix="peer_io_pfn_walk_") as tmp:
            tmp_path = Path(tmp)
            c_file = tmp_path / "pfn_walk.c"
            c_file.write_text(program, encoding="utf-8")
            for mode, page_shift in (
                ("MODE_PFNMAP", 12),
                ("MODE_PFNMAP", 16),
                ("MODE_PFNMAP_NO_MASK", 12),
                ("MODE_FOLLOW_PTE", 12),
                ("MODE_FOLLOW_PTE", 16),
                ("MODE_FOLLOW_PFN", 12),
                ("MODE_NO_WALKER", 12),
            ):
                exe = tmp_path / f"pfn_walk_{mode}_{page_shift}"
                subprocess.run(
                    [
                        *cc_cmd(),
                        "-std=gnu11",
                        "-UNDEBUG",
                        "-O2",
                        f"-D{mode}=1",
                        f"-DPAGE_SHIFT={page_shift}u",
                        "-Wall",
                        "-Wextra",
                        "-Werror",
                        "-Wno-unused-function",
                        "-Wno-unused-parameter",
                        str(c_file),
                        "-o",
                        str(exe),
                    ],
                    check=True,
                    timeout=COMPILE_TIMEOUT,
                )
                run_probe(exe, f"peer_io_pfn_walk_{mode}_{page_shift}", timeout=30)

    def test_lookup_user_io_without_mmu_notifier_preserves_invalid_address(self):
        c_src = RMAPI_NODE_C.read_text(encoding="utf-8")
        fns = "\n\n".join(
            [
                extract_c_function(c_src, "nv_rs_pfn_has_page_backing"),
                extract_c_function(c_src, "nv_rs_follow_pfn_span"),
                extract_c_function(c_src, "nv_rs_io_mem_walk_vma_locked"),
                extract_c_function(c_src, "nv_rs_rmapi_os_lookup_user_io"),
            ]
        )
        harness = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define PAGE_SHIFT 12u
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1UL))
#define NV_RS_GPU_PAGE_SHIFT 12u
#define NV_RS_GPU_PAGE_SIZE (1ULL << NV_RS_GPU_PAGE_SHIFT)
#define U64_MAX UINT64_MAX
#define VM_IO 0x4000UL
#define VM_PFNMAP 0x0400UL
#define VM_READ 0x1UL
#define VM_WRITE 0x2UL
#define IORESOURCE_SYSTEM_RAM 1u
#define IORES_DESC_NONE 0u
#define REGION_DISJOINT 0
#define CONFIG_MMU_NOTIFIER 0
#define IS_ENABLED(x) (x)
#define NV_RS_HAVE_FOLLOW_PFNMAP_START 1
#define NV_RS_STATUS_INVALID_ADDRESS 0x1eu
#define NV_RS_STATUS_INVALID_ARGUMENT 0x1fu
#define NV_RS_STATUS_NOT_SUPPORTED 0x56u
#define min(a, b) ((a) < (b) ? (a) : (b))
struct file { int refs; };
struct mm_struct { struct vm_area_struct *vma; };
struct task_struct { struct mm_struct *mm; };
struct vm_area_struct {
    unsigned long vm_start, vm_end, vm_flags;
    struct file *vm_file;
    struct mm_struct *vm_mm;
};
struct follow_pfnmap_args {
    struct vm_area_struct *vma;
    unsigned long address;
    unsigned long pfn;
    bool writable;
};
static struct task_struct g_task;
#define current (&g_task)
static int g_region_rc = REGION_DISJOINT;
static inline void mmap_read_lock(struct mm_struct *mm) { (void)mm; }
static inline void mmap_read_unlock(struct mm_struct *mm) { (void)mm; }
static inline struct file *get_file(struct file *f) { f->refs++; return f; }
static inline void fput(struct file *f) { assert(f->refs > 0); f->refs--; }
static inline void cond_resched(void) {}
static inline bool nv_rs_vma_is_own_driver(const struct vm_area_struct *v) { return !v->vm_file; }
static inline bool pfn_valid(unsigned long pfn) { (void)pfn; return false; }
static inline int region_intersects(u64 start, u64 len, u32 flags, u32 desc) {
    (void)start; (void)len; (void)flags; (void)desc;
    return g_region_rc;
}
static struct vm_area_struct *find_vma_intersection(struct mm_struct *mm, unsigned long start,
                                                    unsigned long end) {
    struct vm_area_struct *v = mm->vma;
    if (v && v->vm_start < end && v->vm_end > start)
        return v;
    return NULL;
}
static int follow_pfnmap_start(struct follow_pfnmap_args *a) {
    a->pfn = 0x100000UL + ((a->address - a->vma->vm_start) >> PAGE_SHIFT);
    a->writable = true;
    return 0;
}
static void follow_pfnmap_end(struct follow_pfnmap_args *a) { (void)a; }
""" + fns + r"""
int main(void) {
    struct file f = { .refs = 1 };
    struct vm_area_struct vma = {
        .vm_start = 0x10000000UL,
        .vm_end = 0x10010000UL,
        .vm_flags = VM_IO | VM_PFNMAP | VM_READ | VM_WRITE,
        .vm_file = &f,
    };
    struct mm_struct mm = { .vma = &vma };
    u64 tok = 99;
    vma.vm_mm = &mm;
    g_task.mm = &mm;

    /* Unmapped range preserves NV_ERR_INVALID_ADDRESS (0x1e). */
    assert(nv_rs_rmapi_os_lookup_user_io(0x20000000ULL, 1, true, &tok) == NV_RS_STATUS_INVALID_ADDRESS);
    assert(tok == 0 && f.refs == 1);

    /* Valid VM_IO | VM_PFNMAP non-RAM range fails closed with NV_ERR_NOT_SUPPORTED (0x56). */
    assert(nv_rs_rmapi_os_lookup_user_io(0x10000000ULL, 1, true, &tok) == NV_RS_STATUS_NOT_SUPPORTED);
    assert(tok == 0 && f.refs == 1);

    /* System RAM PFN range preserves NV_ERR_INVALID_ADDRESS (0x1e). */
    g_region_rc = 1;
    assert(nv_rs_rmapi_os_lookup_user_io(0x10000000ULL, 1, true, &tok) == NV_RS_STATUS_INVALID_ADDRESS);
    assert(tok == 0 && f.refs == 1);
    return 0;
}
"""
        with tempfile.TemporaryDirectory(prefix="peer_io_no_mni_") as tmp:
            tmp_path = Path(tmp)
            c_file = tmp_path / "no_mni.c"
            exe = tmp_path / "no_mni"
            c_file.write_text(harness, encoding="utf-8")
            subprocess.run(
                [
                    *cc_cmd(),
                    "-std=gnu11",
                    "-UNDEBUG",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wdeclaration-after-statement",
                    "-Wno-unused-function",
                    "-Wno-unused-parameter",
                    str(c_file),
                    "-o",
                    str(exe),
                ],
                check=True,
                timeout=COMPILE_TIMEOUT,
            )
            run_probe(exe, "peer_io_no_mni", timeout=30)


PFN_WALK_HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef uint32_t u32;
typedef uint64_t u64;
#ifndef PAGE_SHIFT
#define PAGE_SHIFT 12u
#endif
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1UL))
#define PMD_SHIFT 21u
#define PMD_SIZE (1UL << PMD_SHIFT)
#define PMD_MASK (~(PMD_SIZE - 1UL))
#define U64_MAX UINT64_MAX
#define VM_IO 0x4000UL
#define VM_PFNMAP 0x0400UL
#define VM_READ 0x1UL
#define VM_WRITE 0x2UL
#define NV_RS_STATUS_INVALID_ADDRESS 0x1eU
#define NV_RS_STATUS_NOT_SUPPORTED 0x56U
#define min(a, b) ((a) < (b) ? (a) : (b))

struct file { int refs; };
struct mm_struct { struct vm_area_struct *vma; };
struct vm_area_struct {
    unsigned long vm_start, vm_end, vm_flags;
    struct mm_struct *vm_mm;
    struct file *vm_file;
};
typedef struct { u64 val; } pte_t;
typedef int spinlock_t;

static u64 g_walks, g_ram_pfn = U64_MAX;
#define BASE_PFN 0x80000ULL
static unsigned long g_vma_start = 0x10000000UL;
static struct file *get_file(struct file *f) { f->refs++; return f; }
static struct vm_area_struct *find_vma_intersection(struct mm_struct *mm, unsigned long s, unsigned long e) {
    (void)e;
    if (mm->vma && mm->vma->vm_end > s && mm->vma->vm_start <= s) return mm->vma;
    return NULL;
}
static bool nv_rs_vma_is_own_driver(struct vm_area_struct *vma) { (void)vma; return false; }
static void cond_resched(void) {}
static bool pfn_valid(unsigned long pfn) { return (u64)pfn == g_ram_pfn; }

#ifdef MODE_PFNMAP
#define NV_RS_HAVE_FOLLOW_PFNMAP_START 1
#define NV_RS_HAVE_FOLLOW_PFNMAP_ADDR_MASK 1
struct follow_pfnmap_args {
    struct vm_area_struct *vma;
    unsigned long address;
    unsigned long pfn;
    unsigned long addr_mask;
    bool writable;
};
static unsigned long g_addr_mask = PMD_MASK;
static bool g_pfnmap_writable = true;
static u64 g_discontig_addr = U64_MAX;
static int follow_pfnmap_start(struct follow_pfnmap_args *args) {
    g_walks++;
    args->pfn = BASE_PFN + ((args->address - g_vma_start) >> PAGE_SHIFT);
    if (args->address >= g_discontig_addr)
        args->pfn += 7;
    args->addr_mask = g_addr_mask;
    args->writable = g_pfnmap_writable;
    return 0;
}
static void follow_pfnmap_end(struct follow_pfnmap_args *args) { (void)args; }
#endif

#ifdef MODE_PFNMAP_NO_MASK
#define NV_RS_HAVE_FOLLOW_PFNMAP_START 1
struct follow_pfnmap_args {
    struct vm_area_struct *vma;
    unsigned long address;
    unsigned long pfn;
    bool writable;
};
static int follow_pfnmap_start(struct follow_pfnmap_args *args) {
    g_walks++;
    args->pfn = BASE_PFN + ((args->address - g_vma_start) >> PAGE_SHIFT);
    args->writable = true;
    return 0;
}
static void follow_pfnmap_end(struct follow_pfnmap_args *args) { (void)args; }
#endif

#ifdef MODE_FOLLOW_PFN
#define NV_RS_HAVE_FOLLOW_PFN 1
static int follow_pfn(struct vm_area_struct *vma, unsigned long address, unsigned long *pfn) {
    g_walks++;
    *pfn = BASE_PFN + ((address - vma->vm_start) >> PAGE_SHIFT);
    return 0;
}
#endif

#ifdef MODE_FOLLOW_PTE
#define NV_RS_HAVE_FOLLOW_PTE 1
#define NV_RS_FOLLOW_PTE_ARG1_VMA 1
#define NV_RS_HAVE_PTEP_GET 1
static pte_t *g_ptes;
static spinlock_t g_ptl;
static inline pte_t ptep_get(pte_t *ptep) { return *ptep; }
static inline bool pte_present(pte_t pte) { return (pte.val & 1ULL) != 0; }
static inline bool pte_write(pte_t pte) { return (pte.val & 2ULL) != 0; }
static inline unsigned long pte_pfn(pte_t pte) { return (unsigned long)(pte.val >> 12); }
static int follow_pte(struct vm_area_struct *vma, unsigned long address, pte_t **ptepp, spinlock_t **ptlp) {
    (void)vma;
    g_walks++;
    unsigned long idx = (address - g_vma_start) >> PAGE_SHIFT;
    if (!pte_present(g_ptes[idx]))
        return -EINVAL;
    *ptepp = &g_ptes[idx];
    *ptlp = &g_ptl;
    return 0;
}
static void pte_unmap_unlock(pte_t *ptep, spinlock_t *ptl) { (void)ptep; (void)ptl; }
#endif

EXTRACTED_WALK_C

int main(void) {
    const u64 PAGES_PER_PMD = PMD_SIZE >> PAGE_SHIFT;
    const u64 TOTAL_PAGES = 4 * PAGES_PER_PMD; /* 8 MiB */
    struct file f = { .refs = 1 };
    struct vm_area_struct vma = {
        .vm_start = g_vma_start,
        .vm_end = g_vma_start + (TOTAL_PAGES << PAGE_SHIFT),
        .vm_flags = VM_IO | VM_PFNMAP | VM_READ | VM_WRITE,
        .vm_file = &f,
    };
    struct mm_struct mm = { .vma = &vma };
    vma.vm_mm = &mm;
    u64 phys = 0;
    struct file *out_f = NULL;

#ifdef MODE_PFNMAP
    /* 1. Full 8 MiB huge-PMD range walks once per PMD (4 walks total instead of 2048). */
    g_walks = 0; g_ram_pfn = U64_MAX; g_discontig_addr = U64_MAX; g_pfnmap_writable = true;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) == 0);
    assert(phys == (BASE_PFN << PAGE_SHIFT) && g_walks == 4);

    /* 2. Unaligned start/end inside PMDs crosses 3 PMDs in 3 walks. */
    g_walks = 0;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start + 3 * PAGE_SIZE,
                                        2 * PAGES_PER_PMD + 5, true, false, &phys, &out_f) == 0);
    assert(phys == ((BASE_PFN + 3) << PAGE_SHIFT) && g_walks == 3);

    /* 3. Mid-span RAM PFN inside a huge PMD is still rejected. */
    g_ram_pfn = BASE_PFN + PAGES_PER_PMD + 17;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    g_ram_pfn = U64_MAX;

    /* 4. Discontinuity at PMD 2 is rejected. */
    g_discontig_addr = g_vma_start + 2 * PMD_SIZE;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    g_discontig_addr = U64_MAX;

    /* 5. Read-only huge PMD rejects writable import, allows read-only import. */
    g_pfnmap_writable = false;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, false, false, &phys, &out_f) == 0);
#endif

#ifdef MODE_PFNMAP_NO_MASK
    /* Linux 6.12 follow_pfnmap_args without addr_mask advances one page per call. */
    g_walks = 0; g_ram_pfn = U64_MAX;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, 8, true, false, &phys, &out_f) == 0);
    assert(phys == (BASE_PFN << PAGE_SHIFT) && g_walks == 8);
#endif

#if defined(MODE_FOLLOW_PFN) || defined(MODE_NO_WALKER)
    vma.vm_flags &= ~VM_WRITE;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, 8, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    vma.vm_flags |= VM_WRITE;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, 8, true, false, &phys, &out_f) ==
           NV_RS_STATUS_NOT_SUPPORTED);
    assert(g_walks == 0 && !out_f);
#ifdef MODE_FOLLOW_PFN
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, 8, false, false, &phys, &out_f) == 0);
    assert(phys == (BASE_PFN << PAGE_SHIFT) && g_walks == 8);
#else
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, 8, false, false, &phys, &out_f) ==
           NV_RS_STATUS_NOT_SUPPORTED);
    assert(!out_f && !phys);
#endif
#endif

#ifdef MODE_FOLLOW_PTE
    g_ptes = calloc(TOTAL_PAGES, sizeof(pte_t));
    assert(g_ptes != NULL);
    for (u64 i = 0; i < TOTAL_PAGES; i++)
        g_ptes[i].val = ((BASE_PFN + i) << 12) | 3ULL;

    /* 1. Full 8 MiB (2048 x 4K pages) takes 4 follow_pte() calls (once per PMD). */
    g_walks = 0; g_ram_pfn = U64_MAX;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) == 0);
    assert(phys == (BASE_PFN << PAGE_SHIFT) && g_walks == 4);

    /* 2. Unaligned start/end spanning 3 PMDs takes 3 follow_pte() calls. */
    g_walks = 0;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start + 7 * PAGE_SIZE,
                                        2 * PAGES_PER_PMD + 3, true, false, &phys, &out_f) == 0);
    assert(phys == ((BASE_PFN + 7) << PAGE_SHIFT) && g_walks == 3);

    /* 3. Non-present PTE in middle of PMD 1 is rejected. */
    g_ptes[PAGES_PER_PMD + 19].val = 0;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    g_ptes[PAGES_PER_PMD + 19].val = ((BASE_PFN + PAGES_PER_PMD + 19) << 12) | 3ULL;

    /* 4. Read-only PTE in middle of PMD 2 rejects writable, allows read-only. */
    g_ptes[2 * PAGES_PER_PMD + 33].val &= ~2ULL;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, false, false, &phys, &out_f) == 0);
    g_ptes[2 * PAGES_PER_PMD + 33].val |= 2ULL;

    /* 5. Discontiguous PFN in middle of PMD 3 is rejected. */
    g_ptes[3 * PAGES_PER_PMD + 5].val = ((BASE_PFN + 3 * PAGES_PER_PMD + 99) << 12) | 3ULL;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    g_ptes[3 * PAGES_PER_PMD + 5].val = ((BASE_PFN + 3 * PAGES_PER_PMD + 5) << 12) | 3ULL;

    /* 6. RAM PFN in middle of PMD 0 is rejected. */
    g_ram_pfn = BASE_PFN + 42;
    assert(nv_rs_io_mem_walk_vma_locked(&mm, g_vma_start, TOTAL_PAGES, true, false, &phys, &out_f) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    free(g_ptes);
#endif
    return 0;
}
"""


FAST_REJECT_HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
#define PAGE_SHIFT 12u
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define GFP_KERNEL_ACCOUNT 0
#define FOLL_WRITE 1u
#define FOLL_LONGTERM 2u
#define VM_IO 0x4000UL
#define VM_PFNMAP 0x0400UL
#define NV_RS_STATUS_INVALID_ARGUMENT 0x1fU
#define NV_RS_STATUS_INVALID_ADDRESS 0x1eU
#define NV_RS_STATUS_NO_MEMORY 0x33U
#define NV_RS_PINNED_RANGE_REFUSED 0xffU

struct page { int dummy; };
struct vm_area_struct {
    unsigned long vm_start;
    unsigned long vm_end;
    unsigned long vm_flags;
};
struct mm_struct {
    struct vm_area_struct *vma;
};
struct task_struct {
    struct mm_struct *mm;
};
struct nv_rs_rmapi_alloc {
    u64 count;
    u32 cache;
    bool kernel_uc;
    bool user_pinned;
    bool writable;
    struct nv_rs_rmapi_alloc **sources;
    u64 source_count;
    int extent;
    u64 token;
    struct page *pages[];
};

#define struct_size(p, member, n) (sizeof(*(p)) + (size_t)(n) * sizeof((p)->member[0]))
static struct mm_struct g_mm;
static struct task_struct g_task = { .mm = &g_mm };
#define current (&g_task)

static int g_mmap_locks, g_charge_calls, g_kvmalloc_calls, g_gup_calls;
static u32 g_charge_status;
static struct page g_dummy_page;
static int nv_rs_rmapi_alloc_lock;
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
static void mmap_read_lock(struct mm_struct *mm) { (void)mm; g_mmap_locks++; }
static void mmap_read_unlock(struct mm_struct *mm) { (void)mm; g_mmap_locks--; assert(g_mmap_locks >= 0); }
static struct vm_area_struct *find_vma(struct mm_struct *mm, unsigned long addr) {
    if (!mm->vma || mm->vma->vm_end <= addr)
        return NULL;
    return mm->vma;
}
static struct vm_area_struct *g_last_charge_vma;
static u32 nv_rs_rmapi_pin_charge(struct mm_struct *mm, unsigned long start, unsigned long end,
                                  struct vm_area_struct *first_vma, u64 count, u64 *charge,
                                  int *extent, u64 *trim_need) {
    (void)mm; (void)start; (void)end;
    g_last_charge_vma = first_vma;
    g_charge_calls++;
    *charge = count;
    *extent = -1;
    if (trim_need) *trim_need = 0;
    return g_charge_status;
}
static bool nv_rs_rmapi_pool_fit_fresh(u64 need, bool user) { (void)need; (void)user; return false; }
static void *kvmalloc(size_t sz, int gfp) { (void)gfp; g_kvmalloc_calls++; return malloc(sz); }
static void *kvmalloc_array(size_t n, size_t sz, int gfp) { (void)gfp; return calloc(n, sz); }
static void kvfree(void *p) { free(p); }
static void nv_rs_rmapi_shared_release(int extent) { (void)extent; }
static void nv_rs_rmapi_unreserve_record(u64 c, u64 ch, bool u) { (void)c; (void)ch; (void)u; }
static long nv_rs_pin_user_pages(unsigned long addr, unsigned long chunk, unsigned int flags,
                                 struct page **pages) {
    (void)addr; (void)flags;
    g_gup_calls++;
    for (unsigned long i = 0; i < chunk; i++) pages[i] = &g_dummy_page;
    return (long)chunk;
}
static void unpin_user_pages(struct page **pages, unsigned long n) { (void)pages; (void)n; }
static u32 nv_rs_rmapi_pin_scan(struct mm_struct *mm, unsigned long s, unsigned long e,
                                u64 *uc, u64 *wc, void ***set, u64 *sc) {
    (void)mm; (void)s; (void)e; *uc = 0; *wc = 0; *set = NULL; *sc = 0; return 0;
}
static u32 nv_rs_pinned_range_cache(u64 bytes, u64 uc, u64 wc) { (void)bytes; (void)uc; (void)wc; return 0; }
static u64 nv_rs_rmapi_pin_retain(void **set, struct nv_rs_rmapi_alloc **src, u64 sc) {
    (void)set; (void)src; return sc;
}
static void nv_rs_rmapi_put_sources(struct nv_rs_rmapi_alloc **src, u64 n) { (void)src; (void)n; }
static u64 nv_rs_rmapi_dma_map_pages(u64 count) { return count; }
static bool nv_rs_alloc_reg_insert(struct nv_rs_rmapi_alloc *a, u64 c, u64 ch, u64 dm, bool up, u64 *tok) {
    (void)a; (void)c; (void)ch; (void)dm; (void)up;
    *tok = 42;
    return true;
}

EXTRACTED_LOCK_FN

int main(void) {
    u64 tok = 0;
    const u64 ONE_GIB_PAGES = (1ULL << 30) >> PAGE_SHIFT; /* 262,144 pages (2 MiB array if allocated) */

    /* 1 GiB VM_IO|VM_PFNMAP VMA under exhausted RAM budget must reject before charge/alloc/GUP. */
    struct vm_area_struct io_vma = {
        .vm_start = 0x10000000UL,
        .vm_end = 0x50000000UL,
        .vm_flags = VM_IO | VM_PFNMAP,
    };
    g_mm.vma = &io_vma;
    g_charge_status = NV_RS_STATUS_NO_MEMORY;
    g_charge_calls = g_kvmalloc_calls = g_gup_calls = 0;
    assert(nv_rs_rmapi_os_lock_user_pages(io_vma.vm_start, ONE_GIB_PAGES, true, &tok) ==
           NV_RS_STATUS_INVALID_ADDRESS);
    assert(g_mmap_locks == 0);
    assert(g_charge_calls == 0);
    assert(g_kvmalloc_calls == 0);
    assert(g_gup_calls == 0);

    /* Unmapped range preserves pin_charge error order. */
    g_mm.vma = NULL;
    g_charge_status = NV_RS_STATUS_NO_MEMORY;
    assert(nv_rs_rmapi_os_lock_user_pages(0x20000000UL, 16, true, &tok) == NV_RS_STATUS_NO_MEMORY);
    assert(g_mmap_locks == 0);
    assert(g_charge_calls == 1);
    assert(g_kvmalloc_calls == 0);

    /* Ordinary RAM VMA charges, allocates, and pins normally. */
    struct vm_area_struct ram_vma = {
        .vm_start = 0x60000000UL,
        .vm_end = 0x60010000UL,
        .vm_flags = 0,
    };
    g_mm.vma = &ram_vma;
    g_charge_status = 0;
    g_charge_calls = g_kvmalloc_calls = g_gup_calls = 0;
    assert(nv_rs_rmapi_os_lock_user_pages(ram_vma.vm_start, 4, true, &tok) == 0);
    assert(tok == 42);
    assert(g_last_charge_vma == &ram_vma);
    assert(g_mmap_locks == 0);
    assert(g_charge_calls == 1);
    assert(g_kvmalloc_calls == 1);
    assert(g_gup_calls == 1);
    printf("peer_io_fast_reject: PASS\n");
    return 0;
}
"""


if __name__ == "__main__":
    unittest.main()
