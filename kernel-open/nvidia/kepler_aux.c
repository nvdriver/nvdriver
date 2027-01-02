// SPDX-License-Identifier: MIT
/* The Kepler display's auxiliary device and the exports its driver calls. There
 * is one display, so one device. */
#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include "gpu_bridge.h"
#include "kepler_display.h"

#if IS_ENABLED(CONFIG_AUXILIARY_BUS)
static DEFINE_MUTEX(nv_rs_kepler_aux_lock);
static struct nv_rs_kepler_aux *nv_rs_kepler_aux_dev;

static void nv_rs_kepler_aux_release(struct device *dev)
{
    kfree(container_of(dev, struct nv_rs_kepler_aux, adev.dev));
}

void nv_rs_kepler_aux_add(struct device *parent, u32 gpu_id)
{
    struct nv_rs_kepler_aux *aux;
    int rc = -ENOMEM;

    mutex_lock(&nv_rs_kepler_aux_lock);
    if (!nv_rs_experimental_kepler() || nv_rs_kepler_aux_dev)
        goto out;
    aux = kzalloc(sizeof(*aux), GFP_KERNEL);
    if (!aux)
        goto failed;
    aux->gpu_id = gpu_id;
    aux->adev.name = NV_RS_KEPLER_AUX_NAME;
    aux->adev.id = gpu_id;
    aux->adev.dev.parent = parent;
    aux->adev.dev.release = nv_rs_kepler_aux_release;
    rc = auxiliary_device_init(&aux->adev);
    if (rc) {
        kfree(aux);
        goto failed;
    }
    rc = auxiliary_device_add(&aux->adev);
    if (rc) {
        auxiliary_device_uninit(&aux->adev);
        goto failed;
    }
    nv_rs_kepler_aux_dev = aux;
    goto out;
failed:
    dev_warn(parent, "nvdriver: no Kepler display device (%d)\n", rc);
out:
    mutex_unlock(&nv_rs_kepler_aux_lock);
}

void nv_rs_kepler_aux_remove(u32 gpu_id)
{
    mutex_lock(&nv_rs_kepler_aux_lock);
    if (nv_rs_kepler_aux_dev && nv_rs_kepler_aux_dev->gpu_id == gpu_id) {
        auxiliary_device_delete(&nv_rs_kepler_aux_dev->adev);
        auxiliary_device_uninit(&nv_rs_kepler_aux_dev->adev);
        nv_rs_kepler_aux_dev = NULL;
    }
    mutex_unlock(&nv_rs_kepler_aux_lock);
}
#else
void nv_rs_kepler_aux_add(struct device *parent, u32 gpu_id) {}
void nv_rs_kepler_aux_remove(u32 gpu_id) {}
#endif

EXPORT_SYMBOL(nv_rs_kepler_display_detect);
EXPORT_SYMBOL(nv_rs_kepler_display_enable);
EXPORT_SYMBOL(nv_rs_kepler_display_blit);
EXPORT_SYMBOL(nv_rs_kepler_display_disable);
EXPORT_SYMBOL(nv_rs_kepler_display_flip_probe);
EXPORT_SYMBOL(nv_rs_kepler_display_scanout);
EXPORT_SYMBOL(nv_rs_kepler_display_buffers);
EXPORT_SYMBOL(nv_rs_kepler_display_frame_begin);
EXPORT_SYMBOL(nv_rs_kepler_display_frame_end);
EXPORT_SYMBOL(nv_rs_kepler_display_crc);
