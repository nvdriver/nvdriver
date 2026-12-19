"""/proc/driver/nvidia/params, warnings/README and patches/README text against goldens.

Compiles tests/procfs-params/fixture.c, which renders kernel-open/nvidia/procfs_params.h on the host.
params-stock-580.golden is stock 580.196.07's params with default options [O]; with nvdriver's options
set to the same meaning, nvdriver's text may differ from it only in ModifyDeviceFiles (procfs_params.h).
"""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
GOLD = ROOT / "tests/procfs-params"


@unittest.skipUnless(shutil.which("cc"), "requires cc")
class ProcfsParams(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.TemporaryDirectory()
        cls.fixture = Path(cls._tmp.name) / "fixture"
        subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
                        str(GOLD / "fixture.c"), "-o", str(cls.fixture)], check=True)

    @classmethod
    def tearDownClass(cls):
        cls._tmp.cleanup()

    def render(self, mode):
        return subprocess.run([str(self.fixture), mode], check=True,
                              capture_output=True, text=True).stdout

    def golden(self, name):
        return (GOLD / name).read_text()

    def test_params_with_nvdriver_defaults(self):
        self.assertEqual(self.render("default"), self.golden("params-default.golden"))

    def test_params_follow_nvdriver_options(self):
        self.assertEqual(self.render("options"), self.golden("params-options.golden"))

    def test_params_match_stock_except_modify_device_files(self):
        stock = self.golden("params-stock-580.golden").splitlines()
        ours = self.render("stock-options").splitlines()
        self.assertIn("ModifyDeviceFiles: 1", stock)
        self.assertIn("ModifyDeviceFiles: 0", ours)
        keep = lambda lines: [l for l in lines if not l.startswith("ModifyDeviceFiles: ")]
        self.assertEqual(keep(ours), keep(stock))
        # 35 nv_parms DWORDs, then the 7 string parameters
        self.assertEqual(len(ours), 42)

    def test_readmes(self):
        self.assertEqual(self.render("warnings-readme"), self.golden("warnings-README.golden"))
        self.assertEqual(self.render("patches-readme"), self.golden("patches-README.golden"))

    def test_device_file_params_and_initial_devnode_mode(self):
        out = self.render("device-file-options").splitlines()
        self.assertIn("DeviceFileUID: 1000", out)
        self.assertIn("DeviceFileGID: 44", out)
        # 07660 masked to rw bits (0660 = 432 decimal)
        self.assertIn("DeviceFileMode: 432", out)

        zero_out = self.render("device-file-zero").splitlines()
        self.assertIn("DeviceFileUID: 0", zero_out)
        self.assertIn("DeviceFileGID: 0", zero_out)
        self.assertIn("DeviceFileMode: 0", zero_out)

        cases = [
            ("0666", "0", "0", "0666"),
            ("0", "0", "0", "0600"),
            ("0111", "0", "0", "0600"),
            ("0400", "0", "0", "0400"),
            ("0600", "0", "0", "0600"),
            ("0660", "0", "0", "0660"),
            ("07777", "0", "0", "0666"),
            ("0666", "0", "44", "0600"),
            ("0666", "1000", "0", "0600"),
            ("0660", "1000", "44", "0600"),
        ]
        for cfg, uid, gid, expected in cases:
            got = subprocess.run(
                [str(self.fixture), "devnode-mode", cfg, uid, gid],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            self.assertEqual(got, expected, f"mode={cfg} uid={uid} gid={gid}")

        rmapi_src = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text(encoding="utf-8")
        uvm_src = (ROOT / "kernel-open/nvidia/uvm_node.c").read_text(encoding="utf-8")
        modeset_src = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text(encoding="utf-8")
        self.assertIn("*mode = nv_rs_device_file_initial_mode();", rmapi_src)
        self.assertIn("node->misc.mode = nv_rs_device_file_initial_mode();", rmapi_src)
        self.assertIn("nv_rs_rmapi_device.mode = nv_rs_device_file_initial_mode();", rmapi_src)
        self.assertIn("EXPORT_SYMBOL_GPL(nv_rs_device_file_initial_mode);", rmapi_src)
        self.assertIn("nv_rs_uvm_device.mode = nv_rs_device_file_initial_mode();", uvm_src)
        self.assertIn("nv_rs_modeset_misc.mode = devnode_mode;", modeset_src)
        self.assertIn("nv_rs_modeset_compat_misc.mode = devnode_mode;", modeset_src)
        self.assertNotIn(".mode = 0666", rmapi_src)
        self.assertNotIn(".mode = 0666", uvm_src)
        self.assertNotIn(".mode  = 0666", modeset_src)

    def _run_bind_dev_nodes(self, params_text):
        bash = shutil.which("bash")
        if bash is None or not Path("/dev/null").is_char_device():
            self.skipTest("bash or /dev/null char device not available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("dev", "sys/module/nvidia_rs", "proc/driver/nvidia", "bin"):
                (root / name).mkdir(parents=True)
            (root / "dev/nvidia-rs-rmapi-ctl").write_text("")
            (root / "dev/nvidia-rs-rmapi-gpu0").write_text("")
            (root / "dev/nvidia0").write_text("")
            (root / "proc/devices").write_text(
                "Character devices:\n195 nvidia-ctl\n195 nvidia-gpu\nBlock devices:\n"
            )
            if params_text is not None:
                (root / "proc/driver/nvidia/params").write_text(params_text)
            source = (ROOT / "tools/bind_dev_nodes.sh").read_text(encoding="utf-8")
            for name in ("dev", "sys", "proc"):
                source = source.replace(f"/{name}/", f"{root}/{name}/")
            source = source.replace("/.dockerenv", f"{root}/.dockerenv").replace(
                "/run/.containerenv", f"{root}/run/.containerenv"
            )
            # Regular files stand in for char devices so pre-existing non-symlink nodes are exercised.
            source = source.replace(" -c ", " -f ")
            script = root / "bind_dev_nodes.sh"
            script.write_text(source, encoding="utf-8")
            log = root / "commands.log"
            for name in ("mknod", "chmod", "chown", "mountpoint", "mount", "umount", "rm", "mkdir"):
                cmd = root / "bin" / name
                status = 1 if name == "mountpoint" else 0
                cmd.write_text(
                    '#!/bin/sh\n'
                    'printf "%s\\n" "${0##*/} $*" >> "$NODE_COMMAND_LOG"\n'
                    f'exit {status}\n',
                    encoding="utf-8",
                )
                cmd.chmod(0o755)
            stat_cmd = root / "bin/stat"
            stat_cmd.write_text(
                '#!/bin/sh\n'
                'case "$*" in\n'
                '  *"/dev/nvidia0"*) echo "c3:0" ;;\n'
                '  *) exit 1 ;;\n'
                'esac\n',
                encoding="utf-8",
            )
            stat_cmd.chmod(0o755)
            for name in ("grep", "awk"):
                real = shutil.which(name)
                if real is None:
                    self.skipTest(f"{name} not available")
                (root / "bin" / name).symlink_to(real)
            env = {
                "PATH": str(root / "bin"),
                "NODE_COMMAND_LOG": str(log),
            }
            proc = subprocess.run(
                [bash, str(script), "--bind"],
                env=env,
                capture_output=True,
                text=True,
                timeout=5,
            )
            lines = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
            return proc, lines, root

    def test_bind_dev_nodes_applies_configured_device_file_policy(self):
        proc, lines, root = self._run_bind_dev_nodes(
            "ModifyDeviceFiles: 0\nDeviceFileUID: 1000\nDeviceFileGID: 44\nDeviceFileMode: 432\n"
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        ctl = f"{root}/dev/nvidiactl"
        gpu0 = f"{root}/dev/nvidia0"
        self.assertIn(f"mknod -m 0000 {ctl} c 195 255", lines)
        self.assertNotIn(f"mknod -m 666 {ctl} c 195 255", lines)
        self.assertIn(f"chmod 0000 {ctl}", lines)
        self.assertIn(f"chown --no-dereference 1000:44 {ctl}", lines)
        self.assertIn(f"chmod 0660 {ctl}", lines)
        # Pre-existing /dev/nvidia0 is not recreated via mknod, yet still receives policy.
        self.assertNotIn(f"mknod -m 0000 {gpu0} c 195 0", lines)
        self.assertIn(f"chmod 0000 {gpu0}", lines)
        self.assertIn(f"chown --no-dereference 1000:44 {gpu0}", lines)
        self.assertIn(f"chmod 0660 {gpu0}", lines)

    def test_bind_dev_nodes_fails_closed_on_malformed_params(self):
        for bad in (
            "DeviceFileUID: 1000\nDeviceFileGID: 44\n",
            "DeviceFileUID: 4294967296\nDeviceFileGID: 0\nDeviceFileMode: 438\n",
        ):
            proc, lines, _ = self._run_bind_dev_nodes(bad)
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(lines, [])


if __name__ == "__main__":
    unittest.main()
