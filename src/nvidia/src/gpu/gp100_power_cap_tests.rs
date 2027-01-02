extern crate std;
use super::*;
use std::vec::Vec;

const FLOOR: usize = 10;
const TOP: usize = 30;
const CAP: u32 = 150_000;

fn input(reading: u32, held: usize) -> Input {
    Input {
        cap_mw: Some(CAP),
        reading_mw: Some(reading),
        held,
        free: TOP,
        floor: FLOOR,
        settled: true,
    }
}

/// Ticks `seconds` with `input`, returning every decision that was not `None`.
fn run(governor: &mut Governor, seconds: u32, input: Input) -> Vec<Decision> {
    (0..seconds)
        .map(|_| governor.tick(input))
        .filter(|decision| *decision != Decision::None)
        .collect()
}

#[test]
fn the_cap_is_active_only_below_the_default() {
    assert_eq!(active_cap(150_000, 250_000), Some(150_000));
    assert_eq!(active_cap(250_000, 250_000), None);
    assert_eq!(active_cap(260_000, 250_000), None);
    assert_eq!(active_cap(0, 250_000), None);
}

#[test]
fn over_the_cap_steps_down_one_rung_per_full_window() {
    let mut governor = Governor::NEW;
    // Four readings: no decision before the window is full.
    assert!(run(&mut governor, 4, input(160_000, TOP)).is_empty());
    assert_eq!(
        governor.tick(input(160_000, TOP)),
        Decision::Down {
            from: TOP,
            to: TOP - 1,
            mean_mw: 160_000
        }
    );
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    assert_eq!(governor.apply(TOP), TOP - 1);
    // Until the card is at the new rung nothing more happens (the window restarts there).
    assert!(run(&mut governor, 3, input(160_000, TOP)).is_empty());
    assert!(run(&mut governor, 4, input(158_000, TOP - 1)).is_empty());
    assert_eq!(
        governor.tick(input(158_000, TOP - 1)),
        Decision::Down {
            from: TOP - 1,
            to: TOP - 2,
            mean_mw: 158_000
        }
    );
}

#[test]
fn a_mean_not_a_single_reading_decides() {
    let mut governor = Governor::NEW;
    for reading in [140_000, 140_000, 140_000, 140_000, 170_000] {
        assert_eq!(governor.tick(input(reading, TOP)), Decision::None);
    }
    // Mean 146 W: under the cap, and no ceiling to raise.
    assert_eq!(governor.ceiling(), None);
}

#[test]
fn below_the_cap_by_the_margin_steps_up_after_the_hold() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    run(&mut governor, 5, input(152_000, TOP - 1));
    assert_eq!(governor.ceiling(), Some(TOP - 2));
    // Load drops: 135 W at TOP - 2. The window refills (5 s), then the hold. TOP - 1 is the
    // rung the last step down left for being over, so the long hold applies, not the short.
    let quiet = input(135_000, TOP - 2);
    let decisions = run(&mut governor, 4 + UP_HOLD_S - 1, quiet);
    assert!(decisions.is_empty(), "{decisions:?}");
    let decisions = run(&mut governor, UP_HOLD_BACK_S - UP_HOLD_S + 1, quiet);
    assert_eq!(
        decisions,
        [Decision::Up {
            from: TOP - 2,
            to: TOP - 1,
            mean_mw: 135_000
        }]
    );
}

#[test]
fn inside_the_margin_nothing_moves_so_two_rungs_do_not_hunt() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(155_000, TOP));
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // 145 W at TOP - 1: below the cap but inside the margin: held for good.
    assert!(run(&mut governor, 600, input(145_000, TOP - 1)).is_empty());
    assert_eq!(governor.ceiling(), Some(TOP - 1));
}

#[test]
fn stepping_up_to_the_free_rung_releases() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    // The application clock limit was lowered meanwhile: free is TOP - 1 = the ceiling.
    let low = Input {
        free: TOP - 1,
        ..input(100_000, TOP - 1)
    };
    let decisions = run(&mut governor, 4 + UP_HOLD_BACK_S, low);
    assert_eq!(decisions, [Decision::Released { mean_mw: 100_000 }]);
    assert_eq!(governor.ceiling(), None);
    assert_eq!(governor.apply(TOP), TOP);
}

#[test]
fn the_floor_holds_and_warns_once() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    let decisions = run(&mut governor, 60, at_floor);
    assert_eq!(
        decisions,
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    assert_eq!(governor.ceiling(), Some(FLOOR));
    assert_eq!(governor.apply(TOP), FLOOR);
    // Stepping down onto the floor, then over again: one warning there too.
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(200_000, FLOOR + 1));
    assert_eq!(governor.ceiling(), Some(FLOOR));
    let decisions = run(&mut governor, 60, input(200_000, FLOOR));
    assert_eq!(
        decisions,
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    assert_eq!(governor.ceiling(), Some(FLOOR));
}

#[test]
fn over_cap_waits_for_the_requested_move_before_stepping_again() {
    let mut governor = Governor::NEW;
    assert_eq!(governor.tick(input(160_000, TOP)), Decision::None);
    assert_eq!(
        run(&mut governor, 4, input(160_000, TOP)),
        [Decision::Down {
            from: TOP,
            to: TOP - 1,
            mean_mw: 160_000
        }]
    );
    // The card still holds TOP while the ceiling is TOP - 1: one full window waits.
    assert!(run(&mut governor, WINDOW as u32, input(160_000, TOP)).is_empty());
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // The move lands: the next full window at TOP - 1 steps one rung below that rung.
    assert_eq!(
        run(&mut governor, WINDOW as u32, input(158_000, TOP - 1)),
        [Decision::Down {
            from: TOP - 1,
            to: TOP - 2,
            mean_mw: 158_000
        }]
    );
}

#[test]
fn recurring_short_gaps_preserve_the_wait_for_a_refused_move() {
    let mut governor = Governor::NEW;
    let high = input(160_000, TOP);
    let missing = Input {
        reading_mw: None,
        ..high
    };
    run(&mut governor, WINDOW as u32, high);
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    assert!(run(&mut governor, WINDOW as u32 - 1, high).is_empty());
    assert_eq!(governor.tick(missing), Decision::None);
    assert_eq!(governor.tick(high), Decision::None);
    assert!(run(&mut governor, WINDOW as u32 - 1, high).is_empty());
    assert_eq!(governor.tick(missing), Decision::None);
    assert_eq!(
        run(&mut governor, 1, high),
        [Decision::Down {
            from: TOP - 1,
            to: TOP - 2,
            mean_mw: 160_000
        }]
    );
}

#[test]
fn movement_or_loss_during_a_gap_restarts_the_window_and_hold() {
    let quiet = input(100_000, TOP - 1);
    let missing = Input {
        reading_mw: None,
        ..quiet
    };
    for (gap, seconds) in [
        (
            Input {
                held: TOP,
                ..missing
            },
            1,
        ),
        (
            Input {
                settled: false,
                ..missing
            },
            1,
        ),
        (Input { held: 0, ..missing }, 1),
        (missing, LOST_S),
    ] {
        let mut governor = Governor::NEW;
        run(&mut governor, WINDOW as u32, input(160_000, TOP));
        let before_release = WINDOW as u32 - 2 + UP_HOLD_BACK_S;
        assert!(run(&mut governor, before_release, quiet).is_empty());
        run(&mut governor, seconds, gap);
        assert!(run(&mut governor, before_release, quiet).is_empty());
        assert_eq!(
            governor.tick(quiet),
            Decision::Released { mean_mw: 100_000 }
        );
    }
}

#[test]
fn a_short_gap_keeps_the_hold_only_while_bound() {
    let quiet = input(100_000, TOP - 1);
    let missing = Input {
        reading_mw: None,
        ..quiet
    };
    let mut governor = Governor::NEW;
    run(&mut governor, WINDOW as u32, input(160_000, TOP));
    let before_release = WINDOW as u32 - 2 + UP_HOLD_BACK_S;
    assert!(run(&mut governor, before_release, quiet).is_empty());
    assert_eq!(
        governor.tick(Input {
            free: TOP - 2,
            ..missing
        }),
        Decision::None
    );
    // The full window survives, but the hold starts over when the limit rises.
    assert!(run(&mut governor, UP_HOLD_BACK_S - 1, quiet).is_empty());
    assert_eq!(governor.tick(missing), Decision::None);
    assert_eq!(
        governor.tick(quiet),
        Decision::Released { mean_mw: 100_000 }
    );
}

#[test]
fn a_short_gap_keeps_the_window_of_four_good_readings() {
    let mut governor = Governor::NEW;
    // Four over-cap readings at TOP, then one gap: the window is not discarded.
    assert!(run(&mut governor, 4, input(160_000, TOP)).is_empty());
    let missing = Input {
        reading_mw: None,
        ..input(0, TOP)
    };
    assert!(run(&mut governor, 1, missing).is_empty());
    // The fifth reading fills the window: the mean is over the cap and the step down follows.
    assert_eq!(
        governor.tick(input(160_000, TOP)),
        Decision::Down {
            from: TOP,
            to: TOP - 1,
            mean_mw: 160_000
        }
    );
    assert_eq!(governor.ceiling(), Some(TOP - 1));
}

#[test]
fn a_refused_move_still_steps_one_below_the_effective_ceiling() {
    let mut governor = Governor::NEW;
    run(&mut governor, WINDOW as u32, input(160_000, TOP));
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // The card never leaves TOP: two windows (the wait, then the refusal) give one step
    // below the effective rung, never a second step below it in the same window.
    let decisions = run(&mut governor, 2 * WINDOW as u32, input(160_000, TOP));
    assert_eq!(
        decisions,
        [Decision::Down {
            from: TOP - 1,
            to: TOP - 2,
            mean_mw: 160_000
        }]
    );
}

#[test]
fn a_refused_move_to_the_floor_warns_once() {
    let mut governor = Governor::NEW;
    // Step the ceiling onto the floor from FLOOR + 1.
    assert_eq!(
        run(&mut governor, WINDOW as u32, input(200_000, FLOOR + 1)),
        [Decision::Down {
            from: FLOOR + 1,
            to: FLOOR,
            mean_mw: 200_000
        }]
    );
    assert_eq!(governor.ceiling(), Some(FLOOR));
    // The card refuses the move and stays at FLOOR + 1 while the effective ceiling is the
    // floor: one wait window, then one floor warning, then nothing more while it stays there.
    let decisions = run(&mut governor, 2 * WINDOW as u32, input(200_000, FLOOR + 1));
    assert_eq!(
        decisions,
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    assert!(run(&mut governor, 60, input(200_000, FLOOR + 1)).is_empty());
    assert_eq!(governor.ceiling(), Some(FLOOR));
}

#[test]
fn the_floor_warning_resets_after_a_clock_change() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    // Leave the floor (an application-clock or load change takes the card up), then return.
    assert!(run(
        &mut governor,
        2,
        Input {
            free: TOP,
            ..input(40_000, FLOOR + 2)
        }
    )
    .is_empty());
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
}

#[test]
fn the_floor_warning_resets_after_leaving_the_floor() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    // Leave the floor: the load drops and, after the hold, the governor steps up one rung.
    let quiet = Input {
        free: TOP,
        ..input(100_000, FLOOR)
    };
    assert_eq!(
        run(&mut governor, 60, quiet),
        [Decision::Up {
            from: FLOOR,
            to: FLOOR + 1,
            mean_mw: 100_000
        }]
    );
    assert_eq!(governor.ceiling(), Some(FLOOR + 1));
    // The card moves up and goes over the cap again, then steps back down to the floor.
    let back = Input {
        free: TOP,
        ..input(200_000, FLOOR + 1)
    };
    assert_eq!(
        run(&mut governor, WINDOW as u32, back),
        [Decision::Down {
            from: FLOOR + 1,
            to: FLOOR,
            mean_mw: 200_000
        }]
    );
    // Back at the floor over the cap: the new stay warns again.
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
}

#[test]
fn a_lost_reading_at_the_floor_keeps_the_warning_for_the_stay() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    // Readings lost at the floor: the ceiling holds and the warning is not repeated.
    let lost = Input {
        reading_mw: None,
        ..at_floor
    };
    assert_eq!(
        run(&mut governor, LOST_S, lost),
        [Decision::Lost {
            ceiling: Some(FLOOR)
        }]
    );
    assert!(run(&mut governor, WINDOW as u32, at_floor).is_empty());
    assert_eq!(governor.ceiling(), Some(FLOOR));
}

#[test]
fn the_floor_warning_resets_after_an_idle_drop() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    // Idle drop to rung 0 (below the floor), then a new stay at the floor warns again.
    let idle = Input {
        free: 0,
        ..input(40_000, 0)
    };
    assert!(run(&mut governor, 2, idle).is_empty());
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
}

#[test]
fn a_lost_reading_holds_never_raises_and_warns_once() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    let lost = Input {
        reading_mw: None,
        ..input(0, TOP - 1)
    };
    let decisions = run(&mut governor, 300, lost);
    assert_eq!(
        decisions,
        [Decision::Lost {
            ceiling: Some(TOP - 1)
        }]
    );
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // Back: the window starts again, and a second loss warns again.
    assert!(run(&mut governor, 4, input(140_000, TOP - 1)).is_empty());
    let decisions = run(&mut governor, LOST_S, lost);
    assert_eq!(decisions.len(), 1);
}

#[test]
fn clearing_the_cap_releases_at_once() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    let cleared = Input {
        cap_mw: None,
        ..input(160_000, TOP - 1)
    };
    assert_eq!(governor.tick(cleared), Decision::Released { mean_mw: 0 });
    assert_eq!(governor.ceiling(), None);
    assert_eq!(governor.tick(cleared), Decision::None);
    // Without a cap a reading over anything moves nothing.
    assert!(run(&mut governor, 30, cleared).is_empty());
}

#[test]
fn the_application_clock_limit_below_the_ceiling_wins() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // -ac lowers the limit to TOP - 5: the effective ceiling is the lower of the two.
    assert_eq!(governor.apply(TOP - 5), TOP - 5);
    // Over the cap there: the next step goes one below the rung held.
    let low = Input {
        free: TOP - 5,
        ..input(155_000, TOP - 5)
    };
    let decisions = run(&mut governor, 5, low);
    assert_eq!(
        decisions,
        [Decision::Down {
            from: TOP - 5,
            to: TOP - 6,
            mean_mw: 155_000
        }]
    );
}

#[test]
fn a_failed_moves_lowered_ceiling_counts_as_free() {
    // A failed move up lowered the plan's ceiling to TOP - 3 (`UpFailures`): `free` is then
    // TOP - 3 and the governor works below it; a step up never passes it.
    let mut governor = Governor::NEW;
    let lowered = |reading, held| Input {
        free: TOP - 3,
        ..input(reading, held)
    };
    run(&mut governor, 5, lowered(160_000, TOP - 3));
    assert_eq!(governor.ceiling(), Some(TOP - 4));
    let decisions = run(&mut governor, 4 + UP_HOLD_BACK_S, lowered(120_000, TOP - 4));
    assert_eq!(decisions, [Decision::Released { mean_mw: 120_000 }]);
}

#[test]
fn idle_and_moves_under_way_are_not_counted() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    // Idle drop to rung 0 (below the floor): low readings never raise the ceiling.
    assert!(run(&mut governor, 600, input(40_000, 0)).is_empty());
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // A move in its watch: nothing counted either.
    let moving = Input {
        settled: false,
        ..input(300_000, TOP - 1)
    };
    assert!(run(&mut governor, 30, moving).is_empty());
    // A wake returns to the ceiling (the limit moves use `apply`), then the window refills.
    assert_eq!(governor.apply(TOP), TOP - 1);
    assert!(run(&mut governor, 4, input(160_000, TOP - 1)).is_empty());
    assert!(matches!(
        governor.tick(input(160_000, TOP - 1)),
        Decision::Down { .. }
    ));
}

#[test]
fn a_new_cap_starts_the_window_again() {
    let mut governor = Governor::NEW;
    run(&mut governor, 4, input(160_000, TOP));
    let higher = Input {
        cap_mw: Some(175_000),
        ..input(160_000, TOP)
    };
    assert!(run(&mut governor, 30, higher).is_empty());
    assert_eq!(governor.ceiling(), None);
}

/// A card that follows the governor's ceiling, one move taking `MOVE_S` seconds (not settled
/// meanwhile), with a power per rung. Returns the seconds at which the governor stepped up.
fn follow(power: &dyn Fn(usize) -> u32, start: usize, seconds: u32) -> (usize, Vec<u32>) {
    const MOVE_S: u32 = 3;
    let mut governor = Governor::NEW;
    let (mut held, mut moving, mut ups) = (start, 0u32, Vec::new());
    for second in 0..seconds {
        let settled = moving == 0;
        moving = moving.saturating_sub(1);
        let decision = governor.tick(Input {
            settled,
            ..input(power(held), held)
        });
        if matches!(decision, Decision::Up { .. } | Decision::Released { .. }) {
            ups.push(second);
        }
        let want = governor.apply(TOP);
        if settled && want != held {
            held = want;
            moving = MOVE_S;
        }
    }
    (held, ups)
}

/// Report 52 under a 150 W cap: a rung held low (`gp100_held_low`) draws what the rung below
/// draws (card 0a: 0x2d 1252 MHz and 0x2e held at 1252 MHz, both about 141.8 W). Inside the
/// margin the governor stays at the held-low rung for good: no flapping between the two.
#[test]
fn a_held_low_rung_inside_the_margin_stays() {
    let (low, held_low) = (TOP - 5, TOP - 4);
    let power = |rung: usize| match rung {
        r if r <= low => 141_800,
        r if r == held_low => 141_800,
        r if r == held_low + 1 => 152_000,
        _ => 160_000,
    };
    let (held, ups) = follow(&power, TOP, 1800);
    assert_eq!(held, held_low);
    assert!(ups.is_empty(), "{ups:?}");
}

/// The same rung below the margin: the governor tries the rung above (higher rails, a normal
/// move) and comes back when it is over, at most once per `UP_HOLD_BACK_S`: bounded, as for
/// any two rungs that straddle the cap.
#[test]
fn a_held_low_rung_below_the_margin_retries_the_rung_above_slowly() {
    let held_low = TOP - 4;
    let power = |rung: usize| match rung {
        r if r <= held_low => 138_000,
        r if r == held_low + 1 => 152_000,
        _ => 160_000,
    };
    let (held, ups) = follow(&power, TOP, 1800);
    assert!(held == held_low || held == held_low + 1);
    assert!(ups.len() >= 2);
    for pair in ups.windows(2) {
        assert!(pair[1] - pair[0] >= UP_HOLD_BACK_S, "{ups:?}");
    }
}

/// A cap change resets `over_rung`, so a step up after it no longer knows it is going back into
/// a rung left for being over and uses the short hold.
#[test]
fn a_cap_change_forgets_the_rung_left_over_so_the_short_hold_applies() {
    let mut governor = Governor::NEW;
    // Over the 150 W cap: one step down; over_rung names TOP, the rung left for being over.
    run(&mut governor, 5, input(160_000, TOP));
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // A second cap, still over it at the lower rung: the cap change resets over_rung.
    let second = Input {
        cap_mw: Some(200_000),
        ..input(250_000, TOP - 1)
    };
    assert_eq!(
        run(&mut governor, 6, second),
        [Decision::Down {
            from: TOP - 1,
            to: TOP - 2,
            mean_mw: 250_000
        }]
    );
    // A third cap with the card quiet below it: over_rung no longer names the rung above, so
    // the step up waits only UP_HOLD_S, not UP_HOLD_BACK_S.
    let quiet = Input {
        cap_mw: Some(300_000),
        ..input(100_000, TOP - 2)
    };
    let decisions = run(&mut governor, 4 + UP_HOLD_S - 1, quiet);
    assert!(decisions.is_empty(), "{decisions:?}");
    assert_eq!(
        governor.tick(quiet),
        Decision::Up {
            from: TOP - 2,
            to: TOP - 1,
            mean_mw: 100_000
        }
    );
}

/// The loss warning names the ceiling held when it fires; before any step down there is none.
#[test]
fn a_lost_reading_before_any_ceiling_warns_once() {
    let mut governor = Governor::NEW;
    let lost = Input {
        reading_mw: None,
        ..input(0, TOP)
    };
    let decisions = run(&mut governor, LOST_S, lost);
    assert_eq!(decisions, [Decision::Lost { ceiling: None }]);
    // Warned once; once the reading returns and is lost again, the warning repeats.
    assert!(run(&mut governor, 4, input(140_000, TOP)).is_empty());
    assert_eq!(run(&mut governor, 300, lost).len(), 1);
}

/// A wait granted for one ceiling does not carry over when the ceiling drops while the card
/// still holds the same rung: the new target gets its own full window before the next step.
#[test]
fn a_new_ceiling_while_the_card_holds_gets_its_own_wait() {
    let mut governor = Governor::NEW;
    let at = |free| Input {
        free,
        ..input(160_000, TOP - 3)
    };
    // Over the cap at TOP - 3: one step down, the ceiling at TOP - 4.
    assert_eq!(
        run(&mut governor, WINDOW as u32, at(TOP)),
        [Decision::Down {
            from: TOP - 3,
            to: TOP - 4,
            mean_mw: 160_000
        }]
    );
    // The card still holds TOP - 3: one full window waits for the ceiling.
    assert!(run(&mut governor, WINDOW as u32, at(TOP)).is_empty());
    // The limit drops to TOP - 5 while the card still holds TOP - 3. The first full window
    // after the drop waits for the new target; it does not step from the old wait.
    assert!(run(&mut governor, WINDOW as u32, at(TOP - 5)).is_empty());
    // The second full window at the same rung is the refused move: one step below TOP - 5.
    assert_eq!(
        run(&mut governor, WINDOW as u32, at(TOP - 5)),
        [Decision::Down {
            from: TOP - 5,
            to: TOP - 6,
            mean_mw: 160_000
        }]
    );
}

/// A stay at the floor is warned again after the card has left it for a higher rung and come
/// back: the warning is reset on arrival, not only when the effective ceiling has left the floor.
#[test]
fn leaving_the_floor_and_coming_back_warns_again() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    // The card goes to FLOOR + 1 while the ceiling stays at the floor: a refused move, and the
    // stay's warning is not repeated.
    let above = Input {
        free: FLOOR,
        ..input(200_000, FLOOR + 1)
    };
    assert!(run(&mut governor, 2 * WINDOW as u32, above).is_empty());
    assert_eq!(governor.ceiling(), Some(FLOOR));
    // Back at the floor: a new stay, warned again.
    assert_eq!(
        run(&mut governor, WINDOW as u32, at_floor),
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
}

/// A cap change restarts the window but keeps the ceiling: without it the step up would never
/// bind again (a cleared ceiling makes the governor hold anywhere) and the card would not come
/// back to the rung it held without the cap.
#[test]
fn a_cap_change_keeps_the_ceiling_for_the_step_up() {
    let mut governor = Governor::NEW;
    run(&mut governor, 5, input(160_000, TOP));
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // A new cap with the card at the ceiling: the window and over_rung restart, the ceiling stays.
    let raised = Input {
        cap_mw: Some(200_000),
        ..input(160_000, TOP - 1)
    };
    assert_eq!(governor.tick(raised), Decision::None);
    assert_eq!(governor.ceiling(), Some(TOP - 1));
    // 160 W is below the 200 W cap and inside the margin at the ceiling: the step up to the
    // rung held without the cap releases after the short hold.
    let decisions = run(&mut governor, 4 + UP_HOLD_S, raised);
    assert_eq!(decisions, [Decision::Released { mean_mw: 160_000 }]);
    assert_eq!(governor.ceiling(), None);
}

/// The floor warning is warn-once per cap: a cap change resets the flag, so a card that still
/// cannot meet the new limit at the floor rung is warned about again.
#[test]
fn a_cap_change_after_the_floor_holds_warns_again() {
    let mut governor = Governor::NEW;
    let at_floor = Input {
        free: FLOOR,
        ..input(200_000, FLOOR)
    };
    let decisions = run(&mut governor, 60, at_floor);
    assert_eq!(
        decisions,
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
    // A new, lower cap: floor_warned resets with it, and holding at the floor warns again.
    let lower = Input {
        cap_mw: Some(120_000),
        ..at_floor
    };
    let decisions = run(&mut governor, 60, lower);
    assert_eq!(
        decisions,
        [Decision::Floor {
            rung: FLOOR,
            mean_mw: 200_000
        }]
    );
}
