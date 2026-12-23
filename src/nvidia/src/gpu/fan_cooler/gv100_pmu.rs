//! GV100 `BIT 'P'` VBIOS fan cooler/policy & thermal-channel decoders, DCB 4.1 lowest-pin GPIO
//! lookup, and thermal adjustment bounds scaler (verified against stock `580.178.04`
//! `nv-kernel.o_binary` `_nv013029rm`, `_nv013030rm`, `_nv059910rm`, `_nv059995rm`,
//! `_nv030006rm`, `_nv029968rm`, `_nv030016rm`, `_nv000263rm`, `_nv000261rm`, `_nv016161rm`,
//! `_nv027098rm`).

use crate::gpu::fan_cooler::{
    CachedGpioPwmInput, PwmSource, VbiosFanTableEvidence, VbiosFanTableSummary,
};
use crate::gpu::gv100_pmu_tables::Vbios;
use crate::gpu::registers::RegisterIo;

const BIT_P_SLOT_THERM_DEVICE: usize = 0x14;
const BIT_P_SLOT_THERM_CHANNEL: usize = 0x48;
const BIT_P_SLOT_THERM_ADJUST: usize = 0x4c;
const BIT_P_SLOT_FAN_COOLER: usize = 0x58;
const BIT_P_SLOT_FAN_POLICY: usize = 0x5c;
const MAX_FAN_SLOTS: usize = 32;

/// Number of `RM_PMU_THERM_THERM_CHANNEL` slots uploaded by GV100 `runtime_pmu_therm_load`.
pub const THERM_CHANNEL_SLOTS: usize = 16;
/// Highest valid `NV2080_CTRL_THERMAL_THERM_DEVICE_GPU_PROV_*` provider index accepted by
/// GV100 PMU Falcon `0x2de1` (`cmp b8 $r10 0x9; bra be 0x2deb`, covering `0 = TSENSE`,
/// `5 = GPU_MAX`, `6 = GPU_AVG`).
const GV100_THERM_DEV_GPU_MAX_PROV: u8 = 9;
/// Thermal event mask (`THERMAL_0` bit 5 | `THERMAL_1` bit 6) copied from `OBJTHERM+0x180`
/// on GV100 (`_nv059384rm` / `_nv027018rm`) whenever `maxFanMinHold != 0`.
pub const GV100_MAX_FAN_EVENTS: u32 = 0x60;

/// Stock `THERM_DEVICE_GPU` unscaled temperature limits (`SFXP24.8`: `-40.0 C`, `+150.0 C`),
/// consumed by `_nv016161rm` (`THERM_CHANNEL_DEVICE::stateInit`) and GV100 Falcon `0x8e1a..0x8e55`.
pub const THERM_DEV_GPU_MIN_TEMP_SFXP24_8: i32 = -40 << 8;
pub const THERM_DEV_GPU_MAX_TEMP_SFXP24_8: i32 = 150 << 8;
/// Stock default unity scaling (`1.0` in `SFXP8.8`, `_nv058856rm` `0xa73637`).
pub const THERM_CHANNEL_DEFAULT_SCALING: i16 = 0x0100;

/// Stock `THERM_CHANNEL_DEVICE` parameters derived from VBIOS `BIT 'P'+0x48` (`_nv000263rm`) +
/// optional `BIT 'P'+0x4c` (`_nv000261rm`) and `THERM_CHANNEL_DEVICE::stateInit` (`_nv016161rm`
/// `0xa779b7..0xa77a25`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedThermChannelConfig {
    pub ch_idx: u8,
    pub ch_type: u8,
    pub dev_idx: u8,
    pub prov_idx: u8,
    pub b_scaling: bool,
    pub scaling: i16,
    pub offset_sw: i16,
    pub min_temp: i32,
    pub max_temp: i32,
}

impl Default for DecodedThermChannelConfig {
    fn default() -> Self {
        Self {
            ch_idx: 0,
            ch_type: 0,
            dev_idx: 0,
            prov_idx: 0,
            b_scaling: false,
            scaling: THERM_CHANNEL_DEFAULT_SCALING,
            offset_sw: 0,
            min_temp: THERM_DEV_GPU_MIN_TEMP_SFXP24_8,
            max_temp: THERM_DEV_GPU_MAX_TEMP_SFXP24_8,
        }
    }
}

/// Scales a `THERM_DEVICE` `SFXP24.8` temperature bound by `SFXP8.8` `scaling` and `offset_sw`,
/// matching stock `_nv016161rm` (`0xa779c2..0xa77a25`) instruction-for-instruction.
#[must_use]
pub const fn scale_therm_channel_bound(temp_sfxp24_8: i32, scaling: i16, offset_sw: i16) -> i32 {
    let prod = temp_sfxp24_8.wrapping_mul(scaling as i32);
    let mut q = prod >> 8;
    if (prod & 0x80) != 0 {
        if prod >= 0 {
            q = q.wrapping_add(1);
        } else {
            q = q.wrapping_sub(1);
        }
    }
    q.wrapping_add(offset_sw as i32)
}

/// Decoded 5-byte DCB 4.1 GPIO Assignment Table entry (`_nv059910rm` `0x2b6e48..0x2b6eb4`,
/// `_nv030016rm` active-low check).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcbGpioEntry {
    pub pin: u8,
    pub skip: bool,
    pub func: u8,
    pub out_hw_enum: u8,
    pub off_enable: u8,
    pub on_enable: u8,
    /// `true` when `on_data == 0` (`_nv030016rm` `gpioIsActiveLow`).
    pub active_low: bool,
}

/// Decodes one DCB 4.1 GPIO table entry `(word0, byte4)` (`_nv059910rm` / `_nv030016rm`).
#[must_use]
pub const fn decode_dcb41_gpio_entry(w0: u32, b4: u8) -> DcbGpioEntry {
    DcbGpioEntry {
        pin: (w0 & 0x3f) as u8,
        skip: (w0 & 0x40) != 0,
        func: ((w0 >> 8) & 0xff) as u8,
        out_hw_enum: ((w0 >> 16) & 0xff) as u8,
        off_enable: (b4 >> 5) & 1,
        on_enable: (b4 >> 7) & 1,
        active_low: ((b4 >> 6) & 1) == 0,
    }
}

/// Converts an integer percentage (`0..=100`) to `UFXP16_16` using stock `_nv013029rm`
/// half-up rounding (`q + (r > 50)`).
#[must_use]
pub const fn pct_to_fxp16(pct: u8) -> u32 {
    let v = (pct as u32) << 16;
    let q = v / 100;
    let r = v % 100;
    q + if r > 50 { 1 } else { 0 }
}

/// Decoded active `BIT 'P'+0x58` Fan Cooler row (`_nv013029rm`) with resolved DCB 4.1 GPIO
/// polarity, tachometer pin, and hardware [`PwmSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedCooler {
    pub cooler_type: u8,
    pub tach_supported: bool,
    pub tach_rate: u8,
    pub tach_pin: u8,
    pub rpm_min: u32,
    pub rpm_max: u32,
    pub pwm_min_fxp16: u32,
    pub pwm_max_fxp16: u32,
    pub pwm_period: u32,
    pub max_fan_events: u32,
    pub max_fan_pwm_fxp16: u32,
    pub max_fan_min_hold: u32,
    pub pwm_source: PwmSource,
    pub pwm_inverted: bool,
    pub prop_gain: u32,
    pub pwm_floor_offset_fxp16: u32,
}

/// Decoded active `BIT 'P'+0x5c` Fan Policy row (`_nv013030rm` / `_nv027098rm`) with precomputed
/// curve slopes and validated GPU thermal channel configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedPolicy {
    pub policy_type: u8,
    pub cooler_idx: u8,
    pub sampling_period_ms: u16,
    pub use_pwm: bool,
    /// `NV2080_CTRL_FAN_COOLER_ACTIVE_CONTROL_UNIT_*` (`1` = PWM, `2` = RPM).
    pub control_unit: u8,
    pub therm_channel: DecodedThermChannelConfig,
    pub iir_gain_min: u32,
    pub iir_gain_max: u32,
    pub iir_gain_short_term: u32,
    pub iir_filter_power: u8,
    pub iir_long_term_sampling_ratio: u8,
    pub iir_filter_width_upper: u32,
    pub iir_filter_width_lower: u32,
    pub mid_tj: u32,
    pub mid_pwm_fxp16: u32,
    pub mid_rpm: u32,
    pub pwm_slopes: [u32; 2],
    pub rpm_slopes: [u32; 2],
    pub fan_stop: bool,
    pub fan_stop_pwr: bool,
    pub stop_lo_t: u32,
    pub stop_hi_t: u32,
    pub stop_lo_p: u32,
    pub stop_hi_p: u32,
    pub stop_iir: u32,
    pub stop_hold: u32,
    pub stop_pwr_topo_idx: u8,
}

/// Post-validation VBIOS fan inspection output for GV100 PMU `UNIT_FAN` bring-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DecodedFanSummary {
    pub summary: VbiosFanTableSummary,
    /// Zero-based `BOARDOBJGRP` cooler slot index (`0..16`) targeted by the active Fan Policy.
    pub primary_cooler_slot: u8,
    /// `bPwmInverted` of the active policy's target cooler (`true` = active-low GPIO `on_data == 0`).
    pub primary_pwm_inverted: bool,
    /// `NV2080_CTRL_FAN_COOLER_TYPE_*` (`1` = `ACTIVE_PWM`, `2` = `ACTIVE_PWM_TACH_CORR`) of the
    /// active policy's target cooler.
    pub primary_cooler_type: u8,
    /// `NV2080_CTRL_FAN_COOLER_ACTIVE_CONTROL_UNIT_*` (`1` = PWM, `2` = RPM) of the active policy.
    pub primary_control_unit: u8,
    /// Minimum/maximum RPM and PWM (`UFXP16_16`) bounds of the active policy's target cooler.
    pub primary_rpm_min: u32,
    pub primary_rpm_max: u32,
    pub primary_pwm_min_fxp16: u32,
    pub primary_pwm_max_fxp16: u32,
    /// Validated VBIOS thermal channel (`P+0x48` + optional `P+0x4c` adjustment +
    /// `P+0x14` `dev=0, class=GPU`) referenced by the active Fan Policy, carrying stock
    /// calibration, clamp bounds, and provider index for `THERM_CHANNEL SET`.
    pub therm_channel: DecodedThermChannelConfig,
    pub cooler_slots: u16,
    pub cooler_mask: u32,
    pub policy_slots: u16,
    pub policy_mask: u32,
}

fn read_u16_with(rd_u8: &mut impl FnMut(usize) -> Option<u8>, off: usize) -> Option<u16> {
    let b0 = rd_u8(off)?;
    let b1 = rd_u8(off.checked_add(1)?)?;
    Some(u16::from(b0) | (u16::from(b1) << 8))
}

fn read_u32_with(rd_u8: &mut impl FnMut(usize) -> Option<u8>, off: usize) -> Option<u32> {
    let b0 = rd_u8(off)?;
    let b1 = rd_u8(off.checked_add(1)?)?;
    let b2 = rd_u8(off.checked_add(2)?)?;
    let b3 = rd_u8(off.checked_add(3)?)?;
    Some(u32::from(b0) | (u32::from(b1) << 8) | (u32::from(b2) << 16) | (u32::from(b3) << 24))
}

/// Locates and validates the parent DCB 4.0–4.2 header at ROM offset `0x36` through an arbitrary
/// bounds-checked byte reader, matching stock `_nv000066rm` (`0x24d840..0x24d842`,
/// `0x24d8c7..0x24d91c`) and `_nv000071rm` (`0x24da9b`):
/// - `dcb == 0` -> `Some(None)` (absent DCB).
/// - Requires version `0x40..=0x42`, declared `hdr_len >= 23`, backed bytes covering the stock
///   fixed layout (`23`, `25`, `27`, or `35` bytes), and `DCB_SIGNATURE` at `+6` — read in
///   ascending address order so a single-page `CachedPromPage` never refetches pages.
/// - Returns `Some(Some((dcb, hdr_len)))` where `hdr_len` is the declared DCB header length byte
///   (`>= 23`, with at least the stock `23`/`25`/`27`/`35`-byte layout verified in bounds).
pub(crate) fn find_dcb4x_header_with(
    len: usize,
    mut rd_u8: impl FnMut(usize) -> Option<u8>,
) -> Option<Option<(usize, usize)>> {
    let dcb = usize::from(read_u16_with(&mut rd_u8, 0x36)?);
    if dcb == 0 {
        return Some(None);
    }
    let version = rd_u8(dcb)?;
    let hdr_len = usize::from(rd_u8(dcb.checked_add(1)?)?);
    if !(0x40..=0x42).contains(&version) {
        return None;
    }
    let needed = crate::gpu::rom_dcb::dcb40_42_layout_len(hdr_len)?;
    if dcb.checked_add(needed)? > len {
        return None;
    }
    if read_u32_with(&mut rd_u8, dcb.checked_add(6)?)? != crate::gpu::rom_dcb::DCB_SIGNATURE {
        return None;
    }
    Some(Some((dcb, hdr_len)))
}

/// Locates the DCB 4.x GPIO assignment table offset (`DCB + 0x0a`) through an arbitrary
/// bounds-checked byte reader using [`find_dcb4x_header_with`], distinguishing absent/zero
/// (`Some(None)`) from a corrupt DCB header or out-of-bounds pointer (`None`).
pub fn find_dcb41_gpio_table_with(
    len: usize,
    mut rd_u8: impl FnMut(usize) -> Option<u8>,
) -> Option<Option<usize>> {
    let Some((dcb, _)) = find_dcb4x_header_with(len, &mut rd_u8)? else {
        return Some(None);
    };
    let gpio = usize::from(read_u16_with(&mut rd_u8, dcb.checked_add(0x0a)?)?);
    if gpio == 0 {
        return Some(None);
    }
    (gpio < len).then_some(Some(gpio))
}

/// Stock `580.178.04` `_nv059995rm` table 0 (`.data+0x3d380`, 254 entries): maps raw DCB 4.x
/// GPIO function bytes (`0x00..=0xfd`) to RM logical GPIO function IDs (`0` = unmapped).
/// Preserves stock alias pairs such as `0x09` / `0x7b` -> `0x0a` (`FAN_PWM`), `0x41` / `0x44`
/// -> `0x4a`, `0x35` / `0x4d` -> `0x7a`, and `0x73` / `0x77` -> `0x93`.
pub const DCB_GPIO_FUNC_TO_LOGICAL: [u8; 254] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
    0x11, 0x12, 0x13, 0x00, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x00, 0x1d, 0x00, 0x00, 0x20,
    0x21, 0x22, 0x23, 0x24, 0x3e, 0x36, 0x00, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x3f, 0x40,
    0x8d, 0x42, 0x00, 0x00, 0x79, 0x7a, 0x38, 0x39, 0xdc, 0xdd, 0xde, 0x00, 0x00, 0x47, 0x48, 0x91,
    0x49, 0x4a, 0x4b, 0x4c, 0x4a, 0x00, 0x00, 0x00, 0x00, 0x4e, 0x4f, 0x50, 0x52, 0x7a, 0x57, 0x58,
    0x54, 0x5a, 0x5b, 0x5c, 0x5d, 0x00, 0x85, 0x86, 0x87, 0x88, 0x5f, 0x60, 0x61, 0x62, 0x64, 0x65,
    0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x63, 0x8a, 0x8b, 0x8c, 0x89,
    0x90, 0x75, 0x00, 0x93, 0x94, 0x95, 0x96, 0x93, 0x92, 0x97, 0x98, 0x0a, 0x9a, 0x7d, 0x7e, 0x7f,
    0x77, 0x78, 0x80, 0x9f, 0x9e, 0xa4, 0xa0, 0xa1, 0x00, 0x00, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa,
    0xab, 0xac, 0xad, 0xae, 0xaf, 0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba,
    0xbb, 0xbc, 0xbd, 0xbe, 0xbf, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca,
    0xcb, 0xcc, 0xcd, 0xce, 0xd0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5,
    0xd6, 0xd7, 0xd8, 0x82, 0x81, 0x00, 0x00, 0x1e, 0x1c, 0xd9, 0xda, 0xdb, 0x00, 0x83, 0x00, 0x8e,
    0x00, 0x45, 0x46, 0x00, 0x00, 0x3a, 0x3b, 0x3c, 0x3d, 0x41, 0x43, 0x00, 0x44, 0x51, 0x14, 0x1f,
    0x27, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2f, 0x8f, 0x9b,
    0xa2, 0xa3, 0xcf, 0xdf, 0xe0, 0xe1, 0x00, 0x00, 0x00, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6,
];

/// Translates a raw DCB GPIO function byte into its RM logical GPIO function ID
/// (`_nv059995rm` table 0), returning `None` for `>= 0xfe` or unmapped entries (`0`).
#[must_use]
pub const fn dcb_gpio_func_to_logical(raw_func: u8) -> Option<u8> {
    if (raw_func as usize) >= DCB_GPIO_FUNC_TO_LOGICAL.len() {
        return None;
    }
    let logical = DCB_GPIO_FUNC_TO_LOGICAL[raw_func as usize];
    if logical == 0 {
        None
    } else {
        Some(logical)
    }
}

/// Returns whether stock `_nv030020rm` (`0x9e19a0..0x9e19ce`) and `_nv030008rm`
/// (`0x9e19ee..0x9e1a15`) treat `logical` as a skip-clearable logical function: a non-`0xff`
/// DCB 4.1 row with `entry.skip` (`word0 & 0x40`) jumps to `0x2b6d78` with `pin = 0xff`
/// (`0x2b6e2f`) and zeroes `func_mask[logical]` (`0x9e1a2c..0x9e1a54`).
const fn dcb_gpio_logical_supports_skip_clear(logical: u8) -> bool {
    matches!(logical, 0x10 | 0x49..=0x4b | 0x90..=0x91 | 0xa4)
}

fn read_dcb41_gpio_row(
    gpio_off: usize,
    hdr_sz: usize,
    ent_sz: usize,
    index: usize,
    rd_u8: &mut impl FnMut(usize) -> Option<u8>,
) -> Option<DcbGpioEntry> {
    let eo = gpio_off.checked_add(hdr_sz)?.checked_add(index * ent_sz)?;
    let w0 = read_u32_with(&mut *rd_u8, eo)?;
    let b4 = rd_u8(eo.checked_add(4)?)?;
    Some(decode_dcb41_gpio_entry(w0, b4))
}

/// Searches a DCB 4.1 GPIO table at `gpio_off` for the **lowest physical pin** registered to
/// `target_func`'s RM logical GPIO function ID (`_nv059995rm`), returning that pin's final
/// active descriptor.
///
/// Mirrors stock `_nv059910rm` (`0x2b6d78..0x2b6f16`) + `_nv059995rm` (`0x2b698b..0x2b69bb`) +
/// `_nv030020rm` (`0x9e19a0..0x9e19ce`) + `_nv030008rm` (`0x9e19ee..0x9e1a54`) +
/// `_nv030006rm` (`0x9e1aae..0x9e1b97`) + `_nv029968rm` + `_nv030022rm` (`0x9e46e2..0x9e470a`) +
/// `_nv030016rm` (`0x9e34b7..0x9e34e0`):
/// - `func == 0xff` rows are ignored (`0x2b6e22`).
/// - Skipped (`entry.skip`) non-`0xff` rows never register a pin, but for the seven logical IDs
///   recognized by `_nv030020rm` they invoke `_nv030008rm(..., pin = 0xff)` (`0x2b6e2f`,
///   `0x2b6db0`/`0x2b6f11`), zeroing `func_mask[logical]` across all pins (`0x9e1a2c..0x9e1a54`).
/// - Every active row matching `target_logical` sets its physical pin in `target_logical`'s
///   function mask, selecting the lowest set bit (`_nv029968rm`).
/// - Every active non-`0xff` row on that pin — including unmapped functions, which `_nv059995rm`
///   maps to `logical = 0 <= 0xfe` — overwrites the pin's descriptor unless `pin` is still set
///   in `func_mask[logical]` while holding a different `pin_logical`, in which case `_nv030006rm`
///   (`0x9e1b16`) marks the pin invalid (`0xff`, rejected by `_nv030022rm`).
pub fn find_dcb41_gpio_by_func_with(
    gpio_off: usize,
    len: usize,
    target_func: u8,
    mut rd_u8: impl FnMut(usize) -> Option<u8>,
) -> Option<DcbGpioEntry> {
    let target_logical = dcb_gpio_func_to_logical(target_func)?;
    let ver = rd_u8(gpio_off)?;
    let hdr_sz = usize::from(rd_u8(gpio_off.checked_add(1)?)?);
    let ent_cnt = usize::from(rd_u8(gpio_off.checked_add(2)?)?);
    let ent_sz = usize::from(rd_u8(gpio_off.checked_add(3)?)?);
    if ver != 0x41 || hdr_sz < 6 || ent_sz < 5 || ent_cnt > 64 {
        return None;
    }
    let end = gpio_off
        .checked_add(hdr_sz)?
        .checked_add(ent_cnt.checked_mul(ent_sz)?)?;
    if end > len {
        return None;
    }
    let mut target_mask = 0u64;
    let mut i = 0usize;
    while i < ent_cnt {
        let entry = read_dcb41_gpio_row(gpio_off, hdr_sz, ent_sz, i, &mut rd_u8)?;
        if entry.func != 0xff && dcb_gpio_func_to_logical(entry.func) == Some(target_logical) {
            if entry.skip {
                if dcb_gpio_logical_supports_skip_clear(target_logical) {
                    target_mask = 0;
                }
            } else {
                target_mask |= 1u64 << entry.pin;
            }
        }
        i += 1;
    }
    if target_mask == 0 {
        return None;
    }
    let pin = target_mask.trailing_zeros() as u8;

    let mut seen_funcs = [0u64; 4];
    let mut pin_logical = 0xffu8;
    let mut pin_desc: Option<DcbGpioEntry> = None;
    let mut i = 0usize;
    while i < ent_cnt {
        let entry = read_dcb41_gpio_row(gpio_off, hdr_sz, ent_sz, i, &mut rd_u8)?;
        if entry.func == 0xff {
            i += 1;
            continue;
        }
        let logical = dcb_gpio_func_to_logical(entry.func).unwrap_or(0);
        let word = usize::from(logical >> 6);
        let bit = 1u64 << (logical & 63);
        if entry.skip {
            if dcb_gpio_logical_supports_skip_clear(logical) {
                seen_funcs[word] &= !bit;
            }
        } else if entry.pin == pin {
            if (seen_funcs[word] & bit) != 0 && pin_logical != logical {
                pin_logical = 0xff;
            } else {
                seen_funcs[word] |= bit;
                pin_logical = logical;
                pin_desc = Some(entry);
            }
        }
        i += 1;
    }
    if pin_logical == 0xff {
        return None;
    }
    pin_desc
}

fn find_dcb41_gpio_by_func(
    vb: &Vbios<'_>,
    gpio_off: usize,
    target_func: u8,
) -> Option<DcbGpioEntry> {
    find_dcb41_gpio_by_func_with(gpio_off, vb.len(), target_func, |off| vb.b(off))
}

#[derive(Clone, Copy)]
struct TableHeader {
    ptr: usize,
    hdr_sz: usize,
    ent_sz: usize,
    ent_cnt: usize,
}

fn read_fan_table_header(
    vb: &Vbios<'_>,
    slot: usize,
    min_hdr: usize,
    min_ent: usize,
) -> Option<Option<TableHeader>> {
    let Some(ptr) = vb.table_opt(slot)? else {
        return Some(None);
    };
    let ver = vb.b(ptr)?;
    let hdr_sz = usize::from(vb.b(ptr + 1)?);
    let ent_sz = usize::from(vb.b(ptr + 2)?);
    let ent_cnt = usize::from(vb.b(ptr + 3)?);
    if (ver & 0xf0) != 0x10 || hdr_sz < min_hdr || ent_sz < min_ent || ent_cnt > MAX_FAN_SLOTS {
        return None;
    }
    let total = ptr
        .checked_add(hdr_sz)?
        .checked_add(ent_sz.checked_mul(ent_cnt)?)?;
    // Verify the final byte of the table lies inside the VBIOS image.
    if total > 0 {
        vb.b(total - 1)?;
    }
    Some(Some(TableHeader {
        ptr,
        hdr_sz,
        ent_sz,
        ent_cnt,
    }))
}

/// Validates that `therm_ch_idx` is both within `runtime_pmu_therm_load`'s uploaded slot
/// window (`0..THERM_CHANNEL_SLOTS`) AND backed in the VBIOS Thermal Channel Table
/// (`BIT 'P'+0x48`, `_nv000263rm`) by a `CLASS_DEVICE` (`0x01`) entry pointing at
/// `thermDevIdx == 0` whose VBIOS Thermal Device Table (`BIT 'P'+0x14`) entry `0` is
/// `CLASS_GPU` (`0x01`) with a GV100 Falcon-supported `THERM_DEVICE_GPU` provider
/// (`0..=9`, `0x2de1`).
///
/// Also consults the optional VBIOS Thermal Adjustment Table (`BIT 'P'+0x4c`, `_nv000261rm`,
/// format `"1b2w"` = `[chIdx, scaling, offsetSw]`) and computes the stock `_nv016161rm`
/// scaled `[-40 C, +150 C]` clamp bounds.
fn resolve_vbios_gpu_therm_channel(
    vb: &Vbios<'_>,
    therm_ch_idx: u8,
) -> Result<DecodedThermChannelConfig, ()> {
    if usize::from(therm_ch_idx) >= THERM_CHANNEL_SLOTS {
        return Err(());
    }
    let tc = read_fan_table_header(vb, BIT_P_SLOT_THERM_CHANNEL, 9, 5)
        .ok_or(())?
        .ok_or(())?;
    if usize::from(therm_ch_idx) >= tc.ent_cnt {
        return Err(());
    }
    let ch_off = tc.ptr + tc.hdr_sz + usize::from(therm_ch_idx) * tc.ent_sz;
    let ch_class = vb.b(ch_off).ok_or(())?;
    let dev_idx = vb.b(ch_off + 1).ok_or(())?;
    let prov_idx = vb.b(ch_off + 2).ok_or(())?;
    let packed_loc = vb.b(ch_off + 3).ok_or(())?;
    let ch_type = packed_loc & 0x0f;
    // Stock `_nv000263rm` (`0x2a4a24..0x2a4a44`): reject `chType > 4` and invalid `tgtGpu` bit 7.
    if ch_type > 4 || ((packed_loc >> 5) & 4) != 0 {
        return Err(());
    }
    // Only internal GPU device `0` (`THERM_DEVICE_CLASS_GPU`) is uploaded by `runtime_pmu_therm_load`;
    // reject empty slots (`class != 1`), non-GPU/GPC-TSOSC devices (`dev_idx != 0`), or out-of-range
    // providers (`> 9`, which Falcon `0x2de1` zeroes out).
    if ch_class != 0x01 || dev_idx != 0 || prov_idx > GV100_THERM_DEV_GPU_MAX_PROV {
        return Err(());
    }
    let td = read_fan_table_header(vb, BIT_P_SLOT_THERM_DEVICE, 4, 3)
        .ok_or(())?
        .ok_or(())?;
    if td.ent_cnt == 0 {
        return Err(());
    }
    let dev0_class = vb.b(td.ptr + td.hdr_sz).ok_or(())?;
    if dev0_class != 0x01 {
        return Err(());
    }

    // Optional `BIT 'P'+0x4c` Thermal Adjustment Table (`_nv000261rm`): if present, a malformed
    // table fails closed; an absent pointer (`0`) leaves stock `_nv058856rm` defaults.
    let mut b_scaling = false;
    let mut scaling = THERM_CHANNEL_DEFAULT_SCALING;
    let mut offset_sw = 0i16;
    if let Some(ta) = read_fan_table_header(vb, BIT_P_SLOT_THERM_ADJUST, 4, 5).ok_or(())? {
        let mut i = 0usize;
        while i < ta.ent_cnt {
            let ao = ta.ptr + ta.hdr_sz + i * ta.ent_sz;
            let adj_ch = vb.b(ao).ok_or(())?;
            if adj_ch == therm_ch_idx {
                b_scaling = true;
                scaling = vb.u16(ao + 1).ok_or(())? as i16;
                offset_sw = vb.u16(ao + 3).ok_or(())? as i16;
            }
            i += 1;
        }
    }

    // stock divergence SD-73: stock `_nv000261rm` (`0x2a4fd8..0x2a5011`), `_nv016161rm`
    // (`0xa779b7..0xa77a25`), and `_nv058885rm` (`0xa7415a..0xa74182`) apply `scaling: i16`
    // verbatim without rejecting `scaling <= 0` or inverted `minTemp > maxTemp`; fail closed
    // before marking the table verified so inverted/collapsed bounds never reach PMU consumers.
    if scaling <= 0 {
        return Err(());
    }
    let min_temp = scale_therm_channel_bound(THERM_DEV_GPU_MIN_TEMP_SFXP24_8, scaling, offset_sw);
    let max_temp = scale_therm_channel_bound(THERM_DEV_GPU_MAX_TEMP_SFXP24_8, scaling, offset_sw);
    if min_temp >= max_temp {
        return Err(());
    }

    Ok(DecodedThermChannelConfig {
        ch_idx: therm_ch_idx,
        ch_type,
        dev_idx,
        prov_idx,
        b_scaling,
        scaling,
        offset_sw,
        min_temp,
        max_temp,
    })
}

/// Returns whether a VBIOS `FAN_COOLER` entry type byte builds an active fan cooler
/// (`1 = ACTIVE`, `2 = ACTIVE_PWM`; `_nv013029rm`).
#[must_use]
pub(crate) const fn is_active_fan_cooler_type(cooler_type: u8) -> bool {
    matches!(cooler_type, 1 | 2)
}

/// Validated VBIOS `FAN_COOLER` (`0x58`) row fields prior to DCB GPIO / register resolution
/// (`_nv013029rm` + `_nv027030rm`), shared between slice inspection (`decode_cooler_row`) and
/// PROM polarity lookup (`nvml_ctrl::read_prom_vbios_fan_pwm_inverted`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ValidatedCoolerRow {
    pub cooler_type: u8,
    pub pwm_min_pct: u8,
    pub pwm_max_pct: u8,
    pub tach_func: u8,
    pub tach_rate: u8,
    pub pwm_func: u8,
    pub pwm_freq_hz: u32,
    pub rpm_min: u32,
    pub rpm_max: u32,
    pub prop_gain: u32,
    pub max_fan_hold_ms: u32,
    pub pwm_floor_offset_pct: u8,
    pub max_fan_pwm_pct: u8,
}

/// Parses and validates a VBIOS `FAN_COOLER` (`0x58`) row through an arbitrary bounds-checked
/// byte reader, supporting both stock `_nv013029rm` (`0x2b4157`, `0x2b4216..0x2b4235`) 22..25-byte
/// `2b5d` (defaulting `d5 = 0`) and 26+-byte `2b6d` layouts for types 1 & 2.
///
/// Reads bytes in strictly ascending address order so a single-page PROM cache (`CachedPromPage`)
/// never refetches a preceding 4 KiB page on cross-page rows.
pub(crate) fn decode_cooler_row_fields_with(
    eo: usize,
    ent_sz: usize,
    mut rd_u8: impl FnMut(usize) -> Option<u8>,
) -> Result<Option<ValidatedCoolerRow>, ()> {
    if ent_sz < 22 {
        return Err(());
    }
    let ty = rd_u8(eo).ok_or(())?;
    if ty == 0 {
        return Ok(None);
    }
    if !is_active_fan_cooler_type(ty) {
        return Err(());
    }
    let d0 = read_u32_with(&mut rd_u8, eo.checked_add(2).ok_or(())?).ok_or(())?;
    let d2 = read_u32_with(&mut rd_u8, eo.checked_add(10).ok_or(())?).ok_or(())?;
    let d3 = read_u32_with(&mut rd_u8, eo.checked_add(14).ok_or(())?).ok_or(())?;
    let d4 = read_u32_with(&mut rd_u8, eo.checked_add(18).ok_or(())?).ok_or(())?;
    let d5 = if ent_sz >= 26 {
        read_u32_with(&mut rd_u8, eo.checked_add(22).ok_or(())?).ok_or(())?
    } else {
        0
    };

    let pwm_min_pct = (d0 & 0xff) as u8;
    let pwm_max_pct = ((d0 >> 8) & 0xff) as u8;
    if pwm_min_pct > 100 || pwm_max_pct > 100 || pwm_min_pct > pwm_max_pct {
        return Err(());
    }
    let tach_func = ((d0 >> 16) & 0xff) as u8;
    let tach_rate = ((d0 >> 24) & 0xff) as u8;
    let pwm_func = (d2 & 0xff) as u8;
    let pwm_freq_hz = (d2 >> 8) & 0x00ff_ffff;
    let rpm_min = d3 & 0xffff;
    let rpm_max = (d3 >> 16) & 0xffff;
    // Stock `_nv027030rm` (`0x464a53..0x464a61`, called by `_nv027031rm` and `_nv013272rm`)
    // rejects `rpmMin > rpmMax` with `NV_ERR_INVALID_STATE` (`0x40`), while permitting
    // `rpmMin == rpmMax` when `OBJPMU+0x91a == 0`.
    if rpm_min > rpm_max {
        return Err(());
    }
    let prop_gain = d4 & 0xffff;
    let max_fan_hold_ms = (d4 >> 16) & 0xffff;
    let pwm_floor_offset_pct = (d5 & 0xff) as u8;
    let max_fan_pwm_pct = ((d5 >> 8) & 0xff) as u8;
    if pwm_floor_offset_pct > 100 || max_fan_pwm_pct > 100 {
        return Err(());
    }

    Ok(Some(ValidatedCoolerRow {
        cooler_type: ty,
        pwm_min_pct,
        pwm_max_pct,
        tach_func,
        tach_rate,
        pwm_func,
        pwm_freq_hz,
        rpm_min,
        rpm_max,
        prop_gain,
        max_fan_hold_ms,
        pwm_floor_offset_pct,
        max_fan_pwm_pct,
    }))
}

fn decode_cooler_row(
    vb: &Vbios<'_>,
    gpio_off: Option<usize>,
    io: &mut impl RegisterIo,
    eo: usize,
    ent_sz: usize,
) -> Result<Option<DecodedCooler>, ()> {
    let Some(row) = decode_cooler_row_fields_with(eo, ent_sz, |off| vb.b(off))? else {
        return Ok(None);
    };

    let gpio_table = gpio_off.ok_or(())?;
    let pwm_gpio = find_dcb41_gpio_by_func(vb, gpio_table, row.pwm_func).ok_or(())?;
    let cached = CachedGpioPwmInput {
        pin: pwm_gpio.pin,
        out_hw_enum: pwm_gpio.out_hw_enum,
        pin_enables: Some((pwm_gpio.off_enable, pwm_gpio.on_enable)),
    };
    let pwm_source = PwmSource::resolve_from_cached_gpio(io, Some(cached)).ok_or(())?;
    let pwm_period = pwm_source.pmu_raw_period(row.pwm_freq_hz).ok_or(())?;

    let tach_pin = find_dcb41_gpio_by_func(vb, gpio_table, row.tach_func).map_or(0xffu8, |g| g.pin);
    let tach_supported = tach_pin != 0xff;

    let max_fan_min_hold = ((u64::from(row.max_fan_hold_ms) * 1_000_000) >> 10) as u32;
    let max_fan_events = if max_fan_min_hold != 0 && pwm_source.supports_max_fan() {
        GV100_MAX_FAN_EVENTS
    } else {
        0
    };

    Ok(Some(DecodedCooler {
        cooler_type: row.cooler_type,
        tach_supported,
        tach_rate: row.tach_rate,
        tach_pin,
        rpm_min: row.rpm_min,
        rpm_max: row.rpm_max,
        pwm_min_fxp16: pct_to_fxp16(row.pwm_min_pct),
        pwm_max_fxp16: pct_to_fxp16(row.pwm_max_pct),
        pwm_period,
        max_fan_events,
        max_fan_pwm_fxp16: pct_to_fxp16(row.max_fan_pwm_pct),
        max_fan_min_hold,
        pwm_source,
        pwm_inverted: pwm_gpio.active_low,
        prop_gain: row.prop_gain,
        pwm_floor_offset_fxp16: pct_to_fxp16(row.pwm_floor_offset_pct),
    }))
}

/// Decoded & validated Fan Policy 3-point curve and 2-segment slopes (`_nv027098rm`
/// `0x469f61..0x46a044`), shared between VBIOS slice parsing (`decode_policy_row`) and PROM
/// policy validation (`nvml_ctrl::PerfGroupTable::single_active_fan_policy_cooler_idx`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ValidatedPolicyCurve {
    pub mid_tj: u32,
    pub mid_pwm_fxp16: u32,
    pub mid_rpm: u32,
    pub pwm_slopes: [u32; 2],
    pub rpm_slopes: [u32; 2],
}

/// Validates and computes slopes for a type-1 Fan Policy's 3-point curve (`dwords[3..=6]`, i.e.
/// entry offsets `+17..+33`), matching stock `_nv027098rm` (`0x469f61..0x46a044`: `pct <= 100`,
/// strictly increasing `dt > 0`, non-decreasing `dp >= 0` / `dr >= 0`, and checked fixed-point
/// slope arithmetic).
pub(crate) fn validate_policy_curve(
    pwm_packed: u32,
    pt0: u32,
    pt1: u32,
    pt2: u32,
) -> Option<ValidatedPolicyCurve> {
    let pts = [pt0, pt1, pt2];
    let mut pwms = [0u32; 3];
    let mut tjs = [0u32; 3];
    let mut rpms = [0u32; 3];
    let mut k = 0usize;
    while k < 3 {
        let pct = ((pwm_packed >> (8 * k)) & 0xff) as u8;
        if pct > 100 {
            return None;
        }
        pwms[k] = pct_to_fxp16(pct);
        tjs[k] = (pts[k] & 0xffff) << 3;
        rpms[k] = pts[k] >> 16;
        k += 1;
    }

    let mut pwm_slopes = [0u32; 2];
    let mut rpm_slopes = [0u32; 2];
    let mut seg = 0usize;
    while seg < 2 {
        let dt = (tjs[seg + 1] as i32).wrapping_sub(tjs[seg] as i32);
        let dp = (pwms[seg + 1] as i32).wrapping_sub(pwms[seg] as i32);
        let dr = (rpms[seg + 1] as i32).wrapping_sub(rpms[seg] as i32);
        if dt <= 0 || dp < 0 || dr < 0 {
            return None;
        }
        // Stock `_nv027098rm` (`0x469f9c..0x469fcb`): signed truncating division with half-dt rounding.
        // stock divergence SD-65: stock uses wrapping 32-bit `shl`/`add`/`idiv` without overflow
        // rejection; fail closed via `checked_mul` + `u32::try_from` so extreme deltas (`drpm >= 32768`)
        // cannot wrap negative into a corrupted fan slope.
        let pwm_num = dp.checked_mul(1 << 8)?.checked_add(dt >> 1)?;
        let pwm_slope = (pwm_num / dt).checked_mul(1 << 8)?;
        let rpm_num = dr.checked_mul(1 << 16)?.checked_add(dt >> 1)?;
        let rpm_slope = rpm_num / dt;
        pwm_slopes[seg] = u32::try_from(pwm_slope).ok()?;
        rpm_slopes[seg] = u32::try_from(rpm_slope).ok()?;
        seg += 1;
    }

    Some(ValidatedPolicyCurve {
        mid_tj: tjs[1],
        mid_pwm_fxp16: pwms[1],
        mid_rpm: rpms[1],
        pwm_slopes,
        rpm_slopes,
    })
}

fn decode_policy_row(
    vb: &Vbios<'_>,
    eo: usize,
    ent_sz: usize,
) -> Result<Option<DecodedPolicy>, ()> {
    let ty = vb.b(eo).ok_or(())?;
    if ty == 0 {
        return Ok(None);
    }
    if ty != 1 || ent_sz < 53 {
        return Err(());
    }
    let flags = vb.b(eo + 1).ok_or(())?;
    let cooler_idx = vb.b(eo + 2).ok_or(())?;
    if usize::from(cooler_idx) >= MAX_FAN_SLOTS {
        return Err(());
    }
    let sampling_period_ms = vb.u16(eo + 3).ok_or(())?;
    let mut ds = [0u32; 12];
    let mut i = 0usize;
    while i < 12 {
        ds[i] = vb.u32(eo + 5 + i * 4).ok_or(())?;
        i += 1;
    }
    let therm_ch_idx = if ent_sz > 53 {
        vb.b(eo + 53).ok_or(())?
    } else {
        0xff
    };
    let therm_channel = resolve_vbios_gpu_therm_channel(vb, therm_ch_idx)?;
    let curve = validate_policy_curve(ds[3], ds[4], ds[5], ds[6]).ok_or(())?;

    let use_pwm = ((!flags) & 1) != 0;
    let stop_hold = ((u64::from(ds[10] >> 16) * 1_000_000) >> 10) as u32;
    Ok(Some(DecodedPolicy {
        policy_type: ty,
        cooler_idx,
        sampling_period_ms,
        use_pwm,
        // `NV2080_CTRL_FAN_COOLER_ACTIVE_CONTROL_UNIT_PWM = 1`, `_RPM = 2` (`_nv027022rm`/`_nv013269rm`).
        control_unit: if use_pwm { 1 } else { 2 },
        therm_channel,
        iir_gain_min: ds[0] & 0xffff,
        iir_gain_max: ds[0] >> 16,
        iir_gain_short_term: ds[1] & 0xffff,
        iir_filter_power: ((ds[1] >> 16) & 0xff) as u8,
        iir_long_term_sampling_ratio: ((ds[1] >> 24) & 0xff) as u8,
        iir_filter_width_upper: (ds[2] >> 16) << 3,
        iir_filter_width_lower: (ds[2] & 0xffff) << 3,
        mid_tj: curve.mid_tj,
        mid_pwm_fxp16: curve.mid_pwm_fxp16,
        mid_rpm: curve.mid_rpm,
        pwm_slopes: curve.pwm_slopes,
        rpm_slopes: curve.rpm_slopes,
        fan_stop: ((flags >> 1) & 1) != 0,
        fan_stop_pwr: ((flags >> 2) & 1) != 0,
        stop_lo_t: (ds[7] & 0xffff) << 3,
        stop_hi_t: (ds[7] >> 16) << 3,
        stop_lo_p: ds[8],
        stop_hi_p: ds[9],
        stop_iir: ds[10] & 0xffff,
        stop_hold,
        stop_pwr_topo_idx: (ds[11] & 0xff) as u8,
    }))
}

/// Inspects VBIOS `BIT 'P'` Fan Cooler (`0x58`), Fan Policy (`0x5c`), Thermal Device (`0x14`),
/// Thermal Channel (`0x48`), optional Thermal Adjustment (`0x4c`), and DCB 4.1 GPIO tables,
/// resolving Volta `SCI_FAN` status fail-closed.
///
/// Requires `vb` to have been constructed with [`Vbios::new_validated`] (validated BIT header
/// signature, bounds, and checksum); unvalidated `Vbios::new` handles always return
/// `MissingOrInvalid` / `VbiosCoolingConfig::Unknown`.
#[inline(never)]
pub fn inspect_vbios_fan_tables(vb: &Vbios<'_>, io: &mut impl RegisterIo) -> DecodedFanSummary {
    let mut out = DecodedFanSummary::default();
    if !vb.bit_header_validated() {
        return out;
    }
    let Some(fc_opt) = read_fan_table_header(vb, BIT_P_SLOT_FAN_COOLER, 4, 0x16) else {
        return out;
    };
    let Some(fp_opt) = read_fan_table_header(vb, BIT_P_SLOT_FAN_POLICY, 5, 53) else {
        return out;
    };
    let Some(gpio_opt) = vb.dcb_gpio_table() else {
        return out;
    };

    let mut primary_policy: Option<DecodedPolicy> = None;
    if let Some(fp) = fp_opt {
        let mut idx_i = 0usize;
        while idx_i < fp.ent_cnt {
            let eo = fp.ptr + fp.hdr_sz + idx_i * fp.ent_sz;
            match decode_policy_row(vb, eo, fp.ent_sz) {
                Ok(Some(pol)) => {
                    out.summary.active_policy_mask |= 1u32 << idx_i;
                    out.summary.policy_target_cooler_mask |= 1u32 << pol.cooler_idx;
                    if primary_policy.is_none() {
                        primary_policy = Some(pol);
                    }
                    out.policy_slots = (idx_i + 1) as u16;
                }
                Ok(None) => {}
                Err(()) => {
                    out.summary.unrecognized_policy_present = true;
                }
            }
            idx_i += 1;
        }
    }

    // Bind cooler metadata (slot, polarity, host type, RPM/PWM bounds) to the exact cooler
    // targeted by the active policy so multi-cooler VBIOSes never mix slot 0's cooler bounds
    // with slot N's policy control unit.
    let target_cooler_idx = primary_policy.map(|p| usize::from(p.cooler_idx));
    let mut target_bound = false;
    if let Some(fc) = fc_opt {
        let mut idx_i = 0usize;
        while idx_i < fc.ent_cnt {
            let eo = fc.ptr + fc.hdr_sz + idx_i * fc.ent_sz;
            match decode_cooler_row(vb, gpio_opt, io, eo, fc.ent_sz) {
                Ok(Some(decoded)) => {
                    let bit = 1u32 << idx_i;
                    out.summary.active_cooler_mask |= bit;
                    if decoded.pwm_source.is_sci_fan() {
                        out.summary.active_sci_fan_cooler_mask |= bit;
                    }
                    if target_cooler_idx == Some(idx_i) {
                        out.primary_cooler_slot = idx_i as u8;
                        out.primary_pwm_inverted = decoded.pwm_inverted;
                        out.primary_cooler_type = decoded.cooler_type;
                        out.primary_rpm_min = decoded.rpm_min;
                        out.primary_rpm_max = decoded.rpm_max;
                        out.primary_pwm_min_fxp16 = decoded.pwm_min_fxp16;
                        out.primary_pwm_max_fxp16 = decoded.pwm_max_fxp16;
                        target_bound = true;
                    }
                    out.cooler_slots = (idx_i + 1) as u16;
                }
                Ok(None) => {}
                Err(()) => {
                    out.summary.unrecognized_cooler_present = true;
                }
            }
            idx_i += 1;
        }
    }

    out.cooler_mask = out.summary.active_cooler_mask;
    out.policy_mask = out.summary.active_policy_mask;
    if out.summary.has_unrecognized_entries() {
        return out;
    }
    // stock divergence SD-64: stock `_nv013030rm` (`0x2b460c`, `0x2b49f8..0x2b4a31`) loads
    // `OBJPMU` from `GPU+0x2120` and enforces single-policy count only when `OBJPMU+0x92b == 0`;
    // unconditionally fail closed for multi-policy VBIOSes until multi-policy arbitration is modelled.
    if out.summary.active_policy_mask.count_ones() > 1 {
        return out;
    }
    if let Some(pol) = primary_policy {
        // RM `NV2080_CTRL_FAN_COOLER_GET_INFO`/`GET_STATUS` expose 16 cooler slots (`0..16`).
        if !target_bound || usize::from(pol.cooler_idx) >= 16 {
            return out;
        }
        out.primary_control_unit = pol.control_unit;
        out.therm_channel = pol.therm_channel;
    }
    out.summary.evidence = VbiosFanTableEvidence::Verified;
    out
}

/// Decodes slot `slot` of VBIOS `FAN_COOLER` (`0x58`).
/// Returns `Some(Some(cooler))` for an active cooler, `Some(None)` for an empty/type-0 slot or
/// out-of-range slot, or `None` if the table is absent, malformed, or unrecognized.
#[inline(never)]
pub fn decode_fan_cooler_entry(
    vb: &Vbios<'_>,
    io: &mut impl RegisterIo,
    slot: usize,
) -> Option<Option<DecodedCooler>> {
    let fc = read_fan_table_header(vb, BIT_P_SLOT_FAN_COOLER, 4, 0x16)??;
    if slot >= fc.ent_cnt {
        return Some(None);
    }
    let gpio_opt = vb.dcb_gpio_table()?;
    let eo = fc.ptr + fc.hdr_sz + slot * fc.ent_sz;
    decode_cooler_row(vb, gpio_opt, io, eo, fc.ent_sz).ok()
}

/// Decodes slot `slot` of VBIOS `FAN_POLICY` (`0x5c`).
/// Returns `Some(Some(policy))` for an active policy, `Some(None)` for an empty/type-0 slot or
/// out-of-range slot, or `None` if the table is absent, malformed, or unrecognized.
#[inline(never)]
pub fn decode_fan_policy_entry(vb: &Vbios<'_>, slot: usize) -> Option<Option<DecodedPolicy>> {
    let fp = read_fan_table_header(vb, BIT_P_SLOT_FAN_POLICY, 5, 53)??;
    if slot >= fp.ent_cnt {
        return Some(None);
    }
    let eo = fp.ptr + fp.hdr_sz + slot * fp.ent_sz;
    decode_policy_row(vb, eo, fp.ent_sz).ok()
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::fan_cooler::{VbiosCoolingConfig, NV_PGC6_SCI_FAN_CFG0, SCI_FAN_CFG0_ENABLE};
    use nv_rs_abi::NvStatus;
    use std::vec;

    struct SciRegIo(u32);
    impl RegisterIo for SciRegIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_PGC6_SCI_FAN_CFG0 {
                Ok(self.0)
            } else {
                Ok(0)
            }
        }
        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }

    fn build_synthetic_gv100_rom(active: bool, active_low: bool) -> [u8; 0x600] {
        let mut rom = [0u8; 0x600];
        // BIT header at 0x100: hdr_sz=12, tok_sz=6, tok_cnt=1, token 'P' v2 at 0x10c
        rom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        rom[0x108] = 12;
        rom[0x109] = 6;
        rom[0x10a] = 1;
        let mut sum = 0u8;
        for &b in &rom[0x100..0x10b] {
            sum = sum.wrapping_add(b);
        }
        rom[0x10b] = 0u8.wrapping_sub(sum);
        // Token 'P' v2: size=0x80, data ptr=0x200
        rom[0x10c] = 0x50;
        rom[0x10d] = 2;
        rom[0x10e..0x110].copy_from_slice(&0x0080u16.to_le_bytes());
        rom[0x110..0x112].copy_from_slice(&0x0200u16.to_le_bytes());
        // BIT 'P' slots: 0x14 (THERM_DEVICE at 0x520), 0x48 (THERM_CHANNEL at 0x540),
        // 0x58 (FAN_COOLER at 0x300), and 0x5c (FAN_POLICY at 0x340).
        rom[0x214..0x218].copy_from_slice(&0x0520u32.to_le_bytes());
        rom[0x248..0x24c].copy_from_slice(&0x0540u32.to_le_bytes());
        rom[0x258..0x25c].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x25c..0x260].copy_from_slice(&0x0340u32.to_le_bytes());

        // THERM_DEVICE table at 0x520: ver=0x10, hdr_sz=4, ent_sz=3, ent_cnt=2
        //   [0] = CLASS_GPU (0x01), [1] = CLASS_GPU_GPC_TSOSC (0x02)
        rom[0x520..0x524].copy_from_slice(&[0x10, 4, 3, 2]);
        rom[0x524..0x527].copy_from_slice(&[0x01, 0x00, 0x00]);
        rom[0x527..0x52a].copy_from_slice(&[0x02, 0x00, 0x00]);

        // THERM_CHANNEL table at 0x540: ver=0x10, hdr_sz=9, ent_sz=5, ent_cnt=16
        //   [0] = DEVICE (dev=0, prov=5 GPU_MAX), [1] = DEVICE (dev=0, prov=6 GPU_AVG),
        //   [3] = DEVICE (dev=1, prov=1 GPC TSOSC — unsupported by minimal THERM_DEVICE[0]),
        //   [14..15] = empty (class=0), matching stock Quadro GV100 layout.
        rom[0x540..0x549].copy_from_slice(&[0x10, 9, 5, 16, 0, 0, 0, 0, 0]);
        rom[0x549..0x54e].copy_from_slice(&[0x01, 0x00, 0x05, 0x00, 0xc1]);
        rom[0x54e..0x553].copy_from_slice(&[0x01, 0x00, 0x06, 0x01, 0x01]);
        rom[0x549 + 3 * 5..0x549 + 4 * 5].copy_from_slice(&[0x01, 0x01, 0x01, 0x01, 0x00]);

        // DCB 4.1 at 0x400 with GPIO table at 0x440
        rom[0x36..0x38].copy_from_slice(&0x0400u16.to_le_bytes());
        rom[0x400] = 0x41; // DCB version 4.1
        rom[0x401] = 23; // minimum DCB 4.0-4.2 header length (`_nv000066rm`)
        rom[0x406..0x40a].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
        rom[0x40a..0x40c].copy_from_slice(&0x0440u16.to_le_bytes());
        // GPIO table header: ver=0x41, hdr_sz=6, ent_cnt=2, ent_sz=5
        rom[0x440..0x444].copy_from_slice(&[0x41, 6, 2, 5]);
        // Entry 0: pin=16, func=0x09 (PWM), out_hw_enum=0x00, off_enable=1, on_enable=1
        let pwm_w0: u32 = 16 | (0x09 << 8);
        let pwm_b4: u8 = if active_low { 0xbf } else { 0xff };
        rom[0x446..0x44a].copy_from_slice(&pwm_w0.to_le_bytes());
        rom[0x44a] = pwm_b4;
        // Entry 1: pin=13, func=0x3d (TACH)
        let tach_w0: u32 = 13 | (0x3d << 8);
        rom[0x44b..0x44f].copy_from_slice(&tach_w0.to_le_bytes());
        rom[0x44f] = 0x20;

        // FAN_COOLER table at 0x300: ver=0x10, hdr_sz=4, ent_sz=26, ent_cnt=1
        rom[0x300..0x304].copy_from_slice(&[0x10, 4, 26, 1]);
        // FAN_POLICY table at 0x340: ver=0x10, hdr_sz=5, ent_sz=54, ent_cnt=1
        rom[0x340..0x345].copy_from_slice(&[0x10, 5, 54, 1, 0]);

        if active {
            // Synthetic active cooler (type 2, 20..100%, 27 kHz, 1100..3770 RPM, propGain=0x0b85)
            rom[0x304] = 2;
            rom[0x305] = 0;
            let fc_dwords: [u32; 6] = [
                0x023d_6414,
                0x0000_1000,
                0x0069_7809,
                0x0eba_044c,
                0x1388_0b85,
                0x0000_6400,
            ];
            for (i, dw) in fc_dwords.iter().enumerate() {
                let off = 0x306 + i * 4;
                rom[off..off + 4].copy_from_slice(&dw.to_le_bytes());
            }

            // Synthetic type 1 policy targeting cooler 0, thermCh=0, sampling=200ms
            rom[0x345] = 1; // type
            rom[0x346] = 1; // flags (bit0=1 -> bUsePwm=0)
            rom[0x347] = 0; // coolerIdx
            rom[0x348..0x34a].copy_from_slice(&200u16.to_le_bytes());
            let fp_dwords: [u32; 12] = [
                0x0500_0200,                    // iirGainMin=0x200, iirGainMax=0x500
                0x0502_0400,                    // shortTerm=0x400, filterPower=2, ratio=5
                0x0100_0080,                    // widthLower=0x80<<3, widthUpper=0x100<<3
                0x0064_3c14,                    // pwm pts: 20%, 60%, 100%
                (1100u32 << 16) | (40u32 << 5), // pt0: 40C, 1100 RPM
                (2400u32 << 16) | (70u32 << 5), // pt1: 70C, 2400 RPM
                (3770u32 << 16) | (90u32 << 5), // pt2: 90C, 3770 RPM
                0x0000_0000,
                0,
                0,
                0,
                0x0000_00ff, // stopPwrTopoIdx=0xff
            ];
            for (i, dw) in fp_dwords.iter().enumerate() {
                let off = 0x34a + i * 4;
                rom[off..off + 4].copy_from_slice(&dw.to_le_bytes());
            }
            rom[0x345 + 53] = 0; // thermChIdx=0
        }
        rom
    }

    #[test]
    fn pct_to_fxp16_matches_stock_rounding() {
        assert_eq!(pct_to_fxp16(0), 0);
        assert_eq!(pct_to_fxp16(20), 0x3333);
        assert_eq!(pct_to_fxp16(30), 0x4ccd);
        assert_eq!(pct_to_fxp16(50), 0x8000);
        assert_eq!(pct_to_fxp16(100), 0x1_0000);

        // Policy curve slope overflow guard (stock divergence SD-65): `drpm = 40000` overflows
        // signed `i32` on `* (1 << 16)` and fails closed (`None`), while `drpm = 30000` over
        // `30 C` (`dt = 30 << 8`) yields `256_000`.
        let pt = |temp_c: u32, rpm: u32| (rpm << 16) | (temp_c << 5);
        assert_eq!(
            validate_policy_curve(0x0064_3c14, pt(40, 1_000), pt(70, 41_000), pt(90, 42_000)),
            None
        );
        let ok = validate_policy_curve(0x0064_3c14, pt(40, 1_000), pt(70, 31_000), pt(90, 32_000))
            .expect("drpm=30000 fits in signed fixed-point numerator");
        assert_eq!(ok.rpm_slopes[0], 256_000);
    }

    #[test]
    fn inspect_and_decode_active_sci_fan_and_passive_boards() {
        let active_rom = build_synthetic_gv100_rom(true, true);
        let vb = Vbios::new_validated(&active_rom, 0x100, 0x600, 0).unwrap();
        let mut io = SciRegIo(SCI_FAN_CFG0_ENABLE | 1000);

        let decoded = inspect_vbios_fan_tables(&vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(decoded.summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        assert!(decoded.primary_pwm_inverted);
        assert_eq!(decoded.cooler_slots, 1);
        assert_eq!(decoded.cooler_mask, 1);
        assert_eq!(decoded.policy_slots, 1);
        assert_eq!(decoded.policy_mask, 1);

        let cooler = decode_fan_cooler_entry(&vb, &mut io, 0).unwrap().unwrap();
        assert_eq!(cooler.cooler_type, 2);
        assert!(cooler.tach_supported);
        assert_eq!(cooler.tach_rate, 2);
        assert_eq!(cooler.tach_pin, 13);
        assert_eq!(cooler.rpm_min, 1100);
        assert_eq!(cooler.rpm_max, 3770);
        assert_eq!(cooler.pwm_min_fxp16, 0x3333);
        assert_eq!(cooler.pwm_max_fxp16, 0x1_0000);
        assert_eq!(cooler.pwm_period, 1000);
        assert_eq!(cooler.max_fan_events, GV100_MAX_FAN_EVENTS);
        assert_eq!(cooler.max_fan_pwm_fxp16, 0x1_0000);
        assert_eq!(cooler.max_fan_min_hold, 0x004a_817c);
        assert_eq!(cooler.pwm_source, PwmSource::SciFan);
        assert!(cooler.pwm_inverted);
        assert_eq!(cooler.prop_gain, 0x0b85);
        assert_eq!(cooler.pwm_floor_offset_fxp16, 0);

        // Short 22-byte (`2b5d`) type-2 cooler layout (`_nv013029rm` `0x2b4157` / `0x2b4216`):
        // omitted trailing dword `d5` defaults to zero (`max_fan_pwm_fxp16 = 0`,
        // `pwm_floor_offset_fxp16 = 0`) while preserving `d0..d4`.
        let mut short_t2_rom = active_rom;
        short_t2_rom[0x302] = 22; // ent_sz = 22
        let short_t2_vb = Vbios::new_validated(&short_t2_rom, 0x100, 0x600, 0).unwrap();
        let short_t2_dec = inspect_vbios_fan_tables(&short_t2_vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(short_t2_dec.summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        let short_cooler = decode_fan_cooler_entry(&short_t2_vb, &mut io, 0)
            .unwrap()
            .unwrap();
        assert_eq!(short_cooler.cooler_type, 2);
        assert_eq!(short_cooler.prop_gain, 0x0b85);
        assert_eq!(short_cooler.max_fan_pwm_fxp16, 0);
        assert_eq!(short_cooler.pwm_floor_offset_fxp16, 0);

        let policy = decode_fan_policy_entry(&vb, 0).unwrap().unwrap();
        assert_eq!(policy.policy_type, 1);
        assert_eq!(policy.therm_channel.ch_idx, 0);
        assert_eq!(policy.cooler_idx, 0);
        assert_eq!(policy.sampling_period_ms, 200);
        assert!(!policy.use_pwm);
        assert_eq!(policy.control_unit, 2);
        assert_eq!(policy.iir_gain_min, 0x200);
        assert_eq!(policy.iir_gain_max, 0x500);
        assert_eq!(policy.iir_gain_short_term, 0x400);
        assert_eq!(policy.iir_filter_power, 2);
        assert_eq!(policy.iir_long_term_sampling_ratio, 5);
        assert_eq!(policy.iir_filter_width_upper, 0x100 << 3);
        assert_eq!(policy.iir_filter_width_lower, 0x80 << 3);
        assert_eq!(policy.mid_tj, (70u32 << 5) << 3);
        assert_eq!(policy.mid_pwm_fxp16, pct_to_fxp16(60));
        assert_eq!(policy.mid_rpm, 2400);
        assert!(policy.pwm_slopes[0] > 0 && policy.pwm_slopes[1] > 0);
        assert!(policy.rpm_slopes[0] > 0 && policy.rpm_slopes[1] > 0);
        assert_eq!(policy.stop_pwr_topo_idx, 0xff);

        // If SCI_FAN_CFG0[27] is clear, cooler fails closed to Unknown.
        let mut disabled_io = SciRegIo(1000);
        let fail_closed = inspect_vbios_fan_tables(&vb, &mut disabled_io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(fail_closed.summary),
            VbiosCoolingConfig::Unknown
        );

        // Passive board (type 0 entries): ConfirmedPassive.
        let passive_rom = build_synthetic_gv100_rom(false, true);
        let passive_vb = Vbios::new_validated(&passive_rom, 0x100, 0x600, 0).unwrap();
        let passive = inspect_vbios_fan_tables(&passive_vb, &mut disabled_io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(passive.summary),
            VbiosCoolingConfig::ConfirmedPassive
        );
        assert_eq!(passive.cooler_mask, 0);
        assert_eq!(passive.policy_mask, 0);

        // Short BIT 'P' token (size < 0x60) must fail closed to Unknown, never ConfirmedPassive.
        let mut short_p = build_synthetic_gv100_rom(false, true);
        short_p[0x10e..0x110].copy_from_slice(&0x0058u16.to_le_bytes());
        let short_vb = Vbios::new_validated(&short_p, 0x100, 0x600, 0).unwrap();
        let short_dec = inspect_vbios_fan_tables(&short_vb, &mut disabled_io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(short_dec.summary),
            VbiosCoolingConfig::Unknown
        );

        // More than one active Fan Policy entry fails closed (stock divergence SD-64).
        let mut two_pol = build_synthetic_gv100_rom(true, true);
        two_pol[0x343] = 2; // ent_cnt = 2
        let row0 = two_pol[0x345..0x345 + 54].to_vec();
        two_pol[0x345 + 54..0x345 + 108].copy_from_slice(&row0);
        let two_vb = Vbios::new_validated(&two_pol, 0x100, 0x600, 0).unwrap();
        let two_dec = inspect_vbios_fan_tables(&two_vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(two_dec.summary),
            VbiosCoolingConfig::Unknown
        );
    }

    #[test]
    fn bit_validation_nonzero_therm_ch_pwm_mode_holes_and_gpio_aliases() {
        // 1. Malformed BIT header (bad checksum, out-of-bounds P-token) refused.
        let mut bad_cksum = build_synthetic_gv100_rom(true, true);
        bad_cksum[0x10b] ^= 0x01;
        assert!(Vbios::new_validated(&bad_cksum, 0x100, 0x600, 0).is_none());

        // An unvalidated `Vbios::new` handle must NEVER return `Verified` / `ConfirmedPassive`
        // (even on a ROM with explicit zero fan slots or valid active tables), while
        // `Vbios::new_validated` on a valid ROM with explicit zero fan slots returns
        // `Verified` / `ConfirmedPassive`.
        let mut zero_slots = build_synthetic_gv100_rom(false, true);
        zero_slots[0x258..0x260].fill(0); // explicit zero FAN_COOLER and FAN_POLICY pointers
        let mut unval_io = SciRegIo(SCI_FAN_CFG0_ENABLE | 1000);
        let validated_zero = Vbios::new_validated(&zero_slots, 0x100, 0x600, 0).unwrap();
        let validated_zero_dec = inspect_vbios_fan_tables(&validated_zero, &mut unval_io);
        assert_eq!(
            validated_zero_dec.summary.evidence,
            VbiosFanTableEvidence::Verified
        );
        assert_eq!(
            VbiosCoolingConfig::from_summary(validated_zero_dec.summary),
            VbiosCoolingConfig::ConfirmedPassive
        );
        let mut bad_cksum_zero = zero_slots;
        bad_cksum_zero[0x10b] ^= 0x01; // bad checksum
        let mut bad_sig_zero = zero_slots;
        bad_sig_zero[0x102] = b'X'; // bad BIT signature
        for (label, rom_case, expect_new_validated_none) in [
            ("zero-slots bad checksum", bad_cksum_zero, true),
            ("zero-slots bad signature", bad_sig_zero, true),
            (
                "active rom via Vbios::new",
                build_synthetic_gv100_rom(true, true),
                false,
            ),
        ] {
            if expect_new_validated_none {
                assert!(
                    Vbios::new_validated(&rom_case, 0x100, 0x600, 0).is_none(),
                    "{label}: new_validated must reject"
                );
            }
            let unval = Vbios::new(&rom_case, 0x100, 0x600, 0).unwrap();
            let dec = inspect_vbios_fan_tables(&unval, &mut unval_io);
            assert_eq!(
                dec.summary.evidence,
                VbiosFanTableEvidence::MissingOrInvalid,
                "{label}: unvalidated Vbios::new must stay MissingOrInvalid"
            );
            assert_eq!(
                VbiosCoolingConfig::from_summary(dec.summary),
                VbiosCoolingConfig::Unknown,
                "{label}: unvalidated Vbios::new must fail closed to Unknown"
            );
        }

        let mut bad_p_span = build_synthetic_gv100_rom(true, true);
        bad_p_span[0x10e..0x110].copy_from_slice(&0x0500u16.to_le_bytes()); // 0x200 + 0x500 > 0x600
        assert!(Vbios::new_validated(&bad_p_span, 0x100, 0x600, 0).is_none());

        // Null BIT 'P' v2 `data_ptr == 0` must be refused by both `Vbios::new` and
        // `Vbios::new_validated` so ROM header bytes at `0x58`/`0x5c` cannot be parsed as fan
        // table pointers (both 6-byte and 8-byte BIT directories).
        let mut null_p = build_synthetic_gv100_rom(true, true);
        null_p[0x110..0x112].copy_from_slice(&0u16.to_le_bytes());
        assert!(Vbios::new(&null_p, 0x100, 0x600, 0).is_none());
        assert!(Vbios::new_validated(&null_p, 0x100, 0x600, 0).is_none());
        let mut null_p_wide = null_p;
        null_p_wide[0x109] = 8;
        let mut nwsum = 0u8;
        for &b in &null_p_wide[0x100..0x10b] {
            nwsum = nwsum.wrapping_add(b);
        }
        null_p_wide[0x10b] = 0u8.wrapping_sub(nwsum);
        null_p_wide[0x110..0x114].copy_from_slice(&0u32.to_le_bytes());
        assert!(Vbios::new(&null_p_wide, 0x100, 0x600, 0).is_none());
        assert!(Vbios::new_validated(&null_p_wide, 0x100, 0x600, 0).is_none());

        // Checksum-valid 8-byte BIT directory (`token_size = 8`, `"2b1w1d"` 32-bit `data_ptr`,
        // stock `_nv037435rm` `0x26115e` -> `0x261270`) with a nonzero high word (`0x0001_0600`)
        // AND nonzero expansion delta (`base = 0x500`, `expansion = 0x100`): the directory pointer
        // is used raw without expansion remapping (`_nv037435rm` `0x262690`), while table pointers
        // inside the 'P' payload above `base` (`0x520` / `0x540`) still remap to `0x620` / `0x640`.
        let mut wide_bit = vec![0u8; 0x1_0800];
        let base_rom = build_synthetic_gv100_rom(true, true);
        wide_bit[..0x600].copy_from_slice(&base_rom);
        // Move BIT 'P' payload to raw 0x1_0600 (leaving 0x1_0700..0x1_0800 zeroed) and move
        // THERM_DEVICE / THERM_CHANNEL (> base 0x500) to their expansion-remapped offsets 0x620/0x640.
        wide_bit[0x1_0600..0x1_0680].copy_from_slice(&base_rom[0x200..0x280]);
        wide_bit[0x200..0x280].fill(0);
        wide_bit[0x620..0x6a0].copy_from_slice(&base_rom[0x520..0x5a0]);
        wide_bit[0x520..0x5a0].fill(0);
        wide_bit[0x109] = 8; // token_size = 8
        let mut wsum = 0u8;
        for &b in &wide_bit[0x100..0x10b] {
            wsum = wsum.wrapping_add(b);
        }
        wide_bit[0x10b] = 0u8.wrapping_sub(wsum);
        wide_bit[0x10c] = 0x50;
        wide_bit[0x10d] = 2;
        wide_bit[0x10e..0x110].copy_from_slice(&0x0080u16.to_le_bytes());
        wide_bit[0x110..0x114].copy_from_slice(&0x0001_0600u32.to_le_bytes());
        let wide_vb = Vbios::new_validated(&wide_bit, 0x100, 0x500, 0x100).unwrap();
        let mut wide_io = SciRegIo(SCI_FAN_CFG0_ENABLE | 1000);
        assert_eq!(
            VbiosCoolingConfig::from_summary(
                inspect_vbios_fan_tables(&wide_vb, &mut wide_io).summary
            ),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        let mut wide_oob = wide_bit;
        wide_oob[0x110..0x114].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        assert!(Vbios::new_validated(&wide_oob, 0x100, 0x500, 0x100).is_none());

        let mut io = SciRegIo(SCI_FAN_CFG0_ENABLE | 1000);

        // 2. Non-zero thermChIdx=1 (dev=0, prov=6 GPU_AVG) + PWM mode (flags=0 -> bUsePwm=1) +
        //    GPIO alias lowest-pin selection: put higher-pin alias 0x7b (pin 20, active-high)
        //    BEFORE lower-pin 0x09 (pin 16, active-low) and confirm pin 16 wins.
        let mut rom = build_synthetic_gv100_rom(true, true);
        rom[0x346] = 0x00; // flags bit 0 clear -> PWM control mode (use_pwm = true)
        rom[0x345 + 53] = 1; // thermChIdx = 1 (dev=0, prov=6)
        rom[0x442] = 3; // 3 GPIO entries: [0]=pin20/0x7b, [1]=pin16/0x09, [2]=pin13/0x3d
        let hi_alias_w0: u32 = 20 | (0x7b << 8);
        let lo_pwm_w0: u32 = 16 | (0x09 << 8);
        let tach_w0: u32 = 13 | (0x3d << 8);
        rom[0x446..0x44a].copy_from_slice(&hi_alias_w0.to_le_bytes());
        rom[0x44a] = 0xff; // pin 20 active-high (must NOT win over pin 16)
        rom[0x44b..0x44f].copy_from_slice(&lo_pwm_w0.to_le_bytes());
        rom[0x44f] = 0xbf; // pin 16 active-low (lowest physical pin -> must win!)
        rom[0x450..0x454].copy_from_slice(&tach_w0.to_le_bytes());
        rom[0x454] = 0x20;
        assert_eq!(dcb_gpio_func_to_logical(0x09), Some(0x0a));
        assert_eq!(dcb_gpio_func_to_logical(0x7b), Some(0x0a));
        assert_eq!(dcb_gpio_func_to_logical(0x3d), Some(0x47));
        assert_eq!(dcb_gpio_func_to_logical(0x13), None);

        let vb = Vbios::new_validated(&rom, 0x100, 0x600, 0).unwrap();
        let dec = inspect_vbios_fan_tables(&vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(dec.summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        assert!(
            dec.primary_pwm_inverted,
            "lowest pin (16, active-low) must win"
        );
        assert_eq!(dec.primary_control_unit, 1); // PWM mode
        assert_eq!(dec.therm_channel.ch_idx, 1);
        assert_eq!(dec.therm_channel.prov_idx, 6);
        assert_eq!(dec.therm_channel.dev_idx, 0);
        assert!(!dec.therm_channel.b_scaling);
        assert_eq!(dec.therm_channel.scaling, 0x0100);
        assert_eq!(dec.therm_channel.offset_sw, 0);
        assert_eq!(dec.therm_channel.min_temp, -40 << 8);
        assert_eq!(dec.therm_channel.max_temp, 150 << 8);
        let fp = decode_fan_policy_entry(&vb, 0).unwrap().unwrap();
        assert_eq!(fp.therm_channel.ch_idx, 1);
        assert!(fp.use_pwm);

        // Also confirm pure mismatched-code alias (cooler 0x09 -> single DCB row 0x7b on pin 16).
        let mut single_alias = build_synthetic_gv100_rom(true, true);
        let alias16_w0: u32 = 16 | (0x7b << 8);
        single_alias[0x446..0x44a].copy_from_slice(&alias16_w0.to_le_bytes());
        let single_vb = Vbios::new_validated(&single_alias, 0x100, 0x600, 0).unwrap();
        assert_eq!(
            VbiosCoolingConfig::from_summary(inspect_vbios_fan_tables(&single_vb, &mut io).summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );

        // Same-pin alias repeat registration (`_nv030006rm` `0x9e1b08..0x9e1b85`): the later row
        // on the same physical pin updates `on_data` polarity in both directions.
        let mut same_pin = build_synthetic_gv100_rom(true, true);
        same_pin[0x442] = 3;
        same_pin[0x446..0x44a].copy_from_slice(&(16u32 | (0x09 << 8)).to_le_bytes());
        same_pin[0x44a] = 0xff; // first: pin 16 active-high
        same_pin[0x44b..0x44f].copy_from_slice(&(16u32 | (0x7b << 8)).to_le_bytes());
        same_pin[0x44f] = 0xbf; // second: pin 16 active-low (must overwrite first)
        same_pin[0x450..0x454].copy_from_slice(&(13u32 | (0x3d << 8)).to_le_bytes());
        same_pin[0x454] = 0x20;
        let same_vb = Vbios::new_validated(&same_pin, 0x100, 0x600, 0).unwrap();
        assert!(inspect_vbios_fan_tables(&same_vb, &mut io).primary_pwm_inverted);
        same_pin[0x44a] = 0xbf; // first: active-low
        same_pin[0x44f] = 0xff; // second: active-high (must overwrite first)
        let same_vb2 = Vbios::new_validated(&same_pin, 0x100, 0x600, 0).unwrap();
        assert!(!inspect_vbios_fan_tables(&same_vb2, &mut io).primary_pwm_inverted);

        // Stock per-function pin mask + per-pin descriptor overwrite (`_nv030006rm`
        // `0x9e1ae5..0x9e1b97`, `_nv029968rm`, `_nv030022rm` `0x9e46e2..0x9e470a`, `_nv030016rm`
        // `0x9e34b7..0x9e34e0`): row 0 registers pin 16 as `0x09` (active-low), row 1 registers
        // pin 20 as alias `0x7b` (active-low), and row 2 registers `0x3d` (TACH, active-high) on
        // pin 16. `0x09`'s function mask retains pin 16 as its lowest pin while pin 16's
        // descriptor is overwritten to active-high; a trailing unused `func == 0xff` skip row on
        // pin 16 must NOT overwrite pin 16's descriptor.
        let mut shared_pin = [0u8; 0x60];
        shared_pin[0..4].copy_from_slice(&[0x41, 6, 4, 5]);
        shared_pin[6..10].copy_from_slice(&(16u32 | (0x09 << 8)).to_le_bytes());
        shared_pin[10] = 0xbf; // pin 16, func 0x09, active-low
        shared_pin[11..15].copy_from_slice(&(20u32 | (0x7b << 8)).to_le_bytes());
        shared_pin[15] = 0xbf; // pin 20, func 0x7b (alias of 0x09), active-low
        shared_pin[16..20].copy_from_slice(&(16u32 | (0x3d << 8)).to_le_bytes());
        shared_pin[20] = 0xff; // pin 16 descriptor overwritten to active-high (TACH)
        shared_pin[21..25].copy_from_slice(&(16u32 | (0xff << 8)).to_le_bytes());
        shared_pin[25] = 0xbf; // unused skip entry (func 0xff) on pin 16 -> ignored
        let winner = find_dcb41_gpio_by_func_with(0, shared_pin.len(), 0x09, |off| {
            shared_pin.get(off).copied()
        })
        .expect("pin 16 remains lowest bit in 0x09's function mask");
        assert_eq!(winner.pin, 16);
        assert_eq!(winner.func, 0x3d);
        assert!(!winner.active_low);

        // Unmapped function (`0x13` -> `_nv059995rm` returns `0 <= 0xfe`) still calls
        // `_nv030006rm` and overwrites pin 16's descriptor; a subsequent re-registration of `0x09`
        // on pin 16 hits `_nv030006rm` `0x9e1b16` (`pin_logical = 0xff`), which `_nv030022rm` rejects.
        shared_pin[2] = 5;
        shared_pin[21..25].copy_from_slice(&(16u32 | (0x13 << 8)).to_le_bytes());
        shared_pin[25] = 0xbf; // unmapped func 0x13 -> logical 0, active-low
        shared_pin[26..30].copy_from_slice(&(16u32 | (0xff << 8)).to_le_bytes());
        shared_pin[30] = 0xff; // skipped
        let unmapped_win = find_dcb41_gpio_by_func_with(0, shared_pin.len(), 0x09, |off| {
            shared_pin.get(off).copied()
        })
        .expect("unmapped func 0x13 overwrites pin 16 descriptor with logical 0");
        assert_eq!(unmapped_win.pin, 16);
        assert_eq!(unmapped_win.func, 0x13);
        assert!(unmapped_win.active_low);
        shared_pin[26..30].copy_from_slice(&(16u32 | (0x09 << 8)).to_le_bytes());
        assert_eq!(
            find_dcb41_gpio_by_func_with(0, shared_pin.len(), 0x09, |off| {
                shared_pin.get(off).copied()
            }),
            None
        );

        // Skipped row mask-clear parity (`_nv059910rm` `0x2b6e2f..0x2b6e42` -> `_nv030020rm`
        // `0x9e19a0` -> `_nv030008rm` `0x9e1a2c..0x9e1a54` with `pin = 0xff`):
        // - Pass 2: at pin 16, `0x09` (PWM), `0x0f` (`logical = 0x10`, skip-clearable), skipped
        //   `0x0f` (bit 6 set, even with pin field `0`), `0x3d` (TACH), fresh `0x0f` (active-low).
        //   The skipped `0x0f` clears `func_mask[0x10]`, so the final `0x0f` registers cleanly
        //   instead of hitting `0x9e1b16` and PWM `0x09` resolves to pin 16 with active-low.
        let mut skip_clear = [0u8; 0x60];
        skip_clear[0..4].copy_from_slice(&[0x41, 6, 5, 5]);
        let write_gpio_row = |buf: &mut [u8], idx: usize, w0: u32, b4: u8| {
            let off = 6 + idx * 5;
            buf[off..off + 4].copy_from_slice(&w0.to_le_bytes());
            buf[off + 4] = b4;
        };
        write_gpio_row(&mut skip_clear, 0, 16 | (0x09 << 8), 0xff); // PWM active-high
        write_gpio_row(&mut skip_clear, 1, 16 | (0x0f << 8), 0xff); // logical 0x10 active-high
        write_gpio_row(&mut skip_clear, 2, 0x40 | (0x0f << 8), 0xff); // skipped 0x0f (pin=0)
        write_gpio_row(&mut skip_clear, 3, 16 | (0x3d << 8), 0xff); // TACH active-high
        write_gpio_row(&mut skip_clear, 4, 16 | (0x0f << 8), 0xbf); // fresh 0x0f active-low
        let skip_win = find_dcb41_gpio_by_func_with(0, skip_clear.len(), 0x09, |off| {
            skip_clear.get(off).copied()
        })
        .expect("skipped 0x0f clears func_mask[0x10], preventing 0x9e1b16 invalidation");
        assert_eq!(skip_win.pin, 16);
        assert_eq!(skip_win.func, 0x0f);
        assert!(skip_win.active_low);

        // Non-clearable function (`0x3d` -> `logical = 0x47`, not in `_nv030020rm`) does NOT clear
        // its function mask on `entry.skip`, so the conflict at `0x9e1b16` still triggers `None`.
        let mut non_clear = [0u8; 0x60];
        non_clear[0..4].copy_from_slice(&[0x41, 6, 5, 5]);
        write_gpio_row(&mut non_clear, 0, 16 | (0x09 << 8), 0xff);
        write_gpio_row(&mut non_clear, 1, 16 | (0x3d << 8), 0xff);
        write_gpio_row(&mut non_clear, 2, 16 | 0x40 | (0x3d << 8), 0xff);
        write_gpio_row(&mut non_clear, 3, 16 | (0x0f << 8), 0xff);
        write_gpio_row(&mut non_clear, 4, 16 | (0x3d << 8), 0xbf);
        assert_eq!(
            find_dcb41_gpio_by_func_with(0, non_clear.len(), 0x09, |off| {
                non_clear.get(off).copied()
            }),
            None
        );

        // Pass 1: a skipped `0x0f` (`logical = 0x10`) clears earlier pin 5 from `func_mask[0x10]`
        // so pin 20 wins (or returns `None` if no subsequent row re-registers it), whereas a
        // skipped `0x09` (`logical = 0x0a`, not in `_nv030020rm`) leaves pin 5 intact.
        let mut pass1_clear = [0u8; 0x40];
        pass1_clear[0..4].copy_from_slice(&[0x41, 6, 3, 5]);
        write_gpio_row(&mut pass1_clear, 0, 5 | (0x0f << 8), 0xff);
        write_gpio_row(&mut pass1_clear, 1, 0x40 | (0x0f << 8), 0xff);
        write_gpio_row(&mut pass1_clear, 2, 20 | (0x0f << 8), 0xbf);
        let p1 = find_dcb41_gpio_by_func_with(0, pass1_clear.len(), 0x0f, |off| {
            pass1_clear.get(off).copied()
        })
        .expect("pin 20 registered after skipped 0x0f cleared pin 5");
        assert_eq!(p1.pin, 20);
        assert!(p1.active_low);
        pass1_clear[2] = 2; // drop row 2 -> cleared mask returns None
        assert_eq!(
            find_dcb41_gpio_by_func_with(0, pass1_clear.len(), 0x0f, |off| {
                pass1_clear.get(off).copied()
            }),
            None
        );
        pass1_clear[2] = 3;
        write_gpio_row(&mut pass1_clear, 0, 5 | (0x09 << 8), 0xff);
        write_gpio_row(&mut pass1_clear, 1, 0x40 | (0x09 << 8), 0xff);
        write_gpio_row(&mut pass1_clear, 2, 20 | (0x09 << 8), 0xbf);
        let p1_keep = find_dcb41_gpio_by_func_with(0, pass1_clear.len(), 0x09, |off| {
            pass1_clear.get(off).copied()
        })
        .expect("skipped 0x09 does not clear func_mask[0x0a]");
        assert_eq!(p1_keep.pin, 5);
        assert!(!p1_keep.active_low);

        // Parent DCB header validation (`_nv000066rm` / `_nv000071rm`): invalid version, short
        // header length (< 23), or truncated header extent past `len` must fail closed (`None` /
        // `Unknown`), while `dcb == 0` or valid DCB with `gpio == 0` stays `Some(None)`.
        for (ver, hdr_len) in [(0u8, 0u8), (0x43, 53), (0x41, 22)] {
            let mut bad_dcb = build_synthetic_gv100_rom(true, true);
            bad_dcb[0x400] = ver;
            bad_dcb[0x401] = hdr_len;
            assert_eq!(
                find_dcb41_gpio_table_with(bad_dcb.len(), |off| bad_dcb.get(off).copied()),
                None
            );
            let bad_dcb_vb = Vbios::new_validated(&bad_dcb, 0x100, 0x600, 0).unwrap();
            assert_eq!(
                VbiosCoolingConfig::from_summary(
                    inspect_vbios_fan_tables(&bad_dcb_vb, &mut io).summary
                ),
                VbiosCoolingConfig::Unknown
            );
        }
        let mut trunc_dcb = build_synthetic_gv100_rom(true, true);
        trunc_dcb[0x36..0x38].copy_from_slice(&0x05f0u16.to_le_bytes());
        trunc_dcb[0x5f0] = 0x41;
        trunc_dcb[0x5f1] = 23; // 0x5f0 + 23 = 0x607 > 0x600
        trunc_dcb[0x5f6..0x5fa].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
        trunc_dcb[0x5fa..0x5fc].copy_from_slice(&0x0440u16.to_le_bytes());
        assert_eq!(
            find_dcb41_gpio_table_with(trunc_dcb.len(), |off| trunc_dcb.get(off).copied()),
            None
        );
        let trunc_dcb_vb = Vbios::new_validated(&trunc_dcb, 0x100, 0x600, 0).unwrap();
        assert_eq!(
            VbiosCoolingConfig::from_summary(
                inspect_vbios_fan_tables(&trunc_dcb_vb, &mut io).summary
            ),
            VbiosCoolingConfig::Unknown
        );
        // Stock `_nv000066rm` fixed-layout bounds (`23 / 25 / 27 / 35`): declared `hdr_len = 36`
        // with exactly 35 backed bytes is accepted (matching `rom_dcb::parse_header`), while
        // `hdr_len = 35` with 34 backed bytes or `hdr_len = 25` with 24 backed bytes is rejected.
        for (dcb_off, hdr_len, expected) in [
            (0x600 - 35, 36u8, Some(Some(0x0440usize))),
            (0x600 - 34, 35u8, None),
            (0x600 - 24, 25u8, None),
        ] {
            let mut clipped = build_synthetic_gv100_rom(true, true);
            clipped[0x36..0x38].copy_from_slice(&(dcb_off as u16).to_le_bytes());
            clipped[dcb_off] = 0x41;
            clipped[dcb_off + 1] = hdr_len;
            clipped[dcb_off + 6..dcb_off + 10].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
            clipped[dcb_off + 0x0a..dcb_off + 0x0c].copy_from_slice(&0x0440u16.to_le_bytes());
            assert_eq!(
                find_dcb41_gpio_table_with(clipped.len(), |off| clipped.get(off).copied()),
                expected,
                "dcb_off={dcb_off:#x} hdr_len={hdr_len}"
            );
        }
        let mut zero_gpio_dcb = build_synthetic_gv100_rom(false, true);
        zero_gpio_dcb[0x40a..0x40c].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            find_dcb41_gpio_table_with(zero_gpio_dcb.len(), |off| zero_gpio_dcb.get(off).copied()),
            Some(None)
        );
        zero_gpio_dcb[0x36..0x38].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            find_dcb41_gpio_table_with(zero_gpio_dcb.len(), |off| zero_gpio_dcb.get(off).copied()),
            Some(None)
        );

        // Full declared GPIO table extent (`gpio_off + hdr_sz + ent_cnt * ent_sz <= len`):
        // a 0x600-byte ROM with GPIO table at 0x5f0 and header `[0x41, 6, 1, 255]` (5-byte prefix
        // readable, declared end 0x6f5 > 0x600) must fail closed, while an otherwise identical
        // stride-5 table fitting exactly at `end == len` (`0x5f5 + 6 + 5 == 0x600`) succeeds.
        let mut overrun_gpio = build_synthetic_gv100_rom(true, true);
        overrun_gpio[0x40a..0x40c].copy_from_slice(&0x05f0u16.to_le_bytes());
        overrun_gpio[0x5f0..0x5f4].copy_from_slice(&[0x41, 6, 1, 255]);
        overrun_gpio[0x5f6..0x5fa].copy_from_slice(&(16u32 | (0x09 << 8)).to_le_bytes());
        overrun_gpio[0x5fa] = 0xbf;
        assert_eq!(
            find_dcb41_gpio_by_func_with(0x5f0, overrun_gpio.len(), 0x09, |off| {
                overrun_gpio.get(off).copied()
            }),
            None
        );
        let overrun_vb = Vbios::new_validated(&overrun_gpio, 0x100, 0x600, 0).unwrap();
        assert_eq!(
            VbiosCoolingConfig::from_summary(
                inspect_vbios_fan_tables(&overrun_vb, &mut io).summary
            ),
            VbiosCoolingConfig::Unknown
        );
        let mut exact_fit_gpio = build_synthetic_gv100_rom(true, true);
        exact_fit_gpio[0x40a..0x40c].copy_from_slice(&0x05f5u16.to_le_bytes());
        exact_fit_gpio[0x5f5..0x5f9].copy_from_slice(&[0x41, 6, 1, 5]);
        exact_fit_gpio[0x5fb..0x5ff].copy_from_slice(&(16u32 | (0x09 << 8)).to_le_bytes());
        exact_fit_gpio[0x5ff] = 0xbf; // end = 0x5f5 + 6 + 5 = 0x600 == len
        let exact_entry = find_dcb41_gpio_by_func_with(0x5f5, exact_fit_gpio.len(), 0x09, |off| {
            exact_fit_gpio.get(off).copied()
        })
        .expect("exact-fit GPIO table at end == len must succeed");
        assert_eq!(exact_entry.pin, 16);
        assert!(exact_entry.active_low);
        let exact_vb = Vbios::new_validated(&exact_fit_gpio, 0x100, 0x600, 0).unwrap();
        assert_eq!(
            VbiosCoolingConfig::from_summary(inspect_vbios_fan_tables(&exact_vb, &mut io).summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );

        // 3. Invalid thermal channel bindings fail closed:
        //    - slot 3 (dev=1 GPC TSOSC, not uploaded by minimal THERM_DEVICE[0]),
        //    - slot 14 (empty class=0 in stock Quadro mask),
        //    - slot 16 (>= THERM_CHANNEL_SLOTS).
        for bad_idx in [3u8, 14u8, THERM_CHANNEL_SLOTS as u8] {
            let mut bad_ch = rom;
            bad_ch[0x345 + 53] = bad_idx;
            let bad_ch_vb = Vbios::new_validated(&bad_ch, 0x100, 0x600, 0).unwrap();
            assert_eq!(
                VbiosCoolingConfig::from_summary(
                    inspect_vbios_fan_tables(&bad_ch_vb, &mut io).summary
                ),
                VbiosCoolingConfig::Unknown,
                "thermChIdx={bad_idx} must fail closed"
            );
        }

        // 4. Leading type-0 holes preserve raw BOARDOBJ slot index 1 and bit 1.
        let mut hole_rom = build_synthetic_gv100_rom(true, true);
        let fc_row = hole_rom[0x304..0x304 + 26].to_vec();
        let fp_row = hole_rom[0x345..0x345 + 54].to_vec();
        // Relocate FAN_POLICY table to 0x480 so 2-entry FAN_COOLER fits at 0x300..0x338.
        hole_rom[0x25c..0x260].copy_from_slice(&0x0480u32.to_le_bytes());
        hole_rom[0x303] = 2; // 2 cooler slots: slot 0 = type 0 hole, slot 1 = active cooler
        hole_rom[0x304..0x304 + 26].fill(0);
        hole_rom[0x304 + 26..0x304 + 52].copy_from_slice(&fc_row);
        hole_rom[0x480..0x485].copy_from_slice(&[0x10, 5, 54, 2, 0]);
        hole_rom[0x485..0x485 + 54].fill(0); // slot 0 = type 0 hole
        hole_rom[0x485 + 54..0x485 + 108].copy_from_slice(&fp_row);
        hole_rom[0x485 + 54 + 2] = 1; // policy[1].coolerIdx = 1

        let hole_vb = Vbios::new_validated(&hole_rom, 0x100, 0x600, 0).unwrap();
        let hole_dec = inspect_vbios_fan_tables(&hole_vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(hole_dec.summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        assert_eq!(hole_dec.cooler_slots, 2);
        assert_eq!(hole_dec.cooler_mask, 0b10);
        assert_eq!(hole_dec.primary_cooler_slot, 1);
        assert_eq!(hole_dec.policy_slots, 2);
        assert_eq!(hole_dec.policy_mask, 0b10);
        assert_eq!(decode_fan_cooler_entry(&hole_vb, &mut io, 0), Some(None));
        assert!(decode_fan_cooler_entry(&hole_vb, &mut io, 1)
            .unwrap()
            .is_some());
        assert_eq!(decode_fan_policy_entry(&hole_vb, 0), Some(None));
        assert_eq!(
            decode_fan_policy_entry(&hole_vb, 1)
                .unwrap()
                .unwrap()
                .cooler_idx,
            1
        );

        // 5. Two active coolers (slot 0 = type 1 800..2500 RPM, slot 1 = type 2 1100..3770 RPM)
        //    with one policy targeting coolerIdx=1 binds ALL primary metadata (slot, type,
        //    polarity, RPM/PWM bounds, control_unit) to cooler 1.
        let mut two_coolers = hole_rom;
        let mut slot0_row = fc_row;
        slot0_row[0] = 1; // type 1 ACTIVE_PWM (distinct from slot 1's type 2)
        slot0_row[2] = 10; // pwmMin 10%
        slot0_row[3] = 80; // pwmMax 80%
        slot0_row[14..18].copy_from_slice(&((2500u32 << 16) | 800u32).to_le_bytes());
        two_coolers[0x304..0x304 + 26].copy_from_slice(&slot0_row);
        let two_vb = Vbios::new_validated(&two_coolers, 0x100, 0x600, 0).unwrap();
        let two_dec = inspect_vbios_fan_tables(&two_vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(two_dec.summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        assert_eq!(two_dec.cooler_mask, 0b11);
        assert_eq!(two_dec.primary_cooler_slot, 1);
        assert_eq!(two_dec.primary_cooler_type, 2);
        assert_eq!(two_dec.primary_rpm_min, 1100);
        assert_eq!(two_dec.primary_rpm_max, 3770);
        assert_eq!(two_dec.primary_pwm_min_fxp16, pct_to_fxp16(20));
        assert_eq!(two_dec.primary_pwm_max_fxp16, pct_to_fxp16(100));
        assert_eq!(two_dec.primary_control_unit, 2);

        // 6. Inverted RPM bounds (`rpm_min > rpm_max`) fail closed matching stock `_nv027030rm`
        //    (`0x464a53..0x464a61` -> `0x40`), while equal bounds (`rpm_min == rpm_max`) pass.
        let mut inverted_rpm = build_synthetic_gv100_rom(true, true);
        inverted_rpm[0x304 + 14..0x304 + 18]
            .copy_from_slice(&((1000u32 << 16) | 4000u32).to_le_bytes());
        let inv_vb = Vbios::new_validated(&inverted_rpm, 0x100, 0x600, 0).unwrap();
        let inv_dec = inspect_vbios_fan_tables(&inv_vb, &mut io);
        assert_eq!(
            inv_dec.summary.evidence,
            VbiosFanTableEvidence::MissingOrInvalid
        );
        assert_eq!(
            VbiosCoolingConfig::from_summary(inv_dec.summary),
            VbiosCoolingConfig::Unknown
        );
        assert_eq!(decode_fan_cooler_entry(&inv_vb, &mut io, 0), None);

        let mut equal_rpm = build_synthetic_gv100_rom(true, true);
        equal_rpm[0x304 + 14..0x304 + 18]
            .copy_from_slice(&((1500u32 << 16) | 1500u32).to_le_bytes());
        let eq_vb = Vbios::new_validated(&equal_rpm, 0x100, 0x600, 0).unwrap();
        let eq_dec = inspect_vbios_fan_tables(&eq_vb, &mut io);
        assert_eq!(
            VbiosCoolingConfig::from_summary(eq_dec.summary),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        assert_eq!(eq_dec.primary_rpm_min, 1500);
        assert_eq!(eq_dec.primary_rpm_max, 1500);

        // Even when the policy-targeted cooler (slot 1) is valid, an invalid non-targeted cooler
        // (slot 0 with inverted RPM) must keep `evidence == MissingOrInvalid`.
        two_coolers[0x304 + 14..0x304 + 18]
            .copy_from_slice(&((1000u32 << 16) | 4000u32).to_le_bytes());
        let bad_peer_vb = Vbios::new_validated(&two_coolers, 0x100, 0x600, 0).unwrap();
        let bad_peer_dec = inspect_vbios_fan_tables(&bad_peer_vb, &mut io);
        assert_eq!(
            bad_peer_dec.summary.evidence,
            VbiosFanTableEvidence::MissingOrInvalid
        );
        assert!(bad_peer_dec.summary.unrecognized_cooler_present);
        assert_eq!(
            VbiosCoolingConfig::from_summary(bad_peer_dec.summary),
            VbiosCoolingConfig::Unknown
        );
    }

    #[test]
    fn therm_channel_adjustment_and_bounds_match_stock() {
        let mut io = SciRegIo(SCI_FAN_CFG0_ENABLE | 1000);
        let mut rom = build_synthetic_gv100_rom(true, true);
        // Set ch[0] packed loc byte (`row[3]` at `0x549 + 3`): chType = 2, relLoc = 1, tgtGpu = 0.
        rom[0x549 + 3] = 0x12;
        // Attach `BIT 'P'+0x4c` Thermal Adjustment Table at `0x5a0` (after `0x540..0x599`):
        // header: ver=0x10, hdr_sz=4, ent_sz=5, ent_cnt=2
        // row 0: chIdx=0, scaling=0x0100 (1.0), offsetSw=0
        // row 1: chIdx=1, scaling=0x0102 (1.0078125), offsetSw=-0x0080 (-0.5 C)
        rom[0x24c..0x250].copy_from_slice(&0x05a0u32.to_le_bytes());
        rom[0x5a0..0x5a4].copy_from_slice(&[0x10, 4, 5, 2]);
        rom[0x5a4] = 0;
        rom[0x5a5..0x5a7].copy_from_slice(&0x0100i16.to_le_bytes());
        rom[0x5a7..0x5a9].copy_from_slice(&0i16.to_le_bytes());
        rom[0x5a9] = 1;
        rom[0x5aa..0x5ac].copy_from_slice(&0x0102i16.to_le_bytes());
        rom[0x5ac..0x5ae].copy_from_slice(&(-0x0080i16).to_le_bytes());

        let vb = Vbios::new_validated(&rom, 0x100, 0x600, 0).unwrap();
        let dec = inspect_vbios_fan_tables(&vb, &mut io);
        assert_eq!(dec.therm_channel.ch_idx, 0);
        assert_eq!(dec.therm_channel.ch_type, 2);
        assert_eq!(dec.therm_channel.dev_idx, 0);
        assert_eq!(dec.therm_channel.prov_idx, 5);
        assert!(dec.therm_channel.b_scaling);
        assert_eq!(dec.therm_channel.scaling, 0x0100);
        assert_eq!(dec.therm_channel.offset_sw, 0);
        assert_eq!(dec.therm_channel.min_temp, -40 << 8);
        assert_eq!(dec.therm_channel.max_temp, 150 << 8);

        // Select ch[1] to verify non-unity scaling and negative offset rounding (`_nv016161rm`).
        let mut rom_ch1 = rom;
        rom_ch1[0x345 + 53] = 1;
        let vb1 = Vbios::new_validated(&rom_ch1, 0x100, 0x600, 0).unwrap();
        let dec1 = inspect_vbios_fan_tables(&vb1, &mut io);
        assert!(dec1.therm_channel.b_scaling);
        assert_eq!(dec1.therm_channel.scaling, 0x0102);
        assert_eq!(dec1.therm_channel.offset_sw, -0x0080);
        assert_eq!(
            dec1.therm_channel.min_temp,
            scale_therm_channel_bound(-40 << 8, 0x0102, -0x0080)
        );
        assert_eq!(
            dec1.therm_channel.max_temp,
            scale_therm_channel_bound(150 << 8, 0x0102, -0x0080)
        );
        // Verify exact `_nv016161rm` half-bit rounding on both positive and negative products.
        assert_eq!(scale_therm_channel_bound(1, 0x0080, 0), 1);
        assert_eq!(scale_therm_channel_bound(-1, 0x0080, 0), -2);

        // Malformed `BIT 'P'+0x4c` fails closed.
        let mut bad_adj = rom;
        bad_adj[0x5a0] = 0x20; // unsupported version
        let bad_vb = Vbios::new_validated(&bad_adj, 0x100, 0x600, 0).unwrap();
        assert_eq!(
            VbiosCoolingConfig::from_summary(inspect_vbios_fan_tables(&bad_vb, &mut io).summary),
            VbiosCoolingConfig::Unknown
        );

        // Non-positive thermal adjustment scaling (stock divergence SD-73): `scaling = -256`
        // would invert `[-40 C, +150 C]` to `[+40 C, -150 C]` and `scaling = 0` would collapse
        // both bounds to `offset_sw`; both fail closed instead of marking the table verified.
        assert_eq!(scale_therm_channel_bound(-40 << 8, -256, 0), 40 << 8);
        assert_eq!(scale_therm_channel_bound(150 << 8, -256, 0), -150 << 8);
        for bad_scaling in [-256i16, -1i16, 0i16] {
            let mut inv_adj = rom;
            inv_adj[0x5a5..0x5a7].copy_from_slice(&bad_scaling.to_le_bytes());
            inv_adj[0x5a7..0x5a9].copy_from_slice(&0i16.to_le_bytes());
            let inv_vb = Vbios::new_validated(&inv_adj, 0x100, 0x600, 0).unwrap();
            let inv_dec = inspect_vbios_fan_tables(&inv_vb, &mut io);
            assert_eq!(
                inv_dec.summary.evidence,
                VbiosFanTableEvidence::MissingOrInvalid,
                "scaling={bad_scaling} must not produce Verified"
            );
            assert_eq!(
                VbiosCoolingConfig::from_summary(inv_dec.summary),
                VbiosCoolingConfig::Unknown,
                "scaling={bad_scaling} must fail closed"
            );
            assert_eq!(decode_fan_policy_entry(&inv_vb, 0), None);
        }
    }
}
