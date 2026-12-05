//! Driver-owned prepared-GPU lookup, not CUDA inventory or hardware readiness.
//! The driver base keeps storage alive while registered. Retirement removes
//! before that base may be released; lookups acquire a real GPU/module lease
//! while still holding the IRQ-saving registry lock.
use crate::gpu::{self, GpuLease, KernelGpu};
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    ptr,
    sync::atomic::{compiler_fence, Ordering},
};

// Matching580 nvlimits.h NV_MAX_DEVICES and nv-gpu-info.h NV_MAX_GPUS.
pub const MAX_GPUS: usize = 32;
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    index: u32,
    reserved: u32,
    generation: u64,
}
impl Key {
    pub const fn invalid() -> Self {
        Self {
            index: u32::MAX,
            reserved: 0,
            generation: 0,
        }
    }
    pub fn index(self) -> u32 {
        self.index
    }
    pub fn generation(self) -> u64 {
        self.generation
    }
    fn valid(self) -> bool {
        self.index < MAX_GPUS as u32 && self.reserved == 0 && self.generation != 0
    }

    #[cfg(test)]
    pub fn with_generation_for_test(self, generation: u64) -> Self {
        Self { generation, ..self }
    }
}
/// Chip family recorded on reservation, so a private reservation can be matched against the
/// device it actually belongs to. A private P100 must not fence an ordinary P104.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReservedChip {
    Other,
    Gp100,
    Gp104,
}

#[derive(Clone, Copy)]
struct Slot {
    gpu: *mut KernelGpu,
    pci: *mut c_void,
    generation: u64,
    published: bool,
    chip: ReservedChip,
}
impl Slot {
    const EMPTY: Self = Self {
        gpu: ptr::null_mut(),
        pci: ptr::null_mut(),
        generation: 0,
        published: false,
        chip: ReservedChip::Other,
    };
}
struct State {
    slots: [Slot; MAX_GPUS],
    next_generation: u64,
}
struct Global(UnsafeCell<State>);
// All metadata accesses use the same actual C IRQ-saving spinlock. Pointers
// never escape unleased; the published driver base pins their allocations.
unsafe impl Sync for Global {}
static REGISTRY: Global = Global(UnsafeCell::new(State {
    slots: [Slot::EMPTY; MAX_GPUS],
    next_generation: 1,
}));
unsafe extern "C" {
    fn nv_rs_gpu_registry_lock() -> usize;
    fn nv_rs_gpu_registry_unlock(flags: usize);
    fn nv_rs_pci_is_removed(pci: *mut c_void) -> bool;
}
struct Locked {
    flags: usize,
}
impl Locked {
    fn acquire() -> Self {
        let flags = unsafe { nv_rs_gpu_registry_lock() };
        compiler_fence(Ordering::Acquire);
        Self { flags }
    }
    fn state(&mut self) -> &mut State {
        unsafe { &mut *REGISTRY.0.get() }
    }
}
impl Drop for Locked {
    fn drop(&mut self) {
        compiler_fence(Ordering::Release);
        unsafe { nv_rs_gpu_registry_unlock(self.flags) }
    }
}
/// Snapshot of prepared instance keys, including not-yet-initialized GPUs.
/// Every use must acquire/revalidate its key; this is not an ABI GPU_ID list.
pub fn keys() -> [Option<Key>; MAX_GPUS] {
    let mut lock = Locked::acquire();
    let mut out = [None; MAX_GPUS];
    for (index, slot) in lock.state().slots.iter().enumerate() {
        if slot.published {
            out[index] = Some(Key {
                index: index as u32,
                reserved: 0,
                generation: slot.generation,
            });
        }
    }
    out
}
pub fn key_for(lease: &GpuLease) -> Result<Key, i32> {
    let mut lock = Locked::acquire();
    lease.identity()?;
    lock.state()
        .slots
        .iter()
        .enumerate()
        .find(|(_, s)| s.published && lease.matches_storage(s.gpu))
        .map(|(index, s)| Key {
            index: index as u32,
            reserved: 0,
            generation: s.generation,
        })
        .ok_or(-19)
}
/// Resolve only the retained owner metadata; no GPU or PCI access.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn live_gp104_reservation(
    owner: nv_rs_core::uvm::interface_dispatch::PmaOwner,
) -> Option<nv_rs_core::uvm::interface_dispatch::PmaScratchReservation> {
    let mut lock = Locked::acquire();
    let slot = lock.state().slots.get(owner.slot as usize)?;
    if !slot.published || slot.generation != owner.generation {
        return None;
    }
    let range = unsafe { slot.gpu.as_ref()? }.live_gp104_reservation()?;
    Some(nv_rs_core::uvm::interface_dispatch::PmaScratchReservation { owner, range })
}

/// # Safety
/// Caller executes in an active module context and obeys GpuLease's final-Drop
/// context contract. In IRQ context a separately retained registration owner
/// must outlive this lease, or the lease must transfer to joined deferred work;
/// a final IRQ-context DMA cleanup is not supported. No hardware-ready guarantee
/// or GPU operation lock is granted. Never hold this registry lock across IO.
pub unsafe fn acquire(key: Key) -> Result<GpuLease, i32> {
    unsafe {
        if !key.valid() {
            return Err(-22);
        }
        let mut lock = Locked::acquire();
        let slot = &lock.state().slots[key.index as usize];
        if !slot.published || slot.generation != key.generation {
            return Err(-19);
        }
        GpuLease::acquire_pinned(slot.gpu)
    }
}
/// The exact private P104 is an issuance fence, even before scratch
/// planning. Public registration must not manufacture a competing inventory.
#[cfg(not(nv_rs_edu_guest))]
#[unsafe(no_mangle)]
pub(crate) extern "C" fn nv_rs_gpu_registry_private_p104(gpu_id: u32) -> bool {
    // GPU_ID encoding of 0000:03:00.0, whose full BDF is checked on reserve.
    if gpu_id != 0x300 {
        return false;
    }
    let mut lock = Locked::acquire();
    // Match the reservation's own chip, not merely the presence of any private slot: a
    // private P100 leaves this fence clear, and a private P104 raises it even before its
    // scratch preflight has run.
    lock.state()
        .slots
        .iter()
        .any(|slot| !slot.published && !slot.gpu.is_null() && slot.chip == ReservedChip::Gp104)
}

fn private_slot(lock: &mut Locked, key: Key, pci: *mut c_void) -> Result<&Slot, i32> {
    if !key.valid() || pci.is_null() {
        return Err(-22);
    }
    let slot = &lock.state().slots[key.index as usize];
    if slot.gpu.is_null() || slot.published || slot.generation != key.generation {
        return Err(-19);
    }
    if slot.pci != pci {
        return Err(-18);
    }
    // A matching slot pins the trusted PCI object; this is a read of removal state.
    if unsafe { nv_rs_pci_is_removed(pci) } {
        return Err(-19);
    }
    Ok(slot)
}

/// # Safety
/// Same context requirements as acquire. The caller holds the originating
/// PCI lease. This capability grants a private CPU owner, with no DMA context.
pub(crate) unsafe fn acquire_private(key: Key, pci: *mut c_void) -> Result<GpuLease, i32> {
    let mut lock = Locked::acquire();
    let slot = private_slot(&mut lock, key, pci)?;
    unsafe { GpuLease::acquire_pinned(slot.gpu) }
}

/// Resolve the same reservation the guarded PMA publisher will later need,
/// while keeping it inaccessible to public UVM lookup.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn private_gp104_reservation(
    key: Key,
    lease: &GpuLease,
) -> Result<nv_rs_core::uvm::interface_dispatch::PmaScratchReservation, i32> {
    use nv_rs_core::uvm::interface_dispatch::{PmaOwner, PmaScratchReservation};
    let mut lock = Locked::acquire();
    let slot = private_slot(&mut lock, key, lease.pci_token())?;
    if !lease.matches_storage(slot.gpu) {
        return Err(-19);
    }
    lease.identity()?;
    let range = crate::gp104_preflight::registered_range(
        lease.gp104_scratch_preflight().load(Ordering::Acquire),
    )
    .ok_or(-95)?;
    Ok(PmaScratchReservation {
        owner: PmaOwner {
            slot: key.index(),
            generation: key.generation(),
        },
        range,
    })
}

/// Commit metadata while serialized against private generation retirement.
/// commit must only store metadata and must not acquire locks or perform I/O.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn commit_private(key: Key, lease: &GpuLease, commit: impl FnOnce()) -> Result<(), i32> {
    let mut lock = Locked::acquire();
    let slot = private_slot(&mut lock, key, lease.pci_token())?;
    if !lease.matches_storage(slot.gpu) {
        return Err(-19);
    }
    lease.identity()?;
    commit();
    Ok(())
}

/// # Safety
/// key is readable kernel storage, with a retained PCI lease as in acquire_private.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_check_private(
    pci: *mut c_void,
    key: *const Key,
) -> i32 {
    if key.is_null() || !key.is_aligned() {
        return -22;
    }
    match unsafe { acquire_private(ptr::read(key), pci) } {
        Ok(_) => 0,
        Err(error) => error,
    }
}

/// # Safety
/// Exclusive probe owns the managed GPU's driver base and its same PCI lease.
/// Keep the base until retirement has returned. Pointers are trusted kernel
/// storage, not user input. out is independent writable Key storage, disjoint
/// from GPU/PCI/registry memory. Publishing is lifetime registration only.
/// Failure preserves out, including an existing retirement credential.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_publish(
    gpu: *mut KernelGpu,
    pci: *mut c_void,
    out: *mut Key,
) -> i32 {
    unsafe { register(gpu, pci, out, true) }
}

/// # Safety
/// Same ownership/storage contract as publish. The private key is never
/// returned by ordinary lookup and belongs only to the same PCI owner.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_reserve_private(
    gpu: *mut KernelGpu,
    pci: *mut c_void,
    out: *mut Key,
) -> i32 {
    unsafe { register(gpu, pci, out, false) }
}

unsafe fn register(gpu: *mut KernelGpu, pci: *mut c_void, out: *mut Key, published: bool) -> i32 {
    unsafe {
        if gpu.is_null()
            || pci.is_null()
            || out.is_null()
            || !(out as usize).is_multiple_of(core::mem::align_of::<Key>())
        {
            return -22;
        }
        let lease = match GpuLease::acquire_pinned(gpu) {
            Ok(l) => l,
            Err(e) => return e,
        };
        if !lease.matches_pci(pci) {
            return -18;
        }
        if lease.is_private() == published {
            return -95;
        }
        if !published {
            let Ok(id) = lease.pci_identity() else {
                return -19;
            };
            let expected = match lease.boot() {
                Ok(boot) if boot.boot0 == 0x1300_00a1 => (0, 1, 0, 0, false),
                Ok(boot) if boot.boot0 == 0x1340_00a1 => (0, 3, 0, 0, false),
                _ => return -19,
            };
            if (id.domain, id.bus, id.slot, id.function, id.is_virtfn) != expected {
                return -19;
            }
        }
        let mut lock = Locked::acquire();
        if !published && nv_rs_pci_is_removed(pci) {
            return -19;
        }
        if let Err(e) = lease.identity() {
            return e;
        }
        let state = lock.state();
        if state
            .slots
            .iter()
            .any(|s| s.gpu == gpu || (!s.gpu.is_null() && s.pci == pci))
        {
            return -17;
        }
        let Some(index) = state.slots.iter().position(|s| s.gpu.is_null()) else {
            return -28;
        };
        let generation = state.next_generation;
        let Some(next) = generation.checked_add(1) else {
            return -75;
        };
        state.next_generation = next;
        // Record the chip from the same boot registers that gated the reservation above, so
        // `nv_rs_gpu_registry_private_p104` can answer for the device the slot really is.
        let chip = match lease.boot().map(|boot| boot.boot0) {
            Ok(0x1300_00a1) => ReservedChip::Gp100,
            Ok(0x1340_00a1) => ReservedChip::Gp104,
            _ => ReservedChip::Other,
        };
        state.slots[index] = Slot {
            gpu,
            pci,
            generation,
            published,
            chip,
        };
        ptr::write(
            out,
            Key {
                index: index as u32,
                reserved: 0,
                generation,
            },
        );
        0
    }
}
/// # Safety
/// Caller retains the managed driver base. Hardware/IRQ/deferred users must be
/// quiesced before base release, as for owner_remove. This makes the GPU removed
/// and unpublishes its key under one registry lock; it does not free the base.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_retire(gpu: *mut KernelGpu, key: *const Key) -> i32 {
    unsafe {
        if gpu.is_null()
            || key.is_null()
            || !(key as usize).is_multiple_of(core::mem::align_of::<Key>())
        {
            return -22;
        }
        let key = ptr::read(key);
        if !key.valid() {
            return -22;
        }
        let mut lock = Locked::acquire();
        let slot = &mut lock.state().slots[key.index as usize];
        if slot.gpu != gpu || slot.generation != key.generation {
            return -19;
        }
        gpu::nv_rs_gpu_mark_removed(gpu);
        #[cfg(not(nv_rs_edu_guest))]
        let published = slot.published;
        *slot = Slot::EMPTY;
        drop(lock);
        // Never nest the registry spinlock inside a blocking UVM retirement.
        #[cfg(not(nv_rs_edu_guest))]
        if published && (*gpu).has_gp104_preflight() {
            crate::uvm_interface_ffi::retire_gp104_scratch(
                nv_rs_core::uvm::interface_dispatch::PmaOwner {
                    slot: key.index,
                    generation: key.generation,
                },
            );
        }
        0
    }
}

/// Terminal retirement for a retained private owner. A stale credential may
/// be reconciled only from the registry's own pointer identity: either the
/// exact private `gpu + pci` slot is removed, or both identities are absent.
/// A slot belonging to another GPU or PCI owner is never modified.
///
/// Returns 0 for the exact key, 1 for a same-owner generation repair, and 2
/// when that owner was already absent. Negative values leave the registry
/// untouched. Every non-negative result blocks new GPU leases before return.
///
/// # Safety
/// `gpu` is a live driver-owned private base and `pci` is its retained token.
/// Both outlive this call, including calls made after REMOVED was set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_retire_private_terminal(
    gpu: *mut KernelGpu,
    pci: *mut c_void,
    key: *const Key,
) -> i32 {
    unsafe {
        if gpu.is_null()
            || pci.is_null()
            || key.is_null()
            || !(key as usize).is_multiple_of(core::mem::align_of::<Key>())
            || !gpu::private_owner_matches(gpu, pci)
        {
            return -22;
        }
        let key = ptr::read(key);
        let mut lock = Locked::acquire();
        let state = lock.state();
        let exact = key.valid().then_some(key.index as usize).filter(|&index| {
            let slot = &state.slots[index];
            slot.gpu == gpu
                && slot.pci == pci
                && !slot.published
                && slot.generation == key.generation
        });
        let mut owned = None;
        let mut conflict = false;
        for (index, slot) in state.slots.iter().enumerate() {
            if slot.gpu == gpu && slot.pci == pci && !slot.published {
                if owned.replace(index).is_some() {
                    conflict = true;
                }
            } else if slot.gpu == gpu || (!slot.gpu.is_null() && slot.pci == pci) {
                conflict = true;
            }
        }
        if conflict {
            return -16;
        }
        let outcome = if let Some(index) = exact {
            state.slots[index] = Slot::EMPTY;
            0
        } else if let Some(index) = owned {
            state.slots[index] = Slot::EMPTY;
            1
        } else {
            2
        };
        gpu::nv_rs_gpu_mark_removed(gpu);
        outcome
    }
}
const _: () = assert!(core::mem::size_of::<Key>() == 16);
