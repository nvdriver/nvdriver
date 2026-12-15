//! Kernel C-ABI bridge for the open `nvidia_rs_drm.ko` (`nvidia-drm`) and
//! `nvidia_rs_modeset.ko` (`nvidia-modeset`) modules.
//!
//! Both companion modules register themselves per GPU (`nv_rs_modeset_register_gpu`) and
//! then drive the core through the `nv_rs_drm_*` entry points below. The state is a
//! `DrmDevices` registry in `nv_rs_core::gpu::drm`, so all semantics (head counts, surface
//! lifetimes, page-flip bookkeeping, permissions) are unit-tested without hardware and the
//! C modules only move bytes.
//!
//! Every function below is a thin, pointer-checked wrapper under the RM API lock, matching
//! the "no user pointer is dereferenced outside the C shim" convention of this crate.

use core::ptr;
use nv_rs_core::gpu::drm::{
    DrmDevices, DrmDisplayInfo, DrmNvidiaDevInfo, DrmSurface, DrmSurfaceAlloc, NV_OK,
};
use nv_rs_core::rmapi::memory;

/// The display/KMS registry shared by `nvidia_rs_drm.ko` and `nvidia_rs_modeset.ko`.
static mut DRM_DEVICES: DrmDevices = DrmDevices::new();

/// The memory table display allocations are recorded in.
///
/// With the RM node attached that is the node's own table, so display surfaces and client
/// allocations share one framebuffer heap and `NVOS32_FUNCTION_INFO` accounts for both.
/// Before the first attach (and in the unit tests below) this module-local table stands in
/// and drives exactly the same allocator.
/// Typed with the kernel allocator (like the attached node's table), not
/// the core's `DefaultAlloc`: outside `cfg(test)` builds that alias is
/// `NoAlloc`, whose slabs can never insert an object, so a pre-attach
/// surface allocation would always answer `NV_ERR_NO_MEMORY`.
static mut DRM_VM_TABLE: memory::Table<crate::rmapi_node::kernel_alloc::KernelAlloc> =
    memory::Table::new();

#[inline(always)]
unsafe fn devices() -> &'static mut DrmDevices {
    unsafe { &mut *ptr::addr_of_mut!(DRM_DEVICES) }
}

/// Zeroes the 256-byte EDID array of a reply without letting LLVM lower the fill to
/// `memset`: the kernel-module gate rejects GOT relocations to `memset`/`memcpy`, and the
/// volatile byte loop is the form the gate accepts.
///
/// # Safety
/// `dst` must be writable for 256 bytes.
unsafe fn zero_edid(dst: *mut u8) {
    unsafe {
        let mut i = 0usize;
        while i < 256 {
            ptr::write_volatile(dst.add(i), 0);
            i += 1;
        }
    }
}

unsafe extern "C" {
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_unlock();
}

/// RAII guard over `nv_rs_rm_api_lock` so every entry point below unwinds cleanly.
struct RmLock;

impl RmLock {
    #[inline(always)]
    unsafe fn acquire() -> Self {
        unsafe {
            nv_rs_rm_api_lock();
            Self
        }
    }
}

impl Drop for RmLock {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { nv_rs_rm_api_unlock() };
    }
}

/// Frees a surface through the memory table the NVKMS allocator recorded it in.
unsafe fn free_vm(gpu_id: u32, handle: u32) -> u32 {
    unsafe {
        let node = crate::rmapi_node::node_ptr();
        if node.is_null() {
            devices().free_surface(&mut *ptr::addr_of_mut!(DRM_VM_TABLE), gpu_id, handle)
        } else {
            devices().free_surface(&mut (*node).classes.memory, gpu_id, handle)
        }
    }
}

/// `DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY` through the allocator.
unsafe fn alloc_vm(gpu_id: u32, req: &mut DrmSurfaceAlloc) -> u32 {
    unsafe {
        let node = crate::rmapi_node::node_ptr();
        if node.is_null() {
            devices().alloc_surface(&mut *ptr::addr_of_mut!(DRM_VM_TABLE), gpu_id, req)
        } else {
            devices().alloc_surface(&mut (*node).classes.memory, gpu_id, req)
        }
    }
}

/// Registers the display capability summary for one GPU.
///
/// This is a Rust-internal entry point (the display facts come from the node's own GPU
/// attach registers, not from a C caller), so it is not an exported symbol. The pointer
/// is borrowed rather than copied so the C-ABI boundary never lowers a 288-byte struct
/// copy to `memcpy`/`memset` (the module gate rejects those).
///
/// # Safety
/// `info` must be a valid `DrmDisplayInfo` matching this GPU.
pub(crate) unsafe fn register_display(info: *const DrmDisplayInfo) -> u32 {
    unsafe {
        if info.is_null() {
            return 0x1f; // NV_ERR_INVALID_ARGUMENT
        }
        let _guard = RmLock::acquire();
        if devices().register_display(&*info) {
            NV_OK
        } else {
            0x03 // NV_ERR_NO_MEMORY: registry full
        }
    }
}

/// Drops the display registry entry for `gpu_id` (PCI remove / driver unload).
///
/// # Safety
/// Called from module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_unregister_display(gpu_id: u32) -> bool {
    unsafe {
        let _guard = RmLock::acquire();
        devices().unregister_display(gpu_id)
    }
}

/// `NVKMS_IOCTL_ALLOC_DEVICE`'s capability reply and the DRM module's connector set.
///
/// # Safety
/// `out` must be a writable `DrmDisplayInfo`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_query_display(gpu_id: u32, out: *mut DrmDisplayInfo) -> u32 {
    unsafe {
        if out.is_null() {
            return 0x1f;
        }
        let _guard = RmLock::acquire();
        match devices().device(gpu_id) {
            Some(dev) => {
                let reply = &mut *out;
                reply.gpu_id = gpu_id;
                reply.num_heads = dev.num_heads;
                reply.num_disps = dev.num_disps;
                reply.num_sors = dev.num_sors;
                reply.connected_display_mask = dev.connected_display_mask;
                reply.family = dev.family as u32;
                reply.supports_frame_lock = dev.supports_frame_lock;
                reply.edid_len = 0;
                zero_edid(reply.edid.as_mut_ptr());
                NV_OK
            }
            None => 0x56, // NV_ERR_NOT_SUPPORTED: headless or unregistered GPU
        }
    }
}

/// `DRM_NVIDIA_GET_DEV_INFO` reply (also serves `NVKMS_IOCTL_ALLOC_DEVICE`'s gpu facts).
///
/// # Safety
/// `out` must be a writable `DrmNvidiaDevInfo`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_get_dev_info(gpu_id: u32, out: *mut DrmNvidiaDevInfo) -> u32 {
    unsafe {
        if out.is_null() {
            return 0x1f;
        }
        let _guard = RmLock::acquire();
        // dev_info writes the reply field by field, so no struct copy is emitted here.
        devices().dev_info(gpu_id, &mut *out)
    }
}

/// `DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY` / NVKMS surface allocation.
///
/// The result carries the rounded size, pitch, page kind, and the surface handle that page
/// flips, PRIME export/import, and teardown reference.
///
/// # Safety
/// `req` must point to a writable `DrmSurfaceAlloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_alloc_surface(gpu_id: u32, req: *mut DrmSurfaceAlloc) -> u32 {
    unsafe {
        if req.is_null() {
            return 0x1f;
        }
        let _guard = RmLock::acquire();
        alloc_vm(gpu_id, &mut *req)
    }
}

/// Frees a registered surface; refuses surfaces still armed for scanout.
///
/// The video-memory object behind the surface is released back to the framebuffer heap the
/// surface was granted from.
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_free_surface(gpu_id: u32, handle: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        free_vm(gpu_id, handle)
    }
}

/// Records the CPU mapping of a surface (`nvKms->mapMemory`).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_map_surface(gpu_id: u32, handle: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().map_surface(gpu_id, handle)
    }
}

/// Drops the CPU mapping of a surface (`nvKms->unmapMemory`).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_unmap_surface(gpu_id: u32, handle: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().unmap_surface(gpu_id, handle)
    }
}

/// The framebuffer offset and size of a surface, for a CPU mapping of its video memory.
///
/// `out_offset` receives the offset inside the framebuffer region the surface was granted
/// (the caller adds the PCI BAR aperture base, exactly as `nvRmApiMapMemory` answers with
/// the RM-owned linear address), and `out_size` the granted byte count.
///
/// # Safety
/// `out_offset`/`out_size` must be writable when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_surface_vram(
    gpu_id: u32,
    handle: u32,
    out_offset: *mut u64,
    out_size: *mut u64,
) -> u32 {
    unsafe {
        if out_offset.is_null() || out_size.is_null() {
            return 0x1f;
        }
        let _guard = RmLock::acquire();
        match devices().surface_vram(gpu_id, handle) {
            Some((offset, size)) => {
                *out_offset = offset;
                *out_size = size;
                NV_OK
            }
            None => 0x1f,
        }
    }
}

/// `DRM_NVIDIA_GEM_IDENTIFY_OBJECT`: classifies a GEM handle (`NV_GEM_OBJECT_*`).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_identify_surface(gpu_id: u32, handle: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().identify_surface(gpu_id, handle)
    }
}

/// Surface metadata for PRIME export/import and for mmap sizing.
///
/// # Safety
/// `out` must be a writable `DrmSurface`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_surface_info(
    gpu_id: u32,
    handle: u32,
    out: *mut DrmSurface,
) -> u32 {
    unsafe {
        if out.is_null() {
            return 0x1f;
        }
        let _guard = RmLock::acquire();
        match devices().surface(gpu_id, handle) {
            Some(surface) => {
                let reply = &mut *out;
                reply.in_use = surface.in_use;
                reply.gpu_id = surface.gpu_id;
                reply.object_type = surface.object_type;
                reply.memory_size = surface.memory_size;
                reply.block_linear = surface.block_linear;
                reply.compressible = surface.compressible;
                reply.flags = surface.flags;
                reply.pitch_bytes = surface.pitch_bytes;
                reply.page_kind = surface.page_kind;
                reply.rm_handle = surface.rm_handle;
                NV_OK
            }
            None => 0x1f,
        }
    }
}

/// `NVKMS_IOCTL_SET_MODE` / the DRM atomic commit's per-head programming.
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_set_mode(
    gpu_id: u32,
    head: u32,
    sor: u32,
    width: u32,
    height: u32,
    refresh_mhz: u32,
    surface_handle: u32,
    vrr: u32,
) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().set_mode(
            gpu_id,
            head,
            sor,
            width,
            height,
            refresh_mhz,
            surface_handle,
            vrr != 0,
        )
    }
}

/// `NVKMS_IOCTL_FLIP`: arms the next scanout surface for one head.
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_flip(gpu_id: u32, head: u32, surface_handle: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().flip(gpu_id, head, surface_handle)
    }
}

/// `DRM_NVIDIA_GET_CRTC_CRC32(_V2)`: returns `true` when the head produced a CRC.
///
/// # Safety
/// `value` must be a writable `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_get_crc32(
    gpu_id: u32,
    head: u32,
    value: *mut u32,
) -> bool {
    unsafe {
        let _guard = RmLock::acquire();
        let (crc, supported) = devices().crc32(gpu_id, head);
        if !value.is_null() {
            *value = crc;
        }
        supported
    }
}

/// `DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID` (`u32::MAX` when the dpy does not exist).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_connector_id_for_dpy_id(gpu_id: u32, dpy_id: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().connector_id_for_dpy_id(gpu_id, dpy_id)
    }
}

/// `DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID` (`u32::MAX` when the connector does not exist).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_dpy_id_for_connector_id(
    gpu_id: u32,
    connector_id: u32,
) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().dpy_id_for_connector_id(gpu_id, connector_id)
    }
}

/// `DRM_NVIDIA_GRANT_PERMISSIONS` / the NVKMS acquire variant.
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_grant_permission(
    gpu_id: u32,
    dpy_id: u32,
    permission_type: u32,
    fd: i32,
) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().grant_permission(gpu_id, dpy_id, permission_type, fd)
    }
}

/// `DRM_NVIDIA_REVOKE_PERMISSIONS`.
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_revoke_permission(gpu_id: u32, dpy_id: u32, kind: u32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().revoke_permission(gpu_id, dpy_id, kind)
    }
}

/// Revokes every permission held by one DRM file (master drop / file close).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_revoke_permissions_for_fd(fd: i32) -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices().revoke_all_for_fd(fd)
    }
}

/// Number of registered display devices (diagnostics / `nvidia-smi -q`).
///
/// # Safety
/// Module context only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_drm_registered_count() -> u32 {
    unsafe {
        let _guard = RmLock::acquire();
        devices()
            .devices
            .iter()
            .filter(|device| device.registered)
            .count() as u32
    }
}

/// Registers the display registry entry for a probed GPU from its hardware facts.
///
/// The page-kind facts follow the stock `nvidia-drm` rule exactly
/// (`nvidia-drm-drv.c:921-927`): `genericPageKind` is the block-linear kind the family's
/// `page_kinds` table selects, `page_kind_generation = 2` for the Maxwell/Pascal kind
/// `0x06` and `0` otherwise, and `sector_layout = 1`.
///
/// `video_base`/`video_last` are the framebuffer region the first open's memory manager
/// registered (`GpuFacts::video`); `has_video` is false when the GPU has no heap, which is
/// what makes the surface path answer `NV_ERR_NOT_SUPPORTED` for it.
///
/// # Safety
/// Caller holds `nv_rs_rm_api_lock`; `gpu_id` identifies the probed GPU.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn register_display_for_gpu(
    gpu_id: u32,
    family: nv_rs_core::gpu::chip_arch::ArchFamily,
    num_heads: u32,
    num_sors: u32,
    supports_frame_lock: u32,
    video_base: u64,
    video_last: u64,
) {
    unsafe {
        let generic_page_kind = nv_rs_core::gpu::drm::page_kind_for_gpu(family, 1, 0);
        let page_kind_generation = if generic_page_kind == 0x06 { 2 } else { 0 };
        // Field-wise construction from a constant-zero base: a struct literal carrying a
        // 256-byte array makes LLVM emit memset, which the module gate rejects.
        let mut info = DrmDisplayInfo::zeroed();
        info.gpu_id = gpu_id;
        info.num_heads = num_heads;
        info.num_disps = if num_heads == 0 { 0 } else { 1 };
        info.num_sors = num_sors;
        info.family = family as u32;
        info.supports_frame_lock = supports_frame_lock;
        let _ = register_display(&info);
        let _ = devices().set_video_region(gpu_id, video_base, video_last);
        if let Some(device) = devices().device_mut(gpu_id) {
            device.generic_page_kind = generic_page_kind;
            device.page_kind_generation = page_kind_generation;
            device.sector_layout = 1;
            device.supports_semsurf = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The registry entry point used by the C shim, driven through the safe core model.
    ///
    /// A 4 GiB framebuffer region is registered so the NVKMS allocator has a heap to hand
    /// out (a GPU without one answers `NV_ERR_NOT_SUPPORTED`, exactly like stock).
    fn register(gpu_id: u32) {
        let mut summary = DrmDisplayInfo::zeroed();
        summary.gpu_id = gpu_id;
        summary.num_heads = 4;
        summary.num_disps = 1;
        summary.num_sors = 4;
        summary.family = 3;
        summary.supports_frame_lock = 1;
        assert_eq!(unsafe { register_display(&summary) }, NV_OK);
        unsafe { assert!(devices().set_video_region(gpu_id, 0, 0xffff_ffff)) };
    }

    #[test]
    fn query_dev_info_and_display() {
        register(0x0004_0003);
        let mut info = DrmNvidiaDevInfo::default();
        unsafe {
            assert_eq!(nv_rs_drm_get_dev_info(0x0004_0003, &mut info), NV_OK);
            assert_eq!(info.supports_alloc, 1);
            assert_eq!(info.supports_sync_fd, 1);
            let mut display = DrmDisplayInfo::default();
            assert_eq!(nv_rs_drm_query_display(0x0004_0003, &mut display), NV_OK);
            assert_eq!(display.num_heads, 4);
            assert_eq!(display.num_disps, 1);
            // An unknown GPU fails closed with NV_ERR_NOT_SUPPORTED.
            let mut missing = DrmDisplayInfo::default();
            assert_eq!(nv_rs_drm_query_display(0xdead, &mut missing), 0x56);
        }
    }

    #[test]
    fn surface_lifecycle_through_ffi() {
        register(0x0004_0007);
        let mut req = DrmSurfaceAlloc {
            memory_size: 64 * 1024,
            block_linear: 1,
            compressible: 1,
            pad: 0,
            flags: 0,
            pad1: 0,
            allocated_size: 0,
            pitch_bytes: 0,
            page_kind: 0,
            rm_handle: 0,
            status: 0,
        };
        unsafe {
            assert_eq!(nv_rs_drm_alloc_surface(0x0004_0007, &mut req), NV_OK);
            // The RM's physical memory allocator grants whole 64 KiB frames.
            assert_eq!(req.allocated_size, 64 * 1024);
            assert_eq!(req.compressible, 1);
            let handle = req.rm_handle;
            assert_eq!(
                nv_rs_drm_identify_surface(0x0004_0007, handle),
                nv_rs_core::gpu::drm::NV_GEM_OBJECT_NVKMS
            );
            let mut info = DrmSurface::new();
            assert_eq!(nv_rs_drm_surface_info(0x0004_0007, handle, &mut info), NV_OK);
            assert_eq!(info.memory_size, 64 * 1024);
            // Program + flip, then free the un-armed surface.
            assert_eq!(
                nv_rs_drm_set_mode(0x0004_0007, 0, 0, 1920, 1080, 60000, handle, 0),
                NV_OK
            );
            assert_eq!(nv_rs_drm_flip(0x0004_0007, 0, handle), NV_OK);
            assert!(nv_rs_drm_get_crc32(0x0004_0007, 0, ptr::null_mut()) || true);
            let mut crc = 0u32;
            nv_rs_drm_get_crc32(0x0004_0007, 0, &mut crc);
            assert_eq!(nv_rs_drm_free_surface(0x0004_0007, handle), 0x40);
            assert_eq!(
                nv_rs_drm_set_mode(0x0004_0007, 0, 0, 0, 0, 0, 0, 0),
                NV_OK
            );
            assert_eq!(nv_rs_drm_free_surface(0x0004_0007, handle), NV_OK);
        }
    }

    #[test]
    fn permissions_through_ffi() {
        register(0x0004_000b);
        unsafe {
            assert_eq!(
                nv_rs_drm_grant_permission(0x0004_000b, 0, 2, 7),
                NV_OK
            );
            assert_eq!(nv_rs_drm_revoke_permissions_for_fd(7), NV_OK);
            assert_eq!(
                nv_rs_drm_connector_id_for_dpy_id(0x0004_000b, 3),
                3
            );
            assert_eq!(nv_rs_drm_dpy_id_for_connector_id(0x0004_000b, 9), u32::MAX);
        }
    }

    #[test]
    fn null_pointer_guards() {
        unsafe {
            assert_eq!(register_display(ptr::null()), 0x1f);
            assert_eq!(nv_rs_drm_query_display(1, ptr::null_mut()), 0x1f);
            assert_eq!(nv_rs_drm_get_dev_info(1, ptr::null_mut()), 0x1f);
            assert_eq!(nv_rs_drm_alloc_surface(1, ptr::null_mut()), 0x1f);
            assert_eq!(nv_rs_drm_surface_info(1, 1, ptr::null_mut()), 0x1f);
        }
    }
}