//! Which 2 MiB of video memory each slot of the movable part of a short BAR1 window shows.
//!
//! The window the kernel side puts in BAR1 is video memory 1:1. When BAR1 is shorter than video memory, that reaches only
//! the memory below BAR1's size: with a 256 MiB BAR1 and two CUDA processes running, the next `cuCtxCreate` fails as soon
//! as its memory lies higher. So part of a short window is kept for slots that point wherever a mapping needs them.
//!
//! A slot is in use as long as a file holds a mapping through it. The caller gives it back when that file is released,
//! i.e. when no VMA of it is left, so a slot never moves under a mapping. Pure bookkeeping: the page tables are the
//! caller's.

/// Slots of 2 MiB. More than half of a 256 MiB BAR1 needs, and one page table (PD0) covers them.
pub const SLOTS: usize = 128;
pub const SLOT_SHIFT: u32 = 21;

#[derive(Clone, Copy)]
struct Slot {
    /// Video memory address >> 21. Meaningless while `refs` is 0.
    frame: u32,
    refs: u32,
}

/// Valid all-zero: no slots.
pub struct Bar1Slots {
    slot: [Slot; SLOTS],
    len: usize,
}

impl Bar1Slots {
    /// How many slots there are. Once, before the first `get`.
    pub fn set_len(&mut self, len: usize) {
        self.len = len.min(SLOTS);
    }

    /// Takes consecutive slots for the video memory `[phys, phys + bytes)`: the first slot, how many, and whether the
    /// caller has to point them there. `None`: nothing to map, or no room.
    pub fn get(&mut self, phys: u64, bytes: u64) -> Option<(usize, usize, bool)> {
        let last = phys.checked_add(bytes.checked_sub(1)?)? >> SLOT_SHIFT;
        let first = u32::try_from(phys >> SLOT_SHIFT).ok()?;
        let n = usize::try_from(last - u64::from(first))
            .ok()?
            .checked_add(1)?;
        u32::try_from(last).ok()?;
        let slots = self.slot.get_mut(..self.len)?;
        let shows = |w: &[Slot]| {
            w.iter()
                .zip(first..)
                .all(|(s, f)| s.refs != 0 && s.refs != u32::MAX && s.frame == f)
        };
        let (at, fresh) = match slots.windows(n).position(shows) {
            Some(at) => (at, false),
            None => (
                slots
                    .windows(n)
                    .position(|w| w.iter().all(|s| s.refs == 0))?,
                true,
            ),
        };
        for (s, frame) in slots.get_mut(at..at + n)?.iter_mut().zip(first..) {
            s.frame = frame;
            s.refs += 1;
        }
        Some((at, n, fresh))
    }

    /// Gives back what `get` took for a mapping that starts `offset` bytes into the slots. Ignores what is behind them.
    pub fn put(&mut self, offset: u64, bytes: u64) {
        let Some(last) = bytes.checked_sub(1).and_then(|b| offset.checked_add(b)) else {
            return;
        };
        for i in offset >> SLOT_SHIFT..=last >> SLOT_SHIFT {
            match usize::try_from(i) {
                Ok(i) if i < self.len => self.slot[i].refs = self.slot[i].refs.saturating_sub(1),
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: u64 = 1 << 20;

    fn slots(len: usize) -> Bar1Slots {
        let mut s = Bar1Slots {
            slot: [Slot { frame: 0, refs: 0 }; SLOTS],
            len: 0,
        };
        s.set_len(len);
        s
    }

    #[test]
    fn a_slot_is_shared_kept_while_used_and_then_reused() {
        let mut s = slots(3);
        // two small objects in the same 2 MiB share a slot
        assert_eq!(s.get(816 * MIB, 0x1000), Some((0, 1, true)));
        assert_eq!(s.get(817 * MIB, 0x1000), Some((0, 1, false)));
        assert_eq!(s.get(900 * MIB, 2 * MIB), Some((1, 1, true)));
        s.put(0x1000, 0x1000);
        // one of the two is still mapped: only the third slot is free
        assert_eq!(s.get(1000 * MIB, 2 * MIB), Some((2, 1, true)));
        assert_eq!(s.get(1002 * MIB, 2 * MIB), None);
        s.put(MIB, 0x1000);
        assert_eq!(s.get(1002 * MIB, 2 * MIB), Some((0, 1, true)));
    }

    #[test]
    fn a_mapping_gets_consecutive_slots_for_every_2_mib_it_touches() {
        let mut s = slots(8);
        assert_eq!(s.get(301 * MIB, 2 * MIB), Some((0, 2, true))); // 300..304
        assert_eq!(s.get(300 * MIB, 4 * MIB), Some((0, 2, false)));
        assert_eq!(s.get(302 * MIB, 4 * MIB), Some((2, 2, true))); // its second half is not next to slot 1
        s.put(MIB, 2 * MIB);
        assert_eq!(s.get(600 * MIB, 8 * MIB), Some((4, 4, true)));
        s.put(0, 4 * MIB);
        assert_eq!(s.get(700 * MIB, 6 * MIB), None); // two free at the front, not three
        assert_eq!(s.get(700 * MIB, 4 * MIB), Some((0, 2, true)));
    }

    #[test]
    fn nothing_out_of_range_is_taken_or_given_back() {
        let mut s = slots(4);
        assert_eq!(s.get(0, 0), None);
        assert_eq!(s.get(u64::MAX, 2), None);
        assert_eq!(s.get(1 << 60, 0x1000), None);
        assert_eq!(s.get(0, 10 * MIB), None);
        assert_eq!(slots(0).get(0, 0x1000), None);
        assert_eq!(slots(SLOTS + 1).len, SLOTS);
        s.put(0, 0);
        s.slot[4].refs = 7;
        s.put(8 * MIB, 2 * MIB);
        assert_eq!(s.slot[4].refs, 7);
        s.put(u64::MAX, 2);
        s.put(1 << 60, 0x1000);
        s.put(0, 2 * MIB);
        assert_eq!(s.get(0, 8 * MIB), Some((0, 4, true)));
    }
}
