//! The LOGIC rail voltage that a GV100's own VBIOS asks for at a GPC clock.
//!
//! Stock gets a clock's voltage from the VBIOS V/F curve: a chain of VFE equations (PERF table `0x20`) that
//! the GPC program of the Clock Programming table names. The curve depends on the voltage, the temperature
//! and a speed fuse of the die. The PMU evaluates it in stock; here the CPU does, with integers, for a clock
//! that somebody asked for (stock divergence SD-2872).
//!
//! [O] An equation is clamped to its own range, then its `next` equation is added. These rules
//! reproduce 14 curve points that stock reported on two Tesla V100 PCIe (#534), with one fitted fuse value for each
//! card. Anything else in the tables gives `None`.

use super::{parse_clk_prog_master_ratio, vfe, Vbios, Vfe};
use crate::gpu::gv100_p0_boost::{
    ndiv_to_khz, GpcClockLock, LockedGpcRange, AUTO_OPEN_LOOP_MAX_GPC_NDIV, AUTO_VBIOS_GPC_NDIV,
    MAX_SAFE_GPC_NDIV, MIN_SAFE_GPC_NDIV, TEMP_HOT_ENTER_C,
};
use crate::gpu::pmu_clk_groups::ClkTables;
use crate::gpu::pmu_volt::{
    max_ndiv_for_volt_ceiling, target_volt_uv_for_ndiv, MAX_SAFE_VOLT_UV, MIN_SAFE_VOLT_UV,
    VOLT_STEP_UV,
};

/// Added to the curve. Stock lowers a clock in hardware when the rail droops; a clock of this driver is fixed
/// (`SW_OVERRIDE_NDIV`). `target_volt_uv_for_ndiv` has this much above stock's voltage of the same Tesla V100
/// SXM2 at 1425 MHz (837.5 against 793.75 mV), the point that ran on four of them.
pub const FIXED_CLOCK_MARGIN_UV: u32 = 43_750;

const POINTS: usize = ((MAX_SAFE_VOLT_UV - MIN_SAFE_VOLT_UV) / VOLT_STEP_UV) as usize + 1;
const MAX_DEPTH: u32 = 8;
/// Equations and variables that one point of the curve may use. The images of nine cards need 42.
const MAX_WORK: u32 = 256;

/// Values are signed with 16 fraction bits, limited to this. An unlimited range of the VBIOS is `f32::MAX`.
const ONE: i64 = 1 << 16;
const LIMIT: i64 = 1 << 50;

/// Why no clock uses a curve. The numbers are those of `nv_rs_p0_gpc_no_curve_log`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoCurve {
    /// The PMU gave no speed fuse that counts: it was not asked, it did not answer, or the fuse is blank or zero.
    FuseNotRead = 0,
    /// The PMU's value is outside the range that the VBIOS has for the fuse.
    FuseOutOfRange = 1,
    /// The VBIOS has no curve that this driver knows.
    Tables = 2,
}

/// The clock that one card's curve reaches at each voltage step, for its worst temperature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardRail {
    /// GPC NDIV at `MIN_SAFE_VOLT_UV + index * VOLT_STEP_UV`.
    reach: [u8; POINTS],
    /// The speed fuse as the curve uses it, rounded down.
    pub speed: u16,
}

impl CardRail {
    pub const BLANK: Self = Self {
        reach: [0; POINTS],
        speed: 0,
    };

    /// Reads the curve of one card. `fuse` gives the PMU's value of a fuse variable. `None`: do not use `self`.
    /// `Some` of a reason: `speed` is not the value of this die, and the curve is the one of the VBIOS default or of an
    /// end of its range, for the log only. In place, because the kernel object can't copy more than 64 bytes without
    /// `memcpy`; one more byte that is not 0 in [`Self::BLANK`] is enough for that.
    #[inline(never)]
    pub fn read(
        &mut self,
        vb: &Vbios<'_>,
        fuse: impl FnMut(usize) -> Option<u32>,
    ) -> Option<Option<NoCurve>> {
        let (bit, base, expansion) = (vb.directory.offset as u32, vb.base, vb.expansion);
        let program = ClkTables::parse(vb.rom, bit, base, expansion)?.gpc_program();
        let program = parse_clk_prog_master_ratio(vb.rom, bit, base, expansion, program)?;
        let root = usize::from(program.vf_equation?);
        let mut curve = Curve {
            vb,
            vfe: vfe(vb)?,
            fuse,
            speed: None,
            not_this_die: None,
            temp_c: 0,
            uv: 0,
            work: 0,
        };
        if curve.vfe.var_sz < 25 {
            return None;
        }
        for (step, ndiv) in self.reach.iter_mut().enumerate() {
            curve.uv = i64::from(MIN_SAFE_VOLT_UV) + step as i64 * i64::from(VOLT_STEP_UV);
            let mut mhz = i64::MAX;
            // Above this the thermal guard allows 1200 MHz at most, where the cold end needs the higher voltage.
            for temp_c in 0..=TEMP_HOT_ENTER_C {
                curve.temp_c = i64::from(temp_c);
                curve.work = MAX_WORK;
                mhz = mhz.min(curve.equation(root, 0)? / ONE);
            }
            // The highest NDIV whose clock (7.5 MHz each, in whole MHz) the curve reaches.
            *ndiv = ((2 * mhz.max(0) + 1) / 15).min(255) as u8;
        }
        self.speed = (curve.speed?.1 / ONE) as u16;
        Some(curve.not_this_die)
    }

    /// The curve's voltage for `ndiv`: the first step that reaches it, as stock takes it.
    pub fn curve_uv(&self, ndiv: u16) -> Option<u32> {
        let reached = |&reach: &u8| u16::from(reach) >= ndiv;
        let step = self.reach.iter().position(reached)?;
        Some(MIN_SAFE_VOLT_UV + step as u32 * VOLT_STEP_UV)
    }

    /// The rail for `ndiv` with the margin, `u32::MAX` if no step reaches it. 0 for the boot clock and below,
    /// which need no more than today.
    fn volt_uv(&self, ndiv: u16) -> u32 {
        if ndiv <= MIN_SAFE_GPC_NDIV {
            return 0;
        }
        self.curve_uv(ndiv)
            .map_or(u32::MAX, |uv| uv + FIXED_CLOCK_MARGIN_UV)
    }

    /// The highest GPC NDIV that this card may run with a rail of at most `max_uv`, by its curve and by the line
    /// that every card has.
    fn max_ndiv(&self, max_uv: u32) -> u16 {
        (MIN_SAFE_GPC_NDIV..=MAX_SAFE_GPC_NDIV)
            .rev()
            .find(|&ndiv| self.volt_uv(ndiv).max(target_volt_uv_for_ndiv(ndiv)) <= max_uv)
            .unwrap_or(MIN_SAFE_GPC_NDIV)
    }
}

/// Governor ticks (5 Hz) in a row that one reason holds before it is reported with the clock that runs then. The
/// highest clock of the card is reported when it is reached.
const REPORT_WAIT: u8 = 25;

/// Whether the rail can follow a clock that somebody asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailControl {
    Works,
    /// The driver can't set a voltage: the PMU's voltage control is not in use or has failed.
    NotLoaded,
    /// The PMU did not confirm the last voltage, or the one of the start.
    NotConfirmed,
}

impl RailControl {
    /// `loaded`: the PMU takes a voltage. `raised`: it confirmed one since the start. `failed`: not the last one.
    pub const fn new(loaded: bool, raised: bool, failed: bool) -> Self {
        if !loaded {
            Self::NotLoaded
        } else if !raised || failed {
            Self::NotConfirmed
        } else {
            Self::Works
        }
    }
}

/// Why a clock that somebody asked for does not run. The numbers are those of `nv_rs_p0_gpc_lowered_log`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoweredReason {
    /// It needs more than the highest voltage.
    Limit = 0,
    NotLoaded = 1,
    NotConfirmed = 2,
}

/// Whether [`CardRail`] applies to one GPU now. Without a request the clocks up to the automatic one change
/// nothing.
#[derive(Clone, Copy, Debug)]
pub struct CardRequest {
    /// The curve of this die. `None`: clock and rail are those that every card gets.
    card: Option<CardRail>,
    /// Why `card` is `None`, until [`Self::take_no_curve`] reported it.
    no_curve: Option<NoCurve>,
    /// The NDIV that the request gives on a card without a limit, 0 if nobody asks for a clock.
    wanted: u16,
    /// The highest NDIV that the card can run for a request.
    highest: u16,
    /// The lowest and the highest clock as somebody asked for them.
    asked_khz: (u32, u32),
    /// The reasons that were reported for `asked_khz`, one bit each.
    reported: u8,
    /// The reason of the last tick, and for how many ticks it holds, up to [`REPORT_WAIT`].
    pending: Option<LoweredReason>,
    waited: u8,
}

/// The request of one tick as this card can run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardTick {
    pub lock: GpcClockLock,
    /// The clock to run, 0 for none.
    pub ndiv: u16,
    /// The rail is not known, or below what the card needs for the clock that runs, for example because somebody
    /// asks for that clock only now.
    pub raise: bool,
}

/// A clock that somebody asked for and that does not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lowered {
    pub reason: LoweredReason,
    pub asked_khz: (u32, u32),
    pub wanted: u16,
    pub highest: u16,
}

impl CardRequest {
    pub const NONE: Self = Self {
        card: None,
        no_curve: Some(NoCurve::Tables),
        wanted: 0,
        highest: MAX_SAFE_GPC_NDIV,
        asked_khz: (0, 0),
        reported: 0,
        pending: None,
        waited: 0,
    };

    /// Reads the card's curve as [`CardRail::read`] does, and uses it only with a speed fuse that the PMU has read and
    /// that fits the VBIOS. Returns the fuse and the curve's voltages at 1290 and 1530 MHz for the log, also those of
    /// the VBIOS default. `None` if this driver doesn't know the tables.
    pub fn read_card(
        &mut self,
        vb: &Vbios<'_>,
        fuse: impl FnMut(usize) -> Option<u32>,
    ) -> Option<[u32; 3]> {
        let card = self.card.insert(CardRail::BLANK);
        let read = card.read(vb, fuse);
        let known = read.map(|_| {
            let [base, highest] = [AUTO_OPEN_LOOP_MAX_GPC_NDIV, MAX_SAFE_GPC_NDIV]
                .map(|ndiv| card.curve_uv(ndiv).unwrap_or(0));
            [card.speed.into(), base, highest]
        });
        self.no_curve = read.unwrap_or(Some(NoCurve::Tables));
        if self.no_curve.is_some() {
            self.card = None;
        }
        known
    }

    /// Clock and rail stay as every card gets them. `why` is for the log, `None` if somebody chose that.
    pub fn forget_card(&mut self, why: Option<NoCurve>) {
        self.card = None;
        self.no_curve = why;
    }

    /// Why the card's curve is not used, once after a start. A speed fuse that can't be used is reported at once,
    /// unknown tables only when somebody asks for a clock.
    pub fn take_no_curve(&mut self) -> Option<NoCurve> {
        if self.wanted == 0 && self.no_curve == Some(NoCurve::Tables) {
            return None;
        }
        self.no_curve.take()
    }

    /// Takes the request of this tick. `parameter` is `v100_p0_gpc_ndiv` or its map entry and `base` the NDIV
    /// that it gives (0: none), `range` is `nvidia-smi -lgc`, `applied` the clock and the rail that are set. The
    /// caller reads each of them once, so that the clock and its rail belong to the same request.
    ///
    /// The automatic parameter with a minimum of `range` at or below the boot clock asks for nothing.
    pub fn update(
        &mut self,
        parameter: u32,
        base: u16,
        range: LockedGpcRange,
        max_uv: u32,
        applied: (u16, Option<u32>),
    ) -> CardTick {
        let mut lock = range.to_ndiv_lock();
        let by_parameter = parameter != u32::from(AUTO_VBIOS_GPC_NDIV) && base != 0;
        let wanted = if by_parameter || lock.min_ndiv > MIN_SAFE_GPC_NDIV {
            // A wake takes the minimum of `range` also when the parameter is 0.
            lock.clamp_active_ndiv(base.max(MIN_SAFE_GPC_NDIV))
        } else {
            0
        };
        self.wanted = if wanted > MIN_SAFE_GPC_NDIV {
            wanted
        } else {
            0
        };
        let asked_khz = if by_parameter && wanted == base && lock.min_ndiv < base {
            (ndiv_to_khz(base), ndiv_to_khz(base))
        } else {
            let (min, max) = (range.min_khz, range.max_khz);
            (min.or(max).unwrap_or(0), max.or(min).unwrap_or(0))
        };
        if self.asked_khz != asked_khz {
            (self.reported, self.pending) = (0, None);
        }
        self.asked_khz = asked_khz;
        self.highest = match &self.card {
            _ if self.wanted == 0 => MAX_SAFE_GPC_NDIV,
            Some(card) => card.max_ndiv(max_uv),
            // For the line only: without a curve this does not limit the clock. A board without usable limits (SD-215)
            // has 0 here and gets no voltage request, so a limit is not the reason.
            None if max_uv == 0 => MAX_SAFE_GPC_NDIV,
            None => {
                max_ndiv_for_volt_ceiling(MAX_SAFE_GPC_NDIV, max_uv).unwrap_or(MIN_SAFE_GPC_NDIV)
            }
        };
        if self.card.is_some() && self.highest < MAX_SAFE_GPC_NDIV {
            lock.min_ndiv = lock.min_ndiv.min(self.highest);
            lock.max_ndiv = match lock.max_ndiv {
                0 => self.highest,
                max => max.min(self.highest),
            };
        }
        let ndiv = lock.clamp_active_ndiv(base);
        CardTick {
            lock,
            ndiv,
            raise: ndiv != 0 && self.volt_uv(applied.0) > applied.1.unwrap_or(0),
        }
    }

    /// The request that does not run, once for each reason. `running` is the clock that runs. `limited`: the power
    /// limit or the thermal guard holds it down, so what the rail allows does not show.
    pub fn take_lowered(
        &mut self,
        running: u16,
        rail: RailControl,
        limited: bool,
    ) -> Option<Lowered> {
        let reason = self.lowered_reason(running, rail, limited);
        if self.pending != reason {
            (self.pending, self.waited) = (reason, 0);
        }
        let reason = reason?;
        if self.reported & (1 << reason as u8) != 0 {
            return None;
        }
        // The clock can rise in steps, and the PMU can answer the next command.
        if (reason != LoweredReason::Limit || running != self.highest) && self.waited < REPORT_WAIT
        {
            self.waited += 1;
            return None;
        }
        self.reported |= 1 << reason as u8;
        Some(Lowered {
            reason,
            asked_khz: self.asked_khz,
            wanted: self.wanted,
            highest: self.highest,
        })
    }

    fn lowered_reason(
        &self,
        running: u16,
        rail: RailControl,
        limited: bool,
    ) -> Option<LoweredReason> {
        if running >= self.wanted {
            return None;
        }
        let rail = match rail {
            RailControl::NotLoaded => LoweredReason::NotLoaded,
            RailControl::Works if self.wanted > self.highest && !limited => {
                return Some(LoweredReason::Limit);
            }
            // A PMU that refuses a voltage has answered, so it counts as working.
            RailControl::Works | RailControl::NotConfirmed => LoweredReason::NotConfirmed,
        };
        if running >= self.highest {
            Some(LoweredReason::Limit)
        } else {
            (!limited).then_some(rail)
        }
    }

    /// The line of the boot-voltage cap has named this request: the rail is no reason for a second line.
    pub fn boot_cap_was_reported(&mut self) {
        self.reported |=
            1 << LoweredReason::NotLoaded as u8 | 1 << LoweredReason::NotConfirmed as u8;
    }

    /// Whether `ndiv` needs more than the boot rail, for a start whose raise was not measured. `boot_ndiv` is what
    /// every card runs at the boot rail, `live_uv` the rail as it is known now. The card can need more already for a
    /// lower clock that somebody asked for.
    pub fn needs_start_raise(&self, ndiv: u16, boot_ndiv: u16, live_uv: Option<u32>) -> bool {
        ndiv > boot_ndiv || self.volt_uv(ndiv) > live_uv.unwrap_or(0)
    }

    /// What the request gives without the limit of the card, if `target` is the clock that replaces it, else
    /// `target`.
    pub fn asked_for(&self, target: u16) -> u16 {
        if target == self.highest {
            target.max(self.wanted)
        } else {
            target
        }
    }

    /// The rail that the card's own curve needs for `ndiv`, 0 for a clock that nobody asked for.
    ///
    /// The automatic clock never goes above [`AUTO_OPEN_LOOP_MAX_GPC_NDIV`]. A clock above it comes from a
    /// request, also when that request has ended and the clock still runs.
    pub fn volt_uv(&self, ndiv: u16) -> u32 {
        match &self.card {
            Some(card) if self.wanted != 0 || ndiv > AUTO_OPEN_LOOP_MAX_GPC_NDIV => {
                card.volt_uv(ndiv)
            }
            _ => 0,
        }
    }

    /// `rail_uv`, the rail that every card gets for `ndiv`, raised to the need of this card. `None` if that is above
    /// `max_uv`: leave the rail.
    pub fn raise_to_need(&self, ndiv: u16, rail_uv: u32, max_uv: u32) -> Option<u32> {
        match self.volt_uv(ndiv) {
            0 => Some(rail_uv),
            need => Some(rail_uv.max(need)).filter(|&uv| uv <= max_uv),
        }
    }

    /// Whether a retune to `ndiv` raises the rail before the clock. `applied` is the clock and the rail that are set.
    pub fn retune_sets_rail(&self, ndiv: u16, applied: (u16, Option<u32>)) -> bool {
        ndiv > applied.0 || self.volt_uv(ndiv) > applied.1.unwrap_or(0)
    }

    /// Whether the rail may go down to `drop_uv` while `ndiv` runs.
    pub fn may_drop_to(&self, drop_uv: u32, ndiv: u16, base_uv: u32) -> bool {
        drop_uv
            >= target_volt_uv_for_ndiv(ndiv)
                .max(base_uv)
                .max(self.volt_uv(ndiv))
    }

    /// The start-up clock and rail (0: leave the boot rail): `today`, limited to what the card can run with the
    /// rail in `limits_uv` and with the rail raised to the need of the card. `parameter` and `base` as in
    /// [`Self::update`].
    pub fn startup(
        &mut self,
        parameter: u32,
        base: u16,
        today: (u16, u32),
        limits_uv: (u32, u32),
    ) -> (u16, u32) {
        let unlocked = LockedGpcRange::UNLOCKED;
        let tick = self.update(parameter, base, unlocked, limits_uv.1, (0, None));
        let ndiv = tick.lock.clamp_active_ndiv(today.0);
        match self.volt_uv(ndiv) {
            0 => today,
            card => (
                ndiv,
                card.max(today.1)
                    .max(target_volt_uv_for_ndiv(ndiv))
                    .max(limits_uv.0),
            ),
        }
    }
}

/// `f32 * value / 2^shift`, rounded down. `value` is below `2^101`, so the product fits.
fn scale(float: u32, value: i128, shift: i32) -> i64 {
    let exponent = ((float >> 23) & 0xff) as i32;
    let mantissa = i128::from(float & 0x7f_ffff) | (i128::from(exponent != 0) << 23);
    let product = if float >> 31 != 0 {
        -mantissa
    } else {
        mantissa
    } * value;
    let left = exponent.max(1) - 150 - shift;
    let result = if left <= 0 {
        product >> (-left).min(127)
    } else if product.unsigned_abs().leading_zeros() as i32 > left + 1 {
        product << left
    } else {
        product.signum() << 100
    };
    result.clamp(-i128::from(LIMIT), i128::from(LIMIT)) as i64
}

/// One evaluation point of the VFE tables.
struct Curve<'v, 'a, F> {
    vb: &'v Vbios<'a>,
    vfe: Vfe,
    fuse: F,
    /// The fuse variable that the curve uses, and its value.
    speed: Option<(usize, i64)>,
    not_this_die: Option<NoCurve>,
    temp_c: i64,
    uv: i64,
    /// Equations and variables that this point may still use.
    work: u32,
}

impl<F: FnMut(usize) -> Option<u32>> Curve<'_, '_, F> {
    fn float(&self, at: usize) -> Option<i64> {
        Some(scale(self.vb.u32(at)?, i128::from(ONE), 0))
    }

    /// The range that the two `f32` at `at` give. One that is upside down is refused (`clamp` panics on it), by
    /// the size in the bits: two limits above [`LIMIT`] give the same value.
    fn range(&self, at: usize) -> Option<(i64, i64)> {
        let order = |float: u32| {
            let size = (float & 0x7fff_ffff) as i32;
            if float >> 31 != 0 {
                -size
            } else {
                size
            }
        };
        (order(self.vb.u32(at)?) <= order(self.vb.u32(at + 4)?))
            .then_some((self.float(at)?, self.float(at + 4)?))
    }

    /// Limits `value` to the range at `at`.
    fn within(&self, at: usize, value: i64) -> Option<i64> {
        let (low, high) = self.range(at)?;
        Some(value.clamp(low, high))
    }

    /// Counts one equation or variable.
    fn count(&mut self) -> Option<()> {
        self.work = self.work.checked_sub(1)?;
        Some(())
    }

    /// The die's speed fuse, in the PMU's whole numbers. The CPU can't read it (`0x214a8` answers with a bus
    /// error). Without the PMU's value it is the VBIOS default, which is the slow end of the range, and
    /// `not_this_die` says so.
    fn fuse_value(&mut self, index: usize, at: usize) -> Option<i64> {
        if let Some((known, value)) = self.speed {
            return (known == index).then_some(value);
        }
        // Signed or inverted fields and an offset are not used by any known GV100 image.
        if self.vb.b(at + 12)? != 0 || self.vb.u32(at + 21)? != 0 {
            return None;
        }
        let (low, high) = self.range(at + 1)?;
        let value = match (self.fuse)(index).filter(|&value| value != 0) {
            Some(value) => {
                let value = i64::from(value);
                // The limits can have a fraction, which the PMU's number does not have.
                if !(low / ONE..=high / ONE).contains(&value) {
                    self.not_this_die = Some(NoCurve::FuseOutOfRange);
                }
                value
            }
            // The scale has 12 fraction bits.
            None => {
                self.not_this_die = Some(NoCurve::FuseNotRead);
                let default = i64::from(self.vb.u32(at + 13)? & 0xffff);
                (default * i64::from(self.vb.u32(at + 17)? & 0xff_ffff)) >> 12
            }
        };
        let value = (value * ONE).clamp(low, high);
        self.speed = Some((index, value));
        Some(value)
    }

    fn variable(&mut self, index: u8, depth: u32) -> Option<i64> {
        self.count()?;
        let index = usize::from(index);
        if index >= self.vfe.var_n || depth > MAX_DEPTH {
            return None;
        }
        let at = self.vfe.var(index);
        let (low, high) = self.range(at + 1)?;
        // Equal limits fix the value.
        if low == high {
            return Some(low);
        }
        let value = match self.vb.b(at)? {
            2 => self.uv * ONE,
            3 => self.temp_c * ONE,
            4 => return self.fuse_value(index, at),
            kind @ (5 | 6) => {
                let a = self.variable(self.vb.b(at + 9)?, depth + 1)?;
                let b = self.variable(self.vb.b(at + 10)?, depth + 1)?;
                if kind == 5 {
                    ((i128::from(a) * i128::from(b)) >> 16)
                        .clamp(-i128::from(LIMIT), i128::from(LIMIT)) as i64
                } else {
                    a + b
                }
            }
            _ => return None,
        };
        Some(value.clamp(low, high))
    }

    /// Equation `index` in whole MHz * [`ONE`], with the equations that its `next` byte adds.
    fn equation(&mut self, index: usize, depth: u32) -> Option<i64> {
        let mut sum = 0i64;
        let mut next = index;
        loop {
            self.count()?;
            if next >= self.vfe.ne || depth > MAX_DEPTH {
                return None;
            }
            let at = self.vfe.equ(next);
            let value = match self.vb.b(at)? {
                1 => {
                    let x = i128::from(self.variable(self.vb.b(at + 1)?, depth + 1)?);
                    self.float(at + 11)?
                        + scale(self.vb.u32(at + 15)?, x, 0)
                        + scale(self.vb.u32(at + 19)?, x * x, 16)
                }
                2 => {
                    let a = self.equation(usize::from(self.vb.b(at + 11)?), depth + 1)?;
                    let b = self.equation(usize::from(self.vb.b(at + 12)?), depth + 1)?;
                    if self.vb.b(at + 13)? & 1 != 0 {
                        a.max(b)
                    } else {
                        a.min(b)
                    }
                }
                3 => {
                    let x = self.variable(self.vb.b(at + 1)?, depth + 1)?;
                    let limit = self.float(at + 11)?;
                    let holds = match self.vb.b(at + 17)? {
                        0 => x == limit,
                        1 => x >= limit,
                        2 => x > limit,
                        _ => return None,
                    };
                    self.equation(
                        usize::from(self.vb.b(at + if holds { 15 } else { 16 })?),
                        depth + 1,
                    )?
                }
                _ => return None,
            };
            sum = (sum + self.within(at + 3, value)?).clamp(-LIMIT, LIMIT);
            match self.vb.b(at + 2)? {
                0xff => return Some(sum),
                chained => next = usize::from(chained),
            }
        }
    }
}

#[cfg(test)]
#[path = "gv100_card_rail_tests.rs"]
mod tests;
