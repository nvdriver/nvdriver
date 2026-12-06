#!/usr/bin/env python3
"""CPU-only fault injection for the CUDA copy benchmark."""
import ctypes
import importlib.util
from pathlib import Path
import sys
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location(
    "perf_bench", Path(__file__).resolve().parents[2] / "tools/perf_bench.py"
)
bench = importlib.util.module_from_spec(SPEC)
# No torch import, CUDA library, device, or GPU context is needed.
with mock.patch.dict(sys.modules, {"torch": None}):
    SPEC.loader.exec_module(bench)


class FakeCuda:
    """Small memory-backed stand-in; successful calls can silently lose data."""

    def __init__(self, fault=None):
        self.fault = fault
        self.device = {}
        self.host = ctypes.create_string_buffer(64)
        self.calls = {"d2d": 0, "h2d": 0, "d2h": 0}
        self.host_freed = False

    def cuMemAlloc_v2(self, out, size):
        base = 0x1000 * (len(self.device) + 1)
        self.device[base] = bytearray(128)
        out._obj.value = base
        return 0

    def cuMemAllocHost_v2(self, out, size):
        out._obj.value = ctypes.addressof(self.host)
        return 0

    def region(self, ptr, size):
        address = ptr.value
        for base, buf in self.device.items():
            if base <= address < base + len(buf):
                offset = address - base
                # Cap the fixture to its small backing buffer. This also lets
                # the unmodified benchmark run against the same fake backend.
                return memoryview(buf)[offset:offset + size.value]
        raise AssertionError("invalid fake device address")

    def cuMemsetD32_v2(self, dst, word, count):
        region = self.region(dst, ctypes.c_size_t(count.value * 4))
        region[:] = word.value.to_bytes(4, "little") * (len(region) // 4)
        return 0

    def cuMemcpyDtoD_v2(self, dst, src, size):
        self.calls["d2d"] += 1
        if self.fault == "d2d" and self.calls["d2d"] > 3:
            return 0
        region = self.region(dst, size)
        region[:] = self.region(src, size)
        if self.fault == "d2d_tail":
            region[-1] ^= 1
        return 0

    def cuMemcpyHtoD_v2(self, dst, src, size):
        self.calls["h2d"] += 1
        if self.fault == "h2d" and self.calls["h2d"] > 2:
            return 0
        region = self.region(dst, ctypes.c_size_t(min(size.value, len(self.host))))
        region[:] = ctypes.string_at(src, len(region))
        return 0

    def cuMemcpyDtoH_v2(self, dst, src, size):
        self.calls["d2h"] += 1
        # Candidate performs two D2D readbacks and one H2D readback
        # before the two D2H warmups. Only timed D2H calls lose data.
        if self.fault == "d2h" and self.calls["d2h"] > 5:
            return 0
        region = self.region(src, ctypes.c_size_t(min(size.value, len(self.host))))
        ctypes.memmove(dst, bytes(region), len(region))
        return 0

    def cuCtxSynchronize(self):
        return 0

    def cuMemFreeHost(self, ptr):
        self.host_freed = True
        return 0

    def cuMemFree_v2(self, ptr):
        del self.device[ptr.value]
        return 0


class CopyValidationTest(unittest.TestCase):
    def run_benchmark(self, fault=None):
        cuda = FakeCuda(fault)
        try:
            with mock.patch.object(bench.ctypes, "CDLL", return_value=cuda), \
                 mock.patch.object(bench, "_configure_libcuda"), \
                 mock.patch.object(bench.time, "perf_counter",
                                   side_effect=[0, 0.000001, 1, 1.000001, 2, 2.000001]), \
                 mock.patch.object(bench, "D2D_BYTES", 128, create=True), \
                 mock.patch.object(bench, "PCIE_BYTES", 64, create=True):
                return bench.bench_pcie_and_d2d()
        finally:
            self.assertTrue(cuda.host_freed)
            self.assertEqual(cuda.device, {})

    def test_valid_copies_keep_existing_metrics(self):
        result = self.run_benchmark()
        self.assertEqual(set(result), {"hbm_d2d_gbps", "pcie_h2d_gbps", "pcie_d2h_gbps"})
        self.assertTrue(all(value > 0 for value in result.values()))

    def test_successful_noop_d2d_after_warmup_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "D2D data mismatch"):
            self.run_benchmark("d2d")

    def test_corruption_in_second_d2d_chunk_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "D2D data mismatch"):
            self.run_benchmark("d2d_tail")

    def test_successful_noop_h2d_after_warmup_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "H2D data mismatch"):
            self.run_benchmark("h2d")

    def test_successful_noop_d2h_after_warmup_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "D2H data mismatch"):
            self.run_benchmark("d2h")


if __name__ == "__main__":
    unittest.main()
