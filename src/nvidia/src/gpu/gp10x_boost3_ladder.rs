//! GP10x (Pascal GP102 / GP104) GPU Boost 3.0 V/F operating-point ladder, rated-point
//! refresh validation, and escalating fail-closed step-down helpers (`gp10x_boost3_ladder`).
//!
//! Pairs with the decoupled [`super::gp10x_boost3_governor`] module to build a strictly
//! monotonic, FLL-quantized operating-point ladder from the VBIOS clock/P-state/program
//! tables and PMU-evaluated VF curve (`gp107_clock_*`), anchored at the validated rated
//! operating point with sub-rated power/thermal cap steps below and factory-OC Boost 3.0
//! steps above.
//!
//! Evidence classes:
//! - In-tree stock VBIOS/PMU clock contract (`gp107_clock_domains`, `gp107_clock_fll`,
//!   `gp107_clock_points`, `gp107_clock_programs`, `gp107_clock_pstate`,
//!   `gp107_clock_transition`).
//! - Host-side Boost 3.0 VF ladder and escalating fail-closed step-down policy paired
//!   with [`super::gp10x_boost3_governor`] under documented stock divergence `SD-5588` (paired with `SD-3973`)
//!   (`docs/STOCK_DIVERGENCES.md`; shared bounds `MAX_LADDER_POINTS`,
//!   `MAX_BOOST3_VOLTAGE_UV`, `MAX_BOOST3_GPC2_MHZ`, `MIN_SUBRATED_GPC2_MHZ`,
//!   `MAX_FACTORY_DELTA_KHZ`, `FailClosedOutcome`).

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll,
    gp107_clock_points::VfPair,
    gp107_clock_programs::ClockPrograms,
    gp107_clock_pstate::{ClockBounds, ClockPstates},
    gp107_clock_transition::{
        slave_frequency, visit_validated_vf_points, FllClocks, LogicRail, OperatingPoint, GPC2CLK,
        GPC_DOMAIN, SYS2CLK, SYS_DOMAIN, XBAR2CLK, XBAR_DOMAIN,
    },
    gp107_voltage::ThermalVid,
    gp10x_boost3_governor::{
        FailClosedOutcome, MAX_BOOST3_GPC2_MHZ, MAX_BOOST3_VOLTAGE_UV, MAX_FACTORY_DELTA_KHZ,
        MAX_LADDER_POINTS, MIN_SUBRATED_GPC2_MHZ,
    },
};
use nv_rs_abi::NvStatus;

const fn clocks_at_or_below(a: FllClocks, b: FllClocks) -> bool {
    a.gpc_khz <= b.gpc_khz && a.xbar_khz <= b.xbar_khz && a.sys_khz <= b.sys_khz
}

/// True when `current` is above `rated` in any FLL clock domain or in either rail voltage
/// requirement (`target_uv` or `minimum_uv`).
pub const fn above_rated(current: OperatingPoint, rated: OperatingPoint) -> bool {
    !clocks_at_or_below(current.clocks, rated.clocks) || !rail_supports(rated.rail, current.rail)
}

const fn slaves_exceed_gpc(clocks: FllClocks) -> bool {
    clocks.xbar_khz > clocks.gpc_khz || clocks.sys_khz > clocks.gpc_khz
}

const fn rail_supports(rail: LogicRail, required: LogicRail) -> bool {
    rail.target_uv >= required.target_uv && rail.minimum_uv >= required.minimum_uv
}

const fn merge_rails(a: LogicRail, b: LogicRail) -> LogicRail {
    let minimum_uv = if a.minimum_uv >= b.minimum_uv {
        a.minimum_uv
    } else {
        b.minimum_uv
    };
    let target_raw = if a.target_uv >= b.target_uv {
        a.target_uv
    } else {
        b.target_uv
    };
    let target_uv = if target_raw >= minimum_uv {
        target_raw
    } else {
        minimum_uv
    };
    LogicRail {
        target_uv,
        minimum_uv,
    }
}

const fn min_clocks(a: FllClocks, b: FllClocks) -> FllClocks {
    FllClocks {
        gpc_khz: if a.gpc_khz <= b.gpc_khz {
            a.gpc_khz
        } else {
            b.gpc_khz
        },
        xbar_khz: if a.xbar_khz <= b.xbar_khz {
            a.xbar_khz
        } else {
            b.xbar_khz
        },
        sys_khz: if a.sys_khz <= b.sys_khz {
            a.sys_khz
        } else {
            b.sys_khz
        },
    }
}

/// True when `point` satisfies an independently established safe P8 baseline contract
/// (`expected_baseline`, e.g. from `gp107_clock_transition::p8_idle_operating_point`): clocks at
/// or below `expected_baseline`, rail supporting `expected_baseline.rail` while remaining at or
/// below `rated` (and supporting `rated.rail` whenever any clock domain reaches `rated`).
const fn clocks_valid(clocks: FllClocks) -> bool {
    clocks.gpc_khz > 0 && clocks.xbar_khz > 0 && clocks.sys_khz > 0 && !slaves_exceed_gpc(clocks)
}

const fn clocks_touch_or_exceed(lower: FllClocks, upper: FllClocks) -> bool {
    lower.gpc_khz >= upper.gpc_khz
        || lower.xbar_khz >= upper.xbar_khz
        || lower.sys_khz >= upper.sys_khz
}

fn rail_vid_valid(rail: LogicRail, vid_valid: &mut dyn FnMut(u32) -> bool) -> bool {
    vid_valid(rail.target_uv) && vid_valid(rail.minimum_uv)
}

fn point_vid_valid(point: OperatingPoint, vid_valid: &mut dyn FnMut(u32) -> bool) -> bool {
    validate_operating_point(point)
        && point.rail.target_uv <= MAX_BOOST3_VOLTAGE_UV
        && rail_vid_valid(point.rail, vid_valid)
}

fn is_safe_baseline(
    point: OperatingPoint,
    expected_baseline: OperatingPoint,
    rated: OperatingPoint,
    vid_valid: &mut dyn FnMut(u32) -> bool,
) -> bool {
    let clocks_within_baseline = clocks_at_or_below(point.clocks, expected_baseline.clocks);
    let touches_rated_clock = clocks_touch_or_exceed(point.clocks, rated.clocks);
    point_vid_valid(point, vid_valid)
        && point_vid_valid(expected_baseline, vid_valid)
        && !above_rated(point, rated)
        && clocks_within_baseline
        && rail_supports(point.rail, expected_baseline.rail)
        && (!touches_rated_clock || rail_supports(point.rail, rated.rail))
}

fn recovery_bounds_valid(
    rated: OperatingPoint,
    expected_baseline: OperatingPoint,
    vid_valid: &mut dyn FnMut(u32) -> bool,
) -> bool {
    point_vid_valid(rated, vid_valid)
        && is_safe_baseline(expected_baseline, expected_baseline, rated, vid_valid)
}

/// The point to assume after a transition from `cur` to `target` failed part-way: per
/// field, the higher of the two. Which requests took effect is not known (the rail may be
/// raised before a rejected FLL request, and an FLL request may be accepted before its
/// readback times out), so the cache must not understate either.
pub fn unverified_point(cur: OperatingPoint, target: OperatingPoint) -> OperatingPoint {
    OperatingPoint {
        clocks: FllClocks {
            gpc_khz: cur.clocks.gpc_khz.max(target.clocks.gpc_khz),
            xbar_khz: cur.clocks.xbar_khz.max(target.clocks.xbar_khz),
            sys_khz: cur.clocks.sys_khz.max(target.clocks.sys_khz),
        },
        rail: merge_rails(cur.rail, target.rail),
    }
}

const ZERO_POINT: OperatingPoint = OperatingPoint {
    clocks: FllClocks {
        gpc_khz: 0,
        xbar_khz: 0,
        sys_khz: 0,
    },
    rail: LogicRail {
        target_uv: 0,
        minimum_uv: 0,
    },
};

const MAX_POINT: OperatingPoint = OperatingPoint {
    clocks: FllClocks {
        gpc_khz: u32::MAX,
        xbar_khz: u32::MAX,
        sys_khz: u32::MAX,
    },
    rail: LogicRail {
        target_uv: u32::MAX,
        minimum_uv: u32::MAX,
    },
};

/// Outcome of a failed step-down `transition` RPC in [`execute_fail_closed_step_down`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionFailure {
    /// Hardware state was not mutated before the error (for example, the combined RPC was
    /// rejected before touching FLL or voltage), so the previous confirmed bounds still hold
    /// and two-phase clocks-first fallback remains safe.
    Unchanged(NvStatus),
    /// Hardware state may have been partially mutated (clocks or rail may now sit below the
    /// target), so confirmed lower bounds must be dropped and recovery must escalate to
    /// `restore_baseline` without risking a clocks-first raise.
    Partial(NvStatus),
}

impl TransitionFailure {
    pub const fn status(self) -> NvStatus {
        match self {
            Self::Unchanged(err) | Self::Partial(err) => err,
        }
    }
}

/// Operating-point cache tracking a conservative interval `[lower_bound, upper_bound]` plus
/// exact confirmation status (`confirmed`):
/// - `upper_bound` never understates clocks or voltage after a partial failure.
/// - `lower_bound` never overstates live clocks or voltage, so clocks-first recovery runs only
///   when live clocks are guaranteed `>= rated.clocks` (never raising clocks during a fault)
///   and live rail voltage is guaranteed `>= rated.rail` (never undervolting rated clocks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackedOperatingPoint {
    pub upper_bound: OperatingPoint,
    pub lower_bound: OperatingPoint,
    pub confirmed: bool,
    pub at_baseline: bool,
    pub curve_generation: u64,
}

impl TrackedOperatingPoint {
    pub const fn confirmed(point: OperatingPoint) -> Self {
        Self::confirmed_for_generation(point, 0)
    }

    pub const fn confirmed_for_generation(point: OperatingPoint, curve_generation: u64) -> Self {
        Self {
            upper_bound: point,
            lower_bound: point,
            confirmed: true,
            at_baseline: false,
            curve_generation,
        }
    }

    /// Construct a confirmed P8 baseline state (returned by `restore_baseline`).
    pub const fn baseline(point: OperatingPoint) -> Self {
        Self::baseline_for_generation(point, 0)
    }

    pub const fn baseline_for_generation(point: OperatingPoint, curve_generation: u64) -> Self {
        Self {
            upper_bound: point,
            lower_bound: point,
            confirmed: true,
            at_baseline: true,
            curve_generation,
        }
    }

    pub const fn matches_generation(&self, curve_generation: u64) -> bool {
        self.curve_generation == curve_generation
    }

    pub const fn is_confirmed(&self) -> bool {
        self.confirmed
            && self.lower_bound.clocks.gpc_khz == self.upper_bound.clocks.gpc_khz
            && self.lower_bound.clocks.xbar_khz == self.upper_bound.clocks.xbar_khz
            && self.lower_bound.clocks.sys_khz == self.upper_bound.clocks.sys_khz
            && self.lower_bound.rail.target_uv == self.upper_bound.rail.target_uv
            && self.lower_bound.rail.minimum_uv == self.upper_bound.rail.minimum_uv
    }

    pub const fn is_at_baseline(&self) -> bool {
        self.at_baseline
    }

    fn mark_unconfirmed(&mut self) {
        self.confirmed = false;
        self.at_baseline = false;
    }

    /// Record a partially failed transition toward `target`: raise `upper_bound` to the
    /// per-field maximum of the prior upper bound and `target`, and drop `lower_bound` to zero
    /// because an errored hardware RPC may have lowered clocks or rail below `target`.
    pub fn record_partial_transition(&mut self, target: OperatingPoint) {
        self.upper_bound = unverified_point(self.upper_bound, target);
        self.lower_bound = ZERO_POINT;
        self.mark_unconfirmed();
    }

    /// Record that phase 1 of two-phase recovery lowered clocks to `clocks` while the rail has
    /// not yet been confirmed at the rated voltage.
    pub fn record_clocks_lowered(&mut self, clocks: FllClocks) {
        self.upper_bound.clocks = clocks;
        self.lower_bound.clocks = clocks;
        self.mark_unconfirmed();
    }

    /// Invalidate the clock lower bound after a failed FLL fallback RPC.
    pub fn invalidate_clocks_lower_bound(&mut self) {
        self.lower_bound.clocks = ZERO_POINT.clocks;
        self.mark_unconfirmed();
    }

    /// Invalidate the rail lower bound after a failed voltage step-down RPC.
    pub fn invalidate_rail_lower_bound(&mut self) {
        self.lower_bound.rail = ZERO_POINT.rail;
        self.mark_unconfirmed();
    }

    /// Invalidate both bounds after a failed `restore_baseline`, which may have partially
    /// lowered the rail or partially raised a clock (for example from a sub-rated point below
    /// a P8 baseline clock) before failing.
    pub fn invalidate_confirmed_bounds(&mut self) {
        self.upper_bound = MAX_POINT;
        self.lower_bound = ZERO_POINT;
        self.mark_unconfirmed();
    }

    pub const fn confirmed_rail_supports(&self, required: LogicRail) -> bool {
        rail_supports(self.lower_bound.rail, required)
    }

    pub const fn confirmed_clocks_at_or_above(&self, required: FllClocks) -> bool {
        clocks_at_or_below(required, self.lower_bound.clocks)
    }

    /// True when the tracked state is confirmed, live hardware clocks are guaranteed
    /// `>= rated.clocks` (never raising clocks during a fault), and live rail voltage is
    /// guaranteed `>= rated.rail` (never undervolting rated clocks), authorizing the
    /// clocks-first recovery stages. Any unconfirmed state escalates straight to P8 baseline
    /// restoration.
    pub fn can_step_down_clocks_first(
        &self,
        rated: OperatingPoint,
        curve_generation: u64,
        mut vid_valid: impl FnMut(u32) -> bool,
    ) -> bool {
        self.is_confirmed()
            && self.matches_generation(curve_generation)
            && point_vid_valid(self.upper_bound, &mut vid_valid)
            && point_vid_valid(rated, &mut vid_valid)
            && self.confirmed_clocks_at_or_above(rated.clocks)
            && self.confirmed_rail_supports(rated.rail)
    }
}

/// Runs the requests of one transition (`apply(ctx, from, to)`) from a confirmed hardware
/// state and keeps the cache honest:
/// - Refuses to start a normal transition (`Err(NvStatus::INVALID_LOCK_STATE)`) when
///   `!current.is_confirmed()`, so an unverified upper bound after a prior partial failure
///   is never mistaken for the live hardware starting point (caller must recover via
///   [`execute_fail_closed_step_down`] first).
/// - On `Ok(())`, marks `target` confirmed; on `Err(err)`, marks the cache unconfirmed via
///   `record_partial_transition`.
pub fn track_transition<C, G, A>(
    ctx: &mut C,
    current: &mut TrackedOperatingPoint,
    target: OperatingPoint,
    target_generation: u64,
    curve_generation: u64,
    mut vid_valid: G,
    apply: A,
) -> Result<(), NvStatus>
where
    G: FnMut(u32) -> bool,
    A: FnOnce(&mut C, OperatingPoint, OperatingPoint) -> Result<(), NvStatus>,
{
    if !current.is_confirmed()
        || !current.matches_generation(curve_generation)
        || target_generation != curve_generation
    {
        return Err(NvStatus::INVALID_LOCK_STATE);
    }
    let from = current.upper_bound;
    if !point_vid_valid(from, &mut vid_valid) || !point_vid_valid(target, &mut vid_valid) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    match apply(ctx, from, target) {
        Ok(()) => {
            *current = TrackedOperatingPoint::confirmed_for_generation(target, curve_generation);
            Ok(())
        }
        Err(err) => {
            current.record_partial_transition(target);
            Err(err)
        }
    }
}

/// Execute the escalating fail-closed step-down sequence when power/thermal telemetry or a
/// transition RPC fails while boosted above the rated operating point:
/// 1. Normal transition to `rated` (descending clocks, then rated voltage).
/// 2. Two-phase fallback: lower clocks to `rated.clocks` at `current.upper_bound.rail`, then
///    lower rail to `rated.rail`.
/// 3. Last resort: `restore_baseline`, a safe P8 reset (plus MCLK P8 if active) whose callback
///    contract is: (a) before programming clocks, ensure the rail supports all potentially active
///    live clocks and `expected_baseline.clocks` — never lowering the rail first, and raising it
///    first when the live state may already be undervolted (for example after a warm VF refresh
///    or partial failure; if raising the rail fails, abort and return `Err` without lowering the
///    rail), (b) program and confirm reduced P8 clocks `<= expected_baseline.clocks` while that
///    safe rail is held, and (c) only *after* clock reduction is confirmed, lower the rail to a
///    target in `[expected_baseline.rail, rated.rail]`, returning the confirmed baseline
///    [`OperatingPoint`] validated by `is_safe_baseline`.
///
/// Clocks-first recovery stages (1 and 2) run only from a confirmed state (`current.is_confirmed()`)
/// with `current.lower_bound.clocks >= rated.clocks` and `current.lower_bound.rail >= rated.rail`,
/// so rated clocks are never raised or undervolted. Unconfirmed states (including after a partial
/// transition or interrupted two-phase step-down) and states below rated clocks or rail skip
/// stages 1-2 and escalate straight to stage 3's safe P8 restoration. If `restore_baseline` fails
/// or returns a point violating `is_safe_baseline`, confirmed bounds are invalidated
/// (`[ZERO_POINT, MAX_POINT]`). Stale or invalid bounds require independently safe P8
/// settings from the callback. Recovery attempts that restore only with healthy transport
/// and invalidates the cache regardless of the result.
#[allow(clippy::too_many_arguments)]
pub fn execute_fail_closed_step_down<C, T, F, V, R, P, G>(
    ctx: &mut C,
    current: &mut TrackedOperatingPoint,
    rated: OperatingPoint,
    expected_baseline: OperatingPoint,
    bounds_generation: u64,
    curve_generation: u64,
    mut vid_valid: G,
    is_transport_failed: P,
    mut transition: T,
    mut set_fll_at_current_rail: F,
    mut set_rated_voltage: V,
    mut restore_baseline: R,
) -> FailClosedOutcome
where
    G: FnMut(u32) -> bool,
    P: Fn(&C) -> bool,
    T: FnMut(&mut C, OperatingPoint) -> Result<(), TransitionFailure>,
    F: FnMut(&mut C, OperatingPoint) -> Result<(), NvStatus>,
    V: FnMut(&mut C, LogicRail) -> Result<(), NvStatus>,
    R: FnMut(&mut C) -> Result<OperatingPoint, NvStatus>,
{
    // Stale or invalid bounds cannot authorize a transition or confirm a restored point.
    // The restore callback must use independently safe P8 settings.
    let bounds_error = if bounds_generation != curve_generation {
        Some(NvStatus::INVALID_LOCK_STATE)
    } else if !recovery_bounds_valid(rated, expected_baseline, &mut vid_valid) {
        Some(NvStatus::INVALID_ARGUMENT)
    } else {
        None
    };
    if let Some(err) = bounds_error {
        if !is_transport_failed(ctx) {
            let _ = restore_baseline(ctx);
        }
        current.invalidate_confirmed_bounds();
        return FailClosedOutcome::Failed {
            err,
            clocks_lowered: false,
        };
    }
    if current.is_confirmed()
        && ((current.is_at_baseline()
            && is_safe_baseline(
                current.upper_bound,
                expected_baseline,
                rated,
                &mut vid_valid,
            ))
            || (current.upper_bound == rated && current.lower_bound == rated))
    {
        current.curve_generation = curve_generation;
        return FailClosedOutcome::AlreadyAtRated;
    }
    if is_transport_failed(ctx) {
        return FailClosedOutcome::Failed {
            err: NvStatus(0x40),
            clocks_lowered: false,
        };
    }

    let mut clocks_lowered = false;
    let first_err = if current.can_step_down_clocks_first(rated, curve_generation, &mut vid_valid) {
        let err = match transition(ctx, rated) {
            Ok(()) => {
                *current = TrackedOperatingPoint::confirmed_for_generation(rated, curve_generation);
                return FailClosedOutcome::SteppedToRated;
            }
            Err(TransitionFailure::Unchanged(err)) => err,
            Err(TransitionFailure::Partial(err)) => {
                current.record_partial_transition(rated);
                err
            }
        };
        if is_transport_failed(ctx) {
            return FailClosedOutcome::Failed {
                err,
                clocks_lowered: false,
            };
        }
        if current.can_step_down_clocks_first(rated, curve_generation, &mut vid_valid) {
            let clocks_at_cur_rail = OperatingPoint {
                clocks: rated.clocks,
                rail: current.upper_bound.rail,
            };
            let clocks_exceed_rated = !clocks_at_or_below(current.upper_bound.clocks, rated.clocks);
            if set_fll_at_current_rail(ctx, clocks_at_cur_rail).is_ok() {
                current.record_clocks_lowered(rated.clocks);
                clocks_lowered = clocks_exceed_rated;
                if !is_transport_failed(ctx) {
                    if set_rated_voltage(ctx, rated.rail).is_ok() {
                        *current = TrackedOperatingPoint::confirmed_for_generation(
                            rated,
                            curve_generation,
                        );
                        return FailClosedOutcome::SteppedToRatedTwoPhase(err);
                    }
                    current.invalidate_rail_lower_bound();
                }
            } else {
                current.invalidate_clocks_lower_bound();
            }
        }
        err
    } else {
        NvStatus::INVALID_LOCK_STATE
    };

    if !is_transport_failed(ctx) {
        match restore_baseline(ctx) {
            Ok(baseline)
                if is_safe_baseline(baseline, expected_baseline, rated, &mut vid_valid) =>
            {
                *current =
                    TrackedOperatingPoint::baseline_for_generation(baseline, curve_generation);
                return FailClosedOutcome::RestoredToBaseline(first_err);
            }
            Ok(_) | Err(_) => {
                current.invalidate_confirmed_bounds();
            }
        }
    }

    FailClosedOutcome::Failed {
        err: first_err,
        clocks_lowered,
    }
}

/// Sorted ladder of PMU-evaluated Boost 3.0 operating points, anchored at `rated_idx`
/// with optional sub-rated power/thermal cap entries below (`0..rated_idx`) and
/// boost entries above (`(rated_idx + 1)..len`).
#[derive(Debug, Eq)]
pub struct Boost3Ladder {
    points: [OperatingPoint; MAX_LADDER_POINTS],
    len: usize,
    rated_idx: usize,
    curve_generation: u64,
}

impl PartialEq for Boost3Ladder {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len
            || self.rated_idx != other.rated_idx
            || self.curve_generation != other.curve_generation
        {
            return false;
        }
        // Element-by-element comparison avoids slice `==` (`memcmp` GOT relocation) in kernel code.
        let mut i = 0usize;
        while i < self.len {
            if self.points[i] != other.points[i] {
                return false;
            }
            i += 1;
        }
        true
    }
}

impl Default for Boost3Ladder {
    fn default() -> Self {
        Self::empty()
    }
}

const fn validate_operating_point(point: OperatingPoint) -> bool {
    clocks_valid(point.clocks)
        && point.rail.minimum_uv != 0
        && point.rail.target_uv >= point.rail.minimum_uv
}

/// Resolve `(xbar_ratio, sys_ratio)` from the GPC clock program whose `(min_mhz, max_mhz]`
/// interval owns the *published* FLL-quantized `gpc_mhz`, so quantization or factory-OC shifts
/// across a program boundary always apply the destination program's slave ratios.
fn slave_ratios_for_gpc_mhz(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    gpc_mhz: u16,
    allow_above_top_program: bool,
) -> Result<(u8, u8), NvStatus> {
    let mut found = None;
    let mut top: Option<(u16, (u8, u8))> = None;
    programs.visit_master_program_intervals(
        domains,
        GPC_DOMAIN,
        |program_index, min_mhz, max_mhz| {
            let xbar = programs
                .slave_ratio(program_index, XBAR_DOMAIN)
                .ok_or(NvStatus::NOT_SUPPORTED)?;
            let sys = programs
                .slave_ratio(program_index, SYS_DOMAIN)
                .ok_or(NvStatus::NOT_SUPPORTED)?;
            if found.is_none() && gpc_mhz > min_mhz && gpc_mhz <= max_mhz {
                found = Some((xbar, sys));
            }
            if top.is_none_or(|(top_max, _)| max_mhz >= top_max) {
                top = Some((max_mhz, (xbar, sys)));
            }
            Ok(())
        },
    )?;
    if let Some(ratios) = found {
        return Ok(ratios);
    }
    if allow_above_top_program
        && let Some((top_max, ratios)) = top
        && gpc_mhz > top_max
    {
        return Ok(ratios);
    }
    Err(NvStatus::NOT_SUPPORTED)
}

/// Walk validated GPC VF rows via [`visit_validated_vf_points`]. Unlike
/// `gp107_clock_transition::point_at_or_above` (which checks exact `point.voltage_uv ==
/// round_up_uv(expected_uv)` on the single selected target), ladder construction only enforces
/// `point.voltage_uv >= expected_uv` and quantizes every emitted rung upward via `ThermalVid`,
/// preserving monotonicity across thermally shifted curves without mutating `point_at_or_above`.
fn visit_gpc_vf_points(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    mut on_point: impl FnMut(VfPair) -> Result<(), NvStatus>,
) -> Result<(), NvStatus> {
    // Track `(program_index, first_sat_uv)` once a program saturates at `program.max_mhz`.
    // Within a single program, trailing LUT rows repeating `program.max_mhz` at `>= first_sat_uv`
    // are ceiling-clamped entries rather than higher voltage requirements for `program.max_mhz`,
    // so skip them after VF validation. All interior rows (`pt.frequency_mhz < program.max_mhz`)
    // — including equal-frequency rows with rising or descending voltages — are forwarded
    // untouched so Pass 1 / Pass 2 always enforce the conservative running-max voltage envelope.
    let mut ceiling_sat: Option<(u8, u32)> = None;
    visit_validated_vf_points(domains, programs, status, GPC_DOMAIN, |program, pt, _| {
        if pt.frequency_mhz == program.max_mhz {
            match ceiling_sat {
                Some((sat_prog, first_uv)) if sat_prog == program.program_index => {
                    if pt.voltage_uv >= first_uv {
                        return Ok(());
                    }
                }
                _ => {
                    ceiling_sat = Some((program.program_index, pt.voltage_uv));
                }
            }
        } else {
            ceiling_sat = None;
        }
        on_point(pt)
    })
}

#[allow(clippy::too_many_arguments)]
fn build_ladder_point(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    fll: &[u8],
    rounded_gpc_mhz: u32,
    xbar_bounds: ClockBounds,
    sys_bounds: ClockBounds,
    target_uv: u32,
    minimum_uv: u32,
    allow_above_top_program: bool,
) -> Result<OperatingPoint, NvStatus> {
    let rounded_u16 = u16::try_from(rounded_gpc_mhz).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    let (xbar_ratio, sys_ratio) =
        slave_ratios_for_gpc_mhz(domains, programs, rounded_u16, allow_above_top_program)?;
    let gpc_khz = rounded_gpc_mhz.saturating_mul(1000);
    let xbar_khz = slave_frequency(fll, XBAR2CLK, rounded_u16, xbar_ratio, xbar_bounds)?;
    let sys_khz = slave_frequency(fll, SYS2CLK, rounded_u16, sys_ratio, sys_bounds)?;
    // Match `derive_pstate_operating_point(..., cap_gpc_slaves: true)`: reject generated ladder
    // points whose P0-clamped XBAR or SYS slave clock would exceed GPC.
    let clocks = FllClocks {
        gpc_khz,
        xbar_khz,
        sys_khz,
    };
    if slaves_exceed_gpc(clocks) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(OperatingPoint {
        clocks,
        rail: LogicRail {
            target_uv,
            minimum_uv,
        },
    })
}

impl Boost3Ladder {
    pub const fn empty() -> Self {
        Self {
            points: [ZERO_POINT; MAX_LADDER_POINTS],
            len: 0,
            rated_idx: 0,
            curve_generation: 0,
        }
    }

    /// Evaluated VF curve generation bound to this ladder (`0` when empty or unbound).
    pub const fn curve_generation(&self) -> u64 {
        self.curve_generation
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn rated_idx(&self) -> usize {
        self.rated_idx
    }

    /// The validated rated operating point anchored in this ladder, if populated.
    pub fn rated_point(&self) -> Option<OperatingPoint> {
        self.get(self.rated_idx)
    }

    /// True when the ladder is populated, bound to the current non-zero evaluated VF
    /// `curve_generation`, and its anchored rated point satisfies `required_rated` (rail supports
    /// `required_rated.rail` and clocks do not exceed `required_rated.clocks`). Requiring the
    /// exact curve generation ensures a warm VF refresh that raises an above-rated row's voltage
    /// without changing the rated anchor still invalidates stale boost rungs until rebuilt.
    /// True when this ladder was populated for the nonzero VF `curve_generation`.
    pub const fn matches_generation(&self, curve_generation: u64) -> bool {
        curve_generation != 0 && self.curve_generation == curve_generation
    }

    pub fn is_fresh_for(&self, required_rated: OperatingPoint, curve_generation: u64) -> bool {
        self.matches_generation(curve_generation)
            && self.rated_point().is_some_and(|lr| {
                rail_supports(lr.rail, required_rated.rail)
                    && clocks_at_or_below(lr.clocks, required_rated.clocks)
            })
    }

    fn clear_logical(&mut self) {
        self.len = 0;
        self.rated_idx = 0;
        self.curve_generation = 0;
    }

    /// Clear the ladder when it is stale relative to `(required_rated, curve_generation)`,
    /// preventing any stale boost entries from being read until rebuilt against the new VF curve.
    /// Returns `true` if a populated stale ladder was cleared.
    pub fn invalidate_if_stale(
        &mut self,
        required_rated: OperatingPoint,
        curve_generation: u64,
    ) -> bool {
        if self.len > 0 && !self.is_fresh_for(required_rated, curve_generation) {
            self.clear_logical();
            true
        } else {
            false
        }
    }

    /// Return entry `idx` only when the ladder is fresh for `(required_rated, curve_generation)`
    /// (preventing boost selection from a stale ladder after any VF refresh).
    pub fn get_for_rated(
        &self,
        idx: usize,
        required_rated: OperatingPoint,
        curve_generation: u64,
    ) -> Option<OperatingPoint> {
        if !self.is_fresh_for(required_rated, curve_generation) {
            return None;
        }
        self.get(idx)
    }

    /// Like [`Self::cap_index_for_voltage`], but returns `None` when the ladder is stale for
    /// `(required_rated, curve_generation)` so callers cannot select boost rungs before rebuilding.
    pub fn cap_index_for_rated_voltage(
        &self,
        required_rated: OperatingPoint,
        curve_generation: u64,
        vrel_uv: u32,
    ) -> Option<usize> {
        if !self.is_fresh_for(required_rated, curve_generation) {
            return None;
        }
        Some(self.cap_index_for_voltage(vrel_uv))
    }

    /// Populate the ladder from an evaluated VF curve with the default GP102 ceiling and bind
    /// it to the caller's non-zero `curve_generation` counter.
    #[allow(clippy::too_many_arguments)]
    pub fn populate_from_curve_for_generation(
        &mut self,
        rom: &[u8],
        fll: &[u8],
        status: &[u8],
        regulator: &ThermalVid,
        rated_peak: OperatingPoint,
        factory_delta_khz: i32,
        vrel_uv: u32,
        curve_generation: u64,
    ) -> Result<usize, NvStatus> {
        self.populate_from_curve_bounded_for_generation(
            rom,
            fll,
            status,
            regulator,
            rated_peak,
            factory_delta_khz,
            vrel_uv,
            MAX_BOOST3_GPC2_MHZ,
            curve_generation,
        )
    }

    /// Populate the ladder with an explicit board-specific `max_boost_gpc2_mhz` ceiling (e.g.
    /// `GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ`) and bind it to the caller's non-zero
    /// `curve_generation` counter. Fails closed (`clear_logical`) on error or `curve_generation == 0`.
    #[allow(clippy::too_many_arguments)]
    pub fn populate_from_curve_bounded_for_generation(
        &mut self,
        rom: &[u8],
        fll: &[u8],
        status: &[u8],
        regulator: &ThermalVid,
        rated_peak: OperatingPoint,
        factory_delta_khz: i32,
        vrel_uv: u32,
        max_boost_gpc2_mhz: u16,
        curve_generation: u64,
    ) -> Result<usize, NvStatus> {
        if curve_generation == 0 {
            self.clear_logical();
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let n = self.populate_from_curve_bounded(
            rom,
            fll,
            status,
            regulator,
            rated_peak,
            factory_delta_khz,
            vrel_uv,
            max_boost_gpc2_mhz,
        )?;
        self.curve_generation = curve_generation;
        Ok(n)
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, idx: usize) -> Option<OperatingPoint> {
        (idx < self.len).then(|| self.points[idx])
    }

    pub fn index_at_or_below(&self, gpc_khz: u32) -> Option<usize> {
        self.points
            .iter()
            .take(self.len)
            .rposition(|point| point.clocks.gpc_khz <= gpc_khz)
    }

    /// Highest ladder index at or above the rated index whose target voltage is
    /// `<= min(vrel_uv, MAX_BOOST3_VOLTAGE_UV)`, floored at the rated index (`rated_idx` clamped
    /// to the last populated entry, or `0` if empty).
    ///
    /// The rated index is returned even when its target voltage exceeds the `V_rel` limit
    /// (`min(vrel_uv, MAX_BOOST3_VOLTAGE_UV)`), including when sub-rated entries below it fall
    /// within the limit.
    pub fn cap_index_for_voltage(&self, vrel_uv: u32) -> usize {
        let limit = vrel_uv.min(MAX_BOOST3_VOLTAGE_UV);
        let floor = self.rated_idx.min(self.len.saturating_sub(1));
        let mut best = floor;
        for (idx, pt) in self
            .points
            .iter()
            .enumerate()
            .take(self.len)
            .skip(floor + 1)
        {
            if pt.rail.target_uv <= limit {
                best = idx;
            } else {
                break;
            }
        }
        best
    }

    /// Populate this ladder from the VBIOS clock/program tables and PMU-evaluated VF `status`,
    /// bounded by the default GP102 Boost 3.0 GPC2CLK ceiling (`MAX_BOOST3_GPC2_MHZ`).
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub fn populate_from_curve(
        &mut self,
        rom: &[u8],
        fll: &[u8],
        status: &[u8],
        regulator: &ThermalVid,
        rated_peak: OperatingPoint,
        factory_delta_khz: i32,
        vrel_uv: u32,
    ) -> Result<usize, NvStatus> {
        self.populate_from_curve_bounded(
            rom,
            fll,
            status,
            regulator,
            rated_peak,
            factory_delta_khz,
            vrel_uv,
            MAX_BOOST3_GPC2_MHZ,
        )
    }

    /// Populate this ladder from the VBIOS clock/program tables and PMU-evaluated VF `status`,
    /// enforcing an explicit board-specific GPC2CLK ceiling (`max_boost_gpc2_mhz`, e.g.
    /// `MAX_BOOST3_GPC2_MHZ` on GP102 or `GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ` on Tesla P4) and
    /// quantizing/validating every published rail voltage against the board's `ThermalVid` PWM grid.
    ///
    /// On any error the ladder is left empty (`len == 0, rated_idx == 0`).
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub fn populate_from_curve_bounded(
        &mut self,
        rom: &[u8],
        fll: &[u8],
        status: &[u8],
        regulator: &ThermalVid,
        rated_peak: OperatingPoint,
        factory_delta_khz: i32,
        vrel_uv: u32,
        max_boost_gpc2_mhz: u16,
    ) -> Result<usize, NvStatus> {
        self.clear_logical();

        if max_boost_gpc2_mhz == 0
            || max_boost_gpc2_mhz > MAX_BOOST3_GPC2_MHZ
            || !validate_operating_point(rated_peak)
            || rated_peak.clocks.gpc_khz > u32::from(max_boost_gpc2_mhz).saturating_mul(1000)
            || rated_peak.rail.target_uv > MAX_BOOST3_VOLTAGE_UV
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        regulator.expected_duty(rated_peak.rail.target_uv)?;
        regulator.expected_duty(rated_peak.rail.minimum_uv)?;

        let pstates = ClockPstates::from_rom(rom)?;
        let active = pstates.state_by_id(0).ok_or(NvStatus::NOT_SUPPORTED)?;
        let domains = ClockDomains::from_rom(rom)?;
        let programs = ClockPrograms::from_rom(rom)?;
        let gpc_scale = gp107_clock_fll::frequency_scale(fll, GPC2CLK, None)?;
        let xbar_scale = gp107_clock_fll::frequency_scale(fll, XBAR2CLK, None)?;
        let sys_scale = gp107_clock_fll::frequency_scale(fll, SYS2CLK, None)?;
        if [
            (rated_peak.clocks.gpc_khz, gpc_scale),
            (rated_peak.clocks.xbar_khz, xbar_scale),
            (rated_peak.clocks.sys_khz, sys_scale),
        ]
        .into_iter()
        .any(|(khz, scale)| {
            khz % 1000 != 0
                || !u16::try_from(khz / 1000)
                    .is_ok_and(|mhz| scale.round_down(mhz) == u32::from(mhz))
        }) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let clamped_delta_khz = factory_delta_khz.clamp(0, MAX_FACTORY_DELTA_KHZ);
        let delta_mhz = u16::try_from(clamped_delta_khz / 1000).unwrap_or(0);
        let gpc_bounds = active.clocks[usize::from(GPC_DOMAIN)];
        let xbar_bounds = active.clocks[usize::from(XBAR_DOMAIN)];
        let sys_bounds = active.clocks[usize::from(SYS_DOMAIN)];
        let in_domain_bounds = |khz: u32, bounds: ClockBounds| {
            let min_khz = u32::from(bounds.min_mhz).saturating_mul(1000);
            let max_khz = u32::from(bounds.max_mhz).saturating_mul(1000);
            khz >= min_khz && khz <= max_khz
        };
        let floor_gpc_mhz = gpc_bounds
            .nominal_mhz
            .max(gpc_bounds.min_mhz)
            .max(MIN_SUBRATED_GPC2_MHZ);
        let max_gpc_mhz = gpc_bounds
            .max_mhz
            .saturating_add(delta_mhz)
            .min(max_boost_gpc2_mhz);
        let min_gpc_khz = u32::from(gpc_bounds.min_mhz).saturating_mul(1000);
        let max_gpc_khz = u32::from(max_gpc_mhz).saturating_mul(1000);
        if rated_peak.clocks.gpc_khz < min_gpc_khz
            || rated_peak.clocks.gpc_khz > max_gpc_khz
            || !in_domain_bounds(rated_peak.clocks.xbar_khz, xbar_bounds)
            || !in_domain_bounds(rated_peak.clocks.sys_khz, sys_bounds)
            || slaves_exceed_gpc(rated_peak.clocks)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let max_uv = vrel_uv.min(MAX_BOOST3_VOLTAGE_UV);
        let min_uv = rated_peak.rail.minimum_uv;
        let sub_rated_cap = MAX_LADDER_POINTS / 2;

        let mut len = 0usize;
        let mut sub_head = 0usize;

        // Pass 1: Sub-rated points below `rated_peak` for power-limit / thermal-target step-down.
        // Every strictly sub-rated VF row (`raw_gpc_khz < rated_peak.clocks.gpc_khz`) must fit
        // within `rated_peak.rail.target_uv`. Rows at or above `rated_peak.clocks.gpc_khz`
        // establish `rated_covered` while their voltage stays within `rated_peak.rail.target_uv`;
        // subsequent higher-voltage rows (including equal-frequency FLL plateaus at rated) stop
        // sub-rated admission without invalidating an already-covered rated anchor.
        let mut sub_running_max_uv = min_uv;
        let mut saw_above_rated_over_volt = false;
        let mut rated_covered = false;
        visit_gpc_vf_points(&domains, &programs, status, |pt| {
            let raw_gpc_khz = u32::from(pt.frequency_mhz).saturating_mul(1000);
            let rounded_gpc_mhz = gpc_scale.round_down(pt.frequency_mhz);
            let gpc_khz = rounded_gpc_mhz.saturating_mul(1000);
            let pt_vid_uv = regulator.round_up_uv(pt.voltage_uv);
            if raw_gpc_khz < rated_peak.clocks.gpc_khz {
                let vid_uv = pt_vid_uv?;
                sub_running_max_uv = sub_running_max_uv.max(vid_uv);
                if sub_running_max_uv > rated_peak.rail.target_uv {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
            } else {
                match pt_vid_uv {
                    Ok(vid_uv) if vid_uv <= rated_peak.rail.target_uv => {
                        if !saw_above_rated_over_volt
                            && !rated_covered
                            && gpc_khz >= rated_peak.clocks.gpc_khz
                        {
                            let expected_rated = build_ladder_point(
                                &domains,
                                &programs,
                                fll,
                                rated_peak.clocks.gpc_khz / 1000,
                                xbar_bounds,
                                sys_bounds,
                                rated_peak.rail.target_uv,
                                rated_peak.rail.minimum_uv,
                                false,
                            )
                            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                            if expected_rated.clocks != rated_peak.clocks {
                                return Err(NvStatus::INVALID_ARGUMENT);
                            }
                            rated_covered = true;
                        }
                    }
                    _ => {
                        // At-or-above-rated row requiring more voltage than rated (or above
                        // regulator ceiling): stop admitting further sub-rated points while
                        // preserving prior plateau coverage and continuing VF validation.
                        saw_above_rated_over_volt = true;
                    }
                }
            }
            if saw_above_rated_over_volt {
                return Ok(());
            }
            if pt.frequency_mhz < floor_gpc_mhz || rounded_gpc_mhz < u32::from(floor_gpc_mhz) {
                return Ok(());
            }
            if gpc_khz == 0 || gpc_khz >= rated_peak.clocks.gpc_khz {
                return Ok(());
            }
            let last_sub_idx = if len > 0 {
                Some((sub_head + len - 1) % sub_rated_cap)
            } else {
                None
            };
            if let Some(prev_idx) = last_sub_idx
                && gpc_khz <= self.points[prev_idx].clocks.gpc_khz
            {
                if sub_running_max_uv > self.points[prev_idx].rail.target_uv {
                    self.points[prev_idx].rail.target_uv = sub_running_max_uv;
                }
                return Ok(());
            }
            let target_uv = sub_running_max_uv;
            // FLL scales for GPC2CLK/XBAR2CLK/SYS2CLK were validated upfront, so an error
            // here means this point's slave frequency does not fit P0 bounds; skip it rather
            // than discarding the rated anchor and other representable points.
            let Ok(point) = build_ladder_point(
                &domains,
                &programs,
                fll,
                rounded_gpc_mhz,
                xbar_bounds,
                sys_bounds,
                target_uv,
                min_uv,
                false,
            ) else {
                return Ok(());
            };
            if point.clocks.xbar_khz > rated_peak.clocks.xbar_khz
                || point.clocks.sys_khz > rated_peak.clocks.sys_khz
                || last_sub_idx.is_some_and(|prev_idx| {
                    point.clocks.xbar_khz < self.points[prev_idx].clocks.xbar_khz
                        || point.clocks.sys_khz < self.points[prev_idx].clocks.sys_khz
                })
            {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            // Retain the highest `sub_rated_cap` sub-rated rungs immediately below
            // `rated_peak` using an in-place ring buffer (no overlapping `copy_within` /
            // `memmove` relocation in kernel objects); P8 restore covers lower frequencies.
            if len < sub_rated_cap {
                self.points[len] = point;
                len += 1;
            } else {
                self.points[sub_head] = point;
                sub_head = (sub_head + 1) % sub_rated_cap;
            }
            Ok(())
        })?;
        // Unwrap the in-place sub-rated ring buffer via 3-reversal element swaps (0 extra stack,
        // no `memmove`) when eviction occurred.
        if sub_head != 0 {
            fn reverse_points(slice: &mut [OperatingPoint]) {
                let mut lo = 0usize;
                let mut hi = slice.len().saturating_sub(1);
                while lo < hi {
                    slice.swap(lo, hi);
                    lo += 1;
                    hi -= 1;
                }
            }
            reverse_points(&mut self.points[..sub_head]);
            reverse_points(&mut self.points[sub_head..sub_rated_cap]);
            reverse_points(&mut self.points[..sub_rated_cap]);
        }

        if !rated_covered {
            return Err(NvStatus::INVALID_ARGUMENT);
        }

        let rated_idx = len;
        self.points[len] = rated_peak;
        len += 1;

        // Pass 2: Boost 3.0 points above `rated_peak`, applying the VBIOS Factory OC delta
        // (`BIT 'P' +0x98`, e.g. +152 MHz GPC2 on factory-OC GP102 boards) as a rightward
        // frequency shift of the PMU-evaluated base VF curve at each row's VID-quantized voltage
        // (`SD-5588`), bounded by `min(vrel_uv, MAX_BOOST3_VOLTAGE_UV)`.
        // Require the unshifted base VF row to sit strictly above `rated_peak.clocks.gpc_khz` so a
        // sub-rated base row can never be promoted above `rated_peak` at `rated_peak`'s voltage,
        // and stop immediately once the quantized running voltage exceeds `max_uv` (or the
        // regulator ceiling) so a subsequent dipped voltage row can never be admitted.
        let mut boost_running_max_uv = min_uv;
        let mut stop_admitting = false;
        visit_gpc_vf_points(&domains, &programs, status, |pt| {
            let raw_gpc_khz = u32::from(pt.frequency_mhz).saturating_mul(1000);
            let unclipped_mhz = pt.frequency_mhz.saturating_add(delta_mhz);
            let clipped_to_ceiling = unclipped_mhz > max_gpc_mhz;
            let eff_mhz = unclipped_mhz.min(max_gpc_mhz);
            let rounded_gpc_mhz = gpc_scale.round_down(eff_mhz);
            let gpc_khz = rounded_gpc_mhz.saturating_mul(1000);
            let pt_vid_uv = regulator.round_up_uv(pt.voltage_uv).ok();

            // Even after boost admission stops, any unclipped row strictly above rated that still
            // rounds down onto the rated FLL step with a voltage above `rated_peak.rail.target_uv`
            // (or above the regulator ceiling) proves the rated FLL step is undervolted -> fail
            // closed.
            if raw_gpc_khz > rated_peak.clocks.gpc_khz
                && !clipped_to_ceiling
                && gpc_khz <= self.points[rated_idx].clocks.gpc_khz
                && !pt_vid_uv.is_some_and(|uv| uv <= self.points[rated_idx].rail.target_uv)
            {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            if stop_admitting {
                return Ok(());
            }

            let Some(next_max_uv) = pt_vid_uv
                .map(|vid_uv| boost_running_max_uv.max(vid_uv))
                .filter(|&uv| uv <= max_uv)
            else {
                // Unclipped boost row collapsing onto the last emitted boost rung with a voltage
                // above `max_uv` (or above regulator ceiling): pop that rung so it cannot stay
                // selectable at the earlier lower VID, then stop admitting further rungs.
                if raw_gpc_khz > rated_peak.clocks.gpc_khz
                    && !clipped_to_ceiling
                    && len - 1 > rated_idx
                    && gpc_khz <= self.points[len - 1].clocks.gpc_khz
                {
                    len -= 1;
                }
                stop_admitting = true;
                return Ok(());
            };
            boost_running_max_uv = next_max_uv;
            if raw_gpc_khz <= rated_peak.clocks.gpc_khz
                || boost_running_max_uv < rated_peak.rail.target_uv
            {
                return Ok(());
            }
            // Both `boost_running_max_uv` and `self.points[len - 1].rail.target_uv` are `<= max_uv`.
            let target_uv = boost_running_max_uv.max(self.points[len - 1].rail.target_uv);
            if gpc_khz <= self.points[len - 1].clocks.gpc_khz {
                // Faster rows clipped down to `max_gpc_mhz` must not inflate the already-stored
                // ceiling rung. For unclipped boost rows colliding onto an emitted boost rung
                // (`len - 1 > rated_idx`), raise the stored rung's voltage (even when
                // `len == MAX_LADDER_POINTS`); rated-anchor collisions were handled above.
                if !clipped_to_ceiling
                    && len - 1 > rated_idx
                    && target_uv > self.points[len - 1].rail.target_uv
                {
                    self.points[len - 1].rail.target_uv = target_uv;
                }
                return Ok(());
            }
            if len >= MAX_LADDER_POINTS {
                stop_admitting = true;
                return Ok(());
            }
            // FLL scales were validated upfront; if a boost step's slave clock cannot be
            // represented within P0 bounds, stop Pass 2 while preserving the valid rated
            // anchor and all lower points.
            let Ok(point) = build_ladder_point(
                &domains,
                &programs,
                fll,
                rounded_gpc_mhz,
                xbar_bounds,
                sys_bounds,
                target_uv,
                min_uv,
                true,
            ) else {
                stop_admitting = true;
                return Ok(());
            };
            if point.clocks.xbar_khz < self.points[len - 1].clocks.xbar_khz
                || point.clocks.sys_khz < self.points[len - 1].clocks.sys_khz
            {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            self.points[len] = point;
            len += 1;
            Ok(())
        })?;

        self.len = len;
        self.rated_idx = rated_idx;
        Ok(self.len)
    }
}

/// Validated, VID-representable recovery bounds carried by [`RatedRefreshOutcome::Invalidated`]
/// when a safe P8 baseline rail still exists under the live VF curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidatedRecovery {
    pub required_baseline: OperatingPoint,
    pub recovery_rated: OperatingPoint,
}

/// Result of validating a candidate refreshed rated operating point against boot-time peak
/// bounds, the established P8 baseline, the Boost 3.0 voltage ceiling, and the board VID grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RatedRefreshOutcome {
    /// Candidate passed validation (with rail requirements conservatively joined against
    /// `current_rated`) and is safe to publish.
    Accepted(OperatingPoint),
    /// No candidate sample was supplied (`None`); caller may retain `current_rated`.
    Unavailable(OperatingPoint),
    /// An evaluated candidate violated ceiling, baseline, peak-clock, or VID invariants (for
    /// example a warm VF curve requiring `> MAX_BOOST3_VOLTAGE_UV` at rated clocks or requiring a
    /// higher rail at `baseline` clocks).
    ///
    /// Callers MUST invalidate confirmed bounds. When `recovery` is `Some(bounds)`, pass
    /// `bounds.recovery_rated` and `bounds.required_baseline` to [`execute_fail_closed_step_down`]
    /// so an undervolted pre-refresh baseline is never marked confirmed. When `recovery` is `None`
    /// (for example an off-grid or over-ceiling voltage at baseline clocks, or a malformed
    /// baseline), no validated representable safe recovery point exists and callers MUST refuse to
    /// mark any baseline confirmed until revalidated.
    Invalidated {
        err: NvStatus,
        recovery: Option<InvalidatedRecovery>,
    },
}

/// Validate a candidate live rated operating point against the boot-time per-domain frequency
/// bounds (`peak_clocks`), the established safe P8 `baseline`, the Boost 3.0 voltage ceiling,
/// and the board's VID grid (`vid_valid`).
///
/// Distinguishes [`RatedRefreshOutcome::Unavailable`] (`candidate == None`) from
/// [`RatedRefreshOutcome::Invalidated`] (an evaluated candidate that exceeds the ceiling or
/// breaks baseline/VID invariants), providing `recovery: Some(InvalidatedRecovery)` only when
/// both recovery bounds are valid, VID-representable, and within `MAX_BOOST3_VOLTAGE_UV`.
pub fn select_refreshed_rated_point(
    current_rated: OperatingPoint,
    candidate: Option<OperatingPoint>,
    peak_clocks: FllClocks,
    baseline: OperatingPoint,
    mut vid_valid: impl FnMut(u32) -> bool,
) -> RatedRefreshOutcome {
    let Some(live) = candidate else {
        return RatedRefreshOutcome::Unavailable(current_rated);
    };
    // Validate `baseline` independently before merging or publishing so a malformed or off-grid
    // baseline can neither be silently repaired by `merge_rails` nor accepted alongside a valid
    // rated candidate.
    let baseline_valid = point_vid_valid(baseline, &mut vid_valid);
    if !baseline_valid {
        return RatedRefreshOutcome::Invalidated {
            err: NvStatus::INVALID_ARGUMENT,
            recovery: None,
        };
    }
    let invalidated = |live_rail: Option<LogicRail>, vid_valid: &mut dyn FnMut(u32) -> bool| {
        // Any candidate whose clocks touch or fall below `baseline.clocks` in any domain overlaps
        // the baseline region regardless of whether the candidate also failed clock, peak, rail,
        // or VID validation. Only an exact P8 evaluation (`live.clocks == baseline.clocks`) with
        // a valid, VID-representable `live_rail` may synthesize updated recovery bounds; every
        // other baseline-touching invalidation fails closed with `recovery: None`.
        let touches_baseline = clocks_touch_or_exceed(baseline.clocks, live.clocks);
        let (required_baseline, recovery_rated) = if touches_baseline {
            let Some(rail) = live_rail else {
                return RatedRefreshOutcome::Invalidated {
                    err: NvStatus::INVALID_ARGUMENT,
                    recovery: None,
                };
            };
            if live.clocks != baseline.clocks {
                return RatedRefreshOutcome::Invalidated {
                    err: NvStatus::INVALID_ARGUMENT,
                    recovery: None,
                };
            }
            let baseline_rail = merge_rails(baseline.rail, rail);
            (
                OperatingPoint {
                    clocks: baseline.clocks,
                    rail: baseline_rail,
                },
                OperatingPoint {
                    clocks: current_rated.clocks,
                    rail: merge_rails(current_rated.rail, baseline_rail),
                },
            )
        } else {
            (baseline, current_rated)
        };
        let valid_recovery = recovery_bounds_valid(recovery_rated, required_baseline, vid_valid);
        RatedRefreshOutcome::Invalidated {
            err: NvStatus::INVALID_ARGUMENT,
            recovery: valid_recovery.then_some(InvalidatedRecovery {
                required_baseline,
                recovery_rated,
            }),
        }
    };
    let live_valid = point_vid_valid(live, &mut vid_valid);
    if !live_valid || !clocks_at_or_below(live.clocks, peak_clocks) {
        return invalidated(live_valid.then_some(live.rail), &mut vid_valid);
    }
    // Conservatively join the rail requirements (`max(target_uv)`, `max(minimum_uv)`) across both
    // incomparable directions (higher target / lower floor OR lower target / higher floor), then
    // validate the *final* merged point against `baseline`, ceiling, and VID grid before publishing.
    let merged = OperatingPoint {
        clocks: live.clocks,
        rail: merge_rails(live.rail, current_rated.rail),
    };
    let baseline_ok = is_safe_baseline(baseline, baseline, merged, &mut vid_valid);
    if !point_vid_valid(merged, &mut vid_valid)
        || !baseline_ok
        || !rail_supports(merged.rail, baseline.rail)
    {
        return invalidated(Some(merged.rail), &mut vid_valid);
    }
    RatedRefreshOutcome::Accepted(merged)
}

/// Select the single validated rated operating point shared by acquire, voltage-cap
/// validation, and fail-closed recovery.
///
/// When Boost 3.0 is present (`Some((ladder, stored_rated, curve_generation))`):
/// - The ladder's anchored rated point is consulted **only** when `curve_generation != 0` and
///   `ladder.curve_generation() == curve_generation`; a stale ladder from an earlier VF
///   generation is ignored.
/// - When the ladder matches `curve_generation`, rails are conservatively joined via `merge_rails`
///   and clocks conservatively take `min_clocks(ladder_rated.clocks, stored_rated.clocks)` (capped
///   by `peak_bound.clocks`), so a ladder anchor can never republish higher clocks over a lower
///   `stored_rated` (consistent with [`Boost3Ladder::is_fresh_for`]) while never undervolting
///   either candidate.
///
/// Never reverts to the cold-boot `peak_bound` voltage while Boost 3.0 is present; returns
/// `peak_bound` when Boost 3.0 is absent.
pub fn select_rated_operating_point(
    peak_bound: OperatingPoint,
    boost3: Option<(&Boost3Ladder, OperatingPoint, u64)>,
) -> OperatingPoint {
    match boost3 {
        Some((ladder, stored_rated, curve_generation)) => {
            let fresh_ladder_rated = ladder
                .matches_generation(curve_generation)
                .then(|| ladder.rated_point())
                .flatten();
            match fresh_ladder_rated {
                Some(ladder_rated) => OperatingPoint {
                    clocks: min_clocks(
                        min_clocks(ladder_rated.clocks, stored_rated.clocks),
                        peak_bound.clocks,
                    ),
                    rail: merge_rails(ladder_rated.rail, stored_rated.rail),
                },
                None => OperatingPoint {
                    clocks: min_clocks(stored_rated.clocks, peak_bound.clocks),
                    rail: stored_rated.rail,
                },
            }
        }
        None => peak_bound,
    }
}

#[cfg(test)]
mod tests {
    use super::gp107_clock_fll::LUT_POINTS;
    extern crate std;
    use super::*;
    use crate::gpu::gp107_clock_vfe::ClockVfe;
    use crate::gpu::gp10x_boost3_governor::{
        resolve_voltage_cap_uv, Boost3Governor, VoltageCapError, GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ,
    };

    fn test_point(gpc_khz: u32, target_uv: u32) -> OperatingPoint {
        OperatingPoint {
            clocks: FllClocks {
                gpc_khz,
                xbar_khz: gpc_khz.saturating_mul(97) / 100,
                sys_khz: gpc_khz.saturating_mul(90) / 100,
            },
            rail: LogicRail {
                target_uv,
                minimum_uv: 781_250,
            },
        }
    }

    fn test_regulator() -> ThermalVid {
        super::super::gp107_voltage::test_rom::synthetic_thermal_vid(
            128, 450_000, 1_250_000, 450_000, 800_000,
        )
    }

    fn test_vid_grid_ok(uv: u32) -> bool {
        test_regulator().expected_duty(uv).is_ok()
    }

    fn make_synthetic_ladder_fixture(
        uv_offset: u32,
    ) -> (std::vec::Vec<u8>, std::vec::Vec<u8>, std::vec::Vec<u8>) {
        let mut rom = std::vec![0u8; 0x1000];
        let bit = 0x100usize;
        rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 2;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);
        // Token 'P' v2 @ 0x200
        let t0 = bit + 12;
        rom[t0] = b'P';
        rom[t0 + 1] = 2;
        rom[t0 + 2..t0 + 4].copy_from_slice(&0x40u16.to_le_bytes());
        rom[t0 + 4..t0 + 6].copy_from_slice(&0x0200u16.to_le_bytes());
        // Token 'C' v2 @ 0x260
        let t1 = t0 + 6;
        rom[t1] = b'C';
        rom[t1 + 1] = 2;
        rom[t1 + 2..t1 + 4].copy_from_slice(&0x20u16.to_le_bytes());
        rom[t1 + 4..t1 + 6].copy_from_slice(&0x0260u16.to_le_bytes());

        // P+0x00 -> PState 5.0 @ 0x300, P+0x38 -> VPState 2.0 @ 0x480
        rom[0x200..0x204].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x238..0x23c].copy_from_slice(&0x0480u32.to_le_bytes());
        rom[0x300..0x30a].copy_from_slice(&[0x50, 10, 3, 2, 6, 9, 0, 7, 0, 5]);
        rom[0x30a] = 7; // P8
        rom[0x30a + (3 + 9 * 6)] = 15; // P0
        let mut write_ps_dom = |slot: usize, dom: usize, nom: u16, mn: u16, mx: u16| {
            let co = 0x30a + slot * (3 + 9 * 6) + 3 + dom * 6;
            rom[co..co + 2].copy_from_slice(&nom.to_le_bytes());
            let lim = u32::from(mn) | (u32::from(mx) << 14);
            rom[co + 2..co + 6].copy_from_slice(&lim.to_le_bytes());
        };
        for d in 0..9 {
            write_ps_dom(0, d, 1215, 278, 1215);
            write_ps_dom(1, d, 1215, 278, 3822);
        }
        write_ps_dom(1, 0, 1139, 278, 3822);
        write_ps_dom(1, 1, 1594, 1594, 3695);
        write_ps_dom(1, 3, 1468, 1468, 3417);

        // VPState 2.0 @ 0x480
        rom[0x480..0x490].copy_from_slice(&[
            0x20, 0x10, 1, 1, 4, 10, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
        rom[0x490] = 15;
        rom[0x491..0x495].copy_from_slice(&(2960u32 | (2960u32 << 14)).to_le_bytes());

        // C+0x08 -> ClockDomains @ 0x600, C+0x0c -> ClockPrograms @ 0x680, C+0x10 -> FLL @ 0x700
        rom[0x268..0x26c].copy_from_slice(&0x0600u32.to_le_bytes());
        rom[0x26c..0x270].copy_from_slice(&0x0680u32.to_le_bytes());
        rom[0x270..0x274].copy_from_slice(&0x0700u32.to_le_bytes());
        rom[0x600..0x607].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
        for (i, u) in usages.into_iter().enumerate() {
            let o = 0x607 + i * 9;
            rom[o] = u;
            if u != 0 {
                let prog = match i {
                    2 => 1u8,
                    7 => 2u8,
                    _ => 0u8,
                };
                rom[o + 1] = prog;
                rom[o + 2] = prog;
            }
            if i == 0 {
                rom[o + 3..o + 5].copy_from_slice(&(-400i16).to_le_bytes());
                rom[o + 5..o + 7].copy_from_slice(&(2400i16).to_le_bytes());
            }
        }
        // ClockPrograms @ 0x680: 3 entries (prog 0 = GPC FLL master ratio, prog 1/2 = unused VFE)
        rom[0x680..0x688].copy_from_slice(&[0x10, 8, 13, 3, 3, 4, 2, 1]);
        let p0 = 0x688usize;
        rom[p0] = 0xa0; // usage=0 (MASTER_RATIO), src=2 (FLL), oc=1
        rom[p0 + 1..p0 + 3].copy_from_slice(&3822u16.to_le_bytes());
        rom[p0 + 13..p0 + 16].copy_from_slice(&[1, 97, 0]);
        rom[p0 + 16..p0 + 19].copy_from_slice(&[3, 90, 0]);
        rom[p0 + 19..p0 + 25].fill(0xff);
        rom[p0 + 25] = 8; // valid VFE index
        for extra in 1..3usize {
            let pe = p0 + extra * 27;
            rom[pe] = 0x00;
            rom[pe + 1..pe + 3].copy_from_slice(&1215u16.to_le_bytes());
            rom[pe + 13..pe + 25].fill(0xff);
            rom[pe + 25] = 0xff; // no VFE points
        }

        // FLL @ 0x700: 3 controllers (GPC0 id=3, SYS id=0, XBAR id=2), ref=405, div=16
        rom[0x700..0x706].copy_from_slice(&[0x10, 6, 15, 3, 0, 0]);
        for (slot, (dom, id)) in [(0u8, 3u8), (3, 0), (1, 2)].into_iter().enumerate() {
            let o = 0x706 + slot * 15;
            rom[o] = 1;
            rom[o + 1] = dom;
            rom[o + 2] = id;
            rom[o + 3] = 0x29;
            rom[o + 5] = 0;
            rom[o + 6] = 0;
            rom[o + 7] = 16;
            rom[o + 11..o + 13].copy_from_slice(&405u16.to_le_bytes());
        }
        // VIN v1.0 @ 0x780 (C+0x14): 1 valid ADC entry referenced by FLL logic/SRAM ADC 0.
        rom[0x274..0x278].copy_from_slice(&0x0780u32.to_le_bytes());
        rom[0x780..0x789].copy_from_slice(&[0x10, 9, 3, 1, 0x01, 0, 0, 0, 0]);
        rom[0x789..0x78c].copy_from_slice(&[1, 0, 3]);

        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut fll_group = std::vec![0u8; gp107_clock_fll::GROUP_BYTES];
        let vfe_rom = super::super::gp107_voltage::test_rom::synthetic_vfe_rom(4, &[0, 2]);
        let vfe = ClockVfe::from_rom(&vfe_rom).unwrap();
        gp107_clock_fll::serialize_group(&rom, &domains, &vfe, &mut fll_group).unwrap();

        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        status[0] = 5;
        status[1] = 0xff;
        status[2] = 5;
        status[4..6].copy_from_slice(&(u16::from(LUT_POINTS)).to_le_bytes());
        for i in 0..usize::from(LUT_POINTS) {
            status[8 + i / 8] |= 1 << (i % 8);
            let off = 0x110 + i * 0xa0;
            status[off] = 3;
            let uv = 450_000u32 + (i as u32) * 10_000 + uv_offset;
            let mhz = (278u32 + (i as u32) * 74).min(3822) as u16;
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }

        (rom, fll_group, status)
    }

    #[test]
    fn ladder_applies_factory_delta_and_enforces_voltage_clock_caps() {
        let (rom, fll_group, status) = make_synthetic_ladder_fixture(0);
        let rated = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_164_000,
                xbar_khz: 3_062_000,
                sys_khz: 2_835_000,
            },
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        let mut ladder = Boost3Ladder::empty();
        // Ask with huge vrel_uv (1.2 V) -> must still clamp strictly at MAX_BOOST3_VOLTAGE_UV.
        let n = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                152_000,
                1_200_000,
            )
            .unwrap();
        let rated_idx = ladder.rated_idx();
        assert!(rated_idx > 0);
        assert!(n > rated_idx + 4);
        assert_eq!(ladder.get(rated_idx), Some(rated));
        assert_eq!(ladder.rated_point(), Some(rated));
        let floor = ladder.get(0).unwrap();
        assert!(floor.clocks.gpc_khz >= 1_139_000);
        assert!(floor.clocks.gpc_khz < rated.clocks.gpc_khz);
        assert!(floor.rail.target_uv >= rated.rail.minimum_uv);
        assert!(floor.rail.target_uv <= rated.rail.target_uv);
        let top = ladder.get(n - 1).unwrap();
        assert!(top.rail.target_uv <= MAX_BOOST3_VOLTAGE_UV);
        assert!(top.clocks.gpc_khz <= u32::from(MAX_BOOST3_GPC2_MHZ) * 1000);
        assert!(top.clocks.gpc_khz > 3_822_000);
        assert!(top.clocks.xbar_khz <= 3_695_000);
        assert!(top.clocks.sys_khz <= 3_417_000);
        assert!(floor.clocks.gpc_khz >= 1_594_000);
        let reg = test_regulator();
        for i in 0..n {
            let pt = ladder.get(i).unwrap();
            assert!(
                reg.expected_duty(pt.rail.target_uv).is_ok(),
                "entry {i}: target_uv {} not on board VID grid",
                pt.rail.target_uv
            );
            assert!(
                reg.expected_duty(pt.rail.minimum_uv).is_ok(),
                "entry {i}: minimum_uv {} not on board VID grid",
                pt.rail.minimum_uv
            );
            assert!(
                pt.clocks.xbar_khz <= pt.clocks.gpc_khz,
                "entry {i}: xbar {} > gpc {}",
                pt.clocks.xbar_khz,
                pt.clocks.gpc_khz
            );
            assert!(
                pt.clocks.sys_khz <= pt.clocks.gpc_khz,
                "entry {i}: sys {} > gpc {}",
                pt.clocks.sys_khz,
                pt.clocks.gpc_khz
            );
            if i > 0 {
                let prev = ladder.get(i - 1).unwrap();
                assert!(pt.clocks.gpc_khz > prev.clocks.gpc_khz);
                assert!(pt.clocks.xbar_khz >= prev.clocks.xbar_khz);
                assert!(pt.clocks.sys_khz >= prev.clocks.sys_khz);
                assert!(pt.rail.target_uv >= prev.rail.target_uv);
            }
        }
        assert_eq!(ladder.cap_index_for_voltage(845_000), rated_idx);
        assert_eq!(ladder.cap_index_for_voltage(MAX_BOOST3_VOLTAGE_UV), n - 1);
        assert_eq!(
            ladder.index_at_or_below(rated.clocks.gpc_khz),
            Some(rated_idx)
        );
        assert_eq!(ladder.index_at_or_below(500_000), None);
        assert_eq!(ladder.index_at_or_below(0), None);
        assert_eq!(Boost3Ladder::empty().index_at_or_below(u32::MAX), None);
    }

    #[test]
    fn populate_from_curve_bounded_enforces_board_ceiling_and_fail_closed_validation() {
        let (rom, fll_group, status) = make_synthetic_ladder_fixture(0);
        let rated = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 2_607_000,
                xbar_khz: 2_505_000,
                sys_khz: 2_328_000,
            },
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        let mut ladder = Boost3Ladder::empty();

        // Board-specific Tesla P4 GPC2 ceiling caps the boost ladder cleanly.
        let n = ladder
            .populate_from_curve_bounded(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                152_000,
                MAX_BOOST3_VOLTAGE_UV,
                GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ,
            )
            .unwrap();
        // Must include at least one above-rated boost entry and cap at the highest
        // FLL-quantized frequency (405/16 MHz step) at or below GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ.
        assert!(n > ladder.rated_idx() + 1);
        let top = ladder.get(n - 1).unwrap();
        assert!(top.clocks.gpc_khz > rated.clocks.gpc_khz);
        assert!(top.clocks.gpc_khz <= u32::from(GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ) * 1000);
        // 3062 MHz is exact on the 405/16 MHz FLL grid (121 * 405 / 16 = 3062 MHz).
        assert_eq!(top.clocks.gpc_khz, 3_062_000);

        // Above-rated non-monotonic voltage dip (while staying >= LUT expected_voltage_uv and
        // <= max_uv): bump row 43 (3460 MHz, expected 880 mV) to 920 mV while row 44 (3534 MHz,
        // expected 890 mV) stays at 890 mV -> row 44's ladder entry MUST retain the 920 mV floor.
        let mut dip_status = status.clone();
        let bump_off = 0x110 + 43 * 0xa0;
        dip_status[bump_off + 16..bump_off + 20].copy_from_slice(&920_000u32.to_le_bytes());
        let n2 = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &dip_status,
                &test_regulator(),
                rated,
                152_000,
                1_068_750,
            )
            .unwrap();
        let mut saw_dipped_row = false;
        for i in 1..n2 {
            let cur_pt = ladder.get(i).unwrap();
            assert!(cur_pt.rail.target_uv >= ladder.get(i - 1).unwrap().rail.target_uv);
            if cur_pt.clocks.gpc_khz >= 3_650_000 {
                assert!(cur_pt.rail.target_uv >= 920_000);
                saw_dipped_row = true;
            }
        }
        assert!(saw_dipped_row);

        // Over-limit voltage spike followed by a higher-frequency lower-voltage dip MUST stop
        // pass 2 instead of admitting the dipped higher-frequency row as an undervolt.
        let mut spike_status = status.clone();
        // Index 42 sits at 3386 MHz (+152 = 3538 MHz) / 870 mV; spike index 42 to 1_150_000 uV
        // (> 950 mV cap) while index 44 (3534+152 MHz) stays at 890_000 uV (<= 950 mV cap).
        let spike_off = 0x110 + 42 * 0xa0;
        spike_status[spike_off + 16..spike_off + 20].copy_from_slice(&1_150_000u32.to_le_bytes());
        let n_spike = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &spike_status,
                &test_regulator(),
                rated,
                152_000,
                950_000,
            )
            .unwrap();
        let top_spike = ladder.get(n_spike - 1).unwrap();
        // Row 42 (3386 + 152 = 3538 MHz) quantizes to 3518 MHz (139 * 405 / 16); must stay strictly below it.
        assert!(top_spike.clocks.gpc_khz < 3_518_000);
        assert!(top_spike.rail.target_uv <= 950_000);

        // Pass 1 monotonic envelope violation: a sub-rated point (row 20 = 1758 MHz) requiring
        // more voltage (900 mV) than `rated` (2607 MHz @ 843.75 mV) makes the rated anchor
        // inconsistent with the VF curve; fail closed and leave the ladder empty.
        let mut sub_spike_status = status.clone();
        let sub_spike_off = 0x110 + 20 * 0xa0;
        sub_spike_status[sub_spike_off + 16..sub_spike_off + 20]
            .copy_from_slice(&900_000u32.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &sub_spike_status,
                &test_regulator(),
                rated,
                152_000,
                950_000
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());
        assert_eq!(ladder, Boost3Ladder::empty());

        // Frequency regressions anywhere in the VF curve MUST fail closed and clear any
        // previously populated ladder:
        // (a) Sub-rated regression with both voltages below rated (row 30 2498 MHz @ 750 mV ->
        //     row 31 regressed to 2400 MHz @ 760 mV).
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                152_000,
                950_000,
            )
            .unwrap();
        assert!(!ladder.is_empty());
        let mut sub_reg = status.clone();
        let r31 = 0x110 + 31 * 0xa0;
        sub_reg[r31 + 12..r31 + 14].copy_from_slice(&2400u16.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &sub_reg,
                &test_regulator(),
                rated,
                152_000,
                950_000
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // (b) Above-rated boost frequency regression (row 42 3386 MHz @ 870 mV -> row 43
        //     regressed to 3300 MHz), both within voltage cap (880 mV) and over voltage cap (1150 mV).
        for reg_uv in [880_000u32, 1_150_000u32] {
            let _ = ladder
                .populate_from_curve(
                    &rom,
                    &fll_group,
                    &status,
                    &test_regulator(),
                    rated,
                    0,
                    950_000,
                )
                .unwrap();
            assert!(!ladder.is_empty());
            let mut boost_reg = status.clone();
            let r43 = 0x110 + 43 * 0xa0;
            boost_reg[r43 + 12..r43 + 14].copy_from_slice(&3300u16.to_le_bytes());
            boost_reg[r43 + 16..r43 + 20].copy_from_slice(&reg_uv.to_le_bytes());
            assert_eq!(
                ladder.populate_from_curve(
                    &rom,
                    &fll_group,
                    &boost_reg,
                    &test_regulator(),
                    rated,
                    0,
                    950_000
                ),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert!(ladder.is_empty());
        }

        // (c) Frequency regression AFTER an above-rated voltage excursion (row 44 3534 MHz @
        //     900 mV -> row 45 regressed to 2500 MHz @ 950 mV).
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                152_000,
                950_000,
            )
            .unwrap();
        assert!(!ladder.is_empty());
        let mut late_reg = status.clone();
        let r45 = 0x110 + 45 * 0xa0;
        late_reg[r45 + 12..r45 + 14].copy_from_slice(&2500u16.to_le_bytes());
        late_reg[r45 + 16..r45 + 20].copy_from_slice(&950_000u32.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &late_reg,
                &test_regulator(),
                rated,
                152_000,
                950_000
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // (d) Rows above program.max_mhz (3822 MHz) are skipped (matching `point_at_or_above`
        //     for full voltage-indexed FLL LUTs) rather than aborting the curve.
        let mut over_prog_max = status.clone();
        for idx in 70..usize::from(LUT_POINTS) {
            over_prog_max[0x110 + idx * 0xa0 + 12..0x110 + idx * 0xa0 + 14]
                .copy_from_slice(&3900u16.to_le_bytes());
        }
        let n_skip = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &over_prog_max,
                &test_regulator(),
                rated,
                0,
                1_068_750,
            )
            .unwrap();
        assert!(ladder.get(n_skip - 1).unwrap().clocks.gpc_khz <= 3_822_000);

        // (e) Wrong VF source kind or voltage below LUT expected floor MUST fail closed and clear
        //     any populated ladder.
        for mutate in [
            |st: &mut [u8]| {
                st[0x110 + 10 * 0xa0] = 2; // Frequency kind on FllVoltage program
            },
            |st: &mut [u8]| {
                // Row 40 expected_voltage_uv is 850 mV; drop to 800 mV.
                st[0x110 + 40 * 0xa0 + 16..0x110 + 40 * 0xa0 + 20]
                    .copy_from_slice(&800_000u32.to_le_bytes());
            },
        ] {
            let _ = ladder
                .populate_from_curve(
                    &rom,
                    &fll_group,
                    &status,
                    &test_regulator(),
                    rated,
                    152_000,
                    950_000,
                )
                .unwrap();
            assert!(!ladder.is_empty());
            let mut bad_vf = status.clone();
            mutate(&mut bad_vf);
            assert_eq!(
                ladder.populate_from_curve(
                    &rom,
                    &fll_group,
                    &bad_vf,
                    &test_regulator(),
                    rated,
                    152_000,
                    950_000
                ),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert!(ladder.is_empty());
        }

        // Rated anchor with an off-grid FLL clock (2005 MHz is not on the 405/16 MHz FLL grid:
        // 79 -> 1999 MHz, 80 -> 2025 MHz) fails closed and empties any previously populated ladder.
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                152_000,
                950_000,
            )
            .unwrap();
        assert!(!ladder.is_empty());
        let mut narrow_xbar_rom = rom.clone();
        let xbar_co = 0x30a + (3 + 9 * 6) + 3 + 6; // P0 slot 1, domain 1 (XBAR)
        narrow_xbar_rom[xbar_co..xbar_co + 2].copy_from_slice(&2005u16.to_le_bytes());
        let narrow_lim = 2000u32 | (2010u32 << 14);
        narrow_xbar_rom[xbar_co + 2..xbar_co + 6].copy_from_slice(&narrow_lim.to_le_bytes());
        let mut off_grid_rated = rated;
        off_grid_rated.clocks.xbar_khz = 2_005_000;
        assert_eq!(
            ladder.populate_from_curve(
                &narrow_xbar_rom,
                &fll_group,
                &status,
                &test_regulator(),
                off_grid_rated,
                152_000,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // When the covering VBIOS clock program's slave ratio > 100% (xbar > gpc, rejected by
        // `build_ladder_point`), the program cannot produce `rated` and must fail closed.
        let mut high_ratio_rom = rom.clone();
        high_ratio_rom[0x688 + 14] = 105; // XBAR ratio = 105% of GPC -> exceeds GPC on all steps
        assert_eq!(
            ladder.populate_from_curve(
                &high_ratio_rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                152_000,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Sub-rated base VF row sitting just below `rated` clock at `rated` voltage (row 38 =
        // 3090 MHz @ 843.75 mV vs rated 3164 MHz @ 843.75 mV) MUST NOT be promoted into Pass 2
        // by `factory_delta_khz = +152_000` (which would otherwise publish 3242 MHz @ 843.75 mV).
        let rated_3164 = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_164_000,
                xbar_khz: 3_062_000,
                sys_khz: 2_835_000,
            },
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        let mut sub_promo_status = status.clone();
        let r38 = 0x110 + 38 * 0xa0;
        sub_promo_status[r38 + 16..r38 + 20]
            .copy_from_slice(&rated_3164.rail.target_uv.to_le_bytes());
        let n_promo = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &sub_promo_status,
                &test_regulator(),
                rated_3164,
                152_000,
                950_000,
            )
            .unwrap();
        assert!(n_promo > ladder.rated_idx() + 1);
        let first_boost = ladder.get(ladder.rated_idx() + 1).unwrap();
        assert!(
            first_boost.rail.target_uv > rated_3164.rail.target_uv,
            "first boost entry must come from base VF row > rated, not sub-rated row 38 at rated voltage"
        );

        // Positive VF coverage of `rated_peak`: lowering row 39 from 3164 MHz to 3100 MHz
        // (keeping 840 mV) while row 40 stays 3238 MHz @ 850 mV leaves no VF row reaching
        // 3164 MHz within 843.75 mV -> MUST fail closed and clear any populated ladder.
        let mut uncovered_status = status.clone();
        let r39 = 0x110 + 39 * 0xa0;
        uncovered_status[r39 + 12..r39 + 14].copy_from_slice(&3100u16.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &uncovered_status,
                &test_regulator(),
                rated_3164,
                152_000,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Distinct raw frequencies collapsing onto the same rated FLL step: row 39 = 3164 MHz @
        // 840 mV covers `rated_3164`, and row 40 = 3170 MHz @ 850 mV has raw frequency > 3164 MHz
        // (even though `round_down(3170) == 3164`). Must NOT false-reject this valid VF curve.
        let mut collapse_status = status.clone();
        let r40 = 0x110 + 40 * 0xa0;
        collapse_status[r40 + 12..r40 + 14].copy_from_slice(&3170u16.to_le_bytes());
        let n_collapse = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &collapse_status,
                &test_regulator(),
                rated_3164,
                152_000,
                950_000,
            )
            .unwrap();
        assert!(n_collapse > ladder.rated_idx());
        assert_eq!(ladder.rated_point(), Some(rated_3164));

        // Off-grid `rated_peak` target or minimum voltage fails closed and clears the ladder.
        let mut off_grid_target = rated_3164;
        off_grid_target.rail.target_uv = 844_000;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                off_grid_target,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        let mut off_grid_min = rated_3164;
        off_grid_min.rail.minimum_uv = 781_251;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                off_grid_min,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Mismatched but individually valid on-grid rated slave clocks MUST fail closed on BOTH
        // sides of the anchor so stepping down never raises XBAR/SYS and boost steps never regress
        // slave clocks below rated:
        // (a) Rated 3164 MHz GPC with low on-grid XBAR 2505 MHz (< preceding sub-rated row's XBAR).
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        let mut low_xbar_rated = rated_3164;
        low_xbar_rated.clocks.xbar_khz = 2_505_000;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                low_xbar_rated,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // (b) Rated 3164 MHz GPC with on-grid XBAR 3164 MHz (<= GPC so upfront domain check
        // passes, but > the first generated boost step's XBAR ~3113 MHz so Pass 2 catches the
        // slave-clock regression).
        let ok_count = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        let first_boost = ladder.get(ladder.rated_idx() + 1).unwrap();
        assert!(ok_count > ladder.rated_idx() + 1);
        let mut high_xbar_rated = rated_3164;
        high_xbar_rated.clocks.xbar_khz = rated_3164.clocks.gpc_khz; // 3164 MHz: <= GPC, on-grid
        assert!(high_xbar_rated.clocks.xbar_khz <= high_xbar_rated.clocks.gpc_khz);
        assert!(first_boost.clocks.xbar_khz < high_xbar_rated.clocks.xbar_khz);
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                high_xbar_rated,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Inflated rated slave clock (`xbar_khz == gpc_khz` > VBIOS 97% ratio `3_062_000`) MUST
        // be rejected by the covering-row ratio check even when `vrel_uv == rated.rail.target_uv`
        // prevents Pass 2 from emitting any boost rungs.
        let mut inflated_xbar_no_boost = rated_3164;
        inflated_xbar_no_boost.clocks.xbar_khz = rated_3164.clocks.gpc_khz;
        assert!(!slaves_exceed_gpc(inflated_xbar_no_boost.clocks));
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                inflated_xbar_no_boost,
                0,
                rated_3164.rail.target_uv,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Equal-frequency voltage-indexed FLL plateau at the rated frequency: row 39 covers
        // 3164 MHz at 840 mV (quantized 843.75 mV) while row 40 stays at 3164 MHz / 850 mV.
        // Pass 1 must preserve the valid plateau coverage rather than rejecting on row 40.
        let mut plateau_status = status.clone();
        let row40_off = 0x110 + 40 * 0xa0;
        plateau_status[row40_off + 12..row40_off + 14].copy_from_slice(&3164u16.to_le_bytes());
        plateau_status[row40_off + 16..row40_off + 20].copy_from_slice(&850_000u32.to_le_bytes());
        let plateau_count = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &plateau_status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        assert!(plateau_count > 1);
        assert_eq!(ladder.rated_point(), Some(rated_3164));

        // Conversely, if row 39 itself also requires 850 mV (> rated 843.75 mV), no row covers
        // rated_3164 at or below rated voltage and populate_from_curve must still fail closed.
        let row39_off = 0x110 + 39 * 0xa0;
        plateau_status[row39_off + 16..row39_off + 20].copy_from_slice(&850_000u32.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &plateau_status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // (c) Rated 3164 MHz GPC with on-grid XBAR 3670 MHz (> GPC) and `vrel_uv == rated`
        // (no Pass 2 boost points emitted) MUST still fail closed and clear the ladder.
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated_3164,
                0,
                rated_3164.rail.target_uv,
            )
            .unwrap();
        let mut over_gpc_xbar = rated_3164;
        over_gpc_xbar.clocks.xbar_khz = 3_670_000;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                over_gpc_xbar,
                0,
                rated_3164.rail.target_uv,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Sub-rated points that pass raw `floor_gpc_mhz` (P0 nominal 1140 MHz) but round down
        // below it on the FLL grid (45 * 405 / 16 = 1139 MHz < 1140 MHz) must be excluded
        // strictly by the rounded-floor check, while neighboring row 12 (1166 -> 1164 MHz >= 1140)
        // is admitted when slave P0 minima permit it.
        let mut floor_rom = rom.clone();
        let gpc_co = 0x30a + (3 + 9 * 6) + 3; // P0 slot=1, dom=0 (GPC)
        let xbar_co = 0x30a + (3 + 9 * 6) + 3 + 6; // P0 slot=1, dom=1 (XBAR)
        let sys_co = 0x30a + (3 + 9 * 6) + 3 + 3 * 6; // P0 slot=1, dom=3 (SYS)
        floor_rom[gpc_co..gpc_co + 2].copy_from_slice(&1140u16.to_le_bytes());
        floor_rom[xbar_co..xbar_co + 2].copy_from_slice(&800u16.to_le_bytes());
        floor_rom[xbar_co + 2..xbar_co + 6]
            .copy_from_slice(&(800u32 | (3695u32 << 14)).to_le_bytes());
        floor_rom[sys_co..sys_co + 2].copy_from_slice(&800u16.to_le_bytes());
        floor_rom[sys_co + 2..sys_co + 6]
            .copy_from_slice(&(800u32 | (3417u32 << 14)).to_le_bytes());
        let mut floor_status = status.clone();
        // Row 11 sits between row 10 (1018 MHz) and row 12 (1166 MHz), keeping monotonicity intact.
        let off11 = 0x110usize + 11 * 0xa0;
        floor_status[off11 + 12..off11 + 14].copy_from_slice(&1140u16.to_le_bytes());
        floor_status[off11 + 16..off11 + 20].copy_from_slice(&781_250u32.to_le_bytes());
        let n3 = ladder
            .populate_from_curve(
                &floor_rom,
                &fll_group,
                &floor_status,
                &test_regulator(),
                rated,
                152_000,
                1_068_750,
            )
            .unwrap();
        assert!(n3 > 0);
        // Row 11 (1140 -> 1139 MHz) was excluded strictly by the rounded floor, and neighboring
        // row 12 (1166 -> 1164 MHz) was admitted as the lowest rung.
        assert_eq!(ladder.get(0).unwrap().clocks.gpc_khz, 1_164_000);
        for i in 0..n3 {
            assert!(ladder.get(i).unwrap().clocks.gpc_khz >= 1_140_000);
        }

        // Dense sub-rated curve (50 distinct sub-rated FLL rungs > MAX_LADDER_POINTS / 2 = 40):
        // Pass 1 must retain the HIGHEST 40 sub-rated rungs immediately below rated (evicting the
        // lowest 10 steps) so power/thermal step-downs from rated never skip the upper sub-rated rungs.
        let mut dense_status = status.clone();
        let mut rated_dense = rated_3164;
        rated_dense.rail.target_uv = 950_000; // row 50 (450_000 + 50 * 10_000 = 950_000, on-grid)
        for i in 0usize..50 {
            let mhz = (74 + i as u32) * 405 / 16; // 1873..3113 MHz, 50 distinct FLL steps >= 1140 floor
            let off = 0x110 + i * 0xa0;
            dense_status[off + 12..off + 14].copy_from_slice(&(mhz as u16).to_le_bytes());
        }
        let off50 = 0x110 + 50 * 0xa0;
        dense_status[off50 + 12..off50 + 14].copy_from_slice(&3164u16.to_le_bytes());
        for i in 51usize..usize::from(LUT_POINTS) {
            let mhz = ((126 + (i - 51) as u32) * 405 / 16).min(3900);
            let off = 0x110 + i * 0xa0;
            dense_status[off + 12..off + 14].copy_from_slice(&(mhz as u16).to_le_bytes());
        }
        let n_dense = ladder
            .populate_from_curve(
                &floor_rom,
                &fll_group,
                &dense_status,
                &test_regulator(),
                rated_dense,
                0,
                1_050_000,
            )
            .unwrap();
        assert_eq!(ladder.rated_idx(), MAX_LADDER_POINTS / 2);
        assert!(n_dense > ladder.rated_idx());
        let top_sub = ladder.get(ladder.rated_idx() - 1).unwrap();
        assert_eq!(top_sub.clocks.gpc_khz, 3_113_000);
        assert_eq!(
            ladder.get(ladder.index_at_or_below(3_113_000).unwrap()),
            Some(top_sub)
        );
        // The lowest 10 of the 50 sub-rated rows (steps 74..=83) were evicted; rung 0 starts at
        // step 84 (84 * 405 / 16 = 2126 MHz).
        assert_eq!(ladder.get(0).unwrap().clocks.gpc_khz, 2_126_000);

        // Multi-program GPC fixture: 2 GPC programs (program 0: 0..=2400 MHz with 95%/88% ratios,
        // program 1: 2400..=3822 MHz with 97%/90% ratios) verifying program-boundary traversal,
        // per-program slave ratios, and fail-closed rejection on a malformed row in program 1.
        let mut mp_rom = floor_rom.clone();
        // ClockDomains: GPC domain 0 owns programs 0..=1; MCLK domain 2 -> prog 2; VIDEO -> prog 3.
        mp_rom[0x607 + 1] = 0;
        mp_rom[0x607 + 2] = 1;
        mp_rom[0x607 + 2 * 9 + 1] = 2;
        mp_rom[0x607 + 2 * 9 + 2] = 2;
        mp_rom[0x607 + 7 * 9 + 1] = 3;
        mp_rom[0x607 + 7 * 9 + 2] = 3;
        // ClockPrograms @ 0x680: 4 programs (each 27 bytes, 4 * 27 = 108B; fits before FLL @ 0x700).
        mp_rom[0x680..0x688].copy_from_slice(&[0x10, 8, 13, 4, 3, 4, 2, 1]);
        // Program 0: FLL (source=2<<4), max_mhz=2400, ratios XBAR=95%, SYS=88%
        let mp0 = 0x688usize;
        mp_rom[mp0..mp0 + 27].fill(0);
        mp_rom[mp0] = 2 << 4;
        mp_rom[mp0 + 1..mp0 + 3].copy_from_slice(&2400u16.to_le_bytes());
        mp_rom[mp0 + 13..mp0 + 16].copy_from_slice(&[1, 95, 0]);
        mp_rom[mp0 + 16..mp0 + 19].copy_from_slice(&[3, 88, 0]);
        // Program 1: FLL (source=2<<4), max_mhz=3822, ratios XBAR=97%, SYS=90%
        let mp1 = mp0 + 27;
        mp_rom[mp1..mp1 + 27].fill(0);
        mp_rom[mp1] = 2 << 4;
        mp_rom[mp1 + 1..mp1 + 3].copy_from_slice(&3822u16.to_le_bytes());
        mp_rom[mp1 + 13..mp1 + 16].copy_from_slice(&[1, 97, 0]);
        mp_rom[mp1 + 16..mp1 + 19].copy_from_slice(&[3, 90, 0]);
        // Programs 2 & 3: MCLK / VIDEO fixed PLL
        for (slot, mhz) in [(2usize, 3615u16), (3usize, 1600u16)] {
            let o = mp0 + slot * 27;
            mp_rom[o..o + 27].fill(0);
            mp_rom[o + 1..o + 3].copy_from_slice(&mhz.to_le_bytes());
        }
        let mp_domains = ClockDomains::from_rom(&mp_rom).unwrap();
        let mp_progs = ClockPrograms::from_rom(&mp_rom).unwrap();
        let mut mp_pts = std::vec![0u8; crate::gpu::gp107_clock_points::GROUP_BYTES];
        crate::gpu::gp107_clock_points::serialize_group(&mp_progs, &mp_domains, &mut mp_pts)
            .unwrap();
        let mut mp_status = std::vec![0u8; crate::gpu::gp107_clock_points::STATUS_BYTES];
        crate::gpu::gp107_clock_points::serialize_status(&mp_pts, &mut mp_status).unwrap();
        // Program 0 owns VF indices 0..80, Program 1 owns VF indices 80..160.
        for prog_base in [0usize, usize::from(LUT_POINTS)] {
            for i in 0..usize::from(LUT_POINTS) {
                let idx = prog_base + i;
                let off = 0x110 + idx * 0xa0;
                mp_status[off] = 3;
                let mhz = (278 + (i as u32) * 74).min(3900) as u16;
                let uv = 450_000 + (i as u32) * 10_000;
                mp_status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
                mp_status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
            }
        }
        let n_mp = ladder
            .populate_from_curve(
                &mp_rom,
                &fll_group,
                &mp_status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        assert!(n_mp > ladder.rated_idx() + 1);
        assert_eq!(ladder.rated_point(), Some(rated_3164));
        // Boundary-crossing quantization check: insert a raw 2401 MHz row in program 1
        // (2400..=3822, ratios 97%/90%) that rounds down on the 405/16 FLL grid to 2379 MHz
        // (94 * 405 / 16 = 2379 <= 2400, inside program 0 with ratios 95%/88%). Ensure the
        // emitted 2379 MHz rung carries program 0's exact 95%/88% slave clocks.
        let mut mp_cross = mp_status.clone();
        // In program 1 (indices 80..160), row i=28 is 2350 MHz (<= 2400, skipped in prog 1),
        // row i=29 is 2424 MHz; move row i=29 to 2401 MHz (between 2350 and row 30 = 2498 MHz).
        let p1_r29 = 0x110 + (usize::from(LUT_POINTS) + 29) * 0xa0;
        mp_cross[p1_r29 + 12..p1_r29 + 14].copy_from_slice(&2401u16.to_le_bytes());
        // Move program 0 row 28 (originally 2350 MHz) to 2410 MHz (> prog 0 max 2400, so skipped
        // in program 0 while keeping rows 29..80 monotonically >= 2424 MHz above prog 0's ceiling)
        // so the ONLY VF row producing 2379 MHz comes from program 1's 2401 MHz row!
        let p0_r28 = 0x110 + 28 * 0xa0;
        mp_cross[p0_r28 + 12..p0_r28 + 14].copy_from_slice(&2410u16.to_le_bytes());
        let n_cross = ladder
            .populate_from_curve(
                &mp_rom,
                &fll_group,
                &mp_cross,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        let idx_2379 = ladder.index_at_or_below(2_379_000).unwrap();
        let rung_2379 = ladder.get(idx_2379).unwrap();
        assert_eq!(rung_2379.clocks.gpc_khz, 2_379_000);
        let p0_active = ClockPstates::from_rom(&mp_rom)
            .unwrap()
            .state_by_id(0)
            .unwrap();
        let exp_p0_xbar = slave_frequency(
            &fll_group,
            XBAR2CLK,
            2379,
            95,
            p0_active.clocks[usize::from(XBAR_DOMAIN)],
        )
        .unwrap();
        let exp_p0_sys = slave_frequency(
            &fll_group,
            SYS2CLK,
            2379,
            88,
            p0_active.clocks[usize::from(SYS_DOMAIN)],
        )
        .unwrap();
        let p1_xbar = slave_frequency(
            &fll_group,
            XBAR2CLK,
            2379,
            97,
            p0_active.clocks[usize::from(XBAR_DOMAIN)],
        )
        .unwrap();
        assert_ne!(exp_p0_xbar, p1_xbar);
        assert_eq!(rung_2379.clocks.xbar_khz, exp_p0_xbar);
        assert_eq!(rung_2379.clocks.sys_khz, exp_p0_sys);
        assert!(n_cross > ladder.rated_idx() + 1);
        // Even if the upper GPC program carries VFE index 0xff (no VF rows of its own), its
        // interval and slave ratios (97/90) must still govern frequencies in (2400, 3822], and
        // above-top fallback must apply only beyond 3822 MHz.
        let mut rom_vfe_ff = mp_rom.clone();
        rom_vfe_ff[mp1 + 25] = 0xff;
        let domains_ff = ClockDomains::from_rom(&rom_vfe_ff).unwrap();
        let programs_ff = ClockPrograms::from_rom(&rom_vfe_ff).unwrap();
        assert_eq!(
            slave_ratios_for_gpc_mhz(&domains_ff, &programs_ff, 2505, true),
            Ok((97, 90))
        );
        assert_eq!(
            slave_ratios_for_gpc_mhz(&domains_ff, &programs_ff, 2505, false),
            Ok((97, 90))
        );
        assert_eq!(
            slave_ratios_for_gpc_mhz(&domains_ff, &programs_ff, 3974, false),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            slave_ratios_for_gpc_mhz(&domains_ff, &programs_ff, 3974, true),
            Ok((97, 90))
        );
        // Malformed non-monotonic row in program 1 (index 80+10 < 80+9) fails closed.
        let mut mp_bad = mp_status.clone();
        let bad_off = 0x110 + (usize::from(LUT_POINTS) + 10) * 0xa0;
        mp_bad[bad_off + 12..bad_off + 14].copy_from_slice(&500u16.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &mp_rom,
                &fll_group,
                &mp_bad,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Rated anchor above requested board ceiling fails closed and empties ladder.
        let above_ceiling = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_164_000,
                xbar_khz: 3_062_000,
                sys_khz: 2_835_000,
            },
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        assert_eq!(
            ladder.populate_from_curve_bounded(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                above_ceiling,
                0,
                MAX_BOOST3_VOLTAGE_UV,
                2_600,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Explicit ceiling above MAX_BOOST3_GPC2_MHZ fails closed and empties ladder.
        assert_eq!(
            ladder.populate_from_curve_bounded(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                0,
                MAX_BOOST3_VOLTAGE_UV,
                u16::MAX,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Rated anchor with out-of-range XBAR or SYS slave clocks fails closed and empties ladder.
        let mut bad_xbar = rated;
        bad_xbar.clocks.xbar_khz = u32::MAX;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                bad_xbar,
                0,
                1_068_750
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());
        let mut bad_sys = rated;
        bad_sys.clocks.sys_khz = 3_500_000; // > P0 SYS max 3417 MHz
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                bad_sys,
                0,
                1_068_750
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Rated anchor with GPC below P0 min (278 MHz) or above effective P0 max (3822 + 0 MHz)
        // fails closed and empties any previously populated ladder.
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                0,
                1_068_750,
            )
            .unwrap();
        let mut low_gpc = rated;
        low_gpc.clocks.gpc_khz = 1;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                low_gpc,
                0,
                1_068_750
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                0,
                1_068_750,
            )
            .unwrap();
        let mut high_gpc = rated;
        high_gpc.clocks.gpc_khz = 3_900_000; // > 3822 MHz when factory_delta_khz == 0
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                high_gpc,
                0,
                1_068_750
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Rated anchor above MAX_BOOST3_VOLTAGE_UV fails closed and empties ladder.
        let mut over_volt_rated = rated;
        over_volt_rated.rail.target_uv = MAX_BOOST3_VOLTAGE_UV + 6_250;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                over_volt_rated,
                0,
                1_200_000
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());

        // Malformed FLL group missing XBAR2CLK fails closed even when vrel_uv == rated voltage
        // (no boost points attempted), emptying any previously populated ladder.
        let _ = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated,
                0,
                rated.rail.target_uv,
            )
            .unwrap();
        assert!(!ladder.is_empty());
        let mut no_xbar_fll = fll_group.clone();
        // Zero out XBAR2CLK controller slot (index 2 in make_synthetic_ladder_fixture: mask bit 2).
        no_xbar_fll[0x08] &= !(1 << 2);
        no_xbar_fll[0x1c] &= !(1 << 2);
        assert!(ladder
            .populate_from_curve(
                &rom,
                &no_xbar_fll,
                &status,
                &test_regulator(),
                rated,
                0,
                rated.rail.target_uv
            )
            .is_err());
        assert!(ladder.is_empty());

        // Invalid `rated_peak` rail ordering fails closed and empties ladder.
        let mut bad_rated = rated;
        bad_rated.rail.target_uv = bad_rated.rail.minimum_uv - 1;
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                bad_rated,
                0,
                1_068_750
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(ladder.is_empty());
        assert_eq!(ladder.rated_point(), None);

        // Frequency inversion AFTER `vrel_uv` cap in Pass 2 (row 50 quantizes at 950 mV > vrel
        // 900 mV, row 51 drops frequency below row 50) MUST still be caught and fail closed.
        let mut post_cap_inv = status.clone();
        let off51 = 0x110 + 51 * 0xa0;
        post_cap_inv[off51 + 12..off51 + 14].copy_from_slice(&3000u16.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &post_cap_inv,
                &test_regulator(),
                rated_3164,
                0,
                900_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(ladder, Boost3Ladder::empty());

        // Two-program saturated lower program: program 0 clamps to 2400 MHz from row 30 onward
        // with trailing rows rising past `rated_3164.rail.target_uv` (843.75 mV). Because those
        // are equal-frequency plateau rows within program 0, only the lowest-voltage 2400 MHz row
        // contributes to the running voltage envelope and program 1 still covers rated & boost!
        let mut mp_sat = mp_status.clone();
        for i in 29..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            mp_sat[off + 12..off + 14].copy_from_slice(&2400u16.to_le_bytes());
        }
        let n_sat = ladder
            .populate_from_curve(
                &mp_rom,
                &fll_group,
                &mp_sat,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        assert!(n_sat > ladder.rated_idx() + 1);
        assert_eq!(ladder.rated_point(), Some(rated_3164));

        // Same-FLL-step voltage collapse (Grok regression):
        // - Pass 1 (sub-rated): rows 29 and 30 (between row 28 = 2350 MHz and row 31 = 2572 MHz)
        //   have distinct raw frequencies 2435 MHz and 2450 MHz that both round down on the
        //   405/16 FLL grid to 2430 MHz (96 * 405 / 16 = 2430; next step 97 = 2455 MHz), with
        //   row 29 @ 790 mV -> 793.75 mV and row 30 @ 820 mV -> 825.0 mV (both <= rated
        //   843.75 mV). Stored 2430 MHz rung MUST carry 825 mV!
        // - Pass 2 (boost): rows 40 and 41 (between row 39 = 3164 MHz rated and row 42 = 3386 MHz)
        //   have distinct raw frequencies 3218 MHz and 3235 MHz that both round down to 3214 MHz
        //   (127 * 405 / 16 = 3214; next step 128 = 3240 MHz), with row 40 @ 870 mV -> 875.0 mV
        //   and row 41 @ 890 mV -> 893.75 mV (both <= 950 mV). Stored 3214 MHz boost rung MUST
        //   carry 893.75 mV!
        let mut col_status = status.clone();
        let off29 = 0x110 + 29 * 0xa0;
        let off30 = 0x110 + 30 * 0xa0;
        col_status[off29 + 12..off29 + 14].copy_from_slice(&2435u16.to_le_bytes());
        col_status[off29 + 16..off29 + 20].copy_from_slice(&790_000u32.to_le_bytes());
        col_status[off30 + 12..off30 + 14].copy_from_slice(&2450u16.to_le_bytes());
        col_status[off30 + 16..off30 + 20].copy_from_slice(&820_000u32.to_le_bytes());
        let off40 = 0x110 + 40 * 0xa0;
        let off41 = 0x110 + 41 * 0xa0;
        col_status[off40 + 12..off40 + 14].copy_from_slice(&3218u16.to_le_bytes());
        col_status[off40 + 16..off40 + 20].copy_from_slice(&870_000u32.to_le_bytes());
        col_status[off41 + 12..off41 + 14].copy_from_slice(&3235u16.to_le_bytes());
        col_status[off41 + 16..off41 + 20].copy_from_slice(&890_000u32.to_le_bytes());
        ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &col_status,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        let idx_2430 = ladder.index_at_or_below(2_430_000).unwrap();
        let rung_2430 = ladder.get(idx_2430).unwrap();
        assert_eq!(rung_2430.clocks.gpc_khz, 2_430_000);
        assert_eq!(rung_2430.rail.target_uv, 825_000);
        let idx_3214 = ladder.index_at_or_below(3_214_000).unwrap();
        let rung_3214 = ladder.get(idx_3214).unwrap();
        assert_eq!(rung_3214.clocks.gpc_khz, 3_214_000);
        assert_eq!(rung_3214.rail.target_uv, 893_750);

        // Over-cap unclipped collapse (Astra regression): with `vrel_uv = 880_000` between row 40
        // (3218 MHz -> 3214 MHz @ 875 mV) and row 41 (3235 MHz -> 3214 MHz @ 893.75 mV > 880 mV),
        // the 3214 MHz rung MUST be popped rather than left selectable at 875 mV.
        ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &col_status,
                &test_regulator(),
                rated_3164,
                0,
                880_000,
            )
            .unwrap();
        assert_eq!(ladder.get(ladder.len() - 1), Some(rated_3164));
        // Unclipped higher-voltage row collapsing onto `rated_peak`'s FLL step (Grok regression):
        // row 39 covers `rated_3164` (3164 MHz @ 840 mV -> 843.75 mV); row 40 reports 3170 MHz
        // (rounds down to 3164 MHz) at 890 mV -> 893.75 mV > 843.75 mV. MUST fail closed with
        // `INVALID_ARGUMENT` both when 893.75 mV <= vrel (950 mV) and when > vrel (880 mV).
        let mut rated_col_status = status.clone();
        rated_col_status[off40 + 12..off40 + 14].copy_from_slice(&3170u16.to_le_bytes());
        rated_col_status[off40 + 16..off40 + 20].copy_from_slice(&890_000u32.to_le_bytes());
        for vrel in [950_000u32, 880_000u32] {
            assert_eq!(
                ladder.populate_from_curve(
                    &rom,
                    &fll_group,
                    &rated_col_status,
                    &test_regulator(),
                    rated_3164,
                    0,
                    vrel,
                ),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(ladder, Boost3Ladder::empty());
        }
        // Rated plateau (row 40: 3164 MHz @ 850 mV > vrel 845 mV sets `stop_admitting`)
        // followed by row 41: 3170 MHz (rounds down to 3164 MHz) @ 890 mV MUST STILL fail closed
        // with `INVALID_ARGUMENT` (Astra regression).
        let mut plat_col_status = status.clone();
        plat_col_status[off40 + 12..off40 + 14].copy_from_slice(&3164u16.to_le_bytes());
        plat_col_status[off40 + 16..off40 + 20].copy_from_slice(&850_000u32.to_le_bytes());
        plat_col_status[off41 + 12..off41 + 14].copy_from_slice(&3170u16.to_le_bytes());
        plat_col_status[off41 + 16..off41 + 20].copy_from_slice(&890_000u32.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &plat_col_status,
                &test_regulator(),
                rated_3164,
                0,
                845_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(ladder, Boost3Ladder::empty());
        // Rated anchor at 862.5 mV with `vrel_uv = 843.75 mV`: row 40 (3170 MHz -> 3164 MHz @
        // 850 mV > vrel, but <= rated 862.5 mV) MUST stop boost admission while retaining the
        // valid rated anchor and sub-rated steps (CodeRabbit regression).
        let mut rated_862 = rated_3164;
        rated_862.rail.target_uv = 862_500;
        let mut covered_col_status = status.clone();
        covered_col_status[off40 + 12..off40 + 14].copy_from_slice(&3170u16.to_le_bytes());
        covered_col_status[off40 + 16..off40 + 20].copy_from_slice(&850_000u32.to_le_bytes());
        let n_cov = ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &covered_col_status,
                &test_regulator(),
                rated_862,
                0,
                843_750,
            )
            .unwrap();
        assert_eq!(n_cov, ladder.rated_idx() + 1);
        assert_eq!(ladder.rated_point(), Some(rated_862));

        // Interior equal-frequency rows (< program.max_mhz) MUST NOT collapse to their minimum
        // voltage (Grok regression):
        // 1) Rows 29 and 30 both at exact 2430 MHz (790 mV then 820 mV) MUST store 825 mV (never 793.75 mV).
        let mut same_freq_asc = status.clone();
        same_freq_asc[off29 + 12..off29 + 14].copy_from_slice(&2430u16.to_le_bytes());
        same_freq_asc[off29 + 16..off29 + 20].copy_from_slice(&790_000u32.to_le_bytes());
        same_freq_asc[off30 + 12..off30 + 14].copy_from_slice(&2430u16.to_le_bytes());
        same_freq_asc[off30 + 16..off30 + 20].copy_from_slice(&820_000u32.to_le_bytes());
        ladder
            .populate_from_curve(
                &rom,
                &fll_group,
                &same_freq_asc,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            )
            .unwrap();
        let idx_sf = ladder.index_at_or_below(2_430_000).unwrap();
        assert_eq!(ladder.get(idx_sf).unwrap().rail.target_uv, 825_000);
        // 2) Rows 38 and 39 both at interior 3164 MHz (< program.max_mhz 3822) with 900 mV then
        //    840 mV MUST fail closed (`INVALID_ARGUMENT`) rather than accepting 843.75 mV while
        //    a 900 mV row exists at the rated frequency.
        let mut desc_plateau = status.clone();
        let off38 = 0x110 + 38 * 0xa0;
        let off39 = 0x110 + 39 * 0xa0;
        desc_plateau[off38 + 12..off38 + 14].copy_from_slice(&3164u16.to_le_bytes());
        desc_plateau[off38 + 16..off38 + 20].copy_from_slice(&900_000u32.to_le_bytes());
        desc_plateau[off39 + 12..off39 + 14].copy_from_slice(&3164u16.to_le_bytes());
        desc_plateau[off39 + 16..off39 + 20].copy_from_slice(&840_000u32.to_le_bytes());
        assert_eq!(
            ladder.populate_from_curve(
                &rom,
                &fll_group,
                &desc_plateau,
                &test_regulator(),
                rated_3164,
                0,
                950_000,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Board-ceiling clipped rows must NOT inflate the ceiling rung's voltage (CodeRabbit
        // regression): on Tesla P4 ceiling (3062 MHz) with +152 MHz delta and vrel = 950 mV,
        // faster rows clipped to 3062 MHz must leave the ceiling rung at its lowest sufficient
        // voltage (<= 850 mV) so `cap_index_for_voltage(850_000)` still reaches the ceiling rung.
        let rated_p4 = {
            let domains_p = ClockDomains::from_rom(&rom).unwrap();
            let progs_p = ClockPrograms::from_rom(&rom).unwrap();
            let pstates_p = ClockPstates::from_rom(&rom).unwrap();
            let active_p = pstates_p.state_by_id(0).unwrap();
            build_ladder_point(
                &domains_p,
                &progs_p,
                &fll_group,
                2607,
                active_p.clocks[usize::from(XBAR_DOMAIN)],
                active_p.clocks[usize::from(SYS_DOMAIN)],
                843_750,
                781_250,
                false,
            )
            .unwrap()
        };
        ladder
            .populate_from_curve_bounded(
                &rom,
                &fll_group,
                &status,
                &test_regulator(),
                rated_p4,
                152_000,
                950_000,
                3_062,
            )
            .unwrap();
        let top_p4 = ladder.get(ladder.len() - 1).unwrap();
        assert!(top_p4.clocks.gpc_khz <= 3_062_000);
        assert!(top_p4.clocks.gpc_khz > rated_p4.clocks.gpc_khz);
        assert!(top_p4.rail.target_uv <= 850_000);
        assert_eq!(ladder.cap_index_for_voltage(850_000), ladder.len() - 1);
        // Capacity-boundary final-rung voltage collapse (Astra regression):
        // Fill all `MAX_LADDER_POINTS` (80) slots via a two-program curve (40 sub-rated rungs in
        // program 0 + 1 rated anchor + 39 distinct boost rungs in program 1), then follow slot 79
        // with a higher raw frequency that rounds down to slot 79's exact FLL step at a higher,
        // still-permitted voltage. Slot 79 MUST absorb the higher voltage rather than keeping the
        // earlier lower VID!
        let mut cap_rom = mp_rom.clone();
        let active_mp = ClockPstates::from_rom(&cap_rom)
            .unwrap()
            .state_by_id(0)
            .unwrap();
        let gpc_bounds_c = active_mp.clocks[usize::from(GPC_DOMAIN)];
        let floor_c = gpc_bounds_c
            .nominal_mhz
            .max(gpc_bounds_c.min_mhz)
            .max(MIN_SUBRATED_GPC2_MHZ);
        let base_step = (u32::from(floor_c) * 16).div_ceil(405).max(41);
        let p0_last_mhz = (((base_step + 39) * 405) / 16 + 2) as u16;
        let rated_step = base_step + 40;
        let rated_cap_mhz = (rated_step * 405) / 16;
        let last_step = rated_step + 39;
        let last_mhz = (last_step * 405) / 16;
        // Adjust program 0 max_mhz to `p0_last_mhz` (< `rated_cap_mhz`) and program 1 max_mhz to 3950.
        cap_rom[mp0 + 1..mp0 + 3].copy_from_slice(&p0_last_mhz.to_le_bytes());
        cap_rom[mp1 + 1..mp1 + 3].copy_from_slice(&3950u16.to_le_bytes());
        let mut cap_status = mp_status.clone();
        // Program 0 (indices 0..80): rows 0..40 emit 40 distinct sub-rated FLL steps at exact
        // `expected_uv = 450_000 + i * 10_000` (max 840 mV <= rated 862.5 mV); rows 40..80 clamp
        // at `p0_last_mhz` plateau with `expected_uv` so VF validation passes and plateau dedup
        // keeps the lowest voltage for `p0_last_mhz`.
        for i in 0..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            let mhz = if i < 40 {
                let step = base_step + (i as u32);
                (((step * 405) / 16) + 2) as u16
            } else {
                p0_last_mhz
            };
            let uv = 450_000 + (i as u32) * 10_000;
            cap_status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            cap_status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }
        let rated_cap = {
            let domains_c = ClockDomains::from_rom(&cap_rom).unwrap();
            let progs_c = ClockPrograms::from_rom(&cap_rom).unwrap();
            build_ladder_point(
                &domains_c,
                &progs_c,
                &fll_group,
                rated_cap_mhz,
                active_mp.clocks[usize::from(XBAR_DOMAIN)],
                active_mp.clocks[usize::from(SYS_DOMAIN)],
                862_500,
                781_250,
                false,
            )
            .unwrap()
        };
        // Program 1 (indices 80..160):
        // - i=0: `rated_cap_mhz` @ 862.5 mV (covers `rated_cap`)
        // - i=1..=38: 38 distinct boost FLL steps (slots 41..=78)
        // - i=39 (slot 79, `len == MAX_LADDER_POINTS`): raw `last_mhz + 2` -> `last_mhz` @ 945 mV (950 mV VID)
        // - i=40: raw `last_mhz + 18` (STILL rounds down to `last_mhz`!) @ 970 mV (975 mV VID <= vrel 1000 mV)
        // - i=41..80: monotone tail >= `expected_uv`
        for i in 0..usize::from(LUT_POINTS) {
            let idx = usize::from(LUT_POINTS) + i;
            let off = 0x110 + idx * 0xa0;
            let exp_uv = 450_000 + (i as u32) * 10_000;
            let (mhz, uv) = if i == 0 {
                (rated_cap_mhz as u16, 862_500u32)
            } else if i < 39 {
                let step = rated_step + (i as u32);
                let m = (((step * 405) / 16) + 2) as u16;
                (m, (862_500 + (i as u32) * 2_000).max(exp_uv))
            } else if i == 39 {
                ((last_mhz + 2) as u16, 945_000u32.max(exp_uv))
            } else if i == 40 {
                ((last_mhz + 18) as u16, 970_000u32.max(exp_uv))
            } else {
                let m = (last_mhz + 30 + ((i - 41) as u32) * 8).min(3950) as u16;
                (m, (980_000 + ((i - 41) as u32) * 10_000).max(exp_uv))
            };
            cap_status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            cap_status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }
        let n_cap = ladder
            .populate_from_curve(
                &cap_rom,
                &fll_group,
                &cap_status,
                &test_regulator(),
                rated_cap,
                0,
                1_000_000,
            )
            .unwrap();
        assert_eq!(n_cap, MAX_LADDER_POINTS);
        assert_eq!(ladder.rated_idx(), MAX_LADDER_POINTS / 2);
        let last_rung = ladder.get(MAX_LADDER_POINTS - 1).unwrap();
        assert_eq!(last_rung.clocks.gpc_khz, last_mhz * 1000);
        assert_eq!(last_rung.rail.target_uv, 975_000);
    }

    #[test]
    fn cap_index_for_voltage_returns_rated_index_even_above_vrel_limit() {
        let mut ladder = Boost3Ladder::empty();
        let voltages_uv = [790_000, 820_000, 850_000, 900_000, 950_000];
        for (i, &target_uv) in voltages_uv.iter().enumerate() {
            ladder.points[i] = test_point(2_800_000 + (i as u32) * 150_000, target_uv);
        }
        ladder.len = voltages_uv.len();
        ladder.rated_idx = 2; // 850_000 uV

        assert_eq!(ladder.cap_index_for_voltage(825_000), ladder.rated_idx());
        assert!(ladder.get(ladder.rated_idx()).unwrap().rail.target_uv > 825_000);
        assert_eq!(ladder.cap_index_for_voltage(750_000), ladder.rated_idx());
        assert_eq!(ladder.cap_index_for_voltage(910_000), 3);

        // Even when the rated point itself exceeds MAX_BOOST3_VOLTAGE_UV, rated_idx is kept.
        ladder.points[2].rail.target_uv = MAX_BOOST3_VOLTAGE_UV + 25_000;
        ladder.points[3].rail.target_uv = MAX_BOOST3_VOLTAGE_UV + 50_000;
        ladder.points[4].rail.target_uv = MAX_BOOST3_VOLTAGE_UV + 75_000;
        assert_eq!(
            ladder.cap_index_for_voltage(MAX_BOOST3_VOLTAGE_UV + 50_000),
            ladder.rated_idx()
        );
    }

    #[test]
    fn select_refreshed_rated_point_enforces_peak_frequency_bound_and_vid_validity() {
        let peak = test_point(3_164_000, 843_750);
        let baseline = test_point(1_215_000, 781_250);
        let current = peak;
        let warmer = test_point(3_164_000, 862_500);

        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(warmer),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Accepted(warmer)
        );
        assert_eq!(
            select_refreshed_rated_point(
                warmer,
                Some(current),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Accepted(warmer)
        );
        assert_eq!(
            select_refreshed_rated_point(current, None, peak.clocks, baseline, test_vid_grid_ok),
            RatedRefreshOutcome::Unavailable(current)
        );
        let faster = test_point(3_177_000, 862_500);
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(faster),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
        // Voltage above Boost 3.0 ceiling -> Invalidated (never silently returns old 843.75 mV);
        // caller invalidates confirmed bounds and forces fail-closed P8 recovery rather than
        // returning AlreadyAtRated.
        let over_volt = test_point(3_164_000, MAX_BOOST3_VOLTAGE_UV + 6_250);
        let RatedRefreshOutcome::Invalidated {
            err: NvStatus::INVALID_ARGUMENT,
            recovery:
                Some(InvalidatedRecovery {
                    required_baseline: ov_req_base,
                    recovery_rated: ov_rec_rated,
                }),
        } = select_refreshed_rated_point(
            current,
            Some(over_volt),
            peak.clocks,
            baseline,
            test_vid_grid_ok,
        )
        else {
            panic!("expected Invalidated for over_volt");
        };
        assert_eq!(ov_req_base, baseline);
        assert_eq!(ov_rec_rated, current);
        let mut over_cur = TrackedOperatingPoint::confirmed(current);
        over_cur.invalidate_confirmed_bounds();
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut over_cur,
                ov_rec_rated,
                ov_req_base,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!("invalidated state must escalate straight to P8"),
                |_, _| unreachable!("invalidated state must escalate straight to P8"),
                |_, _| unreachable!(),
                |_| Ok(baseline),
            ),
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(over_cur, TrackedOperatingPoint::baseline(baseline));

        // Off-grid VID target or minimum voltage -> Invalidated.
        let off_grid = test_point(3_164_000, 860_000);
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(off_grid),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
        let mut off_grid_min = warmer;
        off_grid_min.rail.minimum_uv = 781_251;
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(off_grid_min),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));

        // Slave clock exceeding candidate GPC (even while <= boot peak slave) -> Invalidated.
        let xbar_over_gpc = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 2_000_000,
                xbar_khz: peak.clocks.xbar_khz,
                sys_khz: 1_800_000,
            },
            rail: warmer.rail,
        };
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(xbar_over_gpc),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
        let sys_over_gpc = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 2_000_000,
                xbar_khz: 1_800_000,
                sys_khz: peak.clocks.sys_khz,
            },
            rail: warmer.rail,
        };
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(sys_over_gpc),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));

        // Per-domain slave bounds > peak.xbar/sys -> Invalidated.
        let mut bad_xbar = warmer;
        bad_xbar.clocks.xbar_khz = peak.clocks.xbar_khz + 1_000;
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(bad_xbar),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
        let mut bad_sys = warmer;
        bad_sys.clocks.sys_khz = peak.clocks.sys_khz + 1_000;
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(bad_sys),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));

        // Zero clocks or invalid rail -> Invalidated.
        let mut zero_clk = warmer;
        zero_clk.clocks.gpc_khz = 0;
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(zero_clk),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
        let mut bad_rail = warmer;
        bad_rail.rail.target_uv = bad_rail.rail.minimum_uv - 6_250;
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(bad_rail),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));

        // Downward refresh below baseline -> Invalidated; compatible downward refresh -> Accepted.
        let below_baseline = test_point(1_139_000, 862_500);
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(below_baseline),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
        let compatible_downward = test_point(2_000_000, 862_500);
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(compatible_downward),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Accepted(compatible_downward)
        );

        // Equal-clock higher-voltage refresh coinciding with baseline (1215 MHz @ 862.5 mV vs
        // baseline 1215 MHz @ 781.25 mV) -> Invalidated, AND carries `required_baseline` at
        // 862.5 mV so `execute_fail_closed_step_down` refuses to confirm the old 781.25 mV
        // baseline while accepting a re-validated 862.5 mV baseline (Astra regression).
        let eq_clk_warmer = test_point(baseline.clocks.gpc_khz, 862_500);
        let RatedRefreshOutcome::Invalidated {
            err: NvStatus::INVALID_ARGUMENT,
            recovery:
                Some(InvalidatedRecovery {
                    required_baseline: eq_req_base,
                    recovery_rated: eq_rec_rated,
                }),
        } = select_refreshed_rated_point(
            current,
            Some(eq_clk_warmer),
            peak.clocks,
            baseline,
            test_vid_grid_ok,
        )
        else {
            panic!("expected Invalidated for eq_clk_warmer");
        };
        assert_eq!(eq_req_base.rail.target_uv, 862_500);
        assert_eq!(eq_rec_rated.rail.target_uv, 862_500);
        let mut cur_eq = TrackedOperatingPoint::confirmed(current);
        cur_eq.invalidate_confirmed_bounds();
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur_eq,
                eq_rec_rated,
                eq_req_base,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(baseline),
            ),
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert!(!cur_eq.is_confirmed());
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur_eq,
                eq_rec_rated,
                eq_req_base,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(eq_req_base),
            ),
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(cur_eq, TrackedOperatingPoint::baseline(eq_req_base));
        // Off-grid voltage at P8 baseline clocks (1215 MHz @ 860,000 uV, not on 6.25 mV grid):
        // MUST return `recovery: None` so the rejected off-grid voltage can never be propagated
        // into recovery and confirmed (Astra regression).
        let off_grid_at_base = test_point(baseline.clocks.gpc_khz, 860_000);
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(off_grid_at_base),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Malformed rail (`target_uv < minimum_uv`) at P8 baseline clocks (Astra regression):
        // MUST return `recovery: None` rather than silently confirming the old 781.25 mV baseline.
        let bad_rail_at_base = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: 862_500,
                minimum_uv: 875_000,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(bad_rail_at_base),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Mixed-direction candidate: GPC=3200 MHz (above peak) with SYS=100 MHz (below baseline)
        // at 900 mV touches the baseline region on SYS while != baseline.clocks, so fail closed
        // with `recovery: None` (never inflating baseline nor authorizing the old 781.25 mV rail).
        let mixed_dir = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_200_000,
                xbar_khz: 2_000_000,
                sys_khz: 100_000,
            },
            rail: LogicRail {
                target_uv: 900_000,
                minimum_uv: 781_250,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(mixed_dir),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Above-peak candidate strictly above `baseline` in all three domains preserves the
        // validated `(baseline, current)` recovery bounds so fail-closed step-down still works.
        let above_peak_all_high = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_200_000,
                xbar_khz: 2_000_000,
                sys_khz: 2_000_000,
            },
            rail: LogicRail {
                target_uv: 900_000,
                minimum_uv: 781_250,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(above_peak_all_high),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: Some(InvalidatedRecovery {
                    required_baseline: baseline,
                    recovery_rated: current,
                }),
            }
        );
        // Malformed original baseline (`target_uv = 781_250 < minimum_uv = 800_000`) with an
        // equal-clock valid live candidate (862.5 mV) MUST return `recovery: None` rather than
        // letting `merge_rails` repair the malformed baseline (Astra regression).
        let malformed_base = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: 781_250,
                minimum_uv: 800_000,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(eq_clk_warmer),
                peak.clocks,
                malformed_base,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Valid rated candidate with an off-grid baseline (`781_251 uV`) MUST be invalidated
        // with `recovery: None` (Astra non-blocking regression).
        let off_grid_base = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: 781_251,
                minimum_uv: 781_250,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(warmer),
                peak.clocks,
                off_grid_base,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Off-grid live `minimum_uv` (775_001 < baseline 781_250) at P8 clocks with valid
        // `target_uv` (862_500): `merge_rails` MUST NOT mask the off-grid `minimum_uv` and
        // return `recovery: Some(...)` -> MUST return `recovery: None` (Astra regression).
        let off_grid_min_at_base = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: 862_500,
                minimum_uv: 775_001,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(off_grid_min_at_base),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Single-domain baseline touch on an otherwise valid in-peak candidate (GPC=2000 MHz,
        // XBAR == baseline.xbar 1178 MHz, SYS=2000 MHz @ 862.5 mV): `is_safe_baseline` rejects
        // the old 781.25 mV baseline, and because `live.clocks != baseline.clocks`, refresh MUST
        // return `recovery: None` rather than returning the rejected baseline (Astra regression).
        let single_domain_touch = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 2_000_000,
                xbar_khz: baseline.clocks.xbar_khz,
                sys_khz: 2_000_000,
            },
            rail: LogicRail {
                target_uv: 862_500,
                minimum_uv: 781_250,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(single_domain_touch),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Single-domain touch with an off-grid `minimum_uv` (781_251) MUST still return
        // `recovery: None` — making the candidate less trustworthy must never authorize the
        // previously rejected baseline (Astra regression).
        let mut sdt_offgrid_min = single_domain_touch;
        sdt_offgrid_min.rail.minimum_uv = 781_251;
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(sdt_offgrid_min),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Single-domain touch with an inverted rail (`minimum_uv > target_uv`) MUST also return
        // `recovery: None` rather than bypassing baseline-touch rejection via failed rail
        // structural validation.
        let mut sdt_inverted_rail = single_domain_touch;
        sdt_inverted_rail.rail.minimum_uv = 875_000;
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(sdt_inverted_rail),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );
        // Single-domain touch with a malformed zero SYS clock MUST also return `recovery: None`
        // rather than bypassing baseline protection via failed clock validation.
        let mut sdt_zero_sys = single_domain_touch;
        sdt_zero_sys.clocks.sys_khz = 0;
        assert_eq!(
            select_refreshed_rated_point(
                current,
                Some(sdt_zero_sys),
                peak.clocks,
                baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );

        // Incomparable rails (both directions) preserve max target & max minimum.
        let mut raised_floor_cur = current;
        raised_floor_cur.rail.minimum_uv = 800_000;
        let warm_lower_floor = OperatingPoint {
            clocks: current.clocks,
            rail: LogicRail {
                target_uv: 862_500,
                minimum_uv: 781_250,
            },
        };
        let RatedRefreshOutcome::Accepted(merged_warm) = select_refreshed_rated_point(
            raised_floor_cur,
            Some(warm_lower_floor),
            peak.clocks,
            baseline,
            test_vid_grid_ok,
        ) else {
            panic!("expected Accepted for incomparable rails");
        };
        assert_eq!(
            merged_warm.rail,
            LogicRail {
                target_uv: 862_500,
                minimum_uv: 800_000,
            }
        );
        let mut incomp_ladder = Boost3Ladder::empty();
        incomp_ladder.points[0] = raised_floor_cur;
        incomp_ladder.len = 1;
        incomp_ladder.rated_idx = 0;
        incomp_ladder.curve_generation = 1;
        assert_eq!(
            select_rated_operating_point(peak, Some((&incomp_ladder, warm_lower_floor, 1))),
            merged_warm
        );

        let reverse_cand = OperatingPoint {
            clocks: current.clocks,
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 800_000,
            },
        };
        assert_eq!(
            select_refreshed_rated_point(
                warmer,
                Some(reverse_cand),
                peak.clocks,
                baseline,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Accepted(merged_warm)
        );

        // Post-merge baseline revalidation rejects candidate whose merged floor breaks baseline.
        let high_target_base = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        assert!(matches!(
            select_refreshed_rated_point(
                raised_floor_cur,
                Some(high_target_base),
                peak.clocks,
                high_target_base,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));

        // Generation-gated `select_rated_operating_point`: stale gen1 ladder (3164 MHz @ 862.5 mV)
        // MUST be ignored in gen2 when `stored_rated` refreshed downward to 2000 MHz @ 843.75 mV.
        let mut gen1_ladder = Boost3Ladder::empty();
        gen1_ladder.points[0] = warmer; // 3164 MHz @ 862.5 mV
        gen1_ladder.len = 1;
        gen1_ladder.rated_idx = 0;
        gen1_ladder.curve_generation = 1;
        let gen2_stored = test_point(2_000_000, 843_750);
        assert_eq!(
            select_rated_operating_point(peak, Some((&gen1_ladder, gen2_stored, 2))),
            gen2_stored
        );

        // High-floor incomparable rail join (800/790 vs 750/820 -> 820/820) and same-rail
        // incomparable clocks (3000/2000/2000 vs 2500/2900/2000 -> 2500/2000/2000).
        let mut floor_ladder = Boost3Ladder::empty();
        floor_ladder.points[0] = OperatingPoint {
            clocks: current.clocks,
            rail: LogicRail {
                target_uv: 800_000,
                minimum_uv: 790_000,
            },
        };
        floor_ladder.len = 1;
        floor_ladder.rated_idx = 0;
        floor_ladder.curve_generation = 1;
        let high_floor_stored = OperatingPoint {
            clocks: current.clocks,
            rail: LogicRail {
                target_uv: 750_000,
                minimum_uv: 820_000,
            },
        };
        assert_eq!(
            select_rated_operating_point(peak, Some((&floor_ladder, high_floor_stored, 1))).rail,
            LogicRail {
                target_uv: 820_000,
                minimum_uv: 820_000,
            }
        );
        let mut cmp_ladder = Boost3Ladder::empty();
        cmp_ladder.points[0] = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_000_000,
                xbar_khz: 2_000_000,
                sys_khz: 2_000_000,
            },
            rail: current.rail,
        };
        cmp_ladder.len = 1;
        cmp_ladder.rated_idx = 0;
        cmp_ladder.curve_generation = 1;
        let cmp_stored = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 2_500_000,
                xbar_khz: 2_900_000,
                sys_khz: 2_000_000,
            },
            rail: current.rail,
        };
        assert_eq!(
            select_rated_operating_point(peak, Some((&cmp_ladder, cmp_stored, 1))).clocks,
            FllClocks {
                gpc_khz: 2_500_000,
                xbar_khz: 2_000_000,
                sys_khz: 2_000_000,
            }
        );

        // Boot-time peak_bound caps higher-voltage ladder clocks while keeping warmer rail.
        let low_peak = test_point(2_607_000, 843_750);
        let mut high_ladder = Boost3Ladder::empty();
        high_ladder.points[0] = warmer;
        high_ladder.len = 1;
        high_ladder.rated_idx = 0;
        high_ladder.curve_generation = 1;
        let peak_capped = select_rated_operating_point(low_peak, Some((&high_ladder, low_peak, 1)));
        assert_eq!(peak_capped.clocks, low_peak.clocks);
        assert_eq!(peak_capped.rail, warmer.rail);

        // Malformed baseline -> Invalidated.
        assert!(matches!(
            select_refreshed_rated_point(
                current,
                Some(warmer),
                peak.clocks,
                ZERO_POINT,
                test_vid_grid_ok
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));
    }

    #[test]
    fn warm_reacquire_uses_refreshed_ladder_rated_point_for_acquire_cap_and_recovery() {
        let (rom, fll_group, cold_status) = make_synthetic_ladder_fixture(0);
        let (_, _, warm_status) = make_synthetic_ladder_fixture(18_750);
        let boot_peak = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 3_164_000,
                xbar_khz: 3_062_000,
                sys_khz: 2_835_000,
            },
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        let mut ladder = Boost3Ladder::empty();
        // Zero generation is rejected and leaves ladder empty.
        assert_eq!(
            ladder.populate_from_curve_for_generation(
                &rom,
                &fll_group,
                &cold_status,
                &test_regulator(),
                boot_peak,
                152_000,
                1_068_750,
                0,
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(ladder, Boost3Ladder::empty());
        let gen1 = 1u64;
        ladder
            .populate_from_curve_for_generation(
                &rom,
                &fll_group,
                &cold_status,
                &test_regulator(),
                boot_peak,
                152_000,
                1_068_750,
                gen1,
            )
            .unwrap();
        assert_eq!(ladder.curve_generation(), gen1);
        assert!(ladder.is_fresh_for(boot_peak, gen1));

        // Unchanged rated anchor (3164 MHz @ 843.75 mV) with a new evaluated VF generation (`gen2`)
        // whose above-rated boost row 40 increased from 850 mV to 875 mV: gated lookups for `gen2`
        // MUST reject the stale `gen1` ladder before rebuilding, even though `rated_point()` matches.
        let gen2 = 2u64;
        let boost1_idx = ladder.rated_idx() + 1;
        let gen1_boost1 = ladder.get_for_rated(boost1_idx, boot_peak, gen1).unwrap();
        assert_eq!(gen1_boost1.rail.target_uv, 850_000);
        assert!(!ladder.is_fresh_for(boot_peak, gen2));
        assert_eq!(ladder.get_for_rated(boost1_idx, boot_peak, gen2), None);
        assert_eq!(
            ladder.cap_index_for_rated_voltage(boot_peak, gen2, 1_068_750),
            None
        );
        let mut warm_boost_status = cold_status.clone();
        for i in 40usize..usize::from(LUT_POINTS) {
            let off = 0x110 + i * 0xa0;
            let uv = 450_000 + (i as u32) * 10_000 + 25_000;
            warm_boost_status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        }
        ladder
            .populate_from_curve_for_generation(
                &rom,
                &fll_group,
                &warm_boost_status,
                &test_regulator(),
                boot_peak,
                152_000,
                1_068_750,
                gen2,
            )
            .unwrap();
        assert!(ladder.is_fresh_for(boot_peak, gen2));
        let gen2_boost1 = ladder
            .get_for_rated(ladder.rated_idx() + 1, boot_peak, gen2)
            .unwrap();
        assert_eq!(gen2_boost1.rail.target_uv, 875_000);

        // Restore gen1 cold ladder for the warm-rated-shift checks below.
        ladder
            .populate_from_curve_for_generation(
                &rom,
                &fll_group,
                &cold_status,
                &test_regulator(),
                boot_peak,
                152_000,
                1_068_750,
                gen1,
            )
            .unwrap();
        let mut stored_rated = boot_peak;
        let mut gov = Boost3Governor::new();
        gov.reset_at(ladder.rated_idx());

        assert_eq!(
            select_rated_operating_point(
                boot_peak,
                Some((&ladder, stored_rated, ladder.curve_generation()))
            ),
            boot_peak
        );
        assert_eq!(select_rated_operating_point(boot_peak, None), boot_peak);

        let warm_live = OperatingPoint {
            clocks: boot_peak.clocks,
            rail: LogicRail {
                target_uv: 862_500,
                minimum_uv: 781_250,
            },
        };
        let p8_baseline = test_point(1_215_000, 781_250);
        let RatedRefreshOutcome::Accepted(refreshed) = select_refreshed_rated_point(
            stored_rated,
            Some(warm_live),
            boot_peak.clocks,
            p8_baseline,
            test_vid_grid_ok,
        ) else {
            panic!("expected Accepted warm_live");
        };
        assert_eq!(refreshed, warm_live);
        let gen3 = 3u64;
        // Ordering A: `stored_rated` updated before the ladder is rebuilt -> stale cold ladder
        // entry (843.75 mV) must be rejected in favor of warm `stored_rated` (862.5 mV), AND
        // gated boost lookups must refuse to expose stale above-rated rungs (e.g. 850 mV < 862.5 mV)
        // until the ladder is rebuilt against the warm curve.
        let cold_boost_idx = ladder.rated_idx() + 1;
        let cold_boost_pt = ladder.get(cold_boost_idx).unwrap();
        assert!(cold_boost_pt.rail.target_uv < warm_live.rail.target_uv);
        assert_eq!(
            select_rated_operating_point(boot_peak, Some((&ladder, refreshed, gen3))),
            warm_live
        );
        assert!(!ladder.is_fresh_for(refreshed, gen1));
        assert!(!ladder.is_fresh_for(refreshed, gen3));
        assert_eq!(ladder.get_for_rated(cold_boost_idx, refreshed, gen3), None);
        assert_eq!(
            ladder.cap_index_for_rated_voltage(refreshed, gen3, 1_068_750),
            None
        );
        // Clearing a stale populated ladder via `invalidate_if_stale` makes it compare equal to
        // `Boost3Ladder::empty()` (manual `PartialEq` ignores unpublished trailing slots).
        let mut stale_copy = Boost3Ladder::empty();
        stale_copy
            .populate_from_curve_for_generation(
                &rom,
                &fll_group,
                &cold_status,
                &test_regulator(),
                boot_peak,
                152_000,
                1_068_750,
                gen1,
            )
            .unwrap();
        assert_eq!(stale_copy, ladder);
        assert!(stale_copy.invalidate_if_stale(refreshed, gen3));
        assert!(stale_copy.is_empty());
        assert_eq!(stale_copy, Boost3Ladder::empty());
        // Downward-clock `stored_rated` before ladder rebuild -> stale higher-clock ladder rejected.
        let lower_stored = test_point(2_000_000, 862_500);
        assert_eq!(
            select_rated_operating_point(boot_peak, Some((&ladder, lower_stored, gen3))),
            lower_stored
        );
        // Ordering B: ladder rebuilt before `stored_rated` is overwritten -> warm ladder wins
        // even when the warm ladder has higher clocks than an earlier downward-refreshed
        // `stored_rated` at a lower voltage (2607 MHz @ 781.25 mV vs 3164 MHz @ 862.5 mV).
        ladder
            .populate_from_curve_for_generation(
                &rom,
                &fll_group,
                &warm_status,
                &test_regulator(),
                refreshed,
                152_000,
                1_068_750,
                gen3,
            )
            .unwrap();
        let ladder_rated = ladder.rated_point().unwrap();
        assert_eq!(ladder_rated, warm_live);
        assert!(ladder.is_fresh_for(refreshed, gen3));
        let warm_cap_idx = ladder
            .cap_index_for_rated_voltage(refreshed, gen3, 1_068_750)
            .unwrap();
        assert!(warm_cap_idx > ladder.rated_idx());
        let warm_boost = ladder.get_for_rated(warm_cap_idx, refreshed, gen3).unwrap();
        assert!(warm_boost.rail.target_uv >= warm_live.rail.target_uv);
        // Matching-generation warm ladder raises voltage over cold `stored_rated` at same clocks,
        // while conservatively retaining lower clocks if `stored_rated` was refreshed downward
        // (matching `is_fresh_for` in both publication orders until both agree).
        assert_eq!(
            select_rated_operating_point(
                boot_peak,
                Some((&ladder, stored_rated, ladder.curve_generation()))
            ),
            ladder_rated
        );
        let same_gen_downward = test_point(2_607_000, 843_750);
        assert!(!ladder.is_fresh_for(same_gen_downward, gen3));
        assert_eq!(
            select_rated_operating_point(boot_peak, Some((&ladder, same_gen_downward, gen3))),
            OperatingPoint {
                clocks: same_gen_downward.clocks,
                rail: ladder_rated.rail,
            }
        );
        stored_rated = refreshed;

        gov.reset_at(ladder.rated_idx());
        let reacquire = select_rated_operating_point(
            boot_peak,
            Some((&ladder, stored_rated, ladder.curve_generation())),
        );
        assert_eq!(reacquire, ladder_rated);
        assert_eq!(
            resolve_voltage_cap_uv(1_068_750, reacquire.rail.target_uv, 850),
            Err(VoltageCapError::BelowRated)
        );
        let boosted = ladder.get(ladder.len() - 1).unwrap();
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let mut stepped_to = None;
        let out = execute_fail_closed_step_down(
            &mut stepped_to,
            &mut cur,
            reacquire,
            p8_baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |dst, pt| {
                *dst = Some(pt);
                Ok(())
            },
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(out, FailClosedOutcome::SteppedToRated);
        assert_eq!(stepped_to, Some(ladder_rated));

        // Downward refresh below the original P8 baseline (1139 MHz < 1215 MHz) returns
        // `Invalidated`: callers MUST distrust `stored_rated`, invalidate tracked bounds, and
        // escalate directly to P8 baseline without attempting clocks-first rated recovery.
        // Downward refresh strictly below P8 baseline (1139 MHz @ 862.5 mV < 1215 MHz) only
        // proves a voltage floor below P8 and does NOT prove 862.5 mV suffices at 1215 MHz ->
        // MUST return `recovery: None` so recovery never confirms an unvalidated P8 point.
        let bad_downward = test_point(1_139_000, 862_500);
        assert_eq!(
            select_refreshed_rated_point(
                stored_rated,
                Some(bad_downward),
                boot_peak.clocks,
                p8_baseline,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                recovery: None,
            }
        );

        // Compatible downward refresh (2000 MHz >= 1215 MHz baseline) is accepted and also
        // recovers cleanly with the original P8 baseline (both direct and baseline fallback).
        let ok_downward = test_point(2_000_000, 862_500);
        let RatedRefreshOutcome::Accepted(lowered_rated) = select_refreshed_rated_point(
            stored_rated,
            Some(ok_downward),
            boot_peak.clocks,
            p8_baseline,
            test_vid_grid_ok,
        ) else {
            panic!("expected Accepted ok_downward");
        };
        assert_eq!(lowered_rated, ok_downward);
        let mut cur_down = TrackedOperatingPoint::confirmed(boosted);
        let down_out = execute_fail_closed_step_down(
            &mut (),
            &mut cur_down,
            lowered_rated,
            p8_baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(p8_baseline),
        );
        assert_eq!(
            down_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(cur_down, TrackedOperatingPoint::baseline(p8_baseline));

        // Board-specific ceiling (Tesla P4) + generation binding hold together:
        // enforces `GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ` AND passes generation-gated lookups.
        let p4_rated = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 2_607_000,
                xbar_khz: 2_505_000,
                sys_khz: 2_328_000,
            },
            rail: LogicRail {
                target_uv: 843_750,
                minimum_uv: 781_250,
            },
        };
        let mut p4_ladder = Boost3Ladder::empty();
        let p4_gen = 7u64;
        let p4_n = p4_ladder
            .populate_from_curve_bounded_for_generation(
                &rom,
                &fll_group,
                &cold_status,
                &test_regulator(),
                p4_rated,
                0,
                1_068_750,
                GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ,
                p4_gen,
            )
            .unwrap();
        assert!(p4_n > p4_ladder.rated_idx());
        assert!(p4_ladder.is_fresh_for(p4_rated, p4_gen));
        let p4_cap = p4_ladder
            .cap_index_for_rated_voltage(p4_rated, p4_gen, 1_068_750)
            .unwrap();
        let p4_top = p4_ladder.get_for_rated(p4_cap, p4_rated, p4_gen).unwrap();
        assert!(p4_top.clocks.gpc_khz <= u32::from(GP104_TESLA_P4_MAX_BOOST3_GPC2_MHZ) * 1000);
        assert!(!p4_ladder.is_fresh_for(p4_rated, p4_gen + 1));

        // Empty ladder falls back to `stored_rated`, never reverting to cold `boot_peak`.
        let empty = Boost3Ladder::empty();
        assert_eq!(
            select_rated_operating_point(boot_peak, Some((&empty, stored_rated, gen3))),
            stored_rated
        );
    }

    #[test]
    fn stale_recovery_bounds_only_allow_unconfirmed_baseline_restore() {
        let rated = test_point(3_164_000, 843_750);
        let baseline = test_point(1_215_000, 781_250);
        let boosted = test_point(3_746_000, 1_050_000);
        for source in [boosted, rated] {
            let mut current = TrackedOperatingPoint::confirmed_for_generation(source, 2);
            let mut restores = 0;
            let outcome = execute_fail_closed_step_down(
                &mut restores,
                &mut current,
                rated,
                baseline,
                1,
                2,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |count| {
                    *count += 1;
                    Ok(baseline)
                },
            );
            assert_eq!(restores, 1);
            assert_eq!(
                outcome,
                FailClosedOutcome::Failed {
                    err: NvStatus::INVALID_LOCK_STATE,
                    clocks_lowered: false,
                }
            );
            assert!(!current.is_confirmed());
            assert_eq!(current.lower_bound, ZERO_POINT);
            assert_eq!(current.upper_bound, MAX_POINT);
        }
    }

    #[test]
    fn track_transition_and_fail_closed_step_down_cover_all_escalation_paths() {
        let rated = test_point(3_164_000, 843_750);
        let boosted = test_point(3_746_000, 1_050_000);
        let baseline = test_point(1_215_000, 781_250);

        // Successful `track_transition` passes `(confirmed_from, target)` and confirms `target`.
        let mut ok_cur = TrackedOperatingPoint::confirmed(rated);
        let mut seen_pair = None;
        assert_eq!(
            track_transition(
                &mut seen_pair,
                &mut ok_cur,
                boosted,
                0,
                0,
                test_vid_grid_ok,
                |slot, from, to| {
                    *slot = Some((from, to));
                    Ok(())
                }
            ),
            Ok(())
        );
        assert_eq!(seen_pair, Some((rated, boosted)));
        assert_eq!(ok_cur, TrackedOperatingPoint::confirmed(boosted));

        // Strictly sub-rated P0 point with voltage below warm-refreshed rated (3150 MHz @ 843.75 mV
        // vs warm rated 3164 MHz @ 862.5 mV): NOT `AlreadyAtRated` (not a confirmed baseline and
        // rail below refreshed requirement); escalates straight to `restore_baseline`.
        let warm_refreshed = test_point(rated.clocks.gpc_khz, 862_500);
        let sub_undervolted = test_point(3_150_000, 843_750);
        let mut su_cur = TrackedOperatingPoint::confirmed(sub_undervolted);
        let mut su_log = std::vec::Vec::new();
        let su_out = execute_fail_closed_step_down(
            &mut su_log,
            &mut su_cur,
            warm_refreshed,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| {
                unreachable!("must not run clocks-first transition at sub-rated undervolted rail")
            },
            |_, _| unreachable!("must not run clocks-first fallback at sub-rated undervolted rail"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            su_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(su_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(su_log, std::vec!["baseline"]);

        // Confirmed sub-rated P0 point whose rail merely equals rated (e.g. voltage plateau
        // 2800 MHz @ 843.75 mV vs rated 3164 MHz @ 843.75 mV): MUST NOT return `AlreadyAtRated`
        // (which would leave the caller believing the GPU is at rated); escalates to baseline.
        let sub_equal_rail = test_point(2_800_000, rated.rail.target_uv);
        let mut ser_cur = TrackedOperatingPoint::confirmed(sub_equal_rail);
        let mut ser_log = std::vec::Vec::new();
        let ser_out = execute_fail_closed_step_down(
            &mut ser_log,
            &mut ser_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not raise clocks via transition from sub-rated plateau"),
            |_, _| unreachable!("must not raise clocks via FLL fallback from sub-rated plateau"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            ser_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(ser_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(ser_log, std::vec!["baseline"]);

        // Equal-clock undervolted baseline after warm refresh (baseline 1215 MHz @ 781.25 mV vs
        // refreshed rated 1215 MHz @ 862.5 mV):
        // (a) Passing that incompatible baseline directly fails upfront with INVALID_ARGUMENT even
        //     when `current` is confirmed at that baseline (never returns `AlreadyAtRated`).
        let warm_eq_base_rated = test_point(baseline.clocks.gpc_khz, 862_500);
        let mut eqb_cur = TrackedOperatingPoint::baseline(baseline);
        let eqb_out = execute_fail_closed_step_down(
            &mut (),
            &mut eqb_cur,
            warm_eq_base_rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(warm_eq_base_rated),
        );
        assert!(!eqb_cur.is_at_baseline());
        assert!(!eqb_cur.is_confirmed());
        assert_eq!(
            eqb_out,
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_ARGUMENT,
                clocks_lowered: false,
            }
        );
        // (b) Even with a distinct lower expected_baseline (900 MHz @ 781.25 mV), a cached
        //     baseline or `restore_baseline` returning `1215 MHz @ 781.25 mV` (equal clock to
        //     `warm_eq_base_rated` with lower voltage) must NOT return `AlreadyAtRated` or succeed.
        let lower_expected_base = test_point(900_000, 781_250);
        let mut eqb_restore_cur = TrackedOperatingPoint::baseline(baseline);
        let eqb_restore_out = execute_fail_closed_step_down(
            &mut (),
            &mut eqb_restore_cur,
            warm_eq_base_rated,
            lower_expected_base,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("rail below warm_eq_base_rated skips clocks-first transition"),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(baseline), // equal clock to rated at undervolted 781.25 mV
        );
        assert_eq!(
            eqb_restore_out,
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert_eq!(eqb_restore_cur.upper_bound, MAX_POINT);
        assert!(!eqb_restore_cur.is_at_baseline());

        // Equal-clock undervolted point after warm refresh (3164 MHz @ 843.75 mV vs warm rated
        // 3164 MHz @ 862.5 mV): NOT `AlreadyAtRated`; must escalate straight to `restore_baseline`.
        let warm_equal_clk = test_point(rated.clocks.gpc_khz, 862_500);
        let mut eq_cur = TrackedOperatingPoint::confirmed(rated);
        let mut eq_log = std::vec::Vec::new();
        let eq_out = execute_fail_closed_step_down(
            &mut eq_log,
            &mut eq_cur,
            warm_equal_clk,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| {
                unreachable!("must not run clocks-first transition at undervolted equal-clock rail")
            },
            |_, _| {
                unreachable!("must not run clocks-first fallback at undervolted equal-clock rail")
            },
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            eq_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(eq_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(eq_log, std::vec!["baseline"]);

        // Sub-rated clocks with higher-than-rated rail (2800 MHz @ 950 mV vs rated 3164 MHz @
        // 843.75 mV): recovery must NOT raise clocks to rated; escalates straight to baseline.
        let sub_clk_high_volt = test_point(2_800_000, 950_000);
        let mut sc_cur = TrackedOperatingPoint::confirmed(sub_clk_high_volt);
        let mut sc_log = std::vec::Vec::new();
        let sc_out = execute_fail_closed_step_down(
            &mut sc_log,
            &mut sc_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not raise clocks from 2800 MHz to 3164 MHz during fault"),
            |_, _| unreachable!("must not raise clocks in two-phase fallback during fault"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            sc_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(sc_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(sc_log, std::vec!["baseline"]);

        // Same-rail sub-rated -> failed boost (2800 MHz @ 843.75 mV -> failed boost to 3746 MHz @
        // 1050 mV): `lower_bound.rail` satisfies rated (843.75 mV) and `upper_bound.clocks` > rated,
        // but `lower_bound.clocks` is 2800 MHz (< rated 3164 MHz). Recovery must NOT call
        // `transition(ctx, rated)` (which could raise clocks from 2800 to 3164 MHz during a fault);
        // it must escalate straight to `restore_baseline`.
        let sub_same_rail = test_point(2_800_000, rated.rail.target_uv);
        let mut sr_cur = TrackedOperatingPoint::confirmed(sub_same_rail);
        assert_eq!(
            track_transition(
                &mut (),
                &mut sr_cur,
                boosted,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| Err(NvStatus::NOT_SUPPORTED)
            ),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(sr_cur.upper_bound.clocks.gpc_khz, 3_746_000);
        assert_eq!(sr_cur.lower_bound, ZERO_POINT);
        let mut sr_log = std::vec::Vec::new();
        let sr_out = execute_fail_closed_step_down(
            &mut sr_log,
            &mut sr_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not risk raising clocks from 2800 to 3164 MHz during fault"),
            |_, _| unreachable!("must not risk raising clocks in two-phase fallback during fault"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            sr_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(sr_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(sr_log, std::vec!["baseline"]);

        // `track_transition` preserves higher clocks/rail in `upper_bound` while dropping
        // `lower_bound` to zero on failure so recovery never assumes clocks/rail stayed >= rated.
        let mut cur = TrackedOperatingPoint::confirmed(rated);
        assert_eq!(
            track_transition(
                &mut (),
                &mut cur,
                boosted,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| Err(NvStatus::NOT_SUPPORTED)
            ),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(cur.upper_bound, unverified_point(rated, boosted));
        assert_eq!(cur.lower_bound, ZERO_POINT);
        assert!(above_rated(cur.upper_bound, rated));

        // Chained failure from sub-rated (800 mV) -> failed boost (1050 mV): `upper_bound` is
        // 1050 mV, but `lower_bound.rail` remains 800 mV (< rated 843.75 mV), so NEITHER
        // clocks-first stage (direct `transition` nor two-phase `set_fll_at_current_rail`) may
        // run; recovery escalates directly to `restore_baseline`.
        let sub_rated = test_point(2_800_000, 800_000);
        let mut chained = TrackedOperatingPoint::confirmed(sub_rated);
        assert_eq!(
            track_transition(
                &mut (),
                &mut chained,
                boosted,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| Err(NvStatus::NOT_SUPPORTED)
            ),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert!(!chained.is_confirmed());
        assert_eq!(chained.upper_bound.rail.target_uv, 1_050_000);
        assert_eq!(chained.lower_bound, ZERO_POINT);
        // Any subsequent normal `track_transition` (intermediate target or retry of the same
        // upper bound) must fail closed without calling `apply` until recovery re-confirms state.
        let mid_point = test_point(3_400_000, 950_000);
        assert_eq!(
            track_transition(
                &mut (),
                &mut chained,
                mid_point,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| { unreachable!("must not run normal transition from unconfirmed cache") }
            ),
            Err(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(
            track_transition(
                &mut (),
                &mut chained,
                boosted,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| {
                    unreachable!("must not treat retry to upper bound as a confirmed no-op")
                }
            ),
            Err(NvStatus::INVALID_LOCK_STATE)
        );
        let mut log = std::vec::Vec::new();
        let out = execute_fail_closed_step_down(
            &mut log,
            &mut chained,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| {
                unreachable!("must not run clocks-first transition with unconfirmed 800 mV rail")
            },
            |_, _| unreachable!("must not run clocks-first fallback with unconfirmed 800 mV rail"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(chained, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(log, std::vec!["baseline"]);

        // 1. Direct transition succeeds from a confirmed boosted point.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let mut log = std::vec::Vec::new();
        let out = execute_fail_closed_step_down(
            &mut log,
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |log, pt| {
                log.push(("transition", pt.clocks.gpc_khz, pt.rail.target_uv));
                Ok(())
            },
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(out, FailClosedOutcome::SteppedToRated);
        assert_eq!(cur, TrackedOperatingPoint::confirmed(rated));
        assert_eq!(log, std::vec![("transition", 3_164_000, 843_750)]);

        // 2. Direct transition fails unchanged -> two-phase lowers clocks at current rail, then rail.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let mut log = std::vec::Vec::new();
        let out = execute_fail_closed_step_down(
            &mut log,
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |log, pt| {
                log.push(("fll", pt.clocks.gpc_khz, pt.rail.target_uv));
                Ok(())
            },
            |log, rail| {
                log.push(("volt", 0, rail.target_uv));
                Ok(())
            },
            |_| unreachable!(),
        );
        assert_eq!(
            out,
            FailClosedOutcome::SteppedToRatedTwoPhase(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(cur, TrackedOperatingPoint::confirmed(rated));
        assert_eq!(
            log,
            std::vec![("fll", 3_164_000, 1_050_000), ("volt", 0, 843_750)]
        );

        // 2b. Direct transition partially applies lower clocks (~2000 MHz < rated 3164 MHz) and
        // fails -> `lower_bound` drops to zero, so Stage 2 (`set_fll_at_current_rail`) MUST NOT
        // run and raise clocks back up to `rated`; recovery escalates directly to `restore_baseline`.
        let mut partial_cur = TrackedOperatingPoint::confirmed(boosted);
        let mut partial_log = std::vec::Vec::new();
        let partial_out = execute_fail_closed_step_down(
            &mut partial_log,
            &mut partial_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |log, _| {
                log.push("transition-partial");
                Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED))
            },
            |_, _| unreachable!("must not run clocks-first fallback after partial transition drop"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            partial_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(partial_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(partial_log, std::vec!["transition-partial", "baseline"]);

        // 2c. `set_fll_at_current_rail` partially drops clocks and marks transport dead so
        // `restore_baseline` is skipped -> `lower_bound.clocks` MUST be invalidated to zero so
        // a later recovery call once transport clears never raises clocks back up to `rated`.
        let mut fll_dead_cur = TrackedOperatingPoint::confirmed(boosted);
        let mut transport_dead = false;
        let fll_dead_out = execute_fail_closed_step_down(
            &mut transport_dead,
            &mut fll_dead_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |dead| *dead,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |dead, _| {
                *dead = true;
                Err(NvStatus::INVALID_LOCK_STATE)
            },
            |_, _| unreachable!(),
            |_| unreachable!("transport dead; baseline skipped"),
        );
        assert_eq!(
            fll_dead_out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: false,
            }
        );
        assert_eq!(fll_dead_cur.lower_bound.clocks, ZERO_POINT.clocks);
        assert!(!fll_dead_cur.is_confirmed());
        let mut fll_retry_log = std::vec::Vec::new();
        let fll_retry_out = execute_fail_closed_step_down(
            &mut fll_retry_log,
            &mut fll_dead_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run clocks-first transition after FLL failure"),
            |_, _| unreachable!("must not run clocks-first fallback after FLL failure"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            fll_retry_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(fll_dead_cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(fll_retry_log, std::vec!["baseline"]);

        // 3. Two-phase voltage fails -> baseline restore succeeds and updates `current` to baseline,
        // so a follow-up step-down sees AlreadyAtRated instead of stale boosted voltage.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let out = execute_fail_closed_step_down(
            &mut (),
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |_, _| Ok(()),
            |_, _| Err(NvStatus::INVALID_LOCK_STATE),
            |_| Ok(baseline),
        );
        assert_eq!(
            out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(out.unconfirmed(), None);
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| unreachable!(),
            ),
            FailClosedOutcome::AlreadyAtRated
        );

        // 3b. FLL fallback fails -> escalates directly to baseline restore (no voltage call).
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let mut log = std::vec::Vec::new();
        let out = execute_fail_closed_step_down(
            &mut log,
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |log, _| {
                log.push("transition");
                Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED))
            },
            |log, _| {
                log.push("fll");
                Err(NvStatus::INVALID_LOCK_STATE)
            },
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(log, std::vec!["transition", "fll", "baseline"]);

        // 3c. Mixed-direction point (3300 MHz at 843.75 mV -> warm rated 3164 MHz at 862.5 mV)
        // skips both clocks-first stages because `lower_bound.rail` < warm rated rail,
        // escalating straight to baseline restore; on baseline failure `lower_bound.rail`
        // is invalidated while `upper_bound` stays conservative.
        let warm_rated = test_point(3_164_000, 862_500);
        let mut cur = TrackedOperatingPoint::confirmed(test_point(3_300_000, 843_750));
        let mut log = std::vec::Vec::new();
        let out = execute_fail_closed_step_down(
            &mut log,
            &mut cur,
            warm_rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run clocks-first transition at undervolted rail"),
            |_, _| unreachable!("must not program rated clocks at undervolted current rail"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Err(NvStatus(0x40))
            },
        );
        assert_eq!(
            out,
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert_eq!(cur.upper_bound, MAX_POINT);
        assert_eq!(cur.lower_bound, ZERO_POINT);
        assert_eq!(log, std::vec!["baseline"]);

        // 3c-bis. Recovery starting from a sub-rated point BELOW P8 baseline clocks where
        // `restore_baseline` partially raises a clock before failing: `upper_bound` MUST NOT
        // understate the potentially raised live clock (`MAX_POINT`), `lower_bound` is zeroed,
        // and a subsequent recovery still escalates to `restore_baseline`.
        let below_p8 = test_point(900_000, 781_250);
        assert!(below_p8.clocks.gpc_khz < baseline.clocks.gpc_khz);
        let mut bp8_cur = TrackedOperatingPoint::confirmed(below_p8);
        let bp8_out1 = execute_fail_closed_step_down(
            &mut (),
            &mut bp8_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run clocks-first transition from below P8"),
            |_, _| unreachable!("must not run clocks-first fallback from below P8"),
            |_, _| unreachable!(),
            |_| Err(NvStatus(0x40)),
        );
        assert_eq!(
            bp8_out1,
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert_eq!(bp8_cur.upper_bound, MAX_POINT);
        assert!(bp8_cur.upper_bound.clocks.gpc_khz >= baseline.clocks.gpc_khz);
        assert_eq!(bp8_cur.lower_bound, ZERO_POINT);
        assert!(!bp8_cur.is_confirmed());
        assert!(above_rated(bp8_cur.upper_bound, baseline));
        let mut bp8_log = std::vec::Vec::new();
        let bp8_out2 = execute_fail_closed_step_down(
            &mut bp8_log,
            &mut bp8_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            bp8_out2,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(bp8_cur, TrackedOperatingPoint::baseline(baseline));

        // Successful direct rail-first baseline restoration from below-P8 clocks (900 MHz):
        // skips clocks-first stages 1-2 and confirms the validated P8 baseline.
        let mut bp8_ok_cur = TrackedOperatingPoint::confirmed(below_p8);
        let bp8_ok_out = execute_fail_closed_step_down(
            &mut (),
            &mut bp8_ok_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run clocks-first transition from below P8"),
            |_, _| unreachable!("must not run clocks-first fallback from below P8"),
            |_, _| unreachable!(),
            |_| Ok(baseline),
        );
        assert_eq!(
            bp8_ok_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(bp8_ok_cur, TrackedOperatingPoint::baseline(baseline));

        // Stateful hardware-model ordering test for Stage 3 (`restore_baseline`):
        // asserts on EVERY intermediate hardware write that `live_rail_uv` never drops below
        // what `live_gpc_khz` requires (both from boosted 3746 MHz @ 1050 mV and from below-P8
        // 900 MHz @ 781.25 mV).
        struct SimHw {
            gpc_khz: u32,
            rail_uv: u32,
        }
        let req_uv = |gpc_khz: u32| -> u32 {
            if gpc_khz > 3_164_000 {
                1_050_000
            } else if gpc_khz > 1_215_000 {
                843_750
            } else {
                781_250
            }
        };
        let mut hw_boost = SimHw {
            gpc_khz: boosted.clocks.gpc_khz,
            rail_uv: boosted.rail.target_uv,
        };
        let mut hw_cur = TrackedOperatingPoint::confirmed(boosted);
        let hw_out = execute_fail_closed_step_down(
            &mut hw_boost,
            &mut hw_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |hw| {
                // Step (a): preserve high rail (1050 mV >= req(3746)) while lowering clocks to P8.
                assert!(hw.rail_uv >= req_uv(hw.gpc_khz));
                hw.gpc_khz = baseline.clocks.gpc_khz;
                assert!(hw.rail_uv >= req_uv(hw.gpc_khz));
                // Step (b): only after reduced clocks are confirmed, lower rail to P8.
                hw.rail_uv = baseline.rail.target_uv;
                assert!(hw.rail_uv >= req_uv(hw.gpc_khz));
                Ok(baseline)
            },
        );
        assert_eq!(
            hw_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!((hw_boost.gpc_khz, hw_boost.rail_uv), (1_215_000, 781_250));

        // Stateful recovery from an already-undervolted mixed-direction state (3300 MHz @ 843.75 mV
        // after a warm VF refresh raised rated to 3164 MHz @ 862.5 mV and 3300 MHz requires 900 mV):
        // (1) `restore_baseline` must FIRST raise the rail to >= 900 mV, THEN lower clocks to P8,
        //     THEN lower the rail to 781.25 mV (never lowering the rail while clocks are 3300 MHz).
        let warm_rated_uv = test_point(rated.clocks.gpc_khz, 862_500);
        let mixed_undervolted = test_point(3_300_000, 843_750);
        let mut hw_uv = SimHw {
            gpc_khz: mixed_undervolted.clocks.gpc_khz,
            rail_uv: mixed_undervolted.rail.target_uv,
        };
        let mut hw_uv_cur = TrackedOperatingPoint::confirmed(mixed_undervolted);
        let mut uv_ops = std::vec::Vec::new();
        let uv_ok = execute_fail_closed_step_down(
            &mut hw_uv,
            &mut hw_uv_cur,
            warm_rated_uv,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("undervolted rail 843.75 mV < 862.5 mV skips direct transition"),
            |_, _| unreachable!("undervolted rail skips FLL fallback"),
            |_, _| unreachable!(),
            |hw| {
                // Step (a): raise rail to safe recovery voltage (900 mV >= warm req for 3300 MHz)
                assert!(hw.rail_uv < 900_000);
                hw.rail_uv = 900_000;
                uv_ops.push(("raise_rail", hw.gpc_khz, hw.rail_uv));
                // Step (b): lower clocks to P8 while safe rail is held
                hw.gpc_khz = baseline.clocks.gpc_khz;
                assert!(hw.rail_uv >= 900_000);
                uv_ops.push(("lower_clocks", hw.gpc_khz, hw.rail_uv));
                // Step (c): lower rail to P8 only after reduced clocks are confirmed
                hw.rail_uv = baseline.rail.target_uv;
                assert_eq!(hw.gpc_khz, baseline.clocks.gpc_khz);
                uv_ops.push(("lower_rail", hw.gpc_khz, hw.rail_uv));
                Ok(baseline)
            },
        );
        assert_eq!(
            uv_ok,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(
            uv_ops,
            std::vec![
                ("raise_rail", 3_300_000, 900_000),
                ("lower_clocks", 1_215_000, 900_000),
                ("lower_rail", 1_215_000, 781_250),
            ]
        );
        // (2) If raising the rail fails, `restore_baseline` aborts without lowering the rail and
        //     `execute_fail_closed_step_down` fails closed with invalidated bounds.
        let mut hw_uv_fail = SimHw {
            gpc_khz: mixed_undervolted.clocks.gpc_khz,
            rail_uv: mixed_undervolted.rail.target_uv,
        };
        let mut hw_uv_fail_cur = TrackedOperatingPoint::confirmed(mixed_undervolted);
        let uv_err = execute_fail_closed_step_down(
            &mut hw_uv_fail,
            &mut hw_uv_fail_cur,
            warm_rated_uv,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |hw| {
                assert_eq!(hw.rail_uv, 843_750);
                Err(NvStatus::NOT_SUPPORTED)
            },
        );
        assert_eq!(
            uv_err,
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert_eq!(hw_uv_fail.rail_uv, 843_750); // never lowered on rail-raise failure
        assert_eq!(hw_uv_fail_cur.upper_bound, MAX_POINT);
        assert_eq!(hw_uv_fail_cur.lower_bound, ZERO_POINT);

        // Retry after two-phase FLL succeeded and transport died before voltage (`record_clocks_lowered`
        // left `confirmed == false` while retaining rated clock & boosted rail lower bounds):
        // once transport recovers, recovery MUST NOT run stages 1-2 from an unconfirmed state and
        // must escalate directly to `restore_baseline`.
        let mut post_fll_cur = TrackedOperatingPoint::confirmed(boosted);
        let mut dead = false;
        let first_fll = execute_fail_closed_step_down(
            &mut dead,
            &mut post_fll_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |d| *d,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |d, _| {
                *d = true;
                Ok(())
            },
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(
            first_fll,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: true,
            }
        );
        assert!(!post_fll_cur.is_confirmed());
        assert!(!post_fll_cur.can_step_down_clocks_first(rated, 0, test_vid_grid_ok));
        let retry_fll = execute_fail_closed_step_down(
            &mut (),
            &mut post_fll_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("unconfirmed state must not authorize direct transition"),
            |_, _| unreachable!("unconfirmed state must not authorize FLL fallback"),
            |_, _| unreachable!(),
            |_| Ok(baseline),
        );
        assert_eq!(
            retry_fll,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(post_fll_cur, TrackedOperatingPoint::baseline(baseline));

        // Rail-only recovery (confirmed at exact `rated.clocks` with higher rail 900 mV > 843.75 mV):
        // direct transition fails Unchanged, FLL callback succeeds at unchanged `rated.clocks`,
        // transport dies before `set_rated_voltage` -> MUST report `clocks_lowered: false`.
        let rail_only = test_point(rated.clocks.gpc_khz, 900_000);
        let mut ro_cur = TrackedOperatingPoint::confirmed(rail_only);
        let mut ro_dead = false;
        let ro_out = execute_fail_closed_step_down(
            &mut ro_dead,
            &mut ro_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |d| *d,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |d, pt| {
                assert_eq!(pt.clocks, rated.clocks);
                *d = true;
                Ok(())
            },
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(
            ro_out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: false,
            }
        );
        // Invalid rated bounds permit only an independent P8 restore.
        let mut bad_rated_xbar = rated;
        bad_rated_xbar.clocks.gpc_khz = 2_000_000;
        bad_rated_xbar.clocks.xbar_khz = 2_500_000;
        bad_rated_xbar.clocks.sys_khz = 1_800_000;
        let mut bad_rated_sys = rated;
        bad_rated_sys.clocks.gpc_khz = 2_000_000;
        bad_rated_sys.clocks.xbar_khz = 1_800_000;
        bad_rated_sys.clocks.sys_khz = 2_500_000;
        let over_ceil_rated = test_point(rated.clocks.gpc_khz, MAX_BOOST3_VOLTAGE_UV + 6_250);
        for bad_rated in [bad_rated_xbar, bad_rated_sys, over_ceil_rated] {
            let mut cur_bad = TrackedOperatingPoint::confirmed(boosted);
            let mut restores = 0;
            assert_eq!(
                execute_fail_closed_step_down(
                    &mut restores,
                    &mut cur_bad,
                    bad_rated,
                    baseline,
                    0,
                    0,
                    test_vid_grid_ok,
                    |_| false,
                    |_, _| unreachable!("invalid rated must not invoke transition"),
                    |_, _| unreachable!("invalid rated must not invoke set_fll_at_current_rail"),
                    |_, _| unreachable!("invalid rated must not invoke set_rated_voltage"),
                    |count| {
                        *count += 1;
                        Ok(baseline)
                    },
                ),
                FailClosedOutcome::Failed {
                    err: NvStatus::INVALID_ARGUMENT,
                    clocks_lowered: false,
                }
            );
            assert_eq!(restores, 1);
            assert_eq!(cur_bad.lower_bound, ZERO_POINT);
            assert_eq!(cur_bad.upper_bound, MAX_POINT);
            assert!(!cur_bad.is_confirmed());
        }
        // Malformed restored baseline (`900/1100/1000 MHz`: slave > GPC) MUST be rejected rather
        // than marked confirmed at baseline, and a cached malformed baseline MUST NOT return
        // AlreadyAtRated; expected baseline with slave > GPC is rejected identically in both
        // `select_refreshed_rated_point` and `execute_fail_closed_step_down`.
        let bad_slave_restored = OperatingPoint {
            clocks: FllClocks {
                gpc_khz: 900_000,
                xbar_khz: 1_100_000,
                sys_khz: 1_000_000,
            },
            rail: baseline.rail,
        };
        let mut cur_bad_rst = TrackedOperatingPoint::confirmed(boosted);
        cur_bad_rst.invalidate_confirmed_bounds();
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur_bad_rst,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(bad_slave_restored),
            ),
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert!(!cur_bad_rst.is_confirmed());
        let mut cur_cached_bad = TrackedOperatingPoint::baseline(bad_slave_restored);
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur_cached_bad,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(baseline),
            ),
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        // Off-grid restored baseline (`781_251 uV`, neither `expected_baseline.rail` nor
        // `rated.rail`) MUST be rejected rather than marked confirmed, and a cached off-grid
        // baseline MUST NOT return `AlreadyAtRated` (Astra regression).
        let offgrid_restored = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: 781_251,
                minimum_uv: 781_250,
            },
        };
        let mut cur_og_rst = TrackedOperatingPoint::confirmed(boosted);
        cur_og_rst.invalidate_confirmed_bounds();
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur_og_rst,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(offgrid_restored),
            ),
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_LOCK_STATE,
                clocks_lowered: false,
            }
        );
        assert!(!cur_og_rst.is_confirmed());
        let mut cur_cached_og = TrackedOperatingPoint::baseline(offgrid_restored);
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut cur_cached_og,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(baseline),
            ),
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        // Contradictory `confirmed = true` with unequal bounds MUST NOT pass `is_confirmed()`.
        let mut forged = TrackedOperatingPoint::confirmed(boosted);
        forged.lower_bound = baseline;
        assert!(!forged.is_confirmed());
        assert!(!forged.can_step_down_clocks_first(rated, 0, test_vid_grid_ok));

        // Malformed confirmed boosted points (off-grid rail, inverted rail ordering, slave > GPC,
        // or over-ceiling rail) MUST NOT authorize either clocks-first stage (`transition` or
        // `set_fll_at_current_rail`); recovery escalates directly to `restore_baseline`.
        let malformed_boosted_cases = [
            // Off-grid target_uv (1,050,001 uV)
            OperatingPoint {
                clocks: boosted.clocks,
                rail: LogicRail {
                    target_uv: 1_050_001,
                    minimum_uv: boosted.rail.minimum_uv,
                },
            },
            // Off-grid minimum_uv (843,751 uV)
            OperatingPoint {
                clocks: boosted.clocks,
                rail: LogicRail {
                    target_uv: boosted.rail.target_uv,
                    minimum_uv: 843_751,
                },
            },
            // Inverted rail ordering (minimum_uv > target_uv)
            OperatingPoint {
                clocks: boosted.clocks,
                rail: LogicRail {
                    target_uv: 1_000_000,
                    minimum_uv: 1_050_000,
                },
            },
            // Malformed boosted slave clock (xbar > gpc)
            OperatingPoint {
                clocks: FllClocks {
                    gpc_khz: boosted.clocks.gpc_khz,
                    xbar_khz: boosted.clocks.gpc_khz + 100_000,
                    sys_khz: boosted.clocks.sys_khz,
                },
                rail: boosted.rail,
            },
            // Over-ceiling boosted rail (> MAX_BOOST3_VOLTAGE_UV)
            OperatingPoint {
                clocks: boosted.clocks,
                rail: LogicRail {
                    target_uv: MAX_BOOST3_VOLTAGE_UV + 6_250,
                    minimum_uv: boosted.rail.minimum_uv,
                },
            },
        ];
        for bad_boosted in malformed_boosted_cases {
            let mut bad_cur = TrackedOperatingPoint::confirmed(bad_boosted);
            assert!(!bad_cur.can_step_down_clocks_first(rated, 0, test_vid_grid_ok));
            let mut restored = false;
            let out = execute_fail_closed_step_down(
                &mut restored,
                &mut bad_cur,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| {
                    unreachable!("must not run transition from malformed confirmed boosted point")
                },
                |_, _| unreachable!("must not pass malformed rail to set_fll_at_current_rail"),
                |_, _| unreachable!("must not run set_rated_voltage without clocks-first step"),
                |flag| {
                    *flag = true;
                    Ok(baseline)
                },
            );
            assert!(restored);
            assert_eq!(
                out,
                FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
            );
            assert_eq!(bad_cur, TrackedOperatingPoint::baseline(baseline));
        }

        // `can_step_down_clocks_first` validates `rated` directly as well as `self`: a confirmed
        // boosted point MUST NOT authorize `ZERO_POINT`, off-grid `rated`, or over-ceiling `rated`.
        let valid_boosted_cur = TrackedOperatingPoint::confirmed(boosted);
        assert!(valid_boosted_cur.can_step_down_clocks_first(rated, 0, test_vid_grid_ok));
        assert!(!valid_boosted_cur.can_step_down_clocks_first(ZERO_POINT, 0, test_vid_grid_ok));
        let mut offgrid_rated = rated;
        offgrid_rated.rail.target_uv = 843_751;
        assert!(!valid_boosted_cur.can_step_down_clocks_first(offgrid_rated, 0, test_vid_grid_ok));
        let mut current = valid_boosted_cur;
        let mut live = boosted;
        let outcome = execute_fail_closed_step_down(
            &mut live,
            &mut current,
            offgrid_rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |point| {
                assert_eq!(*point, boosted);
                point.clocks = baseline.clocks;
                point.rail = baseline.rail;
                Ok(*point)
            },
        );
        assert_eq!(live, baseline);
        assert_eq!(outcome.unconfirmed(), Some(NvStatus::INVALID_ARGUMENT));
        assert_eq!(
            track_transition(
                &mut (),
                &mut current,
                rated,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| unreachable!(),
            ),
            Err(NvStatus::INVALID_LOCK_STATE)
        );
        let mut overcap_rated = rated;
        overcap_rated.rail.target_uv = MAX_BOOST3_VOLTAGE_UV + 6_250;
        assert!(!valid_boosted_cur.can_step_down_clocks_first(overcap_rated, 0, test_vid_grid_ok));

        // `track_transition` validates both source and target against the board VID grid before
        // invoking `apply`, leaving `current` unchanged when either endpoint is off-grid.
        let mut offgrid_target = rated;
        offgrid_target.rail.target_uv = 843_751;
        let mut tt_cur = TrackedOperatingPoint::confirmed(rated);
        let tt_before = tt_cur;
        assert_eq!(
            track_transition(
                &mut (),
                &mut tt_cur,
                offgrid_target,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| unreachable!("must not invoke apply for off-grid target"),
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(tt_cur, tt_before);

        let mut tt_offgrid_from = TrackedOperatingPoint::confirmed(offgrid_target);
        let tt_from_before = tt_offgrid_from;
        assert_eq!(
            track_transition(
                &mut (),
                &mut tt_offgrid_from,
                boosted,
                0,
                0,
                test_vid_grid_ok,
                |_, _, _| unreachable!("must not invoke apply for off-grid source"),
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(tt_offgrid_from, tt_from_before);

        // Warm VF refresh with unchanged rated anchor (3164 MHz @ 843.75 mV) while the active
        // boost rung (3746 MHz) rises from 850 mV (gen 1) to 875 mV (gen 2): a point confirmed
        // under gen 1 MUST NOT pass `can_step_down_clocks_first`, `track_transition`, or either
        // clocks-first stage under gen 2 — recovery escalates directly to rail-first
        // `restore_baseline` (raising/restoring safe rail before changing clocks) and stamps gen 2.
        let gen1_boost = test_point(3_746_000, 850_000);
        let mut stale_gen_cur = TrackedOperatingPoint::confirmed_for_generation(gen1_boost, 1);
        assert!(stale_gen_cur.can_step_down_clocks_first(rated, 1, test_vid_grid_ok));
        assert!(!stale_gen_cur.can_step_down_clocks_first(rated, 2, test_vid_grid_ok));
        assert_eq!(
            track_transition(
                &mut (),
                &mut stale_gen_cur,
                rated,
                2,
                2,
                test_vid_grid_ok,
                |_, _, _| unreachable!("must not invoke apply across stale VF curve generation"),
            ),
            Err(NvStatus::INVALID_LOCK_STATE)
        );
        let mut events: std::vec::Vec<&str> = std::vec::Vec::new();
        let gen_out = execute_fail_closed_step_down(
            &mut events,
            &mut stale_gen_cur,
            rated,
            baseline,
            2,
            2,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run direct clocks-first transition on stale generation"),
            |_, _| unreachable!("must not run set_fll_at_current_rail on stale generation"),
            |_, _| unreachable!("must not run set_rated_voltage without clocks-first step"),
            |ev| {
                ev.push("rail_first_restore_baseline");
                Ok(baseline)
            },
        );
        assert_eq!(events, std::vec!["rail_first_restore_baseline"]);
        assert_eq!(
            gen_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(
            stale_gen_cur,
            TrackedOperatingPoint::baseline_for_generation(baseline, 2)
        );

        // Fresh gen-2 source with stale gen-1 target (e.g. old 850 mV boost rung cached before
        // warm refresh raised it to 875 mV): MUST return `INVALID_LOCK_STATE` without calling
        // `apply` and leave `current` unchanged.
        let mut fresh_src = TrackedOperatingPoint::confirmed_for_generation(rated, 2);
        let fresh_before = fresh_src;
        assert_eq!(
            track_transition(
                &mut (),
                &mut fresh_src,
                gen1_boost,
                1,
                2,
                test_vid_grid_ok,
                |_, _, _| unreachable!("must not apply stale target generation"),
            ),
            Err(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(fresh_src, fresh_before);

        // Stale gen-1 confirmed rated cache + gen-2 refresh with unchanged rated anchor:
        // `AlreadyAtRated` rebinds cached generation to 2 so a subsequent gen-2 transition works.
        let mut stale_rated_cur = TrackedOperatingPoint::confirmed_for_generation(rated, 1);
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut stale_rated_cur,
                rated,
                baseline,
                2,
                2,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| unreachable!(),
            ),
            FailClosedOutcome::AlreadyAtRated
        );
        assert_eq!(
            stale_rated_cur,
            TrackedOperatingPoint::confirmed_for_generation(rated, 2)
        );
        let gen2_boost = test_point(3_746_000, 875_000);
        assert_eq!(
            track_transition(
                &mut (),
                &mut stale_rated_cur,
                gen2_boost,
                2,
                2,
                test_vid_grid_ok,
                |_, _, _| Ok(()),
            ),
            Ok(())
        );
        assert_eq!(
            stale_rated_cur,
            TrackedOperatingPoint::confirmed_for_generation(gen2_boost, 2)
        );

        // Stale gen-1 confirmed baseline cache + gen-2 refresh where baseline remains safe:
        // `AlreadyAtRated` rebinds cached generation to 2 so a subsequent gen-2 transition works.
        let mut stale_base_cur = TrackedOperatingPoint::baseline_for_generation(baseline, 1);
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut stale_base_cur,
                rated,
                baseline,
                2,
                2,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| unreachable!(),
            ),
            FailClosedOutcome::AlreadyAtRated
        );
        assert_eq!(
            stale_base_cur,
            TrackedOperatingPoint::baseline_for_generation(baseline, 2)
        );
        assert_eq!(
            track_transition(
                &mut (),
                &mut stale_base_cur,
                rated,
                2,
                2,
                test_vid_grid_ok,
                |_, _, _| Ok(()),
            ),
            Ok(())
        );
        assert!(matches!(
            select_refreshed_rated_point(
                rated,
                Some(rated),
                rated.clocks,
                bad_slave_restored,
                test_vid_grid_ok,
            ),
            RatedRefreshOutcome::Invalidated {
                err: NvStatus::INVALID_ARGUMENT,
                ..
            }
        ));

        // Post-`set_rated_voltage`-failure transport-dead -> retry when transport recovers:
        // must NOT return `AlreadyAtRated` (even though `upper_bound.clocks == rated.clocks`)
        // and must restore P8 baseline.
        let mut cur_vfail = TrackedOperatingPoint::confirmed(boosted);
        let mut vfail_dead = false;
        let out_vfail = execute_fail_closed_step_down(
            &mut vfail_dead,
            &mut cur_vfail,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |d| *d,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |_, _| Ok(()),
            |d, _| {
                *d = true;
                Err(NvStatus(0xffff))
            },
            |_| unreachable!("transport dead before restore_baseline"),
        );
        assert_eq!(
            out_vfail,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: true,
            }
        );
        assert!(!cur_vfail.is_confirmed());
        let out_vfail_retry = execute_fail_closed_step_down(
            &mut (),
            &mut cur_vfail,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("unconfirmed rail lower bound must not step directly to rated"),
            |_, _| unreachable!("unconfirmed rail lower bound must not run clocks-first FLL"),
            |_, _| unreachable!(),
            |_| Ok(baseline),
        );
        assert_eq!(
            out_vfail_retry,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(cur_vfail, TrackedOperatingPoint::baseline(baseline));

        // Safe P8 baseline with rail strictly above `expected_baseline.rail` and at or below
        // `rated.rail` (1215 MHz @ 800 mV vs 781.25 mV expected baseline and 843.75 mV rated) is
        // accepted for both `restore_baseline` return and cached `AlreadyAtRated`.
        let warm_p8 = test_point(baseline.clocks.gpc_khz, 800_000);
        let mut wp8_cur = TrackedOperatingPoint::confirmed(boosted);
        let wp8_out = execute_fail_closed_step_down(
            &mut (),
            &mut wp8_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(warm_p8),
        );
        assert_eq!(
            wp8_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(wp8_cur, TrackedOperatingPoint::baseline(warm_p8));
        assert_eq!(
            execute_fail_closed_step_down(
                &mut (),
                &mut wp8_cur,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| unreachable!(),
            ),
            FailClosedOutcome::AlreadyAtRated
        );

        // P8 callback whose `minimum_uv` exceeds `rated.rail.minimum_uv` (843.75/825.0 mV vs
        // rated 843.75/781.25 mV) MUST be rejected by `above_rated` / `is_safe_baseline`.
        let high_min_p8 = OperatingPoint {
            clocks: baseline.clocks,
            rail: LogicRail {
                target_uv: rated.rail.target_uv,
                minimum_uv: 825_000,
            },
        };
        assert!(above_rated(high_min_p8, rated));
        let mut hm_cur = TrackedOperatingPoint::confirmed(boosted);
        let hm_out = execute_fail_closed_step_down(
            &mut (),
            &mut hm_cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(high_min_p8),
        );
        assert_eq!(
            hm_out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: false,
            }
        );
        assert_eq!(hm_cur.upper_bound, MAX_POINT);
        assert!(!hm_cur.is_at_baseline());
        assert_eq!(bp8_log, std::vec!["baseline"]);

        // 3d. Failed baseline restoration from boosted state invalidates `lower_bound.rail`,
        // so a subsequent recovery attempt cannot authorize either clocks-first stage.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let out1 = execute_fail_closed_step_down(
            &mut (),
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |_, _| Err(NvStatus::INVALID_LOCK_STATE),
            |_, _| unreachable!(),
            |_| Err(NvStatus(0x40)),
        );
        assert_eq!(
            out1,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: false,
            }
        );
        assert_eq!(cur.lower_bound.rail, ZERO_POINT.rail);
        assert!(above_rated(cur.upper_bound, rated));
        let mut log2 = std::vec::Vec::new();
        let out2 = execute_fail_closed_step_down(
            &mut log2,
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run clocks-first transition after partial baseline fail"),
            |_, _| unreachable!("must not run clocks-first fallback after partial baseline fail"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            out2,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(cur, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(log2, std::vec!["baseline"]);

        // 3d-bis. Same-voltage boosted point (clocks above rated, rail equal to rated):
        // direct transition fails, FLL fallback lowers clocks to rated, voltage call fails,
        // and baseline restore partially fails. `upper_bound == rated` now, but `confirmed` is
        // false and `lower_bound.rail` is invalidated, so the next recovery MUST NOT return
        // `AlreadyAtRated` and must run `restore_baseline`.
        let same_volt_boosted = test_point(3_400_000, rated.rail.target_uv);
        let mut sv = TrackedOperatingPoint::confirmed(same_volt_boosted);
        let sv_out1 = execute_fail_closed_step_down(
            &mut (),
            &mut sv,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |_, _| Ok(()),
            |_, _| Err(NvStatus::INVALID_LOCK_STATE),
            |_| Err(NvStatus(0x40)),
        );
        assert_eq!(
            sv_out1,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: true,
            }
        );
        assert_eq!(sv.upper_bound, MAX_POINT);
        assert!(!sv.is_confirmed());
        assert_eq!(sv.lower_bound, ZERO_POINT);
        let mut sv_log = std::vec::Vec::new();
        let sv_out2 = execute_fail_closed_step_down(
            &mut sv_log,
            &mut sv,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| unreachable!("must not run clocks-first transition with invalidated rail"),
            |_, _| unreachable!("must not run clocks-first fallback with invalidated rail"),
            |_, _| unreachable!(),
            |log| {
                log.push("baseline");
                Ok(baseline)
            },
        );
        assert_eq!(
            sv_out2,
            FailClosedOutcome::RestoredToBaseline(NvStatus::INVALID_LOCK_STATE)
        );
        assert_eq!(sv, TrackedOperatingPoint::baseline(baseline));
        assert_eq!(sv_log, std::vec!["baseline"]);

        // 3e. Transport failure mid-recovery suppresses all subsequent fallback callbacks.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let mut dead_after_fll = false;
        let out = execute_fail_closed_step_down(
            &mut dead_after_fll,
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |dead| *dead,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |dead, _| {
                *dead = true;
                Ok(())
            },
            |_, _| unreachable!("must not call set_rated_voltage after transport dies"),
            |_| unreachable!("must not call restore_baseline after transport dies"),
        );
        assert_eq!(
            out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: true,
            }
        );
        assert_eq!(cur.upper_bound.clocks, rated.clocks);
        assert_eq!(cur.upper_bound.rail, boosted.rail);

        // 4. All attempts fail -> unconfirmed outcome with `clocks_lowered` tracking.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let out = execute_fail_closed_step_down(
            &mut (),
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |_, _| Ok(()),
            |_, _| Err(NvStatus::INVALID_LOCK_STATE),
            |_| Err(NvStatus(0x40)),
        );
        assert_eq!(
            out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: true,
            }
        );
        assert_eq!(out.unconfirmed(), Some(NvStatus::NOT_SUPPORTED));

        // 5. Dead transport above rated vs already at rated.
        let mut cur = TrackedOperatingPoint::confirmed(boosted);
        let out = execute_fail_closed_step_down(
            &mut (),
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(out.unconfirmed(), Some(NvStatus(0x40)));

        let mut cur = TrackedOperatingPoint::confirmed(rated);
        let out = execute_fail_closed_step_down(
            &mut (),
            &mut cur,
            rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(out, FailClosedOutcome::AlreadyAtRated);
        assert_eq!(out.unconfirmed(), None);

        // 6. `unverified_point` always maintains `target_uv >= minimum_uv` even when one point's
        // floor exceeds the other's target.
        let low_target = OperatingPoint {
            clocks: rated.clocks,
            rail: LogicRail {
                target_uv: 800_000,
                minimum_uv: 700_000,
            },
        };
        let high_floor = OperatingPoint {
            clocks: rated.clocks,
            rail: LogicRail {
                target_uv: 750_000,
                minimum_uv: 820_000,
            },
        };
        let merged = unverified_point(low_target, high_floor);
        assert_eq!(merged.rail.minimum_uv, 820_000);
        assert_eq!(merged.rail.target_uv, 820_000);
        assert!(validate_operating_point(merged));

        // 7. Malformed or above-rated `restore_baseline` return value MUST be rejected instead
        // of marking `at_baseline = true` (which would falsely return `AlreadyAtRated` next time).
        for bad_base in [
            boosted, // above rated
            OperatingPoint {
                clocks: ZERO_POINT.clocks,
                rail: baseline.rail,
            }, // invalid zero clocks
        ] {
            let mut cur = TrackedOperatingPoint::confirmed(boosted);
            let bad_out = execute_fail_closed_step_down(
                &mut (),
                &mut cur,
                rated,
                baseline,
                0,
                0,
                test_vid_grid_ok,
                |_| false,
                |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
                |_, _| unreachable!(),
                |_, _| unreachable!(),
                |_| Ok(bad_base),
            );
            assert_eq!(
                bad_out,
                FailClosedOutcome::Failed {
                    err: NvStatus::NOT_SUPPORTED,
                    clocks_lowered: false,
                }
            );
            assert_eq!(cur.upper_bound, MAX_POINT);
            assert_eq!(cur.lower_bound, ZERO_POINT);
            assert!(!cur.is_confirmed());
            assert!(!cur.is_at_baseline());
        }

        // 8. Confirmed baseline (1215 MHz) followed by a downward rated refresh (1139 MHz) MUST
        // NOT return `AlreadyAtRated`; it must re-enter recovery (`restore_baseline`).
        let mut base_cur = TrackedOperatingPoint::baseline(baseline);
        let lower_rated = test_point(1_139_000, 781_250);
        let lower_baseline = test_point(900_000, 781_250);
        let mut base_log = std::vec::Vec::new();
        let down_out = execute_fail_closed_step_down(
            &mut base_log,
            &mut base_cur,
            lower_rated,
            lower_baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |log, pt| {
                log.push(("transition", pt.clocks.gpc_khz));
                Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED))
            },
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |log| {
                log.push(("baseline", lower_baseline.clocks.gpc_khz));
                Ok(lower_baseline)
            },
        );
        assert_eq!(
            down_out,
            FailClosedOutcome::RestoredToBaseline(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(base_cur, TrackedOperatingPoint::baseline(lower_baseline));
        assert_eq!(
            base_log,
            std::vec![("transition", 1_139_000), ("baseline", 900_000)]
        );

        // 9. Dead transport prevents even the independent restore for malformed rated bounds.
        let mut zero_cur = TrackedOperatingPoint::confirmed(boosted);
        let zero_out = execute_fail_closed_step_down(
            &mut (),
            &mut zero_cur,
            ZERO_POINT,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| true,
            |_, _| unreachable!("must not invoke transition with malformed rated"),
            |_, _| unreachable!("must not invoke set_fll_at_current_rail with malformed rated"),
            |_, _| unreachable!("must not invoke set_rated_voltage with malformed rated"),
            |_| unreachable!("transport dead"),
        );
        assert_eq!(
            zero_out,
            FailClosedOutcome::Failed {
                err: NvStatus::INVALID_ARGUMENT,
                clocks_lowered: false,
            }
        );

        assert!(!zero_cur.is_confirmed());
        assert_eq!(zero_cur.lower_bound, ZERO_POINT);
        assert_eq!(zero_cur.upper_bound, MAX_POINT);

        // 10. Equal-clock undervolted `restore_baseline` return (warm rated 3164 MHz @ 862.5 mV,
        // baseline callback returns 3164 MHz @ 843.75 mV) MUST be rejected instead of setting
        // `at_baseline = true` and causing a future `AlreadyAtRated`.
        let mut uv_base_cur = TrackedOperatingPoint::confirmed(boosted);
        let uv_base_out = execute_fail_closed_step_down(
            &mut (),
            &mut uv_base_cur,
            warm_rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(rated), // 3164 MHz @ 843.75 mV < warm_rated 862.5 mV
        );
        assert_eq!(
            uv_base_out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: false,
            }
        );
        assert_eq!(uv_base_cur.upper_bound, MAX_POINT);
        assert!(!uv_base_cur.is_confirmed());
        assert!(!uv_base_cur.is_at_baseline());

        // 11. FLL fallback succeeding from a stale baseline (downward rated refresh) clears
        // `at_baseline` BEFORE checking transport failure so non-baseline clocks never keep
        // `at_baseline == true`.
        let mut fll_base_cur = TrackedOperatingPoint::baseline(baseline);
        let mut fll_base_dead = false;
        let fll_base_out = execute_fail_closed_step_down(
            &mut fll_base_dead,
            &mut fll_base_cur,
            lower_rated,
            lower_baseline,
            0,
            0,
            test_vid_grid_ok,
            |dead| *dead,
            |_, _| Err(TransitionFailure::Unchanged(NvStatus::NOT_SUPPORTED)),
            |dead, _| {
                *dead = true;
                Ok(())
            },
            |_, _| unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(
            fll_base_out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: true,
            }
        );
        assert!(!fll_base_cur.is_at_baseline());
        assert!(!fll_base_cur.is_confirmed());

        // 12. Baseline callback returning `sub_undervolted` (3150 MHz @ 843.75 mV: strictly
        // below warm_rated 3164 MHz clocks, but far above the established P8 `baseline` 1215 MHz)
        // MUST be rejected instead of setting `at_baseline = true` and allowing future `AlreadyAtRated`.
        let mut sub_base_cur = TrackedOperatingPoint::confirmed(boosted);
        let sub_base_out = execute_fail_closed_step_down(
            &mut (),
            &mut sub_base_cur,
            warm_rated,
            baseline,
            0,
            0,
            test_vid_grid_ok,
            |_| false,
            |_, _| Err(TransitionFailure::Partial(NvStatus::NOT_SUPPORTED)),
            |_, _| unreachable!(),
            |_, _| unreachable!(),
            |_| Ok(sub_undervolted),
        );
        assert_eq!(
            sub_base_out,
            FailClosedOutcome::Failed {
                err: NvStatus::NOT_SUPPORTED,
                clocks_lowered: false,
            }
        );
        assert_eq!(sub_base_cur.upper_bound, MAX_POINT);
        assert!(!sub_base_cur.is_confirmed());
        assert!(!sub_base_cur.is_at_baseline());
    }
}
