#!/usr/bin/env python3
"""Offline unit and C-build tests for tools/ioctl_capture/{nv_ioctl_capture.c,replay_diff.py}."""

from __future__ import annotations

import io
import json
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "ioctl_capture"))

import replay_diff  # noqa: E402


def _make_rm_control_record(dev: str, cmd: int, size: int, status: int) -> dict:
    # NVOS54_PARAMETERS: hClient(0), hObject(4), cmd(8), flags(12), params(16..24), paramsSize(24), status(28)
    buf = struct.pack("<IIIIQII", 1, 2, cmd, 0, 0, size, status)
    req = (3 << 30) | (len(buf) << 16) | (0x46 << 8) | 0x2A
    return {
        "seq": 0,
        "tid": 1,
        "dev": dev,
        "request": hex(req),
        "nr": "0x2a",
        "rc": 0,
        "errno": 0,
        "in": buf.hex(),
        "out": buf.hex(),
    }


def _make_rm_alloc_48_record(dev: str, cls: int, size: int, status: int) -> dict:
    # NVOS64_PARAMETERS (48 bytes): hRoot, hParent, hNew, hClass, pAllocParms, pRights, paramsSize, flags, status, pad
    buf = struct.pack("<IIIIQQIIII", 1, 2, 3, cls, 0, 0, size, 0, status, 0)
    req = (3 << 30) | (len(buf) << 16) | (0x46 << 8) | 0x2B
    return {
        "seq": 1,
        "tid": 1,
        "dev": dev,
        "request": hex(req),
        "nr": "0x2b",
        "rc": 0,
        "errno": 0,
        "in": buf.hex(),
        "out": buf.hex(),
    }


class IoctlCaptureTests(unittest.TestCase):
    def test_multi_gpu_node_kind_and_step_decoding(self) -> None:
        self.assertEqual(replay_diff.node_kind("/dev/nvidiactl"), "ctl")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia0"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia7"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-rs-rmapi-gpu3"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-uvm"), "uvm")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-rs-uvm"), "uvm")

        ctrl = replay_diff.step_of(_make_rm_control_record("/dev/nvidia3", 0x20800101, 16, 0))
        self.assertEqual(ctrl, {"kind": "control", "cmd": 0x20800101, "size": 16, "status": 0})

        alloc = replay_diff.step_of(_make_rm_alloc_48_record("/dev/nvidia-rs-rmapi-gpu5", 0x40, 128, 0))
        self.assertEqual(alloc, {"kind": "alloc", "class": 0x40, "size": 128, "status": 0})

    def test_cli_golden_diff_and_error_guards(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            raw = root / "sample.jsonl"
            recs = [
                _make_rm_control_record("/dev/nvidia1", 0x20800101, 16, 0),
                _make_rm_alloc_48_record("/dev/nvidia1", 0x40, 128, 0),
            ]
            raw.write_text("\n".join(json.dumps(r) for r in recs) + "\n")
            golden = root / "golden.json"
            baseline = root / "baseline.json"

            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(["golden", str(raw), "-o", str(golden)])
            self.assertEqual(rc, 0)

            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(["diff", str(golden), "sample", str(raw)])
            self.assertEqual(rc, 0)

            # --update-baseline without --baseline fails cleanly with exit 2.
            err = io.StringIO()
            with redirect_stderr(err):
                rc = replay_diff.main(["diff", str(golden), "sample", str(raw), "--update-baseline"])
            self.assertEqual(rc, 2)
            self.assertIn("--baseline", err.getvalue())

            # Unknown workload fails cleanly with exit 1 instead of KeyError.
            err = io.StringIO()
            with redirect_stderr(err):
                rc = replay_diff.main(["diff", str(golden), "missing", str(raw)])
            self.assertEqual(rc, 1)
            self.assertIn("not found", err.getvalue())

            # Baseline write/read round-trip.
            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(
                    ["diff", str(golden), "sample", str(raw), "--baseline", str(baseline), "--update-baseline"]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(baseline.read_text()), [])

    def test_shim_compiles_cleanly_and_preserves_errno_on_non_nvidia_fd(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            so_path = root / "nv_ioctl_capture.so"
            next_so = root / "next_ioctl.so"
            next_c = root / "next_ioctl.c"
            probe_c = root / "probe.c"
            probe_bin = root / "probe"

            subprocess.run(
                [
                    "gcc",
                    "-shared",
                    "-fPIC",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-o",
                    str(so_path),
                    str(ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"),
                    "-ldl",
                    "-pthread",
                ],
                check=True,
            )

            # Second LD_PRELOAD shim standing in for libc ioctl(): verifies incoming errno
            # was restored after readlink("/proc/self/fd/-1") failed with ENOENT, and returns
            # 0 without modifying errno so a missing restore after real_ioctl() would fail too.
            next_c.write_text(
                """
#include <errno.h>
#include <stdio.h>

int ioctl(int fd, unsigned long req, ...) {
    (void)fd;
    if (req == 0x1234UL) {
        if (errno != EACCES) {
            fprintf(stderr, "incoming errno clobbered before real_ioctl: got %d expected %d\\n", errno, EACCES);
            errno = EIO;
            return -1;
        }
        return 0;
    }
    errno = ENOTTY;
    return -1;
}
"""
            )
            subprocess.run(
                ["gcc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", "-o", str(next_so), str(next_c)],
                check=True,
            )

            probe_c.write_text(
                """
#include <errno.h>
#include <stdio.h>
#include <sys/ioctl.h>

int main(void) {
    errno = EACCES;
    int rc = ioctl(-1, 0x1234UL, (void *)0);
    if (rc != 0 || errno != EACCES) {
        fprintf(stderr, "sentinel errno not preserved: rc=%d errno=%d\\n", rc, errno);
        return 1;
    }
    errno = 0;
    rc = ioctl(-1, 0x5678UL, (void *)0);
    if (rc != -1 || errno != ENOTTY) {
        fprintf(stderr, "real_ioctl errno not preserved: rc=%d errno=%d\\n", rc, errno);
        return 2;
    }
    return 0;
}
"""
            )
            subprocess.run(["gcc", "-O2", "-o", str(probe_bin), str(probe_c)], check=True)
            env = dict(
                os.environ,
                LD_PRELOAD=f"{so_path}:{next_so}",
                NV_CAPTURE_OUT=str(root / "out.jsonl"),
            )
            subprocess.run([str(probe_bin)], env=env, check=True)
            self.assertFalse((root / "out.jsonl").exists())

    def test_large_capture_records_stay_whole_across_processes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            shim = root / "capture.so"
            fake = root / "fake.so"
            trace = root / "capture.jsonl"
            fake_c = root / "fake.c"
            probe_c = root / "probe.c"
            probe = root / "probe"
            fake_c.write_text(r"""
#define _GNU_SOURCE
#include <string.h>
#include <sys/uio.h>
#include <unistd.h>

ssize_t readlink(const char *name, char *out, size_t size)
{
    static const char path[] = "/dev/nvidia-fixture";
    if (strncmp(name, "/proc/self/fd/", 14) || size < sizeof(path) - 1)
        return -1;
    memcpy(out, path, sizeof(path) - 1);
    return sizeof(path) - 1;
}

ssize_t process_vm_readv(pid_t pid, const struct iovec *local, unsigned long nlocal,
                         const struct iovec *remote, unsigned long nremote, unsigned long flags)
{
    if (pid != getpid() || nlocal != 1 || flags)
        return -1;
    size_t size = 0;
    for (unsigned long i = 0; i < nremote; i++) {
        if (remote[i].iov_len > local->iov_len - size)
            return -1;
        memcpy((char *)local->iov_base + size, remote[i].iov_base, remote[i].iov_len);
        size += remote[i].iov_len;
    }
    return (ssize_t)size;
}

int ioctl(int fd, unsigned long req, ...)
{
    return fd == 0 && req ? 0 : -1;
}
""")
            probe_c.write_text(r"""
#include <stdint.h>
#include <string.h>
#include <sys/ioctl.h>

struct control {
    uint32_t client, object, cmd, flags;
    uint64_t params;
    uint32_t size, status;
};

int main(int argc, char **argv)
{
    static unsigned char params[65536];
    if (argc != 2)
        return 1;
    memset(params, argv[1][0], sizeof(params));
    struct control arg = { .params = (uintptr_t)params, .size = sizeof(params) };
    for (int i = 0; i < 12; i++)
        if (ioctl(0, _IOWR('F', 0x2a, struct control), &arg))
            return 2;
    return 0;
}
""")
            flags = ["gcc", "-O2", "-Wall", "-Wextra", "-Werror"]
            subprocess.run(
                [*flags, "-shared", "-fPIC", "-o", shim,
                 ROOT / "tools/ioctl_capture/nv_ioctl_capture.c", "-ldl", "-pthread"],
                check=True,
            )
            subprocess.run([*flags, "-shared", "-fPIC", "-o", fake, fake_c], check=True)
            subprocess.run([*flags, "-o", probe, probe_c], check=True)
            env = dict(os.environ, LD_PRELOAD=f"{shim}:{fake}", NV_CAPTURE_OUT=str(trace))
            with ThreadPoolExecutor(max_workers=2) as pool:
                runs = [
                    pool.submit(subprocess.run, [probe, value], env=env, check=True, timeout=10)
                    for value in ("a", "b")
                ]
                for run in runs:
                    run.result()

            records = [json.loads(line) for line in trace.read_text().splitlines()]
            self.assertEqual(len(records), 24)
            expected = {"61" * 65536: 0, "62" * 65536: 0}
            for record in records:
                self.assertEqual(record["pin"], record["pout"])
                expected[record["pin"]] += 1
            self.assertEqual(list(expected.values()), [12, 12])


if __name__ == "__main__":
    unittest.main()
