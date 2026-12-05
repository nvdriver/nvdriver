/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GP104_PROBE_OWNER_H
#define NV_RS_GP104_PROBE_OWNER_H
#include "pci_adapter.h"

enum nv_rs_gp104_probe_phase {
    NV_RS_GP104_PROBE_EMPTY,
    NV_RS_GP104_PROBE_HELD,
    NV_RS_GP104_PROBE_WRITE_POSSIBLE,
    NV_RS_GP104_PROBE_POSTED,
    NV_RS_GP104_PROBE_PUBLISHING,
    NV_RS_GP104_PROBE_PUBLISHED,
    NV_RS_GP104_PROBE_ACTIVATING,
    NV_RS_GP104_PROBE_ACTIVE,
    NV_RS_GP104_PROBE_REFUSED,
    NV_RS_GP104_PROBE_QUARANTINED,
};

struct nv_rs_gp104_cold_evidence {
    u32 boot0, post, cstatus;
    bool board_matches, rom_matches, pci_quiet, pmu_cold;
};

struct nv_rs_gp104_post_evidence {
    u32 boot0, post, cstatus, mailbox;
    bool pci_quiet;
};

struct nv_rs_gp104_runtime_evidence {
    bool wpr_matches, acr_halted, scratch_owned, fecs_ready;
};

/* Callbacks run synchronously under the caller's probe/operation serialization
 * on the retained PCI lease. Observers do not mutate hardware. Publication
 * installs closed endpoints, and withdraw must close them and remove any
 * partial publication without dropping the quarantined PCI lease. Leave
 * publication and runtime callbacks unset when the path ends at POST.
 */
struct nv_rs_gp104_probe_ops {
    int (*observe_cold)(void *, struct nv_rs_pci *, struct nv_rs_gp104_cold_evidence *);
    int (*execute)(void *, struct nv_rs_pci *);
    int (*observe_post)(void *, struct nv_rs_pci *, struct nv_rs_gp104_post_evidence *);
    int (*publish)(void *, struct nv_rs_pci *);
    void (*withdraw)(void *, struct nv_rs_pci *);
    int (*observe_runtime)(void *, struct nv_rs_pci *, struct nv_rs_gp104_runtime_evidence *);
    int (*activate)(void *, struct nv_rs_pci *);
};

struct nv_rs_gp104_probe_owner {
    struct nv_rs_pci *pci;
    const struct nv_rs_gp104_probe_ops *ops;
    void *context;
    enum nv_rs_gp104_probe_phase phase;
    bool retain_unverified;
};

/* Transfer the caller's BAR0 lease on success. A zeroed owner starts empty.
 * Keep the owner storage alive after a consumed attempt. There is deliberately
 * no release from a dirty phase without a future verified retirement path.
 */
int nv_rs_gp104_probe_hold(struct nv_rs_gp104_probe_owner *, struct nv_rs_pci *,
                         const struct nv_rs_gp104_probe_ops *, void *, bool retain_unverified);
int nv_rs_gp104_probe_abort_clean(struct nv_rs_gp104_probe_owner *);
int nv_rs_gp104_probe_devinit(struct nv_rs_gp104_probe_owner *);
int nv_rs_gp104_probe_confirm_post(struct nv_rs_gp104_probe_owner *, struct nv_rs_pci *);
int nv_rs_gp104_probe_confirm_post_after_acr(struct nv_rs_gp104_probe_owner *, struct nv_rs_pci *);
int nv_rs_gp104_probe_publish(struct nv_rs_gp104_probe_owner *, struct nv_rs_pci *);
int nv_rs_gp104_probe_activate(struct nv_rs_gp104_probe_owner *, struct nv_rs_pci *);

#endif
