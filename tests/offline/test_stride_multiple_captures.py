import contextlib
import csv
import io
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch


TOOL = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
tool = runpy.run_path(str(TOOL))
load, main = tool["load"], tool["main"]


class StrideCaptureTests(unittest.TestCase):
    def test_metadata_and_similar_comments_are_not_run_headers(self):
        data = (
            "# tool=cuda_stride_sweep version=1\n"
            "# label=GPU\r# tool=cuda_stride_sweep version=1\n"
            "# tool=cuda_stride_sweep version=1 is the producer\n"
            "# sm_mhz_before=400\n"
            "section,span_bytes,stride_bytes,mreads_per_s\n"
            "sweep,1024,64,10\n# sm_mhz_after=400\n"
        )
        with patch("builtins.open", side_effect=lambda *args, newline: io.StringIO(data, newline=newline)):
            self.assertEqual(load("capture.csv")[1], {(1024, 64): 10.0})

    def test_cr_only_capture_is_parsed(self):
        data = (
            "# tool=cuda_stride_sweep version=1\r# label=GPU\r"
            "section,span_bytes,stride_bytes,mreads_per_s\r"
            "sweep,1024,64,10\r"
        )
        with patch("builtins.open", side_effect=lambda *args, newline: io.StringIO(data, newline=newline)):
            self.assertEqual(load("capture.csv")[1], {(1024, 64): 10.0})

    def test_mixed_line_endings_are_parsed(self):
        data = (
            "# tool=cuda_stride_sweep version=1\r\n"
            "# label=GPU\r# sm_mhz_before=400\n"
            "section,span_bytes,stride_bytes,mreads_per_s\r"
            "sweep,1024,64,10\rsweep,2048,64,20\n# sm_mhz_after=400\r\n"
        )
        with patch("builtins.open", side_effect=lambda *args, newline: io.StringIO(data, newline=newline)):
            header, medians, _ = load("capture.csv")
        self.assertEqual(medians, {(1024, 64): 10.0, (2048, 64): 20.0})
        self.assertEqual((header["label"], header["sm_mhz_before"], header["sm_mhz_after"]), ("GPU", "400", "400"))

    def test_cr_after_label_preserves_repetition_validation(self):
        data = (
            "# label=GPU\r# grid=1x1 reps=2\n"
            "section,span_bytes,stride_bytes,rep,mreads_per_s\n"
            "sweep,1024,64,0,10\n"
        )
        with (patch("builtins.open", side_effect=lambda *args, newline: io.StringIO(data, newline=newline)),
              self.assertRaisesRegex(ValueError, "1 samples, expected 2")):
            load("capture.csv")

    def test_csv_parser_error_is_an_input_error(self):
        data = "section,span_bytes,stride_bytes,mreads_per_s\nsweep,1024,64," + "1" * (csv.field_size_limit() + 1)
        with (patch("builtins.open", side_effect=lambda *args, newline: io.StringIO(data, newline=newline)),
              contextlib.redirect_stderr(io.StringIO()) as stderr):
            self.assertEqual(main(["a.csv", "b.csv"]), 2)
        self.assertIn("error: field larger than field limit", stderr.getvalue())

    def test_concatenated_runs_are_not_pooled(self):
        def capture(clock, rate):
            return (
                f"# tool=cuda_stride_sweep version=1\n# sm_mhz_before={clock}\n"
                "section,span_bytes,stride_bytes,mreads_per_s\n"
                f"sweep,1024,64,{rate}\n# sm_mhz_after={clock}\n# complete=1\n"
            )

        first = capture(400, 10)
        with patch("builtins.open", return_value=io.StringIO(first)):
            self.assertEqual(load("capture.csv")[1], {(1024, 64): 10.0})
        with (patch("builtins.open", return_value=io.StringIO(first + capture(800, 30))),
              self.assertRaisesRegex(ValueError, "capture.csv: expected one stride sweep capture")):
            load("capture.csv")
