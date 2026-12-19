// SPDX-License-Identifier: MIT
/*
 * Native Linux /sys/class/hwmon interface for nvidia_rs.ko.
 *
 * Exposes standard lm-sensors / btop / nvtop / Prometheus node_exporter channels:
 *   - temp1_input (millidegrees C), temp1_max (slowdown mC), temp1_crit (shutdown mC)
 *   - temp2_input / temp2_label ("hotspot", GPU hotspot millidegrees C when present)
 *   - temp3_input / temp3_label ("mem", VRAM junction millidegrees C when present)
 *   - power1_average (microwatts), power1_cap (active TGP limit microwatts)
 *   - in0_input (millivolts)
 *   - opt-in (`hwmon_12vhpwr_pins=1|2`): curr1..6 (mA, labels, 9500 mA crit on
 *     12V-2x6 monitors) and in1..6 (mV, labels) from allowlisted 12V-2x6 I2C
 *     monitors (via GSP-RM NV40_I2C) or PMGR multi-rail channels
 * plus live GPU clock, utilization, and P-state sysfs attributes:
 *   - gpc_clock_mhz, mem_clock_mhz, gpu_util_pct, mem_util_pct, pstate
 *
 * On GA10x+ GSP-RM GPUs (or devices registered with a custom poll callback via
 * nv_rs_hwmon_register_dev_poll), reading any sensor transparently refreshes
 * telemetry (rate-limited by `hwmon_poll_ms`, default 500 ms, 0 = passive NVML
 * mirror only), making /sys/class/hwmon standalone without requiring a daemon.
 */
#include <linux/atomic.h>
#include <linux/build_bug.h>
#include <linux/device.h>
#include <linux/hwmon.h>
#include <linux/hwmon-sysfs.h>
#include <linux/jiffies.h>
#include <linux/limits.h>
#include <linux/minmax.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/printk.h>
#include <linux/spinlock.h>
#include <linux/sysfs.h>
#include "hwmon_adapter.h"
#include "nv_rs_wq.h"

#define NV_RS_HWMON_MAX_GPUS 32
#define NV_RS_HWMON_POLL_MAX_MS 60000u
/* Served-age bounds. Both are below the 2.5 s acquisition window the
 * owner's thermal controller accepts (its stale threshold), so a
 * successful hwmon read can satisfy the controller's freshness
 * contract. The bounds are never extended to bridge a long polling
 * interval: a configured hwmon_poll_ms above the active bound
 * legitimately returns -ENODATA between eligible acquisitions rather
 * than serving stale data. */
#define NV_RS_HWMON_MIRROR_MAX_AGE_MS 2000u
#define NV_RS_HWMON_ACTIVE_MAX_AGE_MS 2000u
/* Cap lightweight coherent-RAM RUSD observation cooldown below the 2 s served-age
 * bound so larger hwmon_poll_ms settings (e.g. >= 2000 ms) can still observe two
 * producer snapshots within 2 s and publish healthy live telemetry without extending
 * the served-age bound. */
#define NV_RS_HWMON_RUSD_OBS_MAX_MS 500u
#define NV_RS_HWMON_PIN_MAX_AGE_MS  2000u
#define NV_RS_HWMON_LIVE_MASK                                             \
    (NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_TEMP_HOTSPOT |            \
     NV_RS_HWMON_VALID_TEMP_MEM | NV_RS_HWMON_VALID_POWER |               \
     NV_RS_HWMON_VALID_VOLT | NV_RS_HWMON_VALID_GPC_CLK |                 \
     NV_RS_HWMON_VALID_MEM_CLK | NV_RS_HWMON_VALID_GPU_UTIL |             \
     NV_RS_HWMON_VALID_MEM_UTIL | NV_RS_HWMON_VALID_PSTATE |              \
     NV_RS_HWMON_VALID_PIN_TELEMETRY)

enum nv_rs_hwmon_live_channel {
    NV_RS_HWMON_LIVE_TEMP = 0,
    NV_RS_HWMON_LIVE_TEMP_HOTSPOT,
    NV_RS_HWMON_LIVE_TEMP_MEM,
    NV_RS_HWMON_LIVE_POWER,
    NV_RS_HWMON_LIVE_VOLT,
    NV_RS_HWMON_LIVE_GPC_CLK,
    NV_RS_HWMON_LIVE_MEM_CLK,
    NV_RS_HWMON_LIVE_GPU_UTIL,
    NV_RS_HWMON_LIVE_MEM_UTIL,
    NV_RS_HWMON_LIVE_PSTATE,
    NV_RS_HWMON_LIVE_PIN_TELEMETRY,
    NV_RS_HWMON_LIVE_COUNT,
};

static const u32 nv_rs_hwmon_live_bits[NV_RS_HWMON_LIVE_COUNT] = {
    NV_RS_HWMON_VALID_TEMP,          NV_RS_HWMON_VALID_TEMP_HOTSPOT,
    NV_RS_HWMON_VALID_TEMP_MEM,      NV_RS_HWMON_VALID_POWER,
    NV_RS_HWMON_VALID_VOLT,          NV_RS_HWMON_VALID_GPC_CLK,
    NV_RS_HWMON_VALID_MEM_CLK,       NV_RS_HWMON_VALID_GPU_UTIL,
    NV_RS_HWMON_VALID_MEM_UTIL,      NV_RS_HWMON_VALID_PSTATE,
    NV_RS_HWMON_VALID_PIN_TELEMETRY,
};

static_assert(sizeof(struct nv_rs_hwmon_sample) == 120,
              "nv_rs_hwmon_sample ABI mismatch with Rust HwmonSample");
static_assert(NV_RS_HWMON_LIVE_COUNT == 11,
              "NV_RS_HWMON_LIVE_COUNT ABI mismatch with Rust RUSD_LIVE_STAMP_COUNT");

/*
 * CONFIG_HWMON is optional: Debian's cloud-amd64 kernel ships with it unset, and
 * hwmon_device_register_with_info()/hwmon_device_unregister() are then not built
 * at all, so modpost fails on the module. The telemetry plumbing below is a
 * convenience view over RM data that already exists -- compile it out and let the
 * Rust side mirror telemetry into nothing rather than refusing to build.
 */
#if IS_ENABLED(CONFIG_HWMON)

static unsigned int hwmon_poll_ms = 500;

static unsigned int hwmon_12vhpwr_pins;
static int nv_rs_hwmon_12vhpwr_pins_set(const char *val, const struct kernel_param *kp)
{
    unsigned int parsed = 0;
    int rc = kstrtouint(val, 0, &parsed);

    if (rc)
        return rc;
    if (parsed > 2u)
        return -EINVAL;
    *(unsigned int *)kp->arg = parsed;
    return 0;
}
static const struct kernel_param_ops nv_rs_hwmon_12vhpwr_pins_ops = {
    .set = nv_rs_hwmon_12vhpwr_pins_set,
    .get = param_get_uint,
};
module_param_cb(hwmon_12vhpwr_pins, &nv_rs_hwmon_12vhpwr_pins_ops, &hwmon_12vhpwr_pins, 0444);
MODULE_PARM_DESC(hwmon_12vhpwr_pins,
                 "Opt-in hwmon curr1..6 and in1..6 per-pin/multi-rail telemetry (0=off default, 1=allowlisted 12V-2x6 monitors via GSP-RM I2C + PMGR multi-rail, 2=force-probe I2C 0x2b + PMGR multi-rail)");

u32 nv_rs_hwmon_12vhpwr_pins(void)
{
    unsigned int mode = READ_ONCE(hwmon_12vhpwr_pins);
    return mode <= 2u ? (u32)mode : 0u;
}

u32 nv_rs_hwmon_poll_ms(void)
{
    return (u32)READ_ONCE(hwmon_poll_ms);
}

extern void nv_rs_rmapi_node_lock(void);
extern int nv_rs_rmapi_node_trylock(void);
extern void nv_rs_rmapi_node_unlock(void);
extern int nv_rs_ga10x_hwmon_poll(u32 gpu_id, struct nv_rs_hwmon_sample *out);
extern int nv_rs_ga10x_hwmon_poll_volt(u32 gpu_id, u32 *volt_mv_out);
extern int nv_rs_ga10x_hwmon_retry_limits(u32 gpu_id);
extern int nv_rs_ga10x_hwmon_disarm_rusd(u32 gpu_id);
extern int nv_rs_hwmon_read_rusd_620(const void *kaddr, u32 len,
                                     struct nv_rs_hwmon_sample *out,
                                     u64 *stamps_out,
                                     u8 *power_src_out,
                                     u64 *power_cap_ts_out);

struct nv_rs_hwmon_slot {
    bool in_use;
    bool registering;
    bool removing;
    u32 gpu_id;
    struct device *dev;
    struct device *hwmon_dev;
    nv_rs_hwmon_poll_fn poll_fn;
    void *poll_cookie;
    /* DMA-coherent 620-layout RUSD kernel mapping for lock-free telemetry reads.
     * Serialized by leaf mutex rusd_lock (lock order: poll_lock -> rusd_lock ->
     * sample_lock, and rmapi_node_lock -> rusd_lock -> sample_lock) so
     * nv_rs_hwmon_detach_rusd() always drains any in-flight reader before
     * returning, in addition to pci_remove() ordering. */
    const void *rusd_kaddr;
    u32 rusd_len;
    u64 rusd_gen;
    /* True once GMCAPI firmware (615/620/621) links RUSD on this GPU so
     * unattached in0_input reads use nonblocking lazy RUSD arming instead of
     * the legacy 580 blocking refresh path. */
    bool is_gmc;
    /* Live temp1 channel label (see nv_rs_hwmon_label): static string
     * literal, never freed. */
    const char *label;
    struct mutex poll_lock;
    /* Leaf mutex protecting active RUSD buffer dereferences and observation work
     * scheduling against detach/unregister (lock order: poll_lock -> rusd_lock ->
     * sample_lock, rmapi_node_lock -> rusd_lock -> sample_lock). */
    struct mutex rusd_lock;
    /* Periodic coherent-RAM RUSD observer (zero GSP RPC, never takes poll_lock
     * or rmapi_node_lock) so monitors sampling every >= 2 s still get fresh
     * readings within the 2 s served-age bound without extending that bound. */
    struct delayed_work rusd_obs_work;
    /* Serializes on-demand GMC voltage and pending-limit trylock RPCs separately
     * from poll_lock so non-voltage RUSD reads never wait on an in-flight RPC. */
    struct mutex volt_lock;
    spinlock_t sample_lock;
    u64 mirror_seq;
    bool has_poll;
    bool attempted;
    unsigned long last_poll_jiffies;
    bool volt_attempted;
    unsigned long last_volt_poll_jiffies;
    bool limits_settled;
    bool limits_attempted;
    unsigned long last_limits_poll_jiffies;
    unsigned long live_stamps[NV_RS_HWMON_LIVE_COUNT];
    u64 rusd_live_ts[NV_RS_HWMON_LIVE_COUNT];
    unsigned long rusd_obs_jiffies[NV_RS_HWMON_LIVE_COUNT];
    bool rusd_obs_valid[NV_RS_HWMON_LIVE_COUNT];
    u8 rusd_power_src;
    bool power_cap_from_rusd;
    u64 rusd_power_cap_ts;
    bool rusd_power_cap_ts_valid;
    u64 power_cap_pub_seq;
    u64 pub_seq[NV_RS_HWMON_LIVE_COUNT];
    atomic_t valid_mask;
    atomic_t temp_mc;
    atomic_t temp_hotspot_mc;
    atomic_t temp_mem_mc;
    atomic_t temp_max_mc;
    atomic_t temp_crit_mc;
    atomic64_t power_uw;
    atomic64_t power_cap_uw;
    atomic_t volt_mv;
    atomic_t gpc_mhz;
    atomic_t mem_mhz;
    atomic_t gpu_util_pct;
    atomic_t mem_util_pct;
    atomic_t pstate;
    /* Protected by sample_lock. */
    u8 pin_valid_mask;
    u8 pin_source;
    u8 pin_guard_flags;
    unsigned long pin_stamps[NV_RS_HWMON_PIN_COUNT];
    u32 curr_pin_ma[NV_RS_HWMON_PIN_COUNT];
    u32 in_pin_mv[NV_RS_HWMON_PIN_COUNT];
};

static DEFINE_MUTEX(nv_rs_hwmon_lock);
static struct nv_rs_hwmon_slot nv_rs_hwmon_slots[NV_RS_HWMON_MAX_GPUS];
static DEFINE_SPINLOCK(nv_rs_hwmon_slotless_lock);
static u32 nv_rs_hwmon_slotless_gmc_gpus[NV_RS_HWMON_MAX_GPUS];
static bool nv_rs_hwmon_slotless_gmc_used[NV_RS_HWMON_MAX_GPUS];

/* Track GMC GPUs that have no registered hwmon slot (e.g. failed hwmon_register
 * or link-before-register) so hwmon_poll_ms=0 still disarms firmware POLL_HWMON. */
static void nv_rs_hwmon_slotless_gmc_set(u32 gpu_id, bool present)
{
    unsigned long flags;
    int free_idx = -1;
    int i;

    spin_lock_irqsave(&nv_rs_hwmon_slotless_lock, flags);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        if (nv_rs_hwmon_slotless_gmc_used[i]) {
            if (nv_rs_hwmon_slotless_gmc_gpus[i] == gpu_id) {
                if (!present) {
                    nv_rs_hwmon_slotless_gmc_used[i] = false;
                    nv_rs_hwmon_slotless_gmc_gpus[i] = 0;
                }
                spin_unlock_irqrestore(&nv_rs_hwmon_slotless_lock, flags);
                return;
            }
        } else if (free_idx < 0) {
            free_idx = i;
        }
    }
    if (present && free_idx >= 0) {
        nv_rs_hwmon_slotless_gmc_gpus[free_idx] = gpu_id;
        nv_rs_hwmon_slotless_gmc_used[free_idx] = true;
    }
    spin_unlock_irqrestore(&nv_rs_hwmon_slotless_lock, flags);
}

static bool nv_rs_hwmon_slotless_gmc_take(u32 gpu_id)
{
    unsigned long flags;
    bool found = false;
    int i;

    spin_lock_irqsave(&nv_rs_hwmon_slotless_lock, flags);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        if (nv_rs_hwmon_slotless_gmc_used[i] &&
            nv_rs_hwmon_slotless_gmc_gpus[i] == gpu_id) {
            nv_rs_hwmon_slotless_gmc_used[i] = false;
            nv_rs_hwmon_slotless_gmc_gpus[i] = 0;
            found = true;
            break;
        }
    }
    spin_unlock_irqrestore(&nv_rs_hwmon_slotless_lock, flags);
    return found;
}

static u32 nv_rs_hwmon_gpu_id(struct pci_dev *pdev)
{
    return (((u32)pci_domain_nr(pdev->bus) & 0xffffu) << 16) |
           ((u32)pdev->bus->number << 8) |
           (u32)PCI_SLOT(pdev->devfn);
}

/* Board-specific live-TSENSE temp1_label. The owner's thermal controller
 * identity-checks the Tesla P100 PCIe 16 GB (PH400, 0x10de:0x15f8) against
 * "PH400 live TSENSE", so that exact label is published only for that board;
 * every other board gets the honest generic label. The label is a static
 * literal: no allocation, no lifetime. No kernel-version guard is needed:
 * struct hwmon_ops.read_string and HWMON_T_LABEL predate the supported
 * kernel floor (present in v5.4, support starts at 5.15). */
#if IS_ENABLED(CONFIG_HWMON)
static const char *nv_rs_hwmon_label_for(u16 vendor, u16 device)
{
    if (vendor == PCI_VENDOR_ID_NVIDIA && device == 0x15f8)
        return "PH400 live TSENSE";
    return "nvdriver live TSENSE";
}

static const char *nv_rs_hwmon_label(struct device *dev)
{
    if (dev_is_pci(dev))
        return nv_rs_hwmon_label_for(to_pci_dev(dev)->vendor,
                                     to_pci_dev(dev)->device);
    return "nvdriver live TSENSE";
}
#endif /* CONFIG_HWMON */

static struct nv_rs_hwmon_slot *nv_rs_hwmon_find_slot_locked(u32 gpu_id)
{
    int i;

    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];
        if (slot->in_use && !READ_ONCE(slot->removing) && slot->gpu_id == gpu_id)
            return slot;
    }
    return NULL;
}

static struct nv_rs_hwmon_slot *nv_rs_hwmon_find_slot(u32 gpu_id)
{
    int i;

    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];
        if (READ_ONCE(slot->in_use)) {
            smp_rmb();
            if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id)
                return slot;
        }
    }
    return NULL;
}

static bool nv_rs_hwmon_has_rusd(const struct nv_rs_hwmon_slot *slot)
{
    return slot && !slot->poll_fn && READ_ONCE(slot->rusd_kaddr) != NULL;
}

/* Channels not populated by the 615/620 RUSD shared buffer keep their own
 * passive mirror / trylock-RPC freshness across RUSD reads. */
static bool nv_rs_hwmon_channel_is_rusd(int idx)
{
    return idx != NV_RS_HWMON_LIVE_TEMP_HOTSPOT &&
           idx != NV_RS_HWMON_LIVE_TEMP_MEM &&
           idx != NV_RS_HWMON_LIVE_VOLT &&
           idx != NV_RS_HWMON_LIVE_PIN_TELEMETRY;
}

static void nv_rs_hwmon_apply_sample(struct nv_rs_hwmon_slot *slot,
                                     const struct nv_rs_hwmon_sample *s)
{
    u32 m = s->valid_mask;

    if (!m)
        return;
    if (m & NV_RS_HWMON_VALID_TEMP)
        atomic_set(&slot->temp_mc, s->temp_mc);
    if (m & NV_RS_HWMON_VALID_TEMP_HOTSPOT)
        atomic_set(&slot->temp_hotspot_mc, s->temp_hotspot_mc);
    if (m & NV_RS_HWMON_VALID_TEMP_MEM)
        atomic_set(&slot->temp_mem_mc, s->temp_mem_mc);
    if (m & NV_RS_HWMON_VALID_TEMP_MAX)
        atomic_set(&slot->temp_max_mc, s->temp_max_mc);
    if (m & NV_RS_HWMON_VALID_TEMP_CRIT)
        atomic_set(&slot->temp_crit_mc, s->temp_crit_mc);
    if (m & NV_RS_HWMON_VALID_POWER)
        atomic64_set(&slot->power_uw, (s64)s->power_uw);
    if (m & NV_RS_HWMON_VALID_POWER_CAP)
        atomic64_set(&slot->power_cap_uw, (s64)s->power_cap_uw);
    if (m & NV_RS_HWMON_VALID_VOLT)
        atomic_set(&slot->volt_mv, (int)s->volt_mv);
    if (m & NV_RS_HWMON_VALID_GPC_CLK)
        atomic_set(&slot->gpc_mhz, (int)s->gpc_mhz);
    if (m & NV_RS_HWMON_VALID_MEM_CLK)
        atomic_set(&slot->mem_mhz, (int)s->mem_mhz);
    if (m & NV_RS_HWMON_VALID_GPU_UTIL)
        atomic_set(&slot->gpu_util_pct, (int)s->gpu_util_pct);
    if (m & NV_RS_HWMON_VALID_MEM_UTIL)
        atomic_set(&slot->mem_util_pct, (int)s->mem_util_pct);
    if (m & NV_RS_HWMON_VALID_PSTATE)
        atomic_set(&slot->pstate, (int)s->pstate);
    atomic_or((int)(m & ~NV_RS_HWMON_VALID_PIN_TELEMETRY), &slot->valid_mask);
}

static bool nv_rs_hwmon_pin_age_fresh(unsigned long stamp);

static void nv_rs_hwmon_apply_pin_sample(struct nv_rs_hwmon_slot *slot,
                                         const struct nv_rs_hwmon_sample *s,
                                         unsigned long pin_stamp,
                                         bool replace_all)
{
    u8 incoming = s->pin_valid_mask & 0x3fu;
    unsigned int p;

    if (!incoming)
        return;
    if (replace_all) {
        slot->pin_valid_mask = incoming;
        for (p = 0; p < NV_RS_HWMON_PIN_COUNT; p++) {
            if (incoming & (1u << p)) {
                slot->curr_pin_ma[p] = s->curr_pin_ma[p];
                slot->in_pin_mv[p] = s->in_pin_mv[p];
                slot->pin_stamps[p] = pin_stamp;
            } else {
                slot->curr_pin_ma[p] = 0;
                slot->in_pin_mv[p] = 0;
            }
        }
    } else {
        for (p = 0; p < NV_RS_HWMON_PIN_COUNT; p++) {
            if (incoming & (1u << p)) {
                slot->curr_pin_ma[p] = s->curr_pin_ma[p];
                slot->in_pin_mv[p] = s->in_pin_mv[p];
                slot->pin_stamps[p] = pin_stamp;
                slot->pin_valid_mask |= (u8)(1u << p);
            } else if ((slot->pin_valid_mask & (1u << p)) &&
                       !nv_rs_hwmon_pin_age_fresh(slot->pin_stamps[p])) {
                slot->pin_valid_mask &= (u8)~(1u << p);
            }
        }
    }
    slot->pin_source = s->pin_source;
    slot->pin_guard_flags = s->pin_guard_flags;
    atomic_or(NV_RS_HWMON_VALID_PIN_TELEMETRY, &slot->valid_mask);
}

static void nv_rs_hwmon_warn_pin_guard(u32 gpu_id, const struct nv_rs_hwmon_sample *s)
{
    u32 max_ma = 0;
    u32 min_ma = UINT_MAX;
    unsigned int p;
    u8 mask;

    if (!(s->valid_mask & NV_RS_HWMON_VALID_PIN_TELEMETRY) ||
        s->pin_source != NV_RS_HWMON_PIN_SRC_12VHPWR ||
        s->pin_guard_flags == 0)
        return;
    mask = s->pin_valid_mask & 0x3fu;
    if (!mask)
        return;
    for (p = 0; p < NV_RS_HWMON_PIN_COUNT; p++) {
        if (mask & (1u << p)) {
            if (s->curr_pin_ma[p] > max_ma)
                max_ma = s->curr_pin_ma[p];
            if (s->curr_pin_ma[p] < min_ma)
                min_ma = s->curr_pin_ma[p];
        }
    }
    pr_warn_ratelimited(
        "nvidia_rs: gpu 0x%08x 12VHPWR pin guard alert (flags=0x%x max=%u mA min=%u mA crit=%d mA)\n",
        gpu_id, (unsigned int)s->pin_guard_flags, max_ma,
        min_ma == UINT_MAX ? 0u : min_ma, NV_RS_HWMON_12VHPWR_CRIT_MA);
}

static unsigned long nv_rs_hwmon_live_ttl_jiffies(unsigned int poll_ms)
{
    unsigned long active_ms;

    if (poll_ms == 0)
        return msecs_to_jiffies(NV_RS_HWMON_MIRROR_MAX_AGE_MS);
    if (poll_ms > NV_RS_HWMON_POLL_MAX_MS)
        poll_ms = NV_RS_HWMON_POLL_MAX_MS;
    active_ms = 2u * poll_ms + 1000u;
    if (active_ms > NV_RS_HWMON_ACTIVE_MAX_AGE_MS)
        active_ms = NV_RS_HWMON_ACTIVE_MAX_AGE_MS;
    return msecs_to_jiffies(active_ms);
}

/* A live reading is only served while the last publication that
 * carried its channel is younger than the bounded served-age window.
 * The unsigned jiffies difference is wrap-safe over the full counter
 * width; on every supported target (x86_64, arm64) that is 64 bits
 * of jiffies, so an ancient stamp can never compare young. */
static bool nv_rs_hwmon_age_fresh(unsigned long stamp)
{
    unsigned long ttl = nv_rs_hwmon_live_ttl_jiffies(READ_ONCE(hwmon_poll_ms));

    return (unsigned long)(jiffies - stamp) < ttl;
}

/* Pin/rail telemetry enforces an independent 2-second TTL measured from the
 * sample's acquisition time (carried via pin_acq_age_ms), independent of
 * hwmon_poll_ms. */
static bool nv_rs_hwmon_pin_age_fresh(unsigned long stamp)
{
    return (unsigned long)(jiffies - stamp) < msecs_to_jiffies(NV_RS_HWMON_PIN_MAX_AGE_MS);
}

static bool nv_rs_hwmon_pin_stamp_for_sample(const struct nv_rs_hwmon_sample *sample,
                                             unsigned long now,
                                             unsigned long *out_stamp)
{
    if (sample->pin_acq_age_ms >= NV_RS_HWMON_PIN_MAX_AGE_MS)
        return false;
    *out_stamp = now - msecs_to_jiffies(sample->pin_acq_age_ms);
    return true;
}

/* Keep opt-in curr1..6 / in1..6 channel semantics immutable per GPU registration:
 * once bound to either dedicated 12VHPWR connector pins or PMGR rails, reject
 * samples from the other source so labels and readings can never disagree. */
static bool nv_rs_hwmon_pin_source_compatible(const struct nv_rs_hwmon_slot *slot,
                                              u8 pin_source)
{
    if (pin_source == NV_RS_HWMON_PIN_SRC_NONE)
        return false;
    return slot->pin_source == NV_RS_HWMON_PIN_SRC_NONE ||
           slot->pin_source == pin_source;
}

static unsigned long nv_rs_hwmon_refresh_ttl(const struct nv_rs_hwmon_slot *slot,
                                             unsigned int poll_ms)
{
    if (!slot->poll_fn && READ_ONCE(slot->rusd_kaddr) != NULL &&
        poll_ms > NV_RS_HWMON_RUSD_OBS_MAX_MS)
        poll_ms = NV_RS_HWMON_RUSD_OBS_MAX_MS;
    return msecs_to_jiffies(poll_ms);
}

/* Snapshot an attached RUSD coherent buffer under leaf mutex rusd_lock (never
 * takes poll_lock or rmapi_node_lock, so both sysfs readers and periodic
 * rusd_obs_work can invoke it cleanly and detach_rusd/unregister_dev can cancel
 * rusd_obs_work without any lock-order cycle). Returns true if an attached RUSD
 * mapping was present and handled, false if no RUSD mapping is attached. */
static bool nv_rs_hwmon_refresh_rusd(struct nv_rs_hwmon_slot *slot,
                                     bool respect_ttl,
                                     unsigned long rusd_ttl)
{
    struct nv_rs_hwmon_sample sample;
    u64 seq_before[NV_RS_HWMON_LIVE_COUNT];
    u64 cap_seq_before = 0;
    u64 rusd_ts[NV_RS_HWMON_LIVE_COUNT];
    unsigned long flags;
    unsigned long obs_start;
    unsigned long obs_end;
    unsigned long max_age;
    const void *rusd_kaddr = NULL;
    u32 rusd_len = 0;
    u64 rusd_gen = 0;
    u8 power_src = 0;
    u64 power_cap_ts = 0;
    int rc = -ENODEV;
    int i;

    memset(&sample, 0, sizeof(sample));
    /* Capture obs_start BEFORE locking/reading so the recorded observation
     * timestamp is conservatively <= any producer write observed after this read. */
    obs_start = jiffies;
    mutex_lock(&slot->rusd_lock);
    if (READ_ONCE(slot->removing)) {
        mutex_unlock(&slot->rusd_lock);
        return READ_ONCE(slot->rusd_kaddr) != NULL;
    }
    spin_lock_irqsave(&slot->sample_lock, flags);
    rusd_kaddr = slot->rusd_kaddr;
    rusd_len = slot->rusd_len;
    rusd_gen = slot->rusd_gen;
    if (rusd_kaddr) {
        for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++)
            seq_before[i] = slot->pub_seq[i];
        cap_seq_before = slot->power_cap_pub_seq;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);

    if (!rusd_kaddr) {
        mutex_unlock(&slot->rusd_lock);
        return false;
    }

    if (respect_ttl && READ_ONCE(slot->attempted) &&
        time_before(obs_start, READ_ONCE(slot->last_poll_jiffies) + rusd_ttl)) {
        if (!READ_ONCE(slot->removing) && READ_ONCE(hwmon_poll_ms) != 0)
            queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->rusd_obs_work,
                               msecs_to_jiffies(NV_RS_HWMON_RUSD_OBS_MAX_MS));
        mutex_unlock(&slot->rusd_lock);
        return true;
    }

    memset(rusd_ts, 0, sizeof(rusd_ts));
    rc = nv_rs_hwmon_read_rusd_620(rusd_kaddr, rusd_len, &sample, rusd_ts,
                                   &power_src, &power_cap_ts);
    obs_end = jiffies;
    max_age = msecs_to_jiffies(NV_RS_HWMON_ACTIVE_MAX_AGE_MS);

    if (READ_ONCE(slot->removing)) {
        if (rc != 0 && rc != -ENODEV) {
            spin_lock_irqsave(&slot->sample_lock, flags);
            for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++) {
                if (nv_rs_hwmon_channel_is_rusd(i)) {
                    atomic_andnot(nv_rs_hwmon_live_bits[i], &slot->valid_mask);
                    slot->rusd_live_ts[i] = 0;
                    slot->rusd_obs_valid[i] = false;
                }
            }
            slot->rusd_power_src = 0;
            if (slot->power_cap_from_rusd) {
                atomic_andnot(NV_RS_HWMON_VALID_POWER_CAP, &slot->valid_mask);
                slot->power_cap_from_rusd = false;
            }
            spin_unlock_irqrestore(&slot->sample_lock, flags);
        }
        mutex_unlock(&slot->rusd_lock);
        return true;
    }

    spin_lock_irqsave(&slot->sample_lock, flags);
    if (slot->rusd_gen == rusd_gen && slot->rusd_kaddr) {
        if (rc != -ENODEV) {
            for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++) {
                u32 bit = nv_rs_hwmon_live_bits[i];
                bool source_changed;

                /* Non-RUSD channels (hotspot, mem, volt, pin_telemetry) keep their own mirror/RPC freshness. */
                if (!nv_rs_hwmon_channel_is_rusd(i) || slot->pub_seq[i] != seq_before[i])
                    continue;
                if (rc == 0 && (sample.valid_mask & bit) && rusd_ts[i] != 0) {
                    source_changed = (i == NV_RS_HWMON_LIVE_POWER &&
                                      slot->rusd_power_src != 0 &&
                                      power_src != slot->rusd_power_src);
                    if (!source_changed && slot->rusd_obs_valid[i] &&
                        time_before(obs_end, slot->rusd_obs_jiffies[i] + max_age)) {
                        if (rusd_ts[i] != slot->rusd_live_ts[i]) {
                            /* Producer advanced on the same block from the timestamp
                             * observed at rusd_obs_jiffies[i] (< 2 s ago), bounding
                             * true production age conservatively by obs_end - obs_jiffies. */
                            struct nv_rs_hwmon_sample s = sample;

                            s.valid_mask = bit;
                            slot->live_stamps[i] = slot->rusd_obs_jiffies[i];
                            slot->rusd_live_ts[i] = rusd_ts[i];
                            if (i == NV_RS_HWMON_LIVE_POWER)
                                slot->rusd_power_src = power_src;
                            nv_rs_hwmon_apply_sample(slot, &s);
                        }
                        slot->rusd_obs_jiffies[i] = obs_start;
                    } else {
                        /* First observation after attach, power source switch, or
                         * idle gap >= 2 s: record baseline and require fresh producer
                         * progress on this same block within 2 s before publishing. */
                        atomic_andnot(bit, &slot->valid_mask);
                        slot->rusd_live_ts[i] = rusd_ts[i];
                        slot->rusd_obs_jiffies[i] = obs_start;
                        slot->rusd_obs_valid[i] = true;
                        if (i == NV_RS_HWMON_LIVE_POWER)
                            slot->rusd_power_src = power_src;
                    }
                } else {
                    atomic_andnot(bit, &slot->valid_mask);
                    slot->rusd_live_ts[i] = 0;
                    slot->rusd_obs_jiffies[i] = obs_start;
                    slot->rusd_obs_valid[i] = false;
                    if (i == NV_RS_HWMON_LIVE_POWER)
                        slot->rusd_power_src = 0;
                }
            }
            if (rc == 0) {
                struct nv_rs_hwmon_sample s = sample;
                bool have_rusd_cap = (sample.valid_mask & NV_RS_HWMON_VALID_POWER_CAP) != 0 &&
                                     power_cap_ts != 0;
                bool cap_mirror_active = !slot->power_cap_from_rusd &&
                                         ((atomic_read(&slot->valid_mask) &
                                           NV_RS_HWMON_VALID_POWER_CAP) != 0);

                s.valid_mask &= (NV_RS_HWMON_VALID_TEMP_MAX |
                                 NV_RS_HWMON_VALID_TEMP_CRIT |
                                 NV_RS_HWMON_VALID_POWER_CAP);
                if (slot->power_cap_pub_seq != cap_seq_before) {
                    /* Preserve a newer cap reply mirrored concurrently during read;
                     * leave rusd_power_cap_ts_valid false (as cleared by the mirror)
                     * so the next post-mirror RUSD read establishes a fresh baseline. */
                    s.valid_mask &= ~NV_RS_HWMON_VALID_POWER_CAP;
                } else if (have_rusd_cap) {
                    if (cap_mirror_active) {
                        /* Keep the newer mirrored cap until the RUSD cap block's
                         * producer timestamp advances past the recorded baseline. */
                        if (!slot->rusd_power_cap_ts_valid ||
                            power_cap_ts == slot->rusd_power_cap_ts) {
                            s.valid_mask &= ~NV_RS_HWMON_VALID_POWER_CAP;
                            slot->rusd_power_cap_ts = power_cap_ts;
                            slot->rusd_power_cap_ts_valid = true;
                        } else {
                            slot->rusd_power_cap_ts = power_cap_ts;
                            slot->rusd_power_cap_ts_valid = true;
                            slot->power_cap_from_rusd = true;
                        }
                    } else {
                        slot->rusd_power_cap_ts = power_cap_ts;
                        slot->rusd_power_cap_ts_valid = true;
                        slot->power_cap_from_rusd = true;
                    }
                } else {
                    s.valid_mask &= ~NV_RS_HWMON_VALID_POWER_CAP;
                    if (slot->power_cap_from_rusd) {
                        atomic_andnot(NV_RS_HWMON_VALID_POWER_CAP, &slot->valid_mask);
                        slot->power_cap_from_rusd = false;
                    }
                    slot->rusd_power_cap_ts = 0;
                    slot->rusd_power_cap_ts_valid = false;
                }
                nv_rs_hwmon_apply_sample(slot, &s);
            } else if (slot->power_cap_pub_seq == cap_seq_before &&
                       slot->power_cap_from_rusd) {
                atomic_andnot(NV_RS_HWMON_VALID_POWER_CAP, &slot->valid_mask);
                slot->power_cap_from_rusd = false;
                slot->rusd_power_cap_ts = 0;
                slot->rusd_power_cap_ts_valid = false;
            }
        }
        WRITE_ONCE(slot->last_poll_jiffies, obs_end);
        WRITE_ONCE(slot->attempted, true);
        if (rc == 0 && sample.valid_mask != 0)
            WRITE_ONCE(slot->has_poll, true);
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    /* Arm periodic background observation under rusd_lock so unregister_dev's
     * rusd_lock barrier guarantees no work can be queued after removing=true. */
    if (!READ_ONCE(slot->removing) && READ_ONCE(slot->rusd_kaddr) != NULL &&
        READ_ONCE(hwmon_poll_ms) != 0)
        queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->rusd_obs_work,
                           msecs_to_jiffies(NV_RS_HWMON_RUSD_OBS_MAX_MS));
    mutex_unlock(&slot->rusd_lock);
    return true;
}

static void nv_rs_hwmon_rusd_obs_work_fn(struct work_struct *work)
{
    struct nv_rs_hwmon_slot *slot =
        container_of(to_delayed_work(work), struct nv_rs_hwmon_slot, rusd_obs_work);

    if (READ_ONCE(hwmon_poll_ms) == 0 || READ_ONCE(slot->removing) ||
        slot->poll_fn || READ_ONCE(slot->rusd_kaddr) == NULL)
        return;
    nv_rs_hwmon_refresh_rusd(slot, false, 0);
}

static void nv_rs_hwmon_maybe_refresh_mode(struct nv_rs_hwmon_slot *slot,
                                           bool nonblocking)
{
    unsigned int poll_ms = READ_ONCE(hwmon_poll_ms);
    unsigned long ttl;
    unsigned long flags;
    struct nv_rs_hwmon_sample sample;
    u64 seq_before[NV_RS_HWMON_LIVE_COUNT];
    nv_rs_hwmon_poll_fn poll_fn;
    void *poll_cookie;
    u32 gpu_id;
    int rc;
    int i;

    if (!slot || poll_ms == 0 || READ_ONCE(slot->removing))
        return;
    if (poll_ms > NV_RS_HWMON_POLL_MAX_MS)
        poll_ms = NV_RS_HWMON_POLL_MAX_MS;
    ttl = nv_rs_hwmon_refresh_ttl(slot, poll_ms);

    /* Fast path for attached RUSD slots: serialized on leaf rusd_lock only,
     * never touching poll_lock or rmapi_node_lock. */
    if (!slot->poll_fn && READ_ONCE(slot->rusd_kaddr) != NULL) {
        if (nv_rs_hwmon_refresh_rusd(slot, true, ttl))
            return;
        ttl = msecs_to_jiffies(poll_ms);
    }

    /* Rate-limit repeated attempts with the poll interval, but never
     * gate the very first attempt: a freshly registered slot must
     * acquire immediately (the zero-initialized attempt timestamp is
     * a sentinel, not a real attempt). Failures and unsupported
     * providers stay rate-limited once an attempt has happened. */
    if (READ_ONCE(slot->attempted) &&
        time_before(jiffies, READ_ONCE(slot->last_poll_jiffies) + ttl))
        return;

    if (nonblocking) {
        if (!mutex_trylock(&slot->poll_lock))
            return;
    } else {
        mutex_lock(&slot->poll_lock);
    }
    ttl = nv_rs_hwmon_refresh_ttl(slot, poll_ms);
    if (READ_ONCE(slot->removing) ||
        (READ_ONCE(slot->attempted) &&
         time_before(jiffies, READ_ONCE(slot->last_poll_jiffies) + ttl))) {
        mutex_unlock(&slot->poll_lock);
        return;
    }

    gpu_id = READ_ONCE(slot->gpu_id);
    poll_fn = slot->poll_fn;
    poll_cookie = slot->poll_cookie;
    memset(&sample, 0, sizeof(sample));

    /* Re-check RUSD after taking poll_lock in case a concurrent arm just attached it. */
    if (!poll_fn && nv_rs_hwmon_refresh_rusd(slot, true, ttl)) {
        mutex_unlock(&slot->poll_lock);
        return;
    }

    if (!poll_fn) {
        /* Lock order: poll_lock -> rmapi_node_lock -> sample_lock. */
        if (nonblocking) {
            if (!nv_rs_rmapi_node_trylock()) {
                mutex_unlock(&slot->poll_lock);
                return;
            }
        } else {
            nv_rs_rmapi_node_lock();
        }
        if (READ_ONCE(slot->removing) || READ_ONCE(hwmon_poll_ms) == 0) {
            nv_rs_rmapi_node_unlock();
            mutex_unlock(&slot->poll_lock);
            return;
        }
    }
    spin_lock_irqsave(&slot->sample_lock, flags);
    for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++)
        seq_before[i] = slot->pub_seq[i];
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    rc = poll_fn ? poll_fn(poll_cookie, &sample)
                 : nv_rs_ga10x_hwmon_poll(gpu_id, &sample);
    if (READ_ONCE(slot->removing)) {
        if (rc != 0 && rc != -ENODEV) {
            spin_lock_irqsave(&slot->sample_lock, flags);
            for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++)
                atomic_andnot(nv_rs_hwmon_live_bits[i], &slot->valid_mask);
            slot->pin_valid_mask = 0;
            spin_unlock_irqrestore(&slot->sample_lock, flags);
        }
        if (!poll_fn)
            nv_rs_rmapi_node_unlock();
        mutex_unlock(&slot->poll_lock);
        return;
    }
    /* If ga10x_hwmon_poll lazily armed and attached the RUSD buffer (e.g.
     * hwmon_poll_ms enabled after boot), drop rmapi_node_lock and route through
     * the RUSD observation path so pre-populated data establishes a baseline
     * instead of being served without confirmed producer progress. */
    if (!poll_fn && rc == 0 && READ_ONCE(slot->rusd_kaddr) != NULL) {
        nv_rs_rmapi_node_unlock();
        nv_rs_hwmon_refresh_rusd(slot, false, 0);
        mutex_unlock(&slot->poll_lock);
        return;
    }
    if (rc == -ENODEV) {
        /* No active acquisition attempt was possible: no provider/owner
         * exists (e.g. mirror-only GPU, stopped clock, or runtime not
         * started yet). This is not an acquired-channel error: recent
         * mirror publications are retained and expire by their own
         * per-channel age bound. The provider is retried on the next
         * window and is never latched, so a runtime that appears later
         * acquires normally. */
        if (!poll_fn)
            nv_rs_rmapi_node_unlock();
        WRITE_ONCE(slot->last_poll_jiffies, jiffies);
        WRITE_ONCE(slot->attempted, true);
        mutex_unlock(&slot->poll_lock);
        return;
    }

    /* The attempted acquisition is authoritative per channel, with
     * publication ordering by per-channel publication sequence: any
     * publication that touched a channel while the poll was in flight
     * (including in the same jiffy as the poll start) wins for that
     * channel. A failed result invalidates every live channel it
     * covers. A successful result applies the channels it carries and
     * conservatively invalidates the channels it did not acquire:
     * with the current provider API an absent channel cannot be told
     * apart from a failed acquisition, so error semantics are
     * preserved until the provider supplies per-channel
     * acquisition/error status. Provider sample contents are never
     * consulted on failure. Static limit attributes are preserved
     * across failures and are applied from successful poll results
     * as before. */
    spin_lock_irqsave(&slot->sample_lock, flags);
    {
        unsigned long now = jiffies;
        bool warn_pin = false;

        for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++) {
            u32 bit = nv_rs_hwmon_live_bits[i];
            unsigned long stamp = now;
            bool ok = (rc == 0 && (sample.valid_mask & bit));

            if (slot->pub_seq[i] != seq_before[i])
                continue;
            if (ok && i == NV_RS_HWMON_LIVE_PIN_TELEMETRY &&
                (!(sample.pin_valid_mask & 0x3fu) ||
                 !nv_rs_hwmon_pin_stamp_for_sample(&sample, now, &stamp) ||
                 !nv_rs_hwmon_pin_source_compatible(slot, sample.pin_source)))
                ok = false;
            if (ok) {
                if (i == NV_RS_HWMON_LIVE_PIN_TELEMETRY) {
                    nv_rs_hwmon_apply_pin_sample(slot, &sample, stamp, true);
                    warn_pin = true;
                } else {
                    struct nv_rs_hwmon_sample s = sample;

                    s.valid_mask = bit;
                    nv_rs_hwmon_apply_sample(slot, &s);
                }
                slot->live_stamps[i] = stamp;
            } else {
                atomic_andnot(bit, &slot->valid_mask);
                if (i == NV_RS_HWMON_LIVE_PIN_TELEMETRY)
                    slot->pin_valid_mask = 0;
            }
        }
        if (rc == 0) {
            struct nv_rs_hwmon_sample s = sample;

            s.valid_mask &= (NV_RS_HWMON_VALID_TEMP_MAX |
                             NV_RS_HWMON_VALID_TEMP_CRIT |
                             NV_RS_HWMON_VALID_POWER_CAP);
            nv_rs_hwmon_apply_sample(slot, &s);
        }
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        if (warn_pin)
            nv_rs_hwmon_warn_pin_guard(gpu_id, &sample);
    }
    if (!poll_fn)
        nv_rs_rmapi_node_unlock();

    /* Rate-limit the next attempt regardless of the outcome. */
    WRITE_ONCE(slot->last_poll_jiffies, jiffies);
    WRITE_ONCE(slot->attempted, true);
    if (rc == 0)
        WRITE_ONCE(slot->has_poll, true);
    mutex_unlock(&slot->poll_lock);
}

static void nv_rs_hwmon_maybe_refresh(struct nv_rs_hwmon_slot *slot)
{
    nv_rs_hwmon_maybe_refresh_mode(slot, false);
}

/* Non-blocking on-demand voltage poll for RUSD-attached GPUs (voltage is not
 * present in NV00DE_SHARED_DATA). Only invoked when `in0_input` itself is read,
 * rate-limited by hwmon_poll_ms, and uses nv_rs_rmapi_node_trylock() so sysfs
 * readers never block or contend with GPU/UVM ioctls. */
static void nv_rs_hwmon_maybe_refresh_volt(struct nv_rs_hwmon_slot *slot)
{
    unsigned int poll_ms = READ_ONCE(hwmon_poll_ms);
    unsigned long ttl;
    unsigned long flags;
    unsigned long acq_jiffies;
    u64 seq_before;
    u64 rusd_gen;
    u32 gpu_id;
    u32 volt_mv = 0;
    int rc;

    if (!slot || poll_ms == 0 || READ_ONCE(slot->removing) || slot->poll_fn)
        return;
    if (poll_ms > NV_RS_HWMON_POLL_MAX_MS)
        poll_ms = NV_RS_HWMON_POLL_MAX_MS;
    ttl = msecs_to_jiffies(poll_ms);

    if (READ_ONCE(slot->volt_attempted) &&
        time_before(jiffies, READ_ONCE(slot->last_volt_poll_jiffies) + ttl))
        return;

    if (!mutex_trylock(&slot->volt_lock))
        return;
    if (READ_ONCE(slot->removing) ||
        (READ_ONCE(slot->volt_attempted) &&
         time_before(jiffies, READ_ONCE(slot->last_volt_poll_jiffies) + ttl))) {
        mutex_unlock(&slot->volt_lock);
        return;
    }

    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!slot->rusd_kaddr) {
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        mutex_unlock(&slot->volt_lock);
        return;
    }
    rusd_gen = slot->rusd_gen;
    seq_before = slot->pub_seq[NV_RS_HWMON_LIVE_VOLT];
    spin_unlock_irqrestore(&slot->sample_lock, flags);

    /* Lock order: volt_lock (trylock) -> rmapi_node_lock (trylock) -> sample_lock. */
    if (!nv_rs_rmapi_node_trylock()) {
        mutex_unlock(&slot->volt_lock);
        return;
    }
    {
        bool attached;

        spin_lock_irqsave(&slot->sample_lock, flags);
        attached = READ_ONCE(hwmon_poll_ms) != 0 &&
                   !READ_ONCE(slot->removing) &&
                   slot->rusd_gen == rusd_gen &&
                   slot->rusd_kaddr != NULL;
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        if (!attached) {
            nv_rs_rmapi_node_unlock();
            mutex_unlock(&slot->volt_lock);
            return;
        }
    }
    gpu_id = READ_ONCE(slot->gpu_id);
    /* Stamp conservatively before the RPC so descheduling > 2 s after the RPC
     * returns cannot publish an aged voltage reading as fresh. */
    acq_jiffies = jiffies;
    rc = nv_rs_ga10x_hwmon_poll_volt(gpu_id, &volt_mv);
    nv_rs_rmapi_node_unlock();

    if (READ_ONCE(slot->removing)) {
        mutex_unlock(&slot->volt_lock);
        return;
    }
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (slot->rusd_gen == rusd_gen && slot->rusd_kaddr) {
        if (rc != -ENODEV && slot->pub_seq[NV_RS_HWMON_LIVE_VOLT] == seq_before) {
            if (rc == 0 && volt_mv > 0) {
                struct nv_rs_hwmon_sample s;

                memset(&s, 0, sizeof(s));
                s.volt_mv = volt_mv;
                s.valid_mask = NV_RS_HWMON_VALID_VOLT;
                nv_rs_hwmon_apply_sample(slot, &s);
                slot->live_stamps[NV_RS_HWMON_LIVE_VOLT] = acq_jiffies;
            } else {
                atomic_andnot(NV_RS_HWMON_VALID_VOLT, &slot->valid_mask);
            }
        }
        WRITE_ONCE(slot->last_volt_poll_jiffies, jiffies);
        WRITE_ONCE(slot->volt_attempted, true);
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    mutex_unlock(&slot->volt_lock);
}

/* Non-blocking retry for static thermal limit discovery (temp1_max/temp1_crit)
 * when boot init_hwmon_gmc hit a transient RPC error. Runs under volt_lock
 * trylock + rmapi_node_trylock() when a limit attribute is read while discovery
 * is unsettled, keeping live RUSD reads completely free of discovery RPCs; stops
 * permanently once settled. */
static void nv_rs_hwmon_maybe_retry_limits(struct nv_rs_hwmon_slot *slot)
{
    unsigned int poll_ms = READ_ONCE(hwmon_poll_ms);
    unsigned long ttl;
    unsigned long flags;
    u64 rusd_gen;
    u32 gpu_id;
    int rc;

    if (!slot || poll_ms == 0 || READ_ONCE(slot->removing) || slot->poll_fn ||
        READ_ONCE(slot->limits_settled))
        return;
    if (poll_ms > NV_RS_HWMON_POLL_MAX_MS)
        poll_ms = NV_RS_HWMON_POLL_MAX_MS;
    ttl = msecs_to_jiffies(poll_ms);

    if (READ_ONCE(slot->limits_attempted) &&
        time_before(jiffies, READ_ONCE(slot->last_limits_poll_jiffies) + ttl))
        return;

    if (!mutex_trylock(&slot->volt_lock))
        return;
    if (READ_ONCE(slot->removing) || READ_ONCE(slot->limits_settled) ||
        (READ_ONCE(slot->limits_attempted) &&
         time_before(jiffies, READ_ONCE(slot->last_limits_poll_jiffies) + ttl))) {
        mutex_unlock(&slot->volt_lock);
        return;
    }

    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!slot->rusd_kaddr) {
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        mutex_unlock(&slot->volt_lock);
        return;
    }
    rusd_gen = slot->rusd_gen;
    spin_unlock_irqrestore(&slot->sample_lock, flags);

    if (!nv_rs_rmapi_node_trylock()) {
        mutex_unlock(&slot->volt_lock);
        return;
    }
    {
        bool attached;

        spin_lock_irqsave(&slot->sample_lock, flags);
        attached = READ_ONCE(hwmon_poll_ms) != 0 &&
                   !READ_ONCE(slot->removing) &&
                   slot->rusd_gen == rusd_gen &&
                   slot->rusd_kaddr != NULL;
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        if (!attached) {
            nv_rs_rmapi_node_unlock();
            mutex_unlock(&slot->volt_lock);
            return;
        }
    }
    gpu_id = READ_ONCE(slot->gpu_id);
    rc = nv_rs_ga10x_hwmon_retry_limits(gpu_id);
    nv_rs_rmapi_node_unlock();

    if (!READ_ONCE(slot->removing)) {
        spin_lock_irqsave(&slot->sample_lock, flags);
        if (slot->rusd_gen == rusd_gen && slot->rusd_kaddr) {
            WRITE_ONCE(slot->last_limits_poll_jiffies, jiffies);
            WRITE_ONCE(slot->limits_attempted, true);
            if (rc == 0)
                WRITE_ONCE(slot->limits_settled, true);
        }
        spin_unlock_irqrestore(&slot->sample_lock, flags);
    }
    mutex_unlock(&slot->volt_lock);
}

static umode_t nv_rs_hwmon_is_visible(const void *drvdata,
                                      enum hwmon_sensor_types type,
                                      u32 attr,
                                      int channel)
{
    (void)drvdata;
    switch (type) {
    case hwmon_temp:
        if (channel == 0) {
            if (attr == hwmon_temp_input || attr == hwmon_temp_max ||
                attr == hwmon_temp_crit || attr == hwmon_temp_label)
                return 0444;
            return 0;
        }
        if (channel == 1 || channel == 2) {
            if (attr == hwmon_temp_input || attr == hwmon_temp_label)
                return 0444;
            return 0;
        }
        return 0;
    case hwmon_power:
        if (channel == 0 &&
            (attr == hwmon_power_average || attr == hwmon_power_cap))
            return 0444;
        return 0;
    case hwmon_in:
        if (channel == 0 && attr == hwmon_in_input)
            return 0444;
        if (nv_rs_hwmon_12vhpwr_pins() != 0 &&
            channel >= 1 && channel <= (int)NV_RS_HWMON_PIN_COUNT &&
            (attr == hwmon_in_input || attr == hwmon_in_label))
            return 0444;
        return 0;
    case hwmon_curr:
        if (nv_rs_hwmon_12vhpwr_pins() != 0 &&
            channel >= 0 && channel < (int)NV_RS_HWMON_PIN_COUNT &&
            (attr == hwmon_curr_input || attr == hwmon_curr_label || attr == hwmon_curr_crit))
            return 0444;
        return 0;
    default:
        return 0;
    }
}

static int nv_rs_hwmon_read_pin(struct nv_rs_hwmon_slot *slot,
                                unsigned int pin_idx,
                                bool is_volt,
                                bool is_crit,
                                long *val)
{
    unsigned long stamp;
    unsigned long flags;
    u32 mask;
    u8 pin_mask;
    u8 pin_src;
    long value = 0;

    if (pin_idx >= NV_RS_HWMON_PIN_COUNT)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    if (READ_ONCE(slot->removing))
        return -ENODATA;
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (READ_ONCE(slot->removing)) {
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        return -ENODATA;
    }
    mask = (u32)atomic_read(&slot->valid_mask);
    stamp = slot->pin_stamps[pin_idx];
    pin_mask = slot->pin_valid_mask;
    pin_src = slot->pin_source;
    value = is_volt ? (long)slot->in_pin_mv[pin_idx] : (long)slot->curr_pin_ma[pin_idx];
    if (!(mask & NV_RS_HWMON_VALID_PIN_TELEMETRY) ||
        !(pin_mask & (1u << pin_idx)) ||
        !nv_rs_hwmon_pin_age_fresh(stamp)) {
        if (pin_mask & (1u << pin_idx)) {
            slot->pin_valid_mask &= (u8)~(1u << pin_idx);
            if (slot->pin_valid_mask == 0)
                atomic_andnot(NV_RS_HWMON_VALID_PIN_TELEMETRY, &slot->valid_mask);
        }
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        return -ENODATA;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);

    if (is_crit) {
        if (pin_src != NV_RS_HWMON_PIN_SRC_12VHPWR)
            return -ENODATA;
        *val = NV_RS_HWMON_12VHPWR_CRIT_MA;
        return 0;
    }
    *val = value;
    return 0;
}

/* Coherent live-channel read: validity bit, acquisition stamp and
 * value are taken in one critical section so a publication can never
 * pair an old value with a new stamp. The age is then evaluated
 * against the channel's own stamp. */
static int nv_rs_hwmon_read_live(struct nv_rs_hwmon_slot *slot, int idx,
                                 long *val)
{
    u32 bit = nv_rs_hwmon_live_bits[idx];
    unsigned long stamp;
    unsigned long flags;
    u32 mask;
    long value = 0;

    if (idx == NV_RS_HWMON_LIVE_VOLT && !slot->poll_fn &&
        (nv_rs_hwmon_has_rusd(slot) || READ_ONCE(slot->is_gmc))) {
        if (!nv_rs_hwmon_has_rusd(slot))
            nv_rs_hwmon_maybe_refresh_mode(slot, true);
        if (nv_rs_hwmon_has_rusd(slot))
            nv_rs_hwmon_maybe_refresh_volt(slot);
    } else {
        nv_rs_hwmon_maybe_refresh(slot);
    }
    if (READ_ONCE(slot->removing))
        return -ENODATA;
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (READ_ONCE(slot->removing)) {
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        return -ENODATA;
    }
    mask = (u32)atomic_read(&slot->valid_mask);
    stamp = slot->live_stamps[idx];
    switch (idx) {
    case NV_RS_HWMON_LIVE_TEMP:
        value = atomic_read(&slot->temp_mc);
        break;
    case NV_RS_HWMON_LIVE_TEMP_HOTSPOT:
        value = atomic_read(&slot->temp_hotspot_mc);
        break;
    case NV_RS_HWMON_LIVE_TEMP_MEM:
        value = atomic_read(&slot->temp_mem_mc);
        break;
    case NV_RS_HWMON_LIVE_POWER:
        value = (long)atomic64_read(&slot->power_uw);
        break;
    case NV_RS_HWMON_LIVE_VOLT:
        value = atomic_read(&slot->volt_mv);
        break;
    case NV_RS_HWMON_LIVE_GPC_CLK:
        value = atomic_read(&slot->gpc_mhz);
        break;
    case NV_RS_HWMON_LIVE_MEM_CLK:
        value = atomic_read(&slot->mem_mhz);
        break;
    case NV_RS_HWMON_LIVE_GPU_UTIL:
        value = atomic_read(&slot->gpu_util_pct);
        break;
    case NV_RS_HWMON_LIVE_MEM_UTIL:
        value = atomic_read(&slot->mem_util_pct);
        break;
    case NV_RS_HWMON_LIVE_PSTATE:
        value = atomic_read(&slot->pstate);
        break;
    }
    if (!(mask & bit) || !nv_rs_hwmon_age_fresh(stamp)) {
        /* A stale channel stays invalid: clear its valid bit so a
         * jiffies wraparound cannot revive an ancient reading. The
         * clear happens inside the same critical section that
         * observed the stale age, so a concurrently published sample
         * (poll or mirror) is never discarded. */
        if (mask & bit)
            atomic_andnot(bit, &slot->valid_mask);
        spin_unlock_irqrestore(&slot->sample_lock, flags);
        return -ENODATA;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);

    if (bit == NV_RS_HWMON_VALID_POWER && value <= 0)
        return -ENODATA;
    *val = value;
    return 0;
}

static int nv_rs_hwmon_read(struct device *dev,
                            enum hwmon_sensor_types type,
                            u32 attr,
                            int channel,
                            long *val)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    u32 mask;

    if (!slot)
        return -EINVAL;

    switch (type) {
    case hwmon_temp:
        if (channel == 1) {
            if (attr == hwmon_temp_input)
                return nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_TEMP_HOTSPOT, val);
            return -EOPNOTSUPP;
        }
        if (channel == 2) {
            if (attr == hwmon_temp_input)
                return nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_TEMP_MEM, val);
            return -EOPNOTSUPP;
        }
        if (channel != 0)
            return -EINVAL;
        if (attr == hwmon_temp_input)
            return nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_TEMP, val);
        nv_rs_hwmon_maybe_refresh(slot);
        mask = (u32)atomic_read(&slot->valid_mask);
        if (attr == hwmon_temp_max) {
            if (!READ_ONCE(slot->limits_settled) && nv_rs_hwmon_has_rusd(slot)) {
                nv_rs_hwmon_maybe_retry_limits(slot);
                mask = (u32)atomic_read(&slot->valid_mask);
            }
            if (!(mask & NV_RS_HWMON_VALID_TEMP_MAX))
                return -ENODATA;
            *val = atomic_read(&slot->temp_max_mc);
            return 0;
        }
        if (attr == hwmon_temp_crit) {
            if (!READ_ONCE(slot->limits_settled) && nv_rs_hwmon_has_rusd(slot)) {
                nv_rs_hwmon_maybe_retry_limits(slot);
                mask = (u32)atomic_read(&slot->valid_mask);
            }
            if (!(mask & NV_RS_HWMON_VALID_TEMP_CRIT))
                return -ENODATA;
            *val = atomic_read(&slot->temp_crit_mc);
            return 0;
        }
        return -EOPNOTSUPP;
    case hwmon_power:
        if (channel != 0)
            return -EINVAL;
        if (attr == hwmon_power_average)
            return nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_POWER, val);
        nv_rs_hwmon_maybe_refresh(slot);
        mask = (u32)atomic_read(&slot->valid_mask);
        if (attr == hwmon_power_cap) {
            s64 cap;

            if (!(mask & NV_RS_HWMON_VALID_POWER_CAP))
                return -ENODATA;
            cap = atomic64_read(&slot->power_cap_uw);
            if (cap <= 0)
                return -ENODATA;
            *val = (long)cap;
            return 0;
        }
        return -EOPNOTSUPP;
    case hwmon_in:
        if (channel == 0) {
            if (attr == hwmon_in_input)
                return nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_VOLT, val);
            return -EOPNOTSUPP;
        }
        if (channel >= 1 && channel <= (int)NV_RS_HWMON_PIN_COUNT) {
            if (attr == hwmon_in_input)
                return nv_rs_hwmon_read_pin(slot, (unsigned int)(channel - 1), true, false, val);
            return -EOPNOTSUPP;
        }
        return -EINVAL;
    case hwmon_curr:
        if (channel >= 0 && channel < (int)NV_RS_HWMON_PIN_COUNT) {
            if (attr == hwmon_curr_input)
                return nv_rs_hwmon_read_pin(slot, (unsigned int)channel, false, false, val);
            if (attr == hwmon_curr_crit)
                return nv_rs_hwmon_read_pin(slot, (unsigned int)channel, false, true, val);
            return -EOPNOTSUPP;
        }
        return -EINVAL;
    default:
        return -EOPNOTSUPP;
    }
}

static const char *const nv_rs_hwmon_pin_labels_12vhpwr[NV_RS_HWMON_PIN_COUNT] = {
    "12vhpwr_pin1", "12vhpwr_pin2", "12vhpwr_pin3",
    "12vhpwr_pin4", "12vhpwr_pin5", "12vhpwr_pin6",
};
static const char *const nv_rs_hwmon_pin_labels_pmgr[NV_RS_HWMON_PIN_COUNT] = {
    "pwr_rail1", "pwr_rail2", "pwr_rail3",
    "pwr_rail4", "pwr_rail5", "pwr_rail6",
};
static const char *const nv_rs_hwmon_pin_labels_generic[NV_RS_HWMON_PIN_COUNT] = {
    "pwr_ch1", "pwr_ch2", "pwr_ch3",
    "pwr_ch4", "pwr_ch5", "pwr_ch6",
};

static const char *nv_rs_hwmon_pin_label(struct nv_rs_hwmon_slot *slot, unsigned int idx)
{
    unsigned long flags;
    u8 src;

    spin_lock_irqsave(&slot->sample_lock, flags);
    src = slot->pin_source;
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    if (src == NV_RS_HWMON_PIN_SRC_NONE) {
        nv_rs_hwmon_maybe_refresh(slot);
        spin_lock_irqsave(&slot->sample_lock, flags);
        src = slot->pin_source;
        spin_unlock_irqrestore(&slot->sample_lock, flags);
    }
    if (src == NV_RS_HWMON_PIN_SRC_12VHPWR)
        return nv_rs_hwmon_pin_labels_12vhpwr[idx];
    if (src == NV_RS_HWMON_PIN_SRC_PMGR_RAIL)
        return nv_rs_hwmon_pin_labels_pmgr[idx];
    return nv_rs_hwmon_pin_labels_generic[idx];
}

static int nv_rs_hwmon_read_string(struct device *dev,
                                   enum hwmon_sensor_types type,
                                   u32 attr,
                                   int channel,
                                   const char **str)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);

    if (!slot)
        return -EOPNOTSUPP;
    if (type == hwmon_temp && attr == hwmon_temp_label) {
        if (channel == 0) {
            if (!slot->label)
                return -EOPNOTSUPP;
            *str = slot->label;
            return 0;
        }
        if (channel == 1) {
            *str = "hotspot";
            return 0;
        }
        if (channel == 2) {
            *str = "mem";
            return 0;
        }
        return -EOPNOTSUPP;
    }
    if (type == hwmon_curr && attr == hwmon_curr_label &&
        channel >= 0 && channel < (int)NV_RS_HWMON_PIN_COUNT) {
        *str = nv_rs_hwmon_pin_label(slot, (unsigned int)channel);
        return 0;
    }
    if (type == hwmon_in && attr == hwmon_in_label &&
        channel >= 1 && channel <= (int)NV_RS_HWMON_PIN_COUNT) {
        *str = nv_rs_hwmon_pin_label(slot, (unsigned int)(channel - 1));
        return 0;
    }
    return -EOPNOTSUPP;
}

static const struct hwmon_channel_info *nv_rs_hwmon_info[] = {
    HWMON_CHANNEL_INFO(temp,
                       HWMON_T_INPUT | HWMON_T_MAX | HWMON_T_CRIT | HWMON_T_LABEL,
                       HWMON_T_INPUT | HWMON_T_LABEL,
                       HWMON_T_INPUT | HWMON_T_LABEL),
    HWMON_CHANNEL_INFO(power, HWMON_P_AVERAGE | HWMON_P_CAP),
    HWMON_CHANNEL_INFO(in,
                       HWMON_I_INPUT,
                       HWMON_I_INPUT | HWMON_I_LABEL,
                       HWMON_I_INPUT | HWMON_I_LABEL,
                       HWMON_I_INPUT | HWMON_I_LABEL,
                       HWMON_I_INPUT | HWMON_I_LABEL,
                       HWMON_I_INPUT | HWMON_I_LABEL,
                       HWMON_I_INPUT | HWMON_I_LABEL),
    HWMON_CHANNEL_INFO(curr,
                       HWMON_C_INPUT | HWMON_C_LABEL | HWMON_C_CRIT,
                       HWMON_C_INPUT | HWMON_C_LABEL | HWMON_C_CRIT,
                       HWMON_C_INPUT | HWMON_C_LABEL | HWMON_C_CRIT,
                       HWMON_C_INPUT | HWMON_C_LABEL | HWMON_C_CRIT,
                       HWMON_C_INPUT | HWMON_C_LABEL | HWMON_C_CRIT,
                       HWMON_C_INPUT | HWMON_C_LABEL | HWMON_C_CRIT),
    NULL,
};

static const struct hwmon_ops nv_rs_hwmon_ops = {
    .is_visible = nv_rs_hwmon_is_visible,
    .read = nv_rs_hwmon_read,
    .read_string = nv_rs_hwmon_read_string,
};

static const struct hwmon_chip_info nv_rs_hwmon_chip_info = {
    .ops = &nv_rs_hwmon_ops,
    .info = nv_rs_hwmon_info,
};

static ssize_t gpc_clock_mhz_show(struct device *dev,
                                  struct device_attribute *attr,
                                  char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    long v;
    int rc;
    (void)attr;

    if (!slot)
        return -EINVAL;
    rc = nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_GPC_CLK, &v);
    if (rc)
        return rc;
    return sysfs_emit(buf, "%d\n", (int)v);
}
static DEVICE_ATTR_RO(gpc_clock_mhz);

static ssize_t mem_clock_mhz_show(struct device *dev,
                                  struct device_attribute *attr,
                                  char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    long v;
    int rc;
    (void)attr;

    if (!slot)
        return -EINVAL;
    rc = nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_MEM_CLK, &v);
    if (rc)
        return rc;
    return sysfs_emit(buf, "%d\n", (int)v);
}
static DEVICE_ATTR_RO(mem_clock_mhz);

static ssize_t gpu_util_pct_show(struct device *dev,
                                 struct device_attribute *attr,
                                 char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    long v;
    int rc;
    (void)attr;

    if (!slot)
        return -EINVAL;
    rc = nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_GPU_UTIL, &v);
    if (rc)
        return rc;
    return sysfs_emit(buf, "%d\n", (int)v);
}
static DEVICE_ATTR_RO(gpu_util_pct);

static ssize_t mem_util_pct_show(struct device *dev,
                                 struct device_attribute *attr,
                                 char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    long v;
    int rc;
    (void)attr;

    if (!slot)
        return -EINVAL;
    rc = nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_MEM_UTIL, &v);
    if (rc)
        return rc;
    return sysfs_emit(buf, "%d\n", (int)v);
}
static DEVICE_ATTR_RO(mem_util_pct);

static ssize_t pstate_show(struct device *dev,
                           struct device_attribute *attr,
                           char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    long v;
    int rc;
    (void)attr;

    if (!slot)
        return -EINVAL;
    rc = nv_rs_hwmon_read_live(slot, NV_RS_HWMON_LIVE_PSTATE, &v);
    if (rc)
        return rc;
    return sysfs_emit(buf, "P%d\n", (int)v);
}
static DEVICE_ATTR_RO(pstate);

static struct attribute *nv_rs_hwmon_extra_attrs[] = {
    &dev_attr_gpc_clock_mhz.attr,
    &dev_attr_mem_clock_mhz.attr,
    &dev_attr_gpu_util_pct.attr,
    &dev_attr_mem_util_pct.attr,
    &dev_attr_pstate.attr,
    NULL,
};
ATTRIBUTE_GROUPS(nv_rs_hwmon_extra);

int nv_rs_hwmon_register_dev_poll(struct device *dev, u32 gpu_id,
                                  nv_rs_hwmon_poll_fn poll_fn, void *cookie)
{
    int i;
    struct nv_rs_hwmon_slot *slot = NULL;
    struct device *hwmon;

    if (!dev)
        return -EINVAL;

    mutex_lock(&nv_rs_hwmon_lock);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        if ((nv_rs_hwmon_slots[i].in_use || nv_rs_hwmon_slots[i].registering) &&
            nv_rs_hwmon_slots[i].dev == dev) {
            mutex_unlock(&nv_rs_hwmon_lock);
            return -EEXIST;
        }
        if (!slot && !nv_rs_hwmon_slots[i].in_use && !nv_rs_hwmon_slots[i].registering)
            slot = &nv_rs_hwmon_slots[i];
    }
    if (!slot) {
        mutex_unlock(&nv_rs_hwmon_lock);
        return -ENOSPC;
    }

    slot->registering = true;
    mutex_init(&slot->poll_lock);
    mutex_init(&slot->rusd_lock);
    INIT_DELAYED_WORK(&slot->rusd_obs_work, nv_rs_hwmon_rusd_obs_work_fn);
    mutex_init(&slot->volt_lock);
    spin_lock_init(&slot->sample_lock);
    slot->removing = false;
    slot->mirror_seq = 0;
    slot->gpu_id = gpu_id;
    slot->dev = dev;
    slot->poll_fn = poll_fn;
    slot->poll_cookie = cookie;
    WRITE_ONCE(slot->rusd_kaddr, NULL);
    slot->rusd_len = 0;
    slot->rusd_gen = 0;
    WRITE_ONCE(slot->is_gmc, false);
    slot->label = nv_rs_hwmon_label(dev);
    /* Start with valid_mask = 0 (-ENODATA for every sensor) until live telemetry
     * arrives; never publish fabricated placeholder readings (#141). */
    slot->has_poll = false;
    slot->attempted = false;
    slot->last_poll_jiffies = 0;
    slot->volt_attempted = false;
    slot->last_volt_poll_jiffies = 0;
    slot->limits_settled = false;
    slot->limits_attempted = false;
    slot->last_limits_poll_jiffies = 0;
    memset(slot->live_stamps, 0, sizeof(slot->live_stamps));
    memset(slot->rusd_live_ts, 0, sizeof(slot->rusd_live_ts));
    memset(slot->rusd_obs_jiffies, 0, sizeof(slot->rusd_obs_jiffies));
    memset(slot->rusd_obs_valid, 0, sizeof(slot->rusd_obs_valid));
    slot->rusd_power_src = 0;
    slot->power_cap_from_rusd = false;
    slot->rusd_power_cap_ts = 0;
    slot->rusd_power_cap_ts_valid = false;
    slot->power_cap_pub_seq = 0;
    memset(slot->pub_seq, 0, sizeof(slot->pub_seq));
    atomic_set(&slot->valid_mask, 0);
    atomic_set(&slot->temp_mc, 0);
    atomic_set(&slot->temp_hotspot_mc, 0);
    atomic_set(&slot->temp_mem_mc, 0);
    atomic_set(&slot->temp_max_mc, 0);
    atomic_set(&slot->temp_crit_mc, 0);
    atomic64_set(&slot->power_uw, 0);
    atomic64_set(&slot->power_cap_uw, 0);
    atomic_set(&slot->volt_mv, 0);
    atomic_set(&slot->gpc_mhz, 0);
    atomic_set(&slot->mem_mhz, 0);
    atomic_set(&slot->gpu_util_pct, 0);
    atomic_set(&slot->mem_util_pct, 0);
    atomic_set(&slot->pstate, 0);
    slot->pin_valid_mask = 0;
    slot->pin_source = NV_RS_HWMON_PIN_SRC_NONE;
    slot->pin_guard_flags = 0;
    memset(slot->pin_stamps, 0, sizeof(slot->pin_stamps));
    memset(slot->curr_pin_ma, 0, sizeof(slot->curr_pin_ma));
    memset(slot->in_pin_mv, 0, sizeof(slot->in_pin_mv));

    /* Keep in_use == false while hwmon_device_register_with_info() runs outside
     * nv_rs_hwmon_lock so no RUSD attach/observer work can target an uncommitted
     * slot and no kernfs lock nests inside nv_rs_hwmon_lock. */
    mutex_unlock(&nv_rs_hwmon_lock);
    hwmon = hwmon_device_register_with_info(dev, "nvdriver", slot,
                                            &nv_rs_hwmon_chip_info,
                                            nv_rs_hwmon_extra_groups);
    mutex_lock(&nv_rs_hwmon_lock);
    if (IS_ERR(hwmon)) {
        int err = PTR_ERR(hwmon);
        slot->dev = NULL;
        slot->gpu_id = 0;
        slot->poll_fn = NULL;
        slot->poll_cookie = NULL;
        slot->registering = false;
        mutex_unlock(&nv_rs_hwmon_lock);
        return err;
    }

    slot->hwmon_dev = hwmon;
    if (!poll_fn && nv_rs_hwmon_slotless_gmc_take(gpu_id))
        WRITE_ONCE(slot->is_gmc, true);
    smp_wmb();
    WRITE_ONCE(slot->in_use, true);
    slot->registering = false;
    mutex_unlock(&nv_rs_hwmon_lock);
    return 0;
}

int nv_rs_hwmon_register_dev(struct device *dev, u32 gpu_id)
{
    return nv_rs_hwmon_register_dev_poll(dev, gpu_id, NULL, NULL);
}

void nv_rs_hwmon_unregister_dev(struct device *dev)
{
    int i;
    if (!dev)
        return;

    mutex_lock(&nv_rs_hwmon_lock);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        if (nv_rs_hwmon_slots[i].in_use && nv_rs_hwmon_slots[i].dev == dev) {
            struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];
            struct device *hwmon = slot->hwmon_dev;
            /* Keep gpu_id and in_use intact while hwmon_device_unregister()
             * drains sysfs readers; in-flight polls see removing (never
             * gpu_id == 0) and register() cannot reuse this slot prematurely. */
            WRITE_ONCE(slot->removing, true);
            slot->hwmon_dev = NULL;
            slot->dev = NULL;
            mutex_unlock(&nv_rs_hwmon_lock);
            if (hwmon)
                hwmon_device_unregister(hwmon);
            /* Drain any in-flight poll_fn() before clearing callback state and
             * releasing the slot so teardown can safely free the cookie. */
            mutex_lock(&slot->poll_lock);
            slot->poll_fn = NULL;
            slot->poll_cookie = NULL;
            mutex_lock(&slot->rusd_lock);
            {
                unsigned long flags;
                spin_lock_irqsave(&slot->sample_lock, flags);
                WRITE_ONCE(slot->rusd_kaddr, NULL);
                slot->rusd_len = 0;
                slot->rusd_gen++;
                memset(slot->rusd_live_ts, 0, sizeof(slot->rusd_live_ts));
                memset(slot->rusd_obs_jiffies, 0, sizeof(slot->rusd_obs_jiffies));
                memset(slot->rusd_obs_valid, 0, sizeof(slot->rusd_obs_valid));
                slot->rusd_power_src = 0;
                slot->power_cap_from_rusd = false;
                spin_unlock_irqrestore(&slot->sample_lock, flags);
            }
            mutex_unlock(&slot->rusd_lock);
            mutex_unlock(&slot->poll_lock);
            /* Cancel periodic RUSD observer after removing=true + rusd_lock barrier
             * so no work item can run or re-queue after slot release. */
            cancel_delayed_work_sync(&slot->rusd_obs_work);
            /* Drain any in-flight voltage or pending-limit trylock RPC. */
            mutex_lock(&slot->volt_lock);
            mutex_unlock(&slot->volt_lock);
            mutex_lock(&nv_rs_hwmon_lock);
            WRITE_ONCE(slot->gpu_id, 0);
            WRITE_ONCE(slot->in_use, false);
            mutex_unlock(&nv_rs_hwmon_lock);
            return;
        }
    }
    mutex_unlock(&nv_rs_hwmon_lock);
}

int nv_rs_hwmon_register(struct pci_dev *pdev)
{
    if (!pdev)
        return -EINVAL;
    return nv_rs_hwmon_register_dev(&pdev->dev, nv_rs_hwmon_gpu_id(pdev));
}

void nv_rs_hwmon_unregister(struct pci_dev *pdev)
{
    if (pdev)
        nv_rs_hwmon_unregister_dev(&pdev->dev);
}

void nv_rs_hwmon_update(u32 gpu_id,
                        u32 temp_c,
                        u32 power_mw,
                        u32 volt_uv,
                        u32 gpc_mhz,
                        u32 mem_mhz,
                        u32 gpu_util_pct,
                        u32 mem_util_pct)
{
    struct nv_rs_hwmon_sample s;

    memset(&s, 0, sizeof(s));
    if (temp_c > 0 && temp_c <= 150) {
        s.temp_mc = (s32)(temp_c * 1000u);
        s.valid_mask |= NV_RS_HWMON_VALID_TEMP;
    }
    if (power_mw > 0) {
        s.power_uw = (u64)power_mw * 1000ULL;
        s.valid_mask |= NV_RS_HWMON_VALID_POWER;
    }
    if (volt_uv >= 1000u) {
        s.volt_mv = min_t(u32, volt_uv / 1000u, (u32)INT_MAX);
        s.valid_mask |= NV_RS_HWMON_VALID_VOLT;
    }
    if (gpc_mhz > 0) {
        s.gpc_mhz = min_t(u32, gpc_mhz, (u32)INT_MAX);
        s.valid_mask |= NV_RS_HWMON_VALID_GPC_CLK;
    }
    if (mem_mhz > 0) {
        s.mem_mhz = min_t(u32, mem_mhz, (u32)INT_MAX);
        s.valid_mask |= NV_RS_HWMON_VALID_MEM_CLK;
    }
    s.gpu_util_pct = gpu_util_pct > 100 ? 100 : gpu_util_pct;
    s.mem_util_pct = mem_util_pct > 100 ? 100 : mem_util_pct;
    s.valid_mask |= NV_RS_HWMON_VALID_GPU_UTIL | NV_RS_HWMON_VALID_MEM_UTIL;
    nv_rs_hwmon_update_sample(gpu_id, &s);
}

void nv_rs_hwmon_invalidate_mem_clk(u32 gpu_id)
{
    struct nv_rs_hwmon_slot *slot = nv_rs_hwmon_find_slot(gpu_id);
    unsigned long flags;

    if (!slot)
        return;
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id) {
        atomic_andnot(NV_RS_HWMON_VALID_MEM_CLK, &slot->valid_mask);
        atomic_set(&slot->mem_mhz, 0);
        slot->pub_seq[NV_RS_HWMON_LIVE_MEM_CLK]++;
        slot->mirror_seq++;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
}

void nv_rs_hwmon_update_sample(u32 gpu_id, const struct nv_rs_hwmon_sample *sample)
{
    struct nv_rs_hwmon_slot *slot;
    struct nv_rs_hwmon_sample eff;
    unsigned long now;
    unsigned long pin_stamp = 0;
    unsigned long flags;
    bool published = false;
    int c;

    if (!sample || !sample->valid_mask)
        return;
    eff = *sample;
    now = jiffies;
    if ((eff.valid_mask & NV_RS_HWMON_VALID_PIN_TELEMETRY) &&
        !nv_rs_hwmon_pin_stamp_for_sample(&eff, now, &pin_stamp)) {
        eff.valid_mask &= ~NV_RS_HWMON_VALID_PIN_TELEMETRY;
        if (!eff.valid_mask)
            return;
    }
    slot = nv_rs_hwmon_find_slot(gpu_id);
    if (!slot)
        return;
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id) {
        if ((eff.valid_mask & NV_RS_HWMON_VALID_PIN_TELEMETRY) &&
            (!(eff.pin_valid_mask & 0x3fu) ||
             !nv_rs_hwmon_pin_source_compatible(slot, eff.pin_source)))
            eff.valid_mask &= ~NV_RS_HWMON_VALID_PIN_TELEMETRY;
        if (eff.valid_mask) {
            /* Mirror snapshots are incremental: they set the
             * channels they carry and stamp those channels only;
             * they never invalidate channels they do not carry,
             * so an unrelated field update cannot age out a fresh
             * temperature or an omitted PMGR rail. */
            for (c = 0; c < NV_RS_HWMON_LIVE_COUNT; c++)
                if (eff.valid_mask & nv_rs_hwmon_live_bits[c]) {
                    slot->live_stamps[c] =
                        (c == NV_RS_HWMON_LIVE_PIN_TELEMETRY) ? pin_stamp : now;
                    slot->pub_seq[c]++;
                }
            slot->mirror_seq++;
            if (eff.valid_mask & NV_RS_HWMON_VALID_POWER_CAP) {
                slot->power_cap_from_rusd = false;
                slot->rusd_power_cap_ts = 0;
                slot->rusd_power_cap_ts_valid = false;
                slot->power_cap_pub_seq++;
            }
            if (eff.valid_mask & NV_RS_HWMON_VALID_PIN_TELEMETRY)
                nv_rs_hwmon_apply_pin_sample(slot, &eff, pin_stamp, false);
            nv_rs_hwmon_apply_sample(slot, &eff);
            published = true;
        }
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    if (published)
        nv_rs_hwmon_warn_pin_guard(gpu_id, &eff);
}

void nv_rs_hwmon_mark_polled(u32 gpu_id)
{
    struct nv_rs_hwmon_slot *slot = nv_rs_hwmon_find_slot(gpu_id);

    if (!slot)
        return;
    /* Rate-limit only: a poll completion does not claim a fresh temperature.
     * Temperature validity and age come exclusively from a publication that
     * carries VALID_TEMP. */
    WRITE_ONCE(slot->last_poll_jiffies, jiffies);
    WRITE_ONCE(slot->attempted, true);
}

void nv_rs_hwmon_attach_rusd(u32 gpu_id, const void *kaddr, u32 len, bool limits_settled)
{
    struct nv_rs_hwmon_slot *slot;
    unsigned long flags;
    bool attached = false;

    if (!kaddr || len == 0)
        return;
    /* Pin slot lifetime with nv_rs_hwmon_lock (lock order: rmapi_node_lock ->
     * nv_rs_hwmon_lock -> rusd_lock -> sample_lock) so unregister_dev cannot
     * release/reinitialize this slot while rusd_lock is held. */
    mutex_lock(&nv_rs_hwmon_lock);
    slot = nv_rs_hwmon_find_slot_locked(gpu_id);
    if (!slot) {
        mutex_unlock(&nv_rs_hwmon_lock);
        return;
    }
    mutex_lock(&slot->rusd_lock);
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id) {
        WRITE_ONCE(slot->rusd_kaddr, kaddr);
        slot->rusd_len = len;
        slot->rusd_gen++;
        WRITE_ONCE(slot->is_gmc, true);
        memset(slot->rusd_live_ts, 0, sizeof(slot->rusd_live_ts));
        memset(slot->rusd_obs_jiffies, 0, sizeof(slot->rusd_obs_jiffies));
        memset(slot->rusd_obs_valid, 0, sizeof(slot->rusd_obs_valid));
        slot->rusd_power_src = 0;
        slot->rusd_power_cap_ts = 0;
        slot->rusd_power_cap_ts_valid = false;
        WRITE_ONCE(slot->attempted, false);
        WRITE_ONCE(slot->volt_attempted, false);
        WRITE_ONCE(slot->limits_settled, limits_settled);
        WRITE_ONCE(slot->limits_attempted, false);
        attached = true;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    if (attached && !READ_ONCE(slot->removing) && READ_ONCE(hwmon_poll_ms) != 0)
        mod_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->rusd_obs_work, 0);
    mutex_unlock(&slot->rusd_lock);
    mutex_unlock(&nv_rs_hwmon_lock);
}

void nv_rs_hwmon_detach_rusd(u32 gpu_id)
{
    struct nv_rs_hwmon_slot *slot;
    unsigned long flags;
    bool matched = false;
    int i;

    mutex_lock(&nv_rs_hwmon_lock);
    nv_rs_hwmon_slotless_gmc_set(gpu_id, false);
    slot = nv_rs_hwmon_find_slot_locked(gpu_id);
    if (!slot) {
        mutex_unlock(&nv_rs_hwmon_lock);
        return;
    }
    mutex_lock(&slot->rusd_lock);
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id) {
        WRITE_ONCE(slot->rusd_kaddr, NULL);
        slot->rusd_len = 0;
        slot->rusd_gen++;
        memset(slot->rusd_live_ts, 0, sizeof(slot->rusd_live_ts));
        memset(slot->rusd_obs_jiffies, 0, sizeof(slot->rusd_obs_jiffies));
        memset(slot->rusd_obs_valid, 0, sizeof(slot->rusd_obs_valid));
        slot->rusd_power_src = 0;
        slot->power_cap_from_rusd = false;
        slot->rusd_power_cap_ts = 0;
        slot->rusd_power_cap_ts_valid = false;
        WRITE_ONCE(slot->limits_settled, false);
        WRITE_ONCE(slot->limits_attempted, false);
        for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++) {
            atomic_andnot(nv_rs_hwmon_live_bits[i], &slot->valid_mask);
            slot->pub_seq[i]++;
        }
        slot->pin_valid_mask = 0;
        atomic_andnot(NV_RS_HWMON_VALID_POWER_CAP |
                      NV_RS_HWMON_VALID_TEMP_MAX |
                      NV_RS_HWMON_VALID_TEMP_CRIT,
                      &slot->valid_mask);
        matched = true;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    mutex_unlock(&slot->rusd_lock);
    /* Keep slot pinned under nv_rs_hwmon_lock across cancel_delayed_work_sync():
     * rusd_obs_work_fn only acquires rusd_lock -> sample_lock (never nv_rs_hwmon_lock,
     * poll_lock, or rmapi_node_lock), so synchronous cancel here is deadlock-free. */
    if (matched)
        cancel_delayed_work_sync(&slot->rusd_obs_work);
    mutex_unlock(&nv_rs_hwmon_lock);
}

void nv_rs_hwmon_set_gmc(u32 gpu_id, bool is_gmc)
{
    struct nv_rs_hwmon_slot *slot;

    mutex_lock(&nv_rs_hwmon_lock);
    slot = nv_rs_hwmon_find_slot_locked(gpu_id);
    if (!slot) {
        nv_rs_hwmon_slotless_gmc_set(gpu_id, is_gmc);
        mutex_unlock(&nv_rs_hwmon_lock);
        return;
    }
    WRITE_ONCE(slot->is_gmc, is_gmc);
    nv_rs_hwmon_slotless_gmc_set(gpu_id, false);
    mutex_unlock(&nv_rs_hwmon_lock);
}

/* Detach an attached RUSD mapping when switching to passive mode (hwmon_poll_ms=0)
 * without clearing same-session independent mirrored readings or static thermal limits. */
static void nv_rs_hwmon_pause_rusd(u32 gpu_id)
{
    struct nv_rs_hwmon_slot *slot;
    unsigned long flags;
    bool was_attached = false;

    mutex_lock(&nv_rs_hwmon_lock);
    slot = nv_rs_hwmon_find_slot_locked(gpu_id);
    if (!slot || READ_ONCE(slot->rusd_kaddr) == NULL) {
        mutex_unlock(&nv_rs_hwmon_lock);
        return;
    }
    mutex_lock(&slot->rusd_lock);
    spin_lock_irqsave(&slot->sample_lock, flags);
    if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id &&
        slot->rusd_kaddr != NULL) {
        WRITE_ONCE(slot->rusd_kaddr, NULL);
        slot->rusd_len = 0;
        slot->rusd_gen++;
        memset(slot->rusd_live_ts, 0, sizeof(slot->rusd_live_ts));
        memset(slot->rusd_obs_jiffies, 0, sizeof(slot->rusd_obs_jiffies));
        memset(slot->rusd_obs_valid, 0, sizeof(slot->rusd_obs_valid));
        slot->rusd_power_src = 0;
        slot->rusd_power_cap_ts = 0;
        slot->rusd_power_cap_ts_valid = false;
        if (slot->power_cap_from_rusd) {
            atomic_andnot(NV_RS_HWMON_VALID_POWER_CAP, &slot->valid_mask);
            slot->power_cap_from_rusd = false;
        }
        was_attached = true;
    }
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    mutex_unlock(&slot->rusd_lock);
    if (was_attached)
        cancel_delayed_work_sync(&slot->rusd_obs_work);
    mutex_unlock(&nv_rs_hwmon_lock);
}

#define NV_RS_HWMON_DISARM_MAX_RETRIES 5u
#define NV_RS_HWMON_DISARM_RETRY_MS 500u

static DEFINE_SPINLOCK(nv_rs_hwmon_disarm_lock);
static bool nv_rs_hwmon_disarm_armed;
static unsigned int nv_rs_hwmon_disarm_retries;
static void nv_rs_hwmon_disarm_work_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(nv_rs_hwmon_disarm_work, nv_rs_hwmon_disarm_work_fn);

static void nv_rs_hwmon_resume_rusd_observers(void)
{
    int i;

    mutex_lock(&nv_rs_hwmon_lock);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];

        if (!slot->in_use || READ_ONCE(slot->removing) || slot->poll_fn ||
            READ_ONCE(slot->rusd_kaddr) == NULL)
            continue;
        mutex_lock(&slot->rusd_lock);
        if (!READ_ONCE(slot->removing) && !slot->poll_fn &&
            READ_ONCE(slot->rusd_kaddr) != NULL &&
            READ_ONCE(hwmon_poll_ms) != 0)
            queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &slot->rusd_obs_work, 0);
        mutex_unlock(&slot->rusd_lock);
    }
    mutex_unlock(&nv_rs_hwmon_lock);
}

/* Reconcile hwmon_poll_ms transitions outside kernel_param_lock(THIS_MODULE) so
 * sysfs writes never deadlock against nv_rs_rmapi_lock holders that read module
 * parameters via kernel_param_lock():
 *  - hwmon_poll_ms == 0: disarm firmware POLL_HWMON on all GMC GPUs (including
 *    slotless GPUs whose hwmon_register failed) and pause attached RUSD maps.
 *  - hwmon_poll_ms != 0: restart periodic RUSD observers on any attached slots
 *    that stopped during a brief disable/re-enable window. */
static void nv_rs_hwmon_disarm_work_fn(struct work_struct *work)
{
    u32 gpus[NV_RS_HWMON_MAX_GPUS];
    u32 failed_gpu = 0;
    int failed_rc = 0;
    bool aborted = false;
    unsigned long flags;
    int n = 0;
    int i;

    (void)work;
    if (!READ_ONCE(nv_rs_hwmon_disarm_armed))
        return;
    if (READ_ONCE(hwmon_poll_ms) != 0) {
        spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
        nv_rs_hwmon_disarm_retries = 0;
        spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);
        nv_rs_hwmon_resume_rusd_observers();
        return;
    }

    mutex_lock(&nv_rs_hwmon_lock);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *s = &nv_rs_hwmon_slots[i];

        if (s->in_use && !READ_ONCE(s->removing) && !s->poll_fn &&
            (READ_ONCE(s->rusd_kaddr) != NULL || READ_ONCE(s->is_gmc)))
            gpus[n++] = READ_ONCE(s->gpu_id);
    }
    /* Snapshot slotless GMC GPUs under the same nv_rs_hwmon_lock acquisition
     * (matching register_dev_poll's nv_rs_hwmon_lock -> slotless_lock order) so
     * a concurrent registration handoff cannot hide a GPU between scans. */
    spin_lock_irqsave(&nv_rs_hwmon_slotless_lock, flags);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS && n < NV_RS_HWMON_MAX_GPUS; i++) {
        int j;
        bool dup = false;

        if (!nv_rs_hwmon_slotless_gmc_used[i])
            continue;
        for (j = 0; j < n; j++) {
            if (gpus[j] == nv_rs_hwmon_slotless_gmc_gpus[i]) {
                dup = true;
                break;
            }
        }
        if (!dup)
            gpus[n++] = nv_rs_hwmon_slotless_gmc_gpus[i];
    }
    spin_unlock_irqrestore(&nv_rs_hwmon_slotless_lock, flags);
    mutex_unlock(&nv_rs_hwmon_lock);

    for (i = 0; i < n; i++) {
        int rc = 0;

        nv_rs_rmapi_node_lock();
        if (READ_ONCE(hwmon_poll_ms) == 0 && READ_ONCE(nv_rs_hwmon_disarm_armed)) {
            rc = nv_rs_ga10x_hwmon_disarm_rusd(gpus[i]);
            nv_rs_hwmon_pause_rusd(gpus[i]);
            if (rc == -ENODEV)
                nv_rs_hwmon_slotless_gmc_set(gpus[i], false);
        } else {
            aborted = true;
        }
        nv_rs_rmapi_node_unlock();
        if (aborted) {
            if (READ_ONCE(nv_rs_hwmon_disarm_armed) && READ_ONCE(hwmon_poll_ms) != 0) {
                spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
                nv_rs_hwmon_disarm_retries = 0;
                spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);
                nv_rs_hwmon_resume_rusd_observers();
            }
            return;
        }
        if (rc != 0 && rc != -ENODEV && failed_rc == 0) {
            failed_gpu = gpus[i];
            failed_rc = rc;
        }
    }

    if (failed_rc != 0) {
        unsigned int attempt = 0;
        bool requeued = false;
        bool exhausted = false;

        spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
        if (READ_ONCE(hwmon_poll_ms) == 0 && nv_rs_hwmon_disarm_armed) {
            if (nv_rs_hwmon_disarm_retries < NV_RS_HWMON_DISARM_MAX_RETRIES) {
                if (queue_delayed_work(NV_RS_SYSTEM_PERCPU_WQ,
                                       &nv_rs_hwmon_disarm_work,
                                       msecs_to_jiffies(NV_RS_HWMON_DISARM_RETRY_MS))) {
                    nv_rs_hwmon_disarm_retries++;
                    attempt = nv_rs_hwmon_disarm_retries;
                    requeued = true;
                }
            } else {
                exhausted = true;
            }
        }
        spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);

        if (requeued) {
            pr_warn_ratelimited(
                "nvidia_rs: hwmon RUSD disarm failed on GPU %u (rc=%d), retry %u/%u in %u ms\n",
                failed_gpu, failed_rc, attempt, NV_RS_HWMON_DISARM_MAX_RETRIES,
                NV_RS_HWMON_DISARM_RETRY_MS);
        } else if (exhausted) {
            pr_warn("nvidia_rs: hwmon RUSD disarm failed on GPU %u (rc=%d) after %u retries; firmware polling may remain armed\n",
                    failed_gpu, failed_rc, NV_RS_HWMON_DISARM_MAX_RETRIES);
        }
    } else {
        spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
        nv_rs_hwmon_disarm_retries = 0;
        spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);
    }
}

void nv_rs_hwmon_init(void)
{
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
    WRITE_ONCE(nv_rs_hwmon_disarm_armed, true);
    nv_rs_hwmon_disarm_retries = 0;
    if (READ_ONCE(hwmon_poll_ms) == 0)
        mod_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &nv_rs_hwmon_disarm_work, 0);
    spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);
}

void nv_rs_hwmon_exit(void)
{
    unsigned long flags;

    spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
    WRITE_ONCE(nv_rs_hwmon_disarm_armed, false);
    nv_rs_hwmon_disarm_retries = 0;
    spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);
    cancel_delayed_work_sync(&nv_rs_hwmon_disarm_work);
    spin_lock_irqsave(&nv_rs_hwmon_slotless_lock, flags);
    memset(nv_rs_hwmon_slotless_gmc_used, 0, sizeof(nv_rs_hwmon_slotless_gmc_used));
    memset(nv_rs_hwmon_slotless_gmc_gpus, 0, sizeof(nv_rs_hwmon_slotless_gmc_gpus));
    spin_unlock_irqrestore(&nv_rs_hwmon_slotless_lock, flags);
}

static int nv_rs_hwmon_poll_ms_set(const char *val, const struct kernel_param *kp)
{
    unsigned int next = 0;
    unsigned long flags;
    int rc;

    rc = kstrtouint(val, 0, &next);
    if (rc)
        return rc;
    WRITE_ONCE(*(unsigned int *)kp->arg, next);
    spin_lock_irqsave(&nv_rs_hwmon_disarm_lock, flags);
    if (nv_rs_hwmon_disarm_armed) {
        nv_rs_hwmon_disarm_retries = 0;
        mod_delayed_work(NV_RS_SYSTEM_PERCPU_WQ, &nv_rs_hwmon_disarm_work, 0);
    }
    spin_unlock_irqrestore(&nv_rs_hwmon_disarm_lock, flags);
    return 0;
}

static const struct kernel_param_ops nv_rs_hwmon_poll_ms_ops = {
    .set = nv_rs_hwmon_poll_ms_set,
    .get = param_get_uint,
};

module_param_cb(hwmon_poll_ms, &nv_rs_hwmon_poll_ms_ops, &hwmon_poll_ms, 0644);
MODULE_PARM_DESC(hwmon_poll_ms,
                 "Minimum interval (ms) between active GSP-RM hwmon polls on sysfs read (default 500, 0 = passive mirror only; intervals above the 2 s served-age bound can return -ENODATA between polls once cached samples expire - freshness is never extended to bridge the gap)");

bool nv_rs_hwmon_poll_enabled(void)
{
    return READ_ONCE(hwmon_poll_ms) != 0;
}

u8 nv_rs_hwmon_bound_pin_source(u32 gpu_id)
{
    int i;

    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];
        if (READ_ONCE(slot->in_use)) {
            smp_rmb();
            if (!READ_ONCE(slot->removing) && READ_ONCE(slot->gpu_id) == gpu_id) {
                unsigned long flags;
                u8 src;
                spin_lock_irqsave(&slot->sample_lock, flags);
                src = slot->pin_source;
                spin_unlock_irqrestore(&slot->sample_lock, flags);
                return src;
            }
        }
    }
    return NV_RS_HWMON_PIN_SRC_NONE;
}

void nv_rs_hwmon_set_limits(u32 gpu_id,
                            u32 power_cap_mw,
                            u32 temp_max_c,
                            u32 temp_crit_c)
{
    struct nv_rs_hwmon_sample s;

    memset(&s, 0, sizeof(s));
    if (power_cap_mw != 0) {
        s.power_cap_uw = (u64)power_cap_mw * 1000ULL;
        s.valid_mask |= NV_RS_HWMON_VALID_POWER_CAP;
    }
    if (temp_max_c != 0) {
        s.temp_max_mc = (s32)(min_t(u32, temp_max_c, (u32)(INT_MAX / 1000)) * 1000u);
        s.valid_mask |= NV_RS_HWMON_VALID_TEMP_MAX;
    }
    if (temp_crit_c != 0) {
        s.temp_crit_mc = (s32)(min_t(u32, temp_crit_c, (u32)(INT_MAX / 1000)) * 1000u);
        s.valid_mask |= NV_RS_HWMON_VALID_TEMP_CRIT;
    }
    nv_rs_hwmon_update_sample(gpu_id, &s);
}

#else /* !IS_ENABLED(CONFIG_HWMON) */

/*
 * No in-kernel hwmon class. Registration is a no-op success so probe continues;
 * all telemetry sinks discard their input. NVML/nvidia-smi paths are unaffected.
 */
int nv_rs_hwmon_register_dev_poll(struct device *dev, u32 gpu_id,
                                  nv_rs_hwmon_poll_fn poll_fn, void *cookie)
{
    (void)dev;
    (void)gpu_id;
    (void)poll_fn;
    (void)cookie;
    return 0;
}

int nv_rs_hwmon_register_dev(struct device *dev, u32 gpu_id)
{
    return nv_rs_hwmon_register_dev_poll(dev, gpu_id, NULL, NULL);
}

void nv_rs_hwmon_unregister_dev(struct device *dev)
{
    (void)dev;
}

int nv_rs_hwmon_register(struct pci_dev *pdev)
{
    (void)pdev;
    return 0;
}

void nv_rs_hwmon_unregister(struct pci_dev *pdev)
{
    (void)pdev;
}

void nv_rs_hwmon_update(u32 gpu_id, u32 temp_c, u32 power_mw, u32 volt_uv,
                        u32 gpc_mhz, u32 mem_mhz, u32 gpu_util_pct, u32 mem_util_pct)
{
    (void)gpu_id; (void)temp_c; (void)power_mw; (void)volt_uv;
    (void)gpc_mhz; (void)mem_mhz; (void)gpu_util_pct; (void)mem_util_pct;
}

void nv_rs_hwmon_invalidate_mem_clk(u32 gpu_id)
{
    (void)gpu_id;
}

void nv_rs_hwmon_update_sample(u32 gpu_id, const struct nv_rs_hwmon_sample *sample)
{
    (void)gpu_id; (void)sample;
}

void nv_rs_hwmon_mark_polled(u32 gpu_id)
{
    (void)gpu_id;
}

void nv_rs_hwmon_attach_rusd(u32 gpu_id, const void *kaddr, u32 len, bool limits_settled)
{
    (void)gpu_id; (void)kaddr; (void)len; (void)limits_settled;
}

void nv_rs_hwmon_detach_rusd(u32 gpu_id)
{
    (void)gpu_id;
}

void nv_rs_hwmon_set_gmc(u32 gpu_id, bool is_gmc)
{
    (void)gpu_id; (void)is_gmc;
}

bool nv_rs_hwmon_poll_enabled(void)
{
    return false;
}

void nv_rs_hwmon_init(void)
{
}

void nv_rs_hwmon_exit(void)
{
}

void nv_rs_hwmon_set_limits(u32 gpu_id, u32 power_cap_mw, u32 temp_max_c, u32 temp_crit_c)
{
    (void)gpu_id; (void)power_cap_mw; (void)temp_max_c; (void)temp_crit_c;
}

u32 nv_rs_hwmon_12vhpwr_pins(void)
{
    return 0;
}

u32 nv_rs_hwmon_poll_ms(void)
{
    return 0;
}

u8 nv_rs_hwmon_bound_pin_source(u32 gpu_id)
{
    (void)gpu_id;
    return NV_RS_HWMON_PIN_SRC_NONE;
}

#endif /* IS_ENABLED(CONFIG_HWMON) */
