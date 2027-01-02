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

/// Whose word is in each request. Every read and write of a request goes through here, and only a
/// word this driver left in a request makes the request its to write. It knows nothing of
/// temperatures, nor of where the clocks should go: that is the move below and, when the card is
/// hot, the thermal recovery of [`OpenLoop`].
///
/// A request holds the word this driver last read back from it, or the word of a write that went
/// out and has not been read back: that write may have landed or not. Any other word is somebody
/// else's, and no write goes on top of it. A move, or the readback of a write, that meets one gives
/// the request up: what this driver had there is gone, and the request is its own again only once
/// it holds the VBIOS's word.
#[derive(Debug, PartialEq, Eq)]
struct Ownership {
    /// The requests as the VBIOS left them.
    boot: [u32; CLOCKS.len()],
    /// The word that this driver last read back from each request: at first the VBIOS's.
    kept: [u32; CLOCKS.len()],
    /// The word of a write of this driver to each request that has not been read back yet. It is
    /// recorded before the write goes out.
    sent: [Option<u32>; CLOCKS.len()],
}

impl Ownership {
    const fn new(boot: [u32; CLOCKS.len()]) -> Self {
        Self {
            boot,
            kept: boot,
            sent: [None; CLOCKS.len()],
        }
    }

    /// The words of this driver that request `index` can hold.
    fn words(&self, index: usize) -> impl Iterator<Item = u32> {
        core::iter::once(self.kept[index]).chain(self.sent[index])
    }

    /// Takes what a read of request `index` found: a word of this driver is the one it holds now,
    /// which also settles a write that was not read back. Any other word is refused, and nothing
    /// changes.
    fn found(&mut self, index: usize, word: u32) -> Result<(), Error> {
        if !self.words(index).any(|ours| ours == word) {
            return Err(Error::Request(CLOCKS[index].request, word));
        }
        (self.kept[index], self.sent[index]) = (word, None);
        Ok(())
    }

    /// Reads request `index`, and refuses it if it holds a word of somebody else. Writes nothing.
    fn read<I: RegisterIo>(&mut self, io: &mut I, index: usize) -> Result<(), Error> {
        let word = io.read32(CLOCKS[index].request)?;
        self.found(index, word)
    }

    /// A move found a word of somebody else in request `index`.
    fn give_up(&mut self, index: usize) {
        (self.kept[index], self.sent[index]) = (self.boot[index], None);
    }

    /// Writes `word` to request `index`. It is recorded first: if the write lands and its readback
    /// fails, the request holds this word, and it is this driver's.
    fn send<I: RegisterIo>(&mut self, io: &mut I, index: usize, word: u32) -> Result<(), NvStatus> {
        self.sent[index] = Some(word);
        io.write32(CLOCKS[index].request, word)
    }

    /// Reads back the write of `word` to request `index`. The read comes after the write on the bus,
    /// so it finds what the request holds: `word`, the word before when the write was dropped, or a
    /// word of somebody else who wrote over it. That last one gives the request up, as a move that
    /// meets it does: neither word of this driver is in the request any more.
    fn confirm<I: RegisterIo>(&mut self, io: &mut I, index: usize, word: u32) -> Result<(), Error> {
        let request = CLOCKS[index].request;
        let kept = io.read32(request)?;
        if let Err(error) = self.found(index, kept) {
            self.give_up(index);
            return Err(error);
        }
        if kept != word {
            // The write was dropped.
            return Err(Error::Request(request, kept));
        }
        Ok(())
    }

    /// Puts request `index` back to its VBIOS word if it is not there, and reads it back. A request
    /// that holds a word of somebody else stays, and is an error; one that holds the VBIOS's word is
    /// this driver's again whoever wrote it. The settle time follows every write, also one that
    /// fails, so that a move which comes next starts after it.
    fn put_back<I: RegisterIo>(
        &mut self,
        io: &mut I,
        index: usize,
        delay_us: &mut impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        let word = self.boot[index];
        let found = io.read32(CLOCKS[index].request)?;
        if found == word {
            (self.kept[index], self.sent[index]) = (word, None);
            return Ok(());
        }
        self.found(index, found)?;
        let written = self.send(io, index, word);
        delay_us(io, SETTLE_US);
        written?;
        self.confirm(io, index, word)
    }
}

/// The clocks of one card that this driver moves.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenLoop {
    /// Whose word is in each request.
    own: Ownership,
    /// The multiplier of the core clock before the last move.
    now: u16,
    /// Where that move goes. While it is not `now`, a move has broken off, and each clock is at the
    /// one or at the other.
    target: u16,
    /// The one that was asked for.
    wanted: u16,
    /// A restore put the core clock back and broke off at another request. It is finished before
    /// anything moves.
    restoring: bool,
    /// The chip was hot, or without a temperature, and has not been cool since. The core clock belongs
    /// at the VBIOS's, also when the move there broke off and the chip is no longer hot.
    hot: bool,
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
        let now = ndiv(boot[0]);
        Ok(Self {
            own: Ownership::new(boot),
            now,
            target: now,
            wanted: wanted.min(MAX_NDIV).max(now),
            restoring: false,
            hot: false,
        })
    }

    /// The multiplier of the core clock now: the higher one while a move has broken off.
    pub fn ndiv(&self) -> u16 {
        self.now.max(self.target)
    }

    /// The request of clock `index` for a core clock: never below what the VBIOS left.
    fn word(&self, index: usize, core: u16) -> u32 {
        let boot = self.own.boot[index];
        let share = (u32::from(core) * CLOCKS[index].percent / 100) as u16;
        boot & !NDIV | u32::from(share.max(ndiv(boot))) << 4
    }

    /// Moves the clocks to where they belong at this temperature of the chip. Without a temperature that
    /// is where the VBIOS had them.
    pub fn settle<I: RegisterIo>(
        &mut self,
        io: &mut I,
        celsius: Option<i32>,
        mut delay_us: impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        // Before anything that can fail: the next temperature may be between the two.
        let cool = self.sample(celsius);
        if self.restore_due() {
            // A hot card goes straight to the restore: it checks each request before it writes it
            // and puts the core clock back first, so a follower that is still refused does not keep
            // the core clock and the others raised. A card that is not hot is checked first, and
            // nothing is written while any request holds a word of somebody else.
            if !self.hot {
                self.check(io)?;
            }
            self.restore_all(io, &mut delay_us)?;
        }
        self.recover(io, &mut delay_us)?;
        // After the restore, which sets `now`: between the two temperatures the clock stays where it is.
        let core = if cool {
            self.wanted
        } else {
            self.now.min(self.target)
        };
        self.go(io, core, &mut delay_us)
    }

    /// Puts the requests back as they were found, also after an error of a move. A request that holds
    /// somebody else's word is not written, and is an error. The core clock goes back first: if it does
    /// not take its word, or is somebody else's, the others stay where they are and the error is returned.
    /// Otherwise every other request is tried, and the first error is returned. The next [`settle`](Self::settle)
    /// then finishes the restore before it moves a clock.
    pub fn stop<I: RegisterIo>(
        &mut self,
        io: &mut I,
        mut delay_us: impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        // The steps end early where a move broke off, and there is no step to make if that was the first
        // one. Lower is safe in one move, so write every request of ours that is not back yet and look: the
        // restore meets what ended the steps again, and returns it. A restore that is due is only
        // finished: a step would start from where the core clock is not.
        if !self.restore_due() {
            let _ = self.go(io, ndiv(self.own.boot[0]), &mut delay_us);
        }
        self.restore_all(io, &mut delay_us)
    }

    /// Whether the requests go back to the VBIOS's before anything moves: a restore broke off, or the
    /// core request can hold a word of this driver that is not an end of the move before. That is the
    /// VBIOS's word, after a move gave the request up to somebody else who has left since, or after
    /// the write of a restore that was not read back. Finishing the move from there would write its
    /// end over the VBIOS's word, and the core clock can be far below it.
    fn restore_due(&self) -> bool {
        let ends = [self.word(0, self.now), self.word(0, self.target)];
        self.restoring || self.own.words(0).any(|word| !ends.contains(&word))
    }

    /// Refuses a request that does not hold a word of this driver. Writes nothing.
    fn check<I: RegisterIo>(&mut self, io: &mut I) -> Result<(), Error> {
        (0..CLOCKS.len()).try_for_each(|index| self.own.read(io, index))
    }

    fn go<I: RegisterIo>(
        &mut self,
        io: &mut I,
        core: u16,
        delay_us: &mut impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        // Whichever way a move went that broke off, the clocks are its two ends: finish it downwards.
        (self.now, self.target) = (self.now.max(self.target), self.now.min(self.target));
        if self.now != self.target {
            self.step(io, delay_us)?;
        } else if self.now == core {
            // No move reads the requests, and the clock may be somebody else's by now.
            return self.check(io);
        }
        while self.now != core {
            self.target = if core > self.now {
                core.min(self.now + STEP)
            } else {
                core.max(self.now.saturating_sub(STEP))
            };
            self.step(io, delay_us)?;
        }
        Ok(())
    }

    /// One move, from `now` to `target`. The clocks that follow rise before the core clock and fall
    /// after it. After an error `target` stays, for [`go`](Self::go) to finish.
    fn step<I: RegisterIo>(
        &mut self,
        io: &mut I,
        delay_us: &mut impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        let moved = self.write(io);
        // Also after an error: some of the clocks may have moved, and the next move can come at once.
        delay_us(io, SETTLE_US);
        moved?;
        self.now = self.target;
        Ok(())
    }

    /// The four requests of a [`step`](Self::step). Each is written only while it holds a word of this
    /// driver; one that holds a word of somebody else ends the move and is given up, and the clocks
    /// the move had already moved keep their words.
    fn write<I: RegisterIo>(&mut self, io: &mut I) -> Result<(), Error> {
        let up = self.target > self.now;
        for n in 0..CLOCKS.len() {
            let index = if up { CLOCKS.len() - 1 - n } else { n };
            let new = self.word(index, self.target);
            if let Err(error) = self.own.read(io, index) {
                if let Error::Request(..) = error {
                    self.own.give_up(index);
                }
                return Err(error);
            }
            self.own.send(io, index, new)?;
            self.own.confirm(io, index, new)?;
        }
        Ok(())
    }

    /// Writes the VBIOS's words in one move, the core clock first: if it does not go back, nothing else
    /// moves. Once it is back, `now` and `target` say so, also when another request then fails.
    fn restore_all<I: RegisterIo>(
        &mut self,
        io: &mut I,
        delay_us: &mut impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        self.own.put_back(io, 0, delay_us)?;
        let boot = ndiv(self.own.boot[0]);
        (self.now, self.target, self.restoring) = (boot, boot, true);
        let mut result = Ok(());
        for index in 1..CLOCKS.len() {
            result = result.and(self.own.put_back(io, index, delay_us));
        }
        result?;
        self.restoring = false;
        Ok(())
    }
}

/// Thermal recovery: when the clocks go back to the VBIOS's, and how a hot card gets there. It moves
/// the clocks only through the moves and the restore above, so which request may be written stays
/// the business of [`Ownership`].
impl OpenLoop {
    /// Takes in a temperature, and says whether the chip is cool. From [`HOT_C`], or without a
    /// temperature, the chip is hot until a temperature of [`COOL_C`] or less.
    fn sample(&mut self, celsius: Option<i32>) -> bool {
        let cool = celsius.is_some_and(|celsius| celsius <= COOL_C);
        // A cool sample ends the heat before the way down below chooses a target: a hot move that
        // broke off above the VBIOS's clocks must not make a full trip down to them only to climb back
        // to the wanted one. `go` still finishes any interrupted move downwards first.
        if celsius.is_none_or(|celsius| celsius >= HOT_C) {
            self.hot = true;
        } else if cool {
            self.hot = false;
        }
        cool
    }

    /// A hot card goes back to the VBIOS's clocks, one step at a time. When a step breaks off, at
    /// whichever request and before or after the core clock has fallen, every request of this driver
    /// goes back to its VBIOS word in one move instead, as [`stop`](OpenLoop::stop) does: lower is
    /// safe in one move, and the step that broke off would only break off again. A request that holds
    /// somebody else's word stays, and the error of the step is returned.
    fn recover<I: RegisterIo>(
        &mut self,
        io: &mut I,
        delay_us: &mut impl FnMut(&mut I, u32),
    ) -> Result<(), Error> {
        if !self.hot {
            return Ok(());
        }
        let descent = self.go(io, ndiv(self.own.boot[0]), delay_us);
        if descent.is_err() {
            let _ = self.restore_all(io, delay_us);
        }
        descent
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{collections::BTreeMap, vec, vec::Vec};

    /// How the write of the accepted word of a cleared dispute fails.
    #[derive(Clone, Copy, PartialEq)]
    enum WriteFailure {
        /// The write fails and does not land.
        Err,
        /// The write lands, and the next read of the register fails.
        Read,
    }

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
        /// This register's next write fails and does not land.
        write_err: Option<u32>,
        /// Every write of this multiplier to this register fails and does not land.
        write_fault: Option<(u32, u16)>,
        /// The write of this multiplier to this register lands, and the next read of it fails.
        break_after_write: Option<(u32, u16)>,
        /// The write of this multiplier to this register lands, and then something else writes this
        /// word over it before the readback.
        overwritten: Option<(u32, u16, u32)>,
        /// This register's next read fails.
        unread: Option<u32>,
        /// Every read of this register fails.
        unreadable: Option<u32>,
    }

    impl Card {
        fn new() -> Self {
            let mut words: BTreeMap<u32, u32> = FOUND.into_iter().collect();
            words.insert(0, 0x1300_00a1);
            Self {
                words,
                writes: vec![],
                stuck: None,
                write_err: None,
                write_fault: None,
                break_after_write: None,
                overwritten: None,
                unread: None,
                unreadable: None,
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
            if self.unreadable == Some(offset) {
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
            if self.write_err == Some(offset) {
                self.write_err = None;
                return Err(NvStatus(0x52));
            }
            if self.write_fault == Some((offset, ndiv(value))) {
                return Err(NvStatus(0x52));
            }
            if self.stuck != Some(offset) {
                self.words.insert(offset, value);
            }
            if let Some((register, multiplier, word)) = self.overwritten {
                if (register, multiplier) == (offset, ndiv(value)) {
                    self.overwritten = None;
                    self.words.insert(offset, word);
                }
            }
            if self.break_after_write == Some((offset, ndiv(value))) {
                self.break_after_write = None;
                self.unread = Some(offset);
            }
            Ok(())
        }
    }

    fn nap(_: &mut Card, _: u32) {}

    /// Not cool at the VBIOS's clock, cool at the wanted one, warm at the wanted one: nothing to move.
    #[test]
    fn a_foreign_request_is_refused_when_there_is_no_move_to_make() {
        for (raised, celsius) in [
            (false, None),
            (false, Some(75)),
            (true, Some(40)),
            (true, Some(75)),
        ] {
            for clock in &CLOCKS {
                let mut card = Card::new();
                let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
                if raised {
                    clocks.settle(&mut card, Some(40), nap).unwrap();
                }
                clocks.settle(&mut card, celsius, nap).unwrap();
                card.writes.clear();
                card.words.insert(clock.request, 0x0020_064c);
                assert_eq!(
                    clocks.settle(&mut card, celsius, nap),
                    Err(Error::Request(clock.request, 0x0020_064c))
                );
                assert!(card.writes.is_empty());
                // The VBIOS's word is not ours either while the clocks are raised.
                let index = CLOCKS
                    .iter()
                    .position(|c| c.request == clock.request)
                    .unwrap();
                card.words.insert(clock.request, VBIOS[index]);
                assert_eq!(
                    clocks.settle(&mut card, celsius, nap),
                    if raised {
                        Err(Error::Request(clock.request, VBIOS[index]))
                    } else {
                        Ok(())
                    }
                );
                assert!(card.writes.is_empty());
            }
        }
    }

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
    fn a_cool_sample_does_not_send_a_hot_card_above_the_vbios_clocks_all_the_way_down() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        // The ramp down when hot breaks off with the core clock stuck: the card stays hot and raised.
        card.stuck = Some(CLOCKS[0].request);
        assert!(clocks.settle(&mut card, Some(HOT_C), nap).is_err());
        assert_eq!((clocks.ndiv(), card.multipliers()[0]), (80, 80));
        card.stuck = None;
        card.writes.clear();
        // Cool again: the card climbs from where it is, without a trip down to the VBIOS's clocks.
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
        let core = card
            .writes
            .iter()
            .filter(|write| write.0 == CLOCKS[0].request)
            .map(|write| ndiv(write.1))
            .collect::<Vec<_>>();
        assert!(core.iter().all(|&multiplier| multiplier >= 36), "{core:?}");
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
            (CLOCKS[0].request, 0x0020_024c), // left after one step, below the other three
            (CLOCKS[3].request, 0x0020_042c),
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
    fn an_external_write_of_the_next_step_is_refused_on_a_fresh_move() {
        // The core clock left at NDIV 36 right after find(): on the way up it is the last request of
        // the first step, and the three others hold their VBIOS words at both ends of it.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        let stranger = clocks.word(0, 36);
        card.words.insert(CLOCKS[0].request, stranger);
        let error = Error::Request(CLOCKS[0].request, stranger);
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        card.writes.clear();
        // The refusal stands over a retry and over the restore: the refused request is recorded, so
        // neither a move, a finish nor a restore writes on top of its word, and the three clocks the
        // refused move had moved keep their words.
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        assert!(card.writes.is_empty());
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert!(card.writes.is_empty());
        assert_eq!(card.multipliers(), [36, 60, 60, 65]);
        // The same on the way down from the wanted clock: the core clock falls first and was not
        // written, so the move did not start on top of the stranger.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        let stranger = clocks.word(0, 76);
        card.words.insert(CLOCKS[0].request, stranger);
        card.writes.clear();
        let error = Error::Request(CLOCKS[0].request, stranger);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert!(card.writes.is_empty());
        // Nor here: the retry and the restore refuse the word again and leave it.
        card.writes.clear();
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert!(card.writes.is_empty());
        assert_eq!(card.words[&CLOCKS[0].request], stranger);
    }

    /// Raised to NDIV 68 and wanting 80, with a foreign word in LTC: the fresh move up to 72 raises
    /// SYS and XBAR, is refused at LTC and records the dispute.
    fn refused_on_the_way_up() -> (Card, OpenLoop) {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 68).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(card.multipliers(), [68, 65, 67, 65]);
        clocks.wanted = 80;
        let strange = 0x0020_064c;
        card.words.insert(CLOCKS[1].request, strange);
        assert_eq!(
            clocks.settle(&mut card, Some(40), nap),
            Err(Error::Request(CLOCKS[1].request, strange))
        );
        assert_eq!(card.multipliers(), [68, ndiv(strange), 71, 65]);
        // The stranger clears to the VBIOS's word of the LTC request.
        card.words.insert(CLOCKS[1].request, VBIOS[1]);
        card.writes.clear();
        (card, clocks)
    }

    #[test]
    fn a_hot_card_puts_back_the_clocks_it_owns_next_to_a_foreign_follower() {
        // At the wanted clock with LTC held by somebody else (#5140 review): a hot settle() lowers
        // the core clock first, then meets the foreign word. It does not stall there with the core
        // at 76 and XBAR and SYS raised: it puts the core clock and the two others back to the
        // VBIOS's words, leaves the foreign word, and returns the refusal.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(card.multipliers(), [80, 77, 79, 72]);
        let strange = 0x0020_064c;
        card.words.insert(CLOCKS[1].request, strange);
        card.writes.clear();
        let error = Error::Request(CLOCKS[1].request, strange);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!(card.multipliers(), [32, ndiv(strange), 60, 65]);
        assert!(card.writes.iter().all(|write| write.0 != CLOCKS[1].request));
        // The core clock went down, never up.
        let mut core = card
            .writes
            .iter()
            .filter(|write| write.0 == CLOCKS[0].request)
            .map(|write| ndiv(write.1));
        assert_eq!(
            (core.next(), core.next(), core.next()),
            (Some(76), Some(32), None)
        );
        // While the stranger stays, every later call refuses it and writes nothing.
        for celsius in [Some(HOT_C), None, Some(75)] {
            card.writes.clear();
            assert_eq!(clocks.settle(&mut card, celsius, nap), Err(error));
            assert!(card.writes.is_empty());
        }
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert!(card.writes.is_empty());
        assert_eq!(card.multipliers(), [32, ndiv(strange), 60, 65]);
        // Once LTC holds its VBIOS word again, the refusal ends without a write, and nothing rises
        // while the card is hot.
        card.words.insert(CLOCKS[1].request, VBIOS[1]);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Ok(()));
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Ok(()));
        assert!(card.writes.is_empty());
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
        // And a cool card climbs again.
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(card.multipliers(), [80, 77, 79, 72]);
    }

    #[test]
    fn a_hot_card_retries_the_core_clock_next_to_a_foreign_follower() {
        // The core clock falls to 76, LTC is refused over a foreign word, and the write of the core
        // clock's VBIOS word fails in the restore that follows (#5140 review). While the card is
        // hot, the next settle() retries the restore although LTC is still foreign: once the fault
        // clears, the core clock, XBAR and SYS go back, and the foreign word stays.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        let strange = 0x0020_064c;
        card.words.insert(CLOCKS[1].request, strange);
        card.write_fault = Some((CLOCKS[0].request, 32));
        let error = Error::Request(CLOCKS[1].request, strange);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!(card.multipliers(), [76, ndiv(strange), 79, 72]);
        // The fault stays: the retry fails at the core clock and writes no follower.
        card.writes.clear();
        assert_eq!(
            clocks.settle(&mut card, Some(HOT_C), nap),
            Err(Error::Register(NvStatus(0x52)))
        );
        assert!(card.writes.iter().all(|write| write.0 == CLOCKS[0].request));
        assert_eq!(card.multipliers(), [76, ndiv(strange), 79, 72]);
        // The fault clears, LTC is still foreign: everything of this driver goes back.
        card.write_fault = None;
        card.writes.clear();
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!(card.multipliers(), [32, ndiv(strange), 60, 65]);
        assert!(card.writes.iter().all(|write| write.0 != CLOCKS[1].request));
        // A card that is not hot is still checked before the restore writes anything.
        clocks.hot = false;
        card.words.insert(CLOCKS[2].request, clocks.word(2, 80));
        card.writes.clear();
        assert_eq!(clocks.settle(&mut card, Some(75), nap), Err(error));
        assert!(card.writes.is_empty());
    }

    #[test]
    fn a_hot_card_puts_back_the_clocks_it_owns_next_to_a_follower_it_cannot_read() {
        // The same with XBAR failing every read: the descent does not stall after one core step.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        card.unreadable = Some(CLOCKS[2].request);
        card.writes.clear();
        let error = Error::Register(NvStatus(0x51));
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!(card.multipliers(), [32, 60, 79, 65]);
        assert!(card.writes.iter().all(|write| write.0 != CLOCKS[2].request));
        card.writes.clear();
        assert_eq!(clocks.settle(&mut card, None, nap), Err(error));
        assert!(card.writes.is_empty());
        // Once XBAR can be read, the restore finishes.
        card.unreadable = None;
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Ok(()));
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
    }

    #[test]
    fn a_dispute_ends_at_the_vbios_word_and_the_move_goes_on_over_it() {
        // The reviewer's scenario (#5140): a fresh move is refused at LTC over a foreign word; LTC
        // returns to its VBIOS word. The refusal ends there, and the next settle goes on over the
        // VBIOS word: the broken move finishes, the card climbs to the wanted clock, and no
        // further settle is refused. The write of the accepted word may fail and not land, or land
        // and fail its readback: the ownership of the accepted word is kept across the failed
        // attempt, and the next settle still finishes the move.
        for failure in [None, Some(WriteFailure::Err), Some(WriteFailure::Read)] {
            let (mut card, mut clocks) = refused_on_the_way_up();
            match failure {
                None => {}
                Some(WriteFailure::Err) => card.write_err = Some(CLOCKS[1].request),
                Some(WriteFailure::Read) => card.break_after_write = Some((CLOCKS[1].request, 65)),
            }
            let first = clocks.settle(&mut card, Some(40), nap);
            if failure.is_some() {
                // The write of the accepted word did not land, or its readback failed: the attempt
                // ends in an error, but the ownership of the accepted word is kept.
                let status = match failure {
                    Some(WriteFailure::Err) => 0x52,
                    _ => 0x51,
                };
                assert_eq!(first, Err(Error::Register(NvStatus(status))));
                // The next settle goes on over the accepted word and finishes the move.
                assert_eq!(clocks.settle(&mut card, Some(40), nap), Ok(()));
            } else {
                assert_eq!(first, Ok(()));
            }
            assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
            // The broken move was finished downwards before the climb: LTC went from the VBIOS's
            // word to 65, the word of the lower end.
            assert_eq!(
                card.writes
                    .iter()
                    .find(|write| write.0 == CLOCKS[1].request)
                    .map(|write| ndiv(write.1)),
                Some(65)
            );
            // And a further settle is not refused: the dispute is gone, not re-recorded.
            assert_eq!(clocks.settle(&mut card, Some(40), nap), Ok(()));
        }
    }

    #[test]
    fn an_attempted_write_of_a_disputed_clock_is_put_back_after_a_failed_readback() {
        // The reviewer's scenario (#5140): a fresh move is refused over a foreign LTC word, and LTC
        // returns to its VBIOS word. stop() goes on over the cleared dispute: it writes LTC 65, the
        // write lands and its readback fails. The attempted word is recorded before the write goes
        // out, so the restore of the same stop() takes it for this driver's own and puts all four
        // clocks back.
        let (mut card, mut clocks) = refused_on_the_way_up();
        card.break_after_write = Some((CLOCKS[1].request, 65));
        assert_eq!(clocks.stop(&mut card, nap), Ok(()));
        // The write landed before its readback failed, and the restore put the boot word back.
        assert!(card
            .writes
            .iter()
            .any(|write| *write == (CLOCKS[1].request, clocks.word(1, 68))));
        assert_eq!(
            FOUND.map(|(register, _)| card.words[&register]),
            FOUND.map(|found| found.1)
        );
        // A further stop and settle are not refused: the dispute and its attempt are gone.
        card.writes.clear();
        assert_eq!(clocks.stop(&mut card, nap), Ok(()));
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Ok(()));
        assert!(card.writes.is_empty());
    }

    #[test]
    fn a_cleared_core_dispute_restores_before_the_stale_move_finishes() {
        // The reviewer's scenario (#5140): settle at NDIV 80, then something else changes the core
        // request to 76; a hot settle() refuses it as a fresh move and records the core as
        // disputed, with the move ends 80 and 76. The core request returns to its VBIOS multiplier
        // 32, which ends the dispute. Finishing the stale 80 -> 76 move from there would write 76
        // over 32, 44 multipliers in one write, so settle() and stop() go through restore_all()
        // first: no core multiplier above 32 is ever written.
        for stop in [false, true] {
            let mut card = Card::new();
            let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
            clocks.settle(&mut card, Some(40), nap).unwrap();
            assert_eq!(card.multipliers(), [80, 77, 79, 72]);
            let stranger = clocks.word(0, 76);
            card.words.insert(CLOCKS[0].request, stranger);
            card.writes.clear();
            let error = Error::Request(CLOCKS[0].request, stranger);
            assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
            // The stranger clears: the core request holds its VBIOS word again.
            card.words.insert(CLOCKS[0].request, VBIOS[0]);
            card.writes.clear();
            let done = if stop {
                clocks.stop(&mut card, nap)
            } else {
                clocks.settle(&mut card, Some(HOT_C), nap)
            };
            assert_eq!(done, Ok(()));
            // The stale move is not finished over the VBIOS word: no core write above 32.
            assert!(card
                .writes
                .iter()
                .all(|write| write.0 != CLOCKS[0].request || ndiv(write.1) <= 32));
            assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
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
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert_eq!(card.multipliers(), [32, 100, 60, 65]);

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
        card.break_after_write = Some((CLOCKS[0].request, 36));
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

    /// The readback of clock `index` fails at `multiplier` on the way up or, from the top, on the way
    /// down.
    fn broken_off(index: usize, multiplier: u16, down: bool) -> (Card, OpenLoop) {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        if down {
            clocks.settle(&mut card, Some(40), nap).unwrap();
        }
        card.break_after_write = Some((CLOCKS[index].request, multiplier));
        let celsius = if down { HOT_C } else { 40 };
        let error = Err(Error::Register(NvStatus(0x51)));
        assert_eq!(clocks.settle(&mut card, Some(celsius), nap), error);
        (card, clocks)
    }

    #[test]
    fn a_hot_card_goes_back_after_a_readback_failed() {
        let moves = [
            (0, 36, false),
            (0, 80, false),
            (1, 77, false),
            (0, 76, true),
            (3, 68, true),
        ];
        for (index, multiplier, down) in moves {
            for celsius in [Some(HOT_C), None] {
                let (mut card, mut clocks) = broken_off(index, multiplier, down);
                clocks.settle(&mut card, celsius, nap).unwrap();
                assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
            }
            // Neither hot nor cool: not above either end of the move.
            let (mut card, mut clocks) = broken_off(index, multiplier, down);
            let before = card.multipliers()[0];
            clocks.settle(&mut card, Some(HOT_C - 1), nap).unwrap();
            assert!(card.multipliers()[0] <= before);
            assert_eq!(clocks.ndiv(), card.multipliers()[0]);
            clocks.settle(&mut card, Some(40), nap).unwrap();
            assert_eq!(card.multipliers(), [80, 77, 79, 72]);
        }
    }

    #[test]
    fn the_core_clock_falls_first_when_a_move_that_broke_off_is_finished() {
        let (mut card, mut clocks) = broken_off(0, 80, false);
        card.writes.clear();
        clocks.settle(&mut card, None, nap).unwrap();
        assert!(card
            .writes
            .chunks(4)
            .all(|step| step[0].0 == CLOCKS[0].request));
    }

    #[test]
    fn finishing_a_move_does_not_overwrite_a_request_of_something_else() {
        let (mut card, mut clocks) = broken_off(0, 80, false);
        card.words.insert(CLOCKS[0].request, 0x0020_04dc); // between the ends of the move
        card.writes.clear();
        let error = Err(Error::Request(CLOCKS[0].request, 0x0020_04dc));
        assert_eq!(clocks.settle(&mut card, None, nap), error);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), error);
        assert!(card.writes.is_empty());
    }

    #[test]
    fn a_write_that_did_not_land_is_made_again() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        // The core clock drops one decrease.
        card.stuck = Some(CLOCKS[0].request);
        let error = Error::Request(CLOCKS[0].request, 0x0020_050c);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!((clocks.ndiv(), card.multipliers()[0]), (80, 80));
        card.stuck = None;
        clocks.settle(&mut card, Some(HOT_C), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
        // And one increase.
        card.stuck = Some(CLOCKS[2].request);
        assert!(clocks.settle(&mut card, Some(40), nap).is_err());
        card.stuck = None;
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(card.multipliers(), [80, 77, 79, 72]);
    }

    #[test]
    fn a_write_error_ends_the_move_after_the_settle_delay() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.write_err = Some(CLOCKS[3].request);
        // How many writes came before each delay.
        let mut naps = vec![];
        let mut count = |card: &mut Card, us| {
            assert_eq!(us, SETTLE_US);
            naps.push(card.writes.len());
        };
        assert!(matches!(
            clocks.settle(&mut card, Some(40), &mut count),
            Err(Error::Register(NvStatus(0x52)))
        ));
        // The delay follows the failed write, as it follows every write. The write was the first of
        // the step and did not land, so the card still holds the VBIOS's words.
        assert_eq!(naps, vec![1]);
        assert_eq!((clocks.ndiv(), card.multipliers()), (36, [32, 60, 60, 65]));
        // The move is broken off between its two ends and is finished from there.
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
    }

    #[test]
    fn the_clocks_settle_after_a_move_that_broke_off_too() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.break_after_write = Some((CLOCKS[0].request, 40));
        // How many writes came before each delay.
        let mut naps = vec![];
        let mut count = |card: &mut Card, us| {
            assert_eq!(us, SETTLE_US);
            naps.push(card.writes.len());
        };
        assert!(clocks.settle(&mut card, Some(40), &mut count).is_err());
        clocks.settle(&mut card, Some(HOT_C), &mut count).unwrap();
        // Two moves up, the second of them broken off, and two down.
        assert_eq!(naps, [4, 8, 12, 16]);
    }

    #[test]
    fn a_clock_that_cannot_be_put_back_is_an_error() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        card.stuck = Some(CLOCKS[0].request);
        let error = Error::Request(CLOCKS[0].request, card.words[&CLOCKS[0].request]);
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        // The others did not fall before the core clock.
        assert_eq!(card.multipliers(), [80, 77, 79, 72]);
        // Once the core clock takes writes again, a hot card goes back to the VBIOS's clocks.
        card.stuck = None;
        clocks.settle(&mut card, Some(HOT_C), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
    }

    #[test]
    fn the_recorded_core_clock_is_the_vbios_one_after_another_request_fails_to_restore() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        card.stuck = Some(CLOCKS[2].request);
        let error = Error::Request(CLOCKS[2].request, card.words[&CLOCKS[2].request]);
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert_eq!(clocks.ndiv(), 32);
        // The next settle finishes the restore first, and that request still does not move.
        assert!(clocks.settle(&mut card, Some(40), nap).is_err());
        card.stuck = None;
        clocks.stop(&mut card, nap).unwrap();
        assert_eq!(card.multipliers(), [32, 60, 60, 65]);
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(card.multipliers(), [80, 77, 79, 72]);
    }

    #[test]
    fn a_restore_is_settled_before_the_next_write_after_a_step_broke_off() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.break_after_write = Some((CLOCKS[0].request, 36));
        // How many writes came before each delay.
        let mut naps = vec![];
        let mut count = |card: &mut Card, us| {
            assert_eq!(us, SETTLE_US);
            naps.push(card.writes.len());
        };
        assert!(clocks.settle(&mut card, Some(40), &mut count).is_err());
        // The next step fails on its first read, and then the core clock is put back.
        card.unread = Some(CLOCKS[0].request);
        clocks.stop(&mut card, &mut count).unwrap();
        assert_eq!(naps.last(), Some(&card.writes.len()));
        assert_eq!(card.multipliers(), [32, 60, 60, 65]);
    }

    #[test]
    fn a_failed_read_does_not_leave_the_other_requests_moved() {
        let (mut card, mut clocks) = restore_broken_off();
        card.unread = Some(CLOCKS[1].request);
        let error = Error::Register(NvStatus(0x51));
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert_eq!(card.multipliers(), [32, 77, 60, 65]);
        clocks.stop(&mut card, nap).unwrap();
        assert_eq!(card.multipliers(), [32, 60, 60, 65]);
    }

    #[test]
    fn a_stop_does_not_overwrite_a_request_of_something_else() {
        let boot = [32, 60, 60, 65];
        for (index, clock) in CLOCKS.iter().enumerate() {
            let mut card = Card::new();
            let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
            clocks.settle(&mut card, Some(40), nap).unwrap();
            let raised = card.multipliers();
            let strange = 0x0020_064c;
            card.words.insert(clock.request, strange);
            card.writes.clear();
            // The second time there is nothing left to do but the same refusal.
            for _ in 0..2 {
                let error = Error::Request(clock.request, strange);
                assert_eq!(clocks.stop(&mut card, nap), Err(error));
                // Over a core clock of somebody else the others do not fall.
                let mut left = if index == 0 { raised } else { boot };
                left[index] = ndiv(strange);
                assert_eq!(card.multipliers(), left);
            }
            assert!(card.writes.iter().all(|write| write.0 != clock.request));
            assert_eq!(card.writes.is_empty(), index == 0);
        }
    }

    #[test]
    fn a_hot_card_goes_all_the_way_back_when_it_is_less_hot_after_an_error() {
        for celsius in [Some(HOT_C), None] {
            for (index, multiplier) in [(0, 76), (3, 68), (0, 40), (1, 60)] {
                let mut card = Card::new();
                let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
                clocks.settle(&mut card, Some(40), nap).unwrap();
                card.break_after_write = Some((CLOCKS[index].request, multiplier));
                assert!(clocks.settle(&mut card, celsius, nap).is_err());
                for between in [75, HOT_C - 1, COOL_C + 1] {
                    clocks.settle(&mut card, Some(between), nap).unwrap();
                    assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
                }
                clocks.settle(&mut card, Some(COOL_C), nap).unwrap();
                assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
                // The heat is over: between the two temperatures the clock stays.
                clocks.settle(&mut card, Some(75), nap).unwrap();
                assert_eq!(clocks.ndiv(), 80);
            }
        }
    }

    #[test]
    fn a_hot_reading_counts_when_its_move_cannot_start() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        // Neither the step down nor the restore after it can read the core request.
        card.unreadable = Some(CLOCKS[0].request);
        assert!(clocks.settle(&mut card, Some(HOT_C), nap).is_err());
        assert_eq!(card.multipliers()[0], 80);
        card.unreadable = None;
        clocks.settle(&mut card, Some(75), nap).unwrap();
        assert_eq!(card.multipliers(), [32, 60, 60, 65]);
    }

    #[test]
    fn a_foreign_core_word_is_not_taken_for_the_end_of_a_move_that_wrote_nothing() {
        // #5140 review: the first read of the first step up, SYS's, fails, so the move breaks off
        // before it writes anything and the core request still holds the VBIOS word. Something
        // else then sets the core request to 36, the word of the upper end of that move. No retry,
        // hot or not, and no stop takes that 36 for a word of this driver and writes 32 over it.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        card.unread = Some(CLOCKS[3].request);
        let error = Error::Register(NvStatus(0x51));
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        assert!(card.writes.is_empty());
        let stranger = clocks.word(0, 36);
        card.words.insert(CLOCKS[0].request, stranger);
        let error = Error::Request(CLOCKS[0].request, stranger);
        for celsius in [Some(40), Some(75), Some(HOT_C), None] {
            assert_eq!(clocks.settle(&mut card, celsius, nap), Err(error));
        }
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert!(card.writes.is_empty());
        assert_eq!(card.words[&CLOCKS[0].request], stranger);
        // Once the core request holds its VBIOS word again, the card climbs.
        card.words.insert(CLOCKS[0].request, VBIOS[0]);
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
    }

    #[test]
    fn a_hot_core_that_does_not_take_the_next_step_goes_back_in_one_move() {
        // #5140 review: the write of 76, the first step down of a hot card, fails every time. The
        // core clock does not stay at 80: the restore writes 32 at once, the core clock first and
        // the others after it, and a hot card stays there.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        card.write_fault = Some((CLOCKS[0].request, 76));
        card.writes.clear();
        let error = Error::Register(NvStatus(0x52));
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
        let mut writes = vec![(CLOCKS[0].request, clocks.word(0, 76))];
        writes.extend(FOUND);
        assert_eq!(card.writes, writes);
        card.writes.clear();
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Ok(()));
        assert!(card.writes.is_empty());
        // Once the fault is gone and the card is cool, it climbs again.
        card.write_fault = None;
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!(card.multipliers(), [80, 77, 79, 72]);
    }

    #[test]
    fn a_write_that_reads_back_a_foreign_word_gives_the_request_up() {
        // #5140 review (CodeRabbit): the hot step down writes 76 to the core request, and something
        // else writes NDIV 100 over it before the readback. Neither 80 nor 76 is this driver's any
        // more: when the other writer then leaves 76 there, no settle() or stop() takes it for the
        // word of the step and moves on from it. Only the VBIOS's word gives the request back.
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        let stranger = clocks.word(0, 100);
        card.overwritten = Some((CLOCKS[0].request, 76, stranger));
        let error = Error::Request(CLOCKS[0].request, stranger);
        assert_eq!(clocks.settle(&mut card, Some(HOT_C), nap), Err(error));
        let step = clocks.word(0, 76);
        card.words.insert(CLOCKS[0].request, step);
        card.writes.clear();
        let error = Error::Request(CLOCKS[0].request, step);
        for celsius in [Some(HOT_C), None, Some(40)] {
            assert_eq!(clocks.settle(&mut card, celsius, nap), Err(error));
        }
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert!(card.writes.is_empty());
        // The core request holds its VBIOS word again: the others go back with it.
        card.words.insert(CLOCKS[0].request, VBIOS[0]);
        clocks.settle(&mut card, Some(HOT_C), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (32, [32, 60, 60, 65]));
    }

    #[test]
    fn ownership_takes_only_the_words_this_driver_left() {
        let mut card = Card::new();
        let mut own = Ownership::new(VBIOS);
        let request = CLOCKS[1].request;
        // A word that no write of this driver issued is refused, and changes nothing.
        let error = Error::Request(request, VBIOS[1] + (1 << 4));
        assert_eq!(own.found(1, VBIOS[1] + (1 << 4)), Err(error));
        assert_eq!(own, Ownership::new(VBIOS));
        // A write that landed and was not read back: both words are this driver's, and a read
        // settles which.
        card.break_after_write = Some((request, 70));
        own.send(&mut card, 1, VBIOS[1] & !NDIV | 70 << 4).unwrap();
        assert_eq!(
            own.confirm(&mut card, 1, VBIOS[1] & !NDIV | 70 << 4),
            Err(Error::Register(NvStatus(0x51)))
        );
        assert_eq!(
            own.words(1).collect::<Vec<_>>(),
            [VBIOS[1], VBIOS[1] & !NDIV | 70 << 4]
        );
        own.read(&mut card, 1).unwrap();
        assert_eq!(
            own.words(1).collect::<Vec<_>>(),
            [VBIOS[1] & !NDIV | 70 << 4]
        );
        // A move that meets somebody else's word gives the request up: only the VBIOS's is ours.
        own.give_up(1);
        assert_eq!(own.words(1).collect::<Vec<_>>(), [VBIOS[1]]);
        assert_eq!(
            own.read(&mut card, 1),
            Err(Error::Request(request, VBIOS[1] & !NDIV | 70 << 4))
        );
    }

    /// A card at 80 whose [`OpenLoop::stop`] has put back the core clock and then broken off.
    fn restore_broken_off() -> (Card, OpenLoop) {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        // No step is made, and the core clock's new word does not read back.
        card.unread = Some(CLOCKS[0].request);
        card.break_after_write = Some((CLOCKS[0].request, 32));
        let error = Error::Register(NvStatus(0x51));
        assert_eq!(clocks.stop(&mut card, nap), Err(error));
        assert_eq!(card.multipliers(), [32, 77, 79, 72]);
        (card, clocks)
    }

    #[test]
    fn the_clocks_settle_after_a_restore_that_broke_off() {
        let boot = [32, 60, 60, 65];
        // 75 is between the two temperatures: the restored clocks do not rise again there.
        for (celsius, multipliers) in [(HOT_C, boot), (75, boot), (40, [80, 77, 79, 72])] {
            let (mut card, mut clocks) = restore_broken_off();
            card.writes.clear();
            clocks.settle(&mut card, Some(celsius), nap).unwrap();
            assert_eq!(card.multipliers(), multipliers);
            // The restore is finished first: the core clock does not rise over the others.
            let back = [1, 2, 3].map(|index| (CLOCKS[index].request, VBIOS[index]));
            assert_eq!(card.writes[..3], back);
        }
    }

    #[test]
    fn one_clock_that_did_not_go_back_does_not_stop_the_next_settle() {
        let mut card = Card::new();
        let mut clocks = OpenLoop::find(&mut card, 80).unwrap();
        clocks.settle(&mut card, Some(40), nap).unwrap();
        card.stuck = Some(CLOCKS[1].request);
        assert!(clocks.stop(&mut card, nap).is_err());
        assert_eq!(card.multipliers(), [32, 77, 60, 65]);
        card.stuck = None;
        clocks.settle(&mut card, Some(40), nap).unwrap();
        assert_eq!((clocks.ndiv(), card.multipliers()), (80, [80, 77, 79, 72]));
    }

    #[test]
    fn a_word_of_somebody_else_is_left_alone_after_a_restore_that_broke_off() {
        let (mut card, mut clocks) = restore_broken_off();
        let strange = VBIOS[2] ^ 1 << 4;
        card.words.insert(CLOCKS[2].request, strange);
        card.writes.clear();
        let error = Error::Request(CLOCKS[2].request, strange);
        assert_eq!(clocks.settle(&mut card, Some(40), nap), Err(error));
        assert!(card.writes.is_empty());
    }
}
