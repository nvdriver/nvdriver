//! Opt-in GM200 WPR for the legacy PMU ACR (`maxwell_wpr` module parameter, default 0).
//!
//! Composes the FECS/GPCCS light-secure image from the 580 records in `gm20x.fw`
//! (`wpr_blob::compose_gm200_into`), writes it through PRAMIN to a shadow and a primary
//! region near the top of VRAM, and returns the region for the ACR descriptor patch
//! (`gp106_acr::patch_wpr`, the 580 `_nv016753rm` layout GM20x shares with GP106/GV100).
//!
//! Not REA-derived as a whole: the 580 driver allocates these regions from its heap and also
//! places its PMU LS RTOS in the WPR. Here nothing is lazy and the ACR bootstraps FECS and
//! GPCCS directly (nouveau `gm200_acr_wpr_build` policy). Both copies hold the same bytes so
//! the result does not depend on whether this ACR build copies shadow to primary.
//!
//! Stage marks (dev_alert `MAXWELL-STAGE`): 0x37 composed bytes, 0x38 primary >> 16,
//! 0x39 readback mismatch / error, 0x3a/0x3b WPR header status of client 0/1 after the ACR.
use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    firmware_pack::Pack,
    firmware_unpack::Workspace,
    gp106_acr::WprRegion,
    legacy_hal::chip::ChipId,
    wpr_blob::{self, Composed},
};
use nv_rs_core::mmu::pramin;

use crate::{devinit_bringup::HeapBuf, gpu::LockedGpuRegisters};

unsafe extern "C" {
    fn nv_rs_stage_mark(pci: *mut c_void, stage: u32, detail: u32);
}

/// One region: 256 KiB covers the 40 KiB image and meets the 128 KiB alignment of the
/// descriptor fields and nouveau's 256 KiB WPR alignment.
pub(crate) const REGION_BYTES: u32 = 0x4_0000;
/// First fit starts here: 256 KiB, the lowest 256 KiB-aligned address the WPR can take
/// (nouveau's framebuffer allocator places it by first fit from the bottom).
const FIRST_FIT: u64 = 0x4_0000;
/// The 580 region attributes (`gp106_acr` tests: 12 when ACR field 0x387 is clear).
const ATTRIBUTES: u32 = 12;

const ST_COMPOSED: u32 = 0x37;
const ST_PRIMARY: u32 = 0x38;
const ST_ERROR: u32 = 0x39;
const ST_STATUS0: u32 = 0x3a;
const ST_STATUS2: u32 = 0x5b;
/// Offset of the WPR descriptor the ACR was programmed with (byte offset in the image).
const ST_DESCRIPTOR: u32 = 0x3c;
/// 1 when the hardware WPR1 bounds match the allocated region after the ACR.
const ST_WPR1_BOUNDS: u32 = 0x3d;

struct Io<'a> {
    guard: &'a mut LockedGpuRegisters,
}

impl pramin::Registers for Io<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
}

fn mark(pci: *mut c_void, stage: u32, detail: u32) {
    unsafe { nv_rs_stage_mark(pci, stage, detail) };
}

/// Per GPU (keyed by its PCI handle): the lowest framebuffer address the WPR region (shadow,
/// primary) and the PMU memory after it (`maxwell_pmu`) use, once a bring-up has placed
/// them. The legacy runtime keeps that GPU's VRAM allocations below it
/// (`rmapi_engine::activate_legacy`); a GPU without a reservation keeps its normal window.
struct Reservation {
    owner: core::sync::atomic::AtomicUsize,
    ceiling: core::sync::atomic::AtomicU64,
}

const SLOTS: usize = 8;
static RESERVATIONS: [Reservation; SLOTS] = [const {
    Reservation {
        owner: core::sync::atomic::AtomicUsize::new(0),
        ceiling: core::sync::atomic::AtomicU64::new(0),
    }
}; SLOTS];

pub(crate) fn reserve_below(pci: *mut c_void, region: &WprRegion) {
    use core::sync::atomic::Ordering;
    let key = pci as usize;
    if key == 0 {
        return;
    }
    let slot = RESERVATIONS
        .iter()
        .find(|r| r.owner.load(Ordering::Acquire) == key)
        .or_else(|| {
            RESERVATIONS.iter().find(|r| {
                r.owner
                    .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            })
        });
    if let Some(slot) = slot {
        slot.ceiling.store(region.shadow, Ordering::Release);
    }
}

pub(crate) fn vram_ceiling(pci: *mut c_void) -> Option<u64> {
    use core::sync::atomic::Ordering;
    let key = pci as usize;
    if key == 0 {
        return None;
    }
    RESERVATIONS
        .iter()
        .find(|r| r.owner.load(Ordering::Acquire) == key)
        .map(|r| r.ceiling.load(Ordering::Acquire))
        .filter(|&ceiling| ceiling != 0)
}

/// Where the regions go for a framebuffer of `vram_bytes`: first fit from the bottom of
/// memory, 256 KiB aligned, the way nouveau's allocator places it.
///
/// The old placement was 128 MiB below the top of VRAM. On this board that band is where the
/// VBIOS and devinit leave memory reserved or undecodable: the compose succeeded, the write
/// reported no error, and the shadow copy read back garbage from byte 0. `None` when the
/// block cannot fit below the internal arena floor.
pub(crate) fn region_for(vram_bytes: u64) -> Option<WprRegion> {
    let (_, floor, _) = nv_rs_core::mmu::vram::legacy_vram_window(vram_bytes);
    let shadow = FIRST_FIT;
    // The PMU's working memory follows the primary (`maxwell_pmu::start`), so the whole
    // block the legacy runtime must keep out of its own arena is shadow + primary + PMU.
    let span = 2 * u64::from(REGION_BYTES) + crate::maxwell_pmu::PMU_MEMORY_BYTES;
    if shadow.checked_add(span)? > floor {
        return None;
    }
    let region = WprRegion {
        primary: shadow + u64::from(REGION_BYTES),
        shadow,
        bytes: REGION_BYTES,
        attributes: [ATTRIBUTES; 2],
    };
    // `gp106_acr::patch_wpr` re-checks alignment, bounds and overlap before any write.
    if region.primary + u64::from(REGION_BYTES) > vram_bytes {
        return None;
    }
    Some(region)
}

/// Composes and writes the WPR image. `debug_mode` is bit 20 of `0x10ac08`. With
/// `rtos_hwcfg` (PMU HWCFG `0x10a108`, `maxwell_wpr=2`) the 580 image with the PMU LS RTOS
/// is composed (`compose_gm200_rtos_into`: FECS/GPCCS lazy, the PMU bootstraps them). The
/// GR netlist record and slot follow the chip (`wpr_blob::netlist_selection`); a chip whose
/// selection is unverified (GM206) refuses here rather than decoding another chip's records.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare(
    guard: &mut LockedGpuRegisters,
    pack: &Pack<'_>,
    chip: ChipId,
    vram_bytes: u64,
    debug_mode: bool,
    rtos_hwcfg: Option<u32>,
    pmu_ls: &mut Option<(u32, u32)>,
) -> Option<WprRegion> {
    let pci = guard.pci_token();
    let Some(region) = region_for(vram_bytes) else {
        mark(pci, ST_ERROR, 1);
        return None;
    };
    let Some(selection) = wpr_blob::netlist_selection(chip) else {
        mark(pci, ST_ERROR, 6);
        return None;
    };
    if rtos_hwcfg.is_some() && !crate::adapter_start::pmu_rtos_chip(chip) {
        // The PMU LS RTOS image requires the stock PMU LS bundle: `_nv006035rm`
        // (0xc89b50) installs the +0x318 bundle getter for the HAL chip mask
        // 0x1c000000 (bits 26/27/28 = 0x1a/0x1b/0x1c — GM200/GM204/GM206), and
        // GP100 has its own path. Chips outside that mask (GM107/GM108) have no
        // PMU LS — refuse rather than build an image stock never builds there.
        // (The earlier GM204 exclusion read the GM108/0x19 NULL stub as GM204's.)
        mark(pci, ST_ERROR, 7);
        return None;
    }
    let Ok(scratch_bytes) = wpr_blob::gm200_scratch_bytes(pack, selection) else {
        mark(pci, ST_ERROR, 2);
        return None;
    };
    let (Some(mut scratch), Some(mut output), Some(mut ws), Some(mut desc)) = (
        HeapBuf::alloc(scratch_bytes),
        HeapBuf::alloc(REGION_BYTES as usize),
        HeapBuf::alloc(core::mem::size_of::<Workspace>() + 16),
        HeapBuf::alloc(core::mem::size_of::<Composed>() + 16),
    ) else {
        mark(pci, ST_ERROR, 3);
        return None;
    };
    // HeapBuf zero-fills. The all-zero Workspace is valid (`firmware_unpack::Workspace`); the
    // all-zero Composed is EMPTY (no clients) and `compose_gm200_into` overwrites it. Neither
    // is moved by value (no `memcpy` in the kernel object).
    let (Some(workspace), Some(composed)) = (
        heap_zeroed::<Workspace>(&mut ws),
        heap_zeroed::<Composed>(&mut desc),
    ) else {
        mark(pci, ST_ERROR, 4);
        return None;
    };
    let result = match rtos_hwcfg {
        Some(hwcfg) => wpr_blob::compose_gm200_rtos_into(
            pack,
            selection,
            region.primary,
            debug_mode,
            hwcfg,
            workspace,
            scratch.as_mut_slice(),
            output.as_mut_slice(),
            composed,
        ),
        None => wpr_blob::compose_gm200_into(
            pack,
            selection,
            region.primary,
            debug_mode,
            workspace,
            scratch.as_mut_slice(),
            output.as_mut_slice(),
            composed,
        ),
    };
    if let Err(e) = result {
        mark(pci, ST_ERROR, 0x100 | error_code(e));
        return None;
    }
    mark(pci, ST_COMPOSED, composed.total_bytes);
    mark(pci, ST_PRIMARY, (region.primary >> 16) as u32);
    // The PMU LS client's placement: where the image and its 84-byte boot
    // descriptor landed in the composed image. `maxwell_pmu::start` reads both
    // back from the WPR primary to replicate the bootstrap the stock ACR app
    // performs internally.
    if rtos_hwcfg.is_some() {
        if let Some(p) = composed.clients.iter().flatten().find(|p| p.falcon_id == 0) {
            if p.boot_descriptor {
                *pmu_ls = Some((p.placement.image_offset, p.placement.bootloader_data_offset));
            }
        }
    }

    // Through BAR1, not PRAMIN: the identity window maps this block 1:1, so the write would
    // show any address error instead of a window select silently putting the bytes elsewhere.
    let image = output.as_slice();
    for base in [region.shadow, region.primary] {
        if !crate::bar1_bringup::write_vram(pci, base, image) {
            mark(pci, ST_ERROR, 5);
            return None;
        }
    }
    // The WPR descriptor those fields belong to is not in this image: `patch_wpr` writes
    // it into the ACR scratch image (`run_legacy_acr_hs_falcon`), so it is checked there
    // (`note_acr_descriptor`) and the hardware's own WPR1 bounds are compared against the
    // region after the ACR (`report_status`). Scanning this image for it can only fail.
    Some(region)
}

/// Checks the WPR descriptor the ACR was actually given: `gp106_acr::patch_wpr` fills the
/// `_nv016753rm` descriptor at `data + 0x200` of the ACR scratch image (region start and end
/// in 256-byte units at +0x20/+0x24, attributes at +0x2c/+0x30, shadow at +0x38). Marks
/// `ST_DESCRIPTOR` with 1 when every word matches the region we allocated, or with
/// `0x8000_0000 | offset` naming the first field that does not.
#[inline(never)]
pub(crate) fn note_acr_descriptor(
    guard: &mut LockedGpuRegisters,
    image: &[u8],
    data_offset: u32,
    region: &WprRegion,
) -> bool {
    let pci = guard.pci_token();
    let at = data_offset as usize + 0x200;
    let primary_end = region.primary + u64::from(region.bytes);
    let want = [
        (0x20usize, (region.primary >> 8) as u32),
        (0x24, (primary_end >> 8) as u32),
        (0x2c, region.attributes[0]),
        (0x30, region.attributes[1]),
        (0x38, (region.shadow >> 8) as u32),
    ];
    let mut bad = 0u32;
    for (offset, value) in want {
        let got = image
            .get(at + offset..at + offset + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        if got != Some(value) && bad == 0 {
            bad = 0x8000_0000 | offset as u32;
        }
    }
    mark(pci, ST_DESCRIPTOR, if bad == 0 { 1 } else { bad });
    bad == 0
}

/// After the ACR: the WPR header status words (+0x14) of the first `clients` (2 or 3) clients
/// in the primary. 1 copy, 2/3 code/data validation failed, 4 validation done, 6 bootstrap
/// ready (`lsf` status values). The third client's mark is 0x5b.
#[inline(never)]
pub(crate) fn report_status(guard: &mut LockedGpuRegisters, region: &WprRegion, clients: usize) {
    let pci = guard.pci_token();
    // The hardware's own WPR1 bounds are what the ACR was programmed with (`0x100cd4`,
    // nouveau `gm200_acr_wpr_check`): compare those with the region we allocated, rather
    // than comparing image bytes.
    let bounds = wpr1_bounds(guard);
    mark(
        pci,
        ST_WPR1_BOUNDS,
        match bounds {
            Some((start, end))
                if start == region.primary
                    && end == region.primary + u64::from(REGION_BYTES) - 1 =>
            {
                1
            }
            Some((start, _)) => 0x8000_0000 | (start >> 16) as u32,
            None => 0xffff_ffff,
        },
    );
    let mut header = [0u8; 72];
    let mut window = pramin::Window::new();
    let mut io = Io { guard };
    if window.read(&mut io, region.primary, &mut header).is_err() {
        let _ = window.recover(&mut io);
        mark(pci, ST_ERROR, 7);
        return;
    }
    for slot in 0..clients.min(3) {
        let o = slot * 24;
        let id = u32::from_le_bytes([header[o], header[o + 1], header[o + 2], header[o + 3]]);
        let status = u32::from_le_bytes([
            header[o + 20],
            header[o + 21],
            header[o + 22],
            header[o + 23],
        ]);
        let stage = if slot < 2 {
            ST_STATUS0 + slot as u32
        } else {
            ST_STATUS2
        };
        mark(pci, stage, (id << 16) | (status & 0xffff));
    }
}

/// An aligned `T` inside a zero-filled heap buffer. Only for types whose all-zero bit pattern
/// is a valid value.
pub(crate) fn heap_zeroed<T>(buf: &mut HeapBuf) -> Option<&mut T> {
    let bytes = buf.as_mut_slice();
    let skew = bytes.as_ptr().align_offset(core::mem::align_of::<T>());
    if skew.checked_add(core::mem::size_of::<T>())? > bytes.len() {
        return None;
    }
    Some(unsafe { &mut *bytes.as_mut_ptr().add(skew).cast::<T>() })
}

/// Byte compare without `memcmp` (kernel-object gate).
fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= core::hint::black_box(*x ^ *y);
    }
    diff == 0
}

/// WPR1 bounds from the indexed register `0x100cd4` (nouveau `gm200_acr_wpr_check`: index 2
/// start, index 3 end). Measured on the M40 after a successful ACR: writing index `i` selects
/// it, and each read returns `data << 4 | index` and advances the index by one. Start and end
/// are in 4 KiB units; the end names the last 128 KiB block (0x598040 / 0x598060 for the
/// 256 KiB primary at 0x5_9804_0000).
pub(crate) fn wpr1_bounds(guard: &mut LockedGpuRegisters) -> Option<(u64, u64)> {
    guard.write(0x10_0cd4, 2).ok()?;
    let start = guard.read(0x10_0cd4).ok()?;
    let end = guard.read(0x10_0cd4).ok()?;
    if start & 0xf != 2 || end & 0xf != 3 {
        return None;
    }
    let start = u64::from(start >> 4) << 12;
    let end = (u64::from(end >> 4) << 12) + 0x1_ffff;
    (start != 0 && end > start).then_some((start, end))
}

/// True when the hardware WPR1 already covers exactly this region's primary copy: an ACR
/// earlier in this boot set it, the region is write-protected until a GPU reset or ACR
/// unload, and the ACR must not run again.
pub(crate) fn already_established(guard: &mut LockedGpuRegisters, region: &WprRegion) -> bool {
    matches!(wpr1_bounds(guard), Some((start, end))
        if start == region.primary && end == region.primary + u64::from(REGION_BYTES) - 1)
}

fn error_code(e: wpr_blob::Error) -> u32 {
    use wpr_blob::Error as E;
    match e {
        E::Entry(_) => 1,
        E::Image(_) => 2,
        E::Images(_) => 3,
        E::Netlist(_) => 4,
        E::Unpack(_) => 5,
        E::Record(_) => 6,
        E::RecordSize(_) => 7,
        E::Clients => 8,
        E::Output => 9,
        E::Scratch => 10,
        E::ImageBytes(_) => 11,
        E::Unsigned(_) => 12,
        E::Unsupported(_) => 13,
    }
}
