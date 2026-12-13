/* Host fixture exercising the production PCIe ReBAR guard, fallback, and rollback path. */
#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_TEST_REBAR
#include "../../../kernel-open/nvidia/pci_adapter.c"
#undef pci_resize_resource
#include <stdio.h>

static struct pci_driver own = {"nvidia_rs"};
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)

static void set_bar_len(struct resource *r, resource_size_t len)
{
    r->end = r->start + len - 1;
}

static struct pci_dev base_rebar_dev(void)
{
    struct pci_dev p = {0};
    p.driver = &own;
    p.vendor = 0x10de;
    p.class = 0x030000;
    p.references = 1;
    p.start = 0x100000;
    p.length = sizeof mmio;
    p.flags = IORESOURCE_MEM;
    /* Start with 256 MiB BAR1 (ReBAR size 8, 64-bit as on real GPUs, so BAR3 is resource 3) and 32 MiB BAR3. */
    set_bar_len(&p.resource[1], 256ULL << 20);
    p.resource[1].flags = IORESOURCE_MEM | IORESOURCE_MEM_64;
    set_bar_len(&p.resource[3], 32ULL << 20);
    p.resource[3].flags = IORESOURCE_MEM;
    return p;
}

static struct pci_dev gb202_rebar_dev(void)
{
    /* RTX PRO 6000 Blackwell Server Edition (GB202, 10de:2bb5): BAR0 is 64-bit, so BAR1 is resource 2
     * (128 GiB) and BAR3 is resource 4. Resource 1 is the upper half of BAR0 and has no length. */
    struct pci_dev p = base_rebar_dev();
    p.flags = IORESOURCE_MEM | IORESOURCE_MEM_64;
    p.resource[2].start = 0x2000000000ULL;
    set_bar_len(&p.resource[2], 128ULL << 30);
    p.resource[2].flags = IORESOURCE_MEM | IORESOURCE_MEM_64;
    p.resource[4] = p.resource[3];
    p.resource[4].start = 0x2ef064000000ULL;
    set_bar_len(&p.resource[4], 32ULL << 20);
    p.resource[1] = (struct resource){0};
    p.resource[3] = (struct resource){0};
    return p;
}

static void reset_rebar_mocks(struct pci_dev *p)
{
    current = p;
    lookup_device = p;
    mock_guest = mock_drop_override = mock_bad_mask = false;
    mock_override_writes = 0;
    mock_tu104_busy_window = false;
    mock_usb = NULL;
    mock_usb_move = tu104_quiesced_usb = false;
    tu104_bar1_override = false;
    rebar_possible_sizes = (1UL << 8) | (1UL << 12) | (1UL << 14); /* 256M, 4G, 16G */
    rebar_host_bridge.preserve_config = false;
    rebar_vga_default = NULL;
    rebar_video_primary = false;
    rebar_pci_cmd = PCI_COMMAND_MEMORY | 0x04;
    rebar_cmd_writes = 0;
    rebar_releases = 0;
    rebar_release_mask = 0;
    rebar_resize_calls = 0;
    rebar_assign_calls = 0;
    memset(rebar_resize_history, 0xff, sizeof rebar_resize_history);
    rebar_enospc_above_size = -1;
    rebar_resize_error_size = -1;
    rebar_assign_leaves_bar1_unset = false;
    rebar_assign_leaves_bar3_unset = false;
    rebar_assign_fail_once = false;
    rebar_assign_zeroes_bar1_flags = false;
    rebar_assign_zeroes_bar3_flags = false;
    rebar_cmd_read_fail = false;
    rebar_cmd_write_fail_at = 0;
    dev_infos = 0;
    dev_warns = 0;
    dev_errs = 0;
}

static void tu104_fixture(struct pci_dev *p)
{
    *p = base_rebar_dev();
    reset_rebar_mocks(p);
    p->device = 0x1e84;
    p->subsystem_vendor = 0x1458;
    p->subsystem_device = 0x4001;
    p->pcie = true;
    p->resource[1].start = 0x1200000000ULL;
    set_bar_len(&p->resource[1], 256ULL << 20);
    p->resource[3].start = 0x11fe000000ULL;
    set_bar_len(&p->resource[3], 32ULL << 20);
    p->resource[3].flags |= IORESOURCE_MEM_64;
    rebar_pci_cmd = PCI_COMMAND_MEMORY;
    tu104_bar1_override = true;
    rebar_possible_sizes = 0x1c0;
    config_space[0x600/4] = 0x9001000b;
    config_space[0x604/4] = 0x02410001;
    config_space[0x60c/4] = 0x1801;
    config_space[0x610/4] = 0x1001;
    config_space[0xbb8/4] = 0x460;
    config_space[0xbbc/4] = 0x1c00;
    config_space[0xbc0/4] = 0x801;
    config_space[0x14/4] = 0xc;
    config_space[0x18/4] = 0x12;
    config_space[0x1c/4] = 0xfe00000c;
    config_space[0x20/4] = 0x11;
}

static void tu104_firmware_layout(struct pci_dev *p)
{
    tu104_fixture(p);
    p->resource[1].start = 0xf800000000ULL;
    p->resource[3].start = 0xf810000000ULL;
    set_bar_len(&p->resource[1], 256ULL << 20);
    set_bar_len(&p->resource[3], 32ULL << 20);
    config_space[0x18/4] = config_space[0x20/4] = 0xf8;
    config_space[0x1c/4] = 0x1000000c;
    rebar_pci_cmd = 3;
}

static void test_tu104(void)
{
    struct pci_dev p;
    struct nv_rs_pci *lease = NULL;

    tu104_fixture(&p);
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(mock_override_writes == 1 && config_space[0x610/4] == 0x1b81);
    CHECK(rebar_resize_calls == 1 && rebar_resize_history[0] == 13);
    CHECK(pci_resource_len(&p, 1) == (8ULL << 30));
    CHECK(rebar_pci_cmd == PCI_COMMAND_MEMORY);
    nv_rs_pci_put(lease);

    for (int i = 0; i < 13; i++) {
        tu104_fixture(&p);
        switch (i) {
        case 0: tu104_bar1_override = false; break;
        case 1: p.subsystem_device++; break;
        case 2: mock_guest = true; break;
        case 3: rebar_vga_default = &p; break;
        case 4: rebar_host_bridge.preserve_config = true; break;
        case 5: config_space[0x604/4]++; break;
        case 6: config_space[0x610/4] |= 0x800; break;
        case 7: config_space[0x60c/4] = 0; break;
        case 8: config_space[0xbc0/4] = 0x803; break;
        case 9: rebar_pci_cmd |= PCI_COMMAND_MASTER; break;
        case 10: config_space[0x18/4]++; break;
        case 11: p.resource[3].child = &p.resource[1]; break;
        case 12: p.devfn = 1; break;
        }
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(!mock_override_writes && !rebar_releases && !rebar_resize_calls);
        CHECK(rebar_pci_cmd & PCI_COMMAND_MEMORY);
        nv_rs_pci_put(lease);
    }

    for (int i = 0; i < 4; i++) {
        tu104_fixture(&p);
        switch (i) {
        case 0: mock_drop_override = true; break;
        case 1: mock_bad_mask = true; break;
        case 2: rebar_enospc_above_size = 12; break;
        case 3: rebar_assign_fail_once = rebar_assign_leaves_bar3_unset = true; break;
        }
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(mock_override_writes == 2 && config_space[0x610/4] == 0x1001);
        CHECK(rebar_resize_calls == (i < 2 ? 0u : i - 1u));
        CHECK(pci_resource_len(&p, 1) == (256ULL << 20));
        CHECK(rebar_pci_cmd == PCI_COMMAND_MEMORY);
        nv_rs_pci_put(lease);
    }

    /* Physical 1458:4001 layout. Size programming succeeds but assignment fails. */
    tu104_firmware_layout(&p);
    mock_tu104_busy_window = rebar_assign_fail_once = rebar_assign_zeroes_bar1_flags = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2 && rebar_assign_calls == 2);
    CHECK(rebar_resize_history[0] == 13 && rebar_resize_history[1] == 8);
    CHECK(rebar_possible_sizes == 0x1c0 && config_space[0x610/4] == 0x1001);
    CHECK(rebar_pci_cmd == 3 && config_space[0xbc0/4] == 0x801);
    CHECK(p.resource[1].start == 0xf800000000ULL && p.resource[1].end == 0xf80fffffffULL);
    CHECK(p.resource[3].start == 0xf810000000ULL && p.resource[3].end == 0xf811ffffffULL);
    nv_rs_pci_put(lease);

    tu104_fixture(&p);
    rebar_assign_leaves_bar1_unset = true;
    CHECK(nv_rs_pci_open(&p, &lease) == -EIO);
    CHECK(!(rebar_pci_cmd & PCI_COMMAND_MEMORY));
}

static void tu104_usb_fixture(struct pci_dev *p, struct pci_dev *usb)
{
    int i;

    tu104_firmware_layout(p);
    p->resource[1].parent = p->resource[3].parent = &mock_window;
    *usb = (struct pci_dev){
        .vendor = 0x10de, .device = 0x1ad8, .class = 0x0c0330,
        .subsystem_vendor = 0x1458, .subsystem_device = 0x4001,
        .references = 1, .devfn = 2,
    };
    for (i = 0; i < 2; ++i) {
        int bar = i ? 3 : 0;
        struct resource *r = &usb->resource[bar];

        r->parent = &mock_window;
        r->flags = IORESOURCE_MEM | IORESOURCE_MEM_64 | IORESOURCE_PREFETCH;
        r->start = 0xf812000000ULL + (i ? 0x40000 : 0);
        set_bar_len(r, i ? 0x10000 : 0x40000);
        mock_usb_config[4+bar] = (u32)r->start | 0xc;
        mock_usb_config[5+bar] = (u32)(r->start >> 32);
    }
    tu104_quiesced_usb = true;
    mock_usb = usb;
    mock_usb_cmd = PCI_COMMAND_MEMORY;
    mock_usb_releases = mock_usb_assigns = 0;
    mock_usb_writes = mock_usb_write_fail_at = 0;
    mock_usb_stuck_bar = mock_usb_fail_bar = -1;
}

static void test_tu104_usb(void)
{
    struct pci_dev p, usb;
    struct nv_rs_pci *lease = NULL;
    int i;

    tu104_usb_fixture(&p, &usb);
    mock_usb_move = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(mock_usb_releases == 2 && mock_usb_assigns == 2);
    CHECK(usb.resource[0].start == 0x11fdf00000ULL && usb.resource[3].start == 0x11fdf40000ULL);
    CHECK(usb.references == 1 && !usb.dev.locked && mock_usb_cmd == PCI_COMMAND_MEMORY);
    CHECK(config_space[0xbc0/4] == 0xd01);
    CHECK(config_space[0x18/4] == 0x12 && config_space[0x14/4] == 0xc);
    CHECK(config_space[0x20/4] == 0x11 && config_space[0x1c/4] == 0xfe00000c);
    CHECK(nv_rs_pci_tu104_bar1_expanded(lease));
    CHECK(p.resource[1].start == 0x1200000000ULL && p.resource[1].end == 0x13ffffffffULL);
    CHECK(p.resource[3].start == 0x11fe000000ULL && p.resource[3].end == 0x11ffffffffULL);
    CHECK(rebar_pci_cmd == 3 && rebar_possible_sizes == 0x3fc0);
    nv_rs_pci_put(lease);

    /* Enabling sibling handling alone must never acquire or change that device. */
    tu104_usb_fixture(&p, &usb);
    tu104_bar1_override = false;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!nv_rs_pci_tu104_bar1_expanded(lease));
    CHECK(!mock_override_writes && !mock_usb_writes && !rebar_cmd_writes);
    CHECK(!mock_usb_releases && !mock_usb_assigns && !rebar_resize_calls);
    CHECK(usb.references == 1 && !usb.dev.locked);
    nv_rs_pci_put(lease);

    for (i = 0; i < 15; i++) {
        tu104_usb_fixture(&p, &usb);
        switch (i) {
        case 0: mock_usb = NULL; break;
        case 1: usb.driver = &own; break;
        case 2: usb.enables = 1; break;
        case 3: usb.dev.locked = true; break;
        case 4: mock_usb_cmd |= PCI_COMMAND_MASTER; break;
        case 5: usb.current_state = 3; break;
        case 6: usb.resource[3].child = &usb.resource[0]; break;
        case 7: usb.disconnected = true; break;
        case 8: usb.device++; break;
        case 9: usb.resource[0].parent = NULL; break;
        case 10: mock_usb_config[4] = 0; break;
        case 11: usb.resource[0].flags |= IORESOURCE_BUSY; break;
        case 12: usb.subsystem_device++; break;
        case 13: usb.resource[3].parent = &p.resource[0]; break;
        case 14: usb.is_virtfn = true; break;
        }
        CHECK(!nv_rs_pci_open(&p, &lease));
        CHECK(!mock_usb_releases && !rebar_resize_calls);
        CHECK(!nv_rs_pci_tu104_bar1_expanded(lease));
        CHECK(usb.references == 1 && usb.dev.locked == (i == 3));
        CHECK(rebar_possible_sizes == 0x1c0 && rebar_pci_cmd == 3);
        nv_rs_pci_put(lease);
    }

    /* Partial release, failure to grow, and failure to restore the second BAR. */
    for (i = 0; i < 3; i++) {
        tu104_usb_fixture(&p, &usb);
        rebar_enospc_above_size = 8;
        if (i == 0)
            mock_usb_stuck_bar = 3;
        if (i == 2)
            mock_usb_fail_bar = 3;
        CHECK(nv_rs_pci_open(&p, &lease) == (i == 2 ? -EIO : 0));
        CHECK(usb.references == 1 && !usb.dev.locked);
        CHECK(mock_usb_assigns == (i ? 2 : 1));
        CHECK(rebar_resize_calls == (i ? 1 : 0));
        CHECK(mock_usb_cmd == (i == 2 ? 0 : PCI_COMMAND_MEMORY));
        CHECK(rebar_pci_cmd == (i == 2 ? 1 : 3) && rebar_possible_sizes == 0x1c0);
        if (i != 2)
            nv_rs_pci_put(lease);
    }
    /* Fail disable or restore of USB decode, then fail the first of two
     * reassignments. Always release the lock and reference, and try BAR3. */
    for (i = 0; i < 3; ++i) {
        tu104_usb_fixture(&p, &usb);
        rebar_enospc_above_size = 8;
        if (i == 2)
            mock_usb_fail_bar = 0;
        else
            mock_usb_write_fail_at = i + 1;
        CHECK(nv_rs_pci_open(&p, &lease) == (i == 0 ? 0 : -EIO));
        CHECK(usb.references == 1 && !usb.dev.locked);
        CHECK(mock_usb_releases == (i == 0 ? 0 : 2));
        CHECK(mock_usb_assigns == (i == 0 ? 0 : 2));
        CHECK(usb.resource[3].parent == &mock_window);
        CHECK(rebar_possible_sizes == 0x1c0 && config_space[0x610/4] == 0x1001);
        CHECK(mock_usb_cmd == (i == 0 ? PCI_COMMAND_MEMORY : 0));
        CHECK(rebar_pci_cmd == (i == 0 ? 3 : 1));
        if (i == 0)
            nv_rs_pci_put(lease);
        else
            CHECK(!lease);
    }

    tu104_usb_fixture(&p, &usb);
    tu104_quiesced_usb = false;
    rebar_enospc_above_size = 8;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(!mock_usb_releases && !mock_usb_assigns && usb.references == 1);
    nv_rs_pci_put(lease);
    mock_usb = NULL;
}

int main(void)
{
    struct pci_dev p;
    struct nv_rs_pci *lease = NULL;
    struct resource child_fb = {0};

    test_tu104();
    test_tu104_usb();

    /* 1. Default VGA primary GPU: never disables PCI_COMMAND_MEMORY or releases BAR1/BAR3. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_vga_default = &p;
    rebar_video_primary = false;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_cmd_writes == 0 && rebar_releases == 0 && rebar_resize_calls == 0);
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(pci_resource_len(&p, 1) == (256ULL << 20));
    CHECK(dev_infos == 1);
    nv_rs_pci_put(lease);

#if defined(NV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE) && IS_ENABLED(CONFIG_VIDEO)
    /* 2. Primary display reported via video_is_primary_device() when CONFIG_VIDEO=y. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_video_primary = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_cmd_writes == 0 && rebar_releases == 0 && rebar_resize_calls == 0);
    CHECK(dev_infos == 1);
    nv_rs_pci_put(lease);
#endif

    /* 3. Claimed BAR1 child resource (e.g. simpledrm/efifb): skips resize completely. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    p.resource[1].child = &child_fb;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_cmd_writes == 0 && rebar_releases == 0 && rebar_resize_calls == 0);
    CHECK(pci_resource_len(&p, 1) == (256ULL << 20));
    CHECK(dev_infos == 1);
    nv_rs_pci_put(lease);

    /* 4. Claimed BAR3 child resource: skips resize completely. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    p.resource[3].child = &child_fb;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_cmd_writes == 0 && rebar_releases == 0 && rebar_resize_calls == 0);
    CHECK(dev_infos == 1);
    nv_rs_pci_put(lease);

    /* 5. preserve_config host bridge: skips resize silently. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_host_bridge.preserve_config = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_cmd_writes == 0 && rebar_releases == 0 && rebar_resize_calls == 0);
    CHECK(dev_infos == 0);
    nv_rs_pci_put(lease);

    /* 6. Non-primary GPU with -ENOSPC on 16G falls back to 4G and restores PCI_COMMAND. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_enospc_above_size = 12; /* 16G (14) -> -ENOSPC; 4G (12) -> succeeds */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_cmd_writes == 2);
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(rebar_release_mask == ((1u << 1) | (1u << 3)));
    CHECK(rebar_resize_calls == 2);
    CHECK(rebar_resize_history[0] == 14 && rebar_resize_history[1] == 12);
    CHECK(rebar_assign_calls == 1);
    CHECK(pci_resource_len(&p, 1) == (4096ULL << 20));
    CHECK(!(p.resource[1].flags & IORESOURCE_UNSET));
    CHECK(!(p.resource[3].flags & IORESOURCE_UNSET));
    CHECK(dev_warns == 0);
    nv_rs_pci_put(lease);

    /* 7. Assignment failure on BAR1 triggers rollback to old_size (256M) and restores PCI_COMMAND. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_assign_leaves_bar1_unset = true;
    rebar_assign_fail_once = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2);
    CHECK(rebar_resize_history[0] == 14 && rebar_resize_history[1] == 8);
    CHECK(rebar_assign_calls == 2);
    CHECK(pci_resource_len(&p, 1) == (256ULL << 20));
    CHECK(!(p.resource[1].flags & IORESOURCE_UNSET));
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(dev_warns == 0);
    nv_rs_pci_put(lease);

    /* 8. Assignment failure on BAR3 also triggers rollback to old_size and restores PCI_COMMAND. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_assign_leaves_bar3_unset = true;
    rebar_assign_fail_once = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2);
    CHECK(rebar_resize_history[0] == 14 && rebar_resize_history[1] == 8);
    CHECK(rebar_assign_calls == 2);
    CHECK(pci_resource_len(&p, 1) == (256ULL << 20));
    CHECK(!(p.resource[3].flags & IORESOURCE_UNSET));
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    nv_rs_pci_put(lease);

    /* 9. Persistent BAR1 unassigned after failed restore logs warnings and still restores PCI_COMMAND. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_assign_leaves_bar1_unset = true;
    rebar_assign_fail_once = false;
    rebar_resize_error_size = 8;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2);
    CHECK(rebar_resize_history[0] == 14 && rebar_resize_history[1] == 8);
    CHECK(rebar_assign_calls == 2);
    CHECK(dev_warns == 2);
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    nv_rs_pci_put(lease);

    /* 9. BAR index helper. The usual layout has a 32-bit BAR0, so BAR1 is resource 1 and BAR3 is resource 3. */
    p = base_rebar_dev();
    CHECK(nv_rs_pci_bar_index(&p, 0) == 0);
    CHECK(nv_rs_pci_bar_index(&p, 1) == 1);
    CHECK(nv_rs_pci_bar_index(&p, 2) == 3);

    /* 10. RTX PRO 6000 Blackwell Server Edition (GB202, 10de:2bb5): BAR0 is 64-bit, so BAR1 is resource 2
     * (128 GiB) and BAR3 is resource 4. Resource 1 is the upper half of BAR0 and has no length. */
    p = base_rebar_dev();
    reset_rebar_mocks(&p);
    p.flags = IORESOURCE_MEM | IORESOURCE_MEM_64;
    p.resource[2].start = 0x2000000000ULL;
    set_bar_len(&p.resource[2], 128ULL << 30);
    p.resource[2].flags = IORESOURCE_MEM | IORESOURCE_MEM_64;
    p.resource[4] = p.resource[3];
    p.resource[4].start = 0x2ef064000000ULL;
    set_bar_len(&p.resource[4], 32ULL << 20);
    p.resource[1] = (struct resource){0};
    p.resource[3] = (struct resource){0};
    CHECK(nv_rs_pci_bar_index(&p, 1) == 2);
    CHECK(nv_rs_pci_bar_index(&p, 2) == 4);
    CHECK(!nv_rs_pci_open(&p, &lease));
    {
        u64 bar1_bytes = 0;
        CHECK(!nv_rs_pci_bar1_bytes(lease, &bar1_bytes));
        CHECK(bar1_bytes == (128ULL << 30));
    }
    /* The BAR1 and BAR3 mappings use resources 2 and 4, not the empty resources 1 and 3. */
    CHECK(!nv_rs_pci_bar1_map(lease, 0, 2ULL << 20) && last_iomap_bar == 2);
    nv_rs_pci_bar1_unmap(lease);
    CHECK(!nv_rs_pci_bar2_map(lease, 32ULL << 20) && last_iomap_bar == 4);
    nv_rs_pci_bar2_unmap(lease);
    CHECK(rebar_resize_calls == 0);
    nv_rs_pci_put(lease);

    /* 11. GB202 layout with a larger ReBAR size (256 GiB): the grow path releases and resizes
     * resources 2 and 4, never the empty resources 1 and 3. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18); /* 256M, 128G, 256G */
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_release_mask == ((1u << 2) | (1u << 4)));
    CHECK(rebar_resize_calls == 1 && rebar_resize_history[0] == 18);
    CHECK(rebar_assign_calls == 1);
    CHECK(pci_resource_len(&p, 2) == (256ULL << 30));
    CHECK(!(p.resource[2].flags & IORESOURCE_UNSET) && !(p.resource[4].flags & IORESOURCE_UNSET));
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(dev_warns == 0);
    nv_rs_pci_put(lease);

    /* 12. Linux 6.18+ zeroes the flags of a BAR it fails to assign. The rollback must see that as a
     * lost BAR1 (it has no IORESOURCE_UNSET bit), put back its flags (with IORESOURCE_MEM_64, so BAR3
     * stays at resource 4) and restore the old 128 GiB size. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_assign_zeroes_bar1_flags = true;
    rebar_assign_fail_once = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2);
    CHECK(rebar_resize_history[0] == 18 && rebar_resize_history[1] == 17);
    CHECK(rebar_assign_calls == 2);
    CHECK((p.resource[2].flags & (IORESOURCE_MEM | IORESOURCE_MEM_64)) == (IORESOURCE_MEM | IORESOURCE_MEM_64));
    CHECK(!(p.resource[2].flags & IORESOURCE_UNSET));
    CHECK(pci_resource_len(&p, 2) == (128ULL << 30));
    CHECK(nv_rs_pci_bar_index(&p, 1) == 2 && nv_rs_pci_bar_index(&p, 2) == 4);
    CHECK(!(p.resource[4].flags & IORESOURCE_UNSET));
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(dev_warns == 0);
    nv_rs_pci_put(lease);

    /* 13. The same for BAR3: flags zeroed by a failed assignment still count as unassigned, so the
     * rollback restores the old BAR1 size and BAR3 gets its flags back. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_assign_zeroes_bar3_flags = true;
    rebar_assign_fail_once = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2);
    CHECK(rebar_resize_history[0] == 18 && rebar_resize_history[1] == 17);
    CHECK(rebar_assign_calls == 2);
    CHECK((p.resource[4].flags & IORESOURCE_MEM) && !(p.resource[4].flags & IORESOURCE_UNSET));
    CHECK(pci_resource_len(&p, 4) == (32ULL << 20));
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(dev_warns == 0);
    nv_rs_pci_put(lease);

    /* 14. BAR1 zeroed and no resize to undo (the resize failed with -EIO): BAR1 keeps its 128 GiB size and
     * its flags for a later assignment, and the warning says it is still unassigned. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_resize_error_size = 18;
    rebar_assign_zeroes_bar1_flags = true;
    rebar_assign_fail_once = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 1 && rebar_assign_calls == 1);
    CHECK((p.resource[2].flags & (IORESOURCE_MEM | IORESOURCE_MEM_64 | IORESOURCE_UNSET)) ==
          (IORESOURCE_MEM | IORESOURCE_MEM_64 | IORESOURCE_UNSET));
    CHECK(pci_resource_len(&p, 2) == (128ULL << 30));
    CHECK(nv_rs_pci_bar_index(&p, 2) == 4);
    CHECK(rebar_pci_cmd == (PCI_COMMAND_MEMORY | 0x04));
    CHECK(dev_warns == 1);
    nv_rs_pci_put(lease);

    /* 15. The grow resize works, the assignment resets BAR1, and the resize back to 128 GiB fails before it
     * writes the ReBAR register: the card still decodes 256 GiB, so BAR1 must be put back at 256 GiB, not at
     * the old size, before the second assignment. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_resize_error_size = 17;
    rebar_assign_zeroes_bar1_flags = true;
    rebar_assign_fail_once = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2 && rebar_resize_history[0] == 18 && rebar_resize_history[1] == 17);
    CHECK(rebar_assign_calls == 2);
    CHECK((p.resource[2].flags & (IORESOURCE_MEM | IORESOURCE_MEM_64)) == (IORESOURCE_MEM | IORESOURCE_MEM_64));
    CHECK(!(p.resource[2].flags & IORESOURCE_UNSET));
    CHECK(pci_resource_len(&p, 2) == (256ULL << 30));
    CHECK(nv_rs_pci_bar_index(&p, 2) == 4);
    CHECK(dev_warns == 1);
    nv_rs_pci_put(lease);

    /* 16. As 15, but every assignment resets BAR1: the second reset must also restore 256 GiB. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_resize_error_size = 17;
    rebar_assign_zeroes_bar1_flags = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2 && rebar_assign_calls == 2);
    CHECK((p.resource[2].flags & (IORESOURCE_MEM | IORESOURCE_MEM_64 | IORESOURCE_UNSET)) ==
          (IORESOURCE_MEM | IORESOURCE_MEM_64 | IORESOURCE_UNSET));
    CHECK(pci_resource_len(&p, 2) == (256ULL << 30));
    CHECK(dev_warns == 2);
    nv_rs_pci_put(lease);

    /* 17. The resize back to 128 GiB works but the second assignment resets BAR1 again: it comes back at
     * 128 GiB, the size the card now decodes. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_assign_zeroes_bar1_flags = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 2 && rebar_resize_history[1] == 17 && rebar_assign_calls == 2);
    CHECK(p.resource[2].flags & IORESOURCE_UNSET);
    CHECK(pci_resource_len(&p, 2) == (128ULL << 30));
    CHECK(dev_warns == 1);
    nv_rs_pci_put(lease);

    /* 18. PCI_COMMAND cannot be read: nothing is released or resized, and BAR1 keeps its 128 GiB placement. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_cmd_read_fail = true;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 0 && rebar_releases == 0 && rebar_cmd_writes == 0);
    CHECK(!(p.resource[2].flags & IORESOURCE_UNSET) && pci_resource_len(&p, 2) == (128ULL << 30));
    CHECK(dev_warns == 1 && dev_errs == 0);
    nv_rs_pci_put(lease);

    /* 19. Memory decoding cannot be turned off: nothing is released or resized. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_cmd_write_fail_at = 1;
    CHECK(!nv_rs_pci_open(&p, &lease));
    CHECK(rebar_resize_calls == 0 && rebar_releases == 0 && rebar_cmd_writes == 1);
    CHECK(rebar_pci_cmd & PCI_COMMAND_MEMORY);
    CHECK(!(p.resource[2].flags & IORESOURCE_UNSET) && pci_resource_len(&p, 2) == (128ULL << 30));
    CHECK(dev_warns == 1 && dev_errs == 0);
    nv_rs_pci_put(lease);

    /* 20. The grow works but PCI_COMMAND cannot be written back: probe fails instead of running with memory
     * decoding off. */
    p = gb202_rebar_dev();
    reset_rebar_mocks(&p);
    rebar_possible_sizes = (1UL << 8) | (1UL << 17) | (1UL << 18);
    rebar_cmd_write_fail_at = 2;
    lease = NULL;
    CHECK(nv_rs_pci_open(&p, &lease) == -EIO);
    CHECK(lease == NULL && rebar_resize_calls == 1 && rebar_cmd_writes == 2);
    CHECK(dev_errs == 1);

    CHECK(allocations == 0 && warnings == 0);
    printf("{\"production_rebar_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
