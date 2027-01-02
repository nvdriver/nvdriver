/* Host fixture exercising opt-in PCIe MRRS override and ownership-safe restore. */
#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_TEST_MRRS
#include "../../kernel-open/nvidia/pci_adapter.c"
#include <stdio.h>

static struct pci_driver own = {"nvidia_rs"};
static struct pci_driver other = {"other_drv"};
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)

static struct pci_dev base_pcie_gpu(void)
{
    struct pci_dev p = {0};
    rebar_host_bridge.no_inc_mrrs = false;
    p.driver = &own;
    p.vendor = 0x10de;
    p.class = 0x030000;
    p.references = 1;
    p.start = 0x100000;
    p.length = sizeof mmio;
    p.flags = IORESOURCE_MEM;
    p.pcie = true;
    p.mrrs_bytes = 512;
    p.mrrs_mps = 4096;
    return p;
}

int main(void)
{
    struct pci_dev p;
    struct nv_rs_pci *lease = NULL;
    unsigned int val = 0;

    (void)current;
    /* 1. Default pcie_mrrs=0: pure no-op. */
    CHECK(nv_rs_pcie_mrrs() == 0);
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 512 && p.mrrs_sets == 0);
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_bytes == 512 && p.mrrs_sets == 0);

    /* 2. Valid pcie_mrrs=4096 via setter raises on open and restores saved 512 on release. */
    CHECK(nv_rs_pcie_mrrs_set_value(4096, &val) == 0 && val == 4096);
    CHECK(nv_rs_pcie_mrrs_set_value(300, &val) == -EINVAL && val == 4096);
    CHECK(nv_rs_pcie_mrrs_set_value(8192, &val) == -EINVAL && val == 4096);
    CHECK(nv_rs_pcie_mrrs_set_value(0, &val) == 0 && val == 0);
    CHECK(nv_rs_pcie_mrrs_set_value(4096, &pcie_mrrs) == 0);
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096 && p.mrrs_sets == 1);
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_bytes == 512 && p.mrrs_sets == 2);

    /* 3. mrrs_set_error on open (rollback write also errors): retains baseline until cleared. */
    p = base_pcie_gpu();
    p.mrrs_set_error = -5;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 512 && lease->mrrs_changed && lease->saved_mrrs == 512);
    p.mrrs_set_error = 0;
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_bytes == 512);

    /* 4. Readback mismatch rollback: clean rollback clears mrrs_changed; restore retry works. */
    p = base_pcie_gpu();
    p.mrrs_ignore_set = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 2 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096 && lease->mrrs_changed);
    p.mrrs_set_error = -5;
    CHECK(nv_rs_pci_restore_mrrs(lease) == -5);
    CHECK(lease->mrrs_changed && lease->saved_mrrs == 512 && p.mrrs_bytes == 4096);
    p.mrrs_set_error = 0;
    CHECK(nv_rs_pci_restore_mrrs(lease) == 0);
    CHECK(!lease->mrrs_changed && p.mrrs_bytes == 512);
    nv_rs_pci_put(lease);

    /* 5. Removal restores BEFORE ownership transfer; delayed final put does NOT clobber next driver. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096);
    nv_rs_pci_mark_removed(lease);
    CHECK(p.mrrs_bytes == 512);
    p.mrrs_bytes = 256;
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_bytes == 256);

    /* 6. Verification read failure (mrrs_read_fail_at=3) triggers clean rollback on open. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_read_fail_at = 3;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 512 && p.mrrs_sets == 2 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    /* 7. Teardown failure via nv_rs_pci_put() retains baseline across retirement; reopen restores. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096);
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_bytes == 4096);
    CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 512 &&
          mrrs_pending_head->left_mrrs == 4096);
    pcie_mrrs = 0;
    p.mrrs_set_error = 0;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 512 && mrrs_pending_head == NULL);
    nv_rs_pci_put(lease);

    /* 8. Teardown failure via mark_removed(): delayed put makes NO writes; reopen preserves
     * original baseline; exit skips owned device and restores unbound device. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.mrrs_set_error = -5;
    nv_rs_pci_mark_removed(lease);
    CHECK(mrrs_pending_head != NULL);
    {
        unsigned int mrrs_sets_at_rm = p.mrrs_sets;
        p.mrrs_set_error = 0;
        nv_rs_pci_put(lease);
        CHECK(p.mrrs_sets == mrrs_sets_at_rm);
    }
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(lease->mrrs_changed && lease->saved_mrrs == 512);
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL);
    p.mrrs_set_error = 0;
    p.mrrs_bytes = 4096;
    nv_rs_pci_mrrs_exit(); /* p.driver != NULL -> must skip */
    CHECK(p.mrrs_bytes == 4096);

    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL);
    p.driver = NULL;
    p.mrrs_set_error = 0;
    nv_rs_pci_mrrs_exit();
    CHECK(p.mrrs_bytes == 512 && mrrs_pending_head == NULL);

    /* 9. Intervening MRRS change skips deferred restore. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL && mrrs_pending_head->left_mrrs == 4096);
    p.driver = NULL;
    p.mrrs_set_error = 0;
    p.mrrs_bytes = 256;
    nv_rs_pci_mrrs_exit();
    CHECK(p.mrrs_bytes == 256 && mrrs_pending_head == NULL);

    /* 10. Deferred readback errors fail closed on unload and retain baseline on reopen. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL);
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        p.driver = NULL;
        p.mrrs_set_error = 0;
        p.mrrs_fail_readback = true;
        nv_rs_pci_mrrs_exit();
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 4096 && mrrs_pending_head == NULL);
    }

    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL);
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        pcie_mrrs = 0;
        p.mrrs_set_error = 0;
        p.mrrs_fail_readback = true;
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(p.mrrs_sets == mrrs_sets_before && lease->mrrs_changed && lease->saved_mrrs == 512);
        CHECK(lease->mrrs_reopen_unverified);
        /* Reads recover, but an intervening driver changed MRRS -> skip restore. */
        p.mrrs_fail_readback = false;
        p.mrrs_bytes = 256;
        nv_rs_pci_put(lease);
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 256 && mrrs_pending_head == NULL);
    }

    /* 11. Failed PCI_EXP_DEVCTL read and 0xffff readback are rejected. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_fail_readback = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    p = base_pcie_gpu();
    p.mrrs_devctl_all_ones = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    /* 12. Host bridge no_inc_mrrs skips reductions; matching MRRS is a no-op. */
    pcie_mrrs = 256;
    p = base_pcie_gpu();
    rebar_host_bridge.no_inc_mrrs = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    pcie_mrrs = 512;
    p = base_pcie_gpu();
    rebar_host_bridge.no_inc_mrrs = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);
    rebar_host_bridge.no_inc_mrrs = false;

    /* 13. Explicit write-mismatch rollback and unclamped baseline > MPS. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_mps = 256;
    p.mrrs_write_mismatch_once = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 2 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    p = base_pcie_gpu();
    p.mrrs_bytes = 512;
    p.mrrs_mps = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 1 && p.mrrs_bytes == 4096 && lease->mrrs_changed && lease->saved_mrrs == 512);
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_sets == 2 && p.mrrs_bytes == 512);

    p = base_pcie_gpu();
    p.mrrs_bytes = 128;
    p.mrrs_mps = 256;
    p.mrrs_write_mismatch_once = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 128 && p.mrrs_sets == 2 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    /* 14. Reads fail from the rollback through release: the value verified after the write
     * (256, not the requested 4096) is kept, so exit restores 512 once reads recover. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_mps = 256;
    p.mrrs_write_mismatch_once = 256;
    p.mrrs_read_fail_from = 4; /* #1 baseline, #2 pre-write, #3 verification succeed */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 1 && p.mrrs_bytes == 256);
    CHECK(lease->mrrs_changed && lease->saved_mrrs == 512 && lease->applied_mrrs == 256);
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 512 &&
          mrrs_pending_head->left_mrrs == 256);
    p.mrrs_read_fail_from = 0;
    p.driver = NULL;
    nv_rs_pci_mrrs_exit();
    CHECK(p.mrrs_bytes == 512 && mrrs_pending_head == NULL);

    /* 14b. Only the rollback's internal readback succeeds: its value (4096) is kept when the
     * caller's re-read fails, so the deferred restore is not lost. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_read_fail_at = 3;   /* verification read fails */
    p.mrrs_all_ones_at = 4;    /* rollback pre-write read rejected, so no rollback write */
    p.mrrs_read_fail_from = 6; /* #5 rollback readback succeeds, the re-read fails */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 1 && p.mrrs_bytes == 4096);
    CHECK(lease->mrrs_changed && lease->saved_mrrs == 512 && lease->applied_mrrs == 4096);
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 512 &&
          mrrs_pending_head->left_mrrs == 4096);
    p.mrrs_read_fail_from = 0;
    p.driver = NULL;
    nv_rs_pci_mrrs_exit();
    CHECK(p.mrrs_bytes == 512 && mrrs_pending_head == NULL);

    /* 15. Deferred entry with left_mrrs == 0 never overwrites current MRRS. */
    pcie_mrrs = 0;
    p = base_pcie_gpu();
    p.driver = NULL;
    p.mrrs_bytes = 4096;
    {
        struct nv_rs_mrrs_pending *e = kzalloc(sizeof *e, GFP_KERNEL);
        e->pdev = pci_dev_get(&p);
        e->saved_mrrs = 512;
        e->left_mrrs = 0;
        nv_rs_pci_mrrs_pending_push(e);
    }
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        nv_rs_pci_mrrs_exit();
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 4096 && mrrs_pending_head == NULL);
    }

    /* 16. Post-unbind ownership loss regression: a later owner's MRRS (1024) must NEVER be
     * recorded into left_mrrs when !attempted_restore, nor overwritten on exit after unbind. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_bytes = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096 && lease->saved_mrrs == 256 && lease->applied_mrrs == 4096);
    p.driver = &other;
    p.mrrs_bytes = 1024;
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        nv_rs_pci_put(lease);
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 1024);
        CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 256 &&
              mrrs_pending_head->left_mrrs == 4096);
        p.driver = NULL;
        nv_rs_pci_mrrs_exit();
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 1024 && mrrs_pending_head == NULL);
    }

    /* 17. Unknown applied_mrrs (0) + ownership loss: must NOT read later owner's MRRS or push
     * a deferred entry, so nv_rs_pci_mrrs_exit() leaves later owner's 1024 untouched. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_set_error = -5;
    p.mrrs_read_fail_from = 4; /* both writes error; both readbacks after the rollback fail */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(lease->mrrs_changed && lease->saved_mrrs == 512 && lease->applied_mrrs == 0);
    p.mrrs_set_error = 0;
    p.mrrs_read_fail_from = 0;
    p.driver = &other;
    p.mrrs_bytes = 1024;
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        nv_rs_pci_put(lease);
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 1024);
        CHECK(mrrs_pending_head == NULL);
        p.driver = NULL;
        nv_rs_pci_mrrs_exit();
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 1024);
    }

    /* 18. All-ones pre-write DevCtl read during restore must NOT write 0xffff-derived bits
     * and must retain the baseline until exit. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096 && lease->saved_mrrs == 512 && lease->applied_mrrs == 4096);
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        p.mrrs_all_ones_at = p.mrrs_reads + 1;
        nv_rs_pci_put(lease);
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 4096);
        CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 512 &&
              mrrs_pending_head->left_mrrs == 4096);
        p.mrrs_all_ones_at = 0;
        p.driver = NULL;
        nv_rs_pci_mrrs_exit();
        CHECK(p.mrrs_bytes == 512 && mrrs_pending_head == NULL);
    }

    /* 19. Host bridge no_inc_mrrs rejects MRRS increases with zero writes. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    rebar_host_bridge.no_inc_mrrs = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);
    rebar_host_bridge.no_inc_mrrs = false;

    /* 20. All-ones pre-write DevCtl read during acquisition performs zero writes (fresh and pending). */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_all_ones_at = 2; /* read #1 returns valid 512; pre-write read #2 returns 0xffff */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 512 && !lease->mrrs_changed);
    CHECK(mrrs_pending_head == NULL);
    nv_rs_pci_put(lease);

    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    CHECK(!nv_rs_pci_open(&p, &lease));
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 512 &&
          mrrs_pending_head->left_mrrs == 4096);
    {
        unsigned int mrrs_sets_before = p.mrrs_sets;
        p.mrrs_set_error = 0;
        p.mrrs_all_ones_at = p.mrrs_reads + 2; /* match read #1 OK; pre-write read #2 -> 0xffff */
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(p.mrrs_sets == mrrs_sets_before && p.mrrs_bytes == 4096);
        CHECK(lease->mrrs_changed && lease->saved_mrrs == 512);
        p.mrrs_all_ones_at = 0;
        nv_rs_pci_put(lease);
        CHECK(p.mrrs_bytes == 512 && mrrs_pending_head == NULL);
    }

    /* 21. Acquisition MPS policy (PCIE_BUS_PERFORMANCE vs default raw write). */
    /* 21a: performance mode skips req > MPS with zero writes. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_bus_perf_mode = true;
    p.mrrs_bytes = 128;
    p.mrrs_mps = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 0 && p.mrrs_bytes == 128 && !lease->mrrs_changed);
    nv_rs_pci_put(lease);

    /* 21b: performance mode allows req <= MPS and restores on release. */
    pcie_mrrs = 256;
    p = base_pcie_gpu();
    p.mrrs_bus_perf_mode = true;
    p.mrrs_bytes = 128;
    p.mrrs_mps = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 1 && p.mrrs_bytes == 256 && lease->mrrs_changed && lease->saved_mrrs == 128);
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_sets == 2 && p.mrrs_bytes == 128);

    /* 21c: non-performance mode does not clamp raw write mock. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_bus_perf_mode = false;
    p.mrrs_bytes = 128;
    p.mrrs_mps = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_sets == 1 && p.mrrs_bytes == 4096 && lease->mrrs_changed && lease->saved_mrrs == 128);
    nv_rs_pci_put(lease);
    CHECK(p.mrrs_sets == 2 && p.mrrs_bytes == 128);

    /* 21d: performance mode with pending deferred restore skips override and restores unclamped baseline. */
    pcie_mrrs = 4096;
    p = base_pcie_gpu();
    p.mrrs_bus_perf_mode = false;
    p.mrrs_bytes = 512;
    p.mrrs_mps = 256;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 4096);
    p.mrrs_set_error = -5;
    nv_rs_pci_put(lease);
    CHECK(mrrs_pending_head != NULL && mrrs_pending_head->saved_mrrs == 512 &&
          mrrs_pending_head->left_mrrs == 4096);
    p.mrrs_set_error = 0;
    p.mrrs_bus_perf_mode = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.mrrs_bytes == 512 && !lease->mrrs_changed && mrrs_pending_head == NULL);
    nv_rs_pci_put(lease);

    printf("mrrs_fixture: %u checks passed\n", checks);
    return 0;
}
