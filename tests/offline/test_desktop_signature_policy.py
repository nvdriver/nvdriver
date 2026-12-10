"""Signature policy that tools/desktop_release.sh reads from a boot entry's kernel command line."""
from pathlib import Path
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]


def requires_signatures(cmdline):
    script = '. "$1"; nv_rs_cmdline_requires_signatures "$2"'
    return subprocess.run(
        ["bash", "-c", script, "policy", str(ROOT / "tools/desktop_release.sh"), cmdline]).returncode == 0


class CmdlineSignaturePolicyTests(unittest.TestCase):
    def test_true_values_require_signatures(self):
        # kstrtobool (lib/kstrtox.c) reads the first character: y, Y, t, T, 1, or "on"; a bare bool parameter is true.
        for value in ("1", "y", "Y", "yes", "t", "T", "true", "on", "On", "ON"):
            with self.subTest(value=value):
                self.assertTrue(requires_signatures(f"ro quiet module.sig_enforce={value}"))
        self.assertTrue(requires_signatures("ro module.sig_enforce"))
        self.assertTrue(requires_signatures("ro module.sig-enforce=true"))

    def test_false_values_do_not(self):
        for value in ("0", "n", "N", "no", "f", "false", "off", "OFF"):
            with self.subTest(value=value):
                self.assertFalse(requires_signatures(f"ro module.sig_enforce={value}"))
        self.assertFalse(requires_signatures("ro quiet splash"))
        self.assertFalse(requires_signatures(""))

    def test_true_is_not_cleared(self):
        # module.sig_enforce is bool_enable_only (kernel/module/signing.c): a later false is refused with -EROFS.
        self.assertTrue(requires_signatures("module.sig_enforce=1 module.sig_enforce=0"))
        self.assertTrue(requires_signatures("module.sig_enforce=true module.sig_enforce=off"))
        self.assertTrue(requires_signatures("module.sig_enforce=0 module.sig_enforce=true"))
        self.assertFalse(requires_signatures("module.sig_enforce=0 module.sig_enforce=off"))
        # A value kstrtobool refuses leaves the parameter as it was.
        self.assertTrue(requires_signatures("module.sig_enforce=1 module.sig_enforce=maybe"))
        self.assertFalse(requires_signatures("module.sig_enforce=maybe"))

    def test_lockdown(self):
        self.assertTrue(requires_signatures("lockdown=integrity"))
        self.assertTrue(requires_signatures("lockdown=confidentiality"))
        self.assertFalse(requires_signatures("lockdown=none"))


if __name__ == "__main__":
    unittest.main()
