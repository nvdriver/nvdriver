// Session attachment (`gm107_p0_attach`), on the register mock of the transition tests.

use super::*;
use crate::gpu::gm107_p0_attach::{cause_words, verify_unconfirmed, Attachment, State};

const DEVICE: u16 = 0x1380;
const SUBSYSTEM: u32 = 0x3751_3842;
fn started(io: &mut Io) -> Attachment {
    let mut attachment = Attachment::new(true);
    attachment.start(io, DEVICE, SUBSYSTEM, |_| {});
    attachment
}

/// A boosted session with the event log cleared.
fn boosted_session() -> (Io, Attachment) {
    let mut io = Io::default();
    let attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Boosted);
    assert_eq!(io.regs[&PWM_DUTY], BOOST_DUTY);
    io.events.clear();
    (io, attachment)
}

#[test]
fn off_by_default_never_touches_a_register() {
    let mut io = Io::default();
    let mut attachment = Attachment::new(false);
    assert!(!attachment.wants_start());
    assert_eq!(
        attachment.start(&mut io, DEVICE, SUBSYSTEM, |_| {}),
        State::Off
    );
    assert!(!attachment.restore_due());
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Off);
    assert_eq!(attachment.no_access(), State::Off);
    assert!(io.events.is_empty());
    assert_eq!(cause_words(attachment.cause()), [0; 3]);
}

#[test]
fn another_board_is_refused_by_the_library_without_register_access() {
    for (device, subsystem) in [(0x1380, 0x3751_1043), (0x13bc, SUBSYSTEM), (0x1b06, 0)] {
        let mut io = Io::default();
        let mut attachment = Attachment::new(true);
        assert_eq!(
            attachment.start(&mut io, device, subsystem, |_| {}),
            State::Refused
        );
        assert_eq!(attachment.cause(), Some(ClockError::UnsupportedBoard));
        assert_eq!(cause_words(attachment.cause()), [1, 0, 0]);
        assert!(!attachment.state().is_failure());
        assert!(!attachment.restore_due());
        assert_eq!(attachment.stop(&mut io, |_| {}), State::Refused);
        assert!(io.events.is_empty());
    }
}

#[test]
fn an_unqualified_entry_state_is_refused_without_a_write() {
    let mut io = Io::default();
    io.regs.insert(GPC_COEFF, 0x21308);
    let mut attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Refused);
    assert_eq!(cause_words(attachment.cause()), [3, GPC_COEFF, 0x21308]);
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Refused);
    assert!(writes(&io).is_empty());
    assert_fallback(&io);
}

#[test]
fn a_session_boosts_once() {
    let (mut io, mut attachment) = boosted_session();
    assert!(!attachment.wants_start());
    assert!(attachment.restore_due());
    assert_eq!(
        attachment.start(&mut io, DEVICE, SUBSYSTEM, |_| {}),
        State::Boosted
    );
    assert!(io.events.is_empty());
}

/// Every exit of a session ends in `stop` or `no_access`; whichever comes first is the only one
/// that acts.
#[test]
fn the_restore_runs_exactly_once() {
    let (clean, _) = clean_restore();
    let clean: Vec<_> = clean.into_iter().map(|(_, write)| write).collect();

    let (mut io, mut attachment) = boosted_session();
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
    assert!(!attachment.state().is_failure());
    assert_eq!(writes(&io), clean);
    assert_fallback(&io);
    io.events.clear();
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
    assert_eq!(attachment.no_access(), State::Restored);
    assert_eq!(
        attachment.start(&mut io, DEVICE, SUBSYSTEM, |_| {}),
        State::Restored
    );
    assert!(io.events.is_empty());
    // A confirmed restore clears the saved state.
    assert!(!attachment.ends_unconfirmed());
}

/// A boosted session whose restore failed at `MUX`: the device as that session left it, with
/// the write fault removed. The session ends unconfirmed and its saved state is dropped.
fn failed_session() -> Io {
    let (mut io, mut attachment) = boosted_session();
    io.drop_write = Some((MUX, 1));
    assert_eq!(attachment.stop(&mut io, |_| {}), State::RestoreFailed);
    assert!(attachment.ends_unconfirmed());
    io.drop_write = None;
    io.events.clear();
    io
}

#[test]
fn a_failed_restore_is_recorded_and_not_repeated() {
    let (mut io, mut attachment) = boosted_session();
    io.drop_write = Some((MUX, 1));
    assert_eq!(attachment.stop(&mut io, |_| {}), State::RestoreFailed);
    assert!(attachment.state().is_failure());
    assert_ne!(attachment.state(), State::Restored);
    assert_eq!(
        attachment.cause(),
        Some(ClockError::Readback {
            offset: MUX,
            value: 5
        })
    );
    assert_eq!(cause_words(attachment.cause()), [3, MUX, 5]);
    // The library leaves the raised voltage in place when the routes are not confirmed.
    assert_eq!(io.regs[&PWM_DUTY], BOOST_DUTY);

    io.drop_write = None;
    io.events.clear();
    assert!(!attachment.restore_due());
    assert_eq!(attachment.stop(&mut io, |_| {}), State::RestoreFailed);
    assert_eq!(attachment.no_access(), State::RestoreFailed);
    assert!(io.events.is_empty());
    // The saved state is kept for the device's next session.
    assert!(attachment.ends_unconfirmed());
}

#[test]
fn a_lost_device_gets_no_register_access() {
    let (mut io, mut attachment) = boosted_session();
    assert_eq!(attachment.no_access(), State::Lost);
    assert!(attachment.state().is_failure());
    assert!(!attachment.restore_due());
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Lost);
    assert!(io.events.is_empty());
    assert!(attachment.ends_unconfirmed());

    // Before the boost: nothing is started later either.
    let mut attachment = Attachment::new(true);
    assert_eq!(attachment.no_access(), State::Refused);
    assert_eq!(
        attachment.start(&mut io, DEVICE, SUBSYSTEM, |_| {}),
        State::Refused
    );
    assert!(io.events.is_empty());
}

#[test]
fn a_failed_transition_that_recovered_leaves_nothing_to_restore() {
    let mut io = Io {
        unlocked: Some(GPC_PLL),
        ..Io::default()
    };
    let mut attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Recovered);
    assert!(!attachment.state().is_failure());
    assert_eq!(cause_words(attachment.cause()), [4, GPC_PLL, 0]);
    assert_fallback(&io);
    io.events.clear();
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Recovered);
    assert!(io.events.is_empty());
}

#[test]
fn an_unrecovered_transition_is_a_failure_and_restores_once_at_the_end() {
    let mut io = Io {
        completion: 0,
        drop_write: Some((MUX, 0)),
        ..Io::default()
    };
    let mut attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Unrecovered);
    assert!(attachment.state().is_failure());
    assert_eq!(cause_words(attachment.cause()), [3, MUX, 1]);
    assert!(attachment.restore_due());

    io.drop_write = None;
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
    assert_fallback(&io);
    io.events.clear();
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
    assert!(io.events.is_empty());
}

#[test]
fn a_register_access_error_reports_its_status() {
    let mut io = Io {
        fail_read: Some(1),
        ..Io::default()
    };
    let attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Refused);
    assert_eq!(
        cause_words(attachment.cause()),
        [2, BOOT0, NvStatus::INVALID_ARGUMENT.0]
    );
}

// A session that ends without a confirmed restore leaves only a fact for the device. The next
// bring-up owes the read-only check; no later session writes the old entry state.

#[test]
fn a_confirmed_restore_ends_the_session_confirmed() {
    let (mut io, mut attachment) = boosted_session();
    assert!(attachment.ends_unconfirmed());
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
    assert!(!attachment.ends_unconfirmed());
}

#[test]
fn access_refused_during_a_restore_ends_the_session_unconfirmed() {
    // The register backend starts to refuse (suspend revocation) after the first restore
    // write: a failed restore, never a confirmed one.
    let (mut io, mut attachment) = boosted_session();
    io.fail_after_write = Some(io.write_count + 1);
    assert_eq!(attachment.stop(&mut io, |_| {}), State::RestoreFailed);
    assert!(attachment.state().is_failure());
    assert_eq!(cause_words(attachment.cause())[0], 2);
    assert!(attachment.ends_unconfirmed());
}

#[test]
fn the_check_after_an_unconfirmed_session_only_reads() {
    // The device still as the failed restore left it: not verified, nothing written.
    let mut io = failed_session();
    let (state, cause) = verify_unconfirmed(&mut io, DEVICE, SUBSYSTEM);
    assert_eq!(state, State::Unverified);
    assert!(state.is_failure());
    assert_eq!(cause_words(cause)[0], 3);
    assert!(writes(&io).is_empty());

    // The same check again in a later bring-up: still not verified, still nothing written.
    let (state, _) = verify_unconfirmed(&mut io, DEVICE, SUBSYSTEM);
    assert_eq!(state, State::Unverified);
    assert!(writes(&io).is_empty());

    // A device that presents the admitted entry state (for example after a reset): verified
    // by read-back, nothing written, and not reported as restored.
    let mut io = Io::default();
    let (state, cause) = verify_unconfirmed(&mut io, DEVICE, SUBSYSTEM);
    assert_eq!(state, State::Verified);
    assert!(!state.is_failure() && cause.is_none());
    assert_ne!(state, State::Restored);
    assert!(writes(&io).is_empty());
}

/// GM107's die sensor: `NV_THERM_TEMP1_SENSOR_TSENSE_0` (`DieSensor::Single`).
const SENSOR: u32 = 0x0200f8;

/// A `0x200f8` word: `valid` in bits 30:29, the temperature in 1/32 °C as signed 9.5 fixed
/// point in bits 16:3.
const fn sensor_word(valid: u32, thirty_seconds: i32) -> u32 {
    (valid << 29) | (((thirty_seconds as u32) << 3) & 0x1_fff8)
}

#[test]
fn the_temperature_comes_from_the_die_sensor_of_the_chip() {
    let boot0 = Io::default().regs[&BOOT0];
    assert_eq!(DieSensor::for_pmc_boot0(boot0), Some(DieSensor::Single));
    assert_eq!(DieSensor::Single.register(), SENSOR);
}

#[test]
fn a_session_boosts_only_on_a_valid_temperature_within_the_limits() {
    let limit = BOOST_ADMIT_MAX_C * 32;
    for (raw, admitted) in [
        (sensor_word(1, limit), true),
        // Whole degrees round down: 70 31/32 °C is 70 °C.
        (sensor_word(1, limit + 31), true),
        (sensor_word(3, limit), true),
        (sensor_word(1, 32), true),
        (sensor_word(1, limit + 32), false),
        (sensor_word(1, 125 * 32), false),
        // Valid readings of a chip that is too cold: below 1 °C, and negative.
        (sensor_word(1, 0), false),
        (sensor_word(1, 31), false),
        (sensor_word(1, -5 * 32), false),
        // Not readings: bits 30:29 clear (stock's INVALID_STATE), above 125 °C, a PRI error
        // and bus loss.
        (sensor_word(0, 45 * 32), false),
        (sensor_word(1, 126 * 32), false),
        (0, false),
        (0xbadf_1100, false),
        (u32::MAX, false),
    ] {
        let mut io = Io::default();
        io.regs.insert(SENSOR, raw);
        let mut attachment = started(&mut io);
        if admitted {
            assert_eq!(attachment.state(), State::Boosted, "raw {raw:#x}");
            assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
            continue;
        }
        // Refused before the first write: nothing to restore, the session goes on unboosted.
        assert_eq!(attachment.state(), State::Refused, "raw {raw:#x}");
        assert_eq!(cause_words(attachment.cause()), [3, SENSOR, raw]);
        assert!(!attachment.state().is_failure());
        assert!(!attachment.restore_due() && !attachment.ends_unconfirmed());
        assert_eq!(attachment.stop(&mut io, |_| {}), State::Refused);
        assert!(writes(&io).is_empty(), "raw {raw:#x}");
        assert_fallback(&io);
    }
}

#[test]
fn a_chip_without_a_modelled_die_sensor_is_refused() {
    // BOOT0 changes to GV100 (not in the chip profiles) between the entry state and the
    // temperature: no sensor, no reading, no write.
    const GV100_BOOT0: u32 = 0x1400_00a1;
    assert_eq!(DieSensor::for_pmc_boot0(GV100_BOOT0), None);
    let mut io = Io {
        read_once: Some((BOOT0, 2, GV100_BOOT0)),
        ..Io::default()
    };
    let attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Refused);
    assert_eq!(cause_words(attachment.cause()), [3, BOOT0, GV100_BOOT0]);
    assert!(!io
        .events
        .iter()
        .any(|e| matches!(e, Event::Read(SENSOR, _))));
    assert!(writes(&io).is_empty());
}

#[test]
fn the_temperature_is_read_once_after_the_entry_state_and_before_the_first_write() {
    let mut io = Io::default();
    assert_eq!(started(&mut io).state(), State::Boosted);
    let reads: Vec<usize> = io
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::Read(SENSOR, _)))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(reads.len(), 1);
    let first_write = io
        .events
        .iter()
        .position(|e| matches!(e, Event::Write(..)))
        .unwrap();
    assert!(reads[0] < first_write);
    assert!(io.events[..reads[0]]
        .iter()
        .any(|e| matches!(e, Event::Read(HUBK06_DIVIDER, _))));
}

#[test]
fn the_check_after_an_unconfirmed_session_does_not_read_the_temperature() {
    // The read-only check confirms the clocks only; a hot device is still verified.
    let mut io = Io::default();
    io.regs.insert(SENSOR, sensor_word(1, 100 * 32));
    assert_eq!(
        verify_unconfirmed(&mut io, DEVICE, SUBSYSTEM).0,
        State::Verified
    );
    assert!(!io
        .events
        .iter()
        .any(|e| matches!(e, Event::Read(SENSOR, _))));
}

#[test]
fn the_check_fails_closed_on_a_register_error() {
    let mut io = Io {
        fail_read: Some(1),
        ..Io::default()
    };
    let (state, cause) = verify_unconfirmed(&mut io, DEVICE, SUBSYSTEM);
    assert_eq!(state, State::Unverified);
    assert_eq!(cause_words(cause)[0], 2);
    assert!(writes(&io).is_empty());
}

#[test]
fn no_later_session_writes_an_earlier_entry_state() {
    // The boost attachment of a new session starts empty: it has no restore to run, so the
    // entry state of the failed session cannot be written again. On the unrestored device its
    // boost is refused by the library's admission, without a write.
    let mut io = failed_session();
    for enabled in [false, true] {
        let mut attachment = Attachment::new(enabled);
        assert!(!attachment.restore_due() && !attachment.ends_unconfirmed());
        assert_eq!(attachment.stop(&mut io, |_| {}), State::Off);
        let state = attachment.start(&mut io, DEVICE, SUBSYSTEM, |_| {});
        assert_eq!(state, if enabled { State::Refused } else { State::Off });
        assert!(writes(&io).is_empty());
    }
}

#[test]
fn after_a_verified_check_a_session_boosts_and_restores_as_usual() {
    let mut io = Io::default();
    assert_eq!(
        verify_unconfirmed(&mut io, DEVICE, SUBSYSTEM).0,
        State::Verified
    );
    let mut attachment = started(&mut io);
    assert_eq!(attachment.state(), State::Boosted);
    assert_eq!(attachment.stop(&mut io, |_| {}), State::Restored);
    assert_fallback(&io);
    assert!(!attachment.ends_unconfirmed());
}
