# GV100 VFE_INVALIDATE: the OEM wire request and the driver hook

Date: 2026-12-05. Offline REA, no hardware window. GPU1 is still `dead0007`.

## The OEM builder

`_nv015015rm` (object `0x69e5680`), registered by `_nv050793rm+0x174`
(`init-node-map.txt`), posts the VFE invalidate in this branch:

```c
buf[0..0x0f] = 0;          // 0x10-byte request
buf[0] = 0x00;
buf[1] = 0x13;             // unit  PERF
buf[2] = 0x0b;             // func  VFE_INVALIDATE
_nv052461rm(0x10, buf, 0, 0);
```

The transport fills `buf[4] = 0x1b` (status preset), so the wire request is
`00 13 0b 00 1b 00 00 00 00 00 00 00 00 00 00 00` (length `0x10`).

## The nvgpu confirmation (rel-32-r7, gv100)

`drivers/gpu/nvgpu/gv100/perf_gv100.c`:

```c
u32 gv100_perf_pmu_vfe_load(struct gk20a *g) {
    struct nv_pmu_rpc_struct_perf_load rpc;
    memset(&rpc, 0, sizeof(rpc));
    PMU_RPC_EXECUTE_CPB(status, pmu, PERF, VFE_INVALIDATE, &rpc, 0);
    ...
}
```

`gpmuifperf.h`:

```c
#define NV_PMU_RPC_ID_PERF_VFE_INVALIDATE  0x0BU
struct nv_pmu_rpc_struct_perf_load { struct nv_pmu_rpc_header hdr; u32 scratch[1]; };
```

`PMU_RPC_EXECUTE_CPB` zeroes the header, sets `unit_id = PMU_UNIT_PERF`,
`function = 0x0B`, `flags = 0`, and runs the RPC blocking.

The GV10x `VFE_LOAD` (`0x01`) is a different, older path; GV100 uses
`VFE_INVALIDATE`.

## Driver hook

`src/nvidia/kernel/pmu_bringup.rs`, `stock_vf_runtime_start`: when
`v100_vfe_invalidate=1`, a `Step::Function(UNIT_PERF, 0x0b, 0x10, &[])` is
posted immediately before the PERF 2 step, then the full sequence continues.
The default is 0; the W6 window opts in. The request builder emits exactly the
OEM bytes.

Module `3861bb29`; gate: fmt, clippy `-D warnings`, 1673/0 tests, kernel module
gate PASS, symbol conformance PASS.

## Why this is the next experiment

The stock first open loads the VFE variables/equations, then
`gv100_perf_pmu_vfe_load` posts VFE_INVALIDATE and the VFE enable follows.
Our START has the groups and PERF 2 but never the invalidate, so the PMU's VFE
state can remain unloaded/stale. The W5 failure at the first runtime group
(`Perf 0x1c`, `0x56`) is a separate symptom; if the invalidate does not fix
that, the next placement to test is before the first group, or the exact
first-open order from the VFIO capture.

## W6 window

`tools/w6-live.sh` (same no-rebind teardown) with:

```
v100_pmu_seed=1 v100_pmu_vfe_enable=0 v100_vfe_invalidate=1
v100_vf_ndiv=74 v100_p0_gpc_ndiv=74 v100_p0_gpc_max_ndiv=204
v100_vf_period=1 v100_vf_settle=1 ... runtime_engines=1
```

Success at 74: `f0`, `e9`/`ed`, `ea`/`eb`, `e2x`, `e23`/`e24`; no `f1`, no
`e1`, no `dead0007`. Then 120/150/170/184. Stop at the first failure; cold PSU
on `dead0007`.
