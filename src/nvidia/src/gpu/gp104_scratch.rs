//! One-shot ownership of a scratch image through staging and verified restore.
//!
//! The kernel adapter must pin the exact GPU owner and reserve the address
//! range for the lifetime of the transaction. I/O must use that owner's
//! serialized register access. A quarantine slot must retain the whole
//! transaction, including the snapshot, until recovery can prove detachment.

use core::ops::DerefMut;

use crate::mmu::vram::Range;

/// A transient, serialized I/O session. The reservation does not own this
/// session, so retaining the reservation cannot retain the register lock.
pub trait ScratchIo<Owner> {
    /// Confirm this session belongs to the exact retained owner generation.
    fn matches_owner(&self, owner: &Owner) -> bool;

    /// Read a VRAM word. Report failed or unavailable accesses as errors.
    fn read_word(&mut self, address: u64) -> Result<u32, i32>;

    fn read_words(&mut self, address: u64, words: &mut [u32]) -> Result<(), i32> {
        for (index, word) in words.iter_mut().enumerate() {
            *word = self.read_word(address + index as u64 * 4)?;
        }
        Ok(())
    }

    /// Write consecutive VRAM words. An error may leave a written prefix.
    fn write_words(&mut self, address: u64, words: &[u32]) -> Result<(), i32>;

    /// Prove that engines and mappings no longer reference the reservation.
    /// On success, the adapter must keep it detached through restore and
    /// readback, under the same authorization used for the writes.
    fn verify_detached(&mut self) -> Result<(), i32>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Captured,
    NeedsRestore,
    Staged,
    Protected,
    Quarantined,
    Restored,
}

impl Phase {
    fn can_release(self) -> bool {
        matches!(self, Self::Captured | Self::Restored)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRange,
    WrongOwner,
    InvalidPhase(Phase),
    Io(i32),
    NotDetached(i32),
    Readback {
        address: u64,
        expected: u32,
        actual: u32,
    },
}

/// Owns the reservation and original image independently of the I/O session.
/// Dropping a dirty transaction retains those resources. Move it to the
/// owner's quarantine slot on error so recovery can retry with verified I/O.
#[must_use]
pub struct Scratch<Owner, S> {
    base: u64,
    phase: Phase,
    owned: Option<(Owner, S)>,
}

impl<Owner, S: DerefMut<Target = [u32]>> Scratch<Owner, S> {
    /// Capture the entire reserved range before the first scratch write.
    pub fn capture(
        base: u64,
        owner: Owner,
        io: &mut impl ScratchIo<Owner>,
        mut snapshot: S,
    ) -> Result<Self, Error> {
        if !io.matches_owner(&owner) {
            return Err(Error::WrongOwner);
        }
        let bytes = u64::try_from(snapshot.len())
            .ok()
            .and_then(|words| words.checked_mul(4));
        if base & 3 != 0
            || bytes
                .filter(|&bytes| bytes != 0)
                .and_then(|bytes| base.checked_add(bytes))
                .is_none()
        {
            return Err(Error::InvalidRange);
        }
        io.read_words(base, &mut snapshot).map_err(Error::Io)?;
        Ok(Self {
            base,
            phase: Phase::Captured,
            owned: Some((owner, snapshot)),
        })
    }

    pub fn owner(&self) -> Option<&Owner> {
        self.owned.as_ref().map(|(owner, _)| owner)
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub(super) fn span(&self) -> Range {
        let (_, snapshot) = self.owned.as_ref().expect("live scratch");
        Range {
            start: self.base,
            end: self.base + snapshot.len() as u64 * 4,
        }
    }

    pub(super) fn matches_session(&self, io: &impl ScratchIo<Owner>) -> bool {
        let (owner, _) = self.owned.as_ref().expect("live scratch");
        io.matches_owner(owner)
    }

    pub(super) fn retain_protected(&mut self) {
        self.phase = Phase::Protected;
    }

    pub(super) fn protection_cleared(&mut self) {
        self.phase = Phase::NeedsRestore;
    }

    pub(super) fn quarantine(&mut self) {
        self.phase = Phase::Quarantined;
    }

    pub fn stage(&mut self, io: &mut impl ScratchIo<Owner>, image: &[u32]) -> Result<(), Error> {
        if self.phase != Phase::Captured {
            return Err(Error::InvalidPhase(self.phase));
        }
        let (owner, snapshot) = self.owned.as_ref().expect("live scratch");
        if !io.matches_owner(owner) {
            return Err(Error::WrongOwner);
        }
        if image.len() != snapshot.len() {
            return Err(Error::InvalidRange);
        }
        // The backend can fail after modifying memory, even on its first call.
        self.phase = Phase::NeedsRestore;
        write_and_verify(io, self.base, image)?;
        self.phase = Phase::Staged;
        Ok(())
    }

    /// Stage only named spans. The snapshot pins the whole interval so an
    /// uncertain write retains the original owner even when it touches one span.
    pub fn stage_spans(
        &mut self,
        io: &mut impl ScratchIo<Owner>,
        spans: &[(u64, &[u32])],
    ) -> Result<(), Error> {
        if self.phase != Phase::Captured {
            return Err(Error::InvalidPhase(self.phase));
        }
        if !self.matches_session(io) {
            return Err(Error::WrongOwner);
        }
        let limit = self.span().end;
        let mut previous_end = self.base;
        if spans.is_empty() {
            return Err(Error::InvalidRange);
        }
        for &(start, words) in spans {
            if words.is_empty() || start < previous_end || start & 3 != 0 {
                return Err(Error::InvalidRange);
            }
            previous_end = u64::try_from(words.len())
                .ok()
                .and_then(|words| words.checked_mul(4))
                .and_then(|bytes| start.checked_add(bytes))
                .filter(|&end| end <= limit)
                .ok_or(Error::InvalidRange)?;
        }
        self.phase = Phase::NeedsRestore;
        for &(start, words) in spans {
            write_and_verify(io, start, words)?;
        }
        self.phase = Phase::Staged;
        Ok(())
    }

    /// Restore the snapshot only after the backend proves detachment.
    /// A failed proof, write, or readback leaves the transaction quarantined.
    /// Recovery may retry, including rechecking detachment on every attempt.
    pub fn restore(&mut self, io: &mut impl ScratchIo<Owner>) -> Result<(), Error> {
        if self.phase == Phase::Protected {
            return Err(Error::InvalidPhase(self.phase));
        }
        if self.phase.can_release() {
            return Ok(());
        }
        let (owner, snapshot) = self.owned.as_ref().expect("live scratch");
        if !io.matches_owner(owner) {
            return Err(Error::WrongOwner);
        }
        self.phase = Phase::Quarantined;
        io.verify_detached().map_err(Error::NotDetached)?;
        if !io.matches_owner(owner) {
            return Err(Error::WrongOwner);
        }
        write_and_verify(io, self.base, snapshot)?;
        self.phase = Phase::Restored;
        Ok(())
    }
}

impl<Owner, S> Drop for Scratch<Owner, S> {
    fn drop(&mut self) {
        if !self.phase.can_release() {
            // No implicit MMIO or release on an unproven detach. Normally
            // the owner retains the transaction explicitly for recovery.
            core::mem::forget(self.owned.take());
        }
    }
}

fn write_and_verify<Owner>(
    backend: &mut impl ScratchIo<Owner>,
    base: u64,
    image: &[u32],
) -> Result<(), Error> {
    backend.write_words(base, image).map_err(Error::Io)?;
    const VERIFY_WORDS: usize = 32;
    let mut readback = [0; VERIFY_WORDS];
    for (index, expected) in image.chunks(VERIFY_WORDS).enumerate() {
        let start = base + (index * VERIFY_WORDS) as u64 * 4;
        let read = &mut readback[..expected.len()];
        backend.read_words(start, read).map_err(Error::Io)?;
        for (offset, (&expected, &actual)) in expected.iter().zip(read.iter()).enumerate() {
            if actual != expected {
                return Err(Error::Readback {
                    address: start + offset as u64 * 4,
                    expected,
                    actual,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{boxed::Box, cell::RefCell, rc::Rc};

    const BASE: u64 = 0x1000;
    const ORIGINAL: [u32; 3] = [1, 0xbad0_0000, u32::MAX];
    const IMAGE: [u32; 3] = [4, 5, 6];

    #[derive(Clone, Copy)]
    enum Write {
        Complete,
        PrefixError,
        PrefixSuccess,
    }

    struct State {
        words: [u32; 3],
        mode: Write,
        detached: bool,
        bad_read: bool,
        writes: usize,
        checks: usize,
        releases: usize,
    }

    struct Owner(Rc<RefCell<State>>);
    struct Backend<'a>(&'a Rc<RefCell<State>>);
    impl ScratchIo<Owner> for Backend<'_> {
        fn matches_owner(&self, owner: &Owner) -> bool {
            Rc::ptr_eq(self.0, &owner.0)
        }

        fn read_word(&mut self, address: u64) -> Result<u32, i32> {
            let state = self.0.borrow();
            if state.bad_read {
                return Err(-19);
            }
            Ok(state.words[((address - BASE) / 4) as usize])
        }

        fn write_words(&mut self, address: u64, words: &[u32]) -> Result<(), i32> {
            assert_eq!(address, BASE);
            let mut state = self.0.borrow_mut();
            state.writes += 1;
            match state.mode {
                Write::Complete => state.words.copy_from_slice(words),
                Write::PrefixSuccess | Write::PrefixError => state.words[0] = words[0],
            }
            if matches!(state.mode, Write::PrefixError) {
                return Err(-5);
            }
            Ok(())
        }

        fn verify_detached(&mut self) -> Result<(), i32> {
            let mut state = self.0.borrow_mut();
            state.checks += 1;
            if state.detached {
                Ok(())
            } else {
                Err(-16)
            }
        }
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            self.0.borrow_mut().releases += 1;
        }
    }

    fn state() -> Rc<RefCell<State>> {
        Rc::new(RefCell::new(State {
            words: ORIGINAL,
            mode: Write::Complete,
            detached: true,
            bad_read: false,
            writes: 0,
            checks: 0,
            releases: 0,
        }))
    }

    fn capture(state: &Rc<RefCell<State>>) -> Scratch<Owner, Box<[u32]>> {
        Scratch::capture(
            BASE,
            Owner(state.clone()),
            &mut Backend(state),
            Box::new([0u32; 3]) as Box<[u32]>,
        )
        .unwrap()
    }

    #[test]
    fn partial_first_write_requires_restore_before_release() {
        let state = state();
        let mut scratch = capture(&state);
        state.borrow_mut().mode = Write::PrefixError;
        assert_eq!(
            scratch.stage(&mut Backend(&state), &IMAGE),
            Err(Error::Io(-5))
        );
        assert_eq!(scratch.phase(), Phase::NeedsRestore);
        assert_eq!(state.borrow().words, [4, ORIGINAL[1], ORIGINAL[2]]);
        assert_eq!(
            scratch.stage(&mut Backend(&state), &IMAGE),
            Err(Error::InvalidPhase(Phase::NeedsRestore))
        );
        state.borrow_mut().mode = Write::Complete;
        assert_eq!(scratch.restore(&mut Backend(&state)), Ok(()));
        assert_eq!(scratch.phase(), Phase::Restored);
        assert_eq!(state.borrow().words, ORIGINAL);
        drop(scratch);
        assert_eq!(state.borrow().releases, 1);
    }

    #[test]
    fn successful_write_status_still_requires_matching_readback() {
        let state = state();
        let mut scratch = capture(&state);
        state.borrow_mut().mode = Write::PrefixSuccess;
        assert_eq!(
            scratch.stage(&mut Backend(&state), &IMAGE),
            Err(Error::Readback {
                address: BASE + 4,
                expected: 5,
                actual: ORIGINAL[1],
            })
        );
        assert_eq!(scratch.phase(), Phase::NeedsRestore);
        state.borrow_mut().mode = Write::Complete;
        scratch.restore(&mut Backend(&state)).unwrap();
    }

    #[test]
    fn unverified_detach_quarantines_without_touching_scratch() {
        let state = state();
        let mut scratch = capture(&state);
        scratch.stage(&mut Backend(&state), &IMAGE).unwrap();
        state.borrow_mut().detached = false;
        assert_eq!(
            scratch.restore(&mut Backend(&state)),
            Err(Error::NotDetached(-16))
        );
        assert_eq!(scratch.phase(), Phase::Quarantined);
        assert_eq!(state.borrow().writes, 1);
        assert_eq!(state.borrow().words, IMAGE);
        drop(scratch);
        assert_eq!(state.borrow().releases, 0);
    }

    #[test]
    fn restore_readback_mismatch_retains_snapshot_and_rechecks_detach() {
        let state = state();
        let mut scratch = capture(&state);
        scratch.stage(&mut Backend(&state), &IMAGE).unwrap();
        state.borrow_mut().mode = Write::PrefixSuccess;
        assert_eq!(
            scratch.restore(&mut Backend(&state)),
            Err(Error::Readback {
                address: BASE + 4,
                expected: ORIGINAL[1],
                actual: 5,
            })
        );
        assert_eq!(scratch.phase(), Phase::Quarantined);
        state.borrow_mut().mode = Write::Complete;
        scratch.restore(&mut Backend(&state)).unwrap();
        assert_eq!(state.borrow().checks, 2);
        assert_eq!(state.borrow().words, ORIGINAL);
        drop(scratch);
        assert_eq!(state.borrow().releases, 1);
    }

    #[test]
    fn partial_restore_error_cannot_release_the_reservation() {
        let state = state();
        let mut scratch = capture(&state);
        scratch.stage(&mut Backend(&state), &IMAGE).unwrap();
        state.borrow_mut().mode = Write::PrefixError;
        assert_eq!(scratch.restore(&mut Backend(&state)), Err(Error::Io(-5)));
        assert_eq!(scratch.phase(), Phase::Quarantined);
        assert_eq!(state.borrow().words, [ORIGINAL[0], IMAGE[1], IMAGE[2]]);
        drop(scratch);
        assert_eq!(state.borrow().releases, 0);
    }

    #[test]
    fn io_read_errors_after_write_keep_the_reservation() {
        let state = state();
        let mut scratch = capture(&state);
        state.borrow_mut().bad_read = true;
        assert_eq!(
            scratch.stage(&mut Backend(&state), &IMAGE),
            Err(Error::Io(-19))
        );
        assert_eq!(scratch.phase(), Phase::NeedsRestore);
        assert_eq!(scratch.restore(&mut Backend(&state)), Err(Error::Io(-19)));
        assert_eq!(scratch.phase(), Phase::Quarantined);
        drop(scratch);
        assert_eq!(state.borrow().releases, 0);
    }

    #[test]
    fn invalid_ranges_and_failed_capture_never_write() {
        let state = state();
        for (base, count) in [(BASE + 1, 3), (BASE, 0), (u64::MAX - 3, 1)] {
            let snapshot = std::vec![0; count].into_boxed_slice();
            let result =
                Scratch::capture(base, Owner(state.clone()), &mut Backend(&state), snapshot);
            assert!(matches!(result, Err(Error::InvalidRange)));
        }
        state.borrow_mut().bad_read = true;
        let result = Scratch::capture(
            BASE,
            Owner(state.clone()),
            &mut Backend(&state),
            Box::new(ORIGINAL) as Box<[u32]>,
        );
        assert!(matches!(result, Err(Error::Io(-19))));
        assert_eq!(state.borrow().writes, 0);
        assert_eq!(state.borrow().releases, 4);
    }

    #[test]
    fn a_different_owner_cannot_stage_or_restore() {
        let other = state();
        let state = state();
        let mut scratch = capture(&state);
        assert_eq!(
            scratch.stage(&mut Backend(&other), &IMAGE),
            Err(Error::WrongOwner)
        );
        assert_eq!(scratch.phase(), Phase::Captured);
        scratch.stage(&mut Backend(&state), &IMAGE).unwrap();
        assert_eq!(
            scratch.restore(&mut Backend(&other)),
            Err(Error::WrongOwner)
        );
        assert_eq!(scratch.phase(), Phase::Staged);
        assert_eq!(other.borrow().writes, 0);
        assert_eq!(other.borrow().checks, 0);
        scratch.restore(&mut Backend(&state)).unwrap();
    }

    #[test]
    fn wrong_image_size_leaves_capture_clean() {
        let state = state();
        let mut scratch = capture(&state);
        assert_eq!(
            scratch.stage(&mut Backend(&state), &IMAGE[..2]),
            Err(Error::InvalidRange)
        );
        assert_eq!(scratch.phase(), Phase::Captured);
        drop(scratch);
        assert_eq!(state.borrow().writes, 0);
        assert_eq!(state.borrow().releases, 1);
    }
}
