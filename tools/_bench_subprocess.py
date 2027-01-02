# SPDX-License-Identifier: MIT
"""Bounded subprocess, count-option and timing-output helpers shared by host benchmark scripts."""

import math
import os
import selectors
import signal
import subprocess
import sys
import time

GIT_TIMEOUT = 60
COMPILE_TIMEOUT = 120
CARGO_BUILD_TIMEOUT = 300
BENCH_TIMEOUT = 120
TOOL_TIMEOUT = 30
TERM_GRACE = 5.0
DIAG_BYTES = 1 << 20  # Newest bytes kept from each piped stream.


def require_positive_count(parser, option, value):
    """Exit with a usage error unless the count given for option is at least 1."""
    if value < 1:
        parser.error(f"{option} must be at least 1")


def parse_timing_samples(output, label):
    """Parse the 11 timing rows a harness prints after omitting its warmup batch."""
    samples = output.splitlines()
    if len(samples) != 11:  # The harness omits the first of twelve batches.
        raise ValueError(f"{label}: expected 11 timing rows, got {len(samples)}")
    values = [float(sample) for sample in samples]
    if any(not math.isfinite(value) or value < 0 for value in values):
        raise ValueError(f"{label}: timing values must be finite and nonnegative")
    return values


def _wait_leader_unreaped(pid, timeout):
    deadline = time.monotonic() + timeout
    while True:
        try:
            res = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return True
        if res is not None:
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        time.sleep(min(0.02, remaining))


def _close_streams(proc):
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        if stream is not None:
            stream.close()


def _terminate_process_group(proc, cmd, captured):
    if proc.returncode is not None:
        return
    try:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        # Keep draining so diagnostics written by a SIGTERM handler are captured.
        try:
            _wait_and_drain_unreaped(proc, cmd, TERM_GRACE, captured)
        except subprocess.TimeoutExpired:
            pass
    finally:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        _close_streams(proc)
        try:
            proc.wait(timeout=TERM_GRACE)
        except subprocess.TimeoutExpired:
            print(
                f"warning: process group {proc.pid} did not exit within {TERM_GRACE:.0f}s after SIGKILL",
                file=sys.stderr,
            )


def _wait_and_drain_unreaped(proc, cmd, timeout, captured):
    deadline = None if timeout is None else time.monotonic() + timeout
    with selectors.DefaultSelector() as sel:
        if proc.stdout is not None and not proc.stdout.closed:
            os.set_blocking(proc.stdout.fileno(), False)
            sel.register(proc.stdout, selectors.EVENT_READ, "stdout")
        if proc.stderr is not None and not proc.stderr.closed:
            os.set_blocking(proc.stderr.fileno(), False)
            sel.register(proc.stderr, selectors.EVENT_READ, "stderr")
        while sel.get_map():
            remaining = None if deadline is None else deadline - time.monotonic()
            if remaining is not None and remaining <= 0:
                raise subprocess.TimeoutExpired(cmd, timeout)
            events = sel.select(timeout=remaining)
            if not events:
                raise subprocess.TimeoutExpired(cmd, timeout)
            for key, _ in events:
                try:
                    data = os.read(key.fd, 65536)
                except BlockingIOError:
                    continue
                except OSError:
                    data = b""
                if data:
                    buffer = captured[key.data]
                    buffer.extend(data)
                    del buffer[:-DIAG_BYTES]
                else:
                    sel.unregister(key.fileobj)
                    key.fileobj.close()
    if deadline is None:
        while not _wait_leader_unreaped(proc.pid, 0.2):
            pass
    else:
        remaining = max(0.0, deadline - time.monotonic())
        if not _wait_leader_unreaped(proc.pid, remaining):
            raise subprocess.TimeoutExpired(cmd, timeout)


def run_in_process_group(cmd, *, timeout=COMPILE_TIMEOUT, cwd=None, stdout=None, stderr=None):
    """Run a process group, preserving piped diagnostics as UTF-8 text on failure."""
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        stdout=stdout,
        stderr=stderr,
        start_new_session=True,
    )
    captured = {
        name: bytearray()
        for name in ("stdout", "stderr")
        if getattr(proc, name) is not None
    }

    def text(name):
        data = captured.get(name)
        return None if data is None else data.decode("utf-8", errors="replace")

    try:
        _wait_and_drain_unreaped(proc, cmd, timeout, captured)
    except BaseException as exc:
        _terminate_process_group(proc, cmd, captured)
        if isinstance(exc, subprocess.TimeoutExpired):
            exc.output = text("stdout")
            exc.stderr = text("stderr")
        raise
    _close_streams(proc)
    proc.wait()
    if proc.returncode != 0:
        raise subprocess.CalledProcessError(proc.returncode, cmd, output=text("stdout"), stderr=text("stderr"))
