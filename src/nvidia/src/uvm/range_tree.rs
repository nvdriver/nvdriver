//! UVM range tree (`uvm_range_tree.c`): disjoint inclusive `[start, end]` ranges, sorted by start.
//!
//! This is the structure UVM keeps its VA allocations in. The stock node carries an `rb_node` and
//! a `list_head`; the tree is ordered by `start`, and the list is the same order, so iteration does
//! not walk parents. [`super::rb_tree`] provides both, and this module adds the range semantics on
//! top of it, taking the node index the tree hands back.
//!
//! Behaviour ported from stock:
//!
//! * `add` rejects any overlap with `NV_ERR_UVM_ADDRESS_IN_USE` ([`AddError::AddressInUse`]) and
//!   asserts `start <= end` ([`AddError::InvalidRange`]).
//! * `split` keeps the existing node and puts the new one *after* it: the existing node ends at
//!   `new_start - 1`, the new node covers `[new_start, old_end]`.
//! * `merge_prev`/`merge_next` only merge when the neighbour is exactly adjacent
//!   (`prev->end == node->start - 1`, `next->start == node->end + 1`), keep the caller's node and
//!   return the removed neighbour's index for reuse.
//!
//! One intentional divergence, in the two operations that move a node's `start`: `shrink_node`
//! and `merge_prev` re-key the node here. Stock writes the new `start` and leaves the tree keyed by
//! the old one (`uvm_range_tree_shrink_node` even says the tree "is not needed currently"), which
//! makes the tree order disagree with the address order and the descent in `range_node_find`
//! answer for stale addresses. Re-keying keeps key == start, so the lookups here are the ones stock
//! would answer with a consistent tree; the visible behaviour for a correct tree is the same.
//! * `find_hole` reports the largest hole containing `addr`, bounded by the surrounding nodes and
//!   by `0`/`u64::MAX` at the ends, and refuses an `addr` inside a node.
//! * `find_hole_in` clamps that hole to the caller's window with `max`/`min` on the low/high edge.
//!
//! `uvm_range_tree.c` is byte-identical in 580.178.04 and 620.73.04. The 620 header adds only
//! `#include "nv-list-helpers.h"` for `list_is_first`, which is a declaration, not behaviour, so
//! this is one 580 behaviour with no `DriverProfile` gate.
//!
//! Deviation, at the allocator boundary only: stock embeds the node in the caller's object and
//! allocates it with the object; here the tree owns `N` nodes and [`AddError::Full`] reports
//! exhaustion. No heap, no `unsafe`, and all locking is up to the caller, as in stock.
//!
//! The `UVM_ASSERT`s of the stock source are `debug_assert!`s here: they state a contract to the
//! caller (a split point inside the range, a shrink that really shrinks), not a runtime outcome.

use super::rb_tree::RbTree;

/// Why a range operation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddError {
    /// The range overlaps a node that is already in the tree (`NV_ERR_UVM_ADDRESS_IN_USE`).
    AddressInUse,
    /// The range is inverted, or a split point is outside the node it splits: the stock source
    /// asserts these instead of returning.
    InvalidRange,
    /// The tree already holds `N` nodes.
    Full,
}

/// One inclusive range.
#[derive(Clone, Copy, Default)]
struct Bounds {
    start: u64,
    end: u64,
}

/// Disjoint inclusive ranges, ordered by start.
pub struct RangeTree<const N: usize> {
    tree: RbTree<N>,
    /// Bounds of the node with the same index. Stale after `remove`, like the stock node's own
    /// fields after the caller frees it.
    bounds: [Bounds; N],
}

impl<const N: usize> Default for RangeTree<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RangeTree<N> {
    pub fn new() -> Self {
        Self {
            tree: RbTree::new(),
            bounds: [Bounds::default(); N],
        }
    }

    pub fn len(&self) -> usize {
        self.tree.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    /// First address of `index`.
    pub fn start(&self, index: u32) -> u64 {
        self.bounds[index as usize].start
    }

    /// Last address of `index`, inclusive.
    pub fn end(&self, index: u32) -> u64 {
        self.bounds[index as usize].end
    }

    /// Number of addresses in `index`'s range (`uvm_range_tree_node_size`).
    ///
    /// Stock computes `end - start + 1` in unsigned arithmetic, so the whole address space
    /// `[0, u64::MAX]` reports 0 rather than panicking. The arithmetic wraps here for the same
    /// result; overflow checks are on in this build, so a plain `+ 1` would be a kernel oops.
    pub fn node_size(&self, index: u32) -> u64 {
        let bounds = &self.bounds[index as usize];
        bounds.end.wrapping_sub(bounds.start).wrapping_add(1)
    }

    /// Lowest address in the tree.
    pub fn first(&self) -> Option<u32> {
        self.tree.first()
    }

    /// Highest address in the tree.
    pub fn last(&self) -> Option<u32> {
        self.tree.last()
    }

    /// Previous range in address order.
    pub fn prev(&self, index: u32) -> Option<u32> {
        self.tree.prev(index)
    }

    /// Next range in address order.
    pub fn next(&self, index: u32) -> Option<u32> {
        self.tree.next(index)
    }

    /// Ranges in address order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.tree.iter()
    }

    /// Node whose range contains `addr`, if any (`uvm_range_tree_find`).
    ///
    /// Stock descends comparing `addr` against `start` and `end`. Because the ranges are disjoint
    /// and sorted by start, the only node that can contain `addr` is the one with the greatest
    /// start at or below it, so the predecessor query reaches the same node.
    pub fn find(&self, addr: u64) -> Option<u32> {
        let index = self.tree.find_le(addr)?;
        if self.bounds[index as usize].end >= addr {
            Some(index)
        } else {
            None
        }
    }

    /// Insert `[start, end]` (`uvm_range_tree_add`).
    ///
    /// Stock finds the node containing `start` (an overlap if there is one), checks the node it
    /// descended to, and for a right-side insert also checks that node's successor. In a tree
    /// ordered by start those checks are exactly "overlaps the predecessor" and "overlaps the
    /// successor", and a left-side insert cannot overlap the predecessor (that node would have
    /// contained `start` and the first search would have found it), which is the assertion stock
    /// makes there. The same three tests are made here, in the same order.
    pub fn add(&mut self, start: u64, end: u64) -> Result<u32, AddError> {
        self.check_add(start, end)?;
        let slot = self.tree.reserve().ok_or(AddError::Full)?;
        self.put_reserved(slot, start, end)
    }

    /// Reserve a node for a range that will be added later without the insert being able to fail.
    ///
    /// The range allocator holds one per live allocation, which is what stock's pre-allocated
    /// `uvm_range_tree_node_t` is for: freeing an allocation must not need memory.
    pub fn reserve(&mut self) -> Option<u32> {
        self.tree.reserve()
    }

    /// Return a reserved node to the free list without adding a range.
    ///
    /// False if `slot` was not reserved, in which case nothing changes.
    pub fn release_slot(&mut self, slot: u32) -> bool {
        self.tree.release_slot(slot)
    }

    /// Slots that can still be reserved. Test-only; see [`RbTree::spare_slot_count`].
    #[cfg(test)]
    pub fn spare_slot_count(&self) -> usize {
        self.tree.spare_slot_count()
    }

    /// Add `[start, end]` in a slot obtained from [`Self::reserve`] (`uvm_range_tree_add`).
    pub fn put(&mut self, slot: u32, start: u64, end: u64) -> Result<u32, AddError> {
        self.check_add(start, end)?;
        self.put_reserved(slot, start, end)
    }

    fn put_reserved(&mut self, slot: u32, start: u64, end: u64) -> Result<u32, AddError> {
        self.tree
            .insert_with_slot(slot, start)
            .map_err(|_| AddError::AddressInUse)?;
        self.bounds[slot as usize] = Bounds { start, end };
        Ok(slot)
    }

    /// The three overlap tests of `add`, in stock's order.
    fn check_add(&self, start: u64, end: u64) -> Result<(), AddError> {
        if start > end {
            return Err(AddError::InvalidRange);
        }
        if self.find(start).is_some() {
            return Err(AddError::AddressInUse);
        }
        let prev = self.tree.find_le(start);
        if let Some(prev) = prev {
            if self.bounds[prev as usize].end >= start {
                return Err(AddError::AddressInUse);
            }
        }
        let next = match prev {
            Some(prev) => self.tree.next(prev),
            None => self.tree.first(),
        };
        if let Some(next) = next {
            if self.bounds[next as usize].start <= end {
                return Err(AddError::AddressInUse);
            }
        }
        Ok(())
    }

    /// Remove `index` from the tree (`uvm_range_tree_remove`).
    pub fn remove(&mut self, index: u32) {
        self.tree.remove(index);
    }

    /// Shrink `index` to `[new_start, new_end]` (`uvm_range_tree_shrink_node`).
    ///
    /// The new range must be a subrange of the old one, as stock asserts.
    ///
    /// Stock writes the two fields and explicitly ignores the tree ("The tree is not needed
    /// currently, but might be in the future"), which leaves the node ordered by its old start while
    /// its `start` field says otherwise. Here the node is re-keyed, so the tree order always equals
    /// the address order and `find` stays a plain predecessor query; the resulting lookups are the
    /// ones stock would answer if its ordering had not gone stale. The slot comes back free-list
    /// last-in-first-out, so the caller's index stays valid.
    pub fn shrink_node(&mut self, index: u32, new_start: u64, new_end: u64) {
        let bounds = self.bounds[index as usize];
        debug_assert!(new_start <= new_end, "inverted shrink range");
        debug_assert!(bounds.start <= new_start, "shrink moves the start forwards");
        debug_assert!(bounds.end >= new_end, "shrink moves the end backwards");

        if new_start == bounds.start {
            self.bounds[index as usize].end = new_end;
            return;
        }
        self.rekey(index, new_start, new_end);
    }

    /// Move `index`'s start, keeping the tree key equal to it.
    ///
    /// The tree is ordered by start, so any operation that changes a start has to re-key the node;
    /// otherwise the key and the range disagree and the predecessor query answers for the old
    /// address. The new start lies inside the node's own range, so nothing can collide, and the
    /// free list is last-in-first-out, so the caller keeps its index.
    fn rekey(&mut self, index: u32, start: u64, end: u64) {
        self.tree.remove(index);
        let rekeyed = self
            .tree
            .insert(start)
            .expect("a re-key inside the node's own range cannot collide or overflow");
        debug_assert_eq!(rekeyed, index, "the free list must hand the same slot back");
        self.bounds[rekeyed as usize] = Bounds { start, end };
    }

    /// Split `index` at `new_start`, keeping the caller's node as the lower half
    /// (`uvm_range_tree_split`).
    ///
    /// Stock writes `new->end = existing->end; existing->end = new->start - 1` and asserts that the
    /// insert cannot collide. The returned index is the new upper half.
    pub fn split(&mut self, index: u32, new_start: u64) -> Result<u32, AddError> {
        let bounds = self.bounds[index as usize];
        if new_start <= bounds.start || new_start > bounds.end {
            return Err(AddError::InvalidRange);
        }
        self.bounds[index as usize].end = new_start - 1;
        match self.add(new_start, bounds.end) {
            Ok(new) => Ok(new),
            Err(error) => {
                // Stock asserts the insert cannot fail; leave the node as it was if it somehow does.
                self.bounds[index as usize] = bounds;
                Err(error)
            }
        }
    }

    /// Merge with the immediately preceding range (`uvm_range_tree_merge_prev`).
    ///
    /// Returns the index of the removed neighbour when the ranges are adjacent, `None` otherwise.
    /// That index's slot is free for reuse, as the stock caller frees the returned node.
    pub fn merge_prev(&mut self, index: u32) -> Option<u32> {
        let prev = self.tree.prev(index)?;
        let prev_start = self.bounds[prev as usize].start;
        let end = self.bounds[index as usize].end;
        if self.bounds[prev as usize].end != self.bounds[index as usize].start.wrapping_sub(1) {
            return None;
        }
        self.remove(prev);
        // The start moves backwards, so the node has to be re-keyed to stay ordered.
        self.rekey(index, prev_start, end);
        Some(prev)
    }

    /// Merge with the immediately following range (`uvm_range_tree_merge_next`).
    pub fn merge_next(&mut self, index: u32) -> Option<u32> {
        let next = self.tree.next(index)?;
        let next_end = self.bounds[next as usize].end;
        if self.bounds[next as usize].start != self.bounds[index as usize].end.wrapping_add(1) {
            return None;
        }
        self.remove(next);
        self.bounds[index as usize].end = next_end;
        Some(next)
    }

    /// First node intersecting `[start, end]`, if any (`uvm_range_tree_iter_first`).
    pub fn iter_first(&self, start: u64, end: u64) -> Option<u32> {
        if start > end {
            return None;
        }
        if let Some(node) = self.find(start) {
            return Some(node);
        }
        // No node contains `start`, so the first node after it starts above it.
        let next = match self.tree.find_le(start) {
            Some(prev) => self.tree.next(prev),
            None => self.tree.first(),
        };
        match next {
            Some(node) if self.bounds[node as usize].start <= end => Some(node),
            _ => None,
        }
    }

    /// Next node after `index` while it still intersects the end of the window
    /// (`uvm_range_tree_iter_next`).
    pub fn iter_next(&self, index: u32, end: u64) -> Option<u32> {
        let next = self.tree.next(index)?;
        if self.bounds[next as usize].start <= end {
            Some(next)
        } else {
            None
        }
    }

    /// Previous node before `index` while its **start** is inside the window
    /// (`uvm_range_tree_iter_prev`).
    ///
    /// Stock tests `prev->start >= start`, not the predecessor's end: a range that starts below the
    /// window but extends into it ends the iteration. That is stock's contract, reproduced here.
    pub fn iter_prev(&self, index: u32, start: u64) -> Option<u32> {
        let prev = self.tree.prev(index)?;
        if self.bounds[prev as usize].start >= start {
            Some(prev)
        } else {
            None
        }
    }

    /// Largest hole containing `addr` (`uvm_range_tree_find_hole`).
    ///
    /// Returns `(hole_start, hole_end)`; stock's `start`/`end` out-parameters may be `NULL`, and
    /// both are always reported here.
    pub fn find_hole(&self, addr: u64) -> Result<(u64, u64), AddError> {
        let (hole_end, before) = match self.iter_first(addr, u64::MAX) {
            Some(node) => {
                let node_start = self.bounds[node as usize].start;
                if node_start <= addr {
                    return Err(AddError::AddressInUse);
                }
                // `node_start > addr`, so the subtraction cannot wrap.
                (node_start - 1, self.tree.prev(node))
            }
            None => (u64::MAX, self.tree.last()),
        };
        let hole_start = match before {
            Some(node) => self.bounds[node as usize].end.wrapping_add(1),
            None => 0,
        };
        Ok((hole_start, hole_end))
    }

    /// `find_hole` clamped to `[start, end]` (`uvm_range_tree_find_hole_in`).
    ///
    /// Stock asserts that `start <= addr <= end`; that is the caller's contract.
    pub fn find_hole_in(&self, addr: u64, start: u64, end: u64) -> Result<(u64, u64), AddError> {
        debug_assert!(
            start <= addr && addr <= end,
            "addr outside the clamping window"
        );
        let (hole_start, hole_end) = self.find_hole(addr)?;
        Ok((hole_start.max(start), hole_end.min(end)))
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use alloc::vec::Vec;

    /// Sorted, disjoint, and the list order agrees with address order.
    fn check<const N: usize>(tree: &RangeTree<N>) {
        let mut previous: Option<(u64, u64)> = None;
        let mut count = 0;
        for index in tree.iter() {
            let range = (tree.start(index), tree.end(index));
            assert!(range.0 <= range.1, "inverted range {range:?}");
            if let Some(prev) = previous {
                assert!(
                    prev.1 < range.0,
                    "ranges {prev:?} and {range:?} overlap or are unsorted"
                );
            }
            previous = Some(range);
            count += 1;
        }
        assert_eq!(count, tree.len());
        assert_eq!(tree.first().is_none(), tree.is_empty());
        assert_eq!(tree.last().is_none(), tree.is_empty());
    }

    #[test]
    fn add_find_and_overlap_rejection() {
        let mut tree = RangeTree::<8>::new();
        let a = tree.add(100, 199).unwrap();
        assert_eq!(tree.find(100), Some(a));
        assert_eq!(tree.find(150), Some(a));
        assert_eq!(tree.find(199), Some(a));
        assert_eq!(tree.find(99), None);
        assert_eq!(tree.find(200), None);
        assert_eq!(tree.add(150, 250), Err(AddError::AddressInUse));
        // Extending left under the existing range: rejected against the successor.
        assert_eq!(tree.add(50, 100), Err(AddError::AddressInUse));
        // Extending right over it: rejected against the predecessor.
        assert_eq!(tree.add(150, 160), Err(AddError::AddressInUse));
        assert_eq!(tree.add(199, 199), Err(AddError::AddressInUse));
        // Adjacent on both sides is allowed, and the neighbours are what decide it.
        tree.add(200, 299).unwrap();
        tree.add(0, 99).unwrap();
        check(&tree);
        assert_eq!(tree.len(), 3);
        assert_eq!(tree.add(10, 5), Err(AddError::InvalidRange));
        assert_eq!(tree.first(), tree.find(0));
        assert_eq!(tree.last(), tree.find(200));
    }

    #[test]
    fn a_reserved_slot_takes_a_range() {
        let mut tree = RangeTree::<4>::new();
        tree.add(0, 99).unwrap();
        let slot = tree.reserve().expect("room for one more range");
        assert_eq!(tree.len(), 1);
        tree.put(slot, 200, 299).unwrap();
        check(&tree);
        assert_eq!(tree.find(250), Some(slot));
        // A reserved slot is still subject to the overlap rules.
        let spare = tree.reserve().unwrap();
        assert_eq!(tree.put(spare, 50, 150), Err(AddError::AddressInUse));
        tree.release_slot(spare);
        check(&tree);
    }

    #[test]
    fn split_keeps_the_lower_half() {
        let mut tree = RangeTree::<8>::new();
        let node = tree.add(0, 999).unwrap();
        let upper = tree.split(node, 500).unwrap();
        check(&tree);
        assert_eq!((tree.start(node), tree.end(node)), (0, 499));
        assert_eq!((tree.start(upper), tree.end(upper)), (500, 999));
        assert_eq!(tree.node_size(node), 500);
        assert_eq!(tree.node_size(upper), 500);
        assert_eq!(tree.prev(upper), Some(node));
        assert_eq!(tree.find(499), Some(node));
        assert_eq!(tree.find(500), Some(upper));
        // A split point must fall inside the node and above its start.
        assert_eq!(tree.split(node, 0), Err(AddError::InvalidRange));
        assert_eq!(tree.split(node, 500), Err(AddError::InvalidRange));
    }

    #[test]
    fn shrink_updates_both_bounds() {
        let mut tree = RangeTree::<4>::new();
        let node = tree.add(1000, 2000).unwrap();
        tree.shrink_node(node, 1100, 1200);
        check(&tree);
        assert_eq!((tree.start(node), tree.end(node)), (1100, 1200));
        assert_eq!(tree.node_size(node), 101);
        assert_eq!(tree.find(1050), None);
        assert_eq!(tree.find(1150), Some(node));
    }

    #[test]
    fn merges_only_adjacent_ranges() {
        let mut tree = RangeTree::<8>::new();
        let lower = tree.add(0, 99).unwrap();
        let upper = tree.add(100, 199).unwrap();
        let far = tree.add(300, 399).unwrap();
        check(&tree);

        assert_eq!(tree.merge_next(far), None);
        assert_eq!(tree.merge_prev(lower), None);

        let removed = tree.merge_next(lower).expect("100 follows 99");
        assert_eq!(removed, upper);
        check(&tree);
        assert_eq!((tree.start(lower), tree.end(lower)), (0, 199));

        let ahead = tree.add(200, 299).unwrap();
        let removed = tree.merge_next(lower).expect("200 follows 199");
        assert_eq!(removed, ahead);
        assert_eq!((tree.start(lower), tree.end(lower)), (0, 299));
        check(&tree);

        let next_end = tree.end(far);
        let removed = tree.merge_prev(far).expect("300 follows 299");
        assert_eq!(removed, lower);
        assert_eq!((tree.start(far), tree.end(far)), (0, next_end));
        check(&tree);
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn node_size_wraps_like_stock_for_the_whole_address_space() {
        let mut tree = RangeTree::<4>::new();
        let whole = tree
            .add(0, u64::MAX)
            .expect("an empty tree takes any range");
        // Stock's unsigned `end - start + 1` reports 0 here; overflow checks are on in this build,
        // so a plain `+ 1` would panic instead.
        assert_eq!(tree.node_size(whole), 0);
        tree.remove(whole);
        let single = tree.add(5, 5).unwrap();
        assert_eq!(tree.node_size(single), 1);
        let span = tree.add(7, 11).unwrap();
        assert_eq!(tree.node_size(span), 5);
    }

    #[test]
    fn holes_are_bounded_by_neighbours_and_the_address_space() {
        let empty = RangeTree::<4>::new();
        assert_eq!(empty.find_hole(0), Ok((0, u64::MAX)));
        assert_eq!(empty.find_hole(u64::MAX), Ok((0, u64::MAX)));

        let mut tree = RangeTree::<8>::new();
        tree.add(100, 199).unwrap();
        tree.add(300, 399).unwrap();
        check(&tree);
        // Before the first node and after the last one.
        assert_eq!(tree.find_hole(0), Ok((0, 99)));
        assert_eq!(tree.find_hole(99), Ok((0, 99)));
        assert_eq!(tree.find_hole(100), Err(AddError::AddressInUse));
        assert_eq!(tree.find_hole(199), Err(AddError::AddressInUse));
        // Between two nodes, and past the end of the tree.
        assert_eq!(tree.find_hole(200), Ok((200, 299)));
        assert_eq!(tree.find_hole(299), Ok((200, 299)));
        assert_eq!(tree.find_hole(400), Ok((400, u64::MAX)));
        assert_eq!(tree.find_hole(u64::MAX - 1), Ok((400, u64::MAX)));
        // A node at address 0 leaves no hole below it, and no wrap in `end + 1`.
        let mut at_zero = RangeTree::<4>::new();
        at_zero.add(0, 0).unwrap();
        assert_eq!(at_zero.find_hole(1), Ok((1, u64::MAX)));
        assert_eq!(at_zero.find_hole(0), Err(AddError::AddressInUse));
    }

    #[test]
    fn find_hole_in_clamps_to_the_window() {
        let mut tree = RangeTree::<8>::new();
        tree.add(100, 199).unwrap();
        // Hole is (0, 99): the window clips the high end.
        assert_eq!(tree.find_hole_in(50, 0, 60), Ok((0, 60)));
        assert_eq!(tree.find_hole_in(50, 10, 99), Ok((10, 99)));
        // Past the last node the hole is (200, u64::MAX): the window clips both ends.
        assert_eq!(tree.find_hole_in(400, 300, 500), Ok((300, 500)));
        assert_eq!(tree.find_hole_in(400, 0, 500), Ok((200, 500)));
        // A contained address is still refused.
        assert_eq!(tree.find_hole_in(150, 0, 1000), Err(AddError::AddressInUse));
    }

    #[test]
    fn bounded_iteration_stops_at_the_window() {
        let mut tree = RangeTree::<8>::new();
        let a = tree.add(0, 9).unwrap();
        let b = tree.add(20, 29).unwrap();
        let c = tree.add(40, 49).unwrap();
        check(&tree);
        assert_eq!(tree.iter_first(0, 100), Some(a));
        assert_eq!(tree.iter_first(5, 100), Some(a));
        assert_eq!(tree.iter_first(10, 100), Some(b));
        assert_eq!(tree.iter_first(10, 19), None);
        assert_eq!(tree.iter_first(30, 39), None);
        assert_eq!(tree.iter_first(30, 40), Some(c));
        assert_eq!(tree.iter_first(50, 1000), None);

        assert_eq!(tree.iter_next(a, 19), None);
        assert_eq!(tree.iter_next(a, 20), Some(b));
        assert_eq!(tree.iter_next(b, 39), None);
        assert_eq!(tree.iter_next(b, 40), Some(c));
        assert_eq!(tree.iter_next(c, u64::MAX), None);

        assert_eq!(tree.iter_prev(c, 30), None);
        assert_eq!(tree.iter_prev(c, 20), Some(b));
        assert_eq!(tree.iter_prev(b, 0), Some(a));
        assert_eq!(tree.iter_prev(a, 0), None);
    }

    #[test]
    fn random_operations_match_a_sorted_model() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };

        const N: usize = 48;
        let mut tree = RangeTree::<N>::new();
        let mut model: Vec<(u64, u64, u32)> = Vec::new();

        let overlaps = |model: &Vec<(u64, u64, u32)>, start: u64, end: u64| {
            model.iter().any(|(s, e, _)| *s <= end && start <= *e)
        };

        for step in 0..3000 {
            match next() % 6 {
                0..=2 => {
                    let start = next() % 512;
                    let end = start + (next() % 32);
                    let got = tree.add(start, end);
                    if overlaps(&model, start, end) {
                        assert_eq!(got, Err(AddError::AddressInUse), "step {step}");
                    } else if model.len() == N {
                        assert_eq!(got, Err(AddError::Full));
                    } else {
                        let index = got.expect("disjoint range must be accepted");
                        assert_eq!((tree.start(index), tree.end(index)), (start, end));
                        let position = model
                            .iter()
                            .position(|(s, _, _)| *s > start)
                            .unwrap_or(model.len());
                        model.insert(position, (start, end, index));
                    }
                }
                3 => {
                    if !model.is_empty() {
                        let position = (next() as usize) % model.len();
                        let (_, _, index) = model.remove(position);
                        tree.remove(index);
                    }
                }
                4 => {
                    // Split, merging, and query order against the model.
                    if !model.is_empty() {
                        let position = (next() as usize) % model.len();
                        let (start, end, index) = model[position];
                        if end > start {
                            let pivot = start + 1 + next() % (end - start);
                            let upper = tree.split(index, pivot).expect("split inside the range");
                            model[position].1 = pivot - 1;
                            model.insert(position + 1, (pivot, end, upper));
                        }
                    }
                }
                _ => {
                    // Merge, with the model deciding whether the neighbour is adjacent, so both a
                    // merge and a refusal are checked rather than only the successful case.
                    if !model.is_empty() {
                        let position = (next() as usize) % model.len();
                        let index = model[position].2;

                        let adjacent_next = model
                            .get(position + 1)
                            .is_some_and(|(s, _, _)| *s == model[position].1.wrapping_add(1));
                        assert_eq!(
                            tree.merge_next(index).is_some(),
                            adjacent_next,
                            "merge_next, position {position}, step {step}"
                        );
                        if adjacent_next {
                            model[position].1 = model[position + 1].1;
                            model.remove(position + 1);
                        }

                        let adjacent_prev = position
                            .checked_sub(1)
                            .is_some_and(|prev| model[prev].1 == model[position].0.wrapping_sub(1));
                        assert_eq!(
                            tree.merge_prev(index).is_some(),
                            adjacent_prev,
                            "merge_prev, position {position}, step {step}"
                        );
                        if adjacent_prev {
                            model[position].0 = model[position - 1].0;
                            model.remove(position - 1);
                        }
                    }
                }
            }

            if step % 31 == 0 {
                check(&tree);
                let keys: Vec<u64> = model.iter().map(|(s, _, _)| *s).collect();
                let tree_keys: Vec<u64> = tree.iter().map(|i| tree.start(i)).collect();
                assert_eq!(tree_keys, keys, "step {step}");
            }
        }

        check(&tree);
        let keys: Vec<u64> = model.iter().map(|(s, _, _)| *s).collect();
        let tree_keys: Vec<u64> = tree.iter().map(|i| tree.start(i)).collect();
        assert_eq!(tree_keys, keys);

        // Queries against a brute-force scan of the model.
        for _ in 0..500 {
            let addr = next() % 600;
            let expected = model
                .iter()
                .find(|(s, e, _)| *s <= addr && addr <= *e)
                .map(|(_, _, index)| *index);
            assert_eq!(tree.find(addr), expected, "find({addr})");

            let hole = model
                .iter()
                .find(|(s, e, _)| *s <= addr && addr <= *e)
                .is_some();
            let before = model.iter().rfind(|(_, e, _)| *e < addr);
            let after = model.iter().find(|(s, _, _)| *s > addr);
            let expected_hole = if hole {
                Err(AddError::AddressInUse)
            } else {
                Ok((
                    before.map(|(_, e, _)| e + 1).unwrap_or(0),
                    after.map(|(s, _, _)| s - 1).unwrap_or(u64::MAX),
                ))
            };
            assert_eq!(tree.find_hole(addr), expected_hole, "find_hole({addr})");
        }
    }
}
