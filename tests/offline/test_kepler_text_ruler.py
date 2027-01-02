import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location("kepler_text_ruler", ROOT / "tools/kepler_text_ruler.py")
kr = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(kr)


class Geometry(unittest.TestCase):
    def test_every_row_is_exactly_the_console_width(self):
        for cols, rows in [(80, 25), (24, 5), (2, 100), (1, 3), (3, 1), (4, 2), (240, 75)]:
            lines = kr.ruler(cols, rows).split("\n")
            self.assertEqual(len(lines), rows, (cols, rows))
            for line in lines:
                self.assertEqual(len(line), cols, (cols, rows, line))

    def test_last_column_is_the_marker_on_every_row(self):
        for cols, rows in [(1, 3), (2, 100), (24, 5), (80, 25)]:
            for line in kr.ruler(cols, rows).split("\n"):
                self.assertTrue(line.endswith("#"), (cols, rows, line))

    def test_header_fits_beside_the_row_label_on_a_wide_console(self):
        first = kr.ruler(80, 25).split("\n")[0]
        self.assertIn(" 80 columns x 25 rows ", first)
        self.assertTrue(first.startswith("01"))

    def test_rows_are_numbered_from_one(self):
        lines = kr.ruler(24, 5).split("\n")
        self.assertEqual([line[:2] for line in lines], ["01", "02", "03", "04", "05"])

    def test_no_trailing_newline(self):
        self.assertFalse(kr.ruler(24, 5).endswith("\n"))


if __name__ == "__main__":
    unittest.main()
