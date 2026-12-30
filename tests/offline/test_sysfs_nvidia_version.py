"""/sys/module/nvidia/version names the release the driver presents, as stock nvidia.ko's does.

Flatpak looks for the GL runtime `nvidia-<that version>`. /sys/module/nvidia is a link to our own module directory, whose
`version` the module loader fills with our MODULE_VERSION, so the driver puts its own file there while the link exists.

The fixture compiles that code as written from kernel-open/nvidia/rmapi_node.c against a mock directory.
"""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>

#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(5, 15, 0)
#define pr_warn(...) (warnings++)
#define sysfs_emit(buf, ...) snprintf(buf, 4096, __VA_ARGS__)
#define __ATTR(_name, _mode, _show, _store) { .attr = { #_name, _mode }, .show = _show }
struct attribute { const char *name; unsigned int mode; };
struct kobject { struct kobject *parent; };
struct module_kobject { struct kobject kobj; };
struct module { struct module_kobject mkobj; };
struct module_attribute {
    struct attribute attr;
    ssize_t (*show)(ATTR_CONST struct module_attribute *, struct module_kobject *, char *);
};
static struct module fixture_module;
static struct kobject modules;
#define THIS_MODULE (&fixture_module)
static bool nv_rs_sysfs_nvidia_linked;
static int warnings, link_result, create_failures, linked;
static const char *release = "620.73.04";
/* The one file of the directory: the loader's, ours or none. */
static const struct attribute loader_file = { "version", 0444 }, *file = &loader_file;

static void nv_rs_active_driver_version(char *ver, size_t len) { snprintf(ver, len, "%%s", release); }
static int sysfs_create_link_nowarn(struct kobject *parent, struct kobject *target, const char *name)
{
    assert(parent == &modules && target == &fixture_module.mkobj.kobj && !strcmp(name, "nvidia"));
    linked = link_result == 0;
    return link_result;
}
static void sysfs_remove_link(struct kobject *parent, const char *name)
{
    assert(parent == &modules && !strcmp(name, "nvidia") && linked);
    linked = 0;
}
static void sysfs_remove_file(struct kobject *dir, const struct attribute *attr)
{
    assert(dir == &fixture_module.mkobj.kobj && !strcmp(attr->name, "version"));
    file = NULL;
}
static int sysfs_create_file(struct kobject *dir, const struct attribute *attr)
{
    assert(dir == &fixture_module.mkobj.kobj && !file);
    if (create_failures > 0) {
        create_failures--;
        return -12;
    }
    file = attr;
    return 0;
}
static void msleep(unsigned int ms) { assert(ms > 0); }

%s

static void show(const char *when)
{
    char buf[4096] = "none\n";

    if (file == &loader_file)
        strcpy(buf, "loader\n");
    else if (file) {
        ssize_t length = nv_rs_sysfs_version.show(&nv_rs_sysfs_version, &fixture_module.mkobj, buf);

        assert(length == (ssize_t)strlen(buf));
    }
    printf("%%s linked=%%d warnings=%%d %%s", when, linked, warnings, buf);
}

int main(int argc, char **argv)
{
    assert(argc == 3);
    link_result = atoi(argv[1]);
    create_failures = atoi(argv[2]);
    fixture_module.mkobj.kobj.parent = &modules;
    nv_rs_sysfs_nvidia_add();
    show("added");
    release = "580.178.04";
    show("later");
    nv_rs_sysfs_nvidia_remove();
    show("removed");
    return 0;
}
"""


class SysfsNvidiaVersion(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        compiler = shutil.which("cc")
        if not compiler:
            raise unittest.SkipTest("requires cc")
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)
        source = SOURCE.read_text()
        start = source.index("#if defined(NV_RS_MODULE_ATTR_SHOW_CONST)")
        code = source[start:source.index("#ifdef CONFIG_PROC_FS", start)]
        fixture = Path(cls.tmp.name) / "fixture.c"
        fixture.write_text(FIXTURE % code)
        cls.binaries = {}
        for const in ("", "const"):  # `show` before and since 6.14
            binary = Path(cls.tmp.name) / f"fixture{const}"
            flags = ["-DNV_RS_KBUILD_PROBED", f"-DATTR_CONST={const}"] + ["-DNV_RS_MODULE_ATTR_SHOW_CONST"] * bool(const)
            subprocess.run([compiler, "-std=gnu11", "-Wall", "-Wextra", "-Werror", *flags, str(fixture), "-o", str(binary)],
                           check=True)
            cls.binaries[const] = binary

    def check(self, link_result, create_failures, expected):
        for const, binary in self.binaries.items():
            with self.subTest(const=const):
                out = subprocess.run([str(binary), str(link_result), str(create_failures)], check=True,
                                     capture_output=True, text=True).stdout
                self.assertEqual(out.splitlines(), expected)

    def test_version_is_the_presented_release_at_the_time_of_the_read(self):
        self.check(0, 0, ["added linked=1 warnings=0 620.73.04", "later linked=1 warnings=0 580.178.04",
                          "removed linked=0 warnings=0 none"])

    def test_without_the_link_the_loaders_file_stays(self):
        self.check(-17, 0, ["added linked=0 warnings=0 loader", "later linked=0 warnings=0 loader",
                            "removed linked=0 warnings=0 loader"])

    def test_creation_is_tried_again(self):
        self.check(0, 4, ["added linked=1 warnings=0 620.73.04", "later linked=1 warnings=0 580.178.04",
                          "removed linked=0 warnings=0 none"])

    def test_a_file_that_cannot_be_made_is_reported_and_the_link_is_still_removed(self):
        self.check(0, 5, ["added linked=1 warnings=1 none", "later linked=1 warnings=1 none",
                          "removed linked=0 warnings=1 none"])


if __name__ == "__main__":
    unittest.main()
