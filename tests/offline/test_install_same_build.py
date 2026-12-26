"""install.sh verify: a loaded nvidia_rs from an older build is not taken for the new one (#175)."""
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ID = bytes(range(1, 21))


class SameBuildTests(unittest.TestCase):
    def run_check(self, loaded_id, readelf_output=f"    Build ID: {ID.hex()}\n"):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            (tmp / "readelf").write_text(f"#!/bin/sh\nprintf '%s' '{readelf_output}'\n")
            (tmp / "readelf").chmod(0o755)
            (tmp / "module/notes").mkdir(parents=True)
            if loaded_id is not None:
                header = b"".join(n.to_bytes(4, "little") for n in (4, len(loaded_id), 3)) + b"GNU\0"
                (tmp / "module/notes/.note.gnu.build-id").write_bytes(header + loaded_id)
            script = 'set -euo pipefail; PATH="$1:$PATH"; . "$2"; nvdriver_same_build x.ko "$1/module"'
            return subprocess.run(["bash", "-c", script, "bash", d, str(ROOT / "tools/install_host_helpers.sh")],
                                  capture_output=True).returncode

    def test_the_same_build_passes(self):
        self.assertEqual(self.run_check(ID), 0)

    def test_another_build_with_the_same_c_sources_fails(self):
        self.assertEqual(self.run_check(bytes(20)), 1)

    def test_a_module_without_a_build_id_is_left_to_srcversion(self):
        self.assertEqual(self.run_check(None), 0)
        self.assertEqual(self.run_check(ID, readelf_output=""), 0)

    def test_install_runs_the_check(self):
        self.assertIn("nvdriver_same_build kernel-open/nvidia_rs.ko /sys/module/nvidia_rs ||",
                      (ROOT / "install.sh").read_text())


if __name__ == "__main__":
    unittest.main()
