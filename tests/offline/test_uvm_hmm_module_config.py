"""HMM H1: the stock open module's switches uvm_enable_va_space_mm and uvm_disable_hmm reach the Rust side.

The fixture compiles nv_rs_uvm_node_init() and nv_rs_uvm_module_config() as written in kernel-open/nvidia/uvm_node.c
against mock helpers, sets the two module parameters, and checks the ModuleConfig bits handed to
nv_rs_uvm_set_module_config (nv_rs_core::uvm::va_space::ModuleConfig: MMU_NOTIFIERS 1, CONFIG_HMM 2,
ENABLE_VA_SPACE_MM 4, DISABLE_HMM 8) and that a non-default value is reported (no HMM step reads them yet). The
kernel configuration bits stay 0: the fixture has no CONFIG_MMU_NOTIFIER or CONFIG_HMM_MIRROR.
"""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"

FIXTURE = r"""
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint16_t u16;
typedef uint32_t u32;
#define IS_ENABLED(option) 0
typedef unsigned short umode_t;
struct kobject { struct kobject *parent; };
struct miscdevice { int minor; const char *name; umode_t mode; };
struct module { struct { struct kobject kobj; } mkobj; };
static struct module fixture_module;
#define THIS_MODULE (&fixture_module)
static struct miscdevice nv_rs_uvm_device;
#define module_param(name, type, perm)
#define MODULE_PARM_DESC(name, desc)

static u32 fixture_bits = 0xffffffffu;
static int fixture_notices;
static int nv_rs_rmapi_owns_standard_nodes(void) { return 0; }
static u16 nv_rs_device_file_initial_mode(void) { return 0600; }
static void nv_rs_uvm_set_module_config(u32 bits) { fixture_bits = bits; }
#define pr_notice(...) (fixture_notices++)
static int misc_register(struct miscdevice *dev) { (void)dev; return 0; }
static int sysfs_create_link_nowarn(struct kobject *parent, struct kobject *target, const char *name)
{
    (void)parent; (void)target; (void)name;
    return 0;
}

%s

int main(int argc, char **argv)
{
    if (argc != 3)
        return 2;
    uvm_enable_va_space_mm = atoi(argv[1]);
    uvm_disable_hmm = atoi(argv[2]) != 0;
    int rc = nv_rs_uvm_node_init();
    printf("rc=%%d bits=%%u notices=%%d\n", rc, fixture_bits, fixture_notices);
    return 0;
}
"""


def extract_init_source():
    source = SOURCE.read_text()
    start = source.index("static bool uvm_sysfs_compat")
    end = source.index("static void nv_rs_uvm_drain_cpu_dma_ht")
    return source[start:end]


class UvmHmmModuleConfig(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        c_source = Path(cls.tmp.name) / "fixture.c"
        c_source.write_text(FIXTURE % extract_init_source())
        cls.binary = Path(cls.tmp.name) / "fixture"
        compiler = shutil.which("cc")
        if not compiler:
            raise unittest.SkipTest("requires cc")
        subprocess.run([compiler, "-std=c11", "-Wall", "-Wextra", "-Werror", str(c_source), "-o", str(cls.binary)],
                       check=True)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def run_init(self, enable_va_space_mm, disable_hmm):
        proc = subprocess.run([str(self.binary), str(enable_va_space_mm), str(int(disable_hmm))],
                              check=True, capture_output=True, text=True)
        return {key: int(value) for key, value in (item.split("=") for item in proc.stdout.split())}

    def test_defaults_report_va_space_mm_and_no_notice(self):
        self.assertEqual(self.run_init(1, False), {"rc": 0, "bits": 0x4, "notices": 0})

    def test_each_switch_reaches_its_bit_and_is_reported(self):
        self.assertEqual(self.run_init(0, False), {"rc": 0, "bits": 0x0, "notices": 1})
        self.assertEqual(self.run_init(1, True), {"rc": 0, "bits": 0xc, "notices": 1})
        self.assertEqual(self.run_init(0, True), {"rc": 0, "bits": 0x8, "notices": 1})

    def test_any_nonzero_enable_counts_as_enabled_as_stock(self):
        # uvm_va_space_mm.c tests `if (uvm_enable_va_space_mm)`: 2 enables it as 1 does; it is not the default, so it
        # is reported
        self.assertEqual(self.run_init(2, False), {"rc": 0, "bits": 0x4, "notices": 1})


if __name__ == "__main__":
    unittest.main()
