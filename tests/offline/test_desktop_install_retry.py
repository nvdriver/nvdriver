"""A 615 install over a GRUB menu that an interrupted run left with a stale Stage 2 entry."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from test_uninstall_unbind_order import sandbox_works

ROOT = Path(__file__).resolve().parents[2]
RELEASE = "615.71.09"

DESKTOP_MODULES = ("nvidia_rs.ko", "nvidia_rs_peermem.ko", "modeset_bridge/nvidia_rs_modeset_bridge.ko")

# Every replacement the installer makes goes through install/depmod; update-grub regenerates /boot/grub/grub.cfg
# from the managed source and records whether the boot hook was still the earlier one at that point. With
# FAIL_UPDATE_AT=N the Nth regeneration fails, as a failed publisher would.
HOOKS = r'''
install() { echo "install $*" >> /work/ops; }
depmod() { echo "depmod $*" >> /work/ops; }
udevadm() { :; }
systemctl() { :; }
grub-set-default() { :; }
modinfo() {
    case "$*" in
        *"-F version"*) echo 615.71.09 ;;
        *"-F depends"*) echo ;;
        *nvidia-modeset*) echo /work/stock/nvidia-modeset.ko ;;
        *nvidia-drm*) echo /work/stock/nvidia-drm.ko ;;
        *) return 1 ;;
    esac
}
update-grub() {
    local n hook
    n=$(( $(cat /work/update-count 2>/dev/null || echo 0) + 1 ))
    echo "$n" > /work/update-count
    if [ ! -f /usr/local/sbin/nvidia-rs-boot.sh ]; then hook=missing
    elif grep -q EARLIER_HOOK /usr/local/sbin/nvidia-rs-boot.sh; then hook=earlier; else hook=new; fi
    echo "update-grub $n hook=$hook" >> /work/ops
    if [ "$n" = "${FAIL_UPDATE_AT:-0}" ]; then
        return 1
    fi
    { echo "menuentry Ubuntu {}"; [ ! -f /etc/grub.d/42_nvidia_rs ] || tail -n +4 /etc/grub.d/42_nvidia_rs; } \
        > /boot/grub/grub.cfg
}
findmnt() {
    case "$*" in
        '-no UUID /') echo root-uuid ;;
        '-no UUID --target /boot') echo boot-uuid ;;
        '-no TARGET --target /boot') echo /boot ;;
        *) return 98 ;;
    esac
}
'''

STAGE1 = (
    "menuentry 'Ubuntu — nvidia_rs Desktop (Stage 1)' --class ubuntu --class gnu-linux --class gnu --class os {\n"
    "\tlinux\t/vmlinuz root=UUID=root-uuid ro modprobe.blacklist=nvidia nv_rs_desktop=stage1\n"
    "}\n"
)
STAGE2 = (
    "menuentry 'Ubuntu — nvidia_rs Desktop (Stage 2)' --class ubuntu --class gnu-linux --class gnu --class os {\n"
    "\tlinux\t/vmlinuz root=UUID=root-uuid ro modprobe.blacklist=nvidia nv_rs_desktop=stage2\n"
    "}\n"
)
HEADER = "#!/bin/sh\nexec tail -n +3 $0\n# Managed by tools/install_desktop_boot.sh — do not edit manually.\n"


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class DesktopInstallRetryTests(unittest.TestCase):
    def retry(self, fail_update_at=0, after_uninstall=False):
        """Run the installer on the state an interrupted earlier run left, with /boot/grub/grub.cfg still offering
        Stage 2 (the menu was not regenerated). By default an interrupted install: /etc/grub.d/42_nvidia_rs already
        without Stage 2 (the filtered source was moved into place) and the earlier 615.71.09 hook installed. With
        after_uninstall, an interrupted uninstall: the source and the hook are both gone."""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            for directory in ("tools", "etc/default/grub.d", "etc/grub.d", "etc/udev/rules.d",
                              "etc/systemd/system", "sbin", "boot/grub", "stock"):
                (work / directory).mkdir(parents=True)
            for relative in DESKTOP_MODULES:
                module = work / "kernel-open" / relative
                module.parent.mkdir(parents=True, exist_ok=True)
                module.touch()
            for name in ("nvidia-modeset.ko", "nvidia-drm.ko"):
                (work / "stock" / name).touch()
            for script in ("install_desktop_boot.sh", "desktop_release.sh"):
                shutil.copyfile(ROOT / "tools" / script, work / "tools" / script)
            (work / "tools/sign_modules.sh").write_text("exit 0\n")
            (work / "etc/os-release").write_text("ID=ubuntu\nID_LIKE=debian\n")
            (work / "etc/default/grub").write_text("GRUB_TIMEOUT=5\n")
            if not after_uninstall:
                (work / "etc/grub.d/42_nvidia_rs").write_text(HEADER + STAGE1 + "\n")
            (work / "boot/grub/grub.cfg").write_text("menuentry Ubuntu {}\n" + STAGE1 + "\n" + STAGE2)
            if not after_uninstall:
                (work / "sbin/nvidia-rs-boot.sh").write_text(
                    f"#!/usr/bin/env bash\n# EARLIER_HOOK\nFORM=615\nDRIVER_VER={RELEASE}\n")
            (work / "hooks.sh").write_text(HOOKS)
            result = subprocess.run(
                [shutil.which("bwrap"), "--unshare-all", "--uid", "0", "--gid", "0",
                 "--die-with-parent", "--cap-drop", "ALL",
                 "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                 "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                 "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
                 "--bind", tmp, "/work", "--bind", str(work / "etc"), "/etc",
                 "--bind", str(work / "sbin"), "/usr/local/sbin",
                 "--bind", str(work / "boot"), "/boot", "--dir", "/run/systemd/system",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                 "--setenv", "NV_RS_DRIVER_VERSION", RELEASE,
                 "--setenv", "FAIL_UPDATE_AT", str(fail_update_at),
                 "--setenv", "BASH_ENV", "/work/hooks.sh",
                 "/bin/bash", "/work/tools/install_desktop_boot.sh"],
                capture_output=True, text=True, timeout=15,
            )
            ops = (work / "ops").read_text().splitlines() if (work / "ops").exists() else []
            menu = (work / "boot/grub/grub.cfg").read_text()
            return result, ops, menu

    def first_module_replacement(self, ops):
        return next((i for i, op in enumerate(ops) if op.startswith("install ") and ".ko" in op), len(ops))

    def test_retry_regenerates_the_menu_before_replacing_artifacts(self):
        result, ops, menu = self.retry()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("update-grub 1 hook=earlier", ops, ops)
        self.assertLess(ops.index("update-grub 1 hook=earlier"), self.first_module_replacement(ops), ops)
        self.assertNotIn("nv_rs_desktop=stage2", menu)

    def test_later_publication_failure_leaves_no_stage2_entry(self):
        # The early regeneration succeeds, the final one (after the modules and the hook are replaced) fails.
        result, ops, menu = self.retry(fail_update_at=2)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("update-grub 1 hook=earlier", ops, ops)
        self.assertLess(ops.index("update-grub 1 hook=earlier"), self.first_module_replacement(ops), ops)
        self.assertIn("update-grub 2 hook=new", ops, ops)
        self.assertNotIn("nv_rs_desktop=stage2", menu)

    def test_missing_source_after_an_interrupted_uninstall(self):
        # The source and the hook are gone, the menu still offers Stage 2: regenerated before any replacement, and a
        # failing final publisher leaves no Stage 2 entry behind either.
        for fail_update_at in (0, 2):
            with self.subTest(fail_update_at=fail_update_at):
                result, ops, menu = self.retry(fail_update_at, after_uninstall=True)
                self.assertEqual(result.returncode == 0, fail_update_at == 0, result.stdout + result.stderr)
                self.assertIn("update-grub 1 hook=missing", ops, ops)
                self.assertLess(ops.index("update-grub 1 hook=missing"), self.first_module_replacement(ops), ops)
                self.assertNotIn("nv_rs_desktop=stage2", menu)

    def test_failed_early_regeneration_replaces_nothing(self):
        result, ops, menu = self.retry(fail_update_at=1)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.first_module_replacement(ops), len(ops), ops)
        self.assertNotIn("depmod", " ".join(ops))
        self.assertIn("nv_rs_desktop=stage2", menu)


if __name__ == "__main__":
    unittest.main()
