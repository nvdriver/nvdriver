//! Tesla P100 (GP100): the nine PERF/PMGR PMU board-object groups stock 580
//! builds from the card's VBIOS, plus their request and copy-out metadata.
//!
//! Scope: pure VBIOS encoding only. Nothing here touches a GPU register or a
//! PMU transport, and there is no caller yet. The VOLT/THERM/CLK super-surface
//! groups and Stage 5 upload wiring are not implemented here.
//!
//! Evidence: [O] — the group layouts, surface offsets and constants were
//! matched against the stock super-surface of Tesla P100-PCIE-16GB boards
//! (VBIOS 86.00.41.00.06) and their VBIOS PROM window; several table fields
//! are [O] constants (marked below). The table shapes use master's GP100
//! parsers: P-states 5.x (`VERSION 0x50`, header 10, entry 3, ten clocks at
//! 6 bytes) and base clocks 0x20 (`VERSION 0x20`, header 0x10 or 0x12, entry
//! 1, ten 4-byte sub-entries) from `gp100_perf_tables` and
//! `gp100_vbios_tables`; VFE 3.x (`VERSION 0x30`, header 7, 0x19-byte
//! variables and 0x18-byte equations) from `gp100_perf_tables`; voltage device
//! 1.x (`VERSION 0x10`, header 4, stride 24) from `gp100_voltage`; DCB 4.1
//! with its signature, its CCB 4.1 (which names the PMGR I2C port) and
//! external-device 4.0 tables follow the same conventions as
//! `gp100_vbios_tables` and `gp100_voltage`; power sensor table 2.0 and power
//! topology table 2.0 from the P100 power layout evidence. `Gp100Rom` only
//! locates the clock/voltage/perf tables and has no expansion remap, so this
//! module keeps its own BIT view for the PERF/PMGR slots while reusing
//! `rom_bit`, `pmu_rom_offset`, `contiguous_count`, `ClockBounds`/VFE
//! constants and `DOMAIN_COUNT`. The VBIOS view locates BIT 'P' v2 through
//! `rom_bit` and applies the `gr_level::vbios_expansion` remap through
//! `pmu_rom_offset`, like `gv100_pmu_tables::Vbios`.
//!
//! [A] The 0x27 header word 108000 is clock domain 0x17 in `_nv020519rm`.
//! [O] The class 0x2a configuration word and the remaining unexplained
//! constants are marked at their writes; the PMGR I2C port and transaction
//! config come from the card's DCB/CCB tables. Power Policy is 3.x; the
//! power-equation table's version byte is not established by the GP100 parser
//! evidence, so only its header, extent and entry shapes are checked.
//!
//! Every VBIOS read is bounds-checked: a table shape this code does not
//! understand yields `None`, never a panic. `emit` writes only inside the
//! group's region; a refused group may have been partly written.

use super::gp100_clock_tables::DOMAIN_COUNT;
use super::gp100_perf_tables::{
    ClockBounds, THERM_CHANNEL_DEVICE, THERM_DEVICE_GPU, THERM_DEVICE_INVALID,
};
use super::gv100_pmu_tables::{
    contiguous_count, i2c_transaction_config, pmu_rom_offset, pwr_poll_mask,
};
use super::rom_bit::{BitDirHeader, BitTokenId};
use super::rom_dcb::{self, DcbI2cEntry};
use super::vfe_table::{
    EQU_COMPARE, EQU_DISABLED, EQU_MINMAX, EQU_QUADRATIC, EQU_QUADRATIC_FXP, VAR_PRODUCT,
    VAR_SENSED_FUSE, VAR_SENSED_TEMP, VAR_VOLTAGE,
};
use crate::le;

/// One group as stock sends it: board-object class, super-surface offset of the group,
/// and the length of the region stock's command covers (zero-filled before writing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    pub class: u8,
    pub surface: u32,
    pub region: u32,
}

/// In stock command order (#1..#9 of the captured stream).
pub const GROUPS: [Group; 9] = [
    Group {
        class: 0x1c,
        surface: 0x1d_1130,
        region: 0x8410,
    },
    Group {
        class: 0x1b,
        surface: 0x1c_0200,
        region: 0x1_0f30,
    },
    Group {
        class: 0x19,
        surface: 0x1a_23b0,
        region: 0x1_de50,
    },
    Group {
        class: 0x1a,
        surface: 0x15_a2a0,
        region: 0x4_8110,
    },
    Group {
        class: 0x2a,
        surface: 0x01_b6e0,
        region: 0x210,
    },
    Group {
        class: 0x26,
        surface: 0x01_b0d0,
        region: 0x610,
    },
    Group {
        class: 0x27,
        surface: 0x01_32b0,
        region: 0x7e20,
    },
    Group {
        class: 0x28,
        surface: 0x02_03b0,
        region: 0x3240,
    },
    Group {
        class: 0x29,
        surface: 0x01_bcf0,
        region: 0x46c0,
    },
];

/// BIT 'P' v2 slot of the P-state table.
const PSTATE_TABLE: usize = 0x00;
const PSTATE_VERSION: u8 = 0x50;
const PSTATE_HEADER_BYTES: usize = 10;
const PSTATE_BASE_BYTES: usize = 3;
const PSTATE_DOMAIN_BYTES: usize = 6;
const MAX_PSTATES: usize = 16;

/// BIT 'P' v2 slot of the base-clock table stock sends as group 0x1b.
const VPSTATE_TABLE: usize = 0x38;
const VPSTATE_VERSION: u8 = 0x20;
const VPSTATE_HEADER_SIZES: [usize; 2] = [0x10, 0x12];
const VPSTATE_ENTRY_BYTES: usize = 1;
const VPSTATE_SUB_BYTES: usize = 4;
const VPSTATE_SUB_COUNT: usize = 10;
const MAX_VPSTATES: usize = 16;

/// BIT 'P' v2 slot of the VFE 3.x table.
const VFE_TABLE: usize = 0x20;
const VFE_VERSION: u8 = 0x30;
const VFE_HEADER_BYTES: usize = 7;
const VFE_VARIABLE_BYTES: usize = 0x19;
const VFE_EQUATION_BYTES: usize = 0x18;
const MAX_VFE_VARIABLES: usize = 16;
/// The equation dependency masks are 128-bit; GP100's reference VBIOS has 78
/// leading enabled equations.
const MAX_VFE_EQUATIONS: usize = 128;

/// BIT 'V' v1 VFIELD tables (`gp100_perf_tables::Vfe` shape).
const VFIELD_VERSION: u8 = 0x10;
const VFIELD_HEADER_BYTES: usize = 3;
const VFIELD_FIELD_BYTES: usize = 3;
const VFIELD_REGISTER_BYTES: usize = 13;
const MAX_VFIELD_FIELDS: usize = 32;
const MAX_VFIELD_REGISTERS: usize = 16;

/// BIT 'P' v2 slots and 1.x shapes of the thermal device (+0x14) and channel
/// (+0x48) tables (`gp100_perf_tables::Thermal`).
const THERM_DEVICE_TABLE: usize = 0x14;
const THERM_CHANNEL_TABLE: usize = 0x48;
const THERM_VERSION: u8 = 0x10;
const THERM_DEVICE_HEADER_BYTES: usize = 4;
const THERM_DEVICE_BYTES: usize = 3;
const THERM_CHANNEL_HEADER_BYTES: usize = 9;
const THERM_CHANNEL_BYTES: usize = 5;
const MAX_THERM_DEVICES: usize = 32;
const MAX_THERM_CHANNELS: usize = 32;
const THERM_SKIP: u8 = 0xff;

/// BIT 'P' v2 slot of the voltage-device 1.x table, read only for its first
/// device's maximum voltage (`pwr_equation`).
const VOLT_DEVICE_TABLE: usize = 0x6c;
const VOLT_DEVICE_VERSION: u8 = 0x10;
const VOLT_DEVICE_HEADER_BYTES: usize = 4;
const VOLT_DEVICE_BYTES: usize = 24;
const MAX_VOLT_DEVICES: usize = 4;

/// BIT 'P' v2 slots of the PMGR tables.
const PWR_SENSOR_TABLE: usize = 0x28;
const PWR_SENSOR_VERSION: u8 = 0x20;
const PWR_SENSOR_MIN_ENTRY_BYTES: usize = 13;
const MAX_PWR_SENSORS: usize = 32;

const PWR_POLICY_TABLE: usize = 0x2c;
const PWR_POLICY_VERSION_MAJOR: u8 = 0x30;
const PWR_POLICY_MIN_ENTRY_BYTES: usize = 42;
const PWR_POLICY_SLOTS: u16 = 16;
const PWR_POLICY_REL_TABLE: usize = 0x4c;
const PWR_POLICY_EMPTY_TABLE: usize = 0x44;

const PWR_DEVICE_TABLE: usize = 0x3c;
const PWR_DEVICE_VERSION: u8 = 0x20;
const PWR_DEVICE_MIN_HEADER_BYTES: usize = 4;
const PWR_DEVICE_MIN_ENTRY_BYTES: usize = 16;
const MAX_PWR_DEVICES: usize = 32;

const PWR_EQUATION_TABLE: usize = 0x40;
const PWR_EQUATION_MIN_ENTRY_BYTES: usize = 25;
const MAX_PWR_EQUATIONS: usize = 32;

/// DCB 4.1 (at image +0x36), its CCB 4.1 at DCB+4 and its external-device v4.0
/// table at DCB+0x12.
const DCB_POINTER_OFFSET: usize = 0x36;
const DCB_VERSION: u8 = 0x41;
const DCB_MIN_HEADER_BYTES: usize = 23;
const DCB_CCB_POINTER: usize = 4;
const DCB_EXT_DEV_POINTER: usize = 0x12;
const CCB_VERSION: u8 = 0x41;
const CCB_MIN_HEADER_BYTES: usize = 6;
const CCB_ENTRY_BYTES: usize = 4;
const EXT_DEV_VERSION: u8 = 0x40;
const EXT_DEV_MIN_HEADER_BYTES: usize = 4;
const EXT_DEV_ENTRY_BYTES: usize = 4;

/// GP100 fuse id -> (bitfield word = width << 8 | shift, register). [A]
/// The five ids used by the reference P100 VBIOS 86.00.41.00.06
/// (0x07..0x0b) match its VFIELD 1.0 descriptors with an inclusive bit
/// range (`stop - start + 1`), the same width stock `_nv000354rm` extracts.
/// 0x0e/0x0f are carried from the GV100 map for other fuse-variable tables;
/// when a ROM names them, `vfe()` still requires its VFIELD descriptor to
/// agree. An unknown id refuses the group.
const FUSE: [(u8, u32, u32); 7] = [
    (0x07, 0x0c00, 0x214a8),
    (0x08, 0x0300, 0x214a0),
    (0x09, 0x0c00, 0x212d4),
    (0x0a, 0x0300, 0x214a4),
    (0x0e, 0x0300, 0x216ec),
    (0x0f, 0x0504, 0x216ec),
    (0x0b, 0x2000, 0x212ac),
];

fn fuse(id: u8) -> Option<(u32, u32)> {
    FUSE.iter()
        .find(|&&(fuse_id, _, _)| fuse_id == id)
        .map(|&(_, word, register)| (word, register))
}

/// The minimal BIT 'P' v2 payload `Gp100Rom` requires (it reaches the voltage
/// policy pointer at +0x70).
const PERF_MIN_BYTES: usize = 0x74;

/// A VBIOS image with its BIT 'P' v2 data located.
///
/// `bit` is the offset of the validated BIT header (`rom_bit::locate_validated`).
/// `base` is the legacy image length and `expansion` is the extended-image
/// offset minus `base` (`gr_level::vbios_expansion`): table pointers strictly
/// above `base` have `expansion` added, as in `gv100_pmu_tables::Vbios`.
#[derive(Clone, Copy)]
pub struct Vbios<'a> {
    rom: &'a [u8],
    perf: usize,
    /// The 'P' token's declared data size: slots at or past it are absent.
    perf_size: usize,
    /// The 'V' v1 token's payload offset and declared size, when present.
    virt: Option<(usize, usize)>,
    base: u32,
    expansion: u32,
}

impl<'a> Vbios<'a> {
    pub fn new(rom: &'a [u8], bit: u32, base: u32, expansion: u32) -> Option<Self> {
        let mut read = |at| rom.get(at).copied();
        let directory = BitDirHeader::read_with(&mut read, bit as usize, rom.len())?
            .validate(&mut read, rom.len())?;
        let (perf, perf_size) =
            directory.find_token(&mut read, rom.len(), (BitTokenId::Perf, 2), PERF_MIN_BYTES)?;
        let virt = directory.find_token(&mut read, rom.len(), (BitTokenId::Virtual, 1), 4);
        Some(Self {
            rom,
            perf,
            perf_size,
            virt,
            base,
            expansion,
        })
    }

    fn b(&self, at: usize) -> Option<u8> {
        self.rom.get(at).copied()
    }

    fn u16(&self, at: usize) -> Option<u16> {
        le::get::u16(self.rom, at)
    }

    fn u32(&self, at: usize) -> Option<u32> {
        le::get::u32(self.rom, at)
    }

    /// Remap a non-null table pointer into the image.
    fn remap(&self, pointer: u32) -> Option<usize> {
        if pointer == 0 {
            return None;
        }
        pmu_rom_offset(self.rom.len(), pointer, self.base, self.expansion)
    }

    /// BIT 'P' table pointer at `slot` (byte offset into the 'P' data). A slot
    /// outside the token's declared data size is absent, not read from
    /// whatever follows it.
    fn table(&self, slot: usize) -> Option<usize> {
        if slot.checked_add(4)? > self.perf_size {
            return None;
        }
        let at = self.perf.checked_add(slot)?;
        self.remap(self.u32(at)?)
    }

    /// `(end, ...)` of `count` records of `stride` bytes after `header` at
    /// `at`; `None` if the declared extent leaves the image.
    fn table_end(&self, at: usize, header: usize, count: usize, stride: usize) -> Option<usize> {
        let body = count.checked_mul(stride)?;
        let end = at.checked_add(header)?.checked_add(body)?;
        (end <= self.rom.len()).then_some(end)
    }

    /// The validated DCB 4.1 header at image +0x36 and its image offset.
    fn dcb_header(&self) -> Option<(usize, &'a [u8])> {
        let dcb = usize::from(self.u16(DCB_POINTER_OFFSET)?);
        let header = self.rom.get(dcb..)?;
        if header.len() < DCB_MIN_HEADER_BYTES
            || header[0] != DCB_VERSION
            || usize::from(header[1]) < DCB_MIN_HEADER_BYTES
            || header.get(..usize::from(header[1])).is_none()
            || le::get::u32(header, 6)? != rom_dcb::DCB_SIGNATURE
        {
            return None;
        }
        Some((dcb, header))
    }

    /// DCB 4.1's external-device table v4.0 at DCB+0x12.
    fn dcb_i2c_devices(&self) -> Option<DcbI2c<'a>> {
        let (dcb, _) = self.dcb_header()?;
        let ext = usize::from(self.u16(dcb.checked_add(DCB_EXT_DEV_POINTER)?)?);
        let table = self.rom.get(ext..)?;
        let &[version, header_len, count, entry_len, ..] = table.first_chunk::<4>()?;
        let (header_len, count, entry_len) = (
            usize::from(header_len),
            usize::from(count),
            usize::from(entry_len),
        );
        if ext == 0
            || version != EXT_DEV_VERSION
            || header_len < EXT_DEV_MIN_HEADER_BYTES
            || entry_len != EXT_DEV_ENTRY_BYTES
        {
            return None;
        }
        let body = table.get(header_len..header_len.checked_add(count.checked_mul(entry_len)?)?)?;
        Some(DcbI2c { body, entry_len })
    }

    /// DCB 4.1's CCB 4.1 at DCB+4, mapping the primary/secondary entries to PMGR ports.
    fn dcb_ccb(&self, dcb: usize) -> Option<Ccb<'a>> {
        let ccb = usize::from(self.u16(dcb.checked_add(DCB_CCB_POINTER)?)?);
        if ccb == 0 {
            return None;
        }
        let table = self.rom.get(ccb..)?;
        let &[version, header_len, count, entry_len, ..] = table.first_chunk::<4>()?;
        let (header_len, count, entry_len) = (
            usize::from(header_len),
            usize::from(count),
            usize::from(entry_len),
        );
        if version != CCB_VERSION
            || header_len < CCB_MIN_HEADER_BYTES
            || entry_len != CCB_ENTRY_BYTES
        {
            return None;
        }
        let header = table.get(..header_len)?;
        let body = table.get(header_len..header_len.checked_add(count.checked_mul(entry_len)?)?)?;
        Some(Ccb {
            body,
            entry_len,
            primary: header[4],
            secondary: header[5],
        })
    }
}

/// A checked DCB external-device v4.0 table.
#[derive(Clone, Copy)]
struct DcbI2c<'a> {
    body: &'a [u8],
    entry_len: usize,
}

/// External-device types stock fills as PMU I2C sensors: INA3221 0x4e and 0x45.
fn is_pmu_i2c_device(ty: u8) -> bool {
    matches!(ty, 0x4e | 0x45)
}

impl<'a> DcbI2c<'a> {
    fn count(&self) -> usize {
        self.body.len() / self.entry_len
    }

    fn row(&self, index: usize) -> Option<&'a [u8]> {
        let start = index.checked_mul(self.entry_len)?;
        self.body.get(start..start + self.entry_len)
    }
}

/// A checked DCB CCB 4.1 port table.
#[derive(Clone, Copy)]
struct Ccb<'a> {
    body: &'a [u8],
    entry_len: usize,
    primary: u8,
    secondary: u8,
}

impl Ccb<'_> {
    /// The PMGR I2C port and transaction config of an external-device row's bus
    /// selector (byte 2 bit 4). The config follows the CCB 4.1 speed through the
    /// GV100 serializer's helper (`gv100_pmu_tables::i2c_transaction_config`).
    fn port_config(&self, row: &[u8]) -> Option<(u8, u32)> {
        let bus = (row.get(2)? >> 4) & 1;
        let selector = if bus == 0 {
            self.primary
        } else {
            self.secondary
        };
        // The selector names one of the table's 15 port entries; refuse anything else.
        if selector >= 15 {
            return None;
        }
        let index = usize::from(selector);
        let start = index.checked_mul(self.entry_len)?;
        let entry = self.body.get(start..start + self.entry_len)?;
        let entry = DcbI2cEntry::decode_v41(le::get::u32(entry, 0)?);
        let port = entry.pmgr_i2c_port()?;
        Some((
            port,
            i2c_transaction_config(entry.bus_speed_khz(true, true)),
        ))
    }
}

/// Bounds-checked byte writer over one group region.
struct Out<'s, S: FnMut(u32, u8)> {
    sink: &'s mut S,
    len: u32,
}

impl<S: FnMut(u32, u8)> Out<'_, S> {
    fn u8(&mut self, at: usize, v: u8) -> Option<()> {
        let at = u32::try_from(at).ok()?;
        if at >= self.len {
            return None;
        }
        (self.sink)(at, v);
        Some(())
    }

    fn u16(&mut self, at: usize, v: u16) -> Option<()> {
        self.u8(at, v as u8)?;
        self.u8(at.checked_add(1)?, (v >> 8) as u8)
    }

    fn u32(&mut self, at: usize, v: u32) -> Option<()> {
        let mut i = 0;
        while i < 4 {
            self.u8(at.checked_add(i)?, (v >> (8 * i)) as u8)?;
            i += 1;
        }
        Some(())
    }

    fn u64(&mut self, at: usize, v: u64) -> Option<()> {
        self.u32(at, v as u32)?;
        self.u32(at.checked_add(4)?, (v >> 32) as u32)
    }

    /// Copy `n` VBIOS bytes from `from` to `at`.
    fn copy(&mut self, at: usize, vb: &Vbios<'_>, from: usize, n: usize) -> Option<()> {
        let mut i = 0;
        while i < n {
            let to = at.checked_add(i)?;
            let source = from.checked_add(i)?;
            self.u8(to, vb.b(source)?)?;
            i += 1;
        }
        Some(())
    }

    fn e32_header(&mut self, class: u8, count: u16, mask: u32, byte6: u16) -> Option<()> {
        self.u32(0, 0x01 | 0xff << 8 | u32::from(class) << 16)?;
        self.u16(4, count)?;
        self.u16(6, byte6)?;
        self.u32(8, mask)
    }

    fn mask_bits(&mut self, at: usize, n: usize) -> Option<()> {
        let mut i = 0;
        while i < n {
            let byte = at.checked_add(i / 8)?;
            let mut v = 0u8;
            let mut j = i;
            while j < n && j / 8 == i / 8 {
                v |= 1 << (j % 8);
                j += 1;
            }
            self.u8(byte, v)?;
            i = j;
        }
        Some(())
    }
}

/// Writes group `index` (into `GROUPS`) as (offset within the group, byte) pairs. The
/// caller zero-fills `GROUPS[index].region` first; only fields are written. A byte may be
/// written more than once; the last write is the value. `None`: the VBIOS has a shape
/// this code does not handle (the region may then be partly written).
pub fn emit<S: FnMut(u32, u8)>(vb: &Vbios<'_>, index: usize, sink: &mut S) -> Option<()> {
    let g = GROUPS.get(index)?;
    let mut o = Out {
        sink,
        len: g.region,
    };
    match g.class {
        0x1c => pstate(vb, &mut o),
        0x1b => vpstate(vb, &mut o),
        0x19 => vfe_var(vb, &mut o),
        0x1a => vfe_equ(vb, &mut o),
        0x2a => i2c_dev(vb, &mut o),
        0x26 => pwr_equation(vb, &mut o),
        0x27 => pwr_sensor(vb, &mut o),
        0x28 => pwr_device(vb, &mut o),
        0x29 => pwr_policy(vb, &mut o),
        _ => None,
    }
}

// ------------------------------------------------------------------- VFE (P slot 0x20)

struct Vfe {
    at: usize,
    hdr: usize,
    var_sz: usize,
    var_n: usize,
    equ_sz: usize,
    equ_n: usize,
    /// Equations up to the first type-0 entry.
    ne: usize,
}

/// The ROM's VFIELD 1.0 tables (BIT 'V' v1), validated to the
/// `gp100_perf_tables::Vfe` shape. The fuse descriptors this encoder emits are
/// fixed, so a fuse id is accepted only when the ROM's entry agrees.
struct Vfield {
    fields: usize,
    field_n: usize,
    registers: usize,
}

impl Vfield {
    fn read(vb: &Vbios<'_>) -> Option<Self> {
        let (virt, virt_size) = vb.virt?;
        if virt_size < 4 {
            return None;
        }
        let fields_at = vb.remap(u32::from(vb.u16(virt)?))?;
        let registers_at = vb.remap(u32::from(vb.u16(virt.checked_add(2)?)?))?;
        let &[fver, fstride, fcount, ..] = vb.rom.get(fields_at..)?.first_chunk::<3>()?;
        let &[rver, rstride, rcount, ..] = vb.rom.get(registers_at..)?.first_chunk::<3>()?;
        let (fstride, fcount) = (usize::from(fstride), usize::from(fcount));
        let (rstride, rcount) = (usize::from(rstride), usize::from(rcount));
        if fver != VFIELD_VERSION
            || fstride != VFIELD_FIELD_BYTES
            || fcount == 0
            || fcount > MAX_VFIELD_FIELDS
            || rver != VFIELD_VERSION
            || rstride != VFIELD_REGISTER_BYTES
            || rcount == 0
            || rcount > MAX_VFIELD_REGISTERS
        {
            return None;
        }
        vb.table_end(fields_at, VFIELD_HEADER_BYTES, fcount, VFIELD_FIELD_BYTES)?;
        vb.table_end(
            registers_at,
            VFIELD_HEADER_BYTES,
            rcount,
            VFIELD_REGISTER_BYTES,
        )?;
        for i in 0..rcount {
            let at = registers_at + VFIELD_HEADER_BYTES + i * VFIELD_REGISTER_BYTES;
            let entry = vb.rom.get(at..at + VFIELD_REGISTER_BYTES)?;
            let address = vb.u32(at + 1)?;
            // Code REG (bits 7:5 = 1), DWORD size (bits 4:3 = 2), one
            // aligned BAR0 address, no indexed access.
            if entry[0] >> 5 != 1
                || (entry[0] >> 3) & 3 != 2
                || address == 0
                || address & 3 != 0
                || address >= 0x0100_0000
                || entry[5..].iter().any(|&b| b != 0)
            {
                return None;
            }
        }
        let mut ids = [false; 256];
        for i in 0..fcount {
            let at = fields_at + VFIELD_HEADER_BYTES + i * VFIELD_FIELD_BYTES;
            let desc = vb.u16(at + 1)?;
            let (start, stop, register) = (desc & 0x1f, (desc >> 5) & 0x1f, (desc >> 10) & 0xf);
            let id = usize::from(vb.b(at)?);
            if desc >> 14 != 0 || start > stop || usize::from(register) >= rcount || ids[id] {
                return None;
            }
            ids[id] = true;
        }
        Some(Self {
            fields: fields_at + VFIELD_HEADER_BYTES,
            field_n: fcount,
            registers: registers_at + VFIELD_HEADER_BYTES,
        })
    }

    /// The ROM descriptor of field `id`: (width << 8 | shift, BAR0 register).
    fn fuse(&self, vb: &Vbios<'_>, id: u8) -> Option<(u32, u32)> {
        for i in 0..self.field_n {
            let at = self.fields + i * VFIELD_FIELD_BYTES;
            if vb.b(at)? != id {
                continue;
            }
            let desc = vb.u16(at + 1)?;
            let (start, stop, register) = (desc & 0x1f, (desc >> 5) & 0x1f, (desc >> 10) & 0xf);
            let word = (u32::from(stop - start + 1) << 8) | u32::from(start);
            let address =
                vb.u32(self.registers + usize::from(register) * VFIELD_REGISTER_BYTES + 1)?;
            return Some((word, address));
        }
        None
    }
}

/// A version 0x10 thermal table header/body pair.
fn therm_table<'a>(
    vb: &Vbios<'a>,
    slot: usize,
    header: usize,
    stride: usize,
    max_count: usize,
) -> Option<(&'a [u8], &'a [u8])> {
    let at = vb.table(slot)?;
    let &[version, hs, es, count, ..] = vb.rom.get(at..)?.first_chunk::<4>()?;
    let (hs, es, count) = (usize::from(hs), usize::from(es), usize::from(count));
    if version != THERM_VERSION || hs != header || es != stride || count == 0 || count > max_count {
        return None;
    }
    let head = vb.rom.get(at..at.checked_add(hs)?)?;
    let body = vb.rom.get(
        at.checked_add(hs)?
            ..at.checked_add(hs)?
                .checked_add(count.checked_mul(stride)?)?,
    )?;
    Some((head, body))
}

/// Checked thermal channel table (`gp100_perf_tables::Thermal`), used to validate
/// VFE sensed-temperature references.
struct Thermal<'a> {
    channels: &'a [[u8; 5]],
}

impl<'a> Thermal<'a> {
    fn read(vb: &Vbios<'a>) -> Option<Self> {
        let (_, devices_body) = therm_table(
            vb,
            THERM_DEVICE_TABLE,
            THERM_DEVICE_HEADER_BYTES,
            THERM_DEVICE_BYTES,
            MAX_THERM_DEVICES,
        )?;
        let devices = devices_body.as_chunks::<3>().0;
        if devices
            .iter()
            .any(|d| !matches!(d[0], THERM_DEVICE_INVALID | THERM_DEVICE_GPU))
            || !devices.iter().any(|d| d[0] == THERM_DEVICE_GPU)
        {
            return None;
        }
        let (head, channels_body) = therm_table(
            vb,
            THERM_CHANNEL_TABLE,
            THERM_CHANNEL_HEADER_BYTES,
            THERM_CHANNEL_BYTES,
            MAX_THERM_CHANNELS,
        )?;
        let channels = channels_body.as_chunks::<5>().0;
        for channel in channels {
            let enabled_device = devices
                .get(usize::from(channel[1]))
                .is_some_and(|d| d[0] != THERM_DEVICE_INVALID);
            match channel[0] {
                0 => {}
                THERM_CHANNEL_DEVICE if enabled_device => {}
                _ => return None,
            }
        }
        let thermal = Self { channels };
        if head[4..9]
            .iter()
            .any(|&index| index != THERM_SKIP && !thermal.is_channel(index))
        {
            return None;
        }
        Some(thermal)
    }

    fn is_channel(&self, index: u8) -> bool {
        self.channels
            .get(usize::from(index))
            .is_some_and(|c| c[0] == THERM_CHANNEL_DEVICE)
    }
}

fn vfe(vb: &Vbios<'_>) -> Option<Vfe> {
    let at = vb.table(VFE_TABLE)?;
    let &[version, hdr, var_sz, var_n, equ_sz, equ_n, ..] = vb.rom.get(at..)?.first_chunk::<6>()?;
    let mut v = Vfe {
        at,
        hdr: usize::from(hdr),
        var_sz: usize::from(var_sz),
        var_n: usize::from(var_n),
        equ_sz: usize::from(equ_sz),
        equ_n: usize::from(equ_n),
        ne: 0,
    };
    // The GP100 VFE 3.x shape (`gp100_perf_tables::Vfe`): header 7, 0x19-byte
    // variables, 0x18-byte equations.
    if version != VFE_VERSION
        || v.hdr != VFE_HEADER_BYTES
        || v.var_sz != VFE_VARIABLE_BYTES
        || v.equ_sz != VFE_EQUATION_BYTES
        || v.var_n == 0
        || v.var_n > MAX_VFE_VARIABLES
        || v.equ_n == 0
    {
        return None;
    }
    let vars_end = at
        .checked_add(v.hdr)?
        .checked_add(v.var_n.checked_mul(v.var_sz)?)?;
    let equ_end = vars_end.checked_add(v.equ_n.checked_mul(v.equ_sz)?)?;
    if equ_end > vb.rom.len() {
        return None;
    }
    // [O] stock's count is every non-zero entry, and the serializers index
    // entries 0..count, which is only right for a table with no type-0 gaps
    // (as on the reference VBIOS). How stock lays out a sparse table is
    // unknown, so refuse one. Variables have no disabled entries on GP100.
    v.ne = contiguous_count(v.equ_n, |k| vb.b(v.equ(k)))?;
    if v.ne == 0 || v.ne > MAX_VFE_EQUATIONS {
        return None;
    }
    if contiguous_count(v.var_n, |k| vb.b(v.var(k)))? != v.var_n {
        return None;
    }
    let thermal = Thermal::read(vb)?;
    let vfield = Vfield::read(vb)?;
    // Reject variable/equation types and fuse fields outside the GP100 shape for
    // both VFE groups so neither can encode an unknown table.
    for i in 0..v.var_n {
        let rec = v.var(i);
        match vb.b(rec)? {
            VAR_VOLTAGE => {}
            VAR_SENSED_TEMP => {
                // Sensed-temperature variables name a present thermal channel
                // (`gp100_perf_tables::Thermal::is_channel`).
                if !thermal.is_channel(vb.b(rec + 9)?) {
                    return None;
                }
            }
            VAR_SENSED_FUSE => {
                // Use-default and signed flags only (param0 bits 25:24),
                // matching `gp100_perf_tables::Vfe::check_variables`.
                if vb.b(rec + 12)? & !3 != 0 {
                    return None;
                }
                for id in [vb.b(rec + 9)?, vb.b(rec + 10)?] {
                    let expected = fuse(id)?;
                    // Fail closed when the ROM's VFIELD entry disagrees with the
                    // fixed descriptor the encoder emits for this fuse id.
                    if vfield.fuse(vb, id)? != expected {
                        return None;
                    }
                }
            }
            VAR_PRODUCT => {
                // Both operands are earlier, enabled variables
                // (`gp100_perf_tables::Vfe::check_variables`).
                for operand in [vb.b(rec + 9)?, vb.b(rec + 10)?] {
                    if usize::from(operand) >= i {
                        return None;
                    }
                }
            }
            _ => return None,
        }
    }
    for i in 0..v.ne {
        let e = v.equ(i);
        let ty = vb.b(e)?;
        if !matches!(
            ty,
            EQU_QUADRATIC | EQU_MINMAX | EQU_COMPARE | EQU_QUADRATIC_FXP
        ) {
            return None;
        }
        // References must resolve to enabled entries, matching
        // `gp100_perf_tables::Vfe::check_equations`.
        if matches!(ty, EQU_QUADRATIC | EQU_COMPARE | EQU_QUADRATIC_FXP)
            && usize::from(vb.b(e + 1)?) >= v.var_n
        {
            return None;
        }
        if vb.b(e + 0x17)? > 4 {
            return None;
        }
        let next = usize::from(vb.b(e + 2)?);
        if next != 0xff && !v.serialized(vb, next)? {
            return None;
        }
        if ty == EQU_MINMAX
            && (!v.serialized(vb, usize::from(vb.b(e + 11)?))?
                || !v.serialized(vb, usize::from(vb.b(e + 12)?))?)
        {
            return None;
        }
        if ty == EQU_COMPARE
            && (!v.serialized(vb, usize::from(vb.b(e + 15)?))?
                || !v.serialized(vb, usize::from(vb.b(e + 16)?))?)
        {
            return None;
        }
    }
    // Reject cycles: resolve equations whose successors are resolved.
    let mut resolved = [false; MAX_VFE_EQUATIONS];
    loop {
        let mut progress = false;
        let mut pending = false;
        let mut i = 0;
        while i < v.ne {
            if resolved[i] {
                i += 1;
                continue;
            }
            let e = v.equ(i);
            let ty = vb.b(e)?;
            let next = usize::from(vb.b(e + 2)?);
            let mut ready = next == 0xff || resolved[next];
            if ty == EQU_MINMAX {
                ready = ready
                    && resolved[usize::from(vb.b(e + 11)?)]
                    && resolved[usize::from(vb.b(e + 12)?)];
            } else if ty == EQU_COMPARE {
                ready = ready
                    && resolved[usize::from(vb.b(e + 15)?)]
                    && resolved[usize::from(vb.b(e + 16)?)];
            }
            if ready {
                resolved[i] = true;
                progress = true;
            } else {
                pending = true;
            }
            i += 1;
        }
        if !pending {
            break;
        }
        if !progress {
            return None;
        }
    }
    Some(v)
}

impl Vfe {
    fn var(&self, i: usize) -> usize {
        self.at + self.hdr + i * self.var_sz
    }

    fn equ(&self, i: usize) -> usize {
        self.at + self.hdr + self.var_n * self.var_sz + i * self.equ_sz
    }

    /// Whether equation `k` is written to the group: an enabled entry that `vfe_equ`
    /// does not skip (type-4 FXP entries are omitted).
    fn serialized(&self, vb: &Vbios<'_>, k: usize) -> Option<bool> {
        Some(k < self.ne && vb.b(self.equ(k))? != EQU_QUADRATIC_FXP)
    }
}

/// Variables reading variable x (products read bytes 9 and 10), transitively, including x.
fn var_dependents(vb: &Vbios<'_>, f: &Vfe, x: usize) -> Option<u32> {
    let mut s = 1u32.checked_shl(u32::try_from(x).ok()?)?;
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < f.var_n {
            let v = f.var(i);
            let t = vb.b(v)?;
            if s & (1 << i) == 0 && t == VAR_PRODUCT {
                let (a, b) = (u32::from(vb.b(v + 9)?), u32::from(vb.b(v + 10)?));
                if (a < 32 && s & (1 << a) != 0) || (b < 32 && s & (1 << b) != 0) {
                    s |= 1 << i;
                    changed = true;
                }
            }
            i += 1;
        }
    }
    Some(s)
}

/// Every equation type's `next` byte links a summed chain: the chain from `i` as a mask.
fn eq_chain(vb: &Vbios<'_>, f: &Vfe, mut i: usize) -> Option<u128> {
    let mut m = 0u128;
    while i < f.ne && m & (1u128 << i) == 0 {
        m |= 1u128 << i;
        let next = vb.b(f.equ(i) + 2)?;
        if next == 0xff {
            break;
        }
        i = usize::from(next);
    }
    Some(m)
}

/// Equations reading a variable of `vars` directly (quadratic/compare byte 1),
/// or a min/max/compare whose referenced equation's chain contains one.
fn eq_dependents(vb: &Vbios<'_>, f: &Vfe, vars: u32) -> Option<u128> {
    let mut d = 0u128;
    let mut i = 0;
    while i < f.ne {
        let e = f.equ(i);
        let t = vb.b(e)?;
        let var = u32::from(vb.b(e + 1)?);
        if (t == EQU_QUADRATIC || t == EQU_COMPARE) && var < 32 && vars & (1 << var) != 0 {
            d |= 1u128 << i;
        }
        i += 1;
    }
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < f.ne {
            let e = f.equ(i);
            let refs = match vb.b(e)? {
                EQU_MINMAX => Some((vb.b(e + 11)?, vb.b(e + 12)?)),
                EQU_COMPARE => Some((vb.b(e + 15)?, vb.b(e + 16)?)),
                _ => None,
            };
            if d & (1u128 << i) == 0 {
                if let Some((a, b)) = refs {
                    let mut hit = false;
                    for r in [usize::from(a), usize::from(b)] {
                        if r < f.ne && eq_chain(vb, f, r)? & d != 0 {
                            hit = true;
                        }
                    }
                    if hit {
                        d |= 1u128 << i;
                        changed = true;
                    }
                }
            }
            i += 1;
        }
    }
    Some(d)
}

fn vfe_var<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let f = vfe(vb)?;
    const HDR: usize = 0x30;
    const STRIDE: usize = 0x1e0;
    o.u32(0, 0x02 | 0xff << 8 | 0x19 << 16)?;
    o.u32(4, f.var_n as u32)?;
    o.mask_bits(8, f.var_n)?;
    o.u8(0x28, vb.b(f.at + 6)?)?;
    let mut i = 0;
    while i < f.var_n {
        let v = f.var(i);
        let t = vb.b(v)?;
        let e = HDR + i * STRIDE;
        let pmu_type = match t {
            VAR_VOLTAGE => 9,
            VAR_SENSED_TEMP => 8,
            VAR_SENSED_FUSE => 7,
            VAR_PRODUCT => 2,
            _ => return None,
        };
        o.u32(e, pmu_type)?;
        o.copy(e + 4, vb, v + 1, 8)?;
        if t != VAR_PRODUCT {
            let deps = var_dependents(vb, &f, i)?;
            o.u16(e + 0x0c, deps as u16)?;
            let eqs = eq_dependents(vb, &f, deps)?; // [O] GP100: 78 equations, mask past 64 bits
            o.u64(e + 0x2c, eqs as u64)?;
            o.u64(e + 0x34, (eqs >> 64) as u64)?;
        }
        if t == VAR_SENSED_TEMP {
            o.u8(e + 0x13c, vb.b(v + 9)?)?;
            o.u32(e + 0x140, u32::from(vb.b(v + 10)?) << 5)?;
            o.u32(e + 0x144, u32::from(vb.b(v + 11)?) << 5)?;
            o.u32(e + 0x14c, 0x9600)?; // [O] constant, unexplained
        }
        if t == VAR_PRODUCT {
            o.u8(e + 0x130, vb.b(v + 9)?)?;
            o.u8(e + 0x131, vb.b(v + 10)?)?;
        }
        if t == VAR_SENSED_FUSE {
            // Same record layout as `gp107_clock_vfe::ClockVfe::serialize_fuse`, whose
            // fixture test compares it with a GP107 stock capture. For GP100 only the
            // optional oracle test compares these offsets with stock.
            let flags = vb.b(v + 12)?;
            o.u32(e + 0x148, vb.u32(v + 13)?)?;
            o.u8(e + 0x14d, vb.b(v + 11)?)?;
            if flags & 0x02 != 0 {
                o.u8(e + 0x144, 1)?;
                o.u8(e + 0x14c, 1)?;
            }
            o.u8(e + 0x14f, 1)?;
            o.u8(e + 0x151, flags & 1)?; // use the default when the version check fails
            o.u32(e + 0x154, vb.u32(v + 17)?)?;
            o.u32(e + 0x158, vb.u32(v + 21)?)?; // signed offset
            let (a, b) = (vb.b(v + 9)?, vb.b(v + 10)?);
            o.u8(e + 0x15c, a)?;
            o.u8(e + 0x15d, b)?;
            for (slot, id) in [(0x160usize, a), (0x1a0, b)] {
                let (word, reg) = fuse(id)?;
                o.u32(e + slot, 1)?;
                o.u32(e + slot + 4, 1)?;
                o.u32(e + slot + 8, word)?;
                o.u32(e + slot + 12, reg)?;
            }
        }
        i += 1;
    }
    Some(())
}

fn vfe_equ<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let f = vfe(vb)?;
    const HDR: usize = 0x110;
    const STRIDE: usize = 0x90;
    o.u32(0, 0x05 | 0xff << 8 | 0x1a << 16)?;
    o.u32(4, f.ne as u32)?; // count includes the unsent type-4 entries [O]
    let mut mask = [0u8; 16];
    let mut i = 0;
    while i < f.ne {
        let v = f.equ(i);
        let t = vb.b(v)?;
        let pmu_type = match t {
            EQU_QUADRATIC => 3,
            EQU_MINMAX => 2,
            EQU_COMPARE => 1,
            EQU_DISABLED | EQU_QUADRATIC_FXP => {
                i += 1;
                continue;
            }
            _ => return None,
        };
        mask[i / 8] |= 1 << (i % 8);
        let e = HDR + i * STRIDE;
        o.u32(e, pmu_type)?;
        o.u16(e + 4, u16::from(vb.b(v + 1)?))?;
        let next = vb.b(v + 2)?;
        o.u16(
            e + 6,
            if next == 0xff {
                0xffff
            } else {
                u16::from(next)
            },
        )?;
        o.u8(e + 8, vb.b(v + 23)?)?;
        o.copy(e + 0x0c, vb, v + 3, 8)?;
        match t {
            EQU_QUADRATIC => o.copy(e + 0x18, vb, v + 11, 12)?,
            EQU_MINMAX => {
                o.u8(e + 0x18, vb.b(v + 13)? & 1)?;
                o.u16(e + 0x1a, u16::from(vb.b(v + 11)?))?;
                o.u16(e + 0x1c, u16::from(vb.b(v + 12)?))?;
            }
            EQU_COMPARE => {
                o.u8(e + 0x18, vb.b(v + 17)?)?;
                o.u16(e + 0x1a, u16::from(vb.b(v + 15)?))?;
                o.u16(e + 0x1c, u16::from(vb.b(v + 16)?))?;
                o.copy(e + 0x20, vb, v + 11, 4)?;
            }
            _ => unreachable!(),
        }
        i += 1;
    }
    let mut k = 0;
    while k < 16 {
        o.u8(8 + k, mask[k])?;
        k += 1;
    }
    Some(())
}

// ------------------------------------------------------------------- PERF

/// Base-clock table (BIT 'P' +0x38, version 0x20) serialized as the VPSTATE group.
/// Master's `gp100_perf_tables::BaseClocks` defines the shape: 0x10/0x12-byte
/// header, one-byte entries, ten 4-byte sub-entries.
fn vpstate<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.table(VPSTATE_TABLE)?;
    const HDR: usize = 0x40;
    const STRIDE: usize = 0x110;
    let &[version, header, entry, count, sub_stride, sub_count, ..] =
        vb.rom.get(t..)?.first_chunk::<6>()?;
    let (header, entry, n, sub_stride, sub_count) = (
        usize::from(header),
        usize::from(entry),
        usize::from(count),
        usize::from(sub_stride),
        usize::from(sub_count),
    );
    if version != VPSTATE_VERSION
        || !VPSTATE_HEADER_SIZES.contains(&header)
        || entry != VPSTATE_ENTRY_BYTES
        || n == 0
        || n > MAX_VPSTATES
        || sub_stride != VPSTATE_SUB_BYTES
        || sub_count != VPSTATE_SUB_COUNT
    {
        return None;
    }
    // Master's BaseClocks rejects header bytes naming an absent row.
    let name = vb.rom.get(t..t.checked_add(header)?)?;
    if name[6..]
        .iter()
        .any(|&index| index != 0xff && usize::from(index) >= n)
    {
        return None;
    }
    let row_bytes = entry.checked_add(sub_stride.checked_mul(sub_count)?)?;
    vb.table_end(t, header, n, row_bytes)?;
    let present_levels = pstate_levels(vb)?;
    o.u32(0, 0x02 | 0x03 << 8 | 0x1b << 16)?; // E255; byte 1 = 3 here [O]
                                              // [O] entries whose type byte is 0xff are absent (GP100: 7 of 10 present, all first)
    let mut span = 0usize;
    let mut mask = [0u8; 32];
    {
        let mut r = t + header;
        let mut i = 0;
        while i < n {
            let level = vb.b(r)?;
            if level != 0xff {
                // Enabled rows must name a present P-state level, matching
                // `gp100_perf_tables::BaseClocks::from_rom`.
                if level > 15 || present_levels & (1u16 << level) == 0 {
                    return None;
                }
                span = i + 1;
                mask[i / 8] |= 1 << (i % 8);
            }
            r += row_bytes;
            i += 1;
        }
    }
    // Header +4 is the slot span (highest present row index + 1), like the
    // other E32 headers, so a sparse table's last row stays inside the walk.
    o.u32(4, span as u32)?;
    // The presence mask follows the source entry indices, not the count of valid entries
    // (a sparse table with absent slots in the middle keeps its bits at those slots).
    let mut k = 0;
    while k < n.div_ceil(8) {
        o.u8(8 + k, mask[k])?;
        k += 1;
    }
    // [O] AMBIGUOUS named-vpstate array (16 x u8 at +0x28, 0xff = unset).
    let mut k = 0;
    while k < 16 {
        let v = match k {
            0 => vb.b(t + 8)?,
            2 => vb.b(t + 7)?,
            15 => vb.b(t + 11)?, // [O] GP100 header byte 11
            1 | 3 | 9 => vb.b(t + 6)?,
            // [O] GP100: unset slots are 0x28 in the bytes NVIDIA's first SET sends (the
            // super-surface holds 0xff there later, after the SET).
            _ => 0x28,
        };
        o.u8(0x28 + k, v)?;
        k += 1;
    }
    o.u8(0x38, n as u8)?;
    let mut rec = t + header;
    let mut i = 0;
    while i < n {
        if vb.b(rec)? == 0xff {
            rec += row_bytes;
            i += 1;
            continue;
        }
        let e = HDR + i * STRIDE;
        o.u32(e, 3)?;
        let mut mask = 0u32;
        let mut d = 0;
        while d < sub_count {
            let sub = vb.u32(rec + entry + d * sub_stride)?;
            if sub != 0 {
                mask |= 1 << d;
                let (f, lo) = (sub & 0xfff, (sub >> 14) & 0xfff); // [O] 12-bit on GP100
                o.u32(e + 0x0c + d * 8, lo << 16 | f)?;
                o.u32(e + 0x10 + d * 8, f << 16 | f)?;
            }
            d += 1;
        }
        o.u32(e + 8, mask)?;
        rec += row_bytes;
        i += 1;
    }
    Some(())
}

struct PstateTable {
    t: usize,
    header: usize,
    base: usize,
    n: usize,
    sub_stride: usize,
    sub_count: usize,
    row_bytes: usize,
    initial: u8,
}

impl PstateTable {
    /// P-state 5.x from `gp100_perf_tables::Pstates`.
    fn read(vb: &Vbios<'_>) -> Option<Self> {
        let t = vb.table(PSTATE_TABLE)?;
        const STRIDE: usize = 0x420;
        let &[version, header, base, count, sub_stride, sub_count, _, initial, ..] =
            vb.rom.get(t..)?.first_chunk::<8>()?;
        let (header, base, n, sub_stride, sub_count) = (
            usize::from(header),
            usize::from(base),
            usize::from(count),
            usize::from(sub_stride),
            usize::from(sub_count),
        );
        if version != PSTATE_VERSION
            || header != PSTATE_HEADER_BYTES
            || base != PSTATE_BASE_BYTES
            || n == 0
            || n > MAX_PSTATES
            || sub_stride != PSTATE_DOMAIN_BYTES
            || sub_count != DOMAIN_COUNT
            || 0x14 + sub_count * 12 > STRIDE
            || initial > 15
        {
            return None;
        }
        let row_bytes = base.checked_add(sub_stride.checked_mul(sub_count)?)?;
        vb.table_end(t, header, n, row_bytes)?;
        Some(Self {
            t,
            header,
            base,
            n,
            sub_stride,
            sub_count,
            row_bytes,
            initial,
        })
    }

    /// The same domain bounds `gp100_perf_tables::Pstates` enforces.
    fn row_bounds(&self, vb: &Vbios<'_>, rec: usize) -> Option<[ClockBounds; DOMAIN_COUNT]> {
        let mut bounds = [ClockBounds::default(); DOMAIN_COUNT];
        let mut d = 0;
        while d < self.sub_count {
            let sb = rec + self.base + d * self.sub_stride;
            let nominal = vb.u16(sb)?;
            let limits = vb.u32(sb + 2)?;
            if nominal >> 14 != 0 || limits >> 28 != 0 {
                return None;
            }
            let b = ClockBounds::from_pstate_words(nominal, limits);
            if b.min_mhz > b.nominal_mhz || b.nominal_mhz > b.max_mhz {
                return None;
            }
            bounds[d] = b;
            d += 1;
        }
        Some(bounds)
    }
}

/// Enabled P-state levels from the P-state 5.x table, validated like
/// `gp100_perf_tables::Pstates::from_rom`; used for BaseClocks row references.
fn pstate_levels(vb: &Vbios<'_>) -> Option<u16> {
    let p = PstateTable::read(vb)?;
    let mut levels = 0u16;
    let mut i = 0;
    while i < p.n {
        let rec = p.t + p.header + i * p.row_bytes;
        let level = vb.b(rec)?;
        if level != 0xff {
            if level > 15 || levels & (1 << level) != 0 {
                return None;
            }
            levels |= 1 << level;
            p.row_bounds(vb, rec)?;
        }
        i += 1;
    }
    (levels & (1u16 << p.initial) != 0).then_some(levels)
}

fn pstate<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let p = PstateTable::read(vb)?;
    const HDR: usize = 0x10;
    const STRIDE: usize = 0x420;
    o.u32(0, 0x01 | 0x04 << 8 | 0x1c << 16)?; // E32; byte 1 = 4 here [O]
    o.u32(4, p.n as u32)?;
    let (mut mask, mut last, mut levels) = (0u32, 0xffu8, 0u16);
    let mut i = 0;
    while i < p.n {
        let rec = p.t + p.header + i * p.row_bytes;
        if vb.b(rec)? != 0xff {
            let level = vb.b(rec)?;
            if level > 15 || levels & (1 << level) != 0 {
                return None;
            }
            levels |= 1 << level;
            mask |= 1 << i;
            last = i as u8;
            let e = HDR + i * STRIDE;
            o.u32(e, 3)?; // [O] type
            o.u32(e + 4, u32::from(vb.b(rec + 2)?))?;
            o.u32(e + 8, 0x480)?; // [O] constant, unexplained
            o.u32(e + 0x0c, 1)?; // [O] constant
            let bounds = p.row_bounds(vb, rec)?;
            let mut d = 0;
            while d < p.sub_count {
                let bounds = bounds[d];
                if bounds != ClockBounds::default() {
                    let k = if d + 1 < p.sub_count { 1000 } else { 1 }; // [O] the last domain is not a clock
                    o.u32(
                        e + 0x14 + d * 12,
                        u32::from(bounds.nominal_mhz).checked_mul(k)?,
                    )?;
                    o.u32(e + 0x18 + d * 12, u32::from(bounds.min_mhz).checked_mul(k)?)?;
                    o.u32(e + 0x1c + d * 12, u32::from(bounds.max_mhz).checked_mul(k)?)?;
                }
                d += 1;
            }
        }
        i += 1;
    }
    if levels & (1u16 << p.initial) == 0 {
        return None;
    }
    o.u32(8, mask)?;
    o.u8(0x0c, p.sub_count as u8)?;
    o.u8(0x0d, last)?; // [O] index of the (last) valid pstate
    o.u8(0x0e, 2) // [O] 2 with one valid P-state on GP100; meaning unknown
}

// ------------------------------------------------------------------- PMGR

fn i2c_dev<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let (dcb, _) = vb.dcb_header()?;
    let devices = vb.dcb_i2c_devices()?;
    let ccb = vb.dcb_ccb(dcb)?;
    let (mut slots, mut mask) = (0u16, 0u32);
    let mut i = 0;
    while i < devices.count() {
        let row = devices.row(i)?;
        let ty = row[0];
        if ty != 0xff {
            if i >= 32 {
                return None;
            }
            // [O] GP100: stock's slot span covers every present entry but fills only
            // the device types it drives (INA3221 0x4e, and 0x45 as on GV100); 0x44
            // and 0x98 entries stay empty. Each row keeps its original slot index.
            slots = (i + 1) as u16;
            if !is_pmu_i2c_device(ty) {
                i += 1;
                continue;
            }
            let (port, config) = ccb.port_config(row)?;
            let e = 0x10 + i * 0x10;
            o.u32(e, u32::from(ty))?; // device type (0x4e INA3221, 0x45 ...)
            o.u8(e + 5, i as u8)?;
            o.u16(e + 6, u16::from(row[1]))?; // 8-bit I2C address
            o.u32(e + 8, config)?;
            o.u32(e + 0x0c, u32::from(port))?;
            mask |= 1 << i;
        }
        i += 1;
    }
    o.e32_header(0x2a, slots, mask, 2) // [O] byte 6 = 2
}

fn pwr_equation<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    // The power-equation table's version byte is not established by the GP100
    // parser evidence; its header, extent and entry-type shapes are checked instead.
    let t = vb.table(PWR_EQUATION_TABLE)?;
    let volt = vb.table(VOLT_DEVICE_TABLE)?;
    let &[version, header, stride, count, ..] = vb.rom.get(volt..)?.first_chunk::<4>()?;
    if version != VOLT_DEVICE_VERSION
        || usize::from(header) != VOLT_DEVICE_HEADER_BYTES
        || usize::from(stride) != VOLT_DEVICE_BYTES
        || count == 0
        || usize::from(count) > MAX_VOLT_DEVICES
    {
        return None;
    }
    vb.table_end(
        volt,
        VOLT_DEVICE_HEADER_BYTES,
        usize::from(count),
        VOLT_DEVICE_BYTES,
    )?;
    // [O] volt device 0 max uV at +12; byte 15 of the 24-byte entry is reserved and must be zero.
    let vmax = vb.u32(volt + VOLT_DEVICE_HEADER_BYTES + 12)?;
    if vmax >> 24 != 0 {
        return None;
    }
    let &[_, hs, es, n, ..] = vb.rom.get(t..)?.first_chunk::<4>()?;
    let (hs, es, n) = (usize::from(hs), usize::from(es), usize::from(n));
    if hs < 4 || es < PWR_EQUATION_MIN_ENTRY_BYTES || n > MAX_PWR_EQUATIONS {
        return None;
    }
    vb.table_end(t, hs, n, es)?;
    let mut mask = 0u32;
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        let ty = vb.b(v)?;
        if ty != 0 {
            mask |= 1 << i;
            let e = 0x10 + i * 0x30;
            o.u32(e, u32::from(ty) - 1)?;
            match ty {
                0x05 => {
                    o.copy(e + 6, vb, v + 1, 4)?;
                    o.copy(e + 0x0c, vb, v + 5, 20)?;
                }
                0x06 => o.copy(e + 8, vb, v + 5, 4)?,
                0x07 => {
                    o.copy(e + 8, vb, v + 5, 8)?;
                    o.u32(e + 0x10, u32::from(vb.u16(v + 13)?))?;
                    o.u32(e + 0x14, u32::from(vb.u16(v + 15)?))?;
                    o.copy(e + 0x18, vb, v + 17, 4)?;
                    o.u32(e + 0x1c, vmax)?;
                }
                _ => return None,
            }
        }
        i += 1;
    }
    o.e32_header(0x26, pwr_device_slots(mask), mask, 0)
}

/// PWR_SENSOR table 2.0 (BIT 'P' slot 0x28) as both the sensor encoder and the
/// physical-channel reference check in `pwr_devices` read it.
struct PwrSensors {
    t: usize,
    hs: usize,
    es: usize,
    n: usize,
}

impl PwrSensors {
    fn read(vb: &Vbios<'_>) -> Option<Self> {
        let t = vb.table(PWR_SENSOR_TABLE)?;
        let &[version, hs, es, n, ..] = vb.rom.get(t..)?.first_chunk::<4>()?;
        let (hs, es, n) = (usize::from(hs), usize::from(es), usize::from(n));
        if version != PWR_SENSOR_VERSION
            || hs < 4
            || es < PWR_SENSOR_MIN_ENTRY_BYTES
            || n == 0
            || n > MAX_PWR_SENSORS
        {
            return None;
        }
        vb.table_end(t, hs, n, es)?;
        Some(Self { t, hs, es, n })
    }

    /// Offset of sensor row `index`, if the table has that row.
    fn row(&self, index: usize) -> Option<usize> {
        (index < self.n).then(|| self.t + self.hs + index * self.es)
    }

    /// A physical channel's source byte +14 must name an enabled sensor row.
    fn require_enabled(&self, vb: &Vbios<'_>, index: u8) -> Option<()> {
        (vb.b(self.row(usize::from(index))?)? != 0).then_some(())
    }
}

fn pwr_sensor<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let sensors = PwrSensors::read(vb)?;
    let (t, hs, es, n) = (sensors.t, sensors.hs, sensors.es, sensors.n);
    let devices = vb.dcb_i2c_devices()?;
    let mut mask = 0u32;
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        let ty = vb.b(v)?;
        if ty != 0 {
            mask |= 1 << i;
            let e = 0x20 + i * 0x3f0;
            match ty {
                0x01 => {
                    // I2C sensor: PMU type = the I2C device's type (0x4e INA3221).
                    let dev = usize::from(vb.b(v + 1)?);
                    if dev >= 32 {
                        return None;
                    }
                    let row = devices.row(dev)?;
                    if !is_pmu_i2c_device(row[0]) {
                        return None;
                    }
                    // Fail closed: descriptors of at least 17 bytes name the INA3221's
                    // GPIO event at +15 (raw 0 is a real function). The event mask it
                    // selects at +0x20 is not established for GP100.
                    if row[0] == 0x4e
                        && es >= 17
                        && rom_dcb::primary_gpio_function(vb.b(v + 15)?) != 0
                    {
                        return None;
                    }
                    let fxp8_8 = u16::from(vb.b(v + 2)? & 1);
                    let (scale, offset) = if es >= 21 {
                        (vb.u16(v + 17)?, vb.u16(v + 19)?)
                    } else {
                        (0, 0)
                    };
                    o.u32(e, u32::from(row[0]))?;
                    o.u32(e + 4, 0x1000)?;
                    o.u8(e + 0x0c, dev as u8)?;
                    // Three INA3221 channel records at +0x0e + 4c: u16 FXP8.8-vs-
                    // integer flag from descriptor byte 2 bit 0 (shared with the
                    // GV100 encoder), then VBIOS bytes 5+2c / 6+2c; config word
                    // (VBIOS 11..12) at +0x1a. The PMU constructor (fw ~0x1165f)
                    // reads exactly these u16 offsets.
                    let mut c = 0;
                    while c < 3 {
                        o.u16(e + 0x0e + 4 * c, fxp8_8)?;
                        o.copy(e + 0x10 + 4 * c, vb, v + 5 + 2 * c, 2)?;
                        c += 1;
                    }
                    o.copy(e + 0x1a, vb, v + 11, 2)?;
                    // Extended INA3221 descriptor field at +13 lands at +0x1c
                    // for descriptors of at least 17 bytes, matching
                    // `gv100_pmu_tables::pwr_sensor`; short descriptors keep zero.
                    if es >= 17 {
                        o.u16(e + 0x1c, vb.u16(v + 13)?)?;
                    }
                    // Descriptor +17 scale (unity fallback when zero) and +19
                    // offset, matching `gv100_pmu_tables::pwr_sensor`. Short
                    // descriptors keep the defaults: scale 0x1000, offset 0.
                    o.u16(e + 0x24, if scale == 0 { 0x1000 } else { scale })?;
                    if es >= 21 {
                        o.u16(e + 0x26, offset)?;
                    }
                }
                // Fail closed: the internal sensor's class byte at v + 1 is not
                // established by GP100 stock evidence (NVML reads it as a packed field).
                0x02 => return None,
                _ => return None,
            }
        }
        i += 1;
    }
    o.e32_header(0x27, n as u16, mask, 0)?;
    o.u32(0x0c, 1)?; // [O] constant
    o.u32(0x10, 108_000) // [A] _nv020519rm: clock domain 0x17 -> 108000 kHz
}

/// The PWR_DEVICE table (BIT 'P' slot 0x3c) as both the SET group and the copy-out
/// region read it, so the two cannot disagree: `mask` = devices of type 1 or 2,
/// `smask` / `top` = the inputs of the type-2 devices and the highest input index + 1.
struct PwrDevices {
    t: usize,
    hs: usize,
    es: usize,
    n: usize,
    rel_es: usize,
    rel_n: usize,
    mask: u32,
    phys_mask: u32,
    smask: u32,
    top: u16,
    has_rel_table: bool,
    /// True when the sub-group entries are safe to emit (always true when backed by a
    /// VBIOS `PWR_CHRELATIONSHIP` table; for synthetic tables without one, true only
    /// when type-2 `(a, b)` input pairs do not collide).
    subgroup_safe: bool,
}

fn pwr_devices(vb: &Vbios<'_>) -> Option<PwrDevices> {
    let t = vb.table(PWR_DEVICE_TABLE)?;
    let &[version, hs, es, n, ..] = vb.rom.get(t..)?.first_chunk::<4>()?;
    let (hs, es, n) = (usize::from(hs), usize::from(es), usize::from(n));
    if version != PWR_DEVICE_VERSION
        || hs < PWR_DEVICE_MIN_HEADER_BYTES
        || es < PWR_DEVICE_MIN_ENTRY_BYTES
        || n == 0
        || n > MAX_PWR_DEVICES
    {
        return None;
    }
    let (rel_es, rel_n) = if hs >= 6 {
        (usize::from(vb.b(t + 4)?), usize::from(vb.b(t + 5)?))
    } else {
        (0, 0)
    };
    if rel_n > 32 || (rel_n > 0 && rel_es < 6) {
        return None;
    }
    let rows_end = vb.table_end(t, hs, n, es)?;

    let (mut mask, mut phys_mask) = (0u32, 0u32);
    let mut sensors: Option<PwrSensors> = None;
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        match vb.b(v)? {
            0x01 => {
                mask |= 1 << i;
                phys_mask |= 1 << i;
                // Physical channels name a PWR_SENSOR row at source byte +14; a
                // topology requiring a physical sensor is refused without an
                // enabled sensor table row.
                let sensor = vb.b(v + 14)?;
                if sensors.is_none() {
                    sensors = Some(PwrSensors::read(vb)?);
                }
                sensors.as_ref()?.require_enabled(vb, sensor)?;
            }
            0x02 => {
                mask |= 1 << i;
                let (a, b) = (vb.b(v + 14)?, vb.b(v + 15)?);
                if a >= 32 || b >= 32 {
                    return None;
                }
            }
            // Type 0 is an empty row; any other channel type, including nonzero
            // mode bits, has no established encoding and is refused.
            0x00 => {}
            _ => return None,
        }
        i += 1;
    }

    // Power Topology Table 2.0 (`6b` header + `n` channels + `rel_n` `2b1d` relationships).
    // When `rel_es >= 6 && rel_n > 0`, the sub-group at `0x30 + 32*0x150` is populated
    // directly from the VBIOS PWR_CHRELATIONSHIP entries (`type`, `chIdx`, `weight`).
    let (mut smask, mut top) = (0u32, 0u16);
    let has_rel_table = rel_es >= 6 && rel_n > 0;
    let mut subgroup_safe = true;
    if has_rel_table {
        let rel_base = rows_end;
        let rel_end = rel_base.checked_add(rel_n.checked_mul(rel_es)?)?;
        if rel_end > vb.rom.len() {
            return None;
        }
        let mut j = 0;
        while j < rel_n {
            let r = rel_base + j * rel_es;
            let ty = vb.b(r)?;
            // Bounds-check the full 6-byte `2b1d` entry here so `pwr_device_status_shape`
            // and `pwr_device` agree on truncated ROMs.
            let ch = vb.b(r + 1)?;
            let _weight = vb.u32(r + 2)?;
            match ty {
                0 => {}
                1 => {
                    if usize::from(ch) >= 32 || mask & (1u32 << ch) == 0 {
                        return None;
                    }
                    smask |= 1 << j;
                    top = (j as u16) + 1;
                }
                _ => return None,
            }
            j += 1;
        }
    } else {
        // Fallback for synthetic VBIOS tables without a trailing relationship section:
        // derive sub-group indices from type-2 `(first, last)` pairs only when disjoint.
        // If two type-2 devices share an input, skip emitting colliding sub-group entries.
        let mut claimed = [false; 32];
        let mut i = 0;
        while i < n {
            let v = t + hs + i * es;
            if vb.b(v)? == 0x02 {
                // Both are below 32: the row scan above refuses any other type-2 row.
                let (a, b) = (vb.b(v + 14)?, vb.b(v + 15)?);
                // The fallback emits one relationship channel (`1`) on the first
                // slot of each pair; two distinct slots have no established
                // channel derivation, and channel 1 must be in the device mask.
                if a != b || mask & (1 << 1) == 0 {
                    return None;
                }
                if claimed[a as usize] || claimed[b as usize] {
                    subgroup_safe = false;
                }
                claimed[a as usize] = true;
                claimed[b as usize] = true;
                smask |= 1 << a | 1 << b;
                top = top.max(u16::from(a) + 1).max(u16::from(b) + 1);
            }
            i += 1;
        }
        if !subgroup_safe {
            smask = 0;
            top = 0;
        }
    }

    // Every summation device names a nonempty range of relationship slots that
    // the final subgroup mask contains. Checked after the collision fallback so a
    // cleared subgroup cannot keep summation channels with unresolved references.
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        if vb.b(v)? == 0x02 {
            let (first, last) = (usize::from(vb.b(v + 14)?), usize::from(vb.b(v + 15)?));
            if first > last {
                return None;
            }
            let mut j = first;
            while j <= last {
                if smask & (1u32 << j) == 0 {
                    return None;
                }
                j += 1;
            }
        }
        i += 1;
    }

    Some(PwrDevices {
        t,
        hs,
        es,
        n,
        rel_es,
        rel_n,
        mask,
        phys_mask,
        smask,
        top,
        has_rel_table,
        subgroup_safe,
    })
}

/// The PWR_DEVICE poll mask (`+0x1c`), built by the helper GV100 uses: a physical channel
/// is polled when its sensor row is an I2C device of type 0x4e (INA3221).
fn pwr_channel_poll_mask(vb: &Vbios<'_>, d: &PwrDevices) -> Option<u32> {
    pwr_poll_mask(d.mask, d.phys_mask, d.n, |i| {
        let sensors = PwrSensors::read(vb)?;
        let row = sensors.row(usize::from(vb.b(d.t + d.hs + i * d.es + 14)?))?;
        if vb.b(row)? != 0x01 {
            return Some(false);
        }
        let devices = vb.dcb_i2c_devices()?;
        Some(devices.row(usize::from(vb.b(row + 1)?))?[0] == 0x4e)
    })
}

fn pwr_device<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let d = pwr_devices(vb)?;

    // Build direct relationship channel indices for computing transitive `dependentChMask`
    // (`+0x20`) of type-2 (SUMMATION) channels, matching stock capture. The synthetic
    // fallback mirrors the channel its sub-group emission writes (`1` on the first slot).
    let mut rel_ch = [0xffu8; 32];
    if d.has_rel_table {
        let rel_base = d.t + d.hs + d.n * d.es;
        let mut j = 0;
        while j < d.rel_n {
            let r = rel_base + j * d.rel_es;
            if vb.b(r)? != 0 {
                rel_ch[j] = vb.b(r + 1)?;
            }
            j += 1;
        }
    } else if d.subgroup_safe {
        let mut i = 0;
        while i < d.n {
            let v = d.t + d.hs + i * d.es;
            if vb.b(v)? == 0x02 {
                let a = usize::from(vb.b(v + 14)?);
                rel_ch[a] = 1;
            }
            i += 1;
        }
    }
    let mut dep_mask = [0u32; 32];
    let mut i = 0;
    while i < d.n {
        let v = d.t + d.hs + i * d.es;
        if vb.b(v)? == 0x02 {
            let (first, last) = (usize::from(vb.b(v + 14)?), usize::from(vb.b(v + 15)?));
            let mut j = first;
            while j <= last {
                let ch = usize::from(rel_ch[j]);
                if ch >= 32 || d.mask & (1 << ch) == 0 {
                    return None;
                }
                dep_mask[i] |= 1u32 << ch;
                j += 1;
            }
        }
        i += 1;
    }
    // Transitive closure until fixed point (bounded by channel count `d.n`).
    let mut pass = 0;
    while pass < d.n {
        let mut changed = false;
        let mut i = 0;
        while i < d.n {
            let mut m = dep_mask[i];
            let mut c = 0;
            while c < d.n {
                if (m & (1u32 << c)) != 0 {
                    m |= dep_mask[c];
                }
                c += 1;
            }
            if m != dep_mask[i] {
                dep_mask[i] = m;
                changed = true;
            }
            i += 1;
        }
        if !changed {
            break;
        }
        pass += 1;
    }

    let mut i = 0;
    while i < d.n {
        let v = d.t + d.hs + i * d.es;
        let ty = vb.b(v)?;
        if d.mask & 1 << i != 0 {
            let e = 0x30 + i * 0x150;
            o.u32(e, if ty == 0x01 { 3 } else { 1 })?;
            o.u32(e + 4, u32::from(vb.b(v + 1)?))?;
            // _nv053388rm exports the normalized coefficient and the VBIOS scale
            // separately; +0x1c is 0 in stock capture.
            o.u32(e + 0x0c, 0x1000)?;
            o.u32(e + 0x18, u32::from(vb.u16(v + 6)?))?;
            o.u8(e + 0x30, vb.b(v + 14)?)?;
            o.u8(e + 0x31, vb.b(v + 15)?)?;
            if ty == 0x02 {
                o.u32(e + 0x20, dep_mask[i])?;
            }
        }
        i += 1;
    }

    o.e32_header(0x28, pwr_device_slots(d.mask), d.mask, 0)?;
    // Header extras verified against stock super-surface captures (`0x203b0`):
    // +0x0c = 2 (PWR_MONITOR_TYPE_2X), +0x12 = 100 (samplingPeriodms), +0x14 = 1,
    // +0x18 = physicalChannelMask (type-1 channels), +0x1c = poll mask
    // (`pwr_channel_poll_mask`), +0x20..+0x24 = five 0xff selectors.
    o.u32(0x0c, 2)?;
    o.u16(0x12, 100)?;
    o.u32(0x14, 1)?;
    o.u32(0x18, d.phys_mask)?;
    o.u32(0x1c, pwr_channel_poll_mask(vb, &d)?)?;
    let mut k = 0;
    while k < 5 {
        o.u8(0x20 + k, 0xff)?;
        k += 1;
    }

    // Sub-group after the 32 channel slots (`0x30 + 32*0x150 = 0x2a30`, surface `0x22de0`):
    // PWR_CHRELATIONSHIP table. Stock populates it from the VBIOS relationship entries
    // (`2b1d`: u8 type, u8 chIdx, i32 weight FXP4.12); the PMU firmware halts if this
    // header (`01 ff ff 00`) is missing.
    let sub = 0x30 + 32 * 0x150;
    if d.has_rel_table {
        let rel_base = d.t + d.hs + d.n * d.es;
        let mut j = 0;
        while j < d.rel_n {
            let r = rel_base + j * d.rel_es;
            if vb.b(r)? == 1 {
                let ch = u32::from(vb.b(r + 1)?);
                let weight = vb.u32(r + 2)?;
                o.u32(sub + 0x10 + j * 0x40 + 4, ch)?;
                o.u32(sub + 0x10 + j * 0x40 + 8, weight)?;
            }
            j += 1;
        }
    } else if d.subgroup_safe {
        let mut i = 0;
        while i < d.n {
            let v = d.t + d.hs + i * d.es;
            if vb.b(v)? == 0x02 {
                let (a, b) = (usize::from(vb.b(v + 14)?), usize::from(vb.b(v + 15)?));
                o.u32(sub + 0x10 + a * 0x40 + 4, 1)?;
                o.u32(sub + 0x10 + a * 0x40 + 8, 0xffff_f000)?;
                o.u32(sub + 0x10 + b * 0x40 + 8, 0x1000)?;
            }
            i += 1;
        }
    }
    o.u32(sub, 0x01 | 0xff << 8 | 0xff << 16)?;
    o.u16(sub + 4, d.top)?;
    o.u32(sub + 8, d.smask)
}

/// The Power Policy 3.x header shared by the policy encoder and the TGP reader: major
/// version, minimum header and entry sizes, at most 32 rows, and the extent inside the
/// image. Returns `(header, entry, rows)`.
fn pwr_policy_header(
    vb: &Vbios<'_>,
    t: usize,
    min_header: usize,
    min_entry: usize,
) -> Option<(usize, usize, usize)> {
    let &[version, hs, es, n, ..] = vb.rom.get(t..)?.first_chunk::<4>()?;
    let (hs, es, n) = (usize::from(hs), usize::from(es), usize::from(n));
    if version & 0xf0 != PWR_POLICY_VERSION_MAJOR || hs < min_header || es < min_entry || n > 32 {
        return None;
    }
    vb.table_end(t, hs, n, es)?;
    Some((hs, es, n))
}

/// Reads the Total GPU Power (TGP) policy envelope `(min_mw, rated_mw, max_mw)` from the
/// VBIOS Power Policy Table 3.x (BIT `'P'` slot `0x2c`, header `+0x0a` = `tgpPolicyIdx`,
/// entry `+2/+6/+10` = `limitMin` / `limitRated` / `limitMax` in mW). Returns `None` if
/// the table is absent, unsupported, `tgpPolicyIdx` is unset/out-of-range, or limits
/// fail sanity bounds.
pub fn pwr_policy_tgp_limits(vb: &Vbios<'_>) -> Option<(u32, u32, u32)> {
    let t = vb.table(PWR_POLICY_TABLE)?;
    let (hs, es, n) = pwr_policy_header(vb, t, 0x0b, 14)?;
    if n == 0 {
        return None;
    }
    let tgp_idx = usize::from(vb.b(t + 0x0a)?);
    if tgp_idx >= n {
        return None;
    }
    // Reject tables with unsupported entries and a TGP row the encoder omits.
    let mut i = 0;
    while i < n {
        let ty = vb.b(t + hs + i * es)?;
        if !matches!(ty, 0x0a | 0x04) && !pwr_policy_empty(ty) {
            return None;
        }
        i += 1;
    }
    let v = t + hs + tgp_idx * es;
    if !matches!(vb.b(v)?, 0x0a | 0x04) {
        return None;
    }
    let min_mw = vb.u32(v + 2)?;
    let rated_mw = vb.u32(v + 6)?;
    let max_mw = vb.u32(v + 10)?;
    if min_mw == 0 || min_mw > rated_mw || rated_mw > max_mw || max_mw > 1_000_000 {
        return None;
    }
    Some((min_mw, rated_mw, max_mw))
}

/// Established Power Policy 3.x entry types that build no policy (classes 0 and 7).
fn pwr_policy_empty(ty: u8) -> bool {
    matches!(ty, 0x00 | 0x07)
}

fn pwr_policy<S: FnMut(u32, u8)>(vb: &Vbios<'_>, o: &mut Out<'_, S>) -> Option<()> {
    let t = vb.table(PWR_POLICY_TABLE)?;
    let (hs, es, n) = pwr_policy_header(vb, t, 0x1f, PWR_POLICY_MIN_ENTRY_BYTES)?;
    let devices = pwr_devices(vb)?;
    let mut mask = 0u32;
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        let ty = vb.b(v)?;
        let (pmu_type, b5) = match ty {
            0x0a => (0x0b, 3),
            0x04 => (0x03, 1),
            _ if pwr_policy_empty(ty) => {
                i += 1;
                continue;
            }
            _ => return None,
        };
        // The PMU policy table has PWR_POLICY_SLOTS slots; a populated row past them is refused.
        if i >= usize::from(PWR_POLICY_SLOTS) {
            return None;
        }
        // The policy's channel must be a PWR_DEVICE channel in the emitted mask.
        let channel = vb.b(v + 1)?;
        if channel >= 32 || devices.mask & (1u32 << channel) == 0 {
            return None;
        }
        mask |= 1 << i;
        let e = 0xa0 + i * 0x1e0;
        o.u32(e, pmu_type)?;
        o.u8(e + 4, vb.b(v + 1)?)?;
        o.u8(e + 5, b5)?;
        o.u8(e + 7, vb.b(v + 41)?)?;
        o.copy(e + 8, vb, v + 2, 12)?; // min / rated / max limit (mW)
        o.u32(e + 0x14, 0xffff_ffff)?;
        o.u32(e + 0x18, 0xffff_ffff)?;
        o.u32(e + 0x1c, 0x100)?;
        o.u32(e + 0x20, vb.u32(v + 6)?)?;
        o.u32(e + 0x24, vb.u32(v + 10)?)?;
        o.u32(e + 0x28, 0xfe)?;
        o.u32(e + 0x2c, vb.u32(v + 10)?)?;
        o.u32(e + 0x68, 0x100)?;
        o.u32(e + 0x6c, 0xffff_ffff)?;
        o.u32(e + 0x74, 0xfe)?;
        o.u32(e + 0x78, 0xffff_ffff)?;
        if ty == 0x0a {
            o.u8(e + 0xd2, vb.b(v + 21)?)?;
            o.u8(e + 0xd5, vb.b(v + 18)?)?;
            o.u8(e + 0xd7, vb.b(v + 15)?)?;
            o.copy(e + 0xd8, vb, v + 16, 2)?;
            o.u32(e + 0xe4, 0x94)?; // [O]
            o.u16(e + 0xe8, 1)?;
            o.u16(e + 0xea, 0xffff)?;
        } else {
            o.u8(e + 0xc9, 1)?;
            o.u8(e + 0xca, vb.b(v + 16)?)?;
        }
        i += 1;
    }
    // The TGP selector (header +0x0a, written at +0x12) names an emitted policy, or is unset.
    let tgp = vb.b(t + 0x0a)?;
    if tgp != 0xff && (u16::from(tgp) >= PWR_POLICY_SLOTS || mask & (1u32 << tgp) == 0) {
        return None;
    }
    o.e32_header(0x29, PWR_POLICY_SLOTS, mask, 0)?;
    // Header extras. Derived: +0x24/+0x26 = VBIOS header u16s at 4/6; +0x28 mask of
    // type-0x0a policies, split by entry byte 34 into +0x2c (0) / +0x30 (1); +0x34 mask
    // of type-0x04 policies. [O] AMBIGUOUS on one card: +0x0c (= hdr[0]), +0x0d/+0x0e
    // = 1, +0x10 (= hdr[0x1e]), the 0xff array +0x11..+0x23 with +0x12 = hdr[0x0a] and
    // +0x15 = hdr[9] (0x0f is also hdr[0x1f]), +0x4c / +0x88 = 0xff, +0x58 = 1.
    let (mut m0a, mut m0a0, mut m0a1, mut m04) = (0u32, 0u32, 0u32, 0u32);
    let mut i = 0;
    while i < n {
        let v = t + hs + i * es;
        match vb.b(v)? {
            0x0a => {
                m0a |= 1 << i;
                if vb.b(v + 34)? != 0 {
                    m0a1 |= 1 << i;
                } else {
                    m0a0 |= 1 << i;
                }
            }
            0x04 => m04 |= 1 << i,
            _ => {}
        }
        i += 1;
    }
    o.u8(0x0c, vb.b(t)?)?;
    o.u8(0x0d, 1)?;
    o.u8(0x0e, 1)?;
    o.u8(0x10, vb.b(t + 0x1e)?)?;
    let mut k = 0x11;
    while k < 0x24 {
        o.u8(k, 0xff)?;
        k += 1;
    }
    o.u8(0x12, vb.b(t + 0x0a)?)?;
    o.u8(0x15, vb.b(t + 9)?)?;
    o.copy(0x24, vb, t + 4, 4)?;
    o.u32(0x28, m0a)?;
    o.u32(0x2c, m0a0)?;
    o.u32(0x30, m0a1)?;
    o.u32(0x34, m04)?;
    o.u8(0x4c, 0xff)?;
    o.u8(0x58, 1)?;
    o.u8(0x88, 0xff)?;
    // Sub-group 1 after the 32 slots: BIT 'P' slot 0x4c (5-byte entries: type, u16
    // weight FXP8.8 -> FXP4.12). Sub-group 2: slot 0x44 (count only; empty here). [O]
    let sub = 0xa0 + 32 * 0x1e0;
    let rel = vb.table(PWR_POLICY_REL_TABLE)?;
    let &[_, rhs, res, rn, ..] = vb.rom.get(rel..)?.first_chunk::<4>()?;
    let (rhs, res, rn) = (usize::from(rhs), usize::from(res), usize::from(rn));
    if rhs < 4 || res < 3 || rn > 32 {
        return None;
    }
    vb.table_end(rel, rhs, rn, res)?;
    let mut i = 0;
    while i < rn {
        let r = rel + rhs + i * res;
        o.u32(sub + 0x10 + i * 0x30 + 4, u32::from(vb.b(r)?))?;
        o.u32(sub + 0x10 + i * 0x30 + 8, u32::from(vb.u16(r + 1)?) << 4)?;
        i += 1;
    }
    o.u32(sub, 0x01 | 0xff << 8 | 0xff << 16)?;
    o.u16(sub + 4, rn as u16)?;
    o.u32(sub + 8, if rn == 32 { u32::MAX } else { (1u32 << rn) - 1 })?;
    let sub2 = sub + 0x10 + 32 * 0x30;
    let empty = vb.table(PWR_POLICY_EMPTY_TABLE)?;
    let empty_count = vb.b(empty + 3)?;
    if empty_count > 32 {
        return None;
    }
    o.u32(sub2, 0x01 | 0xff << 8 | 0xff << 16)?;
    o.u16(sub2 + 4, u16::from(empty_count)) // [O] count only
}

/// The PWR_DEVICE status region stock rewrites before each power copy-out: an E32 header
/// (class 0x28) and an empty sub-group header; the PMU fills the per-device records
/// (power mW at +0x1c, current mA +0x20, voltage uV +0x24 for device 0). [O]
pub const COPY_OUT: Group = Group {
    class: 0x28,
    surface: 0x3_8690,
    region: 0xe20,
};

/// Index of the copy-out in [`request_len`] / [`request_byte`] (0..=8 are the SETs).
pub const COPY_OUT_CMD: usize = 9;

/// Largest request [`request_len`] returns.
pub const REQUEST_MAX: usize = 0x434;

/// [O] Request length per command in stock's stream (`GROUPS` order, then the copy-out).
/// Eight are 0x14 + the group's entry stride (0x420, 0x110, 0x1e0, 0x10, 0x30, 0x3f0,
/// 0x150, 0x1e0) and the copy-out is 0x14 + the 0x60 status stride; VFE equations (0x1a,
/// stride 0x90) are the exception at 0x124, so the sizes are kept as recorded.
const REQUEST_LEN: [u16; 10] = [
    0x434, 0x124, 0x1f4, 0x124, 0x24, 0x44, 0x404, 0x164, 0x1f4, 0x74,
];

/// Length of request `cmd` (0..=8: the SET for `GROUPS[cmd]`; [`COPY_OUT_CMD`]: the
/// copy-out), or `None` past the end.
pub fn request_len(cmd: usize) -> Option<usize> {
    REQUEST_LEN.get(cmd).map(|&n| usize::from(n))
}

/// Byte `i` of request `cmd`. Stock's requests (all on the low-priority queue) are zero
/// except: [1] unit (0x13 PERF for classes 0x19..0x1c, 0x18 PMGR otherwise), [4] 0x1b
/// ([O] constant, meaning unknown), [0x10] class, [0x11] 1 for the copy-out (bCopyOut).
pub fn request_byte(cmd: usize, i: usize) -> u8 {
    let (class, copy_out) = match cmd {
        COPY_OUT_CMD => (COPY_OUT.class, true),
        c if c < GROUPS.len() => (GROUPS[c].class, false),
        _ => return 0,
    };
    match i {
        1 if (0x19..=0x1c).contains(&class) => 0x13,
        1 => 0x18,
        4 => 0x1b,
        0x10 => class,
        0x11 => u8::from(copy_out),
        _ => 0,
    }
}

/// PWR_DEVICE group slot count: the highest device index + 1. [O] 8 on the reference board
/// (mask 0x83); 16 for mask 0x83ff on a PCIe board, where the hard-coded 8 made the
/// PMU fault in the device walk and the derived count let the group SET return status 0.
pub fn pwr_device_slots(mask: u32) -> u16 {
    (32 - mask.leading_zeros()) as u16
}

/// What the copy-out region needs from the VBIOS: the PWR_DEVICE mask (devices of type
/// 1 or 2) and the sub-group count (highest input index of a type-2 device + 1), the same
/// values the SET group (command 8) carries. `None` if the table is not understood.
pub fn pwr_device_status_shape(vb: &Vbios<'_>) -> Option<(u32, u16)> {
    let d = pwr_devices(vb)?;
    Some((d.mask, d.top))
}

/// Byte `i` of the copy-out region for a [`pwr_device_status_shape`]: header
/// `01 ff 28 00`, slots ([`pwr_device_slots`], as the SET group), mask; at 0xc10 (after 32 status
/// slots of 0x60) the sub-group header `01 ff ff 00`, count, mask 0; zero elsewhere.
pub fn copy_out_byte(mask: u32, count: u16, i: usize) -> u8 {
    const SUB: usize = 0x10 + 32 * 0x60;
    match i {
        0 | SUB => 0x01,
        1 => 0xff,
        2 => COPY_OUT.class,
        4 => pwr_device_slots(mask) as u8,
        8..=11 => (mask >> (8 * (i - 8))) as u8,
        _ if i == SUB + 1 || i == SUB + 2 => 0xff,
        _ if i == SUB + 4 || i == SUB + 5 => (count >> (8 * (i - SUB - 4))) as u8,
        _ => 0,
    }
}

#[cfg(test)]
#[path = "gp100_pmu_tables_tests.rs"]
mod tests;
