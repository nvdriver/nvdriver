//! Interpreter for the DisplayPort scripts of a Pascal (GP10x) board VBIOS.
//!
//! `[S]` (580.178.04) Stock brings a dark DP link up with scripts from the board's ROM, run by
//! its script interpreter `_nv013060rm`: a "before training" and an "after training" script, one
//! script per link rate, spread on / off, a "link disable" script (DP info table output record,
//! `gp10x_dp_drive`) and the supervisor-2 clock script (display script table, BIT token `'U'`).
//! They hold the pad, PLL and lane values of the board, which is why nothing of the kind is a
//! literal here.
//!
//! `[S]` Semantics kept from `_nv013060rm`: an "exec" flag starts true, conditions clear it, and
//! while it is false register, DPCD, delay and call ops are skipped but still decoded.
//! Register operands are relocated by `_nv024025rm`: bit 31 adds `head * 0x800`, bit 30 the
//! assigned SOR `* 0x800`, bit 29 `0x80` for link B, and the result keeps bits 23:0.
//!
//! Only the opcodes seen in GP104 DP scripts are known. [`check`] walks a script and all it
//! calls before anything is written, so an unknown opcode or an address outside the display and
//! PMGR blocks refuses the script instead of stopping half way through a power sequence.
//!
//! Two deliberate differences from stock:
//! - op `0x52` (VGA CRTC scratch bits that tell the VBIOS which link is lit) is decoded and
//!   skipped: nothing here runs VBIOS code afterwards, and VGA I/O is not mapped.
//! - the timed condition `0x56` waits at most [`TIMED_CONDITION_MAX_US`] and then fails the
//!   script; stock waits up to 25.5 s and goes on with exec false.

use crate::gpu::dp_link_train::DpcdAux;
use crate::gpu::gp10x_dp_drive::hashes_match;
use crate::gpu::registers::RegisterIo;
use crate::gpu::rom_bit::{find_bit_token, BitTokenId};
use crate::le;
use crate::rmapi::status::NOT_SUPPORTED;
use nv_rs_abi::NvStatus;

/// Longest wait of a timed condition before the script fails.
pub const TIMED_CONDITION_MAX_US: u32 = 500_000;
/// Step of that wait: stock polls its first ten steps 1 ms apart.
const TIMED_CONDITION_STEP_US: u32 = 1_000;
/// Ops decoded in one script with everything it calls, and calls in flight. The longest GP104
/// script decodes 60 ops, two calls deep.
const MAX_OPS: u32 = 512;
const MAX_DEPTH: usize = 4;

/// The condition table pointer in BIT token `'I'`.
const CONDITION_TABLE_PTR: usize = 6;
const CONDITION_ENTRY_LEN: usize = 12;

const RELOC_HEAD: u32 = 1 << 31;
const RELOC_SOR: u32 = 1 << 30;
const RELOC_LINK: u32 = 1 << 29;
const RELOC_ADDRESS: u32 = 0x00ff_ffff;

/// Why a script was refused or stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptError {
    /// A script, table or pointer leaves the ROM image, or a table is missing.
    Bounds,
    /// An opcode this interpreter does not know.
    Opcode(u8),
    /// A DP condition with side effects this interpreter does not know (`0x3a`: 1, 2, 7).
    DpCondition(u8),
    /// A register outside the blocks DP scripts may touch.
    Address(u32),
    /// More ops or nested calls than any known script has.
    TooLong,
    /// A timed condition did not come true.
    Timeout(u8),
    Hw(NvStatus),
}

impl From<NvStatus> for ScriptError {
    fn from(s: NvStatus) -> Self {
        Self::Hw(s)
    }
}

/// What a script does its work on.
pub trait ScriptIo: RegisterIo + DpcdAux {
    fn script_delay_us(&mut self, us: u32);
}

/// The head, SOR and link a script is run for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub head: u32,
    /// The assigned SOR, not the DCB output resource.
    pub sor: u32,
    pub link_b: bool,
    /// The output is an internal panel (eDP).
    pub internal: bool,
}

impl Target {
    /// `[S]` `_nv024025rm`.
    pub const fn relocate(&self, operand: u32) -> u32 {
        let mut reg = operand;
        if operand & RELOC_HEAD != 0 {
            reg = reg.wrapping_add(self.head * 0x800);
        }
        if operand & RELOC_SOR != 0 {
            reg = reg.wrapping_add(self.sor * 0x800);
        }
        if operand & RELOC_LINK != 0 && self.link_b {
            reg = reg.wrapping_add(0x80);
        }
        reg & RELOC_ADDRESS
    }

    /// Relocates `operand` and refuses anything but word-aligned PDISP (`0x610000..0x620000`)
    /// and PMGR (`0xd000..0xf000`) registers.
    fn register(&self, operand: u32) -> Result<u32, ScriptError> {
        let reg = self.relocate(operand);
        let known = matches!(reg, 0x0061_0000..=0x0061_ffff | 0xd000..=0xefff);
        if known && reg & 3 == 0 {
            Ok(reg)
        } else {
            Err(ScriptError::Address(reg))
        }
    }
}

/// One decoded op. Offsets are ROM offsets of the op's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Done,
    /// `0x72`: exec true.
    Resume,
    /// `0x38`: exec inverted.
    Not,
    Call(usize),
    Write {
        reg: u32,
        value: u32,
    },
    /// `reg = (reg & and) | or` (`0x6e`, and-not `0x47`, or `0x48`).
    Rmw {
        reg: u32,
        and: u32,
        or: u32,
    },
    /// `count` words at `data` to consecutive registers.
    Sequence {
        reg: u32,
        count: u32,
        data: usize,
    },
    /// `dst = (dst & keep) | ((shift(src) & mask) ^ xor)`, a negative shift is to the left.
    Copy {
        src: u32,
        shift: i8,
        mask: u32,
        xor: u32,
        dst: u32,
        keep: u32,
    },
    DelayUs(u32),
    Condition(u8),
    /// `0x56`: condition, retries in stock's 100 ms units.
    TimedCondition(u8, u8),
    /// `0x3a`: condition, bytes of the block it guards.
    DpCondition(u8, usize),
    /// `count` `(and, or)` byte pairs at `data` for consecutive DPCD bytes.
    Dpcd {
        addr: u32,
        count: u32,
        data: usize,
    },
    /// `0x52`, not carried out (see the module docs).
    VgaScratch,
}

fn rd8(rom: &[u8], off: usize) -> Result<u8, ScriptError> {
    rom.get(off).copied().ok_or(ScriptError::Bounds)
}

fn rd16(rom: &[u8], off: usize) -> Result<usize, ScriptError> {
    match le::get::u16(rom, off) {
        Some(v) => Ok(usize::from(v)),
        None => Err(ScriptError::Bounds),
    }
}

fn rd32(rom: &[u8], off: usize) -> Result<u32, ScriptError> {
    le::get::u32(rom, off).ok_or(ScriptError::Bounds)
}

/// Decodes the op at `pc`; returns it with the offset of the next one.
fn decode(rom: &[u8], pc: usize) -> Result<(Op, usize), ScriptError> {
    let code = rd8(rom, pc)?;
    let a = pc + 1;
    Ok(match code {
        0x38 => (Op::Not, a),
        0x3a => (
            Op::DpCondition(rd8(rom, a)?, usize::from(rd8(rom, a + 1)?)),
            a + 2,
        ),
        0x47 => {
            let or = 0;
            (
                Op::Rmw {
                    reg: rd32(rom, a)?,
                    and: !rd32(rom, a + 4)?,
                    or,
                },
                a + 8,
            )
        }
        0x48 => {
            let and = u32::MAX;
            (
                Op::Rmw {
                    reg: rd32(rom, a)?,
                    and,
                    or: rd32(rom, a + 4)?,
                },
                a + 8,
            )
        }
        0x52 => (Op::VgaScratch, a + 3),
        0x56 => (Op::TimedCondition(rd8(rom, a)?, rd8(rom, a + 1)?), a + 2),
        0x58 => {
            let count = u32::from(rd8(rom, a + 4)?);
            let data = a + 5;
            (
                Op::Sequence {
                    reg: rd32(rom, a)?,
                    count,
                    data,
                },
                data + 4 * count as usize,
            )
        }
        0x5b => (Op::Call(rd16(rom, a)?), a + 2),
        0x5f => (
            Op::Copy {
                src: rd32(rom, a)?,
                shift: rd8(rom, a + 4)? as i8,
                mask: rd32(rom, a + 5)?,
                xor: rd32(rom, a + 9)?,
                dst: rd32(rom, a + 13)?,
                keep: rd32(rom, a + 17)?,
            },
            a + 21,
        ),
        0x6e => (
            Op::Rmw {
                reg: rd32(rom, a)?,
                and: rd32(rom, a + 4)?,
                or: rd32(rom, a + 8)?,
            },
            a + 12,
        ),
        0x71 => (Op::Done, a),
        0x72 => (Op::Resume, a),
        0x74 => (Op::DelayUs(rd16(rom, a)? as u32), a + 2),
        0x75 => (Op::Condition(rd8(rom, a)?), a + 1),
        0x7a => (
            Op::Write {
                reg: rd32(rom, a)?,
                value: rd32(rom, a + 4)?,
            },
            a + 8,
        ),
        0x98 => {
            let count = u32::from(rd8(rom, a + 4)?);
            let data = a + 5;
            (
                Op::Dpcd {
                    addr: rd32(rom, a)?,
                    count,
                    data,
                },
                data + 2 * count as usize,
            )
        }
        _ => return Err(ScriptError::Opcode(code)),
    })
}

/// Whether [`walk`] follows an op: enters a call, or decodes the block of a DP condition
/// instead of jumping over it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Follow,
    Skip,
}

/// Decodes the script at `start` and what it calls, handing every op to `visit`.
fn walk<V>(rom: &[u8], start: usize, mut visit: V) -> Result<(), ScriptError>
where
    V: FnMut(&Op) -> Result<Flow, ScriptError>,
{
    let mut calls = [0usize; MAX_DEPTH];
    let mut depth = 0usize;
    let mut pc = start;
    let mut ops = 0u32;
    while ops < MAX_OPS {
        ops += 1;
        let (op, next) = decode(rom, pc)?;
        pc = next;
        let flow = visit(&op)?;
        match op {
            Op::Done if depth == 0 => return Ok(()),
            Op::Done => {
                depth -= 1;
                pc = calls[depth];
            }
            // `[S]` A null call pointer is skipped.
            Op::Call(target) if flow == Flow::Follow && target != 0 => {
                *calls.get_mut(depth).ok_or(ScriptError::TooLong)? = pc;
                depth += 1;
                pc = target;
            }
            Op::DpCondition(_, len) if flow == Flow::Skip => pc += len,
            _ => {}
        }
    }
    Err(ScriptError::TooLong)
}

/// The board's script tables outside the DP info table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptTables {
    /// ROM offset of the condition table: `{register, mask, value}` entries.
    conditions: usize,
    /// ROM offset of the display script table.
    display: usize,
}

/// Display script table (BIT token `'U'`): version `0x22`, header length, entry length, entry
/// count, then 16-bit pointers to output records `{type u16, mask u16, flags u8, protocol count
/// u8, 3 script pointers, protocol entries}`. A protocol entry is `{OR protocol u8, flags u8,
/// supervisor-2 clock table, supervisor-3 clock table}`, a clock table a list of `{lowest pixel
/// clock / 10 kHz, script}` in falling order.
const DISPLAY_TABLE_VERSION: u8 = 0x22;
const DISPLAY_RECORD_COUNT: usize = 5;
const DISPLAY_RECORD_PROTOCOLS: usize = 12;
const DISPLAY_PROTOCOL_LEN: usize = 6;
/// Entries of a clock table looked at.
const CLOCK_ENTRIES: usize = 8;

impl ScriptTables {
    /// Finds both tables through the BIT directory at `bit_offset`.
    pub fn find(rom: &[u8], bit_offset: u32) -> Result<Self, ScriptError> {
        let init = Self::token(rom, bit_offset, BitTokenId::Init)?;
        let display = Self::token(rom, bit_offset, BitTokenId::Display)?;
        let t = Self {
            conditions: rd16(rom, init + CONDITION_TABLE_PTR)?,
            display: rd16(rom, display)?,
        };
        if t.conditions == 0 || t.display == 0 {
            return Err(ScriptError::Bounds);
        }
        Ok(t)
    }

    fn token(rom: &[u8], bit_offset: u32, id: BitTokenId) -> Result<usize, ScriptError> {
        match find_bit_token(rom, bit_offset, id) {
            Ok(Some(t)) => Ok(t.data_ptr as usize),
            _ => Err(ScriptError::Bounds),
        }
    }

    /// Condition `index`: `(register operand, mask, value)`.
    fn condition(&self, rom: &[u8], index: u8) -> Result<(u32, u32, u32), ScriptError> {
        let e = self.conditions + usize::from(index) * CONDITION_ENTRY_LEN;
        Ok((rd32(rom, e)?, rd32(rom, e + 4)?, rd32(rom, e + 8)?))
    }

    /// The supervisor-2 clock script of the output with these DCB hashes
    /// (`gp10x_dp_drive::output_hashes`) for OR protocol `proto` at `pclk_khz`. `Ok(None)` when
    /// the entry has no script.
    ///
    /// The record is matched with the DP info table's rule: `[S]` stock builds both hashes with
    /// `_nv021843rm`; `[R]` on a GTX 1070 board they equal the record's for every output.
    pub fn clock_script(
        &self,
        rom: &[u8],
        type_hash: u16,
        mask_hash: u16,
        proto: u8,
        pclk_khz: u32,
    ) -> Result<Option<usize>, ScriptError> {
        let t = self.display;
        if rd8(rom, t)? != DISPLAY_TABLE_VERSION {
            return Err(ScriptError::Bounds);
        }
        let first = t + usize::from(rd8(rom, t + 1)?);
        let stride = usize::from(rd8(rom, t + 2)?);
        let count = usize::from(rd8(rom, t + 3)?);
        let mut i = 0usize;
        while i < count {
            let rec = rd16(rom, first + i * stride)?;
            i += 1;
            if rec == 0
                || !hashes_match(
                    rd32(rom, rec)?,
                    u32::from(type_hash) | (u32::from(mask_hash) << 16),
                    true,
                )
            {
                continue;
            }
            let protocols = usize::from(rd8(rom, rec + DISPLAY_RECORD_COUNT)?);
            let mut p = 0usize;
            while p < protocols {
                let e = rec + DISPLAY_RECORD_PROTOCOLS + p * DISPLAY_PROTOCOL_LEN;
                if rd8(rom, e)? == proto {
                    return Self::clock_entry(rom, rd16(rom, e + 2)?, pclk_khz);
                }
                p += 1;
            }
            return Err(ScriptError::Bounds);
        }
        Err(ScriptError::Bounds)
    }

    fn clock_entry(rom: &[u8], table: usize, pclk_khz: u32) -> Result<Option<usize>, ScriptError> {
        if table == 0 {
            return Ok(None);
        }
        let mut i = 0usize;
        while i < CLOCK_ENTRIES {
            let e = table + 4 * i;
            if pclk_khz / 10 >= rd16(rom, e)? as u32 {
                let script = rd16(rom, e + 2)?;
                return Ok(if script == 0 { None } else { Some(script) });
            }
            i += 1;
        }
        Err(ScriptError::Bounds)
    }
}

/// Decodes the script at `start` and everything it can call and checks every opcode, condition
/// and register against what [`run`] knows, without touching the hardware. `dpcd`: the script
/// may access the sink.
pub fn check(
    rom: &[u8],
    tables: &ScriptTables,
    start: usize,
    target: &Target,
    dpcd: bool,
) -> Result<(), ScriptError> {
    walk(rom, start, |op| {
        match *op {
            Op::Write { reg, .. } | Op::Rmw { reg, .. } => {
                target.register(reg)?;
            }
            Op::Sequence { reg, count, data } => {
                let first = target.register(reg)?;
                target.register(first + 4 * count.saturating_sub(1))?;
                if count > 0 {
                    rd32(rom, data + 4 * (count as usize - 1))?;
                }
            }
            Op::Copy { src, dst, .. } => {
                target.register(src)?;
                target.register(dst)?;
            }
            Op::Condition(c) | Op::TimedCondition(c, _) if c != 0xff => {
                target.register(tables.condition(rom, c)?.0)?;
            }
            Op::DpCondition(c, _) => {
                if matches!(c, 1 | 2 | 7) {
                    return Err(ScriptError::DpCondition(c));
                }
                if c != 0 {
                    return Ok(Flow::Skip);
                }
            }
            Op::Dpcd { count, data, .. } => {
                if !dpcd {
                    return Err(ScriptError::Hw(NOT_SUPPORTED));
                }
                if count > 0 {
                    rd8(rom, data + 2 * count as usize - 1)?;
                }
            }
            _ => {}
        }
        Ok(Flow::Follow)
    })
}

/// `[S]` Runs the script at `start`, as `_nv013060rm`. [`check`] it first.
///
/// A failed DPCD access does not stop the script (`[S]` stock ignores it too: training finds
/// out whether the sink answers); a failed register access does.
pub fn run<H: ScriptIo>(
    io: &mut H,
    rom: &[u8],
    tables: &ScriptTables,
    start: usize,
    target: &Target,
) -> Result<(), ScriptError> {
    let mut exec = true;
    walk(rom, start, |op| {
        // Ops that act on the exec flag or on the decoding itself.
        match *op {
            Op::Resume => exec = true,
            Op::Not => exec = !exec,
            // `[S]` 0 holds on an internal panel, else it clears exec and decoding goes on; a
            // condition this version of RM does not know (5 on Pascal boards) skips its block.
            Op::DpCondition(0, _) => {
                exec = exec && target.internal;
                return Ok(Flow::Follow);
            }
            Op::DpCondition(..) => return Ok(Flow::Skip),
            _ => {}
        }
        if !exec {
            return Ok(Flow::Skip);
        }
        match *op {
            Op::Write { reg, value } => io.write32(target.register(reg)?, value)?,
            Op::Rmw { reg, and, or } => {
                let reg = target.register(reg)?;
                let cur = io.read32(reg)?;
                io.write32(reg, (cur & and) | or)?;
            }
            Op::Sequence { reg, count, data } => {
                let first = target.register(reg)?;
                let mut i = 0u32;
                while i < count {
                    io.write32(first + 4 * i, rd32(rom, data + 4 * i as usize)?)?;
                    i += 1;
                }
            }
            Op::Copy {
                src,
                shift,
                mask,
                xor,
                dst,
                keep,
            } => {
                let v = io.read32(target.register(src)?)?;
                let by = u32::from(shift.unsigned_abs());
                let v = if shift < 0 {
                    v.checked_shl(by)
                } else {
                    v.checked_shr(by)
                };
                let dst = target.register(dst)?;
                let cur = io.read32(dst)?;
                io.write32(dst, (cur & keep) | ((v.unwrap_or(0) & mask) ^ xor))?;
            }
            Op::DelayUs(us) => io.script_delay_us(us),
            Op::Condition(c) => exec = holds(io, rom, tables, c, target)?,
            Op::TimedCondition(c, tries) => {
                let limit = (u32::from(tries) * 100_000).min(TIMED_CONDITION_MAX_US);
                let mut waited = 0u32;
                while !holds(io, rom, tables, c, target)? {
                    if waited >= limit {
                        return Err(ScriptError::Timeout(c));
                    }
                    io.script_delay_us(TIMED_CONDITION_STEP_US);
                    waited += TIMED_CONDITION_STEP_US;
                }
            }
            Op::Dpcd { addr, count, data } => {
                let mut i = 0u32;
                while i < count {
                    let at = data + 2 * i as usize;
                    let (and, or) = (rd8(rom, at)?, rd8(rom, at + 1)?);
                    let mut b = [0u8; 1];
                    if io.dpcd_read(addr + i, &mut b).is_ok() {
                        let _ = io.dpcd_write(addr + i, &[(b[0] & and) | or]);
                    }
                    i += 1;
                }
            }
            Op::Done
            | Op::Resume
            | Op::Not
            | Op::Call(_)
            | Op::DpCondition(..)
            | Op::VgaScratch => {}
        }
        Ok(Flow::Follow)
    })
}

/// `[S]` `_nv037447rm`: condition `0xff` always holds.
fn holds<H: ScriptIo>(
    io: &mut H,
    rom: &[u8],
    tables: &ScriptTables,
    index: u8,
    target: &Target,
) -> Result<bool, ScriptError> {
    if index == 0xff {
        return Ok(true);
    }
    let (reg, mask, value) = tables.condition(rom, index)?;
    Ok(io.read32(target.register(reg)?)? & mask == value)
}

/// Registers alone, for scripts checked with `dpcd` false (the supervisor-2 clock script).
pub struct RegisterScript<'a, R: RegisterIo, D: FnMut(u32)> {
    pub regs: &'a mut R,
    pub delay: D,
}

impl<R: RegisterIo, D: FnMut(u32)> RegisterIo for RegisterScript<'_, R, D> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.regs.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.regs.write32(offset, value)
    }
}

impl<R: RegisterIo, D: FnMut(u32)> DpcdAux for RegisterScript<'_, R, D> {
    fn dpcd_read(&mut self, _addr: u32, _buf: &mut [u8]) -> Result<(), NvStatus> {
        Err(NOT_SUPPORTED)
    }
    fn dpcd_write(&mut self, _addr: u32, _data: &[u8]) -> Result<(), NvStatus> {
        Err(NOT_SUPPORTED)
    }
}

impl<R: RegisterIo, D: FnMut(u32)> ScriptIo for RegisterScript<'_, R, D> {
    fn script_delay_us(&mut self, us: u32) {
        (self.delay)(us)
    }
}

#[cfg(test)]
#[path = "gp10x_dp_script_tests.rs"]
pub(crate) mod tests;
