# nvgpu (GV11B Volta) as the unencrypted PMU/VFE reference

Source: `LineageOS/android_kernel_nvidia_nvgpu`, branch `lineage-24.0`, cloned
to `/v/analysis/nvgpu-gv11b` (357 MB). GPL-2.0-only OR MIT, Copyright NVIDIA.
GV11B is Tegra Volta; the PMU/boardobj protocol and class IDs are shared with
GV100, the chip integration is not.

## 1. Class map: exact match with 580.178.04

`drivers/gpu/nvgpu/include/nvgpu/pmu/boardobjgrp_classes.h`:

| Unit | nvgpu class IDs | 580 map |
|---|---|---|
| CLK | `0x01` CLK_DOMAIN, `0x02` CLK_PROG, `0x03` CLK_ADC_DEVICE, `0x04` CLK_NAFLL_DEVICE, `0x05` CLK_VF_POINT, `0x06` CLK_FREQ_CONTROLLER | classes 1–6 (trace #30-34) |
| VOLT | `0x12` VOLT_RAIL, `0x13` VOLT_DEVICE, `0x14` VOLT_POLICY | `0x12/0x13/0x14` (constructors) |
| THERM | `0x22` THERM_DEVICE, `0x23` THERM_CHANNEL, `0x24` THERM_POLICY, `0x25` THERM_MONITOR | trace `0x25,0x22,0x23,0x24` |
| PMGR | `0x26` PWR_EQUATION, `0x27` PWR_DEVICE, `0x28` PWR_CHANNEL, `0x29` PWR_POLICY, `0x2a` I2C_DEVICE | `0x26–0x29` + `0x2a` |

This independently confirms the 580 class map from the source side, not only
from the 580 object.

## 2. Group layout

`include/nvgpu/boardobjgrp_e32.h` defines the E32 group as
`struct boardobjgrp super; struct pmu_board_obj *objects[32]; struct
boardobjgrpmask_e32 mask` — the `0x10`-byte E32 header plus 32 pointers, exactly
the class-0x25 `0x20`-byte header / `0x20`-slot geometry measured in 580.
`common/pmu/boardobj/boardobjgrp.c` shows the send path
(`NV_PMU_BOARDOBJGRP_CMD_SET`, class_id at `+0x10`, copy-out status), matching
the `rpc[0x10]=class`, `rpc[0x11]=bCopyOut` syntax.

## 3. VFE equations: correction to the earlier ROM decode

`common/pmu/perf/ucode_perf_vfe_inf.h` gives the actual PMU structs:

```
CTRL_PERF_VFE_EQU_TYPE_COMPARE 0x01, MINMAX 0x02, QUADRATIC 0x03,
SCALAR 0x04, MODEL_10 0x05, QUADRATIC_N 0x06
OUTPUT_TYPE_FREQ_MHZ 0x01, VOLT_UV 0x02, VF_GAIN 0x03, VOLT_DELTA_UV 0x04

struct nv_pmu_vfe_equ {
    struct nv_pmu_boardobj super;   // boardobj type/class/index
    u8 var_idx;
    u16 equ_idx_next;
    u8 output_type;
    u32 out_range_min, out_range_max;
};
struct nv_pmu_vfe_equ_quadratic { struct nv_pmu_vfe_equ super; u8 pad[1]; u32 coeffs[3]; };
struct nv_pmu_vfe_equ_compare { ... u8 func_id; bool b_is_criteria_equ; u16 equ_idx_true, equ_idx_false; ... };
```

Consequence: the `type=1` in the earlier V100 ROM decode is the **boardobj
type**, not `CTRL_PERF_VFE_EQU_TYPE_COMPARE`. The equation type lives after the
boardobj super header, and `output=2` is `VOLT_UV`. The 1,139,843.75 / -1,093.75
pair is the quadratic constant/slope of a temperature voltage node, not a
"compare" node. The exact 1380 MHz traversal must be redone with this layout;
the earlier "compare tree" assumption is retracted.

## 4. VOLT device fields confirmed

`common/pmu/volt/volt_dev.c` initialises `voltage_min_uv`, `voltage_max_uv`,
`volt_step_uv`, `voltage_base_uv`, `pwm_source` into
`nv_pmu_volt_volt_device_pwm_boardobj_set`; the same field set our
`write_volt_device_pwm_entry` emits at `+0x0c/+0x10/+0x14/+0x20/+0x2c`.

## 5. What this changes

- The class map and E32 group syntax are now corroborated by NVIDIA source.
- The VFE decode needs one more pass with the nvgpu structs; the 1380 µV is
  blockable on that, not on a hardware window.
- nvgpu's client/init order is the next comparison target for the 45-node /
  241-command INIT loop.

Caveat: nvgpu is GV11B (Tegra), not GV100 PCIe; use it as the protocol/semantics
reference, not as a byte-identical payload source.
