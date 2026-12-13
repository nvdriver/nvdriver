//! UVM range allocator (`uvm_range_allocator.c`): aligned first-fit over a flat address space.
//!
//! This is the allocator UVM uses for VA space reservations. It owns one range tree of free ranges
//! covering `[0, size - 1]` and nothing else; an allocation takes a piece out of the first free
//! range that can hold it.
//!
//! Behaviour ported from stock:
//!
//! * `init` refuses a zero size and installs the single free range `[0, size - 1]`.
//! * `alloc` rejects `size == 0`, treats an alignment of 0 as 1 and requires a power of two,
//!   rejects a request larger than the whole space with `NV_ERR_UVM_ADDRESS_IN_USE`, and then walks
//!   the free ranges **in address order, first fit** (stock notes this is brute force and could be
//!   improved by an index over free-range sizes). Alignment is applied to the absolute address, so
//!   the space below `aligned_start` is wasted — and it is *part of the allocation*, not returned to
//!   the free pool, which is what keeps later allocations from using it. That is why the allocation
//!   remembers `[node->start, aligned_end]` rather than the aligned range itself.
//! * Failing to fit is `NV_ERR_UVM_ADDRESS_IN_USE`, not "out of memory".
//! * `free` puts the remembered range back and merges it with its immediate neighbours, which are
//!   then released. Freeing cannot fail, because the tree node it needs was pre-allocated with the
//!   allocation — stock says so in `uvm_range_allocator_alloc`, and [`Allocation`] carries the
//!   reserved slot here for the same reason.
//!
//! `uvm_range_allocator.c` is byte-identical in 580.178.04 and 620.73.04 (`cmp`), so this is one 580
//! behaviour with no `DriverProfile` gate.
//!
//! Deviations, all at the allocator boundary: the node the stock allocation pre-allocates with
//! `uvm_kvmalloc` is a slot reserved from the fixed arena here, so exhaustion of that arena is
//! [`AllocError::NoMemory`] where stock would only see a `kvmalloc` failure; every [`Allocation`]
//! carries the identity of the allocator that issued it, so [`RangeAllocator::free`] refuses a
//! token from another instance where stock would insert into the wrong pool (stock's callers
//! always pass the matching allocator, so this is unreachable misuse there); and the `UVM_ASSERT`s
//! of the stock source become typed errors, since they state caller contracts. All locking is up
//! to the caller here, as in stock.

use super::range_tree::{AddError, RangeTree};
use core::sync::atomic::{AtomicU64, Ordering};

/// Why an allocation or initialization was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocError {
    /// Size 0: stock asserts.
    InvalidSize,
    /// Alignment is neither 0 nor a power of two: stock asserts.
    InvalidAlignment,
    /// No free range can hold the request, or the request exceeds the whole space
    /// (`NV_ERR_UVM_ADDRESS_IN_USE`).
    AddressInUse,
    /// The arena has no node to pre-allocate for the allocation (`NV_ERR_NO_MEMORY`).
    NoMemory,
}

/// Why [`RangeAllocator::deinit`] refused to release the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeinitError {
    /// The pool is not the single range `[0, size - 1]`: an allocation is still outstanding, or
    /// the free ranges are fragmented.
    NotWhole,
}

/// Source of allocator identities.
///
/// Stock has no such field: `uvm_range_allocator_free` trusts its caller to pass a range that came
/// from this allocator, and a range returned to the wrong one corrupts both pools. The arena here
/// carries the identity instead, so a misdirected return is refused and the caller keeps its token.
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// A successful allocation.
///
/// Not `Copy`: freeing consumes it, so the same allocation cannot be returned to the allocator
/// twice. It holds the reserved tree slot the free path needs, which is stock's pre-allocated
/// `uvm_range_tree_node_t`.
#[derive(Debug)]
pub struct Allocation {
    /// The aligned address handed to the caller.
    pub aligned_start: u64,
    /// First address the allocation owns. Below `aligned_start` this is the wasted space stock
    /// keeps inside the allocation rather than in the free pool.
    free_start: u64,
    /// Last address the allocation owns.
    free_end: u64,
    /// Reserved range-tree node, used by `free`.
    slot: u32,
    /// Allocator this allocation came from; a return to any other one is refused.
    instance: u64,
}

impl Allocation {
    /// The aligned start (`uvm_range_allocation_t::aligned_start`).
    pub fn aligned_start(&self) -> u64 {
        self.aligned_start
    }

    /// The whole range the allocation owns, including the wasted prefix.
    pub fn owned_range(&self) -> (u64, u64) {
        (self.free_start, self.free_end)
    }
}

/// Aligned first-fit over `[0, size - 1]`.
pub struct RangeAllocator<const N: usize> {
    tree: RangeTree<N>,
    size: u64,
    /// Identity carried by every [`Allocation`] this allocator issues.
    instance: u64,
}

impl<const N: usize> RangeAllocator<N> {
    /// Create an allocator for `size` addresses (`uvm_range_allocator_init`).
    pub fn new(size: u64) -> Result<Self, AllocError> {
        if size == 0 {
            return Err(AllocError::InvalidSize);
        }
        let mut tree = RangeTree::new();
        match tree.add(0, size - 1) {
            Ok(_) => Ok(Self {
                tree,
                size,
                instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            }),
            Err(AddError::Full) => Err(AllocError::NoMemory),
            // An empty tree cannot overlap anything, and `size > 0` rules out the inverted range.
            Err(_) => Err(AllocError::InvalidSize),
        }
    }

    /// Size of the whole space.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Number of free ranges currently tracked; 1 when nothing is allocated and every neighbour
    /// merge happened.
    pub fn free_range_count(&self) -> usize {
        self.tree.len()
    }

    /// Release the tree (`uvm_range_allocator_deinit`).
    ///
    /// Stock takes the first free node in `[0, size - 1]`, asserts that its range is the whole
    /// space, and removes it anyway. The assertions are compiled out of a release build, so a
    /// teardown with an allocation still outstanding there removes a range that is not the whole
    /// space and the addresses above it are lost: returning the outstanding token afterwards
    /// restores only the part the allocation owned. That assertion is a typed error here, checked
    /// before anything is removed, so a refused teardown changes nothing and the caller can
    /// return the token and try again.
    pub fn deinit(&mut self) -> Result<(), DeinitError> {
        let Some(index) = self.tree.first() else {
            return Err(DeinitError::NotWhole);
        };
        if self.tree.len() != 1
            || self.tree.start(index) != 0
            || self.tree.end(index) != self.size - 1
        {
            return Err(DeinitError::NotWhole);
        }
        self.tree.remove(index);
        Ok(())
    }

    /// Allocate `size` addresses aligned to `alignment` (`uvm_range_allocator_alloc`).
    pub fn alloc(&mut self, size: u64, alignment: u64) -> Result<Allocation, AllocError> {
        if size == 0 {
            return Err(AllocError::InvalidSize);
        }
        let alignment = if alignment == 0 { 1 } else { alignment };
        if !alignment.is_power_of_two() {
            return Err(AllocError::InvalidAlignment);
        }
        if size > self.size {
            return Err(AllocError::AddressInUse);
        }

        // Stock pre-allocates the node before searching, so that a successful allocation can always
        // be freed. This is that reservation, and it is released again if nothing fits.
        let slot = self.tree.reserve().ok_or(AllocError::NoMemory)?;

        // Only a free range that starts at or below `size - alloc_size` can hold the request; the
        // range iteration of stock starts from `[0, size - alloc_size]` for the same reason.
        let limit = self.size - size;
        let mut cursor = self.tree.iter_first(0, limit);
        while let Some(index) = cursor {
            let start = self.tree.start(index);
            let end = self.tree.end(index);

            // Stock checks `aligned_start < node->start` and `aligned_end < aligned_start` for
            // wrapping arithmetic; `checked_add` covers both.
            let aligned_start = match start.checked_add(alignment - 1) {
                Some(value) => value & !(alignment - 1),
                None => {
                    cursor = self.tree.iter_next(index, limit);
                    continue;
                }
            };
            let aligned_end = match aligned_start.checked_add(size - 1) {
                Some(value) => value,
                None => {
                    cursor = self.tree.iter_next(index, limit);
                    continue;
                }
            };
            if aligned_end > end {
                cursor = self.tree.iter_next(index, limit);
                continue;
            }

            let allocation = Allocation {
                aligned_start,
                free_start: start,
                free_end: aligned_end,
                slot,
                instance: self.instance,
            };

            if aligned_end < end {
                // Shrink the free range to what is left above the allocation.
                self.tree.shrink_node(index, aligned_end + 1, end);
            } else {
                debug_assert_eq!(end, aligned_end);
                self.tree.remove(index);
            }
            return Ok(allocation);
        }

        // Unconditional, never inside `debug_assert!`: that would skip the call entirely in a
        // release build, and the reserved slot would stay lost for the life of this allocator, so
        // a later allocation would fail with `NoMemory` even with every live range freed.
        let released = self.tree.release_slot(slot);
        debug_assert!(released, "the trial slot was reserved here");
        Err(AllocError::AddressInUse)
    }

    /// Return an allocation to the free pool (`uvm_range_allocator_free`), merging it with its
    /// neighbours.
    ///
    /// An allocation issued by a different allocator is returned to the caller unchanged
    /// (`Err`), because releasing it here would hand out addresses this pool still owns: two
    /// allocators number their slots the same way, and the ranges need not overlap.
    pub fn free(&mut self, allocation: Allocation) -> Result<(), Allocation> {
        if allocation.instance != self.instance {
            return Err(allocation);
        }
        let Allocation {
            free_start,
            free_end,
            slot,
            ..
        } = allocation;
        // Stock asserts NV_OK here: the range came out of the free pool and cannot overlap what is
        // in it now.
        self.tree
            .put(slot, free_start, free_end)
            .expect("freeing an allocation cannot overlap a free range");
        // Each successful merge releases the absorbed neighbour, which is stock's
        // `uvm_kvfree(adjacent_node)`; the slot is already back on the free list.
        let _ = self.tree.merge_prev(slot);
        let _ = self.tree.merge_next(slot);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use alloc::vec::Vec;

    /// Free ranges of the model, sorted and disjoint.
    fn check<const N: usize>(allocator: &RangeAllocator<N>, model: &[(u64, u64)]) {
        let ranges: Vec<(u64, u64)> = allocator
            .tree
            .iter()
            .map(|index| (allocator.tree.start(index), allocator.tree.end(index)))
            .collect();
        assert_eq!(ranges, model);
        assert_eq!(allocator.free_range_count(), model.len());
    }

    fn align_up(value: u64, alignment: u64) -> Option<u64> {
        value
            .checked_add(alignment - 1)
            .map(|sum| sum & !(alignment - 1))
    }

    #[test]
    fn init_and_deinit_own_the_whole_space() {
        let mut allocator = RangeAllocator::<4>::new(1000).unwrap();
        assert_eq!(allocator.size(), 1000);
        assert_eq!(allocator.free_range_count(), 1);
        assert_eq!(
            RangeAllocator::<4>::new(0).err(),
            Some(AllocError::InvalidSize)
        );
        allocator.deinit().unwrap();
        assert_eq!(allocator.free_range_count(), 0);
    }

    #[test]
    fn deinit_refuses_a_pool_that_is_not_whole() {
        // One allocation is outstanding, so the only free range is [1, 7]. Removing it would lose
        // those addresses: the token restores only [0, 0] if the pool is discarded first.
        let mut allocator = RangeAllocator::<3>::new(8).unwrap();
        let token = allocator.alloc(1, 1).unwrap();
        assert_eq!(allocator.deinit(), Err(DeinitError::NotWhole));
        check(&allocator, &[(1, 7)]);
        allocator.free(token).unwrap();
        check(&allocator, &[(0, 7)]);
        allocator.deinit().unwrap();
        assert_eq!(allocator.free_range_count(), 0);
        // A pool that is already gone is not whole either.
        assert_eq!(allocator.deinit(), Err(DeinitError::NotWhole));
    }

    #[test]
    fn first_fit_wastes_the_prefix_inside_the_allocation() {
        let mut allocator = RangeAllocator::<8>::new(1000).unwrap();
        let first = allocator.alloc(10, 0).unwrap();
        assert_eq!(first.aligned_start(), 0);
        assert_eq!(first.owned_range(), (0, 9));
        check(&allocator, &[(10, 999)]);

        // The free range starts at 10, so a 64-byte alignment round up to 64 and the 10..63 gap is
        // owned by this allocation, not handed back to the pool.
        let second = allocator.alloc(10, 64).unwrap();
        assert_eq!(second.aligned_start(), 64);
        assert_eq!(second.owned_range(), (10, 73));
        check(&allocator, &[(74, 999)]);

        let third = allocator.alloc(10, 64).unwrap();
        assert_eq!(third.aligned_start(), 128);
        check(&allocator, &[(138, 999)]);

        // Freeing in a different order than allocation merges everything back, prefixes included.
        allocator.free(second).unwrap();
        check(&allocator, &[(10, 73), (138, 999)]);
        allocator.free(first).unwrap();
        check(&allocator, &[(0, 73), (138, 999)]);
        allocator.free(third).unwrap();
        check(&allocator, &[(0, 999)]);
        assert_eq!(allocator.free_range_count(), 1);
    }

    #[test]
    fn a_failed_fit_gives_its_trial_slot_back() {
        // Three slots hold two live allocations and one free range. Consuming the last free range
        // leaves exactly one spare slot, which the failed fit below reserves and must hand back.
        let mut allocator = RangeAllocator::<3>::new(8).unwrap();
        let first = allocator.alloc(1, 8).unwrap();
        assert_eq!(first.aligned_start(), 0);
        let rest = allocator.alloc(7, 1).unwrap();
        assert_eq!(rest.aligned_start(), 1);

        let spare = allocator.tree.spare_slot_count();
        assert_eq!(allocator.alloc(1, 1).unwrap_err(), AllocError::AddressInUse);
        assert_eq!(
            allocator.tree.spare_slot_count(),
            spare,
            "a reservation that found no range must not consume a slot"
        );

        allocator.free(first).unwrap();
        let again = allocator
            .alloc(1, 1)
            .expect("the trial slot of the failed fit must be back");
        assert_eq!(again.aligned_start(), 0);

        allocator.free(again).unwrap();
        allocator.free(rest).unwrap();
        check(&allocator, &[(0, 7)]);
    }

    #[test]
    fn alignment_of_zero_means_one_and_bad_values_are_refused() {
        let mut allocator = RangeAllocator::<4>::new(100).unwrap();
        assert_eq!(allocator.alloc(0, 0).unwrap_err(), AllocError::InvalidSize);
        assert_eq!(
            allocator.alloc(4, 3).unwrap_err(),
            AllocError::InvalidAlignment
        );
        assert_eq!(
            allocator.alloc(4, 6).unwrap_err(),
            AllocError::InvalidAlignment
        );
        let zero_aligned = allocator.alloc(4, 0).unwrap();
        assert_eq!(zero_aligned.aligned_start(), 0);
        allocator.free(zero_aligned).unwrap();
    }

    #[test]
    fn a_request_larger_than_the_space_is_address_in_use() {
        let mut allocator = RangeAllocator::<4>::new(100).unwrap();
        assert_eq!(
            allocator.alloc(101, 1).unwrap_err(),
            AllocError::AddressInUse
        );
        // Exactly the whole space fits.
        let whole = allocator.alloc(100, 1).unwrap();
        assert_eq!(whole.owned_range(), (0, 99));
        assert_eq!(allocator.free_range_count(), 0);
        assert_eq!(allocator.alloc(1, 1).unwrap_err(), AllocError::AddressInUse);
        allocator.free(whole).unwrap();
        assert_eq!(allocator.free_range_count(), 1);
    }

    #[test]
    fn alignment_that_would_wrap_is_skipped() {
        // A free range at the very top of the address space cannot be aligned upwards, and a
        // request whose aligned range would wrap must be skipped rather than handed out.
        // Three slots: the free node, `top`, and the trial reservation the next two calls make.
        let mut allocator = RangeAllocator::<3>::new(u64::MAX).unwrap();
        let top = allocator
            .alloc(u64::MAX - 1024, 1)
            .expect("most of the space fits");
        assert_eq!(top.owned_range(), (0, u64::MAX - 1025));
        assert_eq!(allocator.free_range_count(), 1);
        // Rounding the free range's start up to 2048 overflows u64, so this must be skipped. The
        // trial slot it takes has to come back, or the successful allocation below runs out and
        // returns NoMemory instead of a range.
        assert_eq!(
            allocator.alloc(1, 2048).unwrap_err(),
            AllocError::AddressInUse
        );
        // The remaining free range is the last 1024 addresses. Its start is not 64-aligned, so the
        // alignment rounds up inside it rather than wrapping.
        let tail = allocator.alloc(64, 64).unwrap();
        assert_eq!(tail.aligned_start(), align_up(u64::MAX - 1024, 64).unwrap());
        allocator.free(tail).unwrap();
        allocator.free(top).unwrap();
        assert_eq!(allocator.free_range_count(), 1);
    }

    #[test]
    fn exhaustion_returns_address_in_use_and_frees_recover() {
        // One slot holds the free range and one is reserved per live allocation, so eight live
        // allocations need nine slots: this is the arena's cost, not stock's.
        let mut allocator = RangeAllocator::<9>::new(64).unwrap();
        let mut live = Vec::new();
        for _ in 0..8 {
            live.push(allocator.alloc(8, 8).unwrap());
        }
        assert_eq!(allocator.free_range_count(), 0);
        assert_eq!(allocator.alloc(1, 1).unwrap_err(), AllocError::AddressInUse);
        // Freeing one slot at address 0..7 makes exactly that much room again.
        let recycled = live.remove(0);
        assert_eq!(recycled.aligned_start(), 0);
        allocator.free(recycled).unwrap();
        assert_eq!(allocator.free_range_count(), 1);
        let again = allocator.alloc(1, 1).unwrap();
        assert_eq!(again.aligned_start(), 0);
        allocator.free(again).unwrap();
        for allocation in live {
            allocator.free(allocation).unwrap();
        }
        assert_eq!(allocator.free_range_count(), 1);
        allocator.deinit().unwrap();
    }

    #[test]
    fn an_allocation_from_another_allocator_is_refused() {
        let mut a = RangeAllocator::<4>::new(100).unwrap();
        let mut b = RangeAllocator::<4>::new(100).unwrap();
        let from_a = a.alloc(10, 1).unwrap();
        let from_b = b.alloc(20, 1).unwrap();
        // Both pools number their slots the same way, and a's [0, 9] does not overlap b's ranges,
        // so nothing inside b can notice: only the identity can.
        let returned = b.free(from_a).expect_err("b must refuse a's allocation");
        let next = b.alloc(10, 1).unwrap();
        assert_eq!(next.aligned_start(), 20, "b's live range is untouched");
        b.free(next).unwrap();
        // The refused token goes back to its owner and both pools end up whole.
        a.free(returned).unwrap();
        b.free(from_b).unwrap();
        assert_eq!(a.free_range_count(), 1);
        assert_eq!(b.free_range_count(), 1);
    }

    #[test]
    fn random_operations_match_a_first_fit_model() {
        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };

        const N: usize = 64;
        const TOTAL: u64 = 4096;
        let mut allocator = RangeAllocator::<N>::new(TOTAL).unwrap();
        let mut model: Vec<(u64, u64)> = alloc::vec![(0, TOTAL - 1)];
        // (allocation, owned_start, owned_end)
        let mut live: Vec<(Allocation, u64, u64)> = Vec::new();

        for step in 0..2000 {
            // Allocation, or a free of a random live allocation. The live count is capped so the
            // arena always has a slot to reserve; slot exhaustion is not what this test checks.
            if !live.is_empty() && (next() % 3 == 0 || live.len() >= 40) {
                let position = (next() as usize) % live.len();
                let (allocation, owned_start, owned_end) = live.remove(position);
                allocator.free(allocation).unwrap();
                // Model: insert the owned range back and merge neighbours.
                let position = model
                    .iter()
                    .position(|(start, _)| *start > owned_start)
                    .unwrap_or(model.len());
                model.insert(position, (owned_start, owned_end));
                if position + 1 < model.len() && model[position].1 + 1 == model[position + 1].0 {
                    model[position].1 = model[position + 1].1;
                    model.remove(position + 1);
                }
                if position > 0 && model[position - 1].1 + 1 == model[position].0 {
                    model[position - 1].1 = model[position].1;
                    model.remove(position);
                }
            } else {
                let size = 1 + next() % 96;
                let alignment = 1u64 << (next() % 7); // 1..64
                let alignment = if next() % 5 == 0 { 0 } else { alignment };

                // Model the same first-fit walk, then compare.
                let mut expected: Option<(u64, u64, u64)> = None;
                if size <= TOTAL {
                    let limit = TOTAL - size;
                    for (start, end) in model.iter().copied() {
                        if start > limit {
                            break;
                        }
                        let Some(aligned_start) =
                            align_up(start, if alignment == 0 { 1 } else { alignment })
                        else {
                            continue;
                        };
                        let Some(aligned_end) = aligned_start.checked_add(size - 1) else {
                            continue;
                        };
                        if aligned_end <= end {
                            expected = Some((aligned_start, start, aligned_end));
                            break;
                        }
                    }
                }

                // Stock allocates the node before it searches, so a full arena fails with
                // NoMemory whether or not a range would have fit. Only compare against the model
                // when the reservation is possible.
                let can_reserve = model.len() + live.len() < N;
                match allocator.alloc(size, alignment) {
                    Err(error) if !can_reserve => {
                        assert_eq!(error, AllocError::NoMemory, "step {step}");
                        continue;
                    }
                    Ok(allocation) => {
                        let (aligned_start, owned_start, owned_end) =
                            expected.expect("the model must find the fit the allocator found");
                        assert_eq!(allocation.aligned_start(), aligned_start, "step {step}");
                        assert_eq!(allocation.owned_range(), (owned_start, owned_end));
                        // Model: the owned range leaves the free pool.
                        let position = model
                            .iter()
                            .position(|(start, _)| *start == owned_start)
                            .expect("owned range must start a free range");
                        if owned_end == model[position].1 {
                            model.remove(position);
                        } else {
                            model[position].0 = owned_end + 1;
                        }
                        assert!(
                            model.len() + live.len() < N,
                            "the arena must hold every live allocation's slot"
                        );
                        live.push((allocation, owned_start, owned_end));
                    }
                    Err(error) => {
                        assert_eq!(error, AllocError::AddressInUse, "step {step}");
                        assert!(expected.is_none(), "the model found {expected:?}");
                    }
                }
            }

            if step % 37 == 0 {
                check(&allocator, &model);
            }
        }

        check(&allocator, &model);
        for (allocation, _, _) in live {
            allocator.free(allocation).unwrap();
        }
        assert_eq!(allocator.free_range_count(), 1);
        allocator.deinit().unwrap();
    }
}
