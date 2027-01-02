import ctypes

cuda = ctypes.CDLL("libcuda.so.1")
assert cuda.cuInit(0) == 0, "cuInit failed"
count = ctypes.c_int()
assert cuda.cuDeviceGetCount(ctypes.byref(count)) == 0
print(f"CUDA device count: {count.value}")
dev = ctypes.c_int()
assert cuda.cuDeviceGet(ctypes.byref(dev), 0) == 0
name = ctypes.create_string_buffer(256)
assert cuda.cuDeviceGetName(name, 256, dev) == 0
mem = ctypes.c_size_t()
assert cuda.cuDeviceTotalMem_v2(ctypes.byref(mem), dev) == 0
major, minor = ctypes.c_int(), ctypes.c_int()
assert cuda.cuDeviceGetAttribute(ctypes.byref(major), 75, dev) == 0
assert cuda.cuDeviceGetAttribute(ctypes.byref(minor), 76, dev) == 0
ctx = ctypes.c_void_p()
assert cuda.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev) == 0
dptr = ctypes.c_ulonglong()
assert cuda.cuMemAlloc_v2(ctypes.byref(dptr), 4096) == 0
buf_in = (ctypes.c_uint32 * 1024)(*range(1024))
buf_out = (ctypes.c_uint32 * 1024)()
assert cuda.cuMemcpyHtoD_v2(dptr, buf_in, 4096) == 0
assert cuda.cuMemcpyDtoH_v2(buf_out, dptr, 4096) == 0
assert list(buf_out) == list(buf_in), "VRAM round-trip mismatch"
assert cuda.cuMemFree_v2(dptr) == 0
assert cuda.cuCtxDestroy_v2(ctx) == 0
print(f"Device 0: {name.value.decode()} | SM {major.value}.{minor.value} | VRAM {mem.value // (1024*1024)} MiB | HtoD/DtoH 4KiB PASS")
