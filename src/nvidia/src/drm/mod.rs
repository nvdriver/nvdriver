//! Clean-room `#![no_std]` DRM GEM, PRIME fence, and semaphore-surface (semsurf)
//! UAPI validation and state logic matching stock NVIDIA 580.178.04 `nvidia-drm.ko`.
//!
//! Reference symbols verified in `target/stock-580-kmods/nvidia-drm.ko`:
//! - `nv_drm_gem_alloc_nvkms_memory_ioctl`
//! - `nv_drm_gem_import_nvkms_memory_ioctl`
//! - `nv_drm_gem_export_nvkms_memory_ioctl`
//! - `nv_drm_gem_export_dmabuf_memory_ioctl`
//! - `nv_drm_gem_import_userspace_memory_ioctl`
//! - `nv_drm_prime_fence_context_create_ioctl`
//! - `nv_drm_gem_prime_fence_attach_ioctl`
//! - `nv_drm_semsurf_fence_ctx_create_ioctl`
//! - `nv_drm_semsurf_fence_create_ioctl`
//! - `nv_drm_semsurf_fence_wait_ioctl`
//! - `nv_drm_semsurf_fence_attach_ioctl`

/// Linux errno constants returned by `nvidia-drm.ko` ioctl handlers.
pub const EINVAL: i32 = -22;
pub const ENOENT: i32 = -2;
pub const ENOMEM: i32 = -12;
pub const EOPNOTSUPP: i32 = -95;

/// Standard 4 KiB page size used for userspace GEM alignment checks.
pub const PAGE_SIZE: u64 = 4096;

/// Hard cap on single userspace/NVKMS GEM allocation size (4 GiB) to prevent
/// unbounded kernel page-array allocation from untrusted ioctl parameters.
pub const MAX_GEM_ALLOC_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Maximum CRTC gamma/degamma LUT entries matching stock `NVKMS_LUT_ARRAY_SIZE`
/// (`1 << NVKMS_LOG2_LUT_ARRAY_SIZE`, `nvkms-api-types.h:50-51`).
pub const DRM_LUT_MAX_ENTRIES: usize = 1024;

/// Size in bytes of a single Linux UAPI `struct drm_color_lut` entry (4 × `u16`).
pub const DRM_COLOR_LUT_ENTRY_BYTES: usize = 8;

/// Exact size in bytes of Linux UAPI `struct drm_color_ctm` (9 × `u64` S31.32).
pub const DRM_CTM_BLOB_BYTES: usize = 72;

/// Connector transport types matching `enum nv_rs_kms_connector_type` in `nv_rs_kms_abi.h`.
pub const KMS_CONN_UNKNOWN: u32 = 0;
pub const KMS_CONN_DP: u32 = 1;
pub const KMS_CONN_HDMI: u32 = 2;
pub const KMS_CONN_EDP: u32 = 3;
pub const KMS_CONN_DVI: u32 = 4;
pub const KMS_CONN_VGA: u32 = 5;
pub const KMS_CONN_VIRTUAL: u32 = 6;

/// Exact `drm_nvidia_gem_object_type` values from stock 580.178.04 `nvidia-drm-ioctl.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum GemObjectType {
    NvkmsMemory = 0,
    DmaBuf = 1,
    UserMemory = 2,
    SemSurf = 3,
    PrimeFenceCtx = 4,
    Unknown = 0x7fff_ffff,
}

impl GemObjectType {
    /// Returns the userspace-visible `NV_DRM_GEM_OBJECT_*` identifier for
    /// `DRM_IOCTL_NVIDIA_GEM_IDENTIFY_OBJECT`.
    pub const fn to_uapi(self) -> u32 {
        match self {
            Self::NvkmsMemory => 0,
            Self::DmaBuf => 1,
            Self::UserMemory => 2,
            Self::SemSurf => 3,
            Self::PrimeFenceCtx | Self::Unknown => 0x7fff_ffff,
        }
    }
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY` parameters matching stock
/// `nv_drm_gem_alloc_nvkms_memory_ioctl` (`nvidia-drm-gem-nvkms-memory.c:615`),
/// using the caller's host kernel `page_size` (4 KiB on x86_64, 4/16/64 KiB on ARM64).
pub const fn validate_gem_alloc_nvkms_with_page_size(
    modeset_enabled: bool,
    pad0: u16,
    pad1: u32,
    memory_size: u64,
    page_size: u64,
) -> Result<u64, i32> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(EINVAL);
    }
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad0 != 0 || pad1 != 0 {
        return Err(EINVAL);
    }
    if memory_size == 0 || memory_size > MAX_GEM_ALLOC_BYTES {
        return Err(EINVAL);
    }
    // Round up to host page_size without overflow and keep within MAX_GEM_ALLOC_BYTES.
    match memory_size.checked_add(page_size - 1) {
        Some(v) => {
            let aligned = v & !(page_size - 1);
            if aligned == 0 || aligned > MAX_GEM_ALLOC_BYTES {
                Err(EINVAL)
            } else {
                Ok(aligned)
            }
        }
        None => Err(EINVAL),
    }
}

/// Convenience 4 KiB-page wrapper around [`validate_gem_alloc_nvkms_with_page_size`].
pub const fn validate_gem_alloc_nvkms(
    modeset_enabled: bool,
    pad0: u16,
    pad1: u32,
    memory_size: u64,
) -> Result<u64, i32> {
    validate_gem_alloc_nvkms_with_page_size(modeset_enabled, pad0, pad1, memory_size, PAGE_SIZE)
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY` parameters matching stock
/// `nv_drm_gem_import_nvkms_memory_ioctl` (`nvidia-drm-gem-nvkms-memory.c:515`),
/// using the caller's host kernel `page_size` (4 KiB on x86_64, 4/16/64 KiB on ARM64).
pub const fn validate_gem_import_nvkms_with_page_size(
    modeset_enabled: bool,
    mem_size: u64,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
    page_size: u64,
) -> Result<u64, i32> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(EINVAL);
    }
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if mem_size == 0 || mem_size > MAX_GEM_ALLOC_BYTES {
        return Err(EINVAL);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    match mem_size.checked_add(page_size - 1) {
        Some(v) => {
            let aligned = v & !(page_size - 1);
            if aligned == 0 || aligned > MAX_GEM_ALLOC_BYTES {
                Err(EINVAL)
            } else {
                Ok(aligned)
            }
        }
        None => Err(EINVAL),
    }
}

/// Convenience 4 KiB-page wrapper around [`validate_gem_import_nvkms_with_page_size`].
pub const fn validate_gem_import_nvkms(
    modeset_enabled: bool,
    mem_size: u64,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<u64, i32> {
    validate_gem_import_nvkms_with_page_size(
        modeset_enabled,
        mem_size,
        nvkms_params_ptr,
        nvkms_params_size,
        PAGE_SIZE,
    )
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY` parameters matching stock
/// `nv_drm_gem_export_nvkms_memory_ioctl` (`nvidia-drm-gem-nvkms-memory.c:566`).
pub const fn validate_gem_export_nvkms(
    modeset_enabled: bool,
    pad: u32,
    obj_type: Option<GemObjectType>,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 {
        return Err(EINVAL);
    }
    if !matches!(obj_type, Some(GemObjectType::NvkmsMemory)) {
        return Err(EINVAL);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY` parameters matching stock
/// `nv_drm_gem_export_dmabuf_memory_ioctl` (`nvidia-drm-gem-dma-buf.c:168`).
pub const fn validate_gem_export_dmabuf(
    modeset_enabled: bool,
    pad: u32,
    obj_type: Option<GemObjectType>,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EINVAL);
    }
    if pad != 0 {
        return Err(EINVAL);
    }
    if !matches!(obj_type, Some(GemObjectType::DmaBuf)) {
        return Err(EINVAL);
    }
    if nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY` parameters matching
/// stock `nv_drm_gem_import_userspace_memory_ioctl` (`nvidia-drm-gem-user-memory.c:187`),
/// using the caller's host kernel `page_size` (4 KiB on x86_64, 4/16/64 KiB on ARM64).
pub const fn validate_gem_import_userspace_with_page_size(
    address: u64,
    size: u64,
    page_size: u64,
) -> Result<u64, i32> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(EINVAL);
    }
    if (address & (page_size - 1)) != 0 {
        return Err(EINVAL);
    }
    if size == 0 || (size & (page_size - 1)) != 0 || size > MAX_GEM_ALLOC_BYTES {
        return Err(EINVAL);
    }
    if address.checked_add(size).is_none() {
        return Err(EINVAL);
    }
    Ok(size / page_size)
}

/// Convenience 4 KiB-page wrapper around [`validate_gem_import_userspace_with_page_size`].
pub const fn validate_gem_import_userspace(address: u64, size: u64) -> Result<u64, i32> {
    validate_gem_import_userspace_with_page_size(address, size, PAGE_SIZE)
}

/// Validates `DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE` parameters matching
/// stock `nv_drm_prime_fence_context_create_ioctl` (`nvidia-drm-fence.c:462`),
/// including 16-byte-stride semaphore index bounds within `size`.
pub const fn validate_prime_fence_ctx_create_with_index(
    modeset_enabled: bool,
    index: u32,
    size: u64,
    import_ptr: u64,
    import_size: u64,
    event_ptr: u64,
    event_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if size == 0
        || size > MAX_GEM_ALLOC_BYTES
        || import_ptr == 0
        || import_size == 0
        || import_size > 65536
        || event_ptr == 0
        || event_size == 0
        || event_size > 65536
    {
        return Err(EINVAL);
    }
    // Stock indexes the semaphore surface with a 16-byte stride (index * 4 u32s).
    let Some(byte_off) = (index as u64).checked_mul(16) else {
        return Err(EINVAL);
    };
    let Some(byte_end) = byte_off.checked_add(16) else {
        return Err(EINVAL);
    };
    if byte_end > size {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE` parameters matching
/// stock `nv_drm_prime_fence_context_create_ioctl` (`nvidia-drm-fence.c:462`).
pub const fn validate_prime_fence_ctx_create(
    modeset_enabled: bool,
    size: u64,
    import_ptr: u64,
    import_size: u64,
    event_ptr: u64,
    event_size: u64,
) -> Result<(), i32> {
    validate_prime_fence_ctx_create_with_index(
        modeset_enabled,
        0,
        size,
        import_ptr,
        import_size,
        event_ptr,
        event_size,
    )
}

/// Validates `DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH` parameters matching stock
/// `nv_drm_gem_prime_fence_attach_ioctl` (`nvidia-drm-fence.c:519`).
pub const fn validate_gem_prime_fence_attach(
    modeset_enabled: bool,
    pad: u32,
    target_present: bool,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 || !target_present {
        return Err(EINVAL);
    }
    if !matches!(ctx_type, Some(GemObjectType::PrimeFenceCtx)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE` parameters matching stock
/// `nv_drm_semsurf_fence_ctx_create_ioctl` (`nvidia-drm-fence.c:1312`).
pub const fn validate_semsurf_fence_ctx_create(
    modeset_enabled: bool,
    pad: u32,
    nvkms_params_ptr: u64,
    nvkms_params_size: u64,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 || nvkms_params_ptr == 0 || nvkms_params_size == 0 || nvkms_params_size > 65536 {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE` parameters matching stock
/// `nv_drm_semsurf_fence_create_ioctl` (`nvidia-drm-fence.c:1475`).
pub const fn validate_semsurf_fence_create(
    modeset_enabled: bool,
    pad: u32,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pad != 0 || !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT` parameters matching stock
/// `nv_drm_semsurf_fence_wait_ioctl` (`nvidia-drm-fence.c:1639`).
pub const fn validate_semsurf_fence_wait(
    modeset_enabled: bool,
    fd: i32,
    pre_wait_value: u64,
    post_wait_value: u64,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if pre_wait_value >= post_wait_value {
        return Err(EINVAL);
    }
    if fd < 0 || !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH` parameters matching stock
/// `nv_drm_semsurf_fence_attach_ioctl` (`nvidia-drm-fence.c:1752`).
pub const fn validate_semsurf_fence_attach(
    modeset_enabled: bool,
    target_present: bool,
    ctx_type: Option<GemObjectType>,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if !target_present || !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT` (`0x1d`)
/// matching stock R620 `nv_drm_semsurf_export_to_syncobj_point_ioctl`
/// (`nvidia-drm-fence.c:1833-1881`).
pub const fn validate_semsurf_export_to_syncobj_point(
    modeset_enabled: bool,
    ctx_type: Option<GemObjectType>,
    syncobj_found: bool,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if !matches!(ctx_type, Some(GemObjectType::SemSurf)) {
        return Err(EINVAL);
    }
    if !syncobj_found {
        return Err(ENOENT);
    }
    Ok(())
}

/// Validates `DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD` (`0x1e`) matching stock R620
/// `nv_drm_syncobj_get_syncfd_ioctl` (`nvidia-drm-fence.c:1936-1963`).
pub const fn validate_syncobj_get_syncfd(
    modeset_enabled: bool,
    syncobj_found: bool,
) -> Result<(), i32> {
    if !modeset_enabled {
        return Err(EOPNOTSUPP);
    }
    if !syncobj_found {
        return Err(ENOENT);
    }
    Ok(())
}

/// Validates a DRM `GAMMA_LUT` or `DEGAMMA_LUT` property blob length in bytes.
///
/// A length of `0` represents a NULL blob (identity/bypass). Non-zero blobs
/// must be an exact multiple of `sizeof(struct drm_color_lut)` (8 bytes) and
/// contain at most [`DRM_LUT_MAX_ENTRIES`] (1024) entries.
pub const fn validate_color_lut_blob(blob_bytes: u64) -> Result<u32, i32> {
    if blob_bytes == 0 {
        return Ok(0);
    }
    let entry_bytes = DRM_COLOR_LUT_ENTRY_BYTES as u64;
    if !blob_bytes.is_multiple_of(entry_bytes) {
        return Err(EINVAL);
    }
    let entries = blob_bytes / entry_bytes;
    if entries == 0 || entries > DRM_LUT_MAX_ENTRIES as u64 {
        return Err(EINVAL);
    }
    Ok(entries as u32)
}

/// Validates a DRM `CTM` property blob length in bytes (`0` for NULL/identity
/// or exact `sizeof(struct drm_color_ctm)` = 72 bytes).
pub const fn validate_color_ctm_blob(blob_bytes: u64) -> Result<bool, i32> {
    match blob_bytes {
        0 => Ok(false),
        x if x == DRM_CTM_BLOB_BYTES as u64 => Ok(true),
        _ => Err(EINVAL),
    }
}

/// Validates CRTC color management blob lengths (`DEGAMMA_LUT`, `CTM`, `GAMMA_LUT`)
/// during atomic check.
pub const fn validate_color_mgmt(
    degamma_bytes: u64,
    ctm_bytes: u64,
    gamma_bytes: u64,
) -> Result<(), i32> {
    if validate_color_lut_blob(degamma_bytes).is_err() {
        return Err(EINVAL);
    }
    if validate_color_ctm_blob(ctm_bytes).is_err() {
        return Err(EINVAL);
    }
    if validate_color_lut_blob(gamma_bytes).is_err() {
        return Err(EINVAL);
    }
    Ok(())
}

/// Minimum signed 21-bit S4.16 CSC11 coefficient (`-16.0` = `-(1 << 20)`).
pub const CSC11_COEFF_MIN: i32 = -(1 << 20);
/// Maximum signed 21-bit S4.16 CSC11 coefficient (`+16.0 - 2^-16` = `(1 << 20) - 1`).
pub const CSC11_COEFF_MAX: i32 = (1 << 20) - 1;

/// Returns `true` iff a DRM S31.32 sign-magnitude CTM coefficient fits within
/// EVO3/EVO4 CSC11's signed 21-bit S4.16 hardware register range
/// (`[-16.0, +16.0 - 2^-16]`) without truncation or sign wrap.
pub const fn ctm_coeff_fits_csc11(ctm_val: u64) -> bool {
    let sign_bit = (ctm_val & (1u64 << 63)) != 0;
    let mag_s16 = (ctm_val & !(1u64 << 63)) >> 16;
    if sign_bit {
        mag_s16 <= (1u64 << 20)
    } else {
        mag_s16 < (1u64 << 20)
    }
}

/// Converts a DRM S31.32 sign-magnitude CTM coefficient into an NVKMS S15.16
/// two's-complement CSC coefficient matching stock `ctm_val_to_csc_val()`
/// (`nvidia-drm-crtc.c:240-269`).
pub const fn ctm_s31_32_to_csc_s15_16(ctm_val: u64) -> i32 {
    let sign_bit = (ctm_val & (1u64 << 63)) != 0;
    let magnitude = ctm_val & !(1u64 << 63);
    let csc_val = ((magnitude >> 16) & 0x7fff_ffff) as i32;
    if sign_bit {
        csc_val.wrapping_neg()
    } else {
        csc_val
    }
}

/// Converts a 3×3 DRM `struct drm_color_ctm` matrix (S31.32) into a 3×4 EVO3/EVO4
/// CSC11 matrix (S4.16 stored in `i32`), rejecting coefficients outside
/// `[CSC11_COEFF_MIN, CSC11_COEFF_MAX]` with `Err(EINVAL)` so they cannot silently
/// wrap or truncate to zero when masked to 21 bits.
pub const fn ctm_3x3_to_csc11_checked(matrix: &[u64; 9]) -> Result<[[i32; 4]; 3], i32> {
    let mut i = 0usize;
    while i < 9 {
        if !ctm_coeff_fits_csc11(matrix[i]) {
            return Err(EINVAL);
        }
        i += 1;
    }
    Ok(ctm_3x3_to_nvkms_csc(matrix))
}

/// Converts a 3×3 DRM `struct drm_color_ctm` matrix (S31.32) into a 3×4 NVKMS
/// CSC matrix (S15.16) with the 4th offset column zeroed, matching stock
/// `ctm_to_csc()` (`nvidia-drm-crtc.c:271-286`).
pub const fn ctm_3x3_to_nvkms_csc(matrix: &[u64; 9]) -> [[i32; 4]; 3] {
    [
        [
            ctm_s31_32_to_csc_s15_16(matrix[0]),
            ctm_s31_32_to_csc_s15_16(matrix[1]),
            ctm_s31_32_to_csc_s15_16(matrix[2]),
            0,
        ],
        [
            ctm_s31_32_to_csc_s15_16(matrix[3]),
            ctm_s31_32_to_csc_s15_16(matrix[4]),
            ctm_s31_32_to_csc_s15_16(matrix[5]),
            0,
        ],
        [
            ctm_s31_32_to_csc_s15_16(matrix[6]),
            ctm_s31_32_to_csc_s15_16(matrix[7]),
            ctm_s31_32_to_csc_s15_16(matrix[8]),
            0,
        ],
    ]
}

/// Parsed EDID + connector Variable Refresh Rate (VRR) capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EdidVrrCaps {
    pub capable: bool,
    pub min_vfreq: u16,
    pub max_vfreq: u16,
}

fn edid_block_checksum_valid(block: &[u8]) -> bool {
    if block.len() != 128 {
        return false;
    }
    let mut sum = 0u8;
    for &b in block {
        sum = sum.wrapping_add(b);
    }
    sum == 0
}

fn parse_edid_block0_range_limits(block0: &[u8]) -> Option<(u16, u16)> {
    // VESA E-EDID 1.4+ continuous-frequency flag (byte 24 bit 0) is required
    // by Linux DRM (`drm_get_monitor_range`) to treat 0xFD limits as VRR-capable.
    let version = block0[18];
    let revision = block0[19];
    let is_edid_14_plus = version > 1 || (version == 1 && revision >= 4);
    if !is_edid_14_plus || (block0[24] & 0x01) == 0 {
        return None;
    }

    let mut slot = 0usize;
    while slot < 4 {
        let off = 54 + slot * 18;
        let d = &block0[off..off + 18];
        if d[0] == 0x00 && d[1] == 0x00 && d[2] == 0x00 && d[3] == 0xFD {
            let v_off = d[4] & 0x03;
            // Per VESA E-EDID 1.4 Table 3.25, v_off == 0x01 is reserved.
            if v_off != 0x01 {
                let min_v = d[5] as u16 + if v_off == 0x03 { 255 } else { 0 };
                let max_v = d[6] as u16 + if v_off >= 0x02 { 255 } else { 0 };
                if min_v >= 1 && max_v > min_v {
                    return Some((min_v, max_v));
                }
            }
        }
        slot += 1;
    }
    None
}

/// Detects whether a connector + EDID pair advertises genuine Variable Refresh
/// Rate (VRR) capability across DP/eDP Adaptive-Sync, HDMI 2.1 Forum VSDB,
/// NVIDIA G-SYNC VSDB, and AMD FreeSync VSDB.
///
/// For DP/eDP sinks, `dp_msa_timing_par_ignored` (`DPCD 0x00007` bit 6,
/// `DP_MSA_TIMING_PAR_IGNORED`) must be true before continuous-frequency EDID 1.4
/// range limits or DP FreeSync VSDBs advertise VRR, matching DP 1.4a §2.2.4.1.1,
/// stock `ogkm-620.73.04/dp_configcaps.cpp:407`, and Linux DRM `amdgpu_dm`.
///
/// Verified against VESA E-EDID 1.4 Table 3.25, HDMI 2.1a Section 10.3.2
/// (`nvt_edidext_861.c:3827-3889`), NVIDIA VSDB (`nvt_edidext_861.c:3743-3774`),
/// and Linux DRM `drm_edid.c` / `drm_connector.h`.
pub fn parse_edid_vrr_caps(
    conn_type: u32,
    edid: &[u8],
    dp_msa_timing_par_ignored: bool,
) -> EdidVrrCaps {
    let is_dp = conn_type == KMS_CONN_DP || conn_type == KMS_CONN_EDP;
    let is_hdmi = conn_type == KMS_CONN_HDMI;
    if !is_dp && !is_hdmi {
        return EdidVrrCaps::default();
    }
    if edid.len() < 128 {
        return EdidVrrCaps::default();
    }
    const EDID_HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
    if !crate::le::idx::eq(&edid[..8], &EDID_HEADER) || !edid_block_checksum_valid(&edid[..128]) {
        return EdidVrrCaps::default();
    }

    let range_limits = parse_edid_block0_range_limits(&edid[..128]);
    let range_max = range_limits.map(|(_, max_v)| max_v).unwrap_or(0);

    // 1. DP / eDP Adaptive-Sync via EDID 1.4+ continuous-frequency 0xFD range limits,
    // gated on DPCD 0x00007[6] (DP_MSA_TIMING_PAR_IGNORED) per DP 1.4a §2.2.4.1.1.
    // Require a genuine variable span (>= 10 Hz) to avoid fixed-refresh 59..61 Hz false positives.
    if is_dp
        && dp_msa_timing_par_ignored
        && let Some((min_v, max_v)) = range_limits
        && max_v.saturating_sub(min_v) >= 10
    {
        return EdidVrrCaps {
            capable: true,
            min_vfreq: min_v,
            max_vfreq: max_v,
        };
    }

    // 2. Scan CTA-861 extension blocks (tag 0x02, rev >= 3) for VSDB VRR descriptors.
    let available_exts = (edid.len() / 128).saturating_sub(1);
    let ext_count = (edid[126] as usize).min(available_exts);
    for ext_idx in 0..ext_count {
        let start = (ext_idx + 1) * 128;
        let ext = &edid[start..start + 128];
        if !edid_block_checksum_valid(ext) {
            continue;
        }
        if ext[0] != 0x02 || ext[1] < 3 {
            continue;
        }
        let dtd = ext[2] as usize;
        if !(4..=127).contains(&dtd) {
            continue;
        }
        let mut pos = 4usize;
        while pos < dtd {
            let hdr = ext[pos];
            let tag = (hdr >> 5) & 0x07;
            let len = (hdr & 0x1F) as usize;
            let end = pos + 1 + len;
            if end > dtd {
                break;
            }
            if tag == 3 && len >= 3 {
                let p = &ext[pos + 1..end];
                // HDMI 2.1 Forum VSDB (IEEE OUI 0xC45DD8, little-endian D8 5D C4):
                // payload[3]=version(1), payload[8]=VRRmin[5:0]|VRRmax_hi[7:6], payload[9]=VRRmax_lo.
                if is_hdmi && p[0] == 0xD8 && p[1] == 0x5D && p[2] == 0xC4 && len >= 9 && p[3] == 1
                {
                    let vrr_min = (p[8] & 0x3F) as u16;
                    let vrr_max_hi = ((p[8] >> 6) & 0x03) as u16;
                    let (vrr_max, vrr_max_valid) = if len >= 10 {
                        let max = (vrr_max_hi << 8) | (p[9] as u16);
                        (max, max == 0 || max >= 100)
                    } else {
                        (0, vrr_max_hi == 0)
                    };
                    if (1..=48).contains(&vrr_min) && vrr_max_valid {
                        return EdidVrrCaps {
                            capable: true,
                            min_vfreq: vrr_min,
                            max_vfreq: vrr_max,
                        };
                    }
                }
                // NVIDIA G-SYNC / VRR VSDB (IEEE OUI 0x00044B, little-endian 4B 04 00):
                // payload[3]=opcode(1 or 2), payload[4]=vrrMinRefreshRate.
                if p[0] == 0x4B && p[1] == 0x04 && p[2] == 0x00 && len >= 5 {
                    let opcode = p[3];
                    let vrr_min = p[4] as u16;
                    if (opcode == 1 || opcode == 2) && vrr_min >= 1 {
                        return EdidVrrCaps {
                            capable: true,
                            min_vfreq: vrr_min,
                            max_vfreq: range_max,
                        };
                    }
                }
                // AMD FreeSync VSDB (IEEE OUI 0x00001A, little-endian 1A 00 00):
                // payload[3]=version(>=1), payload[5]=min_vfreq, payload[6]=max_vfreq.
                // On DP/eDP this still requires DP_MSA_TIMING_PAR_IGNORED from the sink.
                if (!is_dp || dp_msa_timing_par_ignored)
                    && p[0] == 0x1A
                    && p[1] == 0x00
                    && p[2] == 0x00
                    && len >= 7
                {
                    let version = p[3];
                    let min_v = p[5] as u16;
                    let max_v = p[6] as u16;
                    if version >= 1 && min_v >= 1 && max_v > min_v && (max_v - min_v) >= 10 {
                        return EdidVrrCaps {
                            capable: true,
                            min_vfreq: min_v,
                            max_vfreq: max_v,
                        };
                    }
                }
            }
            pos = end;
        }
    }

    EdidVrrCaps::default()
}

/// Layout-identical to Linux UAPI `struct drm_color_lut` and `NVEvoLutEntryRec` (8 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrmColorLutEntry {
    pub red: u16,
    pub green: u16,
    pub blue: u16,
    pub reserved: u16,
}

/// NVDisplay 3/4/5 (`C57D`..`CA7D`, `C57E`..`CA7E`) direct-10 LUT geometry
/// matching stock `ogkm-620.73.04/src/nvidia-modeset/include/nvkms-types.h:87,900-912`.
pub const EVO_LUT_VSS_HEADER_ENTRIES: usize = 4;
pub const EVO_LUT_DATA_ENTRIES: usize = 1025; // 1024 entries + 1 interpolation sentinel
pub const EVO_LUT_TOTAL_ENTRIES: usize = EVO_LUT_VSS_HEADER_ENTRIES + EVO_LUT_DATA_ENTRIES; // 1029
pub const EVO_LUT_ENTRY_BYTES: usize = 8;
pub const EVO_LUT_SURFACE_BYTES: usize = EVO_LUT_TOTAL_ENTRIES * EVO_LUT_ENTRY_BYTES; // 8232

/// Exact integer IEEE-754 binary16 round-to-nearest-even encoding of `v / 65535.0`
/// (zero floating-point / SIMD instructions; safe in `nv-rust.o_binary`).
///
/// Used to populate NVDisplay Window ILUT (`DEGAMMA_LUT`) FP16 entries matching
/// `ColorToFp16` / `nvUnorm10ToFp16` in `ogkm-620.73.04/src/nvidia-modeset/src/nvkms-evo3.c`.
pub fn unorm16_to_fp16(v: u16) -> u16 {
    if v == 0 {
        return 0x0000;
    }
    if v == 0xFFFF {
        return 0x3C00; // 1.0f16
    }
    // Values 1..=3 satisfy v / 65535 < 2^-14 (smallest normal binary16),
    // so they encode as exact binary16 subnormals (sign=0, exp=0, frac = round(v * 2^24 / 65535)).
    if v < 4 {
        let num = (v as u64) << 24;
        let mut q = num / 65535;
        let r = num % 65535;
        let twice_r = r << 1;
        if twice_r > 65535 || (twice_r == 65535 && (q & 1) != 0) {
            q += 1;
        }
        return q as u16;
    }
    // For 4 <= v <= 65534: v / 65535 is in [2^-14, 1.0).
    // With k = v.leading_zeros() (0..=13), 2^(15 - k) <= v < 2^(16 - k),
    // so 2^(-(1 + k)) < v / 65535 < 2^(-k). Unbiased exponent e = -(1 + k) -> biased = 14 - k.
    let k = v.leading_zeros();
    let mut biased_exp = 14u32 - k;
    let num = (v as u64) << (11 + k);
    let mut q = num / 65535;
    let r = num % 65535;
    let twice_r = r << 1;
    if twice_r > 65535 || (twice_r == 65535 && (q & 1) != 0) {
        q += 1;
    }
    if q >= 2048 {
        q >>= 1;
        biased_exp += 1;
    }
    ((biased_exp as u16) << 10) | ((q as u16) & 0x03FF)
}

#[inline]
fn sample_lut_channel(entries: &[DrmColorLutEntry], i: usize) -> (u16, u16, u16) {
    let n = entries.len();
    if n == 0 {
        // Identity ramp matching `EvoSetupIdentityOutputLutC5` (`i << 6`) / full-scale 16-bit.
        let v = ((i as u32) << 6) as u16;
        return (v, v, v);
    }
    if n == 1 {
        let e = entries[0];
        return (e.red, e.green, e.blue);
    }
    if n == DRM_LUT_MAX_ENTRIES {
        let e = entries[i];
        return (e.red, e.green, e.blue);
    }
    // Linear integer interpolation mapping i in [0, 1023] across [0, n - 1].
    let scaled = (i as u32) * ((n - 1) as u32);
    let lo = (scaled / 1023) as usize;
    let rem = scaled % 1023;
    if rem == 0 || lo + 1 >= n {
        let e = entries[lo];
        return (e.red, e.green, e.blue);
    }
    let a = entries[lo];
    let b = entries[lo + 1];
    let interp = |x: u16, y: u16| -> u16 {
        let num = (x as u32) * (1023 - rem) + (y as u32) * rem + 511;
        (num / 1023) as u16
    };
    (
        interp(a.red, b.red),
        interp(a.green, b.green),
        interp(a.blue, b.blue),
    )
}

#[inline]
fn write_evo_lut_entry(out: &mut [u8], slot: usize, r: u16, g: u16, b: u16) {
    let off = slot * EVO_LUT_ENTRY_BYTES;
    crate::le::set::u16(out, off, r);
    crate::le::set::u16(out, off + 2, g);
    crate::le::set::u16(out, off + 4, b);
    crate::le::set::u16(out, off + 6, 0);
}

/// Packs a DRM `GAMMA_LUT` into an NVDisplay 3/4/5 (`C57D`..`CA7D`) DIRECT10 OLUT DMA surface
/// (`4` zeroed VSS header entries + `1024` 16-bit UNORM entries + `1` duplicated sentinel entry =
/// `8,232` bytes), matching `nvkms-evo.c:8478-8486` and `EvoSetupIdentityOutputLutC5`.
pub fn pack_olut_direct10(in_entries: &[DrmColorLutEntry], out_buf: &mut [u8]) -> Result<(), i32> {
    if in_entries.len() > DRM_LUT_MAX_ENTRIES || out_buf.len() < EVO_LUT_SURFACE_BYTES {
        return Err(EINVAL);
    }
    crate::le::idx::zero(&mut out_buf[..EVO_LUT_VSS_HEADER_ENTRIES * EVO_LUT_ENTRY_BYTES]);
    let mut last = (0u16, 0u16, 0u16);
    let mut i = 0usize;
    while i < 1024 {
        let (r, g, b) = sample_lut_channel(in_entries, i);
        write_evo_lut_entry(out_buf, EVO_LUT_VSS_HEADER_ENTRIES + i, r, g, b);
        last = (r, g, b);
        i += 1;
    }
    // Duplicate entry 1023 into entry 1024 for hardware interpolation boundary.
    write_evo_lut_entry(
        out_buf,
        EVO_LUT_VSS_HEADER_ENTRIES + 1024,
        last.0,
        last.1,
        last.2,
    );
    Ok(())
}

/// Packs a DRM `DEGAMMA_LUT` into an NVDisplay 3/4/5 (`C57E`..`CA7E`) DIRECT10 ILUT DMA surface
/// (`4` zeroed VSS header entries + `1024` IEEE-754 FP16 entries + `1` duplicated sentinel entry =
/// `8,232` bytes), matching `EvoSetupIdentityBaseLutC5` / `ColorToFp16` in `nvkms-evo3.c`.
pub fn pack_ilut_direct10(in_entries: &[DrmColorLutEntry], out_buf: &mut [u8]) -> Result<(), i32> {
    if in_entries.len() > DRM_LUT_MAX_ENTRIES || out_buf.len() < EVO_LUT_SURFACE_BYTES {
        return Err(EINVAL);
    }
    crate::le::idx::zero(&mut out_buf[..EVO_LUT_VSS_HEADER_ENTRIES * EVO_LUT_ENTRY_BYTES]);
    let mut last = (0u16, 0u16, 0u16);
    let mut i = 0usize;
    while i < 1024 {
        let (r, g, b) = if in_entries.is_empty() {
            // Exact 10-bit identity in [0.0, 1.0]: i / 1023 ~= ((i << 6) | (i >> 4)) / 65535.
            let v16 = (((i as u32) << 6) | ((i as u32) >> 4)) as u16;
            let f16 = unorm16_to_fp16(v16);
            (f16, f16, f16)
        } else {
            let (ru, gu, bu) = sample_lut_channel(in_entries, i);
            (
                unorm16_to_fp16(ru),
                unorm16_to_fp16(gu),
                unorm16_to_fp16(bu),
            )
        };
        write_evo_lut_entry(out_buf, EVO_LUT_VSS_HEADER_ENTRIES + i, r, g, b);
        last = (r, g, b);
        i += 1;
    }
    write_evo_lut_entry(
        out_buf,
        EVO_LUT_VSS_HEADER_ENTRIES + 1024,
        last.0,
        last.1,
        last.2,
    );
    Ok(())
}

/// Returns true iff `csc` is the exact S15.16 identity 3x4 matrix (`NVKMS_IDENTITY_CSC_MATRIX`).
pub fn csc_is_identity(csc: &[[i32; 4]; 3]) -> bool {
    const ONE_S15_16: i32 = 0x0001_0000;
    let mut y = 0usize;
    while y < 3 {
        let mut x = 0usize;
        while x < 4 {
            let expected = if x == y { ONE_S15_16 } else { 0 };
            if csc[y][x] != expected {
                return false;
            }
            x += 1;
        }
        y += 1;
    }
    true
}

/// Encodes one S15.16 CSC coefficient into the 21-bit hardware field
/// `NVC57E_SET_CSC11COEFFICIENT_C*_VALUE` (bits `[20:0]`, `nvkms-evo3.c:3457`).
pub const fn csc_coeff_hw_word(coeff_s15_16: i32) -> u32 {
    (coeff_s15_16 as u32) & 0x001F_FFFF
}

/// Encodes `NVC37D..NVC97D_HEAD_SET_STALL_LOCK` (`0x2034 + head * stride`) matching
/// `EvoSetStallLockC3` (`nvkms-evo3.c:6475-6510`) and `EvoSetStallLockC9` (`nvkms-evo4.c:1175-1210`).
pub const fn vrr_stall_lock_word(enable: bool) -> u32 {
    // UNSTALL_MODE_LINE_LOCK (1 << 12), LOCK_PIN_NONE (0 << 4).
    const LINE_LOCK: u32 = 1 << 12;
    if enable {
        // ENABLE_TRUE (1 << 0) | MODE_ONE_SHOT (1 << 2) | UNSTALL_MODE_LINE_LOCK.
        LINE_LOCK | (1 << 2) | 1
    } else {
        // ENABLE_FALSE (0 << 0) | UNSTALL_MODE_LINE_LOCK.
        LINE_LOCK
    }
}

/// Encodes `NVC37D..NVC97D_HEAD_SET_DISPLAY_RATE` (`0x21A8 + head * stride`) matching
/// `EvoSetDisplayRateC3` (`nvkms-evo3.c:6445-6473`) and `EvoSetDisplayRateC9` (`nvkms-evo4.c:1145-1173`).
pub const fn vrr_display_rate_word(enable: bool, min_hz: u16) -> u32 {
    if !enable {
        return 0; // RUN_MODE_CONTINUOUS
    }
    const MAX_INTERVAL_US: u32 = 0x003F_FFFF; // bits [25:4] = 22-bit mask
    let timeout_us = if min_hz > 0 {
        let raw = 1_000_000u32 / (min_hz as u32);
        if raw > MAX_INTERVAL_US {
            MAX_INTERVAL_US
        } else {
            raw
        }
    } else {
        0
    };
    if timeout_us == 0 {
        1 // RUN_MODE_ONE_SHOT | MIN_REFRESH_DISABLE
    } else {
        1 | (1 << 2) | (timeout_us << 4) // RUN_MODE_ONE_SHOT | MIN_REFRESH_ENABLE | INTERVAL
    }
}

/// Computes `NV0073_CTRL_SYSTEM_CONFIG_VRR_PSTATE_SWITCH_PARAMS::maxVblankExtension`
/// matching `ConfigVrrPstateSwitch` (`ogkm-620.73.04/src/nvidia-modeset/src/nvkms-vrr.c:588-600`).
pub fn vrr_max_vblank_ext_lines(pclk_khz: u32, htotal: u32, vtotal: u32, min_hz: u16) -> u32 {
    if pclk_khz == 0 || htotal == 0 || vtotal == 0 || min_hz == 0 {
        return 0;
    }
    let pclk_hz = (pclk_khz as u64) * 1000;
    let frame_us = ((vtotal as u64) * (htotal as u64) * 1_000_000) / pclk_hz;
    let max_frame_us = 1_000_000u64 / (min_hz as u64);
    let time_per_line_ns = (frame_us * 1000) / (vtotal as u64);
    if max_frame_us <= frame_us || time_per_line_ns == 0 {
        return 0;
    }
    let ext = ((max_frame_us - frame_us) * 1000) / time_per_line_ns;
    if ext > u32::MAX as u64 {
        u32::MAX
    } else {
        ext as u32
    }
}

/// Monotonic 64-bit semaphore-surface timeline tracker used by semsurf fences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SemSurfTimeline {
    current: u64,
}

impl SemSurfTimeline {
    pub const fn new(initial: u64) -> Self {
        Self { current: initial }
    }

    pub const fn current(&self) -> u64 {
        self.current
    }

    pub const fn is_signaled(&self, wait_value: u64) -> bool {
        self.current >= wait_value
    }

    /// Advances the timeline monotonically to `new_value` (never regresses).
    pub fn signal(&mut self, new_value: u64) -> bool {
        if new_value > self.current {
            self.current = new_value;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gem_alloc_nvkms_validation_matches_stock_580() {
        assert_eq!(validate_gem_alloc_nvkms(false, 0, 0, 4096), Err(EOPNOTSUPP));
        assert_eq!(validate_gem_alloc_nvkms(true, 1, 0, 4096), Err(EINVAL));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 1, 4096), Err(EINVAL));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 0, 0), Err(EINVAL));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 0, 1), Ok(4096));
        assert_eq!(validate_gem_alloc_nvkms(true, 0, 0, 8192), Ok(8192));
        assert_eq!(
            validate_gem_alloc_nvkms(true, 0, 0, MAX_GEM_ALLOC_BYTES + 1),
            Err(EINVAL)
        );
        // ARM64 64 KiB page size support
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 1, 65536),
            Ok(65536)
        );
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 65536, 65536),
            Ok(65536)
        );
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 4096, 0),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_alloc_nvkms_with_page_size(true, 0, 0, 4096, 3),
            Err(EINVAL)
        );
    }

    #[test]
    fn gem_import_export_nvkms_and_dmabuf_validation() {
        assert_eq!(
            validate_gem_import_nvkms(false, 4096, 0x1000, 64),
            Err(EOPNOTSUPP)
        );
        assert_eq!(validate_gem_import_nvkms(true, 0, 0x1000, 64), Err(EINVAL));
        assert_eq!(validate_gem_import_nvkms(true, 4096, 0, 64), Err(EINVAL));
        assert_eq!(
            validate_gem_import_nvkms(true, 4096, 0x1000, 0),
            Err(EINVAL)
        );
        assert_eq!(validate_gem_import_nvkms(true, 5000, 0x1000, 64), Ok(8192));

        assert_eq!(
            validate_gem_export_nvkms(false, 0, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Err(EOPNOTSUPP)
        );
        assert_eq!(
            validate_gem_export_nvkms(true, 1, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_nvkms(true, 0, Some(GemObjectType::UserMemory), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_nvkms(true, 0, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Ok(())
        );

        assert_eq!(
            validate_gem_export_dmabuf(false, 0, Some(GemObjectType::DmaBuf), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_dmabuf(true, 0, Some(GemObjectType::NvkmsMemory), 0x1000, 64),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_export_dmabuf(true, 0, Some(GemObjectType::DmaBuf), 0x1000, 64),
            Ok(())
        );
    }

    #[test]
    fn gem_import_userspace_validation_enforces_page_alignment() {
        assert_eq!(validate_gem_import_userspace(0x1001, 4096), Err(EINVAL));
        assert_eq!(validate_gem_import_userspace(0x1000, 4095), Err(EINVAL));
        assert_eq!(validate_gem_import_userspace(0x1000, 0), Err(EINVAL));
        assert_eq!(
            validate_gem_import_userspace(u64::MAX - 4095, 8192),
            Err(EINVAL)
        );
        assert_eq!(validate_gem_import_userspace(0x7000_0000, 16384), Ok(4));
        // ARM64 64 KiB page size support
        assert_eq!(
            validate_gem_import_userspace_with_page_size(0x7000_0000, 65536, 65536),
            Ok(1)
        );
        assert_eq!(
            validate_gem_import_userspace_with_page_size(0x7000_1000, 65536, 65536),
            Err(EINVAL)
        );
    }

    #[test]
    fn prime_and_semsurf_fence_validation_and_timeline() {
        assert_eq!(
            validate_prime_fence_ctx_create(false, 4096, 1, 16, 2, 16),
            Err(EOPNOTSUPP)
        );
        assert_eq!(
            validate_prime_fence_ctx_create(true, 4096, 1, 16, 2, 16),
            Ok(())
        );
        assert_eq!(
            validate_gem_prime_fence_attach(true, 0, true, Some(GemObjectType::SemSurf)),
            Err(EINVAL)
        );
        assert_eq!(
            validate_gem_prime_fence_attach(true, 0, true, Some(GemObjectType::PrimeFenceCtx)),
            Ok(())
        );

        assert_eq!(
            validate_semsurf_fence_ctx_create(true, 1, 0x1000, 32),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_fence_ctx_create(true, 0, 0x1000, 32),
            Ok(())
        );
        assert_eq!(
            validate_semsurf_fence_create(true, 0, Some(GemObjectType::SemSurf)),
            Ok(())
        );
        assert_eq!(
            validate_semsurf_fence_wait(true, 5, 10, 10, Some(GemObjectType::SemSurf)),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_fence_wait(true, -1, 1, 2, Some(GemObjectType::SemSurf)),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_fence_wait(true, 5, 1, 2, Some(GemObjectType::SemSurf)),
            Ok(())
        );
        assert_eq!(
            validate_semsurf_fence_attach(true, true, Some(GemObjectType::SemSurf)),
            Ok(())
        );

        let mut tl = SemSurfTimeline::new(10);
        assert!(tl.is_signaled(10));
        assert!(!tl.is_signaled(11));
        assert!(!tl.signal(9));
        assert!(tl.signal(15));
        assert!(tl.is_signaled(15));
        assert_eq!(GemObjectType::NvkmsMemory.to_uapi(), 0);
        assert_eq!(GemObjectType::DmaBuf.to_uapi(), 1);
        assert_eq!(GemObjectType::UserMemory.to_uapi(), 2);
        assert_eq!(GemObjectType::SemSurf.to_uapi(), 3);
        assert_eq!(
            validate_gem_import_nvkms_with_page_size(true, 1, 0x1000, 28, 65536),
            Ok(65536)
        );
        assert_eq!(
            validate_gem_import_nvkms_with_page_size(true, 1, 0x1000, 28, 3000),
            Err(EINVAL)
        );
        assert_eq!(
            validate_prime_fence_ctx_create_with_index(true, 0, 16, 1, 28, 2, 16),
            Ok(())
        );
        assert_eq!(
            validate_prime_fence_ctx_create_with_index(true, 1, 16, 1, 28, 2, 16),
            Err(EINVAL)
        );
        assert_eq!(GemObjectType::PrimeFenceCtx.to_uapi(), 0x7fff_ffff);
    }

    #[test]
    fn r620_syncobj_explicit_sync_validation_matches_stock_620() {
        // 0x1d: DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT
        assert_eq!(
            validate_semsurf_export_to_syncobj_point(false, Some(GemObjectType::SemSurf), true),
            Err(EOPNOTSUPP)
        );
        assert_eq!(
            validate_semsurf_export_to_syncobj_point(true, None, true),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_export_to_syncobj_point(
                true,
                Some(GemObjectType::PrimeFenceCtx),
                true
            ),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_export_to_syncobj_point(true, Some(GemObjectType::NvkmsMemory), false),
            Err(EINVAL)
        );
        assert_eq!(
            validate_semsurf_export_to_syncobj_point(true, Some(GemObjectType::SemSurf), false),
            Err(ENOENT)
        );
        assert_eq!(
            validate_semsurf_export_to_syncobj_point(true, Some(GemObjectType::SemSurf), true),
            Ok(())
        );

        // 0x1e: DRM_NVIDIA_SYNCOBJ_GET_SYNCFD
        assert_eq!(validate_syncobj_get_syncfd(false, true), Err(EOPNOTSUPP));
        assert_eq!(validate_syncobj_get_syncfd(true, false), Err(ENOENT));
        assert_eq!(validate_syncobj_get_syncfd(true, true), Ok(()));
    }

    #[test]
    fn color_mgmt_validation_and_ctm_s31_32_to_csc_s15_16() {
        assert_eq!(validate_color_lut_blob(0), Ok(0));
        assert_eq!(validate_color_lut_blob(256 * 8), Ok(256));
        assert_eq!(validate_color_lut_blob(1024 * 8), Ok(1024));
        assert_eq!(validate_color_lut_blob(1025 * 8), Err(EINVAL));
        assert_eq!(validate_color_lut_blob(7), Err(EINVAL));
        assert_eq!(validate_color_lut_blob(12), Err(EINVAL));

        assert_eq!(validate_color_ctm_blob(0), Ok(false));
        assert_eq!(validate_color_ctm_blob(72), Ok(true));
        assert_eq!(validate_color_ctm_blob(71), Err(EINVAL));
        assert_eq!(validate_color_ctm_blob(96), Err(EINVAL));

        assert_eq!(validate_color_mgmt(0, 0, 0), Ok(()));
        assert_eq!(validate_color_mgmt(1024 * 8, 72, 256 * 8), Ok(()));
        assert_eq!(validate_color_mgmt(1025 * 8, 72, 256 * 8), Err(EINVAL));
        assert_eq!(validate_color_mgmt(256 * 8, 64, 256 * 8), Err(EINVAL));
        assert_eq!(validate_color_mgmt(256 * 8, 72, 9), Err(EINVAL));

        // S31.32 -> S15.16 conversion checks (matching stock nvidia-drm-crtc.c:240-286)
        const ONE_S31_32: u64 = 1u64 << 32;
        const HALF_S31_32: u64 = 1u64 << 31;
        const NEG_BIT: u64 = 1u64 << 63;
        assert_eq!(ctm_s31_32_to_csc_s15_16(0), 0);
        assert_eq!(ctm_s31_32_to_csc_s15_16(NEG_BIT), 0); // -0.0 -> 0
        assert_eq!(ctm_s31_32_to_csc_s15_16(ONE_S31_32), 0x0001_0000);
        assert_eq!(ctm_s31_32_to_csc_s15_16(NEG_BIT | ONE_S31_32), -0x0001_0000);
        assert_eq!(ctm_s31_32_to_csc_s15_16(HALF_S31_32), 0x0000_8000);
        assert_eq!(
            ctm_s31_32_to_csc_s15_16(NEG_BIT | HALF_S31_32),
            -0x0000_8000
        );
        // High integral truncation avoids sign-bit wrap in signed negation.
        assert_eq!(
            ctm_s31_32_to_csc_s15_16(NEG_BIT | 0x7fff_ffff_ffff_ffff),
            -0x7fff_ffff
        );

        // Warm night-light (hyprsunset-style) diagonal CTM: R=1.0, G=0.75, B=0.5, off-diag=0
        let night_light: [u64; 9] = [ONE_S31_32, 0, 0, 0, 3u64 << 30, 0, 0, 0, HALF_S31_32];
        assert_eq!(
            ctm_3x3_to_nvkms_csc(&night_light),
            [
                [0x0001_0000, 0, 0, 0],
                [0, 0x0000_c000, 0, 0],
                [0, 0, 0x0000_8000, 0],
            ]
        );
        assert_eq!(
            ctm_3x3_to_csc11_checked(&night_light),
            Ok([
                [0x0001_0000, 0, 0, 0],
                [0, 0x0000_c000, 0, 0],
                [0, 0, 0x0000_8000, 0],
            ])
        );
        // CSC11 21-bit S4.16 bounds: [-16.0, +16.0 - 2^-16] accepted; +16.0, +32.0, -32.0 rejected.
        assert!(ctm_coeff_fits_csc11(ONE_S31_32));
        assert!(ctm_coeff_fits_csc11(NEG_BIT | (16u64 << 32)));
        assert!(ctm_coeff_fits_csc11((16u64 << 32) - (1u64 << 16)));
        assert!(!ctm_coeff_fits_csc11(16u64 << 32));
        assert!(!ctm_coeff_fits_csc11(32u64 << 32));
        assert!(!ctm_coeff_fits_csc11(NEG_BIT | (32u64 << 32)));
        assert!(!ctm_coeff_fits_csc11(u64::MAX));
        let mut gain_32 = night_light;
        gain_32[0] = 32u64 << 32;
        assert_eq!(ctm_3x3_to_csc11_checked(&gain_32), Err(EINVAL));
    }

    fn finalize_edid_block(block: &mut [u8; 128]) {
        let mut sum = 0u8;
        for &b in &block[..127] {
            sum = sum.wrapping_add(b);
        }
        block[127] = 0u8.wrapping_sub(sum);
    }

    fn make_base_edid(ver: u8, rev: u8, features: u8, ext_count: u8) -> [u8; 128] {
        let mut b = [0u8; 128];
        b[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        b[18] = ver;
        b[19] = rev;
        b[24] = features;
        b[126] = ext_count;
        finalize_edid_block(&mut b);
        b
    }

    fn with_range_descriptor(mut b: [u8; 128], v_off_flags: u8, min_v: u8, max_v: u8) -> [u8; 128] {
        // Put 0xFD Display Range Limits descriptor in slot 1 (offset 72).
        let d = &mut b[72..90];
        d[0] = 0x00;
        d[1] = 0x00;
        d[2] = 0x00;
        d[3] = 0xFD;
        d[4] = v_off_flags;
        d[5] = min_v;
        d[6] = max_v;
        d[7] = 30;
        d[8] = 250;
        d[9] = 60;
        d[10] = 0x01; // Range limits only (DP Adaptive-Sync)
        finalize_edid_block(&mut b);
        b
    }

    fn make_cta_ext(data_block: &[u8]) -> [u8; 128] {
        let mut ext = [0u8; 128];
        ext[0] = 0x02; // CTA-861 extension
        ext[1] = 0x03; // Revision 3
        ext[2] = (4 + data_block.len()) as u8;
        ext[4..4 + data_block.len()].copy_from_slice(data_block);
        finalize_edid_block(&mut ext);
        ext
    }

    #[test]
    fn edid_vrr_detection_covers_dp_hdmi21_gsync_freesync_and_negatives() {
        // 1. DP 1.4 Adaptive-Sync (LG 27GL850 style: 48..144 Hz, EDID 1.4 continuous freq).
        // Must require DPCD 0x00007[6] (DP_MSA_TIMING_PAR_IGNORED) on DP/eDP sinks.
        let dp_144 = with_range_descriptor(make_base_edid(1, 4, 0x01, 0), 0x00, 48, 144);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &dp_144, false).capable);
        assert!(!parse_edid_vrr_caps(KMS_CONN_EDP, &dp_144, false).capable);
        assert_eq!(
            parse_edid_vrr_caps(KMS_CONN_DP, &dp_144, true),
            EdidVrrCaps {
                capable: true,
                min_vfreq: 48,
                max_vfreq: 144,
            }
        );
        // Same EDID on eDP is VRR-capable with MSA ignore, but VGA/DVI/VIRTUAL are never VRR-capable.
        assert!(parse_edid_vrr_caps(KMS_CONN_EDP, &dp_144, true).capable);
        assert!(!parse_edid_vrr_caps(KMS_CONN_VGA, &dp_144, true).capable);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DVI, &dp_144, true).capable);
        assert!(!parse_edid_vrr_caps(KMS_CONN_VIRTUAL, &dp_144, true).capable);
        // HDMI ignores bare 0xFD without HDMI 2.1 HF-VSDB / FreeSync / G-SYNC VSDB.
        assert!(!parse_edid_vrr_caps(KMS_CONN_HDMI, &dp_144, false).capable);

        // 2. DP 1.4a high-refresh >255 Hz (e.g. 48..360 Hz using EDID 1.4 +255 max offset flag 0x02).
        let dp_360 = with_range_descriptor(make_base_edid(1, 4, 0x01, 0), 0x02, 48, 105);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &dp_360, false).capable);
        assert_eq!(
            parse_edid_vrr_caps(KMS_CONN_DP, &dp_360, true),
            EdidVrrCaps {
                capable: true,
                min_vfreq: 48,
                max_vfreq: 360,
            }
        );

        // 3. Negatives: EDID 1.3 (no 1.4 continuous freq), missing feature bit, narrow 59..61 Hz, bad checksum.
        let edid_13 = with_range_descriptor(make_base_edid(1, 3, 0x01, 0), 0x00, 48, 144);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &edid_13, true).capable);
        let non_cont = with_range_descriptor(make_base_edid(1, 4, 0x00, 0), 0x00, 48, 144);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &non_cont, true).capable);
        let narrow = with_range_descriptor(make_base_edid(1, 4, 0x01, 0), 0x00, 59, 61);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &narrow, true).capable);
        let mut bad_csum = dp_144;
        bad_csum[127] ^= 0xFF;
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &bad_csum, true).capable);
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &dp_144[..64], true).capable);

        // 4. HDMI 2.1 Forum VSDB (Dell AW3225QF style: VRRmin=48, VRRmax=240 = 0x0F0).
        let base_ext1 = make_base_edid(1, 4, 0x00, 1);
        // Header: tag=3 (VSDB), len=10 -> 0x6A.
        // Payload: OUI D8 5D C4, ver=1, max_tmds=0x78, scdc=0x80, frl=0x40, flags=0x02,
        //          byte8: vrr_min=48 | (0 << 6) = 0x30, byte9: vrr_max_lo=240 = 0xF0.
        let hf_vsdb = [
            (3 << 5) | 10,
            0xD8,
            0x5D,
            0xC4,
            0x01,
            0x78,
            0x80,
            0x40,
            0x02,
            48,
            240,
        ];
        let ext_hf = make_cta_ext(&hf_vsdb);
        let mut hdmi21_edid = [0u8; 256];
        hdmi21_edid[..128].copy_from_slice(&base_ext1);
        hdmi21_edid[128..].copy_from_slice(&ext_hf);
        assert_eq!(
            parse_edid_vrr_caps(KMS_CONN_HDMI, &hdmi21_edid, false),
            EdidVrrCaps {
                capable: true,
                min_vfreq: 48,
                max_vfreq: 240,
            }
        );

        // HDMI 2.1 HF-VSDB with vrr_max=0 ("mode-derived max") is valid per HDMI 2.1a.
        let hf_vsdb_max0 = [
            (3 << 5) | 10,
            0xD8,
            0x5D,
            0xC4,
            0x01,
            0x78,
            0x80,
            0x40,
            0x00,
            40,
            0,
        ];
        let ext_hf0 = make_cta_ext(&hf_vsdb_max0);
        let mut hdmi21_max0 = [0u8; 256];
        hdmi21_max0[..128].copy_from_slice(&base_ext1);
        hdmi21_max0[128..].copy_from_slice(&ext_hf0);
        assert_eq!(
            parse_edid_vrr_caps(KMS_CONN_HDMI, &hdmi21_max0, false),
            EdidVrrCaps {
                capable: true,
                min_vfreq: 40,
                max_vfreq: 0,
            }
        );

        // HDMI 2.1 HF-VSDB with out-of-spec vrr_min=50 (>48) or vrr_max=75 (<100) rejected.
        let hf_vsdb_bad = [
            (3 << 5) | 10,
            0xD8,
            0x5D,
            0xC4,
            0x01,
            0x78,
            0x80,
            0x40,
            0x00,
            48,
            75,
        ];
        let ext_bad = make_cta_ext(&hf_vsdb_bad);
        let mut hdmi21_bad = [0u8; 256];
        hdmi21_bad[..128].copy_from_slice(&base_ext1);
        hdmi21_bad[128..].copy_from_slice(&ext_bad);
        assert!(!parse_edid_vrr_caps(KMS_CONN_HDMI, &hdmi21_bad, false).capable);

        // 5. AMD FreeSync VSDB on HDMI (OUI 00-00-1A, ver=1, 48..144 Hz); on DP requires MSA ignore.
        let fs_vsdb = [(3 << 5) | 7, 0x1A, 0x00, 0x00, 0x01, 0x01, 48, 144];
        let ext_fs = make_cta_ext(&fs_vsdb);
        let mut fs_edid = [0u8; 256];
        fs_edid[..128].copy_from_slice(&base_ext1);
        fs_edid[128..].copy_from_slice(&ext_fs);
        assert_eq!(
            parse_edid_vrr_caps(KMS_CONN_HDMI, &fs_edid, false),
            EdidVrrCaps {
                capable: true,
                min_vfreq: 48,
                max_vfreq: 144,
            }
        );
        assert!(!parse_edid_vrr_caps(KMS_CONN_DP, &fs_edid, false).capable);
        assert!(parse_edid_vrr_caps(KMS_CONN_DP, &fs_edid, true).capable);

        // 6. NVIDIA G-SYNC / VRR VSDB (OUI 00-04-4B, opcode=1, min=30 Hz).
        let nv_vsdb = [(3 << 5) | 5, 0x4B, 0x04, 0x00, 0x01, 30];
        let ext_nv = make_cta_ext(&nv_vsdb);
        let mut nv_edid = [0u8; 256];
        nv_edid[..128].copy_from_slice(&base_ext1);
        nv_edid[128..].copy_from_slice(&ext_nv);
        assert_eq!(
            parse_edid_vrr_caps(KMS_CONN_HDMI, &nv_edid, false),
            EdidVrrCaps {
                capable: true,
                min_vfreq: 30,
                max_vfreq: 0,
            }
        );
    }

    /// Reference IEEE-754 binary16 conversion of `x in [0.0, 1.0]` using `f64` for test oracle.
    fn ref_f64_to_fp16(x: f64) -> u16 {
        if x == 0.0 {
            return 0;
        }
        let bits = x.to_bits();
        let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
        let frac = bits & ((1u64 << 52) - 1);
        let sig = (1u64 << 52) | frac; // 53-bit significand
        if exp < -14 {
            // Subnormal binary16: shift right by (-14 - exp) + (52 - 10) = 28 - exp.
            let shift = (28 - exp) as u32;
            let q = sig >> shift;
            let rem = sig & ((1u64 << shift) - 1);
            let half = 1u64 << (shift - 1);
            let rounded = if rem > half || (rem == half && (q & 1) != 0) {
                q + 1
            } else {
                q
            };
            return rounded as u16;
        }
        let shift = 42u32; // 52 - 10
        let q = sig >> shift;
        let rem = sig & ((1u64 << shift) - 1);
        let half = 1u64 << (shift - 1);
        let mut rounded = if rem > half || (rem == half && (q & 1) != 0) {
            q + 1
        } else {
            q
        };
        let mut bexp = (exp + 15) as u16;
        if rounded >= 2048 {
            rounded >>= 1;
            bexp += 1;
        }
        (bexp << 10) | ((rounded as u16) & 0x03ff)
    }

    #[test]
    fn unorm16_to_fp16_is_bit_exact_for_all_65536_inputs() {
        assert_eq!(unorm16_to_fp16(0), 0x0000);
        assert_eq!(unorm16_to_fp16(0xFFFF), 0x3C00);
        for v in 0u32..=65535u32 {
            let expected = ref_f64_to_fp16((v as f64) / 65535.0);
            let got = unorm16_to_fp16(v as u16);
            assert_eq!(
                got, expected,
                "unorm16_to_fp16({v}) mismatch: got 0x{got:04x}, expected 0x{expected:04x}"
            );
        }
    }

    #[test]
    fn evo_lut_packing_csc_and_vrr_words_match_stock_620() {
        let mut olut = [0xAAu8; EVO_LUT_SURFACE_BYTES];
        let mut ilut = [0xAAu8; EVO_LUT_SURFACE_BYTES];

        // Buffer too small rejected.
        assert_eq!(pack_olut_direct10(&[], &mut olut[..100]), Err(EINVAL));
        assert_eq!(pack_ilut_direct10(&[], &mut ilut[..100]), Err(EINVAL));

        // 256-entry ramp (hyprsunset/X11 legacy size) resampled to 1024 + sentinel.
        let mut ramp256 = [DrmColorLutEntry::default(); 256];
        for (i, e) in ramp256.iter_mut().enumerate() {
            e.red = ((i as u32) * 65535 / 255) as u16;
            e.green = (((i as u32) * 32768) / 255) as u16;
            e.blue = 0x4000;
        }
        assert_eq!(pack_olut_direct10(&ramp256, &mut olut), Ok(()));
        // 32-byte VSS header is zeroed.
        assert!(olut[..32].iter().all(|&b| b == 0));
        // Entry 0 (offset 32): R=0, G=0, B=0x4000, Unused=0.
        assert_eq!(u16::from_le_bytes([olut[32], olut[33]]), 0);
        assert_eq!(u16::from_le_bytes([olut[34], olut[35]]), 0);
        assert_eq!(u16::from_le_bytes([olut[36], olut[37]]), 0x4000);
        assert_eq!(u16::from_le_bytes([olut[38], olut[39]]), 0);
        // Entry 1023 (offset (4+1023)*8 = 8216) and duplicated sentinel 1024 (offset 8224):
        let e1023_off = (EVO_LUT_VSS_HEADER_ENTRIES + 1023) * EVO_LUT_ENTRY_BYTES;
        let e1024_off = (EVO_LUT_VSS_HEADER_ENTRIES + 1024) * EVO_LUT_ENTRY_BYTES;
        assert_eq!(
            u16::from_le_bytes([olut[e1023_off], olut[e1023_off + 1]]),
            0xFFFF
        );
        assert_eq!(
            u16::from_le_bytes([olut[e1023_off + 2], olut[e1023_off + 3]]),
            0x8000
        );
        assert_eq!(
            u16::from_le_bytes([olut[e1023_off + 4], olut[e1023_off + 5]]),
            0x4000
        );
        assert_eq!(
            &olut[e1023_off..e1023_off + 8],
            &olut[e1024_off..e1024_off + 8]
        );

        // ILUT converts entries to IEEE-754 FP16 (0 -> 0x0000, 0xFFFF -> 0x3C00).
        assert_eq!(pack_ilut_direct10(&ramp256, &mut ilut), Ok(()));
        assert!(ilut[..32].iter().all(|&b| b == 0));
        assert_eq!(u16::from_le_bytes([ilut[32], ilut[33]]), 0x0000);
        assert_eq!(
            u16::from_le_bytes([ilut[e1023_off], ilut[e1023_off + 1]]),
            0x3C00
        );
        assert_eq!(
            &ilut[e1023_off..e1023_off + 8],
            &ilut[e1024_off..e1024_off + 8]
        );

        // CSC identity and 21-bit signed truncation.
        let id = [
            [0x0001_0000, 0, 0, 0],
            [0, 0x0001_0000, 0, 0],
            [0, 0, 0x0001_0000, 0],
        ];
        assert!(csc_is_identity(&id));
        let mut warm = id;
        warm[2][2] = 0x0000_8000;
        assert!(!csc_is_identity(&warm));
        assert_eq!(csc_coeff_hw_word(0x0001_0000), 0x0001_0000);
        assert_eq!(csc_coeff_hw_word(-0x0001_0000), 0x001F_0000);

        // VRR hardware method words (nvkms-evo3.c:6445-6510 / nvkms-vrr.c:588-600).
        assert_eq!(vrr_stall_lock_word(false), 0x0000_1000);
        assert_eq!(vrr_stall_lock_word(true), 0x0000_1005);
        assert_eq!(vrr_display_rate_word(false, 48), 0x0000_0000);
        assert_eq!(vrr_display_rate_word(true, 0), 0x0000_0001);
        assert_eq!(
            vrr_display_rate_word(true, 48),
            1 | (1 << 2) | (20_833 << 4)
        );
        // 2560x1440@144Hz (htotal=2720, vtotal=1481, pclk=580000 kHz, min=48 Hz):
        // frame_us ~ 6945 us, max_frame_us = 20833 us -> ext ~ 2960 lines.
        let ext = vrr_max_vblank_ext_lines(580_000, 2720, 1481, 48);
        assert!((2900..=3050).contains(&ext), "unexpected vblank ext: {ext}");
        assert_eq!(vrr_max_vblank_ext_lines(580_000, 2720, 1481, 0), 0);
    }
}
