# Note: pageable HtoD/DtoH and on-card DtoD figures captured before the
# cuCtxSynchronize() + 9-iteration median fix are not comparable with post-fix results.
import ctypes, statistics, time

cuda = ctypes.CDLL("libcuda.so.1")
assert cuda.cuInit(0) == 0
def sync():
    assert cuda.cuCtxSynchronize() == 0
dev = ctypes.c_int()
assert cuda.cuDeviceGet(ctypes.byref(dev), 0) == 0
ctx = ctypes.c_void_p()
assert cuda.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev) == 0

SZ = 4 * 1024 * 1024  # 4 MiB
d1, d2 = ctypes.c_uint64(), ctypes.c_uint64()
assert cuda.cuMemAlloc_v2(ctypes.byref(d1), SZ) == 0
assert cuda.cuMemAlloc_v2(ctypes.byref(d2), SZ) == 0

h_src = (ctypes.c_ubyte * SZ)(*[i & 0xff for i in range(SZ)])
h_dst = (ctypes.c_ubyte * SZ)()
assert cuda.cuMemcpyHtoD_v2(d1, h_src, SZ) == 0
sync()
assert cuda.cuMemcpyDtoD_v2(d2, d1, SZ) == 0
sync()
assert cuda.cuMemcpyDtoH_v2(h_dst, d2, SZ) == 0
sync()
assert bytes(h_dst[:256]) == bytes(h_src[:256]) and bytes(h_dst[-256:]) == bytes(h_src[-256:])

htod_samples, dtod_samples, dtoh_samples = [], [], []
for _ in range(9):
    sync()
    t0 = time.monotonic()
    assert cuda.cuMemcpyHtoD_v2(d1, h_src, SZ) == 0
    sync()
    t1 = time.monotonic()
    assert cuda.cuMemcpyDtoD_v2(d2, d1, SZ) == 0
    sync()
    t2 = time.monotonic()
    assert cuda.cuMemcpyDtoH_v2(h_dst, d2, SZ) == 0
    sync()
    t3 = time.monotonic()
    htod_samples.append((SZ / 1e6) / (t1 - t0))
    dtod_samples.append((SZ / 1e6) / (t2 - t1))
    dtoh_samples.append((SZ / 1e6) / (t3 - t2))

assert bytes(h_dst[:256]) == bytes(h_src[:256]) and bytes(h_dst[-256:]) == bytes(h_src[-256:])
htod_mb_s = statistics.median(htod_samples)
dtod_mb_s = statistics.median(dtod_samples)
dtoh_mb_s = statistics.median(dtoh_samples)
print(f"Pageable 4MiB: HtoD={htod_mb_s:.1f} MB/s DtoD={dtod_mb_s:.1f} MB/s DtoH={dtoh_mb_s:.1f} MB/s PASS")

hp = ctypes.c_void_p()
assert cuda.cuMemAllocHost_v2(ctypes.byref(hp), SZ) == 0
stream = ctypes.c_void_p()
assert cuda.cuStreamCreate(ctypes.byref(stream), 0) == 0
ev0, ev1 = ctypes.c_void_p(), ctypes.c_void_p()
assert cuda.cuEventCreate(ctypes.byref(ev0), 0) == 0
assert cuda.cuEventCreate(ctypes.byref(ev1), 0) == 0
ctypes.memset(hp, 0x5a, SZ)
assert cuda.cuEventRecord(ev0, stream) == 0
assert cuda.cuMemcpyHtoDAsync_v2(d1, hp, SZ, stream) == 0
assert cuda.cuMemcpyDtoHAsync_v2(hp, d1, SZ, stream) == 0
assert cuda.cuEventRecord(ev1, stream) == 0
assert cuda.cuEventSynchronize(ev1) == 0
ms = ctypes.c_float()
assert cuda.cuEventElapsedTime(ctypes.byref(ms), ev0, ev1) == 0
print(f"Pinned Async 4MiB HtoD+DtoH: {ms.value:.3f} ms ({(2*SZ/1e6)/(ms.value/1e3):.1f} MB/s) PASS")

assert cuda.cuEventDestroy_v2(ev0) == 0
assert cuda.cuEventDestroy_v2(ev1) == 0
assert cuda.cuStreamDestroy_v2(stream) == 0
assert cuda.cuMemFreeHost(hp) == 0
assert cuda.cuMemFree_v2(d1) == 0
assert cuda.cuMemFree_v2(d2) == 0
assert cuda.cuCtxDestroy_v2(ctx) == 0
