//! Stage 1 GP106/GP106M pre-WPR1 prep, WPR1 composition/upload, and SEC2 HS ACR boot.
//!
//! Covers strictly Stage 1 of the GP106M bring-up sequence:
//! 1. Restore `FLUSH_ADDRESS_REGISTER` (`0x100c10`) if Devinit clobbered it.
//! 2. Conditionally run `nvidia/gp106/nvdec/scrubber.bin` on NVDEC when VPR (`0x100cd0[2] & 0x10`)
//!    or WPR2 (`0x100cd4[4..5]`) is still active.
//! 3. Conditionally run `nvidia/gp106/acr/ucode_unload.bin` on PMU when WPR1 is pre-locked.
//! 4. Compose a 4-client `[PMU, SEC2, FECS, GPCCS]` WPR1 image (reusing the matched 580 PMU/SEC2
//!    records from `gp104-runtime.fw` via `gp106_wpr`, or falling back to `linux-firmware`
//!    3-client `[SEC2, FECS, GPCCS]`) and upload primary + shadow copies via `mmu::pramin::Window`.
//! 5. Execute SEC2 HS ACR with `gp106_acr::patch_wpr`, verify mailbox and WPR1/WPR2 via
//!    `gp106_acr_verify`, and reset SEC2 if `SCTL.HSMODE` remains set.
//!
//! Large workspaces and firmware buffers stay heap-allocated and WPR client frames stay
//! `#[inline(never)]` so kernel stack usage stays well below the 1,024 B gate.

use crate::{
    acr_bringup::init_composed_in_place,
    devinit_bringup::HeapBuf,
    firmware_pack::{FirmwareFile, LoadedPack},
    gp104_pmu_i2c::{is_wpr_unlocked, Bus},
    gpu::{DevinitProgress, Gp104PmuI2cRecovery, GpuLease, LockedGpuRegisters},
    nvdec_bringup::{Notes, Storage},
};
use core::{
    ffi::c_void,
    mem::{self, MaybeUninit},
    ptr,
};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        acr_inputs::FLUSH_ADDRESS_REGISTER,
        acr_wpr_region,
        bar0_poll::is_pri_fault_word,
        falcon_imem::{self, Transfer},
        firmware_pack::Pack,
        firmware_unpack::{self, Workspace},
        gp106_acr::{self, WprRegion},
        gp106_acr_verify::{self, WprExpectation},
        gp106_wpr,
        legacy_hal::chip::ChipId,
        lsf_entry::{BootstrapOwner, Entry, Loader, Policy},
        lsf_image::{Layout, Signature},
        nvdec_hs_run as hs,
        pmu_i2c::{self, ReservedRange},
        registers::RegisterIo,
        wpr_blob::{self, Client, Composed, Image},
    },
    le::idx,
    mmu::{pramin, vram},
};

unsafe extern "C" {
    fn nv_rs_os_busy_us(microseconds: u32);
}

const PMC_ENABLE: u32 = 0x200;
const PMC_ENABLE_NVDEC: u32 = 1 << 15;

const NVDEC_BASE: u32 = hs::NVDEC_BASE;
const SEC2_BASE: u32 = gp106_acr_verify::BASE;
const PMU_BASE: u32 = 0x10_a000;
const FECS_BASE: u32 = 0x40_9000;
const GPCCS_BASE: u32 = 0x41_a000;

const SEC2_EMEMC0: u32 = SEC2_BASE + 0xac0;
const SEC2_EMEMD0: u32 = SEC2_BASE + 0xac4;
const SEC2_EMEM_BASE: u32 = 0x0100_0000;
const SEC2_DMA_CONTEXT: u32 = 6;

const VPR_INDEX_REG: u32 = 0x10_0cd0;
const WPR_INDEX_REG: u32 = acr_wpr_region::INDEXED_REGISTER;
const BL_MAGIC: u32 = 0x3b1d_14f0;
const NVFW_BIN_MAGIC: u32 = 0x10de;
const ACR_SENTINEL_MB0: u32 = 0xcafe_beef;
/// `linux-firmware`'s `nvidia/gp106/acr/ucode_unload.bin` (symlinked to `gp102`)
/// acquires `NV_PSEC_MUTEX(3)` (`0x87a5c`), resets SEC2 via `NV_PMC_ENABLE` bit 14
/// (wiping `0x87a5c`) and unlocks WPR1 with status `0`, then fails its final mutex
/// release check with `0x1d` and writes `0x1d` to `PMU MAILBOX0` strictly when all
/// earlier unload steps returned `0` (matching Linux `nouveau` `gp102_acr_unload_fwif`
/// `boot_mbox0 = 0x1d`; stock divergence SD-2774).
const ACR_UNLOAD_MB0_NOUVEAU_OK: u32 = 0x1d;

/// Placed inside the top 48 MiB already reserved by `legacy_vram_window`
/// (below the top 1 MiB VBIOS/firmware reservation).
const WPR_PRIMARY_OFFSET_FROM_TOP: u64 = 0x0040_0000;
const WPR_SHADOW_OFFSET_FROM_TOP: u64 = 0x0060_0000;
const WPR_MAX_ALLOC_BYTES: u64 = WPR_SHADOW_OFFSET_FROM_TOP - WPR_PRIMARY_OFFSET_FROM_TOP;
const MIN_STAGE1_VRAM_BYTES: u64 = 0x0400_0000;
const ZERO_PAGE_BYTES: usize = 0x1000;

const FW_FECS_BL: usize = 0;
const FW_FECS_INST: usize = 1;
const FW_FECS_DATA: usize = 2;
const FW_FECS_SIG: usize = 3;
const FW_GPCCS_BL: usize = 4;
const FW_GPCCS_INST: usize = 5;
const FW_GPCCS_DATA: usize = 6;
const FW_GPCCS_SIG: usize = 7;
const FW_REQUIRED_COUNT: usize = 8;

const FW_NVDEC_SCRUBBER: usize = 8;
const FW_ACR_LOAD: usize = 9;
const FW_ACR_UNLOAD: usize = 10;
const FW_SEC2_DESC: usize = 11;
const FW_SEC2_IMAGE: usize = 12;
const FW_SEC2_SIG: usize = 13;
const FW_COUNT: usize = 14;

const FW_PATHS: [&[u8]; FW_COUNT] = [
    b"nvidia/gp106/gr/fecs_bl.bin\0",
    b"nvidia/gp106/gr/fecs_inst.bin\0",
    b"nvidia/gp106/gr/fecs_data.bin\0",
    b"nvidia/gp106/gr/fecs_sig.bin\0",
    b"nvidia/gp106/gr/gpccs_bl.bin\0",
    b"nvidia/gp106/gr/gpccs_inst.bin\0",
    b"nvidia/gp106/gr/gpccs_data.bin\0",
    b"nvidia/gp106/gr/gpccs_sig.bin\0",
    b"nvidia/gp106/nvdec/scrubber.bin\0",
    b"nvidia/gp106/acr/ucode_load.bin\0",
    b"nvidia/gp106/acr/ucode_unload.bin\0",
    b"nvidia/gp106/sec2/desc-1.bin\0",
    b"nvidia/gp106/sec2/image-1.bin\0",
    b"nvidia/gp106/sec2/sig-1.bin\0",
];

type SlotArray = [Option<FirmwareFile>; FW_COUNT];

struct SlotStore {
    slots: SlotArray,
    errs: [i32; FW_COUNT],
}

/// Heap-backed Stage 1 GP106 firmware handles (`Storage` avoids moving `[Option<FirmwareFile>; 14]`
/// and per-slot acquisition errors across the kernel stack), preserving the exact acquisition error
/// of every slot so startup and recovery distinguish genuine absence (`-ENOENT`) from operational
/// failures (`-ENOMEM`, `-EIO`, etc.).
pub(crate) struct Gp106Stage1Firmware {
    storage: Storage,
}

impl Gp106Stage1Firmware {
    fn empty() -> Result<Self, i32> {
        let storage = Storage::zeroed(mem::size_of::<SlotStore>())
            .filter(|s| s.aligned_for::<SlotStore>())
            .ok_or(-12)?;
        let ptr = storage.pointer.cast::<SlotStore>().as_ptr();
        // SAFETY: `storage` is exclusively owned, aligned, and sized for `SlotStore`; initialize
        // every slot to `None` and every error to `-ENOENT` (`-2`) before creating `Self`.
        unsafe {
            let slots_ptr = ptr::addr_of_mut!((*ptr).slots).cast::<Option<FirmwareFile>>();
            let errs_ptr = ptr::addr_of_mut!((*ptr).errs).cast::<i32>();
            for i in 0..FW_COUNT {
                ptr::write(slots_ptr.add(i), None);
                ptr::write(errs_ptr.add(i), -2);
            }
        }
        Ok(Self { storage })
    }

    /// Request the required GP106 GR firmware files plus optional NVDEC/ACR/SEC2 files
    /// in sleepable process context before taking the BAR0 register lock.
    ///
    /// Returns `Err(-12)` if the heap slot array cannot be allocated so recovery does not
    /// misclassify allocation failure as an absent standalone unloader.
    ///
    /// # Safety
    /// `pci` must be the live adapter token of the calling owner, and the caller must be
    /// in sleepable process context without spinlocks held.
    #[inline(never)]
    pub(crate) unsafe fn request(pci: *mut c_void) -> Result<Self, i32> {
        let mut fw = Self::empty()?;
        for (idx_slot, path) in FW_PATHS.iter().enumerate() {
            // SAFETY: caller upholds `FirmwareFile::request` preconditions and `path` is NUL-terminated.
            match unsafe { FirmwareFile::request(pci, path.as_ptr()) } {
                Ok(owned) => {
                    let store = fw.store_mut();
                    store.slots[idx_slot] = Some(owned);
                    store.errs[idx_slot] = 0;
                }
                Err(err) => {
                    fw.store_mut().errs[idx_slot] = match err {
                        crate::firmware_pack::RequestError::Loader(code) => code,
                        crate::firmware_pack::RequestError::NoData => -5,
                    };
                }
            }
        }
        Ok(fw)
    }

    /// True when all required GP106 GR Falcon boot images (`FECS`/`GPCCS`) were loaded.
    /// Recovery/retirement callers only need `FW_ACR_UNLOAD` and do not require GR files.
    pub(crate) fn has_boot_gr_fw(&self) -> bool {
        (0..FW_REQUIRED_COUNT).all(|i| self.slots()[i].is_some())
    }

    /// Returns the first non-`-ENOENT` acquisition error across the given firmware slots.
    fn first_unexpected_err(&self, indices: &[usize]) -> Option<i32> {
        let errs = &self.store().errs;
        for &i in indices {
            if let Some(&err) = errs.get(i)
                && err != 0
                && err != -2
            {
                return Some(err);
            }
        }
        None
    }

    /// Returns the first non-`-ENOENT` acquisition error among required GR boot files (`FECS`/`GPCCS`).
    pub(crate) fn boot_gr_error(&self) -> Option<i32> {
        const GR_BOOT_INDICES: [usize; FW_REQUIRED_COUNT] = [
            FW_FECS_BL,
            FW_FECS_INST,
            FW_FECS_DATA,
            FW_FECS_SIG,
            FW_GPCCS_BL,
            FW_GPCCS_INST,
            FW_GPCCS_DATA,
            FW_GPCCS_SIG,
        ];
        self.first_unexpected_err(&GR_BOOT_INDICES)
    }

    fn slot_err(&self, index: usize) -> i32 {
        self.store().errs.get(index).copied().unwrap_or(-2)
    }

    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self::empty().expect("test firmware storage")
    }

    #[cfg(test)]
    pub(crate) fn with_unload_err_for_test(mut self, err: i32) -> Self {
        self.store_mut().errs[FW_ACR_UNLOAD] = err;
        self
    }

    fn store(&self) -> &SlotStore {
        // SAFETY: `storage` was initialized as a valid `SlotStore` in `empty` and stays alive until `Drop`.
        unsafe { self.storage.pointer.cast::<SlotStore>().as_ref() }
    }

    fn store_mut(&mut self) -> &mut SlotStore {
        // SAFETY: `self` has exclusive access to the initialized `SlotStore` inside `storage`.
        unsafe { self.storage.pointer.cast::<SlotStore>().as_mut() }
    }

    fn slots(&self) -> &SlotArray {
        &self.store().slots
    }

    fn bytes(&self, index: usize) -> Option<&[u8]> {
        self.slots().get(index)?.as_ref().map(FirmwareFile::bytes)
    }
}

impl Drop for Gp106Stage1Firmware {
    fn drop(&mut self) {
        let ptr = self.storage.pointer.cast::<SlotStore>().as_ptr();
        // SAFETY: `storage` holds an initialized `SlotStore`; drop it once before `Storage::drop` frees memory.
        unsafe { ptr::drop_in_place(ptr) };
    }
}

#[derive(Clone, Copy)]
struct Stage1FwErrors {
    scrubber: i32,
    ucode_load: i32,
    unload: i32,
    sec2_fallback: Option<i32>,
}

impl Stage1FwErrors {
    fn from_fw(fw: &Gp106Stage1Firmware) -> Self {
        Self {
            scrubber: fw.slot_err(FW_NVDEC_SCRUBBER),
            ucode_load: fw.slot_err(FW_ACR_LOAD),
            unload: fw.slot_err(FW_ACR_UNLOAD),
            sec2_fallback: fw.first_unexpected_err(&[FW_SEC2_DESC, FW_SEC2_IMAGE, FW_SEC2_SIG]),
        }
    }

    #[cfg(test)]
    const fn enoent() -> Self {
        Self {
            scrubber: -2,
            ucode_load: -2,
            unload: -2,
            sec2_fallback: None,
        }
    }

    #[cfg(test)]
    const fn with_unload(unload: i32) -> Self {
        Self {
            unload,
            ..Self::enoent()
        }
    }
}

/// Reason GP106 Stage 1 ACR declined and fell back cleanly to legacy HS ACR.
/// Encoded into `NOTE_LEGACY_STAGE1_SKIP` (`0x4c47_0026`) via [`encode_stage1_skip_note`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum Stage1SkipReason {
    /// `select_gp106_stage1_fw`: Stage 1 firmware bundle or VRAM size unavailable.
    NoStage1Input = 1,
    /// `stage1_vram_carve_constraints`: InfoROM PBL / reserved-range carve proof unavailable.
    CarveConstraintsUnavailable = 2,
    /// `run_stage1_acr`: standalone GP106 GR boot firmware (`fecs`/`gpccs`) missing.
    MissingGrFirmware = 3,
    /// `stage1_preflight_io`: WPR1 placement declined (VRAM window/alignment/carve).
    PlacementDeclined = 4,
    /// `stage1_preflight_io`: ACR loader (`gp106` pack or `ucode_load.bin`) missing.
    MissingAcrLoader = 5,
    /// `stage1_preflight_io`: ACR unloader (`ucode_unload.bin` or pack unload) missing.
    MissingAcrUnloader = 6,
    /// `stage1_preflight_io`: neither 4-client runtime pack nor standalone SEC2 fallback present.
    MissingClients = 7,
    /// `stage1_preflight_io`: client set / ACR loader combination unsupported (`stage1_firmware_ready`).
    UnsupportedClientSet = 8,
    /// `stage1_preflight_io`: WPR1 is already owned-locked and standalone `ucode_unload.bin` is missing.
    OwnedLockedNeedsUnload = 9,
}

#[inline]
pub(crate) const fn encode_stage1_skip_note(reason: Stage1SkipReason, detail: u16) -> u32 {
    ((reason as u32) << 16) | (detail as u32)
}

/// Non-error outcome of [`run_stage1_acr`]: either Stage 1 ran or it declined cleanly
/// with a diagnostic [`Stage1SkipReason`] so the caller can log it before legacy fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage1Outcome {
    Ran(Stage1Result),
    Skipped(Stage1SkipReason),
}

/// Outcome of Stage 1 GP106 ACR bring-up for `adapter_start` and Stage 2+.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Stage 2 consumes `wpr_primary`, `alloc_bytes`, `has_pmu`, `sec2_ls_ready`.
pub(crate) struct Stage1Result {
    pub wpr_primary: u64,
    pub alloc_bytes: u32,
    pub mailbox0: u32,
    pub wpr1_locked: bool,
    pub has_pmu: bool,
    pub pmu_ls_ready: bool,
    pub sec2_ls_ready: bool,
}

struct LockedIo<'a> {
    guard: &'a mut LockedGpuRegisters,
}

impl RegisterIo for LockedIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
}

impl acr_wpr_region::Services for LockedIo<'_> {
    fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }

    fn log_region(&mut self, _module: u32, _location: u32, _region: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

/// Relative-offset adapter allowing `falcon_imem::load` to target NVDEC, PMU, or SEC2.
struct RelativeIo<'a, R: RegisterIo> {
    inner: &'a mut R,
    base: u32,
}

impl<R: RegisterIo> RegisterIo for RelativeIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.inner.read32(self.base.wrapping_add(offset))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.inner.write32(self.base.wrapping_add(offset), value)
    }
}

#[derive(Clone, Copy)]
enum ClientImage<'a> {
    Bytes(&'a [u8]),
    Packed(nv_rs_core::gpu::firmware_pack::Record<'a>),
}

impl<'a> ClientImage<'a> {
    fn len_u32(self) -> Result<u32, i32> {
        match self {
            Self::Bytes(b) => u32::try_from(b.len()).map_err(|_| -22),
            Self::Packed(r) => Ok(r.header.decoded_size),
        }
    }

    fn into_wpr(self) -> Image<'a> {
        match self {
            Self::Bytes(b) => Image::Bytes(b),
            Self::Packed(r) => Image::Packed(r),
        }
    }
}

fn align256(n: usize) -> Option<u32> {
    let aligned = n.checked_add(0xff)? & !0xff;
    u32::try_from(aligned).ok()
}

fn vpr_scrub_needed(vpr_idx2: u32, wpr2_lo: u32, wpr2_hi: u32) -> bool {
    let vpr_in_use = (vpr_idx2 & 0x10) != 0;
    // Match `acr_wpr_region::read_region` + `is_wpr_unlocked`: reversed bounds
    // (`wpr2_lo > wpr2_hi`) and power-on empty `(0, 0)` (`Region { start: 0, end: 0x1_ffff }`)
    // are unlocked; any valid non-empty range — including zero-based `(0, hi > 0)` — is active.
    let wpr2_active = wpr2_lo <= wpr2_hi && wpr2_hi != 0;
    vpr_in_use || wpr2_active
}

/// Computes `(wpr_primary, wpr_shadow)` below VRAM top only when both complete
/// `WPR_MAX_ALLOC_BYTES` slots lie strictly above `legacy_vram_window`'s RM
/// allocator cursor (`vram_cursor`) and are disjoint from every InfoROM PBL
/// retired 4 KiB page and every caller-supplied reserved VRAM range. Fails
/// closed (`None`) when `retired_pages` is `None` (constraints could not be verified).
fn stage1_wpr_placement(
    vram_bytes: u64,
    retired_pages: Option<&[u64]>,
    reserved_ranges: &[ReservedRange],
) -> Option<(u64, u64)> {
    let retired = retired_pages?;
    if vram_bytes < MIN_STAGE1_VRAM_BYTES {
        return None;
    }
    let (vram_cursor, _, _) = vram::legacy_vram_window(ChipId::Gp106, vram_bytes);
    let wpr_primary = vram_bytes.checked_sub(WPR_PRIMARY_OFFSET_FROM_TOP)?;
    let wpr_shadow = vram_bytes.checked_sub(WPR_SHADOW_OFFSET_FROM_TOP)?;
    if wpr_shadow < vram_cursor || wpr_primary <= wpr_shadow {
        return None;
    }
    if !pmu_i2c::range_is_clear(wpr_primary, WPR_MAX_ALLOC_BYTES, retired, reserved_ranges)
        || !pmu_i2c::range_is_clear(wpr_shadow, WPR_MAX_ALLOC_BYTES, retired, reserved_ranges)
    {
        return None;
    }
    Some((wpr_primary, wpr_shadow))
}

/// Selects the first firmware pack that actually carries GP106 ACR records so a
/// valid legacy pack without GP106 records cannot mask a matching runtime pack.
fn select_gp106_acr_pack<'p, 'a>(
    legacy: Option<&'p Pack<'a>>,
    runtime: Option<&'p Pack<'a>>,
) -> Option<&'p Pack<'a>> {
    legacy
        .filter(|p| gp106_acr::records_present(p))
        .or_else(|| runtime.filter(|p| gp106_acr::records_present(p)))
}

struct PriCheckedIo<'a, R>(&'a mut R);

impl<R: RegisterIo> RegisterIo for PriCheckedIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let word = self.0.read32(offset)?;
        if is_pri_fault_word(word) {
            return Err(NvStatus(0xffff));
        }
        Ok(word)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}

impl<R: acr_wpr_region::Services> acr_wpr_region::Services for PriCheckedIo<'_, R> {
    fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
        self.0.nv031156()
    }

    fn log_region(&mut self, module: u32, location: u32, region: u32) -> Result<(), NvStatus> {
        self.0.log_region(module, location, region)
    }
}

/// Validated PMU/SEC2 client assets retained from preflight so composition uses the
/// exact same firmware path without re-parsing or diverging after hardware mutations.
/// Written in place into heap `Storage` to keep kernel stack frames small and avoid
/// large aggregate moves (`memcpy`).
struct Stage1Clients<'a> {
    pmu_sig: Option<Signature<'a>>,
    pmu_ldr: Option<Loader>,
    pmu_img: Option<ClientImage<'a>>,
    pmu_args: u32,
    sec2_sig: Signature<'a>,
    sec2_ldr: Loader,
    sec2_img: ClientImage<'a>,
    sec2_args: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stage1Preflight {
    wpr_primary: u64,
    wpr_shadow: u64,
    need_scrub: bool,
    need_unload: bool,
    has_pmu: bool,
    pmu_hwcfg: u32,
    sec2_hwcfg: u32,
}

#[inline]
fn read_checked_u32_io<I: RegisterIo>(io: &mut I, reg: u32) -> Result<u32, i32> {
    PriCheckedIo(io).read32(reg).map_err(|_| -5)
}

#[inline]
fn read_checked_u32_guard(guard: &mut LockedGpuRegisters, reg: u32) -> Result<u32, i32> {
    let mut io = LockedIo { guard };
    read_checked_u32_io(&mut io, reg)
}

#[inline]
fn checked_dmem_bytes(hwcfg: u32) -> Option<u32> {
    if is_pri_fault_word(hwcfg) {
        None
    } else {
        Some(wpr_blob::dmem_bytes(hwcfg))
    }
}

#[inline(never)]
fn resolve_stage1_clients_into<'a>(
    runtime_pack: Option<&Pack<'a>>,
    pmu_hwcfg: u32,
    sec2_hwcfg: u32,
    sec2_fallback: Option<(&'a [u8], &'a [u8], &'a [u8])>,
    ws: &mut Workspace,
    out: &mut MaybeUninit<Stage1Clients<'a>>,
) -> Result<Option<bool>, i32> {
    let ptr = out.as_mut_ptr();
    if let Some(pack) = runtime_pack {
        let present_count = [
            gp106_wpr::PMU_SIGNATURE,
            gp106_wpr::PMU_LOADER,
            gp106_wpr::PMU_IMAGE,
            gp106_wpr::SEC2_SIGNATURE,
            gp106_wpr::SEC2_LOADER,
            gp106_wpr::SEC2_IMAGE,
        ]
        .into_iter()
        .filter(|&addr| pack.descriptor(addr).is_some())
        .count();
        if present_count > 0 {
            // Partial GP106 client records in a runtime pack are malformed — propagate
            // `-EINVAL` rather than silently downgrading to 3-client or legacy ACR.
            if present_count != 6 {
                return Err(-22);
            }
            let (Some(pmu_dmem), Some(sec2_dmem)) = (
                checked_dmem_bytes(pmu_hwcfg),
                checked_dmem_bytes(sec2_hwcfg),
            ) else {
                return Err(-5);
            };
            if pmu_dmem < 0x30 || sec2_dmem < 0x78 {
                return Err(-5);
            }
            let scratch_len = gp106_wpr::scratch_bytes(pack).map_err(|_| -22)?;
            if scratch_len == 0 {
                return Err(-22);
            }
            let mut scratch = HeapBuf::alloc(scratch_len).ok_or(-12)?;
            let ps = parse_packed_signature(
                pack,
                gp106_wpr::PMU_SIGNATURE,
                wpr_blob::FALCON_PMU,
            )?;
            let pl = decode_packed_loader(
                pack,
                gp106_wpr::PMU_LOADER,
                ws,
                scratch.as_mut_slice(),
            )?;
            let pi = pack.descriptor(gp106_wpr::PMU_IMAGE).ok_or(-22)?;
            if pi.header.decoded_size == 0 {
                return Err(-22);
            }
            let ss = parse_packed_signature(
                pack,
                gp106_wpr::SEC2_SIGNATURE,
                wpr_blob::FALCON_SEC2,
            )?;
            let sl = decode_packed_loader(
                pack,
                gp106_wpr::SEC2_LOADER,
                ws,
                scratch.as_mut_slice(),
            )?;
            let si = pack.descriptor(gp106_wpr::SEC2_IMAGE).ok_or(-22)?;
            if si.header.decoded_size == 0 {
                return Err(-22);
            }
            // SAFETY: `ptr` comes from an exclusively borrowed `&mut MaybeUninit<Stage1Clients>`;
            // every field is initialized in place without moving the struct through the stack.
            unsafe {
                ptr::addr_of_mut!((*ptr).pmu_sig).write(Some(ps));
                ptr::addr_of_mut!((*ptr).pmu_ldr).write(Some(pl));
                ptr::addr_of_mut!((*ptr).pmu_img).write(Some(ClientImage::Packed(pi)));
                ptr::addr_of_mut!((*ptr).pmu_args).write(pmu_dmem.wrapping_sub(0x30));
                ptr::addr_of_mut!((*ptr).sec2_sig).write(ss);
                ptr::addr_of_mut!((*ptr).sec2_ldr).write(sl);
                ptr::addr_of_mut!((*ptr).sec2_img).write(ClientImage::Packed(si));
                ptr::addr_of_mut!((*ptr).sec2_args).write(sec2_dmem.wrapping_sub(0x78));
            }
            return Ok(Some(true));
        }
    }
    let Some((desc, img, sig_b)) = sec2_fallback else {
        return Ok(None);
    };
    if img.is_empty() {
        return Err(-22);
    }
    let sec2_sig = Signature::parse(sig_b).map_err(|_| -22)?;
    if sec2_sig.falcon_id() != wpr_blob::FALCON_SEC2 {
        return Err(-22);
    }
    let sec2_ldr = Loader::parse(desc).map_err(|_| -22)?;
    // SAFETY: `ptr` comes from an exclusively borrowed `&mut MaybeUninit<Stage1Clients>`;
    // every field is initialized in place without moving the struct through the stack.
    unsafe {
        ptr::addr_of_mut!((*ptr).pmu_sig).write(None);
        ptr::addr_of_mut!((*ptr).pmu_ldr).write(None);
        ptr::addr_of_mut!((*ptr).pmu_img).write(None);
        ptr::addr_of_mut!((*ptr).pmu_args).write(0);
        ptr::addr_of_mut!((*ptr).sec2_sig).write(sec2_sig);
        ptr::addr_of_mut!((*ptr).sec2_ldr).write(sec2_ldr);
        ptr::addr_of_mut!((*ptr).sec2_img).write(ClientImage::Bytes(img));
        ptr::addr_of_mut!((*ptr).sec2_args).write(SEC2_EMEM_BASE);
    }
    Ok(Some(false))
}

fn stage1_firmware_ready(has_pmu: bool, has_580_acr_pack: bool, has_ucode_load: bool) -> bool {
    if has_pmu {
        has_580_acr_pack || has_ucode_load
    } else {
        has_ucode_load
    }
}

#[inline(never)]
fn read_wpr1_region_checked_io<R: RegisterIo + acr_wpr_region::Services>(
    io: &mut R,
) -> Result<acr_wpr_region::Region, i32> {
    let mut checked = PriCheckedIo(io);
    acr_wpr_region::read_region(&mut checked, 1)
        .map_err(|_| -5)?
        .map_err(|_| -5)
}

/// Reads WPR1 bounds under an already-held register guard through `PriCheckedIo`
/// so a `0xbad*` / `u32::MAX` PRI-fault word on either bound cannot decode as
/// reversed/unlocked `(0, 0)` and drop WPR1 ownership.
#[inline(never)]
pub(crate) fn read_wpr1_region_checked_under_guard(
    guard: &mut LockedGpuRegisters,
) -> Result<acr_wpr_region::Region, i32> {
    let mut io = LockedIo { guard };
    read_wpr1_region_checked_io(&mut io)
}

#[inline(never)]
fn read_vpr_wpr2_state_io<R: RegisterIo>(io: &mut R) -> Result<(u32, u32, u32), i32> {
    io.write32(VPR_INDEX_REG, 2).map_err(|_| -5)?;
    let vpr_idx2 = read_checked_u32_io(io, VPR_INDEX_REG)?;
    io.write32(WPR_INDEX_REG, 4).map_err(|_| -5)?;
    let wpr2_lo_raw = read_checked_u32_io(io, WPR_INDEX_REG)?;
    io.write32(WPR_INDEX_REG, 5).map_err(|_| -5)?;
    let wpr2_hi_raw = read_checked_u32_io(io, WPR_INDEX_REG)?;
    Ok((vpr_idx2, wpr2_lo_raw >> 4, wpr2_hi_raw >> 4))
}

fn verify_nvdec_vpr_scrub_outcome(
    halted: bool,
    mb0_res: Result<u32, i32>,
    mb1_res: Result<u32, i32>,
    post_state: Result<(u32, u32, u32), i32>,
) -> Result<(), i32> {
    if !halted {
        return Err(-110);
    }
    // Stock HS NVDEC scrubber clears `MAILBOX0` from `ACR_SENTINEL_MB0` (`0xcafe_beef`)
    // to `0` (`FLCN_OK`) on success; transport/PRI errors on either mailbox, unchanged
    // sentinel, or any non-zero `MAILBOX0` error status fail closed.
    let mb0 = mb0_res?;
    let _mb1 = mb1_res?;
    if mb0 != 0 {
        return Err(-5);
    }
    let (vpr_after, wpr2_lo_after, wpr2_hi_after) = post_state?;
    if vpr_scrub_needed(vpr_after, wpr2_lo_after, wpr2_hi_after) {
        return Err(-5);
    }
    Ok(())
}

fn finalize_pmu_hs_unload_outcome(
    halted: bool,
    mb0_res: Result<u32, i32>,
    post_wpr1: Option<acr_wpr_region::Region>,
    pmu_hs_exit: Result<u32, i32>,
) -> Result<(), i32> {
    if !halted {
        let _ = pmu_hs_exit?;
        return Err(-110);
    }
    // Stock divergence SD-2774: standalone `nvidia/gp106/acr/ucode_unload.bin`
    // writes `0x1d` on clean WPR1 unlock (only when every earlier unload step
    // returned `0`); WPR1 unlock and HS exit are still verified below.
    if !matches!(mb0_res, Ok(0 | ACR_UNLOAD_MB0_NOUVEAU_OK)) {
        let _ = pmu_hs_exit?;
        return Err(-5);
    }
    let Some(post) = post_wpr1 else {
        let _ = pmu_hs_exit?;
        return Err(-5);
    };
    if !is_wpr_unlocked(post) {
        let _ = pmu_hs_exit?;
        return Err(-5);
    }
    pmu_hs_exit.map(|_| ())
}

/// Error returned by [`run_stage1_acr`] and `run_sec2_hs_acr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stage1Error {
    pub(crate) errno: i32,
    /// `true` only when SEC2 was either never started or was confirmed halted
    /// and out of HS mode. When `false`, startup rollback must NOT run
    /// standalone PMU WPR1 unload while SEC2 may still be executing against
    /// WPR1, and must instead retain the WPR1 recovery obligation.
    pub(crate) sec2_stopped: bool,
}

impl Stage1Error {
    const fn stopped(errno: i32) -> Self {
        Self {
            errno,
            sec2_stopped: true,
        }
    }

    const fn unconfirmed_sec2(errno: i32) -> Self {
        Self {
            errno,
            sec2_stopped: false,
        }
    }
}

fn finalize_sec2_hs_acr_outcome(
    halted: bool,
    mb_status: NvStatus,
    wpr_verify: NvStatus,
    sec2_reset_err: Option<i32>,
) -> Result<(), Stage1Error> {
    let sec2_stopped = halted && sec2_reset_err.is_none();
    if !halted {
        return Err(Stage1Error {
            errno: -110,
            sec2_stopped,
        });
    }
    if mb_status != NvStatus::OK || wpr_verify != NvStatus::OK {
        return Err(Stage1Error {
            errno: -5,
            sec2_stopped,
        });
    }
    if let Some(errno) = sec2_reset_err {
        return Err(Stage1Error {
            errno,
            sec2_stopped,
        });
    }
    Ok(())
}

/// Reads and classifies WPR1 ownership, failing closed with `-EBUSY` (`-16`)
/// when a pre-existing/foreign locked WPR1 is present without `WPR_OWNED`.
fn check_wpr1_ownership_io<R: RegisterIo + acr_wpr_region::Services>(
    io: &mut R,
    recovery: crate::gpu::Gp104PmuI2cRecovery,
) -> Result<crate::gp104_pmu_i2c::ExistingWpr, i32> {
    let pre_wpr1 = read_wpr1_region_checked_io(io)?;
    let kind = crate::gp104_pmu_i2c::classify_existing_wpr(pre_wpr1, recovery);
    if kind == crate::gp104_pmu_i2c::ExistingWpr::ForeignLocked {
        return Err(-16);
    }
    Ok(kind)
}

/// Reads and classifies WPR1 ownership under an already-held register guard,
/// claiming any waiting GP104 recovery record for this die first so an owned
/// stale WPR1 is never misclassified as foreign, and failing closed with
/// `-EBUSY` (`-16`) when a foreign-owned locked WPR1 is present.
#[inline(never)]
pub(crate) fn check_wpr1_ownership_under_guard(
    guard: &mut LockedGpuRegisters,
) -> Result<crate::gp104_pmu_i2c::ExistingWpr, i32> {
    guard.check_or_claim_gp104_recovery()?;
    let recovery = guard.gp104_pmu_i2c_recovery();
    let mut io = LockedIo { guard };
    check_wpr1_ownership_io(&mut io, recovery)
}

/// Reads VPR/WPR2 hardware state and fails closed with `Err(...)` whenever scrubbing
/// is required and standalone `scrubber.bin` is absent, so callers never fall back to
/// legacy HS ACR without satisfying the scrub prerequisite.
#[inline(never)]
fn check_vpr_scrub_prerequisite_io<R: RegisterIo>(
    io: &mut R,
    has_scrubber: bool,
    scrubber_err: i32,
) -> Result<bool, i32> {
    let (vpr_idx2, wpr2_lo, wpr2_hi) = read_vpr_wpr2_state_io(io)?;
    let need_scrub = vpr_scrub_needed(vpr_idx2, wpr2_lo, wpr2_hi);
    if need_scrub && !has_scrubber {
        return Err(if scrubber_err < 0 { scrubber_err } else { -2 });
    }
    Ok(need_scrub)
}

#[inline]
fn fallback_or_scrub_err(
    need_scrub: bool,
    reason: Stage1SkipReason,
) -> Result<Result<Stage1Preflight, Stage1SkipReason>, i32> {
    if need_scrub {
        Err(-2)
    } else {
        Ok(Err(reason))
    }
}

/// Validates VRAM placement, parsed PMU/SEC2 clients, ACR loader availability, and optional
/// pre-WPR1 scrubber/unload prerequisites before performing any destructive hardware writes.
/// On `Ok(Ok(_))`, every field of `clients_out` has been initialized in place.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn stage1_preflight_io<'a, R: RegisterIo + acr_wpr_region::Services>(
    io: &mut R,
    vram_bytes: u64,
    retired_pages: Option<&[u64]>,
    reserved_ranges: &[ReservedRange],
    runtime_pack: Option<&Pack<'a>>,
    acr_pack: Option<&Pack<'a>>,
    sec2_fallback: Option<(&'a [u8], &'a [u8], &'a [u8])>,
    has_ucode_load: bool,
    has_scrubber: bool,
    has_unload: bool,
    fw_errs: Stage1FwErrors,
    has_pack_unload: bool,
    recovery: crate::gpu::Gp104PmuI2cRecovery,
    ws: &mut Workspace,
    clients_out: &mut MaybeUninit<Stage1Clients<'a>>,
) -> Result<Result<Stage1Preflight, Stage1SkipReason>, i32> {
    // Propagate any non-`-ENOENT` standalone `ucode_unload.bin` acquisition error
    // before declining to legacy ACR (even when the runtime pack has no unloader).
    if !has_unload && fw_errs.unload != -2 {
        return Err(fw_errs.unload);
    }
    // Check the VPR/WPR2 scrub prerequisite before ANY `Skipped` fallback return
    // (missing placement, ACR loader, unloader, or SEC2/PMU clients) so `adapter_start`
    // can never fall through to legacy HS ACR while VPR/WPR2 requires scrubbing.
    let need_scrub = check_vpr_scrub_prerequisite_io(io, has_scrubber, fw_errs.scrubber)?;
    let Some((wpr_primary, wpr_shadow)) =
        stage1_wpr_placement(vram_bytes, retired_pages, reserved_ranges)
    else {
        let reason = if retired_pages.is_none() {
            Stage1SkipReason::CarveConstraintsUnavailable
        } else {
            Stage1SkipReason::PlacementDeclined
        };
        return fallback_or_scrub_err(need_scrub, reason);
    };
    if acr_pack.is_none() && !has_ucode_load {
        return if fw_errs.ucode_load != -2 {
            Err(fw_errs.ucode_load)
        } else {
            fallback_or_scrub_err(need_scrub, Stage1SkipReason::MissingAcrLoader)
        };
    }
    if !has_unload && !has_pack_unload {
        return fallback_or_scrub_err(need_scrub, Stage1SkipReason::MissingAcrUnloader);
    }
    let pmu_hwcfg = read_checked_u32_io(io, PMU_BASE + 0x108)?;
    let sec2_hwcfg = read_checked_u32_io(io, SEC2_BASE + 0x108)?;
    let Some(has_pmu) = resolve_stage1_clients_into(
        runtime_pack,
        pmu_hwcfg,
        sec2_hwcfg,
        sec2_fallback,
        ws,
        clients_out,
    )?
    else {
        return match fw_errs.sec2_fallback {
            Some(err) => Err(err),
            None => fallback_or_scrub_err(need_scrub, Stage1SkipReason::MissingClients),
        };
    };
    if !stage1_firmware_ready(has_pmu, acr_pack.is_some(), has_ucode_load) {
        return if !has_ucode_load && fw_errs.ucode_load != -2 {
            Err(fw_errs.ucode_load)
        } else {
            fallback_or_scrub_err(need_scrub, Stage1SkipReason::UnsupportedClientSet)
        };
    }
    let need_unload = match check_wpr1_ownership_io(io, recovery)? {
        crate::gp104_pmu_i2c::ExistingWpr::Unlocked => false,
        crate::gp104_pmu_i2c::ExistingWpr::OwnedLocked => {
            if !has_unload {
                return fallback_or_scrub_err(need_scrub, Stage1SkipReason::OwnedLockedNeedsUnload);
            }
            true
        }
        crate::gp104_pmu_i2c::ExistingWpr::ForeignLocked => unreachable!(),
    };
    Ok(Ok(Stage1Preflight {
        wpr_primary,
        wpr_shadow,
        need_scrub,
        need_unload,
        has_pmu,
        pmu_hwcfg,
        sec2_hwcfg,
    }))
}

/// Assemble a GP106 GR Falcon (`FECS`/`GPCCS`) LS image from `linux-firmware` `{bl,inst,data}.bin`.
#[inline(never)]
fn assemble_gr_ls_image(
    bl_file: &[u8],
    inst: &[u8],
    data: &[u8],
) -> Result<(Layout, HeapBuf), i32> {
    if bl_file.len() < 0x40 || idx::u32(bl_file, 0) != BL_MAGIC {
        return Err(-22);
    }
    let h_off = idx::u32(bl_file, 12) as usize;
    let d_off = idx::u32(bl_file, 16) as usize;
    let d_sz = idx::u32(bl_file, 20) as usize;
    if h_off.checked_add(24).is_none_or(|e| e > bl_file.len())
        || d_off.checked_add(d_sz).is_none_or(|e| e > bl_file.len())
    {
        return Err(-22);
    }
    let virtual_entry = idx::u32(bl_file, h_off).wrapping_shl(8);
    let declared_bl = idx::u32(bl_file, h_off + 12) as usize;
    let bootloader_bytes = align256(declared_bl).ok_or(-22)?;
    if bootloader_bytes == 0 || (bootloader_bytes as usize) > d_sz {
        return Err(-22);
    }
    let code_bytes = align256(inst.len()).ok_or(-22)?;
    let data_bytes = align256(data.len()).ok_or(-22)?;
    let total_bytes = bootloader_bytes
        .checked_add(code_bytes)
        .and_then(|v| v.checked_add(data_bytes))
        .ok_or(-22)?;

    let mut buf = HeapBuf::alloc(total_bytes as usize).ok_or(-12)?;
    let dst = buf.as_mut_slice();
    let bl_len = bootloader_bytes as usize;
    let code_off = bl_len;
    let data_off = bl_len + code_bytes as usize;
    idx::copy(&mut dst[..bl_len], &bl_file[d_off..d_off + bl_len]);
    idx::copy(&mut dst[code_off..code_off + inst.len()], inst);
    idx::copy(&mut dst[data_off..data_off + data.len()], data);

    Ok((
        Layout {
            bootloader_bytes,
            virtual_entry,
            code_bytes,
            data_bytes,
            total_bytes,
        },
        buf,
    ))
}

/// Virtual `BOOTVEC` entry address for an HS Falcon layout: matches the virtual
/// IMEM tag loaded for the non-secure OS trampoline (`l[0]`), or the secure code
/// segment (`l[5]`) for secure-only images with `l[1] == 0`.
#[inline]
const fn hs_bootvec(layout: hs::Layout) -> u32 {
    if layout.0[1] != 0 {
        layout.0[0]
    } else {
        layout.0[5]
    }
}

/// Validates HS IMEM/DMEM transfer offsets, sizes, physical placement, and virtual
/// IMEM tag disjointness against `img_len` before any destructive Falcon reset or
/// hardware mutation, returning `(imem_bytes_used, dmem_bytes_used)`.
fn validate_hs_layout_bounds(layout: hs::Layout, img_len: usize) -> Result<(u32, u32), i32> {
    let l = layout.0;
    let imem_total = (l[1] as usize).checked_add(l[6] as usize).ok_or(-22)?;
    if imem_total == 0 || l[3] == 0 {
        return Err(-22);
    }
    for (off, sz, is_imem) in [
        (l[0] as usize, l[1] as usize, true),
        (l[5] as usize, l[6] as usize, true),
        (l[2] as usize, l[3] as usize, false),
    ] {
        if sz == 0 {
            continue;
        }
        if (sz & 3) != 0 || (is_imem && (off & 0xff) != 0) {
            return Err(-22);
        }
        let end = off.checked_add(sz).ok_or(-22)?;
        if end > img_len {
            return Err(-22);
        }
    }
    let os_aligned = if l[1] != 0 {
        align256(l[1] as usize).ok_or(-22)?
    } else {
        0
    };
    let sec_aligned = if l[6] != 0 {
        align256(l[6] as usize).ok_or(-22)?
    } else {
        0
    };
    let imem_used = os_aligned.checked_add(sec_aligned).ok_or(-22)?;
    if l[1] != 0 {
        l[0].checked_add(os_aligned).ok_or(-22)?;
    }
    if l[6] != 0 {
        l[5].checked_add(sec_aligned).ok_or(-22)?;
    }
    if l[1] != 0 && l[6] != 0 {
        let os_end = l[0] + os_aligned;
        let sec_end = l[5] + sec_aligned;
        if l[0] < sec_end && l[5] < os_end {
            return Err(-22);
        }
    }
    Ok((imem_used, l[3]))
}

/// Extracts physical `(imem_bytes, dmem_bytes)` from Falcon `HWCFG` (`base + 0x108`),
/// clamped to the 16-bit `IMEMC`/`DMEMC` port address window (`64 KiB`).
#[inline]
fn falcon_imem_dmem_limits(hwcfg: u32) -> Result<(u32, u32), i32> {
    if is_pri_fault_word(hwcfg) {
        return Err(-5);
    }
    let imem = wpr_blob::imem_bytes(hwcfg).min(0x1_0000);
    let dmem = wpr_blob::dmem_bytes(hwcfg).min(0x1_0000);
    if imem == 0 || dmem == 0 {
        return Err(-5);
    }
    Ok((imem, dmem))
}

/// Validates an HS Falcon layout against both source buffer bounds and the target
/// Falcon's physical IMEM/DMEM capacities from `HWCFG`, returning `imem_limit`.
fn validate_hs_layout_for_hwcfg(
    layout: hs::Layout,
    img_len: usize,
    hwcfg: u32,
) -> Result<(u32, u32), i32> {
    let (imem_used, dmem_used) = validate_hs_layout_bounds(layout, img_len)?;
    let (imem_cap, dmem_cap) = falcon_imem_dmem_limits(hwcfg)?;
    if imem_used > imem_cap || dmem_used > dmem_cap {
        return Err(-22);
    }
    Ok((imem_cap, dmem_cap))
}

fn validate_hs_layout_for_falcon_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    layout: hs::Layout,
    img_len: usize,
) -> Result<(u32, u32), i32> {
    let hwcfg = read_checked_u32_io(io, base + 0x108)?;
    validate_hs_layout_for_hwcfg(layout, img_len, hwcfg)
}

/// Parse and signature-patch a Pascal HS binary (`nvfw_bin_hdr` + `nvfw_hs_header`),
/// shared by `scrubber.bin`, `ucode_unload.bin`, and `ucode_load.bin`.
#[inline(never)]
fn prepare_hs_bin(blob: &[u8], debug_fuse: bool) -> Result<(HeapBuf, hs::Layout), i32> {
    if blob.len() < 0x170 || idx::u32(blob, 0) != NVFW_BIN_MAGIC {
        return Err(-22);
    }
    let h_off = idx::u32(blob, 12) as usize;
    let d_off = idx::u32(blob, 16) as usize;
    let d_sz = idx::u32(blob, 20) as usize;
    if h_off.checked_add(32).is_none_or(|e| e > blob.len())
        || d_off.checked_add(d_sz).is_none_or(|e| e > blob.len())
    {
        return Err(-22);
    }
    let sig_dbg_off = idx::u32(blob, h_off) as usize;
    let sig_dbg_sz = idx::u32(blob, h_off + 4) as usize;
    let sig_prod_off = idx::u32(blob, h_off + 8) as usize;
    let sig_prod_sz = idx::u32(blob, h_off + 12) as usize;
    let patch_loc_off = idx::u32(blob, h_off + 16) as usize;
    let hdr_off = idx::u32(blob, h_off + 24) as usize;
    let hdr_sz = idx::u32(blob, h_off + 28) as usize;
    if hdr_sz < 36
        || hdr_off.checked_add(36).is_none_or(|e| e > blob.len())
        || patch_loc_off.checked_add(4).is_none_or(|e| e > blob.len())
    {
        return Err(-22);
    }
    let (sig_off, sig_sz) = if debug_fuse {
        (sig_dbg_off, sig_dbg_sz)
    } else {
        (sig_prod_off, sig_prod_sz)
    };
    let patch_loc = idx::u32(blob, patch_loc_off) as usize;
    if sig_sz == 0
        || sig_off.checked_add(sig_sz).is_none_or(|e| e > blob.len())
        || patch_loc.checked_add(sig_sz).is_none_or(|e| e > d_sz)
    {
        return Err(-22);
    }
    let mut layout = [0u32; 9];
    for (i, slot) in layout.iter_mut().enumerate() {
        *slot = idx::u32(blob, hdr_off + i * 4);
    }
    let hs_layout = hs::Layout(layout);
    validate_hs_layout_bounds(hs_layout, d_sz)?;
    let mut buf = HeapBuf::alloc(d_sz).ok_or(-12)?;
    let dst = buf.as_mut_slice();
    idx::copy(dst, &blob[d_off..d_off + d_sz]);
    idx::copy(
        &mut dst[patch_loc..patch_loc + sig_sz],
        &blob[sig_off..sig_off + sig_sz],
    );
    Ok((buf, hs_layout))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn load_falcon_imem_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    img: &[u8],
    dst_off: usize,
    src_off: usize,
    len: usize,
    sec: bool,
    imem_limit: u32,
) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    if (dst_off & 0xff) != 0 || (src_off & 0xff) != 0 || (len & 3) != 0 {
        return Err(-22);
    }
    let end = src_off.checked_add(len).ok_or(-22)?;
    let slice = img.get(src_off..end).ok_or(-22)?;
    let dst_u32 = u32::try_from(dst_off).map_err(|_| -22)?;
    let tag_u32 = u32::try_from(src_off).map_err(|_| -22)?;
    let len_u32 = u32::try_from(len).map_err(|_| -22)?;
    let mut rel = RelativeIo { inner: io, base };
    falcon_imem::load(
        &mut rel,
        slice,
        Transfer {
            destination: dst_u32,
            bytes: len_u32,
            secure: u32::from(sec),
            tag: tag_u32,
            port: 0,
        },
        imem_limit,
    )
    .map(|_| ())
    .map_err(|err| match err {
        falcon_imem::Error::Transport { .. } => -5,
        _ => -22,
    })
}

/// Shared stock `_nv028570rm` IMEM/DMEM segment loader across NVDEC VPR scrubber,
/// PMU ACR unload, and SEC2 HS ACR: validates source bounds and target Falcon
/// physical IMEM/DMEM capacities from `HWCFG` (`base + 0x108`), then places
/// non-secure OS code at physical IMEM `0` (virtual tag `l[0]`), secure code at
/// physical IMEM `align256(l[1])` (virtual tag `l[5]`), and DMEM at offset `0`.
#[inline(never)]
fn load_hs_falcon_segments_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    img_bytes: &[u8],
    layout: hs::Layout,
) -> Result<(), i32> {
    let (imem_limit, dmem_limit) =
        validate_hs_layout_for_falcon_io(io, base, layout, img_bytes.len())?;
    let l = layout.0;
    let sec_dst = if l[1] != 0 {
        align256(l[1] as usize).ok_or(-22)? as usize
    } else {
        0
    };
    load_falcon_imem_io(
        io,
        base,
        img_bytes,
        0,
        l[0] as usize,
        l[1] as usize,
        false,
        imem_limit,
    )?;
    load_falcon_imem_io(
        io,
        base,
        img_bytes,
        sec_dst,
        l[5] as usize,
        l[6] as usize,
        true,
        imem_limit,
    )?;
    load_falcon_dmem_io(
        io,
        base,
        img_bytes,
        l[2] as usize,
        l[3] as usize,
        dmem_limit,
    )?;
    Ok(())
}

#[inline(never)]
fn load_falcon_dmem_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    img: &[u8],
    src_off: usize,
    len: usize,
    dmem_limit: u32,
) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    if (len & 3) != 0 || len > dmem_limit as usize {
        return Err(-22);
    }
    let end = src_off.checked_add(len).ok_or(-22)?;
    let slice = img.get(src_off..end).ok_or(-22)?;
    io.write32(base + 0x1c0, 1 << 24).map_err(|_| -5)?;
    let mut off = 0usize;
    while off < slice.len() {
        io.write32(base + 0x1c4, idx::u32(slice, off))
            .map_err(|_| -5)?;
        off += 4;
    }
    Ok(())
}

/// Wait for a Falcon HS run to halt, checking both `CPUCTL.HALTED` and `IRQSTAT.HALT`
/// (the latter stays L0-readable on GP106 even while `SCTL.HSMODE` masks `CPUCTL` as 0).
#[inline(never)]
fn wait_falcon_halt_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    max_iters: u32,
    mut delay: impl FnMut(),
) -> Result<(u32, u32, u32, bool), i32> {
    let mut cpuctl = 0u32;
    let mut irqstat = 0u32;
    for iter in 0..max_iters {
        cpuctl = read_checked_u32_io(io, base + 0x100)?;
        irqstat = read_checked_u32_io(io, base + 0x8)?;
        if falcon_halt_observed(cpuctl, irqstat) {
            return Ok((iter, cpuctl, irqstat, true));
        }
        delay();
    }
    Ok((max_iters, cpuctl, irqstat, false))
}

#[inline(never)]
fn wait_falcon_halt_with_hs_cleanup_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    max_iters: u32,
    delay_poll: impl FnMut(),
    mut hs_cleanup: impl FnMut(&mut R, Result<u32, i32>),
) -> Result<(u32, u32, u32, bool), i32> {
    match wait_falcon_halt_io(io, base, max_iters, delay_poll) {
        Ok(done) => Ok(done),
        Err(poll_err) => {
            let _ = io.write32(base + 0x4, 0x10);
            let sctl = io.read32(base + 0x240).map_err(|_| -5);
            hs_cleanup(io, sctl);
            Err(poll_err)
        }
    }
}

/// Confirmed Falcon halt from `(CPUCTL, IRQSTAT)`: rejects PRI-fault words and
/// any contradictory observation where `CPUCTL.STARTCPU` (bit 1) is still set
/// (e.g. `CPUCTL = 0x12`, or `CPUCTL = 0x02` paired with `IRQSTAT.HALT = 0x10`).
#[inline]
fn falcon_halt_observed(cpuctl: u32, irqstat: u32) -> bool {
    !is_pri_fault_word(cpuctl)
        && !is_pri_fault_word(irqstat)
        && (cpuctl & 0x02) == 0
        && ((cpuctl & 0x10) != 0 || (irqstat & 0x10) != 0)
}

#[inline]
fn is_valid_sctl_ls_ready(word: Result<u32, i32>) -> bool {
    match word {
        Ok(w) if !is_pri_fault_word(w) => (w & 0x3) == 0x1,
        _ => false,
    }
}

#[inline]
fn stage1_pmu_ls_ready(has_pmu: bool, pmu_sctl: Result<u32, i32>) -> bool {
    has_pmu && is_valid_sctl_ls_ready(pmu_sctl)
}

#[inline(never)]
fn rmw_reg_checked_io<R: RegisterIo>(
    io: &mut R,
    reg: u32,
    clear_mask: u32,
    set_mask: u32,
) -> Result<u32, i32> {
    let cur = read_checked_u32_io(io, reg)?;
    let next = (cur & !clear_mask) | set_mask;
    io.write32(reg, next).map_err(|_| -5)?;
    Ok(next)
}

#[inline(never)]
fn wait_falcon_scrub_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    mut delay_1us: impl FnMut(),
) -> Result<(), i32> {
    for _ in 0..20_000 {
        let dmactl = io.read32(base + 0x10c).map_err(|_| -5)?;
        if !is_pri_fault_word(dmactl) && (dmactl & 0x6) == 0 {
            return Ok(());
        }
        delay_1us();
    }
    Err(-110)
}

#[inline(never)]
fn wait_falcon_scrub(guard: &mut LockedGpuRegisters, base: u32) -> Result<(), i32> {
    let mut io = LockedIo { guard };
    wait_falcon_scrub_io(&mut io, base, || {
        // SAFETY: bounded 1 us poll delay for Falcon IMEM/DMEM scrub completion.
        unsafe { nv_rs_os_busy_us(1) };
    })
}

/// Error returned by [`pulse_falcon_engctl_io`] / [`reset_falcon_engctl`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EngctlResetError {
    errno: i32,
    /// `true` when reset was asserted and subsequent deassertion could not be confirmed,
    /// leaving the Falcon potentially held in reset and requiring a retained recovery obligation.
    deassert_unconfirmed: bool,
}

#[inline(never)]
fn pulse_falcon_engctl_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    mut delay: impl FnMut(),
) -> Result<(), EngctlResetError> {
    let ctl = read_checked_u32_io(io, base + 0x3c0).map_err(|errno| EngctlResetError {
        errno,
        deassert_unconfirmed: false,
    })?;
    io.write32(base + 0x3c0, ctl | 1)
        .map_err(|_| EngctlResetError {
            errno: -5,
            deassert_unconfirmed: false,
        })?;
    // Reset has been asserted: defer any assertion-readback error until after
    // deassertion is attempted and verified so a read fault never leaves the Falcon
    // stranded in reset.
    let assert_err = match read_checked_u32_io(io, base + 0x3c0) {
        Ok(asserted) if (asserted & 1) != 0 => None,
        Ok(_) => Some(-5),
        Err(errno) => Some(errno),
    };
    delay();
    let deassert_err = match io.write32(base + 0x3c0, ctl & !1) {
        Err(_) => Some(-5),
        Ok(()) => match read_checked_u32_io(io, base + 0x3c0) {
            Ok(deasserted) if (deasserted & 1) == 0 => None,
            Ok(_) => Some(-5),
            Err(errno) => Some(errno),
        },
    };
    if let Some(errno) = deassert_err {
        return Err(EngctlResetError {
            errno,
            deassert_unconfirmed: true,
        });
    }
    if let Some(errno) = assert_err {
        return Err(EngctlResetError {
            errno,
            deassert_unconfirmed: false,
        });
    }
    Ok(())
}

#[inline(never)]
fn reset_falcon_engctl_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    delay_pulse: impl FnMut(),
    delay_1us: impl FnMut(),
) -> Result<(), EngctlResetError> {
    pulse_falcon_engctl_io(io, base, delay_pulse)?;
    wait_falcon_scrub_io(io, base, delay_1us).map_err(|errno| EngctlResetError {
        errno,
        deassert_unconfirmed: false,
    })
}

#[inline(never)]
fn reset_falcon_engctl(
    guard: &mut LockedGpuRegisters,
    base: u32,
    pulse_us: u32,
) -> Result<(), EngctlResetError> {
    let mut io = LockedIo { guard };
    reset_falcon_engctl_io(
        &mut io,
        base,
        || {
            // SAFETY: `nv_rs_os_busy_us` performs a bounded microsecond busy wait with no pointer args.
            unsafe { nv_rs_os_busy_us(pulse_us) };
        },
        || {
            // SAFETY: bounded 1 us poll delay for Falcon IMEM/DMEM scrub completion.
            unsafe { nv_rs_os_busy_us(1) };
        },
    )
}

/// Shared layout-driven HS IMEM/DMEM load and Falcon launch for PMU ACR unload and SEC2 HS ACR.
/// Invokes `after_start` strictly after `STARTCPU` (`base + 0x100 = 0x2`) succeeds so
/// pre-launch transfer or `STARTCPU` write errors never latch post-start ownership/recovery
/// obligations (`nv_rs_pci_write32` returns errors only before issuing `writel`).
#[inline(never)]
fn load_and_start_hs_falcon(
    guard: &mut LockedGpuRegisters,
    base: u32,
    img_bytes: &[u8],
    layout: hs::Layout,
    after_start: impl FnOnce(&mut LockedGpuRegisters),
) -> Result<(), i32> {
    {
        let mut io = LockedIo { guard };
        load_hs_falcon_segments_io(&mut io, base, img_bytes, layout)?;
    }
    guard.write(base + 0x4, u32::MAX)?;
    guard.write(base + 0x40, ACR_SENTINEL_MB0)?;
    guard.write(base + 0x44, 0)?;
    guard.write(base + 0x104, hs_bootvec(layout))?;
    guard.write(base + 0x100, 0x2)?;
    after_start(guard);
    Ok(())
}

fn validate_wpr_pair_layout(
    wpr_primary: u64,
    wpr_shadow: u64,
    blob_len: usize,
    alloc_bytes: u32,
) -> Result<usize, i32> {
    let alloc = alloc_bytes as usize;
    if blob_len < 4
        || blob_len > alloc
        || wpr_primary <= wpr_shadow
        || u64::from(alloc_bytes) > (wpr_primary - wpr_shadow)
        || u64::from(alloc_bytes) > WPR_PRIMARY_OFFSET_FROM_TOP
    {
        return Err(-22);
    }
    Ok(alloc)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn upload_wpr_pair_io<R: pramin::Registers>(
    io: &mut R,
    win: &mut pramin::Window,
    zero_page: &[u8],
    readback_buf: &mut [u8],
    wpr_primary: u64,
    wpr_shadow: u64,
    blob: &[u8],
    alloc_bytes: u32,
) -> Result<(u32, u32), i32> {
    let alloc = validate_wpr_pair_layout(wpr_primary, wpr_shadow, blob.len(), alloc_bytes)?;
    if zero_page.is_empty() || readback_buf.len() < 4 {
        return Err(-22);
    }
    let mut readbacks = [0u32; 2];
    for (slot, addr) in [wpr_primary, wpr_shadow].into_iter().enumerate() {
        win.write(io, addr, blob).map_err(|_| -5)?;
        let mut pad_off = blob.len();
        while pad_off < alloc {
            let chunk = (alloc - pad_off).min(zero_page.len());
            win.write(io, addr + pad_off as u64, &zero_page[..chunk])
                .map_err(|_| -5)?;
            pad_off += chunk;
        }
        // Verify the entire payload AND zero-padded tail in bounded chunks so a
        // silently dropped PRAMIN write anywhere in either WPR image aborts before SEC2 launch.
        let mut off = 0usize;
        while off < blob.len() {
            let chunk = (blob.len() - off).min(readback_buf.len());
            win.read(io, addr + off as u64, &mut readback_buf[..chunk])
                .map_err(|_| -5)?;
            if !idx::eq(&readback_buf[..chunk], &blob[off..off + chunk]) {
                return Err(-5);
            }
            if off == 0 {
                readbacks[slot] = idx::u32(readback_buf, 0);
            }
            off += chunk;
        }
        let max_pad_chunk = readback_buf.len().min(zero_page.len());
        while off < alloc {
            let chunk = (alloc - off).min(max_pad_chunk);
            win.read(io, addr + off as u64, &mut readback_buf[..chunk])
                .map_err(|_| -5)?;
            if !idx::eq(&readback_buf[..chunk], &zero_page[..chunk]) {
                return Err(-5);
            }
            off += chunk;
        }
    }
    Ok((readbacks[0], readbacks[1]))
}

#[inline(never)]
#[cfg_attr(test, allow(unreachable_pub))]
pub(crate) fn upload_wpr_pair(
    guard: &mut LockedGpuRegisters,
    wpr_primary: u64,
    wpr_shadow: u64,
    blob: &[u8],
    alloc_bytes: u32,
) -> Result<(u32, u32), i32> {
    let _ = validate_wpr_pair_layout(wpr_primary, wpr_shadow, blob.len(), alloc_bytes)?;
    let zero_page = HeapBuf::alloc(ZERO_PAGE_BYTES).ok_or(-12)?;
    let mut readback_buf = HeapBuf::alloc(ZERO_PAGE_BYTES).ok_or(-12)?;
    let mut win = pramin::Window::new();
    crate::gp104_pmu_i2c::refresh_pramin_window(guard, &mut win).map_err(|_| -5)?;
    let res = {
        let mut bus = Bus(guard);
        upload_wpr_pair_io(
            &mut bus,
            &mut win,
            zero_page.as_slice(),
            readback_buf.as_mut_slice(),
            wpr_primary,
            wpr_shadow,
            blob,
            alloc_bytes,
        )
    };
    if win.recovery_required() || win.pending_restore().is_some() {
        let mut bus = Bus(guard);
        let _ = win.recover(&mut bus);
    }
    if let Some(base) = win.pending_restore() {
        let mut rec = guard.gp104_pmu_i2c_recovery();
        if rec.pramin_restore().is_none() {
            rec.set_pramin_restore(Some(base));
            guard.set_gp104_pmu_i2c_recovery(rec);
        }
    }
    res
}

fn decode_packed_loader(
    pack: &Pack<'_>,
    address: u32,
    ws: &mut Workspace,
    scratch: &mut [u8],
) -> Result<Loader, i32> {
    let rec = pack.descriptor(address).ok_or(-22)?;
    let bytes = rec.header.decoded_size as usize;
    if bytes == 0 {
        return Err(-22);
    }
    let out = scratch.get_mut(..bytes).ok_or(-22)?;
    firmware_unpack::unpack(
        rec.header,
        rec.stored,
        out,
        ws,
        firmware_unpack::Limits {
            max_output: bytes,
            max_blocks: 64,
            max_symbols: (bytes as u64).saturating_mul(4).max(256),
        },
    )
    .map_err(|_| -22)?;
    Loader::parse(out).map_err(|_| -22)
}

fn parse_packed_signature<'a>(
    pack: &Pack<'a>,
    address: u32,
    expected_falcon: u32,
) -> Result<Signature<'a>, i32> {
    let rec = pack.descriptor(address).ok_or(-22)?;
    if rec.header.flags & 1 != 0 || rec.stored.len() != 192 {
        return Err(-22);
    }
    let sig = Signature::parse(rec.stored).map_err(|_| -22)?;
    if sig.falcon_id() != expected_falcon {
        return Err(-22);
    }
    Ok(sig)
}

#[inline(never)]
fn compose_wpr1<'a>(
    fw: &Gp106Stage1Firmware,
    clients: &Stage1Clients<'a>,
    ws: &mut Workspace,
    wpr_primary: u64,
    debug_mode: bool,
) -> Result<(usize, u32, [u32; 2], bool, HeapBuf), i32> {
    let (fecs_layout, fecs_buf) = assemble_gr_ls_image(
        fw.bytes(FW_FECS_BL).ok_or(-2)?,
        fw.bytes(FW_FECS_INST).ok_or(-2)?,
        fw.bytes(FW_FECS_DATA).ok_or(-2)?,
    )?;
    let (gpccs_layout, gpccs_buf) = assemble_gr_ls_image(
        fw.bytes(FW_GPCCS_BL).ok_or(-2)?,
        fw.bytes(FW_GPCCS_INST).ok_or(-2)?,
        fw.bytes(FW_GPCCS_DATA).ok_or(-2)?,
    )?;
    let fecs_sig = Signature::parse(fw.bytes(FW_FECS_SIG).ok_or(-2)?).map_err(|_| -22)?;
    let gpccs_sig = Signature::parse(fw.bytes(FW_GPCCS_SIG).ok_or(-2)?).map_err(|_| -22)?;

    let pmu_assets = match (clients.pmu_sig, clients.pmu_ldr, clients.pmu_img) {
        (Some(sig), Some(ldr), Some(img)) => Some((sig, ldr, img, clients.pmu_args)),
        _ => None,
    };
    let sec2_sig = clients.sec2_sig;
    let sec2_loader = clients.sec2_ldr;
    let sec2_image = clients.sec2_img;
    let sec2_args = clients.sec2_args;
    let has_pmu = pmu_assets.is_some();

    if fecs_sig.falcon_id() != wpr_blob::FALCON_FECS
        || gpccs_sig.falcon_id() != wpr_blob::FALCON_GPCCS
        || sec2_sig.falcon_id() != wpr_blob::FALCON_SEC2
    {
        return Err(-22);
    }

    let lazy_policy = Policy {
        bootstrap_owner: BootstrapOwner::Seven,
        falcon_3a2: true,
        owner_513: false,
    };
    let mut fecs_client = Client {
        entry: Entry::from_loader(
            fecs_sig,
            Loader::from_layout(&fecs_layout),
            fecs_layout.total_bytes,
            lazy_policy,
        ),
        image: Image::Bytes(fecs_buf.as_slice()),
        dma_context: 0,
        arguments: None,
        required: true,
    };

    let (total_bytes, alloc_bytes, attrs, blob_buf) = compose_with_gpccs(
        &mut fecs_client,
        gpccs_sig,
        &gpccs_layout,
        gpccs_buf.as_slice(),
        sec2_sig,
        sec2_loader,
        sec2_image,
        sec2_args,
        pmu_assets,
        lazy_policy,
        wpr_primary,
        debug_mode,
        ws,
    )?;

    Ok((total_bytes, alloc_bytes, attrs, has_pmu, blob_buf))
}

// Separate `#[inline(never)]` frames keep at most one `Client` on each kernel stack frame.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn compose_with_gpccs<'a>(
    fecs_client: &mut Client<'a>,
    gpccs_sig: Signature<'a>,
    gpccs_layout: &Layout,
    gpccs_bytes: &'a [u8],
    sec2_sig: Signature<'a>,
    sec2_loader: Loader,
    sec2_image: ClientImage<'a>,
    sec2_args: u32,
    pmu_assets: Option<(Signature<'a>, Loader, ClientImage<'a>, u32)>,
    lazy_policy: Policy,
    wpr_primary: u64,
    debug_mode: bool,
    ws: &mut Workspace,
) -> Result<(usize, u32, [u32; 2], HeapBuf), i32> {
    let mut gpccs_client = Client {
        entry: Entry::from_loader(
            gpccs_sig,
            Loader::from_layout(gpccs_layout),
            gpccs_layout.total_bytes,
            lazy_policy,
        ),
        image: Image::Bytes(gpccs_bytes),
        dma_context: 0,
        arguments: None,
        required: true,
    };

    if let Some((pmu_sig, pmu_loader, pmu_image, pmu_args)) = pmu_assets {
        compose_with_pmu(
            fecs_client,
            &mut gpccs_client,
            pmu_sig,
            pmu_loader,
            pmu_image,
            pmu_args,
            sec2_sig,
            sec2_loader,
            sec2_image,
            sec2_args,
            wpr_primary,
            debug_mode,
            ws,
        )
    } else {
        compose_with_sec2(
            fecs_client,
            &mut gpccs_client,
            None,
            sec2_sig,
            sec2_loader,
            sec2_image,
            sec2_args,
            wpr_primary,
            debug_mode,
            ws,
        )
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn compose_with_pmu<'a>(
    fecs_client: &mut Client<'a>,
    gpccs_client: &mut Client<'a>,
    pmu_sig: Signature<'a>,
    pmu_loader: Loader,
    pmu_image: ClientImage<'a>,
    pmu_args: u32,
    sec2_sig: Signature<'a>,
    sec2_loader: Loader,
    sec2_image: ClientImage<'a>,
    sec2_args: u32,
    wpr_primary: u64,
    debug_mode: bool,
    ws: &mut Workspace,
) -> Result<(usize, u32, [u32; 2], HeapBuf), i32> {
    let pmu_len = pmu_image.len_u32()?;
    // Match `gp106_wpr`: PMU is non-lazy (`falcon_3a2 = false`) so HS ACR loads it directly.
    let pmu_policy = Policy {
        bootstrap_owner: BootstrapOwner::Seven,
        falcon_3a2: false,
        owner_513: false,
    };
    let mut pmu_client = Client {
        entry: Entry::from_loader(pmu_sig, pmu_loader, pmu_len, pmu_policy),
        image: pmu_image.into_wpr(),
        dma_context: 0,
        arguments: Some(pmu_args),
        required: true,
    };
    compose_with_sec2(
        fecs_client,
        gpccs_client,
        Some(&mut pmu_client),
        sec2_sig,
        sec2_loader,
        sec2_image,
        sec2_args,
        wpr_primary,
        debug_mode,
        ws,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn compose_with_sec2<'a>(
    fecs_client: &mut Client<'a>,
    gpccs_client: &mut Client<'a>,
    pmu_client: Option<&mut Client<'a>>,
    sec2_sig: Signature<'a>,
    sec2_loader: Loader,
    sec2_image: ClientImage<'a>,
    sec2_args: u32,
    wpr_primary: u64,
    debug_mode: bool,
    ws: &mut Workspace,
) -> Result<(usize, u32, [u32; 2], HeapBuf), i32> {
    let sec2_len = sec2_image.len_u32()?;
    // stock divergence SD-2774: when no `gp104-runtime.fw` PMU image is staged,
    // Stage 1 allows a 3-client WPR1 fallback (`SEC2`, `FECS`, `GPCCS`) and flips
    // SEC2 from lazy (`falcon_3a2 = true`) to non-lazy (`falcon_3a2 = false`) so
    // HS ACR bootstraps SEC2 directly while leaving PMU outside WPR1.
    let sec2_policy = Policy {
        bootstrap_owner: BootstrapOwner::Seven,
        falcon_3a2: pmu_client.is_some(),
        owner_513: false,
    };
    let mut sec2_client = Client {
        entry: Entry::from_loader(sec2_sig, sec2_loader, sec2_len, sec2_policy),
        image: sec2_image.into_wpr(),
        dma_context: SEC2_DMA_CONTEXT,
        arguments: Some(sec2_args),
        required: true,
    };

    let comp_store = Storage::zeroed(mem::size_of::<Composed>())
        .filter(|s| s.aligned_for::<Composed>())
        .ok_or(-12)?;
    // SAFETY: `comp_store` is exclusively owned, aligned storage for `Composed`; `init_composed_in_place`
    // initializes every field before forming `&mut *ptr`.
    let composed = unsafe {
        let ptr = comp_store.pointer.cast::<Composed>().as_ptr();
        init_composed_in_place(ptr);
        &mut *ptr
    };

    let blob_cap = if pmu_client.is_some() {
        0xc_0000
    } else {
        0x5_0000
    };
    let mut blob_buf = HeapBuf::alloc(blob_cap).ok_or(-12)?;
    let res = if let Some(pmu) = pmu_client {
        wpr_blob::compose_into(
            &mut [pmu, &mut sec2_client, fecs_client, gpccs_client],
            wpr_primary,
            debug_mode,
            ws,
            blob_buf.as_mut_slice(),
            composed,
        )
    } else {
        wpr_blob::compose_into(
            &mut [&mut sec2_client, fecs_client, gpccs_client],
            wpr_primary,
            debug_mode,
            ws,
            blob_buf.as_mut_slice(),
            composed,
        )
    };
    res.map_err(|_| -22)?;

    Ok((
        composed.total_bytes as usize,
        composed.request.allocation_bytes,
        composed.request.attributes,
        blob_buf,
    ))
}

#[inline(never)]
fn run_nvdec_vpr_scrubber(
    guard: &mut LockedGpuRegisters,
    img_bytes: &[u8],
    layout: hs::Layout,
) -> Result<(), i32> {
    let notes = Notes(guard.pci_token());
    let _ = validate_hs_layout_bounds(layout, img_bytes.len())?;
    // When NVDEC is already enabled in `PMC_ENABLE`, validate against its physical
    // IMEM/DMEM capacity before resetting the engine; if currently gated, capacity
    // is still validated inside `load_hs_falcon_segments_io` before writing IMEM/DMEM.
    let pmc_before = read_checked_u32_guard(guard, PMC_ENABLE)?;
    if (pmc_before & PMC_ENABLE_NVDEC) != 0 {
        let nvdec_hwcfg = read_checked_u32_guard(guard, NVDEC_BASE + 0x108)?;
        let _ = validate_hs_layout_for_hwcfg(layout, img_bytes.len(), nvdec_hwcfg)?;
    }

    // Reset NVDEC through PMC_ENABLE bit 15 (`_nv028467rm` / `gp102_flcn_reset_eng`).
    // If disable was written and re-enable is not confirmed, latch unresolved NVDEC
    // recovery state so future opens must re-enable NVDEC before proceeding.
    let mut rec = guard.gp104_pmu_i2c_recovery();
    let pre_reset = {
        let mut io = LockedIo { guard };
        run_pre_scrub_nvdec_reset_io(&mut io, &mut rec, || {
            // SAFETY: bounded 5 us reset hold delay.
            unsafe { nv_rs_os_busy_us(5) };
        })
    };
    if let Err(err) = pre_reset {
        guard.set_gp104_pmu_i2c_recovery(rec);
        return Err(err);
    }
    // SAFETY: bounded 5 us post-reset settle delay.
    unsafe { nv_rs_os_busy_us(5) };

    wait_falcon_scrub(guard, NVDEC_BASE)?;

    guard.write(NVDEC_BASE + 0x14, u32::MAX)?;
    guard.write(NVDEC_BASE + 0x4, u32::MAX)?;
    {
        let mut io = LockedIo { guard };
        rmw_reg_checked_io(&mut io, NVDEC_BASE + 0x624, 0, 0x80)?;
    }
    guard.write(NVDEC_BASE + 0x10c, 0)?;
    for i in 0..8u32 {
        guard.write(NVDEC_BASE + 0x600 + i * 4, 0x4)?;
    }

    {
        let mut io = LockedIo { guard };
        load_hs_falcon_segments_io(&mut io, NVDEC_BASE, img_bytes, layout)?;
    }

    guard.write(NVDEC_BASE + 0x40, ACR_SENTINEL_MB0)?;
    guard.write(NVDEC_BASE + 0x44, 0)?;
    guard.write(NVDEC_BASE + 0x104, hs_bootvec(layout))?;
    let pre_ctl = read_checked_u32_guard(guard, NVDEC_BASE + 0x100)?;
    if (pre_ctl & 0x40) != 0 {
        guard.write(NVDEC_BASE + 0x130, 0x2)?;
    } else {
        guard.write(NVDEC_BASE + 0x100, 0x2)?;
    }
    // Persist unresolved NVDEC state strictly after `STARTCPU` succeeds so any poll
    // error, timeout, or failed HS exit requires confirmed NVDEC quiescence on the next open.
    {
        let mut rec = guard.gp104_pmu_i2c_recovery();
        rec.set_stage1_nvdec_unresolved(true);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }

    let (elapsed_10us, cpuctl, irqstat, halted) = {
        let mut io = LockedIo { guard };
        wait_falcon_halt_with_hs_cleanup_io(
            &mut io,
            NVDEC_BASE,
            350_000,
            || {
                // SAFETY: bounded 10 us poll delay while NVDEC scrubs VPR.
                unsafe { nv_rs_os_busy_us(10) };
            },
            |io, sctl| {
                let _ = reset_nvdec_if_hs_mode_io(io, sctl, || {
                    // SAFETY: bounded 5 us post-HS NVDEC reset hold.
                    unsafe { nv_rs_os_busy_us(5) };
                });
            },
        )?
    };
    let mb0_res = read_checked_u32_guard(guard, NVDEC_BASE + 0x40);
    let mb1_res = read_checked_u32_guard(guard, NVDEC_BASE + 0x44);
    let sctl = guard.read(NVDEC_BASE + 0x240);
    let _ = guard.write(NVDEC_BASE + 0x4, 0x10);
    let nvdec_hs_exit = {
        let mut io = LockedIo { guard };
        reset_nvdec_if_hs_mode_io(&mut io, sctl, || {
            // SAFETY: bounded 5 us post-HS NVDEC reset hold.
            unsafe { nv_rs_os_busy_us(5) };
        })
    };
    if halted && nvdec_hs_exit.is_ok() {
        let mut rec = guard.gp104_pmu_i2c_recovery();
        rec.set_stage1_nvdec_unresolved(false);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }

    let post_state = {
        let mut io = LockedIo { guard };
        read_vpr_wpr2_state_io(&mut io)
    };
    notes.note(0x4c47_0160, elapsed_10us);
    notes.note(0x4c47_0161, mb0_res.unwrap_or(u32::MAX));
    notes.note(0x4c47_0162, mb1_res.unwrap_or(u32::MAX));
    notes.note(0x4c47_0163, cpuctl);
    notes.note(0x4c47_0164, irqstat);
    if let Ok((vpr_after, wpr2_lo_after, _)) = post_state {
        notes.note(0x4c47_0165, vpr_after);
        notes.note(0x4c47_0166, wpr2_lo_after << 4);
    } else {
        notes.note(0x4c47_0165, u32::MAX);
        notes.note(0x4c47_0166, u32::MAX);
    }
    verify_nvdec_vpr_scrub_outcome(halted, mb0_res, mb1_res, post_state)?;
    nvdec_hs_exit
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NvdecResetError {
    errno: i32,
    /// True whenever `PMC_ENABLE` disable was written and re-enable was not
    /// confirmed (`write32` failed, readback failed/PRI-faulted, or
    /// `PMC_ENABLE_NVDEC` read back clear), so NVDEC may remain gated.
    enable_unconfirmed: bool,
}

fn pulse_nvdec_pmc_reset_io<I: RegisterIo, F: FnMut()>(
    io: &mut I,
    mut delay_5us: F,
) -> Result<(), NvdecResetError> {
    let pmc_now = read_checked_u32_io(io, PMC_ENABLE).map_err(|errno| NvdecResetError {
        errno,
        enable_unconfirmed: false,
    })?;
    io.write32(PMC_ENABLE, pmc_now & !PMC_ENABLE_NVDEC)
        .map_err(|_| NvdecResetError {
            errno: -5,
            enable_unconfirmed: false,
        })?;
    // Once NVDEC is disabled, always attempt to re-enable it even if the
    // intermediate flush read fails, returns a PRI-fault word, or shows
    // `PMC_ENABLE_NVDEC` failed to clear, so NVDEC is never left gated on error.
    let disable_flush = read_checked_u32_io(io, PMC_ENABLE);
    delay_5us();
    let enable_write = io
        .write32(PMC_ENABLE, pmc_now | PMC_ENABLE_NVDEC)
        .map_err(|_| -5);
    let enable_flush = read_checked_u32_io(io, PMC_ENABLE);
    let enable_confirmed =
        enable_write.is_ok() && enable_flush.is_ok_and(|w| (w & PMC_ENABLE_NVDEC) != 0);
    let disable_ok = disable_flush.is_ok_and(|w| (w & PMC_ENABLE_NVDEC) == 0);
    if !disable_ok || !enable_confirmed {
        return Err(NvdecResetError {
            errno: -5,
            enable_unconfirmed: !enable_confirmed,
        });
    }
    Ok(())
}

/// Executes the pre-scrub NVDEC PMC reset pulse and latches `stage1_nvdec_unresolved`
/// whenever NVDEC disable was written and re-enable was not confirmed.
fn run_pre_scrub_nvdec_reset_io<I: RegisterIo, F: FnMut()>(
    io: &mut I,
    rec: &mut crate::gpu::Gp104PmuI2cRecovery,
    delay_5us: F,
) -> Result<(), i32> {
    match pulse_nvdec_pmc_reset_io(io, delay_5us) {
        Ok(()) => Ok(()),
        Err(err) => {
            if err.enable_unconfirmed {
                rec.set_stage1_nvdec_unresolved(true);
            }
            Err(err.errno)
        }
    }
}

fn reset_nvdec_if_hs_mode_io<I: RegisterIo, F: FnMut()>(
    io: &mut I,
    sctl_res: Result<u32, i32>,
    delay_5us: F,
) -> Result<(), i32> {
    let w = sctl_res?;
    if is_pri_fault_word(w) {
        return Err(-5);
    }
    if (w & 0x2) == 0 {
        return Ok(());
    }
    pulse_nvdec_pmc_reset_io(io, delay_5us).map_err(|err| err.errno)?;
    verify_falcon_exited_hs(io.read32(NVDEC_BASE + 0x240).map_err(|_| -5)).map(|_| ())
}

/// Runs `nvidia/gp106/acr/ucode_unload.bin` on `PMU_BASE (0x10a000)` when a previous load
/// left WPR1 locked, unlocking WPR1 before writing a new WPR1 image.
#[inline(never)]
fn run_pmu_hs_acr_unload(
    guard: &mut LockedGpuRegisters,
    img_bytes: &[u8],
    layout: hs::Layout,
) -> Result<(), i32> {
    let notes = Notes(guard.pci_token());
    let pre_wpr1 = {
        let mut io = LockedIo { guard };
        read_wpr1_region_checked_io(&mut io)?
    };
    if is_wpr_unlocked(pre_wpr1) {
        return Ok(());
    }

    let pmu_hwcfg = read_checked_u32_guard(guard, PMU_BASE + 0x108)?;
    let _ = validate_hs_layout_for_hwcfg(layout, img_bytes.len(), pmu_hwcfg)?;
    if let Err(err) = reset_falcon_engctl(guard, PMU_BASE, 10) {
        if err.deassert_unconfirmed {
            let mut rec = guard.gp104_pmu_i2c_recovery();
            rec.set_pmu_unresolved(true);
            guard.set_gp104_pmu_i2c_recovery(rec);
        }
        return Err(err.errno);
    }
    guard.write(PMU_BASE + 0x10c, 0)?;
    // Track standalone PMU execution strictly after `STARTCPU` succeeds so pre-launch
    // transfer or `STARTCPU` write errors never latch `pmu_unresolved`, while any
    // post-launch failure retains it until halt + HS exit are confirmed.
    load_and_start_hs_falcon(guard, PMU_BASE, img_bytes, layout, |g| {
        let mut rec = g.gp104_pmu_i2c_recovery();
        rec.set_pmu_unresolved(true);
        g.set_gp104_pmu_i2c_recovery(rec);
    })?;

    let (_, _, _, halted) = {
        let mut io = LockedIo { guard };
        wait_falcon_halt_with_hs_cleanup_io(
            &mut io,
            PMU_BASE,
            200_000,
            || {
                // SAFETY: bounded 1 us poll delay for PMU HS ACR unload halt.
                unsafe { nv_rs_os_busy_us(1) };
            },
            |io, sctl| {
                let _ = reset_falcon_engctl_if_hs_mode(io, PMU_BASE, 10, sctl);
            },
        )?
    };
    let mb0_res = guard.read(PMU_BASE + 0x40);
    let mb1 = guard.read(PMU_BASE + 0x44).unwrap_or(u32::MAX);
    let _ = guard.write(PMU_BASE + 0x4, 0x10);
    let pmu_sctl_res = guard.read(PMU_BASE + 0x240);
    let pmu_hs_exit = {
        let mut io = LockedIo { guard };
        reset_falcon_engctl_if_hs_mode(&mut io, PMU_BASE, 10, pmu_sctl_res)
    };
    if halted && pmu_hs_exit.is_ok() {
        let mut rec = guard.gp104_pmu_i2c_recovery();
        rec.set_pmu_unresolved(false);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }
    let post_wpr1 = {
        let mut io = LockedIo { guard };
        read_wpr1_region_checked_io(&mut io).ok()
    };
    notes.note(0x4c47_0268, mb0_res.unwrap_or(u32::MAX));
    notes.note(0x4c47_0269, mb1);
    notes.note(0x4c47_026a, post_wpr1.map_or(0, |p| (p.start >> 8) as u32));
    notes.note(0x4c47_026b, (pre_wpr1.end >> 8) as u32);
    finalize_pmu_hs_unload_outcome(halted, mb0_res, post_wpr1, pmu_hs_exit)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn prepare_sec2_hs_acr(
    guard: &mut LockedGpuRegisters,
    pack: Option<&Pack<'_>>,
    ucode_load_blob: Option<&[u8]>,
    use_580_acr: bool,
    debug_fuse: bool,
    wpr_primary: u64,
    wpr_shadow: u64,
    alloc_bytes: u32,
    attributes: [u32; 2],
    ws: &mut Workspace,
) -> Result<(HeapBuf, usize, hs::Layout), i32> {
    let notes = Notes(guard.pci_token());
    let (mut img_buf, img_len, layout) = if use_580_acr {
        let p = pack.ok_or(-22)?;
        let scratch_len = gp106_acr::scratch_bytes(p).map_err(|_| -22)?;
        let mut scratch = HeapBuf::alloc(scratch_len).ok_or(-12)?;
        let (img_len, lay) = {
            let mut io = LockedIo { guard };
            let mut checked = PriCheckedIo(&mut io);
            match gp106_acr::prepare(&mut checked, p, ws, scratch.as_mut_slice()) {
                Ok(Ok(img)) => (img.bytes.len(), img.layout),
                _ => {
                    notes.note(0x4c47_0119, 2);
                    return Err(-5);
                }
            }
        };
        notes.note(0x4c47_011a, 2);
        validate_hs_layout_bounds(lay, img_len)?;
        (scratch, img_len, lay)
    } else if let Some(blob) = ucode_load_blob {
        let (buf, lay) = prepare_hs_bin(blob, debug_fuse)?;
        notes.note(0x4c47_011a, 1);
        let len = buf.as_slice().len();
        (buf, len, lay)
    } else {
        notes.note(0x4c47_0119, 1);
        return Err(-2);
    };

    let img_bytes = &mut img_buf.as_mut_slice()[..img_len];
    if gp106_acr::patch_wpr(
        img_bytes,
        layout,
        WprRegion {
            primary: wpr_primary,
            shadow: wpr_shadow,
            bytes: alloc_bytes,
            attributes,
        },
    )
    .is_err()
    {
        notes.note(0x4c47_0119, 3);
        return Err(-5);
    }
    Ok((img_buf, img_len, layout))
}

/// Scrubs cold-boot Devinit state off PMU before SEC2 HS ACR authenticates and
/// loads PMU LS whenever the Stage 1 WPR1 carries a PMU client (`has_pmu == true`),
/// regardless of whether the SEC2 HS binary came from the 580 pack or `ucode_load.bin`.
#[inline(never)]
fn reset_pmu_before_sec2_acr_io<R: RegisterIo>(
    io: &mut R,
    has_pmu: bool,
    rec: &mut crate::gpu::Gp104PmuI2cRecovery,
    delay_pulse: impl FnMut(),
    delay_1us: impl FnMut(),
) -> Result<(), Stage1Error> {
    if !has_pmu {
        return Ok(());
    }
    if let Err(err) = reset_falcon_engctl_io(io, PMU_BASE, delay_pulse, delay_1us) {
        if err.deassert_unconfirmed {
            rec.set_pmu_unresolved(true);
        }
        return Err(Stage1Error::stopped(err.errno));
    }
    io.write32(PMU_BASE + 0x10c, 0)
        .map_err(|_| Stage1Error::stopped(-5))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_sec2_hs_acr(
    guard: &mut LockedGpuRegisters,
    img_bytes: &[u8],
    layout: hs::Layout,
    wpr_primary: u64,
    alloc_bytes: u32,
    attributes: [u32; 2],
    has_pmu: bool,
) -> Result<Stage1Result, Stage1Error> {
    let notes = Notes(guard.pci_token());
    let sec2_hwcfg =
        read_checked_u32_guard(guard, SEC2_BASE + 0x108).map_err(Stage1Error::stopped)?;
    let _ = validate_hs_layout_for_hwcfg(layout, img_bytes.len(), sec2_hwcfg)
        .map_err(Stage1Error::stopped)?;
    if has_pmu {
        let mut rec = guard.gp104_pmu_i2c_recovery();
        let res = {
            let mut io = LockedIo { guard };
            reset_pmu_before_sec2_acr_io(
                &mut io,
                has_pmu,
                &mut rec,
                || {
                    // SAFETY: bounded 10 us busy wait for PMU ENGCTL reset pulse.
                    unsafe { nv_rs_os_busy_us(10) };
                },
                || {
                    // SAFETY: bounded 1 us poll delay for PMU IMEM/DMEM scrub completion.
                    unsafe { nv_rs_os_busy_us(1) };
                },
            )
        };
        guard.set_gp104_pmu_i2c_recovery(rec);
        res?;
    }

    if let Err(err) = reset_falcon_engctl(guard, SEC2_BASE, 5) {
        if err.deassert_unconfirmed {
            let mut rec = guard.gp104_pmu_i2c_recovery();
            rec.set_stage1_sec2_unresolved(true);
            guard.set_gp104_pmu_i2c_recovery(rec);
            return Err(Stage1Error::unconfirmed_sec2(err.errno));
        }
        return Err(Stage1Error::stopped(err.errno));
    }

    // Enable physical VRAM DMA on SEC2 without a virtual context binding, and
    // zero the first 128 bytes of SEC2 EMEM (`argv = 0x0100_0000` boot-arg block).
    {
        let mut io = LockedIo { guard };
        rmw_reg_checked_io(&mut io, SEC2_BASE + 0x624, 0, 0x80).map_err(Stage1Error::stopped)?;
        rmw_reg_checked_io(&mut io, SEC2_BASE + 0x10c, 1, 0).map_err(Stage1Error::stopped)?;
    }
    for i in 0..8u32 {
        guard
            .write(SEC2_BASE + 0x600 + i * 4, 0x4)
            .map_err(Stage1Error::stopped)?;
    }
    guard
        .write(SEC2_EMEMC0, 1 << 24)
        .map_err(Stage1Error::stopped)?;
    for _ in 0..32u32 {
        guard.write(SEC2_EMEMD0, 0).map_err(Stage1Error::stopped)?;
    }

    // Record WPR1 ownership and unconfirmed SEC2 execution strictly after
    // `STARTCPU` succeeds so pre-launch transfer or `STARTCPU` write errors
    // never fabricate `wpr_owned = true`, while any post-launch failure retains
    // both obligations until confirmed.
    load_and_start_hs_falcon(guard, SEC2_BASE, img_bytes, layout, |g| {
        let mut rec = g.gp104_pmu_i2c_recovery();
        rec.set_wpr_obligation(true);
        rec.set_wpr_has_gr_clients(true);
        rec.set_stage1_sec2_unresolved(true);
        g.set_gp104_pmu_i2c_recovery(rec);
    })
    .map_err(Stage1Error::stopped)?;

    let (elapsed_us, cpuctl, irqstat, halted) = {
        let mut io = LockedIo { guard };
        wait_falcon_halt_with_hs_cleanup_io(
            &mut io,
            SEC2_BASE,
            500_000,
            || {
                // SAFETY: bounded 1 us poll delay for SEC2 HS ACR halt.
                unsafe { nv_rs_os_busy_us(1) };
            },
            |io, sctl| {
                let _ = reset_falcon_engctl_if_hs_mode(io, SEC2_BASE, 5, sctl);
            },
        )
        .map_err(Stage1Error::unconfirmed_sec2)?
    };
    let _ = guard.write(SEC2_BASE + 0x4, 0x10);
    notes.note(0x4c47_0150, elapsed_us);
    notes.note(0x4c47_0151, irqstat);

    let (mb_status, mb) = {
        let mut raw_io = LockedIo { guard };
        let mut io = PriCheckedIo(&mut raw_io);
        gp106_acr_verify::check_mailbox(&mut io).unwrap_or((NvStatus(0xffff), Default::default()))
    };
    let exci = guard.read(SEC2_BASE + 0xd0).unwrap_or(u32::MAX);
    let sec2_sctl_res = guard.read(SEC2_BASE + 0x240);
    let sec2_sctl = sec2_sctl_res.unwrap_or(u32::MAX);

    let (wpr1, wpr2, wpr_verify) = {
        let mut raw_io = LockedIo { guard };
        let mut io = PriCheckedIo(&mut raw_io);
        let r1 = acr_wpr_region::read_region(&mut io, 1)
            .ok()
            .and_then(Result::ok);
        let r2 = acr_wpr_region::read_region(&mut io, 2)
            .ok()
            .and_then(Result::ok);
        let st = gp106_acr_verify::check_regions(
            &mut io,
            WprExpectation {
                primary: wpr_primary,
                allocation_bytes: alloc_bytes,
                write_mask: attributes[1],
            },
        )
        .unwrap_or(NvStatus(0xffff));
        (r1, r2, st)
    };
    let fecs_sctl = guard.read(FECS_BASE + 0x240).unwrap_or(u32::MAX);
    let gpccs_sctl = guard.read(GPCCS_BASE + 0x240).unwrap_or(u32::MAX);
    let pmu_sctl_res = guard.read(PMU_BASE + 0x240);
    let pmu_sctl = pmu_sctl_res.unwrap_or(u32::MAX);

    // If SEC2 remained in HS mode after locking WPR1 & authenticating PMU/GR,
    // reset SEC2 so it is not left wedged (WPR1 and PMU LS stay intact).
    // Propagate SCTL read/PRI errors and verify post-reset HS exit.
    let sec2_reset_res = {
        let mut io = LockedIo { guard };
        reset_falcon_engctl_if_hs_mode(&mut io, SEC2_BASE, 5, sec2_sctl_res)
    };
    let sec2_final_sctl_res = match sec2_reset_res {
        Ok(final_w) => Ok(final_w),
        Err(_) => sec2_sctl_res,
    };
    let sec2_reset_err = sec2_reset_res.err();
    if halted && sec2_reset_err.is_none() {
        let mut rec = guard.gp104_pmu_i2c_recovery();
        rec.set_stage1_sec2_unresolved(false);
        guard.set_gp104_pmu_i2c_recovery(rec);
    }

    notes.note(0x4c47_0120, mb.first);
    notes.note(0x4c47_0121, mb.second);
    notes.note(0x4c47_0122, cpuctl);
    notes.note(0x4c47_0123, exci);
    notes.note(0x4c47_0124, sec2_sctl);
    if let Some(r) = wpr1 {
        notes.note(0x4c47_0125, (r.start >> 8) as u32);
        notes.note(0x4c47_0126, (r.end >> 8) as u32);
        notes.note(0x4c47_0127, (r.third << 16) | (r.fourth & 0xffff));
    }
    notes.note(0x4c47_0128, wpr_verify.0);
    notes.note(0x4c47_0129, fecs_sctl);
    notes.note(0x4c47_012a, gpccs_sctl);
    if let Some(r2) = wpr2 {
        notes.note(0x4c47_012d, (r2.start >> 8) as u32);
        notes.note(0x4c47_012e, (r2.end >> 8) as u32);
    }
    notes.note(0x4c47_0274, pmu_sctl);

    finalize_sec2_hs_acr_outcome(halted, mb_status, wpr_verify, sec2_reset_err)?;
    let pmu_ls_ready = stage1_pmu_ls_ready(has_pmu, pmu_sctl_res);
    let sec2_ls_ready = is_valid_sctl_ls_ready(sec2_final_sctl_res);
    Ok(Stage1Result {
        wpr_primary,
        alloc_bytes,
        mailbox0: mb.first,
        wpr1_locked: true,
        has_pmu,
        pmu_ls_ready,
        sec2_ls_ready,
    })
}

fn verify_falcon_exited_hs(sctl_res: Result<u32, i32>) -> Result<u32, i32> {
    let w = sctl_res?;
    if is_pri_fault_word(w) || (w & 0x2) != 0 {
        return Err(-5);
    }
    Ok(w)
}

#[inline(never)]
fn reset_falcon_engctl_if_hs_mode_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    sctl_res: Result<u32, i32>,
    delay_pulse: impl FnMut(),
    delay_1us: impl FnMut(),
) -> Result<u32, i32> {
    let w = sctl_res?;
    if is_pri_fault_word(w) {
        return Err(-5);
    }
    if (w & 0x2) != 0 {
        reset_falcon_engctl_io(io, base, delay_pulse, delay_1us).map_err(|e| e.errno)?;
        return verify_falcon_exited_hs(io.read32(base + 0x240).map_err(|_| -5));
    }
    Ok(w)
}

#[inline(never)]
fn reset_falcon_engctl_if_hs_mode(
    io: &mut LockedIo<'_>,
    base: u32,
    pulse_us: u32,
    sctl_res: Result<u32, i32>,
) -> Result<u32, i32> {
    reset_falcon_engctl_if_hs_mode_io(
        io,
        base,
        sctl_res,
        || {
            // SAFETY: bounded microsecond post-HS ENGCTL reset hold.
            unsafe { nv_rs_os_busy_us(pulse_us) };
        },
        || {
            // SAFETY: bounded 1 us poll delay for Falcon IMEM/DMEM scrub completion.
            unsafe { nv_rs_os_busy_us(1) };
        },
    )
}

#[inline(never)]
fn restore_flush_address_register(
    guard: &mut LockedGpuRegisters,
    notes: &Notes,
    flush_word: Option<u32>,
) -> Result<(), i32> {
    if let Some(expected) = flush_word {
        let cur = read_checked_u32_guard(guard, FLUSH_ADDRESS_REGISTER)?;
        if cur != expected {
            notes.note(0x4c47_010e, cur);
            guard.write(FLUSH_ADDRESS_REGISTER, expected)?;
            if read_checked_u32_guard(guard, FLUSH_ADDRESS_REGISTER)? != expected {
                return Err(-5);
            }
        }
    }
    Ok(())
}

/// Unified GP106 pre-ACR precondition guard enforced before BOTH Stage 1 ACR
/// and any legacy ACR fallback (regardless of `runtime` or firmware presence):
/// 1. Verifies WPR1 ownership through `PriCheckedIo` (refusing foreign-locked
///    WPR1 with `-EBUSY` and PRI faults with `-EIO`).
/// 2. Restores and verifies `FLUSH_ADDRESS_REGISTER` when `flush_word` was
///    programmed by the runtime wrapper (recovering from Devinit overwrites
///    before either Stage 1 or legacy ACR touches hardware).
#[inline(never)]
pub(crate) fn prepare_gp106_acr_preconditions(
    guard: &mut LockedGpuRegisters,
    flush_word: Option<u32>,
) -> Result<(), i32> {
    let _ = check_wpr1_ownership_under_guard(guard)?;
    let notes = Notes(guard.pci_token());
    restore_flush_address_register(guard, &notes, flush_word)
}

/// Validates any present standalone `ucode_unload.bin` (including PMU `HWCFG`
/// IMEM/DMEM capacity) and rejects non-`-ENOENT` standalone unload acquisition
/// errors before touching hardware even when a packed unload image is also
/// available: retirement and recovery always prefer a present standalone image
/// and propagate parse, capacity, or acquisition errors rather than falling back
/// to packed unload. Only permits falling back to packed unload when standalone
/// `ucode_unload.bin` is genuinely absent (`-ENOENT`).
fn validate_standalone_unload_if_present(
    unload_blob: Option<&[u8]>,
    unload_err: i32,
    has_pack_unload: bool,
    debug_mode: bool,
    pmu_hwcfg: u32,
) -> Result<(), i32> {
    if let Some(blob) = unload_blob {
        let (buf, lay) = prepare_hs_bin(blob, debug_mode)?;
        let _ = validate_hs_layout_for_hwcfg(lay, buf.as_slice().len(), pmu_hwcfg)?;
        Ok(())
    } else if unload_err != -2 {
        Err(unload_err)
    } else if has_pack_unload {
        Ok(())
    } else {
        Err(-2)
    }
}

/// Validates the packed unloader route only when standalone `ucode_unload.bin`
/// is absent so an unused packed unloader cannot veto startup when standalone
/// retirement firmware governs.
fn resolve_pack_unload_eligibility(
    has_unload: bool,
    runtime_pack: Option<&Pack<'_>>,
) -> Result<bool, i32> {
    if has_unload {
        return Ok(false);
    }
    match runtime_pack.map(crate::gp104_pmu_i2c::can_unload_with_pack) {
        Some(res) => res,
        None => Ok(false),
    }
}

/// Converts an optional `LoadedPack` acquisition result into `Ok(Some(Pack))` or
/// `Ok(None)` ONLY when the pack was omitted or genuinely absent (`-ENOENT`), while
/// propagating operational loader errors (`-EIO`, `-ENOMEM`, etc.) and corrupt pack
/// format errors (`-EINVAL`) instead of silently falling back to loose firmware.
fn resolve_optional_pack<'a>(
    loaded_res: Option<&'a Result<LoadedPack, crate::firmware_pack::Error>>,
) -> Result<Option<Pack<'a>>, i32> {
    match loaded_res {
        None => Ok(None),
        Some(Ok(loaded)) => loaded.pack().map(Some).map_err(|_| -22),
        Some(Err(crate::firmware_pack::Error::Request(-2))) => Ok(None),
        Some(Err(crate::firmware_pack::Error::Request(code))) => Err(*code),
        Some(Err(crate::firmware_pack::Error::Format(_))) => Err(-22),
    }
}

/// Execute Stage 1 GP106 pre-WPR1 prep, WPR1 composition/upload, and SEC2 HS ACR boot.
///
/// Returns `Ok(None)` without mutating hardware when `vram_bytes` does not leave room
/// above `legacy_vram_window`'s RM allocator cursor or when required optional prerequisites
/// (ACR loader firmware, NVDEC VPR scrubber when VPR/WPR2 is active, or PMU ACR unload
/// when WPR1 is already locked) are unavailable. Hardware failures during scrubbing,
/// unloading, WPR1 upload, or SEC2 HS execution always propagate as `Err(...)`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_stage1_acr(
    guard: &mut LockedGpuRegisters,
    legacy_fw: &Result<LoadedPack, crate::firmware_pack::Error>,
    gp104_runtime_fw: Option<&Result<LoadedPack, crate::firmware_pack::Error>>,
    fw: &Gp106Stage1Firmware,
    vram_bytes: u64,
    flush_word: Option<u32>,
    retired_pages: Option<&[u64]>,
    reserved_ranges: &[ReservedRange],
) -> Result<Stage1Outcome, Stage1Error> {
    // Reject foreign-owned locked WPR1 before any `Skipped` fallback (including
    // incomplete GR firmware) so the caller never falls through to legacy ACR
    // writes against a foreign WPR1.
    let _ = check_wpr1_ownership_under_guard(guard).map_err(Stage1Error::stopped)?;
    let recovery = guard.gp104_pmu_i2c_recovery();
    // Propagate operational firmware-loader failures (`-ENOMEM`, `-EIO`, etc.) on
    // required GR boot files or standalone unload instead of silently falling back
    // to legacy ACR. Only genuine `-ENOENT` absence permits fallback.
    if let Some(err) = fw.boot_gr_error() {
        return Err(Stage1Error::stopped(err));
    }
    let unload_err = fw.slot_err(FW_ACR_UNLOAD);
    if fw.bytes(FW_ACR_UNLOAD).is_none() && unload_err != -2 {
        return Err(Stage1Error::stopped(unload_err));
    }
    if !fw.has_boot_gr_fw() {
        // Check VPR/WPR2 before returning `Skipped` so missing GR firmware cannot
        // let `adapter_start` fall through to legacy HS ACR while scrubbing is required.
        let mut io = LockedIo { guard };
        let need_scrub = check_vpr_scrub_prerequisite_io(
            &mut io,
            fw.bytes(FW_NVDEC_SCRUBBER).is_some(),
            fw.slot_err(FW_NVDEC_SCRUBBER),
        )
        .map_err(Stage1Error::stopped)?;
        return if need_scrub {
            Err(Stage1Error::stopped(-2))
        } else {
            Ok(Stage1Outcome::Skipped(Stage1SkipReason::MissingGrFirmware))
        };
    }
    let legacy_pack = resolve_optional_pack(Some(legacy_fw)).map_err(Stage1Error::stopped)?;
    let runtime_pack = resolve_optional_pack(gp104_runtime_fw).map_err(Stage1Error::stopped)?;
    let acr_pack = select_gp106_acr_pack(legacy_pack.as_ref(), runtime_pack.as_ref());

    let sec2_fallback = match (
        fw.bytes(FW_SEC2_DESC),
        fw.bytes(FW_SEC2_IMAGE),
        fw.bytes(FW_SEC2_SIG),
    ) {
        (Some(desc), Some(img), Some(sig_b)) => Some((desc, img, sig_b)),
        _ => None,
    };
    let has_ucode_load = fw.bytes(FW_ACR_LOAD).is_some();
    let has_scrubber = fw.bytes(FW_NVDEC_SCRUBBER).is_some();
    let has_unload = fw.bytes(FW_ACR_UNLOAD).is_some();
    let has_pack_unload =
        resolve_pack_unload_eligibility(has_unload, runtime_pack.as_ref())
            .map_err(Stage1Error::stopped)?;

    let ws_store = Storage::zeroed(mem::size_of::<Workspace>())
        .filter(|s| s.aligned_for::<Workspace>())
        .ok_or(Stage1Error::stopped(-12))?;
    // SAFETY: `ws_store` is exclusively owned, zeroed, and aligned for `Workspace`.
    let ws = unsafe { ws_store.pointer.cast::<Workspace>().as_mut() };

    let clients_store = Storage::zeroed(mem::size_of::<MaybeUninit<Stage1Clients<'_>>>())
        .filter(|s| s.aligned_for::<MaybeUninit<Stage1Clients<'_>>>())
        .ok_or(Stage1Error::stopped(-12))?;
    // SAFETY: `clients_store` is exclusively owned, aligned storage for `MaybeUninit<Stage1Clients>`;
    // `MaybeUninit` permits any initial bit pattern.
    let clients_uninit = unsafe {
        clients_store
            .pointer
            .cast::<MaybeUninit<Stage1Clients<'_>>>()
            .as_mut()
    };

    let preflight = {
        let mut io = LockedIo { guard };
        stage1_preflight_io(
            &mut io,
            vram_bytes,
            retired_pages,
            reserved_ranges,
            runtime_pack.as_ref(),
            acr_pack,
            sec2_fallback,
            has_ucode_load,
            has_scrubber,
            has_unload,
            Stage1FwErrors::from_fw(fw),
            has_pack_unload,
            recovery,
            ws,
            clients_uninit,
        )
        .map_err(Stage1Error::stopped)?
    };
    let Stage1Preflight {
        wpr_primary,
        wpr_shadow,
        need_scrub,
        need_unload,
        has_pmu: _,
        pmu_hwcfg,
        sec2_hwcfg,
    } = match preflight {
        Ok(p) => p,
        Err(reason) => return Ok(Stage1Outcome::Skipped(reason)),
    };
    // SAFETY: `stage1_preflight_io` returned `Ok(Ok(_))`, which initializes every
    // field of `clients_uninit` in place; `clients_store` stays alive through composition.
    let clients = unsafe { clients_uninit.assume_init_ref() };

    // Compose the complete WPR1 blob and validate/prepare every required HS image
    // (scrubber, unload, and SEC2 HS ACR loader) BEFORE any hardware register write,
    // NVDEC VPR scrub, PMU ACR unload, or WPR1 upload so missing/corrupt firmware fails
    // closed without mutating GPU state. Always unload any owned pre-locked WPR1 and
    // authenticate the newly composed WPR1 image rather than trusting existing bounds.
    let fuse_word = read_checked_fuse_word(guard).map_err(Stage1Error::stopped)?;
    let debug_mode = (fuse_word >> 20) & 1 != 0;
    let (total_bytes, alloc_bytes, attrs, has_pmu, blob_buf) =
        compose_wpr1(fw, clients, ws, wpr_primary, debug_mode).map_err(Stage1Error::stopped)?;

    let use_580_acr = has_pmu && acr_pack.is_some_and(gp106_acr::records_present);
    let attributes = if use_580_acr { attrs } else { [0xfu32, 0xcu32] };
    let notes = Notes(guard.pci_token());

    let scrubber_hs = if need_scrub {
        let (buf, lay) = prepare_hs_bin(
            fw.bytes(FW_NVDEC_SCRUBBER)
                .ok_or(Stage1Error::stopped(-2))?,
            debug_mode,
        )
        .map_err(Stage1Error::stopped)?;
        let pmc_now = read_checked_u32_guard(guard, PMC_ENABLE).map_err(Stage1Error::stopped)?;
        if (pmc_now & PMC_ENABLE_NVDEC) != 0 {
            let nvdec_hwcfg =
                read_checked_u32_guard(guard, NVDEC_BASE + 0x108).map_err(Stage1Error::stopped)?;
            let _ = validate_hs_layout_for_hwcfg(lay, buf.as_slice().len(), nvdec_hwcfg)
                .map_err(Stage1Error::stopped)?;
        }
        Some((buf, lay))
    } else {
        None
    };
    let unload_hs = if need_unload {
        let (buf, lay) = prepare_hs_bin(
            fw.bytes(FW_ACR_UNLOAD)
                .ok_or(Stage1Error::stopped(unload_err))?,
            debug_mode,
        )
        .map_err(Stage1Error::stopped)?;
        let _ = validate_hs_layout_for_hwcfg(lay, buf.as_slice().len(), pmu_hwcfg)
            .map_err(Stage1Error::stopped)?;
        Some((buf, lay))
    } else {
        validate_standalone_unload_if_present(
            fw.bytes(FW_ACR_UNLOAD),
            unload_err,
            has_pack_unload,
            debug_mode,
            pmu_hwcfg,
        )
        .map_err(Stage1Error::stopped)?;
        None
    };
    let (sec2_hs_buf, sec2_hs_len, sec2_hs_layout) = prepare_sec2_hs_acr(
        guard,
        acr_pack,
        fw.bytes(FW_ACR_LOAD),
        use_580_acr,
        debug_mode,
        wpr_primary,
        wpr_shadow,
        alloc_bytes,
        attributes,
        ws,
    )
    .map_err(Stage1Error::stopped)?;
    let _ = validate_hs_layout_for_hwcfg(sec2_hs_layout, sec2_hs_len, sec2_hwcfg)
        .map_err(Stage1Error::stopped)?;

    guard
        .check_or_claim_gp104_recovery()
        .map_err(Stage1Error::stopped)?;
    if guard.devinit_progress().get() == DevinitProgress::DmaRetained {
        return Err(Stage1Error::stopped(-5));
    }
    let imported = guard
        .reserve_gp104_recovery_slot()
        .map_err(Stage1Error::stopped)?;
    if imported && !guard.gp104_pmu_i2c_recovery().is_clean() {
        return Err(Stage1Error::stopped(-16));
    }

    restore_flush_address_register(guard, &notes, flush_word).map_err(Stage1Error::stopped)?;

    // Validate the inherited PRAMIN aperture (`0x1700`) before any destructive
    // scrub or unload so a non-VID or PRI-faulting BAR0 window fails closed early.
    let mut pre_win = pramin::Window::new();
    crate::gp104_pmu_i2c::refresh_pramin_window(guard, &mut pre_win)
        .map_err(|_| Stage1Error::stopped(-5))?;

    if let Some((buf, lay)) = scrubber_hs {
        run_nvdec_vpr_scrubber(guard, buf.as_slice(), lay).map_err(Stage1Error::stopped)?;
    }
    if let Some((buf, lay)) = unload_hs {
        run_pmu_hs_acr_unload(guard, buf.as_slice(), lay).map_err(Stage1Error::stopped)?;
    }

    notes.note(0x4c47_0112, total_bytes as u32);
    notes.note(0x4c47_0113, alloc_bytes);
    let (rb_pri, rb_shd) = upload_wpr_pair(
        guard,
        wpr_primary,
        wpr_shadow,
        &blob_buf.as_slice()[..total_bytes],
        alloc_bytes,
    )
    .map_err(Stage1Error::stopped)?;
    drop(blob_buf);
    notes.note(0x4c47_0115, rb_pri);
    notes.note(0x4c47_0116, rb_shd);

    match run_sec2_hs_acr(
        guard,
        &sec2_hs_buf.as_slice()[..sec2_hs_len],
        sec2_hs_layout,
        wpr_primary,
        alloc_bytes,
        attributes,
        has_pmu,
    ) {
        Ok(res) => Ok(Stage1Outcome::Ran(res)),
        Err(err) => {
            if !guard.gp104_pmu_i2c_recovery().wpr_owned() {
                guard.release_gp104_recovery_if_clean();
            } else if err.sec2_stopped {
                let unlocked = {
                    let mut io = LockedIo { guard };
                    read_wpr1_region_checked_io(&mut io)
                        .ok()
                        .is_some_and(is_wpr_unlocked)
                };
                if unlocked {
                    let mut rec = guard.gp104_pmu_i2c_recovery();
                    rec.set_wpr_obligation(false);
                    guard.set_gp104_pmu_i2c_recovery(rec);
                    guard.release_gp104_recovery_if_clean();
                }
            }
            Err(err)
        }
    }
}

/// Reads `hs::REG_10AC08` (PMU/SEC2 HS signature debug-fuse word) and rejects
/// register read errors as well as `0xbad*` / `u32::MAX` PRI-fault words.
pub(crate) fn read_checked_fuse_word(guard: &mut LockedGpuRegisters) -> Result<u32, i32> {
    read_checked_u32_guard(guard, hs::REG_10AC08)
}

/// Clears the WPR1 ownership obligation on the active recovery record, drops the
/// register lock, and releases the pinned recovery slot if no other obligations remain.
pub(crate) fn clear_wpr1_obligation_and_release(guard: LockedGpuRegisters, lease: &GpuLease) {
    let mut rec = guard.gp104_pmu_i2c_recovery();
    rec.set_wpr_obligation(false);
    guard.set_gp104_pmu_i2c_recovery(rec);
    drop(guard);
    lease.release_gp104_recovery_if_clean();
}

#[inline]
fn falcon_cpuctl_halted(word: u32) -> bool {
    falcon_halt_observed(word, 0)
}

fn falcon_cpuctl_stopped(word: u32) -> bool {
    !is_pri_fault_word(word) && (word & 0x30) != 0 && (word & 0x02) == 0
}

#[inline(never)]
fn reconcile_stage1_falcon_under_guard(
    guard: &mut LockedGpuRegisters,
    base: u32,
    reset_falcon: impl FnOnce(&mut LockedGpuRegisters) -> Result<(), i32>,
) -> Result<(), i32> {
    // Only skip a hardware reset when the falcon explicitly reports HALTED (bit 4)
    // with STARTCPU clear and NS mode; a sleeping/stopped-without-halt state is reset.
    let already_halted = {
        let not_in_reset =
            read_checked_u32_guard(guard, base + 0x3c0).is_ok_and(|w| (w & 1) == 0);
        let cpuctl = guard.read(base + 0x100);
        let sctl = guard.read(base + 0x240);
        not_in_reset && cpuctl.is_ok_and(falcon_cpuctl_halted) && verify_falcon_exited_hs(sctl).is_ok()
    };
    if !already_halted {
        reset_falcon(guard).map_err(|_| -16)?;
        let cpuctl = guard.read(base + 0x100).map_err(|_| -16)?;
        if !falcon_cpuctl_stopped(cpuctl) {
            return Err(-16);
        }
        verify_falcon_exited_hs(guard.read(base + 0x240)).map_err(|_| -16)?;
    }
    Ok(())
}

#[inline(never)]
fn reconcile_stage1_nvdec_io<R: RegisterIo>(
    io: &mut R,
    mut delay_5us: impl FnMut(),
) -> Result<(), i32> {
    // Only skip the NVDEC PMC reset pulse when `PMC_ENABLE_NVDEC` (bit 15) is
    // confirmed enabled AND NVDEC explicitly reports HALTED (bit 4) with STARTCPU
    // clear and NS mode. If a prior failed re-enable left NVDEC gated off, always
    // pulse/re-enable and confirm `PMC_ENABLE_NVDEC` before clearing the obligation.
    let pmc_enabled =
        read_checked_u32_io(io, PMC_ENABLE).is_ok_and(|w| (w & PMC_ENABLE_NVDEC) != 0);
    let already_halted = pmc_enabled
        && io
            .read32(NVDEC_BASE + 0x100)
            .is_ok_and(falcon_cpuctl_halted)
        && verify_falcon_exited_hs(io.read32(NVDEC_BASE + 0x240).map_err(|_| -5)).is_ok();
    if !already_halted {
        pulse_nvdec_pmc_reset_io(io, &mut delay_5us).map_err(|_| -16)?;
        delay_5us();
        let pmc_after = read_checked_u32_io(io, PMC_ENABLE).map_err(|_| -16)?;
        if (pmc_after & PMC_ENABLE_NVDEC) == 0 {
            return Err(-16);
        }
        let cpuctl = io.read32(NVDEC_BASE + 0x100).map_err(|_| -16)?;
        if !falcon_cpuctl_stopped(cpuctl) {
            return Err(-16);
        }
        verify_falcon_exited_hs(io.read32(NVDEC_BASE + 0x240).map_err(|_| -5)).map_err(|_| -16)?;
    }
    Ok(())
}

/// Confirms a previously unconfirmed Stage 1 NVDEC VPR scrubber falcon is enabled in
/// `PMC_ENABLE`, has stopped, and has exited HS mode before any subsequent start or
/// WPR1 unload may proceed.
#[inline(never)]
pub(crate) fn reconcile_stage1_nvdec_under_guard(
    guard: &mut LockedGpuRegisters,
) -> Result<(), i32> {
    let mut rec = guard.gp104_pmu_i2c_recovery();
    if !rec.stage1_nvdec_unresolved() {
        return Ok(());
    }
    {
        let mut io = LockedIo { guard };
        reconcile_stage1_nvdec_io(&mut io, || {
            // SAFETY: bounded 5 us NVDEC PMC reset hold / post-reset settle delay.
            unsafe { nv_rs_os_busy_us(5) };
        })?;
    }
    rec.set_stage1_nvdec_unresolved(false);
    guard.set_gp104_pmu_i2c_recovery(rec);
    Ok(())
}

/// Confirms a previously unconfirmed Stage 1 SEC2 HS ACR falcon has stopped and exited
/// HS mode before any subsequent WPR1 unload or start may proceed.
#[inline(never)]
pub(crate) fn reconcile_stage1_sec2_under_guard(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    let mut rec = guard.gp104_pmu_i2c_recovery();
    if !rec.stage1_sec2_unresolved() {
        return Ok(());
    }
    reconcile_stage1_falcon_under_guard(guard, SEC2_BASE, |g| {
        reset_falcon_engctl(g, SEC2_BASE, 5).map_err(|e| e.errno)
    })?;
    rec.set_stage1_sec2_unresolved(false);
    guard.set_gp104_pmu_i2c_recovery(rec);
    Ok(())
}

/// Confirms PMU has exited HS mode (`SCTL.HSMODE == 0` and not a PRI fault)
/// before `reconcile_non_wpr_under_guard` clears a pending `pmu_unresolved` flag.
pub(crate) fn verify_pmu_exited_hs_under_guard(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    verify_falcon_exited_hs(guard.read(PMU_BASE + 0x240)).map(|_| ())
}

/// Unloads WPR1 under an already-held register guard using `nvidia/gp106/acr/ucode_unload.bin`.
/// Returns `Ok(true)` when WPR1 is confirmed unlocked, `Ok(false)` ONLY when `ucode_unload.bin`
/// is genuinely absent (`-ENOENT`, allowing packed fallback), or `Err(...)` on acquisition,
/// hardware, or image failure.
#[inline(never)]
pub(crate) fn unload_wpr1_with_fw(
    guard: &mut LockedGpuRegisters,
    fw: &Gp106Stage1Firmware,
) -> Result<bool, i32> {
    let rec = guard.gp104_pmu_i2c_recovery();
    if rec.pmu_unresolved() || rec.stage1_sec2_unresolved() || rec.stage1_nvdec_unresolved() {
        return Err(-16);
    }
    let pre_wpr1 = {
        let mut io = LockedIo { guard };
        read_wpr1_region_checked_io(&mut io)?
    };
    if is_wpr_unlocked(pre_wpr1) {
        return Ok(true);
    }
    let Some(blob) = fw.bytes(FW_ACR_UNLOAD) else {
        let unload_err = fw.slot_err(FW_ACR_UNLOAD);
        return if unload_err == -2 {
            Ok(false)
        } else {
            Err(unload_err)
        };
    };
    let fuse_word = read_checked_fuse_word(guard)?;
    let debug_mode = (fuse_word >> 20) & 1 != 0;
    let (buf, lay) = prepare_hs_bin(blob, debug_mode)?;
    run_pmu_hs_acr_unload(guard, buf.as_slice(), lay)?;
    Ok(true)
}

fn retain_wpr1_under_guard(guard: &mut LockedGpuRegisters, set_pmu_unresolved: bool) {
    let mut rec = guard.gp104_pmu_i2c_recovery();
    rec.set_wpr_obligation(true);
    rec.set_wpr_has_gr_clients(true);
    if set_pmu_unresolved {
        rec.set_pmu_unresolved(true);
    }
    guard.set_gp104_pmu_i2c_recovery(rec);
}

fn retain_wpr1_obligation_without_guard(lease: &GpuLease) {
    let mut rec = Gp104PmuI2cRecovery::default();
    rec.set_wpr_obligation(true);
    rec.set_wpr_has_gr_clients(true);
    lease.retain_gp104_pmu_i2c_recovery(rec);
}

fn retain_wpr1_obligation(lease: &GpuLease) {
    // SAFETY: called in sleepable runtime stop/rollback context with no register lock held.
    if let Ok(mut guard) = unsafe { lease.lock_register_io() } {
        retain_wpr1_under_guard(&mut guard, false);
    } else {
        retain_wpr1_obligation_without_guard(lease);
    }
}

/// Retires a Stage 1-owned GP106 WPR1 region on runtime stop or start rollback.
///
/// When `allow_hw_unload` is false (engines remain retained after a failed `deactivate_runtime`),
/// hardware is left undisturbed and the WPR1 recovery obligation stays retained for the next
/// start's `reconcile_recovery_with_gp106_fw`. Otherwise unloads WPR1 via `ucode_unload.bin`
/// or the 580 `gp104-runtime.fw` unload image, clearing the obligation only after confirming
/// WPR1 is unlocked, or retaining it and returning `Err(...)` if teardown fails.
#[inline(never)]
pub(crate) fn retire_stage1_wpr1(
    lease: &GpuLease,
    gp106_fw: Option<&Result<Gp106Stage1Firmware, i32>>,
    gp104_runtime_fw: Option<&Result<LoadedPack, crate::firmware_pack::Error>>,
    allow_hw_unload: bool,
) -> Result<(), i32> {
    if !allow_hw_unload {
        // Preserve `wpr_owned` independently of NVDEC-only pre-lock stop failures;
        // only retain WPR1 when this driver already owns WPR1.
        // SAFETY: called in sleepable runtime stop/rollback context with no register lock held.
        if let Ok(mut guard) = unsafe { lease.lock_register_io() } {
            if guard.gp104_pmu_i2c_recovery().wpr_owned() {
                retain_wpr1_under_guard(&mut guard, false);
            }
        } else if lease.gp104_pmu_i2c_recovery().wpr_owned() {
            retain_wpr1_obligation_without_guard(lease);
        }
        return Ok(());
    }
    // SAFETY: called in sleepable runtime stop/rollback context with no register lock held.
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(g) => g,
        Err(err) => {
            if lease.gp104_pmu_i2c_recovery().wpr_owned() {
                retain_wpr1_obligation_without_guard(lease);
            }
            return Err(err);
        }
    };
    let rec = guard.gp104_pmu_i2c_recovery();
    if rec.stage1_sec2_unresolved() || rec.stage1_nvdec_unresolved() {
        // Preserve `wpr_owned` independently of Falcon-stop recovery obligations:
        // an NVDEC-only failure before WPR1 lock must never fabricate `wpr_owned = true`
        // (which could later misclassify and unload a foreign WPR1).
        if rec.wpr_owned() {
            retain_wpr1_under_guard(&mut guard, false);
        }
        drop(guard);
        return Err(-16);
    }
    if !rec.wpr_owned() {
        drop(guard);
        lease.release_gp104_recovery_if_clean();
        return Ok(());
    }
    let already_unlocked = if guard.gp104_pmu_i2c_recovery().pmu_unresolved() {
        false
    } else {
        match read_wpr1_region_checked_under_guard(&mut guard) {
            Ok(r1) => is_wpr_unlocked(r1),
            Err(err) => {
                // Fail closed on a PRI-faulting or unreadable WPR1 descriptor:
                // retain ownership without running standalone or packed unload.
                retain_wpr1_under_guard(&mut guard, false);
                drop(guard);
                return Err(err);
            }
        }
    };
    let standalone_res = if already_unlocked {
        Ok(true)
    } else if let Some(fw_res) = gp106_fw {
        match fw_res {
            Ok(fw) => unload_wpr1_with_fw(&mut guard, fw),
            Err(err) => Err(*err),
        }
    } else {
        Ok(false)
    };
    if guard.gp104_pmu_i2c_recovery().pmu_unresolved() {
        // Standalone PMU unloader started and was NOT confirmed stopped (halt + HS exit);
        // never fall back to the packed helper (which accepts an unlocked descriptor
        // without verifying prior PMU quiescence). Retain both obligations for next open.
        retain_wpr1_under_guard(&mut guard, true);
        drop(guard);
        return Err(-5);
    }
    match standalone_res {
        Ok(true) => {
            clear_wpr1_obligation_and_release(guard, lease);
            return Ok(());
        }
        Ok(false) => {}
        Err(err) => {
            // Propagate hardware/read/image/acquisition errors from `unload_wpr1_with_fw`
            // instead of falling through to the packed unload path.
            retain_wpr1_under_guard(&mut guard, false);
            drop(guard);
            return Err(err);
        }
    }
    let fuse_word = match read_checked_fuse_word(&mut guard) {
        Ok(word) => word,
        Err(err) => {
            retain_wpr1_under_guard(&mut guard, false);
            drop(guard);
            return Err(err);
        }
    };
    drop(guard);
    let mut unloaded = false;
    if let Some(Ok(loaded)) = gp104_runtime_fw {
        if let Ok(pack) = loaded.pack() {
            unloaded =
                crate::gp104_pmu_i2c::unload_owned_wpr1_with_pack(lease, &pack, fuse_word, true);
        }
    }
    if unloaded {
        // SAFETY: called in sleepable runtime stop/rollback context with no register lock held.
        let guard = match unsafe { lease.lock_register_io() } {
            Ok(g) => g,
            Err(err) => {
                retain_wpr1_obligation_without_guard(lease);
                return Err(err);
            }
        };
        clear_wpr1_obligation_and_release(guard, lease);
        Ok(())
    } else {
        retain_wpr1_obligation(lease);
        Err(-5)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    struct MockIo {
        reads: Vec<(u32, u32)>,
        writes: Vec<(u32, u32)>,
    }

    impl MockIo {
        fn new(reads: &[(u32, u32)]) -> Self {
            Self {
                reads: reads.to_vec(),
                writes: Vec::new(),
            }
        }
    }

    impl RegisterIo for MockIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some(pos) = self.reads.iter().position(|&(r, _)| r == offset) {
                Ok(self.reads.remove(pos).1)
            } else {
                Ok(0)
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            Ok(())
        }
    }

    impl acr_wpr_region::Services for MockIo {
        fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }

        fn log_region(
            &mut self,
            _module: u32,
            _location: u32,
            _region: u32,
        ) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    pub(crate) fn make_test_pack_with_payloads(entries: &[(u32, u32, u32, &[u8])]) -> Vec<u8> {
        let prefix = 48usize;
        let rec_sz = 64usize;
        let table_end = prefix + rec_sz * entries.len();
        let mut buf = std::vec![0u8; table_end];
        buf[0..8].copy_from_slice(&nv_rs_core::gpu::firmware_pack::MAGIC);
        buf[8..12].copy_from_slice(&nv_rs_core::gpu::firmware_pack::VERSION.to_le_bytes());
        buf[12..16].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (i, &(descriptor, bundle, tag, payload)) in entries.iter().enumerate() {
            let off = buf.len() as u32;
            let len = payload.len() as u32;
            buf.extend_from_slice(payload);
            let base = prefix + i * rec_sz;
            buf[base..base + 4].copy_from_slice(&descriptor.to_le_bytes());
            buf[base + 4..base + 8].copy_from_slice(&bundle.to_le_bytes());
            buf[base + 8..base + 12].copy_from_slice(&tag.to_le_bytes());
            buf[base + 12..base + 16].copy_from_slice(&len.to_le_bytes()); // decoded_size
            buf[base + 16..base + 20].copy_from_slice(&len.to_le_bytes()); // stored_size
            buf[base + 20..base + 24].copy_from_slice(&0u32.to_le_bytes()); // flags (uncompressed)
            buf[base + 24..base + 28].copy_from_slice(&off.to_le_bytes());
        }
        buf
    }

    fn make_test_pack(entries: &[(u32, u32, u32)]) -> Vec<u8> {
        const DUMMY: [u8; 4] = [0u8; 4];
        let with_payloads: Vec<(u32, u32, u32, &[u8])> = entries
            .iter()
            .map(|&(descriptor, bundle, tag)| (descriptor, bundle, tag, &DUMMY[..]))
            .collect();
        make_test_pack_with_payloads(&with_payloads)
    }

    pub(crate) fn make_bl_blob(entry_tag: u32, bl_bytes: u32, payload: &[u8]) -> Vec<u8> {
        let h_off = 0x20usize;
        let d_off = 0x40usize;
        let mut blob = std::vec![0u8; d_off + payload.len()];
        blob[0..4].copy_from_slice(&BL_MAGIC.to_le_bytes());
        blob[12..16].copy_from_slice(&(h_off as u32).to_le_bytes());
        blob[16..20].copy_from_slice(&(d_off as u32).to_le_bytes());
        blob[20..24].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        blob[h_off..h_off + 4].copy_from_slice(&entry_tag.to_le_bytes());
        blob[h_off + 12..h_off + 16].copy_from_slice(&bl_bytes.to_le_bytes());
        blob[d_off..d_off + payload.len()].copy_from_slice(payload);
        blob
    }

    pub(crate) fn make_hs_blob(
        sig_dbg: &[u8; 16],
        sig_prod: &[u8; 16],
        patch_loc: u32,
        data_sz: usize,
    ) -> Vec<u8> {
        let h_off = 0x20usize;
        let sig_dbg_off = 0x50usize;
        let sig_prod_off = 0x60usize;
        let patch_loc_off = 0x70usize;
        let hdr_off = 0x80usize;
        let d_off = 0x100usize;
        let mut blob = std::vec![0u8; d_off + data_sz];
        blob[0..4].copy_from_slice(&NVFW_BIN_MAGIC.to_le_bytes());
        blob[12..16].copy_from_slice(&(h_off as u32).to_le_bytes());
        blob[16..20].copy_from_slice(&(d_off as u32).to_le_bytes());
        blob[20..24].copy_from_slice(&(data_sz as u32).to_le_bytes());
        blob[h_off..h_off + 4].copy_from_slice(&(sig_dbg_off as u32).to_le_bytes());
        blob[h_off + 4..h_off + 8].copy_from_slice(&16u32.to_le_bytes());
        blob[h_off + 8..h_off + 12].copy_from_slice(&(sig_prod_off as u32).to_le_bytes());
        blob[h_off + 12..h_off + 16].copy_from_slice(&16u32.to_le_bytes());
        blob[h_off + 16..h_off + 20].copy_from_slice(&(patch_loc_off as u32).to_le_bytes());
        blob[h_off + 24..h_off + 28].copy_from_slice(&(hdr_off as u32).to_le_bytes());
        blob[h_off + 28..h_off + 32].copy_from_slice(&36u32.to_le_bytes());
        blob[sig_dbg_off..sig_dbg_off + 16].copy_from_slice(sig_dbg);
        blob[sig_prod_off..sig_prod_off + 16].copy_from_slice(sig_prod);
        blob[patch_loc_off..patch_loc_off + 4].copy_from_slice(&patch_loc.to_le_bytes());
        let layout = [0u32, 0x100, 0x200, 0x280, 0, 0x100, 0x100, 0, 0];
        for (i, w) in layout.iter().enumerate() {
            blob[hdr_off + i * 4..hdr_off + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        blob
    }

    pub(crate) fn make_lsf_sig(falcon_id: u32) -> [u8; 192] {
        let mut sig = [0u8; 192];
        sig[0] = 0xa5; // prod signature non-zero
        sig[32] = 0x5a; // debug signature non-zero
        sig[64..68].copy_from_slice(&1u32.to_le_bytes()); // prd_present
        sig[68..72].copy_from_slice(&1u32.to_le_bytes()); // dbg_present
        sig[72..76].copy_from_slice(&falcon_id.to_le_bytes());
        sig
    }

    #[test]
    fn assemble_gr_ls_image_aligns_sections_and_rejects_malformed() {
        let mut bl_payload = std::vec![0x11u8; 256];
        bl_payload[0] = 0xaa;
        let bl = make_bl_blob(0x12, 200, &bl_payload);
        let inst = std::vec![0x22u8; 300];
        let data = std::vec![0x33u8; 12];

        let (layout, buf) = assemble_gr_ls_image(&bl, &inst, &data).unwrap();
        assert_eq!(layout.virtual_entry, 0x1200);
        assert_eq!(layout.bootloader_bytes, 256);
        assert_eq!(layout.code_bytes, 512);
        assert_eq!(layout.data_bytes, 256);
        assert_eq!(layout.total_bytes, 1024);
        assert_eq!(buf.as_slice()[0], 0xaa);
        assert_eq!(buf.as_slice()[256], 0x22);
        assert_eq!(buf.as_slice()[256 + 300], 0);
        assert_eq!(buf.as_slice()[768], 0x33);
        assert_eq!(buf.as_slice()[768 + 12], 0);

        let mut bad_magic = bl.clone();
        bad_magic[0] = 0;
        assert_eq!(
            assemble_gr_ls_image(&bad_magic, &inst, &data).err(),
            Some(-22)
        );
        let zero_bl = make_bl_blob(0x12, 0, &bl_payload);
        assert_eq!(
            assemble_gr_ls_image(&zero_bl, &inst, &data).err(),
            Some(-22)
        );
    }

    #[test]
    fn prepare_hs_bin_selects_signature_and_rejects_oob() {
        let dbg = [0xdu8; 16];
        let prod = [0x5au8; 16];
        let blob = make_hs_blob(&dbg, &prod, 0x40, 0x500);

        let (prod_buf, prod_layout) = prepare_hs_bin(&blob, false).unwrap();
        assert_eq!(&prod_buf.as_slice()[0x40..0x50], &prod);
        assert_eq!(prod_layout.0[2], 0x200);

        let (dbg_buf, _) = prepare_hs_bin(&blob, true).unwrap();
        assert_eq!(&dbg_buf.as_slice()[0x40..0x50], &dbg);

        let oob_patch = make_hs_blob(&dbg, &prod, 0x4f8, 0x500);
        assert_eq!(prepare_hs_bin(&oob_patch, false).err(), Some(-22));
    }

    #[test]
    fn vpr_scrub_predicate_matches_vpr_in_use_or_active_wpr2() {
        assert!(!vpr_scrub_needed(0, 0, 0));
        assert!(!vpr_scrub_needed(0x0f, 0, 0));
        assert!(!vpr_scrub_needed(0x0f, 0x1f_fffe, 0));
        assert!(vpr_scrub_needed(0x10, 0, 0));
        assert!(vpr_scrub_needed(0, 0x100, 0x200));
        assert!(vpr_scrub_needed(0, 0x100, 0x100));
        assert!(!vpr_scrub_needed(0, 0x200, 0x100));
        assert!(vpr_scrub_needed(0x0f, 0, 0x100));
        assert!(vpr_scrub_needed(0x0f, 0, 1));
    }

    #[test]
    fn imem_dmem_and_irqstat_halt_fallback_work_through_relative_io() {
        let mut io = MockIo::new(&[
            (SEC2_BASE + 0x100, 0x0),
            (SEC2_BASE + 0x8, 0x0),
            (SEC2_BASE + 0x100, 0x0), // SCTL.HSMODE hides CPUCTL as 0
            (SEC2_BASE + 0x8, 0x10),  // IRQSTAT.HALT still signals completion
        ]);
        let code = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        load_falcon_imem_io(
            &mut io,
            SEC2_BASE,
            &code,
            0x100,
            0,
            code.len(),
            true,
            0x1_0000,
        )
        .unwrap();
        assert_eq!(
            io.writes,
            std::vec![
                (SEC2_BASE + 0x180, (1 << 28) | 0x100 | 0x0100_0000),
                (SEC2_BASE + 0x188, 0),
                (SEC2_BASE + 0x184, 0x4433_2211),
                (SEC2_BASE + 0x184, 0x8877_6655),
            ]
        );
        io.writes.clear();
        assert_eq!(
            load_falcon_dmem_io(&mut io, SEC2_BASE, &code, 0, code.len(), 4),
            Err(-22)
        );
        assert!(io.writes.is_empty());
        load_falcon_dmem_io(&mut io, SEC2_BASE, &code, 0, code.len(), 0x1_0000).unwrap();
        assert_eq!(
            io.writes,
            std::vec![
                (SEC2_BASE + 0x1c0, 1 << 24),
                (SEC2_BASE + 0x1c4, 0x4433_2211),
                (SEC2_BASE + 0x1c4, 0x8877_6655),
            ]
        );

        let mut polls = 0u32;
        let (iter, cpuctl, irqstat, halted) =
            wait_falcon_halt_io(&mut io, SEC2_BASE, 10, || polls += 1).unwrap();
        assert!(halted);
        assert_eq!(iter, 1);
        assert_eq!(polls, 1);
        assert_eq!(cpuctl, 0);
        assert_eq!(irqstat, 0x10);
    }

    #[test]
    fn compose_three_and_four_client_wpr1_and_patch_acr_descriptor() {
        let mut bl_payload = std::vec![0xaa; 256];
        bl_payload[0] = 0x55;
        let fecs_bl = make_bl_blob(1, 256, &bl_payload);
        let gpccs_bl = make_bl_blob(2, 256, &bl_payload);
        let (fecs_layout, fecs_buf) =
            assemble_gr_ls_image(&fecs_bl, &[0x11; 256], &[0x22; 256]).unwrap();
        let (gpccs_layout, gpccs_buf) =
            assemble_gr_ls_image(&gpccs_bl, &[0x33; 256], &[0x44; 256]).unwrap();
        let fecs_sig_raw = make_lsf_sig(wpr_blob::FALCON_FECS);
        let gpccs_sig_raw = make_lsf_sig(wpr_blob::FALCON_GPCCS);
        let sec2_sig_raw = make_lsf_sig(wpr_blob::FALCON_SEC2);
        let pmu_sig_raw = make_lsf_sig(wpr_blob::FALCON_PMU);
        let sec2_img = [0x77u8; 512];
        let pmu_img = [0x88u8; 512];
        let loader = Loader::from_layout(&Layout {
            bootloader_bytes: 256,
            virtual_entry: 0x100,
            code_bytes: 256,
            data_bytes: 0,
            total_bytes: 512,
        });
        let lazy_policy = Policy {
            bootstrap_owner: BootstrapOwner::Seven,
            falcon_3a2: true,
            owner_513: false,
        };
        let ws_store = Storage::zeroed(mem::size_of::<Workspace>()).unwrap();
        // SAFETY: test owns `ws_store` exclusively.
        let ws = unsafe { ws_store.pointer.cast::<Workspace>().as_mut() };

        let wpr_primary = 0x1_7fc0_0000u64;
        let wpr_shadow = 0x1_7fa0_0000u64;

        // 3-client `[SEC2, FECS, GPCCS]` composition
        let mut fecs_client = Client {
            entry: Entry::from_loader(
                Signature::parse(&fecs_sig_raw).unwrap(),
                Loader::from_layout(&fecs_layout),
                fecs_layout.total_bytes,
                lazy_policy,
            ),
            image: Image::Bytes(fecs_buf.as_slice()),
            dma_context: 0,
            arguments: None,
            required: true,
        };
        let (total3, alloc3, attrs3, _) = compose_with_gpccs(
            &mut fecs_client,
            Signature::parse(&gpccs_sig_raw).unwrap(),
            &gpccs_layout,
            gpccs_buf.as_slice(),
            Signature::parse(&sec2_sig_raw).unwrap(),
            loader,
            ClientImage::Bytes(&sec2_img),
            SEC2_EMEM_BASE,
            None,
            lazy_policy,
            wpr_primary,
            false,
            ws,
        )
        .unwrap();
        assert!(total3 > 0 && alloc3 >= total3 as u32 && (alloc3 & 0x1_ffff) == 0);
        assert_ne!(attrs3[1], 0);

        // 4-client `[PMU, SEC2, FECS, GPCCS]` composition + `gp106_acr::patch_wpr`
        let (total4, alloc4, attrs4, _) = compose_with_gpccs(
            &mut fecs_client,
            Signature::parse(&gpccs_sig_raw).unwrap(),
            &gpccs_layout,
            gpccs_buf.as_slice(),
            Signature::parse(&sec2_sig_raw).unwrap(),
            loader,
            ClientImage::Bytes(&sec2_img),
            0x7f88,
            Some((
                Signature::parse(&pmu_sig_raw).unwrap(),
                loader,
                ClientImage::Bytes(&pmu_img),
                0x7fd0,
            )),
            lazy_policy,
            wpr_primary,
            false,
            ws,
        )
        .unwrap();
        assert!(total4 > total3);

        let hs_blob = make_hs_blob(&[0xdu8; 16], &[0x5au8; 16], 0x40, 0x500);
        let (mut hs_buf, hs_layout) = prepare_hs_bin(&hs_blob, false).unwrap();
        gp106_acr::patch_wpr(
            hs_buf.as_mut_slice(),
            hs_layout,
            WprRegion {
                primary: wpr_primary,
                shadow: wpr_shadow,
                bytes: alloc4,
                attributes: attrs4,
            },
        )
        .unwrap();
        let desc_off = (hs_layout.0[2] as usize) + 0x200;
        assert_eq!(
            idx::u32(hs_buf.as_slice(), desc_off + 0x20),
            (wpr_primary >> 8) as u32
        );
        assert_eq!(
            idx::u32(hs_buf.as_slice(), desc_off + 0x24),
            ((wpr_primary + u64::from(alloc4)) >> 8) as u32
        );
        assert_eq!(
            idx::u32(hs_buf.as_slice(), desc_off + 0x38),
            (wpr_shadow >> 8) as u32
        );
    }

    #[test]
    fn sctl_ls_ready_rejects_errors_and_pri_fault_words() {
        assert!(!is_valid_sctl_ls_ready(Err(-5)));
        assert!(!is_valid_sctl_ls_ready(Ok(u32::MAX)));
        assert!(!is_valid_sctl_ls_ready(Ok(0xbad0_0001)));
        assert!(!is_valid_sctl_ls_ready(Ok(0xbadf_5001)));
        assert!(!is_valid_sctl_ls_ready(Ok(0x0000_0000)));
        assert!(!is_valid_sctl_ls_ready(Ok(0x0000_0002)));
        assert!(is_valid_sctl_ls_ready(Ok(0x0000_0001)));
        // HS bit 1 still asserted (`0x3`) must NOT report LS ready.
        assert!(!is_valid_sctl_ls_ready(Ok(0x0000_0003)));
    }

    #[test]
    fn validate_standalone_unload_rejects_corrupt_file_even_when_pack_unload_present() {
        let hwcfg_4k = 0x10u32 | (0x10u32 << 9);
        // Corrupt standalone `ucode_unload.bin` must fail pre-mutation validation even
        // when packed unload is available, because retirement prefers standalone unload.
        assert_eq!(
            validate_standalone_unload_if_present(Some(&[0u8; 16]), 0, true, false, hwcfg_4k),
            Err(-22)
        );
        // Source-valid standalone unload image (`0x200` IMEM, `0x280` DMEM) passes when
        // it fits PMU `HWCFG`, but fails with `-EINVAL` when PMU DMEM is too small or
        // when DMEM exceeds the 64 KiB Falcon port cap even if packed unload is present.
        let valid_blob = make_hs_blob(&[0xdu8; 16], &[0x5au8; 16], 0x40, 0x500);
        assert_eq!(
            validate_standalone_unload_if_present(Some(&valid_blob), 0, true, false, hwcfg_4k),
            Ok(())
        );
        let hwcfg_tiny_dmem = 0x10u32 | (0x2u32 << 9);
        assert_eq!(
            validate_standalone_unload_if_present(
                Some(&valid_blob),
                0,
                true,
                false,
                hwcfg_tiny_dmem
            ),
            Err(-22)
        );
        // Exceeding the 64 KiB Falcon port window (`0x10100` B DMEM) must be rejected even
        // when `HWCFG` advertises larger raw block counts (`0x1ff` blocks) and WPR1 starts unlocked.
        let mut oversized_dmem = make_hs_blob(&[0xdu8; 16], &[0x5au8; 16], 0x40, 0x1_0400);
        oversized_dmem[0x80 + 12..0x80 + 16].copy_from_slice(&0x1_0100u32.to_le_bytes());
        let hwcfg_max = 0x1ffu32 | (0x1ffu32 << 9);
        assert_eq!(
            validate_standalone_unload_if_present(Some(&oversized_dmem), 0, true, false, hwcfg_max),
            Err(-22)
        );
        // PRI-fault PMU `HWCFG` must fail closed with `-EIO`.
        assert_eq!(
            validate_standalone_unload_if_present(Some(&valid_blob), 0, true, false, 0xbadf_0000),
            Err(-5)
        );
        // Non-`-ENOENT` standalone acquisition error (e.g. `-EIO`) must fail pre-mutation
        // validation even when packed unload is available, matching retirement's policy.
        assert_eq!(
            validate_standalone_unload_if_present(None, -5, true, false, hwcfg_4k),
            Err(-5)
        );
        // Genuine `-ENOENT` absence is allowed only when packed unload is available.
        assert_eq!(
            validate_standalone_unload_if_present(None, -2, true, false, hwcfg_4k),
            Ok(())
        );
        assert_eq!(
            validate_standalone_unload_if_present(None, -2, false, false, hwcfg_4k),
            Err(-2)
        );
    }

    #[test]
    fn wpr_placement_stays_above_legacy_rm_allocator_cursor() {
        // Full 6 GiB GP106M VRAM: top guard easily contains shadow & primary above cursor.
        let vram_6g = 0x1_8000_0000u64;
        let (cursor_6g, _, _) = vram::legacy_vram_window(ChipId::Gp106, vram_6g);
        let (primary, shadow) =
            stage1_wpr_placement(vram_6g, Some(&[]), &[]).expect("6 GiB fits WPR1/shadow");
        assert!(shadow >= cursor_6g && primary > shadow && primary < vram_6g);

        // Fail closed when InfoROM PBL / carve constraints could not be verified (`None`).
        assert_eq!(stage1_wpr_placement(vram_6g, None, &[]), None);

        // Reject any retired 4 KiB page inside either fixed 2 MiB WPR allocation,
        // while permitting retired pages outside both WPR slots.
        assert_eq!(
            stage1_wpr_placement(vram_6g, Some(&[primary + 0x10_0000]), &[]),
            None
        );
        assert_eq!(
            stage1_wpr_placement(vram_6g, Some(&[shadow + 0x1f_f000]), &[]),
            None
        );
        assert!(stage1_wpr_placement(vram_6g, Some(&[shadow - 0x1000]), &[]).is_some());

        // Reject any reserved range overlapping either WPR slot (or overflowing u64).
        let overlap_primary = [ReservedRange {
            base: primary + 0x8_0000,
            bytes: 0x1000,
        }];
        let overlap_shadow = [ReservedRange {
            base: shadow - 0x1000,
            bytes: 0x2000,
        }];
        let disjoint_user = [ReservedRange {
            base: 0,
            bytes: cursor_6g,
        }];
        assert_eq!(
            stage1_wpr_placement(vram_6g, Some(&[]), &overlap_primary),
            None
        );
        assert_eq!(
            stage1_wpr_placement(vram_6g, Some(&[]), &overlap_shadow),
            None
        );
        assert!(stage1_wpr_placement(vram_6g, Some(&[]), &disjoint_user).is_some());

        // Small clamped VRAM (64 MiB): top guard is only 2 MiB, so 4/6 MiB offsets would
        // overlap the RM allocator window and must be rejected.
        assert_eq!(
            stage1_wpr_placement(MIN_STAGE1_VRAM_BYTES, Some(&[]), &[]),
            None
        );
    }

    #[test]
    fn wait_falcon_halt_rejects_pri_fault_words_with_halt_bit_set() {
        for &(cpuctl, irqstat) in &[
            (u32::MAX, 0),
            (0, u32::MAX),
            (0xbadf_0010, 0),
            (0, 0xbad0_0010),
        ] {
            let mut io = MockIo::new(&[(SEC2_BASE + 0x100, cpuctl), (SEC2_BASE + 0x8, irqstat)]);
            assert_eq!(wait_falcon_halt_io(&mut io, SEC2_BASE, 4, || {}), Err(-5));
        }
    }

    #[test]
    fn wait_falcon_halt_rejects_contradictory_startcpu_observations() {
        // Contradictory states with `CPUCTL.STARTCPU` (bit 1) set must never report
        // halted, matching `falcon_cpuctl_halted`: `0x12` (HALTED+STARTCPU) or `0x02`
        // paired with `IRQSTAT.HALT = 0x10`.
        for &(cpuctl, irqstat) in &[(0x12u32, 0x00u32), (0x12, 0x10), (0x02, 0x10)] {
            assert!(!falcon_halt_observed(cpuctl, irqstat));
            let reads = std::vec![
                (SEC2_BASE + 0x100, cpuctl),
                (SEC2_BASE + 0x8, irqstat),
                (SEC2_BASE + 0x100, cpuctl),
                (SEC2_BASE + 0x8, irqstat),
            ];
            let mut io = MockIo::new(&reads);
            let (iters, _, _, halted) = wait_falcon_halt_io(&mut io, SEC2_BASE, 2, || {}).unwrap();
            assert!(!halted);
            assert_eq!(iters, 2);
        }
        // Legitimate halt observations (NS/LS `CPUCTL = 0x10` or HS-masked `CPUCTL = 0`
        // with `IRQSTAT.HALT = 0x10`) still confirm halt.
        for &(cpuctl, irqstat) in &[(0x10u32, 0x00u32), (0x00, 0x10)] {
            assert!(falcon_halt_observed(cpuctl, irqstat));
            let mut io = MockIo::new(&[(SEC2_BASE + 0x100, cpuctl), (SEC2_BASE + 0x8, irqstat)]);
            let (_, _, _, halted) = wait_falcon_halt_io(&mut io, SEC2_BASE, 2, || {}).unwrap();
            assert!(halted);
        }
    }

    #[test]
    fn sec2_halt_timeout_fails_even_when_mailbox_and_wpr_appear_valid() {
        assert_eq!(
            finalize_sec2_hs_acr_outcome(false, NvStatus::OK, NvStatus::OK, None),
            Err(Stage1Error {
                errno: -110,
                sec2_stopped: false,
            })
        );
        assert_eq!(
            finalize_sec2_hs_acr_outcome(true, NvStatus(1), NvStatus::OK, None),
            Err(Stage1Error {
                errno: -5,
                sec2_stopped: true,
            })
        );
        assert_eq!(
            finalize_sec2_hs_acr_outcome(true, NvStatus::OK, NvStatus(1), None),
            Err(Stage1Error {
                errno: -5,
                sec2_stopped: true,
            })
        );
        assert_eq!(
            finalize_sec2_hs_acr_outcome(true, NvStatus(1), NvStatus::OK, Some(-5)),
            Err(Stage1Error {
                errno: -5,
                sec2_stopped: false,
            })
        );
        assert_eq!(
            finalize_sec2_hs_acr_outcome(true, NvStatus::OK, NvStatus::OK, Some(-110)),
            Err(Stage1Error {
                errno: -110,
                sec2_stopped: false,
            })
        );
        assert_eq!(
            finalize_sec2_hs_acr_outcome(true, NvStatus::OK, NvStatus::OK, None),
            Ok(())
        );
    }

    #[test]
    fn check_regions_under_pri_checked_io_rejects_badf_wpr2() {
        // WPR1 valid (`start=0x17fc00000`, `end=0x17fdfffff`, `alloc=0x200000`, `write_mask=0xc`),
        // but WPR2 start returns PRI fault `0xbadf_0000` while end/mask read 0.
        // Unchecked `MockIo` would convert the reversed WPR2 bounds to `0..0` and accept it;
        // `PriCheckedIo` must reject with `Err` instead.
        let expect = WprExpectation {
            primary: 0x1_7fc0_0000,
            allocation_bytes: 0x20_0000,
            write_mask: 0xc,
        };
        let reads = [
            (WPR_INDEX_REG, (0x0017_fc00u32) << 4),
            (WPR_INDEX_REG, (0x0017_fde0u32) << 4),
            (WPR_INDEX_REG, 0xf << 4),
            (WPR_INDEX_REG, 0xc << 4),
            (WPR_INDEX_REG, 0xbadf_0000),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
        ];
        let mut unchecked = MockIo::new(&reads);
        assert_eq!(
            gp106_acr_verify::check_regions(&mut unchecked, expect),
            Ok(NvStatus::OK)
        );
        let mut raw = MockIo::new(&reads);
        let mut checked = PriCheckedIo(&mut raw);
        assert!(gp106_acr_verify::check_regions(&mut checked, expect).is_err());
    }

    #[test]
    fn select_gp106_acr_pack_falls_through_when_legacy_lacks_gp106_records() {
        let legacy_bytes = make_test_pack(&[(0x1000, 0x00ff_0000, 0x23)]);
        let runtime_bytes = make_test_pack(&[
            (0x2001, gp106_acr::BUNDLE, 0x23),
            (0x2002, gp106_acr::BUNDLE, 0x18),
            (0x2003, gp106_acr::BUNDLE, 0x3d),
            (0x2004, gp106_acr::BUNDLE, 0x39),
            (0x2005, gp106_acr::BUNDLE, 0x3b),
            (0x2006, gp106_acr::BUNDLE, 0x3a),
        ]);
        let legacy_pack = Pack::parse(&legacy_bytes).unwrap();
        let runtime_pack = Pack::parse(&runtime_bytes).unwrap();
        assert!(!gp106_acr::records_present(&legacy_pack));
        assert!(gp106_acr::records_present(&runtime_pack));

        let chosen = select_gp106_acr_pack(Some(&legacy_pack), Some(&runtime_pack))
            .expect("must select runtime_pack when legacy_pack lacks GP106 ACR records");
        assert_eq!(chosen.len(), 6);
        assert!(select_gp106_acr_pack(Some(&legacy_pack), None).is_none());
    }

    #[test]
    fn vpr_scrub_failure_propagates_error_without_silent_fallback() {
        // Zero-based active WPR2 `(0, hi > 0)` must require scrubbing and fail post-scrub check,
        // matching `is_wpr_unlocked`, while `(0, 0)` and reversed `(lo > hi)` remain unlocked.
        assert!(vpr_scrub_needed(0, 0, 1));
        assert!(vpr_scrub_needed(0, 0, 0x100));
        assert!(vpr_scrub_needed(0, 0x100, 0x100));
        assert!(!vpr_scrub_needed(0, 0, 0));
        assert!(!vpr_scrub_needed(0, 0x1f_fffe, 0));
        assert!(!vpr_scrub_needed(0, 0x200, 0x100));

        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(false, Ok(0), Ok(0), Ok((0, 0, 0))),
            Err(-110)
        );
        // Unchanged sentinel, non-zero error code, or transport/PRI fault on mb0/mb1 fail closed.
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(ACR_SENTINEL_MB0), Ok(0), Ok((0, 0, 0))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(1), Ok(0), Ok((0, 0, 0))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Err(-5), Ok(0), Ok((0, 0, 0))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Err(-5), Ok((0, 0, 0))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Ok(0), Err(-5)),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Ok(0), Ok((0x10, 0, 0))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Ok(0), Ok((0, 0, 1))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Ok(0), Ok((0, 0x100, 0x200))),
            Err(-5)
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Ok(0), Ok((0, 0, 0))),
            Ok(())
        );
        assert_eq!(
            verify_nvdec_vpr_scrub_outcome(true, Ok(0), Ok(0), Ok((0, 0x1f_fffe, 0))),
            Ok(())
        );

        let mut bad_io = MockIo::new(&[
            (VPR_INDEX_REG, 0xbadf_0000),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
        ]);
        assert_eq!(read_vpr_wpr2_state_io(&mut bad_io), Err(-5));
    }

    struct TestStage1Bufs {
        ws: Storage,
        clients: Storage,
    }

    impl TestStage1Bufs {
        fn new() -> Self {
            Self {
                ws: Storage::zeroed(mem::size_of::<Workspace>()).unwrap(),
                clients: Storage::zeroed(mem::size_of::<MaybeUninit<Stage1Clients<'_>>>()).unwrap(),
            }
        }

        fn parts(&mut self) -> (&mut Workspace, &mut MaybeUninit<Stage1Clients<'_>>) {
            // SAFETY: `self` owns both zeroed `Storage` allocations exclusively for `&mut self`.
            unsafe {
                (
                    self.ws.pointer.cast::<Workspace>().as_mut(),
                    self.clients
                        .pointer
                        .cast::<MaybeUninit<Stage1Clients<'_>>>()
                        .as_mut(),
                )
            }
        }
    }

    fn make_test_acr_pack() -> Vec<u8> {
        make_test_pack(&[
            (0x2001, gp106_acr::BUNDLE, 0x23),
            (0x2002, gp106_acr::BUNDLE, 0x18),
            (0x2003, gp106_acr::BUNDLE, 0x3d),
            (0x2004, gp106_acr::BUNDLE, 0x39),
            (0x2005, gp106_acr::BUNDLE, 0x3b),
            (0x2006, gp106_acr::BUNDLE, 0x3a),
        ])
    }

    fn make_6rec_pack(
        pmu: (&[u8], &[u8], &[u8]),
        sec2: (&[u8], &[u8], &[u8]),
    ) -> Vec<u8> {
        make_test_pack_with_payloads(&[
            (gp106_wpr::PMU_SIGNATURE, 0, 0, pmu.0),
            (gp106_wpr::PMU_LOADER, 0, 0, pmu.1),
            (gp106_wpr::PMU_IMAGE, 0, 0, pmu.2),
            (gp106_wpr::SEC2_SIGNATURE, 0, 0, sec2.0),
            (gp106_wpr::SEC2_LOADER, 0, 0, sec2.1),
            (gp106_wpr::SEC2_IMAGE, 0, 0, sec2.2),
        ])
    }

    struct PreflightCase<'a> {
        runtime: Option<&'a Pack<'a>>,
        acr: Option<&'a Pack<'a>>,
        sec2_fb: Option<(&'a [u8], &'a [u8], &'a [u8])>,
        has_load: bool,
        has_scrub: bool,
        has_unload: bool,
        errs: Stage1FwErrors,
        has_pack_unload: bool,
        rec: crate::gpu::Gp104PmuI2cRecovery,
    }

    impl<'a> PreflightCase<'a> {
        fn base(sec2_fb: Option<(&'a [u8], &'a [u8], &'a [u8])>) -> Self {
            Self {
                runtime: None,
                acr: None,
                sec2_fb,
                has_load: true,
                has_scrub: true,
                has_unload: true,
                errs: Stage1FwErrors::with_unload(0),
                has_pack_unload: false,
                rec: crate::gpu::Gp104PmuI2cRecovery::default(),
            }
        }

        fn run_outcome(
            &self,
            io: &mut MockIo,
            bufs: &mut TestStage1Bufs,
            retired_pages: Option<&[u64]>,
            vram_bytes: u64,
        ) -> Result<Result<Stage1Preflight, Stage1SkipReason>, i32> {
            let (ws, clients_uninit) = bufs.parts();
            stage1_preflight_io(
                io,
                vram_bytes,
                retired_pages,
                &[],
                self.runtime,
                self.acr,
                self.sec2_fb,
                self.has_load,
                self.has_scrub,
                self.has_unload,
                self.errs,
                self.has_pack_unload,
                self.rec,
                ws,
                clients_uninit,
            )
        }

        fn run(
            &self,
            io: &mut MockIo,
            bufs: &mut TestStage1Bufs,
        ) -> Result<Option<Stage1Preflight>, i32> {
            self.run_outcome(io, bufs, Some(&[]), 0x1_8000_0000)
                .map(Result::ok)
        }
    }

    const HWCFG_OK: [(u32, u32); 2] = [
        (PMU_BASE + 0x108, 0x0001_0000),
        (SEC2_BASE + 0x108, 0x0001_0000),
    ];
    const NVDEC_TOGGLE: [(u32, u32); 2] = [
        (PMC_ENABLE, 0x1),
        (PMC_ENABLE, PMC_ENABLE_NVDEC | 0x1),
    ];

    #[test]
    fn stage1_preflight_declines_without_hardware_mutation_when_firmware_missing() {
        let mut bufs = TestStage1Bufs::new();
        let (sec2_desc, sec2_img, sec2_sig) =
            ([0u8; 0x88], [0x77u8; 512], make_lsf_sig(wpr_blob::FALCON_SEC2));
        let sec2_fb = Some((&sec2_desc[..], &sec2_img[..], &sec2_sig[..]));

        let only_selector_writes = |io: &MockIo| {
            io.writes
                .iter()
                .all(|&(r, _)| r == VPR_INDEX_REG || r == WPR_INDEX_REG)
        };
        // Unload `-EIO` fails before any MMIO write; missing ACR load or unload declines
        // with only read-only VPR/WPR selector reads when VPR/WPR2 are inactive.
        let mut unload_eio = PreflightCase::base(sec2_fb);
        unload_eio.has_unload = false;
        unload_eio.errs = Stage1FwErrors::with_unload(-5);
        let mut io_eio = MockIo::new(&[]);
        assert_eq!(unload_eio.run(&mut io_eio, &mut bufs), Err(-5));
        assert!(io_eio.writes.is_empty());

        let mut no_load = PreflightCase::base(sec2_fb);
        no_load.has_load = false;
        let mut no_retire = PreflightCase::base(sec2_fb);
        no_retire.has_unload = false;
        no_retire.errs = Stage1FwErrors::enoent();
        {
            let mut io = MockIo::new(&[]);
            assert_eq!(
                no_load.run_outcome(&mut io, &mut bufs, None, 0x1_8000_0000),
                Ok(Err(Stage1SkipReason::CarveConstraintsUnavailable))
            );
            assert!(only_selector_writes(&io));

            let mut io = MockIo::new(&[]);
            assert_eq!(
                no_load.run_outcome(&mut io, &mut bufs, Some(&[]), 0x0010_0000),
                Ok(Err(Stage1SkipReason::PlacementDeclined))
            );
            assert!(only_selector_writes(&io));

            let mut io = MockIo::new(&[]);
            assert_eq!(
                no_load.run_outcome(&mut io, &mut bufs, Some(&[]), 0x1_8000_0000),
                Ok(Err(Stage1SkipReason::MissingAcrLoader))
            );
            assert!(only_selector_writes(&io));

            let mut io = MockIo::new(&[]);
            assert_eq!(
                no_retire.run_outcome(&mut io, &mut bufs, Some(&[]), 0x1_8000_0000),
                Ok(Err(Stage1SkipReason::MissingAcrUnloader))
            );
            assert!(only_selector_writes(&io));

            let no_clients = PreflightCase::base(None);
            let mut io = MockIo::new(&HWCFG_OK);
            assert_eq!(
                no_clients.run_outcome(&mut io, &mut bufs, Some(&[]), 0x1_8000_0000),
                Ok(Err(Stage1SkipReason::MissingClients))
            );
            assert!(only_selector_writes(&io));

            assert_eq!(
                encode_stage1_skip_note(Stage1SkipReason::CarveConstraintsUnavailable, 6),
                0x0002_0006
            );
        }

        // Missing `ucode_unload.bin` (`-ENOENT`) with 580 pack unload available and unlocked WPR1: permitted.
        let mut io_pack_retire = MockIo::new(&[
            HWCFG_OK[0],
            HWCFG_OK[1],
            (VPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
        ]);
        let mut pack_retire = PreflightCase::base(sec2_fb);
        pack_retire.has_scrub = false;
        pack_retire.has_unload = false;
        pack_retire.errs = Stage1FwErrors::enoent();
        pack_retire.has_pack_unload = true;
        assert!(!pack_retire.run(&mut io_pack_retire, &mut bufs).unwrap().unwrap().need_unload);

        // Valid 580 ACR pack without PMU pack or load declines with only selector writes; corrupt 6-record stub pack -> `-EINVAL`.
        let acr_bytes = make_test_acr_pack();
        let acr_pack = Pack::parse(&acr_bytes).unwrap();
        let mut no_pmu = PreflightCase::base(sec2_fb);
        no_pmu.acr = Some(&acr_pack);
        no_pmu.has_load = false;
        let mut io_no_pmu = MockIo::new(&HWCFG_OK);
        assert_eq!(no_pmu.run(&mut io_no_pmu, &mut bufs), Ok(None));
        assert!(only_selector_writes(&io_no_pmu));

        let stub_bytes = make_test_pack(&[
            (gp106_wpr::PMU_SIGNATURE, 0, 0),
            (gp106_wpr::PMU_LOADER, 0, 0),
            (gp106_wpr::PMU_IMAGE, 0, 0),
            (gp106_wpr::SEC2_SIGNATURE, 0, 0),
            (gp106_wpr::SEC2_LOADER, 0, 0),
            (gp106_wpr::SEC2_IMAGE, 0, 0),
        ]);
        let stub_rt = Pack::parse(&stub_bytes).unwrap();
        let mut stub_case = PreflightCase::base(sec2_fb);
        stub_case.runtime = Some(&stub_rt);
        stub_case.acr = Some(&acr_pack);
        stub_case.has_load = false;
        let mut io_stub = MockIo::new(&HWCFG_OK);
        assert_eq!(stub_case.run(&mut io_stub, &mut bufs), Err(-22));
        assert!(only_selector_writes(&io_stub));

        // Active VPR or WPR2 fails closed with `-ENOENT` before any legacy fallback:
        // both when scrubber is absent (even with no unloader or no ACR loader) and when
        // scrubber is present but missing unloader would otherwise fall back via `Ok(None)`.
        for &(vpr_idx2, wpr2_lo, wpr2_hi) in &[(0x10u32, 0u32, 0u32), (0u32, 0x100 << 4, 0x200 << 4)]
        {
            for (has_scrub, has_unload, has_load) in
                [(false, true, true), (false, false, true), (false, true, false), (true, false, true)]
            {
                let mut io_no_scrub = MockIo::new(&[
                    HWCFG_OK[0],
                    HWCFG_OK[1],
                    (VPR_INDEX_REG, vpr_idx2),
                    (WPR_INDEX_REG, wpr2_lo),
                    (WPR_INDEX_REG, wpr2_hi),
                ]);
                let mut case = PreflightCase::base(sec2_fb);
                case.has_scrub = has_scrub;
                case.has_unload = has_unload;
                case.has_load = has_load;
                case.errs = Stage1FwErrors::enoent();
                assert_eq!(case.run(&mut io_no_scrub, &mut bufs), Err(-2));
                assert!(only_selector_writes(&io_no_scrub));
            }
        }

        // Foreign locked WPR1 without `WPR_OWNED` returns `-EBUSY` (`-16`) with no destructive writes.
        let mut unowned_rec = crate::gpu::Gp104PmuI2cRecovery::default();
        unowned_rec.set_wpr_unresolved(true);
        for rec in [crate::gpu::Gp104PmuI2cRecovery::default(), unowned_rec] {
            let mut io_foreign = MockIo::new(&[
                HWCFG_OK[0],
                HWCFG_OK[1],
                (VPR_INDEX_REG, 0),
                (WPR_INDEX_REG, 0),
                (WPR_INDEX_REG, 0),
                (WPR_INDEX_REG, 0x017f_c000 << 4),
                (WPR_INDEX_REG, 0x017f_de00 << 4),
                (WPR_INDEX_REG, 0xf0),
                (WPR_INDEX_REG, 0xc0),
            ]);
            let mut foreign = PreflightCase::base(sec2_fb);
            foreign.has_pack_unload = true;
            foreign.rec = rec;
            assert_eq!(foreign.run(&mut io_foreign, &mut bufs), Err(-16));
            assert!(io_foreign.writes.iter().all(|&(r, _)| r == VPR_INDEX_REG || r == WPR_INDEX_REG));
        }
    }

    #[test]
    fn wpr1_pri_fault_word_fails_closed_before_unload_mutation() {
        let mut bufs = TestStage1Bufs::new();
        let (sec2_desc, sec2_img, sec2_sig) =
            ([0u8; 0x88], [0x77u8; 512], make_lsf_sig(wpr_blob::FALCON_SEC2));
        let sec2_fb = Some((&sec2_desc[..], &sec2_img[..], &sec2_sig[..]));

        let mut unlocked_io = MockIo::new(&[(WPR_INDEX_REG, 0); 4]);
        assert!(is_wpr_unlocked(read_wpr1_region_checked_io(&mut unlocked_io).unwrap()));
        let mut locked_io = MockIo::new(&[
            (WPR_INDEX_REG, 0x017f_c000 << 4),
            (WPR_INDEX_REG, 0x017f_de00 << 4),
            (WPR_INDEX_REG, 0xf0),
            (WPR_INDEX_REG, 0xc0),
        ]);
        assert!(!is_wpr_unlocked(read_wpr1_region_checked_io(&mut locked_io).unwrap()));

        // PRI-fault words on WPR1 index 2 or 3 fail closed with `Err(-5)` in preflight.
        let case = PreflightCase::base(sec2_fb);
        for &(idx2, idx3) in &[(u32::MAX, 0), (0, u32::MAX), (0xbadf_0000, 0x10)] {
            let mut fault_io = MockIo::new(&[
                HWCFG_OK[0],
                HWCFG_OK[1],
                (VPR_INDEX_REG, 0),
                (WPR_INDEX_REG, 0),
                (WPR_INDEX_REG, 0),
                (WPR_INDEX_REG, idx2),
                (WPR_INDEX_REG, idx3),
            ]);
            assert_eq!(case.run(&mut fault_io, &mut bufs), Err(-5));
        }
    }

    #[test]
    fn prepare_hs_bin_rejects_corrupt_imem_dmem_layout() {
        let (dbg, prod) = ([0xdu8; 16], [0x5au8; 16]);
        let patch = |edits: &[(usize, u32)]| {
            let mut blob = make_hs_blob(&dbg, &prod, 0x40, 0x500);
            for &(idx, val) in edits {
                blob[0x80 + idx * 4..0x80 + (idx + 1) * 4].copy_from_slice(&val.to_le_bytes());
            }
            blob
        };
        // OOB DMEM, unaligned IMEM offset, unaligned DMEM size, empty IMEM, empty DMEM.
        for edits in [
            &[(3, 0x400)][..],
            &[(5, 0x104)][..],
            &[(3, 0x102)][..],
            &[(1, 0), (6, 0)][..],
            &[(3, 0)][..],
        ] {
            assert_eq!(prepare_hs_bin(&patch(edits), false).err(), Some(-22));
        }
        let mut all_zero = make_hs_blob(&dbg, &prod, 0x40, 0x500);
        for b in &mut all_zero[0x80..0x80 + 36] {
            *b = 0;
        }
        assert_eq!(prepare_hs_bin(&all_zero, false).err(), Some(-22));
    }

    #[test]
    fn rmw_reg_checked_rejects_pri_fault_without_writes() {
        for fault in [u32::MAX, 0xbadf_5040] {
            let mut io = MockIo::new(&[(SEC2_BASE + 0x624, fault)]);
            assert_eq!(
                rmw_reg_checked_io(&mut io, SEC2_BASE + 0x624, 0, 0x80),
                Err(-5)
            );
            assert!(io.writes.is_empty());
        }
        let mut io = MockIo::new(&[(SEC2_BASE + 0x624, 0x10), (SEC2_BASE + 0x10c, 0x5)]);
        assert_eq!(
            rmw_reg_checked_io(&mut io, SEC2_BASE + 0x624, 0, 0x80),
            Ok(0x90)
        );
        assert_eq!(
            rmw_reg_checked_io(&mut io, SEC2_BASE + 0x10c, 1, 0),
            Ok(0x4)
        );
        assert_eq!(
            io.writes,
            std::vec![(SEC2_BASE + 0x624, 0x90), (SEC2_BASE + 0x10c, 0x4)]
        );
    }

    #[test]
    fn stage1_pmu_ls_ready_requires_four_client_pmu_boot() {
        assert!(!stage1_pmu_ls_ready(false, Ok(0x1)));
        assert!(!stage1_pmu_ls_ready(false, Ok(0x3)));
        assert!(!stage1_pmu_ls_ready(true, Ok(0x0)));
        assert!(!stage1_pmu_ls_ready(true, Ok(0xbadf_0001)));
        assert!(!stage1_pmu_ls_ready(true, Err(-5)));
        assert!(stage1_pmu_ls_ready(true, Ok(0x1)));
    }

    #[test]
    fn wait_falcon_halt_polling_error_still_runs_hs_exit_cleanup_for_sec2_and_nvdec() {
        // SEC2 polling hits a PRI fault word while SEC2 is in HS mode (`SCTL = 0x2`):
        // cleanup must pulse SEC2 ENGCTL, poll scrub, verify HS exit, and return `Err(-5)`.
        let mut sec2_io = MockIo::new(&[
            (SEC2_BASE + 0x100, 0xbadf_0010),
            (SEC2_BASE + 0x8, 0x0),
            (SEC2_BASE + 0x240, 0x2),
            (SEC2_BASE + 0x3c0, 0x10),
            (SEC2_BASE + 0x3c0, 0x11),
            (SEC2_BASE + 0x3c0, 0x10),
            (SEC2_BASE + 0x10c, 0x0),
            (SEC2_BASE + 0x240, 0x0),
        ]);
        let mut sec2_cleanup_res = None;
        let sec2_err = wait_falcon_halt_with_hs_cleanup_io(
            &mut sec2_io,
            SEC2_BASE,
            4,
            || {},
            |io, sctl| {
                sec2_cleanup_res = Some(reset_falcon_engctl_if_hs_mode_io(
                    io,
                    SEC2_BASE,
                    sctl,
                    || {},
                    || {},
                ));
            },
        );
        assert_eq!(sec2_err, Err(-5));
        assert_eq!(sec2_cleanup_res, Some(Ok(0)));
        assert_eq!(
            sec2_io.writes,
            std::vec![
                (SEC2_BASE + 0x4, 0x10),
                (SEC2_BASE + 0x3c0, 0x11),
                (SEC2_BASE + 0x3c0, 0x10),
            ]
        );

        // NVDEC polling hits a PRI fault word while NVDEC is in HS mode (`SCTL = 0x2`):
        // cleanup must pulse PMC_ENABLE NVDEC reset, verify HS exit, and preserve `Err(-5)`.
        let mut nvdec_io = MockIo::new(&[
            (NVDEC_BASE + 0x100, 0x0),
            (NVDEC_BASE + 0x8, u32::MAX),
            (NVDEC_BASE + 0x240, 0x2),
            (PMC_ENABLE, PMC_ENABLE_NVDEC | 0x1),
            (PMC_ENABLE, 0x1),
            (PMC_ENABLE, PMC_ENABLE_NVDEC | 0x1),
            (NVDEC_BASE + 0x240, 0x0),
        ]);
        let mut nvdec_cleanup_res = None;
        let nvdec_err = wait_falcon_halt_with_hs_cleanup_io(
            &mut nvdec_io,
            NVDEC_BASE,
            4,
            || {},
            |io, sctl| {
                nvdec_cleanup_res = Some(reset_nvdec_if_hs_mode_io(io, sctl, || {}));
            },
        );
        assert_eq!(nvdec_err, Err(-5));
        assert_eq!(nvdec_cleanup_res, Some(Ok(())));
        assert_eq!(
            nvdec_io.writes,
            std::vec![
                (NVDEC_BASE + 0x4, 0x10),
                (PMC_ENABLE, 0x1),
                (PMC_ENABLE, PMC_ENABLE_NVDEC | 0x1),
            ]
        );
    }

    #[test]
    fn pmu_hs_unload_outcome_and_pri_checked_fuse_io_fail_closed() {
        let unlocked = acr_wpr_region::Region {
            start: 0,
            end: 0,
            third: 0,
            fourth: 0,
        };
        let locked = acr_wpr_region::Region {
            start: 0x1_7fc0_0000,
            end: 0x1_7fde_0000,
            third: 0xf,
            fourth: 0xc,
        };
        // Timeout preserves `-110` when HS exit succeeds, and propagates HS-exit failure.
        assert_eq!(
            finalize_pmu_hs_unload_outcome(false, Ok(0), Some(unlocked), Ok(0)),
            Err(-110)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(false, Ok(0), Some(unlocked), Err(-5)),
            Err(-5)
        );
        // Bad mailbox, still-locked WPR1, or stuck HS mode all fail closed.
        assert_eq!(
            finalize_pmu_hs_unload_outcome(true, Ok(1), Some(unlocked), Ok(0)),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(true, Ok(0x1c), Some(unlocked), Ok(0)),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(true, Ok(ACR_SENTINEL_MB0), Some(unlocked), Ok(0)),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(true, Ok(0), Some(locked), Ok(0)),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(true, Ok(0), Some(unlocked), Err(-5)),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(true, Ok(0), Some(unlocked), Ok(0)),
            Ok(())
        );
        // Standalone `gp102`/`gp106` `ucode_unload.bin` writes `0x1d` on clean WPR1
        // unlock, but still requires confirmed halt, unlocked WPR1, and HS exit.
        assert_eq!(
            finalize_pmu_hs_unload_outcome(
                true,
                Ok(ACR_UNLOAD_MB0_NOUVEAU_OK),
                Some(unlocked),
                Ok(0),
            ),
            Ok(())
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(
                true,
                Ok(ACR_UNLOAD_MB0_NOUVEAU_OK),
                Some(locked),
                Ok(0),
            ),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(
                true,
                Ok(ACR_UNLOAD_MB0_NOUVEAU_OK),
                Some(unlocked),
                Err(-5),
            ),
            Err(-5)
        );
        assert_eq!(
            finalize_pmu_hs_unload_outcome(
                false,
                Ok(ACR_UNLOAD_MB0_NOUVEAU_OK),
                Some(unlocked),
                Ok(0),
            ),
            Err(-110)
        );

        // `PriCheckedIo` filters PRI-fault words (which have bit 20 set) on `hs::REG_10AC08`.
        for fault in [u32::MAX, 0xbad0_0000, 0xbadf_5040] {
            let mut io = MockIo::new(&[(hs::REG_10AC08, fault)]);
            let mut checked = PriCheckedIo(&mut io);
            assert!(checked.read32(hs::REG_10AC08).is_err());
        }
        let mut ok_io = MockIo::new(&[(hs::REG_10AC08, 0x0010_0000)]);
        let mut ok_checked = PriCheckedIo(&mut ok_io);
        assert_eq!(ok_checked.read32(hs::REG_10AC08), Ok(0x0010_0000));
    }

    #[test]
    fn pulse_falcon_engctl_rejects_pri_fault_and_unverified_reset_transitions() {
        let reg = SEC2_BASE + 0x3c0;
        let pulse_writes = [(reg, 0x11), (reg, 0x10)];
        for fault in [u32::MAX, 0xbadf_5040] {
            let mut io = MockIo::new(&[(reg, fault)]);
            assert_eq!(
                pulse_falcon_engctl_io(&mut io, SEC2_BASE, || {}),
                Err(EngctlResetError { errno: -5, deassert_unconfirmed: false })
            );
            assert!(io.writes.is_empty());
        }
        // Assert-readback failure still attempts and confirms deassertion (`deassert_unconfirmed: false`).
        for assert_word in [0x10u32, 0xbadf_5040] {
            let mut io = MockIo::new(&[(reg, 0x10), (reg, assert_word), (reg, 0x10)]);
            assert_eq!(
                pulse_falcon_engctl_io(&mut io, SEC2_BASE, || {}),
                Err(EngctlResetError { errno: -5, deassert_unconfirmed: false })
            );
            assert_eq!(io.writes, pulse_writes);
        }
        // Unconfirmed deassertion (both fail, bit 0 stuck high, or PRI fault on deassert) -> `deassert_unconfirmed: true`.
        for (w1, w2) in [(0xbadf_0001, 0xbadf_0002), (0x11, 0x11), (0x11, 0xbadf_0000)] {
            let mut io = MockIo::new(&[(reg, 0x10), (reg, w1), (reg, w2)]);
            assert_eq!(
                pulse_falcon_engctl_io(&mut io, SEC2_BASE, || {}),
                Err(EngctlResetError { errno: -5, deassert_unconfirmed: true })
            );
            assert_eq!(io.writes, pulse_writes);
        }
        let mut ok_io = MockIo::new(&[(reg, 0x10), (reg, 0x11), (reg, 0x10)]);
        assert_eq!(pulse_falcon_engctl_io(&mut ok_io, SEC2_BASE, || {}), Ok(()));
        assert_eq!(ok_io.writes, pulse_writes);
    }

    #[test]
    fn upload_wpr_pair_verifies_full_payload_and_pad_past_64_bytes() {
        struct MockPraminIo {
            base_reg: u32,
            vram_base: u64,
            vram: Vec<u8>,
            drop_write_vram_addr: Option<u64>,
        }
        impl pramin::Registers for MockPraminIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == 0x1700 {
                    return Ok(self.base_reg);
                }
                if (0x70_0000..0x80_0000).contains(&offset) {
                    let vram_addr =
                        (u64::from(self.base_reg & 0x0fff_ffff) << 16) + u64::from(offset - 0x70_0000);
                    let rel = (vram_addr.checked_sub(self.vram_base).ok_or(NvStatus(0xffff))?) as usize;
                    let bytes = self.vram.get(rel..rel + 4).ok_or(NvStatus(0xffff))?;
                    return Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                }
                Ok(0)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == 0x1700 {
                    self.base_reg = value;
                    return Ok(());
                }
                if (0x70_0000..0x80_0000).contains(&offset) {
                    let vram_addr =
                        (u64::from(self.base_reg & 0x0fff_ffff) << 16) + u64::from(offset - 0x70_0000);
                    if self.drop_write_vram_addr == Some(vram_addr) {
                        return Ok(());
                    }
                    let rel = (vram_addr.checked_sub(self.vram_base).ok_or(NvStatus(0xffff))?) as usize;
                    let slot = self.vram.get_mut(rel..rel + 4).ok_or(NvStatus(0xffff))?;
                    slot.copy_from_slice(&value.to_le_bytes());
                }
                Ok(())
            }
        }

        let wpr_shadow = 0x0040_0000u64;
        let wpr_primary = 0x0060_0000u64;
        let mut blob = std::vec![0u8; 512];
        for (i, b) in blob.iter_mut().enumerate() {
            *b = ((i * 7 + 0x13) & 0xff) as u8;
        }
        let expected_w0 = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
        let zero_page = [0u8; 256];
        let mut rb_buf = [0u8; 256];

        // Healthy upload verifies both full payload (512 B) and zero-padded tail (512 B).
        let mut ok_io = MockPraminIo {
            base_reg: 0,
            vram_base: wpr_shadow,
            vram: std::vec![0xaa; 0x0021_0000],
            drop_write_vram_addr: None,
        };
        let mut win = pramin::Window::new();
        assert_eq!(
            upload_wpr_pair_io(
                &mut ok_io,
                &mut win,
                &zero_page,
                &mut rb_buf,
                wpr_primary,
                wpr_shadow,
                &blob,
                1024,
            ),
            Ok((expected_w0, expected_w0))
        );

        // Fault injection: silently dropped PRAMIN write past byte 63 in primary payload,
        // in shadow payload, and in zero-padded tail must each fail with `Err(-5)`.
        for bad_addr in [wpr_primary + 128, wpr_shadow + 256, wpr_primary + 700] {
            let mut bad_io = MockPraminIo {
                base_reg: 0,
                vram_base: wpr_shadow,
                vram: std::vec![0xaa; 0x0021_0000],
                drop_write_vram_addr: Some(bad_addr),
            };
            let mut bad_win = pramin::Window::new();
            assert_eq!(
                upload_wpr_pair_io(
                    &mut bad_io,
                    &mut bad_win,
                    &zero_page,
                    &mut rb_buf,
                    wpr_primary,
                    wpr_shadow,
                    &blob,
                    1024,
                ),
                Err(-5),
                "dropped write at 0x{bad_addr:x} must fail readback"
            );
        }
    }

    #[test]
    fn verify_falcon_exited_hs_rejects_errors_pri_faults_and_stuck_hs() {
        assert_eq!(verify_falcon_exited_hs(Err(-5)), Err(-5));
        assert_eq!(verify_falcon_exited_hs(Ok(u32::MAX)), Err(-5));
        assert_eq!(verify_falcon_exited_hs(Ok(0xbadf_0000)), Err(-5));
        assert_eq!(verify_falcon_exited_hs(Ok(0x2)), Err(-5));
        assert_eq!(verify_falcon_exited_hs(Ok(0x3)), Err(-5));
        assert_eq!(verify_falcon_exited_hs(Ok(0x0)), Ok(0x0));
        assert_eq!(verify_falcon_exited_hs(Ok(0x1)), Ok(0x1));
    }

    #[test]
    fn reset_nvdec_if_hs_mode_propagates_errors_restores_enable_and_verifies_sctl() {
        let en = PMC_ENABLE_NVDEC | 0x1;
        // SCTL error/PRI fault, already NS, and PMC_ENABLE PRI fault all avoid writes.
        let mut io = MockIo::new(&[]);
        assert_eq!(reset_nvdec_if_hs_mode_io(&mut io, Err(-5), || {}), Err(-5));
        assert_eq!(reset_nvdec_if_hs_mode_io(&mut io, Ok(0xbadf_0000), || {}), Err(-5));
        assert_eq!(reset_nvdec_if_hs_mode_io(&mut io, Ok(0x1), || {}), Ok(()));
        assert!(io.writes.is_empty());
        let mut bad_pmc = MockIo::new(&[(PMC_ENABLE, 0xbadf_0001)]);
        assert_eq!(reset_nvdec_if_hs_mode_io(&mut bad_pmc, Ok(0x2), || {}), Err(-5));
        assert!(bad_pmc.writes.is_empty());

        // Stuck post-reset HS vs clean HS exit.
        for (sctl_after, expect) in [(0x2, Err(-5)), (0x0, Ok(()))] {
            let mut m = MockIo::new(&[(PMC_ENABLE, en), (PMC_ENABLE, 0x1), (PMC_ENABLE, en), (NVDEC_BASE + 0x240, sctl_after)]);
            assert_eq!(reset_nvdec_if_hs_mode_io(&mut m, Ok(0x2), || {}), expect);
            assert_eq!(m.writes, NVDEC_TOGGLE);
        }

        // Dropped disable flush (`enable_unconfirmed: false`) vs dropped re-enable flush (latches unresolved).
        let mut dropped_dis = MockIo::new(&[(PMC_ENABLE, en); 3]);
        assert_eq!(
            pulse_nvdec_pmc_reset_io(&mut dropped_dis, || {}),
            Err(NvdecResetError { errno: -5, enable_unconfirmed: false })
        );
        assert_eq!(dropped_dis.writes, NVDEC_TOGGLE);

        for (w1, w2, unresolved) in [
            (0x1, 0x1, true),
            (0xbadf_0000, en, false),
            (0x1, 0xbadf_0000, true),
            (u32::MAX, en, false),
            (0x1, u32::MAX, true),
        ] {
            let mut m = MockIo::new(&[(PMC_ENABLE, en), (PMC_ENABLE, w1), (PMC_ENABLE, w2)]);
            let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
            assert_eq!(run_pre_scrub_nvdec_reset_io(&mut m, &mut rec, || {}), Err(-5));
            assert_eq!(rec.stage1_nvdec_unresolved(), unresolved);
            assert_eq!(m.writes, NVDEC_TOGGLE);
        }

        // Failed re-enable `write32` latches unresolved; failed post-disable flush read still re-enables.
        struct ScriptedPmcIo { fail_write2: bool, fail_read2: bool, reads: usize, writes: Vec<(u32, u32)> }
        impl RegisterIo for ScriptedPmcIo {
            fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
                if reg != PMC_ENABLE { return Ok(0); }
                self.reads += 1;
                if self.fail_read2 && self.reads == 2 { return Err(NvStatus(0x40)); }
                Ok(if self.fail_write2 && !self.writes.is_empty() { 0x1 } else { PMC_ENABLE_NVDEC | 0x1 })
            }
            fn write32(&mut self, reg: u32, val: u32) -> Result<(), NvStatus> {
                self.writes.push((reg, val));
                if self.fail_write2 && self.writes.len() == 2 { Err(NvStatus(0x40)) } else { Ok(()) }
            }
        }
        let mut rw_fail = ScriptedPmcIo { fail_write2: true, fail_read2: false, reads: 0, writes: Vec::new() };
        let mut rec_rw = crate::gpu::Gp104PmuI2cRecovery::default();
        assert_eq!(run_pre_scrub_nvdec_reset_io(&mut rw_fail, &mut rec_rw, || {}), Err(-5));
        assert!(rec_rw.stage1_nvdec_unresolved());

        let mut ff = ScriptedPmcIo { fail_write2: false, fail_read2: true, reads: 0, writes: Vec::new() };
        assert_eq!(reset_nvdec_if_hs_mode_io(&mut ff, Ok(0x2), || {}), Err(-5));
        assert_eq!(ff.writes, NVDEC_TOGGLE);
    }

    #[test]
    fn stage1_preflight_selects_four_client_packed_pmu_and_sec2() {
        let (pmu_sig, sec2_sig) = (make_lsf_sig(wpr_blob::FALCON_PMU), make_lsf_sig(wpr_blob::FALCON_SEC2));
        let (desc, pmu_img, sec2_img) = ([0u8; 0x88], [0x33u8; 512], [0x44u8; 512]);
        let pack_buf = make_6rec_pack((&pmu_sig, &desc, &pmu_img), (&sec2_sig, &desc, &sec2_img));
        let runtime_pack = Pack::parse(&pack_buf).unwrap();
        let acr_bytes = make_test_acr_pack();
        let acr_pack = Pack::parse(&acr_bytes).unwrap();
        let mut bufs = TestStage1Bufs::new();

        // Owned pre-locked WPR1 requires unload (`need_unload == true`) so stale owned WPR1 is never reused.
        let mut owned_rec = crate::gpu::Gp104PmuI2cRecovery::default();
        owned_rec.set_wpr_obligation(true);
        let mut io = MockIo::new(&[
            HWCFG_OK[0],
            HWCFG_OK[1],
            (VPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0x017f_c000 << 4),
            (WPR_INDEX_REG, 0x017f_de00 << 4),
            (WPR_INDEX_REG, 0xf0),
            (WPR_INDEX_REG, 0xc0),
        ]);
        let mut case = PreflightCase::base(None);
        case.runtime = Some(&runtime_pack);
        case.acr = Some(&acr_pack);
        case.has_load = false;
        case.has_scrub = false;
        case.rec = owned_rec;
        let pf = case.run(&mut io, &mut bufs).unwrap().unwrap();
        assert!(pf.has_pmu && pf.need_unload && !pf.need_scrub);
        let (_, clients_uninit) = bufs.parts();
        // SAFETY: `stage1_preflight_io` returned `Ok(Some(_))`, initializing `clients_uninit`.
        let clients = unsafe { clients_uninit.assume_init_ref() };
        assert!(clients.pmu_sig.is_some());
        assert_eq!(clients.sec2_sig.falcon_id(), wpr_blob::FALCON_SEC2);
    }

    #[test]
    fn hs_loader_nonzero_offsets_program_matching_tags_and_bootvec() {
        let mut img = std::vec![0u8; 0x600];
        img[0x100..0x104].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        img[0x400..0x404].copy_from_slice(&0x5566_7788u32.to_le_bytes());
        img[0x200..0x204].copy_from_slice(&0x99aa_bbccu32.to_le_bytes());
        let writes_to = |io: &MockIo, reg: u32| -> Vec<u32> {
            io.writes.iter().filter(|&&(r, _)| r == reg).map(|&(_, v)| v).collect()
        };
        let hwcfg_4k = 0x10u32 | (0x10u32 << 9);

        // Nonzero NS offset + non-contiguous SEC code, and SEC-only image.
        let layout = hs::Layout([0x100, 0x100, 0x200, 0x100, 0, 0x400, 0x100, 0, 0]);
        let sec_only = hs::Layout([0, 0, 0x100, 0x100, 0, 0x200, 0x100, 0, 0]);
        for (base, lay, bvec, exp_c, exp_t) in [
            (SEC2_BASE, layout, 0x100, &[0x0100_0000u32, 0x1100_0100][..], &[1u32, 4][..]),
            (PMU_BASE, sec_only, 0x200, &[0x1100_0000u32][..], &[2u32][..]),
        ] {
            assert_eq!(hs_bootvec(lay), bvec);
            let mut io = MockIo::new(&[(base + 0x108, hwcfg_4k)]);
            assert_eq!(load_hs_falcon_segments_io(&mut io, base, &img, lay), Ok(()));
            assert_eq!(writes_to(&io, base + 0x180), exp_c);
            assert_eq!(writes_to(&io, base + 0x188), exp_t);
        }

        // Overlapping IMEM tags, oversized IMEM, oversized DMEM, and PRI-fault HWCFG reject with zero writes.
        let overlap = hs::Layout([0x100, 0x200, 0x300, 0x100, 0, 0x200, 0x100, 0, 0]);
        let big_dmem = hs::Layout([0x100, 0x100, 0x200, 0x200, 0, 0x400, 0x100, 0, 0]);
        for (base, hwcfg, lay, err) in [
            (SEC2_BASE, hwcfg_4k, overlap, -22),
            (SEC2_BASE, 0x1u32 | (0x10u32 << 9), layout, -22),
            (PMU_BASE, 0x10u32 | (0x1u32 << 9), big_dmem, -22),
            (NVDEC_BASE, 0xbadf_0000, layout, -5),
        ] {
            let mut io = MockIo::new(&[(base + 0x108, hwcfg)]);
            assert_eq!(load_hs_falcon_segments_io(&mut io, base, &img, lay), Err(err));
            assert!(io.writes.is_empty());
        }
    }

    #[test]
    fn gp106_fw_request_propagates_non_enoent_gr_scrubber_and_fallback_errors() {
        unsafe extern "C" {
            fn fixture_firmware_set(data: *const u8, size: usize);
            fn fixture_firmware_clear_paths();
            fn fixture_firmware_register(path: *const u8, data: *const u8, size: usize);
            fn fixture_firmware_register_err(path: *const u8, err: i32);
            safe fn fixture_firmware_held() -> u32;
        }
        let dummy = [0x5au8; 64];
        let held_before = fixture_firmware_held();
        // SAFETY: host unit test uses the single-threaded C firmware fixture.
        unsafe {
            fixture_firmware_clear_paths();
            fixture_firmware_set(core::ptr::null(), 0);
            for path in &FW_PATHS[..FW_REQUIRED_COUNT] {
                fixture_firmware_register(path.as_ptr(), dummy.as_ptr(), dummy.len());
            }
            fixture_firmware_register(FW_PATHS[FW_ACR_UNLOAD].as_ptr(), dummy.as_ptr(), dummy.len());
            fixture_firmware_register_err(FW_PATHS[FW_FECS_INST].as_ptr(), -12);
        }
        // SAFETY: host test fixture ignores `pci` and returns registered error codes.
        let fw_gr_oom = unsafe { Gp106Stage1Firmware::request(core::ptr::null_mut()) }.unwrap();
        assert!(!fw_gr_oom.has_boot_gr_fw());
        assert_eq!(fw_gr_oom.boot_gr_error(), Some(-12));
        drop(fw_gr_oom);
        assert_eq!(fixture_firmware_held(), held_before);

        // SAFETY: host test fixture updates path overrides before requesting.
        unsafe {
            fixture_firmware_register(FW_PATHS[FW_FECS_INST].as_ptr(), dummy.as_ptr(), dummy.len());
            fixture_firmware_register_err(FW_PATHS[FW_NVDEC_SCRUBBER].as_ptr(), -5);
            fixture_firmware_register_err(FW_PATHS[FW_ACR_LOAD].as_ptr(), -12);
            fixture_firmware_register_err(FW_PATHS[FW_SEC2_DESC].as_ptr(), -5);
        }
        // SAFETY: host test fixture ignores `pci`.
        let fw_opt_errs = unsafe { Gp106Stage1Firmware::request(core::ptr::null_mut()) }.unwrap();
        assert!(fw_opt_errs.has_boot_gr_fw() && fw_opt_errs.boot_gr_error().is_none());
        let errs = Stage1FwErrors::from_fw(&fw_opt_errs);
        assert_eq!((errs.scrubber, errs.ucode_load, errs.sec2_fallback), (-5, -12, Some(-5)));

        let mut bufs = TestStage1Bufs::new();
        let (sec2_desc, sec2_img, sec2_sig) =
            ([0u8; 0x88], [0x77u8; 512], make_lsf_sig(wpr_blob::FALCON_SEC2));
        let sec2_fb = Some((&sec2_desc[..], &sec2_img[..], &sec2_sig[..]));

        let mut load_c = PreflightCase::base(sec2_fb);
        load_c.has_load = false;
        load_c.has_scrub = false;
        load_c.errs = errs;
        let mut sec2_c = PreflightCase::base(None);
        sec2_c.has_scrub = false;
        sec2_c.errs = errs;
        let mut scrub_c = PreflightCase::base(sec2_fb);
        scrub_c.has_scrub = false;
        scrub_c.errs = errs;
        let mut io_load = MockIo::new(&[]);
        let mut io_sec2 = MockIo::new(&HWCFG_OK);
        let mut io_scrub = MockIo::new(&[
            HWCFG_OK[0],
            HWCFG_OK[1],
            (VPR_INDEX_REG, 0x10),
            (WPR_INDEX_REG, 0),
            (WPR_INDEX_REG, 0),
        ]);
        assert_eq!(load_c.run(&mut io_load, &mut bufs), Err(-12));
        assert_eq!(sec2_c.run(&mut io_sec2, &mut bufs), Err(-5));
        assert_eq!(scrub_c.run(&mut io_scrub, &mut bufs), Err(-5));

        drop(fw_opt_errs);
        // SAFETY: clean up fixture state for subsequent tests.
        unsafe { fixture_firmware_clear_paths() };
        assert_eq!(fixture_firmware_held(), held_before);
    }

    #[test]
    fn reconcile_stage1_nvdec_requires_confirmed_pmc_enable_across_opens() {
        let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
        let gated = 0x5c6c_f1e1 & !PMC_ENABLE_NVDEC;
        let enabled = gated | PMC_ENABLE_NVDEC;
        let mut open1_io = MockIo::new(&[(PMC_ENABLE, enabled), (PMC_ENABLE, gated), (PMC_ENABLE, gated)]);
        assert_eq!(run_pre_scrub_nvdec_reset_io(&mut open1_io, &mut rec, || {}), Err(-5));
        assert!(rec.stage1_nvdec_unresolved());

        // Open 2: NVDEC still gated off -> reconcile must retry PMC_ENABLE_NVDEC and keep unresolved.
        let mut open2_io = MockIo::new(&[(PMC_ENABLE, gated); 4]);
        assert_eq!(reconcile_stage1_nvdec_io(&mut open2_io, || {}), Err(-16));
        assert!(open2_io.writes.iter().any(|&(r, v)| r == PMC_ENABLE && (v & PMC_ENABLE_NVDEC) != 0));
        assert!(rec.stage1_nvdec_unresolved());

        // Open 3: pulse re-enables bit 15, settle confirms bit 15 + halted NS falcon -> clears obligation.
        let mut open3_io = MockIo::new(&[
            (PMC_ENABLE, gated),
            (PMC_ENABLE, gated),
            (PMC_ENABLE, gated),
            (PMC_ENABLE, enabled),
            (PMC_ENABLE, enabled),
            (NVDEC_BASE + 0x100, 0x10),
            (NVDEC_BASE + 0x240, 0x0),
        ]);
        assert_eq!(reconcile_stage1_nvdec_io(&mut open3_io, || {}), Ok(()));
        rec.set_stage1_nvdec_unresolved(false);
        assert!(!rec.stage1_nvdec_unresolved());
    }

    #[test]
    fn optional_pack_and_packed_unloader_propagate_non_enoent_errors() {
        assert!(resolve_optional_pack(None).unwrap().is_none());
        let enoent: Result<LoadedPack, crate::firmware_pack::Error> = Err(crate::firmware_pack::Error::Request(-2));
        assert!(resolve_optional_pack(Some(&enoent)).unwrap().is_none());
        for (err, expect) in [
            (crate::firmware_pack::Error::Request(-5), -5),
            (crate::firmware_pack::Error::Request(-12), -12),
            (crate::firmware_pack::Error::Format(nv_rs_core::gpu::firmware_pack::Error::Magic), -22),
        ] {
            let res: Result<LoadedPack, crate::firmware_pack::Error> = Err(err);
            assert_eq!(resolve_optional_pack(Some(&res)).err(), Some(expect));
        }

        let no_unload_bytes = make_test_pack(&[(0x2001, gp106_acr::BUNDLE, 0x23)]);
        let no_unload_pack = Pack::parse(&no_unload_bytes).unwrap();
        assert_eq!(crate::gp104_pmu_i2c::can_unload_with_pack(&no_unload_pack), Ok(false));
        let corrupt_bytes = make_test_pack(&[
            (nv_rs_core::gpu::acr_unload::LOADER_CODE, 0, 0),
            (0x3001, 0x0114_13c0, 0x23),
            (0x3002, 0x0114_13c0, 0x18),
        ]);
        let corrupt_pack = Pack::parse(&corrupt_bytes).unwrap();
        assert_eq!(crate::gp104_pmu_i2c::can_unload_with_pack(&corrupt_pack), Err(-22));
        assert_eq!(resolve_pack_unload_eligibility(true, Some(&corrupt_pack)), Ok(false));
        assert_eq!(resolve_pack_unload_eligibility(false, Some(&corrupt_pack)), Err(-22));
    }

    #[test]
    fn pmu_reset_before_sec2_acr_tracks_has_pmu_for_both_loader_routes() {
        // Both 4-client loader routes (`use_580_acr == true` and standalone `ucode_load.bin`
        // with packed PMU assets, `has_pmu == true && !use_580_acr`) must reset inherited PMU
        // Devinit state and clear `PMU_BASE + 0x10c` before SEC2 HS ACR loads PMU LS.
        let mut rec = crate::gpu::Gp104PmuI2cRecovery::default();
        let mut io_3client = MockIo::new(&[]);
        assert_eq!(
            reset_pmu_before_sec2_acr_io(&mut io_3client, false, &mut rec, || {}, || {}),
            Ok(())
        );
        assert!(io_3client.writes.is_empty());

        let mut io_4client = MockIo::new(&[
            (PMU_BASE + 0x3c0, 0x10),
            (PMU_BASE + 0x3c0, 0x11),
            (PMU_BASE + 0x3c0, 0x10),
            (PMU_BASE + 0x10c, 0x0),
        ]);
        assert_eq!(
            reset_pmu_before_sec2_acr_io(&mut io_4client, true, &mut rec, || {}, || {}),
            Ok(())
        );
        assert!(!rec.pmu_unresolved());
        assert_eq!(
            io_4client.writes,
            [
                (PMU_BASE + 0x3c0, 0x11),
                (PMU_BASE + 0x3c0, 0x10),
                (PMU_BASE + 0x10c, 0),
            ]
        );

        // Unconfirmed PMU ENGCTL deassertion latches `pmu_unresolved = true` and fails closed.
        let mut io_stuck = MockIo::new(&[
            (PMU_BASE + 0x3c0, 0x10),
            (PMU_BASE + 0x3c0, 0x11),
            (PMU_BASE + 0x3c0, 0x11),
        ]);
        assert_eq!(
            reset_pmu_before_sec2_acr_io(&mut io_stuck, true, &mut rec, || {}, || {}),
            Err(Stage1Error::stopped(-5))
        );
        assert!(rec.pmu_unresolved());
    }

    #[test]
    fn malformed_stage1_client_records_propagate_einval_without_downgrade() {
        let mut bufs = TestStage1Bufs::new();
        let (pmu_sig, sec2_sig) = (make_lsf_sig(wpr_blob::FALCON_PMU), make_lsf_sig(wpr_blob::FALCON_SEC2));
        let (desc, img) = ([0u8; 0x88], [0x55u8; 512]);
        let fb = Some((&desc[..], &img[..], &sec2_sig[..]));
        let hw = 0x0001_0000u32;

        // 1. Runtime pack with zero GP106 client records falls back cleanly to 3-client SEC2.
        let unrelated_bytes = make_test_pack(&[(0x2001, gp106_acr::BUNDLE, 0x23)]);
        let unrelated = Pack::parse(&unrelated_bytes).unwrap();
        let (ws, cu) = bufs.parts();
        assert_eq!(resolve_stage1_clients_into(Some(&unrelated), hw, hw, fb, ws, cu), Ok(Some(false)));

        // 2-4b. Partial set, wrong PMU falcon ID, truncated SEC2 loader, empty PMU/SEC2 images -> `-EINVAL`.
        let partial = make_test_pack_with_payloads(&[
            (gp106_wpr::PMU_SIGNATURE, 0, 0, &pmu_sig),
            (gp106_wpr::SEC2_SIGNATURE, 0, 0, &sec2_sig),
        ]);
        let bad_packs = [
            partial,
            make_6rec_pack((&sec2_sig, &desc, &img), (&sec2_sig, &desc, &img)),
            make_6rec_pack((&pmu_sig, &desc, &img), (&sec2_sig, &[0u8; 8], &img)),
            make_6rec_pack((&pmu_sig, &desc, &[]), (&sec2_sig, &desc, &img)),
            make_6rec_pack((&pmu_sig, &desc, &img), (&sec2_sig, &desc, &[])),
        ];
        for raw in &bad_packs {
            let p = Pack::parse(raw).unwrap();
            let (ws, cu) = bufs.parts();
            assert_eq!(resolve_stage1_clients_into(Some(&p), hw, hw, fb, ws, cu), Err(-22));
        }

        // 5. Valid 6-record pack with zero PMU or SEC2 DMEM HWCFG propagates `-EIO`.
        let valid_6 = make_6rec_pack((&pmu_sig, &desc, &img), (&sec2_sig, &desc, &img));
        let valid_p = Pack::parse(&valid_6).unwrap();
        for (pmu_hw, sec2_hw) in [(0, hw), (hw, 0)] {
            let (ws, cu) = bufs.parts();
            assert_eq!(resolve_stage1_clients_into(Some(&valid_p), pmu_hw, sec2_hw, fb, ws, cu), Err(-5));
        }

        // 6. Malformed standalone SEC2 fallback files propagate `-EINVAL`.
        for bad_fb in [
            (&desc[..], &img[..], &[0u8; 16][..]),
            (&desc[..], &img[..], &pmu_sig[..]),
            (&[0u8; 8][..], &img[..], &sec2_sig[..]),
            (&desc[..], &[][..], &sec2_sig[..]),
        ] {
            let (ws, cu) = bufs.parts();
            assert_eq!(resolve_stage1_clients_into(None, hw, hw, Some(bad_fb), ws, cu), Err(-22));
        }
    }
}
