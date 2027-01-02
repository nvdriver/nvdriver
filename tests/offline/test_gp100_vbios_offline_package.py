"""Offline tests for the standalone GP100 VBIOS validation package.

The synthetic tests always run and use no firmware. The reference-image tests
run only when the existing local dumps are pointed at explicitly:

  NV_RS_GP100_410006_VBIOS  path to an 86.00.41.00.06 P100 dump
  NV_RS_GP100_3A0003_VBIOS  path to an 86.00.3A.00.03 P100 dump
  NV_RS_GP100_4D0001_VBIOS  path to an 86.00.4D.00.01 P100 dump

No ROM, captured replay payload or credential is stored in the repository.
"""
import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools/gp100_vbios_offline_package.py"
_CREATE_NO_WINDOW = (
    getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0
)
sys.path.insert(0, str(ROOT / "tools"))
import gp100_vbios_offline_package as package  # noqa: E402

EXPECTED_410006_SHA = "8127957e0c025c740a089f15cc9deb8e7652dcf8cbc40f540564b6d6681948f0"
EXPECTED_3A0003_SHA = "02b5b273a601ca70964096c82d6db1da80a9920e3f4ef3fc6da8c8fee86e92e1"
EXPECTED_4D0001_SHA = "fe338ee4dd647c81e1be1a26f03348c92364bb5d16ce3ca6bf6fd7c67602cfdc"
EXPECTED_RECORDS = {
    "pmgr-2a.bin": "59988e309bfb6de833c516668d07a22bf6799a0f6e6de4b5bb5430b0593672a1",
    "pmgr-26.bin": "075896dd0662d3c9b564aafa83288617cb6a7bc7a4ff65e8d4e3609ecc9ad932",
    "pmgr-27.bin": "ba8feab9fbaa0288f713645d8e174bab77069f7bfb1dc6fcd3cbda92ecd3d1de",
    "pmgr-28.bin": "4e75f657d3542994b67c598c0538206f4be60d4f27207059e5063dde308efa5d",
    "pmgr-29.bin": "9eac4879d832abb9712c1d4b834ff1302313c80a5e9fc84ab5f0b24796de75a7",
    "therm-22.bin": "eea4038ecc41bae791196d50718710ea50e208033f6875f68f5730185cd2dcff",
    "therm-23.bin": "210b164c70da65b2e25b0e77bab490a652741697853368750ab2d490a2288741",
}


def run(*args):
    return subprocess.run([sys.executable, str(TOOL), *map(str, args)],
                          capture_output=True, text=True,
                          creationflags=_CREATE_NO_WINDOW)


class SyntheticPackageTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.rom = self.dir / "synthetic.rom"
        self.rom.write_bytes(package._synthetic_vbios("86.00.41.00.06"))

    def tearDown(self):
        self.tmp.cleanup()

    def _build(self, out, *extra):
        proc = run("build", "--vbios", self.rom, "--out", out,
                   "--accept-unverified-image", *extra)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return out

    def _compare(self, members, *extra, report=None):
        args = ["compare", "--vbios", self.rom, "--members", members,
                "--accept-unverified-image", *extra]
        if report is not None:
            args += ["--report", report]
        return run(*args)

    def _record(self, comparison, artifact):
        return next(r for r in comparison["records"] if r["artifact"] == artifact)

    def test_identify_reports_supported_version_without_writing(self):
        proc = run("identify", "--vbios", self.rom)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(proc.stdout)
        self.assertEqual(doc["vbios_version"], "86.00.41.00.06")
        self.assertTrue(doc["supported_version"])
        self.assertFalse(doc["reference_image"])
        self.assertEqual(doc["file"], "synthetic.rom")

    def test_build_requires_explicit_opt_in_for_non_reference_image(self):
        out = self.dir / "out"
        proc = run("build", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("not one of the validated reference images", proc.stderr)
        self.assertFalse(out.exists())

    def test_build_with_opt_in_writes_six_records_and_report(self):
        out = self.dir / "out"
        proc = run("build", "--vbios", self.rom, "--out", out,
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        names = {p.name for p in out.iterdir()}
        self.assertEqual(names, {f"pmgr-{c:02x}.bin" for c in (0x2A, 0x26, 0x27, 0x28)}
                         | {f"therm-{c:02x}.bin" for c in (0x22, 0x23)}
                         | {"report.json"})
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(report["schema"], package.SCHEMA)
        self.assertEqual(report["support"]["status"], "version-only-unverified-image")
        self.assertEqual(report["summary"]["records"], 6)
        self.assertFalse(report["summary"]["stock_equivalent"])
        self.assertFalse(report["summary"]["submission_ready"])
        self.assertIn("0x24", report["summary"]["refused_classes"])
        self.assertTrue(report["runtime_unknown"])
        self.assertTrue(report["missing_reference_data"])
        self.assertTrue(any("offline" in x.lower() for x in report["limitations"]))
        self.assertEqual(report["input"]["file"], "synthetic.rom")

    def test_build_with_policy_writes_seventh_record(self):
        out = self.dir / "out"
        proc = run("build", "--vbios", self.rom, "--out", out,
                   "--accept-unverified-image", "--policy")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue((out / "pmgr-29.bin").is_file())
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(report["summary"]["records"], 7)
        self.assertIn("0x29", report["summary"]["classes"])

    def test_policy_serializer_refuses_nonempty_empty_relation_table(self):
        rom = bytearray(self.rom.read_bytes())
        rom[0x622] = 4  # non-zero stride so preflight reaches the serializer
        rom[0x623] = 1  # BIT 'P' 0x44 row count in the synthetic policy group
        bad = self.dir / "policy-nonempty.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                   "--accept-unverified-image", "--policy")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("non-empty policy relation", proc.stderr)

    def test_standalone_sibling_tables_reject_short_headers(self):
        cases = [
            (0x441, package.pmgr.emit_power_sensors),  # 0x28 sensors
            (0x461, package.pmgr.emit_power_devices),  # 0x3c devices
            (0x561, package.pmgr.emit_power_policy),   # 0x2c policy
            (0x601, package.pmgr.emit_power_policy),   # 0x4c relationships
        ]
        for offset, emitter in cases:
            with self.subTest(offset=hex(offset)):
                rom = bytearray(self.rom.read_bytes())
                rom[offset] = 0
                vb = package.pmgr.open_vbios(bytes(rom))
                with self.assertRaises(package.pmgr.PayloadError):
                    emitter(vb)

    def test_zero_policy_relation_pointer_is_missing_not_an_empty_table(self):
        rom = bytearray(self.rom.read_bytes())
        struct.pack_into("<I", rom, 0x340 + 0x44, 0)
        vb = package.pmgr.open_vbios(bytes(rom))
        self.assertIsNone(vb.table(0x44))
        with self.assertRaises(package.pmgr.PayloadError):
            package.pmgr.emit_power_policy(vb)
        bad = self.dir / "zero-relation.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                   "--accept-unverified-image", "--policy")
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("empty policy relations", proc.stderr)
        self.assertFalse((self.dir / "out").exists())

    def test_nonzero_empty_relation_table_and_constant_policy_provenance(self):
        vb = package.pmgr.open_vbios(self.rom.read_bytes())
        self.assertIsNotNone(vb.table(0x44))
        self.assertEqual(package.pmgr.emit_power_policy(vb)[0x0D:0x0F], b"\x01\x01")
        report, _ = self._package_inputs(include_policy=True)
        policy = next(r for r in report["records"] if r["artifact"] == "pmgr-29.bin")
        provenance = {r["offset"]: r["source"] for r in policy["field_provenance"]}
        self.assertIn("P[0x2c]", provenance["0x0c"])
        self.assertEqual(provenance["0x0d/0x0e"], "constant 1 [O]")


    def test_therm_report_carries_full_channel_mask(self):
        rom = bytearray(self.rom.read_bytes())
        rom[0x523] = 33  # channel count including slot 32
        rom[0x533:0x5C9] = bytes(0x5C9 - 0x533)  # clear rows 2..31
        row = 0x520 + 9 + 32 * 5
        rom[row:row + 5] = bytes([1, 0, 0, 0, 1])
        path = self.dir / "mask.rom"
        path.write_bytes(rom)
        out = self.dir / "mask-out"
        proc = run("build", "--vbios", path, "--out", out,
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads((out / "report.json").read_text())
        rec = next(r for r in report["records"] if r["class"] == "0x23")
        mask = rec["header"]["mask_hex"]
        self.assertEqual(len(mask), 64)
        mask_bytes = bytes.fromhex(mask)
        self.assertEqual(mask_bytes[0] & 0x03, 0x03)
        self.assertEqual(mask_bytes[4] & 0x01, 0x01)

    def test_verify_rejects_duplicate_report_keys(self):
        out = self._build(self.dir / "out")
        path = out / "report.json"
        text = path.read_text()
        text = text.replace('"summary": {',
                            '"summary": {\n    "stock_equivalent": true,', 1)
        path.write_text(text)
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("duplicate JSON key", proc.stderr)

    def test_verify_rejects_non_regular_artifact(self):
        if not hasattr(os, "mkfifo"):
            self.skipTest("FIFO creation unavailable")
        out = self._build(self.dir / "out")
        target = out / "therm-22.bin"
        target.unlink()
        os.mkfifo(target)
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("not a regular file", proc.stderr)

    def test_build_is_deterministic(self):
        a = self.dir / "a"
        b = self.dir / "b"
        for out in (a, b):
            proc = run("build", "--vbios", self.rom, "--out", out,
                       "--accept-unverified-image", "--policy")
            self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(sorted(p.name for p in a.iterdir()),
                         sorted(p.name for p in b.iterdir()))
        for path in a.iterdir():
            self.assertEqual(path.read_bytes(), (b / path.name).read_bytes(), path.name)

    def test_4d_version_is_recognized_but_synthetic_image_is_version_only(self):
        rom = self.dir / "synthetic-4d.rom"
        rom.write_bytes(package._synthetic_vbios("86.00.4D.00.01"))
        proc = run("identify", "--vbios", rom)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        info = json.loads(proc.stdout)
        self.assertTrue(info["supported_version"])
        self.assertFalse(info["reference_image"])
        out = self.dir / "synthetic-4d-out"
        proc = run("build", "--vbios", rom, "--out", out,
                   "--accept-unverified-image", "--policy")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(report["support"]["status"], "version-only-unverified-image")
        proc = run("compare", "--vbios", rom, "--members", out,
                   "--accept-unverified-image", "--policy")
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_unknown_version_is_refused_even_with_opt_in(self):
        bad = self.dir / "unknown.rom"
        bad.write_bytes(package._synthetic_vbios("86.00.41.00.07"))
        proc = run("identify", "--vbios", bad)
        self.assertEqual(proc.returncode, 2)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unsupported VBIOS version", proc.stderr)

    def test_missing_table_is_refused(self):
        rom = bytearray(self.rom.read_bytes())
        p = 0x340
        struct.pack_into("<I", rom, p + 0x40, 0x600)  # zero-filled area
        bad = self.dir / "missing.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("power equations", proc.stderr)

    def test_truncated_input_is_refused(self):
        bad = self.dir / "truncated.rom"
        bad.write_bytes(self.rom.read_bytes()[:0x100])
        proc = run("identify", "--vbios", bad)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("no 'Version", proc.stderr)

    def test_extended_version_token_is_refused(self):
        rom = bytearray(self.rom.read_bytes())
        rom[0xAF6] = ord("0")  # "86.00.41.00.060"
        bad = self.dir / "extended-version.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("no 'Version", proc.stderr)

    def test_version_suffixes_are_refused(self):
        for suffix in ("G", "_custom", "-custom"):
            with self.subTest(suffix=suffix):
                rom = bytearray(self.rom.read_bytes())
                rom[0xAF6:0xAF6 + len(suffix)] = suffix.encode("ascii")
                bad = self.dir / f"version-suffix-{suffix.strip('_ -')}.rom"
                bad.write_bytes(rom)
                proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                           "--accept-unverified-image")
                self.assertEqual(proc.returncode, 2)
                self.assertIn("no 'Version", proc.stderr)

    def test_duplicate_identical_version_markers_are_refused(self):
        rom = bytearray(self.rom.read_bytes())
        marker = b"Version 86.00.41.00.06 \r\n\x00"
        rom[0x1000:0x1000 + len(marker)] = marker
        bad = self.dir / "duplicate-version.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out",
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("exactly one VBIOS version marker", proc.stderr)

    def test_oversized_rom_is_refused_during_read(self):
        bad = self.dir / "large.rom"
        with bad.open("wb") as fh:
            fh.seek(package.MAX_ROM_BYTES)
            fh.write(b"x")
        proc = run("identify", "--vbios", bad)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("larger than the", proc.stderr)

    def test_install_failure_preserves_previous_package(self):
        out = self._build(self.dir / "out")
        before = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        report, artifacts = package.build_records(
            self.rom.read_bytes(), filename=str(self.rom),
            include_policy=False, accept_unverified=True)
        entries = list(out.iterdir())
        real_replace = package.os.replace
        calls = 0

        def flaky(src, dst):
            nonlocal calls
            calls += 1
            if calls == len(entries) + 2:
                raise OSError("injected install failure")
            return real_replace(src, dst)

        with mock.patch.object(package.os, "replace", side_effect=flaky):
            with self.assertRaises(package.PackageError):
                package._install_package(out, artifacts, report, True)
        after = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        self.assertEqual(after, before)
        self.assertEqual(list(self.dir.glob(".gp100-*")), [])

    def _package_inputs(self, include_policy=False):
        report, artifacts = package.build_records(
            self.rom.read_bytes(), filename=str(self.rom),
            include_policy=include_policy, accept_unverified=True)
        return report, artifacts

    def test_concurrent_writer_is_refused_and_completed_package_verifies(self):
        policy_report, policy_artifacts = self._package_inputs(include_policy=True)
        default_report, default_artifacts = self._package_inputs()
        real_write = package._write_report
        for force in (False, True):
            with self.subTest(force=force):
                out = self.dir / f"concurrent-{force}"

                def overlap(stage, report):
                    with self.assertRaisesRegex(package.PackageError, "output-directory lock"):
                        package._install_package(out, default_artifacts, default_report, force)
                    real_write(stage, report)

                with mock.patch.object(package, "_write_report", side_effect=overlap):
                    package._install_package(out, policy_artifacts, policy_report, False)
                proc = run("verify", "--vbios", self.rom, "--out", out)
                self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(list(self.dir.glob(".gp100-*")), [])

    def test_verify_refuses_while_a_cooperating_writer_lock_is_held(self):
        out = self._build(self.dir / "locked")
        lock = package._output_lock_path(out)
        lock.mkdir(parents=True)
        try:
            proc = run("verify", "--vbios", self.rom, "--out", out)
        finally:
            lock.rmdir()
        self.assertEqual(proc.returncode, 2)
        self.assertIn("output-directory lock", proc.stderr)
        self.assertNotIn("verify: PASS", proc.stdout)

    def test_verify_rejects_report_generation_replaced_during_verification(self):
        out = self._build(self.dir / "swapped-report")
        original = (out / "report.json").read_bytes()
        real = package._validate_report_claims

        def replace_report(report):
            real(report)
            stage = out.parent / "replacement-report.tmp"
            stage.write_bytes(original)
            os.replace(stage, out / "report.json")

        args = types.SimpleNamespace(out=str(out), vbios=str(self.rom))
        with mock.patch.object(package, "_validate_report_claims",
                               side_effect=replace_report):
            with self.assertRaisesRegex(package.PackageError, "generation changed"):
                package.cmd_verify(args)

    def test_verify_rejects_completed_force_swap_of_equation_artifact(self):
        out = self._build(self.dir / "force-swap")
        other = self.dir / "other.rom"
        data = bytearray(self.rom.read_bytes())
        data[0x485] ^= 1  # First synthetic type-5 equation field.
        other.write_bytes(data)
        report, artifacts = package.build_records(
            bytes(data), filename=str(other), include_policy=False, accept_unverified=True)
        equation = out / "pmgr-26.bin"
        self.assertNotEqual(equation.read_bytes(), artifacts[equation.name])
        real = package._file_sha

        def swap_after_hash(path):
            digest = real(path)
            if path == equation:
                package._install_package(out, artifacts, report, True)
            return digest

        args = types.SimpleNamespace(out=str(out), vbios=str(self.rom))
        with mock.patch.object(package, "_file_sha", side_effect=swap_after_hash):
            with self.assertRaisesRegex(package.PackageError, "package generation changed"):
                package.cmd_verify(args)
        self.assertEqual(equation.read_bytes(), artifacts[equation.name])
        proc = run("verify", "--vbios", other, "--out", out)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_force_refuses_unowned_or_modified_members_without_changing_them(self):
        for change in ("missing-report", "malformed-report", "modified-member"):
            with self.subTest(change=change):
                out = self._build(self.dir / change)
                if change == "missing-report":
                    (out / "report.json").unlink()
                elif change == "malformed-report":
                    (out / "report.json").write_text("{}")
                else:
                    (out / "pmgr-2a.bin").write_bytes(b"external stock member: preserve")
                before = {p.name: p.read_bytes() for p in out.iterdir()}
                proc = run("build", "--vbios", self.rom, "--out", out,
                           "--accept-unverified-image", "--force")
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertEqual({p.name: p.read_bytes() for p in out.iterdir()}, before)
        self.assertEqual(list(self.dir.glob(".gp100-*")), [])

    def test_whole_member_read_observes_append_but_explicit_slice_stays_bounded(self):
        member = self.dir / "growing.bin"
        real_open = Path.open
        for offset in (None, 0):
            with self.subTest(offset=offset):
                member.write_bytes(b"abcd")

                def append_before_open(path, mode="r", *args, **kwargs):
                    if path == member and mode == "rb":
                        with real_open(path, "ab") as fh:
                            fh.write(b"!")
                    return real_open(path, mode, *args, **kwargs)

                with mock.patch.object(Path, "open", new=append_before_open):
                    data, length, digest = package._read_member({
                        "path": member, "offset": offset,
                        "length": 4 if offset is not None else None,
                    }, 4)
                expected = b"abcd!" if offset is None else b"abcd"
                self.assertEqual(length, len(expected))
                self.assertEqual(digest, hashlib.sha256(expected).hexdigest())
                self.assertEqual(data, None if offset is None else expected)

    def test_install_cancel_after_replace_before_bookkeeping_recovers(self):
        out = self._build(self.dir / "out")
        before = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        report, artifacts = self._package_inputs()
        real_replace = package.os.replace
        calls = 0
        entries = len(list(out.iterdir()))

        def cancel_once(src, dst):
            nonlocal calls
            calls += 1
            if calls == entries + 1:  # first staged install replace
                real_replace(src, dst)
                raise KeyboardInterrupt
            return real_replace(src, dst)

        with mock.patch.object(package.os, "replace", side_effect=cancel_once):
            with self.assertRaises(KeyboardInterrupt):
                package._install_package(out, artifacts, report, True)
        after = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        self.assertEqual(after, before)
        self.assertEqual(list(self.dir.glob(".gp100-*")), [])

    def test_install_cancel_after_backup_replace_recovers(self):
        out = self._build(self.dir / "out")
        before = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        report, artifacts = self._package_inputs()
        real_replace = package.os.replace
        calls = 0

        def cancel_once(src, dst):
            nonlocal calls
            calls += 1
            if calls == 2:  # second prior-package move, before any bookkeeping
                real_replace(src, dst)
                raise KeyboardInterrupt
            return real_replace(src, dst)

        with mock.patch.object(package.os, "replace", side_effect=cancel_once):
            with self.assertRaises(KeyboardInterrupt):
                package._install_package(out, artifacts, report, True)
        after = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        self.assertEqual(after, before)
        self.assertEqual(list(self.dir.glob(".gp100-*")), [])

    def test_install_rollback_failure_keeps_backup_and_reports_path(self):
        out = self._build(self.dir / "out")
        before = {p.name: p.read_bytes() for p in out.iterdir() if p.is_file()}
        report, artifacts = self._package_inputs()
        real_replace = package.os.replace
        calls = 0
        entries = len(list(out.iterdir()))

        def fail_install_and_restore(src, dst):
            nonlocal calls
            calls += 1
            if calls == entries + 1:
                raise OSError("injected install failure")
            if calls > entries + 1:
                raise OSError("injected restore failure")
            return real_replace(src, dst)

        with mock.patch.object(package.os, "replace",
                               side_effect=fail_install_and_restore):
            with self.assertRaises(package.PackageError) as caught:
                package._install_package(out, artifacts, report, True)
        self.assertIn("backup retained at", str(caught.exception))
        backups = list(self.dir.glob(".gp100-backup-*"))
        self.assertEqual(len(backups), 1)
        kept = {p.name: p.read_bytes() for p in backups[0].iterdir()}
        self.assertEqual(kept, before)

    def test_install_resolves_symlink_output_for_stage_and_rollback(self):
        real = self.dir / "sub" / "real"
        real.mkdir(parents=True)
        link = self.dir / "out-link"
        try:
            link.symlink_to(real, target_is_directory=True)
        except OSError as exc:
            self.skipTest(f"symlinks unavailable: {exc}")
        report, artifacts = self._package_inputs()
        package._install_package(link, artifacts, report, False)
        self.assertTrue(link.is_symlink())
        before = {p.name: p.read_bytes() for p in real.iterdir() if p.is_file()}
        dirs: list[Path] = []
        real_mkdtemp = package.tempfile.mkdtemp

        def record_mkdtemp(*args, **kwargs):
            dirs.append(Path(kwargs["dir"]))
            return real_mkdtemp(*args, **kwargs)

        real_replace = package.os.replace
        calls = 0

        def fail_install(src, dst):
            nonlocal calls
            calls += 1
            if calls == len(before) + 1:
                raise OSError("injected install failure")
            return real_replace(src, dst)

        with mock.patch.object(package.tempfile, "mkdtemp",
                               side_effect=record_mkdtemp), \
             mock.patch.object(package.os, "replace", side_effect=fail_install):
            with self.assertRaises(package.PackageError):
                package._install_package(link, artifacts, report, True)
        after = {p.name: p.read_bytes() for p in real.iterdir() if p.is_file()}
        self.assertEqual(after, before)
        self.assertTrue(link.is_symlink())
        self.assertTrue(dirs)
        self.assertTrue(all(path == real.parent for path in dirs), dirs)

    def test_force_preflights_all_output_entries_before_deleting(self):
        out = self.dir / "out"
        out.mkdir()
        keep = out / "pmgr-2a.bin"
        keep.write_bytes(b"do not delete")
        (out / "report.json").mkdir()
        proc = run("build", "--vbios", self.rom, "--out", out,
                   "--accept-unverified-image", "--force")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("cannot be replaced safely", proc.stderr)
        self.assertEqual(keep.read_bytes(), b"do not delete")
        self.assertTrue((out / "report.json").is_dir())

    def test_build_refuses_artifact_alias_of_input_rom(self):
        out = self.dir / "out"
        out.mkdir()
        input_rom = out / "pmgr-2a.bin"
        input_rom.write_bytes(self.rom.read_bytes())
        before = input_rom.read_bytes()
        proc = run("build", "--vbios", input_rom, "--out", out,
                   "--accept-unverified-image", "--force")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the input VBIOS", proc.stderr)
        self.assertEqual(input_rom.read_bytes(), before)

    def test_compare_protects_skipped_policy_member(self):
        out = self._build(self.dir / "out", "--policy")
        member = out / "pmgr-29.bin"
        before = member.read_bytes()
        proc = self._compare(out, report=member)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the member/container input", proc.stderr)
        self.assertEqual(member.read_bytes(), before)

    def test_compare_protects_manifest_policy_container_when_skipped(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "policy-container"
        members.mkdir()
        container = members / "policy.bin"
        container.write_bytes((out / "pmgr-29.bin").read_bytes())
        manifest = members / "members.json"
        manifest.write_text(json.dumps({
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"pmgr-29.bin": {"file": "policy.bin"}},
        }))
        before = container.read_bytes()
        proc = self._compare(members, "--members-manifest", manifest,
                             report=container)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the member/container input", proc.stderr)
        self.assertEqual(container.read_bytes(), before)

    def test_compare_rejects_invalid_utf8_manifest(self):
        out = self._build(self.dir / "out", "--policy")
        manifest = self.dir / "bad-members.json"
        manifest.write_bytes(b"\xff\xfe")
        proc = self._compare(out, "--members-manifest", manifest)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("cannot read members manifest", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_compare_rejects_nul_manifest_filename(self):
        out = self._build(self.dir / "out")
        members = self.dir / "nul-members"
        shutil.copytree(out, members)
        manifest = self.dir / "nul-members.json"
        manifest.write_text(json.dumps({
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"pmgr-2a.bin": {"file": "bad\u0000name.bin"}},
        }))
        proc = self._compare(members, "--members-manifest", manifest)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("NUL", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_verify_rejects_invalid_utf8_report(self):
        out = self._build(self.dir / "out", "--policy")
        (out / "report.json").write_bytes(b"\xff\xfe")
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("cannot read report.json", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_verify_rejects_malformed_report_types(self):
        out = self._build(self.dir / "out", "--policy")
        original = json.loads((out / "report.json").read_text())

        def check(doc, expected):
            (out / "report.json").write_text(
                doc if isinstance(doc, str) else json.dumps(doc, indent=2) + "\n")
            proc = run("verify", "--vbios", self.rom, "--out", out)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn(expected, proc.stderr)
            self.assertNotIn("Traceback", proc.stderr)
            (out / "report.json").write_text(json.dumps(original, indent=2) + "\n")

        check("[]", "root must be an object")
        doc = json.loads(json.dumps(original))
        doc["support"]["status"] = []
        check(doc, "unknown support status")
        doc = json.loads(json.dumps(original))
        doc["input"]["file"] = {}
        check(doc, "input.file must be a non-empty string")
        doc = json.loads(json.dumps(original))
        doc["options"]["accept_unverified_image"] = "yes"
        check(doc, "accept_unverified_image must be boolean")
        doc = json.loads(json.dumps(original))
        doc["options"]["include_policy"] = 1
        check(doc, "include_policy must be boolean")

    def test_verify_accepts_renamed_input_file_label(self):
        out = self._build(self.dir / "out", "--policy")
        path = out / "report.json"
        doc = json.loads(path.read_text())
        doc["input"]["file"] = "renamed.rom"
        path.write_text(json.dumps(doc, indent=2) + "\n")
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_mapped_member_read_does_not_read_whole_container(self):
        path = self.dir / "container.bin"
        path.write_bytes(b"0123456789")
        with mock.patch.object(Path, "read_bytes",
                               side_effect=AssertionError("whole-file read")):
            data, length, digest = package._read_member({
                "path": path,
                "offset": 2,
                "length": 4,
                "source_file": "container.bin",
            }, 4)
        self.assertEqual(data, b"2345")
        self.assertEqual(length, 4)
        self.assertEqual(digest, package._sha(b"2345"))

    def test_mapped_member_short_read_is_refused(self):
        path = self.dir / "short-container.bin"
        path.write_bytes(b"0123")
        with self.assertRaises(package.PackageError) as caught:
            package._read_member({
                "path": path,
                "offset": 2,
                "length": 4,
                "source_file": "short-container.bin",
            }, 4)
        self.assertIn("member extraction past end", str(caught.exception))

    def test_mapped_member_huge_length_is_refused_before_read(self):
        path = self.dir / "container.bin"
        path.write_bytes(b"0123456789")
        with self.assertRaises(package.PackageError) as caught:
            package._read_member({
                "path": path,
                "offset": 0,
                "length": 1 << 63,
                "source_file": "container.bin",
            }, 4)
        self.assertIn("member extraction past end", str(caught.exception))
        self.assertNotIsInstance(caught.exception, OverflowError)

    def test_member_length_mismatch_returns_digest_without_bytes(self):
        path = self.dir / "oversized-member.bin"
        path.write_bytes(b"0123456789")
        data, length, digest = package._read_member({
            "path": path,
            "offset": None,
            "length": None,
            "source_file": "oversized-member.bin",
        }, 4)
        self.assertIsNone(data)
        self.assertEqual(length, 10)
        self.assertEqual(digest, package._sha(b"0123456789"))

    def test_member_map_rejects_null_range_fields(self):
        (self.dir / "member.bin").write_bytes(b"abcdefgh")
        manifest = self.dir / "members.json"
        for spec in ({"offset": None, "length": 4},
                     {"offset": 0, "length": None},
                     {"offset": None, "length": None}):
            with self.subTest(spec=spec):
                entry = dict(spec, file="member.bin")
                manifest.write_text(json.dumps({
                    "schema": package.MEMBER_MAP_SCHEMA,
                    "members": {"canonical": entry}}), encoding="utf-8")
                with self.assertRaises(package.PackageError):
                    package._member_map(self.dir, manifest, {"canonical"})

    def test_member_map_keeps_whole_file_when_range_keys_are_absent(self):
        (self.dir / "member.bin").write_bytes(b"abcdefgh")
        manifest = self.dir / "members.json"
        manifest.write_text(json.dumps({
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"canonical": {"file": "member.bin"}}}), encoding="utf-8")
        resolved = package._member_map(self.dir, manifest, {"canonical"})
        self.assertIsNone(resolved["canonical"]["offset"])
        self.assertIsNone(resolved["canonical"]["length"])

    def test_verify_detects_tampered_artifact(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out,
                             "--accept-unverified-image").returncode, 0)
        target = out / "pmgr-28.bin"
        data = bytearray(target.read_bytes())
        data[0x30] ^= 0x01
        target.write_bytes(data)
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("hash mismatch", proc.stderr)

    def test_verify_rejects_unrelated_files(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out,
                             "--accept-unverified-image").returncode, 0)
        (out / "notes.txt").write_text("unexpected")
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unexpected files", proc.stderr)

    def test_compare_identity_has_no_byte_values_by_default(self):
        out = self._build(self.dir / "out", "--policy")
        report_path = self.dir / "comparison.json"
        proc = self._compare(out, "--policy", report=report_path)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(report_path.read_text())
        self.assertEqual(doc["schema"], package.COMPARISON_SCHEMA)
        self.assertEqual(doc["summary"]["identical"], 7)
        self.assertTrue(doc["summary"]["all_exact_match"])
        self.assertEqual(doc["summary"]["claim"], "exact byte match for all supplied members")
        for record in doc["records"]:
            self.assertEqual(record["first_differences"], [])
            self.assertTrue(record["exact_match"])

    def test_compare_reports_changed_byte_offsets_and_runtime_labels(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "different"
        shutil.copytree(out, members)
        target = members / "pmgr-28.bin"
        data = bytearray(target.read_bytes())
        data[0x0C] ^= 0x01       # documented runtime header range
        data[0x30] ^= 0x01       # unexplained byte
        target.write_bytes(data)
        report_path = self.dir / "different.json"
        proc = self._compare(members, "--policy", report=report_path)
        self.assertEqual(proc.returncode, 1)
        doc = json.loads(report_path.read_text())
        record = self._record(doc, "pmgr-28.bin")
        self.assertEqual(record["status"], "different")
        self.assertEqual(record["different_bytes"], 2)
        self.assertEqual(record["runtime_unknown_differences"], 1)
        self.assertEqual(record["unexplained_differences"], 1)
        self.assertFalse(record["runtime_unknown_only"])
        self.assertFalse(record["exact_match"])
        self.assertEqual([r["start"] for r in record["ranges"]], ["0x000c", "0x0030"])
        self.assertEqual(record["first_differences"], [])
        self.assertFalse(doc["summary"]["all_exact_match"])
        self.assertIn("pmgr-28.bin", doc["summary"]["records_with_runtime_unknown_differences"])
        self.assertIn("pmgr-28.bin", doc["summary"]["records_with_unexplained_differences"])

    def test_compare_runtime_only_changes_are_not_an_exact_match(self):
        members = self._build(self.dir / "out", "--policy")
        target = members / "pmgr-28.bin"
        data = bytearray(target.read_bytes())
        # All three runtime ranges, including the adjacent pair at 0x13/0x14.
        for offset in (*range(0x0C, 0x10), *range(0x12, 0x18)):
            data[offset] ^= 1
        target.write_bytes(data)
        report = self.dir / "runtime.json"
        proc = self._compare(members, "--policy", report=report)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        doc = json.loads(report.read_text())
        record = self._record(doc, "pmgr-28.bin")
        self.assertTrue(record["runtime_unknown_only"])
        self.assertEqual(record["runtime_unknown_differences"], 10)
        self.assertEqual(record["unexplained_differences"], 0)
        self.assertEqual(record["different_bytes"], 10)
        self.assertFalse(record["exact_match"])
        self.assertFalse(doc["summary"]["all_exact_match"])

    def test_compare_can_explicitly_include_byte_values(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "different"
        shutil.copytree(out, members)
        target = members / "pmgr-28.bin"
        data = bytearray(target.read_bytes())
        data[0x30] ^= 0x01
        target.write_bytes(data)
        report_path = self.dir / "bytes.json"
        proc = self._compare(members, "--policy", "--include-bytes", report=report_path)
        self.assertEqual(proc.returncode, 1)
        record = self._record(json.loads(report_path.read_text()), "pmgr-28.bin")
        self.assertEqual(len(record["first_differences"]), 1)
        self.assertEqual(record["first_differences"][0]["offset"], "0x0030")
        self.assertIn("built", record["first_differences"][0])
        self.assertIn("stock", record["first_differences"][0])

    def test_compare_reports_missing_member(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "missing"
        shutil.copytree(out, members)
        (members / "therm-22.bin").unlink()
        report_path = self.dir / "missing.json"
        proc = self._compare(members, "--policy", report=report_path)
        self.assertEqual(proc.returncode, 1)
        doc = json.loads(report_path.read_text())
        record = self._record(doc, "therm-22.bin")
        self.assertEqual(record["status"], "missing")
        self.assertIsNone(record["input"])
        self.assertFalse(record["exact_match"])
        self.assertEqual(doc["summary"]["missing"], 1)
        self.assertFalse(doc["summary"]["all_exact_match"])

    def test_compare_reports_truncated_member_without_partial_match(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "truncated"
        shutil.copytree(out, members)
        target = members / "pmgr-2a.bin"
        target.write_bytes(target.read_bytes()[:100])
        report_path = self.dir / "truncated.json"
        proc = self._compare(members, "--policy", report=report_path)
        self.assertEqual(proc.returncode, 1)
        doc = json.loads(report_path.read_text())
        record = self._record(doc, "pmgr-2a.bin")
        self.assertEqual(record["status"], "length_mismatch")
        self.assertEqual(record["expected_length"], 528)
        self.assertEqual(record["input"]["length"], 100)
        self.assertEqual(record["different_bytes"], None)
        self.assertEqual(record["ranges"], [])
        self.assertFalse(record["exact_match"])

    def test_compare_refuses_report_alias_of_member_before_write(self):
        out = self._build(self.dir / "out", "--policy")
        member = out / "therm-22.bin"
        before = member.read_bytes()
        proc = self._compare(out, "--policy", report=member)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("refusing --report path", proc.stderr)
        self.assertIn("aliases the member/container input", proc.stderr)
        self.assertEqual(member.read_bytes(), before)

    def test_compare_refuses_report_alias_of_rom_before_write(self):
        out = self._build(self.dir / "out", "--policy")
        before = self.rom.read_bytes()
        proc = self._compare(out, "--policy", report=self.rom)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the VBIOS input", proc.stderr)
        self.assertEqual(self.rom.read_bytes(), before)

    def test_compare_refuses_normalized_report_alias(self):
        out = self._build(self.dir / "out", "--policy")
        member = out / "therm-22.bin"
        before = member.read_bytes()
        alias = out / ".." / out.name / "therm-22.bin"
        proc = self._compare(out, "--policy", report=alias)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("refusing --report path", proc.stderr)
        self.assertEqual(member.read_bytes(), before)

    def test_compare_refuses_report_alias_of_manifest(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "manifest-case"
        members.mkdir()
        shutil.copy2(out / "pmgr-2a.bin", members / "pmgr-2a.bin")
        manifest = members / "members.json"
        manifest.write_text(json.dumps({
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"pmgr-2a.bin": {"file": "pmgr-2a.bin"}},
        }))
        before = manifest.read_bytes()
        proc = self._compare(members, "--policy", "--members-manifest", manifest,
                             report=manifest)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the member manifest", proc.stderr)
        self.assertEqual(manifest.read_bytes(), before)

    def test_compare_refuses_report_alias_of_container(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "container-case"
        members.mkdir()
        (members / "container.bin").write_bytes((out / "pmgr-2a.bin").read_bytes())
        manifest = members / "members.json"
        manifest.write_text(json.dumps({
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"pmgr-2a.bin": {"file": "container.bin"}},
        }))
        before = (members / "container.bin").read_bytes()
        proc = self._compare(members, "--policy", "--members-manifest", manifest,
                             report=members / "container.bin")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the member/container input", proc.stderr)
        self.assertEqual((members / "container.bin").read_bytes(), before)

    def test_compare_refuses_report_alias_of_symlink(self):
        out = self._build(self.dir / "out", "--policy")
        member = out / "therm-22.bin"
        before = member.read_bytes()
        link = self.dir / "member-link.json"
        try:
            link.symlink_to(member)
        except OSError as exc:
            self.skipTest(f"symlinks unavailable: {exc}")
        proc = self._compare(out, "--policy", report=link)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("refusing --report path", proc.stderr)
        self.assertEqual(member.read_bytes(), before)

    def test_compare_refuses_report_alias_of_hardlink(self):
        out = self._build(self.dir / "out", "--policy")
        member = out / "therm-22.bin"
        before = member.read_bytes()
        hard = self.dir / "member-hardlink.json"
        try:
            os.link(member, hard)
        except OSError as exc:
            self.skipTest(f"hard links unavailable: {exc}")
        proc = self._compare(out, "--policy", report=hard)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("refusing --report path", proc.stderr)
        self.assertEqual(member.read_bytes(), before)
        self.assertEqual(hard.read_bytes(), before)

    def test_compare_allows_new_report_inside_members_directory(self):
        out = self._build(self.dir / "out", "--policy")
        report = out / "comparison-ok.json"
        proc = self._compare(out, "--policy", report=report)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(report.is_file())
        self.assertEqual(report.read_text().lstrip()[:1], "{")

    def test_compare_refuses_report_directory(self):
        out = self._build(self.dir / "out", "--policy")
        report_dir = self.dir / "report-dir"
        report_dir.mkdir()
        proc = self._compare(out, "--policy", report=report_dir)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("it is a directory", proc.stderr)

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires os.mkfifo")
    def test_compare_refuses_fifo_report_destination(self):
        out = self._build(self.dir / "out", "--policy")
        fifo = self.dir / "report.fifo"
        os.mkfifo(fifo)
        proc = self._compare(out, "--policy", report=fifo)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("not a regular file", proc.stderr)

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires os.mkfifo")
    def test_compare_refuses_fifo_member_manifest(self):
        out = self._build(self.dir / "out", "--policy")
        fifo = self.dir / "manifest.fifo"
        os.mkfifo(fifo)
        proc = self._compare(out, "--policy", "--members-manifest", fifo)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("members manifest is not a regular file", proc.stderr)

    def test_deeply_nested_manifest_is_a_controlled_error(self):
        members = self.dir / "members"
        members.mkdir()
        manifest = self.dir / "deep.json"
        manifest.write_text("[" * 100000 + "]" * 100000, encoding="utf-8")
        proc = self._compare(members, "--members-manifest", manifest)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("cannot read members manifest", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_deeply_nested_report_is_a_controlled_error(self):
        out = self._build(self.dir / "out")
        (out / "report.json").write_text("[" * 100000 + "]" * 100000, encoding="utf-8")
        proc = run("verify", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("cannot read report.json", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    @unittest.skipUnless(hasattr(sys, "set_int_max_str_digits"), "requires JSON integer limit")
    def test_json_integer_limit_errors_are_controlled_for_manifest_and_report(self):
        out = self._build(self.dir / "json-limit")
        invalid = '{"too_large":' + "1" * 700 + "}"
        manifest = self.dir / "huge-integer.json"
        manifest.write_text(invalid, encoding="utf-8")
        (out / "report.json").write_text(invalid, encoding="utf-8")
        with mock.patch.dict(os.environ, {"PYTHONINTMAXSTRDIGITS": "640"}):
            procs = [
                self._compare(out, "--members-manifest", manifest),
                run("verify", "--vbios", self.rom, "--out", out),
            ]
        for proc in procs:
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("cannot read", proc.stderr)
            self.assertNotIn("Traceback", proc.stderr)

    def test_write_json_replaces_swapped_symlink_without_following(self):
        target = self.dir / "input.bin"
        target.write_bytes(b"do not truncate")
        link = self.dir / "swapped.json"
        try:
            link.symlink_to(target)
        except OSError as exc:
            self.skipTest(f"symlinks unavailable: {exc}")
        package._write_json(link, {"ok": True})
        self.assertEqual(target.read_bytes(), b"do not truncate")
        self.assertFalse(link.is_symlink())
        self.assertTrue(json.loads(link.read_text())["ok"])

    def test_compare_reads_explicit_member_manifest_offsets(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "container"
        members.mkdir()
        container = bytearray()
        offsets = {}
        next_offset = 0x1000
        for name in sorted(p.name for p in out.iterdir() if p.suffix == ".bin"):
            data = (out / name).read_bytes()
            while len(container) < next_offset:
                container.append(0xAA)
            offsets[name] = next_offset
            container.extend(data)
            next_offset += len(data) + 0x40
        (members / "container.bin").write_bytes(container)
        manifest = {
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {
                name: {"file": "container.bin", "offset": hex(offset),
                       "length": (out / name).stat().st_size}
                for name, offset in offsets.items()
            },
        }
        (members / "members.json").write_text(json.dumps(manifest))
        report_path = self.dir / "container.json"
        proc = self._compare(members, "--policy", "--members-manifest",
                             members / "members.json", report=report_path)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(report_path.read_text())
        self.assertTrue(doc["summary"]["all_exact_match"])
        self.assertEqual(doc["members"]["pmgr-2a.bin"]["source_offset"], hex(offsets["pmgr-2a.bin"]))

    def test_compare_manifest_unlisted_member_is_missing(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "partial"
        members.mkdir()
        shutil.copy2(out / "pmgr-2a.bin", members / "one.bin")
        manifest = {
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"pmgr-2a.bin": {"file": "one.bin"}},
        }
        (members / "members.json").write_text(json.dumps(manifest))
        proc = self._compare(members, "--policy", "--members-manifest",
                             members / "members.json")
        self.assertEqual(proc.returncode, 1)
        self.assertIn("missing", proc.stdout)

    def test_compare_ignores_policy_member_without_policy_flag(self):
        out = self._build(self.dir / "out", "--policy")
        proc = self._compare(out)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("6 identical", proc.stdout)

    def test_compare_refuses_unknown_manifest_name(self):
        out = self._build(self.dir / "out", "--policy")
        members = self.dir / "badmap"
        members.mkdir()
        manifest = {
            "schema": package.MEMBER_MAP_SCHEMA,
            "members": {"pmgr-99.bin": {"file": "x.bin"}},
        }
        (members / "members.json").write_text(json.dumps(manifest))
        proc = self._compare(members, "--policy", "--members-manifest",
                             members / "members.json")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unknown canonical names", proc.stderr)

    def test_verify_rejects_altered_report_claims(self):
        out = self._build(self.dir / "out", "--policy")
        self.assertEqual(run("verify", "--vbios", self.rom, "--out", out).returncode, 0)
        original = json.loads((out / "report.json").read_text())

        def check(mutator, expected):
            doc = json.loads(json.dumps(original))
            mutator(doc)
            (out / "report.json").write_text(json.dumps(doc, indent=2) + "\n")
            proc = run("verify", "--vbios", self.rom, "--out", out)
            self.assertEqual(proc.returncode, 2)
            self.assertIn(expected, proc.stderr)
            (out / "report.json").write_text(json.dumps(original, indent=2) + "\n")

        check(lambda d: d["summary"].__setitem__("stock_equivalent", True),
              "stock_equivalent must be false")
        check(lambda d: d["records"][0].__setitem__("sha256", "0" * 64),
              "does not match the rebuilt report")
        check(lambda d: d["records"][0]["field_provenance"][0].__setitem__("source", "tampered"),
              "does not match the rebuilt report")
        check(lambda d: d.__setitem__("limitations", []),
              "does not match the rebuilt report")
        check(lambda d: d["summary"].__setitem__("extra_claim", "full"),
              "does not match the rebuilt report")
        check(lambda d: d.__setitem__("schema", "gp100-vbios-offline-validation/v1"),
              "unsupported report schema")

    def test_output_directory_guard(self):
        out = self.dir / "out"
        out.mkdir()
        (out / "keep.bin").write_bytes(b"do not delete")
        proc = run("build", "--vbios", self.rom, "--out", out,
                   "--accept-unverified-image", "--force")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unrelated entries", proc.stderr)
        self.assertEqual((out / "keep.bin").read_bytes(), b"do not delete")

    def test_force_replaces_only_package_artifacts(self):
        out = self.dir / "out"
        for _ in range(2):
            proc = run("build", "--vbios", self.rom, "--out", out,
                       "--accept-unverified-image", "--force")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(run("verify", "--vbios", self.rom, "--out", out).returncode, 0)
        self.assertEqual(list(self.dir.glob(".gp100-*")), [])

    def test_force_can_replace_policy_build_with_default_build(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out,
                             "--accept-unverified-image", "--policy").returncode, 0)
        self.assertTrue((out / "pmgr-29.bin").is_file())
        proc = run("build", "--vbios", self.rom, "--out", out,
                   "--accept-unverified-image", "--force")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertFalse((out / "pmgr-29.bin").exists())
        self.assertEqual(run("verify", "--vbios", self.rom, "--out", out).returncode, 0)

    def test_force_does_not_remove_stale_policy_alias_of_input_rom(self):
        out = self.dir / "out"
        out.mkdir()
        input_rom = out / "pmgr-29.bin"
        input_rom.write_bytes(self.rom.read_bytes())
        before = input_rom.read_bytes()
        proc = run("build", "--vbios", input_rom, "--out", out,
                   "--accept-unverified-image", "--force")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the input VBIOS", proc.stderr)
        self.assertEqual(input_rom.read_bytes(), before)

    def test_selftest_passes(self):
        proc = run("selftest")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("selftest: PASS", proc.stdout)


class ReferenceImageTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def _build(self, env_name, expected_sha, expected_version):
        path = os.environ.get(env_name)
        if not path:
            self.skipTest(f"set {env_name} to the existing local VBIOS dump")
        rom = Path(path)
        self.assertTrue(rom.is_file(), path)
        out = self.dir / expected_version.replace(".", "_")
        proc = run("build", "--vbios", rom, "--out", out, "--policy")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(report["input"]["sha256"], expected_sha)
        self.assertEqual(report["input"]["vbios_version"], expected_version)
        self.assertTrue(report["input"]["reference_image"])
        self.assertEqual(report["support"]["status"], "reference-image")
        by_name = {r["artifact"]: r for r in report["records"]}
        for name, digest in EXPECTED_RECORDS.items():
            self.assertIn(name, by_name)
            self.assertEqual(by_name[name]["sha256"], digest, name)
            self.assertEqual(package._sha((out / name).read_bytes()), digest, name)
        self.assertEqual(run("verify", "--vbios", rom, "--out", out).returncode, 0)
        return out, report

    def test_reference_86_00_41_00_06(self):
        out, report = self._build("NV_RS_GP100_410006_VBIOS",
                                  EXPECTED_410006_SHA, "86.00.41.00.06")
        self.assertTrue(report["summary"]["all_reference_matches"])

    def test_verify_preserves_recorded_opt_in_for_reference_image(self):
        path = os.environ.get("NV_RS_GP100_410006_VBIOS")
        if not path:
            self.skipTest("set NV_RS_GP100_410006_VBIOS")
        out = self.dir / "opt-in-reference"
        proc = run("build", "--vbios", path, "--out", out, "--policy",
                   "--accept-unverified-image")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads((out / "report.json").read_text())
        self.assertEqual(report["support"]["status"], "reference-image")
        self.assertTrue(report["options"]["accept_unverified_image"])
        proc = run("verify", "--vbios", path, "--out", out)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_reference_86_00_3A_00_03(self):
        out, report = self._build("NV_RS_GP100_3A0003_VBIOS",
                                  EXPECTED_3A0003_SHA, "86.00.3A.00.03")
        self.assertTrue(report["summary"]["all_reference_matches"])

    def test_reference_86_00_4D_00_01(self):
        out, report = self._build("NV_RS_GP100_4D0001_VBIOS",
                                  EXPECTED_4D0001_SHA, "86.00.4D.00.01")
        self.assertTrue(report["summary"]["all_reference_matches"])

    def test_all_reference_images_produce_identical_records(self):
        envs = [
            ("NV_RS_GP100_410006_VBIOS", EXPECTED_410006_SHA, "86.00.41.00.06"),
            ("NV_RS_GP100_3A0003_VBIOS", EXPECTED_3A0003_SHA, "86.00.3A.00.03"),
            ("NV_RS_GP100_4D0001_VBIOS", EXPECTED_4D0001_SHA, "86.00.4D.00.01"),
        ]
        if not all(os.environ.get(env) for env, _, _ in envs):
            self.skipTest("set all three reference VBIOS environment variables")
        outputs = [self._build(env, sha, version)[0] for env, sha, version in envs]
        for name in EXPECTED_RECORDS:
            first = (outputs[0] / name).read_bytes()
            for other in outputs[1:]:
                self.assertEqual(first, (other / name).read_bytes(), name)

    def test_compare_four_d_with_forty_one_members_is_exact(self):
        rom_41 = os.environ.get("NV_RS_GP100_410006_VBIOS")
        rom_4d = os.environ.get("NV_RS_GP100_4D0001_VBIOS")
        if not rom_41 or not rom_4d:
            self.skipTest("set both NV_RS_GP100_410006_VBIOS and NV_RS_GP100_4D0001_VBIOS")
        members, _ = self._build("NV_RS_GP100_410006_VBIOS",
                                 EXPECTED_410006_SHA, "86.00.41.00.06")
        report_path = self.dir / "compare-4d-with-41.json"
        proc = run("compare", "--vbios", rom_4d, "--members", members,
                   "--policy", "--report", report_path)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(report_path.read_text())
        self.assertTrue(doc["summary"]["all_exact_match"])
        self.assertEqual(doc["input"]["vbios_version"], "86.00.4D.00.01")


if __name__ == "__main__":
    unittest.main()
