"""Golden check of /proc/driver/nvidia/gpus/<bdf>/power (rmapi_node.c nv_rs_proc_gpu_power_show).

The show function and its helpers are compiled as written against a mock seq_file, a mock FADT and the
node table. The output must start with stock 580.178.04 nv_procfs_read_power's text, byte for byte, built
here from its format strings (kernel-open/nvidia/nv-procfs.c) and the values rm_get_power_info gives for
the same state, and nvdriver's own lines must follow it after a blank line.
"""

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

if str(Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

FUNCTIONS = (
    "nv_rs_idle_pstate_mode_str",
    "nv_rs_platform_supports_s0ix",
    "nv_rs_supported_str",
    "nv_rs_proc_gpu_power_show",
    "nv_rs_rmapi_live_gpu_node_locked",
    "nv_rs_rmapi_set_gcx_support",
    "nv_rs_rmapi_set_laptop_tgp_status",
)

FIXTURE = r"""
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
typedef struct { int counter; } atomic_t;
typedef struct { s64 counter; } atomic64_t;
#define atomic_read(a) ((a)->counter)
#define atomic_set(a, v) ((a)->counter = (v))
#define atomic64_read(a) ((a)->counter)
#define atomic64_set(a, v) ((a)->counter = (v))
#define spin_lock_irqsave(lock, flags) ((void)(lock), (flags) = 0)
#define spin_unlock_irqrestore(lock, flags) ((void)(lock), (void)(flags))

#define CONFIG_ACPI 1
#define ACPI_FADT_LOW_POWER_S0 (1u << 21) /* include/acpi/actbl.h */
static struct { u32 flags; } acpi_gbl_FADT;

#define NV_RS_RMAPI_MAX_GPUS 4
%(defines)s
struct nv_rs_gpu_owner { const char *dynamic, *vidmem; };
struct nv_rs_rmapi_gpu_node {
    bool live;
    struct nv_rs_gpu_owner *owner;
    u32 gpu_id;
    atomic_t gcx_support;
    atomic_t idle_pstate_mode;
    atomic64_t idle_pstate_transitions;
    atomic64_t idle_pstate_total_secs;
    atomic64_t power_cap_mw;
    u8 laptop_tgp_state;
    u32 laptop_tgp_applied_mw;
    u32 laptop_tgp_last_status;
    u32 laptop_tgp_gen;
    u32 laptop_tgp_target_mw;
    u32 laptop_tgp_failclosed_epoch;
    bool laptop_tgp_rollback_owned;
};
static struct nv_rs_rmapi_gpu_node nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];
static int nv_rs_rmapi_gpu_dev_lock;
static int nv_rs_rmapi_lock;
static void nv_rs_rmapi_lock_acquire(void) { if (nv_rs_rmapi_lock++) abort(); }
static void mutex_unlock(int *lock) { if (--*lock) abort(); }
static struct nv_rs_gpu_owner *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *owner) { return owner; }
/* The owner and its power state are read under the lock only. */
static void nv_rs_gpu_pm_rtd3_status(struct nv_rs_gpu_owner *state, const char **dynamic, const char **vidmem)
{
    if (nv_rs_rmapi_lock != 1)
        abort();
    *dynamic = state->dynamic;
    *vidmem = state->vidmem;
}
static bool idle_pstate;
static bool nv_rs_idle_pstate(void) { return idle_pstate; }
static bool nvpcf_present;
static bool nv_rs_acpi_nvpcf_present(void) { return nvpcf_present; }
struct nv_rs_laptop_tgp_snapshot {
    u32 gen;
    u32 target_mw;
    u32 failclosed_epoch;
    u32 budget_gen;
    u8 allow_override;
    u8 _pad[3];
};
static struct nv_rs_laptop_tgp_snapshot laptop_tgp_snap;
static void nv_rs_laptop_tgp_snapshot(struct nv_rs_laptop_tgp_snapshot *out)
{
    *out = laptop_tgp_snap;
}

struct seq_file { void *private; char buf[4096]; size_t len; };
static void seq_puts(struct seq_file *m, const char *s)
{
    size_t n = strlen(s);
    memcpy(m->buf + m->len, s, n);
    m->len += n;
}
__attribute__((format(printf, 2, 3)))
static void seq_printf(struct seq_file *m, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    m->len += (size_t)vsnprintf(m->buf + m->len, sizeof(m->buf) - m->len, fmt, ap);
    va_end(ap);
}
"""

MAIN = r"""
static void show(struct nv_rs_rmapi_gpu_node *node)
{
    struct seq_file m = { .private = node };
    nv_rs_proc_gpu_power_show(&m, NULL);
    fwrite(m.buf, 1, m.len, stdout);
    fputs("\x1e", stdout);
}

int main(void)
{
    struct nv_rs_rmapi_gpu_node *node = &nv_rs_rmapi_gpu_nodes[1];

    node->live = true;
    node->gpu_id = 0x100;
    nv_rs_rmapi_gpu_nodes[2].gpu_id = 0x200;
    /* 0: a GPU without a GSP-RM static config, no S0 idle in the FADT */
    show(node);
    /* 1: GC6 and GC-OFF, S0 idle, a power cap and a running idle governor */
    acpi_gbl_FADT.flags = ACPI_FADT_LOW_POWER_S0 | 1u;
    nv_rs_rmapi_set_gcx_support(0x100, true, true);
    idle_pstate = true;
    atomic_set(&node->idle_pstate_mode, 1);
    atomic64_set(&node->idle_pstate_transitions, 7);
    atomic64_set(&node->idle_pstate_total_secs, 42);
    atomic64_set(&node->power_cap_mw, 35250);
    show(node);
    /* 2: GC-OFF only; FADT flags without LOW_POWER_S0 */
    acpi_gbl_FADT.flags = ~ACPI_FADT_LOW_POWER_S0;
    nv_rs_rmapi_set_gcx_support(0x100, false, true);
    show(node);
    /* 3: a GPU that is not live is not updated */
    nv_rs_rmapi_set_gcx_support(0x200, true, true);
    show(&nv_rs_rmapi_gpu_nodes[2]);
    /* 4: GC6 only */
    nv_rs_rmapi_set_gcx_support(0x100, true, false);
    show(node);
    /* 5: Dynamic Boost present and opt-in laptop TGP armed at default */
    nvpcf_present = true;
    laptop_tgp_snap.allow_override = 1;
    laptop_tgp_snap.target_mw = 0;
    show(node);
    /* 6: Dynamic Boost present and opt-in laptop TGP armed with explicit target (pre-sync UNSET) */
    laptop_tgp_snap.gen = 1;
    laptop_tgp_snap.target_mw = 140000;
    show(node);
    /* 7: Applied (clamped 125000 mW, target 140000 mW) */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_APPLIED, 125000, 0, 1, 140000, 0, true);
    show(node);
    /* 8: ACPI fail-closed epoch advances while Applied -> immediately reports Restore Pending */
    laptop_tgp_snap.failclosed_epoch = 1;
    show(node);
    /* 9: Ambiguous apply (applied_mw=0, rollback_owned=true) also reports Restore Pending on epoch bump even if allow_override=0 */
    laptop_tgp_snap.allow_override = 0;
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x65, 1, 140000, 0, true);
    show(node);
    /* 10: Stale generation after async sysfs target update reports Pending for new target */
    laptop_tgp_snap.allow_override = 1;
    laptop_tgp_snap.failclosed_epoch = 0;
    laptop_tgp_snap.gen = 2;
    laptop_tgp_snap.target_mw = 150000;
    show(node);
    /* 11: Not Applied after NV_ERR_INVALID_STATE (0x40) on gen 2 (no prior active limit) */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_NOT_APPLIED, 0, 0x40, 2, 150000, 0, false);
    show(node);
    /* 12: Not Applied on replacement target while previous 125000 mW limit stays active */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_NOT_APPLIED, 125000, 0x40, 2, 150000, 0, true);
    show(node);
    /* 13: Not Supported (status 0x56) */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_UNSUPPORTED, 0, 0x56, 2, 150000, 0, false);
    show(node);
    /* 14: Yielded to external writer */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_YIELDED, 0, 0, 2, 150000, 0, false);
    show(node);
    /* 15: Inactive on battery */
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_DC_INACTIVE, 0, 0, 2, 150000, 0, false);
    show(node);
    /* 16: Unconfirmed restore recovery reports Restore Pending even when override is disabled */
    laptop_tgp_snap.allow_override = 0;
    laptop_tgp_snap.target_mw = 0;
    nv_rs_rmapi_set_laptop_tgp_status(0x100, NV_RS_LAPTOP_TGP_STATUS_RESTORE_PENDING, 0, 0x65, 2, 0, 0, true);
    show(node);
    /* 17: runtime PM on and suspended */
    node->owner = &(struct nv_rs_gpu_owner){ "Enabled (fine-grained)", "Off" };
    show(node);
    /* 18: the owner of a GPU that is not live is not read */
    node->live = false;
    show(node);
    return 0;
}
"""


def stock(gc6, gcoff, s0ix_platform, rtd3="Not supported", vidmem="Active", dynamic_boost=False):
    """nv_procfs_read_power of 580.178.04, with rm_get_power_info's values for this driver: RTD3 and video
    memory state of the GPU's owner ("Not supported" and "Active" without one), s0ix_pm_enabled clear ("Disabled"),
    and Notebook Dynamic Boost reflecting ACPI \\_SB.NPCF presence."""
    supported = lambda b: "Supported" if b else "Not Supported"
    return (
        "Runtime D3 status:          %s\n" % rtd3
        + "Video Memory:               %s\n\n" % vidmem
        + "GPU Hardware Support:\n"
        + " Video Memory Self Refresh: %s\n" % supported(gc6)
        + " Video Memory Off:          %s\n\n" % supported(gcoff)
        + "S0ix Power Management:\n"
        + " Platform Support:          %s\n" % supported(s0ix_platform)
        + " Status:                    %s\n\n" % "Disabled"
        + "Notebook Dynamic Boost:     %s\n" % supported(dynamic_boost)
    )


def extras(governor, transitions, seconds, cap, laptop_tgp="Disabled"):
    return (
        "\nIdle P-State Governor:      %s\n" % governor
        + "Idle P-State Transitions:   %d\n" % transitions
        + "Idle P-State Total Seconds: %d\n" % seconds
        + "Power Limit Override:       %s\n" % cap
        + "Laptop TGP Override:        %s\n" % laptop_tgp
    )


def function(source, name):
    match = re.search(rf"(?m)^[^\n;{{}}]*\b{name}\([^;\n]*\)\n\{{[\s\S]*?\n\}}", source)
    if match is None:
        raise AssertionError(f"{name} not found in {SOURCE.name}")
    return match.group()


class ProcfsPowerTest(unittest.TestCase):
    def test_power_matches_stock_then_nvdriver_lines(self):
        source = SOURCE.read_text()
        defines = "\n".join(
            re.findall(r"(?m)^#define (?:NV_RS_RMAPI_GCX_|NV_RS_LAPTOP_TGP_STATUS_)\w+ .*$", source)
        )
        self.assertEqual(defines.count("#define"), 12)
        program = "\n".join(
            [FIXTURE % {"defines": defines}] + [function(source, name) for name in FUNCTIONS] + [MAIN]
        )
        out = ROOT / "target/procfs-power"
        out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=out) as work:
            src = Path(work) / "procfs-power.c"
            binary = Path(work) / "procfs-power"
            src.write_text(program)
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", "-Wextra", "-Werror", src, "-o", binary],
                check=True,
            )
            shown = subprocess.run([binary], check=True, timeout=5, capture_output=True, text=True).stdout
        cases = shown.split("\x1e")[:-1]
        default = extras("disabled", 0, 0, "Default")
        running = extras("low-power", 7, 42, "35.250 W (35250 mW)")
        self.assertEqual(
            cases,
            [
                stock(False, False, False) + default,
                stock(True, True, True) + running,
                stock(False, True, False) + running,
                stock(False, False, False) + extras("active", 0, 0, "Default"),
                stock(True, False, False) + running,
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Armed (Default)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Armed (140000 mW target)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Applied (125000 mW, target 140000 mW)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Pending (150000 mW target)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Not Applied (status 0x40, target 150000 mW)"),
                stock(True, False, False, dynamic_boost=True)
                + extras(
                    "low-power",
                    7,
                    42,
                    "35.250 W (35250 mW)",
                    "Not Applied (status 0x40, target 150000 mW, active 125000 mW)",
                ),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Not Supported (status 0x56)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Yielded (External Limit, target 150000 mW)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Inactive (On Battery / Fail-Closed)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
                stock(True, False, False, "Enabled (fine-grained)", "Off", dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
                stock(True, False, False, dynamic_boost=True)
                + extras("low-power", 7, 42, "35.250 W (35250 mW)", "Restore Pending (status 0x65)"),
            ],
        )

    def test_battery_is_found_by_its_technology(self):
        """nv_acpi_is_battery_present of 580.178.04: _BIX element 4 or _BIF element 3 is 1 (rechargeable)."""
        pci = SOURCE.with_name("pci_driver.c").read_text()
        code = pci[pci.index("static bool nv_rs_acpi_battery_rechargeable("):]
        code = code[:code.index("\n}\n", code.index("static int nv_rs_rtd3_init(")) + 3]
        code = "#ifdef CONFIG_ACPI\n" + code
        fixture = """
#include <limits.h>
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#define CONFIG_ACPI 1
typedef uint32_t u32;
typedef int acpi_status;
typedef const struct method *acpi_handle;
union acpi_object { u32 type; struct { u32 type; uint64_t value; } integer;
                    struct { u32 type, count; union acpi_object *elements; } package; };
struct acpi_buffer { size_t length; void *pointer; };
enum { ACPI_TYPE_INTEGER = 1, ACPI_TYPE_PACKAGE = 4, ACPI_TYPE_DEVICE = 6 };
enum { AE_OK, AE_ERROR, AE_CTRL_TERMINATE = 0x4004 };
#define ACPI_ALLOCATE_BUFFER 0
#define ACPI_ROOT_OBJECT NULL
#define ACPI_UINT32_MAX ~0U
#define ACPI_FAILURE(s) ((s) != AE_OK)
#define ACPI_SUCCESS(s) ((s) == AE_OK)
static int live;
static void kfree(void *p) { free(p); live--; }
/* A device has the count of elements its _BIX and _BIF return (0: no such method) and the technology in them. */
struct method { u32 count, at, value, type; };
struct device { struct method bix, bif; };
static struct device devices[2];
static int visited;
static acpi_status acpi_get_handle(acpi_handle h, const char *name, acpi_handle *out)
{
    const struct device *d = (const struct device *)h;

    *out = strcmp(name, "_BIX") ? &d->bif : &d->bix;
    return (*out)->count ? AE_OK : AE_ERROR;
}
static acpi_status acpi_evaluate_object(acpi_handle m, void *name, void *args, struct acpi_buffer *b)
{
    union acpi_object *o = calloc(m->count + 1, sizeof(*o));

    o->package.type = m->type;
    o->package.count = m->count;
    o->package.elements = o + 1;
    for (u32 i = 0; i < m->count; i++) {
        o[1 + i].integer.type = ACPI_TYPE_INTEGER;
        o[1 + i].integer.value = i == m->at ? m->value : 9;
    }
    b->pointer = o;
    live++;
    return AE_OK;
}
static void acpi_walk_namespace(int type, void *root, u32 depth,
                                acpi_status (*pre)(acpi_handle, u32, void *, void **), void *post, void *ctx, void **ret)
{
    visited = 0;
    for (int i = 0; i < 2; i++) {
        visited++;
        if (pre((acpi_handle)&devices[i], 1, ctx, ret) == AE_CTRL_TERMINATE)
            return;
    }
}
struct pci_bus;
struct pci_dev { struct pci_bus *bus; int dev; };
struct pci_bus { struct pci_dev *self; };
struct nv_rs_gpu_owner { int unused; };
static bool notebook;
static u32 dynamic_power_management = 3, dynamic_power_management_vram_threshold, platform_seen;
static u32 rtd3_enable, rtd3_delay_ms = 10000, pr3_reads;
#define dev_warn(d, ...) ((void)(d))
static bool nv_rs_chassis_notebook(void) { return notebook; }
#define CONFIG_X86 1
#define X86_FEATURE_HYPERVISOR 0
static bool hypervisor_cpu;
static struct pci_dev *probed;
static bool boot_cpu_has(int feature) { (void)feature; return hypervisor_cpu; }
/* stock reads _PR3 on the upstream bridge, and on the GPU itself only under a hypervisor */
static bool nv_rs_acpi_pr3_present(struct pci_dev *p)
{ pr3_reads++; assert(p == (hypervisor_cpu ? probed : probed->bus->self)); return true; }
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { return o; }
static int nv_rs_gpu_pm_rtd3_init(void *s, u32 option, u32 mb, u32 boot42, u32 platform)
{ (void)s; (void)option; (void)mb; (void)boot42; platform_seen = platform; return 0; }
#define IS_ENABLED(x) 1
#define dev_info(...) ((void)0)
""" + code + """
/* The battery bit of the policy input, and whether the firmware was asked at all. */
static bool probe_battery(u32 option, u32 chip, bool laptop, bool *asked)
{
    struct pci_dev bridge = { 0 };
    struct pci_bus bus = { &bridge };
    struct pci_dev gpu = { .bus = &bus };
    struct nv_rs_gpu_owner owner;

    probed = &gpu;
    dynamic_power_management = option;
    notebook = laptop;
    visited = 0;
    pr3_reads = 0;
    assert(nv_rs_rtd3_init(&gpu, &owner, chip << 20) == 0);
    assert((platform_seen & 8u) && !(platform_seen & 16u) == !rtd3_enable);
    if (pr3_reads)
        assert((platform_seen & 4u) && !(platform_seen & 1u) == !laptop);
    else
        assert(!(platform_seen & 7u) && !visited);
    *asked = visited != 0;
    return platform_seen & 2u;
}
static bool with(struct method bix, struct method bif)
{
    devices[1] = (struct device){ bix, bif };
    bool found = nv_rs_battery_present();
    assert(!live);
    return found;
}
int main(void)
{
    const struct method none = { 0 };
    const u32 P = ACPI_TYPE_PACKAGE;

    assert(!with(none, none));
    assert(with((struct method){ 20, 4, 1, P }, none));
    assert(with(none, (struct method){ 13, 3, 1, P }));
    assert(!with((struct method){ 20, 4, 0, P }, (struct method){ 13, 3, 0, P }));   /* primary cells */
    assert(with((struct method){ 20, 4, 0, P }, (struct method){ 13, 3, 1, P }));    /* _BIF decides then */
    assert(!with((struct method){ 20, 3, 1, P }, (struct method){ 13, 4, 1, P }));   /* the other table's index */
    assert(!with((struct method){ 4, 4, 1, P }, (struct method){ 3, 3, 1, P }));     /* too short */
    assert(!with((struct method){ 20, 4, 1, ACPI_TYPE_INTEGER }, none));
    devices[0].bix = (struct method){ 20, 4, 1, P };
    assert(with(none, none) && visited == 1);
    bool asked;
    devices[1] = (struct device){ { 20, 4, 1, P }, none };
    /* SD-83: stock's default rule is compiled in but off, so mode 3 runs no ACPI method */
    assert(probe_battery(3, 0x172, false, &asked) == NV_RS_RTD3_DEFAULT_RULE && asked == NV_RS_RTD3_DEFAULT_RULE);
    assert(pr3_reads == NV_RS_RTD3_DEFAULT_RULE);
    assert(!probe_battery(3, 0x171, false, &asked) && !asked); /* Volta to GA100 */
    assert(!probe_battery(3, 0x172, true, &asked) && !asked);  /* the chassis has decided */
    for (u32 i = 0; i < 6; i++) {      /* 1 and 2 need _PR3, 0 asks nothing */
        hypervisor_cpu = i >= 3;
        assert(!probe_battery(i % 3, 0x172, false, &asked) && !asked && pr3_reads == (i % 3 != 0));
    }
    /* the opt-in asks no firmware in any mode */
    rtd3_enable = 1;
    for (u32 option = 0; option < 5; option++)
        assert(!probe_battery(option, 0x172, false, &asked) && !asked && !pr3_reads);
    /* a delay the PM core cannot take leaves the "runtime PM usable" bit clear */
    rtd3_delay_ms = 0x80000000u;
    struct pci_dev gpu = { 0 };
    assert(nv_rs_rtd3_init(&gpu, NULL, 0x172u << 20) == 0 && platform_seen == 16);
    return 0;
}
"""
        rule = "#define NV_RS_RTD3_DEFAULT_RULE 0\n"
        self.assertEqual(fixture.count(rule), 1)
        for on in (0, 1):
            with self.subTest(default_rule=on), tempfile.TemporaryDirectory() as tmp:
                exe = Path(tmp) / "battery"
                subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-fsanitize=address,undefined",
                                "-x", "c", "-", "-o", str(exe)], text=True, check=True,
                               input=fixture.replace(rule, rule.replace("0", str(on))))
                subprocess.run([str(exe)], check=True)

    def test_params_show_the_loaded_rtd3_parameters(self):
        pci = SOURCE.with_name("pci_driver.c").read_text()
        accessor = re.search(r"(?ms)^void nv_rs_rtd3_params\(.*?^}\n", pci).group()
        node = SOURCE.read_text()
        show = re.search(r"(?ms)^static int nv_rs_proc_params_show\(.*?^}\n", node).group()
        major = re.search(r"(?ms)^static unsigned int nv_rs_parse_major_version\([^;{]*\)\n{.*?^}\n", node).group()
        fixture = """
#define NV_RS_PROCFS_PARAMS_FIXTURE
#include "procfs_params.h"
#include <limits.h>
#define seq_file _IO_FILE
static const char *version;
static void nv_rs_active_driver_version(char *ver, size_t len) { snprintf(ver, len, "%s", version); }
static unsigned int dynamic_power_management = 1, dynamic_power_management_vram_threshold = 77;
static bool nv_rs_unpriv_profiling(void) { return false; }
static unsigned int nv_rs_dmabuf_topo_check_override(void) { return 0; }
static bool nv_rs_nvlink_enabled(void) { return true; }
static bool nv_rs_pci_resizable_bar_enabled(void) { return true; }
static u32 nv_rs_registry_msi_options(const char **a, const char **b) { (void)a; (void)b; return 1; }
static unsigned int device_file_uid, device_file_gid, device_file_mode = 0666;
static u32 nv_rs_pci_relaxed_ordering_mode(void) { return 0; }
""" + accessor + major + show + "int main(int c, char **v) { return c != 2 || (version = v[1], nv_rs_proc_params_show(stdout, 0)); }\n"
        with tempfile.TemporaryDirectory() as tmp:
            src, binary = Path(tmp) / "params.c", Path(tmp) / "params"
            src.write_text(fixture)
            subprocess.run([os.environ.get("CC", "cc"), "-std=gnu11", "-Wall", "-Wextra", "-Werror", f"-I{SOURCE.parent}", src,
                            "-o", binary], check=True, timeout=60)
            for version in ("580.178.04", "615.71.09", "620.85.02", "621.73.03"):
                with self.subTest(version=version):
                    lines = subprocess.run([binary, version], check=True, timeout=5, capture_output=True,
                                           text=True).stdout.splitlines()
                    self.assertIn("DynamicPowerManagement: 1", lines)
                    self.assertIn("DynamicPowerManagementVideoMemoryThreshold: 77", lines)
                    # the values around the two are still in order
                    self.assertIn("EnableResizableBar: 1", lines)
                    self.assertIn("RmProfilingAdminOnly: 1", lines)


if __name__ == "__main__":
    unittest.main()
