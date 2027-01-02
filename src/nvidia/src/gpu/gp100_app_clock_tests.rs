extern crate std;

use super::*;
use crate::gpu::gp100_clock_plan::tests::p100_plan;
use crate::gpu::gp100_operating_point::{Error, Stopped};
use std::{vec, vec::Vec};

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    crate::le::idx::u16(bytes, offset)
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    crate::le::idx::u32(bytes, offset)
}

/// What nvidia-smi sends for `-ac 715,<MHz>`: the frequency list's value whose half is the MHz.
fn sent_for(mhz: u32) -> u16 {
    *FREQUENCIES
        .iter()
        .find(|&&mhz2| u32::from(mhz2) / 2 == mhz)
        .unwrap()
}

/// Synthetic rungs: ascending GPC2CLK values, all four clocks equal.
fn rungs(gpc: &[u32]) -> Vec<Rung> {
    gpc.iter().map(|&khz| [khz; CLOCKS.len()]).collect()
}

/// The card's VBIOS clock plan sampled at the stock control frequencies, deduplicated.
fn plan_rungs() -> Vec<Rung> {
    let plan = p100_plan();
    let mut out: Vec<Rung> = Vec::new();
    for &mhz2 in &FREQUENCIES {
        let point = plan.point_khz(u32::from(mhz2) * 1000);
        if out.last() != Some(&point) {
            out.push(point);
        }
    }
    out
}

fn stopped(error: Error, changed: bool) -> Result<(), Stopped> {
    Err(Stopped { error, changed })
}

#[test]
fn the_control_carries_the_clock_asked_for() {
    let mut control = vec![0xa5u8; CONTROL_BYTES];
    assert!(vpstates_control(&mut control, DEFAULT_MHZ2));
    assert_eq!((u32_at(&control, 0), u32_at(&control, 4)), (VERSION, MASK));
    assert_eq!(u32_at(&control, 8), 0);
    // Vpstate 0: GPC 2379 / 2379, memory 715 / 715 (slot 3).
    assert_eq!(u16_at(&control, CONTROL_HEADER), 0x0303);
    assert_eq!(u16_at(&control, APP_CLOCK_OFFSET), 2379);
    assert_eq!(u16_at(&control, APP_CLOCK_OFFSET + 2), 2379);
    assert_eq!(u16_at(&control, CONTROL_HEADER + SLOT_BASE + 12), 715);
    // Vpstate 2 at 2657, vpstate 5's second slot 1544 / 1088, nothing after vpstate 6.
    assert_eq!(
        u16_at(&control, CONTROL_HEADER + 2 * CONTROL_STRIDE + SLOT_BASE),
        2657
    );
    let five = CONTROL_HEADER + 5 * CONTROL_STRIDE + SLOT_BASE + 4;
    assert_eq!(
        (u16_at(&control, five), u16_at(&control, five + 2)),
        (1544, 1088)
    );
    assert!(control[CONTROL_HEADER + VPSTATES * CONTROL_STRIDE..]
        .iter()
        .all(|&b| b == 0));
    // `-ac 715,1113` writes 2227 there; the set reads it back, nothing else differs.
    let mut asked = control.clone();
    assert!(vpstates_control(&mut asked, 2227));
    assert_eq!(read_set(&asked), Ok(2227));
    let differ: Vec<usize> = (0..CONTROL_BYTES)
        .filter(|&i| asked[i] != control[i])
        .collect();
    assert_eq!(differ, vec![APP_CLOCK_OFFSET, APP_CLOCK_OFFSET + 1]);
    assert_eq!(read_set(&control), Ok(DEFAULT_MHZ2));
    // Too short for seven entries, and one byte short of the method size: refused, the
    // buffer untouched.
    for len in [CONTROL_HEADER + 6 * CONTROL_STRIDE, CONTROL_BYTES - 1] {
        let mut short = vec![1u8; len];
        assert!(!vpstates_control(&mut short, 2227), "{len}");
        assert!(short.iter().all(|&b| b == 1));
    }
}

#[test]
fn set_refusals() {
    let mut control = vec![0u8; CONTROL_BYTES];
    assert!(vpstates_control(&mut control, 2227));
    assert_eq!(
        read_set(&control[..CONTROL_HEADER + CONTROL_STRIDE - 1]),
        Err(SetRefused::Short)
    );
    // Exactly vpstate 0's control entry is the shortest accepted set.
    assert_eq!(
        read_set(&control[..CONTROL_HEADER + CONTROL_STRIDE]),
        Ok(2227)
    );
    let mut no_zero = control.clone();
    no_zero[4] = 0x7e;
    assert_eq!(read_set(&no_zero), Err(SetRefused::NoVpstate0));
    let mut all_vpstates = control.clone();
    all_vpstates[4] = MASK as u8;
    assert_eq!(read_set(&all_vpstates), Ok(2227));
    let mut zero = control.clone();
    zero[APP_CLOCK_OFFSET] = 0;
    zero[APP_CLOCK_OFFSET + 1] = 0;
    assert_eq!(read_set(&zero), Err(SetRefused::Zero));
    // Only values of the frequency list: every listed one is taken, a value between two
    // listed ones is refused.
    for &listed in FREQUENCIES.iter() {
        let mut asked = control.clone();
        asked[APP_CLOCK_OFFSET..APP_CLOCK_OFFSET + 2].copy_from_slice(&listed.to_le_bytes());
        assert_eq!(read_set(&asked), Ok(listed));
    }
    for unlisted in [2226u16, 2228, 1112, 49, 3823, u16::MAX] {
        let mut asked = control.clone();
        asked[APP_CLOCK_OFFSET..APP_CLOCK_OFFSET + 2].copy_from_slice(&unlisted.to_le_bytes());
        assert_eq!(read_set(&asked), Err(SetRefused::NotListed));
    }
    // The enable: byte 0 of three.
    assert_eq!(read_enable(&[1, 1, 0]), Some(true));
    assert_eq!(read_enable(&[0, 1, 0]), Some(false));
    assert_eq!(read_enable(&[1, 1]), None);
    assert_eq!(read_enable(&[]), None);
}

#[test]
fn the_info_layout() {
    let info_gp100 = crate::rmapi::nvml_ctrl::perf_vpstates_info_gp100;
    let mut info = vec![0x5au8; INFO_BYTES];
    assert_eq!(info_gp100(&mut info), crate::rmapi::status::OK);
    assert_eq!((u32_at(&info, 0), u32_at(&info, 4)), (VERSION, MASK));
    assert_eq!((u32_at(&info, 0x24), u32_at(&info, 0x28)), (0x30, 0x0a));
    // The named-vpstate index bytes 0x38..0x3f: ff ff 04 06 01 00 02 03.
    assert_eq!(&info[0x38..0x40], &[0xff, 0xff, 4, 6, 1, 0, 2, 3]);
    // Vpstate 0: four times 2379, slot 3 four times 715.
    for k in 0..4 {
        assert_eq!(u16_at(&info, INFO_HEADER + SLOT_BASE + 2 * k), 2379);
        assert_eq!(u16_at(&info, INFO_HEADER + SLOT_BASE + 24 + 2 * k), 715);
    }
    // Vpstate 6, slot 5: 1296.
    assert_eq!(
        u16_at(&info, INFO_HEADER + 6 * INFO_STRIDE + SLOT_BASE + 40),
        1296
    );
    assert!(info[INFO_HEADER + VPSTATES * INFO_STRIDE..]
        .iter()
        .all(|&b| b == 0));
    assert_ne!(info_gp100(&mut [0u8; 64]), crate::rmapi::status::OK);
}

#[test]
fn the_frequency_list() {
    let mut list = vec![0xffu8; FREQUENCY_BYTES];
    assert!(frequency_list(&mut list));
    assert_eq!(u32_at(&list, 0), 0x0096_0000);
    assert_eq!(u32_at(&list, 4), 50);
    assert_eq!(u32_at(&list, 4 + 4 * 149), 3822);
    assert!(list[4 + 4 * 150..].iter().all(|&b| b == 0));
    // Ascending; the default and the plan's top are in it.
    assert!(FREQUENCIES.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(FREQUENCIES.contains(&DEFAULT_MHZ2));
    assert!(FREQUENCIES.contains(&2657));
    // The list is the recorded stock 2x NAFLL grid (50 to 3822 MHz, 150 steps), not invented.
    let derived: Vec<u16> = (2u32..)
        .map(|ndiv| (ndiv * 405 / 16) as u16)
        .take_while(|&mhz| mhz <= 3822)
        .collect();
    assert_eq!(derived, FREQUENCIES.to_vec());
    // The seven quiet-mode limits are offered, as nvidia-smi sent 2227 for 1113.
    let sent: Vec<u16> = [1113, 1063, 1025, 999, 949, 898, 797]
        .map(sent_for)
        .to_vec();
    assert_eq!(sent, vec![2227, 2126, 2050, 1999, 1898, 1797, 1594]);
    // Exact method size: a short buffer is refused and untouched.
    let mut short = vec![0xa5u8; FREQUENCY_BYTES - 1];
    assert!(!frequency_list(&mut short));
    assert!(short.iter().all(|&b| b == 0xa5));
    assert!(!frequency_list(&mut [0u8; 100]));
}

#[test]
fn the_limit_in_force() {
    assert_eq!(AppClock::default(), AppClock::DEFAULT);
    assert_eq!(AppClock::DEFAULT.limit_khz(), None);
    let asked = AppClock {
        requested_mhz2: 2227,
        enabled: true,
    };
    assert_eq!(asked.limit_khz(), Some(2_227_000));
    // `-rac`: 2379 and not enabled.
    let reset = AppClock {
        requested_mhz2: DEFAULT_MHZ2,
        enabled: false,
    };
    assert_eq!(reset.limit_khz(), None);
    assert_eq!(shown_khz(2_657_000), 1_328_500);
}

#[test]
fn limit_rung_picks_the_highest_rung_at_or_below_the_limit() {
    let list = rungs(&[800_000, 1_000_000, 1_200_000, 1_600_000, 2_000_000]);
    assert_eq!(limit_rung(&list, 4, None), 4);
    assert_eq!(limit_rung(&list, 3, None), 3);
    assert_eq!(limit_rung(&list, 4, Some(2_000_000)), 4);
    assert_eq!(limit_rung(&list, 4, Some(1_999_999)), 3);
    assert_eq!(limit_rung(&list, 4, Some(1_200_000)), 2);
    assert_eq!(limit_rung(&list, 4, Some(1_199_999)), 1);
    assert_eq!(limit_rung(&list, 4, Some(9_000_000)), 4);
    // Below the lowest rung: rung 0. Never above the ceiling.
    assert_eq!(limit_rung(&list, 4, Some(799_999)), 0);
    assert_eq!(limit_rung(&list, 4, Some(50_000)), 0);
    assert_eq!(limit_rung(&list, 1, Some(2_000_000)), 1);
    assert_eq!(limit_rung(&list, 4, Some(1_200_000)), 2);
    // A ceiling past the ladder's end is the last rung.
    assert_eq!(limit_rung(&list, 1000, None), 4);
    assert_eq!(limit_rung(&list, 1000, Some(2_000_000)), 4);
    // Empty ladder.
    assert_eq!(limit_rung(&[], 0, None), 0);
    assert_eq!(limit_rung(&[], 7, Some(1)), 0);
    // Every boundary: the rung's own clock picks it, one below picks the rung before.
    for (index, &khz) in [800_000u32, 1_000_000, 1_200_000, 1_600_000, 2_000_000]
        .iter()
        .enumerate()
    {
        assert_eq!(limit_rung(&list, 4, Some(khz)), index);
        assert_eq!(limit_rung(&list, 4, Some(khz - 1)), index.saturating_sub(1));
    }
}

#[test]
fn the_ladder_from_the_vbios_plan_selects_its_own_rungs() {
    let list = plan_rungs();
    assert!(list.len() > 2);
    assert!(list.windows(2).all(|pair| pair[0][0] < pair[1][0]));
    let high = list.len() - 1;
    for rung in &list {
        assert!(rung[0] >= 810_000);
        assert!(rung[0] <= 2_657_000);
    }
    // Every stock frequency limit picks a rung at or below it and above the next lower limit.
    for &mhz2 in &FREQUENCIES {
        let khz = u32::from(mhz2) * 1000;
        let at = limit_rung(&list, high, Some(khz));
        assert!(at <= high);
        if at > 0 {
            assert!(list[at][0] <= khz);
        }
        if at < high {
            assert!(list[at + 1][0] > khz);
        }
        // Never above the ceiling (a failed move's lowered ceiling).
        assert_eq!(limit_rung(&list, at, Some(khz)), at);
    }
    assert_eq!(limit_rung(&list, high, None), high);
    assert_eq!(limit_rung(&list, high, Some(u32::MAX)), high);
    assert_eq!(limit_rung(&list, high, Some(50_000)), 0);
    // The floor rung is the highest rung at or below the stock floor limit.
    let floor = floor_rung(&list);
    assert!(list[floor][0] <= LIMIT_FLOOR_KHZ);
    assert!(floor == high || list[floor + 1][0] > LIMIT_FLOOR_KHZ);
    // A non-idle limit never aims below the floor; idle picks the limit's own rung (rung 0
    // when the limit is below the lowest rung).
    for limit in [LIMIT_FLOOR_KHZ, 1_113_000, 810_000, 50_000] {
        assert_eq!(target_rung(&list, high, Some(limit), false), floor);
        assert_eq!(
            target_rung(&list, high, Some(limit), true),
            limit_rung(&list, high, Some(limit))
        );
    }
    assert_eq!(target_rung(&list, high, Some(50_000), true), 0);
    assert_eq!(target_rung(&list, high, None, false), high);
}

#[test]
fn floor_and_target_rungs_never_go_below_the_floor_unless_idle() {
    let list = rungs(&[800_000, 1_500_000, 1_594_000, 1_800_000, 2_000_000]);
    assert_eq!(floor_rung(&list), 2);
    assert_eq!(floor_rung(&rungs(&[2_000_000, 2_600_000])), 0);
    assert_eq!(floor_rung(&[]), 0);
    assert_eq!(floor_rung(&rungs(&[LIMIT_FLOOR_KHZ])), 0);
    let high = 4;
    assert_eq!(target_rung(&list, high, Some(LIMIT_FLOOR_KHZ), false), 2);
    assert_eq!(target_rung(&list, high, Some(1_000_000), false), 2);
    assert_eq!(target_rung(&list, high, Some(50_000), false), 2);
    assert_eq!(target_rung(&list, high, Some(50_000), true), 0);
    assert_eq!(target_rung(&list, high, Some(1_594_000), true), 2);
    assert_eq!(target_rung(&list, high, Some(1_800_000), false), 3);
    assert_eq!(target_rung(&list, high, Some(1_800_000), true), 3);
    assert_eq!(target_rung(&list, high, None, false), high);
    // The ceiling itself below the floor stays the ceiling.
    assert_eq!(target_rung(&list, 1, None, false), 1);
    assert_eq!(target_rung(&list, 1, Some(2_000_000), false), 1);
    assert_eq!(target_rung(&list, 0, None, false), 0);
}

#[test]
fn a_failed_limit_move_goes_back_unless_its_voltage_was_sent() {
    use AfterLimitMove::{Back, Hold, Release, Stay};
    let reply = stopped(Error::Reply(0x0b), true);
    let rails = stopped(
        Error::ReadBack {
            rail: 0,
            expected_uv: 800_000,
            read_uv: 675_000,
        },
        true,
    );
    let not_arrived = stopped(Error::NotReached, true);
    let not_sent = stopped(Error::Reply(0x05), false);
    for (from, to) in [(37, 49), (0, 46), (21, 25)] {
        assert_eq!(after_limit_move(from, to, Ok(())), Hold);
        assert_eq!(after_limit_move(from, to, not_sent), Stay);
        assert_eq!(after_limit_move(from, to, not_arrived), Back);
        assert_eq!(after_limit_move(from, to, rails), Back);
        assert_eq!(after_limit_move(from, to, reply), Back);
    }
    for (from, to) in [(49, 37), (46, 0), (25, 21)] {
        assert_eq!(after_limit_move(from, to, Ok(())), Hold);
        assert_eq!(after_limit_move(from, to, not_sent), Stay);
        // Clocks first: a clock that did not arrive left the voltage where it was.
        assert_eq!(after_limit_move(from, to, not_arrived), Back);
        // Anything else sent after the clock change may have moved the rails.
        assert_eq!(after_limit_move(from, to, rails), Release);
        assert_eq!(after_limit_move(from, to, reply), Release);
    }
    // Walking down after a failed way back starts where the card is.
    assert_eq!(rung_after_failed_back(37, 49, Ok(())), 37);
    assert_eq!(rung_after_failed_back(37, 49, rails), 37);
    assert_eq!(rung_after_failed_back(37, 49, not_sent), 49);
}

/// A failed or refused rung stays blocked only while the limit is the same.
#[test]
fn a_blocked_rung_is_tried_again_once_the_limit_changes() {
    let blocked = Blocked {
        rung: 49,
        limit: None,
        at_ms: 0,
    };
    assert!(blocked.blocks(49, None));
    assert!(!blocked.blocks(37, None));
    assert!(!blocked.blocks(49, Some(2_227_000)));
    assert!(!blocked.holds(Some(2_379_000)));
    let limited = Blocked {
        rung: 37,
        limit: Some(2_227_000),
        at_ms: 0,
    };
    assert!(limited.blocks(37, Some(2_227_000)));
    assert!(!limited.blocks(37, None));
}

/// The rung the next tick moves to under the lowered ceiling (no limit: the plan's own rung).
fn next_rung(list: &[Rung], failures: &UpFailures, limit: Option<u32>) -> usize {
    limit_rung(list, failures.ceiling(list.len() - 1), limit)
}

/// A failed move up to the top lowers the ceiling below it; the limit still wins when lower,
/// and the failures are counted until the limit changes.
#[test]
fn a_failed_move_up_lowers_the_ceiling_below_it() {
    let list = plan_rungs();
    let high = list.len() - 1;
    let floor = floor_rung(&list);
    let mut failures = UpFailures::NONE;
    failures.follow(None);
    assert_eq!(next_rung(&list, &failures, None), high);
    assert_eq!(failures.ceiling(high), high);
    assert_eq!(
        failures.failed_up(floor, high, 0),
        AfterUpFailure::Lowered(high - 1)
    );
    assert_eq!(failures.ceiling(high), high - 1);
    assert_eq!(next_rung(&list, &failures, None), high - 1);
    // An application limit below the ceiling still holds its own rung; a limit at the top is
    // capped by the lowered ceiling.
    let lower = list[high - 3][0];
    assert_eq!(next_rung(&list, &failures, Some(lower)), high - 3);
    assert_eq!(next_rung(&list, &failures, Some(list[high][0])), high - 1);
    // Failing again from the lowered rung lowers it further.
    assert_eq!(
        failures.failed_up(floor, high - 1, 0),
        AfterUpFailure::Lowered(high - 2)
    );
    // Idle and wake (same limit) do not lift it; another limit lifts everything.
    failures.follow(None);
    assert_eq!(failures.ceiling(high), high - 2);
    assert_eq!(failures.failures(), 2);
    failures.follow(Some(2_227_000));
    let mut fresh = UpFailures::NONE;
    fresh.follow(Some(2_227_000));
    assert_eq!(failures, fresh);
    assert_eq!(failures.ceiling(high), high);
}

/// Three failed moves up with no arrival between them stop the moves up until the limit
/// changes; an arrival in between restarts the count (the ceiling stays).
#[test]
fn three_failures_in_a_row_stop_the_moves_up() {
    let list = plan_rungs();
    let high = list.len() - 1;
    let floor = floor_rung(&list);
    let mut failures = UpFailures::NONE;
    assert_eq!(
        failures.failed_up(floor, high, 0),
        AfterUpFailure::Lowered(high - 1)
    );
    failures.arrived_up();
    assert!(!failures.stopped());
    assert_eq!(failures.failures(), 0);
    assert_eq!(failures.ceiling(high), high - 1);
    assert_eq!(
        failures.failed_up(floor, high, 0),
        AfterUpFailure::Lowered(high - 1)
    );
    assert_eq!(
        failures.failed_up(floor, high - 1, 0),
        AfterUpFailure::Lowered(high - 2)
    );
    assert_eq!(
        failures.failed_up(floor, high - 2, 0),
        AfterUpFailure::Stopped
    );
    assert!(failures.stopped());
    assert_eq!(failures.failures(), 3);
    assert_eq!(failures.ceiling(high), high - 3);
    // Only a different application clock limit lifts the stop.
    failures.follow(None);
    assert!(failures.stopped());
    failures.follow(Some(1_797_000));
    assert!(!failures.stopped());
    assert_eq!(failures.ceiling(high), high);
}

/// A mid rung fails: the rung below it; a ceiling never rises again within the same limit.
#[test]
fn a_mid_rung_failing_lowers_the_ceiling_below_it() {
    let list = plan_rungs();
    let high = list.len() - 1;
    let floor = floor_rung(&list);
    let (held, failed) = (high - 10, high - 5);
    let mut failures = UpFailures::NONE;
    let limit = Some(list[failed][0]);
    failures.follow(limit);
    assert_eq!(
        failures.failed_up(floor, failed, 0),
        AfterUpFailure::Lowered(failed - 1)
    );
    assert_eq!(next_rung(&list, &failures, limit), failed - 1);
    // A later failure higher up keeps the lower ceiling.
    failures.failed_up(floor, high, 0);
    assert_eq!(failures.ceiling(high), failed - 1);
    assert!(next_rung(&list, &failures, limit) < failed);
    // A failed move from the rung held below the lowered ceiling never raises it.
    let mut failures = UpFailures::NONE;
    failures.failed_up(floor, held, 0);
    failures.failed_up(floor, failed, 0);
    assert_eq!(failures.ceiling(high), held - 1);
}

/// The floor: limits below the floor rung hold it; idle still reaches rung 0; a failure that
/// would put the ceiling below the floor stops the moves up.
#[test]
fn limits_never_aim_below_the_floor_rung() {
    let list = plan_rungs();
    let high = list.len() - 1;
    let floor = floor_rung(&list);
    for limit in [LIMIT_FLOOR_KHZ, 1_113_000, 810_000, 50_000] {
        assert_eq!(target_rung(&list, high, Some(limit), false), floor);
        assert_eq!(
            target_rung(&list, high, Some(limit), true),
            limit_rung(&list, high, Some(limit))
        );
    }
    assert_eq!(target_rung(&list, high, Some(50_000), true), 0);
    // A failure that would put the ceiling below the floor stops the moves up.
    let mut failures = UpFailures::NONE;
    let after = failures.failed_up(floor, floor, 0);
    assert_eq!(after, AfterUpFailure::Stopped);
    assert!(failures.stopped());
    assert_eq!(failures.failures(), 1);
    // One just above the floor does not.
    let mut failures = UpFailures::NONE;
    let after = failures.failed_up(floor, floor + 1, 0);
    assert_eq!(after, AfterUpFailure::Lowered(floor));
    assert!(!failures.stopped());
}

/// The default flag (input word 0x24 = 1): word 0 0xff, the flag kept, the default clock.
#[test]
fn the_default_control_carries_the_default_clock() {
    let mut control = vec![0u8; CONTROL_BYTES];
    control[DEFAULT_FLAG_OFFSET] = 1;
    assert!(vpstates_control(&mut control, 2227));
    let word = |offset: usize| u32_at(&control, offset);
    assert_eq!(
        (word(0), word(4), word(DEFAULT_FLAG_OFFSET)),
        (DEFAULT_VERSION, MASK, 1)
    );
    assert_eq!(u16_at(&control, APP_CLOCK_OFFSET), DEFAULT_MHZ2);
    // Any other value there is the plain control.
    let mut plain = vec![0u8; CONTROL_BYTES];
    plain[DEFAULT_FLAG_OFFSET] = 2;
    assert!(vpstates_control(&mut plain, 2227));
    assert_eq!(plain[0..4], VERSION.to_le_bytes());
    assert_eq!(plain[DEFAULT_FLAG_OFFSET], 0);
}

/// A lowered ceiling lifts after the cool-down, the count stays, and the third failure in a
/// row still stops.
#[test]
fn a_lowered_ceiling_lifts_after_the_cooldown_and_the_count_stays() {
    let list = plan_rungs();
    let high = list.len() - 1;
    let floor = floor_rung(&list);
    let mut failures = UpFailures::NONE;
    let t0 = 1_000_000u64;
    assert_eq!(
        failures.failed_up(floor, high, t0),
        AfterUpFailure::Lowered(high - 1)
    );
    assert_eq!(failures.ceiling(high), high - 1);
    assert_eq!(failures.expire(t0 + COOLDOWN_MS - 1), None);
    assert_eq!(failures.ceiling(high), high - 1);
    assert_eq!(failures.expire(t0 + COOLDOWN_MS), Some(high - 1));
    assert_eq!(failures.ceiling(high), high);
    assert_eq!(failures.expire(t0 + 2 * COOLDOWN_MS), None);
    assert_eq!(failures.failures(), 1);
    // Fails again: lowered again, counted on.
    let t1 = t0 + COOLDOWN_MS + 5_000;
    assert_eq!(
        failures.failed_up(floor, high, t1),
        AfterUpFailure::Lowered(high - 1)
    );
    assert_eq!(failures.failures(), 2);
    // The cool-down counts from the last lowering.
    assert_eq!(failures.expire(t0 + 2 * COOLDOWN_MS), None);
    assert_eq!(failures.expire(t1 + COOLDOWN_MS), Some(high - 1));
    // A third failure in a row is the hard stop: it never expires.
    let t2 = t1 + COOLDOWN_MS + 5_000;
    assert_eq!(failures.failed_up(floor, high, t2), AfterUpFailure::Stopped);
    assert!(failures.stopped());
    assert_eq!(failures.expire(t2 + 10 * COOLDOWN_MS), None);
    assert!(failures.stopped());
    // A move up that arrived in between starts the count again.
    let mut failures = UpFailures::NONE;
    failures.failed_up(floor, high, t0);
    failures.arrived_up();
    failures.failed_up(floor, high, t1);
    failures.failed_up(floor, high, t2);
    assert!(!failures.stopped());
    // A changed limit still lifts everything at once.
    failures.follow(Some(2_227_000));
    assert_eq!(failures, {
        let mut fresh = UpFailures::NONE;
        fresh.follow(Some(2_227_000));
        fresh
    });
}

#[test]
fn a_blocked_rung_is_tried_again_after_the_cooldown() {
    let blocked = Blocked {
        rung: 0x2e,
        limit: None,
        at_ms: 7_000,
    };
    assert!(!blocked.expired(7_000 + COOLDOWN_MS - 1));
    assert!(blocked.expired(7_000 + COOLDOWN_MS));
    assert_eq!(COOLDOWN_MS, 600_000);
}
