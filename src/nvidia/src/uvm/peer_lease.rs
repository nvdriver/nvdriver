//! BAR1 leases held by UVM peer mappings.
//!
//! A peer mapping that goes through the owner GPU's dynamic BAR1 window holds a
//! generation-checked lease until the local VA range is unmapped. The list is
//! fixed-capacity because it lives in the kernel page-tree record; exceeding it
//! fails the mapping rather than silently dropping a lease.
//!
//! Each lease tracks the local VA extents that still show its window, not just a
//! byte count: a prefix replaced by another mapping is unmapped twice (once by
//! the old range's trim, once by the replacement), and a byte count would release
//! the lease while the untouched upper pages still use it.
//!
//! Fields are parallel scalar arrays rather than an array of records: moving a
//! record would make the kernel object call `memcpy`/`memmove`. An all-zero list
//! is the empty list, so the kernel allocates it zeroed.

use nv_rs_abi::Bar1Lease;

/// Live local VA extents tracked per lease. A lease that needs more (many
/// disjoint unmaps) keeps an over-hold instead of releasing early.
pub const PEER_EXTENTS: usize = 4;

/// Concurrent peer BAR1 leases per UVM VA space.
pub const MAX_PEER_LEASES: usize = 256;

type Extent = (u64, u64);

/// Peer BAR1 leases, stored as parallel arrays in sparse slots.
pub struct PeerLeases {
    gpu: [u32; MAX_PEER_LEASES],
    key: [u64; MAX_PEER_LEASES],
    offset: [u64; MAX_PEER_LEASES],
    io_phys: [u64; MAX_PEER_LEASES],
    bytes: [u64; MAX_PEER_LEASES],
    first_extent: [u16; MAX_PEER_LEASES],
    extent_count: [u8; MAX_PEER_LEASES],
    used: [bool; MAX_PEER_LEASES],
    epoch: [u64; MAX_PEER_LEASES],
    extents: [Extent; MAX_PEER_LEASES * PEER_EXTENTS],
    len: usize,
    next_epoch: u64,
}

impl Default for PeerLeases {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerLeases {
    pub const fn new() -> Self {
        Self {
            gpu: [0; MAX_PEER_LEASES],
            key: [0; MAX_PEER_LEASES],
            offset: [0; MAX_PEER_LEASES],
            io_phys: [0; MAX_PEER_LEASES],
            bytes: [0; MAX_PEER_LEASES],
            first_extent: [0; MAX_PEER_LEASES],
            extent_count: [0; MAX_PEER_LEASES],
            used: [false; MAX_PEER_LEASES],
            epoch: [0; MAX_PEER_LEASES],
            extents: [(0, 0); MAX_PEER_LEASES * PEER_EXTENTS],
            len: 0,
            next_epoch: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The epoch a caller passes to [`Self::release_from`] to roll back only the
    /// leases added after this point.
    pub fn mark(&self) -> u64 {
        self.next_epoch
    }

    /// Records a lease over `[va, va + len)`; `false` when the list is full.
    pub fn push(&mut self, va: u64, len: u64, lease: Bar1Lease) -> bool {
        if self.len == MAX_PEER_LEASES || len == 0 {
            return false;
        }
        let Some(slot) = self.used.iter().position(|u| !*u) else {
            return false;
        };
        let first = (slot * PEER_EXTENTS) as u16;
        self.extents[usize::from(first)] = (va, va.saturating_add(len));
        self.gpu[slot] = lease.gpu;
        self.key[slot] = lease.key;
        self.offset[slot] = lease.offset;
        self.io_phys[slot] = lease.io_phys;
        self.bytes[slot] = lease.bytes;
        self.first_extent[slot] = first;
        self.extent_count[slot] = 1;
        self.used[slot] = true;
        self.epoch[slot] = self.next_epoch;
        self.next_epoch = self.next_epoch.wrapping_add(1);
        self.len += 1;
        true
    }

    /// Accounts an unmap of `[base, base + length)` and releases every lease whose
    /// last live extent it removed. A range already removed (a repeated prefix
    /// unmap) changes nothing; returns the number released.
    pub fn release_range(
        &mut self,
        base: u64,
        length: u64,
        mut release: impl FnMut(Bar1Lease),
    ) -> usize {
        let end = base.saturating_add(length);
        let mut released = 0;
        for slot in 0..MAX_PEER_LEASES {
            if !self.used[slot] {
                continue;
            }
            self.subtract(slot, base, end);
            if self.extent_count[slot] == 0 {
                release(self.take(slot));
                released += 1;
            }
        }
        released
    }

    /// Releases the leases added at or after `mark` (a failed map's rollback).
    pub fn release_from(&mut self, mark: u64, mut release: impl FnMut(Bar1Lease)) -> usize {
        let mut released = 0;
        for slot in 0..MAX_PEER_LEASES {
            if self.used[slot] && self.epoch[slot] >= mark {
                release(self.take(slot));
                released += 1;
            }
        }
        released
    }

    /// Releases every lease (tree destroy).
    pub fn release_all(&mut self, release: impl FnMut(Bar1Lease)) -> usize {
        self.release_from(0, release)
    }

    fn take(&mut self, slot: usize) -> Bar1Lease {
        self.used[slot] = false;
        self.len -= 1;
        Bar1Lease {
            gpu: self.gpu[slot],
            key: self.key[slot],
            offset: self.offset[slot],
            io_phys: self.io_phys[slot],
            bytes: self.bytes[slot],
        }
    }

    /// Removes `[base, end)` from the live extents. A range that was already
    /// removed changes nothing, which is what makes a repeated prefix unmap safe.
    fn subtract(&mut self, slot: usize, base: u64, end: u64) {
        let first = usize::from(self.first_extent[slot]);
        let mut count = usize::from(self.extent_count[slot]);
        let mut i = 0;
        while i < count {
            let (start, ext_end) = self.extents[first + i];
            let overlap_start = start.max(base);
            let overlap_end = ext_end.min(end);
            if overlap_start >= overlap_end {
                i += 1;
                continue;
            }
            let left = start < overlap_start;
            let right = overlap_end < ext_end;
            match (left, right) {
                (false, false) => {
                    count -= 1;
                    self.extents[first + i] = self.extents[first + count];
                    continue;
                }
                (false, true) => {
                    self.extents[first + i].0 = overlap_end;
                    i += 1;
                }
                (true, false) => {
                    self.extents[first + i].1 = overlap_start;
                    i += 1;
                }
                (true, true) => {
                    // A hole in the middle: keep the left half and add the right.
                    // If the four slots are full, keep the whole extent (over-hold).
                    if count < PEER_EXTENTS {
                        self.extents[first + i].1 = overlap_start;
                        self.extents[first + count] = (overlap_end, ext_end);
                        count += 1;
                    }
                    i += 1;
                }
            }
        }
        self.extent_count[slot] = count as u8;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn lease(key: u64, bytes: u64) -> Bar1Lease {
        Bar1Lease {
            gpu: 0xb300,
            key,
            offset: 0,
            io_phys: 0,
            bytes,
        }
    }

    fn list_with(entries: &[(u64, u64, u64)]) -> PeerLeases {
        let mut list = PeerLeases::new();
        for &(va, len, key) in entries {
            assert!(list.push(va, len, lease(key, len)));
        }
        list
    }

    #[test]
    fn release_range_takes_fully_covered_leases() {
        let mut list = list_with(&[
            (0x1000, 0x2000, 1),
            (0x4000, 0x2000, 2),
            (0x8000, 0x1000, 3),
        ]);
        let mut given = Vec::new();
        let released = list.release_range(0x1000, 0x5000, |l| given.push(l.key));
        assert_eq!(released, 2);
        assert_eq!(given, [1, 2]);
        assert_eq!(list.len(), 1);
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x8000, 0x1000, |l| given.push(l.key)), 1);
        assert_eq!(given, [3]);
        assert!(list.is_empty());
    }

    #[test]
    fn partial_unmap_keeps_the_lease_until_the_rest() {
        let mut list = list_with(&[(0x1000, 0x4000, 7)]);
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x1000, 0x1000, |l| given.push(l.key)), 0);
        assert_eq!(list.len(), 1);
        assert_eq!(list.release_range(0x2000, 0x3000, |l| given.push(l.key)), 1);
        assert_eq!(given, [7]);
        assert!(list.is_empty());
    }

    #[test]
    fn middle_unmap_keeps_the_lease_until_every_piece_is_gone() {
        let mut list = list_with(&[(0x1000, 0x4000, 9)]);
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x2000, 0x1000, |l| given.push(l.key)), 0);
        assert_eq!(list.release_range(0x1000, 0x1000, |l| given.push(l.key)), 0);
        assert_eq!(list.release_range(0x3000, 0x2000, |l| given.push(l.key)), 1);
        assert_eq!(given, [9]);
        assert!(list.is_empty());
    }

    /// The finding's sequence: a prefix is unmapped for the replacement, then the
    /// old mapping's trim unmaps it again. The upper pages must stay leased.
    #[test]
    fn repeated_prefix_unmap_does_not_release_the_upper_pages() {
        let mut list = list_with(&[(0x1000, 0x4000, 11)]);
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x1000, 0x2000, |l| given.push(l.key)), 0);
        assert_eq!(list.release_range(0x1000, 0x2000, |l| given.push(l.key)), 0);
        assert_eq!(list.len(), 1);
        assert_eq!(list.release_range(0x3000, 0x2000, |l| given.push(l.key)), 1);
        assert_eq!(given, [11]);
        assert!(list.is_empty());
    }

    #[test]
    fn release_from_rolls_back_only_new_leases() {
        let mut list = list_with(&[(0x1000, 0x1000, 1)]);
        let mark = list.mark();
        assert!(list.push(0x2000, 0x1000, lease(2, 0x1000)));
        let mut given = Vec::new();
        assert_eq!(list.release_from(mark, |l| given.push(l.key)), 1);
        assert_eq!(given, [2]);
        assert_eq!(list.len(), 1);
        let mut given = Vec::new();
        assert_eq!(list.release_all(|l| given.push(l.key)), 1);
        assert_eq!(given, [1]);
        assert!(list.is_empty());
    }

    #[test]
    fn capacity_is_enforced_and_slots_are_reused() {
        let mut list = PeerLeases::new();
        for i in 0..MAX_PEER_LEASES as u64 {
            assert!(list.push(i * 0x1000, 0x1000, lease(i + 1, 0x1000)));
        }
        assert!(!list.push(0x1_0000, 0x1000, lease(999, 0x1000)));
        assert_eq!(list.len(), MAX_PEER_LEASES);
        let mut given = 0;
        assert_eq!(list.release_all(|_| given += 1), MAX_PEER_LEASES);
        assert_eq!(given, MAX_PEER_LEASES);
        // The freed slots are reusable.
        assert!(list.push(0x1_0000, 0x1000, lease(1000, 0x1000)));
    }

    #[test]
    fn a_hole_split_stays_safe_when_the_extent_array_is_full() {
        let mut list = list_with(&[(0, 0x20_000, 5)]);
        let mut given = Vec::new();
        for i in 0..PEER_EXTENTS as u64 {
            let at = 0x1000 * (2 * i + 1);
            assert_eq!(list.release_range(at, 0x1000, |l| given.push(l.key)), 0);
        }
        let at = 0x1000 * (2 * PEER_EXTENTS as u64 + 1);
        assert_eq!(list.release_range(at, 0x1000, |l| given.push(l.key)), 0);
        assert!(given.is_empty());
        assert_eq!(list.release_all(|l| given.push(l.key)), 1);
        assert_eq!(given, [5]);
    }

    #[test]
    fn a_lease_with_no_live_extents_is_never_left_used() {
        let mut list = list_with(&[(0x1000, 0x1000, 1)]);
        assert_eq!(list.release_range(0x1000, 0x1000, |_| {}), 1);
        assert_eq!(list.len(), 0);
        // A sparse slot is not iterated after release.
        assert_eq!(list.release_all(|_| {}), 0);
    }
}
