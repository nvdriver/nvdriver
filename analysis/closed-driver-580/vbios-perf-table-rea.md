# V100 VBIOS Performance/P-State REA (2026-12-03)

Downloaded for R&D: `scvxzf1/v100-vbios-research` at `926bdcf`
(`firmware/v100_original_nvflash.rom`, SXM2-16GB `88.00.4F.00.09`,
sha256 `88ab94ac77beb830...`), plus the card's own PCIe-32GB image
`vbios/NVIDIA.TeslaV100.32768.180223.rom` (`88.00.48.00.02`,
sha256 `df2063e981f49d8a...`). The vendor firmware is NVIDIA-copyright
and contains serials; local R&D only, do not redistribute.

Parsed with the repo's own `tools/derive_tables.py` and raw reads.

## Tables

| Field | SXM2-16GB `4F.00.09` | PCIe-32GB `48.00.02` |
|---|---|---|
| Power TGP row | row 4: 150 / 300 / 300 W | row 2: 100 / **250** / 250 W |
| `Performance` entry0 last row | 382 -> **1528 MHz** | 345 -> **1380 MHz** |
| P-State header GPC (`0x3156e`) | `0x0520` = **1312 MHz** | `0x84ce` = **1230 MHz** |
| P-State R0 XBAR (`0x31597`) | `0x85fa` = **1530 MHz** | `0x0564` = **1380 MHz** |
| P-State R1 GPC (`0x315c0`) | `0x0520` = **1312 MHz** | `0x84ce` = **1230 MHz** |
| P-State R2 SYS (`0x315e9`) | `0x85fa` = **1530 MHz** | `0x0564` = **1380 MHz** |
| VFE slot14 (`0x322e7`, f32) | **1912.0** | **1912.0** |
| Factory A0/A1 | 0 / 0 | 0 / 0 |

The low 15 bits of each P-State word are MHz; bit 15 is the flag
(`0x8000` on the header/R1 GPC rows, clear on XBAR/SYS).

## What this means for 1380

1. **The card's stock performance point is 1380**, not 1230. The
   `Performance` last row is 345 (1380) and XBAR/SYS are 1380; the
   P-State header/R1 GPC 1230 is the base/AC row. The fork's 184 GPC
   target is the right stock point.
2. **VFE is not the limiter.** Slot 14 is 1912.0 on both images, above
   1380; it is the reporting clamp the Chinese research describes.
3. **Power policy matches.** The PCIe image's active TGP row is
   100/250/250 W; the Voyager 250 W cap is the card's own rating.
4. **SYS is 1380 on this board.** `gv100_p0_boost` currently targets
   XBAR 184 (1380), NVD 180, SYS 188 (1410). SYS 188 is 30 MHz above
   the VBIOS entry; align it to 184 unless 1410 is separately verified.
5. **The voltage gap is still the PMU path.** The stock V/F points
   measured on this host (NDIV 173 -> duty 68, 179 -> 72) imply
   NDIV 184 -> duty ~76 (0x4c); boot is 0x43 (718750 uV). `0x20324`
   bit 7 blocks a CPU VID duty write. The missing piece is the PMU
   VFE/THERM/CLK/VOLT task stack and the OBJVOLT/INIT client loop, not
   the VBIOS performance table.
6. **The Chinese 20-byte Image3 override is stock-driver-only.** It
   raises the requested clock and lets the stock driver's PMU apply the
   V/F curve; it does not provide the fork's missing task stack. Its
   transferable findings are the field map (XBAR/SYS are the real clock
   levers; A0/P38 are inert; VFE slot 14 is reporting; HBM is POST-locked).

## R&D follow-ups

- Add a Performance/P-State parser to `vbios_tables.rs` (locate the
  table from the BIT/NPDS, not fixed offsets) and validate the P0
  GPC/XBAR/SYS targets against the live ROM.
- Align `P0_SYS_NDIV` 188 -> 184 in `gv100_p0_boost.rs` unless the
  1410 MHz point is measured as the stock SYS.
- Keep the 1380 path behind the PMU task-stack/client-loop port; do not
  relax the `0x20324` Level-3 refusal on the strength of the VBIOS table.

Sources: `analysis/v100-vbios-research/` (clone), `analysis/vbios/`
(ROMs), `docs/03-时钟墙实测.md`, `derive_tables.py`.

## VFE equation layer (2026-12-03)

The PMU evaluates the voltage curve at a shifted frequency
(`xmm2333/Tesla-v100-vbios-research/docs/notes.md` §4):

    VFE lookup = target_frequency - A0 + |VFE offset|
    Max Clocks = 1912 + A0          (firmware clamp; the Performance table sets the board max)

`A0` is the factory clock offset (s32 kHz; 0 on this board), the VFE offset is
the constant-MHz equation linked from GPC root 9. The equation itself is a
clamped quadratic (`Panchovix/nvidia-vbios-vix-editor`, `vfe_constant_mhz`):

    output = clamp(min, max, constant + slope*x + curvature*x²)

Our V100 24-byte table: header `0x3200e`, equation base `0x3218f`, 150 slots.
Slot 14 is `min=-FLT_MAX, max=+FLT_MAX, constant=1912.0, slope=0, curvature=0`
(the clamp). Slot 0 is a voltage equation: `min=1,025,000`, `max=1,068,750`,
`constant=1,139,843.75`, `slope=-1,093.75`, `curvature=0`, tail `0xff00_0402`.

Rust: `vbios_tables::locate_vfe` / `VfeEquation` (raw f32 bits; no kernel f32
arithmetic) and `pmu_volt::vfe_lookup_mhz`. Tests run the synthetic fixture and
the real ROM through `NV_RS_VBIOS_ROM`. The 24-byte tail's
type/variable/next/output mapping is the remaining decode before the driver can
evaluate the exact 1380 voltage instead of the linear fit.

### Correction: the 24-byte entry base and the decoded fields

The equation table starts at **`0x3218c`**, not `0x3218f`. The 24-byte
V100 entry is the Blackwell 25-byte layout minus the high link byte:

    type (u8), var (u8), next (u8),
    min f32, max f32, constant f32, slope f32, curvature f32, output (u8)

with the fields at `+3/+7/+11/+15/+19/+23` and `output` 1 = MHz, 2 = µV.
The old `0x3218f` base was the `min` field of slot 0; the 1912 at
`0x322e7` is the `constant` field (`+11`) of slot 14.

- slot 0: `type=1, var=14, next=0xff, output=2 (µV)`,
  `min=1,025,000`, `max=1,068,750`, `constant=1,139,843.75`,
  `slope=-1,093.75`, `curvature=0`. Variable 14 is **0..105 °C**, so this
  is a temperature voltage equation:
  `V = 1,139,843.75 - 1,093.75*T` µV, clamped to 1.025..1.06875 V.
- slot 14: `type=1, var=0, next=0xff, output=1 (MHz)`,
  `constant=1912.0`, unclamped min/max. Variable 0 is **1716.78..2199.4 MHz**,
  so this is the firmware frequency clamp.
- slot 42 (the GPC curve offset slot) is **free** (`type=0`): the default
  A0/VFE offset is 0, matching this board.

The VFE is a compare/quadratic tree: the GPC root selects the curve by
frequency, the children compute voltage; the 1380 node is reached by
traversing the root's compare/child links (the V100 type-3 child layout),
not by reading slot 0 alone. Slot 0 is the temperature/VMAX equation.
