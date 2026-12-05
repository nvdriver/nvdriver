// SPDX-License-Identifier: MIT
/* Dedicated P100 PCI owner for one manually triggered DEVINIT attempt. */
#include <crypto/sha2.h>
#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/delay.h>
#include <linux/io.h>
#include <linux/ktime.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/pm_runtime.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/vmalloc.h>
#ifdef CONFIG_X86
#include <asm/cpufeature.h>
#endif
#include "gp100_cold.h"
#include "gp100_cold_bounds.h"
#include "gpu_bridge.h"
#include "gpu_owner.h"
#include "gp100_handoff_gate.h"
#include "pci_adapter.h"

#define GP100_DRIVER "nvidia_rs_gp100_cold"
#define GP100_VFIO_BDF "0000:01:00.0"
/* Raw usable FB register measured after stock POST on this exact P100. */
#define GP100_POSTED_FB 0x209
#define GP100_BOOT0 0x130000a1
#define GP100_PROM 0x300000
#define GP100_ROM_SIZE 0x40000
#define GP100_PCIR_CHAIN_SIZE 0x1fc00
#define GP100_AUTHENTICATED_SIZE 0x2d46c
#define GP100_PROVENANCE_TOKEN "gp100-vfio-devinit-once-auth48023752"
#define GP100_POST 0x2240c
#define GP100_PFB 0x100ce0
#define GP100_MAILBOX 0x10a040

static char *gp100_vfio_target = "";
module_param(gp100_vfio_target, charp, 0400);
MODULE_PARM_DESC(gp100_vfio_target, "P100 VFIO DEVINIT diagnostic (guest 0000:01:00.0 only)");

static const u8 pcir_chain_digest[SHA256_DIGEST_SIZE] = {
    0x6d, 0xd2, 0xb4, 0xb1, 0x5e, 0x0c, 0x4c, 0xd9,
    0x62, 0xa2, 0x3e, 0xc3, 0xed, 0xb8, 0xd8, 0xbc,
    0x56, 0x3c, 0x83, 0x9e, 0x57, 0x9c, 0x35, 0xbf,
    0x00, 0x07, 0x47, 0x57, 0x83, 0x6d, 0x69, 0x0d,
};
static const u8 authenticated_digest[SHA256_DIGEST_SIZE] = {
    0x48, 0x02, 0x37, 0x52, 0xe1, 0xc9, 0x62, 0xf9,
    0xc2, 0x37, 0x59, 0x8e, 0x80, 0xe8, 0x89, 0x2a,
    0xa4, 0x1f, 0x8a, 0x1c, 0xfe, 0xd4, 0xce, 0xf3,
    0x91, 0x22, 0x03, 0xe7, 0x32, 0xf8, 0x8f, 0xc6,
};

/* A consumed attempt owns a permanent module reference in the guest. */
static atomic_t epoch_consumed = ATOMIC_INIT(0);

struct gp100_cold {
    struct pci_dev *pdev;
    void __iomem *bar0;
    resource_size_t bar0_length;
    ktime_t deadline;
    u32 phase;
    u32 last_read_reg;
    u32 last_read_value;
    u32 last_write_reg;
    int transport_error;
    bool rom_verified;
    bool run;
    bool consumed;
    const u8 *rom;
    u8 pcir_chain_digest[SHA256_DIGEST_SIZE];
    u8 authenticated_digest[SHA256_DIGEST_SIZE];
};


static bool gp100_vfio_prepare_private;
module_param(gp100_vfio_prepare_private, bool, 0400);
MODULE_PARM_DESC(gp100_vfio_prepare_private, "Prepare a private GP100 owner after verified DEVINIT");
static bool gp100_vfio_signed_acr;
module_param(gp100_vfio_signed_acr, bool, 0400);
MODULE_PARM_DESC(gp100_vfio_signed_acr,
                 "Run signed GP100 PMU ACR checkpoint after strict private handoff");
static bool gp100_vfio_signature_probe;
module_param(gp100_vfio_signature_probe, bool, 0400);
MODULE_PARM_DESC(gp100_vfio_signature_probe,
                 "Read-only GP100 PMU signature selector proof after strict private handoff");

struct gp100_cold_device {
    struct pci_dev *pdev;
    void __iomem *bar0;
    resource_size_t mapped_bytes;
    struct nv_rs_pci *pci;
    struct nv_rs_gpu_owner *private_gpu;
    bool resources_held;
    bool qualified;
    /* Set under the device lock once nv_rs_gp100_cold_register confirms the driver owns the
     * board. Probe publishes the sysfs file before that check, so a store that ran in between
     * could consume the one-shot epoch and then let registration fail with -ENODEV after the
     * firmware writes, with no way to retry. */
    bool registered;
};

struct gp100_cold_outcome {
    u32 error;
    u32 state;
    u32 post;
    u32 cstatus;
    u32 memory_ready;
};

struct gp100_identity { u16 vendor, device, subsystem_vendor, subsystem_device; };
struct gp100_physical { u32 boot0, post_status, cstatus; };
struct gp100_prom_provenance {
    u32 pcir_chain_bytes;
    u32 authenticated_bytes;
    u8 pcir_chain_sha256[SHA256_DIGEST_SIZE];
    u8 authenticated_sha256[SHA256_DIGEST_SIZE];
};

extern void nv_rs_gp100_cold_execute(struct gp100_cold *ctx, const u8 *rom,
                                    u8 *scratch, size_t len, bool run,
                                    struct gp100_cold_outcome *out);
void nv_rs_gp100_cold_phase(struct gp100_cold *ctx, u32 phase);
int nv_rs_gp100_cold_read(struct gp100_cold *ctx, u32 offset, u32 *out);
int nv_rs_gp100_cold_write(struct gp100_cold *ctx, u32 offset, u32 value);
int nv_rs_gp100_cold_verify(struct gp100_cold *ctx);
int nv_rs_gp100_cold_consume(struct gp100_cold *ctx);
int nv_rs_gp100_cold_finish(struct gp100_cold *ctx);
int nv_rs_gp100_cold_delay(struct gp100_cold *ctx, u32 us);
int nv_rs_gp100_cold_identity(struct gp100_cold *, struct gp100_identity *);
bool nv_rs_gp100_cold_owner_live(struct gp100_cold *);
bool nv_rs_gp100_cold_dma_active(struct gp100_cold *);
int nv_rs_gp100_cold_provenance(struct gp100_cold *, const u8 *,
                                struct gp100_prom_provenance *);
int nv_rs_gp100_cold_physical(struct gp100_cold *, struct gp100_physical *);

static bool target_matches(struct pci_dev *pdev)
{
    return !strcmp(pci_name(pdev), GP100_VFIO_BDF) && !pdev->is_virtfn &&
           pdev->vendor == 0x10de && pdev->device == 0x15f8 &&
           pdev->subsystem_vendor == 0x10de &&
           pdev->subsystem_device == 0x118f;
}

static bool link_usable(struct pci_dev *pdev)
{
    return READ_ONCE(pdev->error_state) == pci_channel_io_normal &&
           pdev->current_state == PCI_D0;
}

static bool sane_mmio(u32 word)
{
    return word != U32_MAX && (word >> 20) != 0xbad;
}

static int pci_snapshot(struct pci_dev *pdev)
{
    u32 id, subsystem;
    u16 command, device_status;

    if (!target_matches(pdev) || !link_usable(pdev) ||
        pci_read_config_dword(pdev, PCI_VENDOR_ID, &id) ||
        pci_read_config_dword(pdev, PCI_SUBSYSTEM_VENDOR_ID, &subsystem) ||
        pci_read_config_word(pdev, PCI_COMMAND, &command) ||
        id != 0x15f810de || subsystem != 0x118f10de)
        return -ENODEV;

    if (command == U16_MAX || !(command & PCI_COMMAND_MEMORY) ||
        (command & PCI_COMMAND_MASTER) || !pci_is_pcie(pdev) ||
        pcie_capability_read_word(pdev, PCI_EXP_DEVSTA, &device_status) ||
        device_status == U16_MAX || (device_status & PCI_EXP_DEVSTA_TRPND))
        return -EIO;
    return 0;
}

static int note_transport(struct gp100_cold *ctx, int error)
{
    ctx->transport_error = error;
    return error;
}

void nv_rs_gp100_cold_phase(struct gp100_cold *ctx, u32 phase)
{
    ctx->phase = phase;
    dev_info(&ctx->pdev->dev, "cold DEVINIT run phase=%u consumed=%u\n",
             phase, ctx->consumed);
}

int nv_rs_gp100_cold_read(struct gp100_cold *ctx, u32 offset, u32 *out)
{
    switch (offset) {
    case 0:
    case 0x200:
    case GP100_POST:
    case GP100_PFB:
    case GP100_MAILBOX:
    case 0x10a048:
    case 0x10a084:
    case 0x10a104:
    case 0x10a10c:
    case 0x10a180:
    case 0x10a188:
    case 0x10a1c0:
    case 0x10a1c4:
        break;
    default:
        return note_transport(ctx, -EINVAL);
    }

    if (!link_usable(ctx->pdev))
        return note_transport(ctx, -ENODEV);

    *out = readl(ctx->bar0 + offset);
    ctx->last_read_reg = offset;
    ctx->last_read_value = *out;
    return 0;
}

int nv_rs_gp100_cold_write(struct gp100_cold *ctx, u32 offset, u32 value)
{
    switch (offset) {
    case 0x200:
    case 0x10a014:
    case GP100_MAILBOX:
    case 0x10a048:
    case 0x10a084:
    case 0x10a100:
    case 0x10a104:
    case 0x10a10c:
    case 0x10a180:
    case 0x10a184:
    case 0x10a188:
    case 0x10a1c0:
    case 0x10a1c4:
        break;
    default:
        return note_transport(ctx, -EINVAL);
    }

    if (!ctx->run || !ctx->consumed)
        return note_transport(ctx, -EPERM);
    if (!link_usable(ctx->pdev))
        return note_transport(ctx, -ENODEV);
    if (ktime_get() >= ctx->deadline)
        return note_transport(ctx, -ETIMEDOUT);

    writel(value, ctx->bar0 + offset);
    ctx->last_write_reg = offset;
    return 0;
}

int nv_rs_gp100_cold_verify(struct gp100_cold *ctx)
{
    u32 boot0, post, fb, cpu, interface, mailbox, dmactl;
    int error = pci_snapshot(ctx->pdev);

    if (error)
        return note_transport(ctx, error);
    if (!ctx->rom_verified || atomic_read(&epoch_consumed))
        return note_transport(ctx, -EPERM);

    boot0 = readl(ctx->bar0);
    post = readl(ctx->bar0 + GP100_POST);
    fb = readl(ctx->bar0 + GP100_PFB);
    cpu = readl(ctx->bar0 + 0x10a100);
    interface = readl(ctx->bar0 + 0x10a048);
    mailbox = readl(ctx->bar0 + GP100_MAILBOX);
    dmactl = readl(ctx->bar0 + 0x10a10c);
    dev_info(&ctx->pdev->dev,
             "cold DEVINIT before: boot0=%08x post=%08x cstatus=%08x cpuctl=%08x interface=%08x mailbox=%08x dmactl=%08x\n",
             boot0, post, fb, cpu, interface, mailbox, dmactl);

    if (boot0 != GP100_BOOT0 || !sane_mmio(post) || (post & BIT(1)) ||
        fb || !sane_mmio(cpu) || !sane_mmio(interface) ||
        !sane_mmio(mailbox) || !sane_mmio(dmactl) ||
        readl(ctx->bar0 + GP100_POST) != post ||
        readl(ctx->bar0 + GP100_PFB) != fb || readl(ctx->bar0) != boot0)
        return note_transport(ctx, -EIO);
    return 0;
}

int nv_rs_gp100_cold_consume(struct gp100_cold *ctx)
{
    int error = pci_snapshot(ctx->pdev);

    if (error)
        return note_transport(ctx, error);
    if (!ctx->run || !ctx->rom_verified)
        return note_transport(ctx, -EPERM);
    if (fatal_signal_pending(current))
        return note_transport(ctx, -EINTR);
    if (atomic_cmpxchg(&epoch_consumed, 0, 1))
        return note_transport(ctx, -EBUSY);

    /* The sysfs callback already holds a transient module reference.
     * Hold another through guest shutdown, including on partial writes.
     */
    __module_get(THIS_MODULE);
    ctx->consumed = true;
    ctx->deadline = ktime_add_ms(ktime_get(), 5000);
    return 0;
}

int nv_rs_gp100_cold_finish(struct gp100_cold *ctx)
{
    /*
     * This experiment stops at DEVINIT. Leave the owner quarantined and
     * enforce that the PCI function still cannot initiate host DMA.
     * The external session must monitor the board and arrange recovery.
     */
    return pci_snapshot(ctx->pdev);
}

int nv_rs_gp100_cold_delay(struct gp100_cold *ctx, u32 us)
{
    if (fatal_signal_pending(current))
        return note_transport(ctx, -EINTR);
    if (ktime_get() >= ctx->deadline)
        return note_transport(ctx, -ETIMEDOUT);
    if (us <= 10)
        udelay(us);
    else
        usleep_range(us, us + 25);
    return 0;
}

int nv_rs_gp100_cold_identity(struct gp100_cold *ctx, struct gp100_identity *out)
{
    int error = pci_snapshot(ctx->pdev);
    if (error)
        return note_transport(ctx, error);
    out->vendor = ctx->pdev->vendor;
    out->device = ctx->pdev->device;
    out->subsystem_vendor = ctx->pdev->subsystem_vendor;
    out->subsystem_device = ctx->pdev->subsystem_device;
    return 0;
}

bool nv_rs_gp100_cold_owner_live(struct gp100_cold *ctx)
{
    return pci_snapshot(ctx->pdev) == 0;
}

bool nv_rs_gp100_cold_dma_active(struct gp100_cold *ctx)
{
    u16 command;
    if (pci_read_config_word(ctx->pdev, PCI_COMMAND, &command) || command == U16_MAX)
        return true;
    return command & PCI_COMMAND_MASTER;
}

int nv_rs_gp100_cold_provenance(struct gp100_cold *ctx, const u8 *saved,
                                struct gp100_prom_provenance *out)
{
    u8 chain[SHA256_DIGEST_SIZE], authenticated[SHA256_DIGEST_SIZE];

    if (!out || !ctx->rom_verified || memcmp(saved, ctx->rom, GP100_ROM_SIZE))
        return note_transport(ctx, -EPERM);
    sha256(saved, GP100_PCIR_CHAIN_SIZE, chain);
    sha256(saved, GP100_AUTHENTICATED_SIZE, authenticated);
    if (memcmp(chain, ctx->pcir_chain_digest, sizeof(chain)) ||
        memcmp(authenticated, ctx->authenticated_digest, sizeof(authenticated)) ||
        memcmp(chain, pcir_chain_digest, sizeof(chain)) ||
        memcmp(authenticated, authenticated_digest, sizeof(authenticated)))
        return note_transport(ctx, -EKEYREJECTED);
    out->pcir_chain_bytes = GP100_PCIR_CHAIN_SIZE;
    out->authenticated_bytes = GP100_AUTHENTICATED_SIZE;
    memcpy(out->pcir_chain_sha256, chain, sizeof(chain));
    memcpy(out->authenticated_sha256, authenticated, sizeof(authenticated));
    return 0;
}

int nv_rs_gp100_cold_physical(struct gp100_cold *ctx, struct gp100_physical *out)
{
    int error = pci_snapshot(ctx->pdev);
    if (error)
        return note_transport(ctx, error);
    out->boot0 = readl(ctx->bar0);
    out->post_status = readl(ctx->bar0 + GP100_POST);
    out->cstatus = readl(ctx->bar0 + GP100_PFB);
    if (!sane_mmio(out->boot0) || !sane_mmio(out->post_status) ||
        !sane_mmio(out->cstatus))
        return note_transport(ctx, -EIO);
    return 0;
}

static int read_board_rom(struct gp100_cold *ctx, u8 *rom, u8 *second)
{
    unsigned int offset;

    if (readl(ctx->bar0) != GP100_BOOT0)
        return -ENODEV;

    for (offset = 0; offset < GP100_ROM_SIZE; offset += sizeof(u32)) {
        u32 value = readl(ctx->bar0 + GP100_PROM + offset);
        __le32 *words = (__le32 *)rom;

        words[offset / sizeof(u32)] = cpu_to_le32(value);
    }
    for (offset = 0; offset < GP100_ROM_SIZE; offset += sizeof(u32)) {
        u32 value = readl(ctx->bar0 + GP100_PROM + offset);
        ((__le32 *)second)[offset / sizeof(u32)] = cpu_to_le32(value);
    }
    if (memcmp(rom, second, GP100_ROM_SIZE))
        return -EAGAIN;

    sha256(rom, GP100_PCIR_CHAIN_SIZE, ctx->pcir_chain_digest);
    sha256(rom, GP100_AUTHENTICATED_SIZE, ctx->authenticated_digest);
    if (memcmp(ctx->pcir_chain_digest, pcir_chain_digest,
               sizeof(ctx->pcir_chain_digest)) ||
        memcmp(ctx->authenticated_digest, authenticated_digest,
               sizeof(ctx->authenticated_digest))) {
        dev_err(&ctx->pdev->dev,
                "cold DEVINIT: authenticated PROM mismatch chain=%*phN source=%*phN\n",
                SHA256_DIGEST_SIZE, ctx->pcir_chain_digest,
                SHA256_DIGEST_SIZE, ctx->authenticated_digest);
        return -EKEYREJECTED;
    }
    ctx->rom = rom;
    ctx->rom_verified = true;
    dev_info(&ctx->pdev->dev,
             "cold DEVINIT provenance: token=%s chain_bytes=%u chain=%*phN authenticated_bytes=%u authenticated=%*phN raw_snapshots=2 identical=1\n",
             GP100_PROVENANCE_TOKEN, GP100_PCIR_CHAIN_SIZE,
             SHA256_DIGEST_SIZE, ctx->pcir_chain_digest,
             GP100_AUTHENTICATED_SIZE, SHA256_DIGEST_SIZE,
             ctx->authenticated_digest);
    return 0;
}

static int gp100_handoff_read(void *opaque, u32 offset, u32 *value)
{
    struct gp100_cold *ctx = opaque;
    if (!ctx || !value || !GP100_BAR0_COVERS(ctx->bar0_length, offset) ||
        pci_snapshot(ctx->pdev))
        return -EIO;
    *value = readl(ctx->bar0 + offset);
    return sane_mmio(*value) ? 0 : -EIO;
}

static int release_private_handoff(struct gp100_cold_device *cold)
{
    int error;

    if (!cold || !cold->resources_held || !cold->private_gpu || !cold->pci)
        return -EINVAL;
    error = nv_rs_gpu_owner_remove_retained(&cold->private_gpu);
    if (error)
        return error;
    cold->pci = NULL;
    cold->resources_held = false;
    cold->qualified = false;
    return 0;
}

static void terminal_private_handoff(struct gp100_cold_device *cold)
{
    struct nv_rs_gpu_owner *owner = cold->private_gpu;

    cold->private_gpu = NULL;
    cold->pci = NULL;
    cold->resources_held = false;
    cold->qualified = false;
    nv_rs_gpu_owner_remove_terminal(owner);
}

static int prepare_private_handoff(struct gp100_cold_device *cold,
                                   struct gp100_cold *ctx, u64 *bytes)
{
    struct nv_rs_gp100_handoff_snapshot first = {}, second = {};
    struct nv_rs_gp100_pre_acr_sample pre_acr = {};
    struct nv_rs_probe_info info = {};
    struct nv_rs_pci *pci = NULL;
    int error;

    if (!cold)
        return -EINVAL;
    if (cold->resources_held || cold->qualified || cold->pci || cold->private_gpu)
        return -EBUSY;
    error = pci_snapshot(cold->pdev);
    if (error)
        return error;
    error = nv_rs_pci_borrow_bar0(cold->pdev, cold->bar0,
                                  cold->mapped_bytes, &pci);
    if (error)
        return error;
    error = nv_rs_gp100_capture_handoff_snapshot(ctx, gp100_handoff_read,
            (u64)(uintptr_t)cold, (u64)(uintptr_t)pci, &first);
    if (!error)
        error = nv_rs_gp100_capture_handoff_snapshot(ctx, gp100_handoff_read,
                (u64)(uintptr_t)cold, (u64)(uintptr_t)pci, &second);
    if (error)
        goto out_pci;
    info.vendor = cold->pdev->vendor;
    info.device = cold->pdev->device;
    info.subvendor = cold->pdev->subsystem_vendor;
    info.subdevice = cold->pdev->subsystem_device;
    info.boot0 = readl(cold->bar0);
    info.boot1 = readl(cold->bar0 + 4);
    info.boot42 = readl(cold->bar0 + 0xa00);
    if (!sane_mmio(info.boot0) || !sane_mmio(info.boot1) ||
        !sane_mmio(info.boot42)) {
        error = -EIO;
        goto out_pci;
    }
    error = nv_rs_gpu_owner_create_private(pci, &info, &cold->private_gpu);
    if (error)
        goto out_pci;
    cold->pci = pci;
    cold->resources_held = true;
    error = nv_rs_gpu_owner_qualify_gp100(cold->private_gpu, pci,
            (u64)(uintptr_t)cold, &first, &second, bytes);
    if (!error)
        error = pci_snapshot(cold->pdev);
    if (!error)
        error = nv_rs_gpu_owner_pre_acr_gp100(cold->private_gpu, pci, &pre_acr);
    if (!error)
        error = pci_snapshot(cold->pdev);
    if (error)
        goto out_close_held;
    dev_info(&cold->pdev->dev,
             "cold DEVINIT pre-ACR checkpoint: boot0=%08x post=%08x cstatus=%08x dma=absent runtime=blocked\n",
             pre_acr.boot0, pre_acr.post, pre_acr.cstatus);
    dev_info(&cold->pdev->dev,
             "cold DEVINIT firmware checkpoint: records=%u image=%u metadata=%u signatures=%x runtime=blocked\n",
             pre_acr.records, pre_acr.image_decoded_bytes,
             pre_acr.metadata_bytes, pre_acr.signature_mask);
    cold->qualified = true;
    return 0;
out_close_held:
    {
        int cleanup = release_private_handoff(cold);
        if (cleanup) {
            dev_err(&cold->pdev->dev,
                    "cold DEVINIT: pre-ACR errno=%d cleanup=%d resources=retained\n",
                    error, cleanup);
            return error;
        }
        return error;
    }
out_pci:
    nv_rs_pci_put(pci);
    return error;
}

static int run_private_signed_acr(struct gp100_cold_device *cold)
{
    struct nv_rs_gp100_acr_checkpoint checkpoint = {};
    int error;

    if (!cold || !cold->qualified || !cold->resources_held ||
        !cold->private_gpu || !cold->pci)
        return -EINVAL;
    error = pci_snapshot(cold->pdev);
    if (error)
        return error;
    error = nv_rs_gpu_owner_signed_acr_gp100(cold->private_gpu, cold->pci,
                                              &checkpoint);
    if (error)
        return error;
    error = pci_snapshot(cold->pdev);
    if (error)
        return error;
    dev_info(&cold->pdev->dev,
             "cold DEVINIT signed ACR checkpoint: mailbox=%08x post=%08x cstatus=%08x wpr=%08x/%08x dma=absent runtime=blocked\n",
             checkpoint.mailbox0, checkpoint.post_after,
             checkpoint.cstatus_after, checkpoint.wpr_lo_after,
             checkpoint.wpr_hi_after);
    return 0;
}

static int run_private_signature_proof(struct gp100_cold_device *cold)
{
    struct nv_rs_gp100_signature_proof proof = {};
    int error;

    if (!cold || !cold->qualified || !cold->resources_held ||
        !cold->private_gpu || !cold->pci)
        return -EINVAL;
    error = pci_snapshot(cold->pdev);
    if (error)
        return error;
    error = nv_rs_gpu_owner_signature_proof_gp100(cold->private_gpu, cold->pci,
                                                   &proof);
    if (error)
        return error;
    error = pci_snapshot(cold->pdev);
    if (error)
        return error;
    dev_info(&cold->pdev->dev,
             "cold DEVINIT signature selector proof: selector=%08x debug=%u pmc=%08x cpuctl=%08x dmactl=%08x samples=2 stable=1 firmware_writes=0 runtime=blocked\n",
             proof.selector, proof.debug_signature, proof.pmc_enable,
             proof.cpuctl, proof.dmactl);
    return 0;
}

static ssize_t gp100_cold_devinit_store(struct device *dev,
                                      struct device_attribute *attr,
                                      const char *buf, size_t count)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct gp100_cold_device *cold;
    struct gp100_cold_outcome outcome = {};
    struct gp100_cold ctx = { .pdev = pdev };
    const char *stage = "device-lock";
    ssize_t result;
    int final_error = 0;
    u8 *rom, *scratch;

    if (!capable(CAP_SYS_RAWIO))
        return -EPERM;
    if (strlen(buf) != count)
        return -EINVAL;
    if (sysfs_streq(buf, "run-once"))
        ctx.run = true;
    else if (!sysfs_streq(buf, "inspect"))
        return -EINVAL;

    if (!try_module_get(THIS_MODULE))
        return -ENODEV;

    /* Removal holds the device lock while it drains this sysfs file. */
    if (!device_trylock(dev)) {
        result = -EBUSY;
        goto out_put;
    }

    stage = "owner";
    cold = pci_get_drvdata(pdev);
    ctx.bar0 = cold ? cold->bar0 : NULL;
    ctx.bar0_length = cold ? cold->mapped_bytes : 0;
    /* A failed cleanup may be retried without executing the consumed ROM. */
    if (cold && ctx.run && cold->resources_held && !cold->qualified) {
        stage = "private-cleanup";
        result = release_private_handoff(cold);
        if (!result)
            result = -EUCLEAN;
        goto out_unlock;
    }
    if (!ctx.bar0 || !cold || !cold->registered || atomic_read(&epoch_consumed)) {
        /* `registered` is set under this same device lock, so the epoch cannot be consumed
         * before the module knows it owns the board; such a store only reports busy. */
        result = -EBUSY;
        goto out_unlock;
    }
    stage = "pci-snapshot";
    result = pci_snapshot(pdev);
    if (result)
        goto out_unlock;

    stage = "read-buffers";
    rom = kvmalloc(GP100_ROM_SIZE, GFP_KERNEL);
    if (!rom) {
        result = -ENOMEM;
        goto out_unlock;
    }
    scratch = kvmalloc(GP100_ROM_SIZE, GFP_KERNEL);
    if (!scratch) {
        result = -ENOMEM;
        goto out_free;
    }

    stage = "board-prom";
    result = read_board_rom(&ctx, rom, scratch);
    if (result)
        goto out_scratch;

    stage = NULL;
    nv_rs_gp100_cold_execute(&ctx, rom, scratch, GP100_ROM_SIZE, ctx.run, &outcome);
    dev_info(dev,
             "cold DEVINIT %s: error=%u state=%u io=%d consumed=%u phase=%u last_read=%06x:%08x last_write=%06x post=%08x cstatus=%08x memory_ready=%u\n",
             ctx.run ? "run" : "inspect", outcome.error, outcome.state,
             ctx.transport_error, ctx.consumed, ctx.phase, ctx.last_read_reg,
             ctx.last_read_value, ctx.last_write_reg, outcome.post,
             outcome.cstatus, outcome.memory_ready);
    if (ctx.consumed) {
        /* Keep suppressing the `after:` record on failure, but report the failure: when the
         * run would otherwise succeed, this is the only evidence the caller gets that the
         * post-DEVINIT readback never happened. The attempt stays consumed either way. */
        final_error = pci_snapshot(pdev);
        if (!final_error)
            dev_info(dev, "cold DEVINIT after: boot0=%08x post=%08x mailbox=%08x pfb=%08x\n",
                     readl(ctx.bar0), readl(ctx.bar0 + GP100_POST),
                     readl(ctx.bar0 + GP100_MAILBOX), readl(ctx.bar0 + GP100_PFB));
    }

    if (ctx.transport_error)
        result = ctx.transport_error;
    else if (outcome.error)
        result = -EIO;
    else if (ctx.run && !nv_rs_gp100_completed_checkpoint_gate(
                outcome.error, outcome.state, ctx.consumed, ctx.phase,
                outcome.post, outcome.cstatus, outcome.memory_ready))
        result = -EUCLEAN;
    else if (final_error)
        result = final_error;
    else if (ctx.run && gp100_vfio_prepare_private) {
        u64 bytes = 0;
        result = prepare_private_handoff(cold, &ctx, &bytes);
        if (!result) {
            dev_info(dev, "cold DEVINIT handoff: bytes=%llu runtime=blocked\n",
                     bytes);
            if (gp100_vfio_signature_probe)
                result = run_private_signature_proof(cold);
            else if (gp100_vfio_signed_acr)
                result = run_private_signed_acr(cold);
            if (result && gp100_vfio_signature_probe)
                dev_err(dev,
                        "cold DEVINIT signature selector proof: errno=%zd firmware_writes=0 runtime=blocked\n",
                        result);
            else if (result)
                dev_err(dev,
                        "cold DEVINIT signed ACR: errno=%zd runtime=blocked (see 4c470390..398 stage/readback notes)\n",
                        result);
            if (!result)
                result = count;
        } else
            dev_err(dev, "cold DEVINIT handoff: errno=%zd runtime=blocked\n",
                    result);
    } else
        result = count;
out_scratch:
    kvfree(scratch);
out_free:
    kvfree(rom);
out_unlock:
    device_unlock(dev);
out_put:
    if (stage)
        dev_info(dev, "cold DEVINIT refusal: action=%s stage=%s errno=%zd consumed=0\n",
                 ctx.run ? "run" : "inspect", stage, result);
    module_put(THIS_MODULE);
    return result;
}
static DEVICE_ATTR_WO(gp100_cold_devinit);

static int gp100_cold_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
    const char *stage = "identity";
    struct gp100_cold_device *cold;
    size_t mapped_bytes = gp100_vfio_prepare_private ?
        GP100_BAR0_MAPPED_BYTES : GP100_PROM + GP100_ROM_SIZE;
    void __iomem *bar0;
    int error;

    if (!target_matches(pdev) || atomic_read(&epoch_consumed)) {
        error = -ENODEV;
        goto refuse;
    }
    stage = "bar0-resource";
    if (!(pci_resource_flags(pdev, 0) & IORESOURCE_MEM) ||
        pci_resource_len(pdev, 0) < mapped_bytes) {
        error = -ENXIO;
        goto refuse;
    }

    stage = "owner-allocation";
    cold = kzalloc(sizeof(*cold), GFP_KERNEL);
    if (!cold) {
        error = -ENOMEM;
        goto refuse;
    }
    cold->pdev = pdev;
    stage = "enable-memory";
    error = pci_enable_device_mem(pdev);
    if (error)
        goto free_cold;
    stage = "pci-snapshot";
    error = pci_snapshot(pdev);
    if (error)
        goto disable;
    stage = "bar0-claim";
    error = pci_request_selected_regions_exclusive(pdev, BIT(0), GP100_DRIVER);
    if (error)
        goto disable;
    stage = "bar0-map";
    bar0 = pci_iomap_range(pdev, 0, 0, mapped_bytes);
    if (!bar0) {
        error = -ENOMEM;
        goto release;
    }

    pm_runtime_get_noresume(&pdev->dev);
    cold->bar0 = bar0;
    cold->mapped_bytes = mapped_bytes;
    pci_set_drvdata(pdev, cold);
    stage = "sysfs";
    error = device_create_file(&pdev->dev, &dev_attr_gp100_cold_devinit);
    if (!error)
        return 0;

    pci_set_drvdata(pdev, NULL);
    cold->registered = false;
    pm_runtime_put_noidle(&pdev->dev);
    pci_iounmap(pdev, bar0);
release:
    pci_release_selected_regions(pdev, BIT(0));
disable:
    pci_disable_device(pdev);
free_cold:
    kfree(cold);
refuse:
    dev_info(&pdev->dev, "cold DEVINIT probe refusal: stage=%s errno=%d\n", stage, error);
    return error;
}

static void gp100_cold_remove(struct pci_dev *pdev)
{
    struct gp100_cold_device *cold = pci_get_drvdata(pdev);
    void __iomem *bar0 = cold ? cold->bar0 : NULL;

    device_remove_file(&pdev->dev, &dev_attr_gp100_cold_devinit);
    if (cold && cold->resources_held)
        terminal_private_handoff(cold);
    pci_set_drvdata(pdev, NULL);
    pci_iounmap(pdev, bar0);
    pci_release_selected_regions(pdev, BIT(0));
    pci_disable_device(pdev);
    pm_runtime_put_noidle(&pdev->dev);
    kfree(cold);
}

#ifdef CONFIG_PM_SLEEP
static int gp100_cold_suspend(struct device *dev)
{
    return -EBUSY;
}

static const struct dev_pm_ops gp100_cold_pm = {
    .suspend = gp100_cold_suspend,
    .freeze = gp100_cold_suspend,
    .poweroff = gp100_cold_suspend,
};
#endif

static const struct pci_device_id gp100_cold_ids[] = {
    { PCI_DEVICE_SUB(0x10de, 0x15f8, 0x10de, 0x118f) },
    {}
};

static struct pci_driver gp100_cold_driver = {
    .name = GP100_DRIVER,
    .id_table = gp100_cold_ids,
    .probe = gp100_cold_probe,
    .remove = gp100_cold_remove,
    .driver = {
        .suppress_bind_attrs = true,
#ifdef CONFIG_PM_SLEEP
        .pm = &gp100_cold_pm,
#endif
    },
};

bool nv_rs_gp100_cold_enabled(void)
{
    return gp100_vfio_target[0] != '\0';
}

bool nv_rs_gp100_cold_options_valid(void)
{
    return (!gp100_vfio_prepare_private || nv_rs_gp100_cold_enabled()) &&
           (!gp100_vfio_signed_acr || gp100_vfio_prepare_private) &&
           (!gp100_vfio_signature_probe || gp100_vfio_prepare_private) &&
           !(gp100_vfio_signed_acr && gp100_vfio_signature_probe);
}

int nv_rs_gp100_cold_register(void)
{
    struct pci_dev *pdev;
    int error;

#ifdef CONFIG_X86
    if (!boot_cpu_has(X86_FEATURE_HYPERVISOR))
        return -EOPNOTSUPP;
#else
    return -EOPNOTSUPP;
#endif
    if (strcmp(gp100_vfio_target, GP100_VFIO_BDF))
        return -EINVAL;

    pdev = pci_get_domain_bus_and_slot(0, 1, PCI_DEVFN(0, 0));
    if (!pdev)
        return -ENODEV;
    if (!target_matches(pdev)) {
        error = -ENODEV;
        goto put;
    }

    error = pci_register_driver(&gp100_cold_driver);
    if (error)
        goto put;
    /* Registering the driver alone succeeds even if probe rejected the
     * board or some other driver owns it.
     */
    device_lock(&pdev->dev);
    error = pdev->driver == &gp100_cold_driver ? 0 : -ENODEV;
    if (!error) {
        struct gp100_cold_device *cold = pci_get_drvdata(pdev);
        /* Committed under the same device lock the store takes, so a concurrent run-once
         * either runs entirely before this point (and is refused) or entirely after it. */
        if (cold)
            cold->registered = true;
        else
            error = -ENODEV;
    }
    device_unlock(&pdev->dev);
    if (error)
        pci_unregister_driver(&gp100_cold_driver);
put:
    pci_dev_put(pdev);
    return error;
}

void nv_rs_gp100_cold_unregister(void)
{
    pci_unregister_driver(&gp100_cold_driver);
}
