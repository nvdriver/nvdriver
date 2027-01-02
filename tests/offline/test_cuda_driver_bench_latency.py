# SPDX-License-Identifier: MIT
"""Verify that synthetic CUDA warmups stay outside latency samples."""

from contextlib import contextmanager, nullcontext
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[2] / "tools"), *sys.path]):
    import cuda_driver_bench as bench


class CudaDriverLatencyTests(unittest.TestCase):
    def setUp(self):
        self.now_ns = 0
        self.trials = []
        self.cu = Mock()
        self.cu.context.return_value = nullcontext()
        self.cu.own.side_effect = lambda stack, release, resource: resource
        self.clock = patch.object(bench.time, "perf_counter_ns", side_effect=lambda: self.now_ns)

    @contextmanager
    def trial(self, *, warmup=False):
        samples = {}
        yield samples.__setitem__
        self.trials.append((warmup, samples))

    def test_event_sync_excludes_the_first_record_and_wait(self):
        waits = iter([900_000, 2_500, 7_000])

        def event_call(name, *args):
            if name == "cuEventSynchronize":
                self.now_ns += next(waits)

        self.cu.side_effect = event_call
        with self.clock as clock:
            bench.event_sync(self.cu, 2, self.trial, None)

        self.assertEqual(self.cu.call_count, 6)
        self.assertEqual(clock.call_count, 4)
        self.assertEqual(self.trials, [
            (False, {"empty_stream_event_sync_us": 2.5}),
            (False, {"empty_stream_event_sync_us": 7.0}),
        ])

    def test_empty_launch_drains_warmup_and_separates_submit_from_sync(self):
        submits = iter([800_000, 1_500, 4_000])
        drains = iter([900_000, 5_000, 9_000])

        @contextmanager
        def synchronized(stack, *, stream):
            yield
            self.now_ns += next(drains)

        def launch(*args, **kwargs):
            self.now_ns += next(submits)

        self.cu.synchronized.side_effect = synchronized
        self.cu.launch.side_effect = launch
        with self.clock as clock:
            bench.empty_launch(self.cu, 2, self.trial, None)

        self.assertEqual(self.cu.launch.call_count, 3)
        self.assertEqual(self.cu.synchronized.call_count, 3)
        self.assertEqual(clock.call_count, 6)
        self.assertEqual(self.trials, [
            (False, {"empty_kernel_submit_us": 1.5, "empty_kernel_launch_and_sync_us": 6.5}),
            (False, {"empty_kernel_submit_us": 4.0, "empty_kernel_launch_and_sync_us": 13.0}),
        ])
