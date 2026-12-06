# Link check and nvgpu VOLT structs (2026-12-05)

## Link status from this host

| link | status |
|---|---|
| github.com/nvdriver/nvdriver | 200 |
| github.com/nvdriver/nvdriver-windows | 200 |
| envytools.readthedocs.io/.../envydis | 200 |
| nv-tegra.nvidia.com .../d3f96dfa (commit) | **000 unreachable** |
| nv-tegra.nvidia.com .../volt/volt_pmu.c | **000 unreachable** |
| nv-tegra.nvidia.com .../common/pmu/volt/volt.c | **000 unreachable** |
| rtsrv.cs.unc.edu cgit commit 1217def6 | **401 auth** |
| github.com/NVIDIA/open-gpu-doc | 200 |
| phoronix.com/.../NVIDIA-Volta-Display-Headers | **403 Cloudflare** |
| nouveau.freedesktop.org | 200 |
| docs.kernel.org/gpu/nova/core/falcon.html | 200 |
| switchbrew.org/wiki/TSEC_Firmware | 200 |
| github.com/physicsdolphin/nv-uefi-unlocker | 200 |

The nv-tegra gitiles server is dead from this host. The same history is on
the GitHub mirror **OE4T/linux-nvgpu** ("Mirror of
git://nv-tegra.nvidia.com/linux-nvgpu.git"); the commit patch and the raw
headers were fetched from there.

## What the live sources confirm

- **Falcon security levels**: HS is PL3 and its signature is verified by the
  hardware at boot; LS is PL2 and is loaded by HS. On the relevant parts,
  FWSEC runs in HS and loads the devinit engine onto the PMU in LS. This is
  the boot/load trust chain, not a per-RPC signature check. The PMU LS image
  we talk to is already running in PL2; our RPCs reach it and get replies.
- **Nouveau**: "little hope" for GV100 reclocking because the firmware needs
  an NVIDIA signature to grant the necessary access. That describes the open
  driver's inability to load/enter the signed path; it does not say the LS
  RPCs are individually signed. We replay the OEM LS path, which is the
  authorized one.
- **envydis / TSEC / nv-uefi-unlocker**: `-m falcon -V fuc5`, variable-length
  instructions, manual segmentation. `falcgen` is a cross-check tool.

## Exact nvgpu GV10x VOLT structs (commit d3f96dfa, OE4T mirror)

`struct vbios_voltage_rail_table_1x_entry` is 0x0c bytes packed:

```
+0x00 u32 boot_voltage_uv
+0x04 u8  rel_limit_vfe_equ_idx
+0x05 u8  alt_rel_limit_vfe_equidx
+0x06 u8  ov_limit_vfe_equ_idx
+0x07 u8  pwr_equ_idx
+0x08 u8  boot_volt_vfe_equ_idx
+0x09 u8  vmin_limit_vfe_equ_idx
+0x0a u8  volt_margin_limit_vfe_equ_idx
+0x0b u8  volt_scale_exp_pwr_equ_idx
```

`struct nv_pmu_volt_volt_rail_boardobj_set` carries, in order: `super`,
`rel_limit_vfe_equ_idx`, `alt_rel_limit_vfe_equ_idx`,
`ov_limit_vfe_equ_idx`, `vmin_limit_vfe_equ_idx`,
`volt_margin_limit_vfe_equ_idx`, `pwr_equ_idx`, `volt_dev_idx_default`,
`volt_dev_idx_ipc_vmin`, `volt_scale_exp_pwr_equ_idx`, `volt_dev_mask`,
`volt_delta_uv[]`.

`volt_set_voltage_gv10x_rpc()` hardcodes `rpc.client_id = 0x1` and copies the
rail list. The stock PCIe trace matches: `+0x10 = 1` (client),
`+0x14 = num_rails`, `+0x18 = rail_idx`, `+0x1c = voltage_uv`,
`+0x20 = voltage_min_noise_unaware_uv`. Our `rail_request` emits the same.

## VBIOS rail table on 88.00.48.00.02

A version-0x10 / entry-0x0c table candidate exists at ROM `0x31ea2`
(hlen 4, count 5, domain-HAL 0). Its entries carry `pwr_equ_idx = 11` and
`volt_scale_exp_pwr_equ_idx = 0xfc`. The stock seed's rail boardobj does not
contain `0xfc`, so that candidate is not conclusively the table the driver
read; the BIT 'P' `P[0x68]` pointer is not decodable by the installed
envytools on this GV100 ROM. The authoritative comparison remains the stock
seed, which matches the branch writer's rail entry byte-for-byte on the fields
we can identify.

## Consequence

- HS/LS is not the immediate wall: the LS image is running and answers us.
- `D[0x10e4]` is the client/context word; the stock and our request both carry
  client `1`.
- The VOLT SET payload and the rail boardobj are stock-matched.
- The remaining gate is still the Load-stage **Perf Load**; the nvgpu source
  and the link check do not change that.
