//! GP104 signed HS image preparation and the already-bound SEC2 leaf.
//!
//! Ported from prepare_gp104_hs and gp104_run_bound_hs used by the archived
//! probe_gp104_sec2_hs. This does not compose WPR, bind RAMIN or map the
//! scratch. Its caller owns those prerequisites and all partial writes.

use super::{
    acr_load::{self, put, Error},
    falcon_imem::{self, bootloader_transfer},
    firmware_pack::Pack,
    firmware_signature,
    firmware_unpack::Workspace,
    gp104_acr_gate::Layout,
    nvdec_hs_run as flcn,
    registers::RegisterIo,
};
use nv_rs_abi::NvStatus;

const HS_BUNDLE: u32 = 0x0114_3150;
const WPR_GRANULE: u64 = 0x2_0000;
const DMEM_BOUNDARY: u32 = 0x268;
const HWCFG: u32 = 0x108;
const INSTANCE: u32 = 0x54;
const MAILBOX1: u32 = 0x44;
const MAILBOX_PENDING: u32 = 0xfe;
const MAX_IMEM_WORDS: u32 = 0x4000;
const MAX_HALT_POLLS: u32 = 100_000;

#[must_use]
pub struct PreparedHs<'a> {
    layout: &'a Layout,
    image: &'a [u8],
    descriptor: &'a [u8; 0x54],
    bootloader: &'a [u8],
    metadata: [u8; 16],
}

impl PreparedHs<'_> {
    pub fn image(&self) -> &[u8] {
        self.image
    }
}

/// Decode the production or debug-signed GP104 bundle selected by the
/// caller's validated fuse read. The region masks belong to the GP104 WPR
/// composer. The caller stages this image alongside the WPR and tables.
pub fn prepare<'a>(
    pack: &Pack<'_>,
    debug: bool,
    layout: &'a Layout,
    masks: [u32; 2],
    workspace: &mut Workspace,
    image_scratch: &'a mut [u8],
    loader_scratch: &'a mut [u8],
) -> Result<PreparedHs<'a>, Error> {
    let primary = layout.wpr;
    let shadow = layout.shadow;
    let bytes = primary
        .end
        .checked_sub(primary.start)
        .ok_or(Error::Layout)?;
    if primary.start == 0
        || shadow.start == 0
        || bytes == 0
        || shadow.end.checked_sub(shadow.start) != Some(bytes)
        || !(primary.start | shadow.start | bytes).is_multiple_of(WPR_GRANULE)
        || primary.start < shadow.end && shadow.start < primary.end
        || (primary.end.max(shadow.end) >> 8) > u64::from(u32::MAX)
    {
        return Err(Error::Layout);
    }
    let record = flcn::image_tags(pack, HS_BUNDLE, debug)
        .and_then(|tags| flcn::tagged(pack, HS_BUNDLE, tags.0))
        .ok_or(Error::Layout)?;
    let image_bytes = (record.header.decoded_size as usize)
        .checked_next_multiple_of(256)
        .ok_or(Error::Layout)?;
    if layout
        .hs_image
        .end
        .checked_sub(layout.hs_image.start)
        .ok_or(Error::Layout)?
        < image_bytes as u64
    {
        return Err(Error::Layout);
    }
    let prepared = flcn::prepare_tagged(
        pack,
        HS_BUNDLE,
        HS_BUNDLE,
        debug,
        acr_load::HS_TAGS,
        workspace,
        image_scratch,
    )?
    .map_err(Error::Provider)?;
    firmware_signature::apply(
        prepared.image,
        &prepared.production_signature[..prepared.signature_bytes as usize],
        &prepared.debug_signature[..prepared.signature_bytes as usize],
        firmware_signature::Policy {
            debug_fuse: debug,
            signature_version: 0,
            maximum_version: prepared.versions[0],
            signature_count: prepared.signature_count,
            signature_bytes: prepared.signature_bytes,
            patch_location: prepared.patch_location,
            patch_index: prepared.patch_index,
        },
    )
    .map_err(Error::Signature)?;

    let fields = prepared.layout.0;
    let image = prepared.image.get_mut(..image_bytes).ok_or(Error::Layout)?;
    let descriptor_at = 0x200usize
        .checked_add(fields[2] as usize)
        .ok_or(Error::Layout)?;
    let region = image
        .get_mut(descriptor_at..)
        .and_then(|rest| rest.get_mut(..0x78))
        .ok_or(Error::Layout)?;
    for (offset, value) in [
        (0x10, 1),
        (0x14, 0),
        (0x1c, acr_load::REGION_COUNT),
        (0x20, (primary.start >> 8) as u32),
        (0x24, (primary.end >> 8) as u32),
        (0x28, 1),
        (0x2c, masks[0]),
        (0x30, masks[1]),
        (0x34, 2), // GP104 composer path in probe_gp104_acr_vram
        (0x38, (shadow.start >> 8) as u32),
        (0x58, 0),
        (0x60, 0),
        (0x64, 0),
    ] {
        put(region, offset, value);
    }
    let va = acr_load::FALCON_VA_START as u32;
    let data_va = va.checked_add(fields[2]).ok_or(Error::Layout)?;
    let (descriptor_bytes, loader_scratch) = loader_scratch
        .split_at_mut_checked(0x54)
        .ok_or(Error::Buffer)?;
    let descriptor: &mut [u8; 0x54] = descriptor_bytes.try_into().map_err(|_| Error::Buffer)?;
    for byte in descriptor.iter_mut() {
        *byte = core::hint::black_box(0);
    }
    for (offset, value) in [
        (0x20, 1),
        (0x24, va),
        (0x2c, fields[0]),
        (0x30, fields[1]),
        (0x34, fields[5]),
        (0x38, fields[6]),
        (0x40, data_va),
        (0x48, fields[3]),
    ] {
        put(descriptor, offset, value);
    }

    let record = flcn::tagged(pack, acr_load::BUNDLE_BOOT_LOADER, 0x23).ok_or(Error::Layout)?;
    let metadata = flcn::tagged(pack, acr_load::BUNDLE_BOOT_LOADER, 0x12).ok_or(Error::Layout)?;
    let (bootloader, rest) = loader_scratch
        .split_at_mut_checked(record.header.decoded_size as usize)
        .ok_or(Error::Buffer)?;
    let small = rest
        .get_mut(..flcn::SMALL_RECORD_BYTES)
        .ok_or(Error::Buffer)?;
    let metadata = flcn::small::<16>(&metadata, workspace, small)?;
    flcn::decode(&record, bootloader, bootloader.len(), workspace)?;

    Ok(PreparedHs {
        layout,
        image,
        descriptor,
        bootloader,
        metadata,
    })
}

/// Layout from the GP104 SEC2/WPR capture. The kernel still has to prove
/// these addresses fall inside its current owner's scratch reservation.
pub const CAPTURE_LAYOUT: Layout = Layout {
    wpr: crate::mmu::vram::Range {
        start: 0x1_fcd0_0000,
        end: 0x1_fcde_0000,
    },
    shadow: crate::mmu::vram::Range {
        start: 0x1_fce0_0000,
        end: 0x1_fcee_0000,
    },
    hs_image: crate::mmu::vram::Range {
        start: 0x1_fcf0_0000,
        end: 0x1_fcf0_4300,
    },
    sec2_tables: crate::mmu::vram::Range {
        start: 0x1_fcf1_0000,
        end: 0x1_fcf1_6000,
    },
    sec2_instance: 0x1_fcf1_5000,
};

/// Compose the captured GP104 five-page MMU tree and RAMIN page. Neither
/// the WPR nor its shadow is mapped into the small SEC2 instruction aperture.
pub fn compose_tables(prepared: &PreparedHs<'_>, words: &mut [u32]) -> Result<(), Error> {
    use super::legacy_hal::mmu_v2_pascal::Bar1VramSpan;

    let layout = prepared.layout;
    let root = layout.sec2_tables.start;
    const PAGE: u64 = Bar1VramSpan::PAGE;
    if words.len() as u64 != 6 * PAGE / 4
        || root.checked_add(5 * PAGE) != Some(layout.sec2_instance)
        || root.checked_add(6 * PAGE) != Some(layout.sec2_tables.end)
    {
        return Err(Error::Layout);
    }
    let bytes = (prepared.image.len() as u64)
        .checked_next_multiple_of(PAGE)
        .ok_or(Error::Layout)?;
    let mapping = Bar1VramSpan::with_va(
        root,
        layout.hs_image.start,
        bytes,
        acr_load::FALCON_VA_START,
    )
    .ok_or(Error::Layout)?;
    for word in words.iter_mut() {
        *word = core::hint::black_box(0);
    }
    let mut store = |offset: u64, value: u64| {
        let index = offset as usize / 4;
        words[index] = value as u32;
        words[index + 1] = (value >> 32) as u32;
    };
    for (offset, pde) in mapping.directories() {
        store(offset, pde);
    }
    for page in 0..(bytes / PAGE) as u16 {
        let (offset, pte) = mapping.pte(page).ok_or(Error::Layout)?;
        store(offset, pte);
    }
    // Aperture VRAM, V2, 64 KiB big pages, captured VA limit.
    store(0x5200, root | 0xc00);
    store(0x5208, acr_load::FALCON_VA_LIMIT);
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootstrapStage {
    Flush = 1,
    Bind = 2,
    SignedLoad = 3,
}

#[derive(Debug)]
pub struct BootstrapError {
    pub stage: BootstrapStage,
    pub status: NvStatus,
}

fn observed(io: &mut (impl RegisterIo + ?Sized), offset: u32) -> Result<u32, NvStatus> {
    let value = io.read32(offset)?;
    if !sane(value) {
        return Err(NvStatus(0xffff));
    }
    Ok(value)
}

fn poll(
    io: &mut impl RegisterIo,
    limit: u32,
    delay: &mut impl FnMut(),
    mut ready: impl FnMut(&mut dyn RegisterIo) -> Result<bool, NvStatus>,
) -> Result<(), NvStatus> {
    for _ in 0..limit {
        if ready(io)? {
            return Ok(());
        }
        delay();
    }
    Err(flcn::TIMEOUT)
}

pub(super) fn flush(
    io: &mut impl RegisterIo,
    root: u64,
    delay: &mut impl FnMut(),
) -> Result<(), NvStatus> {
    use super::legacy_hal::{mmu_v2_pascal as mmu, MmioOp};
    const FB_FLUSH: u32 = 0x70000;
    let mut wait = |io: &mut _, reg, bits, set| {
        poll(io, 10_000, delay, |io| {
            Ok((observed(io, reg)? & bits != 0) == set)
        })
    };
    io.write32(FB_FLUSH, 1)?;
    wait(io, FB_FLUSH, 1, false)?;
    wait(io, mmu::NV_PFB_PRI_MMU_CTRL, 0x00ff_0000, true)?;
    let operations = mmu::encode_tlb_invalidate_mmio(mmu::TlbInvalidateParams {
        pdb_phys: root,
        pdb_is_sysmem: false,
        all_va: true,
        all_pdb: false,
        replay_mode: 0,
        sys_membar: true,
        ack_type: 1,
        cache_level: 0,
    });
    for operation in &operations[..3] {
        let MmioOp::Write32 { reg, val } = *operation else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        io.write32(reg, val)?;
    }
    // Completion polarity used by the GP104 SEC2 physical capture.
    wait(io, mmu::NV_PFB_PRI_MMU_CTRL, 1 << 15, true)
}

fn bind(
    io: &mut impl RegisterIo,
    layout: &Layout,
    delay: &mut impl FnMut(),
) -> Result<(), NvStatus> {
    const IRQ_STATE: u32 = 0x87008;
    const STATE: u32 = 0x870dc;
    const INSTANCE: u32 = 0x87054;
    const CPUCTL: u32 = 0x87100;
    if observed(io, CPUCTL)? != flcn::CPUCTL_HALTED
        || observed(io, INSTANCE)? != 0
        || observed(io, IRQ_STATE)? & 8 != 0
        || observed(io, STATE)? & 0x7000 != 0
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // Prepare all RMW values before the first potentially partial write.
    let itfen = observed(io, 0x87048)? | 1;
    let transit = observed(io, 0x87604)? & !4;
    let debug = observed(io, 0x87090)? | 0x1_0000;
    let trigger = observed(io, 0x870a4)? | 8;
    for (offset, value) in [
        (0x87048, itfen),
        (0x87604, transit),
        (INSTANCE, layout.instance_word()),
        (0x87090, debug),
        (0x870a4, trigger),
    ] {
        io.write32(offset, value)?;
    }
    poll(io, 10_000, delay, |io| {
        Ok(observed(io, IRQ_STATE)? & 8 != 0 && observed(io, STATE)? & 0x7000 == 0x5000)
    })?;
    let clear = observed(io, 0x87004)? | 8;
    io.write32(0x87004, clear)?;
    let ack = observed(io, 0x87058)? | 2;
    io.write32(0x87058, ack)?;
    poll(io, 10_000, delay, |io| {
        Ok(observed(io, STATE)? & 0x7000 == 0)
    })?;
    if observed(io, INSTANCE)? != layout.instance_word() {
        return Err(NvStatus(0xffff));
    }
    Ok(())
}

/// Flush the staged VRAM tree, bind it while halted, and execute signed HS.
/// The caller has already staged/read back all four spans and retains the
/// whole scratch transaction on any failure. No detach or reset is implied.
pub fn bootstrap(
    io: &mut impl RegisterIo,
    preparation: &PreparedHs<'_>,
    mut delay: impl FnMut(),
) -> Result<(), BootstrapError> {
    flush(io, preparation.layout.sec2_tables.start, &mut delay).map_err(|status| {
        BootstrapError {
            stage: BootstrapStage::Flush,
            status,
        }
    })?;
    bind(io, preparation.layout, &mut delay).map_err(|status| BootstrapError {
        stage: BootstrapStage::Bind,
        status,
    })?;
    let status = run_bound(io, preparation, || {
        delay();
        true
    })
    .unwrap_or(NvStatus(0xffff));
    if status != NvStatus::OK {
        return Err(BootstrapError {
            stage: BootstrapStage::SignedLoad,
            status,
        });
    }
    Ok(())
}

struct Sec2Registers<'a, R>(&'a mut R);

impl<R: RegisterIo> RegisterIo for Sec2Registers<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(acr_load::SEC2_BASE + offset)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(acr_load::SEC2_BASE + offset, value)
    }
}

fn sane(value: u32) -> bool {
    value != u32::MAX && value >> 20 != 0xbad
}

/// Run the archived bounded SEC2 leaf. The caller already owns and stages
/// all backing, has flushed the tables, and holds the bound INSTANCE under
/// the same operation lock. There is no unbind, reset or release here.
/// The acceptance gate independently verifies the ensuing WPR state.
pub fn run_bound(
    io: &mut impl RegisterIo,
    preparation: &PreparedHs<'_>,
    mut wait_step: impl FnMut() -> bool,
) -> Result<NvStatus, Error> {
    let mut io = Sec2Registers(io);
    let bind = io.read32(INSTANCE)?;
    let control = io.read32(flcn::CPUCTL)?;
    let instance = preparation.layout.sec2_instance;
    if instance == 0
        || instance >= 1 << 40
        || instance & 0xfff != 0
        || bind != preparation.layout.instance_word()
        || !sane(control)
        || control & flcn::CPUCTL_HALTED == 0
    {
        return Err(Error::Layout);
    }
    let hardware = io.read32(HWCFG)?;
    let boundary_raw = io.read32(DMEM_BOUNDARY)?;
    if !sane(hardware) || !sane(boundary_raw) {
        return Err(Error::Layout);
    }
    let (transfer, entry) =
        bootloader_transfer(&preparation.metadata, preparation.bootloader, hardware)
            .map_err(flcn::Error::Imem)?;
    if transfer.bytes >> 2 > MAX_IMEM_WORDS {
        return Err(Error::Buffer);
    }
    let boundary = boundary_raw.checked_mul(256).ok_or(Error::Layout)?;
    if boundary != 0 && boundary < preparation.descriptor.len() as u32 {
        return Ok(flcn::DMEM_ARGUMENT);
    }
    let checked = boundary == 0;
    io.write32(flcn::DMEMC, if checked { 0x1100_0000 } else { 0x0100_0000 })?;
    for bytes in preparation.descriptor.as_chunks::<4>().0 {
        io.write32(flcn::DMEMD, u32::from_le_bytes(*bytes))?;
        if checked && io.read32(flcn::DMEMC)? & 0xe000_0000 != 0 {
            return Ok(acr_load::DMEM_FAULT);
        }
    }

    falcon_imem::load(&mut io, preparation.bootloader, transfer, MAX_IMEM_WORDS)
        .map_err(flcn::Error::Imem)?;
    io.write32(flcn::MAILBOX0, MAILBOX_PENDING)?;
    io.write32(flcn::BOOTVEC, entry)?;
    let control = io.read32(flcn::CPUCTL)?;
    if !sane(control) {
        return Err(Error::Layout);
    }
    let start = if control & flcn::CPUCTL_ALIAS_EN != 0 {
        flcn::CPUCTL_ALIAS
    } else {
        flcn::CPUCTL
    };
    io.write32(start, flcn::CPUCTL_STARTCPU)?;
    for _ in 0..MAX_HALT_POLLS {
        let control = io.read32(flcn::CPUCTL)?;
        let mailbox = io.read32(flcn::MAILBOX0)?;
        if !sane(control) || !sane(mailbox) {
            return Err(Error::Layout);
        }
        if control & flcn::CPUCTL_HALTED != 0 && mailbox != MAILBOX_PENDING {
            let other = io.read32(MAILBOX1)?;
            return Ok(if mailbox == 0 && other == 0 {
                NvStatus::OK
            } else {
                acr_load::GENERIC
            });
        }
        if !wait_step() {
            break;
        }
    }
    Ok(flcn::TIMEOUT)
}

#[cfg(test)]
#[path = "gp104_sec2_bound_tests.rs"]
pub(super) mod tests;
