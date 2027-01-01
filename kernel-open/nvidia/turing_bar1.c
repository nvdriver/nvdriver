// SPDX-License-Identifier: MIT
/*
 * Turing BAR1 size strap override (opt-in, module parameter turing_bar1_straps).
 *
 * Some Turing boards advertise ReBAR sizes of 64-256 MiB only. The advertised maximum comes from BAR1 size straps
 * in two BAR0 registers that bit 31 of each lets software override; the encoding follows NvStrapsReBar
 * (https://github.com/terminatorul/NvStrapsReBar, which does the same from UEFI). Stock strap writes
 * are unconfirmed. With the override the card advertises up to the selected size at once (an RTX 2080 goes from 64-256 MiB
 * to 64 MiB-8 GiB), and the existing resize in nv_rs_pci_open() or a root-port rescan can then assign it
 * (stock divergence SD-1916).
 *
 * The override does not survive a reset: after an FLR or a power loss the straps read stock again, and the
 * PCI core's ReBAR restore is clamped to 256 MiB while BAR1 stays assigned at the large size. So this runs at
 * probe, PM resume, AER slot reset and reset_done (a reset with the driver bound), and puts the ReBAR control
 * back to the assigned size.
 */
#include <linux/bitfield.h>
#include <linux/io.h>
#include <linux/kernel.h>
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
                 "restore it after reset/resume (default: 0)");

/* By PCI device ID (TU10x, TU116/117; GA100 lies between them): the option is for the whole module, and no other GPU may
 * depend on the reads and writes below. PMC_BOOT_0 still decides before a strap is written. */
static bool nv_rs_turing_bar1_is_turing(const struct pci_dev *pdev)
{
    return (pdev->device >= 0x1e00 && pdev->device <= 0x1fff) || (pdev->device >= 0x2180 && pdev->device <= 0x21ff);
}

/* VRAM in MiB when boot0 is a Turing chip, else 0 (rmapi_node.rs). */
extern u32 nv_rs_turing_vram_mib(u32 boot0, u32 local_memory_range);

/* Config offset of the ReBAR capability, 0 when the list has none, -EIO when a node cannot be read or the list loops.
 * pci_find_ext_capability() returns 0 for a failed read too. */
static int nv_rs_turing_bar1_rebar_cap(struct pci_dev *pdev)
{
    int pos = PCI_CFG_SPACE_SIZE;
    int ttl = (PCI_CFG_SPACE_EXP_SIZE - PCI_CFG_SPACE_SIZE) / 8; /* a capability has at least 8 bytes */
    u32 header;

    if (pdev->cfg_size <= PCI_CFG_SPACE_SIZE)
        return 0;
    while (pos >= PCI_CFG_SPACE_SIZE) {
        if (ttl-- <= 0 || pci_read_config_dword(pdev, pos, &header) || header == U32_MAX)
            return -EIO;
        if (PCI_EXT_CAP_ID(header) == PCI_EXT_CAP_ID_REBAR)
            return pos;
        pos = PCI_EXT_CAP_NEXT(header);
    }
    return 0;
}

/* Config offset of BAR1's ReBAR control, 0 when the GPU has none, -EIO when config space cannot be read. */
static int nv_rs_turing_bar1_rebar_ctrl(struct pci_dev *pdev, int bar1)
{
    u32 ctrl;
    u16 cmd;
    int pos, i, nbars;

    /* A GPU that stopped answering has no findable capability either, which is not "no ReBAR". */
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd) || cmd == U16_MAX)
        return -EIO;
    pos = nv_rs_turing_bar1_rebar_cap(pdev);
    if (pos <= 0)
        return pos;
    if (pci_read_config_dword(pdev, pos + PCI_REBAR_CTRL, &ctrl) || ctrl == U32_MAX)
        return -EIO;
    nbars = FIELD_GET(PCI_REBAR_CTRL_NBAR_MASK, ctrl);
    for (i = 0; i < nbars; i++, pos += 8) {
        if (pci_read_config_dword(pdev, pos + PCI_REBAR_CTRL, &ctrl) || ctrl == U32_MAX)
            return -EIO;
        if (FIELD_GET(PCI_REBAR_CTRL_BAR_IDX, ctrl) == (u32)bar1)
            return pos + PCI_REBAR_CTRL;
    }
    return 0;
}

/* True when the GPU says that BAR1 can have ReBAR size `size` (1 MiB << size). pci_rebar_get_possible_sizes() does not
 * report a failed read, whose all-ones value would offer every size. */
static bool nv_rs_turing_bar1_size_offered(struct pci_dev *pdev, int ctrl_pos, u32 size)
{
    u32 cap;

    return !pci_read_config_dword(pdev, ctrl_pos - PCI_REBAR_CTRL + PCI_REBAR_CAP, &cap) && cap != U32_MAX &&
           (FIELD_GET(PCI_REBAR_CAP_SIZES, cap) & BIT_ULL(size));
}

static void nv_rs_turing_bar1_assigned_addr(struct pci_dev *pdev, int bar1, u32 *lo, u32 *hi, bool *is64)
{
    /* BAR registers hold the PCI bus address. pci_resource_start() is the CPU
     * address, which differs on a translating host bridge. ioremap() still uses
     * the CPU address; only config-space programming and read-back use this. */
    pci_bus_addr_t start = pci_bus_address(pdev, bar1);
    unsigned long flags = pci_resource_flags(pdev, bar1);

    *is64 = flags & IORESOURCE_MEM_64;
    *lo = ((u32)start & PCI_BASE_ADDRESS_MEM_MASK) | (flags & ~PCI_BASE_ADDRESS_MEM_MASK);
    *hi = *is64 ? upper_32_bits(start) : 0;
}

/* True when BAR1's ReBAR control already advertises the assigned resource size,
 * or when there is no ReBAR control or no assigned BAR1 to compare. False when
 * the control cannot be read: the aperture is then unknown. */
static int nv_rs_turing_bar1_assigned_size_matches(struct pci_dev *pdev, int bar1)
{
    int ctrl_pos = nv_rs_turing_bar1_rebar_ctrl(pdev, bar1);
    resource_size_t len = pci_resource_len(pdev, bar1);
    int want = len ? pci_rebar_bytes_to_size(len) : -1;
    u32 ctrl;

    if (!ctrl_pos || want < 0)
        return 1;
    if (ctrl_pos < 0 || pci_read_config_dword(pdev, ctrl_pos, &ctrl))
        return 0;
    return FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl) == (u32)want;
}

static int nv_rs_turing_bar1_decode_off(struct pci_dev *pdev)
{
    u16 cmd;

    if (!pci_read_config_word(pdev, PCI_COMMAND, &cmd))
        pci_write_config_word(pdev, PCI_COMMAND, cmd & ~PCI_COMMAND_MEMORY);
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd) || (cmd & PCI_COMMAND_MEMORY)) {
        dev_err(&pdev->dev, "turing_bar1_straps: could not confirm that memory decode is off\n");
        return -EIO;
    }
    return 0;
}

static int nv_rs_turing_bar1_addr_matches(struct pci_dev *pdev, int bar1)
{
    int bar_reg = PCI_BASE_ADDRESS_0 + 4 * bar1;
    u32 want_lo, want_hi, rd_lo, rd_hi = 0;
    bool is64;

    if (!(pci_resource_flags(pdev, bar1) & IORESOURCE_MEM) || !pci_resource_len(pdev, bar1))
        return 1;
    nv_rs_turing_bar1_assigned_addr(pdev, bar1, &want_lo, &want_hi, &is64);
    if (pci_read_config_dword(pdev, bar_reg, &rd_lo) ||
        (is64 && pci_read_config_dword(pdev, bar_reg + 4, &rd_hi)))
        return 0;
    return (rd_lo & PCI_BASE_ADDRESS_MEM_MASK) == (want_lo & PCI_BASE_ADDRESS_MEM_MASK) &&
           (!is64 || rd_hi == want_hi);
}

/* Probe may continue when the stock aperture and BAR1's address still match
 * the assigned resource. Recovery after reset must not: an 8 GiB assignment can sit on a
 * 256 MiB hardware aperture if the strap restore was skipped. */
static int nv_rs_turing_bar1_skip_unless_bar1_matches(struct pci_dev *pdev, int bar1)
{
    if (nv_rs_turing_bar1_assigned_size_matches(pdev, bar1) && nv_rs_turing_bar1_addr_matches(pdev, bar1))
        return 0;
    nv_rs_turing_bar1_decode_off(pdev);
    dev_err(&pdev->dev, "turing_bar1_straps: BAR1 size or address is unreadable or does not match the assigned %llu MiB; turned memory decode off\n",
            (unsigned long long)(pci_resource_len(pdev, bar1) >> 20));
    return -EIO;
}

/* A ReBAR size write leaves BAR1 undefined. Put the assigned address back from the kernel resource
 * while decode is off, and leave decode off so the caller can enable it only after the read-back. */
static int nv_rs_turing_bar1_write_assigned_addr(struct pci_dev *pdev, int bar1)
{
    int bar_reg = PCI_BASE_ADDRESS_0 + 4 * bar1;
    u32 want_lo, want_hi, rd_lo = 0, rd_hi = 0;
    bool is64;
    int err;

    if (!(pci_resource_flags(pdev, bar1) & IORESOURCE_MEM) || !pci_resource_len(pdev, bar1))
        return 0;
    nv_rs_turing_bar1_assigned_addr(pdev, bar1, &want_lo, &want_hi, &is64);
    err = pci_write_config_dword(pdev, bar_reg, want_lo);
    if (!err && is64)
        err = pci_write_config_dword(pdev, bar_reg + 4, want_hi);
    if (!err)
        err = pci_read_config_dword(pdev, bar_reg, &rd_lo);
    if (!err && is64)
        err = pci_read_config_dword(pdev, bar_reg + 4, &rd_hi);
    if (err || (rd_lo & PCI_BASE_ADDRESS_MEM_MASK) != (want_lo & PCI_BASE_ADDRESS_MEM_MASK) ||
        (is64 && rd_hi != want_hi)) {
        dev_err(&pdev->dev, "turing_bar1_straps: BAR1 address restore failed (%d, BAR1 0x%08x%08x, want 0x%08x%08x); memory decode left off\n",
                err, rd_hi, rd_lo, want_hi, want_lo);
        return -EIO;
    }
    return 0;
}

static int nv_rs_turing_bar1_repair_addr(struct pci_dev *pdev, int bar1)
{
    if (nv_rs_turing_bar1_addr_matches(pdev, bar1))
        return 0;
    if (nv_rs_turing_bar1_decode_off(pdev))
        return -EIO;
    return nv_rs_turing_bar1_write_assigned_addr(pdev, bar1);
}

/* After a reset the PCI core restored the ReBAR control clamped to what the card advertised then; bring it
 * back to the size BAR1 is assigned at, now that the card advertises it again. -EIO when BAR1's size or address
 * could not be put back: memory decode then stays off, as BAR1 would decode at an undefined address. */
static int nv_rs_turing_bar1_restore_ctrl(struct pci_dev *pdev, int bar1)
{
    int ctrl_pos = nv_rs_turing_bar1_rebar_ctrl(pdev, bar1);
    resource_size_t len = pci_resource_len(pdev, bar1);
    int want = len ? pci_rebar_bytes_to_size(len) : -1;
    u32 ctrl;
    u16 cmd;
    int err;

    if (!ctrl_pos || want < 0)
        return 0;
    if (ctrl_pos < 0 || pci_read_config_dword(pdev, ctrl_pos, &ctrl)) {
        dev_err(&pdev->dev, "turing_bar1_straps: cannot read the ReBAR control\n");
        return -EIO;
    }
    if (FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl) == (u32)want) {
        /* A previous size write can have succeeded while the address write failed; matching size is
         * not enough to turn decode back on. */
        if (nv_rs_turing_bar1_addr_matches(pdev, bar1))
            return 0;
        if (pci_read_config_word(pdev, PCI_COMMAND, &cmd)) {
            dev_err(&pdev->dev, "turing_bar1_straps: cannot read the command register\n");
            return -EIO;
        }
        err = nv_rs_turing_bar1_repair_addr(pdev, bar1);
        if (err)
            return err;
        if ((cmd & PCI_COMMAND_MEMORY) && pci_write_config_word(pdev, PCI_COMMAND, cmd)) {
            dev_err(&pdev->dev, "turing_bar1_straps: cannot turn memory decode back on\n");
            return -EIO;
        }
        return 0;
    }
    if (!nv_rs_turing_bar1_size_offered(pdev, ctrl_pos, want)) {
        dev_err(&pdev->dev, "turing_bar1_straps: BAR1 is assigned %llu MiB but the GPU does not advertise it\n",
                (unsigned long long)(len >> 20));
        return -EIO;
    }
    /* A size write leaves the BAR contents undefined (the PCI core restores the control before the BARs for
     * this reason), so put BAR1's address back while decode is off. */
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd)) {
        dev_err(&pdev->dev, "turing_bar1_straps: cannot read the command register; ReBAR control left at size %u\n",
                (u32)FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl));
        return -EIO;
    }
    if (nv_rs_turing_bar1_decode_off(pdev))
        return -EIO;
    err = pci_write_config_dword(pdev, ctrl_pos, (ctrl & ~PCI_REBAR_CTRL_BAR_SIZE) |
                                                 FIELD_PREP(PCI_REBAR_CTRL_BAR_SIZE, want));
    if (err) {
        /* BAR1 still decodes less than its assigned size, so decode stays off here too. */
        dev_err(&pdev->dev, "turing_bar1_straps: cannot write the ReBAR control (%d); memory decode left off\n", err);
        return -EIO;
    }
    /* From here the size write has made BAR1's contents undefined: decode goes back on only once its address
     * and the control read back as intended. */
    err = nv_rs_turing_bar1_write_assigned_addr(pdev, bar1);
    if (!err)
        err = pci_read_config_dword(pdev, ctrl_pos, &ctrl);
    if (err || FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl) != (u32)want) {
        if (!err)
            dev_err(&pdev->dev, "turing_bar1_straps: restoring the %llu MiB BAR1 failed (control size %u); memory decode left off\n",
                    (unsigned long long)(len >> 20), (u32)FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl));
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

/* Before decode goes on: a BAR1 larger than its assigned window would answer addresses that Linux gave to other devices.
 * tools/resize-bar1.sh leaves one behind, with decode off, when it cannot undo a resize. Such a control is put back; -EIO
 * with decode off when that fails or the control cannot be read. A smaller one is safe and is grown after the straps.
 * `ctrl_pos` comes from nv_rs_turing_bar1_rebar_ctrl(). */
static int nv_rs_turing_bar1_fit_window(struct pci_dev *pdev, int bar1, int ctrl_pos)
{
    resource_size_t len = pci_resource_len(pdev, bar1);
    u32 ctrl;

    if (!ctrl_pos || !len)
        return 0;
    if (ctrl_pos > 0 && !pci_read_config_dword(pdev, ctrl_pos, &ctrl) &&
        (int)FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, ctrl) <= pci_rebar_bytes_to_size(len))
        return 0;
    if (ctrl_pos > 0 && !nv_rs_turing_bar1_restore_ctrl(pdev, bar1))
        return 0;
    dev_err(&pdev->dev, "turing_bar1_straps: BAR1 may be larger than its assigned window; memory decode stays off\n");
    nv_rs_turing_bar1_decode_off(pdev);
    return -EIO;
}

int nv_rs_turing_bar1_prepare_decode(struct pci_dev *pdev)
{
    int bar1 = nv_rs_pci_bar_index(pdev, 1);

    if (!turing_bar1_straps || !nv_rs_turing_bar1_is_turing(pdev))
        return 0;
    if (pci_resource_flags(pdev, bar1) & IORESOURCE_UNSET) {
        dev_err(&pdev->dev, "turing_bar1_straps: BAR1 has no address assigned; memory decode stays off\n");
        return -EIO;
    }
    if (nv_rs_turing_bar1_fit_window(pdev, bar1, nv_rs_turing_bar1_rebar_ctrl(pdev, bar1)))
        return -EIO;
    return nv_rs_turing_bar1_repair_addr(pdev, bar1);
}

int nv_rs_turing_bar1_straps(struct pci_dev *pdev)
{
    void __iomem *bar0;
    u32 boot0, vram_mib, s0, s1, sel, part1, part2;
    int bar1 = nv_rs_pci_bar_index(pdev, 1);
    int ctrl_pos, ret = 0;
    u16 cmd, now;

    if (!turing_bar1_straps || !nv_rs_turing_bar1_is_turing(pdev))
        return 0;
    /* Linux reserved no address for such a BAR, so nothing may turn its decode on. */
    if ((pci_resource_flags(pdev, 0) | pci_resource_flags(pdev, bar1)) & IORESOURCE_UNSET) {
        dev_warn(&pdev->dev, "turing_bar1_straps: BAR0 or BAR1 has no address assigned; straps left alone\n");
        return 0;
    }
    ctrl_pos = nv_rs_turing_bar1_rebar_ctrl(pdev, bar1);
    if (pci_resource_len(pdev, 0) < NV_TURING_BAR1_STRAPS1 + 4 || ctrl_pos <= 0)
        return nv_rs_turing_bar1_skip_unless_bar1_matches(pdev, bar1);
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot read the command register\n");
        return nv_rs_turing_bar1_skip_unless_bar1_matches(pdev, bar1);
    }
    /* Decode of every memory BAR, including an undefined BAR1, starts below if it was off. Repair the
     * assigned address first so a retry after a failed restore cannot enable decode on garbage. */
    if (nv_rs_turing_bar1_fit_window(pdev, bar1, ctrl_pos) || nv_rs_turing_bar1_repair_addr(pdev, bar1))
        return -EIO;
    if (pci_read_config_word(pdev, PCI_COMMAND, &now)) {
        dev_err(&pdev->dev, "turing_bar1_straps: cannot read the command register\n");
        /* BAR1 may still advertise less than its assigned size, so its decode must not stay on. */
        if (pci_write_config_word(pdev, PCI_COMMAND, cmd & ~PCI_COMMAND_MEMORY))
            dev_err(&pdev->dev, "turing_bar1_straps: cannot turn memory decode off\n");
        return -EIO;
    }
    if (!(now & PCI_COMMAND_MEMORY) && pci_write_config_word(pdev, PCI_COMMAND, now | PCI_COMMAND_MEMORY)) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot turn on memory decode to read the straps\n");
        return nv_rs_turing_bar1_skip_unless_bar1_matches(pdev, bar1);
    }
    bar0 = ioremap(pci_resource_start(pdev, 0), NV_TURING_BAR1_STRAPS1 + 4);
    if (!bar0) {
        dev_warn(&pdev->dev, "turing_bar1_straps: cannot map BAR0\n");
        ret = nv_rs_turing_bar1_skip_unless_bar1_matches(pdev, bar1);
        goto out;
    }
    boot0 = readl(bar0 + NV_PMC_BOOT_0);
    vram_mib = nv_rs_turing_vram_mib(boot0, readl(bar0 + NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE));
    if (vram_mib < 64) {
        /* not Turing, or the FB size is not readable (unposted) */
        ret = nv_rs_turing_bar1_skip_unless_bar1_matches(pdev, bar1);
        goto unmap;
    }

    /* Cover both VRAM and the assigned aperture: 64 MiB << sel. */
    sel = max_t(u64, vram_mib, pci_resource_len(pdev, bar1) >> 20);
    sel = min_t(u32, order_base_2(sel) - 6, NV_TURING_BAR1_MAX_SELECTOR);
    part1 = sel < 3 ? sel : sel < 10 ? 2 : 3;
    part2 = sel < 3 ? 0 : sel < 10 ? sel - 2 : 7;
    s0 = readl(bar0 + NV_TURING_BAR1_STRAPS0);
    s1 = readl(bar0 + NV_TURING_BAR1_STRAPS1);
    writel((s0 & ~NV_TURING_BAR1_PART1) | FIELD_PREP(NV_TURING_BAR1_PART1, part1) | NV_TURING_BAR1_STRAPS_OVERRIDE,
           bar0 + NV_TURING_BAR1_STRAPS0);
    writel((s1 & ~NV_TURING_BAR1_PART2) | FIELD_PREP(NV_TURING_BAR1_PART2, part2) | NV_TURING_BAR1_STRAPS_OVERRIDE,
           bar0 + NV_TURING_BAR1_STRAPS1);

    /* ReBAR size n is 1 MiB << n, so 64 MiB << sel is size sel + 6. */
    if (!nv_rs_turing_bar1_size_offered(pdev, ctrl_pos, sel + 6)) {
        writel(s0, bar0 + NV_TURING_BAR1_STRAPS0);
        writel(s1, bar0 + NV_TURING_BAR1_STRAPS1);
        dev_warn(&pdev->dev, "turing_bar1_straps: GPU did not take the %u MiB BAR1 strap override; restored\n",
                 64u << sel);
        ret = nv_rs_turing_bar1_skip_unless_bar1_matches(pdev, bar1);
        goto unmap;
    }
    if (!(s1 & NV_TURING_BAR1_STRAPS_OVERRIDE))
        dev_info(&pdev->dev, "turing_bar1_straps: BAR1 sizes up to %u MiB advertised (VRAM %u MiB)\n",
                 64u << sel, vram_mib);
    ret = nv_rs_turing_bar1_restore_ctrl(pdev, bar1);
    if (ret)
        nv_rs_turing_bar1_decode_off(pdev);
unmap:
    iounmap(bar0);
out:
    if (!(cmd & PCI_COMMAND_MEMORY) &&
        (pci_write_config_word(pdev, PCI_COMMAND, cmd) ||
         pci_read_config_word(pdev, PCI_COMMAND, &now) || now == U16_MAX || (now & PCI_COMMAND_MEMORY))) {
        dev_err(&pdev->dev, "turing_bar1_straps: cannot restore memory decode to off\n");
        return -EIO;
    }
    return ret;
}
