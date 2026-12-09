//! One-`void*` ownership across the C shim.
//!
//! Rust allocates and owns a value; C stores only the opaque pointer. The
//! pointer can be borrowed while C holds it and reclaimed exactly once, which
//! turns "who frees this" from a comment into a type. Modeled after the kernel
//! crate's `ForeignOwnable`, without requiring `CONFIG_RUST`.

use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::{self, ManuallyDrop};
use core::num::NonZeroUsize;
use core::ptr::{self, NonNull};

/// Backing allocator for [`ForeignBox`]. Kernel builds use `kvzalloc`/`kvfree`;
/// host tests use the standard allocator.
///
/// # Safety
/// A successful `alloc(bytes, align)` must return a pointer to uniquely owned,
/// writable storage of at least `bytes` bytes, aligned to `align`, that stays
/// valid until the matching `free(ptr, bytes, align)` is called exactly once.
/// `free` must accept only pointers produced by `alloc` with the same size and
/// alignment; it must not return or reuse the storage before it is freed.
pub unsafe trait ForeignAlloc {
    fn alloc(bytes: NonZeroUsize, align: NonZeroUsize) -> Option<NonNull<u8>>;
    /// Frees one live allocation from `alloc` with its exact size and alignment.
    ///
    /// # Safety
    /// `ptr` must come from `alloc(bytes, align)` for this allocator, the
    /// allocation must still be live, and it must not be freed anywhere else.
    unsafe fn free(ptr: NonNull<u8>, bytes: NonZeroUsize, align: NonZeroUsize);
}

/// A uniquely owned `T` whose pointer may be handed to C as one `void*`.
pub struct ForeignBox<T, A: ForeignAlloc> {
    ptr: NonNull<T>,
    bytes: NonZeroUsize,
    align: NonZeroUsize,
    alloc: PhantomData<A>,
}

impl<T, A: ForeignAlloc> ForeignBox<T, A> {
    /// Allocates and moves `value` into the box. `None`: zero-sized `T` or OOM.
    pub fn new(value: T) -> Option<Self> {
        let bytes = NonZeroUsize::new(mem::size_of::<T>())?;
        let align = NonZeroUsize::new(mem::align_of::<T>())?;
        let raw = A::alloc(bytes, align)?;
        let ptr = raw.cast::<T>();
        // SAFETY: `A::alloc` returned `bytes` writable, `align`-aligned bytes for this type.
        unsafe { ptr::write(ptr.as_ptr(), value) };
        Some(Self {
            ptr,
            bytes,
            align,
            alloc: PhantomData,
        })
    }

    #[inline]
    pub fn as_ref(&self) -> &T {
        // SAFETY: the box owns one initialized `T` for its whole lifetime.
        unsafe { self.ptr.as_ref() }
    }

    #[inline]
    pub fn as_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` is the only access to the boxed value.
        unsafe { self.ptr.as_mut() }
    }

    /// Moves the value out and frees the box without dropping it again.
    pub fn into_inner(self) -> T {
        let this = ManuallyDrop::new(self);
        // SAFETY: the box owns one initialized `T`; it is moved out exactly once.
        let value = unsafe { ptr::read(this.ptr.as_ptr()) };
        // SAFETY: `this.ptr` came from `A::alloc` with this size/alignment and
        // is freed exactly once here.
        unsafe { A::free(this.ptr.cast(), this.bytes, this.align) };
        value
    }

    /// Gives ownership to the foreign side. The pointer must come back through
    /// [`Self::from_foreign`] exactly once.
    pub fn into_foreign(self) -> *mut c_void {
        let this = ManuallyDrop::new(self);
        this.ptr.as_ptr().cast()
    }

    /// Reclaims a pointer produced by [`Self::into_foreign`].
    ///
    /// # Safety
    /// `ptr` must be null or a pointer from [`Self::into_foreign`] for this exact
    /// `T` and `A`, not already reclaimed, and no reference into the value may
    /// be live.
    pub unsafe fn from_foreign(ptr: *mut c_void) -> Option<Self> {
        let ptr = NonNull::new(ptr.cast::<T>())?;
        Some(Self {
            ptr,
            bytes: NonZeroUsize::new(mem::size_of::<T>())?,
            align: NonZeroUsize::new(mem::align_of::<T>())?,
            alloc: PhantomData,
        })
    }

    /// Borrows a foreign pointer without taking ownership.
    ///
    /// # Safety
    /// `ptr` must point to a live value created by [`Self::into_foreign`] for
    /// this exact `T` and `A`, and the returned reference must not overlap a
    /// mutable one.
    pub unsafe fn borrow<'a>(ptr: *mut c_void) -> Option<&'a T> {
        // SAFETY: the caller guarantees the pointer is live and shared-borrowed.
        unsafe { ptr.cast::<T>().as_ref() }
    }

    /// Exclusively borrows a foreign pointer without taking ownership.
    ///
    /// # Safety
    /// `ptr` must point to a live value created by [`Self::into_foreign`] for
    /// this exact `T` and `A`, and the caller must guarantee that no other
    /// reference to the value is live for `'a`.
    pub unsafe fn borrow_mut<'a>(ptr: *mut c_void) -> Option<&'a mut T> {
        // SAFETY: the caller guarantees the pointer is live and uniquely borrowed.
        unsafe { ptr.cast::<T>().as_mut() }
    }
}

impl<T, A: ForeignAlloc> Drop for ForeignBox<T, A> {
    fn drop(&mut self) {
        // SAFETY: the box owns the one initialized value at `ptr`.
        unsafe { ptr::drop_in_place(self.ptr.as_ptr()) };
        // SAFETY: `self.ptr` came from `A::alloc` with this size/alignment and
        // is freed exactly once here.
        unsafe { A::free(self.ptr.cast(), self.bytes, self.align) };
    }
}

impl<T, A: ForeignAlloc> core::ops::Deref for ForeignBox<T, A> {
    type Target = T;

    fn deref(&self) -> &T {
        self.as_ref()
    }
}

impl<T, A: ForeignAlloc> core::ops::DerefMut for ForeignBox<T, A> {
    fn deref_mut(&mut self) -> &mut T {
        self.as_mut()
    }
}

/// One node in a [`ForeignList`]'s singly linked chain.
struct ListNode<T> {
    value: T,
    next: *mut c_void,
}

/// An allocation-free linked list of values owned across the C boundary.
///
/// C stores only the opaque head pointer returned by [`Self::into_ptr`]. Ownership is
/// reclaimed exactly once with [`Self::release_ptr_with`] (which hands every value to the
/// caller's release function) or by dropping the list.
pub struct ForeignList<T, A: ForeignAlloc> {
    head: *mut c_void,
    tail: *mut c_void,
    len: usize,
    _marker: PhantomData<(T, A)>,
}

impl<T, A: ForeignAlloc> ForeignList<T, A> {
    pub const fn new() -> Self {
        Self {
            head: ptr::null_mut(),
            tail: ptr::null_mut(),
            len: 0,
            _marker: PhantomData,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Appends `value`; `None` means the allocator had no room (nothing is changed).
    pub fn push(&mut self, value: T) -> Option<()> {
        let node = ForeignBox::<ListNode<T>, A>::new(ListNode {
            value,
            next: ptr::null_mut(),
        })?;
        let raw = node.into_foreign();
        if self.tail.is_null() {
            self.head = raw;
        } else {
            // SAFETY: `tail` is the last node this list owns, and `raw` is a fresh
            // node not reachable from anywhere else yet.
            unsafe { (*self.tail.cast::<ListNode<T>>()).next = raw };
        }
        self.tail = raw;
        self.len += 1;
        Some(())
    }

    /// Transfers the list to C. The returned pointer is the opaque head.
    pub fn into_ptr(mut self) -> *mut c_void {
        let head = self.head;
        self.head = ptr::null_mut();
        self.tail = ptr::null_mut();
        self.len = 0;
        head
    }

    /// Reclaims every node, passing its value to `release`; returns the value count.
    pub fn release_all_with(&mut self, release: impl FnMut(T)) -> usize {
        let head = self.head;
        self.head = ptr::null_mut();
        self.tail = ptr::null_mut();
        self.len = 0;
        // SAFETY: `head` is owned by this list and is not reclaimed anywhere else.
        unsafe { Self::release_ptr_with(head, release) }
    }

    /// Reclaims a head produced by [`Self::into_ptr`] exactly once.
    ///
    /// # Safety
    /// `current` must be null or a live head from [`Self::into_ptr`] for this exact
    /// `T`/`A`, not reclaimed anywhere else.
    pub unsafe fn release_ptr_with(mut current: *mut c_void, mut release: impl FnMut(T)) -> usize {
        let mut released = 0;
        while !current.is_null() {
            // SAFETY: the caller guarantees a live node for this exact type, reclaimed once.
            let Some(node) = (unsafe { ForeignBox::<ListNode<T>, A>::from_foreign(current) })
            else {
                break;
            };
            let ListNode { value, next } = node.into_inner();
            release(value);
            released += 1;
            current = next;
        }
        released
    }
}

impl<T, A: ForeignAlloc> Default for ForeignList<T, A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, A: ForeignAlloc> Drop for ForeignList<T, A> {
    fn drop(&mut self) {
        let _ = self.release_all_with(|_| {});
    }
}

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{alloc, dealloc, Layout};
    use std::cell::Cell;

    // Tests run in parallel, each on its own thread: per-thread counters keep one
    // test's frees from moving another test's baseline.
    std::thread_local! {
        static ALLOCS: Cell<usize> = const { Cell::new(0) };
        static FREES: Cell<usize> = const { Cell::new(0) };
    }

    fn allocs() -> usize {
        ALLOCS.with(Cell::get)
    }

    fn frees() -> usize {
        FREES.with(Cell::get)
    }

    struct TestAlloc;

    // SAFETY: `alloc` returns unique zeroed storage of the requested layout;
    // `free` deallocates exactly that pointer once.
    unsafe impl ForeignAlloc for TestAlloc {
        fn alloc(bytes: NonZeroUsize, align: NonZeroUsize) -> Option<NonNull<u8>> {
            let layout = Layout::from_size_align(bytes.get(), align.get()).ok()?;
            // SAFETY: `layout` has non-zero size.
            let raw = unsafe { alloc(layout) };
            let ptr = NonNull::new(raw)?;
            ALLOCS.with(|n| n.set(n.get() + 1));
            Some(ptr)
        }

        unsafe fn free(ptr: NonNull<u8>, bytes: NonZeroUsize, align: NonZeroUsize) {
            FREES.with(|n| n.set(n.get() + 1));
            let layout = Layout::from_size_align(bytes.get(), align.get()).unwrap();
            // SAFETY: `ptr` came from `alloc` with this layout and is freed once.
            unsafe { dealloc(ptr.as_ptr(), layout) };
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Pair {
        a: u64,
        b: [u8; 8],
    }

    #[test]
    fn new_drop_roundtrips_and_frees_once() {
        let before = frees();
        {
            let mut boxed = ForeignBox::<Pair, TestAlloc>::new(Pair { a: 7, b: [1; 8] }).unwrap();
            assert_eq!(boxed.a, 7);
            boxed.a = 9;
            assert_eq!(boxed.as_ref().a, 9);
        }
        assert_eq!(frees(), before + 1);
        assert!(allocs() >= 1);
    }

    #[test]
    fn into_foreign_then_from_foreign_frees_once() {
        let before = frees();
        let boxed = ForeignBox::<u32, TestAlloc>::new(0xfeed).unwrap();
        let foreign = boxed.into_foreign();
        assert!(!foreign.is_null());
        // SAFETY: `foreign` came from `into_foreign` and is reclaimed once here.
        let mut boxed = unsafe { ForeignBox::<u32, TestAlloc>::from_foreign(foreign) }.unwrap();
        assert_eq!(*boxed, 0xfeed);
        *boxed = 0xbeef;
        drop(boxed);
        assert_eq!(frees(), before + 1);
    }

    #[test]
    fn borrow_does_not_take_ownership() {
        let before = frees();
        let boxed = ForeignBox::<u64, TestAlloc>::new(41).unwrap();
        let foreign = boxed.into_foreign();
        // SAFETY: live pointer, no other reference during these borrows.
        unsafe {
            assert_eq!(*ForeignBox::<u64, TestAlloc>::borrow(foreign).unwrap(), 41);
            *ForeignBox::<u64, TestAlloc>::borrow_mut(foreign).unwrap() = 42;
            assert_eq!(*ForeignBox::<u64, TestAlloc>::borrow(foreign).unwrap(), 42);
        }
        assert_eq!(frees(), before);
        // SAFETY: reclaiming the live pointer once.
        drop(unsafe { ForeignBox::<u64, TestAlloc>::from_foreign(foreign) });
        assert_eq!(frees(), before + 1);
    }

    #[test]
    fn null_foreign_borrow_is_none() {
        // SAFETY: null is explicitly allowed by the borrow contract.
        unsafe {
            assert!(ForeignBox::<u8, TestAlloc>::borrow(ptr::null_mut()).is_none());
            assert!(ForeignBox::<u8, TestAlloc>::borrow_mut(ptr::null_mut()).is_none());
        }
    }

    #[test]
    fn null_and_zero_sized_are_rejected() {
        assert!(ForeignBox::<u8, TestAlloc>::new(0).is_some());
        assert!(ForeignBox::<(), TestAlloc>::new(()).is_none());
        // SAFETY: null is explicitly allowed by the contract.
        assert!(unsafe { ForeignBox::<u8, TestAlloc>::from_foreign(ptr::null_mut()) }.is_none());
    }
    std::thread_local! {
        static LIST_ALLOCS: Cell<usize> = const { Cell::new(0) };
        static LIST_FREES: Cell<usize> = const { Cell::new(0) };
    }

    struct ListAlloc;

    // SAFETY: `alloc` returns unique storage of the requested layout from the
    // standard allocator; `free` deallocates exactly that pointer once.
    unsafe impl ForeignAlloc for ListAlloc {
        fn alloc(bytes: NonZeroUsize, align: NonZeroUsize) -> Option<NonNull<u8>> {
            let layout = Layout::from_size_align(bytes.get(), align.get()).ok()?;
            // SAFETY: `layout` has non-zero size.
            let raw = unsafe { alloc(layout) };
            let ptr = NonNull::new(raw)?;
            LIST_ALLOCS.with(|n| n.set(n.get() + 1));
            Some(ptr)
        }

        unsafe fn free(ptr: NonNull<u8>, bytes: NonZeroUsize, align: NonZeroUsize) {
            LIST_FREES.with(|n| n.set(n.get() + 1));
            let layout = Layout::from_size_align(bytes.get(), align.get()).unwrap();
            // SAFETY: `ptr` came from `alloc_zeroed` with this layout and is freed once.
            unsafe { dealloc(ptr.as_ptr(), layout) };
        }
    }

    #[test]
    fn foreign_list_releases_values_and_reuses_nodes() {
        LIST_ALLOCS.with(|n| n.set(0));
        LIST_FREES.with(|n| n.set(0));

        let mut list = ForeignList::<u64, ListAlloc>::new();
        for value in 1..=3 {
            assert!(list.push(value).is_some());
        }
        assert_eq!(list.len(), 3);
        let head = list.into_ptr();

        let mut seen = std::vec::Vec::new();
        // SAFETY: `head` came from `into_ptr` and is reclaimed exactly once here.
        let released = unsafe {
            ForeignList::<u64, ListAlloc>::release_ptr_with(head, |value| seen.push(value))
        };
        assert_eq!(released, 3);
        assert_eq!(seen, std::vec![1, 2, 3]);
        assert_eq!(LIST_ALLOCS.with(Cell::get), 3);
        assert_eq!(LIST_FREES.with(Cell::get), 3);

        // A second list allocates fresh nodes and drops them through Drop, proving the
        // allocator is reusable and no node is retained after release.
        {
            let mut again = ForeignList::<u64, ListAlloc>::new();
            assert!(again.push(4).is_some());
            assert!(again.push(5).is_some());
        }
        assert_eq!(LIST_ALLOCS.with(Cell::get), 5);
        assert_eq!(LIST_FREES.with(Cell::get), 5);
    }
}
