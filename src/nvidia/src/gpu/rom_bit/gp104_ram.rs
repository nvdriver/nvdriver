//! GP104 posted physical function, single memory group (580.178.04).
use super::{find_bit_token, locate, table_slice, BitTokenEntry, BitTokenId};
use crate::gpu::{
    display::REG_PDISP_FUSE_1373A0,
    gddr5x_timings::{DramType, FBPA_FBIO_BROADCAST},
    gr_golden::is_pri_error,
    registers::RegisterIo,
};
use crate::le;
use nv_rs_abi::NvStatus;

const STRAP: u32 = 0x10ebb0;
const BOUNDS: NvStatus = NvStatus(0x37);

fn token_data(rom: &[u8], token: BitTokenEntry, packed_bytes: usize) -> Option<&[u8]> {
    rom.get(token.data_ptr as usize..)?.get(..packed_bytes)
}

struct VirtualFields<'a> {
    records: &'a [u8],
    stride: usize,
    count: usize,
}

impl<'a> VirtualFields<'a> {
    fn at(rom: &'a [u8], pointer: u32) -> Option<Self> {
        let data = rom.get(pointer as usize..)?;
        let header = data.get(..3)?;
        (pointer != 0).then_some(Self {
            records: &data[3..],
            stride: usize::from(header[1]),
            count: usize::from(header[2]),
        })
    }

    // Packed read size is independent of VBIOS stride; `index < self.count` guards trailing ROM.
    fn record(&self, index: usize, width: usize) -> Option<&[u8]> {
        let off = (index < self.count).then(|| index.checked_mul(self.stride))??;
        self.records.get(off..)?.get(..width)
    }
}

fn read_register(io: &mut impl RegisterIo, address: u32) -> Result<u32, NvStatus> {
    let v = io.read32(address)?;
    (!is_pri_error(v))
        .then_some(v)
        .ok_or(crate::rmapi::status::INVALID_STATE)
}

// _nv000354rm reads the V1 Virtual Fields token. With no decoded selector 5,
// the GP104 HAL _nv060177rm returns the low five bits of the memory strap.
fn read_strap(
    rom: &[u8],
    token: Option<BitTokenEntry>,
    io: &mut impl RegisterIo,
) -> Result<u32, NvStatus> {
    let direct = |io: &mut _| read_register(io, STRAP).map(|word| word & 31);
    // _nv037435rm reads the packed payload even when V1 declares fewer bytes.
    let pointers = token.and_then(|t| match (t.data_version, t.data_size) {
        (1, _) => token_data(rom, t, 6)
            .map(|d| (u32::from(le::idx::u16(d, 0)), u32::from(le::idx::u16(d, 2)))),
        (2, 12..) => token_data(rom, t, 12).map(|d| (le::idx::u32(d, 0), le::idx::u32(d, 4))),
        _ => None,
    });
    let Some((field_ptr, register_ptr)) = pointers else {
        return direct(io);
    };
    let Some((fields, registers)) =
        VirtualFields::at(rom, field_ptr).zip(VirtualFields::at(rom, register_ptr))
    else {
        return direct(io);
    };
    let mut value: Option<u32> = None;
    for i in 0..fields.count {
        let Some(field) = fields.record(i, 3) else {
            break;
        };
        let bits = le::idx::u16(field, 1);
        // _nv000354rm (0x266349..0x26638f) unpacks reg before filtering field[0], breaking on OOB.
        let Some(reg) = registers.record(usize::from(bits >> 10), 13) else {
            break;
        };
        if field[0] != 5 {
            continue;
        }
        let low = u32::from(bits & 31);
        let high = u32::from((bits >> 5) & 31);
        let class = reg[0] >> 5;
        let access_width = (reg[0] >> 3) & 3;
        let word = match (class, access_width) {
            (1, 2) => {
                let address = le::idx::u32(reg, 1);
                // _nv029027rm selects the FUSE aperture. On the posted P4 PF,
                // _nv029045rm checks JTAG status before reading the fuse word.
                if (0x21001..0x22000).contains(&address) {
                    read_register(io, REG_PDISP_FUSE_1373A0)?;
                }
                read_register(io, address)?
            }
            // These selectors reach the zero result in _nv000919rm.
            (0 | 3 | 6 | 7, _) | (_, 3) | (4 | 5, 1 | 2) => 0,
            // Other descriptors require narrow, indexed or VGA register access.
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        let width = high.wrapping_sub(low).wrapping_add(1);
        let mask = 1u64.wrapping_shl(width).wrapping_sub(1) as u32;
        let field_value = (word >> low) & mask;
        value = Some(value.unwrap_or(0).wrapping_shl(width) | field_value);
    }
    value.map_or_else(|| direct(io), Ok)
}

/// RAM technology cached by MemorySystem PreInitLocked for the posted P4.
/// Falls back to GP104's FBIO decoder if the memory table is missing; unknown is 0.
pub fn gp104_ram_type(rom: &[u8], io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let location = locate(rom, 0).map_err(|_| BOUNDS)?;
    if location.status != NvStatus::OK {
        return Err(location.status);
    }
    let virtual_token = find_bit_token(rom, location.offset, BitTokenId::Virtual)?;
    let memory_token = find_bit_token(rom, location.offset, BitTokenId::Memory)?;
    // _nv037435rm token errors propagated by _nv060116rm before MemorySystem RAM probe.
    if memory_token.is_some_and(|t| t.data_version == 3 && t.data_size < 33)
        || virtual_token.is_some_and(|t| t.data_version == 2 && t.data_size < 12)
    {
        return Err(NvStatus(0x40));
    }

    let mode = (read_register(io, FBPA_FBIO_BROADCAST)? & 15) as u8;
    // The GP104 binder stops at _nv045288rm; later chips add modes 12..15.
    let fallback = if mode < 12 {
        DramType::from_fbio_ddr_mode(mode).nv2080_ram_type()
    } else {
        0
    };
    let strap = read_strap(rom, virtual_token, io)?;
    let Some(memory) = memory_token else {
        return Ok(fallback);
    };
    // _nv037435rm (0x261bf4..0x261c15): v3 requires data_size >= 33, then unpacks "1b11d" (45 B).
    let packed_bytes = match (memory.data_version, memory.data_size) {
        (2, 13..15) => 13,
        (2, 15..29) => 15,
        (2, 29..) => 29,
        (3, 33..) => 45,
        _ => return Ok(fallback),
    };
    let Some(data) = token_data(rom, memory, packed_bytes) else {
        return Ok(fallback);
    };
    let pointer = if memory.data_version == 2 {
        u32::from(le::idx::u16(data, 3))
    } else {
        le::idx::u32(data, 5)
    };
    Ok((pointer != 0)
        .then(|| rom.get(pointer as usize..))
        .flatten()
        .and_then(|table| group_zero_ram_type(table, strap))
        .unwrap_or(fallback))
}

// _nv000180rm packed format selection; failed read falls back to FBIO, no match returns 0.
fn group_zero_ram_type(table: &[u8], strap: u32) -> Option<u32> {
    let h = table.get(..5)?;
    if h[0] != 0x10 || h[1] < 5 || !matches!(h[2], 4 | 5 | 7..=12 | 14) {
        return None;
    }
    let start = usize::from(h[1]);
    let stride = usize::from(h[2]);
    let entries = table_slice(table, 0, start, stride, usize::from(h[3]))?.get(start..)?;
    const TYPES: [u32; 16] = [3, 7, 11, 8, 12, 14, 15, 13, 16, 17, 18, 22, 20, 21, 0, 0];
    let mut populated = false;
    let mut selected = 0;
    for record in entries.chunks_exact(stride) {
        let kind = usize::from(record[0] & 15);
        if kind == 15 {
            continue;
        }
        populated = true;
        let group_and_strap = record.get(4).copied().unwrap_or(0);
        let number = (record[0] >> 4) | (group_and_strap & 16);
        if group_and_strap & 15 == 0 && u32::from(number) == strap {
            selected = TYPES[kind];
        }
    }
    populated.then_some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::status::INVALID_STATE;
    struct MockIo<'a>(&'a [(u32, u32)]);
    impl RegisterIo for MockIo<'_> {
        fn read32(&mut self, addr: u32) -> Result<u32, NvStatus> {
            let hit = self.0.iter().find(|(a, _)| *a == addr).map(|(_, v)| *v);
            hit.ok_or_else(|| panic!("unexpected read {addr:#x}"))
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("unexpected write");
        }
    }
    fn build_rom(tokens: &[(BitTokenId, u8, u16, u16)]) -> [u8; 256] {
        let mut rom = [0u8; 256];
        le::set::u16(&mut rom, 0x10, 0xb8ff);
        le::set::u32(&mut rom, 0x12, 0x0054_4942);
        le::idx::copy(&mut rom[0x18..0x1b], &[12, 6, tokens.len() as u8]);
        let sum = (0x10..0x1b).fold(0u8, |a, i| a.wrapping_add(rom[i]));
        rom[0x1b] = sum.wrapping_neg();
        for (i, &(id, ver, size, ptr)) in tokens.iter().enumerate() {
            let o = 0x1c + i * 6;
            le::idx::copy(&mut rom[o..o + 2], &[id as u8, ver]);
            le::set::u16(&mut rom, o + 2, size);
            le::set::u16(&mut rom, o + 4, ptr);
        }
        rom
    }
    #[test]
    fn direct_and_virtual_straps_stride_and_faults() {
        let (vreg, fuse, jtag) = (0x1234, 0x21004, REG_PDISP_FUSE_1373A0);
        let vtok = |v, sz, ptr| {
            Some(BitTokenEntry {
                id: b'V',
                data_version: v,
                data_size: sz,
                data_ptr: ptr,
            })
        };
        let s = |r: &[u8], t, io: &[(u32, u32)]| read_strap(r, t, &mut MockIo(io));
        let mut rom = [0u8; 64];
        le::idx::copy(&mut rom[1..5], &[8, 0, 24, 0]);
        le::idx::copy(&mut rom[8..14], &[1, 3, 1, 5, 0x80, 0]);
        le::idx::copy(&mut rom[24..28], &[1, 13, 1, 0x30]);
        le::set::u32(&mut rom, 28, vreg);
        let tok = vtok(1, 6, 1);
        for (t, addr) in [(None, STRAP), (tok, vreg)] {
            for err in [0xbad0_0103, u32::MAX] {
                assert_eq!(s(&rom, t, &[(addr, err)]), Err(INVALID_STATE));
            }
            assert_eq!(s(&rom, t, &[(addr, 3)]), Ok(3));
        }
        // Virtual v2 token (u32 pointers at +0/+4).
        le::set::u32(&mut rom, 48, 8);
        le::set::u32(&mut rom, 52, 24);
        assert_eq!(s(&rom, vtok(2, 12, 48), &[(vreg, 6)]), Ok(6));
        // Out-of-count register index (1 == count) within ROM must not read trailing MMIO.
        rom[40] = 0x30;
        le::set::u32(&mut rom, 41, 0xdead_beef);
        le::idx::copy(&mut rom[8..14], &[1, 3, 1, 5, 0x80, 0x04]);
        assert_eq!(s(&rom, tok, &[(STRAP, 9)]), Ok(9));
        // Stride > packed width (field 5>3, reg 15>13) decodes fuse aperture.
        le::idx::copy(&mut rom[8..16], &[1, 5, 1, 5, 0x82, 0x00, 0xaa, 0xbb]);
        le::idx::copy(&mut rom[24..28], &[1, 15, 1, 0x30]);
        le::set::u32(&mut rom, 28, fuse);
        assert_eq!(s(&rom, tok, &[(jtag, 0), (fuse, 0b1_0100)]), Ok(5));
        assert_eq!(s(&rom, tok, &[(jtag, 0xbad0_0001)]), Err(INVALID_STATE));
        le::idx::copy(&mut rom[8..17], &[1, 3, 2, 1, 0x00, 0xfc, 5, 0x80, 0x00]);
        assert_eq!(s(&rom, tok, &[(STRAP, 7)]), Ok(7));
    }
    #[test]
    fn ram_type_table_mapping_fallback_and_errors() {
        let ram = |r: &[u8], m, s| {
            gp104_ram_type(r, &mut MockIo(&[(FBPA_FBIO_BROADCAST, m), (STRAP, s)]))
        };
        assert_eq!(gp104_ram_type(&[0u8; 2], &mut MockIo(&[])), Err(BOUNDS));
        for tok in [
            (BitTokenId::Virtual, 2, 11, 0x40),
            (BitTokenId::Memory, 3, 32, 0x40),
        ] {
            assert_eq!(ram(&build_rom(&[tok]), 0, 0), Err(NvStatus(0x40)));
        }
        // Group 0 wins: GDDR5 (3->8), HBM2 (6->15), GDDR5X (8->16); group 1 ignored.
        let mut rom = build_rom(&[(BitTokenId::Memory, 2, 13, 0x40)]);
        le::set::u16(&mut rom, 0x43, 0x80);
        let rows = [
            0x10, 5, 5, 4, 0, 0x13, 0, 0, 0, 0, 0x26, 0, 0, 0, 0, 0x38, 0, 0, 0, 0, 0x48, 0, 0, 0,
            1,
        ];
        le::idx::copy(&mut rom[0x80..0x99], &rows);
        for (strap, want) in [(1, 8), (2, 15), (3, 16), (4, 0)] {
            assert_eq!(ram(&rom, 4, strap), Ok(want));
        }
        // Memory v3 (data_size=33, u32 ptr at +5): 45 B at EOF decodes, 44 B falls back.
        let mut v3 = build_rom(&[(BitTokenId::Memory, 3, 33, 211)]);
        le::set::u32(&mut v3, 216, 0x80);
        le::idx::copy(&mut v3[0x80..0x99], &rows);
        assert_eq!(ram(&v3, 4, 3), Ok(16));
        assert_eq!(ram(&v3[..255], 4, 3), Ok(8));
        // Unpopulated (kind=15) and missing memory token fall back to FBIO mode (< 12).
        le::idx::copy(&mut rom[0x80..0x8a], &[0x10, 5, 5, 1, 0, 0x1f, 0, 0, 0, 0]);
        for (mode, want) in [(4, 8), (7, 15), (8, 16), (12, 0)] {
            assert_eq!(ram(&rom, mode, 1), Ok(want));
        }
        assert_eq!(ram(&build_rom(&[]), 8, 0), Ok(16));
    }
}
