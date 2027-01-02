//! Reset of the NVLink unit through `NV_PMC_ENABLE` before a GMCAPI GSP-RM starts on Turing. Shown to be needed for
//! 620.73.04; 615.71.09 and 621.73.03 get the reset too, untested.
//!
//! GSP-RM only masks the interrupts of the NVLink controller MINION at unload on Turing, so MINION keeps running. The
//! next GSP-RM (620.73.04; 620.85.02 has matching code) finds it running and never fetches its image. After a sleep the
//! power is gone, GSP-RM wants to load the image, but the files of its boot are freed by then: it fails with status 0x75
//! and does not come back. From GA100 on GSP-RM resets the unit itself at unload. Evidence:
//! `reports/gsp-620-nvlink-minion-rea/`.
use crate::gpu::bar0_poll::{is_pri_fault_word, read32_checked};
use crate::gpu::intr_routing::for_each_ptop_chain;
use crate::gpu::legacy_hal::mmu_v1::NV_PTOP_DEVICE_INFO_BASE;
use crate::gpu::mc_reset::PMC_ENABLE;
use crate::gpu::nvlink_gv100::{
    dlpl_base, DLPL_LINK_STATE, IOCTRL_BASE, IOCTRL_RESET, LINK_STATE_HWCFG, LINK_STATE_INIT,
    LINK_STATE_SWCFG, MINION_STATUS,
};
use crate::gpu::registers::RegisterIo;
use crate::rmapi::status::INVALID_STATE;
use nv_rs_abi::NvStatus;

/// `NV_PTOP_DEVICE_INFO_TYPE_ENUM_IOCTRL`: the NVLink unit.
const IOCTRL: u32 = 0x12;
/// Time the unit stays off, and time it gets afterwards. GSP-RM waits 8 us at both places in its own reset.
const SETTLE_US: u32 = 20;
/// The links of the unit on Turing, and the bit of the first one in the unit's reset register. It is set when the link is
/// out of reset (580.178.04 `_nv038059rm`, GSP-RM 620.73.04 `0x4978000`).
const LINKS: u8 = 2;
const LINK0_OUT_OF_RESET: u32 = 1 << 8;

/// Where the device table places the NVLink unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unit {
    pub base: u32,
    /// Bit number in `NV_PMC_ENABLE`.
    pub reset_bit: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The device table names no NVLink unit with a reset bit.
    NoUnit,
    /// The unit was off already; nothing was changed.
    Off(Unit),
    /// MINION is not running, as after power-on; nothing was changed.
    NotRunning,
    /// A link is up, so the unit is left alone: the reset would drop that link.
    LinkActive(Unit),
    /// Turned off and on again, and MINION stopped. Holds its status before.
    Reset { unit: Unit, before: u32 },
    /// Turned off and on again, but MINION is not confirmed as stopped. Holds what the status read gave, all ones if the
    /// read failed.
    Unconfirmed { unit: Unit, after: u32 },
    /// Turned off, and `NV_PMC_ENABLE` does not show it on again.
    LeftOff(Unit),
}

/// The first IOCTRL record with an address and a reset bit. `nvlink_gv100::first_ioctrl_base` follows stock's GV100
/// walk, which needs the type word before the address and does not look at the reset bit.
fn find<R: RegisterIo>(io: &mut R) -> Result<Option<Unit>, NvStatus> {
    let mut unit = None;
    for_each_ptop_chain(
        |i| io.read32(NV_PTOP_DEVICE_INFO_BASE + 4 * i).ok(),
        |chain| {
            if let (Some(IOCTRL), Some(data), Some(enumeration)) =
                (chain.device_type, chain.data, chain.enumeration)
            {
                let base = data & 0x00ff_f000;
                if unit.is_none() && base != 0 && enumeration & 4 != 0 {
                    unit = Some(Unit {
                        base,
                        reset_bit: (enumeration >> 9) & 0x1f,
                    });
                }
            }
        },
    )
    .map_err(|_| INVALID_STATE)?;
    Ok(unit)
}

/// Whether a link in this state is not trained. The other states are ACTIVE, SLEEP, two of recovery and TRAIN
/// (`NV_NVLDL_TOP_LINK_STATE` of the NVSwitch lr10, `dev_nvldl_ip.h` in the open 620.85.02; Turing's is not published).
fn is_down(state: u8) -> bool {
    const FAULT: u8 = 4;
    matches!(
        state,
        LINK_STATE_INIT | LINK_STATE_HWCFG | LINK_STATE_SWCFG | FAULT
    )
}

/// Turns the NVLink unit off and on again if MINION runs and no link is up (stock divergence SD-5338). An error means
/// that nothing was changed.
pub fn reset_running_minion<R: RegisterIo>(
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<Outcome, NvStatus> {
    let Some(unit) = find(io)? else {
        return Ok(Outcome::NoUnit);
    };
    let enabled = read32_checked(io, PMC_ENABLE)?;
    let bit = 1 << unit.reset_bit;
    if enabled & bit == 0 {
        return Ok(Outcome::Off(unit));
    }
    let status = unit.base + (MINION_STATUS - IOCTRL_BASE);
    let before = read32_checked(io, status)?;
    // GSP-RM takes 1 for a running MINION; any other state after a start is reset too
    if before & 0xff == 0 {
        return Ok(Outcome::NotRunning);
    }
    // As GSP-RM 620.73.04 at 0x4986c8c: only links out of reset have a state. Without a bridge a TU104 holds both in
    // reset, and their registers read 0xbadf5602 and 0xbadf5601.
    let resets = read32_checked(io, unit.base + (IOCTRL_RESET - IOCTRL_BASE))?;
    for link in (0..LINKS).filter(|link| resets & (LINK0_OUT_OF_RESET << link) != 0) {
        let state = read32_checked(io, dlpl_base(link) + DLPL_LINK_STATE)?;
        if !is_down(state as u8) {
            return Ok(Outcome::LinkActive(unit));
        }
    }
    io.write32(PMC_ENABLE, enabled & !bit)?;
    // reading back pushes the write out before the delay; whatever it gives, the unit is turned on again
    let _ = io.read32(PMC_ENABLE);
    delay_us(SETTLE_US);
    let on = io
        .write32(PMC_ENABLE, enabled)
        .and_then(|()| read32_checked(io, PMC_ENABLE));
    if !matches!(on, Ok(v) if v & bit != 0) {
        return Ok(Outcome::LeftOff(unit));
    }
    delay_us(SETTLE_US);
    Ok(match io.read32(status) {
        // a PRI error word can end in 0
        Ok(after) if after & 0xff == 0 && !is_pri_fault_word(after) => {
            Outcome::Reset { unit, before }
        }
        after => Outcome::Unconfirmed {
            unit,
            after: after.unwrap_or(u32::MAX),
        },
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{cell::RefCell, rc::Rc, vec::Vec};

    /// The IOCTRL record of a Tesla P100's table after an empty word; the RTX 2080 names the same base and bit.
    const IOCTRL_RECORD: [u32; 4] = [0, 0x800b_320e, 0x8000_004b, 0x00a0_0001];
    const BIT: u32 = 1 << 25;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        Write(u32),
        ReadEnable,
        ReadStatus,
        Delay(u32),
    }
    use Event::*;

    struct Card {
        table: [u32; 64],
        enabled: u32,
        minion: u32,
        /// `NV_PMC_ENABLE` ignores the write that turns the unit on again.
        stuck_off: bool,
        /// The unit's reset register, and the DLPL states of the links.
        resets: u32,
        links: [u32; LINKS as usize],
        /// MINION's status after the reset.
        after: u32,
        /// This write (from 0) and the later ones fail.
        failing_write: usize,
        /// Reads of this register fail.
        failing_read: u32,
        writes: Vec<u32>,
        events: Rc<RefCell<Vec<Event>>>,
    }

    impl RegisterIo for Card {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                PMC_ENABLE => self.events.borrow_mut().push(ReadEnable),
                MINION_STATUS => self.events.borrow_mut().push(ReadStatus),
                _ => {}
            }
            if offset == self.failing_read {
                return Err(INVALID_STATE);
            }
            Ok(match offset {
                PMC_ENABLE => self.enabled,
                MINION_STATUS if self.enabled & BIT == 0 => 0xbadf_1100,
                MINION_STATUS => self.minion,
                IOCTRL_RESET => self.resets,
                _ => match (0..LINKS).find(|&link| dlpl_base(link) + DLPL_LINK_STATE == offset) {
                    Some(link) => self.links[usize::from(link)],
                    None => self.table[((offset - NV_PTOP_DEVICE_INFO_BASE) / 4) as usize],
                },
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert_eq!(offset, PMC_ENABLE);
            if self.writes.len() >= self.failing_write {
                return Err(INVALID_STATE);
            }
            self.writes.push(value);
            self.events.borrow_mut().push(Write(value));
            if value & BIT == 0 {
                self.minion = self.after;
            }
            if value & BIT == 0 || !self.stuck_off {
                self.enabled = value;
            }
            Ok(())
        }
    }

    fn card(record: &[u32], enabled: u32, minion: u32) -> Card {
        let mut table = [0; 64];
        table[..record.len()].copy_from_slice(record);
        Card {
            table,
            enabled,
            minion,
            // an RTX 2080 without a bridge
            resets: 0,
            links: [0xbadf_5602, 0xbadf_5601],
            stuck_off: false,
            after: 0,
            failing_write: usize::MAX,
            failing_read: u32::MAX,
            writes: Vec::new(),
            events: Rc::default(),
        }
    }

    const UNIT: Unit = Unit {
        base: 0x00a0_0000,
        reset_bit: 25,
    };

    #[test]
    fn a_running_minion_is_reset_and_the_other_engines_stay_on() {
        let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
        let events = io.events.clone();
        assert_eq!(
            reset_running_minion(&mut io, |us| events.borrow_mut().push(Delay(us))),
            Ok(Outcome::Reset {
                unit: UNIT,
                before: 1
            })
        );
        // each write is read back before its delay
        assert_eq!(
            *events.borrow(),
            [
                ReadEnable,
                ReadStatus,
                Write(0x4000_1101),
                ReadEnable,
                Delay(20),
                Write(0x4200_1101),
                ReadEnable,
                Delay(20),
                ReadStatus,
            ]
        );
    }

    #[test]
    fn a_unit_with_a_link_that_is_up_is_left_alone() {
        let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
        (io.resets, io.links[0]) = (0x100, 3);
        assert_eq!(
            reset_running_minion(&mut io, |_| ()),
            Ok(Outcome::LinkActive(UNIT))
        );
        // (reset register, state of link 1)
        let run = |resets, state, failing_read| {
            let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
            (io.resets, io.links[1], io.failing_read) = (resets, state, failing_read);
            let outcome = reset_running_minion(&mut io, |_| ());
            let reset = matches!(outcome, Ok(Outcome::Reset { .. }));
            assert_eq!(io.writes.is_empty(), !reset, "{resets:#x} {state:#x}");
            outcome
        };
        const NONE: u32 = u32::MAX;
        // active, asleep, in recovery, in training
        for state in [3, 5, 8, 0xb] {
            assert_eq!(run(0x200, state, NONE), Ok(Outcome::LinkActive(UNIT)));
        }
        // out of reset without a readable state, and an unreadable reset register
        for (resets, state) in [
            (0x200, 0xbadf_5602),
            (0x200, NONE),
            (0xbadf_1100, 0),
            (NONE, 0),
        ] {
            assert_eq!(run(resets, state, NONE), Err(INVALID_STATE));
        }
        for register in [IOCTRL_RESET, dlpl_base(1) + DLPL_LINK_STATE] {
            assert_eq!(run(0x200, 0, register), Err(INVALID_STATE));
        }
        // down or in fault; in reset, whatever the state reads
        for (resets, state) in [
            (0x200, 0),
            (0x200, 1),
            (0x200, 2),
            (0x200, 4),
            (0, 0xbadf_5603),
            (0, NONE),
        ] {
            let outcome = run(resets, state, NONE);
            assert!(
                matches!(outcome, Ok(Outcome::Reset { .. })),
                "{resets:#x} {state:#x}"
            );
        }
    }

    #[test]
    fn nothing_is_written_without_a_running_minion() {
        let no_reset_bit = [0, 0x800b_320a, 0x8000_004b, 0x00a0_0001];
        let no_base = [0, 0x800b_320e, 0x8000_004b, 1];
        let mut open_record = [0; 64];
        open_record[63] = 0x8000_004b;
        for (record, enabled, minion, expected) in [
            (&IOCTRL_RECORD[..], 0x4200_1101, 0, Ok(Outcome::NotRunning)),
            (&IOCTRL_RECORD[..], 0x4000_1101, 1, Ok(Outcome::Off(UNIT))),
            (&no_reset_bit[..], 0x4200_1101, 1, Ok(Outcome::NoUnit)),
            (&no_base[..], 0x4200_1101, 1, Ok(Outcome::NoUnit)),
            (&[][..], 0x4200_1101, 1, Ok(Outcome::NoUnit)),
            (&[u32::MAX][..], 0x4200_1101, 1, Err(INVALID_STATE)),
            (&open_record[..], 0x4200_1101, 1, Err(INVALID_STATE)),
            (&IOCTRL_RECORD[..], u32::MAX, 1, Err(INVALID_STATE)),
            (
                &IOCTRL_RECORD[..],
                0x4200_1101,
                0xbadf_1100,
                Err(INVALID_STATE),
            ),
        ] {
            let mut io = card(record, enabled, minion);
            assert_eq!(reset_running_minion(&mut io, |_| ()), expected);
            assert!(io.writes.is_empty());
        }
        for register in [NV_PTOP_DEVICE_INFO_BASE, PMC_ENABLE, MINION_STATUS] {
            let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
            io.failing_read = register;
            assert_eq!(reset_running_minion(&mut io, |_| ()), Err(INVALID_STATE));
            assert!(io.writes.is_empty());
        }
    }

    #[test]
    fn the_first_usable_record_counts() {
        let mut two = [0; 8];
        two[..4].copy_from_slice(&IOCTRL_RECORD);
        two[4..].copy_from_slice(&[0, 0x800b_340e, 0x8000_004b, 0x00b0_0001]);
        let mut io = card(&two, 0x4200_1101, 0);
        assert_eq!(find(&mut io), Ok(Some(UNIT)));
    }

    #[test]
    fn a_unit_that_stays_off_and_a_minion_not_seen_stopped_are_reported() {
        let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
        io.stuck_off = true;
        assert_eq!(
            reset_running_minion(&mut io, |_| ()),
            Ok(Outcome::LeftOff(UNIT))
        );
        assert_eq!(io.writes, [0x4000_1101, 0x4200_1101]);

        // still running, and a PRI error word whose low byte is 0
        for after in [1, 0xbadf_1100, u32::MAX] {
            let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
            io.after = after;
            assert_eq!(
                reset_running_minion(&mut io, |_| ()),
                Ok(Outcome::Unconfirmed { unit: UNIT, after })
            );
            assert_eq!(io.enabled, 0x4200_1101);
        }
    }

    #[test]
    fn a_failed_write_is_an_error_before_the_unit_is_off_and_left_off_after() {
        let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
        io.failing_write = 0;
        assert_eq!(reset_running_minion(&mut io, |_| ()), Err(INVALID_STATE));
        assert_eq!(io.enabled, 0x4200_1101);

        let mut io = card(&IOCTRL_RECORD, 0x4200_1101, 1);
        io.failing_write = 1;
        assert_eq!(
            reset_running_minion(&mut io, |_| ()),
            Ok(Outcome::LeftOff(UNIT))
        );
    }
}
