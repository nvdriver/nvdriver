/* turing_bar1.c and the slot_reset and reset_done hooks against an ordinary-RAM RTX 2080: 8 GiB VRAM, BAR1 assigned 8 GiB,
 * straps that read stock again after a reset. Built by tools/test_pci_bridge.sh. */
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint64_t u64, resource_size_t, pci_bus_addr_t;
typedef uint32_t u32;
typedef uint16_t u16;
#define __iomem
#define U16_MAX UINT16_MAX
#define U32_MAX UINT32_MAX
#define BIT(n) (1u << (n))
#define BIT_ULL(n) (1ull << (n))
#define GENMASK(h, l) ((~0u >> (31 - (h))) & (~0u << (l)))
#define FIELD_GET(m, v) (((v) & (m)) >> __builtin_ctz(m))
#define FIELD_PREP(m, v) (((u32)(v) << __builtin_ctz(m)) & (m))
#define max_t(t, a, b) ((t)(a) > (t)(b) ? (t)(a) : (t)(b))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define order_base_2(n) ((n) < 2 ? 0 : 32 - __builtin_clz((n) - 1))
#define upper_32_bits(v) ((u32)((v) >> 32))
#define module_param(...)
#define MODULE_PARM_DESC(...)
#define IORESOURCE_MEM 0x200
#define IORESOURCE_UNSET 0x20000000
#define IORESOURCE_MEM_64 0x100000
#define PCI_CFG_SPACE_SIZE 0x100
#define PCI_CFG_SPACE_EXP_SIZE 0x1000
#define PCI_COMMAND 4
#define PCI_COMMAND_MEMORY 2
#define PCI_COMMAND_MASTER 4
#define PCI_BASE_ADDRESS_0 0x10
#define PCI_BASE_ADDRESS_MEM_MASK (~0x0fUL)
#define PCI_EXT_CAP_ID(header) ((header) & 0xffff)
#define PCI_EXT_CAP_NEXT(header) (((header) >> 20) & 0xffc)
#define PCI_EXT_CAP_ID_REBAR 0x15
#define PCI_REBAR_CAP 4
#define PCI_REBAR_CAP_SIZES 0xfffffff0
#define PCI_REBAR_CTRL 8
#define PCI_REBAR_CTRL_BAR_IDX 7
#define PCI_REBAR_CTRL_NBAR_MASK 0xe0
#define PCI_REBAR_CTRL_BAR_SIZE 0x3f00

#define BAR1_REG 0x14
#define FIRST_CAP 0x100 /* error reporting */
#define CAP 0x200 /* ReBAR, the second node of the list */
#define CTRL (CAP + PCI_REBAR_CTRL)
#define BAR1_START 0x1200000000ull
#define BAR1_SIZE 13 /* 8 GiB */

struct device { int unused; };
struct pci_dev { struct device dev; u16 device; int enables, cfg_size; };
static u32 assigned_size = BAR1_SIZE;
static u32 config[0x400], mmio[0x101010 / 4];
static int read_error_at, read_error_skip, write_error_at, errors;
static bool gone, read_error_once;
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)
#define dev_err(d, ...) ((void)(d), errors++, (void)snprintf(NULL, 0, __VA_ARGS__))
#define dev_warn dev_err
#define dev_info(d, ...) ((void)(d), (void)snprintf(NULL, 0, __VA_ARGS__))

static u32 rebar_cap(void);
static bool fail_final_clear;
static bool lose_final_clear;
static bool lose_command; /* command writes succeed and change nothing */
static int pci_read_config_dword(struct pci_dev *p, int at, u32 *v)
{
    (void)p;
    *v = U32_MAX;
    if (at == read_error_at && read_error_skip-- <= 0) {
        if (read_error_once)
            read_error_at = -1;
        return -EIO;
    }
    if (!gone)
        *v = at == CAP + PCI_REBAR_CAP ? rebar_cap() : config[at / 4];
    return 0;
}
static int pci_read_config_word(struct pci_dev *p, int at, u16 *v)
{
    u32 word;
    int error = pci_read_config_dword(p, at, &word);

    *v = (u16)word;
    return error;
}
static int pci_write_config_dword(struct pci_dev *p, int at, u32 v)
{
    (void)p;
    if (at == write_error_at)
        return -EIO;
    /* decode never goes on while BAR1 is larger than its window */
    if (at == PCI_COMMAND && (v & PCI_COMMAND_MEMORY))
        assert(FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, config[CTRL / 4]) <= assigned_size);
    if (at == PCI_COMMAND && !(v & PCI_COMMAND_MEMORY) && fail_final_clear)
        return -EIO;
    if (at == PCI_COMMAND && !(v & PCI_COMMAND_MEMORY) && lose_final_clear)
        return 0;
    if (at == PCI_COMMAND && lose_command)
        return 0;
    if (at == CTRL || at == BAR1_REG)
        assert(!(config[PCI_COMMAND / 4] & PCI_COMMAND_MEMORY));
    config[at / 4] = v;
    if (at == CTRL) /* a size write leaves the BAR contents undefined */
        config[BAR1_REG / 4] = config[BAR1_REG / 4 + 1] = 0;
    return 0;
}
static int pci_write_config_word(struct pci_dev *p, int at, u16 v) { return pci_write_config_dword(p, at, v); }
static int nv_rs_pci_bar_index(struct pci_dev *p, unsigned int bar) { (void)p; return (int)bar; }
static u64 pci_resource_start(struct pci_dev *p, int bar) { (void)p; return bar ? BAR1_START : 0xf0000000; }
static u64 pci_bus_address(struct pci_dev *p, int bar) { return pci_resource_start(p, bar); }
static u64 pci_resource_len(struct pci_dev *p, int bar) { (void)p; return bar ? 1ull << (20 + assigned_size) : 16u << 20; }
static int unset_bar;
static unsigned long pci_resource_flags(struct pci_dev *p, int bar) { (void)p; return (bar == unset_bar ? IORESOURCE_UNSET : 0) | IORESOURCE_MEM | (bar ? IORESOURCE_MEM_64 | 0xc : 0); }
static int pci_rebar_bytes_to_size(u64 bytes) { return __builtin_ctzll(bytes) - 20; }
static u32 rebar_cap(void)
{
    /* 64 MiB << selector (NvStrapsReBar's encoding), 256 MiB unless both registers override. */
    u32 s0 = mmio[0x101000 / 4], s1 = mmio[0x10100c / 4], part1 = s0 >> 14 & 3, part2 = s1 >> 20 & 7;
    u32 sel = !(s0 & s1 & BIT(31)) ? 2 : part1 < 2 ? part1 : part1 == 2 ? 2 + part2 : 10;

    return FIELD_PREP(PCI_REBAR_CAP_SIZES, BIT(sel + 7) - BIT(6));
}
static void *ioremap(u64 at, size_t bytes) { (void)at; assert(bytes <= sizeof mmio); return mmio; }
static void iounmap(void *at) { assert(at == mmio); }
static u32 readl(const void *at) { return *(const u32 *)at; }
static void writel(u32 v, void *at) { *(u32 *)at = v; }
static int pci_enable_device_mem(struct pci_dev *p) { p->enables++; return 0; }
static void pci_disable_device(struct pci_dev *p) { assert(p->enables > 0); p->enables--; }
static void pci_clear_master(struct pci_dev *p) { (void)p; config[PCI_COMMAND / 4] &= ~PCI_COMMAND_MASTER; }
u32 nv_rs_turing_vram_mib(u32 boot0, u32 range) { return boot0 == 0x164000a1 && range ? 8192 : 0; }

/* What slot_reset needs besides PCI: a healthy GPU with no boot in flight and nothing revoked. */
struct nv_rs_gpu_owner;
struct nv_rs_pci {
    struct pci_dev *pdev;
    bool enable_held, recovery_failed;
    int access;
};
static struct nv_rs_pci lease;
#define READ_ONCE(v) (v)
#define WRITE_ONCE(v, n) ((v) = (n))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
typedef enum { PCI_ERS_RESULT_DISCONNECT, PCI_ERS_RESULT_RECOVERED } pci_ers_result_t;
enum { NV_RS_PM_QUARANTINE_NONE, NV_RS_PM_QUARANTINE_PERMANENT };
static bool straps_untouched(void) { return !(mmio[0x10100c / 4] & BIT(31)); }
/* An open or a boot that is still running uses BAR0: the strap restore, which stops decode, must not have started. */
static bool booting, quarantined;
static int cleanups;
static void *pci_get_drvdata(struct pci_dev *p) { return p; }
static u32 nv_rs_pdev_gpu_id(struct pci_dev *p) { (void)p; return 0x100; }
static bool nv_rs_gpu_owner_wait_diagnostic_open(struct nv_rs_gpu_owner *o, int ms) { (void)o; (void)ms; assert(straps_untouched()); return true; }
static u32 nv_rs_aer_quarantine_state(u32 id, struct nv_rs_pci *l, unsigned long deadline)
{
    (void)id; (void)l; (void)deadline;
    assert(!booting || straps_untouched());
    booting = false; /* the boot ends within the wait */
    return quarantined ? NV_RS_PM_QUARANTINE_PERMANENT : NV_RS_PM_QUARANTINE_NONE;
}
static void nv_rs_gpu_pm_retry_retained_cleanup(u32 id) { (void)id; cleanups++; }
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { return o; }
static bool nv_rs_gpu_is_diagnostic_only(const void *state) { (void)state; return false; }
static int nv_rs_gpu_pm_verify_alive(void *g) { (void)g; return 0; }
static struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o) { lease.pdev = (struct pci_dev *)o; return &lease; }
static void nv_rs_pci_put(struct nv_rs_pci *l) { (void)l; }
static bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *l) { (void)l; return false; }
static bool nv_rs_pci_clear_suspend_dma_revoked(struct nv_rs_pci *l) { (void)l; return false; }
static void nv_rs_pci_revoke_bus_master_for_suspend(struct nv_rs_pci *l) { (void)l; }
static bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *o, int ms) { (void)o; (void)ms; return true; }
static int bus_master_error;
static int nv_rs_pci_aer_restore_bus_master(struct nv_rs_pci *l) { (void)l; return bus_master_error; }
static void nv_rs_rmapi_engine_events_later(void) {}
static bool nv_rs_gpu_owner_aer_drain_ok(struct nv_rs_gpu_owner *o) { (void)o; return true; }
static bool nv_rs_aer_access_closed(struct nv_rs_gpu_owner *o) { (void)o; return false; }
static bool nv_rs_rmapi_runtime_retirement_pending(u32 id, bool resumed) { (void)id; (void)resumed; return false; }
static bool nv_rs_rmapi_aer_finish_retirement(struct nv_rs_pci *l, u32 id, unsigned int ms) { (void)l; (void)id; (void)ms; return true; }
static bool nv_rs_aer_bus_master_disabled(struct pci_dev *p) { (void)p; return !(config[PCI_COMMAND / 4] & PCI_COMMAND_MASTER); }
static bool access_blocked, access_drains = true;
static bool nv_rs_pci_is_aer_mmio_blocked(struct nv_rs_pci *l) { (void)l; return access_blocked; }
static void nv_rs_pci_set_aer_mmio_blocked(struct nv_rs_pci *l, bool blocked) { (void)l; access_blocked = blocked; }
static void nv_rs_pci_close_access(struct nv_rs_pci *l) { (void)l; access_blocked = true; }
static bool nv_rs_pci_aer_quiesce_until(struct nv_rs_pci *l, bool frozen, unsigned long deadline) { (void)frozen; (void)deadline; return l && access_blocked && access_drains; }
#define jiffies 0ul
#define msecs_to_jiffies(ms) (ms)
#define jiffies_to_msecs(j) ((unsigned int)(j))
#define time_before(a, b) ((long)((a) - (b)) < 0)
#define NV_RS_AER_OFFLINE_TIMEOUT_MS 1000
static pci_ers_result_t nv_rs_aer_disconnect(struct pci_dev *p, struct nv_rs_gpu_owner *o, u32 id) { (void)p; (void)o; (void)id; return PCI_ERS_RESULT_DISCONNECT; }
static void nv_rs_rmapi_runtime_userd_ready(u32 id, bool resumed) { (void)id; (void)resumed; }

#include "turing_bar1_production.inc"

/* What pci_dev_restore() leaves behind: BAR1's address is back, its ReBAR control is clamped to 256 MiB. */
static void after_reset(void)
{
    memset(config, 0, sizeof config);
    memset(mmio, 0, sizeof mmio);
    config[PCI_COMMAND / 4] = PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER;
    config[BAR1_REG / 4] = (u32)BAR1_START | 0xc;
    config[BAR1_REG / 4 + 1] = BAR1_START >> 32;
    config[FIRST_CAP / 4] = CAP << 20 | 1 << 16 | 1;
    config[CAP / 4] = 1 << 16 | PCI_EXT_CAP_ID_REBAR;
    config[CTRL / 4] = 1 << 5 | 8 << 8 | 1;
    mmio[0] = 0x164000a1;
    mmio[0x100ce0 / 4] = 1;
    read_error_at = write_error_at = -1;
    read_error_skip = 0;
    gone = read_error_once = false;
    unset_bar = -1;
    errors = 0;
}
static bool decodes(void) { return config[PCI_COMMAND / 4] & PCI_COMMAND_MEMORY; }

int main(void)
{
    struct pci_dev gpu = {.device = 0x1e87, .enables = 1, .cfg_size = 0x1000};
    int fail_write[] = {CTRL, BAR1_REG, BAR1_REG + 4};

    after_reset();
    CHECK(nv_rs_turing_bar1_straps(&gpu) == 0 && decodes()); /* off by default: nothing is touched */
    CHECK(FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, config[CTRL / 4]) == 8);
    turing_bar1_straps = true;

    CHECK(nv_rs_turing_bar1_straps(&gpu) == 0 && decodes() && !errors);
    CHECK(FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, config[CTRL / 4]) == BAR1_SIZE);
    CHECK(config[BAR1_REG / 4 + 1] == BAR1_START >> 32);
    /* 8 GiB is selector 7; the other strap bits keep their value */
    after_reset();
    mmio[0x101000 / 4] = 0x12345678;
    mmio[0x10100c / 4] = 0x01734567;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == 0);
    CHECK(mmio[0x101000 / 4] == 0x92349678 && mmio[0x10100c / 4] == 0x81534567);

    after_reset();
    assigned_size = BAR1_SIZE + 1;
    CHECK(!nv_rs_turing_bar1_straps(&gpu) && decodes());
    CHECK(FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, config[CTRL / 4]) == assigned_size);
    assigned_size = BAR1_SIZE;

    for (int failure = 0; failure < 3; failure++) {
        after_reset();
        config[PCI_COMMAND / 4] = 0;
        config[CTRL / 4] = 1 << 5 | BAR1_SIZE << 8 | 1;
        lose_final_clear = failure == 1;
        fail_final_clear = failure == 0;
        if (failure == 2) {
            read_error_at = PCI_COMMAND;
            read_error_skip = 4;
        }
        CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO);
    }
    lose_final_clear = fail_final_clear = false;

    /* No ReBAR capability: nothing to compare. An unreadable one is a failure, not "no capability". */
    after_reset();
    config[FIRST_CAP / 4] = 1 << 16 | 1; /* the list ends after its first node */
    CHECK(nv_rs_turing_bar1_straps(&gpu) == 0 && decodes());
    after_reset();
    config[FIRST_CAP / 4] = 0; /* an empty list */
    CHECK(nv_rs_turing_bar1_straps(&gpu) == 0 && decodes());
    after_reset();
    config[FIRST_CAP / 4] = FIRST_CAP << 20 | 1 << 16 | 1; /* a list that loops: ReBAR may be behind it */
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes() && straps_untouched());
    after_reset();
    read_error_at = CTRL;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes());
    for (int node = FIRST_CAP; node <= CAP; node += CAP - FIRST_CAP) {
        after_reset();
        read_error_at = node; /* the capability list, which the PCI core reports as "not found" */
        CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes());
    }
    after_reset();
    read_error_at = PCI_COMMAND;
    read_error_skip = 2; /* decode is on and its register reads twice, then no more */
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes() && straps_untouched());
    gpu.cfg_size = 0x100; /* no extended config space: there can be no ReBAR capability */
    after_reset();
    read_error_at = FIRST_CAP;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == 0 && decodes());
    gpu.cfg_size = 0x1000;
    after_reset();
    read_error_at = CTRL;
    read_error_skip = 3; /* the straps are written before the control stops reading */
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes());
    /* The capability is not found once and then is: a matching size alone does not let decode go on. */
    after_reset();
    config[PCI_COMMAND / 4] = 0;
    config[CTRL / 4] = 1 << 5 | BAR1_SIZE << 8 | 1;
    config[BAR1_REG / 4 + 1] = 0;
    read_error_at = FIRST_CAP;
    read_error_once = true;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes() && straps_untouched());
    after_reset();
    gone = true;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO);

    /* The offered sizes cannot be read: all ones offer nothing. The straps go back, and a BAR1 that fits stays usable. */
    for (int fits = 0; fits < 2; fits++) {
        after_reset();
        if (fits)
            config[CTRL / 4] = 1 << 5 | BAR1_SIZE << 8 | 1;
        read_error_at = CAP + PCI_REBAR_CAP;
        CHECK(nv_rs_turing_bar1_straps(&gpu) == (fits ? 0 : -EIO) && decodes() == fits && straps_untouched() && errors);
    }
    after_reset();
    read_error_at = CAP + PCI_REBAR_CAP;
    read_error_skip = 1; /* it reads after the straps, and no more before the size is written */
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes());

    /* Another GPU: whatever its config space says, the option changes and fails nothing. */
    {
        static const u16 other[] = {0x1dff, 0x2080, 0x217f, 0x2204, 0x2684}, turing[] = {0x1e00, 0x1fff, 0x2180, 0x21ff};

        for (size_t i = 0; i < sizeof other / sizeof *other; i++) {
            gpu.device = other[i];
            after_reset();
            read_error_at = CTRL;
            config[BAR1_REG / 4 + 1] = 0;
            unset_bar = 1;
            CHECK(!nv_rs_turing_bar1_prepare_decode(&gpu) && !nv_rs_turing_bar1_straps(&gpu) && decodes());
            CHECK(!errors && straps_untouched() && !config[BAR1_REG / 4 + 1]);
        }
        for (size_t i = 0; i < sizeof turing / sizeof *turing; i++) {
            gpu.device = turing[i];
            after_reset();
            CHECK(!nv_rs_turing_bar1_straps(&gpu) && !straps_untouched());
        }
        gpu.device = 0x1e87;
    }

    /* A resize that could not be undone: BAR1 is larger than its window and decode is off. It is put back before decode. */
    for (int prepare = 0; prepare < 2; prepare++) {
        int (*before_decode)(struct pci_dev *) = prepare ? nv_rs_turing_bar1_prepare_decode : nv_rs_turing_bar1_straps;

        for (int fail = 0; fail < 4; fail++) {
            after_reset();
            config[PCI_COMMAND / 4] = 0;
            config[CTRL / 4] = 1 << 5 | (BAR1_SIZE + 1) << 8 | 1;
            mmio[0x101000 / 4] = 2 << 14 | BIT(31); /* straps that advertise 16 GiB, as they do after such a resize */
            mmio[0x10100c / 4] = 7 << 20 | BIT(31);
            if (fail)
                write_error_at = fail_write[fail - 1];
            CHECK(before_decode(&gpu) == (fail ? -EIO : 0) && (!fail || !decodes()));
            CHECK(fail == 1 || FIELD_GET(PCI_REBAR_CTRL_BAR_SIZE, config[CTRL / 4]) == BAR1_SIZE);
        }
    }

    /* A BAR without an assigned address: decode is not turned on and the straps are not written. */
    for (int bar = 0; bar < 2; bar++) {
        after_reset();
        unset_bar = bar;
        config[PCI_COMMAND / 4] = 0;
        CHECK(nv_rs_turing_bar1_straps(&gpu) == 0 && !decodes() && straps_untouched());
        if (bar)
            CHECK(nv_rs_turing_bar1_prepare_decode(&gpu) == -EIO && !decodes());
    }

    /* A decode clear that is lost: neither the size nor the address is written (the mock asserts it). */
    for (int size_matches = 0; size_matches < 2; size_matches++) {
        after_reset();
        if (size_matches)
            config[CTRL / 4] = 1 << 5 | BAR1_SIZE << 8 | 1;
        config[BAR1_REG / 4 + 1] = 0;
        lose_command = true;
        CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && errors);
        lose_command = false;
    }

    /* Decode that cannot be turned off is reported on top of the failure itself. */
    after_reset();
    read_error_at = CTRL;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && errors == 1);
    after_reset();
    read_error_at = CTRL;
    write_error_at = PCI_COMMAND;
    CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && decodes() && errors == 2);

    /* Any failed write of the size or the address leaves decode off. */
    for (unsigned int i = 0; i < 3; i++) {
        after_reset();
        write_error_at = fail_write[i];
        CHECK(nv_rs_turing_bar1_straps(&gpu) == -EIO && !decodes() && errors);
    }

    /* reset_done: a good restore keeps the device enabled; repeated failures disable it exactly once. */
    after_reset();
    lease.enable_held = true;
    nv_rs_reset_done(&gpu);
    CHECK(gpu.enables == 1 && (config[PCI_COMMAND / 4] & PCI_COMMAND_MASTER));
    gpu.enables++;
    for (int i = 0; i < 2; i++) {
        after_reset();
        write_error_at = CTRL;
        nv_rs_reset_done(&gpu);
        CHECK(lease.recovery_failed && !lease.enable_held);
        CHECK(gpu.enables == 1 && !decodes() && !(config[PCI_COMMAND / 4] & PCI_COMMAND_MASTER));
    }

    /* Neither an AER recovery nor the PM resume after it takes a second enable reference, so the next failed reset still
     * disables the device, and it stays refused. */
    for (int suspended = 0; suspended < 2; suspended++) {
        after_reset();
        lease.recovery_failed = false;
        lease.enable_held = !suspended;
        gpu.enables = !suspended;
        booting = true;
        CHECK(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_RECOVERED && gpu.enables == 1);
        CHECK(!booting && !straps_untouched());
        CHECK(nv_rs_pci_transition(&gpu, true, false) == 0 && gpu.enables == 1); /* PM resume */
        after_reset();
        write_error_at = CTRL;
        nv_rs_reset_done(&gpu);
        CHECK(gpu.enables == 0);
        CHECK(nv_rs_pci_transition(&gpu, true, false) == -EIO && gpu.enables == 0);
    }
    /* A quarantined GPU is disconnected either way: its kept memory is retried even if BAR1 cannot be restored. */
    after_reset();
    write_error_at = CTRL;
    quarantined = true;
    CHECK(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_DISCONNECT && cleanups == 1 && straps_untouched());
    quarantined = false;
    /* Neither does a recovery that fails. The device keeps decoding while an access may still be running. */
    bus_master_error = -EIO;
    for (int drains = 0; drains < 2; drains++) {
        after_reset();
        lease.recovery_failed = false;
        lease.enable_held = true;
        gpu.enables = 1;
        access_blocked = false;
        access_drains = drains;
        CHECK(nv_rs_aer_slot_reset(&gpu) == PCI_ERS_RESULT_DISCONNECT && access_blocked);
        CHECK(gpu.enables == !drains && lease.recovery_failed == drains);
        CHECK(!(config[PCI_COMMAND / 4] & PCI_COMMAND_MASTER));
    }
    printf("{\"turing_bar1_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
