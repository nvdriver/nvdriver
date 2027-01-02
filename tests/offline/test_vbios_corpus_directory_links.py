"""Synthetic directory inventory; no VBIOS data or parser execution."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import vbios_corpus_check as corpus


class DirectoryLinkTests(unittest.TestCase):
    def test_inventory_counts_directory_link_without_reading_its_target(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            scanned, outside = root / "scanned", root / "outside"
            scanned.mkdir()
            outside.mkdir()
            (outside / "synthetic.bin").write_bytes(b"synthetic")
            (scanned / "linked-directory").symlink_to(outside, target_is_directory=True)
            with patch.object(corpus, "read_regular") as read:
                images, skipped = corpus.inventory([str(scanned)])
            read.assert_not_called()
            self.assertEqual(images, {})
            self.assertEqual(skipped, {"symbolic link in a directory (not followed)": 1})
