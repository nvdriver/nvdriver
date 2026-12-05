//! Opt-in GP104 reservation admission before the ordinary legacy runtime.
//! This diagnostic never runs ACR/FECS or publishes an RM/UVM device.

use core::{
    ffi::c_void,
    sync::atomic::{AtomicU64, Ordering},
};
use nv_rs_core::{
    gpu::{
        acr_wpr_region::INDEXED_REGISTER,
        chip_arch::ArchFamily,
        gp104_top_reservation::{AllocationBounds, Plan, TARGET_PCI_ID},
    },
    mmu::vram::{legacy_vram_window, read_vram_bytes_for_family, LOCAL_MEMORY_RANGE},
};

use crate::{
    gpu::{GpuLease, LockedGpuRegisters},
    gpu_registry::{self, Key},
};

const BUSY: u64 = 1;
const QUARANTINED: u64 = u64::MAX;
const MIB: u64 = 1 << 20;
pub(super) fn registered_range(state: u64) -> Option<nv_rs_core::mmu::vram::Range> {
    if matches!(state, 0 | BUSY | QUARANTINED) {
        return None;
    }
    let start = (state & u32::MAX as u64) * MIB;
    let end = (state >> 32) * MIB;
    (start != 0 && start < end && end <= 1 << 40)
        .then_some(nv_rs_core::mmu::vram::Range { start, end })
}

const NOTE_START_MIB: u32 = 0x4c47_0360;
const NOTE_END_MIB: u32 = 0x4c47_0361;
const NOTE_RESULT: u32 = 0x4c47_0362; // 0: registered; negative errno: rejected
const NOTE_QUARANTINE: u32 = 0x4c47_0363;
const NOTE_CSTATUS: u32 = 0x4c47_0364;
const NOTE_WPR_BASE: u32 = 0x4c47_0365;

unsafe extern "C" {
    fn nv_rs_gp104_scratch_preflight_mb() -> u32;
    fn nv_rs_gp104_scratch_confirmed_fb_mb() -> u32;
    fn nv_rs_rmapi_node_lock();
    fn nv_rs_rmapi_node_unlock();
    fn nv_rs_uvm_preflight_lock();
    fn nv_rs_uvm_preflight_unlock();
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_unlock();
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
}

struct Claim<'a>(&'a AtomicU64);

impl<'a> Claim<'a> {
    fn start(state: &'a AtomicU64) -> Result<Self, i32> {
        state
            .compare_exchange(0, BUSY, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|value| if value == QUARANTINED { -5 } else { -16 })?;
        Ok(Self(state))
    }

    fn register(&self, plan: Plan) {
        let span = plan.scratch();
        self.0.store(
            (span.start / MIB) | (span.end / MIB) << 32,
            Ordering::Release,
        );
    }

    fn quarantine(&self) {
        self.0.store(QUARANTINED, Ordering::Release);
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        // Only a pending claim is unpublished by an ordinary early error.
        let _ = self
            .0
            .compare_exchange(BUSY, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// A successful preflight deliberately leaves the runtime closed. The misc
/// diagnostic reports the result through bringup notes rather than pretending
/// that CUDA or the RM engine has started.
pub(crate) fn maybe_run(lease: &GpuLease) -> Option<Result<(), i32>> {
    let count = unsafe { nv_rs_gp104_scratch_preflight_mb() };
    if count == 0 {
        return None;
    }
    let identity = match lease.pci_identity() {
        Ok(identity) => identity,
        Err(error) => return Some(Err(error)),
    };
    if (
        identity.domain,
        identity.bus,
        identity.slot,
        identity.function,
    ) != (0, 3, 0, 0)
    {
        return None;
    }
    let result = if identity.is_virtfn {
        Err(-95)
    } else {
        run(lease, identity.gpu_id(), count)
    };
    unsafe {
        nv_rs_bringup_note(
            lease.pci_token(),
            NOTE_RESULT,
            result.as_ref().err().copied().unwrap_or(0) as u32,
        );
    }
    Some(result.and(Err(-95)))
}

/// Use the node locks in their normal RM-node-before-UVM order. No GPU
/// operation lock is acquired here. The two UVM lock domains are sequential.
fn with_clean_owner<T>(gpu: u32, private: bool, action: impl FnOnce() -> T) -> Result<T, i32> {
    unsafe { nv_rs_rmapi_node_lock() };
    let result = (|| {
        if private {
            if !unsafe { crate::rmapi_node::gp104_private_rm_clean(gpu) } {
                return Err(-16);
            }
        } else {
            unsafe { crate::rmapi_node::gp104_scratch_rm_clean(gpu)? };
        }
        unsafe { nv_rs_uvm_preflight_lock() };
        let vm_clean = unsafe { crate::uvm_node::gp104_scratch_vm_clean(gpu) };
        unsafe { nv_rs_uvm_preflight_unlock() };
        if !vm_clean {
            return Err(-16);
        }
        unsafe { nv_rs_rm_api_lock() };
        let result = if unsafe { crate::uvm_interface_ffi::gp104_scratch_pma_clean(gpu) } {
            Ok(action())
        } else {
            Err(-16)
        };
        unsafe { nv_rs_rm_api_unlock() };
        result
    })();
    unsafe { nv_rs_rmapi_node_unlock() };
    result
}

fn run(lease: &GpuLease, gpu: u32, count: u32) -> Result<(), i32> {
    let claim = Claim::start(lease.gp104_scratch_preflight())?;
    let pci_id = with_clean_owner(gpu, false, || unsafe {
        crate::rmapi_node::gp104_preflight_pci_id(gpu)
    })??;
    let plan = sample_plan(lease, &claim, pci_id, count, None)?;
    check_issuer_limit(
        plan,
        crate::adapter_start::effective_vram_limit_mb(lease.pci_token()),
    )?;
    with_clean_owner(gpu, false, || {
        lease.identity()?;
        claim.register(plan);
        Ok::<(), i32>(())
    })??;
    log_range(lease, plan);
    Ok(())
}

/// # Safety
/// Called after same-owner POST confirmation and a quiescent PCI sample.
/// key and pci are live, trusted probe storage; caller pins the original PCI lease.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gp104_reserve_private(
    pci: *mut c_void,
    key: *const Key,
    posted_cstatus: u32,
) -> i32 {
    if key.is_null() || !key.is_aligned() {
        return -22;
    }
    let key = unsafe { key.read() };
    let count = unsafe { nv_rs_gp104_scratch_preflight_mb() };
    if count == 0 {
        return -95;
    }
    let result = reserve_private(pci, key, count, posted_cstatus);
    unsafe {
        nv_rs_bringup_note(
            pci,
            NOTE_RESULT,
            result.as_ref().err().copied().unwrap_or(0) as u32,
        );
    }
    result.map_or_else(|error| error, |()| 0)
}

fn reserve_private(pci: *mut c_void, key: Key, count: u32, posted_cstatus: u32) -> Result<(), i32> {
    let lease = unsafe { gpu_registry::acquire_private(key, pci)? };
    let gpu = lease.pci_identity()?.gpu_id();
    let claim = Claim::start(lease.gp104_scratch_preflight())?;
    with_clean_owner(gpu, true, || ())?;
    let plan = sample_plan(&lease, &claim, TARGET_PCI_ID, count, Some(posted_cstatus))?;
    // These module parameters are read-only after insertion. The legacy
    // engine and VideoRegion use legacy_vram_window of this same cap;
    // the PMA allocator uses the descriptor's capped fb_size_bytes.
    check_issuer_limit(plan, crate::adapter_start::effective_vram_limit_mb(pci))?;
    with_clean_owner(gpu, true, || {
        gpu_registry::commit_private(key, &lease, || claim.register(plan))
    })??;
    log_range(&lease, plan);
    Ok(())
}

fn sample_plan(
    lease: &GpuLease,
    claim: &Claim<'_>,
    pci_id: u32,
    count: u32,
    posted_cstatus: Option<u32>,
) -> Result<Plan, i32> {
    use nv_rs_core::gpu::vbios_devinit::{DEVINIT_COMPLETED_BIT, REG_DEVINIT_COMPLETED};
    if pci_id != TARGET_PCI_ID {
        return Err(-19);
    }
    let confirmed = u64::from(unsafe { nv_rs_gp104_scratch_confirmed_fb_mb() }) * MIB;
    if confirmed == 0 {
        return Err(-22);
    }

    let mut guard = unsafe { lease.lock_register_io()? };
    let boot = lease.boot()?.boot0;
    crate::adapter_start::report_pascal_register(
        &mut guard,
        REG_DEVINIT_COMPLETED,
        0x4c47_0386,
        0x4c47_0387,
    );
    let raw_cstatus = guard.read(LOCAL_MEMORY_RANGE)?;
    // SAFETY: the retained lease pins the PCI object through the diagnostic.
    unsafe { nv_rs_bringup_note(lease.pci_token(), NOTE_CSTATUS, raw_cstatus) };
    let cstatus = checked_word(raw_cstatus)?;
    if let Some(posted) = posted_cstatus {
        if posted != cstatus || guard.read(REG_DEVINIT_COMPLETED)? != DEVINIT_COMPLETED_BIT {
            return Err(-5);
        }
    }
    if read_vram_bytes_for_family(ArchFamily::Pascal, |_| Some(cstatus)) != Some(confirmed) {
        return Err(-22);
    }
    let wpr = match read_stable_wpr(&mut guard) {
        Ok(wpr) => wpr,
        Err(error) => {
            if let Some(errno) = error.restore {
                claim.quarantine();
                unsafe { nv_rs_bringup_note(lease.pci_token(), NOTE_QUARANTINE, errno as u32) };
            }
            return Err(error.errno);
        }
    };
    if guard.read(LOCAL_MEMORY_RANGE)? != cstatus
        || (posted_cstatus.is_some() && guard.read(REG_DEVINIT_COMPLETED)? != DEVINIT_COMPLETED_BIT)
    {
        return Err(-5);
    }
    drop(guard);
    // The WPR selector has been restored; publish only the stable snapshot.
    for (index, word) in wpr.iter().copied().enumerate() {
        // SAFETY: the retained lease still pins the PCI object.
        unsafe { nv_rs_bringup_note(lease.pci_token(), NOTE_WPR_BASE + index as u32, word) };
    }

    Plan::from_snapshot(pci_id, boot, cstatus, 0, count, wpr).map_err(|_| -22)
}

pub(super) fn check_issuer_limit(plan: Plan, limit_mb: u32) -> Result<AllocationBounds, i32> {
    // Reject the legacy fallback and validate all three actual consumer
    // boundaries from the configured ceiling rather than from the plan.
    if !(256..=plan.limit_mb()).contains(&limit_mb) {
        return Err(-22);
    }
    let limit = u64::from(limit_mb) * MIB;
    let (cursor, _, last) = legacy_vram_window(limit);
    let bounds = AllocationBounds {
        engine_cursor: cursor,
        rm_video_last: last,
        uvm_max_address: limit - 1,
    };
    if !plan.excludes(bounds) {
        return Err(-22);
    }
    Ok(bounds)
}

fn log_range(lease: &GpuLease, plan: Plan) {
    unsafe {
        let span = plan.scratch();
        let pci = lease.pci_token();
        nv_rs_bringup_note(pci, NOTE_START_MIB, (span.start / MIB) as u32);
        nv_rs_bringup_note(pci, NOTE_END_MIB, (span.end / MIB) as u32);
    }
}

#[derive(Debug, Eq, PartialEq)]
struct WprFailure {
    errno: i32,
    restore: Option<i32>,
}

pub(super) fn private_wpr(registers: &mut LockedGpuRegisters) -> Result<[u32; 4], i32> {
    read_stable_wpr(registers).map_err(|error| error.restore.unwrap_or(error.errno))
}

fn checked_word(word: u32) -> Result<u32, i32> {
    if word == u32::MAX || word >> 20 == 0xbad {
        Err(-5)
    } else {
        Ok(word)
    }
}

trait WprIo {
    fn read_word(&mut self) -> Result<u32, i32>;
    fn select(&mut self, index: u32) -> Result<(), i32>;
}

impl WprIo for LockedGpuRegisters {
    fn read_word(&mut self) -> Result<u32, i32> {
        self.read(INDEXED_REGISTER)
    }
    fn select(&mut self, index: u32) -> Result<(), i32> {
        self.write(INDEXED_REGISTER, index)
    }
}

fn read_wpr_word(io: &mut impl WprIo, index: u32) -> Result<u32, i32> {
    io.select(index)?;
    let word = checked_word(io.read_word()?)?;
    if word & 15 != index {
        return Err(-5);
    }
    Ok(word)
}

fn read_stable_wpr(io: &mut impl WprIo) -> Result<[u32; 4], WprFailure> {
    let saved = checked_word(io.read_word().map_err(|errno| WprFailure {
        errno,
        restore: None,
    })?)
    .map_err(|errno| WprFailure {
        errno,
        restore: None,
    })?;
    let sampled = (|| {
        let mut words = [0; 4];
        for (index, word) in words.iter_mut().enumerate() {
            *word = read_wpr_word(io, 2 + index as u32)?;
        }
        for (index, &word) in words.iter().enumerate() {
            if read_wpr_word(io, 2 + index as u32)? != word {
                return Err(-5);
            }
        }
        Ok(words)
    })();
    let restore = read_wpr_word(io, saved & 15)
        .and_then(|word| if word == saved { Ok(()) } else { Err(-5) })
        .err();
    match (sampled, restore) {
        (Ok(words), None) => Ok(words),
        (Err(errno), restore) => Err(WprFailure { errno, restore }),
        (Ok(_), Some(errno)) => Err(WprFailure { errno, restore }),
    }
}
