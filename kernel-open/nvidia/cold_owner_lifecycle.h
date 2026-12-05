/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_COLD_OWNER_LIFECYCLE_H
#define NV_RS_COLD_OWNER_LIFECYCLE_H
#include <linux/errno.h>

struct nv_rs_cold_owner_lifecycle_ops {
    int (*queue_init)(void);
    void (*queue_destroy)(void);
    int (*driver_register)(void);
    void (*driver_unregister)(void);
};

static inline int nv_rs_cold_owner_register(
        const struct nv_rs_cold_owner_lifecycle_ops *ops)
{
    int error;

    if (!ops || !ops->queue_init || !ops->queue_destroy ||
        !ops->driver_register || !ops->driver_unregister)
        return -EINVAL;
    error = ops->queue_init();
    if (error)
        return error;
    error = ops->driver_register();
    if (error)
        ops->queue_destroy();
    return error;
}

static inline void nv_rs_cold_owner_unregister(
        const struct nv_rs_cold_owner_lifecycle_ops *ops)
{
    ops->driver_unregister();
    ops->queue_destroy();
}

#endif
