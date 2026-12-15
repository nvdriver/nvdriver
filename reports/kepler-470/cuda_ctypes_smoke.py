#!/usr/bin/env python3
"""Minimal CUDA driver-API smoke test via ctypes (no toolkit needed).

cuInit -> device 0 -> context -> 1MiB alloc -> H2D pattern -> D2H verify.
Proves the GK208M is genuinely usable under stock 470 on the PXE laptop.
Run ON the target:  python3 cuda_ctypes_smoke.py   (wrap in timeout!)
"""
import ctypes

lib = ctypes.CDLL("/opt/nvidia-470.256.02/lib/libcuda.so.1")


def check(call, what):
    rc = call()
    if rc != 0:
        raise SystemExit(f"FAIL {what}: CUDA error {rc}")
    return rc


check(lambda: lib.cuInit(0), "cuInit")

count = ctypes.c_int(0)
check(lambda: lib.cuDeviceGetCount(ctypes.byref(count)), "cuDeviceGetCount")
print(f"device count: {count.value}")
assert count.value >= 1, "no CUDA devices"

dev = ctypes.c_int(0)
check(lambda: lib.cuDeviceGet(ctypes.byref(dev), 0), "cuDeviceGet")

name = ctypes.create_string_buffer(128)
check(lambda: lib.cuDeviceGetName(name, 128, dev), "cuDeviceGetName")
print(f"device 0 name: {name.value.decode(errors='replace')}")

total = ctypes.c_ulonglong(0)
check(lambda: lib.cuDeviceTotalMem(ctypes.byref(total), dev), "cuDeviceTotalMem")
print(f"device 0 total mem: {total.value} bytes")

ctx = ctypes.c_void_p(0)
check(lambda: lib.cuCtxCreate(ctypes.byref(ctx), 0, dev), "cuCtxCreate")

size = 1024 * 1024
src = bytes((i * 7 + 1) % 256 for i in range(size))
src_buf = (ctypes.c_char * size).from_buffer_copy(src)
dst = ctypes.c_void_p(0)
check(lambda: lib.cuMemAlloc(ctypes.byref(dst), size), "cuMemAlloc")
print(f"allocated {size} bytes at {dst.value:#x}")

check(lambda: lib.cuMemcpyHtoD(dst, src_buf, size), "cuMemcpyHtoD")
out_buf = (ctypes.c_char * size)()
check(lambda: lib.cuMemcpyDtoH(out_buf, dst, size), "cuMemcpyDtoH")
got = ctypes.string_at(out_buf, size)
assert got == src, "memcpy mismatch"
print("H2D/D2H round-trip: OK (1 MiB pattern verified)")

check(lambda: lib.cuMemFree(dst), "cuMemFree")
check(lambda: lib.cuCtxDestroy(ctx), "cuCtxDestroy")
print("CUDA_SMOKE_PASS")
