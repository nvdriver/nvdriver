//! Clean-room Maxwell 1 (`GM107`/`GM108`) VBIOS `BIT 'I'` devinit parser and executor.
//!
//! Pre-GSP Maxwell 1 GPUs do not use HS Falcon Devinit (`BIT` token `0x70`, `app_id = 4`).
//! On un-POSTed Optimus laptops (`REG_DEVINIT_COMPLETED` clear), the driver must execute
//! the VBIOS `BIT 'I'` (`0x49`) initialization scripts on the CPU to bring `PFB`/`FBPA`,
//! `PLLs`, and `PFIFO` out of cold-boot reset.

pub trait Io {
    fn read32(&mut self, reg: u32) -> Result<u32, i32>;
    fn write32(&mut self, reg: u32, val: u32) -> Result<(), i32>;
    fn delay_us(&mut self, us: u32) -> Result<(), i32>;
    fn check_delay_us(&self, _us: u32) -> Result<(), i32> {
        Ok(())
    }
    /// Apply defaults for primary GPIO functions outside the ROM exclusion list.
    fn configure_gpio(&mut self, _rom: &[u8], _excluded: &[u8]) -> Result<(), i32> {
        Err(-95)
    }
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
    let bit_pos = super::rom_bit::locate_validated(rom)?;
    let hdr_sz = usize::from(rd8(rom, bit_pos + 8)?);
    let tok_sz = usize::from(rd8(rom, bit_pos + 9)?);
    let tok_cnt = usize::from(rd8(rom, bit_pos + 10)?);
    if tok_sz < 6 {
        return None;
    }
    for i in 0..tok_cnt {
        let off = bit_pos
            .checked_add(hdr_sz)?
            .checked_add(i.checked_mul(tok_sz)?)?;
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
pub fn parse_init_tables(rom: &[u8]) -> Result<InitTables, ExecError> {
    let bit_i = find_bit_entry(rom, b'I').ok_or(ExecError::MissingBitI)?;
    let base = usize::from(bit_i.offset);
    let len = usize::from(bit_i.length);
    if len < 2 {
        return Err(ExecError::MissingBitI);
    }
    let script_table = rd16(rom, base).ok_or(ExecError::Truncated(base as u16))?;
    let ptr_at = |rel: usize| -> Result<u16, ExecError> {
        if len >= rel + 2 {
            let off = base + rel;
            rd16(rom, off).ok_or(ExecError::Truncated(off as u16))
        } else {
            Ok(0)
        }
    };
    Ok(InitTables {
        offset: bit_i.offset,
        length: bit_i.length,
        script_table,
        macro_index_table: ptr_at(0x02)?,
        macro_table: ptr_at(0x04)?,
        condition_table: ptr_at(0x06)?,
        io_condition_table: ptr_at(0x08)?,
        io_flag_condition_table: ptr_at(0x0a)?,
        function_table: ptr_at(0x0c)?,
        extra_script: ptr_at(0x0e)?,
        xlat_table: ptr_at(0x10)?,
    })
}

/// Returns the `index`-th `u16` script pointer from `BIT 'I'` (`0` terminates).
pub fn init_script_ptr(rom: &[u8], tables: &InitTables, index: usize) -> Result<u16, ExecError> {
    if tables.script_table == 0 {
        return Ok(0);
    }
    let off = usize::from(tables.script_table).saturating_add(index.saturating_mul(2));
    rd16(rom, off).ok_or(ExecError::Truncated(off as u16))
}

pub fn ramcfg_index(rom: &[u8], strap: u8) -> Result<u8, ExecError> {
    let Some(bit_m) = find_bit_entry(rom, b'M') else {
        return Ok(strap);
    };
    let off = usize::from(bit_m.offset);
    let mut xlat = 0u16;
    if bit_m.version == 1 && bit_m.length >= 5 {
        let xlat_off = off + 3;
        xlat = rd16(rom, xlat_off).ok_or(ExecError::Truncated(xlat_off as u16))?;
    } else if bit_m.version == 2 && bit_m.length >= 3 {
        if bit_m.length >= 7 {
            // A nonzero pointer declares a strap table: an unreadable pointer or
            // header must fail rather than fall back to an inferred group.
            let m0203 = rd16(rom, off + 3).ok_or(ExecError::Truncated((off + 3) as u16))?;
            if m0203 != 0 {
                let base = usize::from(m0203);
                let version = rd8(rom, base).ok_or(ExecError::Truncated(base as u16))?;
                if version == 0x10 {
                    let hdr = usize::from(
                        rd8(rom, base + 1).ok_or(ExecError::Truncated((base + 1) as u16))?,
                    );
                    let len = usize::from(
                        rd8(rom, base + 2).ok_or(ExecError::Truncated((base + 2) as u16))?,
                    );
                    let cnt = usize::from(
                        rd8(rom, base + 3).ok_or(ExecError::Truncated((base + 3) as u16))?,
                    );
                    let tbl_type =
                        rd8(rom, base + 4).ok_or(ExecError::Truncated((base + 4) as u16))?;
                    if tbl_type == 0x00 && len >= 2 {
                        let entries = usize::from(cnt)
                            .checked_mul(len)
                            .ok_or(ExecError::Truncated(base as u16))?;
                        let end = base
                            .checked_add(hdr)
                            .and_then(|start| start.checked_add(entries))
                            .ok_or(ExecError::Truncated(base as u16))?;
                        if rom.get(base..end).is_none() {
                            return Err(ExecError::Truncated(
                                rom.len().min(u16::MAX as usize) as u16
                            ));
                        }
                        for idx in 0..cnt {
                            let e = base + hdr + idx * len;
                            let b0 = rd8(rom, e).ok_or(ExecError::Truncated(e as u16))?;
                            let e_strap = (b0 & 0xf0) >> 4;
                            if e_strap == strap {
                                let b1 =
                                    rd8(rom, e + 1).ok_or(ExecError::Truncated((e + 1) as u16))?;
                                return Ok(b1 & 0x0f);
                            }
                        }
                    }
                }
            }
        }
        let xlat_off = off + 1;
        xlat = rd16(rom, xlat_off).ok_or(ExecError::Truncated(xlat_off as u16))?;
    }
    if xlat != 0 {
        let idx_off = usize::from(xlat) + usize::from(strap);
        rd8(rom, idx_off).ok_or(ExecError::Truncated(idx_off as u16))
    } else {
        Ok(strap)
    }
}

pub fn ramcfg_count(rom: &[u8]) -> Result<u8, ExecError> {
    let Some(bit_m) = find_bit_entry(rom, b'M') else {
        return Ok(0);
    };
    let off = usize::from(bit_m.offset);
    if bit_m.version == 1 && bit_m.length >= 5 {
        let count_off = off + 2;
        rd8(rom, count_off).ok_or(ExecError::Truncated(count_off as u16))
    } else if bit_m.version == 2 && bit_m.length >= 3 {
        rd8(rom, off).ok_or(ExecError::Truncated(off as u16))
    } else {
        Ok(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError {
    MissingBitI,
    Truncated(u16),
    UnknownOpcode { opcode: u8, offset: u16 },
    UnsupportedOpcode { opcode: u8, offset: u16 },
    InvalidOperand { opcode: u8, offset: u16 },
    DepthExceeded(u16),
    Io(i32),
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
        // Offset 0 is PMC_BOOT_0, which stock scripts read and write.
        Some(reg)
    }

    #[inline]
    fn rd32_reg(&mut self, reg: u32) -> Result<u32, ExecError> {
        if let Some(r) = self.nvreg(reg)
            && self.is_exec()
        {
            self.io.read32(r).map_err(ExecError::Io)
        } else {
            Ok(0)
        }
    }

    #[inline]
    fn wr32_reg(&mut self, reg: u32, val: u32) -> Result<(), ExecError> {
        if let Some(r) = self.nvreg(reg)
            && self.is_exec()
        {
            self.io.write32(r, val).map_err(ExecError::Io)
        } else {
            Ok(())
        }
    }

    /// Byte-lane write through the 32-bit register window: read-modify-write the
    /// aligned word so neighboring bytes are preserved.
    #[inline]
    fn wr8_reg(&mut self, reg: u32, value: u8) -> Result<(), ExecError> {
        let aligned = reg & !3;
        let shift = (reg & 3) * 8;
        let current = self.rd32_reg(aligned)?;
        let mask = 0xffu32 << shift;
        self.wr32_reg(aligned, (current & !mask) | (u32::from(value) << shift))
    }

    #[inline]
    fn mask_reg(&mut self, reg: u32, mask: u32, val: u32) -> Result<u32, ExecError> {
        if let Some(r) = self.nvreg(reg)
            && self.is_exec()
        {
            let tmp = self.io.read32(r).map_err(ExecError::Io)?;
            self.io
                .write32(r, (tmp & !mask) | val)
                .map_err(ExecError::Io)?;
            Ok(tmp)
        } else {
            Ok(0)
        }
    }

    fn condition_met(&mut self, cond: u8) -> Result<bool, ExecError> {
        let tbl = usize::from(self.tables.condition_table);
        if tbl == 0 {
            return Ok(false);
        }
        let base = tbl + usize::from(cond) * 12;
        let reg = rd32(self.rom, base).ok_or(ExecError::Truncated(base as u16))?;
        let msk = rd32(self.rom, base + 4).ok_or(ExecError::Truncated((base + 4) as u16))?;
        let val = rd32(self.rom, base + 8).ok_or(ExecError::Truncated((base + 8) as u16))?;
        Ok((self.rd32_reg(reg)? & msk) == val)
    }

    fn ram_restrict(&mut self) -> Result<u8, ExecError> {
        if self.ramcfg == 0 {
            let strap = ((self.io.read32(0x0010_1000).map_err(ExecError::Io)? & 0x3c) >> 2) as u8;
            let idx = ramcfg_index(self.rom, strap)?;
            self.ramcfg = 0x8000_0000 | u32::from(idx);
        }
        Ok((self.ramcfg & 0x7fff_ffff) as u8)
    }

    fn shift_val(val: u32, shift: u8, opcode: u8, offset: u16) -> Result<u32, ExecError> {
        if (shift & 0x80) != 0 {
            let cnt = 0x100u32 - u32::from(shift);
            if cnt >= 32 {
                return Err(ExecError::InvalidOperand { opcode, offset });
            }
            Ok(val << cnt)
        } else {
            let cnt = u32::from(shift);
            if cnt >= 32 {
                return Err(ExecError::InvalidOperand { opcode, offset });
            }
            Ok(val >> cnt)
        }
    }

    fn xlat_lookup(&self, index: u8, offset: u8) -> Result<u8, ExecError> {
        let tbl = usize::from(self.tables.xlat_table);
        if tbl == 0 {
            return Ok(0);
        }
        let entry_off = tbl + usize::from(index) * 2;
        let data = rd16(self.rom, entry_off).ok_or(ExecError::Truncated(entry_off as u16))?;
        if data == 0 {
            return Ok(0);
        }
        let val_off = usize::from(data) + usize::from(offset);
        rd8(self.rom, val_off).ok_or(ExecError::Truncated(val_off as u16))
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
            let op_off = off as u16;
            let op = rd8(self.rom, off).ok_or(ExecError::Truncated(op_off))?;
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
                    if self.repend == self.repeat {
                        return Err(ExecError::InvalidOperand {
                            opcode: op,
                            offset: op_off,
                        });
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
                    self.mask_reg(reg, mask, 0)?;
                }
                0x48 => {
                    // INIT_OR_REG
                    let reg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mask = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    self.mask_reg(reg, 0, mask)?;
                }
                0x53 => {
                    // INIT_ZM_CR: CRTC register write. After reading the VGA alias at
                    // BAR0 0x619000 the original updates the CRTC register file at
                    // 0x619400 + index with a read-modify-write of the selected byte
                    // (stock 580 trace on GM107: index 0x3f -> RMW word 0x61943c).
                    let index = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let data = rd8(self.rom, off + 2).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        let alias = self.rd32_reg(0x0061_9000)?;
                        if alias != u32::MAX && (alias >> 20) != 0xbad {
                            self.wr8_reg(0x0061_9400 + u32::from(index), data)?;
                        }
                    }
                }
                0x56 => {
                    // INIT_CONDITION_TIME
                    let cond = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let retry = rd8(self.rom, off + 2).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        let wait = (u32::from(retry) * 50).min(100);
                        let mut met = false;
                        for _ in 0..wait {
                            if self.condition_met(cond)? {
                                met = true;
                                break;
                            }
                            self.io.delay_us(20_000).map_err(ExecError::Io)?;
                        }
                        if !met {
                            // Stock turns execution off when the retries run out and
                            // continues with the next opcode (`init_exec_set(false)`).
                            self.set_exec(false);
                        }
                    }
                }
                0x57 => {
                    // INIT_LTIME
                    let msec = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        self.io
                            .delay_us(u32::from(msec) * 1000)
                            .map_err(ExecError::Io)?;
                    }
                }
                0x58 => {
                    // INIT_ZM_REG_SEQUENCE
                    let mut base =
                        rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let count = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 6;
                    // The whole payload is checked before the first write, so a
                    // truncated sequence applies nothing.
                    let end = off
                        .checked_add(usize::from(count) * 4)
                        .ok_or(ExecError::Truncated(off as u16))?;
                    if self.rom.get(off..end).is_none() {
                        return Err(ExecError::Truncated(off as u16));
                    }
                    if self.is_exec() {
                        self.steps = self.steps.saturating_add(usize::from(count));
                        if self.steps > 100_000 {
                            return Err(ExecError::DepthExceeded(op_off));
                        }
                        for _ in 0..count {
                            let data =
                                rd32(self.rom, off).ok_or(ExecError::Truncated(off as u16))?;
                            off += 4;
                            self.wr32_reg(base, data)?;
                            base = base.wrapping_add(4);
                        }
                    } else {
                        off = end;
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
                    let raw = self.rd32_reg(sreg)?;
                    let data = Self::shift_val(raw, shift, op, op_off)?;
                    self.mask_reg(dreg, !dmask, (data & smask) ^ sxor)?;
                }
                0x65 => {
                    // INIT_RESET
                    let reg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let data1 = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let data2 = rd32(self.rom, off + 9).ok_or(ExecError::Truncated(off as u16))?;
                    off += 13;
                    self.io.check_delay_us(10).map_err(ExecError::Io)?;
                    self.force_exec(true);
                    let savepci19 = match self.mask_reg(0x0000_184c, 0x0000_0f00, 0) {
                        Ok(val) => val,
                        Err(e) => {
                            self.force_exec(false);
                            return Err(e);
                        }
                    };
                    let res = (|| -> Result<(), ExecError> {
                        self.wr32_reg(reg, data1)?;
                        self.io.delay_us(10).map_err(ExecError::Io)?;
                        self.wr32_reg(reg, data2)?;
                        Ok(())
                    })();
                    let restore_res = self.wr32_reg(0x0000_184c, savepci19);
                    let clear_res = self.mask_reg(0x0000_1850, 0x0000_0001, 0);
                    self.force_exec(false);
                    res?;
                    restore_res?;
                    clear_res?;
                }
                0x6b => {
                    // INIT_SUB
                    let index = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 2;
                    if self.is_exec() {
                        let addr = init_script_ptr(self.rom, &self.tables, usize::from(index))?;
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
                    self.mask_reg(reg, !mask, data)?;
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
                    if (self.rd32_reg(0x0010_1000)? & mask) != val {
                        self.set_exec(false);
                    }
                }
                0x74 => {
                    // INIT_TIME
                    let usec = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 3;
                    if self.is_exec() {
                        self.io.delay_us(u32::from(usec)).map_err(ExecError::Io)?;
                    }
                }
                0x75 => {
                    // INIT_CONDITION
                    let cond = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    off += 2;
                    if !self.condition_met(cond)? {
                        self.set_exec(false);
                    }
                }
                0x77 => {
                    // INIT_ZM_REG16
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let data = rd16(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 7;
                    self.wr32_reg(addr, u32::from(data))?;
                }
                0x7a => {
                    // INIT_ZM_REG
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let data = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    self.wr32_reg(addr, data)?;
                }
                0x69 => {
                    // INIT_IO: 5-byte operand (port u16, mask u8, data u8). The VGA
                    // enable ports are not BAR0 registers: stock makes no BAR0
                    // access for them in the GTX 750 Ti cold-POST capture. Any
                    // other port needs real I/O-port access, which this executor
                    // has no channel for, so it is refused instead of guessed.
                    let port = rd16(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let _mask = rd8(self.rom, off + 3).ok_or(ExecError::Truncated(off as u16))?;
                    let _data = rd8(self.rom, off + 4).ok_or(ExecError::Truncated(off as u16))?;
                    off += 5;
                    if self.is_exec() && port != 0x03c3 && port != 0x03c2 {
                        return Err(ExecError::UnsupportedOpcode {
                            opcode: op,
                            offset: op_off,
                        });
                    }
                }
                0x8c | 0x8d | 0x92 => {
                    // RESET_BEGUN / RESET_END / RESERVED(1B)
                    off += 1;
                }
                0x8e => {
                    // INIT_GPIO
                    if self.is_exec() {
                        return Err(ExecError::UnsupportedOpcode {
                            opcode: op,
                            offset: op_off,
                        });
                    }
                    off += 1;
                }
                0x8f => {
                    // INIT_RAM_RESTRICT_ZM_REG_GROUP
                    let mut addr =
                        rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let incr = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let num = rd8(self.rom, off + 6).ok_or(ExecError::Truncated(off as u16))?;
                    off += 7;
                    let count = ramcfg_count(self.rom)?;
                    let index = if self.is_exec() {
                        let idx = self.ram_restrict()?;
                        if idx >= count {
                            return Err(ExecError::InvalidOperand {
                                opcode: op,
                                offset: op_off,
                            });
                        }
                        Some(usize::from(idx))
                    } else {
                        None
                    };
                    let group_words = usize::from(count);
                    let words = usize::from(num) * group_words;
                    let end = off
                        .checked_add(words * 4)
                        .ok_or(ExecError::Truncated(off as u16))?;
                    // The declared payload is checked before it is counted, read
                    // or skipped: a short group is Truncated in both modes.
                    if self.rom.get(off..end).is_none() {
                        return Err(ExecError::Truncated(off as u16));
                    }
                    if let Some(index) = index {
                        // Operand work counts against the execution limit, not
                        // only the opcode dispatch.
                        self.steps = self.steps.saturating_add(words);
                        if self.steps > 100_000 {
                            return Err(ExecError::DepthExceeded(off as u16));
                        }
                        for _ in 0..num {
                            let data = rd32(self.rom, off + index * 4)
                                .ok_or(ExecError::Truncated(off as u16))?;
                            self.wr32_reg(addr, data)?;
                            addr = addr.wrapping_add(u32::from(incr));
                            off += group_words * 4;
                        }
                    } else {
                        off = end;
                    }
                }
                0x90 => {
                    // INIT_COPY_ZM_REG
                    let sreg = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let dreg = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 9;
                    let val = self.rd32_reg(sreg)?;
                    self.wr32_reg(dreg, val)?;
                }
                0x91 => {
                    // INIT_ZM_REG_GROUP
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let count = rd8(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    off += 6;
                    let end = off
                        .checked_add(usize::from(count) * 4)
                        .ok_or(ExecError::Truncated(off as u16))?;
                    if self.rom.get(off..end).is_none() {
                        return Err(ExecError::Truncated(off as u16));
                    }
                    for _ in 0..count {
                        let data = rd32(self.rom, off).ok_or(ExecError::Truncated(off as u16))?;
                        off += 4;
                        self.wr32_reg(addr, data)?;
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
                    let raw = self.rd32_reg(saddr)?;
                    let idx_off =
                        (Self::shift_val(raw, sshift, op, op_off)? & u32::from(smask)) as u8;
                    let xlat_val = self.xlat_lookup(index, idx_off)?;
                    let data = u32::from(xlat_val)
                        .checked_shl(u32::from(shift))
                        .unwrap_or(0);
                    self.mask_reg(daddr, !dmask, data)?;
                }
                0x97 => {
                    // INIT_ZM_MASK_ADD
                    let addr = rd32(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let mask = rd32(self.rom, off + 5).ok_or(ExecError::Truncated(off as u16))?;
                    let add = rd32(self.rom, off + 9).ok_or(ExecError::Truncated(off as u16))?;
                    off += 13;
                    let cur = self.rd32_reg(addr)?;
                    let next = (cur & mask) | (cur.wrapping_add(add) & !mask);
                    self.wr32_reg(addr, next)?;
                }
                0xaa => {
                    // INIT_RESERVED (4 bytes)
                    off += 4;
                }
                0xa9 => {
                    // INIT_GPIO_NE: the caller programs the primary DCB GPIO defaults,
                    // excluding the listed ROM functions. A truncated operand must not
                    // change GPIO state.
                    let count = rd8(self.rom, off + 1).ok_or(ExecError::Truncated(off as u16))?;
                    let end = off + 2 + usize::from(count);
                    let excluded = self
                        .rom
                        .get(off + 2..end)
                        .ok_or(ExecError::Truncated(op_off))?;
                    if self.is_exec() {
                        self.io.configure_gpio(self.rom, excluded).map_err(|err| {
                            if err == -95 {
                                ExecError::UnsupportedOpcode {
                                    opcode: op,
                                    offset: op_off,
                                }
                            } else {
                                ExecError::Io(err)
                            }
                        })?;
                    }
                    off = end;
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
    let tables = parse_init_tables(rom)?;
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
        let ptr = init_script_ptr(rom, &tables, idx)?;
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
        fn read32(&mut self, reg: u32) -> Result<u32, i32> {
            Ok(if reg == 0x0010_1000 { self.strap } else { 0 })
        }
        fn write32(&mut self, reg: u32, val: u32) -> Result<(), i32> {
            if self.nwrites < self.writes.len() {
                self.writes[self.nwrites] = (reg, val);
                self.nwrites += 1;
            }
            Ok(())
        }
        fn delay_us(&mut self, _us: u32) -> Result<(), i32> {
            Ok(())
        }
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
        seal_bit_header(&mut rom);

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
    fn zm_cr_writes_vga_crtc_bytes_in_place() {
        let mut rom = make_bit_i_rom(0x90);
        // script[0] at 0x90: INIT_ZM_CR (0x53) index 0x11 data 0x22, INIT_DONE
        rom[0x90] = 0x53;
        rom[0x91] = 0x11;
        rom[0x92] = 0x22;
        rom[0x93] = 0x71;

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            // All registers read 0, so the byte writes are the whole word.
            strap: 0,
        };
        exec_post(&rom, &mut io).unwrap();
        assert_eq!(io.nwrites, 1);
        assert_eq!(io.writes[0], (0x0061_9410, 0x2200));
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
        seal_bit_header(&mut rom);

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
    fn repeat_without_end_repeat_fails_after_one_body() {
        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x33;
        rom[0x91] = 1;
        rom[0x92] = 0x7a;
        rom[0x93..0x97].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x97..0x9b].copy_from_slice(&0x11u32.to_le_bytes());
        rom[0x9b] = 0x71;
        seal_bit_header(&mut rom);

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::InvalidOperand {
                opcode: 0x33,
                offset: 0x90,
            })
        );
        assert_eq!(io.nwrites, 1);
    }

    #[test]
    fn zm_reg_sequence_counts_each_write_against_execution_budget() {
        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x33;
        rom[0x91] = 255;
        rom[0x92] = 0x33;
        rom[0x93] = 255;
        rom[0x94] = 0x58;
        rom[0x95..0x99].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x99] = 2;
        rom[0x9a..0xa2].copy_from_slice(&[0; 8]);
        rom[0xa2] = 0x36;
        rom[0xa3] = 0x36;
        seal_bit_header(&mut rom);

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert!(matches!(
            exec_post(&rom, &mut io),
            Err(ExecError::DepthExceeded(_))
        ));
        assert!(io.nwrites <= 8);
    }

    #[test]
    fn find_bit_entry_skips_bad_checksum_decoy() {
        let mut rom = [0u8; 512];
        for start in [0x20, 0x80] {
            rom[start..start + 6].copy_from_slice(b"\xff\xb8BIT\0");
            rom[start + 8] = 12;
            rom[start + 9] = 6;
            rom[start + 10] = 1;
            let token = start + 12;
            rom[token] = b'I';
            rom[token + 1] = 2;
            rom[token + 2..token + 4].copy_from_slice(&0x12u16.to_le_bytes());
            rom[token + 4..token + 6].copy_from_slice(&0x100u16.to_le_bytes());
        }
        // The first signature is an invalid-checksum decoy.
        seal_bit_header_at(&mut rom, 0x80);
        assert_eq!(find_bit_entry(&rom, b'I').unwrap().offset, 0x100);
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

        seal_bit_header(&mut rom);

        assert_eq!(ramcfg_count(&rom).unwrap(), 8);
        assert_eq!(ramcfg_index(&rom, 5), Ok(2));
        assert_eq!(ramcfg_index(&rom, 3), Ok(1));
        assert_eq!(
            ramcfg_index(&rom[..0x88], 5),
            Err(ExecError::Truncated(0x88))
        );
        // A nonzero pointer whose target cannot be read is an error, not a
        // reason to infer the group from the xlat table.
        assert_eq!(
            ramcfg_index(&rom[..0x80], 5),
            Err(ExecError::Truncated(0x80))
        );
        // A readable zero pointer falls back to the legacy v2 xlat table while
        // preserving the M token's declared version and length.
        rom[0x63..0x65].fill(0);
        let mut fallback = [0u8; 0x710];
        fallback[..rom.len()].copy_from_slice(&rom);
        fallback[0x63..0x65].fill(0);
        fallback[0x61..0x63].copy_from_slice(&0x90u16.to_le_bytes());
        fallback[0x95] = 0x0b; // xlat[strap 5] => group 11
        seal_bit_header(&mut fallback);
        assert_eq!(ramcfg_index(&fallback, 5), Ok(0x0b));
    }

    #[test]
    fn m0203_validates_full_declared_table_before_matching() {
        let mut rom = [0u8; 256];
        rom[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\0");
        rom[0x28] = 12;
        rom[0x29] = 6;
        rom[0x2a] = 1;
        let token = 0x2c;
        rom[token] = b'M';
        rom[token + 1] = 2;
        rom[token + 2..token + 4].copy_from_slice(&7u16.to_le_bytes());
        rom[token + 4..token + 6].copy_from_slice(&0x60u16.to_le_bytes());
        rom[0x60] = 8;
        rom[0x63..0x65].copy_from_slice(&0x80u16.to_le_bytes());
        rom[0x80..0x85].copy_from_slice(&[0x10, 5, 2, 2, 0]);
        rom[0x85..0x89].copy_from_slice(&[0x50, 2, 0x30, 1]);
        seal_bit_header(&mut rom);
        assert_eq!(
            ramcfg_index(&rom[..0x88], 5),
            Err(ExecError::Truncated(0x88))
        );
    }

    #[test]
    fn ram_group_reads_only_the_selected_word() {
        let mut rom = make_bit_i_rom(0x90);
        rom[0x2a] = 2; // a second token, 6 bytes each
        rom[0x32] = b'M';
        rom[0x33] = 2;
        rom[0x34..0x36].copy_from_slice(&7u16.to_le_bytes());
        rom[0x36..0x38].copy_from_slice(&0x70u16.to_le_bytes());
        rom[0x70] = 2; // ramcfg_count
        rom[0x71..0x73].copy_from_slice(&0x78u16.to_le_bytes()); // xlat table
        rom[0x78] = 0;
        rom[0x79] = 1;
        // INIT_RAM_RESTRICT_ZM_REG_GROUP: addr 0x00100000, incr 0, num 1, two words.
        rom[0x90] = 0x8f;
        rom[0x91..0x95].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x95] = 0;
        rom[0x96] = 1;
        rom[0x97..0x9b].copy_from_slice(&0x1111_1111u32.to_le_bytes());
        rom[0x9b..0x9f].copy_from_slice(&0x2222_2222u32.to_le_bytes());
        rom[0x9f] = 0x71;
        seal_bit_header(&mut rom);

        // Strap bits are 5:2 of 0x101000, so raw 4 selects xlat index 1.
        for (strap, expected) in [(0u32, 0x1111_1111u32), (4, 0x2222_2222)] {
            let mut io = MockIo {
                writes: [(0, 0); 8],
                nwrites: 0,
                strap,
            };
            exec_post(&rom, &mut io).unwrap();
            assert_eq!(io.nwrites, 1);
            assert_eq!(io.writes[0], (0x0010_0000, expected));
        }

        // A short group is Truncated before any write, even when the payload
        // would only be read for one destination.
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(
            exec_post(&rom[..0x9b], &mut io),
            Err(ExecError::Truncated(0x97))
        );
        assert_eq!(io.nwrites, 0);
    }

    #[test]
    fn init_io_vga_enable_ports_make_no_bar0_access() {
        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x69;
        rom[0x91] = 0xc3; // port 0x03c3
        rom[0x92] = 0x03;
        rom[0x93] = 0x0f;
        rom[0x94] = 0x01;
        rom[0x95] = 0x7a; // INIT_ZM_REG, reached after the INIT_IO
        rom[0x96..0x9a].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x9a..0x9e].copy_from_slice(&0x55u32.to_le_bytes());
        rom[0x9e] = 0x71;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        exec_post(&rom, &mut io).unwrap();
        assert_eq!(io.nwrites, 1);
        assert_eq!(io.writes[0], (0x0010_0000, 0x55));

        // A port that would need real I/O-port access is refused, not guessed.
        rom[0x91] = 0xd4;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::UnsupportedOpcode {
                opcode: 0x69,
                offset: 0x90,
            })
        );
        assert_eq!(io.nwrites, 0);
    }

    #[test]
    fn zero_offset_register_is_pmc_boot0() {
        let mut rom = make_bit_i_rom(0x90);
        // INIT_NV_REG reg 0, mask 0xffff0000, data 0x1234.
        rom[0x90] = 0x6e;
        rom[0x91..0x95].copy_from_slice(&0u32.to_le_bytes());
        rom[0x95..0x99].copy_from_slice(&0xffff_0000u32.to_le_bytes());
        rom[0x99..0x9d].copy_from_slice(&0x1234u32.to_le_bytes());
        rom[0x9d] = 0x71;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        exec_post(&rom, &mut io).unwrap();
        assert_eq!(io.nwrites, 1);
        assert_eq!(io.writes[0], (0, 0x1234));
    }

    #[test]
    fn zm_reg_writes_the_rom_value_to_boot_registers() {
        let mut rom = make_bit_i_rom(0x90);
        // INIT_ZM_REG 0x200 = 0x2020: stock writes the ROM value, without OR-ing bit 0.
        rom[0x90] = 0x7a;
        rom[0x91..0x95].copy_from_slice(&0x200u32.to_le_bytes());
        rom[0x95..0x99].copy_from_slice(&0x2020u32.to_le_bytes());
        rom[0x99] = 0x71;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        exec_post(&rom, &mut io).unwrap();
        assert_eq!(io.nwrites, 1);
        assert_eq!(io.writes[0], (0x200, 0x2020));
    }

    #[test]
    fn condition_time_expiry_turns_execution_off() {
        let mut rom = make_bit_i_rom(0x90);
        // INIT_CONDITION_TIME cond 3, retry 1: the test ROM has no condition table,
        // so the condition is never met and the retries run out.
        rom[0x90] = 0x56;
        rom[0x91] = 0x03;
        rom[0x92] = 0x01;
        // INIT_ZM_REG after the expiry must not write.
        rom[0x93] = 0x7a;
        rom[0x94..0x98].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x98..0x9c].copy_from_slice(&0x55u32.to_le_bytes());
        rom[0x9c] = 0x71;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        exec_post(&rom, &mut io).unwrap();
        assert_eq!(io.nwrites, 0);
    }

    #[test]
    fn truncated_register_sequence_applies_no_writes() {
        let mut rom = make_bit_i_rom(0x90);
        // INIT_ZM_REG_SEQUENCE: base 0x00100000, count 2, one word present.
        rom[0x90] = 0x58;
        rom[0x91..0x95].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x95] = 2;
        rom[0x96..0x9a].copy_from_slice(&0x1111_1111u32.to_le_bytes());
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(
            exec_post(&rom[..0x9a], &mut io),
            Err(ExecError::Truncated(0x96))
        );
        assert_eq!(io.nwrites, 0);
    }

    fn make_bit_i_rom(script_off: u16) -> [u8; 256] {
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
        rom[0x80..0x82].copy_from_slice(&script_off.to_le_bytes());
        seal_bit_header(&mut rom);
        rom
    }

    fn seal_bit_header(rom: &mut [u8]) {
        seal_bit_header_at(rom, 0x20);
    }

    fn seal_bit_header_at(rom: &mut [u8], start: usize) {
        let size = usize::from(rom[start + 8]);
        rom[start + 11] = 0;
        let sum = rom[start..start + size]
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        rom[start + 11] = 0u8.wrapping_sub(sum);
    }

    #[test]
    fn truncated_script_list_returns_error() {
        // Script table at 0x80 has 1 pointer (0x90), then ROM ends at 0x82 without a 0 terminator.
        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x71; // INIT_DONE
        let slice = &rom[..0x82];
        let tables = parse_init_tables(slice).unwrap();
        assert_eq!(init_script_ptr(slice, &tables, 0), Ok(0x90));
        assert_eq!(
            init_script_ptr(slice, &tables, 1),
            Err(ExecError::Truncated(0x82))
        );
    }

    #[test]
    fn invalid_shift_count_returns_error_even_when_disabled() {
        let mut rom = make_bit_i_rom(0x90);
        // Disable execution via INIT_STRAP_CONDITION (0x101000 & 1 == 1, while strap=0)
        rom[0x90] = 0x73;
        rom[0x91..0x95].copy_from_slice(&1u32.to_le_bytes());
        rom[0x95..0x99].copy_from_slice(&1u32.to_le_bytes());
        // INIT_COPY_NV_REG with shift = 32 (invalid)
        rom[0x99] = 0x5f;
        rom[0x9a..0x9e].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x9e] = 32;
        rom[0xb0] = 0x71;

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::InvalidOperand {
                opcode: 0x5f,
                offset: 0x99,
            })
        );

        // Also test negative shift -32 (0xe0)
        rom[0x9e] = 0xe0;
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::InvalidOperand {
                opcode: 0x5f,
                offset: 0x99,
            })
        );
    }

    #[test]
    fn gpio_opcodes_return_unsupported_when_active() {
        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x8e; // INIT_GPIO
        rom[0x91] = 0x71;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::UnsupportedOpcode {
                opcode: 0x8e,
                offset: 0x90,
            })
        );

        // INIT_GPIO_NE needs the caller's primary GPIO service; without one the
        // executor refuses it before any GPIO write.
        rom[0x90] = 0xa9;
        rom[0x91] = 2;
        rom[0x94] = 0x71;
        io.nwrites = 0;
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::UnsupportedOpcode {
                opcode: 0xa9,
                offset: 0x90,
            })
        );
        assert_eq!(io.nwrites, 0);
    }

    #[test]
    fn gpio_ne_replays_primary_pin_defaults() {
        use crate::gpu::{registers::RegisterIo, vbios_devinit::gm107_gpio as gpio};
        use core::num::NonZeroU32;
        use nv_rs_abi::NvStatus;

        struct Replay<'a>(&'a [(bool, u32, u32)]);
        impl RegisterIo for Replay<'_> {
            fn read32(&mut self, reg: u32) -> Result<u32, NvStatus> {
                let (&(write, expected, value), rest) = self.0.split_first().unwrap();
                assert_eq!((write, expected), (false, reg));
                self.0 = rest;
                Ok(value)
            }
            fn write32(&mut self, reg: u32, value: u32) -> Result<(), NvStatus> {
                let (event, rest) = self.0.split_first().unwrap();
                assert_eq!(*event, (true, reg, value));
                self.0 = rest;
                Ok(())
            }
        }
        impl gpio::Io for Replay<'_> {
            fn begin_timeout(&mut self) -> Result<NonZeroU32, NvStatus> {
                Ok(NonZeroU32::MIN)
            }
            fn check_timeout(&mut self, _line: u32) -> Result<NvStatus, NvStatus> {
                unreachable!("the replay clears each trigger immediately")
            }
        }
        impl Io for Replay<'_> {
            fn read32(&mut self, _reg: u32) -> Result<u32, i32> {
                unreachable!("unexpected script MMIO read")
            }
            fn write32(&mut self, _reg: u32, _value: u32) -> Result<(), i32> {
                unreachable!("unexpected script MMIO write")
            }
            fn delay_us(&mut self, _us: u32) -> Result<(), i32> {
                unreachable!("unexpected script delay")
            }
            fn configure_gpio(&mut self, rom: &[u8], excluded: &[u8]) -> Result<(), i32> {
                let primary = gpio::PrimaryGpio::parse(rom).unwrap();
                assert_eq!(
                    primary.apply_defaults(self, excluded),
                    Ok(gpio::Outcome::Latched)
                );
                Ok(())
            }
        }

        let mut rom = make_bit_i_rom(0x90);
        rom[0x90..0x9c].copy_from_slice(&[
            0xa9, 9, 0x81, 0x04, 0x05, 0x06, 0x1a, 0x73, 0x74, 0x75, 0x76, 0x71,
        ]);
        rom[0x36] = 0xa0;
        rom[0xa0..0xa4].copy_from_slice(&[0x40, 23, 0, 8]);
        rom[0xa6..0xaa].copy_from_slice(&0x4edc_bdcbu32.to_le_bytes());
        rom[0xaa] = 0xc0;
        rom[0xc0..0xc6].copy_from_slice(&[0x41, 6, 6, 5, 0, 0]);
        let (entries, _) = rom[0xc6..0xe4].as_chunks_mut::<5>();
        for (slot, (pin, function, flags)) in entries.iter_mut().zip([
            (31, 0x44, 0x20),
            (0, 0x81, 0x30),
            (16, 0x09, 0x20),
            (14, 0x07, 0x30),
            (18, 0x51, 0x30),
            (15, 0x08, 0x30),
        ]) {
            *slot = [pin, function, 4, 0, flags];
        }

        // GPIO line reads and writes from the EVGA GM107 POST replay.
        let events = [
            (0xd648, 0x400e, 0x500e),
            (0xd64c, 0x400f, 0x500f),
            (0xd650, 0x4805e, 0x4805e),
            (0xd658, 0x12, 0x1012),
            (0xd68c, 0x1f, 0x1f),
        ]
        .map(|(reg, before, after)| {
            [
                (false, reg, before),
                (true, reg, after),
                (true, 0xd604, 1),
                (false, 0xd604, 0),
            ]
        });
        let mut io = Replay(events.as_flattened());
        assert_eq!(exec_post(&rom, &mut io), Ok(2));
        assert!(io.0.is_empty());
        assert_eq!(
            exec_post(&rom[..0x9a], &mut io),
            Err(ExecError::Truncated(0x90))
        );

        rom.copy_within(0x90..0x9c, 0x91);
        rom[0x90] = 0x38; // INIT_NOT
        assert_eq!(exec_post(&rom, &mut io), Ok(3));
    }

    #[test]
    fn ram_restrict_rejects_out_of_range_index() {
        let mut rom = [0u8; 256];
        rom[0x20..0x26].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[0x28] = 12;
        rom[0x29] = 6;
        rom[0x2a] = 2;
        let tok = 0x20 + 12;
        rom[tok] = b'I';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x12u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x60u16.to_le_bytes());
        rom[tok + 6] = b'M';
        rom[tok + 7] = 2;
        rom[tok + 8..tok + 10].copy_from_slice(&3u16.to_le_bytes());
        rom[tok + 10..tok + 12].copy_from_slice(&0x74u16.to_le_bytes());
        rom[0x74] = 2; // ramcfg_count = 2
        rom[0x60..0x62].copy_from_slice(&0x80u16.to_le_bytes());
        rom[0x80..0x82].copy_from_slice(&0x90u16.to_le_bytes());
        // INIT_RAM_RESTRICT_ZM_REG_GROUP(addr=0x100000, incr=4, num=1)
        rom[0x90] = 0x8f;
        rom[0x91..0x95].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x95] = 4;
        rom[0x96] = 1;
        rom[0x9f] = 0x71;
        seal_bit_header(&mut rom);

        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 2 << 2, // strap 2 -> index 2 >= count 2
        };
        assert_eq!(
            exec_post(&rom, &mut io),
            Err(ExecError::InvalidOperand {
                opcode: 0x8f,
                offset: 0x90,
            })
        );
    }

    #[test]
    fn io_failure_propagates_and_reset_cleans_up() {
        struct FailWriteIo {
            writes: [(u32, u32); 8],
            nwrites: usize,
            fail_reg: u32,
        }
        impl Io for FailWriteIo {
            fn read32(&mut self, reg: u32) -> Result<u32, i32> {
                Ok(if reg == 0x0000_184c { 0x1234_0500 } else { 0 })
            }
            fn write32(&mut self, reg: u32, val: u32) -> Result<(), i32> {
                if self.nwrites < self.writes.len() {
                    self.writes[self.nwrites] = (reg, val);
                    self.nwrites += 1;
                }
                if reg == self.fail_reg {
                    Err(-34)
                } else {
                    Ok(())
                }
            }
            fn delay_us(&mut self, _us: u32) -> Result<(), i32> {
                Ok(())
            }
        }

        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x65; // INIT_RESET
        rom[0x91..0x95].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x95..0x99].copy_from_slice(&1u32.to_le_bytes());
        rom[0x99..0x9d].copy_from_slice(&2u32.to_le_bytes());
        rom[0x9d] = 0x71;

        let mut io = FailWriteIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            fail_reg: 0x0010_0000,
        };
        assert_eq!(exec_post(&rom, &mut io), Err(ExecError::Io(-34)));
        // Verify savepci19 restore (0x184c) and 0x1850 cleanup still ran after 0x100000 failed.
        assert_eq!(io.writes[0], (0x0000_184c, 0x1234_0000));
        assert_eq!(io.writes[1], (0x0010_0000, 1));
        assert_eq!(io.writes[2], (0x0000_184c, 0x1234_0500));
        assert_eq!(io.writes[3], (0x0000_1850, 0));
    }

    #[test]
    fn truncated_condition_and_xlat_return_error() {
        let mut rom = make_bit_i_rom(0x90);
        // Set condition_table at BIT 'I' + 0x06 -> 0xfe (only 2 bytes left in 256-byte rom)
        rom[0x60 + 0x06..0x60 + 0x08].copy_from_slice(&0x00feu16.to_le_bytes());
        rom[0x90] = 0x75; // INIT_CONDITION 0
        rom[0x91] = 0;
        rom[0x92] = 0x71;
        let mut io = MockIo {
            writes: [(0, 0); 8],
            nwrites: 0,
            strap: 0,
        };
        assert_eq!(exec_post(&rom, &mut io), Err(ExecError::Truncated(0x00fe)));

        // Now test truncated xlat_lookup before write
        let mut rom2 = make_bit_i_rom(0x90);
        rom2[0x60 + 0x10..0x60 + 0x12].copy_from_slice(&0x00ffu16.to_le_bytes()); // xlat_table at 0xff (1 byte left)
        rom2[0x90] = 0x96; // INIT_XLAT
        rom2[0x91..0x95].copy_from_slice(&0x0010_1000u32.to_le_bytes());
        rom2[0x95] = 0;
        rom2[0x96] = 0x0f;
        rom2[0x97] = 0;
        rom2[0x98..0x9c].copy_from_slice(&0x0010_0004u32.to_le_bytes());
        rom2[0x9c..0xa0].copy_from_slice(&0xffff_00ffu32.to_le_bytes());
        rom2[0xa0] = 8;
        rom2[0xa1] = 0x71;
        assert_eq!(exec_post(&rom2, &mut io), Err(ExecError::Truncated(0x00ff)));
        assert_eq!(io.nwrites, 0);
    }

    #[test]
    fn reset_checks_delay_budget_before_writing_and_disabled_ram_restrict_skips_strap() {
        struct BudgetIo {
            writes: usize,
            reads: usize,
        }
        impl Io for BudgetIo {
            fn read32(&mut self, _reg: u32) -> Result<u32, i32> {
                self.reads += 1;
                Err(-5)
            }
            fn write32(&mut self, _reg: u32, _val: u32) -> Result<(), i32> {
                self.writes += 1;
                Ok(())
            }
            fn delay_us(&mut self, _us: u32) -> Result<(), i32> {
                Ok(())
            }
            fn check_delay_us(&self, _us: u32) -> Result<(), i32> {
                Err(-110)
            }
        }

        let mut rom = make_bit_i_rom(0x90);
        rom[0x90] = 0x65; // INIT_RESET
        rom[0x91..0x95].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom[0x9d] = 0x71;
        let mut io = BudgetIo {
            writes: 0,
            reads: 0,
        };
        assert_eq!(exec_post(&rom, &mut io), Err(ExecError::Io(-110)));
        assert_eq!(io.writes, 0);
        assert_eq!(io.reads, 0);

        // Disabled INIT_RAM_RESTRICT_ZM_REG_GROUP must not read strap
        let mut rom2 = make_bit_i_rom(0x90);
        rom2[0x90] = 0x73; // INIT_STRAP_CONDITION (disabled when strap=0)
                           // Wait: INIT_STRAP_CONDITION reads 0x101000 when is_exec() is true! Use INIT_CONDITION on cond_table=0 instead:
        rom2[0x90] = 0x75; // INIT_CONDITION 0 (table=0 -> false, no MMIO read)
        rom2[0x91] = 0;
        rom2[0x92] = 0x8f; // INIT_RAM_RESTRICT_ZM_REG_GROUP (count=0, num=1)
        rom2[0x93..0x97].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        rom2[0x97] = 4;
        rom2[0x98] = 1;
        rom2[0x99] = 0x72; // INIT_RESUME
        rom2[0x9a] = 0x71; // INIT_DONE
        let mut io2 = BudgetIo {
            writes: 0,
            reads: 0,
        };
        assert!(exec_post(&rom2, &mut io2).is_ok());
        assert_eq!(io2.reads, 0);
    }
}
