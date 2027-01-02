import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "gpu_firmware_trace_map", ROOT / "tools/gpu_firmware_trace_map.py"
)
trace_map = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(trace_map)


class FirmwareTraceMapInputTest(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(trace_map, "ROOT", self.directory))
        self.export_map = self.directory / "original-symbol-export-map.jsonl"
        self.row = {
            "name": "_nv043236rm",
            "decompiler_output": "synthetic.c",
            "mapped_entry": "1000",
            "ELF_st_value": 4096,
            "ELF_size": 16,
        }
        (self.directory / "synthetic.c").write_text("synthetic\n", encoding="utf-8")

    def assert_rejected(self, text, diagnostic):
        self.export_map.write_text(text, encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, diagnostic):
            trace_map.main(["--export-dir", str(self.directory)])
        self.assertFalse((self.directory / "reports").exists())

    def test_conflicting_milestone_rows_in_either_order(self):
        other = dict(self.row, ELF_st_value=8192)
        for rows in ((self.row, other), (other, self.row)):
            with self.subTest(rows=rows):
                self.assert_rejected(
                    "\n".join(map(json.dumps, rows)), "conflicting export rows for _nv043236rm"
                )

    def test_float_and_integer_values_conflict_in_either_order(self):
        as_float = dict(self.row, ELF_st_value=4096.0)
        for rows in ((as_float, self.row), (self.row, as_float)):
            with self.subTest(rows=rows):
                self.assert_rejected(
                    "\n".join(map(json.dumps, rows)), "conflicting export rows for _nv043236rm"
                )

    def test_identical_rows_allow_lookup_to_reach_next_milestone(self):
        line = json.dumps(self.row)
        self.assert_rejected(f"{line}\n{line}", "missing export row for _nv043182rm")

    def test_truncated_json_reports_physical_line_number(self):
        self.assert_rejected(
            json.dumps(self.row) + '\n\n{"name":', r"original-symbol-export-map\.jsonl:3:"
        )

    def test_truncated_export_row_identifies_missing_field(self):
        del self.row["ELF_size"]
        self.assert_rejected(json.dumps(self.row), "export row for _nv043236rm missing ELF_size")

    def test_row_without_symbol_name_reports_line_number(self):
        self.assert_rejected("{}", r"original-symbol-export-map\.jsonl:1: expected an export row")


if __name__ == "__main__":
    unittest.main()
