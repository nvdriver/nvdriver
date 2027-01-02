"""Synthetic source collection without invoking binary tools."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from tools.verify_580_citations import collect_citations


class CitationSourceOverlapTests(unittest.TestCase):
    def test_explicit_file_and_directory_do_not_duplicate_locations(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "example.rs"
            source.write_text("// _nv123456rm\n// _nv123456rm\n")
            self.assertEqual(
                collect_citations([root, source], root),
                {"_nv123456rm": ["example.rs:1", "example.rs:2"]},
            )
