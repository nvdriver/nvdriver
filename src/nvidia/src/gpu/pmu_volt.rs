//! GV100 PMU `RM_PMU_UNIT_VOLT` (`0x0e`) Level-3 HS dynamic voltage scaling.
//!
//! All unit IDs, RPC function IDs, super-surface offsets, and packed BOARDOBJGRP layouts
//! are recovered verbatim from proprietary 580.178.04 `nv-kernel.o_binary`:
//! - `RM_PMU_UNIT_VOLT = 0x0e`:
//!   - `BOARDOBJ_GRP_CMD` (`func = 0`, `_nv012207rm` `0x6ab1490`)
//!   - `VOLT_SET_VOLTAGE` (`func = 2`, `_nv060974rm` `0x6b35730`, `rpc_size = 0xd8`)
//!   - `VOLT_LOAD` (`func = 3`, `_nv060702rm` `0x6b46a30`, `rpc_size = 0x10`)
//!   - `VOLT_RAIL_GET_VOLTAGE` (`func = 4`, `_nv060955rm` `0x6b3b340`, `rpc_size = 0x18`)
//!   - `VOLT_SANITY_CHECK` (`func = 5`, `_nv060973rm` `0x6b35870`, `rpc_size = 0xd8`)
//! - Super-surface `CMD_SET` regions (GV100 `0x20_7a00`):
//!   - `VOLT_DEVICE` (`classId = 0x13`, `_nv060941rm` `0x6b3fb50`): `off=0x1e4b50, hdr=0x10, entry=0x40, fb=0x810`
//!   - `VOLT_RAIL` (`classId = 0x12`, `_nv060968rm` `0x6b3a6b0`): `off=0x1e5770, hdr=0x20, entry=0x50, fb=0xa20`
//!   - `VOLT_POLICY` (`classId = 0x14`, `_nv060945rm` `0x6b43c20`): `off=0x1e5360, hdr=0x10, entry=0x20, fb=0x410`
//! - Upload order (`_nv060700rm` `0x6b464a0` -> `_nv060702rm` `0x6b46a30`):
//!   1. `VOLT_DEVICE` (`classId = 0x13`)
//!   2. `VOLT_RAIL` (`classId = 0x12`)
//!   3. `VOLT_POLICY` (`classId = 0x14`)
//!   4. `VOLT_LOAD` (`unit = 0x0e, func = 3`)
use crate::gpu::pmu_pmgr::write_boardobjgrp_e32_header;

/// `RM_PMU_UNIT_VOLT` (`0x0e`).
pub const UNIT_VOLT: u8 = 0x0e;
pub const FUNC_BOARDOBJ_GRP_CMD: u8 = 0x00;
pub const FUNC_VOLT_SET_VOLTAGE: u8 = 0x02;
pub const FUNC_VOLT_LOAD: u8 = 0x03;
pub const FUNC_VOLT_RAIL_GET_VOLTAGE: u8 = 0x04;
pub const FUNC_VOLT_SANITY_CHECK: u8 = 0x05;

/// BOARDOBJGRP class IDs for `RM_PMU_UNIT_VOLT`.
pub const CLASS_VOLT_RAIL: u8 = 0x12;
pub const CLASS_VOLT_DEVICE: u8 = 0x13;
pub const CLASS_VOLT_POLICY: u8 = 0x14;

/// GV100 super-surface offsets & sizes (`CMD_SET`).
pub const SS_OFF_VOLT_DEVICE_SET: u32 = 0x001e_4b50;
pub const SS_SIZE_VOLT_DEVICE_SET: u32 = 0x0810;
pub const VOLT_DEVICE_HDR_BYTES: usize = 0x10;
pub const VOLT_DEVICE_ENTRY_BYTES: usize = 0x40;

pub const SS_OFF_VOLT_POLICY_SET: u32 = 0x001e_5360;
pub const SS_SIZE_VOLT_POLICY_SET: u32 = 0x0410;
pub const VOLT_POLICY_HDR_BYTES: usize = 0x10;
pub const VOLT_POLICY_ENTRY_BYTES: usize = 0x20;

pub const SS_OFF_VOLT_RAIL_SET: u32 = 0x001e_5770;
pub const SS_SIZE_VOLT_RAIL_SET: u32 = 0x0a20;
pub const VOLT_RAIL_HDR_BYTES: usize = 0x20;
pub const VOLT_RAIL_ENTRY_BYTES: usize = 0x50;

/// Exact RPC buffer sizes from 580.178.04.
pub const RPC_SIZE_BOARDOBJGRP_CMD: usize = 0x14;
pub const RPC_SIZE_VOLT_LOAD: usize = 0x10;
pub const RPC_SIZE_VOLT_RAIL_GET_VOLTAGE: usize = 0x18;
pub const RPC_SIZE_VOLT_SET_VOLTAGE: usize = 0xd8;
/// `_nv060973rm` builds func 5 with the same 0xdc stack frame/0xd8 length.
pub const RPC_SIZE_VOLT_SANITY_CHECK: usize = 0xd8;

/// Rail 0 is the GV100 LOGIC rail controlled by the P0 V/F sequencer.
pub const LOGIC_RAIL_INDEX: u8 = 0;

/// A LOGIC rail reply from the PMU must stay inside the observed silicon
/// range; invalid firmware output is never silently replaced by a nominal.
pub const MIN_OBSERVED_LOGIC_RAIL_UV: u32 = 500_000;
pub const MAX_OBSERVED_LOGIC_RAIL_UV: u32 = 1_200_000;

#[inline]
pub const fn plausible_observed_logic_rail_uv(uv: u32) -> bool {
    uv >= MIN_OBSERVED_LOGIC_RAIL_UV && uv <= MAX_OBSERVED_LOGIC_RAIL_UV
}

/// Strict silicon voltage safety limits (microvolts) for Tesla V100 (GV100).
///
/// `NV_THERM_VID0_PWM_1` (`0x20344`) is the only rail truth on a Level-3-locked
/// board. The VOLT_DEVICE entry programs `base = 300 mV`, `scale = 1 V` and the
/// live period, so the duty decodes to `300 mV + duty/period * 1 V`. At the
/// VBIOS boot duty `0x43` (67) and period 160 that is 718 750 uV (0.719 V),
/// which matches the upstream README's "~0.72 V". The old 830 000 constant was
/// a comment-only assumption and disagreed with the driver's own decode.
pub const BOOT_VID_DUTY: u32 = 67; // NV_THERM_VID0_PWM_1 = 0x43 at boot
pub const BOOT_VID_PERIOD: u32 = 160; // 0xa0, stock P0 PWM period

/// Decodes a GV100 VID0 PWM duty to the LOGIC rail voltage in microvolts.
#[inline]
pub const fn vid_duty_to_uv(duty: u32, period: u32) -> u32 {
    if period == 0 {
        return 0;
    }
    300_000 + duty * 1_000_000 / period
}

/// Decoded VBIOS boot voltage (`0x43` at period 160) = 718 750 uV.
pub const BOOT_VOLT_UV: u32 = vid_duty_to_uv(BOOT_VID_DUTY, BOOT_VID_PERIOD);

/// The live 1380 MHz P0 idle rail: duty 76 at period 160 = 775 000 uV.
///
/// This is also the only `775000` u32 in the 256 KiB VBIOS image, at image
/// offset `0x32f64`, inside the VFE 3.0 fixed-point block between the
/// P[10]/P[11] tables and P[18]. The ROM anchors the idle point.
pub const P0_1380_IDLE_UV: u32 = vid_duty_to_uv(76, BOOT_VID_PERIOD);

/// The loaded 1380 MHz rail: duty 77 at period 160 = 781 250 uV, one 6 250 uV
/// VID step above idle. `781250` does not occur anywhere in the VBIOS image,
/// so the loaded point is the PMU's dynamic step, not a ROM constant.
pub const P0_1380_LOADED_UV: u32 = vid_duty_to_uv(77, BOOT_VID_PERIOD);

/// Stock VOLT calibration SETs from the 580.178.04 trace: `#247 650000`,
/// `#259 737500`, `#275 718750` uV, each with a func-5 sanity sibling and a
/// CLK func-`0x0b` beside it. This is a rail/VID calibration, not a ramp:
/// it ends back at the boot rail and the PMU takes over the closed loop.
pub const STOCK_VOLT_CALIBRATION_UV: [u32; 3] = [650_000, 737_500, 718_750];
/// Never request below the boot point: the rail is already there.
pub const MIN_SAFE_VOLT_UV: u32 = BOOT_VOLT_UV;
pub const MAX_SAFE_VOLT_UV: u32 = 1_050_000; // 1.05 V hard compile-time ceiling
/// Stock's per-SET step is 18,750 uV (3 x the 6,250 uV VBIOS step): the
/// 580.178.04 VFIO trace's #259 SET is 737,500 uV from the 718,750 uV boot,
/// exactly one step. The trace's three SETs are 650,000 (#247), 737,500
/// (#259) and 718,750 (#275), each with a func-5 sanity sibling; that is not
/// a monotonic ramp, and the final SET returns to the boot point. The live
/// 2026-12-04 read puts the loaded 1380 rail at 781,250 uV (duty 77) and the
/// idle P0 1380 rail at 775,000 uV (duty 76); 768,750 is the 1365-1372
/// point. 25 mV was a local safety cap, not the stock step.
pub const MAX_VOLT_STEP_UV: u32 = 18_750;

/// `NV2080_CTRL_VOLT_VOLT_POLICY_CLIENT_PERF_CORE_VF_SEQ` (`0x01`).
pub const VOLT_CLIENT_PERF_CORE_VF_SEQ: u8 = 0x01;

/// Hard-clamps any requested microvolt target to `[MIN_SAFE_VOLT_UV, MAX_SAFE_VOLT_UV]`.
#[inline]
pub const fn clamp_safe_volt_uv(uv: u32) -> u32 {
    if uv < MIN_SAFE_VOLT_UV {
        MIN_SAFE_VOLT_UV
    } else if uv > MAX_SAFE_VOLT_UV {
        MAX_SAFE_VOLT_UV
    } else {
        uv
    }
}

/// Stock GV100 V/F duty for a given GPC NDIV, anchored on live 580.178.04 points:
/// `172 -> 67 (0x43)`, `173 -> 68 (0x44)`, `179 -> 72 (0x48)`, and the measured
/// 1380 point `184 -> 77 (0x4d)` = 781,250 uV. The loaded 1380 rail is 781,250;
/// the idle P0 1380 rail is 775,000 (duty 76). Above 184 the old +2/3 duty/NDIV
/// extrapolation continues.
#[inline]
pub const fn stock_vid_duty_for_ndiv(ndiv: u16) -> u32 {
    if ndiv <= 172 {
        return BOOT_VID_DUTY;
    }
    if ndiv <= 179 {
        return BOOT_VID_DUTY + ((ndiv as u32 - 172) * 2 + 1) / 3;
    }
    if ndiv <= 184 {
        return 72 + (ndiv as u32 - 179);
    }
    77 + ((ndiv as u32 - 184) * 2 + 1) / 3
}

/// Calibrated GV100 (Tesla V100) target LOGIC rail voltage (uV) for a given GPC NDIV.
///
/// Derived from the stock V/F duty curve above, decoded through the same
/// `vid_duty_to_uv` law the VOLT_DEVICE entry programs:
/// - `NDIV 172 (1290.0 MHz)` -> 718 750 uV (boot)
/// - `NDIV 184 (1380.0 MHz)` -> 781 250 uV (live 580.178.04 loaded point;
///   the idle P0 1380 rail is 775 000 uV, duty 76)
/// - `NDIV 190 (1425.0 MHz)` -> 806 250 uV (extrapolated, non-stock)
/// - `NDIV 204 (1530.0 MHz)` -> 862 500 uV (extrapolated, non-stock)
#[inline]
pub const fn target_volt_uv_for_ndiv(ndiv: u16) -> u32 {
    clamp_safe_volt_uv(vid_duty_to_uv(
        stock_vid_duty_for_ndiv(ndiv),
        BOOT_VID_PERIOD,
    ))
}

/// Computes the next safe voltage step from `current_uv` toward `target_uv` (`<= 25 mV` delta).
#[inline]
pub const fn next_volt_step_uv(current_uv: u32, target_uv: u32) -> u32 {
    let clamped_target = clamp_safe_volt_uv(target_uv);
    if current_uv < clamped_target {
        let next = current_uv.saturating_add(MAX_VOLT_STEP_UV);
        if next > clamped_target {
            clamped_target
        } else {
            next
        }
    } else if current_uv > clamped_target {
        let next = current_uv.saturating_sub(MAX_VOLT_STEP_UV);
        if next < clamped_target {
            clamped_target
        } else {
            next
        }
    } else {
        clamped_target
    }
}

/// Parsed VBIOS `BIT 'P'` `P[20]` `VOLT_DEVICE` entry (v1.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosVoltDevice {
    pub index: u8,
    pub dev_type: u8,
    pub pwm_period_raw: u32,
    pub volt_step_uv: u32,
    pub min_uv: u32,
    pub max_uv: u32,
}

/// Parses active `VOLT_DEVICE` entries from VBIOS `BIT 'P'` `P[20]` (v1.0, `esz = 28`).
pub fn parse_vbios_volt_devices(table: &[u8], out: &mut [VbiosVoltDevice; 4]) -> usize {
    if table.len() < 4 || (table[0] & 0xf0) != 0x10 {
        return 0;
    }
    let hsz = usize::from(table[1]);
    let esz = usize::from(table[2]);
    let ecnt = usize::from(table[3]);
    if esz < 24 || hsz > table.len() {
        return 0;
    }
    let mut n = 0usize;
    for idx in 0..ecnt.min(32) {
        let Some(off) = idx.checked_mul(esz).and_then(|d| hsz.checked_add(d)) else {
            break;
        };
        let Some(end) = off.checked_add(esz) else {
            break;
        };
        let Some(e) = table.get(off..end) else {
            break;
        };
        let dev_type = e[0];
        if dev_type == 0 || dev_type == 0xff {
            continue;
        }
        if n >= out.len() {
            break;
        }
        // On GV100 P[20] (28-byte entry): step_uv is at +24..+26 (`0x1388` = 5,000 uV).
        let step_uv = if esz >= 26 {
            u32::from(u16::from_le_bytes([e[24], e[25]]))
        } else {
            5_000
        };
        out[n] = VbiosVoltDevice {
            index: idx as u8,
            dev_type,
            pwm_period_raw: 0x00a0,
            volt_step_uv: if step_uv == 0 { 5_000 } else { step_uv },
            min_uv: MIN_SAFE_VOLT_UV,
            max_uv: MAX_SAFE_VOLT_UV,
        };
        n += 1;
    }
    n
}

/// Serializes the minimal GV100 `VOLT_DEVICE` BOARDOBJGRP header (`0x10` bytes) for PWM VID0.
pub fn write_volt_device_grp_hdr(buf: &mut [u8; VOLT_DEVICE_HDR_BYTES], obj_mask: u32) {
    let zero = core::hint::black_box(0u8);
    for b in buf.iter_mut() {
        *b = core::hint::black_box(zero);
    }
    let slots = (32 - obj_mask.leading_zeros()) as u8;
    write_boardobjgrp_e32_header(buf, CLASS_VOLT_DEVICE, slots, obj_mask);
}

/// The active V/F entry (`BIT 'P'` P[27], `2b1w5d`) that fills the VBIOS
/// object fields `+0x874..+0x91c` (`_nv000275rm`, PROM `0x588b` on
/// 88.00.48.00.02). `_nv060673rm`/`_nv016574rm` copy those fields into the
/// PWM device entry.
///
/// Stock layout (580.178.04, `_nv016574rm` assembly at `0x6b4291b`):
/// `entry[0x08]=vb+0x874`, `[0x0c]=vb+0x878`, `[0x10]=vb+0x87c`,
/// `[0x14]=vb+0x900`, `[0x18]=vb+0x904`, `[0x1c]=vb+0x908`,
/// `[0x20]=vb+0x90c`, `[0x24]=vb+0x910`, `[0x28]=vb+0x914`,
/// `[0x2c]=vb+0x918`, `[0x30]=vb+0x91c`; `+0` is the board-object
/// `super.type` (mapped to 3). Issue #136 read-back of a stock surface
/// gives the same map: `03 .. 80, 300000, 1300000, 6250, 0, 160,
/// 300000, 1000000, 4, ff, ffffffff`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosVoltConfig {
    pub min_uv: u32,
    pub max_uv: u32,
    pub base_uv: u32,
    pub range_uv: u32,
    pub pwm_period: u32,
    pub pwm_raw: u8,
    pub source: u8,
    pub device_type: u32,
}

impl VbiosVoltConfig {
    /// The single active entry of the V100-PCIE-32GB 88.00.48.00.02 V/F table
    /// (PROM `0x588b`: `02 00 80 00 b8 4c 0a ff e0 93 04 00 20 d6 13 00
    /// e0 93 04 01 40 42 0f 00`).
    pub const fn gv100_v100_pcie() -> Self {
        Self {
            min_uv: 300_000,
            max_uv: 1_300_000,
            base_uv: 300_000,
            range_uv: 1_000_000,
            pwm_period: 160,
            pwm_raw: 0x80,
            source: 0xff,
            device_type: 4,
        }
    }

    /// Parse the first active entry of a P[27] table (header
    /// `tag/header_size/entry_size/count`, 24-byte `2b1w5d` entries).
    ///
    /// `d1`/`d2` are the V/F minimum/maximum, `d3` the PWM base, `d4` the
    /// span (all 24-bit). `d0 >> 24` is the source byte the stock entry
    /// carries at `+0x2c`; entry byte 2 is the raw PWM field at `+0x08`.
    pub fn parse_vbios(table: &[u8]) -> Option<Self> {
        if table.len() < 4 {
            return None;
        }
        let header = usize::from(table[1]);
        let entry_size = usize::from(table[2]);
        let count = usize::from(table[3]);
        if entry_size < 24 || header > table.len() || count == 0 {
            return None;
        }
        for index in 0..count {
            let offset = header.checked_add(index.checked_mul(entry_size)?)?;
            let entry = table.get(offset..offset.checked_add(entry_size)?)?;
            if !(1..=5).contains(&entry[0]) {
                continue;
            }
            let d1 = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
            let d2 = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]);
            let d3 = u32::from_le_bytes([entry[16], entry[17], entry[18], entry[19]]);
            let d4 = u32::from_le_bytes([entry[20], entry[21], entry[22], entry[23]]);
            return Some(Self {
                min_uv: d1 & 0x00ff_ffff,
                max_uv: d2 & 0x00ff_ffff,
                base_uv: d3 & 0x00ff_ffff,
                range_uv: d4 & 0x00ff_ffff,
                // The VID DAC has 160 steps per volt; the stock entry's
                // `+0x1c` is 0xa0 and its `+0x14` is range/160.
                pwm_period: 160,
                pwm_raw: entry[2],
                source: entry[7],
                // Stock maps the VBIOS device to the PWM board-object type 4
                // (`_nv000275rm` stores it at object +0x914; the PMU handler
                // accepts 2/4/5 and exits on <2).
                device_type: 4,
            });
        }
        None
    }
}

/// `_nv000275rm`'s 23-bit field: `(((x << 10) as i32 >> 31) << 22) | (x & 0xffffff)`.
#[allow(dead_code)]
const fn pack24(value: u32) -> u32 {
    let sign = ((value << 10) as i32 >> 31) as u32;
    (sign << 22) | (value & 0x00ff_ffff)
}

/// Serializes the GV100 stock `VOLT_DEVICE` PWM entry (`0x40` bytes) exactly
/// as `_nv060673rm` + `_nv016574rm` do for this board's P[27] V/F entry.
pub fn write_volt_device_pwm_entry(
    buf: &mut [u8; VOLT_DEVICE_ENTRY_BYTES],
    config: &VbiosVoltConfig,
) {
    let zero = core::hint::black_box(0u8);
    for b in buf.iter_mut() {
        *b = core::hint::black_box(zero);
    }
    // `_nv018078rm` copies the board object's super.type (3), not the VBIOS
    // entry's type (2).
    buf[0x00] = 0x03;
    buf[0x08] = core::hint::black_box(config.pwm_raw); // vb+0x874
    let mut put = |offset: usize, value: u32| {
        let bytes = value.to_le_bytes();
        for j in 0..4 {
            buf[offset + j] = core::hint::black_box(bytes[j]);
        }
    };
    put(0x0c, config.min_uv); // vb+0x878
    put(0x10, config.max_uv); // vb+0x87c
    let step = config.range_uv.checked_div(config.pwm_period).unwrap_or(0);
    put(0x14, step); // vb+0x900
    put(0x18, 0); // vb+0x904
    put(0x1c, config.pwm_period); // vb+0x908
    put(0x20, config.base_uv); // vb+0x90c
    put(0x24, config.range_uv); // vb+0x910
    put(0x28, config.device_type); // vb+0x914: PMU dispatch byte
    put(0x2c, u32::from(config.source)); // vb+0x918
    put(0x30, 0xffff_ffff); // vb+0x91c
}

/// Serializes the GV100 `VOLT_RAIL` BOARDOBJGRP header (`0x20` bytes, `_nv060777rm` `0x6b3c750`).
pub fn write_volt_rail_grp_hdr(
    buf: &mut [u8; VOLT_RAIL_HDR_BYTES],
    obj_mask: u32,
    volt_domain_hal: u8,
) {
    let zero = core::hint::black_box(0u8);
    for b in buf.iter_mut() {
        *b = core::hint::black_box(zero);
    }
    let slots = (32 - obj_mask.leading_zeros()) as u8;
    write_boardobjgrp_e32_header(buf, CLASS_VOLT_RAIL, slots, obj_mask);
    buf[0x0c] = volt_domain_hal;
    let m = obj_mask.to_le_bytes();
    for j in 0..4 {
        buf[0x10 + j] = core::hint::black_box(m[j]);
    }
}

/// Serializes the GV100 stock `VOLT_RAIL` LOGIC entry (`0x50` bytes).
///
/// Stock surface (issue #136 read-back, SXM2-16GB 88.00.4F.00.09): entry
/// type 2 at `+0`, then `ff ff 02 00` at `+0x08`, `03 00` at `+0x0c`,
/// `ff ff` at `+0x0e`, `ff 01` at `+0x12`, `01` at `+0x18`, `bf` at
/// `+0x1c`, `01` at `+0x3d`, `ff ff ff ff` at `+0x46`; the boot-voltage
/// slots our old writer filled (`+0x04`, `+0x28`) are zero in stock before
/// `VOLT_LOAD`.
pub fn write_volt_rail_logic_entry(buf: &mut [u8; VOLT_RAIL_ENTRY_BYTES], _boot_uv: u32) {
    let zero = core::hint::black_box(0u8);
    for b in buf.iter_mut() {
        *b = core::hint::black_box(zero);
    }
    // The PMU's per-entry dispatch accepts type 2 (the `== 2` path).
    buf[0x00] = 0x02;
    // Equation indices: 0xffff (INVALID) at +0x08, then the two perf-equation
    // slots (+0x0a = 2, +0x0c = 3) and the VFE/domain bytes.
    buf[0x08] = 0xff;
    buf[0x09] = 0xff;
    buf[0x0a] = 0x02;
    buf[0x0c] = 0x03;
    buf[0x0e] = 0xff;
    buf[0x0f] = 0xff;
    buf[0x12] = 0xff;
    buf[0x13] = 0x01;
    buf[0x18] = 0x01;
    buf[0x1c] = 0xbf;
    buf[0x3d] = 0x01;
    for b in &mut buf[0x46..0x4a] {
        *b = core::hint::black_box(0xffu8);
    }
}

/// Serializes the GV100 `VOLT_POLICY` BOARDOBJGRP header (`0x10` bytes, `_nv016606rm`).
pub fn write_volt_policy_grp_hdr(
    buf: &mut [u8; VOLT_POLICY_HDR_BYTES],
    obj_mask: u32,
    perf_core_vf_seq_policy_idx: u8,
) {
    let zero = core::hint::black_box(0u8);
    for b in buf.iter_mut() {
        *b = core::hint::black_box(zero);
    }
    let slots = (32 - obj_mask.leading_zeros()) as u8;
    write_boardobjgrp_e32_header(buf, CLASS_VOLT_POLICY, slots, obj_mask);
    buf[0x0c] = perf_core_vf_seq_policy_idx;
}

/// Serializes the GV100 stock `VOLT_POLICY` SINGLE_RAIL entry (`0x20` bytes).
///
/// Stock surface (issue #136 read-back): super.type 4 at `+0`, `0xc8` at
/// `+0x08` and 50000 at `+0x10`; the single rail index is 0. Type 4 is
/// the value the PMU's per-entry dispatch accepts.
pub fn write_volt_policy_single_rail_entry(buf: &mut [u8; VOLT_POLICY_ENTRY_BYTES], _rail_idx: u8) {
    let zero = core::hint::black_box(0u8);
    for b in buf.iter_mut() {
        *b = core::hint::black_box(zero);
    }
    buf[0x00] = 0x04;
    buf[0x08] = 0xc8;
    let value = 50_000u16.to_le_bytes();
    buf[0x10] = value[0];
    buf[0x11] = value[1];
}

/// Builds a `RM_PMU_UNIT_VOLT` `BOARDOBJ_GRP_CMD` RPC (`_nv012207rm`, `0x14` bytes).
pub fn build_volt_boardobjgrp_set_rpc(class_id: u8) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    let mut rpc = [0u8; RPC_SIZE_BOARDOBJGRP_CMD];
    rpc[0] = 0x00;
    rpc[1] = UNIT_VOLT;
    rpc[2] = FUNC_BOARDOBJ_GRP_CMD;
    rpc[0x10] = class_id;
    rpc[0x11] = 0x00; // bCopyOut = false (CMD_SET)
    rpc
}

/// Builds a `RM_PMU_RPC_ID_VOLT_LOAD` RPC (`_nv060702rm` `0x6b46a30`, `0x10` bytes).
pub fn build_volt_load_rpc() -> [u8; RPC_SIZE_VOLT_LOAD] {
    let mut rpc = [0u8; RPC_SIZE_VOLT_LOAD];
    rpc[0] = 0x00;
    rpc[1] = UNIT_VOLT;
    rpc[2] = FUNC_VOLT_LOAD;
    rpc
}

/// Builds a `RM_PMU_RPC_ID_VOLT_VOLT_RAIL_GET_VOLTAGE` RPC (`_nv060955rm` `0x6b3b340`, `0x18` bytes).
pub fn build_volt_rail_get_voltage_rpc(rail_idx: u8) -> [u8; RPC_SIZE_VOLT_RAIL_GET_VOLTAGE] {
    let mut rpc = [0u8; RPC_SIZE_VOLT_RAIL_GET_VOLTAGE];
    rpc[0] = 0x00;
    rpc[1] = UNIT_VOLT;
    rpc[2] = FUNC_VOLT_RAIL_GET_VOLTAGE;
    rpc[0x14] = rail_idx;
    rpc
}

/// Extracts `voltageuV` from a completed `VOLT_RAIL_GET_VOLTAGE` RPC reply (`+0x10`).
pub fn parse_volt_rail_get_voltage_reply(rpc: &[u8; RPC_SIZE_VOLT_RAIL_GET_VOLTAGE]) -> u32 {
    u32::from_le_bytes([rpc[0x10], rpc[0x11], rpc[0x12], rpc[0x13]])
}

/// Fills the stock 8 x 0x18 rail payload shared by VOLT func 2 and func 5.
///
/// The 2026-12-04 live BAR3 capture shows entry 0 as
/// `{rail, target, floor, 12 zero bytes}` and entries 1..7 as
/// `{0xffffffff, 28 zero bytes}`. The floor is a raw PMU value (the live
/// calibration used 693,750 uV, below the 718,750 uV boot point), so only the
/// target is clamped by the driver's safety policy.
fn init_volt_8rail_rpc<const N: usize>(
    rpc: &mut [u8; N],
    func: u8,
    client_id: u8,
    rail_idx: u8,
    target_uv: u32,
    floor_uv: u32,
) {
    let zero = core::hint::black_box(0u8);
    for byte in rpc.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    if N < RPC_SIZE_VOLT_SET_VOLTAGE {
        return;
    }
    let target = clamp_safe_volt_uv(target_uv).to_le_bytes();
    let floor = floor_uv.to_le_bytes();
    rpc[1] = UNIT_VOLT;
    rpc[2] = func;
    rpc[0x10] = client_id;
    rpc[0x14] = 1;
    rpc[0x18..0x1c].copy_from_slice(&u32::from(rail_idx).to_le_bytes());
    rpc[0x1c..0x20].copy_from_slice(&target);
    rpc[0x20..0x24].copy_from_slice(&floor);
    for index in 1..8 {
        let at = 0x18 + index * 0x18;
        rpc[at..at + 4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    }
}

/// Initializes a `RM_PMU_RPC_ID_VOLT_VOLT_SET_VOLTAGE` RPC (`_nv060974rm`
/// `0x9c5f20`, `0xd8` bytes).
///
/// Recovered layout: `rpc[0x10]` is the client (`1` = PERF_CORE_VF_SEQ),
/// `rpc[0x14]` is `input[0]` (1), and `rpc[0x18..0xd8]` is the 0xC0-byte
/// caller struct. Entry 0 carries the rail, target and floor; entries 1..7
/// mark the inactive rails with `0xffffffff`. This wrapper uses the target as
/// the floor; `init_volt_set_voltage_rpc_floor` carries the captured floor.
pub fn init_volt_set_voltage_rpc(
    rpc: &mut [u8; RPC_SIZE_VOLT_SET_VOLTAGE],
    client_id: u8,
    rail_idx: u8,
    target_uv: u32,
) {
    init_volt_set_voltage_rpc_floor(rpc, client_id, rail_idx, target_uv, target_uv);
}

/// `VOLT_SET_VOLTAGE` with the floor at `+0x20` (live stock shape).
pub fn init_volt_set_voltage_rpc_floor(
    rpc: &mut [u8; RPC_SIZE_VOLT_SET_VOLTAGE],
    client_id: u8,
    rail_idx: u8,
    target_uv: u32,
    floor_uv: u32,
) {
    init_volt_8rail_rpc(
        rpc,
        FUNC_VOLT_SET_VOLTAGE,
        client_id,
        rail_idx,
        target_uv,
        floor_uv,
    );
}

/// Initializes the `RM_PMU_RPC_ID_VOLT_VOLT_SANITY_CHECK` RPC
/// (`_nv060973rm` `0x9c6060`, func 5, `0xd8` bytes).
///
/// The builder is a byte-for-byte sibling of the SET builder: same client at
/// `+0x10`, same `input[0]` at `+0x14`, same 0xC0-byte struct at `+0x18`, and
/// the same target microvolts at `+0x1c`. Stock sends it as #257, immediately
/// before the CLK func `0x0b` (#258) and the first SET (#259).
pub fn init_volt_sanity_rpc(
    rpc: &mut [u8; RPC_SIZE_VOLT_SANITY_CHECK],
    client_id: u8,
    target_uv: u32,
) {
    init_volt_8rail_rpc(rpc, FUNC_VOLT_SANITY_CHECK, client_id, 0, target_uv, 0);
}

/// Stock func-5 sanity with the floor at `+0x20`.
///
/// The pinned vector had `+0x20 = 656,250 uV` (the 877 MHz fixed domain), so
/// the floor is a fixed-domain rail value, not the previous target and not a
/// clamped target. The target at `+0x1c` keeps the normal clamp.
pub fn init_volt_sanity_rpc_floor(
    rpc: &mut [u8; RPC_SIZE_VOLT_SANITY_CHECK],
    client_id: u8,
    target_uv: u32,
    floor_uv: u32,
) {
    init_volt_sanity_rpc(rpc, client_id, target_uv);
    let floor = floor_uv.to_le_bytes();
    rpc[0x20..0x24].copy_from_slice(&floor);
}

/// VBIOS `BIT 'P'` (`0x50`) Performance Table pointers parsed from a GPU's VBIOS ROM
/// (`_nv060700rm` / `_nv016598rm`, `GPU_PREREQ` 6/7 V/F init).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BitPerfTables {
    pub pstate_ptr: u32,
    pub vfe_var_ptr: u32,
    pub vfe_equ_ptr: u32,
    pub volt_rail_ptr: u32,
    pub volt_device_ptr: u32,
    pub volt_policy_ptr: u32,
    pub clk_domain_ptr: u32,
    pub clk_prog_ptr: u32,
    pub clk_vf_point_ptr: u32,
}

impl BitPerfTables {
    /// Parses a VBIOS `BIT 'P'` (`0x50`) token payload (v2, >= 0x64 bytes) to extract
    /// the ROM offsets of the VOLT, VFE, and CLK BOARDOBJGRP tables.
    pub fn parse_bit_p_token(token: &[u8]) -> Option<Self> {
        if token.len() < 0x5c {
            return None;
        }
        let rd32 = |off: usize| -> u32 {
            if off + 4 <= token.len() {
                u32::from_le_bytes([token[off], token[off + 1], token[off + 2], token[off + 3]])
            } else {
                0
            }
        };
        Some(Self {
            pstate_ptr: rd32(0x00),
            vfe_var_ptr: rd32(0x40),
            vfe_equ_ptr: rd32(0x44),
            volt_rail_ptr: rd32(0x4c),
            volt_device_ptr: rd32(0x50),
            volt_policy_ptr: rd32(0x54),
            clk_domain_ptr: rd32(0x28),
            clk_prog_ptr: rd32(0x2c),
            clk_vf_point_ptr: rd32(0x30),
        })
    }
}

/// Ordered PMU `BOARDOBJGRP` + `LOAD` RPC initialization steps matching 580.178.04
/// `_nv060700rm` & `_nv016598rm` (`GPU_PREREQ` 6/7) for safe all-bin GV100 V/F boost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VfInitStep {
    pub unit_id: u8,
    pub func_id: u8,
    pub class_id: u8,
}

/// Exact 580.178.04 PMU V/F BOARDOBJGRP + LOAD sequence (`VFE -> THERM -> VOLT -> CLK -> PERF`).
pub const GV100_VF_INIT_SEQUENCE: [VfInitStep; 10] = [
    VfInitStep {
        unit_id: 0x0b,
        func_id: 0x00,
        class_id: 0x01,
    }, // PERF VFE_VAR
    VfInitStep {
        unit_id: 0x0b,
        func_id: 0x00,
        class_id: 0x02,
    }, // PERF VFE_EQU
    VfInitStep {
        unit_id: 0x08,
        func_id: 0x00,
        class_id: 0x01,
    }, // THERM_DEVICE
    VfInitStep {
        unit_id: UNIT_VOLT,
        func_id: FUNC_BOARDOBJ_GRP_CMD,
        class_id: CLASS_VOLT_DEVICE,
    },
    VfInitStep {
        unit_id: UNIT_VOLT,
        func_id: FUNC_BOARDOBJ_GRP_CMD,
        class_id: CLASS_VOLT_RAIL,
    },
    VfInitStep {
        unit_id: UNIT_VOLT,
        func_id: FUNC_BOARDOBJ_GRP_CMD,
        class_id: CLASS_VOLT_POLICY,
    },
    VfInitStep {
        unit_id: UNIT_VOLT,
        func_id: FUNC_VOLT_LOAD,
        class_id: 0,
    },
    VfInitStep {
        unit_id: 0x0c,
        func_id: 0x00,
        class_id: 0x01,
    }, // CLK_DOMAIN
    VfInitStep {
        unit_id: 0x0c,
        func_id: 0x00,
        class_id: 0x02,
    }, // CLK_PROG
    VfInitStep {
        unit_id: 0x0c,
        func_id: 0x00,
        class_id: 0x03,
    }, // CLK_VF_POINT
];

/// The frequency at which the PMU evaluates the VFE voltage curve.
///
/// `xmm2333/Tesla-v100-vbios-research/docs/notes.md` §4: the PMU looks the
/// curve up at `target - A0 + |VFE offset|`, where `A0` is the factory
/// clock offset (s32 kHz, 0 on this board) and the VFE offset is the
/// constant-MHz equation linked from GPC root 9. A positive A0 shifts the
/// lookup down (undervolt at the same clock); the offset compensates.
#[inline]
pub const fn vfe_lookup_mhz(target_mhz: u32, a0_mhz: i32, vfe_offset_mhz: i32) -> u32 {
    let shifted = target_mhz as i64 - a0_mhz as i64 + (vfe_offset_mhz as i64).abs();
    if shifted < 0 {
        0
    } else if shifted > u32::MAX as i64 {
        u32::MAX
    } else {
        shifted as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voltage_clamps_and_vf_curve_are_safe() {
        assert_eq!(clamp_safe_volt_uv(500_000), MIN_SAFE_VOLT_UV);
        assert_eq!(clamp_safe_volt_uv(1_500_000), MAX_SAFE_VOLT_UV);
        assert_eq!(MIN_SAFE_VOLT_UV, BOOT_VOLT_UV);
        assert_eq!(vid_duty_to_uv(67, 160), 718_750);
        assert_eq!(stock_vid_duty_for_ndiv(173), 68);
        assert_eq!(stock_vid_duty_for_ndiv(179), 72);
        assert_eq!(target_volt_uv_for_ndiv(172), 718_750);
        assert_eq!(target_volt_uv_for_ndiv(184), 781_250);
        assert_eq!(target_volt_uv_for_ndiv(190), 806_250);
        assert_eq!(target_volt_uv_for_ndiv(204), 862_500);
        assert!(target_volt_uv_for_ndiv(250) <= MAX_SAFE_VOLT_UV);
    }

    #[test]
    fn the_1380_point_is_rom_anchored() {
        // VBIOS search (256 KiB image, 88.00.48.00.02): `775000` occurs once,
        // at `0x32f64`; `781250` does not occur at all. The idle point is a
        // ROM constant, the loaded point is the PMU's +1 VID step.
        assert_eq!(P0_1380_IDLE_UV, 775_000);
        assert_eq!(P0_1380_LOADED_UV, 781_250);
        assert_eq!(P0_1380_LOADED_UV - P0_1380_IDLE_UV, 6_250);
        assert_eq!(vid_duty_to_uv(76, BOOT_VID_PERIOD), P0_1380_IDLE_UV);
        assert_eq!(vid_duty_to_uv(77, BOOT_VID_PERIOD), P0_1380_LOADED_UV);
        assert_eq!(stock_vid_duty_for_ndiv(184), 77);
        assert_eq!(target_volt_uv_for_ndiv(184), P0_1380_LOADED_UV);
        assert_eq!(target_volt_uv_for_ndiv(172), BOOT_VOLT_UV);
    }

    #[test]
    fn stock_volt_calibration_matches_the_trace() {
        assert_eq!(STOCK_VOLT_CALIBRATION_UV, [650_000, 737_500, 718_750]);
        assert_eq!(STOCK_VOLT_CALIBRATION_UV[2], BOOT_VOLT_UV);
        // Not a monotonic ramp: the last SET returns to the boot rail.
        assert!(STOCK_VOLT_CALIBRATION_UV[1] > STOCK_VOLT_CALIBRATION_UV[2]);
    }

    #[test]
    fn sanity_floor_is_raw_at_20() {
        let mut rpc = [0u8; RPC_SIZE_VOLT_SANITY_CHECK];
        init_volt_sanity_rpc_floor(&mut rpc, VOLT_CLIENT_PERF_CORE_VF_SEQ, 737_500, 656_250);
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            737_500
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x20..0x24].try_into().unwrap()),
            656_250
        );
    }

    #[test]
    fn voltage_stepping_uses_the_stock_step_size() {
        // The local helper advances by the observed 18,750 uV stock step. The
        // stock trace's SETs are 650,000 (#247), 737,500 (#259) and 718,750
        // (#275) — not a three-step climb — so the intermediate values below
        // are the helper's, not the stock sequence.
        assert_eq!(BOOT_VOLT_UV, 718_750);
        let target_184 = target_volt_uv_for_ndiv(184);
        assert_eq!(target_184, 781_250);
        let s1 = next_volt_step_uv(BOOT_VOLT_UV, target_184);
        let s2 = next_volt_step_uv(s1, target_184);
        let s3 = next_volt_step_uv(s2, target_184);
        let s4 = next_volt_step_uv(s3, target_184);
        assert_eq!((s1, s2, s3, s4), (737_500, 756_250, 775_000, 781_250));
        assert_eq!(next_volt_step_uv(s4, target_184), 781_250);

        let mut cur = BOOT_VOLT_UV;
        let target = target_volt_uv_for_ndiv(190);
        let mut steps = 0;
        while cur != target {
            let next = next_volt_step_uv(cur, target);
            assert!(next - cur <= MAX_VOLT_STEP_UV);
            cur = next;
            steps += 1;
        }
        assert_eq!(steps, 5); // 718.75 -> 737.5 -> 756.25 -> 775 -> 793.75 -> 806.25 mV
    }

    #[test]
    fn parses_live_v100_sxm2_volt_device_fixture() {
        // Exact header + 2 active entries from 0000:1a:00.0 PROM 0x348a8 (BIT P[20]).
        let mut tbl = [0u8; 10 + 4 * 28];
        tbl[..10].copy_from_slice(&[0x10, 0x0a, 0x1c, 0x04, 0xff, 0xff, 0x01, 0xe0, 0x01, 0x00]);
        let e0 = 10;
        tbl[e0] = 0x01;
        tbl[e0 + 24..e0 + 26].copy_from_slice(&5_000u16.to_le_bytes());
        let e1 = 10 + 28;
        tbl[e1] = 0x01;
        tbl[e1 + 24..e1 + 26].copy_from_slice(&5_000u16.to_le_bytes());

        let mut out = [VbiosVoltDevice {
            index: 0,
            dev_type: 0,
            pwm_period_raw: 0,
            volt_step_uv: 0,
            min_uv: 0,
            max_uv: 0,
        }; 4];
        let n = parse_vbios_volt_devices(&tbl, &mut out);
        assert_eq!(n, 2);
        assert_eq!(out[0].volt_step_uv, 5_000);
        assert_eq!(out[1].index, 1);
    }

    #[test]
    fn parses_active_volt_devices_past_disabled_leading_slots() {
        // 8 slots: slots 0..4 disabled (0x00/0xff), slots 4 and 6 active.
        let mut tbl = [0u8; 10 + 8 * 28];
        tbl[..10].copy_from_slice(&[0x10, 0x0a, 0x1c, 0x08, 0xff, 0xff, 0x01, 0xe0, 0x01, 0x00]);
        for i in 0..4 {
            tbl[10 + i * 28] = if i % 2 == 0 { 0x00 } else { 0xff };
        }
        let e4 = 10 + 4 * 28;
        tbl[e4] = 0x03;
        tbl[e4 + 24..e4 + 26].copy_from_slice(&6_250u16.to_le_bytes());
        let e6 = 10 + 6 * 28;
        tbl[e6] = 0x01;
        tbl[e6 + 24..e6 + 26].copy_from_slice(&5_000u16.to_le_bytes());

        let mut out = [VbiosVoltDevice {
            index: 0,
            dev_type: 0,
            pwm_period_raw: 0,
            volt_step_uv: 0,
            min_uv: 0,
            max_uv: 0,
        }; 4];
        let n = parse_vbios_volt_devices(&tbl, &mut out);
        assert_eq!(n, 2);
        assert_eq!(out[0].index, 4);
        assert_eq!(out[0].dev_type, 0x03);
        assert_eq!(out[0].volt_step_uv, 6_250);
        assert_eq!(out[1].index, 6);
        assert_eq!(out[1].dev_type, 0x01);
    }

    #[test]
    fn parses_the_board_vf_entry() {
        // PROM 0x588b: header 10 04 18 01, first active entry of the real
        // 88.00.48.00.02 V100-PCIE-32GB P[27] table.
        let mut table = [0u8; 4 + 24];
        table[..4].copy_from_slice(&[0x10, 0x04, 0x18, 0x01]);
        table[4..].copy_from_slice(&[
            0x02, 0x00, 0x80, 0x00, 0xb8, 0x4c, 0x0a, 0xff, 0xe0, 0x93, 0x04, 0x00, 0x20, 0xd6,
            0x13, 0x00, 0xe0, 0x93, 0x04, 0x01, 0x40, 0x42, 0x0f, 0x00,
        ]);
        let config = VbiosVoltConfig::parse_vbios(&table).expect("active entry");
        assert_eq!(config, VbiosVoltConfig::gv100_v100_pcie());
        assert_eq!(config.min_uv, 300_000);
        assert_eq!(config.max_uv, 1_300_000);
        assert_eq!(config.base_uv, 300_000);
        assert_eq!(config.range_uv, 1_000_000);
        assert_eq!(config.pwm_raw, 0x80);
        assert_eq!(config.source, 0xff);
        assert_eq!(config.pwm_period, 160);
        assert_eq!(config.device_type, 4);
    }

    #[test]
    fn volt_device_entry_matches_the_stock_surface() {
        // Issue #136 stock read-back (SXM2-16GB, same P[27] entry shape):
        // 03 .. 80, 300000, 1300000, 6250, 0, 160, 300000, 1000000, 4, ff,
        // ffffffff. This is the exact entry the PMU parses; its +0x28 byte
        // (4) is the device type the ucode dispatches on.
        let mut entry = [0u8; VOLT_DEVICE_ENTRY_BYTES];
        write_volt_device_pwm_entry(&mut entry, &VbiosVoltConfig::gv100_v100_pcie());
        assert_eq!(entry[0], 0x03);
        assert_eq!(entry[0x01..0x08], [0u8; 7]);
        assert_eq!(entry[0x08], 0x80);
        assert_eq!(
            u32::from_le_bytes(entry[0x0c..0x10].try_into().unwrap()),
            300_000
        );
        assert_eq!(
            u32::from_le_bytes(entry[0x10..0x14].try_into().unwrap()),
            1_300_000
        );
        assert_eq!(
            u32::from_le_bytes(entry[0x14..0x18].try_into().unwrap()),
            6_250
        );
        assert_eq!(u32::from_le_bytes(entry[0x18..0x1c].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(entry[0x1c..0x20].try_into().unwrap()),
            160
        );
        assert_eq!(
            u32::from_le_bytes(entry[0x20..0x24].try_into().unwrap()),
            300_000
        );
        assert_eq!(
            u32::from_le_bytes(entry[0x24..0x28].try_into().unwrap()),
            1_000_000
        );
        assert_eq!(u32::from_le_bytes(entry[0x28..0x2c].try_into().unwrap()), 4);
        assert_eq!(
            u32::from_le_bytes(entry[0x2c..0x30].try_into().unwrap()),
            0xff
        );
        assert_eq!(
            u32::from_le_bytes(entry[0x30..0x34].try_into().unwrap()),
            0xffff_ffff
        );
    }

    #[test]
    fn volt_set_voltage_rpc_matches_the_live_8rail_payload() {
        let mut rpc = [0u8; RPC_SIZE_VOLT_SET_VOLTAGE];
        init_volt_set_voltage_rpc_floor(
            &mut rpc,
            VOLT_CLIENT_PERF_CORE_VF_SEQ,
            0,
            737_500,
            693_750,
        );
        assert_eq!(rpc[0], 0);
        assert_eq!(rpc[1], UNIT_VOLT);
        assert_eq!(rpc[2], FUNC_VOLT_SET_VOLTAGE);
        assert_eq!(rpc[0x10], VOLT_CLIENT_PERF_CORE_VF_SEQ);
        assert_eq!(u32::from_le_bytes(rpc[0x14..0x18].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(rpc[0x18..0x1c].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            737_500
        );
        // The floor is raw: the live calibration used 693,750 uV, below boot.
        assert_eq!(
            u32::from_le_bytes(rpc[0x20..0x24].try_into().unwrap()),
            693_750
        );
        for index in 1..8 {
            let at = 0x18 + index * 0x18;
            assert_eq!(
                u32::from_le_bytes(rpc[at..at + 4].try_into().unwrap()),
                0xffff_ffff,
                "inactive rail {index}"
            );
            for byte in &rpc[at + 4..at + 0x18] {
                assert_eq!(*byte, 0, "inactive rail {index} tail");
            }
        }
        // Overvolt target is clamped; the floor stays raw.
        init_volt_set_voltage_rpc_floor(
            &mut rpc,
            VOLT_CLIENT_PERF_CORE_VF_SEQ,
            0,
            1_400_000,
            693_750,
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            MAX_SAFE_VOLT_UV
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x20..0x24].try_into().unwrap()),
            693_750
        );
    }

    #[test]
    fn volt_sanity_rpc_carries_the_same_8rail_payload() {
        let mut rpc = [0u8; RPC_SIZE_VOLT_SANITY_CHECK];
        init_volt_sanity_rpc_floor(&mut rpc, VOLT_CLIENT_PERF_CORE_VF_SEQ, 737_500, 693_750);
        assert_eq!(rpc[0], 0);
        assert_eq!(rpc[1], UNIT_VOLT);
        assert_eq!(rpc[2], FUNC_VOLT_SANITY_CHECK);
        assert_eq!(rpc[0x10], VOLT_CLIENT_PERF_CORE_VF_SEQ);
        assert_eq!(u32::from_le_bytes(rpc[0x14..0x18].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            737_500
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x20..0x24].try_into().unwrap()),
            693_750
        );
        for index in 1..8 {
            let at = 0x18 + index * 0x18;
            assert_eq!(
                u32::from_le_bytes(rpc[at..at + 4].try_into().unwrap()),
                0xffff_ffff
            );
        }
        // The legacy non-floor builder leaves the floor zero but still marks
        // the inactive rails.
        init_volt_sanity_rpc(&mut rpc, VOLT_CLIENT_PERF_CORE_VF_SEQ, 737_500);
        assert_eq!(u32::from_le_bytes(rpc[0x20..0x24].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(rpc[0x30..0x34].try_into().unwrap()),
            0xffff_ffff
        );
    }

    #[test]
    fn bit_p_perf_table_parser_and_vf_init_sequence_match_580_rea() {
        let mut token = [0u8; 0x64];
        token[0x28..0x2c].copy_from_slice(&0x1000u32.to_le_bytes());
        token[0x40..0x44].copy_from_slice(&0x2000u32.to_le_bytes());
        token[0x4c..0x50].copy_from_slice(&0x3000u32.to_le_bytes());
        token[0x50..0x54].copy_from_slice(&0x3100u32.to_le_bytes());
        token[0x54..0x58].copy_from_slice(&0x3200u32.to_le_bytes());
        let parsed = BitPerfTables::parse_bit_p_token(&token).unwrap();
        assert_eq!(parsed.clk_domain_ptr, 0x1000);
        assert_eq!(parsed.vfe_var_ptr, 0x2000);
        assert_eq!(parsed.volt_rail_ptr, 0x3000);
        assert_eq!(parsed.volt_device_ptr, 0x3100);
        assert_eq!(parsed.volt_policy_ptr, 0x3200);
        assert_eq!(GV100_VF_INIT_SEQUENCE.len(), 10);
        assert_eq!(GV100_VF_INIT_SEQUENCE[6].func_id, FUNC_VOLT_LOAD);
    }

    #[test]
    fn vfe_lookup_applies_the_a0_and_offset_formula() {
        // A0 = 0, offset = 0 on this board: lookup = target.
        assert_eq!(vfe_lookup_mhz(1380, 0, 0), 1380);
        // A0 shifts the lookup down; the VFE offset compensates.
        assert_eq!(vfe_lookup_mhz(1380, 100, -150), 1430);
        assert_eq!(vfe_lookup_mhz(1380, 100, 150), 1430);
        assert_eq!(vfe_lookup_mhz(100, 200, 0), 0);
    }
}
