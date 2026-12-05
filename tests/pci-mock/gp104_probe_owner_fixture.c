/* SPDX-License-Identifier: MIT */
#define NV_RS_PCI_HOST_FIXTURE
#include "../../kernel-open/nvidia/pci_adapter.c"
#include "../../kernel-open/nvidia/gp104_probe_owner.c"
#include <stdio.h>

struct fixture {
    struct pci_dev dev;
    struct nv_rs_gp104_probe_owner owner;
    struct nv_rs_gp104_cold_evidence cold;
    struct nv_rs_gp104_post_evidence post;
    struct nv_rs_gp104_runtime_evidence runtime;
    int cold_error, execute_error, post_error, publish_error, runtime_error, activate_error;
    unsigned int cold_reads, writes, post_reads, publications, withdrawals, activations;
    bool visible, active;
    bool lose_at_cold, lose_at_post, lose_at_publish, runtime_loses_post;
};

static unsigned int checks;
#define CHECK(test) do { assert(test); checks++; } while (0)

static struct fixture *same_owner(void *opaque, struct nv_rs_pci *pci)
{
    struct fixture *f = opaque;

    CHECK(f->owner.pci == pci && nv_rs_pci_pdev(pci) == &f->dev);
    return f;
}

static int observe_cold(void *opaque, struct nv_rs_pci *pci,
                        struct nv_rs_gp104_cold_evidence *sample)
{
    struct fixture *f = same_owner(opaque, pci);

    CHECK(f->owner.phase == NV_RS_GP104_PROBE_HELD);
    *sample = f->cold;
    f->cold_reads++;
    if (f->lose_at_cold)
        f->dev.disconnected = true;
    return f->cold_error;
}

static int execute(void *opaque, struct nv_rs_pci *pci)
{
    struct fixture *f = same_owner(opaque, pci);

    CHECK(f->owner.phase == NV_RS_GP104_PROBE_WRITE_POSSIBLE);
    CHECK(nv_rs_gp104_probe_abort_clean(&f->owner) == -EBUSY);
    CHECK(nv_rs_gp104_probe_devinit(&f->owner) == -EBUSY);
    f->writes++;
    /* Model a first write which reaches BAR0 before its caller sees an error. */
    CHECK(nv_rs_pci_write32(pci, 4, 0x1234) == 0);
    return f->execute_error;
}

static int observe_post(void *opaque, struct nv_rs_pci *pci,
                        struct nv_rs_gp104_post_evidence *sample)
{
    struct fixture *f = same_owner(opaque, pci);

    *sample = f->post;
    f->post_reads++;
    if (f->lose_at_post)
        f->dev.disconnected = true;
    return f->post_error;
}

static int publish(void *opaque, struct nv_rs_pci *pci)
{
    struct fixture *f = same_owner(opaque, pci);

    CHECK(f->owner.phase == NV_RS_GP104_PROBE_PUBLISHING);
    CHECK(nv_rs_gp104_probe_activate(&f->owner, pci) == -EBUSY);
    CHECK(!f->active);
    f->visible = true;
    f->publications++;
    if (f->lose_at_publish)
        f->dev.disconnected = true;
    return f->publish_error;
}

static void withdraw(void *opaque, struct nv_rs_pci *pci)
{
    struct fixture *f = same_owner(opaque, pci);

    CHECK(f->owner.phase == NV_RS_GP104_PROBE_QUARANTINED);
    f->visible = false;
    f->active = false;
    f->withdrawals++;
}

static int observe_runtime(void *opaque, struct nv_rs_pci *pci,
                           struct nv_rs_gp104_runtime_evidence *sample)
{
    struct fixture *f = same_owner(opaque, pci);

    CHECK(f->visible && !f->active);
    *sample = f->runtime;
    if (f->runtime_loses_post)
        f->post.post = 0;
    return f->runtime_error;
}

static int activate(void *opaque, struct nv_rs_pci *pci)
{
    struct fixture *f = same_owner(opaque, pci);

    CHECK(f->owner.phase == NV_RS_GP104_PROBE_ACTIVATING);
    f->active = true;
    f->activations++;
    return f->activate_error;
}

static const struct nv_rs_gp104_probe_ops ops = {
    .observe_cold = observe_cold,
    .execute = execute,
    .observe_post = observe_post,
    .publish = publish,
    .withdraw = withdraw,
    .observe_runtime = observe_runtime,
    .activate = activate,
};

static void start_with_ops(struct fixture *f,
                           const struct nv_rs_gp104_probe_ops *probe_ops,
                           bool retain_unverified)
{
    static struct pci_driver ordinary = { "nvidia_rs" };
    struct nv_rs_pci *pci;

    memset(f, 0, sizeof(*f));
    f->dev.driver = &ordinary;
    f->dev.class = 0x030200;
    f->dev.vendor = 0x10de;
    f->dev.start = 0x100000;
    f->dev.length = sizeof(mmio);
    f->dev.flags = IORESOURCE_MEM;
    f->dev.references = 1;
    f->cold = (struct nv_rs_gp104_cold_evidence){
        .boot0 = 0x134000a1, .board_matches = true, .rom_matches = true,
        .pci_quiet = true, .pmu_cold = true,
    };
    f->post = (struct nv_rs_gp104_post_evidence){
        .boot0 = 0x134000a1, .post = 2, .cstatus = 0x208,
        .mailbox = 0x2000, .pci_quiet = true,
    };
    f->runtime = (struct nv_rs_gp104_runtime_evidence){
        .wpr_matches = true, .acr_halted = true,
        .scratch_owned = true, .fecs_ready = true,
    };
    current = &f->dev;
    CHECK(nv_rs_pci_open_gp104_probe(&f->dev, &pci) == 0);
    CHECK(f->dev.exclusive_bar0 && !f->dev.master);
    CHECK(nv_rs_gp104_probe_hold(&f->owner, pci, probe_ops, f, retain_unverified) == 0);
    CHECK(nv_rs_gp104_probe_hold(&f->owner, pci, &ops, f, false) == -EBUSY);
    CHECK(nv_rs_gp104_probe_publish(&f->owner, pci) == -EBUSY);
    CHECK(nv_rs_gp104_probe_activate(&f->owner, pci) == -EBUSY);
}

static void start(struct fixture *f)
{
    start_with_ops(f, &ops, false);
}

static void check_unmapped(struct fixture *f)
{
    CHECK(allocations == 0 && f->dev.references == 1 && !f->dev.region &&
          !f->dev.mappings && !f->dev.exclusive_bar0 && !f->dev.enables && !f->dev.master);
}

static void discard_mock_device(struct fixture *f)
{
    /* End of the simulated VM only. The lifecycle has no dirty-release API. */
    nv_rs_pci_put(f->owner.pci);
    check_unmapped(f);
}

static void check_quarantined(struct fixture *f)
{
    struct nv_rs_pci *pci = f->owner.pci;

    CHECK(f->owner.phase == NV_RS_GP104_PROBE_QUARANTINED);
    CHECK(pci && f->dev.region && f->dev.mappings == 1 &&
          f->dev.references == 2 && !f->dev.master);
    CHECK(!f->visible && !f->active);
    CHECK(nv_rs_gp104_probe_abort_clean(&f->owner) == -EBUSY);
    CHECK(nv_rs_gp104_probe_devinit(&f->owner) == -EBUSY);
    CHECK(nv_rs_gp104_probe_publish(&f->owner, pci) == -EBUSY);
    CHECK(nv_rs_gp104_probe_activate(&f->owner, pci) == -EBUSY);
    CHECK(f->writes == 1);
    discard_mock_device(f);
}

static void posted(struct fixture *f)
{
    CHECK(nv_rs_gp104_probe_devinit(&f->owner) == 0);
    CHECK(f->owner.phase == NV_RS_GP104_PROBE_POSTED && f->post_reads == 1);
}

static void published(struct fixture *f)
{
    posted(f);
    CHECK(nv_rs_gp104_probe_publish(&f->owner, f->owner.pci) == 0);
    CHECK(f->owner.phase == NV_RS_GP104_PROBE_PUBLISHED &&
          f->post_reads == 2 && f->visible && !f->active);
}

int main(void)
{
    struct fixture f, foreign;
    struct nv_rs_pci *pci;
    struct nv_rs_gp104_probe_ops post_only = ops;

    post_only.publish = NULL;
    post_only.withdraw = NULL;
    post_only.observe_runtime = NULL;
    post_only.activate = NULL;

    start_with_ops(&f, &post_only, true);
    f.cold.rom_matches = false;
    CHECK(nv_rs_gp104_probe_devinit(&f.owner) == -EIO);
    CHECK(f.owner.phase == NV_RS_GP104_PROBE_QUARANTINED &&
          f.owner.pci && f.dev.exclusive_bar0 && !f.dev.master);
    CHECK(!f.writes && nv_rs_gp104_probe_abort_clean(&f.owner) == -EBUSY);
    CHECK(nv_rs_gp104_probe_devinit(&f.owner) == -EBUSY);
    discard_mock_device(&f);

    start_with_ops(&f, &post_only, true);
    posted(&f);
    CHECK(nv_rs_gp104_probe_confirm_post(&f.owner, f.owner.pci) == 0);
    CHECK(nv_rs_gp104_probe_publish(&f.owner, f.owner.pci) == -EOPNOTSUPP);
    CHECK(nv_rs_gp104_probe_activate(&f.owner, f.owner.pci) == -EBUSY);
    CHECK(f.owner.phase == NV_RS_GP104_PROBE_POSTED && f.post_reads == 3 &&
          f.dev.exclusive_bar0 && !f.dev.master && !f.visible && !f.active);
    discard_mock_device(&f);

    start_with_ops(&f, &post_only, true);
    posted(&f);
    f.post.mailbox = 0;
    CHECK(nv_rs_gp104_probe_confirm_post_after_acr(&f.owner, f.owner.pci) == 0);
    CHECK(f.owner.phase == NV_RS_GP104_PROBE_POSTED);
    CHECK(nv_rs_gp104_probe_confirm_post(&f.owner, f.owner.pci) == -EIO);
    discard_mock_device(&f);

    for (unsigned int fault = 0; fault < 2; fault++) {
        start_with_ops(&f, &post_only, true);
        posted(&f);
        f.post.mailbox = 0;
        if (fault)
            f.post.cstatus = 0;
        else
            f.post.pci_quiet = false;
        CHECK(nv_rs_gp104_probe_confirm_post_after_acr(&f.owner, f.owner.pci) == -EIO);
        CHECK(f.owner.phase == NV_RS_GP104_PROBE_QUARANTINED);
        discard_mock_device(&f);
    }

    start(&f);
    CHECK(nv_rs_gp104_probe_abort_clean(&f.owner) == 0);
    CHECK(f.owner.phase == NV_RS_GP104_PROBE_REFUSED && !f.owner.pci);
    check_unmapped(&f);

    for (unsigned int fault = 0; fault < 7; fault++) {
        start(&f);
        switch (fault) {
        case 0: f.cold.board_matches = false; break;
        case 1: f.cold.rom_matches = false; break;
        case 2: f.cold.pci_quiet = false; break;
        case 3: f.cold.pmu_cold = false; break;
        case 4: f.cold.cstatus = 0x208; break;
        case 5: f.cold_error = -ENODEV; break;
        case 6: f.lose_at_cold = true; break;
        }
        CHECK(nv_rs_gp104_probe_devinit(&f.owner) == (fault >= 5 ? -ENODEV : -EIO));
        CHECK(f.owner.phase == NV_RS_GP104_PROBE_REFUSED && !f.owner.pci);
        CHECK(f.cold_reads == 1 && !f.writes && !f.publications);
        check_unmapped(&f);
    }

    start(&f);
    f.execute_error = -ETIMEDOUT;
    mmio[1] = 0;
    CHECK(nv_rs_gp104_probe_devinit(&f.owner) == -ETIMEDOUT);
    CHECK(mmio[1] == 0x1234 && !f.post_reads && !f.publications);
    check_quarantined(&f);

    for (unsigned int fault = 0; fault < 6; fault++) {
        start(&f);
        switch (fault) {
        case 0: f.post_error = -ENODEV; break;
        case 1: f.post.post = 0; break;
        case 2: f.post.cstatus = 0x209; break;
        case 3: f.post.mailbox = UINT32_MAX; break;
        case 4: f.post.mailbox = 0xbadf2000; break;
        case 5: f.post.pci_quiet = false; break;
        }
        CHECK(nv_rs_gp104_probe_devinit(&f.owner) == (fault ? -EIO : -ENODEV));
        CHECK(!f.publications && !f.withdrawals);
        check_quarantined(&f);
    }

    start(&f);
    f.lose_at_post = true;
    CHECK(nv_rs_gp104_probe_devinit(&f.owner) == -ENODEV);
    check_quarantined(&f);

    start(&f);
    posted(&f);
    f.post.cstatus = 0;
    CHECK(nv_rs_gp104_probe_publish(&f.owner, f.owner.pci) == -EIO);
    CHECK(!f.publications && !f.withdrawals);
    check_quarantined(&f);

    start(&f);
    posted(&f);
    f.publish_error = -ENOMEM;
    CHECK(nv_rs_gp104_probe_publish(&f.owner, f.owner.pci) == -ENOMEM);
    CHECK(f.publications == 1 && f.withdrawals == 1 && !f.activations);
    check_quarantined(&f);

    start(&f);
    posted(&f);
    f.lose_at_publish = true;
    CHECK(nv_rs_gp104_probe_publish(&f.owner, f.owner.pci) == -ENODEV);
    CHECK(f.publications == 1 && f.withdrawals == 1);
    check_quarantined(&f);

    for (unsigned int fault = 0; fault < 6; fault++) {
        start(&f);
        published(&f);
        switch (fault) {
        case 0: f.runtime_loses_post = true; break;
        case 1: f.runtime.wpr_matches = false; break;
        case 2: f.runtime.acr_halted = false; break;
        case 3: f.runtime.scratch_owned = false; break;
        case 4: f.runtime.fecs_ready = false; break;
        case 5: f.runtime_error = -ETIMEDOUT; break;
        }
        CHECK(nv_rs_gp104_probe_activate(&f.owner, f.owner.pci) ==
              (fault == 5 ? -ETIMEDOUT : -EIO));
        CHECK(f.withdrawals == 1 && !f.activations);
        check_quarantined(&f);
    }

    start(&f);
    published(&f);
    f.activate_error = -EIO;
    CHECK(nv_rs_gp104_probe_activate(&f.owner, f.owner.pci) == -EIO);
    CHECK(f.activations == 1 && f.withdrawals == 1);
    check_quarantined(&f);

    start(&f);
    posted(&f);
    pci = f.owner.pci;
    start(&foreign);
    CHECK(foreign.owner.pci != pci);
    CHECK(nv_rs_gp104_probe_publish(&f.owner, foreign.owner.pci) == -EXDEV);
    CHECK(nv_rs_gp104_probe_publish(&f.owner, pci) == 0);
    CHECK(nv_rs_gp104_probe_activate(&f.owner, foreign.owner.pci) == -EXDEV);
    CHECK(nv_rs_gp104_probe_abort_clean(&foreign.owner) == 0);
    /* Later firmware may have reused the DEVINIT mailbox. */
    f.post.mailbox = 0;
    CHECK(nv_rs_gp104_probe_activate(&f.owner, pci) == 0);
    CHECK(f.owner.phase == NV_RS_GP104_PROBE_ACTIVE && f.active &&
          f.publications == 1 && f.activations == 1 && f.writes == 1);
    CHECK(nv_rs_gp104_probe_activate(&f.owner, pci) == -EBUSY);
    CHECK(nv_rs_gp104_probe_abort_clean(&f.owner) == -EBUSY);
    CHECK(!f.dev.master);
    discard_mock_device(&f);

    printf("{\"gp104_owner_mock_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
