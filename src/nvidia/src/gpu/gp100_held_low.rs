//! GP100 (Tesla P100): a limit move up that is taken as arrived although its GPC clock stays
//! just under the rung asked for ("held low", report 52).
//!
//! What was seen: card 0a, hot (73 to 76 C) and loaded under a 150 W cap, holds 762.5 mV at
//! both rung 0x2d (1252 MHz, GPC2 2505000 kHz) and rung 0x2e (1265 MHz, 2531000 kHz). Asked to
//! step up from 0x2d to 0x2e, the PMU answered 0 to the voltage request (the voltage it
//! already had) and to the clock request, and for the whole 8 s watch the counter read a
//! steady 2505907..2505953 kHz: rung 0x2d's clock, 0.04 % above it. The same card, holding
//! 0x2e, slipped to that clock by itself 2 min earlier (`SAMPLE_LOW`). Nothing on our side was
//! wrong; the firmware holds the next lower point at that voltage when the card is hot.
//!
//! The rule (`held_low`), for a limit move up only (`Low::begin`): when the rung moved to has
//! the same rails as the rung it comes from (both regulators, target and floor), every request
//! and every sample answered 0, the watch ran its full time, and every sample was steady (all
//! within 0.2 % of each other) between the origin rung's clock less 0.2 % and the target's
//! clock less 0.2 %, the move counts as arrived and held low: the card stays on the rung moved
//! to, with no way back and no lowered ceiling. The caller also requires both rails to read
//! back their targets (`Rtos::point_rails`) and the guard not to have tripped. That is the
//! state the card reaches by itself under `SAMPLE_LOW`; the regulators are at the voltage both
//! rungs share, so nothing is set that the card did not already hold. The next move up goes
//! to the next rung, whose rails are higher, as a normal move.
//!
//! A held-low move does not start the failed-moves-up count again (`UpFailures::arrived_up`
//! is for a clock that arrived), so `MAX_UP_FAILURES` stays a hard stop.
//!
//! The plan's stage 1 on a warm card (`Stage`). What was seen (2026-12-22): card 0a, loaded
//! warm (67 C at the start, 60 to 63 C at the climb), was moved by the plan from rung 0 to
//! stage 1 (rung 0x2e, 2531000 kHz, 762.5 mV). Every request answered 0 and both rails read
//! 762500 µV, but once the boot value had left the counter it read a steady 2505991..2506035
//! kHz to the end of the 8 s watch (a second run: 2505933..2505943; a third, 59 C at the
//! climb: 2505935..2505945): rung 0x2d's clock again, the same value as at 73 to 76 C in
//! report 52. The climb ended the plan there, and the card ran at its boot clocks until the
//! module was loaded again. Loaded cooler the same build arrives every time (at 54 to 55 C at
//! the climb the counter read 2531245 kHz after 3.1 s, and stage 2 followed), so the edge is
//! between about 55 and 59 C.
//!
//! Rung 0x2d is rung 0x2e's twin (`twins`): the same recorded voltage on both regulators and
//! the same three other clocks; only the GPC clock is one step lower (card 09's stage 1, rung
//! 0x2b, has the same twin below it; the three-rung ladders have none). The step is the
//! counter's: the values above sit on whole multiples of 25312.5 kHz (2505937.5 is 99 of
//! them, 2531250 is 100), and every GPC clock of the ladders above 810000 kHz is such a
//! multiple cut to whole MHz; the warm card is one step, 1 %, under the stage. So a card that
//! was sent stage 1 and holds the twin's clock is at a point NVIDIA's driver sent to this card,
//! at that point's own voltage. The rule (`stage_held_low`), for the plan's move up to stage
//! 1 only: the rung below is the stage's twin, every request and every sample answered 0,
//! no sample read 0, the watch ran its full time, and its last samples, at least
//! `MIN_SAMPLES` of them with none other after them, are all within 0.2 % of the twin's
//! clock and steady (within 0.2 % of each other). The caller also requires both rails to
//! read back the stage's targets and the guard not to have tripped. Then stage 1 counts as
//! held, held low: the card stays at stage 1's voltage with the clock the firmware gives,
//! and the plan does not go on to stage 2 (`gp100_ladder::Left::HeldLow`). A clock anywhere
//! else (lower, between the two rungs, not steady, the boot value) is not arrived, as
//! before. Nothing is requested that the plan does not request on a cool card.

use super::gp100_ladder::{Plan, Rung};
use super::gp100_operating_point::{Point, RAILS};

/// Samples a watch needs before it may end held low: 8 s at 100 ms is about 75, and the
/// counter updates about once a second, so 40 samples span at least four counter windows.
pub const MIN_SAMPLES: u32 = 40;

/// The tolerance of a rung's clock (`gp100_ladder::within`, `sample_low`): 0.2 %.
pub const fn tolerance(clock: u32) -> u32 {
    clock / 500
}

/// What one sample of the watch saw, for `held_low`: all samples (`gp100_move_watch::Watch`
/// only keeps those within 1 % of the target).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub samples: u32,
    /// Samples that read 0 (no counter value).
    pub zeros: u32,
    /// Lowest and highest non-zero sample (u32::MAX / 0: none).
    pub min: u32,
    pub max: u32,
    /// A sample request did not answer 0 (`Rtos::move_sample`).
    pub refused: bool,
}

impl Span {
    pub const NEW: Self = Self {
        samples: 0,
        zeros: 0,
        min: u32::MAX,
        max: 0,
        refused: false,
    };

    pub fn feed(&mut self, khz: u32) {
        self.samples = self.samples.saturating_add(1);
        if khz == 0 {
            self.zeros = self.zeros.saturating_add(1);
        } else {
            self.min = self.min.min(khz);
            self.max = self.max.max(khz);
        }
    }
}

/// One move's held-low candidate (`Rtos::pending`): whether the rule may apply at all, and
/// what it is judged against. At most 64 bytes, so the kernel moves it without a `memcpy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Low {
    /// A limit move up between two rungs with the same rails.
    pub eligible: bool,
    /// The origin rung's GPC clock (kHz, doubled).
    pub origin_clock: u32,
    /// The origin rung's rail targets (µV): what the regulators should read when a move's
    /// voltage request was not sent (`Rtos::missed_move`).
    pub origin_rails: [u32; RAILS],
    pub span: Span,
}

impl Low {
    pub const NONE: Self = Self {
        eligible: false,
        origin_clock: 0,
        origin_rails: [0; RAILS],
        span: Span::NEW,
    };

    /// A move from `origin` to `target`: `limit` true for a move of the application clock
    /// limit (`MoveCheck::Limit`), `up` true when the rung rises.
    pub fn begin(limit: bool, up: bool, origin: &Point, target: &Point) -> Self {
        Self {
            eligible: limit && up && same_rails(origin, target),
            origin_clock: origin.clocks[0],
            origin_rails: [origin.rails[0].target_uv, origin.rails[1].target_uv],
            span: Span::NEW,
        }
    }

    /// The watch ended not arrived after its full time: `held_low` for this move.
    pub fn holds(&self, target_clock: u32) -> bool {
        self.eligible && held_low(self.origin_clock, target_clock, &self.span)
    }
}

/// Both regulators' target and floor are the same at `a` and `b`.
pub fn same_rails(a: &Point, b: &Point) -> bool {
    a.rails == b.rails
}

/// The held-low rule on the samples of a watch that ended not arrived (see the module
/// documentation). `origin` and `target` are the two rungs' GPC clocks (kHz, doubled).
pub fn held_low(origin: u32, target: u32, span: &Span) -> bool {
    if target <= origin || span.refused || span.zeros != 0 || span.samples < MIN_SAMPLES {
        return false;
    }
    if span.max < span.min {
        return false;
    }
    let low = origin.saturating_sub(tolerance(origin));
    let high = target.saturating_sub(tolerance(target));
    let steady = span.max - span.min <= tolerance(origin);
    steady && span.min >= low && span.max < high
}

/// The plan's move up to stage 1 as a held-low candidate (`Rtos::pending`; see the module
/// documentation): the clock it may hold instead, and the samples that say so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage {
    /// The GPC clock of the stage rung's twin, the rung below it (kHz, doubled; 0: the move
    /// is not a candidate).
    pub twin_clock: u32,
    /// The last run of samples within 0.2 % of `twin_clock`: any other sample, or a 0, starts
    /// it again, so it always reaches the latest sample.
    pub run: Span,
}

impl Stage {
    pub const NONE: Self = Self {
        twin_clock: 0,
        run: Span::NEW,
    };

    /// A move of the plan up to rung `to` (`MoveCheck::Plan`): a candidate when `to` is the
    /// plan's stage 1 and the rung below it is its twin (`twin_clock`).
    pub fn begin(plan: &Plan, to: usize) -> Self {
        Self {
            twin_clock: twin_clock(plan, to),
            run: Span::NEW,
        }
    }

    /// One sample of the watch (`khz`, 0: no reading).
    pub fn feed(&mut self, khz: u32) {
        let twin = self.twin_clock;
        if twin == 0 {
            return;
        }
        if khz != 0 && khz.abs_diff(twin) <= tolerance(twin) {
            self.run.feed(khz);
        } else {
            self.run = Span::NEW;
        }
    }

    /// The watch of the move to the stage (`stage_clock`, kHz) ended not arrived after its
    /// full time: `stage_held_low` for this move. `span`: every sample of the watch
    /// (`Low::span`). `rails`: the voltage request went out before the clocks, and the
    /// firmware's two rail readings and the host's VID and PWM readings all equal the stage's
    /// targets (`Rtos::point_rails`).
    pub fn holds(&self, stage_clock: u32, span: &Span, rails: bool) -> bool {
        rails && stage_held_low(self.twin_clock, stage_clock, span, &self.run)
    }
}

/// `lower` is `stage` but for a lower GPC clock: the same three other clocks, and on both
/// regulators the same voltage from NVIDIA's driver (`stock_uv`) and in the table
/// (`target_uv`). Card 0a rungs 0x2d and 0x2e, card 09 rungs 0x2a and 0x2b.
pub fn twins(lower: &Rung, stage: &Rung) -> bool {
    lower.clocks[0] < stage.clocks[0]
        && same_other_clocks(lower, stage)
        && same_voltages(lower, stage)
}

/// The three clocks after the GPC clock are the same. Out of line, as `same_voltages` is, so
/// that the compiler cannot join the comparisons of both into one `memcmp` call (28 bytes),
/// which the kernel object must not have.
#[inline(never)]
fn same_other_clocks(a: &Rung, b: &Rung) -> bool {
    (1..a.clocks.len()).all(|domain| a.clocks[domain] == b.clocks[domain])
}

/// Both regulators have the same voltage from NVIDIA's driver and in the table.
#[inline(never)]
fn same_voltages(a: &Rung, b: &Rung) -> bool {
    a.stock_uv == b.stock_uv && a.target_uv == b.target_uv
}

/// The GPC clock (kHz, doubled) a move of the plan up to rung `to` may hold instead of the
/// rung's own: the clock of the rung below, when `to` is the plan's stage 1 and that rung is
/// its twin (`twins`); 0 for any other rung (rung 0, stage 2, a stage 1 without a twin).
pub fn twin_clock(plan: &Plan, to: usize) -> u32 {
    if to == 0 || to != plan.top {
        return 0;
    }
    match (plan.rungs.get(to - 1), plan.rungs.get(to)) {
        (Some(lower), Some(stage)) if twins(lower, stage) => lower.clocks[0],
        _ => 0,
    }
}

/// The stage rule on the samples of a watch that ended not arrived (see the module
/// documentation): `twin` the GPC clock of the stage rung's twin (0: none), `stage` the
/// stage's own (kHz, doubled), `span` every sample of the watch, `run` its last run of
/// samples within 0.2 % of `twin` (`Stage::run`). No sample request was refused and no sample
/// read 0 in the whole watch; the run is judged by `held_low` with the twin as the origin (at
/// least `MIN_SAMPLES`, steady, under the stage's own 0.2 %) and may not pass the twin's
/// clock by more than 0.2 %.
pub fn stage_held_low(twin: u32, stage: u32, span: &Span, run: &Span) -> bool {
    twin != 0
        && !span.refused
        && span.zeros == 0
        && run.max <= twin.saturating_add(tolerance(twin))
        && held_low(twin, stage, run)
}

#[cfg(test)]
#[path = "gp100_held_low_tests.rs"]
mod tests;
