//! Request layout for the GP107 single-rail FLL transition.

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll::{self, LUT_POINTS},
    gp107_clock_points::{evaluated_point, VfPair},
    gp107_clock_programs::ClockPrograms,
    gp107_clock_pstate::{ClockBounds, ClockPstates, Pstate},
};
use nv_rs_abi::NvStatus;

pub const REQUEST_BYTES: usize = 0xd8;
/// CLK `0x0d` fn `0x0c` client clock update (`_nv020897rm`).
pub const CLOCK_CLIENT_REQUEST_BYTES: usize = 0x1c;

pub const GPC2CLK: u32 = 0x1000;
pub const XBAR2CLK: u32 = 0x4000;
pub const SYS2CLK: u32 = 0x8000;

/// Host clock-domain divider register the stock P8 transition lowers (the only
/// non-FLL clock register its P8 state changes): `[O]` a stock 580.95.05 P8
/// BAR0 read has `0x8710_0006` where the P8 baseline has `0x8710_0003`.
pub const P8_HOST_DIVIDER_REGISTER: u32 = 0x0013_7270;
pub const P8_HOST_DIVIDER_NOMINAL: u32 = 0x8710_0003;
pub const P8_HOST_DIVIDER_PARKED: u32 = 0x8710_0006;
/// The stock 580.95.05 P8 logic rail on the GTX 1080 Ti: `[O]` the PTHERM VID
/// PWM reads period `0xa0`, duty `0x38` = 650.0 mV on the 300 mV + 6.25 mV map.
pub const STOCK_P8_RAIL_UV: u32 = 650_000;
const GPC_DOMAIN: u8 = 0;
const XBAR_DOMAIN: u8 = 1;
const MEMORY_DOMAIN: u8 = 2;
const SYS_DOMAIN: u8 = 3;
const VIDEO_DOMAIN: u8 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogicRail {
    pub target_uv: u32,
    pub minimum_uv: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FllClocks {
    pub gpc_khz: u32,
    pub xbar_khz: u32,
    pub sys_khz: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperatingPoint {
    pub clocks: FllClocks,
    pub rail: LogicRail,
}

#[derive(Clone, Copy)]
pub enum VoltageAction {
    Validate,
    Set,
}

fn write_u32(out: &mut [u8], offset: usize, value: u32) {
    for (destination, byte) in out[offset..offset + 4].iter_mut().zip(value.to_le_bytes()) {
        *destination = core::hint::black_box(byte);
    }
}

fn initialize(out: &mut [u8], unit: u8, function: u8) {
    let zero = core::hint::black_box(0);
    for byte in &mut out[..] {
        *byte = core::hint::black_box(zero);
    }
    out[1] = unit;
    out[2] = function;
}

impl LogicRail {
    fn validate(self) -> Result<(), NvStatus> {
        if self.minimum_uv == 0 || self.target_uv < self.minimum_uv {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn write_record(self, out: &mut [u8], start: usize) {
        // The board has one logic rail at index zero.
        write_u32(out, start + 4, self.target_uv);
        write_u32(out, start + 8, self.minimum_uv);
    }

    /// The validation and apply RPCs use the same single-rail policy list.
    pub fn voltage_request(
        self,
        action: VoltageAction,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        self.validate()?;
        let function = match action {
            VoltageAction::Validate => 5,
            VoltageAction::Set => 2,
        };
        initialize(out, 0x0e, function);
        out[0x10] = 1; // Single-rail voltage policy client.
        out[0x14] = 1; // Active rail count.
        self.write_record(out, 0x18);
        for index in 1..8 {
            out[0x18 + index * 0x18] = u8::MAX;
        }
        Ok(())
    }
}

impl FllClocks {
    /// The three FLLs are programmed in opposite orders on up and down passes.
    pub fn clock_request(
        self,
        rail: LogicRail,
        ascending: bool,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        rail.validate()?;
        if self.gpc_khz == 0 || self.xbar_khz == 0 || self.sys_khz == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        initialize(out, 0x0d, 0x0b);
        out[0x10] = 3;
        let (gpc, sys) = if ascending { (0, 2) } else { (2, 0) };
        for (slot, domain, khz) in [
            (gpc, GPC2CLK, self.gpc_khz),
            (1, XBAR2CLK, self.xbar_khz),
            (sys, SYS2CLK, self.sys_khz),
        ] {
            let start = 0x14 + slot * 12;
            write_u32(out, start, domain);
            write_u32(out, start + 4, khz);
        }
        out[0xa4] = 1;
        rail.write_record(out, 0xa8);
        Ok(())
    }
}

/// The non-FLL video clock targets for the GP102 deep park: the VBIOS P8
/// state's minimum video clock and the boot P8 nominal it is restored to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParkedVideoClient {
    pub target_khz: u32,
    pub restore_khz: u32,
}

impl ParkedVideoClient {
    /// CLK `0x0d` fn `0x0c` request (`_nv020897rm`): the request carries the
    /// domain's target frequency in kHz at +0x10 and the caller flag byte at
    /// +0x18, and is posted asynchronously (`request[0] = 2`).  The domain
    /// is the single non-FLL clock client the ClockManager selected before
    /// the request; the frequency is the same `domain+0x50` value the FLL
    /// CLK_0d 0x0b packet carries, so it uses the same kHz units.
    pub fn video_request(
        self,
        target_khz: u32,
        transition: u8,
        out: &mut [u8; CLOCK_CLIENT_REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        if target_khz == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        initialize(out, 0x0d, 0x0c);
        out[0] = 2;
        write_u32(out, 0x10, target_khz);
        out[0x18] = transition;
        Ok(())
    }

    pub fn park_request(
        self,
        transition: u8,
        out: &mut [u8; CLOCK_CLIENT_REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        self.video_request(self.target_khz, transition, out)
    }

    pub fn restore_request(
        self,
        transition: u8,
        out: &mut [u8; CLOCK_CLIENT_REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        self.video_request(self.restore_khz, transition, out)
    }
}

/// The VBIOS boot P-state's video clock bounds when the P8 minimum is below
/// the P8 nominal (GTX 1080 Ti P8: 405 MHz min, 1080 MHz nominal).
pub fn p8_video_client(rom: &[u8]) -> Result<Option<ParkedVideoClient>, NvStatus> {
    let pstates = ClockPstates::from_rom(rom)?;
    let p8 = pstates
        .state_by_id(pstates.initial_id())
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let video = p8
        .clocks
        .get(usize::from(VIDEO_DOMAIN))
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    if video.min_mhz == 0 || video.nominal_mhz == 0 || video.min_mhz >= video.nominal_mhz {
        return Ok(None);
    }
    Ok(Some(ParkedVideoClient {
        target_khz: u32::from(video.min_mhz) * 1000,
        restore_khz: u32::from(video.nominal_mhz) * 1000,
    }))
}

fn point_at_or_above(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    domain_index: u8,
    requested_mhz: u16,
) -> Result<(u8, VfPair), NvStatus> {
    let (first, last) = domains
        .domains()
        .find(|domain| domain.index == domain_index)
        .and_then(|domain| domain.program_range)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let mut chosen = None;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if !(first..=last).contains(&program.program_index) {
            return Ok(());
        }
        for index in program.first..=program.last {
            let point = evaluated_point(status, usize::from(index))?;
            if point.frequency_mhz >= requested_mhz
                && chosen.is_none_or(|(_, old): (u8, VfPair)| {
                    (point.frequency_mhz, point.voltage_uv) < (old.frequency_mhz, old.voltage_uv)
                })
            {
                chosen = Some((program.program_index, point));
            }
        }
        Ok(())
    })?;
    chosen.ok_or(NvStatus::NOT_SUPPORTED)
}

/// Slave clock for a master frequency and VBIOS slave ratio. The P-state
/// `bounds.max_mhz` is only a floor-state limit: during Boost 3.0 the stock
/// 580.95.05 driver raises XBAR/SYS above it with the master (observed XBAR
/// 4050-4126 MHz and SYS 3569-3645 MHz at 2100+ MHz GPC where P0 max is
/// 3695/3417 MHz), so boosted ladder points pass a higher `upper_mhz`.
pub(crate) fn slave_frequency(
    fll: &[u8],
    mask: u32,
    master_mhz: u16,
    ratio: u8,
    bounds: ClockBounds,
    upper_mhz: u16,
) -> Result<u32, NvStatus> {
    let ratio_mhz = u32::from(master_mhz) * u32::from(ratio) / 100;
    let target = ratio_mhz.clamp(u32::from(bounds.min_mhz), u32::from(upper_mhz));
    let frequency = gp107_clock_fll::frequency_scale(fll, mask, None)?.round_down(target as u16);
    if frequency == 0 || !(u32::from(bounds.min_mhz)..=u32::from(upper_mhz)).contains(&frequency) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(frequency * 1000)
}

/// Derive GP107's active FLL target using the board's boost request and
/// the actual signed-firmware results. This does not program a clock.
pub fn boost_operating_point(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
) -> Result<OperatingPoint, NvStatus> {
    let pstates = ClockPstates::from_rom(rom)?;
    let boost = pstates
        .turbo_boost_clock(0)
        .or_else(|| pstates.boost_clock(0))
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let active = pstates
        .state_by_id(boost.pstate_id)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let domains = ClockDomains::from_rom(rom)?;
    let programs = ClockPrograms::from_rom(rom)?;
    let gpc = active.clocks[usize::from(GPC_DOMAIN)];
    let requested_mhz = u16::try_from(boost.frequency_mhz).map_err(|_| NvStatus::NOT_SUPPORTED)?;
    if !(gpc.min_mhz..=gpc.max_mhz).contains(&requested_mhz) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let gpc_point = point_at_or_above(&domains, &programs, status, GPC_DOMAIN, requested_mhz)?;
    if gpc_point.1.frequency_mhz > gpc.max_mhz {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // The logic-rail floor also covers the independent video and memory
    // clock programs in NVIDIA's GP107 active descriptor.
    let memory = active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz;
    let video = active.clocks[usize::from(VIDEO_DOMAIN)].max_mhz;
    let memory_point = point_at_or_above(&domains, &programs, status, MEMORY_DOMAIN, memory)?;
    let video_point = point_at_or_above(&domains, &programs, status, VIDEO_DOMAIN, video)?;
    let slave = |domain, mask| {
        let master_index = domains
            .domains()
            .find(|entry| entry.index == domain)
            .and_then(|entry| entry.master_index)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        let (master, point) = match master_index {
            GPC_DOMAIN => gpc_point,
            MEMORY_DOMAIN => memory_point,
            VIDEO_DOMAIN => video_point,
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        let ratio = programs
            .slave_ratio(master, domain)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        slave_frequency(
            fll,
            mask,
            point.frequency_mhz,
            ratio,
            active.clocks[usize::from(domain)],
            active.clocks[usize::from(domain)].max_mhz,
        )
    };
    let clocks = FllClocks {
        gpc_khz: u32::from(gpc_point.1.frequency_mhz) * 1000,
        xbar_khz: slave(XBAR_DOMAIN, XBAR2CLK)?,
        sys_khz: slave(SYS_DOMAIN, SYS2CLK)?,
    };
    let minimum_uv = memory_point.1.voltage_uv.max(video_point.1.voltage_uv);
    let rail = LogicRail {
        target_uv: gpc_point.1.voltage_uv.max(minimum_uv),
        minimum_uv,
    };
    Ok(OperatingPoint { clocks, rail })
}

/// Lowest P8 point below `baseline`: the VBIOS boot P-state's minimum GPC2CLK,
/// XBAR2CLK and SYS2CLK rounded down to the FLL grid, at the V/F-curve rail for
/// those clocks.
///
/// Stock idles the GPU at this P8 minimum (GTX 1080 Ti VBIOS 86.02.39.00.9E
/// P8: 278 MHz GPC2CLK, 1088 MHz XBAR2CLK, 1088 MHz SYS2CLK = 139 MHz SM) and
/// lowers the logic rail with the same descending CLK_0b transition request: the
/// stock GP107 transition fixture pairs the P8-min clocks with a lower rail than
/// the baseline request (`668.75 mV` vs `706.25 mV`), and stock 580.95.05 idles
/// this board at 650.0 mV (VID duty 0x38 on the 300 mV + 6.25 mV-step map).
/// The rail is therefore the maximum of the evaluated V/F point voltages the
/// board's PMU VFE returns for the clocks the parked domains keep: GPC at the
/// P8-min GPC2CLK, MCLK at the P8 nominal 405 MHz and video at the P8 nominal
/// 1080 MHz (the P8-min request only moves GPC/XBAR/SYS). The park lowers the
/// video clock with CLK `0x0d` fn `0x0c` first, so `p8_min_operating_point`
/// evaluates video at the P8 minimum (405 MHz); `p8_fallback_operating_point`
/// keeps the video nominal for the fallback when the client request fails.
/// `p8_host_divider_operating_point` also evaluates the video domain at its
/// nominal clock: the stock P8 divider write targets internal clock domain 8
/// (`0x137270`) while the video V/F program is domain 7 (`0x13726c`), and the
/// physical routing is not measurable on this board, so an assumed halved
/// video clock may not lower the video V/F requirement.
/// The video 1080 MHz V/F point equals the boot rail (693.75 mV), so the
/// fallback keeps the baseline rail; it drops the rail only when every parked
/// domain's V/F point is below it. The GPC-only
/// 450 mV floor is below the memory/video points and requesting it hung the
/// GP102 on 2026-12-20 (PCIe Completion Timeout, PMU error 0x40). Never lower
/// the rail below the computed V/F maximum or raise it above `baseline`.
/// Returns `Ok(None)` when no domain is below the baseline.
pub fn p8_min_operating_point(
    rom: &[u8],
    fll: &[u8],
    baseline: OperatingPoint,
    status: &[u8],
) -> Result<Option<OperatingPoint>, NvStatus> {
    p8_min_point(rom, fll, baseline, status, ParkedVideo::P8Minimum, None)
}

/// The P8 minimum point with the stock P8 host divider and rail. Stock's P8
/// state writes [`P8_HOST_DIVIDER_PARKED`] at `0x137270` and a 650.0 mV rail;
/// the PMU's own video clock client (`CLK 0x0d` fn `0x0c`) is not supported by
/// the signed runtime, so the host divider step is the only reproducible way
/// to lower a non-FLL domain before the rail. The divider write targets
/// internal clock domain 8 (`_nv020462rm`: 7 -> `0x13726c`, 8 -> `0x137270`),
/// while the VBIOS video V/F program is domain 7, and the physical routing is
/// not measurable on this board (the NVD NAFLL word `0x136658` reads as a PRI
/// error). Stock's P8 also lowers the video domain through the PMU/PERF VFE
/// path the runtime does not carry, so the guard evaluates the video domain at
/// its **nominal** P8 clock, not at an assumed halved clock. The rail is the
/// stock-measured 650 mV: `minimum_uv` is the binding V/F point and `target_uv`
/// the stock value. On the GTX 1080 Ti the video 1080 MHz V/F point equals the
/// boot rail (693.75 mV), so the guard refuses the 650 mV divider point and
/// the deep park keeps the boot rail (stock divergence SD-3820); a future
/// REA-verified video-clock path could lower the nominal floor and unlock the
/// stock 650 mV step.
///
/// Returns `Ok(None)` when no domain is below the baseline, and
/// `NOT_SUPPORTED` when the stock rail is below the evaluated V/F maximum or
/// above the boot rail (never lower the rail under the guard).
pub fn p8_host_divider_operating_point(
    rom: &[u8],
    fll: &[u8],
    baseline: OperatingPoint,
    status: &[u8],
) -> Result<Option<OperatingPoint>, NvStatus> {
    p8_min_point(
        rom,
        fll,
        baseline,
        status,
        ParkedVideo::Nominal,
        Some(STOCK_P8_RAIL_UV),
    )
}

/// The same P8 minimum point with the video domain kept at the P8 nominal
/// clock: the fallback when the video clock client (`CLK 0x0d` fn `0x0c`) is
/// not accepted and the park falls back to the FLL-only point. The fallback
/// may lower the boot rail (for example 693,750 µV to 650,000 µV), and it
/// returns `NOT_SUPPORTED` when the combined V/F floor exceeds the baseline
/// even if the FLL clocks themselves could drop.
pub fn p8_fallback_operating_point(
    rom: &[u8],
    fll: &[u8],
    baseline: OperatingPoint,
    status: &[u8],
) -> Result<Option<OperatingPoint>, NvStatus> {
    p8_min_point(rom, fll, baseline, status, ParkedVideo::Nominal, None)
}

/// The video domain clock of the parked point, as the V/F guard evaluates it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParkedVideo {
    /// The video domain stays at its P8 nominal clock.
    Nominal,
    /// The park lowers it with CLK `0x0d` fn `0x0c` to the P8 minimum.
    P8Minimum,
}

fn parked_video_mhz(bounds: &ClockBounds, video: ParkedVideo) -> u16 {
    match video {
        ParkedVideo::Nominal => bounds.nominal_mhz,
        ParkedVideo::P8Minimum => bounds.min_mhz,
    }
}

fn p8_min_point(
    rom: &[u8],
    fll: &[u8],
    baseline: OperatingPoint,
    status: &[u8],
    video: ParkedVideo,
    stock_rail_uv: Option<u32>,
) -> Result<Option<OperatingPoint>, NvStatus> {
    let pstates = ClockPstates::from_rom(rom)?;
    let p8 = pstates
        .state_by_id(pstates.initial_id())
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let Some(clocks) = p8_min_clocks(&p8, fll, baseline.clocks)? else {
        return Ok(None);
    };
    let rail = p8_min_rail(
        rom,
        status,
        &p8,
        clocks,
        baseline.rail,
        video,
        stock_rail_uv,
    )?;
    Ok(Some(OperatingPoint { clocks, rail }))
}

/// Maximum evaluated V/F point voltage for the domains that stay clocked at
/// the P8 minimum. GPC uses the target P8-min GPC2CLK; the other master
/// domains keep their P8 clock: MCLK at 405 MHz and video at its P8 minimum
/// when `video_lowered` (the park applies `p8_video_client`), else nominal.
fn p8_min_rail(
    rom: &[u8],
    status: &[u8],
    p8: &Pstate,
    clocks: FllClocks,
    baseline: LogicRail,
    video: ParkedVideo,
    stock_rail_uv: Option<u32>,
) -> Result<LogicRail, NvStatus> {
    let domains = ClockDomains::from_rom(rom)?;
    let programs = ClockPrograms::from_rom(rom)?;
    let mut gpc_uv = 0u32;
    let mut minimum_uv = 0u32;
    for domain in domains.domains() {
        if domain.master_index.is_some() || domain.program_range.is_none() {
            continue;
        }
        let target_mhz = if domain.index == GPC_DOMAIN {
            u16::try_from(clocks.gpc_khz / 1000).map_err(|_| NvStatus::NOT_SUPPORTED)?
        } else {
            let bounds = p8
                .clocks
                .get(usize::from(domain.index))
                .ok_or(NvStatus::NOT_SUPPORTED)?;
            if domain.index == VIDEO_DOMAIN {
                parked_video_mhz(bounds, video)
            } else {
                bounds.nominal_mhz
            }
        };
        if target_mhz == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let (_, point) = point_at_or_above(&domains, &programs, status, domain.index, target_mhz)?;
        if domain.index == GPC_DOMAIN {
            gpc_uv = point.voltage_uv;
        } else {
            minimum_uv = minimum_uv.max(point.voltage_uv);
        }
    }
    if gpc_uv == 0 || minimum_uv == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let (target_uv, minimum_uv) = match stock_rail_uv {
        Some(rail) => {
            let floor = gpc_uv.max(minimum_uv);
            if rail < floor || rail > baseline.target_uv {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            (rail, floor)
        }
        None if video == ParkedVideo::Nominal => {
            // The fallback keeps the boot rail, so the combined GPC and
            // non-GPC requirement must fit under it; otherwise refuse instead
            // of returning a rail below the evaluated floor.
            let floor = gpc_uv.max(minimum_uv);
            if floor > baseline.target_uv {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            (floor, minimum_uv)
        }
        None => {
            // The no-divider park lowers the rail to the combined V/F floor of
            // every parked domain; a GPC point above the boot rail must refuse
            // the point instead of returning a rail under its requirement.
            let floor = gpc_uv.max(minimum_uv);
            if floor > baseline.target_uv {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            (floor, minimum_uv)
        }
    };
    Ok(LogicRail {
        target_uv,
        minimum_uv,
    })
}

fn p8_min_clocks(
    p8: &Pstate,
    fll: &[u8],
    baseline: FllClocks,
) -> Result<Option<FllClocks>, NvStatus> {
    let lower = |domain: usize, mask: u32, baseline_khz: u32| -> Result<u32, NvStatus> {
        let min_mhz = p8.clocks[domain].min_mhz;
        if min_mhz == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let scale = gp107_clock_fll::frequency_scale(fll, mask, None)?;
        let mhz = scale.round_down(min_mhz);
        if mhz == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let khz = mhz.checked_mul(1000).ok_or(NvStatus::NOT_SUPPORTED)?;
        Ok(khz.min(baseline_khz))
    };
    let clocks = FllClocks {
        gpc_khz: lower(usize::from(GPC_DOMAIN), GPC2CLK, baseline.gpc_khz)?,
        xbar_khz: lower(usize::from(XBAR_DOMAIN), XBAR2CLK, baseline.xbar_khz)?,
        sys_khz: lower(usize::from(SYS_DOMAIN), SYS2CLK, baseline.sys_khz)?,
    };
    if clocks == baseline {
        return Ok(None);
    }
    if clocks.gpc_khz > baseline.gpc_khz
        || clocks.xbar_khz > baseline.xbar_khz
        || clocks.sys_khz > baseline.sys_khz
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(Some(clocks))
}

/// `(min_mhz, max_mhz)` of clock domain `domain` in the VBIOS boot P-state (P8).
///
/// The idle park's descending CLK_0b request carries only GPC2CLK, XBAR2CLK and
/// SYS2CLK; the other P8-bounded domains (HAL domain 4, video domain 7) keep
/// whatever clock the PMU left them at. This reads their P8 bounds from the same
/// boot P-state `p8_min_operating_point` uses, for the park diagnostic note.
pub fn p8_domain_bounds(rom: &[u8], domain: usize) -> Result<(u16, u16), NvStatus> {
    let pstates = ClockPstates::from_rom(rom)?;
    let p8 = pstates
        .state_by_id(pstates.initial_id())
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let bounds = p8.clocks.get(domain).ok_or(NvStatus::NOT_SUPPORTED)?;
    Ok((bounds.min_mhz, bounds.max_mhz))
}

/// Restore the FLL clocks, then the logic-rail voltage. Clocks come first and gate the
/// rail: when the clock restore fails the clocks may still be above what the baseline
/// voltage supports, so the voltage restore is not attempted and both flags stay set for
/// the caller's retry or retirement. A rail that stays raised is safe; a rail lowered
/// under boost clocks is not.
pub fn restore_clock_and_voltage<C, F, V>(
    ctx: &mut C,
    clock_changed: &mut bool,
    voltage_changed: &mut bool,
    restore_clocks: F,
    restore_voltage: V,
) -> Result<(), NvStatus>
where
    F: FnOnce(&mut C) -> Result<(), NvStatus>,
    V: FnOnce(&mut C) -> Result<(), NvStatus>,
{
    if *clock_changed {
        restore_clocks(ctx)?;
        *clock_changed = false;
    }
    if *voltage_changed {
        restore_voltage(ctx)?;
        *voltage_changed = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::rom_bit;

    #[test]
    fn gpc_slave_rejects_unrepresentable_pstate_limits() {
        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        let xbar = &mut fll[0x30..0x70];
        xbar[0] = 1;
        xbar[5] = 16;
        xbar[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
        xbar[0xc] = 1;
        xbar[0x10..0x14].copy_from_slice(&XBAR2CLK.to_le_bytes());

        for (min_mhz, max_mhz, expected) in [
            (1, 10, Err(NvStatus::NOT_SUPPORTED)),
            (0, 10, Err(NvStatus::NOT_SUPPORTED)),
            (26, 49, Err(NvStatus::NOT_SUPPORTED)),
            (25, 40, Ok(25_000)),
        ] {
            let bounds = ClockBounds {
                nominal_mhz: min_mhz,
                min_mhz,
                max_mhz,
            };
            assert_eq!(
                slave_frequency(&fll, XBAR2CLK, 6, 100, bounds, max_mhz),
                expected
            );
        }
    }

    #[test]
    fn boosted_slave_upper_bound_allows_exceeding_the_pstate_maximum() {
        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        let xbar = &mut fll[0x30..0x70];
        xbar[0] = 1;
        xbar[5] = 16;
        xbar[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
        xbar[0xc] = 1;
        xbar[0x10..0x14].copy_from_slice(&XBAR2CLK.to_le_bytes());
        let bounds = ClockBounds {
            nominal_mhz: 25,
            min_mhz: 25,
            max_mhz: 40,
        };
        // 100 MHz master at 90%: 75 MHz, above the 40 MHz state maximum. The
        // rated path clamps to the state maximum; a boosted ladder point
        // passes a higher upper bound and gets the ratio frequency.
        assert_eq!(
            slave_frequency(&fll, XBAR2CLK, 100, 90, bounds, 40),
            Ok(25_000)
        );
        assert_eq!(
            slave_frequency(&fll, XBAR2CLK, 100, 90, bounds, 100),
            Ok(75_000)
        );
    }

    /// Minimal GP102 BIT 'P' v2 ROM whose P8 state bounds every clock domain, as
    /// the board VBIOS does (P8 id 8, initial_level 7, P0 level 15).
    fn p8_domain_bounds_rom(bounds: [(u16, u16); 8]) -> std::vec::Vec<u8> {
        // 3-byte base plus 9 six-byte domain slots (gp107_clock_pstate::PSTATE_BYTES).
        const PSTATE_BYTES: usize = 3 + 9 * 6;
        let mut rom = std::vec![0u8; 0x1000];
        let bit = 0x100usize;
        rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 1;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);
        let tok = bit + 12;
        rom[tok] = b'P';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x40u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x0200u16.to_le_bytes());
        rom[0x200..0x204].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x238..0x23c].copy_from_slice(&0x0500u32.to_le_bytes());
        // PState 5.0: P8 (lvl 7) and P0 (lvl 15), initial_level = 7.
        rom[0x300..0x30a].copy_from_slice(&[0x50, 10, 3, 2, 6, 9, 0, 7, 0, 5]);
        for (slot, lvl) in [(0usize, 7u8), (1, 15)] {
            let off = 0x30a + slot * PSTATE_BYTES;
            rom[off] = lvl;
            for (domain, &(min, max)) in bounds.iter().enumerate() {
                let co = off + 3 + domain * 6;
                let (nominal, min, max) = if slot == 0 {
                    (max, min, max)
                } else {
                    (3822, 3822, 3822)
                };
                rom[co..co + 2].copy_from_slice(&nominal.to_le_bytes());
                let limits = u32::from(min) | (u32::from(max) << 14);
                rom[co + 2..co + 6].copy_from_slice(&limits.to_le_bytes());
            }
            // PCIe domain (slot 8) stores a rate code, not MHz.
            let pcie = off + 3 + 8 * 6;
            rom[pcie..pcie + 6].fill(0);
        }
        // VPState 2.0 at 0x500: 3 records, boost index 0 (P0 level 15), no turbo.
        rom[0x500..0x508].copy_from_slice(&[0x20, 0x10, 1, 3, 4, 10, 0, 0xff]);
        rom[0x510] = 15;
        rom[0x510 + 41] = 0xff;
        rom[0x510 + 82] = 0xff;
        rom
    }

    #[test]
    fn p8_domain_bounds_reads_the_boot_pstate_bounds_of_every_domain() {
        let bounds = [
            (278, 1215),  // GPC2CLK
            (1088, 1215), // XBAR2CLK
            (405, 405),   // MCLK
            (1088, 1215), // SYS2CLK
            (810, 1296),  // HAL domain 4
            (0, 0),
            (0, 0),
            (405, 1080), // video domain 7
        ];
        let rom = p8_domain_bounds_rom(bounds);
        for (domain, expected) in bounds.into_iter().enumerate() {
            assert_eq!(
                p8_domain_bounds(&rom, domain),
                Ok(expected),
                "domain {domain}"
            );
        }
        assert_eq!(p8_domain_bounds(&rom, 9), Err(NvStatus::NOT_SUPPORTED));
        // A ROM without the Perf token is refused, not answered zero.
        assert_eq!(p8_domain_bounds(&[], 4), Err(NvStatus::INVALID_ARGUMENT));
    }

    #[test]
    fn p8_minimum_operating_point_rounds_to_the_fll_grid_and_keeps_the_p8_rail() {
        use super::super::gp107_clock_pstate::PcieBounds;

        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        for (index, mask) in [GPC2CLK, XBAR2CLK, SYS2CLK].into_iter().enumerate() {
            let row = &mut fll[0x30 + index * 0x40..0x30 + (index + 1) * 0x40];
            row[0] = 1;
            row[5] = 16;
            row[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
            row[0xc] = 1;
            row[0x10..0x14].copy_from_slice(&mask.to_le_bytes());
        }
        // GTX 1080 Ti VBIOS 86.02.39.00.9E P8 (id 8): GPC2CLK 278..=1215,
        // XBAR2CLK 1088..=1215, SYS2CLK 1088..=1215 MHz.
        let mut p8 = Pstate {
            id: 8,
            clocks: core::array::from_fn(|_| ClockBounds {
                nominal_mhz: 0,
                min_mhz: 0,
                max_mhz: 0,
            }),
            pcie: PcieBounds {
                nominal: 0,
                min: 0,
                max: 0,
            },
        };
        p8.clocks[usize::from(GPC_DOMAIN)] = ClockBounds {
            nominal_mhz: 1215,
            min_mhz: 278,
            max_mhz: 1215,
        };
        p8.clocks[usize::from(XBAR_DOMAIN)] = ClockBounds {
            nominal_mhz: 1215,
            min_mhz: 1088,
            max_mhz: 1215,
        };
        p8.clocks[usize::from(SYS_DOMAIN)] = ClockBounds {
            nominal_mhz: 1215,
            min_mhz: 1088,
            max_mhz: 1215,
        };
        let baseline = FllClocks {
            gpc_khz: 1_215_000,
            xbar_khz: 1_215_000,
            sys_khz: 1_215_000,
        };
        let deep = p8_min_clocks(&p8, &fll, baseline).unwrap();
        assert_eq!(
            deep,
            Some(FllClocks {
                gpc_khz: 278_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            })
        );
        // A P8 minimum off the FLL grid rounds down to it (278.4375 MHz grid).
        p8.clocks[usize::from(GPC_DOMAIN)].min_mhz = 280;
        assert_eq!(
            p8_min_clocks(&p8, &fll, baseline).unwrap().unwrap().gpc_khz,
            278_000
        );
        // A baseline already at or below the P8 minimum needs no step.
        let deep_clocks = FllClocks {
            gpc_khz: 278_000,
            xbar_khz: 1_088_000,
            sys_khz: 1_088_000,
        };
        assert_eq!(p8_min_clocks(&p8, &fll, deep_clocks), Ok(None));
        // Missing domain scale is refused rather than guessing a frequency.
        let mut missing = fll;
        missing[0x30 + 2 * 0x40] = 0;
        assert_eq!(
            p8_min_clocks(&p8, &missing, baseline),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // The deep idle target's descending request encodes SYS, XBAR, GPC with
        // the unchanged P8 rail, as the stock P8-min transition does.
        let rail = LogicRail {
            target_uv: 693_750,
            minimum_uv: 693_750,
        };
        let mut packet = [0u8; REQUEST_BYTES];
        deep_clocks.clock_request(rail, false, &mut packet).unwrap();
        for (slot, domain, khz) in [
            (0, SYS2CLK, 1_088_000u32),
            (1, XBAR2CLK, 1_088_000),
            (2, GPC2CLK, 278_000),
        ] {
            let start = 0x14 + slot * 12;
            assert_eq!(
                u32::from_le_bytes(packet[start..start + 4].try_into().unwrap()),
                domain
            );
            assert_eq!(
                u32::from_le_bytes(packet[start + 4..start + 8].try_into().unwrap()),
                khz
            );
        }
        assert_eq!(
            u32::from_le_bytes(packet[0xac..0xb0].try_into().unwrap()),
            693_750
        );
        assert_eq!(
            u32::from_le_bytes(packet[0xb0..0xb4].try_into().unwrap()),
            693_750
        );
    }

    #[test]
    #[ignore = "requires GP107 transition requests from NVIDIA's driver"]
    fn gp107_clock_transition_matches_stock() {
        let fixture =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        for (sequence, clocks, rail, ascending) in [
            (
                10,
                [278_000, 1_088_000, 1_088_000],
                [668_750, 668_750],
                false,
            ),
            (
                17,
                [2_430_000, 2_379_000, 2_176_000],
                [743_750, 706_250],
                true,
            ),
            (
                22,
                [1_215_000, 1_215_000, 1_215_000],
                [706_250, 706_250],
                false,
            ),
        ] {
            let clocks = FllClocks {
                gpc_khz: clocks[0],
                xbar_khz: clocks[1],
                sys_khz: clocks[2],
            };
            let rail = LogicRail {
                target_uv: rail[0],
                minimum_uv: rail[1],
            };
            let mut packet = [0u8; REQUEST_BYTES];
            rail.voltage_request(VoltageAction::Validate, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{sequence:03}-0e-05.bin"))).unwrap(),
            );
            let set_number = sequence + if ascending { 2 } else { 1 };
            rail.voltage_request(VoltageAction::Set, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{set_number:03}-0e-02.bin"))).unwrap(),
            );
            let clock_number = sequence + if ascending { 1 } else { 2 };
            clocks.clock_request(rail, ascending, &mut packet).unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{clock_number:03}-0d-0b.bin")))
                    .unwrap(),
            );
        }
    }

    #[test]
    #[ignore = "requires the board ROM, the NVIDIA FLL group, and evaluated clock fixture"]
    fn gp107_boost_operating_point_matches_stock() {
        let file = |name| std::fs::read(std::env::var_os(name).unwrap()).unwrap();
        let mut rom = file("GP107_BOARD_ROM");
        let status = file("GP107_STOCK_VF_STATUS");
        let groups =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let fll = std::fs::read(groups.join("group_0d_04_07ebc0.bin")).unwrap();
        let point = boost_operating_point(&rom, &fll, &status).unwrap();
        let requests =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        let expected = std::fs::read(requests.join("rpc-018-0d-0b.bin")).unwrap();
        let mut actual = [0; REQUEST_BYTES];
        point
            .clocks
            .clock_request(point.rail, true, &mut actual)
            .unwrap();
        assert_eq!(actual.as_slice(), expected);

        let bit = rom_bit::locate(&rom, 0).unwrap();
        let token = rom_bit::find_bit_token(&rom, bit.offset, rom_bit::BitTokenId::Clock)
            .unwrap()
            .unwrap();
        let rom_bit::BitClockPtrs::V2 {
            clocks_table_ptr,
            clock_programming_ptr,
            ..
        } = rom_bit::parse_bit_clock_ptrs(&rom, &token).unwrap()
        else {
            panic!("expected a version 2 GP107 clock token");
        };
        // VBIOS clock table v0x10 has 7 header bytes and 9 bytes per domain.
        let xbar_master = clocks_table_ptr as usize + 7 + usize::from(XBAR_DOMAIN) * 9 + 3;
        rom[xbar_master] = MEMORY_DOMAIN;
        assert_eq!(
            boost_operating_point(&rom, &fll, &status),
            Err(NvStatus::NOT_SUPPORTED)
        );

        let memory = active_memory_point(&rom, &status);
        // The clock-program table has an 8-byte header and 27-byte entries.
        let program = clock_programming_ptr as usize + 8 + usize::from(memory.0) * 27;
        rom[program] &= 0xf0; // VBIOS usage 0 is a ratio master.
        let ratio = program + 13;
        let memory_ratio = 60;
        rom[ratio..ratio + 3].copy_from_slice(&[XBAR_DOMAIN, memory_ratio, 0]);
        let updated = boost_operating_point(&rom, &fll, &status).unwrap();
        assert_ne!(updated.clocks.xbar_khz, point.clocks.xbar_khz);
        assert_eq!(updated.clocks.gpc_khz, point.clocks.gpc_khz);
        assert_eq!(updated.clocks.sys_khz, point.clocks.sys_khz);
        let scale = gp107_clock_fll::frequency_scale(&fll, XBAR2CLK, None).unwrap();
        assert_eq!(
            updated.clocks.xbar_khz,
            1000 * scale.round_down(
                (u32::from(memory.1.frequency_mhz) * u32::from(memory_ratio) / 100) as u16
            )
        );
    }

    fn active_memory_point(rom: &[u8], status: &[u8]) -> (u8, VfPair) {
        let pstates = ClockPstates::from_rom(rom).unwrap();
        let active = pstates
            .state_by_id(pstates.boost_clock(0).unwrap().pstate_id)
            .unwrap();
        point_at_or_above(
            &ClockDomains::from_rom(rom).unwrap(),
            &ClockPrograms::from_rom(rom).unwrap(),
            status,
            MEMORY_DOMAIN,
            active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz,
        )
        .unwrap()
    }

    #[test]
    fn restore_keeps_the_rail_raised_when_the_fll_restore_fails() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let fll_err = NvStatus(0x65);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Err(fll_err)
            },
            |log| {
                log.push("volt");
                Ok(())
            },
        );
        assert_eq!(result, Err(fll_err));
        assert_eq!(log, std::vec!["fll"]);
        assert!(clock_changed);
        assert!(voltage_changed);
    }

    #[test]
    fn restore_reports_a_voltage_failure_after_the_clocks_and_clears_on_success() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let volt_err = NvStatus(0x40);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Ok(())
            },
            |log| {
                log.push("volt");
                Err(volt_err)
            },
        );
        assert_eq!(result, Err(volt_err));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(!clock_changed);
        assert!(voltage_changed);

        // The retry finds the clocks restored and only lowers the rail.
        log.clear();
        let ok = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Ok(())
            },
            |log| {
                log.push("volt");
                Ok(())
            },
        );
        assert_eq!(ok, Ok(()));
        assert_eq!(log, std::vec!["volt"]);
        assert!(!clock_changed);
        assert!(!voltage_changed);

        // Voltage-only dirty (e.g. failure during raise before FLL write) skips FLL restore.
        log.clear();
        voltage_changed = true;
        assert_eq!(
            restore_clock_and_voltage(
                &mut log,
                &mut clock_changed,
                &mut voltage_changed,
                |log| {
                    log.push("fll");
                    Ok(())
                },
                |log| {
                    log.push("volt");
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(log, std::vec!["volt"]);
        assert!(!voltage_changed);

        log.clear();
        assert_eq!(
            restore_clock_and_voltage(
                &mut log,
                &mut clock_changed,
                &mut voltage_changed,
                |log| {
                    log.push("fll");
                    Ok(())
                },
                |log| {
                    log.push("volt");
                    Ok(())
                },
            ),
            Ok(())
        );
        assert!(log.is_empty());
    }

    /// BIT P (P8/P0) + BIT C (nine domains, 30 clock programs) ROM with a P8
    /// state whose GPC/XBAR/SYS minimums are 278/1088/1088 MHz, MCLK 405 MHz
    /// and video nominal 1080 MHz.
    fn p8_rail_rom() -> std::vec::Vec<u8> {
        const PSTATE_BYTES: usize = 3 + 9 * 6;
        let mut rom = std::vec![0u8; 0x2000];
        let bit = 0x100usize;
        rom[bit..bit + 12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 2, 0]);
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);
        rom[bit + 12..bit + 18].copy_from_slice(&[b'P', 2, 0x40, 0, 0x00, 0x02]);
        rom[bit + 18..bit + 24].copy_from_slice(&[b'C', 2, 0x1c, 0, 0x40, 0x02]);
        // P token data at 0x200: pstate table at 0x300, VPState at 0x500.
        rom[0x200..0x204].copy_from_slice(&0x300u32.to_le_bytes());
        rom[0x238..0x23c].copy_from_slice(&0x500u32.to_le_bytes());
        rom[0x300..0x30a].copy_from_slice(&[0x50, 10, 3, 2, 6, 9, 0, 7, 0, 5]);
        let bounds = [
            (278u16, 1215u16),
            (1088, 1215),
            (405, 405),
            (1088, 1215),
            (810, 1296),
            (0, 0),
            (0, 0),
            (405, 1080),
        ];
        for (slot, level) in [(0usize, 7u8), (1, 15)] {
            let off = 0x30a + slot * PSTATE_BYTES;
            rom[off] = level;
            for (domain, &(min, max)) in bounds.iter().enumerate() {
                let co = off + 3 + domain * 6;
                let (nominal, min, max) = if slot == 0 {
                    (max, min, max)
                } else {
                    (3822, 3822, 3822)
                };
                rom[co..co + 2].copy_from_slice(&nominal.to_le_bytes());
                let limits = u32::from(min) | (u32::from(max) << 14);
                rom[co + 2..co + 6].copy_from_slice(&limits.to_le_bytes());
            }
            let pcie = off + 3 + 8 * 6;
            rom[pcie..pcie + 6].fill(0);
        }
        rom[0x500..0x508].copy_from_slice(&[0x20, 0x10, 1, 3, 4, 10, 0, 0xff]);
        rom[0x510] = 15;
        rom[0x510 + 41] = 0xff;
        rom[0x510 + 82] = 0xff;
        // C token data at 0x240: clocks table 0x700, programs 0x800.
        rom[0x248..0x24c].copy_from_slice(&0x700u32.to_le_bytes());
        rom[0x24c..0x250].copy_from_slice(&0x800u32.to_le_bytes());
        rom[0x700..0x707].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
        let ranges = [
            (12u8, 12u8),
            (25, 25),
            (7, 11),
            (26, 26),
            (13, 19),
            (0xff, 0xff),
            (0xff, 0xff),
            (0, 6),
            (20, 24),
        ];
        let masters = [0u8, 0, 0, 0, 7, 0, 0, 0, 2];
        for (index, (usage, (first, last))) in usages.into_iter().zip(ranges).enumerate() {
            let row = &mut rom[0x707 + index * 9..0x707 + (index + 1) * 9];
            row[0] = usage;
            row[1] = first;
            row[2] = last;
            row[3] = masters[index];
        }
        rom[0x800..0x808].copy_from_slice(&[0x10, 8, 13, 30, 3, 4, 2, 1]);
        let mut program = |index: usize, flags: u8, max_mhz: u16, vfe: u8| {
            let row = &mut rom[0x808 + index * 27..0x808 + (index + 1) * 27];
            row[0] = flags;
            row[1..3].copy_from_slice(&max_mhz.to_le_bytes());
            row[25] = vfe;
        };
        for (index, (max_mhz, vfe)) in [
            (405u16, 23u8),
            (540, 27),
            (648, 31),
            (810, 35),
            (945, 39),
            (1080, 43),
            (1325, 47),
        ]
        .into_iter()
        .enumerate()
        {
            program(index, 0x01, max_mhz, vfe);
        }
        for (index, (max_mhz, vfe)) in [
            (405u16, 71u8),
            (810, 54),
            (3003, 53),
            (5005, 52),
            (5505, 51),
        ]
        .into_iter()
        .enumerate()
        {
            program(7 + index, 0x01, max_mhz, vfe);
        }
        program(12, 0xa0, 3822, 8);
        drop(program);
        rom
    }

    fn p8_rail_fll() -> [u8; gp107_clock_fll::GROUP_BYTES] {
        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        for (index, mask) in [GPC2CLK, XBAR2CLK, SYS2CLK].into_iter().enumerate() {
            let row = &mut fll[0x30 + index * 0x40..0x30 + (index + 1) * 0x40];
            row[0] = 1;
            row[5] = 16;
            row[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
            row[0xc] = 1;
            row[0x10..0x14].copy_from_slice(&mask.to_le_bytes());
        }
        fll
    }

    fn p8_rail_status(video_405_uv: u32) -> std::vec::Vec<u8> {
        const STATUS_BYTES: usize = 0x110 + 2048 * 0xa0;
        let mut status = std::vec![0u8; STATUS_BYTES];
        status[..3].copy_from_slice(&[5, 0xff, 5]);
        fn set_point(status: &mut [u8], index: usize, frequency: u16, uv: u32) {
            status[8 + index / 8] |= 1 << (index % 8);
            let row = 0x110 + index * 0xa0;
            status[row] = 3;
            status[row + 12..row + 14].copy_from_slice(&frequency.to_le_bytes());
            status[row + 16..row + 20].copy_from_slice(&uv.to_le_bytes());
        }
        // GPC program 12 (FLL): 80 points, the lowest at 607 MHz / 450 mV.
        for index in 0..80usize {
            set_point(
                &mut status,
                index,
                607 + (index as u16) * 38,
                450_000 + (index as u32) * 10_000,
            );
        }
        // MCLK programs 7..11: points 80..84, 405 MHz at 600 mV.
        for (offset, (frequency, uv)) in [
            (405u16, 600_000u32),
            (810, 650_000),
            (3003, 700_000),
            (5005, 800_000),
            (5505, 850_000),
        ]
        .into_iter()
        .enumerate()
        {
            set_point(&mut status, 80 + offset, frequency, uv);
        }
        // Video programs 0..6: points 85..91, 405 MHz at the caller's voltage
        // and 1080 MHz 50 mV above it.
        for (offset, frequency) in [405u16, 540, 648, 810, 945, 1080, 1325]
            .into_iter()
            .enumerate()
        {
            let uv = if frequency == 1325 {
                video_405_uv + 100_000
            } else {
                video_405_uv + (offset as u32) * 10_000
            };
            set_point(&mut status, 85 + offset, frequency, uv);
        }
        status
    }

    #[test]
    fn p8_minimum_rail_is_the_max_vf_voltage_of_the_parked_domains() {
        let rom = p8_rail_rom();
        let fll = p8_rail_fll();
        let baseline = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 1_215_000,
                xbar_khz: 1_215_000,
                sys_khz: 1_215_000,
            },
            rail: LogicRail {
                target_uv: 693_750,
                minimum_uv: 693_750,
            },
        };
        let status = p8_rail_status(600_000);
        let point = p8_min_operating_point(&rom, &fll, baseline, &status)
            .unwrap()
            .unwrap();
        assert_eq!(
            point.clocks,
            FllClocks {
                gpc_khz: 278_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            }
        );
        // GPC 278 MHz picks the 450 mV floor, MCLK 405 MHz 600 mV, video 405 MHz
        // (lowered by CLK_0d 0x0c) 600 mV; the non-GPC maximum is the binding rail.
        assert_eq!(
            point.rail,
            LogicRail {
                target_uv: 600_000,
                minimum_uv: 600_000,
            }
        );
        // Without the video client the video 1080 MHz point (650 mV) still binds,
        // which is the FLL-only fallback point.
        let fallback = p8_fallback_operating_point(&rom, &fll, baseline, &status)
            .unwrap()
            .unwrap();
        assert_eq!(fallback.clocks, point.clocks);
        assert_eq!(
            fallback.rail,
            LogicRail {
                target_uv: 650_000,
                minimum_uv: 650_000,
            }
        );
        // The P8 video client target/restore clocks come from the same state.
        assert_eq!(
            p8_video_client(&rom),
            Ok(Some(ParkedVideoClient {
                target_khz: 405_000,
                restore_khz: 1_080_000,
            }))
        );
        let mut request = [0u8; CLOCK_CLIENT_REQUEST_BYTES];
        p8_video_client(&rom)
            .unwrap()
            .unwrap()
            .park_request(1, &mut request)
            .unwrap();
        assert_eq!(request[..3], [2, 0x0d, 0x0c]);
        assert_eq!(
            u32::from_le_bytes(request[0x10..0x14].try_into().unwrap()),
            405_000
        );
        assert_eq!(request[0x18], 1);
        assert!(request[3..0x10].iter().all(|byte| *byte == 0));
        // A V/F point above the boot rail is refused rather than lowering under it.
        let high = p8_rail_status(700_000);
        assert_eq!(
            p8_min_operating_point(&rom, &fll, baseline, &high),
            Err(NvStatus::NOT_SUPPORTED)
        );
        // A GPC V/F point above the boot rail refuses the no-divider point even
        // when the non-GPC masters' floor is below it: the park would otherwise
        // lower the rail under the GPC requirement.
        let mut gpc_high = p8_rail_status(600_000);
        gpc_high[0x110 + 16..0x110 + 20].copy_from_slice(&700_000u32.to_le_bytes());
        assert_eq!(
            p8_min_operating_point(&rom, &fll, baseline, &gpc_high),
            Err(NvStatus::NOT_SUPPORTED),
            "the combined GPC and non-GPC floor must fit under the boot rail"
        );
        // The video point above the boot rail must refuse the fallback.
        assert_eq!(
            p8_fallback_operating_point(&rom, &fll, baseline, &high),
            Err(NvStatus::NOT_SUPPORTED),
            "the fallback must refuse a non-GPC requirement above the boot rail"
        );
        // A GPC V/F requirement above the boot rail cannot be met by the
        // fallback at the boot rail, even with the lower P8 clock.
        assert_eq!(
            p8_fallback_operating_point(&rom, &fll, baseline, &gpc_high),
            Err(NvStatus::NOT_SUPPORTED),
            "the fallback must not return a rail under the evaluated GPC requirement"
        );
        // Missing VF status is refused (no blind rail lowering).
        let empty = std::vec![0u8; 0x110 + 2048 * 0xa0];
        assert_eq!(
            p8_min_operating_point(&rom, &fll, baseline, &empty),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        // A baseline already at the P8 minimum needs no step.
        let deep_baseline = OperatingPoint {
            clocks: point.clocks,
            rail: baseline.rail,
        };
        assert_eq!(
            p8_min_operating_point(&rom, &fll, deep_baseline, &status),
            Ok(None)
        );
    }

    #[test]
    fn p8_host_divider_point_uses_the_nominal_video_floor_and_stock_rail() {
        let rom = p8_rail_rom();
        let fll = p8_rail_fll();
        let baseline = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 1_215_000,
                xbar_khz: 1_215_000,
                sys_khz: 1_215_000,
            },
            rail: LogicRail {
                target_uv: 693_750,
                minimum_uv: 693_750,
            },
        };
        let status = p8_rail_status(600_000);
        let point = p8_host_divider_operating_point(&rom, &fll, baseline, &status)
            .unwrap()
            .unwrap();
        assert_eq!(
            point.clocks,
            FllClocks {
                gpc_khz: 278_000,
                xbar_khz: 1_088_000,
                sys_khz: 1_088_000,
            }
        );
        // The video domain is evaluated at its 1080 MHz P8 nominal (650 mV V/F
        // point here, the 650 mV V/F point is the binding floor): the stock
        // 650 mV rail is accepted only when the nominal video point also fits.
        assert_eq!(
            point.rail,
            LogicRail {
                target_uv: STOCK_P8_RAIL_UV,
                minimum_uv: 650_000,
            }
        );
        // A nominal video V/F point above the stock rail refuses the point
        // instead of lowering the rail under the guard.
        let high = p8_rail_status(605_000);
        assert_eq!(
            p8_host_divider_operating_point(&rom, &fll, baseline, &high),
            Err(NvStatus::NOT_SUPPORTED)
        );
        // The host divider values are the ones the stock P8 BAR0 state has.
        assert_ne!(P8_HOST_DIVIDER_NOMINAL, P8_HOST_DIVIDER_PARKED);
        assert_eq!(P8_HOST_DIVIDER_REGISTER, 0x0013_7270);
        assert_eq!(STOCK_P8_RAIL_UV, 650_000);
        // A GPC V/F point above the stock rail refuses the point even when the
        // non-GPC masters' floor is below it: the host divider does not change
        // the GPC frequency.
        let mut gpc_high = p8_rail_status(600_000);
        gpc_high[0x110 + 16..0x110 + 20].copy_from_slice(&700_000u32.to_le_bytes());
        assert_eq!(
            p8_host_divider_operating_point(&rom, &fll, baseline, &gpc_high),
            Err(NvStatus::NOT_SUPPORTED)
        );
        // A boot rail below the stock P8 rail refuses it likewise.
        let low_baseline = OperatingPoint {
            rail: LogicRail {
                target_uv: 640_000,
                minimum_uv: 640_000,
            },
            ..baseline
        };
        assert_eq!(
            p8_host_divider_operating_point(&rom, &fll, low_baseline, &status),
            Err(NvStatus::NOT_SUPPORTED)
        );
        // Missing V/F status is refused (no blind rail lowering).
        let empty = std::vec![0u8; 0x110 + 2048 * 0xa0];
        assert_eq!(
            p8_host_divider_operating_point(&rom, &fll, baseline, &empty),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }
}
