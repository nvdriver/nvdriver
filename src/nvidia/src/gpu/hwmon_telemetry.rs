//! Pure `no_std` 580.178.04 GSP-RM telemetry codec for Linux `/sys/class/hwmon`.
//!
//! Encodes request payloads and decodes live replies for both:
//! 1. Active TTL-cached GSP-RM polling from `hwmon_adapter.c` (making `/sys/class/hwmon`
//!    standalone for `lm-sensors` / `btop` / `nvtop` without any NVML daemon running).
//! 2. Zero-extra-RPC reply mirroring when an NVML client already queries these controls
//!    through `gsp_route.rs`.

/// `NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_INFO` (1456 B).
pub const CMD_THERMAL_CHANNEL_GET_INFO: u32 = 0x2080_853a;
pub const LEN_THERMAL_CHANNEL_GET_INFO: usize = 1456;

/// `NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_STATUS` (1832 B).
pub const CMD_THERMAL_CHANNEL_GET_STATUS: u32 = 0x2080_853b;
pub const LEN_THERMAL_CHANNEL_GET_STATUS: usize = 1832;

/// `NV2080_CTRL_CMD_THERMAL_EVENT_TEMP` (24 B).
pub const CMD_THERMAL_EVENT_TEMP: u32 = 0x2080_8546;
pub const LEN_THERMAL_EVENT_TEMP: usize = 24;
pub const THERMAL_EVENT_SLOWDOWN: u8 = 0x0d;
/// Slowdown thermal event IDs scanned by `libnvidia-ml.so.620.85.02`
/// (`cDeviceGetSlowdownTemperatureThresholdInternalUncached` @ `0xc1790`): every event in
/// `0x09..=0x14` is queried via `0x2080_8546`, skipping `NV_ERR_NOT_SUPPORTED` (`0x56`), and the
/// lowest valid threshold is returned.
pub const THERMAL_SLOWDOWN_EVENTS: [u8; 12] = [
    0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14,
];
/// Pre-Ampere (Kepler–Turing) shutdown thermal event ID (`0x03`), used by both
/// `libnvidia-ml.so.580.178.04` (`0xb6960..0xb6989`) and `libnvidia-ml.so.620.85.02`
/// (`0xc1cff..0xc1d28`).
pub const THERMAL_EVENT_SHUTDOWN_PRE_AMPERE: u8 = 0x03;
/// Ampere+ shutdown thermal event ID on 615/620+ GMCAPI GSP-RM (`0x15`), matching
/// `libnvidia-ml.so.620.85.02` (`cDeviceGetShutdownTemperatureThresholdInternal` @ `0xc1cff`).
/// On 615/620+, `0x16` shifted to the higher emergency/OVERT threshold (e.g. 117 °C vs 101 °C
/// shutdown on AD107GLM under 615.71.09).
pub const THERMAL_EVENT_SHUTDOWN_GMC: u8 = 0x15;
/// Ampere+ shutdown thermal event ID on 580 GSP-RM (`0x16`), matching
/// `libnvidia-ml.so.580.178.04` (`cDeviceGetShutdownTemperatureThresholdInternal` @ `0xb6960`).
pub const THERMAL_EVENT_SHUTDOWN: u8 = 0x16;

/// Returns the exact `0x2080_8546` (`THERMAL_EVENT_TEMP`) shutdown event ID queried by
/// `libnvidia-ml` for the active GSP-RM ABI (`gmc`: 615/620+ vs 580) and GPU architecture.
#[inline]
pub const fn shutdown_thermal_event_id(gmc: bool, is_pre_ampere: bool) -> u8 {
    if is_pre_ampere {
        THERMAL_EVENT_SHUTDOWN_PRE_AMPERE
    } else if gmc {
        THERMAL_EVENT_SHUTDOWN_GMC
    } else {
        THERMAL_EVENT_SHUTDOWN
    }
}

/// `NV2080_CTRL_CMD_THERMAL_POLICY_GET_INFO` (1784 B). Ada GSP-RM answers `0x2080_8546`
/// with `NV_ERR_NOT_SUPPORTED`; libnvidia-ml then derives the limits from this policy pair.
pub const CMD_THERMAL_POLICY_GET_INFO: u32 = 0x2080_852a;
pub const LEN_THERMAL_POLICY_GET_INFO: usize = 1784;

/// `NV2080_CTRL_CMD_THERMAL_POLICY_GET_CONTROL` (1440 B).
pub const CMD_THERMAL_POLICY_GET_CONTROL: u32 = 0x2080_852c;
pub const LEN_THERMAL_POLICY_GET_CONTROL: usize = 1440;

/// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO` (11680 B).
pub const CMD_PMGR_PWR_MONITOR_GET_INFO: u32 = 0x2080_a612;
pub const LEN_PMGR_PWR_MONITOR_GET_INFO: usize = 11680;

/// `NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS` (16916 B).
pub const CMD_PMGR_PWR_MONITOR_GET_STATUS: u32 = 0x2080_a613;
pub const LEN_PMGR_PWR_MONITOR_GET_STATUS: usize = 16916;

/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO` (8620 B).
pub const CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
pub const LEN_PMGR_PWR_POLICY_GET_INFO: usize = 8620;

/// `NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET` (8 B).
pub const CMD_PMGR_PWR_POLICY_LIMIT_GET: u32 = 0x2080_a61f;
pub const LEN_PMGR_PWR_POLICY_LIMIT_GET: usize = 8;

/// `NV2080_CTRL_CMD_CLK_GET_INFO_V2` (1544 B).
pub const CMD_CLK_GET_INFO_V2: u32 = 0x2080_9004;
pub const LEN_CLK_GET_INFO_V2: usize = 1544;
pub const CLK_DOMAIN_GPCCLK: u32 = 0x0000_0001;
pub const CLK_DOMAIN_MCLK: u32 = 0x0000_0010;

/// `NV2080_CTRL_CMD_PERF_GET_UTILIZATION_V2` (1168 B).
pub const CMD_PERF_GET_UTILIZATION_V2: u32 = 0x2080_a097;
pub const LEN_PERF_GET_UTILIZATION_V2: usize = 1168;
pub const UTIL_DOMAIN_GR: u32 = 0x0000_0001;
pub const UTIL_DOMAIN_FB: u32 = 0x0000_0010;

/// `NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE` (4 B).
pub const CMD_PERF_GET_CURRENT_PSTATE: u32 = 0x2080_2068;
pub const LEN_PERF_GET_CURRENT_PSTATE: usize = 4;

/// `NV2080_CTRL_CMD_VOLT_RAILS_GET_INFO` (2188 B in 580, 2444 B in 615/620).
pub const CMD_VOLT_RAILS_GET_INFO: u32 = 0x2080_b201;
pub const LEN_VOLT_RAILS_GET_INFO: usize = 2188;
pub const LEN_VOLT_RAILS_GET_INFO_GMC: usize = 2444;
const VOLT_RAIL_INFO_STRIDE_580: usize = 0x44;
const VOLT_RAIL_INFO_STRIDE_GMC: usize = 0x4c;

/// `NV2080_CTRL_CMD_VOLT_RAILS_GET_STATUS` (3232 B in 580, 3360 B in 615/620).
pub const CMD_VOLT_RAILS_GET_STATUS: u32 = 0x2080_b202;
pub const LEN_VOLT_RAILS_GET_STATUS: usize = 3232;
pub const LEN_VOLT_RAILS_GET_STATUS_GMC: usize = 3360;
const VOLT_RAIL_STATUS_STRIDE_580: usize = 0x64;
const VOLT_RAIL_STATUS_STRIDE_GMC: usize = 0x68;
pub const VOLT_RAIL_DOMAIN_LOGIC: u8 = 1;

/// `HwmonSample::valid_mask` bits.
pub const VALID_TEMP: u32 = 1 << 0;
pub const VALID_TEMP_MAX: u32 = 1 << 1;
pub const VALID_TEMP_CRIT: u32 = 1 << 2;
pub const VALID_POWER: u32 = 1 << 3;
pub const VALID_POWER_CAP: u32 = 1 << 4;
pub const VALID_VOLT: u32 = 1 << 5;
pub const VALID_GPC_CLK: u32 = 1 << 6;
pub const VALID_MEM_CLK: u32 = 1 << 7;
pub const VALID_GPU_UTIL: u32 = 1 << 8;
pub const VALID_MEM_UTIL: u32 = 1 << 9;
pub const VALID_PSTATE: u32 = 1 << 10;
pub const VALID_TEMP_HOTSPOT: u32 = 1 << 11;
pub const VALID_TEMP_MEM: u32 = 1 << 12;
pub const VALID_PIN_TELEMETRY: u32 = 1 << 13;

/// C-ABI telemetry snapshot shared between Rust GSP-RM polling and `hwmon_adapter.c`.
/// Must stay layout-identical to `struct nv_rs_hwmon_sample` in `hwmon_adapter.h` (120 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwmonSample {
    pub valid_mask: u32,
    pub temp_mc: i32,
    pub temp_max_mc: i32,
    pub temp_crit_mc: i32,
    pub power_uw: u64,
    pub power_cap_uw: u64,
    pub volt_mv: u32,
    pub gpc_mhz: u32,
    pub mem_mhz: u32,
    pub gpu_util_pct: u32,
    pub mem_util_pct: u32,
    pub pstate: u32,
    pub temp_hotspot_mc: i32,
    pub temp_mem_mc: i32,
    pub pin_valid_mask: u8,
    pub pin_source: u8,
    pub pin_guard_flags: u8,
    pub _pin_pad: u8,
    pub curr_pin_ma: [u32; super::hwmon_12vhpwr::PIN_COUNT],
    pub in_pin_mv: [u32; super::hwmon_12vhpwr::PIN_COUNT],
    /// Elapsed milliseconds between pin/rail acquisition and sample publication (`0` = now).
    /// Allows `hwmon_adapter.c` to enforce the 2-second TTL from acquisition rather than publication.
    pub pin_acq_age_ms: u32,
}
const _: () = assert!(core::mem::size_of::<HwmonSample>() == 120);

impl HwmonSample {
    /// Builds a field-masked snapshot containing ONLY measurements that actually
    /// arrived from a live poll. Unavailable (`None`) fields keep their `valid_mask`
    /// bit cleared so `/sys/class/hwmon` returns `-ENODATA` instead of publishing
    /// cached fallback defaults (such as 30 C / 830 mV).
    pub fn from_optional_readings(
        temp_c: Option<u32>,
        power_mw: Option<u32>,
        gpc_khz: Option<u32>,
        mclk_khz: Option<u32>,
        gpu_util_pct: Option<u32>,
        mem_util_pct: Option<u32>,
    ) -> Self {
        let mut s = Self::default();
        if let Some(c) = temp_c {
            if c > 0 && c <= 150 {
                s.temp_mc = (c * 1000) as i32;
                s.valid_mask |= VALID_TEMP;
            }
        }
        if let Some(mw) = power_mw {
            if mw > 0 {
                s.power_uw = u64::from(mw) * 1000;
                s.valid_mask |= VALID_POWER;
            }
        }
        if let Some(khz) = gpc_khz {
            let mhz = khz / 1000;
            if mhz > 0 {
                s.gpc_mhz = mhz.min(i32::MAX as u32);
                s.valid_mask |= VALID_GPC_CLK;
            }
        }
        if let Some(khz) = mclk_khz {
            let mhz = khz / 1000;
            if mhz > 0 {
                s.mem_mhz = mhz.min(i32::MAX as u32);
                s.valid_mask |= VALID_MEM_CLK;
            }
        }
        if let Some(pct) = gpu_util_pct {
            s.gpu_util_pct = pct.min(100);
            s.valid_mask |= VALID_GPU_UTIL;
        }
        if let Some(pct) = mem_util_pct {
            s.mem_util_pct = pct.min(100);
            s.valid_mask |= VALID_MEM_UTIL;
        }
        s
    }

    /// Adds rail voltage in millivolts from a microvolt reading when `>= 1 mV`.
    pub fn with_volt_uv(mut self, volt_uv: u32) -> Self {
        if volt_uv >= 1000 {
            self.volt_mv = (volt_uv / 1000).min(i32::MAX as u32);
            self.valid_mask |= VALID_VOLT;
        }
        self
    }

    /// Adds a performance state index (`0..=15`, e.g. `0` for `P0`, `8` for `P8`).
    pub fn with_pstate(mut self, pstate: u32) -> Self {
        if pstate <= 15 {
            self.pstate = pstate;
            self.valid_mask |= VALID_PSTATE;
        }
        self
    }

    /// Applies decoded per-pin 12VHPWR/12V-2x6 or multi-rail PMGR current/voltage telemetry.
    pub fn apply_pin_telemetry(
        &mut self,
        snap: &super::hwmon_12vhpwr::PinTelemetrySnapshot,
    ) -> bool {
        let mask = snap.valid_mask & 0x3f;
        if mask == 0 || snap.source == super::hwmon_12vhpwr::PIN_SOURCE_NONE {
            return false;
        }
        self.pin_valid_mask = mask;
        self.pin_source = snap.source;
        self.pin_guard_flags = snap.guard_flags;
        let mut i = 0usize;
        while i < super::hwmon_12vhpwr::PIN_COUNT {
            self.curr_pin_ma[i] = snap.curr_ma[i];
            self.in_pin_mv[i] = snap.volt_mv[i];
            i += 1;
        }
        self.valid_mask |= VALID_PIN_TELEMETRY;
        true
    }
}

use crate::le::{get::u32 as rd32, set::u32 as wr32};

/// Converts NVIDIA S24.8 fixed-point Celsius to millidegrees Celsius in `i64`
/// so callers can validate range before narrowing to `i32`.
#[inline(always)]
pub fn fxp24_8_to_millic_i64(raw: i32) -> i64 {
    (i64::from(raw) * 1000) >> 8
}

/// Converts NVIDIA S24.8 fixed-point Celsius to millidegrees Celsius, saturating on overflow.
#[inline(always)]
pub fn fxp24_8_to_millic(raw: i32) -> i32 {
    fxp24_8_to_millic_i64(raw).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Validates an S24.8 `NvTemp` live GPU temperature reading in millidegrees Celsius.
#[inline]
fn valid_temp_mc(raw: i32) -> Option<i32> {
    let mc = fxp24_8_to_millic_i64(raw);
    if (-40_000..=150_000).contains(&mc) && mc != 0 {
        Some(mc as i32)
    } else {
        None
    }
}

/// Validates a live board power reading (mW) and converts it to microwatts.
#[inline]
fn valid_power_mw_to_uw(mw: u32) -> Option<u64> {
    if (1..=2_000_000).contains(&mw) {
        Some(u64::from(mw) * 1000)
    } else {
        None
    }
}

/// Validates an active GPU power cap (mW) and converts it to microwatts.
#[inline]
fn valid_power_cap_mw_to_uw(mw: u32) -> Option<u64> {
    if (1_000..=2_000_000).contains(&mw) {
        Some(u64::from(mw) * 1000)
    } else {
        None
    }
}

/// Converts a single-bit `NV2080_CTRL_PERF_PSTATES_P*` mask (`1 << n`) to P-state index `0..=15`.
/// Rejects `0` (`UNDEFINED`) and non-power-of-two values such as `0xffff_ffff`, matching
/// `libnvidia-ml.so.620.85.02` (`0x38550`).
#[inline]
fn decode_current_pstate_mask(mask: u32) -> Option<u32> {
    if !mask.is_power_of_two() {
        return None;
    }
    let idx = mask.trailing_zeros();
    (idx <= 15).then_some(idx)
}

/// Thermal channel types (`NV2080_CTRL_THERMAL_THERM_CHANNEL_TYPE_*`) stored at
/// `0x30 + idx * 0x2c + 1` in `0x2080_853a` (`THERMAL_CHANNEL_GET_INFO`, 1456 B).
pub const THERM_CH_TYPE_GPU_AVG: u8 = 0;
pub const THERM_CH_TYPE_GPU_MAX: u8 = 1;
pub const THERM_CH_TYPE_MEMORY: u8 = 3;

const THERM_INFO_CHANNELS_OFF: usize = 0x30;
const THERM_INFO_CHANNEL_STRIDE: usize = 0x2c;

/// Discovered GPU thermal channel indices from `0x2080_853a` (`THERMAL_CHANNEL_GET_INFO`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThermalChannelMap {
    /// `temp1`: primary GPU edge / average temperature channel.
    pub gpu_edge: Option<u8>,
    /// `temp2`: GPU hotspot / max temperature channel (only set when distinct from `gpu_edge`).
    pub gpu_hotspot: Option<u8>,
    /// `temp3`: VRAM (GDDR6/6X/7 or HBM) junction temperature channel.
    pub vram_junc: Option<u8>,
}

impl ThermalChannelMap {
    pub const fn is_empty(&self) -> bool {
        self.gpu_edge.is_none() && self.gpu_hotspot.is_none() && self.vram_junc.is_none()
    }

    /// Bitmask of all discovered thermal channels for a single `0x2080_853b` RPC.
    pub const fn poll_mask(&self) -> u32 {
        let mut mask = 0u32;
        if let Some(ch) = self.gpu_edge {
            if ch < 32 {
                mask |= 1u32 << ch;
            }
        }
        if let Some(ch) = self.gpu_hotspot {
            if ch < 32 {
                mask |= 1u32 << ch;
            }
        }
        if let Some(ch) = self.vram_junc {
            if ch < 32 {
                mask |= 1u32 << ch;
            }
        }
        mask
    }
}

fn valid_therm_ch(ch: u8, mask: u32) -> Option<u8> {
    if ch < 32 && (mask == 0 || (mask & (1u32 << ch)) != 0) {
        Some(ch)
    } else {
        None
    }
}

fn find_therm_ch_by_type(
    buf: &[u8],
    mask: u32,
    ch_type: u8,
    skip_a: Option<u8>,
    skip_b: Option<u8>,
) -> Option<u8> {
    let mut i = 0u8;
    while i < 32 {
        if (mask & (1u32 << i)) != 0 && Some(i) != skip_a && Some(i) != skip_b {
            let off = THERM_INFO_CHANNELS_OFF + usize::from(i) * THERM_INFO_CHANNEL_STRIDE;
            if off + 2 <= buf.len() && buf[off] != 0 && buf[off + 1] == ch_type {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Parses GPU edge, GPU hotspot, and VRAM junction channel indices from a `0x2080_853a` reply.
///
/// Reads `priChIdx[]` at `+0x24` (`GPU_AVG`), `+0x25` (`GPU_MAX`), and `+0x27` (`MEMORY`),
/// falling back to the per-channel table at `+0x30 + i * 0x2c` when a primary index is
/// absent (`0xff`). `gpu_hotspot` is populated only when distinct from `gpu_edge`, and
/// `vram_junc` is populated only when distinct from both GPU channels.
pub fn parse_thermal_channels(buf: &[u8]) -> ThermalChannelMap {
    if buf.len() < 0x28 {
        return ThermalChannelMap::default();
    }
    let mask = rd32(buf, 0x04).unwrap_or(0);
    let pri_avg = valid_therm_ch(buf[0x24], mask);
    let pri_max = valid_therm_ch(buf[0x25], mask);
    let pri_mem = valid_therm_ch(buf[0x27], mask);

    let gpu_edge = pri_avg
        .or(pri_max)
        .or_else(|| find_therm_ch_by_type(buf, mask, THERM_CH_TYPE_GPU_AVG, None, None))
        .or_else(|| (mask != 0).then(|| mask.trailing_zeros() as u8));

    let gpu_hotspot = pri_max
        .filter(|&c| Some(c) != gpu_edge)
        .or_else(|| find_therm_ch_by_type(buf, mask, THERM_CH_TYPE_GPU_MAX, gpu_edge, None));

    let vram_junc = pri_mem
        .filter(|&c| Some(c) != gpu_edge && Some(c) != gpu_hotspot)
        .or_else(|| find_therm_ch_by_type(buf, mask, THERM_CH_TYPE_MEMORY, gpu_edge, gpu_hotspot));

    ThermalChannelMap {
        gpu_edge,
        gpu_hotspot,
        vram_junc,
    }
}

/// Extracts the primary GPU thermal channel index from a `0x2080_853a` reply.
pub fn parse_thermal_channel_info(buf: &[u8]) -> Option<u8> {
    parse_thermal_channels(buf).gpu_edge
}

/// Encodes a `0x2080_853b` (`THERMAL_CHANNEL_GET_STATUS`) request for `channel_mask`.
pub fn encode_thermal_channel_status_mask_req(buf: &mut [u8], channel_mask: u32) -> bool {
    if buf.len() < LEN_THERMAL_CHANNEL_GET_STATUS || channel_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 1);
    wr32(buf, 0x04, channel_mask);
    true
}

/// Encodes a `0x2080_853b` (`THERMAL_CHANNEL_GET_STATUS`) request for channel `ch`.
pub fn encode_thermal_channel_status_req(buf: &mut [u8], ch: u8) -> bool {
    if ch >= 32 {
        return false;
    }
    encode_thermal_channel_status_mask_req(buf, 1u32 << ch)
}

/// Decodes GPU temperature in millidegrees Celsius from a `0x2080_853b` reply.
pub fn decode_thermal_channel_status(buf: &[u8], ch: Option<u8>) -> Option<i32> {
    if buf.len() < 0x28 + 0x38 {
        return None;
    }
    let mask = rd32(buf, 0x04)?;
    let idx = match ch {
        Some(c) => {
            if c < 32 && (mask == 0 || (mask & (1u32 << c)) != 0) {
                c as usize
            } else {
                return None;
            }
        }
        None if mask != 0 => mask.trailing_zeros() as usize,
        None => return None,
    };
    let base = 0x28 + idx * 0x38;
    let raw = rd32(buf, base + 4)? as i32;
    valid_temp_mc(raw)
}

/// Decodes GPU edge, hotspot, and VRAM junction temperatures from a single `0x2080_853b` reply
/// into `out`, setting the corresponding `VALID_TEMP*` bits.
pub fn decode_thermal_channels_status(
    buf: &[u8],
    map: ThermalChannelMap,
    out: &mut HwmonSample,
) -> bool {
    let mut hit = false;
    if let Some(ch) = map.gpu_edge {
        if let Some(mc) = decode_thermal_channel_status(buf, Some(ch)) {
            out.temp_mc = mc;
            out.valid_mask |= VALID_TEMP;
            hit = true;
        }
    }
    if let Some(ch) = map.gpu_hotspot {
        if let Some(mc) = decode_thermal_channel_status(buf, Some(ch)) {
            out.temp_hotspot_mc = mc;
            out.valid_mask |= VALID_TEMP_HOTSPOT;
            hit = true;
        }
    }
    if let Some(ch) = map.vram_junc {
        if let Some(mc) = decode_thermal_channel_status(buf, Some(ch)) {
            out.temp_mem_mc = mc;
            out.valid_mask |= VALID_TEMP_MEM;
            hit = true;
        }
    }
    hit
}

/// Encodes a `0x2080_8546` (`THERMAL_EVENT_TEMP`) request for `event_id`.
pub fn encode_thermal_event_temp_req(buf: &mut [u8], event_id: u8) -> bool {
    if buf.len() < LEN_THERMAL_EVENT_TEMP {
        return false;
    }
    buf[0] = event_id;
    true
}

/// Decodes a thermal limit (m°C) from a `0x2080_8546` reply.
pub fn decode_thermal_event_temp(buf: &[u8]) -> Option<i32> {
    if buf.len() < 8 {
        return None;
    }
    let raw = rd32(buf, 0x04)? as i32;
    let mc = fxp24_8_to_millic_i64(raw);
    if (30_000..=150_000).contains(&mc) {
        Some(mc as i32)
    } else {
        None
    }
}

/// Folds a `0x2080_8546` reply into the running minimum valid slowdown threshold (matching
/// `libnvidia-ml.so.620.85.02` `0xc1790`, which scans [`THERMAL_SLOWDOWN_EVENTS`] and keeps the
/// lowest valid temperature).
pub fn fold_thermal_event_min(current: Option<i32>, buf: &[u8]) -> Option<i32> {
    match (current, decode_thermal_event_temp(buf)) {
        (Some(cur), Some(mc)) => Some(cur.min(mc)),
        (None, Some(mc)) => Some(mc),
        (cur, None) => cur,
    }
}

/// Extracts `(objMask, gpuPolicyIdx)` from a `0x2080_852a` reply (`libnvidia-ml.so.620.85.02`
/// `0xc1520` / `0xc32c0` / `0xc84c0`): `objMask` at `+0x08`, preferring `policyIdxs[3]` (`+0x13`,
/// GPU max operating temp, e.g. AD106M), then falling back when absent (`0xff`) to
/// `policyIdxs[1]` (`+0x11`, GPU acoustic/target temperature, e.g. desktop AD102 RTX 4090) and
/// `policyIdxs[0]` (`+0x10`, GPS). Never selects `policyIdxs[2]` (`+0x12`, memory).
pub fn parse_thermal_policy_info(buf: &[u8]) -> Option<(u32, u8)> {
    let mask = rd32(buf, 0x08)?;
    if mask == 0 {
        return None;
    }
    for off in [0x13usize, 0x11, 0x10] {
        let idx = *buf.get(off)?;
        if idx != 0xff {
            return (idx < 16 && mask & (1 << idx) != 0).then_some((mask, idx));
        }
    }
    None
}

/// Encodes a `0x2080_852c` request: `objMask` at `+0x08` (libnvidia-ml `0xb70a4` / `0xc880b`).
pub fn encode_thermal_policy_control_req(buf: &mut [u8], mask: u32) -> bool {
    if buf.len() < LEN_THERMAL_POLICY_GET_CONTROL || mask == 0 {
        return false;
    }
    wr32(buf, 0x08, mask);
    true
}

/// Decodes `(slowdown_mc, shutdown_mc)` from a `0x2080_852c` reply (`0x2080_852a` supplied
/// `gpu_policy_idx`). The GPU operating/target temp is the S24.8 value at `0x24 + 88 * idx`; the
/// header holds the two T.Limit offsets (`+0x18` = slowdown T.Limit `0xc2`, `+0x1c` = shutdown
/// T.Limit `0xc1` in `libnvidia-ml.so.620.85.02` `0xc0610`, S24.8 C, `0xff00` = unset) relative
/// to it (`T.Limit = max_op - T`), so the absolute threshold is `max_op - offset`. Taking
/// `(min, max)` preserves order regardless of header offset order.
pub fn decode_thermal_policy_limits(buf: &[u8], gpu_policy_idx: u8) -> Option<(i32, i32)> {
    let max_mc = fxp24_8_to_millic_i64(rd32(buf, 0x24 + 88 * usize::from(gpu_policy_idx))? as i32);
    if !(30_000..=150_000).contains(&max_mc) {
        return None;
    }
    let abs = |off: usize| -> Option<i64> {
        let raw = rd32(buf, off)? as i32;
        (raw != 0xff00).then_some(max_mc - fxp24_8_to_millic_i64(raw))
    };
    let (a, b) = (abs(0x18)?, abs(0x1c)?);
    let (lo, hi) = (a.min(b), a.max(b));
    ((30_000..=150_000).contains(&lo) && hi <= 150_000 && lo != hi)
        .then_some((lo as i32, hi as i32))
}

/// Extracts the power monitor channel mask from a `0x2080_a612` reply.
/// `NV2080_CTRL_PMGR_PWR_MONITOR_GET_INFO_PARAMS`: `channelMask` is at `+0x08`
/// (`super.objMask` after the 8-byte header).
pub fn parse_pwr_monitor_info(buf: &[u8]) -> Option<u32> {
    let mask8 = rd32(buf, 0x08).unwrap_or(0);
    if mask8 != 0 {
        return Some(mask8);
    }
    let mask4 = rd32(buf, 0x04).unwrap_or(0);
    (mask4 != 0).then_some(mask4)
}

/// Encodes a `0x2080_a613` (`PMGR_PWR_MONITOR_GET_STATUS`) request.
pub fn encode_pwr_monitor_status_req(buf: &mut [u8], channel_mask: u32) -> bool {
    if buf.len() < LEN_PMGR_PWR_MONITOR_GET_STATUS || channel_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 0xff);
    wr32(buf, 0x04, channel_mask);
    true
}

/// Decodes total GPU board power in microwatts from a `0x2080_a613` reply.
pub fn decode_pwr_monitor_status(buf: &[u8]) -> Option<u64> {
    valid_power_mw_to_uw(rd32(buf, 0x08)?)
}

/// Selects the `0x2080_a61f` request index the way libnvidia-ml 580.178.04 does
/// (`nvmlDeviceGetPowerManagementLimit`, `0xfee25`): `1` when `policyIdxs[0]` (`+0x28`) is
/// present, else `8` when `policyIdxs[2]` (`+0x2a`) is present, else `3` when
/// `policyIdxMap[3]` (`+0x47`) is present (`0xff` = absent). All are literal semantic indices.
pub fn parse_pwr_policy_info(buf: &[u8]) -> Option<u8> {
    if buf.len() < 0x30 {
        return None;
    }
    if buf[0x28] != 0xff {
        Some(0x01)
    } else if buf[0x2a] != 0xff {
        Some(0x08)
    } else if buf.len() > 0x47 && buf[0x47] != 0xff {
        Some(0x03)
    } else {
        None
    }
}

/// Encodes a `0x2080_a61f` (`PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`) request.
pub fn encode_pwr_policy_limit_req(buf: &mut [u8], policy_idx: u8) -> bool {
    if buf.len() < LEN_PMGR_PWR_POLICY_LIMIT_GET || policy_idx >= 32 {
        return false;
    }
    buf[0] = policy_idx;
    true
}

/// Decodes active GPU power cap in microwatts from a `0x2080_a61f` reply.
pub fn decode_pwr_policy_limit(buf: &[u8]) -> Option<u64> {
    valid_power_cap_mw_to_uw(rd32(buf, 0x04)?)
}

/// Encodes a `0x2080_9004` (`CLK_GET_INFO_V2`) request for GPCCLK and MCLK.
pub fn encode_clk_get_info_v2_req(buf: &mut [u8]) -> bool {
    if buf.len() < LEN_CLK_GET_INFO_V2 {
        return false;
    }
    wr32(buf, 0x00, 0);
    wr32(buf, 0x04, 2);
    wr32(buf, 8 + 4, CLK_DOMAIN_GPCCLK);
    wr32(buf, 8 + 48 + 4, CLK_DOMAIN_MCLK);
    true
}

/// Decodes `(gpc_mhz, mem_mhz)` from a `0x2080_9004` reply (`None` if domain absent/zero).
pub fn decode_clk_get_info_v2(buf: &[u8]) -> (Option<u32>, Option<u32>) {
    let Some(count) = rd32(buf, 0x04) else {
        return (None, None);
    };
    let count = (count as usize).min(32);
    let mut gpc = None;
    let mut mem = None;
    for i in 0..count {
        let base = 8 + i * 48;
        if base + 12 > buf.len() {
            break;
        }
        let dom = rd32(buf, base + 4).unwrap_or(0);
        let khz = rd32(buf, base + 8).unwrap_or(0);
        if khz == 0 {
            continue;
        }
        let mhz = khz / 1000;
        if dom == CLK_DOMAIN_GPCCLK && mhz > 0 {
            gpc = Some(mhz);
        } else if dom == CLK_DOMAIN_MCLK && mhz > 0 {
            mem = Some(mhz);
        }
    }
    (gpc, mem)
}

/// Encodes a `0x2080_a097` (`PERF_GET_UTILIZATION_V2`) request for GR and FB utilization.
pub fn encode_perf_util_v2_req(buf: &mut [u8]) -> bool {
    if buf.len() < LEN_PERF_GET_UTILIZATION_V2 {
        return false;
    }
    wr32(buf, 0x00, 2);
    wr32(buf, 0x04, UTIL_DOMAIN_GR);
    wr32(buf, 0x14, UTIL_DOMAIN_FB);
    true
}

/// Decodes `(gpu_util_pct, mem_util_pct)` from a `0x2080_a097` reply.
///
/// Both `GP100` stock 580.178.04 and `AD106M` GSP-RM 580.178.04 return a populated
/// `samplingPeriodUs` (`+0x488`, e.g. `167_000` / `200_000`) with `bValid` (`+0x48c`) set
/// to `0`, while `nvdriver`'s native handler sets `+0x48c = 1`. Reject only when both
/// trailing words are zero (untouched request buffer).
pub fn decode_perf_util_v2(buf: &[u8]) -> (Option<u32>, Option<u32>) {
    if rd32(buf, 0x488).unwrap_or(0) == 0 && rd32(buf, 0x48c).unwrap_or(0) == 0 {
        return (None, None);
    }
    let Some(n) = rd32(buf, 0x00) else {
        return (None, None);
    };
    let n = (n as usize).min(32);
    let mut gpu = None;
    let mut mem = None;
    for i in 0..n {
        let base = 4 + i * 16;
        if base + 8 > buf.len() {
            break;
        }
        let dom = rd32(buf, base).unwrap_or(0);
        let pct = rd32(buf, base + 4).unwrap_or(0).min(100);
        if dom == UTIL_DOMAIN_GR {
            gpu = Some(pct);
        } else if dom == UTIL_DOMAIN_FB {
            mem = Some(pct);
        }
    }
    (gpu, mem)
}

/// Decodes current P-state index (`0..=15`) from a `0x2080_2068` bitmask reply.
pub fn decode_current_pstate(buf: &[u8]) -> Option<u32> {
    decode_current_pstate_mask(rd32(buf, 0x00)?)
}

fn parse_volt_rails_info_layout(buf: &[u8], min_len: usize, stride: usize) -> Option<(u32, u8)> {
    if buf.len() < min_len {
        return None;
    }
    let mask = rd32(buf, 0x04)?;
    if mask == 0 {
        return None;
    }
    for idx in 0..32usize {
        if (mask & (1u32 << idx)) != 0
            && buf.get(0x3f + idx * stride).copied() == Some(VOLT_RAIL_DOMAIN_LOGIC)
        {
            return Some((mask, idx as u8));
        }
    }
    Some((mask, mask.trailing_zeros() as u8))
}

/// Extracts `(rail_mask, primary_rail_idx)` from a 580 `0x2080_b201` (`VOLT_RAILS_GET_INFO`, 2188 B) reply.
///
/// Prefers the first rail whose `voltDomain` (`+0x3f + idx * 0x44`) equals
/// [`VOLT_RAIL_DOMAIN_LOGIC`], falling back to the lowest set bit in `railMask` (`+0x04`).
pub fn parse_volt_rails_info(buf: &[u8]) -> Option<(u32, u8)> {
    parse_volt_rails_info_layout(buf, LEN_VOLT_RAILS_GET_INFO, VOLT_RAIL_INFO_STRIDE_580)
}

/// Extracts `(rail_mask, primary_rail_idx)` from a 615/620 `0x2080_b201` (`VOLT_RAILS_GET_INFO`, 2444 B) reply
/// (`voltDomain` at `+0x3f + idx * 0x4c`, verified in `libnvidia-ml.so.620.85.02` `0xb4b1a..0xb4b48`).
pub fn parse_volt_rails_info_gmc(buf: &[u8]) -> Option<(u32, u8)> {
    parse_volt_rails_info_layout(buf, LEN_VOLT_RAILS_GET_INFO_GMC, VOLT_RAIL_INFO_STRIDE_GMC)
}

/// Encodes a 580 `0x2080_b202` (`VOLT_RAILS_GET_STATUS`, 3232 B) request for `rail_mask`.
pub fn encode_volt_rails_status_req(buf: &mut [u8], rail_mask: u32) -> bool {
    if buf.len() < LEN_VOLT_RAILS_GET_STATUS || rail_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 0xff);
    wr32(buf, 0x04, rail_mask);
    true
}

/// Encodes a 615/620 `0x2080_b202` (`VOLT_RAILS_GET_STATUS`, 3360 B) request for `rail_mask`
/// (`+0x00 = 0`, `+0x04 = rail_mask`, matching `libnvidia-ml.so.620.85.02` `0xb494f..0xb4962`).
pub fn encode_volt_rails_status_req_gmc(buf: &mut [u8], rail_mask: u32) -> bool {
    if buf.len() < LEN_VOLT_RAILS_GET_STATUS_GMC || rail_mask == 0 {
        return false;
    }
    wr32(buf, 0x00, 0);
    wr32(buf, 0x04, rail_mask);
    true
}

fn decode_volt_rails_status_mv_layout(
    buf: &[u8],
    min_len: usize,
    stride: usize,
    rail_idx: Option<u8>,
) -> Option<u32> {
    if buf.len() < min_len {
        return None;
    }
    let mask = rd32(buf, 0x04).unwrap_or(0);
    let idx = match rail_idx {
        Some(c) => {
            if c < 32 && (mask == 0 || (mask & (1u32 << c)) != 0) {
                c as usize
            } else {
                return None;
            }
        }
        None if mask != 0 => mask.trailing_zeros() as usize,
        None => return None,
    };
    let uv = rd32(buf, 0x24 + idx * stride)?;
    if (100_000..=2_500_000).contains(&uv) {
        Some(uv / 1000)
    } else {
        None
    }
}

/// Decodes GPU core voltage in millivolts from a 580 `0x2080_b202` reply (3232 B, stride `0x64`).
pub fn decode_volt_rails_status_mv(buf: &[u8], rail_idx: Option<u8>) -> Option<u32> {
    decode_volt_rails_status_mv_layout(
        buf,
        LEN_VOLT_RAILS_GET_STATUS,
        VOLT_RAIL_STATUS_STRIDE_580,
        rail_idx,
    )
}

/// Decodes GPU core voltage in millivolts from a 615/620 `0x2080_b202` reply (3360 B, stride `0x68`,
/// verified in `libnvidia-ml.so.620.85.02` `0xb4b4a..0xb4b55`).
pub fn decode_volt_rails_status_mv_gmc(buf: &[u8], rail_idx: Option<u8>) -> Option<u32> {
    decode_volt_rails_status_mv_layout(
        buf,
        LEN_VOLT_RAILS_GET_STATUS_GMC,
        VOLT_RAIL_STATUS_STRIDE_GMC,
        rail_idx,
    )
}

/// Decodes one `RUSD_CLK_PUBLIC_DOMAIN_INFO` (`{ targetClkMHz, actualClkKHz }`) entry into MHz.
/// Prefers `actualClkKHz / 1000` (matching `libnvidia-ml.so.620.85.02` `0xf8210..0xf8224`, which
/// treats `u32::MAX` as unavailable), falling back to `targetClkMHz` when `actualClkKHz` is absent.
#[inline]
fn decode_rusd_clk_mhz(target_mhz: u32, actual_khz: u32) -> Option<u32> {
    if actual_khz != 0 && actual_khz != u32::MAX {
        let mhz = actual_khz / 1000;
        if mhz > 0 {
            return Some(mhz.min(i32::MAX as u32));
        }
    }
    if target_mhz != 0 && target_mhz != u32::MAX {
        return Some(target_mhz.min(i32::MAX as u32));
    }
    None
}

/// Number of live hwmon channels matching `NV_RS_HWMON_LIVE_COUNT` in `hwmon_adapter.c`:
/// `[TEMP, TEMP_HOTSPOT, TEMP_MEM, POWER, VOLT, GPC_CLK, MEM_CLK, GPU_UTIL, MEM_UTIL, PSTATE,
/// PIN_TELEMETRY]`.
pub const RUSD_LIVE_STAMP_COUNT: usize = 11;

/// Power source block tags returned by [`decode_rusd_620_hwmon_sample_with_stamps`] so the
/// hwmon adapter resets its observation baseline if power falls back between RUSD blocks.
pub const RUSD_POWER_SRC_NONE: u8 = 0;
pub const RUSD_POWER_SRC_AVG: u8 = 1;
pub const RUSD_POWER_SRC_INST: u8 = 2;
pub const RUSD_POWER_SRC_POLICY: u8 = 3;

/// Lock-free decoder for 615/620/621 `NV00DE_SHARED_DATA` (`3184` B) into an [`HwmonSample`]
/// plus per-channel producer `lastModifiedTimestamp` values (`[TEMP, 0 /*HOTSPOT*/, 0 /*MEM*/,
/// POWER, 0 /*VOLT*/, GPC_CLK, MEM_CLK, GPU_UTIL, MEM_UTIL, PSTATE, 0 /*PIN_TELEMETRY*/]`), the
/// selected power source block tag, and the `powerLimitGpu` producer timestamp so callers renew
/// freshness and reclaim `power1_cap` ownership only when the GSP-RM producer block published a
/// newer snapshot.
#[inline(never)]
pub fn decode_rusd_620_hwmon_sample_with_stamps(
    load: impl Fn(usize) -> u64,
) -> (HwmonSample, [u64; RUSD_LIVE_STAMP_COUNT], u8, u64) {
    use crate::rmapi::rusd;
    let mut s = HwmonSample::default();
    let mut stamps = [0u64; RUSD_LIVE_STAMP_COUNT];
    let mut power_src = RUSD_POWER_SRC_NONE;
    let mut power_cap_ts = 0u64;

    // temperatures[RUSD_TEMPERATURE_TYPE_GPU]: +8 = NvTemp (S24.8 C) -> millidegrees C.
    if let Some((ts, [w0])) = rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_TEMP_GPU) {
        if let Some(mc) = valid_temp_mc(w0 as u32 as i32) {
            s.temp_mc = mc;
            s.valid_mask |= VALID_TEMP;
            stamps[0] = ts;
        }
    }

    // Power draw (mW -> uW): avgPowerUsage -> instPowerUsage -> powerPolicyStatus (matching
    // libnvidia-ml.so.620.85.02 0xf7970 priority and 0xfffeffff sentinel rejection).
    let power_entry = rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_AVG_POWER_USAGE)
        .and_then(|(ts, [w0])| {
            valid_power_mw_to_uw(w0 as u32).map(|uw| (RUSD_POWER_SRC_AVG, ts, uw))
        })
        .or_else(|| {
            rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_INST_POWER_USAGE).and_then(
                |(ts, [w0])| {
                    valid_power_mw_to_uw(w0 as u32).map(|uw| (RUSD_POWER_SRC_INST, ts, uw))
                },
            )
        })
        .or_else(|| {
            rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_POWER_POLICY_STATUS).and_then(
                |(ts, [w0])| {
                    valid_power_mw_to_uw(w0 as u32).map(|uw| (RUSD_POWER_SRC_POLICY, ts, uw))
                },
            )
        });
    if let Some((src, ts, uw)) = power_entry {
        s.power_uw = uw;
        s.valid_mask |= VALID_POWER;
        stamps[3] = ts;
        power_src = src;
    }

    // powerLimitGpu: +8 = requestedmW, +12 = enforcedmW. Prefer enforced active TGP limit.
    if let Some((ts, [w0])) = rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_POWER_LIMIT_GPU) {
        let req_mw = w0 as u32;
        let enf_mw = (w0 >> 32) as u32;
        if let Some(uw) =
            valid_power_cap_mw_to_uw(enf_mw).or_else(|| valid_power_cap_mw_to_uw(req_mw))
        {
            s.power_cap_uw = uw;
            s.valid_mask |= VALID_POWER_CAP;
            power_cap_ts = ts;
        }
    }

    // clkPublicDomainInfos: info[0] = GRAPHICS (GPCCLK), info[1] = MEMORY (MCLK).
    if let Some((ts, [w_gpc, w_mem])) =
        rusd::read_block_words_ts::<2>(&load, rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS)
    {
        if let Some(mhz) = decode_rusd_clk_mhz(w_gpc as u32, (w_gpc >> 32) as u32) {
            s.gpc_mhz = mhz;
            s.valid_mask |= VALID_GPC_CLK;
            stamps[5] = ts;
        }
        if let Some(mhz) = decode_rusd_clk_mhz(w_mem as u32, (w_mem >> 32) as u32) {
            s.mem_mhz = mhz;
            s.valid_mask |= VALID_MEM_CLK;
            stamps[6] = ts;
        }
    }

    // perfDevUtil: +8 = gpuPercentBusy, +12 = memoryPercentBusy (0..=100; 0 is valid).
    if let Some((ts, [w0])) = rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_PERF_DEV_UTIL) {
        let gpu_pct = w0 as u32;
        let mem_pct = (w0 >> 32) as u32;
        if gpu_pct <= 100 {
            s.gpu_util_pct = gpu_pct;
            s.valid_mask |= VALID_GPU_UTIL;
            stamps[7] = ts;
        }
        if mem_pct <= 100 {
            s.mem_util_pct = mem_pct;
            s.valid_mask |= VALID_MEM_UTIL;
            stamps[8] = ts;
        }
    }

    // perfCurrentPstate: +8 = NV2080_CTRL_PERF_PSTATES_P* bitmask (1 << n).
    if let Some((ts, [w0])) =
        rusd::read_block_words_ts::<1>(&load, rusd::OFF_620_PERF_CURRENT_PSTATE)
    {
        if let Some(ps) = decode_current_pstate_mask(w0 as u32) {
            s.pstate = ps;
            s.valid_mask |= VALID_PSTATE;
            stamps[9] = ts;
        }
    }

    (s, stamps, power_src, power_cap_ts)
}

/// Lock-free decoder for 615/620/621 `NV00DE_SHARED_DATA` (`3184` B) into an [`HwmonSample`].
///
/// Each telemetry block is read independently under its `lastModifiedTimestamp` seqlock
/// ([`crate::rmapi::rusd::read_block_words_ts`]), so concurrent GSP-RM DMA writes never produce
/// torn readings. Uninitialized (`TIMESTAMP_INVALID`), in-progress, or out-of-range blocks
/// keep their `valid_mask` bits cleared so `/sys/class/hwmon` returns `-ENODATA`.
///
/// Covers all 8 RUSD-resident channels: `temp1_input`, `power1_average`, `power1_cap`,
/// `gpc_clock_mhz`, `mem_clock_mhz`, `gpu_util_pct`, `mem_util_pct`, and `pstate`.
#[inline]
pub fn decode_rusd_620_hwmon_sample(load: impl Fn(usize) -> u64) -> HwmonSample {
    decode_rusd_620_hwmon_sample_with_stamps(load).0
}

/// Zero-extra-RPC reply sniffer for verified 615/620 GMC pass-through `RM_CONTROL` replies
/// (voltage status, power cap, and fallback thermal slowdown/shutdown limits when not yet
/// established by authoritative multi-event/policy discovery).
#[inline(never)]
pub fn mirror_gmc_control_reply(
    cmd: u32,
    params: &[u8],
    primary_volt_rail: Option<u8>,
    allow_temp_max_fallback: bool,
    allow_temp_crit_event: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    match cmd {
        CMD_VOLT_RAILS_GET_STATUS => {
            if primary_volt_rail.is_some()
                && let Some(mv) = decode_volt_rails_status_mv_gmc(params, primary_volt_rail)
            {
                out.volt_mv = mv;
                out.valid_mask |= VALID_VOLT;
                return true;
            }
        }
        CMD_PMGR_PWR_POLICY_LIMIT_GET => {
            if let Some(uw) = decode_pwr_policy_limit(params) {
                out.power_cap_uw = uw;
                out.valid_mask |= VALID_POWER_CAP;
                return true;
            }
        }
        CMD_THERMAL_EVENT_TEMP => {
            if let Some(mc) = decode_thermal_event_temp(params) {
                match params.first().copied() {
                    Some(THERMAL_EVENT_SLOWDOWN) if allow_temp_max_fallback => {
                        out.temp_max_mc = mc;
                        out.valid_mask |= VALID_TEMP_MAX;
                        return true;
                    }
                    Some(ev) if allow_temp_crit_event == Some(ev) => {
                        out.temp_crit_mc = mc;
                        out.valid_mask |= VALID_TEMP_CRIT;
                        return true;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    false
}

/// Zero-extra-RPC reply sniffer: extracts any hwmon telemetry from a successful GSP-RM
/// `RM_CONTROL` reply already issued by an NVML/CUDA client.
///
/// For `CMD_THERMAL_CHANNEL_GET_STATUS` (`0x2080_853b`), only mirrors temperature when
/// `primary_therm_ch` is known (`Some(ch)`) and present in the reply's channel mask so
/// non-GPU thermal channels (e.g. VRAM/memory channel 28) never overwrite `temp1_input`.
#[inline(never)]
pub fn mirror_control_reply(
    cmd: u32,
    params: &[u8],
    primary_therm_ch: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    mirror_control_reply_with_volt(cmd, params, primary_therm_ch, None, out)
}

/// Variant of [`mirror_control_reply`] that also mirrors `0x2080_b202` (`VOLT_RAILS_GET_STATUS`)
/// using the discovered primary logic voltage rail index.
#[inline(never)]
pub fn mirror_control_reply_with_volt(
    cmd: u32,
    params: &[u8],
    primary_therm_ch: Option<u8>,
    primary_volt_rail: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    mirror_control_reply_with_channels(
        cmd,
        params,
        ThermalChannelMap {
            gpu_edge: primary_therm_ch,
            gpu_hotspot: None,
            vram_junc: None,
        },
        primary_volt_rail,
        out,
    )
}

/// Full zero-extra-RPC reply sniffer mirroring GPU edge, hotspot, and VRAM junction temperatures
/// alongside power, clocks, utilization, P-state, and core logic voltage.
#[inline(never)]
pub fn mirror_control_reply_with_channels(
    cmd: u32,
    params: &[u8],
    therm_map: ThermalChannelMap,
    primary_volt_rail: Option<u8>,
    out: &mut HwmonSample,
) -> bool {
    mirror_control_reply_with_rails(cmd, params, therm_map, primary_volt_rail, None, out)
}

/// Full zero-extra-RPC reply sniffer that additionally mirrors PMGR multi-rail current/voltage
/// tuples from `0x2080_a613` replies when `pwr_rails` is provided.
#[inline(never)]
pub fn mirror_control_reply_with_rails(
    cmd: u32,
    params: &[u8],
    therm_map: ThermalChannelMap,
    primary_volt_rail: Option<u8>,
    pwr_rails: Option<&super::hwmon_12vhpwr::PwrRailChannelMap>,
    out: &mut HwmonSample,
) -> bool {
    match cmd {
        CMD_THERMAL_CHANNEL_GET_STATUS => {
            if decode_thermal_channels_status(params, therm_map, out) {
                return true;
            }
        }
        CMD_PMGR_PWR_MONITOR_GET_STATUS => {
            let mut hit = false;
            if let Some(uw) = decode_pwr_monitor_status(params) {
                out.power_uw = uw;
                out.valid_mask |= VALID_POWER;
                hit = true;
            }
            if let Some(map) = pwr_rails {
                let snap = super::hwmon_12vhpwr::decode_pwr_monitor_rail_status(params, map);
                if out.apply_pin_telemetry(&snap) {
                    hit = true;
                }
            }
            return hit;
        }
        CMD_PMGR_PWR_POLICY_LIMIT_GET => {
            if let Some(uw) = decode_pwr_policy_limit(params) {
                out.power_cap_uw = uw;
                out.valid_mask |= VALID_POWER_CAP;
                return true;
            }
        }
        CMD_CLK_GET_INFO_V2 => {
            let (gpc, mem) = decode_clk_get_info_v2(params);
            let mut hit = false;
            if let Some(m) = gpc {
                out.gpc_mhz = m;
                out.valid_mask |= VALID_GPC_CLK;
                hit = true;
            }
            if let Some(m) = mem {
                out.mem_mhz = m;
                out.valid_mask |= VALID_MEM_CLK;
                hit = true;
            }
            return hit;
        }
        CMD_PERF_GET_UTILIZATION_V2 => {
            let (gpu, mem) = decode_perf_util_v2(params);
            let mut hit = false;
            if let Some(p) = gpu {
                out.gpu_util_pct = p;
                out.valid_mask |= VALID_GPU_UTIL;
                hit = true;
            }
            if let Some(p) = mem {
                out.mem_util_pct = p;
                out.valid_mask |= VALID_MEM_UTIL;
                hit = true;
            }
            return hit;
        }
        CMD_PERF_GET_CURRENT_PSTATE => {
            if let Some(ps) = decode_current_pstate(params) {
                out.pstate = ps;
                out.valid_mask |= VALID_PSTATE;
                return true;
            }
        }
        CMD_VOLT_RAILS_GET_STATUS => {
            if let Some(mv) = decode_volt_rails_status_mv(params, primary_volt_rail) {
                out.volt_mv = mv;
                out.valid_mask |= VALID_VOLT;
                return true;
            }
        }
        _ => {}
    }
    false
}

/// Discovery state for one static hwmon sensor metadata query (all-zero = `PROBE_PENDING`).
pub const PROBE_PENDING: u8 = 0;
pub const PROBE_READY: u8 = 1;
pub const PROBE_UNSUPPORTED: u8 = 2;

const MAX_PROBE_BACKOFF: u8 = 32;

/// Returns `true` for RM status codes indicating a control command or sub-object is permanently
/// unsupported on this GPU/VBIOS (as opposed to a transient RPC/transport/OOM/busy failure).
/// Values verified against NVIDIA 580.178.04 `common/inc/nvstatuscodes.h`.
pub const fn is_permanent_unsupported_rm_status(status: u32) -> bool {
    matches!(
        status,
        0x24 // NV_ERR_INVALID_COMMAND
        | 0x54 // NV_ERR_NOT_COMPATIBLE
        | 0x56 // NV_ERR_NOT_SUPPORTED
        | 0x57 // NV_ERR_OBJECT_NOT_FOUND
    )
}

/// Per-GPU static hwmon discovery state machine (valid all-zero).
///
/// Tracks each static query (`thermal_ch`, `temp_max`, `temp_crit`, `pwr_mon`, `pwr_policy`)
/// independently so a transient failure on one RPC never discards already-discovered sensors
/// or permanently disables discovery. Permanent unsupported responses are cached separately
/// and never retried; remaining transient failures retry with exponential backoff (1, 2, 4,
/// 8, 16, 32 polls).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HwmonDiscovery {
    pub therm_ch_state: u8,
    pub temp_max_state: u8,
    pub temp_crit_state: u8,
    /// `0x2080_852a`/`0x2080_852c` fallback for chips whose `0x2080_8546` is unsupported.
    pub therm_pol_state: u8,
    pub pwr_mon_state: u8,
    pub pwr_pol_info_state: u8,
    pub pwr_pol_limit_state: u8,
    pub volt_rail_state: u8,
    pub backoff: u8,
    pub skip_remaining: u8,
}

impl HwmonDiscovery {
    pub const fn has_pending(&self) -> bool {
        self.therm_ch_state == PROBE_PENDING
            || self.temp_max_state == PROBE_PENDING
            || self.temp_crit_state == PROBE_PENDING
            || self.therm_pol_state == PROBE_PENDING
            || self.pwr_mon_state == PROBE_PENDING
            || self.pwr_pol_info_state == PROBE_PENDING
            || self.pwr_pol_limit_state == PROBE_PENDING
            || self.volt_rail_state == PROBE_PENDING
    }

    /// Returns `true` if a poll cycle should attempt still-pending static discovery queries now.
    pub fn should_probe(&mut self) -> bool {
        if !self.has_pending() {
            return false;
        }
        if self.skip_remaining > 0 {
            self.skip_remaining -= 1;
            return false;
        }
        true
    }

    /// Updates retry backoff after a discovery pass.
    pub fn finish_probe(&mut self, made_progress: bool) {
        if !self.has_pending() {
            self.backoff = 0;
            self.skip_remaining = 0;
            return;
        }
        if made_progress {
            self.backoff = 1;
            self.skip_remaining = 0;
        } else {
            let next = if self.backoff == 0 {
                1
            } else {
                self.backoff.saturating_mul(2).min(MAX_PROBE_BACKOFF)
            };
            self.backoff = next;
            self.skip_remaining = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec;

    #[test]
    fn thermal_info_status_and_event_limits_roundtrip() {
        let mut info = vec![0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        info[0x24] = 2; // priChIdx[0] = 2
        assert_eq!(parse_thermal_channel_info(&info), Some(2));
        info[0x24] = 0xff;
        info[0x25] = 0xff;
        wr32(&mut info, 0x04, 0x10); // bit 4 fallback
        assert_eq!(parse_thermal_channel_info(&info), Some(4));

        let mut st = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut st, 2));
        assert_eq!(rd32(&st, 0x04), Some(1 << 2));
        // 42.5 C = (42 << 8) + 128 = 0x2a80 -> 42500 mC
        wr32(&mut st, 0x28 + 2 * 0x38 + 4, 0x2a80);
        assert_eq!(decode_thermal_channel_status(&st, Some(2)), Some(42_500));
        assert_eq!(decode_thermal_channel_status(&st, None), Some(42_500));

        let mut ev = [0u8; LEN_THERMAL_EVENT_TEMP];
        assert!(encode_thermal_event_temp_req(
            &mut ev,
            THERMAL_EVENT_SLOWDOWN
        ));
        assert_eq!(ev[0], 0x0d);
        wr32(&mut ev, 0x04, 87 << 8);
        assert_eq!(decode_thermal_event_temp(&ev), Some(87_000));
    }

    #[test]
    fn thermal_policy_limits_ad106m() {
        let mut info = vec![0u8; LEN_THERMAL_POLICY_GET_INFO];
        wr32(&mut info, 0x08, 0x3);
        info[0x13] = 1;
        assert_eq!(parse_thermal_policy_info(&info), Some((3, 1)));
        info[0x13] = 5; // not in objMask
        assert_eq!(parse_thermal_policy_info(&info), None);

        let mut req = vec![0u8; LEN_THERMAL_POLICY_GET_CONTROL];
        assert!(encode_thermal_policy_control_req(&mut req, 3));
        assert_eq!(rd32(&req, 8), Some(3));

        // AD106M: max op 87 C, T.Limit offsets -2 (slowdown) and -12 (shutdown).
        let mut rsp = vec![0u8; LEN_THERMAL_POLICY_GET_CONTROL];
        wr32(&mut rsp, 0x24 + 88, 87 << 8);
        wr32(&mut rsp, 0x18, (-12i32 * 256) as u32);
        wr32(&mut rsp, 0x1c, (-2i32 * 256) as u32);
        assert_eq!(
            decode_thermal_policy_limits(&rsp, 1),
            Some((89_000, 99_000))
        );
        wr32(&mut rsp, 0x1c, 0xff00); // unset offset
        assert_eq!(decode_thermal_policy_limits(&rsp, 1), None);
        assert_eq!(decode_thermal_policy_limits(&rsp, 0), None); // max op 0
    }

    #[test]
    fn thermal_slowdown_event_scan_selects_lowest_valid() {
        assert_eq!(
            THERMAL_SLOWDOWN_EVENTS,
            [0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14]
        );
        let mut ev = [0u8; LEN_THERMAL_EVENT_TEMP];
        assert!(encode_thermal_event_temp_req(&mut ev, 0x0a));
        // Out-of-range / 0 reply does not poison the accumulator.
        assert_eq!(fold_thermal_event_min(None, &ev), None);
        wr32(&mut ev, 0x04, 92 << 8);
        let min = fold_thermal_event_min(None, &ev);
        assert_eq!(min, Some(92_000));
        // Lower supported slowdown event wins (NVML 620.85.02 0xc1790 min selection).
        wr32(&mut ev, 0x04, 86 << 8);
        let min = fold_thermal_event_min(min, &ev);
        assert_eq!(min, Some(86_000));
        // Higher event or invalid reply keeps the minimum.
        wr32(&mut ev, 0x04, 105 << 8);
        assert_eq!(fold_thermal_event_min(min, &ev), Some(86_000));
        wr32(&mut ev, 0x04, 0);
        assert_eq!(fold_thermal_event_min(min, &ev), Some(86_000));
    }

    #[test]
    fn thermal_policy_limits_ad102_desktop_620() {
        // Desktop AD102 (RTX 4090, 620.85.02): GPU_MAX (+0x13) is 0xff absent; GPU Target /
        // Acoustic policy (+0x11) holds 84 C, with slowdown T.Limit -2 C (+0x18) -> 86 C and
        // shutdown T.Limit -7 C (+0x1c) -> 91 C.
        let mut info = vec![0u8; LEN_THERMAL_POLICY_GET_INFO];
        wr32(&mut info, 0x08, 0x1);
        info[0x10] = 0xff; // gpsIdx absent
        info[0x11] = 0; // acousticIdx (GPU target temp) = policy 0
        info[0x12] = 0xff; // memMaxIdx absent
        info[0x13] = 0xff; // gpuMaxIdx absent on desktop GeForce
        assert_eq!(parse_thermal_policy_info(&info), Some((1, 0)));

        // Memory-only policy (+0x12) must never be selected as GPU policy.
        info[0x11] = 0xff;
        info[0x12] = 0;
        assert_eq!(parse_thermal_policy_info(&info), None);

        // GPS fallback (+0x10) works when both +0x13 and +0x11 are 0xff.
        info[0x10] = 0;
        assert_eq!(parse_thermal_policy_info(&info), Some((1, 0)));

        // Priority: +0x13 beats +0x11 beats +0x10.
        wr32(&mut info, 0x08, 0x7);
        info[0x10] = 0;
        info[0x11] = 1;
        info[0x13] = 2;
        assert_eq!(parse_thermal_policy_info(&info), Some((7, 2)));
        info[0x13] = 0xff;
        assert_eq!(parse_thermal_policy_info(&info), Some((7, 1)));

        // Decode RTX 4090 T.Limit offsets relative to 84 C target: -2 C -> 86 C, -7 C -> 91 C.
        let mut rsp = vec![0u8; LEN_THERMAL_POLICY_GET_CONTROL];
        wr32(&mut rsp, 0x24, 84 << 8);
        wr32(&mut rsp, 0x18, (-2i32 * 256) as u32);
        wr32(&mut rsp, 0x1c, (-7i32 * 256) as u32);
        assert_eq!(
            decode_thermal_policy_limits(&rsp, 0),
            Some((86_000, 91_000))
        );
    }

    /// `power1_cap` stays read-only: hwmon only sees the a61f arbitrated output,
    /// so the decoder's plausibility window is the whole contract for the value.
    #[test]
    fn pwr_policy_limit_decode_bounds() {
        let mut cap = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_GET];
        assert!(!encode_pwr_policy_limit_req(&mut cap, 32));
        assert!(!encode_pwr_policy_limit_req(&mut cap[..7], 1));
        for (mw, uw) in [
            (999, None),
            (1_000, Some(1_000_000)),
            (60_000, Some(60_000_000)),
            (2_000_000, Some(2_000_000_000)),
            (2_000_001, None),
        ] {
            wr32(&mut cap, 0x04, mw);
            assert_eq!(decode_pwr_policy_limit(&cap), uw, "{mw} mW");
        }
        assert_eq!(decode_pwr_policy_limit(&cap[..7]), None);
    }

    #[test]
    fn power_clocks_util_pstate_and_mirror_reply() {
        let mut mon_info = vec![0u8; 0x20];
        wr32(&mut mon_info, 0x08, 0x83);
        assert_eq!(parse_pwr_monitor_info(&mon_info), Some(0x83));

        let mut pol_info = vec![0xffu8; 0x58];
        assert_eq!(parse_pwr_policy_info(&pol_info), None);
        pol_info[0x47] = 2; // policyIdxMap[3] present -> semantic fallback 3
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(3));
        pol_info[0x2a] = 4; // policyIdxs[2] present -> stock sends literal 8
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(8));
        pol_info[0x28] = 7; // policyIdxs[0] present -> stock sends literal 1
        assert_eq!(parse_pwr_policy_info(&pol_info), Some(1));

        let mut pwr = vec![0u8; LEN_PMGR_PWR_MONITOR_GET_STATUS];
        assert!(encode_pwr_monitor_status_req(&mut pwr, 0x83));
        wr32(&mut pwr, 0x08, 45_250); // 45.25 W
        let mut sample = HwmonSample::default();
        assert!(mirror_control_reply(
            CMD_PMGR_PWR_MONITOR_GET_STATUS,
            &pwr,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.valid_mask & VALID_POWER, VALID_POWER);
        assert_eq!(sample.power_uw, 45_250_000);

        // Thermal channel mirroring must accept only the discovered primary GPU channel (2)
        // and ignore other channels such as memory channel 28 or an undiscovered channel.
        let mut mem_th = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut mem_th, 28));
        wr32(&mut mem_th, 0x28 + 28 * 0x38 + 4, 88 << 8); // 88 C memory temp
        assert!(!mirror_control_reply(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &mem_th,
            Some(2),
            &mut sample
        ));
        assert!(!mirror_control_reply(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &mem_th,
            None,
            &mut sample
        ));
        assert_eq!(sample.valid_mask & VALID_TEMP, 0);
        let mut gpu_th = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut gpu_th, 2));
        wr32(&mut gpu_th, 0x28 + 2 * 0x38 + 4, 54 << 8); // 54 C GPU temp
        assert!(mirror_control_reply(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &gpu_th,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.valid_mask & VALID_TEMP, VALID_TEMP);
        assert_eq!(sample.temp_mc, 54_000);

        let mut cap = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_GET];
        assert!(encode_pwr_policy_limit_req(&mut cap, 0x12));
        wr32(&mut cap, 0x04, 60_000); // 60 W laptop TGP
        assert!(mirror_control_reply(
            CMD_PMGR_PWR_POLICY_LIMIT_GET,
            &cap,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.power_cap_uw, 60_000_000);

        let mut clk = vec![0u8; LEN_CLK_GET_INFO_V2];
        assert!(encode_clk_get_info_v2_req(&mut clk));
        wr32(&mut clk, 8 + 8, 1_500_000); // 1500 MHz GPC
        wr32(&mut clk, 8 + 48 + 8, 6_001_000); // 6001 MHz MCLK
        assert!(mirror_control_reply(
            CMD_CLK_GET_INFO_V2,
            &clk,
            Some(2),
            &mut sample
        ));
        assert_eq!((sample.gpc_mhz, sample.mem_mhz), (1500, 6001));

        let mut util = vec![0u8; LEN_PERF_GET_UTILIZATION_V2];
        assert!(encode_perf_util_v2_req(&mut util));
        wr32(&mut util, 0x48c, 1); // validity word non-zero
        wr32(&mut util, 8, 73);
        wr32(&mut util, 24, 41);
        assert!(mirror_control_reply(
            CMD_PERF_GET_UTILIZATION_V2,
            &util,
            Some(2),
            &mut sample
        ));
        assert_eq!((sample.gpu_util_pct, sample.mem_util_pct), (73, 41));

        // Zero validity word at 0x48c must reject echoed selectors even with 0% values.
        let mut util_invalid = vec![0u8; LEN_PERF_GET_UTILIZATION_V2];
        assert!(encode_perf_util_v2_req(&mut util_invalid));
        assert_eq!(decode_perf_util_v2(&util_invalid), (None, None));
        let mut s_invalid = HwmonSample::default();
        assert!(!mirror_control_reply(
            CMD_PERF_GET_UTILIZATION_V2,
            &util_invalid,
            Some(2),
            &mut s_invalid
        ));
        assert_eq!(s_invalid.valid_mask, 0);

        // Non-zero validity word or samplingPeriodUs with 0% utilization must report Some(0).
        wr32(&mut util_invalid, 0x48c, 1);
        assert_eq!(decode_perf_util_v2(&util_invalid), (Some(0), Some(0)));
        wr32(&mut util_invalid, 0x48c, 0);
        wr32(&mut util_invalid, 0x488, 200_000);
        wr32(&mut util_invalid, 8, 27);
        wr32(&mut util_invalid, 24, 11);
        assert_eq!(decode_perf_util_v2(&util_invalid), (Some(27), Some(11)));

        let mut ps = [0u8; LEN_PERF_GET_CURRENT_PSTATE];
        wr32(&mut ps, 0, 1 << 8); // P8
        assert!(mirror_control_reply(
            CMD_PERF_GET_CURRENT_PSTATE,
            &ps,
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.pstate, 8);
        assert_ne!(sample.valid_mask & VALID_PSTATE, 0);
    }

    #[test]
    fn rejects_invalid_or_out_of_range_payloads() {
        let mut sample = HwmonSample::default();
        assert!(!mirror_control_reply(
            CMD_PMGR_PWR_MONITOR_GET_STATUS,
            &[0u8; 4],
            Some(2),
            &mut sample
        ));
        assert!(!mirror_control_reply(
            CMD_PERF_GET_CURRENT_PSTATE,
            &[0u8; 4],
            Some(2),
            &mut sample
        ));
        assert_eq!(sample.valid_mask, 0);
        let mut pwr = vec![0u8; 16];
        wr32(&mut pwr, 0x08, 0xffff_ffff); // bus-lost sentinel
        assert_eq!(decode_pwr_monitor_status(&pwr), None);

        // Raw S24.8 value that would wrap around i32 into a plausible ~32.7 C reading must be rejected.
        let overflow_raw = 1_099_520_000i32 as u32;
        let mut st = vec![0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_req(&mut st, 0));
        wr32(&mut st, 0x28 + 4, overflow_raw);
        assert_eq!(decode_thermal_channel_status(&st, Some(0)), None);
        let mut ev = [0u8; LEN_THERMAL_EVENT_TEMP];
        assert!(encode_thermal_event_temp_req(
            &mut ev,
            THERMAL_EVENT_SLOWDOWN
        ));
        wr32(&mut ev, 0x04, overflow_raw);
        assert_eq!(decode_thermal_event_temp(&ev), None);
    }

    #[test]
    fn clock_decoder_reads_slot_31_when_count_is_32() {
        let mut clk = vec![0u8; LEN_CLK_GET_INFO_V2];
        wr32(&mut clk, 0x04, 32);
        wr32(&mut clk, 8 + 4, CLK_DOMAIN_GPCCLK);
        wr32(&mut clk, 8 + 8, 1_800_000);
        let slot31 = 8 + 31 * 48;
        wr32(&mut clk, slot31 + 4, CLK_DOMAIN_MCLK);
        wr32(&mut clk, slot31 + 8, 7_000_000);
        assert_eq!(decode_clk_get_info_v2(&clk), (Some(1800), Some(7000)));
        // Counts > 32 clamp to 32 without out-of-bounds.
        wr32(&mut clk, 0x04, 99);
        assert_eq!(decode_clk_get_info_v2(&clk), (Some(1800), Some(7000)));
    }

    #[test]
    fn discovery_retries_transient_with_backoff_and_caches_permanent() {
        let mut d = HwmonDiscovery::default();
        assert!(d.has_pending());
        // Poll 1: total transient failure -> backoff becomes 1 (skip next 1 poll).
        assert!(d.should_probe());
        d.finish_probe(false);
        assert_eq!((d.backoff, d.skip_remaining), (1, 1));
        assert!(!d.should_probe()); // skipped
        assert!(d.should_probe()); // retried
                                   // Poll 2: still failing -> backoff doubles to 2.
        d.finish_probe(false);
        assert_eq!((d.backoff, d.skip_remaining), (2, 2));
        assert!(!d.should_probe());
        assert!(!d.should_probe());
        assert!(d.should_probe());
        // Poll 3: partial progress (thermal ready, temp limits unsupported; power still pending).
        d.therm_ch_state = PROBE_READY;
        d.temp_max_state = PROBE_UNSUPPORTED;
        d.temp_crit_state = PROBE_UNSUPPORTED;
        d.therm_pol_state = PROBE_UNSUPPORTED;
        d.finish_probe(true);
        assert_eq!((d.backoff, d.skip_remaining), (1, 0));
        assert!(d.has_pending());
        // Poll 4: remaining power slots resolve -> discovery completes and never runs again.
        assert!(d.should_probe());
        d.pwr_mon_state = PROBE_READY;
        d.pwr_pol_info_state = PROBE_UNSUPPORTED;
        d.pwr_pol_limit_state = PROBE_UNSUPPORTED;
        d.volt_rail_state = PROBE_READY;
        d.finish_probe(true);
        assert!(!d.has_pending());
        assert!(!d.should_probe());
        assert!(is_permanent_unsupported_rm_status(0x24)); // NV_ERR_INVALID_COMMAND
        assert!(is_permanent_unsupported_rm_status(0x54)); // NV_ERR_NOT_COMPATIBLE
        assert!(is_permanent_unsupported_rm_status(0x56)); // NV_ERR_NOT_SUPPORTED
        assert!(is_permanent_unsupported_rm_status(0x57)); // NV_ERR_OBJECT_NOT_FOUND
        assert!(!is_permanent_unsupported_rm_status(0x51)); // NV_ERR_NO_MEMORY (transient)
        assert!(!is_permanent_unsupported_rm_status(0x40)); // NV_ERR_GENERIC (transient)
    }

    #[test]
    fn from_optional_readings_masks_only_available_measurements() {
        // Clock-only poll must never fabricate temp, power, voltage, or utilization.
        let clk_only = HwmonSample::from_optional_readings(
            None,
            None,
            Some(1_800_000),
            Some(7_000_000),
            None,
            None,
        );
        assert_eq!(clk_only.valid_mask, VALID_GPC_CLK | VALID_MEM_CLK);
        assert_eq!(clk_only.gpc_mhz, 1800);
        assert_eq!(clk_only.mem_mhz, 7000);
        assert_eq!(clk_only.temp_mc, 0);
        assert_eq!(clk_only.power_uw, 0);
        assert_eq!(clk_only.volt_mv, 0);
        assert_eq!(
            clk_only.valid_mask & (VALID_TEMP | VALID_POWER | VALID_VOLT),
            0
        );

        // Zero util is valid when present; out-of-range temp/util clamp or reject safely.
        let full = HwmonSample::from_optional_readings(
            Some(62),
            Some(185_000),
            Some(2_100_000),
            None,
            Some(0),
            Some(150),
        );
        assert_eq!(
            full.valid_mask,
            VALID_TEMP | VALID_POWER | VALID_GPC_CLK | VALID_GPU_UTIL | VALID_MEM_UTIL
        );
        assert_eq!(full.temp_mc, 62_000);
        assert_eq!(full.power_uw, 185_000_000);
        assert_eq!(full.gpc_mhz, 2100);
        assert_eq!(full.gpu_util_pct, 0);
        assert_eq!(full.mem_util_pct, 100);
        assert_eq!(full.valid_mask & VALID_VOLT, 0);
    }

    #[test]
    fn volt_rails_info_status_and_mirror_roundtrip() {
        let mut info = vec![0u8; LEN_VOLT_RAILS_GET_INFO];
        wr32(&mut info, 0x00, 0xff);
        wr32(&mut info, 0x04, 0b11);
        info[0x3f + 0x44] = VOLT_RAIL_DOMAIN_LOGIC;
        assert_eq!(parse_volt_rails_info(&info), Some((0b11, 1)));

        let mut st = vec![0u8; LEN_VOLT_RAILS_GET_STATUS];
        assert!(encode_volt_rails_status_req(&mut st, 0b11));
        wr32(&mut st, 0x24 + 0x64, 670_000);
        assert_eq!(decode_volt_rails_status_mv(&st, Some(1)), Some(670));

        let mut sample = HwmonSample::default();
        assert!(mirror_control_reply_with_volt(
            CMD_VOLT_RAILS_GET_STATUS,
            &st,
            Some(0),
            Some(1),
            &mut sample,
        ));
        assert_eq!(sample.volt_mv, 670);
        assert_ne!(sample.valid_mask & VALID_VOLT, 0);

        // Out-of-range / zero voltage is rejected safely.
        wr32(&mut st, 0x24 + 0x64, 0);
        assert_eq!(decode_volt_rails_status_mv(&st, Some(1)), None);
        wr32(&mut st, 0x24 + 0x64, 5_000_000);
        assert_eq!(decode_volt_rails_status_mv(&st, Some(1)), None);
    }

    #[test]
    fn with_volt_uv_and_with_pstate_validate_and_mask_channels() {
        let base = HwmonSample::from_optional_readings(
            Some(54),
            Some(120_000),
            Some(1_835_000),
            Some(4_104_000),
            Some(42),
            Some(17),
        );
        // Sub-millivolt readings and out-of-range pstate indices stay masked out.
        let rejected = base.with_volt_uv(999).with_pstate(16);
        assert_eq!(rejected.valid_mask & (VALID_VOLT | VALID_PSTATE), 0);
        assert_eq!(rejected.volt_mv, 0);
        assert_eq!(rejected.pstate, 0);

        // Valid microvolts and P0/P8/P15 set their masks and converted values.
        let p0 = base.with_volt_uv(1_050_000).with_pstate(0);
        assert_eq!(
            p0.valid_mask,
            VALID_TEMP
                | VALID_POWER
                | VALID_VOLT
                | VALID_GPC_CLK
                | VALID_MEM_CLK
                | VALID_GPU_UTIL
                | VALID_MEM_UTIL
                | VALID_PSTATE
        );
        assert_eq!(p0.volt_mv, 1050);
        assert_eq!(p0.pstate, 0);

        let p8 = HwmonSample::default().with_volt_uv(u32::MAX).with_pstate(8);
        assert_eq!(p8.valid_mask, VALID_VOLT | VALID_PSTATE);
        assert_eq!(p8.volt_mv, u32::MAX / 1000);
        assert_eq!(p8.pstate, 8);

        let p15 = HwmonSample::default().with_pstate(15);
        assert_eq!(p15.valid_mask, VALID_PSTATE);
        assert_eq!(p15.pstate, 15);
    }

    fn rusd_write_u64(buf: &mut [u64], byte_off: usize, val: u64) {
        assert_eq!(byte_off % 8, 0);
        buf[byte_off / 8] = val;
    }

    fn rusd_read_u64(buf: &[u64], byte_off: usize) -> u64 {
        if !byte_off.is_multiple_of(8) || byte_off / 8 >= buf.len() {
            0
        } else {
            buf[byte_off / 8]
        }
    }

    #[test]
    fn rusd_620_uninitialized_returns_empty_sample() {
        use crate::rmapi::rusd::SHARED_DATA_BYTES_620;
        let buf = vec![0u64; SHARED_DATA_BYTES_620 / 8];
        let s = decode_rusd_620_hwmon_sample(|off| rusd_read_u64(&buf, off));
        assert_eq!(s, HwmonSample::default());
        assert_eq!(s.valid_mask, 0);
    }

    #[test]
    fn rusd_620_decodes_all_eight_live_channels_and_units() {
        use crate::rmapi::rusd;
        let mut buf = vec![0u64; rusd::SHARED_DATA_BYTES_620 / 8];
        let ts = 123_456_789u64; // valid polled timestamp (< SEQ_START)

        // GPU temp: 46.25 C = (46 << 8) + 64 = 0x2e40 -> 46_250 mC
        rusd_write_u64(&mut buf, rusd::OFF_620_TEMP_GPU, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_TEMP_GPU + 8, 0x2e40);

        // Average GPU power: 16_090 mW -> 16_090_000 uW
        rusd_write_u64(&mut buf, rusd::OFF_620_AVG_POWER_USAGE, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_AVG_POWER_USAGE + 8, 16_090);

        // Power limit: requested 480 W, enforced 450 W -> active cap 450_000_000 uW
        rusd_write_u64(&mut buf, rusd::OFF_620_POWER_LIMIT_GPU, rusd::SEQ_START + 2);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_POWER_LIMIT_GPU + 8,
            480_000u64 | (450_000u64 << 32),
        );

        // Clocks: GPC actual 2_520_000 kHz (2520 MHz), MEM actual 10_501_000 kHz (10501 MHz)
        rusd_write_u64(&mut buf, rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS, ts);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS + 8,
            2500u64 | (2_520_000u64 << 32),
        );
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS + 16,
            10_500u64 | (10_501_000u64 << 32),
        );

        // Utilization: GPU 0% (valid!), MEM 17%
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_DEV_UTIL, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_DEV_UTIL + 8, 17u64 << 32);

        // P-state: P8 = 1 << 8
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_CURRENT_PSTATE, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_CURRENT_PSTATE + 8, 1u64 << 8);

        let s = decode_rusd_620_hwmon_sample(|off| rusd_read_u64(&buf, off));
        assert_eq!(
            s.valid_mask,
            VALID_TEMP
                | VALID_POWER
                | VALID_POWER_CAP
                | VALID_GPC_CLK
                | VALID_MEM_CLK
                | VALID_GPU_UTIL
                | VALID_MEM_UTIL
                | VALID_PSTATE
        );
        assert_eq!(s.temp_mc, 46_250);
        assert_eq!(s.power_uw, 16_090_000);
        assert_eq!(s.power_cap_uw, 450_000_000);
        assert_eq!(s.gpc_mhz, 2520);
        assert_eq!(s.mem_mhz, 10_501);
        assert_eq!(s.gpu_util_pct, 0);
        assert_eq!(s.mem_util_pct, 17);
        assert_eq!(s.pstate, 8);
        assert_eq!(s.valid_mask & VALID_VOLT, 0);
    }

    #[test]
    fn rusd_620_fallbacks_sentinels_and_range_rejection() {
        use crate::rmapi::rusd;
        let mut buf = vec![0u64; rusd::SHARED_DATA_BYTES_620 / 8];
        let ts = 999u64;

        // avgPowerUsage has u32::MAX sentinel -> fall back to instPowerUsage
        rusd_write_u64(&mut buf, rusd::OFF_620_AVG_POWER_USAGE, ts);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_AVG_POWER_USAGE + 8,
            u64::from(u32::MAX),
        );
        rusd_write_u64(&mut buf, rusd::OFF_620_INST_POWER_USAGE, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_INST_POWER_USAGE + 8, 22_500);

        // powerLimitGpu: enforced == 0 -> fall back to requested 300 W
        rusd_write_u64(&mut buf, rusd::OFF_620_POWER_LIMIT_GPU, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_POWER_LIMIT_GPU + 8, 300_000);

        // Clocks: GPC actual == u32::MAX sentinel -> fall back to target 210 MHz;
        // MEM both 0 -> invalid
        rusd_write_u64(&mut buf, rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS, ts);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS + 8,
            210u64 | (u64::from(u32::MAX) << 32),
        );
        rusd_write_u64(&mut buf, rusd::OFF_620_CLK_PUBLIC_DOMAIN_INFOS + 16, 0);

        // Utilization: GPU sentinel 0xffff_ffff rejected, MEM 100 accepted
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_DEV_UTIL, ts);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_PERF_DEV_UTIL + 8,
            u64::from(u32::MAX) | (100u64 << 32),
        );

        // P-state: 0xffff_ffff sentinel rejected (not single-bit power of two)
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_CURRENT_PSTATE, ts);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_PERF_CURRENT_PSTATE + 8,
            u64::from(u32::MAX),
        );

        // Temperature: overflow S24.8 rejected
        rusd_write_u64(&mut buf, rusd::OFF_620_TEMP_GPU, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_TEMP_GPU + 8, 1_099_520_000u64);

        let (s, _, psrc1, cap_ts1) =
            decode_rusd_620_hwmon_sample_with_stamps(|off| rusd_read_u64(&buf, off));
        assert_eq!(
            s.valid_mask,
            VALID_POWER | VALID_POWER_CAP | VALID_GPC_CLK | VALID_MEM_UTIL
        );
        assert_eq!(psrc1, RUSD_POWER_SRC_INST);
        assert_eq!(cap_ts1, ts);
        assert_eq!(s.power_uw, 22_500_000);
        assert_eq!(s.power_cap_uw, 300_000_000);
        assert_eq!(s.gpc_mhz, 210);
        assert_eq!(s.mem_util_pct, 100);

        // If instPowerUsage is also 0 -> fall back to powerPolicyStatus.tgpmW
        rusd_write_u64(&mut buf, rusd::OFF_620_INST_POWER_USAGE + 8, 0);
        rusd_write_u64(&mut buf, rusd::OFF_620_POWER_POLICY_STATUS, ts);
        rusd_write_u64(&mut buf, rusd::OFF_620_POWER_POLICY_STATUS + 8, 31_400);
        // Multi-bit pstate mask 0x3 and out-of-range 1<<16 rejected; P0 (1) accepted
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_CURRENT_PSTATE + 8, 0x3);
        let (s2, _, psrc2, cap_ts2) =
            decode_rusd_620_hwmon_sample_with_stamps(|off| rusd_read_u64(&buf, off));
        assert_eq!(psrc2, RUSD_POWER_SRC_POLICY);
        assert_eq!(cap_ts2, ts);
        assert_eq!(s2.power_uw, 31_400_000);
        assert_eq!(s2.valid_mask & VALID_PSTATE, 0);

        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_CURRENT_PSTATE + 8, 1);
        let s3 = decode_rusd_620_hwmon_sample(|off| rusd_read_u64(&buf, off));
        assert_eq!(s3.valid_mask & VALID_PSTATE, VALID_PSTATE);
        assert_eq!(s3.pstate, 0);
    }

    #[test]
    fn rusd_620_seqlock_rejects_in_progress_and_retries_racing_writes() {
        use crate::rmapi::rusd;
        use core::cell::Cell;

        let mut buf = vec![0u64; rusd::SHARED_DATA_BYTES_620 / 8];
        // Temp is in-progress (odd seq >= SEQ_START), power is TIMESTAMP_WRITE_IN_PROGRESS
        rusd_write_u64(&mut buf, rusd::OFF_620_TEMP_GPU, rusd::SEQ_START + 1);
        rusd_write_u64(&mut buf, rusd::OFF_620_TEMP_GPU + 8, 55 << 8);
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_AVG_POWER_USAGE,
            rusd::TIMESTAMP_WRITE_IN_PROGRESS,
        );
        rusd_write_u64(&mut buf, rusd::OFF_620_AVG_POWER_USAGE + 8, 50_000);
        // P-state is valid and must still decode independently
        rusd_write_u64(
            &mut buf,
            rusd::OFF_620_PERF_CURRENT_PSTATE,
            rusd::SEQ_START + 4,
        );
        rusd_write_u64(&mut buf, rusd::OFF_620_PERF_CURRENT_PSTATE + 8, 1 << 5);

        let s = decode_rusd_620_hwmon_sample(|off| rusd_read_u64(&buf, off));
        assert_eq!(s.valid_mask, VALID_PSTATE);
        assert_eq!(s.pstate, 5);

        // Simulate a concurrent GSP write that bumps temp's timestamp during attempt 1
        // and settles before attempt 2: reader must retry and observe the consistent value.
        let temp_ts_reads = Cell::new(0u32);
        let s_retry = decode_rusd_620_hwmon_sample(|off| {
            if off == rusd::OFF_620_TEMP_GPU {
                let n = temp_ts_reads.get();
                temp_ts_reads.set(n + 1);
                match n {
                    0 => 100, // attempt 1 start
                    1 => 101, // attempt 1 end: writer changed timestamp!
                    _ => 101, // attempt 2 start & end: settled
                }
            } else if off == rusd::OFF_620_TEMP_GPU + 8 {
                if temp_ts_reads.get() <= 1 {
                    99 << 8 // torn pre-update value
                } else {
                    52 << 8 // consistent post-update value
                }
            } else {
                rusd_read_u64(&buf, off)
            }
        });
        assert_eq!(s_retry.valid_mask & VALID_TEMP, VALID_TEMP);
        assert_eq!(s_retry.temp_mc, 52_000);
    }

    #[test]
    fn volt_rails_gmc_layout_and_mirror_roundtrip() {
        let mut info = vec![0u8; LEN_VOLT_RAILS_GET_INFO_GMC];
        wr32(&mut info, 0x04, 0b101);
        info[0x3f + 2 * 0x4c] = VOLT_RAIL_DOMAIN_LOGIC;
        assert_eq!(parse_volt_rails_info_gmc(&info), Some((0b101, 2)));
        assert_eq!(
            parse_volt_rails_info_gmc(&info[..LEN_VOLT_RAILS_GET_INFO]),
            None
        );

        // Prefilled non-zero buffer must have +0x00 explicitly zeroed by GMC encoder.
        let mut st = vec![0xffu8; LEN_VOLT_RAILS_GET_STATUS_GMC];
        assert!(encode_volt_rails_status_req_gmc(&mut st, 0b101));
        assert_eq!(rd32(&st, 0x00), Some(0));
        assert_eq!(rd32(&st, 0x04), Some(0b101));
        wr32(&mut st, 0x24 + 2 * 0x68, 865_000);
        assert_eq!(decode_volt_rails_status_mv_gmc(&st, Some(2)), Some(865));

        let mut unprobed = HwmonSample::default();
        assert!(!mirror_gmc_control_reply(
            CMD_VOLT_RAILS_GET_STATUS,
            &st,
            None,
            true,
            Some(THERMAL_EVENT_SHUTDOWN_GMC),
            &mut unprobed,
        ));
        assert_eq!(unprobed.valid_mask, 0);

        let mut sample = HwmonSample::default();
        assert!(mirror_gmc_control_reply(
            CMD_VOLT_RAILS_GET_STATUS,
            &st,
            Some(2),
            true,
            Some(THERMAL_EVENT_SHUTDOWN_GMC),
            &mut sample,
        ));
        assert_eq!(sample.valid_mask, VALID_VOLT);
        assert_eq!(sample.volt_mv, 865);

        let mut cap = [0u8; LEN_PMGR_PWR_POLICY_LIMIT_GET];
        wr32(&mut cap, 0x04, 450_000);
        assert!(mirror_gmc_control_reply(
            CMD_PMGR_PWR_POLICY_LIMIT_GET,
            &cap,
            Some(2),
            true,
            Some(THERMAL_EVENT_SHUTDOWN_GMC),
            &mut sample,
        ));
        assert_eq!(sample.power_cap_uw, 450_000_000);

        // Exact 580 vs 615/620 shutdown thermal event IDs (libnvidia-ml 580 0xb6960 vs 620 0xc1cff).
        assert_eq!(
            shutdown_thermal_event_id(false, false),
            THERMAL_EVENT_SHUTDOWN
        );
        assert_eq!(
            shutdown_thermal_event_id(true, false),
            THERMAL_EVENT_SHUTDOWN_GMC
        );
        assert_eq!(
            shutdown_thermal_event_id(false, true),
            THERMAL_EVENT_SHUTDOWN_PRE_AMPERE
        );
        assert_eq!(
            shutdown_thermal_event_id(true, true),
            THERMAL_EVENT_SHUTDOWN_PRE_AMPERE
        );

        // Passive 0x2080_8546 replies populate limits only when authoritative discovery has not settled them.
        let mut ev = [0u8; LEN_THERMAL_EVENT_TEMP];
        ev[0] = THERMAL_EVENT_SLOWDOWN;
        wr32(&mut ev, 0x04, 92 << 8);
        let mut suppressed = HwmonSample::default();
        assert!(!mirror_gmc_control_reply(
            CMD_THERMAL_EVENT_TEMP,
            &ev,
            Some(2),
            false,
            None,
            &mut suppressed,
        ));
        assert_eq!(suppressed.valid_mask, 0);

        wr32(&mut ev, 0x04, 84 << 8);
        assert!(mirror_gmc_control_reply(
            CMD_THERMAL_EVENT_TEMP,
            &ev,
            Some(2),
            true,
            Some(THERMAL_EVENT_SHUTDOWN_GMC),
            &mut sample,
        ));
        assert_eq!(sample.temp_max_mc, 84_000);

        // On 615/620 GMCAPI, event 0x16 (higher emergency/OVERT threshold, e.g. 117 C on AD107GLM)
        // must NOT mirror into temp1_crit; only the active profile's shutdown event (0x15 Ampere+,
        // 0x03 pre-Ampere) populates temp1_crit.
        ev[0] = THERMAL_EVENT_SHUTDOWN;
        wr32(&mut ev, 0x04, 117 << 8);
        let mut ignored_overt = HwmonSample::default();
        assert!(!mirror_gmc_control_reply(
            CMD_THERMAL_EVENT_TEMP,
            &ev,
            Some(2),
            true,
            Some(THERMAL_EVENT_SHUTDOWN_GMC),
            &mut ignored_overt,
        ));
        assert_eq!(ignored_overt.valid_mask, 0);

        ev[0] = THERMAL_EVENT_SHUTDOWN_GMC;
        wr32(&mut ev, 0x04, 101 << 8);
        assert!(mirror_gmc_control_reply(
            CMD_THERMAL_EVENT_TEMP,
            &ev,
            Some(2),
            true,
            Some(THERMAL_EVENT_SHUTDOWN_GMC),
            &mut sample,
        ));
        assert_eq!(sample.temp_crit_mc, 101_000);

        ev[0] = THERMAL_EVENT_SHUTDOWN_PRE_AMPERE;
        wr32(&mut ev, 0x04, 95 << 8);
        let mut turing_sample = HwmonSample::default();
        assert!(mirror_gmc_control_reply(
            CMD_THERMAL_EVENT_TEMP,
            &ev,
            Some(2),
            true,
            Some(THERMAL_EVENT_SHUTDOWN_PRE_AMPERE),
            &mut turing_sample,
        ));
        assert_eq!(turing_sample.temp_crit_mc, 95_000);
    }

    #[test]
    fn thermal_channels_parse_edge_hotspot_and_vram_from_853a_and_decode_single_853b() {
        // Real stock GV100 0x2080_853a layout (channels 0=GPU_AVG, 1=GPU_MAX, 28=MEMORY).
        let mut gv100_info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        assert_eq!(
            crate::rmapi::nvml_ctrl::thermal_channel_info(&mut gv100_info),
            nv_rs_abi::NvStatus::OK
        );
        let map = parse_thermal_channels(&gv100_info);
        assert_eq!(
            map,
            ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(1),
                vram_junc: Some(28),
            }
        );
        assert_eq!(map.poll_mask(), (1 << 0) | (1 << 1) | (1 << 28));

        // GP100 has GPU_AVG=0, GPU_MAX=1, no memory channel.
        let mut gp100_info = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        assert_eq!(
            crate::rmapi::nvml_ctrl::thermal_channel_info_gp100(&mut gp100_info),
            nv_rs_abi::NvStatus::OK
        );
        let gp_map = parse_thermal_channels(&gp100_info);
        assert_eq!(
            gp_map,
            ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(1),
                vram_junc: None,
            }
        );

        // Single-sensor card where pri_gpu_avg == pri_gpu_max must not duplicate hotspot.
        let mut single = [0xffu8; 0x30];
        wr32(&mut single, 0x04, 1 << 2);
        single[0x24] = 2;
        single[0x25] = 2;
        assert_eq!(
            parse_thermal_channels(&single),
            ThermalChannelMap {
                gpu_edge: Some(2),
                gpu_hotspot: None,
                vram_junc: None,
            }
        );

        // Table fallback when priChIdx[MEMORY] is 0xff but per-channel descriptor lists MEMORY.
        let mut fallback = [0u8; LEN_THERMAL_CHANNEL_GET_INFO];
        wr32(&mut fallback, 0x04, (1 << 0) | (1 << 4) | (1 << 9));
        fallback[0x24] = 0;
        fallback[0x25] = 0xff;
        fallback[0x27] = 0xff;
        fallback[0x30 + 4 * 0x2c] = 1;
        fallback[0x30 + 4 * 0x2c + 1] = THERM_CH_TYPE_GPU_MAX;
        fallback[0x30 + 9 * 0x2c] = 1;
        fallback[0x30 + 9 * 0x2c + 1] = THERM_CH_TYPE_MEMORY;
        let fb_map = parse_thermal_channels(&fallback);
        assert_eq!(
            fb_map,
            ThermalChannelMap {
                gpu_edge: Some(0),
                gpu_hotspot: Some(4),
                vram_junc: Some(9),
            }
        );

        // Encode all three channels in one 0x2080_853b request and decode + mirror the reply.
        let mut req = [0u8; LEN_THERMAL_CHANNEL_GET_STATUS];
        assert!(encode_thermal_channel_status_mask_req(
            &mut req,
            map.poll_mask()
        ));
        assert_eq!(rd32(&req, 0x04), Some(map.poll_mask()));
        assert!(!encode_thermal_channel_status_mask_req(&mut req, 0));

        // Populate distinct edge (64.5 C), hotspot (79.25 C), and VRAM (86.0 C) readings.
        let slot_temp_off = |ch: usize| 0x28 + ch * 0x38 + 4;
        wr32(&mut req, slot_temp_off(0), (64u32 << 8) | 128);
        wr32(&mut req, slot_temp_off(1), (79u32 << 8) | 64);
        wr32(&mut req, slot_temp_off(28), 86u32 << 8);

        let mut sample = HwmonSample::default();
        assert!(mirror_control_reply_with_channels(
            CMD_THERMAL_CHANNEL_GET_STATUS,
            &req,
            map,
            None,
            &mut sample,
        ));
        assert_eq!(
            sample.valid_mask,
            VALID_TEMP | VALID_TEMP_HOTSPOT | VALID_TEMP_MEM
        );
        assert_eq!(sample.temp_mc, 64_500);
        assert_eq!(sample.temp_hotspot_mc, 79_250);
        assert_eq!(sample.temp_mem_mc, 86_000);

        // Out-of-range hotspot (200 C) is filtered while valid edge and VRAM still publish.
        wr32(&mut req, slot_temp_off(1), 200u32 << 8);
        let mut filtered = HwmonSample::default();
        assert!(decode_thermal_channels_status(&req, map, &mut filtered));
        assert_eq!(filtered.valid_mask, VALID_TEMP | VALID_TEMP_MEM);
        assert_eq!(filtered.temp_mc, 64_500);
        assert_eq!(filtered.temp_hotspot_mc, 0);
        assert_eq!(filtered.temp_mem_mc, 86_000);
    }
}
