import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class AgentPythonEnvironmentTests(unittest.TestCase):
    def test_setup_isolated_and_recoverable(self):
        setup = json.loads((ROOT / ".agents/environment.json").read_text())["install"]
        self.assertNotIn("PIP_BREAK_SYSTEM_PACKAGES", setup)
        self.assertIn('SCARF_ANALYTICS=false npm install -g --prefix "$HOME/.local" gitnexus@1.6.3', setup)
        start = setup.index('python3 -I -m venv --upgrade "$PWD/target/agent-venv";')
        end = setup.index('; if ! type -P gitnexus', start)
        fragment = setup[start:end]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bindir = root / "bin"
            bindir.mkdir()
            fake = bindir / "python3"
            fake.write_text(
                '#!/bin/sh\n'
                'test "$1 $2 $3 $4" = "-I -m venv --upgrade" || exit 90\n'
                'test ! -f fail-venv || exit 94\n'
                'mkdir -p "$5/bin"\n'
                'cat > "$5/bin/python" <<\'EOF\'\n'
                '#!/bin/sh\n'
                'test "$1 $2 $3 $4 $5" = "-I -m pip --isolated install" || exit 91\n'
                'test "$6 $7 $8" = "--disable-pip-version-check -r requirements-ci.txt" || exit 92\n'
                'test ! -f fail-pip || exit 93\n'
                'printf "installed\\n" >> installs\n'
                'EOF\n'
                'chmod +x "$5/bin/python"\n'
            )
            fake.chmod(0o755)
            env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}")

            def run():
                return subprocess.run(
                    ["bash", "-c", f'set -e; {fragment}; command -v python'],
                    cwd=root, env=env, text=True, capture_output=True, check=False,
                )

            (root / "fail-venv").touch()
            self.assertEqual(run().returncode, 94)
            self.assertFalse((root / "installs").exists())
            (root / "fail-venv").unlink()
            (root / "fail-pip").touch()
            self.assertEqual(run().returncode, 93)
            self.assertFalse((root / "installs").exists())
            (root / "fail-pip").unlink()
            for count in (1, 2):
                result = run()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(Path(result.stdout.strip()).resolve(),
                                 (root / "target/agent-venv/bin/python").resolve())
                self.assertEqual(len((root / "installs").read_text().splitlines()), count)


if __name__ == "__main__":
    unittest.main()
