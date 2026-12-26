#!/usr/bin/env python3
"""Probe and remove leave the runtime-PM usage count of the PCI core balanced for every RTD3 policy result.

Compiles the real nv_rs_rtd3_enable(), nv_rs_rtd3_disable() and audio link code of pci_driver.c. main() plays the PCI
core: pci_pm_init forbids runtime PM, local_pci_probe holds a reference, pci_device_remove drops it."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

if str(Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402

SOURCE = (Path(__file__).resolve().parents[2] / "kernel-open/nvidia/pci_driver.c").read_text()

FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32; typedef uint8_t u8;
#define DPM_FLAG_NO_DIRECT_COMPLETE 1
#define PCI_CLASS_MULTIMEDIA_HD_AUDIO 0x0403
#define PCI_CLASS_SERIAL_USB 0x0c03
#define DL_FLAG_STATELESS 1
#define DL_FLAG_PM_RUNTIME 2
#define PCI_DEVFN(s, f) ((s) << 3 | (f))
#define PCI_SLOT(d) ((d) >> 3)
#define dev_info(d, ...) ((void)(d))
#define dev_warn(d, ...) ((void)(d), warnings++)
struct device { int usage, resumes, driver_flags; bool automatic, autosuspend; };
struct pci_dev { struct device dev; int refs; u32 class, devfn; bool d3cold_allowed; void *bus; };
struct nv_rs_gpu_owner { u8 flags; };
static struct pci_dev gpu, audio;
static bool has_audio, link_fails, other_class;     /* other_class: function 1 is not HD audio */
static int links, warnings, disarms;
static void dev_pm_set_driver_flags(struct device *d, int f) { d->driver_flags = f; }
static struct pci_dev *pci_get_slot(void *bus, u32 devfn)
{ (void)bus; assert(devfn == PCI_DEVFN(3, 1)); if (!has_audio) return NULL; audio.refs++; return &audio; }
static void pci_dev_put(struct pci_dev *p) { p->refs--; }
static void *device_link_add(struct device *c, struct device *s, int f)
{ (void)f; assert(c == &audio.dev && s == &gpu.dev); if (link_fails) return NULL; links++; return s; }
static void device_link_remove(struct device *c, struct device *s) { assert(c == &audio.dev && s == &gpu.dev); links--; }
static u32 rtd3_delay_ms = 500, dynamic_power_management = 3, dynamic_power_management_vram_threshold = 200;
static void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { return o; }
static int nv_rs_gpu_pm_rtd3_init(void *gpu_state, u32 key, u32 mib, u32 boot42, u32 platform)
{ assert(gpu_state && key == 3 && mib == 200 && !boot42 && !platform); disarms++; return 0; }
static void pm_runtime_set_autosuspend_delay(struct device *d, int ms) { (void)d; assert(ms == 500); }
static void pm_runtime_use_autosuspend(struct device *d) { d->autosuspend = true; }
static void pm_runtime_dont_use_autosuspend(struct device *d) { d->autosuspend = false; }
static void pm_runtime_mark_last_busy(struct device *d) { (void)d; }
static void pm_runtime_allow(struct device *d) { if (!d->automatic) { d->automatic = true; d->usage--; } }
static void pm_runtime_forbid(struct device *d) { if (d->automatic) { d->automatic = false; d->usage++; d->resumes++; } }
static void pm_runtime_get_sync(struct device *d) { d->usage++; d->resumes++; }
static void pm_runtime_put_autosuspend(struct device *d) { assert(d->usage > 0); d->usage--; }
static u8 nv_rs_gpu_owner_rtd3_flags(struct nv_rs_gpu_owner *o) { return o->flags; }
static void nv_rs_gpu_owner_set_rtd3_flags(struct nv_rs_gpu_owner *o, u8 f) { o->flags = f; }

@FUNCTIONS@

enum { UNTOUCHED, WRITE_AUTO, WRITE_ON };       /* what udev writes to power/control while bound */

static void bind_and_unbind(int config, bool hda, bool hda_gone, bool no_link, int control)
{
    struct nv_rs_gpu_owner owner = { 0 };
    struct device *dev = &gpu.dev;
    bool refused = (config & 0xff) && hda && no_link;      /* the HDA function cannot keep the GPU awake */
    bool armed = (config & 0xff) && !refused, allowed = (config & 0x100) && !refused;

    has_audio = hda || other_class;
    audio.class = (other_class ? PCI_CLASS_SERIAL_USB : PCI_CLASS_MULTIMEDIA_HD_AUDIO) << 8;
    link_fails = no_link;
    warnings = disarms = 0;
    pm_runtime_get_sync(dev);                   /* local_pci_probe */
    nv_rs_rtd3_enable(&gpu, &owner, config);
    assert(dev->usage == 2 - armed - allowed && dev->autosuspend == armed && dev->automatic == allowed);
    assert(dev->driver_flags == DPM_FLAG_NO_DIRECT_COMPLETE && links == (armed && hda));
    assert(warnings == refused && disarms == refused);
    if (control == WRITE_AUTO) {
        pm_runtime_allow(dev);
        assert((dev->usage == 0) == armed);     /* a GPU that is not armed cannot suspend */
    } else if (control == WRITE_ON) {
        pm_runtime_forbid(dev);
        assert(dev->usage > 0);
    }
    if (hda_gone)
        has_audio = false, links = 0;           /* device_del of the HDA function purges its links */

    dev->resumes = 0;
    dev->usage++;                               /* pci_device_remove: its own get_sync */
    nv_rs_rtd3_disable(&gpu, &owner);
    assert(!armed || dev->resumes);             /* awake for the teardown */
    assert(dev->usage >= 2 && !dev->autosuspend && !owner.flags && !links);
    nv_rs_rtd3_disable(&gpu, &owner);           /* nothing left to undo */
    dev->usage -= 2;                            /* put_noidle, and put_sync for local_pci_probe */
    assert(dev->usage == !dev->automatic && audio.refs == 0);
    assert(dev->automatic == (control == WRITE_AUTO && !allowed)); /* only our own allow is taken back */
    pm_runtime_forbid(dev);
    assert(dev->usage == 1);
}

int main(void)
{
    static const int configs[] = { 0, 1, 0x101 };       /* never, armed, armed and allowed */

    gpu.devfn = PCI_DEVFN(3, 0);
    gpu.dev.usage = 1;                          /* pci_pm_init: pm_runtime_forbid */
    for (int c = 0; c < 3; c++)
        for (int control = UNTOUCHED; control <= WRITE_ON; control++)
            for (int hda = 0; hda < 4; hda++)
                for (int no_link = 0; no_link < 2; no_link++) {
                    other_class = hda == 3;
                    bind_and_unbind(configs[c], hda == 1 || hda == 2, hda == 2, no_link, control);
                }
    return 0;
}
"""


def function(start):
    return re.search(rf"(?m)^{re.escape(start)}[\s\S]*?\n\}}\n", SOURCE).group()


class ProbeRemoveBalanceTest(unittest.TestCase):
    def test_usage_count_is_balanced_for_each_policy_result(self):
        flags = "\n".join(re.findall(r"(?m)^#define NV_RS_RTD3_(?:PUT|ALLOWED|AUDIO_LINK) .*$", SOURCE))
        self.assertEqual(flags.count("#define"), 3)
        names = ("static bool nv_rs_rtd3_link_audio(", "static void nv_rs_rtd3_enable(", "static void nv_rs_rtd3_disable(")
        code = FIXTURE.replace("@FUNCTIONS@", "\n".join([flags, *map(function, names)]))
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "t.c", Path(tmp) / "t"
            src.write_text(code)
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-fsanitize=address,undefined",
                            src, "-o", exe], check=True)
            subprocess.run([exe], check=True, timeout=15)

    def test_nothing_returns_between_arming_and_the_end_of_probe(self):
        probe = function("static int nv_rs_probe(")
        self.assertRegex(probe, r"nv_rs_rtd3_enable\(pdev, owner, rtd3_config\);\n    return 0;\n")
        remove = function("static void nv_rs_remove(")
        self.assertRegex(remove, r"if \(!owner\) return;\n    nv_rs_rtd3_disable\(pdev, owner\);")


if __name__ == "__main__":
    unittest.main()
