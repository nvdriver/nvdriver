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
pub trait ForeignAlloc {
    fn alloc(bytes: NonZeroUsize, align: NonZeroUsize) -> Option<NonNull<u8>>;
    fn free(ptr: NonNull<u8>, bytes: NonZeroUsize, align: NonZeroUsize);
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
        A::free(self.ptr.cast(), self.bytes, self.align);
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

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{alloc, dealloc, Layout};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LIVE: AtomicUsize = AtomicUsize::new(0);
    static FREED: AtomicUsize = AtomicUsize::new(0);

    struct TestAlloc;

    impl ForeignAlloc for TestAlloc {
        fn alloc(bytes: NonZeroUsize, align: NonZeroUsize) -> Option<NonNull<u8>> {
            let layout = Layout::from_size_align(bytes.get(), align.get()).ok()?;
            // SAFETY: `layout` has non-zero size.
            let raw = unsafe { alloc(layout) };
            let ptr = NonNull::new(raw)?;
            LIVE.fetch_add(1, Ordering::SeqCst);
            Some(ptr)
        }

        fn free(ptr: NonNull<u8>, bytes: NonZeroUsize, align: NonZeroUsize) {
            FREED.fetch_add(1, Ordering::SeqCst);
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
        let before = FREED.load(Ordering::SeqCst);
        {
            let mut boxed = ForeignBox::<Pair, TestAlloc>::new(Pair { a: 7, b: [1; 8] }).unwrap();
            assert_eq!(boxed.a, 7);
            boxed.a = 9;
            assert_eq!(boxed.as_ref().a, 9);
        }
        assert_eq!(FREED.load(Ordering::SeqCst), before + 1);
        assert!(LIVE.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn into_foreign_then_from_foreign_frees_once() {
        let before = FREED.load(Ordering::SeqCst);
        let boxed = ForeignBox::<u32, TestAlloc>::new(0xfeed).unwrap();
        let foreign = boxed.into_foreign();
        assert!(!foreign.is_null());
        // SAFETY: `foreign` came from `into_foreign` and is reclaimed once here.
        let mut boxed = unsafe { ForeignBox::<u32, TestAlloc>::from_foreign(foreign) }.unwrap();
        assert_eq!(*boxed, 0xfeed);
        *boxed = 0xbeef;
        drop(boxed);
        assert_eq!(FREED.load(Ordering::SeqCst), before + 1);
    }

    #[test]
    fn borrow_does_not_take_ownership() {
        let before = FREED.load(Ordering::SeqCst);
        let boxed = ForeignBox::<u64, TestAlloc>::new(41).unwrap();
        let foreign = boxed.into_foreign();
        // SAFETY: live pointer, no other reference during these borrows.
        unsafe {
            assert_eq!(*ForeignBox::<u64, TestAlloc>::borrow(foreign).unwrap(), 41);
            *ForeignBox::<u64, TestAlloc>::borrow_mut(foreign).unwrap() = 42;
            assert_eq!(*ForeignBox::<u64, TestAlloc>::borrow(foreign).unwrap(), 42);
        }
        assert_eq!(FREED.load(Ordering::SeqCst), before);
        // SAFETY: reclaiming the live pointer once.
        drop(unsafe { ForeignBox::<u64, TestAlloc>::from_foreign(foreign) });
        assert_eq!(FREED.load(Ordering::SeqCst), before + 1);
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
}
