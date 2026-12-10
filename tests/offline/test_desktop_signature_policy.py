"""Signature policy that tools/desktop_release.sh reads from a boot entry's kernel command line."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from test_uninstall_unbind_order import sandbox_works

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

    def test_quoted_values_as_the_kernel_parses_them(self):
        # next_arg (lib/cmdline.c) removes the quotes around an argument or its value.
        self.assertTrue(requires_signatures('ro module.sig_enforce="1"'))
        self.assertTrue(requires_signatures('ro "module.sig_enforce=true"'))
        self.assertTrue(requires_signatures('ro lockdown="integrity"'))
        self.assertFalse(requires_signatures('ro module.sig_enforce="0"'))

    def test_quoted_spaces_stay_in_one_argument(self):
        # The quoted text is module.sig_enforce's whole (false) value, not a separate lockdown argument.
        self.assertFalse(requires_signatures('ro module.sig_enforce="0 lockdown=integrity"'))
        self.assertTrue(requires_signatures('ro module.sig_enforce="0 x" module.sig_enforce="1"'))

    def test_lockdown(self):
        self.assertTrue(requires_signatures("lockdown=integrity"))
        self.assertTrue(requires_signatures("lockdown=confidentiality"))
        self.assertFalse(requires_signatures("lockdown=none"))



def running_kernel_requires_signatures(lockdown=None, cmdline="ro quiet"):
    """nv_rs_signature_required for the running kernel (no entry command line) in a sandbox whose
    /sys/kernel/security/lockdown holds LOCKDOWN (absent when None) and whose /proc/cmdline is CMDLINE; no
    sig_enforce parameter, no Secure Boot (mokutil fails, no EFI variables)."""
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        (work / "cmdline").write_text(cmdline + "\n")
        (work / "hooks.sh").write_text("mokutil() { return 1; }\n")
        args = [shutil.which("bwrap"), "--unshare-all", "--die-with-parent",
                "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                "--dev", "/dev", "--dir", "/proc", "--ro-bind", str(work / "cmdline"), "/proc/cmdline",
                "--dir", "/sys/kernel/security"]
        if lockdown is not None:
            (work / "lockdown").write_text(lockdown + "\n")
            args += ["--ro-bind", str(work / "lockdown"), "/sys/kernel/security/lockdown"]
        args += ["--ro-bind", str(ROOT / "tools/desktop_release.sh"), "/work/desktop_release.sh",
                 "--ro-bind", str(work / "hooks.sh"), "/work/hooks.sh",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "BASH_ENV", "/work/hooks.sh",
                 "/bin/bash", "-c", '. /work/desktop_release.sh; nv_rs_signature_required']
        return subprocess.run(args, capture_output=True, timeout=10).returncode == 0


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class RunningKernelLockdownTests(unittest.TestCase):
    def test_active_lockdown_level(self):
        # securityfs brackets the active level (security/lockdown/lockdown.c).
        self.assertTrue(running_kernel_requires_signatures("none [integrity] confidentiality"))
        self.assertTrue(running_kernel_requires_signatures("none integrity [confidentiality]"))
        self.assertFalse(running_kernel_requires_signatures("[none] integrity confidentiality"))

    def test_active_level_wins_over_the_command_line(self):
        self.assertFalse(running_kernel_requires_signatures("[none] integrity confidentiality", "lockdown=integrity"))

    def test_command_line_fallback_without_securityfs(self):
        self.assertTrue(running_kernel_requires_signatures(None, "ro lockdown=integrity"))
        self.assertTrue(running_kernel_requires_signatures(None, "ro lockdown=confidentiality"))
        self.assertFalse(running_kernel_requires_signatures(None, "ro quiet"))


if __name__ == "__main__":
    unittest.main()
