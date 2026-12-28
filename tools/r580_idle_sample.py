#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Capture NVML at idle or around bounded CUDA fills in a single-GPU guest.

Example after the usual health checks in an isolated R580.178.04 guest:
  timeout -k 2 25 python3 tools/r580_idle_sample.py --run --gpu tu102 --pci-bdf 0000:01:00.0

Use --idle-energy in place of --run for five half-second-spaced samples of
total energy, temperature and power, without initializing CUDA. Compare
energy counter deltas over the recorded intervals, since the two drivers
may have different starting totals. A flat counter is recorded as such.

Use identical userspace, cooling, power settings and other clients in each arm.
One NVML handle stays open. The before and after windows have no CUDA context
owned by this tool. A successful capture does not imply steady idle or parity.
Stop on failure or timeout. Never retry a hung driver.
"""
import argparse
import ctypes as C
import json
import re
import signal
import time

import cuda_driver_bench as cuda
import driver_bench
from cuda_transfer_bench import verify_device_bytes
from vm.ga10x_core_parity import Nvml, NvmlPci

RELEASE = "580.178.04"
PRODUCTS = {"tu102": 0x1E3010DE, "ad102": 0x268410DE}
BYTES = 32 * 1024 * 1024
SLOT_SECONDS = 0.25
MAX_FILLS = 5000
# NVML clocks event bits: HW slowdown, SW/HW thermal slowdown, HW power brake.
STOP_REASONS = 0x08 | 0x20 | 0x40 | 0x80
FIELDS = (
    ("temp_c", "nvmlDeviceGetTemperature", (0,)),
    ("clock_reasons", "nvmlDeviceGetCurrentClocksThrottleReasons", ()),
    ("graphics_mhz", "nvmlDeviceGetClockInfo", (0,)),
    ("sm_mhz", "nvmlDeviceGetClockInfo", (1,)),
    ("memory_mhz", "nvmlDeviceGetClockInfo", (2,)),
    ("pstate", "nvmlDeviceGetPerformanceState", ()),
    ("power_mw", "nvmlDeviceGetPowerUsage", ()),
    ("limit_mw", "nvmlDeviceGetEnforcedPowerLimit", ()),
)
ENERGY_FIELDS = (("energy_mj", "nvmlDeviceGetTotalEnergyConsumption", ()),) + tuple(
    field for field in FIELDS if field[0] in ("temp_c", "power_mw")
)


def bdf(text):
    if not re.fullmatch(r"(?:0000)?[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]", text.lower()):
        raise ValueError("invalid PCI address")
    return text.lower()[-12:]


def check_nvml(nv, gpu, target):
    count = C.c_uint()
    nv.call("nvmlDeviceGetCount_v2", C.byref(count))
    if count.value != 1:
        raise RuntimeError("expected one NVML device")
    pci = NvmlPci()
    nv.call("nvmlDeviceGetPciInfo_v3", nv.h, C.byref(pci))
    slot = f"{pci.domain:04x}:{pci.bus:02x}:{pci.device:02x}"
    if (bdf(pci.busId.decode()) != target or slot != target[:-2]
            or pci.pciDeviceId != PRODUCTS[gpu]):
        raise RuntimeError("unexpected NVML device")
    version = C.create_string_buffer(80)
    nv.call("nvmlSystemGetDriverVersion", version, len(version))
    if version.value.decode() != RELEASE or nv.string("nvmlDeviceGetGspFirmwareVersion", 80) != RELEASE:
        raise RuntimeError("unexpected driver or GSP release")
    slowdown = nv.uint("nvmlDeviceGetTemperatureThreshold", 1)
    if not 30 < slowdown < 150:
        raise RuntimeError("invalid slowdown threshold")
    return min(82, slowdown - 2)


def sample(nv, report, start, phase, queries=FIELDS, **work):
    fields = {}
    report["samples"].append(dict(phase=phase, ms=round((time.monotonic() - start) * 1000),
                                  fields=fields, **work))
    for key, name, args in queries:
        value = C.c_ulonglong() if key in ("clock_reasons", "energy_mj") else C.c_uint()
        rc = nv.raw(name, nv.h, *args, C.byref(value))
        fields[key] = [rc, None if rc else value.value]
        if rc:
            raise RuntimeError(f"{key} NVML status {rc}")
        if key == "energy_mj" and value.value in (0, 0xffffffffffffffff):
            raise RuntimeError("invalid energy counter")
        if key == "temp_c" and not 0 < value.value < report["stop_c"]:
            raise RuntimeError("temperature guard")
        if key == "clock_reasons" and value.value & STOP_REASONS:
            raise RuntimeError("clock slowdown guard")
        if key == "pstate" and value.value > 15:
            raise RuntimeError("unknown P-state")
        if key.endswith("_mw") and not 0 < value.value <= 2_000_000:
            raise RuntimeError(f"invalid {key}")
        if key.endswith("_mhz") and value.value in (0, 0xffffffff):
            raise RuntimeError(f"invalid {key}")


def traffic(nv, report, start, target):
    cu = cuda.Cuda(0, None)
    cu.init()
    bus = C.create_string_buffer(32)
    cu("cuDeviceGetPCIBusId", bus, len(bus), cu.device)
    if cu.get(cuda.INT, "cuDeviceGetCount") != 1 or bdf(bus.value.decode()) != target:
        raise RuntimeError("unexpected CUDA device")
    cu.entry("cuMemcpyDtoH_v2")  # bind the full-width device pointer for verification
    with cu.context() as stack:
        ptr = cu.own(stack, "cuMemFree_v2", cu.alloc(BYTES))
        for slot in range(6):
            pattern = 0x5a if slot % 2 == 0 else 0xa5
            begun = time.monotonic()
            fills = 0
            while fills < MAX_FILLS and time.monotonic() - begun < SLOT_SECONDS:
                cu.fill(ptr, BYTES, pattern, stack)
                fills += 1
            if not fills:
                raise RuntimeError("empty traffic interval")
            elapsed = time.monotonic() - begun
            sample(nv, report, start, "traffic", fills=fills, fill_ms=round(elapsed * 1000))
            # Read back the entire last fill outside the interval.
            verify_device_bytes(cu.raw, ptr, BYTES, pattern, "fill")
            report["samples"][-1]["verified"] = True
    report["context_released_ms"] = round((time.monotonic() - start) * 1000)


def idle_energy(nv, report, start):
    previous = None
    for _ in range(5):
        if previous is not None:
            time.sleep(0.5)
        sample(nv, report, start, "idle_energy", ENERGY_FIELDS)
        row = report["samples"][-1]
        total = row["fields"]["energy_mj"][1]
        if previous is not None:
            if total < previous:
                raise RuntimeError("energy counter decreased")
            row["delta_mj"] = total - previous
        previous = total


def capture(gpu, target, *, energy_only=False):
    report = dict(ok=False, gpu=gpu, expected_release=RELEASE, samples=[])
    if not energy_only:
        report["bytes_per_fill"] = BYTES
    try:
        if problem := driver_bench.check_health():
            raise RuntimeError(f"health check failed: {problem}")
        report["module"] = driver_bench.loaded_module()
        nv = Nvml()
        try:
            report["stop_c"] = check_nvml(nv, gpu, target)
            report["pci_device_id"] = f"10de:{PRODUCTS[gpu] >> 16:04x}"
            start = time.monotonic()
            if energy_only:
                idle_energy(nv, report, start)
            else:
                for _ in range(4):
                    time.sleep(0.4)
                    sample(nv, report, start, "before")
                traffic(nv, report, start, target)
                for _ in range(8):
                    time.sleep(0.5)
                    sample(nv, report, start, "after")
        finally:
            nv.shutdown()
        if problem := driver_bench.check_health():
            raise RuntimeError(f"health check failed: {problem}")
        report["ok"] = True
    except Exception as exc:
        report["error"] = str(exc)
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--run", action="store_true", help="run the CUDA workload")
    mode.add_argument("--idle-energy", action="store_true", help="read the idle energy counter without CUDA")
    parser.add_argument("--gpu", choices=PRODUCTS, required=True)
    parser.add_argument("--pci-bdf", type=bdf, required=True)
    args = parser.parse_args(argv)
    # Bound even an interruptible wait inside a driver call. A task stuck
    # in uninterruptible kernel sleep cannot be terminated by a signal.
    signal.alarm(20)
    try:
        result = capture(args.gpu, args.pci_bdf, energy_only=args.idle_energy)
        print(json.dumps(result, allow_nan=False))
        return 0 if result["ok"] else 1
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    raise SystemExit(main())
