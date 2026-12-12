//! Fan 2.0 / 3.0 PWM Cooler & Policy Controller (`OBJFAN` / GV100 HAL).
//!
//! Matches NVIDIA `580.178.04` (`nv-kernel.o_binary` and `libnvidia-ml.so.580.178.04`)
//! on Volta GV100 active-fan SKUs (Quadro GV100 `10de:1dba`, TITAN V `10de:1d81`) while
//! keeping passive datacenter SKUs (Tesla V100 `10de:1db1/1db4/1db5/1db6/1db8/1df6`)
//! completely inactive.
//!
//! Hardware register map verified against stock `580.178.04` disassembly (`[A]`):
//! - `NV_PMGR_PWM0/1` (`0x0000_e114` / `0x0000_e118`): PWM source `2` (`PMGR_PWM`), 24-bit `[23:0]`
//! - `NV_PMGR_FAN0/1` (`0x0000_e11c` / `0x0000_e120`): PWM source `1` (`PMGR_FAN`), 24-bit `[23:0]`
//! - `NV_THERM_PWM0/1` (`0x0002_00d8` / `0x0002_00dc`): PWM source `3` (`THERM_PWM`), 13-bit `[12:0]`
//! - `NV_PGC6_SCI_FAN_CFG0/1` (`0x0011_8f10` / `0x0011_8f14`): PWM source `10` (`SCI_FAN`), 13-bit `[12:0]`
//!   (used by Quadro GV100 DCB GPIO pin 16 when `outHwEnum == 0` and `SCI_FAN_CFG0[27] == 1`;
//!   `_nv051586rm` / `_nv051329rm` / `_nv051334rm`)
//! - `PWM1` read bit 31 = `SETTING_NEW_PENDING` (`0` = done); write bit 30 = `SETTING_NEW_TRIGGER`
//!   (for `SCI_FAN`, bit 31 of `SCI_FAN_CFG1` is both pending and trigger)
//! - `NV_THERM_FAN_TACH` (`0x0002_0350`): `[18:0]` 19-bit period @ 1 MHz, `[26:25]` window log2 (0..3)
//! - `NV_THERM_MAXFAN_STATUS` (`0x0002_04b0`): thermal max-fan event status mask

use crate::gpu::bar0_poll::poll_until_checked;
use crate::gpu::pmu_pmgr::{
    build_unit_boardobjgrp_cmd_rpc, write_boardobjgrp_e32_header, RPC_SIZE_BOARDOBJGRP_CMD,
};
use crate::gpu::registers::RegisterIo;
use crate::le::idx::{put_u16, put_u32, u32 as get_u32, zero};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub use crate::gpu::bar0_poll::is_pri_fault_word as is_bad_reg_read;

/// `NV_PMGR_PWM0` / `NV_PMGR_PWM1` (PWM source `2` = `RM_PMU_PMGR_PWM_SOURCE_PMGR_PWM`, 24-bit).
pub const NV_PMGR_PWM0: u32 = 0x0000_e114;
pub const NV_PMGR_PWM1: u32 = 0x0000_e118;

/// `NV_PMGR_FAN0` / `NV_PMGR_FAN1` (PWM source `1` = `RM_PMU_PMGR_PWM_SOURCE_PMGR_FAN`, 24-bit).
pub const NV_PMGR_FAN0: u32 = 0x0000_e11c;
pub const NV_PMGR_FAN1: u32 = 0x0000_e120;

/// `NV_THERM_PWM0` / `NV_THERM_PWM1` (PWM source `3` = `RM_PMU_PMGR_PWM_SOURCE_THERM_PWM`, 13-bit).
pub const NV_THERM_PWM0: u32 = 0x0002_00d8;
pub const NV_THERM_PWM1: u32 = 0x0002_00dc;

/// `NV_PGC6_SCI_FAN_CFG0` / `NV_PGC6_SCI_FAN_CFG1` (PWM source `10` = `RM_PMU_PMGR_PWM_SOURCE_SCI_FAN`,
/// 13-bit `[12:0]`, `_nv051329rm` / `_nv051334rm` / `_nv051586rm`).
pub const NV_PGC6_SCI_FAN_CFG0: u32 = 0x0011_8f10;
pub const NV_PGC6_SCI_FAN_CFG1: u32 = 0x0011_8f14;
/// `NV_PGC6_SCI_FAN_CFG0` bit 27 (`ENABLE`, checked by `_nv051586rm` on GPIO pin 16).
pub const SCI_FAN_CFG0_ENABLE: u32 = 1 << 27;
/// `NV_PGC6_SCI_FAN_CFG1` bit 31 (`UPDATE_TRIGGER` / pending, `_nv051329rm` / `_nv051334rm`).
pub const SCI_FAN_CFG1_UPDATE_TRIGGER: u32 = 1 << 31;
/// Physical GPIO pin wired to `SCI_FAN` on Volta/GV100 (`_nv051586rm` `cmp $0x10`).
pub const SCI_FAN_GPIO_PIN: u8 = 16;

/// `NV_THERM_FAN_TACH` (Pascal/Volta tachometer register, `_nv059078rm`).
pub const NV_THERM_FAN_TACH: u32 = 0x0002_0350;
/// 19-bit tachometer pulse period field `[18:0]`.
pub const NV_THERM_FAN_TACH_PERIOD_MASK: u32 = 0x0007_ffff;
/// 2-bit tachometer averaging window shift `[26:25]` (0->1, 1->2, 2->4, 3->8 periods).
pub const NV_THERM_FAN_TACH_WINDOW_SHIFT: u32 = 25;
pub const NV_THERM_FAN_TACH_WINDOW_MASK: u32 = 0x3;
/// Tachometer base counter clock on Pascal/Volta (`0x000f_4240` = 1 MHz, `_nv059078rm`).
pub const NV_THERM_FAN_TACH_CLOCK_HZ: u64 = 1_000_000;

/// `NV_THERM_MAXFAN_STATUS` (`0x0002_04b0`, `_nv059084rm`).
pub const NV_THERM_MAXFAN_STATUS: u32 = 0x0002_04b0;

/// `NV_GPIO_OUTPUT_CNTL(pin)` base (`0x0000_d610 + 4 * pin`; `[7:0]` = `SEL` / `outHwEnum`).
pub const NV_GPIO_OUTPUT_CNTL_BASE: u32 = 0x0000_d610;

/// Write bit 30 (`SETTING_NEW_TRIGGER`) to latch new PWM duty on `THERM_PWM` / `PMGR_*`.
pub const PWM1_SETTING_NEW_TRIGGER: u32 = 1 << 30;
/// Read bit 31 (`SETTING_NEW_PENDING`: `0` = done, `1` = update pending).
pub const PWM1_SETTING_NEW_PENDING: u32 = 1 << 31;

/// 13-bit period/duty mask for `NV_THERM_PWM0/1`.
pub const THERM_PWM_VALUE_MASK: u32 = 0x0000_1fff;
/// 24-bit period/duty mask for `NV_PMGR_FAN0/1` and `NV_PMGR_PWM0/1`.
pub const PMGR_PWM_VALUE_MASK: u32 = 0x00ff_ffff;

/// UFXP16.16 representation of `1.0` (100% fan duty).
pub const FXP16_16_ONE: u32 = 0x0001_0000;
/// UFXP4.12 representation of `1.0` (identity PWM scaling slope).
pub const FXP4_12_ONE: u16 = 0x1000;

/// `NV2080_CTRL_FAN_COOLER_TYPE_ACTIVE_PWM`.
pub const COOLER_TYPE_ACTIVE_PWM: u8 = 1;
/// `NV2080_CTRL_FAN_COOLER_TYPE_ACTIVE_PWM_TACH_CORR`.
pub const COOLER_TYPE_ACTIVE_PWM_TACH_CORR: u8 = 2;

/// `NV2080_CTRL_FAN_COOLER_ACTIVE_CONTROL_UNIT_PWM` / `_RPM`.
pub const CONTROL_UNIT_PWM: u8 = 1;
pub const CONTROL_UNIT_RPM: u8 = 2;

/// `NV2080_CTRL_FAN_POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM`.
pub const POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM: u8 = 1;

/// Maximum cooler and policy slots tracked per GPU (single-blower GV100 / dual-fan boards).
pub const MAX_FAN_SLOTS: usize = 2;
/// Fixed length of `coolerIdx[4]` in `NV2080_CTRL_FAN_COOLER_INFO_PARAMS` and VBIOS header.
pub const COOLER_IDX_SLOTS: usize = 4;

/// Exact RM control parameter struct sizes (580.178.04 and R620 where resized).
pub const SIZE_580_COOLER_INFO: usize = 528;
pub const SIZE_620_COOLER_INFO: usize = 1_432;
pub const SIZE_580_COOLER_STATUS: usize = 776;
pub const SIZE_620_COOLER_STATUS: usize = 844;
pub const SIZE_580_COOLER_CONTROL: usize = 912;
pub const SIZE_580_POLICY_INFO: usize = 336;
pub const SIZE_580_POLICY_STATUS: usize = 584;
pub const SIZE_580_POLICY_CONTROL: usize = 1_488;

/// `RM_PMU_UNIT_FAN` (`0x12`, GV100 PMU `TASK_THERM` `0x07d24 -> 0x07692` `[A]`).
pub const PMU_UNIT_FAN: u8 = 0x12;
/// `RM_PMU_RPC_ID_FAN_LOAD` (`func = 0x01`, `_nv013281rm` / PMU `0x075dc -> 0x06811` `[A]`).
pub const PMU_FUNC_FAN_LOAD: u8 = 0x01;
/// Size of `RM_PMU_RPC_STRUCT_FAN_LOAD` (`0x14` bytes, `scratch = 0`).
pub const PMU_RPC_SIZE_FAN_LOAD: usize = 0x14;
/// `RM_PMU_BOARDOBJGRP_CLASS_ID_FAN_COOLER` (`0x16`) and `_FAN_POLICY` (`0x17`).
pub const PMU_CLASS_FAN_COOLER: u8 = 0x16;
pub const PMU_CLASS_FAN_POLICY: u8 = 0x17;
/// GV100 super-surface regions for `FAN_COOLER` (`_nv027043rm`) and `FAN_POLICY` (`_nv027079rm`)
/// `CMD_SET` (`580.178.04` `[D]`, verified in `reports/gv100-pmu-fan-curve-rea/`).
pub const SS_OFF_FAN_COOLER_SET: u32 = 0x0001_0650;
pub const SS_SIZE_FAN_COOLER_SET: u32 = 0x0000_0a10;
pub const PMU_FAN_COOLER_HDR_BYTES: usize = 0x10;
pub const PMU_FAN_COOLER_ENTRY_BYTES: usize = 0x50;
pub const SS_OFF_FAN_POLICY_SET: u32 = 0x0001_1060;
pub const SS_SIZE_FAN_POLICY_SET: u32 = 0x0000_0e10;
pub const PMU_FAN_POLICY_HDR_BYTES: usize = 0x10;
pub const PMU_FAN_POLICY_ENTRY_BYTES: usize = 0x70;

/// Poll budget for `PWM1[31]` (`SETTING_NEW_PENDING`): 50 × 100 µs = 5 ms (> 5 cycles at 1 kHz).
const PWM_PENDING_POLL_LIMIT: u32 = 50;
const PWM_PENDING_POLL_DELAY_US: u32 = 100;

/// Hardware fan PWM generator block (`_nv051586rm` GPIO `outHwEnum` -> PWM source).
///
/// VID PWM sources (`0x5d`/`0x57`) are intentionally excluded so fan control can
/// never touch voltage regulator PWM registers (`0x20340..0x2034c`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PwmSource {
    /// `RM_PMU_PMGR_PWM_SOURCE_PMGR_FAN` (`outHwEnum = 0x59`, `0xe11c`/`0xe120`).
    PmgrFan = 1,
    /// `RM_PMU_PMGR_PWM_SOURCE_PMGR_PWM` (`outHwEnum = 0x5c`, `0xe114`/`0xe118`).
    PmgrPwm = 2,
    /// `RM_PMU_PMGR_PWM_SOURCE_THERM_PWM` (`outHwEnum = 0x5e`, `0x200d8`/`0x200dc`).
    ThermPwm = 3,
    /// `RM_PMU_PMGR_PWM_SOURCE_SCI_FAN` (`pin 16, outHwEnum = 0x00, SCI_FAN_CFG0[27] = 1`,
    /// `0x118f10`/`0x118f14`, `_nv051586rm`).
    SciFan = 10,
}

impl PwmSource {
    /// Maps a DCB/GPIO `outHwEnum` (`NV_GPIO_OUTPUT_CNTL_SEL`) to a fan PWM source (`_nv051586rm`).
    pub const fn from_out_hw_enum(out_hw_enum: u8) -> Option<Self> {
        match out_hw_enum {
            0x59 => Some(Self::PmgrFan),
            0x5c => Some(Self::PmgrPwm),
            0x5e => Some(Self::ThermPwm),
            _ => None,
        }
    }

    pub const fn pwm0_reg(self) -> u32 {
        match self {
            Self::PmgrFan => NV_PMGR_FAN0,
            Self::PmgrPwm => NV_PMGR_PWM0,
            Self::ThermPwm => NV_THERM_PWM0,
            Self::SciFan => NV_PGC6_SCI_FAN_CFG0,
        }
    }

    pub const fn pwm1_reg(self) -> u32 {
        match self {
            Self::PmgrFan => NV_PMGR_FAN1,
            Self::PmgrPwm => NV_PMGR_PWM1,
            Self::ThermPwm => NV_THERM_PWM1,
            Self::SciFan => NV_PGC6_SCI_FAN_CFG1,
        }
    }

    pub const fn value_mask(self) -> u32 {
        match self {
            Self::PmgrFan | Self::PmgrPwm => PMGR_PWM_VALUE_MASK,
            Self::ThermPwm | Self::SciFan => THERM_PWM_VALUE_MASK,
        }
    }

    /// PWM source input clock in Hz (`_nv051343rm` / `_nv051644rm` / `_nv051645rm` `[D]`):
    /// `SCI_FAN` runs on 27 MHz XTAL; `THERM_PWM` / `PMGR_*` run on 108 MHz.
    pub const fn pmu_pwm_clk_hz(self) -> u32 {
        match self {
            Self::SciFan => 27_000_000,
            Self::ThermPwm | Self::PmgrFan | Self::PmgrPwm => 108_000_000,
        }
    }

    /// True when stock `580.178.04` `_nv027031rm` (`0x4653b1: mov $0x3c08,%edx; bt %rax,%rdx` `[D]`)
    /// permits `maxFan` override on this PWM source (`THERM_PWM (3)` or `SCI_FAN_0..3 (10..13)`).
    pub const fn supports_max_fan(self) -> bool {
        matches!(self, Self::ThermPwm | Self::SciFan)
    }

    /// Computes PMU `rawPeriod = clk_hz / freq_hz` validated against hardware width (`value_mask`).
    pub const fn pmu_raw_period(self, freq_hz: u32) -> Option<u32> {
        if freq_hz == 0 {
            return None;
        }
        let raw = self.pmu_pwm_clk_hz() / freq_hz;
        if raw == 0 || raw > self.value_mask() {
            None
        } else {
            Some(raw)
        }
    }
}

/// Converts a millisecond hold duration into PMU `(ns >> 10)` units (`maxFanMinHoldTimens`,
/// `fanStopPowerMinHoldTimens`).
#[inline]
pub const fn ms_to_pmu_hold_ns_shr10(ms: u16) -> u32 {
    ((ms as u64 * 1_000_000) >> 10) as u32
}

/// Converts a percentage (`0..=100`) to rounded UFXP16.16 (`0..=0x1_0000`).
#[inline]
pub const fn pct_to_fxp16_16(pct: u8) -> u32 {
    let clamped = if pct > 100 { 100 } else { pct };
    let v = (clamped as u32 * FXP16_16_ONE + 50) / 100;
    if v > FXP16_16_ONE {
        FXP16_16_ONE
    } else {
        v
    }
}

/// Computes rounded UFXP16.16 `(num << 16) / denom`, matching stock `_nv013269rm` (`0x466238..0x46629d`).
#[inline]
pub const fn rpm_ratio_fxp16_16(num: u32, denom: u32) -> u32 {
    if denom == 0 {
        return 0;
    }
    let scaled = (num as u64) << 16;
    let d = denom as u64;
    let q = scaled / d;
    let rem = scaled % d;
    let rounded = q + if rem > (d >> 1) { 1 } else { 0 };
    if rounded > u32::MAX as u64 {
        u32::MAX
    } else {
        rounded as u32
    }
}

/// Converts UFXP16.16 (`0..=0x1_0000`) to Linux `hwmon` `pwm1` scale (`0..=255`).
#[inline]
pub const fn fxp16_16_to_pwm255(fxp: u32) -> u32 {
    let clamped = if fxp > FXP16_16_ONE {
        FXP16_16_ONE
    } else {
        fxp
    };
    (((clamped as u64 * 255) + 0x8000) >> 16) as u32
}

/// Linux `hwmon` `pwm1_enable` encoding: `0` = unconfirmed/invalidate (`-ENODATA`),
/// `1` = manual override, `2` = automatic control.
#[inline]
pub const fn hwmon_pwm_enable(manual: bool, unconfirmed: bool) -> u32 {
    if unconfirmed {
        0
    } else if manual {
        1
    } else {
        2
    }
}

/// Formats primary cooler telemetry into `(rpm, pwm_0_255, pwm_enable, rpm_valid, pwm_valid)`
/// for Linux `/sys/class/hwmon`, emitting `pwm_enable = 0` (`-ENODATA`) whenever `unconfirmed`
/// indicates hardware mode may diverge from software state.
#[inline]
pub const fn hwmon_snapshot_from_mode(
    rpm: u32,
    level_current: u32,
    manual: bool,
    unconfirmed: bool,
    tach_supported: bool,
    rpm_valid: bool,
    pwm_valid: bool,
) -> (u32, u32, u32, bool, bool) {
    (
        rpm,
        fxp16_16_to_pwm255(level_current),
        hwmon_pwm_enable(manual, unconfirmed),
        tach_supported && rpm_valid,
        pwm_valid,
    )
}

/// Formats primary cooler telemetry into `(rpm, pwm_0_255, pwm_enable, rpm_valid, pwm_valid)`
/// for Linux `/sys/class/hwmon` (`pwm_enable`: `1` = manual, `2` = automatic).
#[inline]
pub const fn hwmon_snapshot_from(
    rpm: u32,
    level_current: u32,
    manual: bool,
    tach_supported: bool,
    rpm_valid: bool,
    pwm_valid: bool,
) -> (u32, u32, u32, bool, bool) {
    hwmon_snapshot_from_mode(
        rpm,
        level_current,
        manual,
        false,
        tach_supported,
        rpm_valid,
        pwm_valid,
    )
}

/// Computes UFXP16.16 duty (`0..=0x1_0000`) from raw `(period, hi)` ticks and polarity.
pub const fn duty_fxp16_16_from_raw(period: u32, hi: u32, inverted: bool) -> Option<u32> {
    if period == 0 {
        return None;
    }
    let hi_clamped = if hi > period { period } else { hi };
    let hi_eff = if inverted {
        period - hi_clamped
    } else {
        hi_clamped
    };
    let num = ((hi_eff as u64) << 16) + (period as u64) / 2;
    let q = (num / (period as u64)) as u32;
    Some(if q > FXP16_16_ONE { FXP16_16_ONE } else { q })
}

/// Decodes Pascal/Volta `NV_THERM_FAN_TACH` (`0x0002_0350`) into rounded RPM (`_nv059078rm`).
///
/// Returns `None` on a lost-GPU read (`0xffffffff`/`0xbad_____`), `Some(0)` when stalled,
/// overflowed (`0x7_ffff`), or `tach_rate == 0`, otherwise rounded integer RPM.
pub const fn decode_tach_rpm(raw: u32, tach_rate: u8) -> Option<u32> {
    if is_bad_reg_read(raw) {
        return None;
    }
    let period_ticks = raw & NV_THERM_FAN_TACH_PERIOD_MASK;
    if period_ticks == 0 || period_ticks == NV_THERM_FAN_TACH_PERIOD_MASK || tach_rate == 0 {
        return Some(0);
    }
    let window_len = (raw >> NV_THERM_FAN_TACH_WINDOW_SHIFT) & NV_THERM_FAN_TACH_WINDOW_MASK;
    let numerator = NV_THERM_FAN_TACH_CLOCK_HZ << window_len;
    let denom = (period_ticks as u64) * (tach_rate as u64);
    Some(((60u64 * numerator + denom / 2) / denom) as u32)
}

/// Raw PWM register snapshot from BAR0 (`PWM0` period, `PWM1` hi ticks, and bit 31 pending flag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PwmRawSample {
    pub period: u32,
    pub hi: u32,
    /// True when bit 31 (`SCI_FAN_CFG1_UPDATE_TRIGGER` / `PWM1_SETTING_NEW_PENDING`) is set,
    /// indicating the shadow register holds an unlatched duty not yet active on the PWM output.
    pub update_pending: bool,
}

/// Reads raw `(period, hi, update_pending)` ticks for `source` from BAR0.
pub fn read_pwm_raw(io: &mut impl RegisterIo, source: PwmSource) -> Result<PwmRawSample, NvStatus> {
    let raw0 = io.read32(source.pwm0_reg())?;
    let raw1 = io.read32(source.pwm1_reg())?;
    if is_bad_reg_read(raw0) || is_bad_reg_read(raw1) {
        return Err(NvStatus(0x0f)); // NV_ERR_GPU_IS_LOST
    }
    let mask = source.value_mask();
    Ok(PwmRawSample {
        period: raw0 & mask,
        hi: raw1 & mask,
        update_pending: (raw1 & PWM1_SETTING_NEW_PENDING) != 0,
    })
}

/// Reads live PWM duty in UFXP16.16 (`0..=0x1_0000`) alongside bit 31 `update_pending`.
pub fn read_pwm_duty_with_pending(
    io: &mut impl RegisterIo,
    source: PwmSource,
    inverted: bool,
) -> Result<Option<(u32, bool)>, NvStatus> {
    let raw = read_pwm_raw(io, source)?;
    Ok(duty_fxp16_16_from_raw(raw.period, raw.hi, inverted).map(|duty| (duty, raw.update_pending)))
}

/// Reads live PWM duty in UFXP16.16 (`0..=0x1_0000`) for `source`, respecting `inverted`.
pub fn read_pwm_duty_fxp16_16(
    io: &mut impl RegisterIo,
    source: PwmSource,
    inverted: bool,
) -> Result<Option<u32>, NvStatus> {
    Ok(read_pwm_duty_with_pending(io, source, inverted)?.map(|(duty, _)| duty))
}

/// Reads live latched PWM duty in UFXP16.16 (`0..=0x1_0000`) for restore-baseline capture,
/// returning `Ok(None)` when `period == 0` or bit 31 (`UPDATE_TRIGGER`/`SETTING_NEW_PENDING`)
/// indicates an unlatched shadow write is still pending.
pub fn read_latched_pwm_duty_fxp16_16(
    io: &mut impl RegisterIo,
    source: PwmSource,
    inverted: bool,
) -> Result<Option<u32>, NvStatus> {
    Ok(read_pwm_duty_with_pending(io, source, inverted)?
        .and_then(|(duty, pending)| (!pending).then_some(duty)))
}

/// Error returned by [`write_pwm_duty_fxp16_16_checked`], distinguishing pre-write refusals
/// from post-trigger failures where hardware PWM state may have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PwmWriteError {
    pub status: NvStatus,
    pub hw_may_have_changed: bool,
}

impl PwmWriteError {
    #[inline]
    const fn pre_write(status: NvStatus) -> Self {
        Self {
            status,
            hw_may_have_changed: false,
        }
    }

    #[inline]
    const fn post_write(status: NvStatus) -> Self {
        Self {
            status,
            hw_may_have_changed: true,
        }
    }
}

/// Programs hardware PWM duty in UFXP16.16 clamped to `[min_fxp, max_fxp]` and triggers latch
/// with bit 30 (`PWM1_SETTING_NEW_TRIGGER`) after confirming bit 31 (`PENDING`) is clear.
///
/// Matches stock `580.178.04` `_nv059261rm`/`_nv051639rm`:
/// - refuses to write if `PWM0_PERIOD == 0` so VBIOS-programmed PWM frequency is never clobbered;
/// - polls `PWM1[31]` before and after writing `PWM1 | SETTING_NEW_TRIGGER` with bounded µs delays;
/// - short-circuits unchanged non-SCI writes when `(raw1 & mask) == hi`;
/// - writes `PWM0` (preserving upper bits/period) before writing `PWM1 | SETTING_NEW_TRIGGER`.
pub fn write_pwm_duty_fxp16_16(
    io: &mut impl RegisterIo,
    source: PwmSource,
    duty_fxp: u32,
    min_fxp: u32,
    max_fxp: u32,
    inverted: bool,
    delay_us: impl FnMut(u32),
) -> Result<u32, NvStatus> {
    write_pwm_duty_fxp16_16_checked(io, source, duty_fxp, min_fxp, max_fxp, inverted, delay_us)
        .map_err(|e| e.status)
}

/// Polls `reg` up to `max_iters` times until bit 31 (`SETTING_NEW_PENDING` /
/// `SCI_FAN_CFG1_UPDATE_TRIGGER`) clears, failing fast on PRI faults.
fn poll_pwm1_pending_clear(
    io: &mut impl RegisterIo,
    reg: u32,
    max_iters: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<u32, NvStatus> {
    poll_until_checked(
        max_iters,
        PWM_PENDING_POLL_DELAY_US,
        || {
            let v = io.read32(reg)?;
            if is_bad_reg_read(v) {
                Err(NvStatus(0x0f))
            } else {
                Ok(v)
            }
        },
        |v| (v & PWM1_SETTING_NEW_PENDING) == 0,
        delay_us,
    )
}

/// Waits for `NV_PGC6_SCI_FAN_CFG1` bit 31 (`UPDATE_TRIGGER` / pending) to clear after a
/// matching duty readback, verifying the masked duty still equals `hi` once latched.
fn wait_sci_fan_latched(
    io: &mut impl RegisterIo,
    readback: u32,
    mask: u32,
    hi: u32,
    delay_us: &mut impl FnMut(u32),
) -> Result<(), PwmWriteError> {
    if (readback & SCI_FAN_CFG1_UPDATE_TRIGGER) != 0 {
        delay_us(PWM_PENDING_POLL_DELAY_US);
        let latched = poll_pwm1_pending_clear(
            io,
            NV_PGC6_SCI_FAN_CFG1,
            PWM_PENDING_POLL_LIMIT - 1,
            delay_us,
        )
        .map_err(PwmWriteError::post_write)?;
        if (latched & mask) != (hi & mask) {
            return Err(PwmWriteError::post_write(status::INSUFFICIENT_PERMISSIONS));
        }
    }
    Ok(())
}

/// Like [`write_pwm_duty_fxp16_16`], returning [`PwmWriteError`] so callers can distinguish
/// pre-write failures from post-trigger failures that require rollback/recovery tracking.
pub fn write_pwm_duty_fxp16_16_checked(
    io: &mut impl RegisterIo,
    source: PwmSource,
    duty_fxp: u32,
    min_fxp: u32,
    max_fxp: u32,
    inverted: bool,
    mut delay_us: impl FnMut(u32),
) -> Result<u32, PwmWriteError> {
    let hi_bound = max_fxp.min(FXP16_16_ONE);
    let lo_bound = min_fxp.min(hi_bound);
    let clamped = duty_fxp.clamp(lo_bound, hi_bound);

    let raw0 = io
        .read32(source.pwm0_reg())
        .map_err(PwmWriteError::pre_write)?;
    if is_bad_reg_read(raw0) {
        return Err(PwmWriteError::pre_write(NvStatus(0x0f)));
    }
    let mask = source.value_mask();
    let period = raw0 & mask;
    if period == 0 {
        return Err(PwmWriteError::pre_write(status::INVALID_STATE));
    }

    let eff_duty = if inverted {
        FXP16_16_ONE.saturating_sub(clamped)
    } else {
        clamped
    };
    let hi =
        (((u64::from(period) * u64::from(eff_duty)) + 0x8000) >> 16).min(u64::from(period)) as u32;

    if source == PwmSource::SciFan {
        // Exact `_nv051334rm` (`0x933450..0x933560`) SCI_FAN sequence: if bit 31 (`UPDATE_TRIGGER`)
        // is already set on `SCI_FAN_CFG1`, clear bit 31 first, then write `SCI_FAN_CFG0` and
        // `SCI_FAN_CFG1 | UPDATE_TRIGGER`.
        let raw1 = io
            .read32(NV_PGC6_SCI_FAN_CFG1)
            .map_err(PwmWriteError::pre_write)?;
        if is_bad_reg_read(raw1) {
            return Err(PwmWriteError::pre_write(NvStatus(0x0f)));
        }
        if (raw1 & mask) == hi {
            // Do not short-circuit without verifying CPU write access: on priv-locked Volta SKUs
            // (e.g. Quadro GV100 where `SCI_FAN_CFG1` is Level-2 PMU-owned), returning `Ok` when
            // requested duty happens to match current duty would enter bogus `MANUAL` mode.
            // Probe a shadowed `HI` write with bit 31 (`UPDATE_TRIGGER`) clear so the live PWM
            // output (`SCI_FAN_ACT1`) never glitches, then restore and verify `raw1` on every exit.
            let probe_hi = if hi < period { hi + 1 } else { hi - 1 };
            let probe_val = (raw1 & !mask & !SCI_FAN_CFG1_UPDATE_TRIGGER) | (probe_hi & mask);
            io.write32(NV_PGC6_SCI_FAN_CFG1, probe_val)
                .map_err(PwmWriteError::pre_write)?;
            let probe_res = match io.read32(NV_PGC6_SCI_FAN_CFG1) {
                Ok(rb) if is_bad_reg_read(rb) => Err(NvStatus(0x0f)),
                Ok(rb) if (rb & mask) != (probe_hi & mask) => Err(status::INSUFFICIENT_PERMISSIONS),
                Ok(_) => Ok(clamped),
                Err(st) => Err(st),
            };
            // Always restore `raw1` and verify readback after the probe write so neither a read
            // failure nor a dropped restore leaves the probe value in the shadow register.
            let restore_rb = io
                .write32(NV_PGC6_SCI_FAN_CFG1, raw1)
                .ok()
                .and_then(|()| io.read32(NV_PGC6_SCI_FAN_CFG1).ok())
                .filter(|&rb| !is_bad_reg_read(rb) && (rb & mask) == (raw1 & mask));
            let Some(restore_rb) = restore_rb else {
                return Err(PwmWriteError::post_write(
                    probe_res.err().unwrap_or(NvStatus(0x0f)),
                ));
            };
            let applied = probe_res.map_err(PwmWriteError::pre_write)?;
            wait_sci_fan_latched(io, restore_rb, mask, hi, &mut delay_us)?;
            return Ok(applied);
        }
        let mut cleared_trigger = false;
        if (raw1 & SCI_FAN_CFG1_UPDATE_TRIGGER) != 0 {
            io.write32(NV_PGC6_SCI_FAN_CFG1, raw1 & !SCI_FAN_CFG1_UPDATE_TRIGGER)
                .map_err(PwmWriteError::pre_write)?;
            cleared_trigger = true;
        }
        if let Err(st) = io.write32(NV_PGC6_SCI_FAN_CFG0, raw0) {
            let unchanged =
                !cleared_trigger || matches!(io.read32(NV_PGC6_SCI_FAN_CFG1), Ok(rb) if rb == raw1);
            return Err(if unchanged {
                PwmWriteError::pre_write(st)
            } else {
                PwmWriteError::post_write(st)
            });
        }
        let new_cfg1 = (raw1 & !mask) | (hi & mask) | SCI_FAN_CFG1_UPDATE_TRIGGER;
        io.write32(NV_PGC6_SCI_FAN_CFG1, new_cfg1)
            .map_err(PwmWriteError::post_write)?;
        // Verify hardware accepted the new duty; on priv-locked Volta SKUs (e.g. Quadro GV100
        // where `NV_PGC6_SCI_FAN_CFG1` is Level-2 PMU-owned) CPU BAR0 writes are silently
        // dropped — fail closed before spinning on bit 31, and only report `pre_write` when the
        // entire register (including bit 31) remained unchanged.
        let readback = io
            .read32(NV_PGC6_SCI_FAN_CFG1)
            .map_err(PwmWriteError::post_write)?;
        if is_bad_reg_read(readback) {
            return Err(PwmWriteError::post_write(NvStatus(0x0f)));
        }
        if (readback & mask) != (hi & mask) {
            if readback == raw1 {
                return Err(PwmWriteError::pre_write(status::INSUFFICIENT_PERMISSIONS));
            }
            return Err(PwmWriteError::post_write(status::INSUFFICIENT_PERMISSIONS));
        }
        // Wait for bit 31 (`UPDATE_TRIGGER` / pending) to clear using the same bounded poll
        // budget as the non-SCI path before reporting the override as latched.
        wait_sci_fan_latched(io, readback, mask, hi, &mut delay_us)?;
        return Ok(clamped);
    }

    let raw1 =
        poll_pwm1_pending_clear(io, source.pwm1_reg(), PWM_PENDING_POLL_LIMIT, &mut delay_us)
            .map_err(PwmWriteError::pre_write)?;

    if (raw1 & mask) == hi {
        return Ok(clamped);
    }
    io.write32(source.pwm0_reg(), raw0)
        .map_err(PwmWriteError::pre_write)?;
    let new_pwm1 =
        (raw1 & !mask & !PWM1_SETTING_NEW_PENDING) | (hi & mask) | PWM1_SETTING_NEW_TRIGGER;
    io.write32(source.pwm1_reg(), new_pwm1)
        .map_err(PwmWriteError::post_write)?;
    // Wait for `PWM1_SETTING_NEW_PENDING` (bit 31) to clear and confirm the masked duty latched.
    let readback =
        poll_pwm1_pending_clear(io, source.pwm1_reg(), PWM_PENDING_POLL_LIMIT, &mut delay_us)
            .map_err(PwmWriteError::post_write)?;
    if (readback & mask) != (hi & mask) {
        return Err(PwmWriteError::post_write(status::INSUFFICIENT_PERMISSIONS));
    }
    Ok(clamped)
}

/// Reads current fan tachometer RPM from `NV_THERM_FAN_TACH` (`0x0002_0350`).
pub fn read_tach_rpm(io: &mut impl RegisterIo, tach_rate: u8) -> Result<u32, NvStatus> {
    let raw = io.read32(NV_THERM_FAN_TACH)?;
    decode_tach_rpm(raw, tach_rate).ok_or(NvStatus(0x0f))
}

/// Parsed VBIOS Fan Cooler Table 1.0 entry (BIT `'P'` slot `0x58`, `_nv013029rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosCoolerEntry {
    pub active: bool,
    pub cooler_type: u8,
    pub flags: u8,
    pub pwm_min_pct: u8,
    pub pwm_max_pct: u8,
    pub tach_supported: bool,
    pub tach_gpio_pin: u8,
    pub tach_rate: u8,
    pub scaling: u16,
    pub offset: u16,
    pub gpio_pin: u8,
    /// True when the DCB GPIO entry matches `_nv051586rm`'s `SCI_FAN` precondition
    /// (`pin == 16 && off_enable != 0 && on_enable != 0`).
    pub gpio_sci_fan_eligible: bool,
    pub pwm_source: PwmSource,
    pub pwm_source_resolved: bool,
    pub pwm_inverted: bool,
    pub freq_hz: u32,
    pub rpm_min: u16,
    pub rpm_max: u16,
    /// `SFXP16.16` low-16 proportional gain (`param4[15:0]`, `_nv013029rm` `0x2b4261` -> PMU `+0x38`).
    pub prop_gain: u16,
    pub max_fan_min_hold_time_ms: u16,
    /// Unsigned percentage (`0..=100`) unpacked from VBIOS `param5[7:0]` for type 2 coolers (`_nv013029rm`).
    pub pwm_floor_offset_pct: u8,
    pub max_fan_pwm_pct: u8,
}

impl VbiosCoolerEntry {
    pub const EMPTY: Self = Self {
        active: false,
        cooler_type: 0,
        flags: 0,
        pwm_min_pct: 0,
        pwm_max_pct: 100,
        tach_supported: false,
        tach_gpio_pin: 0xff,
        tach_rate: 0,
        scaling: FXP4_12_ONE,
        offset: 0,
        gpio_pin: 0xff,
        gpio_sci_fan_eligible: false,
        pwm_source: PwmSource::ThermPwm,
        pwm_source_resolved: false,
        pwm_inverted: false,
        freq_hz: 0,
        rpm_min: 0,
        rpm_max: 0,
        prop_gain: 0,
        max_fan_min_hold_time_ms: 0,
        pwm_floor_offset_pct: 0,
        max_fan_pwm_pct: 100,
    };
}

/// Control payload for `POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM` (`0x2080_8534`/`c535`,
/// verified against `_nv013030rm`, `_nv027097rm`, and `_nv027099rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyControlParams {
    pub iir_gain_min: u32,
    pub iir_gain_max: u32,
    pub iir_gain_short_term: u32,
    pub iir_filter_power: u8,
    pub iir_long_term_sampling_ratio: u8,
    pub iir_filter_lower_hysteresis: u32,
    pub iir_filter_upper_hysteresis: u32,
    pub curve_tj: [u32; 3],
    pub curve_pwm: [u32; 3],
    pub curve_rpm: [u32; 3],
    pub fan_stop_enable: bool,
    pub fan_stop_lower_limit: u32,
    pub fan_stop_upper_limit: u32,
    pub fan_stop_lower_hysteresis: u32,
    pub fan_stop_upper_hysteresis: u32,
    pub fan_stop_iir_gain_power: u32,
}

impl PolicyControlParams {
    pub const EMPTY: Self = Self {
        iir_gain_min: 0,
        iir_gain_max: 0,
        iir_gain_short_term: 0,
        iir_filter_power: 0,
        iir_long_term_sampling_ratio: 0,
        iir_filter_lower_hysteresis: 0,
        iir_filter_upper_hysteresis: 0,
        curve_tj: [0; 3],
        curve_pwm: [0; 3],
        curve_rpm: [0; 3],
        fan_stop_enable: false,
        fan_stop_lower_limit: 0,
        fan_stop_upper_limit: 0,
        fan_stop_lower_hysteresis: 0,
        fan_stop_upper_hysteresis: 0,
        fan_stop_iir_gain_power: 0,
    };

    /// Kernel-object constraint (`AGENTS.md` §4): field-by-field reset avoids emitting a
    /// `memcpy`/`memset` libcall or large stack temporary from `*self = Self::EMPTY`.
    pub fn reset_in_place(&mut self) {
        self.iir_gain_min = 0;
        self.iir_gain_max = 0;
        self.iir_gain_short_term = 0;
        self.iir_filter_power = 0;
        self.iir_long_term_sampling_ratio = 0;
        self.iir_filter_lower_hysteresis = 0;
        self.iir_filter_upper_hysteresis = 0;
        let mut k = 0;
        while k < 3 {
            self.curve_tj[k] = 0;
            self.curve_pwm[k] = 0;
            self.curve_rpm[k] = 0;
            k += 1;
        }
        self.fan_stop_enable = false;
        self.fan_stop_lower_limit = 0;
        self.fan_stop_upper_limit = 0;
        self.fan_stop_lower_hysteresis = 0;
        self.fan_stop_upper_hysteresis = 0;
        self.fan_stop_iir_gain_power = 0;
    }

    /// Kernel-object constraint (`AGENTS.md` §4): field-by-field copy avoids emitting a
    /// `memcpy` libcall when transferring control state across `VbiosPolicyEntry`/`PolicyState`.
    pub fn copy_from_in_place(&mut self, src: &Self) {
        self.iir_gain_min = src.iir_gain_min;
        self.iir_gain_max = src.iir_gain_max;
        self.iir_gain_short_term = src.iir_gain_short_term;
        self.iir_filter_power = src.iir_filter_power;
        self.iir_long_term_sampling_ratio = src.iir_long_term_sampling_ratio;
        self.iir_filter_lower_hysteresis = src.iir_filter_lower_hysteresis;
        self.iir_filter_upper_hysteresis = src.iir_filter_upper_hysteresis;
        let mut k = 0;
        while k < 3 {
            self.curve_tj[k] = src.curve_tj[k];
            self.curve_pwm[k] = src.curve_pwm[k];
            self.curve_rpm[k] = src.curve_rpm[k];
            k += 1;
        }
        self.fan_stop_enable = src.fan_stop_enable;
        self.fan_stop_lower_limit = src.fan_stop_lower_limit;
        self.fan_stop_upper_limit = src.fan_stop_upper_limit;
        self.fan_stop_lower_hysteresis = src.fan_stop_lower_hysteresis;
        self.fan_stop_upper_hysteresis = src.fan_stop_upper_hysteresis;
        self.fan_stop_iir_gain_power = src.fan_stop_iir_gain_power;
    }
}

/// Parsed VBIOS Fan Policy Table 1.0 entry (BIT `'P'` slot `0x5c`, `_nv013030rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosPolicyEntry {
    pub active: bool,
    pub policy_type: u8,
    pub cooler_idx: u8,
    pub sampling_period_ms: u16,
    pub use_pwm: bool,
    pub fan_stop_supported: bool,
    /// `d10[31:16]` (`_nv013030rm` / `_nv027100rm` -> `0x2080_8532` `+0x0c`, PMU `+0x5c`).
    pub fan_stop_power_min_hold_time_ms: u16,
    /// `d11[7:0]` (`0xff` = `NV2080_CTRL_PMGR_PWR_CHANNEL_INDEX_INVALID` -> `0x2080_8532` `+0x0e`, PMU `+0x60`).
    pub fan_stop_pwr_topology_idx: u8,
    /// Thermal channel index (`0xff` = `NV2080_CTRL_THERMAL_THERM_CHANNEL_INDEX_INVALID` when `es <= 53`).
    pub therm_ch_idx: u8,
    pub ctrl: PolicyControlParams,
}

impl VbiosPolicyEntry {
    pub const EMPTY: Self = Self {
        active: false,
        policy_type: 0,
        cooler_idx: 0xff,
        sampling_period_ms: 100,
        use_pwm: true,
        fan_stop_supported: false,
        fan_stop_power_min_hold_time_ms: 0,
        fan_stop_pwr_topology_idx: 0xff,
        therm_ch_idx: 0xff,
        ctrl: PolicyControlParams::EMPTY,
    };
}

/// Complete VBIOS Fan Cooler + Fan Policy configuration extracted from BIT `'P'` `0x58`/`0x5c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosFanConfig {
    pub cooler_idx: [u8; COOLER_IDX_SLOTS],
    pub coolers: [VbiosCoolerEntry; MAX_FAN_SLOTS],
    pub acoustic_policy_idx: u8,
    pub memory_policy_idx: u8,
    pub policies: [VbiosPolicyEntry; MAX_FAN_SLOTS],
}

impl VbiosFanConfig {
    pub const EMPTY: Self = Self {
        cooler_idx: [0xff; COOLER_IDX_SLOTS],
        coolers: [VbiosCoolerEntry::EMPTY; MAX_FAN_SLOTS],
        acoustic_policy_idx: 0xff,
        memory_policy_idx: 0xff,
        policies: [VbiosPolicyEntry::EMPTY; MAX_FAN_SLOTS],
    };

    /// Resets every field in place (avoids large stack temporaries / `memcpy` in kernel builds).
    pub fn reset_in_place(&mut self) {
        let mut k = 0;
        while k < COOLER_IDX_SLOTS {
            self.cooler_idx[k] = 0xff;
            k += 1;
        }
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            self.coolers[i].active = false;
            self.coolers[i].cooler_type = 0;
            self.coolers[i].flags = 0;
            self.coolers[i].pwm_min_pct = 0;
            self.coolers[i].pwm_max_pct = 100;
            self.coolers[i].tach_supported = false;
            self.coolers[i].tach_gpio_pin = 0xff;
            self.coolers[i].tach_rate = 0;
            self.coolers[i].scaling = FXP4_12_ONE;
            self.coolers[i].offset = 0;
            self.coolers[i].gpio_pin = 0xff;
            self.coolers[i].gpio_sci_fan_eligible = false;
            self.coolers[i].pwm_source = PwmSource::ThermPwm;
            self.coolers[i].pwm_source_resolved = false;
            self.coolers[i].pwm_inverted = false;
            self.coolers[i].freq_hz = 0;
            self.coolers[i].rpm_min = 0;
            self.coolers[i].rpm_max = 0;
            self.coolers[i].prop_gain = 0;
            self.coolers[i].max_fan_min_hold_time_ms = 0;
            self.coolers[i].pwm_floor_offset_pct = 0;
            self.coolers[i].max_fan_pwm_pct = 100;

            self.policies[i].active = false;
            self.policies[i].policy_type = 0;
            self.policies[i].cooler_idx = 0xff;
            self.policies[i].sampling_period_ms = 100;
            self.policies[i].use_pwm = true;
            self.policies[i].fan_stop_supported = false;
            self.policies[i].fan_stop_power_min_hold_time_ms = 0;
            self.policies[i].fan_stop_pwr_topology_idx = 0xff;
            self.policies[i].therm_ch_idx = 0xff;
            self.policies[i].ctrl.reset_in_place();
            i += 1;
        }
        self.acoustic_policy_idx = 0xff;
        self.memory_policy_idx = 0xff;
    }

    /// Copies every field from `src` into `self` in place without emitting a `memcpy` libcall.
    pub fn copy_from_in_place(&mut self, src: &Self) {
        let mut k = 0;
        while k < COOLER_IDX_SLOTS {
            self.cooler_idx[k] = src.cooler_idx[k];
            k += 1;
        }
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let sc = &src.coolers[i];
            let dc = &mut self.coolers[i];
            dc.active = sc.active;
            dc.cooler_type = sc.cooler_type;
            dc.flags = sc.flags;
            dc.pwm_min_pct = sc.pwm_min_pct;
            dc.pwm_max_pct = sc.pwm_max_pct;
            dc.tach_supported = sc.tach_supported;
            dc.tach_gpio_pin = sc.tach_gpio_pin;
            dc.tach_rate = sc.tach_rate;
            dc.scaling = sc.scaling;
            dc.offset = sc.offset;
            dc.gpio_pin = sc.gpio_pin;
            dc.gpio_sci_fan_eligible = sc.gpio_sci_fan_eligible;
            dc.pwm_source = sc.pwm_source;
            dc.pwm_source_resolved = sc.pwm_source_resolved;
            dc.pwm_inverted = sc.pwm_inverted;
            dc.freq_hz = sc.freq_hz;
            dc.rpm_min = sc.rpm_min;
            dc.rpm_max = sc.rpm_max;
            dc.prop_gain = sc.prop_gain;
            dc.max_fan_min_hold_time_ms = sc.max_fan_min_hold_time_ms;
            dc.pwm_floor_offset_pct = sc.pwm_floor_offset_pct;
            dc.max_fan_pwm_pct = sc.max_fan_pwm_pct;

            let sp = &src.policies[i];
            let dp = &mut self.policies[i];
            dp.active = sp.active;
            dp.policy_type = sp.policy_type;
            dp.cooler_idx = sp.cooler_idx;
            dp.sampling_period_ms = sp.sampling_period_ms;
            dp.use_pwm = sp.use_pwm;
            dp.fan_stop_supported = sp.fan_stop_supported;
            dp.fan_stop_power_min_hold_time_ms = sp.fan_stop_power_min_hold_time_ms;
            dp.fan_stop_pwr_topology_idx = sp.fan_stop_pwr_topology_idx;
            dp.therm_ch_idx = sp.therm_ch_idx;
            dp.ctrl.copy_from_in_place(&sp.ctrl);
            i += 1;
        }
        self.acoustic_policy_idx = src.acoustic_policy_idx;
        self.memory_policy_idx = src.memory_policy_idx;
    }

    pub const fn cooler_mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.coolers[i].active {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    }

    pub const fn policy_mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.policies[i].active {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    }

    /// Enforces stock `580.178.04` `_nv027115rm` (`fanPolicySanityCheck_SUPER`: `samplingPeriodms != 0`)
    /// before either RM or PMU consumes the parsed VBIOS fan tables. Drops any policy with
    /// `sampling_period_ms == 0`, sanitizes policy indices, and resets `self` returning `false`
    /// if no valid active cooler/policy pair remains.
    pub fn reject_zero_sampling_period_policies(&mut self) -> bool {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.policies[i].active && self.policies[i].sampling_period_ms == 0 {
                self.policies[i].active = false;
            }
            i += 1;
        }
        let policy_mask = self.policy_mask();
        if self.cooler_mask() == 0 || policy_mask == 0 {
            self.reset_in_place();
            return false;
        }
        self.acoustic_policy_idx = sanitize_policy_idx(self.acoustic_policy_idx, policy_mask);
        self.memory_policy_idx = sanitize_policy_idx(self.memory_policy_idx, policy_mask);
        true
    }

    /// Returns `true` when any active cooler resolves to Level-2 PMU-owned `SCI_FAN`
    /// (`PwmSource::SciFan` or DCB GPIO pin 16 `gpio_sci_fan_eligible`), meaning closed-loop
    /// blower modulation depends on PMU `RM_PMU_UNIT_FAN`.
    pub fn uses_pmu_owned_sci_fan(&self) -> bool {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let c = &self.coolers[i];
            if c.active && (c.pwm_source == PwmSource::SciFan || c.gpio_sci_fan_eligible) {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Resolves any cooler whose DCB GPIO entry did not directly carry an `outHwEnum`
    /// by inspecting `NV_GPIO_OUTPUT_CNTL(pin)` (`0xd610 + 4 * pin`, `[7:0]`), plus the
    /// Volta `SCI_FAN` rule (`_nv051586rm`: `outHwEnum == 0 && pin == 16 && off_en && on_en
    /// && (SCI_FAN_CFG0 & (1 << 27)) != 0` -> `PwmSource::SciFan`).
    pub fn resolve_pwm_sources_from_gpio(&mut self, io: &mut impl RegisterIo) {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let c = &mut self.coolers[i];
            if c.active && !c.pwm_source_resolved && c.gpio_pin < 64 {
                let reg = NV_GPIO_OUTPUT_CNTL_BASE + u32::from(c.gpio_pin) * 4;
                if let Ok(raw) = io.read32(reg) {
                    if !is_bad_reg_read(raw) {
                        let sel = (raw & 0xff) as u8;
                        if let Some(src) = PwmSource::from_out_hw_enum(sel) {
                            c.pwm_source = src;
                            c.pwm_source_resolved = true;
                        } else if sel == 0
                            && c.gpio_pin == SCI_FAN_GPIO_PIN
                            && c.gpio_sci_fan_eligible
                        {
                            if let Ok(sci0) = io.read32(NV_PGC6_SCI_FAN_CFG0) {
                                if !is_bad_reg_read(sci0) && (sci0 & SCI_FAN_CFG0_ENABLE) != 0 {
                                    c.pwm_source = PwmSource::SciFan;
                                    c.pwm_source_resolved = true;
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }
}

/// Reads live hardware PWM duty (only when `pwm_source_resolved`), tachometer RPM (`0x20350`),
/// and max-fan status (`0x204b0`) for a single active cooler descriptor.
pub fn poll_cooler_hardware(
    io: &mut impl RegisterIo,
    pwm_source: PwmSource,
    pwm_source_resolved: bool,
    pwm_inverted: bool,
    tach_supported: bool,
    tach_rate: u8,
    max_fan_evt_mask: u32,
) -> LiveCoolerSample {
    let mut out = LiveCoolerSample::EMPTY;
    if pwm_source_resolved {
        if let Ok(Some((duty, update_pending))) =
            read_pwm_duty_with_pending(io, pwm_source, pwm_inverted)
        {
            out.pwm_update_pending = update_pending;
            // Do not publish an unlatched shadow duty as valid actual PWM; wait until
            // bit 31 (`UPDATE_TRIGGER`/`SETTING_NEW_PENDING`) clears while keeping tach
            // RPM polling completely independent below.
            if !update_pending {
                out.level_current = duty;
                out.pwm_valid = true;
            }
        }
    }
    if tach_supported && tach_rate > 0 {
        if let Ok(rpm) = read_tach_rpm(io, tach_rate) {
            out.rpm_curr = rpm;
            out.rpm_valid = true;
        }
    }
    if max_fan_evt_mask != 0 {
        if let Ok(raw) = io.read32(NV_THERM_MAXFAN_STATUS) {
            if !is_bad_reg_read(raw) {
                out.max_fan_active = (raw & max_fan_evt_mask) != 0;
            }
        }
    }
    out
}

/// Live hardware fan snapshot polled from BAR0 at 1 Hz (or immediately after `0x2080_c531`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveCoolerSample {
    pub rpm_curr: u32,
    pub rpm_valid: bool,
    pub level_current: u32,
    pub pwm_valid: bool,
    /// True when bit 31 (`SCI_FAN_CFG1_UPDATE_TRIGGER` / `PWM1_SETTING_NEW_PENDING`) was set
    /// when reading the PWM register; baseline capture skips pending samples until latched.
    pub pwm_update_pending: bool,
    pub max_fan_active: bool,
}

impl LiveCoolerSample {
    pub const EMPTY: Self = Self {
        rpm_curr: 0,
        rpm_valid: false,
        level_current: 0,
        pwm_valid: false,
        pwm_update_pending: false,
        max_fan_active: false,
    };
}

/// Per-cooler live hardware sample + captured RPM history stored in the runtime slot.
///
/// Recording `rpm_last` at sample-capture time (rather than ioctl sync time) preserves true
/// consecutive hardware RPM history both when callers skip multiple 1 Hz polls AND when they
/// query `GET_STATUS` repeatedly on the same cached sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoolerSampleHistory {
    pub sample: LiveCoolerSample,
    /// Latest valid hardware RPM captured in this slot (`0` before any valid tach read).
    pub rpm_curr: u16,
    /// Previous valid hardware RPM captured immediately before `rpm_curr`.
    pub rpm_last: u16,
    /// Monotonic capture generation (`0` = no sample captured yet).
    pub sample_gen: u64,
    /// Highest monotonic pre-BAR0 capture sequence committed to this slot (`0` = unordered).
    pub last_capture_seq: u64,
}

impl CoolerSampleHistory {
    pub const EMPTY: Self = Self {
        sample: LiveCoolerSample::EMPTY,
        rpm_curr: 0,
        rpm_last: 0,
        sample_gen: 0,
        last_capture_seq: 0,
    };

    /// Records a newly captured hardware [`LiveCoolerSample`], advancing `rpm_last = rpm_curr`
    /// whenever the new sample carries a valid tach reading.
    #[inline]
    pub fn record(&mut self, sample: LiveCoolerSample) -> u64 {
        if sample.rpm_valid {
            self.rpm_last = self.rpm_curr;
            self.rpm_curr = sample.rpm_curr.min(u32::from(u16::MAX)) as u16;
        }
        self.sample = sample;
        self.sample_gen = self.sample_gen.wrapping_add(1).max(1);
        self.sample_gen
    }

    /// Records a hardware [`LiveCoolerSample`] tagged with a pre-BAR0 monotonic `capture_seq`,
    /// rejecting stale captures (`capture_seq != 0 && capture_seq < self.last_capture_seq`) so a
    /// concurrent `0x2080_c531` SET commit can never overwrite or reverse `(rpm_curr, rpm_last)`
    /// after a newer runtime-tick sample has already committed.
    #[inline]
    pub fn record_ordered(&mut self, sample: LiveCoolerSample, capture_seq: u64) -> Option<u64> {
        if capture_seq != 0 {
            if capture_seq < self.last_capture_seq {
                return None;
            }
            self.last_capture_seq = capture_seq;
        }
        Some(self.record(sample))
    }
}

/// Compact snapshot of user-mutable `0x2080_c531` cooler fields for atomic rollback when a
/// hardware BAR0 write fails or the runtime is inactive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoolerControlBackup {
    pub rpm_min: u16,
    pub rpm_max: u16,
    pub prop_gain: u16,
    pub rpm_sim: u16,
    pub pwm_min: u32,
    pub pwm_max: u32,
    pub max_fan_pwm: u32,
    pub pwm_floor_offset: i32,
    pub level_sim: u32,
    pub pwm_sim: u32,
    pub level_sim_active: bool,
    pub pwm_sim_active: bool,
    pub rpm_sim_active: bool,
}

impl CoolerControlBackup {
    pub const EMPTY: Self = Self {
        rpm_min: 0,
        rpm_max: 0,
        prop_gain: 0,
        rpm_sim: 0,
        pwm_min: 0,
        pwm_max: FXP16_16_ONE,
        max_fan_pwm: FXP16_16_ONE,
        pwm_floor_offset: 0,
        level_sim: 0,
        pwm_sim: 0,
        level_sim_active: false,
        pwm_sim_active: false,
        rpm_sim_active: false,
    };
}

/// PCI / silicon identity of the physical board that owns a saved PWM override recovery record.
///
/// `unique_board_id` holds the per-die fuse-derived 16-byte GPU UUID when available. Within a
/// single live PCI binding session, matching static PCI/PMC fields suffices; across a PCI rebind
/// (`binding_gen` changed), matching `Some(id_a) == Some(id_b)` on `unique_board_id` is strictly
/// required so a same-model replacement board at the same PCI BDF can never inherit another
/// board's saved duty.
#[derive(Clone, Copy, Debug)]
pub struct FanDeviceIdentity {
    pub boot0: u32,
    pub pci_device_id: u32,
    pub pci_subsys_id: u32,
    pub unique_board_id: Option<[u8; 16]>,
}

impl PartialEq for FanDeviceIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.boot0 == other.boot0
            && self.pci_device_id == other.pci_device_id
            && self.pci_subsys_id == other.pci_subsys_id
            && match (self.unique_board_id, other.unique_board_id) {
                (Some(a), Some(b)) => crate::le::idx::eq(&a, &b),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for FanDeviceIdentity {}

impl FanDeviceIdentity {
    /// Copies `self` field-by-field through `le::idx::copy` so the kernel object never lowers
    /// `FanDeviceIdentity` moves inside `FanOverrideRecovery` to a `memcpy` libcall (`AGENTS.md` §4).
    #[inline]
    pub fn copy_opaque(self) -> Self {
        let unique_board_id = self.unique_board_id.map(|src| {
            let mut dst = [0u8; 16];
            crate::le::idx::copy(&mut dst, &src);
            dst
        });
        Self {
            boot0: self.boot0,
            pci_device_id: self.pci_device_id,
            pci_subsys_id: self.pci_subsys_id,
            unique_board_id,
        }
    }

    /// Converts a raw 16-byte GPU UUID into `unique_board_id`, rejecting all-zero sentinels
    /// without emitting a `memcmp` libcall.
    #[inline]
    pub fn uuid_to_board_id(uuid: [u8; 16]) -> Option<[u8; 16]> {
        (!crate::le::idx::eq(&uuid, &[0u8; 16])).then_some(uuid)
    }

    #[inline]
    pub const fn static_matches(self, other: Self) -> bool {
        self.boot0 == other.boot0
            && self.pci_device_id == other.pci_device_id
            && self.pci_subsys_id == other.pci_subsys_id
    }

    #[inline]
    pub fn unique_id_matches(self, other: Self) -> bool {
        matches!(
            (self.unique_board_id, other.unique_board_id),
            (Some(a), Some(b)) if crate::le::idx::eq(&a, &b)
        )
    }

    /// Reads live board identity from standard BAR0 PCI/PMC mirrors (`NV_PMC_BOOT_0`,
    /// `NV_XVE_ID`, `NV_XVE_SUBSYSTEM`) and per-die fuses (`try_compute_gpu_uuid_from_fuses`),
    /// returning `None` if static PCI/PMC reads fault. If fuse reads fail or return PRI error
    /// sentinels, `unique_board_id` is `None` (sufficient for in-session restore, fail-closed
    /// across a PCI rebind).
    #[inline(never)]
    pub fn read_from_bar0(io: &mut impl RegisterIo) -> Option<Self> {
        let boot0 = io.read32(0x0000_0000).ok()?;
        let pci_device_id = io.read32(0x0008_8000).ok()?;
        let pci_subsys_id = io.read32(0x0008_802c).ok()?;
        if is_bad_reg_read(boot0)
            || is_bad_reg_read(pci_device_id)
            || is_bad_reg_read(pci_subsys_id)
            || boot0 == 0
            || pci_device_id == 0
        {
            return None;
        }
        let unique_board_id =
            crate::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| io.read32(off as u32).ok())
                .and_then(Self::uuid_to_board_id);
        Some(Self {
            boot0,
            pci_device_id,
            pci_subsys_id,
            unique_board_id,
        })
    }
}

/// Verified hardware PWM target + saved boot baseline for a fan override recovery record.
///
/// Retained alongside `applied_mask` so AUTO restore and teardown can write back the original
/// boot duty to the exact verified PWM register even if a subsequent bring-up discovery pass
/// transiently fails on GPIO or `SCI_FAN` config reads, while refusing restore if a different
/// board (including a same-model replacement board with a different/unavailable silicon UUID)
/// is installed at the same PCI address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedPwmRecovery {
    pub duty_fxp: u32,
    pub pwm_source: PwmSource,
    pub pwm_inverted: bool,
    pub device: FanDeviceIdentity,
    /// PCI binding session generation when this record was captured.
    pub binding_gen: u64,
}

impl SavedPwmRecovery {
    /// Copies `self` field-by-field so the kernel object never lowers recovery copies to `memcpy`.
    #[inline]
    pub fn copy_opaque(self) -> Self {
        Self {
            duty_fxp: self.duty_fxp,
            pwm_source: self.pwm_source,
            pwm_inverted: self.pwm_inverted,
            device: self.device.copy_opaque(),
            binding_gen: self.binding_gen,
        }
    }

    /// Returns `true` iff this recovery record targets the exact same hardware PWM source and polarity.
    #[inline]
    pub const fn matches_target(&self, pwm_source: PwmSource, pwm_inverted: bool) -> bool {
        (self.pwm_source as u8) == (pwm_source as u8) && self.pwm_inverted == pwm_inverted
    }

    /// Returns `true` iff this recovery record belongs to `current_device` at `current_binding_gen`.
    ///
    /// - Within the same PCI binding session (`self.binding_gen == current_binding_gen`), matching
    ///   static `(boot0, pci_device_id, pci_subsys_id)` authorizes restore even when fuse-derived
    ///   `unique_board_id` is unavailable, while still rejecting any conflicting `Some(a) != Some(b)`.
    /// - Across a PCI rebind (`self.binding_gen != current_binding_gen`), both this record and
    ///   `current_device` MUST carry matching `Some(unique_board_id)` (failing closed if either
    ///   side is `None` or mismatched).
    #[inline]
    pub fn matches_device(
        self,
        current_device: Option<FanDeviceIdentity>,
        current_binding_gen: u64,
    ) -> bool {
        let Some(cur) = current_device else {
            return false;
        };
        if !self.device.static_matches(cur) {
            return false;
        }
        if self.binding_gen == current_binding_gen {
            match (self.device.unique_board_id, cur.unique_board_id) {
                (Some(a), Some(b)) => crate::le::idx::eq(&a, &b),
                _ => true,
            }
        } else {
            self.device.unique_id_matches(cur)
        }
    }

    /// Writes `duty_fxp` back to the verified `(pwm_source, pwm_inverted)` target iff
    /// `current_device` matches the owning board for `current_binding_gen`; otherwise fails
    /// closed pre-write.
    pub fn restore_to_hw(
        self,
        io: &mut impl RegisterIo,
        current_device: Option<FanDeviceIdentity>,
        current_binding_gen: u64,
        delay_us: impl FnMut(u32),
    ) -> Result<u32, PwmWriteError> {
        if !self.matches_device(current_device, current_binding_gen) {
            return Err(PwmWriteError::pre_write(status::INVALID_STATE));
        }
        write_pwm_duty_fxp16_16_checked(
            io,
            self.pwm_source,
            self.duty_fxp,
            0,
            FXP16_16_ONE,
            self.pwm_inverted,
            delay_us,
        )
    }
}

/// Outcome of [`FanOverrideRecovery::confirm_live_device`] against BAR0/fuse board identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveDeviceConfirm {
    /// All active/pending recovery records (or idle slot) confirmed against the live board.
    Confirmed,
    /// Deferred post-rebind check matched static PCI/PMC identity while `unique_board_id` is
    /// temporarily unavailable (`None`): recovery records remain preserved, no writes are
    /// authorized until a matching UUID is observed, and a later fuse read may confirm or clear.
    DeferredUnavailable,
    /// Confirmed board-identity mismatch (different static PCI/PMC fields, different `Some(uuid)`,
    /// or missing prior recovery identity): stale recovery records were cleared via `reset_in_place`.
    MismatchCleared,
}

/// Per-GPU fan PWM override recovery state retained across same-device restarts until confirmed
/// restored, while clearing/refusing on board replacement or unverifiable rebind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanOverrideRecovery {
    pub device: Option<FanDeviceIdentity>,
    pub binding_gen: u64,
    pub rebind_unconfirmed: bool,
    pub applied_mask: u32,
    pub pending_mask: u32,
    pub saved: [Option<SavedPwmRecovery>; MAX_FAN_SLOTS],
}

impl FanOverrideRecovery {
    pub const EMPTY: Self = Self {
        device: None,
        binding_gen: 1,
        rebind_unconfirmed: false,
        applied_mask: 0,
        pending_mask: 0,
        saved: [None; MAX_FAN_SLOTS],
    };

    /// Kernel-object constraint (`AGENTS.md` §4): field-by-field reset avoids emitting a
    /// `memcpy`/`memset` libcall from `*self = Self::EMPTY`.
    pub fn reset_in_place(&mut self) {
        self.device = None;
        self.binding_gen = self.binding_gen.wrapping_add(1).max(1);
        self.rebind_unconfirmed = false;
        self.applied_mask = 0;
        self.pending_mask = 0;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            self.saved[i] = None;
            i += 1;
        }
    }

    /// Copies `src` into `self` field-by-field (`AGENTS.md` §4: prevents LLVM from lowering
    /// `FanOverrideRecovery` copies out of `FAN_STATE_SLOTS` to a `memcpy` libcall).
    #[inline(never)]
    pub fn copy_from_in_place(&mut self, src: &Self) {
        self.device = src.device.map(FanDeviceIdentity::copy_opaque);
        self.binding_gen = src.binding_gen;
        self.rebind_unconfirmed = src.rebind_unconfirmed;
        self.applied_mask = src.applied_mask;
        self.pending_mask = src.pending_mask;
        self.copy_saved_from_in_place(&src.saved);
    }

    /// Copies `saved` entries into `self.saved` field-by-field (no `memcpy` libcall).
    #[inline(never)]
    pub fn copy_saved_from_in_place(&mut self, src: &[Option<SavedPwmRecovery>; MAX_FAN_SLOTS]) {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            self.saved[i] = src[i].map(SavedPwmRecovery::copy_opaque);
            i += 1;
        }
    }

    #[inline]
    pub const fn has_pending_or_applied(&self) -> bool {
        (self.applied_mask | self.pending_mask) != 0
    }

    /// True when a BAR0 fuse identity read is still needed (either no unique board ID has been
    /// recorded yet, or a deferred PCI rebind is waiting for a matching live UUID).
    #[inline]
    pub fn needs_live_device_confirmation(&self) -> bool {
        self.rebind_unconfirmed || self.device.is_none_or(|d| d.unique_board_id.is_none())
    }

    /// Rebinds this recovery slot to `device` across a PCI remove/re-probe.
    ///
    /// Preserves a pending/applied recovery record ONLY when static PCI/PMC fields match AND
    /// both prior and incoming identities carry matching `Some(unique_board_id)` (failing closed
    /// on `None` or mismatched unique board IDs so a same-model replacement board at the same
    /// PCI BDF can never inherit another board's saved duty).
    pub fn rebind_device(&mut self, device: FanDeviceIdentity) -> bool {
        if self.has_pending_or_applied() {
            if let Some(prev) = self.device {
                if prev.static_matches(device) && prev.unique_id_matches(device) {
                    self.binding_gen = self.binding_gen.wrapping_add(1).max(1);
                    self.rebind_unconfirmed = false;
                    self.device = Some(device);
                    return true;
                }
            }
        }
        self.reset_in_place();
        self.device = Some(device);
        false
    }

    /// Two-phase PCI probe rebind used when BAR0 fuses have not been read yet (`device.unique_board_id`
    /// is `None` at `nv_rs_rmapi_gpu_add`).
    ///
    /// - If `device.unique_board_id.is_some()`, delegates strictly to [`Self::rebind_device`].
    /// - If the previous board had `unique_board_id == None`, fails closed immediately.
    /// - If static fields match and the previous board had `Some(unique_board_id)`, advances
    ///   `binding_gen` past `saved[*].binding_gen` and sets `rebind_unconfirmed = true` so every
    ///   write/restore refuses until [`Self::confirm_live_device`] confirms matching
    ///   `Some(unique_board_id)` from BAR0 fuses.
    pub fn rebind_device_defer_unique_check(&mut self, device: FanDeviceIdentity) -> bool {
        if device.unique_board_id.is_some() {
            return self.rebind_device(device);
        }
        if self.has_pending_or_applied() {
            if let Some(prev) = self.device {
                if prev.static_matches(device) && prev.unique_board_id.is_some() {
                    self.binding_gen = self.binding_gen.wrapping_add(1).max(1);
                    self.rebind_unconfirmed = true;
                    return true;
                }
            }
        }
        self.reset_in_place();
        self.device = Some(device);
        false
    }

    /// Confirms live BAR0/fuse board identity against this recovery slot.
    ///
    /// - Returns [`LiveDeviceConfirm::Confirmed`] when all active/pending records match `live`
    ///   (upgrading same-session records' `unique_board_id` from `None` to `Some(...)`).
    /// - Returns [`LiveDeviceConfirm::DeferredUnavailable`] when a deferred post-rebind check
    ///   matches static PCI/PMC identity but `live.unique_board_id` is temporarily `None`
    ///   (preserving the recovery record while authorizing zero writes until a matching UUID
    ///   is read).
    /// - Returns [`LiveDeviceConfirm::MismatchCleared`] and calls `reset_in_place()` ONLY on a
    ///   confirmed mismatch (different static PCI/PMC fields, different `Some(uuid)`, or missing
    ///   prior recovery identity).
    pub fn confirm_live_device(&mut self, live: FanDeviceIdentity) -> LiveDeviceConfirm {
        // Never downgrade an already-confirmed durable board UUID to `None` when a transient
        // fuse read fails on the same static PCI/PMC binding; keep `live` untouched on any
        // board mismatch.
        let merged_live = match (self.device, live.unique_board_id) {
            (Some(prev), None) if prev.static_matches(live) && prev.unique_board_id.is_some() => {
                FanDeviceIdentity {
                    unique_board_id: prev.unique_board_id,
                    ..live
                }
            }
            _ => live,
        };
        if self.applied_mask == 0 {
            let board_changed = self.device.is_some_and(|prev| {
                !prev.static_matches(live)
                    || matches!(
                        (prev.unique_board_id, live.unique_board_id),
                        (Some(a), Some(b)) if !crate::le::idx::eq(&a, &b)
                    )
            });
            if board_changed {
                let mut i = 0;
                while i < MAX_FAN_SLOTS {
                    self.saved[i] = None;
                    i += 1;
                }
            } else if live.unique_board_id.is_some() {
                let mut i = 0;
                while i < MAX_FAN_SLOTS {
                    if let Some(rec) = &mut self.saved[i] {
                        if rec.binding_gen == self.binding_gen
                            && rec.device.unique_board_id.is_none()
                        {
                            rec.device.unique_board_id = live.unique_board_id;
                        }
                    }
                    i += 1;
                }
            }
            self.rebind_unconfirmed = false;
            self.device = Some(if board_changed { live } else { merged_live });
            return LiveDeviceConfirm::Confirmed;
        }

        let mut any_mismatch = false;
        let mut any_deferred = false;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let bit = 1u32 << i;
            if (self.applied_mask & bit) != 0 {
                match self.saved[i] {
                    Some(rec) if rec.matches_device(Some(live), self.binding_gen) => {}
                    Some(rec)
                        if rec.binding_gen != self.binding_gen
                            && rec.device.static_matches(live)
                            && rec.device.unique_board_id.is_some()
                            && live.unique_board_id.is_none() =>
                    {
                        any_deferred = true;
                    }
                    _ => {
                        any_mismatch = true;
                        break;
                    }
                }
            }
            i += 1;
        }
        if any_mismatch {
            self.reset_in_place();
            self.device = Some(live);
            return LiveDeviceConfirm::MismatchCleared;
        }
        if any_deferred {
            self.rebind_unconfirmed = true;
            return LiveDeviceConfirm::DeferredUnavailable;
        }

        if live.unique_board_id.is_some() {
            let mut k = 0;
            while k < MAX_FAN_SLOTS {
                if let Some(rec) = &mut self.saved[k] {
                    if rec.binding_gen == self.binding_gen && rec.device.unique_board_id.is_none() {
                        rec.device.unique_board_id = live.unique_board_id;
                    }
                }
                k += 1;
            }
        }
        self.rebind_unconfirmed = false;
        self.device = Some(merged_live);
        LiveDeviceConfirm::Confirmed
    }

    /// Records `device` only if no owning board identity is set yet.
    #[inline]
    pub fn note_device_if_unset(&mut self, device: Option<FanDeviceIdentity>) {
        if self.device.is_none() {
            self.device = device;
        }
    }

    /// Returns the verified `(PwmSource, pwm_inverted)` target for cooler `idx`, falling back to
    /// the stored recovery record when discovery transiently left `idx` unresolved while an
    /// override is still applied/pending on the matching board.
    pub fn effective_target(
        &self,
        idx: usize,
        cooler_resolved: bool,
        cooler_source: PwmSource,
        cooler_inverted: bool,
        current_device: Option<FanDeviceIdentity>,
    ) -> Option<(PwmSource, bool)> {
        if cooler_resolved {
            return Some((cooler_source, cooler_inverted));
        }
        if idx < MAX_FAN_SLOTS && ((self.applied_mask | self.pending_mask) & (1u32 << idx)) != 0 {
            if let Some(rec) = self.saved[idx] {
                if rec.matches_device(current_device, self.binding_gen) {
                    return Some((rec.pwm_source, rec.pwm_inverted));
                }
            }
        }
        None
    }

    /// Returns `true` when cooler `idx` or another cooler sharing the same PWM source (resolved
    /// or retained in a matching-device recovery record) has an applied or pending override.
    pub fn pwm_source_overridden(
        &self,
        sources: &[(bool, bool, PwmSource); MAX_FAN_SLOTS],
        idx: usize,
    ) -> bool {
        let override_mask = self.applied_mask | self.pending_mask;
        if override_mask == 0 {
            return false;
        }
        let mut eff = [(false, false, PwmSource::ThermPwm); MAX_FAN_SLOTS];
        let mut k = 0;
        while k < MAX_FAN_SLOTS {
            let (active, resolved, src) = sources[k];
            if let Some((eff_src, _)) = self.effective_target(k, resolved, src, false, self.device)
            {
                let overridden = (override_mask & (1u32 << k)) != 0;
                eff[k] = (active || overridden, true, eff_src);
            } else {
                eff[k] = (active, false, src);
            }
            k += 1;
        }
        pwm_source_has_override(&eff, override_mask, idx)
    }

    /// Captures a boot baseline + verified PWM target from a 1 Hz poll sample iff no baseline
    /// is saved yet, the sample is latched (`!update_pending`), no cooler on the same PWM source
    /// has an override, and device identity is set.
    pub fn capture_baseline_from_poll(
        &mut self,
        idx: usize,
        duty_fxp: u32,
        update_pending: bool,
        pwm_source: PwmSource,
        pwm_inverted: bool,
        sources: &[(bool, bool, PwmSource); MAX_FAN_SLOTS],
    ) {
        if idx >= MAX_FAN_SLOTS
            || update_pending
            || self.rebind_unconfirmed
            || self.saved[idx].is_some()
        {
            return;
        }
        let Some(device) = self.device else {
            return;
        };
        if self.pwm_source_overridden(sources, idx) {
            return;
        }
        self.saved[idx] = Some(SavedPwmRecovery {
            duty_fxp,
            pwm_source,
            pwm_inverted,
            device,
            binding_gen: self.binding_gen,
        });
    }

    /// Restores cooler `idx` directly to its stored verified PWM target (for AUTO restore or
    /// teardown) iff `current_device` matches the owning board for `self.binding_gen`. Clears
    /// the applied bit and saved record only once hardware restoration is confirmed.
    pub fn restore_cooler(
        &mut self,
        idx: usize,
        io: &mut impl RegisterIo,
        current_device: Option<FanDeviceIdentity>,
        delay_us: impl FnMut(u32),
    ) -> Result<u32, PwmWriteError> {
        if idx >= MAX_FAN_SLOTS {
            return Err(PwmWriteError::pre_write(status::INVALID_ARGUMENT));
        }
        let Some(rec) = self.saved[idx] else {
            return Err(PwmWriteError::pre_write(status::INVALID_STATE));
        };
        let duty = rec.restore_to_hw(io, current_device, self.binding_gen, delay_us)?;
        self.applied_mask &= !(1u32 << idx);
        self.saved[idx] = None;
        Ok(duty)
    }

    /// Restores every cooler currently set in `applied_mask` using each entry's stored verified
    /// PWM target (independent of whether a later discovery pass resolved that cooler), returning
    /// the bitmask of coolers confirmed restored.
    pub fn restore_all_on_teardown(
        &mut self,
        io: &mut impl RegisterIo,
        current_device: Option<FanDeviceIdentity>,
        delay_us: &mut impl FnMut(u32),
    ) -> u32 {
        let mut restored_mask = 0u32;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let bit = 1u32 << i;
            if (self.applied_mask & bit) != 0
                && self
                    .restore_cooler(i, io, current_device, &mut *delay_us)
                    .is_ok()
            {
                restored_mask |= bit;
            }
            i += 1;
        }
        restored_mask
    }
}

/// Outcome of executing a `0x2080_c531` hardware PWM write/restore transaction against BAR0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanHwControlOutcome {
    /// First hardware/validation error encountered, if any (`None` = all requested writes succeeded).
    pub err: Option<NvStatus>,
    /// Bitmask of coolers that hold an active (or unconfirmed post-write) hardware override.
    pub hw_applied: u32,
    /// Bitmask of coolers that completed a confirmed hardware write or restore in this transaction.
    pub confirmed_mask: u32,
    /// Bitmask of coolers whose hardware mode may now diverge from software state due to a
    /// post-write fault or failed undo in this transaction.
    pub unconfirmed_add_mask: u32,
    /// True when `confirm_live_device` confirmed a replacement board and cleared prior-board
    /// recovery records before executing this transaction.
    pub replacement_cleared: bool,
    /// Pre-BAR0 capture sequence stamped right before post-write `fan.poll_hardware(io)` (`0` if
    /// no post-write hardware poll ran).
    pub capture_seq: u64,
}

/// Executes the BAR0 PWM write, restore, and rollback transaction for `0x2080_c531`.
///
/// - Resolves deferred post-rebind identity (`confirm_live_device`) BEFORE admitting any new PWM
///   write: if live UUID is still unavailable (`DeferredUnavailable`), refuses all PWM writes
///   pre-write (`INVALID_STATE`, 0 BAR0 writes) without discarding retained recovery records; if
///   a replacement board is confirmed (`MismatchCleared`), clears the old board's recovery first.
/// - Requires a confirmed durable unique board ID (`unique_board_id.is_some()` and
///   `!recovery.needs_live_device_confirmation()`) before admitting any manual PWM override write,
///   guaranteeing every admitted override carries durable identity that survives reprobe.
/// - For every requested manual cooler whose `hw_applied` bit was clear before this call, ALWAYS
///   reads the fresh latched hardware duty (`read_latched_pwm_duty_fxp16_16`) immediately before
///   writing (failing closed pre-write if unreadable or if bit 31 `update_pending` is set).
/// - Uses that fresh `pre_write_duty` as the failed-call undo target (never an older cached
///   `saved[i]`), and updates `recovery.saved[i]` to the fresh record when the override succeeds,
///   faults post-write, or fails undo.
/// - On a post-write fault (`werr.hw_may_have_changed == true`) in either the manual SET or AUTO
///   restore branch, keeps `hw_applied |= bit` and records `unconfirmed_add_mask |= bit` WITHOUT
///   marking the faulting cooler in `written_mask`, so the undo loop never issues a speculative
///   nested MMIO write to the faulting cooler while still undoing earlier-succeeded coolers.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn apply_hw_control_transaction(
    io: &mut impl RegisterIo,
    fan: &mut FanCoolerState,
    req_mask: u32,
    cur_device: Option<FanDeviceIdentity>,
    recovery: &mut FanOverrideRecovery,
    backup: &[CoolerControlBackup; MAX_FAN_SLOTS],
    mut delay_us: impl FnMut(u32),
    mut stamp_poll: impl FnMut() -> u64,
) -> FanHwControlOutcome {
    let mut selected_target_pwm_mask = 0u32;
    let mut idx = 0;
    while idx < MAX_FAN_SLOTS {
        let bit = 1u32 << idx;
        if fan.coolers[idx].active
            && (req_mask & bit) != 0
            && fan.coolers[idx].manual_duty_fxp().is_some()
        {
            selected_target_pwm_mask |= bit;
        }
        idx += 1;
    }

    let mut replacement_cleared = false;
    if let Some(dev) = cur_device {
        match recovery.confirm_live_device(dev) {
            LiveDeviceConfirm::Confirmed => {}
            LiveDeviceConfirm::DeferredUnavailable => {
                let selected_restore_mask =
                    (recovery.applied_mask & req_mask) & !selected_target_pwm_mask;
                if (selected_target_pwm_mask | selected_restore_mask) != 0 {
                    return FanHwControlOutcome {
                        err: Some(status::INVALID_STATE),
                        hw_applied: recovery.applied_mask,
                        confirmed_mask: 0,
                        unconfirmed_add_mask: 0,
                        replacement_cleared: false,
                        capture_seq: 0,
                    };
                }
            }
            LiveDeviceConfirm::MismatchCleared => {
                replacement_cleared = true;
            }
        }
    }

    let prev_hw_applied = recovery.applied_mask;
    let selected_restore_mask = (prev_hw_applied & req_mask) & !selected_target_pwm_mask;
    let write_mask = selected_target_pwm_mask | selected_restore_mask;
    if write_mask != 0
        && fan.has_shared_pwm_source_conflict_with_recovery(
            selected_target_pwm_mask,
            write_mask,
            prev_hw_applied,
            recovery,
            cur_device,
        )
    {
        return FanHwControlOutcome {
            err: Some(status::INVALID_ARGUMENT),
            hw_applied: prev_hw_applied,
            confirmed_mask: 0,
            unconfirmed_add_mask: 0,
            replacement_cleared,
            capture_seq: 0,
        };
    }

    let binding_gen = recovery.binding_gen;
    let mut hw_applied = prev_hw_applied;
    let mut written_mask = 0u32;
    let mut migrated_cleared = 0u32;
    let mut unconfirmed_add_mask = 0u32;
    let mut write_err: Option<NvStatus> = None;
    let mut pre_write_rec: [Option<SavedPwmRecovery>; MAX_FAN_SLOTS] = [None; MAX_FAN_SLOTS];

    let mut i = 0;
    while i < MAX_FAN_SLOTS {
        let c = &fan.coolers[i];
        let bit = 1u32 << i;
        if c.active && (req_mask & bit) != 0 {
            if let Some(target_fxp) = c.manual_duty_fxp() {
                if !c.pwm_source_resolved {
                    write_err = Some(status::NOT_SUPPORTED);
                    break;
                }
                // Require confirmed durable unique per-board silicon identity before admitting
                // any manual PWM override write so its saved restore target always survives a
                // supported PCI reprobe cleanly.
                let Some(device) = cur_device.filter(|d| d.unique_board_id.is_some()) else {
                    write_err = Some(status::INVALID_STATE);
                    break;
                };
                if recovery.needs_live_device_confirmation() {
                    write_err = Some(status::INVALID_STATE);
                    break;
                }
                if (prev_hw_applied & bit) != 0 {
                    let Some(rec) = recovery.saved[i] else {
                        write_err = Some(status::INVALID_STATE);
                        break;
                    };
                    if !rec.matches_device(cur_device, binding_gen) {
                        write_err = Some(status::INVALID_STATE);
                        break;
                    }
                    if !rec.matches_target(c.pwm_source, c.pwm_inverted) {
                        // Retained recovery belongs to a different PWM source/polarity (e.g.
                        // SciFan before rediscovery resolved ThermPwm): restore the retained
                        // target first and fail closed if that restore fails, so the old
                        // target is never abandoned and the new target captures its own baseline.
                        match rec.restore_to_hw(io, cur_device, binding_gen, &mut delay_us) {
                            Ok(_) => {
                                hw_applied &= !bit;
                                recovery.saved[i] = None;
                                migrated_cleared |= bit;
                            }
                            Err(werr) => {
                                if werr.hw_may_have_changed {
                                    unconfirmed_add_mask |= bit;
                                }
                                write_err = Some(werr.status);
                                break;
                            }
                        }
                    }
                }
                if (hw_applied & bit) == 0 {
                    let cur_duty =
                        match read_latched_pwm_duty_fxp16_16(io, c.pwm_source, c.pwm_inverted) {
                            Ok(Some(cur)) => cur,
                            Ok(None) => {
                                write_err = Some(status::INVALID_STATE);
                                break;
                            }
                            Err(err) => {
                                write_err = Some(err);
                                break;
                            }
                        };
                    pre_write_rec[i] = Some(SavedPwmRecovery {
                        duty_fxp: cur_duty,
                        pwm_source: c.pwm_source,
                        pwm_inverted: c.pwm_inverted,
                        device,
                        binding_gen,
                    });
                }
                let (lo, hi) = c.safe_hw_pwm_bounds();
                match write_pwm_duty_fxp16_16_checked(
                    io,
                    c.pwm_source,
                    target_fxp,
                    lo,
                    hi,
                    c.pwm_inverted,
                    &mut delay_us,
                ) {
                    Ok(_) => {
                        hw_applied |= bit;
                        written_mask |= bit;
                    }
                    Err(werr) => {
                        if werr.hw_may_have_changed {
                            hw_applied |= bit;
                            unconfirmed_add_mask |= bit;
                            if let Some(rec) = pre_write_rec[i] {
                                recovery.saved[i] = Some(rec);
                            }
                        }
                        write_err = Some(werr.status);
                        break;
                    }
                }
            } else if (hw_applied & bit) != 0 {
                let Some(rec) = recovery.saved[i] else {
                    write_err = Some(status::INVALID_STATE);
                    break;
                };
                match rec.restore_to_hw(io, cur_device, binding_gen, &mut delay_us) {
                    Ok(_) => {
                        hw_applied &= !bit;
                        written_mask |= bit;
                    }
                    Err(werr) => {
                        if werr.hw_may_have_changed {
                            unconfirmed_add_mask |= bit;
                        }
                        write_err = Some(werr.status);
                        break;
                    }
                }
            }
        }
        i += 1;
    }

    if write_err.is_some() {
        let mut k = 0;
        while k < MAX_FAN_SLOTS {
            let bit = 1u32 << k;
            if (written_mask & bit) != 0 {
                let c = &fan.coolers[k];
                let had_same_target_override =
                    (prev_hw_applied & bit) != 0 && pre_write_rec[k].is_none();
                let saved_rec =
                    recovery.saved[k].filter(|r| r.matches_device(cur_device, binding_gen));
                let undo_target = recovery.effective_target(
                    k,
                    c.pwm_source_resolved,
                    c.pwm_source,
                    c.pwm_inverted,
                    cur_device,
                );
                let (prev_duty, lo, hi) = if had_same_target_override {
                    if backup[k].pwm_sim_active {
                        let (s_lo, s_hi) =
                            c.safe_hw_pwm_bounds_for(backup[k].pwm_min, backup[k].pwm_max);
                        (Some(backup[k].pwm_sim), s_lo, s_hi)
                    } else if backup[k].level_sim_active {
                        let (s_lo, s_hi) =
                            c.safe_hw_pwm_bounds_for(backup[k].pwm_min, backup[k].pwm_max);
                        (Some(backup[k].level_sim), s_lo, s_hi)
                    } else {
                        (saved_rec.map(|r| r.duty_fxp), 0, FXP16_16_ONE)
                    }
                } else {
                    (pre_write_rec[k].map(|r| r.duty_fxp), 0, FXP16_16_ONE)
                };
                if let (Some((undo_src, undo_inv)), Some(duty)) = (undo_target, prev_duty) {
                    if write_pwm_duty_fxp16_16_checked(
                        io,
                        undo_src,
                        duty,
                        lo,
                        hi,
                        undo_inv,
                        &mut delay_us,
                    )
                    .is_ok()
                    {
                        if had_same_target_override {
                            hw_applied |= bit;
                        } else {
                            hw_applied &= !bit;
                        }
                    } else {
                        hw_applied |= bit;
                        unconfirmed_add_mask |= bit;
                        if let Some(rec) = pre_write_rec[k] {
                            recovery.saved[k] = Some(rec);
                        }
                    }
                } else {
                    hw_applied |= bit;
                    unconfirmed_add_mask |= bit;
                    if let Some(rec) = pre_write_rec[k] {
                        recovery.saved[k] = Some(rec);
                    }
                }
            }
            k += 1;
        }
        recovery.applied_mask = hw_applied;
        return FanHwControlOutcome {
            err: write_err,
            hw_applied,
            confirmed_mask: migrated_cleared & !hw_applied & !unconfirmed_add_mask,
            unconfirmed_add_mask,
            replacement_cleared,
            capture_seq: 0,
        };
    }

    let mut k = 0;
    while k < MAX_FAN_SLOTS {
        let bit = 1u32 << k;
        if (hw_applied & bit) != 0 {
            if let Some(rec) = pre_write_rec[k] {
                recovery.saved[k] = Some(rec);
            }
        } else if (prev_hw_applied & bit) != 0 {
            recovery.saved[k] = None;
        }
        k += 1;
    }
    recovery.applied_mask = hw_applied;
    let capture_seq = stamp_poll();
    fan.poll_hardware(io);

    FanHwControlOutcome {
        err: None,
        hw_applied,
        confirmed_mask: written_mask,
        unconfirmed_add_mask: 0,
        replacement_cleared,
        capture_seq,
    }
}

/// Per-cooler runtime + VBIOS default state (stored in heap-allocated `GpuTable::fans`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoolerState {
    pub active: bool,
    pub cooler_type: u8,
    pub flags: u8,
    pub tach_supported: bool,
    pub tach_gpio_pin: u8,
    pub control_unit: u8,
    pub tach_rate: u8,
    pub gpio_pin: u8,
    pub pwm_source: PwmSource,
    pub pwm_source_resolved: bool,
    pub pwm_inverted: bool,
    pub level_sim_active: bool,
    pub pwm_sim_active: bool,
    pub rpm_sim_active: bool,
    pub rpm_valid: bool,
    pub pwm_valid: bool,
    pub max_fan_active: bool,
    pub default_pwm_min_pct: u8,
    pub default_pwm_max_pct: u8,
    pub default_max_fan_pwm_pct: u8,
    pub default_pwm_floor_offset_pct: u8,
    pub scaling: u16,
    pub offset: u16,
    pub max_fan_min_hold_time_ms: u16,
    pub default_rpm_min: u16,
    pub default_rpm_max: u16,
    pub default_prop_gain: u16,
    pub rpm_min: u16,
    pub rpm_max: u16,
    pub prop_gain: u16,
    pub rpm_sim: u16,
    pub rpm_curr: u16,
    pub rpm_last: u16,
    pub freq_hz: u32,
    pub max_fan_evt_mask: u32,
    pub pwm_min: u32,
    pub pwm_max: u32,
    pub max_fan_pwm: u32,
    pub pwm_floor_offset: i32,
    pub level_sim: u32,
    pub pwm_sim: u32,
    pub level_current: u32,
    /// Monotonic generation of the last [`LiveCoolerSample`] applied from `FanRuntimeSlot`,
    /// preventing repeated `GET_STATUS` syncs of the same cached sample from advancing `rpm_last`.
    pub sample_gen: u64,
}

impl CoolerState {
    pub const EMPTY: Self = Self {
        active: false,
        cooler_type: 0,
        flags: 0,
        tach_supported: false,
        tach_gpio_pin: 0xff,
        control_unit: CONTROL_UNIT_PWM,
        tach_rate: 0,
        gpio_pin: 0xff,
        pwm_source: PwmSource::ThermPwm,
        pwm_source_resolved: false,
        pwm_inverted: false,
        level_sim_active: false,
        pwm_sim_active: false,
        rpm_sim_active: false,
        rpm_valid: false,
        pwm_valid: false,
        max_fan_active: false,
        default_pwm_min_pct: 0,
        default_pwm_max_pct: 100,
        default_max_fan_pwm_pct: 100,
        default_pwm_floor_offset_pct: 0,
        scaling: FXP4_12_ONE,
        offset: 0,
        max_fan_min_hold_time_ms: 0,
        default_rpm_min: 0,
        default_rpm_max: 0,
        default_prop_gain: 0,
        rpm_min: 0,
        rpm_max: 0,
        prop_gain: 0,
        rpm_sim: 0,
        rpm_curr: 0,
        rpm_last: 0,
        freq_hz: 0,
        max_fan_evt_mask: 0,
        pwm_min: 0,
        pwm_max: FXP16_16_ONE,
        max_fan_pwm: FXP16_16_ONE,
        pwm_floor_offset: 0,
        level_sim: 0,
        pwm_sim: 0,
        level_current: 0,
        sample_gen: 0,
    };

    /// Kernel-object constraint (`AGENTS.md` §4): field-by-field reset duplicates `EMPTY`
    /// intentionally so LLVM never lowers `*self = Self::EMPTY` to a `memcpy`/`memset` libcall.
    pub fn reset_in_place(&mut self) {
        self.active = false;
        self.cooler_type = 0;
        self.flags = 0;
        self.tach_supported = false;
        self.tach_gpio_pin = 0xff;
        self.control_unit = CONTROL_UNIT_PWM;
        self.tach_rate = 0;
        self.gpio_pin = 0xff;
        self.pwm_source = PwmSource::ThermPwm;
        self.pwm_source_resolved = false;
        self.pwm_inverted = false;
        self.level_sim_active = false;
        self.pwm_sim_active = false;
        self.rpm_sim_active = false;
        self.rpm_valid = false;
        self.pwm_valid = false;
        self.max_fan_active = false;
        self.default_pwm_min_pct = 0;
        self.default_pwm_max_pct = 100;
        self.default_max_fan_pwm_pct = 100;
        self.default_pwm_floor_offset_pct = 0;
        self.scaling = FXP4_12_ONE;
        self.offset = 0;
        self.max_fan_min_hold_time_ms = 0;
        self.default_rpm_min = 0;
        self.default_rpm_max = 0;
        self.default_prop_gain = 0;
        self.rpm_min = 0;
        self.rpm_max = 0;
        self.prop_gain = 0;
        self.rpm_sim = 0;
        self.rpm_curr = 0;
        self.rpm_last = 0;
        self.freq_hz = 0;
        self.max_fan_evt_mask = 0;
        self.pwm_min = 0;
        self.pwm_max = FXP16_16_ONE;
        self.max_fan_pwm = FXP16_16_ONE;
        self.pwm_floor_offset = 0;
        self.level_sim = 0;
        self.pwm_sim = 0;
        self.level_current = 0;
        self.sample_gen = 0;
    }

    pub fn load_vbios_in_place(&mut self, v: &VbiosCoolerEntry) {
        let pwm_max_pct = v.pwm_max_pct.min(100);
        let pwm_min_pct = v.pwm_min_pct.min(pwm_max_pct);
        let max_fan_pwm_pct = v.max_fan_pwm_pct.min(100);
        let rpm_max = v.rpm_max.max(v.rpm_min);

        self.reset_in_place();
        self.active = v.active;
        self.cooler_type = v.cooler_type;
        self.flags = v.flags;
        self.tach_supported = v.tach_supported;
        self.tach_gpio_pin = v.tach_gpio_pin;
        self.control_unit = if v.cooler_type == COOLER_TYPE_ACTIVE_PWM_TACH_CORR {
            CONTROL_UNIT_RPM
        } else {
            CONTROL_UNIT_PWM
        };
        self.tach_rate = v.tach_rate;
        self.gpio_pin = v.gpio_pin;
        self.pwm_source = v.pwm_source;
        self.pwm_source_resolved = v.pwm_source_resolved;
        self.pwm_inverted = v.pwm_inverted;
        self.default_pwm_min_pct = pwm_min_pct;
        self.default_pwm_max_pct = pwm_max_pct;
        self.default_max_fan_pwm_pct = max_fan_pwm_pct;
        self.default_pwm_floor_offset_pct = v.pwm_floor_offset_pct;
        self.scaling = v.scaling;
        self.offset = v.offset;
        self.max_fan_min_hold_time_ms = v.max_fan_min_hold_time_ms;
        self.default_rpm_min = v.rpm_min;
        self.default_rpm_max = rpm_max;
        self.default_prop_gain = v.prop_gain;
        self.rpm_min = v.rpm_min;
        self.rpm_max = rpm_max;
        self.prop_gain = v.prop_gain;
        self.freq_hz = v.freq_hz;
        self.pwm_min = pct_to_fxp16_16(pwm_min_pct);
        self.pwm_max = pct_to_fxp16_16(pwm_max_pct);
        self.max_fan_pwm = pct_to_fxp16_16(max_fan_pwm_pct);
        self.pwm_floor_offset = pct_to_fxp16_16(v.pwm_floor_offset_pct) as i32;
    }

    /// Resets user-mutable control fields (`0x2080_c531`) back to VBIOS defaults on teardown.
    pub fn reset_controls_to_defaults(&mut self) {
        self.rpm_min = self.default_rpm_min;
        self.rpm_max = self.default_rpm_max;
        self.prop_gain = self.default_prop_gain;
        self.pwm_min = self.default_pwm_min_fxp();
        self.pwm_max = self.default_pwm_max_fxp();
        self.max_fan_pwm = self.default_max_fan_pwm_fxp();
        self.pwm_floor_offset = self.default_pwm_floor_offset_fxp();
        self.level_sim_active = false;
        self.level_sim = 0;
        self.pwm_sim_active = false;
        self.pwm_sim = 0;
        self.rpm_sim_active = false;
        self.rpm_sim = 0;
    }

    #[inline]
    pub const fn default_pwm_min_fxp(&self) -> u32 {
        pct_to_fxp16_16(self.default_pwm_min_pct)
    }

    #[inline]
    pub const fn default_pwm_max_fxp(&self) -> u32 {
        pct_to_fxp16_16(self.default_pwm_max_pct)
    }

    #[inline]
    pub const fn default_max_fan_pwm_fxp(&self) -> u32 {
        pct_to_fxp16_16(self.default_max_fan_pwm_pct)
    }

    #[inline]
    pub const fn default_pwm_floor_offset_fxp(&self) -> i32 {
        pct_to_fxp16_16(self.default_pwm_floor_offset_pct) as i32
    }

    /// True when any manual override (`levelSim`/`pwmSim`/`rpmSim`) is active (NVML `MANUAL`).
    #[inline]
    pub const fn is_manual(&self) -> bool {
        self.level_sim_active || self.pwm_sim_active || self.rpm_sim_active
    }

    /// Manual target duty in UFXP16.16 when a PWM/level override is active.
    #[inline]
    pub const fn manual_duty_fxp(&self) -> Option<u32> {
        if self.pwm_sim_active {
            Some(self.pwm_sim)
        } else if self.level_sim_active {
            Some(self.level_sim)
        } else {
            None
        }
    }

    /// Intersects requested `(pwm_min, pwm_max)` with VBIOS limits, returning `None` when disjoint.
    #[inline]
    pub const fn checked_hw_pwm_bounds_for(
        &self,
        pwm_min: u32,
        pwm_max: u32,
    ) -> Option<(u32, u32)> {
        let def_lo = self.default_pwm_min_fxp();
        let def_hi = self.default_pwm_max_fxp();
        let lo = if pwm_min > def_lo { pwm_min } else { def_lo };
        let hi = if pwm_max < def_hi { pwm_max } else { def_hi };
        if lo > hi {
            None
        } else {
            Some((lo, hi))
        }
    }

    /// Safe hardware PWM bounds `(lo, hi)` intersecting `(pwm_min, pwm_max)` with VBIOS defaults.
    #[inline]
    pub const fn safe_hw_pwm_bounds_for(&self, pwm_min: u32, pwm_max: u32) -> (u32, u32) {
        match self.checked_hw_pwm_bounds_for(pwm_min, pwm_max) {
            Some(bounds) => bounds,
            None => (self.default_pwm_min_fxp(), self.default_pwm_max_fxp()),
        }
    }

    pub const fn safe_hw_pwm_bounds(&self) -> (u32, u32) {
        self.safe_hw_pwm_bounds_for(self.pwm_min, self.pwm_max)
    }

    /// Returns live measured PWM duty when valid, or `0` when unavailable/pending.
    #[inline]
    pub const fn measured_pwm_fxp(&self) -> u32 {
        if self.pwm_valid {
            self.level_current
        } else {
            0
        }
    }

    #[inline]
    pub const fn target_level_fxp(&self) -> u32 {
        if self.level_sim_active {
            self.level_sim
        } else if self.pwm_sim_active {
            self.pwm_sim
        } else {
            self.measured_pwm_fxp()
        }
    }

    #[inline]
    pub const fn requested_pwm_fxp(&self) -> i32 {
        if self.pwm_sim_active {
            self.pwm_sim as i32
        } else if self.level_sim_active {
            self.level_sim as i32
        } else {
            self.measured_pwm_fxp() as i32
        }
    }

    /// Reads this cooler's live hardware PWM duty and tachometer RPM from BAR0.
    pub fn poll_hardware(&self, io: &mut impl RegisterIo) -> LiveCoolerSample {
        if !self.active {
            return LiveCoolerSample::EMPTY;
        }
        poll_cooler_hardware(
            io,
            self.pwm_source,
            self.pwm_source_resolved,
            self.pwm_inverted,
            self.tach_supported,
            self.tach_rate,
            self.max_fan_evt_mask,
        )
    }

    /// Updates cached live readings from a [`LiveCoolerSample`].
    pub fn apply_live_sample(&mut self, sample: LiveCoolerSample) {
        if sample.rpm_valid {
            self.rpm_last = self.rpm_curr;
            self.rpm_curr = sample.rpm_curr.min(u32::from(u16::MAX)) as u16;
            self.rpm_valid = true;
        } else {
            self.rpm_valid = false;
        }
        if sample.pwm_valid {
            self.level_current = sample.level_current.min(FXP16_16_ONE);
            self.pwm_valid = true;
        } else {
            self.level_current = 0;
            self.pwm_valid = false;
        }
        self.max_fan_active = sample.max_fan_active;
    }

    /// Synchronizes cached live readings and captured RPM history (`rpm_curr`, `rpm_last`) from
    /// the runtime slot's [`CoolerSampleHistory`].
    ///
    /// Preserves real consecutive hardware RPM history both when callers skip polls (copying the
    /// slot's captured `rpm_curr` and `rpm_last` directly) and when callers query `GET_STATUS`
    /// repeatedly on the same cached sample (`hist.sample_gen == self.sample_gen` is a no-op).
    pub fn apply_sample_history(&mut self, hist: CoolerSampleHistory) {
        if hist.sample_gen == 0 || hist.sample_gen == self.sample_gen {
            return;
        }
        self.sample_gen = hist.sample_gen;
        self.rpm_curr = hist.rpm_curr;
        self.rpm_last = hist.rpm_last;
        self.rpm_valid = hist.sample.rpm_valid;
        if hist.sample.pwm_valid {
            self.level_current = hist.sample.level_current.min(FXP16_16_ONE);
            self.pwm_valid = true;
        } else {
            self.level_current = 0;
            self.pwm_valid = false;
        }
        self.max_fan_active = hist.sample.max_fan_active;
    }
}

/// Per-policy runtime + VBIOS default state (stored in heap-allocated `GpuTable::fans`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyState {
    pub active: bool,
    pub policy_type: u8,
    pub cooler_idx: u8,
    pub use_pwm: bool,
    pub fan_stop_supported: bool,
    pub therm_ch_idx: u8,
    pub fan_stop_pwr_topology_idx: u8,
    pub sampling_period_ms: u16,
    pub fan_stop_power_min_hold_time_ms: u16,
    pub default_ctrl: PolicyControlParams,
    pub ctrl: PolicyControlParams,
}

impl PolicyState {
    pub const EMPTY: Self = Self {
        active: false,
        policy_type: 0,
        cooler_idx: 0xff,
        use_pwm: true,
        fan_stop_supported: false,
        therm_ch_idx: 0xff,
        fan_stop_pwr_topology_idx: 0xff,
        sampling_period_ms: 100,
        fan_stop_power_min_hold_time_ms: 0,
        default_ctrl: PolicyControlParams::EMPTY,
        ctrl: PolicyControlParams::EMPTY,
    };

    /// Kernel-object constraint (`AGENTS.md` §4): field-by-field reset duplicates `EMPTY`
    /// intentionally so LLVM never lowers `*self = Self::EMPTY` to a `memcpy`/`memset` libcall.
    pub fn reset_in_place(&mut self) {
        self.active = false;
        self.policy_type = 0;
        self.cooler_idx = 0xff;
        self.use_pwm = true;
        self.fan_stop_supported = false;
        self.therm_ch_idx = 0xff;
        self.fan_stop_pwr_topology_idx = 0xff;
        self.sampling_period_ms = 100;
        self.fan_stop_power_min_hold_time_ms = 0;
        self.default_ctrl.reset_in_place();
        self.ctrl.reset_in_place();
    }

    pub fn load_vbios_in_place(&mut self, v: &VbiosPolicyEntry) {
        // Stock `580.178.04` `_nv027115rm` (`fanPolicySanityCheck_SUPER`) rejects
        // `samplingPeriodms == 0` (`NV_ERR_INVALID_STATE`) rather than substituting a 100 ms default.
        if !v.active || v.sampling_period_ms == 0 {
            self.reset_in_place();
            return;
        }
        self.active = true;
        self.policy_type = v.policy_type;
        self.cooler_idx = v.cooler_idx;
        self.use_pwm = v.use_pwm;
        self.fan_stop_supported = v.fan_stop_supported;
        self.therm_ch_idx = v.therm_ch_idx;
        self.fan_stop_pwr_topology_idx = v.fan_stop_pwr_topology_idx;
        self.sampling_period_ms = v.sampling_period_ms;
        self.fan_stop_power_min_hold_time_ms = v.fan_stop_power_min_hold_time_ms;
        self.default_ctrl.copy_from_in_place(&v.ctrl);
        self.ctrl.copy_from_in_place(&v.ctrl);
    }
}

#[inline]
const fn sanitize_policy_idx(idx: u8, policy_mask: u32) -> u8 {
    if idx != 0xff && ((idx as usize) >= MAX_FAN_SLOTS || (policy_mask & (1u32 << idx)) == 0) {
        0xff
    } else {
        idx
    }
}

/// Per-GPU `OBJFAN` 2.0/3.0 cooler and policy state (stored in `GpuTable::fans` in `rmapi/system.rs`).
///
/// Defaults to **inactive** (matching passive datacenter boards such as Tesla V100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanCoolerState {
    pub cooler_idx: [u8; COOLER_IDX_SLOTS],
    pub coolers: [CoolerState; MAX_FAN_SLOTS],
    pub acoustic_policy_idx: u8,
    pub memory_policy_idx: u8,
    pub policies: [PolicyState; MAX_FAN_SLOTS],
}

impl Default for FanCoolerState {
    fn default() -> Self {
        Self::new()
    }
}

impl FanCoolerState {
    /// Shared immutable passive board instance (`OBJFAN+0x139 == 0`).
    pub const PASSIVE: Self = Self::new();

    /// Passive board state (`OBJFAN+0x139 == 0`): no active fan coolers or policies.
    pub const fn new() -> Self {
        Self {
            cooler_idx: [0xff; COOLER_IDX_SLOTS],
            coolers: [CoolerState::EMPTY; MAX_FAN_SLOTS],
            acoustic_policy_idx: 0xff,
            memory_policy_idx: 0xff,
            policies: [PolicyState::EMPTY; MAX_FAN_SLOTS],
        }
    }

    /// Returns true for active-fan Volta GV100 workstation/desktop PCI IDs
    /// (Quadro GV100 `10de:1dba` and TITAN V `10de:1d81`).
    /// Keep in sync with `nv_rs_hwmon_has_fan_for` in `kernel-open/nvidia/hwmon_adapter.c`.
    pub const fn is_active_gv100_pci_id(boot0: u32, pci_device_id: u32) -> bool {
        let arch = (((boot0 >> 3) & 0x20) | ((boot0 >> 24) & 0x1f)) << 4;
        let imp = (boot0 >> 20) & 0xf;
        let vendor = pci_device_id & 0xffff;
        let device = pci_device_id >> 16;
        arch == 0x140 && imp == 0 && vendor == 0x10de && (device == 0x1dba || device == 0x1d81)
    }

    /// Initializes `self` in place with the safe baseline radial-blower profile for active
    /// GV100 workstation SKUs (`0x1dba`/`0x1d81`) before VBIOS BIT `'P'` `0x58`/`0x5c` capture.
    #[inline(never)]
    pub fn init_gv100_workstation_default(&mut self) {
        self.clear();
        self.cooler_idx[0] = 0;
        let c = &mut self.coolers[0];
        c.active = true;
        c.cooler_type = COOLER_TYPE_ACTIVE_PWM_TACH_CORR;
        c.tach_supported = true;
        c.control_unit = CONTROL_UNIT_RPM;
        c.tach_rate = 2;
        c.pwm_source = PwmSource::ThermPwm;
        c.default_pwm_min_pct = 30;
        c.default_pwm_max_pct = 100;
        c.default_max_fan_pwm_pct = 100;
        c.default_rpm_min = 1_000;
        c.default_rpm_max = 4_800;
        c.default_prop_gain = 100;
        c.rpm_min = 1_000;
        c.rpm_max = 4_800;
        c.prop_gain = 100;
        c.freq_hz = 25_000;
        c.pwm_min = pct_to_fxp16_16(30);
        c.pwm_max = FXP16_16_ONE;
        c.max_fan_pwm = FXP16_16_ONE;

        let p = &mut self.policies[0];
        p.active = true;
        p.policy_type = POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM;
        p.cooler_idx = 0;
        p.sampling_period_ms = 100;
        p.use_pwm = true;
        p.therm_ch_idx = 0xff;
    }

    /// Convenience constructor for host tests.
    pub fn gv100_workstation_default() -> Self {
        let mut s = Self::new();
        s.init_gv100_workstation_default();
        s
    }

    /// Snapshots user-mutable `0x2080_c531` cooler controls in place (no `memcpy` libcall).
    pub fn save_cooler_controls_into(&self, out: &mut [CoolerControlBackup; MAX_FAN_SLOTS]) {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let c = &self.coolers[i];
            let b = &mut out[i];
            b.rpm_min = c.rpm_min;
            b.rpm_max = c.rpm_max;
            b.prop_gain = c.prop_gain;
            b.rpm_sim = c.rpm_sim;
            b.pwm_min = c.pwm_min;
            b.pwm_max = c.pwm_max;
            b.max_fan_pwm = c.max_fan_pwm;
            b.pwm_floor_offset = c.pwm_floor_offset;
            b.level_sim = c.level_sim;
            b.pwm_sim = c.pwm_sim;
            b.level_sim_active = c.level_sim_active;
            b.pwm_sim_active = c.pwm_sim_active;
            b.rpm_sim_active = c.rpm_sim_active;
            i += 1;
        }
    }

    /// Restores user-mutable `0x2080_c531` cooler controls from `backup` on hardware write error.
    pub fn restore_cooler_controls(&mut self, backup: &[CoolerControlBackup; MAX_FAN_SLOTS]) {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let b = &backup[i];
            let c = &mut self.coolers[i];
            c.rpm_min = b.rpm_min;
            c.rpm_max = b.rpm_max;
            c.prop_gain = b.prop_gain;
            c.rpm_sim = b.rpm_sim;
            c.pwm_min = b.pwm_min;
            c.pwm_max = b.pwm_max;
            c.max_fan_pwm = b.max_fan_pwm;
            c.pwm_floor_offset = b.pwm_floor_offset;
            c.level_sim = b.level_sim;
            c.pwm_sim = b.pwm_sim;
            c.level_sim_active = b.level_sim_active;
            c.pwm_sim_active = b.pwm_sim_active;
            c.rpm_sim_active = b.rpm_sim_active;
            i += 1;
        }
    }

    /// Replaces this GPU's fan tables in place with a parsed VBIOS BIT `'P'` `0x58`/`0x5c` config.
    #[inline(never)]
    pub fn apply_vbios_config(&mut self, cfg: &VbiosFanConfig) {
        self.clear();
        let mut k = 0;
        while k < COOLER_IDX_SLOTS {
            self.cooler_idx[k] = cfg.cooler_idx[k];
            k += 1;
        }
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if cfg.coolers[i].active {
                self.coolers[i].load_vbios_in_place(&cfg.coolers[i]);
            }
            if cfg.policies[i].active && cfg.policies[i].sampling_period_ms != 0 {
                self.policies[i].load_vbios_in_place(&cfg.policies[i]);
            }
            i += 1;
        }
        let policy_mask = self.policy_mask();
        if self.cooler_mask() == 0 || policy_mask == 0 {
            self.clear();
            return;
        }
        self.acoustic_policy_idx = sanitize_policy_idx(cfg.acoustic_policy_idx, policy_mask);
        self.memory_policy_idx = sanitize_policy_idx(cfg.memory_policy_idx, policy_mask);
    }

    /// Marks the board passive (no active coolers or policies) in place.
    #[inline(never)]
    pub fn clear(&mut self) {
        let mut k = 0;
        while k < COOLER_IDX_SLOTS {
            self.cooler_idx[k] = 0xff;
            k += 1;
        }
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            self.coolers[i].reset_in_place();
            self.policies[i].reset_in_place();
            i += 1;
        }
        self.acoustic_policy_idx = 0xff;
        self.memory_policy_idx = 0xff;
    }

    /// Bitmask of active coolers (`OBJFAN` cooler `BOARDOBJGRP` mask).
    pub const fn cooler_mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.coolers[i].active {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    }

    /// Bitmask of active policies (`OBJFAN` policy `BOARDOBJGRP` mask).
    pub const fn policy_mask(&self) -> u32 {
        let mut mask = 0u32;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.policies[i].active {
                mask |= 1u32 << i;
            }
            i += 1;
        }
        mask
    }

    /// True when both active coolers and active policies are present (`OBJFAN+0x139 != 0`, `_nv027163rm`).
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.cooler_mask() != 0 && self.policy_mask() != 0
    }

    /// Index of the primary (lowest-index) active cooler, if any.
    pub const fn primary_cooler_index(&self) -> Option<usize> {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.coolers[i].active {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Polls all active coolers from BAR0 and updates cached live telemetry.
    pub fn poll_hardware(&mut self, io: &mut impl RegisterIo) {
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.coolers[i].active {
                let sample = self.coolers[i].poll_hardware(io);
                self.coolers[i].apply_live_sample(sample);
            }
            i += 1;
        }
    }

    /// Extracts primary cooler `(rpm, pwm_0_255, pwm_enable, rpm_valid, pwm_valid)` for `hwmon`,
    /// emitting `pwm_enable = 0` (`-ENODATA`) when `unconfirmed_mode_mask` marks the primary
    /// cooler's hardware mode as unconfirmed (`1` = manual override, `2` = automatic control).
    pub const fn hwmon_snapshot_with_unconfirmed(
        &self,
        unconfirmed_mode_mask: u32,
    ) -> Option<(u32, u32, u32, bool, bool)> {
        if !self.is_active() {
            return None;
        }
        let Some(idx) = self.primary_cooler_index() else {
            return None;
        };
        let c = &self.coolers[idx];
        Some(hwmon_snapshot_from_mode(
            c.rpm_curr as u32,
            c.level_current,
            c.is_manual(),
            (unconfirmed_mode_mask & (1u32 << idx)) != 0,
            c.tach_supported,
            c.rpm_valid,
            c.pwm_valid,
        ))
    }

    /// Extracts primary cooler `(rpm, pwm_0_255, pwm_enable, rpm_valid, pwm_valid)` for `hwmon`.
    /// `pwm_enable` uses Linux standard values: `1` = manual override, `2` = automatic control.
    pub const fn hwmon_snapshot(&self) -> Option<(u32, u32, u32, bool, bool)> {
        self.hwmon_snapshot_with_unconfirmed(0)
    }

    /// `0x2080_852e` (`NV2080_CTRL_CMD_FAN_COOLER_GET_INFO`, `_nv057638rm`, 528 B / R620 1432 B).
    #[inline(never)]
    pub fn encode_cooler_info(&self, params: &mut [u8]) -> NvStatus {
        let is_r620 = match params.len() {
            SIZE_580_COOLER_INFO => false,
            SIZE_620_COOLER_INFO => true,
            _ => return status::INVALID_PARAM_STRUCT,
        };
        zero(params);
        if !self.is_active() {
            return status::OK;
        }
        let mask = self.cooler_mask();
        params[0] = 1; // BOARDOBJGRP_TYPE_E32
        put_u32(params, 0x04, mask);
        let (entry_base, entry_stride, payload_shift) = if is_r620 {
            put_u32(params, 0x0c, mask);
            let mut k = 0;
            while k < COOLER_IDX_SLOTS {
                params[0x10 + k] = self.cooler_idx[k];
                k += 1;
            }
            put_u32(params, 0x14, 1);
            (0x18usize, 0x58usize, 8usize)
        } else {
            put_u32(params, 0x08, mask);
            let mut k = 0;
            while k < COOLER_IDX_SLOTS {
                params[0x0c + k] = self.cooler_idx[k];
                k += 1;
            }
            (0x10usize, 0x20usize, 4usize)
        };
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.coolers[i].active {
                let c = &self.coolers[i];
                let base = entry_base + i * entry_stride;
                let p = base + payload_shift - 4;
                params[base] = c.cooler_type;
                put_u32(params, p + 0x04, u32::from(c.flags));
                params[p + 0x08] = u8::from(c.tach_supported);
                params[p + 0x09] = c.tach_gpio_pin;
                params[p + 0x0a] = c.control_unit;
                params[p + 0x0b] = c.tach_rate;
                put_u16(params, p + 0x0c, c.scaling);
                put_u16(params, p + 0x0e, c.offset);
                put_u32(params, p + 0x10, u32::from(c.gpio_pin));
                put_u32(params, p + 0x14, c.freq_hz);
                put_u32(params, p + 0x18, c.max_fan_evt_mask);
                put_u16(params, p + 0x1c, c.max_fan_min_hold_time_ms);
            }
            i += 1;
        }
        status::OK
    }

    /// `0x2080_852f` (`NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS`, `_nv057639rm`, 776 B / R620 844 B).
    #[inline(never)]
    pub fn encode_cooler_status(&self, params: &mut [u8]) -> NvStatus {
        let is_r620 = match params.len() {
            SIZE_580_COOLER_STATUS => false,
            SIZE_620_COOLER_STATUS => true,
            _ => return status::INVALID_PARAM_STRUCT,
        };
        if !self.is_active() {
            return status::NOT_SUPPORTED;
        }
        let active_mask = self.cooler_mask();
        let req_mask = get_u32(params, 0x04);
        if (req_mask & !active_mask) != 0 {
            return status::INVALID_ARGUMENT;
        }
        zero(params);
        params[0] = 1;
        put_u32(params, 0x04, req_mask);
        let (entry_base, entry_stride, payload_shift) = if is_r620 {
            (0x0cusize, 0x34usize, 8usize)
        } else {
            (0x08usize, 0x30usize, 4usize)
        };
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let c = &self.coolers[i];
                let base = entry_base + i * entry_stride;
                let p = base + payload_shift - 4;
                let rpm_target = if c.rpm_sim_active {
                    u32::from(c.rpm_sim)
                } else {
                    u32::from(c.rpm_curr)
                };
                let measured_pwm = c.measured_pwm_fxp();
                // Stock `_nv013269rm` (`0x4661b6..0x46629d`): `CONTROL_UNIT_RPM` always keeps
                // `levelMin`/`levelMax`/`levelCurrent`/`levelTarget` in RPM ratio units (zero when
                // RPM is unavailable or `rpm_max == 0`) while `pwmCurrent`/`pwmRequested`/`pwmActual`
                // continue to report PWM duty independently (with unavailable/pending PWM encoded
                // as `0` rather than stale cached duty, while manual `pwmRequested` stays intact).
                let (level_min, level_max, level_curr, level_target) =
                    if c.control_unit == CONTROL_UNIT_RPM {
                        if c.rpm_max > 0 {
                            let denom = u32::from(c.rpm_max);
                            (
                                rpm_ratio_fxp16_16(u32::from(c.rpm_min), denom),
                                FXP16_16_ONE,
                                if c.rpm_valid {
                                    rpm_ratio_fxp16_16(u32::from(c.rpm_curr), denom)
                                } else {
                                    0
                                },
                                if c.rpm_valid || c.rpm_sim_active {
                                    rpm_ratio_fxp16_16(rpm_target, denom)
                                } else {
                                    0
                                },
                            )
                        } else {
                            (0, 0, 0, 0)
                        }
                    } else {
                        (c.pwm_min, c.pwm_max, measured_pwm, c.target_level_fxp())
                    };
                params[base] = c.cooler_type;
                put_u32(params, p + 0x04, u32::from(c.rpm_curr));
                put_u32(params, p + 0x08, level_min);
                put_u32(params, p + 0x0c, level_max);
                put_u32(params, p + 0x10, level_curr);
                put_u32(params, p + 0x14, level_target);
                put_u32(params, p + 0x18, measured_pwm);
                put_u32(params, p + 0x1c, c.requested_pwm_fxp() as u32);
                params[p + 0x20] = u8::from(c.max_fan_active);
                put_u32(params, p + 0x24, measured_pwm);
                put_u32(params, p + 0x28, rpm_target);
                put_u32(params, p + 0x2c, u32::from(c.rpm_last));
            }
            i += 1;
        }
        status::OK
    }

    /// `0x2080_8530` (`NV2080_CTRL_CMD_FAN_COOLER_GET_CONTROL`, `_nv057637rm`, 912 B).
    #[inline(never)]
    pub fn encode_cooler_control(&self, params: &mut [u8]) -> NvStatus {
        if params.len() != SIZE_580_COOLER_CONTROL {
            return status::INVALID_PARAM_STRUCT;
        }
        if !self.is_active() {
            return status::NOT_SUPPORTED;
        }
        let active_mask = self.cooler_mask();
        let req_mask = select_control_mask(params);
        if (req_mask & !active_mask) != 0 {
            return status::INVALID_ARGUMENT;
        }
        let use_default = params[0x0c] != 0;
        zero(params);
        params[0] = 1;
        put_u32(params, 0x04, req_mask);
        put_u32(params, 0x08, req_mask);
        params[0x0c] = u8::from(use_default);
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let c = &self.coolers[i];
                let e = 0x10 + i * 0x38;
                params[e] = c.cooler_type;
                if use_default {
                    put_u32(params, e + 0x04, u32::from(c.default_rpm_min));
                    put_u32(params, e + 0x08, u32::from(c.default_rpm_max));
                    put_u32(params, e + 0x14, c.default_pwm_min_fxp());
                    put_u32(params, e + 0x18, c.default_pwm_max_fxp());
                    put_u32(params, e + 0x24, c.default_max_fan_pwm_fxp());
                    // Stock `_nv013270rm`: `+0x28` = `propGain` (`SFXP16.16`), `+0x2c` = `pwmFloorLimitOffset`.
                    put_u32(params, e + 0x28, u32::from(c.default_prop_gain));
                    put_u32(params, e + 0x2c, c.default_pwm_floor_offset_fxp() as u32);
                } else {
                    put_u32(params, e + 0x04, u32::from(c.rpm_min));
                    put_u32(params, e + 0x08, u32::from(c.rpm_max));
                    params[e + 0x0c] = u8::from(c.level_sim_active);
                    put_u32(params, e + 0x10, c.level_sim);
                    put_u32(params, e + 0x14, c.pwm_min);
                    put_u32(params, e + 0x18, c.pwm_max);
                    params[e + 0x1c] = u8::from(c.pwm_sim_active);
                    put_u32(params, e + 0x20, c.pwm_sim);
                    put_u32(params, e + 0x24, c.max_fan_pwm);
                    put_u32(params, e + 0x28, u32::from(c.prop_gain));
                    put_u32(params, e + 0x2c, c.pwm_floor_offset as u32);
                    params[e + 0x30] = u8::from(c.rpm_sim_active);
                    put_u32(params, e + 0x34, u32::from(c.rpm_sim));
                }
            }
            i += 1;
        }
        status::OK
    }

    /// `0x2080_c531` (`NV2080_CTRL_CMD_FAN_COOLER_SET_CONTROL`, `_nv057640rm`, 912 B).
    ///
    /// Validates every requested cooler entry before mutating any state so a malformed
    /// entry cannot leave an earlier cooler partially updated.
    #[inline(never)]
    pub fn apply_cooler_control(&mut self, params: &[u8]) -> NvStatus {
        if params.len() != SIZE_580_COOLER_CONTROL {
            return status::INVALID_PARAM_STRUCT;
        }
        if !self.is_active() {
            return status::NOT_SUPPORTED;
        }
        let active_mask = self.cooler_mask();
        let req_mask = select_control_mask(params);
        if (req_mask & !active_mask) != 0 {
            return status::INVALID_ARGUMENT;
        }
        // Phase 1: validate every selected entry.
        let mut target_mask = 0u32;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let c = &self.coolers[i];
                let e = 0x10 + i * 0x38;
                let ty = params[e];
                if ty != 0 && ty != c.cooler_type {
                    return status::INVALID_ARGUMENT;
                }
                let rpm_min = get_u32(params, e + 0x04);
                let rpm_max = get_u32(params, e + 0x08);
                let b_level_sim = params[e + 0x0c] != 0;
                let level_sim = get_u32(params, e + 0x10);
                let pwm_min = get_u32(params, e + 0x14);
                let pwm_max = get_u32(params, e + 0x18);
                let b_pwm_sim = params[e + 0x1c] != 0;
                let pwm_sim = get_u32(params, e + 0x20);
                let max_fan_pwm = get_u32(params, e + 0x24);
                // Stock `_nv013271rm`: `+0x28` = `propGain` (`SFXP16.16`), `+0x2c` = `pwmFloorLimitOffset`.
                let prop_gain = get_u32(params, e + 0x28);
                let pwm_floor_offset = get_u32(params, e + 0x2c) as i32;
                let b_rpm_sim = params[e + 0x30] != 0;
                let rpm_sim = get_u32(params, e + 0x34);
                if rpm_min > rpm_max
                    || rpm_max > u32::from(u16::MAX)
                    || pwm_min > pwm_max
                    || pwm_max > FXP16_16_ONE
                    || max_fan_pwm > FXP16_16_ONE
                    || prop_gain > u32::from(u16::MAX)
                    || (b_level_sim && level_sim > FXP16_16_ONE)
                    || (b_pwm_sim && pwm_sim > FXP16_16_ONE)
                    || (b_rpm_sim && rpm_sim > u32::from(u16::MAX))
                {
                    return status::INVALID_ARGUMENT;
                }
                // Reject mutations to cooler parameters that the host runtime does not push to
                // hardware (PMU loop/limit params, RPM simulation, inactive sim targets, or
                // AUTO-mode pwmMin/pwmMax changes outside returning to VBIOS defaults) so
                // SET_CONTROL never reports NV_OK for a software-only cache edit.
                let unapplied_changed = rpm_min != u32::from(c.rpm_min)
                    || rpm_max != u32::from(c.rpm_max)
                    || max_fan_pwm != c.max_fan_pwm
                    || prop_gain != u32::from(c.prop_gain)
                    || pwm_floor_offset != c.pwm_floor_offset
                    || b_rpm_sim
                    || rpm_sim != u32::from(c.rpm_sim)
                    || (b_pwm_sim && b_level_sim)
                    || (!b_level_sim
                        && if c.level_sim_active {
                            level_sim != 0 && level_sim != c.level_sim
                        } else {
                            level_sim != c.level_sim
                        })
                    || (!b_pwm_sim
                        && if c.pwm_sim_active {
                            pwm_sim != 0 && pwm_sim != c.pwm_sim
                        } else {
                            pwm_sim != c.pwm_sim
                        })
                    || (!b_pwm_sim
                        && !b_level_sim
                        && (pwm_min != c.pwm_min || pwm_max != c.pwm_max)
                        && !(c.is_manual()
                            && pwm_min == c.default_pwm_min_fxp()
                            && pwm_max == c.default_pwm_max_fxp()));
                if unapplied_changed {
                    return status::NOT_SUPPORTED;
                }
                if b_pwm_sim || b_level_sim {
                    if !c.pwm_source_resolved {
                        return status::NOT_SUPPORTED;
                    }
                    if c.checked_hw_pwm_bounds_for(pwm_min, pwm_max).is_none() {
                        return status::INVALID_ARGUMENT;
                    }
                    target_mask |= 1u32 << i;
                }
            }
            i += 1;
        }
        let mut other_manual = 0u32;
        let mut k = 0;
        while k < MAX_FAN_SLOTS {
            let bit = 1u32 << k;
            if (req_mask & bit) == 0
                && self.coolers[k].active
                && self.coolers[k].manual_duty_fxp().is_some()
            {
                other_manual |= bit;
            }
            k += 1;
        }
        if self.has_shared_pwm_source_conflict(target_mask, target_mask, other_manual) {
            return status::INVALID_ARGUMENT;
        }
        // Phase 2: apply validated hardware-backed control state (unapplied PMU fields are
        // guaranteed unchanged by Phase 1).
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let c = &mut self.coolers[i];
                let e = 0x10 + i * 0x38;
                let b_level_sim = params[e + 0x0c] != 0;
                let b_pwm_sim = params[e + 0x1c] != 0;
                c.level_sim_active = b_level_sim;
                c.level_sim = if b_level_sim {
                    get_u32(params, e + 0x10)
                } else {
                    0
                };
                c.pwm_min = get_u32(params, e + 0x14);
                c.pwm_max = get_u32(params, e + 0x18);
                c.pwm_sim_active = b_pwm_sim;
                c.pwm_sim = if b_pwm_sim {
                    get_u32(params, e + 0x20)
                } else {
                    0
                };
            }
            i += 1;
        }
        status::OK
    }

    /// Returns `true` if `write_mask` (`selected_target_pwm_mask | selected_restore_mask`)
    /// targets two active coolers sharing a resolved `PwmSource`, or if a requested manual
    /// override in `target_mask` shares a resolved `PwmSource` with another cooler already
    /// holding an active hardware override in `prev_hw_applied`.
    pub fn has_shared_pwm_source_conflict(
        &self,
        target_mask: u32,
        write_mask: u32,
        prev_hw_applied: u32,
    ) -> bool {
        self.has_shared_pwm_source_conflict_with_recovery(
            target_mask,
            write_mask,
            prev_hw_applied,
            &FanOverrideRecovery::EMPTY,
            None,
        )
    }

    /// Like [`has_shared_pwm_source_conflict`], also considering verified PWM sources retained in
    /// `recovery` for coolers whose live discovery transiently failed or resolved to a different
    /// PWM source while a prior override is still active.
    pub fn has_shared_pwm_source_conflict_with_recovery(
        &self,
        target_mask: u32,
        write_mask: u32,
        prev_hw_applied: u32,
        recovery: &FanOverrideRecovery,
        current_device: Option<FanDeviceIdentity>,
    ) -> bool {
        let retained_src = |idx: usize| -> Option<PwmSource> {
            if (prev_hw_applied & (1u32 << idx)) == 0 {
                return None;
            }
            recovery.saved[idx]
                .filter(|r| r.matches_device(current_device, recovery.binding_gen))
                .map(|r| r.pwm_source)
        };
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            let bit_i = 1u32 << i;
            let ci = &self.coolers[i];
            if (write_mask & bit_i) != 0 {
                let eff_i = recovery
                    .effective_target(
                        i,
                        ci.active && ci.pwm_source_resolved,
                        ci.pwm_source,
                        ci.pwm_inverted,
                        current_device,
                    )
                    .map(|(s, _)| s);
                let ret_i = retained_src(i);
                let mut j = 0;
                while j < MAX_FAN_SLOTS {
                    let bit_j = 1u32 << j;
                    let cj = &self.coolers[j];
                    if j != i
                        && ((write_mask & bit_j) != 0
                            || ((target_mask & bit_i) != 0 && (prev_hw_applied & bit_j) != 0))
                    {
                        let eff_j = recovery
                            .effective_target(
                                j,
                                cj.active && cj.pwm_source_resolved,
                                cj.pwm_source,
                                cj.pwm_inverted,
                                current_device,
                            )
                            .map(|(s, _)| s);
                        let ret_j = retained_src(j);
                        let conflict = [eff_i, ret_i]
                            .into_iter()
                            .flatten()
                            .any(|si| [eff_j, ret_j].into_iter().flatten().any(|sj| si == sj));
                        if conflict {
                            return true;
                        }
                    }
                    j += 1;
                }
            }
            i += 1;
        }
        false
    }

    /// `0x2080_8532` (`NV2080_CTRL_CMD_FAN_POLICY_GET_INFO`, `_nv057644rm`, 336 B).
    #[inline(never)]
    pub fn encode_policy_info(&self, params: &mut [u8]) -> NvStatus {
        if params.len() != SIZE_580_POLICY_INFO {
            return status::INVALID_PARAM_STRUCT;
        }
        zero(params);
        if !self.is_active() {
            return status::OK;
        }
        let mask = self.policy_mask();
        params[0] = 1;
        put_u32(params, 0x04, mask);
        put_u32(params, 0x08, mask);
        params[0x0c] = 1; // version 1
        params[0x0d] = self.acoustic_policy_idx;
        params[0x0e] = self.memory_policy_idx;
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if self.policies[i].active {
                let p = &self.policies[i];
                let e = 0x10 + i * 0x14;
                // Verified against `_nv027107rm` (`e + 0x01`), `_nv027108rm` (`e + 0x04..0x08`),
                // and `_nv027100rm` (`e + 0x09..0x0f`).
                params[e] = p.policy_type;
                params[e + 0x01] = p.therm_ch_idx;
                params[e + 0x04] = p.cooler_idx;
                put_u16(params, e + 0x06, p.sampling_period_ms);
                params[e + 0x09] = u8::from(p.use_pwm);
                params[e + 0x0a] = u8::from(p.fan_stop_supported);
                params[e + 0x0b] = u8::from(p.ctrl.fan_stop_enable);
                put_u16(params, e + 0x0c, p.fan_stop_power_min_hold_time_ms);
                params[e + 0x0e] = p.fan_stop_pwr_topology_idx;
            }
            i += 1;
        }
        status::OK
    }

    /// `0x2080_8533` (`NV2080_CTRL_CMD_FAN_POLICY_GET_STATUS`, `_nv057645rm`, 584 B).
    #[inline(never)]
    pub fn encode_policy_status(
        &self,
        temp_celsius: i32,
        live_power_mw: u32,
        params: &mut [u8],
    ) -> NvStatus {
        if params.len() != SIZE_580_POLICY_STATUS {
            return status::INVALID_PARAM_STRUCT;
        }
        if !self.is_active() {
            return status::NOT_SUPPORTED;
        }
        let active_mask = self.policy_mask();
        let req_mask = get_u32(params, 0x04);
        if (req_mask & !active_mask) != 0 {
            return status::INVALID_ARGUMENT;
        }
        zero(params);
        params[0] = 1;
        put_u32(params, 0x04, req_mask);
        let tj_s24_8 = if temp_celsius > 0 {
            (temp_celsius << 8) as u32
        } else {
            0
        };
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let p = &self.policies[i];
                let c = usize::from(p.cooler_idx);
                let cooler =
                    (c < MAX_FAN_SLOTS && self.coolers[c].active).then_some(&self.coolers[c]);
                let e = 0x08 + i * 0x24;
                params[e] = p.policy_type;
                put_u32(params, e + 0x08, tj_s24_8);
                put_u32(params, e + 0x0c, tj_s24_8);
                if p.use_pwm {
                    put_u32(
                        params,
                        e + 0x10,
                        cooler.map_or(0, CoolerState::measured_pwm_fxp),
                    );
                } else {
                    put_u32(
                        params,
                        e + 0x14,
                        cooler.map_or(0, |c| u32::from(c.rpm_curr)),
                    );
                }
                put_u32(params, e + 0x1c, live_power_mw);
                let stopped = p.ctrl.fan_stop_enable
                    && cooler.is_some_and(|c| {
                        c.pwm_valid && c.rpm_valid && c.level_current == 0 && c.rpm_curr == 0
                    });
                params[e + 0x20] = u8::from(stopped);
            }
            i += 1;
        }
        status::OK
    }

    /// `0x2080_8534` (`NV2080_CTRL_CMD_FAN_POLICY_GET_CONTROL`, `_nv057643rm`, 1488 B).
    #[inline(never)]
    pub fn encode_policy_control(&self, params: &mut [u8]) -> NvStatus {
        if params.len() != SIZE_580_POLICY_CONTROL {
            return status::INVALID_PARAM_STRUCT;
        }
        if !self.is_active() {
            return status::NOT_SUPPORTED;
        }
        let active_mask = self.policy_mask();
        let req_mask = select_control_mask(params);
        if (req_mask & !active_mask) != 0 {
            return status::INVALID_ARGUMENT;
        }
        let use_default = params[0x0c] != 0;
        zero(params);
        params[0] = 1;
        put_u32(params, 0x04, req_mask);
        put_u32(params, 0x08, req_mask);
        params[0x0c] = u8::from(use_default);
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let p = &self.policies[i];
                let ctrl = if use_default {
                    &p.default_ctrl
                } else {
                    &p.ctrl
                };
                let e = 0x10 + i * 0x5c;
                // Verified against `_nv027097rm` (`0x46a328..0x46a3aa`, `%rbx = e + 0x04`).
                params[e] = p.policy_type;
                put_u32(params, e + 0x08, ctrl.iir_gain_min);
                put_u32(params, e + 0x0c, ctrl.iir_gain_max);
                put_u32(params, e + 0x10, ctrl.iir_gain_short_term);
                params[e + 0x14] = ctrl.iir_filter_power;
                params[e + 0x15] = ctrl.iir_long_term_sampling_ratio;
                put_u32(params, e + 0x18, ctrl.iir_filter_lower_hysteresis);
                put_u32(params, e + 0x1c, ctrl.iir_filter_upper_hysteresis);
                let mut k = 0;
                while k < 3 {
                    let pt = e + 0x20 + k * 0x0c;
                    put_u32(params, pt, ctrl.curve_tj[k]);
                    put_u32(params, pt + 0x04, ctrl.curve_pwm[k]);
                    put_u32(params, pt + 0x08, ctrl.curve_rpm[k]);
                    k += 1;
                }
                params[e + 0x44] = u8::from(ctrl.fan_stop_enable);
                put_u32(params, e + 0x48, ctrl.fan_stop_lower_limit);
                put_u32(params, e + 0x4c, ctrl.fan_stop_upper_limit);
                put_u32(params, e + 0x50, ctrl.fan_stop_lower_hysteresis);
                put_u32(params, e + 0x54, ctrl.fan_stop_upper_hysteresis);
                put_u32(params, e + 0x58, ctrl.fan_stop_iir_gain_power);
            }
            i += 1;
        }
        status::OK
    }

    /// `0x2080_c535` (`NV2080_CTRL_CMD_FAN_POLICY_SET_CONTROL`, `_nv057646rm`, 1488 B).
    #[inline(never)]
    pub fn apply_policy_control(&mut self, params: &[u8]) -> NvStatus {
        if params.len() != SIZE_580_POLICY_CONTROL {
            return status::INVALID_PARAM_STRUCT;
        }
        if !self.is_active() {
            return status::NOT_SUPPORTED;
        }
        let active_mask = self.policy_mask();
        let req_mask = select_control_mask(params);
        if (req_mask & !active_mask) != 0 {
            return status::INVALID_ARGUMENT;
        }
        // Phase 1: validate every selected policy entry.
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let p = &self.policies[i];
                let e = 0x10 + i * 0x5c;
                let ty = params[e];
                if ty != 0 && ty != p.policy_type {
                    return status::INVALID_ARGUMENT;
                }
                let stop_en = params[e + 0x44] != 0;
                if stop_en && !p.fan_stop_supported {
                    return status::INVALID_ARGUMENT;
                }
            }
            i += 1;
        }
        // Phase 2: apply validated updates (`_nv027099rm`, `0x46a448..0x46a4cd`).
        let mut i = 0;
        while i < MAX_FAN_SLOTS {
            if (req_mask & (1u32 << i)) != 0 {
                let c = &mut self.policies[i].ctrl;
                let e = 0x10 + i * 0x5c;
                c.iir_gain_min = get_u32(params, e + 0x08);
                c.iir_gain_max = get_u32(params, e + 0x0c);
                c.iir_gain_short_term = get_u32(params, e + 0x10);
                c.iir_filter_power = params[e + 0x14];
                c.iir_long_term_sampling_ratio = params[e + 0x15];
                c.iir_filter_lower_hysteresis = get_u32(params, e + 0x18);
                c.iir_filter_upper_hysteresis = get_u32(params, e + 0x1c);
                let mut k = 0;
                while k < 3 {
                    let pt = e + 0x20 + k * 0x0c;
                    c.curve_tj[k] = get_u32(params, pt);
                    c.curve_pwm[k] = get_u32(params, pt + 0x04);
                    c.curve_rpm[k] = get_u32(params, pt + 0x08);
                    k += 1;
                }
                c.fan_stop_enable = params[e + 0x44] != 0;
                c.fan_stop_lower_limit = get_u32(params, e + 0x48);
                c.fan_stop_upper_limit = get_u32(params, e + 0x4c);
                c.fan_stop_lower_hysteresis = get_u32(params, e + 0x50);
                c.fan_stop_upper_hysteresis = get_u32(params, e + 0x54);
                c.fan_stop_iir_gain_power = get_u32(params, e + 0x58);
            }
            i += 1;
        }
        status::OK
    }
}

/// Returns `true` if cooler `idx`, or any other active cooler sharing the same resolved
/// [`PwmSource`], currently has its bit set in `override_mask` (`applied | pending`).
///
/// Prevents telemetry baseline capture from recording an overridden PWM generator's duty
/// as another cooler's boot duty while preserving independent capture for distinct sources.
pub fn pwm_source_has_override(
    sources: &[(bool, bool, PwmSource); MAX_FAN_SLOTS],
    override_mask: u32,
    idx: usize,
) -> bool {
    if idx >= MAX_FAN_SLOTS {
        return false;
    }
    if (override_mask & (1u32 << idx)) != 0 {
        return true;
    }
    let (active_i, resolved_i, src_i) = sources[idx];
    if !active_i || !resolved_i {
        return false;
    }
    let mut j = 0;
    while j < MAX_FAN_SLOTS {
        let (active_j, resolved_j, src_j) = sources[j];
        if j != idx
            && active_j
            && resolved_j
            && src_j == src_i
            && (override_mask & (1u32 << j)) != 0
        {
            return true;
        }
        j += 1;
    }
    false
}

/// Stock `580.178.04` mask fallback for `8530`/`c531`/`8534`/`c535`:
/// uses `super.objMask` (`+0x04`) when non-zero, otherwise falls back to legacy mask (`+0x08`).
#[inline]
pub fn select_control_mask(params: &[u8]) -> u32 {
    let super_mask = get_u32(params, 0x04);
    if super_mask != 0 {
        super_mask
    } else {
        get_u32(params, 0x08)
    }
}

/// Builds a `RM_PMU_UNIT_FAN` (`0x12`) `BOARDOBJ_GRP_CMD` `CMD_SET` RPC (`0x14` bytes,
/// `_nv027043rm` / `_nv027079rm` / `_nv017931rm` `[D]`).
pub fn build_pmu_fan_boardobjgrp_set_rpc(class_id: u8) -> [u8; RPC_SIZE_BOARDOBJGRP_CMD] {
    build_unit_boardobjgrp_cmd_rpc(PMU_UNIT_FAN, class_id, false)
}

/// Builds `RM_PMU_RPC_ID_FAN_LOAD` (`unit = 0x12, func = 0x01`, `0x14` bytes, `scratch = 0`,
/// `_nv013281rm` `0x45d7c0` `[D]`).
pub fn build_pmu_fan_load_rpc(load: bool) -> [u8; PMU_RPC_SIZE_FAN_LOAD] {
    let mut rpc = [0u8; PMU_RPC_SIZE_FAN_LOAD];
    rpc[1] = PMU_UNIT_FAN;
    rpc[2] = PMU_FUNC_FAN_LOAD;
    rpc[0x10] = u8::from(load);
    rpc
}

/// Outcome of an `RM_PMU_RPC_ID_FAN_LOAD` FBQ execution (`_nv027073rm` / `_nv027074rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmuFanLoadReply {
    /// PMU acknowledged the RPC with `NvStatus::OK`.
    AckOk,
    /// Request was never published or PMU returned an explicit non-OK firmware status while the
    /// FBQ transport remained healthy.
    Rejected(u32),
    /// Transport errored or missed the reply after publishing the request (`TIMEOUT` / latched
    /// transport failure); PMU fan ownership is uncertain.
    Uncertain(u32),
}

/// Classifies an FBQ `Transport::execute` return value for `RM_PMU_RPC_ID_FAN_LOAD`.
///
/// A missed reply after the doorbell was published (`Ok(non_OK)` with
/// `published && transport_failed`, e.g. `TIMEOUT`) leaves PMU ownership ambiguous and maps to
/// [`PmuFanLoadReply::Uncertain`], whereas an explicit firmware rejection (`Ok(non_OK)` with
/// `!transport_failed`) or pre-doorbell refusal (`!published`) maps to
/// [`PmuFanLoadReply::Rejected`].
pub const fn classify_pmu_fan_load_reply(
    exec_res: Result<NvStatus, NvStatus>,
    published: bool,
    transport_failed: bool,
) -> PmuFanLoadReply {
    match exec_res {
        Ok(st) if st.0 == NvStatus::OK.0 => PmuFanLoadReply::AckOk,
        Ok(st) if published && transport_failed => PmuFanLoadReply::Uncertain(0x8000_0000 | st.0),
        Ok(st) => PmuFanLoadReply::Rejected(st.0),
        Err(st) => PmuFanLoadReply::Uncertain(0x8000_0000 | st.0),
    }
}

#[inline]
fn flush_nonzero_to_sink(base: u32, buf: &[u8], sink: &mut impl FnMut(u32, u8)) {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] != 0 {
            sink(base + i as u32, buf[i]);
        }
        i += 1;
    }
}

/// Serializes GV100 `RM_PMU_FAN_FAN_COOLER_BOARDOBJGRP_SET_HEADER` (`0x10` B) and active
/// `RM_PMU_FAN_FAN_COOLER_BOARDOBJ_SET` entries (`0x50` B each) into `sink`, returning the
/// emitted `obj_mask` (`None` if no active cooler or any PMU construct invariant fails).
///
/// Matches stock `580.178.04` `_nv013262rm` / `_nv027017rm` / `_nv027018rm` / `_nv013266rm` /
/// `_nv027030rm` / `_nv027031rm` / `_nv013272rm` (`[D]`).
#[inline(never)]
pub fn emit_pmu_fan_cooler_group(
    cfg: &VbiosFanConfig,
    max_fan_evt_mask: u32,
    sink: &mut impl FnMut(u32, u8),
) -> Option<u32> {
    let mask = cfg.cooler_mask();
    if mask == 0 {
        return None;
    }
    let mut i = 0;
    while i < MAX_FAN_SLOTS {
        if cfg.coolers[i].active {
            let c = &cfg.coolers[i];
            if c.cooler_type != COOLER_TYPE_ACTIVE_PWM
                && c.cooler_type != COOLER_TYPE_ACTIVE_PWM_TACH_CORR
            {
                return None;
            }
            if !c.pwm_source_resolved {
                return None;
            }
            c.pwm_source.pmu_raw_period(c.freq_hz)?;
            if c.rpm_min > c.rpm_max {
                return None;
            }
            // Stock `_nv013272rm` (`0x46649e..0x4664b8`): `ACTIVE_PWM_TACH_CORR` requires
            // tachometer support and non-zero `propGain`.
            if c.cooler_type == COOLER_TYPE_ACTIVE_PWM_TACH_CORR
                && (!c.tach_supported || c.prop_gain == 0)
            {
                return None;
            }
            if c.tach_supported {
                if c.rpm_max == 0 || c.tach_rate == 0 || c.tach_gpio_pin >= 64 {
                    return None;
                }
            } else if c.rpm_max != 0 {
                return None;
            }
            if c.pwm_min_pct > c.pwm_max_pct || c.pwm_max_pct > 100 {
                return None;
            }
        }
        i += 1;
    }

    let obj_slots = (32 - mask.leading_zeros()) as u8;
    let mut hdr = [0u8; PMU_FAN_COOLER_HDR_BYTES];
    write_boardobjgrp_e32_header(&mut hdr, PMU_CLASS_FAN_COOLER, obj_slots, mask);
    hdr[0x0c] = 0x01; // VBIOS Fan Cooler Table v1.0
    flush_nonzero_to_sink(0, &hdr, sink);

    let valid_max_fan_mask = if is_bad_reg_read(max_fan_evt_mask) {
        0
    } else {
        max_fan_evt_mask
    };
    let mut idx = 0;
    while idx < MAX_FAN_SLOTS {
        if cfg.coolers[idx].active {
            let c = &cfg.coolers[idx];
            let pwm_min = pct_to_fxp16_16(c.pwm_min_pct);
            let pwm_max = pct_to_fxp16_16(c.pwm_max_pct);
            let raw_period = c.pwm_source.pmu_raw_period(c.freq_hz)?;
            let hold_ns = ms_to_pmu_hold_ns_shr10(c.max_fan_min_hold_time_ms);
            let raw_max_fan_pwm = pct_to_fxp16_16(c.max_fan_pwm_pct).min(pwm_max);
            // PMU `0x05f7f`: if `maxFanMinHoldTimens != 0`, requires `maxFanEvtMask != 0`,
            // `maxFanPwm != 0`, `maxFanPwm <= pwmMax`, and `pwmSource` in {THERM_PWM, SCI_FAN};
            // if `maxFanMinHoldTimens == 0`, requires `maxFanPwm == 0`.
            let (evt_mask, mf_pwm, mf_hold) = if hold_ns != 0
                && valid_max_fan_mask != 0
                && raw_max_fan_pwm != 0
                && c.pwm_source.supports_max_fan()
            {
                (valid_max_fan_mask, raw_max_fan_pwm, hold_ns)
            } else {
                (0, 0, 0)
            };

            let mut e = [0u8; PMU_FAN_COOLER_ENTRY_BYTES];
            e[0x00] = c.cooler_type;
            e[0x06] = u8::from(c.tach_supported);
            e[0x07] = c.tach_rate;
            e[0x08] = c.tach_gpio_pin;
            put_u32(&mut e, 0x0c, u32::from(c.rpm_min));
            put_u32(&mut e, 0x10, u32::from(c.rpm_max));
            put_u32(&mut e, 0x14, pwm_min);
            put_u32(&mut e, 0x18, pwm_max);
            put_u32(&mut e, 0x1c, raw_period);
            put_u32(&mut e, 0x20, evt_mask);
            put_u32(&mut e, 0x24, mf_pwm);
            put_u32(&mut e, 0x28, mf_hold);
            // +0x2c pwmSim = 0 (auto)
            put_u32(&mut e, 0x30, u32::from(c.pwm_source as u8));
            e[0x34] = u8::from(c.pwm_inverted);
            // +0x35 bPwmSimActive = 0 (auto)
            if c.cooler_type == COOLER_TYPE_ACTIVE_PWM_TACH_CORR {
                put_u32(&mut e, 0x38, u32::from(c.prop_gain));
                put_u32(&mut e, 0x3c, pct_to_fxp16_16(c.pwm_floor_offset_pct));
                // +0x40 bRpmSimActive = 0, +0x44 rpmSim = 0
            }
            let off = (PMU_FAN_COOLER_HDR_BYTES + idx * PMU_FAN_COOLER_ENTRY_BYTES) as u32;
            flush_nonzero_to_sink(off, &e, sink);
        }
        idx += 1;
    }
    Some(mask)
}

/// Computes exact stock `_nv027098rm` (`0x469f70..0x469fcb`) dual-slope PWM (`SFXP8.24`)
/// and RPM (`SFXP24.8`) curve slopes between two consecutive `(tj, pwm, rpm)` points.
/// Rejects non-increasing `tj` or decreasing `pwm`/`rpm` (`_nv027098rm`/`_nv027113rm`).
fn compute_policy_segment_slopes(
    tj_lo: u32,
    tj_hi: u32,
    pwm_lo: u32,
    pwm_hi: u32,
    rpm_lo: u32,
    rpm_hi: u32,
) -> Option<(i32, i32)> {
    let d_tj = i64::from(tj_hi as i32) - i64::from(tj_lo as i32);
    if d_tj <= 0 || pwm_lo > pwm_hi || rpm_lo > rpm_hi {
        return None;
    }
    let half = d_tj >> 1;
    let d_pwm = i64::from(pwm_hi) - i64::from(pwm_lo);
    let pwm_q = ((d_pwm << 8) + half) / d_tj;
    let slope_pwm = i32::try_from(pwm_q << 8).ok()?;

    let d_rpm = i64::from(rpm_hi) - i64::from(rpm_lo);
    let rpm_q = ((d_rpm << 16) + half) / d_tj;
    let slope_rpm = i32::try_from(rpm_q).ok()?;
    Some((slope_pwm, slope_rpm))
}

/// Serializes GV100 `RM_PMU_FAN_FAN_POLICY_BOARDOBJGRP_SET_HEADER` (`0x10` B) and active
/// `RM_PMU_FAN_FAN_POLICY_BOARDOBJ_SET` entries (`0x70` B each) into `sink`, returning the
/// emitted `obj_mask` (`None` if no active policy or any PMU invariant fails).
///
/// Matches stock `580.178.04` `_nv013292rm` / `_nv027092rm` / `_nv027093rm` / `_nv013296rm` /
/// `_nv027098rm` / `_nv027115rm` / `_nv027113rm` / `_nv013306rm` (`[D]`).
#[inline(never)]
pub fn emit_pmu_fan_policy_group(
    cfg: &VbiosFanConfig,
    cooler_mask: u32,
    therm_channel_mask: u32,
    pwr_channel_mask: u32,
    sink: &mut impl FnMut(u32, u8),
) -> Option<u32> {
    let mask = cfg.policy_mask();
    if mask == 0 {
        return None;
    }
    let mut i = 0;
    while i < MAX_FAN_SLOTS {
        if cfg.policies[i].active {
            let p = &cfg.policies[i];
            if p.policy_type != POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM {
                return None;
            }
            if usize::from(p.cooler_idx) >= MAX_FAN_SLOTS
                || (cooler_mask & (1u32 << p.cooler_idx)) == 0
            {
                return None;
            }
            let cooler = &cfg.coolers[usize::from(p.cooler_idx)];
            if !p.use_pwm
                && (cooler.cooler_type != COOLER_TYPE_ACTIVE_PWM_TACH_CORR
                    || !cooler.tach_supported)
            {
                return None;
            }
            if p.therm_ch_idx >= 32 || (therm_channel_mask & (1u32 << p.therm_ch_idx)) == 0 {
                return None;
            }
            if p.sampling_period_ms == 0
                || p.ctrl.iir_filter_power == 0
                || p.ctrl.iir_long_term_sampling_ratio == 0
                || p.ctrl.iir_gain_max == 0
                || p.ctrl.iir_gain_short_term == 0
                || (p.ctrl.iir_gain_min as i32) > (p.ctrl.iir_gain_max as i32)
                || p.ctrl.iir_filter_lower_hysteresis == 0
                || p.ctrl.iir_filter_upper_hysteresis == 0
            {
                return None;
            }
            if !p.fan_stop_supported && p.ctrl.fan_stop_enable {
                return None;
            }
            if p.fan_stop_supported {
                if (p.ctrl.fan_stop_lower_limit as i32) > (p.ctrl.fan_stop_upper_limit as i32)
                    || p.fan_stop_power_min_hold_time_ms == 0
                {
                    return None;
                }
                if p.fan_stop_pwr_topology_idx != 0xff
                    && (p.fan_stop_pwr_topology_idx >= 32
                        || (pwr_channel_mask & (1u32 << p.fan_stop_pwr_topology_idx)) == 0
                        || p.ctrl.fan_stop_lower_hysteresis > p.ctrl.fan_stop_upper_hysteresis
                        || p.ctrl.fan_stop_iir_gain_power == 0)
                {
                    return None;
                }
            }
            compute_policy_segment_slopes(
                p.ctrl.curve_tj[0],
                p.ctrl.curve_tj[1],
                p.ctrl.curve_pwm[0],
                p.ctrl.curve_pwm[1],
                p.ctrl.curve_rpm[0],
                p.ctrl.curve_rpm[1],
            )?;
            compute_policy_segment_slopes(
                p.ctrl.curve_tj[1],
                p.ctrl.curve_tj[2],
                p.ctrl.curve_pwm[1],
                p.ctrl.curve_pwm[2],
                p.ctrl.curve_rpm[1],
                p.ctrl.curve_rpm[2],
            )?;
        }
        i += 1;
    }

    let obj_slots = (32 - mask.leading_zeros()) as u8;
    let mut hdr = [0u8; PMU_FAN_POLICY_HDR_BYTES];
    write_boardobjgrp_e32_header(&mut hdr, PMU_CLASS_FAN_POLICY, obj_slots, mask);
    // Mandatory VBIOS Fan Policy Table v1.0 tag (PMU `0x060d8` / `0x06dc9`; 0 halts on FAN_LOAD).
    hdr[0x0c] = 0x01;
    flush_nonzero_to_sink(0, &hdr, sink);

    let mut idx = 0;
    while idx < MAX_FAN_SLOTS {
        if cfg.policies[idx].active {
            let p = &cfg.policies[idx];
            let (s0_pwm, s0_rpm) = compute_policy_segment_slopes(
                p.ctrl.curve_tj[0],
                p.ctrl.curve_tj[1],
                p.ctrl.curve_pwm[0],
                p.ctrl.curve_pwm[1],
                p.ctrl.curve_rpm[0],
                p.ctrl.curve_rpm[1],
            )?;
            let (s1_pwm, s1_rpm) = compute_policy_segment_slopes(
                p.ctrl.curve_tj[1],
                p.ctrl.curve_tj[2],
                p.ctrl.curve_pwm[1],
                p.ctrl.curve_pwm[2],
                p.ctrl.curve_rpm[1],
                p.ctrl.curve_rpm[2],
            )?;
            let mut e = [0u8; PMU_FAN_POLICY_ENTRY_BYTES];
            e[0x00] = p.policy_type;
            e[0x05] = p.therm_ch_idx;
            e[0x06] = p.cooler_idx;
            put_u16(&mut e, 0x08, p.sampling_period_ms);
            e[0x0d] = u8::from(p.use_pwm);
            put_u32(&mut e, 0x10, p.ctrl.iir_gain_min);
            put_u32(&mut e, 0x14, p.ctrl.iir_gain_max);
            put_u32(&mut e, 0x18, p.ctrl.iir_gain_short_term);
            e[0x1c] = p.ctrl.iir_filter_power;
            e[0x1d] = p.ctrl.iir_long_term_sampling_ratio;
            // Stock `_nv013030rm` (`0x2b47d6..0x2b47ef`) -> `_nv027098rm` (`0x469f39..0x469f46`):
            // RM `iir_obj + 0x1c` (`iir_filter_lower_hysteresis`, 4.0 C on Quadro GV100) maps to
            // PMU `+0x20` (`iirFilterWidthUpper`), and `iir_obj + 0x20` (`iir_filter_upper_hysteresis`,
            // 16.0 C) maps to PMU `+0x24` (`iirFilterWidthLower`).
            put_u32(&mut e, 0x20, p.ctrl.iir_filter_lower_hysteresis);
            put_u32(&mut e, 0x24, p.ctrl.iir_filter_upper_hysteresis);
            put_u32(&mut e, 0x28, p.ctrl.curve_tj[1]);
            put_u32(&mut e, 0x2c, p.ctrl.curve_pwm[1]);
            put_u32(&mut e, 0x30, p.ctrl.curve_rpm[1]);
            put_u32(&mut e, 0x34, s0_pwm as u32);
            put_u32(&mut e, 0x38, s0_rpm as u32);
            put_u32(&mut e, 0x3c, s1_pwm as u32);
            put_u32(&mut e, 0x40, s1_rpm as u32);
            e[0x44] = u8::from(p.fan_stop_supported);
            e[0x45] = u8::from(p.ctrl.fan_stop_enable);
            put_u32(&mut e, 0x48, p.ctrl.fan_stop_lower_limit);
            put_u32(&mut e, 0x4c, p.ctrl.fan_stop_upper_limit);
            put_u32(&mut e, 0x50, p.ctrl.fan_stop_lower_hysteresis);
            put_u32(&mut e, 0x54, p.ctrl.fan_stop_upper_hysteresis);
            put_u32(&mut e, 0x58, p.ctrl.fan_stop_iir_gain_power);
            put_u32(
                &mut e,
                0x5c,
                ms_to_pmu_hold_ns_shr10(p.fan_stop_power_min_hold_time_ms),
            );
            e[0x60] = p.fan_stop_pwr_topology_idx;
            let off = (PMU_FAN_POLICY_HDR_BYTES + idx * PMU_FAN_POLICY_ENTRY_BYTES) as u32;
            flush_nonzero_to_sink(off, &e, sink);
        }
        idx += 1;
    }
    Some(mask)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::test_mmio::MockBar0;

    fn mock_fan_bar0() -> MockBar0 {
        let mut regs = MockBar0::new();
        regs.set(NV_THERM_PWM0, 1080) // 27 MHz / 25 kHz = 1080 ticks
            .set(NV_THERM_PWM1, 378) // 35%
            .set(NV_PMGR_FAN0, 2160) // 54 MHz / 25 kHz
            .set(NV_PMGR_FAN1, 1080) // 50%
            .set(NV_PMGR_PWM0, 1080)
            .set(NV_PMGR_PWM1, 540)
            .set(NV_THERM_FAN_TACH, 15_000) // window=0 (1 period), 15,000 us @ 2 pulses/rev -> 2000 RPM
            .set(NV_THERM_MAXFAN_STATUS, 0);
        regs
    }

    #[test]
    fn gv100_tach_1mhz_window_and_edge_cases() {
        // Window 0 (1 period): 2000 RPM @ 2 pulses/rev -> 15,000 ticks @ 1 MHz.
        assert_eq!(decode_tach_rpm(15_000, 2), Some(2000));
        // Window 1 (2 periods): 2000 RPM -> 30,000 ticks.
        assert_eq!(decode_tach_rpm((1 << 25) | 30_000, 2), Some(2000));
        // Window 2 (4 periods): 2000 RPM -> 60,000 ticks.
        assert_eq!(decode_tach_rpm((2 << 25) | 60_000, 2), Some(2000));
        // Window 3 (8 periods): 2000 RPM -> 120,000 ticks.
        assert_eq!(decode_tach_rpm((3 << 25) | 120_000, 2), Some(2000));
        // Stalled (0), 19-bit overflow (0x7_ffff), or tach_rate == 0 -> 0 RPM.
        assert_eq!(decode_tach_rpm(0, 2), Some(0));
        assert_eq!(decode_tach_rpm(NV_THERM_FAN_TACH_PERIOD_MASK, 2), Some(0));
        assert_eq!(decode_tach_rpm(15_000, 0), Some(0));
        // Lost GPU reads -> None.
        assert_eq!(decode_tach_rpm(u32::MAX, 2), None);
        assert_eq!(decode_tach_rpm(0xbadf_1234, 2), None);
    }

    #[test]
    fn pwm_read_write_polarity_trigger_order_noop_and_delays() {
        let mut regs = mock_fan_bar0();
        // THERM_PWM: 378 / 1080 = 35% -> 22938 in UFXP16.16.
        let duty = read_pwm_duty_fxp16_16(&mut regs, PwmSource::ThermPwm, false)
            .unwrap()
            .unwrap();
        assert_eq!(duty, pct_to_fxp16_16(35));
        // Inverted polarity reads 65%.
        let inv = read_pwm_duty_fxp16_16(&mut regs, PwmSource::ThermPwm, true)
            .unwrap()
            .unwrap();
        assert_eq!(inv, pct_to_fxp16_16(65));

        // No-op write matching current duty (35% == 378 ticks) skips BAR0 writes entirely.
        regs.clear_logs();
        let noop = write_pwm_duty_fxp16_16(
            &mut regs,
            PwmSource::ThermPwm,
            pct_to_fxp16_16(35),
            pct_to_fxp16_16(30),
            FXP16_16_ONE,
            false,
            |_| panic!("no delay expected when PENDING is clear"),
        )
        .unwrap();
        assert_eq!(noop, pct_to_fxp16_16(35));
        assert!(regs.writes.is_empty());

        // Write 75% duty writes PWM0 (preserving upper bits) BEFORE PWM1 | TRIGGER (`_nv059261rm`).
        regs.set(NV_THERM_PWM0, (1 << 24) | 1080);
        regs.clear_logs();
        let applied = write_pwm_duty_fxp16_16(
            &mut regs,
            PwmSource::ThermPwm,
            pct_to_fxp16_16(75),
            pct_to_fxp16_16(30),
            FXP16_16_ONE,
            false,
            |_| {},
        )
        .unwrap();
        assert_eq!(applied, pct_to_fxp16_16(75));
        assert_eq!(
            regs.writes.as_slice(),
            &[
                (NV_THERM_PWM0, (1 << 24) | 1080),
                (NV_THERM_PWM1, PWM1_SETTING_NEW_TRIGGER | 810),
            ]
        );
        assert_eq!(regs.get(NV_THERM_PWM1) & PWM1_SETTING_NEW_PENDING, 0);

        // Request below min (10%) is clamped to 30% (324 ticks).
        regs.clear_logs();
        let clamped = write_pwm_duty_fxp16_16(
            &mut regs,
            PwmSource::ThermPwm,
            pct_to_fxp16_16(10),
            pct_to_fxp16_16(30),
            FXP16_16_ONE,
            false,
            |_| {},
        )
        .unwrap();
        assert_eq!(clamped, pct_to_fxp16_16(30));
        assert_eq!(regs.get(NV_THERM_PWM1), PWM1_SETTING_NEW_TRIGGER | 324);

        // Inverted PMGR_FAN write of 75% writes PMGR_FAN0 then 25% high ticks (540 / 2160) + bit 30.
        regs.clear_logs();
        write_pwm_duty_fxp16_16(
            &mut regs,
            PwmSource::PmgrFan,
            pct_to_fxp16_16(75),
            0,
            FXP16_16_ONE,
            true,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            regs.writes.as_slice(),
            &[
                (NV_PMGR_FAN0, 2160),
                (NV_PMGR_FAN1, PWM1_SETTING_NEW_TRIGGER | 540),
            ]
        );

        // Transient PENDING clears after 3 reads -> waits 2 × 100 us then succeeds.
        regs.push_reads(
            NV_THERM_PWM1,
            &[
                PWM1_SETTING_NEW_PENDING | 324,
                PWM1_SETTING_NEW_PENDING | 324,
                324,
            ],
        );
        let mut delay_calls = 0u32;
        let mut total_us = 0u32;
        write_pwm_duty_fxp16_16(
            &mut regs,
            PwmSource::ThermPwm,
            pct_to_fxp16_16(60),
            0,
            FXP16_16_ONE,
            false,
            |us| {
                delay_calls += 1;
                total_us += us;
            },
        )
        .unwrap();
        assert_eq!(delay_calls, 2);
        assert_eq!(total_us, 2 * PWM_PENDING_POLL_DELAY_US);

        // Stuck PENDING bit 31 waits PWM_PENDING_POLL_LIMIT - 1 delays then returns timeout (0x65).
        regs.set(NV_THERM_PWM1, PWM1_SETTING_NEW_PENDING);
        delay_calls = 0;
        assert_eq!(
            write_pwm_duty_fxp16_16(
                &mut regs,
                PwmSource::ThermPwm,
                0x8000,
                0,
                FXP16_16_ONE,
                false,
                |_| delay_calls += 1,
            ),
            Err(NvStatus(0x65))
        );
        assert_eq!(delay_calls, PWM_PENDING_POLL_LIMIT - 1);

        // Silently dropped non-SCI PWM1 write (PENDING stays clear, readback remains 378 != 810):
        // must fail with a post-write error so callers verify rollback / retain restore obligation.
        let mut dropped = mock_fan_bar0();
        dropped.set_read_only(NV_THERM_PWM1);
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut dropped,
                PwmSource::ThermPwm,
                pct_to_fxp16_16(75),
                pct_to_fxp16_16(30),
                FXP16_16_ONE,
                false,
                |_| {},
            ),
            Err(PwmWriteError {
                status: status::INSUFFICIENT_PERMISSIONS,
                hw_may_have_changed: true,
            })
        );
        assert_eq!(dropped.get(NV_THERM_PWM1), 378);

        // Zero period refuses to write (INVALID_STATE).
        regs.set(NV_THERM_PWM0, 0).set(NV_THERM_PWM1, 0);
        assert_eq!(
            write_pwm_duty_fxp16_16(
                &mut regs,
                PwmSource::ThermPwm,
                0x8000,
                0,
                FXP16_16_ONE,
                false,
                |_| {},
            ),
            Err(status::INVALID_STATE)
        );

        // Lost GPU fails with NV_ERR_GPU_IS_LOST (0x0f).
        regs.set(NV_THERM_PWM0, u32::MAX)
            .set(NV_THERM_FAN_TACH, u32::MAX);
        assert_eq!(
            read_pwm_duty_fxp16_16(&mut regs, PwmSource::ThermPwm, false),
            Err(NvStatus(0x0f))
        );
        assert_eq!(read_tach_rpm(&mut regs, 2), Err(NvStatus(0x0f)));
    }

    #[test]
    fn every_percentage_round_trips_nvml_fxp16_16_formula() {
        for pct in 0u8..=100 {
            let fxp = pct_to_fxp16_16(pct);
            // Stock libnvidia-ml.so.580.178.04 formula: prod = val * 100; (prod >> 16) + ((prod >> 15) & 1)
            let prod = u64::from(fxp) * 100;
            let decoded = ((prod >> 16) + ((prod >> 15) & 1)) as u8;
            assert_eq!(decoded, pct, "roundtrip failed for {pct}%");
        }
        assert_eq!(fxp16_16_to_pwm255(0), 0);
        assert_eq!(fxp16_16_to_pwm255(0x8000), 128);
        assert_eq!(fxp16_16_to_pwm255(FXP16_16_ONE), 255);
    }

    #[test]
    fn pwm_source_excludes_vid_regulators() {
        assert_eq!(PwmSource::from_out_hw_enum(0x59), Some(PwmSource::PmgrFan));
        assert_eq!(PwmSource::from_out_hw_enum(0x5c), Some(PwmSource::PmgrPwm));
        assert_eq!(PwmSource::from_out_hw_enum(0x5e), Some(PwmSource::ThermPwm));
        // VID PWM 0/1 (0x5d/0x57) must never be selected as a fan PWM source.
        assert_eq!(PwmSource::from_out_hw_enum(0x5d), None);
        assert_eq!(PwmSource::from_out_hw_enum(0x57), None);
        assert_eq!(PwmSource::from_out_hw_enum(0x00), None);
    }

    #[test]
    fn passive_and_no_policy_boards_zero_info_and_reject_active_controls() {
        for mut fan in [FanCoolerState::new(), {
            // Cooler present with 0 policies must disable OBJFAN (`_nv027163rm`).
            let mut f = FanCoolerState::gv100_workstation_default();
            f.policies[0].reset_in_place();
            f
        }] {
            assert!(!fan.is_active());
            assert_eq!(fan.hwmon_snapshot(), None);

            // Dirty caller stack buffers MUST be zeroed before returning OK (`libnvidia-ml.so`).
            let mut p528 = [0xaa; SIZE_580_COOLER_INFO];
            let mut p1432 = [0xaa; SIZE_620_COOLER_INFO];
            let mut p776 = [0u8; SIZE_580_COOLER_STATUS];
            let mut p844 = [0u8; SIZE_620_COOLER_STATUS];
            let mut p912 = [0u8; SIZE_580_COOLER_CONTROL];
            let mut p336 = [0xaa; SIZE_580_POLICY_INFO];
            let mut p584 = [0u8; SIZE_580_POLICY_STATUS];
            let mut p1488 = [0u8; SIZE_580_POLICY_CONTROL];

            assert_eq!(fan.encode_cooler_info(&mut p528), status::OK);
            assert!(p528.iter().all(|&b| b == 0));
            assert_eq!(fan.encode_cooler_info(&mut p1432), status::OK);
            assert!(p1432.iter().all(|&b| b == 0));
            assert_eq!(fan.encode_cooler_status(&mut p776), status::NOT_SUPPORTED);
            assert_eq!(fan.encode_cooler_status(&mut p844), status::NOT_SUPPORTED);
            assert_eq!(fan.encode_cooler_control(&mut p912), status::NOT_SUPPORTED);
            assert_eq!(fan.apply_cooler_control(&p912), status::NOT_SUPPORTED);
            assert_eq!(fan.encode_policy_info(&mut p336), status::OK);
            assert!(p336.iter().all(|&b| b == 0));
            assert_eq!(
                fan.encode_policy_status(45, 50_000, &mut p584),
                status::NOT_SUPPORTED
            );
            assert_eq!(fan.encode_policy_control(&mut p1488), status::NOT_SUPPORTED);
            assert_eq!(fan.apply_policy_control(&p1488), status::NOT_SUPPORTED);
        }
    }

    #[test]
    fn active_gv100_controls_stock_offsets_r620_parity_and_roundtrip() {
        let mut fan = FanCoolerState::gv100_workstation_default();
        fan.policies[0].therm_ch_idx = 3;
        fan.policies[0].fan_stop_supported = true;
        fan.policies[0].fan_stop_power_min_hold_time_ms = 7;
        fan.policies[0].fan_stop_pwr_topology_idx = 0x2a;
        fan.policies[0].default_ctrl.iir_gain_min = 0x100;
        fan.policies[0].default_ctrl.iir_gain_max = 0x800;
        fan.policies[0].default_ctrl.iir_gain_short_term = 0x400;
        fan.policies[0].default_ctrl.iir_filter_power = 2;
        fan.policies[0].default_ctrl.iir_long_term_sampling_ratio = 4;
        fan.policies[0].default_ctrl.curve_tj = [30 << 8, 60 << 8, 85 << 8];
        fan.policies[0].default_ctrl.curve_pwm = [
            pct_to_fxp16_16(30),
            pct_to_fxp16_16(60),
            pct_to_fxp16_16(100),
        ];
        fan.policies[0].default_ctrl.curve_rpm = [1000, 2800, 4800];
        fan.policies[0].ctrl = fan.policies[0].default_ctrl;

        let mut regs = mock_fan_bar0();
        // Probe-time default has unresolved PWM source: tach RPM polls while PWM read is skipped.
        fan.poll_hardware(&mut regs);
        assert_eq!(fan.hwmon_snapshot(), Some((2000, 0, 2, true, false)));

        // Unresolved PWM source also refuses manual PWM/level writes until VBIOS/GPIO resolves it.
        let mut unresolved_ctrl = [0u8; SIZE_580_COOLER_CONTROL];
        put_u32(&mut unresolved_ctrl, 0x08, 0x1);
        unresolved_ctrl[0x10 + 0x0c] = 1;
        put_u32(&mut unresolved_ctrl, 0x10 + 0x10, pct_to_fxp16_16(70));
        assert_eq!(
            fan.apply_cooler_control(&unresolved_ctrl),
            status::NOT_SUPPORTED
        );

        // Once VBIOS/GPIO resolves the PWM source, polling reads live PWM duty too.
        fan.coolers[0].pwm_source_resolved = true;
        fan.poll_hardware(&mut regs);
        assert_eq!(fan.hwmon_snapshot(), Some((2000, 89, 2, true, true)));

        // 0x2080_852e: 580 and R620 layouts match r620_translate::decode_single_reply bit-for-bit!
        let mut info580 = [0u8; SIZE_580_COOLER_INFO];
        let mut info620_direct = [0u8; SIZE_620_COOLER_INFO];
        let mut info620_translated = [0u8; SIZE_620_COOLER_INFO];
        assert_eq!(fan.encode_cooler_info(&mut info580), status::OK);
        assert_eq!(fan.encode_cooler_info(&mut info620_direct), status::OK);
        assert_eq!(get_u32(&info580, 0x04), 1);
        assert_eq!(get_u32(&info580, 0x08), 1);
        assert_eq!(info580[0x0c], 0);
        assert_eq!(info580[0x0d], 0xff);
        assert_eq!(info580[0x10], COOLER_TYPE_ACTIVE_PWM_TACH_CORR);
        assert_eq!(info580[0x10 + 0x08], 1); // bTachSupported
        assert_eq!(info580[0x10 + 0x0b], 2); // tachRate
        assert_eq!(get_u32(&info580, 0x10 + 0x14), 25_000);
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_INFO,
            &info580,
            &mut info620_translated,
        )
        .unwrap();
        assert_eq!(info620_direct, info620_translated);

        // 0x2080_852f: CONTROL_UNIT_RPM uses RPM ratio for levelMin/Max/Current/Target (`_nv013269rm`)
        // while keeping PWM duty in pwmCurrent/pwmRequested/pwmActual.
        let mut st580 = [0u8; SIZE_580_COOLER_STATUS];
        put_u32(&mut st580, 0x04, 0x2);
        assert_eq!(
            fan.encode_cooler_status(&mut st580),
            status::INVALID_ARGUMENT
        );

        put_u32(&mut st580, 0x04, 0x1);
        let mut st620_direct = [0u8; SIZE_620_COOLER_STATUS];
        put_u32(&mut st620_direct, 0x04, 0x1);
        let mut st620_translated = [0u8; SIZE_620_COOLER_STATUS];
        assert_eq!(fan.encode_cooler_status(&mut st580), status::OK);
        assert_eq!(fan.encode_cooler_status(&mut st620_direct), status::OK);
        assert_eq!(get_u32(&st580, 0x08 + 0x04), 2000); // rpmCurr
        assert_eq!(get_u32(&st580, 0x08 + 0x08), rpm_ratio_fxp16_16(1000, 4800)); // levelMin
        assert_eq!(get_u32(&st580, 0x08 + 0x0c), FXP16_16_ONE); // levelMax
        assert_eq!(get_u32(&st580, 0x08 + 0x10), rpm_ratio_fxp16_16(2000, 4800)); // levelCurrent
        assert_eq!(get_u32(&st580, 0x08 + 0x14), rpm_ratio_fxp16_16(2000, 4800)); // levelTarget
        assert_eq!(get_u32(&st580, 0x08 + 0x18), pct_to_fxp16_16(35)); // pwmCurrent
        assert_eq!(get_u32(&st580, 0x08 + 0x24), pct_to_fxp16_16(35)); // pwmActual
        crate::rmapi::r620_translate::decode_single_reply(
            crate::rmapi::r620_translate::CMD_FAN_COOLER_GET_STATUS,
            &st580,
            &mut st620_translated,
        )
        .unwrap();
        assert_eq!(st620_direct, st620_translated);

        // CONTROL_UNIT_RPM with unavailable RPM stays in RPM units (zero current/target, RPM limits),
        // without bleeding PWM fractions into levelCurrent while preserving pwmCurrent.
        fan.coolers[0].rpm_valid = false;
        let mut st_no_rpm = [0u8; SIZE_580_COOLER_STATUS];
        put_u32(&mut st_no_rpm, 0x04, 0x1);
        assert_eq!(fan.encode_cooler_status(&mut st_no_rpm), status::OK);
        assert_eq!(
            get_u32(&st_no_rpm, 0x08 + 0x08),
            rpm_ratio_fxp16_16(1000, 4800)
        );
        assert_eq!(get_u32(&st_no_rpm, 0x08 + 0x0c), FXP16_16_ONE);
        assert_eq!(get_u32(&st_no_rpm, 0x08 + 0x10), 0);
        assert_eq!(get_u32(&st_no_rpm, 0x08 + 0x18), pct_to_fxp16_16(35));
        fan.coolers[0].rpm_valid = true;

        // CONTROL_UNIT_PWM uses PWM duty for levelMin/Max/Current directly.
        fan.coolers[0].control_unit = CONTROL_UNIT_PWM;
        let mut st_pwm = [0u8; SIZE_580_COOLER_STATUS];
        put_u32(&mut st_pwm, 0x04, 0x1);
        assert_eq!(fan.encode_cooler_status(&mut st_pwm), status::OK);
        assert_eq!(get_u32(&st_pwm, 0x08 + 0x08), pct_to_fxp16_16(30));
        assert_eq!(get_u32(&st_pwm, 0x08 + 0x10), pct_to_fxp16_16(35));
        fan.coolers[0].control_unit = CONTROL_UNIT_RPM;

        // 0x2080_8530 + 0x2080_c531: verify stock `_nv013270rm`/`_nv013271rm` offsets:
        // `+0x28` = `propGain` (`SFXP16.16`), `+0x2c` = `pwmFloorLimitOffset` (accepts 0x10000 and negative values!).
        let mut ctrl = [0u8; SIZE_580_COOLER_CONTROL];
        put_u32(&mut ctrl, 0x08, 0x1);
        assert_eq!(fan.encode_cooler_control(&mut ctrl), status::OK);
        assert_eq!(ctrl[0x10 + 0x0c], 0); // AUTO initially
        assert_eq!(get_u32(&ctrl, 0x10 + 0x28), 100); // propGain at +0x28
        assert_eq!(get_u32(&ctrl, 0x10 + 0x2c), 0); // pwmFloorLimitOffset at +0x2c

        // RPM-only simulation (`bRpmSimActive`) is rejected with NOT_SUPPORTED.
        let mut rpm_only = [0u8; SIZE_580_COOLER_CONTROL];
        put_u32(&mut rpm_only, 0x08, 0x1);
        rpm_only[0x10 + 0x30] = 1;
        put_u32(&mut rpm_only, 0x10 + 0x34, 3000);
        assert_eq!(fan.apply_cooler_control(&rpm_only), status::NOT_SUPPORTED);

        // Idempotent no-change write in AUTO succeeds without mutating state.
        assert_eq!(fan.apply_cooler_control(&ctrl), status::OK);

        // Unapplied PMU cooler fields (maxFanPwm, propGain, pwmFloorLimitOffset, AUTO pwmMin)
        // must be rejected with NOT_SUPPORTED without mutating cached state.
        let mut bad_max_fan = ctrl;
        put_u32(&mut bad_max_fan, 0x10 + 0x24, pct_to_fxp16_16(80));
        assert_eq!(
            fan.apply_cooler_control(&bad_max_fan),
            status::NOT_SUPPORTED
        );
        assert_eq!(fan.coolers[0].max_fan_pwm, FXP16_16_ONE);

        let mut bad_prop = ctrl;
        put_u32(&mut bad_prop, 0x10 + 0x28, 150);
        assert_eq!(fan.apply_cooler_control(&bad_prop), status::NOT_SUPPORTED);
        assert_eq!(fan.coolers[0].prop_gain, 100);

        let mut bad_floor = ctrl;
        put_u32(&mut bad_floor, 0x10 + 0x2c, (-0x0800i32) as u32);
        assert_eq!(fan.apply_cooler_control(&bad_floor), status::NOT_SUPPORTED);
        assert_eq!(fan.coolers[0].pwm_floor_offset, 0);

        let mut bad_auto_pwm_min = ctrl;
        put_u32(&mut bad_auto_pwm_min, 0x10 + 0x14, pct_to_fxp16_16(40));
        assert_eq!(
            fan.apply_cooler_control(&bad_auto_pwm_min),
            status::NOT_SUPPORTED
        );
        assert_eq!(fan.coolers[0].pwm_min, pct_to_fxp16_16(30));

        // Out-of-range propGain (> u16::MAX) at +0x28 still returns INVALID_ARGUMENT before support checks.
        let mut oob_prop = ctrl;
        put_u32(&mut oob_prop, 0x10 + 0x28, u32::from(u16::MAX) + 1);
        assert_eq!(
            fan.apply_cooler_control(&oob_prop),
            status::INVALID_ARGUMENT
        );
        assert_eq!(fan.coolers[0].prop_gain, 100);

        // Switch to manual 70% via legacy coolerMask (+0x08) while keeping unapplied fields unchanged.
        put_u32(&mut ctrl, 0x04, 0);
        put_u32(&mut ctrl, 0x08, 0x1);
        ctrl[0x10 + 0x0c] = 1;
        put_u32(&mut ctrl, 0x10 + 0x10, pct_to_fxp16_16(70));
        assert_eq!(fan.apply_cooler_control(&ctrl), status::OK);
        assert_eq!(fan.hwmon_snapshot().unwrap().2, 1); // pwm1_enable == 1 (manual)

        // bDefault=1 returns VBIOS default (bLevelSimActive == 0, propGain == 100), while bDefault=0 keeps manual.
        let mut def_ctrl = [0u8; SIZE_580_COOLER_CONTROL];
        put_u32(&mut def_ctrl, 0x08, 0x1);
        def_ctrl[0x0c] = 1;
        assert_eq!(fan.encode_cooler_control(&mut def_ctrl), status::OK);
        assert_eq!(def_ctrl[0x10 + 0x0c], 0);
        assert_eq!(get_u32(&def_ctrl, 0x10 + 0x28), 100);
        // Apply bDefault=1 output back to 0x2080_c531 -> restores AUTO (pwm1_enable == 2).
        assert_eq!(fan.apply_cooler_control(&def_ctrl), status::OK);
        assert_eq!(fan.hwmon_snapshot().unwrap().2, 2);

        // 0x2080_8532: verify stock `_nv027107rm`/`_nv027108rm`/`_nv027100rm` offsets:
        // `+0x01` = `thermChIdx`, `+0x04` = `coolerIdx`, `+0x06` = `samplingPeriodms`,
        // `+0x0c` = `fanStopPowerMinHoldTimems`, `+0x0e` = `fanStopPwrTopologyIdx`.
        let mut pinfo = [0u8; SIZE_580_POLICY_INFO];
        assert_eq!(fan.encode_policy_info(&mut pinfo), status::OK);
        assert_eq!(get_u32(&pinfo, 0x08), 1);
        assert_eq!(pinfo[0x10], POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM);
        assert_eq!(pinfo[0x10 + 0x01], 3);
        assert_eq!(pinfo[0x10 + 0x04], 0);
        assert_eq!(crate::le::idx::u16(&pinfo, 0x10 + 0x06), 100);
        assert_eq!(pinfo[0x10 + 0x09], 1);
        assert_eq!(pinfo[0x10 + 0x0a], 1);
        assert_eq!(crate::le::idx::u16(&pinfo, 0x10 + 0x0c), 7);
        assert_eq!(pinfo[0x10 + 0x0e], 0x2a);

        // 0x2080_8533: policy status.
        let mut pstat = [0u8; SIZE_580_POLICY_STATUS];
        put_u32(&mut pstat, 0x04, 1);
        assert_eq!(fan.encode_policy_status(52, 75_000, &mut pstat), status::OK);
        assert_eq!(get_u32(&pstat, 0x08 + 0x08), 52 << 8);
        assert_eq!(get_u32(&pstat, 0x08 + 0x10), pct_to_fxp16_16(35));
        assert_eq!(get_u32(&pstat, 0x08 + 0x1c), 75_000);

        // 0x2080_8534 + 0x2080_c535: verify stock `_nv027097rm`/`_nv027099rm` offsets:
        // `+0x08` = `iirGainMin`, `+0x20..0x44` = 3 curve points, `+0x44` = `bFanStopEnable`.
        let mut pctrl = [0u8; SIZE_580_POLICY_CONTROL];
        put_u32(&mut pctrl, 0x08, 1);
        assert_eq!(fan.encode_policy_control(&mut pctrl), status::OK);
        assert_eq!(get_u32(&pctrl, 0x10 + 0x04), 0); // no samplingPeriodms in 8534
        assert_eq!(get_u32(&pctrl, 0x10 + 0x08), 0x100);
        assert_eq!(get_u32(&pctrl, 0x10 + 0x0c), 0x800);
        assert_eq!(get_u32(&pctrl, 0x10 + 0x10), 0x400);
        assert_eq!(pctrl[0x10 + 0x14], 2);
        assert_eq!(pctrl[0x10 + 0x15], 4);
        assert_eq!(get_u32(&pctrl, 0x10 + 0x20), 30 << 8);
        assert_eq!(get_u32(&pctrl, 0x10 + 0x24), pct_to_fxp16_16(30));
        assert_eq!(get_u32(&pctrl, 0x10 + 0x28), 1000);
        assert_eq!(pctrl[0x10 + 0x44], 0);

        // RMW: non-zero iirGainMin at +0x08 with fan_stop_supported == false MUST succeed
        // (regression test for C3 where +0x08 was misread as bFanStopEnable).
        fan.policies[0].fan_stop_supported = false;
        put_u32(&mut pctrl, 0x10 + 0x08, 0x222);
        pctrl[0x10 + 0x44] = 0;
        assert_eq!(fan.apply_policy_control(&pctrl), status::OK);
        assert_eq!(fan.policies[0].ctrl.iir_gain_min, 0x222);

        // Reject bFanStopEnable == 1 at +0x44 when fan_stop_supported == false.
        pctrl[0x10 + 0x44] = 1;
        assert_eq!(fan.apply_policy_control(&pctrl), status::INVALID_ARGUMENT);
        assert!(!fan.policies[0].ctrl.fan_stop_enable);

        // Allow bFanStopEnable == 1 when supported, and verify bDefault == 1 still yields VBIOS default.
        fan.policies[0].fan_stop_supported = true;
        assert_eq!(fan.apply_policy_control(&pctrl), status::OK);
        assert!(fan.policies[0].ctrl.fan_stop_enable);
        let mut pctrl_def = [0u8; SIZE_580_POLICY_CONTROL];
        put_u32(&mut pctrl_def, 0x08, 1);
        pctrl_def[0x0c] = 1;
        assert_eq!(fan.encode_policy_control(&mut pctrl_def), status::OK);
        assert_eq!(get_u32(&pctrl_def, 0x10 + 0x08), 0x100);
        assert_eq!(pctrl_def[0x10 + 0x44], 0);

        // req_mask == 0 succeeds as no-op across all 6 mask-taking controls.
        let mut z_st = [0u8; SIZE_580_COOLER_STATUS];
        assert_eq!(fan.encode_cooler_status(&mut z_st), status::OK);
        assert_eq!(get_u32(&z_st, 0x04), 0);
        let mut z_cc = [0u8; SIZE_580_COOLER_CONTROL];
        assert_eq!(fan.encode_cooler_control(&mut z_cc), status::OK);
        assert_eq!(fan.apply_cooler_control(&z_cc), status::OK);
        let mut z_ps = [0u8; SIZE_580_POLICY_STATUS];
        assert_eq!(fan.encode_policy_status(50, 50_000, &mut z_ps), status::OK);
        let mut z_pc = [0u8; SIZE_580_POLICY_CONTROL];
        assert_eq!(fan.encode_policy_control(&mut z_pc), status::OK);
        assert_eq!(fan.apply_policy_control(&z_pc), status::OK);

        // Oversized buffers are rejected with INVALID_PARAM_STRUCT (`!= SIZE_...`).
        let mut oversized_cc = [0u8; SIZE_580_COOLER_CONTROL + 4];
        assert_eq!(
            fan.encode_cooler_control(&mut oversized_cc),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            fan.apply_cooler_control(&oversized_cc),
            status::INVALID_PARAM_STRUCT
        );
        let mut oversized_pi = [0u8; SIZE_580_POLICY_INFO + 4];
        assert_eq!(
            fan.encode_policy_info(&mut oversized_pi),
            status::INVALID_PARAM_STRUCT
        );
        let mut oversized_ps = [0u8; SIZE_580_POLICY_STATUS + 4];
        assert_eq!(
            fan.encode_policy_status(50, 0, &mut oversized_ps),
            status::INVALID_PARAM_STRUCT
        );
        let mut oversized_pc = [0u8; SIZE_580_POLICY_CONTROL + 4];
        assert_eq!(
            fan.encode_policy_control(&mut oversized_pc),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            fan.apply_policy_control(&oversized_pc),
            status::INVALID_PARAM_STRUCT
        );

        // Save/restore cooler control backup + teardown reset_controls_to_defaults.
        let mut backup = [CoolerControlBackup::EMPTY; MAX_FAN_SLOTS];
        fan.save_cooler_controls_into(&mut backup);
        fan.coolers[0].level_sim_active = true;
        fan.coolers[0].pwm_min = pct_to_fxp16_16(50);
        fan.restore_cooler_controls(&backup);
        assert!(!fan.coolers[0].level_sim_active);
        assert_eq!(fan.coolers[0].pwm_min, pct_to_fxp16_16(30));

        fan.coolers[0].rpm_min = 1500;
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].reset_controls_to_defaults();
        assert_eq!(fan.coolers[0].rpm_min, 1000);
        assert!(!fan.coolers[0].pwm_sim_active);

        // Disjoint manual PWM bounds (0..20% vs VBIOS 30..100%) are rejected before committing,
        // while overlapping bounds (10..80% -> intersection 30..80%) succeed.
        let mut bounds_ctrl = [0u8; SIZE_580_COOLER_CONTROL];
        put_u32(&mut bounds_ctrl, 0x08, 0x1);
        assert_eq!(fan.encode_cooler_control(&mut bounds_ctrl), status::OK);
        bounds_ctrl[0x10 + 0x0c] = 1;
        put_u32(&mut bounds_ctrl, 0x10 + 0x10, pct_to_fxp16_16(20));
        put_u32(&mut bounds_ctrl, 0x10 + 0x14, 0);
        put_u32(&mut bounds_ctrl, 0x10 + 0x18, pct_to_fxp16_16(20));
        assert_eq!(
            fan.apply_cooler_control(&bounds_ctrl),
            status::INVALID_ARGUMENT
        );
        assert!(!fan.coolers[0].is_manual());
        put_u32(&mut bounds_ctrl, 0x10 + 0x14, pct_to_fxp16_16(10));
        put_u32(&mut bounds_ctrl, 0x10 + 0x18, pct_to_fxp16_16(80));
        assert_eq!(fan.apply_cooler_control(&bounds_ctrl), status::OK);
        assert_eq!(
            fan.coolers[0].safe_hw_pwm_bounds(),
            (pct_to_fxp16_16(30), pct_to_fxp16_16(80))
        );
        fan.coolers[0].reset_controls_to_defaults();

        // GET_POLICY_STATUS `stopped` requires BOTH valid duty and valid RPM == 0.
        fan.policies[0].fan_stop_supported = true;
        fan.policies[0].ctrl.fan_stop_enable = true;
        fan.coolers[0].level_current = 0;
        fan.coolers[0].rpm_curr = 0;
        fan.coolers[0].pwm_valid = false;
        fan.coolers[0].rpm_valid = false;
        let mut stop_st = [0u8; SIZE_580_POLICY_STATUS];
        put_u32(&mut stop_st, 0x04, 1);
        assert_eq!(
            fan.encode_policy_status(30, 20_000, &mut stop_st),
            status::OK
        );
        assert_eq!(stop_st[0x08 + 0x20], 0);
        fan.coolers[0].pwm_valid = true;
        put_u32(&mut stop_st, 0x04, 1);
        assert_eq!(
            fan.encode_policy_status(30, 20_000, &mut stop_st),
            status::OK
        );
        assert_eq!(stop_st[0x08 + 0x20], 0);
        fan.coolers[0].rpm_valid = true;
        put_u32(&mut stop_st, 0x04, 1);
        assert_eq!(
            fan.encode_policy_status(30, 20_000, &mut stop_st),
            status::OK
        );
        assert_eq!(stop_st[0x08 + 0x20], 1);

        // Shared PwmSource conflict rejected while distinct PwmSources allow independent control.
        let mut dual = FanCoolerState::gv100_workstation_default();
        dual.coolers[0].pwm_source = PwmSource::ThermPwm;
        dual.coolers[0].pwm_source_resolved = true;
        dual.coolers[1] = dual.coolers[0];
        assert!(dual.has_shared_pwm_source_conflict(0b11, 0b11, 0));
        assert!(dual.has_shared_pwm_source_conflict(0b10, 0b10, 0b01));
        assert!(!dual.has_shared_pwm_source_conflict(0b00, 0b01, 0b01));
        // Baseline-capture guard: override on cooler 0 blocks baseline capture on cooler 1 when
        // both share ThermPwm, clears once override clears, and never blocks distinct PmgrFan.
        let shared_sources = [
            (true, true, PwmSource::ThermPwm),
            (true, true, PwmSource::ThermPwm),
        ];
        assert!(pwm_source_has_override(&shared_sources, 0b01, 0));
        assert!(pwm_source_has_override(&shared_sources, 0b01, 1));
        assert!(!pwm_source_has_override(&shared_sources, 0b00, 1));
        let distinct_sources = [
            (true, true, PwmSource::ThermPwm),
            (true, true, PwmSource::PmgrFan),
        ];
        assert!(pwm_source_has_override(&distinct_sources, 0b01, 0));
        assert!(!pwm_source_has_override(&distinct_sources, 0b01, 1));
        dual.coolers[1].pwm_source = PwmSource::PmgrFan;
        assert!(!dual.has_shared_pwm_source_conflict(0b11, 0b11, 0));
        assert!(!dual.has_shared_pwm_source_conflict(0b10, 0b10, 0b01));
    }

    #[test]
    fn sci_fan_pwm_source_resolution_read_and_write_match_580() {
        // Pin 16 + outHwEnum=0 + off_en/on_en + SCI_FAN_CFG0[27]=1 resolves to PwmSource::SciFan.
        let mut cfg = VbiosFanConfig::EMPTY;
        cfg.coolers[0].active = true;
        cfg.coolers[0].gpio_pin = SCI_FAN_GPIO_PIN;
        cfg.coolers[0].gpio_sci_fan_eligible = true;
        cfg.coolers[0].pwm_source_resolved = false;
        cfg.coolers[0].pwm_inverted = true;

        let mut io = MockBar0::new();
        io.set(NV_GPIO_OUTPUT_CNTL_BASE + 16 * 4, 0x0000_0000)
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080)
            .set(NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 734); // stale bit 31 + ~68% raw -> ~32% inverted
        cfg.resolve_pwm_sources_from_gpio(&mut io);
        assert_eq!(cfg.coolers[0].pwm_source, PwmSource::SciFan);
        assert!(cfg.coolers[0].pwm_source_resolved);

        // Read live duty (~32%).
        let duty = read_pwm_duty_fxp16_16(&mut io, PwmSource::SciFan, true)
            .unwrap()
            .unwrap();
        let pct = (u64::from(duty) * 100 + 0x8000) >> 16;
        assert_eq!(pct, 32);

        // Write 50% (inverted => hi = 540): clears stale bit 31 first, writes CFG0, writes CFG1|bit31,
        // then waits for bit 31 (PENDING) to clear before returning Ok.
        io.push_reads(
            NV_PGC6_SCI_FAN_CFG1,
            &[
                SCI_FAN_CFG1_UPDATE_TRIGGER | 734,
                SCI_FAN_CFG1_UPDATE_TRIGGER | 540,
                540,
            ],
        );
        let mut sci_delays = 0u32;
        let applied = write_pwm_duty_fxp16_16(
            &mut io,
            PwmSource::SciFan,
            pct_to_fxp16_16(50),
            0,
            FXP16_16_ONE,
            true,
            |_| sci_delays += 1,
        )
        .unwrap();
        assert_eq!(applied, pct_to_fxp16_16(50));
        assert_eq!(sci_delays, 1);
        assert_eq!(
            io.writes.as_slice(),
            &[
                (NV_PGC6_SCI_FAN_CFG1, 734),
                (NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080),
                (NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 540),
            ]
        );

        // Stuck bit 31 after SCI_FAN duty write returns post-write TIMEOUT so callers roll back.
        let mut stuck = MockBar0::new();
        stuck
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080)
            .set(NV_PGC6_SCI_FAN_CFG1, 734);
        let mut stuck_delays = 0u32;
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut stuck,
                PwmSource::SciFan,
                pct_to_fxp16_16(50),
                0,
                FXP16_16_ONE,
                true,
                |_| stuck_delays += 1,
            ),
            Err(PwmWriteError {
                status: NvStatus(0x65),
                hw_may_have_changed: true,
            })
        );
        assert_eq!(stuck_delays, PWM_PENDING_POLL_LIMIT - 1);

        // Trigger-clear followed by CFG0 write error or dropped final CFG1 write reports
        // hw_may_have_changed=true because bit 31 was already cleared.
        let mut cfg0_fail = MockBar0::new();
        cfg0_fail
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080)
            .set(NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 734)
            .push_write_err(NV_PGC6_SCI_FAN_CFG0, NvStatus(0x40));
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut cfg0_fail,
                PwmSource::SciFan,
                pct_to_fxp16_16(50),
                0,
                FXP16_16_ONE,
                true,
                |_| {},
            ),
            Err(PwmWriteError {
                status: NvStatus(0x40),
                hw_may_have_changed: true,
            })
        );
        let mut dropped_after_clear = MockBar0::new();
        dropped_after_clear
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080)
            .set(NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 734)
            .push_reads(
                NV_PGC6_SCI_FAN_CFG1,
                &[SCI_FAN_CFG1_UPDATE_TRIGGER | 734, 734],
            );
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut dropped_after_clear,
                PwmSource::SciFan,
                pct_to_fxp16_16(50),
                0,
                FXP16_16_ONE,
                true,
                |_| {},
            ),
            Err(PwmWriteError {
                status: status::INSUFFICIENT_PERMISSIONS,
                hw_may_have_changed: true,
            })
        );

        // Writable SCI_FAN at same duty (50% -> hi == 540): probes shadowed write with bit 31
        // clear, restores exact `raw1`, and returns `Ok` with 0 delays when no update is pending.
        io.set(NV_PGC6_SCI_FAN_CFG1, 540);
        io.clear_logs();
        let same_ok = write_pwm_duty_fxp16_16(
            &mut io,
            PwmSource::SciFan,
            pct_to_fxp16_16(50),
            0,
            FXP16_16_ONE,
            true,
            |_| panic!("no delay expected when bit 31 is already clear"),
        )
        .unwrap();
        assert_eq!(same_ok, pct_to_fxp16_16(50));
        assert_eq!(
            io.writes.as_slice(),
            &[(NV_PGC6_SCI_FAN_CFG1, 541), (NV_PGC6_SCI_FAN_CFG1, 540)]
        );
        assert_eq!(io.get(NV_PGC6_SCI_FAN_CFG1), 540);

        // Same-duty probe when CFG1 = UPDATE_TRIGGER | 540: waits for bit 31 to clear before
        // returning Ok, and returns post-write TIMEOUT if bit 31 stays pending.
        let mut same_clear = MockBar0::new();
        same_clear
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080)
            .set(NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 540)
            .push_reads(
                NV_PGC6_SCI_FAN_CFG1,
                &[
                    SCI_FAN_CFG1_UPDATE_TRIGGER | 540, // initial raw1
                    541,                               // probe readback
                    SCI_FAN_CFG1_UPDATE_TRIGGER | 540, // restore readback (still pending)
                    540,                               // completion poll clears bit 31
                ],
            );
        let mut same_clear_delays = 0u32;
        assert_eq!(
            write_pwm_duty_fxp16_16(
                &mut same_clear,
                PwmSource::SciFan,
                pct_to_fxp16_16(50),
                0,
                FXP16_16_ONE,
                true,
                |_| same_clear_delays += 1,
            ),
            Ok(pct_to_fxp16_16(50))
        );
        assert_eq!(same_clear_delays, 1);

        let mut same_stuck = MockBar0::new();
        same_stuck
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1080)
            .set(NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 540);
        let mut same_stuck_delays = 0u32;
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut same_stuck,
                PwmSource::SciFan,
                pct_to_fxp16_16(50),
                0,
                FXP16_16_ONE,
                true,
                |_| same_stuck_delays += 1,
            ),
            Err(PwmWriteError {
                status: NvStatus(0x65),
                hw_may_have_changed: true,
            })
        );
        assert_eq!(same_stuck_delays, PWM_PENDING_POLL_LIMIT - 1);

        // Priv-locked SCI_FAN (writes silently dropped by Level-2 mask, as on Quadro GV100):
        // must fail closed with pre-write INSUFFICIENT_PERMISSIONS (even when bit 31 is set)
        // both when changing duty AND when the requested duty matches current hardware `CFG1`.
        let mut locked = MockBar0::new();
        locked
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(
                NV_PGC6_SCI_FAN_CFG1,
                SCI_FAN_CFG1_UPDATE_TRIGGER | 0x2ea, // 746 / 1000 raw -> 254 / 1000 inverted (~25.4%)
            )
            .set_read_only(NV_PGC6_SCI_FAN_CFG0)
            .set_read_only(NV_PGC6_SCI_FAN_CFG1);
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut locked,
                PwmSource::SciFan,
                pct_to_fxp16_16(70),
                0,
                FXP16_16_ONE,
                true,
                |_| panic!("priv-locked SCI_FAN must fail immediately without polling"),
            ),
            Err(PwmWriteError {
                status: status::INSUFFICIENT_PERMISSIONS,
                hw_may_have_changed: false,
            })
        );
        // Same-duty write on priv-locked SCI_FAN with bit 31 set must fail immediately (0 delays):
        let same_duty = read_pwm_duty_fxp16_16(&mut locked, PwmSource::SciFan, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut locked,
                PwmSource::SciFan,
                same_duty,
                0,
                FXP16_16_ONE,
                true,
                |_| panic!("priv-locked same-duty probe must fail immediately without polling"),
            ),
            Err(PwmWriteError {
                status: status::INSUFFICIENT_PERMISSIONS,
                hw_may_have_changed: false,
            })
        );
    }

    #[test]
    fn apply_sample_history_preserves_rpm_last_across_skipped_and_repeated_polls() {
        let mut cooler = CoolerState::EMPTY;
        cooler.active = true;
        let mut hist = CoolerSampleHistory::EMPTY;

        let mk = |rpm: u32, pct: u8| LiveCoolerSample {
            rpm_curr: rpm,
            rpm_valid: true,
            level_current: pct_to_fxp16_16(pct),
            pwm_valid: true,
            pwm_update_pending: false,
            max_fan_active: false,
        };

        // Generation 0 (no captured sample yet) is a no-op.
        cooler.apply_sample_history(hist);
        assert!(!cooler.rpm_valid);
        assert_eq!((cooler.rpm_curr, cooler.rpm_last), (0, 0));

        // Poll 1 captures 1200 RPM -> (1200, 0).
        hist.record(mk(1200, 40));
        cooler.apply_sample_history(hist);
        assert_eq!(
            (cooler.rpm_curr, cooler.rpm_last, cooler.sample_gen),
            (1200, 0, 1)
        );

        // Repeated GET_STATUS sync on the same sample must NOT advance rpm_last.
        cooler.apply_sample_history(hist);
        assert_eq!((cooler.rpm_curr, cooler.rpm_last), (1200, 0));

        // Caller skips Poll 2 (1800 RPM); Poll 3 captures 2000 RPM.
        // Next GET_STATUS sync MUST observe rpm_last == 1800 (previous captured sample), NOT 1200!
        hist.record(mk(1800, 55));
        hist.record(mk(2000, 60));
        cooler.apply_sample_history(hist);
        assert_eq!(
            (cooler.rpm_curr, cooler.rpm_last, cooler.sample_gen),
            (2000, 1800, 3)
        );

        // Repeated sync on gen 3 still preserves rpm_last = 1800.
        cooler.apply_sample_history(hist);
        assert_eq!((cooler.rpm_curr, cooler.rpm_last), (2000, 1800));

        // Distinct new sample (gen 4) with EQUAL RPM (2000) advances rpm_last to 2000.
        hist.record(mk(2000, 60));
        cooler.apply_sample_history(hist);
        assert_eq!(
            (cooler.rpm_curr, cooler.rpm_last, cooler.sample_gen),
            (2000, 2000, 4)
        );
    }

    #[test]
    fn recovery_record_restores_across_unresolved_restart_and_refuses_board_replacement() {
        let uuid_a = [0x11u8; 16];
        let uuid_b = [0x22u8; 16];
        let dev_a = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some(uuid_a),
        };
        let dev_same_model_other_board = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some(uuid_b),
        };
        let dev_same_model_no_uuid = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: None,
        };
        let dev_b = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1d81_10de,
            pci_subsys_id: 0x121b_10de,
            unique_board_id: Some(uuid_b),
        };
        let boot_duty = pct_to_fxp16_16(30);
        let manual_duty = pct_to_fxp16_16(70);

        // 1. Initial boot on dev_a: cooler 0 resolves to SCI_FAN (inverted = true).
        let mut rec = FanOverrideRecovery::EMPTY;
        assert!(!rec.rebind_device(dev_a));
        let session1_gen = rec.binding_gen;
        let mut io = MockBar0::new();
        io.set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, 700); // 30% inverted (1000 - 700 = 300)

        let init_sources = [
            (true, true, PwmSource::SciFan),
            (false, false, PwmSource::ThermPwm),
        ];
        rec.capture_baseline_from_poll(0, boot_duty, false, PwmSource::SciFan, true, &init_sources);
        assert_eq!(
            rec.saved[0],
            Some(SavedPwmRecovery {
                duty_fxp: boot_duty,
                pwm_source: PwmSource::SciFan,
                pwm_inverted: true,
                device: dev_a,
                binding_gen: session1_gen,
            })
        );

        // Apply manual override (70% inverted -> raw hi = 300).
        io.push_reads(NV_PGC6_SCI_FAN_CFG1, &[700, 300]);
        assert_eq!(
            write_pwm_duty_fxp16_16_checked(
                &mut io,
                PwmSource::SciFan,
                manual_duty,
                0,
                FXP16_16_ONE,
                true,
                |_| {},
            ),
            Ok(manual_duty)
        );
        rec.applied_mask |= 1;

        // 2. Same-device restart (matching unique_board_id): rebind preserves recovery while
        // advancing binding_gen, even when transient GPIO/SCI_FAN read failure leaves cooler 0
        // unresolved (defaulting to ThermPwm).
        assert!(rec.rebind_device(dev_a));
        assert_ne!(rec.binding_gen, session1_gen);
        assert_eq!(rec.applied_mask, 1);

        let mut vbios_cfg = VbiosFanConfig::EMPTY;
        vbios_cfg.coolers[0].active = true;
        vbios_cfg.coolers[0].gpio_pin = SCI_FAN_GPIO_PIN;
        vbios_cfg.coolers[0].gpio_sci_fan_eligible = true;
        vbios_cfg.coolers[0].pwm_source_resolved = false;
        vbios_cfg.coolers[0].pwm_source = PwmSource::ThermPwm;
        vbios_cfg.coolers[0].pwm_inverted = false;
        vbios_cfg.policies[0].active = true;
        let mut fault_io = MockBar0::new();
        fault_io
            .set(
                NV_GPIO_OUTPUT_CNTL_BASE + u32::from(SCI_FAN_GPIO_PIN) * 4,
                0xffff_ffff,
            )
            .set(NV_PGC6_SCI_FAN_CFG0, 0xffff_ffff);
        vbios_cfg.resolve_pwm_sources_from_gpio(&mut fault_io);
        assert!(!vbios_cfg.coolers[0].pwm_source_resolved);

        let mut fan = FanCoolerState::new();
        fan.apply_vbios_config(&vbios_cfg);
        assert!(!fan.coolers[0].pwm_source_resolved);

        // Even while cooler 0 is unresolved, a second cooler on SCI_FAN still sees the override
        // conflict via the retained recovery record.
        fan.coolers[1].active = true;
        fan.coolers[1].pwm_source = PwmSource::SciFan;
        fan.coolers[1].pwm_source_resolved = true;
        assert!(fan.has_shared_pwm_source_conflict_with_recovery(
            0b10,
            0b10,
            rec.applied_mask,
            &rec,
            Some(dev_a),
        ));
        let unresolved_sources = [
            (true, false, PwmSource::ThermPwm),
            (true, true, PwmSource::SciFan),
        ];
        assert!(rec.pwm_source_overridden(&unresolved_sources, 1));

        // 3. Board-replacement identity mismatch (different SKU dev_b, same-model different UUID,
        // same-model missing UUID after rebind, or None) must ALL fail closed with 0 writes.
        let mut mismatch_io = MockBar0::new();
        mismatch_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, 300);
        for bad_dev in [
            Some(dev_b),
            Some(dev_same_model_other_board),
            Some(dev_same_model_no_uuid),
            None,
        ] {
            assert_eq!(
                rec.restore_cooler(0, &mut mismatch_io, bad_dev, |_| {}),
                Err(PwmWriteError::pre_write(status::INVALID_STATE))
            );
            assert_eq!(
                rec.restore_all_on_teardown(&mut mismatch_io, bad_dev, &mut |_| {}),
                0
            );
        }
        assert!(mismatch_io.writes.is_empty());
        assert_eq!(rec.applied_mask, 1);

        // 4. AUTO restore on dev_a while cooler 0 is still unresolved restores 30% to SCI_FAN
        // (raw hi = 700, inverted = true) and clears the recovery record once confirmed.
        let mut auto_io = MockBar0::new();
        auto_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .push_reads(NV_PGC6_SCI_FAN_CFG1, &[300, 700]);
        let mut auto_rec = rec;
        assert_eq!(
            auto_rec.restore_cooler(0, &mut auto_io, Some(dev_a), |_| {}),
            Ok(boot_duty)
        );
        assert_eq!(auto_rec.applied_mask, 0);
        assert_eq!(auto_rec.saved[0], None);
        assert_eq!(
            auto_io.writes.as_slice(),
            &[
                (NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000),
                (NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 700),
            ]
        );

        // 5. Teardown restore on dev_a while cooler 0 is still unresolved also restores 30% to
        // SCI_FAN and clears applied_mask + saved[0].
        let mut td_io = MockBar0::new();
        td_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .push_reads(NV_PGC6_SCI_FAN_CFG1, &[300, 700]);
        let mut td_rec = rec;
        assert_eq!(
            td_rec.restore_all_on_teardown(&mut td_io, Some(dev_a), &mut |_| {}),
            1
        );
        assert_eq!(td_rec.applied_mask, 0);
        assert_eq!(td_rec.saved[0], None);
        assert_eq!(
            td_io.writes.as_slice(),
            &[
                (NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000),
                (NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 700),
            ]
        );

        // 6. Rebinding the slot to a replacement board (different SKU, same-model different UUID,
        // or missing UUID) drops dev_a's stale recovery record cleanly.
        for bad_dev in [dev_b, dev_same_model_other_board, dev_same_model_no_uuid] {
            let mut replaced_rec = rec;
            assert!(!replaced_rec.rebind_device(bad_dev));
            assert_eq!(replaced_rec.device, Some(bad_dev));
            assert_eq!(replaced_rec.applied_mask, 0);
            assert_eq!(replaced_rec.saved[0], None);
        }

        // 7. Two-phase PCI probe rebind (`rebind_device_defer_unique_check` + `confirm_live_device`):
        // - Refuses writes while probe-time UUID is `None`;
        // - Transiently unavailable UUID (`None`) PRESERVES the recovery record (DeferredUnavailable)
        //   while authorizing 0 writes, so a subsequent fuse read returning `dev_a` can still
        //   confirm and restore!
        // - Confirmed mismatch (`dev_same_model_other_board`) clears stale recovery immediately.
        let mut two_phase = rec;
        assert!(two_phase.rebind_device_defer_unique_check(dev_same_model_no_uuid));
        assert!(two_phase.needs_live_device_confirmation());
        assert_eq!(
            two_phase.restore_cooler(0, &mut mismatch_io, Some(dev_same_model_no_uuid), |_| {}),
            Err(PwmWriteError::pre_write(status::INVALID_STATE))
        );
        let mut tp_same = two_phase;
        assert_eq!(
            tp_same.confirm_live_device(dev_a),
            LiveDeviceConfirm::Confirmed
        );
        assert!(!tp_same.needs_live_device_confirmation());
        assert_eq!(tp_same.applied_mask, 1);

        let mut tp_other = two_phase;
        assert_eq!(
            tp_other.confirm_live_device(dev_same_model_other_board),
            LiveDeviceConfirm::MismatchCleared
        );
        assert_eq!(tp_other.applied_mask, 0);
        assert_eq!(tp_other.saved[0], None);

        let mut tp_unreadable = two_phase;
        assert_eq!(
            tp_unreadable.confirm_live_device(dev_same_model_no_uuid),
            LiveDeviceConfirm::DeferredUnavailable
        );
        assert!(tp_unreadable.needs_live_device_confirmation());
        assert_eq!(tp_unreadable.applied_mask, 1);
        assert!(tp_unreadable.saved[0].is_some());
        assert_eq!(
            tp_unreadable.restore_cooler(0, &mut mismatch_io, Some(dev_same_model_no_uuid), |_| {}),
            Err(PwmWriteError::pre_write(status::INVALID_STATE))
        );
        assert!(mismatch_io.writes.is_empty());
        // Once the next fuse read succeeds with `dev_a`, the preserved record confirms and restores!
        assert_eq!(
            tp_unreadable.confirm_live_device(dev_a),
            LiveDeviceConfirm::Confirmed
        );
        assert!(!tp_unreadable.needs_live_device_confirmation());
        let mut late_restore_io = MockBar0::new();
        late_restore_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .push_reads(NV_PGC6_SCI_FAN_CFG1, &[300, 700]);
        assert_eq!(
            tp_unreadable.restore_cooler(0, &mut late_restore_io, Some(dev_a), |_| {}),
            Ok(boot_duty)
        );
        assert_eq!(tp_unreadable.applied_mask, 0);
        assert_eq!(tp_unreadable.saved[0], None);

        // 8. Same-session restore STILL works without fuse UUID (`unique_board_id: None`), while
        // a subsequent PCI rebind from an un-UUID'd session fails closed immediately.
        let mut no_uuid_rec = FanOverrideRecovery::EMPTY;
        assert!(!no_uuid_rec.rebind_device(dev_same_model_no_uuid));
        no_uuid_rec.capture_baseline_from_poll(
            0,
            boot_duty,
            false,
            PwmSource::SciFan,
            true,
            &init_sources,
        );
        no_uuid_rec.applied_mask = 1;
        let mut same_sess_io = MockBar0::new();
        same_sess_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .push_reads(NV_PGC6_SCI_FAN_CFG1, &[300, 700]);
        let mut same_sess_restore = no_uuid_rec;
        assert_eq!(
            same_sess_restore.restore_cooler(
                0,
                &mut same_sess_io,
                Some(dev_same_model_no_uuid),
                |_| {},
            ),
            Ok(boot_duty)
        );
        assert!(!no_uuid_rec.rebind_device_defer_unique_check(dev_same_model_no_uuid));
        assert_eq!(no_uuid_rec.applied_mask, 0);
        assert_eq!(no_uuid_rec.saved[0], None);

        // 9. `FanDeviceIdentity::read_from_bar0` derives `Some(unique_board_id)` from live fuses
        // and falls back to `unique_board_id: None` on PRI fuse fault without failing static read.
        let mut bar0_io = MockBar0::new();
        bar0_io
            .set(0x0000_0000, 0x1400_00a1)
            .set(0x0000_0a00, 0x0000_0010)
            .set(0x0008_8000, 0x1dba_10de)
            .set(0x0008_802c, 0x121a_10de)
            .set(0x0002_125c, 0x1111_2222)
            .set(0x0002_1260, 0x3333_4444)
            .set(0x0002_1264, 0x5555_6666)
            .set(0x0002_1268, 0x7777_8888)
            .set(0x0002_126c, 0x9999_aaaa)
            .set(0x0002_1270, 0xbbbb_cccc)
            .set(0x0002_1274, 0xdddd_eeee);
        let live_id = FanDeviceIdentity::read_from_bar0(&mut bar0_io).unwrap();
        assert_eq!(live_id.boot0, 0x1400_00a1);
        assert!(live_id.unique_board_id.is_some());
        bar0_io.set(0x0002_125c, 0xbad0_0001);
        let fault_fuse_id = FanDeviceIdentity::read_from_bar0(&mut bar0_io).unwrap();
        assert_eq!(fault_fuse_id.boot0, 0x1400_00a1);
        assert_eq!(fault_fuse_id.unique_board_id, None);
    }

    #[test]
    fn pending_pwm_update_trigger_blocks_baseline_capture_and_pre_write_read() {
        let dev = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some([0x33u8; 16]),
        };
        let mut io = MockBar0::new();
        io.set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, SCI_FAN_CFG1_UPDATE_TRIGGER | 400) // 60% inverted, pending
            .set(NV_THERM_FAN_TACH, 15_000); // 2000 RPM @ 2 pulses/rev

        let raw = read_pwm_raw(&mut io, PwmSource::SciFan).unwrap();
        assert_eq!(
            raw,
            PwmRawSample {
                period: 1000,
                hi: 400,
                update_pending: true,
            }
        );
        assert_eq!(
            read_latched_pwm_duty_fxp16_16(&mut io, PwmSource::SciFan, true),
            Ok(None)
        );

        // Pending shadow duty MUST NOT be published as valid PWM, while valid tach RPM stays
        // independent and readable.
        let pending_sample =
            poll_cooler_hardware(&mut io, PwmSource::SciFan, true, true, true, 2, 0);
        assert!(!pending_sample.pwm_valid);
        assert!(pending_sample.pwm_update_pending);
        assert!(pending_sample.rpm_valid);
        assert_eq!(pending_sample.rpm_curr, 2000);

        let mut rec = FanOverrideRecovery::EMPTY;
        rec.device = Some(dev);
        let sources = [
            (true, true, PwmSource::SciFan),
            (false, false, PwmSource::ThermPwm),
        ];
        rec.capture_baseline_from_poll(
            0,
            pending_sample.level_current,
            pending_sample.pwm_update_pending,
            PwmSource::SciFan,
            true,
            &sources,
        );
        assert_eq!(
            rec.saved[0], None,
            "pending update sample must not capture restore baseline"
        );

        // Pre-write manual SET must also fail closed without writing BAR0 while bit 31 is set.
        let mut fan = FanCoolerState::gv100_workstation_default();
        fan.coolers[0].pwm_source = PwmSource::SciFan;
        fan.coolers[0].pwm_source_resolved = true;
        fan.coolers[0].pwm_inverted = true;
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].pwm_sim = pct_to_fxp16_16(80);
        let backup = [CoolerControlBackup::EMPTY; MAX_FAN_SLOTS];
        let out = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            1,
            Some(dev),
            &mut rec,
            &backup,
            |_| {},
            || 0,
        );
        assert_eq!(out.err, Some(status::INVALID_STATE));
        assert_eq!(out.hw_applied, 0);
        assert!(io.writes.is_empty());

        // Once bit 31 clears and the real active duty (30% inverted -> hi = 700) is latched,
        // the next poll captures the true baseline.
        io.set(NV_PGC6_SCI_FAN_CFG1, 700);
        let latched_sample =
            poll_cooler_hardware(&mut io, PwmSource::SciFan, true, true, false, 0, 0);
        assert!(latched_sample.pwm_valid);
        assert!(!latched_sample.pwm_update_pending);
        rec.capture_baseline_from_poll(
            0,
            latched_sample.level_current,
            latched_sample.pwm_update_pending,
            PwmSource::SciFan,
            true,
            &sources,
        );
        assert_eq!(rec.saved[0].map(|r| r.duty_fxp), Some(pct_to_fxp16_16(30)));
    }

    #[test]
    fn manual_set_uses_fresh_pre_write_duty_for_undo_and_commits_fresh_restore_baseline() {
        let dev = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some([0x44u8; 16]),
        };
        let stale_duty = pct_to_fxp16_16(30);
        let live_duty_1 = pct_to_fxp16_16(55);
        let live_duty_2 = pct_to_fxp16_16(62);
        let manual_duty = pct_to_fxp16_16(80);

        let mut fan = FanCoolerState::gv100_workstation_default();
        fan.coolers[0].pwm_source = PwmSource::ThermPwm;
        fan.coolers[0].pwm_source_resolved = true;
        fan.coolers[0].pwm_inverted = false;
        fan.coolers[1] = fan.coolers[0];
        fan.coolers[1].pwm_source = PwmSource::PmgrPwm;
        fan.coolers[1].pwm_source_resolved = false; // forces cooler 1 pre-write NOT_SUPPORTED

        let mut rec = FanOverrideRecovery::EMPTY;
        rec.device = Some(dev);
        // Simulate an older saved baseline (30%) left from an earlier poll or failed call while
        // hw_applied is clear (AUTO).
        rec.saved[0] = Some(SavedPwmRecovery {
            duty_fxp: stale_duty,
            pwm_source: PwmSource::ThermPwm,
            pwm_inverted: false,
            device: dev,
            binding_gen: rec.binding_gen,
        });

        let mut backup = [CoolerControlBackup::EMPTY; MAX_FAN_SLOTS];
        fan.save_cooler_controls_into(&mut backup);
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].pwm_sim = manual_duty;
        fan.coolers[1].pwm_sim_active = true;
        fan.coolers[1].pwm_sim = pct_to_fxp16_16(75);

        // Hardware AUTO fan curve has since moved cooler 0 to 55% (hi = 550 / 1000).
        let mut io = MockBar0::new();
        io.set(NV_THERM_PWM0, 1000).set(NV_THERM_PWM1, 550);

        let out = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b11,
            Some(dev),
            &mut rec,
            &backup,
            |_| {},
            || 0,
        );
        assert_eq!(out.err, Some(status::NOT_SUPPORTED));
        assert_eq!(out.hw_applied, 0);
        assert_eq!(out.unconfirmed_add_mask, 0);
        // Cooler 0 wrote 80% (800), then undo restored FRESH 55% (550), NOT stale 30% (300).
        let pwm1_writes: std::vec::Vec<u32> = io
            .writes
            .iter()
            .filter(|(reg, _)| *reg == NV_THERM_PWM1)
            .map(|(_, val)| *val & THERM_PWM_VALUE_MASK)
            .collect();
        assert_eq!(pwm1_writes, std::vec![800, 550]);
        assert_eq!(
            read_pwm_duty_fxp16_16(&mut io, PwmSource::ThermPwm, false),
            Ok(Some(live_duty_1))
        );

        // Now hardware moves to 62% (620) in AUTO, and a single-cooler manual SET (80%) succeeds:
        // recovery.saved[0] MUST update from stale 30% to fresh 62% so subsequent AUTO restore
        // never restores the stale 30% duty!
        io.set(NV_THERM_PWM1, 620);
        io.writes.clear();
        fan.restore_cooler_controls(&backup);
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].pwm_sim = manual_duty;
        let ok_out = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b01,
            Some(dev),
            &mut rec,
            &backup,
            |_| {},
            || 0,
        );
        assert_eq!(ok_out.err, None);
        assert_eq!(ok_out.hw_applied, 0b01);
        assert_eq!(ok_out.confirmed_mask, 0b01);
        assert_eq!(rec.saved[0].map(|r| r.duty_fxp), Some(live_duty_2));
    }

    #[test]
    fn post_write_fault_skips_nested_undo_on_faulting_cooler_and_marks_unconfirmed_mode() {
        let dev = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some([0x55u8; 16]),
        };

        // Two-cooler board: cooler 0 on THERM_PWM, cooler 1 on SCI_FAN.
        let mut fan = FanCoolerState::gv100_workstation_default();
        fan.coolers[0].pwm_source = PwmSource::ThermPwm;
        fan.coolers[0].pwm_source_resolved = true;
        fan.coolers[0].pwm_inverted = false;
        fan.coolers[0].rpm_curr = 2100;
        fan.coolers[0].rpm_valid = true;
        fan.coolers[0].level_current = pct_to_fxp16_16(40);
        fan.coolers[0].pwm_valid = true;
        fan.coolers[1] = fan.coolers[0];
        fan.coolers[1].pwm_source = PwmSource::SciFan;
        fan.coolers[1].pwm_source_resolved = true;
        fan.coolers[1].pwm_inverted = true;

        let mut backup = [CoolerControlBackup::EMPTY; MAX_FAN_SLOTS];
        fan.save_cooler_controls_into(&mut backup);
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].pwm_sim = pct_to_fxp16_16(75);
        fan.coolers[1].pwm_sim_active = true;
        fan.coolers[1].pwm_sim = pct_to_fxp16_16(80);

        // Cooler 0 succeeds (400 -> 750), then cooler 1 accepts CFG1 write (hi = 200) but
        // UPDATE_TRIGGER stays stuck pending (post-write fault with hw_may_have_changed = true).
        let mut io = MockBar0::new();
        io.set(NV_THERM_PWM0, 1000)
            .set(NV_THERM_PWM1, 400)
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, 600); // 40% inverted latched before write
        let mut stuck_reads = std::vec![600u32, 600u32]; // pre-write read + initial CFG1 read
        stuck_reads.resize(
            2 + PWM_PENDING_POLL_LIMIT as usize + 4,
            SCI_FAN_CFG1_UPDATE_TRIGGER | 200,
        );
        io.push_reads(NV_PGC6_SCI_FAN_CFG1, &stuck_reads);

        let mut rec = FanOverrideRecovery::EMPTY;
        rec.device = Some(dev);
        let out = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b11,
            Some(dev),
            &mut rec,
            &backup,
            |_| {},
            || 0,
        );
        assert_eq!(out.err, Some(NvStatus(0x65)));
        // Cooler 0 was cleanly undone (hw_applied bit 0 cleared); faulting cooler 1 retains
        // hw_applied bit 1 AND marks unconfirmed_add_mask bit 1, with fresh saved duty 40%.
        assert_eq!(out.hw_applied, 0b10);
        assert_eq!(out.unconfirmed_add_mask, 0b10);
        assert_eq!(rec.saved[1].map(|r| r.duty_fxp), Some(pct_to_fxp16_16(40)));
        // Earlier-succeeded cooler 0 received write (750) + undo (400).
        let therm_writes: std::vec::Vec<u32> = io
            .writes
            .iter()
            .filter(|(reg, _)| *reg == NV_THERM_PWM1)
            .map(|(_, val)| *val & THERM_PWM_VALUE_MASK)
            .collect();
        assert_eq!(therm_writes, std::vec![750, 400]);
        // Faulting cooler 1 received ONLY the single failing CFG1 write — ZERO nested undo writes!
        let sci_cfg1_writes: std::vec::Vec<u32> = io
            .writes
            .iter()
            .filter(|(reg, _)| *reg == NV_PGC6_SCI_FAN_CFG1)
            .map(|(_, val)| *val)
            .collect();
        assert_eq!(
            sci_cfg1_writes,
            std::vec![SCI_FAN_CFG1_UPDATE_TRIGGER | 200]
        );

        // Also verify AUTO restore branch post-write fault skips nested undo and marks unconfirmed,
        // and hwmon_snapshot_with_unconfirmed publishes pwm_enable = 0 while keeping valid RPM/PWM.
        fan.restore_cooler_controls(&backup);
        let mut restore_io = MockBar0::new();
        restore_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, 200);
        let mut restore_stuck = std::vec![200u32];
        restore_stuck.resize(
            1 + PWM_PENDING_POLL_LIMIT as usize + 4,
            SCI_FAN_CFG1_UPDATE_TRIGGER | 600,
        );
        restore_io.push_reads(NV_PGC6_SCI_FAN_CFG1, &restore_stuck);
        let restore_out = apply_hw_control_transaction(
            &mut restore_io,
            &mut fan,
            0b10,
            Some(dev),
            &mut rec,
            &backup,
            |_| {},
            || 0,
        );
        assert_eq!(restore_out.err, Some(NvStatus(0x65)));
        assert_eq!(restore_out.hw_applied, 0b10);
        assert_eq!(restore_out.unconfirmed_add_mask, 0b10);
        let restore_cfg1_writes: std::vec::Vec<u32> = restore_io
            .writes
            .iter()
            .filter(|(reg, _)| *reg == NV_PGC6_SCI_FAN_CFG1)
            .map(|(_, val)| *val)
            .collect();
        assert_eq!(
            restore_cfg1_writes,
            std::vec![SCI_FAN_CFG1_UPDATE_TRIGGER | 600],
            "AUTO restore post-write fault must not issue speculative nested undo write"
        );

        // hwmon_snapshot_with_unconfirmed reports pwm_enable = 0 (-ENODATA) while preserving
        // independently valid RPM and PWM readings; once a later AUTO restore confirms cleanly,
        // `confirmed_mask` clears unconfirmed mode and AUTO (2) returns.
        let mut unconfirmed_mask = restore_out.unconfirmed_add_mask;
        assert_eq!(
            fan.hwmon_snapshot_with_unconfirmed(0b01),
            Some((2100, fxp16_16_to_pwm255(pct_to_fxp16_16(40)), 0, true, true))
        );
        let mut confirm_io = MockBar0::new();
        confirm_io
            .set(NV_THERM_PWM0, 1000)
            .set(NV_THERM_PWM1, 400)
            .set(NV_THERM_FAN_TACH, 15_000) // 2000 RPM @ 2 pulses/rev
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .push_reads(NV_PGC6_SCI_FAN_CFG1, &[200, 600, 600]);
        let confirm_out = apply_hw_control_transaction(
            &mut confirm_io,
            &mut fan,
            0b10,
            Some(dev),
            &mut rec,
            &backup,
            |_| {},
            || 0,
        );
        assert_eq!(confirm_out.err, None);
        assert_eq!(confirm_out.hw_applied, 0);
        assert_eq!(confirm_out.confirmed_mask, 0b10);
        assert_eq!(rec.saved[1], None);
        unconfirmed_mask &= !confirm_out.confirmed_mask;
        assert_eq!(unconfirmed_mask, 0);
        assert_eq!(
            fan.hwmon_snapshot_with_unconfirmed(unconfirmed_mask),
            Some((2000, fxp16_16_to_pwm255(pct_to_fxp16_16(40)), 2, true, true))
        );
    }

    #[test]
    fn durable_uuid_and_deferred_rebind_gate_new_manual_overrides() {
        let dev_a = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some([0x11u8; 16]),
        };
        let dev_no_uuid = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: None,
        };
        let dev_b = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some([0x22u8; 16]),
        };

        let mut fan = FanCoolerState::gv100_workstation_default();
        fan.coolers[0].pwm_source = PwmSource::SciFan;
        fan.coolers[0].pwm_source_resolved = true;
        fan.coolers[0].pwm_inverted = true;
        fan.coolers[1] = fan.coolers[0];
        fan.coolers[1].pwm_source = PwmSource::ThermPwm;
        fan.coolers[1].pwm_source_resolved = true;
        fan.coolers[1].pwm_inverted = false;
        let backup = [CoolerControlBackup::EMPTY; MAX_FAN_SLOTS];

        // 1. Without durable unique_board_id, a new manual override MUST be refused pre-write
        //    (0 BAR0 writes) so no unrecoverable override is ever admitted.
        let mut idle_rec = FanOverrideRecovery::EMPTY;
        idle_rec.device = Some(dev_no_uuid);
        let mut io = MockBar0::new();
        io.set(NV_THERM_PWM0, 1000).set(NV_THERM_PWM1, 400);
        fan.coolers[1].pwm_sim_active = true;
        fan.coolers[1].pwm_sim = pct_to_fxp16_16(75);
        let refused = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b10,
            Some(dev_no_uuid),
            &mut idle_rec,
            &backup,
            |_| {},
            || 1,
        );
        assert_eq!(refused.err, Some(status::INVALID_STATE));
        assert_eq!(refused.hw_applied, 0);
        assert!(io.writes.is_empty());

        // 2. Deferred rebind with retained cooler-0 override from dev_a and unreadable UUID:
        //    manual SET on cooler 1 (distinct PWM source!) MUST be refused pre-write WITHOUT
        //    discarding cooler 0's retained recovery record.
        let mut deferred_rec = FanOverrideRecovery::EMPTY;
        deferred_rec.device = Some(dev_a);
        let saved_a = SavedPwmRecovery {
            duty_fxp: pct_to_fxp16_16(30),
            pwm_source: PwmSource::SciFan,
            pwm_inverted: true,
            device: dev_a,
            binding_gen: deferred_rec.binding_gen,
        };
        deferred_rec.saved[0] = Some(saved_a);
        deferred_rec.applied_mask = 0b01;
        assert!(deferred_rec.rebind_device_defer_unique_check(dev_no_uuid));
        let blocked = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b10,
            Some(dev_no_uuid),
            &mut deferred_rec,
            &backup,
            |_| {},
            || 2,
        );
        assert_eq!(blocked.err, Some(status::INVALID_STATE));
        assert!(!blocked.replacement_cleared);
        assert_eq!(deferred_rec.applied_mask, 0b01);
        assert_eq!(deferred_rec.saved[0], Some(saved_a));
        assert!(io.writes.is_empty());

        // 3. Once the replacement board's UUID (dev_b) IS confirmed, apply_hw_control_transaction
        //    clears cooler 0's old dev_a record FIRST and then admits cooler 1 cleanly on dev_b.
        let replaced_ok = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b10,
            Some(dev_b),
            &mut deferred_rec,
            &backup,
            |_| {},
            || 3,
        );
        assert_eq!(replaced_ok.err, None);
        assert!(replaced_ok.replacement_cleared);
        assert_eq!(replaced_ok.capture_seq, 3);
        assert_eq!(replaced_ok.hw_applied, 0b10);
        assert_eq!(deferred_rec.applied_mask, 0b10);
        assert_eq!(deferred_rec.saved[0], None);
        assert_eq!(deferred_rec.saved[1].map(|r| r.device), Some(dev_b));
        assert_eq!(
            deferred_rec.saved[1].map(|r| r.duty_fxp),
            Some(pct_to_fxp16_16(40))
        );

        // 4. Same-binding transient fuse read failure (unique_board_id == None) on a later manual
        //    SET MUST reject the new manual write WITHOUT downgrading `recovery.device.unique_board_id`
        //    to `None`, so a subsequent PCI reprobe still recognizes `dev_b` and preserves recovery.
        io.writes.clear();
        fan.coolers[1].pwm_sim = pct_to_fxp16_16(85);
        let failed_fuse = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            0b10,
            Some(dev_no_uuid),
            &mut deferred_rec,
            &backup,
            |_| {},
            || 4,
        );
        assert_eq!(failed_fuse.err, Some(status::INVALID_STATE));
        assert!(io.writes.is_empty());
        assert_eq!(deferred_rec.device, Some(dev_b));
        assert_eq!(deferred_rec.applied_mask, 0b10);
        // Reprobe with deferred UUID followed by live dev_b confirmation MUST still succeed!
        assert!(deferred_rec.rebind_device_defer_unique_check(dev_no_uuid));
        assert_eq!(
            deferred_rec.confirm_live_device(dev_b),
            LiveDeviceConfirm::Confirmed
        );
        assert_eq!(deferred_rec.applied_mask, 0b10);
        assert_eq!(deferred_rec.device, Some(dev_b));
    }

    #[test]
    fn encode_cooler_status_omits_cached_pwm_actual_while_pending_and_preserves_tach_and_target() {
        let mut fan = FanCoolerState::gv100_workstation_default();
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].pwm_sim = pct_to_fxp16_16(70);

        let mut hist = CoolerSampleHistory::EMPTY;
        hist.record_ordered(
            LiveCoolerSample {
                rpm_curr: 1800,
                rpm_valid: true,
                level_current: pct_to_fxp16_16(30),
                pwm_valid: true,
                pwm_update_pending: false,
                max_fan_active: false,
            },
            10,
        );
        fan.coolers[0].apply_sample_history(hist);

        // Next poll sees a pending 60% PWM update (pwm_valid = false) alongside valid 2200 RPM.
        hist.record_ordered(
            LiveCoolerSample {
                rpm_curr: 2200,
                rpm_valid: true,
                level_current: 0,
                pwm_valid: false,
                pwm_update_pending: true,
                max_fan_active: false,
            },
            11,
        );
        fan.coolers[0].apply_sample_history(hist);

        let mut st = [0u8; SIZE_580_COOLER_STATUS];
        put_u32(&mut st, 0x04, 0x1);
        assert_eq!(fan.encode_cooler_status(&mut st), status::OK);
        // Valid tach RPM + history + manual requested PWM remain independent of pending PWM:
        assert_eq!(get_u32(&st, 0x08 + 0x04), 2200); // rpmCurr
        assert_eq!(get_u32(&st, 0x08 + 0x2c), 1800); // rpmLast
        assert_eq!(get_u32(&st, 0x08 + 0x1c), pct_to_fxp16_16(70)); // pwmRequested
                                                                    // Pending PWM MUST NOT publish stale cached 30% as pwmCurrent or pwmActual:
        assert_eq!(get_u32(&st, 0x08 + 0x18), 0); // pwmCurrent
        assert_eq!(get_u32(&st, 0x08 + 0x24), 0); // pwmActual

        // Verify stale capture_seq (< last_capture_seq) is rejected and cannot reverse RPM history.
        assert_eq!(
            hist.record_ordered(
                LiveCoolerSample {
                    rpm_curr: 1500,
                    rpm_valid: true,
                    level_current: pct_to_fxp16_16(50),
                    pwm_valid: true,
                    pwm_update_pending: false,
                    max_fan_active: false,
                },
                10, // stale: < 11
            ),
            None
        );
        assert_eq!(
            (hist.rpm_curr, hist.rpm_last, hist.last_capture_seq),
            (2200, 1800, 11)
        );
    }

    #[test]
    fn retained_recovery_target_mismatch_restores_old_source_before_writing_new_source() {
        let dev = FanDeviceIdentity {
            boot0: 0x1400_00a1,
            pci_device_id: 0x1dba_10de,
            pci_subsys_id: 0x121a_10de,
            unique_board_id: Some([0x33u8; 16]),
        };
        let mut fan = FanCoolerState::gv100_workstation_default();
        // Cooler 0 was previously overridden on SCI_FAN (inverted, saved boot duty 30%),
        // teardown failed so recovery retained SCI_FAN, and rediscovery now resolves ThermPwm.
        fan.coolers[0].pwm_source = PwmSource::ThermPwm;
        fan.coolers[0].pwm_source_resolved = true;
        fan.coolers[0].pwm_inverted = false;
        fan.coolers[0].pwm_sim_active = true;
        fan.coolers[0].pwm_sim = pct_to_fxp16_16(75);
        let backup = [CoolerControlBackup::EMPTY; MAX_FAN_SLOTS];

        let sci_saved = SavedPwmRecovery {
            duty_fxp: pct_to_fxp16_16(30),
            pwm_source: PwmSource::SciFan,
            pwm_inverted: true,
            device: dev,
            binding_gen: 1,
        };

        // 1. If restoring the retained SCI_FAN target fails (priv-locked), fail closed:
        //    keep the retained SCI_FAN record intact and do NOT write ThermPwm!
        let mut rec_fail = FanOverrideRecovery::EMPTY;
        rec_fail.device = Some(dev);
        rec_fail.binding_gen = 1;
        rec_fail.applied_mask = 1;
        rec_fail.saved[0] = Some(sci_saved);

        let mut locked_io = MockBar0::new();
        locked_io
            .set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, 200) // currently 80% inverted
            .set_read_only(NV_PGC6_SCI_FAN_CFG0)
            .set_read_only(NV_PGC6_SCI_FAN_CFG1)
            .set(NV_THERM_PWM0, 1000)
            .set(NV_THERM_PWM1, 400); // ThermPwm 40% boot duty
        let out_fail = apply_hw_control_transaction(
            &mut locked_io,
            &mut fan,
            1,
            Some(dev),
            &mut rec_fail,
            &backup,
            |_| {},
            || 1,
        );
        assert_eq!(out_fail.err, Some(status::INSUFFICIENT_PERMISSIONS));
        assert_eq!(out_fail.hw_applied, 1);
        assert_eq!(rec_fail.saved[0], Some(sci_saved));
        assert!(
            !locked_io
                .writes
                .iter()
                .any(|(reg, _)| *reg == NV_THERM_PWM1),
            "must not write ThermPwm when retained SciFan restore fails"
        );
        assert_eq!(locked_io.get(NV_THERM_PWM1), 400);

        // 2. When restoring the retained SCI_FAN target succeeds, SCI_FAN is restored to 30%
        //    first, a fresh baseline (40%) is captured from ThermPwm, ThermPwm is programmed to
        //    75%, and a later AUTO restores ThermPwm to 40% (leaving SCI_FAN at 30%).
        let mut rec_ok = FanOverrideRecovery::EMPTY;
        rec_ok.device = Some(dev);
        rec_ok.binding_gen = 1;
        rec_ok.applied_mask = 1;
        rec_ok.saved[0] = Some(sci_saved);

        let mut io = MockBar0::new();
        io.set(NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE | 1000)
            .set(NV_PGC6_SCI_FAN_CFG1, 200)
            .push_reads(NV_PGC6_SCI_FAN_CFG1, &[200, 700]) // 30% inverted = hi 700 latched
            .set(NV_THERM_PWM0, 1000)
            .set(NV_THERM_PWM1, 400) // ThermPwm 40% boot duty
            .push_reads(NV_THERM_PWM1, &[400, 400, 750, 750]); // baseline 40%, pre-write 40%, poll-clear 75%, post-poll
        let out_ok = apply_hw_control_transaction(
            &mut io,
            &mut fan,
            1,
            Some(dev),
            &mut rec_ok,
            &backup,
            |_| {},
            || 2,
        );
        assert_eq!(out_ok.err, None);
        assert_eq!(out_ok.hw_applied, 1);
        // Retained SCI_FAN restored to 30% inverted (hi = 700) BEFORE ThermPwm written to 750.
        let sci_write_pos = io
            .writes
            .iter()
            .position(|(r, v)| {
                *r == NV_PGC6_SCI_FAN_CFG1 && (*v & PwmSource::SciFan.value_mask()) == 700
            })
            .expect("SCI_FAN restore write missing");
        let therm_write_pos = io
            .writes
            .iter()
            .position(|(r, v)| {
                *r == NV_THERM_PWM1 && (*v & PwmSource::ThermPwm.value_mask()) == 750
            })
            .expect("ThermPwm manual write missing");
        assert!(sci_write_pos < therm_write_pos);
        // Recovery record now tracks ThermPwm with its captured 40% boot baseline.
        let new_rec = rec_ok.saved[0].expect("new ThermPwm baseline must be saved");
        assert_eq!(new_rec.pwm_source, PwmSource::ThermPwm);
        assert!(!new_rec.pwm_inverted);
        assert_eq!(new_rec.duty_fxp, pct_to_fxp16_16(40));

        // Later AUTO restores ThermPwm to 40% (hi = 400) and clears recovery without touching SCI_FAN.
        fan.coolers[0].pwm_sim_active = false;
        fan.coolers[0].pwm_sim = 0;
        let mut auto_io = MockBar0::new();
        auto_io
            .set(NV_THERM_PWM0, 1000)
            .set(NV_THERM_PWM1, 750)
            .push_reads(NV_THERM_PWM1, &[750, 400, 400]);
        let out_auto = apply_hw_control_transaction(
            &mut auto_io,
            &mut fan,
            1,
            Some(dev),
            &mut rec_ok,
            &backup,
            |_| {},
            || 3,
        );
        assert_eq!(out_auto.err, None);
        assert_eq!(out_auto.hw_applied, 0);
        assert_eq!(rec_ok.saved[0], None);
        assert!(auto_io.writes.iter().any(|(r, v)| {
            *r == NV_THERM_PWM1 && (*v & PwmSource::ThermPwm.value_mask()) == 400
        }));
        assert!(!auto_io
            .writes
            .iter()
            .any(|(r, _)| *r == NV_PGC6_SCI_FAN_CFG1));
    }

    #[test]
    fn pmu_fan_cooler_and_policy_match_quadro_gv100_r580_bytes_and_invariants() {
        // Construct exact Quadro GV100 VBIOS parsed FanCooler + FanPolicy config (`gv100_0f_prom.bin`).
        let mut cfg = VbiosFanConfig::EMPTY;
        cfg.cooler_idx[0] = 0;
        let c = &mut cfg.coolers[0];
        c.active = true;
        c.cooler_type = COOLER_TYPE_ACTIVE_PWM_TACH_CORR;
        c.pwm_min_pct = 20;
        c.pwm_max_pct = 100;
        c.tach_supported = true;
        c.tach_gpio_pin = 13;
        c.tach_rate = 2;
        c.scaling = FXP4_12_ONE;
        c.gpio_pin = SCI_FAN_GPIO_PIN;
        c.gpio_sci_fan_eligible = true;
        c.pwm_source = PwmSource::SciFan;
        c.pwm_source_resolved = true;
        c.pwm_inverted = true;
        c.freq_hz = 27_000;
        c.rpm_min = 1100;
        c.rpm_max = 3770;
        c.prop_gain = 0x0b85;
        c.max_fan_min_hold_time_ms = 5000;
        c.pwm_floor_offset_pct = 0;
        c.max_fan_pwm_pct = 100;

        cfg.acoustic_policy_idx = 0;
        let p = &mut cfg.policies[0];
        p.active = true;
        p.policy_type = POLICY_TYPE_IIR_TJ_FIXED_DUAL_SLOPE_PWM;
        p.cooler_idx = 0;
        p.sampling_period_ms = 200;
        p.use_pwm = false;
        p.fan_stop_supported = false;
        p.fan_stop_power_min_hold_time_ms = 0;
        p.fan_stop_pwr_topology_idx = 0xff;
        p.therm_ch_idx = 0;
        p.ctrl.iir_gain_min = 0x0042;
        p.ctrl.iir_gain_max = 0xffbe;
        p.ctrl.iir_gain_short_term = 0x2b23;
        p.ctrl.iir_filter_power = 10;
        p.ctrl.iir_long_term_sampling_ratio = 1;
        p.ctrl.iir_filter_upper_hysteresis = 0x0200 << 3;
        p.ctrl.iir_filter_lower_hysteresis = 0x0080 << 3;
        p.ctrl.curve_tj = [0x0540 << 3, 0x0a66 << 3, 0x0ac0 << 3];
        p.ctrl.curve_pwm = [
            pct_to_fxp16_16(28),
            pct_to_fxp16_16(62),
            pct_to_fxp16_16(81),
        ];
        p.ctrl.curve_rpm = [1100, 2480, 3770];

        // 1) Byte-for-byte FAN_COOLER CMD_SET super-surface match (`0x010650`, 0x10 + 0x50 B).
        let mut cooler_ss = [0u8; PMU_FAN_COOLER_HDR_BYTES + PMU_FAN_COOLER_ENTRY_BYTES];
        let cmask = emit_pmu_fan_cooler_group(&cfg, 0x6000_0000, &mut |off, b| {
            cooler_ss[off as usize] = b;
        })
        .expect("Quadro GV100 cooler group must emit");
        assert_eq!(cmask, 0x01);
        let expected_cooler: [u8; 0x60] = [
            // Header (+0x00..0x10)
            0x01, 0xff, 0x16, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x00, 0x00, // Entry 0 (+0x00..0x50)
            0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x0d, 0x00, 0x00, 0x00, 0x4c, 0x04,
            0x00, 0x00, 0xba, 0x0e, 0x00, 0x00, 0x33, 0x33, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            0xe8, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x60, 0x00, 0x00, 0x01, 0x00, 0x7c, 0x81,
            0x4a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x85, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(cooler_ss, expected_cooler);

        // 2) Byte-for-byte FAN_POLICY CMD_SET super-surface match (`0x011060`, 0x10 + 0x70 B).
        let mut policy_ss = [0u8; PMU_FAN_POLICY_HDR_BYTES + PMU_FAN_POLICY_ENTRY_BYTES];
        let pmask = emit_pmu_fan_policy_group(&cfg, cmask, 0x01, 0x01, &mut |off, b| {
            policy_ss[off as usize] = b;
        })
        .expect("Quadro GV100 policy group must emit");
        assert_eq!(pmask, 0x01);
        let expected_policy: [u8; 0x80] = [
            // Header (+0x00..0x10)
            0x01, 0xff, 0x17, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x00, 0x00, // Entry 0 (+0x00..0x70)
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc8, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x42, 0x00, 0x00, 0x00, 0xbe, 0xff, 0x00, 0x00, 0x23, 0x2b, 0x00, 0x00,
            0x0a, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x30, 0x53,
            0x00, 0x00, 0xb8, 0x9e, 0x00, 0x00, 0xb0, 0x09, 0x00, 0x00, 0x00, 0x1d, 0x02, 0x00,
            0x81, 0x21, 0x00, 0x00, 0x00, 0x4b, 0x11, 0x00, 0xab, 0xca, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(policy_ss, expected_policy);

        // 3) RPC packets match `RM_PMU_UNIT_FAN` (`0x12`) wire format.
        let rpc_c = build_pmu_fan_boardobjgrp_set_rpc(PMU_CLASS_FAN_COOLER);
        assert_eq!(rpc_c[1], PMU_UNIT_FAN);
        assert_eq!(rpc_c[2], 0x00);
        assert_eq!(rpc_c[0x10], PMU_CLASS_FAN_COOLER);
        assert_eq!(rpc_c[0x11], 0x00);
        let rpc_p = build_pmu_fan_boardobjgrp_set_rpc(PMU_CLASS_FAN_POLICY);
        assert_eq!(rpc_p[1], PMU_UNIT_FAN);
        assert_eq!(rpc_p[0x10], PMU_CLASS_FAN_POLICY);
        let rpc_load1 = build_pmu_fan_load_rpc(true);
        assert_eq!(rpc_load1[1], PMU_UNIT_FAN);
        assert_eq!(rpc_load1[2], PMU_FUNC_FAN_LOAD);
        assert_eq!(rpc_load1[0x10], 1);
        let rpc_load0 = build_pmu_fan_load_rpc(false);
        assert_eq!(rpc_load0[1], PMU_UNIT_FAN);
        assert_eq!(rpc_load0[2], PMU_FUNC_FAN_LOAD);
        assert_eq!(rpc_load0[0x10], 0);

        // 4) PMU `0x05f7f` invariant: when `maxFanEvtMask == 0` (or lost-GPU `0xffffffff`),
        //    all three maxFan fields (+0x20, +0x24, +0x28) must be zeroed.
        let mut zero_mf = [0u8; PMU_FAN_COOLER_HDR_BYTES + PMU_FAN_COOLER_ENTRY_BYTES];
        assert_eq!(
            emit_pmu_fan_cooler_group(&cfg, 0, &mut |off, b| zero_mf[off as usize] = b),
            Some(0x01)
        );
        assert_eq!(get_u32(&zero_mf, 0x10 + 0x20), 0);
        assert_eq!(get_u32(&zero_mf, 0x10 + 0x24), 0);
        assert_eq!(get_u32(&zero_mf, 0x10 + 0x28), 0);

        // 5) Refuse invalid invariants before emitting (`_nv013272rm`/`_nv027113rm`/`_nv013306rm`).
        let mut bad = cfg;
        bad.coolers[0].pwm_source_resolved = false;
        assert_eq!(
            emit_pmu_fan_cooler_group(&bad, 0x6000_0000, &mut |_, _| {}),
            None
        );

        let mut bad_tach = cfg;
        bad_tach.coolers[0].tach_supported = false;
        bad_tach.coolers[0].rpm_max = 0;
        bad_tach.coolers[0].rpm_min = 0;
        assert_eq!(
            emit_pmu_fan_cooler_group(&bad_tach, 0x6000_0000, &mut |_, _| {}),
            None
        );

        let mut bad_prop = cfg;
        bad_prop.coolers[0].prop_gain = 0;
        assert_eq!(
            emit_pmu_fan_cooler_group(&bad_prop, 0x6000_0000, &mut |_, _| {}),
            None
        );

        let mut bad_pwm = cfg;
        bad_pwm.coolers[0].pwm_min_pct = 120;
        bad_pwm.coolers[0].pwm_max_pct = 105;
        assert_eq!(
            emit_pmu_fan_cooler_group(&bad_pwm, 0x6000_0000, &mut |_, _| {}),
            None
        );

        let mut bad_ch = cfg;
        bad_ch.policies[0].therm_ch_idx = 1;
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_ch, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );

        let mut bad_tj = cfg;
        bad_tj.policies[0].ctrl.curve_tj[1] = bad_tj.policies[0].ctrl.curve_tj[0];
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_tj, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );

        let mut bad_pwm_slope = cfg;
        bad_pwm_slope.policies[0].ctrl.curve_pwm[1] =
            bad_pwm_slope.policies[0].ctrl.curve_pwm[0] - 1;
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_pwm_slope, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );

        let mut bad_iir = cfg;
        bad_iir.policies[0].ctrl.iir_long_term_sampling_ratio = 0;
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_iir, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );

        let mut bad_rpm_ctrl = cfg;
        bad_rpm_ctrl.coolers[0].cooler_type = COOLER_TYPE_ACTIVE_PWM;
        bad_rpm_ctrl.policies[0].use_pwm = false;
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_rpm_ctrl, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );

        let mut bad_stop = cfg;
        bad_stop.policies[0].fan_stop_supported = false;
        bad_stop.policies[0].ctrl.fan_stop_enable = true;
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_stop, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );

        let mut bad_stop_pwr = cfg;
        bad_stop_pwr.policies[0].fan_stop_supported = true;
        bad_stop_pwr.policies[0].fan_stop_power_min_hold_time_ms = 500;
        bad_stop_pwr.policies[0].fan_stop_pwr_topology_idx = 3;
        bad_stop_pwr.policies[0].ctrl.fan_stop_iir_gain_power = 0x100;
        // Channel 3 not present in pwr_channel_mask (0x01) -> rejected; present (0x09) -> accepted.
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_stop_pwr, 0x01, 0x01, 0x01, &mut |_, _| {}),
            None
        );
        assert_eq!(
            emit_pmu_fan_policy_group(&bad_stop_pwr, 0x01, 0x01, 0x09, &mut |_, _| {}),
            Some(0x01)
        );

        // 6) Non-zero THERM channel slot (e.g. slot 2 when slots 0..15 were uploaded: mask 0xffff)
        //    is accepted while slots outside the uploaded mask (e.g. slot 16) remain rejected.
        let mut ch2 = cfg;
        ch2.policies[0].therm_ch_idx = 2;
        assert_eq!(
            emit_pmu_fan_policy_group(&ch2, 0x01, 0xffff, 0x01, &mut |_, _| {}),
            Some(0x01)
        );
        let mut ch16 = cfg;
        ch16.policies[0].therm_ch_idx = 16;
        assert_eq!(
            emit_pmu_fan_policy_group(&ch16, 0x01, 0xffff, 0x01, &mut |_, _| {}),
            None
        );

        // 7) Stock `580.178.04` `_nv027115rm` zero-period consistency: both RM (`apply_vbios_config`) and
        //    PMU (`reject_zero_sampling_period_policies` + `emit_pmu_fan_policy_group`) reject
        //    `sampling_period_ms == 0` instead of silently substituting 100 ms in RM.
        let mut zero_period = cfg;
        zero_period.policies[0].sampling_period_ms = 0;
        let mut rm_state = FanCoolerState::new();
        rm_state.apply_vbios_config(&zero_period);
        assert!(!rm_state.is_active());
        assert_eq!(rm_state.policy_mask(), 0);
        let mut pmu_cfg = zero_period;
        assert!(!pmu_cfg.reject_zero_sampling_period_policies());
        assert_eq!(
            emit_pmu_fan_policy_group(&zero_period, 0x01, 0xffff, 0x01, &mut |_, _| {}),
            None
        );

        // When slot 0 is valid and slot 1 has `sampling_period_ms == 0`, both RM and PMU keep
        // slot 0 and drop slot 1 (sanitizing `memory_policy_idx` pointing at slot 1).
        let mut mixed_period = cfg;
        mixed_period.policies[1] = mixed_period.policies[0];
        mixed_period.policies[1].sampling_period_ms = 0;
        mixed_period.memory_policy_idx = 1;
        rm_state.apply_vbios_config(&mixed_period);
        assert_eq!(rm_state.policy_mask(), 0x01);
        assert_eq!(rm_state.memory_policy_idx, 0xff);
        let mut mixed_pmu = mixed_period;
        assert!(mixed_pmu.reject_zero_sampling_period_policies());
        assert_eq!(mixed_pmu.policy_mask(), 0x01);
        assert_eq!(mixed_pmu.memory_policy_idx, 0xff);
        assert_eq!(
            emit_pmu_fan_policy_group(&mixed_pmu, 0x01, 0xffff, 0x01, &mut |_, _| {}),
            Some(0x01)
        );
    }

    #[test]
    fn pmu_fan_load_reply_classification_treats_missed_reply_as_uncertain() {
        // Confirmed PMU OK acknowledgement.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::OK), true, false),
            PmuFanLoadReply::AckOk
        );
        // Missed reply after doorbell publish (`Transport::execute` returns `Ok(TIMEOUT)` and
        // latches `transport.has_failed() == true`): must be Uncertain, not Rejected.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus(0x65)), true, true),
            PmuFanLoadReply::Uncertain(0x8000_0065)
        );
        // Explicit non-OK firmware rejection with healthy transport remains Rejected.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus::NOT_SUPPORTED), true, false),
            PmuFanLoadReply::Rejected(NvStatus::NOT_SUPPORTED.0)
        );
        // Pre-doorbell refusal (`!published`) remains Rejected.
        assert_eq!(
            classify_pmu_fan_load_reply(Ok(NvStatus(0x21)), false, false),
            PmuFanLoadReply::Rejected(0x21)
        );
        // Transport `Err` maps to Uncertain.
        assert_eq!(
            classify_pmu_fan_load_reply(Err(NvStatus(0x40)), true, true),
            PmuFanLoadReply::Uncertain(0x8000_0040)
        );
    }

    #[test]
    fn vbios_fan_config_detects_pmu_owned_sci_fan_coolers() {
        let mut cfg = VbiosFanConfig::EMPTY;
        assert!(!cfg.uses_pmu_owned_sci_fan());

        // Inactive cooler with SciFan must not trigger PMU-fan dependency.
        cfg.coolers[0].pwm_source = PwmSource::SciFan;
        cfg.coolers[0].gpio_sci_fan_eligible = true;
        assert!(!cfg.uses_pmu_owned_sci_fan());

        // Active cooler on non-SCI ThermPwm stays false.
        cfg.coolers[0].active = true;
        cfg.coolers[0].pwm_source = PwmSource::ThermPwm;
        cfg.coolers[0].gpio_sci_fan_eligible = false;
        assert!(!cfg.uses_pmu_owned_sci_fan());

        // Active cooler on resolved SciFan triggers true.
        cfg.coolers[0].pwm_source = PwmSource::SciFan;
        assert!(cfg.uses_pmu_owned_sci_fan());

        // Active cooler on GPIO pin 16 (`gpio_sci_fan_eligible`) triggers true even before
        // `SCI_FAN_CFG0` resolves `pwm_source`.
        cfg.coolers[0].pwm_source = PwmSource::ThermPwm;
        cfg.coolers[0].gpio_sci_fan_eligible = true;
        assert!(cfg.uses_pmu_owned_sci_fan());
    }
}
