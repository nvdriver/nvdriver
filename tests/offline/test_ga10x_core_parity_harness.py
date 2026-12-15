"""Offline, mocked safety checks for the GA10x core parity harness.

No GPU, CUDA, NVML, sysfs or driver access is required.  Every external effect
is patched, so these tests pin the bounded-phase, identity-gate, fail-fast and
truthful-PASS contract without touching hardware.
"""

import contextlib
import ctypes
import importlib.util
import io
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "vm" / "ga10x_core_parity.py"

BDF = "0000:02:00.0"
# Windows cannot create a directory whose name contains ':' (the production
# BDF separator), so filesystem-backed fixtures use a hyphen placeholder
# there.  MemoryProcFixture below pins the canonical BDF and both required
# proc paths in memory on every platform.
FS_BDF = BDF if os.name != "nt" else "0000-02-00-0"
UUID = "GPU-12345678-1234-1234-1234-123456789abc"

CHECK_NAMES = (
    "check_nvml_pcie",
    "check_nvml_memory",
    "check_nvml_clocks_pstate_util",
    "check_nvml_thermal",
    "check_nvml_power",
    "check_device_traits",
    "check_vec_add",
    "check_fp64_int32_shfl",
    "check_streams_pinned",
    "check_async_alloc",
    "check_managed",
    "check_graph",
    "check_vmm",
    "check_ipc",
    "check_hwmon",
    "check_proc",
    "check_rc_fault_and_recovery",
)


def load(name="ga10x_core_parity_harness"):
    spec = importlib.util.spec_from_file_location(name, SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


PARITY = load()


class FakeGpu:
    instances = []

    def __init__(self, bdf=None, gpu_uuid=None):
        self.bdf, self.uuid = bdf, gpu_uuid
        self.name = "NVIDIA RTX A400"
        self.sm = (8, 6)
        self.sm_count = 6
        self.closed = False
        FakeGpu.instances.append(self)

    def close(self):
        self.closed = True


class FakeNvml:
    instances = []

    def __init__(self, bdf=None):
        self.bdf = bdf
        FakeNvml.instances.append(self)


class PowerNvml:
    """Minimal real check_nvml_power peer; records mutating Set calls."""

    def __init__(self):
        self.h = object()
        self.limit = 250000
        self.set_calls = []

    def uint(self, name, *args, required=True):
        if name == "nvmlDeviceGetPowerUsage":
            return 240000
        if name in ("nvmlDeviceGetPowerManagementLimit",
                    "nvmlDeviceGetEnforcedPowerLimit"):
            return self.limit
        raise AssertionError(f"unexpected NVML uint {name}")

    def call(self, name, *args):
        if name == "nvmlDeviceGetPowerManagementLimitConstraints":
            mn, mx = args[1], args[2]
            mn._obj.value = 100000
            mx._obj.value = 300000
            return 0
        raise AssertionError(f"unexpected NVML call {name}")

    def raw(self, name, *args):
        if name == "nvmlDeviceSetPowerManagementLimit":
            value = args[1].value
            self.set_calls.append(value)
            self.limit = value
            return 0
        raise AssertionError(f"unexpected NVML raw {name}")


def fake_identity(nv, st, bdf, gpu_uuid, expect_device=None, expect_subsystem=None):
    st.update(busid=bdf, nvml_name="NVIDIA RTX A400")
    return "nvml identity ok"


def run_main(argv, overrides=None, supervise=True):
    argv = list(argv)
    if supervise and "--externally-supervised" not in argv:
        argv.append("--externally-supervised")
    mocks = {name: mock.Mock(return_value="ok") for name in CHECK_NAMES}
    mocks["check_source_identity"] = mock.Mock(return_value="source identity ok")
    mocks["check_nvml_identity"] = mock.Mock(side_effect=fake_identity)
    patches = dict(mocks)
    patches.update({"Nvml": FakeNvml, "Gpu": FakeGpu})
    patches.update(overrides or {})
    FakeGpu.instances, FakeNvml.instances = [], []
    out, err = io.StringIO(), io.StringIO()
    with mock.patch.multiple(PARITY, **patches), \
            mock.patch.object(sys, "argv", [str(SCRIPT)] + argv), \
            contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        try:
            rc = PARITY.main()
        except SystemExit as exc:
            rc = exc.code
    return types.SimpleNamespace(rc=rc, out=out.getvalue(), err=err.getvalue(), mocks=mocks)


class ImportIsInert(unittest.TestCase):
    def test_import_and_help_never_open_gpu_libraries(self):
        with mock.patch.object(
                ctypes, "CDLL",
                side_effect=AssertionError("GPU library was loaded")):
            fresh = load("ga10x_core_parity_inert")
            out = io.StringIO()
            with mock.patch.object(sys, "argv", [str(SCRIPT), "--help"]), \
                    contextlib.redirect_stdout(out), \
                    self.assertRaises(SystemExit) as caught:
                fresh.main()
        self.assertEqual(caught.exception.code, 0)
        self.assertIn("--phase", out.getvalue())
        self.assertIn("--allow-xid31", out.getvalue())
        self.assertIn("--allow-post-fault-recovery", out.getvalue())


class PhaseSelection(unittest.TestCase):
    def test_default_runs_only_the_identity_gate(self):
        res = run_main(["--bdf", BDF, "--uuid", UUID])
        self.assertEqual(res.rc, 0, res.out)
        self.assertIn("identity_source", res.out)
        self.assertIn("identity_nvml", res.out)
        self.assertEqual(FakeGpu.instances, [])
        self.assertNotIn("rc_xid31", res.out)
        self.assertNotIn("cuda_vec_add", res.out)
        self.assertIn("GA10X_CORE_PARITY_SUBSET_PASS phases=identity", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_PASS\n", res.out)

    def test_selected_phase_limits_work(self):
        res = run_main(["--bdf", BDF, "--uuid", UUID, "--phase", "hwmon"])
        self.assertEqual(res.rc, 0, res.out)
        res.mocks["check_hwmon"].assert_called_once()
        res.mocks["check_vec_add"].assert_not_called()
        res.mocks["check_ipc"].assert_not_called()
        res.mocks["check_rc_fault_and_recovery"].assert_not_called()
        self.assertEqual(FakeGpu.instances, [])

    def test_normalize_phases_defaults_to_identity_and_orders_fault_last(self):
        self.assertEqual(PARITY.normalize_phases(None), ["identity"])
        self.assertEqual(PARITY.normalize_phases(["fault", "cuda"]), ["cuda", "fault"])
        all_phases = PARITY.normalize_phases(["all"])
        self.assertIn("cuda", all_phases)
        self.assertEqual(all_phases[-1], "fault")


class FailFast(unittest.TestCase):
    def test_identity_mismatch_stops_before_cuda_and_later_phases(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "all", "--allow-xid31"],
            {"check_nvml_identity": mock.Mock(side_effect=RuntimeError("uuid mismatch"))})
        self.assertEqual(res.rc, 1)
        self.assertIn("GA10X_CORE_PARITY_FAIL", res.out)
        self.assertEqual(FakeGpu.instances, [])
        res.mocks["check_hwmon"].assert_not_called()
        res.mocks["check_rc_fault_and_recovery"].assert_not_called()

    def test_child_timeout_stops_remaining_checks_without_reopening(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "cuda"],
            {"check_vec_add": mock.Mock(side_effect=subprocess.TimeoutExpired("vec-add", 5))})
        self.assertEqual(res.rc, 1)
        res.mocks["check_fp64_int32_shfl"].assert_not_called()
        res.mocks["check_graph"].assert_not_called()
        self.assertEqual(len(FakeGpu.instances), 1)
        self.assertFalse(FakeGpu.instances[0].closed)
        self.assertIn("CLEANUP deferred", res.out)
        self.assertIn("no reset/unbind/reopen", res.out)

    def test_fault_requires_explicit_opt_in(self):
        for argv in (["--phase", "all"], ["--phase", "fault"]):
            res = run_main(["--bdf", BDF, "--uuid", UUID] + argv)
            self.assertEqual(res.rc, 2)
            self.assertIn("--allow-xid31", res.err)
            self.assertEqual(FakeGpu.instances, [])

    def test_phase_validation_rejects_child_and_pm_without_opt_in(self):
        res = run_main(["--child", "vec-add"])
        self.assertEqual(res.rc, 2)
        self.assertIn("--bdf and --uuid", res.err)

        res = run_main(["--bdf", BDF, "--uuid", UUID, "--child", "rc-fault"])
        self.assertEqual(res.rc, 2)
        self.assertIn("--allow-xid31", res.err)

        for argv in (["--phase", "pm"], ["--test-pm-suspend"]):
            res = run_main(["--bdf", BDF, "--uuid", UUID] + argv)
            self.assertEqual(res.rc, 2)
            self.assertIn("outside the bounded", res.err)

    def test_post_fault_recovery_requires_the_fault_phase(self):
        res = run_main(["--bdf", BDF, "--uuid", UUID,
                        "--phase", "hwmon", "--allow-post-fault-recovery"])
        self.assertEqual(res.rc, 2)
        self.assertIn("requires --phase fault", res.err)


class TruthfulPass(unittest.TestCase):
    def test_partial_scope_never_prints_the_full_pass_token(self):
        res = run_main([
            "--bdf", BDF, "--uuid", UUID,
            "--phase", "identity", "--phase", "nvml", "--phase", "cuda",
            "--phase", "ipc", "--phase", "hwmon", "--phase", "proc",
        ])
        self.assertEqual(res.rc, 0, res.out)
        self.assertIn("GA10X_CORE_PARITY_SUBSET_PASS phases=", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_PASS", res.out)

    def test_full_scope_runs_fault_last_and_then_prints_pass(self):
        res = run_main([
            "--bdf", BDF, "--uuid", UUID, "--phase", "all", "--allow-xid31",
            "--allow-post-fault-recovery",
        ])
        self.assertEqual(res.rc, 0, res.out)
        out = res.out
        self.assertIn("GA10X_CORE_PARITY_PASS", out)
        self.assertGreater(out.index("rc_xid31_illegal_address_recovery"),
                           out.index("hwmon_nvdriver"))
        self.assertGreater(out.index("rc_xid31_illegal_address_recovery"),
                           out.index("proc_driver_nvidia"))
        res.mocks["check_rc_fault_and_recovery"].assert_called_once()
        self.assertTrue(FakeGpu.instances[0].closed)

    def test_full_scope_without_recovery_is_incomplete_not_pass(self):
        res = run_main([
            "--bdf", BDF, "--uuid", UUID, "--phase", "all", "--allow-xid31",
        ])
        self.assertEqual(res.rc, PARITY.EXIT_INCOMPLETE, res.out)
        self.assertIn("GA10X_CORE_PARITY_INCOMPLETE", res.out)
        self.assertIn("skipped=rc_xid31_recovery_not_run", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_PASS", res.out)
        res.mocks["check_rc_fault_and_recovery"].assert_called_once()

    def test_full_scope_required_skip_is_incomplete_not_pass(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "all", "--allow-xid31",
             "--allow-post-fault-recovery"],
            {"check_nvml_pcie": mock.Mock(side_effect=PARITY.Skip("pcie unsupported"))})
        self.assertEqual(res.rc, PARITY.EXIT_INCOMPLETE, res.out)
        self.assertIn("GA10X_CORE_PARITY_INCOMPLETE", res.out)
        self.assertIn("skipped=nvml_pcie", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_PASS", res.out)

    def test_subset_required_skip_is_incomplete_and_nonzero(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "nvml"],
            {"check_nvml_pcie": mock.Mock(side_effect=PARITY.Skip("pcie unsupported"))})
        self.assertEqual(res.rc, PARITY.EXIT_INCOMPLETE, res.out)
        self.assertIn("GA10X_CORE_PARITY_INCOMPLETE", res.out)
        self.assertIn("skipped=nvml_pcie", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_SUBSET_PASS", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_PASS", res.out)

    def test_finish_subset_missing_row_is_incomplete_and_nonzero(self):
        r = PARITY.Runner()
        r.rows = [(name, "PASS", False) for name in PARITY.PHASE_CHECKS["nvml"]
                  if name != "nvml_pcie"]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = PARITY.finish(r, ["nvml"])
        self.assertEqual(rc, PARITY.EXIT_INCOMPLETE)
        self.assertIn("GA10X_CORE_PARITY_INCOMPLETE", out.getvalue())
        self.assertIn("missing=nvml_pcie", out.getvalue())
        self.assertNotIn("GA10X_CORE_PARITY_SUBSET_PASS", out.getvalue())

    def test_finish_requires_every_expected_row(self):
        rows = []
        for phase in PARITY.FULL_PHASES:
            for name in PARITY.PHASE_CHECKS[phase]:
                rows.append((name, "PASS", False))
        rows = [row for row in rows if row[0] != "cuda_vec_add"]
        r = PARITY.Runner()
        r.rows = rows
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = PARITY.finish(r, PARITY.FULL_PHASES)
        self.assertEqual(rc, PARITY.EXIT_INCOMPLETE)
        self.assertIn("GA10X_CORE_PARITY_INCOMPLETE", out.getvalue())
        self.assertIn("missing=cuda_vec_add", out.getvalue())
        self.assertNotIn("GA10X_CORE_PARITY_PASS", out.getvalue())

    def test_optional_skip_remains_optional_and_counted(self):
        rows = []
        for phase in PARITY.FULL_PHASES:
            for name in PARITY.PHASE_CHECKS[phase]:
                rows.append((name, "PASS", False))
        rows.append(("optional_probe", "SKIP", True))
        r = PARITY.Runner()
        r.rows = rows
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = PARITY.finish(r, PARITY.FULL_PHASES)
        self.assertEqual(rc, 0)
        self.assertIn("GA10X_CORE_PARITY_PASS", out.getvalue())
        self.assertIn("optional_skips=optional_probe", out.getvalue())
        self.assertIn("'SKIP': 1", out.getvalue())


class FaultRecovery(unittest.TestCase):
    def setUp(self):
        self.calls = []

        def fake_run(args, timeout=None):
            self.calls.append(list(args))
            stdout = "RC_FAULT_700\n" if args[0] == "rc-fault" else "VEC_ADD_CHILD_OK\n"
            return types.SimpleNamespace(returncode=0, stdout=stdout, stderr="")

        self.fake_run = fake_run
        self.parent = mock.Mock(return_value=None)

    def test_fault_without_recovery_stops_after_700(self):
        with mock.patch.multiple(PARITY, run_child=self.fake_run,
                                 vec_add_check=self.parent):
            text = PARITY.check_rc_fault_and_recovery(object())
        self.assertEqual(self.calls, [["rc-fault"]])
        self.parent.assert_not_called()
        self.assertIn("recovery opens not authorized", text)

    def test_explicit_recovery_runs_fresh_and_parent_checks(self):
        with mock.patch.multiple(PARITY, run_child=self.fake_run,
                                 vec_add_check=self.parent):
            text = PARITY.check_rc_fault_and_recovery(object(), allow_recovery=True)
        self.assertEqual(self.calls, [["rc-fault"], ["vec-add"]])
        self.parent.assert_called_once()
        self.assertIn("fresh process ok", text)

    def test_fault_failure_never_runs_recovery(self):
        def failing_run(args, timeout=None):
            self.calls.append(list(args))
            return types.SimpleNamespace(returncode=1, stdout="", stderr="timeout")

        for allow in (False, True):
            self.calls.clear()
            with self.subTest(allow_recovery=allow), \
                    mock.patch.multiple(PARITY, run_child=failing_run,
                                        vec_add_check=self.parent):
                with self.assertRaises(RuntimeError):
                    PARITY.check_rc_fault_and_recovery(object(), allow_recovery=allow)
            self.assertEqual(self.calls, [["rc-fault"]])
            self.parent.assert_not_called()
            self.parent.reset_mock()

    def test_unrelated_teardown_status_blocks_recovery(self):
        def failing_run(args, timeout=None):
            self.calls.append(list(args))
            return types.SimpleNamespace(
                returncode=4,
                stdout="RC_FAULT_RESULT: cuCtxSynchronize=700 cuCtxDestroy_v2=201\n",
                stderr="")

        with mock.patch.multiple(PARITY, run_child=failing_run,
                                 vec_add_check=self.parent):
            with self.assertRaises(RuntimeError):
                PARITY.check_rc_fault_and_recovery(object(), allow_recovery=True)
        self.assertEqual(self.calls, [["rc-fault"]])
        self.parent.assert_not_called()

    def test_main_fault_without_recovery_does_not_open_again(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "fault", "--allow-xid31"],
            {"check_rc_fault_and_recovery": PARITY.check_rc_fault_and_recovery,
             "run_child": self.fake_run, "vec_add_check": self.parent})
        self.assertEqual(res.rc, PARITY.EXIT_INCOMPLETE, res.out)
        self.assertEqual(self.calls, [["rc-fault"]])
        self.parent.assert_not_called()
        self.assertIn("rc_xid31_recovery_not_run", res.out)
        self.assertIn("GA10X_CORE_PARITY_INCOMPLETE", res.out)
        self.assertNotIn("GA10X_CORE_PARITY_SUBSET_PASS", res.out)

    def test_main_explicit_recovery_runs_both_checks(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "fault", "--allow-xid31",
             "--allow-post-fault-recovery"],
            {"check_rc_fault_and_recovery": PARITY.check_rc_fault_and_recovery,
             "run_child": self.fake_run, "vec_add_check": self.parent})
        self.assertEqual(res.rc, 0, res.out)
        self.assertEqual(self.calls, [["rc-fault"], ["vec-add"]])
        self.parent.assert_called_once()
        self.assertNotIn("rc_xid31_recovery_not_run", res.out)


class AsyncCleanup(unittest.TestCase):
    def _gpu(self, alloc_rc, destroy_rc):
        class Cu:
            def has(self, name):
                return True

            def call(self, name, *args):
                if name in ("cuStreamCreate", "cuMemHostAlloc"):
                    args[0]._obj.value = 1
                return 0

            def raw(self, name, *args):
                if name == "cuMemAllocAsync":
                    args[0]._obj.value = 3
                    return alloc_rc
                if name == "cuStreamDestroy_v2":
                    return destroy_rc
                return 0

        class Gpu:
            def __init__(self):
                self.cu = Cu()

            def launch(self, *args, **kwargs):
                return None

        return Gpu()

    def test_skip_with_failed_stream_destroy_is_hard_failure(self):
        with self.assertRaises(RuntimeError) as caught:
            PARITY.check_async_alloc(self._gpu(PARITY.CUDA_ERROR_NOT_SUPPORTED, 1))
        self.assertIn("cleanup failed", str(caught.exception))
        self.assertNotIsInstance(caught.exception, PARITY.Skip)

    def test_skip_with_healthy_cleanup_stays_skip(self):
        with self.assertRaises(PARITY.Skip):
            PARITY.check_async_alloc(self._gpu(PARITY.CUDA_ERROR_NOT_SUPPORTED, 0))

    def test_primary_hard_failure_is_preserved(self):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            with self.assertRaises(PARITY.CudaError):
                PARITY.check_async_alloc(self._gpu(1, 1))
        self.assertIn("cleanup failed after primary CudaError", err.getvalue())

    def test_cleanup_helper_treats_skip_as_hard_failure(self):
        try:
            raise PARITY.Skip("capability absent")
        except PARITY.Skip:
            with self.assertRaises(RuntimeError) as caught:
                PARITY._raise_cleanup_failure(["cuStreamDestroy_v2 rc=1"])
        self.assertIn("cleanup failed", str(caught.exception))


class NvmlMemoryAccounting(unittest.TestCase):
    MIB = 1 << 20

    def _nv(self, total, used, free, reserved, v1_free=None, v2_used=None):
        class MemoryNvml:
            h = object()

            def call(self, name, *args):
                if name == "nvmlDeviceGetMemoryInfo":
                    m = args[1]._obj
                    m.total = total
                    m.used = used
                    m.free = free if v1_free is None else v1_free
                    return 0
                raise AssertionError(f"unexpected NVML call {name}")

            def opt(self, name, *args):
                if name == "nvmlDeviceGetMemoryInfo_v2":
                    m = args[1]._obj
                    m.total = total
                    m.used = used if v2_used is None else v2_used
                    m.free = free
                    m.reserved = reserved
                    return True
                if name == "nvmlDeviceGetBAR1MemoryInfo":
                    return False
                return False

        return MemoryNvml()

    def test_v2_used_includes_reserved(self):
        text = PARITY.check_nvml_memory(
            self._nv(8192 * self.MIB, 256 * self.MIB, 7936 * self.MIB, 256 * self.MIB), {})
        self.assertIn("v2(reserved=256MiB)", text)

    def test_v2_used_plus_free_over_total_fails(self):
        with self.assertRaises(RuntimeError):
            PARITY.check_nvml_memory(
                self._nv(8192 * self.MIB, 256 * self.MIB, 8000 * self.MIB, 0,
                         v1_free=7936 * self.MIB), {})

    def test_v2_reserved_greater_than_used_fails(self):
        with self.assertRaises(RuntimeError):
            PARITY.check_nvml_memory(
                self._nv(8192 * self.MIB, 256 * self.MIB, 7936 * self.MIB, 257 * self.MIB), {})

    def test_v2_used_above_total_fails_inside_sum_tolerance(self):
        # v1 is self-consistent (used=total, free=0).  v2 reports one byte
        # above total, which the one-MiB sum tolerance cannot catch.
        with self.assertRaises(RuntimeError):
            PARITY.check_nvml_memory(
                self._nv(8192 * self.MIB, 8192 * self.MIB, 0, 0,
                         v2_used=8192 * self.MIB + 1), {})


class NvmlPcieBounds(unittest.TestCase):
    def _check(self, gen=1, max_gen=4, width=8, max_width=8):
        values = {
            "nvmlDeviceGetCurrPcieLinkGeneration": gen,
            "nvmlDeviceGetMaxPcieLinkGeneration": max_gen,
            "nvmlDeviceGetCurrPcieLinkWidth": width,
            "nvmlDeviceGetMaxPcieLinkWidth": max_width,
        }

        class LinkNvml:
            def uint(self, name, required=True):
                return values[name]

        return PARITY.check_nvml_pcie(LinkNvml(), {})

    def test_current_width_above_max_width_fails(self):
        with self.assertRaises(RuntimeError):
            self._check(width=16, max_width=8)

    def test_current_width_at_or_below_max_width_passes(self):
        self.assertIn("width=8", self._check(width=8, max_width=8))
        self.assertIn("width=4", self._check(width=4, max_width=8))

    def test_unavailable_width_preserves_unsupported_reading(self):
        self.assertIn("width=None", self._check(width=None, max_width=8))


class PowerMutationRefusal(unittest.TestCase):
    def setUp(self):
        self.nv = PowerNvml()

    def test_environment_alone_does_not_enable_direct_mutation(self):
        with mock.patch.dict(os.environ, {"GA10X_ALLOW_POWER_LIMIT_TEST": "1"}):
            text = PARITY.check_nvml_power(self.nv, {})
        self.assertEqual(self.nv.set_calls, [])
        self.assertIn("read-only", text)

    def test_explicit_parameter_refuses_direct_mutation(self):
        with self.assertRaises(PARITY.Skip):
            PARITY.check_nvml_power(self.nv, {}, allow_mutation=True)
        self.assertEqual(self.nv.set_calls, [])

    def test_main_environment_alone_does_not_enable_mutation(self):
        with mock.patch.dict(os.environ, {"GA10X_ALLOW_POWER_LIMIT_TEST": "1"}):
            res = run_main(
                ["--bdf", BDF, "--uuid", UUID, "--phase", "nvml"],
                {"Nvml": lambda bdf=None: self.nv,
                 "check_nvml_power": PARITY.check_nvml_power})
        self.assertEqual(res.rc, 0, res.out)
        self.assertEqual(self.nv.set_calls, [])
        self.assertIn("set=skipped(read-only)", res.out)

    def test_main_cli_flag_refuses_mutation_before_loading_nvml(self):
        factory = mock.Mock(return_value=self.nv)
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "nvml",
             "--allow-power-limit-test"],
            {"Nvml": factory,
             "check_nvml_power": PARITY.check_nvml_power})
        self.assertEqual(res.rc, 2, res.out)
        self.assertEqual(self.nv.set_calls, [])
        self.assertEqual(FakeNvml.instances, [])
        factory.assert_not_called()
        self.assertIn("refused", res.err)


class ProcViewTimeouts(unittest.TestCase):
    def setUp(self):
        self._supervised = PARITY.ACTIVE_EXTERNALLY_SUPERVISED
        PARITY.ACTIVE_EXTERNALLY_SUPERVISED = True

    def tearDown(self):
        PARITY.ACTIVE_EXTERNALLY_SUPERVISED = self._supervised

    def _fake_run(self, umount_rc=1, umount_stderr="busy", populate=True):
        def run(cmd, **kwargs):
            if cmd[0] == "mount":
                if populate:
                    root = pathlib.Path(cmd[4])
                    gpu = root / "driver" / "nvidia" / "gpus" / "0000-02-00-0"
                    gpu.mkdir(parents=True, exist_ok=True)
                    (root / "driver" / "nvidia" / "version").write_text("NVRM version: test\n")
                    (gpu / "power").write_text("Runtime D3 status: disabled\n")
                return types.SimpleNamespace(returncode=0, stdout="", stderr="")
            return types.SimpleNamespace(returncode=umount_rc, stdout="", stderr=umount_stderr)
        return run

    def test_mount_timeout_is_numeric_and_fails(self):
        with mock.patch.object(PARITY.os.path, "isfile", return_value=False), \
                mock.patch.object(
                    PARITY.subprocess, "run",
                    side_effect=subprocess.TimeoutExpired("mount", PARITY.PROC_TIMEOUT)) as run:
            with self.assertRaises(RuntimeError):
                with PARITY.ProcView():
                    pass
        self.assertEqual(run.call_args.kwargs["timeout"], PARITY.PROC_TIMEOUT)

    def test_umount_timeout_is_numeric_and_raises_cleanup_required(self):
        tmp = tempfile.mkdtemp(prefix="procview-test.")
        try:
            pv = PARITY.ProcView()
            pv.mnt, pv.root = tmp, tmp
            with mock.patch.object(
                    PARITY.subprocess, "run",
                    side_effect=subprocess.TimeoutExpired("umount", PARITY.PROC_TIMEOUT)) as run:
                with self.assertRaises(RuntimeError) as caught:
                    pv.__exit__(None, None, None)
            self.assertEqual(run.call_args.kwargs["timeout"], PARITY.PROC_TIMEOUT)
            self.assertIn("CLEANUP REQUIRED", str(caught.exception))
            self.assertIn("timed out", str(caught.exception))
            self.assertTrue(pv.cleanup_required)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_umount_nonzero_fails_actual_check_proc(self):
        tmp = tempfile.mkdtemp(prefix="procview-test.")
        try:
            with mock.patch.object(PARITY.os.path, "isfile", return_value=False), \
                    mock.patch.object(PARITY.tempfile, "mkdtemp", return_value=tmp), \
                    mock.patch.object(PARITY.subprocess, "run", side_effect=self._fake_run()):
                with self.assertRaises(RuntimeError) as caught:
                    PARITY.check_proc(None, {"busid": "0000-02-00-0"})
            self.assertIn("CLEANUP REQUIRED", str(caught.exception))
            self.assertIn("umount rc=1", str(caught.exception))
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_body_exception_is_preserved_when_cleanup_fails(self):
        tmp = tempfile.mkdtemp(prefix="procview-test.")
        try:
            with mock.patch.object(PARITY.os.path, "isfile", return_value=False), \
                    mock.patch.object(PARITY.tempfile, "mkdtemp", return_value=tmp), \
                    mock.patch.object(PARITY.subprocess, "run", side_effect=self._fake_run(populate=False)), \
                    contextlib.redirect_stderr(io.StringIO()) as err:
                with self.assertRaises(FileNotFoundError) as caught:
                    with PARITY.ProcView():
                        raise FileNotFoundError("original body failure")
            self.assertIn("original body failure", str(caught.exception))
            self.assertIn("CLEANUP REQUIRED", err.getvalue())
            self.assertIn("preserving original", err.getvalue())
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_skip_body_plus_cleanup_failure_is_failure(self):
        tmp = tempfile.mkdtemp(prefix="procview-test.")
        try:
            pv = PARITY.ProcView()
            pv.mnt, pv.root = tmp, tmp
            with mock.patch.object(PARITY.subprocess, "run", side_effect=self._fake_run(populate=False)):
                with self.assertRaises(RuntimeError) as caught:
                    pv.__exit__(PARITY.Skip, PARITY.Skip("capability absent"), None)
            self.assertIn("CLEANUP REQUIRED", str(caught.exception))
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_proc_cleanup_failure_stops_before_fault_gpu_open(self):
        res = run_main(
            ["--bdf", BDF, "--uuid", UUID, "--phase", "proc", "--phase", "fault",
             "--allow-xid31"],
            {"check_proc": mock.Mock(side_effect=RuntimeError("CLEANUP REQUIRED: umount rc=1"))})
        self.assertEqual(res.rc, PARITY.EXIT_FAIL, res.out)
        self.assertIn("GA10X_CORE_PARITY_FAIL", res.out)
        res.mocks["check_rc_fault_and_recovery"].assert_not_called()
        self.assertEqual(FakeGpu.instances, [])


class ChildInvocation(unittest.TestCase):
    def test_extra_args_carry_identity_and_only_fault_gets_xid31(self):
        old = (PARITY.ACTIVE_BDF, PARITY.ACTIVE_UUID, PARITY.ACTIVE_ALLOW_XID31,
               PARITY.ACTIVE_EXTERNALLY_SUPERVISED)
        try:
            PARITY.ACTIVE_BDF, PARITY.ACTIVE_UUID, PARITY.ACTIVE_ALLOW_XID31 = BDF, UUID, True
            PARITY.ACTIVE_EXTERNALLY_SUPERVISED = True
            self.assertEqual(PARITY._child_extra_args(["vec-add"]),
                             ["--bdf", BDF, "--uuid", UUID, "--externally-supervised"])
            self.assertEqual(PARITY._child_extra_args(["rc-fault"]),
                             ["--bdf", BDF, "--uuid", UUID, "--externally-supervised",
                              "--allow-xid31"])
        finally:
            (PARITY.ACTIVE_BDF, PARITY.ACTIVE_UUID, PARITY.ACTIVE_ALLOW_XID31,
             PARITY.ACTIVE_EXTERNALLY_SUPERVISED) = old


class ExternalSupervision(unittest.TestCase):
    def test_main_rejects_without_ack_before_identity_or_library(self):
        res = run_main(["--bdf", BDF, "--uuid", UUID], supervise=False)
        self.assertEqual(res.rc, 2)
        self.assertIn("--externally-supervised", res.err)
        self.assertIn("required", res.err)
        self.assertEqual(FakeGpu.instances, [])
        self.assertEqual(FakeNvml.instances, [])
        res.mocks["check_source_identity"].assert_not_called()
        res.mocks["check_proc"].assert_not_called()

    def test_main_ack_allows_mocked_identity(self):
        res = run_main(["--bdf", BDF, "--uuid", UUID, "--phase", "identity"])
        self.assertEqual(res.rc, 0, res.out)
        self.assertEqual(len(FakeNvml.instances), 1)
        self.assertIn("SUPERVISION:", res.err)
        self.assertIn("best-effort", res.err)

    def test_explicit_phase_cannot_enter_child_dispatch(self):
        for mode in ("vec-add", "hwmon", "rc-fault", "ipc"):
            for phase in ("identity", "cuda"):
                for options in (["--phase", phase, "--child", mode],
                                ["--child", mode, "--phase", phase]):
                    with self.subTest(options=options):
                        child = mock.Mock()
                        argv = ["--bdf", BDF, "--uuid", UUID, "--allow-xid31"] + options
                        res = run_main(argv, {"child_main": child})
                        self.assertEqual(res.rc, 2, res.err)
                        self.assertIn("--phase cannot be combined with --child", res.err)
                        child.assert_not_called()
                        res.mocks["check_source_identity"].assert_not_called()
                        self.assertEqual(FakeNvml.instances, [])
                        self.assertEqual(FakeGpu.instances, [])

    def test_child_rejects_without_ack_before_gpu(self):
        res = run_main(["--child", "vec-add", "--bdf", BDF, "--uuid", UUID],
                       supervise=False)
        self.assertEqual(res.rc, 2)
        self.assertIn("--externally-supervised", res.err)
        self.assertEqual(FakeGpu.instances, [])

    def test_child_with_ack_reaches_mocked_child(self):
        res = run_main(["--child", "vec-add", "--bdf", BDF, "--uuid", UUID],
                       overrides={"vec_add_check": mock.Mock(return_value=None)})
        self.assertEqual(res.rc, 0, res.out)
        self.assertEqual(len(FakeGpu.instances), 1)
        self.assertTrue(FakeGpu.instances[0].closed)


class FaultChild(unittest.TestCase):
    def _run(self, sync_rc, destroy_rc):
        class FakeCu:
            def raw(self, name, *args):
                if name == "cuCtxSynchronize":
                    return sync_rc
                if name == "cuCtxDestroy_v2":
                    return destroy_rc
                raise AssertionError(f"unexpected CUDA call {name}")

        class FakeGpu:
            def __init__(self):
                self.ctx = object()
                self.cu = FakeCu()

            def launch(self, *args, **kwargs):
                return None

        args = types.SimpleNamespace(mode="rc-fault", bdf=BDF, uuid=UUID,
                                     expect_device=None, expect_subsystem=None)
        out = io.StringIO()
        with mock.patch.object(PARITY, "Gpu", return_value=FakeGpu()), \
                mock.patch.object(PARITY, "vec_add_check"), \
                mock.patch.object(PARITY, "check_source_identity"), \
                contextlib.redirect_stdout(out):
            try:
                PARITY.child_main(args)
                rc = 0
            except SystemExit as exc:
                rc = exc.code
        return rc, out.getvalue()

    def test_sync_700_clean_destroy_prints_marker(self):
        rc, out = self._run(PARITY.CUDA_ERROR_ILLEGAL_ADDRESS, 0)
        self.assertEqual(rc, 0)
        self.assertIn("RC_FAULT_700", out)
        self.assertIn("cuCtxDestroy_v2=0", out)

    def test_sync_700_repeated_700_destroy_prints_marker(self):
        rc, out = self._run(PARITY.CUDA_ERROR_ILLEGAL_ADDRESS,
                            PARITY.CUDA_ERROR_ILLEGAL_ADDRESS)
        self.assertEqual(rc, 0)
        self.assertIn("RC_FAULT_700", out)
        self.assertIn("cuCtxDestroy_v2=700", out)

    def test_unrelated_destroy_status_rejects_before_marker(self):
        rc, out = self._run(PARITY.CUDA_ERROR_ILLEGAL_ADDRESS, 201)
        self.assertEqual(rc, 4)
        self.assertNotIn("RC_FAULT_700", out)
        self.assertIn("cuCtxDestroy_v2=201", out)

    def test_non_700_sync_rejects_before_marker(self):
        rc, out = self._run(1, 0)
        self.assertEqual(rc, 3)
        self.assertNotIn("RC_FAULT_700", out)


class ChildSourceIdentityGate(unittest.TestCase):
    def _run(self, mode, **handles):
        args = types.SimpleNamespace(mode=mode, bdf=BDF, uuid=UUID,
                                     expect_device=None, expect_subsystem=None, **handles)
        with mock.patch.object(PARITY, "check_source_identity",
                               side_effect=RuntimeError("source identity mismatch")) as ident, \
                mock.patch.object(PARITY, "Gpu") as gpu:
            with self.assertRaises(RuntimeError):
                PARITY.child_main(args)
        return ident, gpu

    def test_vec_add_rejects_identity_before_gpu(self):
        ident, gpu = self._run("vec-add")
        ident.assert_called_once_with(BDF, UUID, None, None)
        gpu.assert_not_called()

    def test_rc_fault_rejects_identity_before_gpu(self):
        ident, gpu = self._run("rc-fault")
        ident.assert_called_once_with(BDF, UUID, None, None)
        gpu.assert_not_called()

    def test_ipc_rejects_identity_before_gpu_after_handle_validation(self):
        ident, gpu = self._run("ipc", mem_handle="00" * 64, evt_handle="00" * 64)
        ident.assert_called_once_with(BDF, UUID, None, None)
        gpu.assert_not_called()

    def test_ipc_invalid_handles_fail_before_identity(self):
        args = types.SimpleNamespace(mode="ipc", bdf=BDF, uuid=UUID,
                                     mem_handle="not-hex", evt_handle="")
        with mock.patch.object(PARITY, "check_source_identity") as ident, \
                mock.patch.object(PARITY, "Gpu") as gpu:
            with self.assertRaises(ValueError):
                PARITY.child_main(args)
        ident.assert_not_called()
        gpu.assert_not_called()


class SourceIdentity(unittest.TestCase):
    def setUp(self):
        self.pci = os.path.join("fake-sysfs-pci", BDF)
        self.proc = os.path.join("fake-proc", "driver", "nvidia", "gpus", BDF)
        self.files = {
            os.path.join(self.pci, "vendor"): "0x10de",
            os.path.join(self.pci, "device"): "0x25b2",
            os.path.join(self.pci, "subsystem_vendor"): "0x10de",
            os.path.join(self.pci, "subsystem_device"): "0x1879",
            os.path.join(self.proc, "information"): (
                f"Model: \t\t NVIDIA RTX A400\nGPU UUID: \t {UUID}\n"),
        }

        def read_text(path):
            if path not in self.files:
                raise RuntimeError(f"unexpected read {path}")
            return self.files[path]

        self.patches = mock.patch.multiple(
            PARITY,
            SYSFS_PCI=os.path.dirname(self.pci),
            ProcView=mock.Mock(return_value=contextlib.nullcontext(
                types.SimpleNamespace(root="fake-proc"))),
            read_text=read_text)
        self.patches.start()

    def tearDown(self):
        self.patches.stop()

    def test_hwmon_child_checks_uuid_even_without_board_flags(self):
        argv = ["--child", "hwmon", "--bdf", BDF, "--uuid", UUID]
        hwmon = mock.Mock(return_value="ok")
        overrides = {"check_source_identity": PARITY.check_source_identity,
                     "check_hwmon": hwmon}
        self.assertEqual(run_main(argv, overrides).rc, 0)
        hwmon.assert_called_once()
        self.files[os.path.join(self.proc, "information")] = (
            "GPU UUID: GPU-00000000-0000-0000-0000-000000000000\n")
        with self.assertRaisesRegex(RuntimeError, "driver UUID"):
            run_main(argv, overrides)
        hwmon.assert_called_once()

    @mock.patch.object(PARITY, "ACTIVE_BOARD_IDS", (None, None))
    def test_child_checks_board_ids_before_gpu_or_hwmon(self):
        for mode in ("vec-add", "rc-fault", "ipc", "hwmon"):
            for field in ("device", "subsystem"):
                with self.subTest(mode=mode, field=field):
                    argv = ["--child", mode, "--bdf", BDF, "--uuid", UUID,
                            "--expect-" + field, "1234", "--allow-xid31"]
                    if mode == "ipc":
                        argv += ["--mem-handle", "00" * 64, "--evt-handle", "00" * 64]
                    gpu, hwmon = mock.Mock(), mock.Mock()
                    with self.assertRaisesRegex(RuntimeError, "sysfs " + field):
                        run_main(argv, {"check_source_identity": PARITY.check_source_identity,
                                        "Gpu": gpu, "check_hwmon": hwmon})
                    gpu.assert_not_called()
                    hwmon.assert_not_called()

    def test_child_arguments_preserve_and_clear_board_ids(self):
        argv = ["--bdf", BDF, "--uuid", UUID]
        run_main(argv + ["--expect-device", "25b2", "--expect-subsystem", "0000"])
        for mode in ("vec-add", "rc-fault", "ipc", "hwmon"):
            extra = PARITY._child_extra_args([mode])
            self.assertEqual(extra[extra.index("--expect-device") + 1], "25b2")
            self.assertEqual(extra[extra.index("--expect-subsystem") + 1], "0000")
        run_main(argv)
        extra = PARITY._child_extra_args(["vec-add"])
        self.assertNotIn("--expect-device", extra)
        self.assertNotIn("--expect-subsystem", extra)

    def test_matching_sysfs_and_driver_uuid_pass(self):
        text = PARITY.check_source_identity(BDF, UUID, 0x25B2, 0x1879)
        self.assertIn("driver_uuid=" + UUID, text)
        PARITY.ProcView.assert_called_once_with(
            required=os.path.join("driver", "nvidia", "gpus", BDF, "information"))

    def test_source_view_cleanup_failure_stops_before_loading_nvml(self):
        class BadCleanup:
            root = "fake-proc"

            def __enter__(self):
                return self

            def __exit__(self, *args):
                raise RuntimeError("CLEANUP REQUIRED")

        with mock.patch.object(PARITY, "ProcView", return_value=BadCleanup()):
            res = run_main(["--bdf", BDF, "--uuid", UUID],
                           {"check_source_identity": PARITY.check_source_identity})
        self.assertEqual(res.rc, PARITY.EXIT_FAIL)
        self.assertIn("CLEANUP REQUIRED", res.out)
        self.assertEqual(FakeNvml.instances, [])

    def test_wrong_driver_uuid_fails(self):
        with self.assertRaises(RuntimeError):
            PARITY.check_source_identity(
                BDF, "GPU-00000000-0000-0000-0000-000000000000")

    def test_wrong_device_id_fails(self):
        with self.assertRaises(RuntimeError):
            PARITY.check_source_identity(BDF, UUID, expect_device=0x1234)


class Parsing(unittest.TestCase):
    def test_child_timeout_must_be_finite_and_positive(self):
        for value in ("inf", "-inf", "nan", "0", "-1"):
            with self.subTest(value=value), self.assertRaises(PARITY.argparse.ArgumentTypeError):
                PARITY.positive_float(value)
        self.assertEqual(PARITY.positive_float("1.25"), 1.25)

    def test_bdf_and_uuid_reject_non_canonical_input(self):
        self.assertEqual(PARITY.parse_bdf("0000:02:00.0"), (0, 2, 0, 0))
        with self.assertRaises(ValueError):
            PARITY.parse_bdf("02:00.0")
        self.assertEqual(PARITY.canonical_uuid(UUID), UUID)
        with self.assertRaises(ValueError):
            PARITY.canonical_uuid("GPU-not-a-uuid")


class CleanupAndSelection(unittest.TestCase):
    def test_normal_context_destroy_propagates_cuda_error(self):
        gpu = PARITY.Gpu.__new__(PARITY.Gpu)
        gpu.ctx = object()
        gpu.cu = mock.Mock()
        gpu.cu.call.side_effect = PARITY.CudaError("cuCtxDestroy_v2", 700, "test")
        with self.assertRaises(PARITY.CudaError):
            gpu.close()
        gpu.cu.call.assert_called_once_with("cuCtxDestroy_v2", gpu.ctx)
        gpu.cu.raw.assert_not_called()

    def test_nvml_identity_preserves_a_nonzero_pci_function(self):
        bdf = "0000:02:00.1"
        nv = mock.Mock(h=object())
        nv.string.side_effect = lambda name, *a, **k: {
            "nvmlDeviceGetName": "test GPU", "nvmlDeviceGetUUID": UUID,
            "nvmlDeviceGetVbiosVersion": "test"}[name]
        nv.opt.return_value = False

        def call(name, *args):
            if name == "nvmlDeviceGetPciInfo_v3":
                p = args[1]._obj
                p.domain, p.bus, p.device = 0, 2, 0
                p.busId = b"00000000:02:00.1"
                p.pciDeviceId = 0x25B210DE
                p.pciSubSystemId = 0x187910DE
            elif name == "nvmlSystemGetDriverVersion":
                args[0].value = b"test"
            else:
                raise AssertionError(name)

        nv.call.side_effect = call
        state = {}
        PARITY.check_nvml_identity(nv, state, bdf, UUID)
        self.assertEqual(state["busid"], bdf)

    def test_hwmon_selection_uses_the_selected_device_not_first_name(self):
        paths = ["fake-hwmon0", "fake-hwmon1"]
        wanted = os.path.realpath(os.path.join(PARITY.SYSFS_PCI, BDF))
        mapping = {os.path.join(paths[0], "device"): "other-gpu",
                   os.path.join(paths[1], "device"): wanted}
        realpath = os.path.realpath
        with mock.patch.object(PARITY.glob, "glob", return_value=paths), \
                mock.patch("builtins.open", mock.mock_open(read_data="nvdriver\n")), \
                mock.patch.object(PARITY.os.path, "realpath",
                                  side_effect=lambda p: mapping.get(p, realpath(p))):
            self.assertEqual(PARITY.find_hwmon(BDF), paths[1])
            self.assertIsNone(PARITY.find_hwmon("0000:03:00.0"))


class ProcViewCorrections(unittest.TestCase):
    def setUp(self):
        self._supervised = PARITY.ACTIVE_EXTERNALLY_SUPERVISED
        PARITY.ACTIVE_EXTERNALLY_SUPERVISED = True

    def tearDown(self):
        PARITY.ACTIVE_EXTERNALLY_SUPERVISED = self._supervised

    def test_target_information_not_version_selects_the_existing_view(self):
        required = os.path.join("driver", "nvidia", "gpus", BDF, "information")
        pv = PARITY.ProcView(required=required)
        with mock.patch.object(PARITY.os.path, "isfile", return_value=True) as exists, \
                mock.patch.object(PARITY.subprocess, "run") as run:
            with pv:
                self.assertEqual(pv.root, "/proc")
        exists.assert_called_once_with(os.path.join("/proc", required))
        run.assert_not_called()

    def test_both_required_files_select_proc(self):
        required = ("driver/nvidia/version", f"driver/nvidia/gpus/{FS_BDF}/power")
        pv = PARITY.ProcView(required=required)
        with mock.patch.object(PARITY.os.path, "isfile", return_value=True) as exists, \
                mock.patch.object(PARITY.subprocess, "run") as run:
            with pv:
                self.assertEqual(pv.root, "/proc")
        self.assertEqual(exists.call_count, 2)
        run.assert_not_called()

    def _partial_view(self, isfile):
        required = ("driver/nvidia/version", f"driver/nvidia/gpus/{FS_BDF}/power")
        tmp = tempfile.mkdtemp(prefix="procview-partial.")
        try:
            def populate(cmd, **kwargs):
                if cmd[0] == "umount":
                    root = pathlib.Path(cmd[1])
                    if root.exists():
                        for child in root.iterdir():
                            if child.is_dir():
                                shutil.rmtree(child, ignore_errors=True)
                            else:
                                child.unlink(missing_ok=True)
                    return types.SimpleNamespace(returncode=0, stdout="", stderr="")
                if cmd[0] != "mount":
                    return types.SimpleNamespace(returncode=0, stdout="", stderr="")
                root = pathlib.Path(cmd[4])
                gpu = root / "driver" / "nvidia" / "gpus" / FS_BDF
                gpu.mkdir(parents=True, exist_ok=True)
                (root / "driver" / "nvidia" / "version").write_text("NVRM version: test\n")
                (gpu / "power").write_text("Runtime D3 status: disabled\n")
                return types.SimpleNamespace(returncode=0, stdout="", stderr="")

            pv = PARITY.ProcView(required=required)
            with mock.patch.object(PARITY.os.path, "isfile", side_effect=isfile), \
                    mock.patch.object(PARITY.tempfile, "mkdtemp", return_value=tmp), \
                    mock.patch.object(PARITY.subprocess, "run", side_effect=populate):
                with pv:
                    self.assertEqual(pv.root, tmp)
                    self.assertTrue((pathlib.Path(pv.root) / required[0]).exists())
                    self.assertTrue((pathlib.Path(pv.root) / required[1]).exists())
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_version_only_partial_stub_uses_fresh_view(self):
        self._partial_view(lambda path: str(path).endswith("/version"))

    def test_power_only_partial_stub_uses_fresh_view(self):
        self._partial_view(lambda path: str(path).endswith("/power"))

    def test_fallback_mount_requires_external_supervision(self):
        PARITY.ACTIVE_EXTERNALLY_SUPERVISED = False
        try:
            with mock.patch.object(PARITY.os.path, "isfile", return_value=False), \
                    mock.patch.object(PARITY.tempfile, "mkdtemp") as mkdtemp:
                with self.assertRaises(RuntimeError) as caught:
                    with PARITY.ProcView():
                        pass
            self.assertIn("--externally-supervised", str(caught.exception))
            mkdtemp.assert_not_called()
        finally:
            PARITY.ACTIVE_EXTERNALLY_SUPERVISED = True

    def test_check_proc_requires_version_and_selected_power(self):
        tmp = tempfile.mkdtemp(prefix="procview-check.")
        try:
            base = pathlib.Path(tmp, "driver", "nvidia")
            gpu = base / "gpus" / FS_BDF
            gpu.mkdir(parents=True, exist_ok=True)
            (base / "version").write_text("NVRM version: test\n")
            (gpu / "power").write_text("Runtime D3 status: disabled\n")
            with mock.patch.object(PARITY, "ProcView", return_value=contextlib.nullcontext(
                    types.SimpleNamespace(root=tmp))) as pv:
                text = PARITY.check_proc(None, {"busid": FS_BDF})
            pv.assert_called_once_with(required=(
                "driver/nvidia/version", f"driver/nvidia/gpus/{FS_BDF}/power"))
            self.assertIn("Runtime D3 status=disabled", text)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_mount_timeout_followed_by_busy_directory_preserves_both_errors(self):
        pv = PARITY.ProcView()
        with mock.patch.object(PARITY.os.path, "isfile", return_value=False), \
                mock.patch.object(PARITY.tempfile, "mkdtemp", return_value="fake-mount"), \
                mock.patch.object(PARITY.subprocess, "run",
                                  side_effect=subprocess.TimeoutExpired("mount", 30)), \
                mock.patch.object(PARITY.os, "rmdir", side_effect=OSError("busy")):
            with self.assertRaises(RuntimeError) as caught:
                pv.__enter__()
        self.assertIn("mount timed out", str(caught.exception))
        self.assertIn("CLEANUP REQUIRED", str(caught.exception))
        self.assertIn("fake-mount", str(caught.exception))
        self.assertTrue(pv.cleanup_required)

    def test_umount_launch_failure_preserves_a_body_error(self):
        pv = PARITY.ProcView()
        pv.mnt = "fake-mount"
        with mock.patch.object(PARITY.subprocess, "run", side_effect=OSError("missing umount")), \
                mock.patch.object(PARITY.os, "rmdir", side_effect=OSError("busy")), \
                contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertFalse(pv.__exit__(ValueError, ValueError("original"), None))
        self.assertIn("missing umount", err.getvalue())
        self.assertIn("preserving original ValueError", err.getvalue())
        self.assertTrue(pv.cleanup_required)


class MemoryProcFixture(unittest.TestCase):
    """Canonical-BDF proc fixture that never creates a host filesystem path.

    The production driver names the proc directory with the native BDF
    (colons).  Windows cannot create such a directory, so this fixture serves
    the two required files from memory and pins the canonical separator on
    both paths.
    """

    def test_canonical_bdf_selects_both_required_paths(self):
        bdf = "0000:02:00.1"
        root = "memory-proc-root"
        opened = []

        def fake_open(path, *args, **kwargs):
            opened.append(path)
            if path.endswith("version"):
                return io.StringIO("NVRM version: test\n")
            if path.endswith("power"):
                return io.StringIO("Runtime D3 status: disabled\n")
            raise FileNotFoundError(path)

        view = mock.Mock(return_value=contextlib.nullcontext(
            types.SimpleNamespace(root=root)))
        with mock.patch.object(PARITY, "ProcView", view), \
                mock.patch.object(PARITY.os, "listdir", return_value=[bdf]), \
                mock.patch("builtins.open", side_effect=fake_open):
            text = PARITY.check_proc(None, {"busid": bdf})

        view.assert_called_once_with(required=(
            "driver/nvidia/version", f"driver/nvidia/gpus/{bdf}/power"))
        opened_norm = [os.path.normpath(p) for p in opened]
        self.assertIn(
            os.path.normpath(os.path.join(root, "driver/nvidia/version")), opened_norm)
        self.assertIn(
            os.path.normpath(os.path.join(root, "driver", "nvidia", "gpus", bdf, "power")),
            opened_norm)
        self.assertIn("Runtime D3 status=disabled", text)


class RequiredCapabilityGaps(unittest.TestCase):
    def test_managed_advice_or_prefetch_unsupported_is_a_cleaned_up_gap(self):
        class ManagedGpu:
            def __init__(self, missing):
                self.cu, self.dev = self, ctypes.c_int(0)
                self.missing, self.buffers, self.freed = missing, [], []
                self.stream_destroyed = False

            def has(self, name):
                return name in ("cuMemAdvise", "cuMemPrefetchAsync")

            def call(self, name, *args):
                if name == "cuMemAllocManaged":
                    buf = ctypes.create_string_buffer(args[1].value)
                    self.buffers.append(buf)
                    args[0]._obj.value = ctypes.addressof(buf)
                elif name == "cuStreamDestroy_v2":
                    self.stream_destroyed = True
                elif name not in ("cuStreamCreate", "cuStreamSynchronize"):
                    raise AssertionError(name)

            def raw(self, name, *args):
                return PARITY.CUDA_ERROR_NOT_SUPPORTED if name == self.missing else 0

            def launch(self, name, grid, block, stream, *args):
                n = args[-1].value
                if name == "vec_add":
                    a, b, out = [(ctypes.c_float * n).from_address(p.value)
                                 for p in args[:3]]
                    for i in range(n):
                        out[i] = a[i] + b[i]
                elif name == "inc_u32":
                    values = (ctypes.c_uint32 * n).from_address(args[0].value)
                    for i in range(n):
                        values[i] += 1
                else:
                    raise AssertionError(name)

            def free(self, pointer):
                self.freed.append(pointer.value)

        for missing in ("cuMemAdvise", "cuMemPrefetchAsync", None):
            with self.subTest(missing=missing):
                gpu = ManagedGpu(missing)
                if missing:
                    with self.assertRaises(PARITY.Skip):
                        PARITY.check_managed(gpu)
                else:
                    self.assertIn("ok", PARITY.check_managed(gpu))
                self.assertEqual(len(gpu.freed), 3)
                self.assertTrue(gpu.stream_destroyed)

    def test_missing_graph_update_cleans_up_and_is_a_required_skip(self):
        cu = mock.Mock()
        cu.has.return_value = False
        gpu = mock.Mock(cu=cu)
        gpu.alloc.side_effect = [1, 2]
        gpu.d2h.return_value = struct.pack("<1024I", *([5] * 1024))
        with self.assertRaises(PARITY.Skip) as caught:
            PARITY.check_graph(gpu)
        self.assertIn("graph update unavailable", str(caught.exception))
        self.assertEqual(gpu.free.call_args_list, [mock.call(1), mock.call(2)])
        self.assertIn(mock.call("cuGraphExecDestroy", mock.ANY), cu.call.call_args_list)

    def test_completed_ipc_event_does_not_claim_cross_process_ordering(self):
        cu = mock.Mock()
        gpu = mock.Mock(cu=cu)
        gpu.alloc.return_value = 1
        gpu.d2h.return_value = struct.pack("<1024I", *[i * 7 + 4 for i in range(1024)])
        child = types.SimpleNamespace(returncode=0, stdout="IPC_CHILD_OK", stderr="")
        with mock.patch.object(PARITY, "run_child", return_value=child), \
                self.assertRaises(PARITY.Skip) as caught:
            PARITY.check_ipc(gpu)
        self.assertIn("ordering was not exercised", str(caught.exception))
        gpu.free.assert_called_once_with(1)
        self.assertIn(mock.call("cuEventDestroy_v2", mock.ANY), cu.call.call_args_list)

    def test_malformed_ipc_handles_fail_before_native_copy_or_gpu_open(self):
        for length in (0, 1, 63, 65):
            with self.subTest(length=length), \
                    mock.patch.object(PARITY.ctypes, "memmove") as copy:
                with self.assertRaises(ValueError):
                    PARITY.ipc_handle_from_bytes(bytes(length))
                copy.assert_not_called()
        for mem, event in (("00", "00" * 64), ("00" * 64, "00")):
            args = types.SimpleNamespace(mode="ipc", bdf=BDF, uuid=UUID,
                                         mem_handle=mem, evt_handle=event)
            with mock.patch.object(PARITY, "Gpu") as gpu:
                with self.assertRaises(ValueError):
                    PARITY.child_main(args)
                gpu.assert_not_called()


if __name__ == "__main__":
    unittest.main()
