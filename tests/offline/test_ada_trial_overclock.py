#!/usr/bin/env python3
"""The Ada trial's clock offset stage and its result checker, without a GPU."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/ada_single_gpu_trial.sh"
sys.path.insert(0, str(ROOT / "tools"))

import clock_offset_check as check  # noqa: E402

# step records its name, and writes a sysfs value for real; FAIL names the steps that fail and with which code
STUBS = r"""
set -u
log() { :; }
step() {
    local name=$1; shift 2
    echo "step $name" >> "$RUN/calls"
    STEP_RC=0
    case "$name" in
        *_set|oc_reset) [ "$5" = /sys/module/nvidia_rs/parameters ] && echo "write $6 $7" >> "$RUN/calls" ;;
    esac
    case " $FAIL " in *" $name="*) STEP_RC=${FAIL##*"$name="}; STEP_RC=${STEP_RC%% *} ;; esac
    if [ "$name" = nvenc ]; then echo "nvenc: 16 of 16 simultaneous encodes complete, 1 distinct output(s)" > "$RUN/nvenc.out"; fi
    return "$STEP_RC"
}
gate() { case "$STEP_RC" in 124|137) finish "$1 timed out" ;; esac; }
required() { [ "$STEP_RC" -eq 0 ] || echo "required $1" >> "$RUN/calls"; }
finish() { echo "finish $1"; exit 9; }
NS=(ns) PREP=/prep REPO=/repo BDF=0000:01:00.0
B_TENSOR=1 B_OC_SET=1 B_OC=1 B_NVENC=1 NVENC_STREAMS=16 OC_ACTIVE=0 STEP_RC=0
"""

# for the script's own gate and finish; UNHEALTHY names the step after which the kernel is unhealthy
FINISH_STUBS = r"""
write_atomic() { :; }
now() { echo 0; }
dmesg() { :; }
chown() { :; }
health() {
    echo health >> "$RUN/calls"
    [ "$(grep '^step ' "$RUN/calls" | tail -n 1)" != "step ${UNHEALTHY:-}" ]
}
sysrq_reboot() { echo restart >> "$RUN/calls"; exit 7; }
REQUIRED_FAILED="" OWNER=nobody SELF=self
"""


def functions(*names):
    source = SCRIPT.read_text()
    return "\n".join(re.search(rf"(?ms)^{name}\(\) \{{.*?^\}}", source).group() for name in names)


class TrialStage(unittest.TestCase):
    def shell(self, command, body, fail="", steps="60:0 120:0 120:500", **env):
        with tempfile.TemporaryDirectory() as run:
            if "overclock_stage() {" in body:
                body += "\n" + functions("oc_clear", "oc_steps_valid") + '\noc_steps_valid "$OC_STEPS" || exit 1\n'
            result = subprocess.run(
                ["bash", "-c", STUBS + body + "\n" + command],
                env={"PATH": "/usr/bin:/bin", "RUN": run, "FAIL": fail, "OC_STEPS": steps, **env},
                capture_output=True, text=True, check=False, timeout=60)
            calls, summary = Path(run) / "calls", Path(run) / "summary.txt"
            self.summary = summary.read_text() if summary.exists() else ""
            return result, calls.read_text().splitlines() if calls.exists() else []


class TestOverclockStage(TrialStage):
    def stage(self, **kwargs):
        return self.shell('overclock_stage; echo "$OC_OK $OC_VERDICT"',
                          functions("oc_write", "oc_read_zero", "oc_set", "oc_check", "overclock_stage"), **kwargs)

    def stop(self, **kwargs):
        """The stage with the script's own gate and finish."""
        body = FINISH_STUBS + functions("gate", "finish", "oc_cleanup", "oc_write", "oc_read_zero", "oc_set",
                                        "oc_check", "overclock_stage")
        return self.shell('overclock_stage; finish "$OC_VERDICT"', body, **kwargs)

    def test_every_step_is_checked_and_the_offsets_go_back_to_zero(self):
        result, calls = self.stage()
        self.assertEqual(result.stdout.strip(),
                         "1 clock offsets good up to 120:500, back at 0:0 rc 0; "
                         "nvenc: 16 of 16 simultaneous encodes complete, 1 distinct output(s)", result.stderr)
        self.assertEqual(calls, [
            "step tensor", "step oc0",
            "step oc1_set", "write 60 0", "step oc1", "step oc2_set", "write 120 0", "step oc2",
            "step oc3_set", "write 120 500", "step oc3",
            "step oc_reset", "write 0 0", "step oc_final", "step nvenc"])

    def test_first_wrong_result_ends_the_series_at_zero_offsets(self):
        result, calls = self.stage(fail="oc2=1")
        self.assertEqual(result.stdout.strip(), "0 clock offsets 120:0 failed (rc 1), last good 60:0; back at 0:0")
        self.assertEqual(calls[-4:], ["step oc2", "step oc_reset", "write 0 0", "step oc_reset_read"])

    def test_reset_that_does_not_reach_the_gpu_is_reported(self):
        result, _ = self.stage(fail="oc2=1 oc_reset_read=3")
        self.assertIn("120:0 failed (rc 1), last good 60:0; NOT back at 0:0 (rc 3)", result.stdout)

    def test_stop_without_a_restart_takes_the_offsets_back(self):
        written = ["health", "step oc_cleanup_set", "write 0 0"]
        read = [*written, "health", "step oc_cleanup_read"]
        for fail, tail, note in (
            ("oc2=125", read, "offsets back at 0:0"),
            ("oc2_set=1", read, "offsets back at 0:0"),
            # a timeout is a stop signal: nothing opens the GPU again
            ("oc2=124", written, "MAY STILL BE RAISED"),
            ("oc2=125 oc_cleanup_read=3", read, "MAY STILL BE RAISED"),
            ("oc2=125 oc_cleanup_set=1", written, "MAY STILL BE RAISED"),
            ("oc2=1 oc_reset_read=3", read, "offsets back at 0:0"),
        ):
            with self.subTest(fail=fail):
                result, calls = self.stop(fail=fail, NO_REBOOT="1")
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(calls[-len(tail):], tail)
                self.assertIn(note, self.summary)

    def test_unhealthy_kernel_is_left_alone(self):
        _, calls = self.stop(NO_REBOOT="1", UNHEALTHY="oc2")
        self.assertEqual(calls[-1], "health")
        self.assertIn("MAY STILL BE RAISED until the restart (kernel unhealthy", self.summary)

    def test_kernel_that_turns_unhealthy_in_the_cleanup_is_not_opened(self):
        _, calls = self.stop(fail="oc2=125", NO_REBOOT="1", UNHEALTHY="oc_cleanup_set")
        self.assertEqual(calls[-3:], ["step oc_cleanup_set", "write 0 0", "health"])
        self.assertIn("MAY STILL BE RAISED until the restart (0:0 written, not read back: kernel unhealthy)",
                      self.summary)

    def test_interrupt_during_a_step_counts_as_a_timeout(self):
        # the script's own step: the trap runs once the command ended, before its status is stored
        body = FINISH_STUBS + "log() { :; }; sync() { :; }; stuck_pids() { :; }\n" + functions("step") + """
trap 'echo "trap rc $STEP_RC"' INT
step ok 5 true; echo "ok rc $STEP_RC"
step slow 5 bash -c 'kill -INT "$1"' _ $$; echo "slow rc $STEP_RC"
"""
        result, _ = self.shell("", body)
        self.assertEqual(result.stdout.split(), "ok rc 0 trap rc 124 slow rc 0".split(), result.stderr)

    def test_failed_reset_keeps_what_the_series_found(self):
        for fail, unhealthy, reason in (
            ("oc2=1 oc_reset_read=124", "", "reading the clock offsets back timed out"),
            ("oc2=1 oc_reset=1", "", "the clock offsets 0:0 could not be set (rc 1)"),
            ("oc2=1 oc_reset=124", "", "setting the clock offsets 0:0 timed out"),
            ("oc2=1", "oc_reset", "setting the clock offsets 0:0"),
        ):
            with self.subTest(fail=fail, unhealthy=unhealthy):
                self.stop(fail=fail, NO_REBOOT="1", UNHEALTHY=unhealthy)
                self.assertRegex(self.summary, "reason=.*" + re.escape(
                    f"clock offsets 120:0 failed (rc 1), last good 60:0; {reason}"))
        self.stop(fail="oc_reset=1", NO_REBOOT="1")
        self.assertIn("reason=clock offsets good up to 120:500; the clock offsets 0:0 could not be set", self.summary)

    def test_failed_tensor_benchmark_raises_nothing(self):
        result, calls = self.stage(fail="tensor=1")
        self.assertEqual(result.stdout.strip(), "0 tensor benchmark failed (rc 1), clock offsets not raised")
        self.assertEqual(calls, ["step tensor", "required tensor benchmark"])

    def test_checker_gets_the_checked_reference(self):
        # the user's file changes after the check, and the run's snapshot of that directory takes the changed one
        body = functions("oc_stage_reference", "oc_snapshot_reference", "oc_check") + """
die() { echo "die $1"; exit 1; }
cfg() { :; }
sha_ok() { :; }
step() { while [ "$1" != --reference ]; do shift; done; echo "$2"; cat "$2"; }
PREP=$RUN/prep; mkdir -p "$PREP" "$RUN/stage" "$RUN/reference"; echo checked > "$PREP/reference-clock-check.json"
"""
        result, _ = self.shell("""oc_stage_reference "$RUN/stage"; echo changed > "$PREP/reference-clock-check.json"
cp "$PREP/reference-clock-check.json" "$RUN/reference/"; oc_snapshot_reference "$RUN/stage"; oc_check oc1 60 0""", body)
        path, content = result.stdout.splitlines()
        self.assertTrue(path.endswith("/reference/reference-clock-check.json"), path)
        self.assertEqual(content, "checked", result.stderr)

    def test_second_prepare_in_the_same_directory_is_refused(self):
        setup = functions("prepare").split('mkdir -p "$PREP"', 1)[1].split("# the config", 1)[0]
        body = functions("prepare_lock", "oc_steps_valid") + """
die() { echo "die $1"; exit 1; }
PREP=$RUN
prepare() {
""" + '    mkdir -p "$PREP"' + setup + "    echo prepared\n}\n"
        for first, second in (("1", "0"), ("0", "1")):
            result, _ = self.shell(f'OVERCLOCK={first} prepare; (exec 8>&-; OVERCLOCK={second} prepare)', body)
            self.assertRegex(result.stdout, r"^prepared\ndie another prepare is running in ")

    def test_reference_of_another_preparation_is_refused(self):
        body = functions("sha_of", "oc_stage_reference") + """
die() { echo "die $1"; exit 1; }
PREP=$RUN CONF=$RUN/config; mkdir "$RUN/stage"; echo '{"passed": true}' > "$PREP/reference-clock-check.json"
""" + "\n".join(re.findall(r"(?m)^(?:sha_ok|cfg)\(\) .*$", SCRIPT.read_text()))
        record = 'echo "SHA256_reference_clock_check=$(sha_of "$PREP/reference-clock-check.json")" > "$CONF"; '
        stage = 'oc_stage_reference "$RUN/stage"; cat "$RUN/stage/reference-clock-check.json"'
        for change, code in (("", 0), ("echo {} > $PREP/reference-clock-check.json; ", 1), (": > $CONF; ", 1),
                             ("rm $PREP/reference-clock-check.json; ", 1)):
            with self.subTest(change=change):
                result, _ = self.shell(record + change + stage, body)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                self.assertEqual("rerun prepare" in result.stdout, bool(code))

    def test_restart_and_a_finished_series_need_no_cleanup(self):
        for fail, env, code in (("oc2=124", {}, 7), ("", {"NO_REBOOT": "1"}, 1), ("oc0=1", {"NO_REBOOT": "1"}, 1)):
            with self.subTest(fail=fail, env=env):
                result, calls = self.stop(fail=fail, **env)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertNotIn("step oc_cleanup_set", calls)

    def test_time_limit_counts_every_step(self):
        setup = functions("prepare").split('mkdir -p "$PREP"', 1)[1].split("# the config", 1)[0]
        body = functions("worst_case_minutes", "prepare_lock", "oc_steps_valid") + """
die() { echo "$1" >&2; exit 1; }
PREP=$RUN
""" + 'mkdir -p "$PREP"' + setup + """
TRIAL_FORM=620 SKIP_PERF=1 B_INSMOD=1 B_NODES=1 B_FIRST_OPEN=1 B_SMI=1 B_FB_STATS=1 B_CUDA_BASIC=1 B_PARITY=1"""
        got = [self.shell("worst_case_minutes", body, steps=steps, OVERCLOCK="1")[0].stdout
               for steps in ("60:0 120:0 120:500", "60:0\n120:0\n120:500", "60:0")]
        self.assertEqual(got[0], got[1])
        self.assertGreater(int(got[1]), int(got[2]))

    def test_nothing_is_raised_when_stock_clocks_already_fail(self):
        result, calls = self.stage(fail="oc0=1")
        self.assertTrue(result.stdout.startswith("0 results wrong"), result.stdout)
        self.assertEqual(calls, ["step tensor", "step oc0"])

    def test_wrong_result_after_the_reset_fails(self):
        result, calls = self.stage(fail="oc_final=1")
        self.assertTrue(result.stdout.startswith("0 "), result.stdout)
        self.assertNotIn("step nvenc", calls)

    def test_final_offset_mismatch_leaves_reset_unconfirmed(self):
        result, calls = self.stage(fail="oc_final=3")
        self.assertIn("final check failed (rc 3), reset unconfirmed", result.stdout)
        self.assertNotIn("back at 0:0", result.stdout)
        self.assertNotIn("step nvenc", calls)

    def test_timeout_stops_the_trial(self):
        result, calls = self.stage(fail="oc1=124")
        self.assertEqual((result.returncode, calls[-1]), (9, "step oc1"))

    def test_offset_that_cannot_be_written_stops_the_trial(self):
        result, _ = self.stage(fail="oc1_set=1")
        self.assertEqual(result.returncode, 9)
        self.assertIn("could not be set", result.stdout)

    def test_wildcard_is_rejected_even_with_a_matching_file(self):
        result, _ = self.shell('cd "$RUN"; touch 60:0; oc_steps_valid "$OC_STEPS"',
                               functions("oc_steps_valid"), steps="*")
        self.assertNotEqual(result.returncode, 0)

    def test_watchdog_warning_until_zero_confirmed(self):
        body = functions("oc_warning", "oc_set", "oc_write", "oc_clear")
        result, _ = self.shell('oc_set oc1_set 60 0; oc_warning "$RUN"; oc_clear; oc_warning "$RUN"', body)
        self.assertEqual(result.stdout.strip(), "CLOCK OFFSETS MAY STILL BE RAISED until the restart")

    def test_offsets_are_bounded(self):
        for steps, valid in (("60:0 120:0 120:500 120:1000", True), ("0:0", True), ("200:2000", True),
                             ("201:0", False), ("0:2001", False), ("1200:0", False), ("-50:0", False), ("60", False),
                             ("60:0:0", False), ("060:0", False), ("60:0 x", False), ("", False)):
            with self.subTest(steps=steps):
                result, _ = self.shell('oc_steps_valid "$OC_STEPS"', functions("oc_steps_valid"), steps=steps)
                self.assertEqual(result.returncode == 0, valid)

    def test_default_steps_are_valid(self):
        default = re.search(r"^OC_STEPS=\$\{OC_STEPS:-(.*)\}$", SCRIPT.read_text(), re.M).group(1)
        result, _ = self.shell('oc_steps_valid "$OC_STEPS"', functions("oc_steps_valid"), steps=default)
        self.assertEqual(result.returncode, 0)


class TestClockOffsetCheck(unittest.TestCase):
    def test_persistent_pattern_fault(self):
        self.test_persistent_index_fault(pattern_fault=True)

    def test_shared_stuck_bit(self):
        self.test_persistent_index_fault(shared=True)

    def test_persistent_index_fault(self, pattern_fault=False, shared=False):
        class Words(list):
            def cpu(self):
                return self

            def __ne__(self, other):
                return sum(a != b for a, b in zip(self, other))

            def copy_(self, other):
                self[:] = other

            def bitwise_xor_(self, value):
                self[:] = [word ^ value for word in self]
                if shared and self is made[0]:
                    self[:] = [word | 1 for word in self]
                if pattern_fault and self is made[0]:
                    self[0] |= 1
                return self

        def arange(*args, **kwargs):
            return Words([0, 0] if kwargs["device"] == "cuda" and not pattern_fault and not shared else [0, 1])

        made, out = [], {}
        def empty_like(index):
            made.append(Words())
            return made[-1]

        torch = types.SimpleNamespace(
            cuda=types.SimpleNamespace(empty_cache=lambda: None, mem_get_info=lambda: (64, 0),
                                       synchronize=lambda: None),
            int32=int, arange=arange, empty_like=empty_like, count_nonzero=int,
            mul=lambda index, factor, out: out.copy_([word * factor for word in index]))
        with mock.patch.object(check, "BLOCK_WORDS", 2):
            check.check_vram(torch, 0, 1, False, out)
        # The index fault changes one word in the counter and one in each block.
        expected = 2 if shared else 1 if pattern_fault else 3
        self.assertEqual(out["wrong_words"], expected)

    def test_waits_until_the_offsets_are_there(self):
        now = [0.0]
        reads = iter([{"core": 0, "mem": 0}, {"core": 60, "mem": 0}, {"core": 60, "mem": 500}])
        got = check.wait_for_offsets(lambda: next(reads), {"core": 60, "mem": 500},
                                     sleep=lambda s: now.__setitem__(0, now[0] + s), clock=lambda: now[0])
        self.assertEqual(got, {"core": 60, "mem": 500})

    def test_gives_up_at_the_timeout(self):
        now = [0.0]
        got = check.wait_for_offsets(lambda: {"core": 0, "mem": None}, {"core": 0, "mem": 0}, timeout_s=2,
                                     sleep=lambda s: now.__setitem__(0, now[0] + s), clock=lambda: now[0])
        self.assertFalse(check.offsets_match(got, {"core": 0, "mem": 0}), "an unreadable offset is not 0")

    def test_expected_offset_can_be_left_open(self):
        self.assertTrue(check.offsets_match({"core": 45, "mem": 0}, {"core": None, "mem": 0}))

    def test_digest_missing_from_the_reference_is_an_error(self):
        self.assertEqual(check.digest_errors({"a": "1", "b": "2", "c": "3"}, {"a": "1", "b": "x"}), ["b", "c"])

    def test_reference_has_to_have_passed(self):
        digests = {"float32": "1"}
        self.assertEqual(check.reference_digests({"passed": True, "matmul": {"sha256": digests}}), digests)
        for report in ({"passed": False, "matmul": {"sha256": digests}}, {"matmul": {"sha256": digests}}):
            self.assertRaises(ValueError, check.reference_digests, report)

    def main(self, *argv, offsets=None, matmul=lambda out: None, vram=lambda out: None):
        nvml = types.SimpleNamespace(offsets=lambda: offsets or {"core": 0, "mem": 0}, sample=dict)
        with mock.patch.dict(sys.modules, torch=types.ModuleType("torch")), \
                mock.patch.object(check, "Nvml", lambda: nvml), \
                mock.patch.object(check, "wait_for_offsets", lambda read, expected: read()), \
                mock.patch.object(check, "check_matmul", lambda *args: matmul(args[-1])), \
                mock.patch.object(check, "check_vram", lambda *args: vram(args[-1])), \
                mock.patch.object(sys, "argv", ["check", "--core", "0", "--mem", "0", *argv]), \
                redirect_stdout(io.StringIO()) as out:
            status = check.main()
        return status, json.loads(out.getvalue())

    def test_missing_offset_getter(self):
        with mock.patch.object(check.ctypes, "CDLL", return_value=types.SimpleNamespace(
                nvmlInit_v2=lambda: 0, nvmlDeviceGetHandleByIndex_v2=lambda *args: 0)):
            with self.assertRaisesRegex(RuntimeError, "nvmlDeviceGetGpcClkVfOffset"):
                check.Nvml().offsets()

    def test_invalid_inputs_cannot_run(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "reference.json"
            for report in ([], {"passed": True, "matmul": {"sha256": []}}):
                path.write_text(json.dumps(report))
                self.assertEqual(self.main("--reference", str(path))[0], check.CANNOT_RUN)
        self.assertEqual(self.main("--vram-gib", "inf", vram=lambda out: int(float("inf")))[0],
                         check.CANNOT_RUN)

    def test_wrong_data_survives_a_later_error(self):
        def no_memory(out):
            raise RuntimeError("out of memory")

        def wrong_word_then_error(out):
            out["wrong_words"] = 1
            no_memory(out)

        def wrong_product(out):
            out.update(rounds=9, wrong_products={"float32": 1})

        for matmul, vram, status in ((wrong_product, no_memory, check.WRONG_DATA),
                                     (lambda out: None, wrong_word_then_error, check.WRONG_DATA),
                                     (lambda out: None, no_memory, check.CANNOT_RUN)):
            got, report = self.main(matmul=matmul, vram=vram)
            self.assertEqual(got, status, report)
            self.assertIn("out of memory", report["error"])
            self.assertEqual(bool(report["wrong_data"]), status == check.WRONG_DATA)

    def test_offsets_only_checks_nothing_else(self):
        def not_called(out):
            raise AssertionError("ran a check")

        for offsets, status in (({"core": 0, "mem": 0}, check.OK), ({"core": 60, "mem": 0}, check.WRONG_OFFSETS)):
            self.assertEqual(self.main("--offsets-only", offsets=offsets, matmul=not_called)[0], status)

    def test_a_run_without_time_is_refused(self):
        for seconds in ("0", "-1", "nan", "inf"):
            with self.subTest(seconds=seconds), mock.patch("sys.stderr", io.StringIO()), \
                    self.assertRaises(SystemExit):
                self.main(f"--seconds={seconds}")

    def test_summary_skips_values_nvml_does_not_give(self):
        got = check.summarize([{"core_mhz": 100, "power_w": None}, {"core_mhz": 300}, {"core_mhz": 200}])
        self.assertEqual((got["core_mhz"], got["power_w"]), (200, None))


class TestNvencSessions(unittest.TestCase):
    def test_encoder_timeout_survives_partial_success(self):
        with tempfile.TemporaryDirectory() as work:
            ffmpeg = Path(work) / "ffmpeg"
            ffmpeg.write_text("""#!/bin/bash
case "$*" in
    *framemd5*) for i in {1..240}; do echo "0, $i"; done ;;
    */2.h264) exit 124 ;;
    *) echo frame=1; echo frame=240 ;;
esac
""")
            ffmpeg.chmod(0o755)
            out = Path(work) / "out"
            out.mkdir()
            (out / "2.md5").write_text("stale\n")
            result = subprocess.run(["bash", str(ROOT / "tools/nvenc_sessions.sh"), "2", str(out)],
                                    env={"PATH": f"{work}:/usr/bin:/bin"}, capture_output=True, text=True,
                                    check=False, timeout=60)
            self.assertEqual(result.returncode, 124, result.stderr)
            self.assertIn("1 of 2 simultaneous encodes complete, 1 distinct", result.stdout)

    def test_late_encoder_does_not_count_as_simultaneous(self):
        with tempfile.TemporaryDirectory() as work:
            ffmpeg = Path(work) / "ffmpeg"
            ffmpeg.write_text("""#!/bin/bash
out=${!#}
case "$*" in
    *framemd5*) for i in {1..240}; do echo "0, $i"; done; exit 0 ;;
    */2.h264) until [ -s "${out%/*}/1.interval" ]; do sleep 0.01; done ;;
esac
echo frame=1
echo frame=240
""")
            ffmpeg.chmod(0o755)
            result = subprocess.run(["bash", str(ROOT / "tools/nvenc_sessions.sh"), "2", f"{work}/out"],
                                    env={"PATH": f"{work}:/usr/bin:/bin"}, capture_output=True, text=True,
                                    check=False, timeout=60)
        self.assertIn("1 of 2 simultaneous encodes complete, 1 distinct", result.stdout)

    def test_stream_whose_decoder_failed_does_not_count(self):
        with tempfile.TemporaryDirectory() as work:
            ffmpeg = Path(work) / "ffmpeg"
            ffmpeg.write_text("""#!/bin/bash
case "$*" in
    *framemd5*) echo '#header'; for i in {1..240}; do echo "0, $i"; done; [[ "$*" != */2.h264* ]] ;;
    *) echo frame=1; sleep 1; echo frame=240 ;;
esac
""")
            ffmpeg.chmod(0o755)
            result = subprocess.run(["bash", str(ROOT / "tools/nvenc_sessions.sh"), "3", f"{work}/out"],
                                    env={"PATH": f"{work}:/usr/bin:/bin"}, capture_output=True, text=True,
                                    check=False, timeout=60)
        self.assertEqual(result.stdout, "nvenc: 2 of 3 simultaneous encodes complete, 1 distinct output(s)\n",
                         result.stderr)


if __name__ == "__main__":
    unittest.main()
