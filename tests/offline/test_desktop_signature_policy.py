"""Signature policy of the desktop scripts (tools/desktop_release.sh): signing is required unless the operator sets
NV_RS_ALLOW_UNSIGNED=1 on a running kernel that loads unsigned modules."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from test_uninstall_unbind_order import sandbox_works

ROOT = Path(__file__).resolve().parents[2]


def run_policy(function, lockdown=None, allow_unsigned=None, securityfs_mounted=False):
    """Runs FUNCTION from tools/desktop_release.sh in a sandbox whose /sys/kernel/security/lockdown holds LOCKDOWN
    (absent when None), with no sig_enforce parameter and no Secure Boot (mokutil fails, no EFI variables).
    SECURITYFS_MOUNTED lists securityfs at /sys/kernel/security in /proc/mounts; the sandbox cannot mount one."""
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        (work / "hooks.sh").write_text("mokutil() { return 1; }\n")
        mounts = "securityfs /sys/kernel/security securityfs rw 0 0\n" if securityfs_mounted else ""
        (work / "mounts").write_text(mounts)
        args = [shutil.which("bwrap"), "--unshare-all", "--die-with-parent",
                "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                "--dev", "/dev", "--dir", "/sys/kernel/security", "--dir", "/proc",
                "--ro-bind", str(work / "mounts"), "/proc/mounts"]
        if lockdown is not None:
            (work / "lockdown").write_text(lockdown + "\n")
            args += ["--ro-bind", str(work / "lockdown"), "/sys/kernel/security/lockdown"]
        args += ["--ro-bind", str(ROOT / "tools/desktop_release.sh"), "/work/desktop_release.sh",
                 "--ro-bind", str(work / "hooks.sh"), "/work/hooks.sh",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "BASH_ENV", "/work/hooks.sh"]
        if allow_unsigned is not None:
            args += ["--setenv", "NV_RS_ALLOW_UNSIGNED", allow_unsigned]
        args += ["/bin/bash", "-c", f". /work/desktop_release.sh; {function}"]
        return subprocess.run(args, capture_output=True, timeout=10).returncode == 0


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class RunningKernelPolicyTests(unittest.TestCase):
    def test_active_lockdown_level(self):
        # securityfs brackets the active level (security/lockdown/lockdown.c).
        self.assertTrue(run_policy("nv_rs_signature_required", "none [integrity] confidentiality"))
        self.assertTrue(run_policy("nv_rs_signature_required", "none integrity [confidentiality]"))
        self.assertFalse(run_policy("nv_rs_signature_required", "[none] integrity confidentiality"))

    def test_unreadable_lockdown_counts_as_enforcing(self):
        # securityfs neither mounted nor mountable (the sandbox has no /run for the private mount): fail safe.
        self.assertTrue(run_policy("nv_rs_signature_required", None))
        self.assertFalse(run_policy("nv_rs_unsigned_allowed", None, allow_unsigned="1"))

    def test_securityfs_without_lockdown_lsm(self):
        self.assertFalse(run_policy("nv_rs_signature_required", None, securityfs_mounted=True))
        self.assertTrue(run_policy("nv_rs_unsigned_allowed", None, allow_unsigned="1", securityfs_mounted=True))


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class UnsignedOptOutTests(unittest.TestCase):
    def test_signing_is_required_without_the_opt_out(self):
        self.assertFalse(run_policy("nv_rs_unsigned_allowed", "[none] integrity confidentiality"))
        self.assertFalse(run_policy("nv_rs_unsigned_allowed", "[none] integrity confidentiality", allow_unsigned="0"))

    def test_opt_out_on_a_permissive_kernel(self):
        self.assertTrue(run_policy("nv_rs_unsigned_allowed", "[none] integrity confidentiality", allow_unsigned="1"))

    def test_opt_out_refused_on_an_enforcing_kernel(self):
        self.assertFalse(run_policy("nv_rs_unsigned_allowed", "none [integrity] confidentiality", allow_unsigned="1"))


if __name__ == "__main__":
    unittest.main()
