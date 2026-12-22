"""Link the runtime kthread worker to its Rust hold/teardown path on the host."""

import importlib.util
import os
from pathlib import Path
import platform
import shlex
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
KERNEL = ROOT / "src/nvidia/kernel"
C_HARNESS = Path(__file__).with_suffix(".c")
RS_HARNESS = Path(__file__).with_suffix(".rs")
EXPECTED_SCHEDULES = 21


def _load_resolve_rustc():
    spec = importlib.util.spec_from_file_location(
        "_runtime_owner_trace_ensure_host_rlibs",
        ROOT / "tools/ensure_host_rlibs.py",
    )
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load tools/ensure_host_rlibs.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.resolve_rustc


resolve_rustc = _load_resolve_rustc()


def section(source: str, start: str, end: str = "\n}\n") -> str:
    count = source.count(start)
    if count != 1:
        raise AssertionError(f"expected unique anchor {start!r}, found {count}")
    first = source.index(start)
    return source[first : source.index(end, first) + len(end)]


def _c_compiler() -> list[str]:
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


def _extract_sources() -> tuple[str, str]:
    owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
    bar = (KERNEL / "bar1_bringup.rs").read_text(encoding="utf-8")
    pmu = (KERNEL / "pmu_bringup.rs").read_text(encoding="utf-8")
    adapter = (KERNEL / "adapter_start.rs").read_text(encoding="utf-8")

    worker = "\n".join(
        section(owner, signature)
        for signature in (
            "static int runtime_kthread_fn(",
            "static struct nv_rs_gpu_owner *find_runtime_owner(",
            "static void nv_rs_runtime_publish_ready_cb(",
            "int nv_rs_runtime_park_wait(",
            "void nv_rs_runtime_gr_reset_complete(",
            "void nv_rs_runtime_hshub_get_args(",
            "void nv_rs_runtime_hshub_complete(",
            "static bool nv_rs_gpu_owner_runtime_reclaim_locked(",
            "static bool nv_rs_gpu_owner_runtime_stop_impl(",
            "static bool nv_rs_runtime_stop_pending(",
            "static int open_gpu_locked(",
        )
    )
    run_hold = section(bar, "pub(crate) fn run_runtime_hold(")
    dispatch = section(
        run_hold,
        "let startup = startup.and_then(",
        "\n        });",
    )
    harness = RS_HARNESS.read_text(encoding="utf-8")
    if harness.count("// DISPATCH") != 1:
        raise AssertionError("expected unique // DISPATCH placeholder")
    rust = "\n".join([
        section(
            bar,
            "#[derive(Clone, Copy)]\npub(crate) enum RuntimeHoldError",
            "pub(crate) slot: usize,\n}",
        ),
        section(bar, "fn compose_runtime_hold_result("),
        section(pmu, "const STEPS_ALL:", ";"),
        section(pmu, "fn level_status("),
        section(adapter, "fn finish_stage_teardown("),
        harness.replace("// DISPATCH", dispatch),
    ])
    return worker, rust


class RuntimeOwnerTraceTests(unittest.TestCase):
    def _build_and_run(self, cc_cmd: list[str]) -> subprocess.CompletedProcess[str]:
        worker, rust = _extract_sources()
        rustc = resolve_rustc(None)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "worker.inc").write_text(worker, encoding="utf-8")
            (out / "trace.rs").write_text(rust, encoding="utf-8")
            obj = out / "owner.o"
            exe = out / "trace"
            compile_c = subprocess.run(
                [
                    *cc_cmd,
                    "-fPIC",
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-I",
                    tmp,
                    "-c",
                    str(C_HARNESS),
                    "-o",
                    str(obj),
                ],
                cwd=ROOT,
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(
                compile_c.returncode,
                0,
                f"C compile failed:\n{compile_c.stdout}{compile_c.stderr}",
            )
            link_rs = subprocess.run(
                [
                    str(rustc),
                    "--edition=2024",
                    "-Dwarnings",
                    "-C",
                    f"link-arg={obj}",
                    str(out / "trace.rs"),
                    "-o",
                    str(exe),
                ],
                cwd=ROOT,
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(
                link_rs.returncode,
                0,
                f"Rust link failed:\n{link_rs.stdout}{link_rs.stderr}",
            )
            run = subprocess.run(
                [str(exe)],
                cwd=tmp,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(
                run.returncode,
                0,
                f"trace binary failed:\n{run.stdout}{run.stderr}",
            )
            lines = run.stdout.splitlines()
            self.assertEqual(len(lines), EXPECTED_SCHEDULES, run.stdout)
            self.assertEqual(len(set(lines)), EXPECTED_SCHEDULES, run.stdout)
            return run

    def test_worker_schedules(self):
        self._build_and_run(_c_compiler())

    @unittest.skipUnless(platform.system() == "Linux", "Linux compiler regression")
    def test_worker_links_with_non_pie_compiler_default(self):
        # Reproduce a compiler that defaults to non-PIE codegen (#533): -fPIC
        # appended in _build_and_run must override -fno-pie for PIE Rust link.
        self._build_and_run([*_c_compiler(), "-fno-pie"])


if __name__ == "__main__":
    unittest.main()
