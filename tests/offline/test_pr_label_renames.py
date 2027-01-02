"""Synthetic GitHub file records; no label API calls."""

import unittest

from tools.pr_labels import classify


class RenameAreaTests(unittest.TestCase):
    def test_cross_subsystem_rename_counts_lines_once(self):
        files = [
            {"status": "renamed", "previous_filename": "src/firmware.rs", "filename": "tools/helper.py",
             "additions": 3, "deletions": 4},
            {"filename": "tests/test_helper.py", "additions": 2},
        ]
        self.assertEqual(classify(files), ("size/XS", {
            "area/rust-core", "area/tools", "area/firmware", "area/tests",
        }, 9))

    def test_move_to_ignored_directory_still_affects_source_area(self):
        files = [{"status": "renamed", "previous_filename": "docs/guide.md",
                  "filename": "reports/guide.md", "deletions": 1}]
        self.assertEqual(classify(files), ("size/XS", {"area/docs"}, 0))
