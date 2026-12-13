//! UVM red-black tree (`uvm_rb_tree.c`), used by the range tree and the block bookkeeping.
//!
//! `uvm_rb_tree.c` and `uvm_rb_tree.h` are byte-identical in 580.178.04 and 620.73.04 (verified
//! with `cmp` against both reference trees), so this port is a 580 behaviour, not a profile
//! variant: there is nothing here for `DriverProfile` to select.
//!
//! The stock tree is an intrusive Linux `rb_node` plus a doubly linked list threaded through
//! the nodes in key order. The list exists so iteration is O(1) per step instead of walking
//! parents for every successor; `uvm_rb_tree_next`/`prev` read it, and `for_each` walks it.
//! Both structures are reproduced here:
//!
//! * the red-black tree answers `find`, and keeps `insert` at O(log n);
//! * `next`/`prev`/`first`/`last` read the list links the insert maintains.
//!
//! The stock API takes node pointers because the node is embedded in a caller object
//! (`rb_entry`). This port is arena based instead: `insert` returns an index, the caller keeps
//! its payload beside the tree, and every operation takes that index. The tree owns up to `N`
//! nodes and reports [`InsertError::Full`] rather than allocating, which is what the kernel
//! build needs (`#![no_std]`, no heap).
//!
//! Deviation from the stock source, stated because it is behavioural only at the malloc
//! boundary: stock has no "tree is full" case, because every insert also allocates.
//!
//! Stock invariants kept: keys are unique (`NV_ERR_IN_USE` on a duplicate, [`InsertError::InUse`]
//! here); the list order and the in-order traversal agree at all times; `first`/`last` track
//! the ends of the list, so an empty tree has neither.
//!
//! All locking is up to the caller, as in stock.

/// The absent-child index. `u32::MAX` never names a node.
pub const NIL: u32 = u32::MAX;

/// Why [`RbTree::insert`] refused a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertError {
    /// A node with that key is already in the tree (`NV_ERR_IN_USE` in stock).
    InUse,
    /// The tree already holds `N` nodes.
    Full,
}

#[derive(Clone, Copy)]
struct Node {
    key: u64,
    left: u32,
    right: u32,
    parent: u32,
    /// Key-order successor (`list.next` in stock).
    next: u32,
    /// Key-order predecessor (`list.prev` in stock).
    prev: u32,
    red: bool,
}

const EMPTY: Node = Node {
    key: 0,
    left: NIL,
    right: NIL,
    parent: NIL,
    next: NIL,
    prev: NIL,
    red: false,
};

/// A red-black tree of unique `u64` keys with O(1) ordered iteration.
pub struct RbTree<const N: usize> {
    nodes: [Node; N],
    /// Head of the free list, threaded through [`Node::left`] of released nodes.
    free: u32,
    root: u32,
    first: u32,
    last: u32,
    /// Parent recorded when a real child is replaced by `NIL`, so the delete fixup can reach
    /// the doubly black node's sibling. Stock reads it from the sentinel node it does not have.
    nil_parent: u32,
    len: usize,
}

impl<const N: usize> Default for RbTree<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RbTree<N> {
    pub fn new() -> Self {
        let mut nodes = [EMPTY; N];
        let mut i = 0;
        while i < N {
            nodes[i].left = if i + 1 < N { (i + 1) as u32 } else { NIL };
            i += 1;
        }
        Self {
            nodes,
            free: if N == 0 { NIL } else { 0 },
            root: NIL,
            first: NIL,
            last: NIL,
            nil_parent: NIL,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Key of `index`. Panics only if `index` is out of range.
    ///
    /// A released slot still answers with its last stored key, which is zero because releasing
    /// clears the node. Stock frees the node instead, so reading it there is a use-after-free;
    /// this bracket does not claim to detect that, because the links alone cannot tell a released
    /// slot from a live single-node tree. Callers pass indices they hold live.
    pub fn key(&self, index: u32) -> u64 {
        self.nodes[index as usize].key
    }

    /// First node in key order, or `None` if the tree is empty (`uvm_rb_tree_first`).
    pub fn first(&self) -> Option<u32> {
        self.opt(self.first)
    }

    /// Last node in key order, or `None` if the tree is empty.
    pub fn last(&self) -> Option<u32> {
        self.opt(self.last)
    }

    /// Next node in key order, or `None` at the end (`uvm_rb_tree_next`).
    pub fn next(&self, index: u32) -> Option<u32> {
        self.opt(self.nodes[index as usize].next)
    }

    /// Previous node in key order, or `None` at the start (`uvm_rb_tree_prev`).
    pub fn prev(&self, index: u32) -> Option<u32> {
        self.opt(self.nodes[index as usize].prev)
    }

    /// Greatest node whose key is `<= key`, or `None` when every key is greater. The range tree
    /// uses this as its predecessor query: with disjoint ranges sorted by start, the node that
    /// could contain an address is the greatest start at or below it.
    pub fn find_le(&self, key: u64) -> Option<u32> {
        let mut cur = self.root;
        let mut best = NIL;
        while cur != NIL {
            let node = &self.nodes[cur as usize];
            if node.key <= key {
                best = cur;
                cur = node.right;
            } else {
                cur = node.left;
            }
        }
        self.opt(best)
    }

    /// Node whose key is exactly `key` (`uvm_rb_tree_find`).
    pub fn find(&self, key: u64) -> Option<u32> {
        let mut cur = self.root;
        while cur != NIL {
            let node = &self.nodes[cur as usize];
            if key == node.key {
                return Some(cur);
            }
            cur = if key < node.key {
                node.left
            } else {
                node.right
            };
        }
        None
    }

    /// Insert `key` and return its node (`uvm_rb_tree_insert`).
    pub fn insert(&mut self, key: u64) -> Result<u32, InsertError> {
        let parent = self.search_parent(key)?;
        let z = self.alloc().ok_or(InsertError::Full)?;
        self.link_new(z, parent, key);
        Ok(z)
    }

    /// Take a node out of the free list without keying it.
    ///
    /// This is the arena's form of stock's `uvm_kvmalloc` at a point where the insert must not be
    /// able to fail later: the range allocator reserves one node per allocation so that freeing it
    /// can always re-insert (stock does the same, and says so in `uvm_range_allocator_alloc`).
    /// Hand the slot back with [`Self::insert_with_slot`], or to the free list with
    /// [`Self::release_slot`].
    pub fn reserve(&mut self) -> Option<u32> {
        self.alloc()
    }

    /// Insert `key` in a slot obtained from [`Self::reserve`].
    pub fn insert_with_slot(&mut self, slot: u32, key: u64) -> Result<(), InsertError> {
        debug_assert!(self.is_reserved(slot), "slot is not a reserved node");
        let parent = self.search_parent(key)?;
        self.link_new(slot, parent, key);
        Ok(())
    }

    /// Return a reserved slot to the free list without inserting it.
    pub fn release_slot(&mut self, slot: u32) {
        debug_assert!(self.is_reserved(slot), "slot is not a reserved node");
        self.release(slot);
    }

    /// True for a slot that is neither in the tree nor in the free list.
    fn is_reserved(&self, slot: u32) -> bool {
        (slot as usize) < N && {
            let node = &self.nodes[slot as usize];
            node.left == NIL
                && node.right == NIL
                && node.parent == NIL
                && node.next == NIL
                && node.prev == NIL
                && !node.red
        }
    }

    /// Where `key` belongs, or [`InsertError::InUse`] if it is already there.
    fn search_parent(&self, key: u64) -> Result<u32, InsertError> {
        let mut parent = NIL;
        let mut cur = self.root;
        while cur != NIL {
            let node = &self.nodes[cur as usize];
            if key == node.key {
                return Err(InsertError::InUse);
            }
            parent = cur;
            cur = if key < node.key {
                node.left
            } else {
                node.right
            };
        }
        Ok(parent)
    }

    /// Link an already-allocated node under `parent` and rebalance.
    fn link_new(&mut self, z: u32, parent: u32, key: u64) {
        self.nodes[z as usize] = Node {
            key,
            red: true,
            ..EMPTY
        };

        if parent == NIL {
            // Empty tree: the new node is the root and the whole list.
            self.root = z;
            self.first = z;
            self.last = z;
        } else {
            self.nodes[z as usize].parent = parent;
            if key < self.nodes[parent as usize].key {
                // Stock: `rb_link_node(..., &parent->rb_left)` then `list_add_tail(..., &parent->list)`,
                // i.e. the node goes immediately before its parent in key order.
                self.nodes[parent as usize].left = z;
                self.link_before(z, parent);
            } else {
                // `rb_link_node(..., &parent->rb_right)` then `list_add(..., &parent->list)`, i.e.
                // immediately after its parent.
                self.nodes[parent as usize].right = z;
                self.link_after(z, parent);
            }
        }

        self.insert_fixup(z);
        self.len += 1;
    }

    /// Remove `index` from the tree and release its slot (`uvm_rb_tree_remove`).
    pub fn remove(&mut self, index: u32) {
        let left = self.nodes[index as usize].left;
        let right = self.nodes[index as usize].right;
        // `y` is the node the fixup starts from: the removed node itself, or the successor that
        // takes its place. `y_red` is the colour that leaves the tree, which is what decides
        // whether the fixup runs at all.
        let (x, y_red);

        if left == NIL {
            x = right;
            self.transplant(index, x);
            y_red = self.nodes[index as usize].red;
        } else if right == NIL {
            x = left;
            self.transplant(index, x);
            y_red = self.nodes[index as usize].red;
        } else {
            let y = self.minimum(right);
            y_red = self.nodes[y as usize].red;
            x = self.nodes[y as usize].right;
            if self.nodes[y as usize].parent == index {
                // `x` may be NIL, whose parent the fixup still needs.
                self.set_parent(x, y);
            } else {
                self.transplant(y, x);
                self.nodes[y as usize].right = right;
                self.nodes[right as usize].parent = y;
            }
            self.transplant(index, y);
            self.nodes[y as usize].left = left;
            self.nodes[left as usize].parent = y;
            self.nodes[y as usize].red = self.nodes[index as usize].red;
        }

        self.unlink(index);
        self.release(index);
        self.len -= 1;
        if !y_red {
            self.delete_fixup(x);
        }
    }

    /// Nodes in key order.
    pub fn iter(&self) -> Iter<'_, N> {
        Iter {
            tree: self,
            cursor: self.first,
        }
    }

    fn opt(&self, index: u32) -> Option<u32> {
        if index == NIL {
            None
        } else {
            Some(index)
        }
    }

    fn alloc(&mut self) -> Option<u32> {
        let index = self.free;
        if index == NIL {
            return None;
        }
        self.free = self.nodes[index as usize].left;
        self.nodes[index as usize] = EMPTY;
        Some(index)
    }

    fn release(&mut self, index: u32) {
        // A released slot is off both the tree and the list, so `left` carries the free list.
        self.nodes[index as usize] = Node {
            left: self.free,
            ..EMPTY
        };
        self.free = index;
    }

    fn link_before(&mut self, index: u32, anchor: u32) {
        let prev = self.nodes[anchor as usize].prev;
        self.nodes[index as usize].prev = prev;
        self.nodes[index as usize].next = anchor;
        self.nodes[anchor as usize].prev = index;
        if prev == NIL {
            self.first = index;
        } else {
            self.nodes[prev as usize].next = index;
        }
    }

    fn link_after(&mut self, index: u32, anchor: u32) {
        let next = self.nodes[anchor as usize].next;
        self.nodes[index as usize].next = next;
        self.nodes[index as usize].prev = anchor;
        self.nodes[anchor as usize].next = index;
        if next == NIL {
            self.last = index;
        } else {
            self.nodes[next as usize].prev = index;
        }
    }

    fn unlink(&mut self, index: u32) {
        let prev = self.nodes[index as usize].prev;
        let next = self.nodes[index as usize].next;
        if prev == NIL {
            self.first = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == NIL {
            self.last = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
    }

    fn is_red(&self, index: u32) -> bool {
        index != NIL && self.nodes[index as usize].red
    }

    fn set_red(&mut self, index: u32, red: bool) {
        if index != NIL {
            self.nodes[index as usize].red = red;
        }
    }

    fn left_of(&self, index: u32) -> u32 {
        if index == NIL {
            NIL
        } else {
            self.nodes[index as usize].left
        }
    }

    fn right_of(&self, index: u32) -> u32 {
        if index == NIL {
            NIL
        } else {
            self.nodes[index as usize].right
        }
    }

    fn set_parent(&mut self, index: u32, parent: u32) {
        if index == NIL {
            self.nil_parent = parent;
        } else {
            self.nodes[index as usize].parent = parent;
        }
    }

    fn parent_of(&self, index: u32) -> u32 {
        if index == NIL {
            self.nil_parent
        } else {
            self.nodes[index as usize].parent
        }
    }

    fn minimum(&self, mut index: u32) -> u32 {
        while self.nodes[index as usize].left != NIL {
            index = self.nodes[index as usize].left;
        }
        index
    }

    fn transplant(&mut self, u: u32, v: u32) {
        let parent = self.nodes[u as usize].parent;
        if parent == NIL {
            self.root = v;
        } else if self.nodes[parent as usize].left == u {
            self.nodes[parent as usize].left = v;
        } else {
            self.nodes[parent as usize].right = v;
        }
        self.set_parent(v, parent);
    }

    fn rotate_left(&mut self, x: u32) {
        let y = self.nodes[x as usize].right;
        debug_assert!(y != NIL, "rotate_left on a node without a right child");
        let beta = self.nodes[y as usize].left;
        self.nodes[x as usize].right = beta;
        if beta != NIL {
            self.nodes[beta as usize].parent = x;
        }
        let parent = self.nodes[x as usize].parent;
        self.nodes[y as usize].parent = parent;
        if parent == NIL {
            self.root = y;
        } else if self.nodes[parent as usize].left == x {
            self.nodes[parent as usize].left = y;
        } else {
            self.nodes[parent as usize].right = y;
        }
        self.nodes[y as usize].left = x;
        self.nodes[x as usize].parent = y;
    }

    fn rotate_right(&mut self, x: u32) {
        let y = self.nodes[x as usize].left;
        debug_assert!(y != NIL, "rotate_right on a node without a left child");
        let beta = self.nodes[y as usize].right;
        self.nodes[x as usize].left = beta;
        if beta != NIL {
            self.nodes[beta as usize].parent = x;
        }
        let parent = self.nodes[x as usize].parent;
        self.nodes[y as usize].parent = parent;
        if parent == NIL {
            self.root = y;
        } else if self.nodes[parent as usize].left == x {
            self.nodes[parent as usize].left = y;
        } else {
            self.nodes[parent as usize].right = y;
        }
        self.nodes[y as usize].right = x;
        self.nodes[x as usize].parent = y;
    }

    fn insert_fixup(&mut self, mut z: u32) {
        while self.is_red(self.nodes[z as usize].parent) {
            let parent = self.nodes[z as usize].parent;
            let grand = self.nodes[parent as usize].parent;
            if parent == self.nodes[grand as usize].left {
                let uncle = self.nodes[grand as usize].right;
                if self.is_red(uncle) {
                    self.nodes[parent as usize].red = false;
                    self.nodes[uncle as usize].red = false;
                    self.nodes[grand as usize].red = true;
                    z = grand;
                } else {
                    if z == self.nodes[parent as usize].right {
                        z = parent;
                        self.rotate_left(z);
                    }
                    let parent = self.nodes[z as usize].parent;
                    let grand = self.nodes[parent as usize].parent;
                    self.nodes[parent as usize].red = false;
                    self.nodes[grand as usize].red = true;
                    self.rotate_right(grand);
                }
            } else {
                let uncle = self.nodes[grand as usize].left;
                if self.is_red(uncle) {
                    self.nodes[parent as usize].red = false;
                    self.nodes[uncle as usize].red = false;
                    self.nodes[grand as usize].red = true;
                    z = grand;
                } else {
                    if z == self.nodes[parent as usize].left {
                        z = parent;
                        self.rotate_right(z);
                    }
                    let parent = self.nodes[z as usize].parent;
                    let grand = self.nodes[parent as usize].parent;
                    self.nodes[parent as usize].red = false;
                    self.nodes[grand as usize].red = true;
                    self.rotate_left(grand);
                }
            }
        }
        if self.root != NIL {
            self.nodes[self.root as usize].red = false;
        }
    }

    fn delete_fixup(&mut self, mut x: u32) {
        while x != self.root && !self.is_red(x) {
            let parent = self.parent_of(x);
            if x == self.left_of(parent) {
                let mut sibling = self.right_of(parent);
                if self.is_red(sibling) {
                    self.set_red(sibling, false);
                    self.set_red(parent, true);
                    self.rotate_left(parent);
                    sibling = self.right_of(parent);
                }
                if !self.is_red(self.left_of(sibling)) && !self.is_red(self.right_of(sibling)) {
                    self.set_red(sibling, true);
                    x = parent;
                } else {
                    if !self.is_red(self.right_of(sibling)) {
                        self.set_red(self.left_of(sibling), false);
                        self.set_red(sibling, true);
                        self.rotate_right(sibling);
                        sibling = self.right_of(parent);
                    }
                    self.set_red(sibling, self.is_red(parent));
                    self.set_red(parent, false);
                    self.set_red(self.right_of(sibling), false);
                    self.rotate_left(parent);
                    x = self.root;
                }
            } else {
                let mut sibling = self.left_of(parent);
                if self.is_red(sibling) {
                    self.set_red(sibling, false);
                    self.set_red(parent, true);
                    self.rotate_right(parent);
                    sibling = self.left_of(parent);
                }
                if !self.is_red(self.right_of(sibling)) && !self.is_red(self.left_of(sibling)) {
                    self.set_red(sibling, true);
                    x = parent;
                } else {
                    if !self.is_red(self.left_of(sibling)) {
                        self.set_red(self.right_of(sibling), false);
                        self.set_red(sibling, true);
                        self.rotate_left(sibling);
                        sibling = self.left_of(parent);
                    }
                    self.set_red(sibling, self.is_red(parent));
                    self.set_red(parent, false);
                    self.set_red(self.left_of(sibling), false);
                    self.rotate_right(parent);
                    x = self.root;
                }
            }
        }
        self.set_red(x, false);
    }
}

/// Iterator over node indices in key order.
pub struct Iter<'a, const N: usize> {
    tree: &'a RbTree<N>,
    cursor: u32,
}

impl<const N: usize> Iterator for Iter<'_, N> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let index = self.cursor;
        if index == NIL {
            return None;
        }
        self.cursor = self.tree.nodes[index as usize].next;
        Some(index)
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use alloc::vec::Vec;

    /// Every structural invariant the stock tree relies on: red-black shape, parent links,
    /// in-order traversal, and the key-order list.
    fn check<const N: usize>(tree: &RbTree<N>) {
        assert_eq!(tree.is_empty(), tree.iter().next().is_none());
        if tree.root != NIL {
            assert!(!tree.is_red(tree.root), "root must be black");
            assert_eq!(tree.nodes[tree.root as usize].parent, NIL);
        }

        let mut in_order = Vec::new();
        fn walk<const N: usize>(tree: &RbTree<N>, index: u32, out: &mut Vec<u32>, depth: usize) {
            assert!(depth < 64, "tree deeper than the capacity allows");
            if index == NIL {
                return;
            }
            let node = &tree.nodes[index as usize];
            if node.left != NIL {
                assert_eq!(tree.nodes[node.left as usize].parent, index);
                assert!(tree.nodes[node.left as usize].key < node.key);
                walk(tree, node.left, out, depth + 1);
            }
            out.push(index);
            if node.right != NIL {
                assert_eq!(tree.nodes[node.right as usize].parent, index);
                assert!(tree.nodes[node.right as usize].key > node.key);
                walk(tree, node.right, out, depth + 1);
            }
        }
        walk(tree, tree.root, &mut in_order, 0);

        let listed: Vec<u32> = tree.iter().collect();
        assert_eq!(
            in_order, listed,
            "in-order traversal and list order disagree"
        );
        assert_eq!(listed.len(), tree.len());
        for (i, index) in listed.iter().enumerate() {
            if i > 0 {
                assert_eq!(tree.nodes[*index as usize].prev, listed[i - 1]);
                assert!(tree.nodes[listed[i - 1] as usize].key < tree.nodes[*index as usize].key);
            } else {
                assert_eq!(tree.nodes[*index as usize].prev, NIL);
            }
            if i + 1 < listed.len() {
                assert_eq!(tree.nodes[*index as usize].next, listed[i + 1]);
            } else {
                assert_eq!(tree.nodes[*index as usize].next, NIL);
            }
        }
        assert_eq!(tree.first, listed.first().copied().unwrap_or(NIL));
        assert_eq!(tree.last, listed.last().copied().unwrap_or(NIL));

        fn black_height<const N: usize>(tree: &RbTree<N>, index: u32) -> u32 {
            if index == NIL {
                return 1;
            }
            let node = &tree.nodes[index as usize];
            if node.red {
                assert!(!tree.is_red(node.left), "red node with a red left child");
                assert!(!tree.is_red(node.right), "red node with a red right child");
            }
            let left = black_height(tree, node.left);
            let right = black_height(tree, node.right);
            assert_eq!(left, right, "black height differs");
            left + if node.red { 0 } else { 1 }
        }
        black_height(tree, tree.root);
    }

    #[test]
    fn insert_find_and_duplicate() {
        let mut tree = RbTree::<8>::new();
        let a = tree.insert(10).unwrap();
        let b = tree.insert(5).unwrap();
        let c = tree.insert(15).unwrap();
        check(&tree);
        assert_eq!(tree.len(), 3);
        assert_eq!(tree.key(a), 10);
        assert_eq!(tree.find(10), Some(a));
        assert_eq!(tree.find(5), Some(b));
        assert_eq!(tree.find(15), Some(c));
        assert_eq!(tree.find(7), None);
        assert_eq!(tree.insert(10), Err(InsertError::InUse));
        assert_eq!(tree.first(), Some(b));
        assert_eq!(tree.last(), Some(c));
        assert_eq!(tree.next(b), Some(a));
        assert_eq!(tree.prev(a), Some(b));
        assert_eq!(tree.prev(b), None);
    }

    #[test]
    fn capacity_is_reported_and_recovered() {
        let mut tree = RbTree::<2>::new();
        let a = tree.insert(1).unwrap();
        assert!(tree.insert(2).is_ok());
        assert_eq!(tree.insert(3), Err(InsertError::Full));
        assert_eq!(
            tree.insert(1),
            Err(InsertError::InUse),
            "a duplicate at capacity stays InUse, not Full"
        );
        tree.remove(a);
        assert_eq!(tree.len(), 1);
        assert!(tree.insert(3).is_ok(), "a released slot must be reusable");
        check(&tree);
    }

    #[test]
    fn remove_every_order_keeps_the_tree_whole() {
        // Every deletion order of four keys, including root and leaf removals, red-red
        // parents and the two-children case.
        for order in 0..24u32 {
            let mut tree = RbTree::<8>::new();
            let keys = [10u64, 20, 30, 40];
            let mut handles = Vec::new();
            for key in keys {
                handles.push(tree.insert(key).unwrap());
            }
            let mut picks = [0u32, 1, 2, 3];
            let mut n = order;
            for slot in 0..4 {
                let pick = (n % (4 - slot)) as usize;
                n /= 4 - slot;
                let chosen = picks[pick];
                for i in pick..3 - slot as usize {
                    picks[i] = picks[i + 1];
                }
                tree.remove(handles[chosen as usize]);
                check(&tree);
            }
            assert!(tree.is_empty());
        }
    }

    #[test]
    fn random_operations_match_a_sorted_model() {
        // Deterministic LCG: no dependency, reproducible failure sequence.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };

        const N: usize = 64;
        let mut tree = RbTree::<N>::new();
        let mut model: Vec<(u64, u32)> = Vec::new();

        for step in 0..4000 {
            let key = next() % 128;
            if next() % 3 == 0 {
                if let Some(position) = model.iter().position(|(k, _)| *k == key) {
                    let (_, handle) = model.remove(position);
                    tree.remove(handle);
                }
            } else {
                let handle = tree.insert(key);
                match handle {
                    Ok(handle) => {
                        assert!(model.iter().all(|(k, _)| *k != key));
                        let position = model
                            .iter()
                            .position(|(k, _)| *k > key)
                            .unwrap_or(model.len());
                        model.insert(position, (key, handle));
                    }
                    Err(InsertError::InUse) => {
                        assert!(model.iter().any(|(k, _)| *k == key))
                    }
                    Err(InsertError::Full) => {
                        // `Full` is only correct for a key the model does not hold: a duplicate
                        // must stay `InUse` at capacity, or this arm would accept a regression
                        // that checked capacity before checking for duplicates.
                        assert_eq!(model.len(), N);
                        assert!(!model.iter().any(|(k, _)| *k == key), "step {step}");
                    }
                }
            }

            if step % 97 == 0 {
                check(&tree);
                let model_keys: Vec<u64> = model.iter().map(|(k, _)| *k).collect();
                let tree_keys: Vec<u64> = tree.iter().map(|i| tree.key(i)).collect();
                assert_eq!(tree_keys, model_keys, "step {step}");
            }
        }
        check(&tree);
        let model_keys: Vec<u64> = model.iter().map(|(k, _)| *k).collect();
        let tree_keys: Vec<u64> = tree.iter().map(|i| tree.key(i)).collect();
        assert_eq!(tree_keys, model_keys);
    }

    #[test]
    fn a_reserved_slot_inserts_and_releases() {
        let mut tree = RbTree::<4>::new();
        let reserved = tree.reserve().expect("a fresh tree has a slot");
        assert!(tree.is_empty());
        tree.insert_with_slot(reserved, 7).unwrap();
        assert_eq!(tree.find(7), Some(reserved));
        check(&tree);

        // A duplicate is refused without consuming the reservation.
        let spare = tree.reserve().expect("one slot left");
        assert_eq!(tree.insert_with_slot(spare, 7), Err(InsertError::InUse));
        tree.release_slot(spare);
        assert_eq!(tree.len(), 1);
        check(&tree);

        // A released slot can be handed out again.
        let again = tree.reserve().expect("the released slot came back");
        tree.insert_with_slot(again, 9).unwrap();
        check(&tree);
        let keys: Vec<u64> = tree.iter().map(|i| tree.key(i)).collect();
        assert_eq!(keys, [7, 9]);
    }

    #[test]
    fn find_le_is_the_greatest_key_at_or_below() {
        let mut tree = RbTree::<8>::new();
        let mut handles = Vec::new();
        for key in [10u64, 20, 30] {
            handles.push(tree.insert(key).unwrap());
        }
        assert_eq!(tree.find_le(9), None);
        assert_eq!(tree.find_le(10), Some(handles[0]));
        assert_eq!(tree.find_le(19), Some(handles[0]));
        assert_eq!(tree.find_le(20), Some(handles[1]));
        assert_eq!(tree.find_le(29), Some(handles[1]));
        assert_eq!(tree.find_le(30), Some(handles[2]));
        assert_eq!(tree.find_le(u64::MAX), Some(handles[2]));
        tree.remove(handles[1]);
        assert_eq!(tree.find_le(25), Some(handles[0]));
        assert_eq!(tree.find_le(30), Some(handles[2]));
        check(&tree);
    }

    #[test]
    fn empty_tree_has_no_ends() {
        let tree = RbTree::<4>::new();
        assert!(tree.is_empty());
        assert_eq!(tree.first(), None);
        assert_eq!(tree.last(), None);
        assert_eq!(tree.find(0), None);
        assert_eq!(tree.iter().count(), 0);
    }
}
