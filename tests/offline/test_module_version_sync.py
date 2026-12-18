#!/usr/bin/env python3
"""Offline check that dkms.conf PACKAGE_VERSION matches nvidia_rs MODULE_VERSION."""

import pathlib
import re
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(
    r"^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)"
    r"(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)


def _read_dkms_version() -> str:
    text = (REPO_ROOT / "dkms.conf").read_text(encoding="utf-8")
    matches = re.findall(r'^PACKAGE_VERSION="([^"]+)"$', text, re.MULTILINE)
    if len(matches) != 1:
        raise AssertionError(f"expected 1 PACKAGE_VERSION in dkms.conf, found {matches!r}")
    return matches[0]


def _read_module_version() -> str:
    text = (REPO_ROOT / "kernel-open/nvidia/diagnostic.c").read_text(encoding="utf-8")
    matches = re.findall(r'^MODULE_VERSION\("([^"]+)"\);$', text, re.MULTILINE)
    if len(matches) != 1:
        raise AssertionError(
            f"expected 1 MODULE_VERSION in kernel-open/nvidia/diagnostic.c, found {matches!r}"
        )
    return matches[0]


class ModuleVersionSyncTests(unittest.TestCase):
    def test_semver_pattern_accepts_valid_and_rejects_invalid(self) -> None:
        for valid in ("0.4.0", "1.2.3-rc.1", "1.2.3-0a.1+build.42"):
            with self.subTest(valid=valid):
                self.assertRegex(valid, SEMVER_RE)
        for invalid in ("01.4.0", "0.4.0-..", "0.4.0-01", "0.4.0-", "0.4.0+", "0.4"):
            with self.subTest(invalid=invalid):
                self.assertNotRegex(invalid, SEMVER_RE)

    def test_dkms_and_module_version_match(self) -> None:
        dkms_version = _read_dkms_version()
        module_version = _read_module_version()
        self.assertRegex(dkms_version, SEMVER_RE)
        self.assertEqual(
            module_version,
            dkms_version,
            "kernel-open/nvidia/diagnostic.c MODULE_VERSION must match dkms.conf PACKAGE_VERSION",
        )


if __name__ == "__main__":
    unittest.main()
