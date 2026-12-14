//! Per-GPU-VA-space retention tracking for cached external system-memory mappings.
//!
//! Each distinct OS backing token mapped cached in a GPU page tree retains one
//! reference on its [`crate::rmapi::alloc_registry::AllocRecord`] before PTEs are
//! published, and releases it only after every mapped VA subrange of that token
//! is unmapped, the GPU TLB is invalidated, and GPU L2 sysmem eviction succeeds.
//! This prevents an explicit `RM_FREE` while a UVM mapping is still active from
//! freeing backing pages before the GPU stops reaching them and flushes dirty L2 lines.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedRange {
    pub start: u64,
    pub end: u64,
    pub token: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainedBacking {
    pub token: u64,
    /// Active mapped ranges backed by `token`, or `u32::MAX` if pinned until tree teardown.
    pub active: u32,
}

/// Minimal growable slice storage so [`CachedBackings`] works over both `KernelVec`
/// in kernel mode and `Vec` in host unit tests.
pub trait BackingStorage<T: Copy> {
    fn as_slice(&self) -> &[T];
    fn as_mut_slice(&mut self) -> &mut [T];
    fn reserve_one(&mut self) -> bool;
    fn push(&mut self, value: T) -> bool;
    fn pop(&mut self) -> Option<T>;
}

/// Tracks cached external sysmem VA intervals and the backing tokens retained for them.
pub struct CachedBackings<R, B> {
    pub ranges: R,
    pub backings: B,
}

impl<R, B> CachedBackings<R, B> {
    pub const fn new(ranges: R, backings: B) -> Self {
        Self { ranges, backings }
    }
}

impl<R: BackingStorage<MappedRange>, B: BackingStorage<RetainedBacking>> CachedBackings<R, B> {
    fn find_backing(&self, token: u64) -> Option<usize> {
        self.backings
            .as_slice()
            .iter()
            .position(|entry| entry.token == token)
    }

    fn swap_remove_range(&mut self, index: usize) {
        if let Some(last) = self.ranges.pop() {
            let slice = self.ranges.as_mut_slice();
            if index < slice.len() {
                slice[index] = last;
            }
        }
    }

    fn swap_remove_backing(&mut self, index: usize) -> Option<RetainedBacking> {
        let last = self.backings.pop()?;
        let slice = self.backings.as_mut_slice();
        if index < slice.len() {
            let removed = slice[index];
            slice[index] = last;
            Some(removed)
        } else {
            Some(last)
        }
    }

    /// Ensures storage capacity and a live backing retain for `token` before PTEs are written.
    /// Returns `Some(true)` if this call newly retained `token`, `Some(false)` if this tree
    /// already held a retain for `token`, or `None` if storage reservation or `retain` failed.
    pub fn prepare_map(&mut self, token: u64, retain: impl FnOnce(u64) -> bool) -> Option<bool> {
        if token == 0 || !self.ranges.reserve_one() {
            return None;
        }
        if self.find_backing(token).is_some() {
            return Some(false);
        }
        if !self.backings.reserve_one() {
            return None;
        }
        if !retain(token) {
            return None;
        }
        let _ = self.backings.push(RetainedBacking { token, active: 0 });
        Some(true)
    }

    /// Reverts a newly acquired retain when mapping failed before any PTE was published.
    pub fn cancel_prepared_map(&mut self, token: u64, release: impl FnOnce(u64)) {
        if let Some(index) = self.find_backing(token) {
            if self.backings.as_slice()[index].active == 0 {
                if let Some(entry) = self.swap_remove_backing(index) {
                    release(entry.token);
                }
            }
        }
    }

    /// Records a committed cached external mapping `[start, end)` backed by `token`.
    pub fn commit_map(&mut self, start: u64, end: u64, token: u64) {
        if start >= end {
            return;
        }
        if let Some(index) = self.find_backing(token) {
            let entry = &mut self.backings.as_mut_slice()[index];
            entry.active = entry.active.saturating_add(1);
            if !self.ranges.push(MappedRange { start, end, token }) {
                entry.active = u32::MAX;
            }
        }
    }

    /// Updates tracked cached VA ranges after `[base, base + length)` has been unmapped
    /// and TLB-invalidated. Backings whose active count reaches 0 remain retained until
    /// [`Self::release_unmapped`] runs after L2 eviction succeeds.
    pub fn unmap_range(&mut self, base: u64, length: u64) {
        let end = base.saturating_add(length);
        if base >= end {
            return;
        }
        let mut index = 0usize;
        while index < self.ranges.as_slice().len() {
            let range = self.ranges.as_slice()[index];
            if range.end <= base || range.start >= end {
                index += 1;
                continue;
            }
            if base <= range.start && range.end <= end {
                self.swap_remove_range(index);
                if let Some(bidx) = self.find_backing(range.token) {
                    let active = &mut self.backings.as_mut_slice()[bidx].active;
                    if *active > 0 && *active != u32::MAX {
                        *active -= 1;
                    }
                }
                continue;
            }
            if base <= range.start {
                self.ranges.as_mut_slice()[index].start = end;
                index += 1;
                continue;
            }
            if range.end <= end {
                self.ranges.as_mut_slice()[index].end = base;
                index += 1;
                continue;
            }
            // Middle hole punched in [range.start, range.end): keep left and right halves.
            self.ranges.as_mut_slice()[index].end = base;
            let right = MappedRange {
                start: end,
                end: range.end,
                token: range.token,
            };
            if let Some(bidx) = self.find_backing(range.token) {
                if self.ranges.push(right) {
                    let active = &mut self.backings.as_mut_slice()[bidx].active;
                    *active = active.saturating_add(1);
                } else {
                    self.backings.as_mut_slice()[bidx].active = u32::MAX;
                }
            }
            index += 1;
        }
    }

    /// Releases every retained backing with no remaining mapped VA ranges.
    /// Caller must invoke this only when no L2 eviction is pending on this tree.
    pub fn release_unmapped(&mut self, mut release: impl FnMut(u64)) {
        let mut index = 0usize;
        while index < self.backings.as_slice().len() {
            if self.backings.as_slice()[index].active == 0 {
                if let Some(entry) = self.swap_remove_backing(index) {
                    release(entry.token);
                }
            } else {
                index += 1;
            }
        }
    }

    /// Drains all tracked ranges and retained backings (used on confirmed tree destroy
    /// with release, or on tree quarantine with unevicted-DMA quarantine).
    pub fn drain_all(&mut self, mut on_token: impl FnMut(u64)) {
        while self.ranges.pop().is_some() {}
        while let Some(entry) = self.backings.pop() {
            on_token(entry.token);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::rmapi::alloc_registry::{AllocLedger, AllocRecord};
    use std::vec::Vec;

    struct VecStorage<T> {
        items: Vec<T>,
        fail_next_push: bool,
    }

    impl<T> VecStorage<T> {
        fn new() -> Self {
            Self {
                items: Vec::new(),
                fail_next_push: false,
            }
        }
    }

    impl<T: Copy> BackingStorage<T> for VecStorage<T> {
        fn as_slice(&self) -> &[T] {
            &self.items
        }
        fn as_mut_slice(&mut self) -> &mut [T] {
            &mut self.items
        }
        fn reserve_one(&mut self) -> bool {
            !self.fail_next_push
        }
        fn push(&mut self, value: T) -> bool {
            if self.fail_next_push {
                self.fail_next_push = false;
                return false;
            }
            self.items.push(value);
            true
        }
        fn pop(&mut self) -> Option<T> {
            self.items.pop()
        }
    }

    #[test]
    fn rm_free_while_mapped_keeps_backing_until_unmap_and_eviction_succeed() {
        let mut ledger = AllocLedger::new();
        let mut slots: [Option<AllocRecord>; 2] = [None; 2];
        let token = ledger.insert(&mut slots, 0x1000, 4, 4, 0, false).unwrap();

        let mut tracker = CachedBackings::new(VecStorage::new(), VecStorage::new());
        assert_eq!(
            tracker.prepare_map(token, |t| ledger.retain_live(&mut slots, t) != 0),
            Some(true)
        );
        tracker.commit_map(0x10_0000, 0x10_3000, token);

        // RM_FREE drops the RM object reference while the UVM cached mapping is still active:
        // the record stays alive (destroy == false) so backing pages cannot be reused.
        let rm_free = ledger.mark_freed_and_put(&mut slots, token);
        assert!(!rm_free.destroy);
        assert_eq!(rm_free.ptr, 0x1000);

        // Punch a hole in the middle [0x10_1000, 0x10_2000): the two remaining halves still
        // hold the single backing retain without needing a new retain_live on the freed record.
        tracker.unmap_range(0x10_1000, 0x1000);
        let mut released = Vec::new();
        tracker.release_unmapped(|t| released.push(t));
        assert!(released.is_empty());

        // Unmap the left half: right half is still mapped, so backing stays retained.
        tracker.unmap_range(0x10_0000, 0x1000);
        tracker.release_unmapped(|t| released.push(t));
        assert!(released.is_empty());

        // Unmap the final right half: backing is NOT released until L2 eviction succeeds.
        tracker.unmap_range(0x10_2000, 0x1000);
        assert_eq!(ledger.put_token(&mut slots, token + (1 << 32)).ptr, 0);
        assert_eq!(slots[0].unwrap().users, 1);

        // After L2 eviction succeeds, release_unmapped drops the final ref and destroys it.
        let mut destroyed = false;
        tracker.release_unmapped(|t| {
            let res = ledger.put_token(&mut slots, t);
            assert_eq!(res.ptr, 0x1000);
            destroyed = res.destroy;
        });
        assert!(destroyed);
        assert!(slots[0].is_none());
    }

    #[test]
    fn failed_split_allocation_pins_backing_until_tree_destroy() {
        let mut ledger = AllocLedger::new();
        let mut slots: [Option<AllocRecord>; 1] = [None; 1];
        let token = ledger.insert(&mut slots, 0x2000, 3, 3, 0, false).unwrap();

        let mut tracker = CachedBackings::new(VecStorage::new(), VecStorage::new());
        assert_eq!(
            tracker.prepare_map(token, |t| ledger.retain_live(&mut slots, t) != 0),
            Some(true)
        );
        tracker.commit_map(0x20_0000, 0x20_3000, token);
        assert!(!ledger.mark_freed_and_put(&mut slots, token).destroy);

        // OOM during middle split pins the backing until full tree drain.
        tracker.ranges.fail_next_push = true;
        tracker.unmap_range(0x20_1000, 0x1000);
        tracker.unmap_range(0x20_0000, 0x3000);
        let mut released = 0usize;
        tracker.release_unmapped(|_| released += 1);
        assert_eq!(released, 0);

        let mut drained = false;
        tracker.drain_all(|t| {
            drained = ledger.put_token(&mut slots, t).destroy;
        });
        assert!(drained);
    }

    #[test]
    fn failed_pre_pte_map_cancels_new_retain_without_touching_existing_maps() {
        let mut ledger = AllocLedger::new();
        let mut slots: [Option<AllocRecord>; 1] = [None; 1];
        let token = ledger.insert(&mut slots, 0x3000, 2, 2, 0, false).unwrap();

        let mut tracker = CachedBackings::new(VecStorage::new(), VecStorage::new());
        assert_eq!(
            tracker.prepare_map(token, |t| ledger.retain_live(&mut slots, t) != 0),
            Some(true)
        );
        assert_eq!(slots[0].unwrap().users, 2);
        tracker.cancel_prepared_map(token, |t| {
            assert!(!ledger.put_token(&mut slots, t).destroy);
        });
        assert_eq!(slots[0].unwrap().users, 1);

        // Second mapping of an already-mapped token reuses the existing retain.
        assert_eq!(
            tracker.prepare_map(token, |t| ledger.retain_live(&mut slots, t) != 0),
            Some(true)
        );
        tracker.commit_map(0x30_0000, 0x30_1000, token);
        assert_eq!(
            tracker.prepare_map(token, |_| panic!("should reuse existing retain")),
            Some(false)
        );
        assert_eq!(slots[0].unwrap().users, 2);
        tracker.cancel_prepared_map(token, |_| panic!("active map still owns retain"));
        assert_eq!(slots[0].unwrap().users, 2);
    }
}
