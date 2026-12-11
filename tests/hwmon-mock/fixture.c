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

void nv_rs_rmapi_node_lock(void) { mock_rmapi_lock_calls++; mock_rmapi_lock_depth++; }
void nv_rs_rmapi_node_unlock(void) { assert(mock_rmapi_lock_depth > 0); mock_rmapi_lock_depth--; }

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
    (void)name; (void)groups;
    mock_hwmon.registered = 1;
    mock_hwmon.chip = chip;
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
    mock_set_hwmon_poll_ms(500);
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

static long read_fan_rpm_dev(struct device *dev)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(dev, hwmon_fan, hwmon_fan_input, 0, &val);
    return rc ? rc : val;
}

static long read_pwm_dev(struct device *dev)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(dev, hwmon_pwm, hwmon_pwm_input, 0, &val);
    return rc ? rc : val;
}

static long read_pwm_enable_dev(struct device *dev)
{
    long val = 0;
    int rc = nv_rs_hwmon_read(dev, hwmon_pwm, hwmon_pwm_enable, 0, &val);
    return rc ? rc : val;
}

static void test_active_fan_visibility_and_freshness(void)
{
    struct pci_bus bus;
    struct pci_dev passive_pci;
    struct pci_dev active_pci;
    struct nv_rs_hwmon_slot *slot;
    u32 active_gpu_id;

    reset_slot();
    memset(&bus, 0, sizeof(bus));
    bus.number = 0x04;

    /* Passive Tesla V100 (0x1db4) and non-PCI devices hide fan/pwm attributes completely. */
    memset(&passive_pci, 0, sizeof(passive_pci));
    passive_pci.bus = &bus;
    passive_pci.devfn = 0;
    passive_pci.vendor = PCI_VENDOR_ID_NVIDIA;
    passive_pci.device = 0x1db4;
    passive_pci.dev.is_pci = 1;
    passive_pci.dev.pci = &passive_pci;
    CHECK(!nv_rs_hwmon_has_fan(&mock_dev), "non-PCI device has_fan == false");
    CHECK(!nv_rs_hwmon_has_fan(&passive_pci.dev), "Tesla V100 (0x1db4) has_fan == false");
    CHECK(nv_rs_hwmon_has_fan_for(PCI_VENDOR_ID_NVIDIA, 0x1dba), "Quadro GV100 (0x1dba) has_fan == true");
    CHECK(nv_rs_hwmon_has_fan_for(PCI_VENDOR_ID_NVIDIA, 0x1d81), "TITAN V (0x1d81) has_fan == true");
    CHECK(!nv_rs_hwmon_has_fan_for(0x1234, 0x1dba), "non-NVIDIA vendor never gets has_fan");

    CHECK(nv_rs_hwmon_register(&passive_pci) == 0, "register passive V100 PCI device");
    slot = dev_get_drvdata(&passive_pci.dev);
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_fan, hwmon_fan_input, 0) == 0,
          "passive V100 hides fan1_input");
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_pwm, hwmon_pwm_input, 0) == 0,
          "passive V100 hides pwm1");
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_pwm, hwmon_pwm_enable, 0) == 0,
          "passive V100 hides pwm1_enable");
    CHECK(read_fan_rpm_dev(&passive_pci.dev) == -EOPNOTSUPP,
          "passive V100 refuses fan1_input read");
    nv_rs_hwmon_update_fan(nv_rs_hwmon_gpu_id(&passive_pci), 2000, 128, 2, true, true, true, 1);
    CHECK(atomic_read(&slot->fan_valid_mask) == 0,
          "update_fan ignores passive slots");
    nv_rs_hwmon_unregister(&passive_pci);

    /* Active Quadro GV100 (0x1dba) exposes read-only fan1_input, pwm1, pwm1_enable. */
    memset(&active_pci, 0, sizeof(active_pci));
    bus.number = 0x06;
    active_pci.bus = &bus;
    active_pci.devfn = 0;
    active_pci.vendor = PCI_VENDOR_ID_NVIDIA;
    active_pci.device = 0x1dba;
    active_pci.dev.is_pci = 1;
    active_pci.dev.pci = &active_pci;
    active_gpu_id = nv_rs_hwmon_gpu_id(&active_pci);
    CHECK(nv_rs_hwmon_register(&active_pci) == 0, "register active Quadro GV100 PCI device");
    slot = dev_get_drvdata(&active_pci.dev);
    {
        u32 fan_cfg = 0, pwm_cfg = 0;
        const struct hwmon_channel_info *const *info = mock_hwmon.chip ? mock_hwmon.chip->info : NULL;
        CHECK(info != NULL, "hwmon registration passes channel metadata");
        if (info) {
            int idx;
            for (idx = 0; info[idx] != NULL; idx++) {
                if (info[idx]->type == hwmon_fan && info[idx]->config)
                    fan_cfg = info[idx]->config[0];
                if (info[idx]->type == hwmon_pwm && info[idx]->config)
                    pwm_cfg = info[idx]->config[0];
            }
        }
        CHECK((fan_cfg & HWMON_F_INPUT) != 0, "registered hwmon chip declares fan1_input");
        CHECK((pwm_cfg & (HWMON_PWM_INPUT | HWMON_PWM_ENABLE)) ==
                  (HWMON_PWM_INPUT | HWMON_PWM_ENABLE),
              "registered hwmon chip declares pwm1 and pwm1_enable");
    }
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_fan, hwmon_fan_input, 0) == 0444,
          "Quadro GV100 exposes read-only fan1_input");
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_pwm, hwmon_pwm_input, 0) == 0444,
          "Quadro GV100 exposes read-only pwm1");
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_pwm, hwmon_pwm_enable, 0) == 0444,
          "Quadro GV100 exposes read-only pwm1_enable");
    CHECK(nv_rs_hwmon_is_visible(slot, hwmon_fan, hwmon_fan_input, 1) == 0,
          "channel 1 stays hidden");

    /* Unpopulated channels return -ENODATA (never fabricated 0 RPM / 0 PWM). */
    CHECK(read_fan_rpm_dev(&active_pci.dev) == -ENODATA, "initial fan1_input is -ENODATA");
    CHECK(read_pwm_dev(&active_pci.dev) == -ENODATA, "initial pwm1 is -ENODATA");
    CHECK(read_pwm_enable_dev(&active_pci.dev) == -ENODATA, "initial pwm1_enable is -ENODATA");

    /* Partial update (PWM only) leaves fan1_input -ENODATA. */
    nv_rs_hwmon_update_fan(active_gpu_id, 0, 90, 2, false, true, true, 1);
    CHECK(read_fan_rpm_dev(&active_pci.dev) == -ENODATA, "pwm-only update keeps fan1_input -ENODATA");
    CHECK(read_pwm_dev(&active_pci.dev) == 90, "pwm1 reflects published value");
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 2, "pwm1_enable reflects AUTO (2)");

    /* Full update publishes RPM + clamped PWM + MANUAL (1). */
    nv_rs_hwmon_update_fan(active_gpu_id, 2150, 300, 1, true, true, true, 3);
    CHECK(read_fan_rpm_dev(&active_pci.dev) == 2150, "fan1_input reflects live RPM");
    CHECK(read_pwm_dev(&active_pci.dev) == 255, "pwm1 clamps values > 255");
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 1, "pwm1_enable reflects MANUAL (1)");

    /* Older sequence (seq=2 < 3) cannot overwrite newer MANUAL state with stale AUTO. */
    nv_rs_hwmon_update_fan(active_gpu_id, 1800, 100, 2, true, true, true, 2);
    CHECK(read_fan_rpm_dev(&active_pci.dev) == 2150, "stale seq does not overwrite fan1_input");
    CHECK(read_pwm_dev(&active_pci.dev) == 255, "stale seq does not overwrite pwm1");
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 1, "stale seq does not overwrite pwm1_enable");

    /* Mode-only AUTO update publishes pwm1_enable=2 even when PWM read failed (pwm_valid=false). */
    nv_rs_hwmon_update_fan(active_gpu_id, 0, 0, 2, false, false, true, 4);
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 2,
          "mode_valid publishes AUTO independently of pwm_valid");
    CHECK(read_pwm_dev(&active_pci.dev) == 255,
          "mode-only update preserves previous measured pwm1");

    /* Per-channel sequence ordering: a higher-seq RPM-only poll must not drop an earlier
     * mode-only AUTO publication, while an older mode sample still cannot overwrite a newer one. */
    nv_rs_hwmon_update_fan(active_gpu_id, 2200, 0, 1, true, false, true, 10);
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 1, "seq 10 sets MANUAL mode");
    nv_rs_hwmon_update_fan(active_gpu_id, 2300, 0, 0, true, false, false, 12);
    CHECK(read_fan_rpm_dev(&active_pci.dev) == 2300, "seq 12 updates RPM channel only");
    nv_rs_hwmon_update_fan(active_gpu_id, 0, 0, 2, false, false, true, 11);
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 2,
          "seq 11 AUTO mode still applies after seq 12 RPM-only update");
    nv_rs_hwmon_update_fan(active_gpu_id, 0, 0, 1, false, false, true, 10);
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 2,
          "stale seq 10 MANUAL mode cannot overwrite seq 11 AUTO mode");

    /* Active sample poll (temp only) must NOT invalidate mirror-published fan channels. */
    mock_jiffies += 600;
    sample_temp(55000);
    {
        long temp_val = 0;
        CHECK(nv_rs_hwmon_read(&active_pci.dev, hwmon_temp, hwmon_temp_input, 0, &temp_val) == 0 &&
              temp_val == 55000,
              "active poll refreshes temp1_input on active-fan slot");
    }
    CHECK(read_fan_rpm_dev(&active_pci.dev) == 2300,
          "active poll over nv_rs_hwmon_sample does not invalidate fan1_input");
    CHECK(read_pwm_dev(&active_pci.dev) == 255,
          "active poll over nv_rs_hwmon_sample does not invalidate pwm1");

    /* Unconfirmed mode (pwm_enable == 0, mode_valid == true) invalidates pwm1_enable to -ENODATA
     * while preserving independently valid fan1_input/pwm1 and blocking stale older mode updates. */
    nv_rs_hwmon_update_fan(active_gpu_id, 2450, 160, 0, true, true, true, 14);
    CHECK(read_fan_rpm_dev(&active_pci.dev) == 2450,
          "unconfirmed mode preserves valid fan1_input");
    CHECK(read_pwm_dev(&active_pci.dev) == 160,
          "unconfirmed mode preserves valid pwm1");
    CHECK(read_pwm_enable_dev(&active_pci.dev) == -ENODATA,
          "unconfirmed mode invalidates pwm1_enable to -ENODATA");
    nv_rs_hwmon_update_fan(active_gpu_id, 2450, 160, 2, false, false, true, 13);
    CHECK(read_pwm_enable_dev(&active_pci.dev) == -ENODATA,
          "stale older AUTO mode cannot revive invalidated pwm1_enable");
    nv_rs_hwmon_update_fan(active_gpu_id, 2450, 160, 2, false, false, true, 15);
    CHECK(read_pwm_enable_dev(&active_pci.dev) == 2,
          "newer confirmed AUTO mode restores pwm1_enable=2");

    /* Mode-only invalidation (pwm_enable == 0, rpm_valid=false, pwm_valid=false) must invalidate
     * pwm1_enable without refreshing RPM/PWM timestamps so they expire on their original schedule. */
    {
        unsigned long rpm_pwm_tick = mock_jiffies;
        nv_rs_hwmon_update_fan(active_gpu_id, 2450, 160, 2, true, true, true, 16);
        mock_jiffies += 1500;
        nv_rs_hwmon_update_fan(active_gpu_id, 0, 0, 0, false, false, true, 17);
        CHECK(read_pwm_enable_dev(&active_pci.dev) == -ENODATA,
              "mode-only invalidation clears pwm1_enable to -ENODATA");
        CHECK(read_fan_rpm_dev(&active_pci.dev) == 2450 && read_pwm_dev(&active_pci.dev) == 160,
              "mode-only invalidation keeps unexpired RPM/PWM readable");
        mock_jiffies = rpm_pwm_tick + 2100;
        CHECK(read_fan_rpm_dev(&active_pci.dev) == -ENODATA &&
              read_pwm_dev(&active_pci.dev) == -ENODATA,
              "mode-only invalidation does not extend RPM/PWM timestamps past original expiry");
    }

    /* Mirror-only fan channels use fixed 2000 ms TTL even when hwmon_poll_ms=50 (no 1100 ms flap). */
    hwmon_poll_ms = 50;
    {
        unsigned long pub_tick = mock_jiffies;
        nv_rs_hwmon_update_fan(active_gpu_id, 2400, 140, 2, true, true, true, 18);
        mock_jiffies += 1500;
        CHECK(read_fan_rpm_dev(&active_pci.dev) == 2400,
              "fan1_input stays fresh at 1500 ms with hwmon_poll_ms=50");
        CHECK(read_pwm_dev(&active_pci.dev) == 140,
              "pwm1 stays fresh at 1500 ms with hwmon_poll_ms=50");
        CHECK(read_pwm_enable_dev(&active_pci.dev) == 2,
              "pwm1_enable stays fresh at 1500 ms with hwmon_poll_ms=50");
        hwmon_poll_ms = 500;

        /* Stale fan channels expire past 2 s and stay cleared across a full jiffies wrap. */
        mock_jiffies += 600;
        CHECK(read_fan_rpm_dev(&active_pci.dev) == -ENODATA, "stale fan1_input returns -ENODATA");
        CHECK(read_pwm_dev(&active_pci.dev) == -ENODATA, "stale pwm1 returns -ENODATA");
        CHECK(read_pwm_enable_dev(&active_pci.dev) == -ENODATA, "stale pwm1_enable returns -ENODATA");
        mock_jiffies = pub_tick + 50;
        CHECK(read_fan_rpm_dev(&active_pci.dev) == -ENODATA,
              "cleared fan1_input stays -ENODATA after full jiffies wrap");
        CHECK(read_pwm_dev(&active_pci.dev) == -ENODATA,
              "cleared pwm1 stays -ENODATA after full jiffies wrap");
        CHECK(read_pwm_enable_dev(&active_pci.dev) == -ENODATA,
              "cleared pwm1_enable stays -ENODATA after full jiffies wrap");
    }

    nv_rs_hwmon_unregister(&active_pci);
    CHECK(!slot->has_fan && atomic_read(&slot->fan_valid_mask) == 0 && slot->locks_inited,
          "unregister clears has_fan and fan_valid_mask while keeping sample_lock initialized");

    /* Reusing the retired slot for a different GPU keeps sample_lock initialized and blocks late
     * fan updates addressed to the retired GPU id. */
    {
        struct pci_bus bus_reused = { .number = 0xc4 };
        struct pci_dev reused_pci;
        const struct nv_rs_hwmon_slot *reused_slot;
        u32 reused_gpu_id;

        memset(&reused_pci, 0, sizeof(reused_pci));
        reused_pci.bus = &bus_reused;
        reused_pci.vendor = PCI_VENDOR_ID_NVIDIA;
        reused_pci.device = 0x1d81; /* TITAN V */
        reused_pci.dev.is_pci = 1;
        reused_pci.dev.pci = &reused_pci;
        reused_gpu_id = nv_rs_hwmon_gpu_id(&reused_pci);

        CHECK(nv_rs_hwmon_register(&reused_pci) == 0, "register TITAN V reusing retired slot");
        reused_slot = dev_get_drvdata(&reused_pci.dev);
        CHECK(reused_slot == slot && reused_slot->locks_inited,
              "reused slot preserves initialized sample_lock");
        nv_rs_hwmon_update_fan(active_gpu_id, 3000, 200, 1, true, true, true, 99);
        CHECK(read_fan_rpm_dev(&reused_pci.dev) == -ENODATA &&
              read_pwm_dev(&reused_pci.dev) == -ENODATA &&
              read_pwm_enable_dev(&reused_pci.dev) == -ENODATA,
              "late fan update for retired gpu_id cannot mutate reassigned slot");
        nv_rs_hwmon_update_fan(reused_gpu_id, 1750, 110, 2, true, true, true, 1);
        CHECK(read_fan_rpm_dev(&reused_pci.dev) == 1750 &&
              read_pwm_dev(&reused_pci.dev) == 110 &&
              read_pwm_enable_dev(&reused_pci.dev) == 2,
              "reassigned slot accepts fan updates for new gpu_id");
        nv_rs_hwmon_unregister(&reused_pci);
    }

    /* GPU at PCI address 0000:00:00.0 packs to gpu_id == 0: explicit in_use occupancy
     * must accept registration and fan publication cleanly. */
    {
        struct pci_bus bus_zero = { .number = 0 };
        struct pci_dev zero_pci;

        memset(&zero_pci, 0, sizeof(zero_pci));
        zero_pci.bus = &bus_zero;
        zero_pci.vendor = PCI_VENDOR_ID_NVIDIA;
        zero_pci.device = 0x1d81; /* TITAN V */
        zero_pci.dev.is_pci = 1;
        zero_pci.dev.pci = &zero_pci;
        CHECK(nv_rs_hwmon_gpu_id(&zero_pci) == 0, "0000:00:00.0 packs to gpu_id 0");
        CHECK(nv_rs_hwmon_register(&zero_pci) == 0, "register gpu_id 0 active fan device");
        nv_rs_hwmon_update_fan(0, 1600, 102, 2, true, true, true, 1);
        CHECK(read_fan_rpm_dev(&zero_pci.dev) == 1600 &&
              read_pwm_dev(&zero_pci.dev) == 102 &&
              read_pwm_enable_dev(&zero_pci.dev) == 2,
              "gpu_id 0 publishes fan RPM, PWM, and mode");

        /* Ordered per-channel invalidation: clearing PWM|PWM_ENABLE preserves valid RPM,
         * rejects stale lower-seq PWM updates, and accepts newer higher-seq updates. */
        nv_rs_hwmon_invalidate_fan(0,
                                   NV_RS_HWMON_FAN_MASK_PWM | NV_RS_HWMON_FAN_MASK_PWM_ENABLE,
                                   5);
        CHECK(read_fan_rpm_dev(&zero_pci.dev) == 1600 &&
              read_pwm_dev(&zero_pci.dev) == -ENODATA &&
              read_pwm_enable_dev(&zero_pci.dev) == -ENODATA,
              "selective fan invalidation clears PWM and mode while keeping valid RPM");
        nv_rs_hwmon_update_fan(0, 1700, 120, 2, true, true, true, 4);
        CHECK(read_fan_rpm_dev(&zero_pci.dev) == 1700 &&
              read_pwm_dev(&zero_pci.dev) == -ENODATA &&
              read_pwm_enable_dev(&zero_pci.dev) == -ENODATA,
              "stale lower-seq PWM/mode update rejected after invalidation while RPM advances");
        nv_rs_hwmon_invalidate_fan(0,
                                   NV_RS_HWMON_FAN_MASK_RPM | NV_RS_HWMON_FAN_MASK_PWM |
                                       NV_RS_HWMON_FAN_MASK_PWM_ENABLE,
                                   6);
        CHECK(read_fan_rpm_dev(&zero_pci.dev) == -ENODATA &&
              read_pwm_dev(&zero_pci.dev) == -ENODATA &&
              read_pwm_enable_dev(&zero_pci.dev) == -ENODATA,
              "full fan invalidation clears RPM, PWM, and mode immediately");
        nv_rs_hwmon_update_fan(0, 1900, 130, 2, true, true, true, 7);
        CHECK(read_fan_rpm_dev(&zero_pci.dev) == 1900 &&
              read_pwm_dev(&zero_pci.dev) == 130 &&
              read_pwm_enable_dev(&zero_pci.dev) == 2,
              "newer higher-seq fan update restores channels after invalidation");
        nv_rs_hwmon_unregister(&zero_pci);
    }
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
    CHECK(nv_rs_hwmon_register_dev(&mock_dev, 77) == 0, "disabled register_dev succeeds as no-op");
    CHECK(nv_rs_hwmon_register_dev_poll(&mock_dev, 77, NULL, NULL) == 0,
          "disabled register_dev_poll succeeds as no-op");
    nv_rs_hwmon_update(77, 50, 10000, 900000, 1200, 1600, 50, 20);
    nv_rs_hwmon_update_sample(77, &m);
    nv_rs_hwmon_update_fan(77, 2000, 128, 2, true, true, true, 1);
    nv_rs_hwmon_invalidate_fan(77, NV_RS_HWMON_FAN_MASK_PWM, 2);
    nv_rs_hwmon_mark_polled(77);
    nv_rs_hwmon_set_limits(77, 15000, 85, 95);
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
    test_active_fan_visibility_and_freshness();
#else
    test_disabled_hwmon_stubs();
#endif
    printf("%s\n", failures ? "FAILED" : "ALL PASSED");
    return failures ? 1 : 0;
}
