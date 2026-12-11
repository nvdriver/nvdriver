//! GV100 PMU `RM_PMU_UNIT_VOLT` (`0x0e`) Level-3 HS dynamic voltage scaling.
//!
//! All unit IDs, RPC function IDs, super-surface offsets, VBIOS table offsets, and packed
//! BOARDOBJGRP layouts are recovered verbatim from proprietary R580 `nv-kernel.o_binary`:
//! - `RM_PMU_UNIT_VOLT = 0x0e`:
//!   - `BOARDOBJ_GRP_CMD` (`func = 0`, `_nv012206rm` / `_nv012207rm`, `rpc_size = 0x14`,
//!     `scratch_bytes = max(hdrSize, entrySize)` per `_nv017933rm`)
//!   - `VOLT_SET_VOLTAGE` (`func = 2`, `_nv060974rm` / `_nv060981rm`, `rpc_size = 0xd8`)
//!   - `VOLT_LOAD` (`func = 3`, `_nv060702rm` / `_nv060709rm`, `rpc_size = 0x10`)
//!   - `VOLT_RAIL_GET_VOLTAGE` (`func = 4`, `_nv060955rm` / `_nv060962rm`, `rpc_size = 0x18`)
//!   - `VOLT_SANITY_CHECK` (`func = 5`, `_nv060973rm` / `_nv060980rm`, `rpc_size = 0xd8`)
//! - Super-surface `CMD_SET` regions (GV100 `0x20_7a00`):
//!   - `VOLT_DEVICE` (`classId = 0x13`, `_nv060941rm` / `_nv060948rm`): `off=0x1e4b50, hdr=0x10, entry=0x40, fb=0x810`
//!   - `VOLT_RAIL` (`classId = 0x12`, `_nv060968rm` / `_nv060975rm`): `off=0x1e5770, hdr=0x20, entry=0x50, fb=0xa20`
//!   - `VOLT_POLICY` (`classId = 0x14`, `_nv060945rm` / `_nv060952rm`): `off=0x1e5360, hdr=0x10, entry=0x20, fb=0x410`
//! - Upload order (`_nv060700rm` / `_nv060707rm` -> `_nv060702rm` / `_nv060709rm`, after
//!   `PERF`+`PMGR` groups, `PMGR_LOAD`, `PMGR_GPIO_INIT_CFG`, and `THERM` prerequisites):
//!   1. `VOLT_DEVICE` (`classId = 0x13`, `scratch = 0x40`)
//!   2. `VOLT_RAIL` (`classId = 0x12`, `scratch = 0x50`, sent twice for `voltRailsDynamicUpdate`)
//!   3. `VOLT_POLICY` (`classId = 0x14`, `scratch = 0x20`)
//!   4. `VOLT_LOAD` (`unit = 0x0e, func = 3`, `scratch = 0`)
use crate::gpu::pmu_pmgr::{build_unit_boardobjgrp_cmd_rpc, write_boardobjgrp_e32_header};
use crate::le;

/// `RM_PMU_UNIT_THERM` (`0x14`, `_nv059036rm` `0xa78e18`, `_nv058901rm` `0xa74a3b`),
/// required before `VOLT_LOAD` whenever `PWR_DEVICE_BA14HW` + `PWR_EQUATION_LEAKAGE`
/// are loaded (PMU `0x196de` -> `0x258bf` -> `0x19b72` reads `Therm.thermChannels`).
pub const UNIT_THERM: u8 = 0x14;
pub const CLASS_THERM_DEVICE: u8 = 0x22;
pub const CLASS_THERM_CHANNEL: u8 = 0x23;

/// GV100 super-surface offsets & layouts for `THERM_DEVICE` / `THERM_CHANNEL` `CMD_SET`
/// (`_nv059036rm` `0xa78e0d`, `_nv058901rm` `0xa74a30`, PMU `0x08d80` / `0x08e5a`).
pub const SS_OFF_THERM_DEVICE_SET: u32 = 0x0003_c4b0;
pub const SS_SIZE_THERM_DEVICE_SET: u32 = 0x0410;
pub const THERM_DEVICE_HDR_BYTES: usize = 0x10;
pub const THERM_DEVICE_ENTRY_BYTES: usize = 0x20;

pub const SS_OFF_THERM_CHANNEL_SET: u32 = 0x0003_94b0;
pub const SS_SIZE_THERM_CHANNEL_SET: u32 = 0x3000;
pub const THERM_CHANNEL_HDR_BYTES: usize = 0x30;
pub const THERM_CHANNEL_ENTRY_BYTES: usize = 0x30;
/// Number of `THERM_CHANNEL` slots (`0..16`) populated with internal GPU TSENSE
/// (`THERM_DEVICE[0]`) so any VBIOS `PWR_EQUATION_LEAKAGE` `thermChannelIdx` resolves.
pub const THERM_CHANNEL_SLOTS: usize = 16;
/// `NV2080_CTRL_THERMAL_THERM_DEVICE_CLASS_GPU` (`0x01`, PMU `0x08cee` -> `0x08dcb`).
pub const THERM_DEVICE_TYPE_GPU: u8 = 0x01;
/// `NV2080_CTRL_THERMAL_THERM_CHANNEL_CLASS_DEVICE` (`0x01`, PMU `0x08def` -> `0x08ec2`).
pub const THERM_CHANNEL_TYPE_DEVICE: u8 = 0x01;
/// Highest valid `thermDeviceTempValueGet_GPU` provider index (`0..=9`, PMU `0x02de1`).
pub const THERM_GPU_PROV_MAX: u8 = 9;

/// `RM_PMU_UNIT_VOLT` (`0x0e`).
pub const UNIT_VOLT: u8 = 0x0e;
/// `RM_PMU_RPC_ID_VOLT_BOARD_OBJ_GRP_CMD` (`0x00`).
pub const FUNC_BOARDOBJ_GRP_CMD: u8 = 0x00;
/// `RM_PMU_RPC_ID_VOLT_VOLT_SET_VOLTAGE` (`0x02`).
pub const FUNC_VOLT_SET_VOLTAGE: u8 = 0x02;
/// `RM_PMU_RPC_ID_VOLT_LOAD` (`0x03`).
pub const FUNC_VOLT_LOAD: u8 = 0x03;
/// `RM_PMU_RPC_ID_VOLT_VOLT_RAIL_GET_VOLTAGE` (`0x04`).
pub const FUNC_VOLT_RAIL_GET_VOLTAGE: u8 = 0x04;
/// `RM_PMU_RPC_ID_VOLT_VOLT_SANITY_CHECK` (`0x05`).
pub const FUNC_VOLT_SANITY_CHECK: u8 = 0x05;

/// BOARDOBJGRP class IDs for `RM_PMU_UNIT_VOLT`.
pub const CLASS_VOLT_RAIL: u8 = 0x12;
pub const CLASS_VOLT_DEVICE: u8 = 0x13;
pub const CLASS_VOLT_POLICY: u8 = 0x14;

/// GV100 super-surface offsets & layouts (`CMD_SET`, 580.178.04).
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

/// GV100 super-surface offset & layout for `VOLT_RAIL` `CMD_GET_STATUS` (`bCopyOut = 1`,
/// `_nv060968rm` `0x9cafa3` / `_nv060975rm+0x104` and PMU ucode `0x24d8c` -> `0x2499a`).
pub const SS_OFF_VOLT_RAIL_GET_STATUS: u32 = 0x001e_6da0;
pub const SS_SIZE_VOLT_RAIL_GET_STATUS: u32 = 0x0c10;
pub const VOLT_RAIL_STATUS_HDR_BYTES: usize = 0x10;
pub const VOLT_RAIL_STATUS_ENTRY_BYTES: usize = 0x60;

/// Exact RPC buffer sizes from R580 (`580.178.04` / `580.196.07`).
pub const RPC_SIZE_BOARDOBJGRP_CMD: usize = 0x14;
pub const RPC_SIZE_VOLT_LOAD: usize = 0x10;
pub const RPC_SIZE_VOLT_RAIL_GET_VOLTAGE: usize = 0x18;
pub const RPC_SIZE_VOLT_SET_VOLTAGE: usize = 0xd8;

/// GV100 VOLT domain HALs (`_nv000915rm` v1x: `0 -> 0, 1 -> 1`; v2x: `0 -> 0, 1 -> 2`).
pub const VOLT_DOMAIN_HAL_SINGLE_RAIL: u8 = 0x00;
pub const VOLT_DOMAIN_HAL_SPLIT_RAIL_V1X: u8 = 0x01;
pub const VOLT_DOMAIN_HAL_SPLIT_RAIL: u8 = 0x02;
/// `NV2080_CTRL_VOLT_VOLT_DOMAIN_LOGIC` (`0x01`) / `_SRAM` (`0x02`).
pub const VOLT_DOMAIN_LOGIC: u8 = 0x01;
pub const VOLT_DOMAIN_SRAM: u8 = 0x02;
/// `NV2080_CTRL_VOLT_VOLT_RAIL_TYPE_3X` (`0x02`, `_nv000915rm` on GV100).
pub const VOLT_RAIL_TYPE_3X: u8 = 0x02;
/// `NV2080_CTRL_VOLT_VOLT_DEVICE_TYPE_PWM` (`0x03`, mapped from VBIOS type `0x02` in `_nv000275rm`).
pub const VOLT_DEVICE_TYPE_PWM: u8 = 0x03;
/// `NV2080_CTRL_VOLT_VOLT_DEVICE_OPERATION_TYPE_*` (`(param1 >> 24) + 1`, raw `0..=3` per `_nv000275rm`).
pub const VOLT_DEV_OP_DEFAULT: u8 = 0x01;
pub const VOLT_DEV_OP_LPWR_SLEEP_STATE: u8 = 0x02;
pub const VOLT_DEV_OP_IPC_VMIN: u8 = 0x03;
pub const VOLT_DEV_OP_DEFAULT_THERM: u8 = 0x04;
/// `RM_PMU_PMGR_PWM_SOURCE_THERM_*` (`_nv000275rm`, `.text+0x2a9290`).
pub const PWM_SOURCE_THERM_VID_PWM_0: u8 = 0x04;
pub const PWM_SOURCE_THERM_VID_PWM_1: u8 = 0x05;
pub const PWM_SOURCE_THERM_VID_PWM_0_SLEEP: u8 = 0x0e;
pub const PWM_SOURCE_THERM_VID_PWM_1_SLEEP: u8 = 0x0f;
pub const PWM_SOURCE_THERM_IPC_VMIN_VID_PWM_0: u8 = 0x10;
pub const PWM_SOURCE_THERM_IPC_VMIN_VID_PWM_1: u8 = 0x11;
/// GV100 `UTILSCLK` driving `THERM_VID_PWM_0` (`108 MHz`, `_nv059273rm` / `_nv020521rm`).
pub const UTILSCLK_HZ: u32 = 108_000_000;
/// `NV2080_CTRL_VOLT_VOLT_POLICY_TYPE_*` (`_nv000276rm` + `_nv060955rm`).
pub const VOLT_POLICY_TYPE_SINGLE_RAIL: u8 = 0x01;
pub const VOLT_POLICY_TYPE_SPLIT_RAIL_MULTI_STEP: u8 = 0x02;
pub const VOLT_POLICY_TYPE_SPLIT_RAIL_SINGLE_STEP: u8 = 0x03;
pub const VOLT_POLICY_TYPE_SINGLE_RAIL_MULTI_STEP: u8 = 0x04;
pub const VOLT_POLICY_TYPE_MULTI_RAIL: u8 = 0x05;
pub const VOLT_POLICY_TYPE_MULTI_RAIL_SINGLE_STEP: u8 = 0x07;
pub const VOLT_POLICY_TYPE_MULTI_RAIL_MULTI_STEP: u8 = 0x08;
/// Default GV100 PWM equation (`300 mV` base, `+1000 mV` full-scale).
pub const DEFAULT_PWM_BASE_UV: i32 = 300_000;
pub const DEFAULT_PWM_SCALE_UV: i32 = 1_000_000;

/// Exact GV100 `VOLT_DEVICE_PWM` (`0x2080b205`) single-PWM-count voltage quantum
/// (`1_000_000 uV / 160 = 6_250 uV`, verified live on stock 580.196.07 `0000:08:00.0`).
pub const VOLT_STEP_UV: u32 = 6_250;

/// Strict silicon voltage safety limits (microvolts) for GV100 (Tesla V100 / Quadro GV100 / TITAN V).
///
/// The `600 mV` compile-time floor covers every GV100 per-die VBIOS boot and idle rail —
/// including stock idle (`643.75 mV`), Quadro GV100 `0x3b..0x3f` (`668.75..693.75 mV`), and
/// Tesla V100 `0x43` (`718.75 mV`) — so `VOLT_RAIL_GET_VOLTAGE` baselines and teardown
/// rollback steps remain valid without clamping upward past the true boot voltage.
pub const MIN_SAFE_VOLT_UV: u32 = 600_000; // 0.60 V hard compile-time floor
/// Safe low-power P8 idle LOGIC rail target (`0.650 V`, right beside stock V100 idle `643.75 mV`).
pub const IDLE_VOLT_UV: u32 = 650_000;
pub const BOOT_VOLT_UV: u32 = 750_000; // 0.75 V (1290 MHz reference ceiling, +31.25 mV over 0x43 boot rail)
pub const MAX_SAFE_VOLT_UV: u32 = 1_050_000; // 1.05 V hard compile-time ceiling
pub const MAX_VOLT_STEP_UV: u32 = 25_000; // 25 mV max step per RPC
/// Maximum stepping iterations (`ceil((1050 - 600) / 25) = 18`, plus headroom).
pub const MAX_VOLT_RAMP_STEPS: u32 = 24;

/// `NV2080_CTRL_VOLT_VOLT_POLICY_CLIENT_PERF_CORE_VF_SEQ` (`0x01`).
pub const VOLT_CLIENT_PERF_CORE_VF_SEQ: u8 = 0x01;

/// Hard silicon voltage envelope intersected with the card's VBIOS `VOLT_DEVICE` min/max bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltBounds {
    pub min_uv: u32,
    pub max_uv: u32,
}

impl VoltBounds {
    pub const DEFAULT: Self = Self {
        min_uv: MIN_SAFE_VOLT_UV,
        max_uv: MAX_SAFE_VOLT_UV,
    };

    /// Intersects `[vbios_min_uv, vbios_max_uv]` with `[MIN_SAFE_VOLT_UV, MAX_SAFE_VOLT_UV]`.
    /// Returns `None` when the VBIOS bounds are zero, inverted, or disjoint from silicon limits
    /// (callers must only fall back to [`Self::DEFAULT`] when no VBIOS config is present).
    #[inline]
    pub const fn from_vbios(vbios_min_uv: u32, vbios_max_uv: u32) -> Option<Self> {
        if vbios_max_uv == 0 || vbios_min_uv > vbios_max_uv {
            return None;
        }
        let min_uv = if vbios_min_uv > MIN_SAFE_VOLT_UV {
            vbios_min_uv
        } else {
            MIN_SAFE_VOLT_UV
        };
        let max_uv = if vbios_max_uv < MAX_SAFE_VOLT_UV {
            vbios_max_uv
        } else {
            MAX_SAFE_VOLT_UV
        };
        if min_uv > max_uv {
            None
        } else {
            Some(Self { min_uv, max_uv })
        }
    }

    #[inline]
    pub const fn clamp(self, uv: u32) -> u32 {
        if uv < self.min_uv {
            self.min_uv
        } else if uv > self.max_uv {
            self.max_uv
        } else {
            uv
        }
    }

    #[inline]
    pub const fn contains(self, uv: u32) -> bool {
        uv >= self.min_uv && uv <= self.max_uv
    }

    /// Returns `true` iff the PMU rail's live `maxLimituV` (`[pRail + 0x3c]`) allows
    /// `VOLT_SET_VOLTAGE` for `target_uv` within `self` without clamping down below the target.
    #[inline]
    pub const fn max_limit_allows(self, max_limit_uv: u32, target_uv: u32) -> bool {
        let clamped = self.clamp(target_uv);
        max_limit_uv >= self.min_uv && max_limit_uv >= clamped
    }

    /// Computes the next safe voltage step from `current_uv` toward `target_uv` (`<= 25 mV` delta).
    #[inline]
    pub const fn next_step(self, current_uv: u32, target_uv: u32) -> u32 {
        let clamped_target = self.clamp(target_uv);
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

    /// Computes the next upward voltage actually encodable by
    /// `init_volt_set_voltage_rpc_bounded` while enforcing `0 < encoded_uv - current_uv <= MAX_VOLT_STEP_UV`.
    #[inline]
    pub const fn next_safe_upward_step(self, current_uv: u32, target_uv: u32) -> Option<u32> {
        let clamped_target = self.clamp(target_uv);
        if current_uv >= clamped_target {
            return None;
        }
        let encoded_uv = self.clamp(self.next_step(current_uv, clamped_target));
        if encoded_uv <= current_uv || encoded_uv - current_uv > MAX_VOLT_STEP_UV {
            None
        } else {
            Some(encoded_uv)
        }
    }

    /// Computes the next downward rollback voltage actually encodable by
    /// `init_volt_set_voltage_rpc_bounded` while enforcing `0 < current_uv - encoded_uv <= MAX_VOLT_STEP_UV`.
    #[inline]
    pub const fn next_safe_rollback_step(self, current_uv: u32, target_uv: u32) -> Option<u32> {
        let clamped_target = self.clamp(target_uv);
        if current_uv <= clamped_target {
            return None;
        }
        let encoded_uv = self.clamp(self.next_step(current_uv, clamped_target));
        if encoded_uv >= current_uv || current_uv - encoded_uv > MAX_VOLT_STEP_UV {
            None
        } else {
            Some(encoded_uv)
        }
    }
    /// Computes the next safe voltage step from `current_uv` toward `target_uv` in EITHER direction
    /// (downward from P0 boost or upward from P8 idle) while enforcing
    /// `0 < |current_uv - encoded_uv| <= MAX_VOLT_STEP_UV` within `self`.
    #[inline]
    pub const fn next_safe_restore_step(self, current_uv: u32, target_uv: u32) -> Option<u32> {
        let clamped_target = self.clamp(target_uv);
        if current_uv == clamped_target {
            return None;
        }
        let encoded_uv = self.clamp(self.next_step(current_uv, clamped_target));
        if encoded_uv == current_uv {
            return None;
        }
        let delta = current_uv.abs_diff(encoded_uv);
        if delta == 0 || delta > MAX_VOLT_STEP_UV {
            None
        } else {
            Some(encoded_uv)
        }
    }
}

/// Hard-clamps any requested microvolt target to `[MIN_SAFE_VOLT_UV, MAX_SAFE_VOLT_UV]`.
#[inline]
pub const fn clamp_safe_volt_uv(uv: u32) -> u32 {
    VoltBounds::DEFAULT.clamp(uv)
}

/// Sustained all-bin default P0 GPC NDIV (`180 = 1350.0 MHz @ 1000 mV`) for workstation
/// GV100 silicon when `v100_p0_gpc_ndiv` is left at auto (`511`) and no explicit
/// `v100_p0_volt_uv` override is set.
pub const WORKSTATION_DEFAULT_P0_GPC_NDIV: u16 = 180;

/// Workstation static-NAFLL droop-guardband V/F baseline (`950.0 mV` at `NDIV <= 172`,
/// `+6.25 mV` / `+1 PWM quantum` per NDIV up to `1050.0 mV` at `NDIV 188`).
///
/// Anchored to live-verified Quadro GV100 (including worst-bin `0x3b` `07:00.0`) running fixed
/// `SW_OVERRIDE_NDIV` clocks without AVFS ADC droop slowdown:
/// - `NDIV <= 172 (1290.0 MHz)` -> `950_000 uV` (`0x68`)
/// - `NDIV  = 180 (1350.0 MHz)` -> `1_000_000 uV` (`0x70`, sustained all-bin sweet spot)
/// - `NDIV  = 184 (1380.0 MHz)` -> `1_025_000 uV` (`0x74`)
/// - `NDIV  = 188 (1410.0 MHz)` -> `1_050_000 uV` (`0x78`, hard ceiling)
pub const WORKSTATION_BOOT_GUARD_VOLT_UV: u32 = 950_000;

/// Highest GPC NDIV backed by [`MAX_SAFE_VOLT_UV`] (`1050 mV`) on the workstation static-NAFLL
/// V/F curve (`950 mV + (188 - 172) * 6.25 mV = 1050 mV`).
pub const WORKSTATION_MAX_GUARDED_GPC_NDIV: u16 = 188;

/// GV100 LOGIC rail V/F curve profile selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfCurveProfile {
    /// Live-verified stock-anchored Tesla V100 curve (`750 mV` @ `172` -> `837.5 mV` @ `190` ->
    /// `900 mV` @ `204` -> `1050 mV` @ `217`).
    TeslaV100,
    /// Workstation GV100 static-NAFLL droop-guardband curve (`950 mV` @ `172`, `+6.25 mV`/NDIV:
    /// `1000 mV` @ `180`, `1025 mV` @ `184`, `1050 mV` @ `188` hard ceiling).
    WorkstationStaticNafll,
}

impl VfCurveProfile {
    /// Returns `true` for the workstation static-NAFLL droop-guardband profile.
    #[inline]
    pub const fn is_workstation(self) -> bool {
        matches!(self, Self::WorkstationStaticNafll)
    }

    /// Highest GPC NDIV backed by [`MAX_SAFE_VOLT_UV`] (`1050 mV`) under this V/F profile.
    #[inline]
    pub const fn max_guarded_ndiv(self) -> u16 {
        match self {
            Self::TeslaV100 => 217,
            Self::WorkstationStaticNafll => WORKSTATION_MAX_GUARDED_GPC_NDIV,
        }
    }

    /// Unclamped LOGIC rail voltage (uV) required to safely back `ndiv` under this V/F profile.
    ///
    /// Unlike [`Self::target_volt_uv`], this does NOT saturate at [`MAX_SAFE_VOLT_UV`] (`1050 mV`),
    /// so rail-backing checks never allow 1050 mV clamping to prematurely unlock higher NDIVs
    /// (for example `189..=217` on [`Self::WorkstationStaticNafll`] or `> 217` on [`Self::TeslaV100`]).
    #[inline]
    pub const fn required_volt_uv(self, ndiv: u16) -> u32 {
        match self {
            Self::TeslaV100 => {
                if ndiv <= 172 {
                    return BOOT_VOLT_UV;
                }
                if ndiv > 217 {
                    return u32::MAX;
                }
                if ndiv == 217 {
                    return MAX_SAFE_VOLT_UV;
                }
                // Linear ramp from (172 -> 750.0 mV) to (190 -> 837.5 mV) to (204 -> 900.0 mV)
                // to (217 -> 1050.0 mV).
                let uv = if ndiv <= 190 {
                    let d = (ndiv - 172) as u32;
                    BOOT_VOLT_UV + (d * 87_500) / 18
                } else if ndiv <= 204 {
                    let d = (ndiv - 190) as u32;
                    837_500 + (d * 62_500) / 14
                } else {
                    let d = (ndiv - 204) as u32;
                    900_000 + (d * (MAX_SAFE_VOLT_UV - 900_000)) / 13
                };
                // Round to exact 6,250 uV (`VOLT_STEP_UV`) PWM step resolution matching stock 0x2080b205.
                let rounded = ((uv + VOLT_STEP_UV / 2) / VOLT_STEP_UV) * VOLT_STEP_UV;
                clamp_safe_volt_uv(rounded)
            }
            Self::WorkstationStaticNafll => {
                if ndiv <= 172 {
                    return WORKSTATION_BOOT_GUARD_VOLT_UV;
                }
                let d = (ndiv - 172) as u32;
                WORKSTATION_BOOT_GUARD_VOLT_UV.saturating_add(d.saturating_mul(VOLT_STEP_UV))
            }
        }
    }

    /// Calibrated GV100 target LOGIC rail voltage (uV) for `ndiv` under this V/F profile,
    /// clamped to [`VoltBounds::DEFAULT`].
    #[inline]
    pub const fn target_volt_uv(self, ndiv: u16) -> u32 {
        clamp_safe_volt_uv(self.required_volt_uv(ndiv))
    }

    /// Computes the target LOGIC rail voltage (uV) for `ndiv` bounded by `[vbios_min_uv, vbios_max_uv]`.
    #[inline]
    pub const fn target_volt_uv_bounded(
        self,
        ndiv: u16,
        vbios_min_uv: u32,
        vbios_max_uv: u32,
    ) -> u32 {
        let lo = clamp_safe_volt_uv(vbios_min_uv);
        let hi = clamp_safe_volt_uv(vbios_max_uv);
        let eff_hi = if hi < lo { MAX_SAFE_VOLT_UV } else { hi };
        let v = self.target_volt_uv(ndiv);
        if v < lo {
            lo
        } else if v > eff_hi {
            eff_hi
        } else {
            v
        }
    }

    /// Returns the highest safe GPC NDIV `<= requested_ndiv` (at or above `74` / 555 MHz,
    /// and `<= max_ndiv`) whose unclamped V/F voltage requirement fits within `vbios_max_uv`,
    /// or `None` if even the minimum P0 floor (`74`) exceeds `vbios_max_uv`. Preserves explicit
    /// `requested_ndiv == 0` (leave boot clocks untouched).
    #[inline]
    pub const fn max_ndiv_for_volt_ceiling_capped(
        self,
        requested_ndiv: u16,
        vbios_max_uv: u32,
        max_ndiv: u16,
    ) -> Option<u16> {
        if requested_ndiv == 0 {
            return Some(0);
        }
        let ceiling = clamp_safe_volt_uv(vbios_max_uv);
        let floor = crate::gpu::gv100_p0_boost::MIN_SAFE_GPC_NDIV;
        if requested_ndiv < floor || requested_ndiv > max_ndiv {
            return None;
        }
        let mut ndiv = requested_ndiv;
        while ndiv > floor && self.required_volt_uv(ndiv) > ceiling {
            ndiv -= 1;
        }
        if self.required_volt_uv(ndiv) > ceiling {
            None
        } else {
            Some(ndiv)
        }
    }

    /// Returns the required LOGIC rail voltage (uV) to safely authorize `ndiv` within the
    /// `[vbios_min_uv, vbios_max_uv]` envelope under this profile, or `None` if the envelope
    /// is inverted (`max < min`) or `vbios_max_uv` is below `ndiv`'s unclamped requirement.
    #[inline]
    pub const fn required_volt_uv_bounded(
        self,
        ndiv: u16,
        vbios_min_uv: u32,
        vbios_max_uv: u32,
    ) -> Option<u32> {
        let lo = clamp_safe_volt_uv(vbios_min_uv);
        let hi = clamp_safe_volt_uv(vbios_max_uv);
        if hi < lo {
            return None;
        }
        let v = self.required_volt_uv(ndiv);
        if v > hi {
            None
        } else if v < lo {
            Some(lo)
        } else {
            Some(v)
        }
    }

    /// Returns `true` iff `rail_uv` meets or exceeds the unclamped required voltage for `ndiv`.
    #[inline]
    pub const fn rail_supports_ndiv(self, rail_uv: u32, ndiv: u16) -> bool {
        rail_uv >= self.required_volt_uv(ndiv)
    }

    /// Exact inverse of [`Self::required_volt_uv`] above `BOOT_VOLT_MAX_GPC_NDIV` (`172`):
    /// returns the highest GPC NDIV in `173..=self.max_guarded_ndiv()` whose unclamped required
    /// voltage does not exceed `rail_uv`, or `None` when `rail_uv` is below the `173`-NDIV threshold.
    #[inline]
    pub const fn max_gpc_ndiv_for_rail_uv(self, rail_uv: u32) -> Option<u16> {
        if !self.rail_supports_ndiv(rail_uv, 173) {
            return None;
        }
        let mut ndiv = self.max_guarded_ndiv();
        while ndiv > 172 {
            if self.rail_supports_ndiv(rail_uv, ndiv) {
                return Some(ndiv);
            }
            ndiv -= 1;
        }
        None
    }
}

/// Calibrated GV100 target LOGIC rail voltage (uV) for a given GPC NDIV under rigid open-loop
/// `SW_OVERRIDE_NDIV` (no hardware NAFLL ADC/LUT `di/dt` droop scaling), anchored to live stock
/// `580.196.07` (`0x2080b202`) V/F telemetry and validated across all 4 V100-SXM2 silicon bins
/// under dense SM70 Tensor Core GEMMs (`ninfer-serve` / `llama.cpp`), extended smoothly up to
/// Quadro GV100's `217` NDIV (`1627.5 MHz`) workstation ceiling, and rounded to exact
/// `VOLT_STEP_UV` (`6_250 uV`) PWM quanta:
///
/// - `NDIV <= 172 (1290.0 MHz)` -> `750_000 uV` (0.7500 V, `duty = 0x48`)
/// - `NDIV  = 190 (1425.0 MHz)` -> `837_500 uV` (0.8375 V, `duty = 0x56`, +43.75 mV droop margin)
/// - `NDIV  = 204 (1530.0 MHz)` -> `900_000 uV` (0.9000 V, `duty = 0x60`)
/// - `NDIV  = 217 (1627.5 MHz)` -> `1_050_000 uV` (1.050 V hard ceiling, Quadro GV100 peak boost)
#[inline]
pub const fn target_volt_uv_for_ndiv(ndiv: u16) -> u32 {
    VfCurveProfile::TeslaV100.target_volt_uv(ndiv)
}

/// Computes the target LOGIC rail voltage (uV) for `ndiv` bounded by the card's own VBIOS
/// `[vbios_min_uv, vbios_max_uv]` envelope (itself clamped inside `[MIN_SAFE_VOLT_UV, MAX_SAFE_VOLT_UV]`).
#[inline]
pub const fn target_volt_uv_for_ndiv_bounded(
    ndiv: u16,
    vbios_min_uv: u32,
    vbios_max_uv: u32,
) -> u32 {
    VfCurveProfile::TeslaV100.target_volt_uv_bounded(ndiv, vbios_min_uv, vbios_max_uv)
}

/// Returns the highest safe GPC NDIV `<= requested_ndiv` (at or above `74` / 555 MHz,
/// and `<= max_ndiv`) whose calibrated V/F voltage requirement fits within `vbios_max_uv`,
/// or `None` if even the minimum P0 floor (`74`) exceeds `vbios_max_uv`. Preserves explicit
/// `requested_ndiv == 0` (leave boot clocks untouched).
#[inline]
pub const fn max_ndiv_for_volt_ceiling_capped(
    requested_ndiv: u16,
    vbios_max_uv: u32,
    max_ndiv: u16,
) -> Option<u16> {
    VfCurveProfile::TeslaV100.max_ndiv_for_volt_ceiling_capped(
        requested_ndiv,
        vbios_max_uv,
        max_ndiv,
    )
}

/// Returns the highest safe GPC NDIV `<= requested_ndiv` (up to `MAX_SAFE_GPC_NDIV` = `204`)
/// whose calibrated V/F voltage requirement fits within `vbios_max_uv`.
#[inline]
pub const fn max_ndiv_for_volt_ceiling(requested_ndiv: u16, vbios_max_uv: u32) -> Option<u16> {
    max_ndiv_for_volt_ceiling_capped(
        requested_ndiv,
        vbios_max_uv,
        crate::gpu::gv100_p0_boost::MAX_SAFE_GPC_NDIV,
    )
}

/// Returns the required LOGIC rail voltage (uV) to safely authorize `ndiv` within the
/// `[vbios_min_uv, vbios_max_uv]` envelope, or `None` if the envelope is inverted (`max < min`)
/// or `vbios_max_uv` is below `ndiv`'s calibrated voltage requirement.
#[inline]
pub const fn required_volt_uv_for_ndiv(
    ndiv: u16,
    vbios_min_uv: u32,
    vbios_max_uv: u32,
) -> Option<u32> {
    VfCurveProfile::TeslaV100.required_volt_uv_bounded(ndiv, vbios_min_uv, vbios_max_uv)
}

/// Computes the next safe voltage step from `current_uv` toward `target_uv` in EITHER direction
/// (downward from P0 boost or upward from P8 idle) while enforcing
/// `0 < |current_uv - encoded_uv| <= MAX_VOLT_STEP_UV`.
#[inline]
pub const fn next_safe_restore_step_uv(current_uv: u32, target_uv: u32) -> Option<u32> {
    VoltBounds::DEFAULT.next_safe_restore_step(current_uv, target_uv)
}

/// Exact inverse of [`target_volt_uv_for_ndiv`] above `BOOT_VOLT_MAX_GPC_NDIV` (`172`):
/// returns the highest GPC NDIV in `173..=217` backed by `rail_uv`, or `None` when
/// `rail_uv` is below the `173`-NDIV threshold (`756_250 uV`), ensuring low manual
/// overrides (e.g. `725 mV`) or mid-range rails (e.g. `837.5 mV`) never unlock higher
/// clocks than the verified rail voltage supports.
#[inline]
pub const fn max_gpc_ndiv_for_rail_uv(rail_uv: u32) -> Option<u16> {
    VfCurveProfile::TeslaV100.max_gpc_ndiv_for_rail_uv(rail_uv)
}

/// Computes the next safe voltage step from `current_uv` toward `target_uv` (`<= 25 mV` delta).
#[inline]
pub const fn next_volt_step_uv(current_uv: u32, target_uv: u32) -> u32 {
    VoltBounds::DEFAULT.next_step(current_uv, target_uv)
}

/// Computes the next downward rollback voltage actually encodable by
/// `init_volt_set_voltage_rpc` (after `clamp_safe_volt_uv`) while enforcing
/// `0 < current_uv - encoded_uv <= MAX_VOLT_STEP_UV`.
#[inline]
pub const fn next_safe_rollback_step_uv(current_uv: u32, target_uv: u32) -> Option<u32> {
    VoltBounds::DEFAULT.next_safe_rollback_step(current_uv, target_uv)
}

/// Decodes a signed 22/24-bit microvolt field from VBIOS `VOLT_DEVICE` `param3`/`param4`,
/// matching R580 `_nv000275rm` (`2a9576..2a95b6`: `shl $0xa; sar $0x1f; shl $0x16; or (raw & 0xffffff)`)
/// bit-for-bit (`[A]`).
#[inline]
pub const fn decode_signed_22_24(raw24: u32) -> i32 {
    let v = raw24 & 0x00ff_ffff;
    if (v & 0x0020_0000) != 0 {
        (v | 0xffc0_0000) as i32
    } else {
        v as i32
    }
}

/// Computes one PWM voltage quantization step (`|scale_uv| / raw_period`, floored at `1 uV`,
/// defaulting to [`VOLT_STEP_UV`] when `raw_period == 0`), matching `_nv060686rm` (`0x87c(%rbx)`).
#[inline]
pub const fn pwm_step_uv(scale_uv: i32, raw_period: u32) -> u32 {
    if raw_period == 0 {
        return VOLT_STEP_UV;
    }
    let step = scale_uv.unsigned_abs() / raw_period;
    if step == 0 {
        1
    } else {
        step
    }
}

/// Maps `(operationType, voltDomain)` to the exact R580 `RM_PMU_PMGR_PWM_SOURCE_THERM_*`
/// enum (`_nv000275rm`, `.text+0x2a9290` `[D]`).
#[inline]
pub const fn pwm_source_for_op(op_type: u8, volt_domain: u8) -> Option<u8> {
    match (op_type, volt_domain) {
        (VOLT_DEV_OP_DEFAULT | VOLT_DEV_OP_DEFAULT_THERM, VOLT_DOMAIN_LOGIC) => {
            Some(PWM_SOURCE_THERM_VID_PWM_0)
        }
        (VOLT_DEV_OP_DEFAULT | VOLT_DEV_OP_DEFAULT_THERM, VOLT_DOMAIN_SRAM) => {
            Some(PWM_SOURCE_THERM_VID_PWM_1)
        }
        (VOLT_DEV_OP_LPWR_SLEEP_STATE, VOLT_DOMAIN_LOGIC) => Some(PWM_SOURCE_THERM_VID_PWM_0_SLEEP),
        (VOLT_DEV_OP_LPWR_SLEEP_STATE, VOLT_DOMAIN_SRAM) => Some(PWM_SOURCE_THERM_VID_PWM_1_SLEEP),
        (VOLT_DEV_OP_IPC_VMIN, VOLT_DOMAIN_LOGIC) => Some(PWM_SOURCE_THERM_IPC_VMIN_VID_PWM_0),
        (VOLT_DEV_OP_IPC_VMIN, VOLT_DOMAIN_SRAM) => Some(PWM_SOURCE_THERM_IPC_VMIN_VID_PWM_1),
        _ => None,
    }
}

/// Converts a VBIOS PWM frequency (`Hz`) into a 12-bit GV100 `THERM_VID_PWM_0` raw period
/// (`UTILSCLK_HZ / pwm_freq_hz`, `_nv051651rm` / `_nv059273rm`), falling back to `fallback_pwm0 & 0xfff`
/// (rejecting PCIe bus-error sentinels `0xffff_ffff` / `0xbad*_xxxx`).
#[inline]
pub const fn pwm_raw_period_from_freq_hz(pwm_freq_hz: u32, fallback_pwm0: u32) -> u32 {
    if let Some(p) = UTILSCLK_HZ.checked_div(pwm_freq_hz) {
        if p >= 1 && p <= 0x0fff {
            return p;
        }
    }
    let bad = crate::gpu::gv100_p0_boost::is_bus_error(fallback_pwm0);
    let hw = if bad { 0 } else { fallback_pwm0 & 0x0fff };
    if hw != 0 {
        hw
    } else {
        0x00a0
    }
}

/// Maps a VBIOS `(voltDomainHal, domainIdx)` pair to `NV2080_CTRL_VOLT_VOLT_DOMAIN_*`
/// (`_nv060965rm`). Returns `0` (`INVALID`) when out of range.
#[inline]
pub const fn volt_domain_from_idx(volt_domain_hal: u8, idx: u8) -> u8 {
    match volt_domain_hal {
        0 => {
            if idx == 0 {
                VOLT_DOMAIN_LOGIC
            } else {
                0
            }
        }
        1 => match idx {
            0 => 1,
            1 => 2,
            _ => 0,
        },
        2 => match idx {
            0 => 1,
            1 => 3,
            _ => 0,
        },
        3 => match idx {
            0 => 1,
            1 => 3,
            2 => 4,
            3 => 5,
            4 => 6,
            5 => 7,
            _ => 0,
        },
        4 => match idx {
            0 => 1,
            1 => 4,
            2 => 5,
            _ => 0,
        },
        _ => 0,
    }
}

/// Outcome of GV100 PMU `RM_PMU_UNIT_VOLT` startup initialization and upward voltage
/// stepping, keeping the upper-bound rollback estimate distinct from the last verified
/// live voltage reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuVoltInitResult {
    pub raised: bool,
    pub volt_ambig_or_changed: bool,
    /// Last voltage confirmed by the PMU (`measured_boot_uv`, updated only after a
    /// `VOLT_SET_VOLTAGE` RPC returns `NvStatus::OK`), or `None` if no live PMU
    /// reading was obtained. Safe to publish to live hwmon telemetry.
    pub verified_uv: Option<u32>,
    /// Upper-bound rail voltage estimate for rollback/recovery (`cur_uv.max(last_submitted_uv)`
    /// when any `VOLT_SET_VOLTAGE` RPC was published to the FBQ, else `boot_uv`).
    /// Never published to hwmon when a SET outcome is unknown.
    pub rollback_uv: u32,
    /// Baseline voltage (`boot_uv`) used as the rollback target if no prior pending
    /// target was inherited.
    pub orig_uv: u32,
    /// Whether `VOLT_LOAD` succeeded during this startup pass.
    pub loaded: bool,
}

/// Builds a [`PmuVoltInitResult`] separating the last verified rail voltage (`verified_uv`)
/// from the conservative upper-bound rollback estimate (`rollback_uv`).
///
/// Pass `verified_cur_uv = None` whenever a `VOLT_SET_VOLTAGE` RPC was published and no
/// post-SET readback succeeded, so an unverified pre-SET boot reading is never published as
/// live telemetry while recovery still retains `orig_uv` and `last_submitted_uv`.
#[inline]
pub const fn build_pmu_volt_init_result(
    volt_loaded: bool,
    measured_boot_uv: Option<u32>,
    verified_cur_uv: Option<u32>,
    last_submitted_uv: u32,
    set_submitted: bool,
    set_st: u32,
    volt_increased: bool,
) -> PmuVoltInitResult {
    let (has_boot, boot_uv) = match measured_boot_uv {
        Some(uv) => (true, uv),
        None => (false, BOOT_VOLT_UV),
    };
    let cur_exceeds_boot = match verified_cur_uv {
        Some(uv) => uv > boot_uv,
        None => false,
    };
    let raised = volt_loaded && has_boot && set_st == 0 && volt_increased;
    let volt_ambig_or_changed =
        volt_loaded && has_boot && (set_submitted || cur_exceeds_boot || volt_increased);
    let verified_uv = if volt_loaded && has_boot {
        verified_cur_uv
    } else {
        None
    };
    let rollback_uv = if volt_loaded && has_boot && set_submitted {
        match verified_cur_uv {
            Some(uv) if uv > last_submitted_uv => uv,
            _ => last_submitted_uv,
        }
    } else {
        boot_uv
    };
    PmuVoltInitResult {
        raised,
        volt_ambig_or_changed,
        verified_uv,
        rollback_uv,
        orig_uv: boot_uv,
        loaded: volt_loaded,
    }
}

/// Derives `(verified_cur_uv, volt_increased)` after startup VOLT stepping from the
/// pre/post PMU and PWM readings.
///
/// - When any `VOLT_SET_VOLTAGE` RPC was published (`set_submitted`), `verified_cur_uv`
///   never mixes stale pre-SET voltage into a live PWM measurement: it uses `p.min(hw)`
///   when both post-SET readbacks succeed, whichever post-SET readback succeeded when only
///   one is available, or `None` when both failed.
/// - `volt_increased` compares like-for-like PWM readings `(uv_before, uv_after)` only when
///   both are available; if either PWM observation is missing, it falls back to paired PMU
///   readings `(measured_boot_uv, pmu_after_uv)` only after a clean submitted SET
///   (`set_submitted && set_st == 0`), and never treats a cross-source difference as an
///   increase when no SET was submitted.
#[inline]
pub const fn resolve_post_set_readings(
    measured_boot_uv: Option<u32>,
    uv_before: Option<u32>,
    pmu_after_uv: Option<u32>,
    uv_after: Option<u32>,
    set_submitted: bool,
    set_st: u32,
) -> (Option<u32>, bool) {
    let verified_cur_uv = if set_submitted {
        match (pmu_after_uv, uv_after) {
            (Some(p), Some(hw)) => Some(if p < hw { p } else { hw }),
            (Some(p), None) => Some(p),
            (None, Some(hw)) => Some(hw),
            (None, None) => None,
        }
    } else {
        measured_boot_uv
    };
    let volt_increased = match (uv_before, uv_after) {
        (Some(before), Some(after)) => after > before,
        _ if set_submitted && set_st == 0 => match (measured_boot_uv, pmu_after_uv) {
            (Some(before), Some(after)) => after > before,
            _ => false,
        },
        _ => false,
    };
    (verified_cur_uv, volt_increased)
}

/// Chooses the voltage (in µV) safe to publish to live hwmon telemetry at startup:
/// always prefer a live PMU-verified reading; otherwise publish nominal `BOOT_VOLT_UV`
/// only when no pending rollback estimate is active (leaving hwmon untouched if a
/// pending recovery record exists so an unverified rollback estimate is never reported).
#[inline]
pub const fn startup_hwmon_volt_uv(
    verified_uv: Option<u32>,
    has_pending_volt: bool,
) -> Option<u32> {
    match verified_uv {
        Some(uv) => Some(uv),
        None if has_pending_volt => None,
        None => Some(BOOT_VOLT_UV),
    }
}

/// Parameters for `RM_PMU_VOLT_VOLT_DEVICE_PWM_BOARDOBJ_SET` (`0x40` bytes,
/// `_nv060681rm` + `_nv016578rm` + `_nv060686rm`, verified against GV100 PMU `0x25d8a`/`0x25e4f` `[A]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltDevicePwmParams {
    /// `switchDelayus` (`0x5c(%r12)` -> `+0x08` in `_nv060681rm`; PMU `0x25da3` requires `!= 0`).
    pub switch_delay_us: u32,
    pub min_uv: u32,
    pub max_uv: u32,
    /// `voltageStepuV` (`0x87c(%r12)` -> `+0x14` in `_nv060681rm` / `_nv060686rm`).
    pub volt_step_uv: u32,
    pub raw_period: u32,
    pub volt_base_uv: i32,
    pub volt_offset_scale_uv: i32,
    pub source: u8,
    pub gpio_pin: u8,
    pub hi_offset: u32,
    pub source_hi: u32,
    pub b_hi_offset: u8,
    pub source_hi2: u32,
}

impl VoltDevicePwmParams {
    /// GV100 fallback PWM parameters when VBIOS table emission is unavailable.
    ///
    /// Clamps `min_uv = MIN_SAFE_VOLT_UV` (`600 mV`) and `max_uv = MAX_SAFE_VOLT_UV` (`1050 mV`)
    /// while preserving the hardware PWM base/scale (`300 mV` / `1000 mV`) so
    /// `voltDevicePwmDutyCycleCalc` (`0x24ff8`) produces exact duty counts while
    /// `voltDeviceRoundVoltage` (`0x22783`) refuses to drive the core rail outside `[0.60 V, 1.05 V]`.
    pub const fn gv100_default(
        raw_period: u32,
        volt_base_uv: i32,
        volt_offset_scale_uv: i32,
    ) -> Self {
        Self {
            switch_delay_us: 128,
            min_uv: MIN_SAFE_VOLT_UV,
            max_uv: MAX_SAFE_VOLT_UV,
            volt_step_uv: pwm_step_uv(volt_offset_scale_uv, raw_period),
            raw_period,
            volt_base_uv,
            volt_offset_scale_uv,
            source: PWM_SOURCE_THERM_VID_PWM_0,
            gpio_pin: 0xff,
            hi_offset: 0xffff_ffff,
            source_hi: 0,
            b_hi_offset: 0,
            source_hi2: 0,
        }
    }
}

fn init_e32_group_header(buf: &mut [u8], class_id: u8, obj_mask: u32) {
    le::idx::zero(buf);
    let slots = (32 - obj_mask.leading_zeros()) as u8;
    write_boardobjgrp_e32_header(buf, class_id, slots, obj_mask);
}

/// Serializes the GV100 `THERM_DEVICE` BOARDOBJGRP header (`0x10` bytes, PMU `0x08d80`).
pub fn write_therm_device_grp_hdr(buf: &mut [u8; THERM_DEVICE_HDR_BYTES], obj_mask: u32) {
    init_e32_group_header(buf, CLASS_THERM_DEVICE, obj_mask);
}

/// Serializes GV100 `RM_PMU_THERM_THERM_DEVICE_GPU_BOARDOBJ_SET` (`0x20` bytes,
/// PMU `0x08cee` -> `0x08dcb` -> `0x08dc5` -> `0x08d7a`: internal GPU TSENSE, type `0x01`).
pub fn write_therm_device_gpu_entry(buf: &mut [u8; THERM_DEVICE_ENTRY_BYTES]) {
    le::idx::zero(buf);
    buf[0x00] = THERM_DEVICE_TYPE_GPU;
}

/// Serializes the GV100 `THERM_CHANNEL` BOARDOBJGRP header (`0x30` bytes, PMU `0x08e5a`).
/// PMU `0x08ea6..0x08eae` requires `hdr[0] == 0x02` (`BOARDOBJGRP_TYPE_E255`) and rewrites
/// it to `0x01` (`E32`) before calling `boardObjGrpHdrSet_E32` (`0x17a0f`).
pub fn write_therm_channel_grp_hdr(buf: &mut [u8; THERM_CHANNEL_HDR_BYTES], obj_mask: u32) {
    init_e32_group_header(buf, CLASS_THERM_CHANNEL, obj_mask);
    buf[0x00] = 0x02; // RM_PMU_BOARDOBJGRP_TYPE_E255 (required by PMU 0x08ea8)
}

/// Serializes GV100 `RM_PMU_THERM_THERM_CHANNEL_DEVICE_BOARDOBJ_SET` (`0x30` bytes,
/// PMU `0x08def` -> `0x08ec2` -> `0x08e0c`), binding the channel to `therm_dev_idx`
/// and GPU sensor provider `gpu_prov` (clamped to `0..=THERM_GPU_PROV_MAX` per PMU `0x02de1`).
pub fn write_therm_channel_device_entry(
    buf: &mut [u8; THERM_CHANNEL_ENTRY_BYTES],
    therm_dev_idx: u8,
    gpu_prov: u8,
) {
    le::idx::zero(buf);
    buf[0x00] = THERM_CHANNEL_TYPE_DEVICE;
    // +0x04 flags = 0 (raw sensor temp), +0x06 scaling = 1.0 (FXP8.8), +0x0a bClamp = 0,
    // +0x0c maxTemp = 127 C (FXP24.8), +0x10 minTemp = 0 C, +0x24 thermDevIdx,
    // +0x25 thermDevProvIdx = gpu_prov (0..=9 per PMU 0x02de1).
    le::idx::put_u16(buf, 0x06, 0x0100);
    le::idx::put_u32(buf, 0x0c, 0x0000_7f00);
    buf[0x24] = therm_dev_idx;
    buf[0x25] = if gpu_prov <= THERM_GPU_PROV_MAX {
        gpu_prov
    } else {
        0
    };
}

/// Serializes the GV100 `VOLT_DEVICE` BOARDOBJGRP header (`0x10` bytes, `_nv060948rm`).
pub fn write_volt_device_grp_hdr(buf: &mut [u8; VOLT_DEVICE_HDR_BYTES], obj_mask: u32) {
    init_e32_group_header(buf, CLASS_VOLT_DEVICE, obj_mask);
}

/// Serializes GV100 `RM_PMU_VOLT_VOLT_DEVICE_PWM_BOARDOBJ_SET` (`0x40` bytes,
/// `_nv018082rm` + `_nv060681rm` + `_nv016578rm`, verified against GV100 PMU `0x25d8a`/`0x25e4f` `[A]`).
pub fn write_volt_device_pwm_entry_params(
    buf: &mut [u8; VOLT_DEVICE_ENTRY_BYTES],
    p: &VoltDevicePwmParams,
) {
    le::idx::zero(buf);
    buf[0x00] = VOLT_DEVICE_TYPE_PWM; // super.type = VOLT_DEVICE_TYPE_PWM (0x03)
    le::idx::put_u32(buf, 0x08, p.switch_delay_us);
    le::idx::put_u32(buf, 0x0c, p.min_uv);
    le::idx::put_u32(buf, 0x10, p.max_uv);
    le::idx::put_u32(buf, 0x14, p.volt_step_uv);
    // +0x18/+0x1a: powerUp/powerDown times (0 when VBIOS entry size < 32).
    le::idx::put_u32(buf, 0x1c, p.raw_period);
    le::idx::put_u32(buf, 0x20, p.volt_base_uv as u32);
    le::idx::put_u32(buf, 0x24, p.volt_offset_scale_uv as u32);
    le::idx::put_u32(buf, 0x28, u32::from(p.source));
    buf[0x2c] = p.gpio_pin;
    le::idx::put_u32(buf, 0x30, p.hi_offset);
    le::idx::put_u32(buf, 0x34, p.source_hi);
    buf[0x38] = p.b_hi_offset;
    le::idx::put_u32(buf, 0x3c, p.source_hi2);
}

/// Parameters for GV100 `RM_PMU_VOLT_VOLT_RAIL_3X_BOARDOBJ_SET` (`0x50` bytes,
/// `_nv000915rm` + `_nv016645rm` + `_nv060754rm` + `_nv060756rm`,
/// verified against GV100 PMU `0x25b90`/`0x24d34` `[A]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltRail3xParams {
    pub rel_limit_vfe_idx: u16,
    pub alt_rel_limit_vfe_idx: u16,
    pub ov_limit_vfe_idx: u16,
    pub volt_margin_limit_vfe_idx: u16,
    pub boot_volt_vfe_idx: u16,
    /// `0x2a(%r12)` -> PMU `+0x10` (`leakagePwrEquIdx`, VBIOS v1x `+0x07` / v2x `+0x09`).
    pub leakage_pwr_equ_idx: u8,
    /// `0x2c(%r12)` -> PMU `+0x11` (`voltDevIdxDefault`, registered by `_nv016645rm` for `op == 1`;
    /// looked up unconditionally by `VOLT_LOAD` at PMU `0x24d34`).
    pub volt_dev_idx_default: u8,
    /// `0x2d(%r12)` -> PMU `+0x12` (`voltDevIdxIpcVmin`, registered by `_nv016645rm` for `op == 4`).
    pub volt_dev_idx_ipc_vmin: u8,
    /// `0x2b(%r12)` -> PMU `+0x13` (`dynamicPwrEquIdx`, VBIOS v1x `+0x0b` / v2x `+0x0a`).
    pub dynamic_pwr_equ_idx: u8,
    /// `0x48(%r12)` -> PMU `+0x14` (`clkDomainsProgMask`).
    pub clk_domains_prog_mask: u32,
    /// `0x54(%r12)` -> PMU `+0x18` (`voltDevMask`, registered by `_nv016645rm` for `op != 3 && op != 4`).
    pub volt_dev_mask: u32,
    /// `0x60(%r12)` -> PMU `+0x1c` (`voltDevMaskSleep` / secondary mask).
    pub volt_dev_mask_sleep: u32,
    pub vbios_boot_uv: u32,
    pub ba_vmin_volt_dev_idx: u8,
    pub volt_domain: u8,
    pub adc_dev_mask: u8,
    pub adc_vfe_idx0: u16,
    pub adc_vfe_idx1: u16,
}

impl VoltRail3xParams {
    /// Minimal single-rail GV100 LOGIC (`domain = 1`) rail entry matching `_nv060754rm` + `_nv060756rm`.
    pub const fn logic_default(boot_uv: u32) -> Self {
        Self {
            rel_limit_vfe_idx: 0xffff,
            alt_rel_limit_vfe_idx: 0xffff,
            ov_limit_vfe_idx: 0xffff,
            volt_margin_limit_vfe_idx: 0xffff,
            boot_volt_vfe_idx: 0xffff,
            leakage_pwr_equ_idx: 0xff,
            volt_dev_idx_default: 0x00,
            volt_dev_idx_ipc_vmin: 0xff,
            dynamic_pwr_equ_idx: 0xff,
            clk_domains_prog_mask: 0,
            volt_dev_mask: 0x0000_0001,
            volt_dev_mask_sleep: 0,
            vbios_boot_uv: boot_uv,
            ba_vmin_volt_dev_idx: 0xff,
            volt_domain: VOLT_DOMAIN_LOGIC,
            adc_dev_mask: 0,
            adc_vfe_idx0: 0xffff,
            adc_vfe_idx1: 0xffff,
        }
    }
}

/// Serializes the GV100 `VOLT_RAIL` BOARDOBJGRP header (`0x20` bytes, `_nv060784rm` / PMU `0x25cb6`).
pub fn write_volt_rail_grp_hdr(
    buf: &mut [u8; VOLT_RAIL_HDR_BYTES],
    obj_mask: u32,
    volt_domain_hal: u8,
) {
    init_e32_group_header(buf, CLASS_VOLT_RAIL, obj_mask);
    buf[0x0c] = volt_domain_hal;
    le::idx::put_u32(buf, 0x10, obj_mask);
}

/// Serializes the GV100 `VOLT_RAIL` `CMD_GET_STATUS` BOARDOBJGRP header (`0x10` bytes,
/// `_nv060968rm` `0x9cafa3` and PMU ucode `0x24d8c` -> `0x178b1`).
pub fn write_volt_rail_status_grp_hdr(buf: &mut [u8; VOLT_RAIL_STATUS_HDR_BYTES], obj_mask: u32) {
    init_e32_group_header(buf, CLASS_VOLT_RAIL, obj_mask);
}

/// Serializes GV100 `RM_PMU_VOLT_VOLT_RAIL_3X_BOARDOBJ_SET` (`0x50` bytes,
/// `_nv018082rm` + `_nv060754rm` + `_nv060756rm` `[D]`).
pub fn write_volt_rail_3x_entry(buf: &mut [u8; VOLT_RAIL_ENTRY_BYTES], p: &VoltRail3xParams) {
    le::idx::zero(buf);
    buf[0x00] = VOLT_RAIL_TYPE_3X; // super.type = 0x02 (GV100 VOLT_RAIL_3X)
    le::idx::put_u16(buf, 0x06, p.rel_limit_vfe_idx);
    le::idx::put_u16(buf, 0x08, p.alt_rel_limit_vfe_idx);
    le::idx::put_u16(buf, 0x0a, p.ov_limit_vfe_idx);
    le::idx::put_u16(buf, 0x0c, p.volt_margin_limit_vfe_idx);
    le::idx::put_u16(buf, 0x0e, p.boot_volt_vfe_idx);
    buf[0x10] = p.leakage_pwr_equ_idx;
    buf[0x11] = p.volt_dev_idx_default;
    buf[0x12] = p.volt_dev_idx_ipc_vmin;
    buf[0x13] = p.dynamic_pwr_equ_idx;
    le::idx::put_u32(buf, 0x14, p.clk_domains_prog_mask);
    le::idx::put_u32(buf, 0x18, p.volt_dev_mask);
    le::idx::put_u32(buf, 0x1c, p.volt_dev_mask_sleep);
    // +0x20..+0x37: `voltDeltauV[6]` (0 when no registry offset override).
    le::idx::put_u32(buf, 0x38, p.vbios_boot_uv);
    buf[0x3c] = p.ba_vmin_volt_dev_idx;
    buf[0x3d] = p.volt_domain;
    // +0x3e: `bSleep` / LPWR flag (0 when no sleep-only control is active).
    // `_nv060756rm`: ADC fields at `+0x44..+0x49`.
    buf[0x44] = p.adc_dev_mask;
    le::idx::put_u16(buf, 0x46, p.adc_vfe_idx0);
    le::idx::put_u16(buf, 0x48, p.adc_vfe_idx1);
}

/// Serializes GV100 `RM_PMU_VOLT_VOLT_RAIL_3X_BOARDOBJ_SET` (`0x50` bytes) for rail 0 (`LOGIC`).
pub fn write_volt_rail_logic_entry(buf: &mut [u8; VOLT_RAIL_ENTRY_BYTES], boot_uv: u32) {
    let params = VoltRail3xParams::logic_default(boot_uv);
    write_volt_rail_3x_entry(buf, &params);
}

/// Parameters for `RM_PMU_VOLT_VOLT_POLICY_BOARDOBJ_SET` (`0x20` bytes,
/// `_nv060730rm` + `_nv060728rm` / `_nv016627rm` / `_nv060729rm` / `_nv016628rm` / `_nv016626rm`,
/// verified against GV100 PMU `0x25f37`/`0x25f70` `[A]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltPolicyParams {
    pub policy_type: u8,
    /// `railIdx` (`SINGLE_RAIL` / `SINGLE_RAIL_MULTI_STEP` / `SPLIT_RAIL` master) or `railMask` (`MULTI_RAIL`).
    pub rail_idx_or_mask: u32,
    pub rail_idx_slave: u8,
    pub delta_min_vfe_idx: u16,
    pub delta_max_vfe_idx: u16,
    /// `interSwitchDelayus`: `+0x08` (`SINGLE_RAIL_MULTI_STEP`, `_nv016627rm`) or `+0x14` (`SPLIT_RAIL_MULTI_STEP`, `_nv016628rm`).
    pub inter_switch_delay_us: u16,
    /// `SINGLE_RAIL_MULTI_STEP` (`0x04`): `+0x0c = rampUpStepSizeuV`, `+0x10 = rampDownStepSizeuV` (`_nv016627rm`).
    pub ramp_up_step_uv: u32,
    pub ramp_down_step_uv: u32,
}

impl VoltPolicyParams {
    pub const fn single_rail(rail_idx: u8) -> Self {
        Self {
            policy_type: VOLT_POLICY_TYPE_SINGLE_RAIL,
            rail_idx_or_mask: rail_idx as u32,
            rail_idx_slave: 0xff,
            delta_min_vfe_idx: 0xffff,
            delta_max_vfe_idx: 0xffff,
            inter_switch_delay_us: 0,
            ramp_up_step_uv: 0,
            ramp_down_step_uv: 0,
        }
    }
}

/// Serializes the GV100 `VOLT_POLICY` BOARDOBJGRP header (`0x10` bytes, `_nv016608rm` / PMU `0x25ed7`).
pub fn write_volt_policy_grp_hdr(
    buf: &mut [u8; VOLT_POLICY_HDR_BYTES],
    obj_mask: u32,
    perf_core_vf_seq_policy_idx: u8,
) {
    init_e32_group_header(buf, CLASS_VOLT_POLICY, obj_mask);
    buf[0x0c] = perf_core_vf_seq_policy_idx;
}

/// Serializes GV100 `RM_PMU_VOLT_VOLT_POLICY_BOARDOBJ_SET` (`0x20` bytes, `[A]`).
pub fn write_volt_policy_entry(buf: &mut [u8; VOLT_POLICY_ENTRY_BYTES], p: &VoltPolicyParams) {
    le::idx::zero(buf);
    buf[0x00] = p.policy_type; // super.type (`_nv018082rm`)
    match p.policy_type {
        VOLT_POLICY_TYPE_SINGLE_RAIL => {
            buf[0x06] = (p.rail_idx_or_mask & 0xff) as u8;
        }
        VOLT_POLICY_TYPE_SINGLE_RAIL_MULTI_STEP => {
            buf[0x06] = (p.rail_idx_or_mask & 0xff) as u8;
            le::idx::put_u16(buf, 0x08, p.inter_switch_delay_us);
            le::idx::put_u32(buf, 0x0c, p.ramp_up_step_uv);
            le::idx::put_u32(buf, 0x10, p.ramp_down_step_uv);
        }
        VOLT_POLICY_TYPE_SPLIT_RAIL_SINGLE_STEP => {
            buf[0x06] = (p.rail_idx_or_mask & 0xff) as u8;
            buf[0x07] = p.rail_idx_slave;
            le::idx::put_u16(buf, 0x08, p.delta_min_vfe_idx);
            le::idx::put_u16(buf, 0x0a, p.delta_max_vfe_idx);
        }
        VOLT_POLICY_TYPE_SPLIT_RAIL_MULTI_STEP => {
            buf[0x06] = (p.rail_idx_or_mask & 0xff) as u8;
            buf[0x07] = p.rail_idx_slave;
            le::idx::put_u16(buf, 0x08, p.delta_min_vfe_idx);
            le::idx::put_u16(buf, 0x0a, p.delta_max_vfe_idx);
            le::idx::put_u16(buf, 0x14, p.inter_switch_delay_us);
        }
        _ => {
            // `MULTI_RAIL` (`0x05`) / `_SINGLE_STEP` (`0x07`) / `_MULTI_STEP` (`0x08`):
            // `_nv016626rm`/`_nv016624rm`/`_nv016625rm` export railMask at `+0x08`.
            le::idx::put_u32(buf, 0x08, p.rail_idx_or_mask);
        }
    }
}

/// Serializes GV100 `RM_PMU_VOLT_VOLT_POLICY_SINGLE_RAIL_BOARDOBJ_SET` (`0x20` bytes,
/// `_nv060727rm` + `_nv060725rm`).
pub fn write_volt_policy_single_rail_entry(buf: &mut [u8; VOLT_POLICY_ENTRY_BYTES], rail_idx: u8) {
    let params = VoltPolicyParams::single_rail(rail_idx);
    write_volt_policy_entry(buf, &params);
}

/// Builds a `RM_PMU_UNIT_VOLT` `BOARDOBJ_GRP_CMD` RPC (`_nv012206rm`, `0x14` bytes).
pub fn build_volt_boardobjgrp_rpc(class_id: u8, copy_out: bool) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    build_unit_boardobjgrp_cmd_rpc(UNIT_VOLT, class_id, copy_out)
}

/// Builds a `RM_PMU_UNIT_VOLT` `BOARDOBJ_GRP_CMD` `CMD_SET` RPC (`bCopyOut = false`).
pub fn build_volt_boardobjgrp_set_rpc(class_id: u8) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    build_volt_boardobjgrp_rpc(class_id, false)
}

/// Builds a `RM_PMU_UNIT_VOLT` `BOARDOBJ_GRP_CMD` `CMD_GET_STATUS` RPC (`bCopyOut = true`).
pub fn build_volt_boardobjgrp_get_status_rpc(class_id: u8) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    build_volt_boardobjgrp_rpc(class_id, true)
}

/// Builds a `RM_PMU_UNIT_THERM` `BOARDOBJ_GRP_CMD` `CMD_SET` RPC (`unit = 0x14`, `0x14` bytes,
/// PMU `0x07838` -> `0x07997` `[A]`).
pub fn build_therm_boardobjgrp_set_rpc(class_id: u8) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    build_unit_boardobjgrp_cmd_rpc(UNIT_THERM, class_id, false)
}

/// Parsed `RM_PMU_VOLT_VOLT_RAIL_BOARDOBJ_GET_STATUS` entry (`0x60` bytes, PMU ucode `0x2499a`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoltRailStatus {
    pub cur_uv: u32,
    pub rel_limit_uv: u32,
    pub alt_rel_limit_uv: u32,
    pub ov_limit_uv: u32,
    /// `[pRail + 0x3c]` (`voltMaxLimituV`) — the exact ceiling read by
    /// `voltPolicySetVoltage_SINGLE_RAIL` (`0x254fe` -> `0x24498`).
    pub max_limit_uv: u32,
    pub vmin_limit_uv: u32,
    pub margin_limit_uv: u32,
}

/// Extracts fields from a `VOLT_RAIL` `GET_STATUS` entry (`0x60` bytes at `0x1e6da0 + 0x10`).
pub fn parse_volt_rail_status_entry(entry: &[u8; VOLT_RAIL_STATUS_ENTRY_BYTES]) -> VoltRailStatus {
    VoltRailStatus {
        cur_uv: le::idx::u32(entry, 0x0c),
        rel_limit_uv: le::idx::u32(entry, 0x14),
        alt_rel_limit_uv: le::idx::u32(entry, 0x18),
        ov_limit_uv: le::idx::u32(entry, 0x1c),
        max_limit_uv: le::idx::u32(entry, 0x20),
        vmin_limit_uv: le::idx::u32(entry, 0x24),
        margin_limit_uv: le::idx::u32(entry, 0x28),
    }
}

/// Returns `true` iff the PMU rail's live `maxLimituV` (`[pRail + 0x3c]`) allows
/// `VOLT_SET_VOLTAGE` for `target_uv` without clamping down below the safe target.
#[inline]
pub const fn volt_rail_max_limit_allows(max_limit_uv: u32, target_uv: u32) -> bool {
    VoltBounds::DEFAULT.max_limit_allows(max_limit_uv, target_uv)
}

/// Builds a `RM_PMU_RPC_ID_VOLT_LOAD` RPC (`_nv060709rm`, `0x10` bytes).
pub fn build_volt_load_rpc() -> [u8; RPC_SIZE_VOLT_LOAD] {
    let mut rpc = [0u8; RPC_SIZE_VOLT_LOAD];
    rpc[0] = 0x00;
    rpc[1] = UNIT_VOLT;
    rpc[2] = FUNC_VOLT_LOAD;
    rpc
}

/// Builds a `RM_PMU_RPC_ID_VOLT_VOLT_RAIL_GET_VOLTAGE` RPC (`_nv060962rm`, `0x18` bytes).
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
    le::idx::u32(rpc, 0x10)
}

/// Initializes a `RM_PMU_RPC_ID_VOLT_VOLT_SET_VOLTAGE` RPC (`_nv060981rm`, `0xd8` bytes)
/// targeting a single rail with explicit VBIOS-intersected [`VoltBounds`].
pub fn init_volt_set_voltage_rpc_bounded(
    rpc: &mut [u8; RPC_SIZE_VOLT_SET_VOLTAGE],
    client_id: u8,
    rail_idx: u8,
    target_uv: u32,
    bounds: VoltBounds,
) {
    let clamped_uv = bounds.clamp(target_uv);
    le::idx::zero(rpc);
    rpc[1] = UNIT_VOLT;
    rpc[2] = FUNC_VOLT_SET_VOLTAGE;
    rpc[0x10] = client_id;
    le::idx::put_u32(rpc, 0x14, 1);
    rpc[0x18] = rail_idx;
    le::idx::put_u32_opaque(rpc, 0x1c, clamped_uv);
    le::idx::put_u32_opaque(rpc, 0x20, clamped_uv);
}

/// Initializes a `RM_PMU_RPC_ID_VOLT_VOLT_SET_VOLTAGE` RPC (`_nv060981rm`, `0xd8` bytes)
/// targeting a single rail (`rail_idx = 0` for `LOGIC`) with default safety bounds.
pub fn init_volt_set_voltage_rpc(
    rpc: &mut [u8; RPC_SIZE_VOLT_SET_VOLTAGE],
    client_id: u8,
    rail_idx: u8,
    target_uv: u32,
) {
    init_volt_set_voltage_rpc_bounded(rpc, client_id, rail_idx, target_uv, VoltBounds::DEFAULT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voltage_clamps_and_vf_curve_are_safe() {
        assert_eq!(MIN_SAFE_VOLT_UV, 600_000);
        assert_eq!(clamp_safe_volt_uv(500_000), MIN_SAFE_VOLT_UV);
        assert_eq!(clamp_safe_volt_uv(668_750), 668_750);
        assert_eq!(clamp_safe_volt_uv(1_500_000), MAX_SAFE_VOLT_UV);
        assert_eq!(target_volt_uv_for_ndiv(172), 750_000);
        assert_eq!(target_volt_uv_for_ndiv(190), 837_500);
        assert_eq!(target_volt_uv_for_ndiv(204), 900_000);
        assert_eq!(target_volt_uv_for_ndiv(217), MAX_SAFE_VOLT_UV);
        let mut prev = 0u32;
        for ndiv in 172..=217 {
            let v = target_volt_uv_for_ndiv(ndiv);
            assert_eq!(v % VOLT_STEP_UV, 0);
            assert!(v >= prev);
            prev = v;
        }
        assert!(target_volt_uv_for_ndiv(250) <= MAX_SAFE_VOLT_UV);

        // VBIOS intersection clamps inside hard limits and rejects inverted/zero/disjoint bounds.
        let b = VoltBounds::from_vbios(550_000, 1_025_000).expect("overlapping range");
        assert_eq!(b.min_uv, 600_000);
        assert_eq!(b.max_uv, 1_025_000);
        assert_eq!(b.clamp(1_050_000), 1_025_000);
        assert_eq!(VoltBounds::from_vbios(900_000, 700_000), None);
        assert_eq!(VoltBounds::from_vbios(0, 0), None);
        assert_eq!(VoltBounds::from_vbios(500_000, 575_000), None);
        assert_eq!(VoltBounds::from_vbios(1_100_000, 1_200_000), None);

        // Inverse VF curve (`max_gpc_ndiv_for_rail_uv`) prevents undervolting on low/mid rails.
        assert_eq!(max_gpc_ndiv_for_rail_uv(718_750), None);
        assert_eq!(max_gpc_ndiv_for_rail_uv(725_000), None);
        assert_eq!(max_gpc_ndiv_for_rail_uv(750_000), None);
        assert_eq!(max_gpc_ndiv_for_rail_uv(837_500), Some(190));
        assert_eq!(max_gpc_ndiv_for_rail_uv(900_000), Some(204));
        assert_eq!(max_gpc_ndiv_for_rail_uv(1_050_000), Some(217));
        assert!(!VfCurveProfile::TeslaV100.rail_supports_ndiv(1_050_000, 218));
        // Workstation static-NAFLL droop-guardband V/F curve (exact 6.25 mV PWM quanta,
        // no premature unlock above NDIV 188 at the 1.05 V ceiling).
        let ws = VfCurveProfile::WorkstationStaticNafll;
        assert_eq!(ws.target_volt_uv(172), 950_000);
        assert_eq!(
            ws.target_volt_uv(WORKSTATION_DEFAULT_P0_GPC_NDIV),
            1_000_000
        );
        assert_eq!(ws.target_volt_uv(184), 1_025_000);
        assert_eq!(ws.target_volt_uv(188), 1_050_000);
        assert_eq!(ws.target_volt_uv(204), MAX_SAFE_VOLT_UV);
        assert!(ws.required_volt_uv(189) > MAX_SAFE_VOLT_UV);
        assert!(ws.rail_supports_ndiv(1_000_000, 180));
        assert!(!ws.rail_supports_ndiv(1_000_000, 181));
        assert!(ws.rail_supports_ndiv(1_050_000, 188));
        assert!(!ws.rail_supports_ndiv(1_050_000, 189));
        assert!(!ws.rail_supports_ndiv(1_050_000, 217));
        assert_eq!(ws.max_gpc_ndiv_for_rail_uv(950_000), None);
        assert_eq!(ws.max_gpc_ndiv_for_rail_uv(1_000_000), Some(180));
        assert_eq!(ws.max_gpc_ndiv_for_rail_uv(1_025_000), Some(184));
        assert_eq!(ws.max_gpc_ndiv_for_rail_uv(1_050_000), Some(188));
        assert_eq!(ws.max_gpc_ndiv_for_rail_uv(u32::MAX), Some(188));
        let mut ws_prev = 0u32;
        for ndiv in 172u16..=WORKSTATION_MAX_GUARDED_GPC_NDIV {
            let req = ws.required_volt_uv(ndiv);
            assert_eq!(req % VOLT_STEP_UV, 0);
            assert_eq!(ws.target_volt_uv(ndiv), req);
            assert!(req > ws_prev);
            ws_prev = req;
            if ndiv > 172 {
                assert_eq!(ws.max_gpc_ndiv_for_rail_uv(req), Some(ndiv));
                assert_eq!(
                    ws.max_gpc_ndiv_for_rail_uv(req.saturating_sub(1)),
                    if ndiv == 173 { None } else { Some(ndiv - 1) }
                );
            }
        }
        for ndiv in 173u16..=217 {
            let req_uv = target_volt_uv_for_ndiv(ndiv);
            let backed = max_gpc_ndiv_for_rail_uv(req_uv).expect("backed above 172");
            assert!(backed >= ndiv);
            assert!(target_volt_uv_for_ndiv(backed) <= req_uv);
        }
    }

    #[test]
    fn voltage_stepping_respects_25mv_cap_including_quadro_gv100_bins() {
        // Tesla V100 nominal ramp.
        let mut cur = 750_000;
        let target = 862_500;
        let mut steps = 0;
        while cur < target {
            let next = next_volt_step_uv(cur, target);
            assert!(next > cur);
            assert!(next - cur <= MAX_VOLT_STEP_UV);
            cur = next;
            steps += 1;
        }
        assert_eq!(cur, target);
        assert_eq!(steps, 5); // 750 -> 775 -> 800 -> 825 -> 850 -> 862.5

        // Quadro GV100 lowest boot bin (0x3b = 668.75 mV) -> 1.05 V ceiling & full rollback.
        let mut cur_q = 668_750;
        let mut up_steps = 0u32;
        while cur_q < MAX_SAFE_VOLT_UV {
            let next = next_volt_step_uv(cur_q, MAX_SAFE_VOLT_UV);
            assert!(next > cur_q && next - cur_q <= MAX_VOLT_STEP_UV);
            cur_q = next;
            up_steps += 1;
        }
        assert_eq!(cur_q, MAX_SAFE_VOLT_UV);
        assert_eq!(up_steps, 16);
        assert!(up_steps <= MAX_VOLT_RAMP_STEPS);

        let mut down_steps = 0u32;
        while cur_q > 668_750 {
            let next = next_safe_rollback_step_uv(cur_q, 668_750).expect("Quadro rollback step");
            assert!(cur_q - next <= MAX_VOLT_STEP_UV);
            cur_q = next;
            down_steps += 1;
        }
        assert_eq!(cur_q, 668_750);
        assert_eq!(down_steps, 16);
    }

    #[test]
    fn rollback_step_enforces_limit_on_encoded_voltage() {
        assert_eq!(next_safe_rollback_step_uv(1_125_000, 950_000), None);
        assert_eq!(
            next_safe_rollback_step_uv(MAX_SAFE_VOLT_UV + MAX_VOLT_STEP_UV + 1, 950_000),
            None
        );
        assert_eq!(
            next_safe_rollback_step_uv(MAX_SAFE_VOLT_UV + MAX_VOLT_STEP_UV, 950_000),
            Some(MAX_SAFE_VOLT_UV)
        );
        let mut cur = 950_000;
        let target = 830_000;
        let mut steps = 0;
        while cur > target {
            let next = next_safe_rollback_step_uv(cur, target).expect("in-range rollback step");
            assert!(cur - next <= MAX_VOLT_STEP_UV);
            cur = next;
            steps += 1;
        }
        assert_eq!(cur, target);
        assert_eq!(steps, 5);
        assert_eq!(next_safe_rollback_step_uv(830_000, 830_000), None);
        assert_eq!(next_safe_rollback_step_uv(668_750, 830_000), None);
    }

    #[test]
    fn signed_22_24_pwm_source_and_domain_hal_mapping_match_580_rea() {
        assert_eq!(decode_signed_22_24(300_000), 300_000);
        assert_eq!(decode_signed_22_24(1_000_000), 1_000_000);
        assert_eq!(decode_signed_22_24(0x001f_ffff), 2_097_151);
        assert_eq!(decode_signed_22_24(0x0020_0000), -2_097_152);
        assert_eq!(decode_signed_22_24(0x003f_ffff), -1);
        // -1,000,000 in 24-bit two's complement (`_nv000275rm` sign bit = bit 21).
        let neg_1v = (-1_000_000i32 as u32) & 0x00ff_ffff;
        assert_eq!(decode_signed_22_24(neg_1v), -1_000_000);
        // Upper 8 bits (step_size in param3) are always masked off.
        assert_eq!(decode_signed_22_24(0xab00_0000 | neg_1v), -1_000_000);

        assert_eq!(pwm_raw_period_from_freq_hz(675_000, 0x00a0), 0x00a0);
        assert_eq!(pwm_raw_period_from_freq_hz(0, 0x00c0), 0x00c0);
        // Bus-error sentinels must fall back to 0x00a0, never leaking 0x0fff.
        assert_eq!(pwm_raw_period_from_freq_hz(0, u32::MAX), 0x00a0);
        assert_eq!(pwm_raw_period_from_freq_hz(0, 0xbadf_5620), 0x00a0);
        assert_eq!(pwm_step_uv(1_000_000, 160), 6_250);
        assert_eq!(pwm_step_uv(-1_000_000, 160), 6_250);

        assert_eq!(
            pwm_source_for_op(VOLT_DEV_OP_DEFAULT, VOLT_DOMAIN_LOGIC),
            Some(PWM_SOURCE_THERM_VID_PWM_0)
        );
        assert_eq!(
            pwm_source_for_op(VOLT_DEV_OP_DEFAULT, VOLT_DOMAIN_SRAM),
            Some(PWM_SOURCE_THERM_VID_PWM_1)
        );
        assert_eq!(
            pwm_source_for_op(VOLT_DEV_OP_LPWR_SLEEP_STATE, VOLT_DOMAIN_LOGIC),
            Some(PWM_SOURCE_THERM_VID_PWM_0_SLEEP)
        );
        assert_eq!(
            pwm_source_for_op(VOLT_DEV_OP_IPC_VMIN, VOLT_DOMAIN_LOGIC),
            Some(PWM_SOURCE_THERM_IPC_VMIN_VID_PWM_0)
        );
        assert_eq!(pwm_source_for_op(0, VOLT_DOMAIN_LOGIC), None);
        assert_eq!(pwm_source_for_op(5, VOLT_DOMAIN_LOGIC), None);

        assert_eq!(volt_domain_from_idx(0, 0), VOLT_DOMAIN_LOGIC);
        assert_eq!(volt_domain_from_idx(0, 1), 0);
        assert_eq!(volt_domain_from_idx(2, 0), VOLT_DOMAIN_LOGIC);
        assert_eq!(volt_domain_from_idx(2, 1), 3);
    }

    #[test]
    fn volt_rail_3x_and_policy_and_device_layouts_match_580_rea() {
        let mut dev_hdr = [0u8; VOLT_DEVICE_HDR_BYTES];
        write_volt_device_grp_hdr(&mut dev_hdr, 0x01);
        assert_eq!(&dev_hdr[0..4], &[0x01, 0xff, CLASS_VOLT_DEVICE, 0x00]);
        assert_eq!(u16::from_le_bytes([dev_hdr[4], dev_hdr[5]]), 1);
        assert_eq!(u32::from_le_bytes(dev_hdr[8..12].try_into().unwrap()), 1);

        let mut dev_ent = [0xaa; VOLT_DEVICE_ENTRY_BYTES];
        write_volt_device_pwm_entry_params(
            &mut dev_ent,
            &VoltDevicePwmParams::gv100_default(0xa0, 300_000, 1_000_000),
        );
        assert_eq!(dev_ent[0x00], VOLT_DEVICE_TYPE_PWM);
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x08..0x0c].try_into().unwrap()),
            128
        ); // switchDelayus (`_nv060681rm` +0x08)
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x0c..0x10].try_into().unwrap()),
            MIN_SAFE_VOLT_UV
        );
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x10..0x14].try_into().unwrap()),
            MAX_SAFE_VOLT_UV
        );
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x14..0x18].try_into().unwrap()),
            VOLT_STEP_UV
        ); // voltageStepuV (`_nv060681rm` +0x14)
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x1c..0x20].try_into().unwrap()),
            0x00a0
        ); // rawPeriod (`_nv016578rm` +0x1c)
        assert_eq!(
            i32::from_le_bytes(dev_ent[0x20..0x24].try_into().unwrap()),
            300_000
        ); // voltageBaseuV (`_nv016578rm` +0x20)
        assert_eq!(
            i32::from_le_bytes(dev_ent[0x24..0x28].try_into().unwrap()),
            1_000_000
        ); // voltageOffsetScaleuV (`_nv016578rm` +0x24)
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x28..0x2c].try_into().unwrap()),
            u32::from(PWM_SOURCE_THERM_VID_PWM_0)
        ); // source (`_nv016578rm` +0x28)
        assert_eq!(dev_ent[0x2c], 0xff); // gpioPin
        assert_eq!(
            u32::from_le_bytes(dev_ent[0x30..0x34].try_into().unwrap()),
            0xffff_ffff
        ); // hiOffset

        let mut rail_hdr = [0u8; VOLT_RAIL_HDR_BYTES];
        write_volt_rail_grp_hdr(&mut rail_hdr, 0x01, VOLT_DOMAIN_HAL_SINGLE_RAIL);
        assert_eq!(&rail_hdr[0..4], &[0x01, 0xff, CLASS_VOLT_RAIL, 0x00]);
        assert_eq!(rail_hdr[0x0c], VOLT_DOMAIN_HAL_SINGLE_RAIL);
        assert_eq!(
            u32::from_le_bytes(rail_hdr[0x10..0x14].try_into().unwrap()),
            1
        );

        let mut rail_ent = [0xaa; VOLT_RAIL_ENTRY_BYTES];
        let mut rparams = VoltRail3xParams::logic_default(668_750);
        rparams.leakage_pwr_equ_idx = 3;
        rparams.volt_dev_idx_default = 0;
        rparams.volt_dev_idx_ipc_vmin = 2;
        rparams.boot_volt_vfe_idx = 0x1234;
        rparams.dynamic_pwr_equ_idx = 4;
        rparams.clk_domains_prog_mask = 0x05;
        rparams.volt_dev_mask = 0x03;
        rparams.volt_dev_mask_sleep = 1 << 1;
        write_volt_rail_3x_entry(&mut rail_ent, &rparams);
        assert_eq!(rail_ent[0x00], VOLT_RAIL_TYPE_3X);
        assert_eq!(u16::from_le_bytes([rail_ent[0x0e], rail_ent[0x0f]]), 0x1234); // bootVoltVfeEquIdx (`_nv060754rm` +0x0e)
        assert_eq!(rail_ent[0x10], 0x03); // leakagePwrEquIdx (`_nv060754rm` +0x10)
        assert_eq!(rail_ent[0x11], 0x00); // voltDevIdxDefault (`_nv016645rm` + `_nv060754rm` +0x11)
        assert_eq!(rail_ent[0x12], 0x02); // voltDevIdxIpcVmin (`_nv060754rm` +0x12)
        assert_eq!(rail_ent[0x13], 0x04); // dynamicPwrEquIdx (`_nv060754rm` +0x13)
        assert_eq!(
            u32::from_le_bytes(rail_ent[0x14..0x18].try_into().unwrap()),
            0x05
        ); // clkDomainsProgMask (`_nv060754rm` +0x14)
        assert_eq!(
            u32::from_le_bytes(rail_ent[0x18..0x1c].try_into().unwrap()),
            0x03
        ); // voltDevMask (`_nv016645rm` + `_nv060754rm` +0x18)
        assert_eq!(
            u32::from_le_bytes(rail_ent[0x1c..0x20].try_into().unwrap()),
            1 << 1
        ); // voltDevMaskSleep (`_nv060754rm` +0x1c)
        assert_eq!(
            u32::from_le_bytes(rail_ent[0x38..0x3c].try_into().unwrap()),
            668_750
        ); // vbiosBootVoltageuV (`_nv060754rm` +0x38)
        assert_eq!(rail_ent[0x3c], 0xff); // baVminVoltDevIdx (`_nv060754rm` +0x3c)
        assert_eq!(rail_ent[0x3d], VOLT_DOMAIN_LOGIC); // voltDomain (`_nv060754rm` +0x3d)
        assert_eq!(rail_ent[0x44], 0); // adcDevMask (`_nv060756rm` +0x44)
        assert_eq!(u16::from_le_bytes([rail_ent[0x46], rail_ent[0x47]]), 0xffff);
        assert_eq!(u16::from_le_bytes([rail_ent[0x48], rail_ent[0x49]]), 0xffff);
        assert!(rail_ent[0x4a..].iter().all(|&b| b == 0));

        // VOLT_POLICY: SINGLE_RAIL (`_nv060728rm`), SINGLE_RAIL_MULTI_STEP (`_nv016627rm`),
        // SPLIT_RAIL (`_nv060729rm`/`_nv016628rm`).
        let mut pol_hdr = [0u8; VOLT_POLICY_HDR_BYTES];
        write_volt_policy_grp_hdr(&mut pol_hdr, 0x01, 0x00);
        assert_eq!(&pol_hdr[0..4], &[0x01, 0xff, CLASS_VOLT_POLICY, 0x00]);

        let mut pol_ent = [0xaa; VOLT_POLICY_ENTRY_BYTES];
        write_volt_policy_single_rail_entry(&mut pol_ent, 0);
        assert_eq!(pol_ent[0x00], VOLT_POLICY_TYPE_SINGLE_RAIL);
        assert_eq!(pol_ent[0x06], 0);

        write_volt_policy_entry(
            &mut pol_ent,
            &VoltPolicyParams {
                policy_type: VOLT_POLICY_TYPE_SINGLE_RAIL_MULTI_STEP,
                rail_idx_or_mask: 0,
                rail_idx_slave: 0xff,
                delta_min_vfe_idx: 0xffff,
                delta_max_vfe_idx: 0xffff,
                inter_switch_delay_us: 200,
                ramp_up_step_uv: 25_000,
                ramp_down_step_uv: 12_500,
            },
        );
        assert_eq!(pol_ent[0x06], 0);
        assert_eq!(u16::from_le_bytes([pol_ent[0x08], pol_ent[0x09]]), 200);
        assert_eq!(
            u32::from_le_bytes(pol_ent[0x0c..0x10].try_into().unwrap()),
            25_000
        );
        assert_eq!(
            u32::from_le_bytes(pol_ent[0x10..0x14].try_into().unwrap()),
            12_500
        );

        write_volt_policy_entry(
            &mut pol_ent,
            &VoltPolicyParams {
                policy_type: VOLT_POLICY_TYPE_SPLIT_RAIL_MULTI_STEP,
                rail_idx_or_mask: 0,
                rail_idx_slave: 1,
                delta_min_vfe_idx: 0x0012,
                delta_max_vfe_idx: 0x0034,
                inter_switch_delay_us: 150,
                ramp_up_step_uv: 0,
                ramp_down_step_uv: 0,
            },
        );
        assert_eq!(pol_ent[0x06], 0);
        assert_eq!(pol_ent[0x07], 1);
        assert_eq!(u16::from_le_bytes([pol_ent[0x08], pol_ent[0x09]]), 0x0012);
        assert_eq!(u16::from_le_bytes([pol_ent[0x0a], pol_ent[0x0b]]), 0x0034);
        assert_eq!(u16::from_le_bytes([pol_ent[0x14], pol_ent[0x15]]), 150);
    }

    #[test]
    fn volt_set_rpc_matches_580_layout() {
        let mut rpc = [0u8; RPC_SIZE_VOLT_SET_VOLTAGE];
        init_volt_set_voltage_rpc(&mut rpc, VOLT_CLIENT_PERF_CORE_VF_SEQ, 0, 950_000);
        assert_eq!(rpc[1], UNIT_VOLT);
        assert_eq!(rpc[2], FUNC_VOLT_SET_VOLTAGE);
        assert_eq!(rpc[0x10], VOLT_CLIENT_PERF_CORE_VF_SEQ);
        assert_eq!(rpc[0x14], 1);
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            950_000
        );
        // Low-voltage Quadro GV100 rollback target (668.75 mV) encodes verbatim.
        init_volt_set_voltage_rpc(&mut rpc, VOLT_CLIENT_PERF_CORE_VF_SEQ, 0, 668_750);
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            668_750
        );
        // Overvolt request is hard-clamped to 1.05 V.
        init_volt_set_voltage_rpc(&mut rpc, VOLT_CLIENT_PERF_CORE_VF_SEQ, 0, 1_400_000);
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            MAX_SAFE_VOLT_UV
        );
        // Bounded RPC respects VBIOS ceiling.
        init_volt_set_voltage_rpc_bounded(
            &mut rpc,
            VOLT_CLIENT_PERF_CORE_VF_SEQ,
            0,
            1_050_000,
            VoltBounds::from_vbios(650_000, 1_000_000).unwrap(),
        );
        assert_eq!(
            u32::from_le_bytes(rpc[0x1c..0x20].try_into().unwrap()),
            1_000_000
        );
    }

    #[test]
    fn first_set_timeout_keeps_rollback_estimate_out_of_verified_telemetry() {
        let outcome = build_pmu_volt_init_result(
            true,
            Some(830_000),
            None,
            855_000,
            true,
            0x29, // TIMEOUT
            false,
        );
        assert!(!outcome.raised);
        assert!(outcome.volt_ambig_or_changed);
        assert_eq!(outcome.verified_uv, None);
        assert_eq!(outcome.rollback_uv, 855_000);
        assert_eq!(outcome.orig_uv, 830_000);
        assert_eq!(
            startup_hwmon_volt_uv(outcome.verified_uv, outcome.volt_ambig_or_changed),
            None
        );
    }

    #[test]
    fn resolve_post_set_readings_uses_pwm_without_stale_cur_and_pmu_when_pwm_missing() {
        // First SET (750 -> 775 mV) timed out; PMU GET failed but live PWM reads 775 mV:
        // telemetry must report live 775 mV, never stale pre-SET 750 mV.
        let (ver, inc) = resolve_post_set_readings(
            Some(750_000),
            Some(750_000),
            None,
            Some(775_000),
            true,
            0x29,
        );
        assert_eq!(ver, Some(775_000));
        assert!(inc);
        let timed_out =
            build_pmu_volt_init_result(true, Some(750_000), ver, 775_000, true, 0x29, inc);
        assert!(!timed_out.raised);
        assert!(timed_out.volt_ambig_or_changed);
        assert_eq!(timed_out.verified_uv, Some(775_000));

        // Clean SET ramp (830 -> 950 mV) confirmed by PMU GET, transient VID0_PWM_0 read error
        // leaves uv_after = None: must recognize volt_increased = true from PMU readings.
        let (ver_pmu, inc_pmu) =
            resolve_post_set_readings(Some(830_000), Some(830_000), Some(950_000), None, true, 0);
        assert_eq!(ver_pmu, Some(950_000));
        assert!(inc_pmu);
        let raised =
            build_pmu_volt_init_result(true, Some(830_000), ver_pmu, 950_000, true, 0, inc_pmu);
        assert!(raised.raised);
        assert_eq!(raised.verified_uv, Some(950_000));

        // No-SET path with missing PWM stays classified as unchanged (`volt_increased = false`)
        // while preserving verified boot reading.
        let (ver_noset, inc_noset) =
            resolve_post_set_readings(Some(830_000), Some(830_000), None, None, false, 0);
        assert_eq!(ver_noset, Some(830_000));
        assert!(!inc_noset);

        // Missing initial PWM + higher final PWM without any SET must NOT compare PMU boot
        // (750 mV) against final PWM (756.25 mV) across sources.
        let (ver_cross, inc_cross) =
            resolve_post_set_readings(Some(750_000), None, None, Some(756_250), false, 0);
        assert_eq!(ver_cross, Some(750_000));
        assert!(!inc_cross);
        let unchanged = build_pmu_volt_init_result(
            true,
            Some(750_000),
            ver_cross,
            750_000,
            false,
            0,
            inc_cross,
        );
        assert!(!unchanged.raised);
        assert!(!unchanged.volt_ambig_or_changed);
        assert_eq!(unchanged.verified_uv, Some(750_000));

        // Missing initial PWM + clean submitted SET falls back to paired PMU readings.
        let (ver_pmu2, inc_pmu2) =
            resolve_post_set_readings(Some(750_000), None, Some(812_500), Some(812_500), true, 0);
        assert_eq!(ver_pmu2, Some(812_500));
        assert!(inc_pmu2);

        // Startup upward-step guard: if clamping to `bounds.min_uv` makes the first encoded
        // step exceed 25 mV above the measured rail, reject the increase; accept <= 25 mV.
        let high_floor = VoltBounds::from_vbios(750_000, 1_050_000).unwrap();
        assert_eq!(high_floor.next_safe_upward_step(718_750, 900_000), None);
        let ok_floor = VoltBounds::from_vbios(737_500, 1_050_000).unwrap();
        assert_eq!(
            ok_floor.next_safe_upward_step(718_750, 900_000),
            Some(743_750)
        );
    }

    #[test]
    fn published_set_without_post_readback_withholds_verified_hwmon_and_keeps_recovery() {
        let outcome =
            build_pmu_volt_init_result(true, Some(750_000), None, 812_500, true, 0, false);
        assert!(!outcome.raised);
        assert!(outcome.volt_ambig_or_changed);
        assert_eq!(outcome.verified_uv, None);
        assert_eq!(outcome.orig_uv, 750_000);
        assert_eq!(outcome.rollback_uv, 812_500);
        assert_eq!(
            startup_hwmon_volt_uv(outcome.verified_uv, outcome.volt_ambig_or_changed),
            None
        );

        // When no SET was published, the verified boot reading is preserved.
        let untouched = build_pmu_volt_init_result(
            true,
            Some(750_000),
            Some(750_000),
            750_000,
            false,
            0,
            false,
        );
        assert!(!untouched.volt_ambig_or_changed);
        assert_eq!(untouched.verified_uv, Some(750_000));
        assert_eq!(
            startup_hwmon_volt_uv(untouched.verified_uv, untouched.volt_ambig_or_changed),
            Some(750_000)
        );
    }

    #[test]
    fn later_set_timeout_publishes_last_verified_step_and_retains_submitted_for_recovery() {
        let outcome = build_pmu_volt_init_result(
            true,
            Some(830_000),
            Some(855_000),
            880_000,
            true,
            0x29,
            true,
        );
        assert!(!outcome.raised);
        assert!(outcome.volt_ambig_or_changed);
        assert_eq!(outcome.verified_uv, Some(855_000));
        assert_eq!(outcome.rollback_uv, 880_000);
        assert_eq!(
            startup_hwmon_volt_uv(outcome.verified_uv, outcome.volt_ambig_or_changed),
            Some(855_000)
        );
    }

    #[test]
    fn verified_ramp_publishes_reached_voltage_and_matches_rollback_estimate() {
        let outcome =
            build_pmu_volt_init_result(true, Some(668_750), Some(950_000), 950_000, true, 0, true);
        assert!(outcome.raised);
        assert!(outcome.volt_ambig_or_changed);
        assert_eq!(outcome.verified_uv, Some(950_000));
        assert_eq!(outcome.rollback_uv, 950_000);
        assert_eq!(outcome.orig_uv, 668_750);
        assert_eq!(
            startup_hwmon_volt_uv(outcome.verified_uv, outcome.volt_ambig_or_changed),
            Some(950_000)
        );
    }

    #[test]
    fn inherited_pending_rollback_without_live_read_does_not_publish_estimate() {
        let failed_load =
            build_pmu_volt_init_result(false, None, None, BOOT_VOLT_UV, false, 0xffff, false);
        assert!(!failed_load.raised);
        assert!(!failed_load.volt_ambig_or_changed);
        assert_eq!(failed_load.verified_uv, None);
        assert_eq!(startup_hwmon_volt_uv(failed_load.verified_uv, true), None);
        assert_eq!(
            startup_hwmon_volt_uv(failed_load.verified_uv, false),
            Some(BOOT_VOLT_UV)
        );
        assert_eq!(startup_hwmon_volt_uv(None, true), None);
        assert_eq!(startup_hwmon_volt_uv(None, false), Some(BOOT_VOLT_UV));
    }

    #[test]
    fn volt_rail_get_status_header_rpc_and_max_limit_gate_match_580_pmu() {
        let mut hdr = [0u8; VOLT_RAIL_STATUS_HDR_BYTES];
        write_volt_rail_status_grp_hdr(&mut hdr, 0x01);
        assert_eq!(&hdr[0..4], &[0x01, 0xff, CLASS_VOLT_RAIL, 0x00]);
        assert_eq!(le::u16(&hdr, 0x04), 1);
        assert_eq!(le::u32(&hdr, 0x08), 1);

        let set_rpc = build_volt_boardobjgrp_set_rpc(CLASS_VOLT_RAIL);
        assert_eq!(set_rpc[1], UNIT_VOLT);
        assert_eq!(set_rpc[2], FUNC_BOARDOBJ_GRP_CMD);
        assert_eq!(set_rpc[0x10], CLASS_VOLT_RAIL);
        assert_eq!(set_rpc[0x11], 0x00);

        let get_rpc = build_volt_boardobjgrp_get_status_rpc(CLASS_VOLT_RAIL);
        assert_eq!(get_rpc[1], UNIT_VOLT);
        assert_eq!(get_rpc[2], FUNC_BOARDOBJ_GRP_CMD);
        assert_eq!(get_rpc[0x10], CLASS_VOLT_RAIL);
        assert_eq!(get_rpc[0x11], 0x01);

        let mut entry = [0u8; VOLT_RAIL_STATUS_ENTRY_BYTES];
        le::set::u32(&mut entry, 0x0c, 718_750);
        le::set::u32(&mut entry, 0x14, 1_068_750);
        le::set::u32(&mut entry, 0x20, 0xffff_ffff);
        le::set::u32(&mut entry, 0x24, 625_000);
        let parsed = parse_volt_rail_status_entry(&entry);
        assert_eq!(parsed.cur_uv, 718_750);
        assert_eq!(parsed.rel_limit_uv, 1_068_750);
        assert_eq!(parsed.max_limit_uv, 0xffff_ffff);
        assert_eq!(parsed.vmin_limit_uv, 625_000);

        // Uninitialized `[pRail + 0x3c] == 0` MUST be rejected before VOLT_SET_VOLTAGE.
        assert!(!volt_rail_max_limit_allows(0, 850_000));
        assert!(!volt_rail_max_limit_allows(800_000, 850_000));
        assert!(volt_rail_max_limit_allows(850_000, 850_000));
        assert!(volt_rail_max_limit_allows(0xffff_ffff, 862_500));
        let vb = VoltBounds::from_vbios(650_000, 1_000_000).unwrap();
        assert!(!vb.max_limit_allows(640_000, 650_000));
        assert!(vb.max_limit_allows(1_000_000, 1_050_000));

        // THERM_DEVICE[0] (GPU TSENSE) and THERM_CHANNEL[0..16] prerequisite tables.
        let dev_rpc = build_therm_boardobjgrp_set_rpc(CLASS_THERM_DEVICE);
        assert_eq!(dev_rpc[1], UNIT_THERM);
        assert_eq!(dev_rpc[2], FUNC_BOARDOBJ_GRP_CMD);
        assert_eq!(dev_rpc[0x10], CLASS_THERM_DEVICE);
        assert_eq!(dev_rpc[0x11], 0x00);

        let tc_rpc = build_therm_boardobjgrp_set_rpc(CLASS_THERM_CHANNEL);
        assert_eq!(tc_rpc[1], UNIT_THERM);
        assert_eq!(tc_rpc[0x10], CLASS_THERM_CHANNEL);
        assert_eq!(tc_rpc[0x11], 0x00);

        let mut td_hdr = [0u8; THERM_DEVICE_HDR_BYTES];
        write_therm_device_grp_hdr(&mut td_hdr, 0x01);
        assert_eq!(&td_hdr[0..4], &[0x01, 0xff, CLASS_THERM_DEVICE, 0x00]);
        let mut td_ent = [0u8; THERM_DEVICE_ENTRY_BYTES];
        write_therm_device_gpu_entry(&mut td_ent);
        assert_eq!(td_ent[0x00], THERM_DEVICE_TYPE_GPU);

        let mut tc_hdr = [0u8; THERM_CHANNEL_HDR_BYTES];
        write_therm_channel_grp_hdr(&mut tc_hdr, (1u32 << THERM_CHANNEL_SLOTS) - 1);
        assert_eq!(&tc_hdr[0..4], &[0x02, 0xff, CLASS_THERM_CHANNEL, 0x00]);
        assert_eq!(le::u16(&tc_hdr, 0x04), THERM_CHANNEL_SLOTS as u16);
        assert_eq!(le::u32(&tc_hdr, 0x08), 0x0000_ffff);

        let mut tc_ent = [0u8; THERM_CHANNEL_ENTRY_BYTES];
        write_therm_channel_device_entry(&mut tc_ent, 0, 5);
        assert_eq!(tc_ent[0x00], THERM_CHANNEL_TYPE_DEVICE);
        assert_eq!(le::u16(&tc_ent, 0x06), 0x0100);
        assert_eq!(le::u32(&tc_ent, 0x0c), 0x0000_7f00);
        assert_eq!(tc_ent[0x24], 0x00);
        assert_eq!(tc_ent[0x25], 0x05);

        write_therm_channel_device_entry(&mut tc_ent, 0, 99);
        assert_eq!(tc_ent[0x25], 0x00);
    }
    #[test]
    fn volt_ceiling_reduces_ndiv_and_rejects_undervolted_request() {
        // Explicit NDIV 0 (boot clocks untouched) bypasses the positive-NDIV search.
        assert_eq!(max_ndiv_for_volt_ceiling(0, 950_000), Some(0));
        assert_eq!(max_ndiv_for_volt_ceiling(0, 650_000), Some(0));
        assert_eq!(max_ndiv_for_volt_ceiling(73, 950_000), None);
        assert_eq!(max_ndiv_for_volt_ceiling(74, 950_000), Some(74));
        // 800 mV ceiling cannot authorize NDIV 190 (837.5 mV required).
        assert_eq!(required_volt_uv_for_ndiv(190, 625_000, 800_000), None);
        let capped = max_ndiv_for_volt_ceiling(190, 800_000).expect("800 mV supports reduced NDIV");
        assert!((172..190).contains(&capped));
        assert!(target_volt_uv_for_ndiv(capped) <= 800_000);
        assert!(required_volt_uv_for_ndiv(capped, 625_000, 800_000).is_some());
        // Ceiling below floor (725 mV < 750 mV required at NDIV 74) returns None.
        assert_eq!(max_ndiv_for_volt_ceiling(190, 725_000), None);
        // Inverted [min, max] envelope is rejected instead of widening to 1.05 V.
        assert_eq!(required_volt_uv_for_ndiv(172, 825_000, 800_000), None);
        // Full ceiling preserves NDIV 190 and authorizes 837.5 mV on Tesla V100.
        assert_eq!(max_ndiv_for_volt_ceiling(190, 950_000), Some(190));
        assert_eq!(
            required_volt_uv_for_ndiv(190, 625_000, 950_000),
            Some(837_500)
        );
        // WorkstationStaticNafll enforces +115 mV guardband and hard 188 NDIV ceiling at 1.05 V.
        let ws = VfCurveProfile::WorkstationStaticNafll;
        assert_eq!(
            ws.max_ndiv_for_volt_ceiling_capped(190, 1_050_000, 217),
            Some(188)
        );
        assert_eq!(
            ws.max_ndiv_for_volt_ceiling_capped(188, 1_000_000, 217),
            Some(180)
        );
        assert_eq!(ws.max_ndiv_for_volt_ceiling_capped(180, 900_000, 217), None);
        assert_eq!(
            ws.required_volt_uv_bounded(180, 625_000, 1_050_000),
            Some(1_000_000)
        );
        assert_eq!(
            ws.required_volt_uv_bounded(188, 625_000, 1_050_000),
            Some(1_050_000)
        );
        assert_eq!(ws.required_volt_uv_bounded(189, 625_000, 1_050_000), None);
    }
}
