//! Live GV100 (Tesla V100) dynamic P0 voltage & NAFLL auto-boost with thermal guard.
//!
//! Raises GV100 core voltage (`NV_THERM_VID0_PWM_0/1` `0x20340`/`0x20344`) and smoothly
//! ramps the four GV100 AVFS NAFLL clock domains (`XBAR`, `NVD`, `SYS`, `GPC`) from
//! VBIOS boot clocks (`NDIV = 74`, `555.0 MHz`) to P0 boost frequencies
//! (`XBAR 1320.0 MHz`, `NVD 1237.5 MHz`, `SYS 1282.5 MHz`, `GPC 1530.0 MHz` default).
//!
//! Includes a 1 Hz on-die thermal guard (`NV_THERM_TEMPENC_TEMP_FIXED_POINT` `0x20400`)
//! with hysteresis that smoothly steps GPC clock & voltage down at `>= 75 C` (`1380 MHz`)
//! and `>= 81 C` (`1200 MHz`), and cleanly restores boot clocks/voltage on teardown.
use crate::gpu::bar0_poll::{is_pri_fault_word, poll_until_checked};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_PMC_BOOT_0` chip-ID canary (`0x000000`).
pub const PMC_BOOT_0: u32 = 0x0000_0000;
/// Expected `NV_PMC_BOOT_0` value on GV100 (`Tesla V100`).
pub const BOOT0_GV100: u32 = 0x1400_00a1;

/// `NV_THERM_VID0_PWM_0` (period in `[11:0]`) and `NV_THERM_VID0_PWM_1` (duty in `[11:0]`, bit 31 = trigger).
pub const VID0_PWM_0: u32 = 0x0002_0340;
pub const VID0_PWM_1: u32 = 0x0002_0344;
pub const VID_PWM_TRIGGER: u32 = 0x8000_0000;
pub const P0_VID_PERIOD: u32 = 0x0000_00a0; // 160 (exact stock 580.178.04 P0 period)

/// `NV_THERM_TEMPENC_TEMP_FIXED_POINT` (`0x020400`): bits `[8:0]` = on-die temp in deg C.
pub const THERM_TEMP_C: u32 = 0x0002_0400;

/// Derived SYS/HUB clock dividers (`0x1371d0` / `0x1371d8`) set to div-2.0 for P0.
pub const LDIV_0: u32 = 0x0013_71d0;
pub const LDIV_1: u32 = 0x0013_71d8;
pub const P0_LDIV_VAL: u32 = 0x8710_0202;

/// The four active GV100 AVFS NAFLL register bases (verified via 580.178.04 REA + live MMIO).
pub const NAFLL_XBAR: u32 = 0x0013_6400;
pub const NAFLL_NVD: u32 = 0x0013_6600;
pub const NAFLL_SYS: u32 = 0x0013_6e00;
pub const NAFLL_GPC: u32 = 0x0013_2a00;

pub const NAFLL_OFF_CTRL: u32 = 0x00;
pub const NAFLL_OFF_DEBUG2: u32 = 0x50;
pub const NAFLL_OFF_SW_FREQ_REQ: u32 = 0x58;
pub const NAFLL_LOCKED_MASK: u32 = 0x0001_0001;
pub const NAFLL_SW_OVERRIDE_NDIV: u32 = 0x0000_000c; // bits [3:2] = 0b11
pub const NAFLL_NDIV_MASK: u32 = 0x0000_1ff0; // bits [12:4]

/// Target P0 NDIVs (`MHz = ndiv * 7.5`): XBAR=1380.0, NVD=1350.0, SYS=1410.0, GPC=1425.0 MHz.
pub const P0_XBAR_NDIV: u16 = 184; // 1380.0 MHz (matches 1107 MHz HBM2 + NVLink)
pub const P0_NVD_NDIV: u16 = 180; // 1350.0 MHz
pub const P0_SYS_NDIV: u16 = 188; // 1410.0 MHz (FE/SKED/CWD command processor)
pub const DEFAULT_P0_GPC_NDIV: u16 = 190; // 1425.0 MHz (all-load V100-SXM2 sweet spot)
pub const WARM_GPC_NDIV: u16 = 180; // 1350.0 MHz (thermal step 1)
pub const HOT_GPC_NDIV: u16 = 160; // 1200.0 MHz (thermal step 2)
pub const MIN_SAFE_GPC_NDIV: u16 = 74; // 555.0 MHz (boot)
/// Lowest GV100 P8 idle GPC NAFLL NDIV (`18 * 7.5 MHz = 135.0 MHz`, stock V100 P8 floor).
pub const MIN_IDLE_GPC_NDIV: u16 = 18;
/// Default GV100 P8 idle GPC NAFLL NDIV when dynamic V/F is active (`40 * 7.5 MHz = 300.0 MHz`).
pub const DEFAULT_IDLE_P8_GPC_NDIV: u16 = 40;
/// Sentinel value for `v100_p0_gpc_ndiv` selecting the card's own VBIOS `VPSTATE` boost clock
/// capped at `DEFAULT_P0_GPC_NDIV` (`1425 MHz / 190` on SXM2, `1380 MHz / 184` on PCIe)
/// while NAFLL runs in rigid open-loop `SW_OVERRIDE_NDIV` mode.
pub const AUTO_VBIOS_GPC_NDIV: u16 = 511;
pub const MAX_SAFE_GPC_NDIV: u16 = 204; // 1530.0 MHz (V100-SXM2 factory max boost)
/// Workstation GV100 (Quadro GV100) peak VBIOS boost NDIV ceiling (`217 * 7.5 = 1627.5 MHz`),
/// permitted only when PMU VOLT confirms the LOGIC rail was raised.
pub const MAX_WORKSTATION_GPC_NDIV: u16 = 217;
/// Fixed empirical slave fabric ratios `[XBAR%, NVD%, SYS%]` relative to `GPC`
/// (`XBAR = 95%`, `NVD = 90%`, `SYS = 93%`), verified against Quadro GV100 (`10de:1dba`)
/// VBIOS `BIT 'C' +0x0c` (`CLK_PROG 1.0` `prog[4]`, `[A]`). Scoped strictly to validated
/// Quadro GV100 (`10de:1dba`) boards rather than dynamically parsed from VBIOS `CLK_PROG`.
pub const QUADRO_GV100_SLAVE_RATIO_PCT: [u8; 3] = [95, 90, 93];

/// Per-GPU VBIOS PWM voltage calibration, slave fabric ratios, and V/F curve profile for
/// [`boost_gv100_p0_calibrated`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P0RailCalibration {
    pub pwm_base_uv: i32,
    pub pwm_scale_uv: i32,
    pub max_gpc_ndiv: u16,
    /// Optional slave fabric ratios `[XBAR%, NVD%, SYS%]` relative to `eff_gpc`
    /// (`[0, 0, 0]` keeps legacy Tesla V100 `P0_XBAR_NDIV`/`P0_NVD_NDIV`/`P0_SYS_NDIV`;
    /// fixed [`QUADRO_GV100_SLAVE_RATIO_PCT`] calibration is scoped to validated Quadro
    /// GV100 `10de:1dba` boards).
    pub slave_ratio_pct: [u8; 3],
    /// LOGIC rail V/F curve profile (`TeslaV100` vs `WorkstationStaticNafll`).
    pub vf_profile: crate::gpu::pmu_volt::VfCurveProfile,
}

impl P0RailCalibration {
    /// Default Tesla V100 calibration (`300 mV` base, `+1000 mV` scale, `204` NDIV max).
    pub const V100_DEFAULT: Self = Self {
        pwm_base_uv: 300_000,
        pwm_scale_uv: 1_000_000,
        max_gpc_ndiv: MAX_SAFE_GPC_NDIV,
        slave_ratio_pct: [0, 0, 0],
        vf_profile: crate::gpu::pmu_volt::VfCurveProfile::TeslaV100,
    };

    #[inline]
    pub const fn effective_max_gpc_ndiv(self) -> u16 {
        if self.max_gpc_ndiv < MIN_SAFE_GPC_NDIV {
            MIN_SAFE_GPC_NDIV
        } else if self.max_gpc_ndiv > MAX_WORKSTATION_GPC_NDIV {
            MAX_WORKSTATION_GPC_NDIV
        } else {
            self.max_gpc_ndiv
        }
    }

    #[inline]
    pub const fn has_slave_ratios(self) -> bool {
        self.slave_ratio_pct[0] != 0 || self.slave_ratio_pct[1] != 0 || self.slave_ratio_pct[2] != 0
    }

    /// Computes `[XBAR, NVD, SYS]` NDIVs capped by `slave_ratio_pct` relative to `gpc_ndiv`
    /// (and never above `P0_XBAR_NDIV`/`P0_NVD_NDIV`/`P0_SYS_NDIV` or below `MIN_SAFE_GPC_NDIV`).
    #[inline]
    pub const fn slave_ndivs(self, gpc_ndiv: u16) -> [u16; 3] {
        const DEFAULTS: [u16; 3] = [P0_XBAR_NDIV, P0_NVD_NDIV, P0_SYS_NDIV];
        let mut out = DEFAULTS;
        let mut i = 0usize;
        while i < 3 {
            let pct = self.slave_ratio_pct[i];
            if pct != 0 {
                let scaled = ((gpc_ndiv as u32) * (pct as u32)) / 100;
                out[i] = if scaled < (MIN_SAFE_GPC_NDIV as u32) {
                    MIN_SAFE_GPC_NDIV
                } else if scaled > (DEFAULTS[i] as u32) {
                    DEFAULTS[i]
                } else {
                    scaled as u16
                };
            }
            i += 1;
        }
        out
    }

    #[inline]
    const fn is_default_pwm(self) -> bool {
        self.pwm_base_uv == 300_000
            && self.pwm_scale_uv == 1_000_000
            && !self.vf_profile.is_workstation()
    }
}

/// Converts a VBIOS-reported boost GPC clock (kHz) into a safe GV100 NDIV ceiling
/// clamped to `[MAX_SAFE_GPC_NDIV, MAX_WORKSTATION_GPC_NDIV]` (`204..=217`).
#[inline]
pub const fn max_gpc_ndiv_for_vbios_boost_khz(boost_gpc_khz: Option<u32>) -> u16 {
    let Some(khz) = boost_gpc_khz else {
        return MAX_SAFE_GPC_NDIV;
    };
    let ndiv = khz.saturating_add(3_750) / 7_500;
    if ndiv <= MAX_SAFE_GPC_NDIV as u32 {
        MAX_SAFE_GPC_NDIV
    } else if ndiv >= MAX_WORKSTATION_GPC_NDIV as u32 {
        MAX_WORKSTATION_GPC_NDIV
    } else {
        ndiv as u16
    }
}
/// Highest GPC NDIV applied while the LOGIC rail is still at its VBIOS boot voltage
/// on Tesla V100 (`VID0_PWM_0 = 0xa0`, `VID0_PWM_1 >= 0x43` / `718.75 mV` raw PWM scale).
/// This cap is nvdriver policy (all-silicon-bin stability without PMU VOLT scaling),
/// not a stock 580.178.04 value.
pub const BOOT_VOLT_MAX_GPC_NDIV: u16 = 172; // 1290.0 MHz
/// Reference Tesla V100 VBIOS boot `VID0_PWM_1` duty at period `0xa0` (160):
/// `300_000 + 67 * 1_000_000 / 160 = 718_750 uV` via GV100 VBIOS `BIT 'P'` `P[27][0]`
/// (`VOLT_DEVICE_PWM`: `volt_base = 300 mV`, `volt_offset_scale = 1000 mV`).
/// Workstation GV100 SKUs (e.g. Quadro GV100 `0x1dba`) boot per-die VBIOS voltage rails
/// 25–50 mV lower (`duty = 0x3b..0x3f`, `668.75..693.75 mV`); when `VID0_PWM_1` remains
/// Level-3 PRIV-locked below this reference, all four NAFLL domains (`XBAR`, `NVD`, `SYS`,
/// `GPC`) are conservatively derated so fabric clocks never lose timing margin.
pub const V100_BOOT_VID_DUTY: u32 = 0x43; // 67
pub const V100_BOOT_RAIL_UV: u32 = 718_750;

/// Thermal guard thresholds (deg C) with 4-5 C hysteresis (V100 TjMax throttle = 83 C).
pub const TEMP_WARM_ENTER_C: u32 = 75;
pub const TEMP_WARM_EXIT_C: u32 = 71;
pub const TEMP_HOT_ENTER_C: u32 = 81;
pub const TEMP_HOT_EXIT_C: u32 = 76;

const RAMP_STEP_NDIV: u16 = 16;
const RAMP_DELAY_US: u32 = 500;
const VR_SETTLE_US: u32 = 2_000;
const VID_POLL_LIMIT: u32 = 1_000;

#[inline]
pub const fn ndiv_to_khz(ndiv: u16) -> u32 {
    (ndiv as u32) * 7_500
}

/// Decodes the GV100 `VOLT_DEVICE_PWM` (`BIT 'P'` `P[27]`) LOGIC rail microvolts from
/// `NV_THERM_VID0_PWM_0` (`period` in `[11:0]`) and `NV_THERM_VID0_PWM_1` (`duty` in `[11:0]`)
/// using explicit VBIOS `(base_uv, scale_uv)` parameters (`_nv000275rm`: supports both
/// positive- and negative-slope VRMs).
///
/// Returns `None` if either register is a bus error, carries an invalid period/duty, or
/// decodes to a non-positive voltage.
#[inline]
pub const fn vid_pwm_to_rail_uv_with_params(
    pwm0: u32,
    pwm1: u32,
    base_uv: i32,
    scale_uv: i32,
) -> Option<u32> {
    if is_bus_error(pwm0) || is_bus_error(pwm1) || scale_uv == 0 {
        return None;
    }
    let period = pwm0 & 0x0fff;
    let duty = pwm1 & 0x0fff;
    if period == 0 || duty > period || (scale_uv > 0 && duty == 0) {
        return None;
    }
    let uv = (base_uv as i64) + ((duty as i64) * (scale_uv as i64)) / (period as i64);
    if uv <= 0 || uv > 1_500_000 {
        return None;
    }
    Some(uv as u32)
}

/// Decodes the raw GV100 `VOLT_DEVICE_PWM` (`BIT 'P'` `P[27][0]`) LOGIC rail microvolts
/// using Tesla V100's `(300_000, +1_000_000)` PWM parameters.
#[inline]
pub const fn vid_pwm_to_rail_uv(pwm0: u32, pwm1: u32) -> Option<u32> {
    vid_pwm_to_rail_uv_with_params(pwm0, pwm1, 300_000, 1_000_000)
}

/// Classification of a live `(VID0_PWM_0, VID0_PWM_1)` reading against Tesla V100's
/// [`V100_BOOT_RAIL_UV`] (`0x43 / 0xa0`, `718.75 mV`) boot reference.
///
/// Keeping [`RailCap::Unknown`] distinct from [`RailCap::Nominal`] ensures an unverified
/// or invalid PWM reading (bus error, `period == 0`, `duty == 0`, or `duty > period`)
/// never selects nominal P0 fabric/GPC targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailCap {
    /// Verified live rail at or above [`V100_BOOT_RAIL_UV`]: nominal V100 P0 targets allowed.
    Nominal,
    /// Verified live rail below [`V100_BOOT_RAIL_UV`]: all four NAFLL domains cap at `.0`.
    Derated(u16),
    /// Bus error or invalid PWM duty/period: voltage rail cannot be verified.
    Unknown,
}

/// Classifies a decoded LOGIC rail microvolt reading into [`RailCap`].
///
/// Below `718.75 mV` (e.g. Quadro GV100 per-die VBIOS bins `0x3b..0x3f` = `668.75..693.75 mV`),
/// derates by 6 NDIV (45 MHz) per 6.25 mV PWM step (`7.2 MHz/mV`), floored at
/// [`MIN_SAFE_GPC_NDIV`] (`74` = `555.0 MHz`).
#[inline]
pub const fn classify_boot_rail_cap_uv(rail_uv: Option<u32>) -> RailCap {
    let Some(rail_uv) = rail_uv else {
        return RailCap::Unknown;
    };
    if rail_uv >= V100_BOOT_RAIL_UV {
        return RailCap::Nominal;
    }
    let deficit_uv = V100_BOOT_RAIL_UV - rail_uv;
    let drop_ndiv = deficit_uv.saturating_mul(24).saturating_add(24_999) / 25_000;
    let cap = (BOOT_VOLT_MAX_GPC_NDIV as u32).saturating_sub(drop_ndiv);
    if cap <= MIN_SAFE_GPC_NDIV as u32 {
        RailCap::Derated(MIN_SAFE_GPC_NDIV)
    } else {
        RailCap::Derated(cap as u16)
    }
}

/// Classifies a live `(VID0_PWM_0, VID0_PWM_1)` reading with explicit VBIOS PWM parameters.
#[inline]
pub const fn classify_boot_rail_cap_with_params(
    pwm0: u32,
    pwm1: u32,
    base_uv: i32,
    scale_uv: i32,
) -> RailCap {
    classify_boot_rail_cap_uv(vid_pwm_to_rail_uv_with_params(
        pwm0, pwm1, base_uv, scale_uv,
    ))
}

/// Classifies a live `(VID0_PWM_0, VID0_PWM_1)` reading into [`RailCap`] using default GV100 PWM scaling.
#[inline]
pub const fn classify_boot_rail_cap(pwm0: u32, pwm1: u32) -> RailCap {
    classify_boot_rail_cap_uv(vid_pwm_to_rail_uv(pwm0, pwm1))
}

/// Computes a conservative all-domain (`XBAR`/`NVD`/`SYS`/`GPC`) NDIV ceiling when the live
/// GV100 `VID0_PWM` rail sits below Tesla V100's `0x43 / 0xa0` (`718.75 mV`) boot reference.
///
/// Returns `Some(cap)` only when the rail is verified below [`V100_BOOT_RAIL_UV`]. Callers
/// that must distinguish an unverified/invalid reading from a verified nominal rail should
/// call [`classify_boot_rail_cap`] directly.
#[inline]
pub const fn boot_volt_lower_rail_cap(pwm0: u32, pwm1: u32) -> Option<u16> {
    match classify_boot_rail_cap(pwm0, pwm1) {
        RailCap::Derated(cap) => Some(cap),
        RailCap::Nominal | RailCap::Unknown => None,
    }
}

/// Returns the maximum GPC NDIV safely backed by a live PRIV-locked `(pwm0, pwm1)` reading
/// under `(base_uv, scale_uv)` and `vf_profile`, combining boot-voltage derating with the
/// exact inverse VF curve ([`crate::gpu::pmu_volt::VfCurveProfile::max_gpc_ndiv_for_rail_uv`],
/// without rounding the decoded rail voltage upward).
#[inline]
pub const fn rail_backed_max_gpc_ndiv_with_params_for_profile(
    pwm0: u32,
    pwm1: u32,
    base_uv: i32,
    scale_uv: i32,
    vf_profile: crate::gpu::pmu_volt::VfCurveProfile,
) -> Option<u16> {
    let Some(uv) = vid_pwm_to_rail_uv_with_params(pwm0, pwm1, base_uv, scale_uv) else {
        return None;
    };
    let boot_cap = match classify_boot_rail_cap_uv(Some(uv)) {
        RailCap::Nominal => BOOT_VOLT_MAX_GPC_NDIV,
        RailCap::Derated(cap) => cap,
        RailCap::Unknown => return None,
    };
    match vf_profile.max_gpc_ndiv_for_rail_uv(uv) {
        Some(vf_cap) if vf_cap > boot_cap => Some(vf_cap),
        _ => Some(boot_cap),
    }
}

/// Returns the maximum GPC NDIV safely backed by a live PRIV-locked `(pwm0, pwm1)` reading
/// under `(base_uv, scale_uv)` on the Tesla V100 V/F curve.
#[inline]
pub const fn rail_backed_max_gpc_ndiv_with_params(
    pwm0: u32,
    pwm1: u32,
    base_uv: i32,
    scale_uv: i32,
) -> Option<u16> {
    rail_backed_max_gpc_ndiv_with_params_for_profile(
        pwm0,
        pwm1,
        base_uv,
        scale_uv,
        crate::gpu::pmu_volt::VfCurveProfile::TeslaV100,
    )
}

/// Effective boot-voltage GPC NDIV ceiling for a live `(VID0_PWM_0, VID0_PWM_1)` reading
/// using explicit VBIOS PWM calibration.
#[inline]
pub const fn boot_volt_max_gpc_ndiv_for_pwm_with_params(
    pwm0: u32,
    pwm1: u32,
    base_uv: i32,
    scale_uv: i32,
) -> u16 {
    match classify_boot_rail_cap_with_params(pwm0, pwm1, base_uv, scale_uv) {
        RailCap::Derated(cap) => cap,
        RailCap::Nominal | RailCap::Unknown => BOOT_VOLT_MAX_GPC_NDIV,
    }
}

/// Effective boot-voltage GPC NDIV ceiling for a live `(VID0_PWM_0, VID0_PWM_1)` reading.
#[inline]
pub const fn boot_volt_max_gpc_ndiv_for_pwm(pwm0: u32, pwm1: u32) -> u16 {
    boot_volt_max_gpc_ndiv_for_pwm_with_params(pwm0, pwm1, 300_000, 1_000_000)
}

/// Applies an explicit boot-voltage GPC cap to a requested P0 GPC NDIV.
///
/// Returns `(effective_ndiv, was_clamped)`. A request above `boot_volt_cap` is honoured
/// only when the LOGIC rail was raised (`volt_raised`); otherwise it is lowered to the cap
/// and `was_clamped` is set so the caller can tell the operator (#367). `0` (leave the boot
/// clock) passes through.
#[inline]
pub const fn clamp_p0_gpc_ndiv_for_volt_cap(
    requested: u16,
    volt_raised: bool,
    boot_volt_cap: u16,
) -> (u16, bool) {
    let cap = if boot_volt_cap < MIN_SAFE_GPC_NDIV {
        MIN_SAFE_GPC_NDIV
    } else {
        boot_volt_cap
    };
    if requested > cap && !volt_raised {
        (cap, true)
    } else {
        (requested, false)
    }
}

/// Applies the Tesla V100 boot-voltage GPC cap ([`BOOT_VOLT_MAX_GPC_NDIV`]) to a requested
/// P0 GPC NDIV.
#[inline]
pub const fn clamp_p0_gpc_ndiv_for_volt(requested: u16, volt_raised: bool) -> (u16, bool) {
    clamp_p0_gpc_ndiv_for_volt_cap(requested, volt_raised, BOOT_VOLT_MAX_GPC_NDIV)
}

/// Outcome of one [`P0GpcClampNotice::retune`] pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P0GpcRetune {
    /// NDIV the request maps to after the boot-voltage cap.
    pub target: u16,
    /// NDIV in effect after this pass (unchanged when no write ran or the write failed).
    pub applied: u16,
    /// The clock write ran and succeeded.
    pub retuned: bool,
    /// The cap lowered the request, the capped clock is in effect, and this request has
    /// not been reported yet: log it now.
    pub report_clamp: bool,
}

impl P0GpcRetune {
    /// NDIV to name as "applied" in the capped-request notice.
    ///
    /// After a successful write that is the NDIV just written. When the write was
    /// skipped, the thermal guard, idle governor or power cap may have lowered the clock
    /// below the retune target without changing the retune baseline, so the notice
    /// names the live clock (`live_ndiv`, `SavedP0State::cur_gpc_ndiv`) instead. The
    /// live value is for the report only; it never feeds the write decision, which
    /// would raise the clock back to the cap during a hot tick.
    #[inline]
    pub const fn notice_ndiv(&self, live_ndiv: Option<u16>) -> u16 {
        if self.retuned {
            return self.applied;
        }
        match live_ndiv {
            Some(live) => live,
            None => self.applied,
        }
    }
}

/// Decides, for the bring-up path and for the governor tick (which re-reads the sysfs
/// parameter every pass), whether the GPC clock must be rewritten and whether a capped
/// request should be reported (#367).
///
/// A capped request is reported only once the capped clock is really in effect: either
/// this pass wrote it successfully, or an earlier boost is active and already sits at
/// the cap. A failed write is never reported as applied and is not remembered, so the
/// retry that succeeds reports it. Each capped request is reported once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P0GpcClampNotice {
    /// Last capped request already reported; `0` = none.
    reported: u16,
}

impl P0GpcClampNotice {
    pub const fn new() -> Self {
        Self { reported: 0 }
    }

    /// `applied` is the NDIV currently in effect (`0` before the first boost) and
    /// `boost_active` says whether an earlier boost took effect on this GPU. `write`
    /// performs the clock change to the given NDIV and returns whether it succeeded; it
    /// is called only when the target is non-zero and differs from `applied`.
    pub fn retune<F: FnOnce(u16) -> bool>(
        &mut self,
        requested: u16,
        volt_raised: bool,
        applied: u16,
        boost_active: bool,
        write: F,
    ) -> P0GpcRetune {
        self.retune_with_cap(
            requested,
            volt_raised,
            BOOT_VOLT_MAX_GPC_NDIV,
            applied,
            boost_active,
            |ndiv| write(ndiv).then_some(ndiv),
        )
    }

    /// Variant of [`Self::retune`] using a per-GPU `boot_volt_cap` derived from the live
    /// `VID0_PWM` rail (e.g. `172` on Tesla V100 `0x43`, `124..148` on Quadro GV100 `0x3b..0x3f`).
    ///
    /// `write` performs the clock change and returns `Some(effective_ndiv)` with the actual
    /// GPC NDIV that took effect (which may be lower than `target` if the boost routine
    /// observed a lower live voltage rail after the PWM write), or `None` on failure.
    pub fn retune_with_cap<F: FnOnce(u16) -> Option<u16>>(
        &mut self,
        requested: u16,
        volt_raised: bool,
        boot_volt_cap: u16,
        applied: u16,
        boost_active: bool,
        write: F,
    ) -> P0GpcRetune {
        self.retune_with_cap_dirty(
            requested,
            volt_raised,
            boot_volt_cap,
            applied,
            boost_active,
            false,
            write,
        )
    }

    /// Variant of [`Self::retune_with_cap`] that also re-issues `write` when `dirty` is
    /// `true` even if `target == applied`, so a failed boost that lowered fabric clocks
    /// before failing retries all four NAFLL domains on the Active path without clobbering
    /// the applied baseline.
    #[allow(clippy::too_many_arguments)]
    pub fn retune_with_cap_dirty<F: FnOnce(u16) -> Option<u16>>(
        &mut self,
        requested: u16,
        volt_raised: bool,
        boot_volt_cap: u16,
        applied: u16,
        boost_active: bool,
        dirty: bool,
        write: F,
    ) -> P0GpcRetune {
        let (target, pre_clamped) =
            clamp_p0_gpc_ndiv_for_volt_cap(requested, volt_raised, boot_volt_cap);
        let written = if (target != applied || dirty) && target > 0 {
            write(target)
        } else {
            None
        };
        let (retuned, applied) = match written {
            Some(effective) => (true, effective),
            None => (false, applied),
        };
        let clamped = pre_clamped || (retuned && requested > 0 && applied < requested);
        if !clamped {
            self.reported = 0;
        }
        let in_effect = retuned || (!dirty && applied == target && boost_active);
        let report_clamp = clamped && in_effect && self.reported != requested;
        if report_clamp {
            self.reported = requested;
        }
        P0GpcRetune {
            target,
            applied,
            retuned,
            report_clamp,
        }
    }
}

impl Default for P0GpcClampNotice {
    fn default() -> Self {
        Self::new()
    }
}

/// Calibrated GV100 VID0 PWM duty for a given GPC NDIV (period = 160).
///
/// Derived from live stock 580.178.04 VF points on Tesla V100-SXM2-32GB:
/// - `NDIV 173 (1297.5 MHz)` -> `duty 68 (0x44)`
/// - `NDIV 179 (1342.5 MHz)` -> `duty 72 (0x48)`
/// - Extrapolated slope `+2/3` duty per NDIV + 1-step margin:
///   - `NDIV 160 (1200.0 MHz)` -> `duty 62 (0x3e)`
///   - `NDIV 184 (1380.0 MHz)` -> `duty 76 (0x4c)`
///   - `NDIV 204 (1530.0 MHz)` -> `duty 90 (0x5a)`
#[inline]
pub const fn vid_duty_for_ndiv(ndiv: u16) -> u32 {
    if ndiv <= 160 {
        return 62;
    }
    if ndiv <= BOOT_VOLT_MAX_GPC_NDIV {
        let delta = (ndiv as u32) - 160;
        return 62 + (delta * 2 + 1) / 3 + 1;
    }
    let uv = crate::gpu::pmu_volt::target_volt_uv_for_ndiv(ndiv);
    let duty = uv.saturating_sub(300_000) / crate::gpu::pmu_volt::VOLT_STEP_UV;
    if duty > 96 {
        96
    } else {
        duty
    }
}

#[inline]
pub const fn is_bus_error(val: u32) -> bool {
    is_pri_fault_word(val)
}

#[inline]
fn rd<R: RegisterIo>(regs: &mut R, offset: u32) -> u32 {
    regs.read32(offset).unwrap_or(u32::MAX)
}

#[inline]
fn wr<R: RegisterIo>(regs: &mut R, offset: u32, value: u32) {
    let _ = regs.write32(offset, value);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalTier {
    Full = 0,
    Warm = 1,
    Hot = 2,
}

/// Saved boot state + live dynamic boost state for thermal guard & clean teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedP0State {
    pub vid_pwm0: u32,
    pub vid_pwm1: u32,
    pub ldiv0: u32,
    pub ldiv1: u32,
    pub orig_ndiv: [u16; 4],
    pub max_gpc_ndiv: u16,
    pub cur_gpc_ndiv: u16,
    pub cur_vid_duty: u32,
    pub tier: ThermalTier,
}

impl SavedP0State {
    /// Returns a copy of `self` preserving the untouched pre-first-write teardown baseline
    /// (`vid_pwm0`, `vid_pwm1`, `ldiv0`, `ldiv1`, `orig_ndiv`) captured in `baseline`, while
    /// keeping `self`'s newly boosted live tracking fields (`max_gpc_ndiv`, `cur_gpc_ndiv`,
    /// `cur_vid_duty`, `tier`).
    #[inline]
    pub const fn with_baseline(self, baseline: Self) -> Self {
        Self {
            vid_pwm0: baseline.vid_pwm0,
            vid_pwm1: baseline.vid_pwm1,
            ldiv0: baseline.ldiv0,
            ldiv1: baseline.ldiv1,
            orig_ndiv: baseline.orig_ndiv,
            ..self
        }
    }

    #[inline]
    const fn known_vid_duty(self) -> Option<u32> {
        if self.cur_vid_duty == VID_DUTY_UNKNOWN {
            None
        } else {
            Some(self.cur_vid_duty & VID_DUTY_MASK)
        }
    }

    #[inline]
    const fn slave_clocks_dirty(self) -> bool {
        self.cur_vid_duty != VID_DUTY_UNKNOWN && (self.cur_vid_duty & SLAVE_CLOCKS_DIRTY_BIT) != 0
    }

    #[inline]
    fn set_vid_duty(&mut self, duty: u32, keep_slave_dirty: bool) {
        let dirty = if keep_slave_dirty {
            SLAVE_CLOCKS_DIRTY_BIT
        } else {
            0
        };
        self.cur_vid_duty = (duty & VID_DUTY_MASK) | dirty;
    }

    #[inline]
    fn mark_slave_clocks_dirty(&mut self) {
        if self.cur_vid_duty != VID_DUTY_UNKNOWN {
            self.cur_vid_duty |= SLAVE_CLOCKS_DIRTY_BIT;
        }
    }

    #[inline]
    fn clear_slave_clocks_dirty(&mut self) {
        if self.cur_vid_duty != VID_DUTY_UNKNOWN {
            self.cur_vid_duty &= !SLAVE_CLOCKS_DIRTY_BIT;
        }
    }

    /// Reconciles cached live boost state after a failed runtime `boost_gv100_p0` call:
    /// marks `cur_vid_duty` unknown so `thermal_tick_gv100_p0` will re-verify and reprogram
    /// `VID0_PWM` on the next readable tick, and refreshes `cur_gpc_ndiv` from hardware in
    /// case a pre-voltage clock reduction already lowered GPC.
    pub fn sync_after_failed_boost<R: RegisterIo>(&mut self, regs: &mut R) {
        self.cur_vid_duty = VID_DUTY_UNKNOWN;
        if let Some(live) = read_gv100_gpc_nafll_ndiv(regs) {
            if (MIN_SAFE_GPC_NDIV..=MAX_WORKSTATION_GPC_NDIV).contains(&live) {
                self.cur_gpc_ndiv = live;
            }
        }
    }
}

/// Reads the live GV100 GPC NAFLL requested NDIV (`SW_FREQ_REQ[12:4]`), returning `None`
/// on a bus/PRI error.
pub fn read_gv100_gpc_nafll_ndiv<R: RegisterIo>(regs: &mut R) -> Option<u16> {
    let req = rd(regs, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ);
    if is_bus_error(req) {
        return None;
    }
    Some(((req >> 4) & 0x1ff) as u16)
}

/// Captures the GPU's untouched pre-boost VBIOS hardware state (`VID0_PWM_0/1`,
/// `LDIV_0/1`, and all four NAFLL `orig_ndiv`s) before any P0 clock or voltage write.
///
/// Retaining this snapshot before the first boost attempt ensures that even if the first
/// attempt lowers a clock or writes `VID0_PWM` before failing, teardown can still restore
/// the untouched hardware state and a later successful retry inherits the true baseline.
pub fn snapshot_gv100_p0_baseline<R: RegisterIo>(regs: &mut R) -> Option<SavedP0State> {
    if rd(regs, PMC_BOOT_0) != BOOT0_GV100 {
        return None;
    }
    let mut orig_ndiv = [0u16; 4];
    let mut i = 0usize;
    while i < 4 {
        let ctrl = rd(regs, NAFLLS[i] + NAFLL_OFF_CTRL);
        if is_bus_error(ctrl) || (ctrl & NAFLL_LOCKED_MASK) != NAFLL_LOCKED_MASK {
            return None;
        }
        let req = rd(regs, NAFLLS[i] + NAFLL_OFF_SW_FREQ_REQ);
        if is_bus_error(req) {
            return None;
        }
        orig_ndiv[i] = ((req >> 4) & 0x1ff) as u16;
        i += 1;
    }
    let vid_pwm0 = rd(regs, VID0_PWM_0);
    let vid_pwm1 = rd(regs, VID0_PWM_1);
    let ldiv0 = rd(regs, LDIV_0);
    let ldiv1 = rd(regs, LDIV_1);
    if is_bus_error(vid_pwm0)
        || is_bus_error(vid_pwm1)
        || is_bus_error(ldiv0)
        || is_bus_error(ldiv1)
    {
        return None;
    }
    let cur_gpc_ndiv = orig_ndiv[3];
    Some(SavedP0State {
        vid_pwm0,
        vid_pwm1,
        ldiv0,
        ldiv1,
        orig_ndiv,
        max_gpc_ndiv: cur_gpc_ndiv,
        cur_gpc_ndiv,
        cur_vid_duty: VID_DUTY_UNKNOWN,
        tier: ThermalTier::Full,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P0BoostStatus {
    Boosted {
        saved: SavedP0State,
        gpc_from_khz: u32,
        gpc_to_khz: u32,
        xbar_to_khz: u32,
    },
    Disabled,
    NotGv100(u32),
    NafllNotReady(u32),
    InvalidTarget(u16),
}

const NAFLLS: [u32; 4] = [NAFLL_XBAR, NAFLL_NVD, NAFLL_SYS, NAFLL_GPC];
const VID_DUTY_UNKNOWN: u32 = u32::MAX;
const VID_DUTY_MASK: u32 = 0x0000_0fff;
/// High flag bit in [`SavedP0State::cur_vid_duty`] recording that a multi-domain thermal
/// NAFLL ramp failed mid-flight so the next thermal tick must reconcile live slave
/// (`XBAR`/`NVD`/`SYS`) clocks even when `cur_gpc_ndiv` already matches `next_ndiv`.
const SLAVE_CLOCKS_DIRTY_BIT: u32 = 1u32 << 30;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VidWriteResult {
    /// Write succeeded (or saved values were already in place), trigger clear,
    /// and readback confirmed `(period & 0xfff, duty & 0xfff)`.
    Applied,
    /// Write succeeded and trigger cleared, but readback held a different valid
    /// PWM period/duty (e.g. Level-3 PRIV-locked `VID0_PWM` on live GV100 silicon).
    Unchanged,
    PreWriteFailed,
    PostWriteAmbiguous,
}

/// Outcome of [`restore_gv100_p0`] / [`restore_gv100_p0_with_options`].
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P0RestoreOutcome {
    /// Every NAFLL domain, derived LDIV, and `VID0_PWM` (or PMU handoff when
    /// `pmu_owns_vid == true` and no upward ramp is needed) confirmed restored to `saved`.
    Restored,
    /// All four NAFLL domains are confirmed `<= saved.orig_ndiv` and both derived LDIVs
    /// match `saved`, so PMU VOLT may restore and verify the original rail now, while at
    /// least one domain still sits below `saved.orig_ndiv` and requires a post-rail
    /// [`finish_gv100_p0_phase3_for_rail`] upward ramp. Callers must keep `saved` retained
    /// until Phase 3 confirms [`Self::Restored`].
    ReadyForPmuVoltHandoff,
    /// At least one NAFLL domain, LDIV, or `VID0_PWM` restore could not be confirmed;
    /// callers should retain `saved` for a subsequent retry rather than discarding it.
    Incomplete,
}

fn live_rail_supports_ndiv_calibrated<R: RegisterIo>(
    regs: &mut R,
    target_ndiv: u16,
    cal: P0RailCalibration,
) -> bool {
    let pwm0 = rd(regs, VID0_PWM_0);
    let pwm1 = rd(regs, VID0_PWM_1);
    match rail_backed_max_gpc_ndiv_with_params_for_profile(
        pwm0,
        pwm1,
        cal.pwm_base_uv,
        cal.pwm_scale_uv,
        cal.vf_profile,
    ) {
        Some(cap) => target_ndiv <= cap,
        None => false,
    }
}

#[inline]
const fn vid_pwm_matches_raw(pwm0: u32, pwm1: u32, period: u32, duty: u32) -> bool {
    !is_bus_error(pwm0)
        && !is_bus_error(pwm1)
        && (pwm0 & 0x0fff) == (period & 0x0fff)
        && (pwm1 & 0x0fff) == (duty & 0x0fff)
}

fn observed_vid_duty_if_matched<R: RegisterIo>(regs: &mut R, period: u32, duty: u32) -> u32 {
    if vid_pwm_matches_raw(rd(regs, VID0_PWM_0), rd(regs, VID0_PWM_1), period, duty) {
        duty
    } else {
        VID_DUTY_UNKNOWN
    }
}

const fn calibrated_vid_period_duty(
    ndiv: u16,
    live_pwm0: u32,
    cal: P0RailCalibration,
) -> Option<(u32, u32)> {
    let use_default_table = cal.is_default_pwm() && ndiv <= MAX_SAFE_GPC_NDIV;
    let (period, duty) = if use_default_table {
        (P0_VID_PERIOD, vid_duty_for_ndiv(ndiv))
    } else {
        let period = {
            let p = if is_bus_error(live_pwm0) {
                0
            } else {
                live_pwm0 & 0x0fff
            };
            if p != 0 {
                p
            } else {
                P0_VID_PERIOD
            }
        };
        let target_uv = cal.vf_profile.target_volt_uv(ndiv) as i64;
        let delta = target_uv - (cal.pwm_base_uv as i64);
        let num = delta * (period as i64);
        let den = cal.pwm_scale_uv as i64;
        let duty = if den > 0 {
            // Positive slope: round upward (ceil) and clamp to 1..=period so we never undervolt
            // or emit duty == 0 (which `vid_pwm_to_rail_uv_with_params` rejects as Unknown).
            let raw = if num <= 0 { 1 } else { (num + den - 1) / den };
            if raw > period as i64 {
                period
            } else {
                raw as u32
            }
        } else if den < 0 {
            // Negative slope: higher voltage requires a LOWER duty; integer division toward zero
            // when num <= 0 yields floor(num/den), preserving >= target_uv.
            let raw = if num >= 0 { 0 } else { num / den };
            if raw > period as i64 {
                period
            } else {
                raw as u32
            }
        } else {
            return None;
        };
        (period, duty)
    };
    // Require the decoded candidate voltage to stay within `[MIN_SAFE_VOLT_UV, MAX_SAFE_VOLT_UV]`
    // and, for non-default PWM above the boot rail ceiling, strictly meet `ndiv`'s exact curve
    // voltage without stepping back to an undervolted duty.
    let Some(final_uv) =
        vid_pwm_to_rail_uv_with_params(period, duty, cal.pwm_base_uv, cal.pwm_scale_uv)
    else {
        return None;
    };
    if final_uv < crate::gpu::pmu_volt::MIN_SAFE_VOLT_UV
        || final_uv > crate::gpu::pmu_volt::MAX_SAFE_VOLT_UV
    {
        return None;
    }
    if !use_default_table
        && ndiv > BOOT_VOLT_MAX_GPC_NDIV
        && !cal.vf_profile.rail_supports_ndiv(final_uv, ndiv)
    {
        return None;
    }
    Some((period, duty))
}

fn write_vid_pwm<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    period: u32,
    duty: u32,
    delay_us: &mut D,
) -> VidWriteResult {
    let cur0 = rd(regs, VID0_PWM_0);
    let cur1 = rd(regs, VID0_PWM_1);
    if is_bus_error(cur0) || is_bus_error(cur1) {
        return VidWriteResult::PreWriteFailed;
    }
    let target0 = period & 0x0fff;
    let target1 = duty & 0x0fff;
    let new0 = (cur0 & 0xffff_f000) | target0;
    let new1 = (cur1 & 0xffff_f000) | target1 | VID_PWM_TRIGGER;
    if regs.write32(VID0_PWM_0, new0).is_err() || regs.write32(VID0_PWM_1, new1).is_err() {
        return VidWriteResult::PostWriteAmbiguous;
    }
    let Ok(v1) = poll_until_checked(
        VID_POLL_LIMIT,
        10,
        || {
            let v1 = rd(regs, VID0_PWM_1);
            if is_bus_error(v1) {
                Err(NvStatus(0xffff))
            } else {
                Ok(v1)
            }
        },
        |v1| (v1 & VID_PWM_TRIGGER) == 0,
        delay_us,
    ) else {
        return VidWriteResult::PostWriteAmbiguous;
    };
    let v0 = rd(regs, VID0_PWM_0);
    if is_bus_error(v0) {
        return VidWriteResult::PostWriteAmbiguous;
    }
    if (v0 & 0x0fff) == target0 && (v1 & 0x0fff) == target1 {
        VidWriteResult::Applied
    } else {
        VidWriteResult::Unchanged
    }
}

fn write_nafll_ndiv<R: RegisterIo>(regs: &mut R, base: u32, ndiv: u16) -> bool {
    let cur = rd(regs, base + NAFLL_OFF_SW_FREQ_REQ);
    if is_bus_error(cur) {
        return false;
    }
    let next = (cur & !(NAFLL_NDIV_MASK | NAFLL_SW_OVERRIDE_NDIV))
        | (((ndiv as u32) & 0x1ff) << 4)
        | NAFLL_SW_OVERRIDE_NDIV;
    regs.write32(base + NAFLL_OFF_SW_FREQ_REQ, next).is_ok()
}

fn ramp_naflls<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    from: [u16; 4],
    to: [u16; 4],
    delay_us: &mut D,
) -> bool {
    let mut cur = from;
    loop {
        let mut any_moved = false;
        let mut i = 0usize;
        while i < 4 {
            if cur[i] < to[i] {
                let next = cur[i].saturating_add(RAMP_STEP_NDIV).min(to[i]);
                if !write_nafll_ndiv(regs, NAFLLS[i], next) {
                    return false;
                }
                cur[i] = next;
                any_moved = true;
            } else if cur[i] > to[i] {
                let next = cur[i].saturating_sub(RAMP_STEP_NDIV).max(to[i]);
                if !write_nafll_ndiv(regs, NAFLLS[i], next) {
                    return false;
                }
                cur[i] = next;
                any_moved = true;
            }
            i += 1;
        }
        if !any_moved {
            break;
        }
        delay_us(RAMP_DELAY_US);
    }
    true
}

fn ramp_single_gpc<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    from: u16,
    to: u16,
    delay_us: &mut D,
) -> (u16, bool) {
    let mut cur = from;
    while cur != to {
        let next = if cur < to {
            cur.saturating_add(RAMP_STEP_NDIV).min(to)
        } else {
            cur.saturating_sub(RAMP_STEP_NDIV).max(to)
        };
        if !write_nafll_ndiv(regs, NAFLL_GPC, next) {
            return (cur, false);
        }
        cur = next;
        delay_us(RAMP_DELAY_US);
    }
    (cur, true)
}

/// Raises GV100 voltage and smoothly ramps XBAR/NVD/SYS/GPC NAFLLs to P0 boost
/// using explicit VBIOS PWM calibration and SKU boost NDIV ceiling.
///
/// Pass `target_gpc_ndiv == 0` to leave clocks at VBIOS boot defaults.
#[inline(never)]
pub fn boost_gv100_p0_calibrated<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    target_gpc_ndiv: u16,
    cal: P0RailCalibration,
    mut delay_us: D,
) -> P0BoostStatus {
    if target_gpc_ndiv == 0 {
        return P0BoostStatus::Disabled;
    }
    let max_ndiv = cal.effective_max_gpc_ndiv();
    if !(MIN_SAFE_GPC_NDIV..=max_ndiv).contains(&target_gpc_ndiv) {
        return P0BoostStatus::InvalidTarget(target_gpc_ndiv);
    }

    let boot0 = rd(regs, PMC_BOOT_0);
    if boot0 != BOOT0_GV100 {
        return P0BoostStatus::NotGv100(boot0);
    }

    let mut orig_ndiv = [0u16; 4];
    let mut i = 0usize;
    while i < 4 {
        let ctrl = rd(regs, NAFLLS[i] + NAFLL_OFF_CTRL);
        if is_bus_error(ctrl) || (ctrl & NAFLL_LOCKED_MASK) != NAFLL_LOCKED_MASK {
            return P0BoostStatus::NafllNotReady(NAFLLS[i]);
        }
        let req = rd(regs, NAFLLS[i] + NAFLL_OFF_SW_FREQ_REQ);
        if is_bus_error(req) {
            return P0BoostStatus::NafllNotReady(NAFLLS[i]);
        }
        orig_ndiv[i] = ((req >> 4) & 0x1ff) as u16;
        i += 1;
    }

    let vid_pwm0 = rd(regs, VID0_PWM_0);
    let vid_pwm1 = rd(regs, VID0_PWM_1);
    let ldiv0 = rd(regs, LDIV_0);
    let ldiv1 = rd(regs, LDIV_1);
    if is_bus_error(vid_pwm0) {
        return P0BoostStatus::NafllNotReady(VID0_PWM_0);
    }
    if is_bus_error(vid_pwm1) {
        return P0BoostStatus::NafllNotReady(VID0_PWM_1);
    }
    if is_bus_error(ldiv0) {
        return P0BoostStatus::NafllNotReady(LDIV_0);
    }
    if is_bus_error(ldiv1) {
        return P0BoostStatus::NafllNotReady(LDIV_1);
    }

    // Select the highest NDIV <= `target_gpc_ndiv` whose PWM candidate stays within safe
    // voltage bounds and strictly meets its VF curve voltage (no undervolting step-back).
    let mut cand_ndiv = target_gpc_ndiv;
    let (period, duty) = loop {
        if let Some(pd) = calibrated_vid_period_duty(cand_ndiv, vid_pwm0, cal) {
            break pd;
        }
        if cand_ndiv <= MIN_SAFE_GPC_NDIV {
            return P0BoostStatus::InvalidTarget(target_gpc_ndiv);
        }
        cand_ndiv -= 1;
    };

    // Step 0: Before writing a VID PWM duty that supports lower clocks than the
    // currently active NAFLLs (e.g. a live downclock retune), ramp those domains
    // DOWN first so a subsequent post-settle/rollback failure can never leave a
    // high clock running on a lowered voltage rail.
    let (pre_xbar, pre_nvd, pre_sys, pre_gpc) =
        match classify_boot_rail_cap_with_params(period, duty, cal.pwm_base_uv, cal.pwm_scale_uv) {
            RailCap::Nominal => {
                let g = rail_backed_max_gpc_ndiv_with_params_for_profile(
                    period,
                    duty,
                    cal.pwm_base_uv,
                    cal.pwm_scale_uv,
                    cal.vf_profile,
                )
                .map_or(MIN_SAFE_GPC_NDIV, |cap| cand_ndiv.min(cap));
                let [sx, sn, ss] = cal.slave_ndivs(g);
                (sx, sn, ss, g)
            }
            RailCap::Derated(cap) => {
                let g = cand_ndiv.min(cap);
                let [sx, sn, ss] = cal.slave_ndivs(g);
                (sx.min(cap), sn.min(cap), ss.min(cap), g)
            }
            RailCap::Unknown => (
                MIN_SAFE_GPC_NDIV,
                MIN_SAFE_GPC_NDIV,
                MIN_SAFE_GPC_NDIV,
                MIN_SAFE_GPC_NDIV,
            ),
        };
    let safe_down_targets = [
        orig_ndiv[0].min(pre_xbar),
        orig_ndiv[1].min(pre_nvd),
        orig_ndiv[2].min(pre_sys),
        orig_ndiv[3].min(pre_gpc),
    ];
    let cur_ndiv = if safe_down_targets != orig_ndiv {
        if !ramp_naflls(regs, orig_ndiv, safe_down_targets, &mut delay_us) {
            return P0BoostStatus::NafllNotReady(NAFLL_GPC);
        }
        // Confirm all four domains actually read back `<= safe_down_targets` before Step 1
        // lowers `VID0_PWM` so a silently dropped NAFLL store cannot undervolt a high clock.
        let Some(live) = read_live_nafll_ndivs(regs) else {
            return P0BoostStatus::NafllNotReady(NAFLL_GPC);
        };
        let mut i = 0usize;
        while i < 4 {
            if live[i] > safe_down_targets[i] {
                return P0BoostStatus::NafllNotReady(NAFLLS[i]);
            }
            i += 1;
        }
        live
    } else {
        orig_ndiv
    };

    // Step 1: Program core voltage rail and wait for VR settling.
    let vid_res = write_vid_pwm(regs, period, duty, &mut delay_us);
    match vid_res {
        VidWriteResult::Applied | VidWriteResult::Unchanged => {}
        VidWriteResult::PreWriteFailed => return P0BoostStatus::NafllNotReady(VID0_PWM_1),
        VidWriteResult::PostWriteAmbiguous => {
            // Best-effort rollback of VID0_PWM if the write or trigger poll failed.
            let _ = write_vid_pwm(regs, vid_pwm0, vid_pwm1, &mut delay_us);
            return P0BoostStatus::NafllNotReady(VID0_PWM_1);
        }
    }
    delay_us(VR_SETTLE_US);

    // Read back the actual hardware rail after the PWM write: on live GV100 silicon,
    // `VID0_PWM_0/1` is Level-3 PRIV-locked to PMU, so direct writes are dropped (`Unchanged`).
    // Always enforce lower-rail derating (`< 718.75 mV`) across all four NAFLLs, and on
    // PRIV-locked silicon also cap `eff_gpc` to what the live rail voltage actually backs.
    let live_pwm0 = rd(regs, VID0_PWM_0);
    let live_pwm1 = rd(regs, VID0_PWM_1);
    let (mut eff_xbar, mut eff_nvd, mut eff_sys, mut eff_gpc) =
        match classify_boot_rail_cap_with_params(
            live_pwm0,
            live_pwm1,
            cal.pwm_base_uv,
            cal.pwm_scale_uv,
        ) {
            RailCap::Nominal => (P0_XBAR_NDIV, P0_NVD_NDIV, P0_SYS_NDIV, cand_ndiv),
            RailCap::Derated(cap) => (
                P0_XBAR_NDIV.min(cap),
                P0_NVD_NDIV.min(cap),
                P0_SYS_NDIV.min(cap),
                cand_ndiv.min(cap),
            ),
            RailCap::Unknown => {
                let _ = write_vid_pwm(regs, vid_pwm0, vid_pwm1, &mut delay_us);
                return P0BoostStatus::NafllNotReady(VID0_PWM_1);
            }
        };
    // Always cap `eff_gpc` to what the post-write live rail voltage actually supports under
    // `cal.vf_profile`, whether `write_vid_pwm` took effect (`Applied`, e.g. quantized/saturated
    // custom VBIOS calibration or clamped workstation ceiling) or was ignored by Level-3 PRIV
    // lock (`Unchanged`).
    let Some(rail_cap) = rail_backed_max_gpc_ndiv_with_params_for_profile(
        live_pwm0,
        live_pwm1,
        cal.pwm_base_uv,
        cal.pwm_scale_uv,
        cal.vf_profile,
    ) else {
        let _ = write_vid_pwm(regs, vid_pwm0, vid_pwm1, &mut delay_us);
        return P0BoostStatus::NafllNotReady(VID0_PWM_1);
    };
    eff_gpc = eff_gpc.min(rail_cap);
    let [slave_xbar, slave_nvd, slave_sys] = cal.slave_ndivs(eff_gpc);
    eff_xbar = eff_xbar.min(slave_xbar);
    eff_nvd = eff_nvd.min(slave_nvd);
    eff_sys = eff_sys.min(slave_sys);

    // Only cache `cur_vid_duty` when the candidate `(period, duty)` for `eff_gpc` matches the
    // observed hardware PWM registers; otherwise mark unknown so a later thermal tick reconciles
    // the register (e.g. default NDIV 173 wrote duty 72 while capped NDIV 172 wants 71).
    let cur_vid_duty = match calibrated_vid_period_duty(eff_gpc, live_pwm0, cal) {
        Some((cand_period, cand_duty))
            if vid_pwm_matches_raw(live_pwm0, live_pwm1, cand_period, cand_duty) =>
        {
            cand_duty
        }
        _ => VID_DUTY_UNKNOWN,
    };
    let saved = SavedP0State {
        vid_pwm0,
        vid_pwm1,
        ldiv0,
        ldiv1,
        orig_ndiv,
        max_gpc_ndiv: eff_gpc,
        cur_gpc_ndiv: eff_gpc,
        cur_vid_duty,
        tier: ThermalTier::Full,
    };

    // Step 2: Set derived SYS/HUB LDIV to div-2.0 before raising fabric clocks above boot.
    if eff_sys > MIN_SAFE_GPC_NDIV {
        wr(regs, LDIV_0, P0_LDIV_VAL);
        wr(regs, LDIV_1, P0_LDIV_VAL);
    }

    // Step 3: Smoothly ramp XBAR, NVD, SYS, and GPC NAFLLs to effective P0 targets and
    // confirm all four domains via readback before returning `Boosted`.
    let targets = [eff_xbar, eff_nvd, eff_sys, eff_gpc];
    let (_, matched) = ramp_naflls_checked(regs, cur_ndiv, targets, orig_ndiv[3], &mut delay_us);
    if !matched {
        let _ = restore_gv100_p0(regs, saved, &mut delay_us);
        return P0BoostStatus::NafllNotReady(NAFLL_GPC);
    }

    P0BoostStatus::Boosted {
        saved,
        gpc_from_khz: ndiv_to_khz(orig_ndiv[3]),
        gpc_to_khz: ndiv_to_khz(eff_gpc),
        xbar_to_khz: ndiv_to_khz(eff_xbar),
    }
}

/// Raises GV100 voltage and smoothly ramps XBAR/NVD/SYS/GPC NAFLLs to P0 boost
/// using Tesla V100 default calibration.
#[inline(never)]
pub fn boost_gv100_p0<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    target_gpc_ndiv: u16,
    delay_us: D,
) -> P0BoostStatus {
    boost_gv100_p0_calibrated(
        regs,
        target_gpc_ndiv,
        P0RailCalibration::V100_DEFAULT,
        delay_us,
    )
}

/// Smoothly downclocks all four GV100 NAFLL domains (`XBAR`, `NVD`, `SYS` -> `555 MHz`,
/// `GPC` -> `idle_gpc_ndiv` in `[MIN_IDLE_GPC_NDIV..=MIN_SAFE_GPC_NDIV]`) for P8 low-power
/// idle (`#397`). Callers should lower LOGIC rail voltage AFTER this returns `true`, and
/// raise voltage back BEFORE calling `boost_gv100_p0` on wake.
#[inline(never)]
pub fn set_gv100_idle_clocks<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    state: &mut SavedP0State,
    idle_gpc_ndiv: u16,
    mut delay_us: D,
) -> bool {
    if !(MIN_IDLE_GPC_NDIV..=MIN_SAFE_GPC_NDIV).contains(&idle_gpc_ndiv) {
        return false;
    }
    if rd(regs, PMC_BOOT_0) != BOOT0_GV100 {
        return false;
    }
    let mut cur_ndiv = [0u16; 4];
    let mut i = 0usize;
    while i < 4 {
        let ctrl = rd(regs, NAFLLS[i] + NAFLL_OFF_CTRL);
        if is_bus_error(ctrl) || (ctrl & NAFLL_LOCKED_MASK) != NAFLL_LOCKED_MASK {
            return false;
        }
        let req = rd(regs, NAFLLS[i] + NAFLL_OFF_SW_FREQ_REQ);
        if is_bus_error(req) {
            return false;
        }
        cur_ndiv[i] = ((req >> 4) & 0x1ff) as u16;
        i += 1;
    }
    let targets = [
        MIN_SAFE_GPC_NDIV,
        MIN_SAFE_GPC_NDIV,
        MIN_SAFE_GPC_NDIV,
        idle_gpc_ndiv,
    ];
    if !ramp_naflls(regs, cur_ndiv, targets, &mut delay_us) {
        return false;
    }
    let mut verify = 0usize;
    while verify < 4 {
        let req = rd(regs, NAFLLS[verify] + NAFLL_OFF_SW_FREQ_REQ);
        if is_bus_error(req) || ((req >> 4) & 0x1ff) as u16 != targets[verify] {
            return false;
        }
        verify += 1;
    }
    state.cur_gpc_ndiv = idle_gpc_ndiv;
    true
}

/// Computes the maximum `[XBAR, NVD, SYS, GPC]` NAFLL NDIVs backed by `rail_uv` under `cal`.
///
/// Returns `None` if `rail_uv` cannot be classified (`RailCap::Unknown`).
#[inline]
pub const fn domain_ndiv_caps_for_rail_uv(
    rail_uv: u32,
    cal: P0RailCalibration,
) -> Option<[u16; 4]> {
    match classify_boot_rail_cap_uv(Some(rail_uv)) {
        RailCap::Nominal => {
            let gpc_cap = match cal.vf_profile.max_gpc_ndiv_for_rail_uv(rail_uv) {
                Some(cap) if cap > BOOT_VOLT_MAX_GPC_NDIV => cap,
                _ => BOOT_VOLT_MAX_GPC_NDIV,
            };
            let [sx, sn, ss] = cal.slave_ndivs(gpc_cap);
            Some([sx, sn, ss, gpc_cap])
        }
        RailCap::Derated(cap) => {
            let [sx, sn, ss] = cal.slave_ndivs(cap);
            let x = if sx < cap { sx } else { cap };
            let n = if sn < cap { sn } else { cap };
            let s = if ss < cap { ss } else { cap };
            Some([x, n, s, cap])
        }
        RailCap::Unknown => None,
    }
}

/// Reads back all four live GV100 NAFLL registers (`XBAR`, `NVD`, `SYS`, `GPC`) and returns
/// `true` iff every domain reads cleanly (no bus error), `target_rail_uv` satisfies `cal.vf_profile`
/// for live GPC, and every domain sits at or below the maximum NDIVs backed by `target_rail_uv`
/// (and at or below `max_gpc_ndiv` + its calibrated slave targets when provided).
#[inline(never)]
pub fn live_naflls_safe_for_rail_uv<R: RegisterIo>(
    regs: &mut R,
    target_rail_uv: u32,
    cal: P0RailCalibration,
    max_gpc_ndiv: Option<u16>,
) -> bool {
    let Some(rail_caps) = domain_ndiv_caps_for_rail_uv(target_rail_uv, cal) else {
        return false;
    };
    let Some(live) = read_live_nafll_ndivs(regs) else {
        return false;
    };
    if !cal.vf_profile.rail_supports_ndiv(target_rail_uv, live[3]) {
        return false;
    }
    let target_caps = match max_gpc_ndiv {
        Some(gpc) => {
            let [sx, sn, ss] = cal.slave_ndivs(gpc);
            [
                rail_caps[0].min(sx),
                rail_caps[1].min(sn),
                rail_caps[2].min(ss),
                rail_caps[3].min(gpc),
            ]
        }
        None => rail_caps,
    };
    let mut i = 0usize;
    while i < 4 {
        if live[i] > target_caps[i] {
            return false;
        }
        i += 1;
    }
    true
}

fn read_live_nafll_ndivs<R: RegisterIo>(regs: &mut R) -> Option<[u16; 4]> {
    let mut live = [0u16; 4];
    let mut i = 0usize;
    while i < 4 {
        let cur = rd(regs, NAFLLS[i] + NAFLL_OFF_SW_FREQ_REQ);
        if is_bus_error(cur) {
            return None;
        }
        live[i] = ((cur & NAFLL_NDIV_MASK) >> 4) as u16;
        i += 1;
    }
    Some(live)
}

fn ramp_naflls_checked<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    from: [u16; 4],
    to: [u16; 4],
    fallback_gpc: u16,
    delay_us: &mut D,
) -> (u16, bool) {
    if ramp_naflls(regs, from, to, delay_us) {
        if let Some(live) = read_live_nafll_ndivs(regs) {
            let mut matched = true;
            let mut i = 0usize;
            while i < 4 {
                if live[i] != to[i] {
                    matched = false;
                    break;
                }
                i += 1;
            }
            return (live[3], matched);
        }
    }
    let live = rd(regs, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ);
    let reached = if is_bus_error(live) {
        fallback_gpc
    } else {
        ((live & NAFLL_NDIV_MASK) >> 4) as u16
    };
    (reached, false)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_thermal_vid_pwm<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    state: &mut SavedP0State,
    cal: P0RailCalibration,
    next_ndiv: u16,
    next_period: u32,
    next_duty: u32,
    require_supported: bool,
    keep_slave_dirty: bool,
    delay_us: &mut D,
) -> bool {
    match write_vid_pwm(regs, next_period, next_duty, delay_us) {
        VidWriteResult::Applied => {
            delay_us(VR_SETTLE_US);
            if require_supported && !live_rail_supports_ndiv_calibrated(regs, next_ndiv, cal) {
                state.cur_vid_duty = VID_DUTY_UNKNOWN;
                return false;
            }
            state.set_vid_duty(next_duty, keep_slave_dirty);
            true
        }
        VidWriteResult::Unchanged => {
            if require_supported && !live_rail_supports_ndiv_calibrated(regs, next_ndiv, cal) {
                state.cur_vid_duty = VID_DUTY_UNKNOWN;
                return false;
            }
            let obs = observed_vid_duty_if_matched(regs, next_period, next_duty);
            if obs == VID_DUTY_UNKNOWN {
                state.cur_vid_duty = VID_DUTY_UNKNOWN;
            } else {
                state.set_vid_duty(obs, keep_slave_dirty);
            }
            true
        }
        VidWriteResult::PreWriteFailed => !require_supported,
        VidWriteResult::PostWriteAmbiguous => {
            state.cur_vid_duty = VID_DUTY_UNKNOWN;
            !require_supported
        }
    }
}
/// 1 Hz dynamic thermal guard with explicit VBIOS PWM calibration.
#[inline(never)]
pub fn thermal_tick_gv100_p0_calibrated<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    state: &mut SavedP0State,
    cal: P0RailCalibration,
    mut delay_us: D,
) -> Option<(u32, u32)> {
    let raw = rd(regs, THERM_TEMP_C);
    if is_bus_error(raw) {
        return None;
    }
    let temp_c = raw & 0x1ff;
    let next_tier = match state.tier {
        ThermalTier::Full => {
            if temp_c >= TEMP_HOT_ENTER_C {
                ThermalTier::Hot
            } else if temp_c >= TEMP_WARM_ENTER_C {
                ThermalTier::Warm
            } else {
                ThermalTier::Full
            }
        }
        ThermalTier::Warm => {
            if temp_c >= TEMP_HOT_ENTER_C {
                ThermalTier::Hot
            } else if temp_c <= TEMP_WARM_EXIT_C {
                ThermalTier::Full
            } else {
                ThermalTier::Warm
            }
        }
        ThermalTier::Hot => {
            if temp_c <= TEMP_WARM_EXIT_C {
                ThermalTier::Full
            } else if temp_c <= TEMP_HOT_EXIT_C {
                ThermalTier::Warm
            } else {
                ThermalTier::Hot
            }
        }
    };
    let next_ndiv = match next_tier {
        ThermalTier::Full => state.max_gpc_ndiv,
        ThermalTier::Warm => state.max_gpc_ndiv.min(WARM_GPC_NDIV),
        ThermalTier::Hot => state.max_gpc_ndiv.min(HOT_GPC_NDIV),
    };
    let live_pwm0 = {
        let p = rd(regs, VID0_PWM_0);
        if is_bus_error(p) {
            state.vid_pwm0
        } else {
            p
        }
    };
    let candidate_vid = calibrated_vid_period_duty(next_ndiv, live_pwm0, cal);
    let volt_synced = match candidate_vid {
        Some((_, next_duty)) => state.known_vid_duty() == Some(next_duty),
        None => true,
    };
    let slaves_dirty = cal.has_slave_ratios() && state.slave_clocks_dirty();
    if next_tier == state.tier && state.cur_gpc_ndiv == next_ndiv && volt_synced && !slaves_dirty {
        return None;
    }
    if !cal.has_slave_ratios() {
        if next_ndiv > state.cur_gpc_ndiv {
            // Raising clock: raise voltage FIRST (and always reprogram when voltage is unknown),
            // wait VR settle, then ramp clock UP. Require the post-write live rail to support
            // `next_ndiv` for both `Applied` and `Unchanged` outcomes.
            let (next_period, next_duty) = candidate_vid?;
            if !volt_synced {
                if !reconcile_thermal_vid_pwm(
                    regs,
                    state,
                    cal,
                    next_ndiv,
                    next_period,
                    next_duty,
                    true,
                    false,
                    &mut delay_us,
                ) {
                    return None;
                }
            } else if !live_rail_supports_ndiv_calibrated(regs, next_ndiv, cal) {
                state.cur_vid_duty = VID_DUTY_UNKNOWN;
                return None;
            }
            let (reached, ok) = ramp_single_gpc(regs, state.cur_gpc_ndiv, next_ndiv, &mut delay_us);
            state.cur_gpc_ndiv = reached;
            if !ok {
                return None;
            }
        } else if next_ndiv < state.cur_gpc_ndiv {
            // Lowering clock: read live GPC NDIV first so a retry after an unreadable post-ramp
            // check never starts from a higher stale `state.cur_gpc_ndiv` (which could step UP
            // above the live clock). If live readback fails, defer without clock writes or PWM drops.
            let live_before = read_gv100_gpc_nafll_ndiv(regs)?;
            if live_before > next_ndiv {
                let (_reached, ok) = ramp_single_gpc(regs, live_before, next_ndiv, &mut delay_us);
                let live_after = read_gv100_gpc_nafll_ndiv(regs);
                if !ok || live_after != Some(next_ndiv) {
                    if let Some(live) = live_after {
                        if live > next_ndiv && live <= MAX_WORKSTATION_GPC_NDIV {
                            state.cur_gpc_ndiv = live;
                        }
                    }
                    return None;
                }
                state.cur_gpc_ndiv = next_ndiv;
            } else {
                // Hardware is already at or below `next_ndiv`: skip clock writes, sync cache to
                // the confirmed live NDIV, and continue through the PWM update path.
                state.cur_gpc_ndiv = live_before;
            }
            if !volt_synced {
                if let Some((next_period, next_duty)) = candidate_vid {
                    let _ = reconcile_thermal_vid_pwm(
                        regs,
                        state,
                        cal,
                        next_ndiv,
                        next_period,
                        next_duty,
                        false,
                        false,
                        &mut delay_us,
                    );
                }
            }
        } else if !volt_synced {
            // Clock already matches target NDIV, but a previous voltage write failed or
            // became ambiguous: reconcile VID PWM on this tick without changing clocks.
            if let Some((next_period, next_duty)) = candidate_vid {
                let _ = reconcile_thermal_vid_pwm(
                    regs,
                    state,
                    cal,
                    next_ndiv,
                    next_period,
                    next_duty,
                    false,
                    false,
                    &mut delay_us,
                );
            }
            if next_tier == state.tier {
                return None;
            }
        }
    } else {
        // Multi-domain workstation thermal ramp: inspect all four live NAFLLs so any
        // partially updated slave clock (e.g. XBAR left high after an earlier failed ramp)
        // is reconciled before lowering voltage or exiting the tick.
        let mut live = read_live_nafll_ndivs(regs)?;
        let [sx, sn, ss] = cal.slave_ndivs(next_ndiv);
        let target = [sx, sn, ss, next_ndiv];
        let any_down = live[0] > target[0]
            || live[1] > target[1]
            || live[2] > target[2]
            || live[3] > target[3];
        let any_up = live[0] < target[0]
            || live[1] < target[1]
            || live[2] < target[2]
            || live[3] < target[3];
        if any_down {
            let down_target = [
                live[0].min(target[0]),
                live[1].min(target[1]),
                live[2].min(target[2]),
                live[3].min(target[3]),
            ];
            let (reached, ok) =
                ramp_naflls_checked(regs, live, down_target, state.cur_gpc_ndiv, &mut delay_us);
            state.cur_gpc_ndiv = reached;
            if !ok {
                state.mark_slave_clocks_dirty();
                return None;
            }
            live = down_target;
        }
        if any_up {
            let Some((next_period, next_duty)) = candidate_vid else {
                state.mark_slave_clocks_dirty();
                return None;
            };
            if !volt_synced {
                if !reconcile_thermal_vid_pwm(
                    regs,
                    state,
                    cal,
                    next_ndiv,
                    next_period,
                    next_duty,
                    true,
                    true,
                    &mut delay_us,
                ) {
                    state.mark_slave_clocks_dirty();
                    return None;
                }
            } else if !live_rail_supports_ndiv_calibrated(regs, next_ndiv, cal) {
                state.cur_vid_duty = VID_DUTY_UNKNOWN;
                return None;
            }
            let (reached, ok) =
                ramp_naflls_checked(regs, live, target, state.cur_gpc_ndiv, &mut delay_us);
            state.cur_gpc_ndiv = reached;
            if !ok {
                state.mark_slave_clocks_dirty();
                return None;
            }
            state.clear_slave_clocks_dirty();
        } else {
            state.clear_slave_clocks_dirty();
            state.cur_gpc_ndiv = next_ndiv;
            if !volt_synced {
                if let Some((next_period, next_duty)) = candidate_vid {
                    let _ = reconcile_thermal_vid_pwm(
                        regs,
                        state,
                        cal,
                        next_ndiv,
                        next_period,
                        next_duty,
                        false,
                        false,
                        &mut delay_us,
                    );
                }
            }
            if next_tier == state.tier && !any_down {
                return None;
            }
        }
    }
    state.tier = next_tier;
    Some((temp_c, ndiv_to_khz(state.cur_gpc_ndiv)))
}

/// 1 Hz dynamic thermal guard using Tesla V100 default calibration.
#[inline(never)]
pub fn thermal_tick_gv100_p0<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    state: &mut SavedP0State,
    delay_us: D,
) -> Option<(u32, u32)> {
    thermal_tick_gv100_p0_calibrated(regs, state, P0RailCalibration::V100_DEFAULT, delay_us)
}

/// Shared Phase 3 upward NAFLL ramp and final 4-domain readback confirmation.
fn ramp_naflls_up_and_confirm<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    cur: &mut [u16; 4],
    failed: &mut [bool; 4],
    do_ramp: bool,
    delay_us: &mut D,
) -> bool {
    if do_ramp {
        loop {
            let mut any_moved = false;
            let mut idx = 0usize;
            while idx < 4 {
                if !failed[idx] && cur[idx] < saved.orig_ndiv[idx] {
                    let next = cur[idx]
                        .saturating_add(RAMP_STEP_NDIV)
                        .min(saved.orig_ndiv[idx]);
                    if !write_nafll_ndiv(regs, NAFLLS[idx], next) {
                        failed[idx] = true;
                    } else {
                        cur[idx] = next;
                        any_moved = true;
                    }
                }
                idx += 1;
            }
            if !any_moved {
                break;
            }
            delay_us(RAMP_DELAY_US);
        }
    }

    // Read back all four NAFLL domains before reporting `Restored` so a silently ignored
    // store in Phase 1 or Phase 3 cannot discard the baseline prematurely.
    let mut naflls_confirmed = !failed[0] && !failed[1] && !failed[2] && !failed[3];
    if naflls_confirmed {
        let mut idx = 0usize;
        while idx < 4 {
            let req = rd(regs, NAFLLS[idx] + NAFLL_OFF_SW_FREQ_REQ);
            if is_bus_error(req) || (((req >> 4) & 0x1ff) as u16) != saved.orig_ndiv[idx] {
                naflls_confirmed = false;
                break;
            }
            idx += 1;
        }
    }
    naflls_confirmed
}

/// Lowers any GV100 NAFLL domain currently above `saved.orig_ndiv` down to `saved.orig_ndiv`
/// and confirms via readback that all four domains sit at `<= saved.orig_ndiv`.
///
/// Used both as Phase 1 of [`restore_gv100_p0_with_options`] and before PMU Level-3 voltage
/// rollback so `VID0_PWM` is never lowered while any NAFLL domain is still boosted above boot clocks.
#[inline(never)]
pub fn lower_gv100_p0_clocks_to_baseline<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    delay_us: &mut D,
) -> ([u16; 4], [bool; 4]) {
    if rd(regs, PMC_BOOT_0) != BOOT0_GV100 {
        return ([0u16; 4], [true; 4]);
    }
    let mut cur = [0u16; 4];
    let mut cur_known = [false; 4];
    let mut i = 0usize;
    while i < 4 {
        let req = rd(regs, NAFLLS[i] + NAFLL_OFF_SW_FREQ_REQ);
        if !is_bus_error(req) {
            cur[i] = ((req >> 4) & 0x1ff) as u16;
            cur_known[i] = true;
        }
        i += 1;
    }

    // Lower any clocks above `saved.orig_ndiv` FIRST before changing voltage;
    // continue ramping readable domains even if one NAFLL domain hits a bus error so
    // partial clock/LDIV teardown still completes while keeping the voltage-drop guard intact.
    let mut failed = [false; 4];
    loop {
        let mut any_moved = false;
        let mut idx = 0usize;
        while idx < 4 {
            if failed[idx] {
                idx += 1;
                continue;
            }
            if !cur_known[idx] {
                let req = rd(regs, NAFLLS[idx] + NAFLL_OFF_SW_FREQ_REQ);
                if is_bus_error(req) {
                    failed[idx] = true;
                    idx += 1;
                    continue;
                }
                cur[idx] = ((req >> 4) & 0x1ff) as u16;
                cur_known[idx] = true;
            }
            if cur[idx] > saved.orig_ndiv[idx] {
                let next = cur[idx]
                    .saturating_sub(RAMP_STEP_NDIV)
                    .max(saved.orig_ndiv[idx]);
                if !write_nafll_ndiv(regs, NAFLLS[idx], next) {
                    failed[idx] = true;
                } else {
                    cur[idx] = next;
                    any_moved = true;
                }
            }
            idx += 1;
        }
        if !any_moved {
            break;
        }
        delay_us(RAMP_DELAY_US);
    }

    // Confirm every non-failed domain actually reads back <= saved.orig_ndiv before Phase 2
    // lowers LDIVs or VID0_PWM so a silently dropped NAFLL down-ramp store cannot undervolt it.
    let mut idx = 0usize;
    while idx < 4 {
        if !failed[idx] {
            let req = rd(regs, NAFLLS[idx] + NAFLL_OFF_SW_FREQ_REQ);
            if is_bus_error(req) {
                failed[idx] = true;
            } else {
                let live = ((req >> 4) & 0x1ff) as u16;
                cur[idx] = live;
                if live > saved.orig_ndiv[idx] {
                    failed[idx] = true;
                }
            }
        }
        idx += 1;
    }
    (cur, failed)
}

/// Restores GV100 NAFLL clocks, derived LDIVs, and boot core voltage in voltage-safe order:
///
/// 1. Ramp DOWN any NAFLL domain above `saved.orig_ndiv` before changing voltage or LDIVs.
/// 2. Restore derived LDIVs (when SYS ramped cleanly) and `VID0_PWM` (when every domain ramped
///    cleanly), confirming via readback that `VID0_PWM_0/1` hold `saved.vid_pwm0/1` with the
///    trigger clear (including when the saved values are already in place), then settle
///    `VR_SETTLE_US`.
/// 3. Only after both LDIVs and `VID0_PWM` are confirmed restored, ramp UP any NAFLL domain
///    sitting below `saved.orig_ndiv` (for example after a failed downclock attempt or idle
///    P-state).
///
/// When `pmu_owns_vid` is `true` and `write_vid_pwm` returns `Unchanged` (PRIV-locked rail),
/// returns [`P0RestoreOutcome::Restored`] if all domains are already at `saved.orig_ndiv`, or
/// [`P0RestoreOutcome::ReadyForPmuVoltHandoff`] if all domains are confirmed `<= saved.orig_ndiv`
/// and LDIVs match `saved` so PMU VOLT can restore the original rail before
/// [`finish_gv100_p0_phase3_for_rail`] completes the upward clock ramp.
#[inline(never)]
pub fn restore_gv100_p0_with_options<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    pmu_owns_vid: bool,
    mut delay_us: D,
) -> P0RestoreOutcome {
    if rd(regs, PMC_BOOT_0) != BOOT0_GV100 {
        return P0RestoreOutcome::Incomplete;
    }
    let (mut cur, mut failed) = lower_gv100_p0_clocks_to_baseline(regs, saved, &mut delay_us);

    // Phase 2: Restore LDIVs (only if SYS reached <= orig_ndiv[2], confirming via readback)
    // and VID0_PWM (only if every domain is confirmed <= orig_ndiv and readback verifies the
    // saved period and duty with the trigger bit clear).
    let ldiv_restored = if !failed[2] {
        let ok0 = !is_bus_error(saved.ldiv0)
            && regs.write32(LDIV_0, saved.ldiv0).is_ok()
            && rd(regs, LDIV_0) == saved.ldiv0;
        let ok1 = !is_bus_error(saved.ldiv1)
            && regs.write32(LDIV_1, saved.ldiv1).is_ok()
            && rd(regs, LDIV_1) == saved.ldiv1;
        ok0 && ok1
    } else {
        false
    };
    let all_naflls_at_or_below = !failed[0] && !failed[1] && !failed[2] && !failed[3];
    let needs_phase3_raise = all_naflls_at_or_below
        && (cur[0] < saved.orig_ndiv[0]
            || cur[1] < saved.orig_ndiv[1]
            || cur[2] < saved.orig_ndiv[2]
            || cur[3] < saved.orig_ndiv[3]);
    let vid_restored = if all_naflls_at_or_below {
        match write_vid_pwm(regs, saved.vid_pwm0, saved.vid_pwm1, &mut delay_us) {
            VidWriteResult::Applied => {
                delay_us(VR_SETTLE_US);
                true
            }
            // When PMU VOLT owns PRIV-locked `VID0_PWM`, clocks are already confirmed
            // `<= saved.orig_ndiv` and LDIVs match `saved`: hand off immediately to PMU VOLT
            // rollback. If any domain sits below `saved.orig_ndiv`, return
            // `ReadyForPmuVoltHandoff` so the caller retains `saved` and runs
            // `finish_gv100_p0_phase3_for_rail` only after PMU confirms the restored rail.
            VidWriteResult::Unchanged if pmu_owns_vid => {
                if needs_phase3_raise {
                    return if ldiv_restored {
                        P0RestoreOutcome::ReadyForPmuVoltHandoff
                    } else {
                        P0RestoreOutcome::Incomplete
                    };
                }
                true
            }
            _ => false,
        }
    } else {
        false
    };

    // Phase 3: Only after both LDIVs and `saved.vid_pwm` are confirmed restored and settled,
    // ramp UP any domain sitting below `saved.orig_ndiv` so clocks never exceed the live rail.
    let naflls_confirmed = ramp_naflls_up_and_confirm(
        regs,
        saved,
        &mut cur,
        &mut failed,
        vid_restored && ldiv_restored,
        &mut delay_us,
    );

    if vid_restored && ldiv_restored && naflls_confirmed {
        P0RestoreOutcome::Restored
    } else {
        P0RestoreOutcome::Incomplete
    }
}

/// Completes Phase 3 upward NAFLL restoration using `cal`'s V/F profile and slave fabric
/// ratios after PMU VOLT has restored and verified the original rail (`verified_rail_uv`)
/// following [`P0RestoreOutcome::ReadyForPmuVoltHandoff`].
///
/// Only ramps domains sitting below `saved.orig_ndiv` upward when `verified_rail_uv` backs
/// every required domain target under `cal` and both LDIVs still match `saved`, returning
/// [`P0RestoreOutcome::Restored`] only once readback confirms all four NAFLLs equal
/// `saved.orig_ndiv`.
#[inline(never)]
pub fn finish_gv100_p0_phase3_for_rail_calibrated<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    verified_rail_uv: u32,
    cal: P0RailCalibration,
    mut delay_us: D,
) -> P0RestoreOutcome {
    if rd(regs, PMC_BOOT_0) != BOOT0_GV100
        || is_bus_error(saved.ldiv0)
        || is_bus_error(saved.ldiv1)
        || rd(regs, LDIV_0) != saved.ldiv0
        || rd(regs, LDIV_1) != saved.ldiv1
    {
        return P0RestoreOutcome::Incomplete;
    }
    let Some(domain_caps) = domain_ndiv_caps_for_rail_uv(verified_rail_uv, cal) else {
        return P0RestoreOutcome::Incomplete;
    };

    let mut cur = [0u16; 4];
    let mut failed = [false; 4];
    let mut idx = 0usize;
    while idx < 4 {
        let req = rd(regs, NAFLLS[idx] + NAFLL_OFF_SW_FREQ_REQ);
        if is_bus_error(req) {
            return P0RestoreOutcome::Incomplete;
        }
        let live = ((req >> 4) & 0x1ff) as u16;
        if live > saved.orig_ndiv[idx] {
            return P0RestoreOutcome::Incomplete;
        }
        if live < saved.orig_ndiv[idx] && saved.orig_ndiv[idx] > domain_caps[idx] {
            return P0RestoreOutcome::Incomplete;
        }
        cur[idx] = live;
        idx += 1;
    }

    if ramp_naflls_up_and_confirm(regs, saved, &mut cur, &mut failed, true, &mut delay_us) {
        P0RestoreOutcome::Restored
    } else {
        P0RestoreOutcome::Incomplete
    }
}

/// Completes Phase 3 upward NAFLL restoration using Tesla V100 default calibration after PMU
/// VOLT has restored and verified the original rail (`verified_rail_uv`).
#[inline(never)]
pub fn finish_gv100_p0_phase3_for_rail<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    verified_rail_uv: u32,
    delay_us: D,
) -> P0RestoreOutcome {
    finish_gv100_p0_phase3_for_rail_calibrated(
        regs,
        saved,
        verified_rail_uv,
        P0RailCalibration::V100_DEFAULT,
        delay_us,
    )
}

/// Persisted Phase 3 GV100 P0 clock recovery state recorded after PMU VOLT confirms
/// restoration of the original rail and before the pending PMU VOLT record is cleared.
///
/// Later retries verify the live rail and call [`finish_gv100_p0_phase3_for_rail_calibrated`]
/// (using `rail_cal`, or [`P0RailCalibration::V100_DEFAULT`] when `None`) instead of replaying
/// `restore_gv100_p0` against a post-raise `SavedP0State::vid_pwm` snapshot on PRIV-locked
/// hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingP0Phase3 {
    pub rail_uv: u32,
    pub expected_pwm: Option<(u32, u32)>,
    pub rail_cal: Option<P0RailCalibration>,
}

/// Reads live `VID0_PWM_0`/`VID0_PWM_1` from BAR0, returning `Some((period, duty))`
/// (`[11:0]` of each register) only when neither read faults, the PWM trigger bit is clear,
/// and `period` is valid (`period > 0 && duty <= period`).
pub fn capture_live_vid_pwm<R: RegisterIo>(regs: &mut R) -> Option<(u32, u32)> {
    let p0 = rd(regs, VID0_PWM_0);
    let p1 = rd(regs, VID0_PWM_1);
    if is_bus_error(p0) || is_bus_error(p1) || (p1 & VID_PWM_TRIGGER) != 0 {
        return None;
    }
    let period = p0 & 0x0fff;
    let duty = p1 & 0x0fff;
    if period == 0 || duty > period {
        return None;
    }
    Some((period, duty))
}

/// Retries Phase 3 upward NAFLL restoration using `cal`'s V/F profile and slave fabric
/// ratios when BAR0 `VID0_PWM_0`/`VID0_PWM_1` read back matching `phase3.expected_pwm`
/// with the trigger bit clear.
///
/// Fails closed with [`P0RestoreOutcome::Incomplete`] if `expected_pwm` is absent or the
/// live PWM registers fault or mismatch, leaving recovery pinned for a live PMU session.
#[inline(never)]
pub fn retry_gv100_p0_phase3_with_bar0_pwm_calibrated<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    phase3: PendingP0Phase3,
    cal: P0RailCalibration,
    delay_us: D,
) -> P0RestoreOutcome {
    let Some(expected) = phase3.expected_pwm else {
        return P0RestoreOutcome::Incomplete;
    };
    if capture_live_vid_pwm(regs) != Some(expected) {
        return P0RestoreOutcome::Incomplete;
    }
    finish_gv100_p0_phase3_for_rail_calibrated(regs, saved, phase3.rail_uv, cal, delay_us)
}

/// Retries Phase 3 upward NAFLL restoration using `phase3.rail_cal` (or
/// [`P0RailCalibration::V100_DEFAULT`] when `None`) once BAR0 `VID0_PWM_0`/`VID0_PWM_1`
/// confirm `phase3.expected_pwm` with the trigger bit clear.
#[inline(never)]
pub fn retry_gv100_p0_phase3_with_bar0_pwm<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    phase3: PendingP0Phase3,
    delay_us: D,
) -> P0RestoreOutcome {
    retry_gv100_p0_phase3_with_bar0_pwm_calibrated(
        regs,
        saved,
        phase3,
        phase3.rail_cal.unwrap_or(P0RailCalibration::V100_DEFAULT),
        delay_us,
    )
}

/// Restores GV100 NAFLL clocks, LDIVs, and `VID0_PWM` to `saved`.
#[inline(never)]
pub fn restore_gv100_p0<R: RegisterIo, D: FnMut(u32)>(
    regs: &mut R,
    saved: SavedP0State,
    delay_us: D,
) -> P0RestoreOutcome {
    restore_gv100_p0_with_options(regs, saved, false, delay_us)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::test_mmio::MockBar0;
    use nv_rs_abi::NvStatus;
    extern crate std;
    use std::collections::BTreeMap;

    fn mock_gv100_bar0(boot0: u32) -> MockBar0 {
        let mut bar0 = MockBar0::new();
        bar0.set(PMC_BOOT_0, boot0)
            .set(VID0_PWM_0, 0x0000_0360)
            .set(VID0_PWM_1, 0x0000_0000)
            .set(THERM_TEMP_C, 38)
            .set(LDIV_0, 0x8710_0001)
            .set(LDIV_1, 0x8710_0001)
            .set_w1c(VID0_PWM_1, VID_PWM_TRIGGER);
        for &base in &NAFLLS {
            bar0.set(base + NAFLL_OFF_CTRL, 0x0001_0001)
                .set(base + NAFLL_OFF_DEBUG2, 0x0000_4a20)
                .set(base + NAFLL_OFF_SW_FREQ_REQ, 0x3020_04ac);
        }
        bar0
    }

    struct MockGv100 {
        regs: BTreeMap<u32, u32>,
    }

    impl MockGv100 {
        fn new(boot0: u32) -> Self {
            let mut regs = BTreeMap::new();
            regs.insert(PMC_BOOT_0, boot0);
            regs.insert(VID0_PWM_0, 0x0000_0360);
            regs.insert(VID0_PWM_1, 0x0000_0000);
            regs.insert(THERM_TEMP_C, 38);
            regs.insert(LDIV_0, 0x8710_0001);
            regs.insert(LDIV_1, 0x8710_0001);
            for &base in &NAFLLS {
                regs.insert(base + NAFLL_OFF_CTRL, 0x0001_0001);
                regs.insert(base + NAFLL_OFF_DEBUG2, 0x0000_4a20);
                regs.insert(base + NAFLL_OFF_SW_FREQ_REQ, 0x3020_04ac);
            }
            Self { regs }
        }
    }

    impl RegisterIo for MockGv100 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(*self.regs.get(&offset).unwrap_or(&0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let stored = if offset == VID0_PWM_1 {
                value & !VID_PWM_TRIGGER
            } else {
                value
            };
            self.regs.insert(offset, stored);
            Ok(())
        }
    }

    #[test]
    fn p0_gpc_request_is_capped_at_boot_voltage_and_reported() {
        // Issue #367: `v100_p0_gpc_ndiv=204` with the LOGIC rail at boot voltage is
        // applied as 172 (1290 MHz); the caller must be told so it can log it.
        assert_eq!(ndiv_to_khz(BOOT_VOLT_MAX_GPC_NDIV), 1_290_000);
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(204, false), (172, true));
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(190, false), (172, true));
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(173, false), (172, true));
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(511, false), (172, true));
        // At or below the cap, and 0 (leave the boot clock), pass through unreported.
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(172, false), (172, false));
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(160, false), (160, false));
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(0, false), (0, false));
        // A raised rail lifts the cap.
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(204, true), (204, false));
        assert_eq!(clamp_p0_gpc_ndiv_for_volt(190, true), (190, false));
    }

    fn never_write(_: u16) -> bool {
        panic!("no clock write expected");
    }

    #[test]
    fn p0_gpc_initial_capped_boost_is_reported_once_and_ticks_do_not_repeat_it() {
        let mut notice = P0GpcClampNotice::new();
        // Bring-up: nothing applied yet, request 204 at boot voltage, boost succeeds.
        let mut wrote = 0u16;
        let step = notice.retune(204, false, 0, false, |ndiv| {
            wrote = ndiv;
            true
        });
        assert_eq!(wrote, 172);
        assert_eq!(
            step,
            P0GpcRetune {
                target: 172,
                applied: 172,
                retuned: true,
                report_clamp: true
            }
        );
        // Governor ticks re-reading the same request: no write, no second report.
        for _ in 0..3 {
            let step = notice.retune(204, false, 172, true, never_write);
            assert_eq!(
                step,
                P0GpcRetune {
                    target: 172,
                    applied: 172,
                    retuned: false,
                    report_clamp: false
                }
            );
        }
        // A different capped request maps to the clock already applied: no write, one
        // report for the new request, then quiet again.
        assert!(
            notice
                .retune(190, false, 172, true, never_write)
                .report_clamp
        );
        assert!(
            !notice
                .retune(190, false, 172, true, never_write)
                .report_clamp
        );
        // An honoured request is not reported and clears the memory.
        let step = notice.retune(160, false, 172, true, |ndiv| ndiv == 160);
        assert_eq!(
            (step.applied, step.retuned, step.report_clamp),
            (160, true, false)
        );
        let step = notice.retune(190, false, 160, true, |ndiv| ndiv == 172);
        assert_eq!(
            (step.applied, step.retuned, step.report_clamp),
            (172, true, true)
        );
    }

    #[test]
    fn p0_gpc_failed_retune_is_not_reported_as_applied() {
        let mut notice = P0GpcClampNotice::new();
        // Boost active at an honoured 160 (1200 MHz).
        let step = notice.retune(160, false, 0, false, |_| true);
        assert_eq!((step.applied, step.report_clamp), (160, false));
        // sysfs write of 204: capped to 172, but the clock write fails
        // (`P0BoostStatus::NafllNotReady`). 160 stays applied; nothing may claim 172.
        let step = notice.retune(204, false, 160, true, |_| false);
        assert_eq!(
            step,
            P0GpcRetune {
                target: 172,
                applied: 160,
                retuned: false,
                report_clamp: false
            }
        );
        // The next tick retries; once the write succeeds the cap is reported, once.
        let step = notice.retune(204, false, 160, true, |_| true);
        assert_eq!(
            (step.applied, step.retuned, step.report_clamp),
            (172, true, true)
        );
        assert!(
            !notice
                .retune(204, false, 172, true, never_write)
                .report_clamp
        );
    }

    #[test]
    fn p0_gpc_skipped_retune_notice_names_the_live_clock() {
        let mut notice = P0GpcClampNotice::new();
        // Request 190 at boot voltage: boosted to the cap and reported.
        let step = notice.retune(190, false, 0, false, |ndiv| ndiv == 172);
        assert!(step.report_clamp);
        // A successful write names what was written, whatever the stale live value is.
        assert_eq!(step.notice_ndiv(None), 172);
        assert_eq!(step.notice_ndiv(Some(74)), 172);
        // A hot thermal tick lowers the hardware clock to HOT_GPC_NDIV (160); only the
        // live state changes, the retune baseline stays 172. The request then becomes 204.
        let step = notice.retune(204, false, 172, true, never_write);
        // The write decision still uses the retune target: no write back up to the cap.
        assert_eq!(
            step,
            P0GpcRetune {
                target: 172,
                applied: 172,
                retuned: false,
                report_clamp: true
            }
        );
        // The notice must name the clock that is in effect, 160, not the baseline 172.
        assert_eq!(step.notice_ndiv(Some(HOT_GPC_NDIV)), 160);
        // With the live clock at the cap, or no live state, it names the baseline.
        assert_eq!(step.notice_ndiv(Some(172)), 172);
        assert_eq!(step.notice_ndiv(None), 172);
    }

    #[test]
    fn p0_gpc_skipped_retune_notice_names_the_idle_clock() {
        use crate::gpu::pmu_pmgr::{IdlePstateGovernor, IdlePstateMode};
        // Same sequence as the governor tick in kernel/pmu_bringup.rs: retune, then the
        // idle governor writing through boost_gv100_p0 and updating the live state.
        let mut gpu = MockGv100::new(BOOT0_GV100);
        let mut notice = P0GpcClampNotice::new();
        let mut p0_restore = None;
        let step = notice.retune(190, false, 0, false, |ndiv| {
            match boost_gv100_p0(&mut gpu, ndiv, |_| {}) {
                P0BoostStatus::Boosted { saved, .. } => {
                    p0_restore = Some(saved);
                    true
                }
                _ => false,
            }
        });
        assert!(step.report_clamp);
        let applied_gpc_ndiv = step.applied;
        assert_eq!(applied_gpc_ndiv, 172);
        let mut idle_gov = IdlePstateGovernor::new();
        let mut idle_tick =
            |gpu: &mut MockGv100, st: &mut Option<SavedP0State>, util: u32, idle_ndiv: u16| {
                idle_gov.tick_tracking_live_ndiv(
                    true,
                    1,
                    util,
                    false,
                    idle_ndiv,
                    applied_gpc_ndiv,
                    st.as_mut().map(|st| &mut st.cur_gpc_ndiv),
                    |_, ndiv| {
                        matches!(
                            boost_gv100_p0(gpu, ndiv, |_| {}),
                            P0BoostStatus::Boosted { .. }
                        )
                    },
                )
            };
        let live_gpc =
            |gpu: &mut MockGv100| (rd(gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff;
        // One idle second: the governor enters LowPower and writes the idle floor.
        assert_eq!(
            idle_tick(&mut gpu, &mut p0_restore, 0, MIN_SAFE_GPC_NDIV),
            Some(IdlePstateMode::LowPower)
        );
        assert_eq!(live_gpc(&mut gpu), u32::from(MIN_SAFE_GPC_NDIV));
        // Request 190 -> 204 while idle: the retune write is skipped (baseline 172), and
        // the notice names the idle clock in effect, not the baseline.
        let step = notice.retune(204, false, applied_gpc_ndiv, true, never_write);
        assert!(step.report_clamp && !step.retuned && step.applied == 172);
        let live = p0_restore.as_ref().map(|st| st.cur_gpc_ndiv);
        assert_eq!(step.notice_ndiv(live), MIN_SAFE_GPC_NDIV);
        // The idle clock changes while already idle: the next notice names the new one.
        assert_eq!(idle_tick(&mut gpu, &mut p0_restore, 0, 80), None);
        assert_eq!(live_gpc(&mut gpu), 80);
        let step = notice.retune(190, false, applied_gpc_ndiv, true, never_write);
        let live = p0_restore.as_ref().map(|st| st.cur_gpc_ndiv);
        assert_eq!(step.notice_ndiv(live), 80);
        // Waking restores the active clock, and the notice follows it.
        assert_eq!(
            idle_tick(&mut gpu, &mut p0_restore, 50, 80),
            Some(IdlePstateMode::Active)
        );
        assert_eq!(live_gpc(&mut gpu), 172);
        let step = notice.retune(204, false, applied_gpc_ndiv, true, never_write);
        let live = p0_restore.as_ref().map(|st| st.cur_gpc_ndiv);
        assert_eq!(step.notice_ndiv(live), 172);
    }

    #[test]
    fn p0_gpc_clamp_is_not_reported_where_no_boost_took_effect() {
        // Bring-up boost failed (not a GV100, or NAFLL not ready).
        let mut notice = P0GpcClampNotice::new();
        let step = notice.retune(204, false, 0, false, |_| false);
        assert_eq!(
            (step.target, step.applied, step.report_clamp),
            (172, 0, false)
        );
        // The tick keeps the pre-existing bookkeeping (`applied` = bring-up target) with
        // no active boost: no write and no report.
        assert!(
            !notice
                .retune(204, false, 172, false, never_write)
                .report_clamp
        );
        // Request 0 (leave the boot clock) never writes and never reports.
        let mut off = P0GpcClampNotice::new();
        let step = off.retune(0, false, 0, false, never_write);
        assert_eq!(
            (step.target, step.retuned, step.report_clamp),
            (0, false, false)
        );
        // With the rail raised nothing is capped.
        let mut raised = P0GpcClampNotice::new();
        let step = raised.retune(204, true, 0, false, |ndiv| ndiv == 204);
        assert_eq!(
            (step.applied, step.retuned, step.report_clamp),
            (204, true, false)
        );
    }

    #[test]
    fn gv100_p0_boost_thermal_guard_and_restore() {
        let mut gpu = MockGv100::new(BOOT0_GV100);
        let st = boost_gv100_p0(&mut gpu, DEFAULT_P0_GPC_NDIV, |_| {});
        let mut saved = match st {
            P0BoostStatus::Boosted {
                saved,
                gpc_from_khz,
                gpc_to_khz,
                xbar_to_khz,
            } => {
                assert_eq!(gpc_from_khz, 555_000);
                assert_eq!(gpc_to_khz, 1_425_000);
                assert_eq!(xbar_to_khz, 1_380_000);
                saved
            }
            other => panic!("unexpected: {:?}", other),
        };
        assert_eq!(rd(&mut gpu, VID0_PWM_0), P0_VID_PERIOD);
        assert_eq!(rd(&mut gpu, VID0_PWM_1), vid_duty_for_ndiv(190));
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            190
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            184
        );

        // Cool (40 C): no change
        assert_eq!(thermal_tick_gv100_p0(&mut gpu, &mut saved, |_| {}), None);
        // Warm (76 C): step down to 1350 MHz
        gpu.regs.insert(THERM_TEMP_C, 76);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu, &mut saved, |_| {}),
            Some((76, 1_350_000))
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            180
        );
        // Hot (82 C): step down to 1200 MHz
        gpu.regs.insert(THERM_TEMP_C, 82);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu, &mut saved, |_| {}),
            Some((82, 1_200_000))
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            160
        );
        // Cooldown (68 C): recover back to 1425 MHz
        gpu.regs.insert(THERM_TEMP_C, 68);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu, &mut saved, |_| {}),
            Some((68, 1_425_000))
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            190
        );

        assert_eq!(
            restore_gv100_p0(&mut gpu, saved, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert_eq!(rd(&mut gpu, VID0_PWM_0), 0x0000_0360);
        assert_eq!(rd(&mut gpu, VID0_PWM_1), 0x0000_0000);
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
    }

    #[test]
    fn non_gv100_and_disabled_are_untouched() {
        let mut other = MockGv100::new(0x1620_00a1);
        assert_eq!(
            boost_gv100_p0(&mut other, DEFAULT_P0_GPC_NDIV, |_| {}),
            P0BoostStatus::NotGv100(0x1620_00a1)
        );
        let mut gv = MockGv100::new(BOOT0_GV100);
        assert_eq!(boost_gv100_p0(&mut gv, 0, |_| {}), P0BoostStatus::Disabled);
        assert_eq!(
            boost_gv100_p0(&mut gv, 250, |_| {}),
            P0BoostStatus::InvalidTarget(250)
        );
    }

    #[test]
    fn bus_error_aborts_vid_pwm_and_boost_without_hanging_or_overclocking() {
        let mut gpu = MockGv100::new(BOOT0_GV100);
        gpu.regs.insert(VID0_PWM_0, u32::MAX);
        assert_eq!(
            boost_gv100_p0(&mut gpu, DEFAULT_P0_GPC_NDIV, |_| {}),
            P0BoostStatus::NafllNotReady(VID0_PWM_0)
        );
        // GPC NAFLL must stay at boot NDIV (74) when voltage rail read failed.
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );

        // If VID0_PWM_1 returns bus error during thermal recovery, do not raise GPC clock.
        let mut gpu2 = MockGv100::new(BOOT0_GV100);
        let P0BoostStatus::Boosted { mut saved, .. } =
            boost_gv100_p0(&mut gpu2, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        gpu2.regs.insert(THERM_TEMP_C, 82);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu2, &mut saved, |_| {}),
            Some((82, 1_200_000))
        );
        gpu2.regs.insert(THERM_TEMP_C, 65);
        gpu2.regs.insert(VID0_PWM_1, u32::MAX);
        let mut delays = 0u32;
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu2, &mut saved, |us| delays += us),
            None
        );
        assert_eq!(delays, 0);
        assert_eq!(saved.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(
            (rd(&mut gpu2, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            u32::from(HOT_GPC_NDIV)
        );

        // If NAFLL_GPC write fails on bus error during thermal downclock, do NOT lower VID voltage!
        let mut gpu3 = MockGv100::new(BOOT0_GV100);
        let P0BoostStatus::Boosted { mut saved, .. } =
            boost_gv100_p0(&mut gpu3, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        let duty_before = saved.cur_vid_duty;
        let pwm1_before = rd(&mut gpu3, VID0_PWM_1);
        gpu3.regs.insert(THERM_TEMP_C, 82);
        gpu3.regs
            .insert(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, 0xbad0_0001);
        assert_eq!(thermal_tick_gv100_p0(&mut gpu3, &mut saved, |_| {}), None);
        assert_eq!(saved.tier, ThermalTier::Full);
        assert_eq!(saved.cur_gpc_ndiv, DEFAULT_P0_GPC_NDIV);
        assert_eq!(saved.cur_vid_duty, duty_before);
        assert_eq!(rd(&mut gpu3, VID0_PWM_1), pwm1_before);

        // Partial Hot->Full upclock progress (e.g. 160 -> 176 before failure) must still
        // be ramped back down to HOT_GPC_NDIV on a subsequent Hot tick.
        let mut gpu4 = MockGv100::new(BOOT0_GV100);
        let P0BoostStatus::Boosted { mut saved, .. } =
            boost_gv100_p0(&mut gpu4, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        saved.tier = ThermalTier::Hot;
        saved.cur_gpc_ndiv = HOT_GPC_NDIV + 16;
        gpu4.regs.insert(
            NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ,
            (u32::from(saved.cur_gpc_ndiv) << 4) | NAFLL_SW_OVERRIDE_NDIV,
        );
        gpu4.regs.insert(THERM_TEMP_C, 82);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu4, &mut saved, |_| {}),
            Some((82, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(saved.cur_gpc_ndiv, HOT_GPC_NDIV);

        // Post-write ambiguous PWM failure during downclock must mark cur_vid_duty unknown
        // so the subsequent upclock reprograms and settles voltage before raising GPC.
        struct PollErrorAfterWrite {
            inner: MockGv100,
            arm_poll_fail: bool,
            saw_write: bool,
            pwm_writes: u32,
        }
        impl RegisterIo for PollErrorAfterWrite {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == VID0_PWM_1 && self.arm_poll_fail && self.saw_write {
                    self.arm_poll_fail = false;
                    self.saw_write = false;
                    return Ok(u32::MAX);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == VID0_PWM_1 {
                    self.pwm_writes += 1;
                    if self.arm_poll_fail {
                        self.saw_write = true;
                    }
                }
                self.inner.write32(offset, value)
            }
        }
        let mut gpu6 = PollErrorAfterWrite {
            inner: MockGv100::new(BOOT0_GV100),
            arm_poll_fail: false,
            saw_write: false,
            pwm_writes: 0,
        };
        let P0BoostStatus::Boosted { mut saved, .. } =
            boost_gv100_p0(&mut gpu6, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        gpu6.arm_poll_fail = true;
        gpu6.inner.regs.insert(THERM_TEMP_C, 82);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu6, &mut saved, |_| {}),
            Some((82, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(saved.cur_vid_duty, VID_DUTY_UNKNOWN);
        let writes_after_downclock = gpu6.pwm_writes;
        // Another tick at the SAME hot temperature must retry and reconcile VID PWM.
        assert_eq!(thermal_tick_gv100_p0(&mut gpu6, &mut saved, |_| {}), None);
        assert_eq!(gpu6.pwm_writes, writes_after_downclock + 1);
        assert_eq!(saved.cur_vid_duty, vid_duty_for_ndiv(HOT_GPC_NDIV));
        // Once reconciled, a further tick at the same temperature is a true no-op.
        assert_eq!(thermal_tick_gv100_p0(&mut gpu6, &mut saved, |_| {}), None);
        assert_eq!(gpu6.pwm_writes, writes_after_downclock + 1);
        // Cooldown must reprogram VID0_PWM_1 before upclocking back to Full.
        gpu6.inner.regs.insert(THERM_TEMP_C, 65);
        assert_eq!(
            thermal_tick_gv100_p0(&mut gpu6, &mut saved, |_| {}),
            Some((65, ndiv_to_khz(DEFAULT_P0_GPC_NDIV)))
        );
        assert_eq!(gpu6.pwm_writes, writes_after_downclock + 2);
        assert_eq!(saved.cur_vid_duty, vid_duty_for_ndiv(DEFAULT_P0_GPC_NDIV));

        // Persistent bus error on one NAFLL must still restore the other NAFLL domains
        // and LDIVs, while keeping VID voltage raised for safety.
        let mut gpu7 = MockGv100::new(BOOT0_GV100);
        let P0BoostStatus::Boosted { saved: saved7, .. } =
            boost_gv100_p0(&mut gpu7, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        let pwm1_boosted = rd(&mut gpu7, VID0_PWM_1);
        gpu7.regs
            .insert(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, 0xbad0_0001);
        assert_eq!(
            restore_gv100_p0(&mut gpu7, saved7, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(rd(&mut gpu7, VID0_PWM_1), pwm1_boosted);
        assert_eq!(
            (rd(&mut gpu7, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
        assert_eq!(rd(&mut gpu7, LDIV_0), 0x8710_0001);
        assert_eq!(rd(&mut gpu7, LDIV_1), 0x8710_0001);

        // Transient bus error on the initial NAFLL read must recover during the ramp
        // and complete clock, LDIV, and VID PWM restoration.
        struct TransientNafllRead {
            inner: MockGv100,
            fail_once: bool,
        }
        impl RegisterIo for TransientNafllRead {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ && self.fail_once {
                    self.fail_once = false;
                    return Ok(0xbad0_0001);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        let mut gpu8 = TransientNafllRead {
            inner: MockGv100::new(BOOT0_GV100),
            fail_once: false,
        };
        let P0BoostStatus::Boosted { saved: saved8, .. } =
            boost_gv100_p0(&mut gpu8, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        gpu8.fail_once = true;
        assert_eq!(
            restore_gv100_p0(&mut gpu8, saved8, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert_eq!(
            (rd(&mut gpu8, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
        assert_eq!(rd(&mut gpu8, LDIV_0), 0x8710_0001);
        assert_eq!(rd(&mut gpu8, VID0_PWM_0), 0x0000_0360);
        assert_eq!(rd(&mut gpu8, VID0_PWM_1), 0x0000_0000);

        // If idle governor already lowered hardware GPC to 74 while saved.cur_gpc_ndiv is still 190,
        // a single transient GPC read error during teardown must re-read 74 and NEVER raise GPC!
        struct IdleGovTransientRead {
            inner: MockGv100,
            fail_once: bool,
            max_gpc_written: u16,
        }
        impl RegisterIo for IdleGovTransientRead {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ && self.fail_once {
                    self.fail_once = false;
                    return Ok(0xbad0_0001);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ {
                    let ndiv = ((value >> 4) & 0x1ff) as u16;
                    if ndiv > self.max_gpc_written {
                        self.max_gpc_written = ndiv;
                    }
                }
                self.inner.write32(offset, value)
            }
        }
        let mut gpu9 = IdleGovTransientRead {
            inner: MockGv100::new(BOOT0_GV100),
            fail_once: false,
            max_gpc_written: 0,
        };
        let P0BoostStatus::Boosted { saved: saved9, .. } =
            boost_gv100_p0(&mut gpu9, DEFAULT_P0_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        // Simulate idle governor having lowered live GPC to boot NDIV 74 at low duty 62.
        gpu9.inner.regs.insert(
            NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ,
            (74u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
        );
        gpu9.inner.regs.insert(VID0_PWM_1, 62);
        gpu9.max_gpc_written = 0;
        gpu9.fail_once = true;
        assert_eq!(
            restore_gv100_p0(&mut gpu9, saved9, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert!(gpu9.max_gpc_written <= 74);
        assert_eq!(
            (rd(&mut gpu9, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
        assert_eq!(rd(&mut gpu9, VID0_PWM_0), 0x0000_0360);
        assert_eq!(rd(&mut gpu9, VID0_PWM_1), 0x0000_0000);
    }

    #[test]
    fn quadro_gv100_lower_priv_locked_boot_voltage_caps_all_four_naflls() {
        // Tesla V100 reference boot rail (`0x43 / 0xa0` = 718.75 mV): no lower-rail derating.
        assert_eq!(vid_pwm_to_rail_uv(0xa0, 0x43), Some(V100_BOOT_RAIL_UV));
        assert_eq!(boot_volt_lower_rail_cap(0xa0, 0x43), None);
        assert_eq!(boot_volt_max_gpc_ndiv_for_pwm(0xa0, 0x43), 172);
        // Invalid/uninitialized PWM readings preserve the default cap rather than underflowing.
        assert_eq!(vid_pwm_to_rail_uv(0x360, 0), None);
        assert_eq!(vid_pwm_to_rail_uv(u32::MAX, 0x43), None);
        assert_eq!(boot_volt_lower_rail_cap(0x360, 0), None);

        // Observed Quadro GV100 32GB (10de:1dba) per-die VBIOS boot rails (`0x3b..0x3f / 0xa0`):
        assert_eq!(boot_volt_lower_rail_cap(0xa0, 0x3f), Some(148)); // 693.75 mV -> 1110.0 MHz
        assert_eq!(boot_volt_lower_rail_cap(0xa0, 0x3e), Some(142)); // 687.50 mV -> 1065.0 MHz
        assert_eq!(boot_volt_lower_rail_cap(0xa0, 0x3d), Some(136)); // 681.25 mV -> 1020.0 MHz
        assert_eq!(boot_volt_lower_rail_cap(0xa0, 0x3b), Some(124)); // 668.75 mV -> 930.0 MHz
                                                                     // Very low rail floors cleanly at VBIOS boot NDIV (74 = 555.0 MHz).
        assert_eq!(
            boot_volt_lower_rail_cap(0xa0, 0x2d),
            Some(MIN_SAFE_GPC_NDIV)
        );

        // Hardware mock where `VID0_PWM_0/1` are Level-3 PRIV-locked (writes silently dropped),
        // matching live GV100 silicon.
        struct PrivLockedVidGv100 {
            inner: MockGv100,
        }
        impl RegisterIo for PrivLockedVidGv100 {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == VID0_PWM_0 || offset == VID0_PWM_1 {
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }

        // 1) Quadro GV100 lowest observed bin (`0x3b` = 59, 668.75 mV): all 4 NAFLL domains
        //    (`XBAR`, `NVD`, `SYS`, `GPC`) must clamp to 124 (930.0 MHz), never 184/180/188/172!
        let mut q = PrivLockedVidGv100 {
            inner: MockGv100::new(BOOT0_GV100),
        };
        q.inner.regs.insert(VID0_PWM_0, 0x0000_00a0);
        q.inner.regs.insert(VID0_PWM_1, 0x0000_003b);
        let cap = boot_volt_max_gpc_ndiv_for_pwm(0xa0, 0x3b);
        assert_eq!(cap, 124);
        let mut notice = P0GpcClampNotice::new();
        let mut boosted_saved = None;
        let step = notice.retune_with_cap(DEFAULT_P0_GPC_NDIV, false, cap, 0, false, |ndiv| {
            assert_eq!(ndiv, 124);
            match boost_gv100_p0(&mut q, ndiv, |_| {}) {
                P0BoostStatus::Boosted {
                    saved,
                    gpc_to_khz,
                    xbar_to_khz,
                    ..
                } => {
                    assert_eq!(gpc_to_khz, ndiv_to_khz(124));
                    assert_eq!(xbar_to_khz, ndiv_to_khz(124));
                    let eff_ndiv = saved.cur_gpc_ndiv;
                    boosted_saved = Some(saved);
                    Some(eff_ndiv)
                }
                other => panic!("unexpected: {:?}", other),
            }
        });
        assert_eq!(
            (step.target, step.applied, step.report_clamp),
            (124, 124, true)
        );
        for &base in &NAFLLS {
            assert_eq!(
                (rd(&mut q, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                124,
                "NAFLL {base:#x} must be capped to 124 at duty=0x3b"
            );
        }
        assert_eq!(rd(&mut q, LDIV_0), P0_LDIV_VAL);
        assert_eq!(rd(&mut q, LDIV_1), P0_LDIV_VAL);

        // Even if a caller directly asks `boost_gv100_p0` for 172 (e.g. bypassing retune),
        // hardware readback defense-in-depth still clamps all four domains to 124.
        let P0BoostStatus::Boosted {
            saved: mut saved_q,
            gpc_to_khz,
            xbar_to_khz,
            ..
        } = boost_gv100_p0(&mut q, BOOT_VOLT_MAX_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        assert_eq!(gpc_to_khz, ndiv_to_khz(124));
        assert_eq!(xbar_to_khz, ndiv_to_khz(124));
        assert_eq!(saved_q.max_gpc_ndiv, 124);
        assert_eq!(saved_q.cur_gpc_ndiv, 124);
        // Thermal guard never pushes GPC above the capped max_gpc_ndiv.
        q.inner.regs.insert(THERM_TEMP_C, 40);
        assert_eq!(thermal_tick_gv100_p0(&mut q, &mut saved_q, |_| {}), None);
        assert_eq!(
            (rd(&mut q, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            124
        );
        // Teardown cleanly restores all 4 NAFLLs to 74 and LDIVs to 0x8710_0001.
        assert_eq!(
            restore_gv100_p0(&mut q, boosted_saved.unwrap(), |_| {}),
            P0RestoreOutcome::Restored
        );
        for &base in &NAFLLS {
            assert_eq!((rd(&mut q, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff, 74);
        }
        assert_eq!(rd(&mut q, LDIV_0), 0x8710_0001);
        assert_eq!(rd(&mut q, LDIV_1), 0x8710_0001);

        // 2) Tesla V100 (`0x43` = 67, 718.75 mV) remains bit-identical:
        //    XBAR=184, NVD=180, SYS=188, GPC=172.
        let mut v = PrivLockedVidGv100 {
            inner: MockGv100::new(BOOT0_GV100),
        };
        v.inner.regs.insert(VID0_PWM_0, 0x0000_00a0);
        v.inner.regs.insert(VID0_PWM_1, 0x0000_0043);
        let P0BoostStatus::Boosted {
            gpc_to_khz,
            xbar_to_khz,
            ..
        } = boost_gv100_p0(&mut v, BOOT_VOLT_MAX_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        assert_eq!(gpc_to_khz, ndiv_to_khz(172));
        assert_eq!(xbar_to_khz, ndiv_to_khz(184));
        assert_eq!(
            (rd(&mut v, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            184
        );
        assert_eq!(
            (rd(&mut v, NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            180
        );
        assert_eq!(
            (rd(&mut v, NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            188
        );
        assert_eq!(
            (rd(&mut v, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            172
        );

        // 3) Extremely low rail (`0x2d` = 45 -> cap 74 = boot clock) leaves LDIVs untouched.
        let mut low = PrivLockedVidGv100 {
            inner: MockGv100::new(BOOT0_GV100),
        };
        low.inner.regs.insert(VID0_PWM_0, 0x0000_00a0);
        low.inner.regs.insert(VID0_PWM_1, 0x0000_002d);
        let P0BoostStatus::Boosted {
            gpc_to_khz,
            xbar_to_khz,
            ..
        } = boost_gv100_p0(&mut low, BOOT_VOLT_MAX_GPC_NDIV, |_| {})
        else {
            panic!("expected boost");
        };
        assert_eq!(gpc_to_khz, ndiv_to_khz(74));
        assert_eq!(xbar_to_khz, ndiv_to_khz(74));
        assert_eq!(rd(&mut low, LDIV_0), 0x8710_0001);
        assert_eq!(rd(&mut low, LDIV_1), 0x8710_0001);
    }

    #[test]
    fn retune_with_cap_retains_lower_effective_ndiv_from_boost() {
        // Writable VID0_PWM rail starting at Tesla V100 boot voltage (0x43 = 67 -> cap 172).
        let mut gpu = MockGv100::new(BOOT0_GV100);
        let boot_cap =
            boot_volt_max_gpc_ndiv_for_pwm(rd(&mut gpu, VID0_PWM_0), rd(&mut gpu, VID0_PWM_1));
        assert_eq!(boot_cap, 172);

        let mut notice = P0GpcClampNotice::new();
        let mut p0_restore: Option<SavedP0State> = None;

        // Bring-up at 172: duty 0x46 >= 0x43 so boost honours 172.
        let init_step =
            notice.retune_with_cap(172, false, boot_cap, 0, false, |ndiv| match boost_gv100_p0(
                &mut gpu,
                ndiv,
                |_| {},
            ) {
                P0BoostStatus::Boosted { saved, .. } => {
                    let eff = saved.cur_gpc_ndiv;
                    p0_restore = Some(saved);
                    Some(eff)
                }
                _ => None,
            });
        assert_eq!(
            init_step,
            P0GpcRetune {
                target: 172,
                applied: 172,
                retuned: true,
                report_clamp: false,
            }
        );
        let orig_snapshot = p0_restore.unwrap();
        let mut applied_gpc_ndiv = init_step.applied;

        // Live sysfs retune to 160: `vid_duty_for_ndiv(160)` writes duty 62 (< 67), so
        // `boost_gv100_p0`'s post-write readback clamps effective GPC NDIV down to 142.
        let tick_cap =
            boot_volt_max_gpc_ndiv_for_pwm(rd(&mut gpu, VID0_PWM_0), rd(&mut gpu, VID0_PWM_1))
                .min(boot_cap);
        assert_eq!(tick_cap, 172);
        let retune_step = notice.retune_with_cap(
            160,
            false,
            tick_cap,
            applied_gpc_ndiv,
            p0_restore.is_some(),
            |ndiv| {
                assert_eq!(ndiv, 160);
                match boost_gv100_p0(&mut gpu, ndiv, |_| {}) {
                    P0BoostStatus::Boosted { saved, .. } => Some(saved.cur_gpc_ndiv),
                    _ => None,
                }
            },
        );
        assert_eq!(
            retune_step,
            P0GpcRetune {
                target: 160,
                applied: 142,
                retuned: true,
                report_clamp: true,
            }
        );
        assert_eq!(retune_step.notice_ndiv(Some(172)), 142);
        applied_gpc_ndiv = retune_step.applied;
        if let Some(ref mut st) = p0_restore {
            st.max_gpc_ndiv = retune_step.applied;
            st.cur_gpc_ndiv = retune_step.applied;
        }
        // Teardown snapshot fields remain intact while live/max reflect the clamped 142.
        let st = p0_restore.unwrap();
        assert_eq!(st.orig_ndiv, orig_snapshot.orig_ndiv);
        assert_eq!(st.vid_pwm0, orig_snapshot.vid_pwm0);
        assert_eq!(st.vid_pwm1, orig_snapshot.vid_pwm1);
        assert_eq!((st.max_gpc_ndiv, st.cur_gpc_ndiv), (142, 142));
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            142
        );

        // Next tick sees live VID0_PWM duty 62 -> tick_cap 142 == applied 142: no rewrite, no repeat report.
        let next_cap =
            boot_volt_max_gpc_ndiv_for_pwm(rd(&mut gpu, VID0_PWM_0), rd(&mut gpu, VID0_PWM_1))
                .min(boot_cap);
        assert_eq!(next_cap, 142);
        let steady = notice.retune_with_cap(160, false, next_cap, applied_gpc_ndiv, true, |_| {
            panic!("no redundant clock write expected")
        });
        assert_eq!(
            steady,
            P0GpcRetune {
                target: 142,
                applied: 142,
                retuned: false,
                report_clamp: false,
            }
        );

        // A failed retune leaves `applied` unchanged and suppresses clamp reporting.
        let failed = notice.retune_with_cap(150, false, 172, applied_gpc_ndiv, true, |_| None);
        assert_eq!(
            failed,
            P0GpcRetune {
                target: 150,
                applied: 142,
                retuned: false,
                report_clamp: false,
            }
        );
    }

    #[test]
    fn unknown_post_write_vid_pwm_withholds_boost_instead_of_selecting_nominal_clocks() {
        // Explicit 3-way classification keeps unknown/invalid PWM distinct from verified nominal.
        assert_eq!(classify_boot_rail_cap(0xa0, 0x43), RailCap::Nominal);
        assert_eq!(classify_boot_rail_cap(0xa0, 0x50), RailCap::Nominal);
        assert_eq!(classify_boot_rail_cap(0xa0, 0x3b), RailCap::Derated(124));
        assert_eq!(classify_boot_rail_cap(0x360, 0), RailCap::Unknown);
        assert_eq!(classify_boot_rail_cap(0, 0x43), RailCap::Unknown);
        assert_eq!(classify_boot_rail_cap(0xa0, 0x1ff), RailCap::Unknown);
        assert_eq!(classify_boot_rail_cap(u32::MAX, 0x43), RailCap::Unknown);
        assert_eq!(classify_boot_rail_cap(0xa0, 0xbad0_0001), RailCap::Unknown);

        // 1) PRIV-locked boards with non-bus-error invalid duty/period (duty==0, period==0,
        //    or duty > period) must abort with NafllNotReady and leave all 4 NAFLLs & LDIVs
        //    at boot defaults instead of ramping XBAR/NVD/SYS/GPC to nominal P0 clocks.
        struct PrivLockedInvalidVid {
            inner: MockGv100,
        }
        impl RegisterIo for PrivLockedInvalidVid {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == VID0_PWM_0 || offset == VID0_PWM_1 {
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }
        for (pwm0, pwm1) in [(0x360u32, 0u32), (0, 0x43), (0xa0, 0x1ff)] {
            let mut gpu = PrivLockedInvalidVid {
                inner: MockGv100::new(BOOT0_GV100),
            };
            gpu.inner.regs.insert(VID0_PWM_0, pwm0);
            gpu.inner.regs.insert(VID0_PWM_1, pwm1);
            assert_eq!(
                boost_gv100_p0(&mut gpu, BOOT_VOLT_MAX_GPC_NDIV, |_| {}),
                P0BoostStatus::NafllNotReady(VID0_PWM_1),
                "expected invalid PWM ({pwm0:#x}, {pwm1:#x}) to withhold boost"
            );
            for &base in &NAFLLS {
                assert_eq!(
                    (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    74,
                    "NAFLL {base:#x} must remain at boot NDIV on invalid PWM ({pwm0:#x}, {pwm1:#x})"
                );
            }
            assert_eq!(rd(&mut gpu, LDIV_0), 0x8710_0001);
            assert_eq!(rd(&mut gpu, LDIV_1), 0x8710_0001);
        }

        // 2) Pre-write kernel read observed a low-voltage Quadro rail (0x3b -> cap 124),
        //    but post-settle readback returned a non-bus-error invalid duty/period: must
        //    withhold boost (never ramp XBAR/NVD/SYS to nominal 184/180/188) and roll back
        //    VID0_PWM to the saved boot values.
        struct PostSettleInvalidVid<'a> {
            inner: MockGv100,
            armed: &'a core::cell::Cell<bool>,
            post_reads: u32,
            bad_pwm0: u32,
            bad_pwm1: u32,
        }
        impl RegisterIo for PostSettleInvalidVid<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.armed.get() && self.post_reads < 2 {
                    if offset == VID0_PWM_0 {
                        self.post_reads += 1;
                        return Ok(self.bad_pwm0);
                    }
                    if offset == VID0_PWM_1 {
                        self.post_reads += 1;
                        return Ok(self.bad_pwm1);
                    }
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }
        for (bad0, bad1) in [(0x360u32, 0u32), (0, 0x43), (0xa0, 0x1ff)] {
            let armed = core::cell::Cell::new(false);
            let mut gpu = PostSettleInvalidVid {
                inner: MockGv100::new(BOOT0_GV100),
                armed: &armed,
                post_reads: 0,
                bad_pwm0: bad0,
                bad_pwm1: bad1,
            };
            gpu.inner.regs.insert(VID0_PWM_0, 0xa0);
            gpu.inner.regs.insert(VID0_PWM_1, 0x3b);
            let cap =
                boot_volt_max_gpc_ndiv_for_pwm(rd(&mut gpu, VID0_PWM_0), rd(&mut gpu, VID0_PWM_1));
            assert_eq!(cap, 124);
            let st = boost_gv100_p0(&mut gpu, cap, |us| {
                if us == VR_SETTLE_US {
                    armed.set(true);
                }
            });
            assert_eq!(
                st,
                P0BoostStatus::NafllNotReady(VID0_PWM_1),
                "expected post-settle invalid PWM ({bad0:#x}, {bad1:#x}) to withhold boost"
            );
            assert_eq!(gpu.post_reads, 2);
            for &base in &NAFLLS {
                assert_eq!(
                    (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    74,
                    "NAFLL {base:#x} must stay at boot NDIV on post-settle invalid PWM"
                );
            }
            assert_eq!(rd(&mut gpu, LDIV_0), 0x8710_0001);
            assert_eq!(rd(&mut gpu, LDIV_1), 0x8710_0001);
            // Rollback restored the original pre-write VID0_PWM_0/1 values.
            assert_eq!(rd(&mut gpu, VID0_PWM_0), 0xa0);
            assert_eq!(rd(&mut gpu, VID0_PWM_1), 0x3b);
        }
    }

    #[test]
    fn failed_downclock_with_persistent_vid_read_errors_keeps_clocks_within_rail_cap_and_invalidates_duty(
    ) {
        // Cover three persistent post-settle failure modes:
        // 1) Bus error (`u32::MAX`) across post-settle and rollback reads (rollback PreWriteFailed;
        //    rail stays at lowered duty 62).
        // 2) Non-bus-error invalid duty/period (`0xa0, 0x1ff | VID_PWM_TRIGGER`) with rollback
        //    writes ignored (rollback PostWriteAmbiguous; rail stays at lowered duty 62).
        // 3) Non-bus-error invalid duty/period (`0xa0, 0x1ff`) where rollback write still lands
        //    (`VID0_PWM_1` restored to 71).
        struct PersistentPostSettleFailVid<'a> {
            inner: MockGv100,
            fail_vid_reads: &'a core::cell::Cell<bool>,
            drop_vid_writes: bool,
            bad_pwm0: u32,
            bad_pwm1: u32,
        }
        impl RegisterIo for PersistentPostSettleFailVid<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail_vid_reads.get() {
                    if offset == VID0_PWM_0 {
                        return Ok(self.bad_pwm0);
                    }
                    if offset == VID0_PWM_1 {
                        return Ok(self.bad_pwm1);
                    }
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if self.fail_vid_reads.get()
                    && self.drop_vid_writes
                    && (offset == VID0_PWM_0 || offset == VID0_PWM_1)
                {
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }

        for (bad0, bad1, drop_writes, expected_rail_duty) in [
            (u32::MAX, u32::MAX, false, 62u32),
            (0xa0u32, 0x1ffu32 | VID_PWM_TRIGGER, true, 62u32),
            (0xa0u32, 0x1ffu32, false, vid_duty_for_ndiv(172)),
        ] {
            let fail_vid_reads = core::cell::Cell::new(false);
            let mut gpu = PersistentPostSettleFailVid {
                inner: MockGv100::new(BOOT0_GV100),
                fail_vid_reads: &fail_vid_reads,
                drop_vid_writes: drop_writes,
                bad_pwm0: bad0,
                bad_pwm1: bad1,
            };
            let P0BoostStatus::Boosted { mut saved, .. } =
                boost_gv100_p0(&mut gpu, BOOT_VOLT_MAX_GPC_NDIV, |_| {})
            else {
                panic!("expected initial boost");
            };
            assert_eq!(saved.cur_gpc_ndiv, 172);
            assert_eq!(saved.cur_vid_duty, vid_duty_for_ndiv(172));

            // Request downclock 172 -> 124 (duty 71 -> 62); after VR_SETTLE_US, all VID
            // reads fail. Because clocks were ramped down BEFORE writing duty 62, no domain
            // is ever left above what duty 62 supports (cap 142, GPC 124).
            let st = boost_gv100_p0(&mut gpu, 124, |us| {
                if us == VR_SETTLE_US {
                    fail_vid_reads.set(true);
                }
            });
            assert_eq!(st, P0BoostStatus::NafllNotReady(VID0_PWM_1));
            assert_eq!(
                gpu.inner.regs.get(&VID0_PWM_1).copied(),
                Some(expected_rail_duty)
            );
            assert_eq!(
                (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                124
            );
            for &base in &[NAFLL_XBAR, NAFLL_NVD, NAFLL_SYS] {
                assert!(
                    ((rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff) <= 142,
                    "fabric domain {base:#x} must be capped <= 142 before lowering duty to 62"
                );
            }

            // Caller reconciles retained state: old duty 71 is invalidated so thermal_tick
            // will reprogram VID0_PWM before raising GPC back to 172 once reads recover.
            saved.sync_after_failed_boost(&mut gpu);
            assert_eq!(saved.cur_vid_duty, VID_DUTY_UNKNOWN);
            assert_eq!(saved.cur_gpc_ndiv, 124);

            fail_vid_reads.set(false);
            gpu.inner.regs.insert(THERM_TEMP_C, 40);
            let recovered = thermal_tick_gv100_p0(&mut gpu, &mut saved, |_| {});
            assert_eq!(recovered, Some((40, ndiv_to_khz(172))));
            assert_eq!(saved.cur_gpc_ndiv, 172);
            assert_eq!(saved.cur_vid_duty, vid_duty_for_ndiv(172));
            assert_eq!(rd(&mut gpu, VID0_PWM_1), vid_duty_for_ndiv(172));
        }
    }

    #[test]
    fn rejected_initial_boost_remains_retryable_and_captures_restore_state_on_first_success() {
        // Simulates pmu_bringup's lifecycle when startup boost fails on a transient invalid
        // post-settle VID read and a subsequent tick retries the exact same request (172).
        struct TransientInvalidPostSettle<'a> {
            inner: MockGv100,
            armed: &'a core::cell::Cell<bool>,
            remaining_bad: u32,
        }
        impl RegisterIo for TransientInvalidPostSettle<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.armed.get()
                    && self.remaining_bad > 0
                    && (offset == VID0_PWM_0 || offset == VID0_PWM_1)
                {
                    self.remaining_bad -= 1;
                    return Ok(if offset == VID0_PWM_0 { 0x360 } else { 0 });
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }

        let armed = core::cell::Cell::new(false);
        let mut gpu = TransientInvalidPostSettle {
            inner: MockGv100::new(BOOT0_GV100),
            armed: &armed,
            remaining_bad: 2,
        };
        let mut notice = P0GpcClampNotice::new();
        let mut p0_restore: Option<SavedP0State> = None;

        // Initial bring-up request 172 fails on invalid post-settle read: baseline stays 0!
        let init_step = notice.retune_with_cap(172, false, 172, 0, false, |ndiv| {
            match boost_gv100_p0(&mut gpu, ndiv, |us| {
                if us == VR_SETTLE_US {
                    armed.set(true);
                }
            }) {
                P0BoostStatus::Boosted { saved, .. } => {
                    let eff = saved.cur_gpc_ndiv;
                    p0_restore = Some(saved);
                    Some(eff)
                }
                _ => None,
            }
        });
        assert!(!init_step.retuned);
        assert_eq!(init_step.applied, 0);
        assert!(p0_restore.is_none());
        let mut applied_gpc_ndiv = init_step.applied;

        // Next tick with the SAME request 172 retries because applied_gpc_ndiv == 0,
        // succeeds, and captures pre-transition SavedP0State for teardown restoration.
        let mut retry_saved = None;
        let retry_step = notice.retune_with_cap(
            172,
            false,
            172,
            applied_gpc_ndiv,
            p0_restore.is_some(),
            |ndiv| match boost_gv100_p0(&mut gpu, ndiv, |_| {}) {
                P0BoostStatus::Boosted { saved, .. } => {
                    let eff = saved.cur_gpc_ndiv;
                    retry_saved = Some(saved);
                    Some(eff)
                }
                _ => None,
            },
        );
        assert!(retry_step.retuned);
        assert_eq!(retry_step.applied, 172);
        applied_gpc_ndiv = retry_step.applied;
        if let Some(ref mut st) = p0_restore {
            st.max_gpc_ndiv = retry_step.applied;
            st.cur_gpc_ndiv = retry_step.applied;
        } else if let Some(saved) = retry_saved {
            p0_restore = Some(saved);
        }
        assert_eq!(applied_gpc_ndiv, 172);
        let captured = p0_restore.expect("first successful runtime boost must capture restore");
        assert_eq!(captured.orig_ndiv, [74; 4]);
        assert_eq!(captured.vid_pwm0, 0x0000_0360);
        assert_eq!(captured.vid_pwm1, 0x0000_0000);

        // Normal teardown restores boot clocks and VID0_PWM cleanly.
        assert_eq!(
            restore_gv100_p0(&mut gpu, captured, |_| {}),
            P0RestoreOutcome::Restored
        );
        for &base in &NAFLLS {
            assert_eq!(
                (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                74
            );
        }
        assert_eq!(rd(&mut gpu, VID0_PWM_0), 0x0000_0360);
        assert_eq!(rd(&mut gpu, VID0_PWM_1), 0x0000_0000);
    }

    #[test]
    fn dirty_retune_restores_all_four_fabric_domains_after_failed_pre_voltage_ramp() {
        // 1) Start boosted at NDIV 172 (XBAR=184, NVD=180, SYS=188, GPC=172, duty=71).
        struct FailAfterSettle<'a> {
            inner: MockGv100,
            fail: &'a core::cell::Cell<bool>,
        }
        impl RegisterIo for FailAfterSettle<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail.get() && (offset == VID0_PWM_0 || offset == VID0_PWM_1) {
                    return Ok(u32::MAX);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }

        let fail = core::cell::Cell::new(false);
        let mut gpu = FailAfterSettle {
            inner: MockGv100::new(BOOT0_GV100),
            fail: &fail,
        };
        let baseline = snapshot_gv100_p0_baseline(&mut gpu).expect("boot baseline");
        let P0BoostStatus::Boosted { saved, .. } =
            boost_gv100_p0(&mut gpu, BOOT_VOLT_MAX_GPC_NDIV, |_| {})
        else {
            panic!("expected initial boost");
        };
        let mut p0_restore = Some(saved.with_baseline(baseline));
        let mut applied_gpc_ndiv = 172u16;
        let mut boost_dirty = false;
        let mut notice = P0GpcClampNotice::new();

        // 2) Live downclock to 124 lowers XBAR/NVD/SYS to 142 and GPC to 124 before writing
        //    duty 62, then fails on post-settle + rollback bus error.
        let mut failed_down = false;
        let step1 = notice.retune_with_cap_dirty(
            124,
            false,
            172,
            applied_gpc_ndiv,
            p0_restore.is_some(),
            boost_dirty,
            |ndiv| match boost_gv100_p0(&mut gpu, ndiv, |us| {
                if us == VR_SETTLE_US {
                    fail.set(true);
                }
            }) {
                P0BoostStatus::Boosted { saved, .. } => Some(saved.cur_gpc_ndiv),
                _ => {
                    failed_down = true;
                    None
                }
            },
        );
        assert!(!step1.retuned);
        assert!(failed_down);
        assert_eq!(applied_gpc_ndiv, 172);
        boost_dirty = true;
        p0_restore
            .as_mut()
            .unwrap()
            .sync_after_failed_boost(&mut gpu);
        assert_eq!(
            (rd(&mut gpu, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            142
        );

        // 3) Request returns to 172 (matching `applied_gpc_ndiv`) once VID reads recover.
        //    Because `boost_dirty` is true, `retune_with_cap_dirty` MUST re-issue
        //    `boost_gv100_p0`, restoring XBAR=184, NVD=180, SYS=188, and GPC=172 while
        //    keeping the original boot `orig_ndiv` snapshot intact.
        fail.set(false);
        let mut retry_saved = None;
        let step2 = notice.retune_with_cap_dirty(
            172,
            false,
            172,
            applied_gpc_ndiv,
            p0_restore.is_some(),
            boost_dirty,
            |ndiv| match boost_gv100_p0(&mut gpu, ndiv, |_| {}) {
                P0BoostStatus::Boosted { saved, .. } => {
                    let eff = saved.cur_gpc_ndiv;
                    retry_saved = Some(saved);
                    Some(eff)
                }
                _ => None,
            },
        );
        assert!(step2.retuned);
        assert_eq!(step2.applied, 172);
        applied_gpc_ndiv = step2.applied;
        boost_dirty = false;
        if let Some(ref mut st) = p0_restore {
            st.max_gpc_ndiv = step2.applied;
            st.cur_gpc_ndiv = step2.applied;
            st.cur_vid_duty = retry_saved.unwrap().cur_vid_duty;
        }
        assert_eq!(
            (rd(&mut gpu, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            P0_XBAR_NDIV as u32
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            P0_NVD_NDIV as u32
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            P0_SYS_NDIV as u32
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            172
        );
        assert_eq!(p0_restore.unwrap().orig_ndiv, [74; 4]);

        // Once cleared, a steady tick at 172 does not rewrite.
        let steady = notice.retune_with_cap_dirty(
            172,
            false,
            172,
            applied_gpc_ndiv,
            true,
            boost_dirty,
            |_| panic!("no redundant boost expected once dirty flag cleared"),
        );
        assert!(!steady.retuned);
    }

    #[test]
    fn baseline_snapshot_preserved_when_first_attempt_lowers_clocks_and_fails() {
        // Pre-boost hardware starts above boot clocks (e.g. XBAR/NVD/SYS/GPC = 160, duty = 71).
        // First boost attempt requests 124 (duty 62), lowers clocks in Step 0, then fails
        // on post-settle readback. The pre-write baseline must restore the untouched 160/71
        // state on teardown AND be inherited if a later retry succeeds.
        struct FailOncePostSettle<'a> {
            inner: MockGv100,
            fail: &'a core::cell::Cell<bool>,
        }
        impl RegisterIo for FailOncePostSettle<'_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail.get() && (offset == VID0_PWM_0 || offset == VID0_PWM_1) {
                    return Ok(u32::MAX);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.inner.write32(offset, value)
            }
        }

        let fail = core::cell::Cell::new(false);
        let mut gpu = FailOncePostSettle {
            inner: MockGv100::new(BOOT0_GV100),
            fail: &fail,
        };
        gpu.inner.regs.insert(VID0_PWM_0, P0_VID_PERIOD);
        gpu.inner.regs.insert(VID0_PWM_1, 71);
        for &base in &NAFLLS {
            gpu.inner.regs.insert(
                base + NAFLL_OFF_SW_FREQ_REQ,
                (160u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
            );
        }

        let baseline = snapshot_gv100_p0_baseline(&mut gpu).expect("pre-write baseline");
        assert_eq!(baseline.orig_ndiv, [160; 4]);
        assert_eq!(baseline.vid_pwm0, P0_VID_PERIOD);
        assert_eq!(baseline.vid_pwm1, 71);

        // First attempt lowers clocks to [142, 142, 142, 124], writes duty 62, then fails.
        let st = boost_gv100_p0(&mut gpu, 124, |us| {
            if us == VR_SETTLE_US {
                fail.set(true);
            }
        });
        assert_eq!(st, P0BoostStatus::NafllNotReady(VID0_PWM_1));
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            124
        );

        // Teardown directly from `baseline` (when no retry ever succeeded):
        // 1) If VID0_PWM cannot be restored, teardown returns Incomplete and MUST NOT ramp clocks UP.
        assert_eq!(
            restore_gv100_p0(&mut gpu, baseline, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            124
        );
        // 2) Once VID0_PWM recovers, teardown raises VID0_PWM back to 71 BEFORE ramping
        //    any domain UP to 160.
        fail.set(false);
        let mut vid_raised_before_ramp_up = false;
        let mut saw_ramp_up_after_vid = false;
        struct OrderCheck<'a, 'b> {
            inner: &'a mut FailOncePostSettle<'b>,
            vid_raised: &'a mut bool,
            ramp_up_after_vid: &'a mut bool,
        }
        impl RegisterIo for OrderCheck<'_, '_> {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == VID0_PWM_1 && (value & 0xfff) == 71 {
                    *self.vid_raised = true;
                }
                if NAFLLS.iter().any(|&b| offset == b + NAFLL_OFF_SW_FREQ_REQ) {
                    assert!(
                        *self.vid_raised,
                        "teardown must raise VID0_PWM before ramping clocks UP"
                    );
                    *self.ramp_up_after_vid = true;
                }
                self.inner.write32(offset, value)
            }
        }
        {
            let mut checked = OrderCheck {
                inner: &mut gpu,
                vid_raised: &mut vid_raised_before_ramp_up,
                ramp_up_after_vid: &mut saw_ramp_up_after_vid,
            };
            assert_eq!(
                restore_gv100_p0(&mut checked, baseline, |_| {}),
                P0RestoreOutcome::Restored
            );
        }
        assert!(vid_raised_before_ramp_up && saw_ramp_up_after_vid);
        for &base in &NAFLLS {
            assert_eq!(
                (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                160
            );
        }
        assert_eq!(rd(&mut gpu, VID0_PWM_1), 71);

        // Now repeat a failed attempt and verify a later successful retry inherits `baseline`
        // instead of capturing the already-modified [142, 142, 142, 124]/62 state.
        let st2 = boost_gv100_p0(&mut gpu, 124, |us| {
            if us == VR_SETTLE_US {
                fail.set(true);
            }
        });
        assert_eq!(st2, P0BoostStatus::NafllNotReady(VID0_PWM_1));
        fail.set(false);
        let P0BoostStatus::Boosted { saved, .. } = boost_gv100_p0(&mut gpu, 172, |_| {}) else {
            panic!("expected retry boost");
        };
        assert_ne!(saved.orig_ndiv, [160; 4]);
        let retained = saved.with_baseline(baseline);
        assert_eq!(retained.orig_ndiv, [160; 4]);
        assert_eq!(retained.vid_pwm0, P0_VID_PERIOD);
        assert_eq!(retained.vid_pwm1, 71);
        assert_eq!(retained.cur_gpc_ndiv, 172);

        // Teardown with `retained` restores the untouched pre-first-write clocks and VID0_PWM.
        assert_eq!(
            restore_gv100_p0(&mut gpu, retained, |_| {}),
            P0RestoreOutcome::Restored
        );
        for &base in &NAFLLS {
            assert_eq!(
                (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                160
            );
        }
        assert_eq!(rd(&mut gpu, VID0_PWM_0), P0_VID_PERIOD);
        assert_eq!(rd(&mut gpu, VID0_PWM_1), 71);
    }

    #[test]
    fn restore_verifies_pwm_write_and_readback_before_raising_clocks() {
        // Hardware starts with baseline [160; 4] @ (P0_VID_PERIOD, 71), then clocks are
        // lowered to [142, 142, 142, 124] and rail duty to 62.
        #[derive(Clone, Copy)]
        enum VidWriteFault {
            WriteErrPwm0,
            WriteErrPwm1,
            SilentlyDropped,
            Normal,
        }
        struct FaultyVidRestore {
            inner: MockGv100,
            mode: VidWriteFault,
        }
        impl RegisterIo for FaultyVidRestore {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match self.mode {
                    VidWriteFault::WriteErrPwm0 if offset == VID0_PWM_0 => {
                        return Err(NvStatus(0x40));
                    }
                    VidWriteFault::WriteErrPwm1 if offset == VID0_PWM_1 => {
                        return Err(NvStatus(0x40));
                    }
                    VidWriteFault::SilentlyDropped
                        if offset == VID0_PWM_0 || offset == VID0_PWM_1 =>
                    {
                        return Ok(());
                    }
                    _ => {}
                }
                self.inner.write32(offset, value)
            }
        }

        let make_lowered = |mode: VidWriteFault| {
            let mut gpu = FaultyVidRestore {
                inner: MockGv100::new(BOOT0_GV100),
                mode: VidWriteFault::Normal,
            };
            gpu.inner.regs.insert(VID0_PWM_0, P0_VID_PERIOD);
            gpu.inner.regs.insert(VID0_PWM_1, 71);
            gpu.inner.regs.insert(LDIV_0, P0_LDIV_VAL);
            gpu.inner.regs.insert(LDIV_1, P0_LDIV_VAL);
            for &base in &NAFLLS {
                gpu.inner.regs.insert(
                    base + NAFLL_OFF_SW_FREQ_REQ,
                    (160u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
                );
            }
            let baseline = snapshot_gv100_p0_baseline(&mut gpu).expect("baseline");
            // Simulate lowered clocks & lowered rail duty (62) with trigger clear.
            gpu.inner.regs.insert(VID0_PWM_1, 62);
            for (i, &base) in NAFLLS.iter().enumerate() {
                let lowered = if i == 3 { 124u32 } else { 142u32 };
                gpu.inner.regs.insert(
                    base + NAFLL_OFF_SW_FREQ_REQ,
                    (lowered << 4) | NAFLL_SW_OVERRIDE_NDIV,
                );
            }
            gpu.mode = mode;
            (gpu, baseline)
        };

        // 1) Write error on VID0_PWM_0 or VID0_PWM_1, or silently dropped PWM write
        //    leaving trigger clear at duty 62: restore MUST return Incomplete and MUST NOT
        //    ramp any clock domain UP above the lowered frequencies.
        for mode in [
            VidWriteFault::WriteErrPwm0,
            VidWriteFault::WriteErrPwm1,
            VidWriteFault::SilentlyDropped,
        ] {
            let (mut gpu, baseline) = make_lowered(mode);
            assert_eq!(
                restore_gv100_p0(&mut gpu, baseline, |_| {}),
                P0RestoreOutcome::Incomplete
            );
            assert_eq!(
                (rd(&mut gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                124
            );
            for &base in &[NAFLL_XBAR, NAFLL_NVD, NAFLL_SYS] {
                assert_eq!(
                    (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    142
                );
            }
            // Once PWM writes recover, retaining `baseline` allows a subsequent retry to complete.
            gpu.mode = VidWriteFault::Normal;
            assert_eq!(
                restore_gv100_p0(&mut gpu, baseline, |_| {}),
                P0RestoreOutcome::Restored
            );
            for &base in &NAFLLS {
                assert_eq!(
                    (rd(&mut gpu, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    160
                );
            }
            assert_eq!(rd(&mut gpu, VID0_PWM_0), P0_VID_PERIOD);
            assert_eq!(rd(&mut gpu, VID0_PWM_1), 71);
        }

        // 2) Already-in-place saved PWM values (e.g. PRIV-locked silicon where duty never moved
        //    from 71, even if writes are dropped): restore confirms saved PWM and ramps clocks UP.
        let (mut gpu_in_place, baseline) = make_lowered(VidWriteFault::SilentlyDropped);
        gpu_in_place.inner.regs.insert(VID0_PWM_1, 71);
        assert_eq!(
            restore_gv100_p0(&mut gpu_in_place, baseline, |_| {}),
            P0RestoreOutcome::Restored
        );
        for &base in &NAFLLS {
            assert_eq!(
                (rd(&mut gpu_in_place, base + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                160
            );
        }

        // 3) Silently dropped LDIV_0, LDIV_1, or NAFLL restore writes must return Incomplete
        //    instead of reporting Restored without verifying register readback.
        struct DropSingleReg {
            inner: MockGv100,
            drop_offset: u32,
        }
        impl RegisterIo for DropSingleReg {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == self.drop_offset {
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }
        for drop_offset in [LDIV_0, LDIV_1, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ] {
            let mut gpu_drop = DropSingleReg {
                inner: MockGv100::new(BOOT0_GV100),
                drop_offset: u32::MAX,
            };
            let P0BoostStatus::Boosted { saved, .. } =
                boost_gv100_p0(&mut gpu_drop, DEFAULT_P0_GPC_NDIV, |_| {})
            else {
                panic!("expected boost");
            };
            let boosted_pwm1 = rd(&mut gpu_drop, VID0_PWM_1);
            gpu_drop.drop_offset = drop_offset;
            assert_eq!(
                restore_gv100_p0(&mut gpu_drop, saved, |_| {}),
                P0RestoreOutcome::Incomplete
            );
            if drop_offset == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ {
                // Dropped NAFLL down-ramp must NOT lower VID0_PWM underneath the high clock!
                assert_eq!(rd(&mut gpu_drop, VID0_PWM_1), boosted_pwm1);
            }
            // Once writes recover, retrying restore succeeds and confirms Restored.
            gpu_drop.drop_offset = u32::MAX;
            assert_eq!(
                restore_gv100_p0(&mut gpu_drop, saved, |_| {}),
                P0RestoreOutcome::Restored
            );
            assert_eq!(rd(&mut gpu_drop, LDIV_0), saved.ldiv0);
            assert_eq!(rd(&mut gpu_drop, LDIV_1), saved.ldiv1);
            assert_eq!(rd(&mut gpu_drop, VID0_PWM_1), saved.vid_pwm1);
        }

        // 4) Starting below the saved GPC NDIV: allow LDIV and PWM restores to succeed,
        //    drop the Phase 3 GPC up-ramp write, assert Incomplete (proving final NAFLL
        //    readback catches it), then allow writes and assert Restored on retry.
        let mut gpu_up = DropSingleReg {
            inner: MockGv100::new(BOOT0_GV100),
            drop_offset: u32::MAX,
        };
        gpu_up.inner.regs.insert(VID0_PWM_0, P0_VID_PERIOD);
        gpu_up.inner.regs.insert(VID0_PWM_1, 71);
        gpu_up.inner.regs.insert(LDIV_0, P0_LDIV_VAL);
        gpu_up.inner.regs.insert(LDIV_1, P0_LDIV_VAL);
        for &base in &NAFLLS {
            gpu_up.inner.regs.insert(
                base + NAFLL_OFF_SW_FREQ_REQ,
                (160u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
            );
        }
        let up_baseline = snapshot_gv100_p0_baseline(&mut gpu_up).expect("up baseline");
        gpu_up.inner.regs.insert(VID0_PWM_1, 62);
        gpu_up.inner.regs.insert(
            NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ,
            (124u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
        );
        gpu_up.drop_offset = NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ;
        assert_eq!(
            restore_gv100_p0(&mut gpu_up, up_baseline, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        // PWM and LDIVs succeeded, but GPC stayed at 124 so final readback rejected Restored.
        assert_eq!(rd(&mut gpu_up, VID0_PWM_1), 71);
        assert_eq!(
            (rd(&mut gpu_up, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            124
        );
        gpu_up.drop_offset = u32::MAX;
        assert_eq!(
            restore_gv100_p0(&mut gpu_up, up_baseline, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert_eq!(
            (rd(&mut gpu_up, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            160
        );
    }

    #[test]
    fn negative_slope_pwm_and_workstation_vbios_boost_ceiling_work_cleanly() {
        // Positive slope: 0x3b / 0xa0 -> 668.75 mV (derated to 124); 0x68 / 0xa0 -> 950 mV (nominal).
        assert_eq!(
            vid_pwm_to_rail_uv_with_params(0xa0, 0x3b, 300_000, 1_000_000),
            Some(668_750)
        );
        assert_eq!(
            vid_pwm_to_rail_uv_with_params(0xa0, 0x68, 300_000, 1_000_000),
            Some(950_000)
        );
        // Negative slope (base = 1.3 V, scale = -1.0 V): higher duty = LOWER voltage.
        // duty = 0x65 (101) -> 1_300_000 - 101*1_000_000/160 = 668_750 uV (derated to 124).
        // duty = 0x38 (56)  -> 1_300_000 - 56*1_000_000/160  = 950_000 uV (nominal).
        assert_eq!(
            vid_pwm_to_rail_uv_with_params(0xa0, 0x65, 1_300_000, -1_000_000),
            Some(668_750)
        );
        assert_eq!(
            classify_boot_rail_cap_with_params(0xa0, 0x65, 1_300_000, -1_000_000),
            RailCap::Derated(124)
        );
        assert_eq!(
            vid_pwm_to_rail_uv_with_params(0xa0, 0x38, 1_300_000, -1_000_000),
            Some(950_000)
        );
        assert_eq!(
            classify_boot_rail_cap_with_params(0xa0, 0x38, 1_300_000, -1_000_000),
            RailCap::Nominal
        );

        // VBIOS boost ceiling mapping: V100=1530MHz->204, Quadro GV100=1627MHz->217, TITAN V=1455MHz->204.
        assert_eq!(max_gpc_ndiv_for_vbios_boost_khz(None), MAX_SAFE_GPC_NDIV);
        assert_eq!(max_gpc_ndiv_for_vbios_boost_khz(Some(1_455_000)), 204);
        assert_eq!(max_gpc_ndiv_for_vbios_boost_khz(Some(1_530_000)), 204);
        assert_eq!(max_gpc_ndiv_for_vbios_boost_khz(Some(1_627_000)), 217);
        assert_eq!(max_gpc_ndiv_for_vbios_boost_khz(Some(1_900_000)), 217);

        // Quadro GV100 reaching 217 NDIV (1627.5 MHz) on a PRIV-locked negative-slope rail
        // after PMU VOLT raised voltage to 1.05 V (duty = 40 = 0x28 on 1.3V / -1.0V).
        let mut gpu = mock_gv100_bar0(BOOT0_GV100);
        gpu.set(VID0_PWM_0, 0xa0)
            .set(VID0_PWM_1, 0x28) // 1.05 V on negative slope
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1);
        let cal = P0RailCalibration {
            pwm_base_uv: 1_300_000,
            pwm_scale_uv: -1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            slave_ratio_pct: [0, 0, 0],
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::TeslaV100,
        };
        match boost_gv100_p0_calibrated(&mut gpu, 217, cal, |_| {}) {
            P0BoostStatus::Boosted {
                saved, gpc_to_khz, ..
            } => {
                assert_eq!(saved.cur_gpc_ndiv, 217);
                assert_eq!(gpc_to_khz, 1_627_500);
            }
            other => panic!("expected Quadro 217 NDIV boost, got {other:?}"),
        }
        // Standard V100 default calibration still rejects 217 (> 204).
        assert_eq!(
            boost_gv100_p0(&mut gpu, 217, |_| {}),
            P0BoostStatus::InvalidTarget(217)
        );

        // C1 regression guard: a PRIV-locked rail sitting at 725 mV (`v100_p0_volt_uv=725000`),
        // 812.5 mV (`duty=0x4e`), 837.5 mV (`duty=0x4a`), or 900.0 mV (`duty=0x40` on negative
        // slope) MUST clamp `eff_gpc` to what the live rail actually backs (`172`, `185`, `190`,
        // and `204` respectively), NEVER unlocking 217 on undervolted silicon.
        let mut undervolt_gpu = mock_gv100_bar0(BOOT0_GV100);
        undervolt_gpu
            .set(VID0_PWM_0, 0xa0)
            .set(VID0_PWM_1, 0x5c) // 1_300_000 - 92*6250 = 725_000 uV
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1);
        match boost_gv100_p0_calibrated(&mut undervolt_gpu, 217, cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, BOOT_VOLT_MAX_GPC_NDIV);
            }
            other => panic!("expected rail-backed clamp to 172, got {other:?}"),
        }
        undervolt_gpu.set(VID0_PWM_1, 0x4e); // 812_500 uV -> backs 185 (< 190 droop margin)
        match boost_gv100_p0_calibrated(&mut undervolt_gpu, 217, cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 185);
            }
            other => panic!("expected rail-backed clamp to 185, got {other:?}"),
        }
        undervolt_gpu.set(VID0_PWM_1, 0x4a); // 837_500 uV -> backs 190, NOT 217
        let saved_837 = match boost_gv100_p0_calibrated(&mut undervolt_gpu, 217, cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 190);
                saved
            }
            other => panic!("expected rail-backed clamp to 190, got {other:?}"),
        };
        undervolt_gpu.set(VID0_PWM_1, 0x40); // 900_000 uV -> backs 204, NOT 217
        match boost_gv100_p0_calibrated(&mut undervolt_gpu, 217, cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 204);
            }
            other => panic!("expected rail-backed clamp to 204, got {other:?}"),
        }

        // C3 regression guard: when PMU VOLT owns PRIV-locked VID0_PWM and `VID0_PWM_1` drifted
        // from `saved.vid_pwm1`, `restore_gv100_p0_with_options(..., pmu_owns_vid=true)` restores
        // all clocks & LDIVs and returns `Restored` so PMU VOLT teardown can proceed cleanly.
        let mut drifted = saved_837;
        drifted.vid_pwm1 = 0x65; // original boot duty != live 0x46
        assert_eq!(
            restore_gv100_p0(&mut undervolt_gpu, drifted, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            restore_gv100_p0_with_options(&mut undervolt_gpu, drifted, true, |_| {}),
            P0RestoreOutcome::Restored
        );
        // Split handoff when GPC sits below its saved NDIV (e.g. idle lowered GPC to 74 while
        // orig_ndiv[3] was 148 and PRIV drops host PWM writes after power-cap lowered the rail):
        // restore_gv100_p0_with_options returns ReadyForPmuVoltHandoff without raising GPC yet,
        // allowing PMU to restore the rail first; finish_gv100_p0_phase3_for_rail then raises
        // GPC back to 148 only if the verified restored rail supports 148.
        let mut handoff_gpu = mock_gv100_bar0(BOOT0_GV100);
        handoff_gpu
            .set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 0x52) // drifted rail != saved 0x60
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1)
            .set(
                NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ,
                (74u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
            );
        let mut handoff_saved = drifted;
        handoff_saved.vid_pwm0 = P0_VID_PERIOD;
        handoff_saved.vid_pwm1 = 0x60;
        handoff_saved.orig_ndiv = [74, 74, 74, 148];
        assert_eq!(
            restore_gv100_p0_with_options(&mut handoff_gpu, handoff_saved, true, |_| {}),
            P0RestoreOutcome::ReadyForPmuVoltHandoff
        );
        // GPC must remain at 74 until PMU confirms the restored rail.
        assert_eq!(
            (rd(&mut handoff_gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
        // A derated rail (668.75 mV -> cap 124 < 148) must refuse Phase 3 up-ramp.
        assert_eq!(
            finish_gv100_p0_phase3_for_rail(&mut handoff_gpu, handoff_saved, 668_750, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            (rd(&mut handoff_gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
        // Once PMU confirms nominal boot rail (718.75 mV -> supports up to 172 >= 148), Phase 3
        // completes the upward ramp and confirms Restored.
        assert_eq!(
            finish_gv100_p0_phase3_for_rail(&mut handoff_gpu, handoff_saved, 718_750, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert_eq!(
            (rd(&mut handoff_gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            148
        );

        // Workstation Phase 3 guardband: on `WorkstationStaticNafll`, a 950 mV restored rail
        // backs only up to 172 (so orig_ndiv[3] = 180 must stay Incomplete), while 1000 mV
        // backs GPC=180 and Quadro GV100 slave caps [171, 162, 167] (so XBAR=172 is rejected
        // and [171, 74, 74, 180] completes cleanly).
        let ws_phase3_cal = P0RailCalibration {
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
            ..P0RailCalibration::V100_DEFAULT
        };
        let mut ws_handoff_gpu = mock_gv100_bar0(BOOT0_GV100);
        ws_handoff_gpu
            .set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 0x60) // drifted rail != saved 0x70
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1)
            .set(
                NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ,
                (74u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
            )
            .set(
                NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ,
                (74u32 << 4) | NAFLL_SW_OVERRIDE_NDIV,
            );
        let mut ws_handoff_saved = handoff_saved;
        ws_handoff_saved.vid_pwm1 = 0x70;
        ws_handoff_saved.orig_ndiv = [171, 74, 74, 180];
        assert_eq!(
            restore_gv100_p0_with_options(&mut ws_handoff_gpu, ws_handoff_saved, true, |_| {}),
            P0RestoreOutcome::ReadyForPmuVoltHandoff
        );
        assert_eq!(
            finish_gv100_p0_phase3_for_rail_calibrated(
                &mut ws_handoff_gpu,
                ws_handoff_saved,
                950_000,
                ws_phase3_cal,
                |_| {},
            ),
            P0RestoreOutcome::Incomplete
        );
        let mut ws_xbar_over_saved = ws_handoff_saved;
        ws_xbar_over_saved.orig_ndiv[0] = 172; // exceeds 95% slave cap (171) at GPC=180
        assert_eq!(
            finish_gv100_p0_phase3_for_rail_calibrated(
                &mut ws_handoff_gpu,
                ws_xbar_over_saved,
                1_000_000,
                ws_phase3_cal,
                |_| {},
            ),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            finish_gv100_p0_phase3_for_rail_calibrated(
                &mut ws_handoff_gpu,
                ws_handoff_saved,
                1_000_000,
                ws_phase3_cal,
                |_| {},
            ),
            P0RestoreOutcome::Restored
        );
        assert_eq!(
            (rd(&mut ws_handoff_gpu, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            180
        );
        assert_eq!(
            (rd(&mut ws_handoff_gpu, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            171
        );

        // M2 regression guard: non-default positive slope rounds duty upward (never undervolts)
        // and never emits duty == 0; vid_pwm_to_rail_uv_with_params caps sanity voltage <= 1.5 V.
        let pos_cal = P0RailCalibration {
            pwm_base_uv: 400_000,
            pwm_scale_uv: 900_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::TeslaV100,
        };
        assert_eq!(pos_cal.slave_ndivs(180), [171, 162, 167]);
        assert_eq!(pos_cal.slave_ndivs(184), [174, 165, 171]);
        assert_eq!(pos_cal.slave_ndivs(190), [180, 171, 176]);
        assert_eq!(
            P0RailCalibration::V100_DEFAULT.slave_ndivs(180),
            [P0_XBAR_NDIV, P0_NVD_NDIV, P0_SYS_NDIV]
        );
        let (p, d) = calibrated_vid_period_duty(190, 0x00a0, pos_cal).expect("valid duty");
        assert_eq!(p, 0x00a0);
        assert!(d >= 1);
        assert!(
            vid_pwm_to_rail_uv_with_params(p, d, pos_cal.pwm_base_uv, pos_cal.pwm_scale_uv)
                .unwrap()
                >= crate::gpu::pmu_volt::target_volt_uv_for_ndiv(190)
        );
        assert_eq!(
            vid_pwm_to_rail_uv_with_params(0xa0, 0, 1_800_000, -1_000_000),
            None
        );

        // Exact-rail V/F guardband (no +half-step rounding up):
        // - base=298k, scale=1000k, period=160, duty=76 decodes 773,000 uV (< 775,000 uV for 177),
        //   so exact cap is 176; base=300k decodes 775,000 uV and authorizes 177.
        assert_eq!(
            rail_backed_max_gpc_ndiv_with_params(160, 76, 298_000, 1_000_000),
            Some(176)
        );
        assert_eq!(
            rail_backed_max_gpc_ndiv_with_params(160, 76, 300_000, 1_000_000),
            Some(177)
        );

        // Overshoot / strict curve-backing guard:
        // - base=400 mV, scale=900 mV, period=160: NDIV 217 ceil-rounds to duty 116 (1,052,500 uV
        //   > MAX_SAFE_VOLT_UV), so candidate selection rejects 217 instead of stepping back to
        //   undervolted duty 115 (1,046,875 uV < 1,050,000 uV). Boost walks down to 216 (duty 114,
        //   1,041,250 uV >= 1,037,500 uV) and caches 114 immediately.
        assert_eq!(calibrated_vid_period_duty(217, 0x00a0, pos_cal), None);
        assert_eq!(
            calibrated_vid_period_duty(216, 0x00a0, pos_cal),
            Some((0x00a0, 114))
        );
        let mut overshoot_gpu = MockGv100::new(BOOT0_GV100);
        overshoot_gpu.regs.insert(VID0_PWM_0, P0_VID_PERIOD);
        match boost_gv100_p0_calibrated(&mut overshoot_gpu, 217, pos_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(rd(&mut overshoot_gpu, VID0_PWM_1) & 0x0fff, 114);
                assert_eq!(saved.cur_gpc_ndiv, 216);
                assert_eq!(saved.cur_vid_duty, 114);
            }
            other => panic!("expected rail-backed 216 after overshoot walk-down, got {other:?}"),
        }

        // Coarse period=10 step-back guard: duty 8 = 1,120,000 uV (> MAX_SAFE_VOLT_UV) and
        // duty 7 = 1,030,000 uV (< 1,050,000 uV for 217 and < 1,037,500 uV for 216).
        // Exact rail_backed returns 215 (never 217), and candidate selection rejects 217/216
        // so boost grants 215 on duty 7 (1,030,000 uV >= 1,018,750 uV).
        assert_eq!(
            rail_backed_max_gpc_ndiv_with_params(10, 7, pos_cal.pwm_base_uv, pos_cal.pwm_scale_uv),
            Some(215)
        );
        assert_eq!(calibrated_vid_period_duty(217, 10, pos_cal), None);
        assert_eq!(calibrated_vid_period_duty(216, 10, pos_cal), None);
        assert_eq!(calibrated_vid_period_duty(215, 10, pos_cal), Some((10, 7)));
        let mut coarse_gpu = MockGv100::new(BOOT0_GV100);
        coarse_gpu.regs.insert(VID0_PWM_0, 10);
        coarse_gpu.regs.insert(VID0_PWM_1, 4);
        match boost_gv100_p0_calibrated(&mut coarse_gpu, 217, pos_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(rd(&mut coarse_gpu, VID0_PWM_1) & 0x0fff, 7);
                assert_eq!(saved.cur_gpc_ndiv, 215);
                assert_eq!(saved.cur_vid_duty, 7);
            }
            other => panic!("expected rail-backed 215 on coarse period=10, got {other:?}"),
        }

        // Pre-write nominal rail guard & mismatch reconciliation: requesting NDIV 173 with
        // default calibration (duty 72 -> 750 mV -> backs only 172) must ramp GPC down to 172
        // BEFORE lowering VID0_PWM_1, leave cur_vid_duty unknown (hw holds 72 while 172 wants 71),
        // and reconcile 72 -> 71 on the next cool tick.
        struct RecordGpcOnVidWrite {
            inner: MockGv100,
            gpc_at_vid_write: Option<u32>,
        }
        impl RegisterIo for RecordGpcOnVidWrite {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == VID0_PWM_1 {
                    let gpc = (self
                        .inner
                        .read32(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ)
                        .unwrap()
                        >> 4)
                        & 0x1ff;
                    self.gpc_at_vid_write = Some(gpc);
                }
                self.inner.write32(offset, value)
            }
        }
        let mut pre_inner = MockGv100::new(BOOT0_GV100);
        assert!(matches!(
            boost_gv100_p0(&mut pre_inner, 190, |_| {}),
            P0BoostStatus::Boosted { .. }
        ));
        let mut pre_gpu = RecordGpcOnVidWrite {
            inner: pre_inner,
            gpc_at_vid_write: None,
        };
        // Stepping down 190 -> 172 must lower GPC to 172 BEFORE lowering VID0_PWM_1
        // from 86 (837.5 mV) to 71 (743.75 mV); and stepping to 173 programs duty 73
        // (756.25 mV) matching `target_volt_uv_for_ndiv(173)`.
        match boost_gv100_p0(&mut pre_gpu, 172, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 172);
                assert_eq!(pre_gpu.gpc_at_vid_write, Some(172));
                assert_eq!(rd(&mut pre_gpu, VID0_PWM_1) & 0x0fff, 71);
                assert_eq!(saved.cur_vid_duty, 71);
            }
            other => panic!("expected pre-write rail-backed ramp to 172, got {other:?}"),
        }
        match boost_gv100_p0(&mut pre_gpu, 173, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 173);
                assert_eq!(rd(&mut pre_gpu, VID0_PWM_1) & 0x0fff, 73);
                assert_eq!(saved.cur_vid_duty, 73);
            }
            other => panic!("expected rail-backed boost to 173, got {other:?}"),
        }

        // PRIV-locked VID0_PWM Unchanged regression: when live rail sits above the candidate
        // (e.g. duty 96 = 900 mV, ignoring direct PWM writes), thermal downclock, reconcile, and
        // upclock ticks must keep `cur_vid_duty == VID_DUTY_UNKNOWN` (never falsely caching
        // `next_duty`), while upclock still succeeds because the live rail backs the target.
        let mut locked_gpu = mock_gv100_bar0(BOOT0_GV100);
        locked_gpu
            .set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 96) // 900 mV (backs up to NDIV 204)
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1);
        let mut locked_saved = match boost_gv100_p0(&mut locked_gpu, 200, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 200);
                // Hardware holds 96 while NDIV 200 wants 90 -> unknown.
                assert_eq!(saved.cur_vid_duty, VID_DUTY_UNKNOWN);
                saved
            }
            other => panic!("expected PRIV-locked 200 boost, got {other:?}"),
        };
        // Same-tier reconcile tick: write returns Unchanged, duty still 96 != 90 -> remains unknown.
        locked_gpu.set(THERM_TEMP_C, 40);
        assert_eq!(
            thermal_tick_gv100_p0(&mut locked_gpu, &mut locked_saved, |_| {}),
            None
        );
        assert_eq!(locked_saved.cur_vid_duty, VID_DUTY_UNKNOWN);
        // Hot downclock tick (200 -> 184): write returns Unchanged -> remains unknown.
        locked_gpu.set(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        assert_eq!(
            thermal_tick_gv100_p0(&mut locked_gpu, &mut locked_saved, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(locked_saved.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(locked_saved.cur_vid_duty, VID_DUTY_UNKNOWN);
        // Cool upclock tick (184 -> 200): live rail 900 mV backs 200 so clock ramps up,
        // while PWM registers still hold 96 != 90 -> cur_vid_duty stays unknown.
        locked_gpu.set(THERM_TEMP_C, TEMP_WARM_EXIT_C);
        assert_eq!(
            thermal_tick_gv100_p0(&mut locked_gpu, &mut locked_saved, |_| {}),
            Some((TEMP_WARM_EXIT_C, ndiv_to_khz(200)))
        );
        assert_eq!(locked_saved.cur_gpc_ndiv, 200);
        assert_eq!(locked_saved.cur_vid_duty, VID_DUTY_UNKNOWN);

        // Undershoot/saturation guard: base=300 mV, scale=700 mV, period=160 caps at 1,000,000 uV.
        // Candidate selection rejects 217..=213 and boost walks down to 212 (duty 159 -> 995,625 uV
        // >= 993,750 uV).
        let sat_cal = P0RailCalibration {
            pwm_base_uv: 300_000,
            pwm_scale_uv: 700_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            ..P0RailCalibration::V100_DEFAULT
        };
        assert_eq!(calibrated_vid_period_duty(217, 0x00a0, sat_cal), None);
        assert_eq!(calibrated_vid_period_duty(213, 0x00a0, sat_cal), None);
        assert_eq!(
            calibrated_vid_period_duty(212, 0x00a0, sat_cal),
            Some((0x00a0, 159))
        );
        let mut sat_gpu = MockGv100::new(BOOT0_GV100);
        sat_gpu.regs.insert(VID0_PWM_0, P0_VID_PERIOD);
        match boost_gv100_p0_calibrated(&mut sat_gpu, 217, sat_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(rd(&mut sat_gpu, VID0_PWM_1) & 0x0fff, 159);
                assert_eq!(saved.cur_gpc_ndiv, 212);
                assert_eq!(saved.cur_vid_duty, 159);
            }
            other => panic!("expected rail-backed 212 on saturated Applied write, got {other:?}"),
        }

        // Out-of-range calibration (entire PWM range > MAX_SAFE_VOLT_UV) must reject before writing.
        let bad_cal = P0RailCalibration {
            pwm_base_uv: 1_200_000,
            pwm_scale_uv: 100_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            ..P0RailCalibration::V100_DEFAULT
        };
        assert_eq!(calibrated_vid_period_duty(190, 0x00a0, bad_cal), None);
        let mut bad_gpu = MockGv100::new(BOOT0_GV100);
        let orig_pwm1 = rd(&mut bad_gpu, VID0_PWM_1);
        assert_eq!(
            boost_gv100_p0_calibrated(&mut bad_gpu, 190, bad_cal, |_| {}),
            P0BoostStatus::InvalidTarget(190)
        );
        assert_eq!(rd(&mut bad_gpu, VID0_PWM_1), orig_pwm1);

        // `slave_ndivs` clamps in `u32` before casting to `u16` (no wraparound on large inputs).
        let big_cal = P0RailCalibration {
            slave_ratio_pct: [200, 200, 200],
            ..P0RailCalibration::V100_DEFAULT
        };
        assert_eq!(
            big_cal.slave_ndivs(32_800),
            [P0_XBAR_NDIV, P0_NVD_NDIV, P0_SYS_NDIV]
        );

        // Workstation static-NAFLL profile: 180 -> 1000 mV (0x70), 188 -> 1050 mV (0x78),
        // and requesting 200 on a 1050 mV rail clamps to 188 even when VID0_PWM already reads 0x78.
        let ws_cal = P0RailCalibration {
            pwm_base_uv: 300_000,
            pwm_scale_uv: 1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
        };
        assert_eq!(
            calibrated_vid_period_duty(180, 0x00a0, ws_cal),
            Some((0x00a0, 0x70))
        );
        assert_eq!(
            calibrated_vid_period_duty(184, 0x00a0, ws_cal),
            Some((0x00a0, 0x74))
        );
        assert_eq!(
            calibrated_vid_period_duty(188, 0x00a0, ws_cal),
            Some((0x00a0, 0x78))
        );

        let mut ws_gpu = MockGv100::new(BOOT0_GV100);
        ws_gpu.regs.insert(VID0_PWM_0, 0xa0);
        ws_gpu.regs.insert(VID0_PWM_1, 0x78); // 1050 mV
        ws_gpu.regs.insert(THERM_TEMP_C, 50);
        let mut ws_saved = match boost_gv100_p0_calibrated(&mut ws_gpu, 200, ws_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => saved,
            other => panic!("expected workstation boost capped to 188, got {other:?}"),
        };
        assert_eq!(ws_saved.cur_gpc_ndiv, 188);
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            178
        );
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            174
        );
        // Enter Hot tier (81 C -> GPC 160): XBAR/NVD/SYS step down to [152, 144, 148].
        ws_gpu.regs.insert(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut ws_gpu, &mut ws_saved, ws_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(ws_saved.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            152
        );
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            144
        );
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            148
        );
        // Cool back down to Full tier: XBAR/NVD/SYS ramp back up to [178, 169, 174].
        ws_gpu.regs.insert(THERM_TEMP_C, TEMP_WARM_EXIT_C);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut ws_gpu, &mut ws_saved, ws_cal, |_| {}),
            Some((TEMP_WARM_EXIT_C, ndiv_to_khz(188)))
        );
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            178
        );
        assert_eq!(
            ((ws_gpu.regs[&(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            174
        );

        // PRIV-locked Quadro GV100 rail verification at 1000 mV (0x70) and 1050 mV (0x78):
        // requesting 188 at 1000 mV clamps to 180 with [171, 162, 167] slave fabric clocks,
        // and requesting 200 at 1050 mV clamps to 188 with [178, 169, 174].
        let mut ws_locked = mock_gv100_bar0(BOOT0_GV100);
        ws_locked
            .set(VID0_PWM_0, 0xa0)
            .set(VID0_PWM_1, 0x70) // 1000 mV
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1);
        match boost_gv100_p0_calibrated(&mut ws_locked, 188, ws_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 180);
                assert_eq!(
                    ((ws_locked.get(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) & NAFLL_NDIV_MASK) >> 4)
                        as u16,
                    171
                );
                assert_eq!(
                    ((ws_locked.get(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ) & NAFLL_NDIV_MASK) >> 4)
                        as u16,
                    162
                );
                assert_eq!(
                    ((ws_locked.get(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ) & NAFLL_NDIV_MASK) >> 4)
                        as u16,
                    167
                );
            }
            other => panic!("expected PRIV-locked 1000 mV clamp to 180, got {other:?}"),
        }
        ws_locked.set(VID0_PWM_1, 0x78); // 1050 mV
        match boost_gv100_p0_calibrated(&mut ws_locked, 200, ws_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 188);
            }
            other => panic!("expected PRIV-locked 1050 mV clamp to 188, got {other:?}"),
        }
    }

    #[test]
    fn thermal_tick_reconciles_partial_slave_ramp_before_lowering_voltage() {
        struct FaultySlaveGpu {
            inner: MockGv100,
            fail_write_off: Option<u32>,
            lock_vid: bool,
            writes: std::vec::Vec<(u32, u32)>,
        }
        impl RegisterIo for FaultySlaveGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes.push((offset, value));
                if self.fail_write_off == Some(offset) {
                    return Err(NvStatus(0x40));
                }
                if self.lock_vid && (offset == VID0_PWM_0 || offset == VID0_PWM_1) {
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }

        let ws_cal = P0RailCalibration {
            pwm_base_uv: 300_000,
            pwm_scale_uv: 1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
        };
        let mut inner = MockGv100::new(BOOT0_GV100);
        inner.regs.insert(VID0_PWM_0, 0xa0);
        inner.regs.insert(VID0_PWM_1, 0x78); // 1050 mV
        inner.regs.insert(THERM_TEMP_C, 50);
        let mut gpu = FaultySlaveGpu {
            inner,
            fail_write_off: None,
            lock_vid: false,
            writes: std::vec::Vec::new(),
        };
        let mut saved = match boost_gv100_p0_calibrated(&mut gpu, 188, ws_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => saved,
            other => panic!("expected initial workstation boost, got {other:?}"),
        };

        // Enter Hot (81 C): GPC=160, XBAR=152, NVD=144, SYS=148, VID=0x68 (950 mV).
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(saved.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x68);

        // Cool tick -> Full (188): fail NVD write after XBAR already stepped 152 -> 168.
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_WARM_EXIT_C);
        gpu.fail_write_off = Some(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            None
        );
        assert_eq!(saved.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(saved.tier, ThermalTier::Hot);
        assert!(saved.slave_clocks_dirty());
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x78); // raised to 1050 mV
        assert_eq!(
            ((gpu.inner.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            168
        );

        // Reversal back to Hot (GPC already 160 == target): if XBAR down-ramp fails,
        // voltage MUST remain at 0x78 (1050 mV) instead of dropping while XBAR is 168.
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        gpu.fail_write_off = Some(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            None
        );
        assert!(saved.slave_clocks_dirty());
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x78);

        // Once XBAR is writable again, Hot tick MUST ramp XBAR 168 -> 152 BEFORE dropping
        // VID0_PWM_1 0x78 -> 0x68, and clear the dirty flag.
        gpu.fail_write_off = None;
        gpu.writes.clear();
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert!(!saved.slave_clocks_dirty());
        assert_eq!(saved.known_vid_duty(), Some(0x68));
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x68);
        assert_eq!(
            ((gpu.inner.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            152
        );
        let xbar_pos = gpu
            .writes
            .iter()
            .position(|&(off, _)| off == NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)
            .expect("expected XBAR down-ramp write");
        let vid_pos = gpu
            .writes
            .iter()
            .position(|&(off, _)| off == VID0_PWM_1)
            .expect("expected VID0_PWM_1 downstep write");
        assert!(
            xbar_pos < vid_pos,
            "XBAR down-ramp must complete before lowering VID0_PWM_1"
        );

        // PRIV-locked rail where `volt_synced == true` and `tier == Hot`: a partial XBAR=168
        // left by a failed cool tick must still be reconciled back to 152 on the next Hot tick.
        gpu.lock_vid = true;
        gpu.inner.regs.insert(VID0_PWM_1, 0x78);
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_WARM_EXIT_C);
        gpu.fail_write_off = Some(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            None
        );
        assert!(saved.slave_clocks_dirty());
        // Pretend VID already matched Hot duty so `volt_synced == true` on the Hot reversal tick.
        saved.set_vid_duty(0x68, true);
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        gpu.fail_write_off = None;
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert!(!saved.slave_clocks_dirty());
        assert_eq!(
            ((gpu.inner.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            152
        );
    }

    #[test]
    fn thermal_tick_verifies_nafll_readback_before_lowering_voltage() {
        struct DropOrFaultNafllGpu {
            inner: MockGv100,
            drop_write_off: Option<u32>,
            fail_read_off: Option<u32>,
            fail_read_after_writes: usize,
            write_count: usize,
        }
        impl RegisterIo for DropOrFaultNafllGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if self.fail_read_off == Some(offset)
                    && self.write_count >= self.fail_read_after_writes
                {
                    return Ok(u32::MAX);
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.write_count += 1;
                if self.drop_write_off == Some(offset) {
                    // Silently drop store while still returning Ok(()).
                    return Ok(());
                }
                self.inner.write32(offset, value)
            }
        }

        let ws_cal = P0RailCalibration {
            pwm_base_uv: 300_000,
            pwm_scale_uv: 1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
        };
        let mut inner = MockGv100::new(BOOT0_GV100);
        inner.regs.insert(VID0_PWM_0, 0xa0);
        inner.regs.insert(VID0_PWM_1, 0x78); // 1050 mV
        inner.regs.insert(THERM_TEMP_C, 50);
        let mut gpu = DropOrFaultNafllGpu {
            inner,
            drop_write_off: None,
            fail_read_off: None,
            fail_read_after_writes: usize::MAX,
            write_count: 0,
        };
        let mut saved = match boost_gv100_p0_calibrated(&mut gpu, 188, ws_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => saved,
            other => panic!("expected initial workstation boost, got {other:?}"),
        };

        // 1) Silently dropped XBAR down-ramp store during Full (188) -> Hot (160):
        //    must NOT lower VID0_PWM_1, clear dirty flag, or advance tier while XBAR stays 178.
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        gpu.drop_write_off = Some(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            None
        );
        assert_eq!(saved.tier, ThermalTier::Full);
        assert_eq!(saved.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert!(saved.slave_clocks_dirty());
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x78);
        assert_eq!(
            ((gpu.inner.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            178
        );

        // Once XBAR accepts writes, the retry tick lowers XBAR to 152, confirms readback,
        // clears dirty, lowers VID0_PWM_1 to 0x68, and transitions to Hot.
        gpu.drop_write_off = None;
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(saved.tier, ThermalTier::Hot);
        assert!(!saved.slave_clocks_dirty());
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x68);
        assert_eq!(
            ((gpu.inner.regs[&(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ)] & NAFLL_NDIV_MASK) >> 4) as u16,
            152
        );

        // 2) Cool back to Full (188), then trigger Hot with XBAR post-write readback returning
        //    0xffff_ffff: must NOT lower voltage or clear dirty until readback succeeds.
        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_WARM_EXIT_C);
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            Some((TEMP_WARM_EXIT_C, ndiv_to_khz(188)))
        );
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x78);

        gpu.inner.regs.insert(THERM_TEMP_C, TEMP_HOT_ENTER_C);
        gpu.write_count = 0;
        gpu.fail_read_off = Some(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ);
        // Full (188/178/169/174) -> Hot (160/152/144/148) performs 2 steps x 4 domains = 8 writes;
        // fail XBAR readback once all 8 down-ramp writes have run.
        gpu.fail_read_after_writes = 8;
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            None
        );
        assert_eq!(saved.tier, ThermalTier::Full);
        assert!(saved.slave_clocks_dirty());
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x78);

        // Once XBAR readback recovers, the next Hot tick confirms [152, 144, 148, 160],
        // lowers VID0_PWM_1 to 0x68, clears dirty, and transitions to Hot.
        gpu.fail_read_off = None;
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut gpu, &mut saved, ws_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert_eq!(saved.tier, ThermalTier::Hot);
        assert!(!saved.slave_clocks_dirty());
        assert_eq!(gpu.inner.regs[&VID0_PWM_1], 0x68);
    }

    #[test]
    fn phase3_bar0_retry_succeeds_on_priv_locked_hardware_without_replaying_post_raise_pwm() {
        let mut hw = mock_gv100_bar0(BOOT0_GV100);
        // Hardware has already had its LOGIC rail restored by PMU VOLT to boot duty 0x3b
        // (668.75 mV), while `saved` carries the post-raise snapshot PWM (0x60 = 900 mV).
        // GPC currently sits idle at 74 below saved boot NDIV 100 (backed by 668.75 mV -> cap 124).
        hw.set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 0x3b)
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1)
            .set(LDIV_0, 0x8710_0001)
            .set(LDIV_1, 0x8710_0001)
            .set(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
            .set(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
            .set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc);

        let saved = SavedP0State {
            vid_pwm0: P0_VID_PERIOD,
            vid_pwm1: 0x60, // post-raise snapshot PWM
            ldiv0: 0x8710_0001,
            ldiv1: 0x8710_0001,
            orig_ndiv: [74, 74, 74, 100],
            max_gpc_ndiv: 204,
            cur_gpc_ndiv: 74,
            cur_vid_duty: 0x60,
            tier: ThermalTier::Full,
        };

        // Ordinary `restore_gv100_p0` fails on PRIV-locked hardware because `saved.vid_pwm1`
        // (0x60) does not match restored live PWM (0x3b) and host writes are dropped.
        assert_eq!(
            restore_gv100_p0(&mut hw, saved, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            (rd(&mut hw, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );

        let expected_pwm = capture_live_vid_pwm(&mut hw);
        assert_eq!(expected_pwm, Some((P0_VID_PERIOD, 0x3b)));
        hw.writes.clear();
        let phase3 = PendingP0Phase3 {
            rail_uv: 668_750,
            expected_pwm,
            rail_cal: None,
        };
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm(&mut hw, saved, phase3, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert_eq!(
            (rd(&mut hw, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            100
        );
        assert!(
            !hw.writes
                .iter()
                .any(|&(off, _)| off == VID0_PWM_0 || off == VID0_PWM_1),
            "Phase 3 BAR0 retry must not replay host VID0_PWM writes"
        );
    }

    #[test]
    fn phase3_bar0_retry_fails_closed_when_expected_pwm_missing_mismatched_triggered_or_faulted() {
        let saved = SavedP0State {
            vid_pwm0: P0_VID_PERIOD,
            vid_pwm1: 0x60,
            ldiv0: 0x8710_0001,
            ldiv1: 0x8710_0001,
            orig_ndiv: [74, 74, 74, 100],
            max_gpc_ndiv: 204,
            cur_gpc_ndiv: 74,
            cur_vid_duty: 0x60,
            tier: ThermalTier::Full,
        };
        let make_hw = |pwm0: u32, pwm1: u32| {
            let mut hw = mock_gv100_bar0(BOOT0_GV100);
            hw.set(VID0_PWM_0, pwm0)
                .set(VID0_PWM_1, pwm1)
                .set_read_only(VID0_PWM_0)
                .set_read_only(VID0_PWM_1)
                .set(LDIV_0, 0x8710_0001)
                .set(LDIV_1, 0x8710_0001)
                .set(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
                .set(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
                .set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
                .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc);
            hw
        };

        // Missing expected_pwm -> fail closed.
        let mut hw = make_hw(P0_VID_PERIOD, 0x3b);
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm(
                &mut hw,
                saved,
                PendingP0Phase3 {
                    rail_uv: 668_750,
                    expected_pwm: None,
                    rail_cal: None,
                },
                |_| {},
            ),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            (rd(&mut hw, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );

        // Mismatched duty -> fail closed.
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm(
                &mut hw,
                saved,
                PendingP0Phase3 {
                    rail_uv: 668_750,
                    expected_pwm: Some((P0_VID_PERIOD, 0x3c)),
                    rail_cal: None,
                },
                |_| {},
            ),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            (rd(&mut hw, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );

        // Trigger bit set, PRI fault, bus error, or zero period -> capture returns None & retry fails closed.
        for (pwm0, pwm1) in [
            (P0_VID_PERIOD, VID_PWM_TRIGGER | 0x3b),
            (0xbadf_5040, 0x3b),
            (P0_VID_PERIOD, u32::MAX),
            (0, 0x3b),
            (P0_VID_PERIOD, P0_VID_PERIOD + 1),
        ] {
            let mut bad = make_hw(pwm0, pwm1);
            assert_eq!(capture_live_vid_pwm(&mut bad), None);
            assert_eq!(
                retry_gv100_p0_phase3_with_bar0_pwm(
                    &mut bad,
                    saved,
                    PendingP0Phase3 {
                        rail_uv: 668_750,
                        expected_pwm: Some((P0_VID_PERIOD, 0x3b)),
                        rail_cal: None,
                    },
                    |_| {},
                ),
                P0RestoreOutcome::Incomplete
            );
            assert_eq!(
                (rd(&mut bad, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                74
            );
        }
    }

    #[test]
    fn phase3_bar0_retry_calibrated_enforces_workstation_vf_and_slave_caps() {
        let ws_cal = P0RailCalibration {
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
            ..P0RailCalibration::V100_DEFAULT
        };
        let make_hw = |duty: u32| {
            let mut hw = mock_gv100_bar0(BOOT0_GV100);
            hw.set(VID0_PWM_0, P0_VID_PERIOD)
                .set(VID0_PWM_1, duty)
                .set_read_only(VID0_PWM_0)
                .set_read_only(VID0_PWM_1)
                .set(LDIV_0, 0x8710_0001)
                .set(LDIV_1, 0x8710_0001)
                .set(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
                .set(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
                .set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc)
                .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (74u32 << 4) | 0xc);
            hw
        };
        let saved = SavedP0State {
            vid_pwm0: P0_VID_PERIOD,
            vid_pwm1: 0x78, // post-raise snapshot PWM
            ldiv0: 0x8710_0001,
            ldiv1: 0x8710_0001,
            orig_ndiv: [171, 74, 74, 180],
            max_gpc_ndiv: 188,
            cur_gpc_ndiv: 74,
            cur_vid_duty: 0x78,
            tier: ThermalTier::Full,
        };

        // At 950 mV (duty 0x68), Tesla's default curve would allow GPC=180, but WorkstationStaticNafll
        // caps at 172: both calibrated and persisted-rail_cal BAR0 retries must fail closed.
        let mut hw_950 = make_hw(0x68);
        let p3_950 = PendingP0Phase3 {
            rail_uv: 950_000,
            expected_pwm: Some((P0_VID_PERIOD, 0x68)),
            rail_cal: Some(ws_cal),
        };
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm_calibrated(
                &mut hw_950,
                saved,
                p3_950,
                ws_cal,
                |_| {}
            ),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm(&mut hw_950, saved, p3_950, |_| {}),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            (rd(&mut hw_950, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );

        // At 1000 mV (duty 0x70), WorkstationStaticNafll backs GPC=180 and XBAR=171 (95%),
        // rejecting XBAR=172 while completing [171, 74, 74, 180] with 0 VID0_PWM writes.
        let mut hw_1000 = make_hw(0x70);
        hw_1000.writes.clear();
        let p3_1000 = PendingP0Phase3 {
            rail_uv: 1_000_000,
            expected_pwm: Some((P0_VID_PERIOD, 0x70)),
            rail_cal: Some(ws_cal),
        };
        let mut saved_xbar_over = saved;
        saved_xbar_over.orig_ndiv[0] = 172;
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm_calibrated(
                &mut hw_1000,
                saved_xbar_over,
                p3_1000,
                ws_cal,
                |_| {},
            ),
            P0RestoreOutcome::Incomplete
        );
        assert_eq!(
            retry_gv100_p0_phase3_with_bar0_pwm(&mut hw_1000, saved, p3_1000, |_| {}),
            P0RestoreOutcome::Restored
        );
        assert_eq!(
            (rd(&mut hw_1000, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            180
        );
        assert_eq!(
            (rd(&mut hw_1000, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            171
        );
        assert!(
            !hw_1000
                .writes
                .iter()
                .any(|&(off, _)| off == VID0_PWM_0 || off == VID0_PWM_1),
            "calibrated Phase 3 BAR0 retry must not replay host VID0_PWM writes"
        );
    }

    #[test]
    fn boost_downclock_silently_dropped_store_aborts_before_lowering_vid_pwm() {
        // Negative-slope calibration (`1_400_000 - 1_000_000 * duty / 160`):
        // - NDIV 217 needs 1_050_000 uV -> duty 56 (1_050_000 uV)
        // - NDIV 216 needs 1_035_576 uV -> duty 58 (1_037_500 uV, does NOT back 217)
        // If GPC sits at 217 and `NAFLL_GPC` silently drops the downclock store (write returns
        // Ok(()) without changing hardware), Step 0 readback must abort with a retryable
        // `NafllNotReady(NAFLL_GPC)` and leave `VID0_PWM` untouched.
        let neg_cal = P0RailCalibration {
            pwm_base_uv: 1_400_000,
            pwm_scale_uv: -1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            ..P0RailCalibration::V100_DEFAULT
        };
        assert_eq!(
            calibrated_vid_period_duty(217, P0_VID_PERIOD, neg_cal),
            Some((P0_VID_PERIOD, 56))
        );
        assert_eq!(
            calibrated_vid_period_duty(216, P0_VID_PERIOD, neg_cal),
            Some((P0_VID_PERIOD, 58))
        );

        let mut hw = mock_gv100_bar0(BOOT0_GV100);
        hw.set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 56)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (217u32 << 4) | 0xc)
            .set_read_only(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ);
        hw.writes.clear();

        assert_eq!(
            boost_gv100_p0_calibrated(&mut hw, 216, neg_cal, |_| {}),
            P0BoostStatus::NafllNotReady(NAFLL_GPC)
        );
        assert_eq!(rd(&mut hw, VID0_PWM_1), 56);
        assert!(
            !hw.writes
                .iter()
                .any(|&(off, _)| off == VID0_PWM_0 || off == VID0_PWM_1),
            "VID0_PWM must not be lowered when NAFLL downclock readback stays above target"
        );
    }

    #[test]
    fn thermal_tick_downclock_silently_dropped_store_withholds_pwm_and_retries() {
        let neg_cal = P0RailCalibration {
            pwm_base_uv: 1_400_000,
            pwm_scale_uv: -1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            ..P0RailCalibration::V100_DEFAULT
        };
        let (period, duty_217) = calibrated_vid_period_duty(217, P0_VID_PERIOD, neg_cal).unwrap();
        let (_, duty_hot) =
            calibrated_vid_period_duty(HOT_GPC_NDIV, P0_VID_PERIOD, neg_cal).unwrap();
        assert_ne!(duty_217, duty_hot);

        let mut hw = mock_gv100_bar0(BOOT0_GV100);
        hw.set(VID0_PWM_0, period)
            .set(VID0_PWM_1, duty_217)
            .set(THERM_TEMP_C, TEMP_HOT_ENTER_C)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (217u32 << 4) | 0xc)
            .set_read_only(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ);
        let mut state = SavedP0State {
            orig_ndiv: [160, 160, 160, 160],
            vid_pwm0: period,
            vid_pwm1: duty_217,
            ldiv0: P0_LDIV_VAL,
            ldiv1: P0_LDIV_VAL,
            max_gpc_ndiv: 217,
            cur_gpc_ndiv: 217,
            cur_vid_duty: duty_217,
            tier: ThermalTier::Full,
        };
        hw.writes.clear();

        // Silently dropped NAFLL downclock store must NOT lower VID0_PWM, must keep
        // `cur_gpc_ndiv` at live 217, and must keep tier at Full so a later hot tick retries.
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut hw, &mut state, neg_cal, |_| {}),
            None
        );
        assert_eq!(state.cur_gpc_ndiv, 217);
        assert_eq!(state.tier, ThermalTier::Full);
        assert_eq!(state.cur_vid_duty, duty_217);
        assert_eq!(rd(&mut hw, VID0_PWM_1), duty_217);
        assert!(
            !hw.writes
                .iter()
                .any(|&(off, _)| off == VID0_PWM_0 || off == VID0_PWM_1),
            "thermal tick must not lower VID0_PWM when NAFLL downclock readback stays at 217"
        );

        // Once NAFLL writes take effect, the next hot tick confirms HOT_GPC_NDIV and lowers PWM.
        let mut writable_hw = mock_gv100_bar0(BOOT0_GV100);
        writable_hw.regs = hw.regs.clone();
        let applied =
            thermal_tick_gv100_p0_calibrated(&mut writable_hw, &mut state, neg_cal, |_| {});
        assert_eq!(applied, Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV))));
        assert_eq!(state.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(state.tier, ThermalTier::Hot);
        assert_eq!(state.cur_vid_duty, duty_hot);
        assert_eq!(rd(&mut writable_hw, VID0_PWM_1), duty_hot);
    }

    #[test]
    fn thermal_tick_downclock_reads_live_ndiv_first_never_steps_above_live_and_defers_on_fault() {
        let neg_cal = P0RailCalibration {
            pwm_base_uv: 1_400_000,
            pwm_scale_uv: -1_000_000,
            max_gpc_ndiv: MAX_WORKSTATION_GPC_NDIV,
            ..P0RailCalibration::V100_DEFAULT
        };
        let (period, duty_217) = calibrated_vid_period_duty(217, P0_VID_PERIOD, neg_cal).unwrap();
        let (_, duty_hot) =
            calibrated_vid_period_duty(HOT_GPC_NDIV, P0_VID_PERIOD, neg_cal).unwrap();

        let make_state = || SavedP0State {
            orig_ndiv: [160; 4],
            vid_pwm0: period,
            vid_pwm1: duty_217,
            ldiv0: P0_LDIV_VAL,
            ldiv1: P0_LDIV_VAL,
            max_gpc_ndiv: 217,
            cur_gpc_ndiv: 217, // stale higher cache after an earlier unreadable post-ramp readback
            cur_vid_duty: duty_217,
            tier: ThermalTier::Full,
        };

        // 1) Unreadable live NAFLL NDIV (bus error): fail closed & defer — zero clock writes,
        //    zero PWM writes, `cur_gpc_ndiv` and `tier` unchanged so the next hot tick retries.
        let mut fault_hw = mock_gv100_bar0(BOOT0_GV100);
        fault_hw
            .set(VID0_PWM_0, period)
            .set(VID0_PWM_1, duty_217)
            .set(THERM_TEMP_C, TEMP_HOT_ENTER_C)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, u32::MAX);
        fault_hw.writes.clear();
        let mut st_fault = make_state();
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut fault_hw, &mut st_fault, neg_cal, |_| {}),
            None
        );
        assert!(fault_hw.writes.is_empty());
        assert_eq!(st_fault.cur_gpc_ndiv, 217);
        assert_eq!(st_fault.tier, ThermalTier::Full);
        assert_eq!(st_fault.cur_vid_duty, duty_217);

        // 2) Live hardware is partially downclocked at 180 (`> HOT_GPC_NDIV`, `< stale 217`):
        //    retry ramps strictly downward from 180 (never writing an NDIV above 180) and then
        //    updates PWM once `HOT_GPC_NDIV` is confirmed.
        let mut mid_hw = mock_gv100_bar0(BOOT0_GV100);
        mid_hw
            .set(VID0_PWM_0, period)
            .set(VID0_PWM_1, duty_217)
            .set(THERM_TEMP_C, TEMP_HOT_ENTER_C)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (180u32 << 4) | 0xc);
        mid_hw.writes.clear();
        let mut st_mid = make_state();
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut mid_hw, &mut st_mid, neg_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        let gpc_writes: std::vec::Vec<u16> = mid_hw
            .writes
            .iter()
            .filter(|&&(off, _)| off == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ)
            .map(|&(_, v)| ((v >> 4) & 0x1ff) as u16)
            .collect();
        assert!(!gpc_writes.is_empty());
        assert!(
            gpc_writes.iter().all(|&ndiv| ndiv < 180),
            "retry downclock must never step above live NDIV 180: {gpc_writes:?}"
        );
        assert_eq!(*gpc_writes.last().unwrap(), HOT_GPC_NDIV);
        assert_eq!(st_mid.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(st_mid.tier, ThermalTier::Hot);
        assert_eq!(st_mid.cur_vid_duty, duty_hot);

        // 3) Live hardware is already at `HOT_GPC_NDIV` (`<= next_ndiv`): skip clock writes,
        //    sync `cur_gpc_ndiv`, and complete the PWM update cleanly.
        let mut done_hw = mock_gv100_bar0(BOOT0_GV100);
        done_hw
            .set(VID0_PWM_0, period)
            .set(VID0_PWM_1, duty_217)
            .set(THERM_TEMP_C, TEMP_HOT_ENTER_C)
            .set(
                NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ,
                (u32::from(HOT_GPC_NDIV) << 4) | 0xc,
            );
        done_hw.writes.clear();
        let mut st_done = make_state();
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut done_hw, &mut st_done, neg_cal, |_| {}),
            Some((TEMP_HOT_ENTER_C, ndiv_to_khz(HOT_GPC_NDIV)))
        );
        assert!(
            !done_hw
                .writes
                .iter()
                .any(|&(off, _)| off == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ),
            "already-lowered hardware must skip NAFLL clock writes"
        );
        assert_eq!(st_done.cur_gpc_ndiv, HOT_GPC_NDIV);
        assert_eq!(st_done.tier, ThermalTier::Hot);
        assert_eq!(st_done.cur_vid_duty, duty_hot);
        assert_eq!(rd(&mut done_hw, VID0_PWM_1), duty_hot);
    }

    #[test]
    fn boost_downramp_verifies_all_four_naflls_before_lowering_pwm() {
        let ws_cal = P0RailCalibration {
            max_gpc_ndiv: crate::gpu::pmu_volt::WORKSTATION_MAX_GUARDED_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
            ..P0RailCalibration::V100_DEFAULT
        };
        // Quadro GV100 currently running at GPC=188 / [178, 169, 174, 188] and 1050 mV (0x78).
        // If XBAR silently drops down-ramp writes (stays 178 while targeting 160 -> XBAR=152),
        // boost_gv100_p0_calibrated must fail BEFORE programming VID0_PWM down to 950 mV (0x68).
        let mut hw = mock_gv100_bar0(BOOT0_GV100);
        hw.set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 0x78)
            .set(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ, (178u32 << 4) | 0xc)
            .set(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ, (169u32 << 4) | 0xc)
            .set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, (174u32 << 4) | 0xc)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (188u32 << 4) | 0xc)
            .set_read_only(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ);
        hw.writes.clear();

        assert_eq!(
            boost_gv100_p0_calibrated(&mut hw, 160, ws_cal, |_| {}),
            P0BoostStatus::NafllNotReady(NAFLL_XBAR)
        );
        assert_eq!(rd(&mut hw, VID0_PWM_1) & 0x0fff, 0x78);
        assert!(
            !hw.writes
                .iter()
                .any(|&(off, _)| off == VID0_PWM_0 || off == VID0_PWM_1),
            "VID0_PWM must not be lowered when XBAR down-ramp readback fails"
        );
    }

    #[test]
    fn boost_final_ramp_verifies_all_four_calibrated_naflls_before_returning_boosted() {
        let ws_cal = P0RailCalibration {
            max_gpc_ndiv: crate::gpu::pmu_volt::WORKSTATION_MAX_GUARDED_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
            ..P0RailCalibration::V100_DEFAULT
        };
        // Quadro GV100 already at 1050 mV (0x78) with boot NAFLLs at 74: if XBAR ignores writes
        // (stays 74 instead of reaching 178), boost_gv100_p0_calibrated must return NafllNotReady
        // rather than reporting Boosted and letting callers clear boost_dirty.
        let mut hw = mock_gv100_bar0(BOOT0_GV100);
        hw.set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 0x78)
            .set_read_only(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ);

        assert_eq!(
            boost_gv100_p0_calibrated(&mut hw, 188, ws_cal, |_| {}),
            P0BoostStatus::NafllNotReady(NAFLL_GPC)
        );
        assert_eq!(
            (rd(&mut hw, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            74
        );
    }

    #[test]
    fn live_naflls_safe_for_rail_uv_guards_power_cap_voltage_drop() {
        let ws_cal = P0RailCalibration {
            max_gpc_ndiv: crate::gpu::pmu_volt::WORKSTATION_MAX_GUARDED_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
            ..P0RailCalibration::V100_DEFAULT
        };
        let make_clocks = |ndivs: [u32; 4]| {
            let mut hw = mock_gv100_bar0(BOOT0_GV100);
            hw.set(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ, (ndivs[0] << 4) | 0xc)
                .set(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ, (ndivs[1] << 4) | 0xc)
                .set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, (ndivs[2] << 4) | 0xc)
                .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (ndivs[3] << 4) | 0xc);
            hw
        };

        // Target 172 @ 950 mV -> safe ceilings [163, 154, 159, 172].
        let mut ok_hw = make_clocks([163, 154, 159, 172]);
        assert!(live_naflls_safe_for_rail_uv(
            &mut ok_hw,
            950_000,
            ws_cal,
            Some(172)
        ));
        // Below workstation 950 mV guardband must refuse voltage drop.
        assert!(!live_naflls_safe_for_rail_uv(
            &mut ok_hw,
            900_000,
            ws_cal,
            Some(172)
        ));
        // Unapplied GPC downstep (still 180) must block lowering rail to 950 mV.
        let mut high_gpc = make_clocks([163, 154, 159, 180]);
        assert!(!live_naflls_safe_for_rail_uv(
            &mut high_gpc,
            950_000,
            ws_cal,
            Some(172)
        ));
        // Unapplied XBAR downstep (still 171 > 163) must block lowering rail to 950 mV.
        let mut high_xbar = make_clocks([171, 154, 159, 172]);
        assert!(!live_naflls_safe_for_rail_uv(
            &mut high_xbar,
            950_000,
            ws_cal,
            Some(172)
        ));
        // Faulted NAFLL readback (PRI fault) must block lowering rail.
        let mut fault_hw = make_clocks([163, 154, 159, 172]);
        fault_hw.set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, 0xbadf_5040);
        assert!(!live_naflls_safe_for_rail_uv(
            &mut fault_hw,
            950_000,
            ws_cal,
            Some(172)
        ));
    }

    #[test]
    fn workstation_vf_guardband_never_rounds_live_rail_up() {
        // Custom PWM calibration where duty 112 (0x70) at period 160 decodes to exact 998,000 uV
        // (within half a 6,250 uV quantum of 1,000,000 uV, yet strictly below NDIV 180's 1,000 mV
        // requirement): exact arithmetic authorizes only NDIV 179 (993,750 uV), never 180.
        let ws_cal = P0RailCalibration {
            pwm_base_uv: 298_000,
            pwm_scale_uv: 1_000_000,
            max_gpc_ndiv: crate::gpu::pmu_volt::WORKSTATION_MAX_GUARDED_GPC_NDIV,
            slave_ratio_pct: QUADRO_GV100_SLAVE_RATIO_PCT,
            vf_profile: crate::gpu::pmu_volt::VfCurveProfile::WorkstationStaticNafll,
        };
        assert_eq!(
            vid_pwm_to_rail_uv_with_params(P0_VID_PERIOD, 112, 298_000, 1_000_000),
            Some(998_000)
        );
        assert_eq!(
            rail_backed_max_gpc_ndiv_with_params_for_profile(
                P0_VID_PERIOD,
                112,
                298_000,
                1_000_000,
                ws_cal.vf_profile,
            ),
            Some(179)
        );

        // Post-boost authorization on a PRIV-locked 998,000 uV rail caps target 180 to 179
        // with proportional slave clocks [170, 161, 166].
        let mut hw = mock_gv100_bar0(BOOT0_GV100);
        hw.set(VID0_PWM_0, P0_VID_PERIOD)
            .set(VID0_PWM_1, 112)
            .set_read_only(VID0_PWM_0)
            .set_read_only(VID0_PWM_1);
        match boost_gv100_p0_calibrated(&mut hw, 180, ws_cal, |_| {}) {
            P0BoostStatus::Boosted { saved, .. } => {
                assert_eq!(saved.cur_gpc_ndiv, 179);
                assert_eq!(
                    (rd(&mut hw, NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    170
                );
                assert_eq!(
                    (rd(&mut hw, NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    161
                );
                assert_eq!(
                    (rd(&mut hw, NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
                    166
                );
            }
            other => panic!("expected rail-backed 179 on 998 mV rail, got {other:?}"),
        }

        // Thermal recovery targeting 180 on the same PRIV-locked 998,000 uV rail must refuse
        // to ramp clocks above 179 (leave clocks at Hot 160).
        hw.set(THERM_TEMP_C, TEMP_WARM_EXIT_C)
            .set(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ, (152u32 << 4) | 0xc)
            .set(NAFLL_NVD + NAFLL_OFF_SW_FREQ_REQ, (144u32 << 4) | 0xc)
            .set(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ, (148u32 << 4) | 0xc)
            .set(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ, (160u32 << 4) | 0xc);
        let mut st = SavedP0State {
            orig_ndiv: [74; 4],
            vid_pwm0: P0_VID_PERIOD,
            vid_pwm1: 112,
            ldiv0: P0_LDIV_VAL,
            ldiv1: P0_LDIV_VAL,
            max_gpc_ndiv: 180,
            cur_gpc_ndiv: 160,
            cur_vid_duty: VID_DUTY_UNKNOWN,
            tier: ThermalTier::Hot,
        };
        assert_eq!(
            thermal_tick_gv100_p0_calibrated(&mut hw, &mut st, ws_cal, |_| {}),
            None
        );
        assert_eq!(st.cur_gpc_ndiv, 160);
        assert_eq!(
            (rd(&mut hw, NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ) >> 4) & 0x1ff,
            160
        );
    }
}
