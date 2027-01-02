#!/usr/bin/env python3
"""sm_30 PTX vector add on the Kepler GPU: c[i] = a[i] + b[i] for 4096 floats.

With KEPLER_BDF set, also read the SM exception report mask of GPC0/TPC0 while
the context is live (read-only BAR0 access through sudo).
"""
import ctypes
import os
import subprocess

# Per-TPC instance of broadcast register 0x419eac.
TPC0_REPORT_MASK = 0x5046AC
READ_BAR0 = """
import ctypes, mmap, sys
with open(f"/sys/bus/pci/devices/{sys.argv[1]}/resource0", "r+b", buffering=0) as f:
    bar0 = mmap.mmap(f.fileno(), 0x1000000)
    print(f"{ctypes.c_uint32.from_buffer(bar0, int(sys.argv[2], 0)).value:#010x}")
"""

PTX = b"""
.version 6.0
.target sm_30
.address_size 64

.visible .entry vecadd(.param .u64 pa, .param .u64 pb, .param .u64 pc)
{
    .reg .u32 %r<3>;
    .reg .u64 %rd<7>;
    .reg .f32 %f<3>;

    ld.param.u64 %rd0, [pa];
    ld.param.u64 %rd1, [pb];
    ld.param.u64 %rd2, [pc];
    mov.u32 %r0, %tid.x;
    mov.u32 %r1, %ctaid.x;
    mad.lo.u32 %r2, %r1, 256, %r0;
    mul.wide.u32 %rd3, %r2, 4;
    add.u64 %rd4, %rd0, %rd3;
    add.u64 %rd5, %rd1, %rd3;
    add.u64 %rd6, %rd2, %rd3;
    ld.global.f32 %f0, [%rd4];
    ld.global.f32 %f1, [%rd5];
    add.f32 %f2, %f0, %f1;
    st.global.f32 [%rd6], %f2;
    ret;
}
\0"""

N = 4096
cuda = ctypes.CDLL("libcuda.so.1")


def check(name, *args):
    rc = getattr(cuda, name)(*args)
    if rc != 0:
        raise SystemExit(f"FAIL {name} rc={rc}")


check("cuInit", 0)
dev, ctx = ctypes.c_int(), ctypes.c_void_p()
check("cuDeviceGet", ctypes.byref(dev), 0)
check("cuCtxCreate_v2", ctypes.byref(ctx), 0, dev)
mod, fn = ctypes.c_void_p(), ctypes.c_void_p()
check("cuModuleLoadData", ctypes.byref(mod), PTX)
check("cuModuleGetFunction", ctypes.byref(fn), mod, b"vecadd")

size = ctypes.c_size_t(N * 4)
a, b, c = (ctypes.c_uint64() for _ in range(3))
for d in (a, b, c):
    check("cuMemAlloc_v2", ctypes.byref(d), size)
ha = (ctypes.c_float * N)(*range(N))
hb = (ctypes.c_float * N)(*(3 * i + 1 for i in range(N)))
hc = (ctypes.c_float * N)()
check("cuMemcpyHtoD_v2", a, ha, size)
check("cuMemcpyHtoD_v2", b, hb, size)
# Zero c first: every expected value is at least 1, so stale memory cannot pass as a result.
check("cuMemsetD8_v2", c, 0, size)

params = (ctypes.c_void_p * 3)(*(ctypes.addressof(d) for d in (a, b, c)))
check("cuLaunchKernel", fn, N // 256, 1, 1, 256, 1, 1, 0, None, params, None)
check("cuCtxSynchronize")
check("cuMemcpyDtoH_v2", hc, c, size)

bdf = os.environ.get("KEPLER_BDF")
if bdf:
    value = subprocess.run(
        ["sudo", "-n", "python3", "-c", READ_BAR0, bdf, str(TPC0_REPORT_MASK)],
        check=True, capture_output=True, text=True).stdout.strip()
    print(f"SM report mask (0x{TPC0_REPORT_MASK:06x}) = {value}")

bad = sum(1 for i in range(N) if hc[i] != 4 * i + 1)
if bad:
    raise SystemExit(f"FAIL {bad} of {N} elements wrong")
for d in (a, b, c):
    check("cuMemFree_v2", d)
check("cuModuleUnload", mod)
check("cuCtxDestroy_v2", ctx)
print(f"PASS sm_30 vecadd: {N} floats verified, c[{N - 1}]={hc[N - 1]}")
