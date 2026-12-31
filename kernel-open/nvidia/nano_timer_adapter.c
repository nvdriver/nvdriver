/* SPDX-License-Identifier: MIT */
/* Linux primitives only. Callback data and GPU/module lifetime belong to Rust. */
#include <linux/slab.h>
#include <linux/errno.h>
#include <linux/timer.h>
#include <linux/jiffies.h>
#include <linux/mutex.h>
#include <linux/spinlock.h>
#include <linux/version.h>
#include "clock_store_adapter.h"
#include "nano_timer_adapter.h"
struct nv_rs_nano_timer {
    struct timer_list jiffy_timer;
    bool jiffy;
    struct mutex stop_lock;
    spinlock_t state_lock;
    nv_rs_nano_callback callback;
    void *payload;
    bool stopping,closed;
};
static inline int nv_rs_timer_delete_sync(struct timer_list *t)
{
#if defined(NV_RS_HAVE_TIMER_DELETE_SYNC) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
    return timer_delete_sync(t);
#else
    return del_timer_sync(t);
#endif
}
void *nv_rs_nano_payload_alloc(size_t bytes)
{
    if (!nv_rs_clock_store_process_context() || !bytes) return NULL;
    return kzalloc(bytes,GFP_KERNEL);
}
void nv_rs_nano_payload_free(void *payload) { kfree(payload); }
static void fire_jiffy(struct timer_list *timer)
{
    /* Match stock 580.178.04 common/inc/nv-timer.h: container_of works on all kernel versions. */
    struct nv_rs_nano_timer *owner=container_of(timer,struct nv_rs_nano_timer,jiffy_timer);
    owner->callback(owner->payload);
}
static int create(nv_rs_nano_callback callback,void *payload,
                      struct nv_rs_nano_timer **out,bool jiffy)
{
    struct nv_rs_nano_timer *owner;
    if (!out) return -EINVAL;
    *out=NULL;
    if (!callback || !payload) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    owner=kzalloc(sizeof(*owner),GFP_KERNEL);
    if (!owner) return -ENOMEM;
    mutex_init(&owner->stop_lock);
    spin_lock_init(&owner->state_lock);
    owner->callback=callback;owner->payload=payload;
    owner->jiffy=jiffy;
    timer_setup(&owner->jiffy_timer,fire_jiffy,0);
    *out=owner;return 0;
}
int nv_rs_nano_create(nv_rs_nano_callback callback,void *payload,struct nv_rs_nano_timer **out)
{return create(callback,payload,out,false);}
int nv_rs_nano_create_jiffy(nv_rs_nano_callback callback,void *payload,struct nv_rs_nano_timer **out)
{return create(callback,payload,out,true);}
int nv_rs_nano_start(struct nv_rs_nano_timer *owner,u64 ns)
{
    unsigned long flags;
    unsigned long delta;
    if (!owner) return -EINVAL;
    spin_lock_irqsave(&owner->state_lock,flags);
    if (owner->closed || owner->stopping) {
        spin_unlock_irqrestore(&owner->state_lock,flags);return -EBUSY;
    }
    /* Non-GPL timer_list backend (hrtimer_* are EXPORT_SYMBOL_GPL).
     * Closed580 jiffy mode truncates ns/1000 to u32 before usecs_to_jiffies;
     * nano mode clamps u64 ns to nsecs_to_jiffies64 with a 1-jiffy floor for ns > 0. */
    if (owner->jiffy) {
        delta = usecs_to_jiffies((u32)(ns / 1000));
    } else {
        u64 j = nsecs_to_jiffies64(min_t(u64, ns, (u64)S64_MAX));
        if (ns > 0 && j == 0)
            j = 1;
        delta = j > (u64)MAX_JIFFY_OFFSET ? (unsigned long)MAX_JIFFY_OFFSET : (unsigned long)j;
    }
    mod_timer(&owner->jiffy_timer, jiffies + delta);
    spin_unlock_irqrestore(&owner->state_lock,flags);return 0;
}
int nv_rs_nano_cancel(struct nv_rs_nano_timer *owner,u32 *was_active)
{
    unsigned long flags;
    int active;
    if (!owner || !was_active) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    mutex_lock(&owner->stop_lock);
    spin_lock_irqsave(&owner->state_lock,flags);
    if (owner->closed) {
        spin_unlock_irqrestore(&owner->state_lock,flags);
        mutex_unlock(&owner->stop_lock);return -EINVAL;
    }
    owner->stopping=true;
    spin_unlock_irqrestore(&owner->state_lock,flags);
    active=nv_rs_timer_delete_sync(&owner->jiffy_timer);
    spin_lock_irqsave(&owner->state_lock,flags);
    owner->stopping=false;
    spin_unlock_irqrestore(&owner->state_lock,flags);
    mutex_unlock(&owner->stop_lock);
    *was_active=!!active;return 0;
}
int nv_rs_nano_destroy(struct nv_rs_nano_timer *owner)
{
    unsigned long flags;
    if (!owner) return -EINVAL;
    if (!nv_rs_clock_store_process_context()) return -EWOULDBLOCK;
    /* Owning Rust requires exclusive access and prevents further API calls
     * after this point. Serialized cancel/destroy must not run from fire(). */
    mutex_lock(&owner->stop_lock);
    spin_lock_irqsave(&owner->state_lock,flags);
    owner->closed=true;owner->stopping=true;
    spin_unlock_irqrestore(&owner->state_lock,flags);
    nv_rs_timer_delete_sync(&owner->jiffy_timer);
    mutex_unlock(&owner->stop_lock);
    kfree(owner);return 0;
}
