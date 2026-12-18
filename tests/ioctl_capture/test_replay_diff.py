#!/usr/bin/env python3
"""Unit tests for tools/ioctl_capture/replay_diff.py and nv_ioctl_capture.c."""
from __future__ import annotations

import contextlib
import errno
import fcntl
import hashlib
import io
import json
import os
import re
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/ioctl_capture"))

import replay_diff as rd  # noqa: E402


def _rm_control_rec(cmd: int, size: int, status: int, pout: bytes, dur_ns: int = 1000) -> dict:
    # NVOS54_PARAMETERS: hClient(0), hObject(4), cmd(8), flags(12), params(16), paramsSize(24), status(28)
    top = bytearray(32)
    struct.pack_into("<IIIIQII", top, 0, 0xC1D00001, 0x20800001, cmd, 0, 0x7FFF00001000, size, status)
    return {
        "seq": 1,
        "tid": 100,
        "dur_ns": dur_ns,
        "dev": "/dev/nvidiactl",
        "request": "0xc020462a",
        "nr": "0x2a",
        "rc": 0,
        "errno": 0,
        "in": top.hex(),
        "out": top.hex(),
        "pin": (b"\x00" * len(pout)).hex(),
        "pout": pout.hex(),
    }


def _read_status_receipts(status: Path, kind: str) -> dict[tuple[str, str], str]:
    prefix = f"{status.name}.{kind}."
    receipts = {}
    for path in sorted(status.parent.glob(f"{prefix}*")):
        suffix = path.name[len(prefix):]
        parts = suffix.split(".", 1)
        if len(parts) != 2 or not parts[0].isdigit() or not re.fullmatch(r"[0-9a-f]{16}", parts[1]):
            raise AssertionError(f"invalid {kind} receipt name: {path.name}")
        key = (parts[0], parts[1])
        if key in receipts:
            raise AssertionError(f"duplicate {kind} receipt: {path.name}")
        contents = path.read_text()
        if kind == "started":
            expected = f"started pid={key[0]} instance={key[1]}\n"
        else:
            match = re.fullmatch(r"complete=([01]) pid=([0-9]+) instance=([0-9a-f]{16})\n", contents)
            if match is None or (match.group(2), match.group(3)) != key:
                raise AssertionError(f"invalid {kind} receipt contents: {path.name}")
            expected = contents
        if contents != expected:
            raise AssertionError(f"invalid {kind} receipt contents: {path.name}")
        receipts[key] = contents
    return receipts


def _probe_env() -> dict[str, str]:
    env = dict(os.environ)
    env.pop("FAKE_IOCTL_BLOCK", None)
    env.pop("FAKE_IOCTL_MARKER", None)
    return env


def _install_file(dir_fd: int, name: str, contents: bytes) -> None:
    """Install a concurrent output version inside a pinned test directory."""
    temporary = f".newer.{os.getpid()}"
    fd = os.open(
        temporary,
        os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_CLOEXEC,
        0o600,
        dir_fd=dir_fd,
    )
    try:
        os.write(fd, contents)
    finally:
        os.close(fd)
    os.replace(temporary, name, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)


class ReplayDiffTests(unittest.TestCase):
    def test_payload_diff_respects_field_masks_and_detects_real_mismatches(self) -> None:
        masks = rd.load_field_masks()
        # 0x2080014a masks bytes [0..4]; bytes [4..16] must match.
        s1 = rd.step_of(_rm_control_rec(0x2080014A, 16, 0, b"\x01\x02\x03\x04" + b"\xAA" * 12, dur_ns=2000), keep_payload=True)
        s2 = rd.step_of(_rm_control_rec(0x2080014A, 16, 0, b"\xFF\xEE\xDD\xCC" + b"\xAA" * 12, dur_ns=1500), keep_payload=True)
        issues, metrics = rd.analyze_workload("gid", [s1], [s2], masks=masks, diff_payload=True)
        self.assertEqual(issues, [])
        self.assertEqual(metrics["payload_exact_matches"], 1)
        self.assertEqual(metrics["payload_byte_match_rate_pct"], 100.0)
        self.assertEqual(metrics["latency_ns"]["stock_p50"], 2000)
        self.assertEqual(metrics["latency_ns"]["ours_p50"], 1500)

        # Now alter byte +8 (outside the mask) -> must report offset mismatch.
        s3 = rd.step_of(_rm_control_rec(0x2080014A, 16, 0, b"\xFF\xEE\xDD\xCC" + b"\xAA" * 4 + b"\xBB" + b"\xAA" * 7), keep_payload=True)
        issues2, metrics2 = rd.analyze_workload("gid", [s1], [s3], masks=masks, diff_payload=True)
        self.assertEqual(len(issues2), 1)
        self.assertEqual(issues2[0], "gid: control cmd=0x2080014a: payload mismatch")
        self.assertEqual(metrics2["payload_mismatches"][0]["first_diff"], {"offset": 8, "stock": "aa", "ours": "bb"})
        self.assertEqual(metrics2["payload_exact_matches"], 0)
        self.assertLess(metrics2["payload_byte_match_rate_pct"], 100.0)

    def test_timer_and_root_client_masks_only_hide_dynamic_bytes(self) -> None:
        masks = rd.load_field_masks()
        for kind, field, ident, size, offset, expected in (
            ("control", "cmd", 0x20800403, 8, 7, []),
            ("control", "cmd", 0x20800406, 264, 263, []),
            ("control", "cmd", 0x20800406, 264, 1, [1]),
            ("control", "cmd", 0x2080200A, 8, 0, [0]),
            ("alloc", "class", 0x41, 120, 4, []),
            ("alloc", "class", 0x41, 120, 112, []),
            ("alloc", "class", 0x41, 120, 8, [8]),
        ):
            with self.subTest(ident=hex(ident), offset=offset):
                gold = {"kind": kind, field: ident, "status": 0, "pout": "00" * size}
                ours = dict(gold, pout="00" * offset + "ff" + "00" * (size - offset - 1))
                _, _, diffs, _ = rd.compare_step_payload(gold, ours, masks)
                self.assertEqual([d["offset"] for d in diffs], expected)

    def test_payload_baseline_survives_fewer_mismatched_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            gold, ours, baseline, report = (Path(td) / name for name in ("g", "o", "b", "r"))
            gold.write_text(json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00")))
            ours.write_text(json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\xff\xff")))
            args = ["diff", str(gold), "test", str(ours), "--gold-raw", "--baseline", str(baseline), "--json-report", str(report)]
            self.assertEqual(rd.main([*args, "--update-baseline"]), 0)
            ours.write_text(json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\xff")))
            self.assertEqual(rd.main(args), 0)
            data = json.loads(report.read_text())
            self.assertEqual(data["new"], [])
            self.assertEqual(data["fixed"], [])
            self.assertEqual(data["metrics"]["payload_mismatches"][0]["differing_bytes"], 1)
            baseline.write_text(json.dumps([data["divergences"][0] + " at +0x0 (stock=0x00 ours=0xff, 2/2 bytes differ)"]))
            self.assertEqual(rd.main(args), 0)
            ours.write_text(gold.read_text())
            self.assertEqual(rd.main(args), 0)
            self.assertEqual(json.loads(report.read_text())["fixed"], data["divergences"])

    def test_update_baseline_requires_success_companion_verdict(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            gold, ours, baseline = (Path(td) / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            verdict = ours.with_suffix(".verdict")
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--require-verdict", "--baseline", str(baseline),
            ]

            self.assertEqual(rd.main([*args, "--update-baseline"]), 2)
            self.assertFalse(baseline.exists())

            verdict.write_text(
                "exit=7 records=1 capture=failed sha256=" + "0" * 64 + "\n"
            )
            self.assertEqual(rd.main([*args, "--update-baseline"]), 2)
            self.assertFalse(baseline.exists())

            digest = hashlib.sha256(ours.read_bytes()).hexdigest()
            verdict.write_text(
                f"exit=0 records=1 capture=complete sha256={digest}\n"
            )
            self.assertEqual(rd.main([*args, "--update-baseline"]), 0)
            self.assertTrue(baseline.exists())

            # A concurrent recapture cannot reuse the predecessor's verdict.
            ours.write_text(json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\xff\xff")))
            self.assertEqual(rd.main([*args, "--update-baseline"]), 2)

    def test_baseline_update_preserves_previous_file_on_replace_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            gold, ours, baseline = (Path(td) / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            with mock.patch.object(rd, "_renameat2", side_effect=OSError("no space")):
                self.assertEqual(rd.main(args), 2)
            self.assertEqual(baseline.read_text(), '["accepted"]\n')
            self.assertEqual(list(Path(td).glob(".nv-rs-json.*")), [])

    def test_oversized_verdict_count_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours = root / "g", root / "o"
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            ours.with_suffix(".verdict").write_text(
                "exit=0 records=" + ("9" * 5000) + " capture=complete sha256=" +
                hashlib.sha256(ours.read_bytes()).hexdigest() + "\n"
            )
            self.assertEqual(
                rd.main([
                    "diff", str(gold), "test", str(ours), "--gold-raw",
                    "--require-verdict",
                ]),
                2,
            )

    def test_baseline_aliases_and_shared_identity_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]

            baseline.write_text('["accepted"]\n')
            self.assertEqual(
                rd.main([*args, "--json-report", str(baseline)]), 2
            )
            self.assertEqual(baseline.read_text(), '["accepted"]\n')

            baseline.unlink()
            target = root / "target"
            target.write_text('["accepted"]\n')
            baseline.symlink_to(target)
            self.assertEqual(rd.main(args), 2)
            self.assertTrue(baseline.is_symlink())
            self.assertEqual(target.read_text(), '["accepted"]\n')

            baseline.unlink()
            os.link(target, baseline)
            self.assertEqual(rd.main(args), 2)
            self.assertEqual(target.read_text(), '["accepted"]\n')

    def test_baseline_update_preserves_existing_mode(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            baseline.chmod(0o640)
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            self.assertEqual(rd.main(args), 0)
            self.assertEqual(baseline.stat().st_mode & 0o777, 0o640)

    def test_baseline_update_preserves_exact_acl(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            acl = (
                struct.pack("<I", 2)
                + struct.pack("<HHI", 0x01, 0x06, os.geteuid())
                + struct.pack("<HHI", 0x04, 0x04, os.getegid())
                + struct.pack("<HHI", 0x10, 0x04, 0)
                + struct.pack("<HHI", 0x20, 0x00, 0)
            )
            try:
                os.setxattr(baseline, "system.posix_acl_access", acl)
            except OSError as exc:
                if exc.errno in (errno.ENOTSUP, errno.EOPNOTSUPP):
                    self.skipTest("filesystem does not support POSIX ACLs")
                raise
            original_acl = os.getxattr(baseline, "system.posix_acl_access")
            self.assertEqual(
                rd.main([
                    "diff", str(gold), "test", str(ours), "--gold-raw",
                    "--baseline", str(baseline), "--update-baseline",
                ]),
                0,
            )
            self.assertEqual(
                os.getxattr(baseline, "system.posix_acl_access"),
                original_acl,
            )

    def test_proposal_is_private_until_the_displaced_inode_is_verified(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            baseline.chmod(0o640)
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_rename = rd._renameat2
            observed_private = False

            def inspect_exchange(old_dir_fd, old_name, new_dir_fd, new_name, flags):
                nonlocal observed_private
                result = real_rename(
                    old_dir_fd, old_name, new_dir_fd, new_name, flags
                )
                if flags == rd.RENAME_EXCHANGE and not observed_private:
                    observed_private = True
                    live_fd = os.open(
                        new_name,
                        os.O_PATH | os.O_NOFOLLOW,
                        dir_fd=new_dir_fd,
                    )
                    try:
                        metadata = os.fstat(live_fd)
                        self.assertEqual(stat.S_IMODE(metadata.st_mode), 0)
                        self.assertIsNone(rd._access_acl(live_fd))
                    finally:
                        os.close(live_fd)
                return result

            with mock.patch.object(rd, "_renameat2", side_effect=inspect_exchange):
                self.assertEqual(rd.main(args), 0)
            self.assertTrue(observed_private)
            self.assertEqual(baseline.stat().st_mode & 0o777, 0o640)

    def test_finalization_failure_preserves_the_predecessor_for_recovery(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_install = rd._install_output_policy
            installs = 0

            def fail_final_install(fd, policy):
                nonlocal installs
                installs += 1
                if installs == 2:
                    raise OSError("forced finalization failure")
                return real_install(fd, policy)

            with mock.patch.object(
                rd,
                "_install_output_policy",
                side_effect=fail_final_install,
            ):
                self.assertEqual(rd.main(args), 2)
            self.assertEqual(baseline.stat().st_mode & 0o777, 0)
            recovery = list(root.glob(".nv-rs-stage.*/proposal"))
            self.assertEqual(len(recovery), 1)
            self.assertEqual(recovery[0].read_text(), '["accepted"]\n')

    def test_acl_only_change_before_exchange_is_rejected_without_restoring_the_grant(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            acl = (
                struct.pack("<I", 2)
                + struct.pack("<HHI", 0x01, 0x06, os.geteuid())
                + struct.pack("<HHI", 0x04, 0x04, os.getegid())
                + struct.pack("<HHI", 0x10, 0x04, 0)
                + struct.pack("<HHI", 0x20, 0x00, 0)
            )
            try:
                os.setxattr(baseline, "system.posix_acl_access", acl)
            except OSError as exc:
                if exc.errno in (errno.ENOTSUP, errno.EOPNOTSUPP):
                    self.skipTest("filesystem does not support POSIX ACLs")
                raise
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_rename = rd._renameat2

            def revoke_acl(old_dir_fd, old_name, new_dir_fd, new_name, flags):
                if flags == rd.RENAME_EXCHANGE:
                    live_fd = os.open(
                        new_name,
                        os.O_RDONLY | os.O_NOFOLLOW,
                        dir_fd=new_dir_fd,
                    )
                    try:
                        os.removexattr(live_fd, "system.posix_acl_access")
                    finally:
                        os.close(live_fd)
                return real_rename(
                    old_dir_fd, old_name, new_dir_fd, new_name, flags
                )

            with mock.patch.object(rd, "_renameat2", side_effect=revoke_acl):
                self.assertEqual(rd.main(args), 2)
            self.assertEqual(baseline.stat().st_mode & 0o777, 0)
            recovery = list(root.glob(".nv-rs-stage.*/proposal"))
            self.assertEqual(len(recovery), 1)
            self.assertEqual(recovery[0].read_text(), '["accepted"]\n')
            live_fd = os.open(baseline, os.O_PATH | os.O_NOFOLLOW)
            try:
                self.assertIsNone(rd._access_acl(live_fd))
            finally:
                os.close(live_fd)

    def test_pre_exchange_successor_remains_live(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_snapshot = rd._snapshot_output
            snapshot_calls = 0

            def install_successor_before_check(dir_fd, name, **kwargs):
                nonlocal snapshot_calls
                snapshot_calls += 1
                if snapshot_calls == 2:
                    _install_file(dir_fd, name, b"successor\n")
                return real_snapshot(dir_fd, name, **kwargs)

            with mock.patch.object(
                rd,
                "_snapshot_output",
                side_effect=install_successor_before_check,
            ):
                with mock.patch.object(
                    rd,
                    "_renameat2",
                    side_effect=AssertionError("rename must not run"),
                ):
                    self.assertEqual(rd.main(args), 2)
            self.assertEqual(baseline.read_text(), "successor\n")
            self.assertEqual(list(root.glob(".nv-rs-stage.*")), [])

    def test_baseline_update_preserves_owner_group_and_mode(self) -> None:
        alternate_groups = [gid for gid in os.getgroups() if gid != os.getegid()]
        if not alternate_groups:
            self.skipTest("no supplementary group available")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            os.chown(baseline, os.geteuid(), alternate_groups[0])
            baseline.chmod(0o640)
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            self.assertEqual(rd.main(args), 0)
            metadata = baseline.stat()
            self.assertEqual(metadata.st_uid, os.geteuid())
            self.assertEqual(metadata.st_gid, alternate_groups[0])
            self.assertEqual(metadata.st_mode & 0o777, 0o640)

    def test_baseline_publication_rejects_a_concurrent_successor(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_rename = rd._renameat2
            exchanges = 0

            def install_successor(old_dir_fd, old_name, new_dir_fd, new_name, flags):
                nonlocal exchanges
                if flags == rd.RENAME_EXCHANGE and exchanges == 0:
                    exchanges += 1
                    os.unlink(new_name, dir_fd=new_dir_fd)
                    fd = os.open(
                        new_name,
                        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC,
                        0o600,
                        dir_fd=new_dir_fd,
                    )
                    try:
                        os.write(fd, b"successor\n")
                    finally:
                        os.close(fd)
                return real_rename(
                    old_dir_fd, old_name, new_dir_fd, new_name, flags
                )

            with mock.patch.object(rd, "_renameat2", side_effect=install_successor):
                self.assertEqual(rd.main(args), 2)
            self.assertEqual(baseline.stat().st_mode & 0o777, 0)
            recovery = list(root.glob(".nv-rs-stage.*/proposal"))
            self.assertEqual(len(recovery), 1)
            self.assertEqual(recovery[0].read_text(), "successor\n")
            self.assertEqual(list(root.glob(".nv-rs-json.*")), [])

    def test_baseline_rollback_preserves_a_newer_concurrent_version(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_rename = rd._renameat2
            exchanges = 0

            def race_newer_version(old_dir_fd, old_name, new_dir_fd, new_name, flags):
                nonlocal exchanges
                if flags == rd.RENAME_EXCHANGE and exchanges == 0:
                    exchanges += 1
                    _install_file(new_dir_fd, new_name, b"successor\n")
                    result = real_rename(
                        old_dir_fd, old_name, new_dir_fd, new_name, flags
                    )
                    _install_file(new_dir_fd, new_name, b"newer\n")
                    return result
                return real_rename(
                    old_dir_fd, old_name, new_dir_fd, new_name, flags
                )

            with mock.patch.object(rd, "_renameat2", side_effect=race_newer_version):
                self.assertEqual(rd.main(args), 2)
            self.assertEqual(exchanges, 1)
            self.assertEqual(baseline.read_text(), "newer\n")
            recovery = list(root.glob(".nv-rs-stage.*/proposal"))
            self.assertEqual(len(recovery), 1)
            self.assertEqual(recovery[0].read_text(), "successor\n")

    def test_rollback_failure_reports_the_retained_recovery_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            real_rename = rd._renameat2
            exchanges = 0

            def fail_final_rollback(old_dir_fd, old_name, new_dir_fd, new_name, flags):
                nonlocal exchanges
                if flags == rd.RENAME_EXCHANGE:
                    exchanges += 1
                    if exchanges == 3:
                        raise OSError("forced rollback failure")
                    if exchanges == 1:
                        _install_file(new_dir_fd, new_name, b"successor\n")
                result = real_rename(
                    old_dir_fd, old_name, new_dir_fd, new_name, flags
                )
                if flags == rd.RENAME_EXCHANGE and exchanges == 1:
                    _install_file(new_dir_fd, new_name, b"newer\n")
                return result

            stderr = io.StringIO()
            with mock.patch.object(rd, "_renameat2", side_effect=fail_final_rollback):
                with contextlib.redirect_stderr(stderr):
                    self.assertEqual(rd.main(args), 2)
            message = stderr.getvalue()
            self.assertIn("displaced baseline retained at ", message)
            recovery = list(root.glob(".nv-rs-stage.*/proposal"))
            self.assertEqual(len(recovery), 1)
            self.assertIn(str(recovery[0].resolve()), message)

    def test_baseline_report_does_not_claim_an_unverified_location(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--update-baseline",
            ]
            stdout = io.StringIO()
            with mock.patch.object(
                rd,
                "atomic_write_json_outputs",
                return_value={str(baseline): None},
            ):
                with contextlib.redirect_stdout(stdout):
                    self.assertEqual(rd.main(args), 0)
            message = stdout.getvalue()
            self.assertIn("baseline written (location could not be verified)", message)
            self.assertNotIn(str(baseline), message)

    def test_directory_reader_lock_does_not_veto_publication(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            output = root / "output.json"
            directory_fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
            try:
                fcntl.flock(directory_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.assertEqual(
                    rd.atomic_write_json(output, {"ok": True}),
                    {output: str(output)},
                )
            finally:
                fcntl.flock(directory_fd, fcntl.LOCK_UN)
                os.close(directory_fd)
            self.assertEqual(json.loads(output.read_text()), {"ok": True})

    def test_report_aliases_are_rejected_before_publication(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline, report = (
                root / name for name in ("g", "o", "b", "r")
            )
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            args = [
                "diff", str(gold), "test", str(ours), "--gold-raw",
                "--baseline", str(baseline), "--json-report", str(report),
            ]

            report.symlink_to(baseline)
            self.assertEqual(rd.main(args), 2)
            self.assertTrue(report.is_symlink())
            self.assertEqual(baseline.read_text(), '["accepted"]\n')

            report.unlink()
            os.link(baseline, report)
            self.assertEqual(rd.main(args), 2)
            self.assertEqual(baseline.read_text(), '["accepted"]\n')
            self.assertEqual(report.stat().st_ino, baseline.stat().st_ino)

    def test_long_baseline_name_uses_a_bounded_temporary_name(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours = root / "g", root / "o"
            baseline = root / ("b" * 240)
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            self.assertEqual(
                rd.main([
                    "diff", str(gold), "test", str(ours), "--gold-raw",
                    "--baseline", str(baseline), "--update-baseline",
                ]),
                0,
            )
            self.assertTrue(baseline.is_file())
            self.assertEqual(list(root.glob(".nv-rs-json.*")), [])

    def test_group_writable_baseline_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            gold, ours, baseline = (root / name for name in ("g", "o", "b"))
            record = json.dumps(_rm_control_rec(0x20800102, 2, 0, b"\x00\x00"))
            gold.write_text(record)
            ours.write_text(record)
            baseline.write_text('["accepted"]\n')
            baseline.chmod(0o660)
            self.assertEqual(
                rd.main([
                    "diff", str(gold), "test", str(ours), "--gold-raw",
                    "--baseline", str(baseline), "--update-baseline",
                ]),
                2,
            )
            self.assertEqual(baseline.read_text(), '["accepted"]\n')

    def test_named_acl_writer_detection_is_fail_closed(self) -> None:
        header = struct.pack("<I", 2)
        user = struct.pack("<HHI", 0x02, 0x02, 1001)
        mask_write = struct.pack("<HHI", 0x10, 0x07, 0)
        mask_read = struct.pack("<HHI", 0x10, 0x04, 0)
        self.assertTrue(rd._acl_has_named_writer(header + user + mask_write))
        self.assertFalse(rd._acl_has_named_writer(header + user + mask_read))

    def test_status_and_not_supported_metrics(self) -> None:
        s1 = rd.step_of(_rm_control_rec(0x20800102, 588, 0, b"\x00" * 16), keep_payload=True)
        s2 = rd.step_of(_rm_control_rec(0x20800102, 588, 0x56, b"\x00" * 16), keep_payload=True)
        issues, metrics = rd.analyze_workload("info", [s1], [s2], diff_payload=True)
        self.assertEqual(len(issues), 1)
        self.assertEqual(metrics["status_match_rate_pct"], 0.0)
        self.assertEqual(metrics["not_supported_fallbacks"], 1)

    def test_existing_golden_format_stays_compatible(self) -> None:
        golden_path = ROOT / "captures/golden/stock-620.73.04.json"
        golden = json.loads(golden_path.read_text())["workloads"]
        self.assertIn("nvidia-smi-L", golden)
        issues, metrics = rd.analyze_workload("nvidia-smi-L", golden["nvidia-smi-L"], golden["nvidia-smi-L"])
        self.assertEqual(issues, [])
        self.assertEqual(metrics["status_match_rate_pct"], 100.0)

    def test_unequal_and_missing_pout_and_util_v2_slots(self) -> None:
        # Prefix candidate pout must not count as an exact match.
        g = rd.step_of(_rm_control_rec(0x20800102, 4, 0, b"\x01\x02\x03\x04"), keep_payload=True)
        c_short = rd.step_of(_rm_control_rec(0x20800102, 4, 0, b"\x01\x02"), keep_payload=True)
        issues, metrics = rd.analyze_workload("short", [g], [c_short], diff_payload=True)
        self.assertEqual(len(issues), 1)
        self.assertEqual(metrics["payload_exact_matches"], 0)

        # Missing candidate pout must be reported and counted in payload_checked_steps.
        c_missing = rd.step_of(_rm_control_rec(0x20800102, 4, 0, b""), keep_payload=True)
        c_missing.pop("pout", None)
        issues_m, metrics_m = rd.analyze_workload("missing", [g, g], [g, c_missing], diff_payload=True)
        self.assertEqual(len(issues_m), 1)
        self.assertEqual(metrics_m["payload_checked_steps"], 2)
        self.assertEqual(metrics_m["payload_exact_matches"], 1)
        self.assertEqual(metrics_m["payload_step_match_rate_pct"], 50.0)

        # 0x2080a097 slot 4: percentage at +72..+76 is volatile, domain ID at +68..+72 is strict.
        masks = rd.load_field_masks(ROOT / "tools/ioctl_capture/field_masks.json")
        buf1 = bytearray(520)
        buf2 = bytearray(520)
        buf1[72] = 10
        buf2[72] = 90
        s1 = rd.step_of(_rm_control_rec(0x2080a097, 520, 0, bytes(buf1)), keep_payload=True)
        s2 = rd.step_of(_rm_control_rec(0x2080a097, 520, 0, bytes(buf2)), keep_payload=True)
        issues_u, metrics_u = rd.analyze_workload("util", [s1], [s2], masks=masks, diff_payload=True)
        self.assertEqual(issues_u, [])
        self.assertEqual(metrics_u["volatile_payload_steps"], 1)
        buf2[68] = 1
        s3 = rd.step_of(_rm_control_rec(0x2080a097, 520, 0, bytes(buf2)), keep_payload=True)
        issues_u2, _ = rd.analyze_workload("util_id", [s1], [s3], masks=masks, diff_payload=True)
        self.assertEqual(len(issues_u2), 1)
        with self.assertRaises(FileNotFoundError):
            rd.load_field_masks("/nonexistent/field_masks.json")
        with self.assertRaises(FileNotFoundError):
            rd.load_field_masks("")

    def test_nv_ioctl_capture_registers_forked_writers(self) -> None:
        fake_source = r'''
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int ioctl(int fd, unsigned long request, ...) {
    va_list arguments;
    va_start(arguments, request);
    void *argument = va_arg(arguments, void *);
    va_end(arguments);
    static int nested;
    if (getenv("FAKE_IOCTL_NESTED") && !nested) {
        static int (*shim_ioctl)(int, unsigned long, ...);
        if (!shim_ioctl) shim_ioctl = dlsym(RTLD_DEFAULT, "ioctl");
        if (!shim_ioctl) return 125;
        nested = 1;
        (void)shim_ioctl(fd, request, argument);
        nested = 0;
    }
    if (getenv("FAKE_IOCTL_BLOCK")) {
        const char *marker = getenv("FAKE_IOCTL_MARKER");
        if (marker) {
            int marker_fd = open(marker, O_WRONLY | O_CREAT | O_TRUNC, 0600);
            if (marker_fd >= 0) {
                ssize_t ignored = write(marker_fd, "entered\n", 7);
                (void)ignored;
                close(marker_fd);
            }
        }
        for (;;) {
            int paused = pause();
            (void)paused;
        }
    }
    errno = 42;
    return 123;
}

ssize_t readlink(const char *path, char *buffer, size_t size) {
    static ssize_t (*real_readlink)(const char *, char *, size_t);
    if (!real_readlink) real_readlink = dlsym(RTLD_NEXT, "readlink");
    const char *fake_fd = getenv("FAKE_NVIDIA_FD");
    char expected[64];
    if (fake_fd) {
        snprintf(expected, sizeof expected, "/proc/self/fd/%s", fake_fd);
        if (strcmp(path, expected) == 0) {
            const char *target = "/dev/nvidia-test";
            size_t length = strlen(target);
            if (length >= size) length = size - 1;
            memcpy(buffer, target, length);
            buffer[length] = 0;
            return (ssize_t)length;
        }
    }
    return real_readlink(path, buffer, size);
}
'''
        probe_source = r'''
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void *capture_in_thread(void *argument) {
    int fd = *(int *)argument;
    if (ioctl(fd, 0UL, (void *)NULL) < 0) { }
    return NULL;
}

int main(int argc, char **argv) {
    int fd = open("/dev/null", O_RDONLY);
    if (fd < 0) return 2;
    char fd_text[16];
    snprintf(fd_text, sizeof fd_text, "%d", fd);
    if (setenv("FAKE_NVIDIA_FD", fd_text, 1) != 0) return 2;
    if (argc < 2) return 2;
    if (strcmp(argv[1], "nofile") == 0) {
        struct rlimit limit = {0, 0};
        if (setrlimit(RLIMIT_NOFILE, &limit) != 0) return 2;
        errno = 0;
        int result = ioctl(fd, 0UL, (void *)NULL);
        if (result != 123 || errno != 42) return 3;
        return 0;
    }
    if (strcmp(argv[1], "cancel") == 0) {
        pthread_t thread;
        int *thread_fd = malloc(sizeof *thread_fd);
        if (!thread_fd) return 2;
        *thread_fd = fd;
        if (pthread_create(&thread, NULL, capture_in_thread, thread_fd) != 0) return 2;
        const char *marker = getenv("FAKE_IOCTL_MARKER");
        int waited = 0;
        while (marker && access(marker, F_OK) != 0 && waited < 200) {
            struct timespec delay = {0, 10000000};
            nanosleep(&delay, NULL);
            waited++;
        }
        if (marker && access(marker, F_OK) != 0) return 4;
        pthread_cancel(thread);
        void *thread_status = NULL;
        pthread_join(thread, &thread_status);
        free(thread_fd);
        if (thread_status != PTHREAD_CANCELED) return 5;
        return 0;
    }
    if (strcmp(argv[1], "fsize") == 0) {
        struct rlimit limit = {0, 0};
        if (setrlimit(RLIMIT_FSIZE, &limit) != 0) return 2;
        (void)ioctl(fd, 0UL, (void *)NULL);
        return 0;
    }
    if (strcmp(argv[1], "afterexecfinal") == 0) {
        return 0;
    }
    if (ioctl(fd, 0UL, (void *)NULL) < 0) { }
    if (strcmp(argv[1], "stderr") == 0) {
        pid_t stderr_child = fork();
        if (stderr_child < 0) return 2;
        if (stderr_child == 0) {
            const char *redirect_path = getenv("STDERR_REDIRECT");
            if (!redirect_path) _exit(5);
            int redirect_fd = open(redirect_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
            if (redirect_fd < 0 || dup2(redirect_fd, STDERR_FILENO) < 0) _exit(3);
            if (redirect_fd != STDERR_FILENO) close(redirect_fd);
            (void)ioctl(fd, 0UL, (void *)NULL);
            const char message[] = "child-stderr-open\n";
            if (write(STDERR_FILENO, message, sizeof(message) - 1) < 0) _exit(4);
            _exit(0);
        }
        int stderr_status = 0;
        if (waitpid(stderr_child, &stderr_status, 0) < 0) return 2;
        if (!WIFEXITED(stderr_status) || WEXITSTATUS(stderr_status) != 0) return 4;
        return 0;
    }
    if (strcmp(argv[1], "exec") == 0) {
        execl(argv[0], argv[0], "afterexec", (char *)NULL);
        return 4;
    }
    if (strcmp(argv[1], "execfinal") == 0) {
        execl(argv[0], argv[0], "afterexecfinal", (char *)NULL);
        return 4;
    }
    if (strcmp(argv[1], "afterexec") == 0) {
        return 0;
    }
    pid_t child = fork();
    if (child < 0) return 2;
    if (child == 0) {
        if (strcmp(argv[1], "unset") == 0) unsetenv("NV_CAPTURE_OUT");
        if (strcmp(argv[1], "chdir") == 0 && chdir("/") != 0) _exit(5);
        if (ioctl(fd, 0UL, (void *)NULL) < 0) { }
        if (strcmp(argv[1], "_exit") == 0 || strcmp(argv[1], "unset") == 0) _exit(0);
        return 0;
    }
    int status = 0;
    if (waitpid(child, &status, 0) < 0) return 2;
    return 0;
}
'''
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake_so = root / "fake_nvidia.so"
            shim_so = root / "nv_ioctl_capture.so"
            probe = root / "probe"
            fake_c = root / "fake_nvidia.c"
            probe_c = root / "probe.c"
            fake_c.write_text(fake_source)
            probe_c.write_text(probe_source)
            for command in (
                [
                    "gcc", "-shared", "-fPIC", "-O1", "-Wall", "-Wextra", "-Werror",
                    "-o", str(fake_so), str(fake_c), "-ldl",
                ],
                [
                    "gcc", "-shared", "-fPIC", "-O1", "-pthread", "-Wall", "-Wextra",
                    "-Werror", "-o", str(shim_so),
                    str(ROOT / "tools/ioctl_capture/nv_ioctl_capture.c"), "-ldl",
                ],
                [
                    "gcc", "-O1", "-pthread", "-Wall", "-Wextra", "-Werror", "-o", str(probe),
                    str(probe_c),
                ],
            ):
                result = subprocess.run(command, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)

            for child_mode, expect_done in (
                ("exit", True),
                ("_exit", False),
                ("unset", False),
            ):
                with self.subTest(child_mode=child_mode):
                    transcript = root / f"transcript-{child_mode}.jsonl"
                    status = root / f"status-{child_mode}"
                    failure = root / f"failure-{child_mode}"
                    forks = root / f"forks-{child_mode}"
                    with failure.open("w+") as failure_file, forks.open("w+") as fork_file:
                        env = _probe_env()
                        env.update({
                            "LD_PRELOAD": f"{shim_so}:{fake_so}",
                            "NV_CAPTURE_OUT": str(transcript),
                            "NV_CAPTURE_STATUS": str(status),
                            "NV_CAPTURE_FAILURE_FD": str(failure_file.fileno()),
                            "NV_CAPTURE_FORK_FD": str(fork_file.fileno()),
                        })
                        result = subprocess.run(
                            [str(probe), child_mode],
                            env=env,
                            pass_fds=(failure_file.fileno(), fork_file.fileno()),
                            capture_output=True,
                            text=True,
                            timeout=5,
                        )
                        self.assertEqual(result.returncode, 0, result.stderr)
                        failure_file.seek(0)
                        fork_file.seek(0)
                        self.assertEqual(failure_file.read(), "")
                        fork_records = [
                            record for record in fork_file.read().splitlines()
                            if record.startswith("fork pid=")
                        ]
                    self.assertEqual(len(fork_records), 1)
                    child_pid = int(fork_records[0].split("=", 1)[1])
                    started = _read_status_receipts(status, "started")
                    done = _read_status_receipts(status, "done")
                    self.assertEqual(len(started), 2)
                    child_keys = [key for key in started if key[0] == str(child_pid)]
                    self.assertEqual(len(child_keys), 1)
                    child_key = child_keys[0]
                    for key in started:
                        if key == child_key and not expect_done:
                            self.assertNotIn(key, done)
                            continue
                        self.assertIn(key, done)
                        self.assertEqual(
                            done[key],
                            f"complete=1 pid={key[0]} instance={key[1]}\n",
                        )
                    self.assertEqual(len(transcript.read_text().splitlines()), 2)

            transcript = root / "exec-transcript.jsonl"
            status = root / "exec-status"
            failure = root / "exec-failure"
            forks = root / "exec-forks"
            with failure.open("w+") as failure_file, forks.open("w+") as fork_file:
                env = _probe_env()
                env.update({
                    "LD_PRELOAD": f"{shim_so}:{fake_so}",
                    "NV_CAPTURE_OUT": str(transcript),
                    "NV_CAPTURE_STATUS": str(status),
                    "NV_CAPTURE_FAILURE_FD": str(failure_file.fileno()),
                    "NV_CAPTURE_FORK_FD": str(fork_file.fileno()),
                })
                result = subprocess.run(
                    [str(probe), "exec"],
                    env=env,
                    pass_fds=(failure_file.fileno(), fork_file.fileno()),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                failure_file.seek(0)
                fork_file.seek(0)
                self.assertEqual(failure_file.read(), "")
                self.assertEqual(fork_file.read(), "")
            started = _read_status_receipts(status, "started")
            done = _read_status_receipts(status, "done")
            self.assertEqual(len(started), 2)
            self.assertEqual(set(started), set(done))
            for key, contents in done.items():
                self.assertEqual(
                    contents,
                    f"complete=1 pid={key[0]} instance={key[1]}\n",
                )
            self.assertEqual(len({key[1] for key in started}), 2)
            self.assertEqual(len(transcript.read_text().splitlines()), 2)

            transcript = root / "execfinal-transcript.jsonl"
            status = root / "execfinal-status"
            failure = root / "execfinal-failure"
            forks = root / "execfinal-forks"
            with failure.open("w+") as failure_file, forks.open("w+") as fork_file:
                env = _probe_env()
                env.update({
                    "LD_PRELOAD": f"{shim_so}:{fake_so}",
                    "NV_CAPTURE_OUT": str(transcript),
                    "NV_CAPTURE_STATUS": str(status),
                    "NV_CAPTURE_FAILURE_FD": str(failure_file.fileno()),
                    "NV_CAPTURE_FORK_FD": str(fork_file.fileno()),
                })
                result = subprocess.run(
                    [str(probe), "execfinal"],
                    env=env,
                    pass_fds=(failure_file.fileno(), fork_file.fileno()),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                failure_file.seek(0)
                fork_file.seek(0)
                self.assertEqual(failure_file.read(), "")
                self.assertEqual(fork_file.read(), "")
            started = _read_status_receipts(status, "started")
            done = _read_status_receipts(status, "done")
            self.assertEqual(len(started), 1)
            self.assertEqual(set(started), set(done))
            key = next(iter(started))
            self.assertEqual(
                done[key],
                f"complete=1 pid={key[0]} instance={key[1]}\n",
            )
            self.assertEqual(len(transcript.read_text().splitlines()), 1)

            standalone_transcript = root / "standalone-transcript.jsonl"
            env = _probe_env()
            env.update({
                "LD_PRELOAD": f"{shim_so}:{fake_so}",
                "NV_CAPTURE_OUT": str(standalone_transcript),
            })
            env.pop("NV_CAPTURE_STATUS", None)
            env.pop("NV_CAPTURE_FAILURE_FD", None)
            env.pop("NV_CAPTURE_FORK_FD", None)
            result = subprocess.run(
                [str(probe), "afterexec"],
                env=env,
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(len(standalone_transcript.read_text().splitlines()), 1)

            nested_transcript = root / "nested-transcript.jsonl"
            nested_status = root / "nested-status"
            nested_failure = root / "nested-failure"
            nested_forks = root / "nested-forks"
            with nested_failure.open("w+") as failure_file, nested_forks.open("w+") as fork_file:
                env = _probe_env()
                env.update({
                    "LD_PRELOAD": f"{shim_so}:{fake_so}",
                    "FAKE_IOCTL_NESTED": "1",
                    "NV_CAPTURE_OUT": str(nested_transcript),
                    "NV_CAPTURE_STATUS": str(nested_status),
                    "NV_CAPTURE_FAILURE_FD": str(failure_file.fileno()),
                    "NV_CAPTURE_FORK_FD": str(fork_file.fileno()),
                })
                result = subprocess.run(
                    [str(probe), "afterexec"],
                    env=env,
                    pass_fds=(failure_file.fileno(), fork_file.fileno()),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                failure_file.seek(0)
                fork_file.seek(0)
                self.assertEqual(failure_file.read(), "")
                self.assertEqual(fork_file.read(), "")
            self.assertEqual(len(nested_transcript.read_text().splitlines()), 2)
            nested_done = list(root.glob(f"{nested_status.name}.done.*"))
            self.assertEqual(len(nested_done), 1)
            self.assertIn("complete=1", nested_done[0].read_text())
            self.assertEqual(list(root.glob(".outstanding.*")), [])

            relative_env = _probe_env()
            relative_env.update({
                "LD_PRELOAD": f"{shim_so}:{fake_so}",
                "NV_CAPTURE_OUT": "relative-transcript.jsonl",
            })
            relative_env.pop("NV_CAPTURE_STATUS", None)
            relative_env.pop("NV_CAPTURE_FAILURE_FD", None)
            relative_env.pop("NV_CAPTURE_FORK_FD", None)
            result = subprocess.run(
                [str(probe), "chdir"],
                cwd=root,
                env=relative_env,
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                len((root / "relative-transcript.jsonl").read_text().splitlines()),
                2,
            )

            stderr_redirect = root / "redirected.stderr"
            stderr_env = _probe_env()
            stderr_env.update({
                "LD_PRELOAD": f"{shim_so}:{fake_so}",
                "STDERR_REDIRECT": str(stderr_redirect),
            })
            stderr_env.pop("NV_CAPTURE_OUT", None)
            stderr_env.pop("NV_CAPTURE_STATUS", None)
            stderr_env.pop("NV_CAPTURE_FAILURE_FD", None)
            stderr_env.pop("NV_CAPTURE_FORK_FD", None)
            result = subprocess.run(
                [str(probe), "stderr"],
                env=stderr_env,
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                len([
                    line for line in result.stderr.splitlines()
                    if line.startswith("{")
                ]),
                2,
            )
            self.assertEqual(
                stderr_redirect.read_text(),
                "child-stderr-open\n",
            )

            fsize_env = _probe_env()
            fsize_env.update({
                "LD_PRELOAD": f"{shim_so}:{fake_so}",
                "NV_CAPTURE_OUT": str(root / "fsize-transcript.jsonl"),
            })
            fsize_env.pop("NV_CAPTURE_STATUS", None)
            fsize_env.pop("NV_CAPTURE_FAILURE_FD", None)
            fsize_env.pop("NV_CAPTURE_FORK_FD", None)
            result = subprocess.run(
                [str(probe), "fsize"],
                env=fsize_env,
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, -signal.SIGXFSZ, result.stderr)

            transcript = root / "cancel-transcript.jsonl"
            cancel_marker = root / "cancel-entered"
            status = root / "cancel-status"
            failure = root / "cancel-failure"
            forks = root / "cancel-forks"
            with failure.open("w+") as failure_file, forks.open("w+") as fork_file:
                env = _probe_env()
                env.update({
                    "LD_PRELOAD": f"{shim_so}:{fake_so}",
                    "FAKE_IOCTL_BLOCK": "1",
                    "FAKE_IOCTL_MARKER": str(cancel_marker),
                    "NV_CAPTURE_OUT": str(transcript),
                    "NV_CAPTURE_STATUS": str(status),
                    "NV_CAPTURE_FAILURE_FD": str(failure_file.fileno()),
                    "NV_CAPTURE_FORK_FD": str(fork_file.fileno()),
                })
                result = subprocess.run(
                    [str(probe), "cancel"],
                    env=env,
                    pass_fds=(failure_file.fileno(), fork_file.fileno()),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                failure_file.seek(0)
                fork_file.seek(0)
                failure_records = failure_file.read()
                self.assertEqual(fork_file.read(), "")
            self.assertIn("phase=outstanding-ioctls", failure_records)
            started = _read_status_receipts(status, "started")
            done = _read_status_receipts(status, "done")
            self.assertEqual(len(started), 1)
            self.assertEqual(set(started), set(done))
            key = next(iter(started))
            self.assertEqual(
                done[key],
                f"complete=0 pid={key[0]} instance={key[1]}\n",
            )
            self.assertTrue(list(root.glob(".outstanding.*")))

            transcript = root / "nofile-transcript.jsonl"
            status = root / "nofile-status"
            failure = root / "nofile-failure"
            forks = root / "nofile-forks"
            with failure.open("w+") as failure_file, forks.open("w+") as fork_file:
                env = _probe_env()
                env.update({
                    "LD_PRELOAD": f"{shim_so}:{fake_so}",
                    "FAKE_NVIDIA_FD": "42",
                    "NV_CAPTURE_OUT": str(transcript),
                    "NV_CAPTURE_STATUS": str(status),
                    "NV_CAPTURE_FAILURE_FD": str(failure_file.fileno()),
                    "NV_CAPTURE_FORK_FD": str(fork_file.fileno()),
                })
                result = subprocess.run(
                    [str(probe), "nofile"],
                    env=env,
                    pass_fds=(failure_file.fileno(), fork_file.fileno()),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                failure_file.seek(0)
                fork_file.seek(0)
                failure_records = failure_file.read().splitlines()
                self.assertEqual(fork_file.read(), "")
            self.assertIn("phase=writer-registration", "\n".join(failure_records))
            self.assertIn("phase=transcript-open", "\n".join(failure_records))
            self.assertIn("phase=writer-completion", "\n".join(failure_records))
            self.assertEqual(list(root.glob(f"{status.name}.*")), [])

    def test_nv_ioctl_capture_c_compiles_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            so = Path(td) / "nv_ioctl_capture.so"
            res = subprocess.run(
                [
                    "gcc", "-shared", "-fPIC", "-O1", "-pthread",
                    "-Wall", "-Wextra", "-Werror",
                    "-o", str(so),
                    str(ROOT / "tools/ioctl_capture/nv_ioctl_capture.c"),
                    "-ldl",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.returncode, 0, f"gcc failed: {res.stderr}")


if __name__ == "__main__":
    unittest.main()
