// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stdio.h>
#include <string.h>

#define NV_RS_PLATFORM_HOST_FIXTURE 1
#include "platform_driver.c"

static void put32(u8 *b, size_t off, u32 v) {
    b[off] = (u8)(v & 0xffU);
    b[off + 1] = (u8)((v >> 8) & 0xffU);
    b[off + 2] = (u8)((v >> 16) & 0xffU);
    b[off + 3] = (u8)((v >> 24) & 0xffU);
}

int main(void) {
    static u32 bar0[0x2000 / 4];
    struct platform_device pdev;
    struct clk c_gpu = { .rate_hz = 675000000UL }, c_pwr = {0}, c_fuse = {0};
    struct reset_control rst = {0};
    struct nv_rs_platform_gpu *g;
    u32 val = 0;
    u64 phys = 0, len = 0;

    memset(&pdev, 0, sizeof(pdev));
    pdev.name = "17000000.gpu";
    pdev.res[0].start = 0x17000000ULL;
    pdev.res[0].end = 0x17001fffULL;
    pdev.res[0].flags = IORESOURCE_MEM;
    pdev.num_resources = 1;
    pdev.irqs[0] = 70;
    pdev.irqs[1] = 71;
    pdev.num_irqs = 2;
    pdev.clk_gpu = &c_gpu;
    pdev.clk_pwr = &c_pwr;
    pdev.clk_fuse = &c_fuse;
    pdev.rst_gpu = &rst;
    pdev.mmio_bar0 = bar0;

    bar0[0] = 0x15b000a2U;
    bar0[0xa00 / 4] = 0x15b000a2U;

    /* Default opt-in off: must neither register nor bind. */
    assert(nv_rs_platform_driver_register() == 0);
    assert(nv_rs_mock_plat_registered == 0);
    assert(nv_rs_platform_probe(&pdev) == -ENODEV);

    /* Enable tegra_gv11b=1 and probe GV11B. */
    tegra_gv11b = true;
    assert(nv_rs_platform_driver_register() == 0);
    assert(nv_rs_mock_plat_registered == 1);
    assert(nv_rs_platform_probe(&pdev) == 0);
    g = (struct nv_rs_platform_gpu *)platform_get_drvdata(&pdev);
    assert(g != NULL);
    assert(nv_rs_platform_boot0(g) == 0x15b000a2U);
    assert(nv_rs_platform_boot42(g) == 0x15b000a2U);
    assert(nv_rs_platform_is_gv11b(nv_rs_platform_boot42(g)));
    assert(nv_rs_platform_dma_bits(g) == 40U);
    assert(nv_rs_platform_irq_stall(g) == 70);
    assert(nv_rs_platform_irq_nonstall(g) == 71);
    assert(c_gpu.enabled == 1 && c_pwr.enabled == 1 && c_fuse.enabled == 1);
    assert(rst.deasserted == 1);
    assert(pdev.dev.pm_enabled && pdev.dev.pm_usage == 1);
    assert(nv_rs_platform_bar0_info(g, &phys, &len) == 0);
    assert(phys == 0x17000000ULL && len == 0x2000ULL);
#ifndef ENOSPC
#define ENOSPC 28
#endif
    assert(nv_rs_mock_rmapi_registered == 1);
    assert(nv_rs_mock_hwmon_registered == 1);
    assert(nv_rs_mock_hwmon_gpu_id == NV_RS_PLAT_GPU_ID);
    assert(nv_rs_mock_hwmon_cap_mw == 15000U && nv_rs_mock_hwmon_tmax == 95U && nv_rs_mock_hwmon_tcrit == 105U);
    assert(nv_rs_mock_hwmon_sample.gpc_mhz == 675U);
    assert(nv_rs_mock_rmapi_early_read_rc == 0 && nv_rs_mock_rmapi_early_boot42 == 0x15b000a2U);
    assert(nv_rs_mock_rmapi_desc.domain == NV_RS_PLAT_DOMAIN);
    assert(nv_rs_mock_rmapi_desc.device == NV_RS_GV11B_PCI_DEVICE);
    assert(nv_rs_mock_rmapi_desc.boot0 == 0x15b000a2U);
    assert(nv_rs_mock_rmapi_desc.bar0 == 0x17000000ULL);
    assert(nv_rs_mock_rmapi_read32 != NULL);
    assert(nv_rs_mock_rmapi_read32(nv_rs_mock_rmapi_cookie, 0xa00, &val) == 0 && val == 0x15b000a2U);
    assert(nv_rs_platform_write32(g, 0x100, 0x1234abcdU) == 0);
    assert(nv_rs_platform_read32(g, 0x100, &val) == 0 && val == 0x1234abcdU);
    assert(nv_rs_platform_read32(g, 0x101, &val) == -EINVAL);
    assert(nv_rs_platform_read32(g, 0x2000, &val) == -ERANGE);

    nv_rs_platform_remove(&pdev);
    assert(nv_rs_mock_rmapi_registered == 0);
    assert(nv_rs_mock_hwmon_registered == 0);
    assert(nv_rs_mock_rmapi_read32 == NULL);
    assert(!nv_rs_mock_gpu_in_use);
    assert(c_gpu.enabled == 0 && c_pwr.enabled == 0 && c_fuse.enabled == 0);
    assert(rst.deasserted == 0);
    assert(!pdev.dev.pm_enabled && pdev.dev.pm_usage == 0);

    /* RMAPI add failure must roll back the reader kref cleanly without leaking g. */
    nv_rs_mock_rmapi_add_fail = -ENOSPC;
    assert(nv_rs_platform_probe(&pdev) == 0);
    assert(nv_rs_mock_rmapi_registered == 0);
    nv_rs_platform_remove(&pdev);
    nv_rs_mock_rmapi_add_fail = 0;
    assert(!nv_rs_mock_gpu_in_use);

    /* All-ones BOOT_0 read must fail probe cleanly even if BOOT_42 looks valid. */
    bar0[0] = U32_MAX;
    bar0[0xa00 / 4] = 0x15b000a2U;
    assert(nv_rs_platform_probe(&pdev) == -ENODEV);
    assert(nv_rs_mock_rmapi_registered == 0);
    assert(!nv_rs_mock_gpu_in_use);
    assert(c_gpu.enabled == 0 && rst.deasserted == 0 && !pdev.dev.pm_enabled);

    /* Non-GV11B chip tuple must fail probe cleanly with full rollback. */
    bar0[0] = 0x15b000a2U;
    bar0[0xa00 / 4] = 0x140000a1U;
    assert(nv_rs_platform_probe(&pdev) == -ENODEV);
    assert(nv_rs_mock_rmapi_registered == 0);
    assert(!nv_rs_mock_gpu_in_use);
    assert(c_gpu.enabled == 0 && rst.deasserted == 0 && !pdev.dev.pm_enabled);

    /* PR-C2: GV11B firmware bundle load/rollback, sysmem BAR2 bind, and platform IRQs. */
    {
        static u8 acr_buf[24832];
        static u8 pmu_bl_buf[1280];
        static u8 sig_buf[108];
        static u8 pmu_desc_buf[0x290];
        static u8 pmu_img_buf[0x500];
        static u8 fecs_buf[528];
        static u8 gpccs_buf[528];
        static u8 net_buf[24];
        static u8 inst_page[4096];
        static struct firmware fw_objs[NV_RS_GV11B_FW_COUNT];
        u64 inst_dma = 0;
        u32 bar2_reg = 0;
        unsigned int i;

        put32(acr_buf, 0x00, 0x10deU);
        put32(acr_buf, 0x04, 1U);
        put32(acr_buf, 0x08, 0x6100U);
        put32(acr_buf, 0x0c, 0x100U);
        put32(acr_buf, 0x10, 0x200U);
        put32(acr_buf, 0x14, 0x5f00U);

        put32(pmu_bl_buf, 0x00, 0x10deU);
        put32(pmu_bl_buf, 0x04, 1U);
        put32(pmu_bl_buf, 0x08, 0x500U);
        put32(pmu_bl_buf, 0x0c, 0x100U);
        put32(pmu_bl_buf, 0x10, 0x200U);
        put32(pmu_bl_buf, 0x14, 0x300U);

        put32(pmu_desc_buf, 0x00, 0x290U);
        put32(pmu_desc_buf, 0x04, 0x400U);
        put32(pmu_desc_buf, 0x54, 0x100U);
        put32(pmu_desc_buf, 0x58, 0x5e00U);
        put32(pmu_desc_buf, 0x5c, 0x5e00U);
        put32(pmu_desc_buf, 0x64, 0x400U);

        put32(fecs_buf, 0x04, 0x100U);
        put32(fecs_buf, 0x08, 0x7e00U);
        put32(fecs_buf, 0x0c, 0x7e00U);

        put32(gpccs_buf, 0x04, 0x100U);
        put32(gpccs_buf, 0x08, 0x3400U);
        put32(gpccs_buf, 0x0c, 0x3400U);

        put32(net_buf, 0x04, 1U);
        put32(net_buf, 0x08, 1U);
        put32(net_buf, 0x0c, 4U);
        put32(net_buf, 0x10, 20U);

        fw_objs[0] = (struct firmware){ .size = sizeof(acr_buf), .data = acr_buf };
        fw_objs[1] = (struct firmware){ .size = sizeof(pmu_bl_buf), .data = pmu_bl_buf };
        fw_objs[2] = (struct firmware){ .size = sizeof(sig_buf), .data = sig_buf };
        fw_objs[3] = (struct firmware){ .size = sizeof(pmu_desc_buf), .data = pmu_desc_buf };
        fw_objs[4] = (struct firmware){ .size = sizeof(pmu_img_buf), .data = pmu_img_buf };
        fw_objs[5] = (struct firmware){ .size = sizeof(fecs_buf), .data = fecs_buf };
        fw_objs[6] = (struct firmware){ .size = sizeof(sig_buf), .data = sig_buf };
        fw_objs[7] = (struct firmware){ .size = sizeof(gpccs_buf), .data = gpccs_buf };
        fw_objs[8] = (struct firmware){ .size = sizeof(sig_buf), .data = sig_buf };
        fw_objs[9] = (struct firmware){ .size = sizeof(net_buf), .data = net_buf };
        for (i = 0; i < NV_RS_GV11B_FW_COUNT; i++)
            nv_rs_mock_fw_table[i] = &fw_objs[i];

        bar0[0] = 0x15b000a2U;
        bar0[0xa00 / 4] = 0x15b000a2U;
        assert(nv_rs_platform_probe(&pdev) == 0);
        g = (struct nv_rs_platform_gpu *)platform_get_drvdata(&pdev);

        /* Partial request_firmware failure must release earlier blobs (0 held). */
        nv_rs_mock_fw_fail_idx = 5;
        assert(nv_rs_platform_load_gv11b_fw(g) == -ENOENT);
        assert(nv_rs_mock_fw_held == 0);
        nv_rs_mock_fw_fail_idx = -1;

        /* Validation failure must also release all 10 blobs cleanly. */
        fw_objs[2].size = 64U;
        assert(nv_rs_platform_load_gv11b_fw(g) == -EINVAL);
        assert(nv_rs_mock_fw_held == 0);
        fw_objs[2].size = sizeof(sig_buf);

        /* Valid bundle loads cleanly and is idempotent. */
        assert(nv_rs_platform_load_gv11b_fw(g) == 0);
        assert(nv_rs_mock_fw_held == NV_RS_GV11B_FW_COUNT);
        assert(nv_rs_platform_load_gv11b_fw(g) == 0);
        assert(nv_rs_mock_fw_held == NV_RS_GV11B_FW_COUNT);

        /* Sysmem BAR2 bind rejects >= 1ULL << 40 DMA addresses without leaking. */
        memset(inst_page, 0xaa, sizeof(inst_page));
        pdev.dev.mock_inst_cpu = inst_page;
        pdev.dev.mock_inst_dma = (1ULL << 40);
        assert(nv_rs_platform_alloc_inst_block(g, &inst_dma, &bar2_reg) == -EINVAL);
        assert(pdev.dev.mock_inst_allocs == pdev.dev.mock_inst_frees);

        /* Valid 40-bit coherent sysmem DMA address succeeds and zeros page. */
        pdev.dev.mock_inst_dma = 0x123450000ULL;
        assert(nv_rs_platform_alloc_inst_block(g, &inst_dma, &bar2_reg) == 0);
        assert(inst_dma == 0x123450000ULL);
        assert(bar2_reg == (0xc0000000U | (2U << 28) | (u32)(inst_dma >> 12)));
        assert(inst_page[0] == 0 && inst_page[4095] == 0);

        /* Platform IRQs mask NV_PMC_INTR_EN_CLEAR_{0,1} on fire without XVE EOI. */
        assert(nv_rs_platform_irq_register(g) == 0);
        assert(nv_rs_mock_irqs[0].active && nv_rs_mock_irqs[1].active);
        bar0[NV_RS_PMC_INTR_EN_CLEAR_0 / 4] = 0;
        bar0[NV_RS_PMC_INTR_EN_CLEAR_1 / 4] = 0;
        bar0[NV_RS_PMC_INTR_0_OFF / 4] = 0x00000101U;
        bar0[NV_RS_PMC_INTR_1_OFF / 4] = 0x00000020U;
        assert(nv_rs_mock_fire_irq(0) == IRQ_HANDLED);
        assert(nv_rs_mock_fire_irq(1) == IRQ_HANDLED);
        assert(bar0[NV_RS_PMC_INTR_EN_CLEAR_0 / 4] == 0x00000101U);
        assert(bar0[NV_RS_PMC_INTR_EN_CLEAR_1 / 4] == 0x00000020U);
        assert(nv_rs_platform_irq_count(g) == 2UL);

        /* remove() tears down IRQs, instance block, hwmon, and all firmware blobs cleanly. */
        nv_rs_platform_remove(&pdev);
        assert(!nv_rs_mock_gpu_in_use);
        assert(nv_rs_mock_hwmon_registered == 0);
        assert(nv_rs_mock_fw_held == 0);
        assert(!nv_rs_mock_irqs[0].active && !nv_rs_mock_irqs[1].active);
        assert(pdev.dev.mock_inst_allocs == pdev.dev.mock_inst_frees);

        /* Staged tegra_gv11b_bringup=2 performs FW + sysmem BAR2 alloc/bind + IRQ during probe. */
        bar0[NV_RS_PBUS_BAR2_BLOCK_OFF / 4] = 0U;
        tegra_gv11b_bringup = 2U;
        assert(nv_rs_platform_probe(&pdev) == 0);
        g = (struct nv_rs_platform_gpu *)platform_get_drvdata(&pdev);
        assert(g != NULL && g->fw_loaded && g->bar2_bound);
        assert(bar0[NV_RS_PBUS_BAR2_BLOCK_OFF / 4] == bar2_reg);
        assert(nv_rs_mock_fw_held == NV_RS_GV11B_FW_COUNT);
        assert(nv_rs_mock_hwmon_registered == 1 && nv_rs_mock_rmapi_registered == 1);
        assert(nv_rs_mock_irqs[0].active && nv_rs_mock_irqs[1].active);
        nv_rs_platform_remove(&pdev);
        assert(!nv_rs_mock_gpu_in_use && nv_rs_mock_fw_held == 0 && nv_rs_mock_hwmon_registered == 0);
        assert(nv_rs_mock_rmapi_registered == 0 && !nv_rs_mock_irqs[0].active);

        /* Staged bringup FW error rolls back hwmon, RMAPI, power, and clocks cleanly. */
        nv_rs_mock_fw_fail_idx = 3;
        assert(nv_rs_platform_probe(&pdev) == -ENOENT);
        nv_rs_mock_fw_fail_idx = -1;
        tegra_gv11b_bringup = 0U;
        assert(!nv_rs_mock_gpu_in_use && nv_rs_mock_hwmon_registered == 0 && nv_rs_mock_rmapi_registered == 0);
        assert(c_gpu.enabled == 0 && rst.deasserted == 0 && !pdev.dev.pm_enabled);

        /* Tegra genpd (pm_domain != NULL) owns GPU reset via MRQ_PG; direct reset_control is skipped. */
        {
            int dummy_genpd = 1;
            pdev.dev.pm_domain = &dummy_genpd;
            rst.deasserted = 0;
            assert(nv_rs_platform_probe(&pdev) == 0);
            assert(rst.deasserted == 0);
            nv_rs_platform_remove(&pdev);
            pdev.dev.pm_domain = NULL;
            assert(!nv_rs_mock_gpu_in_use);
        }
    }

    nv_rs_platform_driver_unregister();
    assert(nv_rs_mock_plat_registered == 0);
    printf("platform_driver.c host fixture: PASS\n");
    return 0;
}
