//! Owned immutable Linux OBJOS shared by the actual system and PF graph.
//! The system base retains storage until all GPU graph references drain.
use core::{
    ffi::c_void,
    mem,
    num::NonZeroU64,
    ptr::NonNull,
    sync::atomic::{AtomicU32, Ordering},
};
use nv_rs_core::mmu::system_os::State;
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
}
struct Stored {
    references: AtomicU32,
    logical: NonZeroU64,
    state: State,
}
/// Frees the storage of a system owner once only the owner's own reference
/// is left; the OBJOS and OBJPFM owners close the same way.
pub(crate) fn release<T>(
    slot: &mut Option<NonNull<T>>,
    references: fn(&T) -> &AtomicU32,
) -> Result<(), i32> {
    let Some(pointer) = *slot else {
        return Ok(());
    };
    if !unsafe { nv_rs_clock_store_process_context() } {
        return Err(-11);
    }
    if references(unsafe { pointer.as_ref() }).load(Ordering::Acquire) != 1 {
        return Err(-16);
    }
    let status = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
    if status != 0 {
        return Err(status);
    }
    *slot = None;
    Ok(())
}
pub struct SystemOs {
    pointer: Option<NonNull<Stored>>,
}
/// Immutable internal system-child reference. No module pin is added to a GPU
/// driver base (which would prevent module removal from invoking PCI teardown).
/// Enclosing owners keep the module context just as they do for CPU graph data.
pub struct OsReference {
    pointer: NonNull<Stored>,
}
// Shared data is immutable; only the reference count changes atomically.
// Reference Drop never frees storage or invokes a process-context OS service.
unsafe impl Send for OsReference {}
unsafe impl Sync for OsReference {}
impl SystemOs {
    pub fn construct(logical: NonZeroU64) -> Result<Self, i32> {
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        let pointer = NonNull::new(
            unsafe { nv_rs_clock_store_alloc(mem::size_of::<Stored>()) }.cast::<Stored>(),
        )
        .ok_or(-12)?;
        unsafe {
            pointer.as_ptr().write(Stored {
                references: AtomicU32::new(1),
                logical,
                state: State::construct_linux(),
            });
        }
        Ok(Self {
            pointer: Some(pointer),
        })
    }
    pub fn reference(&self) -> Result<OsReference, i32> {
        let pointer = self.pointer.ok_or(-19)?;
        unsafe {
            pointer
                .as_ref()
                .references
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    if n > 0 && n < u32::MAX {
                        Some(n + 1)
                    } else {
                        None
                    }
                })
        }
        .map_err(|_| -75)?;
        Ok(OsReference { pointer })
    }
    pub fn close(&mut self) -> Result<(), i32> {
        release(&mut self.pointer, |stored| &stored.references)
    }
}
impl OsReference {
    pub fn logical_base(&self) -> NonZeroU64 {
        unsafe { self.pointer.as_ref().logical }
    }
    pub fn is_sim_mods(&self) -> bool {
        unsafe { self.pointer.as_ref().state.is_sim_mods() }
    }
    pub(crate) fn state(&self) -> State {
        unsafe { self.pointer.as_ref().state }
    }
    pub fn properties(&self) -> [u8; 16] {
        unsafe { *self.pointer.as_ref().state.properties() }
    }
    pub fn try_clone(&self) -> Result<Self, i32> {
        unsafe {
            self.pointer
                .as_ref()
                .references
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    if n > 1 && n < u32::MAX {
                        Some(n + 1)
                    } else {
                        None
                    }
                })
        }
        .map_err(|_| -75)?;
        Ok(Self {
            pointer: self.pointer,
        })
    }
}
impl Drop for OsReference {
    fn drop(&mut self) {
        let old = unsafe {
            self.pointer
                .as_ref()
                .references
                .fetch_sub(1, Ordering::Release)
        };
        debug_assert!(old > 1);
    }
}
impl Drop for SystemOs {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gp100_signed_gr::tests::Restore;

    unsafe extern "C" {
        fn fixture_event_process(value: bool);
        fn fixture_fault_cpu_fail_alloc(fail: bool);
        fn fixture_fault_cpu_fail_free(count: u32);
        fn fixture_fault_cpu_live() -> u32;
    }

    fn reset_guard() -> impl Drop {
        Restore(|| {
            // SAFETY: Restores default single-threaded host fixture state even if an assertion panics.
            unsafe {
                fixture_event_process(true);
                fixture_fault_cpu_fail_alloc(false);
                fixture_fault_cpu_fail_free(0);
            }
        })
    }

    fn assert_fault_cpu_live(expected: u32) {
        // SAFETY: `fixture_fault_cpu_live` reads a plain single-threaded test counter.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, expected);
    }

    #[test]
    fn construct_rejects_non_process_context_and_oom() {
        let _restore = reset_guard();
        let logical = NonZeroU64::new(0x0010_0000).unwrap();

        // Non-process context -> -11 (EAGAIN), no allocation.
        // SAFETY: Configures the single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(SystemOs::construct(logical).err(), Some(-11));
        assert_fault_cpu_live(0);
        // SAFETY: Configures the single-threaded mock process-context flag.
        unsafe { fixture_event_process(true) };

        // Allocator OOM -> -12 (ENOMEM), no allocation.
        // SAFETY: Configures the single-threaded mock CPU allocator fixture.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        assert_eq!(SystemOs::construct(logical).err(), Some(-12));
        assert_fault_cpu_live(0);
    }

    #[test]
    fn reference_try_clone_and_close_enforce_refcount_context_and_retry_semantics() {
        let logical = NonZeroU64::new(0x0020_1000).unwrap();
        let mut os = SystemOs::construct(logical).expect("construct SystemOs");
        let _restore = reset_guard();
        assert_fault_cpu_live(1);

        let r1 = os.reference().expect("first OsReference");
        assert_eq!(r1.logical_base(), logical);
        let expected_state = State::construct_linux();
        assert_eq!(r1.is_sim_mods(), expected_state.is_sim_mods());
        assert_eq!(r1.properties(), *expected_state.properties());
        assert_eq!(r1.state().properties(), expected_state.properties());

        let r2 = r1.try_clone().expect("clone OsReference");
        assert_eq!(r2.logical_base(), logical);

        // Active references block close() with -16 (EBUSY).
        assert_eq!(os.close(), Err(-16));
        drop(r1);
        assert_eq!(os.close(), Err(-16));
        drop(r2);

        // Reverse drop order: drop the clone first and verify the original keeps refcount live.
        let r3 = os.reference().expect("second OsReference");
        let r4 = r3.try_clone().expect("clone second OsReference");
        assert_eq!(os.close(), Err(-16));
        drop(r4);
        assert_eq!(os.close(), Err(-16));
        drop(r3);

        // Non-process context blocks close() with -11 without freeing storage.
        // SAFETY: Configures the single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(os.close(), Err(-11));
        assert_fault_cpu_live(1);
        // SAFETY: Configures the single-threaded mock process-context flag.
        unsafe { fixture_event_process(true) };

        // Failed free retains storage, returns -11 (-EAGAIN), and permits a clean retry.
        // SAFETY: Configures the single-threaded mock CPU allocator fixture.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert_eq!(os.close(), Err(-11));
        assert_fault_cpu_live(1);
        assert_eq!(os.close(), Ok(()));
        assert_fault_cpu_live(0);

        // Idempotent close and post-close reference rejection (-19).
        assert_eq!(os.close(), Ok(()));
        assert_eq!(os.reference().err(), Some(-19));
    }
}
