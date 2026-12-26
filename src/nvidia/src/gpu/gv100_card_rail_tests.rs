extern crate std;
use super::*;
use crate::gpu::{pmu_clk_groups::tests as clocks, pmu_volt, pmu_volt::required_volt_uv_for_ndiv};
use std::vec::Vec;

// Made-up tables in the shape of a GV100 VBIOS: a guard, clock limits, and a sum of quadratics over the speed
// fuse, the temperature, the voltage and their products. The numbers of this file are not from a card.
const VFE: usize = 0x700;
const EQUATIONS: usize = VFE + 7 + 10 * 25;

fn put(rom: &mut [u8], at: usize, floats: &[f32]) {
    for (i, value) in floats.iter().enumerate() {
        rom[at + 4 * i..at + 4 * i + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn rom() -> Vec<u8> {
    const ANY: [f32; 2] = [f32::MIN, f32::MAX];
    // The clock tables, whose GPC program is number 0: it gets equation 3. Then a BIT 'P' token.
    let mut rom = clocks::rom();
    rom.resize(0x1000, 0);
    rom[clocks::PROG + 8 + 25] = 3;
    rom[10] = 2;
    rom[11] = rom[..11].iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
    rom[18..24].copy_from_slice(&[b'P', 2, 0x74, 0, 0x60, 6]);
    // VFE variables. Fuse 14 with one possible value stands for a correction that is not used.
    rom[0x660 + 0x20..0x660 + 0x22].copy_from_slice(&(VFE as u16).to_le_bytes());
    rom[VFE..VFE + 7].copy_from_slice(&[0x30, 7, 25, 10, 24, 18, 200]);
    let mut variable = |index: usize, kind: u8, range: [f32; 2], args: [u8; 3]| {
        let at = VFE + 7 + index * 25;
        rom[at] = kind;
        put(&mut rom, at + 1, &range);
        rom[at + 9..at + 12].copy_from_slice(&args);
        if kind == 4 {
            rom[at + 13..at + 17].copy_from_slice(&1700u32.to_le_bytes());
            rom[at + 17..at + 21].copy_from_slice(&4096u32.to_le_bytes());
        }
    };
    variable(0, 4, [1700.0, 2200.0], [7, 8, 1]);
    variable(1, 4, [60.0, 60.0], [14, 15, 0]);
    variable(2, 4, [0.0, 0.0], [14, 15, 0]);
    variable(3, 5, ANY, [1, 2, 0]);
    variable(4, 6, ANY, [0, 3, 0]);
    variable(5, 3, [0.0, 105.0], [0; 3]);
    variable(6, 2, [450_000.0, 1_175_000.0], [0; 3]);
    variable(7, 5, ANY, [4, 5, 0]);
    variable(8, 5, ANY, [5, 6, 0]);
    variable(9, 5, ANY, [4, 6, 0]);
    let mut equation =
        |index: usize, head: [u8; 3], range: [f32; 2], floats: &[f32], tail: &[u8]| {
            let at = EQUATIONS + index * 24;
            rom[at..at + 3].copy_from_slice(&head);
            put(&mut rom, at + 3, &range);
            put(&mut rom, at + 11, floats);
            let tail_at = at + 11 + 4 * floats.len();
            rom[tail_at..tail_at + tail.len()].copy_from_slice(tail);
        };
    let end = 0xff;
    for unused in 0..3 {
        equation(unused, [1, 0, end], ANY, &[1.0, 0.0, 0.0], &[]);
    }
    equation(3, [3, 6, end], ANY, &[500_000.0], &[5, 4, 1]);
    equation(4, [1, 6, end], ANY, &[405.0, 0.0, 0.0], &[]);
    equation(5, [2, 0, end], ANY, &[], &[6, 7, 1]);
    equation(6, [1, 0, end], ANY, &[405.0, 0.0, 0.0], &[]);
    equation(7, [2, 0, end], ANY, &[], &[8, 9, 0]);
    equation(8, [1, 0, end], ANY, &[1900.0, 0.0, 0.0], &[]);
    equation(9, [1, 4, 10], ANY, &[-9250.0, 5.0, -0.0009], &[]);
    equation(10, [1, 5, 11], ANY, &[0.0, 6.0, -0.005], &[]);
    equation(11, [1, 6, 12], ANY, &[0.0, 0.0105, -4e-9], &[]);
    equation(12, [1, 7, 13], ANY, &[0.0, -0.001, 0.0], &[]);
    equation(13, [1, 8, 14], ANY, &[0.0, -5e-6, 0.0], &[]);
    equation(14, [1, 9, 15], ANY, &[0.0, -1e-6, 0.0], &[]);
    equation(15, [3, 6, end], ANY, &[700_000.0], &[16, 17, 2]);
    equation(16, [1, 5, end], [0.0, 0.0], &[0.0, 0.0, 0.0], &[]);
    equation(17, [1, 6, end], [-200.0, 0.0], &[-630.0, 0.0009, 0.0], &[]);
    rom
}

/// The curve with `speed` as the PMU's value of the fuse, which is variable 0, and why that is not the one of the die.
fn read_of(rom: &[u8], speed: Option<u32>) -> Option<(CardRail, Option<NoCurve>)> {
    let vb = Vbios::new(rom, 0, rom.len() as u32, 0).unwrap();
    let mut card = CardRail::BLANK;
    let why = card.read(&vb, |index| {
        assert_eq!(index, 0, "not the fuse variable");
        speed
    })?;
    Some((card, why))
}

fn card_of(rom: &[u8], speed: Option<u32>) -> Option<CardRail> {
    read_of(rom, speed).map(|(card, _)| card)
}

fn card(speed: u32) -> CardRail {
    card_of(&rom(), Some(speed)).unwrap()
}

/// From the Python evaluator of vbios-lab 0.9.5 with the same tables: the highest first step in uV over each
/// degree from 0 to 81 C. That evaluator reproduces the 14 points of stock in #534 with a fitted fuse value for each card.
#[test]
fn curve_follows_the_speed_fuse_and_the_worst_temperature() {
    for (speed, expected) in [
        (1700, [718_750, 843_750, 912_500, 0, 0, 0]),
        (1800, [687_500, 793_750, 843_750, 918_750, 975_000, 0]),
        (1949, [656_250, 737_500, 781_250, 837_500, 868_750, 0]),
        (2100, [650_000, 700_000, 743_750, 793_750, 818_750, 918_750]),
        (2200, [650_000, 693_750, 725_000, 775_000, 806_250, 900_000]),
    ] {
        let card = card(speed);
        assert_eq!(u32::from(card.speed), speed);
        let curve = [120, 160, 172, 184, 190, 204].map(|ndiv| card.curve_uv(ndiv).unwrap_or(0));
        assert_eq!(curve, expected, "{speed}");
    }
}

/// The curve for the log is then the one of the VBIOS default, or of the end of the range.
#[test]
fn a_fuse_that_can_not_be_used_is_not_the_one_of_this_die() {
    use NoCurve::{FuseNotRead, FuseOutOfRange};
    for (speed, logged, why) in [
        // No answer, and a blank fuse.
        (None, 1700, Some(FuseNotRead)),
        (Some(0), 1700, Some(FuseNotRead)),
        (Some(1), 1700, Some(FuseOutOfRange)),
        (Some(1699), 1700, Some(FuseOutOfRange)),
        (Some(1700), 1700, None),
        (Some(2200), 2200, None),
        (Some(2201), 2200, Some(FuseOutOfRange)),
        (Some(0xffff), 2200, Some(FuseOutOfRange)),
        (Some(u32::MAX), 2200, Some(FuseOutOfRange)),
    ] {
        let same = (card(logged), why);
        assert_eq!(read_of(&rom(), speed), Some(same), "{speed:x?}");
    }
    // Limits with a fraction, as on real cards: 1716.78 is the lowest one there, and the PMU gives whole numbers.
    let mut rom = rom();
    put(&mut rom, VFE + 7 + 1, &[1700.78, 2199.5]);
    for (speed, why) in [
        (1699, Some(FuseOutOfRange)),
        (1700, None),
        (2199, None),
        (2200, Some(FuseOutOfRange)),
    ] {
        assert_eq!(read_of(&rom, Some(speed)).unwrap().1, why, "{speed}");
    }
}

#[test]
fn swapped_or_unknown_tables_are_noticed() {
    let changed = |at: usize, value: u8| {
        let mut rom = rom();
        assert_ne!(rom[at], value);
        rom[at] = value;
        card_of(&rom, Some(1949))
    };
    let equation = |index: usize| EQUATIONS + index * 24;
    let variable = |index: usize| VFE + 7 + index * 25;
    let good = Some(card(1949));
    // Voltage x temperature in the place of voltage x speed, a constant in the place of the temperature, min for max.
    for (at, value) in [
        (equation(14) + 1, 8),
        (equation(10) + 1, 1),
        (equation(5) + 13, 0),
    ] {
        let other = changed(at, value);
        assert!(other.is_some() && other != good, "{at:#x}");
    }
    for (at, value) in [
        (equation(17) + 2, 9),         // the chain never ends
        (equation(9) + 2, 18),         // an equation after the last one
        (equation(9), 4),              // an equation type that is not known
        (equation(3) + 17, 3),         // a compare that is not known
        (variable(0) + 12, 2),         // a signed fuse
        (variable(3) + 9, 3),          // a variable of itself
        (variable(5) + 8, 0xc2),       // a temperature range from 0 to -105
        (clocks::PROG + 8 + 25, 0xff), // the GPC program names no equation
        (clocks::DOMAIN + 7, 2),       // a GPC domain without its own programs
        (equation(17) + 6, 0x43),      // an equation range from 200 to 0
        (VFE + 2, 22),                 // variables without a fuse scale
    ] {
        assert_eq!(changed(at, value), None, "{at:#x}");
    }
}

/// Limits above the largest number of the calculation have the same value there. Their order still counts.
#[test]
fn an_upside_down_range_of_large_or_equal_limits_is_noticed() {
    // The ranges of the temperature x voltage variable and of the equation of the guard.
    for at in [VFE + 7 + 8 * 25 + 1, EQUATIONS + 3 * 24 + 3] {
        for (range, good) in [
            ([f32::MIN, 3e10], true),
            ([-3e10, 2e10], true),
            ([3e10, 2e10], false),
            ([-2e10, -3e10], false),
            ([f32::MAX, f32::MIN], false),
            ([3e10, 3e10], true),
            ([0.0, -0.0], true),
            ([-0.0, 0.0], true),
            ([1e-9, 0.0], false),
        ] {
            let mut rom = rom();
            put(&mut rom, at, &range);
            let card = card_of(&rom, Some(1949));
            assert_eq!(card.is_some(), good, "{at:#x} {range:?}");
        }
    }
}

/// Two programs use the same clock source. The one of the GPC domain counts, not the first one.
#[test]
fn the_curve_is_the_one_of_the_gpc_domain() {
    use clocks::{DOMAIN, PROG};
    let mut rom = rom();
    let good = card(1949);
    rom.copy_within(PROG + 8..PROG + 8 + 5 * 27, PROG + 8 + 27);
    rom[PROG + 8 + 25] = 4;
    for domain in [0, 2, 7] {
        let row = DOMAIN + 7 + 9 * domain;
        rom[row + 1] += 1;
        rom[row + 2] += 1;
    }
    assert_eq!(card_of(&rom, Some(1949)), Some(good));
}

/// A curve that is low at one temperature only, 40 C.
#[test]
fn each_degree_counts() {
    let mut rom = rom();
    let at = EQUATIONS + 8 * 24;
    rom.copy_within(at..at + 24, EQUATIONS + 2 * 24);
    rom[at..at + 2].copy_from_slice(&[3, 5]);
    put(&mut rom, at + 11, &[40.0]);
    rom[at + 15..at + 18].copy_from_slice(&[4, 2, 0]);
    let low = card_of(&rom, Some(1949)).unwrap();
    assert_eq!((low.curve_uv(54), low.curve_uv(120)), (Some(650_000), None));
    put(&mut rom, at + 11, &[82.0]);
    assert_eq!(card_of(&rom, Some(1949)), Some(card(1949)));
}

/// Each equation asks for the next one two times.
#[test]
fn tables_with_too_much_work_are_refused() {
    let mut rom = rom();
    for index in 10..18 {
        let at = EQUATIONS + index * 24;
        let next = if index < 17 { index as u8 + 1 } else { 0 };
        rom[at] = 2;
        rom[at + 2] = 0xff;
        rom[at + 11..at + 14].copy_from_slice(&[next, next, 1]);
        put(&mut rom, at + 3, &[f32::MIN, f32::MAX]);
    }
    for (first, used) in [(17, true), (12, true), (11, false)] {
        rom[clocks::PROG + 8 + 25] = first;
        assert_eq!(card_of(&rom, Some(1949)).is_some(), used, "{first}");
    }
}

const AUTO: u32 = AUTO_VBIOS_GPC_NDIV as u32;

fn request(speed: u32) -> CardRequest {
    CardRequest {
        card: Some(card(speed)),
        ..CardRequest::NONE
    }
}

const UNLOCKED: LockedGpcRange = LockedGpcRange::UNLOCKED;

/// `nvidia-smi -lgc min,max`
fn lgc(min_mhz: u32, max_mhz: u32) -> LockedGpcRange {
    LockedGpcRange {
        min_khz: Some(min_mhz * 1000),
        max_khz: Some(max_mhz * 1000),
    }
}

/// The NDIV that the parameter gives, as `effective_v100_p0_gpc_ndiv` of the kernel has it for these cards.
fn base(parameter: u32) -> u16 {
    match parameter {
        AUTO => AUTO_OPEN_LOOP_MAX_GPC_NDIV,
        0..=204 => parameter as u16,
        _ => 0,
    }
}

/// One tick with nothing set yet.
fn ask(request: &mut CardRequest, parameter: u32, range: LockedGpcRange, max_uv: u32) -> CardTick {
    request.update(parameter, base(parameter), range, max_uv, (0, None))
}

/// The line for a request, in a tick in which the rail can follow and nothing else holds the clock down.
fn line(request: &mut CardRequest, running: u16) -> Option<Lowered> {
    request.take_lowered(running, RailControl::Works, false)
}

fn lowered(asked_khz: (u32, u32), wanted: u16, highest: u16) -> Option<Lowered> {
    Some(Lowered {
        reason: LoweredReason::Limit,
        asked_khz,
        wanted,
        highest,
    })
}

#[test]
fn a_card_runs_what_its_curve_and_the_margin_allow() {
    for (speed, highest) in [
        (1700, 181),
        (1800, 191),
        (1949, 202),
        (2100, 204),
        (2200, 204),
    ] {
        assert_eq!(card(speed).max_ndiv(MAX_SAFE_VOLT_UV), highest, "{speed}");
    }
    // A lower limit of the VBIOS lowers the clock further: 1949 needs 868.75 + 43.75 mV for NDIV 190.
    assert_eq!(card(1949).max_ndiv(912_500), 190);
    assert_eq!(card(1949).max_ndiv(912_499), 189);
}

/// What master 0ba5bef1f sets for a request: NDIV and uV, from the table in the comment of `target_volt_uv_for_ndiv`
/// and, for 184, its line between 172 and 190, rounded to 6.25 mV.
const MASTER: [(u16, u32); 4] = [
    (172, 750_000),
    (184, 806_250),
    (190, 837_500),
    (204, 900_000),
];

/// Each way in which the real speed fuse of the die is missing gives the clock and the rail of master, and one reason.
#[test]
fn without_the_fuse_of_the_die_a_request_runs_as_on_every_card() {
    let rom = rom();
    let good = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let cut = Vbios::new(&rom[..VFE + 2], 0, VFE as u32 + 2, 0).unwrap();
    for (vb, fuse, why) in [
        (&good, None, NoCurve::FuseNotRead),
        (&good, Some(0), NoCurve::FuseNotRead),
        (&good, Some(1500), NoCurve::FuseOutOfRange),
        (&good, Some(60_000), NoCurve::FuseOutOfRange),
        (&cut, Some(1949), NoCurve::Tables),
    ] {
        for (ndiv, uv) in MASTER {
            assert_eq!(target_volt_uv_for_ndiv(ndiv), uv);
            // Also in the place of the value of an earlier start.
            let mut request = request(1949);
            let logged = request.read_card(vb, |_| fuse);
            assert_eq!(logged.is_some(), why != NoCurve::Tables);
            // A fuse that can't be used is reported at once. Unknown tables wait for a request.
            if why != NoCurve::Tables {
                assert_eq!(request.take_no_curve(), Some(why));
                request.read_card(vb, |_| fuse);
            } else {
                assert_eq!(
                    request.take_no_curve(),
                    None,
                    "nobody has asked for a clock"
                );
            }
            let start = request.startup(ndiv.into(), ndiv, (ndiv, uv), (650_000, 1_050_000));
            assert_eq!(start, (ndiv, uv), "{fuse:?}");
            let applied = (ndiv, Some(uv));
            let tick = request.update(ndiv.into(), ndiv, UNLOCKED, 1_050_000, applied);
            assert_eq!((tick.ndiv, tick.raise), (ndiv, false));
            assert_eq!(request.raise_to_need(ndiv, uv, 1_050_000), Some(uv));
            assert_eq!(line(&mut request, ndiv), None);
            assert_eq!(request.take_no_curve(), Some(why));
            assert_eq!(request.take_no_curve(), None, "one line for each start");
        }
    }
}

/// Two GPUs, and one GPU that starts twice: each start counts only its own fuse.
#[test]
fn each_gpu_and_each_start_has_its_own_fuse() {
    let rom = rom();
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let limits = (650_000, MAX_SAFE_VOLT_UV);
    let (mut first, mut second) = (CardRequest::NONE, CardRequest::NONE);
    assert_eq!(
        first.read_card(&vb, |_| Some(1949)),
        Some([1949, 781_250, 0])
    );
    assert_eq!(second.read_card(&vb, |_| None), Some([1700, 912_500, 0]));
    let start = |request: &mut CardRequest| request.startup(190, 190, (190, 837_500), limits);
    assert_eq!(start(&mut first), (190, 868_750 + 43_750));
    assert_eq!(start(&mut second), (190, 837_500));
    assert_eq!(first.take_no_curve(), None);
    // The first GPU starts again and its PMU doesn't answer, the second one now has a value.
    first = CardRequest::NONE;
    first.read_card(&vb, |_| None);
    second = CardRequest::NONE;
    second.read_card(&vb, |_| Some(1949));
    assert_eq!(start(&mut first), (190, 837_500));
    assert_eq!(start(&mut second), (190, 868_750 + 43_750));
    assert_eq!(first.take_no_curve(), Some(NoCurve::FuseNotRead));
    assert_eq!(second.take_no_curve(), None);
}

/// For each die and each clock: never less than master's rail for the clock that runs.
#[test]
fn the_rail_is_never_below_the_one_of_master() {
    for speed in (1700..=2200).step_by(50) {
        let (card, mut request) = (card(speed), request(speed));
        for ndiv in MIN_SAFE_GPC_NDIV + 1..=MAX_SAFE_GPC_NDIV {
            let master_uv = target_volt_uv_for_ndiv(ndiv);
            let limits = (650_000, MAX_SAFE_VOLT_UV);
            let (runs, uv) = request.startup(ndiv.into(), ndiv, (ndiv, master_uv), limits);
            assert!(runs <= ndiv && uv >= master_uv, "{speed} {ndiv}");
            let need = card.curve_uv(runs).unwrap() + 43_750;
            assert!(uv >= need, "{speed} {ndiv}");
            assert!(
                runs == ndiv
                    || card
                        .curve_uv(runs + 1)
                        .is_none_or(|uv| uv + 43_750 > MAX_SAFE_VOLT_UV)
            );
            let rail = request.raise_to_need(runs, target_volt_uv_for_ndiv(runs), limits.1);
            assert!(rail.is_some_and(|uv| uv >= target_volt_uv_for_ndiv(runs)));
        }
    }
}

/// The clocks up to the automatic one, 1290 MHz, are all that runs without a request.
#[test]
fn without_a_request_no_clock_and_no_voltage_changes() {
    for speed in [1700, 1949, 2200] {
        for max_uv in [800_000, 950_000, MAX_SAFE_VOLT_UV] {
            // Automatic with no range, an upper limit only, or a minimum that the boot clock meets; a parameter
            // of 0; one that the driver does not take.
            for (parameter, range) in [
                (AUTO, UNLOCKED),
                (AUTO, lgc(0, 1200)),
                (AUTO, lgc(300, 1530)),
                (AUTO, lgc(555, 1530)),
                (0, UNLOCKED),
                (205, UNLOCKED),
            ] {
                let mut request = self::request(speed);
                // Also after a request that ended.
                ask(&mut request, 204, UNLOCKED, max_uv);
                let lock = range.to_ndiv_lock();
                for ndiv in 0..=AUTO_OPEN_LOOP_MAX_GPC_NDIV {
                    let set = (ndiv, Some(MIN_SAFE_VOLT_UV));
                    let tick = request.update(parameter, base(parameter), range, max_uv, set);
                    let same = CardTick {
                        lock,
                        ndiv: lock.clamp_active_ndiv(base(parameter)),
                        raise: false,
                    };
                    assert_eq!(tick, same);
                    for rail in [RailControl::Works, RailControl::NotLoaded] {
                        assert_eq!(request.take_lowered(ndiv, rail, false), None);
                    }
                    assert_eq!(request.volt_uv(ndiv), 0);
                    for uv in [0, 750_000, 900_000] {
                        let start = request.startup(
                            parameter,
                            base(parameter),
                            (ndiv, uv),
                            (825_000, max_uv),
                        );
                        assert_eq!(start, (ndiv, uv));
                        assert_eq!(request.raise_to_need(ndiv, uv, max_uv), Some(uv));
                        let line = target_volt_uv_for_ndiv(ndiv);
                        assert_eq!(request.may_drop_to(uv, ndiv, 700_000), uv >= line);
                    }
                }
            }
        }
    }
    // A card whose tables are not known, or whose voltage is fixed, keeps today's clock and voltage for a request.
    let mut fixed = request(1700);
    fixed.forget_card(None);
    for mut unknown in [CardRequest::NONE, fixed] {
        let range = lgc(1425, 1530);
        let tick = ask(&mut unknown, 204, range, 950_000);
        assert_eq!((tick.lock, tick.ndiv), (range.to_ndiv_lock(), 204));
        assert_eq!(line(&mut unknown, 204), None);
        let start = unknown.startup(204, 204, (204, 900_000), (650_000, 950_000));
        assert_eq!((start, unknown.volt_uv(204)), ((204, 900_000), 0));
    }
}

#[test]
fn a_request_gets_the_rail_of_the_card_or_a_clock_that_it_can_run() {
    let start = |speed: u32, parameter: u16, today_uv: u32| {
        let mut request = self::request(speed);
        let today = (parameter, today_uv);
        let limits_uv = (MIN_SAFE_VOLT_UV, MAX_SAFE_VOLT_UV);
        let start = request.startup(parameter.into(), parameter, today, limits_uv);
        (start, line(&mut request, start.0))
    };
    // Never below the line that every card has (`target_volt_uv_for_ndiv`), which wins for the fast die.
    let fixed_line = target_volt_uv_for_ndiv;
    let lowered_190 = lowered((1_425_000, 1_425_000), 190, 181);
    assert_eq!(start(1700, 172, 0), ((172, 912_500 + 43_750), None));
    assert_eq!(
        start(1700, 190, fixed_line(190)),
        ((181, 1_043_750), lowered_190)
    );
    assert_eq!(
        start(1949, 190, fixed_line(190)),
        ((190, 868_750 + 43_750), None)
    );
    assert_eq!(
        start(2200, 172, 0),
        ((172, fixed_line(172).max(725_000 + 43_750)), None)
    );
    assert!(fixed_line(160) > 693_750 + 43_750);
    assert_eq!(start(2200, 160, 0), ((160, fixed_line(160)), None));
    assert_eq!(
        start(2200, 204, fixed_line(204)),
        ((204, 900_000 + 43_750), None)
    );
    // The line lowers the clock too: 900 mV at NDIV 204.
    assert_eq!(card(2200).max_ndiv(fixed_line(204) + 43_750), 204);
    let mut fast = CardRail::BLANK;
    fast.reach = [u8::MAX; POINTS];
    assert_eq!(fast.max_ndiv(fixed_line(204)), 204);
    assert_eq!(fast.max_ndiv(fixed_line(204) - 1), 203);
}

/// What the PMU does with a voltage command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pmu {
    Answers,
    /// It does not answer, also not to a question.
    Silent,
    /// It does not answer a `VOLT_SET_VOLTAGE`. The rail makes this step or not.
    LosesSet(bool),
}

const SECOND: u64 = 1_000_000_000;

/// The clock and the rail of one GPU, moved by the same calls in the same order as the governor tick of
/// `pmu_bringup.rs` does it.
#[derive(Clone, Debug)]
struct Gpu {
    request: CardRequest,
    parameter: u32,
    range: LockedGpcRange,
    max_uv: u32,
    applied: u16,
    target: u16,
    running: u16,
    /// The rail as it is, and as the driver knows it.
    rail_uv: u32,
    live_uv: Option<u32>,
    pmu: Pmu,
    pacing: pmu_volt::VoltAskPacing,
    now_ns: u64,
    /// Rounds of requests to the PMU, and clock writes of the 1 Hz retune.
    asked: u32,
    written: u32,
    pending_drop: Option<u32>,
    dirty: bool,
    idle: bool,
    idle_ndiv: u16,
    idle_uv: u32,
    wake_cap: u16,
    power_cap: u16,
    thermal_cap: u16,
}

impl Gpu {
    fn start(card: Option<CardRail>, parameter: u32, max_uv: u32) -> Self {
        let mut request = CardRequest {
            card,
            ..CardRequest::NONE
        };
        let base = base(parameter);
        let today = pmu_volt::max_ndiv_for_volt_ceiling(base, max_uv).unwrap();
        let (running, uv) =
            request.startup(parameter, base, (today, 0), (MIN_SAFE_VOLT_UV, max_uv));
        let rail_uv = uv.max(target_volt_uv_for_ndiv(running));
        Self {
            request,
            parameter,
            range: UNLOCKED,
            max_uv,
            applied: running,
            target: running,
            running,
            rail_uv,
            live_uv: Some(rail_uv),
            pmu: Pmu::Answers,
            pacing: pmu_volt::VoltAskPacing::new(),
            now_ns: 0,
            asked: 0,
            written: 0,
            pending_drop: None,
            dirty: false,
            idle: false,
            idle_ndiv: 40,
            idle_uv: MIN_SAFE_VOLT_UV,
            wake_cap: u16::MAX,
            power_cap: u16::MAX,
            thermal_cap: u16::MAX,
        }
    }

    /// Moves the rail. A step down never goes below the curve of the clock that runs, if somebody asked for it.
    fn move_rail(&mut self, uv: u32) {
        let asked_for = self.request.wanted != 0 || self.running > AUTO_OPEN_LOOP_MAX_GPC_NDIV;
        if let Some(card) = self.request.card.filter(|_| asked_for && uv < self.rail_uv) {
            let need = card.curve_uv(self.running.max(MIN_SAFE_GPC_NDIV));
            assert!(need.is_some_and(|need| need <= uv), "{uv} {self:?}");
        }
        self.rail_uv = uv;
    }

    /// `runtime_pmu_volt_step_dir`: a raise never lowers the rail, and a drop never raises it.
    fn step(&mut self, target_uv: u32, raise: bool) {
        assert!(self.live_uv.is_none_or(|uv| uv == self.rail_uv));
        if !self.pacing.due(self.now_ns) {
            return;
        }
        self.asked += 1;
        let target_uv = match raise {
            true => target_uv.max(self.rail_uv),
            false => target_uv.min(self.rail_uv),
        };
        match self.pmu {
            Pmu::Answers => {
                self.move_rail(target_uv);
                self.live_uv = Some(target_uv);
            }
            Pmu::LosesSet(moves) if target_uv != self.rail_uv => {
                if moves {
                    self.move_rail(pmu_volt::next_volt_step_uv(self.rail_uv, target_uv));
                }
                self.live_uv = None;
            }
            Pmu::LosesSet(_) => self.live_uv = Some(target_uv),
            Pmu::Silent => {}
        }
        let answered = self.pmu == Pmu::Answers || self.live_uv == Some(target_uv);
        if !answered {
            self.now_ns += 4 * SECOND;
        }
        self.pacing.record(self.now_ns, answered);
    }

    /// `runtime_pmu_volt_ensure_for_ndiv`
    fn ensure(&mut self, ndiv: u16) -> bool {
        let Some(need) = self.rail_for(ndiv) else {
            return false;
        };
        if self.live_uv.is_none_or(|uv| need > uv) {
            self.step(need, true);
        }
        self.live_uv.is_some_and(|uv| uv >= need)
    }

    /// `wake_pwm_fallback_cap` for a rail that the PMU did not confirm.
    fn unconfirmed_cap(&self) -> u16 {
        use crate::gpu::gv100_p0_boost::{BOOT_VOLT_MAX_GPC_NDIV, V100_BOOT_RAIL_UV};
        if self.rail_uv - pmu_volt::MAX_VOLT_STEP_UV >= V100_BOOT_RAIL_UV {
            BOOT_VOLT_MAX_GPC_NDIV
        } else {
            MIN_SAFE_GPC_NDIV
        }
    }

    /// `rail_supports_ndiv`
    fn supports(&self, ndiv: u16, card_uv: u32) -> bool {
        self.live_uv
            .is_some_and(|uv| uv >= target_volt_uv_for_ndiv(ndiv).max(card_uv))
    }

    /// The write of the 1 Hz retune.
    fn retune(&mut self, ndiv: u16) {
        let applied = (self.applied, self.live_uv);
        if self.request.retune_sets_rail(ndiv, applied) && !self.ensure(ndiv) {
            let cap = self.unconfirmed_cap();
            if ndiv > cap {
                self.dirty = true;
                return;
            }
            if cap <= MIN_SAFE_GPC_NDIV {
                self.wake_cap = self.wake_cap.min(cap);
            }
        }
        self.written += 1;
        (self.applied, self.running, self.dirty) = (ndiv, ndiv, false);
        // `waiting_volt_drop`: a later step takes the rail down with the clock.
        self.pending_drop = self
            .rail_for(ndiv)
            .filter(|&uv| self.live_uv.is_none_or(|live| uv < live));
    }

    /// `card_rail_uv_for_ndiv`
    fn rail_for(&self, ndiv: u16) -> Option<u32> {
        let uv = required_volt_uv_for_ndiv(ndiv, MIN_SAFE_VOLT_UV, self.max_uv)?;
        self.request.raise_to_need(ndiv, uv, self.max_uv)
    }

    /// `slow`: the 1 Hz tick. `busy`: work wakes the GPU, or none has run for a while. `cools`: the thermal guard
    /// ends its limit.
    fn tick(&mut self, slow: bool, busy: bool, cools: bool) {
        use crate::gpu::gv100_p0_boost::{clamp_p0_gpc_ndiv_for_volt_cap, BOOT_VOLT_MAX_GPC_NDIV};
        self.now_ns += if slow { SECOND } else { SECOND / 5 };
        let set = (self.applied, self.live_uv);
        let base = base(self.parameter);
        let CardTick { lock, ndiv, raise } =
            self.request
                .update(self.parameter, base, self.range, self.max_uv, set);
        self.dirty |= raise && self.pacing.due(self.now_ns);
        let max_uv = self.max_uv;
        let by_line = |ndiv| pmu_volt::max_ndiv_for_volt_ceiling(ndiv, max_uv).unwrap();
        if slow && !self.idle {
            let full = by_line(ndiv).min(self.power_cap).min(self.thermal_cap);
            if self.wake_cap != u16::MAX && self.ensure(full) {
                (self.wake_cap, self.dirty) = (u16::MAX, true);
            }
            self.target = by_line(ndiv).min(self.wake_cap);
            let now = self.target.min(self.power_cap).min(self.thermal_cap);
            let supported = self.supports(now, 0);
            let (now, _) = clamp_p0_gpc_ndiv_for_volt_cap(now, supported, BOOT_VOLT_MAX_GPC_NDIV);
            if now != 0 && (now != self.applied || self.dirty) {
                self.retune(now);
            }
        }
        if self.idle && (busy || lock.prevent_low_power_idle()) {
            let wake = lock.clamp_active_ndiv(self.applied.max(MIN_SAFE_GPC_NDIV));
            let mut wake = by_line(wake.min(self.power_cap).min(self.thermal_cap));
            wake = wake.min(self.wake_cap);
            let confirmed = self.ensure(wake)
                && (wake <= BOOT_VOLT_MAX_GPC_NDIV
                    || self.supports(wake, self.request.volt_uv(wake)));
            if confirmed {
                self.wake_cap = u16::MAX;
            } else {
                self.wake_cap = self.wake_cap.min(self.unconfirmed_cap());
                wake = wake.min(self.wake_cap);
                self.applied = wake;
            }
            (self.running, self.idle, self.dirty) = (wake, false, false);
            if lock.is_active() {
                self.applied = wake;
                self.target = lock.clamp_active_ndiv(self.target.max(wake));
            }
        } else if slow && !busy && !self.idle && !lock.prevent_low_power_idle() {
            let idle = lock.clamp_idle_ndiv(self.idle_ndiv, true);
            self.sleep(if idle > MIN_SAFE_GPC_NDIV {
                by_line(idle)
            } else {
                idle
            });
        }
        if self.idle {
            // `retry_pending_idle_volt_drop`
            let may_drop = self.request.volt_uv(self.running) <= self.idle_uv;
            if may_drop && self.live_uv.is_none_or(|uv| uv > self.idle_uv) {
                self.step(self.idle_uv, false);
            }
            return;
        }
        if slow {
            // The thermal guard goes back to the full clock, without a change of the rail.
            if cools {
                self.thermal_cap = u16::MAX;
            }
            let full = self.applied.min(self.wake_cap);
            // `thermal_tick_gv100_p0_on_rail`
            let line_uv = match full > AUTO_OPEN_LOOP_MAX_GPC_NDIV {
                true => target_volt_uv_for_ndiv(full),
                false => 0,
            };
            let need_uv = self.request.volt_uv(full).max(line_uv);
            let max = match need_uv > self.live_uv.unwrap_or(0) {
                true => full.min(self.running),
                false => full,
            };
            self.running = max.min(self.thermal_cap);
            self.dirty |= max < full.min(self.thermal_cap);
        }
        let target = match lock.is_active() {
            true => lock.clamp_active_ndiv(self.target),
            false => self.target,
        };
        let step = by_line(target.min(self.power_cap).min(self.thermal_cap)).min(self.wake_cap);
        if step > self.running {
            self.pending_drop = None;
            let mut raised = self.ensure(step);
            if !raised {
                let cap = self.wake_cap.min(self.unconfirmed_cap());
                raised = step <= cap;
                if raised && cap <= MIN_SAFE_GPC_NDIV {
                    self.wake_cap = cap;
                }
            }
            let card_uv = self.request.volt_uv(step);
            if raised && (step <= BOOT_VOLT_MAX_GPC_NDIV || self.supports(step, card_uv)) {
                self.running = step;
            }
            // Without the rail the old clock stays, and only a write that failed is made again.
            self.written += u32::from(self.dirty && self.running != step);
            (self.applied, self.dirty) = (self.running, false);
        } else if step != 0 && step < self.running {
            (self.applied, self.running, self.dirty) = (step, step, false);
            let uv = self.rail_for(step);
            if let Some(uv) = uv.filter(|&uv| self.live_uv.is_some_and(|live| uv < live)) {
                self.step(uv, false);
                self.pending_drop = self.live_uv.is_none_or(|live| live > uv).then_some(uv);
            }
        } else if let Some(uv) = self.pending_drop {
            if self.request.may_drop_to(uv, self.running, MIN_SAFE_VOLT_UV)
                && self.live_uv.is_none_or(|live| live > uv)
            {
                self.step(uv, false);
            } else {
                self.pending_drop = None;
            }
        }
    }

    /// The step to the idle clock. Above 555 MHz the rail comes first if it is too low.
    fn sleep(&mut self, ndiv: u16) {
        self.idle_uv = MIN_SAFE_VOLT_UV;
        if ndiv > MIN_SAFE_GPC_NDIV {
            let need = self.request.volt_uv(ndiv);
            self.idle_uv = need.min(self.max_uv).max(target_volt_uv_for_ndiv(ndiv));
            if self.live_uv.is_none_or(|uv| self.idle_uv.max(need) > uv) && !self.ensure(ndiv) {
                self.dirty = true;
                return;
            }
        }
        (self.running, self.idle) = (ndiv, true);
    }
}

/// Parameter writes, ranges, idle, wake, power and thermal limits in any order: no clock above the automatic one
/// runs with a rail below the card's curve, also when the PMU does not answer. Without a request the card is as one
/// whose curve is not known.
#[test]
fn no_order_of_events_runs_a_requested_clock_below_the_curve() {
    let ranges = [
        UNLOCKED,
        lgc(300, 1200),
        lgc(1200, 1200),
        lgc(1425, 1425),
        lgc(1600, 1600),
        lgc(750, 1530),
    ];
    let mut seed = 1u32;
    let mut pick = move |count: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as usize % count
    };
    let cards = [1700, 1949, 2200].map(card);
    let mut above = [0; 3];
    for run in 0..3_000 {
        let asks = run % 4 != 0;
        let parameters: &[u32] = if asks {
            &[AUTO, 0, 205, 160, 172, 181, 190, 204]
        } else {
            &[AUTO]
        };
        let ranges = if asks { &ranges[..] } else { &ranges[..2] };
        let max_uv = [900_000, 950_000, MAX_SAFE_VOLT_UV][pick(3)];
        let card = cards[run % 3];
        let mut gpu = Gpu::start(Some(card), parameters[pick(parameters.len())], max_uv);
        // An idle clock above the automatic one counts as asked for.
        gpu.idle_ndiv = [40, 40, 120, 172, if asks { 180 } else { 74 }][pick(5)];
        let mut unknown = Gpu::start(None, gpu.parameter, max_uv);
        unknown.idle_ndiv = gpu.idle_ndiv;
        for step in 0..60 {
            let event = pick(12);
            let (parameter, range) = (
                parameters[pick(parameters.len())],
                ranges[pick(ranges.len())],
            );
            let (power_cap, thermal_cap) =
                ([u16::MAX, 186, 178, 150][pick(4)], [180, 160][pick(2)]);
            let (busy, cools) = (pick(4) != 0, pick(2) != 0);
            let pmu = [
                Pmu::Answers,
                Pmu::Answers,
                Pmu::Answers,
                Pmu::Answers,
                Pmu::Silent,
                Pmu::LosesSet(false),
                Pmu::LosesSet(true),
            ][pick(7)];
            for gpu in [&mut gpu, &mut unknown] {
                gpu.pmu = pmu;
                match event {
                    0 | 1 => gpu.parameter = parameter,
                    2 => gpu.range = range,
                    3 => gpu.power_cap = power_cap,
                    4 => gpu.thermal_cap = thermal_cap,
                    _ => gpu.tick(event > 8, busy, cools),
                }
            }
            if gpu.running > AUTO_OPEN_LOOP_MAX_GPC_NDIV {
                above[run % 3] += 1;
                let need = card.curve_uv(gpu.running);
                assert!(
                    need.is_some_and(|uv| uv <= gpu.rail_uv),
                    "{run} {step} {gpu:?}"
                );
            }
            if !asks {
                let state = |gpu: &Gpu| {
                    let rail = (gpu.rail_uv, gpu.live_uv, gpu.asked);
                    (gpu.running, gpu.applied, rail, gpu.dirty, gpu.written)
                };
                assert_eq!(state(&gpu), state(&unknown), "{run} {step}");
            }
        }
    }
    assert!(above.iter().all(|&steps| steps > 1_000), "{above:?}");
}

/// The example of the review: start with 190, idle, write 511, work. The wake takes the old clock.
#[test]
fn a_request_that_ended_keeps_the_rail_while_its_clock_runs() {
    let need = card(1949).curve_uv(190).unwrap() + FIXED_CLOCK_MARGIN_UV;
    assert!(need > target_volt_uv_for_ndiv(190));
    for parameter in [AUTO, 0, 205] {
        let mut gpu = Gpu::start(Some(card(1949)), 190, MAX_SAFE_VOLT_UV);
        assert_eq!((gpu.running, gpu.rail_uv), (190, need));
        gpu.tick(true, false, false);
        assert_eq!((gpu.running, gpu.rail_uv), (40, MIN_SAFE_VOLT_UV));
        gpu.parameter = parameter;
        gpu.tick(false, true, false);
        assert_eq!((gpu.running, gpu.rail_uv), (190, need), "{parameter}");
        // A step of the power limit before the next 1 Hz tick.
        gpu.power_cap = 186;
        gpu.tick(false, true, false);
        let need = card(1949).curve_uv(186).unwrap() + FIXED_CLOCK_MARGIN_UV;
        assert_eq!((gpu.running, gpu.rail_uv), (186, need), "{parameter}");
    }
}

#[test]
fn a_clock_that_runs_already_gets_the_rail_when_somebody_asks_for_it() {
    let mut gpu = Gpu::start(Some(card(1700)), AUTO, MAX_SAFE_VOLT_UV);
    assert_eq!((gpu.running, gpu.rail_uv), (172, 750_000));
    gpu.parameter = 172;
    gpu.tick(false, true, false);
    assert!(gpu.dirty);
    gpu.tick(true, true, false);
    assert_eq!((gpu.running, gpu.rail_uv), (172, 912_500 + 43_750));
    gpu.tick(true, true, false);
    assert!(!gpu.dirty);
}

/// The rail in uV that the die with speed fuse 1949 gets, from the first steps of its curve in
/// `curve_follows_the_speed_fuse_and_the_worst_temperature` plus the margin of 43.75 mV.
const RAIL_1949_NDIV_160: u32 = 737_500 + 43_750;
const RAIL_1949_NDIV_172: u32 = 781_250 + 43_750;
const RAIL_1949_NDIV_190: u32 = 868_750 + 43_750;

/// 1425 MHz runs, 1530 MHz is asked for and the PMU does not answer the first step up. Then 1200 MHz is asked for and
/// the PMU answers again: the clock goes down, and then the rail follows it (#2892).
#[test]
fn a_rail_that_is_not_known_goes_down_only_after_the_clock() {
    for (pmu, rail_uv) in [
        (Pmu::LosesSet(false), RAIL_1949_NDIV_190),
        (Pmu::LosesSet(true), RAIL_1949_NDIV_190 + 25_000),
    ] {
        let mut gpu = Gpu::start(Some(card(1949)), 190, MAX_SAFE_VOLT_UV);
        assert_eq!((gpu.running, gpu.rail_uv), (190, RAIL_1949_NDIV_190));
        (gpu.parameter, gpu.pmu) = (204, pmu);
        gpu.tick(true, true, false);
        assert_eq!(
            (gpu.running, gpu.rail_uv, gpu.live_uv),
            (190, rail_uv, None)
        );
        // Long enough for the next request to the PMU.
        (gpu.parameter, gpu.pmu) = (160, Pmu::Answers);
        gpu.now_ns += 2 * SECOND;
        gpu.tick(true, true, false);
        assert_eq!((gpu.running, gpu.rail_uv), (160, RAIL_1949_NDIV_160));
    }
    // The same for the step to an idle clock of 1200 MHz, for a request that ends in a wake with a lower clock than
    // the idle clock, and for a lower request while the clock waits for the PMU after a wake.
    let mut gpu = Gpu::start(Some(card(1949)), 190, MAX_SAFE_VOLT_UV);
    (gpu.idle_ndiv, gpu.live_uv) = (160, None);
    gpu.tick(true, false, false);
    assert_eq!((gpu.running, gpu.rail_uv), (160, RAIL_1949_NDIV_160));

    let mut gpu = Gpu::start(Some(card(1949)), 160, MAX_SAFE_VOLT_UV);
    (gpu.idle_ndiv, gpu.running, gpu.idle) = (172, 172, true);
    (gpu.rail_uv, gpu.live_uv) = (RAIL_1949_NDIV_172, None);
    gpu.tick(false, true, false);
    assert_eq!((gpu.running, gpu.rail_uv), (160, RAIL_1949_NDIV_172));

    let mut gpu = Gpu::start(Some(card(1949)), 172, MAX_SAFE_VOLT_UV);
    (gpu.parameter, gpu.live_uv, gpu.wake_cap) = (160, None, 172);
    gpu.tick(true, true, false);
    assert_eq!((gpu.running, gpu.rail_uv), (160, RAIL_1949_NDIV_160));
    assert_eq!(gpu.wake_cap, u16::MAX);
}

#[test]
fn a_retune_raises_the_rail_first_for_a_higher_clock_or_a_rail_that_is_too_low() {
    let mut asked = request(1949);
    ask(&mut asked, 190, UNLOCKED, MAX_SAFE_VOLT_UV);
    let nobody = request(1949);
    let low = Some(RAIL_1949_NDIV_172 - 1);
    let enough = Some(RAIL_1949_NDIV_172);
    // The clock that is set and its rail; whether 1290 MHz raises the rail first: with a request, and without one,
    // which is as for a card whose curve is not known.
    for (applied, live_uv, first) in [
        (190, None, [true, false]),
        (160, None, [true, true]),
        (190, low, [true, false]),
        (190, enough, [false, false]),
        (160, enough, [true, true]),
    ] {
        let sets = |request: &CardRequest| request.retune_sets_rail(172, (applied, live_uv));
        assert_eq!(
            [sets(&asked), sets(&nobody)],
            first,
            "{applied} {live_uv:?}"
        );
    }
}

/// 1290 MHz runs at 750 mV and somebody asks for it. The PMU does not answer the first step up, then it does.
#[test]
fn a_rail_that_is_not_known_is_set_when_the_pmu_answers_again() {
    for (parameter, need) in [(172, RAIL_1949_NDIV_172), (160, RAIL_1949_NDIV_160)] {
        for (moves, rail_uv) in [(false, 750_000), (true, 775_000)] {
            let mut gpu = Gpu::start(Some(card(1949)), AUTO, MAX_SAFE_VOLT_UV);
            assert_eq!((gpu.running, gpu.rail_uv), (172, 750_000));
            (gpu.parameter, gpu.pmu) = (parameter, Pmu::LosesSet(moves));
            gpu.tick(true, true, false);
            assert_eq!((gpu.running, gpu.rail_uv), (parameter as u16, rail_uv));
            assert_eq!(gpu.live_uv, None);
            gpu.pmu = Pmu::Answers;
            for _ in 0..3 {
                gpu.tick(true, true, false);
            }
            assert_eq!((gpu.running, gpu.rail_uv), (parameter as u16, need));
            // Nothing is left to do.
            let done = (gpu.asked, gpu.written);
            for _ in 0..50 {
                gpu.tick(true, true, false);
            }
            assert_eq!((gpu.asked, gpu.written, gpu.dirty), (done.0, done.1, false));
        }
    }
}

/// While the PMU stays silent, a try and its clock write come at the pace of `VoltAskPacing`: 1, 2, 4, 8, 16 and then
/// each 32 s, with 4 s for each try. Without a request nothing is tried.
#[test]
fn a_silent_pmu_is_not_asked_all_the_time() {
    for (parameter, most) in [(160, 26), (172, 26), (AUTO, 0)] {
        let mut gpu = Gpu::start(Some(card(1949)), parameter, MAX_SAFE_VOLT_UV);
        (gpu.live_uv, gpu.pmu) = (None, Pmu::Silent);
        let end_ns = 720 * SECOND;
        while gpu.now_ns < end_ns {
            for slow in [true, false, false, false, false] {
                gpu.tick(slow, true, false);
            }
        }
        assert!(gpu.asked <= most, "{parameter}: {}", gpu.asked);
        assert_eq!(gpu.asked, gpu.written, "{parameter}");
        assert_eq!(gpu.asked != 0, parameter != AUTO);
    }
}

/// The power limit held 1200 MHz and ends, and the PMU never answers again: the clock that runs is not written in
/// every tick. A write that has to be made again is still made.
#[test]
fn a_silent_pmu_gets_no_clock_write_in_every_tick() {
    let mut gpu = Gpu::start(Some(card(1949)), 190, MAX_SAFE_VOLT_UV);
    gpu.power_cap = 160;
    gpu.tick(false, true, false);
    assert_eq!((gpu.running, gpu.rail_uv), (160, RAIL_1949_NDIV_160));
    (gpu.power_cap, gpu.pmu) = (u16::MAX, Pmu::Silent);
    let end_ns = gpu.now_ns + 720 * SECOND;
    while gpu.now_ns < end_ns {
        for slow in [true, false, false, false, false] {
            gpu.tick(slow, true, false);
        }
    }
    // As far as the rail that is still up allows it for sure.
    assert_eq!(gpu.running, AUTO_OPEN_LOOP_MAX_GPC_NDIV);
    assert!(
        gpu.asked <= 26 && gpu.written <= 26,
        "{} {}",
        gpu.asked,
        gpu.written
    );
    let written = gpu.written;
    gpu.dirty = true;
    gpu.tick(false, true, false);
    assert_eq!((gpu.written, gpu.dirty), (written + 1, false));
}

/// The idle clock is 1290 MHz and the drop of the rail got no answer. Then somebody asks for that clock: the drop is
/// not tried again.
#[test]
fn a_late_idle_drop_does_not_take_the_rail_of_a_new_request() {
    for (parameter, rail_uv) in [(AUTO, 750_000), (172, RAIL_1949_NDIV_190)] {
        let mut gpu = Gpu::start(Some(card(1949)), 190, MAX_SAFE_VOLT_UV);
        (gpu.parameter, gpu.idle_ndiv) = (AUTO, 172);
        // The request ends without an answer from the PMU, and the card goes idle.
        gpu.pmu = Pmu::LosesSet(false);
        gpu.tick(true, false, false);
        assert_eq!(
            (gpu.running, gpu.rail_uv, gpu.idle),
            (172, RAIL_1949_NDIV_190, true)
        );
        (gpu.parameter, gpu.pmu) = (parameter, Pmu::Answers);
        for _ in 0..10 {
            gpu.tick(true, false, false);
        }
        assert_eq!((gpu.running, gpu.rail_uv), (172, rail_uv), "{parameter}");
    }
}

/// `nvidia-smi`, NVML and hwmon show the clock of register `0x132a58` (`update_live_telemetry`). After a start with
/// a parameter, and after live requests, that is the clock that runs. A lowered request is reported once, with the
/// clocks as somebody typed them.
#[test]
fn the_clock_that_is_read_back_is_the_one_that_runs() {
    use crate::gpu::gv100_p0_boost::{boost_gv100_p0, tests::MockGv100, P0BoostStatus};
    const GV100: u32 = 0x1400_00a1;
    let same = |mhz: u32| (mhz * 1000, mhz * 1000);
    let mut gpu = MockGv100::new(GV100);
    let mut request = self::request(1700);
    for (parameter, range, runs_khz, report) in [
        (190, UNLOCKED, 1_357_500, lowered(same(1425), 190, 181)),
        (190, UNLOCKED, 1_357_500, None),
        (AUTO, UNLOCKED, 1_290_000, None),
        (
            AUTO,
            lgc(1530, 1530),
            1_357_500,
            lowered(same(1530), 204, 181),
        ),
        (AUTO, lgc(1530, 1530), 1_357_500, None),
        // Above the highest clock of the driver, and between two steps.
        (
            AUTO,
            lgc(1600, 1600),
            1_357_500,
            lowered(same(1600), 204, 181),
        ),
        (204, lgc(1600, 1600), 1_357_500, None),
        (
            AUTO,
            lgc(1400, 1400),
            1_357_500,
            lowered(same(1400), 187, 181),
        ),
        (
            AUTO,
            lgc(1425, 1425),
            1_357_500,
            lowered(same(1425), 190, 181),
        ),
        (AUTO, UNLOCKED, 1_290_000, None), // -rgc
        (
            AUTO,
            lgc(1425, 1425),
            1_357_500,
            lowered(same(1425), 190, 181),
        ),
        (AUTO, lgc(1350, 1350), 1_350_000, None),
        (
            AUTO,
            lgc(1425, 1530),
            1_357_500,
            lowered((1_425_000, 1_530_000), 190, 181),
        ),
        // The parameter counts where the range allows it.
        (
            198,
            lgc(1200, 1530),
            1_357_500,
            lowered(same(1485), 198, 181),
        ),
        // Automatic within the range is 1290 MHz, which this card can run.
        (AUTO, lgc(750, 1530), 1_290_000, None),
    ] {
        let tick = ask(&mut request, parameter, range, MAX_SAFE_VOLT_UV);
        let P0BoostStatus::Boosted { saved, .. } = boost_gv100_p0(&mut gpu, tick.ndiv, |_| {})
        else {
            panic!("{parameter} {range:?}");
        };
        let shown = crate::gpu::nafll_clock::decode_nafll_khz(GV100, gpu.regs[&0x13_2a58]);
        assert_eq!(shown, Some(runs_khz), "{parameter} {range:?}");
        // The boot-voltage notice names what was asked for as well, not the lowered target.
        if let Some(report) = report {
            assert_eq!(request.asked_for(tick.ndiv), report.wanted);
        }
        assert_eq!(request.asked_for(100), 100);
        let taken = line(&mut request, saved.cur_gpc_ndiv);
        assert_eq!(taken, report, "{parameter} {range:?}");
    }
}

/// `-lgc 750,1530` on a card whose limit is below what 1290 MHz needs.
#[test]
fn a_range_whose_automatic_clock_is_too_high_is_reported() {
    let mut request = self::request(1700);
    let max_uv = 900_000;
    let highest = card(1700).max_ndiv(max_uv);
    assert!((101..172).contains(&highest));
    let tick = ask(&mut request, AUTO, lgc(750, 1530), max_uv);
    assert_eq!(tick.ndiv, highest);
    let report = lowered((750_000, 1_530_000), 172, highest);
    assert_eq!(line(&mut request, highest), report);
    assert_eq!(line(&mut request, highest), None);
}

/// The power limit raises a clock in steps of 200 ms. The line names the clock at the end of that, or the one that
/// runs after 5 s.
#[test]
fn a_lowered_clock_is_reported_when_it_is_reached() {
    let mut request = self::request(1700);
    let report = lowered((1_530_000, 1_530_000), 204, 181);
    ask(&mut request, 204, UNLOCKED, MAX_SAFE_VOLT_UV);
    for running in [172, 178] {
        assert_eq!(line(&mut request, running), None);
    }
    assert_eq!(line(&mut request, 181), report);
    let other = lowered((1_425_000, 1_425_000), 190, 181);
    let ticks = |request: &mut CardRequest| {
        (0..100).find(|_| {
            ask(request, 190, UNLOCKED, MAX_SAFE_VOLT_UV);
            line(request, 160) == other
        })
    };
    assert_eq!(ticks(&mut request), Some(25));
    assert_eq!(ticks(&mut request), None);
}

const EACH_TICK_FOR_20_S: usize = 100;

/// The ticks after which a line comes, and the line, while everything stays as it is.
fn lines(
    request: &mut CardRequest,
    running: u16,
    rail: RailControl,
    limited: bool,
) -> Vec<(usize, LoweredReason)> {
    (0..EACH_TICK_FOR_20_S)
        .filter_map(|tick| {
            let line = request.take_lowered(running, rail, limited)?;
            Some((tick, line.reason))
        })
        .collect()
}

/// `-lgc` after a default start, where the voltage control of the PMU is not in use: 1290 MHz runs at the boot rail.
/// The slowest die can run 1357.5 MHz at most.
#[test]
fn the_line_names_the_rail_when_the_rail_is_the_reason() {
    use LoweredReason::{Limit, NotConfirmed, NotLoaded};
    for (mhz, wanted) in [(1350, 180), (1425, 190), (1530, 204)] {
        for (rail, reason) in [
            (RailControl::NotLoaded, NotLoaded),
            (RailControl::NotConfirmed, NotConfirmed),
        ] {
            let mut request = self::request(1700);
            ask(&mut request, AUTO, lgc(mhz, mhz), MAX_SAFE_VOLT_UV);
            assert_eq!(request.wanted, wanted);
            // The power limit or the thermal guard holds the clock: not the rail, and not the voltage limit.
            assert_eq!(lines(&mut request, 150, rail, true), []);
            assert_eq!(lines(&mut request, 172, rail, false), [(25, reason)]);
            // The rail follows at last. Only then does the voltage limit count.
            let runs = wanted.min(181);
            let more: &[_] = if wanted > 181 { &[(0, Limit)] } else { &[] };
            assert_eq!(lines(&mut request, runs, RailControl::Works, false), more);
            assert_eq!(lines(&mut request, 172, rail, false), []);
            // A new request gets its own line.
            ask(&mut request, AUTO, UNLOCKED, MAX_SAFE_VOLT_UV);
            assert_eq!(lines(&mut request, 172, rail, false), []);
            ask(&mut request, AUTO, lgc(mhz, mhz), MAX_SAFE_VOLT_UV);
            assert_eq!(lines(&mut request, 172, rail, false), [(25, reason)]);
            // The line of the boot-voltage cap has said it already.
            ask(&mut request, wanted.into(), UNLOCKED, MAX_SAFE_VOLT_UV);
            request.asked_khz = (0, 0);
            ask(&mut request, wanted.into(), UNLOCKED, MAX_SAFE_VOLT_UV);
            request.boot_cap_was_reported();
            assert_eq!(lines(&mut request, 172, rail, false), []);
        }
    }
    // The highest clock of the card runs: a command that got no answer since then is no reason.
    let mut request = self::request(1700);
    ask(&mut request, 204, UNLOCKED, MAX_SAFE_VOLT_UV);
    let line = lines(&mut request, 181, RailControl::NotConfirmed, false);
    assert_eq!(line, [(0, Limit)]);
    // The power limit holds the clock below it: no line until the clock gets there or the power limit ends.
    for (running, limited, wait) in [(181, true, 0), (172, false, 25)] {
        let mut request = self::request(1700);
        ask(&mut request, 204, UNLOCKED, MAX_SAFE_VOLT_UV);
        assert_eq!(lines(&mut request, 172, RailControl::Works, true), []);
        let line = lines(&mut request, running, RailControl::Works, limited);
        assert_eq!(line, [(wait, Limit)]);
    }
    // One command without an answer in between is no reason either. A card whose curve is not known has a line too.
    let mut request = CardRequest::NONE;
    ask(&mut request, 190, UNLOCKED, MAX_SAFE_VOLT_UV);
    for tick in 0..usize::from(REPORT_WAIT) {
        let rail = RailControl::new(true, true, tick % 20 < 10);
        assert_eq!(request.take_lowered(172, rail, false), None);
    }
    let rail = RailControl::NotLoaded;
    assert_eq!(lines(&mut request, 172, rail, false), [(25, NotLoaded)]);
    // A clock that runs as asked for has none.
    ask(&mut request, 172, UNLOCKED, MAX_SAFE_VOLT_UV);
    assert_eq!(lines(&mut request, 172, rail, false), []);
}

/// Without a curve the voltage limit, for example a fixed `v100_p0_volt_uv`, is named and does not change the lock.
#[test]
fn without_a_curve_the_line_names_the_voltage_limit() {
    let mut request = CardRequest::NONE;
    let tick = ask(&mut request, AUTO, lgc(1530, 1530), 850_000);
    assert_eq!(
        (tick.lock, tick.ndiv),
        (lgc(1530, 1530).to_ndiv_lock(), 204)
    );
    assert_eq!(
        lines(&mut request, 193, RailControl::Works, false),
        [(0, LoweredReason::Limit)]
    );
    assert_eq!(request.highest, 193);
}

/// The voltage control works and the PMU refuses the voltage: its answer resets `VoltAskPacing`, so the last command
/// does not count as failed. The clock stays low, and the log has to say so.
#[test]
fn a_voltage_that_the_pmu_refuses_has_a_line() {
    let mut request = self::request(2200);
    ask(&mut request, 204, UNLOCKED, MAX_SAFE_VOLT_UV);
    let rail = RailControl::new(true, true, false);
    let line = lines(&mut request, 184, rail, false);
    assert_eq!(line, [(25, LoweredReason::NotConfirmed)]);
    // The power limit holds the clock: no line.
    let mut request = self::request(2200);
    ask(&mut request, 204, UNLOCKED, MAX_SAFE_VOLT_UV);
    assert_eq!(lines(&mut request, 184, rail, true), []);
}

#[test]
fn the_state_of_the_voltage_control() {
    use RailControl::{NotConfirmed, NotLoaded, Works};
    for (loaded, raised, failed, control) in [
        (true, true, false, Works),
        (true, true, true, NotConfirmed),
        (true, false, false, NotConfirmed),
        (false, true, false, NotLoaded),
        (false, false, true, NotLoaded),
    ] {
        assert_eq!(RailControl::new(loaded, raised, failed), control);
    }
}

/// The start sent a voltage and did not measure the raise. The next tries are for a clock that needs more than the
/// boot rail on every card, and for one that needs more on this card. The automatic clock is not one of them.
#[test]
fn a_start_raise_is_tried_again_for_each_clock_that_needs_it() {
    let boot = Some(718_750);
    for (parameter, ndiv, live_uv, needed) in [
        (190, 190, boot, true),
        (172, 172, boot, true),
        (172, 172, None, true),
        (160, 160, boot, true),
        (172, 172, Some(RAIL_1949_NDIV_172 - 1), true),
        (172, 172, Some(RAIL_1949_NDIV_172), false),
        (AUTO, 172, boot, false),
        (AUTO, 172, None, false),
        (0, 0, None, false),
    ] {
        let mut request = self::request(1949);
        ask(&mut request, parameter, UNLOCKED, MAX_SAFE_VOLT_UV);
        let tries = |request: &CardRequest| request.needs_start_raise(ndiv, 172, live_uv);
        assert_eq!(tries(&request), needed, "{parameter} {live_uv:?}");
        // As before for a card whose curve is not known.
        request.forget_card(None);
        assert_eq!(tries(&request), ndiv > 172, "{parameter} {live_uv:?}");
    }
    // The boot rail of some cards is too low for the automatic clock.
    assert!(self::request(1949).needs_start_raise(172, 124, Some(668_750)));
}

/// Both `ClkTables::parse` and `parse_clk_prog_master_ratio` must select the same last valid BIT 'C' v2 token.
#[test]
fn card_rail_uses_last_valid_bit_c_v2_token() {
    use clocks::{DOMAIN, PROG};
    const C2: usize = 0xa00;
    const DOMAIN2: usize = 0xa40;
    const PROG2: usize = 0xac0;
    let good = card(1949);
    let mut rom = rom();
    // Build a second complete BIT 'C' v2 table set whose GPC program is index 1 (equation 3),
    // while row 0 in both tables carries the wrong equation (4 = flat 405 MHz).
    rom.copy_within(0x20..0x3c, C2);
    rom[C2 + 8..C2 + 12].copy_from_slice(&(DOMAIN2 as u32).to_le_bytes());
    rom[C2 + 12..C2 + 16].copy_from_slice(&(PROG2 as u32).to_le_bytes());
    rom.copy_within(DOMAIN..DOMAIN + 7 + 9 * 10, DOMAIN2);
    for domain in [0, 2, 7] {
        let row = DOMAIN2 + 7 + 9 * domain;
        rom[row + 1] += 1;
        rom[row + 2] += 1;
    }
    rom.copy_within(PROG..PROG + 8 + 5 * 27, PROG2);
    rom.copy_within(PROG2 + 8..PROG2 + 8 + 5 * 27, PROG2 + 8 + 27);
    rom[PROG2 + 8 + 25] = 4;
    rom[PROG + 8 + 25] = 4;
    let c1_tok = [b'C', 2, 0x1c, 0, 0x20, 0];
    let c2_tok = [b'C', 2, 0x1c, 0, C2 as u8, (C2 >> 8) as u8];
    let p_tok = [b'P', 2, 0x74, 0, 0x60, 6];
    let set_dir = |rom: &mut [u8], t0: [u8; 6], t1: [u8; 6]| {
        rom[10] = 3;
        rom[11] = rom[..11].iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
        rom[12..18].copy_from_slice(&t0);
        rom[18..24].copy_from_slice(&t1);
        rom[24..30].copy_from_slice(&p_tok);
    };
    // Two complete BIT 'C' v2 tokens: first has GPC program 0, last has GPC program 1.
    set_dir(&mut rom, c1_tok, c2_tok);
    assert_eq!(card_of(&rom, Some(1949)), Some(good));
    // A BIT 'C' v1 token before the valid v2 token must not drop the curve.
    set_dir(&mut rom, [b'C', 1, 0x10, 0, 0x20, 0], c2_tok);
    assert_eq!(card_of(&rom, Some(1949)), Some(good));
    // Trailing v1 or short v2 (< 0x18 bytes) tokens after the valid v2 token are ignored.
    for trailing in [[b'C', 1, 0x10, 0, 0x20, 0], [b'C', 2, 0x17, 0, 0x20, 0]] {
        set_dir(&mut rom, c2_tok, trailing);
        assert_eq!(card_of(&rom, Some(1949)), Some(good));
    }
}

/// A board whose VBIOS has no usable voltage limits (SD-215) has the limit 0 and no curve. The line names the voltage
/// control that is not in use, not a limit of 0 mV.
#[test]
fn a_board_without_voltage_limits_is_not_reported_with_a_limit_of_zero() {
    let mut request = CardRequest::NONE;
    let tick = ask(&mut request, 204, UNLOCKED, 0);
    assert_eq!((tick.ndiv, tick.raise), (204, false));
    let mut reasons = Vec::new();
    for _ in 0..100 {
        reasons.extend(request.take_lowered(172, RailControl::NotLoaded, false));
    }
    let reasons: Vec<_> = reasons.iter().map(|line| line.reason).collect();
    assert_eq!(reasons, [LoweredReason::NotLoaded]);
}
