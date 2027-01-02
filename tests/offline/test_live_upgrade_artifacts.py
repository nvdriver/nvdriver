"""Read-only manifest tests; no module or firmware is actually loaded."""
from pathlib import Path
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from live_upgrade_artifacts import create_manifest, verify_manifest


class ManifestTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "modules").mkdir()
        (self.root / "modules/driver.ko").write_bytes(b"fake module")
        (self.root / "firmware.bin").write_bytes(b"fake firmware")
        self.inventory = {"modules/driver.ko": "module", "firmware.bin": "firmware"}

    def manifest(self):
        return create_manifest(self.root, "test-kernel", self.inventory)

    def test_round_trip_deterministic_and_not_qualification(self):
        m = self.manifest()
        self.assertEqual(m, create_manifest(self.root, "test-kernel",
                                            dict(reversed(list(self.inventory.items())))))
        result = verify_manifest(self.root, m, "test-kernel")
        self.assertTrue(result["selected_artifacts_match"])
        self.assertFalse(result["dependency_closure_verified"])
        self.assertFalse(result["module_abi_verified"])
        self.assertFalse(result["signatures_verified"])
        self.assertFalse(result["live_activation_supported"])

    def test_manifest_size_requires_nonnegative_integer(self):
        for data, impostors in ((b"", (False, 0.0, "0", None, -1)),
                                (b"x", (True, 1.0, "1", None, -1))):
            (self.root / "firmware.bin").write_bytes(data)
            manifest = self.manifest()
            self.assertTrue(verify_manifest(self.root, manifest, "test-kernel")
                            ["selected_artifacts_match"])
            for value in impostors:
                with self.subTest(data=data, value=value):
                    malformed = json.loads(json.dumps(manifest))
                    malformed["artifacts"][0]["size"] = value
                    with self.assertRaisesRegex(ValueError, "invalid artifact size"):
                        verify_manifest(self.root, malformed, "test-kernel")

    def test_changed_removed_or_wrong_kernel_rejected(self):
        m = self.manifest()
        with self.assertRaises(ValueError):
            verify_manifest(self.root, m, "different-kernel")
        (self.root / "firmware.bin").write_bytes(b"fake firmwarE")
        with self.assertRaises(ValueError):
            verify_manifest(self.root, m, "test-kernel")
        (self.root / "firmware.bin").unlink()
        with self.assertRaises(FileNotFoundError):
            verify_manifest(self.root, m, "test-kernel")

    def test_traversal_and_absolute_paths_rejected(self):
        for path in ("/etc/passwd", "../file", "./firmware.bin", "modules//driver.ko"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                create_manifest(self.root, "test-kernel", {path: "module"})

    def test_symlink_and_fifo_rejected(self):
        (self.root / "alias").symlink_to("firmware.bin")
        (self.root / "dirlink").symlink_to("modules")
        for path in ("alias", "dirlink/driver.ko"):
            with self.subTest(path=path), self.assertRaises(OSError):
                create_manifest(self.root, "test-kernel", {path: "module"})
        os.mkfifo(self.root / "pipe")
        with self.assertRaises(ValueError):
            create_manifest(self.root, "test-kernel", {"pipe": "module"})

    def test_empty_invalid_and_duplicate_inventory_rejected(self):
        for inv in ({}, {"firmware.bin": "unknown"}):
            with self.assertRaises(ValueError):
                create_manifest(self.root, "test-kernel", inv)
        m = self.manifest()
        m["artifacts"].append(m["artifacts"][0])
        with self.assertRaises(ValueError):
            verify_manifest(self.root, m, "test-kernel")


if __name__ == "__main__":
    unittest.main()
