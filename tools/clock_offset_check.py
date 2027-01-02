#!/usr/bin/env python3
"""Checks that a GPU still computes and stores correct data at its current clock offsets.

A memory offset that is too high can corrupt results without an Xid or a CUDA error while the speed still rises
(docs/FIELD-REPORT-rtx-4050-laptop-ad107-615.md), so every result is compared, not only timed:
  1. matmul: fixed FP16, BF16 and FP32 inputs made on the CPU; every product must equal the first one bit for bit,
     and the first one's SHA-256 must equal the one in --reference (made at stock clocks).
  2. vram: a different pattern per block over most of the free video memory, written, copied and read back.
  3. speed: device copy bandwidth and matmul rate, with the clocks, power and temperature NVML gives under load.
The offsets are read through NVML before and after; --core and --mem say what they must be (NVML's units: a memory
offset of 1000 is +500 MHz). --offsets-only reads them and checks nothing else.

Needs libnvidia-ml.so.1 and, without --offsets-only, PyTorch. Prints one JSON object. A driver call that hangs cannot be
ended from in here, so run it under a time limit, as the trial does:
  timeout -k 10 180 python3 tools/clock_offset_check.py --core 0 --mem 0
Exit status: 0 correct, 1 wrong data (also when a later check could not run), 2 could not run, 3 the offsets are not
the expected ones.
"""
from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import math
from pathlib import Path
import statistics
import sys
import threading
import time

MATRIX = 8192
DTYPES = ("float16", "bfloat16", "float32")
BLOCK_WORDS = 128 * 1024 * 1024  # int32, 512 MiB
OK, WRONG_DATA, CANNOT_RUN, WRONG_OFFSETS = 0, 1, 2, 3


# Keep this standalone for the trial's offsets-only Python, which cannot depend on
# vm/ga10x_core_parity.py and its parity suite dependencies.
class Nvml:
    CLOCK_GRAPHICS, CLOCK_MEM, TEMPERATURE_GPU = 0, 2, 0

    def __init__(self, index: int = 0):
        self.lib = ctypes.CDLL("libnvidia-ml.so.1")
        self.device = ctypes.c_void_p()
        if self.lib.nvmlInit_v2() != 0:
            raise RuntimeError("nvmlInit_v2 failed")
        if self.lib.nvmlDeviceGetHandleByIndex_v2(index, ctypes.byref(self.device)) != 0:
            raise RuntimeError(f"NVML has no device {index}")

    def _get(self, name: str, ctype, *args):
        value = ctype()
        getter = getattr(self.lib, name, None)
        if getter is None:
            if name in ("nvmlDeviceGetGpcClkVfOffset", "nvmlDeviceGetMemClkVfOffset"):
                raise RuntimeError(f"NVML lacks {name}")
            return None
        rc = getter(self.device, *args, ctypes.byref(value))
        return value.value if rc == 0 else None

    def offsets(self) -> dict:
        return {"core": self._get("nvmlDeviceGetGpcClkVfOffset", ctypes.c_int),
                "mem": self._get("nvmlDeviceGetMemClkVfOffset", ctypes.c_int)}

    def sample(self) -> dict:
        power = self._get("nvmlDeviceGetPowerUsage", ctypes.c_uint)
        return {"core_mhz": self._get("nvmlDeviceGetClockInfo", ctypes.c_uint, self.CLOCK_GRAPHICS),
                "mem_mhz": self._get("nvmlDeviceGetClockInfo", ctypes.c_uint, self.CLOCK_MEM),
                "power_w": None if power is None else power / 1000,
                "temp_c": self._get("nvmlDeviceGetTemperature", ctypes.c_uint, self.TEMPERATURE_GPU)}


def wait_for_offsets(read, expected: dict, timeout_s: float = 15.0, sleep=time.sleep, clock=time.monotonic) -> dict:
    """The offsets once they are the expected ones (None: any), or the last ones read at the timeout."""
    deadline = clock() + timeout_s
    while True:
        got = read()
        if offsets_match(got, expected) or clock() >= deadline:
            return got
        sleep(0.5)


def offsets_match(got: dict, expected: dict) -> bool:
    return all(want is None or got[name] == want for name, want in expected.items())


def summarize(samples: list) -> dict:
    """Median of each NVML value over the samples that have it."""
    out = {}
    for key in ("core_mhz", "mem_mhz", "power_w", "temp_c"):
        values = [s[key] for s in samples if s.get(key) is not None]
        out[key] = round(statistics.median(values), 1) if values else None
    return out


def digest_errors(got: dict, reference: dict) -> list:
    """The results whose digest differs from the reference; one the reference lacks counts as different."""
    return [name for name, value in got.items() if reference.get(name) != value]


def reference_digests(report: dict) -> dict:
    """The product digests of an earlier report, which has to have passed."""
    if not isinstance(report, dict) or report.get("passed") is not True:
        raise ValueError("the reference report did not pass")
    matmul = report.get("matmul")
    if not isinstance(matmul, dict) or not isinstance(matmul.get("sha256"), dict):
        raise ValueError("invalid reference product digests")
    return matmul["sha256"]


def wrong_data(report: dict, reference: dict | None) -> list:
    """What is wrong in the results a report has so far; a check that did not finish leaves what it found."""
    matmul, vram = report.get("matmul", {}), report.get("vram", {})
    problems = [f"{n} of {matmul['rounds']} {name} products differ from the first"
                for name, n in matmul.get("wrong_products", {}).items() if n]
    if reference is not None:
        problems += [f"{name} product differs from the reference"
                     for name in digest_errors(matmul.get("sha256", {}), reference)]
    if vram.get("wrong_words"):
        problems.append(f"{vram['wrong_words']} wrong words in video memory")
    return problems


def positive_seconds(text: str) -> float:
    value = float(text)
    if not (math.isfinite(value) and value > 0):
        raise argparse.ArgumentTypeError(f"{text} is not a time above 0")
    return value


def tensor_sha256(tensor) -> str:
    host = tensor.cpu().contiguous()
    return hashlib.sha256(ctypes.string_at(host.data_ptr(), host.numel() * host.element_size())).hexdigest()


def flip_one_bit(torch, tensor) -> None:
    tensor.view(torch.uint8).view(-1)[12345] ^= 1


def same_bits(torch, x, y) -> bool:
    """torch.equal compares values: it takes -0.0 for 0.0, and no NaN for itself."""
    as_int = {2: torch.int16, 4: torch.int32}[x.element_size()]
    return torch.equal(x.view(as_int), y.view(as_int))


def check_matmul(torch, seconds: float, inject: bool, out: dict) -> None:
    """Fills `out` as it goes, so that what it found survives an error."""
    generator = torch.Generator().manual_seed(4090)
    a = torch.randn((MATRIX, MATRIX), generator=generator)
    b = torch.randn((MATRIX, MATRIX), generator=generator)
    inputs, first, spent = {}, {}, dict.fromkeys(DTYPES, 0.0)
    out.update(rounds=0, wrong_products=dict.fromkeys(DTYPES, 0), sha256={})
    for name in DTYPES:
        dtype = getattr(torch, name)
        inputs[name] = (a.to(dtype).cuda(), b.to(dtype).cuda())
        first[name] = torch.mm(*inputs[name])
        out["sha256"][name] = tensor_sha256(first[name])
    if inject:
        flip_one_bit(torch, first["float32"])
    deadline = time.monotonic() + seconds
    while out["rounds"] == 0 or time.monotonic() < deadline:
        out["rounds"] += 1
        for name in DTYPES:
            torch.cuda.synchronize()
            start = time.perf_counter()
            product = torch.mm(*inputs[name])
            torch.cuda.synchronize()
            spent[name] += time.perf_counter() - start
            if not same_bits(torch, product, first[name]):
                out["wrong_products"][name] += 1
    out["tflops"] = {name: round(out["rounds"] * 2 * MATRIX ** 3 / spent[name] / 1e12, 2) for name in DTYPES}


def check_vram(torch, seconds: float, max_gib: float, inject: bool, out: dict) -> None:
    """Fills `out` as it goes, so that what it found survives an error."""
    torch.cuda.empty_cache()
    free, _ = torch.cuda.mem_get_info()
    # 5 blocks stay free: the counter, the pattern, its comparison, and room for other programs
    count = min(int(free // (BLOCK_WORDS * 4)) - 5, int(max_gib * 2))
    if count < 2:
        raise RuntimeError(f"only {free >> 20} MiB of video memory free")
    index = torch.arange(BLOCK_WORDS, dtype=torch.int32, device="cuda")
    pattern = torch.empty_like(index)

    def expected(seed: int, index, pattern):
        # odd multiplier: every word of a block differs, and every block and pass differs
        torch.mul(index, 0x01000193 + 2 * seed, out=pattern)
        return pattern.bitwise_xor_((seed * 0x9E3779B1) & 0x7FFFFFFF)

    blocks = [torch.empty_like(index) for _ in range(count)]
    out.update(gib=count / 2, passes=0, wrong_words=0)
    copy_bytes, copy_s = 0, 0.0
    deadline = time.monotonic() + seconds
    while out["passes"] == 0 or time.monotonic() < deadline:
        seeds = [out["passes"] * count + i for i in range(count)]
        for block, seed in zip(blocks, seeds):
            block.copy_(expected(seed, index, pattern))
        torch.cuda.synchronize()
        start = time.perf_counter()
        # swap neighbours through the spare block, so each word is also read and written by a copy
        for i in range(0, count - 1, 2):
            pattern.copy_(blocks[i])
            blocks[i].copy_(blocks[i + 1])
            blocks[i + 1].copy_(pattern)
            seeds[i], seeds[i + 1] = seeds[i + 1], seeds[i]
            copy_bytes += 3 * 2 * BLOCK_WORDS * 4
        torch.cuda.synchronize()
        copy_s += time.perf_counter() - start
        if inject and out["passes"] == 0:
            flip_one_bit(torch, blocks[-1])
        # A shared stuck bit can corrupt both sides of a device comparison.
        # Keep the independent counter and scratch space on the host.
        if out["passes"] == 0:
            fresh = torch.arange(BLOCK_WORDS, dtype=torch.int32, device="cpu")
            scratch = torch.empty_like(fresh)
        out["wrong_words"] += int(torch.count_nonzero(index.cpu() != fresh))
        for block, seed in zip(blocks, seeds):
            out["wrong_words"] += int(torch.count_nonzero(block.cpu() != expected(seed, fresh, scratch)))
        out["passes"] += 1
    out["copy_gbps"] = round(copy_bytes / copy_s / 1e9, 1)


def run(args, report: dict) -> int:
    """Fills `report`; the exit status."""
    nvml = Nvml()
    expected = {"core": args.core, "mem": args.mem}
    report["offsets"] = wait_for_offsets(nvml.offsets, expected)
    if not offsets_match(report["offsets"], expected):
        report["error"] = f"expected offsets {expected}"
        return WRONG_OFFSETS
    if args.offsets_only:
        return OK
    import torch

    reference = reference_digests(json.loads(args.reference.read_text())) if args.reference else None
    samples, done = [], threading.Event()

    def sampler():
        while not done.wait(0.5):
            samples.append(nvml.sample())

    thread = threading.Thread(target=sampler, daemon=True)
    thread.start()
    try:
        check_matmul(torch, args.seconds / 2, args.inject == "matmul", report.setdefault("matmul", {}))
        report["under_load"] = summarize(samples)
        check_vram(torch, args.seconds / 2, args.vram_gib, args.inject == "vram", report.setdefault("vram", {}))
    finally:
        done.set()
        thread.join()
        report["wrong_data"] = wrong_data(report, reference)
    report["offsets_after"] = nvml.offsets()
    if report["wrong_data"]:
        return WRONG_DATA
    return OK if offsets_match(report["offsets_after"], expected) else WRONG_OFFSETS


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--core", type=int, help="the core offset NVML must report")
    parser.add_argument("--mem", type=int, help="the memory offset NVML must report")
    parser.add_argument("--reference", type=Path, help="output of an earlier run at stock clocks")
    parser.add_argument("--seconds", type=positive_seconds, default=40,
                        help="time for the two checks together (default: 40)")
    parser.add_argument("--vram-gib", type=float, default=16, help="most video memory to check (default: 16)")
    parser.add_argument("--inject", choices=("matmul", "vram"), help="flip one bit first: the check must then fail")
    parser.add_argument("--offsets-only", action="store_true", help="only read the offsets back")
    args = parser.parse_args()
    report = {}
    try:
        status = run(args, report)
    except (ImportError, OSError, RuntimeError, KeyError, ValueError, OverflowError, AttributeError) as error:
        report["error"] = f"{type(error).__name__}: {error}"
        status = WRONG_DATA if report.get("wrong_data") else CANNOT_RUN
    report["passed"] = status == OK
    print(json.dumps(report))
    return status


if __name__ == "__main__":
    sys.exit(main())
