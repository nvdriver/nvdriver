// SPDX-License-Identifier: MIT
//! The core clock of a Tesla P100 (GP100) in open loop, without a clock request to its PMU.
//!
//! The VBIOS leaves the four clocks of GP100 at their boot multipliers, in the fixed mode of
//! `SW_FREQ_REQ`, and nothing moves them after that while nobody asks the PMU's firmware to: the core
//! stays at 405 MHz. The registers are those of GV100 (see `gv100_p0_boost`), with GP100's step of
//! 405/32 MHz (see `nafll_clock`).
//!
//! This raises the multipliers and leaves both voltage regulators alone. So it stops at a clock that
//! the stock driver runs at the voltage that a P100 boots with, see [`MAX_NDIV`].
//!
//! Moving these clocks without the PMU is stock divergence SD-5140.
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// 1012.5 MHz, the highest core clock without a change of the voltage.
///
/// In the points that driver 580 asked of the PMU of two Tesla P100 PCIe 16 GB (97 points, recorded in
/// #2277 [O]) both rails stay on their lowest voltage up to NDIV 85 (1075.8 MHz), and that is not above
/// the voltage these cards boot with. The five multipliers below that are the margin for a card that
/// needs more.
pub const MAX_NDIV: u16 = 80;
/// At this temperature of the chip the clocks go back to those of the VBIOS.
pub const HOT_C: i32 = 80;
/// At this one they rise again.
pub const COOL_C: i32 = 70;

const BOOT_0: u32 = 0;
/// Bits 31:20 of `BOOT_0`, and the implementation below them: GP100.
const GP100: u32 = 0x130;
const NDIV: u32 = 0x1ff << 4;
/// The four requests as the VBIOS of a Tesla P100 PCIe 16 GB leaves them [O], in the order of `CLOCKS`.
/// Only these words are taken for the boot clocks. Another card's VBIOS, or a clock that an earlier
/// driver left elevated, is refused: its words would be the ones that stop() restores.
const VBIOS: [u32; 4] = [0x0020_020c, 0x0020_03cc, 0x0020_03cc, 0x0020_041c];
/// How far one move takes the core clock.
const STEP: u16 = 4;
/// Between two moves. A frequency lock loop of GV100 settles within this time (`gv100_p0_boost`).
const SETTLE_US: u32 = 1000;

/// One of the four frequency lock loops.
struct Clock {
    /// `SW_FREQ_REQ` of the loop.
    request: u32,
    /// Its share of the core clock. The VBIOS has these numbers in the clock program of P0
    /// (`gp100_clock_plan`), and the stock driver's points follow them.
    percent: u32,
}

/// The core clock (GPC) first, then LTC, XBAR and SYS.
const CLOCKS: [Clock; 4] = [
    Clock {
        request: 0x0013_2a58,
        percent: 100,
    },
    Clock {
        request: 0x0013_6258,
        percent: 97,
    },
    Clock {
        request: 0x0013_6458,
        percent: 99,
    },
    Clock {
        request: 0x0013_6e58,
        percent: 90,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Register(NvStatus),
    /// Not a GP100, or it does not answer: `BOOT_0`.
    Chip(u32),
    /// A request that this driver did not find or leave like this: its register and its word. Nothing
    /// was written after it was read.
    Request(u32, u32),
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Register(status)
    }
}

/// The clocks of one card that this driver moves.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenLoop {
    /// The requests as the VBIOS left them.
    boot: [u32; CLOCKS.len()],
    /// The request of each clock as it was last written, or as it was found. A write that broke off
    /// after it was issued counts as written, so the next move starts from what the card holds.
    last: [u32; CLOCKS.len()],
    /// The one that was asked for.
    wanted: u16,
}

const fn ndiv(word: u32) -> u16 {
    ((word & NDIV) >> 4) as u16
}

impl OpenLoop {
    /// Reads what the VBIOS left and refuses any other word. Writes nothing. `wanted` is limited to
    /// [`MAX_NDIV`].
    pub fn find<I: RegisterIo>(io: &mut I, wanted: u16) -> Result<Self, Error> {
        let chip = io.read32(BOOT_0)?;
        if chip >> 20 != GP100 {
            return Err(Error::Chip(chip));
        }
        let mut boot = [0; CLOCKS.len()];
        for (index, word) in boot.iter_mut().enumerate() {
            let request = CLOCKS[index].request;
            *word = io.read32(request)?;
            // A clock that something else moves, or that an earlier driver left elevated.
            if *word != VBIOS[index] {
                return Err(Error::Request(request, *word));
            }
        }
        Ok(Self {
            boot,
            last: boot,
            wanted: wanted.min(MAX_NDIV).max(ndiv(boot[0])),
        })
    }

    /// The multiplier of the core clock now.
    pub const fn ndiv(&self) -> u16 {
        self.now()
    }

    /// The multiplier of the core clock as it was last written.
    const fn now(&self) -> u16 {
        ndiv(self.last[0])
    }

    /// The request of clock `index` for a core clock: never below what the VBIOS left.
    fn word(&self, index: usize, core: u16) -> u32 {
        let boot = self.boot[index];
        let share = (u32::from(core) * CLOCKS[index].percent / 100) as u16;
        boot & !NDIV | u32::from(share.max(ndiv(boot))) << 4
    }

    /// One move. The clocks that follow rise before the core clock and fall after it.
    fn step<I: RegisterIo>(&mut self, io: &mut I, core: u16) -> Result<(), Error> {
        let up = core > self.now();
        for n in 0..CLOCKS.len() {
            let index = if up { CLOCKS.len() - 1 - n } else { n };
            let request = CLOCKS[index].request;
            let new = self.word(index, core);
            let found = io.read32(request)?;
            // A move that broke off has left some of the clocks at the new multiplier.
            if found != self.last[index] && found != new {
                return Err(Error::Request(request, found));
            }
            io.write32(request, new)?;
            self.last[index] = new;
            let kept = io.read32(request)?;
            if kept != new {
                return Err(Error::Request(request, kept));
            }
        }
        Ok(())
    }

    fn go<I: RegisterIo>(
        &mut self,
        io: &mut I,
        core: u16,
        delay_us: &mut impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        while self.now() != core {
            let next = if core > self.now() {
                core.min(self.now() + STEP)
            } else {
                core.max(self.now().saturating_sub(STEP))
            };
            self.step(io, next)?;
            delay_us(io, SETTLE_US);
        }
        Ok(())
    }

    /// Moves the clocks to where they belong at this temperature of the chip. Without a temperature that
    /// is where the VBIOS had them.
    pub fn settle<I: RegisterIo>(
        &mut self,
        io: &mut I,
        celsius: Option<i32>,
        mut delay_us: impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        let boot = ndiv(self.boot[0]);
        let core = match celsius {
            Some(celsius) if celsius <= COOL_C => self.wanted,
            Some(celsius) if celsius < HOT_C => self.now(),
            _ => boot,
        };
        self.go(io, core, &mut delay_us)
    }

    /// Puts the requests back as they were found, also after an error of a move.
    pub fn stop<I: RegisterIo>(
        &mut self,
        io: &mut I,
        mut delay_us: impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        let boot = ndiv(self.boot[0]);
        // The steps end early where a move broke off, and there is no step to make if that was the first
        // one. Lower is safe in one move, so write every request that is not back yet and look.
        let _ = self.go(io, boot, &mut delay_us);
        for (clock, word) in CLOCKS.iter().zip(self.boot) {
            if io.read32(clock.request)? != word {
                io.write32(clock.request, word)?;
                let kept = io.read32(clock.request)?;
                if kept != word {
                    return Err(Error::Request(clock.request, kept));
                }
            }
        }
        self.last = self.boot;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{collections::BTreeMap, vec, vec::Vec};

    /// The words of a Tesla P100 PCIe 16 GB after its VBIOS [O].
    const FOUND: [(u32, u32); 4] = [
        (CLOCKS[0].request, VBIOS[0]),
        (CLOCKS[1].request, VBIOS[1]),
        (CLOCKS[2].request, VBIOS[2]),
        (CLOCKS[3].request, VBIOS[3]),
    ];

    struct Card {
        words: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        /// This register drops its writes.
        stuck: Option<u32>,
        /// The write to this register lands, and its next read fails.
        break_after_write: Option<u32>,
        /// This register's next read fails.
        unread: Option<u32>,
    }

    impl Card {
        fn new() -> Self {
            let mut words: BTreeMap<u32, u32> = FOUND.into_iter().collect();
            words.insert(0, 0x1300_00a1);
            Self {
                words,
                writes: vec![],
                stuck: None,
                break_after_write: None,
                unread: None,
            }
        }

        fn multipliers(&self) -> [u16; 4] {
            CLOCKS.map(|clock| ndiv(self.words[&clock.request]))
        }
    }

    impl RegisterIo for Card {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.unread == Some(offset) {
                self.unread = None;
                return Err(NvStatus(0x51));
            }
            Ok(self.words[&offset])
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert!(
                self.words.contains_key(&offset) && offset != 0,
                "{offset:#x} is not a clock"
            );
            self.writes.push((offset, value));
            if self.stuck != Some(offset) {
                self.words.insert(offset, value);
            }
            if self.break_after_write == Some(offset) {
                self.break_after_write = None;
                self.unread = Some(offset);
            }
            Ok(())
        }
    }

    fn nap(_: &mut Card, _: u32) {}

    #[test]
    fn a_cool_card_gets_the_wanted_clock_and_the_others_follow() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        assert!(card.writes.is_empty());
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
        // Only the multiplier has changed.
        for (register, found) in FOUND {
            assert_eq!(card.words[&register] & !NDIV, found & !NDIV);
        }
    }

    #[test]
    fn no_move_is_longer_than_a_step_and_the_core_clock_is_last_up_and_first_down() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        let core = |writes: &[(u32, u32)]| {
            writes
                .iter()
                .filter(|w| w.0 == CLOCKS[0].request)
                .map(|w| ndiv(w.1))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            core(&card.writes),
            (9..=20).map(|n| n * 4).collect::<Vec<_>>()
        );
        assert!(card
            .writes
            .chunks(4)
            .all(|step| step[3].0 == CLOCKS[0].request));
        card.writes.clear();
        clocks.stop(&mut card, nap).unwrap();
        assert_eq!(
            core(&card.writes),
            (8..=19).rev().map(|n| n * 4).collect::<Vec<_>>()
        );
        assert!(card
            .writes
            .chunks(4)
            .all(|step| step[0].0 == CLOCKS[0].request));
        assert_eq!(
            FOUND.map(|(register, _)| card.words[&register]),
            FOUND.map(|found| found.1)
        );
    }

    #[test]
    fn a_clock_that_needs_more_voltage_is_not_set() {
        let mut card = Card::new();
        for wanted in [81, 105, u16::MAX] {
            let mut clocks = OpenLoop::find(&mut card, wanted).unwrap();
            clocks.settle(&mut card, Some(40), nap).unwrap();
            assert_eq!(clocks.ndiv(), MAX_NDIV);
            clocks.stop(&mut card, nap).unwrap();
        }
        // Nor one below the VBIOS's.
        let mut clocks = OpenLoop::find(&mut card, 0).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(clocks.ndiv(), 32);
    }

    #[test]
    fn a_hot_card_goes_back_until_it_is_cool() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        let mut at = |celsius| {
            clocks.settle(&mut card, celsius, nap).unwrap();
            clocks.ndiv()
        };
        assert_eq!(at(Some(75)), 32, "not cool yet");
        assert_eq!(at(Some(COOL_C)), 80);
        assert_eq!(at(Some(HOT_C - 1)), 80);
        assert_eq!(at(Some(HOT_C)), 32);
        assert_eq!(at(Some(HOT_C - 1)), 32);
        assert_eq!(at(Some(COOL_C)), 80);
        assert_eq!(at(None), 32, "no temperature");
    }

    #[test]
    fn another_chip_or_a_clock_that_something_else_moves_is_left_alone() {
        for (register, word) in [
            (0, 0x1400_00a1),
            (0, 0x1320_00a1),
            (0, u32::MAX),
            (CLOCKS[0].request, 0x00f0_06a4), // the stock driver's word under load
            (CLOCKS[2].request, 0xbadf_1100),
            (CLOCKS[1].request, 0x0020_000c),
            (CLOCKS[0].request, 0x0020_050c), // left at NDIV 80
        ] {
            let mut card = Card::new();
            card.words.insert(register, word);
            let error = if register == 0 {
                Error::Chip(word)
            } else {
                Error::Request(register, word)
            };
            assert_eq!(OpenLoop::find(&mut card, 80), Err(error));
            assert!(card.writes.is_empty());
        }
    }

    #[test]
    fn a_request_that_changed_or_did_not_change_ends_the_move() {
        // Somebody else wrote it.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.words.insert(CLOCKS[1].request, 0x0020_064c);
        let error = Error::Request(CLOCKS[1].request, 0x0020_064c);
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        assert!(card.multipliers()[0] == 32);
        clocks.stop(&mut card, nap).unwrap();
        assert_eq!(card.multipliers(), [32, 60, 60, 65]);

        // The core clock does not take the write: the others go back.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.stuck = Some(CLOCKS[0].request);
        let error = Error::Request(CLOCKS[0].request, FOUND[0].1);
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        clocks.stop(&mut card, nap).unwrap();
        assert_eq!(card.multipliers(), [32, 60, 60, 65]);
    }

    #[test]
    fn a_failed_readback_of_the_core_clock_is_settled_from_the_word_it_holds() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.break_after_write = Some(CLOCKS[0].request);
        let error = Error::Register(NvStatus(0x51));
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        assert_eq!((clocks.ndiv(), card.multipliers()[0]), (36, 36));
        // Hot again: down to the VBIOS's clocks from where the core is.
        clocks.settle(&mut card, Some(HOT_C), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
        // Cool again: up to the wanted clock.
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
    }

    #[test]
    fn a_clock_that_cannot_be_put_back_is_an_error() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        card.stuck = Some(CLOCKS[0].request);
        let error = Error::Request(CLOCKS[0].request, card.words[&CLOCKS[0].request]);
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
    }
}
