//! BAR1 leases held by UVM peer mappings.
//!
//! A peer mapping that goes through the owner GPU's dynamic BAR1 window holds a
//! generation-checked lease until the local VA range is unmapped. The list is
//! fixed-capacity because it lives in the kernel page-tree record; exceeding it
//! fails the mapping rather than silently dropping a lease.
//!
//! An all-zero `PeerLeases` is the empty list: every field is an integer and
//! `len == 0`. The kernel allocates it zeroed instead of building a large array
//! on the stack.

use nv_rs_abi::Bar1Lease;

/// One peer mapping's lease: the local VA range and the bytes still mapped.
#[derive(Clone, Copy, Debug)]
pub struct PeerLease {
    pub va: u64,
    /// End of the original lease range; fixed while `remaining` counts the bytes
    /// still mapped inside it.
    pub end: u64,
    pub remaining: u64,
    pub lease: Bar1Lease,
}

pub const EMPTY_LEASE: Bar1Lease = Bar1Lease {
    gpu: 0,
    key: 0,
    offset: 0,
    io_phys: 0,
    bytes: 0,
};

pub const EMPTY_PEER: PeerLease = PeerLease {
    va: 0,
    end: 0,
    remaining: 0,
    lease: EMPTY_LEASE,
};

/// Concurrent peer BAR1 leases per UVM VA space.
pub const MAX_PEER_LEASES: usize = 256;

/// Leases are kept packed in `entries[..len]`.
pub struct PeerLeases {
    entries: [PeerLease; MAX_PEER_LEASES],
    len: usize,
}

impl Default for PeerLeases {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerLeases {
    pub const fn new() -> Self {
        Self {
            entries: [EMPTY_PEER; MAX_PEER_LEASES],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Records a lease; `false` when the list is full.
    pub fn push(&mut self, peer: PeerLease) -> bool {
        if self.len == MAX_PEER_LEASES {
            return false;
        }
        self.entries[self.len] = peer;
        self.len += 1;
        true
    }

    /// Accounts an unmap of `[base, base + length)` and releases every lease whose
    /// range it fully covered. A partially unmapped lease stays until the rest is
    /// unmapped; returns the number released.
    pub fn release_range(
        &mut self,
        base: u64,
        length: u64,
        mut release: impl FnMut(Bar1Lease),
    ) -> usize {
        let end = base.saturating_add(length);
        let mut released = 0;
        let mut i = 0;
        while i < self.len {
            let entry = &mut self.entries[i];
            let overlap_start = entry.va.max(base);
            let overlap_end = entry.end.min(end);
            if overlap_start < overlap_end {
                entry.remaining = entry.remaining.saturating_sub(overlap_end - overlap_start);
            }
            if entry.remaining == 0 {
                let lease = entry.lease;
                self.remove(i);
                release(lease);
                released += 1;
                continue;
            }
            i += 1;
        }
        released
    }

    /// Releases the leases added at or after `keep` (a failed map's rollback).
    pub fn release_from(&mut self, keep: usize, mut release: impl FnMut(Bar1Lease)) -> usize {
        let mut released = 0;
        while self.len > keep {
            self.len -= 1;
            release(self.entries[self.len].lease);
            released += 1;
        }
        released
    }

    /// Releases every lease (tree destroy).
    pub fn release_all(&mut self, release: impl FnMut(Bar1Lease)) -> usize {
        self.release_from(0, release)
    }

    /// Removes entry `i`, moving the last entry into its slot to keep the list packed.
    fn remove(&mut self, i: usize) {
        self.len -= 1;
        self.entries[i] = self.entries[self.len];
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

    fn peer(va: u64, len: u64, key: u64) -> PeerLease {
        PeerLease {
            va,
            end: va + len,
            remaining: len,
            lease: lease(key, len),
        }
    }

    #[test]
    fn release_range_takes_fully_covered_leases() {
        let mut list = PeerLeases::new();
        assert!(list.push(peer(0x1000, 0x2000, 1)));
        assert!(list.push(peer(0x4000, 0x2000, 2)));
        assert!(list.push(peer(0x8000, 0x1000, 3)));
        let mut given = Vec::new();
        let released = list.release_range(0x1000, 0x5000, |l| given.push(l.key));
        assert_eq!(released, 2);
        assert_eq!(given, [1, 2]);
        assert_eq!(list.len(), 1);
        // The surviving lease is still intact and releases at its own address.
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x8000, 0x1000, |l| given.push(l.key)), 1);
        assert_eq!(given, [3]);
        assert!(list.is_empty());
    }

    #[test]
    fn partial_unmap_keeps_the_lease_until_the_rest() {
        let mut list = PeerLeases::new();
        assert!(list.push(peer(0x1000, 0x4000, 7)));
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x1000, 0x1000, |l| given.push(l.key)), 0);
        assert_eq!(list.len(), 1);
        assert_eq!(list.release_range(0x2000, 0x3000, |l| given.push(l.key)), 1);
        assert_eq!(given, [7]);
        assert!(list.is_empty());
    }

    #[test]
    fn middle_unmap_keeps_the_lease_until_every_piece_is_gone() {
        let mut list = PeerLeases::new();
        assert!(list.push(peer(0x1000, 0x4000, 9)));
        let mut given = Vec::new();
        assert_eq!(list.release_range(0x2000, 0x1000, |l| given.push(l.key)), 0);
        assert_eq!(list.release_range(0x1000, 0x1000, |l| given.push(l.key)), 0);
        assert_eq!(list.release_range(0x3000, 0x2000, |l| given.push(l.key)), 1);
        assert_eq!(given, [9]);
        assert!(list.is_empty());
    }

    #[test]
    fn release_from_rolls_back_only_new_leases() {
        let mut list = PeerLeases::new();
        assert!(list.push(peer(0x1000, 0x1000, 1)));
        assert!(list.push(peer(0x2000, 0x1000, 2)));
        let mut given = Vec::new();
        assert_eq!(list.release_from(1, |l| given.push(l.key)), 1);
        assert_eq!(given, [2]);
        assert_eq!(list.len(), 1);
        let mut given = Vec::new();
        assert_eq!(list.release_all(|l| given.push(l.key)), 1);
        assert_eq!(given, [1]);
        assert!(list.is_empty());
    }

    #[test]
    fn capacity_is_enforced_without_dropping_a_lease() {
        let mut list = PeerLeases::new();
        for i in 0..MAX_PEER_LEASES as u64 {
            assert!(list.push(peer(i * 0x1000, 0x1000, i + 1)));
        }
        assert!(!list.push(peer(0x1_0000, 0x1000, 999)));
        assert_eq!(list.len(), MAX_PEER_LEASES);
        let mut given = 0;
        assert_eq!(list.release_all(|_| given += 1), MAX_PEER_LEASES);
        assert_eq!(given, MAX_PEER_LEASES);
    }
}
