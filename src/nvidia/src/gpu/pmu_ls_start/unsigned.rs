//! PMU start with a program that has no signature, as 580.178.04 does it on a GM107.
//!
//! The Load (`_nv051860rm`) and everything in the parent module are shared. What a GM107 resolves
//! differently, with the GV100 function in brackets:
//!
//! * The engine state is bit 13 of the PMC enable register (`_nv052222rm`; 0x10a3c0). A reset
//!   clears and sets that bit (`_nv052193rm`).
//! * The Falcon is not light-secure (Falcon+3a7 = 0), so the release half of `_nv052192rm` stops
//!   the engine. Before that, `_nv028516rm` -> `_nv028519rm` writes the address of the flush page
//!   again and stops the memory requests of the Falcon.
//! * The bind wait (`_nv052282rm`; `_nv052284rm`) reads the context state through the debug port
//!   of the Falcon.
//! * The transfer indices are at 0x10a600 (`_nv051923rm`, `_nv051926rm`; 0x10ae00), and index 0
//!   is the PMU address space (Falcon+3a4 = 1).
//! * `_nv051841rm` loads the boot loader itself: the boot descriptor at DMEM 0, then the loader
//!   code by DMA from the PMU address space into IMEM.
//! * The start is one write of CPUCTL (`_nv052255rm`; `_nv052256rm`).
//! * The gating table has other registers and values, and PMU+2f8 is empty (`_nv052406rm`).
//!
//! The test replays a stock start of a GTX 750 Ti access by access.
//!
//! Stock divergence SD-5667: a PRI fault or a lost bus in a register that this file waits for or
//! writes back, a DMA wait that expires and a layout that does not fit stop the start. Stock uses
//! the word and the layout as they are, or starts the Falcon without its loader.
use super::{
    wait_until, Inputs, Io, PortIo, CPUCTL, CTXACK, INVALID_STATE, IRQMCLR, IRQMCLR_ALL, IRQSCLR,
    IRQ_CONTEXT_SWITCH, PMU_BASE, REG_10A050, REG_1221FC, TIMEOUT, UNBIND_REQUEST,
};
use crate::gpu::{
    bar0_poll::read32_checked,
    falcon_dmem,
    lsf_entry::{self, Loader},
    pmu_level::{boot_words, BootWords},
    wpr_blob,
};
use nv_rs_abi::NvStatus;

/// `NV_PMC_ENABLE`; bit 13 is the PMU.
pub const PMC_ENABLE: u32 = 0x200;
pub const PMC_ENABLE_PMU: u32 = 1 << 13;
/// Bit 1: devinit ran, so the framebuffer interface answers.
pub const DEVINIT_STATE: u32 = 0x2_240c;
/// `NV_PFB_NISO_FLUSH_SYSMEM_ADDR`: the address of the flush page, in units of 256 bytes.
pub const FLUSH_PAGE: u32 = 0x10_0c10;
/// Debug port of the Falcon: command and data.
pub const ICD_CMD: u32 = PMU_BASE + 0x200;
pub const ICD_RDATA: u32 = PMU_BASE + 0x20c;
/// Read status word 3, the context state.
pub const ICD_READ_CONTEXT: u32 = 0x30e;
pub const DMATRFBASE: u32 = PMU_BASE + 0x110;
pub const DMATRFMOFFS: u32 = PMU_BASE + 0x114;
pub const DMATRFCMD: u32 = PMU_BASE + 0x118;
pub const DMATRFFBOFFS: u32 = PMU_BASE + 0x11c;
pub const TRANSFER_INDEX: u32 = PMU_BASE + 0x600;

/// Bit 1 of 0x10a0a4 requests the stop of the memory requests, bit 9 reports it.
const STOP_REQUEST: u32 = 1 << 1;
const STOP_DONE: u32 = 1 << 9;
/// One block of 256 bytes to IMEM through transfer index 0.
const DMATRFCMD_IMEM_BLOCK: u32 = 0x610;
const DMATRFCMD_FULL: u32 = 1;

pub(super) const TRANSFER_INDICES: [u32; 5] = [0, 0, 4, 5, 6];
pub(super) const GATING_FIRST: [(u32, u32, u32); 1] = [(PMU_BASE + 0xa74, 0xa42, 0x7ffe)];
pub(super) const GATING_SECOND: (u32, u32) = (PMU_BASE + 0xa70, 2);

pub const STOP_CHECK_LINE: u32 = 0x1c1;
pub const DISABLE_CHECK_LINE: u32 = 0xc4;
pub const BIND_CHECK_LINE: u32 = 0x18b;
pub const DMATRF_CHECK_LINE: u32 = 0x590;

/// Where the instance block is, as `_nv052272rm` encodes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstanceMemory {
    Framebuffer,
    SystemCoherent,
    SystemNonCoherent,
}

impl InstanceMemory {
    pub const fn word(self, address: u64) -> u32 {
        super::instance_word(address)
            | match self {
                Self::Framebuffer => 0,
                Self::SystemCoherent => 0x2000_0000,
                Self::SystemNonCoherent => 0x3000_0000,
            }
    }
}

/// The program and the memory that [`super::load_unsigned`] needs besides [`Inputs`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Program {
    /// Address of the program in the PMU address space. The caller has written and mapped it.
    address: u64,
    image_bytes: u32,
    loader: Loader,
    words: BootWords,
    pub instance_memory: InstanceMemory,
    /// Address of the page that system memory flushes use; stock writes it again at each reset.
    pub flush_page: u64,
}

impl Program {
    /// `record` is the layout record of the program (tag 0x12 in the bundle of the image).
    pub fn new(
        record: &[u8],
        address: u64,
        image_bytes: u32,
        instance_memory: InstanceMemory,
        flush_page: u64,
    ) -> Option<Self> {
        let loader = Loader::parse(record).ok()?;
        let program = Self {
            address,
            image_bytes,
            loader,
            words: boot_words(record)?,
            instance_memory,
            flush_page,
        };
        let entry = program
            .words
            .boot_vector
            .checked_sub(loader.bootloader_imem_offset)?;
        // The loader code is the first part of each known image; stock adds the word at +54.
        let offset = crate::le::get::u32(record, if record.get(8)? < &4 { 0x50 } else { 0x54 })?;
        let aligned = (address | flush_page | u64::from(loader.bootloader_imem_offset)) & 0xff == 0;
        (offset == 0
            && aligned
            && entry < loader.bootloader_size
            && u32::try_from(flush_page >> 8).is_ok()
            && program.transfer_base().is_some())
        .then_some(program)
    }

    /// The words that [`Inputs`] takes from the same record.
    pub const fn boot_words(&self) -> BootWords {
        self.words
    }

    /// The DMA adds the same offset to this base and to IMEM.
    fn transfer_base(&self) -> Option<u32> {
        let base = self
            .address
            .checked_sub(u64::from(self.loader.bootloader_imem_offset))?;
        u32::try_from(base >> 8).ok()
    }

    pub(super) fn fits(&self, hwcfg: u32) -> bool {
        self.loader.fits(
            self.image_bytes,
            wpr_blob::imem_bytes(hwcfg),
            wpr_blob::dmem_bytes(hwcfg),
            super::ARGUMENT_BYTES as u32,
        )
    }
}

fn read<S: Io>(io: &mut S, offset: u32) -> Result<u32, NvStatus> {
    read32_checked(&mut PortIo(io), offset)
}

/// `_nv052222rm`.
fn enabled<S: Io>(io: &mut S) -> Result<bool, NvStatus> {
    Ok(read(io, PMC_ENABLE)? & PMC_ENABLE_PMU != 0)
}

/// `_nv052193rm`.
pub(super) fn set_engine<S: Io>(io: &mut S, on: bool) -> Result<(), NvStatus> {
    io.read32(REG_1221FC)?;
    let value = read(io, PMC_ENABLE)? & !PMC_ENABLE_PMU;
    io.write32(PMC_ENABLE, value | if on { PMC_ENABLE_PMU } else { 0 })?;
    io.read32(PMC_ENABLE)?;
    Ok(())
}

/// `_nv028516rm` for the one GPU of the PMU: `_nv028519rm`.
fn stop_memory_requests<S: Io>(io: &mut S, program: &Program) -> Result<NvStatus, NvStatus> {
    if read(io, DEVINIT_STATE)? >> 1 & 1 == 0 {
        return Ok(NvStatus::OK);
    }
    // _nv041625rm reads the register and does not use the value.
    io.read32(FLUSH_PAGE)?;
    io.write32(FLUSH_PAGE, (program.flush_page >> 8) as u32)?;
    let mut timeout = io.timeout_start()?;
    io.write32(UNBIND_REQUEST, STOP_REQUEST)?;
    while read(io, UNBIND_REQUEST)? & STOP_DONE == 0 {
        let status = io.timeout_check(&mut timeout, STOP_CHECK_LINE)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
    Ok(NvStatus::OK)
}

/// `_nv052192rm(gpu, object, false)`.
pub(super) fn reset_release<S: Io>(io: &mut S, program: &Program) -> Result<NvStatus, NvStatus> {
    if !enabled(io)? {
        return Ok(NvStatus::OK);
    }
    io.write32(IRQMCLR, IRQMCLR_ALL)?;
    let status = stop_memory_requests(io, program)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    set_engine(io, false)?;
    let mut timeout = io.timeout_start()?;
    let mut last = NvStatus::OK;
    while enabled(io)? {
        if last == TIMEOUT {
            return Ok(TIMEOUT);
        }
        last = io.timeout_check(&mut timeout, DISABLE_CHECK_LINE)?;
    }
    Ok(NvStatus::OK)
}

/// `_nv052288rm` with Falcon+650 = 1: the wait, then the context switch interrupt is cleared.
pub(super) fn bind_wait<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    let status = context_wait(io)?;
    io.write32(IRQSCLR, IRQ_CONTEXT_SWITCH)?;
    Ok(status)
}

/// `_nv052282rm`. An expired time is the result even if the same pass sees the end of the bind.
fn context_wait<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    let mut timeout = io.timeout_start()?;
    loop {
        io.write32(ICD_CMD, ICD_READ_CONTEXT)?;
        let value = read(io, ICD_RDATA)?;
        match value >> 12 & 7 {
            2 => io.write32(CTXACK, 1)?,
            5 => io.write32(CTXACK, 2)?,
            _ => {}
        }
        let status = io.timeout_check(&mut timeout, BIND_CHECK_LINE)?;
        if status == TIMEOUT || value & 2 != 0 {
            return Ok(status);
        }
    }
}

/// `_nv052303rm` after a stop: the Falcon gives the address space back, so that the driver can
/// use the memory again.
pub fn unbind<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    let value = read(io, UNBIND_REQUEST)?;
    io.write32(UNBIND_REQUEST, value | 1)?;
    let status = bind_wait(io)?;
    if status == NvStatus::OK {
        io.write32(REG_10A050, 0)?;
    }
    Ok(status)
}

/// Switches the engine off and on. It then runs nothing and uses no memory.
pub fn reset<S: Io>(io: &mut S, program: &Program) -> Result<NvStatus, NvStatus> {
    let status = reset_release(io, program)?;
    if status == NvStatus::OK {
        set_engine(io, true)?;
    }
    Ok(status)
}

/// The block of `_nv051841rm` for a Falcon that is not light-secure: descriptor and loader code.
pub(super) fn load_boot_loader<S: Io>(
    io: &mut S,
    program: &Program,
    arguments: u32,
) -> Result<NvStatus, NvStatus> {
    let base = program.transfer_base().ok_or(INVALID_STATE)?;
    let mut descriptor = [0; wpr_blob::BOOT_DESCRIPTOR_BYTES];
    lsf_entry::loader_boot_descriptor(
        &program.loader,
        program.address,
        0,
        Some(arguments),
        &mut descriptor,
    )
    .map_err(|_| INVALID_STATE)?;
    let port = falcon_dmem::Port::plain(PMU_BASE);
    let status = falcon_dmem::write(&mut PortIo(io), port, 0, &descriptor)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    let status = wait_not_full(io)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    io.write32(DMATRFBASE, base)?;
    for block in (0..program.loader.bootloader_size).step_by(256) {
        let status = wait_not_full(io)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        let offset = program.loader.bootloader_imem_offset + block;
        io.write32(DMATRFMOFFS, offset)?;
        io.write32(DMATRFFBOFFS, offset)?;
        io.write32(DMATRFCMD, DMATRFCMD_IMEM_BLOCK)?;
    }
    Ok(NvStatus::OK)
}

/// `_nv028446rm(gpu, falcon, 0)`.
fn wait_not_full<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    wait_until(io, DMATRF_CHECK_LINE, |io| {
        Ok(read(io, DMATRFCMD)? & DMATRFCMD_FULL == 0)
    })
}

/// `_nv052255rm`.
pub(super) fn start_cpu<S: Io>(io: &mut S) -> Result<(), NvStatus> {
    io.write32(CPUCTL, 2)
}

pub(super) fn valid_inputs(inputs: &Inputs, program: &Program) -> bool {
    // PMU+2f8 is empty, and the GCX child makes no register access in the recorded start.
    !inputs.gcx
        && inputs.boot_vector == program.words.boot_vector
        && inputs.os_version == program.words.os_version
}
