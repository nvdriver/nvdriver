// SPDX-License-Identifier: MIT
/* Pre-publication lifecycle for the ordinary GP104 PCI lease. */
#ifndef NV_RS_PCI_HOST_FIXTURE
#include <linux/errno.h>
#endif
#include "gp104_probe_owner.h"

/* Match the existing dedicated diagnostic and this board's stock VFIO readback. */
#define GP104_P104_BOOT0 0x134000a1u
#define GP104_P104_POSTED_FB 0x208u
/* POST is a bit, not a value: a fresh sample reads 0x3 with bit 1 set, and the Rust
 * provider accepts that. Comparing the whole word quarantined a completed DEVINIT. */
#define GP104_POSTED_BIT 2u
#define GP104_DEVINIT_DONE 0x2000u

int nv_rs_gp104_probe_hold(struct nv_rs_gp104_probe_owner *owner,
                         struct nv_rs_pci *pci,
                         const struct nv_rs_gp104_probe_ops *ops, void *context,
                         bool retain_unverified)
{
    if (owner->phase != NV_RS_GP104_PROBE_EMPTY)
        return -EBUSY;
    if (!ops || !ops->observe_cold || !ops->execute || !ops->observe_post)
        return -EINVAL;
    if (nv_rs_pci_is_removed(pci))
        return -ENODEV;

    owner->pci = pci;
    owner->ops = ops;
    owner->context = context;
    owner->retain_unverified = retain_unverified;
    owner->phase = NV_RS_GP104_PROBE_HELD;
    return 0;
}

int nv_rs_gp104_probe_abort_clean(struct nv_rs_gp104_probe_owner *owner)
{
    struct nv_rs_pci *pci = owner->pci;

    if (owner->phase != NV_RS_GP104_PROBE_HELD)
        return -EBUSY;
    owner->phase = NV_RS_GP104_PROBE_REFUSED;
    owner->pci = NULL;
    nv_rs_pci_mark_removed(pci);
    nv_rs_pci_put(pci);
    return 0;
}

static int quarantine(struct nv_rs_gp104_probe_owner *owner, int error)
{
    enum nv_rs_gp104_probe_phase previous = owner->phase;

    owner->phase = NV_RS_GP104_PROBE_QUARANTINED;
    if (previous == NV_RS_GP104_PROBE_PUBLISHING ||
        previous == NV_RS_GP104_PROBE_PUBLISHED ||
        previous == NV_RS_GP104_PROBE_ACTIVATING)
        owner->ops->withdraw(owner->context, owner->pci);
    return error;
}

static int verify_post(struct nv_rs_gp104_probe_owner *owner,
                       bool devinit_complete, bool require_quiet)
{
    struct nv_rs_gp104_post_evidence sample = {0};
    int error;

    if (nv_rs_pci_is_removed(owner->pci))
        return -ENODEV;
    error = owner->ops->observe_post(owner->context, owner->pci, &sample);
    if (error)
        return error;
    if (nv_rs_pci_is_removed(owner->pci))
        return -ENODEV;
    if (sample.boot0 != GP104_P104_BOOT0 ||
        sample.post == ~0u || (sample.post >> 20) == 0xbad ||
        !(sample.post & GP104_POSTED_BIT) ||
        sample.cstatus != GP104_P104_POSTED_FB)
        return -EIO;
    if (require_quiet && !sample.pci_quiet)
        return -EIO;
    if (devinit_complete &&
        (sample.mailbox == ~0u ||
         (sample.mailbox >> 20) == 0xbad ||
         !(sample.mailbox & GP104_DEVINIT_DONE)))
        return -EIO;
    return 0;
}

int nv_rs_gp104_probe_devinit(struct nv_rs_gp104_probe_owner *owner)
{
    struct nv_rs_gp104_cold_evidence cold = {0};
    int error;

    if (owner->phase != NV_RS_GP104_PROBE_HELD)
        return -EBUSY;
    if (nv_rs_pci_is_removed(owner->pci))
        error = -ENODEV;
    else
        error = owner->ops->observe_cold(owner->context, owner->pci, &cold);
    if (!error && (!cold.board_matches || !cold.rom_matches || !cold.pci_quiet ||
                   !cold.pmu_cold || cold.boot0 != GP104_P104_BOOT0 ||
                   cold.post || cold.cstatus))
        error = -EIO;
    if (!error && nv_rs_pci_is_removed(owner->pci))
        error = -ENODEV;
    if (error) {
        if (owner->retain_unverified)
            return quarantine(owner, error);
        nv_rs_gp104_probe_abort_clean(owner);
        return error;
    }

    /* Even an error on the first write can leave a partly changed device. */
    owner->phase = NV_RS_GP104_PROBE_WRITE_POSSIBLE;
    error = owner->ops->execute(owner->context, owner->pci);
    if (!error)
        error = verify_post(owner, true, true);
    if (error)
        return quarantine(owner, error);

    owner->phase = NV_RS_GP104_PROBE_POSTED;
    return 0;
}

int nv_rs_gp104_probe_confirm_post(struct nv_rs_gp104_probe_owner *owner,
                                  struct nv_rs_pci *pci)
{
    int error;

    if (owner->phase != NV_RS_GP104_PROBE_POSTED)
        return -EBUSY;
    if (owner->pci != pci)
        return -EXDEV;
    error = verify_post(owner, true, true);
    return error ? quarantine(owner, error) : 0;
}

/* The board is still POSTed, but the successful SEC2 transaction may
 * have changed the PMU mailbox. Keep the PCI quiet and capacity gates.
 */
int nv_rs_gp104_probe_confirm_post_after_acr(struct nv_rs_gp104_probe_owner *owner,
                                            struct nv_rs_pci *pci)
{
    int error;

    if (owner->phase != NV_RS_GP104_PROBE_POSTED)
        return -EBUSY;
    if (owner->pci != pci)
        return -EXDEV;
    error = verify_post(owner, false, true);
    return error ? quarantine(owner, error) : 0;
}

int nv_rs_gp104_probe_publish(struct nv_rs_gp104_probe_owner *owner,
                            struct nv_rs_pci *pci)
{
    int error = nv_rs_gp104_probe_confirm_post(owner, pci);

    if (error)
        return error;
    if (!owner->ops->publish || !owner->ops->withdraw)
        return -EOPNOTSUPP;

    owner->phase = NV_RS_GP104_PROBE_PUBLISHING;
    error = owner->ops->publish(owner->context, owner->pci);
    if (!error && nv_rs_pci_is_removed(owner->pci))
        error = -ENODEV;
    if (error)
        return quarantine(owner, error);
    owner->phase = NV_RS_GP104_PROBE_PUBLISHED;
    return 0;
}

int nv_rs_gp104_probe_activate(struct nv_rs_gp104_probe_owner *owner,
                             struct nv_rs_pci *pci)
{
    struct nv_rs_gp104_runtime_evidence runtime = {0};
    int error;

    if (owner->phase != NV_RS_GP104_PROBE_PUBLISHED)
        return -EBUSY;
    if (owner->pci != pci)
        return -EXDEV;
    if (!owner->ops->observe_runtime || !owner->ops->activate)
        return -EOPNOTSUPP;

    if (nv_rs_pci_is_removed(owner->pci))
        return quarantine(owner, -ENODEV);
    error = owner->ops->observe_runtime(owner->context, owner->pci, &runtime);
    if (!error && (!runtime.wpr_matches || !runtime.acr_halted ||
                   !runtime.scratch_owned || !runtime.fecs_ready))
        error = -EIO;
    if (!error)
        error = verify_post(owner, false, false);
    if (error)
        return quarantine(owner, error);

    owner->phase = NV_RS_GP104_PROBE_ACTIVATING;
    error = owner->ops->activate(owner->context, owner->pci);
    if (!error && nv_rs_pci_is_removed(owner->pci))
        error = -ENODEV;
    if (error)
        return quarantine(owner, error);
    owner->phase = NV_RS_GP104_PROBE_ACTIVE;
    return 0;
}
