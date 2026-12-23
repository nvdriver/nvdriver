extern crate std;

use super::*;
use crate::gpu::gp100_ladder::{self, Left, PlanTop};
use crate::gpu::gp100_move_watch::{Step, Watch, HELD_LOW_CODE};

fn plan_0a() -> gp100_ladder::Plan {
    gp100_ladder::plan(0, 0x0a, 0, 0, PlanTop::Stock).unwrap()
}

fn card_plan(bus: u8, top: PlanTop) -> gp100_ladder::Plan {
    gp100_ladder::plan(0, bus, 0, 0, top).unwrap()
}

/// A move's watch as `Rtos::rung_move` runs it: a sample every `pass_ms` from 4 ms after the
/// clock request, each into the watch, the span and the stage candidate (`Rtos::move_sample`),
/// until the watch ends. `khz` gets the sample's number (from 0) and its ms.
fn watched(
    mut stage: Stage,
    clock: u32,
    pass_ms: u32,
    khz: impl Fn(u32, u32) -> u32,
) -> (Step, Span, Stage, Watch) {
    let start = 50_000u64;
    let mut watch = Watch::new(clock, start);
    let mut span = Span::NEW;
    let (mut index, mut ms) = (0u32, 4u32);
    loop {
        let sample = khz(index, ms);
        span.feed(sample);
        stage.feed(sample);
        match watch.feed(start + u64::from(ms), sample) {
            Step::Wait => {
                index += 1;
                ms += pass_ms;
            }
            step => return (step, span, stage, watch),
        }
    }
}

/// The counter of a warm climb of 2026-12-22 (card 0a, rung 0 to stage 1): the boot value
/// until `settled_ms`, then the clock of the rung below stage 1, between `low` and `high`,
/// with `last` as sample number `samples`. The notes give the boot value (`RUNG_WATCH`'s
/// lowest sample), `low`, `high`, `last` and the count (`RUNG_ARRIVAL`); how long the boot
/// value stayed is not noted (the counter updates about every 1020 ms).
fn warm(
    settled_ms: u32,
    boot: u32,
    [low, high, last]: [u32; 3],
    samples: u32,
) -> impl Fn(u32, u32) -> u32 {
    move |index, ms| {
        if ms < settled_ms {
            boot
        } else if index + 1 == samples {
            last
        } else if index % 2 == 0 {
            low
        } else {
            high
        }
    }
}

/// What `STAGE_HELD_LOW` carries of the last run: lowest, highest, samples.
fn last_run(stage: &Stage) -> [u32; 3] {
    [stage.run.min, stage.run.max, stage.run.samples]
}

/// The first run: 79 samples, last 2505995, 2505991..2506035, boot value 479123.
const RUN_1: [u32; 3] = [2_505_991, 2_506_035, 2_505_995];
/// The second run: 78 samples, last 2505939, 2505933..2505943, boot value 479070.
const RUN_2: [u32; 3] = [2_505_933, 2_505_943, 2_505_939];

/// The failed move of report 52: 75 samples, all 2505907..2505953 kHz.
fn report_52_span() -> Span {
    let mut span = Span::NEW;
    for index in 0..75u32 {
        span.feed(if index % 3 == 0 { 2_505_907 } else { 2_505_953 });
    }
    span
}

#[test]
fn card_0a_rungs_2d_and_2e_share_their_rails_2f_does_not() {
    let plan = plan_0a();
    let (p2d, p2e, p2f) = (
        plan.point(0x2d).unwrap(),
        plan.point(0x2e).unwrap(),
        plan.point(0x2f).unwrap(),
    );
    assert_eq!((p2d.clocks[0], p2e.clocks[0]), (2_505_000, 2_531_000));
    assert_eq!(
        (p2d.rails[0].target_uv, p2d.rails[1].target_uv),
        (762_500, 762_500)
    );
    assert!(same_rails(&p2d, &p2e));
    assert!(!same_rails(&p2e, &p2f));
    // Only a limit move up between equal rails is a candidate.
    assert!(Low::begin(true, true, &p2d, &p2e).eligible);
    assert!(!Low::begin(false, true, &p2d, &p2e).eligible);
    assert!(!Low::begin(true, false, &p2e, &p2d).eligible);
    assert!(!Low::begin(true, true, &p2e, &p2f).eligible);
}

#[test]
fn the_report_52_move_is_held_low() {
    let plan = plan_0a();
    let (p2d, p2e) = (plan.point(0x2d).unwrap(), plan.point(0x2e).unwrap());
    let mut low = Low::begin(true, true, &p2d, &p2e);
    low.span = report_52_span();
    assert!(low.holds(p2e.clocks[0]));
    assert_eq!(low.origin_rails, [762_500, 762_500]);
    // The same samples on a move from 0x2e to 0x2f (higher rails) stay a failure.
    let p2f = plan.point(0x2f).unwrap();
    let mut other = Low::begin(true, true, &p2e, &p2f);
    other.span = report_52_span();
    assert!(!other.holds(p2f.clocks[0]));
}

#[test]
fn anything_else_stays_a_failure() {
    let (origin, target) = (2_505_000, 2_531_000);
    assert!(held_low(origin, target, &report_52_span()));
    // A refused sample request.
    let mut span = report_52_span();
    span.refused = true;
    assert!(!held_low(origin, target, &span));
    // A sample without a reading.
    let mut span = report_52_span();
    span.feed(0);
    assert!(!held_low(origin, target, &span));
    // Too few samples (the watch did not run its time).
    let mut span = Span::NEW;
    for _ in 0..MIN_SAMPLES - 1 {
        span.feed(2_505_950);
    }
    assert!(!held_low(origin, target, &span));
    span.feed(2_505_950);
    assert!(held_low(origin, target, &span));
    // Below the origin's tolerance (2505000 - 5010 = 2499990).
    let mut span = report_52_span();
    span.feed(2_499_989);
    assert!(!held_low(origin, target, &span));
    let mut span = report_52_span();
    span.feed(2_501_500);
    assert!(held_low(origin, target, &span));
    // Not steady: a spread over 0.2 % of the origin's clock (5010 kHz).
    let mut span = report_52_span();
    span.feed(2_511_000);
    assert!(!held_low(origin, target, &span));
    // Close to the target (within its 0.2 %, 2531000 - 5062): moving, not held low.
    let mut span = Span::NEW;
    for _ in 0..75 {
        span.feed(2_526_000);
    }
    assert!(!held_low(origin, target, &span));
    // Between the rungs but not steady near the origin (on the way up): failure.
    let mut span = Span::NEW;
    for index in 0..75 {
        span.feed(2_505_900 + index * 300);
    }
    assert!(!held_low(origin, target, &span));
    // A move down or to the same clock is never held low.
    assert!(!held_low(target, origin, &report_52_span()));
    assert!(!held_low(origin, origin, &report_52_span()));
}

#[test]
fn the_candidate_stays_small() {
    assert!(core::mem::size_of::<Low>() <= 64);
}

#[test]
fn stage_1_has_a_twin_below_on_cards_0a_and_09_only() {
    let plan = plan_0a();
    let rungs = plan.rungs;
    assert_eq!((plan.top, plan.high), (0x2e, Some(0x31)));
    assert!(twins(&rungs[0x2d], &rungs[0x2e]));
    // One step of the counter apart: 99 and 100 times 25312.5 kHz, cut to whole MHz.
    let steps = |count: u32| count * 50_625 / 2 / 1000 * 1000;
    assert_eq!(steps(99), rungs[0x2d].clocks[0]);
    assert_eq!(steps(100), rungs[0x2e].clocks[0]);
    // Not the other way round, not with itself, not with higher rails above.
    assert!(!twins(&rungs[0x2e], &rungs[0x2d]));
    assert!(!twins(&rungs[0x2e], &rungs[0x2e]));
    assert!(!twins(&rungs[0x2e], &rungs[0x2f]));
    // Stage 2's rung below has lower rails.
    assert!(!twins(&rungs[0x30], &rungs[0x31]));
    // The same voltages, but other clocks differ (1974000 and 1999000).
    assert_eq!(rungs[28].target_uv, rungs[29].target_uv);
    assert_eq!(rungs[28].stock_uv, rungs[29].stock_uv);
    assert!(!twins(&rungs[28], &rungs[29]));
    // The same table voltages and other clocks, but NVIDIA's driver sent another voltage.
    assert_eq!(rungs[0].target_uv, rungs[1].target_uv);
    assert_eq!(rungs[0].clocks[1..], rungs[1].clocks[1..]);
    assert!(!twins(&rungs[0], &rungs[1]));

    // Only the plan's stage 1 is a candidate.
    assert_eq!(twin_clock(&plan, 0x2e), 2_505_000);
    assert_eq!(Stage::begin(&plan, 0x2e).twin_clock, 2_505_000);
    for rung in [0, 0x2d, 0x2f, 0x31, 0x32, usize::MAX] {
        assert_eq!(twin_clock(&plan, rung), 0);
        assert_eq!(Stage::begin(&plan, rung), Stage::NONE);
    }
    let stage_one_only = card_plan(0x0a, PlanTop::StageOne);
    assert_eq!(stage_one_only.high, None);
    assert_eq!(twin_clock(&stage_one_only, 0x2e), 2_505_000);
    // Card 09: stage 1 is rung 0x2b, with the same twin below.
    let plan_09 = card_plan(0x09, PlanTop::Stock);
    assert_eq!(plan_09.top, 0x2b);
    assert_eq!(twin_clock(&plan_09, 0x2b), 2_505_000);
    // The three-rung ladders: stage 1 is rung 1, right above rung 0, which is no twin.
    for bus in [0x01, 0x02, 0x03] {
        let plan = card_plan(bus, PlanTop::Stock);
        assert_eq!(plan.top, 1);
        for rung in 0..plan.rungs.len() {
            assert_eq!(twin_clock(&plan, rung), 0);
        }
    }
    // A plan whose stage 1 is rung 0 has no rung below.
    let flat = gp100_ladder::Plan {
        top: 0,
        high: None,
        ..plan
    };
    assert_eq!(twin_clock(&flat, 0), 0);
}

#[test]
fn the_two_warm_climbs_of_card_0a_are_held_low() {
    let plan = plan_0a();
    let first = plan.point(plan.top).unwrap();
    let clock = first.clocks[0];
    assert_eq!(clock, 2_531_000);
    // The rails both runs read back on all four readings.
    assert_eq!(first.rails.map(|rail| rail.target_uv), [762_500, 762_500]);
    let begun = Stage::begin(&plan, plan.top);

    // 60 to 63 C at the climb; a pass took about 103 ms.
    let counter = warm(1020, 479_123, RUN_1, 79);
    let (step, span, stage, watch) = watched(begun, clock, 103, counter);
    assert_eq!(step, Step::NotArrived);
    // `RUNG_ARRIVAL` and `RUNG_WATCH` as the card noted them.
    assert_eq!(
        watch.notes(),
        [u32::MAX, 2_505_995, 79, 2_505_991, 2_506_035]
    );
    let [off, lowest, gaps, _] = watch.watch_notes();
    assert_eq!((off, lowest, gaps), (79, 479_123, 0));
    assert!(stage.holds(clock, &span, true));
    // The run after the boot value.
    assert_eq!(last_run(&stage), [2_505_991, 2_506_035, 69]);
    // The boot value keeps the plain rule away, whatever the move.
    assert!(!held_low(2_505_000, clock, &span));

    // The second run, 60 C: a pass took about 104 ms.
    let counter = warm(1020, 479_070, RUN_2, 78);
    let (step, span, stage, watch) = watched(begun, clock, 104, counter);
    assert_eq!(step, Step::NotArrived);
    assert_eq!(
        watch.notes(),
        [u32::MAX, 2_505_939, 78, 2_505_933, 2_505_943]
    );
    let [off, lowest, gaps, _] = watch.watch_notes();
    assert_eq!((off, lowest, gaps), (78, 479_070, 0));
    assert!(stage.holds(clock, &span, true));
    assert_eq!(last_run(&stage), [2_505_933, 2_505_943, 68]);

    // The boot value for three counter windows still leaves enough samples; four do not.
    let (_, span, stage, _) = watched(begun, clock, 103, warm(3060, 479_123, RUN_1, 79));
    assert_eq!(stage.run.samples, 49);
    assert!(stage.holds(clock, &span, true));
    let (_, span, stage, _) = watched(begun, clock, 103, warm(4080, 479_123, RUN_1, 79));
    assert_eq!(stage.run.samples, 39);
    assert!(!stage.holds(clock, &span, true));

    // Card 09's stage 1 (rung 0x2b, the same two clocks) by the same rule.
    let plan_09 = card_plan(0x09, PlanTop::Stock);
    let begun_09 = Stage::begin(&plan_09, plan_09.top);
    let (_, span, stage, _) = watched(begun_09, clock, 103, warm(1020, 479_123, RUN_1, 79));
    assert!(stage.holds(clock, &span, true));
}

#[test]
fn anything_else_at_stage_1_stays_a_failure() {
    let plan = plan_0a();
    let clock = plan.point(plan.top).unwrap().clocks[0];
    let begun = Stage::begin(&plan, plan.top);
    let run_1 = || warm(1020, 479_123, RUN_1, 79);
    let (_, span, stage, _) = watched(begun, clock, 103, run_1());
    assert!(stage.holds(clock, &span, true));

    // A rail reading that is not the stage's target (or the voltage request not sent first).
    assert!(!stage.holds(clock, &span, false));
    // A sample request that did not answer 0 (`Rtos::move_sample`).
    let mut refused = span;
    refused.refused = true;
    assert!(!stage.holds(clock, &refused, true));
    // A sample without a reading anywhere in the watch, even before the run.
    let zero_first = |index: u32, ms: u32| if index == 0 { 0 } else { run_1()(index, ms) };
    let (_, span_0, stage_0, _) = watched(begun, clock, 103, zero_first);
    assert_eq!((span_0.zeros, stage_0.run.samples), (1, 69));
    assert!(!stage_0.holds(clock, &span_0, true));
    // Not a candidate: any other move, stage 2, a card without the twin.
    let (_, span_n, none, _) = watched(Stage::NONE, clock, 103, run_1());
    assert_eq!(none, Stage::NONE);
    assert!(!none.holds(clock, &span_n, true));
    assert!(!stage_held_low(0, clock, &span, &stage.run));

    let steady = |khz: u32| move |_: u32, _: u32| khz;
    let held = |counter: &dyn Fn(u32, u32) -> u32| {
        let (step, span, stage, _) = watched(begun, clock, 103, counter);
        (step, stage.holds(clock, &span, true))
    };
    // The twin's clock from the first sample (the limit move of report 52) would hold too.
    assert_eq!(held(&steady(2_505_950)), (Step::NotArrived, true));
    // Within 0.2 % of the twin's clock (2505000 +- 5010), not a kHz more.
    assert_eq!(held(&steady(2_499_990)), (Step::NotArrived, true));
    assert_eq!(held(&steady(2_499_989)), (Step::NotArrived, false));
    assert_eq!(held(&steady(2_510_010)), (Step::NotArrived, true));
    assert_eq!(held(&steady(2_510_011)), (Step::NotArrived, false));
    // Further under the stage: a step lower (2 %), the rung below the twin (3 %), the boot
    // clock.
    for khz in [2_480_625, 2_455_000, 479_123] {
        assert_eq!(held(&steady(khz)), (Step::NotArrived, false));
    }
    // Between the twin and the stage, and just under the stage's own 0.2 %.
    for khz in [2_518_000, 2_525_937] {
        assert_eq!(held(&steady(khz)), (Step::NotArrived, false));
    }
    // At the stage's clock: a normal arrival, never held low.
    for khz in [2_525_938, 2_531_000, 2_531_250] {
        assert_eq!(held(&steady(khz)), (Step::Arrived, false));
    }
    // Not steady: inside the twin's 0.2 % on both sides, 9000 kHz apart (0.2 % is 5010).
    let wide = |index: u32, _: u32| 2_500_500 + 9000 * (index % 2);
    assert_eq!(held(&wide), (Step::NotArrived, false));
    // Steady for most of the watch, then one sample elsewhere: the run starts again.
    for stray in [2_531_250u32, 2_480_625, 479_123] {
        let late = move |index: u32, _: u32| if index == 60 { stray } else { 2_505_950 };
        assert_eq!(held(&late), (Step::NotArrived, false));
    }
    // On the way up at the end of the watch: the last samples are not the twin's.
    let leaving = |index: u32, _: u32| if index < 70 { 2_505_950 } else { 2_520_000u32 };
    assert_eq!(held(&leaving), (Step::NotArrived, false));

    // Too few samples, on the rule itself: `MIN_SAMPLES` in the run.
    let (mut all, mut run) = (Span::NEW, Span::NEW);
    for _ in 0..MIN_SAMPLES - 1 {
        all.feed(2_505_950);
        run.feed(2_505_950);
    }
    assert!(!stage_held_low(2_505_000, clock, &all, &run));
    all.feed(2_505_950);
    run.feed(2_505_950);
    assert!(stage_held_low(2_505_000, clock, &all, &run));
    // A run that passes the twin's 0.2 % is refused even when the plain rule would take it.
    run.feed(2_510_011);
    assert!(held_low(2_505_000, clock, &run));
    assert!(!stage_held_low(2_505_000, clock, &all, &run));
}

#[test]
fn the_stage_candidate_stays_small_and_shares_the_held_low_code() {
    assert!(core::mem::size_of::<Stage>() <= 64);
    assert_eq!(Left::HeldLow as u32, HELD_LOW_CODE);
}
