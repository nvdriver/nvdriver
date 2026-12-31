// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Linux allocation/ordered deferred execution only. RM thread/GPU lock policy
 * and event eligibility/list/callback semantics belong to the Rust owner.
 * Uses a non-GPL kthread ordered FIFO worker (alloc_ordered_workqueue is
 * EXPORT_SYMBOL_GPL). */
#include <linux/slab.h>
#include <linux/sched.h>
#include <linux/kthread.h>
#include <linux/list.h>
#include <linux/spinlock.h>
#include <linux/atomic.h>
#include <linux/wait.h>
#include <linux/completion.h>
#include "clock_store_adapter.h"
#include "event_work_adapter.h"

struct nv_rs_event_work {
    spinlock_t lock;
    bool stopping;
    atomic_t pending;
    void (*callback)(void *);
    void *payload;
};

struct message {
    struct list_head node;
    struct nv_rs_event_work *owner;
    struct completion *barrier;
};

static struct task_struct *event_worker;
static DEFINE_SPINLOCK(event_queue_lock);
static LIST_HEAD(event_queue_list);
static DECLARE_WAIT_QUEUE_HEAD(event_queue_wait);
static atomic_t controls = ATOMIC_INIT(0);
static DECLARE_WAIT_QUEUE_HEAD(control_wait);

static int event_worker_fn(void *unused)
{
    (void)unused;
    for (;;) {
        struct message *msg = NULL;
        unsigned long flags;

        wait_event_interruptible(event_queue_wait,
                                 kthread_should_stop() || !list_empty(&event_queue_list));

        spin_lock_irqsave(&event_queue_lock, flags);
        if (!list_empty(&event_queue_list)) {
            msg = list_first_entry(&event_queue_list, struct message, node);
            list_del(&msg->node);
        }
        spin_unlock_irqrestore(&event_queue_lock, flags);

        if (msg) {
            if (msg->barrier) {
                complete(msg->barrier);
            } else {
                struct nv_rs_event_work *owner = msg->owner;
                owner->callback(owner->payload);
                atomic_dec(&owner->pending);
                kfree(msg);
            }
            continue;
        }
        if (kthread_should_stop())
            break;
    }
    return 0;
}

static void event_queue_flush(void)
{
    struct completion done;
    struct message barrier_msg;
    unsigned long flags;

    init_completion(&done);
    INIT_LIST_HEAD(&barrier_msg.node);
    barrier_msg.owner = NULL;
    barrier_msg.barrier = &done;

    spin_lock_irqsave(&event_queue_lock, flags);
    list_add_tail(&barrier_msg.node, &event_queue_list);
    spin_unlock_irqrestore(&event_queue_lock, flags);
    wake_up(&event_queue_wait);
    wait_for_completion(&done);
}

int nv_rs_event_workqueue_init(void)
{
    struct task_struct *t;
    if (event_worker)
        return -EALREADY;
    t = kthread_run(event_worker_fn, NULL, "nvidia_rs_events");
    if (IS_ERR(t))
        return PTR_ERR(t);
    event_worker = t;
    return 0;
}

void nv_rs_event_workqueue_destroy(void)
{
    if (!event_worker)
        return;
    /* A live Rust event holds its GPU/module pin, so normal module teardown has
     * no controls. Never release code/queue underneath a retained failed owner. */
    wait_event(control_wait, atomic_read(&controls) == 0);
    kthread_stop(event_worker);
    event_worker = NULL;
}

int nv_rs_event_work_create(void (*callback)(void *), void *payload,
                            struct nv_rs_event_work **out)
{
    struct nv_rs_event_work *owner;
    if (!out)
        return -EINVAL;
    *out = NULL;
    if (!nv_rs_clock_store_process_context())
        return -EWOULDBLOCK;
    if (!event_worker || !callback || !payload)
        return -EINVAL;
    owner = kzalloc(sizeof(*owner), GFP_KERNEL);
    if (!owner)
        return -ENOMEM;
    spin_lock_init(&owner->lock);
    atomic_set(&owner->pending, 0);
    owner->callback = callback;
    owner->payload = payload;
    atomic_inc(&controls);
    *out = owner;
    return 0;
}

int nv_rs_event_work_enqueue(struct nv_rs_event_work *owner)
{
    struct message *message;
    unsigned long flags, qflags;
    if (!owner || !event_worker)
        return -EINVAL;
    message = kmalloc(sizeof(*message), GFP_ATOMIC);
    if (!message)
        return -ENOMEM;
    INIT_LIST_HEAD(&message->node);
    message->owner = owner;
    message->barrier = NULL;

    spin_lock_irqsave(&owner->lock, flags);
    if (owner->stopping) {
        spin_unlock_irqrestore(&owner->lock, flags);
        kfree(message);
        return -EBUSY;
    }
    atomic_inc(&owner->pending);
    spin_lock_irqsave(&event_queue_lock, qflags);
    list_add_tail(&message->node, &event_queue_list);
    spin_unlock_irqrestore(&event_queue_lock, qflags);
    spin_unlock_irqrestore(&owner->lock, flags);
    wake_up(&event_queue_wait);
    return 0;
}

int nv_rs_event_work_close(struct nv_rs_event_work *owner)
{
    unsigned long flags;
    if (!owner || !event_worker)
        return -EINVAL;
    if (!nv_rs_clock_store_process_context())
        return -EWOULDBLOCK;
    /* Joining this ordered domain from its own worker thread deadlocks, even
     * when closing a different event whose message is queued behind that callback. */
    if (current == event_worker)
        return -EDEADLK;
    spin_lock_irqsave(&owner->lock, flags);
    owner->stopping = true;
    spin_unlock_irqrestore(&owner->lock, flags);
    event_queue_flush();
    if (WARN_ON(atomic_read(&owner->pending) != 0))
        return -EBUSY;
    kfree(owner);
    if (atomic_dec_and_test(&controls))
        wake_up_all(&control_wait);
    return 0;
}
