//! Reusable `no_std` growable kernel slab (`KernelVec<T>`) backed by
//! `nv_rs_uvm_kvzalloc` / `nv_rs_uvm_kvfree`.
//!
//! Growth uses the kernel's owned-memory copy adapter. Insertion uses volatile
//! byte copies to avoid compiler-emitted runtime calls or SIMD instructions.
use core::alloc::Layout;
use core::ffi::c_void;
use core::mem::{self, MaybeUninit};
use core::{ptr, slice};

unsafe extern "C" {
    fn nv_rs_uvm_kvzalloc(size: usize) -> *mut c_void;
    fn nv_rs_uvm_kvfree(ptr: *mut c_void);
    fn nv_rs_copy_owned(destination: *mut c_void, source: *const c_void, bytes: usize);
}

const INITIAL_CAP: usize = 8;

/// Growable kernel-heap array with zero static BSS footprint.
pub struct KernelVec<T> {
    ptr: *mut T,
    len: usize,
    cap: usize,
}

impl<T> KernelVec<T> {
    pub const fn new() -> Self {
        Self {
            ptr: ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[T] {
        if self.is_empty() {
            &[]
        } else {
            // SAFETY: `self.ptr` points to `self.cap >= self.len` initialized elements
            // allocated via `nv_rs_uvm_kvzalloc`.
            unsafe { slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        if self.is_empty() {
            &mut []
        } else {
            // SAFETY: exclusive `&mut self`; `self.ptr` holds `self.len` initialized elements.
            unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    #[inline]
    pub fn iter(&self) -> slice::Iter<'_, T> {
        self.as_slice().iter()
    }

    #[inline]
    pub fn iter_mut(&mut self) -> slice::IterMut<'_, T> {
        self.as_mut_slice().iter_mut()
    }

    /// Ensures capacity for at least one additional element, doubling capacity on growth.
    /// Returns `false` if allocation fails or overflows.
    #[inline(never)]
    pub fn reserve_one(&mut self) -> bool {
        if self.len < self.cap {
            return true;
        }
        let elem_size = mem::size_of::<T>();
        if elem_size == 0 {
            return false;
        }
        let new_cap = if self.cap == 0 {
            INITIAL_CAP
        } else {
            match self.cap.checked_mul(2) {
                Some(c) => c,
                None => return false,
            }
        };
        let Ok(layout) = Layout::array::<T>(new_cap) else {
            return false;
        };
        // SAFETY: `nv_rs_uvm_kvzalloc` returns zeroed `kvzalloc` memory or NULL on OOM.
        let new_raw = unsafe { nv_rs_uvm_kvzalloc(layout.size()) }.cast::<T>();
        if new_raw.is_null() {
            return false;
        }
        if !new_raw.is_aligned() {
            // SAFETY: The raw allocation can be freed without interpreting it as a `T`.
            unsafe { nv_rs_uvm_kvfree(new_raw.cast()) };
            return false;
        }
        if !self.is_empty() {
            // SAFETY: The allocations are disjoint and both cover `self.len` elements.
            // The adapter copies their object representation, including padding.
            unsafe {
                nv_rs_copy_owned(new_raw.cast(), self.ptr.cast(), self.len * elem_size);
            }
        }
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `nv_rs_uvm_kvzalloc`.
            unsafe { nv_rs_uvm_kvfree(self.ptr.cast()) };
        }
        self.ptr = new_raw;
        self.cap = new_cap;
        true
    }

    /// Appends `value` to the end of the slab, growing if needed, and returns its index.
    #[inline(never)]
    pub fn push(&mut self, value: T) -> Option<usize> {
        if !self.reserve_one() {
            return None;
        }
        let idx = self.len;
        let elem_size = mem::size_of::<T>();
        let src = ptr::addr_of!(value).cast::<MaybeUninit<u8>>();
        // SAFETY: `idx < self.cap` and `self.ptr` is valid for `self.cap` elements.
        let dst = unsafe { self.ptr.add(idx) }.cast::<MaybeUninit<u8>>();
        for i in 0..elem_size {
            // SAFETY: copying `elem_size` bytes from live local `value` into disjoint slot.
            unsafe {
                ptr::write_volatile(dst.add(i), ptr::read_volatile(src.add(i)));
            }
        }
        mem::forget(value);
        self.len += 1;
        Some(idx)
    }

    /// Frees the backing kernel allocation and resets length/capacity to 0.
    /// Caller is responsible for releasing any resources owned by elements first.
    pub fn clear_and_free(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `nv_rs_uvm_kvzalloc`.
            unsafe { nv_rs_uvm_kvfree(self.ptr.cast()) };
        }
        self.ptr = ptr::null_mut();
        self.len = 0;
        self.cap = 0;
    }
}

impl KernelVec<usize> {
    /// Allocates a zero-initialized slab of `count` `usize` elements (for which the all-zero
    /// bit pattern is always valid). Returns `None` on zero length, overflow, or OOM.
    #[inline(never)]
    pub fn new_zeroed(count: usize) -> Option<Self> {
        if count == 0 {
            return None;
        }
        let bytes = count.checked_mul(mem::size_of::<usize>())?;
        // SAFETY: `nv_rs_uvm_kvzalloc` returns zeroed memory or NULL on OOM, and `0usize` is valid.
        let raw = unsafe { nv_rs_uvm_kvzalloc(bytes) };
        if raw.is_null() {
            return None;
        }
        Some(Self {
            ptr: raw.cast::<usize>(),
            len: count,
            cap: count,
        })
    }
}
