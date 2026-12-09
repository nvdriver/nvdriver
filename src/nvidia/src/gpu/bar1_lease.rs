//! Generation-checked ownership of BAR1 key-leases.
//!
//! The kernel allocator hands out a BAR1 window; this table remembers which
//! windows are live without putting a `Bar1Lease` in C. C stores the opaque
//! [`LeaseKey`]; a stale, double-given, or wrong-GPU key is rejected instead of
//! freeing a window twice.

use core::sync::atomic::{AtomicU32, Ordering};
use nv_rs_abi::LeaseKey;

/// Generation source shared by every table in the module. A table that is reset
/// (GSP-RM restart) starts again at slot 0, but its next token gets a generation
/// the old table never issued, so a stale key cannot release a new lease.
static NEXT_GENERATION: AtomicU32 = AtomicU32::new(1);

/// One table entry. All-zero is the inactive state.
#[derive(Clone, Copy)]
struct LeaseSlot {
    generation: u32,
    offset: u64,
    bytes: u64,
    gpu: u32,
    active: bool,
}

const EMPTY: LeaseSlot = LeaseSlot {
    generation: 0,
    offset: 0,
    bytes: 0,
    gpu: 0,
    active: false,
};

/// Why a key could not be taken or given back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseError {
    /// Every slot is live.
    Full,
    /// The slot is free, out of range, or the generation no longer matches.
    Stale,
    /// The key names a different GPU than the one whose table was asked.
    WrongGpu,
}

/// Fixed-capacity lease table. `N` is the number of concurrent BAR1 mappings.
pub struct Bar1LeaseTable<const N: usize> {
    slots: [LeaseSlot; N],
}

impl<const N: usize> Default for Bar1LeaseTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Bar1LeaseTable<N> {
    pub const fn new() -> Self {
        Self { slots: [EMPTY; N] }
    }

    /// Records `[offset, offset + bytes)` as live and returns its key.
    pub fn take(&mut self, gpu: u32, offset: u64, bytes: u64) -> Result<LeaseKey, LeaseError> {
        let Some(slot) = self.slots.iter().position(|s| !s.active) else {
            return Err(LeaseError::Full);
        };
        // 22 bits in the key; 0 is reserved for `LeaseKey::NONE`.
        let generation = loop {
            let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed) & 0x3f_ffff;
            if generation != 0 {
                break generation;
            }
        };
        self.slots[slot] = LeaseSlot {
            generation,
            offset,
            bytes,
            gpu,
            active: true,
        };
        Ok(LeaseKey::from_parts(gpu, slot as u32, generation))
    }

    /// Ends a live key and returns the recorded range.
    pub fn give(&mut self, key: LeaseKey) -> Result<(u64, u64), LeaseError> {
        let Some(rec) = self.slots.get_mut(key.slot() as usize) else {
            return Err(LeaseError::Stale);
        };
        if rec.active && rec.gpu != key.gpu() {
            return Err(LeaseError::WrongGpu);
        }
        if !rec.active || rec.generation != key.generation() {
            return Err(LeaseError::Stale);
        }
        let range = (rec.offset, rec.bytes);
        rec.active = false;
        rec.offset = 0;
        rec.bytes = 0;
        Ok(range)
    }

    /// Number of live leases, for tests and diagnostics.
    pub fn active(&self) -> usize {
        self.slots.iter().filter(|s| s.active).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_roundtrip_and_double_give() {
        let mut table = Bar1LeaseTable::<4>::new();
        let key = table.take(7, 0x1000, 0x2000).unwrap();
        assert_eq!(key.gpu(), 7);
        assert_eq!(key.slot(), 0);
        assert_ne!(key.generation(), 0);
        assert_eq!(table.give(key), Ok((0x1000, 0x2000)));
        assert_eq!(table.give(key), Err(LeaseError::Stale));
        assert_eq!(table.active(), 0);
    }

    #[test]
    fn slot_reuse_changes_generation() {
        let mut table = Bar1LeaseTable::<1>::new();
        let first = table.take(0, 0x1000, 0x1000).unwrap();
        table.give(first).unwrap();
        let second = table.take(0, 0x2000, 0x1000).unwrap();
        assert_ne!(first, second);
        assert_ne!(second.generation(), first.generation());
        assert_eq!(table.give(first), Err(LeaseError::Stale));
        assert_eq!(table.give(second), Ok((0x2000, 0x1000)));
    }

    #[test]
    fn a_key_from_a_reset_table_is_stale() {
        // A GSP-RM restart tears the table down; the replacement starts at slot 0,
        // but the global generation keeps its first token distinct from the old one.
        let mut first = Bar1LeaseTable::<1>::new();
        let old = first.take(0, 0x1000, 0x1000).unwrap();
        let mut second = Bar1LeaseTable::<1>::new();
        let new = second.take(0, 0x1000, 0x1000).unwrap();
        assert_ne!(old, new);
        assert_eq!(second.give(old), Err(LeaseError::Stale));
        assert_eq!(second.give(new), Ok((0x1000, 0x1000)));
        assert_eq!(second.active(), 0);
    }

    #[test]
    fn full_table_and_recovery() {
        let mut table = Bar1LeaseTable::<1>::new();
        let key = table.take(0, 0x1000, 0x1000).unwrap();
        assert_eq!(table.take(0, 0x2000, 0x1000), Err(LeaseError::Full));
        table.give(key).unwrap();
        assert!(table.take(0, 0x2000, 0x1000).is_ok());
    }

    #[test]
    fn out_of_range_and_unused_slots_are_stale() {
        let mut table = Bar1LeaseTable::<2>::new();
        assert_eq!(
            table.give(LeaseKey::from_parts(0, 99, 1)),
            Err(LeaseError::Stale)
        );
        let key = table.take(3, 0, 0x1000).unwrap();
        assert_eq!(
            table.give(LeaseKey::from_parts(3, key.slot(), 99)),
            Err(LeaseError::Stale)
        );
        assert_eq!(table.give(key), Ok((0, 0x1000)));
    }

    #[test]
    fn wrong_gpu_key_is_rejected_without_freeing() {
        let mut table = Bar1LeaseTable::<2>::new();
        let key = table.take(0xb300, 0x4000, 0x1000).unwrap();
        assert_eq!(key.gpu(), 0xb300);
        let forged = LeaseKey::from_parts(0xb301, key.slot(), key.generation());
        assert_eq!(table.give(forged), Err(LeaseError::WrongGpu));
        assert_eq!(table.active(), 1);
        assert_eq!(table.give(key), Ok((0x4000, 0x1000)));
    }
}
