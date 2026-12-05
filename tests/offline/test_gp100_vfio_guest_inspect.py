import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools/gp100_vfio_guest_inspect.py"

spec = importlib.util.spec_from_file_location("guest_inspect", TOOL)
mod = importlib.util.module_from_spec(spec)
sys.path.insert(0, str(ROOT / "tools"))
spec.loader.exec_module(mod)


class GuestInspectTests(unittest.TestCase):
    def tree(self, root: Path, *, prom: Path | None = None):
        devices = root / "bus/pci/devices"
        devices.mkdir(parents=True)
        if prom is None:
            return
        dev = devices / mod.GUEST_BDF
        dev.mkdir()
        values = {**mod.IDENTITY}
        for name, value in values.items():
            (dev / name).write_text(hex(value))
        (dev / "power_state").write_text("D0\n")
        with (dev / "resource0").open("wb") as stream:
            stream.truncate(mod.MAP_SIZE)
        with (dev / "resource0").open("r+b") as stream:
            stream.seek(0)
            stream.write(mod.BOOT0.to_bytes(4, "little"))
            stream.seek(mod.PROM_OFFSET)
            stream.write(prom.read_bytes())

    def run_tool(self, root: Path):
        proc = subprocess.run(
            [sys.executable, str(TOOL), "--confirm-bdf", mod.GUEST_BDF,
             "--sys-root", str(root), "--test-fixture"],
            text=True, capture_output=True,
        )
        return proc, json.loads(proc.stdout)

    def test_no_device_fails_closed(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.tree(root)
            proc, report = self.run_tool(root)
            self.assertEqual(proc.returncode, 2)
            self.assertEqual(report["status"], "refused")
            self.assertFalse(report["live_prom_proven"])

    def test_exact_fixture_is_never_live_evidence(self):
        prom = os.environ.get("GP100_PROM_FIXTURE")
        if not prom:
            self.skipTest("set GP100_PROM_FIXTURE to test the exact PROM")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.tree(root, prom=Path(prom))
            proc, report = self.run_tool(root)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(report["status"], "verified_fixture_only")
            self.assertEqual(report["evidence"], "fixture_only")
            self.assertFalse(report["live_prom_proven"])
            self.assertFalse(report["launch_ready"])
            self.assertEqual(report["prom"]["provenance_token"], mod.PROVENANCE_TOKEN)
            self.assertEqual(report["prom"]["pcir_chain_sha256"], mod.PCIR_CHAIN_SHA256)
            self.assertEqual(report["prom"]["authenticated_sha256"], mod.AUTHENTICATED_SHA256)
            self.assertEqual(report["prom"]["authenticated_bytes"], mod.AUTHENTICATED_BYTES)
            self.assertLessEqual(report["prom"]["parser_source_end"], mod.AUTHENTICATED_BYTES)

    def test_non_sys_root_without_fixture_flag_is_refused(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with self.assertRaisesRegex(mod.InspectError, "requires --test-fixture"):
                mod.inspect(sys_root=root, test_fixture=False)


if __name__ == "__main__":
    unittest.main()
