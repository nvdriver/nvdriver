"""Synthetic source discovery tests; the migration oracle is never executed."""
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[2] / "tools/check_root_migration_oracle.py"
SPEC = importlib.util.spec_from_file_location("check_root_migration_oracle", SCRIPT)
ORACLE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ORACLE)


class RootMigrationSourceTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        self.primary = root / "primary"
        self.secondary = root / "secondary"
        analysis = root / "analysis"
        self.reference = analysis / "reference" / f"open-gpu-kernel-modules-{ORACLE.EXPECTED_RELEASE}"
        patcher = patch.dict(os.environ, {
            "NV_RS_OPEN_GPU_SRC": str(self.primary),
            "OPEN_GPU_ROOT": str(self.secondary),
            "NV_RS_ANALYSIS_ROOT": str(analysis),
        }, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def checkout(self, root, release, *, source=True):
        root.mkdir(parents=True, exist_ok=True)
        (root / "version.mk").write_text(f"NVIDIA_VERSION = {release}\n", encoding="utf-8")
        path = root / "src" / ORACLE.VASPACE_REL
        if source:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.touch()
        return path.resolve()

    def test_selects_first_existing_source_with_exact_release(self):
        self.checkout(self.primary, "620.70.06")
        secondary = self.checkout(self.secondary, ORACLE.EXPECTED_RELEASE)
        reference = self.checkout(self.reference, ORACLE.EXPECTED_RELEASE)
        self.assertEqual(ORACLE.find_gpu_vaspace_source(), secondary)
        secondary.unlink()
        self.assertEqual(ORACLE.find_gpu_vaspace_source(), reference)

    def test_matching_metadata_without_source_cannot_validate_wrong_release_file(self):
        self.checkout(self.primary, ORACLE.EXPECTED_RELEASE, source=False)
        self.checkout(self.secondary, "620.70.06")
        self.checkout(self.reference, ORACLE.EXPECTED_RELEASE, source=False)
        with self.assertRaisesRegex(SystemExit, r"gpu_vaspace\.c \(matching release metadata required\)"):
            ORACLE.find_gpu_vaspace_source()
