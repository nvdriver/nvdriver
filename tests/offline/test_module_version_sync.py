#!/usr/bin/env python3
"""Offline check that dkms.conf PACKAGE_VERSION matches nvidia_rs MODULE_VERSION."""

import pathlib
import re
import shlex
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(
    r"^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)"
    r"(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)


def _parse_dkms_version(text: str) -> str:
    matches: list[str] = []
    for raw_line in text.splitlines():
        lexer = shlex.shlex(raw_line, posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        for token in lexer:
            if token.startswith("PACKAGE_VERSION="):
                matches.append(token.split("=", 1)[1])
            elif "PACKAGE_VERSION=" in token:
                raise AssertionError(
                    f"unparsed PACKAGE_VERSION assignment in dkms.conf token: {token!r}"
                )
    if len(matches) != 1:
        raise AssertionError(f"expected 1 PACKAGE_VERSION in dkms.conf, found {matches!r}")
    return matches[0]


def _read_dkms_version() -> str:
    return _parse_dkms_version((REPO_ROOT / "dkms.conf").read_text(encoding="utf-8"))


def _read_module_version() -> str:
    text = (REPO_ROOT / "kernel-open/nvidia/diagnostic.c").read_text(encoding="utf-8")
    matches = re.findall(r'^\s*MODULE_VERSION\(\s*"([^"]+)"\s*\)\s*;', text, re.MULTILINE)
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

    def test_parse_dkms_version_handles_comments_and_rejects_duplicates(self) -> None:
        self.assertEqual(
            _parse_dkms_version('PACKAGE_VERSION="0.4.0" # release\n'),
            "0.4.0",
        )
        self.assertEqual(
            _parse_dkms_version("# PACKAGE_VERSION=\"0.3.2\"\nPACKAGE_VERSION='0.4.0'\n"),
            "0.4.0",
        )
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"\nPACKAGE_VERSION="0.4.1" # release\n')
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"; PACKAGE_VERSION=0.4.1\n')
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"\ntrue &&PACKAGE_VERSION="0.4.1"\n')
        with self.assertRaises(AssertionError):
            _parse_dkms_version('PACKAGE_VERSION="0.4.0"\nfalse ||PACKAGE_VERSION=0.4.1\n')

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
