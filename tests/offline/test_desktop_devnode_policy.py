"""Offline tests for desktop boot/reload device-node policy helpers (PR B of #1970 split)."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
DESKTOP_RELEASE = ROOT / "tools/desktop_release.sh"
INSTALL_BOOT = ROOT / "tools/install_desktop_boot.sh"
RELOAD_STAGE1 = ROOT / "tools/reload_stage1.sh"


@unittest.skipUnless(shutil.which("bash"), "requires bash")
class DesktopDevnodePolicy(unittest.TestCase):
    def run_bash(self, body, env=None):
        full_env = {"PATH": "/usr/bin:/bin"}
        if env:
            full_env.update(env)
        script = f"set -euo pipefail\nsource {DESKTOP_RELEASE!s}\n{body}\n"
        return subprocess.run(
            ["bash", "-c", script],
            env=full_env,
            capture_output=True,
            text=True,
            timeout=5,
        )

    def test_is_u32_dec_boundaries(self):
        valid = ["0", "0000", "44", "438", "1000", "4294967295", "00004294967295"]
        invalid = ["", "-1", "+1", "0x10", "4294967296", "18446744073709551621", "abc", "12 34"]
        for val in valid:
            p = self.run_bash(f"nv_rs_is_u32_dec {val!r}")
            self.assertEqual(p.returncode, 0, f"expected valid: {val!r}, stderr={p.stderr}")
        for val in invalid:
            p = self.run_bash(f"nv_rs_is_u32_dec {val!r}")
            self.assertNotEqual(p.returncode, 0, f"expected invalid: {val!r}")

    def test_load_devnode_policy_valid_and_masked(self):
        with tempfile.TemporaryDirectory() as td:
            params = Path(td) / "params"
            params.write_text(
                "ModifyDeviceFiles: 0\nDeviceFileUID: 1000\nDeviceFileGID: 44\nDeviceFileMode: 4016\n",
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s\\n" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={"NV_RS_PROC_PARAMS": str(params)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            # 4016 = 07660 octal; masked with 0666 -> 0660
            self.assertEqual(p.stdout.strip(), "1000:44:0660")

            params.write_text(
                "DeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 0\n",
                encoding="utf-8",
            )
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s\\n" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={"NV_RS_PROC_PARAMS": str(params)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "0:0:0000")

    def test_load_devnode_policy_fails_closed_on_missing_or_invalid(self):
        with tempfile.TemporaryDirectory() as td:
            missing = Path(td) / "no-such-params"
            p = self.run_bash(
                'nv_rs_load_devnode_policy && printf "%s:%s:%s:%s\\n" "$NV_RS_DEVFILE_POLICY_PRESENT" "$NV_RS_DEVFILE_UID" "$NV_RS_DEVFILE_GID" "$NV_RS_DEVFILE_MODE_OCT"',
                env={"NV_RS_PROC_PARAMS": str(missing)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "0:0:0:0600")

            incomplete = Path(td) / "incomplete"
            incomplete.write_text("DeviceFileUID: 1000\nDeviceFileGID: 44\n", encoding="utf-8")
            p = self.run_bash("nv_rs_load_devnode_policy", env={"NV_RS_PROC_PARAMS": str(incomplete)})
            self.assertNotEqual(p.returncode, 0)

            overflow = Path(td) / "overflow"
            overflow.write_text(
                "DeviceFileUID: 4294967296\nDeviceFileGID: 0\nDeviceFileMode: 438\n",
                encoding="utf-8",
            )
            p = self.run_bash("nv_rs_load_devnode_policy", env={"NV_RS_PROC_PARAMS": str(overflow)})
            self.assertNotEqual(p.returncode, 0)

    def test_apply_devnode_policy_order_and_symlink_skip(self):
        if not Path("/dev/null").is_char_device():
            self.skipTest("/dev/null char device not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            log = root / "cmd.log"
            for name in ("chmod", "chown"):
                cmd = bin_dir / name
                cmd.write_text(
                    '#!/bin/sh\nprintf "%s\\n" "${0##*/} $*" >> "$CMD_LOG"\n',
                    encoding="utf-8",
                )
                cmd.chmod(0o755)
            link = root / "dev-link"
            link.symlink_to("/dev/null")
            p = self.run_bash(
                f'NV_RS_DEVFILE_UID=1000 NV_RS_DEVFILE_GID=44 NV_RS_DEVFILE_MODE_OCT=0660\n'
                f'nv_rs_apply_devnode_policy {link!s}\n'
                f'nv_rs_apply_devnode_policy /dev/null\n',
                env={"PATH": f"{bin_dir}:/usr/bin:/bin", "CMD_LOG": str(log)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            lines = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                lines,
                [
                    "chmod 0000 /dev/null",
                    "chown --no-dereference 1000:44 /dev/null",
                    "chmod 0660 /dev/null",
                ],
            )

    def test_save_live_devfile_args(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            empty_dir = root / "empty"
            empty_dir.mkdir()
            p = self.run_bash(
                'nv_rs_save_live_devfile_args && printf "count=%d\\n" "${#SAVED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(empty_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(p.stdout.strip(), "count=0")

            live_dir = root / "live"
            live_dir.mkdir()
            (live_dir / "NVreg_DeviceFileUID").write_text("1000\n", encoding="utf-8")
            (live_dir / "NVreg_DeviceFileGID").write_text("44\n", encoding="utf-8")
            (live_dir / "NVreg_DeviceFileMode").write_text("432\n", encoding="utf-8")
            p = self.run_bash(
                'nv_rs_save_live_devfile_args && printf "%s\\n" "${SAVED_DEVFILE_ARGS[@]}"',
                env={"NV_RS_MODULE_PARAMS_DIR": str(live_dir)},
            )
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(
                p.stdout.splitlines(),
                [
                    "NVreg_DeviceFileUID=1000",
                    "NVreg_DeviceFileGID=44",
                    "NVreg_DeviceFileMode=432",
                ],
            )

            partial_dir = root / "partial"
            partial_dir.mkdir()
            (partial_dir / "NVreg_DeviceFileUID").write_text("1000\n", encoding="utf-8")
            p = self.run_bash(
                "nv_rs_save_live_devfile_args",
                env={"NV_RS_MODULE_PARAMS_DIR": str(partial_dir)},
            )
            self.assertNotEqual(p.returncode, 0)

    def test_scripts_have_no_hardcoded_0666_and_valid_syntax(self):
        install_src = INSTALL_BOOT.read_text(encoding="utf-8")
        reload_src = RELOAD_STAGE1.read_text(encoding="utf-8")
        self.assertNotIn('MODE="0666"', install_src)
        self.assertNotIn("chmod 0666", install_src)
        self.assertNotIn("mknod -m 0666", install_src)
        self.assertNotIn("chmod 0666", reload_src)
        self.assertNotIn("mknod -m 0666", reload_src)
        self.assertIn('KERNEL=="nvidia-rs-uvm", SYMLINK+="nvidia-uvm"', install_src)
        self.assertIn('KERNEL=="nvidia-rs-modeset", SYMLINK+="nvidia-modeset"', install_src)
        for path in (DESKTOP_RELEASE, INSTALL_BOOT, RELOAD_STAGE1):
            p = subprocess.run(["bash", "-n", str(path)], capture_output=True, text=True, timeout=5)
            self.assertEqual(p.returncode, 0, f"bash -n failed for {path}: {p.stderr}")


if __name__ == "__main__":
    unittest.main()
