//! Clean-room Maxwell 1 (`GM107`/`GM108`) VBIOS `BIT 'I'` devinit parser and executor.
//!
//! Pre-GSP Maxwell 1 GPUs do not use HS Falcon Devinit (`BIT` token `0x70`, `app_id = 4`).
//! On un-POSTed Optimus laptops (`REG_DEVINIT_COMPLETED` clear), the driver must execute
//! the VBIOS `BIT 'I'` (`0x49`) initialization scripts on the CPU to bring `PFB`/`FBPA`,
//! `PLLs`, and `PFIFO` out of cold-boot reset.

pub trait Io {
    fn read32(&mut self, reg: u32) -> u32;
    fn write32(&mut self, reg: u32, val: u32);
    fn delay_us(&mut self, us: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitEntry {
    pub id: u8,
    pub version: u8,
    pub length: u16,
    pub offset: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitTables {
    pub offset: u16,
    pub length: u16,
    pub script_table: u16,
    pub macro_index_table: u16,
    pub macro_table: u16,
    pub condition_table: u16,
    pub io_condition_table: u16,
    pub io_flag_condition_table: u16,
    pub function_table: u16,
    pub extra_script: u16,
    pub xlat_table: u16,
}

#[inline]
pub fn rd8(rom: &[u8], off: usize) -> Option<u8> {
    rom.get(off).copied()
}

#[inline]
pub fn rd16(rom: &[u8], off: usize) -> Option<u16> {
    let b = rom.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

#[inline]
pub fn rd32(rom: &[u8], off: usize) -> Option<u32> {
    let b = rom.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Locates the `\xff\xb8BIT\x00` header in `rom` and returns the matching `BitEntry`.
pub fn find_bit_entry(rom: &[u8], id: u8) -> Option<BitEntry> {
    let bit_pos = rom.windows(6).position(|w| w == b"\xff\xb8BIT\x00")?;
    let hdr_sz = usize::from(rd8(rom, bit_pos + 8)?);
    let tok_sz = usize::from(rd8(rom, bit_pos + 9)?);
    let tok_cnt = usize::from(rd8(rom, bit_pos + 10)?);
    if tok_sz < 6 {
        return None;
    }
    for i in 0..tok_cnt {
        let off = bit_pos.checked_add(hdr_sz)?.checked_add(i.checked_mul(tok_sz)?)?;
        let eid = rd8(rom, off)?;
        if eid == id {
            return Some(BitEntry {
                id: eid,
                version: rd8(rom, off + 1)?,
                length: rd16(rom, off + 2)?,
                offset: rd16(rom, off + 4)?,
            });
        }
    }
    None
}

/// Parses `BIT 'I'` (`0x49`) table pointers from `rom`.
pub fn parse_init_tables(rom: &[u8]) -> Option<InitTables> {
    let bit_i = find_bit_entry(rom, b'I')?;
    let base = usize::from(bit_i.offset);
    let len = usize::from(bit_i.length);
    let ptr_at = |rel: usize| -> u16 {
        if len >= rel + 2 {
            rd16(rom, base + rel).unwrap_or(0)
        } else {
            0
        }
    };
    Some(InitTables {
        offset: bit_i.offset,
        length: bit_i.length,
        script_table: ptr_at(0x00),
        macro_index_table: ptr_at(0x02),
        macro_table: ptr_at(0x04),
        condition_table: ptr_at(0x06),
        io_condition_table: ptr_at(0x08),
        io_flag_condition_table: ptr_at(0x0a),
        function_table: ptr_at(0x0c),
        extra_script: ptr_at(0x0e),
        xlat_table: ptr_at(0x10),
    })
}

/// Returns the `index`-th `u16` script pointer from `BIT 'I'` (`0` terminates).
pub fn init_script_ptr(rom: &[u8], tables: &InitTables, index: usize) -> u16 {
    if tables.script_table == 0 {
        return 0;
    }
    let off = usize::from(tables.script_table).saturating_add(index.saturating_mul(2));
    rd16(rom, off).unwrap_or(0)
}

pub fn ramcfg_index(rom: &[u8], strap: u8) -> u8 {
    let Some(bit_m) = find_bit_entry(rom, b'M') else {
        return strap;
    };
    let off = usize::from(bit_m.offset);
    let mut xlat = 0u16;
    if bit_m.version == 1 && bit_m.length >= 5 {
        xlat = rd16(rom, off + 3).unwrap_or(0);
    } else if bit_m.version == 2 && bit_m.length >= 3 {
        if bit_m.length >= 7
            && let Some(m0203) = rd16(rom, off + 3).filter(|&p| p != 0)
            && rd8(rom, usize::from(m0203)) == Some(0x10)
        {
            let base = usize::from(m0203);
            let hdr = usize::from(rd8(rom, base + 1).unwrap_or(0));
            let len = usize::from(rd8(rom, base + 2).unwrap_or(0));
            let cnt = usize::from(rd8(rom, base + 3).unwrap_or(0));
            let tbl_type = rd8(rom, base + 4).unwrap_or(0xff);
            if tbl_type == 0x00 && len >= 2 {
                for idx in 0..cnt {
                    let e = base + hdr + idx * len;
                    let b0 = rd8(rom, e).unwrap_or(0);
                    let e_strap = (b0 & 0xf0) >> 4;
                    if e_strap == strap {
                        return rd8(rom, e + 1).unwrap_or(0) & 0x0f;
                    }
                }
            }
        }
        xlat = rd16(rom, off + 1).unwrap_or(0);
    }
    if xlat != 0 {
        rd8(rom, usize::from(xlat) + usize::from(strap)).unwrap_or(strap)
    } else {
        strap
    }
}

pub fn ramcfg_count(rom: &[u8]) -> u8 {
    let Some(bit_m) = find_bit_entry(rom, b'M') else {
        return 0;
    };
    let off = usize::from(bit_m.offset);
    if bit_m.version == 1 && bit_m.length >= 5 {
        rd8(rom, off + 2).unwrap_or(0)
    } else if bit_m.version == 2 && bit_m.length >= 3 {
        rd8(rom, off).unwrap_or(0)
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError {
    MissingBitI,
    Truncated(u16),
    UnknownOpcode { opcode: u8, offset: u16 },
    DepthExceeded(u16),
}

struct ExecCtx<'a, I: Io> {
    rom: &'a [u8],
    tables: InitTables,
    io: &'a mut I,
    execute: u8,
    ramcfg: u32,
    repeat: usize,
    repend: usize,
    steps: usize,
}

impl<'a, I: Io> ExecCtx<'a, I> {
    #[inline]
    fn is_exec(&self) -> bool {
        (self.execute == 1) || ((self.execute & 5) == 5)
    }

    #[inline]
    fn set_exec(&mut self, exec: bool) {
        if exec {
            self.execute &= 0xfd;
        } else {
            self.execute |= 0x02;
        }
    }

    #[inline]
    fn inv_exec(&mut self) {
        self.execute ^= 0x02;
    }

    #[inline]
    fn force_exec(&mut self, exec: bool) {
        if exec {
            self.execute |= 0x04;
        } else {
            self.execute &= 0xfb;
        }
    }

    #[inline]
    fn nvreg(&self, mut reg: u32) -> Option<u32> {
        reg &= !0x0000_0003;
        reg &= 0x00ff_fffc;
        if reg == 0 { None } else { Some(reg) }
    }

    #[inline]
    fn rd32_reg(&mut self, reg: u32) -> u32 {
        if let Some(r) = self.nvreg(reg)
            && self.is_exec()
        {
            self.io.read32(r)
        } else {
            0
        }
    }

    #[inline]
    fn wr32_reg(&mut self, reg: u32, val: u32) {
        if let Some(r) = self.nvreg(reg)
            && self.is_exec()
        {
            self.io.write32(r, val);
        }
    }

    #[inline]
    fn mask_reg(&mut self, reg: u32, mask: u32, val: u32) -> u32 {
        if let Some(r) = self.nvreg(reg)
            && self.is_exec()
        {
            let tmp = self.io.read32(r);
            self.io.write32(r, (tmp & !mask) | val);
            tmp
        } else {
            0
        }
    }

    fn condition_met(&mut self, cond: u8) -> bool {
        let tbl = usize::from(self.tables.condition_table);
        if tbl == 0 {
            return false;
        }
        let base = tbl + usize::from(cond) * 12;
        let (Some(reg), Some(msk), Some(val)) = (
            rd32(self.rom, base),
            rd32(self.rom, base + 4),
            rd32(self.rom, base + 8),
        ) else {
            return false;
        };
        (self.rd32_reg(reg) & msk) == val
    }

    fn ram_restrict(&mut self) -> u8 {
        if self.ramcfg == 0 {
            let strap = ((self.io.read32(0x10_1000) & 0x3c) >> 2) as u8;
            let idx = ramcfg_index(self.rom, strap);
            self.ramcfg = 0x8000_0000 | u32::from(idx);
        }
        (self.ramcfg & 0x7fff_ffff) as u8
    }

    fn shift_val(val: u32, shift: u8) -> u32 {
        if (shift & 0x80) != 0 {
            val << (0x100u32 - u32::from(shift))
        } else {
            val >> u32::from(shift)
        }
    }

    fn xlat_lookup(&self, index: u8, offset: u8) -> u8 {
        let tbl = usize::from(self.tables.xlat_table);
        if tbl == 0 {
            return 0;
        }
        let Some(data) = rd16(self.rom, tbl + usize::from(index) * 2) else {
            return 0;
        };
        if data == 0 {
            return 0;
        }
        rd8(self.rom, usize::from(data) + usize::from(offset)).unwrap_or(0)
    }

    fn exec_script(&mut self, start: u16, depth: u8) -> Result<(), ExecError> {
        if depth > 8 {
            return Err(ExecError::DepthExceeded(start));
        }
        let mut off = usize::from(start);
        while off != 0 {
            if self.steps > 100_000 {
                return Err(ExecError::DepthExceeded(off as u16));
            }
            self.steps += 1;
            let op = rd8(self.rom, off).ok_or(ExecError::Truncated(off as u16))?;
            match op {
                0x33 => {
                    // INIT_REPEAT
                    let count = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 2;
                    let prev_repeat = self.repeat;
                    let prev_repend = self.repend;
                    self.repeat = off;
                    self.repend = off;
                    for _ in 0..count {
                        self.exec_script(self.repeat as u16, depth + 1)?;
                    }
                    off = self.repend;
                    self.repeat = prev_repeat;
                    self.repend = prev_repend;
                }
                0x36 => {
                    // INIT_END_REPEAT
                    off += 1;
                    if self.repeat != 0 {
                        self.repend = off;
                        return Ok(());
                    }
                }
                0x38 => {
                    // INIT_NOT
                    off += 1;
                    self.inv_exec();
                }
                0x47 => {
                    // INIT_ANDN_REG
                    let reg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mask = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    self.mask_reg(reg, mask, 0);
                }
                0x48 => {
                    // INIT_OR_REG
                    let reg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mask = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    self.mask_reg(reg, 0, mask);
                }
                0x56 => {
                    // INIT_CONDITION_TIME
                    let cond = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let retry = rd8(self.rom, off + 2).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        let wait = (u32::from(retry) * 50).min(100);
                        for _ in 0..wait {
                            if self.condition_met(cond) {
                                break;
                            }
                            self.io.delay_us(20_000);
                        }
                    }
                }
                0x57 => {
                    // INIT_LTIME
                    let msec = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        self.io.delay_us(u32::from(msec) * 1000);
                    }
                }
                0x58 => {
                    // INIT_ZM_REG_SEQUENCE
                    let mut base = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let count = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 6;
                    for _ in 0..count {
                        let data = rd32(self.rom, off).ok_or(ExecError::Truncated(off as u16))?;
                        off += 4;
                        self.wr32_reg(base, data);
                        base = base.wrapping_add(4);
                    }
                }
                0x5b => {
                    // INIT_SUB_DIRECT
                    let addr = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() && addr != 0 {
                        self.exec_script(addr, depth + 1)?;
                    }
                }
                0x5c => {
                    // INIT_JUMP
                    let target = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    if self.is_exec() {
                        off = usize::from(target);
                    } else {
                        off += 3;
                    }
                }
                0x5f => {
                    // INIT_COPY_NV_REG
                    let sreg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let shift = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let smask = rd32(self.rom, off + 6).ok_or(ExecError::Truncated(off as u16))?;
                    let sxor = rd32(self.rom, off + 10).ok_or(ExecError::Truncated(off as u16))?;
                    let dreg = rd32(self.rom, off + 14).ok_or(ExecError::Truncated(off as u16))?;
                    let dmask = rd32(self.rom, off + 18).ok_or(ExecError::Truncated(off as u16))?;
                    off += 22;
                    let data = Self::shift_val(self.rd32_reg(sreg), shift);
                    self.mask_reg(dreg, !dmask, (data & smask) ^ sxor);
                }
                0x65 => {
                    // INIT_RESET
                    let reg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let data1 = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let data2 = rd32(self.rom, off + 9).ok_or(ExecError::Truncated(off as u16))?;
                    off += 13;
                    self.force_exec(true);
                    let savepci19 = self.mask_reg(0x0018_4c, 0x0000_0f00, 0);
                    self.wr32_reg(reg, data1);
                    self.io.delay_us(10);
                    self.wr32_reg(reg, data2);
                    self.wr32_reg(0x0018_4c, savepci19);
                    self.mask_reg(0x0018_50, 0x0000_0001, 0);
                    self.force_exec(false);
                }
                0x6b => {
                    // INIT_SUB
                    let index = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 2;
                    if self.is_exec() {
                        let addr = init_script_ptr(self.rom, &self.tables, usize::from(index));
                        if addr != 0 {
                            self.exec_script(addr, depth + 1)?;
                        }
                    }
                }
                0x6e => {
                    // INIT_NV_REG
                    let reg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mask = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let data = rd32(self.rom, off + 9).ok_or(ExecError::Truncated(off as u16))?;
                    off += 13;
                    self.mask_reg(reg, !mask, data);
                }
                0x71 => {
                    // INIT_DONE
                    off = 0;
                }
                0x72 => {
                    // INIT_RESUME
                    off += 1;
                    self.set_exec(true);
                }
                0x73 => {
                    // INIT_STRAP_CONDITION
                    let mask = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let val = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    if (self.rd32_reg(0x10_1000) & mask) != val {
                        self.set_exec(false);
                    }
                }
                0x74 => {
                    // INIT_TIME
                    let usec = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        self.io.delay_us(u32::from(usec));
                    }
                }
                0x75 => {
                    // INIT_CONDITION
                    let cond = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 2;
                    if !self.condition_met(cond) {
                        self.set_exec(false);
                    }
                }
                0x77 => {
                    // INIT_ZM_REG16
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let data = rd16(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 7;
                    self.wr32_reg(addr, u32::from(data));
                }
                0x7a => {
                    // INIT_ZM_REG
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mut data = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    if addr == 0x0002_00 {
                        data |= 0x0000_0001;
                    }
                    self.wr32_reg(addr, data);
                }
                0x8c | 0x8d | 0x8e | 0x92 => {
                    // RESET_BEGUN / RESET_END / GPIO / RESERVED(1B)
                    off += 1;
                }
                0x8f => {
                    // INIT_RAM_RESTRICT_ZM_REG_GROUP
                    let mut addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let incr = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let num = rd8(self.rom, off + 6).ok_or(ExecError::Truncated(off as u16))?;
                    off += 7;
                    let count = ramcfg_count(self.rom);
                    let index = self.ram_restrict();
                    for _ in 0..num {
                        for j in 0..count {
                            let data = rd32(self.rom, off).ok_or(ExecError::Truncated(off as u16))?;
                            off += 4;
                            if j == index {
                                self.wr32_reg(addr, data);
                            }
                        }
                        addr = addr.wrapping_add(u32::from(incr));
                    }
                }
                0x90 => {
                    // INIT_COPY_ZM_REG
                    let sreg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let dreg = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    let val = self.rd32_reg(sreg);
                    self.wr32_reg(dreg, val);
                }
                0x91 => {
                    // INIT_ZM_REG_GROUP
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let count = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 6;
                    for _ in 0..count {
                        let data = rd32(self.rom, off).ok_or(ExecError::Truncated(off as u16))?;
                        off += 4;
                        self.wr32_reg(addr, data);
                    }
                }
                0x96 => {
                    // INIT_XLAT
                    let saddr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let sshift = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let smask = rd8(self.rom, off + 6).ok_or(ExecError::Truncated(off as u16))?;
                    let index = rd8(self.rom, off + 7).ok_or(ExecError::Truncated(off as u16))?;
                    let daddr = rd32(self.rom, off + 8).ok_or(ExecError::Truncated(off as u16))?;
                    let dmask = rd32(self.rom, off + 12).ok_or(ExecError::Truncated(off as u16))?;
                    let shift = rd8(self.rom, off + 16).ok_or(ExecError::Truncated(off as u16))?;
                    off += 17;
                    let idx_off =
                        (Self::shift_val(self.rd32_reg(saddr), sshift) & u32::from(smask)) as u8;
                    let data = u32::from(self.xlat_lookup(index, idx_off))
                        .checked_shl(u32::from(shift))
                        .unwrap_or(0);
                    self.mask_reg(daddr, !dmask, data);
                }
                0x97 => {
                    // INIT_ZM_MASK_ADD
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mask = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let add = rd32(self.rom, off + 9).ok_or(ExecError::Truncated(off as u16))?;
                    off += 13;
                    let cur = self.rd32_reg(addr);
                    let next = (cur & mask) | (cur.wrapping_add(add) & !mask);
                    self.wr32_reg(addr, next);
                }
                0xaa => {
                    // INIT_RESERVED (4 bytes)
                    off += 4;
                }
                0xa9 => {
                    // INIT_GPIO_NE
                    let count = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 2 + usize::from(count);
                }
                _ => {
                    return Err(ExecError::UnknownOpcode {
                        opcode: op,
                        offset: off as u16,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Executes all `BIT 'I'` init scripts (plus `extra_script`) in `rom`.
pub fn exec_post(rom: &[u8], io: &mut impl Io) -> Result<usize, ExecError> {
    let tables = parse_init_tables(rom).ok_or(ExecError::MissingBitI)?;
    let mut ctx = ExecCtx {
        rom,
        tables,
        io,
        execute: 1,
        ramcfg: 0,
        repeat: 0,
        repend: 0,
        steps: 0,
    };
    let mut idx = 0usize;
    loop {
        let ptr = init_script_ptr(rom, &tables, idx);
        if ptr == 0 {
            break;
        }
        ctx.execute = 1;
        ctx.exec_script(ptr, 1)?;
        idx += 1;
    }
    if tables.extra_script != 0 {
        ctx.execute = 1;
        ctx.exec_script(tables.extra_script, 1)?;
    }
    Ok(ctx.steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockIo {
        writes: [(u32, u32); 8],
        nwrites: usize,
        strap: u32,
    }

    impl Io for MockIo {
        fn read32(&mut self, reg: u32) -> u32 {
            if reg == 0x10_1000 { self.strap } else { 0 }
        }
        fn write32(&mut self, reg: u32, val: u32) {
            if self.nwrites < self.writes.len() {
                self.writes[self.nwrites] = (reg, val);
                self.nwrites += 1;
            }
        }
        fn delay_us(&mut self, _us: u32) {}
    }

    #[test]
    fn executes_basic_zm_reg_and_sub_direct() {
        let mut rom = [0u8; 256];
        rom[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[0x28] = 12;
        rom[0x29] = 6;
        rom[0x2a] = 1;
        let tok = 0x20 + 12;
        rom[tok] = b'I';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x12u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x60u16.to_le_bytes());
        rom[0x60..0x62].copy_from_slice(&0x80u16.to_le_bytes());
        rom[0x80..0x82].copy_from_slice(&0x90u16.to_le_bytes());
        // script[0] at 0x90: INIT_SUB_DIRECT 0xa0, INIT_DONE
        rom[0x90] = 0x5b;
        rom[0x91..0x93].copy_from_slice(&0xa0u16.to_le_bytes());
        rom[0x93] = 0x71;
        // sub at 0xa0: INIT_ZM_REG 0x0010_0000 = 0x1234_5678, INIT_DONE
        rom[0xa0] = 0x7a;
        rom[0xa1..0xa5].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0xa5..0xa9].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        rom[0xa9] = 0x71;

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        let steps = exec_post(&rom, &mut io).unwrap();
        assert_eq!(steps, 4);
        assert_eq!(io.nwrites, 1);
        assert_eq!(io.writes[0], (0x0010_0000, 0x1234_5678));
    }

    #[test]
    fn executes_repeat_and_xlat() {
        let mut rom = [0u8; 512];
        rom[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[0x28] = 12;
        rom[0x29] = 6;
        rom[0x2a] = 1;
        let tok = 0x20 + 12;
        rom[tok] = b'I';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x12u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x60u16.to_le_bytes());
        rom[0x60..0x62].copy_from_slice(&0x80u16.to_le_bytes());
        rom[0x74..0x76].copy_from_slice(&0x90u16.to_le_bytes()); // xlat_table[0] -> 0x90
        rom[0x60 + 0x10..0x60 + 0x12].copy_from_slice(&0x74u16.to_le_bytes());
        rom[0x80..0x82].copy_from_slice(&0xa0u16.to_le_bytes());
        rom[0x90] = 0xab; // xlat[0][0] = 0xab

        // script[0] at 0xa0:
        // INIT_REPEAT(2): INIT_ZM_REG(0x100000, 0x11), INIT_END_REPEAT
        rom[0xa0] = 0x33;
        rom[0xa1] = 2;
        rom[0xa2] = 0x7a;
        rom[0xa3..0xa7].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0xa7..0xab].copy_from_slice(&0x11u32.to_le_bytes());
        rom[0xab] = 0x36;
        // INIT_XLAT: saddr=0x101000, sshift=0, smask=0x0f, index=0, daddr=0x100004, dmask=0xffff00ff, shift=8
        rom[0xac] = 0x96;
        rom[0xad..0xb1].copy_from_slice(&0x0010_1000u32.to_le_bytes());
        rom[0xb1] = 0;
        rom[0xb2] = 0x0f;
        rom[0xb3] = 0;
        rom[0xb4..0xb8].copy_from_slice(&0x0010_0004u32.to_le_bytes());
        rom[0xb8..0xbc].copy_from_slice(&0xffff_00ffu32.to_le_bytes());
        rom[0xbc] = 8;
        rom[0xbd] = 0x71; // INIT_DONE

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        exec_post(&rom, &mut io).unwrap();
        assert_eq!(io.nwrites, 3);
        assert_eq!(io.writes[0], (0x0010_0000, 0x11));
        assert_eq!(io.writes[1], (0x0010_0000, 0x11));
        assert_eq!(io.writes[2], (0x0010_0004, 0xab00));
    }

    #[test]
    fn ramcfg_index_uses_bit_m_m0203() {
        let mut rom = [0u8; 256];
        rom[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[0x28] = 12;
        rom[0x29] = 6;
        rom[0x2a] = 1;
        let tok = 0x20 + 12;
        rom[tok] = b'M';
        rom[tok + 1] = 2; // version 2
        rom[tok + 2..tok + 4].copy_from_slice(&7u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x60u16.to_le_bytes());
        rom[0x60] = 8; // ramcfg_count
        rom[0x63..0x65].copy_from_slice(&0x80u16.to_le_bytes()); // M0203 ptr
        // M0203 header v0x10, hdr=5, len=2, cnt=2, type=0
        rom[0x80] = 0x10;
        rom[0x81] = 5;
        rom[0x82] = 2;
        rom[0x83] = 2;
        rom[0x84] = 0;
        // entry 0: strap 3 -> group 1
        rom[0x85] = 0x30;
        rom[0x86] = 0x01;
        // entry 1: strap 5 -> group 2
        rom[0x87] = 0x50;
        rom[0x88] = 0x02;

        assert_eq!(ramcfg_count(&rom), 8);
        assert_eq!(ramcfg_index(&rom, 5), 2);
        assert_eq!(ramcfg_index(&rom, 3), 1);
    }
}
