// SPDX-License-Identifier: MIT
/* Shared Linux 6.19+/7.x workqueue compatibility aliases driven by
 * kernel-open/compat_probes.mk (NV_RS_HAVE_SYSTEM_{DFL,PERCPU}_WQ). */
#ifndef NV_RS_WORKQUEUE_COMPAT_H
#define NV_RS_WORKQUEUE_COMPAT_H

#include <linux/workqueue.h>

#ifdef NV_RS_HAVE_SYSTEM_DFL_WQ
#define NV_RS_SYSTEM_DFL_WQ system_dfl_wq
#else
#define NV_RS_SYSTEM_DFL_WQ system_unbound_wq
#endif

#ifdef NV_RS_HAVE_SYSTEM_PERCPU_WQ
#define NV_RS_SYSTEM_PERCPU_WQ system_percpu_wq
#else
#define NV_RS_SYSTEM_PERCPU_WQ system_wq
#endif

#endif /* NV_RS_WORKQUEUE_COMPAT_H */
