import ctypes

cuda = ctypes.CDLL("libcuda.so.1")
assert cuda.cuInit(0) == 0
drv_ver = ctypes.c_int()
assert cuda.cuDriverGetVersion(ctypes.byref(drv_ver)) == 0
cnt = ctypes.c_int()
assert cuda.cuDeviceGetCount(ctypes.byref(cnt)) == 0
print(f"CUDA Driver Version: {drv_ver.value} | Devices: {cnt.value}")

dev = ctypes.c_int()
assert cuda.cuDeviceGet(ctypes.byref(dev), 0) == 0
name = ctypes.create_string_buffer(256)
assert cuda.cuDeviceGetName(name, 256, dev) == 0
total = ctypes.c_size_t()
assert cuda.cuDeviceTotalMem_v2(ctypes.byref(total), dev) == 0
print(f"Device 0: {name.value.decode()} | TotalMem: {total.value} ({total.value >> 20} MiB)")

for attr in range(1, 107):
    v = ctypes.c_int()
    if cuda.cuDeviceGetAttribute(ctypes.byref(v), attr, dev) == 0:
        print(f"  attr[{attr:3d}] = {v.value}")

ctx = ctypes.c_void_p()
assert cuda.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev) == 0
free_b, total_b = ctypes.c_size_t(), ctypes.c_size_t()
assert cuda.cuMemGetInfo_v2(ctypes.byref(free_b), ctypes.byref(total_b)) == 0
print(f"cuMemGetInfo: free={free_b.value >> 20} MiB total={total_b.value >> 20} MiB")
assert cuda.cuCtxDestroy_v2(ctx) == 0
