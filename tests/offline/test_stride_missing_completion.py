"""A stride capture without its completion record must not pass an --expect check."""
import contextlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
CAPTURE = ROOT / "reports/gm107-750ti-stride-sweep/sweep-stock-580.178.04.csv"
main = runpy.run_path(str(ROOT / "tools/compare_stride_sweeps.py"))["main"]
CHECKS = (["--expect-min-ratio", "0"], ["--expect-within", "1:139"])


class MissingCompletionTests(unittest.TestCase):
    def compare(self, a, b, *flags):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            status = main([str(a), str(b), *flags])
        return status, output.getvalue()

    def test_a_cut_capture_is_diagnostic_only(self):
        text = CAPTURE.read_text()
        trailer = text.index("# complete=1 ")
        last_rate = text.index("\n# sm_mhz_after=")
        self.assertTrue(text[:last_rate].endswith(",1144.1114"))
        cuts = {
            "no completion record": text[:trailer],
            "partial completion record": text[:trailer + len("# complete=")],
            # Every pair keeps its three repetitions, but the last rate reads as 11.
            "cut inside the last rate": text[:last_rate - len("44.1114")],
        }
        with tempfile.TemporaryDirectory() as tmp:
            cut = Path(tmp) / "cut.csv"
            for name, content in cuts.items():
                cut.write_text(content)
                for pair in ((CAPTURE, cut), (cut, CAPTURE)):
                    with self.subTest(cut=name, first=pair[0].name):
                        status, output = self.compare(*pair)
                        self.assertEqual(status, 0)
                        self.assertIn("note: at least one run did not complete", output)
                        for flags in CHECKS:
                            status, output = self.compare(*pair, *flags)
                            self.assertEqual(status, 1, flags)
                            self.assertIn("EXPECTATION FAILED: at least one run did not complete", output)

    def test_complete_and_unidentified_files_still_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            plain = Path(tmp) / "plain.csv"   # not a cuda_stride_sweep capture: no record to expect
            plain.write_text("section,span_bytes,stride_bytes,mreads_per_s\nsweep,1024,64,1\n")
            for path, flags in ((CAPTURE, CHECKS[0]), (CAPTURE, CHECKS[1]), (plain, CHECKS[0])):
                with self.subTest(path=path.name, flags=flags):
                    status, output = self.compare(path, path, *flags)
                    self.assertEqual(status, 0, output)
                    self.assertNotIn("did not complete", output)


if __name__ == "__main__":
    unittest.main()
