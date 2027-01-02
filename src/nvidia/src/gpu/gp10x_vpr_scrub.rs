//! Release of the video protected region a Pascal VBIOS can leave locked at POST.
//!
//! A GTX 1080 Ti (GP102) comes out of POST with VPR over most of its framebuffer, and
//! index 4 and 5 of the WPR register report the same bounds. The signed scrubber
//! (`nvidia/<chip>/nvdec/scrubber.bin`) runs on the NVDEC falcon and releases it.
//!
//! Source: Linux v6.8 Nouveau (MIT), paths under drivers/gpu/drm/nouveau/nvkm:
//! subdev/fb/base.c:136-175 (when to scrub), subdev/fb/gp102.c:29-41 and :57-66,
//! falcon/fw.c:30-117, :167-186 and :205-296, falcon/gm200.c:69-112, :140-215, :217-246, :248-349,
//! falcon/base.c:174-209 and :242-252, engine/nvdec/gm107.c:24-33,
//! subdev/top/gk104.c:45-68 and :90, subdev/mc/nv04.c:33-46.
use super::registers::RegisterIo;
use crate::le;
use nv_rs_abi::NvStatus;

pub const VPR_INFO: u32 = 0x10_0cd0;
/// NVDEC in the engine-type field of the TOP table (top/gk104.c:90).
pub const TOP_NVDEC: u32 = 0x10;
const TOP: u32 = 0x2_2700;
const PMC_ENABLE: u32 = 0x200;
const BLOCK: usize = 0x100;

pub trait Io: RegisterIo {
    fn delay_us(&mut self, microseconds: u32);
    /// A delay of at least this long that gives up the CPU. `scrub` runs in a context that may
    /// sleep.
    fn sleep_ms(&mut self, milliseconds: u32);
    /// Monotonic elapsed-time source, in nanoseconds.
    fn monotonic_ns(&mut self) -> u64;
}

/// The halt wait of gm200_flcn_fw_boot is 2000 ms. The first millisecond is polled every 10 us
/// without sleeping, which covers a scrubber that halts promptly; the rest uses sleeping polls
/// bounded by elapsed time, since a sleep can take longer than requested.
const HALT_BUSY_POLLS: u32 = 100;
const HALT_TIMEOUT_NS: u64 = 2000 * 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Register(NvStatus),
    /// The file is not a heavy-secure image this loader can write through PIO.
    Image,
    /// The TOP table has no NVDEC with an address and a reset bit.
    NoEngine,
    Timeout,
    /// The scrubber halted with this value in mailbox 0 instead of 0.
    Mailbox(u32),
    StillLocked,
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Register(status)
    }
}

/// A failed scrubber run and whether NVDEC is confirmed stopped. Retirement is confirmed
/// after a completed boot (the falcon halted) or when a failed boot's cleanup reset was
/// written and the PMC enable reset bit reads back clear; it is unconfirmed when either
/// fails, because the falcon may still be running.
/// `nvdec_touched` is false when the run failed before booting or resetting NVDEC
/// (image parse, TOP-engine lookup, or a pre-scrub read); such a failure confirms only
/// that this call left NVDEC alone, not that an earlier attempt's falcon stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub error: Error,
    pub retirement_confirmed: bool,
    pub nvdec_touched: bool,
}

impl Failure {
    const fn confirmed(error: Error) -> Self {
        Self {
            error,
            retirement_confirmed: true,
            nvdec_touched: false,
        }
    }

    const fn after_boot(error: Error, retirement_confirmed: bool) -> Self {
        Self {
            error,
            retirement_confirmed,
            nvdec_touched: true,
        }
    }
}

/// Writes to VPR_INFO before a selector that never matches is an error. The bound mirrors
/// `_nv045156rm` (nvdec_hs_run.rs `vpr_index`), whose error type differs, so the loop is kept here.
const VPR_SELECT_TRIES: u32 = 8;

/// Selects VPR index `index` and returns the readback whose low two bits name it. A readback with
/// another selector is a stale read, so bit 4 of it is not an answer for `index`.
fn select_vpr<I: RegisterIo>(io: &mut I, index: u32) -> Result<u32, NvStatus> {
    for _ in 0..VPR_SELECT_TRIES {
        io.write32(VPR_INFO, index)?;
        let info = read_checked(io, VPR_INFO)?;
        if info & 3 == index {
            return Ok(info);
        }
    }
    Err(crate::rmapi::status::INVALID_STATE)
}

/// gp102_fb_vpr_scrub_required (fb/gp102.c:35-41). Unlike Nouveau, a readback that is a PRI
/// error word or all ones is an error: such a word can have bit 4 clear, which would read as
/// "not locked" and skip the scrubber (or pass the check after it).
pub fn scrub_required<I: RegisterIo>(io: &mut I) -> Result<bool, NvStatus> {
    let info = select_vpr(io, 2)?;
    Ok(info & 0x10 != 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub base: u32,
    /// Its bit in NV_PMC_ENABLE.
    pub reset: u32,
}

/// Address and reset bit of an engine type, as top/gk104.c:45-68 decodes the table.
pub fn top_engine<I: RegisterIo>(io: &mut I, kind: u32) -> Result<Option<Engine>, NvStatus> {
    let (mut base, mut reset, mut found) = (0, None, None);
    for index in 0..64 {
        let data = read_checked(io, TOP + index * 4)?;
        match data & 3 {
            0 => continue,
            1 => base = data & 0x00ff_f000,
            2 if data & 4 != 0 => reset = Some((data >> 9) & 31),
            2 => {}
            _ => found = Some((data & 0x7fff_fffc) >> 2),
        }
        if data & 0x8000_0000 == 0 {
            if found == Some(kind) {
                return Ok(reset.filter(|_| base != 0).map(|bit| Engine {
                    base,
                    reset: 1 << bit,
                }));
            }
            (base, reset, found) = (0, None, None);
        }
    }
    Ok(None)
}

/// A heavy-secure image without a boot loader, as nvkm_falcon_fw_ctor_hs reads it
/// (falcon/fw.c:205-296, the 0x10de container).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scrubber<'a> {
    image: &'a [u8],
    /// Production, then debug (nvkm_falcon_fw_sign, falcon/fw.c:167-186).
    signatures: [&'a [u8]; 2],
    patch: usize,
    /// Falcon address of the non-secure code; it is the first bytes of the image.
    pub plain_base: u32,
    plain_bytes: usize,
    /// Falcon address of the secure code and its place in the image.
    pub secure_base: u32,
    secure: (usize, usize),
    data: (usize, usize),
}

impl<'a> Scrubber<'a> {
    pub fn parse(blob: &'a [u8]) -> Option<Self> {
        let at = |offset: usize| le::get::u32(blob, offset);
        let range = |bytes: &'a [u8], offset: u32, size: u32| {
            bytes.get(offset as usize..(offset as usize).checked_add(size as usize)?)
        };
        if at(0)? != 0x10de {
            return None;
        }
        let header = at(12)? as usize;
        let image = range(blob, at(16)?, at(20)?)?;
        let field = |index: usize| at(header.checked_add(index * 4)?);
        let (debug, debug_size, production, size) = (field(0)?, field(1)?, field(2)?, field(3)?);
        let patch = at(field(4)? as usize)?;
        let select = at(field(5)? as usize)?;
        if size == 0 || size & 3 != 0 || debug_size != size || patch & 3 != 0 {
            return None;
        }
        range(image, patch, size)?;
        let load = field(6)? as usize;
        let entry = |index: usize| at(load.checked_add(index * 4)?);
        let (plain_base, plain_size, data_base, data_size, apps) = (
            entry(0)?,
            entry(1)?,
            entry(2)?,
            entry(3)?,
            entry(4)? as usize,
        );
        if apps == 0 || apps > 8 {
            return None;
        }
        let (secure_offset, secure_size) = (entry(5)?, entry(5 + apps)?);
        // nvkm_falcon_pio_wr (falcon/base.c:186) refuses code that is not whole 256-byte
        // blocks, and gm200_flcn_pio_dmem_wr data that is not whole words.
        let blocks = |size: u32| size != 0 && (size as usize).is_multiple_of(BLOCK);
        if !blocks(plain_size)
            || !blocks(secure_size)
            || !(plain_base as usize).is_multiple_of(BLOCK)
        {
            return None;
        }
        if data_size == 0 || data_size & 3 != 0 || data_base & 3 != 0 {
            return None;
        }
        // The image is written and patched a word at a time from this offset. Unaligned, a word
        // could straddle the end of the signature slot (`word` would index past it).
        if secure_offset & 3 != 0 {
            return None;
        }
        range(image, 0, plain_size)?;
        range(image, secure_offset, secure_size)?;
        range(image, data_base, data_size)?;
        let secure_base = secure_offset.checked_next_multiple_of(BLOCK as u32)?;
        // `write_code` ORs these addresses into the IMEM control word. A range must
        // fit the 24-bit IMEM address field (the HAL masks with 0x00ff_fffc), and a
        // base or byte of its range that shares a control bit aliases another block
        // or flips auto-increment / secure.
        if imem_range_invalid(plain_base, plain_size)
            || imem_range_invalid(secure_base, secure_size)
        {
            return None;
        }
        Some(Self {
            image,
            signatures: [
                range(blob, production.checked_add(select)?, size)?,
                range(blob, debug.checked_add(select)?, size)?,
            ],
            patch: patch as usize,
            plain_base,
            plain_bytes: plain_size as usize,
            secure_base,
            secure: (secure_offset as usize, secure_size as usize),
            data: (data_base as usize, data_size as usize),
        })
    }

    /// A word of the image with the chosen signature in place (nvkm_falcon_fw_patch,
    /// falcon/fw.c:30-64).
    fn word(&self, offset: usize, debug: bool) -> u32 {
        let signature = self.signatures[usize::from(debug)];
        match offset.checked_sub(self.patch) {
            Some(index) if index < signature.len() => le::idx::u32(signature, index),
            _ => le::idx::u32(self.image, offset),
        }
    }
}

fn read_checked<I: RegisterIo>(io: &mut I, register: u32) -> Result<u32, NvStatus> {
    super::gr_golden::checked_pri_status(io.read32(register)?)
        .ok_or(crate::rmapi::status::INVALID_STATE)
}

fn mask<I: RegisterIo>(io: &mut I, register: u32, bits: u32, value: u32) -> Result<(), NvStatus> {
    let previous = read_checked(io, register)?;
    io.write32(register, (previous & !bits) | (value & bits))
}

/// One check of the memory scrubbing wait (gm200_flcn_reset_wait_mem_scrubbing :140-152): once
/// `0x10c` bits 1-2 are clear, copies BOOT0 to `0x084` (gm200_flcn_enable) and returns true.
fn scrubbing_finished<I: RegisterIo>(io: &mut I, engine: Engine) -> Result<bool, NvStatus> {
    if read_checked(io, engine.base + 0x10c)? & 6 != 0 {
        return Ok(false);
    }
    let boot = read_checked(io, 0)?;
    io.write32(engine.base + 0x084, boot)?;
    Ok(true)
}

/// gm200_flcn_enable for a falcon reset through PMC (falcon/gm200.c:154-181,
/// nv04_mc_device_enable mc/nv04.c:39-46, gm200_flcn_reset_wait_mem_scrubbing :140-152).
fn enable<I: Io>(io: &mut I, engine: Engine) -> Result<(), Error> {
    mask(io, PMC_ENABLE, engine.reset, engine.reset)?;
    read_checked(io, PMC_ENABLE)?;
    mask(io, engine.base + 0x040, 0, 0)?;
    for _ in 0..1000 {
        if scrubbing_finished(io, engine)? {
            return Ok(());
        }
        io.delay_us(10);
    }
    // The final delay may cover the moment scrubbing completes; check once more
    // before reporting timeout.
    if scrubbing_finished(io, engine)? {
        return Ok(());
    }
    Err(Error::Timeout)
}

/// gm200_flcn_disable (falcon/gm200.c:183-215, nv04_mc_device_disable mc/nv04.c:33-37).
/// Attempts every step and reports the first error; the bool is whether the PMC enable
/// reset bit clear (the write that holds the falcon in reset) succeeded and read back
/// clear. A successful store alone does not prove the hold reached the PMC.
fn disable_steps<I: Io>(io: &mut I, engine: Engine) -> (Result<(), Error>, bool) {
    let interrupts = mask(io, engine.base + 0x048, 3, 0);
    let clear = io.write32(engine.base + 0x014, u32::MAX);
    let reset = mask(io, PMC_ENABLE, engine.reset, 0).and_then(|()| {
        let value = read_checked(io, PMC_ENABLE)?;
        if value & engine.reset != 0 {
            return Err(crate::rmapi::status::INVALID_STATE);
        }
        Ok(())
    });
    let reset_confirmed = reset.is_ok();
    (
        super::level_guard::first_error([interrupts, clear, reset]).map_err(Error::from),
        reset_confirmed,
    )
}

fn disable<I: Io>(io: &mut I, engine: Engine) -> Result<(), Error> {
    disable_steps(io, engine).0
}

/// Bits of the IMEM control word beside the address (gm200_flcn_pio_imem_wr_init,
/// falcon/gm200.c:97). `write_code` ORs the address with these.
const IMEM_AUTO_INC: u32 = 1 << 24;
const IMEM_SECURE: u32 = 1 << 28;
const IMEM_CTRL_MASK: u32 = IMEM_AUTO_INC | IMEM_SECURE;
/// Lowest control bit. The control bits are constant inside an aligned window of this size.
const IMEM_CTRL_SHIFT: u32 = IMEM_CTRL_MASK.trailing_zeros();
/// The IMEM address field ends below bit 24; the HAL masks addresses with `0x00ff_fffc`.
const IMEM_ADDR_LIMIT: u32 = 1 << 24;

/// True when `[base, base + size)` does not fit in the 24-bit IMEM address field,
/// contains an address that shares a bit with [`IMEM_CTRL_MASK`], or `base + size`
/// does not fit in `u32`.
fn imem_range_invalid(base: u32, size: u32) -> bool {
    let Some(end) = base.checked_add(size) else {
        return true;
    };
    if end > IMEM_ADDR_LIMIT {
        return true;
    }
    if end == base {
        return (base & IMEM_CTRL_MASK) != 0;
    }
    let last = end - 1;
    (base & IMEM_CTRL_MASK) != 0 || (base >> IMEM_CTRL_SHIFT) != (last >> IMEM_CTRL_SHIFT)
}

/// gm200_flcn_pio_imem_wr_init and _wr (falcon/gm200.c:97-112) under nvkm_falcon_pio_wr.
fn write_code<I: Io>(
    io: &mut I,
    engine: Engine,
    scrubber: &Scrubber<'_>,
    address: u32,
    secure: bool,
    (start, bytes): (usize, usize),
    debug: bool,
) -> Result<(), Error> {
    io.write32(
        engine.base + 0x180,
        (if secure { IMEM_SECURE } else { 0 }) | IMEM_AUTO_INC | address,
    )?;
    for (block, start) in (start..start + bytes).step_by(BLOCK).enumerate() {
        io.write32(engine.base + 0x188, (address >> 8) + block as u32)?;
        for offset in (start..start + BLOCK).step_by(4) {
            io.write32(engine.base + 0x184, scrubber.word(offset, debug))?;
        }
    }
    Ok(())
}

/// nvkm_falcon_fw_boot (falcon/fw.c:73-117) with gm200_flcn_fw: the falcon's fuse picks
/// the signature, then reset, PIO load without an instance block, and boot.
fn boot<I: Io>(io: &mut I, scrubber: &Scrubber<'_>, engine: Engine) -> Result<(), Error> {
    // gm200_flcn_fw_signature (falcon/gm200.c:330-349), debug register of gm107_nvdec_flcn.
    enable(io, engine)?;
    let debug = read_checked(io, engine.base + 0xd00)? & 0x0010_0000 != 0;
    // nvkm_falcon_reset (falcon/base.c:242-252).
    disable(io, engine)?;
    enable(io, engine)?;
    // gm200_flcn_fw_load (falcon/gm200.c:248-322).
    mask(io, engine.base + 0x624, 0x80, 0x80)?;
    io.write32(engine.base + 0x10c, 0)?;
    let plain = (0, scrubber.plain_bytes);
    write_code(
        io,
        engine,
        scrubber,
        scrubber.plain_base,
        false,
        plain,
        debug,
    )?;
    write_code(
        io,
        engine,
        scrubber,
        scrubber.secure_base,
        true,
        scrubber.secure,
        debug,
    )?;
    io.write32(engine.base + 0x1c0, 1 << 24)?;
    let (start, bytes) = scrubber.data;
    for offset in (start..start + bytes).step_by(4) {
        io.write32(engine.base + 0x1c4, scrubber.word(offset, debug))?;
    }
    // gm200_flcn_fw_boot (falcon/gm200.c:217-246) with mbox0_ok = 0 and no irqsclr.
    io.write32(engine.base + 0x040, 0xcafe_beef)?;
    io.write32(engine.base + 0x104, scrubber.plain_base)?;
    io.write32(engine.base + 0x100, 2)?;
    let start = io.monotonic_ns();
    let mut halted = false;
    let mut poll = 0;
    while io.monotonic_ns().wrapping_sub(start) < HALT_TIMEOUT_NS {
        if read_checked(io, engine.base + 0x100)? & 0x10 != 0 {
            halted = true;
            break;
        }
        if poll < HALT_BUSY_POLLS {
            io.delay_us(10);
            poll += 1;
        } else {
            io.sleep_ms(1);
        }
    }
    if !halted {
        halted = read_checked(io, engine.base + 0x100)? & 0x10 != 0;
    }
    let mailbox = read_checked(io, engine.base + 0x040)?;
    io.read32(engine.base + 0x044)?;
    if !halted {
        return Err(Error::Timeout);
    }
    if mailbox != 0 {
        return Err(Error::Mailbox(mailbox));
    }
    Ok(())
}

/// Confirms NVDEC retirement without running the scrubber again: puts the
/// engine into reset (checked) when VPR is already unlocked. Used by a retry
/// whose earlier scrub attempt was unconfirmed.
pub fn retire<I: Io>(io: &mut I) -> Result<(), Failure> {
    let engine = top_engine(io, TOP_NVDEC).map_err(|status| Failure {
        error: Error::Register(status),
        retirement_confirmed: false,
        nvdec_touched: false,
    })?;
    let Some(engine) = engine else {
        // TOP is fixed hardware state and the earlier scrub found NVDEC; a
        // missing record cannot confirm retirement, so preserve the obligation
        // without touching NVDEC in this call.
        return Err(Failure {
            error: Error::NoEngine,
            retirement_confirmed: false,
            nvdec_touched: false,
        });
    };
    let (result, reset_confirmed) = disable_steps(io, engine);
    result.map_err(|error| Failure::after_boot(error, reset_confirmed))
}

/// Runs the scrubber and checks that it released the region (fb/base.c:162-171). The
/// caller has seen `scrub_required`. After a completed run NVDEC is left enabled and halted, as
/// Nouveau leaves it. After a failed boot it is put back into reset, which Nouveau does not do
/// (nvkm_falcon_fw_boot only drops its claim): a scrubber that never halted, or halted with an
/// error, is not left out of reset in an unknown state. The boot error is what is reported.
pub fn scrub<I: Io>(io: &mut I, blob: &[u8]) -> Result<(), Failure> {
    let scrubber = Scrubber::parse(blob).ok_or(Failure::confirmed(Error::Image))?;
    let engine = top_engine(io, TOP_NVDEC)
        .map_err(|status| Failure::confirmed(Error::Register(status)))?
        .ok_or(Failure::confirmed(Error::NoEngine))?;
    let boot_result = boot(io, &scrubber, engine);
    let (reset_confirmed, reset_result) = if boot_result.is_err() {
        let (result, reset_confirmed) = disable_steps(io, engine);
        (reset_confirmed, result)
    } else {
        (true, Ok(()))
    };
    let retirement_confirmed = boot_result.is_ok() || reset_confirmed;
    if let Err(error) = super::level_guard::first_error([boot_result, reset_result]) {
        return Err(Failure::after_boot(error, retirement_confirmed));
    }
    let locked = scrub_required(io)
        .map_err(Error::Register)
        .map_err(|error| Failure::after_boot(error, true))?;
    if locked {
        return Err(Failure::after_boot(Error::StillLocked, true));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const NVDEC: u32 = 0x8_4000;

    /// A GP102-like device: NVDEC in TOP at 0x84000 with reset bit 15, a falcon that halts
    /// when started, and VPR that the scrubber releases.
    struct Device {
        writes: Vec<(u32, u32)>,
        pmc: u32,
        control_fault: Option<(u32, u32)>,
        control_fault_after_start: Option<(u32, u32)>,
        write_faults: Vec<(u32, NvStatus)>,
        write_faults_after_start: bool,
        pmc_locked_after_start: bool,
        vpr_index: u32,
        locked: bool,
        debug: bool,
        started: bool,
        halts: bool,
        releases: bool,
        mailbox: u32,
        /// What index 2 of `VPR_INFO` reads instead of the lock state: always, or once started.
        vpr_fault: Option<u32>,
        vpr_fault_after_start: Option<u32>,
        busy_us: u32,
        slept_ms: u32,
        sleep_tick_ms: u32,
        halt_after_ms: Option<u32>,
        /// Elapsed `busy_us` at which NVDEC memory scrubbing reports complete.
        scrub_ready_at_us: u32,
        top: [u32; 6],
    }

    impl Device {
        fn new() -> Self {
            Self {
                writes: Vec::new(),
                pmc: 0x4000_2121,
                control_fault: None,
                control_fault_after_start: None,
                write_faults: Vec::new(),
                write_faults_after_start: false,
                pmc_locked_after_start: false,
                vpr_index: 0,
                locked: true,
                debug: false,
                started: false,
                halts: true,
                releases: true,
                mailbox: 0,
                vpr_fault: None,
                vpr_fault_after_start: None,
                busy_us: 0,
                slept_ms: 0,
                sleep_tick_ms: 1,
                halt_after_ms: None,
                scrub_ready_at_us: 0,
                top: [
                    // GR: type 0, a chain of three entries.
                    0x8000_0003,
                    0x8040_9001,
                    0x0000_1836,
                    // NVDEC: type 0x10, address 0x84000, reset bit 15.
                    0x8000_0043,
                    0x8008_4001,
                    0x0020_1e16,
                ],
            }
        }
    }

    impl RegisterIo for Device {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((register, word)) = self.control_fault {
                if offset == register {
                    return Ok(word);
                }
            }
            if let Some((register, word)) = self.control_fault_after_start {
                if self.started && offset == register {
                    return Ok(word);
                }
            }
            Ok(match offset {
                0 => 0x1320_00a1,
                PMC_ENABLE => self.pmc,
                VPR_INFO if self.vpr_index == 2 => self
                    .vpr_fault
                    .or(self.vpr_fault_after_start.filter(|_| self.started))
                    .unwrap_or(0x2a | (u32::from(self.locked) << 4)),
                VPR_INFO => self.vpr_index,
                0x2_2700..0x2_2800 => *self.top.get(((offset - TOP) / 4) as usize).unwrap_or(&0),
                o if o == NVDEC + 0xd00 => u32::from(self.debug) << 20,
                o if o == NVDEC + 0x100 => u32::from(self.started && self.halts) << 4,
                o if o == NVDEC + 0x10c => {
                    if self.busy_us >= self.scrub_ready_at_us {
                        0
                    } else {
                        6
                    }
                }
                o if o == NVDEC + 0x040 && self.started => self.mailbox,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            if !self.write_faults_after_start || self.started {
                if let Some((_, status)) = self.write_faults.iter().find(|(reg, _)| *reg == offset)
                {
                    return Err(*status);
                }
            }
            match offset {
                PMC_ENABLE if !(self.pmc_locked_after_start && self.started) => self.pmc = value,
                PMC_ENABLE => {}
                VPR_INFO => self.vpr_index = value & 3,
                o if o == NVDEC + 0x100 && value == 2 => {
                    self.started = true;
                    if self.halts && self.releases {
                        self.locked = false;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    impl Io for Device {
        fn monotonic_ns(&mut self) -> u64 {
            u64::from(self.busy_us) * 1000 + u64::from(self.slept_ms) * 1_000_000
        }
        fn delay_us(&mut self, microseconds: u32) {
            self.busy_us += microseconds;
        }
        fn sleep_ms(&mut self, milliseconds: u32) {
            self.slept_ms += milliseconds.max(self.sleep_tick_ms);
            if self
                .halt_after_ms
                .is_some_and(|end| self.busy_us / 1000 + self.slept_ms >= end)
            {
                self.halts = true;
                if self.releases {
                    self.locked = false;
                }
            }
        }
    }

    /// The layout of the linux-firmware file: container header, heavy-secure header at
    /// 0x100, image at 0x200 (256 bytes of plain code, `secure` bytes of secure code, then
    /// 256 bytes of data that start with the signature slot).
    fn blob(secure: u32) -> Vec<u8> {
        let image_bytes = 0x100 + secure + 0x100;
        let mut blob = std::vec![0u8; 0x200 + image_bytes as usize];
        let mut put = |offset: usize, value: u32| {
            blob[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        for (index, value) in [0x10de, 1, 0x200 + image_bytes, 0x100, 0x200, image_bytes]
            .into_iter()
            .enumerate()
        {
            put(index * 4, value);
        }
        // debug signature, production signature, patch location, patch selector, load header.
        for (index, value) in [0x120, 0x10, 0x130, 0x10, 0x140, 0x144, 0x148, 0x24]
            .into_iter()
            .enumerate()
        {
            put(0x100 + index * 4, value);
        }
        put(0x140, 0x100 + secure);
        put(0x144, 0);
        for (index, value) in [0, 0x100, 0x100 + secure, 0x100, 1, 0x100, secure]
            .into_iter()
            .enumerate()
        {
            put(0x148 + index * 4, value);
        }
        for index in 0..4 {
            put(0x120 + index * 4, 0xdddd_0000 + index as u32);
            put(0x130 + index * 4, 0xaaaa_0000 + index as u32);
        }
        for offset in (0..image_bytes as usize).step_by(4) {
            put(0x200 + offset, 0x1000_0000 + offset as u32);
        }
        blob
    }

    /// [`blob`] with the falcon plain base and the secure-code offset chosen by the
    /// caller. The image is only as long as those ranges and its bytes stay zero:
    /// `parse` checks bounds, not contents.
    fn code_image(plain_base: u32, secure_offset: u32) -> Vec<u8> {
        let secure_size = 0x100u32;
        let plain_size = 0x100u32;
        let data_base = 0x100u32;
        let data_size = 0x100u32;
        let image_bytes = (secure_offset + secure_size)
            .max(data_base + data_size)
            .max(plain_size);
        let mut out = std::vec![0u8; 0x200 + image_bytes as usize];
        let mut put = |offset: usize, value: u32| {
            out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        for (index, value) in [0x10de, 1, 0x200 + image_bytes, 0x100, 0x200, image_bytes]
            .into_iter()
            .enumerate()
        {
            put(index * 4, value);
        }
        for (index, value) in [0x120, 0x10, 0x130, 0x10, 0x140, 0x144, 0x148, 0x24]
            .into_iter()
            .enumerate()
        {
            put(0x100 + index * 4, value);
        }
        put(0x140, data_base);
        put(0x144, 0);
        for (index, value) in [
            plain_base,
            plain_size,
            data_base,
            data_size,
            1,
            secure_offset,
            secure_size,
        ]
        .into_iter()
        .enumerate()
        {
            put(0x148 + index * 4, value);
        }
        for index in 0..4 {
            put(0x120 + index * 4, 0xdddd_0000 + index as u32);
            put(0x130 + index * 4, 0xaaaa_0000 + index as u32);
        }
        out
    }

    fn confirmed(error: Error) -> Result<(), Failure> {
        Err(Failure {
            error,
            retirement_confirmed: true,
            nvdec_touched: true,
        })
    }

    fn unconfirmed(error: Error) -> Result<(), Failure> {
        Err(Failure {
            error,
            retirement_confirmed: false,
            nvdec_touched: true,
        })
    }

    fn preboot_confirmed(error: Error) -> Result<(), Failure> {
        Err(Failure {
            error,
            retirement_confirmed: true,
            nvdec_touched: false,
        })
    }

    #[test]
    fn scrub_is_required_only_while_index_two_has_bit_four() {
        let mut device = Device::new();
        assert_eq!(scrub_required(&mut device), Ok(true));
        assert_eq!(device.writes, [(VPR_INFO, 2)]);
        device.locked = false;
        assert_eq!(scrub_required(&mut device), Ok(false));
    }

    /// A readback whose selector never matches index 2 is a stale read; its bit 4 belongs to
    /// another word, so the check reports an error instead of trusting it.
    #[test]
    fn scrub_required_refuses_a_stale_selector() {
        let mut device = Device::new();
        device.vpr_fault = Some(0x061b_f000);
        assert_eq!(
            scrub_required(&mut device),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        assert_eq!(device.writes, [(VPR_INFO, 2); VPR_SELECT_TRIES as usize]);
    }

    /// A PRI error word or a dead bus is not an answer, whatever its bit 4 says.
    #[test]
    fn scrub_required_refuses_a_failed_readback() {
        for word in [0xbadf_1100, 0xbad0_0200, 0xbadf_5040, u32::MAX] {
            let mut device = Device::new();
            device.vpr_fault = Some(word);
            assert_eq!(
                scrub_required(&mut device),
                Err(crate::rmapi::status::INVALID_STATE),
                "{word:#x}"
            );
        }
        // The check after a scrubber run reports the same thing instead of success.
        let mut device = Device::new();
        device.vpr_fault_after_start = Some(0xbadf_1100);
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            confirmed(Error::Register(crate::rmapi::status::INVALID_STATE))
        );
    }

    #[test]
    fn scrub_refuses_a_failed_mailbox0_readback() {
        for word in [0xbadf_1100, u32::MAX] {
            let mut device = Device::new();
            device.control_fault_after_start = Some((NVDEC + 0x040, word));
            assert_eq!(
                scrub(&mut device, &blob(0x100)),
                confirmed(Error::Register(crate::rmapi::status::INVALID_STATE)),
                "{word:#x}"
            );
            assert_falcon_back_in_reset(&device);
        }
    }

    #[test]
    fn scrub_refuses_a_failed_debug_fuse_readback() {
        for word in [0xbadf_1100, u32::MAX] {
            let mut device = Device::new();
            device.control_fault = Some((NVDEC + 0xd00, word));
            assert_eq!(
                scrub(&mut device, &blob(0x100)),
                confirmed(Error::Register(crate::rmapi::status::INVALID_STATE)),
                "{word:#x}"
            );
            assert!(!device.started);
            assert_falcon_back_in_reset(&device);
        }
    }

    #[test]
    fn scrub_refuses_a_failed_boot0_readback() {
        for word in [0xbadf_1100, u32::MAX] {
            let mut device = Device::new();
            device.control_fault = Some((0, word));
            assert_eq!(
                scrub(&mut device, &blob(0x100)),
                confirmed(Error::Register(crate::rmapi::status::INVALID_STATE)),
                "{word:#x}"
            );
            assert!(!device.started);
            assert!(!device
                .writes
                .iter()
                .any(|(offset, _)| *offset == NVDEC + 0x084));
            assert_falcon_back_in_reset(&device);
        }
    }

    #[test]
    fn retire_with_a_failed_top_readback_reports_untouched_unconfirmed() {
        for word in [u32::MAX, 0xbadf_1100] {
            let mut device = Device::new();
            device.control_fault = Some((TOP, word));
            assert_eq!(
                retire(&mut device),
                Err(Failure {
                    error: Error::Register(crate::rmapi::status::INVALID_STATE),
                    retirement_confirmed: false,
                    nvdec_touched: false,
                }),
                "{word:#x}"
            );
            assert!(device.writes.is_empty());
        }
    }

    #[test]
    fn retire_without_an_nvdec_record_reports_untouched_unconfirmed() {
        let mut device = Device::new();
        device.top[5] = 0x0020_0012;
        assert_eq!(
            retire(&mut device),
            Err(Failure {
                error: Error::NoEngine,
                retirement_confirmed: false,
                nvdec_touched: false,
            })
        );
        assert!(device.writes.is_empty());
    }

    #[test]
    fn scrub_refuses_failed_control_readbacks() {
        for register in [NVDEC + 0x10c, PMC_ENABLE, NVDEC + 0x100] {
            for word in [0xbad0_0200, u32::MAX] {
                let mut device = Device::new();
                device.control_fault = Some((register, word));
                let error = Error::Register(crate::rmapi::status::INVALID_STATE);
                let expected = if register == PMC_ENABLE {
                    // The PMC reset state cannot be read or written, so retirement
                    // cannot be confirmed.
                    unconfirmed(error)
                } else {
                    confirmed(error)
                };
                assert_eq!(
                    scrub(&mut device, &blob(0x100)),
                    expected,
                    "register {register:#x}, word {word:#x}"
                );
                if register == PMC_ENABLE {
                    assert!(!device
                        .writes
                        .iter()
                        .any(|(offset, _)| *offset == PMC_ENABLE));
                } else {
                    assert_falcon_back_in_reset(&device);
                }
            }
        }
    }

    #[test]
    fn top_table_gives_the_engine_address_and_reset_bit() {
        let mut device = Device::new();
        assert_eq!(
            top_engine(&mut device, TOP_NVDEC),
            Ok(Some(Engine {
                base: NVDEC,
                reset: 1 << 15
            }))
        );
        assert_eq!(top_engine(&mut device, 0x0d), Ok(None));
        // An engine without a reset bit is not one this loader can reset.
        device.top[5] = 0x0020_0012;
        assert_eq!(top_engine(&mut device, TOP_NVDEC), Ok(None));
        assert_eq!(
            scrub(&mut device, &blob(0x200)),
            preboot_confirmed(Error::NoEngine)
        );
        assert!(device.writes.is_empty());
    }

    /// A TOP entry that reads back as a PRI error or all ones is refused as a
    /// failed readback rather than decoded as an engine type.
    #[test]
    fn top_table_refuses_a_failed_readback() {
        for word in [u32::MAX, 0xbadf_1100] {
            let mut device = Device::new();
            device.control_fault = Some((TOP, word));
            assert_eq!(
                top_engine(&mut device, TOP_NVDEC),
                Err(crate::rmapi::status::INVALID_STATE),
                "{word:#x}"
            );
        }
    }

    #[test]
    fn image_is_read_as_the_heavy_secure_container() {
        let blob = blob(0x200);
        let scrubber = Scrubber::parse(&blob).unwrap();
        assert_eq!((scrubber.plain_base, scrubber.plain_bytes), (0, 0x100));
        assert_eq!(
            (scrubber.secure_base, scrubber.secure),
            (0x100, (0x100, 0x200))
        );
        assert_eq!((scrubber.data, scrubber.patch), ((0x300, 0x100), 0x300));
        // Outside the signature slot the image is unchanged; inside it the fuse chooses.
        assert_eq!(scrubber.word(0x2fc, false), 0x1000_02fc);
        assert_eq!(scrubber.word(0x300, false), 0xaaaa_0000);
        assert_eq!(scrubber.word(0x30c, true), 0xdddd_0003);
        assert_eq!(scrubber.word(0x310, true), 0x1000_0310);

        let mut wrong = blob.clone();
        wrong[0] = 0xdf;
        assert_eq!(Scrubber::parse(&wrong), None);
        assert_eq!(Scrubber::parse(&blob[..blob.len() - 4]), None);
        // Code that is not whole 256-byte blocks is refused, as nvkm_falcon_pio_wr does.
        let mut partial = blob.clone();
        partial[0x148 + 6 * 4..][..4].copy_from_slice(&0x1f0u32.to_le_bytes());
        assert_eq!(Scrubber::parse(&partial), None);
    }

    /// Secure code that does not start on a word is refused: its words would not line up with
    /// the signature slot, and the last one could reach past the slot's end.
    #[test]
    fn unaligned_secure_code_offset_is_refused() {
        let aligned = blob(0x200);
        assert!(Scrubber::parse(&aligned).is_some());
        for offset in [0xfdu32, 0xfe, 0xff] {
            let mut blob = aligned.clone();
            blob[0x148 + 5 * 4..][..4].copy_from_slice(&offset.to_le_bytes());
            assert_eq!(Scrubber::parse(&blob), None, "{offset:#x}");
        }
        // The same image with the offset moved by a whole word still parses.
        let mut blob = aligned.clone();
        blob[0x148 + 5 * 4..][..4].copy_from_slice(&0xfcu32.to_le_bytes());
        assert!(Scrubber::parse(&blob).is_some());
    }

    /// Bit 24 and bit 28 of an IMEM address are the control word `write_code` ORs in.
    /// A base that has either, or a range that reaches one, is refused. Fixture
    /// addresses that are only 256-byte aligned still parse.
    #[test]
    fn code_address_overlapping_imem_control_bits_is_refused() {
        assert!(Scrubber::parse(&blob(0x200)).is_some());
        assert!(Scrubber::parse(&code_image(0, 0x100)).is_some());
        // Last whole block before bit 24. The block itself does not collide.
        assert!(Scrubber::parse(&code_image(0x00ff_ff00, 0x100)).is_some());
        // The secure code can end on the same final block after rounding up.
        assert!(Scrubber::parse(&code_image(0, 0x00ff_fe00)).is_some());

        assert!(Scrubber::parse(&code_image(0x0100_0000, 0x100)).is_none());
        // Addresses above bit 24 without a control bit do not fit either field.
        assert!(Scrubber::parse(&code_image(0x0200_0000, 0x100)).is_none());
        assert!(Scrubber::parse(&code_image(0, 0x0200_0000)).is_none());

        let mut crossing = code_image(0x00ff_ff00, 0x100);
        crossing[0x14c..0x150].copy_from_slice(&0x200u32.to_le_bytes());
        assert!(Scrubber::parse(&crossing).is_none());

        // `secure_base` is this offset rounded up to a block, so bit 28 is set.
        assert!(Scrubber::parse(&code_image(0, 0x1000_0000)).is_none());
    }

    #[test]
    fn scrub_follows_the_nouveau_boot_sequence() {
        let mut device = Device::new();
        assert_eq!(scrub(&mut device, &blob(0x200)), Ok(()));
        let writes = core::mem::take(&mut device.writes);
        let enable = [
            (PMC_ENABLE, 0x4000_a121),
            (NVDEC + 0x040, 0),
            (NVDEC + 0x084, 0x1320_00a1),
        ];
        let mut expected = Vec::new();
        expected.extend(enable);
        expected.extend([
            (NVDEC + 0x048, 0),
            (NVDEC + 0x014, u32::MAX),
            (PMC_ENABLE, 0x4000_2121),
        ]);
        expected.extend(enable);
        expected.extend([(NVDEC + 0x624, 0x80), (NVDEC + 0x10c, 0)]);
        expected.extend([(NVDEC + 0x180, 0x0100_0000), (NVDEC + 0x188, 0)]);
        expected.extend(
            (0..0x100)
                .step_by(4)
                .map(|o| (NVDEC + 0x184, 0x1000_0000 + o)),
        );
        expected.push((NVDEC + 0x180, 0x1100_0100));
        for block in 0..2 {
            expected.push((NVDEC + 0x188, 1 + block));
            let start = 0x100 + block * 0x100;
            expected.extend(
                (start..start + 0x100)
                    .step_by(4)
                    .map(|o| (NVDEC + 0x184, 0x1000_0000 + o)),
            );
        }
        expected.push((NVDEC + 0x1c0, 0x0100_0000));
        expected.extend((0..4).map(|index| (NVDEC + 0x1c4, 0xaaaa_0000 + index)));
        expected.extend(
            (0x310..0x400)
                .step_by(4)
                .map(|o| (NVDEC + 0x1c4, 0x1000_0000 + o)),
        );
        expected.extend([
            (NVDEC + 0x040, 0xcafe_beef),
            (NVDEC + 0x104, 0),
            (NVDEC + 0x100, 2),
            (VPR_INFO, 2),
        ]);
        assert_eq!(writes, expected);
        // NVDEC stays enabled, as after nvkm_falcon_fw_boot.
        assert_eq!(device.pmc, 0x4000_a121);
    }

    #[test]
    fn disable_attempts_all_steps_and_returns_first_error() {
        use crate::rmapi::status::{INVALID_ARGUMENT, INVALID_STATE};
        for first in [NVDEC + 0x048, NVDEC + 0x014] {
            let mut device = Device::new();
            let engine = top_engine(&mut device, TOP_NVDEC).unwrap().unwrap();
            device.pmc |= engine.reset;
            device.write_faults.push((first, INVALID_ARGUMENT));
            device.write_faults.push((NVDEC + 0x014, INVALID_STATE));
            assert_eq!(
                disable(&mut device, engine),
                Err(Error::Register(INVALID_ARGUMENT))
            );
            assert_falcon_back_in_reset(&device);
        }
    }

    #[test]
    fn scrub_preserves_boot_error_when_reset_fails() {
        let mut device = Device::new();
        device.mailbox = 0x1d;
        device
            .write_faults
            .push((NVDEC + 0x014, crate::rmapi::status::INVALID_STATE));
        device.write_faults_after_start = true;
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            confirmed(Error::Mailbox(0x1d))
        );
        assert_falcon_back_in_reset(&device);
    }

    /// A failed boot whose cleanup PMC reset write also fails leaves NVDEC's
    /// retirement unconfirmed: the caller must not treat this error as proof
    /// the falcon stopped.
    #[test]
    fn scrub_reports_unconfirmed_retirement_when_cleanup_reset_write_fails() {
        let mut device = Device::new();
        device.mailbox = 0x1d;
        device
            .write_faults
            .push((PMC_ENABLE, crate::rmapi::status::INVALID_STATE));
        device.write_faults_after_start = true;
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            unconfirmed(Error::Mailbox(0x1d))
        );
        assert_ne!(
            device.pmc & (1 << 15),
            0,
            "the PMC reset bit was not cleared"
        );
    }

    #[test]
    fn scrub_reports_unconfirmed_retirement_when_cleanup_reset_readback_stays_set() {
        let mut device = Device::new();
        device.mailbox = 0x1d;
        device.pmc_locked_after_start = true;
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            unconfirmed(Error::Mailbox(0x1d))
        );
        assert_ne!(
            device.pmc & (1 << 15),
            0,
            "the PMC reset hold still reads set, so NVDEC is not confirmed in reset"
        );
    }

    #[test]
    fn scrub_reports_reset_failure_during_boot() {
        let mut device = Device::new();
        device
            .write_faults
            .push((NVDEC + 0x014, crate::rmapi::status::INVALID_STATE));
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            confirmed(Error::Register(crate::rmapi::status::INVALID_STATE))
        );
        assert!(!device.started);
        assert_falcon_back_in_reset(&device);
    }

    #[test]
    fn debug_fuse_selects_the_debug_signature() {
        let mut device = Device::new();
        device.debug = true;
        assert_eq!(scrub(&mut device, &blob(0x100)), Ok(()));
        let data: Vec<u32> = device
            .writes
            .iter()
            .filter(|(register, _)| *register == NVDEC + 0x1c4)
            .map(|(_, value)| *value)
            .take(5)
            .collect();
        assert_eq!(
            data,
            [
                0xdddd_0000,
                0xdddd_0001,
                0xdddd_0002,
                0xdddd_0003,
                0x1000_0210
            ]
        );
    }

    #[test]
    fn enable_accepts_scrub_completion_during_final_delay() {
        for ready_at in [0, 9_990, 9_991, 10_000] {
            let mut device = Device::new();
            device.scrub_ready_at_us = ready_at;
            assert_eq!(
                enable(
                    &mut device,
                    Engine {
                        base: NVDEC,
                        reset: 1 << 15,
                    }
                ),
                Ok(()),
                "ready_at={ready_at}"
            );
            assert!(
                device
                    .writes
                    .iter()
                    .any(|(offset, value)| *offset == NVDEC + 0x084 && *value == 0x1320_00a1),
                "ready_at={ready_at}: {:#x?}",
                device.writes
            );
        }
        let mut device = Device::new();
        device.scrub_ready_at_us = 10_001;
        assert_eq!(
            enable(
                &mut device,
                Engine {
                    base: NVDEC,
                    reset: 1 << 15,
                }
            ),
            Err(Error::Timeout)
        );
    }

    #[test]
    fn failures_are_reported_and_nothing_is_written_for_a_bad_image() {
        let mut device = Device::new();
        assert_eq!(
            scrub(&mut device, &[0u8; 64]),
            preboot_confirmed(Error::Image)
        );
        assert!(device.writes.is_empty());

        device.mailbox = 0x1d;
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            confirmed(Error::Mailbox(0x1d))
        );
        assert_falcon_back_in_reset(&device);

        let mut device = Device::new();
        device.releases = false;
        assert_eq!(
            scrub(&mut device, &blob(0x100)),
            confirmed(Error::StillLocked)
        );

        let mut device = Device::new();
        device.halts = false;
        assert_eq!(scrub(&mut device, &blob(0x100)), confirmed(Error::Timeout));
        assert_falcon_back_in_reset(&device);
    }

    /// A scrubber that halts at once is never slept on. One that never halts is busy-polled for
    /// a millisecond and then slept on for the rest of the two seconds.
    #[test]
    fn halt_wait_sleeps_after_the_first_millisecond() {
        let mut device = Device::new();
        assert_eq!(scrub(&mut device, &blob(0x100)), Ok(()));
        assert_eq!((device.busy_us, device.slept_ms), (0, 0));

        let mut device = Device::new();
        device.halts = false;
        assert_eq!(scrub(&mut device, &blob(0x100)), confirmed(Error::Timeout));
        assert_eq!((device.busy_us, device.slept_ms), (1000, 1999));
    }

    #[test]
    fn halt_wait_uses_elapsed_time() {
        let mut device = Device::new();
        device.halts = false;
        device.sleep_tick_ms = 4;
        assert_eq!(scrub(&mut device, &blob(0x100)), confirmed(Error::Timeout));
        assert_eq!(device.busy_us, 1000);
        assert_eq!(device.slept_ms, 2000);
        assert_falcon_back_in_reset(&device);
    }

    #[test]
    fn halt_wait_accepts_halt_during_final_sleep() {
        for tick in [1, 4] {
            let mut device = Device::new();
            device.halts = false;
            device.sleep_tick_ms = tick;
            device.halt_after_ms = Some(2000);
            assert_eq!(scrub(&mut device, &blob(0x100)), Ok(()));
            assert_eq!(device.busy_us, 1000);
            assert_eq!(device.slept_ms, 1999u32.next_multiple_of(tick));
        }
    }

    /// The gm200_flcn_disable sequence ends the write log and NVDEC's PMC bit is clear.
    fn assert_falcon_back_in_reset(device: &Device) {
        assert_eq!(
            device.writes[device.writes.len() - 3..],
            [
                (NVDEC + 0x048, 0),
                (NVDEC + 0x014, u32::MAX),
                (PMC_ENABLE, 0x4000_2121),
            ]
        );
        assert_eq!(device.pmc & (1 << 15), 0);
    }
}
