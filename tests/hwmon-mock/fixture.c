/* Host-fixture behavioral tests for kernel-open/nvidia/hwmon_adapter.c.
 * Exercises the freshness semantics of the corrected implementation
 * without a GPU or a loaded module: successful equal temperatures, first
 * and repeated acquisition errors, partial samples without temperature,
 * recovery, passive-mirror expiry, cold retry throttling, a concurrent
 * mirror publication racing a failed poll, and preservation of static
 * limit attributes.
 *
 * Build (host):  cc -std=gnu11 -Itests/hwmon-mock tests/hwmon-mock/fixture.c -o hwmon-fixture
 * Run:           ./hwmon-fixture
 */
#include <stdio.h>

#include "linux/linux_mock.h"
#include "../../kernel-open/nvidia/hwmon_adapter.c"

static struct hwmon_device_mock mock_hwmon;
static struct device mock_dev;
#if IS_ENABLED(CONFIG_HWMON)
static struct nv_rs_hwmon_sample mock_sample;
static int mock_poll_rc;
static int mock_poll_calls;
static int mock_poll_publishes;        /* fresh mirror temperature inside the poll */
static int mock_poll_publishes_limits; /* limits-only mirror inside the poll */
static int mock_poll_publishes_power;  /* power-only mirror inside the poll */
static int mock_fail_with_data;        /* failed poll still fills the sample */
static void (*mock_on_unregister)(void);
static void (*mock_on_poll)(void);

static int mock_rmapi_lock_calls;
static int mock_rmapi_lock_depth;
static int mock_rmapi_trylock_calls;
static int mock_rmapi_trylock_fail;
static int mock_rusd_read_calls;
static int mock_rusd_read_rc;
static struct nv_rs_hwmon_sample mock_rusd_sample;
static u64 mock_rusd_ts;
static int mock_rusd_ts_auto_bump;
static u64 mock_rusd_cap_ts;
static u8 mock_rusd_power_src;
static void (*mock_on_rusd_read)(void);
static void (*mock_on_rmapi_lock)(void);
static void (*mock_on_rmapi_trylock)(void);
static int mock_disarm_rusd_calls;
static int mock_disarm_rusd_rc;
static u32 mock_disarm_rusd_last_gpu;
static int mock_volt_poll_calls;
static int mock_volt_poll_rc;
static u32 mock_volt_mv;
static void (*mock_on_volt_poll)(void);
static int mock_limits_retry_calls;
static int mock_limits_retry_rc;
static u32 mock_limits_retry_temp_max_c;
static u32 mock_limits_retry_temp_crit_c;

void nv_rs_rmapi_node_lock(void)
{
    mock_rmapi_lock_calls++;
    mock_rmapi_lock_depth++;
    if (mock_on_rmapi_lock)
        mock_on_rmapi_lock();
}
int nv_rs_rmapi_node_trylock(void)
{
    mock_rmapi_trylock_calls++;
    if (mock_rmapi_trylock_fail)
        return 0;
    mock_rmapi_lock_depth++;
    if (mock_on_rmapi_trylock)
        mock_on_rmapi_trylock();
    return 1;
}
void nv_rs_rmapi_node_unlock(void) { assert(mock_rmapi_lock_depth > 0); mock_rmapi_lock_depth--; }

int nv_rs_hwmon_read_rusd_620(const void *kaddr, u32 len,
                              struct nv_rs_hwmon_sample *out,
                              u64 *stamps_out,
                              u8 *power_src_out,
                              u64 *power_cap_ts_out)
{
    int i;

    assert(kaddr != NULL && len >= 3184u && out != NULL);
    /* Lock-free fast path invariant: must NEVER hold nv_rs_rmapi_node_lock. */
    assert(mock_rmapi_lock_depth == 0);
    mock_rusd_read_calls++;
    if (mock_on_rusd_read)
        mock_on_rusd_read();
    if (mock_rusd_read_rc == 0) {
        *out = mock_rusd_sample;
        if (stamps_out) {
            if (mock_rusd_ts_auto_bump)
                mock_rusd_ts += 2;
            for (i = 0; i < NV_RS_HWMON_LIVE_COUNT; i++) {
                if (nv_rs_hwmon_channel_is_rusd(i) &&
                    (mock_rusd_sample.valid_mask & nv_rs_hwmon_live_bits[i]))
                    stamps_out[i] = mock_rusd_ts;
                else
                    stamps_out[i] = 0;
            }
        }
        if (power_src_out) {
            *power_src_out = (mock_rusd_sample.valid_mask & NV_RS_HWMON_VALID_POWER)
                             ? mock_rusd_power_src : 0;
        }
        if (power_cap_ts_out) {
            *power_cap_ts_out = (mock_rusd_sample.valid_mask & NV_RS_HWMON_VALID_POWER_CAP)
                                ? mock_rusd_cap_ts : 0;
        }
    }
    return mock_rusd_read_rc;
}

int nv_rs_ga10x_hwmon_disarm_rusd(u32 gpu_id)
{
    assert(mock_rmapi_lock_depth > 0);
    mock_disarm_rusd_calls++;
    mock_disarm_rusd_last_gpu = gpu_id;
    return mock_disarm_rusd_rc;
}

int nv_rs_ga10x_hwmon_poll_volt(u32 gpu_id, u32 *volt_mv_out)
{
    (void)gpu_id;
    assert(mock_rmapi_lock_depth > 0);
    assert(volt_mv_out != NULL);
    mock_volt_poll_calls++;
    if (mock_on_volt_poll)
        mock_on_volt_poll();
    if (mock_volt_poll_rc == 0)
        *volt_mv_out = mock_volt_mv;
    return mock_volt_poll_rc;
}

int nv_rs_ga10x_hwmon_retry_limits(u32 gpu_id)
{
    assert(mock_rmapi_lock_depth > 0);
    mock_limits_retry_calls++;
    if (mock_limits_retry_temp_max_c || mock_limits_retry_temp_crit_c)
        nv_rs_hwmon_set_limits(gpu_id, 0, mock_limits_retry_temp_max_c,
                               mock_limits_retry_temp_crit_c);
    return mock_limits_retry_rc;
}

int nv_rs_ga10x_hwmon_poll(u32 gpu_id, struct nv_rs_hwmon_sample *out)
{
    mock_poll_calls++;
    if (mock_on_poll)
        mock_on_poll();
    /* No artificial clock advance: publications made from inside the
     * poll happen in the same jiffy as the poll start, exercising the
     * per-channel publication-sequence ordering. */
    if (mock_poll_publishes) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.temp_mc = 42000;
        m.valid_mask = NV_RS_HWMON_VALID_TEMP;
        nv_rs_hwmon_update_sample(gpu_id, &m);
    }
    if (mock_poll_publishes_limits) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.power_cap_uw = 250000000u;
        m.valid_mask = NV_RS_HWMON_VALID_POWER_CAP;
        nv_rs_hwmon_update_sample(gpu_id, &m);
    }
    if (mock_poll_publishes_power) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.power_uw = 28000000u;
        m.valid_mask = NV_RS_HWMON_VALID_POWER;
        nv_rs_hwmon_update_sample(gpu_id, &m);
    }
    /* A failed acquisition carries no trustworthy sample data; the
     * fail-with-data flag models a broken provider that does. */
    if (mock_poll_rc == 0 || mock_fail_with_data)
        *out = mock_sample;
    return mock_poll_rc;
}

struct device *hwmon_device_register_with_info(struct device *dev, const char *name,
        const void *drvdata, const struct hwmon_chip_info *chip,
        const struct attribute_group *const *groups)
{
    (void)name; (void)chip; (void)groups;
    mock_hwmon.registered = 1;
    dev_set_drvdata(dev, (void *)drvdata);
    return (struct device *)&mock_hwmon;
}

void hwmon_device_unregister(struct device *hwmon)
{
    (void)hwmon;
    if (mock_on_unregister)
        mock_on_unregister();
    mock_hwmon.registered = 0;
}

static long read_temp(void)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_input, 0, &val);
    return rc ? rc : val;
}

static long read_power(void)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_power, hwmon_power_average, 0, &val);
    return rc ? rc : val;
}

static long read_temp_max(void)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_max, 0, &val);
    return rc ? rc : val;
}

static long read_temp_crit(void)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_crit, 0, &val);
    return rc ? rc : val;
}

static long read_power_cap(void)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_power, hwmon_power_cap, 0, &val);
    return rc ? rc : val;
}

static long read_volt(void)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 0, &val);
    return rc ? rc : val;
}

static void sample_temp(int mc)
{
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.temp_mc = mc;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
}

static void sample_power_only(void)
{
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.power_uw = 28000000u;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_POWER;
}

static void reset_slot(void)
{
    memset(&mock_dev, 0, sizeof(mock_dev));
    mock_jiffies = 1000;
    mock_poll_rc = 0;
    mock_poll_calls = 0;
    mock_poll_publishes = 0;
    mock_poll_publishes_limits = 0;
    mock_poll_publishes_power = 0;
    mock_fail_with_data = 0;
    mock_on_unregister = NULL;
    mock_on_poll = NULL;
    mock_rmapi_lock_calls = 0;
    mock_rmapi_lock_depth = 0;
    mock_rmapi_trylock_calls = 0;
    mock_rmapi_trylock_fail = 0;
    mock_rusd_read_calls = 0;
    mock_rusd_read_rc = 0;
    memset(&mock_rusd_sample, 0, sizeof(mock_rusd_sample));
    mock_rusd_ts = 100;
    mock_rusd_ts_auto_bump = 1;
    mock_rusd_cap_ts = 200;
    mock_rusd_power_src = 1;
    mock_on_rusd_read = NULL;
    mock_on_rmapi_lock = NULL;
    mock_on_rmapi_trylock = NULL;
    mock_disarm_rusd_calls = 0;
    mock_disarm_rusd_rc = 0;
    mock_disarm_rusd_last_gpu = 0;
    mock_pr_warn_calls = 0;
    nv_rs_hwmon_exit();
    mock_set_hwmon_poll_ms(500);
    nv_rs_hwmon_init();
    mock_volt_poll_calls = 0;
    mock_volt_poll_rc = 0;
    mock_volt_mv = 0;
    mock_on_volt_poll = NULL;
    mock_limits_retry_calls = 0;
    mock_limits_retry_rc = 0;
    mock_limits_retry_temp_max_c = 0;
    mock_limits_retry_temp_crit_c = 0;
    sample_temp(40000);
}

static int failures;

#define CHECK(cond, what)                                                     \
    do {                                                                      \
        if (cond) {                                                           \
            printf("PASS %s\n", what);                                        \
        } else {                                                              \
            printf("FAIL %s\n", what);                                        \
            failures++;                                                       \
        }                                                                     \
    } while (0)

static void test_successful_equal_temperatures(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 1) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "first successful acquisition");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "equal consecutive temperature stays valid");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_first_read_error_and_recovery(void)
{
    reset_slot();
    mock_poll_rc = -5;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 2) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "first failed poll reports -ENODATA immediately");
    mock_poll_rc = 0;
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "recovery after a failed poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_repeated_read_errors(void)
{
    reset_slot();
    mock_poll_rc = -5;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 3) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "first error");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "repeated error");
    mock_jiffies += 1000;
    CHECK(read_power() == -ENODATA, "other live channels invalidated too");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_partial_sample_without_temperature(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 4) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline temperature");
    mock_jiffies += 1000;
    sample_power_only();
    CHECK(read_power() == 28000000, "power from partial sample");
    CHECK(read_temp() == -ENODATA, "missing temperature invalidates the channel");
    mock_jiffies += 1000;
    sample_temp(41000);
    CHECK(read_temp() == 41000, "temperature recovers");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_passive_mirror_expiry(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 5) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(5, &m);
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "mirror reading within the maximum age");
    mock_jiffies += 6000;
    CHECK(read_temp() == -ENODATA, "mirror reading expires past the maximum age");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_cold_retry_throttling(void)
{
    reset_slot();
    mock_poll_rc = -5;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 6) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "cold first failure");
    CHECK(mock_poll_calls == 1, "one attempt so far");
    CHECK(read_temp() == -ENODATA, "immediate retry is throttled");
    CHECK(mock_poll_calls == 1, "no new attempt inside the rate-limit window");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "retry after the window");
    CHECK(mock_poll_calls == 2, "attempt count advanced exactly once");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_concurrent_mirror_beats_failed_poll(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 7) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes = 1;
    mock_poll_rc = -5;
    CHECK(read_temp() == 42000, "fresher mirror sample survives the failed poll");
    mock_poll_publishes = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_static_limits_survive_failures(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 8) == 0, "register");
    nv_rs_hwmon_set_limits(8, 250000, 90, 100);
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline temperature");
    mock_poll_rc = -5;
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "live temperature invalidated");
    CHECK(read_temp_max() == 90000, "static temp_max preserved");
    CHECK(read_temp_crit() == 100000, "static temp_crit preserved");
    CHECK(read_power_cap() == 250000000, "static power_cap preserved");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_limits_only_mirror_does_not_suppress_invalidation(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 9) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes_limits = 1;
    mock_poll_rc = -5;
    CHECK(read_temp() == -ENODATA, "limits-only publication cannot suppress invalidation");
    CHECK(read_power_cap() == 250000000, "the limits publication itself landed");
    mock_poll_publishes_limits = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_temp1_label_selection(void)
{
    struct pci_dev mock_pci;
    const char *label = NULL;
    int rc;

    memset(&mock_pci, 0, sizeof(mock_pci));
    CHECK(strcmp(nv_rs_hwmon_label_for(PCI_VENDOR_ID_NVIDIA, 0x15f8),
                 "PH400 live TSENSE") == 0,
          "PH400 (Tesla P100 PCIe 16GB) gets its live-TSENSE label");
    CHECK(strcmp(nv_rs_hwmon_label_for(PCI_VENDOR_ID_NVIDIA, 0x25b2),
                 "nvdriver live TSENSE") == 0,
          "other NVIDIA boards get the generic label");
    CHECK(strcmp(nv_rs_hwmon_label_for(0x1234, 0x15f8),
                 "nvdriver live TSENSE") == 0,
          "a non-NVIDIA vendor never gets the PH400 label");
    CHECK(nv_rs_hwmon_label(&mock_dev) != NULL &&
          strcmp(nv_rs_hwmon_label(&mock_dev), "nvdriver live TSENSE") == 0,
          "a non-PCI device gets the generic label");
    mock_pci.vendor = PCI_VENDOR_ID_NVIDIA;
    mock_pci.device = 0x15f8;
    mock_pci.dev.is_pci = 1;
    mock_pci.dev.pci = &mock_pci;
    CHECK(strcmp(nv_rs_hwmon_label(&mock_pci.dev), "PH400 live TSENSE") == 0,
          "a PCI PH400 device resolves the PH400 label");
    mock_pci.device = 0x25b2;
    CHECK(strcmp(nv_rs_hwmon_label(&mock_pci.dev), "nvdriver live TSENSE") == 0,
          "a PCI non-PH400 device resolves the generic label");
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 30) == 0, "register");
    rc = nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 0, &label);
    CHECK(rc == 0 && label && strcmp(label, "nvdriver live TSENSE") == 0,
          "read_string serves the registered slot label");
    rc = nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_input, 0, &label);
    CHECK(rc == -EOPNOTSUPP, "read_string refuses non-label attributes");
    rc = nv_rs_hwmon_read_string(&mock_dev, hwmon_power, hwmon_power_cap, 0, &label);
    CHECK(rc == -EOPNOTSUPP, "read_string refuses non-temperature types");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_temperature_age_is_independent_of_other_telemetry(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 10) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(10, &m);
    mock_jiffies += 1000;
    memset(&m, 0, sizeof(m));
    m.power_cap_uw = 250000000u;
    m.valid_mask = NV_RS_HWMON_VALID_POWER_CAP;
    nv_rs_hwmon_update_sample(10, &m);
    CHECK(read_temp() == 40000, "limits-only publication leaves temperature readable");
    mock_jiffies += 1600;
    CHECK(read_temp() == -ENODATA, "temperature expired by its own age, bit still set");
    CHECK(read_power_cap() == 250000000, "limits publication unaffected");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_unsupported_polling_keeps_bounded_mirror_and_recovers(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 11) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(11, &m);
    mock_poll_rc = -ENODEV;
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "recent mirror sample retained on ENODEV");
    CHECK(mock_poll_calls == 1, "one unsupported attempt");
    mock_jiffies += 500;
    CHECK(read_temp() == 40000, "mirror sample retained within its age bound");
    CHECK(mock_poll_calls == 2, "unsupported provider is retried, not latched");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "mirror expiry still applies without fresh publications");
    mock_poll_rc = 0;
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "recovery once the provider appears");
    CHECK(mock_poll_calls == 4, "active poll resumed");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_mark_polled_never_claims_temperature_freshness(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 12) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(12, &m);
    mock_jiffies += 300;
    nv_rs_hwmon_mark_polled(12);
    mock_jiffies += 2000;
    CHECK(read_temp() == -ENODATA, "mark_polled does not refresh temperature age");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_failed_poll_ignores_untrusted_sample_bits(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 13) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_rc = -5;
    mock_fail_with_data = 1;
    CHECK(read_temp() == -ENODATA, "untrusted bits on failure cannot keep temperature alive");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_mirror_is_incremental(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 14) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(14, &m);
    mock_jiffies += 500;
    memset(&m, 0, sizeof(m));
    m.power_uw = 28000000u;
    m.valid_mask = NV_RS_HWMON_VALID_POWER;
    nv_rs_hwmon_update_sample(14, &m);
    CHECK(read_temp() == 40000, "unrelated mirror update keeps temperature valid");
    CHECK(read_power() == 28000000, "the incremental power update landed");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_non_temp_mirror_does_not_block_poll_temperature(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 15) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes_power = 1;
    CHECK(read_temp() == 40000, "power-only mirror cannot suppress the polled temperature");
    mock_poll_publishes_power = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_poll_stale_temp_does_not_overwrite_newer_mirror_temp(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 16) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "baseline");
    mock_jiffies += 1000;
    mock_poll_publishes = 1;   /* same-jiffy mirror temp 42000 during the poll */
    sample_temp(41000);        /* the poll result itself carries 41000 */
    CHECK(read_temp() == 42000, "same-jiffy mirror temperature wins over the poll result");
    mock_poll_publishes = 0;
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_static_limits_arrive_via_successful_polls(void)
{
    reset_slot();
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.temp_mc = 40000;
    mock_sample.temp_max_mc = 90000;
    mock_sample.temp_crit_mc = 100000;
    mock_sample.power_cap_uw = 250000000u;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP |
                             NV_RS_HWMON_VALID_TEMP_MAX |
                             NV_RS_HWMON_VALID_TEMP_CRIT |
                             NV_RS_HWMON_VALID_POWER_CAP;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 17) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "live temperature from the poll");
    CHECK(read_temp_max() == 90000, "temp_max published by the poll provider");
    CHECK(read_temp_crit() == 100000, "temp_crit published by the poll provider");
    CHECK(read_power_cap() == 250000000, "power_cap published by the poll provider");
    mock_poll_rc = -5;
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "failed poll invalidates live data");
    CHECK(read_temp_max() == 90000, "static limits survive the failed poll");
    CHECK(read_power_cap() == 250000000, "power_cap survives the failed poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_long_poll_interval_honors_request_and_exposes_expiry(void)
{
    reset_slot();
    mock_set_hwmon_poll_ms(60000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 18) == 0, "register");
    mock_jiffies += 61000;
    CHECK(read_temp() == 40000, "baseline acquisition after the cold-start window");
    CHECK(mock_poll_calls == 1, "one poll");
    mock_jiffies += 3000;
    CHECK(read_temp() == -ENODATA, "expired cache reports -ENODATA inside a long window");
    CHECK(mock_poll_calls == 1, "requested minimum interval is honored, not clamped");
    mock_jiffies += 58000;
    CHECK(read_temp() == 40000, "next eligible poll refreshes");
    CHECK(mock_poll_calls == 2, "poll advanced after the configured window");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_intermediate_poll_interval_returns_enodata_then_recovers(void)
{
    reset_slot();
    mock_set_hwmon_poll_ms(1000);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 19) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "acquisition");
    mock_jiffies += 500;
    CHECK(read_temp() == 40000, "fresh inside the interval and the age bound");
    CHECK(mock_poll_calls == 1, "no poll inside the requested window");
    mock_jiffies += 2000;
    CHECK(read_temp() == 40000, "expiry triggers a poll at the next eligible read");
    CHECK(mock_poll_calls == 2, "poll advanced exactly once");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static void test_default_interval_never_starves_a_healthy_provider(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 19) == 0, "register");
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "first acquisition");
    CHECK(mock_poll_calls == 1, "one poll so far");
    mock_jiffies += 400;
    CHECK(read_temp() == 40000, "reading inside the poll window stays valid");
    CHECK(mock_poll_calls == 1, "no poll inside the rate-limit window");
    mock_jiffies += 200;
    CHECK(read_temp() == 40000, "next window re-polls and stays fresh");
    CHECK(mock_poll_calls == 2, "poll advanced exactly once");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_cold_start_acquires_immediately(void)
{
    reset_slot();
    mock_jiffies = 100; /* before the poll interval elapses since boot */
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 20) == 0, "register");
    CHECK(read_temp() == 40000, "first read acquires immediately, no sentinel throttle");
    CHECK(mock_poll_calls == 1, "exactly one poll");
    CHECK(read_temp() == 40000, "fresh reading served");
    CHECK(mock_poll_calls == 1, "no second poll inside the window");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void test_stale_and_dormant_channels_never_serve_beyond_the_bound(void)
{
    struct nv_rs_hwmon_sample m;

    reset_slot();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 20) == 0, "register");
    memset(&m, 0, sizeof(m));
    m.temp_mc = 40000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(20, &m);
    mock_jiffies += 100;
    CHECK(read_temp() == 40000, "fresh reading");
    mock_jiffies += 4000;
    CHECK(read_temp() == -ENODATA, "observed expiry invalidates the channel");
    mock_jiffies += 9223372036854775808UL; /* a huge dormant offset */
    CHECK(read_temp() == -ENODATA, "cleared channel cannot revive after a dormant period");
    nv_rs_hwmon_update_sample(20, &m);
    CHECK(read_temp() == 40000, "a new publication restores the channel");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
}

static long drain_read_rc;
static u32 drain_seen_gpu_id;

static void drain_probe_callback(void)
{
    const struct nv_rs_hwmon_slot *slot = dev_get_drvdata(&mock_dev);
    struct nv_rs_hwmon_sample m;

    drain_seen_gpu_id = slot ? READ_ONCE(slot->gpu_id) : 0;
    /* Concurrent sysfs read during hwmon_device_unregister() must skip polling. */
    drain_read_rc = read_temp();
    /* Concurrent mirror publication must also ignore removing slots. */
    memset(&m, 0, sizeof(m));
    m.temp_mc = 45000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP;
    nv_rs_hwmon_update_sample(21, &m);
}

static void test_unregister_drain_skips_poll_and_keeps_gpu_id(void)
{
    const struct nv_rs_hwmon_slot *slot;

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 21) == 0, "register drain slot");
    slot = dev_get_drvdata(&mock_dev);
    drain_read_rc = 0;
    drain_seen_gpu_id = 0;
    mock_on_unregister = drain_probe_callback;
    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_on_unregister = NULL;

    CHECK(drain_seen_gpu_id == 21, "gpu_id stays non-zero until hwmon_device_unregister finishes");
    CHECK(mock_poll_calls == 0, "in-flight read during unregister does not poll");
    CHECK(drain_read_rc == -ENODATA, "removing slot read returns -ENODATA without stale data");
    CHECK(slot->gpu_id == 0 && !slot->in_use, "slot released cleanly after unregister drain");
}

static void mark_removing_during_poll(void)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(&mock_dev);

    if (slot)
        WRITE_ONCE(slot->removing, true);
}

static void test_removal_during_failing_poll_returns_enodata(void)
{
    struct nv_rs_hwmon_slot *slot;

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 22) == 0, "register mid-poll slot");
    slot = dev_get_drvdata(&mock_dev);
    mock_jiffies += 1000;
    CHECK(read_temp() == 40000, "initial cached reading valid");

    mock_jiffies += 600;
    mock_poll_rc = -5;
    mock_on_poll = mark_removing_during_poll;
    CHECK(read_temp() == -ENODATA, "failing poll during removal returns -ENODATA");
    mock_on_poll = NULL;
    CHECK((atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_TEMP) == 0,
          "failing poll during removal invalidates valid_mask");
    WRITE_ONCE(slot->removing, false);
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

struct mock_custom_ctx {
    u32 expected_magic;
    int rc;
    int calls;
    u32 gpc_mhz;
    int publish_mirror_gpc;
    int mark_removing;
    struct nv_rs_hwmon_slot *slot;
};

static int mock_custom_poll_fn(void *cookie, struct nv_rs_hwmon_sample *out)
{
    struct mock_custom_ctx *ctx = (struct mock_custom_ctx *)cookie;

    assert(ctx && ctx->expected_magic == 0x564f4c54U);
    assert(mock_rmapi_lock_depth == 0);
    ctx->calls++;
    if (ctx->mark_removing && ctx->slot)
        WRITE_ONCE(ctx->slot->removing, true);
    if (ctx->publish_mirror_gpc) {
        struct nv_rs_hwmon_sample m;
        memset(&m, 0, sizeof(m));
        m.gpc_mhz = 905;
        m.valid_mask = NV_RS_HWMON_VALID_GPC_CLK;
        nv_rs_hwmon_update_sample(23, &m);
    }
    if (ctx->rc != 0)
        return ctx->rc;
    memset(out, 0, sizeof(*out));
    out->gpc_mhz = ctx->gpc_mhz;
    out->temp_max_mc = 95000;
    out->temp_crit_mc = 105000;
    out->power_cap_uw = 15000000ULL;
    out->valid_mask = NV_RS_HWMON_VALID_GPC_CLK |
                      NV_RS_HWMON_VALID_TEMP_MAX |
                      NV_RS_HWMON_VALID_TEMP_CRIT |
                      NV_RS_HWMON_VALID_POWER_CAP;
    return 0;
}

static long read_gpc_clock_mhz(void)
{
    char buf[64];
    ssize_t rc = gpc_clock_mhz_show(&mock_dev, &dev_attr_gpc_clock_mhz, buf);
    long v = 0;
    int i = 0;

    if (rc < 0)
        return (long)rc;
    while (buf[i] >= '0' && buf[i] <= '9') {
        v = v * 10 + (buf[i] - '0');
        i++;
    }
    return v;
}

static void test_custom_poll_callback_live_gpc_clock(void)
{
    struct mock_custom_ctx ctx;
    struct nv_rs_hwmon_slot *slot;
    struct nv_rs_hwmon_sample m;

    reset_slot();
    memset(&ctx, 0, sizeof(ctx));
    ctx.expected_magic = 0x564f4c54U;
    ctx.rc = 0;
    ctx.gpc_mhz = 675;

    CHECK(nv_rs_hwmon_register_dev_poll(&mock_dev, 23, mock_custom_poll_fn, &ctx) == 0,
          "register_dev_poll with custom callback");
    slot = dev_get_drvdata(&mock_dev);
    ctx.slot = slot;
    CHECK(slot && slot->poll_fn == mock_custom_poll_fn && slot->poll_cookie == &ctx,
          "slot stores poll_fn and poll_cookie before sysfs reads");

    mock_jiffies += 1000;
    CHECK(read_gpc_clock_mhz() == 675, "custom poll_fn serves live gpc_clock_mhz");
    CHECK(mock_rmapi_lock_calls == 0 && mock_poll_calls == 0,
          "custom poll_fn bypasses rmapi_node_lock and ga10x poll");
    CHECK(read_temp_max() == 95000, "custom poll_fn populates temp_max");
    CHECK(read_temp_crit() == 105000, "custom poll_fn populates temp_crit");
    CHECK(read_power_cap() == 15000000, "custom poll_fn populates power_cap");
    CHECK(read_temp() == -ENODATA, "unpopulated live temp channel stays -ENODATA");
    CHECK(ctx.calls == 1, "one custom poll inside rate-limit window");

    /* Rate-limit skips second poll within 500 ms, then updates on next window. */
    mock_jiffies += 200;
    ctx.gpc_mhz = 1377;
    CHECK(read_gpc_clock_mhz() == 675 && ctx.calls == 1, "cached inside rate-limit window");
    mock_jiffies += 400;
    CHECK(read_gpc_clock_mhz() == 1377 && ctx.calls == 2, "refreshes after rate-limit window");

    /* -ENODATA invalidates gpc_clock_mhz while preserving static limits. */
    mock_jiffies += 600;
    ctx.rc = -ENODATA;
    CHECK(read_gpc_clock_mhz() == -ENODATA, "-ENODATA invalidates live gpc_clock_mhz");
    CHECK(read_temp_max() == 95000 && read_power_cap() == 15000000,
          "static limits preserved across -ENODATA");

    /* -ENODEV preserves recent mirror publication within its age bound. */
    memset(&m, 0, sizeof(m));
    m.gpc_mhz = 828;
    m.valid_mask = NV_RS_HWMON_VALID_GPC_CLK;
    nv_rs_hwmon_update_sample(23, &m);
    mock_jiffies += 600;
    ctx.rc = -ENODEV;
    CHECK(read_gpc_clock_mhz() == 828, "-ENODEV retains recent mirror sample");

    /* Concurrent same-jiffy mirror publication beats failing custom poll. */
    mock_jiffies += 600;
    ctx.rc = -5;
    ctx.publish_mirror_gpc = 1;
    CHECK(read_gpc_clock_mhz() == 905, "same-jiffy mirror beats failing custom poll");
    ctx.publish_mirror_gpc = 0;

    /* Removal during failing custom poll invalidates live mask and returns -ENODATA. */
    mock_jiffies += 600;
    ctx.rc = -5;
    ctx.mark_removing = 1;
    CHECK(read_gpc_clock_mhz() == -ENODATA, "removal during failing custom poll returns -ENODATA");
    CHECK((atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_GPC_CLK) == 0,
          "removal during failing custom poll invalidates valid_mask");
    ctx.mark_removing = 0;
    WRITE_ONCE(slot->removing, false);

    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(slot->poll_fn == NULL && slot->poll_cookie == NULL && !slot->in_use,
          "unregister drains poll_lock and clears poll_fn/poll_cookie before freeing slot");
}

static int saw_rusd_lock_held;
static void verify_rusd_lock_during_read(void)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(&mock_dev);
    if (slot && slot->rusd_lock.locked)
        saw_rusd_lock_held = 1;
}

static void test_rusd_lock_free_fast_path_and_volt_trylock(void)
{
    static const u64 fake_rusd_buf[400]; /* >= 3184 bytes, 8-byte aligned */
    char buf[64];

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 40) == 0, "register rusd slot");
    CHECK(nv_rs_hwmon_poll_enabled(), "poll_enabled reflects default hwmon_poll_ms");

    /* Attach RUSD coherent mapping: an invalid/uninitialized snapshot (valid_mask=0)
     * returns -ENODATA lock-free and leaves rusd_obs_valid=false so the next valid
     * snapshot still requires fresh producer progress before publishing. */
    nv_rs_hwmon_attach_rusd(40, fake_rusd_buf, 3184u, true);
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "uninitialized RUSD returns -ENODATA");
    CHECK(mock_rusd_read_calls == 1 && mock_rmapi_lock_calls == 0 && mock_poll_calls == 0,
          "RUSD fast path takes zero rmapi_node_lock and zero ga10x_hwmon_poll calls");

    /* Populate all 8 RUSD channels + static thermal limits: first valid observation
     * after an invalid observation records a baseline (-ENODATA), an unchanged stamp
     * stays -ENODATA, and producer progress within 2 s publishes lock-free. */
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP |
                                  NV_RS_HWMON_VALID_POWER |
                                  NV_RS_HWMON_VALID_POWER_CAP |
                                  NV_RS_HWMON_VALID_GPC_CLK |
                                  NV_RS_HWMON_VALID_MEM_CLK |
                                  NV_RS_HWMON_VALID_GPU_UTIL |
                                  NV_RS_HWMON_VALID_MEM_UTIL |
                                  NV_RS_HWMON_VALID_PSTATE;
    mock_rusd_sample.temp_mc = 46250;
    mock_rusd_sample.power_uw = 16090000ULL;
    mock_rusd_sample.power_cap_uw = 450000000ULL;
    mock_rusd_sample.gpc_mhz = 2520;
    mock_rusd_sample.mem_mhz = 10501;
    mock_rusd_sample.gpu_util_pct = 0;
    mock_rusd_sample.mem_util_pct = 17;
    mock_rusd_sample.pstate = 8;
    nv_rs_hwmon_set_limits(40, 0, 84, 92);

    mock_rusd_ts_auto_bump = 0;
    mock_jiffies += 600;
    saw_rusd_lock_held = 0;
    mock_on_rusd_read = verify_rusd_lock_during_read;
    CHECK(read_temp() == -ENODATA, "first valid read after invalid RUSD observation records baseline");
    CHECK(saw_rusd_lock_held == 1, "rusd_lock is held across nv_rs_hwmon_read_rusd_620");
    mock_on_rusd_read = NULL;
    mock_jiffies += 600;
    CHECK(read_temp() == -ENODATA, "unchanged producer stamp after invalid observation stays -ENODATA");

    mock_rusd_ts_auto_bump = 1;
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "RUSD temp1_input in mC");
    CHECK(read_power() == 16090000L, "RUSD power1_average in uW");
    CHECK(read_power_cap() == 450000000L, "RUSD power1_cap in uW");
    CHECK(read_temp_max() == 84000, "static temp1_max preserved");
    CHECK(read_temp_crit() == 92000, "static temp1_crit preserved");
    CHECK(read_gpc_clock_mhz() == 2520, "RUSD gpc_clock_mhz");
    CHECK(mem_clock_mhz_show(&mock_dev, &dev_attr_mem_clock_mhz, buf) > 0 &&
          strcmp(buf, "10501\n") == 0, "RUSD mem_clock_mhz");
    CHECK(gpu_util_pct_show(&mock_dev, &dev_attr_gpu_util_pct, buf) > 0 &&
          strcmp(buf, "0\n") == 0, "RUSD gpu_util_pct allows 0%");
    CHECK(mem_util_pct_show(&mock_dev, &dev_attr_mem_util_pct, buf) > 0 &&
          strcmp(buf, "17\n") == 0, "RUSD mem_util_pct");
    CHECK(pstate_show(&mock_dev, &dev_attr_pstate, buf) > 0 &&
          strcmp(buf, "P8\n") == 0, "RUSD pstate");
    CHECK(mock_rmapi_lock_calls == 0 && mock_poll_calls == 0 && mock_rmapi_trylock_calls == 0,
          "reading all 10 non-volt channels never touches rmapi_node_lock or trylock");

    /* Reading in0_input uses non-blocking trylock; contended trylock never blocks. */
    mock_volt_mv = 865;
    mock_rmapi_trylock_fail = 1;
    CHECK(read_volt() == -ENODATA, "contended trylock returns -ENODATA without blocking");
    CHECK(mock_rmapi_lock_calls == 0 && mock_rmapi_trylock_calls == 1 && mock_volt_poll_calls == 0,
          "contended volt poll skips RPC cleanly");

    /* Uncontended trylock populates in0_input, and subsequent RUSD refresh preserves it. */
    mock_rmapi_trylock_fail = 0;
    CHECK(read_volt() == 865, "uncontended volt poll returns mV");
    CHECK(mock_volt_poll_calls == 1 && mock_rmapi_lock_calls == 0,
          "volt poll uses trylock only");
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "subsequent RUSD refresh succeeds");
    mock_rmapi_trylock_fail = 1; /* block new volt poll to prove cached volt survived RUSD */
    CHECK(read_volt() == 865, "RUSD refresh does not wipe valid cached in0_input");
    mock_rmapi_trylock_fail = 0;

    /* Detach clears live channels, power1_cap, and static thermal limits across handoff. */
    nv_rs_hwmon_detach_rusd(40);
    CHECK(read_temp() == -ENODATA, "detach invalidated temp1_input");
    CHECK(read_power() == -ENODATA, "detach invalidated remaining live channels");
    CHECK(read_power_cap() == -ENODATA, "detach invalidated RUSD power1_cap");
    CHECK(read_temp_max() == -ENODATA, "detach invalidated static temp1_max across handoff");
    CHECK(read_temp_crit() == -ENODATA, "detach invalidated static temp1_crit across handoff");

    /* Re-attach requires fresh producer progress within 2 s before publishing. */
    nv_rs_hwmon_attach_rusd(40, fake_rusd_buf, 3184u, true);
    CHECK(read_temp() == -ENODATA, "first read after attach establishes baseline without serving unproven snapshot");
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "re-attach publishes once producer advances within 2 s window");

    /* Power source block switch (avg -> inst): different timestamp on a different block
     * must reset baseline and require fresh progress on the new block before publishing. */
    mock_rusd_ts_auto_bump = 0;
    mock_rusd_power_src = 2; /* switched to instPowerUsage fallback */
    mock_rusd_ts += 2;       /* inst block has a different (possibly stale) timestamp */
    mock_jiffies += 600;
    CHECK(read_power() == -ENODATA, "power source block switch resets baseline instead of treating diff ts as progress");
    mock_jiffies += 600;
    CHECK(read_power() == -ENODATA, "stalled fallback power block stays -ENODATA");
    mock_rusd_ts += 2;       /* fallback block itself advances within 2 s */
    mock_jiffies += 600;
    CHECK(read_power() == 16090000L, "fallback power block publishes once it advances");
    mock_rusd_power_src = 1;
    mock_rusd_ts_auto_bump = 1;

    /* Supported long hwmon_poll_ms (>= 2000 ms): lightweight RUSD observations still run
     * within the 2 s window so healthy RUSD data publishes without extending served-age. */
    mock_set_hwmon_poll_ms(2000);
    mock_jiffies += 5000; /* simulate idle gap */
    CHECK(read_temp() == -ENODATA, "hwmon_poll_ms=2000 after gap records baseline");
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "hwmon_poll_ms=2000 publishes healthy RUSD on second observation within 2 s");
    mock_set_hwmon_poll_ms(500);

    /* Producer timestamp freshness: equal values stay valid while producer timestamp
     * advances, but a frozen RUSD timestamp expires past 2 s from obs_jiffies and
     * recovers immediately once producer advances again. */
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "equal temp stays fresh when RUSD producer ts advances");
    mock_rusd_ts_auto_bump = 0; /* freeze GSP producer timestamp */
    mock_jiffies += 1000;
    CHECK(read_temp() == 46250, "frozen RUSD ts still valid within 2 s of obs_jiffies");
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "frozen RUSD ts expires to -ENODATA past 2 s bound");
    mock_jiffies += 600;
    CHECK(read_temp() == -ENODATA, "frozen RUSD ts stays -ENODATA until producer advances");
    mock_rusd_ts += 2; /* GSP publishes a fresh snapshot */
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "advancing RUSD producer ts recovers immediately");

    /* Delayed observation gap (>= 2 s idle): a changed timestamp alone cannot prove
     * freshness; require fresh producer progress within 2 s before serving. */
    mock_rusd_ts += 2; /* firmware wrote B right after last read, then stalled */
    mock_jiffies += 5000;
    CHECK(read_temp() == -ENODATA, "delayed observation after >= 2 s gap refuses unproven snapshot");
    mock_jiffies += 600;
    CHECK(read_temp() == -ENODATA, "stalled producer stays -ENODATA after gap baseline");
    mock_rusd_ts += 2; /* firmware advances to C within 2 s of baseline */
    mock_jiffies += 600;
    CHECK(read_temp() == 46250, "fresh producer progress after gap recovers immediately");
    mock_rusd_ts_auto_bump = 1;

    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static long read_temp_ch(int channel)
{
    long v = -999999;
    int rc = nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_input, channel, &v);
    return rc ? rc : v;
}

static void test_hotspot_and_vram_temp_channels(void)
{
    const char *label = NULL;
    long v = 0;
    struct nv_rs_hwmon_sample m;

    CHECK(sizeof(struct nv_rs_hwmon_sample) == 120, "nv_rs_hwmon_sample is 120 bytes");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_input, 1) == 0444,
          "temp2_input is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_label, 1) == 0444,
          "temp2_label is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_max, 1) == 0,
          "temp2_max stays hidden");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_input, 2) == 0444,
          "temp3_input is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_label, 2) == 0444,
          "temp3_label is visible");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_temp, hwmon_temp_input, 3) == 0,
          "temp4_input stays hidden");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_power, hwmon_power_average, 1) == 0,
          "power2 stays hidden");

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 31) == 0, "register hotspot/mem slot");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 1, &label) == 0 &&
          strcmp(label, "hotspot") == 0,
          "temp2_label is hotspot");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 2, &label) == 0 &&
          strcmp(label, "mem") == 0,
          "temp3_label is mem");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_temp, hwmon_temp_label, 3, &label) == -EOPNOTSUPP,
          "temp4_label refused");

    /* Single poll serves edge, hotspot, and VRAM junction together. */
    mock_sample.temp_mc = 64500;
    mock_sample.temp_hotspot_mc = 79250;
    mock_sample.temp_mem_mc = 86000;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP |
                             NV_RS_HWMON_VALID_TEMP_HOTSPOT |
                             NV_RS_HWMON_VALID_TEMP_MEM;
    mock_poll_rc = 0;
    CHECK(read_temp_ch(0) == 64500, "temp1_input serves edge temp");
    CHECK(read_temp_ch(1) == 79250, "temp2_input serves hotspot temp");
    CHECK(read_temp_ch(2) == 86000, "temp3_input serves mem junction temp");
    CHECK(mock_poll_calls == 1, "all three temp channels served from one poll");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_max, 1, &v) == -EOPNOTSUPP,
          "temp2_max read returns -EOPNOTSUPP");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_temp, hwmon_temp_input, 3, &v) == -EINVAL,
          "temp4_input read returns -EINVAL");

    /* Partial poll without VRAM channel invalidates temp3 while keeping edge/hotspot. */
    mock_jiffies += 600;
    mock_sample.temp_mc = 66000;
    mock_sample.temp_hotspot_mc = 81000;
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_TEMP_HOTSPOT;
    CHECK(read_temp_ch(0) == 66000, "edge updates on partial poll");
    CHECK(read_temp_ch(1) == 81000, "hotspot updates on partial poll");
    CHECK(read_temp_ch(2) == -ENODATA, "absent mem sensor returns -ENODATA");

    /* Passive mirror mode (hwmon_poll_ms=0): temp2 and temp3 expire independently. */
    mock_set_hwmon_poll_ms(0);
    memset(&m, 0, sizeof(m));
    m.temp_hotspot_mc = 77000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP_HOTSPOT;
    nv_rs_hwmon_update_sample(31, &m);
    mock_jiffies += 1500;
    memset(&m, 0, sizeof(m));
    m.temp_mem_mc = 84000;
    m.valid_mask = NV_RS_HWMON_VALID_TEMP_MEM;
    nv_rs_hwmon_update_sample(31, &m);
    mock_jiffies += 1000; /* hotspot age=2500ms (expired), mem age=1000ms (fresh) */
    CHECK(read_temp_ch(1) == -ENODATA, "expired mirror hotspot returns -ENODATA");
    CHECK(read_temp_ch(2) == 84000, "fresher mirror mem remains valid");

    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static long concurrent_rusd_temp_result;
static long concurrent_limit_read_result;
static long concurrent_volt_read_result;
static void read_temp_during_volt_rpc(void)
{
    /* Temporarily drop rmapi lock depth to simulate another thread calling read_temp(),
     * read_temp_max(), and read_volt() concurrently while volt_lock is held by the
     * in-flight voltage RPC: read_temp() must not contend on poll_lock, and both
     * read_temp_max() and read_volt() must skip via mutex_trylock(&slot->volt_lock). */
    int saved_depth = mock_rmapi_lock_depth;
    mock_rmapi_lock_depth = 0;
    mock_jiffies += 600;
    concurrent_rusd_temp_result = read_temp();
    concurrent_limit_read_result = read_temp_max();
    concurrent_volt_read_result = read_volt();
    mock_rmapi_lock_depth = saved_depth;
}

static void test_rusd_volt_lock_isolation_and_limit_retry(void)
{
    static const u64 fake_rusd_buf[400];

    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 41) == 0, "register rusd isolation slot");
    nv_rs_hwmon_attach_rusd(41, fake_rusd_buf, 3184u, false);
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
    mock_rusd_sample.temp_mc = 51000;
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "first read records baseline on pre-populated RUSD");
    mock_jiffies += 600;
    CHECK(read_temp() == 51000, "initial RUSD temp before volt RPC");

    /* Reading temp1_input, temp1_max, and in0_input while volt_lock is held must not block. */
    mock_volt_mv = 910;
    concurrent_rusd_temp_result = -1;
    concurrent_limit_read_result = 0;
    concurrent_volt_read_result = 0;
    mock_on_volt_poll = read_temp_during_volt_rpc;
    CHECK(read_volt() == 910, "volt RPC completes");
    CHECK(concurrent_rusd_temp_result == 51000,
          "non-voltage RUSD read runs independently of volt_lock");
    CHECK(concurrent_limit_read_result == -ENODATA,
          "limit retry skips without blocking while volt_lock is held");
    CHECK(concurrent_volt_read_result == -ENODATA,
          "concurrent volt read skips without blocking while volt_lock is held");
    CHECK(mock_limits_retry_calls == 0 && mock_volt_poll_calls == 1,
          "contended volt_lock skips limit retry and duplicate volt RPC");
    mock_on_volt_poll = NULL;

    /* Even when a passive 0x0d fallback already populated temp1_max (92 C), unsettled
     * discovery must keep retrying until authoritative limits settle (86 C / 95 C). */
    nv_rs_hwmon_set_limits(41, 0, 92, 0);
    mock_limits_retry_rc = 1;
    CHECK(read_temp_max() == 92000, "unsettled temp1_max serves fallback during transient failure");
    CHECK(mock_limits_retry_calls == 1, "temp1_max read invoked thermal limit retry despite fallback");

    mock_limits_retry_rc = 0;
    mock_limits_retry_temp_max_c = 86;
    mock_limits_retry_temp_crit_c = 95;
    mock_jiffies += 600;
    CHECK(read_temp_max() == 86000, "retried temp1_max replaces fallback with authoritative limit");
    CHECK(read_temp_crit() == 95000, "retried temp1_crit discovered and published");
    CHECK(mock_limits_retry_calls == 2, "second retry settled pending limits");

    /* Once settled, further reads never invoke retry_limits again. */
    mock_jiffies += 600;
    CHECK(read_temp_max() == 86000, "settled temp1_max stays cached");
    CHECK(mock_limits_retry_calls == 2, "settled limits trigger zero additional retries");

    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static const u64 lazy_arm_rusd_buf[400];
static void lazy_arm_attach_in_poll(void)
{
    /* Simulates ga10x_rusd_arm_hwmon attaching RUSD on the first poll after
     * hwmon_poll_ms is enabled post-boot, returning an empty sample. */
    nv_rs_hwmon_attach_rusd(42, lazy_arm_rusd_buf, 3184u, true);
    memset(&mock_sample, 0, sizeof(mock_sample));
}

static void test_rusd_lazy_arm_routes_through_baseline(void)
{
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 42) == 0, "register lazy-arm slot");
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
    mock_rusd_sample.temp_mc = 53000;
    mock_rusd_ts_auto_bump = 0; /* pre-populated snapshot with no producer progress yet */
    mock_on_poll = lazy_arm_attach_in_poll;
    mock_jiffies += 1000;
    CHECK(read_temp() == -ENODATA, "lazy-arm read routes through RUSD baseline and refuses pre-populated snapshot");
    CHECK(mock_poll_calls == 1 && mock_rusd_read_calls == 1,
          "lazy-arm invoked ga10x_hwmon_poll once then baseline RUSD read once");
    mock_on_poll = NULL;
    mock_jiffies += 600;
    CHECK(read_temp() == -ENODATA, "stalled producer stays -ENODATA after lazy arm");
    mock_rusd_ts += 2;
    mock_jiffies += 600;
    CHECK(read_temp() == 53000, "fresh producer progress after lazy arm publishes lock-free");
    CHECK(mock_poll_calls == 1, "subsequent reads after lazy arm never re-enter ga10x_hwmon_poll");
    nv_rs_hwmon_unregister_dev(&mock_dev);
}

static void mirror_cap_during_rusd_read(void)
{
    struct nv_rs_hwmon_sample mirror;
    memset(&mirror, 0, sizeof(mirror));
    mirror.power_cap_uw = 350000000ULL;
    mirror.valid_mask = NV_RS_HWMON_VALID_POWER_CAP;
    nv_rs_hwmon_update_sample(43, &mirror);
}

static void run_rusd_obs_work_until(struct nv_rs_hwmon_slot *slot, unsigned long target_jiffies)
{
    while (slot->rusd_obs_work.pending &&
           !time_after(slot->rusd_obs_work.due_jiffies, target_jiffies)) {
        mock_jiffies = slot->rusd_obs_work.due_jiffies;
        slot->rusd_obs_work.pending = 0;
        slot->rusd_obs_work.work.func(&slot->rusd_obs_work.work);
    }
    mock_jiffies = target_jiffies;
}

static void disable_poll_during_rmapi_lock(void)
{
    mock_set_hwmon_poll_ms(0);
}

static void stall_2500ms_during_volt_rpc(void)
{
    mock_jiffies += 2500;
}

static void run_disarm_work(void)
{
    if (nv_rs_hwmon_disarm_work.pending) {
        if (time_after(nv_rs_hwmon_disarm_work.due_jiffies, mock_jiffies))
            mock_jiffies = nv_rs_hwmon_disarm_work.due_jiffies;
        nv_rs_hwmon_disarm_work.pending = 0;
        nv_rs_hwmon_disarm_work.work.func(&nv_rs_hwmon_disarm_work.work);
    }
}

static void test_rusd_periodic_observer_and_nonblocking_unattached_volt(void)
{
    struct nv_rs_hwmon_slot *slot;
    struct nv_rs_hwmon_sample mirror;

    /* 1. Background rusd_obs_work keeps healthy telemetry available to monitors that
     *    sample only every 2 s or 5 s (without extending the 2 s served-age bound). */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 43) == 0, "register periodic-observer slot");
    slot = dev_get_drvdata(&mock_dev);
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
    mock_rusd_sample.temp_mc = 49000;
    nv_rs_hwmon_attach_rusd(43, lazy_arm_rusd_buf, 3184u, true);
    CHECK(slot->rusd_obs_work.pending == 1, "attach_rusd schedules immediate observer work");

    /* Advance 2000 ms with NO sysfs reads (only background 500 ms observer ticks). */
    run_rusd_obs_work_until(slot, mock_jiffies + 2000);
    CHECK(read_temp() == 49000, "2 s cadence monitor gets healthy RUSD temp on first read");

    /* Advance another 5000 ms (5 s monitor cadence) while producer stays healthy. */
    run_rusd_obs_work_until(slot, mock_jiffies + 5000);
    CHECK(read_temp() == 49000, "5 s cadence monitor gets healthy RUSD temp");

    /* Concurrent mirror power1_cap during RUSD read must beat older 450 W RUSD snapshot,
     * AND reset the cap baseline so even an unobserved RUSD advance (ts=200 -> 202) before
     * the post-mirror read only establishes a post-mirror baseline without overwriting 350 W! */
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_POWER_CAP;
    mock_rusd_sample.power_cap_uw = 450000000ULL;
    mock_rusd_cap_ts = 200;
    mock_on_rusd_read = mirror_cap_during_rusd_read;
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    mock_on_rusd_read = NULL;
    CHECK(read_power_cap() == 350000000L, "concurrent mirrored power1_cap wins over older RUSD snapshot");
    /* First post-mirror read sees an unobserved pre-mirror RUSD update (ts=202, 450 W):
     * establishes post-mirror baseline and MUST keep 350 W. */
    mock_rusd_cap_ts = 202;
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    CHECK(read_power_cap() == 350000000L, "unobserved pre-mirror RUSD cap advance does not overwrite newer mirror");
    /* Next observation with SAME post-mirror baseline (ts=202, 450 W) still keeps 350 W. */
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    CHECK(read_power_cap() == 350000000L, "unchanged RUSD cap block does not overwrite newer mirrored power1_cap");
    /* Subsequent producer progress past the post-mirror baseline (ts=204, 400 W) transfers ownership back to RUSD. */
    mock_rusd_cap_ts = 204;
    mock_rusd_sample.power_cap_uw = 400000000ULL;
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    CHECK(read_power_cap() == 400000000L, "post-mirror RUSD cap producer progress updates power1_cap");

    /* Passive-mirrored power1_cap resets baseline so an unobserved RUSD advance (ts=206)
     * establishes a new post-mirror baseline and keeps 350 W; snapshots without cap keep 350 W too. */
    memset(&mirror, 0, sizeof(mirror));
    mirror.power_cap_uw = 350000000ULL;
    mirror.valid_mask = NV_RS_HWMON_VALID_POWER_CAP;
    nv_rs_hwmon_update_sample(43, &mirror);
    mock_rusd_cap_ts = 206;
    mock_rusd_sample.power_cap_uw = 450000000ULL;
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    CHECK(read_power_cap() == 350000000L, "passive-mirrored power1_cap resets baseline against unobserved RUSD advance");
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    CHECK(read_power_cap() == 350000000L, "passive-mirrored power1_cap survives RUSD snapshot without cap");

    /* Passively mirrored temp2_input (hotspot), static temp1_max, and opt-in PMGR rail
     * telemetry survive RUSD refreshes intact (non-RUSD channels keep their own freshness). */
    nv_rs_hwmon_set_limits(43, 0, 84, 92);
    memset(&mirror, 0, sizeof(mirror));
    mirror.temp_hotspot_mc = 71500;
    mirror.valid_mask = NV_RS_HWMON_VALID_TEMP_HOTSPOT | NV_RS_HWMON_VALID_PIN_TELEMETRY;
    mirror.pin_valid_mask = 0x01;
    mirror.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
    mirror.curr_pin_ma[0] = 4123;
    mirror.in_pin_mv[0] = 12150;
    nv_rs_hwmon_update_sample(43, &mirror);
    run_rusd_obs_work_until(slot, mock_jiffies + 500);
    CHECK(read_temp_ch(1) == 71500, "RUSD refresh preserves passively mirrored temp2_input (hotspot)");
    {
        long pin_v = 0;
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &pin_v) == 0 &&
              pin_v == 4123,
              "RUSD refresh preserves passively mirrored PMGR pin telemetry");
    }

    /* Switching hwmon_poll_ms -> 0 MUST NOT take rmapi_node_lock synchronously inside
     * param_lock (avoids AB-BA deadlock with V100 HBM bring-up); instead it queues
     * nv_rs_hwmon_disarm_work, which disarms firmware POLL_HWMON under rmapi_node_lock
     * and pauses RUSD without wiping same-session static limits or mirrored telemetry! */
    {
        int locks_before = mock_rmapi_lock_calls;
        mock_set_hwmon_poll_ms(0);
        CHECK(mock_rmapi_lock_calls == locks_before && nv_rs_hwmon_disarm_work.pending == 1,
              "hwmon_poll_ms=0 queues deferred disarm work without taking rmapi_node_lock inside param_lock");
        run_disarm_work();
        CHECK(mock_disarm_rusd_calls == 1 && mock_disarm_rusd_last_gpu == 43 &&
              mock_rmapi_lock_calls == locks_before + 1,
              "deferred disarm work reconciles firmware POLL_HWMON under rmapi_node_lock");
        CHECK(slot->rusd_kaddr == NULL && slot->rusd_obs_work.pending == 0 && slot->is_gmc,
              "deferred disarm pauses RUSD and cancels observer while preserving is_gmc");
        CHECK(read_temp_max() == 84000 && read_temp_crit() == 92000 &&
              read_power_cap() == 350000000L && read_temp_ch(1) == 71500,
              "deferred disarm preserves same-session static limits and independent mirrored readings");
    }
    mock_set_hwmon_poll_ms(500);
    nv_rs_hwmon_attach_rusd(43, lazy_arm_rusd_buf, 3184u, true);
    run_rusd_obs_work_until(slot, mock_jiffies + 1000);
    CHECK(read_temp() == 49000, "re-enabling hwmon_poll_ms restores RUSD telemetry");

    /* Freeze producer: background ticks stop renewing live_stamps -> expires after 2 s. */
    mock_rusd_ts_auto_bump = 0;
    run_rusd_obs_work_until(slot, mock_jiffies + 2500);
    CHECK(read_temp() == -ENODATA, "2 s cadence monitor observes -ENODATA once firmware stalls past 2 s");
    mock_rusd_ts_auto_bump = 1;

    nv_rs_hwmon_detach_rusd(43);
    CHECK(slot->rusd_obs_work.pending == 0, "detach_rusd cancels periodic observer work");
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(slot->rusd_obs_work.pending == 0, "unregister_dev cancels periodic observer work");

    /* 2. Unattached GMC in0_input read never blocks on contended rmapi_node_lock,
     *    and lazily arms + fetches voltage once uncontended. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 42) == 0, "register unattached-volt slot");
    nv_rs_hwmon_set_gmc(42, true);
    mock_volt_mv = 885;
    mock_on_poll = lazy_arm_attach_in_poll;
    mock_rmapi_trylock_fail = 1;
    CHECK(read_volt() == -ENODATA, "unattached GMC in0_input skips without blocking when rmapi_node_lock contended");
    CHECK(mock_rmapi_lock_calls == 0 && mock_poll_calls == 0,
          "unattached GMC in0_input never calls blocking nv_rs_rmapi_node_lock");
    mock_rmapi_trylock_fail = 0;
    CHECK(read_volt() == 885, "uncontended unattached GMC in0_input lazily arms RUSD and reads voltage");
    CHECK(mock_rmapi_lock_calls == 0 && mock_poll_calls == 1 && mock_volt_poll_calls == 1,
          "unattached GMC in0_input armed and fetched voltage via trylock only");
    mock_on_poll = NULL;
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 3. Legacy 580 slot (is_gmc == false, no RUSD) keeps blocking refresh path for in0_input
     *    even when trylock would have failed. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 44) == 0, "register legacy 580 slot");
    mock_sample.valid_mask = NV_RS_HWMON_VALID_VOLT;
    mock_sample.volt_mv = 925;
    mock_poll_rc = 0;
    mock_rmapi_trylock_fail = 1;
    CHECK(read_volt() == 925, "legacy 580 in0_input keeps blocking refresh path");
    CHECK(mock_rmapi_lock_calls == 1 && mock_rmapi_trylock_calls == 0 && mock_poll_calls == 1,
          "legacy 580 in0_input takes blocking rmapi_node_lock instead of trylock");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 4. Obsolete lazy-arm read that cached nonzero hwmon_poll_ms before hwmon_poll_ms
     *    flipped to 0 must recheck under rmapi_node_lock and skip ga10x_hwmon_poll. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 45) == 0, "register obsolete-arm slot");
    nv_rs_hwmon_set_gmc(45, true);
    mock_on_rmapi_lock = disable_poll_during_rmapi_lock;
    mock_on_poll = lazy_arm_attach_in_poll;
    CHECK(read_temp() == -ENODATA, "obsolete read returns -ENODATA once hwmon_poll_ms flipped to 0");
    CHECK(mock_poll_calls == 0, "obsolete lazy-arm read skipped ga10x_hwmon_poll under rmapi_node_lock");
    mock_on_rmapi_lock = NULL;
    mock_on_poll = NULL;
    nv_rs_hwmon_exit();
    CHECK(nv_rs_hwmon_disarm_work.pending == 0, "nv_rs_hwmon_exit cancels deferred disarm work");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 5. Load-time parameter parsing guard: setting hwmon_poll_ms=0 before nv_rs_hwmon_init()
     *    (or after nv_rs_hwmon_exit()) must NOT queue disarm work, so a subsequent invalid
     *    load parameter or early init failure leaves zero pending module work. */
    reset_slot();
    nv_rs_hwmon_exit();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_disarm_work.pending == 0,
          "load-time hwmon_poll_ms=0 before nv_rs_hwmon_init never queues disarm work");
    {
        struct kernel_param kp = { .arg = &hwmon_poll_ms };
        CHECK(nv_rs_hwmon_poll_ms_ops.set("bad", &kp) == -EINVAL &&
              nv_rs_hwmon_disarm_work.pending == 0,
              "invalid load-time hwmon_poll_ms rejects without leaving pending disarm work");
    }
    nv_rs_hwmon_init();
    CHECK(nv_rs_hwmon_disarm_work.pending == 1 &&
          nv_rs_hwmon_disarm_work.due_jiffies == mock_jiffies,
          "nv_rs_hwmon_init reconciles hwmon_poll_ms=0 once module init commits");
    run_disarm_work();
    CHECK(nv_rs_hwmon_disarm_work.pending == 0, "post-init disarm reconciliation drains cleanly");
    nv_rs_hwmon_exit();
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_disarm_work.pending == 0,
          "post-exit hwmon_poll_ms=0 never queues disarm work");

    /* 6. Failed firmware disarm retries with bounded backoff, warns, recovers on retry,
     *    exhausts cleanly on persistent failure, and does not retry -ENODEV. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 46) == 0, "register disarm-retry slot");
    slot = dev_get_drvdata(&mock_dev);
    nv_rs_hwmon_attach_rusd(46, lazy_arm_rusd_buf, 3184u, true);
    mock_disarm_rusd_rc = -ENODATA;
    mock_set_hwmon_poll_ms(0);
    run_disarm_work();
    CHECK(slot->rusd_kaddr == NULL && slot->is_gmc,
          "transient disarm failure still pauses RUSD while preserving is_gmc for retry");
    CHECK(nv_rs_hwmon_disarm_work.pending == 1 &&
          nv_rs_hwmon_disarm_work.due_jiffies ==
              mock_jiffies + msecs_to_jiffies(NV_RS_HWMON_DISARM_RETRY_MS) &&
          mock_pr_warn_calls == 1,
          "transient disarm failure logs warning and schedules delayed retry");
    /* Next retry succeeds: resets retry counter and stops rescheduling. */
    mock_disarm_rusd_rc = 0;
    run_disarm_work();
    CHECK(mock_disarm_rusd_calls == 2 && nv_rs_hwmon_disarm_work.pending == 0 &&
          nv_rs_hwmon_disarm_retries == 0,
          "successful delayed disarm retry clears retry state and stops rescheduling");

    /* Persistent transient failure exhausts after NV_RS_HWMON_DISARM_MAX_RETRIES retries. */
    mock_disarm_rusd_calls = 0;
    mock_pr_warn_calls = 0;
    mock_disarm_rusd_rc = -ENODATA;
    mock_set_hwmon_poll_ms(0);
    {
        unsigned int step;
        for (step = 0; step <= NV_RS_HWMON_DISARM_MAX_RETRIES + 2; step++)
            run_disarm_work();
    }
    CHECK(mock_disarm_rusd_calls == (int)(NV_RS_HWMON_DISARM_MAX_RETRIES + 1) &&
          nv_rs_hwmon_disarm_work.pending == 0 &&
          mock_pr_warn_calls == (int)(NV_RS_HWMON_DISARM_MAX_RETRIES + 1),
          "persistent disarm failure retries bounded count, reports exhaustion, and stops");

    /* Fresh hwmon_poll_ms=0 write preempts a pending delayed retry immediately with fresh budget. */
    mock_disarm_rusd_calls = 0;
    mock_pr_warn_calls = 0;
    mock_disarm_rusd_rc = -ENODATA;
    mock_set_hwmon_poll_ms(0);
    run_disarm_work();
    CHECK(nv_rs_hwmon_disarm_work.pending == 1 && nv_rs_hwmon_disarm_retries == 1,
          "first failure arms retry 1");
    mock_set_hwmon_poll_ms(0);
    CHECK(nv_rs_hwmon_disarm_work.pending == 1 &&
          nv_rs_hwmon_disarm_work.due_jiffies == mock_jiffies &&
          nv_rs_hwmon_disarm_retries == 0,
          "fresh hwmon_poll_ms=0 resets retry budget and reschedules immediately");
    /* -ENODEV is terminal: no retry and no warning. */
    mock_pr_warn_calls = 0;
    mock_disarm_rusd_rc = -ENODEV;
    run_disarm_work();
    CHECK(nv_rs_hwmon_disarm_work.pending == 0 && mock_pr_warn_calls == 0,
          "-ENODEV disarm stops without retry or warning");
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 7. Passive-mode fence: voltage and thermal-limit reads already admitted under nonzero
     *    hwmon_poll_ms must skip GMC RPCs if hwmon_poll_ms flipped to 0 before trylock succeeds. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 47) == 0, "register passive-fence slot");
    nv_rs_hwmon_attach_rusd(47, lazy_arm_rusd_buf, 3184u, false);
    mock_volt_mv = 900;
    mock_on_rmapi_trylock = disable_poll_during_rmapi_lock;
    CHECK(read_volt() == -ENODATA && mock_volt_poll_calls == 0,
          "admitted voltage read skips GMC RPC once hwmon_poll_ms flips to 0");
    mock_set_hwmon_poll_ms(500);
    CHECK(read_temp_max() == -ENODATA && mock_limits_retry_calls == 0,
          "admitted thermal-limit retry skips GMC RPC once hwmon_poll_ms flips to 0");
    mock_on_rmapi_trylock = NULL;
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 8. Voltage aging uses acquisition timestamp (pre-RPC), so > 2 s descheduling
     *    after the RPC returns expires cleanly rather than serving stale voltage. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 48) == 0, "register volt-age slot");
    nv_rs_hwmon_attach_rusd(48, lazy_arm_rusd_buf, 3184u, true);
    mock_volt_mv = 905;
    mock_on_volt_poll = stall_2500ms_during_volt_rpc;
    CHECK(read_volt() == -ENODATA && mock_volt_poll_calls == 1,
          "voltage delayed >2s after acquisition is rejected as stale");
    mock_on_volt_poll = NULL;
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 9. Quick disable (0) -> observer stops -> re-enable (500) before disarm runs
     *    restarts rusd_obs_work via deferred reconciliation without taking rmapi_node_lock. */
    reset_slot();
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 49) == 0, "register observer-resume slot");
    slot = dev_get_drvdata(&mock_dev);
    mock_rusd_sample.valid_mask = NV_RS_HWMON_VALID_TEMP;
    mock_rusd_sample.temp_mc = 50000;
    nv_rs_hwmon_attach_rusd(49, lazy_arm_rusd_buf, 3184u, true);
    run_rusd_obs_work_until(slot, mock_jiffies + 600);
    CHECK(slot->rusd_obs_work.pending == 1, "attached slot has active observer before toggle");
    {
        int locks_before = mock_rmapi_lock_calls;
        mock_set_hwmon_poll_ms(0);
        /* Observer fires while poll_ms == 0 and stops without requeueing. */
        run_rusd_obs_work_until(slot, slot->rusd_obs_work.due_jiffies);
        CHECK(slot->rusd_obs_work.pending == 0, "observer stops cleanly while hwmon_poll_ms=0");
        /* Re-enable polling before deferred disarm worker runs. */
        mock_set_hwmon_poll_ms(500);
        CHECK(nv_rs_hwmon_disarm_work.pending == 1 && mock_rmapi_lock_calls == locks_before,
              "re-enable queues deferred reconciliation without taking rmapi_node_lock");
        run_disarm_work();
        CHECK(slot->rusd_kaddr != NULL && slot->rusd_obs_work.pending == 1 &&
              mock_disarm_rusd_calls == 0 && mock_rmapi_lock_calls == locks_before,
              "deferred reconciliation restarts stopped observer on still-attached slot");
    }
    nv_rs_hwmon_unregister_dev(&mock_dev);

    /* 10. Slotless GMC GPU (e.g. failed hwmon_register) still gets firmware POLL_HWMON
     *     disarmed on hwmon_poll_ms=0, and detach_rusd clears slotless tracking. */
    reset_slot();
    nv_rs_hwmon_set_gmc(99, true);
    mock_set_hwmon_poll_ms(0);
    run_disarm_work();
    CHECK(mock_disarm_rusd_calls == 1 && mock_disarm_rusd_last_gpu == 99,
          "slotless GMC GPU is disarmed on hwmon_poll_ms=0");
    nv_rs_hwmon_detach_rusd(99);
    mock_disarm_rusd_calls = 0;
    mock_set_hwmon_poll_ms(0);
    run_disarm_work();
    CHECK(mock_disarm_rusd_calls == 0, "detach_rusd removes slotless GMC GPU from disarm list");
}

static void test_12vhpwr_pin_and_pmgr_rail_channels(void)
{
    const char *label = NULL;
    long v = 0;
    struct nv_rs_hwmon_sample m;
    struct kernel_param kp = { .arg = &hwmon_12vhpwr_pins };

    /* 1. Default mode 0 hides curr1..6 and in1..6 while keeping in0 visible. */
    mock_set_hwmon_12vhpwr_pins(0);
    CHECK(nv_rs_hwmon_12vhpwr_pins() == 0, "default hwmon_12vhpwr_pins is 0");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 0) == 0444,
          "in0_input remains visible when hwmon_12vhpwr_pins=0");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 1) == 0,
          "in1_input hidden when hwmon_12vhpwr_pins=0");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_input, 0) == 0,
          "curr1_input hidden when hwmon_12vhpwr_pins=0");

    /* 2. Parameter setter validates 0..=2 and rejects out-of-range values. */
    CHECK(nv_rs_hwmon_12vhpwr_pins_set("3", &kp) == -EINVAL,
          "hwmon_12vhpwr_pins rejects value > 2");
    CHECK(nv_rs_hwmon_12vhpwr_pins_set("1", &kp) == 0 && nv_rs_hwmon_12vhpwr_pins() == 1,
          "hwmon_12vhpwr_pins accepts 1");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_input, 0) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_label, 5) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_crit, 5) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_curr, hwmon_curr_input, 6) == 0,
          "curr1..6 visible and curr7 hidden when hwmon_12vhpwr_pins=1");
    CHECK(nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 1) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_label, 6) == 0444 &&
          nv_rs_hwmon_is_visible(NULL, hwmon_in, hwmon_in_input, 7) == 0,
          "in1..6 visible and in7 hidden when hwmon_12vhpwr_pins=1");

    /* 3. 12V-2x6 per-pin telemetry: labels, crit=9500 mA, readings, and guard alert. */
    reset_slot();
    mock_pin_guard_warns = 0;
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 32) == 0, "register 12vhpwr slot");
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_NONE,
          "unbound slot reports PIN_SRC_NONE");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 0, &label) == 0 &&
          strcmp(label, "pwr_ch1") == 0,
          "generic label before first sample");

    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.valid_mask = NV_RS_HWMON_VALID_TEMP | NV_RS_HWMON_VALID_PIN_TELEMETRY;
    mock_sample.temp_mc = 55000;
    mock_sample.pin_valid_mask = 0x3f;
    mock_sample.pin_source = NV_RS_HWMON_PIN_SRC_12VHPWR;
    mock_sample.pin_guard_flags = NV_RS_HWMON_PIN_GUARD_OVERCURRENT | NV_RS_HWMON_PIN_GUARD_IMBALANCE;
    mock_sample.curr_pin_ma[0] = 9650;
    mock_sample.in_pin_mv[0] = 12040;
    mock_sample.curr_pin_ma[5] = 5800;
    mock_sample.in_pin_mv[5] = 12110;
    mock_jiffies += 1000;

    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 9650,
          "curr1_input reports pin1 mA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 1, &v) == 0 && v == 12040,
          "in1_input reports pin1 mV");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 5, &v) == 0 && v == 5800,
          "curr6_input reports pin6 mA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 6, &v) == 0 && v == 12110,
          "in6_input reports pin6 mV");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_crit, 0, &v) == 0 &&
          v == NV_RS_HWMON_12VHPWR_CRIT_MA,
          "curr1_crit reports 9500 mA for 12VHPWR source");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 0, &label) == 0 &&
          strcmp(label, "12vhpwr_pin1") == 0,
          "curr1_label switches to 12vhpwr_pin1");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_in, hwmon_in_label, 6, &label) == 0 &&
          strcmp(label, "12vhpwr_pin6") == 0,
          "in6_label switches to 12vhpwr_pin6");
    CHECK(mock_pin_guard_warns == 1, "12VHPWR guard alert logged on overcurrent/imbalance");

    /* 3b. Source immutability: once bound to 12VHPWR connector pins, PMGR rail mirrors
     *     cannot flip the same registered slot's labels or readings to PMGR rails. */
    memset(&m, 0, sizeof(m));
    m.valid_mask = NV_RS_HWMON_VALID_PIN_TELEMETRY;
    m.pin_valid_mask = 0x03;
    m.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
    m.curr_pin_ma[0] = 3210;
    m.in_pin_mv[0] = 12288;
    m.curr_pin_ma[1] = 49096;
    m.in_pin_mv[1] = 750;
    nv_rs_hwmon_update_sample(32, &m);
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 0, &label) == 0 &&
          strcmp(label, "12vhpwr_pin1") == 0,
          "12VHPWR-bound slot rejects PMGR rail source flip");
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_12VHPWR,
          "bound pin source stays 12VHPWR");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 9650,
          "12VHPWR-bound slot keeps connector pin reading intact");

    /* 4. PMGR multi-rail source on a separate GPU registration: pwr_railN labels, absent -ENODATA, crit -ENODATA. */
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 32) == 0, "re-register slot for PMGR rails");
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_NONE,
          "re-registered slot resets bound pin source");
    mock_set_hwmon_poll_ms(0); /* passive mirror only */
    CHECK(nv_rs_hwmon_poll_ms() == 0, "hwmon_poll_ms accessor reflects passive mode");
    nv_rs_hwmon_update_sample(32, &m);
    CHECK(nv_rs_hwmon_bound_pin_source(32) == NV_RS_HWMON_PIN_SRC_PMGR_RAIL,
          "PMGR mirror binds pin source to PMGR_RAIL");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 3210,
          "PMGR rail1 current served");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_in, hwmon_in_input, 2, &v) == 0 && v == 750,
          "PMGR rail2 voltage served");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 2, &v) == -ENODATA,
          "unpopulated rail3 returns -ENODATA");
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_crit, 0, &v) == -ENODATA,
          "curr1_crit returns -ENODATA for heterogeneous PMGR rails");
    CHECK(nv_rs_hwmon_read_string(&mock_dev, hwmon_curr, hwmon_curr_label, 1, &label) == 0 &&
          strcmp(label, "pwr_rail2") == 0,
          "PMGR rail2 label is pwr_rail2");

    /* 4b. Incremental PMGR subset mirror: updating rail3 preserves still-fresh rail1/rail2
     *     while expiring each rail against its own acquisition timestamp. */
    {
        struct nv_rs_hwmon_sample sub;
        memset(&sub, 0, sizeof(sub));
        sub.valid_mask = NV_RS_HWMON_VALID_PIN_TELEMETRY;
        sub.pin_valid_mask = 0x04;
        sub.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
        sub.curr_pin_ma[2] = 7777;
        sub.in_pin_mv[2] = 12050;
        mock_jiffies += 1000;
        nv_rs_hwmon_update_sample(32, &sub);
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 3210,
              "partial PMGR mirror preserves still-fresh rail1");
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 2, &v) == 0 && v == 7777,
              "partial PMGR mirror adds rail3");
        mock_jiffies += 1200; /* rail1/rail2 age=2200ms (expired), rail3 age=1200ms (fresh) */
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
              "rail1 expires on its own timestamp while rail3 stays fresh");
        CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 2, &v) == 0 && v == 7777,
              "rail3 stays fresh after earlier rails expire");
    }

    /* 5. TTL expiry invalidates pin channels cleanly. */
    mock_jiffies += 2500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "expired pin telemetry returns -ENODATA");

    /* 6. Independent 2 s pin TTL persists at 1500 ms even with hwmon_poll_ms=100 (-ENODEV),
     *    expires after 2000 ms, and still invalidates immediately on acquisition error (-EIO). */
    mock_set_hwmon_poll_ms(100);
    mock_poll_rc = -ENODEV;
    nv_rs_hwmon_update_sample(32, &m);
    mock_jiffies += 1500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 3210,
          "pin telemetry uses independent 2s TTL at 1500ms under hwmon_poll_ms=100");
    mock_jiffies += 501;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "pin telemetry expires past 2000ms under hwmon_poll_ms=100");
    nv_rs_hwmon_update_sample(32, &m);
    mock_poll_rc = -5;
    mock_jiffies += 200;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "acquisition error invalidates pin telemetry immediately");
    mock_poll_rc = 0;

    /* 7. Acquisition-time deadline: a poll returning pin_acq_age_ms=1500 under hwmon_poll_ms=2000
     *    leaves only 500 ms of served lifetime (expires past 2000 ms total age, not 3500 ms),
     *    and pin_acq_age_ms>=2000 is rejected immediately on publication. */
    mock_set_hwmon_poll_ms(2000);
    memset(&mock_sample, 0, sizeof(mock_sample));
    mock_sample.valid_mask = NV_RS_HWMON_VALID_PIN_TELEMETRY;
    mock_sample.pin_valid_mask = 0x01;
    mock_sample.pin_source = NV_RS_HWMON_PIN_SRC_PMGR_RAIL;
    mock_sample.curr_pin_ma[0] = 4321;
    mock_sample.in_pin_mv[0] = 12100;
    mock_sample.pin_acq_age_ms = 1500;
    mock_jiffies += 2500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 4321,
          "aged pin sample (1500ms) served while total age < 2000ms");
    mock_jiffies += 400; /* total age = 1900 ms < 2000 ms; throttled poll skipped */
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == 0 && v == 4321,
          "aged pin sample remains valid at 1900ms total age");
    mock_jiffies += 200; /* total age = 2100 ms >= 2000 ms; throttled poll skipped */
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "aged pin sample expires past 2000ms acquisition deadline");
    mock_sample.pin_acq_age_ms = 2000;
    mock_jiffies += 2500;
    CHECK(nv_rs_hwmon_read(&mock_dev, hwmon_curr, hwmon_curr_input, 0, &v) == -ENODATA,
          "pin sample already >= 2000ms old is rejected on publication");

    nv_rs_hwmon_unregister_dev(&mock_dev);
    mock_set_hwmon_poll_ms(500);
    mock_set_hwmon_12vhpwr_pins(0);
}

#else /* !IS_ENABLED(CONFIG_HWMON) */

static int failures;

#define CHECK(cond, what)                                                     \
    do {                                                                      \
        if (cond) {                                                           \
            printf("PASS %s\n", what);                                        \
        } else {                                                              \
            printf("FAIL %s\n", what);                                        \
            failures++;                                                       \
        }                                                                     \
    } while (0)

static void test_disabled_hwmon_stubs(void)
{
    struct nv_rs_hwmon_sample m;

    memset(&m, 0, sizeof(m));
    memset(&mock_hwmon, 0, sizeof(mock_hwmon));
    CHECK(nv_rs_hwmon_12vhpwr_pins() == 0, "disabled hwmon reports hwmon_12vhpwr_pins=0");
    CHECK(nv_rs_hwmon_poll_ms() == 0, "disabled hwmon reports hwmon_poll_ms=0");
    CHECK(nv_rs_hwmon_bound_pin_source(77) == NV_RS_HWMON_PIN_SRC_NONE,
          "disabled hwmon reports bound pin source NONE");
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 77) == 0, "disabled register_dev succeeds as no-op");
    CHECK(nv_rs_hwmon_register_dev_poll(&mock_dev, 77, NULL, NULL) == 0,
          "disabled register_dev_poll succeeds as no-op");
    nv_rs_hwmon_update(77, 50, 10000, 900000, 1200, 1600, 50, 20);
    nv_rs_hwmon_update_sample(77, &m);
    nv_rs_hwmon_mark_polled(77);
    nv_rs_hwmon_set_limits(77, 15000, 85, 95);
    nv_rs_hwmon_attach_rusd(77, &m, 3184u, true);
    nv_rs_hwmon_detach_rusd(77);
    nv_rs_hwmon_set_gmc(77, true);
    CHECK(!nv_rs_hwmon_poll_enabled(), "disabled poll_enabled returns false");
    nv_rs_hwmon_init();
    nv_rs_hwmon_exit();
    nv_rs_hwmon_unregister_dev(&mock_dev);
    CHECK(nv_rs_hwmon_register(NULL) == 0, "disabled pci register succeeds as no-op");
    nv_rs_hwmon_unregister(NULL);
}

#endif /* IS_ENABLED(CONFIG_HWMON) */

int main(void)
{
    failures = 0;
#if IS_ENABLED(CONFIG_HWMON)
    test_successful_equal_temperatures();
    test_first_read_error_and_recovery();
    test_repeated_read_errors();
    test_partial_sample_without_temperature();
    test_passive_mirror_expiry();
    test_cold_retry_throttling();
    test_concurrent_mirror_beats_failed_poll();
    test_static_limits_survive_failures();
    test_limits_only_mirror_does_not_suppress_invalidation();
    test_temperature_age_is_independent_of_other_telemetry();
    test_unsupported_polling_keeps_bounded_mirror_and_recovers();
    test_mark_polled_never_claims_temperature_freshness();
    test_failed_poll_ignores_untrusted_sample_bits();
    test_mirror_is_incremental();
    test_non_temp_mirror_does_not_block_poll_temperature();
    test_poll_stale_temp_does_not_overwrite_newer_mirror_temp();
    test_static_limits_arrive_via_successful_polls();
    test_long_poll_interval_honors_request_and_exposes_expiry();
    test_intermediate_poll_interval_returns_enodata_then_recovers();
    test_default_interval_never_starves_a_healthy_provider();
    test_cold_start_acquires_immediately();
    test_stale_and_dormant_channels_never_serve_beyond_the_bound();
    test_unregister_drain_skips_poll_and_keeps_gpu_id();
    test_removal_during_failing_poll_returns_enodata();
    test_custom_poll_callback_live_gpc_clock();
    test_temp1_label_selection();
    test_rusd_lock_free_fast_path_and_volt_trylock();
    test_rusd_volt_lock_isolation_and_limit_retry();
    test_rusd_lazy_arm_routes_through_baseline();
    test_rusd_periodic_observer_and_nonblocking_unattached_volt();
    test_hotspot_and_vram_temp_channels();
    test_12vhpwr_pin_and_pmgr_rail_channels();
#else
    test_disabled_hwmon_stubs();
#endif
    printf("%s\n", failures ? "FAILED" : "ALL PASSED");
    return failures ? 1 : 0;
}
