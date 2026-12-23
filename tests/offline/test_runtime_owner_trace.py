"""Compile runtime owner stop, reclaim, and worker lifecycle on the host."""

import os
from pathlib import Path
import platform
import shlex
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
C_HARNESS = Path(__file__).with_suffix(".c")
EXPECTED_SCHEDULES = 9


def section(source: str, start: str, end: str = "\n}\n") -> str:
    count = source.count(start)
    if count != 1:
        raise AssertionError(f"expected unique anchor {start!r}, found {count}")
    first = source.index(start)
    return source[first : source.index(end, first) + len(end)]


def _c_compiler() -> list[str]:
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


def _extract_worker() -> str:
    owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
    return "\n".join(
        section(owner, signature)
        for signature in (
            "static int runtime_kthread_fn(",
            "static struct nv_rs_gpu_owner *find_runtime_owner(",
            "static void nv_rs_runtime_publish_ready_cb(",
            "int nv_rs_runtime_park_wait(",
            "static bool nv_rs_gpu_owner_runtime_reclaim_locked(",
            "static bool nv_rs_gpu_owner_runtime_stop_impl(",
            "static bool nv_rs_runtime_stop_pending(",
            "static int open_gpu_locked(",
        )
    )


class RuntimeOwnerTraceTests(unittest.TestCase):
    def _run(self, args, cwd, timeout, label):
        run = subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=timeout)
        self.assertEqual(run.returncode, 0, f"{label} failed:\n{run.stdout}{run.stderr}")
        return run

    def _build_and_run(self, cc_cmd: list[str]) -> subprocess.CompletedProcess[str]:
        worker = _extract_worker()
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "worker.inc").write_text(worker, encoding="utf-8")
            exe = out / "trace"
            self._run(
                [*cc_cmd, "-fPIC", "-std=c11", "-Wall", "-Wextra", "-Werror",
                 "-I", tmp, str(C_HARNESS), "-o", str(exe)],
                ROOT, 60, "C build",
            )
            run = self._run([str(exe)], out, 10, "trace binary")
            lines = run.stdout.splitlines()
            self.assertEqual(len(lines), EXPECTED_SCHEDULES, run.stdout)
            self.assertEqual(len(set(lines)), EXPECTED_SCHEDULES, run.stdout)
            return run

    def test_worker_schedules(self):
        self._build_and_run(_c_compiler())

    @unittest.skipUnless(platform.system() == "Linux", "Linux compiler regression")
    def test_worker_with_non_pie_compiler_default(self):
        self._build_and_run([*_c_compiler(), "-fno-pie"])


if __name__ == "__main__":
    unittest.main()
