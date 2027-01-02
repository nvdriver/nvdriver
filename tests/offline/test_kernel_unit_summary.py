"""Check kernel unit reporting with synthetic shard summaries."""
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/test_kernel_unit.sh"


class KernelUnitSummaryTests(unittest.TestCase):
    def test_report_and_verdict(self):
        report = SCRIPT.read_text().split('cat "$out"/log.*\n', 1)[1]
        for name, shards, total, status, ran, ignored, verdict in (
            ("complete", [(3, 0, 0)], 3, 0, 3, 0, 0),
            ("mixed", [(2, 0, 0), (1, 0, 2)], 5, 0, 3, 2, 1),
            ("ignored", [(0, 0, 3)], 3, 0, 0, 3, 1),
            ("missing", [None], 3, 0, 0, 0, 1),
            ("failed", [(1, 1, 1)], 3, 1, 2, 1, 1),
        ):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as out:
                for index, counts in enumerate(shards):
                    log = "no suite summary\n"
                    if counts is not None:
                        passed, failed, skipped = counts
                        outcome = "FAILED" if failed else "ok"
                        log = (f"test result: {outcome}. {passed} passed; {failed} failed; "
                               f"{skipped} ignored; 0 measured; 0 filtered out\n")
                    if name == "mixed" and index == 0:
                        log = ("test tests::ignored_value_is_retained ... ok\n"
                               "test tests::accepts_value ... ok\n" + log)
                    if name == "mixed" and index == 1:
                        # libtest PrettyFormatter prints `ignored, <reason>` on the test line.
                        log = (
                            "test tests::loads_default ... ok\n"
                            "test tests::needs_fixture ... ignored, fixture unavailable\n"
                            "test tests::needs_oracle ... ignored, expected transcript: "
                            "test result: ok. 99 passed; 0 failed; 0 ignored;\n" + log
                        )
                    Path(out, f"log.{index}").write_text(log)
                result = subprocess.run(
                    ["/bin/sh", "-ec", 'out=$1 total=$2 status=$3 shards=$4\n' + report,
                     "summary", out, str(total), str(status), str(len(shards))],
                    capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(result.returncode, verdict, result.stderr)
                self.assertEqual(result.stdout, f"kernel unit tests: {ran} of {total} run, "
                                                f"{ignored} ignored in {len(shards)} processes\n")


if __name__ == "__main__":
    unittest.main()
