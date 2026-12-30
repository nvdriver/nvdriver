"""install.sh verify: a loaded nvidia_rs from an older build is not taken for the new one (#175)."""
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ID = bytes(range(1, 21))


class SameBuildTests(unittest.TestCase):
    def run_check(self, loaded_id, readelf_output=f"    Build ID: {ID.hex()}\n", readelf_exit=0):
        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            (tmp / "readelf").write_text(
                "#!/bin/sh\n"
                f"if [ \"$LC_ALL\" = C ]; then\n  printf '%s' '{readelf_output}'\n"
                f"else\n  printf '%s\\n' '    Build-ID: {ID.hex()}'\nfi\n"
                f"exit {readelf_exit}\n"
            )
            (tmp / "readelf").chmod(0o755)
            (tmp / "sys/module/notes").mkdir(parents=True)
            if loaded_id is not None:
                header = b"".join(n.to_bytes(4, "little") for n in (4, len(loaded_id), 3)) + b"GNU\0"
                (tmp / "sys/module/notes/.note.gnu.build-id").write_bytes(header + loaded_id)
            script = ('set -euo pipefail; PATH="$1:$PATH"; unset LC_ALL; export LANG=de_DE.UTF-8; '
                      '. "$2"; nv_rs_module_runs_file module x.ko "$1/sys"')
            return subprocess.run(["bash", "-c", script, "bash", d, str(ROOT / "tools/desktop_release.sh")],
                                  capture_output=True).returncode

    def test_the_same_build_passes_under_a_non_english_locale(self):
        self.assertEqual(self.run_check(ID), 0)

    def test_another_build_with_the_same_c_sources_fails(self):
        self.assertEqual(self.run_check(bytes(20)), 1)

    def test_a_missing_build_id_is_not_verified(self):
        self.assertNotEqual(self.run_check(None), 0)
        self.assertNotEqual(self.run_check(ID, readelf_output=""), 0)

    def test_readelf_error_is_not_verified_even_after_output(self):
        self.assertNotEqual(self.run_check(ID, readelf_exit=1), 0)

    def test_missing_readelf_stops_before_installation(self):
        source = (ROOT / "install.sh").read_text()
        preflight = source[:source.index("# shellcheck source=tools/install_host_helpers.sh")]
        command = 'command() { [ "$2" = sudo ]; }\n'
        result = subprocess.run(["bash", "-c", command + preflight], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("needs readelf", result.stderr)
        self.assertLess(source.index("command -v readelf"), source.index('echo "== build =="'))

    def test_missing_built_id_stops_before_unload(self):
        source = (ROOT / "install.sh").read_text()
        start = source.index("make modules\n") + len("make modules\n")
        end = source.index("KO_FILES=", start)
        command = "nv_rs_module_file_build_id() { return 1; }\n"
        result = subprocess.run(["bash", "-c", command + source[start:end]], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("build ID", result.stderr)
        self.assertLess(end, source.index('echo "== unload =="'))
        command = "nv_rs_module_file_build_id() { echo 0102; }\nmodinfo() { echo fixture; }\n"
        result = subprocess.run(["bash", "-c", command + source[start:end]], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0)

    def test_install_runs_the_check(self):
        self.assertIn('nv_rs_module_runs_build_id nvidia_rs "$built_id" ||',
                      (ROOT / "install.sh").read_text())


if __name__ == "__main__":
    unittest.main()
