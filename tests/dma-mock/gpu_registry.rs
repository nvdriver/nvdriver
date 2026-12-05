#![allow(dead_code)]
#[path = "../../src/nvidia/kernel/dma.rs"]
mod dma;
#[path = "../../src/nvidia/kernel/gp104_preflight.rs"]
mod gp104_preflight;
#[path = "../../src/nvidia/kernel/gpu.rs"]
mod gpu;
#[path = "../../src/nvidia/kernel/gpu_registry.rs"]
mod registry;
use registry as gpu_registry;

mod rmapi_node {
    pub unsafe fn gp104_private_rm_clean(_: u32) -> bool {
        super::ISSUERS.load(super::Ordering::Acquire) & 1 == 0
    }

    pub unsafe fn gp104_scratch_rm_clean(_: u32) -> Result<(), i32> {
        panic!("private fixture must not require a published RM row")
    }

    pub unsafe fn gp104_preflight_pci_id(_: u32) -> Result<u32, i32> {
        panic!("private fixture must not use a public PCI ID source")
    }
}

mod uvm_node {
    pub unsafe fn gp104_scratch_vm_clean(_: u32) -> bool {
        super::ISSUERS.load(super::Ordering::Acquire) & 2 == 0
    }
}

mod uvm_interface_ffi {
    pub fn retire_gp104_scratch(_: nv_rs_core::uvm::interface_dispatch::PmaOwner) {
        panic!("registry fixture has no published UVM descriptor")
    }

    pub unsafe fn gp104_scratch_pma_clean(_: u32) -> bool {
        super::ISSUERS.load(super::Ordering::Acquire) & 4 == 0
    }
}

mod adapter_start {
    pub fn effective_vram_limit_mb(_: *mut super::c_void) -> u32 {
        super::LIMIT_MB.load(super::Ordering::Acquire) as u32
    }

    pub fn report_pascal_register(_: &mut super::gpu::LockedGpuRegisters, _: u32, _: u32, _: u32) {}
}

use core::{ffi::c_void, mem::MaybeUninit, ptr};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
static TEST_LOCK: Mutex<()> = Mutex::new(());
unsafe extern "C" {
    fn fixture_pci_create() -> *mut c_void;
    fn fixture_pci_close(pci: *mut c_void) -> i32;
    fn fixture_module_pins() -> u32;
    fn fixture_pci_remove(pci: *mut c_void);
    fn fixture_dma_users(pci: *mut c_void) -> u32;
}
static ISSUERS: AtomicUsize = AtomicUsize::new(0);
static LIMIT_MB: AtomicUsize = AtomicUsize::new(0);
const WPR: u64 = nv_rs_core::gpu::acr_wpr_region::INDEXED_REGISTER as u64;
const POST: u64 = nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED as u64;
const CSTATUS: u64 = nv_rs_core::mmu::vram::LOCAL_MEMORY_RANGE as u64;

struct Registers {
    selector: u32,
    select_count: u32,
    fail_restore: bool,
}
static REGISTERS: Mutex<Registers> = Mutex::new(Registers {
    selector: 0,
    select_count: 0,
    fail_restore: false,
});

unsafe extern "C" {
    fn nv_rs_pci_is_removed(pci: *mut c_void) -> bool;
    fn mock_pci_read32(pci: *mut c_void, offset: u64, out: *mut u32) -> i32;
    fn mock_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, out: *mut u32) -> i32 {
    if pci.is_null() || out.is_null() {
        return -22;
    }
    if unsafe { nv_rs_pci_is_removed(pci) } {
        return -19;
    }
    let value = match offset {
        POST => nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT,
        CSTATUS => 0x208, // exact P104 post-DEVINIT measurement
        WPR => REGISTERS.lock().unwrap().selector,
        _ => return unsafe { mock_pci_read32(pci, offset, out) },
    };
    unsafe { out.write(value) };
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32 {
    if pci.is_null() {
        return -22;
    }
    if unsafe { nv_rs_pci_is_removed(pci) } {
        return -19;
    }
    if offset != WPR {
        return unsafe { mock_pci_write32(pci, offset, value) };
    }
    let mut regs = REGISTERS.lock().unwrap();
    regs.select_count += 1;
    if regs.fail_restore && value == 0 {
        return -5;
    }
    regs.selector = value;
    0
}

#[unsafe(no_mangle)]
extern "C" fn nv_rs_gp104_scratch_preflight_mb() -> u32 {
    16
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_gp104_scratch_confirmed_fb_mb() -> u32 {
    8192
}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_rmapi_node_lock() {}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_rmapi_node_unlock() {}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_uvm_preflight_lock() {}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_uvm_preflight_unlock() {}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_rm_api_lock() {}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_rm_api_unlock() {}
#[unsafe(no_mangle)]
extern "C" fn nv_rs_bringup_note(_: *mut c_void, _: u32, _: u32) {}

struct Cleanup {
    gpu: *mut MaybeUninit<gpu::KernelGpu>,
    pci: *mut c_void,
    destroyed: Arc<AtomicUsize>,
}
unsafe extern "C" fn destroy(raw: *mut c_void) {
    unsafe {
        let owner = Box::from_raw(raw.cast::<Cleanup>());
        assert_eq!(fixture_pci_close(owner.pci), 0);
        drop(Box::from_raw(owner.gpu));
        owner.destroyed.fetch_add(1, Ordering::SeqCst);
    }
}
unsafe extern "C" fn retry(_: *mut c_void) {
    panic!("unexpected cleanup retry");
}
unsafe extern "C" fn lock_operation(_: *mut c_void) -> i32 {
    0
}

unsafe extern "C" fn unlock_operation(_: *mut c_void) {}

struct Prepared {
    raw: *mut gpu::KernelGpu,
    pci: *mut c_void,
    key: registry::Key,
    released: bool,
    destroyed: Arc<AtomicUsize>,
}
impl Prepared {
    fn new() -> Self {
        Self::new_kind(false)
    }

    fn new_kind(private: bool) -> Self {
        if private {
            return Self::new_private(0x1b87, 0x1237, 0x1340_00a1, 0x1340_0000, 3);
        }
        Self::new_prepared(false, 0x1db5, 0, 0x1400_00a1, 0x1400_0000, 26)
    }

    fn new_private_gp100(bus: u32) -> Self {
        Self::new_private(0x15f8, 0x118f, 0x1300_00a1, 0x1300_0000, bus)
    }

    fn new_private(device: u16, subdevice: u16, boot0: u32, boot42: u32, bus: u32) -> Self {
        Self::new_prepared(true, device, subdevice, boot0, boot42, bus)
    }

    fn new_prepared(
        private: bool,
        device: u16,
        subdevice: u16,
        boot0: u32,
        boot42: u32,
        bus: u32,
    ) -> Self {
        unsafe {
            let pci = fixture_pci_create();
            assert!(!pci.is_null());
            let raw = Box::into_raw(Box::new(MaybeUninit::<gpu::KernelGpu>::uninit()));
            let destroyed = Arc::new(AtomicUsize::new(0));
            let cleanup = Box::into_raw(Box::new(Cleanup {
                gpu: raw,
                pci,
                destroyed: destroyed.clone(),
            }));
            let info = gpu::ProbeInfo {
                vendor: 0x10de,
                device,
                subvendor: 0x10de,
                subdevice,
                boot0,
                boot1: 0,
                boot42,
            };
            let prepare = if private {
                gpu::nv_rs_gpu_prepare_private_owned
            } else {
                gpu::nv_rs_gpu_prepare_owned
            };
            assert_eq!(
                prepare(
                    pci,
                    &info,
                    raw.cast(),
                    cleanup.cast(),
                    Some(destroy),
                    Some(retry),
                    private.then_some(lock_operation),
                    private.then_some(unlock_operation)
                ),
                0
            );
            assert_eq!(
                if private {
                    gpu::nv_rs_gpu_set_probe_identity(raw.cast(), 0, bus, 0, 0, 0)
                } else {
                    gpu::nv_rs_gpu_set_probe_identity(raw.cast(), 7, 26, 3, 5, 0)
                },
                0
            );
            Self {
                raw: raw.cast(),
                pci,
                key: registry::Key::invalid(),
                released: false,
                destroyed,
            }
        }
    }
    fn publish(&mut self) -> i32 {
        let code =
            unsafe { registry::nv_rs_gpu_registry_publish(self.raw, self.pci, &mut self.key) };
        if code != 0 {
            assert_eq!(self.key, registry::Key::invalid());
        }
        code
    }
    fn reserve_private(&mut self) -> i32 {
        unsafe { registry::nv_rs_gpu_registry_reserve_private(self.raw, self.pci, &mut self.key) }
    }
    fn remove(&mut self) {
        if !self.released {
            self.released = true;
            if self.key.generation() != 0 {
                assert_eq!(
                    unsafe { registry::nv_rs_gpu_registry_retire(self.raw, &self.key) },
                    0
                );
            }
            unsafe { gpu::nv_rs_gpu_release_driver(self.raw) };
        }
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        self.remove();
    }
}
#[test]
fn generation_lookup_retirement_and_retained_gpu_lifetime() {
    let _lock = TEST_LOCK.lock().unwrap();
    assert!(registry::keys().iter().all(Option::is_none));
    let mut p = Prepared::new();
    assert_eq!(p.publish(), 0);
    assert_eq!(unsafe { fixture_module_pins() }, 0); // registry never pins an idle base
    let old = p.key;
    let lease = unsafe { registry::acquire(old) }.unwrap();
    let cloned = lease.try_clone().unwrap();
    assert!(lease.same_owner(&cloned));
    drop(cloned);
    let other = Prepared::new();
    let other_lease = unsafe { gpu::GpuLease::acquire_pinned(other.raw) }.unwrap();
    assert_eq!(lease.pci_identity(), other_lease.pci_identity());
    assert!(!lease.same_owner(&other_lease));
    drop(other_lease);
    drop(other);
    let pci_identity = lease.pci_identity().unwrap();
    assert_eq!(pci_identity.gpu_id(), 0x0007_1a03);
    assert_eq!(pci_identity.domain_bus_device(), 0x0000_0007_0000_1a03);
    assert_eq!(pci_identity.function, 5);
    assert!(!pci_identity.is_virtfn);
    assert_eq!(lease.boot().unwrap().boot42, 0x14000000);
    assert!(!lease.hardware_ready());
    assert_eq!(registry::key_for(&lease), Ok(old));
    let mut duplicate = registry::Key::invalid();
    assert_eq!(
        unsafe { registry::nv_rs_gpu_registry_publish(p.raw, p.pci, &mut duplicate) },
        -17
    );
    assert_eq!(duplicate, registry::Key::invalid());
    let mut retained_key = old;
    assert_eq!(
        unsafe { registry::nv_rs_gpu_registry_publish(p.raw, p.pci, &mut retained_key) },
        -17
    );
    assert_eq!(retained_key, old); // failure cannot erase retirement credentials
    p.remove();
    assert_eq!(p.destroyed.load(Ordering::SeqCst), 0);
    assert!(unsafe { registry::acquire(old) }.is_err());
    assert_eq!(lease.identity(), Err(-19));
    assert_eq!(lease.pci_identity(), Err(-19));
    assert_eq!(registry::key_for(&lease), Err(-19));
    assert!(registry::keys().iter().all(Option::is_none));
    drop(lease);
    assert_eq!(p.destroyed.load(Ordering::SeqCst), 1);
    let mut next = Prepared::new();
    assert_eq!(next.publish(), 0);
    assert_eq!(next.key.index(), old.index());
    assert_ne!(next.key.generation(), old.generation());
    assert!(unsafe { registry::acquire(old) }.is_err());
    assert_eq!(
        unsafe { registry::nv_rs_gpu_registry_retire(next.raw, &old) },
        -19
    );
    drop(unsafe { registry::acquire(next.key) }.unwrap());
    next.remove();
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}
#[test]
fn probe_identity_is_write_once_and_rejects_truncated_fields() {
    let _lock = TEST_LOCK.lock().unwrap();
    let p = Prepared::new();
    unsafe {
        assert_eq!(
            gpu::nv_rs_gpu_set_probe_identity(p.raw, 0, 256, 0, 0, 0),
            -22
        );
        assert_eq!(
            gpu::nv_rs_gpu_set_probe_identity(p.raw, 0, 0, 32, 0, 0),
            -22
        );
        assert_eq!(gpu::nv_rs_gpu_set_probe_identity(p.raw, 0, 0, 0, 8, 0), -22);
        assert_eq!(gpu::nv_rs_gpu_set_probe_identity(p.raw, 0, 0, 0, 0, 2), -22);
        assert_eq!(gpu::nv_rs_gpu_set_probe_identity(p.raw, 0, 0, 0, 0, 0), -17);
        let lease = gpu::GpuLease::acquire_pinned(p.raw).unwrap();
        assert_eq!(gpu::nv_rs_gpu_set_probe_identity(p.raw, 0, 0, 0, 0, 0), -16);
        assert_eq!(lease.pci_identity().unwrap().gpu_id(), 0x0007_1a03);
    }
    // Original ID truncates only domain's high16 bits and ignores function.
    let identity = gpu::PciIdentity {
        domain: 0xabcd_1234,
        bus: 0xff,
        slot: 31,
        function: 7,
        is_virtfn: true,
    };
    assert_eq!(identity.gpu_id(), 0x1234_ff1f);
    assert_eq!(identity.domain_bus_device(), 0xabcd_1234_0000_ff1f);
}
#[test]
fn full_registry_rejects_without_consuming_driver_base() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut gpus = Vec::new();
    for _ in 0..registry::MAX_GPUS {
        let mut p = Prepared::new();
        assert_eq!(p.publish(), 0);
        gpus.push(p);
    }
    assert_eq!(
        registry::keys().iter().flatten().count(),
        registry::MAX_GPUS
    );
    assert_eq!(unsafe { fixture_module_pins() }, 0);
    let mut extra = Prepared::new();
    assert_eq!(extra.publish(), -28);
    assert_eq!(extra.destroyed.load(Ordering::SeqCst), 0);
    extra.remove();
    assert_eq!(extra.destroyed.load(Ordering::SeqCst), 1);
    drop(gpus);
    assert!(registry::keys().iter().all(Option::is_none));
}
#[test]
fn foreign_pci_and_invalid_output_are_rejected_without_publication() {
    let _lock = TEST_LOCK.lock().unwrap();
    let p = Prepared::new();
    let mut key = registry::Key::invalid();
    assert_eq!(
        unsafe {
            registry::nv_rs_gpu_registry_publish(p.raw, ptr::dangling_mut::<u8>().cast(), &mut key)
        },
        -18
    );
    let mut aligned = [0u64; 3];
    let unaligned = unsafe { aligned.as_mut_ptr().cast::<u8>().add(1).cast() };
    assert_eq!(
        unsafe { registry::nv_rs_gpu_registry_publish(p.raw, p.pci, unaligned) },
        -22
    );
    assert!(registry::keys().iter().all(Option::is_none));
    assert!(unsafe { registry::acquire(registry::Key::invalid()) }.is_err());
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}
#[test]
fn acquired_worker_lease_outlives_unpublication_and_base_release() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut p = Prepared::new();
    assert_eq!(p.publish(), 0);
    let key = p.key;
    std::thread::scope(|scope| {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = scope.spawn(move || {
            let lease = unsafe { registry::acquire(key) };
            if ready_tx
                .send(lease.as_ref().map(|_| ()).map_err(|&err| err))
                .is_err()
            {
                return;
            }
            if let Ok(lease) = lease
                && release_rx.recv().is_ok()
            {
                assert_eq!(lease.identity(), Err(-19));
            }
        });
        ready_rx
            .recv()
            .expect("worker exited before reporting acquisition")
            .unwrap();
        p.remove();
        assert_eq!(p.destroyed.load(Ordering::SeqCst), 0);
        assert!(unsafe { registry::acquire(key) }.is_err());
        release_tx
            .send(())
            .expect("worker exited before retirement");
        worker.join().unwrap();
    });
    assert_eq!(p.destroyed.load(Ordering::SeqCst), 1);
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}

#[test]
fn private_prepare_requires_the_exact_board_and_operation_lock() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut storage = MaybeUninit::<gpu::KernelGpu>::uninit();
    let mut info = gpu::ProbeInfo {
        vendor: 0x10de,
        device: 0x1b87,
        subvendor: 0x10de,
        subdevice: 0x1237,
        boot0: 0x1340_00a1,
        boot1: 0,
        boot42: 0x1340_0000,
    };
    unsafe {
        let pci = fixture_pci_create();
        let owner = ptr::dangling_mut::<u8>().cast();
        assert_eq!(
            gpu::nv_rs_gpu_prepare_private_owned(
                pci,
                &info,
                storage.as_mut_ptr(),
                owner,
                Some(destroy),
                Some(retry),
                None,
                None,
            ),
            -22,
        );
        info.subdevice ^= 1;
        assert_eq!(
            gpu::nv_rs_gpu_prepare_private_owned(
                pci,
                &info,
                storage.as_mut_ptr(),
                owner,
                Some(destroy),
                Some(retry),
                Some(lock_operation),
                Some(unlock_operation),
            ),
            -19,
        );
        assert_eq!(fixture_dma_users(pci), 0);
        assert_eq!(fixture_pci_close(pci), 0);
    }
}

#[test]
fn private_generation_is_invisible_and_requires_the_same_pci_lease() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut private = Prepared::new_kind(true);
    let mut public = Prepared::new();
    assert_eq!(unsafe { fixture_dma_users(private.pci) }, 0);
    assert_eq!(unsafe { fixture_dma_users(public.pci) }, 1);
    assert_eq!(private.publish(), -95);
    assert_eq!(public.reserve_private(), -95);
    assert_eq!(private.reserve_private(), 0);
    let key = private.key;
    assert_eq!(private.reserve_private(), -17);
    assert_eq!(private.key, key);
    assert_eq!(public.publish(), 0);
    assert_eq!(
        registry::keys().into_iter().flatten().collect::<Vec<_>>(),
        [public.key]
    );

    unsafe {
        let lease = registry::acquire_private(key, private.pci).unwrap();
        assert!(lease.is_private());
        let guard = lease.lock_register_io().unwrap();
        assert!(guard.matches_gpu(&lease));
        assert_eq!(guard.pci_token(), private.pci);
        drop(guard);
        assert_eq!(registry::key_for(&lease), Err(-19));
        assert!(
            registry::live_gp104_reservation(nv_rs_core::uvm::interface_dispatch::PmaOwner {
                slot: key.index(),
                generation: key.generation(),
            })
            .is_none()
        );
        assert_eq!(registry::acquire(key).err(), Some(-19));
        assert_eq!(
            registry::acquire_private(public.key, public.pci).err(),
            Some(-19)
        );
        assert_eq!(registry::acquire_private(key, public.pci).err(), Some(-18));
        assert_eq!(
            registry::nv_rs_gpu_registry_check_private(private.pci, &key),
            0
        );
        #[cfg(not(nv_rs_edu_guest))]
        assert_eq!(lease.gp104_scratch_preflight().load(Ordering::Acquire), 0);
        fixture_pci_remove(private.pci);
        assert_eq!(
            registry::nv_rs_gpu_registry_check_private(private.pci, &key),
            -19
        );
        private.remove();
        assert_eq!(private.destroyed.load(Ordering::SeqCst), 0);
        assert_eq!(lease.identity(), Err(-19));
        drop(lease);
    }
    assert_eq!(private.destroyed.load(Ordering::SeqCst), 1);

    let mut replacement = Prepared::new_kind(true);
    assert_eq!(replacement.reserve_private(), 0);
    assert_eq!(replacement.key.index(), key.index());
    assert_ne!(replacement.key.generation(), key.generation());
    assert_eq!(
        unsafe { registry::acquire_private(key, replacement.pci) }.err(),
        Some(-19)
    );
    assert_eq!(
        unsafe { registry::nv_rs_gpu_registry_retire(replacement.raw, &key) },
        -19
    );
    replacement.remove();
    public.remove();
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}

#[test]
fn private_pascal_bdf_gate_is_exact_per_chip() {
    let _lock = TEST_LOCK.lock().unwrap();

    let mut gp100 = Prepared::new_private_gp100(1);
    assert_eq!(gp100.reserve_private(), 0);
    gp100.remove();

    let mut gp100_wrong_slot = Prepared::new_private_gp100(3);
    assert_eq!(gp100_wrong_slot.reserve_private(), -19);
    gp100_wrong_slot.remove();

    let mut gp104 = Prepared::new_kind(true);
    assert_eq!(gp104.reserve_private(), 0);
    gp104.remove();

    let mut gp104_wrong_slot = Prepared::new_private(0x1b87, 0x1237, 0x1340_00a1, 0x1340_0000, 1);
    assert_eq!(gp104_wrong_slot.reserve_private(), -19);
    gp104_wrong_slot.remove();

    assert_eq!(unsafe { fixture_module_pins() }, 0);
}

#[test]
fn private_terminal_retirement_reconciles_stale_generation_without_touching_replacement() {
    let _lock = TEST_LOCK.lock().unwrap();

    let mut private = Prepared::new_private_gp100(1);
    assert_eq!(private.reserve_private(), 0);
    let stale = private
        .key
        .with_generation_for_test(private.key.generation().checked_add(7).unwrap());
    assert_eq!(
        unsafe {
            registry::nv_rs_gpu_registry_retire_private_terminal(private.raw, private.pci, &stale)
        },
        1
    );
    private.key = registry::Key::invalid();
    private.remove();
    assert_eq!(private.destroyed.load(Ordering::SeqCst), 1);

    let mut retired = Prepared::new_private_gp100(1);
    assert_eq!(retired.reserve_private(), 0);
    let retired_key = retired.key;
    let retained = unsafe { registry::acquire_private(retired_key, retired.pci) }.unwrap();
    assert_eq!(
        unsafe { registry::nv_rs_gpu_registry_retire(retired.raw, &retired_key) },
        0
    );
    retired.key = registry::Key::invalid();
    retired.remove();
    assert_eq!(retired.destroyed.load(Ordering::SeqCst), 0);

    let mut replacement = Prepared::new_private_gp100(1);
    assert_eq!(replacement.reserve_private(), 0);
    assert_eq!(replacement.key.index(), retired_key.index());
    assert_ne!(replacement.key.generation(), retired_key.generation());
    assert_eq!(
        unsafe {
            registry::nv_rs_gpu_registry_retire_private_terminal(
                retired.raw,
                retired.pci,
                &retired_key,
            )
        },
        2
    );
    assert!(unsafe { registry::acquire_private(replacement.key, replacement.pci) }.is_ok());
    replacement.remove();
    drop(retained);
    assert_eq!(retired.destroyed.load(Ordering::SeqCst), 1);
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}

#[test]
fn private_retirement_rejects_new_leases_and_drains_an_in_flight_lease() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut private = Prepared::new_kind(true);
    assert_eq!(private.reserve_private(), 0);
    let key = private.key;
    let pci = private.pci as usize;
    std::thread::scope(|scope| {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (retired_tx, retired_rx) = mpsc::channel();
        let worker = scope.spawn(move || {
            let pci = pci as *mut c_void;
            let lease = unsafe { registry::acquire_private(key, pci) };
            if ready_tx
                .send(lease.as_ref().map(|_| ()).map_err(|&err| err))
                .is_err()
            {
                return;
            }
            if let Ok(lease) = lease
                && retired_rx.recv().is_ok()
            {
                assert_eq!(lease.identity(), Err(-19));
                assert_eq!(
                    unsafe { registry::acquire_private(key, pci) }.err(),
                    Some(-19)
                );
            }
        });
        ready_rx
            .recv()
            .expect("worker exited before reporting acquisition")
            .unwrap();
        private.remove();
        assert_eq!(private.destroyed.load(Ordering::SeqCst), 0);
        assert_eq!(unsafe { fixture_module_pins() }, 1);
        retired_tx
            .send(())
            .expect("worker exited before retirement");
        worker.join().unwrap();
    });
    assert_eq!(private.destroyed.load(Ordering::SeqCst), 1);
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}

#[test]
fn gp104_register_overrides_reject_a_removed_pci_lease() {
    let _lock = TEST_LOCK.lock().unwrap();
    let p = Prepared::new_kind(true);
    unsafe {
        let mut sample = 0;
        assert_eq!(nv_rs_pci_read32(p.pci, CSTATUS, &mut sample), 0);
        assert_eq!(sample, 0x208);
        fixture_pci_remove(p.pci);
        for offset in [POST, CSTATUS, WPR] {
            sample = u32::MAX;
            assert_eq!(nv_rs_pci_read32(p.pci, offset, &mut sample), -19);
            assert_eq!(sample, u32::MAX);
        }
        let (selector, count) = {
            let regs = REGISTERS.lock().unwrap();
            (regs.selector, regs.select_count)
        };
        assert_eq!(nv_rs_pci_write32(p.pci, WPR, selector ^ 1), -19);
        let regs = REGISTERS.lock().unwrap();
        assert_eq!((regs.selector, regs.select_count), (selector, count));
    }
}

#[test]
fn private_reserve_proves_empty_issuers_and_requires_the_real_cap() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut p = Prepared::new_kind(true);
    assert_eq!(p.reserve_private(), 0);
    assert!(registry::nv_rs_gpu_registry_private_p104(0x300));
    assert!(!registry::nv_rs_gpu_registry_private_p104(0x400));
    *REGISTERS.lock().unwrap() = Registers {
        selector: 0,
        select_count: 0,
        fail_restore: false,
    };
    let reserve = || unsafe { gp104_preflight::nv_rs_gp104_reserve_private(p.pci, &p.key, 0x208) };
    for issuer in [1, 2, 4] {
        ISSUERS.store(issuer, Ordering::Release);
        assert_eq!(reserve(), -16);
    }
    assert_eq!(REGISTERS.lock().unwrap().select_count, 0);
    ISSUERS.store(0, Ordering::Release);
    assert_eq!(
        unsafe { gp104_preflight::nv_rs_gp104_reserve_private(p.pci, &p.key, 0x209) },
        -5,
    );
    assert_eq!(REGISTERS.lock().unwrap().select_count, 0);
    // 8 GiB with the legacy top guard and 16 MiB scratch.
    LIMIT_MB.store(8129, Ordering::Release);
    assert_eq!(reserve(), -22);
    let lease = unsafe { registry::acquire_private(p.key, p.pci) }.unwrap();
    assert_eq!(lease.gp104_scratch_preflight().load(Ordering::Acquire), 0);
    assert_eq!(REGISTERS.lock().unwrap().selector, 0);
    LIMIT_MB.store(8128, Ordering::Release);
    assert_eq!(reserve(), 0);
    let span =
        gp104_preflight::registered_range(lease.gp104_scratch_preflight().load(Ordering::Acquire))
            .unwrap();
    assert_eq!((span.start >> 20, span.end >> 20), (8128, 8144));
    let binding = registry::private_gp104_reservation(p.key, &lease).unwrap();
    assert_eq!(binding.range, span);
    assert_eq!(binding.owner.generation, p.key.generation());
    assert_eq!(binding.owner.slot, p.key.index());
    assert_eq!(reserve(), -16);
    assert!(registry::keys().iter().all(Option::is_none));
    assert!(
        registry::live_gp104_reservation(nv_rs_core::uvm::interface_dispatch::PmaOwner {
            slot: p.key.index(),
            generation: p.key.generation(),
        })
        .is_none()
    );
    drop(lease);
    p.remove();
    assert!(!registry::nv_rs_gpu_registry_private_p104(0x300));
}

#[test]
fn private_reserve_quarantines_an_unconfirmed_selector_restore() {
    let _lock = TEST_LOCK.lock().unwrap();
    ISSUERS.store(0, Ordering::Release);
    LIMIT_MB.store(8128, Ordering::Release);
    *REGISTERS.lock().unwrap() = Registers {
        selector: 0,
        select_count: 0,
        fail_restore: true,
    };
    let mut p = Prepared::new_kind(true);
    assert_eq!(p.reserve_private(), 0);
    let reserve = || unsafe { gp104_preflight::nv_rs_gp104_reserve_private(p.pci, &p.key, 0x208) };
    assert_eq!(reserve(), -5);
    let lease = unsafe { registry::acquire_private(p.key, p.pci) }.unwrap();
    assert_eq!(
        lease.gp104_scratch_preflight().load(Ordering::Acquire),
        u64::MAX
    );
    let writes = REGISTERS.lock().unwrap().select_count;
    assert_eq!(reserve(), -5);
    assert_eq!(REGISTERS.lock().unwrap().select_count, writes);
    drop(lease);
    p.remove();
}

#[test]
fn retired_private_generation_cannot_commit_reservation_metadata() {
    let _lock = TEST_LOCK.lock().unwrap();
    let mut p = Prepared::new_kind(true);
    assert_eq!(p.reserve_private(), 0);
    let key = p.key;
    let lease = unsafe { registry::acquire_private(key, p.pci) }.unwrap();
    p.remove();
    let mut next = Prepared::new_kind(true);
    assert_eq!(next.reserve_private(), 0);
    assert_eq!(next.key.index(), key.index());
    assert_eq!(registry::private_gp104_reservation(key, &lease), Err(-19));
    assert_eq!(
        registry::commit_private(key, &lease, || panic!("stale commit")),
        Err(-19)
    );
    drop(lease);
}
