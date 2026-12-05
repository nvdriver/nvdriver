// SPDX-License-Identifier: MIT
/* Dedicated P104-100 PCI owner for one manually triggered DEVINIT attempt. */
#include <crypto/sha2.h>
#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/delay.h>
#include <linux/firmware.h>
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
#include "gp104_cold.h"
#include "gp104_probe_owner.h"
#include "gpu_owner.h"

#define GP104_DRIVER "nvidia_rs_gp104_cold"
#define GP104_VFIO_BDF "0000:03:00.0"
/* Raw usable FB register measured after stock POST on this exact P104. */
#define GP104_POSTED_FB 0x208
#define GP104_BOOT0 0x134000a1
#define GP104_PROM 0x300000
#define GP104_ROM_SIZE 0x40000
#define GP104_POST 0x2240c
#define GP104_PFB 0x100ce0
#define GP104_MAILBOX 0x10a040
#define GP104_HWCFG 0x10a108

static char *gp104_vfio_target = "";
module_param(gp104_vfio_target, charp, 0400);
MODULE_PARM_DESC(gp104_vfio_target, "P104 VFIO DEVINIT diagnostic (guest 0000:03:00.0 only)");

static char *gp104_same_owner_target = "";
module_param(gp104_same_owner_target, charp, 0400);
MODULE_PARM_DESC(gp104_same_owner_target, "P104 DEVINIT under nvidia_rs PCI ownership, stop before WPR (guest 0000:03:00.0 only)");

static bool gp104_same_owner_signed_acr;
module_param(gp104_same_owner_signed_acr, bool, 0400);
MODULE_PARM_DESC(gp104_same_owner_signed_acr, "P104 same-owner signed SEC2 and retained WPR; no FECS or runtime");

static bool gp104_same_owner_fecs_probe;
module_param(gp104_same_owner_fecs_probe, bool, 0400);
MODULE_PARM_DESC(gp104_same_owner_fecs_probe, "P104 private FECS size query after verified ACR on an already-running FECS");

static bool gp104_same_owner_pmu_preflight;
module_param(gp104_same_owner_pmu_preflight, bool, 0400);
MODULE_PARM_DESC(gp104_same_owner_pmu_preflight, "P104 private GP104 PMU FBQ inspection after verified signed ACR");

static bool gp104_same_owner_pmu_bind;
module_param(gp104_same_owner_pmu_bind, bool, 0400);
MODULE_PARM_DESC(gp104_same_owner_pmu_bind, "P104 private retained PMU FBQ bind after signed ACR; no Falcon start");

static bool gp104_same_owner_pmu_prepare_fbq;
module_param(gp104_same_owner_pmu_prepare_fbq, bool, 0400);
MODULE_PARM_DESC(gp104_same_owner_pmu_prepare_fbq, "P104 private retained primary PMU FBQ preparation and bind; stop before INIT");

static bool gp104_same_owner_pmu_preserve_acr;
module_param(gp104_same_owner_pmu_preserve_acr, bool, 0400);
MODULE_PARM_DESC(gp104_same_owner_pmu_preserve_acr, "P104 private retained primary FBQ bind without PMU reset or START");

static const u8 board_digest[SHA256_DIGEST_SIZE] = {
    0xd7, 0x12, 0x9f, 0x46, 0xb2, 0x1c, 0x6c, 0x1b,
    0x38, 0x7a, 0x6b, 0xde, 0xac, 0x35, 0x15, 0xd3,
    0xa7, 0xbf, 0x97, 0x97, 0x41, 0xad, 0x77, 0x52,
    0xfa, 0xd3, 0x1e, 0x86, 0x72, 0xe5, 0xac, 0x1f,
};

/* A consumed attempt owns a permanent module reference in the guest. */
static atomic_t epoch_consumed = ATOMIC_INIT(0);

struct gp104_cold {
    struct pci_dev *pdev;
    void __iomem *bar0;
    ktime_t deadline;
    u32 phase;
    u32 last_read_reg;
    u32 last_read_value;
    u32 last_write_reg;
    int transport_error;
    bool rom_verified;
    bool run;
    bool consumed;
    struct nv_rs_pci *lease;
};

struct gp104_cold_outcome {
    u32 fb_raw;
    u32 error;
};

extern void nv_rs_gp104_cold_execute(struct gp104_cold *ctx, const u8 *rom,
                                    size_t len, bool run,
                                    struct gp104_cold_outcome *out);
void nv_rs_gp104_cold_phase(struct gp104_cold *ctx, u32 phase);
int nv_rs_gp104_cold_read(struct gp104_cold *ctx, u32 offset, u32 *out);
int nv_rs_gp104_cold_write(struct gp104_cold *ctx, u32 offset, u32 value);
int nv_rs_gp104_cold_verify(struct gp104_cold *ctx);
int nv_rs_gp104_cold_consume(struct gp104_cold *ctx);
int nv_rs_gp104_cold_finish(struct gp104_cold *ctx);
int nv_rs_gp104_cold_delay(struct gp104_cold *ctx, u32 us);

static bool target_matches(struct pci_dev *pdev)
{
    return !strcmp(pci_name(pdev), GP104_VFIO_BDF) && !pdev->is_virtfn &&
           pdev->vendor == 0x10de && pdev->device == 0x1b87 &&
           pdev->subsystem_vendor == 0x10de &&
           pdev->subsystem_device == 0x1237;
}

static bool link_usable(struct pci_dev *pdev)
{
    return READ_ONCE(pdev->error_state) == pci_channel_io_normal &&
           pdev->current_state == PCI_D0;
}

static bool gp104_cold_accessible(const struct gp104_cold *ctx)
{
    return link_usable(ctx->pdev) &&
           (!ctx->lease || !nv_rs_pci_is_removed(ctx->lease));
}

static bool sane_mmio(u32 word)
{
    return word != U32_MAX && (word >> 20) != 0xbad;
}

static int pci_snapshot(struct pci_dev *pdev, bool require_memory_decode)
{
    u32 id, subsystem;
    u16 command, device_status;

    if (!target_matches(pdev) || !link_usable(pdev) ||
        pci_read_config_dword(pdev, PCI_VENDOR_ID, &id) ||
        pci_read_config_dword(pdev, PCI_SUBSYSTEM_VENDOR_ID, &subsystem) ||
        pci_read_config_word(pdev, PCI_COMMAND, &command) ||
        id != 0x1b8710de || subsystem != 0x123710de)
        return -ENODEV;

    if (command == U16_MAX || (require_memory_decode && !(command & PCI_COMMAND_MEMORY)) ||
        (command & PCI_COMMAND_MASTER) || !pci_is_pcie(pdev) ||
        pcie_capability_read_word(pdev, PCI_EXP_DEVSTA, &device_status) ||
        device_status == U16_MAX || (device_status & PCI_EXP_DEVSTA_TRPND))
        return -EIO;
    return 0;
}

static int note_transport(struct gp104_cold *ctx, int error)
{
    ctx->transport_error = error;
    return error;
}

void nv_rs_gp104_cold_phase(struct gp104_cold *ctx, u32 phase)
{
    ctx->phase = phase;
    dev_info(&ctx->pdev->dev, "cold DEVINIT run phase=%u consumed=%u\n",
             phase, ctx->consumed);
}

int nv_rs_gp104_cold_read(struct gp104_cold *ctx, u32 offset, u32 *out)
{
    switch (offset) {
    case 0:
    case GP104_POST:
    case GP104_PFB:
    case GP104_MAILBOX:
    case GP104_HWCFG:
    case 0x10a048:
    case 0x10a10c:
    case 0x10a1c4:
    case 0x10a3c0:
        break;
    default:
        return note_transport(ctx, -EINVAL);
    }

    if (!gp104_cold_accessible(ctx))
        return note_transport(ctx, -ENODEV);

    *out = readl(ctx->bar0 + offset);
    ctx->last_read_reg = offset;
    ctx->last_read_value = *out;
    return 0;
}

int nv_rs_gp104_cold_write(struct gp104_cold *ctx, u32 offset, u32 value)
{
    switch (offset) {
    case 0x10a014:
    case GP104_MAILBOX:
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
    case 0x10a3c0:
        break;
    default:
        return note_transport(ctx, -EINVAL);
    }

    if (!ctx->run || !ctx->consumed)
        return note_transport(ctx, -EPERM);
    if (!gp104_cold_accessible(ctx))
        return note_transport(ctx, -ENODEV);
    if (ktime_get() >= ctx->deadline)
        return note_transport(ctx, -ETIMEDOUT);

    writel(value, ctx->bar0 + offset);
    ctx->last_write_reg = offset;
    return 0;
}

int nv_rs_gp104_cold_verify(struct gp104_cold *ctx)
{
    u32 boot0, post, fb, cfg, cpu, interface, reset, mailbox, ctx050, ctx054, ctx480, dmactl;
    int error;

    if (!gp104_cold_accessible(ctx))
        return note_transport(ctx, -ENODEV);
    error = pci_snapshot(ctx->pdev, true);
    if (error)
        return note_transport(ctx, error);
    if (!ctx->rom_verified || atomic_read(&epoch_consumed))
        return note_transport(ctx, -EPERM);

    boot0 = readl(ctx->bar0);
    post = readl(ctx->bar0 + GP104_POST);
    fb = readl(ctx->bar0 + GP104_PFB);
    cfg = readl(ctx->bar0 + GP104_HWCFG);
    cpu = readl(ctx->bar0 + 0x10a100);
    interface = readl(ctx->bar0 + 0x10a048);
    reset = readl(ctx->bar0 + 0x10a3c0);
    mailbox = readl(ctx->bar0 + GP104_MAILBOX);
    ctx050 = readl(ctx->bar0 + 0x10a050);
    ctx054 = readl(ctx->bar0 + 0x10a054);
    ctx480 = readl(ctx->bar0 + 0x10a480);
    dmactl = readl(ctx->bar0 + 0x10a10c);
    dev_info(&ctx->pdev->dev,
             "cold DEVINIT before: boot0=%08x post=%08x pfb=%08x hwcfg=%08x cpuctl=%08x interface=%08x reset=%08x mailbox=%08x ctx050=%08x ctx054=%08x ctx480=%08x dmactl=%08x\n",
             boot0, post, fb, cfg, cpu, interface, reset, mailbox, ctx050, ctx054, ctx480, dmactl);

    if (boot0 != GP104_BOOT0 || !sane_mmio(post) || (post & BIT(1)) ||
        fb || !cfg || !sane_mmio(cfg) || !sane_mmio(cpu) ||
        !sane_mmio(interface) || !sane_mmio(reset) || (reset & BIT(0)) ||
        !sane_mmio(mailbox) || !sane_mmio(dmactl) || (dmactl & 6) ||
        ctx050 || ctx054 || ctx480 ||
        readl(ctx->bar0 + GP104_HWCFG) != cfg || readl(ctx->bar0) != boot0)
        return note_transport(ctx, -EIO);
    return 0;
}

int nv_rs_gp104_cold_consume(struct gp104_cold *ctx)
{
    int error;

    if (!gp104_cold_accessible(ctx))
        return note_transport(ctx, -ENODEV);
    error = pci_snapshot(ctx->pdev, true);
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
    if (!ctx->lease)
        __module_get(THIS_MODULE);
    ctx->consumed = true;
    ctx->deadline = ktime_add_ms(ktime_get(), 5000);
    return 0;
}

int nv_rs_gp104_cold_finish(struct gp104_cold *ctx)
{
    int error;

    /*
     * This experiment stops at DEVINIT. Leave the owner quarantined and
     * enforce that the PCI function still cannot initiate host DMA.
     * The external session must monitor the board and arrange recovery.
     */
    error = pci_snapshot(ctx->pdev, true);
    return error ? note_transport(ctx, error) : 0;
}

int nv_rs_gp104_cold_delay(struct gp104_cold *ctx, u32 us)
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

static int read_board_rom(struct gp104_cold *ctx, u8 *rom)
{
    u8 digest[SHA256_DIGEST_SIZE];
    unsigned int offset;

    if ((ctx->lease && !gp104_cold_accessible(ctx)) ||
        readl(ctx->bar0) != GP104_BOOT0)
        return -ENODEV;

    for (offset = 0; offset < GP104_ROM_SIZE; offset += sizeof(u32)) {
        __le32 *words = (__le32 *)rom;

        if (ctx->lease && !(offset & 0xfff) && !gp104_cold_accessible(ctx))
            return -ENODEV;
        words[offset / sizeof(u32)] = cpu_to_le32(readl(ctx->bar0 + GP104_PROM + offset));
    }

    sha256(rom, GP104_ROM_SIZE, digest);
    if (memcmp(digest, board_digest, sizeof(digest))) {
        dev_err(&ctx->pdev->dev, "cold DEVINIT: live PROM digest mismatch: %*phN\n",
                SHA256_DIGEST_SIZE, digest);
        return -EKEYREJECTED;
    }
    ctx->rom_verified = true;
    return 0;
}

/* Bound to the ordinary PCI driver, with no RM or runtime publication. */
enum gp104_probe_checkpoint {
    GP104_PRE_LEASE = 1,
    GP104_INSPECT = 2,
    GP104_EXECUTE = 3,
    GP104_POST_READBACK = 4,
    GP104_SCRATCH_UNREGISTERED = 5,
    GP104_PCI_LOST = 6,
    GP104_PRIVATE_OWNER = 7,
    GP104_PRIVATE_SCRATCH_REJECTED = 8,
    GP104_PRIVATE_SCRATCH_RESERVED = 9,
    GP104_PRIVATE_ACR_REJECTED = 10,
    GP104_PRIVATE_ACR_HELD = 11,
    GP104_PRIVATE_FECS_REJECTED = 12,
    GP104_PRIVATE_FECS_REPLIED = 13,
    GP104_PRIVATE_PMU_PREFLIGHT = 14,
    GP104_PRIVATE_PMU_BIND = 15,
    GP104_PRIVATE_PMU_BOUND = 16,
    GP104_PRIVATE_PMU_FBQ_PREPARE = 17,
    GP104_PRIVATE_PMU_FBQ_PREPARED = 18,
    GP104_PRIVATE_PMU_PRESERVE = 19,
    GP104_PRIVATE_PMU_PRESERVED = 20,
};

struct gp104_same_owner {
    struct nv_rs_gp104_probe_owner owner;
    struct nv_rs_gpu_owner *private_gpu;
    /* Retained snapshot and owner on success or any possibly partial write.
     * Only a future verified retirement may consume it, including on remove. */
    void *acr_hold;
    u64 generation;
    struct gp104_cold io;
    struct gp104_cold_outcome outcome;
    struct nv_rs_gp104_post_evidence last_post;
    u32 devinit_mailbox;
    bool post_sampled;
    enum gp104_probe_checkpoint checkpoint;
    u8 *rom;
};

/* Exactly one target per module. The retained lease and module reference
 * survive driver removal, including after a partially executed attempt.
 */
static struct gp104_same_owner same_owner;

bool nv_rs_gp104_same_owner_enabled(void)
{
    return gp104_same_owner_target[0] != '\0';
}

int nv_rs_gp104_same_owner_target(struct pci_dev *pdev)
{
#ifdef CONFIG_X86
    if (!boot_cpu_has(X86_FEATURE_HYPERVISOR))
        return -EOPNOTSUPP;
#else
    return -EOPNOTSUPP;
#endif
    if (strcmp(gp104_same_owner_target, GP104_VFIO_BDF))
        return -EINVAL;
    return target_matches(pdev) ? 0 : -ENODEV;
}

static int same_owner_run(struct gp104_same_owner *s, bool run)
{
    s->io.run = run;
    s->io.transport_error = 0;
    nv_rs_gp104_cold_execute(&s->io, s->rom, GP104_ROM_SIZE, run, &s->outcome);
    if (s->io.transport_error)
        return s->io.transport_error;
    if (s->outcome.error == 6)
        return -ETIMEDOUT;
    if (s->outcome.error || (run && s->outcome.fb_raw != GP104_POSTED_FB))
        return -EIO;
    return 0;
}

static int same_owner_observe_cold(void *opaque, struct nv_rs_pci *pci,
                                   struct nv_rs_gp104_cold_evidence *sample)
{
    struct gp104_same_owner *s = opaque;
    struct gp104_cold *io = &s->io;
    u64 bar0, physical, length;
    int error;

    s->checkpoint = GP104_INSPECT;
    error = nv_rs_pci_bar0_info(pci, &bar0, &physical, &length);
    if (error)
        return error;
    if (length < GP104_PROM + GP104_ROM_SIZE)
        return -ENXIO;
    io->bar0 = (void __iomem *)(unsigned long)bar0;
    error = pci_snapshot(io->pdev, true);
    if (error)
        return error;
    error = read_board_rom(io, s->rom);
    if (error)
        return error;
    error = same_owner_run(s, false);
    if (error)
        return error;

    sample->boot0 = readl(io->bar0);
    sample->post = readl(io->bar0 + GP104_POST);
    sample->cstatus = readl(io->bar0 + GP104_PFB);
    sample->board_matches = target_matches(io->pdev);
    sample->rom_matches = io->rom_verified;
    sample->pci_quiet = !pci_snapshot(io->pdev, true);
    sample->pmu_cold = true; /* The read-only Rust inspect passed. */
    return 0;
}

static int same_owner_execute(void *opaque, struct nv_rs_pci *pci)
{
    struct gp104_same_owner *s = opaque;

    s->checkpoint = GP104_EXECUTE;
    if (nv_rs_pci_is_removed(pci))
        return -ENODEV;
    return same_owner_run(s, true);
}

static int same_owner_observe_post(void *opaque, struct nv_rs_pci *pci,
                                   struct nv_rs_gp104_post_evidence *sample)
{
    struct gp104_same_owner *s = opaque;
    struct gp104_cold *io = &s->io;
    bool first_post = s->checkpoint == GP104_EXECUTE;
    int error;

    if (first_post)
        s->checkpoint = GP104_POST_READBACK;
    error = pci_snapshot(io->pdev, true);
    if (error)
        return error;
    sample->boot0 = readl(io->bar0);
    sample->post = readl(io->bar0 + GP104_POST);
    sample->cstatus = readl(io->bar0 + GP104_PFB);
    sample->mailbox = readl(io->bar0 + GP104_MAILBOX);
    sample->pci_quiet = !pci_snapshot(io->pdev, true);
    s->last_post = *sample;
    if (first_post)
        s->devinit_mailbox = sample->mailbox;
    s->post_sampled = true;
    return 0;
}

static const struct nv_rs_gp104_probe_ops same_owner_ops = {
    .observe_cold = same_owner_observe_cold,
    .execute = same_owner_execute,
    .observe_post = same_owner_observe_post,
};

static int same_owner_prepare_gpu(struct gp104_same_owner *s,
        struct pci_dev *pdev, struct nv_rs_pci *pci)
{
    struct nv_rs_probe_info info = {
        .vendor = pdev->vendor, .device = pdev->device,
        .subvendor = pdev->subsystem_vendor, .subdevice = pdev->subsystem_device,
    };
    int error;

    error = pci_snapshot(pdev, true);
    if (!error)
        error = nv_rs_pci_read32(pci, 0, &info.boot0);
    if (!error)
        error = nv_rs_pci_read32(pci, 4, &info.boot1);
    if (!error)
        error = nv_rs_pci_read32(pci, 0xa00, &info.boot42);
    if (error)
        return error;
    if (info.boot0 != GP104_BOOT0 || info.boot1 == U32_MAX || info.boot42 == U32_MAX ||
        (info.boot1 >> 16) == 0xbadf || (info.boot42 >> 16) == 0xbadf)
        return -EIO;
    /* The private GPU owns its own reference to the same mapping. The
     * post-attempt PCI quarantine keeps the original reference independently. */
    if (!nv_rs_pci_get(pci))
        return -ENODEV;
    error = nv_rs_gpu_owner_create_private(pci, &info, &s->private_gpu);
    if (error) {
        nv_rs_pci_put(pci);
        return error;
    }
    return nv_rs_gpu_owner_check_private(s->private_gpu, pci, &s->generation);
}

static bool firmware_matches(const struct firmware *fw, size_t size,
        const u8 expected[SHA256_DIGEST_SIZE])
{
    u8 digest[SHA256_DIGEST_SIZE];

    if (fw->size != size)
        return false;
    sha256(fw->data, fw->size, digest);
    return !memcmp(digest, expected, sizeof(digest));
}

static int same_owner_signed_acr(struct gp104_same_owner *s, struct nv_rs_pci *pci)
{
    static const u8 pack_digest[SHA256_DIGEST_SIZE] = {
        0x41, 0xfc, 0xdb, 0x55, 0x11, 0x94, 0xee, 0x3d,
        0xfd, 0x65, 0x23, 0x27, 0x37, 0xda, 0x81, 0x17,
        0x6f, 0xc7, 0x7a, 0xa3, 0x96, 0x2a, 0x45, 0x09,
        0xd5, 0x2b, 0x6e, 0x9b, 0x80, 0x80, 0x67, 0x39,
    };
    static const u8 wpr_digest[SHA256_DIGEST_SIZE] = {
        0xad, 0xeb, 0xb1, 0x0f, 0x68, 0xe6, 0x95, 0xa6,
        0xbf, 0xe2, 0x8a, 0x9a, 0xc2, 0x20, 0xa2, 0xfd,
        0xe2, 0xba, 0x03, 0x0f, 0xa8, 0x11, 0xfd, 0x28,
        0xed, 0xf3, 0xa2, 0x8a, 0x97, 0x63, 0x77, 0x8f,
    };
    const struct firmware *pack, *wpr;
    struct device *device = &s->io.pdev->dev;
    int error;

    if (s->acr_hold)
        return -EBUSY;
    error = request_firmware_direct(&pack, "nvidia-rs/gp104-signed/gp10x.fw", device);
    if (error)
        return error;
    error = request_firmware_direct(&wpr, "nvidia-rs/gp104-signed/wpr.bin", device);
    if (error)
        goto release_pack;
    if (!firmware_matches(pack, 135832, pack_digest) ||
        !firmware_matches(wpr, 811008, wpr_digest)) {
        error = -EINVAL;
        goto release_wpr;
    }
    error = nv_rs_gp104_probe_confirm_post(&s->owner, pci);
    if (!error)
        error = nv_rs_gpu_owner_bootstrap_gp104(s->private_gpu, pci, pack, wpr,
                                               &s->acr_hold);
release_wpr:
    release_firmware(wpr);
release_pack:
    release_firmware(pack);
    return error;
}

static int same_owner_after_signed(struct gp104_same_owner *s, struct nv_rs_pci *pci)
{
    struct pci_dev *pdev = s->io.pdev;
    int error, pci_error;
    unsigned int mode = gp104_same_owner_pmu_preflight;

    if (gp104_same_owner_pmu_preserve_acr)
        mode = 4;
    else if (gp104_same_owner_pmu_prepare_fbq)
        mode = 3;
    else if (gp104_same_owner_pmu_bind)
        mode = 2;

    error = pci_snapshot(pdev, true);
    s->last_post.pci_quiet = !error;
    if (error)
        return error;

    s->checkpoint = GP104_PRIVATE_ACR_HELD;
    if (!mode && !gp104_same_owner_fecs_probe)
        return -EOPNOTSUPP;
    if (mode == 4)
        s->checkpoint = GP104_PRIVATE_PMU_PRESERVE;
    else if (mode == 3)
        s->checkpoint = GP104_PRIVATE_PMU_FBQ_PREPARE;
    else if (mode == 2)
        s->checkpoint = GP104_PRIVATE_PMU_BIND;
    else
        s->checkpoint = mode ? GP104_PRIVATE_PMU_PREFLIGHT : GP104_PRIVATE_FECS_REJECTED;
    error = nv_rs_gp104_probe_confirm_post_after_acr(&s->owner, pci);
    if (!error)
        error = nv_rs_gpu_owner_probe_gp104_fecs(s->private_gpu, pci, s->acr_hold, mode);
    pci_error = pci_snapshot(pdev, true);
    s->last_post.pci_quiet = !pci_error;
    if (error)
        return error;
    if (pci_error)
        return pci_error;
    if (mode == 4)
        s->checkpoint = GP104_PRIVATE_PMU_PRESERVED;
    else if (mode == 3)
        s->checkpoint = GP104_PRIVATE_PMU_FBQ_PREPARED;
    else if (mode == 2)
        s->checkpoint = GP104_PRIVATE_PMU_BOUND;
    else if (!mode)
        s->checkpoint = GP104_PRIVATE_FECS_REPLIED;
    return -EOPNOTSUPP;
}

int nv_rs_gp104_same_owner_probe(struct pci_dev *pdev)
{
    struct gp104_same_owner *s = &same_owner;
    struct nv_rs_pci *pci;
    int error;

    if (s->owner.phase != NV_RS_GP104_PROBE_EMPTY)
        return -EBUSY;
    error = nv_rs_gp104_same_owner_target(pdev);
    if (error)
        return error;
    error = pci_snapshot(pdev, false);
    if (error)
        goto refuse;
    s->rom = kvmalloc(GP104_ROM_SIZE, GFP_KERNEL);
    if (!s->rom) {
        error = -ENOMEM;
        goto refuse;
    }

    /* Pin D0 without a resume or reset. The probe already serializes removal
     * and no GPU or RM client can reach this mapping.
     */
    pm_runtime_get_noresume(&pdev->dev);
    error = nv_rs_pci_open_gp104_probe(pdev, &pci);
    if (error)
        goto put_power;
    error = nv_rs_gp104_probe_hold(&s->owner, pci, &same_owner_ops, s, true);
    if (error) {
        nv_rs_pci_mark_removed(pci);
        nv_rs_pci_put(pci);
        goto put_power;
    }

    __module_get(THIS_MODULE);
    s->io.pdev = pdev;
    s->io.lease = pci;
    pci_set_drvdata(pdev, s);
    error = nv_rs_gp104_probe_devinit(&s->owner);
    if (!error) {
        error = nv_rs_gp104_probe_confirm_post(&s->owner, pci);
        if (!error) {
            s->checkpoint = GP104_PRIVATE_OWNER;
            error = same_owner_prepare_gpu(s, pdev, pci);
            if (!error) {
                s->checkpoint = GP104_SCRATCH_UNREGISTERED;
                error = -EOPNOTSUPP;
                if (nv_rs_gp104_scratch_preflight_mb()) {
                    s->checkpoint = GP104_PRIVATE_SCRATCH_REJECTED;
                    error = nv_rs_gpu_owner_reserve_gp104(s->private_gpu, pci, s->last_post.cstatus);
                    if (!error) {
                        s->checkpoint = GP104_PRIVATE_SCRATCH_RESERVED;
                        error = -EOPNOTSUPP;
                        if (gp104_same_owner_signed_acr) {
                            s->checkpoint = GP104_PRIVATE_ACR_REJECTED;
                            error = same_owner_signed_acr(s, pci);
                            if (!error) {
                                error = same_owner_after_signed(s, pci);
                            }
                        }
                    }
                }
            }
        }
    }
    dev_info(&pdev->dev,
             "same-owner DEVINIT stage=%u rc=%d owner=%u phase=%u consumed=%u "
             "core_error=%u io=%d last_write=%06x fb=%08x "
             "sample=%u pci_quiet=%u post=%08x cstatus=%08x mailbox=%08x private_generation=%llu acr=%s runtime=blocked\n",
             s->checkpoint, error, s->owner.phase, s->io.phase, s->io.consumed,
             s->outcome.error, s->io.transport_error, s->io.last_write_reg,
             s->outcome.fb_raw, s->post_sampled, s->last_post.pci_quiet,
             s->last_post.post, s->last_post.cstatus, s->devinit_mailbox,
             (unsigned long long)s->generation,
             (s->checkpoint == GP104_PRIVATE_ACR_HELD ||
              s->checkpoint == GP104_PRIVATE_FECS_REPLIED ||
              s->checkpoint == GP104_PRIVATE_PMU_PREFLIGHT ||
              s->checkpoint == GP104_PRIVATE_PMU_BOUND ||
              s->checkpoint == GP104_PRIVATE_PMU_FBQ_PREPARED ||
              s->checkpoint == GP104_PRIVATE_PMU_PRESERVED) ? "wpr-held" :
             (s->checkpoint == GP104_PRIVATE_PMU_BIND ||
              s->checkpoint == GP104_PRIVATE_PMU_FBQ_PREPARE ||
              s->checkpoint == GP104_PRIVATE_PMU_PRESERVE) ? "retained" :
             s->checkpoint == GP104_PRIVATE_FECS_REJECTED ? "retained" :
             s->checkpoint == GP104_PRIVATE_ACR_REJECTED ?
             (s->acr_hold ? "retained-error" : "not-started") :
             s->checkpoint == GP104_PRIVATE_SCRATCH_RESERVED ? "scratch-private" :
             (s->checkpoint == GP104_SCRATCH_UNREGISTERED ||
              s->checkpoint == GP104_PRIVATE_SCRATCH_REJECTED) ?
             "scratch-unregistered" : "not-attempted");
    kvfree(s->rom);
    s->rom = NULL;
    /* Returning a probe error here would release PCI core ownership. */
    return 0;

put_power:
    pm_runtime_put_noidle(&pdev->dev);
    kvfree(s->rom);
    s->rom = NULL;
refuse:
    dev_err(&pdev->dev, "same-owner DEVINIT stage=%u rc=%d runtime=blocked\n",
            GP104_PRE_LEASE, error);
    return error;
}

bool nv_rs_gp104_same_owner_retained(void)
{
    return READ_ONCE(same_owner.owner.pci) != NULL;
}

void nv_rs_gp104_same_owner_pci_lost(struct pci_dev *pdev)
{
    struct gp104_same_owner *s = pci_get_drvdata(pdev);

    if (!s)
        return;
    nv_rs_pci_mark_removed(s->owner.pci);
    dev_err(&pdev->dev, "same-owner DEVINIT stage=%u rc=%d lease=retained runtime=blocked\n",
            GP104_PCI_LOST, -ENODEV);
}

void nv_rs_gp104_same_owner_remove(struct pci_dev *pdev)
{
    struct gp104_same_owner *s = pci_get_drvdata(pdev);

    nv_rs_gp104_same_owner_pci_lost(pdev);
    pci_set_drvdata(pdev, NULL);
    if (s && s->private_gpu) {
        nv_rs_gpu_owner_remove(s->private_gpu);
        s->private_gpu = NULL;
    }
}

static ssize_t gp104_cold_devinit_store(struct device *dev,
                                      struct device_attribute *attr,
                                      const char *buf, size_t count)
{
    struct pci_dev *pdev = to_pci_dev(dev);
    struct gp104_cold_outcome outcome = {};
    struct gp104_cold ctx = { .pdev = pdev };
    ssize_t result;
    u8 *rom;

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

    ctx.bar0 = pci_get_drvdata(pdev);
    if (!ctx.bar0 || atomic_read(&epoch_consumed)) {
        result = -EBUSY;
        goto out_unlock;
    }
    result = pci_snapshot(pdev, true);
    if (result)
        goto out_unlock;

    rom = kvmalloc(GP104_ROM_SIZE, GFP_KERNEL);
    if (!rom) {
        result = -ENOMEM;
        goto out_unlock;
    }

    result = read_board_rom(&ctx, rom);
    if (result)
        goto out_free;

    nv_rs_gp104_cold_execute(&ctx, rom, GP104_ROM_SIZE, ctx.run, &outcome);
    dev_info(dev,
             "cold DEVINIT %s: error=%u io=%d consumed=%u phase=%u last_read=%06x:%08x last_write=%06x fb=%08x\n",
             ctx.run ? "run" : "inspect", outcome.error, ctx.transport_error,
             ctx.consumed, ctx.phase, ctx.last_read_reg, ctx.last_read_value,
             ctx.last_write_reg, outcome.fb_raw);
    if (ctx.consumed && !pci_snapshot(pdev, true))
        dev_info(dev, "cold DEVINIT after: boot0=%08x post=%08x mailbox=%08x pfb=%08x\n",
                 readl(ctx.bar0), readl(ctx.bar0 + GP104_POST),
                 readl(ctx.bar0 + GP104_MAILBOX), readl(ctx.bar0 + GP104_PFB));

    if (ctx.transport_error)
        result = ctx.transport_error;
    else if (outcome.error == 6)
        result = -ETIMEDOUT;
    else if (outcome.error)
        result = -EIO;
    else if (ctx.run && outcome.fb_raw != GP104_POSTED_FB) {
        dev_err(dev, "cold DEVINIT: unexpected posted PFB %08x (expected %08x)\n",
                outcome.fb_raw, GP104_POSTED_FB);
        result = -EIO;
    } else
        result = count;
out_free:
    kvfree(rom);
out_unlock:
    device_unlock(dev);
out_put:
    module_put(THIS_MODULE);
    return result;
}
static DEVICE_ATTR_WO(gp104_cold_devinit);

static int gp104_cold_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
    void __iomem *bar0;
    int error;

    if (!target_matches(pdev) || atomic_read(&epoch_consumed))
        return -ENODEV;
    if (!(pci_resource_flags(pdev, 0) & IORESOURCE_MEM) ||
        pci_resource_len(pdev, 0) < GP104_PROM + GP104_ROM_SIZE)
        return -ENXIO;

    error = pci_enable_device_mem(pdev);
    if (error)
        return error;
    error = pci_snapshot(pdev, true);
    if (error)
        goto disable;
    error = pci_request_selected_regions_exclusive(pdev, BIT(0), GP104_DRIVER);
    if (error)
        goto disable;
    bar0 = pci_iomap_range(pdev, 0, 0, GP104_PROM + GP104_ROM_SIZE);
    if (!bar0) {
        error = -ENOMEM;
        goto release;
    }

    pm_runtime_get_noresume(&pdev->dev);
    pci_set_drvdata(pdev, bar0);
    error = device_create_file(&pdev->dev, &dev_attr_gp104_cold_devinit);
    if (!error)
        return 0;

    pci_set_drvdata(pdev, NULL);
    pm_runtime_put_noidle(&pdev->dev);
    pci_iounmap(pdev, bar0);
release:
    pci_release_selected_regions(pdev, BIT(0));
disable:
    pci_disable_device(pdev);
    return error;
}

static void gp104_cold_remove(struct pci_dev *pdev)
{
    void __iomem *bar0 = pci_get_drvdata(pdev);

    device_remove_file(&pdev->dev, &dev_attr_gp104_cold_devinit);
    pci_set_drvdata(pdev, NULL);
    pci_iounmap(pdev, bar0);
    pci_release_selected_regions(pdev, BIT(0));
    pci_disable_device(pdev);
    pm_runtime_put_noidle(&pdev->dev);
}

#ifdef CONFIG_PM_SLEEP
static int gp104_cold_suspend(struct device *dev)
{
    return -EBUSY;
}

static const struct dev_pm_ops gp104_cold_pm = {
    .suspend = gp104_cold_suspend,
    .freeze = gp104_cold_suspend,
    .poweroff = gp104_cold_suspend,
};
#endif

static const struct pci_device_id gp104_cold_ids[] = {
    { PCI_DEVICE_SUB(0x10de, 0x1b87, 0x10de, 0x1237) },
    {}
};

static struct pci_driver gp104_cold_driver = {
    .name = GP104_DRIVER,
    .id_table = gp104_cold_ids,
    .probe = gp104_cold_probe,
    .remove = gp104_cold_remove,
    .driver = {
        .suppress_bind_attrs = true,
#ifdef CONFIG_PM_SLEEP
        .pm = &gp104_cold_pm,
#endif
    },
};

bool nv_rs_gp104_same_owner_options_valid(void)
{
    if (gp104_same_owner_pmu_preserve_acr &&
        (!gp104_same_owner_signed_acr || gp104_same_owner_fecs_probe ||
         gp104_same_owner_pmu_preflight || gp104_same_owner_pmu_bind ||
         gp104_same_owner_pmu_prepare_fbq))
        return false;
    if (gp104_same_owner_pmu_prepare_fbq &&
        (!gp104_same_owner_signed_acr || gp104_same_owner_fecs_probe ||
         gp104_same_owner_pmu_preflight || gp104_same_owner_pmu_bind))
        return false;
    if (gp104_same_owner_pmu_bind &&
        (!gp104_same_owner_signed_acr || gp104_same_owner_fecs_probe ||
         gp104_same_owner_pmu_preflight))
        return false;
    if ((gp104_same_owner_fecs_probe || gp104_same_owner_pmu_preflight) &&
        !gp104_same_owner_signed_acr)
        return false;
    if (gp104_same_owner_fecs_probe && gp104_same_owner_pmu_preflight)
        return false;
    if (gp104_same_owner_signed_acr &&
        (!nv_rs_gp104_same_owner_enabled() || !nv_rs_gp104_scratch_preflight_mb()))
        return false;
    return true;
}

bool nv_rs_gp104_cold_enabled(void)
{
    return gp104_vfio_target[0] != '\0';
}

int nv_rs_gp104_cold_register(void)
{
    struct pci_dev *pdev;
    int error;

#ifdef CONFIG_X86
    if (!boot_cpu_has(X86_FEATURE_HYPERVISOR))
        return -EOPNOTSUPP;
#else
    return -EOPNOTSUPP;
#endif
    if (strcmp(gp104_vfio_target, GP104_VFIO_BDF))
        return -EINVAL;

    pdev = pci_get_domain_bus_and_slot(0, 3, PCI_DEVFN(0, 0));
    if (!pdev)
        return -ENODEV;
    if (!target_matches(pdev)) {
        error = -ENODEV;
        goto put;
    }

    error = pci_register_driver(&gp104_cold_driver);
    if (error)
        goto put;
    /* Registering the driver alone succeeds even if probe rejected the
     * board or some other driver owns it.
     */
    device_lock(&pdev->dev);
    error = pdev->driver == &gp104_cold_driver ? 0 : -ENODEV;
    device_unlock(&pdev->dev);
    if (error)
        pci_unregister_driver(&gp104_cold_driver);
put:
    pci_dev_put(pdev);
    return error;
}

void nv_rs_gp104_cold_unregister(void)
{
    pci_unregister_driver(&gp104_cold_driver);
}
