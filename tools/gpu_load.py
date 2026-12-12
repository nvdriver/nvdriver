#!/usr/bin/env python3
"""Pure-FMA CUDA load via libcuda + JIT'd PTX (no nvcc/torch needed). usage: gpu_load.py SECONDS"""
import ctypes as C, glob, os, sys, time

# Health gate from AGENTS.md section 2: never open /dev/nvidia* on a sick driver.
try:
    with open("/proc/sys/kernel/tainted") as f:
        taint = int(f.read().strip())
except (OSError, ValueError) as e:
    sys.exit(f"failed to read /proc/sys/kernel/tainted ({e}): stop")
if taint & 128:
    sys.exit(f"kernel oops taint ({taint}): stop")
for stat_path in glob.glob("/proc/[0-9]*/stat"):
    try:
        st = open(stat_path).read()
        rp = st.rfind(")")
        if rp == -1:
            continue
        comm = st[st.find("(") + 1:rp]
        state = st[rp + 2:rp + 3]
        if state == "D" and (comm.startswith("nv_open_q") or comm.startswith("nvidia")):
            sys.exit(f"D-state {comm} task ({os.path.dirname(stat_path)}): stop")
    except OSError:
        pass

PTX = b"""
.version 8.0
.target sm_86
.address_size 64
.visible .entry spin(.param .u64 out, .param .u32 iters)
{
 .reg .b64 %rd<3>; .reg .b32 %r<6>; .reg .f32 %f<8>; .reg .pred %p1;
 ld.param.u64 %rd1,[out]; ld.param.u32 %r1,[iters];
 mov.u32 %r2,%tid.x; mov.u32 %r3,%ctaid.x; mov.u32 %r4,%ntid.x; mad.lo.s32 %r5,%r3,%r4,%r2;
 cvt.rn.f32.s32 %f1,%r5; mov.f32 %f5,0f3F800001; mov.f32 %f6,0f3F000000;
 mov.f32 %f2,%f1; mov.f32 %f3,%f1; mov.f32 %f4,%f1;
L: fma.rn.f32 %f1,%f1,%f5,%f6; fma.rn.f32 %f2,%f2,%f5,%f6;
 fma.rn.f32 %f3,%f3,%f5,%f6; fma.rn.f32 %f4,%f4,%f5,%f6;
 sub.s32 %r1,%r1,1; setp.ne.s32 %p1,%r1,0; @%p1 bra L;
 add.f32 %f1,%f1,%f2; add.f32 %f3,%f3,%f4; add.f32 %f1,%f1,%f3;
 mul.wide.s32 %rd2,%r5,4; add.s64 %rd1,%rd1,%rd2; st.global.f32 [%rd1],%f1; ret;
}
"""
cu = C.CDLL("libcuda.so.1")
def ck(r, what):
    if r: sys.exit(f"{what} failed: CUresult {r}")
BLOCKS, THREADS = 4096, 256
ck(cu.cuInit(0), "cuInit")
dev, ctx, mod, fn, buf = C.c_int(), C.c_void_p(), C.c_void_p(), C.c_void_p(), C.c_uint64()
ck(cu.cuDeviceGet(C.byref(dev), 0), "cuDeviceGet")
ck(cu.cuCtxCreate_v2(C.byref(ctx), 0, dev), "cuCtxCreate")
ck(cu.cuModuleLoadData(C.byref(mod), PTX), "cuModuleLoadData")
ck(cu.cuModuleGetFunction(C.byref(fn), mod, b"spin"), "cuModuleGetFunction")
ck(cu.cuMemAlloc_v2(C.byref(buf), BLOCKS * THREADS * 4), "cuMemAlloc")
iters = C.c_uint32(200000)
args = (C.c_void_p * 2)(C.cast(C.pointer(buf), C.c_void_p), C.cast(C.pointer(iters), C.c_void_p))
end = time.time() + float(sys.argv[1]); n = 0
while time.time() < end:
    ck(cu.cuLaunchKernel(fn, BLOCKS, 1, 1, THREADS, 1, 1, 0, None, args, None), "launch")
    ck(cu.cuCtxSynchronize(), "sync"); n += 1
print(f"done: {n} launches")
