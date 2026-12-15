#!/usr/bin/env python3
"""CUDA kernel-launch smoke test via ctypes + inline PTX (no toolkit).

Adds two float arrays elementwise on the GK208M, verifies on host.
Kepler (sm_30) PTX target; driver JIT-compiles via cuModuleLoadData.
Run ON the target under timeout.
"""
import ctypes

lib = ctypes.CDLL("/opt/nvidia-470.256.02/lib/libcuda.so.1")

# Explicit prototypes: without them ctypes mishandles the kernel-params
# array (void**) and 64-bit handles.
lib.cuInit.argtypes = [ctypes.c_uint]
lib.cuDeviceGet.argtypes = [ctypes.POINTER(ctypes.c_int), ctypes.c_int]
lib.cuCtxCreate.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_uint, ctypes.c_int]
lib.cuMemAlloc.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_size_t]
lib.cuMemFree.argtypes = [ctypes.c_void_p]
lib.cuMemcpyHtoD.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t]
lib.cuMemcpyDtoH.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t]
lib.cuModuleLoadData.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_char_p]
lib.cuModuleGetFunction.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p, ctypes.c_char_p]
lib.cuModuleUnload.argtypes = [ctypes.c_void_p]
lib.cuLaunchKernel.argtypes = [
    ctypes.c_void_p,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint,
    ctypes.c_uint, ctypes.c_void_p,
    ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p,
]
lib.cuCtxSynchronize.argtypes = []
lib.cuCtxDestroy.argtypes = [ctypes.c_void_p]
for _f in ("cuInit", "cuDeviceGet", "cuCtxCreate", "cuMemAlloc", "cuMemFree",
           "cuMemcpyHtoD", "cuMemcpyDtoH", "cuModuleLoadData",
           "cuModuleGetFunction", "cuModuleUnload", "cuLaunchKernel",
           "cuCtxSynchronize", "cuCtxDestroy"):
    getattr(lib, _f).restype = ctypes.c_int

PTX = """
.version 7.3
.target sm_30
.address_size 64
.visible .entry addk(.param .u64 a_ptr, .param .u64 b_ptr, .param .u64 c_ptr, .param .u32 n)
{
    .reg .f32 %f<4>;
    .reg .u32 %r<5>;
    .reg .u64 %rd<6>;
    .reg .pred %p<2>;
    ld.param.u64 %rd1, [a_ptr];
    ld.param.u64 %rd2, [b_ptr];
    ld.param.u64 %rd3, [c_ptr];
    ld.param.u32 %r1, [n];
    mov.u32 %r2, %ctaid.x;
    mov.u32 %r3, %ntid.x;
    mov.u32 %r4, %tid.x;
    mul.lo.u32 %r2, %r2, %r3;
    add.u32 %r2, %r2, %r4;
    setp.ge.u32 %p1, %r2, %r1;
    @%p1 bra DONE;
    mul.lo.u32 %r4, %r2, 4;
    cvt.u64.u32 %rd4, %r4;
    add.u64 %rd5, %rd1, %rd4;
    ld.global.f32 %f1, [%rd5];
    add.u64 %rd5, %rd2, %rd4;
    ld.global.f32 %f2, [%rd5];
    add.f32 %f3, %f1, %f2;
    add.u64 %rd5, %rd3, %rd4;
    st.global.f32 [%rd5], %f3;
DONE:
    ret;
}
"""


def check(rc, what):
    if rc != 0:
        raise SystemExit(f"FAIL {what}: CUDA error {rc}")


check(lib.cuInit(0), "cuInit")
dev = ctypes.c_int(0)
check(lib.cuDeviceGet(ctypes.byref(dev), 0), "cuDeviceGet")
ctx = ctypes.c_void_p(0)
check(lib.cuCtxCreate(ctypes.byref(ctx), 0, dev), "cuCtxCreate")

n = 1024
a = [float(i) for i in range(n)]
b = [float(1000 - i) for i in range(n)]
arr_t = ctypes.c_float * n
da, db, dc = ctypes.c_void_p(0), ctypes.c_void_p(0), ctypes.c_void_p(0)
for ptr in (ctypes.byref(da), ctypes.byref(db), ctypes.byref(dc)):
    check(lib.cuMemAlloc(ptr, 4 * n), "cuMemAlloc")
check(lib.cuMemcpyHtoD(da, arr_t(*a), 4 * n), "H2D a")
check(lib.cuMemcpyHtoD(db, arr_t(*b), 4 * n), "H2D b")

mod = ctypes.c_void_p(0)
check(lib.cuModuleLoadData(ctypes.byref(mod), PTX.encode()), "cuModuleLoadData(PTX)")
fn = ctypes.c_void_p(0)
check(lib.cuModuleGetFunction(ctypes.byref(fn), mod, b"addk"), "cuModuleGetFunction")

# cuLaunchKernel params point at the argument variables themselves.
pa, pb, pc, pn = da, db, dc, ctypes.c_int(n)
params = (ctypes.c_void_p * 4)(
    ctypes.cast(ctypes.byref(pa), ctypes.c_void_p),
    ctypes.cast(ctypes.byref(pb), ctypes.c_void_p),
    ctypes.cast(ctypes.byref(pc), ctypes.c_void_p),
    ctypes.cast(ctypes.byref(pn), ctypes.c_void_p),
)
check(lib.cuLaunchKernel(fn, (n + 255) // 256, 1, 1, 256, 1, 1, 0, None, params, None),
      "cuLaunchKernel")
check(lib.cuCtxSynchronize(), "cuCtxSynchronize")

out = arr_t()
check(lib.cuMemcpyDtoH(out, dc, 4 * n), "DtoH")
got = list(out)
assert got == [1000.0] * n, f"kernel result mismatch: {got[:8]}"
print(f"kernel addk: {n} elements, all sums = 1000.0 OK")
print("CUDA_KERNEL_PASS")

for ptr in (da, db, dc):
    check(lib.cuMemFree(ptr), "cuMemFree")
check(lib.cuModuleUnload(mod), "cuModuleUnload")
check(lib.cuCtxDestroy(ctx), "cuCtxDestroy")
