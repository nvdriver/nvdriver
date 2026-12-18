// SPDX-License-Identifier: MIT
/*
 * Turing BAR1 size strap override (opt-in, module parameter turing_bar1_straps).
 *
 * Turing boards advertise ReBAR sizes of 64-256 MiB only. The advertised maximum comes from BAR1 size straps
 * in two BAR0 registers that bit 31 of each lets software override; the encoding follows NvStrapsReBar
 * (https://github.com/terminatorul/NvStrapsReBar, which does the same from UEFI). Stock 580/620 never writes
 * them. With the override the card advertises up to the selected size at once (an RTX 2080 goes from 64-256 MiB
 * to 64 MiB-8 GiB), and the existing resize in nv_rs_pci_open() or a root-port rescan can then assign it.
 *
 * The override does not survive a reset: after an FLR or a power loss the straps read stock again, and the
 * PCI core's ReBAR restore is clamped to 256 MiB while BAR1 stays assigned at the large size. So this runs at
 * probe, PM resume, AER slot reset and reset_done (a reset with the driver bound), and puts the ReBAR control
 * back to the assigned size.
 */
#include <linux/bitfield.h>
#include <linux/io.h>
#include <linux/log2.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/pci.h>

#include "pci_adapter.h"
#include "turing_bar1.h"

#define NV_PMC_BOOT_0                   0x000000
#define NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE 0x100ce0
#define NV_TURING_BAR1_STRAPS0          0x101000 /* BAR1 size part 1: bits 15:14 */
#define NV_TURING_BAR1_STRAPS1          0x10100c /* BAR1 size part 2: bits 22:20 */
#define NV_TURING_BAR1_STRAPS_OVERRIDE  BIT(31)
#define NV_TURING_BAR1_PART1            GENMASK(15, 14)
#define NV_TURING_BAR1_PART2            GENMASK(22, 20)
#define NV_TURING_BAR1_MAX_SELECTOR     10 /* 64 MiB << 10 = 64 GiB, the last size part 1 and part 2 encode */

static bool turing_bar1_straps;
module_param(turing_bar1_straps, bool, 0444);
MODULE_PARM_DESC(turing_bar1_straps,
                 "Turing: override the BAR1 size straps so the GPU advertises a BAR1 covering its VRAM, and "
                 "restore it after reset/resume (default: 0, stock never does this)");

/* VRAM in MiB when boot0 is a Turing chip, else 0 (rmapi_node.rs). */
extern u32 nv_rs_turing_vram_mib(u32 boot0, u32 local_memory_range);

static int nv_rs_turing_bar1_rebar_ctrl(struct pci_dev *pdev, int bar1)
{
    int pos = pci_find_ext_capability(pdev, PCI_EXT_CAP_ID_REBAR);
    u32 ctrl;
    int i, nbars;

    if (!pos || pci_read_config_dword(pdev, pos + PCI_REBAR_CTRL, &ctrl))
        return 0;
    nbars = FIELD_GET(PCI_REBAR_CTRL_NBAR_MASK, ctrl);
    for (i = 0; i < nbars; i++, pos += 8) {
        if (pci_read_config_dword(pdev, pos + PCI_REBAR_CTRL, &ctrl))
            return 0;
        if (FIELD_GET(PCI_REBAR_CTRL_BAR_IDX, ctrl) == (u32)bar1)
            return pos + PCI_REBAR_CTRL;
    }
    return 0;
}

/* After a reset the PCI core restored the ReBAR control clamped to what the card advertised then; bring it
 * back to the size BAR1 is assigned at, now that the card advertises it again. -EIO when BAR1's size or address
 * could not be put back: memory decode then stays off, as BAR1 would decode at an undefined address. */
static int nv_rs_turing_bar1_restore_ctrl(struct pci_dev *pdev, int bar1)
{
    int ctrl_pos = nv_rs_turing_bar1_rebar_ctrl(pdev, bar1);
    resource_size_t len = pci_resource_len(pdev, bar1);
    int want = len ? pci_rebar_bytes_to_size(len) : -1;
    int bar_reg = PCI_BASE_ADDRESS_0 + 4 * bar1;
    bool is64;
    u32 ctrl, lo, hi, rd_lo = 0, rd_hi = 0;
    u16 cmd;
    int err;

    if (!ctrl_pos || want < 0)
        return 0;
    if (pci_read_config_dword(pdev, ctrl_pos, &ctrl)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot read the ReBAR control\n");
        return 0;
    }
    if (FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl) == (u32)want)
        return 0;
    if (!(pci_rebar_get_possible_sizes(pdev, bar1) & BIT_ULL(want))) {
        dev_warn(&pdev->dev, "turing_bar1_straps: BAR1 is assigned %llu MiB but the GPU does not advertise it\n",
                 (unsigned long long)(len >> 20));
        return 0;
    }
    /* A size write leaves the BAR contents undefined (the PCI core restores the control before the BARs for
     * this reason), so put BAR1's address back while decode is off. */
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd) || pci_read_config_dword(pdev, bar_reg, &lo) ||
        pci_read_config_dword(pdev, bar_reg + 4, &hi)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot read the command register or BAR1; ReBAR control left at size %u\n",
                 (u32)FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl));
        return 0;
    }
    is64 = lo & PCI_BASE_ADDRESS_MEM_TYPE_64;
    if (pci_write_config_word(pdev, PCI_COMMAND, cmd & ~PCI_COMMAND_MEMORY)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot turn memory decode off; ReBAR control left at size %u\n",
                 (u32)FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl));
        return 0;
    }
    err = pci_write_config_dword(pdev, ctrl_pos, (ctrl & ~PCI_REBAR_CTRL_BAR_SIZE) |
                                                 FIELD_PREP(PCI_REBAR_CTRL_BAR_SIZE, want));
    if (err) {
        /* nothing was resized: BAR1 still decodes where it did */
        if (pci_write_config_word(pdev, PCI_COMMAND, cmd))
            dev_warn(&pdev->dev, "turing_bar1_straps: cannot turn memory decode back on\n");
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot write the ReBAR control (%d)\n", err);
        return 0;
    }
    /* From here the size write has made BAR1's contents undefined: decode goes back on only once its address
     * and the control read back as intended. */
    err = pci_write_config_dword(pdev, bar_reg, lo);
    if (!err && is64)
        err = pci_write_config_dword(pdev, bar_reg + 4, hi);
    if (!err)
        err = pci_read_config_dword(pdev, bar_reg, &rd_lo);
    if (!err && is64)
        err = pci_read_config_dword(pdev, bar_reg + 4, &rd_hi);
    if (!err)
        err = pci_read_config_dword(pdev, ctrl_pos, &ctrl);
    if (err || rd_lo != lo || (is64 && rd_hi != hi) || FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl) != (u32)want) {
        dev_err(&pdev->dev, "turing_bar1_straps: restoring the %llu MiB BAR1 failed (%d, BAR1 0x%08x%08x, want 0x%08x%08x, control size %u); memory decode left off\n",
                (unsigned long long)(len >> 20), err, rd_hi, rd_lo, is64 ? hi : 0, lo,
                (u32)FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl));
        return -EIO;
    }
    if (pci_write_config_word(pdev, PCI_COMMAND, cmd)) {
        dev_err(&pdev->dev, "turing_bar1_straps: cannot turn memory decode back on\n");
        return -EIO;
    }
    dev_info(&pdev->dev, "turing_bar1_straps: ReBAR control restored to the assigned %llu MiB BAR1\n",
             (unsigned long long)(len >> 20));
    return 0;
}

int nv_rs_turing_bar1_straps(struct pci_dev *pdev)
{
    void __iomem *bar0;
    u32 boot0, vram_mib, s0, s1, sel, part1, part2;
    int bar1 = nv_rs_pci_bar_index(pdev, 1);
    int ret = 0;
    u16 cmd;

    if (!turing_bar1_straps || pci_resource_len(pdev, 0) < NV_TURING_BAR1_STRAPS1 + 4 ||
        !nv_rs_turing_bar1_rebar_ctrl(pdev, bar1))
        return 0;
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot read the command register\n");
        return 0;
    }
    if (!(cmd & PCI_COMMAND_MEMORY) && pci_write_config_word(pdev, PCI_COMMAND, cmd | PCI_COMMAND_MEMORY)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot turn on memory decode to read the straps\n");
        return 0;
    }
    bar0 = ioremap(pci_resource_start(pdev, 0), NV_TURING_BAR1_STRAPS1 + 4);
    if (!bar0) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot map BAR0\n");
        goto out;
    }
    boot0 = readl(bar0 + NV_PMC_BOOT_0);
    vram_mib = nv_rs_turing_vram_mib(boot0, readl(bar0 + NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE));
    if (vram_mib < 64)
        goto unmap; /* not Turing, or the FB size is not readable (unposted) */

    /* The smallest BAR1 that covers VRAM: 64 MiB << sel. */
    sel = min_t(u32, order_base_2(vram_mib) - 6, NV_TURING_BAR1_MAX_SELECTOR);
    part1 = sel < 3 ? sel : sel < 10 ? 2 : 3;
    part2 = sel < 3 ? 0 : sel < 10 ? sel - 2 : 7;
    s0 = readl(bar0 + NV_TURING_BAR1_STRAPS0);
    s1 = readl(bar0 + NV_TURING_BAR1_STRAPS1);
    writel((s0 & ~NV_TURING_BAR1_PART1) | FIELD_PREP(NV_TURING_BAR1_PART1, part1) | NV_TURING_BAR1_STRAPS_OVERRIDE,
           bar0 + NV_TURING_BAR1_STRAPS0);
    writel((s1 & ~NV_TURING_BAR1_PART2) | FIELD_PREP(NV_TURING_BAR1_PART2, part2) | NV_TURING_BAR1_STRAPS_OVERRIDE,
           bar0 + NV_TURING_BAR1_STRAPS1);

    /* ReBAR size n is 1 MiB << n, so 64 MiB << sel is size sel + 6. */
    if (!(pci_rebar_get_possible_sizes(pdev, bar1) & BIT_ULL(sel + 6))) {
        writel(s0, bar0 + NV_TURING_BAR1_STRAPS0);
        writel(s1, bar0 + NV_TURING_BAR1_STRAPS1);
        dev_warn(&pdev->dev, "turing_bar1_straps: GPU did not take the %u MiB BAR1 strap override; restored\n",
                 64u << sel);
        goto unmap;
    }
    if (!(s1 & NV_TURING_BAR1_STRAPS_OVERRIDE))
        dev_info(&pdev->dev, "turing_bar1_straps: BAR1 sizes up to %u MiB advertised (VRAM %u MiB)\n",
                 64u << sel, vram_mib);
    ret = nv_rs_turing_bar1_restore_ctrl(pdev, bar1);
unmap:
    iounmap(bar0);
out:
    if (!(cmd & PCI_COMMAND_MEMORY) && pci_write_config_word(pdev, PCI_COMMAND, cmd))
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot turn memory decode back off\n");
    return ret;
}

/* pci_error_handlers.reset_done: a failure is logged above and leaves memory decode off; the hook cannot report
 * it, and the driver's next PM power-on or AER slot_reset fails on it. */
void nv_rs_turing_bar1_reset_done(struct pci_dev *pdev)
{
    nv_rs_turing_bar1_straps(pdev); /* silent-ok: logged by nv_rs_turing_bar1_restore_ctrl */
}
