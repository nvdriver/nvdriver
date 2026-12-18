/* Host fixture exercising PCIe Relaxed Ordering (NVreg_EnablePCIERelaxedOrderingMode). */
#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_TEST_RELAXED_ORDERING
#include "../../../kernel-open/nvidia/pci_adapter.c"
#include <stdio.h>

static struct pci_driver own = {"nvidia_rs"};
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)

static struct pci_dev base_pcie_gpu(void)
{
    struct pci_dev p = {0};
    p.driver = &own;
    p.vendor = 0x10de;
    p.class = 0x030000;
    p.references = 1;
    p.start = 0x100000;
    p.length = sizeof mmio;
    p.flags = IORESOURCE_MEM;
    p.pcie = true;
    p.device_control = 0x0020; /* MaxPayloadSize=256B, RELAX_EN=0 */
    return p;
}

static void reset_counters(void)
{
    (void)current;
    dev_infos = 0;
    dev_warns = 0;
    fail_at = 0;
}

int main(void)
{
    struct pci_dev p, sw, rp;
    struct pci_bus gpu_bus, sw_bus;
    struct nv_rs_pci *lease = NULL;

    /* 1. Default mode 0: leaves PCI_EXP_DEVCTL untouched. */
    enable_pcie_relaxed_ordering = 0;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 0);
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && p.devctl_clears == 0);
    CHECK(dev_infos == 0 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 2. Mode 1 on clean PCIe GPU: sets RELAX_EN, verifies readback, restores on release. */
    enable_pcie_relaxed_ordering = 1;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 1);
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 1 && p.devctl_clears == 0);
    CHECK(dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_clears == 1);

    /* 3. Mode 1 when firmware already enabled RELAX_EN: leaves bit set on release. */
    p = base_pcie_gpu();
    p.device_control = 0x0020 | PCI_EXP_DEVCTL_RELAX_EN;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 0 && p.devctl_clears == 0);
    CHECK(dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_clears == 0);

    /* 4. Mode 1 on device flagged NO_RELAXED_ORDERING: skips and warns. */
    p = base_pcie_gpu();
    p.dev_flags = PCI_DEV_FLAGS_NO_RELAXED_ORDERING;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 5. Mode 1 behind 2-hop upstream root port with NO_RELAXED_ORDERING quirk: skips. */
    rp = (struct pci_dev){ .dev_flags = PCI_DEV_FLAGS_NO_RELAXED_ORDERING };
    sw_bus = (struct pci_bus){ .self = &rp };
    sw = (struct pci_dev){ .bus = &sw_bus };
    gpu_bus = (struct pci_bus){ .self = &sw };
    p = base_pcie_gpu();
    p.bus = &gpu_bus;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);

    /* 6. Mode 2 (force) overrides upstream NO_RELAXED_ORDERING quirk and still restores on close. */
    enable_pcie_relaxed_ordering = 2;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 2);
    p = base_pcie_gpu();
    p.bus = &gpu_bus;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 1 && dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_clears == 1);

    /* 7. Non-PCIe device skips cleanly in both mode 1 and mode 2. */
    p = base_pcie_gpu();
    p.pcie = false;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 0 && dev_infos == 1 && dev_warns == 0);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 8. Hardwired-0 RELAX_EN (readback does not stick): warns and skips clear on close. */
    enable_pcie_relaxed_ordering = 1;
    p = base_pcie_gpu();
    p.devctl_ignore_set = true;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 1 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 9. Disconnected device on teardown skips config clear cleanly. */
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    p.disconnected = true;
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 10. Read/write config errors warn without failing probe or clearing on close. */
    p = base_pcie_gpu();
    p.devctl_read_error = -EIO;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    p = base_pcie_gpu();
    p.devctl_write_error = -EIO;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.devctl_sets == 1 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 11. Unsupported mode (> 2) is rejected and never bypasses topology checks. */
    enable_pcie_relaxed_ordering = 3;
    CHECK(nv_rs_pci_relaxed_ordering_mode() == 0);
    p = base_pcie_gpu();
    p.bus = &gpu_bus;
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_sets == 0 && dev_warns == 1);
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 0);

    /* 12. Successful set followed by verification readback failure retains restore obligation. */
    enable_pcie_relaxed_ordering = 1;
    p = base_pcie_gpu();
    p.devctl_read_fail_at = 2; /* initial read succeeds, post-set verification read fails */
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(p.device_control == (0x0020 | PCI_EXP_DEVCTL_RELAX_EN));
    CHECK(p.devctl_sets == 1 && dev_warns == 1);
    CHECK(!nv_rs_pci_relaxed_ordering_active(lease));
    nv_rs_pci_put(lease);
    CHECK(p.device_control == 0x0020);
    CHECK(p.devctl_clears == 1);

    /* 13. Failed clear on release logs warning cleanly, and active flag tracks confirmed state. */
    p = base_pcie_gpu();
    reset_counters();
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(nv_rs_pci_relaxed_ordering_active(lease));
    p.devctl_write_error = -EIO;
    nv_rs_pci_put(lease);
    CHECK(p.devctl_clears == 1 && dev_warns == 1);
    CHECK(!nv_rs_pci_relaxed_ordering_active(NULL));

    CHECK(allocations == 0);
    printf("{\"production_relaxed_ordering_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
