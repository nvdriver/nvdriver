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
    firmware_pack::{LoadedPack, OwnedFirmware},
    gp104_pmu_i2c::{Bus, is_wpr_unlocked, pramin_zero_range},
    gpu::LockedGpuRegisters,
    nvdec_bringup::{Notes, Storage},
};
use core::{ffi::c_void, mem, ptr};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        acr_inputs::FLUSH_ADDRESS_REGISTER,
        acr_wpr_region,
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

/// Placed inside the top 48 MiB already reserved by `legacy_vram_window`
/// (below the top 1 MiB VBIOS/firmware reservation).
const WPR_PRIMARY_OFFSET_FROM_TOP: u64 = 0x0040_0000;
const WPR_SHADOW_OFFSET_FROM_TOP: u64 = 0x0060_0000;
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

type SlotArray = [Option<OwnedFirmware>; FW_COUNT];

/// Heap-backed Stage 1 GP106 firmware handles (`Storage` avoids moving `[Option<OwnedFirmware>; 14]`
/// across the kernel stack).
pub(crate) struct Gp106Stage1Firmware {
    storage: Storage,
}

impl Gp106Stage1Firmware {
    /// Request the required GP106 GR firmware files plus optional NVDEC/ACR/SEC2 files
    /// in sleepable process context before taking the BAR0 register lock.
    ///
    /// # Safety
    /// `pci` must be the live adapter token of the calling owner, and the caller must be
    /// in sleepable process context without spinlocks held.
    #[inline(never)]
    pub(crate) unsafe fn request(pci: *mut c_void) -> Option<Self> {
        let storage =
            Storage::zeroed(mem::size_of::<SlotArray>()).filter(|s| s.aligned_for::<SlotArray>())?;
        let ptr = storage.pointer.cast::<SlotArray>().as_ptr();
        // SAFETY: `storage` is exclusively owned, aligned, and sized for `SlotArray`; initialize
        // every slot to `None` before creating `Self` so `Drop` always sees valid `Option`s.
        unsafe {
            for i in 0..FW_COUNT {
                ptr::write(ptr.cast::<Option<OwnedFirmware>>().add(i), None);
            }
        }
        let mut fw = Self { storage };
        for (idx_slot, path) in FW_PATHS.iter().enumerate() {
            // SAFETY: caller upholds `OwnedFirmware::request_cstr` preconditions and `path` is NUL-terminated.
            match unsafe { OwnedFirmware::request_cstr(pci, path) } {
                Ok(owned) => {
                    fw.slots_mut()[idx_slot] = Some(owned);
                }
                Err(_) if idx_slot < FW_REQUIRED_COUNT => {
                    return None;
                }
                Err(_) => {}
            }
        }
        Some(fw)
    }

    fn slots(&self) -> &SlotArray {
        // SAFETY: `storage` was initialized as a valid `SlotArray` in `request` and stays alive until `Drop`.
        unsafe { self.storage.pointer.cast::<SlotArray>().as_ref() }
    }

    fn slots_mut(&mut self) -> &mut SlotArray {
        // SAFETY: `self` has exclusive access to the initialized `SlotArray` inside `storage`.
        unsafe { self.storage.pointer.cast::<SlotArray>().as_mut() }
    }

    fn req_bytes(&self, index: usize) -> Option<&[u8]> {
        self.slots().get(index)?.as_ref().map(OwnedFirmware::bytes)
    }

    fn opt_bytes(&self, index: usize) -> Option<&[u8]> {
        self.slots().get(index)?.as_ref().map(OwnedFirmware::bytes)
    }
}

impl Drop for Gp106Stage1Firmware {
    fn drop(&mut self) {
        let ptr = self.storage.pointer.cast::<SlotArray>().as_ptr();
        // SAFETY: `storage` holds an initialized `SlotArray`; drop it once before `Storage::drop` frees memory.
        unsafe { ptr::drop_in_place(ptr) };
    }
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
        self.guard.write(offset, value).map_err(|_| NvStatus(0xffff))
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
    let wpr2_active = wpr2_lo != 0 && wpr2_lo <= wpr2_hi;
    vpr_in_use || wpr2_active
}

/// Computes `(wpr_primary, wpr_shadow)` below VRAM top only when both lie strictly
/// above `legacy_vram_window`'s RM allocator cursor (`vram_cursor`).
fn stage1_wpr_placement(vram_bytes: u64) -> Option<(u64, u64)> {
    if vram_bytes < MIN_STAGE1_VRAM_BYTES {
        return None;
    }
    let (vram_cursor, _, _) = vram::legacy_vram_window(ChipId::Gp106, vram_bytes);
    let wpr_primary = vram_bytes.checked_sub(WPR_PRIMARY_OFFSET_FROM_TOP)?;
    let wpr_shadow = vram_bytes.checked_sub(WPR_SHADOW_OFFSET_FROM_TOP)?;
    if wpr_shadow < vram_cursor || wpr_primary <= wpr_shadow {
        return None;
    }
    Some((wpr_primary, wpr_shadow))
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
    let mut buf = HeapBuf::alloc(d_sz).ok_or(-12)?;
    let dst = buf.as_mut_slice();
    idx::copy(dst, &blob[d_off..d_off + d_sz]);
    idx::copy(
        &mut dst[patch_loc..patch_loc + sig_sz],
        &blob[sig_off..sig_off + sig_sz],
    );
    Ok((buf, hs::Layout(layout)))
}

#[inline(never)]
fn load_falcon_imem_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    img: &[u8],
    dst_off: usize,
    src_off: usize,
    len: usize,
    sec: bool,
) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    if (dst_off & 0xff) != 0 || (len & 3) != 0 {
        return Err(-22);
    }
    let end = src_off.checked_add(len).ok_or(-22)?;
    let slice = img.get(src_off..end).ok_or(-22)?;
    let dst_u32 = u32::try_from(dst_off).map_err(|_| -22)?;
    let len_u32 = u32::try_from(len).map_err(|_| -22)?;
    let mut rel = RelativeIo { inner: io, base };
    falcon_imem::load(
        &mut rel,
        slice,
        Transfer {
            destination: dst_u32,
            bytes: len_u32,
            secure: u32::from(sec),
            tag: dst_u32,
            port: 0,
        },
        u32::MAX,
    )
    .map(|_| ())
    .map_err(|err| match err {
        falcon_imem::Error::Transport { .. } => -5,
        _ => -22,
    })
}

#[inline(never)]
fn load_falcon_dmem_io<R: RegisterIo>(
    io: &mut R,
    base: u32,
    img: &[u8],
    src_off: usize,
    len: usize,
) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    if (len & 3) != 0 {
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
        cpuctl = io.read32(base + 0x100).map_err(|_| -5)?;
        irqstat = io.read32(base + 0x8).map_err(|_| -5)?;
        if (cpuctl & 0x10) != 0 || (irqstat & 0x10) != 0 {
            return Ok((iter, cpuctl, irqstat, true));
        }
        delay();
    }
    Ok((max_iters, cpuctl, irqstat, false))
}

#[inline]
fn is_pri_fault_word(w: u32) -> bool {
    w == u32::MAX || (w & 0xfff0_0000) == 0xbad0_0000
}

#[inline]
fn is_valid_sctl_ls_ready(word: Result<u32, i32>) -> bool {
    match word {
        Ok(w) if !is_pri_fault_word(w) => (w & 1) != 0,
        _ => false,
    }
}

#[inline(never)]
fn wait_falcon_scrub(guard: &mut LockedGpuRegisters, base: u32) -> Result<(), i32> {
    for _ in 0..20_000 {
        let dmactl = guard.read(base + 0x10c)?;
        if !is_pri_fault_word(dmactl) && (dmactl & 0x6) == 0 {
            return Ok(());
        }
        // SAFETY: bounded 1 us poll delay for Falcon IMEM/DMEM scrub completion.
        unsafe { nv_rs_os_busy_us(1) };
    }
    Err(-110)
}

#[inline(never)]
fn reset_falcon_engctl(
    guard: &mut LockedGpuRegisters,
    base: u32,
    pulse_us: u32,
) -> Result<(), i32> {
    let ctl = guard.read(base + 0x3c0)?;
    guard.write(base + 0x3c0, ctl | 1)?;
    // SAFETY: `nv_rs_os_busy_us` performs a bounded microsecond busy wait with no pointer args.
    unsafe { nv_rs_os_busy_us(pulse_us) };
    guard.write(base + 0x3c0, ctl & !1)?;
    wait_falcon_scrub(guard, base)
}

#[inline(never)]
fn upload_wpr_pair(
    guard: &mut LockedGpuRegisters,
    wpr_primary: u64,
    wpr_shadow: u64,
    blob: &[u8],
    alloc_bytes: u32,
) -> Result<(u32, u32), i32> {
    let alloc = alloc_bytes as usize;
    if blob.len() > alloc
        || wpr_primary <= wpr_shadow
        || u64::from(alloc_bytes) > (wpr_primary - wpr_shadow)
        || u64::from(alloc_bytes) > WPR_PRIMARY_OFFSET_FROM_TOP
    {
        return Err(-22);
    }
    let zero_page = HeapBuf::alloc(ZERO_PAGE_BYTES).ok_or(-12)?;
    let mut win = pramin::Window::new();
    let res = (|| -> Result<(u32, u32), i32> {
        let mut readbacks = [0u32; 2];
        for (slot, addr) in [wpr_primary, wpr_shadow].into_iter().enumerate() {
            {
                let mut bus = Bus(guard);
                win.write(&mut bus, addr, blob).map_err(|_| -5)?;
            }
            let pad = (alloc - blob.len()) as u64;
            if pad > 0 {
                pramin_zero_range(
                    guard,
                    &mut win,
                    zero_page.as_slice(),
                    addr + blob.len() as u64,
                    pad,
                )
                .map_err(|_| -5)?;
            }
            let mut rb = [0u8; 4];
            {
                let mut bus = Bus(guard);
                win.read(&mut bus, addr, &mut rb).map_err(|_| -5)?;
            }
            readbacks[slot] = idx::u32(&rb, 0);
        }
        Ok((readbacks[0], readbacks[1]))
    })();
    if win.recovery_required() || win.pending_restore().is_some() {
        let mut bus = Bus(guard);
        let _ = win.recover(&mut bus);
    }
    res
}

fn decode_packed_loader(
    pack: &Pack<'_>,
    address: u32,
    ws: &mut Workspace,
    scratch: &mut [u8],
) -> Option<Loader> {
    let rec = pack.descriptor(address)?;
    let bytes = rec.header.decoded_size as usize;
    let out = scratch.get_mut(..bytes)?;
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
    .ok()?;
    Loader::parse(out).ok()
}

fn parse_packed_signature<'a>(
    pack: &Pack<'a>,
    address: u32,
    expected_falcon: u32,
) -> Option<Signature<'a>> {
    let rec = pack.descriptor(address)?;
    if rec.header.flags & 1 != 0 || rec.stored.len() != 192 {
        return None;
    }
    let sig = Signature::parse(rec.stored).ok()?;
    (sig.falcon_id() == expected_falcon).then_some(sig)
}

#[inline(never)]
fn compose_and_upload_wpr1(
    guard: &mut LockedGpuRegisters,
    fw: &Gp106Stage1Firmware,
    runtime_pack: Option<&Pack<'_>>,
    wpr_primary: u64,
    wpr_shadow: u64,
) -> Result<(u32, [u32; 2], bool), i32> {
    let notes = Notes(guard.pci_token());
    let debug_mode = (guard.read(hs::REG_10AC08)? >> 20) & 1 != 0;

    let (fecs_layout, fecs_buf) = assemble_gr_ls_image(
        fw.req_bytes(FW_FECS_BL).ok_or(-2)?,
        fw.req_bytes(FW_FECS_INST).ok_or(-2)?,
        fw.req_bytes(FW_FECS_DATA).ok_or(-2)?,
    )?;
    let (gpccs_layout, gpccs_buf) = assemble_gr_ls_image(
        fw.req_bytes(FW_GPCCS_BL).ok_or(-2)?,
        fw.req_bytes(FW_GPCCS_INST).ok_or(-2)?,
        fw.req_bytes(FW_GPCCS_DATA).ok_or(-2)?,
    )?;
    let fecs_sig = Signature::parse(fw.req_bytes(FW_FECS_SIG).ok_or(-2)?).map_err(|_| -22)?;
    let gpccs_sig = Signature::parse(fw.req_bytes(FW_GPCCS_SIG).ok_or(-2)?).map_err(|_| -22)?;

    let pmu_hwcfg = guard.read(PMU_BASE + 0x108)?;
    let pmu_dmem = wpr_blob::dmem_bytes(pmu_hwcfg);
    let sec2_hwcfg = guard.read(SEC2_BASE + 0x108)?;
    let sec2_dmem = wpr_blob::dmem_bytes(sec2_hwcfg);

    let ws_store = Storage::zeroed(mem::size_of::<Workspace>())
        .filter(|s| s.aligned_for::<Workspace>())
        .ok_or(-12)?;
    // SAFETY: `ws_store` is exclusively owned, zeroed, and aligned for `Workspace`.
    let ws = unsafe { ws_store.pointer.cast::<Workspace>().as_mut() };

    // Prefer the matched 580 PMU + SEC2 LS pair from `gp104-runtime.fw` (Unicorn-verified
    // identical for GP106) so SEC2's dependency table matches PMU=2/FECS=2/GPCCS=2/SEC2=2.
    let mut pmu_assets = None;
    let mut sec2_packed = None;
    if let Some(pack) = runtime_pack {
        if let Ok(scratch_len) = gp106_wpr::scratch_bytes(pack) {
            if let Some(mut scratch) = HeapBuf::alloc(scratch_len) {
                let pmu_sig = parse_packed_signature(pack, gp106_wpr::PMU_SIGNATURE, wpr_blob::FALCON_PMU);
                let pmu_ldr = decode_packed_loader(pack, gp106_wpr::PMU_LOADER, ws, scratch.as_mut_slice());
                let pmu_img = pack.descriptor(gp106_wpr::PMU_IMAGE);
                let sec2_sig = parse_packed_signature(pack, gp106_wpr::SEC2_SIGNATURE, wpr_blob::FALCON_SEC2);
                let sec2_ldr = decode_packed_loader(pack, gp106_wpr::SEC2_LOADER, ws, scratch.as_mut_slice());
                let sec2_img = pack.descriptor(gp106_wpr::SEC2_IMAGE);
                if let (
                    Some(ps),
                    Some(pl),
                    Some(pi),
                    Some(ss),
                    Some(sl),
                    Some(si),
                ) = (pmu_sig, pmu_ldr, pmu_img, sec2_sig, sec2_ldr, sec2_img)
                {
                    if pmu_dmem >= 0x30 && sec2_dmem >= 0x78 {
                        pmu_assets = Some((ps, pl, ClientImage::Packed(pi), pmu_dmem.wrapping_sub(0x30)));
                        sec2_packed = Some((ss, sl, ClientImage::Packed(si), sec2_dmem.wrapping_sub(0x78)));
                    }
                }
            }
        }
    }
    let has_pmu = pmu_assets.is_some();

    let (sec2_sig, sec2_loader, sec2_image, sec2_args) = if let Some(packed) = sec2_packed {
        packed
    } else {
        let desc = fw.opt_bytes(FW_SEC2_DESC).ok_or(-2)?;
        let img = fw.opt_bytes(FW_SEC2_IMAGE).ok_or(-2)?;
        let sig_b = fw.opt_bytes(FW_SEC2_SIG).ok_or(-2)?;
        (
            Signature::parse(sig_b).map_err(|_| -22)?,
            Loader::parse(desc).map_err(|_| -22)?,
            ClientImage::Bytes(img),
            SEC2_EMEM_BASE,
        )
    };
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

    notes.note(0x4c47_0112, total_bytes as u32);
    notes.note(0x4c47_0113, alloc_bytes);

    let (rb_pri, rb_shd) = upload_wpr_pair(
        guard,
        wpr_primary,
        wpr_shadow,
        &blob_buf.as_slice()[..total_bytes],
        alloc_bytes,
    )?;
    notes.note(0x4c47_0115, rb_pri);
    notes.note(0x4c47_0116, rb_shd);
    Ok((alloc_bytes, attrs, has_pmu))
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

    let blob_cap = if pmu_client.is_some() { 0xc_0000 } else { 0x5_0000 };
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
    scrubber_blob: Option<&[u8]>,
) -> Result<bool, i32> {
    let notes = Notes(guard.pci_token());
    guard.write(VPR_INDEX_REG, 2)?;
    let vpr_idx2 = guard.read(VPR_INDEX_REG)?;
    guard.write(WPR_INDEX_REG, 4)?;
    let wpr2_lo_raw = guard.read(WPR_INDEX_REG)?;
    guard.write(WPR_INDEX_REG, 5)?;
    let wpr2_hi_raw = guard.read(WPR_INDEX_REG)?;
    if is_pri_fault_word(vpr_idx2)
        || is_pri_fault_word(wpr2_lo_raw)
        || is_pri_fault_word(wpr2_hi_raw)
    {
        return Err(-5);
    }
    let wpr2_lo = wpr2_lo_raw >> 4;
    let wpr2_hi = wpr2_hi_raw >> 4;
    if !vpr_scrub_needed(vpr_idx2, wpr2_lo, wpr2_hi) {
        return Ok(true);
    }
    let Some(blob) = scrubber_blob else {
        notes.note(0x4c47_0160, 0xffff_fffe);
        return Ok(false);
    };
    let debug_fuse = (guard.read(hs::REG_10AC08)? >> 20) & 1 != 0;
    let (img_buf, layout) = prepare_hs_bin(blob, debug_fuse)?;
    let img_bytes = img_buf.as_slice();
    let l = layout.0;
    let os_code_off = l[0] as usize;
    let os_code_sz = l[1] as usize;
    let os_data_off = l[2] as usize;
    let os_data_sz = l[3] as usize;
    let app_code_off = l[5] as usize;
    let app_code_sz = l[6] as usize;

    // Reset NVDEC through PMC_ENABLE bit 15 (`_nv028467rm` / `gp102_flcn_reset_eng`).
    let pmc = guard.read(PMC_ENABLE)?;
    guard.write(PMC_ENABLE, pmc & !PMC_ENABLE_NVDEC)?;
    let _ = guard.read(PMC_ENABLE)?;
    // SAFETY: bounded 5 us reset hold delay.
    unsafe { nv_rs_os_busy_us(5) };
    guard.write(PMC_ENABLE, pmc | PMC_ENABLE_NVDEC)?;
    let _ = guard.read(PMC_ENABLE)?;
    // SAFETY: bounded 5 us post-reset settle delay.
    unsafe { nv_rs_os_busy_us(5) };

    wait_falcon_scrub(guard, NVDEC_BASE)?;

    guard.write(NVDEC_BASE + 0x14, u32::MAX)?;
    guard.write(NVDEC_BASE + 0x4, u32::MAX)?;
    let fbif_ctl = guard.read(NVDEC_BASE + 0x624)?;
    guard.write(NVDEC_BASE + 0x624, fbif_ctl | 0x80)?;
    guard.write(NVDEC_BASE + 0x10c, 0)?;
    for i in 0..8u32 {
        guard.write(NVDEC_BASE + 0x600 + i * 4, 0x4)?;
    }

    let sec_dst = align256(os_code_sz).ok_or(-22)? as usize;
    {
        let mut io = LockedIo { guard };
        load_falcon_imem_io(&mut io, NVDEC_BASE, img_bytes, 0, os_code_off, os_code_sz, false)?;
        load_falcon_imem_io(&mut io, NVDEC_BASE, img_bytes, sec_dst, app_code_off, app_code_sz, true)?;
        load_falcon_dmem_io(&mut io, NVDEC_BASE, img_bytes, os_data_off, os_data_sz)?;
    }

    guard.write(NVDEC_BASE + 0x40, ACR_SENTINEL_MB0)?;
    guard.write(NVDEC_BASE + 0x44, 0)?;
    guard.write(NVDEC_BASE + 0x104, 0)?;
    let pre_ctl = guard.read(NVDEC_BASE + 0x100)?;
    if (pre_ctl & 0x40) != 0 {
        guard.write(NVDEC_BASE + 0x130, 0x2)?;
    } else {
        guard.write(NVDEC_BASE + 0x100, 0x2)?;
    }

    let (elapsed_10us, cpuctl, irqstat, halted) = {
        let mut io = LockedIo { guard };
        wait_falcon_halt_io(&mut io, NVDEC_BASE, 350_000, || {
            // SAFETY: bounded 10 us poll delay while NVDEC scrubs VPR.
            unsafe { nv_rs_os_busy_us(10) };
        })?
    };
    let mb0 = guard.read(NVDEC_BASE + 0x40).unwrap_or(u32::MAX);
    let mb1 = guard.read(NVDEC_BASE + 0x44).unwrap_or(u32::MAX);
    let sctl = guard.read(NVDEC_BASE + 0x240);
    let _ = guard.write(NVDEC_BASE + 0x4, 0x10);
    if sctl.is_ok_and(|w| !is_pri_fault_word(w) && (w & 0x2) != 0) {
        let pmc_now = guard.read(PMC_ENABLE).unwrap_or(pmc);
        let _ = guard.write(PMC_ENABLE, pmc_now & !PMC_ENABLE_NVDEC);
        let _ = guard.read(PMC_ENABLE);
        // SAFETY: bounded 5 us post-HS NVDEC reset hold.
        unsafe { nv_rs_os_busy_us(5) };
        let _ = guard.write(PMC_ENABLE, pmc_now | PMC_ENABLE_NVDEC);
        let _ = guard.read(PMC_ENABLE);
    }

    let _ = guard.write(VPR_INDEX_REG, 2);
    let vpr_after = guard.read(VPR_INDEX_REG).unwrap_or(u32::MAX);
    let _ = guard.write(WPR_INDEX_REG, 4);
    let wpr2_lo_after = guard.read(WPR_INDEX_REG).unwrap_or(u32::MAX);
    let _ = guard.write(WPR_INDEX_REG, 5);
    let wpr2_hi_after = guard.read(WPR_INDEX_REG).unwrap_or(u32::MAX);
    notes.note(0x4c47_0160, elapsed_10us);
    notes.note(0x4c47_0161, mb0);
    notes.note(0x4c47_0162, mb1);
    notes.note(0x4c47_0163, cpuctl);
    notes.note(0x4c47_0164, irqstat);
    notes.note(0x4c47_0165, vpr_after);
    notes.note(0x4c47_0166, wpr2_lo_after);
    let scrubbed = halted
        && !is_pri_fault_word(vpr_after)
        && !is_pri_fault_word(wpr2_lo_after)
        && !is_pri_fault_word(wpr2_hi_after)
        && !vpr_scrub_needed(vpr_after, wpr2_lo_after >> 4, wpr2_hi_after >> 4);
    Ok(scrubbed)
}

/// Runs `nvidia/gp106/acr/ucode_unload.bin` on `PMU_BASE (0x10a000)` when a previous load
/// left WPR1 locked, unlocking WPR1 before writing a new WPR1 image.
#[inline(never)]
fn run_pmu_hs_acr_unload(
    guard: &mut LockedGpuRegisters,
    unload_blob: Option<&[u8]>,
) -> Result<(), i32> {
    let notes = Notes(guard.pci_token());
    let pre_wpr1 = {
        let mut io = LockedIo { guard };
        acr_wpr_region::read_region(&mut io, 1)
            .map_err(|_| -5)?
            .map_err(|_| -5)?
    };
    if is_wpr_unlocked(pre_wpr1) {
        return Ok(());
    }
    let blob = unload_blob.ok_or(-2)?;
    let debug_fuse = (guard.read(hs::REG_10AC08)? >> 20) & 1 != 0;
    let (img_buf, layout) = prepare_hs_bin(blob, debug_fuse)?;

    reset_falcon_engctl(guard, PMU_BASE, 10)?;
    guard.write(PMU_BASE + 0x10c, 0)?;

    let img_bytes = img_buf.as_slice();
    let l = layout.0;
    {
        let mut io = LockedIo { guard };
        load_falcon_imem_io(&mut io, PMU_BASE, img_bytes, l[0] as usize, l[0] as usize, l[1] as usize, false)?;
        load_falcon_imem_io(&mut io, PMU_BASE, img_bytes, l[5] as usize, l[5] as usize, l[6] as usize, true)?;
        load_falcon_dmem_io(&mut io, PMU_BASE, img_bytes, l[2] as usize, l[3] as usize)?;
    }

    guard.write(PMU_BASE + 0x4, u32::MAX)?;
    guard.write(PMU_BASE + 0x40, ACR_SENTINEL_MB0)?;
    guard.write(PMU_BASE + 0x44, 0)?;
    guard.write(PMU_BASE + 0x104, 0)?;
    guard.write(PMU_BASE + 0x100, 0x2)?;

    let (_, _, _, halted) = {
        let mut io = LockedIo { guard };
        wait_falcon_halt_io(&mut io, PMU_BASE, 200_000, || {
            // SAFETY: bounded 1 us poll delay for PMU HS ACR unload halt.
            unsafe { nv_rs_os_busy_us(1) };
        })?
    };
    let mb0_res = guard.read(PMU_BASE + 0x40);
    let mb1 = guard.read(PMU_BASE + 0x44).unwrap_or(u32::MAX);
    let _ = guard.write(PMU_BASE + 0x4, 0x10);
    let post_wpr1 = {
        let mut io = LockedIo { guard };
        acr_wpr_region::read_region(&mut io, 1).ok().and_then(Result::ok)
    };
    notes.note(0x4c47_0268, mb0_res.unwrap_or(u32::MAX));
    notes.note(0x4c47_0269, mb1);
    notes.note(0x4c47_026a, post_wpr1.map_or(0, |p| (p.start >> 8) as u32));
    notes.note(0x4c47_026b, (pre_wpr1.end >> 8) as u32);
    if !halted {
        return Err(-110);
    }
    if mb0_res != Ok(0) {
        return Err(-5);
    }
    let Some(post) = post_wpr1 else {
        return Err(-5);
    };
    if !is_wpr_unlocked(post) {
        return Err(-5);
    }
    Ok(())
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_sec2_hs_acr(
    guard: &mut LockedGpuRegisters,
    pack: Option<&Pack<'_>>,
    ucode_load_blob: Option<&[u8]>,
    wpr_primary: u64,
    wpr_shadow: u64,
    alloc_bytes: u32,
    wpr_attrs: [u32; 2],
    has_pmu: bool,
) -> Result<Option<Stage1Result>, i32> {
    let notes = Notes(guard.pci_token());
    let use_580_acr = has_pmu && pack.is_some_and(gp106_acr::records_present);
    let attributes = if use_580_acr { wpr_attrs } else { [0xfu32, 0xcu32] };

    // Short-circuit only when full region verification passes (exact target WPR1 AND empty WPR2).
    let (pre_wpr1, pre_verify) = {
        let mut io = LockedIo { guard };
        let r1 = acr_wpr_region::read_region(&mut io, 1).ok().and_then(Result::ok);
        let st = gp106_acr_verify::check_regions(
            &mut io,
            WprExpectation {
                primary: wpr_primary,
                allocation_bytes: alloc_bytes,
                write_mask: attributes[1],
            },
        )
        .unwrap_or(NvStatus(0xffff));
        (r1, st)
    };
    if let Some(r) = pre_wpr1 {
        notes.note(0x4c47_0114, (r.start >> 8) as u32);
    }
    if pre_verify == NvStatus::OK {
        let pmu_ls_ready = is_valid_sctl_ls_ready(guard.read(PMU_BASE + 0x240));
        let sec2_ls_ready = is_valid_sctl_ls_ready(guard.read(SEC2_BASE + 0x240));
        return Ok(Some(Stage1Result {
            wpr_primary,
            alloc_bytes,
            mailbox0: 0,
            wpr1_locked: true,
            has_pmu,
            pmu_ls_ready,
            sec2_ls_ready,
        }));
    }

    let debug_fuse = (guard.read(hs::REG_10AC08)? >> 20) & 1 != 0;
    let (mut img_buf, img_len, layout) = if use_580_acr {
        let p = pack.ok_or(-22)?;
        let scratch_len = gp106_acr::scratch_bytes(p).map_err(|_| -22)?;
        let mut scratch = HeapBuf::alloc(scratch_len).ok_or(-12)?;
        let ws_store = Storage::zeroed(mem::size_of::<Workspace>())
            .filter(|s| s.aligned_for::<Workspace>())
            .ok_or(-12)?;
        // SAFETY: `ws_store` is exclusively owned, zeroed, and aligned for `Workspace`.
        let ws = unsafe { ws_store.pointer.cast::<Workspace>().as_mut() };
        let (img_len, lay) = {
            let mut io = LockedIo { guard };
            match gp106_acr::prepare(&mut io, p, ws, scratch.as_mut_slice()) {
                Ok(Ok(img)) => (img.bytes.len(), img.layout),
                _ => {
                    notes.note(0x4c47_0119, 2);
                    return Err(-5);
                }
            }
        };
        notes.note(0x4c47_011a, 2);
        (scratch, img_len, lay)
    } else if let Some(blob) = ucode_load_blob {
        let (buf, lay) = prepare_hs_bin(blob, debug_fuse)?;
        notes.note(0x4c47_011a, 1);
        let len = buf.as_slice().len();
        (buf, len, lay)
    } else {
        // Optional `ucode_load.bin` is absent and matched 580 ACR pack is unavailable:
        // let `adapter_start` fall back cleanly to the legacy ACR path.
        notes.note(0x4c47_0119, 1);
        return Ok(None);
    };

    if use_580_acr {
        // Scrub cold-boot Devinit state off PMU before SEC2 HS ACR loads PMU LS.
        reset_falcon_engctl(guard, PMU_BASE, 10)?;
        guard.write(PMU_BASE + 0x10c, 0)?;
    }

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

    reset_falcon_engctl(guard, SEC2_BASE, 5)?;

    // Enable physical VRAM DMA on SEC2 without a virtual context binding, and
    // zero the first 128 bytes of SEC2 EMEM (`argv = 0x0100_0000` boot-arg block).
    let fbif_ctl = guard.read(SEC2_BASE + 0x624)?;
    guard.write(SEC2_BASE + 0x624, fbif_ctl | 0x80)?;
    let dmactl = guard.read(SEC2_BASE + 0x10c)?;
    guard.write(SEC2_BASE + 0x10c, dmactl & !1)?;
    for i in 0..8u32 {
        guard.write(SEC2_BASE + 0x600 + i * 4, 0x4)?;
    }
    guard.write(SEC2_EMEMC0, 1 << 24)?;
    for _ in 0..32u32 {
        guard.write(SEC2_EMEMD0, 0)?;
    }

    let l = layout.0;
    {
        let mut io = LockedIo { guard };
        load_falcon_imem_io(&mut io, SEC2_BASE, img_bytes, l[0] as usize, l[0] as usize, l[1] as usize, false)?;
        load_falcon_imem_io(&mut io, SEC2_BASE, img_bytes, l[5] as usize, l[5] as usize, l[6] as usize, true)?;
        load_falcon_dmem_io(&mut io, SEC2_BASE, img_bytes, l[2] as usize, l[3] as usize)?;
    }

    guard.write(SEC2_BASE + 0x4, u32::MAX)?;
    guard.write(SEC2_BASE + 0x40, ACR_SENTINEL_MB0)?;
    guard.write(SEC2_BASE + 0x44, 0)?;
    guard.write(SEC2_BASE + 0x104, 0)?;
    guard.write(SEC2_BASE + 0x100, 0x2)?;

    let (elapsed_us, cpuctl, irqstat, _) = {
        let mut io = LockedIo { guard };
        wait_falcon_halt_io(&mut io, SEC2_BASE, 500_000, || {
            // SAFETY: bounded 1 us poll delay for SEC2 HS ACR halt.
            unsafe { nv_rs_os_busy_us(1) };
        })?
    };
    let _ = guard.write(SEC2_BASE + 0x4, 0x10);
    notes.note(0x4c47_0150, elapsed_us);
    notes.note(0x4c47_0151, irqstat);

    let (mb_status, mb) = {
        let mut io = LockedIo { guard };
        gp106_acr_verify::check_mailbox(&mut io).unwrap_or((NvStatus(0xffff), Default::default()))
    };
    let exci = guard.read(SEC2_BASE + 0xd0).unwrap_or(u32::MAX);
    let sec2_sctl_res = guard.read(SEC2_BASE + 0x240);
    let sec2_sctl = sec2_sctl_res.unwrap_or(u32::MAX);

    let (wpr1, wpr2, wpr_verify) = {
        let mut io = LockedIo { guard };
        let r1 = acr_wpr_region::read_region(&mut io, 1).ok().and_then(Result::ok);
        let r2 = acr_wpr_region::read_region(&mut io, 2).ok().and_then(Result::ok);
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
    let sec2_reset_err = if sec2_sctl_res.is_ok_and(|w| !is_pri_fault_word(w) && (w & 0x2) != 0) {
        reset_falcon_engctl(guard, SEC2_BASE, 5).err()
    } else {
        None
    };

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

    let wpr1_locked = wpr_verify == NvStatus::OK;
    let ok = mb_status == NvStatus::OK && wpr1_locked;
    if !ok {
        return Err(-5);
    }
    if let Some(err) = sec2_reset_err {
        return Err(err);
    }
    let pmu_ls_ready = is_valid_sctl_ls_ready(pmu_sctl_res);
    let sec2_ls_ready = is_valid_sctl_ls_ready(sec2_sctl_res);
    Ok(Some(Stage1Result {
        wpr_primary,
        alloc_bytes,
        mailbox0: mb.first,
        wpr1_locked: true,
        has_pmu,
        pmu_ls_ready,
        sec2_ls_ready,
    }))
}

/// Execute Stage 1 GP106 pre-WPR1 prep, WPR1 composition/upload, and SEC2 HS ACR boot.
///
/// Returns `Ok(None)` if `vram_bytes` does not leave room above `legacy_vram_window`'s
/// RM allocator cursor, if required NVDEC VPR/WPR2 scrubbing did not complete, or if
/// optional fallback ACR firmware is unavailable.
#[inline(never)]
pub(crate) fn run_stage1_acr(
    guard: &mut LockedGpuRegisters,
    legacy_fw: &Result<LoadedPack, crate::firmware_pack::Error>,
    gp104_runtime_fw: Option<&Result<LoadedPack, crate::firmware_pack::Error>>,
    fw: &Gp106Stage1Firmware,
    vram_bytes: u64,
    flush_word: Option<u32>,
) -> Result<Option<Stage1Result>, i32> {
    if let Some(expected) = flush_word {
        let cur = guard.read(FLUSH_ADDRESS_REGISTER)?;
        if cur != expected {
            Notes(guard.pci_token()).note(0x4c47_010e, cur);
            guard.write(FLUSH_ADDRESS_REGISTER, expected)?;
            if guard.read(FLUSH_ADDRESS_REGISTER)? != expected {
                return Err(-5);
            }
        }
    }
    let Some((wpr_primary, wpr_shadow)) = stage1_wpr_placement(vram_bytes) else {
        return Ok(None);
    };

    if !run_nvdec_vpr_scrubber(guard, fw.opt_bytes(FW_NVDEC_SCRUBBER))? {
        return Ok(None);
    }
    run_pmu_hs_acr_unload(guard, fw.opt_bytes(FW_ACR_UNLOAD))?;

    let legacy_pack = legacy_fw.as_ref().ok().and_then(|loaded| loaded.pack().ok());
    let runtime_pack = gp104_runtime_fw
        .and_then(|res| res.as_ref().ok())
        .and_then(|loaded| loaded.pack().ok());
    let acr_pack = legacy_pack.as_ref().or(runtime_pack.as_ref());

    let (alloc_bytes, attrs, has_pmu) = compose_and_upload_wpr1(
        guard,
        fw,
        runtime_pack.as_ref(),
        wpr_primary,
        wpr_shadow,
    )?;

    run_sec2_hs_acr(
        guard,
        acr_pack,
        fw.opt_bytes(FW_ACR_LOAD),
        wpr_primary,
        wpr_shadow,
        alloc_bytes,
        attrs,
        has_pmu,
    )
}

#[cfg(test)]
mod tests {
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

    fn make_bl_blob(entry_tag: u32, bl_bytes: u32, payload: &[u8]) -> Vec<u8> {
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

    fn make_hs_blob(sig_dbg: &[u8; 16], sig_prod: &[u8; 16], patch_loc: u32, data_sz: usize) -> Vec<u8> {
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

    fn make_lsf_sig(falcon_id: u32) -> [u8; 192] {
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
        assert_eq!(assemble_gr_ls_image(&bad_magic, &inst, &data).err(), Some(-22));
        let zero_bl = make_bl_blob(0x12, 0, &bl_payload);
        assert_eq!(assemble_gr_ls_image(&zero_bl, &inst, &data).err(), Some(-22));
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
        assert!(vpr_scrub_needed(0x10, 0, 0));
        assert!(vpr_scrub_needed(0, 0x100, 0x200));
        assert!(vpr_scrub_needed(0, 0x100, 0x100));
        assert!(!vpr_scrub_needed(0, 0x200, 0x100));
        assert!(!vpr_scrub_needed(0x0f, 0, 0x100));
    }

    #[test]
    fn imem_dmem_and_irqstat_halt_fallback_work_through_relative_io() {
        let mut io = MockIo::new(&[
            (SEC2_BASE + 0x100, 0x0),
            (SEC2_BASE + 0x8, 0x0),
            (SEC2_BASE + 0x100, 0x0),  // SCTL.HSMODE hides CPUCTL as 0
            (SEC2_BASE + 0x8, 0x10),   // IRQSTAT.HALT still signals completion
        ]);
        let code = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        load_falcon_imem_io(&mut io, SEC2_BASE, &code, 0x100, 0, code.len(), true).unwrap();
        assert_eq!(
            io.writes,
            std::vec![
                (SEC2_BASE + 0x180, (1 << 28) | 0x100 | 0x0100_0000),
                (SEC2_BASE + 0x188, 1),
                (SEC2_BASE + 0x184, 0x4433_2211),
                (SEC2_BASE + 0x184, 0x8877_6655),
            ]
        );
        io.writes.clear();
        load_falcon_dmem_io(&mut io, SEC2_BASE, &code, 0, code.len()).unwrap();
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
        let (fecs_layout, fecs_buf) = assemble_gr_ls_image(&fecs_bl, &[0x11; 256], &[0x22; 256]).unwrap();
        let (gpccs_layout, gpccs_buf) = assemble_gr_ls_image(&gpccs_bl, &[0x33; 256], &[0x44; 256]).unwrap();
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
        assert!(is_valid_sctl_ls_ready(Ok(0x0000_0003)));
    }

    #[test]
    fn wpr_placement_stays_above_legacy_rm_allocator_cursor() {
        // Full 6 GiB GP106M VRAM: top guard easily contains shadow & primary above cursor.
        let vram_6g = 0x1_8000_0000u64;
        let (cursor_6g, _, _) = vram::legacy_vram_window(ChipId::Gp106, vram_6g);
        let (primary, shadow) = stage1_wpr_placement(vram_6g).expect("6 GiB fits WPR1/shadow");
        assert!(shadow >= cursor_6g && primary > shadow && primary < vram_6g);

        // Small clamped VRAM (64 MiB): top guard is only 2 MiB, so 4/6 MiB offsets would
        // overlap the RM allocator window and must be rejected.
        assert_eq!(stage1_wpr_placement(MIN_STAGE1_VRAM_BYTES), None);
    }
}
