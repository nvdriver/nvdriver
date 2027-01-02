//! Runtime (channels, GR contexts, UVM) for the Tegra194 `GV11B` platform GPU.
//!
//! `GV11B` has no framebuffer: `platform_driver.c` hands over a coherent system-memory
//! carveout that the shared `LiveEngine` uses as its "VRAM" (zero-FB mode,
//! [`crate::rmapi_engine::ZeroFbCarveout`]), and a platform register lease
//! (`nv_rs_pci_open_platform`) that stands in for the PCI lease the dGPU path uses.
//! Called after bring-up level 5 (GR up, ctxsw handshake done).
use core::ffi::c_void;
use nv_rs_core::gpu::{gv11b_fw, gv11b_golden};

use crate::rmapi_engine::ZeroFbCarveout;

const EINVAL: i32 = -22;

unsafe extern "C" {
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_unlock();
}

/// Activates the `LiveEngine` of the `GV11B` behind `pci` (a platform lease).
///
/// # Safety
/// Called in process context without the RM lock. The netlist remains immutable.
/// `pci` is a live lease from `nv_rs_pci_open_platform`; `kva` maps `bytes` of coherent memory
/// at device address `iova` for as long as the runtime stays active; `netlist` points to
/// `netlist_len` readable bytes for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gv11b_runtime_activate(
    pci: *mut c_void,
    kva: *mut u8,
    iova: u64,
    bytes: u64,
    netlist: *const u8,
    netlist_len: usize,
    main_ctx_size: u64,
) -> i32 {
    if pci.is_null() || kva.is_null() || bytes < 0x10_0000 {
        return EINVAL;
    }
    if iova & 0xfff != 0 || bytes & 0xfff != 0 || iova.checked_add(bytes).is_none() {
        return EINVAL;
    }
    // SAFETY: the caller keeps the netlist readable and immutable throughout this call.
    let Some(netlist) = (unsafe { crate::gv11b_platform::byte_slice(netlist, netlist_len) }) else {
        return EINVAL;
    };
    let Ok(parsed) = gv11b_fw::parse_netlist(netlist) else {
        return EINVAL;
    };
    let lists = gv11b_golden::Gv11bNetlistLists::from_netlist(&parsed);
    let carveout = ZeroFbCarveout { kva, iova, bytes };
    // SAFETY: platform probe and removal run in process context without the RM lock.
    unsafe { nv_rs_rm_api_lock() };
    // SAFETY: the RM lock is held and the caller guarantees the lease and carveout lifetimes.
    let result =
        unsafe { crate::rmapi_node::activate_runtime_zero_fb(pci, main_ctx_size, carveout, &lists) };
    // SAFETY: the node operation returns with the caller's RM lock held.
    unsafe { nv_rs_rm_api_unlock() };
    result.err().unwrap_or(0)
}

/// Retires the `LiveEngine` of the `GV11B` behind `pci` before its carveout is freed.
///
/// # Safety
/// Called in process context without the RM lock.
/// `pci` is the lease passed to [`nv_rs_gv11b_runtime_activate`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gv11b_runtime_deactivate(pci: *mut c_void) -> i32 {
    if pci.is_null() {
        return EINVAL;
    }
    // SAFETY: platform probe and removal run in process context without the RM lock.
    unsafe { nv_rs_rm_api_lock() };
    // SAFETY: the RM lock is held and the platform still owns the activation lease.
    let result = unsafe { crate::rmapi_node::deactivate_runtime(pci) };
    // SAFETY: the node operation returns with the caller's RM lock held.
    unsafe { nv_rs_rm_api_unlock() };
    result.err().unwrap_or(0)
}

/// Drops retirement work a failed [`nv_rs_gv11b_runtime_deactivate`] retained for the `GV11B`
/// `gpu_id`, once the platform confirmed the GPU stopped and before it frees the carveout.
///
/// # Safety
/// Called from process context with no nvidia_rs lock held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gv11b_runtime_forget(gpu_id: u32) {
    // SAFETY: the RM API lock is taken and released here; the callee balances the node lock.
    unsafe {
        nv_rs_rm_api_lock();
        crate::rmapi_node::forget_stopped_zero_fb(gpu_id);
        nv_rs_rm_api_unlock();
    }
}
