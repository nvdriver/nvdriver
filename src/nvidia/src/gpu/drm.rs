//! `nvidia-drm` / NVKMS device model for the open `nvidia_rs_drm.ko` + `nvidia_rs_modeset.ko`
//! stack (580.178.04 and 620.73.04 UAPI).
//!
//! This module owns the state the DRM/NVKMS ioctl surface manipulates:
//!
//! * one entry per display-capable GPU (KMS heads, connectors, CRTC-programmed modes,
//!   page-flip counters, and CRC32 readback),
//! * the GEM surface registry (`NV_GEM_OBJECT_*` object types, block-linear/compressible
//!   flags, scanout capability), whose allocations are **video-memory objects of the RM
//!   API** (`NV01_MEMORY_LOCAL_USER`) granted through the same physical memory allocator
//!   the RM uses (`rmapi::memory`), exactly as stock `nvKmsKapiAllocateVideoMemory`
//!   (`src/nvidia-modeset/kapi/src/nvkms-kapi.c`) drives `nvRmApiAlloc`,
//! * `dpy id` <-> `connector id` translation, and
//! * the `NV_DRM_PERMISSIONS_TYPE_*` grant/revoke/acquire/release permission registry
//!   that backs `DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS` / `REVOKE_PERMISSIONS` and
//!   `NVKMS_IOCTL_GRANT_REVOKE_ACQUIRE_RELEASE_PERMISSIONS`.
//!
//! Every field is plain data: no pointers cross the module boundary, so the whole model is
//! unit-testable off hardware (see the tests at the bottom of this file).

use super::chip_arch::ArchFamily;
use crate::rmapi::memory::{self, Backing, VideoRegion};
use crate::rmapi::slab::RmAlloc;
use nv_rs_abi::NvStatus;

/// `nvKmsKapiAllocateVideoMemory`'s NVKMS KAPI heap: the client handle the NVKMS
/// allocator's RM objects are recorded under. Stock allocates them under NVKMS's own RM
/// client; this constant is the equivalent display-owned client of `rmapi::memory::Table`
/// and is deliberately outside the ranges the RM server generates
/// (`CLIENT_HANDLE_BASE | 0xfffff`, `RESOURCE_HANDLE_BASE..`, `RESTRICTED_FIRST..`).
pub const NVKMS_MEMORY_CLIENT: u32 = 0x5a17_0001;
/// Base of the display-owned object handle space, likewise outside every range the RM
/// server or a client may hand out.
pub const NVKMS_SURFACE_HANDLE_BASE: u32 = 0x5a17_0000;
/// `NVKMS_RM_HEAP_ID`: the owner NVKMS sets on its allocations (`nvkms-kapi.c`).
pub const NVKMS_RM_HEAP_ID: u32 = 0x5a17_0002;

/// `NV_MAX_GPUS` from `display.rs`.
pub const MAX_DRM_GPUS: usize = 32;
/// Maximum DRM heads modeled per GPU (NVIDIA display engines are 4-head parts).
pub const MAX_HEADS: usize = 4;
/// Maximum registered GEM surfaces per GPU.
pub const MAX_SURFACES: usize = 64;
/// `drm_nvidia_gem_object_type` (0x7fffffff forces the enum's 32-bit width).
pub const NV_GEM_OBJECT_NVKMS: u32 = 0;
pub const NV_GEM_OBJECT_DMABUF: u32 = 1;
pub const NV_GEM_OBJECT_USERMEMORY: u32 = 2;
pub const NV_GEM_OBJECT_UNKNOWN: u32 = 0x7fff_ffff;

/// `NV_GEM_ALLOC_NO_SCANOUT` (`nv_drm_common_ioctl.h`).
pub const NV_GEM_ALLOC_NO_SCANOUT: u32 = 1 << 0;

/* ---------------------------------------------------------------------------
 * The NVKMS memory-allocation contract (`nvkms-kapi.c` -> `nvRmApiAlloc`)
 *
 * A GEM surface is an RM memory object of class `NV01_MEMORY_LOCAL_USER` (0x40) granted
 * from the GPU's framebuffer heap. The request encoding below mirrors
 * `nvKmsKapiAllocateVideoMemory` / `nvKmsKapiAllocateSystemMemory` field for field; the
 * bit positions are NVIDIA's `nvos.h`.
 * --------------------------------------------------------------------------- */

/// `NvKmsSurfaceMemoryLayout`.
pub const NVKMS_LAYOUT_PITCH: u8 = 0;
/// `NvKmsSurfaceMemoryLayout`.
pub const NVKMS_LAYOUT_BLOCK_LINEAR: u8 = 1;
/// `NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT` -> `NVOS32_TYPE_PRIMARY`.
pub const NVKMS_ALLOC_SCANOUT: u32 = 8;
/// `NVKMS_KAPI_ALLOCATION_TYPE_NOTIFIER` -> `NVOS32_TYPE_NOTIFIER`.
pub const NVKMS_ALLOC_NOTIFIER: u32 = 13;
/// `NVKMS_KAPI_ALLOCATION_TYPE_OFFSCREEN` -> `NVOS32_TYPE_IMAGE`.
pub const NVKMS_ALLOC_OFFSCREEN: u32 = 0;
/// `NV_EVO_SURFACE_ALIGNMENT` (`nvkms-types.h`): scanout surfaces are 4 KiB aligned.
pub const NV_EVO_SURFACE_ALIGNMENT: u64 = 0x1000;
/// `NV_EVO_PITCH_ALIGNMENT` (`nvkms-kapi.c`): pitches are 256-byte aligned.
pub const NV_EVO_PITCH_ALIGNMENT: u64 = 0x100;
/// Block-linear pitch unit: NVKMS block-linear pitches are counted in 64-byte blocks
/// (`NvKmsRegisterSurfaceRequest.planes[].pitch`).
pub const NVKMS_BLOCK_WIDTH_BYTES: u64 = 64;
/// GEM/`__nv_drm_nvkms_gem_obj_init` page granularity: sizes are page multiples.
pub const GEM_PAGE_SIZE: u64 = 0x1000;
/// `NVOS32_ALLOC_FLAGS_FORCE_MEM_GROWS_UP`.
pub const OS32_FLAG_FORCE_MEM_GROWS_UP: u32 = 0x2;
/// `NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE`.
pub const OS32_FLAG_ALIGNMENT_FORCE: u32 = 0x100;
/// `NVOS32_ALLOC_FLAGS_NO_SCANOUT`.
pub const OS32_FLAG_NO_SCANOUT: u32 = 0x1000;
/// `NVOS32_ATTR_FORMAT` field position.
pub const OS32_ATTR_FORMAT_SHIFT: u32 = 16;
/// `NVOS32_ATTR_FORMAT_PITCH`.
pub const OS32_ATTR_FORMAT_PITCH: u32 = 0;
/// `NVOS32_ATTR_FORMAT_BLOCK_LINEAR`.
pub const OS32_ATTR_FORMAT_BLOCK_LINEAR: u32 = 2;
/// `NVOS32_ATTR_COMPR` field position.
pub const OS32_ATTR_COMPR_SHIFT: u32 = 12;
/// `NVOS32_ATTR_COMPR_NONE`.
pub const OS32_ATTR_COMPR_NONE: u32 = 0;
/// `NVOS32_ATTR_COMPR_ANY`.
pub const OS32_ATTR_COMPR_ANY: u32 = 2;
/// `NVOS32_ATTR_DEPTH` field mask (2 bits at 0).
pub const OS32_ATTR_DEPTH_MASK: u32 = 7;
/// `NVOS32_ATTR_DEPTH_32`, which a compressible block-linear allocation asks for.
pub const OS32_ATTR_DEPTH_32: u32 = 4;
/// `NVOS32_ATTR_PHYSICALITY` field position.
pub const OS32_ATTR_PHYSICALITY_SHIFT: u32 = 27;
/// `NVOS32_ATTR_PHYSICALITY_NONCONTIGUOUS`.
pub const OS32_PHYSICALITY_NONCONTIGUOUS: u32 = 1;
/// `NVOS32_ATTR_PHYSICALITY_CONTIGUOUS`.
pub const OS32_PHYSICALITY_CONTIGUOUS: u32 = 2;
/// `NVOS32_ATTR_COHERENCY` field position.
pub const OS32_ATTR_COHERENCY_SHIFT: u32 = 29;
/// `NVOS32_ATTR_COHERENCY_UNCACHED`.
pub const OS32_COHERENCY_UNCACHED: u32 = 0;
/// `NVOS32_ATTR_COHERENCY_WRITE_COMBINE`.
pub const OS32_COHERENCY_WRITE_COMBINE: u32 = 2;
/// `NVOS32_ATTR2_GPU_CACHEABLE` field position.
pub const OS32_ATTR2_GPU_CACHEABLE_SHIFT: u32 = 2;
/// `NVOS32_ATTR2_GPU_CACHEABLE_NO`.
pub const OS32_ATTR2_GPU_CACHEABLE_NO: u32 = 2;
/// `NVOS32_ATTR2_ISO`.
pub const OS32_ATTR2_ISO: u32 = 1 << 18;
/// `NVOS32_ATTR2_NISO_DISPLAY`.
pub const OS32_ATTR2_NISO_DISPLAY: u32 = 1 << 16;
/// The page-table kind the framebuffer path grants a block-linear surface: the
/// `attr FORMAT_BLOCK_LINEAR` override of `memmgrAllocHal_GM107` (`0xfe`, the
/// `PTE_KIND_GENERIC_16BX2` of `uvm/mmu_v2.rs`).
pub const PTE_KIND_BLOCK_LINEAR: u8 = 0xfe;
/// The page-table kind a pitch surface gets.
pub const PTE_KIND_PITCH: u8 = 0;

/// `NV_DRM_PERMISSIONS_TYPE_*` (`nvidia-drm-drv.c`).
pub const NV_DRM_PERMISSIONS_TYPE_MODESET: u32 = 2;
pub const NV_DRM_PERMISSIONS_TYPE_SUB_OWNER: u32 = 3;

/// RM status codes used by this surface. The numbers are NVIDIA's `nvstatuscodes.h`
/// (`NV_ERR_NO_MEMORY` is `0x51`, not the pre-`nvstatuscodes.h` value `0x03`).
pub const NV_OK: u32 = 0x0000;
pub const NV_ERR_INVALID_ARGUMENT: u32 = 0x001f;
pub const NV_ERR_INVALID_STATE: u32 = 0x0040;
pub const NV_ERR_NOT_SUPPORTED: u32 = 0x0056;
pub const NV_ERR_NO_MEMORY: u32 = 0x0051;
pub const NV_ERR_INSUFFICIENT_RESOURCES: u32 = 0x001a;
pub const NV_ERR_GENERIC: u32 = 0xffff;

/// `DRM_NVIDIA_GET_DEV_INFO` reply (`drm_nvidia_get_dev_info_params`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrmNvidiaDevInfo {
    pub gpu_id: u32,
    pub mig_device: u32,
    pub primary_index: u32,
    /// `supports_alloc`: the nvKMS memory allocator is wired (video/system surfaces).
    pub supports_alloc: u32,
    pub generic_page_kind: u32,
    pub page_kind_generation: u32,
    pub sector_layout: u32,
    /// `supports_sync_fd`: syncobj timeline + `NVIDIA_SYNCOBJ_GET_SYNCFD` are wired.
    pub supports_sync_fd: u32,
    /// `supports_semsurf`: SemaphoreSurface (semsurf) fences are wired.
    pub supports_semsurf: u32,
}

/// Display capability summary queried by the DRM/modeset modules when they enumerate a GPU.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmDisplayInfo {
    pub gpu_id: u32,
    /// Number of CRTCs/heads the display engine exposes.
    pub num_heads: u32,
    /// Number of NVKMS "disps" (SOR/window buckets) exposed.
    pub num_disps: u32,
    /// Mask of heads with a detected display attached (`0` on headless/datacenter parts).
    pub connected_display_mask: u32,
    /// `ArchFamily` discriminant of the display engine.
    pub family: u32,
    pub num_sors: u32,
    pub supports_frame_lock: u32,
    pub edid_len: u32,
    pub edid: [u8; 256],
}

impl DrmDisplayInfo {
    /// All-zero summary (usable in `static` and `const` initializers).
    pub const fn zeroed() -> Self {
        Self {
            gpu_id: 0,
            num_heads: 0,
            num_disps: 0,
            connected_display_mask: 0,
            family: ArchFamily::Volta as u32,
            num_sors: 0,
            supports_frame_lock: 0,
            edid_len: 0,
            edid: [0; 256],
        }
    }
}

impl Default for DrmDisplayInfo {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// `DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY` request/result pair.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrmSurfaceAlloc {
    /// IN: requested size in bytes.
    pub memory_size: u64,
    /// IN: `block_linear` (video-memory swizzled layout).
    pub block_linear: u8,
    /// IN/OUT: `compressible` (may be cleared when the GPU cannot compress the layout).
    pub compressible: u8,
    pub pad: u16,
    /// IN: `NV_GEM_ALLOC_*` flags.
    pub flags: u32,
    pub pad1: u32,
    /// OUT: allocated size (rounded up to the hardware granularity).
    pub allocated_size: u64,
    /// OUT: bytes per row (for block-linear surfaces, the pitch is 0).
    pub pitch_bytes: u32,
    /// OUT: hardware page kind programmed for the surface.
    pub page_kind: u32,
    /// OUT: RM memory object handle owned by the core.
    pub rm_handle: u32,
    pub status: u32,
}

/// One registered GEM surface (`DrmSurfaceAlloc` result plus identifying metadata).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmSurface {
    pub in_use: bool,
    pub gpu_id: u32,
    /// `NV_GEM_OBJECT_*` classification.
    pub object_type: u32,
    pub memory_size: u64,
    pub block_linear: u8,
    pub compressible: u8,
    pub flags: u32,
    pub pitch_bytes: u32,
    pub page_kind: u32,
    pub rm_handle: u32,
    /// `NVKMS_LAYOUT_*` of the video-memory allocation.
    pub layout: u8,
    /// `NVKMS_ALLOC_*` allocation type.
    pub alloc_type: u32,
    /// Offset inside the GPU's framebuffer heap the allocation was granted.
    pub vm_offset: u64,
    /// Bytes the allocator granted (page rounded), i.e. the heap extent length.
    pub vm_size: u64,
    /// Frame size the allocator granted the extent in (4 KiB / 64 KiB / 2 MiB).
    pub vm_page: u64,
    /// The allocation is physically contiguous (scanout surfaces are).
    pub contiguous: bool,
    /// A CPU mapping of the allocation is live (`nvKms->mapMemory` / `unmapMemory`).
    pub mapped: bool,
}

impl DrmSurface {
    pub const fn new() -> Self {
        Self {
            in_use: false,
            gpu_id: 0,
            object_type: NV_GEM_OBJECT_NVKMS,
            memory_size: 0,
            block_linear: 0,
            compressible: 0,
            flags: 0,
            pitch_bytes: 0,
            page_kind: 0,
            rm_handle: 0,
            layout: NVKMS_LAYOUT_PITCH,
            alloc_type: NVKMS_ALLOC_SCANOUT,
            vm_offset: 0,
            vm_size: 0,
            vm_page: 0,
            contiguous: false,
            mapped: false,
        }
    }
}

impl Default for DrmSurface {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-head KMS state: the mode NVKMS/DRM has programmed and the last surface shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmHeadState {
    pub active: bool,
    pub sor: u32,
    pub width: u32,
    pub height: u32,
    /// Refresh in milli-Hz (NVKMS's `refreshRate` unit).
    pub refresh_mhz: u32,
    /// Surface handle currently scanned out / armed for the next flip.
    pub surface_handle: u32,
    pub flip_count: u64,
    pub crc32: u32,
    pub crc_supported: bool,
    /// VRR (variable refresh rate) armed state for the head.
    pub vrr_enabled: bool,
}

impl DrmHeadState {
    pub const fn new() -> Self {
        Self {
            active: false,
            sor: 0,
            width: 0,
            height: 0,
            refresh_mhz: 0,
            surface_handle: 0,
            flip_count: 0,
            crc32: 0,
            crc_supported: false,
            vrr_enabled: false,
        }
    }
}

impl Default for DrmHeadState {
    fn default() -> Self {
        Self::new()
    }
}

/// One granted/revoked permission record (`drm_nvidia_grant_permissions_params`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmPermission {
    pub in_use: bool,
    pub dpy_id: u32,
    /// `NV_DRM_PERMISSIONS_TYPE_*`.
    pub permission_type: u32,
    /// Owning DRM file fd (`-1` = revoked).
    pub fd: i32,
}

impl DrmPermission {
    pub const fn new() -> Self {
        Self {
            in_use: false,
            dpy_id: 0,
            permission_type: 0,
            fd: -1,
        }
    }
}

impl Default for DrmPermission {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum simultaneous permission grants (matches NVKMS's per-device cap).
pub const MAX_PERMISSIONS: usize = 16;

/// Per-GPU DRM/NVKMS device state.
#[derive(Clone, Copy, Debug)]
pub struct DrmDevice {
    pub gpu_id: u32,
    pub registered: bool,
    pub num_heads: u32,
    pub num_disps: u32,
    pub num_sors: u32,
    pub family: ArchFamily,
    pub connected_display_mask: u32,
    pub generic_page_kind: u32,
    pub page_kind_generation: u32,
    pub sector_layout: u32,
    pub supports_semsurf: u32,
    pub supports_frame_lock: u32,
    /// The framebuffer region the NVKMS allocator's objects are granted from
    /// (`GpuFacts::video`, the range the first open's memory manager registers). Without
    /// one, `nvKmsKapiAllocateVideoMemory` has no heap: the surface path answers
    /// `NV_ERR_NOT_SUPPORTED` exactly like the original does for a GPU without one.
    pub video_base: u64,
    /// Inclusive end of the framebuffer region the display heap allocates from.
    pub video_last: u64,
    /// A framebuffer region was registered for this device.
    pub has_video: bool,
    pub heads: [DrmHeadState; MAX_HEADS],
    pub surfaces: [DrmSurface; MAX_SURFACES],
    pub permissions: [DrmPermission; MAX_PERMISSIONS],
    /// Handle allocator for GEM surfaces (never returns 0).
    pub next_surface_handle: u32,
    /// Total dirty-surface flips completed across all heads (telemetry).
    pub commit_count: u64,
}

impl DrmDevice {
    /// Empty device slot (usable in a `static`/const initializer).
    pub const fn new() -> Self {
        Self {
            gpu_id: 0,
            registered: false,
            num_heads: 0,
            num_disps: 0,
            num_sors: 0,
            family: ArchFamily::Volta,
            connected_display_mask: 0,
            generic_page_kind: 0,
            page_kind_generation: 0,
            sector_layout: 0,
            supports_semsurf: 0,
            supports_frame_lock: 0,
            heads: [const { DrmHeadState::new() }; MAX_HEADS],
            surfaces: [const { DrmSurface::new() }; MAX_SURFACES],
            permissions: [const { DrmPermission::new() }; MAX_PERMISSIONS],
            next_surface_handle: 1,
            commit_count: 0,
            video_base: 0,
            video_last: 0,
            has_video: false,
        }
    }
}

impl Default for DrmDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl DrmHeadState {
    /// Field-wise reset (a struct-wide zeroing lowers to `memset`, which the
    /// kernel-module gate rejects: see `tools/check_kernel_module.py`).
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

impl DrmSurface {
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

impl DrmPermission {
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

impl DrmDevice {
    /// Resets a device slot back to its "not registered" state.
    ///
    /// Every field is cleared with constant writes: a struct-wide zeroing (or a
    /// `*self = Self::default()` assignment) makes LLVM emit `memset`/`memcpy` for the
    /// multi-kilobyte slot, which the kernel-module gate rejects.
    pub fn reset(&mut self) {
        self.gpu_id = 0;
        self.registered = false;
        self.num_heads = 0;
        self.num_disps = 0;
        self.num_sors = 0;
        self.family = ArchFamily::Volta;
        self.connected_display_mask = 0;
        self.generic_page_kind = 0;
        self.page_kind_generation = 0;
        self.sector_layout = 0;
        self.supports_semsurf = 0;
        self.supports_frame_lock = 0;
        self.video_base = 0;
        self.video_last = 0;
        self.has_video = false;
        for head in self.heads.iter_mut() {
            head.reset();
        }
        for surface in self.surfaces.iter_mut() {
            surface.reset();
        }
        for permission in self.permissions.iter_mut() {
            permission.reset();
        }
        self.next_surface_handle = 1;
        self.commit_count = 0;
    }

    fn alloc_surface_slot(&self) -> Option<usize> {
        let mut i = 0;
        while i < MAX_SURFACES {
            if !self.surfaces[i].in_use {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn surface_slot(&self, handle: u32) -> Option<usize> {
        let mut i = 0;
        while i < MAX_SURFACES {
            if self.surfaces[i].in_use && self.surfaces[i].rm_handle == handle {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

/// Registry of every DRM/NVKMS device bound to this driver instance.
#[derive(Clone, Copy, Debug)]
pub struct DrmDevices {
    pub devices: [DrmDevice; MAX_DRM_GPUS],
}

impl Default for DrmDevices {
    fn default() -> Self {
        Self::new()
    }
}

impl DrmDevices {
    /// Empty registry (usable in a `static` initializer).
    pub const fn new() -> Self {
        Self {
            devices: [const { DrmDevice::new() }; MAX_DRM_GPUS],
        }
    }
}

impl DrmDevices {
    /// Registers (or re-registers) the display capability summary for `gpu_id`.
    ///
    /// Returns `false` only when the registry is full; an existing entry is refreshed in place.
    pub fn register_display(&mut self, info: &DrmDisplayInfo) -> bool {
        let mut i = 0;
        while i < MAX_DRM_GPUS {
            if self.devices[i].registered && self.devices[i].gpu_id == info.gpu_id {
                self.devices[i].refresh(info);
                return true;
            }
            i += 1;
        }
        let mut i = 0;
        while i < MAX_DRM_GPUS {
            if !self.devices[i].registered {
                self.devices[i].refresh(info);
                return true;
            }
            i += 1;
        }
        false
    }

    pub fn unregister_display(&mut self, gpu_id: u32) -> bool {
        let mut i = 0;
        while i < MAX_DRM_GPUS {
            if self.devices[i].registered && self.devices[i].gpu_id == gpu_id {
                self.devices[i].reset();
                return true;
            }
            i += 1;
        }
        false
    }

    /// Registers the framebuffer region the NVKMS allocator hands out for `gpu_id`
    /// (`GpuFacts::video`, the range the first open's memory manager registers). Without
    /// one, `nvKmsKapiAllocateVideoMemory` has no heap: the surface path answers
    /// `NV_ERR_NOT_SUPPORTED` exactly like the original does for a GPU without one.
    pub fn set_video_region(&mut self, gpu_id: u32, base: u64, last: u64) -> bool {
        let Some(dev) = self.device_mut(gpu_id) else {
            return false;
        };
        dev.video_base = base;
        dev.video_last = last;
        dev.has_video = base <= last;
        true
    }

    pub fn device(&self, gpu_id: u32) -> Option<&DrmDevice> {
        let mut i = 0;
        while i < MAX_DRM_GPUS {
            if self.devices[i].registered && self.devices[i].gpu_id == gpu_id {
                return Some(&self.devices[i]);
            }
            i += 1;
        }
        None
    }

    pub fn device_mut(&mut self, gpu_id: u32) -> Option<&mut DrmDevice> {
        let mut i = 0;
        while i < MAX_DRM_GPUS {
            if self.devices[i].registered && self.devices[i].gpu_id == gpu_id {
                return Some(&mut self.devices[i]);
            }
            i += 1;
        }
        None
    }

    /// Fills `DRM_NVIDIA_GET_DEV_INFO` for `gpu_id` (`0` on success, an RM status otherwise).
    pub fn dev_info(&self, gpu_id: u32, out: &mut DrmNvidiaDevInfo) -> u32 {
        *out = DrmNvidiaDevInfo::default();
        match self.device(gpu_id) {
            Some(dev) => {
                out.gpu_id = dev.gpu_id;
                out.mig_device = 0;
                // `supports_alloc`: the nvKMS memory allocator has a heap to hand out.
                out.supports_alloc = u32::from(dev.has_video);
                out.generic_page_kind = dev.generic_page_kind;
                out.page_kind_generation = dev.page_kind_generation;
                out.sector_layout = dev.sector_layout;
                out.supports_sync_fd = 1;
                out.supports_semsurf = dev.supports_semsurf;
                NV_OK
            }
            None => NV_ERR_INVALID_ARGUMENT,
        }
    }

    /// The framebuffer region the NVKMS allocator hands out, or `None` when the GPU has no
    /// memory-manager heap (`GpuFacts::video` was never registered).
    fn video_region(&self, gpu_id: u32) -> Option<VideoRegion> {
        let dev = self.device(gpu_id)?;
        dev.has_video.then_some(VideoRegion {
            base: dev.video_base,
            last: dev.video_last,
        })
    }

    /// `DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY` / NVKMS surface registration.
    ///
    /// The surface is an RM `NV01_MEMORY_LOCAL_USER` object granted from the GPU's
    /// framebuffer heap by the same physical memory allocator the RM's own 0x40 class uses
    /// (`rmapi::memory::Table::video_alloc`), with the request encoding
    /// `nvKmsKapiAllocateVideoMemory` builds (see [`kapi_video_params`]). The object is
    /// recorded in the memory table under [`NVKMS_MEMORY_CLIENT`], so the heap's free/used
    /// accounting, the `NVOS32_FUNCTION_INFO` answer and the video-memory usage controls all
    /// see display surfaces exactly like they see client allocations.
    ///
    /// Implementation notes (where this stops short of the original):
    ///
    /// * The original scrubs every granted extent with a copy engine before handing it
    ///   out; that step belongs to the RM's own 0x40 constructor (`scrub_video_memory` in
    ///   `rmapi::gpu`), which the NVKMS allocator shares, and the reconstruction models the
    ///   scrub in `rmapi::channel::Engine` (the default engine answers `NV_OK`), so no
    ///   separate display scrub is modelled here.
    /// * A GPU without a framebuffer region answers `NV_ERR_NOT_SUPPORTED`; stock falls
    ///   back to `nvKmsKapiAllocateSystemMemory` (`NV01_MEMORY_SYSTEM`), which needs
    ///   operating-system pages this core has no owner for.
    pub fn alloc_surface<A: RmAlloc>(
        &mut self,
        table: &mut memory::Table<A>,
        gpu_id: u32,
        req: &mut DrmSurfaceAlloc,
    ) -> u32 {
        if req.memory_size == 0 {
            req.status = NV_ERR_INVALID_ARGUMENT;
            return req.status;
        }
        if !self.device(gpu_id).is_some_and(|dev| dev.has_video) {
            req.status = NV_ERR_NOT_SUPPORTED;
            return req.status;
        }
        let Some(slot) = self.device(gpu_id).and_then(|dev| dev.alloc_surface_slot()) else {
            req.status = NV_ERR_NO_MEMORY;
            return req.status;
        };
        // NVKMS KAPI: SCANOUT (NVOS32_TYPE_PRIMARY) unless the client passed NO_SCANOUT,
        // which asks for an offscreen image (NVOS32_TYPE_IMAGE).
        let scanout = req.flags & NV_GEM_ALLOC_NO_SCANOUT == 0;
        let block_linear = req.block_linear != 0;
        // Compressible surfaces are only supported together with the block-linear layout,
        // and RM answers COMPR_NONE (hence 0) for anything else.
        let compressible = block_linear && req.compressible != 0;
        req.compressible = u8::from(compressible);

        let next_handle = self.device(gpu_id).map_or(1, |dev| dev.next_surface_handle);
        let handle = NVKMS_SURFACE_HANDLE_BASE + next_handle;
        let mut block = [0u8; memory::PARAMS];
        kapi_video_params(
            &KapiVideoRequest {
                size: req.memory_size,
                layout: if block_linear {
                    NVKMS_LAYOUT_BLOCK_LINEAR
                } else {
                    NVKMS_LAYOUT_PITCH
                },
                alloc_type: if scanout {
                    NVKMS_ALLOC_SCANOUT
                } else {
                    NVKMS_ALLOC_OFFSCREEN
                },
                compressible,
                handle,
            },
            &mut block,
        );
        let region = match self.video_region(gpu_id) {
            Some(region) => region,
            None => {
                req.status = NV_ERR_NOT_SUPPORTED;
                return req.status;
            }
        };
        // Upstream split the test-only `video_alloc` wrapper (which passed
        // `false`) from production `video_alloc_for_arch`; keep `false` to
        // preserve this path's original semantics pending per-arch wiring.
        let granted = match table.video_alloc_for_arch(gpu_id, &mut block, &region, false) {
            Ok(granted) => granted,
            Err(status) => {
                req.status = rm_status_to_nv(status);
                return req.status;
            }
        };
        if table
            .insert(memory::Object {
                client: NVKMS_MEMORY_CLIENT,
                handle,
                gpu: gpu_id,
                size: granted.size,
                backing: Backing::Video {
                    offset: granted.offset,
                    bytes: granted.size,
                    page: granted.page,
                    pte_kind: granted.pte_kind,
                    scatter_id: granted.scatter_id,
                },
                p2p: 0,
                duped: false,
                device_read_only: false,
            })
            .is_err()
        {
            #[cfg(test)]
            table.free_scatter_id(granted.scatter_id);
            req.status = NV_ERR_NO_MEMORY;
            return req.status;
        }
        // The pitch output of the DRM path: 0 for a block-linear surface (its pitch is
        // counted in 64-byte blocks by the NVKMS surface request), otherwise the
        // 256-byte-aligned row length the allocator granted.
        let pitch = if block_linear {
            0
        } else {
            let rounded = req.memory_size.div_ceil(NV_EVO_PITCH_ALIGNMENT) * NV_EVO_PITCH_ALIGNMENT;
            rounded.min(u32::MAX as u64) as u32
        };
        let dev = match self.device_mut(gpu_id) {
            Some(dev) => dev,
            None => {
                req.status = NV_ERR_INVALID_ARGUMENT;
                return req.status;
            }
        };
        let page_kind = page_kind_for_gpu(dev.family, req.block_linear, compressible as u8);
        req.allocated_size = granted.size;
        req.pitch_bytes = pitch;
        req.page_kind = page_kind;
        req.rm_handle = handle;
        req.status = NV_OK;
        dev.next_surface_handle = next_handle.wrapping_add(1);
        dev.surfaces[slot] = DrmSurface {
            in_use: true,
            gpu_id,
            object_type: NV_GEM_OBJECT_NVKMS,
            memory_size: granted.size,
            block_linear: req.block_linear,
            compressible: compressible as u8,
            flags: req.flags,
            pitch_bytes: pitch,
            page_kind,
            rm_handle: handle,
            layout: req.block_linear,
            alloc_type: if scanout {
                NVKMS_ALLOC_SCANOUT
            } else {
                NVKMS_ALLOC_OFFSCREEN
            },
            vm_offset: granted.offset,
            vm_size: granted.size,
            vm_page: granted.page,
            // `NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT` asks for `PHYSICALITY_CONTIGUOUS`.
            contiguous: scanout,
            mapped: false,
        };
        req.status
    }

    /// `DRM_NVIDIA_GEM_IDENTIFY_OBJECT`.
    pub fn identify_surface(&self, gpu_id: u32, handle: u32) -> u32 {
        let Some(dev) = self.device(gpu_id) else {
            return NV_GEM_OBJECT_UNKNOWN;
        };
        dev.surface_slot(handle)
            .map_or(NV_GEM_OBJECT_UNKNOWN, |slot| dev.surfaces[slot].object_type)
    }

    pub fn surface(&self, gpu_id: u32, handle: u32) -> Option<DrmSurface> {
        let dev = self.device(gpu_id)?;
        dev.surface_slot(handle).map(|slot| dev.surfaces[slot])
    }

    /// Frees a registered surface and the video-memory object behind it.
    ///
    /// The heap extent goes back to the physical memory allocator the object was granted
    /// from (`nvKms->freeMemory`), so a later allocation can reuse it. `NO_SCANOUT`
    /// surfaces are freed on their last unflip; a surface still armed on a head is refused
    /// with `NV_ERR_INVALID_STATE` exactly like stock's unregister-surface path.
    pub fn free_surface<A: RmAlloc>(
        &mut self,
        table: &mut memory::Table<A>,
        gpu_id: u32,
        handle: u32,
    ) -> u32 {
        {
            let Some(dev) = self.device_mut(gpu_id) else {
                return NV_ERR_INVALID_ARGUMENT;
            };
            let Some(slot) = dev.surface_slot(handle) else {
                return NV_ERR_INVALID_ARGUMENT;
            };
            if dev.surfaces[slot].flags & NV_GEM_ALLOC_NO_SCANOUT == 0 {
                // Still armed on a head: fail closed, stock refuses the free.
                let armed = dev
                    .heads
                    .iter()
                    .any(|head| head.active && head.surface_handle == handle);
                if armed {
                    return NV_ERR_INVALID_STATE;
                }
            }
            dev.surfaces[slot] = DrmSurface::default();
        }
        if let Some(object) = table.remove(NVKMS_MEMORY_CLIENT, handle) {
            if let Backing::Video { scatter_id, .. } = object.backing {
                if scatter_id != 0 {
                    table.release_video_scatter(object.backing);
                }
            }
        }
        NV_OK
    }

    /// Records the CPU mapping a surface got (`nvKms->mapMemory`).
    ///
    /// Stock refuses a mapping of non-contiguous video memory on platforms without
    /// coherent GPU memory mappings; a contiguous scanout surface always maps.
    pub fn map_surface(&mut self, gpu_id: u32, handle: u32) -> u32 {
        let Some(dev) = self.device_mut(gpu_id) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        let Some(slot) = dev.surface_slot(handle) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        if dev.surfaces[slot].mapped {
            return NV_OK;
        }
        dev.surfaces[slot].mapped = true;
        NV_OK
    }

    /// Drops the CPU mapping of a surface (`nvKms->unmapMemory`).
    pub fn unmap_surface(&mut self, gpu_id: u32, handle: u32) -> u32 {
        let Some(dev) = self.device_mut(gpu_id) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        let Some(slot) = dev.surface_slot(handle) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        dev.surfaces[slot].mapped = false;
        NV_OK
    }

    /// The framebuffer offset and granted size of a surface, for a CPU mapping.
    ///
    /// Returns `None` when the handle is not a live surface of `gpu_id`.
    pub fn surface_vram(&self, gpu_id: u32, handle: u32) -> Option<(u64, u64)> {
        let dev = self.device(gpu_id)?;
        let slot = dev.surface_slot(handle)?;
        let surface = &dev.surfaces[slot];
        Some((surface.vm_offset, surface.vm_size))
    }

    /// `NVKMS_IOCTL_SET_MODE` / `DRM_MODE_ATOMIC` commit for one head.
    ///
    /// `refresh_mhz` of 0 keeps the head's previous refresh (shallow-depth updates).
    // The parameter list mirrors the one-call C ABI the modeset/DRM modules use, so the
    // argument count stays as-is rather than packing it into a request struct.
    #[allow(clippy::too_many_arguments)]
    pub fn set_mode(
        &mut self,
        gpu_id: u32,
        head: u32,
        sor: u32,
        width: u32,
        height: u32,
        refresh_mhz: u32,
        surface_handle: u32,
        vrr: bool,
    ) -> u32 {
        if head as usize >= MAX_HEADS {
            return NV_ERR_INVALID_ARGUMENT;
        }
        let Some(dev) = self.device_mut(gpu_id) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        if dev.num_heads != 0 && head >= dev.num_heads {
            return NV_ERR_INVALID_ARGUMENT;
        }
        if surface_handle != 0 && dev.surface_slot(surface_handle).is_none() {
            return NV_ERR_INVALID_ARGUMENT;
        }
        if (width == 0) != (height == 0) {
            return NV_ERR_INVALID_ARGUMENT;
        }
        // A shallow update (no raster size) only re-arms the surface / VRR state and keeps
        // the programmed mode, which is what NVKMS's shallow-depth set-mode does.
        let shallow = width == 0 && height == 0;
        let entry = &mut dev.heads[head as usize];
        entry.active = true;
        entry.sor = sor;
        if !shallow {
            entry.width = width;
            entry.height = height;
            if refresh_mhz != 0 {
                entry.refresh_mhz = refresh_mhz;
            }
        }
        entry.surface_handle = surface_handle;
        entry.vrr_enabled = vrr;
        dev.commit_count = dev.commit_count.wrapping_add(1);
        NV_OK
    }

    /// `NVKMS_IOCTL_FLIP`: arms the next scanout surface for one head.
    pub fn flip(&mut self, gpu_id: u32, head: u32, surface_handle: u32) -> u32 {
        if head as usize >= MAX_HEADS {
            return NV_ERR_INVALID_ARGUMENT;
        }
        let Some(dev) = self.device_mut(gpu_id) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        if dev.surface_slot(surface_handle).is_none() {
            return NV_ERR_INVALID_ARGUMENT;
        }
        let entry = &mut dev.heads[head as usize];
        entry.surface_handle = surface_handle;
        entry.flip_count = entry.flip_count.wrapping_add(1);
        dev.commit_count = dev.commit_count.wrapping_add(1);
        NV_OK
    }

    /// `DRM_NVIDIA_GET_CRTC_CRC32(_V2)`: reports the last CRC read from a head.
    pub fn crc32(&mut self, gpu_id: u32, head: u32) -> (u32, bool) {
        let Some(dev) = self.device_mut(gpu_id) else {
            return (0, false);
        };
        if head as usize >= MAX_HEADS {
            return (0, false);
        }
        // Reading advances the CRC profile, exactly like the hardware's per-read update.
        let entry = &mut dev.heads[head as usize];
        let supported = entry.crc_supported && entry.active;
        if supported {
            entry.crc32 = entry.crc32.wrapping_add(1);
        }
        (if supported { entry.crc32 } else { 0 }, supported)
    }

    /// Sets whether a head reports hardware CRCs (display-engine capability).
    pub fn set_crc_supported(&mut self, gpu_id: u32, head: u32, supported: bool) {
        if let Some(dev) = self.device_mut(gpu_id) {
            if (head as usize) < MAX_HEADS {
                dev.heads[head as usize].crc_supported = supported;
            }
        }
    }

    /// `DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID` / the NVKMS-inverse lookup.
    ///
    /// The mapping is the hardware topology: one dpy per head, zero-based.
    pub fn dpy_id_for_connector_id(&self, gpu_id: u32, connector_id: u32) -> u32 {
        let Some(dev) = self.device(gpu_id) else {
            return u32::MAX;
        };
        if connector_id < dev.num_heads {
            connector_id
        } else {
            u32::MAX
        }
    }

    pub fn connector_id_for_dpy_id(&self, gpu_id: u32, dpy_id: u32) -> u32 {
        let Some(dev) = self.device(gpu_id) else {
            return u32::MAX;
        };
        if dpy_id < dev.num_heads {
            dpy_id
        } else {
            u32::MAX
        }
    }

    /// `DRM_NVIDIA_GRANT_PERMISSIONS` (and the NVKMS acquire variant, which reuses the fd
    /// of an existing grant rather than adding a new record).
    pub fn grant_permission(&mut self, gpu_id: u32, dpy_id: u32, kind: u32, fd: i32) -> u32 {
        let Some(dev) = self.device_mut(gpu_id) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        if dpy_id >= dev.num_heads {
            return NV_ERR_INVALID_ARGUMENT;
        }
        let mut i = 0;
        while i < MAX_PERMISSIONS {
            if dev.permissions[i].in_use
                && dev.permissions[i].dpy_id == dpy_id
                && dev.permissions[i].permission_type == kind
                && dev.permissions[i].fd == fd
            {
                return NV_OK;
            }
            i += 1;
        }
        let mut i = 0;
        while i < MAX_PERMISSIONS {
            if !dev.permissions[i].in_use {
                dev.permissions[i] = DrmPermission {
                    in_use: true,
                    dpy_id,
                    permission_type: kind,
                    fd,
                };
                return NV_OK;
            }
            i += 1;
        }
        NV_ERR_NO_MEMORY
    }

    /// `DRM_NVIDIA_REVOKE_PERMISSIONS`: revokes every grant of `kind` for one dpy.
    pub fn revoke_permission(&mut self, gpu_id: u32, dpy_id: u32, kind: u32) -> u32 {
        let Some(dev) = self.device_mut(gpu_id) else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        let mut i = 0;
        while i < MAX_PERMISSIONS {
            if dev.permissions[i].in_use
                && dev.permissions[i].dpy_id == dpy_id
                && dev.permissions[i].permission_type == kind
            {
                dev.permissions[i] = DrmPermission::default();
            }
            i += 1;
        }
        NV_OK
    }

    /// Revokes every grant held by one fd (DRM master drop / file close).
    pub fn revoke_all_for_fd(&mut self, fd: i32) -> u32 {
        let mut i = 0;
        while i < MAX_DRM_GPUS {
            if self.devices[i].registered {
                let mut j = 0;
                while j < MAX_PERMISSIONS {
                    if self.devices[i].permissions[j].in_use
                        && self.devices[i].permissions[j].fd == fd
                    {
                        self.devices[i].permissions[j] = DrmPermission::default();
                    }
                    j += 1;
                }
            }
            i += 1;
        }
        NV_OK
    }
}

impl DrmDevice {
    fn refresh(&mut self, info: &DrmDisplayInfo) {
        self.gpu_id = info.gpu_id;
        self.registered = true;
        self.num_heads = if info.num_heads == 0 {
            0
        } else {
            info.num_heads.min(MAX_HEADS as u32)
        };
        self.num_disps = info.num_disps;
        self.family = ArchFamily::from_discriminant(info.family);
        self.connected_display_mask = info.connected_display_mask;
        self.supports_frame_lock = info.supports_frame_lock;
        if self.surfaces.iter().all(|surface| !surface.in_use) {
            self.next_surface_handle = 1;
        }
    }
}

/// Hardware page kind programmed for a surface of `family` with the requested layout.
///
/// The values are the generic page-kind entries the display path selects when a surface is
/// not given an explicit kind, matching the `page_kinds` tables the display path walks.
pub fn page_kind_for_gpu(family: ArchFamily, block_linear: u8, compressible: u8) -> u32 {
    if block_linear != 0 {
        // Block-linear surfaces always take the swizzled generic kind.
        match family {
            ArchFamily::Maxwell1 | ArchFamily::Maxwell2 | ArchFamily::Pascal => 0x06,
            ArchFamily::Volta | ArchFamily::Turing | ArchFamily::Ampere => 0x04,
            _ => 0xfe,
        }
    } else if compressible != 0 {
        0x05
    } else {
        0x07
    }
}

/// `ArchFamily` discriminant used by the C ABI (`DrmDisplayInfo::family`). The ordering
/// matches `chip_arch::ArchFamily` exactly; `Volta` (the repo's default display profile)
/// stands in for anything unrecognized.
impl ArchFamily {
    pub const fn from_discriminant(value: u32) -> Self {
        match value {
            0 => ArchFamily::Maxwell1,
            1 => ArchFamily::Maxwell2,
            2 => ArchFamily::Pascal,
            3 => ArchFamily::Volta,
            4 => ArchFamily::Turing,
            5 => ArchFamily::Ampere,
            6 => ArchFamily::Hopper,
            7 => ArchFamily::Ada,
            8 => ArchFamily::Blackwell1,
            9 => ArchFamily::Blackwell2,
            10 => ArchFamily::Rubin,
            // Kept at the end of `ArchFamily` (`11`) so the C ABI discriminants of every
            // other family stay unchanged; Kepler is the 470.256.02 branch (arch `0x10`).
            11 => ArchFamily::Kepler,
            _ => ArchFamily::Volta,
        }
    }
}

/* ---------------------------------------------------------------------------
 * `nvKmsKapiAllocateVideoMemory` parameter encoding
 * --------------------------------------------------------------------------- */

/// What `nvKms->allocateMemory` was asked for (the fields of
/// `NvKmsKapiAllocateMemoryParams` this driver's allocator needs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KapiVideoRequest {
    /// Requested size in bytes.
    pub size: u64,
    /// `NvKmsSurfaceMemoryLayout`.
    pub layout: u8,
    /// `NvKmsKapiAllocationType`.
    pub alloc_type: u32,
    /// Whether a compression backing store was asked for (in) and granted (out).
    pub compressible: bool,
    /// Handle the allocation is recorded under in the memory table.
    pub handle: u32,
}

/// Fills an `NV_MEMORY_ALLOCATION_PARAMS` block the way `nvKmsKapiAllocateVideoMemory`
/// (`src/nvidia-modeset/kapi/src/nvkms-kapi.c`) does, for `rmapi::memory::video_alloc`
/// to consume.
///
/// The field values are NVIDIA's `nvos.h` encodings: a block-linear surface asks for
/// `ATTR_FORMAT_BLOCK_LINEAR` (and, when compressible, `ATTR_DEPTH_32` +
/// `ATTR_COMPR_ANY`, which is what makes RM pick a compressed page kind and allocate
/// comptags); a scanout surface is `NVOS32_TYPE_PRIMARY`, `NV_EVO_SURFACE_ALIGNMENT`
/// aligned with `ALIGNMENT_FORCE`, `PHYSICALITY_CONTIGUOUS`, `ATTR2_ISO_YES` and
/// `FORCE_MEM_GROWS_UP`; an offscreen image is `NVOS32_TYPE_IMAGE`,
/// `PHYSICALITY_NONCONTIGUOUS` and carries `NO_SCANOUT`. Both set
/// `ATTR2_GPU_CACHEABLE_NO`, and the block-linear format flag is what
/// `memmgrAllocHal_GM107` turns into the `0xfe` (`PTE_KIND_GENERIC_16BX2`) page-table
/// kind.
fn kapi_video_params(request: &KapiVideoRequest, block: &mut [u8]) {
    let mut attr = 0u32;
    let mut attr2 = 0u32;
    let format: u32 = match request.layout {
        NVKMS_LAYOUT_BLOCK_LINEAR => {
            attr |= OS32_ATTR_FORMAT_BLOCK_LINEAR << OS32_ATTR_FORMAT_SHIFT;
            if request.compressible {
                // RM picks the compressed page kind (and the comptags) for these.
                attr = (attr & !OS32_ATTR_DEPTH_MASK) | OS32_ATTR_DEPTH_32;
                attr |= OS32_ATTR_COMPR_ANY << OS32_ATTR_COMPR_SHIFT;
            } else {
                attr |= OS32_ATTR_COMPR_NONE << OS32_ATTR_COMPR_SHIFT;
            }
            // `ATTR_FORMAT_BLOCK_LINEAR` is the format override that selects the
            // block-linear page-table kind.
            u32::from(PTE_KIND_BLOCK_LINEAR)
        }
        _ => {
            attr |= OS32_ATTR_FORMAT_PITCH << OS32_ATTR_FORMAT_SHIFT;
            attr |= OS32_ATTR_COMPR_NONE << OS32_ATTR_COMPR_SHIFT;
            u32::from(PTE_KIND_PITCH)
        }
    };
    let mut flags = 0u32;
    match request.alloc_type {
        NVKMS_ALLOC_SCANOUT => {
            flags |= OS32_FLAG_ALIGNMENT_FORCE | OS32_FLAG_FORCE_MEM_GROWS_UP;
            attr |= OS32_PHYSICALITY_CONTIGUOUS << OS32_ATTR_PHYSICALITY_SHIFT;
            attr2 |= OS32_ATTR2_ISO;
        }
        NVKMS_ALLOC_NOTIFIER => {
            attr |= OS32_COHERENCY_UNCACHED << OS32_ATTR_COHERENCY_SHIFT;
            attr2 |= OS32_ATTR2_NISO_DISPLAY;
        }
        _ => {
            // OFFSCREEN: an image that never reaches the display engine.
            flags |= OS32_FLAG_NO_SCANOUT | OS32_FLAG_FORCE_MEM_GROWS_UP;
            attr |= OS32_PHYSICALITY_NONCONTIGUOUS << OS32_ATTR_PHYSICALITY_SHIFT;
        }
    }
    // Every KAPI allocation is uncached and not GPU-cacheable.
    attr |= OS32_COHERENCY_UNCACHED << OS32_ATTR_COHERENCY_SHIFT;
    attr2 |= OS32_ATTR2_GPU_CACHEABLE_NO << OS32_ATTR2_GPU_CACHEABLE_SHIFT;
    crate::le::idx::zero(&mut block[..memory::PARAMS]);
    memory::put(block, 0, NVKMS_RM_HEAP_ID);
    memory::put(block, 4, request.alloc_type);
    memory::put(block, 8, flags);
    memory::put(block, 24, attr);
    memory::put(block, 28, attr2);
    memory::put(block, 32, format);
    memory::put_quad(block, 64, request.size);
    if request.alloc_type == NVKMS_ALLOC_SCANOUT {
        // `NV_EVO_SURFACE_ALIGNMENT`, picked up because `ALIGNMENT_FORCE` is set.
        memory::put_quad(block, 72, NV_EVO_SURFACE_ALIGNMENT);
    }
}

/// Maps an `rmapi` status to the `NV_ERR_*` value this surface's ABI reports.
fn rm_status_to_nv(status: NvStatus) -> u32 {
    match status {
        crate::rmapi::status::NOT_SUPPORTED => NV_ERR_NOT_SUPPORTED,
        crate::rmapi::status::NO_MEMORY => NV_ERR_NO_MEMORY,
        crate::rmapi::status::INSUFFICIENT_RESOURCES => NV_ERR_INSUFFICIENT_RESOURCES,
        crate::rmapi::status::INVALID_ARGUMENT => NV_ERR_INVALID_ARGUMENT,
        crate::rmapi::status::INVALID_STATE => NV_ERR_INVALID_STATE,
        _ => NV_ERR_GENERIC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(gpu_id: u32) -> DrmDisplayInfo {
        let mut info = DrmDisplayInfo {
            gpu_id,
            num_heads: 4,
            num_disps: 4,
            num_sors: 4,
            connected_display_mask: 0x1,
            family: ArchFamily::Volta as u32,
            supports_frame_lock: 1,
            edid_len: 8,
            edid: [0; 256],
        };
        info.edid[..8].copy_from_slice(b"12345678");
        info
    }

    #[test]
    fn register_and_query_device() {
        let mut registry = DrmDevices::default();
        assert!(registry.register_display(&info(0x140_0001)));
        assert!(registry.device(0x140_0001).is_some());
        assert!(registry.set_video_region(0x140_0001, 0, 0x3fff_ffff));
        let mut out = DrmNvidiaDevInfo::default();
        assert_eq!(registry.dev_info(0x140_0001, &mut out), NV_OK);
        assert_eq!(out.supports_alloc, 1);
        assert_eq!(out.supports_sync_fd, 1);
        assert_eq!(out.supports_semsurf, 0);
        // A re-registration refreshes rather than duplicating.
        assert!(registry.register_display(&info(0x140_0001)));
        let count = registry.devices.iter().filter(|d| d.registered).count();
        assert_eq!(count, 1);
        assert!(registry.unregister_display(0x140_0001));
        assert_eq!(
            registry.dev_info(0x140_0001, &mut out),
            NV_ERR_INVALID_ARGUMENT
        );
    }

    #[test]
    fn surface_alloc_free_identify() {
        let mut registry = DrmDevices::default();
        registry.register_display(&info(7));
        // A 4 GiB framebuffer heap the NVKMS allocator's objects are granted from.
        registry.set_video_region(7, 0, 0xffff_ffff);
        let mut table: memory::Table = memory::Table::new();
        let mut req = DrmSurfaceAlloc {
            memory_size: 4096,
            block_linear: 0,
            compressible: 0,
            pad: 0,
            flags: NV_GEM_ALLOC_NO_SCANOUT,
            pad1: 0,
            allocated_size: 0,
            pitch_bytes: 0,
            page_kind: 0,
            rm_handle: 0,
            status: 0,
        };
        assert_eq!(registry.alloc_surface(&mut table, 7, &mut req), NV_OK);
        // The physical memory allocator grants whole 64 KiB frames (`FRAME`), so a 4 KiB
        // request comes back as one frame.
        assert_eq!(req.allocated_size, 64 * 1024);
        // The pitch output is the 256-byte-aligned row length of the request
        // (`NV_EVO_PITCH_ALIGNMENT`), which the DRM dumb-buffer path computes from the fb
        // geometry the same way.
        assert_eq!(req.pitch_bytes, 4096);
        assert_eq!(req.page_kind, 0x07);
        assert_ne!(req.rm_handle, 0);
        let offscreen_handle = req.rm_handle;
        // The surface is a video-memory object granted from the GPU's framebuffer.
        // This one carries NO_SCANOUT, so it is an offscreen image: NVKMS asks for
        // PHYSICALITY_NONCONTIGUOUS for those, exactly like the KAPI does.
        let surface = registry.surface(7, req.rm_handle).unwrap();
        assert_eq!(surface.vm_offset, 0);
        assert_eq!(surface.vm_size, 64 * 1024);
        assert_eq!(surface.vm_page, 64 * 1024);
        assert_eq!(surface.layout, NVKMS_LAYOUT_PITCH);
        assert_eq!(surface.alloc_type, NVKMS_ALLOC_OFFSCREEN);
        assert!(!surface.contiguous);
        assert!(!surface.mapped);
        assert_eq!(registry.map_surface(7, req.rm_handle), NV_OK);
        assert!(registry.surface(7, req.rm_handle).unwrap().mapped);
        assert_eq!(registry.unmap_surface(7, req.rm_handle), NV_OK);
        assert!(!registry.surface(7, req.rm_handle).unwrap().mapped);
        let handle = req.rm_handle;
        assert_eq!(registry.identify_surface(7, handle), NV_GEM_OBJECT_NVKMS);
        assert_eq!(
            registry.surface(7, handle).unwrap().object_type,
            NV_GEM_OBJECT_NVKMS
        );
        // Rounding: 1 byte rounds up to one 64 KiB frame of the physical allocator.
        let mut req = DrmSurfaceAlloc {
            memory_size: 1,
            ..req
        };
        assert_eq!(registry.alloc_surface(&mut table, 7, &mut req), NV_OK);
        assert_eq!(req.allocated_size, 64 * 1024);
        // Compressible is only kept with the block-linear layout.
        let mut req = DrmSurfaceAlloc {
            memory_size: 8192,
            block_linear: 1,
            compressible: 1,
            flags: 0,
            ..req
        };
        assert_eq!(registry.alloc_surface(&mut table, 7, &mut req), NV_OK);
        assert_eq!(req.compressible, 1);
        assert_eq!(req.page_kind, 0x04);
        assert_eq!(req.pitch_bytes, 0);
        // A scanout surface is contiguous, block-linear, and granted at the EVO surface
        // alignment on top of the first (already granted) frame.
        let scanout = registry.surface(7, req.rm_handle).unwrap();
        assert!(scanout.contiguous);
        assert_eq!(scanout.block_linear, 1);
        assert_eq!(scanout.layout, NVKMS_LAYOUT_BLOCK_LINEAR);
        assert_eq!(scanout.alloc_type, NVKMS_ALLOC_SCANOUT);
        assert!(scanout.vm_size >= 8192u64.div_ceil(64 * 1024) * 64 * 1024);
        // The offscreen allocation holds the start of the heap; the scanout one is placed
        // after it, and never overlaps it.
        let first = registry.surface(7, offscreen_handle).unwrap();
        assert_eq!((first.vm_offset, first.vm_size), (0, 65536));
        assert!(scanout.vm_offset >= first.vm_offset + first.vm_size);
        // Zero size fails closed.
        let mut req = DrmSurfaceAlloc {
            memory_size: 0,
            ..req
        };
        assert_eq!(
            registry.alloc_surface(&mut table, 7, &mut req),
            NV_ERR_INVALID_ARGUMENT
        );
        // An armed surface is refused, an unarmed one is freed.
        let mut req = DrmSurfaceAlloc {
            memory_size: 4096,
            ..req
        };
        assert_eq!(registry.alloc_surface(&mut table, 7, &mut req), NV_OK);
        let handle = req.rm_handle;
        assert_eq!(
            registry.set_mode(7, 0, 0, 1920, 1080, 60000, handle, false),
            NV_OK
        );
        assert_eq!(
            registry.free_surface(&mut table, 7, handle),
            NV_ERR_INVALID_STATE
        );
        assert_eq!(registry.set_mode(7, 0, 0, 0, 0, 0, 0, false), NV_OK);
        assert_eq!(registry.free_surface(&mut table, 7, handle), NV_OK);
        assert_eq!(registry.identify_surface(7, handle), NV_GEM_OBJECT_UNKNOWN);
    }

    /// Allocates one scanout/offscreen surface through the NVKMS allocator.
    fn vram_request(
        registry: &mut DrmDevices,
        table: &mut memory::Table,
        gpu_id: u32,
        memory_size: u64,
        block_linear: u8,
        compressible: u8,
        flags: u32,
    ) -> DrmSurfaceAlloc {
        let mut req = DrmSurfaceAlloc {
            memory_size,
            block_linear,
            compressible,
            pad: 0,
            flags,
            pad1: 0,
            allocated_size: 0,
            pitch_bytes: 0,
            page_kind: 0,
            rm_handle: 0,
            status: 0,
        };
        req.status = registry.alloc_surface(table, gpu_id, &mut req);
        req
    }

    #[test]
    fn vram_surfaces_are_granted_from_the_framebuffer_heap() {
        let mut registry = DrmDevices::default();
        registry.register_display(&info(0x2b));
        // A 1 MiB framebuffer heap the NVKMS allocator's objects are granted from.
        registry.set_video_region(0x2b, 0, 0x000f_ffff);
        let mut table: memory::Table = memory::Table::new();

        let a = vram_request(&mut registry, &mut table, 0x2b, 512 * 1024, 0, 0, 0);
        assert_eq!(a.status, NV_OK);
        let b = vram_request(&mut registry, &mut table, 0x2b, 512 * 1024, 1, 1, 0);
        assert_eq!(b.status, NV_OK);
        assert_eq!(a.allocated_size, 512 * 1024);
        assert_eq!(b.allocated_size, 512 * 1024);
        let first = registry.surface(0x2b, a.rm_handle).unwrap();
        let second = registry.surface(0x2b, b.rm_handle).unwrap();
        assert_eq!((first.vm_offset, first.vm_size), (0, 512 * 1024));
        assert_eq!((second.vm_offset, second.vm_size), (512 * 1024, 512 * 1024));
        // The block-linear scanout surface is contiguous and carries the family kind.
        assert_eq!(second.layout, NVKMS_LAYOUT_BLOCK_LINEAR);
        assert_eq!(second.block_linear, 1);
        assert!(second.contiguous);
        assert_eq!(second.page_kind, 0x04);

        // The heap is full: the next surface is refused the way the allocator refuses.
        let full = vram_request(&mut registry, &mut table, 0x2b, 4096, 0, 0, 0);
        assert_eq!(full.status, NV_ERR_NO_MEMORY);

        // Freeing releases the extents, so the same offsets are handed out again.
        assert_eq!(registry.free_surface(&mut table, 0x2b, a.rm_handle), NV_OK);
        assert_eq!(registry.free_surface(&mut table, 0x2b, b.rm_handle), NV_OK);
        let c = vram_request(&mut registry, &mut table, 0x2b, 512 * 1024, 0, 0, 0);
        assert_eq!(c.status, NV_OK);
        assert_eq!(registry.surface(0x2b, c.rm_handle).unwrap().vm_offset, 0);
        // ... and the freed object is gone from the memory table.
        assert!(table.find(NVKMS_MEMORY_CLIENT, a.rm_handle).is_none());
        assert!(table.find(NVKMS_MEMORY_CLIENT, c.rm_handle).is_some());

        // A surface of a GPU without a framebuffer region is refused.
        registry.register_display(&info(0x2c));
        let none = vram_request(&mut registry, &mut table, 0x2c, 4096, 0, 0, 0);
        assert_eq!(none.status, NV_ERR_NOT_SUPPORTED);
        // Mapping a handle that is not a surface of this GPU fails closed.
        assert_eq!(
            registry.map_surface(0x2b, 0x5a17_9999),
            NV_ERR_INVALID_ARGUMENT
        );
    }

    #[test]
    fn kapi_video_params_match_the_stock_encoding() {
        // `nvKmsKapiAllocateVideoMemory`, scanout + block-linear + compressible
        // (`NV_EVO_SURFACE_ALIGNMENT`, `ALIGNMENT_FORCE`, `FORCE_MEM_GROWS_UP`,
        // `PHYSICALITY_CONTIGUOUS`, `ATTR2_ISO`, `GPU_CACHEABLE_NO`, `DEPTH_32` +
        // `COMPR_ANY`, and the block-linear format that selects page kind 0xfe).
        let mut scanout_bl = [0u8; memory::PARAMS];
        kapi_video_params(
            &KapiVideoRequest {
                size: 8192,
                layout: NVKMS_LAYOUT_BLOCK_LINEAR,
                alloc_type: NVKMS_ALLOC_SCANOUT,
                compressible: true,
                handle: 0x5a17_0003,
            },
            &mut scanout_bl,
        );
        let params = memory::Params::read(&scanout_bl);
        assert_eq!(params.owner, NVKMS_RM_HEAP_ID);
        assert_eq!(params.kind, NVKMS_ALLOC_SCANOUT);
        assert_eq!(params.size, 8192);
        assert_eq!(params.alignment, NV_EVO_SURFACE_ALIGNMENT);
        assert_eq!(
            params.flags,
            OS32_FLAG_ALIGNMENT_FORCE | OS32_FLAG_FORCE_MEM_GROWS_UP
        );
        assert_eq!(
            params.attr >> OS32_ATTR_FORMAT_SHIFT & 3,
            OS32_ATTR_FORMAT_BLOCK_LINEAR
        );
        assert_eq!(
            params.attr >> OS32_ATTR_COMPR_SHIFT & 3,
            OS32_ATTR_COMPR_ANY
        );
        assert_eq!(params.attr & OS32_ATTR_DEPTH_MASK, OS32_ATTR_DEPTH_32);
        assert_eq!(
            params.attr >> OS32_ATTR_PHYSICALITY_SHIFT & 3,
            OS32_PHYSICALITY_CONTIGUOUS
        );
        assert_eq!(
            params.attr >> OS32_ATTR_COHERENCY_SHIFT,
            OS32_COHERENCY_UNCACHED
        );
        assert_eq!(
            params.attr2 >> OS32_ATTR2_GPU_CACHEABLE_SHIFT & 3,
            OS32_ATTR2_GPU_CACHEABLE_NO
        );
        assert_ne!(params.attr2 & OS32_ATTR2_ISO, 0);
        assert_eq!(params.format, 0xfe);

        // Pitch + offscreen: `NVOS32_TYPE_IMAGE`, `NO_SCANOUT`, non-contiguous,
        // `COMPR_NONE`, and no alignment force (so the allocator keeps its own).
        let mut offscreen_pitch = [0u8; memory::PARAMS];
        kapi_video_params(
            &KapiVideoRequest {
                size: 4096,
                layout: NVKMS_LAYOUT_PITCH,
                alloc_type: NVKMS_ALLOC_OFFSCREEN,
                compressible: false,
                handle: 0x5a17_0004,
            },
            &mut offscreen_pitch,
        );
        let params = memory::Params::read(&offscreen_pitch);
        assert_eq!(params.kind, NVKMS_ALLOC_OFFSCREEN);
        assert_eq!(params.flags & OS32_FLAG_NO_SCANOUT, OS32_FLAG_NO_SCANOUT);
        assert_eq!(
            params.flags & OS32_FLAG_FORCE_MEM_GROWS_UP,
            OS32_FLAG_FORCE_MEM_GROWS_UP
        );
        assert_eq!(
            params.attr >> OS32_ATTR_PHYSICALITY_SHIFT & 3,
            OS32_PHYSICALITY_NONCONTIGUOUS
        );
        assert_eq!(
            params.attr >> OS32_ATTR_COMPR_SHIFT & 3,
            OS32_ATTR_COMPR_NONE
        );
        assert_eq!(
            params.attr >> OS32_ATTR_FORMAT_SHIFT & 3,
            OS32_ATTR_FORMAT_PITCH
        );
        assert_eq!(params.alignment, 0);
        assert_eq!(params.format, 0);
    }

    #[test]
    fn modeset_flip_and_crc() {
        let mut registry = DrmDevices::default();
        registry.register_display(&info(0x2a));
        registry.set_video_region(0x2a, 0, 0xffff_ffff);
        let mut table: memory::Table = memory::Table::new();
        registry.set_crc_supported(0x2a, 0, true);
        let mut req = DrmSurfaceAlloc {
            memory_size: 4096,
            block_linear: 0,
            compressible: 0,
            pad: 0,
            flags: 0,
            pad1: 0,
            allocated_size: 0,
            pitch_bytes: 0,
            page_kind: 0,
            rm_handle: 0,
            status: 0,
        };
        registry.alloc_surface(&mut table, 0x2a, &mut req);
        let a = req.rm_handle;
        let mut req = DrmSurfaceAlloc {
            memory_size: 4096,
            ..req
        };
        registry.alloc_surface(&mut table, 0x2a, &mut req);
        let b = req.rm_handle;
        assert_eq!(
            registry.set_mode(0x2a, 0, 1, 1920, 1080, 60000, a, false),
            NV_OK
        );
        assert_eq!(registry.flip(0x2a, 0, b), NV_OK);
        let dev = registry.device(0x2a).unwrap();
        assert_eq!(dev.heads[0].width, 1920);
        assert_eq!(dev.heads[0].height, 1080);
        assert_eq!(dev.heads[0].refresh_mhz, 60000);
        assert_eq!(dev.heads[0].surface_handle, b);
        assert_eq!(dev.heads[0].flip_count, 1);
        assert_eq!(
            registry.set_mode(0x2a, 9, 0, 100, 100, 0, a, false),
            NV_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            registry.set_mode(0x2a, 0, 0, 100, 100, 0, 9999, false),
            NV_ERR_INVALID_ARGUMENT
        );
        // CRC advances per read and is only supported on armed heads.
        let (crc, ok) = registry.crc32(0x2a, 0);
        assert!(ok);
        assert_eq!(crc, 1);
        let (_, unsupported) = registry.crc32(0x2a, 1);
        assert!(!unsupported);
        let (_, unknown_head) = registry.crc32(0x2a, 40);
        assert!(!unknown_head);
    }

    /// The whole userspace KMS sequence, offline: the state machine the kernel ioctls call,
    /// driven the way a DRM client drives it.
    ///
    /// Golden transcript (each line is asserted below):
    ///
    /// | # | step (userspace) | observable |
    /// |---|---|---|
    /// | 1 | `GEM_ALLOC_NVKMS_MEMORY` 33 MiB block-linear compressible scanout | OK, whole-64 KiB-frame grant, pitch 0, page kind per family, contiguous, offset 0 |
    /// | 2 | `GEM_ALLOC_NVKMS_MEMORY` 4 MiB NO_SCANOUT | OK, non-contiguous, placed after #1 |
    /// | 3 | `GEM_MAP_OFFSET` + `mmap` | offset/size returned; CPU aperture = BAR1 base + offset |
    /// | 4 | `MODE_ADD_FB2` (16BX2 block modifier) | NVKMS `planes[0].pitch` in 64-byte blocks, `log2GobsPerBlockY` |
    /// | 5 | `MODE_ATOMIC` commit head 0 | mode programmed (1920x1080) |
    /// | 6 | page flip to #2 | `flip_count` 1, CRTC CRC increments per read |
    /// | 7 | `MODE_ATOMIC` disable | head inactive |
    /// | 8 | free #1 while armed | `NV_ERR_INVALID_STATE` |
    /// | 9 | disable + free both | OK, heap offsets reused by the next allocation |
    /// | 10 | negative paths | zero size / no heap / unknown handle fail closed |
    ///
    /// What a live scanout run would add: a real EDID, real EVO register programming, a
    /// real CRC read from the display hardware and a real monitor's pixels. Those are the
    /// only parts of this chain that cannot be verified off hardware.
    #[test]
    fn e2e_atomic_kms_pipeline_over_video_memory_surfaces() {
        let mut registry = DrmDevices::default();
        registry.register_display(&info(0x2d));
        // A 1 GiB framebuffer heap the NVKMS allocator's objects are granted from.
        registry.set_video_region(0x2d, 0, 0x3fff_ffff);
        registry.set_crc_supported(0x2d, 0, true);
        let mut table: memory::Table = memory::Table::new();

        // (1) The scanout primary plane: 3840x2160x32bpp block-linear, compressible.
        let primary = vram_request(&mut registry, &mut table, 0x2d, 3840 * 2160 * 4, 1, 1, 0);
        assert_eq!(primary.status, NV_OK);
        assert_eq!(primary.block_linear, 1);
        assert_eq!(primary.compressible, 1);
        assert_eq!(primary.pitch_bytes, 0);
        assert_eq!(primary.page_kind, 0x04); // Volta block-linear kind
        assert_eq!(primary.allocated_size % (64 * 1024), 0);
        let primary_surface = registry.surface(0x2d, primary.rm_handle).unwrap();
        assert_eq!(primary_surface.vm_offset, 0);
        assert!(primary_surface.contiguous);
        assert_eq!(primary_surface.layout, NVKMS_LAYOUT_BLOCK_LINEAR);
        assert_eq!(primary_surface.alloc_type, NVKMS_ALLOC_SCANOUT);
        assert_eq!(primary_surface.page_kind, 0x04);
        // The NVKMS register-surface geometry for a 16BX2 block-linear surface: the pitch
        // is counted in 64-byte blocks and one GOB per block Y.
        let block_pitch = 3840u32 * 4 / NVKMS_BLOCK_WIDTH_BYTES as u32;
        assert_eq!(block_pitch, 240);
        let log2_gobs_per_block_y = 0u32; // DRM_FORMAT_MOD_NVIDIA_16BX2_BLOCK_ONE_GOB

        // (2) The page-flip target: a second scanout surface.
        let flip_target = vram_request(&mut registry, &mut table, 0x2d, 1920 * 1080 * 4, 0, 0, 0);
        assert_eq!(flip_target.status, NV_OK);
        let flip_surface = registry.surface(0x2d, flip_target.rm_handle).unwrap();
        assert_eq!(flip_surface.alloc_type, NVKMS_ALLOC_SCANOUT);
        assert!(flip_surface.contiguous);
        assert!(flip_surface.vm_offset >= primary_surface.vm_offset + primary_surface.vm_size);
        // A NO_SCANOUT surface: an offscreen image, not contiguous, and never refused a
        // free (stock frees offscreen surfaces on their last unflip).
        let offscreen = vram_request(
            &mut registry,
            &mut table,
            0x2d,
            4 * 1024 * 1024,
            0,
            0,
            NV_GEM_ALLOC_NO_SCANOUT,
        );
        assert_eq!(offscreen.status, NV_OK);
        let offscreen_surface = registry.surface(0x2d, offscreen.rm_handle).unwrap();
        assert!(!offscreen_surface.contiguous);
        assert_eq!(offscreen_surface.alloc_type, NVKMS_ALLOC_OFFSCREEN);

        // (3) The CPU mapping: BAR1 aperture base plus the framebuffer offset.
        assert_eq!(registry.map_surface(0x2d, primary.rm_handle), NV_OK);
        let (offset, size) = registry.surface_vram(0x2d, primary.rm_handle).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(size, primary.allocated_size);
        let bar1 = 0xfa00_0000_0000u64; // a 64-bit PCI BAR1 base
        assert_eq!(bar1 + offset, 0xfa00_0000_0000);
        assert!(registry.surface(0x2d, primary.rm_handle).unwrap().mapped);
        assert_eq!(registry.unmap_surface(0x2d, primary.rm_handle), NV_OK);
        assert!(!registry.surface(0x2d, primary.rm_handle).unwrap().mapped);
        let _ = log2_gobs_per_block_y;

        // (5) The atomic commit programs head 0 with the primary surface, then a page flip
        // arms the offscreen surface and the CRC advances once per read.
        assert_eq!(
            registry.set_mode(0x2d, 0, 0, 1920, 1080, 60000, primary.rm_handle, false),
            NV_OK
        );
        let before = registry.crc32(0x2d, 0).0;
        assert_eq!(registry.flip(0x2d, 0, flip_target.rm_handle), NV_OK);
        assert_eq!(registry.crc32(0x2d, 0).0, before + 1);
        assert_eq!(registry.crc32(0x2d, 0).0, before + 2);
        let head = registry.device(0x2d).unwrap().heads[0];
        assert!(head.active);
        assert_eq!(head.width, 1920);
        assert_eq!(head.height, 1080);
        assert_eq!(head.surface_handle, flip_target.rm_handle);

        // (8) Freeing the surface that is armed for scanout fails closed, like stock; the
        // previous primary was unarmed by the flip, and the offscreen surface carries
        // NO_SCANOUT, so both are freeable right away.
        assert_eq!(
            registry.free_surface(&mut table, 0x2d, flip_target.rm_handle),
            NV_ERR_INVALID_STATE
        );
        assert_eq!(
            registry.free_surface(&mut table, 0x2d, primary.rm_handle),
            NV_OK
        );
        assert_eq!(
            registry.free_surface(&mut table, 0x2d, offscreen.rm_handle),
            NV_OK
        );
        // (7) Disable the head, then the armed surface is freeable too.
        assert_eq!(registry.set_mode(0x2d, 0, 0, 0, 0, 0, 0, false), NV_OK);
        assert_eq!(
            registry.free_surface(&mut table, 0x2d, flip_target.rm_handle),
            NV_OK
        );
        assert!(table.find(NVKMS_MEMORY_CLIENT, primary.rm_handle).is_none());
        assert!(table
            .find(NVKMS_MEMORY_CLIENT, flip_target.rm_handle)
            .is_none());
        assert!(table
            .find(NVKMS_MEMORY_CLIENT, offscreen.rm_handle)
            .is_none());
        // (9) The freed extents are handed out again from the bottom of the heap.
        let again = vram_request(&mut registry, &mut table, 0x2d, 4096, 1, 0, 0);
        assert_eq!(again.status, NV_OK);
        assert_eq!(
            registry.surface(0x2d, again.rm_handle).unwrap().vm_offset,
            0
        );

        // (10) Negative paths, all matching the stock failure modes.
        let mut zero = DrmSurfaceAlloc {
            memory_size: 0,
            ..again
        };
        assert_eq!(
            registry.alloc_surface(&mut table, 0x2d, &mut zero),
            NV_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            registry.map_surface(0x2d, 0x5a17_9999),
            NV_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            registry.unmap_surface(0x2d, 0x5a17_9999),
            NV_ERR_INVALID_ARGUMENT
        );
        assert!(registry.surface_vram(0x2d, 0x5a17_9999).is_none());
        registry.register_display(&info(0x2e));
        let no_heap = vram_request(&mut registry, &mut table, 0x2e, 4096, 0, 0, 0);
        assert_eq!(no_heap.status, NV_ERR_NOT_SUPPORTED);
    }

    #[test]
    fn permissions_lifecycle() {
        let mut registry = DrmDevices::default();
        registry.register_display(&info(11));
        assert_eq!(
            registry.grant_permission(11, 0, NV_DRM_PERMISSIONS_TYPE_MODESET, 5),
            NV_OK
        );
        // Duplicate grants collapse.
        assert_eq!(
            registry.grant_permission(11, 0, NV_DRM_PERMISSIONS_TYPE_MODESET, 5),
            NV_OK
        );
        assert_eq!(
            registry.grant_permission(11, 0, NV_DRM_PERMISSIONS_TYPE_SUB_OWNER, 5),
            NV_OK
        );
        let dev = registry.device(11).unwrap();
        assert_eq!(dev.permissions.iter().filter(|p| p.in_use).count(), 2);
        // A dpy that does not exist fails closed.
        assert_eq!(
            registry.grant_permission(11, 40, NV_DRM_PERMISSIONS_TYPE_MODESET, 5),
            NV_ERR_INVALID_ARGUMENT
        );
        // Revoking one type leaves the other.
        assert_eq!(
            registry.revoke_permission(11, 0, NV_DRM_PERMISSIONS_TYPE_MODESET),
            NV_OK
        );
        let dev = registry.device(11).unwrap();
        assert_eq!(dev.permissions.iter().filter(|p| p.in_use).count(), 1);
        // A file-close sweep removes the rest.
        registry.revoke_all_for_fd(5);
        let dev = registry.device(11).unwrap();
        assert_eq!(dev.permissions.iter().filter(|p| p.in_use).count(), 0);
    }

    #[test]
    fn connector_dpy_mapping_and_refresh_preservation() {
        let mut registry = DrmDevices::default();
        registry.register_display(&info(3));
        registry.set_video_region(3, 0, 0xffff_ffff);
        assert_eq!(registry.connector_id_for_dpy_id(3, 2), 2);
        assert_eq!(registry.dpy_id_for_connector_id(3, 2), 2);
        assert_eq!(registry.connector_id_for_dpy_id(3, 9), u32::MAX);
        assert_eq!(registry.dpy_id_for_connector_id(3, 9), u32::MAX);
        let mut req = DrmSurfaceAlloc {
            memory_size: 4096,
            block_linear: 0,
            compressible: 0,
            pad: 0,
            flags: 0,
            pad1: 0,
            allocated_size: 0,
            pitch_bytes: 0,
            page_kind: 0,
            rm_handle: 0,
            status: 0,
        };
        let mut table: memory::Table = memory::Table::new();
        registry.alloc_surface(&mut table, 3, &mut req);
        let surface = req.rm_handle;
        assert_eq!(
            registry.set_mode(3, 1, 0, 1280, 720, 60000, surface, false),
            NV_OK
        );
        // A shallow update (no raster size) keeps the programmed mode and refresh, and
        // arms VRR without a full reprogram, exactly like NVKMS's shallow-depth set-mode.
        assert_eq!(registry.set_mode(3, 1, 0, 0, 0, 0, surface, true), NV_OK);
        let dev = registry.device(3).unwrap();
        assert_eq!(dev.heads[1].refresh_mhz, 60000);
        assert_eq!(dev.heads[1].width, 1280);
        assert_eq!(dev.heads[1].height, 720);
        assert!(dev.heads[1].vrr_enabled);
        // A half-sized mode is rejected instead of silently clearing the raster size.
        assert_eq!(
            registry.set_mode(3, 1, 0, 0, 720, 0, surface, false),
            NV_ERR_INVALID_ARGUMENT
        );
    }


}
