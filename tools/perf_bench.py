#!/usr/bin/env python3
"""Head-to-head GPU performance benchmark suite (proprietary nvidia.ko vs nvdriver/nvdriver).

Measures:
  1. HBM2 Device-to-Device bandwidth (cuMemcpyDtoD 512 MiB) & PyTorch STREAM Triad (GB/s)
  2. PCIe Pinned H2D & D2H bandwidth (256 MiB, GB/s)
  3. FP16 Tensor Core GEMM (8192^3) & FP32 GEMM (8192^3) throughput (TFLOPS)
  4. Eager small-kernel launch latency & CUDA Graph replay latency (us)
  5. Memory-bound LayerNorm+GELU block & FP16 Transformer fwd+bwd (ms/iter)
  6. llama.cpp (sm_70) LLM prompt eval (pp512) & token generation (tg128) (tok/s)

Emits one JSON object on stdout with `"passed": true` on success.
Transfer bandwidth is reported only after final destination validation outside
the timed loops; use the same script revision for comparisons.
"""
from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import time

from cuda_transfer_bench import bench_pcie_and_d2d
from llama_cpp_parity import has_cuda_model_offload
try:
    import torch
except ImportError:  # pragma: no cover - allows offline helper imports without torch
    torch = None  # type: ignore[assignment]


REPO_ROOT = Path(__file__).resolve().parents[1]


def _pick_path(env_var: str, rel_path: str) -> Path:
    override = os.environ.get(env_var)
    if override:
        return Path(override).resolve()
    local = REPO_ROOT / rel_path
    if local.exists():
        return local
    vm_path = Path("/repo") / rel_path
    if vm_path.exists():
        return vm_path
    return local


def resolve_llama_paths() -> tuple[Path, Path, str]:
    bin_path = _pick_path("LLAMA_BENCH", "target/llama.cpp/build/bin/llama-bench")
    model_path = _pick_path("LLAMA_MODEL", "target/models/smollm2-135m-instruct-q4_k_m.gguf")
    cuda_lib = os.environ.get("CUDA_LIB_DIR", "/usr/local/cuda-12.9/lib64")
    ld_parts = [str(bin_path.parent)]
    if cuda_lib and Path(cuda_lib).is_dir():
        ld_parts.append(cuda_lib)
    elif cuda_lib:
        ld_parts.append(cuda_lib)
    return bin_path, model_path, ":".join(ld_parts)


def cuda_event_bench(fn, warmup: int = 5, iters: int = 20) -> float:
    """Returns average GPU time per iteration in seconds using CUDA events."""
    import torch

    for _ in range(warmup):
        fn()
    torch.cuda.synchronize()
    start = torch.cuda.Event(enable_timing=True)
    end = torch.cuda.Event(enable_timing=True)
    start.record()
    for _ in range(iters):
        fn()
    end.record()
    torch.cuda.synchronize()
    elapsed_ms = start.elapsed_time(end)
    if not math.isfinite(elapsed_ms) or elapsed_ms <= 0:
        raise ValueError(f"invalid CUDA event interval: {elapsed_ms} ms for {iters} iterations")
    return elapsed_ms / 1000.0 / iters


def _configure_libcuda(cuda: ctypes.CDLL) -> None:
    c_devptr = ctypes.c_uint64
    cuda.cuMemAlloc_v2.argtypes = [ctypes.POINTER(c_devptr), ctypes.c_size_t]
    cuda.cuMemAlloc_v2.restype = ctypes.c_int
    cuda.cuMemAllocHost_v2.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_size_t]
    cuda.cuMemAllocHost_v2.restype = ctypes.c_int
    cuda.cuMemsetD32_v2.argtypes = [c_devptr, ctypes.c_uint32, ctypes.c_size_t]
    cuda.cuMemsetD32_v2.restype = ctypes.c_int
    cuda.cuMemcpyDtoD_v2.argtypes = [c_devptr, c_devptr, ctypes.c_size_t]
    cuda.cuMemcpyDtoD_v2.restype = ctypes.c_int
    cuda.cuMemcpyHtoD_v2.argtypes = [c_devptr, ctypes.c_void_p, ctypes.c_size_t]
    cuda.cuMemcpyHtoD_v2.restype = ctypes.c_int
    cuda.cuMemcpyDtoH_v2.argtypes = [ctypes.c_void_p, c_devptr, ctypes.c_size_t]
    cuda.cuMemcpyDtoH_v2.restype = ctypes.c_int
    cuda.cuCtxSynchronize.argtypes = []
    cuda.cuCtxSynchronize.restype = ctypes.c_int
    cuda.cuMemFreeHost.argtypes = [ctypes.c_void_p]
    cuda.cuMemFreeHost.restype = ctypes.c_int
    cuda.cuMemFree_v2.argtypes = [c_devptr]
    cuda.cuMemFree_v2.restype = ctypes.c_int


def measure_phase(name, byte_count, iterations, copy, sync, *, traffic_factor=1, clock=time.monotonic):
    """Record synchronized host wall-time samples, not copy-engine timings."""
    if byte_count <= 0 or iterations <= 0:
        raise ValueError("positive size and iterations required")
    sync()
    samples = []
    for _ in range(iterations):
        start = clock()
        copy()
        sync()
        end = clock()
        if end <= start:
            raise RuntimeError("nonpositive transfer interval")
        samples.append({"monotonic_start_s": start, "monotonic_end_s": end,
                        "elapsed_s": end - start})
    total = sum(x["elapsed_s"] for x in samples)
    return {"name": name, "bytes_per_copy": byte_count,
            "traffic_factor": traffic_factor, "samples": samples,
            "GBps": byte_count * iterations * traffic_factor / total / 1e9}


def boot_clock_hash(path=Path("/proc/sys/kernel/random/boot_id")):
    try:
        value = path.read_text(encoding="ascii").strip()
    except (OSError, UnicodeError):
        return None
    return hashlib.sha256(value.encode("ascii")).hexdigest() if value else None


def bench_pcie_and_d2d(*, d2d_bytes=512 * 1024 * 1024, pcie_bytes=256 * 1024 * 1024) -> dict:
    # CUDA sizes are size_t, while host buffer operations also use signed
    # Python lengths. Reject before opening the native library or context.
    maximum = min(sys.maxsize, ctypes.c_size_t(-1).value)
    if (type(d2d_bytes) is not int or type(pcie_bytes) is not int
            or not 0 < pcie_bytes <= d2d_bytes <= maximum
            or d2d_bytes % 4 or pcie_bytes % 4):
        raise ValueError("positive representable word-aligned transfer sizes required")
    cuda = ctypes.CDLL("libcuda.so.1")
    _configure_libcuda(cuda)

    def chk(rc, msg):
        if rc != 0:
            raise RuntimeError(f"{msg} failed: {rc}")

    def sync():
        chk(cuda.cuCtxSynchronize(), "sync")

    # PyTorch already initialized the primary context. Capture its actual
    # PCI identity when libcuda exposes it, rather than assuming ordinal 0
    # corresponds to a particular physical device.
    bdf = None
    if hasattr(cuda, "cuCtxGetDevice") and hasattr(cuda, "cuDeviceGetPCIBusId"):
        dev = ctypes.c_int()
        bus = ctypes.create_string_buffer(32)
        cuda.cuCtxGetDevice.argtypes = [ctypes.POINTER(ctypes.c_int)]
        cuda.cuCtxGetDevice.restype = ctypes.c_int
        cuda.cuDeviceGetPCIBusId.argtypes = [ctypes.POINTER(ctypes.c_char), ctypes.c_int, ctypes.c_int]
        cuda.cuDeviceGetPCIBusId.restype = ctypes.c_int
        if cuda.cuCtxGetDevice(ctypes.byref(dev)) == 0 and cuda.cuDeviceGetPCIBusId(bus, len(bus), dev) == 0:
            bdf = bus.value.decode("ascii", errors="replace").lower()

    d_a = ctypes.c_uint64(0)
    d_b = ctypes.c_uint64(0)
    h_pinned = ctypes.c_void_p(0)
    allocation = {}
    phases = []
    batch_rates = {}

    def legacy_batch(name, size, iterations, copy, factor=1):
        sync()
        start = time.perf_counter()
        for _ in range(iterations):
            copy()
        sync()
        batch_rates[name] = size * iterations * factor / max(time.perf_counter() - start, 1e-12) / 1e9

    def verify_host(pattern, size):
        block = pattern * (1024 * 1024 // len(pattern))
        for offset in range(0, size, len(block)):
            count = min(len(block), size - offset)
            if ctypes.string_at(h_pinned.value + offset, count) != block[:count]:
                raise RuntimeError("transfer data mismatch")

    try:
        for name, allocate in (
            ("device_a", lambda: cuda.cuMemAlloc_v2(ctypes.byref(d_a), d2d_bytes)),
            ("device_b", lambda: cuda.cuMemAlloc_v2(ctypes.byref(d_b), d2d_bytes)),
            ("pinned_host", lambda: cuda.cuMemAllocHost_v2(ctypes.byref(h_pinned), pcie_bytes)),
        ):
            start = time.monotonic()
            chk(allocate(), "alloc " + name)
            allocation[name] = time.monotonic() - start
        chk(cuda.cuMemsetD32_v2(d_a, 0x12345678, d2d_bytes // 4), "memset")
        sync()
        def d2d():
            chk(cuda.cuMemcpyDtoD_v2(d_b, d_a, d2d_bytes), "d2d")
        def h2d():
            chk(cuda.cuMemcpyHtoD_v2(d_a, h_pinned, pcie_bytes), "h2d")
        def d2h():
            chk(cuda.cuMemcpyDtoH_v2(h_pinned, d_a, pcie_bytes), "d2h")
        def reset_device(ptr, size):
            chk(cuda.cuMemsetD32_v2(ptr, 0x0, size // 4), "reset destination")
            sync()

        def verify_d2d():
            for offset in range(0, d2d_bytes, pcie_bytes):
                count = min(pcie_bytes, d2d_bytes - offset)
                ctypes.memset(h_pinned, 0, count)
                chk(cuda.cuMemcpyDtoH_v2(h_pinned, d_b.value + offset, count), "d2d verification")
                sync()
                verify_host(b"\x78\x56\x34\x12", count)

        def verify_h2d():
            ctypes.memset(h_pinned, 0, pcie_bytes)
            d2h()
            sync()
            verify_host(b"\xa5", pcie_bytes)

        # Allocators may recycle already-correct data. Reinitialize every
        # destination between warmup and each measured phase, then verify the
        # measured phase's final output before any later copy can replace it.
        reset_device(d_b, d2d_bytes)
        for _ in range(3):
            d2d()
        reset_device(d_b, d2d_bytes)
        legacy_batch("d2d", d2d_bytes, 20, d2d, 2)
        verify_d2d()
        reset_device(d_b, d2d_bytes)
        phases.append(measure_phase("d2d", d2d_bytes, 20, d2d, sync, traffic_factor=2))
        verify_d2d()
        ctypes.memset(h_pinned, 0xa5, pcie_bytes)
        for _ in range(2):
            h2d()
        reset_device(d_a, pcie_bytes)
        legacy_batch("h2d", pcie_bytes, 10, h2d)
        verify_h2d()
        reset_device(d_a, pcie_bytes)
        phases.append(measure_phase("h2d", pcie_bytes, 10, h2d, sync))
        verify_h2d()
        for _ in range(2):
            d2h()
        sync()
        ctypes.memset(h_pinned, 0, pcie_bytes)
        legacy_batch("d2h", pcie_bytes, 10, d2h)
        verify_host(b"\xa5", pcie_bytes)
        ctypes.memset(h_pinned, 0, pcie_bytes)
        phases.append(measure_phase("d2h", pcie_bytes, 10, d2h, sync))
        verify_host(b"\xa5", pcie_bytes)
    finally:
        if h_pinned.value:
            cuda.cuMemFreeHost(h_pinned)
        if d_b.value:
            cuda.cuMemFree_v2(d_b)
        if d_a.value:
            cuda.cuMemFree_v2(d_a)
    return {
        "hbm_d2d_gbps": round(batch_rates["d2d"], 2),
        "pcie_h2d_gbps": round(batch_rates["h2d"], 2),
        "pcie_d2h_gbps": round(batch_rates["d2h"], 2),
        "transfer_evidence": {"schema": 1, "pci_bdf": bdf,
            "clock": "time.monotonic (same host only)",
            "boot_id_sha256": boot_clock_hash(),
            "method": "per-copy synchronized wall time; includes submission and sync overhead; not directly comparable to legacy batch timings",
            "allocation_wall_s": allocation, "round_trip_verified": True, "d2d_verified": True,
            "verification_scope": "final output of each reset-before-measurement batch and per-copy phase; not every individual copy",
            "phases": phases},
    }


def bench_pytorch() -> dict:
    import torch

    dev = torch.device("cuda:0")
    torch.manual_seed(42)

    # 1. STREAM Triad: a = b + 2.0 * c (64M fp32 = 256 MB each -> 768 MB HBM traffic)
    n_el = 64 * 1024 * 1024
    b = torch.ones(n_el, dtype=torch.float32, device=dev)
    c = torch.full((n_el,), 2.0, dtype=torch.float32, device=dev)
    a = torch.empty_like(b)
    dt_triad = cuda_event_bench(lambda: torch.add(b, c, alpha=2.0, out=a), warmup=10, iters=50)
    triad_gbps = (3.0 * n_el * 4) / dt_triad / 1e9
    del a, b, c

    # 2. FP16 Tensor Core GEMM (8192 x 8192)
    m = 8192
    x16 = torch.randn((m, m), dtype=torch.float16, device=dev)
    y16 = torch.randn((m, m), dtype=torch.float16, device=dev)
    dt_fp16 = cuda_event_bench(lambda: torch.mm(x16, y16), warmup=10, iters=30)
    fp16_tflops = (2.0 * m * m * m) / dt_fp16 / 1e12
    del x16, y16

    # 3. FP32 GEMM (8192 x 8192)
    x32 = torch.randn((m, m), dtype=torch.float32, device=dev)
    y32 = torch.randn((m, m), dtype=torch.float32, device=dev)
    dt_fp32 = cuda_event_bench(lambda: torch.mm(x32, y32), warmup=5, iters=20)
    fp32_tflops = (2.0 * m * m * m) / dt_fp32 / 1e12
    del x32, y32

    # 4. Eager small-kernel launch latency (2000 tiny ops)
    tiny = torch.ones(1024, dtype=torch.float32, device=dev)
    for _ in range(100):
        tiny.add_(1.0)
    torch.cuda.synchronize()
    t0 = time.perf_counter()
    for _ in range(2000):
        tiny.add_(1.0)
    torch.cuda.synchronize()
    launch_us = (time.perf_counter() - t0) / 2000.0 * 1e6

    # 5. CUDA Graph replay latency (50 ops per graph)
    g = torch.cuda.CUDAGraph()
    torch.cuda.synchronize()
    with torch.cuda.graph(g):
        for _ in range(50):
            tiny.add_(1.0)
    for _ in range(10):
        g.replay()
    torch.cuda.synchronize()
    t0 = time.perf_counter()
    for _ in range(200):
        g.replay()
    torch.cuda.synchronize()
    graph_replay_us = (time.perf_counter() - t0) / 200.0 * 1e6
    del tiny, g

    # 6. Memory-bound LayerNorm + GELU + Residual ([64, 1024, 2048] fp16)
    act = torch.randn((64, 1024, 2048), dtype=torch.float16, device=dev)
    ln = torch.nn.LayerNorm(2048, device=dev, dtype=torch.float16)
    dt_memop = cuda_event_bench(lambda: act + torch.nn.functional.gelu(ln(act)), warmup=10, iters=30)
    del act, ln

    # 7. Transformer Encoder Layer fwd + bwd (batch=16, seq=512, d=1024, heads=16, fp16)
    enc = torch.nn.TransformerEncoderLayer(
        d_model=1024, nhead=16, dim_feedforward=4096, dropout=0.0,
        batch_first=True, device=dev, dtype=torch.float16,
    )
    inp = torch.randn((16, 512, 1024), dtype=torch.float16, device=dev, requires_grad=True)
    def step():
        enc.zero_grad(set_to_none=True)
        if inp.grad is not None:
            inp.grad = None
        out = enc(inp)
        out.sum().backward()
    dt_tx = cuda_event_bench(step, warmup=5, iters=20)
    del enc, inp
    torch.cuda.empty_cache()

    return {
        "stream_triad_gbps": round(triad_gbps, 2),
        "fp16_gemm_tflops": round(fp16_tflops, 2),
        "fp32_gemm_tflops": round(fp32_tflops, 2),
        "eager_launch_us": round(launch_us, 2),
        "cuda_graph_50ops_us": round(graph_replay_us, 2),
        "membound_ln_gelu_ms": round(dt_memop * 1000.0, 3),
        "transformer_fwdbwd_ms": round(dt_tx * 1000.0, 3),
    }


def parse_llama_bench(rows) -> dict:
    expected = {(512, 0): "llama_pp512_tps", (0, 128): "llama_tg128_tps"}
    results = {}
    if not isinstance(rows, list):
        raise ValueError("llama-bench results must be a JSON array")
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError("invalid llama-bench result")
        prompt, generation = row.get("n_prompt"), row.get("n_gen")
        if type(prompt) is not int or type(generation) is not int:
            raise ValueError("llama-bench token counts must be integers")
        key = expected.get((prompt, generation))
        if key is None:
            continue
        rate = row.get("avg_ts")
        if key in results or type(rate) not in (float, int) or not math.isfinite(rate) or rate <= 0:
            raise ValueError(f"invalid or duplicate llama-bench result for {key}")
        results[key] = round(rate, 2)
    missing = [metric for metric in expected.values() if metric not in results]
    if missing:
        raise ValueError(f"llama-bench missing requested results: {', '.join(missing)}")
    return results


def bench_llama_cpp() -> dict:
    bin_path, model_path, ld = resolve_llama_paths()
    if not bin_path.is_file() or not model_path.is_file():
        missing = str(bin_path) if not bin_path.is_file() else str(model_path)
        if os.environ.get("LLAMA_REQUIRED", "").strip() in ("1", "true", "yes"):
            raise FileNotFoundError(f"llama.cpp benchmark asset missing: {missing}")
        return {"llama_skipped": f"missing {missing}"}
    env = os.environ.copy()
    env["LD_LIBRARY_PATH"] = ld + (":" + env["LD_LIBRARY_PATH"] if env.get("LD_LIBRARY_PATH") else "")
    cmd = [str(bin_path), "-m", str(model_path), "-ngl", "99", "-p", "512", "-n", "128", "-r", "3", "-o", "json", "--verbose"]
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=120)
    if proc.returncode != 0:
        raise RuntimeError(f"llama-bench failed rc={proc.returncode}: {proc.stderr[-500:]}")
    try:
        results = parse_llama_bench(json.loads(proc.stdout))
    except ValueError as err:
        raise RuntimeError(str(err)) from err
    if not has_cuda_model_offload(proc.stderr):
        raise RuntimeError("llama-bench did not report CUDA model offload")
    return results


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--queued-transfers", action="store_true",
                        help="also time pinned copies queued on a private CUDA stream")
    args = parser.parse_args(argv)
    if torch is None:
        print(json.dumps({"passed": False, "error": "PyTorch is not installed"}))
        return 1
    res = {}
    try:
        if torch.cuda.device_count() < 1:
            raise RuntimeError("no CUDA GPUs detected")
        name = torch.cuda.get_device_name(0)
        _init = torch.empty(1, device="cuda:0")
        torch.cuda.synchronize()
        del _init
        res.update(device_name=name, torch_version=torch.__version__)
        res.update(bench_pcie_and_d2d(include_queued=args.queued_transfers))
        res.update(bench_pytorch())
        res.update(bench_llama_cpp())
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        print(json.dumps({**res, "passed": False, "error": str(exc)}))
        return 1
    res["passed"] = True
    print(json.dumps(res))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
