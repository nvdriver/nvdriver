//! Owner of a GPU's PMU seed (`nv_rs_core::gpu::gv100_pmu_stock::Seed`).
//!
//! The seed holds the BOARDOBJGRPs the original driver built for this exact
//! card; `tools/gv100_pmu_seed.py` captures it. It is requested through the
//! Linux firmware loader as `nvidia-rs/pmu-seed/<dddd>-<bb>-<dd>.<f>.bin`
//! before the register lock is taken, and looked up by the PMU level while
//! the owner is alive. A card without a seed keeps the boot rail and its cap.
use core::{
    ffi::c_void,
    ptr::NonNull,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};
use nv_rs_core::gpu::gv100_pmu_stock::Seed;

unsafe extern "C" {
    fn nv_rs_firmware_request(
        pci: *mut c_void,
        name: *const u8,
        data: *mut *const u8,
        size: *mut usize,
        handle: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_firmware_release(handle: *mut c_void);
    fn nv_rs_pci_bdf(
        pci: *mut c_void,
        domain: *mut u16,
        bus: *mut u8,
        device: *mut u8,
        function: *mut u8,
    ) -> bool;
    fn nv_rs_v100_pmu_seed() -> bool;
}

const SLOTS: usize = 32;
static OWNER: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
static DATA: [AtomicPtr<u8>; SLOTS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; SLOTS];
static SIZE: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];

const PREFIX: &[u8] = b"nvidia-rs/pmu-seed/";
const NAME_BYTES: usize = PREFIX.len() + 4 + 1 + 2 + 1 + 2 + 1 + 1 + 4 + 1;

fn hex(value: u32, digits: usize, out: &mut [u8]) {
    for (index, slot) in out.iter_mut().take(digits).enumerate() {
        let nibble = (value >> (4 * (digits - 1 - index))) & 0xf;
        *slot = b"0123456789abcdef"[nibble as usize];
    }
}

/// `nvidia-rs/pmu-seed/0000-b3-00.0.bin`, NUL terminated.
fn name(domain: u16, bus: u8, device: u8, function: u8) -> [u8; NAME_BYTES] {
    let mut out = [0u8; NAME_BYTES];
    for (slot, &byte) in out.iter_mut().zip(PREFIX) {
        *slot = core::hint::black_box(byte);
    }
    let mut at = PREFIX.len();
    hex(u32::from(domain), 4, &mut out[at..]);
    out[at + 4] = b'-';
    at += 5;
    hex(u32::from(bus), 2, &mut out[at..]);
    out[at + 2] = b'-';
    at += 3;
    hex(u32::from(device), 2, &mut out[at..]);
    out[at + 2] = b'.';
    at += 3;
    hex(u32::from(function), 1, &mut out[at..]);
    for (index, &byte) in b".bin".iter().enumerate() {
        out[at + 1 + index] = core::hint::black_box(byte);
    }
    out
}

/// A loaded and validated seed; dropping it withdraws it from `bytes`.
pub(crate) struct Loaded {
    slot: usize,
    handle: NonNull<c_void>,
}

impl Loaded {
    /// Request this PCI function's seed. `None` when the feature is off, no
    /// file is installed, or the file does not validate.
    /// # Safety
    /// `pci` is the live adapter token of the calling owner and the caller is
    /// in sleepable process context without spinlocks held.
    pub(crate) unsafe fn request(pci: *mut c_void) -> Option<Self> {
        unsafe {
            if pci.is_null() || !nv_rs_v100_pmu_seed() {
                return None;
            }
            let (mut domain, mut bus, mut device, mut function) = (0u16, 0u8, 0u8, 0u8);
            if !nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut device, &mut function) {
                return None;
            }
            let path = name(domain, bus, device, function);
            let mut data = core::ptr::null();
            let mut size = 0;
            let mut handle = core::ptr::null_mut();
            if nv_rs_firmware_request(pci, path.as_ptr(), &mut data, &mut size, &mut handle) != 0 {
                return None;
            }
            let handle = NonNull::new(handle)?;
            let valid = !data.is_null()
                && Seed::parse(core::slice::from_raw_parts(data, size)).is_ok();
            let slot = if valid {
                OWNER.iter().position(|owner| {
                    owner
                        .compare_exchange(0, pci as usize, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                })
            } else {
                None
            };
            let Some(slot) = slot else {
                nv_rs_firmware_release(handle.as_ptr());
                return None;
            };
            SIZE[slot].store(size, Ordering::Release);
            DATA[slot].store(data.cast_mut(), Ordering::Release);
            Some(Self { slot, handle })
        }
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        DATA[self.slot].store(core::ptr::null_mut(), Ordering::Release);
        SIZE[self.slot].store(0, Ordering::Release);
        OWNER[self.slot].store(0, Ordering::Release);
        unsafe { nv_rs_firmware_release(self.handle.as_ptr()) };
    }
}

/// The seed bytes of `pci`, if its owner holds one.
/// # Safety
/// The caller runs inside the lifetime of the `Loaded` that the same adapter
/// start created (the PMU level does: its owner outlives every level).
pub(crate) unsafe fn bytes<'a>(pci: *mut c_void) -> Option<&'a [u8]> {
    let slot = OWNER.iter().position(|owner| owner.load(Ordering::Acquire) == pci as usize)?;
    let data = DATA[slot].load(Ordering::Acquire);
    let size = SIZE[slot].load(Ordering::Acquire);
    if pci.is_null() || data.is_null() || size == 0 {
        return None;
    }
    Some(unsafe { core::slice::from_raw_parts(data, size) })
}
