#!/usr/bin/env python3
"""GA10x+ (AD106M / sm_89 and friends) core parity suite for QEMU/KVM VFIO guests.

Self-contained (Python 3 + ctypes, PTX JIT, no nvcc).  Loads libcuda.so.1 and
libnvidia-ml.so.1 from the dynamic loader path (LD_LIBRARY_PATH, normally
/repo/target/stock-580.178.04/userspace in tools/vm/run_vfio_guest.py guests)
and checks, against whichever driver owns the GPU:

  nvml_*      NVML identity/PCI/PCIe/memory/clocks/pstate/util/fan/thermal/power
              telemetry plus SetPowerManagementLimit round trip (original restored)
  cuda_*      vec_add + FP64/INT32 + warp shuffle, pinned memory + multi-stream +
              events, stream-ordered alloc, managed memory + advise + prefetch,
              CUDA graph capture/replay/update, VMM, cross-process IPC (memory + event)
  rc_*        Xid-31 style illegal-address kernel in a child (cuCtxSynchronize must
              return 700), then fresh-process and surviving-parent compute
  hwmon_*     /sys/class/hwmon/hwmon*(name == nvdriver) channels
  proc_*      /proc/driver/nvidia/version and gpus/<bdf>/power (fresh proc mount when
              the guest bind-mounts a stub over /proc/driver)
  pm_*        (--test-pm-suspend) pm_test=devices + freeze/mem via rtcwake, then
              GPU/CUDA/hwmon re-verification

Prints GA10X_CORE_PARITY_PASS and exits 0 only if every non-optional check passes.
SKIP means the capability is absent (NOT_SUPPORTED, missing symbol, no PM support).
"""
import argparse
import array
import ctypes
import glob
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import traceback

DEFAULT_LIB_DIRS = ("/repo/target/stock-580.178.04/userspace", "/usr/lib/x86_64-linux-gnu", "/usr/lib64")
ILLEGAL_VA = 0xDEADBEEF0000
CUDA_ERROR_ILLEGAL_ADDRESS = 700
CUDA_ERROR_NOT_SUPPORTED = 801
NVML_NOT_SUPPORTED = 3
NVML_FUNCTION_NOT_FOUND = 13


class Skip(Exception):
    pass


def pm_tmp_dir(create=False):
    env_dir = os.environ.get("GA10X_PM_TMPDIR")
    if env_dir:
        return env_dir
    if create:
        dst = tempfile.mkdtemp(prefix="ga10x-pm-", dir="/tmp")
        os.chmod(dst, 0o700)
        os.environ["GA10X_PM_TMPDIR"] = dst
        return dst
    return None


def load_lib(name):
    if os.environ.get("GA10X_RAM_STAGED") == "1":
        dst = pm_tmp_dir()
        if dst:
            staged = os.path.join(dst, name)
            if os.path.exists(staged):
                return ctypes.CDLL(staged)
    try:
        return ctypes.CDLL(name)
    except OSError as first:
        for d in os.environ.get("LD_LIBRARY_PATH", "").split(":") + list(DEFAULT_LIB_DIRS):
            p = os.path.join(d, name) if d else ""
            if p and os.path.exists(p):
                return ctypes.CDLL(p)
        raise first


# ----------------------------------------------------------------------------- CUDA
class CudaError(RuntimeError):
    def __init__(self, name, rc, msg):
        super().__init__(f"{name} failed: CUresult={rc} ({msg})")
        self.rc = rc


class CU:
    def __init__(self):
        self.lib = load_lib("libcuda.so.1")

    def has(self, name):
        return hasattr(self.lib, name)

    def raw(self, name, *args):
        return getattr(self.lib, name)(*args)

    def call(self, name, *args):
        rc = self.raw(name, *args)
        if rc:
            p = ctypes.c_char_p()
            self.lib.cuGetErrorName(rc, ctypes.byref(p))
            raise CudaError(name, rc, p.value.decode() if p.value else "?")
        return rc


def ptx_header_for_sm(maj, mn):
    sm = (maj, mn)
    if sm <= (7, 5):
        return "6.5", f"sm_{maj}{mn}"
    if sm == (8, 0):
        return "7.0", "sm_80"
    if sm <= (8, 6):
        return "7.5", f"sm_{maj}{mn}"
    if sm == (8, 7):
        return "7.6", "sm_87"
    if sm <= (9, 0):
        return "7.8", f"sm_{maj}{mn}"
    if sm == (10, 0):
        return "8.6", "sm_100"
    if sm == (12, 0):
        return "8.7", "sm_120"
    return "7.8", "sm_90"


PTX = r"""
.version @VER@
.target @TGT@
.address_size 64

.visible .entry vec_add(.param .u64 pa, .param .u64 pb, .param .u64 pc, .param .u32 pn)
{
    .reg .pred %p<2>; .reg .b32 %r<6>; .reg .f32 %f<4>; .reg .b64 %rd<8>;
    mov.u32 %r1, %ctaid.x; mov.u32 %r2, %ntid.x; mov.u32 %r3, %tid.x;
    mad.lo.s32 %r4, %r1, %r2, %r3;
    ld.param.u32 %r5, [pn];
    setp.ge.u32 %p1, %r4, %r5;
    @%p1 bra DA;
    ld.param.u64 %rd1, [pa]; ld.param.u64 %rd2, [pb]; ld.param.u64 %rd3, [pc];
    mul.wide.u32 %rd4, %r4, 4;
    add.s64 %rd5, %rd1, %rd4; add.s64 %rd6, %rd2, %rd4; add.s64 %rd7, %rd3, %rd4;
    ld.global.f32 %f1, [%rd5]; ld.global.f32 %f2, [%rd6];
    add.f32 %f3, %f1, %f2;
    st.global.f32 [%rd7], %f3;
DA:
    ret;
}

// pd[i] = i*1.5+0.5 (fma.rn.f64);  pi[i] = ((i*i) ^ 0x5bd1e995) + i  (u32 wrap)
.visible .entry mix(.param .u64 pdo, .param .u64 pio, .param .u32 pn)
{
    .reg .pred %p<2>; .reg .b32 %r<8>; .reg .f64 %fd<4>; .reg .b64 %rd<8>;
    mov.u32 %r1, %ctaid.x; mov.u32 %r2, %ntid.x; mov.u32 %r3, %tid.x;
    mad.lo.s32 %r4, %r1, %r2, %r3;
    ld.param.u32 %r5, [pn];
    setp.ge.u32 %p1, %r4, %r5;
    @%p1 bra DB;
    ld.param.u64 %rd1, [pdo]; ld.param.u64 %rd2, [pio];
    cvt.rn.f64.u32 %fd1, %r4;
    mov.f64 %fd2, 0d3FF8000000000000;
    mov.f64 %fd3, 0d3FE0000000000000;
    fma.rn.f64 %fd1, %fd1, %fd2, %fd3;
    mul.wide.u32 %rd3, %r4, 8; add.s64 %rd4, %rd1, %rd3;
    st.global.f64 [%rd4], %fd1;
    mul.lo.u32 %r6, %r4, %r4;
    xor.b32 %r6, %r6, 0x5bd1e995;
    add.u32 %r6, %r6, %r4;
    mul.wide.u32 %rd5, %r4, 4; add.s64 %rd6, %rd2, %rd5;
    st.global.u32 [%rd6], %r6;
DB:
    ret;
}

// out[tid] = sum of tid over the warp (xor butterfly)
.visible .entry shfl_sum(.param .u64 po)
{
    .reg .b32 %r<8>; .reg .b64 %rd<4>;
    mov.u32 %r1, %tid.x;
    mov.u32 %r2, %r1;
    shfl.sync.bfly.b32 %r3, %r2, 16, 0x1f, 0xffffffff; add.u32 %r2, %r2, %r3;
    shfl.sync.bfly.b32 %r3, %r2, 8, 0x1f, 0xffffffff;  add.u32 %r2, %r2, %r3;
    shfl.sync.bfly.b32 %r3, %r2, 4, 0x1f, 0xffffffff;  add.u32 %r2, %r2, %r3;
    shfl.sync.bfly.b32 %r3, %r2, 2, 0x1f, 0xffffffff;  add.u32 %r2, %r2, %r3;
    shfl.sync.bfly.b32 %r3, %r2, 1, 0x1f, 0xffffffff;  add.u32 %r2, %r2, %r3;
    ld.param.u64 %rd1, [po];
    mul.wide.u32 %rd2, %r1, 4; add.s64 %rd3, %rd1, %rd2;
    st.global.u32 [%rd3], %r2;
    ret;
}

.visible .entry inc_u32(.param .u64 pp, .param .u32 pn)
{
    .reg .pred %p<2>; .reg .b32 %r<8>; .reg .b64 %rd<5>;
    mov.u32 %r1, %ctaid.x; mov.u32 %r2, %ntid.x; mov.u32 %r3, %tid.x;
    mad.lo.s32 %r4, %r1, %r2, %r3;
    ld.param.u32 %r5, [pn];
    setp.ge.u32 %p1, %r4, %r5;
    @%p1 bra DC;
    ld.param.u64 %rd1, [pp];
    mul.wide.u32 %rd2, %r4, 4; add.s64 %rd3, %rd1, %rd2;
    ld.global.u32 %r6, [%rd3];
    add.u32 %r6, %r6, 1;
    st.global.u32 [%rd3], %r6;
DC:
    ret;
}

.visible .entry bad_write(.param .u64 pbad)
{
    .reg .b32 %r<2>; .reg .b64 %rd<2>;
    ld.param.u64 %rd1, [pbad];
    mov.u32 %r1, 0xDEADBEEF;
    st.global.u32 [%rd1], %r1;
    ret;
}
"""


class CuMemLocation(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("id", ctypes.c_int)]


class CuMemAllocationProp(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("requestedHandleTypes", ctypes.c_int),
                ("location", CuMemLocation), ("win32HandleMetaData", ctypes.c_void_p),
                ("allocFlags", ctypes.c_ubyte * 16)]


class CuMemAccessDesc(ctypes.Structure):
    _fields_ = [("location", CuMemLocation), ("flags", ctypes.c_int)]


class IpcHandle(ctypes.Structure):
    _fields_ = [("reserved", ctypes.c_uint8 * 64)]


def ipc_handle_from_bytes(raw):
    h = IpcHandle()
    ctypes.memmove(ctypes.byref(h), raw, 64)
    return h


def u64(v):
    return ctypes.c_uint64(v)


def sz(v):
    return ctypes.c_size_t(v)


class Gpu:
    """One CUDA context on device 0 plus the JIT-ed test module."""

    def __init__(self):
        self.cu = CU()
        c = self.cu
        c.call("cuInit", 0)
        self.dev = ctypes.c_int()
        c.call("cuDeviceGet", ctypes.byref(self.dev), 0)
        mj, mn = ctypes.c_int(), ctypes.c_int()
        c.call("cuDeviceGetAttribute", ctypes.byref(mj), 75, self.dev)
        c.call("cuDeviceGetAttribute", ctypes.byref(mn), 76, self.dev)
        self.sm = (mj.value, mn.value)
        nb = ctypes.create_string_buffer(256)
        c.call("cuDeviceGetName", nb, 256, self.dev)
        self.name = nb.value.decode()
        self.ctx = ctypes.c_void_p()
        c.call("cuCtxCreate_v2", ctypes.byref(self.ctx), 0, self.dev)
        ver, tgt = ptx_header_for_sm(*self.sm)
        self.ptx = PTX.replace("@VER@", ver).replace("@TGT@", tgt).encode("ascii") + b"\0"
        self.mod = ctypes.c_void_p()
        c.call("cuModuleLoadData", ctypes.byref(self.mod), self.ptx)
        self._fn = {}

    def fn(self, name):
        if name not in self._fn:
            f = ctypes.c_void_p()
            self.cu.call("cuModuleGetFunction", ctypes.byref(f), self.mod, name.encode())
            self._fn[name] = f
        return self._fn[name]

    def alloc(self, n):
        d = ctypes.c_uint64()
        self.cu.call("cuMemAlloc_v2", ctypes.byref(d), sz(n))
        return d

    def free(self, d):
        self.cu.call("cuMemFree_v2", d)

    def h2d(self, d, data):
        buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
        self.cu.call("cuMemcpyHtoD_v2", d, buf, sz(len(data)))

    def d2h(self, d, n):
        buf = ctypes.create_string_buffer(n)
        self.cu.call("cuMemcpyDtoH_v2", buf, d, sz(n))
        return buf.raw

    def launch(self, name, grid, block, stream, *vals):
        arr = (ctypes.c_void_p * len(vals))(*[ctypes.addressof(v) for v in vals])
        self.cu.call("cuLaunchKernel", self.fn(name), grid, 1, 1, block, 1, 1, 0, stream, arr, None)

    def sync(self):
        self.cu.call("cuCtxSynchronize")

    def close(self):
        self.cu.raw("cuCtxDestroy_v2", self.ctx)


def vec_add_check(g, n=65536):
    a = array.array("f", [float(i % 97) for i in range(n)])
    b = array.array("f", [float((i * 3) % 89) for i in range(n)])
    da, db, dc = g.alloc(n * 4), g.alloc(n * 4), g.alloc(n * 4)
    g.h2d(da, a.tobytes())
    g.h2d(db, b.tobytes())
    g.launch("vec_add", n // 256, 256, None, da, db, dc, ctypes.c_uint32(n))
    g.sync()
    c = array.array("f")
    c.frombytes(g.d2h(dc, n * 4))
    for d in (da, db, dc):
        g.free(d)
    bad = [i for i in range(n) if c[i] != a[i] + b[i]]
    if bad:
        raise RuntimeError(f"vec_add mismatch at {len(bad)} of {n} elements, first idx {bad[0]}: got {c[bad[0]]} want {a[bad[0]] + b[bad[0]]}")
    return f"n={n}"


# ----------------------------------------------------------------------------- CUDA checks
def check_vec_add(g):
    return vec_add_check(g)


def check_fp64_int32_shfl(g):
    n = 4096
    dd, di = g.alloc(n * 8), g.alloc(n * 4)
    g.launch("mix", n // 256, 256, None, dd, di, ctypes.c_uint32(n))
    g.sync()
    fd = array.array("d")
    fd.frombytes(g.d2h(dd, n * 8))
    iv = array.array("I")
    iv.frombytes(g.d2h(di, n * 4))
    g.free(dd)
    g.free(di)
    M = 0xFFFFFFFF
    for i in range(n):
        wd = i * 1.5 + 0.5
        wi = ((((i * i) & M) ^ 0x5BD1E995) + i) & M
        if fd[i] != wd or iv[i] != wi:
            raise RuntimeError(f"mix mismatch at {i}: f64 {fd[i]!r} want {wd!r}; u32 {iv[i]:#x} want {wi:#x}")
    do = g.alloc(64 * 4)
    g.launch("shfl_sum", 1, 64, None, do)
    g.sync()
    sv = struct.unpack("<64I", g.d2h(do, 256))
    g.free(do)
    for t in range(64):
        want = 496 + 1024 * (t // 32)
        if sv[t] != want:
            raise RuntimeError(f"shfl.sync.bfly mismatch tid={t}: got {sv[t]} want {want}")
    return "fp64 fma, int32, shfl.sync.bfly.b32"


def _cleanup_cuda(cleanup_errors, c, fn, *args):
    try:
        rc = c.raw(fn, *args)
        if rc:
            cleanup_errors.append(f"{fn} rc={rc}")
    except Exception as e:
        cleanup_errors.append(f"{fn} raised {e}")


def check_streams_pinned(g):
    c, n, S = g.cu, 1024, 4
    nb = n * 4
    streams, evs, d, src, dst = [], [], [], [], []
    big, pin_big, final = None, None, None
    try:
        for s in range(S):
            st = ctypes.c_void_p()
            c.call("cuStreamCreate", ctypes.byref(st), 1)  # CU_STREAM_NON_BLOCKING
            streams.append(st)
            ev = ctypes.c_void_p()
            c.call("cuEventCreate", ctypes.byref(ev), 0)
            evs.append(ev)
            d.append(g.alloc(nb))
            for lst in (src, dst):
                p = ctypes.c_void_p()
                c.call("cuMemHostAlloc", ctypes.byref(p), sz(nb), ctypes.c_uint(0))
                lst.append(p)
            ctypes.memmove(src[s], struct.pack(f"<{n}I", *[i + s * 1000 for i in range(n)]), nb)
            ctypes.memset(dst[s], 0, nb)
        big = g.alloc(nb * S)
        pin_big = ctypes.c_void_p()
        c.call("cuMemHostAlloc", ctypes.byref(pin_big), sz(nb * S), ctypes.c_uint(0))
        for s in range(S):
            c.call("cuMemcpyHtoDAsync_v2", d[s], src[s], sz(nb), streams[s])
            g.launch("inc_u32", n // 256, 256, streams[s], d[s], ctypes.c_uint32(n))
            c.call("cuEventRecord", evs[s], streams[s])
            c.call("cuMemcpyDtoHAsync_v2", dst[s], d[s], sz(nb), streams[s])
        final = ctypes.c_void_p()
        c.call("cuStreamCreate", ctypes.byref(final), 1)
        for s in range(S):  # cross-stream dependency through events
            c.call("cuStreamWaitEvent", final, evs[s], ctypes.c_uint(0))
            c.call("cuMemcpyDtoDAsync_v2", u64(big.value + s * nb), d[s], sz(nb), final)
        c.call("cuMemcpyDtoHAsync_v2", pin_big, big, sz(nb * S), final)
        for st in streams + [final]:
            c.call("cuStreamSynchronize", st)
        ms = ctypes.c_float()
        c.call("cuEventElapsedTime", ctypes.byref(ms), evs[0], evs[S - 1])
        allw = struct.unpack(f"<{n * S}I", ctypes.string_at(pin_big, nb * S))
        for s in range(S):
            want = [i + s * 1000 + 1 for i in range(n)]
            if list(struct.unpack(f"<{n}I", ctypes.string_at(dst[s], nb))) != want:
                raise RuntimeError(f"stream {s}: async D2H result mismatch")
            if list(allw[s * n:(s + 1) * n]) != want:
                raise RuntimeError(f"stream {s}: D2D gather result mismatch")
        return f"{S} streams, event_ms={ms.value:.3f}"
    finally:
        cleanup_errors = []
        for st in ([final] if final is not None else []) + streams:
            _cleanup_cuda(cleanup_errors, c, "cuStreamSynchronize", st)
            _cleanup_cuda(cleanup_errors, c, "cuStreamDestroy_v2", st)
        for ev in evs:
            _cleanup_cuda(cleanup_errors, c, "cuEventDestroy_v2", ev)
        for p in src + dst + ([pin_big] if pin_big is not None and pin_big.value else []):
            _cleanup_cuda(cleanup_errors, c, "cuMemFreeHost", p)
        for dbuf in d + ([big] if big is not None else []):
            try:
                g.free(dbuf)
            except Exception as e:
                cleanup_errors.append(f"free raised {e}")
        if cleanup_errors and sys.exc_info()[0] is None:
            raise RuntimeError(f"cleanup failed: {'; '.join(cleanup_errors)}")


def check_async_alloc(g):
    c = g.cu
    if not (c.has("cuMemAllocAsync") and c.has("cuMemFreeAsync")):
        raise Skip("cuMemAllocAsync/cuMemFreeAsync not exported by this libcuda")
    n = 4096
    st = ctypes.c_void_p()
    c.call("cuStreamCreate", ctypes.byref(st), 1)
    p = None
    pin = None
    try:
        alloc_p = ctypes.c_uint64()
        rc = c.raw("cuMemAllocAsync", ctypes.byref(alloc_p), sz(n * 4), st)
        if rc == CUDA_ERROR_NOT_SUPPORTED:
            raise Skip("stream-ordered allocator not supported (CUDA_ERROR_NOT_SUPPORTED)")
        if rc:
            raise CudaError("cuMemAllocAsync", rc, "unexpected")
        p = alloc_p
        c.call("cuMemsetD32Async", p, ctypes.c_uint(41), sz(n), st)
        g.launch("inc_u32", n // 256, 256, st, p, ctypes.c_uint32(n))
        pin_p = ctypes.c_void_p()
        c.call("cuMemHostAlloc", ctypes.byref(pin_p), sz(n * 4), ctypes.c_uint(0))
        pin = pin_p
        c.call("cuMemcpyDtoHAsync_v2", pin, p, sz(n * 4), st)
        c.call("cuMemFreeAsync", p, st)
        p = None
        c.call("cuStreamSynchronize", st)
        vals = set(struct.unpack(f"<{n}I", ctypes.string_at(pin, n * 4)))
        if vals != {42}:
            raise RuntimeError(f"cuMemAllocAsync buffer wrong: distinct values {sorted(vals)[:4]} want {{42}}")
        return "alloc/memset/kernel/D2H/free all stream-ordered"
    finally:
        cleanup_errors = []
        if p is not None:
            _cleanup_cuda(cleanup_errors, c, "cuMemFreeAsync", p, st)
        _cleanup_cuda(cleanup_errors, c, "cuStreamSynchronize", st)
        if pin is not None and pin.value:
            _cleanup_cuda(cleanup_errors, c, "cuMemFreeHost", pin)
        _cleanup_cuda(cleanup_errors, c, "cuStreamDestroy_v2", st)
        if cleanup_errors and sys.exc_info()[0] is None:
            raise RuntimeError(f"cleanup failed: {'; '.join(cleanup_errors)}")


def check_managed(g):
    c = g.cu
    n = 65536
    nb = n * 4
    ptrs = [ctypes.c_uint64() for _ in range(3)]
    for p in ptrs:
        c.call("cuMemAllocManaged", ctypes.byref(p), sz(nb), ctypes.c_uint(1))
    pa, pb, pc = ptrs
    A = (ctypes.c_float * n).from_address(pa.value)
    B = (ctypes.c_float * n).from_address(pb.value)
    for i in range(n):
        A[i] = float(i % 97)
        B[i] = float((i * 3) % 89)
    notes = []

    def soft(rc, what):
        if rc == CUDA_ERROR_NOT_SUPPORTED:
            notes.append(f"{what}=NOT_SUPPORTED")
        elif rc:
            raise CudaError(what, rc, "unexpected")

    dev_loc = CuMemLocation(1, g.dev.value)
    cpu_loc = CuMemLocation(2, 0)
    if c.has("cuMemAdvise_v2"):
        soft(c.raw("cuMemAdvise_v2", pa, sz(nb), 1, dev_loc), "advise READ_MOSTLY")
        soft(c.raw("cuMemAdvise_v2", pc, sz(nb), 3, dev_loc), "advise PREFERRED_LOCATION")
    else:
        soft(c.raw("cuMemAdvise", pa, sz(nb), 1, g.dev), "advise READ_MOSTLY")
        soft(c.raw("cuMemAdvise", pc, sz(nb), 3, g.dev), "advise PREFERRED_LOCATION")
    st = ctypes.c_void_p()
    c.call("cuStreamCreate", ctypes.byref(st), 1)

    def prefetch(p, to_dev):
        if c.has("cuMemPrefetchAsync_v2"):
            return c.raw("cuMemPrefetchAsync_v2", p, sz(nb), dev_loc if to_dev else cpu_loc, ctypes.c_uint(0), st)
        return c.raw("cuMemPrefetchAsync", p, sz(nb), ctypes.c_int(g.dev.value if to_dev else -1), st)

    for p in ptrs:
        soft(prefetch(p, True), "prefetch->GPU")
    g.launch("vec_add", n // 256, 256, st, pa, pb, pc, ctypes.c_uint32(n))
    g.launch("inc_u32", n // 256, 256, st, pb, ctypes.c_uint32(n))  # GPU write into B (bits of float; checked separately)
    soft(prefetch(pc, False), "prefetch->CPU")
    c.call("cuStreamSynchronize", st)
    C = (ctypes.c_float * n).from_address(pc.value)
    for i in (0, 1, 1234, n // 2, n - 1):
        want = float(i % 97) + float((i * 3) % 89)
        if C[i] != want:
            raise RuntimeError(f"managed vec_add mismatch at {i}: got {C[i]} want {want}")
    Bw = (ctypes.c_uint32 * n).from_address(pb.value)
    b0 = struct.unpack("<I", struct.pack("<f", float((5 * 3) % 89)))[0] + 1
    if Bw[5] != b0:
        raise RuntimeError(f"managed GPU write not visible to CPU: got {Bw[5]:#x} want {b0:#x}")
    c.call("cuStreamDestroy_v2", st)
    for p in ptrs:
        g.free(p)
    return "advise/prefetch " + (", ".join(notes) if notes else "ok")


def check_graph(g):
    c, n = g.cu, 1024
    bufs = [g.alloc(n * 4), g.alloc(n * 4)]
    for b in bufs:
        g.h2d(b, bytes(n * 4))
    st = ctypes.c_void_p()
    c.call("cuStreamCreate", ctypes.byref(st), 1)

    def capture(buf):
        c.call("cuStreamBeginCapture_v2", st, 0)  # GLOBAL
        g.launch("inc_u32", n // 256, 256, st, buf, ctypes.c_uint32(n))
        gr = ctypes.c_void_p()
        c.call("cuStreamEndCapture", st, ctypes.byref(gr))
        return gr

    g1 = capture(bufs[0])
    ex = ctypes.c_void_p()
    c.call("cuGraphInstantiateWithFlags", ctypes.byref(ex), g1, ctypes.c_ulonglong(0))
    for _ in range(5):
        c.call("cuGraphLaunch", ex, st)
    c.call("cuStreamSynchronize", st)
    if set(struct.unpack(f"<{n}I", g.d2h(bufs[0], n * 4))) != {5}:
        raise RuntimeError("graph 5x replay: buffer A != 5")
    note = "5x replay ok"
    g2 = capture(bufs[1])
    info = ctypes.create_string_buffer(64)
    if c.has("cuGraphExecUpdate_v2"):
        rc = c.raw("cuGraphExecUpdate_v2", ex, g2, info)
        res = struct.unpack("<i", info.raw[:4])[0]
    elif c.has("cuGraphExecUpdate"):
        node = ctypes.c_void_p()
        res_c = ctypes.c_int()
        rc = c.raw("cuGraphExecUpdate", ex, g2, ctypes.byref(node), ctypes.byref(res_c))
        res = res_c.value
    else:
        rc, res = None, None
    if rc is None:
        note += ", update skipped (no cuGraphExecUpdate)"
    else:
        if rc or res:
            raise RuntimeError(f"cuGraphExecUpdate rc={rc} updateResult={res}")
        c.call("cuGraphLaunch", ex, st)
        c.call("cuStreamSynchronize", st)
        a = set(struct.unpack(f"<{n}I", g.d2h(bufs[0], n * 4)))
        b = set(struct.unpack(f"<{n}I", g.d2h(bufs[1], n * 4)))
        if a != {5} or b != {1}:
            raise RuntimeError(f"graph update relaunch wrong: A={sorted(a)[:3]} want 5, B={sorted(b)[:3]} want 1")
        note += ", exec update + relaunch ok"
    c.call("cuGraphExecDestroy", ex)
    c.call("cuGraphDestroy", g1)
    c.call("cuGraphDestroy", g2)
    c.call("cuStreamDestroy_v2", st)
    for b in bufs:
        g.free(b)
    return note


def check_vmm(g):
    c = g.cu
    prop = CuMemAllocationProp()
    prop.type = 1  # PINNED
    prop.location = CuMemLocation(1, g.dev.value)
    gran = ctypes.c_size_t()
    c.call("cuMemGetAllocationGranularity", ctypes.byref(gran), ctypes.byref(prop), 0)
    size = max(gran.value, 2 << 20)
    h = ctypes.c_uint64()
    c.call("cuMemCreate", ctypes.byref(h), sz(size), ctypes.byref(prop), ctypes.c_ulonglong(0))
    va = ctypes.c_uint64()
    c.call("cuMemAddressReserve", ctypes.byref(va), sz(size), sz(gran.value), u64(0), ctypes.c_ulonglong(0))
    c.call("cuMemMap", va, sz(size), sz(0), h, ctypes.c_ulonglong(0))
    acc = CuMemAccessDesc(CuMemLocation(1, g.dev.value), 3)
    c.call("cuMemSetAccess", va, sz(size), ctypes.byref(acc), sz(1))
    n = 1024
    g.h2d(va, struct.pack(f"<{n}I", *range(n)))
    g.launch("inc_u32", n // 256, 256, None, va, ctypes.c_uint32(n))
    g.sync()
    ok = list(struct.unpack(f"<{n}I", g.d2h(va, n * 4))) == [i + 1 for i in range(n)]
    c.call("cuMemUnmap", va, sz(size))
    c.call("cuMemRelease", h)
    c.call("cuMemAddressFree", va, sz(size))
    if not ok:
        raise RuntimeError("VMM mapped buffer: kernel write/readback mismatch")
    return f"granularity={gran.value >> 10}KiB size={size >> 20}MiB"


def run_child(args, timeout=120):
    if os.environ.get("GA10X_RAM_STAGED") == "1":
        dst = pm_tmp_dir()
        if dst:
            ld = os.path.join(dst, "ld-linux-x86-64.so.2")
            prefix = [ld, "--inhibit-cache", "--library-path", dst] if os.path.exists(ld) else []
            cmd = prefix + [sys.executable, "-S", os.path.abspath(__file__), "--child"] + args
            return subprocess.run(cmd, cwd="/tmp", capture_output=True, text=True, timeout=timeout)
    return subprocess.run([sys.executable, os.path.abspath(__file__), "--child"] + args,
                          capture_output=True, text=True, timeout=timeout)


def tail(cp):
    return ((cp.stdout or "") + (cp.stderr or "")).strip()[-800:]


def check_ipc(g):
    c, n = g.cu, 1024
    d = g.alloc(n * 4)
    g.h2d(d, struct.pack(f"<{n}I", *[i * 7 + 3 for i in range(n)]))
    mh = IpcHandle()
    c.call("cuIpcGetMemHandle", ctypes.byref(mh), d)
    ev = ctypes.c_void_p()
    c.call("cuEventCreate", ctypes.byref(ev), ctypes.c_uint(0x6))  # INTERPROCESS | DISABLE_TIMING
    eh = IpcHandle()
    c.call("cuIpcGetEventHandle", ctypes.byref(eh), ev)
    c.call("cuEventRecord", ev, None)
    c.call("cuEventSynchronize", ev)
    cp = run_child(["ipc", "--mem-handle", bytes(mh.reserved).hex(), "--evt-handle", bytes(eh.reserved).hex()])
    if cp.returncode != 0 or "IPC_CHILD_OK" not in cp.stdout:
        raise RuntimeError(f"IPC child failed rc={cp.returncode}: {tail(cp)}")
    got = list(struct.unpack(f"<{n}I", g.d2h(d, n * 4)))
    if got != [i * 7 + 4 for i in range(n)]:
        raise RuntimeError("parent did not observe the child's write through the IPC mapping")
    c.call("cuEventDestroy_v2", ev)
    g.free(d)
    return "cuIpcGet/OpenMemHandle + Get/OpenEventHandle across child"


def check_rc_fault_and_recovery(g):
    cp = run_child(["rc-fault"], timeout=180)
    if cp.returncode != 0 or "RC_FAULT_700" not in cp.stdout:
        raise RuntimeError(f"fault child did not get CUDA_ERROR_ILLEGAL_ADDRESS(700) cleanly: rc={cp.returncode}: {tail(cp)}")
    cp2 = run_child(["vec-add"])
    if cp2.returncode != 0 or "VEC_ADD_CHILD_OK" not in cp2.stdout:
        raise RuntimeError(f"fresh process vec_add after Xid31 failed rc={cp2.returncode}: {tail(cp2)}")
    vec_add_check(g)  # long-lived parent context must be unaffected by another process's RC
    return "child 700 -> fresh process ok -> parent context ok"


# ----------------------------------------------------------------------------- NVML
class NvmlPci(ctypes.Structure):
    _fields_ = [("busIdLegacy", ctypes.c_char * 16), ("domain", ctypes.c_uint), ("bus", ctypes.c_uint),
                ("device", ctypes.c_uint), ("pciDeviceId", ctypes.c_uint), ("pciSubSystemId", ctypes.c_uint),
                ("busId", ctypes.c_char * 32)]


class NvmlMem(ctypes.Structure):
    _fields_ = [("total", ctypes.c_ulonglong), ("free", ctypes.c_ulonglong), ("used", ctypes.c_ulonglong)]


class NvmlMem2(ctypes.Structure):
    _fields_ = [("version", ctypes.c_uint), ("total", ctypes.c_ulonglong), ("reserved", ctypes.c_ulonglong),
                ("free", ctypes.c_ulonglong), ("used", ctypes.c_ulonglong)]


class NvmlBar1(ctypes.Structure):
    _fields_ = [("total", ctypes.c_ulonglong), ("free", ctypes.c_ulonglong), ("used", ctypes.c_ulonglong)]


class NvmlUtil(ctypes.Structure):
    _fields_ = [("gpu", ctypes.c_uint), ("memory", ctypes.c_uint)]


class NvmlError(RuntimeError):
    def __init__(self, name, rc, msg):
        super().__init__(f"{name} failed: nvmlReturn={rc} ({msg})")
        self.rc = rc


class Nvml:
    def __init__(self):
        self.lib = load_lib("libnvidia-ml.so.1")
        self.call("nvmlInit_v2")
        self.h = ctypes.c_void_p()
        self.call("nvmlDeviceGetHandleByIndex_v2", ctypes.c_uint(0), ctypes.byref(self.h))

    def raw(self, name, *a):
        return getattr(self.lib, name)(*a)

    def call(self, name, *a):
        rc = self.raw(name, *a)
        if rc:
            self.lib.nvmlErrorString.restype = ctypes.c_char_p
            raise NvmlError(name, rc, (self.lib.nvmlErrorString(rc) or b"?").decode())

    def opt(self, name, *a):
        """None when the GPU/driver does not support the query; other errors raise."""
        try:
            getattr(self.lib, name)
        except AttributeError:
            return False
        rc = self.raw(name, *a)
        if rc in (NVML_NOT_SUPPORTED, NVML_FUNCTION_NOT_FOUND):
            return False
        if rc:
            self.lib.nvmlErrorString.restype = ctypes.c_char_p
            raise NvmlError(name, rc, (self.lib.nvmlErrorString(rc) or b"?").decode())
        return True

    def uint(self, name, *pre, required=True):
        v = ctypes.c_uint()
        fn = self.call if required else self.opt
        r = fn(name, self.h, *pre, ctypes.byref(v))
        return v.value if (required or r) else None

    def string(self, name, size=96, required=True):
        b = ctypes.create_string_buffer(size)
        fn = self.call if required else self.opt
        r = fn(name, self.h, b, ctypes.c_uint(size))
        return b.value.decode() if (required or r) else None


def check_nvml_identity(nv, st):
    name = nv.string("nvmlDeviceGetName")
    uuid = nv.string("nvmlDeviceGetUUID")
    if not uuid.startswith("GPU-"):
        raise RuntimeError(f"UUID {uuid!r} does not start with GPU-")
    pci = NvmlPci()
    nv.call("nvmlDeviceGetPciInfo_v3", nv.h, ctypes.byref(pci))
    busid = pci.busId.decode()
    if not busid or pci.pciDeviceId & 0xFFFF != 0x10DE:
        raise RuntimeError(f"bad PCI info busId={busid!r} pciDeviceId={pci.pciDeviceId:#x}")
    b = ctypes.create_string_buffer(80)
    nv.call("nvmlSystemGetDriverVersion", b, ctypes.c_uint(80))
    drv = b.value.decode()
    vbios = nv.string("nvmlDeviceGetVbiosVersion", 32, required=False)
    gsp = None
    gb = ctypes.create_string_buffer(80)
    if nv.opt("nvmlDeviceGetGspFirmwareVersion", nv.h, gb):
        gsp = gb.value.decode()
    st.update(busid=busid, domain=pci.domain, bus=pci.bus, device=pci.device, nvml_name=name)
    return f"{name} {uuid} pci={busid} (dom={pci.domain:#x} bus={pci.bus:#x} dev={pci.device:#x}) drv={drv} vbios={vbios} gsp_fw={gsp}"


def check_nvml_pcie(nv, st):
    vals = {k: nv.uint(f, required=False) for k, f in (
        ("gen", "nvmlDeviceGetCurrPcieLinkGeneration"), ("width", "nvmlDeviceGetCurrPcieLinkWidth"),
        ("max_gen", "nvmlDeviceGetMaxPcieLinkGeneration"), ("max_width", "nvmlDeviceGetMaxPcieLinkWidth"))}
    if all(v is None for v in vals.values()):
        raise Skip("PCIe link queries not supported")
    for k, v in vals.items():
        if v is not None and v == 0:
            raise RuntimeError(f"PCIe {k}=0")
    if vals["gen"] and vals["max_gen"] and vals["gen"] > vals["max_gen"]:
        raise RuntimeError(f"current gen {vals['gen']} > max gen {vals['max_gen']}")
    return " ".join(f"{k}={v}" for k, v in vals.items())


def check_nvml_memory(nv, st):
    m = NvmlMem()
    nv.call("nvmlDeviceGetMemoryInfo", nv.h, ctypes.byref(m))
    if not (m.total > 0 and m.used + m.free <= m.total + (1 << 20) and m.used <= m.total):
        raise RuntimeError(f"inconsistent memory total={m.total} used={m.used} free={m.free}")
    note = f"fb_total={m.total >> 20}MiB used={m.used >> 20}MiB free={m.free >> 20}MiB"
    m2 = NvmlMem2()
    m2.version = ctypes.sizeof(NvmlMem2) | (2 << 24)
    if nv.opt("nvmlDeviceGetMemoryInfo_v2", nv.h, ctypes.byref(m2)):
        if m2.total == 0 or m2.used + m2.free + m2.reserved > m2.total + (1 << 20):
            raise RuntimeError(f"inconsistent memory v2 total={m2.total} reserved={m2.reserved} used={m2.used} free={m2.free}")
        note += f" v2(reserved={m2.reserved >> 20}MiB)"
    else:
        note += " v2=unsupported"
    b = NvmlBar1()
    if nv.opt("nvmlDeviceGetBAR1MemoryInfo", nv.h, ctypes.byref(b)):
        if b.total == 0 or b.used > b.total:
            raise RuntimeError(f"inconsistent BAR1 total={b.total} used={b.used}")
        note += f" bar1_total={b.total >> 20}MiB bar1_used={b.used >> 20}MiB"
    return note


def check_nvml_clocks_pstate_util(nv, st):
    parts = []
    for nm, t in (("graphics", 0), ("sm", 1), ("mem", 2), ("video", 3)):
        cur = nv.uint("nvmlDeviceGetClockInfo", ctypes.c_int(t), required=nm != "video")
        mx = nv.uint("nvmlDeviceGetMaxClockInfo", ctypes.c_int(t), required=False)
        if cur is not None and mx and cur > mx + 50:
            raise RuntimeError(f"{nm} clock {cur} MHz above max {mx} MHz")
        parts.append(f"{nm}={cur}/{mx}MHz")
    ps = ctypes.c_int()
    parts.append(f"pstate=P{ps.value}" if nv.opt("nvmlDeviceGetPerformanceState", nv.h, ctypes.byref(ps)) else "pstate=unsupported")
    u = NvmlUtil()
    nv.call("nvmlDeviceGetUtilizationRates", nv.h, ctypes.byref(u))
    if u.gpu > 100 or u.memory > 100:
        raise RuntimeError(f"utilization out of range gpu={u.gpu} mem={u.memory}")
    parts.append(f"util gpu={u.gpu}% mem={u.memory}%")
    fan = nv.uint("nvmlDeviceGetFanSpeed", required=False)
    parts.append(f"fan={fan}%" if fan is not None else "fan=NOT_SUPPORTED(ok)")
    return " ".join(parts)


def check_nvml_thermal(nv, st):
    t = nv.uint("nvmlDeviceGetTemperature", ctypes.c_int(0))
    if not 0 < t < 120:
        raise RuntimeError(f"GPU temperature {t} C implausible")
    parts = [f"temp={t}C"]
    for nm, k in (("shutdown", 0), ("slowdown", 1), ("gpu_max", 3)):
        v = nv.uint("nvmlDeviceGetTemperatureThreshold", ctypes.c_int(k), required=False)
        parts.append(f"{nm}={v}C" if v is not None else f"{nm}=unsupported")
        if v is not None and not 30 < v < 150:
            raise RuntimeError(f"temperature threshold {nm}={v} implausible")
    return " ".join(parts)


def check_nvml_power(nv, st):
    use = nv.uint("nvmlDeviceGetPowerUsage")
    mn, mx = ctypes.c_uint(), ctypes.c_uint()
    nv.call("nvmlDeviceGetPowerManagementLimitConstraints", nv.h, ctypes.byref(mn), ctypes.byref(mx))
    lim = nv.uint("nvmlDeviceGetPowerManagementLimit", required=False)
    enf = nv.uint("nvmlDeviceGetEnforcedPowerLimit", required=False)
    orig = lim if lim is not None else enf
    if orig is None:
        return f"usage={use}mW constraints=[{mn.value},{mx.value}] limit=NOT_SUPPORTED"
    src_name = "limit" if lim is not None else "enforced(limit=NOT_SUPPORTED)"
    if not (0 < mn.value <= orig <= mx.value):
        raise RuntimeError(f"power {src_name} {orig} mW outside constraints [{mn.value}, {mx.value}]")
    note = f"usage={use}mW {src_name}={orig}mW constraints=[{mn.value},{mx.value}]"
    target = max(mn.value, orig - 2000) if orig > mn.value else min(mx.value, orig + 2000)
    if target == orig or lim is None or os.environ.get("GA10X_ALLOW_POWER_LIMIT_TEST") != "1":
        reason = "min==max" if target == orig else ("no_pm_limit" if lim is None else "read-only")
        return note + f" set=skipped({reason})"
    rc = nv.raw("nvmlDeviceSetPowerManagementLimit", nv.h, ctypes.c_uint(target))
    if rc == NVML_NOT_SUPPORTED:
        return note + " set=NOT_SUPPORTED"
    err = None
    try:
        if rc:
            raise NvmlError("nvmlDeviceSetPowerManagementLimit", rc, "unexpected")
        now = nv.uint("nvmlDeviceGetPowerManagementLimit")
        if abs(now - target) > 1000:
            raise RuntimeError(f"after set {target} mW the limit reads {now} mW")
        note += f" set {target}mW verified"
    except Exception as e:
        err = e
    finally:
        r2 = nv.raw("nvmlDeviceSetPowerManagementLimit", nv.h, ctypes.c_uint(orig))
        back = nv.uint("nvmlDeviceGetPowerManagementLimit")
        if r2 or abs(back - orig) > 1000:
            raise RuntimeError(f"FAILED TO RESTORE power limit: want {orig} mW rc={r2} got {back} mW (original error: {err})")
    if err:
        raise err
    return note + f", restored {orig}mW"


# ----------------------------------------------------------------------------- hwmon / procfs
def find_hwmon():
    for d in sorted(glob.glob("/sys/class/hwmon/hwmon*")):
        try:
            if open(os.path.join(d, "name")).read().strip() == "nvdriver":
                return d
        except OSError:
            pass
    return None


def check_hwmon(nv, st):
    d = find_hwmon()
    if not d:
        raise RuntimeError("no /sys/class/hwmon/hwmon* with name == nvdriver")

    def rd(f):
        try:
            return open(os.path.join(d, f)).read().strip()
        except OSError as e:
            raise RuntimeError(f"{d}/{f}: {e}")

    ints = {f: int(rd(f)) for f in ("temp1_input", "temp1_max", "temp1_crit", "power1_average", "power1_cap",
                                    "in0_input", "gpc_clock_mhz", "mem_clock_mhz", "gpu_util_pct", "mem_util_pct")}
    pstate = rd("pstate")
    if not 0 < ints["temp1_input"] < 120000:
        raise RuntimeError(f"temp1_input={ints['temp1_input']} mC implausible")
    for f in ("temp1_max", "temp1_crit", "power1_cap"):
        if ints[f] <= 0:
            raise RuntimeError(f"{f}={ints[f]} not positive")
    if ints["temp1_crit"] < ints["temp1_max"]:
        raise RuntimeError(f"temp1_crit {ints['temp1_crit']} < temp1_max {ints['temp1_max']}")
    for f in ("gpu_util_pct", "mem_util_pct"):
        if not 0 <= ints[f] <= 100:
            raise RuntimeError(f"{f}={ints[f]} out of range")
    note = " ".join(f"{k}={v}" for k, v in ints.items()) + f" pstate={pstate}"
    if nv is not None:
        t = nv.uint("nvmlDeviceGetTemperature", ctypes.c_int(0))
        if abs(t - ints["temp1_input"] / 1000) > 15:
            raise RuntimeError(f"hwmon temp {ints['temp1_input'] / 1000}C disagrees with NVML {t}C by >15C")
        note += f" nvml_temp={t}C"
    return note


class ProcView:
    """Yields a directory whose driver/nvidia tree shows the module's real procfs entries."""

    def __enter__(self):
        self.mnt = None
        if os.path.isfile("/proc/driver/nvidia/version"):
            self.root = "/proc"
            return self
        self.mnt = tempfile.mkdtemp(prefix="procview.")
        r = subprocess.run(["mount", "-t", "proc", "proc", self.mnt], capture_output=True, text=True)
        if r.returncode:
            os.rmdir(self.mnt)
            self.mnt = None
            raise RuntimeError(f"/proc/driver/nvidia missing and fresh proc mount failed: {r.stderr.strip()}")
        self.root = self.mnt
        return self

    def __exit__(self, *exc):
        if self.mnt:
            subprocess.run(["umount", self.mnt], capture_output=True)
            try:
                os.rmdir(self.mnt)
            except OSError:
                pass


def check_proc(nv, st):
    with ProcView() as pv:
        base = os.path.join(pv.root, "driver/nvidia")
        ver = open(os.path.join(base, "version")).read()
        if "NVRM version" not in ver:
            raise RuntimeError(f"{base}/version lacks 'NVRM version': {ver[:200]!r}")
        gpus = sorted(os.listdir(os.path.join(base, "gpus")))
        bdf = st.get("busid", "").lower()
        bdf = bdf[-12:] if len(bdf) >= 12 else bdf
        want = f"{st['domain']:04x}:{st['bus']:02x}:{st['device']:02x}.0" if "domain" in st else bdf
        pick = next((g for g in gpus if g.lower() in (want, bdf)), None)
        if pick is None:
            raise RuntimeError(f"no gpus/<bdf> dir for {want} (have {gpus})")
        power = open(os.path.join(base, "gpus", pick, "power")).read()
        if "Runtime D3 status" not in power:
            raise RuntimeError(f"gpus/{pick}/power lacks 'Runtime D3 status':\n{power[:400]}")
        d3 = next(l for l in power.splitlines() if l.startswith("Runtime D3 status")).split(":", 1)[1].strip()
    return f"version ok (via {pv.root}); {pick}/power Runtime D3 status={d3}"


# ----------------------------------------------------------------------------- PM
def stage_pm_tmp():
    """Stage python3, stdlib, ctypes, and NVIDIA userspace libs into a private tmpfs dir
    so PM cycles in 9p-mounted QEMU guests never touch frozen /usr or /repo mounts."""
    dst = pm_tmp_dir(create=True)
    if os.path.exists(os.path.join(dst, "ready")):
        return dst
    py_exe = os.path.realpath(sys.executable)
    shutil.copy2(py_exe, os.path.join(dst, "python3"))
    shutil.copy2(os.path.abspath(__file__), os.path.join(dst, "ga10x_core_parity.py"))
    py_ver = f"python{sys.version_info.major}.{sys.version_info.minor}"
    py_dst = os.path.join(dst, "lib", py_ver)
    for pdir in sys.path:
        if pdir and os.path.basename(pdir) == py_ver and os.path.isdir(pdir):
            shutil.copytree(
                pdir, py_dst, dirs_exist_ok=True, symlinks=True, ignore_dangling_symlinks=True,
                ignore=shutil.ignore_patterns("__pycache__", "test", "idlelib", "tkinter"),
            )
            break
    # Honor LD_LIBRARY_PATH first so host/stock userspace (e.g. 580 vs 595) wins over DEFAULT_LIB_DIRS.
    lib_dirs = os.environ.get("LD_LIBRARY_PATH", "").split(":") + list(DEFAULT_LIB_DIRS) + ["/lib/x86_64-linux-gnu"]
    ld_path = "/lib64/ld-linux-x86-64.so.2"
    if os.path.exists(ld_path):
        shutil.copy2(os.path.realpath(ld_path), os.path.join(dst, "ld-linux-x86-64.so.2"))
    rtcwake = shutil.which("rtcwake")
    if rtcwake and os.path.exists(rtcwake):
        shutil.copy2(os.path.realpath(rtcwake), os.path.join(dst, "rtcwake"))
    need_libs = [
        "libc.so.6", "libm.so.6", "libz.so.1", "libexpat.so.1", "libpthread.so.0",
        "libdl.so.2", "librt.so.1", "libgcc_s.so.1", "libstdc++.so.6", "libffi.so.8",
        "libbz2.so.1.0", "liblzma.so.5", "libzstd.so.1",
        "libcuda.so.1", "libnvidia-ml.so.1", "libnvidia-ptxjitcompiler.so.1",
    ]
    for soname in need_libs:
        for d in lib_dirs:
            if not d:
                continue
            cand = os.path.join(d, soname)
            if os.path.exists(cand):
                shutil.copy2(os.path.realpath(cand), os.path.join(dst, soname))
                break
    open(os.path.join(dst, "ready"), "w").write("1")
    return dst


def ram_staged_env(dst):
    py_ver = f"python{sys.version_info.major}.{sys.version_info.minor}"
    py_dst = os.path.join(dst, "lib", py_ver)
    env = dict(os.environ)
    env["GA10X_RAM_STAGED"] = "1"
    env["GA10X_PM_TMPDIR"] = dst
    env["PYTHONHOME"] = dst
    env["PYTHONPATH"] = f"{dst}:{py_dst}:{os.path.join(py_dst, 'lib-dynload')}"
    env["LD_LIBRARY_PATH"] = dst
    env["CUDA_CACHE_DISABLE"] = "1"
    env["HOME"] = "/tmp"
    env["LC_ALL"] = "C"
    env.pop("TZ", None)
    return env


def isolate_9p_mounts(dst="/tmp/pmtmp"):
    """Replace 9p-backed /usr and /repo inside a private mount namespace with tmpfs
    populated from /tmp/pmtmp so neither this process nor any dynamic-loader/CUDA probe
    can touch a frozen 9p mount after s2idle suspend/resume."""
    libc = ctypes.CDLL("libc.so.6", use_errno=True)
    CLONE_NEWNS = 0x00020000
    MS_REC = 0x4000
    MS_PRIVATE = 0x40000
    if libc.unshare(CLONE_NEWNS) != 0:
        return False
    if libc.mount(b"none", b"/", None, ctypes.c_ulong(MS_REC | MS_PRIVATE), None) != 0:
        return False
    if libc.mount(b"tmpfs", b"/usr", b"tmpfs", ctypes.c_ulong(0), None) != 0:
        return False
    if libc.mount(b"tmpfs", b"/repo", b"tmpfs", ctypes.c_ulong(0), None) != 0:
        return False
    os.makedirs("/usr/lib64", exist_ok=True)
    os.makedirs("/usr/lib", exist_ok=True)
    ld_src = os.path.join(dst, "ld-linux-x86-64.so.2")
    if os.path.exists(ld_src):
        shutil.copy2(ld_src, "/usr/lib64/ld-linux-x86-64.so.2")
    os.symlink(dst, "/usr/lib/x86_64-linux-gnu")
    os.symlink("/bin", "/usr/bin")
    os.symlink("/bin", "/usr/sbin")
    py_ver = f"python{sys.version_info.major}.{sys.version_info.minor}"
    os.symlink(os.path.join(dst, "lib", py_ver), f"/usr/lib/{py_ver}")
    return True


def reexec_ram_staged():
    dst = stage_pm_tmp()
    ld = os.path.join(dst, "ld-linux-x86-64.so.2")
    py = os.path.join(dst, "python3")
    script = os.path.join(dst, "ga10x_core_parity.py")
    env = ram_staged_env(dst)
    os.chdir("/tmp")
    if not isolate_9p_mounts(dst):
        raise RuntimeError("isolate_9p_mounts failed; refusing RAM-staged PM re-exec")
    if os.path.exists(ld):
        os.execve(ld, [ld, "--inhibit-cache", "--library-path", dst, py, "-u", "-S", script] + sys.argv[1:], env)
    os.execve(py, [py, "-u", "-S", script] + sys.argv[1:], env)


def post_resume_verify_ram(st):
    """Run fresh-process CUDA vec_add + hwmon directly from the private staged dir."""
    dst = pm_tmp_dir()
    if not dst:
        raise RuntimeError("GA10X_PM_TMPDIR not set for RAM-staged post-resume check")
    ld = os.path.join(dst, "ld-linux-x86-64.so.2")
    py = os.path.join(dst, "python3")
    script = os.path.join(dst, "ga10x_core_parity.py")
    env = ram_staged_env(dst)
    ld_prefix = [ld, "--inhibit-cache", "--library-path", dst] if os.path.exists(ld) else []
    cmd = ld_prefix + [py, "-S", script, "--child", "vec-add"]
    cp = subprocess.run(cmd, cwd="/tmp", env=env, capture_output=True, text=True, timeout=60)
    if cp.returncode != 0 or "VEC_ADD_CHILD_OK" not in cp.stdout:
        raise RuntimeError(f"CUDA after resume failed rc={cp.returncode}: {tail(cp)}")
    hwmon_cmd = ld_prefix + [py, "-S", script, "--child", "hwmon"]
    cp2 = subprocess.run(hwmon_cmd, cwd="/tmp", env=env, capture_output=True, text=True, timeout=30)
    if cp2.returncode != 0 or "HWMON_CHILD_OK" not in cp2.stdout:
        raise RuntimeError(f"hwmon after resume failed rc={cp2.returncode}: {tail(cp2)}")
    return "RAM-staged post-resume CUDA vec_add + hwmon ok"


def post_resume_verify(nv, st):
    dst = pm_tmp_dir()
    if dst and os.path.exists(os.path.join(dst, "ready")):
        return post_resume_verify_ram(st)
    cp = run_child(["vec-add"])
    if cp.returncode != 0 or "VEC_ADD_CHILD_OK" not in cp.stdout:
        raise RuntimeError(f"CUDA after resume failed rc={cp.returncode}: {tail(cp)}")
    nv.uint("nvmlDeviceGetTemperature", ctypes.c_int(0))
    check_hwmon(nv, st)
    return "fresh-process CUDA vec_add + NVML + hwmon ok"


def has_9p_root_or_repo():
    try:
        m = open("/proc/mounts").read()
        return " 9p " in m
    except OSError:
        return False


def pm_cycle(name, nv, st):
    if has_9p_root_or_repo():
        stage_pm_tmp()
        os.chdir("/tmp")
    states = open("/sys/power/state").read().split() if os.path.exists("/sys/power/state") else []
    if name == "devices":
        if not os.access("/sys/power/pm_test", os.W_OK) or "freeze" not in states:
            raise Skip("/sys/power/pm_test not writable or freeze unsupported (needs CONFIG_PM_DEBUG)")
        prev_pm_test = open("/sys/power/pm_test").read().strip()
        selected = [tok[1:-1] for tok in prev_pm_test.split() if tok.startswith("[") and tok.endswith("]")]
        prev_pm_test_sel = selected[0] if selected else (prev_pm_test.split()[0] if prev_pm_test else "none")
        wrote_pm_test = False
        orig_err = None
        try:
            with open("/sys/power/pm_test", "w") as f:
                f.write("devices")
            wrote_pm_test = True
            with open("/sys/power/state", "w") as f:
                f.write("freeze")  # resumes by itself after the test delay
        except OSError as e:
            orig_err = Skip(f"pm_test devices suspend refused: {e}")
            raise orig_err
        finally:
            if wrote_pm_test:
                try:
                    with open("/sys/power/pm_test", "w") as f:
                        f.write(prev_pm_test_sel)
                except OSError as restore_err:
                    ctx = f" (after {orig_err})" if orig_err is not None else ""
                    raise RuntimeError(f"failed to restore /sys/power/pm_test to {prev_pm_test_sel!r}{ctx}: {restore_err}") from restore_err
    else:
        if name not in states:
            raise Skip(f"'{name}' not in /sys/power/state ({' '.join(states)})")
        if os.path.exists("/sys/power/pm_test"):
            pm_test_val = open("/sys/power/pm_test").read().strip()
            if "[none]" not in pm_test_val.split() and pm_test_val != "none":
                raise Skip(f"/sys/power/pm_test is not 'none' ({pm_test_val!r}); refusing fake {name} suspend")
        if name == "freeze" and has_9p_root_or_repo() and os.path.exists("/proc/acpi/wakeup"):
            wake_lines = [l for l in open("/proc/acpi/wakeup").read().splitlines()[1:] if "*enabled" in l]
            if not wake_lines:
                raise Skip("no ACPI wakeup sources enabled for s2idle in QEMU")
        dst = pm_tmp_dir()
        staged_rtcwake = os.path.join(dst, "rtcwake") if dst else ""
        rtcwake = staged_rtcwake if staged_rtcwake and os.path.exists(staged_rtcwake) else shutil.which("rtcwake")
        if not rtcwake or not os.path.exists(rtcwake):
            raise Skip("rtcwake not found; no wake source to resume from " + name)
        ld = os.path.join(dst, "ld-linux-x86-64.so.2") if dst else ""
        cmd = ([ld, "--inhibit-cache", "--library-path", dst, rtcwake]
               if dst and rtcwake.startswith(dst + "/") and os.path.exists(ld)
               else [rtcwake]) + ["-m", name, "-s", "8"]
        r = subprocess.run(cmd, cwd="/tmp", capture_output=True, text=True, timeout=90)
        if r.returncode:
            raise RuntimeError(f"rtcwake -m {name} failed rc={r.returncode}: {r.stderr.strip()[:200]}")
    time.sleep(2)
    return post_resume_verify(nv, st)


# ----------------------------------------------------------------------------- children
def child_main(args):
    if args.mode == "vec-add":
        g = Gpu()
        vec_add_check(g, 16384)
        g.close()
        print("VEC_ADD_CHILD_OK", flush=True)
    elif args.mode == "rc-fault":
        g = Gpu()
        vec_add_check(g, 4096)  # healthy before the fault
        g.launch("bad_write", 1, 1, None, u64(ILLEGAL_VA))
        rc = g.cu.raw("cuCtxSynchronize")
        g.cu.raw("cuCtxDestroy_v2", g.ctx)
        print(f"RC_FAULT_RESULT: cuCtxSynchronize={rc}", flush=True)
        if rc != CUDA_ERROR_ILLEGAL_ADDRESS:
            sys.exit(3)
        print("RC_FAULT_700", flush=True)
    elif args.mode == "hwmon":
        print("HWMON_CHILD_OK", check_hwmon(None, {}), flush=True)
    elif args.mode == "ipc":
        g = Gpu()
        c, n = g.cu, 1024
        mh = ipc_handle_from_bytes(bytes.fromhex(args.mem_handle))
        p = ctypes.c_uint64()
        c.lib.cuIpcOpenMemHandle_v2.argtypes = [
            ctypes.POINTER(ctypes.c_uint64), IpcHandle, ctypes.c_uint
        ]
        c.call("cuIpcOpenMemHandle_v2", ctypes.byref(p), mh, ctypes.c_uint(1))
        if list(struct.unpack(f"<{n}I", g.d2h(p, n * 4))) != [i * 7 + 3 for i in range(n)]:
            raise RuntimeError("child: IPC buffer contents differ from parent's pattern")
        g.launch("inc_u32", n // 256, 256, None, p, ctypes.c_uint32(n))
        g.sync()
        eh = ipc_handle_from_bytes(bytes.fromhex(args.evt_handle))
        ev = ctypes.c_void_p()
        c.lib.cuIpcOpenEventHandle.argtypes = [ctypes.POINTER(ctypes.c_void_p), IpcHandle]
        c.call("cuIpcOpenEventHandle", ctypes.byref(ev), eh)
        c.call("cuEventSynchronize", ev)
        c.call("cuEventDestroy_v2", ev)
        c.call("cuIpcCloseMemHandle", p)
        g.close()
        print("IPC_CHILD_OK", flush=True)


# ----------------------------------------------------------------------------- driver
class Runner:
    def __init__(self):
        self.rows = []

    def run(self, name, fn, *a, optional=False):
        t0 = time.time()
        try:
            detail, status = fn(*a), "PASS"
        except Skip as e:
            detail, status = str(e), "SKIP"
        except Exception as e:
            detail, status = f"{type(e).__name__}: {e}", "FAIL"
            if os.environ.get("GA10X_TRACE"):
                detail += "\n" + traceback.format_exc()
        self.rows.append((name, status, optional))
        print(f"CHECK {name}: {status} ({time.time() - t0:.1f}s) {detail}", flush=True)

    def failed(self):
        return [n for n, s, opt in self.rows if s == "FAIL" and not opt]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--test-pm-suspend", action="store_true",
                    help="also run pm_test=devices and freeze/mem (rtcwake) suspend cycles with post-resume checks")
    ap.add_argument("--allow-power-limit-test", action="store_true",
                    help="allow mutating NVML power limit round-trip test")
    ap.add_argument("--child", dest="mode", choices=("vec-add", "hwmon", "rc-fault", "ipc"), help=argparse.SUPPRESS)
    ap.add_argument("--mem-handle", help=argparse.SUPPRESS)
    ap.add_argument("--evt-handle", help=argparse.SUPPRESS)
    args = ap.parse_args()
    if args.allow_power_limit_test:
        os.environ["GA10X_ALLOW_POWER_LIMIT_TEST"] = "1"
    if args.mode:
        child_main(args)
        return 0
    if args.test_pm_suspend and has_9p_root_or_repo() and os.environ.get("GA10X_RAM_STAGED") != "1":
        reexec_ram_staged()

    r, st = Runner(), {}
    nv = None
    try:
        nv = Nvml()
    except Exception as e:
        r.rows.append(("nvml_init", "FAIL", False))
        print(f"CHECK nvml_init: FAIL {type(e).__name__}: {e}", flush=True)
    if nv:
        for name, fn in (("nvml_identity_pci", check_nvml_identity), ("nvml_pcie", check_nvml_pcie),
                         ("nvml_memory_bar1", check_nvml_memory), ("nvml_clocks_pstate_util", check_nvml_clocks_pstate_util),
                         ("nvml_thermal", check_nvml_thermal), ("nvml_power_limit_roundtrip", check_nvml_power)):
            r.run(name, fn, nv, st)

    g = None
    try:
        g = Gpu()
        print(f"CUDA device: {g.name} sm_{g.sm[0]}{g.sm[1]}", flush=True)
        if nv and st.get("nvml_name") and st["nvml_name"] != g.name:
            r.rows.append(("cuda_nvml_name", "FAIL", False))
            print(f"CHECK cuda_nvml_name: FAIL CUDA '{g.name}' != NVML '{st['nvml_name']}'", flush=True)
    except Exception as e:
        r.rows.append(("cuda_context_ptx_jit", "FAIL", False))
        print(f"CHECK cuda_context_ptx_jit: FAIL {type(e).__name__}: {e}", flush=True)
    if g:
        for name, fn in (("cuda_vec_add", check_vec_add), ("cuda_fp64_int32_shfl", check_fp64_int32_shfl),
                         ("cuda_streams_pinned_events", check_streams_pinned), ("cuda_async_alloc", check_async_alloc),
                         ("cuda_managed_advise_prefetch", check_managed), ("cuda_graph", check_graph),
                         ("cuda_vmm", check_vmm), ("cuda_ipc", check_ipc),
                         ("rc_xid31_illegal_address_recovery", check_rc_fault_and_recovery)):
            r.run(name, fn, g)
        g.close()

    r.run("hwmon_nvdriver", check_hwmon, nv, st)
    if st:
        r.run("proc_driver_nvidia", check_proc, nv, st)
    else:
        r.rows.append(("proc_driver_nvidia", "FAIL", False))
        print("CHECK proc_driver_nvidia: FAIL needs NVML identity for the PCI address", flush=True)

    if args.test_pm_suspend and nv:
        for name in ("devices", "freeze", "mem"):
            r.run(f"pm_{name}", pm_cycle, name, nv, st)

    bad = r.failed()
    counts = {s: sum(1 for _, x, _ in r.rows if x == s) for s in ("PASS", "FAIL", "SKIP")}
    print(f"SUMMARY: {counts}", flush=True)
    if bad:
        print(f"GA10X_CORE_PARITY_FAIL failed={','.join(bad)}", flush=True)
        return 1
    print("GA10X_CORE_PARITY_PASS", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
